//! The MySQL program: connections over mysql_async, opened from the URL a mysql2 project writes,
//! with its TLS settings read here, since mysql_async refuses a URL parameter it does not know. A
//! MariaDB server is refused before anything is analyzed on it, as the type check refuses it
//! (src/connection.ts, `notMysql`), and each statement is analyzed over a connection by the replay
//! loop of `reylo-engine`, which keeps the connection's answers between statements. A connection
//! the server dropped while it sat idle (a restart, `wait_timeout`) is opened again for the request
//! that finds it dropped.

use crate::{Failure, Program};
use mysql_async::prelude::Queryable;
use mysql_async::{ClientIdentity, Conn, Opts, OptsBuilder, SslOpts};
use crate::clients::mysql_async::{self as answers, Describe};
use crate::{AnswerCache, HostErrorKind, ReplayError};
use reylo_engine_core::api::Analysis;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::Duration;

/// How long a connection attempt may take, as mysql2's default `connectTimeout`.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// The error a server answers a refused login with.
const ACCESS_DENIED: u16 = 1045;

/// The connection attribute that carries the token of the host's bridge to a Unix socket.
const BRIDGE_ATTRIBUTE: &str = "reylo_bridge";

/// What every analysis connection runs once it opens: a `lock_wait_timeout` as long as a connection
/// may take to open, so that a metadata lock on a table a statement names ends the analysis with a
/// message rather than stalling the type check until it is released. The usual one is an `alter
/// table` waiting behind another session's open transaction, behind which every new statement on the
/// table queues, a prepare included. MySQL's own default waits a year. A shorter one the session
/// already has is kept.
const LOCK_WAIT: &str = "set session lock_wait_timeout = cast(least(@@session.lock_wait_timeout, 10) as unsigned)";

#[derive(Default)]
pub struct Mysql {
    connections: HashMap<u64, Connection>,
    next: u64,
}

struct Connection {
    conn: Conn,
    /// The URL it was opened from, and the token of the host's bridge to a Unix socket, to open it again.
    url: String,
    bridge: Option<String>,
    /// The engine's answers, kept between statements as the loader's session keeps them.
    answers: AnswerCache<Describe>,
    /// What a session of this connection runs under, set again on a connection that replaces it.
    setup: Option<String>,
}

impl Connection {
    /// The tables the statement reads every row of where an index could narrow the read
    /// ([`crate::scans::mysql`]), from `explain format=json` of its rewritten text. MySQL plans with
    /// the parameters' values, so each is bound to a value of its type (a null would make every
    /// comparison false and the plan empty). A statement MySQL won't plan so reports none; one
    /// whose plan ends at a key lookup that finds no row (`no matching row in const table`) reports
    /// none of the tables joined after it.
    async fn scans(&mut self, analysis: &Analysis) -> Result<crate::scans::Planned, Failure> {
        let conn = &mut self.conn;
        // MySQL resolves a key lookup with its value while it plans, so each parameter takes a value
        // of its own: two bound to one value would make a range empty and end the plan there.
        let values: Vec<mysql_async::Value> = analysis.rewritten.order.iter().enumerate().map(|(i, name)| example(analysis.params.iter().find(|p| p.name == *name).map(|p| &p.ty.kind), i)).collect();
        let explained: Result<Option<String>, mysql_async::Error> = conn.exec_first(format!("explain format=json {}", analysis.rewritten.sql), values).await;
        let plan = match explained {
            Ok(Some(text)) => text,
            Ok(None) => return Ok(Default::default()),
            // Only a connection lost is a failure: a statement the server or the driver won't
            // explain (one whose text the driver reads a `:name` in) has no plan to read.
            Err(e @ mysql_async::Error::Io(_)) => return Err(Failure::Unreachable(e.to_string())),
            Err(e) => return Ok(crate::scans::Planned { scans: Vec::new(), unchecked: Some(format!("with an error: {e}")) }),
        };
        let Ok(plan) = serde_json::from_str::<Value>(&plan) else { return Ok(Default::default()) };
        let lost = |e: mysql_async::Error| Failure::Unreachable(e.to_string());
        // The statement as MySQL rewrote it, which names each alias's table.
        let notes: Vec<(String, u32, String)> = conn.query("show warnings").await.map_err(lost)?;
        let rewritten = notes.iter().find(|(_, code, _)| *code == 1003).map_or("", |(_, _, text)| text.as_str());
        // Each table with its database, as the rewritten statement names it, and the first column of
        // each index MySQL can read a comparison through (not a FULLTEXT or SPATIAL index, nor an
        // invisible one), from each of those databases.
        let tables = crate::scans::mysql_aliases(rewritten);
        let mut databases: Vec<String> = tables.values().map(|(db, _)| db.clone()).collect();
        databases.sort();
        databases.dedup();
        let mut leading: HashMap<(String, String), HashMap<String, String>> = HashMap::new();
        if !databases.is_empty() {
            let marks = vec!["?"; databases.len()].join(", ");
            let first: Vec<(String, String, String, String)> = conn
                .exec(format!("select table_schema, table_name, index_name, column_name from information_schema.statistics where table_schema in ({marks}) and seq_in_index = 1 and column_name is not null and index_type not in ('FULLTEXT', 'SPATIAL') and is_visible = 'YES'"), databases)
                .await
                .map_err(lost)?;
            for (db, table, index, column) in first {
                leading.entry((db, table)).or_default().insert(index, column);
            }
        }
        Ok(crate::scans::mysql(&plan, &tables, &leading))
    }

    /// A query's rows, as mysql2 reads them, over the connection opened again once where it was
    /// lost; a failure is the answer the program gives for it.
    async fn rows(&mut self, text: String) -> Result<Vec<Vec<Value>>, Value> {
        let mut result = rows(&mut self.conn, text.clone()).await;
        if matches!(result, Err(ref e) if !matches!(e, mysql_async::Error::Server(_))) && self.lost().await {
            self.reopen().await?;
            result = rows(&mut self.conn, text).await;
        }
        result.map_err(|e| failure(&e))
    }

    /// Whether the connection is gone, after a call failed with something other than the server's
    /// answer: mysql_async tells a lost connection apart from no other failure, so it is asked.
    async fn lost(&mut self) -> bool {
        self.conn.ping().await.is_err()
    }

    /// The connection opened again where the server dropped it, as the old one is.
    async fn reopen(&mut self) -> Result<(), Value> {
        let mut conn = connect(&self.url, self.bridge.as_deref()).await?.0;
        if let Some(setup) = &self.setup {
            mysql_async::prelude::Queryable::query_drop(&mut conn, setup).await.map_err(|e| json!({ "status": "unreachable", "message": e.to_string() }))?;
        }
        self.conn = conn;
        Ok(())
    }

    /// The analysis of one statement over the connection, opened again once where the server
    /// dropped it; a failure is the answer the program gives for it.
    async fn analyze(&mut self, sql: &str) -> Result<Analysis, Value> {
        let mut result = answers::analyze(&mut self.conn, sql, &mut self.answers).await;
        if matches!(result, Err(ReplayError::Host(_))) && self.lost().await {
            self.reopen().await?;
            result = answers::analyze(&mut self.conn, sql, &mut self.answers).await;
        }
        match result {
            Ok(analysis) => Ok(analysis),
            // Another session's lock: the database answers, and the next analysis asks again.
            Err(ReplayError::Host(e)) if e.kind == HostErrorKind::Locked => Err(crate::locked(&e.message)),
            // The connection went while the engine asked: the database cannot be reached.
            Err(ReplayError::Host(e)) if e.kind == HostErrorKind::Lost || self.lost().await => {
                Err(json!({ "status": "unreachable", "message": e.message.lines().next().unwrap_or_default() }))
            }
            Err(e) => Err(json!({ "status": "error", "message": e.to_string() })),
        }
    }
}

/// A connection to the MySQL server a URL names, as the program opens one, refused where the
/// server is MariaDB, and the server's `version()`, which the open asks for that check.
pub async fn open(url: &str) -> Result<(Conn, String), Failure> {
    connect(url, None).await.map_err(|answer| Failure::of(&answer))
}

/// The statements of one command line's run, analyzed over one connection, which keeps the engine's
/// answers between them.
pub struct Session {
    connection: Connection,
    /// The server's `version()`, as `8.4.11`.
    pub version: String,
}

impl Session {
    pub async fn open(url: &str) -> Result<Session, Failure> {
        let (mut conn, version) = open(url).await?;
        let setup = lock_wait(&mut conn).await;
        Ok(Session { connection: Connection { conn, url: url.to_string(), bridge: None, answers: AnswerCache::until_cleared(), setup }, version })
    }

    /// Drops the answers kept from earlier statements, for a caller that outlives a schema change.
    pub fn forget(&mut self) {
        self.connection.answers.clear();
    }

    /// Sets the session up for text an editor sends on its own, giving up on a table's lock after `seconds`. A connection that replaces this one is set up the same way. It stays writable, since MySQL refuses to prepare a write in a read-only session, and preparing a statement here runs none of its code.
    pub async fn for_an_editor(&mut self, seconds: u32) -> Result<(), String> {
        let setup = format!("set session lock_wait_timeout = {seconds}");
        mysql_async::prelude::Queryable::query_drop(&mut self.connection.conn, &setup).await.map_err(|e| e.to_string())?;
        self.connection.setup = Some(setup);
        Ok(())
    }

    pub async fn analyze(&mut self, sql: &str) -> Result<Analysis, Failure> {
        self.connection.analyze(sql).await.map_err(|answer| Failure::of(&answer))
    }

    /// Runs a catalog query on this session and returns its rows as JSON values.
    pub async fn query(&mut self, sql: &str) -> Result<Vec<Vec<Value>>, Failure> {
        self.connection.rows(sql.to_string()).await.map_err(|answer| Failure::of(&answer))
    }

    /// The tables the statement reads every row of where an index could narrow the read
    /// ([`Connection::scans`]).
    pub async fn scans(&mut self, analysis: &Analysis) -> Result<crate::scans::Planned, Failure> {
        self.connection.scans(analysis).await
    }
}

/// A value of a parameter's type for MySQL to plan with, the `n`th of its kind: one no comparison
/// it plans for is sure to rule out, as a null would.
fn example(kind: Option<&reylo_engine_core::types::Kind>, n: usize) -> mysql_async::Value {
    use reylo_engine_core::types::Kind;
    let day = n % 28 + 1;
    match kind {
        Some(Kind::Boolean(_) | Kind::Integer(_) | Kind::Float(_) | Kind::Decimal(_)) => mysql_async::Value::Int(n as i64 + 1),
        Some(Kind::Date(_)) => mysql_async::Value::from(format!("2000-01-{day:02}")),
        Some(Kind::Time(_) | Kind::Duration(_)) => mysql_async::Value::from(format!("00:00:{day:02}")),
        Some(Kind::DateTime(_) | Kind::Instant(_) | Kind::ZonedDateTime(_)) => mysql_async::Value::from(format!("2000-01-{day:02} 00:00:00")),
        Some(Kind::Json(_)) => mysql_async::Value::from((n + 1).to_string()),
        _ => mysql_async::Value::from(format!("a{n}")),
    }
}

/// What names this program's analyses in `reylo/.cache/` beside the statement and the schema
/// ([`Program::fingerprint`]), whichever host writes them: this program for the type check, or a Rust
/// build (reylo-build).
pub fn cache_fingerprint() -> String {
    crate::cache_fingerprint(crate::engines::mysql::FINGERPRINT, &[])
}

/// The schema's fingerprint, read over `conn` as every host reads it, each value as mysql2 decodes
/// it, so that each reads the entries the others write ([`crate::Schema`],
/// [`crate::engines::mysql::schema_fingerprint`]).
pub async fn schema(conn: &mut Conn) -> mysql_async::Result<crate::Schema> {
    Ok(crate::Schema::of(&rows(conn, crate::engines::mysql::schema_fingerprint::QUERY.to_string()).await?, None))
}

impl Program for Mysql {
    fn call(&self, request: &str) -> String {
        reylo_engine_core::api::call::<crate::engines::mysql::Mysql>(request)
    }

    fn fingerprint(&self) -> String {
        cache_fingerprint()
    }

    async fn serve(&mut self, request: &Value) -> Option<Value> {
        let op = request["op"].as_str()?;
        let id = request["conn"].as_u64().unwrap_or(0);
        let sql = request["sql"].as_str().unwrap_or_default();
        Some(match op {
            "open" => {
                let url = request["url"].as_str().unwrap_or_default();
                let bridge = request["bridge"].as_str().map(String::from);
                match connect(url, bridge.as_deref()).await {
                    Ok((mut conn, version)) => {
                        let setup = lock_wait(&mut conn).await;
                        self.next += 1;
                        self.connections.insert(self.next, Connection { conn, url: url.to_string(), bridge, answers: AnswerCache::until_cleared(), setup });
                        json!({ "status": "opened", "conn": self.next, "version": version })
                    }
                    Err(failure) => failure,
                }
            }
            "run" => match self.connections.get_mut(&id) {
                None => closed(id),
                Some(c) => match c.analyze(sql).await {
                    Ok(mut analysis) => {
                        // A table read whole is a note of the analysis, for the type check's hover.
                        // A plan that fails says nothing, and fails nothing.
                        if analysis.diagnostics.is_empty() {
                            if let Ok(planned) = c.scans(&analysis).await {
                                crate::scans::note(&mut analysis, &planned.scans, "MySQL");
                            }
                        }
                        json!({ "status": "analysis", "analysis": analysis })
                    }
                    Err(failure) => failure,
                },
            },
            // A query the host runs itself (a host's own catalog query), its rows as mysql2 reads
            // them, and its failure told apart as `open`'s is: a refused login, a lost server, an error.
            "query" => match self.connections.get_mut(&id) {
                None => closed(id),
                Some(c) => {
                    let params = request["params"].as_array().cloned().unwrap_or_default();
                    match answers::interpolate(sql, &params) {
                        None => json!({ "status": "error", "message": format!("cannot write {params:?} into the query") }),
                        Some(text) => match c.rows(text).await {
                            Ok(rows) => json!({ "status": "rows", "rows": rows }),
                            Err(failure) => failure,
                        },
                    }
                }
            },
            // The schema's fingerprint, as every host reads it ([`schema`]).
            "schema" => match self.connections.get_mut(&id) {
                None => closed(id),
                Some(c) => match c.rows(crate::engines::mysql::schema_fingerprint::QUERY.to_string()).await {
                    Ok(rows) => crate::Schema::of(&rows, None).answer(),
                    Err(failure) => failure,
                },
            },
            // The schema changed: what the engine was told about the old one is stale.
            "forget" => match self.connections.get_mut(&id) {
                None => closed(id),
                Some(c) => {
                    c.answers.clear();
                    json!({ "status": "ok" })
                }
            },
            "close" => {
                if let Some(c) = self.connections.remove(&id) {
                    let _ = c.conn.disconnect().await;
                }
                json!({ "status": "ok" })
            }
            _ => return None,
        })
    }
}

/// A query's rows, each value as mysql2 reads it (`crate::clients::mysql_async::decoded`).
async fn rows(conn: &mut Conn, text: String) -> mysql_async::Result<Vec<Vec<Value>>> {
    let mut result = conn.query_iter(text).await?;
    let types: Vec<u8> = result.columns_ref().iter().map(|c| c.column_type() as u8).collect();
    let mut rows = Vec::new();
    while let Some(row) = result.next().await? {
        rows.push(row.unwrap().into_iter().zip(&types).map(|(value, code)| answers::decoded(value, *code)).collect());
    }
    Ok(rows)
}

/// Runs [`LOCK_WAIT`] on a connection that analyzes, and says whether the server took it. A server
/// that refuses it is analyzed as before, under its own setting.
pub async fn bound_lock_wait(conn: &mut Conn) -> bool {
    conn.query_drop(LOCK_WAIT).await.is_ok()
}

/// [`LOCK_WAIT`] run on a new connection, and kept as what a connection that replaces it runs, where
/// the server took it.
async fn lock_wait(conn: &mut Conn) -> Option<String> {
    bound_lock_wait(conn).await.then(|| LOCK_WAIT.to_string())
}

fn closed(id: u64) -> Value {
    json!({ "status": "unreachable", "message": format!("connection {id} is closed") })
}

/// A connection to the MySQL server a URL names, refused where the server is MariaDB. Where the URL
/// is the host's bridge to a Unix socket (src/host-url.ts), the login carries the bridge's `token`
/// as a connection attribute, which is how the bridge knows it from any other local process's.
async fn connect(url: &str, bridge: Option<&str>) -> Result<(Conn, String), Value> {
    let mut opts = parse(url).map_err(|message| json!({ "status": "error", "message": message }))?;
    if let Some(token) = bridge {
        opts = OptsBuilder::from_opts(opts).connect_attribute(BRIDGE_ATTRIBUTE, token).into();
    }
    let mut conn = match tokio::time::timeout(CONNECT_TIMEOUT, Conn::new(opts)).await {
        Err(_) => return Err(json!({ "status": "unreachable", "message": "no answer within 10 seconds" })),
        Ok(Err(e)) => return Err(failure(&e)),
        Ok(Ok(conn)) => conn,
    };
    let version: Option<String> = conn.query_first("select version()").await.map_err(|e| failure(&e))?;
    if let Some(server) = mariadb(version.as_deref().unwrap_or_default()) {
        let _ = conn.disconnect().await;
        return Err(json!({ "status": "notMysql", "server": server }));
    }
    Ok((conn, version.unwrap_or_default()))
}

/// The server a `version()` names where it is MariaDB, as src/connection.ts's `notMysql` reads it.
fn mariadb(version: &str) -> Option<String> {
    let lower = version.to_ascii_lowercase();
    if !lower.contains("mariadb") {
        return None;
    }
    let digits = version.strip_prefix("5.5.5-").unwrap_or(version);
    let number: String = digits.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
    let number = number.trim_end_matches('.');
    Some(if number.is_empty() { "MariaDB".to_string() } else { format!("MariaDB {number}") })
}

/// Where a MySQL URL connects, as this engine reads it: the socket, the host and port, the user and
/// the database, which a test holds the names of a cache's entries to, as [`super::postgres::target`].
#[doc(hidden)]
pub fn target(url: &str) -> Result<String, String> {
    let opts = parse(url)?;
    Ok(format!("{:?} {} {} {:?} {:?}", opts.socket(), opts.ip_or_hostname(), opts.tcp_port(), opts.user(), opts.db_name()))
}

/// The URL as mysql_async's options. The TLS settings mysql2 projects write are read here: mysql2's
/// `ssl` (`true`, or JSON with `rejectUnauthorized`, `ca`, `cert` and `key`, each certificate and
/// key as PEM text), MySQL's own `ssl-mode`, and `sslaccept`; mysql2's `socketPath` is the socket.
/// Every other parameter is mysql2's alone and is left out. The certificates are checked against
/// the roots mysql_async carries (Mozilla's), those `NODE_EXTRA_CA_CERTS` names, and the `ca` the
/// URL gives.
fn parse(url: &str) -> Result<Opts, String> {
    let (base, query) = url.split_once('?').unwrap_or((url, ""));
    // A `mariadb://` URL, the one spelling the mariadb driver takes, names a MySQL server like any other.
    let respelled = base.get(..8).filter(|scheme| scheme.eq_ignore_ascii_case("mariadb:")).map(|_| format!("mysql:{}", &base[8..]));
    let base = respelled.as_deref().unwrap_or(base);
    // None: no TLS. Some((chain, name)): TLS, checking the certificate chain and the host name or not.
    let mut tls: Option<(bool, bool)> = None;
    let mut socket = None;
    // mysql_async's certificate type is private to it: each is made by its `From`, as `with_root_certs` takes it.
    let (mut roots, mut identity) = (Vec::new(), None::<ClientIdentity>);
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        // A name is read decoded, as mysql2 reads the URL's parameters.
        let (key, value) = (crate::decode(key), crate::decode(value));
        match key.as_str() {
            "ssl" => {
                tls = match value.trim() {
                    "" | "false" | "0" => None,
                    json if json.starts_with('{') => {
                        let ssl: Value = serde_json::from_str(json).map_err(|e| format!("ssl={json} is not JSON: {e}"))?;
                        let reject = ssl["rejectUnauthorized"].as_bool().unwrap_or(true);
                        let pem = |key: &str| match &ssl[key] {
                            Value::String(text) => vec![text.clone()],
                            Value::Array(items) => items.iter().filter_map(|v| v.as_str().map(String::from)).collect(),
                            _ => vec![],
                        };
                        roots.extend(pem("ca").into_iter().map(|text| text.into_bytes().into()));
                        identity = match (pem("cert").concat(), pem("key").concat()) {
                            (cert, key) if cert.is_empty() && key.is_empty() => None,
                            (cert, key) if !cert.is_empty() && !key.is_empty() => Some(ClientIdentity::new(cert.into_bytes().into(), key.into_bytes().into())),
                            _ => return Err("ssl's cert and key name a client certificate together: give both".to_string()),
                        };
                        Some((reject, reject))
                    }
                    "true" | "1" => Some((true, true)),
                    // mysql2's profiles carry their own certificates, which this engine does not.
                    profile => return Err(format!("ssl={profile} names one of mysql2's certificate profiles, which this engine does not carry: write ssl={{\"rejectUnauthorized\":true}} and name the profile's certificates in NODE_EXTRA_CA_CERTS")),
                }
            }
            "ssl-mode" | "sslmode" | "ssl_mode" => {
                tls = match value.to_ascii_uppercase().replace('-', "_").as_str() {
                    // A server without TLS answers PREFERRED in plain text, which mysql_async cannot
                    // fall back to once TLS is asked for: as mysql2, which reads no `ssl-mode`, it
                    // connects without.
                    "DISABLED" | "DISABLE" | "PREFERRED" | "PREFER" => None,
                    "REQUIRED" | "REQUIRE" => Some((false, false)),
                    "VERIFY_CA" => Some((true, false)),
                    "VERIFY_IDENTITY" | "VERIFY_FULL" => Some((true, true)),
                    other => return Err(format!("ssl-mode={other} is none of DISABLED, PREFERRED, REQUIRED, VERIFY_CA and VERIFY_IDENTITY")),
                }
            }
            "sslaccept" => tls = Some(if value == "accept_invalid_certs" { (false, false) } else { (true, true) }),
            "socketPath" | "socket" => socket = Some(value),
            _ => {}
        }
    }
    // WASI has sockets for TCP and UDP alone: a Unix socket is opened by the host, which bridges it
    // over TCP (src/host-url.ts), so one that reaches the component is refused by name.
    #[cfg(target_family = "wasm")]
    if let Some(path) = &socket {
        return Err(format!("socketPath={path} is a Unix socket, which this engine cannot open: connect over TCP"));
    }
    // A socket's connection never leaves the machine, and mysql_async loses the handshake when it
    // starts TLS on one ("Packets out of sync"): a socket connects without TLS, whatever the URL
    // asks, as libpq does over a Postgres socket.
    if socket.is_some() {
        tls = None;
    }
    let opts = Opts::from_url(base).map_err(|e| format!("cannot read the URL: {e}"))?;
    // The two settings mysql_async otherwise asks the server for on every connection, as the server's
    // defaults: a connection then sends nothing before the engine's own statements.
    let mut builder = OptsBuilder::from_opts(opts).socket(socket).prefer_socket(false).max_allowed_packet(Some(64 << 20)).wait_timeout(Some(28_800));
    if let Some((chain, name)) = tls {
        if let Some(file) = std::env::var("NODE_EXTRA_CA_CERTS").ok().filter(|f| !f.is_empty()) {
            roots.push(std::path::PathBuf::from(file).into());
        }
        builder = builder.ssl_opts(SslOpts::default().with_danger_accept_invalid_certs(!chain).with_danger_skip_domain_validation(!name).with_root_certs(roots).with_client_identity(identity));
    }
    Ok(builder.into())
}

/// What a failed call means to the host: a refused login, a server that cannot be reached (no
/// answer, or a connection the driver lost), a TLS handshake that failed (a setting to fix), or the
/// server's error for what it was asked.
fn failure(e: &mysql_async::Error) -> Value {
    match e {
        e if matches!(e, mysql_async::Error::Io(mysql_async::IoError::Tls(_))) || crate::tls::failed(e) => json!({ "status": "error", "message": e.to_string() }),
        mysql_async::Error::Server(s) if s.code == ACCESS_DENIED => json!({ "status": "refused", "message": s.message, "code": "ER_ACCESS_DENIED_ERROR" }),
        mysql_async::Error::Server(s) => json!({ "status": "error", "message": s.message, "code": s.code.to_string() }),
        mysql_async::Error::Url(u) => json!({ "status": "error", "message": u.to_string() }),
        other => json!({ "status": "unreachable", "message": other.to_string() }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mariadb_is_named_as_the_type_check_names_it() {
        assert_eq!(mariadb("8.4.6").as_deref(), None);
        assert_eq!(mariadb("5.5.5-10.11.6-MariaDB-0+deb12u1").as_deref(), Some("MariaDB 10.11.6"));
        assert_eq!(mariadb("11.4.2-MariaDB").as_deref(), Some("MariaDB 11.4.2"));
    }

    #[test]
    fn a_mariadb_url_is_read_as_a_mysql_one() {
        let opts = parse("mariadb://app:secret@db.example:3307/shop").expect("a mariadb:// URL");
        assert_eq!((opts.ip_or_hostname(), opts.tcp_port(), opts.user(), opts.db_name()), ("db.example", 3307, Some("app"), Some("shop")));
        assert_eq!(parse("MariaDB://app@db.example/shop").expect("a scheme in any case").ip_or_hostname(), "db.example");
        assert!(parse("mariadbs://db.example/shop").is_err());
    }

    #[test]
    fn the_tls_settings_mysql2_projects_write_are_read() {
        let tls = |url: &str| parse(url).unwrap().ssl_opts().map(|s| (s.accept_invalid_certs(), s.skip_domain_validation()));
        assert_eq!(tls("mysql://root@h:3306/app"), None);
        assert_eq!(tls(r#"mysql://root@h/app?ssl={"rejectUnauthorized":true}"#), Some((false, false)));
        assert_eq!(tls("mysql://root@h/app?ssl=%7B%22rejectUnauthorized%22%3Afalse%7D"), Some((true, true)));
        assert_eq!(tls("mysql://root@h/app?ssl-mode=VERIFY_CA"), Some((false, true)));
        assert_eq!(tls("mysql://root@h/app?ssl-mode=REQUIRED"), Some((true, true)));
        assert_eq!(tls("mysql://root@h/app?ssl-mode=PREFERRED"), None);
        assert_eq!(tls("mysql://root@h/app?sslaccept=strict"), Some((false, false)));
        assert_eq!(tls("mysql://root@h/app?ssl=true"), Some((false, false)));
        assert!(parse("mysql://root@h/app?ssl-mode=sometimes").is_err());
        assert!(parse("mysql://root@h/app?charset=utf8mb4&ssl=Amazon%20RDS").unwrap_err().contains("NODE_EXTRA_CA_CERTS"));
    }

    #[test]
    fn the_certificates_ssl_gives_are_presented_and_trusted() {
        let pem = "-----BEGIN CERTIFICATE-----\\nMIIB\\n-----END CERTIFICATE-----";
        let opts = parse(&format!(r#"mysql://root@h/app?ssl={{"ca":"{pem}","cert":"{pem}","key":"k"}}"#)).unwrap();
        let ssl = opts.ssl_opts().unwrap();
        assert_eq!(ssl.root_certs().len(), 1);
        assert!(ssl.client_identity().is_some());
        assert!(parse(r#"mysql://root@h/app?ssl={"cert":"c"}"#).is_err());
    }

    #[test]
    fn a_socket_connects_without_tls_whatever_the_url_asks() {
        for url in [
            "mysql://root@localhost/app?socket=/tmp/mysql.sock&ssl=true",
            "mysql://root@localhost/app?socketPath=%2Ftmp%2Fmysql.sock&ssl-mode=REQUIRED",
            r#"mysql://root@localhost/app?ssl={"rejectUnauthorized":true}&socketPath=/tmp/mysql.sock"#,
            // A parameter's name read decoded, as mysql2 reads it.
            "mysql://root@localhost/app?%73ocketPath=/tmp/mysql.sock",
        ] {
            let opts = parse(url).unwrap();
            assert_eq!(opts.socket(), Some("/tmp/mysql.sock"), "{url}");
            assert!(opts.ssl_opts().is_none(), "{url}");
        }
        assert!(parse("mysql://root@localhost/app?ssl=true").unwrap().ssl_opts().is_some());
        // A + in the path is a space, as mysql2 reads a URL's parameters.
        assert_eq!(parse("mysql://root@localhost/app?socketPath=/tmp/a+b.sock").unwrap().socket(), Some("/tmp/a b.sock"));
    }
}
