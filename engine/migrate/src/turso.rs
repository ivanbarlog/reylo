//! A SQLite file that holds Turso's own SQL. Turso's engine (`@tursodatabase/database`) writes a
//! SQLite file, which Reylo's SQLite reads, until a project uses one of its own statements, such as
//! a full-text index (`create index … using fts`): its row in `sqlite_schema`, and the internal
//! `using backing_btree` index beside it, are SQL SQLite can't parse, so SQLite refuses the whole
//! file. Such a file is reached through the project's own `@tursodatabase/database`, the release
//! the app runs, which a JavaScript runtime hosts ([`Host`]): only Turso's engine keeps the index's
//! own storage, so only it writes the file. A shadow database stays on SQLite, and holds such an
//! index as the row Turso writes for it, which SQLite keeps without building or reading it
//! ([`exec_sqlite`]): a shadow checks the schema and plans its changes, and an index nothing reads
//! changes neither.

use crate::db::{Answer, Row, Session, Table};
use crate::sql::{split_statements, Statement, TokenKind};
use crate::{Dialect, Error};
use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex, Weak};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

/// Whether SQLite refuses a file for an index of an access method it doesn't have, as Turso's
/// engine writes one: `malformed database schema (<name>) - near "USING": syntax error`.
pub fn refused_for_method(e: &rusqlite::Error) -> bool {
    matches!(e, rusqlite::Error::SqliteFailure(_, Some(m)) if m.starts_with("malformed database schema (") && m.ends_with("near \"USING\": syntax error"))
}

/// Whether the SQLite file at `path` holds Turso's own SQL, which SQLite refuses it for.
pub fn holds_own_sql(path: &str) -> bool {
    if path == ":memory:" || !Path::new(path).exists() {
        return false;
    }
    let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX | rusqlite::OpenFlags::SQLITE_OPEN_URI;
    let Ok(db) = rusqlite::Connection::open_with_flags(path, flags) else { return false };
    db.query_row("select count(*) from sqlite_schema", [], |r| r.get::<_, i64>(0)).err().is_some_and(|e| refused_for_method(&e))
}

/// A name as written: quoted with `"`, `` ` `` or `[…]`, or a bare word.
fn unquoted(text: &str) -> String {
    let inner = |open: char, close: char| text.strip_prefix(open).and_then(|t| t.strip_suffix(close));
    match (inner('"', '"'), inner('`', '`'), inner('[', ']')) {
        (Some(t), ..) => t.replace("\"\"", "\""),
        (_, Some(t), _) => t.replace("``", "`"),
        (.., Some(t)) => t.to_string(),
        _ => text.to_string(),
    }
}

/// The name of each of a statement's tokens at `from` and on, skipping a `main.` before a name.
fn name_at(s: &Statement, from: usize) -> Option<(String, usize)> {
    let at = if s.tokens.get(from + 1).is_some_and(|t| t.text == ".") { from + 2 } else { from };
    let t = s.tokens.get(at).filter(|t| matches!(t.kind, TokenKind::Word | TokenKind::Quoted))?;
    Some((unquoted(&t.text), at + 1))
}

/// An index of an access method SQLite doesn't have, `create index [if not exists] <name> on
/// <table> using <method> (…)`: its name, its table, and whether it said `if not exists`.
fn method_index(s: &Statement) -> Option<(String, String, bool)> {
    let word = |k: usize, w: &str| s.tokens.get(k).is_some_and(|t| t.kind == TokenKind::Word && t.upper() == w);
    if !word(0, "CREATE") || !word(1, "INDEX") {
        return None;
    }
    let guarded = word(2, "IF") && word(3, "NOT") && word(4, "EXISTS");
    let (name, at) = name_at(s, if guarded { 5 } else { 2 })?;
    if !word(at, "ON") {
        return None;
    }
    let (table, at) = name_at(s, at + 1)?;
    word(at, "USING").then_some((name, table, guarded))
}

/// `drop index [if exists] <name>` or `drop table [if exists] <name>`: which, and the name.
fn dropped(s: &Statement) -> Option<(&'static str, String)> {
    let word = |k: usize, w: &str| s.tokens.get(k).is_some_and(|t| t.kind == TokenKind::Word && t.upper() == w);
    if !word(0, "DROP") {
        return None;
    }
    let kind = if word(1, "INDEX") { "index" } else if word(1, "TABLE") { "table" } else { return None };
    let guarded = word(2, "IF") && word(3, "EXISTS");
    name_at(s, if guarded { 4 } else { 2 }).map(|(name, _)| (kind, name))
}

/// Runs `sql` on a SQLite shadow database as SQLite does, but for an index of an access method
/// SQLite doesn't have, which it holds as the row Turso's engine writes for one, in
/// `sqlite_schema`, and never builds: SQLite takes the row with its schema writable, and skips it
/// where it reads the schema. A drop of such an index removes its row, and a drop of its table
/// removes it too, as Turso's engine does.
pub fn exec_sqlite(conn: &rusqlite::Connection, sql: &str) -> rusqlite::Result<()> {
    if !sql.to_ascii_lowercase().contains("using") && !held_any(conn) {
        return conn.execute_batch(sql);
    }
    for statement in split_statements(sql, Dialect::Sqlite) {
        if let Some((name, table, guarded)) = method_index(&statement) {
            if guarded && held(conn, &name)? {
                continue;
            }
            conn.set_db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_WRITABLE_SCHEMA, true)?;
            conn.execute("insert into sqlite_schema (type, name, tbl_name, rootpage, sql) values ('index', ?1, ?2, 0, ?3)", [&name, &table, &statement.text])?;
            continue;
        }
        match dropped(&statement) {
            Some(("index", name)) if held(conn, &name)? => {
                conn.execute("delete from sqlite_schema where type = 'index' and rootpage = 0 and name = ?1 collate nocase", [&name])?;
            }
            Some(("table", name)) => {
                conn.execute_batch(&statement.text)?;
                conn.execute("delete from sqlite_schema where type = 'index' and rootpage = 0 and tbl_name = ?1 collate nocase", [&name])?;
            }
            _ => conn.execute_batch(&statement.text)?,
        }
    }
    Ok(())
}

/// Whether the shadow holds an index SQLite doesn't build, named `name`.
fn held(conn: &rusqlite::Connection, name: &str) -> rusqlite::Result<bool> {
    conn.query_row("select count(*) from sqlite_schema where type = 'index' and rootpage = 0 and name = ?1 collate nocase", [name], |r| r.get::<_, i64>(0)).map(|n| n > 0)
}

/// Whether the shadow holds any index SQLite doesn't build, whose table a later drop removes it with.
fn held_any(conn: &rusqlite::Connection) -> bool {
    conn.query_row("select count(*) from sqlite_schema where type = 'index' and rootpage = 0", [], |r| r.get::<_, i64>(0)).is_ok_and(|n| n > 0)
}

/// The script the JavaScript runtime runs: it opens the file through the project's own
/// `@tursodatabase/database`, says it is ready (or why it can't be), and answers one request per
/// line of its input with one line of its output, each a JSON object. Every value comes back as
/// text, as SQLite's are read: an integer exactly, through the statement's `safeIntegers`, and a
/// blob as its bytes read as UTF-8.
const SCRIPT: &str = r#"
(async () => {
  const { createRequire } = require("node:module");
  const { join } = require("node:path");
  const { pathToFileURL } = require("node:url");
  const { createInterface } = require("node:readline");
  const [root, file] = process.argv.slice(-2);
  const send = (m) => process.stdout.write(JSON.stringify(m) + "\n");
  const text = (v) => (v === null || v === undefined ? null : typeof v === "object" ? Buffer.from(v).toString("utf8") : String(v));
  let db;
  try {
    const project = createRequire(join(root, "package.json"));
    const { connect } = await import(pathToFileURL(project.resolve("@tursodatabase/database")).href);
    db = await connect(file, { experimental: ["index_method"] });
    send({ ready: true });
  } catch (e) {
    send({ error: String((e && e.message) || e) });
    return;
  }
  for await (const line of createInterface({ input: process.stdin })) {
    const r = JSON.parse(line);
    try {
      if (r.op === "exec") {
        await db.exec(r.sql);
        send({ ok: true });
      } else if (r.op === "run") {
        await (await db.prepare(r.sql)).run(...r.params);
        send({ ok: true });
      } else {
        const s = await db.prepare(r.sql);
        if (s.safeIntegers) s.safeIntegers(true);
        const columns = s.columns().map((c) => c.name);
        const rows = (await s.raw(true).all()).map((row) => row.map(text));
        send({ columns, rows });
      }
    } catch (e) {
      send({ error: String((e && e.message) || e) });
    }
  }
  await db.close();
})();
"#;

/// A file on Turso's engine, reached through the project's own `@tursodatabase/database`, which a
/// JavaScript runtime hosts: the one that ran the `reylo` command, which npm's `reylo` names in
/// `REYLO_NODE`, else `node` on the `PATH`. Turso's engine locks its file to one process, so every
/// connection a command opens to one file shares one runtime, which stops with the last of them.
pub struct Host {
    runtime: Arc<tokio::sync::Mutex<Runtime>>,
}

struct Runtime {
    _child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

/// The runtime hosting each file's engine, by its path, while a connection holds it.
static RUNTIMES: LazyLock<Mutex<HashMap<String, Weak<tokio::sync::Mutex<Runtime>>>>> = LazyLock::new(Default::default);

impl Host {
    /// Opens `path` through the `@tursodatabase/database` the project at `root` resolves.
    pub async fn open(path: &str, root: &Path) -> Result<Host, Error> {
        let key = std::fs::canonicalize(path).map_or_else(|_| path.to_string(), |p| p.to_string_lossy().into_owned());
        if let Some(runtime) = RUNTIMES.lock().unwrap().get(&key).and_then(Weak::upgrade) {
            return Ok(Host { runtime });
        }
        let program = std::env::var_os("REYLO_NODE").unwrap_or_else(|| "node".into());
        let refused = |why: &str| {
            Error(format!(
                "{path} holds Turso's own SQL, such as an index `using fts`, which only Turso's engine reads: reylo reaches it through the project's @tursodatabase/database, which a JavaScript runtime hosts, and {why}"
            ))
        };
        let mut child = Command::new(&program)
            .args(["-e", SCRIPT, "--"])
            .arg(root)
            .arg(path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| refused(&format!("{} couldn't start ({e}): install Node, or run the command through npm's reylo", program.to_string_lossy())))?;
        let input = child.stdin.take().expect("a piped stdin");
        let output = BufReader::new(child.stdout.take().expect("a piped stdout"));
        let mut runtime = Runtime { _child: child, input, output };
        // The runtime's own message, its first line: Node's for a module it can't find goes on to list where it looked.
        let ready = runtime.answer().await.map_err(|e| refused(&format!("it couldn't open it: {}: install @tursodatabase/database in the project", e.0.lines().next().unwrap_or_default())))?;
        if ready.get("ready").is_none() {
            return Err(refused("it answered nothing"));
        }
        let runtime = Arc::new(tokio::sync::Mutex::new(runtime));
        RUNTIMES.lock().unwrap().insert(key, Arc::downgrade(&runtime));
        Ok(Host { runtime })
    }

    async fn call(&self, request: serde_json::Value) -> Result<serde_json::Value, Error> {
        let mut runtime = self.runtime.lock().await;
        let mut line = request.to_string();
        line.push('\n');
        runtime.input.write_all(line.as_bytes()).await.map_err(|e| Error(e.to_string()))?;
        runtime.input.flush().await.map_err(|e| Error(e.to_string()))?;
        runtime.answer().await
    }
}

impl Runtime {
    /// The next line of the runtime's output, read as an answer: an error it gives as one.
    async fn answer(&mut self) -> Result<serde_json::Value, Error> {
        let mut line = String::new();
        if self.output.read_line(&mut line).await.map_err(|e| Error(e.to_string()))? == 0 {
            return Err(Error("the JavaScript runtime that hosts Turso's engine stopped".into()));
        }
        let answer: serde_json::Value = serde_json::from_str(&line).map_err(|e| Error(format!("an answer from the JavaScript runtime that hosts Turso's engine didn't read: {e}")))?;
        match answer.get("error").and_then(|e| e.as_str()) {
            Some(e) => Err(Error(e.to_string())),
            None => Ok(answer),
        }
    }
}

impl Session for Host {
    fn dialect(&self) -> Dialect {
        Dialect::Sqlite
    }

    fn rows<'a>(&'a mut self, sql: &'a str) -> Answer<'a, Vec<Row>> {
        Box::pin(async move {
            let answer = self.call(serde_json::json!({ "op": "rows", "sql": sql })).await?;
            let columns: Vec<String> = serde_json::from_value(answer["columns"].clone()).map_err(|e| Error(e.to_string()))?;
            let rows: Vec<Vec<Option<String>>> = serde_json::from_value(answer["rows"].clone()).map_err(|e| Error(e.to_string()))?;
            Ok(rows.into_iter().map(|values| Row::new(columns.clone(), values)).collect())
        })
    }

    fn exec<'a>(&'a mut self, sql: &'a str) -> Answer<'a, ()> {
        Box::pin(async move { self.call(serde_json::json!({ "op": "exec", "sql": sql })).await.map(|_| ()) })
    }

    fn exec_with<'a>(&'a mut self, sql: &'a str, params: &'a [&'a str]) -> Answer<'a, ()> {
        Box::pin(async move { self.call(serde_json::json!({ "op": "run", "sql": sql, "params": params })).await.map(|_| ()) })
    }

    fn table<'a>(&'a mut self, sql: &'a str, keep: usize) -> Answer<'a, Option<Table>> {
        Box::pin(async move {
            let answer = self.call(serde_json::json!({ "op": "rows", "sql": sql })).await?;
            let columns: Vec<String> = serde_json::from_value(answer["columns"].clone()).map_err(|e| Error(e.to_string()))?;
            let mut rows: Vec<Vec<Option<String>>> = serde_json::from_value(answer["rows"].clone()).map_err(|e| Error(e.to_string()))?;
            let total = rows.len();
            rows.truncate(keep);
            Ok(Some(Table { columns, rows, total }))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shadow() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        exec_sqlite(&conn, "create table docs (id integer primary key, body text)").unwrap();
        conn
    }

    fn indexes(conn: &rusqlite::Connection) -> Vec<(String, String)> {
        let mut s = conn.prepare("select name, sql from sqlite_schema where type = 'index' order by name").unwrap();
        s.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect()
    }

    #[test]
    fn a_shadow_holds_an_index_sqlite_has_no_method_for_as_turso_writes_it() {
        let conn = shadow();
        exec_sqlite(&conn, "create index docs_fts on docs using fts (body) with (tokenizer = 'default'); create index docs_id on docs (id); insert into docs (body) values ('kiwi')").unwrap();
        assert_eq!(indexes(&conn), vec![("docs_fts".into(), "create index docs_fts on docs using fts (body) with (tokenizer = 'default')".into()), ("docs_id".into(), "CREATE INDEX docs_id on docs (id)".into())]);
        // The rest of the schema reads as before, and so do the table's rows.
        assert_eq!(conn.query_row("select count(*) from docs", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
        exec_sqlite(&conn, "create index if not exists docs_fts on docs using fts (body)").unwrap();
        assert_eq!(indexes(&conn).len(), 2);
        exec_sqlite(&conn, "drop index docs_fts").unwrap();
        assert_eq!(indexes(&conn).iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(), ["docs_id"]);
        exec_sqlite(&conn, "create index \"Docs Fts\" on main.docs using fts (body); drop table docs").unwrap();
        assert!(indexes(&conn).is_empty());
    }

    #[test]
    fn sqlite_refuses_a_file_turso_writes_an_index_of_its_own_into() {
        let dir = std::env::temp_dir().join(format!("reylo-turso-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("app.db");
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch("create table docs (id integer primary key, body text)").unwrap();
        assert!(!holds_own_sql(&path.to_string_lossy()));
        conn.set_db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_WRITABLE_SCHEMA, true).unwrap();
        conn.execute("insert into sqlite_schema (type, name, tbl_name, rootpage, sql) values ('index', 'docs_fts', 'docs', 0, 'CREATE INDEX docs_fts ON docs USING fts (body)')", []).unwrap();
        drop(conn);
        assert!(holds_own_sql(&path.to_string_lossy()));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
