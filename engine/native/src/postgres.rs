//! The Postgres program: connections over tokio-postgres, opened from a libpq URL alone (libpq's
//! `PGHOST`, `PGPASSWORD` and the rest are never read, since each driver reads its own set of them
//! its own way), with TLS as its `sslmode`,
//! `sslrootcert`, `sslcert` and `sslkey` ask (crate::tls), and each statement analyzed over one by
//! the replay loop of `reylo-engine`, which keeps the connection's answers between statements. A
//! connection the server closed while it sat idle (a restart, an idle timeout) is opened again for
//! the request that finds it closed.

use crate::tls::{self, Check};
use crate::{Failure, Program};
use crate::clients::tokio_postgres::{self as answers, Describe, Prepared};
use crate::{AnswerCache, AsyncAnswerer, HostError, HostErrorKind as Kind, ReplayError};
use reylo_engine_core::api::Analysis;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::Duration;
use tokio_postgres::config::SslMode;
use tokio_postgres::{Client, Config};

/// How long a connection attempt may take, as the type check's describer allows: the type check
/// waits on it, in the editor and in CI.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// What every analysis connection runs once it opens: a `lock_timeout` as long as a connection may
/// take to open, so that a session holding a lock on a table a statement names (an `alter table`
/// left open in another client, a `vacuum full`) ends the analysis with a message rather than
/// stalling the type check until its transaction ends. Postgres's own default waits forever. A
/// shorter `lock_timeout` the session already has, from the URL's `options`, the role or the
/// database, is kept.
const LOCK_WAIT: &str = "select pg_catalog.set_config('lock_timeout', '10s', false) from pg_catalog.pg_settings where name OPERATOR(pg_catalog.=) 'lock_timeout' and (setting::pg_catalog.int8 OPERATOR(pg_catalog.=) 0 or setting::pg_catalog.int8 OPERATOR(pg_catalog.>) 10000)";

/// What every analysis connection runs after [`LOCK_WAIT`], on its own, since a server may refuse it
/// and a refusal would undo a statement sent with it: a `client_connection_check_interval` (Postgres
/// 14 and later), unless the session has one. A session retired at a lock timeout
/// ([`Driven::retire`]) may still have a describe waiting on the server behind the same lock, and a
/// backend that waits on a lock notices its client gone only by that check, so without it the
/// session keeps its server slot until that wait runs out too. A server on a platform it cannot
/// check on (Windows) refuses any value but 0, and is analyzed without it.
const DISCONNECT_CHECK: &str = "select pg_catalog.set_config('client_connection_check_interval', '100ms', false) from pg_catalog.pg_settings where name OPERATOR(pg_catalog.=) 'client_connection_check_interval' and setting::pg_catalog.int8 OPERATOR(pg_catalog.=) 0";

/// The URL parameters tokio-postgres reads itself. libpq's TLS settings are read here (`sslmode`,
/// `sslrootcert`, `sslcert`, `sslkey`, `sslpassword`), and `ssl`, which node-postgres and
/// postgres.js read; any other parameter is left out, since tokio-postgres refuses a parameter it
/// does not know.
const KNOWN: &[&str] = &[
    "user", "password", "dbname", "options", "application_name", "sslnegotiation", "host", "hostaddr", "port", "connect_timeout", "tcp_user_timeout", "keepalives",
    "keepalives_idle", "keepalives_interval", "keepalives_retries", "target_session_attrs", "channel_binding", "load_balance_hosts",
];

#[derive(Default)]
pub struct Postgres {
    connections: HashMap<u64, Connection>,
    next: u64,
}

/// A client with the task that drives its connection. Dropped, it closes as a client does, once what
/// is queued on it has its answers; retired, it closes at once, so that a session given up on with
/// requests still queued (a lock timeout's) holds no slot on the server while they drain.
pub struct Driven {
    client: Client,
    driver: tokio::task::AbortHandle,
    /// The session's `DateStyle` as the server reported it when the connection started, from its
    /// role, its database or the server's own setting.
    date_style: String,
}

impl Driven {
    /// Closes the connection now. Every request still on it fails, and the client is closed.
    pub fn retire(&self) {
        self.driver.abort();
    }

    /// The analysis of `sql` over the session, as `reylo/.cache/` keeps it whichever host writes
    /// the entry, this program for the type check or a Rust build (reylo-build), so that each reads
    /// the other's: the engine's, with the error of a session that writes dates in another style
    /// than ISO's ([`held_to_iso`]). With `prepared`, each catalog query is prepared once over
    /// this client.
    pub async fn analyze(&self, prepared: Option<&Prepared>, sql: &str, cache: &mut AnswerCache<Describe>) -> Result<Analysis, ReplayError<HostError>> {
        let mut analysis = match prepared {
            Some(prepared) => answers::analyze_prepared(self, prepared, sql, cache).await,
            None => answers::analyze(self, sql, cache).await,
        }?;
        held_to_iso(&mut analysis, sql, &self.date_style);
        Ok(analysis)
    }
}

impl std::ops::Deref for Driven {
    type Target = Client;
    fn deref(&self) -> &Client {
        &self.client
    }
}

struct Connection {
    client: Driven,
    /// The URL it was opened from, and the token of the host's bridge to a Unix socket, to open it again.
    url: String,
    bridge: Option<String>,
    /// The engine's answers, kept between statements as the loader's session keeps them.
    answers: AnswerCache<Describe>,
    /// The catalog queries prepared over `client`, each once, emptied with `answers` and when `client` is opened again.
    prepared: Prepared,
    /// What a session of this connection runs under, set again on a connection that replaces it.
    setup: Option<String>,
    /// Whether the session is given up on, after a lock timeout left describes queued on it behind
    /// the same lock: nothing more is sent through it, and the next request opens another.
    retired: bool,
}

impl Connection {
    /// The client opened again where the server closed it. The program learns of a closed
    /// connection only from the request that finds it so, since its connection's task runs only
    /// while a request does: that request is answered over the new one.
    async fn reopen(&mut self) -> Result<(), Value> {
        let Started { client, driver, date_style, .. } = connect(&self.url, self.bridge.as_deref()).await?;
        if let Some(setup) = &self.setup {
            client.batch_execute(setup).await.map_err(|e| json!({ "status": "unreachable", "message": e.to_string() }))?;
        }
        let _ = client.batch_execute(DISCONNECT_CHECK).await;
        (self.client, self.prepared) = (Driven { client, driver, date_style }, Prepared::default());
        Ok(())
    }

    /// The connection opened again where a lock timeout retired its session, before a request is
    /// sent; until one opens, every request fails as the opening does, and none reaches the old one.
    /// A refusal for too many connections is asked again, as [`open_replacement`] asks it.
    async fn ready(&mut self) -> Result<(), Value> {
        if self.retired {
            let mut tries = 0;
            while let Err(failure) = self.reopen().await {
                if failure["code"] != TOO_MANY_CONNECTIONS || tries == REPLACEMENT_TRIES {
                    return Err(failure);
                }
                tries += 1;
                tokio::time::sleep(REPLACEMENT_WAIT).await;
            }
            self.retired = false;
        }
        Ok(())
    }

    /// A query's rows over the connection, opened again once where the server closed it; a failure
    /// is the answer the program gives for it.
    async fn query(&mut self, sql: &str, params: &[Value]) -> Result<Vec<Vec<Value>>, Value> {
        self.ready().await?;
        let mut result = answers::PreparedAnswers(&self.client, &self.prepared).query(sql, params).await;
        if matches!(&result, Err(e) if self.client.is_closed() || e.kind == Kind::Ended) {
            self.reopen().await?;
            result = answers::PreparedAnswers(&self.client, &self.prepared).query(sql, params).await;
        }
        match result {
            Ok(Ok(rows)) => Ok(rows),
            Ok(Err(e)) => Err(json!({ "status": "error", "message": e.message, "code": e.code })),
            Err(e) if self.client.is_closed() || matches!(e.kind, Kind::Lost | Kind::Ended) => Err(lost(&e.message)),
            Err(e) if e.kind == Kind::Locked => Err(crate::locked(&e.message)),
            Err(e) => Err(json!({ "status": "error", "message": e.message })),
        }
    }

    /// The schema's fingerprint over the connection ([`schema`]), opened again once where the
    /// server closed it; a failure is the answer the program gives for it.
    async fn schema(&mut self) -> Result<crate::Schema, Value> {
        self.ready().await?;
        let mut result = schema(&self.client).await;
        if result.is_err() && self.client.is_closed() {
            self.reopen().await?;
            result = schema(&self.client).await;
        }
        result.map_err(|e| if self.client.is_closed() { lost(&e.to_string()) } else { failure(&e) })
    }

    /// The analysis of one statement over the connection, opened again once where the server
    /// closed it; a failure is the answer the program gives for it.
    async fn analyze(&mut self, sql: &str) -> Result<Analysis, Value> {
        self.ready().await?;
        let mut result = self.client.analyze(Some(&self.prepared), sql, &mut self.answers).await;
        if matches!(&result, Err(ReplayError::Host(e)) if self.client.is_closed() || e.kind == Kind::Ended) {
            self.reopen().await?;
            result = self.client.analyze(Some(&self.prepared), sql, &mut self.answers).await;
        }
        // A lock timeout leaves the statement's other describes queued on the session behind the
        // same lock: it is reported now, and the next request opens a session of its own rather
        // than wait behind them.
        if matches!(&result, Err(ReplayError::Host(e)) if e.kind == Kind::Locked) {
            self.client.retire();
            self.retired = true;
        }
        match result {
            Ok(analysis) => Ok(analysis),
            // Another session's lock: the database answers, and the next analysis asks again, on a
            // session of its own (the one retired above is no lost connection).
            Err(ReplayError::Host(e)) if e.kind == Kind::Locked => Err(crate::locked(&e.message)),
            // The connection went while the engine asked: the database cannot be reached.
            Err(ReplayError::Host(e)) if self.client.is_closed() || matches!(e.kind, Kind::Lost | Kind::Ended) => Err(lost(&e.message)),
            Err(e) => Err(json!({ "status": "error", "message": e.to_string() })),
        }
    }

    /// The tables the statement `sql` reads every row of where an index could narrow the read
    /// ([`crate::scans::postgres`]), from the plan Postgres makes for any values of the parameters
    /// (a generic plan, which `explain execute` of a prepared statement gives on every version)
    /// with sequential scans and partition pruning off, held to the catalog's indexes. `analysis`
    /// is the statement's, whose rewritten text is the one Postgres prepares. The whole plan is one
    /// batch inside a transaction it ends itself, so a transaction pooler keeps it on one session
    /// and nothing of it outlives the batch. A statement Postgres won't plan so reports none.
    async fn scans(&mut self, sql: &str, analysis: &Analysis) -> Result<crate::scans::Planned, Value> {
        self.ready().await?;
        let client = &self.client;
        let values = if analysis.rewritten.order.is_empty() { String::new() } else { format!("({})", vec!["null"; analysis.rewritten.order.len()].join(", ")) };
        // The statement's text ends on a line of its own, so a `--` comment at its end ends there.
        // A name of its own each time, so that a statement a failed batch leaves on a pooled
        // session never stops a later one from being prepared.
        static PLANS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let name = format!("reylo_scans_{}_{}", std::process::id(), PLANS.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
        let batch = format!("begin; set local enable_seqscan = off; set local enable_partition_pruning = off; set local plan_cache_mode = force_generic_plan; prepare {name} as {}\n; explain (verbose, format json, costs off) execute {name}{values}; deallocate {name}; rollback", analysis.rewritten.sql);
        let planned = client.simple_query(&batch).await;
        if planned.is_err() && !client.is_closed() {
            // The batch stopped at its error inside its transaction: end that, then let go of the
            // statement if it was prepared, which a rollback leaves.
            let _ = client.batch_execute("rollback").await;
            let _ = client.batch_execute(&format!("deallocate {name}")).await;
        }
        let rows = match planned {
            Ok(rows) => rows,
            Err(e) if client.is_closed() => return Err(lost(&e.to_string())),
            Err(e) => return Ok(crate::scans::Planned { scans: Vec::new(), unchecked: Some(format!("with an error: {}", e.as_db_error().map_or_else(|| e.to_string(), |d| d.message().to_string()))) }),
        };
        let Some(plan) = rows.iter().find_map(|m| match m {
            tokio_postgres::SimpleQueryMessage::Row(row) => row.get(0).and_then(|text| serde_json::from_str::<Value>(text).ok()),
            _ => None,
        }) else {
            return Ok(Default::default());
        };
        // Without the catalog no candidate is confirmed, so none is reported.
        let catalog = match scan_catalog(client, &crate::scans::postgres_relations(&plan)).await {
            Ok(catalog) => catalog,
            Err(e) => return Ok(crate::scans::Planned { scans: Vec::new(), unchecked: Some(format!("with its indexes unread: {e}")) }),
        };
        Ok(crate::scans::Planned { scans: crate::scans::postgres(&plan, &crate::scans::placeholders(sql, &analysis.rewritten), &catalog), unchecked: None })
    }
}

/// Why an analysis can't run through the transaction pooler a URL names: Supabase's pooler on port
/// 6543, whose transaction mode shares server sessions between clients and keeps one client's
/// prepared statements on them for the next, so the statements an analysis prepares collide by
/// name with those another type check, or one that was stopped, left there ("prepared statement
/// \"s5\" already exists"), and its describes fail. Its session pooler and the direct connection
/// give each client a session of its own.
pub fn transaction_pooler(url: &str) -> Option<String> {
    let Parsed { config, .. } = parse(url, &|key| std::env::var(key).ok()).ok()?;
    let ports = config.get_ports();
    config.get_hosts().iter().enumerate().find_map(|(i, host)| {
        let tokio_postgres::config::Host::Tcp(name) = host else { return None };
        let port = ports.get(i).or(ports.first()).copied().unwrap_or(5432);
        // A name may end in the root's dot, as the same host's absolute form.
        let lower = name.to_ascii_lowercase();
        (port == 6543 && lower.strip_suffix('.').unwrap_or(&lower).ends_with(".pooler.supabase.com")).then(|| {
            format!("{name}:6543 is Supabase's transaction pooler, which shares server sessions between clients, and the statements the type check prepares on one collide with other clients' there: point direct_url in .reylo.yaml at its session pooler, port 5432 on the same host, or at the direct connection")
        })
    })
}

/// Where a libpq URL connects, as this engine reads it with the system's user that `env` gives: its hosts,
/// host addresses, ports, user, database and options. A test holds the names of a cache's entries
/// to it (rust/reylo-build/src/analysis.rs), so that two URLs named alike reach one database.
#[doc(hidden)]
pub fn target(url: &str, env: &dyn Fn(&str) -> Option<String>) -> Result<String, String> {
    let Parsed { config, .. } = parse(url, env)?;
    Ok(format!("{:?} {:?} {:?} {:?} {:?} {:?}", config.get_hosts(), config.get_hostaddrs(), config.get_ports(), config.get_user(), config.get_dbname(), config.get_options()))
}

/// A connection to the database a libpq URL names, as the program opens one, and the server's
/// version as it reports it when the connection starts (`server_version`), which costs no round
/// trip: its number alone, `18.1` of `18.1 (Homebrew)`.
pub async fn open(url: &str) -> Result<(Client, String), Failure> {
    let Started { client, version, .. } = connect(url, None).await.map_err(|answer| Failure::of(&answer))?;
    Ok((client, server_version(&version)))
}

/// As [`open`], for a caller that may give up on a session with requests still on it ([`Driven::retire`]).
pub async fn open_driven(url: &str) -> Result<(Driven, String), Failure> {
    let Started { client, driver, version, date_style } = connect(url, None).await.map_err(|answer| Failure::of(&answer))?;
    Ok((Driven { client, driver, date_style }, server_version(&version)))
}

/// The error a server refuses a connection with when the role, the database or the server is at its
/// limit of connections.
const TOO_MANY_CONNECTIONS: &str = "53300";

/// How many times, and how far apart, a connection that stands in for a retired one is asked again.
const REPLACEMENT_TRIES: u32 = 20;
const REPLACEMENT_WAIT: Duration = Duration::from_millis(50);

/// As [`open_driven`], to stand in for a session just retired ([`Driven::retire`]). That session
/// leaves the server a moment after it is closed, and until it has, a server at a limit of
/// connections counts it: that refusal is asked again, for up to a second.
pub async fn open_replacement(url: &str) -> Result<(Driven, String), Failure> {
    let mut tries = 0;
    loop {
        match connect(url, None).await {
            Ok(Started { client, driver, version, date_style }) => return Ok((Driven { client, driver, date_style }, server_version(&version))),
            Err(answer) if answer["code"] == TOO_MANY_CONNECTIONS && tries < REPLACEMENT_TRIES => {
                tries += 1;
                tokio::time::sleep(REPLACEMENT_WAIT).await;
            }
            Err(answer) => return Err(Failure::of(&answer)),
        }
    }
}

/// The diagnostic code of a statement whose dates the session writes in another style than ISO's.
pub const DATE_STYLE: u32 = 24;

/// A session whose `DateStyle` is not ISO's writes a `date`, a `timestamp` and a `timestamptz` in
/// a form no reader can take back (`04/03/2026` is two days), which the run time refuses: where
/// the type check's own session has such a style, from its role, its database or the server, the
/// application's is likely to as well, so a statement that returns one of those types is an error
/// here, before it runs. JSON is written in ISO's style whatever the setting. Nothing is added to
/// a statement that has an error already. `reylo/.cache/` keeps an analysis by its schema's
/// fingerprint, which the session's DateStyle is part of
/// ([`crate::engines::postgres::schema_fingerprint`]), so the error goes when the style does. A Rust build keeps the same entry and reads past the error, since sqlx reads
/// every value in the binary format, which no DateStyle changes (rust/reylo-build/src/analysis.rs).
fn held_to_iso(analysis: &mut Analysis, sql: &str, date_style: &str) {
    let style = date_style.split(',').next().unwrap_or_default().trim();
    if style.is_empty() || style.eq_ignore_ascii_case("iso") || !analysis.diagnostics.is_empty() {
        return;
    }
    let Some(column) = analysis.columns.iter().find(|c| writes_dates(&c.ty)) else { return };
    let message = format!(
        "Column \"{}\" holds a date or a time, which this database writes in the {style} style (its DateStyle is {date_style}, set on the role, the database or the server) and .run() reads in the ISO style alone: set it to ISO, as in alter database … set datestyle = 'ISO', or on every connection, the application's too, as options=-c%20datestyle%3DISO in a URL. A connection keeps the style it started with, so an editor's type check sees the change once its TypeScript server restarts.",
        column.name
    );
    analysis.diagnostics.push(reylo_engine_core::api::Diagnostic { message, start: 0, length: sql.trim_end().len().max(1), code: DATE_STYLE, server_code: None });
}

/// Whether a value of the type holds a date, a timestamp or a timestamptz as the server's text: in
/// itself, or in an array, a range or a row value. Not inside JSON, whose text is ISO's always.
fn writes_dates(ty: &reylo_engine_core::types::Type) -> bool {
    use reylo_engine_core::types::Kind;
    match &ty.kind {
        Kind::Date(_) | Kind::DateTime(_) | Kind::Instant(_) => true,
        Kind::Enum(e) => writes_dates(&e.ty),
        Kind::Array(a) => writes_dates(&a.element.ty),
        Kind::Range(r) | Kind::Multirange(r) => writes_dates(&r.subtype),
        Kind::Struct(s) => s.fields.iter().any(|f| writes_dates(&f.ty)),
        Kind::Union(u) | Kind::Intersection(u) => u.members.iter().any(writes_dates),
        Kind::Map(m) => writes_dates(&m.key.ty) || writes_dates(&m.value.ty),
        Kind::Table(t) => t.columns.iter().any(|c| writes_dates(&c.ty)),
        _ => false,
    }
}

/// What names this program's analyses in `reylo/.cache/` beside the statement and the schema
/// ([`Program::fingerprint`]), whichever host writes them: this program for the type check, or a Rust
/// build (reylo-build).
pub fn cache_fingerprint() -> String {
    crate::cache_fingerprint(crate::engines::postgres::FINGERPRINT, &[])
}

/// The schema's fingerprint, read over `client` as every host reads it, so that each reads the
/// entries the others write ([`crate::Schema`]): the answer of the engine's query
/// ([`crate::engines::postgres::schema_fingerprint`]), one MD5.
pub async fn schema(client: &Client) -> Result<crate::Schema, tokio_postgres::Error> {
    let rows = client.query(crate::engines::postgres::schema_fingerprint::QUERY.as_str(), &[]).await?;
    Ok(crate::Schema::of(&rows.iter().map(|row| vec![row.get::<_, Option<String>>(0).map_or(Value::Null, Value::from)]).collect::<Vec<_>>(), None))
}

/// The number of a `server_version`: `18.1` of `18.1 (Homebrew)`.
fn server_version(reported: &str) -> String {
    reported.split_whitespace().next().unwrap_or_default().to_string()
}

/// The catalog's word on the relations a plan reads ([`crate::scans::PgCatalog`]): each one's
/// partitioned table, and the first column of each index on it, by schema and name.
async fn scan_catalog(client: &Client, relations: &[(String, String)]) -> Result<crate::scans::PgCatalog, tokio_postgres::Error> {
    let mut catalog = crate::scans::PgCatalog::default();
    if relations.is_empty() {
        return Ok(catalog);
    }
    let (schemas, names): (Vec<String>, Vec<String>) = relations.iter().cloned().unzip();
    let rows = client
        .query(
            "select n.nspname::pg_catalog.text, c.relname::pg_catalog.text, rn.nspname::pg_catalog.text, r.relname::pg_catalog.text, i.relname::pg_catalog.text, a.attname::pg_catalog.text, \
             coalesce(am.amname OPERATOR(pg_catalog.=) 'btree' and x.indisvalid and x.indpred is null, false), \
             coalesce(a.atttypid OPERATOR(pg_catalog.=) ANY ('{text,varchar,bpchar,name}'::pg_catalog.regtype[]::pg_catalog.oid[]), false) \
             from pg_catalog.pg_class c \
             join pg_catalog.pg_namespace n on n.oid OPERATOR(pg_catalog.=) c.relnamespace \
             left join pg_catalog.pg_class r on r.oid OPERATOR(pg_catalog.=) pg_catalog.pg_partition_root(c.oid)::pg_catalog.oid \
             left join pg_catalog.pg_namespace rn on rn.oid OPERATOR(pg_catalog.=) r.relnamespace \
             left join pg_catalog.pg_index x on x.indrelid OPERATOR(pg_catalog.=) c.oid \
             left join pg_catalog.pg_class i on i.oid OPERATOR(pg_catalog.=) x.indexrelid \
             left join pg_catalog.pg_am am on am.oid OPERATOR(pg_catalog.=) i.relam \
             left join pg_catalog.pg_attribute a on a.attrelid OPERATOR(pg_catalog.=) c.oid and a.attnum OPERATOR(pg_catalog.=) x.indkey[0] \
             where (n.nspname::pg_catalog.text, c.relname::pg_catalog.text) in (select * from rows from (pg_catalog.unnest($1::pg_catalog.text[]), pg_catalog.unnest($2::pg_catalog.text[])))",
            &[&schemas, &names],
        )
        .await?;
    for row in rows {
        let key = (row.get::<_, String>(0), row.get::<_, String>(1));
        if let (Some(schema), Some(root)) = (row.get::<_, Option<String>>(2), row.get::<_, Option<String>>(3)) {
            catalog.roots.insert(key.clone(), (schema, root));
        }
        let leading = catalog.leading.entry(key.clone()).or_default();
        if let (Some(index), Some(column)) = (row.get::<_, Option<String>>(4), row.get::<_, Option<String>>(5)) {
            if row.get::<_, bool>(6) && !leading.contains(&column) {
                leading.push(column.clone());
            }
            if row.get::<_, bool>(7) {
                catalog.textual.insert((key.0.clone(), key.1.clone(), column.clone()));
            }
            catalog.index_leading.insert((key.0.clone(), index), column);
        }
    }
    Ok(catalog)
}

/// The statements of one command line's run, analyzed over one connection, which keeps the engine's
/// answers between them.
pub struct Session {
    connection: Connection,
    /// The server's version ([`open`]).
    pub version: String,
}

impl Session {
    pub async fn open(url: &str) -> Result<Session, Failure> {
        if let Some(refusal) = transaction_pooler(url) {
            return Err(Failure::Error(refusal));
        }
        let Started { client, driver, version, date_style } = connect(url, None).await.map_err(|answer| Failure::of(&answer))?;
        let setup = lock_wait(&client).await;
        Ok(Session { connection: Connection { client: Driven { client, driver, date_style }, url: url.to_string(), bridge: None, answers: AnswerCache::until_cleared(), prepared: Prepared::default(), setup, retired: false }, version: server_version(&version) })
    }

    /// Drops the answers kept from earlier statements, for a caller that outlives a schema change.
    pub fn forget(&mut self) {
        self.connection.answers.clear();
    }

    /// Sets the session up for text an editor sends on its own: read-only, since parsing a statement can run a type's input function, and giving up on a table's lock after `seconds`. A connection that replaces this one is set up the same way.
    pub async fn for_an_editor(&mut self, seconds: u32) -> Result<(), String> {
        let setup = format!("set lock_timeout = '{seconds}s'; set default_transaction_read_only = on");
        self.connection.client.batch_execute(&setup).await.map_err(|e| e.to_string())?;
        self.connection.setup = Some(setup);
        Ok(())
    }

    pub async fn analyze(&mut self, sql: &str) -> Result<Analysis, Failure> {
        self.connection.analyze(sql).await.map_err(|answer| Failure::of(&answer))
    }

    /// Runs a catalog query on this session and returns its rows as JSON values.
    pub async fn query(&mut self, sql: &str) -> Result<Vec<Vec<Value>>, Failure> {
        self.connection.query(sql, &[]).await.map_err(|answer| Failure::of(&answer))
    }

    /// The tables the statement `sql` reads every row of where an index could narrow the read
    /// ([`Connection::scans`]).
    pub async fn scans(&mut self, sql: &str, analysis: &Analysis) -> Result<crate::scans::Planned, Failure> {
        self.connection.scans(sql, analysis).await.map_err(|answer| Failure::of(&answer))
    }
}

impl Program for Postgres {
    fn call(&self, request: &str) -> String {
        reylo_engine_core::api::call::<crate::engines::postgres::Postgres>(request)
    }

    fn fingerprint(&self) -> String {
        cache_fingerprint()
    }

    async fn serve(&mut self, request: &Value) -> Option<Value> {
        let op = request["op"].as_str()?;
        let conn = request["conn"].as_u64().unwrap_or(0);
        let sql = request["sql"].as_str().unwrap_or_default();
        Some(match op {
            "open" => {
                let url = request["url"].as_str().unwrap_or_default();
                let bridge = request["bridge"].as_str().map(String::from);
                if let Some(refusal) = transaction_pooler(url) {
                    return Some(json!({ "status": "error", "message": refusal }));
                }
                match connect(url, bridge.as_deref()).await {
                    Ok(Started { client, driver, version, date_style }) => {
                        let setup = lock_wait(&client).await;
                        self.next += 1;
                        self.connections.insert(self.next, Connection { client: Driven { client, driver, date_style }, url: url.to_string(), bridge, answers: AnswerCache::until_cleared(), prepared: Prepared::default(), setup, retired: false });
                        json!({ "status": "opened", "conn": self.next, "version": server_version(&version) })
                    }
                    Err(failure) => failure,
                }
            }
            "run" => match self.connections.get_mut(&conn) {
                None => closed(conn),
                Some(c) => match c.analyze(sql).await {
                    Ok(mut analysis) => {
                        // A table read whole is a note of the analysis, for the type check's hover.
                        // A plan that fails says nothing, and fails nothing.
                        if analysis.diagnostics.is_empty() {
                            if let Ok(planned) = c.scans(sql, &analysis).await {
                                crate::scans::note(&mut analysis, &planned.scans, "Postgres");
                            }
                        }
                        json!({ "status": "analysis", "analysis": analysis })
                    }
                    Err(failure) => failure,
                },
            },
            // A statement described on the connection, as the engine's own describe reads it: for a
            // host that runs the engine's analysis over this connection itself (EngineCore's `analyze`).
            "describe" => match self.connections.get_mut(&conn) {
                None => closed(conn),
                Some(c) => {
                    if let Err(failure) = c.ready().await {
                        return Some(failure);
                    }
                    let mut result = c.client.prepare(sql).await;
                    if matches!(&result, Err(e) if c.client.is_closed() || answers::ended(e)) {
                        if let Err(failure) = c.reopen().await {
                            return Some(failure);
                        }
                        result = c.client.prepare(sql).await;
                    }
                    match result {
                        Ok(stmt) => json!({
                            "status": "described",
                            "params": stmt.params().iter().map(tokio_postgres::types::Type::oid).collect::<Vec<_>>(),
                            "columns": stmt.columns().iter().map(|col| json!({ "name": col.name(), "oid": col.type_().oid(), "table": col.table_oid().unwrap_or(0), "attnum": col.column_id().map_or(0, i32::from), "typmod": col.type_modifier() })).collect::<Vec<_>>(),
                        }),
                        // The session shared between clients, which says nothing of the statement.
                        Err(e) if e.as_db_error().is_some_and(|d| answers::pooled(d)) => json!({ "status": "error", "message": answers::shared(&e).message }),
                        Err(e) => failure(&e),
                    }
                }
            },
            // A query on the connection, its parameters bound and its values read as the engine's
            // catalog queries are (a host's own catalog queries).
            "query" => match self.connections.get_mut(&conn) {
                None => closed(conn),
                Some(c) => match c.query(sql, &request["params"].as_array().cloned().unwrap_or_default()).await {
                    Ok(rows) => json!({ "status": "rows", "rows": rows }),
                    Err(failure) => failure,
                },
            },
            // The schema's fingerprint, as every host reads it ([`schema`]).
            "schema" => match self.connections.get_mut(&conn) {
                None => closed(conn),
                Some(c) => match c.schema().await {
                    Ok(schema) => schema.answer(),
                    Err(failure) => failure,
                },
            },
            // The schema changed: what the engine was told about the old one is stale.
            "forget" => match self.connections.get_mut(&conn) {
                None => closed(conn),
                Some(c) => {
                    c.answers.clear();
                    c.prepared = Prepared::default();
                    json!({ "status": "ok" })
                }
            },
            "close" => {
                self.connections.remove(&conn);
                json!({ "status": "ok" })
            }
            _ => return None,
        })
    }
}

/// Runs [`LOCK_WAIT`] on a connection that analyzes, and says whether the server took it. A server
/// that refuses it, one that speaks Postgres's protocol without its catalog, is analyzed as before,
/// under its own `lock_timeout`.
pub async fn bound_lock_wait(client: &Client) -> bool {
    let bounded = client.batch_execute(LOCK_WAIT).await.is_ok();
    let _ = client.batch_execute(DISCONNECT_CHECK).await;
    bounded
}

/// [`LOCK_WAIT`] run on a new connection, and kept as what a connection that replaces it runs, where
/// the server took it.
async fn lock_wait(client: &Client) -> Option<String> {
    bound_lock_wait(client).await.then(|| LOCK_WAIT.to_string())
}

fn closed(conn: u64) -> Value {
    json!({ "status": "unreachable", "message": format!("connection {conn} is closed") })
}

/// A connection lost while the engine asked: the database cannot be reached. The host's message is
/// its first line, without the catalog query under it.
fn lost(message: &str) -> Value {
    json!({ "status": "unreachable", "message": message.lines().next().unwrap_or_default() })
}

/// A connection to the database a libpq URL names. Where the URL is the host's bridge to a Unix
/// socket (src/host-url.ts), the connection opens with the bridge's `token`, which is how the bridge
/// knows it from any other local process's, and carries no TLS, which libpq does not use over a
/// Unix socket either.
async fn connect(url: &str, bridge: Option<&str>) -> Result<Started, Value> {
    let Parsed { mut config, check, root, identity: client_cert, unread, .. } = parse(url, &|key| std::env::var(key).ok()).map_err(|message| json!({ "status": "error", "message": message }))?;
    if let Some(message) = refusal(&unread) {
        return Err(json!({ "status": "error", "message": message }));
    }
    // A connection that fails, however it fails, says which of libpq's variables it did not read.
    let note = |mut answer: Value| {
        if let Some(note) = unread_note(&unread) {
            answer["message"] = json!(format!("{}; {note}", answer["message"].as_str().unwrap_or_default()));
        }
        answer
    };
    #[cfg(not(target_family = "wasm"))]
    dsql_login(&mut config).await.map_err(|message| note(json!({ "status": "error", "message": message })))?;
    let identity = client_cert.as_ref().map(|(cert, key, password)| tls::Identity { cert, key, password: *password });
    let timeout = config.get_connect_timeout().copied().unwrap_or(CONNECT_TIMEOUT) + Duration::from_secs(1);
    let each = bridge.is_none().then(|| config.clone());
    let opening = async {
        let Some(token) = bridge else {
            // With no TLS to ask for (`sslmode=disable`, or a Unix socket) no TLS connector is made:
            // tokio-postgres makes one for each host before it reads the mode, and rustls's takes the
            // host for the name the certificate must carry, which a socket's directory is not.
            if config.get_ssl_mode() == SslMode::Disable {
                let (client, connection) = config.connect(tokio_postgres::NoTls).await.map_err(|e| failure(&e))?;
                return Ok(started(client, connection));
            }
            // The TLS settings are read only here, so a certificate file named for TLS that the
            // connection never asks for cannot stop it.
            let mut tls = tls::config(check, root.as_deref(), identity).map_err(|message| json!({ "status": "error", "message": message }))?;
            // Postgres 17 and later refuse a direct TLS connection (`sslnegotiation=direct`) that
            // offers no ALPN protocol `postgresql`; libpq 17 offers it in either negotiation.
            tls.alpn_protocols = vec![b"postgresql".to_vec()];
            let (client, connection) = config.connect(tokio_postgres_rustls::MakeRustlsConnect::new(tls)).await.map_err(|e| failure(&e))?;
            return Ok(started(client, connection));
        };
        let unreachable = |e: std::io::Error| json!({ "status": "unreachable", "message": format!("cannot reach the host's bridge to the socket: {e}") });
        let (host, port) = match (config.get_hosts().first(), config.get_ports().first()) {
            (Some(tokio_postgres::config::Host::Tcp(host)), Some(port)) => (host.clone(), *port),
            _ => return Err(json!({ "status": "error", "message": "the host's bridge names no TCP host and port" })),
        };
        let mut stream = tokio::net::TcpStream::connect((host.as_str(), port)).await.map_err(unreachable)?;
        tokio::io::AsyncWriteExt::write_all(&mut stream, token.as_bytes()).await.map_err(unreachable)?;
        config.ssl_mode(SslMode::Disable);
        let (client, connection) = config.connect_raw(stream, tokio_postgres::NoTls).await.map_err(|e| failure(&e))?;
        Ok(started(client, connection))
    };
    let connecting = async {
        let started: Started = opening.await?;
        // The planner estimates three of the engine's catalog queries above `jit_above_cost`, one in
        // the millions against a default of 100,000, so a server built with JIT compiles them for
        // each statement: about 2.6 seconds, where running them takes 50 milliseconds. A server
        // without the setting refuses it, and then there is nothing to turn off.
        let _ = started.client.batch_execute("set jit = off").await;
        Ok::<Started, Value>(started)
    };
    let outcome = match tokio::time::timeout(timeout, connecting).await {
        Err(_) => Err(json!({ "status": "unreachable", "message": "no answer within the connect timeout" })),
        Ok(Err(answer)) if answer["status"] == "unreachable" => {
            let Some(config) = each else { return Err(note(answer)) };
            let tls = match config.get_ssl_mode() {
                SslMode::Disable => None,
                _ => tls::config(check, root.as_deref(), client_cert.as_ref().map(|(cert, key, password)| tls::Identity { cert, key, password: *password })).ok().map(|mut tls| {
                    tls.alpn_protocols = vec![b"postgresql".to_vec()];
                    tls
                }),
            };
            Err(tokio::time::timeout(timeout, each_address(&config, tls)).await.ok().flatten().unwrap_or(answer))
        }
        Ok(result) => result,
    };
    outcome.map_err(note)
}

/// The login of an Aurora DSQL endpoint, whose password is an IAM token: a URL that names one and
/// carries no password gets a token signed now, for `admin` where it names no user. It is signed
/// again for each connection, since a connection lives for an hour at most and a token for minutes.
/// A password the URL carries is a token someone generated, and is kept.
#[cfg(not(target_family = "wasm"))]
async fn dsql_login(config: &mut Config) -> Result<(), String> {
    if config.get_password().is_some() {
        return Ok(());
    }
    let Some((host, region)) = dsql_region(config) else { return Ok(()) };
    if config.get_user().is_none_or(str::is_empty) {
        config.user(crate::dsql::ADMIN);
    }
    let user = config.get_user().unwrap_or(crate::dsql::ADMIN).to_string();
    // Reading the credentials may run the AWS CLI, which can take a moment.
    let token = tokio::task::spawn_blocking(move || crate::dsql::token_now(&host, &region, &user, &|key| std::env::var(key).ok())).await.map_err(|e| format!("the DSQL login did not finish: {e}"))??;
    config.password(token);
    Ok(())
}

/// What each address of the URL's hosts answers on its own, once a connection to all of them failed.
/// tokio-postgres tries every address and keeps only the last one's error, so an address the network
/// cannot route, as an IPv6 address from a build machine with no IPv6 route, can hide what another
/// address's server answered: a refused login, a TLS setting, a database that does not exist. A
/// server's answer comes first, then each address that answered nothing; `None` where there is only
/// one address, whose error the connection already reported, or where one connects now.
async fn each_address(config: &Config, tls: Option<rustls::ClientConfig>) -> Option<Value> {
    use tokio_postgres::config::Host;
    use tokio_postgres::tls::MakeTlsConnect;
    let ports = config.get_ports();
    let mut targets = Vec::new();
    for i in 0..config.get_hosts().len().max(config.get_hostaddrs().len()) {
        let port = ports.get(i).or(ports.first()).copied().unwrap_or(5432);
        let name = match config.get_hosts().get(i) {
            Some(Host::Tcp(name)) => Some(name.clone()),
            // A Unix socket is one address, which the connection's own error already names.
            Some(_) => return None,
            None => None,
        };
        match (config.get_hostaddrs().get(i), &name) {
            (Some(addr), _) => targets.push((name.clone().unwrap_or_else(|| addr.to_string()), Ok(std::net::SocketAddr::new(*addr, port)))),
            (None, Some(host)) => match tokio::net::lookup_host((host.as_str(), port)).await {
                Ok(addrs) => targets.extend(addrs.map(|addr| (host.clone(), Ok(addr)))),
                Err(e) => targets.push((host.clone(), Err(format!("cannot resolve {host}: {e}")))),
            },
            (None, None) => return None,
        }
    }
    if targets.len() < 2 {
        return None;
    }
    let wait = config.get_connect_timeout().copied().unwrap_or(CONNECT_TIMEOUT);
    let (mut answered, mut silent) = (Vec::new(), Vec::new());
    for (name, addr) in targets {
        let addr = match addr {
            Ok(addr) => addr,
            Err(message) => {
                silent.push(message);
                continue;
            }
        };
        let stream = match tokio::time::timeout(wait, tokio::net::TcpStream::connect(addr)).await {
            Ok(Ok(stream)) => stream,
            Ok(Err(e)) => {
                silent.push(format!("{addr}: error connecting to server: {e}"));
                continue;
            }
            Err(_) => {
                silent.push(format!("{addr}: no answer within the connect timeout"));
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        let result = match &tls {
            None => config.connect_raw(stream, tokio_postgres::NoTls).await.map(|_| ()),
            Some(tls) => {
                let connect = MakeTlsConnect::<tokio::net::TcpStream>::make_tls_connect(&mut tokio_postgres_rustls::MakeRustlsConnect::new(tls.clone()), &name).unwrap_or_else(|never| match never {});
                config.connect_raw(stream, connect).await.map(|_| ())
            }
        };
        match result {
            // It connects now, so the connection's own error is the one to report.
            Ok(()) => return None,
            Err(e) if network(&e) => silent.push(format!("{addr}: {}", failure(&e)["message"].as_str().unwrap_or_default())),
            Err(e) => answered.push((addr, failure(&e))),
        }
    }
    let mut messages: Vec<String> = answered.iter().map(|(addr, answer)| format!("{addr}: {}", answer["message"].as_str().unwrap_or_default())).collect();
    messages.extend(silent);
    let mut out = answered.into_iter().next().map_or_else(|| json!({ "status": "unreachable" }), |(_, answer)| answer);
    out["message"] = json!(messages.join("; "));
    Some(out)
}

/// Whether a connection failed before any server answered it: an I/O error on the way (a refused
/// or unroutable address, a reset), not a server's error, a TLS failure or an authentication step.
fn network(e: &tokio_postgres::Error) -> bool {
    if e.as_db_error().is_some() || tls::failed(e) {
        return false;
    }
    let mut source = std::error::Error::source(e);
    while let Some(s) = source {
        if s.is::<std::io::Error>() {
            return true;
        }
        source = s.source();
    }
    false
}

/// A connection just opened, and what the server reported as it started, which costs no round trip.
struct Started {
    client: Client,
    /// The task that drives the connection: detached unless a [`Driven`] holds it.
    driver: tokio::task::AbortHandle,
    /// `server_version`, as the server writes it.
    version: String,
    /// The session's `DateStyle`: `ISO, MDY`.
    date_style: String,
}

/// The client of a connection just opened, with the server's version and the session's DateStyle
/// from what its startup reported, the connection driven on a task of its own.
fn started<S, T>(client: Client, connection: tokio_postgres::Connection<S, T>) -> Started
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let version = connection.parameter("server_version").unwrap_or_default().to_string();
    let date_style = connection.parameter("DateStyle").unwrap_or_default().to_string();
    let driver = tokio::spawn(async move {
        let _ = connection.await;
    })
    .abort_handle();
    Started { client, driver, version, date_style }
}

/// A libpq URL read: tokio-postgres's configuration, how much of the server's certificate to check,
/// the root certificate file to check it against, and the client certificate to present (its file,
/// its key's, and whether `sslpassword` was given).
struct Parsed {
    config: Config,
    check: Check,
    root: Option<String>,
    identity: Option<(String, String, bool)>,
    /// libpq's variables set for parts the URL leaves out, which the connection does not read.
    unread: Vec<&'static str>,
    /// Whether the URL names no host, so that the connection is to `localhost`.
    local: bool,
}

/// A URL's base without its hosts and ports, its hosts as the URL writes them, and its ports as a
/// comma list in the hosts' order, as a query's `port` takes them. As libpq reads them, a port the
/// URL leaves out of one of several hosts is empty, and the ports are none where the URL writes one
/// host and no port: tokio-postgres reads either as 5432. An `@` in the login or the path is
/// escaped, since tokio-postgres would end the login at the first, where libpq and node-postgres
/// end it at the last.
fn authority(base: &str) -> (String, Vec<String>, Option<String>) {
    let Some((scheme, rest)) = base.split_once("://") else { return (base.to_string(), Vec::new(), None) };
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let (login, list) = authority.rsplit_once('@').map_or(("", authority), |(login, list)| (login, list));
    let at = if authority.contains('@') { "@" } else { "" };
    let base = format!("{scheme}://{}{at}{}", login.replace('@', "%40"), path.replace('@', "%40"));
    if list.is_empty() {
        return (base, Vec::new(), None);
    }
    let (mut hosts, mut ports) = (Vec::new(), Vec::new());
    for chunk in list.split(',') {
        // An IPv6 address is written in brackets, as `[::1]:5433`.
        let (host, port) = match chunk.strip_prefix('[').and_then(|c| c.split_once(']')) {
            Some((host, rest)) => (host, rest.strip_prefix(':')),
            None => chunk.split_once(':').map_or((chunk, None), |(host, port)| (host, Some(port))),
        };
        // An `&` in a host is escaped, since the host moves into the query.
        hosts.push(host.replace('&', "%26"));
        ports.push(port.unwrap_or(""));
    }
    let ports = (hosts.len() > 1 || ports.iter().any(|p| !p.is_empty())).then(|| ports.join(","));
    (base, hosts, ports)
}

/// The endpoint and region of the Aurora DSQL cluster a connection goes to, where its first host is
/// one (`<id>.dsql.<region>.on.aws`): the URL's, or a query's `host`. Its TLS default, its login and
/// what Reylo Migrate does on it are all decided by this, so that none can name a host the others
/// do not.
fn dsql_region(config: &Config) -> Option<(String, String)> {
    #[cfg(target_family = "wasm")]
    return None;
    #[cfg(not(target_family = "wasm"))]
    match config.get_hosts().first() {
        // A host name's case is no part of it, as DNS reads it.
        Some(tokio_postgres::config::Host::Tcp(host)) => {
            let host = host.to_ascii_lowercase();
            crate::dsql::region(&host).map(String::from).map(|region| (host, region))
        }
        _ => None,
    }
}

/// The endpoint, region and role of the Aurora DSQL cluster a libpq URL connects to, read as a
/// connection reads it (a query's `host` included, `admin` where it names no role);
/// none for any other server, or a URL that cannot be read.
pub fn dsql_endpoint_of(url: &str) -> Option<(String, String, String)> {
    let parsed = parse(url, &|key| std::env::var(key).ok()).ok()?;
    let (host, region) = dsql_region(&parsed.config)?;
    Some((host, region, parsed.config.get_user().unwrap_or("admin").to_string()))
}

/// The region of the Aurora DSQL cluster a libpq URL connects to ([`dsql_endpoint_of`]).
pub fn dsql_region_of(url: &str) -> Option<String> {
    dsql_endpoint_of(url).map(|(_, region, _)| region)
}

/// A libpq URL as tokio-postgres's configuration. The URL alone names the connection: a host it
/// leaves out is `localhost`, where postgres.js connects too, and a user the system's (`USER`, from
/// `env`), as libpq takes one. libpq's own variables (`PGHOST`, `PGDATABASE`, `PGPASSWORD`, …) are
/// never read, since node-postgres, postgres.js and libpq each read their own set of them their own
/// way, so a connection that took them would be one driver's and not another's. Those `env` sets
/// for a part the URL leaves out are named, for a failed connection to say so (`unread`).
fn parse(url: &str, env: &dyn Fn(&str) -> Option<String>) -> Result<Parsed, String> {
    let env = |key: &str| env(key).filter(|v| !v.is_empty());
    let (base, query) = url.split_once('?').unwrap_or((url, ""));
    // Each parameter by its decoded name, and once, at its last value, as libpq and node-postgres
    // read a URL, where tokio-postgres adds a repeated host or port to the ones before it.
    let named: Vec<(String, &str)> = query.split('&').filter(|p| !p.is_empty()).map(|pair| (crate::decode(pair.split_once('=').map_or(pair, |(key, _)| key)), pair)).collect();
    let last = |at: usize| !named[at + 1..].iter().any(|(name, _)| *name == named[at].0);
    let named: Vec<(&str, &str)> = named.iter().enumerate().filter(|(at, _)| last(*at)).map(|(_, (name, pair))| (name.as_str(), *pair)).collect();
    // The URL's own hosts and ports, which the query's replace as libpq's and node-postgres's do:
    // tokio-postgres would add the two together. Each host is a `host` of its own, since
    // tokio-postgres reads a query's `host=a,b` as one host named `a,b`, where libpq reads two.
    let (base, hosts, ports) = authority(base);
    let (mut mode, mut flag, mut root, mut binding, mut cert, mut key_file, mut password) = (None, None, None, None, None, None, false);
    let mut kept = Vec::new();
    if !named.iter().any(|(name, _)| *name == "host") {
        kept.extend(hosts.iter().map(|host| format!("host={host}")));
    }
    if let Some(ports) = ports.filter(|_| !named.iter().any(|(name, _)| *name == "port")) {
        kept.push(format!("port={ports}"));
    }
    for (name, pair) in named {
        let value = pair.split_once('=').map_or("", |(_, value)| value);
        // An `@` in a value is escaped too, as `user=me@tenant`: tokio-postgres would read the URL's
        // login up to it.
        let pair = pair.replace('@', "%40");
        match name {
            "sslmode" => mode = Some(crate::decode(value)),
            "ssl" => flag = Some(crate::decode(value)),
            "sslrootcert" => root = Some(crate::decode(value)),
            "sslcert" => cert = Some(crate::decode(value)),
            "sslkey" => key_file = Some(crate::decode(value)),
            "sslpassword" => password = true,
            "channel_binding" => {
                binding = Some(crate::decode(value));
                kept.push(pair);
            }
            // libpq splits the decoded value, an escaped comma included.
            "host" => kept.extend(value.replace("%2C", ",").replace("%2c", ",").split(',').map(|host| format!("host={}", host.replace('@', "%40")))),
            name if KNOWN.contains(&name) => kept.push(pair),
            _ => {}
        }
    }
    // `ssl` is the spelling of node-postgres and postgres.js, which both let `sslmode` override:
    // `true` or `1` is TLS with the certificate and its name checked, as each driver connects, and
    // dropping it would send the password in plain text to a server the application refuses.
    // node-postgres's `no-verify` checks nothing, and postgres.js reads a mode's name here too.
    let flag = match flag.as_deref() {
        None | Some("" | "false" | "0") => None,
        Some("true" | "1") => Some("verify-full".to_string()),
        Some("no-verify") => Some("require".to_string()),
        Some(mode @ ("disable" | "allow" | "prefer" | "require" | "verify-ca" | "verify-full")) => Some(mode.to_string()),
        Some(other) => return Err(format!("ssl={other} is none of true, false, no-verify and a mode sslmode takes: write sslmode=require, sslmode=verify-ca or sslmode=verify-full")),
    };
    // libpq's variables set for what the URL leaves out, which a failed connection names.
    let mut unread: Vec<&'static str> = Vec::new();
    let mut unread_where = |name: &'static str, left_out: bool| {
        if left_out && env(name).is_some() {
            unread.push(name);
        }
    };
    unread_where("PGSSLMODE", mode.is_none() && flag.is_none());
    unread_where("PGSSLROOTCERT", root.is_none());
    unread_where("PGSSLCERT", cert.is_none());
    unread_where("PGSSLKEY", key_file.is_none());
    let mode = mode.or(flag);
    let mode_given = mode.is_some();
    let identity = match (cert, key_file) {
        (Some(cert), Some(key)) => Some((cert, key, password)),
        (None, None) => None,
        _ => return Err("sslcert and sslkey name a client certificate together: name both".to_string()),
    };
    let system = root.as_deref() == Some("system");
    let file = root.filter(|r| r != "system");
    // As libpq: `sslrootcert=system` makes the default `verify-full`, and a root certificate file
    // makes `require` check the chain like `verify-ca`.
    let (ssl, check) = match mode.as_deref().unwrap_or(if system { "verify-full" } else { "prefer" }) {
        "disable" => (SslMode::Disable, Check::Nothing),
        "allow" | "prefer" => (SslMode::Prefer, Check::Nothing),
        "require" => (SslMode::Require, if system { Check::Full } else if file.is_some() { Check::Chain } else { Check::Nothing }),
        "verify-ca" => (SslMode::Require, if system { Check::Full } else { Check::Chain }),
        "verify-full" => (SslMode::Require, Check::Full),
        other => return Err(format!("sslmode={other} is none of disable, allow, prefer, require, verify-ca and verify-full")),
    };
    // Channel binding needs TLS to bind to.
    let ssl = if binding.as_deref() == Some("require") { SslMode::Require } else { ssl };
    let text = if kept.is_empty() { base.to_string() } else { format!("{base}?{}", kept.join("&")) };
    let mut config: Config = text.parse().map_err(|e: tokio_postgres::Error| format!("cannot read the URL: {e}"))?;
    unread_where("PGHOST", config.get_hosts().is_empty() && config.get_hostaddrs().is_empty());
    unread_where("PGPORT", config.get_ports().is_empty());
    unread_where("PGUSER", config.get_user().is_none_or(str::is_empty));
    unread_where("PGPASSWORD", config.get_password().is_none());
    unread_where("PGDATABASE", config.get_dbname().is_none());
    unread_where("PGOPTIONS", config.get_options().is_none());
    let local = config.get_hosts().is_empty() && config.get_hostaddrs().is_empty();
    if local {
        config.host("localhost");
    }
    // An Aurora DSQL endpoint, as the hosts the connection goes to name it (the URL's or a query's
    // `host`), the one place it is decided: it takes TLS only, with a certificate of Amazon's public
    // roots, so the default is to check it, and a login token never goes over a connection that was
    // not; and its one built-in role is `admin`, which no system user is named after.
    let dsql = dsql_region(&config).is_some();
    // Its login token is signed for its one endpoint, and a connection that fell back to another host
    // would be no DSQL's, though read as one: an endpoint is the URL's only host.
    #[cfg(not(target_family = "wasm"))]
    if config.get_hosts().len() > 1 && config.get_hosts().iter().any(|h| matches!(h, tokio_postgres::config::Host::Tcp(name) if crate::dsql::region(&name.to_ascii_lowercase()).is_some())) {
        return Err("the URL names an Aurora DSQL endpoint beside other hosts: a DSQL cluster is reached at its one endpoint, so name it alone".to_string());
    }
    let (ssl, check) = if dsql && !mode_given && file.is_none() && !system { (SslMode::Require, Check::Full) } else { (ssl, check) };
    #[cfg(not(target_family = "wasm"))]
    if dsql && config.get_user().is_none_or(str::is_empty) {
        config.user(crate::dsql::ADMIN);
    }
    // An empty user is none, as libpq reads `postgres://:secret@h/d`: the system's, as libpq takes one.
    if config.get_user().is_none_or(str::is_empty) {
        if let Some(user) = env("USER").or_else(|| env("USERNAME")) {
            config.user(user);
        }
    }
    // WASI has sockets for TCP and UDP alone: a Unix socket is opened by the host, which bridges it
    // over TCP (src/host-url.ts), so one that reaches the component is refused by name.
    #[cfg(target_family = "wasm")]
    for host in config.get_hosts() {
        let tokio_postgres::config::Host::Tcp(name) = host;
        if name.starts_with('/') {
            return Err(format!("host={name} is a Unix socket's directory, which this engine cannot open: connect over TCP, as host=localhost"));
        }
    }
    // libpq asks for no TLS over a Unix socket, whatever sslmode says, and a socket's directory is
    // no name a certificate could carry: where every host is a socket, the connection has none.
    #[cfg(unix)]
    let ssl = if !config.get_hosts().is_empty() && config.get_hosts().iter().all(|h| matches!(h, tokio_postgres::config::Host::Unix(_))) { SslMode::Disable } else { ssl };
    config.ssl_mode(ssl);
    if config.get_connect_timeout().is_none() {
        config.connect_timeout(CONNECT_TIMEOUT);
    }
    // The variables in libpq's order, as a reader looks for them.
    const ORDER: [&str; 10] = ["PGHOST", "PGPORT", "PGUSER", "PGPASSWORD", "PGDATABASE", "PGOPTIONS", "PGSSLMODE", "PGSSLROOTCERT", "PGSSLCERT", "PGSSLKEY"];
    unread.sort_by_key(|name| ORDER.iter().position(|o| o == name));
    Ok(Parsed { config, check, root: file, identity, unread, local })
}

/// What a connection that failed says of libpq's variables set for parts its URL leaves out, which
/// Reylo never reads: how to name each in the URL's query instead, as the parameter that names its
/// part, which holds a socket's directory or a TLS file as well as a host or a database. The engine
/// knows neither where its URL came from nor, behind the bridge to a Unix socket, its whole query,
/// so it names the parameters alone.
fn unread_note(unread: &[&str]) -> Option<String> {
    let (last, rest) = unread.split_last()?;
    let names = if rest.is_empty() { last.to_string() } else { format!("{} and {last}", rest.join(", ")) };
    let (verb, them) = if rest.is_empty() { ("is", "it") } else { ("are", "them") };
    fn parameter(name: &str) -> &str {
        match name {
            "PGHOST" => "host",
            "PGPORT" => "port",
            "PGUSER" => "user",
            "PGPASSWORD" => "password",
            "PGDATABASE" => "dbname",
            "PGOPTIONS" => "options",
            other => &other[2..],
        }
    }
    let pairs: Vec<String> = unread.iter().map(|name| format!("{}=${{{name}}}", parameter(name).to_ascii_lowercase())).collect();
    Some(format!("{names} {verb} set, and Reylo reads the connection from its URL alone: add {them} to its query, as {} (direct_url in .reylo.yaml can name the variables)", pairs.join("&")))
}

/// libpq's variables that choose which server, role, database or schema a connection reaches.
const TARGET: [&str; 5] = ["PGHOST", "PGPORT", "PGUSER", "PGDATABASE", "PGOPTIONS"];

/// Why a URL is refused before it connects: it leaves out a part one of libpq's variables names,
/// one that chooses where the connection goes, so it would reach somewhere other than where libpq
/// and the drivers that read the variable would, and a migration would run there. A password or a
/// TLS setting it leaves out chooses nothing: a connection that needs one fails, and says so.
fn refusal(unread: &[&str]) -> Option<String> {
    unread.iter().any(|name| TARGET.contains(name)).then(|| unread_note(unread)).flatten()
}

/// What pg_dump's environment holds for a URL once every one of libpq's variables is removed from
/// it, so that it reaches what the engine's connection does: `localhost` for a URL with no host,
/// where libpq would take the default Unix socket, and the system's user for one with no user.
pub fn libpq_defaults(url: &str) -> Result<Vec<(&'static str, String)>, String> {
    let Parsed { config, local, .. } = parse(url, &|key| std::env::var(key).ok())?;
    let mut defaults: Vec<_> = local.then(|| ("PGHOST", "localhost".to_string())).into_iter().collect();
    defaults.extend(config.get_user().map(|user| ("PGUSER", user.to_string())));
    Ok(defaults)
}

/// What a failed call means to the host: a refused login (class 28), a database that cannot be
/// reached (no answer from the server, class 08, or a FATAL error such as a database that does not
/// exist), a TLS handshake that failed (a setting to fix), or the server's error for what it was
/// asked, with the character it points at where it points at one, which a host of the engine's own
/// analysis hands back to it: the engine reads a SQL function's body by where the server says a
/// name in it is no column.
fn failure(e: &tokio_postgres::Error) -> Value {
    match e.as_db_error() {
        Some(d) => {
            let code = d.code().code();
            // Aurora DSQL refuses a login token as a connection failure (08006): one it would not
            // take for the role, or one signed by an identity that may not connect as it.
            let dsql_refused = code == "08006" && d.message() == "unable to accept connection, access denied";
            if dsql_refused {
                return json!({ "status": "refused", "code": code, "message": "Aurora DSQL refused the login token: the AWS identity it was signed with may not connect as this role (dsql:DbConnectAdmin for admin, dsql:DbConnect and an `aws iam grant` for another), or the token expired" });
            }
            let status = if code.starts_with("28") {
                "refused"
            } else if code.starts_with("08") || matches!(d.parsed_severity(), Some(tokio_postgres::error::Severity::Fatal | tokio_postgres::error::Severity::Panic)) {
                "unreachable"
            } else {
                "error"
            };
            let mut out = json!({ "status": status, "message": d.message(), "code": code });
            if let Some(tokio_postgres::error::ErrorPosition::Original(position)) = d.position() {
                out["position"] = json!(position);
            }
            out
        }
        None => {
            // The driver's own words, with the operating system's reason under them.
            let mut message = e.to_string();
            let mut source = std::error::Error::source(e);
            while let Some(s) = source {
                let text = s.to_string();
                if !message.contains(&text) {
                    message = format!("{message}: {text}");
                }
                source = s.source();
            }
            json!({ "status": if tls::failed(e) { "error" } else { "unreachable" }, "message": message })
        }
    }
}

#[cfg(test)]
mod tests {
    /// A FATAL at the connection's start is a database that cannot be reached, whatever language the
    /// server names its severity in.
    #[test]
    fn a_fatal_error_in_another_language_is_unreachable() {
        let url = crate::clients::tokio_postgres::tests::refusing(false, &[(b'S', "ВАЖНО"), (b'V', "FATAL"), (b'C', "3D000"), (b'M', "база данных \"app\" не существует")]);
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let error = runtime.block_on(tokio_postgres::connect(&url, tokio_postgres::NoTls)).err().expect("refused");
        assert_eq!(super::failure(&error)["status"], "unreachable");
    }

    /// The DateStyle error ([`super::held_to_iso`]) turns on the session's style, which the schema's
    /// fingerprint reads, so an entry that holds the error goes when the style does.
    #[test]
    fn the_schema_fingerprint_reads_the_date_style_the_program_reports_on() {
        assert!(crate::engines::postgres::schema_fingerprint::QUERY.contains("current_setting('DateStyle'"));
    }

    use super::*;

    fn no_env(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn an_analysis_refuses_supabases_transaction_pooler_alone() {
        let refusal = transaction_pooler("postgresql://postgres.abc:p%40ss@AWS-1-us-east-1.pooler.supabase.com:6543/postgres?sslmode=require").expect("the transaction pooler");
        assert!(refusal.starts_with("AWS-1-us-east-1.pooler.supabase.com:6543 is Supabase's transaction pooler"), "{refusal}");
        assert!(!refusal.contains("p@ss") && !refusal.contains("p%40ss"), "{refusal}");
        assert!(transaction_pooler("postgresql://postgres.abc:x@aws-1-us-east-1.pooler.supabase.com.:6543/postgres").is_some(), "the host's absolute form");
        // Its session pooler, the direct connection, and another host's port 6543 take an analysis.
        for url in [
            "postgresql://postgres.abc:x@aws-1-us-east-1.pooler.supabase.com:5432/postgres",
            "postgresql://postgres:x@db.abc.supabase.co:5432/postgres",
            "postgresql://postgres.abc:x@db.abc.supabase.co:6543/postgres",
            "postgresql://u@my-pooler.example.com:6543/app",
            "postgresql://u@pooler.supabase.com.example.com:6543/app",
            "postgresql://u@127.0.0.1:6543/app",
        ] {
            assert_eq!(transaction_pooler(url), None, "{url}");
        }
    }

    #[test]
    fn a_url_keeps_what_tokio_postgres_reads_and_reads_the_tls_parameters_itself() {
        let Parsed { config, check, root, identity, .. } = parse("postgres://app:p%40ss@db.example.com:5433/app?sslmode=verify-ca&sslrootcert=%2Ftmp%2Froot.pem&sslcert=%2Ftmp%2Fc.pem&sslkey=%2Ftmp%2Fc.key&sslpassword=x&application_name=x", &no_env).unwrap();
        assert_eq!(config.get_ssl_mode(), SslMode::Require);
        assert_eq!(check, Check::Chain);
        assert_eq!(root.as_deref(), Some("/tmp/root.pem"));
        assert_eq!(identity, Some(("/tmp/c.pem".to_string(), "/tmp/c.key".to_string(), true)));
        assert_eq!(config.get_application_name(), Some("x"));
        assert_eq!(config.get_password(), Some(&b"p@ss"[..]));
        assert_eq!(config.get_connect_timeout(), Some(&CONNECT_TIMEOUT));
        assert!(parse("postgres://h/d?sslcert=c.pem", &no_env).is_err());
    }

    #[test]
    fn the_querys_hosts_and_ports_replace_the_urls_as_libpq_reads_them() {
        use tokio_postgres::config::Host;
        let hosts = |url: &str, env: &dyn Fn(&str) -> Option<String>| {
            let Parsed { config, .. } = parse(url, env).unwrap();
            (config.get_hosts().to_vec(), config.get_ports().to_vec(), config.get_dbname().map(String::from))
        };
        let tcp = |name: &str| Host::Tcp(name.to_string());
        // The query's host alone, and the URL's port kept where the query names none.
        assert_eq!(hosts("postgres://u@localhost:5433/d?host=db.internal", &no_env), (vec![tcp("db.internal")], vec![5433], Some("d".to_string())));
        #[cfg(unix)]
        assert_eq!(hosts("postgres://u@localhost/d?host=/var/run/postgresql", &no_env).0, vec![Host::Unix("/var/run/postgresql".into())]);
        // The query's port alone, for the URL's one host.
        assert_eq!(hosts("postgres://u@h/d?port=6543", &no_env), (vec![tcp("h")], vec![6543], Some("d".to_string())));
        // A port the URL leaves out is 5432's, whatever PGPORT says.
        let env = |key: &str| (key == "PGPORT").then(|| "6544".to_string());
        assert!(hosts("postgres://u@h/d", &env).1.is_empty());
        // Several hosts, their ports in order, an IPv6 address, and a host without a port.
        assert_eq!(hosts("postgres://u@a:1,[::1]:2,b/d", &no_env), (vec![tcp("a"), tcp("::1"), tcp("b")], vec![1, 2, 5432], Some("d".to_string())));
        // Several hosts from the query, each its own; several from the URL with no port keep 5432, as libpq's do.
        assert_eq!(hosts("postgres://u@/d?host=a,b&port=1,2", &no_env).0, vec![tcp("a"), tcp("b")]);
        assert_eq!(hosts("postgres://u@a,b/d", &env).1, vec![5432, 5432]);
        // An `@` in the password without a host, or in the database's name, and an escaped comma in a host's list.
        let Parsed { config, .. } = parse("postgres://u:p@ss@/my@db?host=%2Fa%2C%2Fb", &no_env).unwrap();
        assert_eq!((config.get_password(), config.get_dbname(), config.get_hosts().len()), (Some(&b"p@ss"[..]), Some("my@db"), 2));
        // An empty `user=` is the system's user.
        assert_eq!(parse("postgres://h/d?user=", &|key| match key { "PGUSER" => Some("ci".to_string()), "USER" => Some("me".to_string()), _ => None }).unwrap().config.get_user(), Some("me"));
        // An `@` in the password or in a value, written unescaped.
        let Parsed { config, .. } = parse("postgres://u:p@ss@h/d?user=me@tenant", &no_env).unwrap();
        assert_eq!((config.get_hosts(), config.get_password(), config.get_user()), (&[tcp("h")][..], Some(&b"p@ss"[..]), Some("me@tenant")));
        // A repeated parameter is its last, and a parameter's name is read decoded.
        assert_eq!(hosts("postgres://u@/d?host=a&port=1&host=b&dbname=x&%64bname=y", &no_env), (vec![tcp("b")], vec![1], Some("y".to_string())));
        assert_eq!(hosts("postgres://u@/d?%68ost=c", &no_env).0, vec![tcp("c")]);
        #[cfg(unix)]
        assert_eq!(hosts("postgres://u@%2Ftmp%2Fpg&dev/d", &no_env).0, vec![Host::Unix("/tmp/pg&dev".into())]);
        let Parsed { config, .. } = parse("postgres://u@h/d?%73slmode=disable", &no_env).unwrap();
        assert_eq!(config.get_ssl_mode(), SslMode::Disable);
    }

    #[test]
    fn the_url_alone_names_the_connection_and_libpqs_variables_are_never_read() {
        let env = |key: &str| match key {
            "PGHOST" => Some("db.internal".to_string()),
            "PGPORT" => Some("6543".to_string()),
            "PGUSER" => Some("ci".to_string()),
            "PGPASSWORD" => Some("secret".to_string()),
            "PGDATABASE" => Some("app".to_string()),
            "PGSSLMODE" => Some("require".to_string()),
            "PGOPTIONS" => Some("-c search_path=tenant".to_string()),
            _ => None,
        };
        // Each driver reads its own set of libpq's variables its own way, so the engine reads none:
        // a URL that leaves everything out connects to localhost, as the system's user.
        let with_user = |key: &str| if key == "USER" { Some("me".to_string()) } else { env(key) };
        let Parsed { config, unread, .. } = parse("postgres:///", &with_user).unwrap();
        assert_eq!(config.get_hosts(), &[tokio_postgres::config::Host::Tcp("localhost".to_string())]);
        assert!(config.get_ports().is_empty());
        assert_eq!((config.get_user(), config.get_password(), config.get_dbname(), config.get_options()), (Some("me"), None, None, None));
        assert_eq!(config.get_ssl_mode(), SslMode::Prefer);
        // What the URL leaves out and a variable sets, which a failed connection names, in libpq's order.
        assert_eq!(unread, ["PGHOST", "PGPORT", "PGUSER", "PGPASSWORD", "PGDATABASE", "PGOPTIONS", "PGSSLMODE"]);
        assert_eq!(unread_note(&unread).unwrap(), "PGHOST, PGPORT, PGUSER, PGPASSWORD, PGDATABASE, PGOPTIONS and PGSSLMODE are set, and Reylo reads the connection from its URL alone: add them to its query, as host=${PGHOST}&port=${PGPORT}&user=${PGUSER}&password=${PGPASSWORD}&dbname=${PGDATABASE}&options=${PGOPTIONS}&sslmode=${PGSSLMODE} (direct_url in .reylo.yaml can name the variables)");
        // A part the URL names is no variable's to name.
        let Parsed { config, unread, .. } = parse("postgres://u:p@h:1/d?sslmode=disable&options=-c%20x%3D1", &env).unwrap();
        assert_eq!((config.get_user(), config.get_ports(), config.get_ssl_mode()), (Some("u"), &[1u16][..], SslMode::Disable));
        assert!(unread.is_empty());
        assert_eq!(unread_note(&["PGSSLROOTCERT"]).unwrap(), "PGSSLROOTCERT is set, and Reylo reads the connection from its URL alone: add it to its query, as sslrootcert=${PGSSLROOTCERT} (direct_url in .reylo.yaml can name the variables)");
        assert_eq!(unread_note(&[]), None);
        // A URL is refused where a variable would choose a different server, role, database or
        // schema than it does, and only a failed connection names a password or a TLS file.
        assert_eq!(refusal(&["PGPASSWORD", "PGDATABASE"]), unread_note(&["PGPASSWORD", "PGDATABASE"]));
        for name in TARGET {
            assert!(refusal(&[name]).is_some(), "{name}");
        }
        assert_eq!(refusal(&["PGPASSWORD", "PGSSLMODE", "PGSSLROOTCERT", "PGSSLCERT", "PGSSLKEY"]), None);
        // An empty user is none, and the system's.
        assert_eq!(parse("postgres://:p@h/d", &with_user).unwrap().config.get_user(), Some("me"));
        let Parsed { config, local, .. } = parse("postgres:///d", &|key| (key == "USER").then(|| "me".to_string())).unwrap();
        assert_eq!((config.get_hosts(), config.get_user(), local), (&[tokio_postgres::config::Host::Tcp("localhost".to_string())][..], Some("me"), true));
        // A host the URL names, in its authority, its query or as an address, is no default.
        for url in ["postgres://h/d", "postgres:///d?host=%2Ftmp", "postgres:///d?hostaddr=127.0.0.1"] {
            assert!(!parse(url, &no_env).unwrap().local, "{url}");
        }
    }

    #[test]
    fn pg_dump_takes_the_engines_defaults() {
        // pg_dump would take the default Unix socket where the engine connects to localhost.
        assert!(libpq_defaults("postgres:///d").unwrap().contains(&("PGHOST", "localhost".to_string())));
        assert_eq!(libpq_defaults("postgres://u@h/d").unwrap(), [("PGUSER", "u".to_string())]);
        assert_eq!(libpq_defaults("postgres://u@/d?host=%2Ftmp").unwrap(), [("PGUSER", "u".to_string())]);
    }

    #[test]
    fn the_tls_modes_check_what_libpq_checks() {
        let check = |url: &str| parse(url, &no_env).map(|p| (p.config.get_ssl_mode(), p.check)).unwrap();
        assert_eq!(check("postgres://h/d"), (SslMode::Prefer, Check::Nothing));
        assert_eq!(check("postgres://h/d?sslmode=disable"), (SslMode::Disable, Check::Nothing));
        assert_eq!(check("postgres://h/d?sslmode=require"), (SslMode::Require, Check::Nothing));
        assert_eq!(check("postgres://h/d?sslmode=require&sslrootcert=r.pem"), (SslMode::Require, Check::Chain));
        assert_eq!(check("postgres://h/d?sslmode=verify-full"), (SslMode::Require, Check::Full));
        assert_eq!(check("postgres://h/d?sslrootcert=system"), (SslMode::Require, Check::Full));
        assert_eq!(check("postgres://h/d?channel_binding=require"), (SslMode::Require, Check::Nothing));
        assert!(parse("postgres://h/d?sslmode=sometimes", &no_env).is_err());
    }

    #[test]
    fn a_statement_whose_dates_the_session_writes_in_another_style_is_an_error() {
        use reylo_engine_core::api::Column;
        use reylo_engine_core::types::{DateTimeType, DateType, Field, InstantType, Kind, RangeType, Slot, Type};
        let date = || Type::new(Kind::Date(DateType::default()));
        let analysis = |columns: Vec<Type>, style: &str| {
            let sql = "select placed_at, n from orders";
            let mut a = reylo_engine_core::analysis::bare_of(sql, reylo_engine_core::dialect::Dialect::Postgres, Vec::new());
            a.columns = columns.into_iter().enumerate().map(|(i, ty)| Column::new(format!("c{i}"), ty, false)).collect();
            held_to_iso(&mut a, sql, style);
            a.diagnostics.iter().map(|d| (d.code, d.start, d.length, d.message.clone())).collect::<Vec<_>>()
        };
        // The ISO style, whatever the order of its fields, and a session that reported none.
        for style in ["ISO, MDY", "ISO, DMY", "iso, ymd", ""] {
            assert!(analysis(vec![date()], style).is_empty(), "{style}");
        }
        // Another style: an error over the statement, naming the first such column and the style.
        let found = analysis(vec![Type::integer(32), date()], "SQL, DMY");
        assert_eq!(found.iter().map(|(code, start, length, _)| (*code, *start, *length)).collect::<Vec<_>>(), [(DATE_STYLE, 0, 31)]);
        assert!(found[0].3.starts_with("Column \"c1\" holds a date or a time, which this database writes in the SQL style (its DateStyle is SQL, DMY,"), "{}", found[0].3);
        // A timestamp, a timestamptz, and each inside an array, a range or a row value.
        let inside: Vec<Type> = vec![
            Type::new(Kind::DateTime(DateTimeType::default())),
            Type::new(Kind::Instant(InstantType::default())),
            Type::array(Slot::non_null(date())),
            Type::new(Kind::Range(RangeType { subtype: Box::new(date()) })),
            Type::structure(vec![Field::new("d", date(), true)]),
        ];
        for ty in inside {
            assert_eq!(analysis(vec![ty.clone()], "German, DMY").len(), 1, "{ty:?}");
        }
        // JSON is ISO's text under every style, and a statement with no date has nothing to say.
        assert!(analysis(vec![Type::json(), Type::json_of(Slot::non_null(date())), Type::text(), Type::integer(64)], "Postgres, MDY").is_empty());
    }

    #[test]
    fn ssl_is_read_as_node_postgres_and_postgres_js_read_it() {
        let check = |url: &str| parse(url, &no_env).map(|p| (p.config.get_ssl_mode(), p.check)).unwrap();
        // TLS with the certificate and its name checked, as both drivers connect.
        assert_eq!(check("postgres://h/d?ssl=true"), (SslMode::Require, Check::Full));
        assert_eq!(check("postgres://h/d?ssl=1"), (SslMode::Require, Check::Full));
        assert_eq!(check("postgres://h/d?ssl=no-verify"), (SslMode::Require, Check::Nothing));
        assert_eq!(check("postgres://h/d?ssl=require"), (SslMode::Require, Check::Nothing));
        assert_eq!(check("postgres://h/d?ssl=verify-ca&sslrootcert=r.pem"), (SslMode::Require, Check::Chain));
        // `false` asks for nothing, and `sslmode` overrides it, in the URL and not from the environment.
        assert_eq!(check("postgres://h/d?ssl=false"), (SslMode::Prefer, Check::Nothing));
        assert_eq!(check("postgres://h/d?ssl=true&sslmode=disable"), (SslMode::Disable, Check::Nothing));
        assert_eq!(check("postgres://h/d?sslmode=require&ssl=true"), (SslMode::Require, Check::Nothing));
        let env = |key: &str| (key == "PGSSLMODE").then(|| "disable".to_string());
        assert_eq!(parse("postgres://h/d?ssl=true", &env).unwrap().config.get_ssl_mode(), SslMode::Require);
        assert_eq!(parse("postgres://h/d", &env).unwrap().config.get_ssl_mode(), SslMode::Prefer);
        assert!(parse("postgres://h/d?ssl=sometimes", &no_env).is_err_and(|e| e.contains("sslmode=verify-full")));
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn an_aurora_dsql_endpoint_is_known_by_the_host_the_connection_goes_to() {
        let read = |url: &str, env: &dyn Fn(&str) -> Option<String>| parse(url, env).map(|p| (p.config.get_ssl_mode(), p.check, p.config.get_user().map(String::from), dsql_region(&p.config).map(|(_, r)| r))).unwrap();
        let dsql = (SslMode::Require, Check::Full, Some("admin".to_string()), Some("us-east-1".to_string()));
        // The URL's host and a query's `host`: each is checked over TLS and signed for as admin.
        assert_eq!(read("postgres://abc123.dsql.us-east-1.on.aws/postgres", &no_env), dsql);
        assert_eq!(read("postgres://ABC123.DSQL.US-EAST-1.ON.AWS/postgres", &no_env), dsql);
        // An endpoint is named alone, or the connection could fall back to a host that is no DSQL's.
        assert!(parse("postgres://abc123.dsql.us-east-1.on.aws,db.example.com/postgres", &no_env).is_err_and(|e| e.contains("Aurora DSQL endpoint beside other hosts")));
        assert!(parse("postgres:///postgres?host=db.example.com,abc123.dsql.us-east-1.on.aws", &no_env).is_err());
        assert_eq!(read("postgres:///postgres?host=abc123.dsql.us-east-1.on.aws", &no_env), dsql);
        // libpq's variables name no host, a DSQL one neither.
        assert_eq!(read("postgres:///postgres", &|key| (key == "PGHOST").then(|| "abc123.dsql.us-east-1.on.aws".to_string())).3, None);
        // A query's `host` replaces the URL's, so the host the connection goes to decides, either way.
        assert_eq!(read("postgres://db.example.com/postgres?host=abc123.dsql.us-east-1.on.aws", &no_env), dsql);
        assert_eq!(read("postgres://abc123.dsql.us-east-1.on.aws/postgres?host=db.example.com", &no_env).3, None);
        // A mode the URL states is kept, and any other server is no DSQL endpoint.
        assert_eq!(read("postgres://abc123.dsql.us-east-1.on.aws/postgres?sslmode=require", &no_env).1, Check::Nothing);
        assert_eq!(read("postgres://u@db.example.com/postgres", &no_env), (SslMode::Prefer, Check::Nothing, Some("u".to_string()), None));
    }

    #[cfg(unix)]
    #[test]
    fn a_unix_socket_connects_without_tls_as_libpq_does() {
        let mode = |url: &str| parse(url, &no_env).unwrap().config.get_ssl_mode();
        assert_eq!(mode("postgres://u@/d?host=/tmp"), SslMode::Disable);
        assert_eq!(mode("postgres://u@/d?host=/tmp&sslmode=require"), SslMode::Disable);
        assert_eq!(mode("postgres://u@db.example.com/d"), SslMode::Prefer);
        // PGHOST names no socket: the URL alone does.
        let env = |key: &str| (key == "PGHOST").then(|| "/var/run/postgresql".to_string());
        assert_eq!(parse("postgres:///d", &env).unwrap().config.get_ssl_mode(), SslMode::Prefer);
    }
}
