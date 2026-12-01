//! The locks a Postgres migration holds on tables that already have rows. A statement that checks
//! every row, builds an index or copies a table while it holds a lock that blocks writes stops the
//! app's writes to that table for as long as it runs, which on a large table is an outage. Most such
//! changes have a shape that doesn't: a constraint added `not valid` and validated in a later
//! transaction (validation blocks no writes), a `not null` proven by a validated check first, an
//! index built `concurrently` in a file of its own. An index the plan replaces is dropped only once
//! its replacement is built, in one transaction with what takes the new one in its place, so that
//! the table is never without it. `lock_safe` writes a plan in those shapes, as several files;
//! `run_watched` runs a file on a shadow and says which of its statements still hold such a lock,
//! reading the parse tree for the scans and the tables' storage for the rewrites, so that whether a
//! statement copies a table is Postgres's own answer, not a list of rules.

use crate::commands::{run, Migration};
use crate::db::Db;
use crate::diff::postgres::quote_ident;
use crate::diff::Plan;
use crate::{Dialect, Error};
use syntax::postgres::protobuf::{node::Node as N, AlterTableType as At, ConstrType, ObjectType, RangeVar};
use std::collections::{BTreeMap, BTreeSet};

/// What a plan finds in the database it changes, for `lock_safe`.
#[derive(Clone, Debug, Default)]
pub struct Existing {
    /// Each plain table and materialized view (not a partitioned table, where neither `not valid`
    /// foreign keys nor concurrent index builds are taken on every supported version), under the
    /// name a statement on the search path writes it with and under its qualified name, to its
    /// qualified name.
    pub tables: BTreeMap<String, String>,
    /// Each index of those, under both names.
    pub indexes: BTreeMap<String, Index>,
    /// The name of every relation, as the server stores it: a temporary name is one none holds.
    pub names: BTreeSet<String>,
    /// Every table, partitioned ones too, under both names, to its qualified name.
    pub relations: BTreeMap<String, String>,
    /// Each foreign key, by its table's qualified name and its own.
    pub foreign_keys: BTreeMap<(String, String), ForeignKey>,
}

/// A foreign key of a table that has rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForeignKey {
    /// The qualified name of the table it references.
    pub referenced: String,
    /// Its columns, and the ones it references, as the server stores their names.
    pub columns: Vec<String>,
    pub referenced_columns: Vec<String>,
}

/// An index of a table that has rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Index {
    /// Its table's qualified name.
    pub table: String,
    /// Its name, as the server stores it.
    pub name: String,
    /// The kind of constraint it is the index of: `p`, `u` or `x`, or a space for none.
    pub key: char,
}

/// What waits for a table's last build, each a statement of the plan.
#[derive(Default)]
struct Waits {
    /// The foreign keys on a key it drops.
    keys: Vec<usize>,
    /// The drops of its indexes and keys.
    drops: Vec<usize>,
    /// What names an index whose finish waits.
    named: Vec<usize>,
    /// The foreign keys added back.
    back: Vec<usize>,
}

impl Existing {
    /// The tables named, each under that name alone, with no index.
    pub fn of(tables: &[&str]) -> Existing {
        let tables: BTreeMap<String, String> = tables.iter().map(|t| (t.to_string(), t.to_string())).collect();
        Existing { names: tables.keys().map(|t| crate::sql::last_written(t)).collect(), relations: tables.clone(), tables, ..Existing::default() }
    }

    /// With a foreign key named `name` from `table`'s `columns` to `referenced`'s `to`.
    pub fn with_foreign_key(mut self, table: &str, name: &str, columns: &[&str], referenced: &str, to: &[&str]) -> Existing {
        let names = |c: &[&str]| c.iter().map(|c| c.to_string()).collect();
        self.foreign_keys.insert((table.to_string(), name.to_string()), ForeignKey { referenced: referenced.to_string(), columns: names(columns), referenced_columns: names(to) });
        self
    }

    /// With an index named `index` (as a statement names it) on `table`, of a constraint of the
    /// kind `key` (`p`, `u` or `x`) or a space for none.
    pub fn with_index(mut self, index: &str, table: &str, key: char) -> Existing {
        let name = crate::sql::last_written(index);
        self.indexes.insert(index.to_string(), Index { table: table.to_string(), name: name.clone(), key });
        self.names.insert(name);
        self
    }
}

/// The tables and materialized views of `db`, their indexes, and every relation's name.
pub async fn existing(db: &mut Db) -> Result<Existing, Error> {
    const OWN: &str = r"n.nspname not in ('pg_catalog', 'information_schema') and n.nspname not like 'pg\_%'";
    let tables = db
        .rows(&format!(
            "select c.oid::regclass::text as shown, format('%I.%I', n.nspname, c.relname) as qualified
            from pg_class c join pg_namespace n on n.oid = c.relnamespace
            where c.relkind in ('r', 'm') and {OWN}"
        ))
        .await?;
    let indexes = db
        .rows(&format!(
            "select i.indexrelid::regclass::text as shown, format('%I.%I', n.nspname, c.relname) as qualified, c.relname as stored, format('%I.%I', tn.nspname, t.relname) as table_name,
              coalesce((select co.contype::text from pg_constraint co where co.conindid = i.indexrelid and co.conrelid = i.indrelid and co.contype in ('p', 'u', 'x')), ' ') as key
            from pg_index i join pg_class c on c.oid = i.indexrelid join pg_namespace n on n.oid = c.relnamespace
              join pg_class t on t.oid = i.indrelid join pg_namespace tn on tn.oid = t.relnamespace
            where t.relkind in ('r', 'm') and {OWN}"
        ))
        .await?;
    let names = db.rows(&format!("select c.relname as stored, c.oid::regclass::text as shown, format('%I.%I', n.nspname, c.relname) as qualified, c.relkind in ('r', 'm', 'p') as table from pg_class c join pg_namespace n on n.oid = c.relnamespace where {OWN}")).await?;
    let foreign_keys = db
        .rows(&format!(
            "select format('%I.%I', n.nspname, c.relname) as table_name, co.conname as name, format('%I.%I', rn.nspname, r.relname) as referenced,
              (select string_agg(a.attname, chr(31) order by k.n) from unnest(co.conkey) with ordinality k(num, n) join pg_attribute a on a.attrelid = co.conrelid and a.attnum = k.num) as columns,
              (select string_agg(a.attname, chr(31) order by k.n) from unnest(co.confkey) with ordinality k(num, n) join pg_attribute a on a.attrelid = co.confrelid and a.attnum = k.num) as referenced_columns
            from pg_constraint co join pg_class c on c.oid = co.conrelid join pg_namespace n on n.oid = c.relnamespace
              join pg_class r on r.oid = co.confrelid join pg_namespace rn on rn.oid = r.relnamespace
            where co.contype = 'f' and co.conparentid = 0 and {OWN}"
        ))
        .await?;
    let mut out = Existing { names: names.iter().map(|r| r.text("stored").to_string()).collect(), ..Existing::default() };
    for r in names.iter().filter(|r| r.flag("table")) {
        for name in [r.text("shown"), r.text("qualified")] {
            out.relations.insert(name.to_string(), r.text("qualified").to_string());
        }
    }
    let split = |list: &str| list.split('\u{1f}').filter(|c| !c.is_empty()).map(String::from).collect();
    out.foreign_keys = foreign_keys
        .iter()
        .map(|r| ((r.text("table_name").to_string(), r.text("name").to_string()), ForeignKey { referenced: r.text("referenced").to_string(), columns: split(r.text("columns")), referenced_columns: split(r.text("referenced_columns")) }))
        .collect();
    for r in &tables {
        for name in [r.text("shown"), r.text("qualified")] {
            out.tables.insert(name.to_string(), r.text("qualified").to_string());
        }
    }
    for r in &indexes {
        for name in [r.text("shown"), r.text("qualified")] {
            out.indexes.insert(name.to_string(), Index { table: r.text("table_name").to_string(), name: r.text("stored").to_string(), key: r.text("key").chars().next().unwrap_or(' ') });
        }
    }
    Ok(out)
}

/// A relation as a statement names it: `users`, `billing.invoices`, each part quoted as needed.
fn named(r: &RangeVar) -> String {
    if r.schemaname.is_empty() {
        quote_ident(&r.relname)
    } else {
        format!("{}.{}", quote_ident(&r.schemaname), quote_ident(&r.relname))
    }
}

/// A name a list of parts makes (`drop index billing.invoices_due`), each quoted as needed.
fn named_parts(parts: &[syntax::postgres::protobuf::Node]) -> Option<String> {
    let parts: Option<Vec<String>> = parts
        .iter()
        .map(|p| match &p.node {
            Some(N::String(s)) => Some(quote_ident(&s.sval)),
            _ => None,
        })
        .collect();
    parts.filter(|p| !p.is_empty()).map(|p| p.join("."))
}

/// The one statement `sql` holds, parsed.
fn parsed(sql: &str) -> Option<N> {
    let result = syntax::postgres::parse(sql, 0).ok()?;
    let [raw] = result.protobuf.stmts.as_slice() else { return None };
    raw.stmt.as_ref()?.node.clone()
}

/// The columns of a constraint's key, where each is a plain column.
fn key_columns(keys: &[syntax::postgres::protobuf::Node]) -> Option<Vec<String>> {
    keys.iter()
        .map(|k| match &k.node {
            Some(N::String(s)) => Some(quote_ident(&s.sval)),
            _ => None,
        })
        .collect()
}

/// The name of the check that proves a column holds no null before `set not null` reads it: the
/// column's, cut where a name would pass Postgres's 63 bytes.
fn not_null_check(column: &str) -> String {
    const SUFFIX: &str = "_not_null";
    format!("{}{SUFFIX}", cut(column, 63 - SUFFIX.len()))
}

/// `name` cut to at most `bytes` bytes, on a character's boundary.
fn cut(name: &str, bytes: usize) -> &str {
    let mut end = name.len().min(bytes);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    &name[..end]
}

/// Whether a boolean option is on: written bare (`concurrently`), or with a value Postgres reads as
/// true (`true`, `on`, `1`, `yes`), never `false`, `off` or `0`.
fn option_on(d: &syntax::postgres::protobuf::DefElem) -> bool {
    match d.arg.as_ref().and_then(|a| a.node.as_ref()) {
        None => true,
        Some(N::Boolean(b)) => b.boolval,
        Some(N::Integer(i)) => i.ival != 0,
        Some(N::String(s)) => matches!(s.sval.to_ascii_lowercase().as_str(), "true" | "on" | "yes" | "1" | "t" | "y"),
        _ => false,
    }
}

/// Whether a parse tree's enum field holds `value`.
fn is<T: Into<i32>>(field: i32, value: T) -> bool {
    field == value.into()
}

/// The columns, as (table as the statement names it, column), that a statement of `plan` needs not
/// null when it runs: one given an identity, and the key of a primary key added to a table. Their
/// `set not null` can't wait for the last file.
fn needs_not_null(trees: &[Option<N>]) -> BTreeSet<(String, String)> {
    let mut out = BTreeSet::new();
    for tree in trees {
        let Some(N::AlterTableStmt(a)) = tree else { continue };
        let Some(rel) = a.relation.as_ref().map(named) else { continue };
        for cmd in &a.cmds {
            let Some(N::AlterTableCmd(cmd)) = &cmd.node else { continue };
            if is(cmd.subtype, At::AtAddIdentity) {
                out.insert((rel.clone(), cmd.name.clone()));
            } else if is(cmd.subtype, At::AtAddInherit) {
                // A table that takes a parent must have its not nulls already: every column of it.
                out.insert((rel.clone(), "*".to_string()));
            } else if is(cmd.subtype, At::AtAttachPartition) {
                if let Some(N::PartitionCmd(p)) = cmd.def.as_ref().and_then(|d| d.node.as_ref()) {
                    if let Some(part) = p.name.as_ref() {
                        out.insert((named(part), "*".to_string()));
                    }
                }
            } else if is(cmd.subtype, At::AtAddConstraint) {
                if let Some(N::Constraint(c)) = cmd.def.as_ref().and_then(|d| d.node.as_ref()) {
                    if is(c.contype, ConstrType::ConstrPrimary) {
                        out.extend(c.keys.iter().filter_map(|k| match &k.node {
                            Some(N::String(s)) => Some((rel.clone(), s.sval.clone())),
                            _ => None,
                        }));
                    }
                }
            }
        }
    }
    out
}

/// What one statement of a plan becomes in the lock-safe shape. A table's columns a later statement
/// needs not null are `(table, column)`, or `(table, "*")` for every column of a table that joins a
/// parent, which must have its not nulls as it joins.
enum Shape {
    /// Kept as it is, in the file being written.
    Kept,
    /// In the file being written; then, in the last file, a validation (a scan that blocks no
    /// writes) and what finishes the change once every validation has run (`set not null`, which
    /// holds a lock that blocks reads and writes until the file commits).
    Later(String, String, Vec<String>),
    /// An index built concurrently in a file of its own, then what takes it as the plan's in the
    /// file after.
    Built(Build),
}

/// An index the plan builds on a table that has rows.
struct Build {
    /// The table, by its qualified name.
    table: String,
    /// The index's name, as the server stores it: the constraint's, for a key.
    name: String,
    what: Built,
}

enum Built {
    /// `create index`, as the plan writes it, and the schema its table is named in (`billing.`).
    Index { statement: String, schema: String },
    /// A unique constraint or a primary key: its index, then the constraint added over it.
    Key { rel: String, primary: bool, columns: Vec<String>, including: Vec<String>, nulls_not_distinct: bool },
}

/// `create [unique] index [if not exists] <name> on`, its name apart. Spacing is ASCII's, as
/// Postgres reads it: a U+3000 or a U+00A0 is part of a name there.
static NAMED: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    let pattern = r#"(?is)^(\s*create\s+(?:unique\s+)?index)((?:\s|/\*.*?\*/)+(?:if\s+not\s+exists(?:\s|/\*.*?\*/)+)?)("(?:[^"]|"")+"|[^ \t\n\r\x0B\x0C"(/]+)((?:\s|/\*.*?\*/)+on\s)"#;
    regex::Regex::new(&pattern.replace("\\s", r"[ \t\n\r\x0B\x0C]")).expect("a valid pattern")
});

/// A name as the server stores it: unquoted, its ASCII letters folded to lower case.
fn stored(name: &str) -> String {
    match name.strip_prefix('"').and_then(|n| n.strip_suffix('"')) {
        Some(inner) => inner.replace("\"\"", "\""),
        None => name.to_ascii_lowercase(),
    }
}

impl Build {
    /// Whether it is a primary key's.
    fn primary(&self) -> bool {
        matches!(self.what, Built::Key { primary: true, .. })
    }

    /// Whether it can be built under another name than its own.
    fn renamable(&self) -> bool {
        match &self.what {
            Built::Index { statement, .. } => NAMED.captures(statement).is_some_and(|c| stored(&c[3]) == self.name),
            Built::Key { .. } => true,
        }
    }

    /// The statement that builds it concurrently, under the name `under`.
    fn create(&self, under: &str) -> String {
        match &self.what {
            Built::Index { statement, .. } => {
                let statement = statement.trim_end();
                match NAMED.captures(statement).filter(|_| under != self.name) {
                    Some(c) => format!("{} concurrently{}{}{}{}", &c[1], &c[2], quote_ident(under), &c[4], &statement[c.get(0).map_or(0, |m| m.end())..]),
                    // Under its own name, the statement as the plan writes it.
                    None => {
                        static CREATE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)^(\s*create\s+(?:unique\s+)?index)\b").expect("a valid pattern"));
                        CREATE.replace(statement, "$1 concurrently").into_owned()
                    }
                }
            }
            Built::Key { rel, columns, including, nulls_not_distinct, .. } => {
                let include = if including.is_empty() { String::new() } else { format!(" include ({})", including.join(", ")) };
                format!("create unique index concurrently {} on {rel} ({}){include}{}", quote_ident(under), columns.join(", "), if *nulls_not_distinct { " nulls not distinct" } else { "" })
            }
        }
    }

    /// What takes the index built under `under` as the plan's: the constraint added over it, which
    /// takes the constraint's name, or the index renamed to its own.
    fn finish(&self, under: &str) -> Vec<String> {
        match &self.what {
            Built::Index { schema, .. } if under != self.name => vec![format!("alter index {schema}{} rename to {}", quote_ident(under), quote_ident(&self.name))],
            Built::Index { .. } => vec![],
            Built::Key { rel, primary, .. } => {
                vec![format!("alter table {rel} add constraint {} {} using index {}", quote_ident(&self.name), if *primary { "primary key" } else { "unique" }, quote_ident(under))]
            }
        }
    }
}

/// `statement` (whose parse tree is `tree`) in the shape that holds no lock that blocks writes to a
/// table in `tables` while it reads every row.
fn shape(statement: &str, tree: Option<&N>, tables: &BTreeMap<String, String>, needs_not_null: &BTreeSet<(String, String)>) -> Shape {
    let kept = || Shape::Kept;
    let Some(node) = tree else { return kept() };
    match node {
        N::AlterTableStmt(a) => {
            let Some(rel) = a.relation.as_ref().map(named) else { return kept() };
            let Some(table) = tables.get(&rel) else { return kept() };
            let [cmd] = a.cmds.as_slice() else { return kept() };
            let Some(N::AlterTableCmd(cmd)) = &cmd.node else { return kept() };
            if is(cmd.subtype, At::AtAddConstraint) {
                let Some(N::Constraint(c)) = cmd.def.as_ref().and_then(|d| d.node.as_ref()) else { return kept() };
                if c.conname.is_empty() || c.skip_validation {
                    return kept();
                }
                // Added without reading a row, then validated later, which blocks no writes.
                if is(c.contype, ConstrType::ConstrCheck) || is(c.contype, ConstrType::ConstrForeign) {
                    return Shape::Later(format!("{} not valid", statement.trim_end()), format!("alter table {rel} validate constraint {}", quote_ident(&c.conname)), vec![]);
                }
                // Its index built concurrently, then taken as the constraint's: an index takes no
                // other storage parameters or tablespace in that place. Not a deferrable key's, whose
                // index would check each row at once until the key takes it, refusing writes its
                // deferral lets through.
                let plain = c.options.is_empty() && c.indexname.is_empty() && c.indexspace.is_empty() && c.access_method.is_empty() && !c.without_overlaps && c.where_clause.is_none() && !c.deferrable && !c.initdeferred;
                let primary = is(c.contype, ConstrType::ConstrPrimary);
                if (is(c.contype, ConstrType::ConstrUnique) || primary) && plain {
                    let (Some(columns), Some(including)) = (key_columns(&c.keys), key_columns(&c.including)) else { return kept() };
                    return Shape::Built(Build { table: table.clone(), name: c.conname.clone(), what: Built::Key { rel, primary, columns, including, nulls_not_distinct: c.nulls_not_distinct } });
                }
                return kept();
            }
            // A validated check that the column is not null lets `set not null` skip its scan.
            // Unless a later statement needs the column not null, which an identity and a primary
            // key do: then it stays where it is, and the lint says what it holds.
            if is(cmd.subtype, At::AtSetNotNull) && !cmd.name.is_empty() && !needs_not_null.contains(&(rel.clone(), cmd.name.clone())) && !needs_not_null.contains(&(rel.clone(), "*".to_string())) {
                let column = quote_ident(&cmd.name);
                let check = quote_ident(&not_null_check(&cmd.name));
                return Shape::Later(
                    format!("alter table {rel} add constraint {check} check ({column} is not null) not valid"),
                    format!("alter table {rel} validate constraint {check}"),
                    vec![statement.trim_end().to_string(), format!("alter table {rel} drop constraint {check}")],
                );
            }
            kept()
        }
        N::IndexStmt(i) if !i.concurrent => {
            let Some(relation) = i.relation.as_ref() else { return kept() };
            let Some(table) = tables.get(&named(relation)) else { return kept() };
            static CREATE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)^\s*create\s+(?:unique\s+)?index\b").expect("a valid pattern"));
            if !CREATE.is_match(statement) {
                return kept();
            }
            let schema = if relation.schemaname.is_empty() { String::new() } else { format!("{}.", quote_ident(&relation.schemaname)) };
            Shape::Built(Build { table: table.clone(), name: i.idxname.clone(), what: Built::Index { statement: statement.to_string(), schema } })
        }
        _ => kept(),
    }
}

/// The index a statement drops on a table in `tables`: `drop index`, or a constraint dropped whose
/// index is named for it (a unique constraint, a primary key or an exclusion constraint).
fn dropped_index(tree: Option<&N>, existing: &Existing, tables: &BTreeMap<String, String>) -> Option<Index> {
    match tree? {
        N::DropStmt(d) if is(d.remove_type, ObjectType::ObjectIndex) && !d.concurrent => {
            let [object] = d.objects.as_slice() else { return None };
            let Some(N::List(parts)) = &object.node else { return None };
            let index = existing.indexes.get(&named_parts(&parts.items)?)?;
            tables.values().any(|t| *t == index.table).then(|| index.clone())
        }
        N::AlterTableStmt(a) => {
            let table = tables.get(&named(a.relation.as_ref()?))?;
            let [cmd] = a.cmds.as_slice() else { return None };
            let Some(N::AlterTableCmd(cmd)) = &cmd.node else { return None };
            if !is(cmd.subtype, At::AtDropConstraint) {
                return None;
            }
            existing.indexes.values().find(|i| i.table == *table && i.name == cmd.name && i.key != ' ').cloned()
        }
        _ => None,
    }
}

/// The foreign key a statement drops, on a table of any kind, as (its table, its name, the table it
/// references), and the statements after it that add it again, under whatever name: a foreign key
/// from the same columns to the same columns of the same table.
fn dropped_foreign_key(trees: &[Option<N>], k: usize, existing: &Existing) -> Option<(String, String, String, Vec<usize>)> {
    let Some(N::AlterTableStmt(a)) = trees[k].as_ref() else { return None };
    let table = existing.relations.get(&named(a.relation.as_ref()?))?;
    let [cmd] = a.cmds.as_slice() else { return None };
    let Some(N::AlterTableCmd(cmd)) = &cmd.node else { return None };
    if !is(cmd.subtype, At::AtDropConstraint) {
        return None;
    }
    let key = existing.foreign_keys.get(&(table.clone(), cmd.name.clone()))?;
    let referenced = &key.referenced;
    let names = |list: &[syntax::postgres::protobuf::Node]| -> Vec<String> { list.iter().filter_map(|n| if let Some(N::String(s)) = &n.node { Some(s.sval.clone()) } else { None }).collect() };
    let adds = trees
        .iter()
        .enumerate()
        .skip(k + 1)
        .filter_map(|(m, tree)| {
            let Some(N::AlterTableStmt(b)) = tree else { return None };
            (existing.relations.get(&named(b.relation.as_ref()?)) == Some(table)).then_some(())?;
            let [added] = b.cmds.as_slice() else { return None };
            let Some(N::AlterTableCmd(added)) = &added.node else { return None };
            let Some(N::Constraint(c)) = added.def.as_ref().and_then(|d| d.node.as_ref()) else { return None };
            // The same pairs of columns, in whatever order.
            let pairs = |from: Vec<String>, to: Vec<String>| -> Option<Vec<(String, String)>> {
                (from.len() == to.len() && !from.is_empty()).then(|| {
                    let mut pairs: Vec<(String, String)> = from.into_iter().zip(to).collect();
                    pairs.sort();
                    pairs
                })
            };
            let same = pairs(names(&c.fk_attrs), names(&c.pk_attrs)).is_some_and(|p| Some(p) == pairs(key.columns.clone(), key.referenced_columns.clone()));
            (is(added.subtype, At::AtAddConstraint) && is(c.contype, ConstrType::ConstrForeign) && existing.relations.get(&named(c.pktable.as_ref()?)) == Some(referenced) && same).then_some(m)
        })
        .collect();
    Some((table.clone(), cmd.name.clone(), referenced.clone(), adds))
}

/// Whether a statement does something to `table` that its index or constraint `name`, kept a while
/// longer, would change: drops or retypes a column, rewrites the table, moves, renames or drops it,
/// or renames `name` or another constraint to it. A column renamed takes its indexes with it.
fn disturbs(tree: Option<&N>, table: &str, name: &str, tables: &BTreeMap<String, String>) -> bool {
    let names = |r: Option<&RangeVar>| r.and_then(|r| tables.get(&named(r))).is_some_and(|t| t == table);
    match tree {
        Some(N::AlterTableStmt(a)) if names(a.relation.as_ref()) => a.cmds.iter().any(|cmd| {
            let Some(N::AlterTableCmd(cmd)) = &cmd.node else { return true };
            // Clustered on, or the replica identity: another index is no change to this one.
            if is(cmd.subtype, At::AtClusterOn) {
                return cmd.name == name;
            }
            if let Some(N::ReplicaIdentityStmt(r)) = cmd.def.as_ref().and_then(|d| d.node.as_ref()) {
                return r.name == name;
            }
            ![
                At::AtDropCluster,
                At::AtAlterConstraint,
                At::AtAddColumn,
                At::AtColumnDefault,
                At::AtDropNotNull,
                At::AtSetNotNull,
                At::AtSetStatistics,
                At::AtSetOptions,
                At::AtResetOptions,
                At::AtSetStorage,
                At::AtSetCompression,
                At::AtAddConstraint,
                At::AtValidateConstraint,
                At::AtDropConstraint,
                At::AtChangeOwner,
                At::AtSetRelOptions,
                At::AtResetRelOptions,
                At::AtEnableTrig,
                At::AtEnableAlwaysTrig,
                At::AtEnableReplicaTrig,
                At::AtDisableTrig,
                At::AtEnableRowSecurity,
                At::AtDisableRowSecurity,
                At::AtForceRowSecurity,
                At::AtNoForceRowSecurity,
                At::AtAddIdentity,
                At::AtSetIdentity,
                At::AtDropIdentity,
            ]
            .into_iter()
            .any(|ok| is(cmd.subtype, ok))
        }),
        Some(N::DropStmt(d)) => d.objects.iter().any(|o| matches!(&o.node, Some(N::List(parts)) if named_parts(&parts.items).and_then(|n| tables.get(&n)).is_some_and(|t| t == table))),
        Some(N::RenameStmt(r)) => names(r.relation.as_ref()) && !(is(r.rename_type, ObjectType::ObjectColumn) || (is(r.rename_type, ObjectType::ObjectTabconstraint) && r.subname != name && r.newname != name)),
        Some(N::AlterObjectSchemaStmt(o)) => names(o.relation.as_ref()),
        _ => false,
    }
}

/// The names of the relations and constraints a statement makes or renames to.
fn names_made(tree: Option<&N>) -> Vec<String> {
    let rel = |r: &Option<RangeVar>| r.as_ref().map(|r| r.relname.clone());
    let constraint = |n: &syntax::postgres::protobuf::Node| match &n.node {
        Some(N::Constraint(c)) if !c.conname.is_empty() => Some(c.conname.clone()),
        _ => None,
    };
    match tree {
        Some(N::IndexStmt(i)) => vec![i.idxname.clone()],
        Some(N::CreateStmt(c)) => rel(&c.relation)
            .into_iter()
            .chain(c.table_elts.iter().flat_map(|e| match &e.node {
                Some(N::ColumnDef(d)) => d.constraints.iter().filter_map(constraint).collect(),
                _ => constraint(e).into_iter().collect::<Vec<_>>(),
            }))
            .chain(c.constraints.iter().filter_map(constraint))
            .collect(),
        Some(N::CreateSeqStmt(c)) => rel(&c.sequence).into_iter().collect(),
        Some(N::ViewStmt(v)) => rel(&v.view).into_iter().collect(),
        Some(N::CompositeTypeStmt(c)) => rel(&c.typevar).into_iter().collect(),
        Some(N::CreateTableAsStmt(c)) => c.into.as_ref().and_then(|i| i.rel.as_ref()).map(|r| r.relname.clone()).into_iter().collect(),
        Some(N::RenameStmt(r)) => vec![r.newname.clone()],
        Some(N::AlterTableStmt(a)) => a
            .cmds
            .iter()
            .filter_map(|c| match &c.node {
                Some(N::AlterTableCmd(c)) if is(c.subtype, At::AtAddConstraint) => c.def.as_deref().and_then(constraint),
                _ => None,
            })
            .collect(),
        _ => vec![],
    }
}

/// A name written with its schema, as (the schema, the name), each as the server stores it.
fn split_qualified(name: &str) -> Option<(String, String)> {
    let parsed = syntax::postgres::parse(&format!("select * from {name}"), 0).ok()?;
    let [raw] = parsed.protobuf.stmts.as_slice() else { return None };
    let Some(N::SelectStmt(select)) = raw.stmt.as_ref()?.node.as_ref() else { return None };
    let [from] = select.from_clause.as_slice() else { return None };
    let Some(N::RangeVar(r)) = &from.node else { return None };
    (!r.schemaname.is_empty()).then(|| (r.schemaname.clone(), r.relname.clone()))
}

/// Whether a statement gives `table` a constraint named `name`: adds one, or renames one to it.
fn takes_constraint_name(tree: Option<&N>, table: &str, name: &str, tables: &BTreeMap<String, String>) -> bool {
    let on = |r: Option<&RangeVar>| r.and_then(|r| tables.get(&named(r))).is_some_and(|t| t == table);
    match tree {
        Some(N::AlterTableStmt(a)) if on(a.relation.as_ref()) => a.cmds.iter().any(|c| match &c.node {
            Some(N::AlterTableCmd(c)) if is(c.subtype, At::AtAddConstraint) => matches!(c.def.as_ref().and_then(|d| d.node.as_ref()), Some(N::Constraint(k)) if k.conname == name),
            _ => false,
        }),
        Some(N::RenameStmt(r)) => is(r.rename_type, ObjectType::ObjectTabconstraint) && on(r.relation.as_ref()) && r.newname == name,
        _ => false,
    }
}

/// Whether a statement names the index `name`: alters, renames or comments on it, clusters its
/// table on it, makes it the replica identity, or adds a constraint over it.
fn names_index(tree: Option<&N>, name: &str) -> bool {
    match tree {
        Some(N::AlterTableStmt(a)) => {
            a.relation.as_ref().is_some_and(|r| r.relname == name)
                || a.cmds.iter().any(|c| match &c.node {
                    Some(N::AlterTableCmd(c)) => {
                        (is(c.subtype, At::AtClusterOn) && c.name == name)
                            || match c.def.as_ref().and_then(|d| d.node.as_ref()) {
                                Some(N::ReplicaIdentityStmt(r)) => r.name == name,
                                Some(N::Constraint(k)) => k.indexname == name,
                                _ => false,
                            }
                    }
                    _ => false,
                })
        }
        Some(N::CommentStmt(c)) if is(c.objtype, ObjectType::ObjectIndex) => {
            matches!(c.object.as_deref().and_then(|o| o.node.as_ref()), Some(N::List(l)) if l.items.last().is_some_and(|i| matches!(&i.node, Some(N::String(s)) if s.sval == name)))
        }
        Some(N::RenameStmt(r)) => is(r.rename_type, ObjectType::ObjectIndex) && r.relation.as_ref().is_some_and(|x| x.relname == name),
        _ => false,
    }
}

/// A name for an index built while the one it replaces is still there: the index's own with
/// `_new` after it, or `_new2` and on where one of those is taken, cut to fit 63 bytes.
fn temporary(name: &str, taken: &mut BTreeSet<String>) -> String {
    let mut n = 1;
    loop {
        let suffix = if n == 1 { "_new".to_string() } else { format!("_new{n}") };
        let candidate = format!("{}{suffix}", cut(name, 63 - suffix.len()));
        if taken.insert(candidate.clone()) {
            return candidate;
        }
        n += 1;
    }
}

/// `plan`'s statements as files that hold no lock blocking writes to a table in `existing` (one
/// that already has rows) while they read every row: where any statement does, the files in order,
/// comments kept with the statement they come before; `None` where the plan holds no such lock.
/// An index (or a key's) the plan drops on a table it builds another on goes once that one is
/// built: where the new one takes its name, the new one is built under a temporary name and takes
/// it in the same transaction as the drop.
pub fn lock_safe(plan: &Plan, existing: &Existing) -> Option<Vec<Vec<String>>> {
    // A statement's tree is cloned and dropped here, a level at a time.
    syntax::postgres::on_deep_stack(|| plan_lock_safe(plan, existing, true))
}

/// `lock_safe`, but with each index the plan drops dropped where the plan has it, before what
/// replaces it is built: for a plan whose replacements, built first, don't reach its target.
pub fn lock_safe_dropping_first(plan: &Plan, existing: &Existing) -> Option<Vec<Vec<String>>> {
    syntax::postgres::on_deep_stack(|| plan_lock_safe(plan, existing, false))
}

fn plan_lock_safe(plan: &Plan, existing: &Existing, build_first: bool) -> Option<Vec<Vec<String>>> {
    let trees: Vec<Option<N>> = plan.statements.iter().map(|s| if s.starts_with("--") || s == crate::diff::COMMIT { None } else { parsed(s) }).collect();
    // A table or materialized view the plan makes (again, perhaps partitioned now) holds no rows the
    // plan reads under a lock: none of it is the database's as it stands.
    let made: BTreeSet<String> = trees
        .iter()
        .filter_map(|t| match t {
            Some(N::CreateStmt(c)) => c.relation.as_ref().map(named),
            Some(N::CreateTableAsStmt(c)) => c.into.as_ref().and_then(|i| i.rel.as_ref()).map(named),
            _ => None,
        })
        .map(|name| existing.tables.get(&name).cloned().unwrap_or(name))
        .collect();
    let tables: BTreeMap<String, String> = existing.tables.iter().filter(|(_, t)| !made.contains(*t)).map(|(k, v)| (k.clone(), v.clone())).collect();
    let needs_not_null = needs_not_null(&trees);
    let mut shapes: Vec<Option<Shape>> = plan.statements.iter().zip(&trees).map(|(s, t)| (!s.starts_with("--") && s != crate::diff::COMMIT).then(|| shape(s, t.as_ref(), &tables, &needs_not_null))).collect();

    // Each table's drops of an index or a key wait for its last build, which they then follow in one
    // transaction: the foreign keys on the keys it drops, the drops, what takes each new index in
    // the place of one dropped (renamed from a temporary name, or a key added over it), what names
    // those, then the foreign keys back. A build that takes a dropped one's name is built under a
    // temporary one; an exclusion constraint is never built concurrently, so its drop stays.
    let mut waits: BTreeMap<usize, Waits> = BTreeMap::new();
    // The statements that wait for a build, emitted there and not where the plan has them.
    let mut deferred: BTreeSet<usize> = BTreeSet::new();
    // The builds whose finish waits for their table's last build, by that build.
    let mut held: BTreeMap<usize, usize> = BTreeMap::new();
    let mut temporary_names: BTreeMap<usize, String> = BTreeMap::new();
    if build_first {
        let builds: Vec<(usize, &Build)> = shapes.iter().enumerate().filter_map(|(k, s)| match s {
            Some(Shape::Built(b)) => Some((k, b)),
            _ => None,
        }).collect();
        let mut taken = existing.names.clone();
        taken.extend(trees.iter().flat_map(|t| names_made(t.as_ref())));
        let drops: Vec<(usize, Index)> = trees.iter().enumerate().filter_map(|(k, t)| dropped_index(t.as_ref(), existing, &tables).map(|i| (k, i))).collect();
        for (k, index) in drops.iter().filter(|(_, i)| i.key != 'x') {
            let Some(at) = builds.iter().filter(|(j, b)| j > k && b.table == index.table).map(|(j, _)| *j).last() else { continue };
            let on: Vec<&(usize, &Build)> = builds.iter().filter(|(j, b)| j > k && *j <= at && b.table == index.table).collect();
            let renamed: Vec<usize> = on.iter().filter(|(_, b)| b.name == index.name).map(|(j, _)| *j).collect();
            if on.iter().any(|(j, b)| renamed.contains(j) && (!b.renamable() || temporary_names.contains_key(j))) {
                continue;
            }
            // Nothing between may need it gone: a column it covers dropped, its name taken. What
            // names the new one after it is built follows the swap.
            let follows = |m: usize| renamed.first().is_some_and(|j| m > *j) && names_index(trees[m].as_ref(), &index.name);
            if (k + 1..at).any(|m| !follows(m) && disturbs(trees[m].as_ref(), &index.table, &index.name, &tables)) || (k + 1..=at).any(|m| !renamed.contains(&m) && names_made(trees[m].as_ref()).contains(&index.name)) {
                continue;
            }
            deferred.insert(*k);
            waits.entry(at).or_default().drops.push(*k);
            for j in renamed {
                temporary_names.insert(j, temporary(&index.name, &mut taken));
                held.insert(j, at);
            }
            // A primary key is added once the old one is gone.
            if index.key == 'p' {
                held.extend(on.iter().filter(|(_, b)| b.primary()).map(|(j, _)| (*j, at)));
            }
        }
        // What names an index whose finish waits, between its build and that wait, follows it.
        for (&j, &at) in &held {
            let Some(name) = builds.iter().find(|(b, _)| *b == j).map(|(_, b)| b.name.clone()) else { continue };
            for m in j + 1..at {
                if !deferred.contains(&m) && names_index(trees[m].as_ref(), &name) {
                    deferred.insert(m);
                    waits.entry(at).or_default().named.push(m);
                }
            }
        }
        // A foreign key on a key the plan drops goes in the same transaction, where every drop on
        // the key's table waits, and comes back there once its key is in place.
        for k in 0..trees.len() {
            let Some((table, name, referenced, adds)) = dropped_foreign_key(&trees, k, existing) else { continue };
            let on: Vec<&(usize, Index)> = drops.iter().filter(|(d, i)| i.table == referenced && *d > k).collect();
            let Some(at) = waits.iter().find(|(_, w)| on.iter().any(|(d, _)| w.drops.contains(d))).map(|(at, _)| *at) else { continue };
            let relations = &existing.relations;
            if on.iter().any(|(d, _)| !deferred.contains(d)) || (k + 1..at).any(|m| disturbs(trees[m].as_ref(), &table, &name, relations)) {
                continue;
            }
            // Back in that transaction, under whatever name, but where a statement between them
            // changes either table.
            let moving: Vec<usize> = adds
                .into_iter()
                .filter(|added| !deferred.contains(added))
                .filter(|&added| {
                    let between = if added < at { added + 1..at } else { at + 1..added };
                    !between.into_iter().any(|m| disturbs(trees[m].as_ref(), &table, &name, relations) || disturbs(trees[m].as_ref(), &referenced, &name, relations))
                })
                .collect();
            // Nor where a statement before the swap that stays where it is gives its table a
            // constraint of its name.
            if (k + 1..=at).any(|m| !moving.contains(&m) && takes_constraint_name(trees[m].as_ref(), &table, &name, relations)) {
                continue;
            }
            deferred.insert(k);
            let w = waits.entry(at).or_default();
            w.keys.push(k);
            for added in moving {
                deferred.insert(added);
                w.back.push(added);
            }
        }
    }

    let mut files: Vec<Vec<String>> = Vec::new();
    let mut current: Vec<String> = Vec::new();
    // The last file: every validation first, then what finishes the changes, so that no
    // validation reads a table under the lock a finishing statement before it holds.
    let (mut validations, mut finishes): (Vec<String>, Vec<String>) = (Vec::new(), Vec::new());
    let mut comments: Vec<String> = Vec::new();
    let mut changed = false;
    // The statements that wait for a build, each with the comments above it, and the finishes.
    let mut stash: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    let mut held_finishes: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    let mut emitted: BTreeSet<usize> = BTreeSet::new();
    // The session's settings in force (`set check_function_bodies = off` around functions). Each
    // file is whole on its own: one that ends with a setting still in force resets it, and the
    // file after a lone index build sets it again, since a deploy cut off between the files starts
    // the next run there, in a new session.
    let mut settings: Vec<String> = Vec::new();
    let resets = |settings: &[String]| -> Vec<String> { settings.iter().map(|s| format!("reset {}", setting_name(s))).collect() };
    for (k, statement) in plan.statements.iter().enumerate() {
        if statement.starts_with("--") {
            comments.push(statement.clone());
            continue;
        }
        // Where the plan commits partway (an enum's label added before what uses it), a file ends.
        if statement == crate::diff::COMMIT {
            changed = true;
            current.append(&mut comments);
            if does_something(&current) {
                current.extend(resets(&settings));
                files.push(std::mem::take(&mut current));
            } else {
                current.retain(|s| s.starts_with("--"));
            }
            current.extend(settings.iter().cloned());
            continue;
        }
        let lower = statement.trim_start().to_ascii_lowercase();
        if lower.starts_with("set ") && !lower.starts_with("set local ") {
            let name = setting_name(statement);
            settings.retain(|s| setting_name(s) != name);
            settings.push(statement.clone());
        } else if let Some(name) = lower.strip_prefix("reset ") {
            settings.retain(|s| setting_name(s) != name.trim());
        }
        if emitted.contains(&k) {
            current.append(&mut comments);
            continue;
        }
        if deferred.contains(&k) {
            changed = true;
            let mut with = std::mem::take(&mut comments);
            with.push(statement.clone());
            stash.insert(k, with);
            continue;
        }
        match shapes[k].take() {
            None | Some(Shape::Kept) => {
                current.append(&mut comments);
                current.push(statement.clone());
            }
            Some(Shape::Later(s, validation, finish)) => {
                changed = true;
                current.append(&mut comments);
                current.push(s);
                validations.push(validation);
                finishes.extend(finish);
            }
            Some(Shape::Built(build)) => {
                changed = true;
                // What came before goes in a file of its own, unless it is only settings, which
                // the file after this one repeats.
                if does_something(&current) {
                    current.extend(resets(&settings));
                    files.push(std::mem::take(&mut current));
                } else {
                    current.retain(|s| s.starts_with("--"));
                }
                let under = temporary_names.get(&k).cloned().unwrap_or_else(|| build.name.clone());
                let mut alone = std::mem::take(&mut current);
                alone.append(&mut comments);
                alone.push(build.create(&under));
                files.push(alone);
                current.extend(settings.iter().cloned());
                let mut own = build.finish(&under);
                if let Some(&at) = held.get(&k).filter(|&&at| at != k) {
                    held_finishes.entry(at).or_default().append(&mut own);
                }
                let Some(w) = waits.remove(&k) else {
                    current.extend(own);
                    continue;
                };
                for d in w.keys.iter().chain(&w.drops) {
                    current.extend(stash.remove(d).unwrap_or_default());
                }
                current.extend(held_finishes.remove(&k).unwrap_or_default());
                current.extend(own);
                for d in &w.named {
                    current.extend(stash.remove(d).unwrap_or_default());
                }
                // Each foreign key back, in the shape it has where it stands.
                for d in &w.back {
                    emitted.insert(*d);
                    let text = stash.remove(d).unwrap_or_else(|| vec![plan.statements[*d].clone()]);
                    match shapes[*d].take() {
                        Some(Shape::Later(s, validation, finish)) => {
                            current.extend(text.iter().filter(|t| t.starts_with("--")).cloned());
                            current.push(s);
                            validations.push(validation);
                            finishes.extend(finish);
                        }
                        _ => current.extend(text),
                    }
                }
            }
        }
    }
    current.append(&mut comments);
    if !changed {
        return None;
    }
    if does_something(&current) {
        files.push(current);
    }
    if !validations.is_empty() {
        validations.extend(finishes);
        files.push(validations);
    }
    Some(files)
}

/// The name a `set` statement sets, in lowercase: `check_function_bodies`.
fn setting_name(statement: &str) -> String {
    let lower = statement.trim_start().to_ascii_lowercase();
    let rest = lower.strip_prefix("set ").unwrap_or(&lower).trim_start();
    let rest = rest.strip_prefix("session ").unwrap_or(rest).trim_start();
    rest.split(['=', ' ']).next().unwrap_or_default().to_string()
}

/// Whether statements change anything: more than comments and the session's settings.
fn does_something(statements: &[String]) -> bool {
    statements.iter().any(|s| {
        let lower = s.trim_start().to_ascii_lowercase();
        !s.starts_with("--") && !lower.starts_with("set ") && !lower.starts_with("reset ")
    })
}

/// The files' texts, as `reylo migrate new` writes them: what the plan loses as comments at the top
/// of the first that drops anything, then each statement.
pub fn file_texts(plan: &Plan, files: &[Vec<String>]) -> Vec<String> {
    // What the plan loses heads the first file past its commits, which drops it: the files before
    // each hold only an enum's new labels.
    let commits = plan.statements.iter().filter(|s| *s == crate::diff::COMMIT).count();
    let losing = commits.min(files.len().saturating_sub(1));
    files
        .iter()
        .enumerate()
        .map(|(k, statements)| {
            let mut head = Plan { statements: statements.clone(), ..Plan::default() };
            if k == losing {
                head.losses = plan.losses.clone();
                head.narrowings = plan.narrowings.clone();
            }
            head.sql()
        })
        .collect()
}

/// A lock a statement holds on a table that already has rows, for as long as it reads them all.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hazard {
    /// The table, as the database names it.
    pub table: String,
    /// What it does, as a sentence's predicate: `rewrites users, …`.
    pub what: String,
}

/// What running a file said of its locks.
#[derive(Debug, Default)]
pub(crate) struct Watched {
    /// The locks it holds on a table with rows for as long as it reads them all.
    pub hazards: Vec<Hazard>,
    /// Those it may hold, where the database couldn't be asked.
    pub unknown: Vec<Hazard>,
}

impl Watched {
    /// Leaves out what it says of the tables `made`, which have no rows.
    pub fn without(mut self, made: &BTreeSet<String>) -> Watched {
        for found in [&mut self.hazards, &mut self.unknown] {
            found.retain(|h| !made.contains(&h.table.to_lowercase()));
        }
        self
    }
}

impl From<Vec<Hazard>> for Watched {
    fn from(hazards: Vec<Hazard>) -> Watched {
        Watched { hazards, unknown: vec![] }
    }
}

/// Runs a MySQL file as `deploy` runs it, saying where its `alter table`, on a table that was there
/// before it ran, blocks writes to it while it reads every row. That is MySQL's own answer: the
/// statement runs first with `lock=none`, which MySQL refuses where the change can't let writes
/// through (a column's type changed, which copies the table, a table partitioned anew, partitions
/// reorganized), and otherwise makes as it is. Refused, it runs with `lock=shared`, which MySQL takes
/// wherever it copies or reads the table, so the change blocks writes while it does. Where MySQL
/// refuses that too, the change takes the exclusive lock of a rename or of keys enabled or disabled,
/// which reads no row, but for `enable keys` on a MyISAM table whose keys are disabled, which rebuilds
/// them from every row while it blocks reads and writes. MySQL answers those alike, so
/// the table's keys and the statement's own clauses tell them apart ([`rebuilds_keys`]). A file that holds its changes under `lock tables`
/// blocks reads and writes for as long as each runs, however MySQL makes it ([`locked_watched`]).
/// The file then runs as written. A try is refused by MySQL's number for a change it can't make with
/// that algorithm or lock (`MYSQL_ONLINE_REFUSED`); one that fails for another reason says nothing of
/// how the statement runs.
async fn mysql_watched(db: &mut Db, m: &Migration) -> Result<Watched, Error> {
    let statements = crate::sql::split_statements(&m.sql, Dialect::Mysql);
    let there = mysql_tables(db).await?;
    if statements.len() > 2 && crate::sql::locks_tables(&statements[0]) {
        return locked_watched(db, m, &statements, &there).await;
    }
    let tried = match statements.as_slice() {
        [one] if crate::sql::alters_table(one) => with_option(&one.text, "lock=none"),
        _ => None,
    };
    let Some((table, _)) = tried.filter(|(table, _)| there.contains(&table.to_lowercase())) else {
        run(db, m).await?;
        return Ok(Watched::default());
    };
    let written = &statements[0].text;
    // A statement that names its own lock takes the last it names: a lock that blocks writes is
    // the author's, said as it is, and so is `lock=none`, which runs as written; `lock=default` is
    // tried with each lock in its place.
    let named = named_lock(written);
    let quoted = statements[0].tokens[2].text.starts_with('"');
    match &named {
        Some((lock, ..)) if lock == "SHARED" || lock == "EXCLUSIVE" => {
            run(db, m).await?;
            let exclusive = lock == "EXCLUSIVE";
            // Nothing is asked of whether it reads a row, so a name in double quotes is given as one that may.
            return Ok(match quoted {
                false => vec![Hazard { what: mysql_hazard(written, &table, exclusive), table }].into(),
                true => Watched { hazards: vec![], unknown: vec![Hazard { what: format!("may block {} to {table} while it reads every row: it names its own lock", if exclusive { "reads and writes" } else { "writes" }), table }] },
            });
        }
        Some((lock, ..)) if lock != "DEFAULT" => return run(db, m).await.map(|()| Watched::default()),
        _ => {}
    }
    let with_lock = |lock: &str| match &named {
        Some((_, start, end)) => format!("{}{lock}{}", &written[..*start], &written[*end..]),
        None => with_option(written, &format!("lock={lock}")).map_or_else(|| written.clone(), |(_, tried)| tried),
    };
    // A table in double quotes isn't known to be copied where its engine keeps no rows of its own.
    let sure = !quoted || mysql_engines(db).await?.get(&table.to_lowercase()).is_some_and(|e| holds_rows(e));
    match db.script(&with_lock("none")).await {
        Ok(()) => return Ok(Watched::default()),
        Err(e) if online_refused(&e) => {}
        // A statement that fails for its own reasons fails the same way as written.
        Err(_) => return run(db, m).await.map(|()| Watched::default()),
    }
    match db.script(&with_lock("shared")).await {
        Ok(()) if !sure => Ok(Watched { hazards: vec![], unknown: vec![Hazard { what: format!("may block writes to {table} while it reads every row: its engine may keep no rows of its own"), table }] }),
        Ok(()) => Ok(vec![Hazard { what: mysql_hazard(written, &table, false), table }].into()),
        Err(e) if online_refused(&e) => {
            let options = mysql_reading(db).await?;
            let rebuilds = rebuilds_keys(db, &table, written, options).await?;
            run(db, m).await?;
            Ok(if !rebuilds { vec![] } else { vec![Hazard { what: mysql_hazard(written, &table, true), table }] }.into())
        }
        Err(_) => run(db, m).await.map(|()| Watched::default()),
    }
}

/// [`mysql_watched`] for a file that holds its changes under `lock tables`. Each is tried with
/// `algorithm=instant` on an empty copy of its table, as it was before the file, which MySQL answers as
/// it would the table, but for how many instant changes the table has had: one it can't make by changing
/// the definition alone (it rebuilds or reads the table) blocks. The try leaves out what the statement's
/// grammar says of how it runs ([`Asks`]). One whose answer isn't had, as of a column an earlier
/// statement of the file adds, which the copy lacks, or whose table the file may have made another by
/// then, is given as one that may block. A table's disabled keys are read as each `enable keys` is about
/// to run.
async fn locked_watched(db: &mut Db, m: &Migration, statements: &[crate::sql::Statement], there: &BTreeSet<String>) -> Result<Watched, Error> {
    let options = mysql_reading(db).await?;
    let engines = mysql_engines(db).await?;
    // A name no table or view of the database has.
    let copy = (0..).map(|n| format!("__reylo_lock_probe_{n}")).find(|c| !engines.contains_key(c)).expect("a free name");
    let is_innodb = |key: &str| engines.get(key).is_some_and(|e| e == "InnoDB");
    let mut found = Watched::default();
    // The tables an earlier statement may have made another of, or given the name to another, or taken
    // a check from that the copies keep; and whether one may have of any table.
    let (mut changed, mut renamed, mut unchecked) = (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
    let (mut any_changed, mut any_renamed) = (false, false);
    for s in statements {
        if !crate::sql::alters_table(s) {
            // A trigger leaves its table as it is.
            let trigger = matches!(s.tokens[0].upper().as_str(), "CREATE" | "DROP") && s.tokens.iter().take(8).any(|t| t.upper() == "TRIGGER") && crate::sql::gates(&s.text, Dialect::Mysql).is_empty();
            any_changed |= !crate::sql::locks_tables(s) && !crate::sql::unlocks_tables(s) && !trigger;
            // A table renamed gives its name to what was another: each pair `a to b`, read by its own
            // names, and where one isn't read, every name.
            if matches!(words_of(&s.tokens).first().map(String::as_str), Some("RENAME")) {
                match renamed_pairs(&s.tokens) {
                    Some(names) => renamed.extend(names),
                    None => any_renamed = true,
                }
            }
            continue;
        }
        let is_itself = |key: &String| !any_renamed && !renamed.contains(key);
        let is_steady = |key: &String| is_itself(key) && !any_changed && !changed.contains(key);
        let read = read_alter(&s.text, &copy, options, |table| is_innodb(&table.to_lowercase()) && is_steady(&table.to_lowercase()));
        let Some(table) = read.table.clone().or_else(|| altered(&s.text)) else { continue };
        let key = table.to_lowercase();
        let steady = is_steady(&key);
        // What MySQL refuses for a table of such an engine, it copies the rows for.
        let copies = steady && !unchecked.contains(&key) && engines.get(&key).is_some_and(|e| holds_rows(e));
        // A table the file makes or renames.
        let known = is_itself(&key) && there.contains(&key);
        let answer = match &read.asks {
            Some(Asks::Nothing) => Some(false),
            _ if !known => None,
            Some(Asks::Unknown) => None,
            Some(Asks::Copy) => copies.then_some(true),
            Some(Asks::Try(t)) => match db.exec(&copy_of(&copy, &table)).await {
                Ok(()) => {
                    let answer = match db.script(&t.instant).await {
                        Ok(()) => (!t.in_place).then_some(false),
                        Err(e) if online_refused(&e) => match &t.own {
                            Some(in_place) => (matches!(db.script(in_place).await, Err(e) if online_refused(&e)) && copies).then_some(true),
                            None => Some(true),
                        },
                        // The copy has none of the table's foreign keys, and names its checks anew.
                        Err(_) => match &t.rest {
                            Rest::Nothing => Some(false),
                            Rest::Try(rest) => (db.script(rest).await.is_ok() && !t.in_place).then_some(false),
                            Rest::Unknown => None,
                        },
                    };
                    db.exec(&format!("drop table {copy}")).await?;
                    answer
                }
                // Where no copy can be made to try it on, it is taken to block.
                Err(_) => t.own.is_none().then_some(true),
            },
            // One the grammar doesn't read is tried as its text.
            None => match read_text(&s.text, &copy, options) {
                None => None,
                Some(Text::Copy) => copies.then_some(true),
                Some(Text::Try(tried, own)) => match db.exec(&copy_of(&copy, &table)).await {
                    Ok(()) => {
                        let answer = match db.script(&tried).await {
                            Ok(()) => (!own).then_some(false),
                            Err(e) => online_refused(&e).then_some(true),
                        };
                        db.exec(&format!("drop table {copy}")).await?;
                        answer
                    }
                    Err(_) => Some(true),
                },
            },
        };
        // What the copy makes instantly, the table may not once it is another.
        let answer = answer.filter(|blocks| *blocks || steady || read.asks == Some(Asks::Nothing));
        if let Some(name) = read.renames {
            renamed.insert(key.clone());
            // A name past ASCII is matched by the server's own rules for its case, which aren't these.
            any_renamed |= !name.as_ref().is_some_and(|name| name.is_ascii()) || !key.is_ascii();
            renamed.extend(name.map(|name| name.to_lowercase()));
        }
        if read.unchecks {
            unchecked.insert(key.clone());
        }
        if !(answer == Some(false) && read.neutral) {
            changed.insert(key);
        }
        let (list, what) = match answer {
            Some(false) => continue,
            Some(true) => (&mut found.hazards, mysql_hazard(&read.text, &table, true)),
            None => (&mut found.unknown, format!("may block reads and writes to {table} while it reads every row: it couldn't be tried as written on an empty copy")),
        };
        let hazard = Hazard { table, what };
        if answer.is_some() || !list.contains(&hazard) {
            list.push(hazard);
        }
    }
    if !statements.iter().any(|s| switches_keys(&s.text, options) == Some(true)) {
        run(db, m).await?;
        return Ok(found);
    }
    for s in statements {
        let read = read_alter(&s.text, &copy, options, is_innodb);
        let ran = match read.table.filter(|_| crate::sql::alters_table(s)) {
            Some(table) => match rebuilds_keys(db, &table, &s.text, options).await {
                Ok(rebuilds) => {
                    let rebuild = Hazard { what: mysql_hazard(&read.text, &table, true), table };
                    if rebuilds && !found.hazards.contains(&rebuild) {
                        found.hazards.push(rebuild);
                    }
                    db.script(&s.text).await
                }
                Err(e) => Err(e),
            },
            None => db.script(&s.text).await,
        };
        if let Err(e) = ran {
            let _ = db.exec("unlock tables").await;
            return Err(e);
        }
    }
    Ok(found)
}

/// Makes an empty copy of `table` named `copy`.
fn copy_of(copy: &str, table: &str) -> String {
    format!("create table {copy} like `{}`", table.replace('`', "``"))
}

/// The tables and views of a MySQL database, each name in lowercase, with its engine.
async fn mysql_engines(db: &mut Db) -> Result<BTreeMap<String, String>, Error> {
    Ok(db.rows("select table_name as t, coalesce(engine, '') as e from information_schema.tables where table_schema = database()").await?.iter().map(|r| (r.text("t").to_lowercase(), r.text("e").to_string())).collect())
}

/// Whether a MySQL engine keeps a table's rows itself, so that a table made again has each copied: a
/// MERGE table's are its tables' own.
fn holds_rows(engine: &str) -> bool {
    matches!(engine, "InnoDB" | "MyISAM" | "MEMORY" | "ARCHIVE" | "CSV")
}

/// An `alter table` under `lock tables`, as its grammar says it, or its text alone where the grammar
/// doesn't read it.
#[derive(Debug, PartialEq, Eq)]
struct Read {
    /// The table it alters, unquoted; none where its name is qualified, or isn't read.
    table: Option<String>,
    /// Its text as the server reads it: no comment, and each string empty.
    text: String,
    /// Whether it renames the table, and to what where that is read.
    renames: Option<Option<String>>,
    /// Whether it drops a check, or may.
    unchecks: bool,
    /// Whether it leaves what a later change of the table costs as it was: it only adds columns, or
    /// drops or renames what reads no row.
    neutral: bool,
    asks: Option<Asks>,
}

/// How it is tried on an empty copy of its table.
#[derive(Debug, PartialEq, Eq)]
enum Asks {
    /// It isn't: it names `algorithm=copy`, with which MySQL makes the table again whatever the change.
    Copy,
    /// It isn't: it only renames the table, or drops a foreign key or an InnoDB table's check, which
    /// reads no row (another engine's table is copied without its check), or enables keys or disables
    /// them, which the keys' own state answers.
    Nothing,
    /// It isn't: it acts on a partition apart from the algorithm it names (`exchange`, `check`,
    /// `optimize`, `repair`, `analyze`, `import`), which an empty copy says nothing of.
    Unknown,
    /// With its own changes.
    Try(Try),
}

#[derive(Debug, PartialEq, Eq)]
struct Try {
    /// Its changes with `algorithm=instant` in place of the algorithm and the lock it names itself.
    /// MySQL takes the last algorithm a statement names, takes no lock beside `algorithm=instant`, and
    /// makes a change instantly where it can with any lock.
    instant: String,
    /// Whether it asks for `algorithm=inplace` and adds or drops what MySQL then rebuilds the table
    /// for, though it would have made the change instantly.
    in_place: bool,
    /// With `algorithm=inplace`, where it names its own algorithm or lock, or its table in double
    /// quotes: refused that as well, MySQL copies the table, and else the change may read no row.
    own: Option<String>,
    /// What to try where the copy fails for lacking what the statement names.
    rest: Rest,
}

#[derive(Debug, PartialEq, Eq)]
enum Rest {
    /// Nothing: each of its clauses reads no row (a drop above, an InnoDB table's index renamed).
    Nothing,
    /// It, without the checks it drops, which an instant change may. One beside a foreign key's drop or
    /// an index's new name is made in place, and one beside keys switched is copied.
    Try(String),
    Unknown,
}

/// The statements on a partition that run apart from the algorithm they name, and read its rows or
/// another table's.
const PARTITION_ADMIN: &[&str] = &["EXCHANGE", "CHECK", "OPTIMIZE", "REPAIR", "ANALYZE", "IMPORT"];

/// The names a MySQL `rename table a to b, c to d` gives and takes, in lowercase; None where one is
/// qualified or past ASCII, whose case the server matches by its own rules, or it doesn't read so.
fn renamed_pairs(tokens: &[crate::sql::Token]) -> Option<Vec<String>> {
    let words = words_of(tokens);
    let at = match words.get(..2)? {
        [rename, table] if rename == "RENAME" && (table == "TABLE" || table == "TABLES") => 2,
        _ => return None,
    };
    let mut names = Vec::new();
    for pair in tokens[at..].split(|t| t.text == ",") {
        match pair {
            [from, to, into] if to.upper() == "TO" && from.text != "." && into.text != "." && from.text.is_ascii() && into.text.is_ascii() => names.extend([unquoted(from).to_lowercase(), unquoted(into).to_lowercase()]),
            _ => return None,
        }
    }
    (!names.is_empty()).then_some(names)
}

/// Tokens as words, uppercase, and each symbol, name and string as it is written.
fn words_of(tokens: &[crate::sql::Token]) -> Vec<String> {
    tokens.iter().map(|t| if t.kind == crate::sql::TokenKind::Word { t.upper() } else { t.text.clone() }).collect()
}

/// Whether words hold a table's new name (`rename to u`), not a column's or an index's.
fn renames_table(words: &[String]) -> bool {
    words.iter().enumerate().any(|(k, w)| w == "RENAME" && !matches!(words.get(k + 1).map(String::as_str), Some("COLUMN" | "INDEX" | "KEY")))
}

/// What an `alter table` asks, tried on `copy`.
fn read_alter(statement: &str, copy: &str, options: syntax::mysql::Options, innodb: impl Fn(&str) -> bool) -> Read {
    use syntax::mysql::kind_name;
    let tree = syntax::mysql::parse_tree_with(statement, options);
    let kind = |id: u32| kind_name(tree.node(id).kind);
    let words = |id: u32| tree.leaves_of(id).map(|leaf| tree.slice(leaf).to_ascii_uppercase()).collect::<Vec<_>>();
    // Its leaves, apart where the statement has them apart: a comment's version is already read.
    let written = |id: u32, leaf_text: &dyn Fn(u32) -> String| tree.leaves_of(id).fold(String::new(), |out, leaf| format!("{out}{}{}", if out.is_empty() || tree.node(leaf).lead == tree.node(leaf).start { "" } else { " " }, leaf_text(leaf)));
    let text = |id: u32| written(id, &|leaf| tree.slice(leaf).to_string());
    let of = |name: &str| {
        let mut ids: Vec<u32> = (0..tree.nodes.len() as u32).filter(|&id| kind(id) == name).collect();
        ids.sort_by_key(|&id| tree.node(id).start);
        ids
    };
    let begins = |id: u32, first: &str, seconds: &[&str]| matches!(words(id).iter().map(String::as_str).collect::<Vec<_>>()[..], [w, what, ..] if w == first && seconds.contains(&what));
    let name = of("TableName").first().copied();
    let name_of = |id: u32| match tree.leaves_of(id).collect::<Vec<_>>()[..] {
        [leaf] => Some(unquote(tree.slice(leaf))),
        _ => None,
    };
    let table = name.and_then(name_of);
    if !tree.errors.is_empty() {
        let words = words_of(&crate::sql::tokenize(statement, Dialect::Mysql));
        // A name the server's version may not read is the tree's, and else the text's.
        let table = table.filter(|_| !crate::sql::gates(statement, Dialect::Mysql).is_empty());
        return Read { table, text: statement.to_string(), renames: renames_table(&words).then_some(None), unchecks: true, neutral: false, asks: None };
    }
    let string = |leaf: &str| !leaf.starts_with('`') && (leaf.contains('\'') || leaf.contains('"') && !options.ansi_quotes);
    let plain = written(tree.root, &|leaf| if string(tree.slice(leaf)) { "''".into() } else { tree.slice(leaf).to_string() });
    let mut clauses = of("AlterTableSpec");
    let renames = |id: u32| words(id)[0] == "RENAME" && tree.children(id).iter().any(|&c| kind(c) == "TableName");
    let options_of = |id: u32| tree.children(id).iter().any(|&c| matches!(kind(c), "AlgorithmClause" | "LockClause"));
    let renaming = clauses.iter().rev().find(|&&id| renames(id)).map(|&id| of("TableName").into_iter().find(|&t| tree.node(t).start > tree.node(id).start && tree.node(t).end <= tree.node(id).end).and_then(name_of));
    let unchecks = clauses.iter().any(|&id| begins(id, "DROP", &["CHECK", "CONSTRAINT"]));
    let single = of("AlterTableSpecSingleOpt").first().copied().filter(|&id| !words(id).is_empty());
    let of_partition = |id: u32, what: &[&str]| what.iter().any(|w| begins(id, w, &["PARTITION"]));
    let read = |asks: Asks, neutral: bool| Read { table: table.clone(), text: plain.clone(), renames: renaming.clone(), unchecks, neutral, asks: Some(asks) };
    // One on a partition has no clauses in the grammar for some.
    if clauses.is_empty() && single.is_none() || clauses.iter().copied().chain(single).any(|id| of_partition(id, PARTITION_ADMIN)) {
        return read(Asks::Unknown, false);
    }
    let algorithm = of("AlgorithmClause").last().and_then(|&id| words(id).pop()).unwrap_or_default();
    if algorithm == "COPY" {
        // Emptying a partition, giving up a tablespace, or a secondary engine's load copies none of the table.
        let gone = |id: u32| of_partition(id, &["TRUNCATE", "DISCARD"]) || ["DISCARD", "IMPORT"].iter().any(|w| begins(id, w, &["TABLESPACE"])) || words(id)[0].starts_with("SECONDARY_");
        return read(if clauses.iter().copied().chain(single).any(gone) { Asks::Unknown } else { Asks::Copy }, false);
    }
    let all = clauses.len();
    clauses.retain(|&id| !options_of(id));
    let own = clauses.len() < all || name.is_some_and(|name| tree.slice(name).starts_with('"'));
    clauses.retain(|&id| !renames(id));
    let last = single.map(text).unwrap_or_default();
    // A partitioning clause takes the others before it with no comma.
    let partitioning = single.is_some_and(|id| matches!(words(id)[0].as_str(), "PARTITION" | "REMOVE"));
    let with = |algorithm: &str, clauses: &[u32]| {
        let parts: Vec<String> = std::iter::once(format!("algorithm={algorithm}")).chain(clauses.iter().map(|&id| text(id))).collect();
        format!("alter table {copy} {}{}{last}", parts.join(", "), if last.is_empty() { "" } else if partitioning { " " } else { ", " })
    };
    let innodb = table.as_deref().is_some_and(innodb);
    // Keys enabled or disabled are answered as the file is replayed.
    let drops_key = |id: u32| begins(id, "DROP", &["FOREIGN"]);
    let switches = |id: u32| begins(id, "ENABLE", &["KEYS"]) || begins(id, "DISABLE", &["KEYS"]);
    let drops_check = |id: u32| innodb && begins(id, "DROP", &["CHECK"]);
    let renames_index = |id: u32| innodb && begins(id, "RENAME", &["INDEX", "KEY"]);
    if single.is_none() && (clauses.iter().all(|&id| drops_key(id) || drops_check(id)) || clauses.iter().all(|&id| switches(id))) {
        return read(Asks::Nothing, true);
    }
    let reads_none = single.is_none() && clauses.iter().all(|&id| drops_key(id) || drops_check(id) || renames_index(id));
    let rest = if reads_none {
        Rest::Nothing
    } else if clauses.iter().any(|&id| drops_check(id)) && !clauses.iter().any(|&id| drops_key(id) || renames_index(id) || switches(id)) {
        Rest::Try(with("instant", &clauses.iter().copied().filter(|&id| !drops_check(id)).collect::<Vec<_>>()))
    } else {
        Rest::Unknown
    };
    let in_place = algorithm == "INPLACE" && clauses.iter().any(|&id| matches!(words(id)[0].as_str(), "ADD" | "DROP") && !drops_key(id) && !drops_check(id));
    let adds = single.is_none() && clauses.iter().all(|&id| words(id)[0] == "ADD");
    read(Asks::Try(Try { instant: with("instant", &clauses), in_place, own: own.then(|| with("inplace", &clauses)), rest }), adds || reads_none)
}

/// How an `alter table` the grammar doesn't read is tried, by its words alone.
#[derive(Debug, PartialEq, Eq)]
enum Text {
    /// It isn't: the last algorithm it names is `copy`.
    Copy,
    /// With `algorithm=instant` first, and whether it may name its own algorithm or lock.
    Try(String, bool),
}

/// What an `alter table` the grammar doesn't read asks, tried on `copy`; None where its words ask more
/// than a change of the table's own definition, or may not be the server's (an executable comment's, or
/// a string's or a name's end under the session's `sql_mode`), and for a table named in double quotes
/// that it doesn't copy.
fn read_text(statement: &str, copy: &str, options: syntax::mysql::Options) -> Option<Text> {
    let tokens = crate::sql::tokenize(statement, Dialect::Mysql);
    let words = words_of(&tokens);
    let other = words.windows(2).any(|w| PARTITION_ADMIN.contains(&w[0].as_str()) && w[1] == "PARTITION");
    let misread = !crate::sql::gates(statement, Dialect::Mysql).is_empty() || statement.contains('\\') && (!options.backslash_escapes || options.ansi_quotes && statement.contains('"'));
    if other || misread {
        return None;
    }
    let clause = |k: usize| words[k] == "ALGORITHM" && (k == 3 || words[k - 1] == ",");
    let named = (3..words.len()).rev().find(|&k| clause(k)).and_then(|k| words.get(if words.get(k + 1).is_some_and(|w| w == "=") { k + 2 } else { k + 1 }));
    if named.is_some_and(|algorithm| algorithm == "COPY") && !words.iter().any(|w| w == "PARTITION" || w == "TABLESPACE") {
        return Some(Text::Copy);
    }
    let name = tokens.get(2).filter(|name| !name.text.starts_with('"'))?;
    if renames_table(&words) {
        return None;
    }
    let (_, tried) = with_option(statement, "algorithm=instant")?;
    Some(Text::Try(format!("{}{copy}{}", &tried[..name.start], &tried[name.end..]), words.iter().any(|w| w == "ALGORITHM" || w == "LOCK")))
}

/// How the session reads a statement: its `sql_mode`, and the server's version, which says what of an
/// executable comment is read.
async fn mysql_reading(db: &mut Db) -> Result<syntax::mysql::Options, Error> {
    let rows = db.rows("select @@session.sql_mode as m, version() as v").await?;
    let Some(r) = rows.first() else { return Ok(syntax::mysql::Options::default()) };
    let mode = |name: &str| r.text("m").split(',').any(|m| m == name);
    let mut version = r.text("v").split(|c: char| !c.is_ascii_digit()).map(|n| n.parse().unwrap_or(0));
    let version = version.next().unwrap_or(0) * 10000 + version.next().unwrap_or(0) * 100 + version.next().unwrap_or(0);
    Ok(syntax::mysql::Options { backslash_escapes: !mode("NO_BACKSLASH_ESCAPES"), ansi_quotes: mode("ANSI_QUOTES"), version, ..Default::default() })
}

/// Whether an `alter table` enables the keys of a table that has disabled ones, which MySQL then rebuilds
/// from every row: with every key active it has nothing to do, and only MyISAM can disable one. Asked as
/// the statement is about to run, of the keys as they then are.
async fn rebuilds_keys(db: &mut Db, table: &str, statement: &str, options: syntax::mysql::Options) -> Result<bool, Error> {
    if switches_keys(statement, options) != Some(true) {
        return Ok(false);
    }
    // The table as the server resolves the name, by its own rules for a name's case; the name as
    // hex, which every `sql_mode` reads alike, compared by the column's own collation.
    let hex: String = table.bytes().map(|b| format!("{b:02x}")).collect();
    let rows = db.rows(&format!("select (select count(*) from information_schema.statistics s where s.table_schema = t.table_schema and s.table_name = t.table_name and s.comment = 'disabled') as d from information_schema.tables t where table_schema = database() and table_name = _utf8mb4 x'{hex}'")).await?;
    Ok(rows.first().is_some_and(|r| r.text("d") != "0"))
}

/// Whether an `alter table` enables keys or disables them, by the last of its clauses that does either,
/// which MySQL takes, as its grammar reads it. None where it does neither, or is not read.
fn switches_keys(statement: &str, options: syntax::mysql::Options) -> Option<bool> {
    let tree = syntax::mysql::parse_tree_with(statement, options);
    let keys = |id: &u32| match tree.leaves_of(*id).map(|leaf| tree.slice(leaf).to_ascii_uppercase()).collect::<Vec<_>>().as_slice() {
        [switch, keys] if keys == "KEYS" && (switch == "ENABLE" || switch == "DISABLE") && syntax::mysql::kind_name(tree.node(*id).kind) == "AlterTableSpec" => Some((tree.node(*id).start, switch == "ENABLE")),
        _ => None,
    };
    (0..tree.nodes.len() as u32).filter(|_| tree.errors.is_empty()).filter_map(|id| keys(&id)).max().map(|(_, enables)| enables)
}

/// Whether MySQL refused an `alter table` for the algorithm or the lock it names.
fn online_refused(e: &Error) -> bool {
    e.code.as_deref().and_then(|code| code.parse().ok()).is_some_and(|n: u16| reylo_engine::server_errors::MYSQL_ONLINE_REFUSED.iter().any(|&(refused, _)| refused == n))
}

/// The last `lock` clause an `alter table` names itself, uppercase, and where its value is written.
fn named_lock(statement: &str) -> Option<(String, usize, usize)> {
    let tokens = crate::sql::tokenize(statement, Dialect::Mysql);
    let mut depth = 0;
    let mut found = None;
    for (k, t) in tokens.iter().enumerate() {
        match t.text.as_str() {
            "(" => depth += 1,
            ")" => depth -= 1,
            _ => {}
        }
        if depth == 0 && k > 2 && t.upper() == "LOCK" && (k == 3 || tokens[k - 1].text == ",") {
            let at = if tokens.get(k + 1).is_some_and(|n| n.text == "=") { k + 2 } else { k + 1 };
            if let Some(value) = tokens.get(at) {
                found = Some((value.upper(), value.start, value.end));
            }
        }
    }
    found
}

/// The tables MySQL statements make (`create table`, not `if not exists`), each name unquoted and in
/// lowercase: a change to one of them after, in the same migration or in a pending one, reads no
/// rows.
pub(crate) fn mysql_tables_made<'a>(sqls: impl IntoIterator<Item = &'a str>) -> BTreeSet<String> {
    let mut made = BTreeSet::new();
    sqls.into_iter().for_each(|sql| mysql_make_tables(sql, &mut made));
    made
}

/// `made` as the statements of `sql` leave it: with each table one makes, and without a name one gives to
/// a table there before, which may have rows.
pub(crate) fn mysql_make_tables(sql: &str, made: &mut BTreeSet<String>) {
    for statement in crate::sql::split_statements(sql, Dialect::Mysql) {
        let t = &statement.tokens;
        let words = words_of(t);
        match words.iter().map(String::as_str).collect::<Vec<_>>()[..] {
            // One `if not exists` may find a table with rows, and make nothing.
            ["CREATE", "TABLE", "IF", ..] => {}
            ["CREATE", "TABLE", _, ..] => {
                made.insert(unquoted(&t[2]).to_lowercase());
            }
            ["ALTER" | "RENAME", "TABLE" | "TABLES", ..] => {
                // A new name follows `to`, `as`, `=` or `rename` alone.
                let follows = |k: usize| match words[k].as_str() {
                    "TO" => words[0] == "RENAME" || words[k - 1] == "RENAME",
                    "RENAME" => k > 1 && renames_table(&words[k..(k + 2).min(words.len())]) && !matches!(words.get(k + 1).map(String::as_str), Some("TO" | "AS" | "=")),
                    "AS" | "=" => words[k - 1] == "RENAME",
                    _ => false,
                };
                for k in (2..t.len()).filter(|&k| follows(k)) {
                    if let Some(name) = t.get(k + 1) {
                        made.remove(&unquoted(name).to_lowercase());
                    }
                }
            }
            _ => {}
        }
    }
}

/// A MySQL name token as MySQL reads it: a quoted one without its quotes, a doubled quote in it read
/// as one. A name in double quotes is one under `ANSI_QUOTES`, and elsewhere a string, which MySQL
/// refuses where a name is due.
fn unquoted(name: &crate::sql::Token) -> String {
    unquote(&name.text)
}

/// [`unquoted`], of a name's text.
fn unquote(name: &str) -> String {
    ['`', '"'].iter().find_map(|&q| Some(name.strip_prefix(q)?.strip_suffix(q)?.replace(&format!("{q}{q}"), &q.to_string()))).unwrap_or_else(|| name.to_string())
}

/// The base tables of a MySQL database, each name in lowercase.
pub(crate) async fn mysql_tables(db: &mut Db) -> Result<BTreeSet<String>, Error> {
    Ok(db.rows("select table_name as t from information_schema.tables where table_schema = database() and table_type = 'BASE TABLE'").await?.iter().map(|r| r.text("t").to_lowercase()).collect())
}

/// What a MySQL `alter table` that blocks writes does to `table`, as a sentence's predicate; under
/// `lock tables` (`reads`), it blocks reads as well.
fn mysql_hazard(statement: &str, table: &str, reads: bool) -> String {
    let blocks = if reads { "reads and writes" } else { "writes" };
    let lower = statement.to_ascii_lowercase();
    if let Some(at) = lower.find("reorganize partition ") {
        let names = statement[at + "reorganize partition ".len()..].split(" into ").next().unwrap_or_default().trim();
        return format!("reorganizes {table}'s partitions {names}, copying their rows while it blocks {blocks} to it");
    }
    if lower.contains(" partition by ") || lower.contains(" remove partitioning") {
        return format!("partitions {table} anew, copying every row while it blocks {blocks} to it");
    }
    if lower.contains(" modify column ") || lower.contains(" change column ") || lower.contains(" convert to ") {
        return format!("rewrites {table}, copying every row while it blocks {blocks} to it");
    }
    format!("blocks {blocks} to {table} while it reads every row")
}

/// The table a MySQL `alter table` alters, unquoted.
fn altered(statement: &str) -> Option<String> {
    with_option(statement, "").map(|(table, _)| table)
}

/// A MySQL `alter table` with `option` (`lock=none`) among its clauses, and the table it alters,
/// unquoted: the option goes first, and before a partitioning clause with no comma, as MySQL's
/// grammar has it.
fn with_option(statement: &str, option: &str) -> Option<(String, String)> {
    let tokens = crate::sql::tokenize(statement, Dialect::Mysql);
    let (name, next) = match tokens.as_slice() {
        [alter, table, name, next, ..] if alter.upper() == "ALTER" && table.upper() == "TABLE" => (name, next),
        _ => return None,
    };
    // A qualified name (`app.users`) is refused by the shadow check before it runs.
    if next.text == "." {
        return None;
    }
    let table = unquoted(name);
    let options = matches!(next.upper().as_str(), "PARTITION" | "REMOVE");
    Some((table, format!("{}{option}{} {}", &statement[..next.start], if options { "" } else { "," }, &statement[next.start..])))
}

/// The check constraints that prove a column holds no null: (table, column) to (name, validated).
async fn not_null_proofs(db: &mut Db) -> Result<BTreeMap<(String, String), (String, bool)>, Error> {
    static PROOF: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r#"^CHECK \(\(?("(?:[^"]|"")+"|[a-z_][a-z0-9_$]*) IS NOT NULL\)?\)(?: NOT VALID)?$"#).expect("a valid pattern"));
    let rows = db.rows("select conrelid::regclass::text as t, conname as name, convalidated as valid, pg_get_constraintdef(oid) as def from pg_constraint where contype = 'c'").await?;
    let mut out = BTreeMap::new();
    for r in rows {
        if let Some(c) = PROOF.captures(r.text("def")) {
            let column = c[1].trim_matches('"').replace("\"\"", "\"");
            out.insert((r.text("t").to_string(), column), (r.text("name").to_string(), r.flag("valid")));
        }
    }
    Ok(out)
}

/// A relation's storage, as `pg_class` records it.
struct Stored {
    oid: String,
    file: String,
    /// `r`, `m` or `p` for a table, `i` for an index.
    kind: String,
    /// An index's table; a table's own name.
    table: String,
}

/// The storage of each table, materialized view, partitioned table and index of those, by the name
/// the database gives it. A table copied (a type change that rewrites it, a volatile default,
/// `vacuum full`) gets new storage, and so does an index built again (a type or collation change of
/// a column it covers, which may leave the table's own storage as it was); a partitioned table has
/// none, and is here so that a statement that names it is read as naming a table.
async fn storage(db: &mut Db) -> Result<BTreeMap<String, Stored>, Error> {
    let rows = db
        .rows(
            r"select c.oid::regclass::text as t, c.oid::text as oid, c.relfilenode::text as file, c.relkind::text as kind,
              coalesce((select x.indrelid::regclass::text from pg_index x where x.indexrelid = c.oid), c.oid::regclass::text) as owner
            from pg_class c join pg_namespace n on n.oid = c.relnamespace
            where c.relkind in ('r', 'm', 'p', 'i') and n.nspname not in ('pg_catalog', 'information_schema') and n.nspname not like 'pg\_%'",
        )
        .await?;
    Ok(rows.iter().map(|r| (r.text("t").to_string(), Stored { oid: r.text("oid").to_string(), file: r.text("file").to_string(), kind: r.text("kind").to_string(), table: r.text("owner").to_string() })).collect())
}

/// What the statements of a file ahead of each block that reads for a sequence's move change, as
/// Postgres's parse names them: the columns whose default they set or drop (table and column), the
/// indexes they drop and make, and the sequences they give an owner. One for each such block, in
/// the file's order; none where the file doesn't parse.
#[derive(Clone, Default)]
struct Ahead {
    defaults: BTreeSet<(String, String)>,
    /// Of those, the ones set to `nextval` of a sequence: table, column and the sequence's name.
    fed: BTreeSet<(String, String, String)>,
    indexes: BTreeSet<String>,
    /// The constraints dropped, table (as written, and as the catalog named it before the file ran,
    /// through any rename ahead) and name: a key takes its index with it, and a partitioned table's key its
    /// partitions' too, which the catalog names before the file runs.
    keys: Vec<(Vec<String>, String)>,
    owned: BTreeSet<String>,
}

/// The sequence a default expression calls `nextval` of, by its name as Postgres reads the text.
fn nextval_of(node: &syntax::postgres::protobuf::Node) -> Option<String> {
    let N::FuncCall(f) = node.node.as_ref()? else { return None };
    let Some(N::String(name)) = f.funcname.last().and_then(|n| n.node.as_ref()) else { return None };
    if name.sval != "nextval" {
        return None;
    }
    let mut arg = f.args.first()?;
    while let Some(N::TypeCast(t)) = &arg.node {
        arg = t.arg.as_deref()?;
    }
    let Some(N::AConst(c)) = &arg.node else { return None };
    let Some(syntax::postgres::protobuf::a_const::Val::Sval(text)) = &c.val else { return None };
    // The last part of the name: after the last dot outside quotes.
    let mut quoted = false;
    let mut from = 0;
    for (k, c) in text.sval.char_indices() {
        match c {
            '"' => quoted = !quoted,
            '.' if !quoted => from = k + 1,
            _ => {}
        }
    }
    let last = &text.sval[from..];
    Some(match last.strip_prefix('"').and_then(|l| l.strip_suffix('"')) {
        Some(quoted) => quoted.replace("\"\"", "\""),
        None => last.to_ascii_lowercase(),
    })
}

fn ahead_of_reads(sql: &str) -> Vec<Ahead> {
    let mut out = Vec::new();
    syntax::postgres::on_deep_stack(|| {
        let Ok(result) = syntax::postgres::parse(sql, 0) else { return };
        let mut now = Ahead::default();
        // Each table the file renames, by its name now, and the name the catalog had before it ran.
        let mut was: BTreeMap<String, String> = BTreeMap::new();
        for raw in &result.protobuf.stmts {
            match raw.stmt.as_ref().and_then(|s| s.node.as_ref()) {
                Some(N::RenameStmt(r)) if is(r.rename_type, syntax::postgres::protobuf::ObjectType::ObjectTable) => {
                    if let Some(old) = r.relation.as_ref().map(|t| t.relname.clone()) {
                        let first = was.remove(&old).unwrap_or(old);
                        was.insert(r.newname.clone(), first);
                    }
                }
                Some(N::AlterTableStmt(a)) => {
                    let Some(table) = a.relation.as_ref().map(|r| r.relname.clone()) else { continue };
                    for cmd in &a.cmds {
                        if let Some(N::AlterTableCmd(cmd)) = &cmd.node {
                            if is(cmd.subtype, At::AtColumnDefault) || is(cmd.subtype, At::AtDropColumn) {
                                now.defaults.insert((table.clone(), cmd.name.clone()));
                                if let Some(sequence) = cmd.def.as_deref().and_then(nextval_of) {
                                    now.fed.insert((table.clone(), cmd.name.clone(), sequence));
                                }
                            } else if is(cmd.subtype, At::AtDropConstraint) {
                                // Under its name as written too: a rename of a table of that name
                                // in another schema mustn't hide the key it drops.
                                now.keys.push((was.get(&table).cloned().into_iter().chain([table.clone()]).collect(), cmd.name.clone()));
                            }
                        }
                    }
                }
                Some(N::DropStmt(d)) if is(d.remove_type, syntax::postgres::protobuf::ObjectType::ObjectIndex) => {
                    for object in &d.objects {
                        if let Some(N::List(l)) = &object.node {
                            if let Some(N::String(name)) = l.items.last().and_then(|n| n.node.as_ref()) {
                                now.indexes.insert(name.sval.clone());
                            }
                        }
                    }
                }
                Some(N::IndexStmt(i)) => {
                    now.indexes.insert(i.idxname.clone());
                }
                Some(N::AlterSeqStmt(q)) if q.options.iter().any(|o| matches!(&o.node, Some(N::DefElem(d)) if d.defname == "owned_by")) => {
                    now.owned.extend(q.sequence.as_ref().map(|r| r.relname.clone()));
                }
                Some(N::DoStmt(_)) => {
                    let (at, len) = (raw.stmt_location.max(0) as usize, raw.stmt_len.max(0) as usize);
                    let text = sql.get(at..if len == 0 { sql.len() } else { at + len }).unwrap_or_default();
                    if text.contains("set_config('reylo.sequence_goal', goal::text") {
                        out.push(now.clone());
                    }
                }
                _ => {}
            }
        }
    });
    out
}

/// Runs `m` as `deploy` runs it, saying each lock it holds on a table that was there before it ran
/// while it reads every row: the parse tree for a scan (a validated constraint, an index built
/// without `concurrently`, a `set not null` no validated check proves, a validation after an
/// earlier statement of the file took a lock that blocks writes, which it holds until the file
/// commits), and the storage of tables and their indexes for a copy or a rebuild. On MySQL, as the
/// server answers ([`mysql_watched`]); on SQLite it runs the file and says nothing.
pub(crate) async fn run_watched(db: &mut Db, m: &Migration) -> Result<Watched, Error> {
    if db.dialect() == Dialect::Mysql {
        return mysql_watched(db, m).await;
    }
    if db.dialect() != Dialect::Postgres {
        run(db, m).await?;
        return Ok(Watched::default());
    }
    let before = storage(db).await?;
    let proofs = not_null_proofs(db).await?;
    // A statement names a table as the search path finds it; the database's own name for it is
    // what the hazard gives.
    let tables: BTreeSet<String> = before.iter().filter(|(_, s)| s.kind != "i").map(|(name, _)| name.clone()).collect();
    let resolve = |name: &str| -> Option<String> { tables.contains(name).then(|| name.to_string()).or_else(|| tables.iter().find(|k| k.rsplit_once('.').is_some_and(|(_, t)| t == name)).cloned()) };
    let mut hazards: Vec<Hazard> = Vec::new();
    let mut truncated: BTreeSet<String> = BTreeSet::new();
    let mut validated: BTreeSet<(String, String)> = BTreeSet::new();
    // The tables an earlier statement of the file locked against writes, until it commits.
    let mut locked: BTreeSet<String> = BTreeSet::new();
    // The indexes the file makes by name, which may be ones it dropped first, and those it builds
    // again concurrently, which blocks no writes; and the tables whose every index it so rebuilds.
    let mut made: BTreeSet<String> = BTreeSet::new();
    let mut reindexed: BTreeSet<String> = BTreeSet::new();
    // The columns an earlier statement of the file made not null, by table; the indexes it renamed,
    // each new name to the one before, and the key columns of those it made; and each primary key
    // added over an index, as (table, the index as the catalog names it before the file runs, or
    // its columns where the file makes it, the columns then made not null, the checks then
    // validated), whose key columns no not null or validated check holds it checks every row of.
    let mut nulled: BTreeSet<(String, String)> = BTreeSet::new();
    // The constraints an earlier statement of the file dropped, which prove nothing after.
    let mut dropped: BTreeSet<(String, String)> = BTreeSet::new();
    // What the file does to index names, in order, read against the catalog once it is parsed.
    enum Named {
        /// An index it makes: its table as written, its name, its key columns.
        Made(String, String, Vec<String>),
        /// One it renames: as written, its name as stored, and the name it takes.
        Renamed(String, String, String),
        /// A primary key added over one: its table as written and as the catalog names it, the
        /// index's name, and the columns then made not null, the checks then validated and the
        /// constraints then dropped.
        Keyed(String, String, String, BTreeSet<String>, BTreeSet<(String, String)>, BTreeSet<(String, String)>),
    }
    let mut named_events: Vec<Named> = Vec::new();
    let mut add = |table: &str, what: String| {
        let hazard = Hazard { table: table.to_string(), what };
        if !hazards.contains(&hazard) {
            hazards.push(hazard);
        }
    };
    // Its tree is read and dropped a level at a time.
    syntax::postgres::on_deep_stack(|| {
        if let Ok(result) = syntax::postgres::parse(&m.sql, 0) {
        for raw in &result.protobuf.stmts {
            match raw.stmt.as_ref().and_then(|s| s.node.as_ref()) {
                Some(N::AlterTableStmt(a)) => {
                    let Some(table) = a.relation.as_ref().and_then(|r| resolve(&named(r))) else { continue };
                    let mut locks = false;
                    for cmd in &a.cmds {
                        let Some(N::AlterTableCmd(cmd)) = &cmd.node else { continue };
                        if is(cmd.subtype, At::AtValidateConstraint) {
                            // A validation alone blocks no writes, but under a lock the file
                            // already holds it reads every row with writes blocked.
                            if locked.contains(&table) {
                                add(&table, format!("checks every row of {table} while an earlier statement's lock blocks writes to it"));
                            }
                            validated.insert((table.clone(), cmd.name.clone()));
                            continue;
                        }
                        locks = true;
                        if is(cmd.subtype, At::AtAddConstraint) {
                            let Some(N::Constraint(c)) = cmd.def.as_ref().and_then(|d| d.node.as_ref()) else { continue };
                            if is(c.contype, ConstrType::ConstrCheck) && !c.skip_validation {
                                add(&table, format!("checks every row of {table} while it blocks reads and writes to it"));
                            } else if is(c.contype, ConstrType::ConstrForeign) && !c.skip_validation {
                                add(&table, format!("checks every row of {table} while it blocks writes to it"));
                            } else if (is(c.contype, ConstrType::ConstrUnique) || is(c.contype, ConstrType::ConstrPrimary) || is(c.contype, ConstrType::ConstrExclusion)) && c.indexname.is_empty() {
                                add(&table, format!("builds an index on {table} while it blocks reads and writes to it"));
                            } else if !c.indexname.is_empty() {
                                // The index takes the constraint's name.
                                made.insert(c.conname.clone());
                                if is(c.contype, ConstrType::ConstrPrimary) {
                                    let set = nulled.iter().filter(|(t, _)| *t == table).map(|(_, column)| column.clone()).collect();
                                    let written = a.relation.as_ref().map(named).unwrap_or_default();
                                    named_events.push(Named::Keyed(written, table.clone(), c.indexname.clone(), set, validated.clone(), dropped.clone()));
                                }
                            }
                        } else if is(cmd.subtype, At::AtDropConstraint) {
                            dropped.insert((table.clone(), cmd.name.clone()));
                        } else if is(cmd.subtype, At::AtSetNotNull) {
                            nulled.insert((table.clone(), cmd.name.clone()));
                            let proven = proofs.get(&(table.clone(), cmd.name.clone())).is_some_and(|(name, valid)| *valid || validated.contains(&(table.clone(), name.clone())));
                            if !proven {
                                add(&table, format!("checks every row of {table} for a null in {} while it blocks reads and writes to it", quote_ident(&cmd.name)));
                            }
                        }
                    }
                    if locks {
                        locked.insert(table);
                    }
                }
                Some(N::IndexStmt(i)) => {
                    let columns: Option<Vec<String>> = i.index_params.iter().map(|p| match &p.node {
                        Some(N::IndexElem(e)) if !e.name.is_empty() => Some(e.name.clone()),
                        _ => None,
                    }).collect();
                    if let (Some(columns), Some(table)) = (columns, i.relation.as_ref()) {
                        named_events.push(Named::Made(named(table), i.idxname.clone(), columns));
                    }
                    if !i.concurrent {
                        made.insert(i.idxname.clone());
                        if let Some(table) = i.relation.as_ref().and_then(|r| resolve(&named(r))) {
                            add(&table, format!("builds an index on {table} while it blocks writes to it"));
                            locked.insert(table);
                        }
                    }
                }
                Some(N::ReindexStmt(r)) if r.params.iter().any(|p| matches!(&p.node, Some(N::DefElem(d)) if d.defname == "concurrently" && option_on(d))) => {
                    let Some(rel) = &r.relation else { continue };
                    if is(r.kind, syntax::postgres::protobuf::ReindexObjectType::ReindexObjectIndex) {
                        made.insert(rel.relname.clone());
                    } else if is(r.kind, syntax::postgres::protobuf::ReindexObjectType::ReindexObjectTable) {
                        reindexed.extend(resolve(&named(rel)));
                    }
                }
                Some(N::RenameStmt(r)) if is(r.rename_type, ObjectType::ObjectIndex) => {
                    made.insert(r.newname.clone());
                    if let Some(was) = &r.relation {
                        named_events.push(Named::Renamed(named(was), was.relname.clone(), r.newname.clone()));
                    }
                }
                Some(N::TruncateStmt(t)) => {
                    for r in &t.relations {
                        if let Some(N::RangeVar(r)) = &r.node {
                            truncated.extend(resolve(&named(r)));
                        }
                    }
                }
                _ => {}
            }
        }
        }
    });
    // Which index each name the file has moved names, by its schema as the catalog resolves it: the
    // catalog's under its name before the file ran, or the key columns of one the file made. A name
    // with no entry is the catalog's own; one the file moved its index out of holds none.
    let literal = |s: &str| format!("'{}'", s.replace('\'', "''"));
    // A relation's schema: as written, else as the catalog resolves its name.
    let namespace_of = async |db: &mut Db, name: &str| -> Option<String> {
        if let Some((schema, _)) = split_qualified(name) {
            return Some(schema);
        }
        db.rows(&format!("select n.nspname as ns from pg_class c join pg_namespace n on n.oid = c.relnamespace where c.oid = to_regclass({})", literal(name))).await.ok()?.first().map(|r| r.text("ns").to_string())
    };
    let mut bound: BTreeMap<(String, String), Result<String, Vec<String>>> = BTreeMap::new();
    let mut keyed = Vec::new();
    for event in named_events {
        match event {
            Named::Made(table, name, columns) => {
                if let Some(ns) = namespace_of(db, &table).await {
                    bound.insert((ns, name), Err(columns));
                }
            }
            Named::Renamed(written, old, new) => {
                // Unwritten, and where the catalog has none of the name, the one the file made under it.
                let made_as = {
                    let mut by_name = bound.keys().filter(|(_, n)| *n == old).map(|(ns, _)| ns.clone());
                    let first = by_name.next();
                    if by_name.next().is_none() { first } else { None }
                };
                let Some(ns) = namespace_of(db, &written).await.or(made_as) else { continue };
                // An index the name doesn't hold, the file's or the catalog's, Postgres doesn't rename:
                // `if exists` skips it, and without it the file fails.
                let index = match bound.get(&(ns.clone(), old.clone())) {
                    Some(Err(columns)) if columns.is_empty() => continue,
                    Some(index) => index.clone(),
                    None => {
                        let held = format!("select exists (select from pg_class where oid = to_regclass({}) and relkind in ('i', 'I'))::text as held", literal(&written));
                        if !db.rows(&held).await.ok().and_then(|r| r.first().map(|r| r.text("held") == "true")).unwrap_or(false) {
                            continue;
                        }
                        Ok(old.clone())
                    }
                };
                bound.insert((ns.clone(), new), index);
                bound.insert((ns, old), Err(vec![]));
            }
            Named::Keyed(written, table, index, set, validated, dropped) => {
                let ns = namespace_of(db, &written).await;
                let index = ns.and_then(|ns| bound.get(&(ns, index.clone())).cloned()).unwrap_or(Ok(index));
                keyed.push((table, index, set, validated, dropped));
            }
        }
    }
    for (table, index, set, validated, dropped) in keyed {
        let literal = |s: &str| format!("'{}'", s.replace('\'', "''"));
        let open = match &index {
            Ok(index) => {
                db.rows(&format!(
                    "select a.attname as name from pg_index i join pg_class c on c.oid = i.indexrelid join pg_attribute a on a.attrelid = i.indrelid and a.attnum = any((i.indkey::int2[])[0:i.indnkeyatts - 1])
                    where i.indrelid = to_regclass({}) and c.relname = {} and not a.attnotnull order by a.attnum",
                    literal(&table),
                    literal(index)
                ))
                .await?
            }
            // A name the file moved its index out of holds none.
            Err(columns) if columns.is_empty() => vec![],
            Err(columns) => {
                let names = columns.iter().map(|c| literal(c)).collect::<Vec<_>>().join(", ");
                db.rows(&format!("select attname as name from pg_attribute where attrelid = to_regclass({}) and attname in ({names}) and not attnotnull order by attnum", literal(&table))).await?
            }
        };
        // A not null a validated check proves is set without reading a row.
        let proven = |column: &String| proofs.get(&(table.clone(), column.clone())).is_some_and(|(name, valid)| !dropped.contains(&(table.clone(), name.clone())) && (*valid || validated.contains(&(table.clone(), name.clone()))));
        for column in open.iter().map(|r| r.text("name").to_string()).filter(|c| !set.contains(c) && !proven(c)) {
            add(&table, format!("checks every row of {table} for a null in {} while it blocks reads and writes to it", quote_ident(&column)));
        }
    }
    // A sequence moved to a new start reads each column it gives values to, its table locked
    // against writes until the file commits: every row of a table that was there before, where no
    // index serves the column's max and min (a valid btree index that leads with it, over every
    // row). Which columns those are, and their indexes, is read from the catalog before the file
    // runs and after, running nothing more, a column at a time and by its number, which a rename
    // keeps; what the file changes ahead of the read, from its parse. One the sequence gives values
    // to in both counts; one only after counts where the file sets its default to the sequence, or
    // gives the sequence an owner, ahead of the read; and one only before unless the file changes its default
    // ahead of the read. Likewise an index there before serves the read unless the file drops it
    // ahead of it (or the key it backs), and one there only after where the file makes it ahead of it. Where the sequence
    // isn't found before the file runs (an identity's column renamed in it), what it gives values to
    // after counts.
    let (opens, closes) = crate::diff::postgres::SEQUENCE_READ;
    let lines: Vec<&str> = m.sql.lines().collect();
    let reads: Vec<(usize, &str)> = lines.iter().enumerate().filter(|(_, l)| l.contains("set_config('reylo.sequence_goal', goal::text")).filter_map(|(k, l)| l.strip_prefix(opens).and_then(|rest| rest.split_once(closes)).map(|(s, _)| (k, s))).collect();
    // Each column the sequence gives values to: its table, the table's oid and name, its number and
    // name, and the indexes that serve it.
    type Fed = Vec<(String, String, String, String, String, Vec<String>)>;
    let fed = |sequence: &str| {
        format!(
            "select format('%s', c.rel) as t, c.rel::oid::text as oid, (select relname from pg_class where oid = c.rel) as rel, a.attnum::text as num, c.attname::text as col, \
            coalesce((select string_agg(x.relname, ' ') from pg_index i join pg_class x on x.oid = i.indexrelid join pg_am am on am.oid = x.relam \
              where i.indrelid = c.rel and i.indkey[0] = a.attnum and i.indisvalid and i.indpred is null and am.amname = 'btree'), '') as served \
            from (select ({sequence})::regclass as s) q, lateral ({}) c left join pg_attribute a on a.attrelid = c.rel and a.attname = c.attname where c.plain",
            crate::diff::postgres::sequence_columns("q.s")
        )
    };
    let columns = |rows: &[crate::db::Row]| -> Fed { rows.iter().map(|r| (r.text("t").to_string(), r.text("oid").to_string(), r.text("rel").to_string(), r.text("num").to_string(), r.text("col").to_string(), r.text("served").split_whitespace().map(String::from).collect())).collect() };
    let mut was: Vec<Option<Fed>> = Vec::new();
    for (_, sequence) in &reads {
        let known = db.rows(&format!("select ({sequence})::regclass is not null as known")).await.ok().and_then(|r| r.first().map(|r| r.flag("known"))).unwrap_or(false);
        was.push(if known { db.rows(&fed(sequence)).await.ok().map(|rows| columns(&rows)) } else { None });
    }
    // The indexes each key dropped ahead of a read takes with it: its own and, under a partitioned
    // table, those attached beneath it; a constraint the catalog doesn't hold yet (made in the
    // file) by its name, as Postgres names a key's index.
    let mut aheads = ahead_of_reads(&m.sql);
    for ahead in aheads.iter_mut().filter(|a| !a.keys.is_empty()) {
        let literal = |t: &str| format!("'{}'", t.replace('\'', "''"));
        let names = ahead.keys.iter().flat_map(|(tables, k)| tables.iter().map(move |t| (t, k))).map(|(t, k)| format!("({}, {})", literal(t), literal(k))).collect::<Vec<_>>().join(", ");
        // A key owns its index; a foreign key only names the one it references, which stays.
        let rows = db
            .rows(&format!(
                "with recursive k as (select n.conindid as i from pg_constraint n join pg_class t on t.oid = n.conrelid where (t.relname, n.conname) in ({names}) and n.contype in ('p', 'u', 'x') and n.conindid <> 0 \
                union select h.inhrelid from pg_inherits h join k on h.inhparent = k.i) select relname from k join pg_class c on c.oid = k.i"
            ))
            .await
            .unwrap_or_default();
        let known: BTreeSet<(String, String)> = db.rows(&format!("select t.relname, n.conname from pg_constraint n join pg_class t on t.oid = n.conrelid where (t.relname, n.conname) in ({names})")).await.unwrap_or_default().iter().map(|r| (r.text("relname").to_string(), r.text("conname").to_string())).collect();
        ahead.indexes.extend(rows.iter().map(|r| r.text("relname").to_string()));
        // One drop, under whichever of its names the catalog knows: by its name alone where neither.
        let unknown: Vec<String> = ahead.keys.iter().filter(|(tables, k)| !tables.iter().any(|t| known.contains(&(t.clone(), k.clone())))).map(|(_, k)| k.clone()).collect();
        ahead.indexes.extend(unknown);
    }
    run(db, m).await?;
    let mut found: Vec<String> = Vec::new();
    for (k, ((_, sequence), was)) in reads.iter().zip(&was).enumerate() {
        let now = db.rows(&fed(sequence)).await.map(|rows| columns(&rows)).unwrap_or_default();
        let ahead = aheads.get(k).cloned().unwrap_or_default();
        let owner = db.rows(&format!("select relname from pg_class where oid = ({sequence})::regclass")).await.ok().and_then(|r| r.first().map(|r| r.text("relname").to_string())).unwrap_or_default();
        // Served where the read runs: by an index there before that the file doesn't drop ahead of
        // it, or one there after that the file makes ahead of it.
        let dropped = |i: &String| ahead.indexes.contains(i);
        let served = |then: &[String], after: &[String]| then.iter().any(|i| after.contains(i) || !dropped(i)) || after.iter().any(|i| !then.contains(i) && ahead.indexes.contains(i));
        let mut read: Vec<(String, String)> = Vec::new();
        match was {
            None => read.extend(now.iter().filter(|(_, _, _, _, _, after)| after.is_empty()).map(|(t, oid, _, _, _, _)| (t.clone(), oid.clone()))),
            Some(was) => {
                for (t, oid, rel, num, col, after) in &now {
                    let unserved = match was.iter().find(|(_, o, _, n, _, _)| o == oid && n == num) {
                        Some((_, _, _, _, _, then)) => !served(then, after),
                        // Given to the column ahead of the read: by a default set there, or ownership.
                        None => (ahead.fed.contains(&(rel.clone(), col.clone(), owner.clone())) || ahead.owned.contains(&owner)) && !served(&[], after),
                    };
                    if unserved {
                        read.push((t.clone(), oid.clone()));
                    }
                }
                // Taken from the column after the read, where no default change ahead of it took it.
                for (t, oid, rel, _, col, then) in was.iter().filter(|(_, o, _, n, _, _)| !now.iter().any(|(_, o2, _, n2, _, _)| o2 == o && n2 == n)) {
                    if !served(then, &[]) && !ahead.defaults.contains(&(rel.clone(), col.clone())) {
                        read.push((t.clone(), oid.clone()));
                    }
                }
            }
        }
        for (table, oid) in read {
            if before.values().any(|s| s.oid == oid) && !found.contains(&table) {
                found.push(table);
            }
        }
    }
    for table in &found {
        add(table, format!("reads every row of {table} while it blocks writes to it, to move a sequence past them"));
    }
    // A table renamed keeps its storage; one given new storage was copied, but for a truncate,
    // which empties it at once. An index given new storage on a table that wasn't copied was
    // built again, reading every row while its table's lock blocks reads and writes.
    let after = storage(db).await?;
    let moved = |s: &Stored| after.values().any(|a| a.oid == s.oid && a.file != s.file);
    let mut copied: BTreeSet<String> = BTreeSet::new();
    for (table, s) in before.iter().filter(|(_, s)| s.kind == "r" || s.kind == "m") {
        if !truncated.contains(table) && moved(s) {
            copied.insert(table.clone());
            hazards.retain(|h| &h.table != table);
            hazards.push(Hazard { table: table.clone(), what: format!("rewrites {table}, copying every row while it blocks reads and writes to it") });
        }
    }
    // Postgres builds an index again under its name with a new oid, so an index is followed by its
    // name: there with other storage, where the file didn't make one of that name itself.
    let rebuilt = |name: &str, s: &Stored| after.get(name).is_some_and(|a| a.kind == "i" && (a.oid != s.oid || a.file != s.file));
    for (index, s) in before.iter().filter(|(_, s)| s.kind == "i") {
        let bare = index.rsplit_once('.').map_or(index.as_str(), |(_, n)| n).trim_matches('"');
        if !truncated.contains(&s.table) && !copied.contains(&s.table) && !reindexed.contains(&s.table) && !made.contains(bare) && rebuilt(index, s) {
            let hazard = Hazard { table: s.table.clone(), what: format!("builds {index} again, reading every row of {} while it blocks reads and writes to it", s.table) };
            if !hazards.contains(&hazard) {
                hazards.push(hazard);
            }
        }
    }
    Ok(hazards.into())
}

#[cfg(test)]
mod tests {

    #[test]
    fn an_index_name_keeps_a_space_beyond_ascii_and_its_case_beyond_ascii() {
        let c = super::NAMED.captures("create unique index Édition\u{3000} on t (x)").unwrap();
        assert_eq!(super::stored(&c[3]), "Édition\u{3000}");
        assert_eq!(super::stored(&super::NAMED.captures("CREATE INDEX IF NOT EXISTS T_X ON t (x)").unwrap()[3]), "t_x");
    }

    #[test]
    fn what_a_file_changes_ahead_of_each_read_is_read_from_its_parse() {
        let read = "do $reylo$ declare s regclass := 'public.order_no'; goal numeric := 1000; begin perform set_config('reylo.sequence_goal', goal::text, true); end $reylo$;";
        let sql = format!(
            "comment on sequence order_no is 'Generates orders id values';\nalter table orders alter column total set default nextval('public.order_no'::regclass);\nalter table orders alter column code set default nextval('other_no');\nalter table orders alter column dotted set default nextval('public.\"order.no\"');\nalter table orders rename to purchases;\nalter table purchases drop constraint orders_pk;\ndrop index \"orders$Idx\", ORDERS_ID;\nalter sequence tag_no owned by tags.id;\n{read}\nalter table orders alter column id drop default;\ndrop index later_idx;\n{read}\n"
        );
        let aheads = super::ahead_of_reads(&sql);
        assert_eq!(aheads.len(), 2);
        let first = &aheads[0];
        assert_eq!(first.defaults.iter().cloned().collect::<Vec<_>>(), [("orders".to_string(), "code".to_string()), ("orders".to_string(), "dotted".to_string()), ("orders".to_string(), "total".to_string())], "a comment's words change nothing");
        assert_eq!(first.fed.iter().cloned().collect::<Vec<_>>(), [("orders".to_string(), "code".to_string(), "other_no".to_string()), ("orders".to_string(), "dotted".to_string(), "order.no".to_string()), ("orders".to_string(), "total".to_string(), "order_no".to_string())]);
        assert_eq!(first.indexes.iter().cloned().collect::<Vec<_>>(), ["orders$Idx", "orders_id"]);
        assert_eq!(first.keys, [(vec!["orders".to_string(), "purchases".to_string()], "orders_pk".to_string())]);
        assert_eq!(first.owned.iter().cloned().collect::<Vec<_>>(), ["tag_no"]);
        assert!(aheads[1].defaults.contains(&("orders".to_string(), "id".to_string())) && aheads[1].indexes.contains("later_idx"));
    }


    use super::*;

    fn plan(statements: &[&str]) -> Plan {
        Plan { statements: statements.iter().map(|s| s.to_string()).collect(), ..Plan::default() }
    }

    fn existing(names: &[&str]) -> Existing {
        Existing::of(names)
    }

    fn strings(statements: &[&str]) -> Vec<String> {
        statements.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn asks_mysql_to_change_a_table_letting_writes_through() {
        let options = syntax::mysql::Options::default();
        for enables in ["alter table t enable keys", "alter table `t` rename to u, enable keys", "ALTER TABLE t ENABLE /* x */ KEYS, rename as u", "alter table t /*!50000 enable keys */", "alter table t disable keys, enable keys"] {
            assert_eq!(switches_keys(enables, options), Some(true), "{enables}");
        }
        for not in ["alter table t disable keys", "alter table t enable keys, disable keys", "alter table t rename to u", "alter table t rename as u", "alter table t rename u", "alter table t rename to `enable keys`", "alter table t comment 'enable keys'", "alter table t add column enable int, add index `keys` (enable)", "alter table t /*!90000 enable keys, */ rename to u", "alter table t no such clause, enable keys", "alter table t rename to \"u\""] {
            assert_ne!(switches_keys(not, options), Some(true), "{not}");
        }
        assert_eq!(Some(true), switches_keys("alter table t /*!90000 enable keys, */ rename to u", syntax::mysql::Options { version: 90001, ..options }));
        assert_eq!(Some(true), switches_keys("alter table t rename to \"u\", enable keys", syntax::mysql::Options { ansi_quotes: true, ..options }));
        let tried = |s: &str| with_option(s, "lock=none").map(|(t, s)| format!("{t}: {s}"));
        assert_eq!(tried("alter table people modify column mood enum('ok') not null").as_deref(), Some("people: alter table people lock=none, modify column mood enum('ok') not null"));
        assert_eq!(tried("alter table readings\n  modify column level tinyint,\n  modify column code varchar(3)").as_deref(), Some("readings: alter table readings\n  lock=none, modify column level tinyint,\n  modify column code varchar(3)"));
        // A partitioning clause takes the option before it with no comma.
        assert_eq!(tried("alter table m partition by hash (id) partitions 4").as_deref(), Some("m: alter table m lock=none partition by hash (id) partitions 4"));
        assert_eq!(tried("alter table `order` remove partitioning").as_deref(), Some("order: alter table `order` lock=none remove partitioning"));
        assert_eq!(tried("alter table `a``` modify column n bigint").as_deref(), Some("a`: alter table `a``` lock=none, modify column n bigint"));
        assert_eq!(mysql_tables_made(["create table `a``` (id int); create table if not exists b (id int); create table C (id int)"]), ["a`".to_string(), "c".to_string()].into_iter().collect());
        assert_eq!(tried("alter table m add partition (partition p2 values less than (3))").as_deref(), Some("m: alter table m lock=none, add partition (partition p2 values less than (3))"));
        assert_eq!(tried("create table t (id int)"), None);
        assert_eq!(tried("alter table app.users add column bio text"), None);
        // On a copy of the table.
        let reads = |s: &str| read_alter(s, "probe", options, |table| table == "t" || table == "order").asks;
        let tries = |instant: &str, own: bool, in_place: bool, rest: Rest| {
            let with = |algorithm: &str| format!("alter table probe algorithm={algorithm}{instant}");
            Some(Asks::Try(Try { instant: with("instant"), in_place, own: own.then(|| with("inplace")), rest }))
        };
        for (sql, instant) in [
            ("alter table `order` rename column n to m", ", rename column n to m"),
            ("alter table t rename to u, modify column v bigint", ", modify column v bigint"),
            ("alter table t remove partitioning", " remove partitioning"),
            ("alter table t add column n int partition by hash (id) partitions 4", ", add column n int partition by hash (id) partitions 4"),
            ("alter table t rename u, comment 'algorithm=copy, rename to u' partition by key () partitions 2", ", comment 'algorithm=copy, rename to u' partition by key () partitions 2"),
            ("alter table t reorganize partition p1 into (partition p1 values less than (3))", ", reorganize partition p1 into (partition p1 values less than (3))"),
            ("alter table t add partition (partition p2 values less than (3))", ", add partition (partition p2 values less than (3))"),
            ("alter table t add column n int /*!90000 , lock=none */", ", add column n int"),
            ("alter table t rename column a to b, rename to u", ", rename column a to b"),
            ("alter table m drop check c", ", drop check c"),
        ] {
            assert_eq!(reads(sql), tries(instant, false, false, Rest::Unknown), "{sql}");
        }
        for (sql, instant, in_place) in [
            ("alter table t algorithm inplace, rename to u, modify column v int, lock=none", ", modify column v int", false),
            ("alter table t lock=none partition by hash (id) partitions 4", " partition by hash (id) partitions 4", false),
            ("alter table t add column n int /*!50000 , lock=none */ /*!90000 , algorithm=copy */", ", add column n int", false),
            ("alter table t algorithm=copy, add column n int, algorithm=default", ", add column n int", false),
            ("alter table t algorithm=inplace, add column n int, algorithm=instant", ", add column n int", false),
            ("alter table t add column n int, algorithm=inplace", ", add column n int", true),
            ("alter table t drop n, algorithm=inplace", ", drop n", true),
        ] {
            assert_eq!(reads(sql), tries(instant, true, in_place, Rest::Unknown), "{sql}");
        }
        assert_eq!(read_alter("alter table \"t\" add column n int", "probe", syntax::mysql::Options { ansi_quotes: true, ..options }, |_| true).asks, tries(", add column n int", true, false, Rest::Unknown));
        for copies in ["alter table t add column n int, algorithm=copy", "alter table t algorithm = instant, add column n int, ALGORITHM COPY", "alter table t rename to u, /*!50000 algorithm=copy */", "alter table t algorithm=copy, drop partition p", "alter table t algorithm=copy, add partition (partition p2 values less than (3))"] {
            assert_eq!(reads(copies), Some(Asks::Copy), "{copies}");
        }
        for nothing in ["alter table t rename to u", "alter table t rename as `u`", "alter table t rename = u, lock=exclusive", "alter table t rename u, algorithm=inplace", "alter table t drop foreign key f, drop check c", "alter table t lock=none", "alter table m drop foreign key f", "alter table m enable keys", "alter table t rename u, disable keys, enable keys"] {
            assert_eq!(reads(nothing), Some(Asks::Nothing), "{nothing}");
        }
        for unknown in ["alter table t exchange partition p with table x", "alter table t check partition p", "alter table t optimize partition p", "alter table t repair partition p", "alter table t analyze partition p", "alter table t import partition p tablespace", "alter table t algorithm=copy, truncate partition p", "alter table t algorithm=copy, discard partition p tablespace", "alter table t algorithm=copy, discard tablespace", "alter table t algorithm=copy, import tablespace", "alter table t algorithm=copy, secondary_unload"] {
            assert_eq!(reads(unknown), Some(Asks::Unknown), "{unknown}");
        }
        // What reads no row, where the copy lacks what it names.
        assert_eq!(reads("alter table t drop foreign key f, rename key a to b"), tries(", drop foreign key f, rename key a to b", false, false, Rest::Nothing));
        assert_eq!(reads("alter table t rename index a to b"), tries(", rename index a to b", false, false, Rest::Nothing));
        assert_eq!(reads("alter table t drop check c, add column n int"), tries(", drop check c, add column n int", false, false, Rest::Try("alter table probe algorithm=instant, add column n int".into())));
        assert_eq!(reads("alter table t drop check c, drop check d remove partitioning"), tries(", drop check c, drop check d remove partitioning", false, false, Rest::Try("alter table probe algorithm=instant remove partitioning".into())));
        // Beside a change made instantly, one that isn't has the whole made in place.
        for (sql, instant) in [("alter table t drop foreign key f, add column n int", ", drop foreign key f, add column n int"), ("alter table t rename index a to b, add column n int", ", rename index a to b, add column n int"), ("alter table t drop check c, rename key a to b, add column n int", ", drop check c, rename key a to b, add column n int"), ("alter table t drop foreign key f remove partitioning", ", drop foreign key f remove partitioning"), ("alter table t drop foreign key f, enable keys", ", drop foreign key f, enable keys"), ("alter table t drop check c, disable keys", ", drop check c, disable keys"), ("alter table m rename index a to b", ", rename index a to b"), ("alter table m drop check c, add column n int", ", drop check c, add column n int")] {
            assert_eq!(reads(sql), tries(instant, false, false, Rest::Unknown), "{sql}");
        }
        assert_eq!(reads("alter table t no such clause"), None);
        let read = |s: &str| {
            let r = read_alter(s, "probe", options, |_| true);
            (r.table, r.text)
        };
        assert_eq!(read("alter table /*!90000 posts */ `a``b` comment 'x partition by y', drop /* z */ column c"), (Some("a`b".into()), "alter table `a``b` comment '', drop column c".into()));
        assert_eq!(read("alter table app.users comment \"x\""), (None, "alter table app.users comment ''".into()));
        assert_eq!(read("alter table t add c int invisible comment 'x'"), (None, "alter table t add c int invisible comment 'x'".into()));
        assert_eq!(read("alter table /*!90000 posts */ users add c int invisible").0, Some("users".into()));
        let after = |s: &str| {
            let r = read_alter(s, "probe", options, |table| table == "t");
            (r.renames, r.unchecks, r.neutral)
        };
        for neutral in ["alter table t add column n int", "alter table t drop foreign key f, rename index a to b", "alter table t drop foreign key f", "alter table t lock=none, add n int, add m int"] {
            assert_eq!(after(neutral), (None, false, true), "{neutral}");
        }
        for not in ["alter table t rename column a to b", "alter table t add column n int, rename column a to b", "alter table t add column n int remove partitioning", "alter table t drop column n", "alter table t add c int invisible", "alter table t add column n int, algorithm=copy", "alter table t check partition p"] {
            assert_eq!(after(not), (None, not.contains("invisible"), false), "{not}");
        }
        for (sql, neutral) in [("alter table t drop check c", true), ("alter table m drop check c", false), ("alter table t add column n int, drop check c", false), ("alter table t drop constraint c", false), ("alter table t algorithm=copy, drop check c", false)] {
            assert_eq!(after(sql), (None, true, neutral), "{sql}");
        }
        for renames in ["alter table t rename to u", "alter table t rename `u`", "alter table t add column n int, rename as u", "alter table t algorithm=copy, rename = u", "alter table t rename to v, rename to u"] {
            assert_eq!(after(renames).0, Some(Some("u".into())), "{renames}");
        }
        assert_eq!(after("alter table t add c int invisible, rename u").0, Some(None));
        // One the grammar doesn't read.
        let texts = |s: &str| match read_text(s, "probe", options) {
            Some(Text::Try(tried, own)) => Some((tried, own)),
            _ => None,
        };
        for (sql, copies) in [("add c int invisible, algorithm=copy", true), ("algorithm copy, add c int invisible, rename u", true), ("algorithm=inplace, add c int invisible, ALGORITHM = COPY", true), ("algorithm=copy, add c int invisible, algorithm=default", false), ("add c int invisible comment ', algorithm=copy'", false), ("modify column algorithm int invisible", false), ("algorithm=copy, truncate partition p, no such clause", false), ("algorithm=copy, discard tablespace, no such clause", false), ("add c int invisible /*!90000 , algorithm=copy */", false)] {
            assert_eq!(read_text(&format!("alter table t {sql}"), "probe", options) == Some(Text::Copy), copies, "{sql}");
        }
        assert_eq!(read_text("alter table \"t\" add c int invisible, algorithm=copy", "probe", options), Some(Text::Copy));
        assert_eq!(texts("alter table `t` modify column h int not null invisible"), Some(("alter table probe algorithm=instant, modify column h int not null invisible".into(), false)));
        assert_eq!(texts("alter table t rename column a to b, add c int invisible, lock=none"), Some(("alter table probe algorithm=instant, rename column a to b, add c int invisible, lock=none".into(), true)));
        assert_eq!(texts("alter table t modify column exchange int invisible comment 'a\\'b'"), Some(("alter table probe algorithm=instant, modify column exchange int invisible comment 'a\\'b'".into(), false)));
        for moves in ["alter table t add c int invisible, rename to u", "alter table t add c int invisible, rename u", "alter table t exchange partition p with table x, no such clause", "alter table t check partition p extended", "alter table t analyze partition all", "alter table \"t\" add c int invisible", "alter table app.t add c int invisible", "alter table /*!90000 posts , */ t add c int invisible", "alter table t add c int invisible, rename /*!90000 column */ u"] {
            assert_eq!(texts(moves), None, "{moves}");
        }
        let (bare, quotes) = (syntax::mysql::Options { backslash_escapes: false, ..options }, syntax::mysql::Options { ansi_quotes: true, ..options });
        for (sql, options, tried) in [("comment 'a\\b'", bare, false), ("comment 'a'", bare, true), ("comment 'a\\b'", quotes, true), ("comment 'a\\b\"'", quotes, false), ("comment '\"'", quotes, true), ("comment 'a\\b\"'", options, true)] {
            assert_eq!(read_text(&format!("alter table t add c int invisible {sql}"), "probe", options).is_some(), tried, "{sql}");
        }
        assert_eq!(mysql_hazard("alter table m reorganize partition p1, pmax into (partition p2 values less than (3), partition pmax values less than maxvalue)", "m", false), "reorganizes m's partitions p1, pmax, copying their rows while it blocks writes to it");
        assert_eq!(mysql_hazard("alter table m partition by hash (id) partitions 4", "m", false), "partitions m anew, copying every row while it blocks writes to it");
        assert_eq!(mysql_hazard("alter table p modify column n bigint", "p", true), "rewrites p, copying every row while it blocks reads and writes to it");
        assert_eq!(mysql_hazard("alter table p add fulltext index f (body)", "p", false), "blocks writes to p while it reads every row");
        assert_eq!(named_lock("alter table p modify column n bigint, lock = shared").map(|(l, ..)| l).as_deref(), Some("SHARED"));
        assert_eq!(named_lock("alter table p lock=exclusive, modify column n bigint, lock=default").map(|(l, s, e)| format!("{l} {s} {e}")).as_deref(), Some("DEFAULT 59 66"));
        assert_eq!(named_lock("alter table p add column lock int"), None);
    }

    /// A table named in double quotes, as `ANSI_QUOTES` reads them, on the server `REYLO_TEST_MYSQL`
    /// names and skipped without it.
    #[cfg(feature = "cli")]
    #[tokio::test(flavor = "current_thread")]
    async fn reads_a_mysql_table_named_in_double_quotes() {
        let Ok(url) = std::env::var("REYLO_TEST_MYSQL") else { return };
        let name = format!("reylo_quotes_{}", std::process::id());
        let mut db = Db::Mysql(crate::db::open_mysql(&format!("{}/mysql", url.trim_end_matches('/'))).await.unwrap());
        db.exec(&format!("create database {name}")).await.unwrap();
        db.exec(&format!("use {name}")).await.unwrap();
        db.exec("set session sql_mode = concat(@@session.sql_mode, ',ANSI_QUOTES')").await.unwrap();
        db.exec("create table `t\"t` (id int not null, v int, s int, primary key (id))").await.unwrap();
        db.exec("create table keyed (id int not null, v int, primary key (id), key (v)) engine=myisam").await.unwrap();
        db.exec("insert into keyed values (1, 1), (2, 2)").await.unwrap();
        db.exec("create table part (id int not null, v int) engine=myisam").await.unwrap();
        for plain in ["spare", "other", "one", "two", "three", "four"] {
            db.exec(&format!("create table {plain} (id int not null, v int, primary key (id))")).await.unwrap();
        }
        for merge in ["merged", "gathered"] {
            db.exec(&format!("create table {merge} (id int not null, v int) engine=merge union=(part)")).await.unwrap();
        }
        db.exec("alter table keyed disable keys").await.unwrap();
        for (sql, says) in [
            ("alter table \"t\"\"t\" add column n int", ""),
            ("alter table \"t\"\"t\" modify column v bigint", "rewrites t\"t, copying every row while it blocks writes to it"),
            ("lock tables \"t\"\"t\" write; alter table \"t\"\"t\" add key ks (s); alter table \"t\"\"t\" drop key ks; unlock tables", "may block reads and writes to t\"t while it reads every row: it couldn't be tried as written on an empty copy"),
            ("lock tables one write, two write; alter table one rename to old; rename table two to one; alter table one modify column v bigint; unlock tables", "may block reads and writes to one while it reads every row: it couldn't be tried as written on an empty copy"),
            ("lock tables three write, four write; drop table three; alter table four rename to three; alter table three modify column v bigint; unlock tables", "may block reads and writes to three while it reads every row: it couldn't be tried as written on an empty copy"),
            ("lock tables spare write, other write; drop table spare; alter table other add column n int invisible, rename to spare; alter table spare modify column v bigint; unlock tables", "may block reads and writes to other while it reads every row: it couldn't be tried as written on an empty copy / may block reads and writes to spare while it reads every row: it couldn't be tried as written on an empty copy"),
            ("alter table \"merged\" add key kv (v)", "may block writes to merged while it reads every row: its engine may keep no rows of its own"),
            ("lock tables gathered write; alter table gathered comment 'x', algorithm=copy; unlock tables", "may block reads and writes to gathered while it reads every row: it couldn't be tried as written on an empty copy"),
            ("alter table \"t\"\"t\" modify column v int, lock=shared", "may block writes to t\"t while it reads every row: it names its own lock"),
            ("alter table \"t\"\"t\" modify column v bigint, lock=exclusive", "may block reads and writes to t\"t while it reads every row: it names its own lock"),
            ("lock tables \"t\"\"t\" write; alter table \"t\"\"t\" modify column s bigint; unlock tables", "rewrites t\"t, copying every row while it blocks reads and writes to it"),
            ("alter table \"keyed\" rename to \"kept\", enable keys", "blocks reads and writes to keyed while it reads every row"),
            ("alter table \"kept\" rename to \"keyed\", modify column v bigint", "rewrites kept, copying every row while it blocks writes to it"),
            ("alter table \"keyed\" rename to \"kept\", modify column v int", "rewrites keyed, copying every row while it blocks writes to it"),
        ] {
            let file = Migration { name: "quoted".into(), time: String::new(), path: Default::default(), sql: sql.into() };
            let found = run_watched(&mut db, &file).await.unwrap();
            assert_eq!(found.hazards.iter().chain(&found.unknown).map(|h| h.what.as_str()).collect::<Vec<_>>().join(" / "), says, "{sql}");
        }
        assert!(mysql_reading(&mut db).await.unwrap().backslash_escapes);
        db.exec("set session sql_mode = concat(@@session.sql_mode, ',NO_BACKSLASH_ESCAPES')").await.unwrap();
        assert!(!mysql_reading(&mut db).await.unwrap().backslash_escapes);
        // `without` leaves out a table's lines, whether they are known.
        let line = |table: &str| Hazard { table: table.into(), what: String::new() };
        let of = || Watched { hazards: vec![line("a"), line("B")], unknown: vec![line("B"), line("c")] };
        let left = of().without(&["b".to_string()].into_iter().collect());
        assert_eq!((left.hazards, left.unknown), (vec![line("a")], vec![line("c")]));
        // What an executable comment holds is read as the server's version says.
        let written = db.rows("select version() as v").await.unwrap()[0].text("v").to_string();
        let version = written.split(|c: char| !c.is_ascii_digit()).take(3).fold(0, |v, n| v * 100 + n.parse::<u32>().unwrap());
        for (asks, says) in [(version, 1), (version + 1, 0)] {
            let file = Migration { name: "versioned".into(), time: String::new(), path: Default::default(), sql: format!("lock tables \"t\"\"t\" write; alter table \"t\"\"t\" add column c{asks} int /*!{asks} , algorithm=copy */; unlock tables") };
            assert_eq!(run_watched(&mut db, &file).await.unwrap().hazards.len(), says, "{asks}");
        }
        // A file that fails leaves the session no lock.
        let file = Migration { name: "fails".into(), time: String::new(), path: Default::default(), sql: "lock tables kept write; alter table kept disable keys; alter table kept enable keys; alter table kept drop column nope; unlock tables".into() };
        assert!(run_watched(&mut db, &file).await.is_err());
        db.exec("create table free (id int)").await.unwrap();
        db.exec(&format!("drop database {name}")).await.unwrap();
        assert!(mysql_tables_made(["create table \"t\"\"t\" (id int)"]).contains("t\"t"));
        let pairs = |s: &str| renamed_pairs(&crate::sql::tokenize(s, Dialect::Mysql));
        assert_eq!(pairs("rename table a to `B`, c to d"), Some(vec!["a".into(), "b".into(), "c".into(), "d".into()]));
        assert_eq!(pairs("RENAME TABLES a TO b"), Some(vec!["a".into(), "b".into()]));
        for unread in ["rename table app.a to b", "rename table a to app.b", "rename table a", "rename user a to b", "rename table a to b c", "rename table `ΟΣ` to b", "rename table a to Ä"] {
            assert_eq!(pairs(unread), None, "{unread}");
        }
        for rename in ["alter table a rename to b", "alter table a rename `b`", "alter table a add c int, rename as b, add d int", "alter table a rename = b", "rename table x to y, a to b", "rename tables a to b"] {
            assert!(mysql_tables_made(["create table b (id int)", rename]).is_empty(), "{rename}");
            assert!(mysql_tables_made([rename, "create table b (id int)"]).contains("b"), "{rename}");
        }
        for not in ["alter table a rename column c to b", "alter table a rename index c to b", "alter table a rename key c to b", "alter table a comment 'rename to b'", "alter table b add c int"] {
            assert!(mysql_tables_made(["create table b (id int)", not]).contains("b"), "{not}");
        }
    }

    #[test]
    fn leaves_a_plan_with_nothing_to_lock_alone() {
        assert_eq!(lock_safe(&plan(&["create table t (id int)", "alter table users add column bio text"]), &existing(&["users"])), None);
        // A new table has no rows to read.
        assert_eq!(lock_safe(&plan(&["create table t (id int)", "create index t_id on t (id)", "alter table t add constraint t_pos check (id > 0)"]), &existing(&["users"])), None);
    }

    #[test]
    fn validates_constraints_in_a_later_file() {
        let files = lock_safe(&plan(&["alter table users add constraint n_pos check (n > 0)", "alter table posts add constraint posts_user_id_fkey foreign key (user_id) references users(id)"]), &existing(&["users", "posts"])).unwrap();
        assert_eq!(
            files,
            vec![
                vec!["alter table users add constraint n_pos check (n > 0) not valid".to_string(), "alter table posts add constraint posts_user_id_fkey foreign key (user_id) references users(id) not valid".to_string()],
                vec!["alter table users validate constraint n_pos".to_string(), "alter table posts validate constraint posts_user_id_fkey".to_string()],
            ]
        );
    }

    #[test]
    fn proves_not_null_with_a_check_first() {
        let files = lock_safe(&plan(&["alter table users alter column email set not null"]), &existing(&["users"])).unwrap();
        assert_eq!(
            files,
            vec![
                vec!["alter table users add constraint email_not_null check (email is not null) not valid".to_string()],
                vec!["alter table users validate constraint email_not_null".to_string(), "alter table users alter column email set not null".to_string(), "alter table users drop constraint email_not_null".to_string()],
            ]
        );
    }

    #[test]
    fn validates_everything_before_any_column_is_made_not_null() {
        let files = lock_safe(&plan(&["alter table users alter column a set not null", "alter table users alter column b set not null"]), &existing(&["users"])).unwrap();
        assert_eq!(
            files[1],
            vec![
                "alter table users validate constraint a_not_null".to_string(),
                "alter table users validate constraint b_not_null".to_string(),
                "alter table users alter column a set not null".to_string(),
                "alter table users drop constraint a_not_null".to_string(),
                "alter table users alter column b set not null".to_string(),
                "alter table users drop constraint b_not_null".to_string(),
            ]
        );
    }

    #[test]
    fn keeps_a_not_null_an_identity_or_a_primary_key_needs() {
        // Adding an identity, or a primary key, refuses a column not yet not null.
        assert_eq!(lock_safe(&plan(&["alter table v alter column r set not null", "alter table v alter column r add generated always as identity"]), &existing(&["v"])), None);
        // The key's index is built concurrently after it, all the same.
        let files = lock_safe(&plan(&["alter table v alter column r set not null", "alter table v add constraint v_pkey primary key (r)"]), &existing(&["v"])).unwrap();
        assert_eq!(files[0], strings(&["alter table v alter column r set not null"]));
        // Another column's is still proven first.
        let files = lock_safe(&plan(&["alter table v alter column r set not null", "alter table v alter column r add generated always as identity", "alter table v alter column s set not null"]), &existing(&["v"])).unwrap();
        assert_eq!(files[0], vec!["alter table v alter column r set not null".to_string(), "alter table v alter column r add generated always as identity".to_string(), "alter table v add constraint s_not_null check (s is not null) not valid".to_string()]);
    }

    #[test]
    fn builds_indexes_concurrently_alone() {
        let files = lock_safe(&plan(&["alter table users add column code text", "-- the index", "create unique index users_code_key on users (code)", "alter table users add constraint users_email_key unique (email)", "comment on table users is 'x'"]), &existing(&["users"])).unwrap();
        assert_eq!(
            files,
            vec![
                vec!["alter table users add column code text".to_string()],
                vec!["-- the index".to_string(), "create unique index concurrently users_code_key on users (code)".to_string()],
                vec!["create unique index concurrently users_email_key on users (email)".to_string()],
                vec!["alter table users add constraint users_email_key unique using index users_email_key".to_string(), "comment on table users is 'x'".to_string()],
            ]
        );
    }

    #[test]
    fn reads_an_index_on_a_deeply_nested_expression() {
        let sum = vec!["n"; 3501].join(" + ");
        let index = format!("create index users_sum on users (({sum}))");
        let files = lock_safe(&plan(&[index.as_str(), "alter table users add constraint n_pos check (n > 0)"]), &existing(&["users"])).expect("a lock-safe plan");
        let all = files.concat();
        assert!(all.iter().any(|s| s.starts_with("create index concurrently users_sum")));
        assert!(all.iter().any(|s| s.contains("n_pos check (n > 0) not valid")));
    }

    #[test]
    fn repeats_session_settings_after_a_lone_file() {
        let files = lock_safe(&plan(&["set check_function_bodies = off", "create index i on users (n)", "create function f() returns int language sql as 'select 1'", "reset check_function_bodies"]), &existing(&["users"])).unwrap();
        assert_eq!(
            files,
            vec![
                vec!["create index concurrently i on users (n)".to_string()],
                vec!["set check_function_bodies = off".to_string(), "create function f() returns int language sql as 'select 1'".to_string(), "reset check_function_bodies".to_string()],
            ]
        );
    }

    #[test]
    fn resets_a_setting_a_file_leaves_in_force() {
        let files = lock_safe(&plan(&["set check_function_bodies = off", "create function f() returns int language sql as 'select 1'", "create index i on users (n)", "reset check_function_bodies"]), &existing(&["users"])).unwrap();
        assert_eq!(
            files,
            vec![
                vec!["set check_function_bodies = off".to_string(), "create function f() returns int language sql as 'select 1'".to_string(), "reset check_function_bodies".to_string()],
                vec!["create index concurrently i on users (n)".to_string()],
            ]
        );
    }

    #[test]
    fn builds_a_key_concurrently_alone() {
        let files = lock_safe(
            &plan(&["alter table teams add constraint teams_code_key unique nulls not distinct (code) include (name)", "alter table teams add constraint teams_pkey primary key (id)"]),
            &existing(&["teams"]),
        )
        .unwrap();
        assert_eq!(
            files,
            vec![
                strings(&["create unique index concurrently teams_code_key on teams (code) include (name) nulls not distinct"]),
                strings(&["alter table teams add constraint teams_code_key unique using index teams_code_key"]),
                strings(&["create unique index concurrently teams_pkey on teams (id)"]),
                strings(&["alter table teams add constraint teams_pkey primary key using index teams_pkey"]),
            ]
        );
        // A deferrable key is added as it is: an index built first would check each row at once.
        for deferrable in ["alter table teams add constraint teams_name_key unique (name) deferrable", "alter table teams add constraint teams_pkey primary key (id) initially deferred"] {
            assert_eq!(lock_safe(&plan(&[deferrable]), &existing(&["teams"])), None, "{deferrable}");
        }
    }

    #[test]
    fn builds_an_index_on_a_materialized_view_concurrently() {
        let files = lock_safe(&plan(&["create index room_totals_total on room_totals (total desc)"]), &existing(&["room_totals"])).unwrap();
        assert_eq!(files, vec![strings(&["create index concurrently room_totals_total on room_totals (total desc)"])]);
        // One the plan makes again has no rows the plan reads under a lock.
        let remade = ["drop materialized view room_totals", "create materialized view room_totals as select 1 as total", "create index room_totals_total on room_totals (total desc)"];
        assert_eq!(lock_safe(&plan(&remade), &existing(&["room_totals"])), None);
    }

    #[test]
    fn builds_a_changed_index_before_dropping_the_old_one() {
        let at = existing(&["users"]).with_index("users_email_lower", "users", ' ');
        let files = lock_safe(&plan(&["drop index users_email_lower", "create unique index users_email_lower on users (lower(trim(email)))"]), &at).unwrap();
        assert_eq!(
            files,
            vec![
                strings(&["create unique index concurrently users_email_lower_new on users (lower(trim(email)))"]),
                strings(&["drop index users_email_lower", "alter index users_email_lower_new rename to users_email_lower"]),
            ]
        );
        // A schema the table is named in is the index's.
        let at = existing(&["billing.invoices"]).with_index("billing.invoices_due", "billing.invoices", ' ');
        let files = lock_safe(&plan(&["drop index billing.invoices_due", "create index invoices_due on billing.invoices (due desc)"]), &at).unwrap();
        assert_eq!(files[1], strings(&["drop index billing.invoices_due", "alter index billing.invoices_due_new rename to invoices_due"]));
    }

    #[test]
    fn takes_a_temporary_name_no_relation_holds() {
        let at = existing(&["users", "users_n_new"]).with_index("users_n", "users", ' ');
        let files = lock_safe(&plan(&["drop index users_n", "create index users_n on users (n desc)"]), &at).unwrap();
        assert_eq!(files[0], strings(&["create index concurrently users_n_new2 on users (n desc)"]));
        // Cut to fit 63 bytes.
        let long = "i".repeat(63);
        let at = existing(&["users"]).with_index(&long, "users", ' ');
        let files = lock_safe(&plan(&[&format!("drop index {long}"), &format!("create index {long} on users (n desc)")]), &at).unwrap();
        assert_eq!(files[0], vec![format!("create index concurrently {}_new on users (n desc)", "i".repeat(59))]);
    }

    #[test]
    fn builds_a_changed_key_before_dropping_the_old_one() {
        let at = existing(&["invites"]).with_index("invites_email_team", "invites", 'u');
        let files = lock_safe(&plan(&["alter table invites drop constraint invites_email_team", "alter table invites add constraint invites_email_team unique (email, team_id)"]), &at).unwrap();
        assert_eq!(
            files,
            vec![
                strings(&["create unique index concurrently invites_email_team_new on invites (email, team_id)"]),
                strings(&["alter table invites drop constraint invites_email_team", "alter table invites add constraint invites_email_team unique using index invites_email_team_new"]),
            ]
        );
        // Under another name, the old one goes once the new one is in place.
        let at = existing(&["t"]).with_index("t_org_email_key", "t", 'u');
        let files = lock_safe(&plan(&["alter table t drop constraint t_org_email_key", "alter table t add constraint t_email_key unique (email)"]), &at).unwrap();
        assert_eq!(files, vec![strings(&["create unique index concurrently t_email_key on t (email)"]), strings(&["alter table t drop constraint t_org_email_key", "alter table t add constraint t_email_key unique using index t_email_key"])]);
        // An index made a constraint, and a constraint made an index.
        let at = existing(&["t"]).with_index("t_n_key", "t", ' ');
        let files = lock_safe(&plan(&["drop index t_n_key", "alter table t add constraint t_n_key unique (n)"]), &at).unwrap();
        assert_eq!(files[1], strings(&["drop index t_n_key", "alter table t add constraint t_n_key unique using index t_n_key_new"]));
        let at = existing(&["t"]).with_index("t_n_key", "t", 'u');
        let files = lock_safe(&plan(&["alter table t drop constraint t_n_key", "create unique index t_n_key on t (n)"]), &at).unwrap();
        assert_eq!(files[1], strings(&["alter table t drop constraint t_n_key", "alter index t_n_key_new rename to t_n_key"]));
    }

    #[test]
    fn drops_a_replaced_index_once_its_tables_last_build_is_done() {
        let at = existing(&["t", "u"]).with_index("t_a", "t", ' ');
        let files = lock_safe(&plan(&["drop index t_a", "alter table t add column c int", "create index t_b on t (b)", "create index t_c on t (c)", "create index u_x on u (x)"]), &at).unwrap();
        assert_eq!(
            files,
            vec![
                strings(&["alter table t add column c int"]),
                strings(&["create index concurrently t_b on t (b)"]),
                strings(&["create index concurrently t_c on t (c)"]),
                strings(&["drop index t_a"]),
                strings(&["create index concurrently u_x on u (x)"]),
            ]
        );
    }

    #[test]
    fn keeps_every_index_a_table_has_until_its_last_build() {
        // A name given to a new definition while the old one moves to another name.
        let at = existing(&["accounts"]).with_index("accounts_a", "accounts", ' ');
        let files = lock_safe(&plan(&["drop index accounts_a", "create unique index accounts_a on accounts (handle)", "create unique index accounts_z on accounts (email)"]), &at).unwrap();
        assert_eq!(
            files,
            vec![
                strings(&["create unique index concurrently accounts_a_new on accounts (handle)"]),
                strings(&["create unique index concurrently accounts_z on accounts (email)"]),
                strings(&["drop index accounts_a", "alter index accounts_a_new rename to accounts_a"]),
            ]
        );
        // A primary key moved to another column, the old key column kept unique and referenced.
        let at = existing(&["posts", "comments"]).with_index("posts_pkey", "posts", 'p').with_foreign_key("comments", "comments_post_slug_fkey", &["post_slug"], "posts", &["slug"]);
        let files = lock_safe(
            &plan(&[
                "alter table comments drop constraint comments_post_slug_fkey",
                "alter table posts drop constraint posts_pkey",
                "alter table posts add constraint posts_pkey primary key (id)",
                "alter table posts add constraint posts_slug_key unique (slug)",
                "alter table comments add constraint comments_post_slug_fkey foreign key (post_slug) references posts(slug)",
            ]),
            &at,
        )
        .unwrap();
        assert_eq!(
            files,
            vec![
                strings(&["create unique index concurrently posts_pkey_new on posts (id)"]),
                strings(&["create unique index concurrently posts_slug_key on posts (slug)"]),
                strings(&[
                    "alter table comments drop constraint comments_post_slug_fkey",
                    "alter table posts drop constraint posts_pkey",
                    "alter table posts add constraint posts_pkey primary key using index posts_pkey_new",
                    "alter table posts add constraint posts_slug_key unique using index posts_slug_key",
                    "alter table comments add constraint comments_post_slug_fkey foreign key (post_slug) references posts(slug) not valid",
                ]),
                strings(&["alter table comments validate constraint comments_post_slug_fkey"]),
            ]
        );
        // A primary key renamed: the new one is added once the old one is gone.
        let at = existing(&["users"]).with_index("users_pk", "users", 'p');
        let files = lock_safe(&plan(&["alter table users drop constraint users_pk", "alter table users add constraint users_pkey primary key (uid)", "create index users_email on users (email)"]), &at).unwrap();
        assert_eq!(files[2], strings(&["alter table users drop constraint users_pk", "alter table users add constraint users_pkey primary key using index users_pkey"]));
    }

    #[test]
    fn moves_what_names_a_swapped_index_after_the_swap() {
        let at = existing(&["t"]).with_index("t_a", "t", ' ').with_index("t_b", "t", ' ');
        let files = lock_safe(
            &plan(&["drop index t_b", "drop index t_a", "create index t_a on t (a, id)", "alter table t cluster on t_a", "comment on index t_a is 'hot'", "create unique index t_b on t (b) include (a)"]),
            &at,
        )
        .unwrap();
        assert_eq!(
            files,
            vec![
                strings(&["create index concurrently t_a_new on t (a, id)"]),
                strings(&["create unique index concurrently t_b_new on t (b) include (a)"]),
                strings(&["drop index t_b", "drop index t_a", "alter index t_a_new rename to t_a", "alter index t_b_new rename to t_b", "alter table t cluster on t_a", "comment on index t_a is 'hot'"]),
            ]
        );
    }

    #[test]
    fn keeps_a_foreign_key_back_with_its_key() {
        let at = existing(&["t", "u", "tb"]).with_index("t_code_key", "t", 'u').with_foreign_key("u", "u_code_fkey", &["code"], "t", &["code"]);
        let files = lock_safe(
            &plan(&[
                "alter table u drop constraint u_code_fkey",
                "alter table t drop constraint t_code_key",
                "alter table t add constraint t_code_key unique (code) include (region)",
                "alter table tb add constraint tb_name_key unique (name)",
                "alter table u add constraint u_code_fkey foreign key (code) references t(code)",
            ]),
            &at,
        )
        .unwrap();
        assert_eq!(
            files,
            vec![
                strings(&["create unique index concurrently t_code_key_new on t (code) include (region)"]),
                strings(&[
                    "alter table u drop constraint u_code_fkey",
                    "alter table t drop constraint t_code_key",
                    "alter table t add constraint t_code_key unique using index t_code_key_new",
                    "alter table u add constraint u_code_fkey foreign key (code) references t(code) not valid",
                ]),
                strings(&["create unique index concurrently tb_name_key on tb (name)"]),
                strings(&["alter table tb add constraint tb_name_key unique using index tb_name_key"]),
                strings(&["alter table u validate constraint u_code_fkey"]),
            ]
        );
    }

    #[test]
    fn keeps_a_renamed_foreign_key_or_one_on_a_partitioned_table_with_its_key() {
        // Added back under another name, it is still the one the key's swap drops and adds.
        let mut at = existing(&["parent", "child"]).with_index("parent_id_key", "parent", 'u').with_foreign_key("child", "child_fk_old", &["parent_id"], "parent", &["id"]);
        let files = lock_safe(
            &plan(&[
                "alter table child drop constraint child_fk_old",
                "alter table parent drop constraint parent_id_key",
                "alter table parent add constraint parent_pkey primary key (id)",
                "alter table child add constraint child_fk_new foreign key (parent_id) references parent(id)",
            ]),
            &at,
        )
        .unwrap();
        assert_eq!(
            files[1],
            strings(&[
                "alter table child drop constraint child_fk_old",
                "alter table parent drop constraint parent_id_key",
                "alter table parent add constraint parent_pkey primary key using index parent_pkey",
                "alter table child add constraint child_fk_new foreign key (parent_id) references parent(id) not valid",
            ])
        );
        // On a partitioned table, which builds nothing concurrently, it comes back as it was written.
        at.tables.remove("child");
        let files = lock_safe(
            &plan(&[
                "alter table child drop constraint child_fk_old",
                "alter table parent drop constraint parent_id_key",
                "alter table parent add constraint parent_pkey primary key (id)",
                "alter table child add constraint child_fk_old foreign key (parent_id) references parent(id)",
            ]),
            &at,
        )
        .unwrap();
        assert_eq!(files[1].last().map(String::as_str), Some("alter table child add constraint child_fk_old foreign key (parent_id) references parent(id)"));
        assert_eq!(files.len(), 2, "{files:?}");
    }

    #[test]
    fn leaves_another_foreign_key_to_the_same_table_where_it_is() {
        // Only the key's own foreign key rides its swap: another to the same table waits for the
        // key it references, made after.
        let at = existing(&["parent", "child"]).with_index("parent_id_key", "parent", 'u').with_foreign_key("child", "child_fk", &["parent_id"], "parent", &["id"]);
        let files = lock_safe(
            &plan(&[
                "alter table child drop constraint child_fk",
                "alter table parent drop constraint parent_id_key",
                "alter table parent add constraint aaa primary key (id)",
                "alter table parent add constraint zzz unique (alt) with (fillfactor = 80)",
                "alter table child add constraint child_fk foreign key (parent_id) references parent(id)",
                "alter table child add constraint child_alt_fk foreign key (parent_alt) references parent(alt)",
            ]),
            &at,
        )
        .unwrap();
        let all = files.concat();
        let at = |s: &str| all.iter().position(|l| l.starts_with(s)).unwrap_or_else(|| panic!("{s}: {all:?}"));
        assert!(!files[0].iter().any(|l| l.contains("drop constraint")), "{files:?}");
        assert!(at("alter table child drop constraint child_fk") < at("alter table parent drop constraint parent_id_key"));
        assert!(at("alter table child add constraint child_fk ") < at("alter table parent add constraint zzz"));
        assert!(at("alter table parent add constraint zzz") < at("alter table child add constraint child_alt_fk"));
    }

    #[test]
    fn keeps_a_composite_foreign_key_added_back_in_another_order_with_its_key() {
        let at = existing(&["parent", "child"]).with_index("parent_a_b_key", "parent", 'u').with_foreign_key("child", "child_fk", &["a", "b"], "parent", &["a", "b"]);
        let files = lock_safe(
            &plan(&[
                "alter table child drop constraint child_fk",
                "alter table parent drop constraint parent_a_b_key",
                "alter table parent add constraint parent_pkey primary key (a, b)",
                "create index parent_b on parent (b)",
                "alter table child add constraint child_fk foreign key (b, a) references parent(b, a)",
            ]),
            &at,
        )
        .unwrap();
        let swap = files.iter().find(|f| f.iter().any(|l| l.contains("drop constraint child_fk"))).unwrap_or_else(|| panic!("{files:?}"));
        assert!(swap.iter().any(|l| l.starts_with("alter table child add constraint child_fk foreign key (b, a)")), "{files:?}");
        assert!(files.iter().position(|f| f == swap) > files.iter().position(|f| f.iter().any(|l| l.contains("concurrently parent_b"))), "{files:?}");
    }

    #[test]
    fn moves_a_foreign_key_named_as_the_new_key_with_it() {
        // A foreign key and the key it references may share a name: they are on different tables.
        let at = existing(&["cases", "case_notes"]).with_index("cases_id_key", "cases", 'u').with_foreign_key("case_notes", "cases_pkey", &["case_id"], "cases", &["id"]);
        let files = lock_safe(
            &plan(&[
                "alter table case_notes drop constraint cases_pkey",
                "alter table cases drop constraint cases_id_key",
                "alter table cases add constraint cases_pkey primary key (id)",
                "alter table case_notes add constraint cases_pkey foreign key (case_id) references cases(id)",
            ]),
            &at,
        )
        .unwrap();
        assert_eq!(files[0], strings(&["create unique index concurrently cases_pkey on cases (id)"]), "{files:?}");
        assert_eq!(files[1][0], "alter table case_notes drop constraint cases_pkey", "{files:?}");
    }

    #[test]
    fn takes_a_temporary_name_nothing_the_plan_makes_holds() {
        let at = existing(&["t"]).with_index("t_a", "t", ' ');
        let files = lock_safe(&plan(&["drop index t_a", "create sequence t_a_new", "create index t_a on t (a, b)"]), &at).unwrap();
        assert_eq!(files[1], strings(&["create index concurrently t_a_new2 on t (a, b)"]));
        let files = lock_safe(&plan(&["drop index t_a", "alter table t add constraint t_a_new unique (b)", "create index t_a on t (a, b)"]), &at).unwrap();
        assert!(files.concat().contains(&"create index concurrently t_a_new2 on t (a, b)".to_string()), "{files:?}");
        // A comment where the name stands.
        let files = lock_safe(&plan(&["drop index t_a", "create index /* hot path */ t_a on t (a, b)"]), &at).unwrap();
        assert_eq!(files[0], strings(&["create index concurrently /* hot path */ t_a_new on t (a, b)"]));
    }

    #[test]
    fn drops_an_exclusion_constraint_where_the_plan_has_it() {
        let at = existing(&["bookings"]).with_index("bookings_excl", "bookings", 'x');
        let files = lock_safe(&plan(&["alter table bookings drop constraint bookings_excl", "alter table bookings add constraint bookings_excl exclude using gist (room with =)", "create index bookings_room on bookings (room)"]), &at).unwrap();
        assert_eq!(files[0], strings(&["alter table bookings drop constraint bookings_excl", "alter table bookings add constraint bookings_excl exclude using gist (room with =)"]));
    }

    #[test]
    fn drops_first_where_a_statement_between_changes_the_table() {
        // A column dropped or retyped may take the old index with it, or build it again.
        let at = existing(&["t"]).with_index("t_a", "t", ' ');
        for between in ["alter table t drop column n", "alter table t alter column n type bigint", "alter table t rename to t2"] {
            let files = lock_safe(&plan(&["drop index t_a", between, "create index t_a on t (m)"]), &at).unwrap();
            assert_eq!(files, vec![strings(&["drop index t_a", between]), strings(&["create index concurrently t_a on t (m)"])], "{between}");
        }
        // As the shape that drops first writes it.
        let files = lock_safe_dropping_first(&plan(&["drop index t_a", "create index t_a on t (m)"]), &at).unwrap();
        assert_eq!(files, vec![strings(&["drop index t_a"]), strings(&["create index concurrently t_a on t (m)"])]);
    }

    #[test]
    fn builds_first_around_a_column_renamed_under_the_index() {
        let at = existing(&["posts"]).with_index("posts_pkey", "posts", 'p');
        let files = lock_safe(
            &plan(&[
                "alter table posts drop constraint posts_pkey",
                "alter table posts rename column pid to post_id",
                "alter table posts rename constraint posts_pid_not_null to posts_post_id_not_null",
                "alter table posts add constraint posts_pkey primary key (post_id)",
            ]),
            &at,
        )
        .unwrap();
        assert_eq!(
            files,
            vec![
                strings(&["alter table posts rename column pid to post_id", "alter table posts rename constraint posts_pid_not_null to posts_post_id_not_null"]),
                strings(&["create unique index concurrently posts_pkey_new on posts (post_id)"]),
                strings(&["alter table posts drop constraint posts_pkey", "alter table posts add constraint posts_pkey primary key using index posts_pkey_new"]),
            ]
        );
        // A constraint renamed to the name the drop takes is no longer the one it dropped.
        let files = lock_safe(&plan(&["alter table posts drop constraint posts_pkey", "alter table posts rename constraint posts_old to posts_pkey", "create index posts_pkey on posts (n)"]), &at).unwrap();
        assert_eq!(files[0], strings(&["alter table posts drop constraint posts_pkey", "alter table posts rename constraint posts_old to posts_pkey"]));
    }

    #[test]
    fn drops_a_foreign_key_on_a_replaced_key_with_it() {
        let at = existing(&["t", "u"]).with_index("t_code_key", "t", 'u').with_foreign_key("u", "u_code_fkey", &["code"], "t", &["code"]);
        let files = lock_safe(
            &plan(&[
                "alter table u drop constraint u_code_fkey",
                "alter table t drop constraint t_code_key",
                "alter table t add constraint t_code_key unique nulls not distinct (code)",
                "alter table u add constraint u_code_fkey foreign key (code) references t(code)",
            ]),
            &at,
        )
        .unwrap();
        assert_eq!(
            files,
            vec![
                strings(&["create unique index concurrently t_code_key_new on t (code) nulls not distinct"]),
                strings(&[
                    "alter table u drop constraint u_code_fkey",
                    "alter table t drop constraint t_code_key",
                    "alter table t add constraint t_code_key unique using index t_code_key_new",
                    "alter table u add constraint u_code_fkey foreign key (code) references t(code) not valid",
                ]),
                strings(&["alter table u validate constraint u_code_fkey"]),
            ]
        );
    }

    #[test]
    fn keeps_what_has_no_lock_safe_shape() {
        // With options the index can't carry into the constraint.
        assert_eq!(lock_safe(&plan(&["alter table users add constraint k unique (email) with (fillfactor = 70)"]), &existing(&["users"])), None);
        assert_eq!(lock_safe(&plan(&["alter table users add constraint k unique (email) using index tablespace fast"]), &existing(&["users"])), None);
        // Already not valid, or already concurrent.
        assert_eq!(lock_safe(&plan(&["alter table users add constraint c check (n > 0) not valid", "create index concurrently i on users (n)"]), &existing(&["users"])), None);
        // Qualified names match the table's qualified name.
        assert!(lock_safe(&plan(&["create index i on billing.invoices (n)"]), &existing(&["billing.invoices"])).is_some());
    }

    #[test]
    fn reads_whether_an_option_is_on() {
        let concurrently = |sql: &str| match parsed(sql) {
            Some(N::ReindexStmt(r)) => r.params.iter().any(|p| matches!(&p.node, Some(N::DefElem(d)) if d.defname == "concurrently" && option_on(d))),
            _ => panic!("{sql}"),
        };
        assert!(concurrently("reindex index concurrently users_n"));
        assert!(concurrently("reindex (concurrently) index users_n"));
        assert!(concurrently("reindex (concurrently true) table users"));
        assert!(!concurrently("reindex (concurrently false) index users_n"));
        assert!(!concurrently("reindex (concurrently off) table users"));
        assert!(!concurrently("reindex (concurrently 0) index users_n"));
        assert!(!concurrently("reindex index users_n"));
    }

    #[test]
    fn not_null_check_names_fit() {
        let long = "c".repeat(70);
        assert!(not_null_check(&long).len() <= 63);
        assert_eq!(not_null_check("email"), "email_not_null");
    }
}
