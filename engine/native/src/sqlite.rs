//! The SQLite program: the database file opened read-only over rusqlite, its schema and the
//! functions of the SQLite the program carries read by the engine's catalog queries, and each
//! statement analyzed by the replay loop of `reylo-engine`, which prepares it inside the engine's own
//! SQLite and keeps the connection's answers between statements. Preparing each statement on the
//! app's own SQLite drivers too is the host's (src/sqlite-drivers.ts): they are the app's, not the
//! engine's.

use crate::Program;
use crate::clients::rusqlite::{self as answers, Answers, Describe};
use crate::{AnswerCache, Answerer};
use rusqlite::{Connection as Db, OpenFlags};
use serde_json::{json, Value};
use std::collections::HashMap;

#[derive(Default)]
pub struct Sqlite {
    connections: HashMap<u64, Connection>,
    next: u64,
}

/// A database file, opened afresh for each request, so that each reads the file as it is then: a
/// connection kept open would keep the schema it read first (see `open`).
struct Connection {
    file: File,
    /// The engine's answers, kept between statements as the loader's session keeps them.
    answers: AnswerCache<Describe>,
    /// What the host lists beside the functions of the SQLite here, as rows of `FUNCTIONS_QUERY`:
    /// the app's own engines, by a function each has alone ([`engine_functions`]).
    functions: Vec<Vec<Value>>,
}

/// A database file as a connection reads it (`File::open`).
struct File {
    path: String,
    /// Whether another process held the file the last time: the next request reads a copy at once.
    #[cfg(not(target_family = "wasm"))]
    held: std::cell::Cell<bool>,
    /// Where the copies of a held file are made, from the first time it is held to the connection's close.
    #[cfg(not(target_family = "wasm"))]
    copies: std::cell::RefCell<Option<Copies>>,
}

/// The statements of one command line's run against a database file, which is opened afresh for
/// each, as the program's are, and keeps the engine's answers between them.
pub struct Session {
    connection: Connection,
    /// The version of the SQLite that types the statements, as `3.53.4`: the engine's own, not
    /// the one that reads the file here.
    pub version: String,
}

impl Session {
    /// The database file at `path`, resolved as the project names it (`sqlitePath` in src/project.ts),
    /// for the app of the project at or above `project`.
    pub fn open(path: &str, project: &std::path::Path) -> Result<Session, crate::Failure> {
        let file = File::new(path);
        file.open().map_err(|e| crate::Failure::Unreachable(e.to_string()))?;
        Ok(Session { connection: Connection { file, answers: AnswerCache::until_cleared(), functions: engine_functions(project) }, version: crate::engines::sqlite::sqlite_tree::version().to_string() })
    }

    /// Drops the answers kept from earlier statements, for a caller that outlives a schema change.
    pub fn forget(&mut self) {
        self.connection.answers.clear();
    }

    pub fn analyze(&mut self, sql: &str) -> Result<reylo_engine_core::api::Analysis, crate::Failure> {
        let db = self.connection.file.open().map_err(|e| crate::Failure::Unreachable(e.to_string()))?;
        answers::analyze_with(&db, sql, &mut self.connection.answers, &self.connection.functions).map_err(|e| crate::Failure::Error(e.to_string()))
    }

    /// Runs a catalog query on this database file and returns its rows as JSON values.
    pub fn query(&mut self, sql: &str) -> Result<Vec<Vec<Value>>, crate::Failure> {
        let db = self.connection.file.open().map_err(|e| crate::Failure::Unreachable(e.to_string()))?;
        match Answers(&db).query(sql, &[]) {
            Ok(Ok(rows)) => Ok(rows),
            Ok(Err(e)) => Err(crate::Failure::Error(e.message)),
            Err(e) => Err(crate::Failure::Error(e.message)),
        }
    }

    /// The tables the statement reads every row of where an index could narrow the read
    /// ([`crate::scans::sqlite`]), from the program SQLite compiles for its rewritten text, which
    /// `explain` lists without running it. A statement the SQLite here won't compile (one that calls
    /// a function only the app's driver has) reports none.
    pub fn scans(&mut self, analysis: &reylo_engine_core::api::Analysis) -> Result<crate::scans::Planned, crate::Failure> {
        let db = self.connection.file.open().map_err(|e| crate::Failure::Unreachable(e.to_string()))?;
        Ok(crate::scans::Planned { scans: sqlite_scans(&db, &analysis.rewritten.sql).unwrap_or_default(), unchecked: None })
    }
}

/// [`Session::scans`] over an open database.
fn sqlite_scans(db: &Db, sql: &str) -> rusqlite::Result<Vec<crate::scans::Scan>> {
    // Its parameters, unbound, plan as nulls: the program is the same for any value.
    let nulls = |stmt: &rusqlite::Statement<'_>| rusqlite::params_from_iter(std::iter::repeat_n(rusqlite::types::Null, stmt.parameter_count()));
    let mut explain = db.prepare(&format!("explain {sql}"))?;
    let ops = explain
        .query_map(nulls(&explain), |row| Ok(crate::scans::Op { addr: row.get(0)?, opcode: row.get(1)?, p1: row.get(2)?, p2: row.get(3)?, p3: row.get(4)? }))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut plan = db.prepare(&format!("explain query plan {sql}"))?;
    let details: Vec<String> = plan.query_map(nulls(&plan), |row| row.get(3))?.collect::<rusqlite::Result<_>>()?;
    let opened: std::collections::HashSet<(i64, i64)> = ops.iter().filter(|o| o.opcode == "OpenRead" || o.opcode == "OpenWrite").map(|o| (o.p3, o.p2)).collect();
    Ok(crate::scans::sqlite(&ops, &crate::scans::sqlite_automatic(&details), &scan_catalog(db, &opened)?))
}

/// What each root page of each database holds ([`crate::scans::SqliteCatalog`]), its columns in
/// the order its records keep them: an index's as `pragma_index_xinfo` lists them; a table's in
/// their order but for the columns it computes on read (`VIRTUAL`), which no record holds, and a
/// table `WITHOUT ROWID`'s as its primary key's index keeps them, the key first. Only the tables
/// the program opens, by database and root page (`opened`), and their indexes, are read.
fn scan_catalog(db: &Db, opened: &std::collections::HashSet<(i64, i64)>) -> rusqlite::Result<crate::scans::SqliteCatalog> {
    let mut catalog = crate::scans::SqliteCatalog::default();
    let databases: Vec<(i64, String)> = db.prepare("select seq, name from pragma_database_list")?.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
    let index_columns = |index: &str, schema: &str| -> rusqlite::Result<Vec<String>> { db.prepare("select coalesce(name, '') from pragma_index_xinfo(?1, ?2) order by seqno")?.query_map([index, schema], |r| r.get(0))?.collect() };
    for (seq, schema) in databases {
        let quoted = format!("\"{}\"", schema.replace('"', "\"\""));
        let objects: Vec<(String, String, String, i64)> = db.prepare(&format!("select type, name, tbl_name, rootpage from {quoted}.sqlite_schema where rootpage > 0"))?.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<rusqlite::Result<_>>()?;
        let tables: std::collections::HashSet<&String> = objects.iter().filter(|(_, _, _, root)| opened.contains(&(seq, *root))).map(|(_, _, table, _)| table).collect();
        for (kind, object, table, root) in objects.iter().filter(|(_, _, table, _)| tables.contains(table)).cloned() {
            let columns: Vec<String> = if kind == "index" {
                let columns = index_columns(&object, &schema)?;
                // A partial index serves only the rows its WHERE keeps.
                let partial: bool = db.prepare("select coalesce((select partial from pragma_index_list(?1, ?2) where name = ?3), 0)")?.query_row([&table, &schema, &object], |r| r.get(0))?;
                if let Some(first) = columns.first().filter(|c| !c.is_empty() && !partial) {
                    catalog.leading.entry(table.clone()).or_default().push(first.clone());
                }
                columns
            } else {
                let pk: Option<String> = db.prepare("select name from pragma_index_list(?1, ?2) where origin = 'pk'")?.query_map([&table, &schema], |r| r.get(0))?.next().transpose()?;
                let without_rowid: bool = db.prepare("select coalesce((select wr from pragma_table_list(?1) where schema = ?2), 0)")?.query_row([&table, &schema], |r| r.get(0))?;
                let table_columns: Vec<(String, i64, i64)> = db.prepare("select name, hidden, pk from pragma_table_xinfo(?1, ?2) order by cid")?.query_map([&table, &schema], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
                // An INTEGER PRIMARY KEY, or a WITHOUT ROWID table's key, serves a filter on its column.
                if let Some((first, _, _)) = table_columns.iter().filter(|(_, _, pk)| *pk == 1).next() {
                    catalog.leading.entry(table.clone()).or_default().push(first.clone());
                }
                match pk.filter(|_| without_rowid) {
                    Some(index) => index_columns(&index, &schema)?,
                    None => table_columns.iter().filter(|(_, hidden, _)| *hidden != 2).chain(table_columns.iter().filter(|(_, hidden, _)| *hidden == 2)).map(|(name, _, _)| name.clone()).collect(),
                }
            };
            catalog.roots.insert((seq, root), crate::scans::Btree { table, columns, index: kind == "index" });
        }
    }
    Ok(catalog)
}

/// What names this program's analyses in `reylo/.cache/` beside the statement and the schema
/// ([`Program::fingerprint`]), whichever host writes them (this program for the type check, or a
/// Rust build): the engine's and this crate's sources, and the functions of the SQLite that reads
/// the file, which decide what a statement may call (`FUNCTIONS_QUERY`) and differ from one build
/// of SQLite to another, so that a host with another SQLite keeps analyses of its own.
pub fn cache_fingerprint() -> &'static str {
    static FINGERPRINT: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    FINGERPRINT.get_or_init(|| {
        let functions = Db::open_in_memory().ok().and_then(|db| Answers(&db).query(crate::engines::sqlite::sqlite::FUNCTIONS_QUERY, &[]).ok()?.ok());
        let mut functions = functions.unwrap_or_default();
        functions.sort_by_key(|row| Value::from(row.clone()).to_string());
        crate::cache_fingerprint(crate::engines::sqlite::FINGERPRINT, &[crate::fnv(serde_json::to_string(&functions).unwrap_or_default().as_bytes())])
    })
}

/// The schema's fingerprint and its stamp, read over `db` in one transaction, as every host reads
/// them, so that each reads the entries the others write ([`crate::Schema`],
/// [`crate::engines::sqlite::schema_fingerprint`]).
pub fn schema(db: &Db) -> rusqlite::Result<crate::Schema> {
    db.execute_batch("begin")?;
    let read = (|| -> rusqlite::Result<crate::Schema> {
        let stamp: i64 = db.query_row(crate::engines::sqlite::schema_fingerprint::STAMP_QUERY, [], |row| row.get(0))?;
        let mut stmt = db.prepare(crate::engines::sqlite::schema_fingerprint::QUERY)?;
        let rows = stmt
            .query_map([], |row| {
                Ok((0..4)
                    .map(|i| match row.get_ref(i) {
                        Ok(rusqlite::types::ValueRef::Integer(n)) => json!(n),
                        Ok(rusqlite::types::ValueRef::Text(t)) => json!(String::from_utf8_lossy(t)),
                        _ => Value::Null,
                    })
                    .collect::<Vec<Value>>())
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(crate::Schema::of(&rows, Some(stamp)))
    })();
    let _ = db.execute_batch("commit");
    read
}

impl Program for Sqlite {
    fn call(&self, request: &str) -> String {
        reylo_engine_core::api::call::<crate::engines::sqlite::Sqlite>(request)
    }

    fn fingerprint(&self) -> String {
        cache_fingerprint().to_string()
    }

    async fn serve(&mut self, request: &Value) -> Option<Value> {
        let op = request["op"].as_str()?;
        let id = request["conn"].as_u64().unwrap_or(0);
        let sql = request["sql"].as_str().unwrap_or_default();
        Some(match op {
            // The host passes the file's path, resolved as the project names it (`sqlitePath` in src/project.ts).
            "open" => {
                let file = File::new(request["url"].as_str().unwrap_or_default());
                match file.open() {
                    Ok(_) => {
                        self.next += 1;
                        // The project's directory, where the host names it (src/analyze.ts).
                        let functions = request["project"].as_str().map(|dir| engine_functions(std::path::Path::new(dir))).unwrap_or_default();
                        self.connections.insert(self.next, Connection { file, answers: AnswerCache::until_cleared(), functions });
                        json!({ "status": "opened", "conn": self.next, "version": crate::engines::sqlite::sqlite_tree::version() })
                    }
                    // A file that cannot be opened is a database that cannot be reached: a build runs on `reylo/.cache/`.
                    Err(e) => json!({ "status": "unreachable", "message": e.to_string() }),
                }
            }
            "run" => match self.connections.get_mut(&id) {
                None => closed(id),
                Some(c) => match c.file.open() {
                    Err(e) => json!({ "status": "unreachable", "message": e.to_string() }),
                    Ok(db) => match answers::analyze_with(&db, sql, &mut c.answers, &c.functions) {
                        Ok(mut analysis) => {
                            // A table read whole is a note of the analysis, for the type check's hover.
                            if analysis.diagnostics.is_empty() {
                                let scans = sqlite_scans(&db, &analysis.rewritten.sql).unwrap_or_default();
                                crate::scans::note(&mut analysis, &scans, "SQLite");
                            }
                            json!({ "status": "analysis", "analysis": analysis })
                        }
                        Err(e) => json!({ "status": "error", "message": e.to_string() }),
                    },
                },
            },
            "query" => match self.connections.get(&id) {
                None => closed(id),
                Some(c) => match c.file.open() {
                    Err(e) => json!({ "status": "unreachable", "message": e.to_string() }),
                    Ok(db) => {
                        let params = request["params"].as_array().cloned().unwrap_or_default();
                        match Answers(&db).query(sql, &params) {
                            Ok(Ok(rows)) => json!({ "status": "rows", "rows": rows }),
                            Ok(Err(e)) => json!({ "status": "error", "message": e.message }),
                            Err(e) => json!({ "status": "error", "message": e.message }),
                        }
                    }
                },
            },
            // The schema's fingerprint and its stamp, as every host reads them ([`schema`]).
            "schema" => match self.connections.get(&id) {
                None => closed(id),
                Some(c) => match c.file.open() {
                    Err(e) => json!({ "status": "unreachable", "message": e.to_string() }),
                    // The functions listed beside the file's are read by every analysis, so they name its entries too.
                    Ok(db) => match schema(&db) {
                        Ok(schema) if c.functions.is_empty() => schema.answer(),
                        Ok(schema) => crate::Schema::of(&[vec![json!(schema.fingerprint)], vec![Value::from(c.functions.iter().map(|row| Value::from(row.clone())).collect::<Vec<_>>())]], schema.stamp).answer(),
                        Err(e) => json!({ "status": "error", "message": e.to_string() }),
                    },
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
                self.connections.remove(&id);
                json!({ "status": "ok" })
            }
            _ => return None,
        })
    }
}

fn closed(id: u64) -> Value {
    json!({ "status": "unreachable", "message": format!("connection {id} is closed") })
}

/// A database file for reading, as an analysis reads it: read-only, and through a copy of the file and its logs while another process holds it. The copy lasts as long as this does.
pub struct ReadableFile(File);

impl ReadableFile {
    pub fn new(path: &str) -> ReadableFile {
        ReadableFile(File::new(path))
    }

    pub fn open(&self) -> rusqlite::Result<rusqlite::Connection> {
        self.0.open()
    }
}

impl File {
    fn new(path: &str) -> File {
        File {
            path: path.to_string(),
            #[cfg(not(target_family = "wasm"))]
            held: std::cell::Cell::new(false),
            #[cfg(not(target_family = "wasm"))]
            copies: std::cell::RefCell::new(None),
        }
    }

    /// The database, read-only; `:memory:` is an empty one.
    fn open(&self) -> rusqlite::Result<Db> {
        if self.path == ":memory:" {
            return Db::open_in_memory();
        }
        let db = Db::open_with_flags(&self.path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_URI)?;
        // A database in WAL mode keeps its index in shared memory, the `-shm` file mapped, which
        // WebAssembly cannot map: in exclusive locking mode SQLite keeps the index in its own memory
        // and reads the log whole. WASI's file locks are no-ops, so the mode holds nothing against the
        // app's own connections; a native build keeps SQLite's usual locking, which would. The mode also
        // trusts that nothing else writes the file, so the connection lives for one request.
        #[cfg(target_family = "wasm")]
        {
            db.pragma_update(None, "locking_mode", "EXCLUSIVE")?;
            tolerate_turso(&db)?;
        }
        // Natively the locks are real, and an engine that keeps the file locked for as long as its
        // connection is open (Turso's) leaves a reader waiting forever: after a short wait the program
        // reads a copy of the file and its write-ahead log, as they stand, which sees every committed
        // row and table; once a file is held, the next request goes to the copy without waiting.
        #[cfg(not(target_family = "wasm"))]
        {
            db.busy_timeout(std::time::Duration::from_millis(if self.held.get() { 0 } else { 250 }))?;
            match db.query_row("select count(*) from sqlite_schema", [], |_| Ok(())) {
                Err(rusqlite::Error::SqliteFailure(e, _)) if matches!(e.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) => {
                    self.held.set(true);
                    return self.open_copy();
                }
                Err(e) if turso_schema(&e) => {
                    allow_unreadable_rows(&db)?;
                    self.held.set(false);
                }
                Err(e) => return Err(e),
                Ok(()) => self.held.set(false),
            }
        }
        Ok(db)
    }

    /// A copy of the database and its logs, opened, as they stand: made again only once the file or
    /// a log has changed since the last copy. Each log, the write-ahead log or the rollback journal,
    /// is copied after the file, and both again when the log's header changed meanwhile: a log
    /// restarted between the two copies would pair the file as it was with a log that no longer
    /// holds what the file lacks, while a checkpoint that only writes the file leaves the log
    /// holding every page it wrote. SQLite rolls a hot journal back when it opens the copy, which so
    /// reads the last commit of a file a writer was changing.
    #[cfg(not(target_family = "wasm"))]
    fn open_copy(&self) -> rusqlite::Result<Db> {
        let failed = |e: std::io::Error| rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CANTOPEN), Some(format!("cannot copy the database the app holds: {e}")));
        let open = |copy: &std::path::Path| {
            let db = Db::open_with_flags(copy, OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
            tolerate_turso(&db)?;
            Ok(db)
        };
        let mut copies = self.copies.borrow_mut();
        if copies.is_none() {
            *copies = Some(Copies::create().map_err(failed)?);
        }
        let copies = copies.as_mut().unwrap();
        let copy = copies.dir.join("db");
        let logs: Vec<(std::path::PathBuf, std::path::PathBuf)> = ["-wal", "-journal"].iter().map(|suffix| (format!("{}{suffix}", self.path).into(), copies.dir.join(format!("db{suffix}")))).collect();
        // The file and its logs as they stand: their sizes and times, which a write changes.
        let now = std::time::SystemTime::now();
        let stamp: Stamp = std::iter::once(std::path::Path::new(&self.path)).chain(logs.iter().map(|(from, _)| from.as_path())).map(|path| std::fs::metadata(path).ok().map(|m| (m.len(), m.modified().ok()))).collect();
        if copies.made.as_ref() == Some(&stamp) {
            return open(&copy);
        }
        for _ in 0..5 {
            for stale in logs.iter().map(|(_, to)| to.clone()).chain([copies.dir.join("db-shm")]) {
                let _ = std::fs::remove_file(stale);
            }
            let before: Vec<_> = logs.iter().map(|(from, _)| log_header(from)).collect();
            std::fs::copy(&self.path, &copy).map_err(failed)?;
            let mut changed = false;
            for ((from, to), header) in logs.iter().zip(&before) {
                // A log removed since its header was read is a log that changed.
                match header.map(|_| std::fs::copy(from, to)) {
                    Some(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => changed = true,
                    Some(Err(e)) => return Err(failed(e)),
                    _ => {}
                }
            }
            if !changed && logs.iter().zip(&before).all(|((from, to), header)| *header == log_header(to) && *header == log_header(from)) {
                // A file written within the last second may be written again in the same clock tick
                // with the same size, which the stamp would not tell from this copy, so the copy is
                // kept for the next request only once every time is older than that: git's rule for
                // a racy index entry.
                let settled = stamp.iter().flatten().all(|(_, modified)| modified.is_some_and(|m| now.duration_since(m).is_ok_and(|age| age >= std::time::Duration::from_secs(1))));
                copies.made = settled.then_some(stamp);
                return open(&copy);
            }
        }
        Err(failed(std::io::Error::other("its logs were restarted under every copy")))
    }
}

/// The functions the host lists for the SQLite engines the app of the project at or above
/// `project` runs on ([`project::sqlite_engines`](crate::project::sqlite_engines)), one each that
/// only that engine has: Turso's own engine's `uuid4_str`, and beside it libSQL's
/// `libsql_vector_idx`. They change what Turso's engine answers is typed as (`uuid4()`, `regexp`),
/// so an app that runs none lists nothing, and keeps the analyses it had. Each is a function the
/// engine already knows, so listing it changes nothing else.
fn engine_functions(project: &std::path::Path) -> Vec<Vec<Value>> {
    let env: HashMap<String, String> = std::env::vars_os().map(|(name, value)| (name.to_string_lossy().into_owned(), value.to_string_lossy().into_owned())).collect();
    let engines = crate::project::sqlite_engines(project, &env);
    if !engines.turso {
        return Vec::new();
    }
    let mut rows = vec![vec![json!("uuid4_str"), json!(0), json!("s")]];
    if engines.libsql {
        rows.push(vec![json!("libsql_vector_idx"), json!(-1), json!("s")]);
    }
    rows
}

/// Whether SQLite refused the file's schema over a row only Turso's own engine writes: an index of
/// an access method SQLite doesn't have, as `CREATE INDEX docs_fts ON docs USING fts (body)` and the
/// `USING backing_btree` index of the table that holds its data. A schema refused for anything else
/// (a row that is corrupt, a materialized view) is refused as it was.
pub fn turso_schema(e: &rusqlite::Error) -> bool {
    matches!(e, rusqlite::Error::SqliteFailure(_, Some(m)) if m.starts_with("malformed database schema (") && m.ends_with("near \"USING\": syntax error"))
}

/// The tables, views and indexes `sqlite_schema` lists that SQLite didn't read, as it skips a row it
/// can't parse once the schema is writable: each one's name and DDL. (A trigger has no list to hold
/// it to; one that didn't parse is reported by the replay, if a statement it fires on fails.)
const UNREAD_QUERY: &str = "select name, sql from sqlite_schema s where sql is not null and ((type in ('table', 'view') and name not in (select name from pragma_table_list where schema = 'main')) or (type = 'index' and not exists (select 1 from pragma_index_list(s.tbl_name) i where i.name = s.name)))";

/// Reads the schema past Turso's own rows: with the schema writable, SQLite keeps every row it can
/// parse, and the engine's catalog query still lists each row's DDL
/// ([`DDL_QUERY`](crate::engines::sqlite::sqlite::DDL_QUERY)), whose replay leaves such an index out.
/// Every other row it can't parse is refused as SQLite refuses it, so a schema broken some other way
/// stays refused. The connection never writes: the file is opened read-only, and a held file's copy
/// is only read.
fn allow_unreadable_rows(db: &Db) -> rusqlite::Result<()> {
    db.set_db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_WRITABLE_SCHEMA, true)?;
    let mut stmt = db.prepare(UNREAD_QUERY)?;
    let unread = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
    match unread.into_iter().find(|(_, sql)| !crate::engines::sqlite::sqlite_tree::method_index(sql)) {
        Some((name, _)) => Err(rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT), Some(format!("malformed database schema ({name})")))),
        None => Ok(()),
    }
}

/// Reads `db`'s schema, past Turso's own rows where SQLite refuses it over them ([`turso_schema`]).
/// Any other failure is left for the first statement to meet.
fn tolerate_turso(db: &Db) -> rusqlite::Result<()> {
    match db.query_row("select count(*) from sqlite_schema", [], |_| Ok(())) {
        Err(e) if turso_schema(&e) => allow_unreadable_rows(db),
        _ => Ok(()),
    }
}

/// A database file and its logs as they stood: each one's size and time, where it exists.
#[cfg(not(target_family = "wasm"))]
type Stamp = Vec<Option<(u64, Option<std::time::SystemTime>)>>;

/// The first 32 bytes of a log, its header: a restarted write-ahead log has another checkpoint
/// sequence number and salts, and a rollback journal another nonce. None where there is no log, or
/// none yet.
#[cfg(not(target_family = "wasm"))]
fn log_header(path: &std::path::Path) -> Option<[u8; 32]> {
    let mut header = [0; 32];
    std::io::Read::read_exact(&mut std::fs::File::open(path).ok()?, &mut header).ok()?;
    Some(header)
}

/// A directory of the program's own for the copies of a held file, removed with its connection:
/// made where nothing was, so that no directory or link another user put in the shared temporary
/// directory is written through, and on Unix open to its own user alone.
#[cfg(not(target_family = "wasm"))]
struct Copies {
    dir: std::path::PathBuf,
    /// The file and its logs as they stood when the copy in `dir` was made: while they stand so, the
    /// copy is read again.
    made: Option<Stamp>,
}

#[cfg(not(target_family = "wasm"))]
impl Copies {
    fn create() -> std::io::Result<Copies> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        let mut tries = 0;
        loop {
            let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
            let dir = std::env::temp_dir().join(format!("reylo-sqlite-{}-{}-{nanos:08x}", std::process::id(), NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
            // `create` refuses a path that exists, where `create_dir_all` would take it.
            match builder.create(&dir) {
                Ok(()) => return Ok(Copies { dir, made: None }),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && tries < 16 => tries += 1,
                Err(e) => return Err(e),
            }
        }
    }
}

#[cfg(not(target_family = "wasm"))]
impl Drop for Copies {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
    use super::*;

    /// The tests that hold a file take turns: the bundled SQLite's page cache is one pool for the
    /// process, so a connection of another test lends this one's cache room, and a transaction
    /// meant to spill its pages into the file spills none.
    static TURNS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn a_schema_is_read_past_turso_s_own_index_rows_and_no_other_row_sqlite_cannot_parse() {
        let _turn = TURNS.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("reylo-sqlite-turso-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // The rows Turso's own engine writes for a full-text index, and `more` after them.
        let file = |name: &str, more: &[&str]| {
            let path = dir.join(format!("{name}.db"));
            let _ = std::fs::remove_file(&path);
            let db = Db::open(&path).unwrap();
            db.execute_batch("create table docs (id integer primary key, body text not null)").unwrap();
            db.set_db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_WRITABLE_SCHEMA, true).unwrap();
            for sql in ["CREATE INDEX docs_fts ON docs USING fts (body)"].iter().chain(more) {
                db.execute("insert into sqlite_schema values ('index', ?1, 'docs', 0, ?2)", [sql.split_whitespace().nth(2).unwrap(), sql]).unwrap();
            }
            path.to_str().unwrap().to_string()
        };
        let analysis = Session::open(&file("fts", &[]), &dir).unwrap().analyze("select id, body from docs").unwrap();
        assert!(analysis.diagnostics.is_empty(), "{:?}", analysis.diagnostics);
        // A row SQLite can't parse for any other reason is still a schema it refuses.
        let Err(e) = Session::open(&file("broken", &["CREATE INDEX docs_broken ON docs (body"]), &dir) else { panic!("a broken index read") };
        assert!(e.to_string().contains("malformed database schema (docs_broken)"), "{e}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_insert_into_a_table_declaring_on_conflict_replace_reaches_what_its_delete_cascades_to() {
        let _turn = TURNS.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("reylo-sqlite-replace-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let reached = |name: &str, clause: &str| {
            let path = dir.join(format!("{name}.db"));
            let _ = std::fs::remove_file(&path);
            Db::open(&path).unwrap().execute_batch(&format!("create table p (id integer primary key, email text {clause}); create table c (id integer primary key, pid integer not null references p (id) on delete cascade);")).unwrap();
            let analysis = Session::open(path.to_str().unwrap(), &std::env::temp_dir()).unwrap().analyze("insert into p (email) values (:e)").unwrap();
            let Some(reylo_engine_core::types::Capabilities { tables: reylo_engine_core::types::CapabilityTables::Named(tables), .. }) = analysis.capabilities else { panic!("{clause}: {:?}", analysis.capabilities) };
            // The errors it may raise name the tables it reaches too: `c`'s NOT NULL.
            let errors = serde_json::to_value(&analysis.errors).unwrap();
            let named = errors["SQLITE_CONSTRAINT_NOTNULL"]["table"].as_array().is_some_and(|t| t.contains(&serde_json::json!("c")));
            (tables.into_keys().collect::<Vec<_>>(), named)
        };
        // The UNIQUE's REPLACE deletes the row the insert conflicts with, and its children with it,
        // however the DDL spells the clause.
        for (name, clause) in [("plain", "unique on conflict replace"), ("lines", "unique on conflict\n  replace"), ("case", "UNIQUE On Conflict RePlace"), ("comment", "unique on /* the old row goes */ conflict -- and is deleted\n replace")] {
            assert_eq!(reached(name, clause), (vec!["c".to_string(), "p".to_string()], true), "{clause}");
        }
        // A UNIQUE that aborts deletes nothing.
        assert_eq!(reached("abort", "unique"), (vec!["p".to_string()], false));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_held_file_is_read_through_a_copy_of_its_own_removed_with_the_connection() {
        let _turn = TURNS.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("reylo-sqlite-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("app.db");
        // The app's connection: the rows committed to the log alone, and the file held as Turso's engine holds it.
        let app = Db::open(&path).unwrap();
        app.execute_batch("pragma journal_mode = wal; pragma wal_autocheckpoint = 0; create table users (id integer primary key); insert into users values (1); pragma locking_mode = exclusive; begin exclusive; commit;").unwrap();
        let file = File::new(path.to_str().unwrap());
        let db = file.open().unwrap();
        assert!(file.held.get());
        assert_eq!(db.query_row("select count(*) from users", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
        let copies = file.copies.borrow().as_ref().unwrap().dir.clone();
        assert!(copies.join("db").exists());
        #[cfg(unix)]
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&copies).unwrap().permissions()) & 0o777, 0o700);
        drop(db);
        drop(file);
        assert!(!copies.exists());
        drop(app);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_held_file_mid_transaction_is_read_as_its_last_commit_and_its_copy_kept_while_it_stands() {
        let _turn = TURNS.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("reylo-sqlite-journal-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("app.db");
        // The app's connection, in rollback-journal mode: 2,000 committed rows, then a transaction
        // rewriting each one, whose pages a one-page cache has already spilled into the file, with
        // the hot journal beside it.
        let app = Db::open(&path).unwrap();
        app.execute_batch("pragma journal_mode = delete; create table users (id integer primary key, name text); insert into users with recursive n(i) as (select 1 union all select i + 1 from n where i < 2000) select i, 'old' || hex(randomblob(200)) from n; pragma cache_size = 1; pragma locking_mode = exclusive; begin; update users set name = 'new' || substr(name, 4);").unwrap();
        assert!(std::path::Path::new(&format!("{}-journal", path.display())).exists());
        let file = File::new(path.to_str().unwrap());
        let db = file.open().unwrap();
        assert!(file.held.get());
        // The copy is the file as of its last commit: none of the rows the transaction rewrote.
        let rewritten = |db: &Db| db.query_row("select count(*) from users where name like 'new%'", [], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!(rewritten(&db), 0);
        assert_eq!(db.query_row("pragma integrity_check", [], |r| r.get::<_, String>(0)).unwrap(), "ok");
        drop(db);
        // The file was written within the last second, so its copy is not kept: the next request
        // copies it again, and once the file has settled, that copy is kept while it stands.
        assert!(file.copies.borrow().as_ref().unwrap().made.is_none());
        let settled = std::time::SystemTime::now() - std::time::Duration::from_secs(10);
        for written in [path.clone(), dir.join("app.db-journal")] {
            std::fs::File::options().write(true).open(written).unwrap().set_modified(settled).unwrap();
        }
        drop(file.open().unwrap());
        assert!(file.copies.borrow().as_ref().unwrap().made.is_some());
        // A mark made in the kept copy is what the next request reads, where a new copy would not have it.
        let copy = file.copies.borrow().as_ref().unwrap().dir.join("db");
        Db::open(&copy).unwrap().execute("update users set name = 'kept' where id = 1", []).unwrap();
        let db = file.open().unwrap();
        assert_eq!(db.query_row("select name from users where id = 1", [], |r| r.get::<_, String>(0)).unwrap(), "kept");
        assert_eq!(rewritten(&db), 0);
        drop(db);
        drop(file);
        drop(app);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod schema_tests {
    use super::{cache_fingerprint, schema, Db};

    /// A schema changed and changed back has the fingerprint it had, and another stamp, so a host
    /// that compares both tells it from one that never changed.
    #[test]
    fn a_schema_changed_and_changed_back_keeps_its_fingerprint_and_moves_its_stamp() {
        let db = Db::open_in_memory().unwrap();
        db.execute_batch("create table t (a int)").unwrap();
        let before = schema(&db).unwrap();
        assert_eq!(before, schema(&db).unwrap());
        db.execute_batch("create table x (b int); drop table x").unwrap();
        let after = schema(&db).unwrap();
        assert_eq!(before.fingerprint, after.fingerprint);
        assert!(after.stamp > before.stamp);
        db.execute_batch("alter table t add column b int").unwrap();
        assert_ne!(schema(&db).unwrap().fingerprint, after.fingerprint);
    }

    /// The analyses are named by the functions of the SQLite that reads the file too, which differ
    /// from one build of SQLite to another.
    #[test]
    fn the_cache_fingerprint_is_the_engines_with_the_programs_sources_and_its_sqlite() {
        assert_eq!(cache_fingerprint().len(), 16);
        assert_ne!(cache_fingerprint(), crate::engines::sqlite::FINGERPRINT);
        assert_ne!(cache_fingerprint(), crate::cache_fingerprint(crate::engines::sqlite::FINGERPRINT, &[]));
    }
}
