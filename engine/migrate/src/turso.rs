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

/// Whether the SQLite file at `path` holds Turso's own SQL, which SQLite refuses it for, is in
/// Turso's MVCC journal, or a runtime already hosts it for this command.
pub fn holds_own_sql(path: &str) -> bool {
    if hosted(path).is_some() {
        return true;
    }
    mvcc(path) || holds_own_index(path)
}

/// Whether the file at `path` is in Turso's MVCC journal: its header's read and write versions, 255,
/// are no SQLite's, which refuses it before its schema.
fn mvcc(path: &str) -> bool {
    let mut header = [0u8; 20];
    path != ":memory:" && std::fs::File::open(path).and_then(|mut f| std::io::Read::read_exact(&mut f, &mut header)).is_ok() && header.starts_with(b"SQLite format 3\0") && header[18] == 255 && header[19] == 255
}

/// Whether SQLite refuses the file at `path` for an index of Turso's own in its schema.
fn holds_own_index(path: &str) -> bool {
    if path == ":memory:" || !Path::new(path).exists() {
        return false;
    }
    let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX | rusqlite::OpenFlags::SQLITE_OPEN_URI;
    let Ok(db) = rusqlite::Connection::open_with_flags(path, flags) else { return false };
    db.query_row("select count(*) from sqlite_schema", [], |r| r.get::<_, i64>(0)).err().is_some_and(|e| reylo_engine::sqlite::turso_schema(&e))
}

/// Why `path` needs Turso's engine: what its file holds, else the project's SQL, as for a shadow.
fn needs_turso(path: &str) -> String {
    if mvcc(path) {
        format!("{path} needs Turso's own engine, since it's in Turso's MVCC journal")
    } else if holds_own_index(path) {
        format!("{path} needs Turso's own engine, since it holds a full-text or vector index")
    } else {
        "the project's SQL needs Turso's own engine, since it holds a full-text or vector index".into()
    }
}

/// Whether `root` is in a JavaScript project, one with a `package.json` there or in a directory above,
/// which decides only what a refusal advises: the package resolves from `root` with no manifest too.
fn javascript_project(root: &Path) -> bool {
    root.ancestors().any(|d| d.join("package.json").is_file())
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
    // A name, quoted any way SQLite quotes one, or a string, which Turso's engine takes as a name here.
    let method = t.get(using + 1).filter(|x| matches!(x.kind, TokenKind::Word | TokenKind::Quoted | TokenKind::Str))?;
    t.get(using + 2).is_some_and(|x| x.text == "(").then(|| method.text.trim_matches(['"', '`', '[', ']', '\'']).to_ascii_lowercase())
}

/// A name as SQLite writes it quoted.
fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// The rows of every table that break one of its foreign keys, as `pragma foreign_key_check`
/// counts them, read from each key's declaration: a row whose key columns are all set and that no
/// parent row matches, compared as a key compares, by the parent column's affinity and collation.
/// As Turso's engine does, it fails on a key whose parent columns aren't the parent's primary key or
/// a unique index on them, in their order, or whose parent is a view. Turso's engine answers the
/// pragma with no rows before 0.9, so a file on it is held this way; `migrate(db)` holds an app's connection the same
/// way (`brokenKeys` in src/migrate.ts).
pub async fn broken_keys(db: &mut crate::db::Db) -> Result<usize, Error> {
    // The same columns in the same order: Turso's engine refuses a key whose columns are the parent
    // key's in another order, which SQLite takes.
    let same = |a: &[String], b: &[String]| a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.eq_ignore_ascii_case(y));
    let mut broken = 0;
    for table in db.rows("select name from sqlite_schema where type = 'table' and name not like 'sqlite!_%' escape '!'").await? {
        let name = table.text("name").to_string();
        let mut keys: std::collections::BTreeMap<i64, Vec<(i64, String, String, Option<String>)>> = Default::default();
        for c in db.rows(&format!("pragma foreign_key_list({})", quoted(&name))).await? {
            let number = |k: &str| c.get(k).and_then(|v| v.parse::<i64>().ok()).unwrap_or_default();
            keys.entry(number("id")).or_default().push((number("seq"), c.text("table").to_string(), c.text("from").to_string(), c.get("to").filter(|t| !t.is_empty()).map(String::from)));
        }
        for key in keys.values_mut() {
            key.sort_by_key(|k| k.0);
            let parent = key[0].1.clone();
            let mismatch = || Error::new(format!("foreign key mismatch - {} referencing {}", quoted(&name), quoted(&parent)));
            let set = key.iter().map(|k| format!("c.{} is not null", quoted(&k.2))).collect::<Vec<_>>().join(" and ");
            let kind = db.rows(&format!("select type from sqlite_schema where type in ('table', 'view') and name = {} collate nocase", crate::db::literal(&parent))).await?;
            let mut unmatched = String::new();
            match kind.first().map(|r| r.text("type").to_string()).as_deref() {
                Some("view") => return Err(mismatch()),
                // A parent table that doesn't exist matches no row.
                None => {}
                Some(_) => {
                    let mut pk: Vec<(i64, String)> = db.rows(&format!("pragma table_info({})", quoted(&parent))).await?.iter().filter_map(|c| c.get("pk").and_then(|p| p.parse::<i64>().ok()).filter(|p| *p > 0).map(|p| (p, c.text("name").to_string()))).collect();
                    pk.sort();
                    let primary: Vec<String> = pk.into_iter().map(|(_, n)| n).collect();
                    // A key that names no columns takes the parent's primary key.
                    let to: Vec<String> = if key.iter().all(|k| k.3.is_some()) { key.iter().map(|k| k.3.clone().unwrap_or_default()).collect() } else { primary.clone() };
                    let mut unique = same(&to, &primary);
                    if !unique {
                        for index in db.rows(&format!("pragma index_list({})", quoted(&parent))).await? {
                            if index.text("unique") == "1" && index.text("partial") != "1" {
                                let columns: Vec<String> = db.rows(&format!("pragma index_info({})", quoted(index.text("name")))).await?.iter().map(|c| c.text("name").to_string()).collect();
                                unique |= same(&to, &columns);
                            }
                        }
                    }
                    if !unique || to.len() != key.len() {
                        return Err(mismatch());
                    }
                    // `+` takes the child's affinity off its value, so the parent column's affinity and collation decide the match.
                    let on = key.iter().zip(&to).map(|(k, t)| format!("p.{} = +c.{}", quoted(t), quoted(&k.2))).collect::<Vec<_>>().join(" and ");
                    unmatched = format!(" and not exists (select 1 from {} as p where {on})", quoted(&parent));
                }
            }
            let count = db.rows(&format!("select count(*) as n from {} as c where {set}{unmatched}", quoted(&name))).await?;
            broken += count.first().and_then(|r| r.text("n").parse::<usize>().ok()).unwrap_or_default();
        }
    }
    Ok(broken)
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
  let connect;
  let experimental;
  try {
    let entry;
    try {
      entry = createRequire(join(root, "package.json")).resolve("@tursodatabase/database");
    } catch (e) {
      send({ id: 0, missing: true, error: String((e && e.message) || e).split("\n")[0] });
      return;
    }
    ({ connect } = await import(pathToFileURL(entry).href));
    // The features Turso's engine opens only when asked to: those it names, or the index methods and
    // what else the file already uses, which it says as it refuses to open it, so that a migration
    // can't use a feature the app doesn't open the file with.
    experimental = wanted === "" ? ["index_method"] : JSON.parse(wanted);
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
      } else if (r.op === "probe") {
        // Whether Turso's engine takes these statements on an empty database of its own, which every
        // feature is on for, so that only what it can't read refuses them.
        const probe = await connect(":memory:", { experimental: [...new Set([...experimental, "views", "strict", "generated_columns", "without_rowid", "custom_types"])] });
        try {
          for (const sql of r.sql) await probe.exec(sql);
          send({ id: r.id });
        } finally {
          await probe.close();
        }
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
        let refused = |why: &str| Error::new(format!("{}. Reylo Migrate reaches that engine through the project's @tursodatabase/database, and {why}", needs_turso(path)));
        // Where the runtime or the package is missing outside a JavaScript project, the advice to
        // install either fits nothing: the refusal states the limit instead.
        let missing = |advice: String| if javascript_project(root) { refused(&advice) } else { Error::new(format!("{}. Reylo Migrate reaches that engine only through the JavaScript package @tursodatabase/database, which Node resolves from the project. `reylo migrate deploy` to a Turso Cloud URL needs no engine on this machine", needs_turso(path))) };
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
            .map_err(|e| missing(format!("{} couldn't start to host it ({e}): install Node, or run the command through npm's reylo", program.to_string_lossy())))?;
        let input = child.stdin.take();
        let output = BufReader::new(child.stdout.take().expect("a piped stdout"));
        let mut runtime = Runtime { experimental: vec![], input, output, child, next: 1 };
        match runtime.answer(0).await {
            Ok(ready) if ready.get("ready").is_some() => runtime.experimental = serde_json::from_value(ready["experimental"].clone()).unwrap_or_default(),
            Ok(_) => return Err(refused("the runtime answered nothing")),
            Err((e, true)) => return Err(missing(format!("the project has none ({e}): install @tursodatabase/database in the project"))),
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
        let input = runtime.input.as_mut().ok_or_else(|| Error::new("the JavaScript runtime that hosts Turso's engine stopped".into()))?;
        input.write_all(line.as_bytes()).await.map_err(|e| Error::new(e.to_string()))?;
        input.flush().await.map_err(|e| Error::new(e.to_string()))?;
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
            if self.output.read_line(&mut line).await.map_err(|e| (Error::new(e.to_string()), false))? == 0 {
                return Err((Error::new("the JavaScript runtime that hosts Turso's engine stopped".into()), false));
            }
            let Some(json) = line.strip_prefix(MARK) else {
                eprint!("{line}");
                continue;
            };
            let answer: serde_json::Value = serde_json::from_str(json).map_err(|e| (Error::new(format!("an answer from the JavaScript runtime that hosts Turso's engine didn't read: {e}")), false))?;
            if answer["id"].as_u64() != Some(id) {
                return Err((Error::new(format!("the JavaScript runtime that hosts Turso's engine answered request {} where {id} was asked", answer["id"])), false));
            }
            return match answer.get("error").and_then(|e| e.as_str()) {
                Some(e) => Err((Error::new(e.to_string()), answer.get("missing").is_some())),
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
        Box::pin(async move {
            // An alter table Turso's engine writes back into a full-text index as SQL it can't read again
            // (a column renamed to a name that needs quotes, or one the index's weights name, which the
            // rename leaves as they were) would leave a file it can't open: after each, every such index
            // is made again from its new text, on an empty table of its own in a database of Turso's
            // own, and one it refuses fails the statement, so the migration rolls back. Every index of an
            // access method is made again, its method's name quoted or not, but Turso's own storage's;
            // an index's table is matched in any case, as Turso's engine writes it lowercase where
            // SQLite made it.
            if !sql.to_ascii_lowercase().contains("alter") {
                return self.call(serde_json::json!({ "op": "exec", "sql": sql })).await.map(|_| ());
            }
            for statement in split_statements(sql, Dialect::Sqlite) {
                self.call(serde_json::json!({ "op": "exec", "sql": statement.text })).await?;
                if !statement.tokens.first().is_some_and(|x| x.upper() == "ALTER") {
                    continue;
                }
                let pairs = self.call(serde_json::json!({ "op": "rows", "sql": "select t.sql as t, i.sql as i from sqlite_schema i join sqlite_schema t on t.type = 'table' and t.name = i.tbl_name collate nocase where i.type = 'index' and i.sql like '%using%'" })).await?;
                for pair in pairs["rows"].as_array().into_iter().flatten() {
                    let (Some(table), Some(index)) = (pair[0].as_str(), pair[1].as_str()) else { continue };
                    // An index of an access method, known by its own `using` clause, but Turso's own storage's.
                    if !split_statements(index, Dialect::Sqlite).first().and_then(method_index).is_some_and(|m| m != "backing_btree") {
                        continue;
                    }
                    if let Err(e) = self.call(serde_json::json!({ "op": "probe", "sql": [table, index] })).await {
                        return Err(Error::new(format!("{} would leave a file Turso's engine can't open again, since it can't read the full-text index it writes back: {}: drop the index before the change, and create it again after", statement.text, e.message)));
                    }
                }
            }
            Ok(())
        })
    }

    fn exec_with<'a>(&'a mut self, sql: &'a str, params: &'a [&'a str]) -> Answer<'a, ()> {
        Box::pin(async move { self.call(serde_json::json!({ "op": "run", "sql": sql, "params": params })).await.map(|_| ()) })
    }

    fn table<'a>(&'a mut self, sql: &'a str, keep: usize) -> Answer<'a, Option<Table>> {
        Box::pin(async move {
            let answer = self.call(serde_json::json!({ "op": "rows", "sql": sql })).await?;
            let columns: Vec<String> = serde_json::from_value(answer["columns"].clone()).map_err(|e| Error::new(e.to_string()))?;
            let mut rows: Vec<Vec<Option<String>>> = serde_json::from_value(answer["rows"].clone()).map_err(|e| Error::new(e.to_string()))?;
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
        assert!(uses_own_sql("create index t_fts on t using 'fts' (a)"));
    }

    #[tokio::test]
    async fn the_key_check_counts_the_rows_sqlite_s_foreign_key_check_counts_on_the_same_schemas() {
        let schemas = [
            "create table p (id text primary key); create table c (p int references p (id)); insert into p values ('01'); insert into c values (1);",
            "create table p (id primary key); create table c (p int references p (id)); insert into p values ('1'); insert into c values (1);",
            "create table p (id int primary key); create table c (p text references p (id)); insert into p values (1); insert into c values ('1'), ('2');",
            "create table p (name text collate nocase unique); create table c (p text references p (name)); insert into p values ('Ada'); insert into c values ('ADA'), ('Grace');",
            "create table p (a int, b int, primary key (a, b)) without rowid; create table c (x int, y int, foreign key (x, y) references p); insert into p values (1, 2); insert into c values (1, 2), (1, 3), (null, 3);",
            "create table t (id integer primary key, up int references t (id)); insert into t values (1, null), (2, 1), (3, 9);",
            "create table \"odd \"\"name\" (id integer primary key); create table c (p int references \"odd \"\"name\" (id), q int references gone (id)); insert into c values (1, 1);",
        ];
        for schema in schemas {
            let conn = rusqlite::Connection::open_in_memory().unwrap();
            conn.execute_batch(&format!("pragma foreign_keys = off; {schema}")).unwrap();
            let expected = conn.prepare("pragma foreign_key_check").unwrap().query_map([], |_| Ok(())).unwrap().count();
            let mut db = crate::db::Db::Sqlite(conn);
            assert_eq!(broken_keys(&mut db).await.unwrap(), expected, "{schema}");
        }
        // A key SQLite can't hold fails its check, and this one.
        for schema in [
            "create table p (a int, b int); create table c (x references p (a)); insert into c values (1);",
            "create table p (a int, b int, primary key (a, b)); create table c (x references p); insert into c values (1);",
            "create table p (a int, b int, unique (a, b)); create table c (x int, y int, foreign key (x, y) references p (a, a)); insert into c values (1, 1);",
            "create table t (id integer primary key); create view v as select id from t; create table c (x references v (id)); insert into c values (1);",
        ] {
            let conn = rusqlite::Connection::open_in_memory().unwrap();
            conn.execute_batch(&format!("pragma foreign_keys = off; {schema}")).unwrap();
            let refused = conn.prepare("pragma foreign_key_check").and_then(|mut s| s.query([]).and_then(|mut r| r.next().map(|_| ())));
            assert!(refused.is_err_and(|e| e.to_string().contains("foreign key mismatch")), "{schema}");
            let mut db = crate::db::Db::Sqlite(conn);
            assert!(broken_keys(&mut db).await.unwrap_err().message.starts_with("foreign key mismatch - \"c\" referencing "), "{schema}");
        }
        // Turso's engine, unlike SQLite, refuses a key whose columns are the parent key's in another order.
        for schema in ["create table p (a int, b int, primary key (a, b)); create table c (x int, y int, foreign key (x, y) references p (b, a));", "create table p (a int, b int, unique (b, a)); create table c (x int, y int, foreign key (x, y) references p (a, b));"] {
            let conn = rusqlite::Connection::open_in_memory().unwrap();
            conn.execute_batch(schema).unwrap();
            let mut db = crate::db::Db::Sqlite(conn);
            assert!(broken_keys(&mut db).await.is_err(), "{schema}");
        }
    }

    #[test]
    fn a_file_in_turso_s_mvcc_journal_is_turso_s() {
        let dir = std::env::temp_dir().join(format!("reylo-turso-mvcc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("app.db");
        rusqlite::Connection::open(&path).unwrap().execute_batch("create table t (a)").unwrap();
        assert!(!holds_own_sql(&path.to_string_lossy()));
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[18] = 255;
        bytes[19] = 255;
        std::fs::write(&path, bytes).unwrap();
        assert!(holds_own_sql(&path.to_string_lossy()));
        std::fs::remove_dir_all(&dir).unwrap();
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
