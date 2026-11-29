//! The errors a MySQL statement may raise, where it runs only the server's own code
//! ([`reylo_engine_core::errors`]): no trigger fires on a table it writes, and it calls only the
//! server's built-ins, itself and through a view it reads ([`crate::does`]). Its errors then name
//! only the keys, foreign keys, checks and NOT NULL columns of the tables it writes, which is what
//! the run time reads from a MySQL message (src/query-error.ts). A value that does not fit names its
//! column, which may be one the statement makes itself, so that column is never narrowed.

use reylo_engine_core::types::{Capabilities, StatementKind};
use crate::host::Host;
use reylo_engine_core::api::{Analysis, Scope};
use reylo_engine_core::errors::{Does, Errors};
use reylo_engine_core::fresh::Tables;
use reylo_engine_core::host::Lazy;
use serde_json::Value;

/// `{written}` and `{read}` are lists of string literals, the tables the statement writes and reads;
/// `{cascades}` whether a row it writes may change a key another table's foreign key refers to. One
/// row `('open', why)` for each trigger that may run, for each written table whose triggers the
/// session cannot see (it holds no TRIGGER privilege there, and `information_schema` shows a
/// table's triggers only to one that does), for each view that calls a stored function, each view
/// whose tables it cannot see and each view of a table of another schema, and one
/// `('name', code, field, name)` for each name an error may carry.
/// What a write reaches: the written tables, a view's tables, and, where `{cascades}`, the tables a
/// foreign key's action writes in turn.
pub(crate) const ERRORS_QUERY: &str = "with recursive w(t) as ( \
      select table_name from information_schema.tables where table_schema = database() and table_name in ({written}) \
      union select u.table_name from information_schema.view_table_usage u join w on u.view_name = w.t where u.view_schema = database() and u.table_schema = database() \
      union select r.table_name from information_schema.referential_constraints r join w on r.referenced_table_name = w.t \
        where r.constraint_schema = database() and {cascades} and (r.delete_rule in ('CASCADE', 'SET NULL', 'SET DEFAULT') or r.update_rule in ('CASCADE', 'SET NULL', 'SET DEFAULT'))), \
    r(t) as (select table_name from information_schema.tables where table_schema = database() and table_name in ({read}) \
      union select u.table_name from information_schema.view_table_usage u join r on u.view_name = r.t where u.view_schema = database() and u.table_schema = database()), \
    rel(t) as (select t from w union select t from r) \
    select 'open' as kind, 'trigger' as code, cast(g.trigger_name as char) as field, cast(null as char) as name from information_schema.triggers g join w on g.event_object_table = w.t where g.event_object_schema = database() \
    union all select 'open', 'view', cast(v.table_name as char), null from information_schema.view_routine_usage v join rel on v.table_name = rel.t where v.table_schema = database() \
    union all select 'open', 'hidden triggers', cast(w.t as char), null from w where not exists ( \
      select 1 from information_schema.user_privileges p where p.privilege_type = 'TRIGGER' and p.grantee = concat('''', substring_index(current_user(), '@', 1), '''@''', substring_index(current_user(), '@', -1), '''') \
      union all select 1 from information_schema.schema_privileges p where p.privilege_type = 'TRIGGER' and p.table_schema = database() and p.grantee = concat('''', substring_index(current_user(), '@', 1), '''@''', substring_index(current_user(), '@', -1), '''') \
      union all select 1 from information_schema.table_privileges p where p.privilege_type = 'TRIGGER' and p.table_schema = database() and p.table_name = w.t and p.grantee = concat('''', substring_index(current_user(), '@', 1), '''@''', substring_index(current_user(), '@', -1), '''')) \
    union all select 'open', 'hidden view', cast(r.t as char), null from r join information_schema.tables t on t.table_schema = database() and t.table_name = r.t \
      where t.table_type = 'VIEW' and not exists (select 1 from information_schema.view_table_usage u where u.view_schema = database() and u.view_name = r.t) \
    union all select 'open', 'view of another schema', cast(u.view_name as char), null from information_schema.view_table_usage u join rel on u.view_name = rel.t \
      where u.view_schema = database() and u.table_schema <> database() \
    union all select 'name', k.code, k.field, k.name from ( \
      select 'ER_DUP_ENTRY' as code, 'key' as field, cast(concat(s.table_name, '.', s.index_name) as char) as name from information_schema.statistics s join w on s.table_name = w.t where s.table_schema = database() and s.non_unique = 0 \
      union all select 'ER_DUP_ENTRY_WITH_KEY_NAME', 'key', cast(concat(s.table_name, '.', s.index_name) as char) from information_schema.statistics s join w on s.table_name = w.t where s.table_schema = database() and s.non_unique = 0 \
      union all select 'ER_NO_REFERENCED_ROW_2', 'constraint', cast(c.constraint_name as char) from information_schema.referential_constraints c join w on c.table_name = w.t where c.constraint_schema = database() \
      union all select 'ER_NO_REFERENCED_ROW_2', 'table', cast(c.table_name as char) from information_schema.referential_constraints c join w on c.table_name = w.t where c.constraint_schema = database() \
      union all select 'ER_ROW_IS_REFERENCED_2', 'constraint', cast(c.constraint_name as char) from information_schema.referential_constraints c join w on c.referenced_table_name = w.t where c.constraint_schema = database() and {cascades} \
      union all select 'ER_ROW_IS_REFERENCED_2', 'table', cast(c.table_name as char) from information_schema.referential_constraints c join w on c.referenced_table_name = w.t where c.constraint_schema = database() and {cascades} \
      union all select 'ER_CHECK_CONSTRAINT_VIOLATED', 'constraint', cast(c.constraint_name as char) from information_schema.table_constraints c join w on c.table_name = w.t where c.table_schema = database() and c.constraint_type = 'CHECK' \
      union all select n.code, 'column', cast(c.column_name as char) from information_schema.columns c join w on c.table_name = w.t \
        cross join (select 'ER_BAD_NULL_ERROR' as code union all select 'ER_NO_DEFAULT_FOR_FIELD') n where c.table_schema = database() and c.is_nullable = 'NO' \
    ) k";

/// A string literal every MySQL session reads as written: a quote doubled. A name with a backslash
/// is left out, since a session reads one by its mode, and so is one with a `?`, since a host writes
/// a value at each `?` of a catalog query ([`unwritable`]).
fn literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// Whether a name can't be written into a catalog query as a literal ([`literal`]).
pub(crate) fn unwritable(name: &str) -> bool {
    name.contains('\\') || name.contains('?')
}

pub(crate) fn list<'a>(names: impl Iterator<Item = &'a str>) -> String {
    let literals: Vec<String> = names.map(literal).collect();
    if literals.is_empty() { "null".to_string() } else { literals.join(", ") }
}

/// [`ERRORS_QUERY`] for a statement of `kind` that reads and writes `tables`, where a row it writes
/// may change a key a foreign key refers to as `cascades` says, or `None` where it is neither a
/// query nor a write (a CALL), or writes what the parse cannot name (a table of another schema), or,
/// `by_schema`, reads a table named by its schema, which the catalog's walk does not reach: a view
/// there may call a stored function.
fn request(kind: Option<StatementKind>, tables: &Tables, cascades: bool, by_schema: bool) -> Option<String> {
    let unqualified = |t: &String| t.rsplit('.').next().unwrap_or(t).to_string();
    let written: Vec<String> = tables.write.iter().map(unqualified).collect();
    let read: Vec<String> = tables.read.iter().map(unqualified).collect();
    if by_schema || (kind != Some(StatementKind::Select) && written.is_empty()) || written.iter().chain(&read).any(|t| unwritable(t)) {
        return None;
    }
    let query = ERRORS_QUERY
        .replace("{written}", &list(written.iter().map(String::as_str)))
        .replace("{read}", &list(read.iter().map(String::as_str)))
        .replace("{cascades}", if cascades && !written.is_empty() { "true" } else { "false" });
    Some(query)
}

/// Asks [`ERRORS_QUERY`] and [`VIEWS_QUERY`] in the statement's first round, beside its other needs,
/// since they wait on nothing but the parse: asked only once the analysis is done, they would take a
/// round of their own.
pub fn prefetch(kind: Option<StatementKind>, tables: &Tables, cascades: bool, by_schema: bool, host: &Host) {
    if let Some(query) = request(kind, tables, cascades, by_schema) {
        let _ = host.query(&query, Vec::new(), Scope::Statement);
        let _ = views(tables, host);
    }
}

/// The names each error the statement may raise can carry: `Some(None)` where it may run a trigger,
/// a stored function or a loadable one, or where [`request`] has no query to ask.
pub fn errors(analysis: &Analysis, host: &Host) -> Lazy<Option<Errors>> {
    let (Some(tables), Some(does)) = (&analysis.tables, &analysis.does) else { return Some(None) };
    if !does.unlisted.is_empty() {
        return Some(None);
    }
    // The analysis says it reads a table named by its schema as capabilities whose tables are unknown.
    let by_schema = analysis.capabilities.as_ref().is_some_and(Capabilities::tables_unknown);
    let Some(query) = request(analysis.kind, tables, does.cascades, by_schema) else { return Some(None) };
    // Asked together: each is one round's.
    let (rows, views) = (host.query(&query, Vec::new(), Scope::Statement), views(tables, host));
    let (Ok(rows), Some(views)) = (rows?, views?) else { return Some(None) };
    // A view that calls a function the engine does not list runs code it does not read.
    if views.iter().any(|view| !view.unlisted.is_empty()) {
        return Some(None);
    }
    Some(narrowed(&rows))
}

/// One row per view a read of, or a write through, `{named}` reaches, the tables of a view of another
/// schema among what it reaches: its definition as the server normalizes it, NULL where this
/// session may not read it or it is of another schema, which [`ERRORS_QUERY`] does not look into.
pub(crate) const VIEWS_QUERY: &str = "with recursive r(s, t) as ( \
      select table_schema, table_name from information_schema.tables where table_schema = database() and table_name in ({named}) \
      union select u.table_schema, u.table_name from information_schema.view_table_usage u join r on u.view_schema = r.s and u.view_name = r.t) \
    select case when v.table_schema = database() then cast(v.view_definition as char) end from r \
    join information_schema.views v on v.table_schema = r.s and v.table_name = r.t";

/// What each view the statement reads or writes through does, through the views it reads in turn
/// ([`VIEWS_QUERY`]): a view's WHERE runs for a write through it too, under WITH CHECK OPTION. Read
/// off its definition as the server normalizes it, which a session with the default `sql_mode`
/// reads as the server does: `Some(None)` where one is of another schema, or this session may not
/// read its definition, or the grammar refuses it, or the statement names a table by its schema or
/// by a name a catalog query can't hold.
pub(crate) fn views(tables: &Tables, host: &Host) -> Lazy<Option<Vec<Does>>> {
    let mut named: Vec<&str> = tables.read.iter().chain(&tables.write).map(String::as_str).collect();
    named.sort_unstable();
    named.dedup();
    if named.iter().any(|t| t.contains('.') || unwritable(t)) {
        return Some(None);
    }
    if named.is_empty() {
        return Some(Some(Vec::new()));
    }
    let Ok(rows) = host.query(&VIEWS_QUERY.replace("{named}", &list(named.into_iter())), Vec::new(), Scope::Statement)? else { return Some(None) };
    let read = |row: &Vec<Value>| {
        let definition = row.first().and_then(Value::as_str).filter(|d| !d.is_empty())?;
        Some(crate::does::read(definition, syntax::mysql::Options::default())?.does(Some(StatementKind::Select)))
    };
    Some(rows.iter().map(read).collect())
}

/// Whether the engine finds nothing in the statement that could write: a SELECT that runs only the
/// server's own code, as [`errors`] says, with no locking clause, no `INTO` and no variable
/// assigned, that calls none of the built-ins that leave state on the session or reach past it,
/// itself or through a view, and reads nothing of another schema by name.
pub fn read_only(analysis: &Analysis, host: &Host) -> Lazy<bool> {
    let (Some(tables), Some(does)) = (&analysis.tables, &analysis.does) else { return Some(false) };
    let quiet = |does: &Does| does.unlisted.is_empty() && !does.locks && !does.session && !does.external;
    if analysis.kind != Some(StatementKind::Select) || analysis.errors.is_none() || !quiet(does) {
        return Some(false);
    }
    Some(views(tables, host)?.is_some_and(|views| views.iter().all(quiet)))
}

/// What [`ERRORS_QUERY`]'s rows say: nothing where one opens the statement.
fn narrowed(rows: &[Vec<Value>]) -> Option<Errors> {
    let text = |row: &[Value], k: usize| row.get(k).and_then(Value::as_str).map(str::to_string);
    let mut errors = Errors::default();
    for row in rows {
        match text(row, 0).as_deref() {
            Some("name") => {
                if let (Some(code), Some(field), Some(name)) = (text(row, 1), text(row, 2), text(row, 3)) {
                    errors.add(&code, &field, &name);
                }
            }
            _ => return None,
        }
    }
    Some(errors)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_error_is_never_narrowed() {
        let tables = Tables { write: vec!["events".to_string()], ..Default::default() };
        let query = request(Some(StatementKind::Insert), &tables, false, false).unwrap();
        for code in ["ER_WARN_DATA_OUT_OF_RANGE", "WARN_DATA_TRUNCATED", "ER_TRUNCATED_WRONG_VALUE", "ER_TRUNCATED_WRONG_VALUE_FOR_FIELD", "ER_DATA_TOO_LONG"] {
            assert!(!query.contains(code), "{code}");
        }
    }

    #[test]
    fn a_statement_that_reads_a_table_named_by_its_schema_is_not_narrowed() {
        let tables = Tables { read: vec!["users".to_string()], ..Default::default() };
        assert!(request(Some(StatementKind::Select), &tables, true, true).is_none());
        assert!(request(Some(StatementKind::Select), &tables, true, false).is_some());
    }
}
