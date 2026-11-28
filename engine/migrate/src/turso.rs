//! Turso's own SQL. Turso's engine (`@tursodatabase/database`) writes a SQLite file, which Reylo's
//! SQLite reads, until a project uses one of its own statements, an index of an access method SQLite
//! doesn't have: a full-text index (`create index … using fts`), or a vector one. Its row in
//! `sqlite_schema`, and the internal `using backing_btree` index beside it, are SQL SQLite can't
//! parse, so SQLite refuses the whole file, and only Turso's engine keeps the index's own storage.
//!
//! So a project whose SQL holds such an index, or whose file does, reaches its file through its own
//! `@tursodatabase/database`, the release the app runs, which a JavaScript runtime hosts ([`Host`]):
//! nothing else ever writes it. A shadow database stays on SQLite, and builds such an index as an
//! ordinary one on the same columns, its method and options kept in comments SQLite keeps with it
//! ([`exec_shadow`]): SQLite's own rules then hold it as Turso's engine does (a renamed column or
//! table rewrites it, a column it indexes can't be dropped, its name can't be taken twice), and what
//! reads the shadow's schema sees Turso's statement again ([`shown`]).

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

/// The comment that keeps an index's method, or its options, in a shadow's ordinary index.
const KEPT: &str = "/*reylo:";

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
/// index of a method it doesn't have is no SQL of Turso's: a shadow refuses it ([`exec_shadow`]).
pub fn uses_own_sql(sql: &str) -> bool {
    sql.to_ascii_lowercase().contains("using") && split_statements(sql, Dialect::Sqlite).iter().any(|s| method_index(s).is_some_and(|i| METHODS.contains(&i.method.as_str())))
}

/// An index of an access method, `create [unique] index … on … using <method> (…) [with (…)]`: the
/// byte ranges, in the text the statement was read from, of the statement, its `using <method>` and
/// its `with (…)`, and the method.
struct MethodIndex {
    whole: (usize, usize),
    using: (usize, usize),
    with: Option<(usize, usize)>,
    method: String,
}

fn method_index(s: &Statement) -> Option<MethodIndex> {
    let t = &s.tokens;
    let word = |k: usize, w: &str| t.get(k).is_some_and(|x| x.kind == TokenKind::Word && x.upper() == w);
    if !word(0, "CREATE") || !(word(1, "INDEX") || (word(1, "UNIQUE") && word(2, "INDEX"))) {
        return None;
    }
    let on = t.iter().position(|x| x.kind == TokenKind::Word && x.upper() == "ON")?;
    let using = (on..t.len()).find(|&k| word(k, "USING"))?;
    let method = t.get(using + 1).filter(|x| matches!(x.kind, TokenKind::Word | TokenKind::Quoted))?;
    let open = using + 2;
    if t.get(open).is_none_or(|x| x.text != "(") {
        return None;
    }
    // The column list's own `)`, then a `with (…)` after it, to the statement's end.
    let mut depth = 0;
    let close = (open..t.len()).find(|&k| {
        depth += match t[k].text.as_str() {
            "(" => 1,
            ")" => -1,
            _ => 0,
        };
        depth == 0
    })?;
    let with = (word(close + 1, "WITH") && t.get(close + 2).is_some_and(|x| x.text == "(")).then(|| (t[close + 1].start, t[t.len() - 1].end));
    Some(MethodIndex { whole: (t[0].start, t[t.len() - 1].end), using: (t[using].start, method.end), with, method: method.text.trim_matches(['"', '`', '[', ']']).to_ascii_lowercase() })
}

/// Runs `sql` on a SQLite shadow database as SQLite does, but for an index of one of Turso's access
/// methods, which it builds as an ordinary index on the same columns, its `using <method>` and its
/// `with (…)` kept in comments: SQLite keeps a statement's comments in `sqlite_schema` and in the
/// rewrites a rename makes. An access method Turso's engine doesn't have is refused, as it refuses
/// one. Only a shadow takes this: a file is written by Turso's engine alone.
pub fn exec_shadow(conn: &rusqlite::Connection, sql: &str) -> Result<(), Error> {
    if !sql.to_ascii_lowercase().contains("using") {
        return conn.execute_batch(sql).map_err(crate::db::sqlite_error);
    }
    for statement in split_statements(sql, Dialect::Sqlite) {
        let Some(index) = method_index(&statement) else {
            conn.execute_batch(&statement.text).map_err(crate::db::sqlite_error)?;
            continue;
        };
        if !METHODS.contains(&index.method.as_str()) {
            return Err(Error(format!("unknown index method {}: Turso's engine has {}", index.method, METHODS.join(" and "))));
        }
        // The ranges are in `sql`, which the statement was read from.
        let kept = |range: (usize, usize)| -> Result<String, Error> {
            let part = &sql[range.0..range.1];
            if part.contains("*/") {
                return Err(Error(format!("an index's options can't hold */: {part}")));
            }
            Ok(format!("{KEPT}{part}*/"))
        };
        let end = index.with.map_or(index.whole.1, |w| w.0);
        let mut ordinary = format!("{}{}{}", &sql[index.whole.0..index.using.0], kept(index.using)?, &sql[index.using.1..end]);
        if let Some(with) = index.with {
            ordinary.push_str(&kept(with)?);
        }
        conn.execute_batch(&ordinary).map_err(crate::db::sqlite_error)?;
    }
    Ok(())
}

/// A value read from a shadow database, with what [`exec_shadow`] kept in comments written back as
/// the statement Turso's engine has: `create index docs_fts on docs using fts (body)`.
pub fn shown(text: String) -> String {
    if !text.contains(KEPT) {
        return text;
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text.as_str();
    while let Some(at) = rest.find(KEPT) {
        out.push_str(&rest[..at]);
        let after = &rest[at + KEPT.len()..];
        let Some(end) = after.find("*/") else {
            rest = &rest[at..];
            break;
        };
        out.push_str(&after[..end]);
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    out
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
  const [root, file] = process.argv.slice(-2);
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
    db = await connect(file, { experimental: ["index_method"] });
    send({ id: 0, ready: true });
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
/// `REYLO_NODE`, else `node` on the `PATH`. Turso's engine locks its file to one process, so every
/// connection a command opens to one file shares one runtime, which closes the file and stops with
/// the last of them.
pub struct Host {
    runtime: Arc<tokio::sync::Mutex<Runtime>>,
}

struct Runtime {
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
    /// Opens `path` through the `@tursodatabase/database` the project at `root` resolves.
    pub async fn open(path: &str, root: &Path) -> Result<Host, Error> {
        if let Some(runtime) = hosted(path) {
            return Ok(Host { runtime });
        }
        let program = std::env::var_os("REYLO_NODE").unwrap_or_else(|| "node".into());
        let refused = |why: &str| Error(format!("{path} is reached through the project's @tursodatabase/database, since only Turso's engine reads and writes an index `using fts`, and {why}"));
        let mut child = Command::new(&program)
            .args(["-e", SCRIPT, "--"])
            .arg(root)
            .arg(path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| refused(&format!("{} couldn't start to host it ({e}): install Node, or run the command through npm's reylo", program.to_string_lossy())))?;
        let input = child.stdin.take();
        let output = BufReader::new(child.stdout.take().expect("a piped stdout"));
        let mut runtime = Runtime { input, output, child, next: 1 };
        match runtime.answer(0).await {
            Ok(ready) if ready.get("ready").is_some() => {}
            Ok(_) => return Err(refused("the runtime answered nothing")),
            Err((e, true)) => return Err(refused(&format!("the project has none ({e}): install @tursodatabase/database in the project"))),
            Err((e, false)) => return Err(refused(&format!("it couldn't open the file: {e}"))),
        }
        let runtime = Arc::new(tokio::sync::Mutex::new(runtime));
        RUNTIMES.lock().unwrap().insert(key(path), Arc::downgrade(&runtime));
        Ok(Host { runtime })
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

    fn shadow() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        exec_shadow(&conn, "create table docs (id integer primary key, body text, title text); create view v as select title from docs").unwrap();
        conn
    }

    fn indexes(conn: &rusqlite::Connection) -> Vec<String> {
        let mut s = conn.prepare("select sql from sqlite_schema where type = 'index' order by name").unwrap();
        s.query_map([], |r| r.get::<_, String>(0)).unwrap().map(|r| shown(r.unwrap())).collect()
    }

    #[test]
    fn a_shadow_builds_an_index_of_turso_s_methods_as_an_ordinary_one_and_shows_turso_s_statement() {
        let conn = shadow();
        exec_shadow(&conn, "insert into docs (body) values ('kiwi');\n  -- the search\n  create index docs_fts on docs using fts (body) with (tokenizer = 'ngram'); create index docs_id on docs (id)").unwrap();
        assert_eq!(indexes(&conn), ["CREATE INDEX docs_fts on docs using fts (body) with (tokenizer = 'ngram')", "CREATE INDEX docs_id on docs (id)"]);
        // SQLite's own rules hold it, as Turso's engine does: a rename rewrites it, and its column can't be dropped.
        exec_shadow(&conn, "alter table docs rename column body to content; alter table docs rename to articles").unwrap();
        assert_eq!(indexes(&conn)[0], "CREATE INDEX docs_fts on \"articles\" using fts (content) with (tokenizer = 'ngram')");
        assert!(exec_shadow(&conn, "alter table articles drop column content").is_err());
        assert!(exec_shadow(&conn, "create index docs_fts on articles using fts (title)").is_err());
        exec_shadow(&conn, "create index if not exists docs_fts on articles using fts (title)").unwrap();
        exec_shadow(&conn, "drop index docs_fts").unwrap();
        assert_eq!(indexes(&conn), ["CREATE INDEX docs_id on \"articles\" (id)"]);
        // A view's column still can't be dropped from under it.
        exec_shadow(&conn, "create index t_fts on articles using fts (content)").unwrap();
        assert!(exec_shadow(&conn, "alter table articles drop column title").is_err());
    }

    #[test]
    fn a_shadow_refuses_what_turso_s_engine_refuses_of_such_an_index() {
        let conn = shadow();
        let e = exec_shadow(&conn, "create index docs_x on docs using ftx (body)").unwrap_err();
        assert_eq!(e.0, "unknown index method ftx: Turso's engine has fts and toy_vector_sparse_ivf");
        assert!(exec_shadow(&conn, "create index docs_fts on nowhere using fts (body)").is_err());
        assert!(exec_shadow(&conn, "create index docs_fts on docs using fts (nothing)").is_err());
        assert!(exec_shadow(&conn, "create index docs on docs using fts (body)").is_err());
    }

    #[test]
    fn a_project_s_sql_is_turso_s_own_where_it_holds_an_index_of_a_method() {
        assert!(uses_own_sql("create table t (a); create index t_fts on t using fts (a);"));
        assert!(!uses_own_sql("create virtual table t using fts5 (a); select 'using x';"));
        assert!(!uses_own_sql("create index t_a on t (a)"));
        assert!(!uses_own_sql("create index t_x on t using ftx (a)"));
    }

    #[test]
    fn what_a_shadow_keeps_in_comments_reads_back_as_turso_s_statement() {
        assert_eq!(shown("create index x on t /*reylo:using fts*/ (a) /*reylo:with (k = 'v')*/".into()), "create index x on t using fts (a) with (k = 'v')");
        assert_eq!(shown("select '/*reylo:'".into()), "select '/*reylo:'");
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
