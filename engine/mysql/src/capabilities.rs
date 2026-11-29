//! What running a MySQL statement may do ([`Capabilities`]), an upper bound: the tables of the
//! session's database it reaches, through views and foreign keys' actions as its errors are read
//! ([`crate::errors`]), and what its kind and the server's functions it calls do beyond their rows.
//! A trigger or a stored function, whose code the engine does not read, may touch any table, and a
//! statement that sets one off has its tables unknown.

use crate::errors::list;
use crate::host::Host;
use reylo_engine_core::api::{Analysis, Scope};
use reylo_engine_core::dialect::Dialect;
use reylo_engine_core::host::Lazy;
use reylo_engine_core::lex;
use reylo_engine_core::types::{Access, Capabilities, StatementKind};
use serde_json::Value;

/// `{written}` and `{read}` are lists of string literals, the tables of the session's database the
/// statement writes and reads; `{cascades}` whether a row it writes may change a key another
/// table's foreign key refers to. One row `(name, access)` for each table it reaches, qualified by
/// its database, with the most it may do to its rows (2 writes, 1 locks, 0 reads). A write reaches
/// the written tables, a view's tables, and, where `{cascades}`, the tables a foreign key's action
/// writes in turn; it locks the rows a foreign key checks, in the table the key refers to and,
/// where `{cascades}`, in the tables that refer to it. A read reaches the read tables and a view's.
const TABLES_QUERY: &str = "with recursive w(t) as ( \
      select table_name from information_schema.tables where table_schema = database() and table_name in ({written}) \
      union select u.table_name from information_schema.view_table_usage u join w on u.view_name = w.t where u.view_schema = database() and u.table_schema = database() \
      union select r.table_name from information_schema.referential_constraints r join w on r.referenced_table_name = w.t \
        where r.constraint_schema = database() and {cascades} and (r.delete_rule in ('CASCADE', 'SET NULL', 'SET DEFAULT') or r.update_rule in ('CASCADE', 'SET NULL', 'SET DEFAULT'))), \
    r(t) as (select table_name from information_schema.tables where table_schema = database() and table_name in ({read}) \
      union select u.table_name from information_schema.view_table_usage u join r on u.view_name = r.t where u.view_schema = database() and u.table_schema = database()), \
    reached(t, access) as ( \
      select t, 2 from w \
      union all select c.referenced_table_name, 1 from information_schema.referential_constraints c join w on c.table_name = w.t where c.constraint_schema = database() \
      union all select c.table_name, 1 from information_schema.referential_constraints c join w on c.referenced_table_name = w.t where c.constraint_schema = database() and {cascades} \
      union all select t, 0 from r) \
    select cast(concat(database(), '.', t) as char), max(access) from reached group by t";

/// What the statement may do, or `None` where the engine says nothing: a statement it could not
/// analyze. A command's the analysis read off its tree ([`command`]).
pub fn capabilities(analysis: &Analysis, host: &Host) -> Lazy<Option<Capabilities>> {
    if !analysis.diagnostics.is_empty() {
        return Some(None);
    }
    // A table named by its schema, which the catalog's walk does not reach.
    if analysis.capabilities.as_ref().is_some_and(Capabilities::tables_unknown) {
        return Some(analysis.capabilities.clone());
    }
    match analysis.kind {
        Some(StatementKind::Select | StatementKind::Insert | StatementKind::Update | StatementKind::Delete) => {
            let mut capabilities = Capabilities::default();
            reached(analysis, host, &mut capabilities)?;
            Some(Some(capabilities))
        }
        _ => Some(analysis.capabilities.clone()),
    }
}

/// What a query or a write reaches.
fn reached(analysis: &Analysis, host: &Host, capabilities: &mut Capabilities) -> Lazy<()> {
    // A trigger, a stored function or a loadable one runs, which the errors' reading found, or the
    // statement names a table of another database, which it does not read, or the engine could not
    // read what the statement does off its parse.
    let (Some(tables), Some(does)) = (analysis.tables.as_ref().filter(|_| analysis.errors.is_some()), &analysis.does) else {
        unread(capabilities);
        return Some(());
    };
    if tables.read.iter().chain(&tables.write).any(|t| t.contains('.') || crate::errors::unwritable(t)) {
        unread(capabilities);
        return Some(());
    }
    let cascades = !tables.write.is_empty() && does.cascades;
    let query = TABLES_QUERY
        .replace("{written}", &list(tables.write.iter().map(String::as_str)))
        .replace("{read}", &list(tables.read.iter().map(String::as_str)))
        .replace("{cascades}", if cascades { "true" } else { "false" });
    // Asked together: each is one round's.
    let (rows, views) = (host.query(&query, Vec::new(), Scope::Statement), crate::errors::views(tables, host));
    let (Ok(rows), Some(views)) = (rows?, views?) else {
        unread(capabilities);
        return Some(());
    };
    // A locking read (`FOR UPDATE`, `FOR SHARE`, `LOCK IN SHARE MODE`) locks the rows it reads, and
    // so does a write under REPEATABLE READ, InnoDB's default, of the rows its SELECT or subquery reads.
    let locks = analysis.kind != Some(StatementKind::Select) || does.locks || views.iter().any(|view| view.locks);
    for row in &rows {
        let Some(name) = row.first().and_then(Value::as_str) else { continue };
        let access = match row.get(1).and_then(|v| v.as_i64().or_else(|| v.as_str()?.parse().ok())) {
            Some(2) => Access::Write,
            Some(1) => Access::Readlock,
            _ if locks => Access::Readlock,
            _ => Access::Read,
        };
        capabilities.touch(name, access);
    }
    // A view calls the server's functions too, and one that calls code the engine does not read
    // runs it.
    if views.iter().any(|view| !view.unlisted.is_empty()) {
        unread(capabilities);
        return Some(());
    }
    // A variable it sets, a named lock; a file it writes or reads, a setting of the server's.
    capabilities.session = does.session || views.iter().any(|view| view.session);
    capabilities.external = does.external || views.iter().any(|view| view.external);
    Some(())
}

/// What a statement that is no query or write does, by its first keywords, and where they leave it
/// open, its tree as a session of `opts` reads it ([`crate::does`]).
pub(crate) fn command(sql: &str, opts: syntax::mysql::Options) -> Capabilities {
    let mut capabilities = Capabilities::default();
    let lexed = lex::lex(sql, Dialect::Mysql).ok();
    let word = lexed.as_ref().map(|l| lex::first_word(sql, l, Dialect::Mysql)).unwrap_or_default();
    match word.as_str() {
        "start" | "begin" | "commit" | "rollback" | "savepoint" | "release" | "xa" => capabilities.transaction = true,
        // Each target with every flag it implies; a form the engine does not read, or a value
        // worked out by a subquery or a call of code it does not read, runs what it does not read.
        "set" => match crate::does::set_command(sql, opts) {
            Some(set) => capabilities = set,
            None => {
                unread(&mut capabilities);
                capabilities.transaction = true;
            }
        },
        "use" | "prepare" | "deallocate" => capabilities.session = true,
        // What the server shows of its catalog and state, and a plan: no table's rows, but what a
        // WHERE of a SHOW reads and calls, and what the optimizer may evaluate of the statement's
        // own calls. With ANALYZE, the statement runs.
        "show" => shown(sql, opts, true, &mut capabilities),
        "help" => {}
        "explain" | "describe" | "desc" if !crate::does::explain_runs(sql, opts) => shown(sql, opts, false, &mut capabilities),
        // LOCK TABLES commits the open transaction, and the session holds the locks.
        "lock" | "unlock" => {
            capabilities.unknown_tables();
            capabilities.transaction = true;
            capabilities.session = true;
        }
        // DDL commits the open transaction, and may rewrite a table's rows.
        "create" | "alter" | "drop" | "rename" | "truncate" | "grant" | "revoke" | "analyze" | "optimize" | "repair" | "check" | "checksum" | "install" | "uninstall" => {
            capabilities.ddl = true;
            capabilities.transaction = true;
            capabilities.unknown_tables();
            // A temporary table is the session's.
            capabilities.session = crate::does::temporary(sql, opts);
        }
        // FLUSH and RESET commit the open transaction too.
        "flush" | "reset" => {
            capabilities.external = true;
            capabilities.transaction = true;
        }
        "kill" | "shutdown" | "restart" | "purge" | "change" | "binlog" | "clone" => capabilities.external = true,
        // A procedure, a prepared statement, LOAD DATA and EXPLAIN ANALYZE run what the engine does not read; a procedure may commit.
        _ => {
            unread(&mut capabilities);
            capabilities.transaction = true;
            if word == "load" {
                capabilities.external = true;
            }
        }
    }
    capabilities
}

/// What a SHOW or a plan runs of the calls it holds ([`crate::does`]): the flags of the server's
/// built-ins, and code the engine does not read for any other call or where it does not read the
/// statement; with `reads`, a subquery reads tables it does not name.
fn shown(sql: &str, opts: syntax::mysql::Options, reads: bool, capabilities: &mut Capabilities) {
    match crate::does::read(sql, opts) {
        Some(read) if read.unlisted.is_empty() => {
            capabilities.session = read.session;
            capabilities.external = read.external;
            if reads && read.subquery {
                capabilities.unknown_tables();
            }
        }
        _ => unread(capabilities),
    }
}

/// What a statement that reads a table named by its schema may do, as far as the engine says: any
/// table, since the catalog's walk keeps to the session's database.
pub fn by_schema() -> Capabilities {
    let mut capabilities = Capabilities::default();
    unread(&mut capabilities);
    capabilities
}

/// Code the engine does not read, which may touch any table, change what the database defines or
/// the session, and reach past it.
fn unread(capabilities: &mut Capabilities) {
    capabilities.unknown_tables();
    capabilities.ddl = true;
    capabilities.session = true;
    capabilities.external = true;
}
