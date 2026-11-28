//! Turso's own SQL. Turso's engine (`@tursodatabase/database`) writes a SQLite file, which Reylo's
//! SQLite reads, until a project uses one of its own statements, an index of an access method SQLite
//! doesn't have: a full-text index (`create index … using fts`), or a vector one. Its row in
//! `sqlite_schema`, and the internal `using backing_btree` index beside it, are SQL SQLite can't
//! parse, so SQLite refuses the whole file, and only Turso's engine keeps the index's own storage.
//!
//! So a project whose SQL holds such an index, or whose file does, reaches its file through its own
//! `@tursodatabase/database`, the release the app runs, which a JavaScript runtime hosts ([`Host`]):
//! nothing else writes it. Its shadow databases are files on the same engine, through the same
//! (`Server::Sqlite`'s `turso`), so that what Turso's engine takes or refuses, and how it keeps its
//! own SQL, holds in a shadow as it does in the file.

use crate::db::{Answer, Row, Session, Table};
use crate::sql::{split_statements, Statement, TokenKind};
use crate::{Dialect, Error};
use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex, Weak};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

/// The access methods of Turso's engine that a project's index may name.
const METHODS: &[&str] = &["fts", "toy_vector_sparse_ivf"];

/// Whether the SQLite file at `path` holds Turso's own SQL, which SQLite refuses it for, or a
/// runtime already hosts it for this command.
pub fn holds_own_sql(path: &str) -> bool {
    if hosted(path).is_some() {
        return true;
    }
    if path == ":memory:" || !Path::new(path).exists() {
        return false;
    }
    let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX | rusqlite::OpenFlags::SQLITE_OPEN_URI;
    let Ok(db) = rusqlite::Connection::open_with_flags(path, flags) else { return false };
    db.query_row("select count(*) from sqlite_schema", [], |r| r.get::<_, i64>(0)).err().is_some_and(|e| reylo_engine::sqlite::turso_schema(&e))
}

/// Whether `sql` holds an index of one of Turso's access methods, which only Turso's engine runs. An
/// index of a method it doesn't have is no SQL of Turso's, and SQLite refuses it.
pub fn uses_own_sql(sql: &str) -> bool {
    sql.to_ascii_lowercase().contains("using") && split_statements(sql, Dialect::Sqlite).iter().any(|s| method_index(s).is_some_and(|m| METHODS.contains(&m.as_str())))
}

/// The access method of an index of one, `create [unique] index … on … using <method> (…)`.
fn method_index(s: &Statement) -> Option<String> {
    let t = &s.tokens;
    let word = |k: usize, w: &str| t.get(k).is_some_and(|x| x.kind == TokenKind::Word && x.upper() == w);
    if !word(0, "CREATE") || !(word(1, "INDEX") || (word(1, "UNIQUE") && word(2, "INDEX"))) {
        return None;
    }
    let on = t.iter().position(|x| x.kind == TokenKind::Word && x.upper() == "ON")?;
    let using = (on..t.len()).find(|&k| word(k, "USING"))?;
    let method = t.get(using + 1).filter(|x| matches!(x.kind, TokenKind::Word | TokenKind::Quoted))?;
    t.get(using + 2).is_some_and(|x| x.text == "(").then(|| method.text.trim_matches(['"', '`', '[', ']']).to_ascii_lowercase())
}

/// The script the JavaScript runtime runs: it opens the file through the project's own
/// `@tursodatabase/database`, says it is ready (or why it can't be), and answers each request, a
/// line of JSON on its input, with a line of JSON on its output that carries the request's number,
/// after a mark no other output of the runtime's begins with. Every value comes back as text, as
/// SQLite's are read: an integer exactly, through the statement's `safeIntegers`, and a blob as its
/// bytes read as UTF-8.
const SCRIPT: &str = r#"
(async () => {
  const { createRequire } = require("node:module");
  const { join } = require("node:path");
  const { pathToFileURL } = require("node:url");
  const { createInterface } = require("node:readline");
  const [root, file, wanted] = process.argv.slice(-3);
  const send = (m) => process.stdout.write("\u001ereylo " + JSON.stringify(m) + "\n");
  const text = (v) => (v === null || v === undefined ? null : typeof v === "object" ? Buffer.from(v).toString("utf8") : String(v));
  let db;
  try {
    let entry;
    try {
      entry = createRequire(join(root, "package.json")).resolve("@tursodatabase/database");
    } catch (e) {
      send({ id: 0, missing: true, error: String((e && e.message) || e).split("\n")[0] });
      return;
    }
    const { connect } = await import(pathToFileURL(entry).href);
    // The features Turso's engine opens only when asked to: those it names, or the index methods and
    // what else the file already uses, which it says as it refuses to open it, so that a migration
    // can't use a feature the app doesn't open the file with.
    let experimental = wanted === "" ? ["index_method"] : JSON.parse(wanted);
    for (;;) {
      try {
        db = await connect(file, { experimental });
        break;
      } catch (e) {
        const feature = wanted === "" && /the ([a-z_]+) feature is not enabled/.exec(String((e && e.message) || e));
        if (!feature || experimental.includes(feature[1])) throw e;
        experimental = [...experimental, feature[1]];
      }
    }
    send({ id: 0, ready: true, experimental });
  } catch (e) {
    send({ id: 0, error: String((e && e.message) || e) });
    return;
  }
  for await (const line of createInterface({ input: process.stdin })) {
    const r = JSON.parse(line);
    try {
      if (r.op === "exec") {
        await db.exec(r.sql);
        send({ id: r.id });
      } else if (r.op === "run") {
        await (await db.prepare(r.sql)).run(...r.params);
        send({ id: r.id });
      } else {
        const s = await db.prepare(r.sql);
        if (s.safeIntegers) s.safeIntegers(true);
        const columns = s.columns().map((c) => c.name);
        const rows = (await s.raw(true).all()).map((row) => row.map(text));
        send({ id: r.id, columns, rows });
      }
    } catch (e) {
      send({ id: r.id, error: String((e && e.message) || e) });
    }
  }
  await db.close();
})();
"#;

/// The mark before each answer on the runtime's output, which nothing else it prints begins with.
const MARK: &str = "\u{1e}reylo ";

/// A file on Turso's engine, reached through the project's own `@tursodatabase/database`, which a
/// JavaScript runtime hosts: the one that ran the `reylo` command, which npm's `reylo` names in
/// `REYLO_NODE`, else `node` on the `PATH`. Turso's engine opens it with its index methods and what
/// else the file needs, and its shadows with the same, so that a migration uses no feature the app
/// doesn't open the file with. Turso's engine locks its file to one process, so every
/// connection a command opens to one file shares one runtime, which closes the file and stops with
/// the last of them.
pub struct Host {
    runtime: Arc<tokio::sync::Mutex<Runtime>>,
    root: std::path::PathBuf,
    /// The features Turso's engine opened the file with, which its shadows open with too.
    experimental: Vec<String>,
}

struct Runtime {
    experimental: Vec<String>,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
    child: Child,
    next: u64,
}

/// The runtime hosting each file's engine, by its path, while a connection holds it.
static RUNTIMES: LazyLock<Mutex<HashMap<String, Weak<tokio::sync::Mutex<Runtime>>>>> = LazyLock::new(Default::default);

fn key(path: &str) -> String {
    std::fs::canonicalize(path).map_or_else(|_| path.to_string(), |p| p.to_string_lossy().into_owned())
}

/// The runtime already hosting `path` for this command.
fn hosted(path: &str) -> Option<Arc<tokio::sync::Mutex<Runtime>>> {
    RUNTIMES.lock().unwrap().get(&key(path)).and_then(Weak::upgrade)
}

impl Host {
    /// Opens `path` through the `@tursodatabase/database` the project at `root` resolves, with the
    /// features of Turso's engine in `experimental`, else those the file needs.
    pub async fn open(path: &str, root: &Path, experimental: Option<&[String]>) -> Result<Host, Error> {
        if let Some(runtime) = hosted(path) {
            let experimental = runtime.lock().await.experimental.clone();
            return Ok(Host { runtime, root: root.to_path_buf(), experimental });
        }
        let program = std::env::var_os("REYLO_NODE").unwrap_or_else(|| "node".into());
        let refused = |why: &str| Error(format!("{path} is reached through the project's @tursodatabase/database, since only Turso's engine reads and writes an index `using fts`, and {why}"));
        let mut child = Command::new(&program)
            .args(["-e", SCRIPT, "--"])
            .arg(root)
            .arg(path)
            .arg(experimental.map(|e| serde_json::to_string(e).unwrap_or_default()).unwrap_or_default())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| refused(&format!("{} couldn't start to host it ({e}): install Node, or run the command through npm's reylo", program.to_string_lossy())))?;
        let input = child.stdin.take();
        let output = BufReader::new(child.stdout.take().expect("a piped stdout"));
        let mut runtime = Runtime { experimental: vec![], input, output, child, next: 1 };
        match runtime.answer(0).await {
            Ok(ready) if ready.get("ready").is_some() => runtime.experimental = serde_json::from_value(ready["experimental"].clone()).unwrap_or_default(),
            Ok(_) => return Err(refused("the runtime answered nothing")),
            Err((e, true)) => return Err(refused(&format!("the project has none ({e}): install @tursodatabase/database in the project"))),
            Err((e, false)) => return Err(refused(&format!("it couldn't open the file: {e}"))),
        }
        let experimental = runtime.experimental.clone();
        let runtime = Arc::new(tokio::sync::Mutex::new(runtime));
        RUNTIMES.lock().unwrap().insert(key(path), Arc::downgrade(&runtime));
        Ok(Host { runtime, root: root.to_path_buf(), experimental })
    }

    async fn call(&self, mut request: serde_json::Value) -> Result<serde_json::Value, Error> {
        let mut runtime = self.runtime.lock().await;
        let id = runtime.next;
        runtime.next += 1;
        request["id"] = id.into();
        let mut line = request.to_string();
        line.push('\n');
        let input = runtime.input.as_mut().ok_or_else(|| Error("the JavaScript runtime that hosts Turso's engine stopped".into()))?;
        input.write_all(line.as_bytes()).await.map_err(|e| Error(e.to_string()))?;
        input.flush().await.map_err(|e| Error(e.to_string()))?;
        runtime.answer(id).await.map_err(|(e, _)| e)
    }
}

impl Runtime {
    /// The answer to request `id`: the next marked line of the runtime's output, whose number must be
    /// `id`. An error it gives is one, with whether the project has no `@tursodatabase/database`.
    /// Anything else the runtime prints goes on to stderr.
    async fn answer(&mut self, id: u64) -> Result<serde_json::Value, (Error, bool)> {
        loop {
            let mut line = String::new();
            if self.output.read_line(&mut line).await.map_err(|e| (Error(e.to_string()), false))? == 0 {
                return Err((Error("the JavaScript runtime that hosts Turso's engine stopped".into()), false));
            }
            let Some(json) = line.strip_prefix(MARK) else {
                eprint!("{line}");
                continue;
            };
            let answer: serde_json::Value = serde_json::from_str(json).map_err(|e| (Error(format!("an answer from the JavaScript runtime that hosts Turso's engine didn't read: {e}")), false))?;
            if answer["id"].as_u64() != Some(id) {
                return Err((Error(format!("the JavaScript runtime that hosts Turso's engine answered request {} where {id} was asked", answer["id"])), false));
            }
            return match answer.get("error").and_then(|e| e.as_str()) {
                Some(e) => Err((Error(e.to_string()), answer.get("missing").is_some())),
                None => Ok(answer),
            };
        }
    }
}

impl Drop for Runtime {
    /// Its input closed, the runtime closes the file and stops; one that hasn't within five seconds
    /// is stopped.
    fn drop(&mut self) {
        drop(self.input.take());
        for _ in 0..50 {
            if self.child.try_wait().is_ok_and(|status| status.is_some()) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let _ = self.child.start_kill();
    }
}

impl Session for Host {
    fn dialect(&self) -> Dialect {
        Dialect::Sqlite
    }

    fn turso(&self) -> Option<(std::path::PathBuf, Vec<String>)> {
        Some((self.root.clone(), self.experimental.clone()))
    }

    fn rows<'a>(&'a mut self, sql: &'a str) -> Answer<'a, Vec<Row>> {
        Box::pin(async move {
            let table = self.table(sql, usize::MAX).await?.unwrap_or_default();
            Ok(table.rows.into_iter().map(|values| Row::new(table.columns.clone(), values)).collect())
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

    #[test]
    fn a_project_s_sql_is_turso_s_own_where_it_holds_an_index_of_one_of_its_methods() {
        assert!(uses_own_sql("create table t (a); create index t_fts on t using fts (a);"));
        assert!(uses_own_sql("create unique index \"t v\" on t using toy_vector_sparse_ivf (e)"));
        assert!(!uses_own_sql("create virtual table t using fts5 (a); select 'using fts (a)';"));
        assert!(!uses_own_sql("create index t_a on t (a)"));
        assert!(!uses_own_sql("create index t_x on t using ftx (a)"));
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
