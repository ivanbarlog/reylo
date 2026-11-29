//! Amazon Aurora DSQL, a Postgres 16 that differs in what a migration may hold and how it runs:
//! one DDL statement per transaction and none beside a row's change, `create index async` whose
//! build is a job of its own, optimistic concurrency that fails a commit (40001) where Postgres
//! waits on a lock, no advisory locks, and no `set lock_timeout`. What it refuses outright is
//! [`refusals`]: checked before any change, as each kind was found refused on a live cluster.

use crate::db::{Db, Ran};
use crate::sql::{split_statements, Statement};
use crate::Error;
use crate::Dialect;

/// How many times a statement that lost an optimistic-concurrency race (40001: another
/// transaction changed the schema or the rows it read) is run again before the run gives up.
const RETRIES: u32 = 5;

/// Runs a migration's statements one at a time, each in a transaction of its own, as DSQL takes a
/// DDL statement: a statement that lost a race to another transaction is run again, and an index
/// built `async` is waited for, so that what follows it, the history's row among it, sees it built.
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
    if !builds_index_async(statement) {
        return Ok(());
    }
    // `create index async` answers the job that builds the index, which fails on its own, as a
    // unique index does on a duplicate: the index it leaves is invalid, and dropped.
    let Some(job) = rows.first().and_then(|r| r.get("job_id")).map(String::from) else { return Ok(()) };
    // Once the job is submitted, a failure leaves nothing in place only where its index is known gone.
    wait_for_job(db, &job).await.map_err(|failed| if failed.gone { Ran::Failed(failed.error) } else { Ran::Partly(failed.error) })
}

/// An index build that did not succeed, and whether the index it was building is known to be gone:
/// where it isn't, as when the wait itself failed, the index may be in place, building or invalid.
pub(crate) struct JobFailed {
    pub(crate) error: Error,
    pub(crate) gone: bool,
}

/// Waits for an asynchronous job of DSQL's (`sys.wait_for_job`), and says why one failed. A failed
/// build leaves its index invalid, which is dropped ([`drop_invalid`]).
pub(crate) async fn wait_for_job(db: &mut Db, job: &str) -> Result<(), JobFailed> {
    let unknown = |error: Error| JobFailed { error, gone: false };
    let job = crate::db::literal(job);
    let done = db.rows(&format!("call sys.wait_for_job({job})")).await.map_err(unknown)?;
    if done.first().is_some_and(|r| r.flag("succeeded")) {
        return Ok(());
    }
    let why = db.rows(&format!("select status, details, object_name from sys.jobs where job_id = {job}")).await.map_err(unknown)?;
    let row = why.first();
    let index = row.map(|r| r.text("object_name").to_string()).filter(|n| !n.is_empty());
    let error = Error::new(format!(
        "the index build {} {}: {}",
        index.as_ref().map(|i| format!("of {i}")).unwrap_or_else(|| format!("job {job}")),
        row.map_or("did not finish", |r| r.text("status")),
        row.map(|r| r.text("details")).filter(|d| !d.is_empty()).unwrap_or("no reason given")
    ));
    let gone = drop_invalid(db, &job).await;
    Err(JobFailed { error, gone })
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

/// Whether a statement is `create [unique] index async`.
pub(crate) fn builds_index_async(statement: &Statement) -> bool {
    let words: Vec<String> = statement.tokens.iter().take(4).map(|t| t.text.to_ascii_lowercase()).collect();
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    matches!(words.as_slice(), ["create", "index", "async", ..] | ["create", "unique", "index", "async"])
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
        let id = made.get("identifier").and_then(|v| v.as_str()).ok_or_else(|| Error::new("DSQL answered no cluster identifier".into()))?.to_string();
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
                    return Err(Error::new(format!("the shadow cluster {id} became {other} instead of active")));
                }
            }
            if started.elapsed() > ACTIVE_WITHIN {
                self.delete(&id).await;
                return Err(Error::new(format!("the shadow cluster {id} was not active within {} seconds", ACTIVE_WITHIN.as_secs())));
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
                eprintln!("reylo: the shadow cluster {id} could not be deleted ({e}): delete it with `aws dsql delete-cluster --identifier {id} --region {}`", self.region);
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
    let mut response = sent.map_err(|e| Error::new(format!("DSQL's control plane could not be reached: {e}")))?;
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
        return Err(Error::new(format!("DSQL refused to {what} a shadow cluster ({status}): {message}")));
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

/// The statements of `sql` that DSQL refuses, each found refused on a live cluster
/// (`tests/dsql/capabilities.json`). A statement this can't read is left to the server.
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

use syntax::postgres::protobuf::{node::Node as N, AlterDomainType, AlterTableType as At, ConstrType, ObjectType, SortByDir, SortByNulls};

/// The statement's text with the `async` of `create [unique] index async` left out, which the
/// parser, Postgres's own grammar, does not read, and whether it had one.
fn without_async(statement: &Statement) -> (String, bool) {
    if !builds_index_async(statement) {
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
        N::CreateTrigStmt(_) | N::CreateEventTrigStmt(_) => no("DSQL has no triggers", None),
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
        N::TransactionStmt(t) if matches!(t.kind, 3 | 4 | 5 | 6 | 7) => no("DSQL has no savepoints or prepared transactions", None),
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
                ConstrType::ConstrForeign => one("DSQL adds a foreign key to a table only NOT VALID, and validates none", Some("alter table <table> add constraint <name> foreign key (…) references <table> (…) not valid")),
                ConstrType::ConstrCheck => one("DSQL adds a check constraint to a table only NOT VALID, and validates none", Some("alter table <table> add constraint <name> check (…) not valid")),
                ConstrType::ConstrPrimary => one("DSQL adds no primary key to a table that exists: it is made with the table", None),
                ConstrType::ConstrUnique => one("DSQL adds no unique constraint to a table that exists", Some("create unique index async <name> on <table> (<columns>)")),
                ConstrType::ConstrExclusion => one("DSQL has no exclusion constraints", None),
                _ => one("DSQL refuses this ALTER TABLE … ADD CONSTRAINT", None),
            },
            _ => vec![],
        },
        At::AtValidateConstraint => one("DSQL validates no constraint (ALTER TABLE … VALIDATE CONSTRAINT)", None),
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

/// A statement the planner wrote, in the form DSQL runs: an index is built `async` (never
/// `concurrently`, and with none of the `using btree_index` DSQL's catalog renders), and a foreign key
/// or a check is added to a table that exists `not valid`, since DSQL validates neither. Anything else
/// is as it was; what DSQL refuses of it is [`refusals`]'s to say.
pub(crate) fn planned(statement: &str) -> String {
    let lower = statement.trim_start().to_ascii_lowercase();
    let tokens = lower.split_whitespace().collect::<Vec<_>>();
    let index = matches!(tokens.as_slice(), ["create", "index", ..] | ["create", "unique", "index", ..]);
    if index {
        return index_async(statement);
    }
    let adds_constraint = tokens.first() == Some(&"alter") && tokens.get(1) == Some(&"table") && lower.contains(" add constraint ") && (lower.contains(" foreign key") || lower.contains(" check ") || lower.contains(" check("));
    if adds_constraint && !lower.trim_end().trim_end_matches(';').ends_with("not valid") {
        return format!("{} not valid", statement.trim_end().trim_end_matches(';'));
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
/// stays apart, `not valid`.
pub(crate) fn plan(statements: &[String]) -> Vec<String> {
    let statements: Vec<&String> = statements.iter().filter(|s| !validates(s)).collect();
    let made: Vec<(usize, String)> = statements.iter().enumerate().filter_map(|(at, s)| created_table(s).map(|t| (at, t))).collect();
    let made_index = |name: &str| made.iter().position(|(_, t)| same_table(t, name));
    // Each key the plan adds to a table it makes, by that table, with the table it references.
    let mut keys: Vec<Vec<(String, Option<usize>)>> = vec![Vec::new(); made.len()];
    let mut folded = vec![false; statements.len()];
    for (at, statement) in statements.iter().enumerate() {
        let Some((table, constraint, referenced)) = added_foreign_key(statement) else { continue };
        let Some(own) = made_index(&table) else { continue };
        let target = referenced.as_deref().and_then(made_index).filter(|&r| r != own);
        keys[own].push((constraint, target));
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
        for (constraint, referenced) in &keys[t] {
            let inline = referenced.is_none_or(|r| !cycle.contains(&t) || !cycle.contains(&r));
            match text.rfind(')') {
                Some(close) if inline => text = format!("{},\n  {constraint}\n{}", text[..close].trim_end(), &text[close..]),
                _ => apart.push(format!("alter table {} add {constraint} not valid", made[t].1)),
            }
        }
        tables.push(text);
    }
    let mut tables = tables.into_iter();
    let mut out: Vec<String> = Vec::new();
    for (at, statement) in statements.iter().enumerate() {
        if folded[at] {
            continue;
        }
        if created_table(statement).is_some() {
            out.extend(tables.next());
            continue;
        }
        if let Some(split) = default_apart(statement) {
            out.extend(split);
            continue;
        }
        out.push(planned(statement));
    }
    // A key left apart goes after every table is made.
    let last_table = out.iter().rposition(|s| created_table(s).is_some()).map_or(0, |at| at + 1);
    out.splice(last_table..last_table, apart);
    out
}

/// The table a `create table` makes, as it names it.
fn created_table(statement: &str) -> Option<String> {
    let lower = statement.trim_start().to_ascii_lowercase();
    let rest = lower.strip_prefix("create table ")?;
    let rest = rest.strip_prefix("if not exists ").unwrap_or(rest);
    Some(rest.split(|c: char| c.is_whitespace() || c == '(').next()?.to_string())
}

/// `alter table <table> add constraint <name> foreign key …`: its table, the constraint as a table's
/// definition writes it, and the table it references.
fn added_foreign_key(statement: &str) -> Option<(String, String, Option<String>)> {
    let trimmed = statement.trim().trim_end_matches(';');
    let lower = trimmed.to_ascii_lowercase();
    let rest = lower.strip_prefix("alter table ")?;
    let rest = rest.strip_prefix("only ").unwrap_or(rest);
    let table = rest.split_whitespace().next()?.to_string();
    let at = lower.find(" add constraint ")?;
    let constraint = &trimmed[at + " add ".len()..];
    let constraint_lower = constraint.to_ascii_lowercase();
    if !constraint_lower.contains(" foreign key ") || constraint_lower.ends_with(" not valid") {
        return None;
    }
    let referenced = constraint_lower.split(" references ").nth(1).and_then(|r| r.split(|c: char| c.is_whitespace() || c == '(').next()).map(String::from);
    Some((table, constraint.to_string(), referenced))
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

/// Whether a statement of the planner's validates a constraint, which DSQL does not do: the
/// constraint stays `not valid`, and still holds for every row written after it.
pub(crate) fn validates(statement: &str) -> bool {
    let lower = statement.to_ascii_lowercase();
    lower.starts_with("alter table ") && lower.contains(" validate constraint ")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each statement a live cluster accepted is not refused, and each it refused is, with the
    /// matrix's statements read alone.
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
    fn the_planner_s_statements_are_written_as_dsql_runs_them() {
        assert_eq!(planned("create index concurrently posts_author_idx on public.posts using btree (author)"), "create index async posts_author_idx on public.posts (author)");
        assert_eq!(planned("CREATE UNIQUE INDEX users_email_key ON public.users USING btree_index (email) INCLUDE (name)"), "CREATE UNIQUE INDEX async users_email_key ON public.users (email) INCLUDE (name)");
        assert_eq!(planned("create index i on only t using btree_index(a) where a > 0"), "create index async i on t (a) where a > 0");
        assert_eq!(planned("create index async i on t (a)"), "create index async i on t (a)");
        // The keys and the predicate are kept as written, a string's spaces among them.
        assert_eq!(planned("create unique index i on t using btree (label) where label = 'a  b'"), "create unique index async i on t (label) where label = 'a  b'");
        assert_eq!(planned("create index i on t (\"using  btree\") where note <> 'only  this'"), "create index async i on t (\"using  btree\") where note <> 'only  this'");
        assert_eq!(planned("alter table posts add constraint posts_author_fkey foreign key (author) references users(id)"), "alter table posts add constraint posts_author_fkey foreign key (author) references users(id) not valid");
        assert_eq!(planned("alter table t add constraint c check (n > 0) not valid"), "alter table t add constraint c check (n > 0) not valid");
        assert_eq!(planned("alter table t add column c int"), "alter table t add column c int");
        assert!(validates("alter table posts validate constraint posts_author_fkey"));
        assert!(!validates("alter table posts add column c int"));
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
        assert_eq!(cycle[3], "alter table b add constraint b_a_fkey foreign key (a) references a(id) not valid");
        for statement in &plan {
            assert!(refusals(statement).is_empty(), "{statement}: {:?}", refusals(statement));
        }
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
        assert!(builds_index_async(statement));
        let (text, is_async) = without_async(statement);
        assert!(is_async);
        assert!(syntax::postgres::parse(&text, 0).is_ok(), "{text}");
        assert!(!builds_index_async(&split_statements("create index i on t (a)", Dialect::Postgres)[0]));
    }

    #[test]
    fn a_conflict_is_one_a_retry_may_get_past() {
        assert!(conflicted(&Error { message: "change conflicts with another transaction (OC000)".into(), code: Some("40001".into()) }));
        assert!(conflicted(&Error { message: "schema has been updated by another transaction (OC001)".into(), code: Some("40001".into()) }));
        assert!(!conflicted(&Error { message: "relation \"t\" does not exist".into(), code: Some("42P01".into()) }));
    }
}
