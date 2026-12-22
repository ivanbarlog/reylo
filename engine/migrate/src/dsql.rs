//! Amazon Aurora DSQL, a Postgres 16 that differs in what a migration may hold and how it runs:
//! one DDL statement per transaction and none beside a row's change, asynchronous index builds
//! and constraint validation, optimistic concurrency that fails a commit (40001) where Postgres
//! waits on a lock, no advisory locks, and no `set lock_timeout`. What it refuses outright is
//! [`refusals`]: checked before any change against DSQL's syntax and the live cluster's refusals.

use crate::db::{Db, Ran};
use crate::sql::{pg_alter_table, split_statements, Statement};
use crate::Error;
use crate::Dialect;

/// How many times a statement that lost an optimistic-concurrency race (40001: another
/// transaction changed the schema or the rows it read) is run again before the run gives up.
const RETRIES: u32 = 5;

/// Runs a migration's statements one at a time, each in a transaction of its own, as DSQL takes a
/// DDL statement: retry a statement that lost a race, and wait for each asynchronous job before
/// running the next statement or recording the migration.
/// A failure after the first statement may leave the statements before it in place.
pub(crate) async fn run_statements(db: &mut Db, sql: &str) -> Result<(), Ran> {
    let statements = split_statements(sql, Dialect::Postgres);
    for (at, statement) in statements.iter().enumerate() {
        run_one(db, statement).await.map_err(|e| match e {
            Ran::Failed(e) if at > 0 => Ran::Partly(e),
            Ran::Broke(e, _) if at > 0 => Ran::Partly(e),
            other => other,
        })?;
    }
    Ok(())
}

async fn run_one(db: &mut Db, statement: &Statement) -> Result<(), Ran> {
    let mut tries = 0;
    let rows = loop {
        match db.rows_or_breach(&statement.text).await {
            Err(Ran::Failed(e)) if conflicted(&e) && tries < RETRIES => {
                tries += 1;
                tokio::time::sleep(std::time::Duration::from_millis(50 << tries)).await;
            }
            other => break other?,
        }
    };
    // An already valid constraint or an index that already exists may need no job.
    let Some(job) = rows.first().and_then(|r| r.get("job_id")) else { return Ok(()) };
    let Some(kind) = async_job(statement) else { return Ok(()) };
    wait_for_job(db, job, kind).await
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Job {
    Index,
    Validation,
}

/// Only a known failure with nothing left by this statement lets deploy forget its started row.
/// A lost wait, unlike a failed validation, doesn't tell us what the job applied.
async fn wait_for_job(db: &mut Db, job: &str, kind: Job) -> Result<(), Ran> {
    let job = crate::db::literal(job);
    let done = db.rows(&format!("call sys.wait_for_job({job})")).await.map_err(Ran::Partly)?;
    if done.first().is_some_and(|r| r.flag("succeeded")) {
        return Ok(());
    }
    let why = db.rows(&format!("select status, details, object_name from sys.jobs where job_id = {job}")).await.map_err(Ran::Partly)?;
    let row = why.first();
    let object = row.and_then(|r| r.get("object_name")).filter(|n| !n.is_empty()).map(|n| format!("of {n}")).unwrap_or_else(|| format!("job {job}"));
    let status = row.map_or("did not finish", |r| r.text("status"));
    let details = row.and_then(|r| r.get("details")).filter(|d| !d.is_empty()).unwrap_or("no reason given");
    match kind {
        Job::Validation if status.eq_ignore_ascii_case("failed") => Err(Ran::Failed(Error::new(format!("constraint validation {object} failed: {details}. The constraint remains NOT VALID")))),
        Job::Validation => Err(Ran::Partly(Error::new(format!("constraint validation {object} {status}: {details}")))),
        Job::Index => {
            let error = Error::new(format!("the index build {object} {status}: {details}"));
            Err(if drop_invalid(db, &job).await { Ran::Failed(error) } else { Ran::Partly(error) })
        }
    }
}

/// Drops the index the failed job `job` was building, found by its oid (`sys.jobs.object_id`), where
/// it is one that is not valid, and says whether it is gone: false where it is valid, or the job names
/// no index, or it can't be dropped, which leaves it to the person who settles the run.
async fn drop_invalid(db: &mut Db, job: &str) -> bool {
    let read = format!("select j.object_id is not null as known, (select format('%I.%I', n.nspname, c.relname) from pg_catalog.pg_class c join pg_catalog.pg_namespace n on n.oid = c.relnamespace where c.oid = j.object_id) as name, (select i.indisvalid from pg_catalog.pg_index i where i.indexrelid = j.object_id) as valid from sys.jobs j where j.job_id = {job}");
    let Ok(rows) = db.rows(&read).await else { return false };
    let Some(row) = rows.first().filter(|r| r.flag("known")) else { return false };
    let Some(name) = row.get("name").map(String::from) else { return true };
    if row.get("valid") != Some("f") || db.exec(&format!("drop index if exists {name}")).await.is_err() {
        return false;
    }
    db.rows(&read).await.is_ok_and(|rows| rows.first().is_some_and(|r| r.get("name").is_none()))
}

/// Whether DSQL ended a transaction for a conflict with another (SQLSTATE 40001, `OC000` for rows,
/// `OC001` for the schema), which a retry may get past.
pub(crate) fn conflicted(e: &Error) -> bool {
    e.code.as_deref() == Some("40001")
}

/// The same ASYNC keyword determines both how we parse a statement and how we run it.
fn async_job(statement: &Statement) -> Option<Job> {
    match crate::sql::head(statement, 3).as_str() {
        "CREATE INDEX ASYNC" => Some(Job::Index),
        "CREATE UNIQUE INDEX" if crate::sql::head(statement, 4) == "CREATE UNIQUE INDEX ASYNC" => Some(Job::Index),
        // Never skip a returned job because the server accepted syntax the local grammar can't read.
        "ALTER TABLE ASYNC" if pg_alter_table(statement).is_none_or(|a| a.asynchronous) => Some(Job::Validation),
        _ => None,
    }
}

fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// The tag every shadow cluster carries, by which a person (or a cleanup) finds the ones a run
/// cut off before it could delete them.
pub(crate) const SHADOW_TAG: (&str, &str) = ("reylo", "shadow");

/// How long a new cluster may take to become active: about 5 seconds as measured, so this is
/// a bound for a slow region, not an estimate.
const ACTIVE_WITHIN: std::time::Duration = std::time::Duration::from_secs(180);

/// DSQL's control plane in one region, over the credentials the login token is signed with. Each
/// cluster it made and has not deleted is deleted when it is dropped, so that a run that fails or
/// is stopped part way leaves none behind.
pub struct ControlPlane {
    region: String,
    host: String,
    agent: ureq::Agent,
    made: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

impl ControlPlane {
    pub(crate) fn new(region: &str) -> ControlPlane {
        let agent = ureq::Agent::config_builder().http_status_as_error(false).timeout_global(Some(std::time::Duration::from_secs(60))).build().new_agent();
        ControlPlane { region: region.to_string(), host: format!("dsql.{region}.api.aws"), agent, made: Default::default() }
    }

    pub(crate) fn region(&self) -> &str {
        &self.region
    }

    async fn call(&self, method: &'static str, path: String, body: String) -> Result<serde_json::Value, Error> {
        let (agent, host, region) = (self.agent.clone(), self.host.clone(), self.region.clone());
        tokio::task::spawn_blocking(move || call(&agent, &host, &region, method, &path, &body)).await.map_err(|e| Error::new(e.to_string()))?
    }

    /// A new cluster, active, tagged as a shadow: its identifier and endpoint.
    pub(crate) async fn create(&self) -> Result<(String, String), Error> {
        let body = serde_json::json!({ "deletionProtectionEnabled": false, "tags": { SHADOW_TAG.0: SHADOW_TAG.1 }, "clientToken": crate::db::random_name() }).to_string();
        let made = self.call("POST", "/cluster".into(), body).await?;
        let id = made.get("identifier").and_then(|v| v.as_str()).ok_or_else(|| Error::new("DSQL didn't return a cluster identifier".into()))?.to_string();
        self.made.lock().unwrap_or_else(|e| e.into_inner()).push(id.clone());
        let started = std::time::Instant::now();
        loop {
            let got = self.call("GET", format!("/cluster/{id}"), String::new()).await?;
            match got.get("status").and_then(|v| v.as_str()) {
                Some("ACTIVE") => {
                    let endpoint = got.get("endpoint").and_then(|v| v.as_str()).map(String::from).unwrap_or_else(|| format!("{id}.dsql.{}.on.aws", self.region));
                    return Ok((id, endpoint));
                }
                Some("CREATING") | Some("UPDATING") | None => {}
                Some(other) => {
                    self.delete(&id).await;
                    return Err(Error::new(format!("the temporary cluster {id} became {other} instead of active")));
                }
            }
            if started.elapsed() > ACTIVE_WITHIN {
                self.delete(&id).await;
                return Err(Error::new(format!("the temporary cluster {id} wasn't active after {} seconds", ACTIVE_WITHIN.as_secs())));
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
    }

    /// Asks for a cluster's deletion, which DSQL finishes on its own in about two minutes.
    pub(crate) async fn delete(&self, id: &str) {
        if self.call("DELETE", format!("/cluster/{id}?client-token={}", crate::db::random_name()), String::new()).await.is_ok() {
            self.made.lock().unwrap_or_else(|e| e.into_inner()).retain(|m| m != id);
        }
    }
}

impl Drop for ControlPlane {
    fn drop(&mut self) {
        let left = std::mem::take(&mut *self.made.lock().unwrap_or_else(|e| e.into_inner()));
        for id in left {
            if let Err(e) = call(&self.agent, &self.host, &self.region, "DELETE", &format!("/cluster/{id}?client-token={}", crate::db::random_name()), "") {
                eprintln!("reylo: couldn't delete the temporary DSQL cluster {id} ({e})\n  Delete it yourself:\n    aws dsql delete-cluster --identifier {id} --region {}", self.region);
            }
        }
    }
}

/// One signed request to the control plane, waited for.
fn call(agent: &ureq::Agent, host: &str, region: &str, method: &str, path: &str, body: &str) -> Result<serde_json::Value, Error> {
    let credentials = reylo_engine::dsql::credentials(&|key| std::env::var(key).ok()).map_err(Error::new)?;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    // DSQL's control plane takes a request's idempotency token in its query, as DELETE's client-token.
    let (bare, query) = path.split_once('?').unwrap_or((path, ""));
    let pairs: Vec<(&str, &str)> = query.split('&').filter(|p| !p.is_empty()).map(|p| p.split_once('=').unwrap_or((p, ""))).collect();
    let headers = reylo_engine::dsql::sign_request(method, host, bare, &pairs, body, region, &credentials, now);
    let url = format!("https://{host}{path}");
    let sent = match method {
        "POST" => {
            let mut request = agent.post(&url).header("content-type", "application/json");
            for (k, v) in &headers {
                request = request.header(k, v);
            }
            request.send(body.as_bytes())
        }
        _ => {
            let mut request = if method == "DELETE" { agent.delete(&url) } else { agent.get(&url) };
            for (k, v) in &headers {
                request = request.header(k, v);
            }
            request.call()
        }
    };
    let mut response = sent.map_err(|e| Error::new(format!("couldn't reach the DSQL API: {e}")))?;
    let status = response.status().as_u16();
    let text = response.body_mut().read_to_string().unwrap_or_default();
    let value: serde_json::Value = serde_json::from_str(&text).unwrap_or(serde_json::Value::Null);
    if !(200..300).contains(&status) {
        let message = value.get("message").or_else(|| value.get("Message")).and_then(|m| m.as_str()).unwrap_or(text.as_str());
        let what = match method {
            "POST" => "create",
            "DELETE" => "delete",
            _ => "read",
        };
        return Err(Error::new(format!("DSQL refused to {what} a temporary cluster ({status}): {message}")));
    }
    Ok(value)
}

/// A statement Aurora DSQL refuses, before any of it runs: the statement as a person finds it, why,
/// and what to write instead where DSQL has a form of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub statement: String,
    pub why: String,
    pub instead: Option<&'static str>,
}

/// The column types DSQL stores, as `sys.supported_datatypes()` lists them (`supported_in_table`),
/// by their catalog names and the SQL spellings that name them. A domain over one of them is stored
/// too, and is checked where it is made.
const TYPES: &[&str] = &[
    "bool", "boolean", "bpchar", "char", "character", "bytea", "cidr", "date", "float4", "real", "float8", "double", "float", "inet", "int2", "smallint", "int4", "int", "integer", "int8", "bigint",
    "interval", "json", "jsonb", "macaddr", "macaddr8", "name", "numeric", "decimal", "oid", "oidvector", "text", "time", "timetz", "timestamp", "timestamptz", "uuid", "varchar",
];

/// Check DSQL's documented ASYNC syntax and the refusals measured in `tests/dsql/capabilities.json`.
/// A statement this can't read is left to the server.
pub fn refusals(sql: &str) -> Vec<Refusal> {
    let mut domains: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for statement in split_statements(sql, Dialect::Postgres) {
        let shown = statement.text.trim().to_string();
        let refuse = |why: String, instead: Option<&'static str>| Refusal { statement: shown.clone(), why, instead };
        let (text, is_async) = without_async(&statement);
        let Ok(parsed) = syntax::postgres::parse(&text, 0) else { continue };
        for raw in &parsed.protobuf.stmts {
            let Some(node) = raw.stmt.as_ref().and_then(|n| n.node.as_ref()) else { continue };
            if let N::CreateDomainStmt(d) = node {
                domains.extend(d.domainname.last().and_then(string).map(str::to_lowercase));
            }
            out.extend(refused(node, is_async, &domains).into_iter().map(|(why, instead)| refuse(why, instead)));
        }
    }
    out
}

use syntax::postgres::protobuf::{node::Node as N, AlterDomainType, AlterTableType as At, ConstrType, ObjectType, SortByDir, SortByNulls, TransactionStmtKind};

/// `TRIGGER_TYPE_TRUNCATE` of Postgres's `pg_trigger.h`, the bit of `CreateTrigStmt::events` for `ON TRUNCATE`.
const TRIGGER_TYPE_TRUNCATE: i32 = 1 << 5;

/// The statement's text with the DSQL keyword `async` left out, which the
/// parser, Postgres's own grammar, does not read, and whether it had one.
fn without_async(statement: &Statement) -> (String, bool) {
    if async_job(statement).is_none() {
        return (statement.text.clone(), false);
    }
    let token = statement.tokens.iter().find(|t| t.text.eq_ignore_ascii_case("async")).expect("an async token");
    // The token's span in the statement's text, which starts where its first token does.
    let base = statement.tokens.first().map_or(0, |t| t.start);
    let (start, end) = (token.start - base, token.end - base);
    let mut text = statement.text.clone();
    if text.get(start..end).is_some_and(|word| word.eq_ignore_ascii_case("async")) {
        text.replace_range(start..end, &" ".repeat(end - start));
    }
    (text, true)
}

fn string(node: &syntax::postgres::protobuf::Node) -> Option<&str> {
    match &node.node {
        Some(N::String(s)) => Some(s.sval.as_str()),
        _ => None,
    }
}

fn is(value: i32, expected: impl Into<i32>) -> bool {
    value == expected.into()
}

/// What DSQL refuses of one statement, with what to write instead.
fn refused(node: &N, is_async: bool, domains: &[String]) -> Vec<(String, Option<&'static str>)> {
    let mut out: Vec<(String, Option<&'static str>)> = Vec::new();
    let mut no = |why: &str, instead: Option<&'static str>| out.push((why.to_string(), instead));
    match node {
        // RENAME and SET SCHEMA have their own nodes. No ALTER TABLE action other than a
        // single validation takes ASYNC, whatever node Postgres uses for it.
        _ if is_async && !matches!(node, N::IndexStmt(_)) => {
            if !matches!(node, N::AlterTableStmt(a) if crate::sql::single_validation(a)) {
                no("ALTER TABLE ASYNC takes one VALIDATE CONSTRAINT action. Put each validation in its own migration. Omit ASYNC for other actions", None);
            }
        }
        N::CreateStmt(c) => {
            let persistence = c.relation.as_ref().map(|r| r.relpersistence.as_str()).unwrap_or("p");
            if persistence == "t" {
                no("DSQL has no temporary tables", None);
            }
            if persistence == "u" {
                no("DSQL has no unlogged tables", None);
            }
            if !c.inh_relations.is_empty() {
                no("DSQL has no table inheritance (INHERITS)", None);
            }
            if c.partspec.is_some() || c.partbound.is_some() {
                no("DSQL has no partitioned tables", None);
            }
            if !c.tablespacename.is_empty() {
                no("DSQL has no tablespaces", None);
            }
            if !c.options.is_empty() {
                no("DSQL takes no storage parameters on a table (WITH (…))", None);
            }
            for element in &c.table_elts {
                match &element.node {
                    Some(N::ColumnDef(column)) => out.extend(column_refused(column, domains, false)),
                    Some(N::Constraint(k)) => out.extend(constraint_refused(k)),
                    _ => {}
                }
            }
        }
        N::IndexStmt(i) => {
            if !is_async {
                no(
                    if i.concurrent { "DSQL builds an index concurrently only as CREATE INDEX ASYNC" } else { "DSQL builds an index only as CREATE INDEX ASYNC" },
                    Some("create index async <name> on <table> (<columns>)"),
                );
            }
            if !i.access_method.is_empty() && i.access_method != "btree" {
                no(&format!("DSQL builds no {} index: its indexes are its own B-tree, which no USING names", i.access_method), None);
            }
            if !i.options.is_empty() {
                no("DSQL takes no storage parameters on an index (WITH (…))", None);
            }
            if !i.table_space.is_empty() {
                no("DSQL has no tablespaces", None);
            }
            if i.relation.as_ref().is_some_and(|r| !r.inh) {
                no("DSQL takes no ONLY on CREATE INDEX", None);
            }
            for param in &i.index_params {
                let Some(N::IndexElem(e)) = &param.node else { continue };
                if !is(e.ordering, SortByDir::SortbyDefault) || !is(e.nulls_ordering, SortByNulls::SortbyNullsDefault) {
                    no("DSQL takes no sort order (ASC, DESC, NULLS FIRST or LAST) on an index key", None);
                }
                if !e.opclass.is_empty() {
                    no("DSQL takes no operator class on an index key", None);
                }
                if !e.collation.is_empty() {
                    no("DSQL has the C collation alone, and takes no COLLATE", None);
                }
            }
        }
        N::CreateSeqStmt(s) => {
            if s.sequence.as_ref().is_some_and(|r| r.relpersistence == "u") {
                no("DSQL has no unlogged sequences", None);
            }
            out.extend(sequence_cache(&s.options));
        }
        N::CreateTableAsStmt(c) => {
            if is(c.objtype, ObjectType::ObjectMatview) {
                no("DSQL has no materialized views", None);
            } else {
                no("DSQL has no CREATE TABLE … AS or SELECT … INTO: make the table, then insert into it what the query selects", None);
            }
        }
        N::RefreshMatViewStmt(_) => no("DSQL has no materialized views", None),
        N::CompositeTypeStmt(_) | N::CreateEnumStmt(_) | N::CreateRangeStmt(_) => no("DSQL has no types of a user's but domains (CREATE TYPE): a text column with a check constraint, or a domain over text, holds the labels of an enum", None),
        N::AlterEnumStmt(_) | N::AlterTypeStmt(_) => no("DSQL has no types of a user's but domains (ALTER TYPE)", None),
        N::DefineStmt(d) => no(
            match ObjectType::try_from(d.kind).unwrap_or(ObjectType::Undefined) {
                ObjectType::ObjectAggregate => "DSQL has no aggregates of a user's",
                ObjectType::ObjectOperator => "DSQL has no operators of a user's",
                ObjectType::ObjectCollation => "DSQL has the C collation alone, and makes no other",
                ObjectType::ObjectTsconfiguration | ObjectType::ObjectTsdictionary | ObjectType::ObjectTsparser | ObjectType::ObjectTstemplate => "DSQL has no text search",
                _ => "DSQL has no types of a user's but domains (CREATE TYPE)",
            },
            None,
        ),
        N::CreateDomainStmt(d) => {
            if let Some(t) = &d.type_name {
                out.extend(type_refused(t, domains));
            }
            if d.coll_clause.is_some() {
                out.push(("DSQL has the C collation alone, and takes no COLLATE".into(), None));
            }
        }
        N::AlterDomainStmt(d) if matches!(AlterDomainType::try_from(d.subtype), Ok(AlterDomainType::AdSetNotNull | AlterDomainType::AdDropNotNull)) => no("DSQL refuses ALTER DOMAIN … SET NOT NULL and DROP NOT NULL", None),
        N::CreateFunctionStmt(f) => {
            let language = f.options.iter().find_map(|o| match &o.node {
                Some(N::DefElem(d)) if d.defname == "language" => d.arg.as_deref().and_then(string).map(str::to_lowercase),
                _ => None,
            });
            if let Some(language) = language.filter(|l| l != "sql" && l != "plpgsql") {
                out.push((format!("DSQL runs functions in SQL and PL/pgSQL alone, not {language}"), None));
            }
        }
        N::CreateTrigStmt(t) if t.events & TRIGGER_TYPE_TRUNCATE != 0 => no("DSQL has no TRUNCATE triggers: use a DELETE trigger", None),
        N::CreateEventTrigStmt(_) => no("DSQL has no event triggers", None),
        N::ViewStmt(v) if v.view.as_ref().is_some_and(|r| r.relpersistence == "t") => no("DSQL has no temporary views", None),
        N::RenameStmt(r) if is(r.rename_type, ObjectType::ObjectType) || is(r.rename_type, ObjectType::ObjectPolicy) => {
            no(if is(r.rename_type, ObjectType::ObjectPolicy) { "DSQL has no row-level security" } else { "DSQL has no types of a user's but domains" }, None)
        }
        N::DropStmt(d) if is(d.remove_type, ObjectType::ObjectType) => no("DSQL has no types of a user's but domains", None),
        N::DropStmt(d) if is(d.remove_type, ObjectType::ObjectPolicy) => no("DSQL has no row-level security", None),
        N::RuleStmt(_) => no("DSQL has no rules", None),
        N::CreatePolicyStmt(_) | N::AlterPolicyStmt(_) => no("DSQL has no row-level security", None),
        N::CreateExtensionStmt(_) | N::AlterExtensionStmt(_) | N::CreatePlangStmt(_) => no("DSQL has no extensions", None),
        N::CreatePublicationStmt(_) | N::AlterPublicationStmt(_) | N::CreateSubscriptionStmt(_) | N::AlterSubscriptionStmt(_) => no("DSQL has no logical replication", None),
        N::CreateFdwStmt(_) | N::CreateForeignServerStmt(_) | N::CreateForeignTableStmt(_) | N::CreateUserMappingStmt(_) | N::ImportForeignSchemaStmt(_) => no("DSQL has no foreign data wrappers", None),
        N::CreateCastStmt(_) => no("DSQL has no casts of a user's", None),
        N::CreateConversionStmt(_) => no("DSQL has no conversions of a user's", None),
        N::CreateAmStmt(_) | N::CreateOpClassStmt(_) | N::CreateOpFamilyStmt(_) => no("DSQL has no access methods or operator classes of a user's", None),
        N::CreateTableSpaceStmt(_) | N::AlterTableSpaceOptionsStmt(_) | N::AlterTableMoveAllStmt(_) => no("DSQL has no tablespaces", None),
        N::CreateTransformStmt(_) => no("DSQL has no transforms", None),
        N::CreatedbStmt(_) | N::DropdbStmt(_) => no("A DSQL cluster has one database, postgres, and makes no other", None),
        N::AlterDatabaseStmt(_) | N::AlterDatabaseSetStmt(_) | N::AlterDatabaseRefreshCollStmt(_) => no("DSQL refuses ALTER DATABASE", Some("alter role <role> set <setting> = <value>")),
        N::TruncateStmt(_) => no("DSQL has no TRUNCATE: a delete removes the rows, at most 3,000 a transaction", None),
        N::VacuumStmt(v) if v.is_vacuumcmd => no("DSQL has no VACUUM: it maintains its storage itself", None),
        N::RepackStmt(_) => no("DSQL has no CLUSTER", None),
        N::ReindexStmt(_) => no("DSQL has no REINDEX", None),
        N::LockStmt(_) => no("DSQL has no LOCK TABLE: it takes no locks, and a conflict fails at commit", None),
        N::ListenStmt(_) | N::NotifyStmt(_) | N::UnlistenStmt(_) => no("DSQL has no LISTEN or NOTIFY", None),
        N::DeclareCursorStmt(_) => no("DSQL has no cursors", None),
        N::DiscardStmt(_) => no("DSQL has no DISCARD", None),
        N::PrepareStmt(_) => no("DSQL has no SQL-level PREPARE", None),
        N::SecLabelStmt(_) => no("DSQL has no security labels", None),
        N::TransactionStmt(t) if matches!(TransactionStmtKind::try_from(t.kind), Ok(TransactionStmtKind::TransStmtPrepare | TransactionStmtKind::TransStmtCommitPrepared | TransactionStmtKind::TransStmtRollbackPrepared)) => {
            no("DSQL has no prepared transactions", None)
        }
        N::DropStmt(d) if d.concurrent => no("DSQL refuses DROP INDEX CONCURRENTLY", Some("drop index <name>")),
        N::DropStmt(d) if is(d.remove_type, ObjectType::ObjectDomain) && d.behavior == 2 => no("DSQL refuses DROP DOMAIN … CASCADE", None),
        N::GrantStmt(g) if is(g.objtype, ObjectType::ObjectDatabase) || is(g.objtype, ObjectType::ObjectType) || is(g.objtype, ObjectType::ObjectDomain) => {
            no("DSQL takes no grant on a database, a type or a domain", None)
        }
        N::GrantStmt(g) if is(g.objtype, ObjectType::ObjectSchema) && g.objects.iter().any(|o| string(o) == Some("public")) => {
            no("DSQL refuses grants on its public schema, which is the system's: make a schema of your own and grant on it", None)
        }
        N::AlterTableStmt(a) => {
            for cmd in &a.cmds {
                let Some(N::AlterTableCmd(c)) = &cmd.node else { continue };
                out.extend(alter_refused(c, domains));
            }
        }
        _ => {}
    }
    out
}

/// What DSQL refuses of one action of an ALTER TABLE.
fn alter_refused(c: &syntax::postgres::protobuf::AlterTableCmd, domains: &[String]) -> Vec<(String, Option<&'static str>)> {
    let kind = At::try_from(c.subtype).unwrap_or(At::Undefined);
    let one = |why: &str, instead: Option<&'static str>| vec![(why.to_string(), instead)];
    match kind {
        At::AtAddColumn => match c.def.as_deref().and_then(|d| d.node.as_ref()) {
            Some(N::ColumnDef(column)) => column_refused(column, domains, true),
            _ => vec![],
        },
        At::AtAddConstraint => match c.def.as_deref().and_then(|d| d.node.as_ref()) {
            Some(N::Constraint(k)) => match ConstrType::try_from(k.contype).unwrap_or(ConstrType::Undefined) {
                ConstrType::ConstrForeign | ConstrType::ConstrCheck if k.skip_validation => vec![],
                ConstrType::ConstrForeign => one("DSQL adds a foreign key to a table only NOT VALID", Some("alter table <table> add constraint <name> foreign key (…) references <table> (…) not valid")),
                ConstrType::ConstrCheck => one("DSQL adds a check constraint to a table only NOT VALID", Some("alter table <table> add constraint <name> check (…) not valid")),
                ConstrType::ConstrPrimary => one("DSQL adds no primary key to a table that exists: it is made with the table", None),
                ConstrType::ConstrUnique => one("DSQL adds no unique constraint to a table that exists", Some("create unique index async <name> on <table> (<columns>)")),
                ConstrType::ConstrExclusion => one("DSQL has no exclusion constraints", None),
                _ => one("DSQL refuses this ALTER TABLE … ADD CONSTRAINT", None),
            },
            _ => vec![],
        },
        At::AtValidateConstraint => one("DSQL validates a constraint only with ALTER TABLE ASYNC", Some("alter table async <table> validate constraint <name>")),
        At::AtAlterColumnType => one("DSQL changes no column's type (ALTER COLUMN … TYPE): add a column of the new type, copy the values over in batches of at most 3,000 rows, and drop the old one", None),
        At::AtSetNotNull => one("DSQL refuses ALTER COLUMN … SET NOT NULL", Some("alter table <table> add constraint <name> check (<column> is not null) not valid")),
        At::AtSetStatistics => one("DSQL refuses ALTER COLUMN … SET STATISTICS", None),
        At::AtSetCompression => one("DSQL refuses ALTER COLUMN … SET COMPRESSION", None),
        At::AtEnableRowSecurity | At::AtDisableRowSecurity | At::AtForceRowSecurity | At::AtNoForceRowSecurity => one("DSQL has no row-level security", None),
        At::AtReplicaIdentity => one("DSQL has no replica identity", None),
        At::AtSetLogged | At::AtSetUnLogged => one("DSQL refuses SET LOGGED and SET UNLOGGED", None),
        At::AtSetTableSpace => one("DSQL has no tablespaces", None),
        At::AtSetRelOptions | At::AtResetRelOptions | At::AtReplaceRelOptions => one("DSQL takes no storage parameters on a table", None),
        At::AtClusterOn | At::AtDropCluster => one("DSQL has no CLUSTER", None),
        At::AtAddInherit | At::AtDropInherit => one("DSQL has no table inheritance", None),
        At::AtAttachPartition | At::AtDetachPartition | At::AtDetachPartitionFinalize => one("DSQL has no partitioned tables", None),
        At::AtAddIndexConstraint => one("DSQL adds no constraint over an index (… USING INDEX)", None),
        _ => vec![],
    }
}

/// What DSQL refuses of a column: its type, its collation, and, added to a table that exists, any
/// constraint or default (`added`).
fn column_refused(column: &syntax::postgres::protobuf::ColumnDef, domains: &[String], added: bool) -> Vec<(String, Option<&'static str>)> {
    let mut out = Vec::new();
    if let Some(t) = &column.type_name {
        out.extend(type_refused(t, domains));
    }
    if column.coll_clause.is_some() {
        out.push(("DSQL has the C collation alone, and takes no COLLATE".into(), None));
    }
    if added && (!column.constraints.is_empty() || column.raw_default.is_some() || column.is_not_null) {
        out.push((
            format!("DSQL adds a column ({}) to a table only bare, with no default, NOT NULL, key, check or identity: add it bare, then set its default in a migration of its own", column.colname),
            None,
        ));
        return out;
    }
    for k in &column.constraints {
        let Some(N::Constraint(k)) = &k.node else { continue };
        if is(k.contype, ConstrType::ConstrIdentity) {
            out.extend(sequence_cache(&k.options).into_iter().map(|(why, instead)| (why.replace("a sequence", "an identity column"), instead)));
            let bigint = column.type_name.as_ref().and_then(|t| t.names.last()).and_then(string) == Some("int8");
            if !bigint {
                out.push((format!("DSQL makes an identity column ({}) only of type bigint", column.colname), Some("bigint generated by default as identity (cache 1)")));
            }
        }
        if is(k.contype, ConstrType::ConstrGenerated) && k.generated_kind == "v" {
            out.push(("DSQL is Postgres 16, which has no virtual generated columns".into(), Some("generated always as (…) stored")));
        }
        if is(k.contype, ConstrType::ConstrDefault) && k.raw_expr.as_deref().is_some_and(has_sublink) {
            out.push(("DSQL takes no subquery in a column's default".into(), None));
        }
        out.extend(constraint_refused(k));
    }
    out
}

fn has_sublink(node: &syntax::postgres::protobuf::Node) -> bool {
    format!("{node:?}").contains("SubLink(")
}

/// What DSQL refuses of a constraint written in CREATE TABLE.
fn constraint_refused(k: &syntax::postgres::protobuf::Constraint) -> Vec<(String, Option<&'static str>)> {
    let mut out = Vec::new();
    if is(k.contype, ConstrType::ConstrExclusion) {
        out.push(("DSQL has no exclusion constraints".into(), None));
    }
    if (is(k.contype, ConstrType::ConstrPrimary) || is(k.contype, ConstrType::ConstrUnique)) && !k.options.is_empty() {
        out.push(("DSQL takes no storage parameters on a key's index".into(), None));
    }
    out
}

/// What DSQL refuses of a column's or a domain's type: one it does not store, an array, or `serial`.
fn type_refused(t: &syntax::postgres::protobuf::TypeName, domains: &[String]) -> Vec<(String, Option<&'static str>)> {
    let Some(name) = t.names.last().and_then(string).map(str::to_lowercase) else { return vec![] };
    if matches!(name.as_str(), "serial" | "serial4" | "bigserial" | "serial8" | "smallserial" | "serial2") {
        return vec![(format!("DSQL has no {name}: its sequences are made with an explicit cache"), Some("bigint generated by default as identity (cache 1) primary key"))];
    }
    if !t.array_bounds.is_empty() {
        return vec![(format!("DSQL stores no array in a column ({name}[]): a jsonb column, or a table of one row per element, holds the elements"), None)];
    }
    let schema = (t.names.len() > 1).then(|| t.names.first().and_then(string)).flatten();
    let builtin = matches!(schema, None | Some("pg_catalog")) && TYPES.contains(&name.as_str());
    if builtin || (schema.is_none() || schema == Some("public")) && domains.contains(&name) {
        return vec![];
    }
    if schema.is_none() && !TYPES.contains(&name.as_str()) && !KNOWN_UNSTORED.contains(&name.as_str()) {
        // A domain of another statement's, which DSQL refuses where it is made if it must.
        return vec![];
    }
    vec![(format!("DSQL stores no column of type {name}"), None)]
}

/// The built-in and extension types DSQL does not store, which `sys.supported_datatypes()` lists
/// as not supported in a table, or which no extension can make there.
const KNOWN_UNSTORED: &[&str] = &[
    "money", "xml", "point", "box", "line", "lseg", "circle", "path", "polygon", "bit", "varbit", "tsvector", "tsquery", "int4range", "int8range", "numrange", "tsrange", "tstzrange", "daterange",
    "int4multirange", "int8multirange", "nummultirange", "tsmultirange", "tstzmultirange", "datemultirange", "regclass", "regtype", "regproc", "regprocedure", "regoper", "regoperator", "regnamespace",
    "regrole", "regconfig", "regdictionary", "regcollation", "pg_lsn", "pg_snapshot", "txid_snapshot", "xid", "xid8", "cid", "tid", "int2vector", "jsonpath", "pg_node_tree", "aclitem", "citext",
    "vector", "halfvec", "sparsevec", "hstore", "ltree", "geometry", "geography",
];

/// DSQL's sequences, and the identity columns made over one, need an explicit cache: 1, or 65536
/// and more.
fn sequence_cache(options: &[syntax::postgres::protobuf::Node]) -> Vec<(String, Option<&'static str>)> {
    let cache = options.iter().find_map(|o| match &o.node {
        Some(N::DefElem(d)) if d.defname == "cache" => Some(match d.arg.as_deref().and_then(|a| a.node.as_ref()) {
            Some(N::Integer(i)) => i64::from(i.ival),
            Some(N::Float(f)) => f.fval.parse().unwrap_or(0),
            _ => 0,
        }),
        _ => None,
    });
    match cache {
        Some(1) => vec![],
        Some(n) if n >= 65536 => vec![],
        Some(n) => vec![(format!("DSQL takes a sequence's cache of 1 or of 65536 and more, not {n}"), Some("cache 1"))],
        None => vec![("DSQL makes a sequence only with an explicit cache".into(), Some("cache 1"))],
    }
}

/// A check or foreign key the target wants valid. Keep the SQL spelling of each name:
/// an identifier can itself contain spaces, dots or keywords.
struct Addition<'a> {
    table: &'a str,
    constraint: &'a str,
    name: &'a str,
    references: Option<&'a str>,
}

impl Addition<'_> {
    fn validation(&self) -> String {
        format!("alter table async {} validate constraint {}", self.table, self.name)
    }

    fn steps(&self) -> [String; 2] {
        [format!("alter table {} add {} not valid", self.table, self.constraint), self.validation()]
    }
}

fn addition(statement: &str) -> Option<Addition<'_>> {
    let text = statement.trim().trim_end_matches(';');
    if !text.to_ascii_lowercase().starts_with("alter table ") {
        return None;
    }
    let tokens = crate::sql::tokenize(text, Dialect::Postgres);
    if matches!(tokens.as_slice(), [.., n, v] if n.upper() == "NOT" && v.upper() == "VALID") {
        return None;
    }
    let at = tokens.windows(2).position(|w| w[0].upper() == "ADD" && w[1].upper() == "CONSTRAINT")?;
    let [add, constraint, name, kind, ..] = &tokens[at..] else { return None };
    let references = match kind.upper().as_str() {
        "CHECK" => None,
        "FOREIGN" => {
            let start = tokens.iter().position(|t| t.upper() == "REFERENCES")? + 1;
            Some(relation_name(text, &tokens[start..])?)
        }
        _ => return None,
    };
    Some(Addition {
        table: text[tokens[1].end..add.start].trim(),
        constraint: &text[constraint.start..],
        name: &text[name.start..name.end],
        references,
    })
}

/// A separate validation, including a constraint added NOT VALID in an earlier migration.
fn validation(statement: &str) -> Option<String> {
    let text = statement.trim().trim_end_matches(';');
    if !text.to_ascii_lowercase().starts_with("alter table ") {
        return None;
    }
    let statements = split_statements(text, Dialect::Postgres);
    let [s] = statements.as_slice() else { return None };
    let a = pg_alter_table(s)?;
    (!a.asynchronous && a.validation.is_some()).then(|| format!("alter table async {}", &text[s.tokens[2].start..]))
}

fn planned(statement: &str) -> String {
    let lower = statement.trim_start().to_ascii_lowercase();
    let tokens = lower.split_whitespace().collect::<Vec<_>>();
    if matches!(tokens.as_slice(), ["create", "index", ..] | ["create", "unique", "index", ..]) {
        return index_async(statement);
    }
    statement.to_string()
}

/// `create [unique] index` as DSQL builds one: `async` after `index` (in place of `concurrently`),
/// and the header's `only` and `using btree_index` (or `btree`) left out. Only those words of the
/// header go, each with the space after it: the rest, the keys and the predicate with every string
/// in them, is kept as written.
fn index_async(statement: &str) -> String {
    let tokens = crate::sql::tokenize(statement, Dialect::Postgres);
    let word = |at: usize, w: &str| tokens.get(at).is_some_and(|t| t.kind == crate::sql::TokenKind::Word && t.text.eq_ignore_ascii_case(w));
    let Some(index) = (0..tokens.len()).find(|&at| word(at, "index")) else { return statement.to_string() };
    // The header ends at the first parenthesis: the keys.
    let keys = tokens.iter().position(|t| t.text == "(").unwrap_or(tokens.len());
    let mut cut: Vec<(usize, usize)> = Vec::new();
    let through = |at: usize| (tokens[at].start, tokens.get(at + 1).map_or(tokens[at].end, |next| next.start));
    if word(index + 1, "concurrently") || word(index + 1, "async") {
        cut.push(through(index + 1));
    }
    for at in index + 1..keys {
        if word(at, "only") && word(at - 1, "on") {
            cut.push(through(at));
        }
        if word(at, "using") && (word(at + 1, "btree_index") || word(at + 1, "btree")) {
            cut.push((tokens[at].start, tokens.get(at + 2).map_or(tokens[at + 1].end, |next| next.start)));
        }
    }
    let mut out = format!("{} async", &statement[..tokens[index].end]);
    let mut from = tokens[index].end;
    for (start, end) in cut {
        out.push_str(&statement[from..start]);
        from = end;
    }
    out.push_str(&statement[from..]);
    out
}

/// A plan's statements as DSQL runs them ([`planned`]), with each foreign key the plan adds to a
/// table it also makes written into that table's `create table`, valid, as `schema.sql` writes
/// one: DSQL adds a foreign key to a table that exists only `not valid`. The tables the plan makes
/// are made in an order where each one's referenced tables come first; a key in a cycle of them
/// stays apart until all its tables exist, then is added and validated.
pub(crate) fn plan(statements: &[String]) -> Vec<String> {
    let made: Vec<(usize, &str)> = statements.iter().enumerate().filter_map(|(at, s)| created_table(s).map(|t| (at, t))).collect();
    let made_index = |name: &str| made.iter().position(|(_, t)| same_table(t, name));
    let additions: Vec<_> = statements.iter().map(|s| addition(s)).collect();
    // A validated addition either goes inside CREATE TABLE or gets its own validation below.
    let covered: std::collections::BTreeSet<_> = additions.iter().flatten().map(Addition::validation).collect();
    let mut keys: Vec<Vec<(&Addition, Option<usize>)>> = vec![Vec::new(); made.len()];
    let mut folded = vec![false; statements.len()];
    for (at, key) in additions.iter().enumerate() {
        let Some(key) = key else { continue };
        let Some(referenced) = key.references else { continue };
        let Some(own) = made_index(key.table) else { continue };
        let target = made_index(referenced).filter(|&r| r != own);
        keys[own].push((key, target));
        folded[at] = true;
    }
    // The tables in an order that makes each referenced one first, by their order in the plan
    // otherwise; those left in a cycle keep the plan's order, and their keys within it stay apart.
    let mut order: Vec<usize> = Vec::new();
    let mut placed = vec![false; made.len()];
    loop {
        let next = (0..made.len()).find(|&t| !placed[t] && keys[t].iter().all(|(_, r)| r.is_none_or(|r| placed[r])));
        let Some(t) = next else { break };
        placed[t] = true;
        order.push(t);
    }
    let cycle: Vec<usize> = (0..made.len()).filter(|&t| !placed[t]).collect();
    order.extend(&cycle);
    let mut apart: Vec<String> = Vec::new();
    let mut tables: Vec<String> = Vec::new();
    for &t in &order {
        let mut text = statements[made[t].0].to_string();
        for (key, referenced) in &keys[t] {
            let inline = referenced.is_none_or(|r| !cycle.contains(&t) || !cycle.contains(&r));
            match text.rfind(')') {
                Some(close) if inline => text = format!("{},\n  {}\n{}", text[..close].trim_end(), key.constraint, &text[close..]),
                _ => apart.extend(key.steps()),
            }
        }
        tables.push(text);
    }
    let mut tables = tables.into_iter();
    let gaps = trigger_gaps(statements);
    let mut out: Vec<String> = Vec::new();
    for (at, statement) in statements.iter().enumerate() {
        if folded[at] {
            continue;
        }
        if created_table(statement).is_some() {
            out.extend(tables.next());
            continue;
        }
        if let Some(add) = &additions[at] {
            out.extend(add.steps());
            continue;
        }
        if let Some(sql) = validation(statement) {
            if !covered.contains(&sql) {
                out.push(sql);
            }
            continue;
        }
        if let Some(split) = default_apart(statement) {
            out.extend(split);
            continue;
        }
        out.extend(gaps.get(&at).into_iter().flatten().cloned());
        out.push(planned(statement));
    }
    // A key left apart goes after every table is made.
    let last_table = out.iter().rposition(|s| created_table(s).is_some()).map_or(0, |at| at + 1);
    out.splice(last_table..last_table, apart);
    out
}

/// What a statement does to the triggers a write to a table or a view meets.
enum Touch {
    /// Makes or drops a trigger on `on`, or sets when it fires, which runs `function` where the
    /// statement names it.
    Trigger { on: String, function: Option<String> },
    /// Replaces a trigger's function.
    Function(String),
    MadeView(String),
    DroppedViews(Vec<String>),
}

fn touch(statement: &str) -> Option<Touch> {
    let parsed = syntax::postgres::parse(statement, 0).ok()?;
    let [raw] = parsed.protobuf.stmts.as_slice() else { return None };
    let relation = |r: &syntax::postgres::protobuf::RangeVar| if r.schemaname.is_empty() { quote_if_needed(&r.relname) } else { format!("{}.{}", quote_if_needed(&r.schemaname), quote_if_needed(&r.relname)) };
    let parts = |names: &[syntax::postgres::protobuf::Node]| names.iter().filter_map(string).map(quote_if_needed).collect::<Vec<_>>();
    let dropped = |object: &syntax::postgres::protobuf::Node| match &object.node {
        Some(N::List(names)) => parts(&names.items),
        _ => vec![],
    };
    match raw.stmt.as_ref()?.node.as_ref()? {
        N::CreateTrigStmt(t) => Some(Touch::Trigger { on: relation(t.relation.as_ref()?), function: Some(parts(&t.funcname).join(".")) }),
        // A trigger is dropped by its name after its table's.
        N::DropStmt(d) if is(d.remove_type, ObjectType::ObjectTrigger) => {
            let (_, on) = dropped(d.objects.first()?).split_last().map(|(name, on)| (name.clone(), on.join(".")))?;
            Some(Touch::Trigger { on, function: None })
        }
        N::AlterTableStmt(a) if a.cmds.iter().any(|c| matches!(&c.node, Some(N::AlterTableCmd(c)) if matches!(At::try_from(c.subtype), Ok(At::AtEnableTrig | At::AtDisableTrig | At::AtEnableAlwaysTrig | At::AtEnableReplicaTrig)))) => {
            Some(Touch::Trigger { on: relation(a.relation.as_ref()?), function: None })
        }
        N::CreateFunctionStmt(f) if f.replace && f.return_type.as_ref().and_then(|t| t.names.last()).and_then(string) == Some("trigger") => {
            Some(Touch::Function(parts(&f.funcname).join(".")))
        }
        N::ViewStmt(v) => Some(Touch::MadeView(relation(v.view.as_ref()?))),
        N::DropStmt(d) if is(d.remove_type, ObjectType::ObjectView) => Some(Touch::DroppedViews(d.objects.iter().map(|o| dropped(o).join(".")).collect())),
        _ => None,
    }
}

/// The comments a plan's statements take, by their place in it, where more than one of them changes
/// what a write to a table meets: DSQL commits each alone, so that a write between two may meet
/// triggers neither schema has (one of two replaced, one firing before it is switched off, an old one
/// that runs its new function), or none (one dropped to be made again, a view made again without its
/// own). A table or a view the plan itself makes has no writers yet.
fn trigger_gaps(statements: &[String]) -> std::collections::BTreeMap<usize, Vec<String>> {
    let touches: Vec<_> = statements.iter().map(|s| touch(s)).collect();
    let mut gaps: std::collections::BTreeMap<usize, Vec<String>> = Default::default();
    let mut seen: Vec<&str> = Vec::new();
    for t in &touches {
        let Some(Touch::Trigger { on, .. }) = t else { continue };
        if seen.iter().any(|s| same_table(s, on)) {
            continue;
        }
        seen.push(on);
        let made_view = touches.iter().any(|t| matches!(t, Some(Touch::MadeView(v)) if same_table(v, on)));
        let dropped_view = touches.iter().any(|t| matches!(t, Some(Touch::DroppedViews(views)) if views.iter().any(|v| same_table(v, on))));
        if statements.iter().filter_map(|s| created_table(s)).any(|made| same_table(made, on)) || made_view && !dropped_view {
            continue;
        }
        // A trigger dropped or set may run any of them: its statement doesn't say.
        let runs = |f: &str| touches.iter().flatten().any(|t| matches!(t, Touch::Trigger { on: table, function } if same_table(table, on) && function.as_ref().is_none_or(|g| same_table(f, g))));
        let mut changes = touches.iter().enumerate().filter(|(_, t)| match t {
            Some(Touch::Trigger { on: table, .. }) => same_table(table, on),
            Some(Touch::Function(f)) => runs(f),
            Some(Touch::MadeView(v)) => same_table(v, on),
            _ => false,
        });
        if let (Some((first, _)), Some(_)) = (changes.next(), changes.next()) {
            gaps.entry(first).or_default().push(format!("-- Aurora DSQL commits each migration on its own: until the last of these runs, a write to {on} may meet neither its old triggers nor its new ones"));
        }
    }
    gaps
}

/// The table a `create table` makes, as it names it.
fn created_table(statement: &str) -> Option<&str> {
    let text = statement.trim_start();
    if !text.to_ascii_lowercase().starts_with("create table ") {
        return None;
    }
    let tokens = crate::sql::tokenize(text, Dialect::Postgres);
    let at = if tokens.get(2).is_some_and(|t| t.upper() == "IF") { 5 } else { 2 };
    relation_name(text, tokens.get(at..)?)
}

/// Keep a quoted identifier (including its case and spaces) intact in the later ALTER TABLE.
fn relation_name<'a>(text: &'a str, tokens: &[crate::sql::Token]) -> Option<&'a str> {
    let first = tokens.first()?;
    let last = if tokens.get(1).is_some_and(|t| t.text == ".") { tokens.get(2)? } else { first };
    Some(&text[first.start..last.end])
}

/// Whether two names of a table name the same one, `public.` written or not.
fn same_table(a: &str, b: &str) -> bool {
    let bare = |n: &str| n.strip_prefix("public.").unwrap_or(n).trim_matches('"').to_string();
    bare(a) == bare(b)
}

/// `alter table <t> add column <c> <type> default <e>`, which DSQL refuses, as the column added bare
/// and its default set after, each a statement of its own, with a comment that the rows already in
/// the table keep null: DSQL adds a column only bare, and a default set after it fills no row.
/// `None` for any other statement, and for a column with a constraint beside its default, which
/// DSQL can't add at all.
fn default_apart(statement: &str) -> Option<Vec<String>> {
    let text = statement.trim().trim_end_matches(';');
    let parsed = syntax::postgres::parse(text, 0).ok()?;
    let [raw] = parsed.protobuf.stmts.as_slice() else { return None };
    let Some(N::AlterTableStmt(a)) = raw.stmt.as_ref().and_then(|n| n.node.as_ref()) else { return None };
    let [cmd] = a.cmds.as_slice() else { return None };
    let Some(N::AlterTableCmd(c)) = &cmd.node else { return None };
    if !is(c.subtype, At::AtAddColumn) {
        return None;
    }
    let Some(N::ColumnDef(column)) = c.def.as_deref().and_then(|d| d.node.as_ref()) else { return None };
    let [k] = column.constraints.as_slice() else { return None };
    let Some(N::Constraint(k)) = &k.node else { return None };
    if !is(k.contype, ConstrType::ConstrDefault) || column.is_not_null {
        return None;
    }
    let at = usize::try_from(k.location).ok()?;
    let (bare, rest) = (text.get(..at)?.trim_end(), text.get(at..)?);
    let expression = rest.get("default".len()..)?.trim();
    let relation = a.relation.as_ref()?;
    let name = if relation.schemaname.is_empty() { quote_if_needed(&relation.relname) } else { format!("{}.{}", quote_if_needed(&relation.schemaname), quote_if_needed(&relation.relname)) };
    let column_name = quote_if_needed(&column.colname);
    Some(vec![
        format!("-- Aurora DSQL adds a column only bare: the rows {name} already holds keep null in {column_name}, which the default fills for the rows written after"),
        bare.to_string(),
        format!("alter table {name} alter column {column_name} set default {expression}"),
    ])
}

fn quote_if_needed(name: &str) -> String {
    if !name.is_empty() && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_') && !name.as_bytes()[0].is_ascii_digit() {
        name.to_string()
    } else {
        quote(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each recorded verdict holds when its statement is read alone.
    #[test]
    fn the_profile_refuses_what_the_cluster_refused() {
        let text = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/dsql/capabilities.json")).expect("the fixtures");
        let fixtures: serde_json::Value = serde_json::from_str(&text).expect("JSON");
        let mut wrong = Vec::new();
        for entry in fixtures["statements"].as_array().expect("statements") {
            let (name, sql, verdict) = (entry["name"].as_str().unwrap(), entry["sql"].as_str().unwrap(), entry["verdict"].as_str().unwrap());
            if verdict == "setup" || entry.get("runtime").is_some() {
                continue;
            }
            let found = refusals(sql);
            match verdict {
                "accepted" if !found.is_empty() => wrong.push(format!("{name}: accepted by DSQL, refused here: {}", found[0].why)),
                "refused" if found.is_empty() => wrong.push(format!("{name}: refused by DSQL ({}), not here", entry["message"].as_str().unwrap_or(""))),
                _ => {}
            }
        }
        assert!(wrong.is_empty(), "{} disagreements:\n{}", wrong.len(), wrong.join("\n"));
    }

    #[test]
    fn triggers_and_savepoints_pass_and_the_rest_is_refused() {
        for ok in [
            "create trigger t before insert on a for each row execute function f()",
            "create constraint trigger t after insert on a deferrable initially deferred for each row execute function f()",
            "create trigger t after insert or update on a for each statement execute function f()",
            "savepoint s",
            "rollback to savepoint s",
            "release savepoint s",
            "commit",
        ] {
            assert!(refusals(ok).is_empty(), "{ok}");
        }
        for (bad, why) in [
            ("create trigger t after truncate on a for each statement execute function f()", "TRUNCATE triggers"),
            ("create trigger t after insert or truncate on a for each statement execute function f()", "TRUNCATE triggers"),
            ("create event trigger t on ddl_command_start execute function f()", "no event triggers"),
            ("prepare transaction 'x'", "no prepared transactions"),
        ] {
            let found = refusals(bad);
            assert_eq!(found.len(), 1, "{bad}");
            assert!(found[0].why.contains(why), "{bad}: {}", found[0].why);
        }
    }

    #[test]
    fn a_change_of_triggers_in_several_statements_says_what_a_write_between_them_meets() {
        let planned = |statements: &[&str]| plan(&statements.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        let gap = |on: &str| format!("-- Aurora DSQL commits each migration on its own: until the last of these runs, a write to {on} may meet neither its old triggers nor its new ones");
        let replaced = r#"create or replace trigger "T r" before insert on t for each row execute function f()"#;
        let other = "create trigger other before update on t for each row execute function g()";
        let constraint = r#"create constraint trigger "T r" after insert on public.t for each row execute function f()"#;
        let (off, replica, dropped) = (r#"alter table t disable trigger "T r""#, r#"alter table t enable replica trigger "T r""#, r#"drop trigger "T r" on t"#);
        let function = "create or replace function public.f() returns trigger language plpgsql as $$ begin return null; end $$";
        let on = "alter table t enable trigger other";
        for statements in [[replaced, off], [replaced, replica], [dropped, constraint], [dropped, other], [function, replaced], [off, on], [function, off]] {
            assert_eq!(planned(&statements), [gap("t").as_str(), statements[0], statements[1]]);
        }
        // A function that triggers of two tables run opens a gap for each.
        let on_u = "create or replace trigger x before insert on u for each row execute function f()";
        assert_eq!(planned(&[function, replaced, on_u]), [gap("t").as_str(), &gap("u"), function, replaced, on_u]);
        // A view made again is written through to its table until its trigger is made too.
        let (view, on_view) = ("create view v as select * from t", "create trigger i instead of delete on v for each row execute function f()");
        assert_eq!(planned(&["drop view v", view, on_view]), ["drop view v", &gap("v"), view, on_view]);
        // Nothing is said of one change, of two that no write meets together, or of what the plan makes.
        let new_function = "create function f() returns trigger language plpgsql as $$ begin return new; end $$";
        let elsewhere = "create or replace trigger x before insert on u for each row execute function h()";
        for quiet in [
            &[replaced][..],
            &[off],
            &[function],
            &[new_function, replaced],
            &[replaced, elsewhere],
            &[function, elsewhere],
            &["create table t (id int primary key)", replaced, off],
            &[view, on_view],
        ] {
            assert_eq!(planned(quiet), quiet);
        }
    }

    #[test]
    fn async_validation_is_the_only_action_in_its_statement() {
        for actions in ["validate constraint c, validate constraint d", "add column n int, validate constraint c", "validate constraint c, drop column n", "add column n int", "rename to t2"] {
            let rejected = refusals(&format!("alter table async t {actions};"));
            assert_eq!(rejected.len(), 1, "{actions}");
            assert!(rejected[0].why.contains("each validation in its own migration"));
            assert!(rejected[0].why.contains("Omit ASYNC for other actions"));
        }
        assert!(refusals("alter table async t validate constraint c; alter table async t validate constraint d;").is_empty());
        assert!(refusals("alter table async add column n int;").is_empty());
    }

    #[test]
    fn the_planner_s_statements_are_written_as_dsql_runs_them() {
        assert_eq!(planned("create index concurrently posts_author_idx on public.posts using btree (author)"), "create index async posts_author_idx on public.posts (author)");
        assert_eq!(planned("CREATE UNIQUE INDEX users_email_key ON public.users USING btree_index (email) INCLUDE (name)"), "CREATE UNIQUE INDEX async users_email_key ON public.users (email) INCLUDE (name)");
        assert_eq!(planned("create index i on only t using btree_index(a) where a > 0"), "create index async i on t (a) where a > 0");
        assert_eq!(planned("create index async i on t (a)"), "create index async i on t (a)");
        // The keys and the predicate are kept as written, a string's spaces among them.
        assert_eq!(planned("create unique index i on t using btree (label) where label = 'a  b'"), "create unique index async i on t (label) where label = 'a  b'");
        assert_eq!(planned("create index i on t (\"using  btree\") where note <> 'only  this'"), "create index async i on t (\"using  btree\") where note <> 'only  this'");
        assert_eq!(planned("alter table t add column c int"), "alter table t add column c int");
        // What it writes, DSQL runs (each was run on a live cluster).
        for statement in [
            "create index async posts_author_idx on public.posts (author)",
            "create unique index async users_email_key on public.users (email) include (name)",
            "alter table posts add constraint posts_author_fkey foreign key (author) references users(id) not valid",
        ] {
            assert!(refusals(statement).is_empty(), "{statement}: {:?}", refusals(statement));
        }
    }

    #[test]
    fn a_new_table_s_foreign_key_is_written_into_its_create_table() {
        let plan = super::plan(&[
            "create table posts (\n  id uuid not null,\n  author uuid not null,\n  constraint posts_pkey primary key (id)\n)".to_string(),
            "alter table posts add constraint posts_author_fkey foreign key (author) references users(id)".to_string(),
            "alter table posts validate constraint posts_author_fkey".to_string(),
            "alter table comments add constraint comments_post_fkey foreign key (post) references posts(id)".to_string(),
            "create index i on posts using btree (author)".to_string(),
        ]);
        assert_eq!(
            plan,
            vec![
                "create table posts (\n  id uuid not null,\n  author uuid not null,\n  constraint posts_pkey primary key (id),\n  constraint posts_author_fkey foreign key (author) references users(id)\n)".to_string(),
                "alter table comments add constraint comments_post_fkey foreign key (post) references posts(id) not valid".to_string(),
                "alter table async comments validate constraint comments_post_fkey".to_string(),
                "create index async i on posts (author)".to_string(),
            ]
        );
        let defaulted = super::plan(&["alter table users add column active boolean default true".to_string()]);
        assert_eq!(
            defaulted,
            vec![
                "-- Aurora DSQL adds a column only bare: the rows users already holds keep null in active, which the default fills for the rows written after".to_string(),
                "alter table users add column active boolean".to_string(),
                "alter table users alter column active set default true".to_string(),
            ]
        );
        assert_eq!(super::plan(&["alter table users add column n int not null default 0".to_string()]), vec!["alter table users add column n int not null default 0".to_string()]);
        // A table whose referenced table the plan makes after it is made after that one.
        let later = super::plan(&["create table a (id int primary key, b int)".to_string(), "create table b (id int primary key)".to_string(), "alter table a add constraint a_b_fkey foreign key (b) references b(id)".to_string()]);
        assert_eq!(later, vec!["create table b (id int primary key)".to_string(), "create table a (id int primary key, b int,\n  constraint a_b_fkey foreign key (b) references b(id)\n)".to_string()]);
        // Two that reference each other: each key stays apart, after both are made.
        let cycle = super::plan(&[
            "create table a (id int primary key, b int)".to_string(),
            "create table b (id int primary key, a int)".to_string(),
            "alter table a add constraint a_b_fkey foreign key (b) references b(id)".to_string(),
            "alter table b add constraint b_a_fkey foreign key (a) references a(id)".to_string(),
        ]);
        assert_eq!(cycle[2], "alter table a add constraint a_b_fkey foreign key (b) references b(id) not valid");
        assert_eq!(cycle[3], "alter table async a validate constraint a_b_fkey");
        assert_eq!(cycle[4], "alter table b add constraint b_a_fkey foreign key (a) references a(id) not valid");
        assert_eq!(cycle[5], "alter table async b validate constraint b_a_fkey");
        for statement in &plan {
            assert!(refusals(statement).is_empty(), "{statement}: {:?}", refusals(statement));
        }
    }

    #[test]
    fn only_requested_constraints_are_validated() {
        let check = r#"alter table public."Old Books" add constraint "Price Check" check (label <> ' validate constraint ')"#;
        let validate = r#"alter table async public."Old Books" validate constraint "Price Check""#;
        let add = format!("{check} not valid");
        assert_eq!(plan(&[check.into()]), [add.clone(), validate.into()]);
        assert_eq!(plan(std::slice::from_ref(&add)), [add.clone()]);
        let plain = validate.replace(" async", "");
        assert_eq!(plan(&[add.clone(), plain.clone()]), [add, validate.into()]);
        assert_eq!(refusals(&plain).len(), 1);
        assert!(refusals(validate).is_empty());
        let sql = r#"select 1; ALTER TABLE /* job */ ASYNC IF EXISTS ONLY public."Old Books" VALIDATE CONSTRAINT "Price Check";"#;
        let statement = &split_statements(sql, Dialect::Postgres)[1];
        assert_eq!(async_job(statement), Some(Job::Validation));
        assert!(syntax::postgres::parse(&without_async(statement).0, 0).is_ok());
        for table in ["async", "async *", "async.t", r#"U&"p\0065ople""#] {
            let plain = format!("alter table {table} validate constraint c");
            assert_eq!(async_job(&split_statements(&plain, Dialect::Postgres)[0]), None);
            let planned = plan(&[plain]);
            assert_eq!(planned, [format!("alter table async {table} validate constraint c")]);
            assert_eq!(async_job(&split_statements(&planned[0], Dialect::Postgres)[0]), Some(Job::Validation));
        }
    }

    async fn validation_job(status: &'static str) -> Result<(), Ran> {
        use crate::db::{Answer, Row, Session};
        struct Validation(&'static str);
        impl Session for Validation {
            fn dialect(&self) -> Dialect {
                Dialect::Postgres
            }

            fn rows<'a>(&'a mut self, sql: &'a str) -> Answer<'a, Vec<Row>> {
                Box::pin(async move {
                    let row = match sql {
                        "alter table async t validate constraint c" => Row::new(vec!["job_id".into()], vec![Some("123".into())]),
                        "call sys.wait_for_job('123')" => Row::new(vec!["succeeded".into()], vec![Some((self.0 == "completed").to_string())]),
                        _ if sql.starts_with("select status, details, object_name from sys.jobs") => Row::new(vec!["status".into(), "details".into()], vec![Some(self.0.into()), Some("old row".into())]),
                        _ => panic!("unexpected query: {sql}"),
                    };
                    Ok(vec![row])
                })
            }

            fn exec<'a>(&'a mut self, sql: &'a str) -> Answer<'a, ()> {
                panic!("unexpected cleanup: {sql}")
            }

            fn exec_with<'a>(&'a mut self, sql: &'a str, _: &'a [&'a str]) -> Answer<'a, ()> {
                panic!("unexpected cleanup: {sql}")
            }
        }

        run_statements(&mut Db::Host(Box::new(Validation(status))), "alter table async t validate constraint c;").await
    }

    #[tokio::test]
    async fn validation_waits_without_cleaning_up_an_index() {
        validation_job("completed").await.unwrap();
        let Err(Ran::Failed(error)) = validation_job("failed").await else { panic!("a failed validation must be retryable") };
        assert!(error.message.contains("old row"));
        assert!(error.message.contains("NOT VALID"));
        assert!(matches!(validation_job("processing").await, Err(Ran::Partly(_))));
    }

    #[test]
    fn only_a_dsql_endpoint_is_signed_for() {
        assert!(crate::db::names_dsql("postgres://admin@abc123.dsql.us-east-1.on.aws/postgres"));
        assert!(crate::db::names_dsql("postgresql://admin:tok%2Fen@abc123.dsql.eu-central-1.on.aws:5432/postgres?sslmode=require"));
        assert!(!crate::db::names_dsql("postgres://localhost/app"));
        assert!(!crate::db::names_dsql("postgres://u@db.example.com/abc.dsql.us-east-1.on.aws"));
        // The host the connection goes to decides: a query's `host` replaces the URL's.
        assert!(crate::db::names_dsql("postgres:///postgres?host=abc123.dsql.us-east-1.on.aws"));
        assert!(!crate::db::names_dsql("postgres://abc123.dsql.us-east-1.on.aws/postgres?host=db.example.com"));
    }

    #[test]
    fn an_index_async_is_read_past_its_keyword() {
        let statement = &split_statements("create unique index async if not exists i on t (a) where a > 0", Dialect::Postgres)[0];
        assert_eq!(async_job(statement), Some(Job::Index));
        let (text, is_async) = without_async(statement);
        assert!(is_async);
        assert!(syntax::postgres::parse(&text, 0).is_ok(), "{text}");
        assert_eq!(async_job(&split_statements("create index i on t (a)", Dialect::Postgres)[0]), None);
    }

    #[test]
    fn a_conflict_is_one_a_retry_may_get_past() {
        assert!(conflicted(&Error { message: "change conflicts with another transaction (OC000)".into(), code: Some("40001".into()), fields: None }));
        assert!(conflicted(&Error { message: "schema has been updated by another transaction (OC001)".into(), code: Some("40001".into()), fields: None }));
        assert!(!conflicted(&Error { message: "relation \"t\" does not exist".into(), code: Some("42P01".into()), fields: None }));
    }
}
