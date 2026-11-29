//! A statement's analysis at compile time: from `reylo/.cache/` when its entry matches the database's
//! schema, else from the engine replayed against the database, else, where the database cannot be
//! reached, from that database's own entry, and where no URL names one, from the newest entry
//! `reylo/.cache/` holds for the statement. The connection is the engine's own (`reylo_engine`),
//! which reads the URL as the loader does, TLS included. A statement built from `reylo/.cache/` without the database's schema to hold it to
//! says so on standard error, once per process and reason, in the loader's words.
//!
//! The cache is the TypeScript loader's (`src/analyze.ts`): the same file names, the same entry and
//! the same schema fingerprint, read by the engine's own query as the loader's engine reads it
//! (`reylo_engine`'s `schema` of each database), so a crate and a package in one directory share it.
//! On SQLite an entry's name holds the functions of the SQLite that reads the file too, so a crate
//! whose SQLite is built with other functions than the package's keeps entries of its own.
//!
//! Each database is behind the feature of its name, which brings its engine and its client, so a
//! crate that runs on one database builds neither of the others. With none on, nothing is read, and
//! the module still builds, for a crate's check.
#![cfg_attr(not(any(feature = "postgres", feature = "mysql", feature = "sqlite")), allow(dead_code, unused_imports, unreachable_code))]

use crate::Dialect;
use reylo_engine::AnswerCache;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
#[cfg(any(feature = "postgres", feature = "mysql"))]
use std::sync::{MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
#[cfg(any(feature = "postgres", feature = "mysql"))]
use reylo_engine::Failure;
#[cfg(feature = "postgres")]
use reylo_engine::postgres::Driven;

const ENTRY_VERSION: u64 = 1;
#[cfg(any(feature = "postgres", feature = "mysql"))]
/// How long a schema fingerprint is trusted, as the loader trusts one (`SCHEMA_TTL` in
/// `src/analyze.ts`): the statements of one compile are checked against one fingerprint, and a
/// migration shows up in an editor's next expansion within seconds.
const SCHEMA_TTL: Duration = Duration::from_secs(5);
/// How many times a statement is analyzed while the schema moves under its analysis, before the
/// last analysis is given and written nowhere (`ANALYSES` in `src/analyze.ts`).
const ANALYSES: u32 = 3;
#[cfg(any(feature = "postgres", feature = "mysql"))]
/// Once the database is found unreachable, statements are read from `reylo/.cache/` for a minute
/// instead of each paying the connect timeout (`OFFLINE_TTL` in `src/analyze.ts`).
const OFFLINE_TTL: Duration = Duration::from_secs(60);

/// A database's connection and what was learned over it, shared by every statement the macro
/// expands in one process: a compiler's run over a crate, or an editor's macro server for as long
/// as it runs. A cached statement then costs a file read, not a connection and a fingerprint.
#[cfg(any(feature = "postgres", feature = "mysql"))]
struct Session<C, D> {
    url: String,
    conn: Option<C>,
    /// The schema's fingerprint, or why the database could not be reached, and when.
    schema: Option<(Result<String, String>, Instant)>,
    answers: AnswerCache<D>,
    /// Whether the last connection was retired at a lock timeout, so that the next stands in for it.
    #[cfg(feature = "postgres")]
    retired: bool,
}

#[cfg(any(feature = "postgres", feature = "mysql"))]
impl<C, D> Session<C, D> {
    fn fresh(&self) -> Option<Result<String, String>> {
        let (schema, at) = self.schema.as_ref()?;
        (at.elapsed() < if schema.is_ok() { SCHEMA_TTL } else { OFFLINE_TTL }).then(|| schema.clone())
    }

    fn learned(&mut self, schema: Result<String, String>) {
        // The engine's answers describe the old schema too.
        if let (Some((Ok(old), _)), Ok(new)) = (&self.schema, &schema) {
            if old != new {
                self.answers.clear();
            }
        }
        if schema.is_err() {
            self.conn = None;
        }
        self.schema = Some((schema, Instant::now()));
    }
}

#[cfg(feature = "postgres")]
static POSTGRES: Mutex<Option<Session<Driven, reylo_engine::clients::tokio_postgres::Describe>>> = Mutex::new(None);
#[cfg(feature = "mysql")]
static MYSQL: Mutex<Option<Session<mysql_async::Conn, reylo_engine::clients::mysql_async::Describe>>> = Mutex::new(None);
#[cfg(any(feature = "postgres", feature = "mysql"))]
static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();

/// The runtime the shared connections live on: its worker keeps a connection's task running
/// between expansions.
#[cfg(any(feature = "postgres", feature = "mysql"))]
fn runtime() -> Result<&'static tokio::runtime::Runtime, String> {
    if RUNTIME.get().is_none() {
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().map_err(|e| e.to_string())?;
        let _ = RUNTIME.set(runtime);
    }
    Ok(RUNTIME.get().expect("set above"))
}

/// The session for `url`, a new one where the last expansion named another database.
#[cfg(any(feature = "postgres", feature = "mysql"))]
fn session<C, D>(cell: &'static Mutex<Option<Session<C, D>>>, url: &str) -> MutexGuard<'static, Option<Session<C, D>>> {
    let mut guard = cell.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.as_ref().map_or(true, |s| s.url != url) {
        *guard = Some(Session { url: url.to_string(), conn: None, schema: None, answers: AnswerCache::default(), #[cfg(feature = "postgres")] retired: false });
    }
    guard
}
impl Dialect {
    fn name(self) -> &'static str {
        match self {
            Dialect::Postgres => "postgres",
            Dialect::Sqlite => "sqlite",
            Dialect::Mysql => "mysql",
        }
    }

    /// What names the analyses the crate's engine gives in `reylo/.cache/`, beside the statement and
    /// the schema, as the loader's engine names its own (its ping's fingerprint), where the crate
    /// builds the database's engine.
    fn fingerprint(self) -> Option<String> {
        match self {
            #[cfg(feature = "postgres")]
            Dialect::Postgres => Some(reylo_engine::postgres::cache_fingerprint()),
            #[cfg(feature = "sqlite")]
            Dialect::Sqlite => Some(reylo_engine::sqlite::cache_fingerprint().to_string()),
            #[cfg(feature = "mysql")]
            Dialect::Mysql => Some(reylo_engine::mysql::cache_fingerprint()),
            #[allow(unreachable_patterns)]
            _ => None,
        }
    }

    /// The build's error for a database whose feature is off.
    fn off(self) -> String {
        format!("the database URL names {}, and reylo's {} feature is off: turn it on in Cargo.toml, as `reylo = {{ version = \"…\", features = [\"{}\"] }}`", self.title(), self.name(), self.name())
    }

    fn title(self) -> &'static str {
        match self {
            Dialect::Postgres => "Postgres",
            Dialect::Sqlite => "SQLite",
            Dialect::Mysql => "MySQL",
        }
    }

    /// The database the URL's scheme names.
    fn of(url: &str) -> Result<Dialect, String> {
        let scheme = url.split(':').next().unwrap_or_default().to_ascii_lowercase();
        match scheme.as_str() {
            "postgres" | "postgresql" => Ok(Dialect::Postgres),
            "sqlite" | "file" => Ok(Dialect::Sqlite),
            "mysql" => Ok(Dialect::Mysql),
            "clickhouse+http" | "clickhouse+https" => Err("the Rust crate runs its queries on sqlx, which has no ClickHouse driver: type ClickHouse's statements with the npm package `reylo`".into()),
            other => Err(format!("cannot tell the database from the URL's scheme {other:?}: reylo reads postgres://, postgresql://, mysql://, file: and sqlite: URLs")),
        }
    }
}

/// The analysis of `sql` and the database it is for, or the message a build shows for it. The
/// project is the one `dir` is in: the crate's directory for the macro and a build script, the
/// `.sql` file's for the generator. An entry holds the error the type check gives a Postgres
/// session whose DateStyle is not ISO's, for `.run()` in TypeScript, which reads a date as the
/// text the session writes; sqlx reads it in the binary format, which no DateStyle changes, so a
/// build leaves that error out.
pub fn analyze(dir: &Path, sql: &str) -> Result<(Dialect, Value), String> {
    #[cfg_attr(not(feature = "postgres"), allow(unused_mut))]
    let (dialect, mut analysis) = recorded(dir, sql)?;
    #[cfg(feature = "postgres")]
    if let Some(diagnostics) = analysis["diagnostics"].as_array_mut() {
        diagnostics.retain(|d| d["code"].as_u64() != Some(reylo_engine::postgres::DATE_STYLE.into()));
    }
    Ok((dialect, analysis))
}

/// The analysis of `sql` as `reylo/.cache/` records it, and the database it is for.
fn recorded(dir: &Path, sql: &str) -> Result<(Dialect, Value), String> {
    let located = locate(dir)?;
    let queries = located.cache.join("queries");
    let Some(url) = located.url.clone() else {
        // No URL: whichever database the cache holds an analysis of the statement for.
        for dialect in [Dialect::Postgres, Dialect::Sqlite, Dialect::Mysql] {
            let Some(key) = statement_key(dialect, sql) else { continue };
            if let Some(entry) = newest_entry(&queries, &key) {
                unverified(&located, "no database URL is set", &entry);
                return Ok((dialect, entry["analysis"].clone()));
            }
        }
        return Err(located.missing);
    };
    let dialect = Dialect::of(&url)?;
    let analysis = match dialect {
        #[cfg(feature = "postgres")]
        Dialect::Postgres => runtime()?.block_on(async {
            let mut guard = session(&POSTGRES, &url);
            postgres(&located, &queries, sql, guard.as_mut().expect("made by session")).await
        })?,
        #[cfg(feature = "sqlite")]
        Dialect::Sqlite => sqlite(&located, &queries, &url, sql)?,
        #[cfg(feature = "mysql")]
        Dialect::Mysql => runtime()?.block_on(async {
            let mut guard = session(&MYSQL, &url);
            mysql(&located, &queries, sql, guard.as_mut().expect("made by session")).await
        })?,
        #[allow(unreachable_patterns)]
        off => return Err(off.off()),
    };
    Ok((dialect, analysis))
}

/// How long a project's database URL is kept: a `direct_url` that runs a command (a cloud
/// provider's short-lived token) runs once in that while, not once per statement.
const URL_TTL: Duration = Duration::from_secs(300);

/// A crate's project, as the CLI and the loader read it.
#[derive(Clone)]
struct Located {
    /// The directory a relative path resolves against: the project file's, else the crate's.
    root: PathBuf,
    /// `.cache/` in the project's `reylo/` directory (the project file's `dir` names another).
    cache: PathBuf,
    /// `direct_url`, else `DATABASE_URL`, from the environment or the `.env` files.
    url: Option<String>,
    /// Where the URL came from, for a message: `"direct_url" in .reylo.yaml, DB_PASSWORD in .env`.
    source: String,
    /// What to say where no URL is set.
    missing: String,
}

static LOCATED: Mutex<Vec<(PathBuf, Instant, Located)>> = Mutex::new(Vec::new());

/// The project of the crate at `manifest`: `.reylo.yaml` where the crate has one above it, its
/// `direct_url`, the `.env` files and `DATABASE_URL`, resolved as `reylo analyze` resolves them
/// (`reylo_engine::project`).
fn locate(manifest: &Path) -> Result<Located, String> {
    let mut held = LOCATED.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some((_, _, located)) = held.iter().find(|(m, at, _)| m == manifest && at.elapsed() < URL_TTL) {
        return Ok(located.clone());
    }
    let project = reylo_engine::project::Project::resolve(manifest, std::env::vars().collect())?;
    let (url, source) = project.analysis_url()?.map_or((None, String::new()), |(url, source)| (Some(url), source));
    let cache = project.root.join(project.config.dir.as_deref().unwrap_or("reylo")).join(".cache");
    let located = Located { root: project.root.clone(), cache, url, source, missing: project.missing_url() };
    held.retain(|(m, _, _)| m != manifest);
    held.push((manifest.to_path_buf(), Instant::now(), located.clone()));
    Ok(located)
}

/// The project of the crate at `dir`, as `reylo migrate` resolves it: its directory, and the
/// directory of its own files (`reylo`, or the one the project file's `dir` names), where its
/// migrations, lock and `schema.sql` are.
pub fn home(dir: &Path) -> Result<(PathBuf, PathBuf), String> {
    let project = reylo_engine::project::Project::resolve(dir, std::env::vars().collect())?;
    let home = home_of(&project);
    Ok((project.root, home))
}

fn home_of(project: &reylo_engine::project::Project) -> PathBuf {
    project.root.join(project.config.dir.as_deref().unwrap_or("reylo"))
}

/// Why a project whose files are in `home` (`shown` as its messages write it) can't have its
/// migrations read: it holds the lock under its name before 0.8.0, `reylo-lock.yaml`, alone or
/// beside `reylo.lock`, which `reylo migrate` refuses too. Read as no lock, it would run the
/// migrations in name order.
pub fn old_lock(home: &Path, shown: &str) -> Option<String> {
    if !home.join("reylo-lock.yaml").is_file() {
        return None;
    }
    Some(if home.join("reylo.lock").is_file() {
        format!("Both {shown}/reylo-lock.yaml and {shown}/reylo.lock are here: {shown}/reylo.lock is the lock, and {shown}/reylo-lock.yaml its name before 0.8.0, so keep {shown}/reylo.lock and delete the other, with git rm {shown}/reylo-lock.yaml")
    } else {
        format!("The lock's old name is {shown}/reylo-lock.yaml: rename it to {shown}/reylo.lock, with git mv {shown}/reylo-lock.yaml {shown}/reylo.lock")
    })
}

/// The files a statement's analysis depends on beside the statement, which a build script names
/// to Cargo so that a change to one runs it again: the project file, the `.env` files, and the
/// schema and migrations in the project's `reylo/` directory, each where it exists.
pub fn watched(dir: &Path) -> Vec<PathBuf> {
    let Ok(project) = reylo_engine::project::Project::resolve(dir, std::env::vars().collect()) else { return Vec::new() };
    let home = home_of(&project);
    let own = [home.join("schema.sql"), home.join("migrations"), home.join("reylo.lock")];
    project.file.iter().cloned().chain(project.env_files().iter().cloned()).chain(own).filter(|p| p.exists()).collect()
}

#[cfg(feature = "postgres")]
async fn postgres(located: &Located, queries: &Path, sql: &str, session: &mut Session<Driven, reylo_engine::clients::tokio_postgres::Describe>) -> Result<Value, String> {
    let statement = statement_key(Dialect::Postgres, sql).expect("the feature builds the engine");
    let server = server(&session.url);
    let schema = match session.fresh() {
        Some(schema) => schema,
        None => postgres_schema(session).await?,
    };
    // Out of reach: the entries are used as they are.
    let mut schema = match schema {
        Ok(schema) => schema,
        Err(why) => return offline(located, queries, &statement, &server, false, &located.cannot_connect(&session.url, &why)),
    };
    let own = queries.join(format!("{statement}-{}.json", &sha256(&server)[..16]));
    if let Some(entry) = current(&own, &schema) {
        return Ok(entry);
    }
    for tries in 1.. {
        let client = match postgres_client(&mut session.conn, &mut session.retired, &session.url).await {
            Ok(client) => client,
            Err(Failure::Unreachable(why)) => return offline(located, queries, &statement, &server, false, &located.cannot_connect(&session.url, &why)),
            Err(other) => return Err(other.to_string()),
        };
        let analysis = client.analyze(None, sql, &mut session.answers).await;
        // A lock timeout leaves the statement's other describes queued on the connection behind the same
        // lock: the next statement opens a new one rather than wait behind them.
        if matches!(&analysis, Err(reylo_engine::ReplayError::Host(e)) if e.kind == reylo_engine::HostErrorKind::Locked) {
            client.retire();
            session.conn = None;
            session.retired = true;
        }
        let analysis = analysis.map_err(|e| e.to_string())?;
        let now = postgres_schema(session).await;
        if matches!(now, Ok(Err(_))) {
            // The database gone: the next statement tries it again, rather than a minute offline, with
            // none of the engine's answers, since nothing will tell it whether the schema moved meanwhile.
            session.schema = None;
            session.answers.clear();
        }
        match moved(&schema, now, tries) {
            Moved::No => return remember(&located.cache, &own, Dialect::Postgres, Some(&schema), &analysis),
            Moved::To(now) => schema = now,
            Moved::Unknown => return remember(&located.cache, &own, Dialect::Postgres, None, &analysis),
        }
    }
    unreachable!("the loop returns")
}

/// The schema's fingerprint read now, which the session learns, or why the database could not be
/// reached; the outer error is the build's (a refused login, a URL's bad TLS settings, a failed query).
#[cfg(feature = "postgres")]
async fn postgres_schema(session: &mut Session<Driven, reylo_engine::clients::tokio_postgres::Describe>) -> Result<Result<String, String>, String> {
    let schema = match postgres_client(&mut session.conn, &mut session.retired, &session.url).await {
        Ok(client) => Ok(reylo_engine::postgres::schema(client).await.map_err(|e| format!("the schema fingerprint failed: {}", e.as_db_error().map_or_else(|| e.to_string(), |d| d.message().to_string())))?.fingerprint),
        // Out of reach: the cache answers.
        Err(Failure::Unreachable(why)) => Err(why),
        Err(other) => return Err(other.to_string()),
    };
    session.learned(schema.clone());
    Ok(schema)
}

/// The session's client, connected again where the server closed it, or where a lock timeout retired it.
#[cfg(feature = "postgres")]
async fn postgres_client<'c>(conn: &'c mut Option<Driven>, retired: &mut bool, url: &str) -> Result<&'c Driven, Failure> {
    if conn.as_ref().map_or(true, |client| client.is_closed()) {
        if let Some(refusal) = reylo_engine::postgres::transaction_pooler(url) {
            return Err(Failure::Error(refusal));
        }
        let client = if *retired { reylo_engine::postgres::open_replacement(url).await?.0 } else { reylo_engine::postgres::open_driven(url).await?.0 };
        *retired = false;
        // Waiting on a table's lock at most as long as the type check does.
        reylo_engine::postgres::bound_lock_wait(&client).await;
        *conn = Some(client);
    }
    Ok(conn.as_ref().expect("connected above"))
}

#[cfg(feature = "mysql")]
async fn mysql(located: &Located, queries: &Path, sql: &str, session: &mut Session<mysql_async::Conn, reylo_engine::clients::mysql_async::Describe>) -> Result<Value, String> {
    let statement = statement_key(Dialect::Mysql, sql).expect("the feature builds the engine");
    let server = server(&session.url);
    let schema = match session.fresh() {
        Some(schema) => schema,
        None => mysql_schema(session).await?,
    };
    let mut schema = match schema {
        Ok(schema) => schema,
        Err(why) => return offline(located, queries, &statement, &server, false, &located.cannot_connect(&session.url, &why)),
    };
    let own = queries.join(format!("{statement}-{}.json", &sha256(&server)[..16]));
    if let Some(entry) = current(&own, &schema) {
        return Ok(entry);
    }
    for tries in 1.. {
        let conn = match mysql_conn(&mut session.conn, &session.url).await {
            Ok(conn) => conn,
            Err(Failure::Unreachable(why)) => return offline(located, queries, &statement, &server, false, &located.cannot_connect(&session.url, &why)),
            Err(other) => return Err(other.to_string()),
        };
        let analysis = reylo_engine::clients::mysql_async::analyze(conn, sql, &mut session.answers).await;
        if analysis.is_err() {
            // The connection may be what failed: the next statement opens a new one.
            session.conn = None;
        }
        let analysis = analysis.map_err(|e| e.to_string())?;
        let now = mysql_schema(session).await;
        if matches!(now, Ok(Err(_))) {
            // The database gone: the next statement tries it again, rather than a minute offline, with
            // none of the engine's answers, since nothing will tell it whether the schema moved meanwhile.
            session.schema = None;
            session.answers.clear();
        }
        match moved(&schema, now, tries) {
            Moved::No => return remember(&located.cache, &own, Dialect::Mysql, Some(&schema), &analysis),
            Moved::To(now) => schema = now,
            Moved::Unknown => return remember(&located.cache, &own, Dialect::Mysql, None, &analysis),
        }
    }
    unreachable!("the loop returns")
}

/// The schema's fingerprint read now, which the session learns, or why the database could not be
/// reached; the outer error is the build's.
#[cfg(feature = "mysql")]
async fn mysql_schema(session: &mut Session<mysql_async::Conn, reylo_engine::clients::mysql_async::Describe>) -> Result<Result<String, String>, String> {
    // A kept connection the server has since dropped fails the fingerprint: once more on a new one.
    let kept = session.conn.is_some();
    let mut rows = mysql_fingerprint(&mut session.conn, &session.url).await;
    if kept && matches!(rows, Ok(Err(_))) {
        session.conn = None;
        rows = mysql_fingerprint(&mut session.conn, &session.url).await;
    }
    let schema = match rows {
        Ok(Ok(schema)) => Ok(schema.fingerprint),
        Ok(Err(e)) => return Err(format!("the schema fingerprint failed: {e}")),
        Err(Failure::Unreachable(why)) => Err(why),
        Err(other) => return Err(other.to_string()),
    };
    session.learned(schema.clone());
    Ok(schema)
}

/// The schema's fingerprint as the loader's engine reads it; the outer error is a database that
/// cannot be reached.
#[cfg(feature = "mysql")]
async fn mysql_fingerprint(conn: &mut Option<mysql_async::Conn>, url: &str) -> Result<Result<reylo_engine::Schema, mysql_async::Error>, Failure> {
    let conn = mysql_conn(conn, url).await?;
    Ok(reylo_engine::mysql::schema(conn).await)
}

/// The session's connection, opened where there is none.
#[cfg(feature = "mysql")]
async fn mysql_conn<'c>(conn: &'c mut Option<mysql_async::Conn>, url: &str) -> Result<&'c mut mysql_async::Conn, Failure> {
    if conn.is_none() {
        let mut opened = reylo_engine::mysql::open(url).await?.0;
        // Waiting on a table's lock at most as long as the type check does.
        reylo_engine::mysql::bound_lock_wait(&mut opened).await;
        *conn = Some(opened);
    }
    Ok(conn.as_mut().expect("connected above"))
}

#[cfg(feature = "sqlite")]
fn sqlite(located: &Located, queries: &Path, url: &str, sql: &str) -> Result<Value, String> {
    let statement = statement_key(Dialect::Sqlite, sql).expect("the feature builds the engine");
    let path = PathBuf::from(reylo_engine::project::sqlite_path(url, &located.root).map_err(|why| format!("Cannot read the SQLite URL {url}: {why}."))?);
    let server = path.to_string_lossy().to_string();
    // A file that is gone is a database that cannot be reached: the entries are used as they are.
    if !path.exists() {
        return offline(located, queries, &statement, &server, true, &located.cannot_connect(url, "it does not exist"));
    }
    let conn = rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    let mut schema = sqlite_schema(&conn)?;
    let own = queries.join(format!("{statement}-{}.json", &sha256(&server)[..16]));
    if let Some(entry) = current(&own, &schema.fingerprint) {
        return Ok(entry);
    }
    for tries in 1.. {
        let analysis = reylo_engine::clients::rusqlite::analyze(&conn, sql, &mut AnswerCache::default()).map_err(|e| e.to_string())?;
        // The file's schema stamp moves with every change to its schema, so a stamp that moved is a
        // schema that changed in between, even one changed back to the same fingerprint.
        match sqlite_schema(&conn) {
            Ok(now) if now == schema => return remember(&located.cache, &own, Dialect::Sqlite, Some(&schema.fingerprint), &analysis),
            Ok(now) if tries < ANALYSES => schema = now,
            _ => return remember(&located.cache, &own, Dialect::Sqlite, None, &analysis),
        }
    }
    unreachable!("the loop returns")
}

/// The schema's fingerprint and stamp, read now, as the loader's engine reads them.
#[cfg(feature = "sqlite")]
fn sqlite_schema(conn: &rusqlite::Connection) -> Result<reylo_engine::Schema, String> {
    reylo_engine::sqlite::schema(conn).map_err(|e| format!("the schema fingerprint failed: {e}"))
}

/// Where the database cannot be reached (`found` says which, and why): this server's entry for the
/// statement, else, where `others` allows, the newest of any. A URL that names a server and fails
/// reads that server's entry alone, since another's says nothing of the database the URL asks for,
/// and a mistyped host would otherwise build from whichever database was analyzed last. A database
/// that is a file has no server to mistake: its project built elsewhere, as in a container, names
/// the same file at another path (`#offlineEntry` in `src/analyze.ts`).
fn offline(located: &Located, queries: &Path, statement: &str, server: &str, others: bool, found: &str) -> Result<Value, String> {
    let entry = offline_entry(queries, statement, server, others).map_err(|next| format!("{}{}; {} {next}.", found[..1].to_uppercase(), &found[1..], located.cache_name()))?;
    unverified(located, found, &entry);
    Ok(entry["analysis"].clone())
}

/// The entry `offline` builds from, or what the cache holds instead and what to do about it.
fn offline_entry(queries: &Path, statement: &str, server: &str, others: bool) -> Result<Value, &'static str> {
    if let Some(entry) = read_entry(&queries.join(format!("{statement}-{}.json", &sha256(server)[..16]))) {
        return Ok(entry);
    }
    match newest_entry(queries, statement) {
        Some(entry) if others => Ok(entry),
        // Another database's analysis is no answer for the one the URL names.
        Some(_) => Err("has this statement's analysis from another database only, which a build reads where no database URL is set: build once where this database can be reached, or build with no URL"),
        None => Err("has no analysis of this statement, so build once where the database can be reached"),
    }
}

impl Located {
    /// The cache as a message names it, from the project's root: `reylo/.cache`.
    fn cache_name(&self) -> String {
        self.cache.strip_prefix(&self.root).map_or_else(|_| self.cache.display().to_string(), |p| p.to_string_lossy().replace('\\', "/"))
    }

    /// Where the database was looked for, and where its URL came from; never the credentials.
    fn cannot_connect(&self, url: &str, why: &str) -> String {
        match Dialect::of(url) {
            Ok(Dialect::Sqlite) => format!("cannot open the database {} ({}): {why}", reylo_engine::project::sqlite_path(url, &self.root).unwrap_or_else(|_| url.to_string()), self.source),
            _ => format!("cannot connect to the database at {} ({}): {why}", place(url), self.source),
        }
    }
}

/// The database as a person names it: its host, port and database.
fn place(url: &str) -> String {
    let Some((_, rest)) = url.split_once("://") else { return "the database".to_string() };
    let (rest, query) = rest.split_once('?').unwrap_or((rest, ""));
    let (authority, path) = rest.find('/').map_or((rest, ""), |at| rest.split_at(at));
    let host = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    // The query's host and database, decoded, the last of each, as the engine reads them: a host
    // where the URL names none, and a database whatever the path says, as `?dbname=` names one.
    let param = |name: &str| query.split('&').filter_map(|p| p.split_once('=')).filter(|(n, _)| decoded(n) == name).map(|(_, v)| decoded(v)).last();
    // The query's host and port replace the URL's own, as the engine reads them.
    let (own_host, own_port) = match host.rsplit_once(':') {
        Some((name, port)) if !host.contains(',') && !port.contains(']') => (name, Some(port)),
        _ => (host, None),
    };
    let name = param("host").unwrap_or_else(|| if own_host.is_empty() { "localhost".to_string() } else { own_host.to_string() });
    let host = match param("port").filter(|p| !p.is_empty()).or_else(|| own_port.map(String::from)) {
        Some(port) => format!("{name}:{port}"),
        None => name,
    };
    match param("dbname") {
        Some(dbname) => format!("{host}/{dbname}"),
        None => format!("{host}{path}"),
    }
}

/// Says that a statement was built from `entry` in the cache without the database's schema to hold
/// it to, once per process and reason, as the loader says it (`warnUnverified` in `src/loader.ts`):
/// on standard error, or as a warning Cargo shows where a build script asked, whose standard error
/// Cargo keeps to itself.
fn unverified(located: &Located, found: &str, entry: &Value) {
    static SAID: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let mut said = SAID.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if said.iter().any(|s| s == found) {
        return;
    }
    said.push(found.to_string());
    let line = unverified_line(found, &located.cache_name(), entry);
    // Cargo sets HOST and TARGET for a build script alone.
    if std::env::var_os("HOST").is_some() && std::env::var_os("TARGET").is_some() {
        println!("cargo:warning={line}");
    } else {
        eprintln!("{line}");
    }
}

fn unverified_line(found: &str, cache: &str, entry: &Value) -> String {
    let day = entry["at"].as_u64().map_or_else(String::new, |at| format!(", analyzed {}", utc_day(at)));
    format!("reylo: {found}; building from {cache}/{day}")
}

/// The UTC day of a time in milliseconds since 1970, as `YYYY-MM-DD` (the proleptic Gregorian
/// calendar's, by days from the epoch).
fn utc_day(ms: u64) -> String {
    let z = (ms / 86_400_000) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

/// The entry's analysis, where it was made against the schema the database has now.
fn current(file: &Path, schema: &str) -> Option<Value> {
    let entry = read_entry(file)?;
    (entry["schema"].as_str() == Some(schema)).then(|| entry["analysis"].clone())
}

/// Whether the schema's fingerprint moved during an analysis made under `schema`, read again once it
/// ended (`#analyze` in `src/analyze.ts`). The fingerprint read before it may be as old as
/// `SCHEMA_TTL`, and an entry labelled with one a migration has since moved would be served to a
/// database that still has the old schema, or has gone back to it.
#[cfg(any(feature = "postgres", feature = "mysql"))]
enum Moved {
    /// The entry is written under it.
    No,
    /// The statement is analyzed again, on the schema as it is now (the session dropped the engine's answers).
    To(String),
    /// The database could not be read, or the schema kept moving: the analysis is given, and written nowhere.
    Unknown,
}

#[cfg(any(feature = "postgres", feature = "mysql"))]
fn moved(schema: &str, now: Result<Result<String, String>, String>, tries: u32) -> Moved {
    match now {
        Ok(Ok(now)) if now == schema => Moved::No,
        Ok(Ok(now)) if tries < ANALYSES => Moved::To(now),
        _ => Moved::Unknown,
    }
}

/// The analysis as the build reads it, and written to `file` under `schema` where there is one,
/// unless it carries an error no analysis is kept with: the server's own rather than the
/// statement's, or a privilege's, which a grant does not move the schema's fingerprint for
/// (`reylo_engine::server_errors::kept`).
fn remember(cache: &Path, file: &Path, dialect: Dialect, schema: Option<&str>, analysis: &reylo_engine::Analysis) -> Result<Value, String> {
    let engine = match dialect {
        Dialect::Postgres => reylo_engine::Dialect::Postgres,
        Dialect::Mysql => reylo_engine::Dialect::Mysql,
        Dialect::Sqlite => reylo_engine::Dialect::Sqlite,
    };
    let kept = analysis.diagnostics.iter().all(|d| d.server_code.as_deref().is_none_or(|code| reylo_engine::server_errors::kept(engine, code, Some(&d.message))));
    let analysis = serde_json::to_value(analysis).map_err(|e| e.to_string())?;
    // An entry of an older schema is no answer where the database now refuses the statement, so a
    // build with the database out of reach does not build from it.
    if schema.is_some() && !kept {
        let _ = fs::remove_file(file);
    }
    if let Some(schema) = schema.filter(|_| kept) {
        let at = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
        write_entry(cache, file, &json!({ "version": ENTRY_VERSION, "dialect": dialect.name(), "schema": schema, "analysis": analysis, "at": at }));
    }
    Ok(analysis)
}

/// The first half of an entry's file name, as `src/analyze.ts` hashes it: the engine's hash of
/// its sources is in it, so an entry another engine wrote is not read.
fn statement_key(dialect: Dialect, sql: &str) -> Option<String> {
    Some(sha256(&json!([ENTRY_VERSION, dialect.fingerprint()?, dialect.name(), sql]).to_string())[..32].to_string())
}

/// The server, without credentials: the scheme, the user, the host and port, the database, and the
/// URL's parameters that choose the server or the database, as `#server` in `src/analyze.ts` names
/// it (both are held to entry-name-cases.json). A name is matched decoded, as the engine and the
/// loader's bridge to a Unix socket read it. A name and its value are kept as written, since each
/// reader of the URL decodes a value its own way, so that a database written two ways is at most
/// analyzed again under a name of its own. They keep the URL's order, which decides which of
/// `socket` and `socketPath` the engine opens. On Postgres, the variables the engine reads for a
/// part the URL leaves out (`ENVIRONMENT`) follow them, encoded.
#[cfg(any(feature = "postgres", feature = "mysql"))]
fn server(url: &str) -> String {
    server_in(url, &|name| std::env::var(name).ok())
}

/// The variables libpq reads for a part of the URL it leaves out, as the engine reads them, but for
/// the system's user name, which a URL with no user takes on every machine it is copied to, so that
/// a cache built in CI is still read on a laptop (`ENVIRONMENT` in `src/analyze.ts`).
#[cfg(any(feature = "postgres", feature = "mysql"))]
const ENVIRONMENT: [(&str, &str); 5] = [("PGHOST", "host"), ("PGPORT", "port"), ("PGUSER", "user"), ("PGDATABASE", "dbname"), ("PGOPTIONS", "options")];

/// [`server`], with the variables `env` gives.
#[cfg(any(feature = "postgres", feature = "mysql"))]
fn server_in(url: &str, env: &dyn Fn(&str) -> Option<String>) -> String {
    let (base, query) = url.split_once('?').unwrap_or((url, ""));
    let (scheme, rest) = base.split_once("://").unwrap_or(("", base));
    let (authority, path) = rest.split_once('/').map_or((rest, String::new()), |(a, p)| (a, format!("/{p}")));
    let (user, host) = authority.rsplit_once('@').map_or(("", authority), |(u, h)| (u.split(':').next().unwrap_or(""), h));
    // libpq's, as the engine reads them, and mysql2's socket (`CHOOSING` in `src/analyze.ts`).
    let choosing: &[&str] = match Dialect::of(url) {
        Ok(Dialect::Postgres) => &["dbname", "host", "hostaddr", "options", "port", "user"],
        Ok(Dialect::Mysql) => &["socket", "socketPath"],
        _ => &[],
    };
    let listed = |pair: &str| decoded(pair.split('=').next().unwrap_or_default());
    let mut chosen: Vec<String> = query.split('&').filter(|pair| choosing.contains(&listed(pair).as_str())).map(String::from).collect();
    if matches!(Dialect::of(url), Ok(Dialect::Postgres)) {
        let named = |name: &str| chosen.iter().any(|pair| listed(pair) == name);
        // The authority's hosts, each with its port where it writes one.
        let hosts: Vec<(&str, Option<&str>)> = host.split(',').filter(|h| !h.is_empty()).map(|chunk| match chunk.strip_prefix('[').and_then(|c| c.split_once(']')) {
            Some((name, rest)) => (name, rest.strip_prefix(':')),
            None => chunk.split_once(':').map_or((chunk, None), |(name, port)| (name, Some(port))),
        }).collect();
        let left_out = [
            hosts.is_empty() && !named("host") && !named("hostaddr"),
            // Several hosts with no port take 5432 each, as libpq reads them.
            hosts.len() <= 1 && !hosts.iter().any(|(_, port)| port.is_some_and(|p| !p.is_empty())) && !named("port"),
            user.is_empty() && !named("user"),
            (path.is_empty() || path == "/") && !named("dbname"),
            !named("options"),
        ];
        // Each as the parameter that would name the part, so that a database has one name whether a variable or the URL names it.
        let found: Vec<String> = ENVIRONMENT.iter().zip(left_out).filter(|(_, out)| *out).filter_map(|((name, parameter), _)| env(name).filter(|v| !v.is_empty()).map(|value| format!("{parameter}={}", encoded(&value)))).collect();
        chosen.extend(found);
    }
    let query = if chosen.is_empty() { String::new() } else { format!("?{}", chosen.join("&")) };
    format!("{scheme}://{user}@{host}{path}{query}")
}

/// A value as `encodeURIComponent` writes it.
#[cfg(any(feature = "postgres", feature = "mysql"))]
fn encoded(value: &str) -> String {
    value.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) { char::from(b).to_string() } else { format!("%{b:02X}") }).collect()
}

/// A URL parameter's name decoded as `decodeURIComponent` decodes it, or as written where that
/// throws: a `%` that starts no escape, or escapes that are no UTF-8.
fn decoded(value: &str) -> String {
    let hex = |at: usize| value.as_bytes().get(at).and_then(|b| char::from(*b).to_digit(16));
    let mut bytes = Vec::with_capacity(value.len());
    let mut at = 0;
    while let Some(&b) = value.as_bytes().get(at) {
        if b != b'%' {
            bytes.push(b);
            at += 1;
            continue;
        }
        let (Some(high), Some(low)) = (hex(at + 1), hex(at + 2)) else { return value.to_string() };
        bytes.push((high * 16 + low) as u8);
        at += 3;
    }
    String::from_utf8(bytes).unwrap_or_else(|_| value.to_string())
}

fn sha256(text: &str) -> String {
    Sha256::digest(text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

fn read_entry(file: &Path) -> Option<Value> {
    let entry: Value = serde_json::from_str(&fs::read_to_string(file).ok()?).ok()?;
    (entry["version"].as_u64() == Some(ENTRY_VERSION) && kept_entry(&entry)).then_some(entry)
}

/// Whether an entry carries no error an analysis is not kept with (`reylo_engine::server_errors::kept`),
/// as one an older build wrote may. One of a dialect this build does not name is read as it is.
fn kept_entry(entry: &Value) -> bool {
    let dialect = match entry["dialect"].as_str() {
        Some("postgres") => reylo_engine::Dialect::Postgres,
        Some("mysql") => reylo_engine::Dialect::Mysql,
        Some("sqlite") => reylo_engine::Dialect::Sqlite,
        Some("clickhouse") => reylo_engine::Dialect::Clickhouse,
        _ => return true,
    };
    let diagnostics = entry["analysis"]["diagnostics"].as_array().map_or(&[][..], Vec::as_slice);
    diagnostics.iter().all(|d| d["server_code"].as_str().is_none_or(|code| reylo_engine::server_errors::kept(dialect, code, d["message"].as_str())))
}

/// The entry written last for the statement, by any server.
fn newest_entry(queries: &Path, statement: &str) -> Option<Value> {
    let prefix = format!("{statement}-");
    fs::read_dir(queries)
        .ok()?
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
        .filter_map(|e| read_entry(&e.path()))
        .max_by_key(|entry| entry["at"].as_u64().unwrap_or(0))
}

fn write_entry(cache: &Path, file: &Path, entry: &Value) {
    let dir = cache;
    let tmp = file.with_extension(format!("json.{}.tmp", std::process::id()));
    let written = (|| -> std::io::Result<()> {
        fs::create_dir_all(dir.join("queries"))?;
        let ignore = dir.join(".gitignore");
        if !ignore.exists() {
            fs::write(&ignore, "# reylo's cache: written by the type check, the build steps and the migrations; never committed.\n*\n")?;
        }
        fs::write(&tmp, format!("{entry}\n"))?;
        fs::rename(&tmp, file)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
}

#[cfg(test)]
mod tests {
    use super::{newest_entry, offline_entry, old_lock, place, read_entry, sha256, unverified_line, utc_day, ENTRY_VERSION};
    use serde_json::json;

    #[test]
    fn an_entry_with_an_error_no_analysis_is_kept_with_is_read_as_none() {
        let file = std::env::temp_dir().join(format!("reylo-build-kept-{}.json", std::process::id()));
        let read = |code: &str, message: &str| {
            std::fs::write(&file, json!({"version": ENTRY_VERSION, "dialect": "mysql", "at": 1, "analysis": {"diagnostics": [{"message": message, "start": 0, "length": 1, "code": 6, "server_code": code}]}}).to_string()).unwrap();
            read_entry(&file).is_some()
        };
        assert!(read("1054", "Unknown column 'x' in 'field list' (ER_BAD_FIELD_ERROR)"));
        assert!(read("1105", "VT12001: unsupported: subquery in GROUP BY (ER_UNKNOWN_ERROR)"));
        // A deadlock, a tablet not serving, a privilege, kept by an older build.
        assert!(!read("1213", "Deadlock found when trying to get lock; try restarting transaction (ER_LOCK_DEADLOCK)"));
        assert!(!read("1105", "target: shop.-.primary: no healthy tablet available for 'keyspace:\"shop\"' (ER_UNKNOWN_ERROR)"));
        assert!(!read("1142", "SELECT command denied to user 'app'@'%' for table 'users' (ER_TABLEACCESS_DENIED_ERROR)"));
        std::fs::remove_file(&file).unwrap();
    }

    #[test]
    fn an_unreachable_server_builds_from_its_own_entry_alone() {
        let queries = std::env::temp_dir().join(format!("reylo-build-offline-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&queries);
        std::fs::create_dir_all(&queries).unwrap();
        let write = |server: &str, at: u64| std::fs::write(queries.join(format!("s-{}.json", &sha256(server)[..16])), json!({"version": ENTRY_VERSION, "at": at, "analysis": {"of": server}}).to_string()).unwrap();
        assert_eq!(offline_entry(&queries, "s", "db.internal:5432/shop", false), Err("has no analysis of this statement, so build once where the database can be reached"));
        write("other.internal:5432/shop", 2);
        // Another server's entry answers a database that is a file, and never a server the URL names.
        assert!(offline_entry(&queries, "s", "db.internal:5432/shop", false).is_err_and(|next| next.starts_with("has this statement's analysis from another database only, ")));
        assert_eq!(offline_entry(&queries, "s", "/app/dev.db", true).unwrap()["analysis"]["of"], "other.internal:5432/shop");
        // Its own entry, though another's is newer.
        write("db.internal:5432/shop", 1);
        assert_eq!(offline_entry(&queries, "s", "db.internal:5432/shop", false).unwrap()["analysis"]["of"], "db.internal:5432/shop");
        assert_eq!(newest_entry(&queries, "s").unwrap()["analysis"]["of"], "other.internal:5432/shop");
        std::fs::remove_dir_all(&queries).unwrap();
    }

    #[test]
    #[cfg(any(feature = "postgres", feature = "mysql"))]
    fn an_entry_is_named_by_the_parameters_that_choose_the_database() {
        // The loader names its entries by the same cases (tests/analyze.test.ts).
        let cases: Vec<serde_json::Value> = serde_json::from_str(include_str!("entry-name-cases.json")).unwrap();
        for case in cases {
            let url = case["url"].as_str().unwrap();
            // ClickHouse's are the loader's alone: the crate reads no ClickHouse.
            if super::Dialect::of(url).is_err() {
                continue;
            }
            let env = |name: &str| case["env"][name].as_str().map(String::from);
            assert_eq!(super::server_in(url, &env), case["server"].as_str().unwrap(), "{}", case["case"]);
        }
    }

    #[test]
    #[cfg(any(feature = "postgres", feature = "mysql"))]
    fn urls_named_alike_reach_one_database_as_the_engine_reads_them() {
        // Every case under its own variables, under none and under all of them: a name two of these
        // share is one database to the engine, so that a build that cannot reach it never reads
        // another database's entry.
        let cases: Vec<serde_json::Value> = serde_json::from_str(include_str!("entry-name-cases.json")).unwrap();
        let every = serde_json::json!({ "PGHOST": "elsewhere", "PGPORT": "7777", "PGUSER": "ci", "PGDATABASE": "other", "PGOPTIONS": "-c search_path=other" });
        let mut reached: Vec<(String, String, String)> = Vec::new();
        for (case, variables) in cases.iter().flat_map(|case| [(case, case["env"].clone()), (case, serde_json::Value::Null), (case, every.clone())]) {
            let url = case["url"].as_str().unwrap();
            let env = |name: &str| variables[name].as_str().map(String::from);
            let target = match super::Dialect::of(url) {
                #[cfg(feature = "postgres")]
                Ok(super::Dialect::Postgres) => reylo_engine::postgres::target(url, &env),
                #[cfg(feature = "mysql")]
                Ok(super::Dialect::Mysql) => reylo_engine::mysql::target(url),
                _ => continue,
            };
            // A URL the engine refuses reaches nothing.
            let Ok(target) = target else { continue };
            let name = super::server_in(url, &env);
            for (other, reaches, said) in &reached {
                if *other == name {
                    assert_eq!(*reaches, target, "{} and {} share the name {name}", case["case"], said);
                }
            }
            reached.push((name, target, format!("{} under {variables}", case["case"])));
        }
    }

    #[test]
    fn a_build_from_the_cache_says_so_in_the_loaders_words() {
        assert_eq!(utc_day(0), "1970-01-01");
        assert_eq!(utc_day(951_782_400_000), "2000-02-29");
        assert_eq!(utc_day(1_779_148_799_999), "2026-05-18");
        let entry = json!({"at": 1_779_148_799_999u64, "analysis": {}});
        assert_eq!(unverified_line("no database URL is set", "reylo/.cache", &entry), "reylo: no database URL is set; building from reylo/.cache/, analyzed 2026-05-18");
        assert_eq!(unverified_line("no database URL is set", "reylo/.cache", &json!({"analysis": {}})), "reylo: no database URL is set; building from reylo/.cache/");
        // Where, never the credentials.
        assert_eq!(place("postgres://app:secret@db.internal:5432/shop?sslmode=require"), "db.internal:5432/shop");
        assert_eq!(place("mysql://root@127.0.0.1:3306"), "127.0.0.1:3306");
        assert_eq!(place("postgres:///shop?host=/var/run/postgresql"), "/var/run/postgresql/shop");
        assert_eq!(place("postgres:///shop"), "localhost/shop");
        // A database `?dbname=` names, as a project's env files write PGDATABASE, over the path's, and a host decoded.
        assert_eq!(place("postgres://app@db.internal/?dbname=shop"), "db.internal/shop");
        assert_eq!(place("postgres://app@db.internal/other?dbname=shop"), "db.internal/shop");
        assert_eq!(place("postgres:///shop?host=%2Fvar%2Frun%2Fpostgresql"), "/var/run/postgresql/shop");
        assert_eq!(place("postgres://app@localhost:5432/shop?host=db.internal&port=6543"), "db.internal:6543/shop");
        assert_eq!(place("postgres://app@localhost:5433/shop?host=db.internal"), "db.internal:5433/shop");
    }

    /// The same as the loader's test of it (`tests/analyze.test.ts`): the session read the fingerprint
    /// before the migration, and still trusts it when it analyzes the next statement.
    #[cfg(feature = "postgres")]
    #[test]
    fn an_analysis_made_after_a_migration_is_written_under_the_migrated_schemas_fingerprint() {
        let Ok(server) = std::env::var("REYLO_TEST_PG") else { return };
        let name = format!("reylo_build_migrated_{}", std::process::id());
        let url = format!("{}/{name}", server.rsplit_once('/').unwrap().0);
        let run = |url: &str, sql: &str| {
            super::runtime().unwrap().block_on(async {
                let (client, connection) = tokio_postgres::connect(url, tokio_postgres::NoTls).await.unwrap();
                tokio::spawn(connection);
                client.batch_execute(sql).await.unwrap();
            })
        };
        run(&server, &format!("drop database if exists {name} with (force)"));
        run(&server, &format!("create database {name}"));
        run(&url, "create table u (b int); create table t (a int)");
        let dir = std::env::temp_dir().join(&name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".reylo.yaml"), format!("direct_url: {url}\n")).unwrap();
        super::analyze(&dir, "select b from u").unwrap();
        run(&url, "alter table t alter a set not null");
        let (_, analysis) = super::analyze(&dir, "select a from t").unwrap();
        assert_eq!((analysis["columns"][0]["name"].as_str(), analysis["columns"][0]["nullable"].as_bool()), (Some("a"), None));
        let mut labels: Vec<String> = std::fs::read_dir(dir.join("reylo/.cache/queries")).unwrap().map(|e| serde_json::from_str::<serde_json::Value>(&std::fs::read_to_string(e.unwrap().path()).unwrap()).unwrap()["schema"].as_str().unwrap().to_string()).collect();
        labels.dedup();
        assert_eq!(labels.len(), 2, "both entries are labelled with the fingerprint from before the migration");
        run(&server, &format!("drop database {name} with (force)"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The entries' schemas under a project's `reylo/.cache/`.
    #[cfg(any(feature = "mysql", feature = "sqlite"))]
    fn labels(dir: &std::path::Path) -> Vec<String> {
        let mut labels: Vec<String> = std::fs::read_dir(dir.join("reylo/.cache/queries")).unwrap().map(|e| serde_json::from_str::<serde_json::Value>(&std::fs::read_to_string(e.unwrap().path()).unwrap()).unwrap()["schema"].as_str().unwrap().to_string()).collect();
        labels.sort();
        labels.dedup();
        labels
    }

    /// The Postgres test's, on MySQL.
    #[cfg(feature = "mysql")]
    #[test]
    fn on_mysql_an_analysis_made_after_a_migration_is_written_under_the_migrated_schemas_fingerprint() {
        use mysql_async::prelude::Queryable;
        let Ok(server) = std::env::var("REYLO_TEST_MYSQL") else { return };
        let name = format!("reylo_build_migrated_mysql_{}", std::process::id());
        let url = format!("{}/{name}", server.trim_end_matches('/'));
        let run = |url: &str, sql: &str| {
            super::runtime().unwrap().block_on(async {
                let mut conn = mysql_async::Conn::new(mysql_async::Opts::from_url(url).unwrap()).await.unwrap();
                conn.query_drop(sql).await.unwrap();
                conn.disconnect().await.unwrap();
            })
        };
        run(&server, &format!("drop database if exists {name}"));
        run(&server, &format!("create database {name}"));
        run(&url, "create table u (b int)");
        run(&url, "create table t (a int)");
        let dir = std::env::temp_dir().join(&name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".reylo.yaml"), format!("direct_url: {url}\n")).unwrap();
        super::analyze(&dir, "select b from u").unwrap();
        run(&url, "alter table t modify a int not null");
        let (_, analysis) = super::analyze(&dir, "select a from t").unwrap();
        assert_eq!((analysis["columns"][0]["name"].as_str(), analysis["columns"][0]["nullable"].as_bool()), (Some("a"), None));
        assert_eq!(labels(&dir).len(), 2, "both entries are labelled with the fingerprint from before the migration");
        run(&server, &format!("drop database {name}"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// On SQLite, where every statement reads the file's schema again: an analysis made after a
    /// migration is labelled with the migrated schema's fingerprint, as the engine reads it.
    #[cfg(feature = "sqlite")]
    #[test]
    fn on_sqlite_an_analysis_made_after_a_migration_is_written_under_the_migrated_schemas_fingerprint() {
        let dir = std::env::temp_dir().join(format!("reylo-build-migrated-sqlite-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("app.db");
        let db = rusqlite::Connection::open(&file).unwrap();
        db.execute_batch("create table u (b int); create table t (a int)").unwrap();
        std::fs::write(dir.join(".reylo.yaml"), "direct_url: file:./app.db\n").unwrap();
        super::analyze(&dir, "select b from u").unwrap();
        db.execute_batch("create table t2 (a int not null); drop table t; alter table t2 rename to t").unwrap();
        let (_, analysis) = super::analyze(&dir, "select a from t").unwrap();
        assert_eq!((analysis["columns"][0]["name"].as_str(), analysis["columns"][0]["nullable"].as_bool()), (Some("a"), None));
        let now = reylo_engine::sqlite::schema(&db).unwrap().fingerprint;
        assert_eq!(labels(&dir).len(), 2);
        assert!(labels(&dir).contains(&now), "the second entry is labelled with the migrated schema's fingerprint");
        drop(db);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_lock_under_its_old_name_is_refused_alone_or_beside_the_lock() {
        let home = std::env::temp_dir().join(format!("reylo-build-old-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        assert_eq!(old_lock(&home, "reylo"), None);
        std::fs::write(home.join("reylo.lock"), "migrations:\n").unwrap();
        assert_eq!(old_lock(&home, "reylo"), None);
        std::fs::rename(home.join("reylo.lock"), home.join("reylo-lock.yaml")).unwrap();
        assert_eq!(old_lock(&home, "reylo").as_deref(), Some("The lock's old name is reylo/reylo-lock.yaml: rename it to reylo/reylo.lock, with git mv reylo/reylo-lock.yaml reylo/reylo.lock"));
        std::fs::write(home.join("reylo.lock"), "migrations:\n").unwrap();
        assert!(old_lock(&home, "reylo").is_some_and(|e| e.starts_with("Both reylo/reylo-lock.yaml and reylo/reylo.lock are here: ") && e.ends_with("with git rm reylo/reylo-lock.yaml")));
        std::fs::remove_dir_all(&home).unwrap();
    }
}
