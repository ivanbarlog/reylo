//! The diff engine: the SQL that takes one database's schema to another's. Each database's reader
//! (`postgres`, …) reads a schema into objects, each with its definition, the statements that
//! create and drop it, how to change it in place where it can be, and what it depends on, read
//! from the server's own dependency records. The plan is then the same for every database: drop
//! what the target lacks, create what the source lacks, change what differs (in place, or by
//! dropping and creating it again, with everything that depends on it), in an order the
//! dependencies allow. Nothing here trusts the plan: `reylo migrate new` runs it on a shadow
//! of the migrations and compares the result with `schema.sql` before it writes the file.

pub mod mysql;
pub mod postgres;
pub mod sqlite;

use crate::db::Db;
use crate::{Dialect, Error};
use std::collections::{BTreeMap, BTreeSet};

/// The schema of the database `db` is connected to, as its database's reader reads it.
pub async fn read(db: &mut Db) -> Result<Schema, Error> {
    match db.dialect() {
        Dialect::Postgres => postgres::read(db).await,
        Dialect::Mysql => mysql::read(db).await,
        Dialect::Sqlite => sqlite::read(db).await,
    }
}

/// The alterer of the database `db` is connected to.
pub async fn alterer(db: &mut Db) -> Result<Box<dyn Alterer>, Error> {
    Ok(match db.dialect() {
        Dialect::Postgres => {
            let version = db.rows("select current_setting('server_version_num') as v").await?.first().and_then(|r| r.first()?.parse().ok()).unwrap_or(0);
            Box::new(postgres::PostgresAlterer::read(db, version).await?)
        }
        Dialect::Mysql => Box::new(mysql::MysqlAlterer::default()),
        Dialect::Sqlite => Box::new(sqlite::SqliteAlterer::default()),
    })
}

/// What an object is, in the order objects of no dependency between them are created.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    Schema,
    Extension,
    Collation,
    Type,
    Sequence,
    Table,
    Column,
    SequenceOwner,
    /// A column's storage, compression or statistics target, set once the column is there.
    ColumnSetting,
    Constraint,
    Index,
    View,
    /// After tables and views: a SQL function's body names them, and its server reads it when the
    /// function is made, while a function a table or a view uses is a dependency they record.
    Function,
    Operator,
    Cast,
    Server,
    Rule,
    Trigger,
    Policy,
    Rls,
    Statistics,
    Grant,
    Comment,
}

/// An `extra` line of an object a live database may have from its environment, which a plan from
/// it leaves where the target doesn't name it.
pub const ENVIRONMENTS: &str = "may be the environment's";

/// An `extra` line of a revoke of what an object is given as it is made (by its owner's default
/// privileges), which stands for nothing on an object already there: made and dropped only with
/// its owner. Its `after` names what gives the privilege.
pub const AS_MADE: &str = "revoked as it is made";

/// An `extra` line of a function, a view or a column whose stored expressions hold a value of a
/// relation's row type (a constant of a composite type or a parameter of a table's row in a SQL
/// function's body or an argument's default, a cast to it in a view's query or a column's default),
/// followed by the relation's id. Its database refuses to rewrite the relation under it (a change of
/// a column's type, a column added with a default): the function or the view goes and comes back
/// around the rewrite, and the column's default is taken off.
pub const HOLDS_ROW: &str = "holds a value of the row of ";

/// The ops a plan has written so far, in the order it chose, by their objects' ids.
#[derive(Default)]
pub struct Written {
    pub dropped: BTreeSet<String>,
    pub altered: BTreeSet<String>,
    pub created: BTreeSet<String>,
}

/// One object of a schema.
#[derive(Clone, Debug, Default)]
pub struct Object {
    pub id: String,
    pub kind: Option<Kind>,
    /// The object it belongs to and goes with: a column's, an index's or a trigger's table.
    pub owner: Option<String>,
    /// What is compared: two objects of one id with one definition are the same.
    pub def: String,
    pub create: Vec<String>,
    pub drop: Vec<String>,
    /// Whether creating its owner creates it too (a new table's columns).
    pub inline: bool,
    /// The objects it depends on, by id, in its own database.
    pub deps: BTreeSet<String>,
    /// What a change of definition needs beyond its own statements, decided by its database.
    pub change: Change,
    /// A warning written above its create when it is created on its own (a not-null column with
    /// no default, which fails on a table with rows).
    pub caution: Option<String>,
    /// What its database's alterer needs to know beyond the definition: for an enum, the columns
    /// of its type, each `table|column|type|default`.
    pub extra: Vec<String>,
    /// An object the server drops it with, which is not its owner: a serial column's sequence.
    pub goes_with: Option<String>,
    /// Objects it is made after that it doesn't depend on: a partitioned table's index, made after
    /// the partitions' indexes it attaches as it is made.
    pub after: BTreeSet<String>,
}

/// Whether a grant an object is given as it is made, by what its `after` names (its owner's default
/// privileges), is given by those alone where the plan makes them: they are there only after the
/// objects it makes, since grants come after the objects they are on. A grant with grant option is
/// given only by those that carry it, whose definition says so as the grant's does.
fn given_by_new(o: &Object, to: &Schema, creates: &BTreeSet<String>) -> bool {
    let by: Vec<&String> = o.after.iter().filter(|a| to.objects.get(*a).is_some_and(|d| o.def != "true" || d.def == "true")).collect();
    o.kind == Some(Kind::Grant) && !by.is_empty() && by.iter().all(|a| creates.contains(*a))
}

/// How an object's definition changes when it differs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Change {
    /// Dropped and created again, with everything that depends on it.
    #[default]
    Replace,
    /// Changed in place by statements its database decides from both definitions; `blocks` says
    /// whether every change of it is refused while a view, rule, policy or trigger depends on it, so
    /// those are dropped before it and created again after. A change refused only for what it
    /// changes (a column's type, an enum's labels removed) is the alterer's `remakes`.
    Alter { blocks: bool },
}

/// One schema, as its database's reader read it.
#[derive(Clone, Debug, Default)]
pub struct Schema {
    pub objects: BTreeMap<String, Object>,
    /// Statements taken as written from the file that declared the schema, which keep its text.
    pub verbatim: BTreeSet<String>,
    /// Read from the database a command changes, not from a replay: its partitions that no
    /// migration made (made at run time) are its data, which no plan from it drops.
    pub live: bool,
    /// Whether its grants went unread, as a MySQL account that may not read the privilege tables
    /// sees only its own: a plan from or to it then compares neither side's.
    pub grants_unread: bool,
}

impl Schema {
    pub fn add(&mut self, object: Object) {
        self.objects.insert(object.id.clone(), object);
    }
}

/// Statements that change an object in place from one definition to another, or None where it
/// cannot be and is replaced.
pub trait Alterer: Send {
    fn alter(&self, from: &Object, to: &Object) -> Option<Vec<String>>;
    /// Statements that rename a column in place, keeping its rows.
    fn rename(&self, from: &Object, to: &Object) -> Option<Vec<String>> {
        let _ = (from, to);
        None
    }
    /// The definition `from` has once the server renames the columns `renamed` names under it (each
    /// an old column's id, to the new one's), as a key's column list follows its columns; None where
    /// it can't tell. An object whose definition then is the target's is left as it is.
    fn renamed_under(&self, from: &Object, renamed: &BTreeMap<String, String>) -> Option<String> {
        let _ = (from, renamed);
        None
    }
    /// Whether an object whose definition differs from `from` to `to` stays as the server holds
    /// it, the difference being a change it carries through (a foreign key's column losing its
    /// stored expression, which keeps its values).
    fn keeps(&self, from: &Object, to: &Object) -> bool {
        let _ = (from, to);
        false
    }
    /// Whether a column changed from `from` to `to` keeps every value it holds (a new default), so
    /// that a key on it can stay as it is.
    fn keeps_values(&self, from: &Object, to: &Object) -> bool {
        from.def == to.def
    }
    /// Whether adding the column (of `schema`) writes a value into each row of its table (a default,
    /// an identity, a generated expression, its type's own), which rewrites the table.
    fn fills(&self, column: &Object, schema: &Schema) -> bool {
        let _ = (column, schema);
        false
    }
    /// Whether a type's change checks each value of it the tables hold (a domain's new check).
    fn validates(&self, from: &Object, to: &Object) -> bool {
        let _ = (from, to);
        false
    }
    /// Both schemas, given before it asks for any statement: an alterer whose statements for one
    /// table reach others (SQLite's rebuild, the tables that reference it) reads them.
    fn schemas(&self, from: &Schema, to: &Schema) {
        let _ = (from, to);
    }
    /// The columns the planner renames, each an old column's id and a new one's, given before it asks
    /// for any statement: an alterer whose table statements write a table's renames (MySQL's alter
    /// table, SQLite's rebuild) writes these, and no others.
    fn decide(&self, renames: &[(String, String)]) {
        let _ = renames;
    }
    /// Where a column's change of type keeps it but can lose what its values hold without failing
    /// (a timestamp to a date, a smaller scale), what it loses, as the end of a sentence: "changes
    /// from timestamptz to date, which keeps only the date".
    fn narrows(&self, from: &Object, to: &Object) -> Option<String> {
        let _ = (from, to);
        None
    }
    /// What a change of `from` to `to` in place drops with its rows, beside the objects the plan
    /// drops: a MySQL partition taken out of its table, `partition measurements.p2026`.
    fn loses(&self, from: &Object, to: &Object) -> Vec<String> {
        let _ = (from, to);
        Vec::new()
    }
    /// Whether a change of `from` to `to` changes the object under what depends on it (an enum
    /// made again, a column's type), which the server refuses while a view, rule, policy or trigger
    /// is on it: those go before the change and come back after, and so do the functions that
    /// depend on it, rather than being left on what it was, or refusing the change.
    fn remakes(&self, from: &Object, to: &Object) -> bool {
        let _ = (from, to);
        false
    }
    /// The objects a change of `from` to `to` makes again itself (an enum's domains, a composite
    /// type's attributes it puts in order), which the plan then leaves alone.
    fn takes_along(&self, from: &Object, to: &Object) -> Vec<String> {
        let _ = (from, to);
        Vec::new()
    }
    /// The columns, of other objects, that a change of `from` to `to` converts in place (through text,
    /// around a type's attribute changing under them), whose views, policies, rules, triggers and
    /// function bodies then go and come back around it, as a column's whose type changes do.
    fn converts(&self, from: &Object, to: &Object) -> Vec<String> {
        let _ = (from, to);
        Vec::new()
    }
    /// Where a column's default reads an object made again (a function), the statements that take
    /// the default off before the object goes, and those that set the target's after it is back,
    /// which keep the column and its rows; None where it can't (and the column is made again).
    fn unhook(&self, from: &Object, to: &Object) -> Option<(Vec<String>, Vec<String>)> {
        let _ = (from, to);
        None
    }
    /// Where a column another object takes from `gone` (a child table's, from its parent's column)
    /// is kept while `gone` goes, which the server would drop with it, the statements that keep it,
    /// run before `gone` goes, and those that finish after (the child taking its parents again).
    fn kept_from(&self, from: &Object, to: &Object, gone: &Object) -> Option<(Vec<String>, Vec<String>)> {
        let _ = (from, to, gone);
        None
    }
    /// Where an object (`from`, as the target has it `to`) holds a column whose change it blocks,
    /// but takes no rows of its own (a publication's column list or row filter), the statements that
    /// take it off the column before the change and put it back after, as the target has it.
    fn around(&self, from: &Object, to: &Object, under: &Object) -> Option<(Vec<String>, Vec<String>)> {
        let _ = (from, to, under);
        None
    }
    /// Whether `from` and `to`, of other names, are one object the server named otherwise (a
    /// partition's index under its table's, whose name a sibling took), which the plan renames.
    fn renames_as(&self, from: &Object, to: &Object) -> bool {
        let _ = (from, to);
        false
    }
    /// The objects a change of `from` to `to` needs made first beyond its own dependencies (a table
    /// that joins a parent takes copies of the parent's checks, which need what those call).
    fn waits_for(&self, from: &Object, to: &Object) -> Vec<String> {
        let _ = (from, to);
        Vec::new()
    }
    /// The objects the plan drops that a change of `from` to `to` needs dropped first (a table whose
    /// rows a cascade from a SQLite rebuild's drop would reach).
    fn waits_for_drops(&self, from: &Object, to: &Object) -> Vec<String> {
        let _ = (from, to);
        Vec::new()
    }
    /// Whether the change or the making of `to` may run before the change of an object it depends
    /// on (`dep_from`, as the target has it `dep_to`), where its database needs nothing of that
    /// change first (a SQLite table beside one it references that changes in place).
    fn runs_before(&self, to: &Object, dep_from: &Object, dep_to: &Object) -> bool {
        let _ = (to, dep_from, dep_to);
        false
    }
    /// What the copies of another object's that a change of `from` to `to` drops itself depend on (a
    /// table that leaves a parent drops its copies of the parent's checks, and what those call): each
    /// dropped after the change, since a copy the table also had of its own outlives the other's.
    fn copies_read(&self, from: &Object, to: &Object) -> Vec<String> {
        let _ = (from, to);
        Vec::new()
    }
    /// Whether a change of `from` to `to` binds the object's columns to another that then holds them
    /// (a table made a table of a type), after which the server converts none of them: the changes
    /// that convert them go first.
    fn binds(&self, from: &Object, to: &Object) -> bool {
        let _ = (from, to);
        false
    }
    /// Whether a change of `from` to `to` lets go of the objects of it that something else holds (a
    /// partition detached from its table, whose indexes are then its own to drop), so that their
    /// drops wait for the change rather than go before it.
    fn releases(&self, from: &Object, to: &Object) -> bool {
        let _ = (from, to);
        false
    }
    /// The statements of a change of `from` to `to` written where the plan's order puts it, after
    /// the ops `written` holds: None keeps those `alter` wrote before the order was chosen (a SQLite
    /// rebuild that makes other tables again writes each as it is then).
    fn alter_after(&self, from: &Object, to: &Object, written: &Written) -> Option<Vec<String>> {
        let _ = (from, to, written);
        None
    }
    /// The plan's statements once ordered, for the settings that let them run in that order: a
    /// Postgres function's body calls others the server keeps no record of, so no order is safe.
    fn finish(&self, statements: &mut Vec<String>) {
        let _ = statements;
    }
}

/// A column type, as far as a change between two of them can lose values without failing.
#[derive(Clone, Debug, PartialEq)]
pub enum TypeClass {
    /// An integer of this many bits.
    Int(u32),
    /// A float of about this many significant digits.
    Float(u32),
    /// A decimal of this scale, or any.
    Numeric(Option<u32>),
    Date,
    Timestamp { zone: bool, precision: u32 },
    Time { precision: u32 },
    /// An interval, with the fields it keeps (`day`, `hour to minute`), or all of them.
    Interval(Option<String>),
    /// Text: a string type, or SQLite's text or no affinity, for which numbers are kept as written.
    Text,
    /// JSON kept as written (Postgres's `json`).
    Json,
    /// JSON kept as parsed (Postgres's `jsonb`, MySQL's `json`): duplicate keys, key order and spacing go.
    Jsonb,
    Other,
}

/// What a generated column's object carries, whose values are its expression's.
pub const GENERATED: &str = "generated";

/// What a table's object carries whose rows are another table's: SQLite's external-content
/// full-text index, which holds only an index of its content table's rows, made again from them.
pub const ROWS_ELSEWHERE: &str = "its rows are another table's";

/// What a change of a column's values from one type to another loses without failing, written
/// after "which": None where every value is kept or the change fails on one it can't hold.
pub fn narrowing(from: &TypeClass, to: &TypeClass) -> Option<String> {
    use TypeClass::*;
    let digits = |n: u32| format!("keeps about {n} significant digits");
    let places = |p: u32| if p == 0 { "rounds to whole seconds".to_string() } else { format!("rounds to {p} decimal places of a second") };
    match (from, to) {
        (Timestamp { .. }, Date) => Some("keeps only the date".into()),
        (Timestamp { .. }, Time { .. }) => Some("keeps only the time of day".into()),
        (Timestamp { zone: true, .. }, Timestamp { zone: false, .. }) => Some("keeps the local time, not the moment".into()),
        (Timestamp { precision: a, .. }, Timestamp { precision: b, .. }) | (Time { precision: a }, Time { precision: b }) if b < a => Some(places(*b)),
        (Numeric(a), Numeric(Some(b))) if a.is_none_or(|a| *b < a) => Some(if *b == 0 { "rounds to whole numbers".into() } else { format!("rounds to {b} decimal places") }),
        (Float(_), Numeric(Some(b))) => Some(if *b == 0 { "rounds to whole numbers".into() } else { format!("rounds to {b} decimal places") }),
        (Numeric(s), Int(_)) if *s != Some(0) => Some("rounds to whole numbers".into()),
        (Float(_), Int(_)) => Some("rounds to whole numbers".into()),
        (Float(a), Float(b)) if b < a => Some(digits(*b)),
        (Numeric(_), Float(b)) => Some(digits(*b)),
        (Int(bits), Float(b)) if (*b <= 6 && *bits > 16) || (*b <= 15 && *bits > 32) => Some(digits(*b)),
        (Interval(a), Interval(Some(b))) if a.as_deref() != Some(b.as_str()) => Some(format!("keeps only the {b} of each interval")),
        (Text, Int(_) | Float(_) | Numeric(_)) => Some("stores text that reads as a number as that number ('007' becomes 7)".into()),
        (Text, Date | Timestamp { .. } | Time { .. }) => Some("stores text that reads as a time as that time ('2026-1-2' becomes 2026-01-02)".into()),
        (Text | Json, Jsonb) => Some("keeps the JSON's values, not its duplicate keys, key order or spacing".into()),
        _ => None,
    }
}

/// The renames the planner decided, which an alterer that writes them in a table's statement keeps.
#[derive(Debug, Default)]
pub struct Decided(std::cell::RefCell<Option<Vec<(String, String)>>>);

impl Decided {
    pub fn set(&self, renames: &[(String, String)]) {
        *self.0.borrow_mut() = Some(renames.to_vec());
    }

    /// The columns of the table named `table` (as its id writes it) renamed, each its old name and
    /// its new one; None where no planner decided, and the alterer decides as the planner would.
    pub fn of(&self, table: &str) -> Option<Vec<(String, String)>> {
        let prefix = format!("column {table}.");
        self.0.borrow().as_ref().map(|all| all.iter().filter_map(|(old, new)| Some((old.strip_prefix(&prefix)?.to_string(), new.strip_prefix(&prefix)?.to_string()))).collect())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Op {
    Drop(String),
    Alter(String),
    Create(String),
    /// A column's default taken off before what it reads is made again, and set after.
    Unhook(String),
    Rehook(String),
}

/// What a plan does. A statement that opens with `--` is a comment for the person reading the
/// file, about the statement after it.
#[derive(Debug, Default)]
pub struct Plan {
    pub statements: Vec<String>,
    /// Data the plan loses, for the file's comments: a table or column dropped.
    pub losses: Vec<String>,
    /// Columns it assumes renamed rather than dropping one and adding the other, each the old
    /// column's id, the new name, and its old and new definitions where they differ, for the person
    /// running `create` to settle.
    pub renames: Vec<(String, String, Option<(String, String)>)>,
    /// Every column it renames, stated or assumed, as the old column's id and the new one's: what
    /// the summary of a migration shows as a rename.
    pub renamed: Vec<(String, String)>,
    /// Columns kept whose change of type can lose what their values hold without failing, each the
    /// column's id and what it loses ("changes from … to …, which …"), for `--drop` to accept.
    pub narrowings: Vec<(String, String)>,
    /// Columns it drops while adding one to the same table, alone there, of another family of types
    /// (text to a date): never renamed unless `--rename` says so, but as much a question as a rename
    /// it guesses. Each the old column's id, the new one's name, the old and new definitions, and
    /// what a rename's change of type would lose, where it loses something.
    pub pairs: Vec<(String, String, (String, String), Option<String>)>,
}

/// A statement of a plan that commits the transaction and begins the next: what follows uses what
/// came before in a way Postgres refuses within one transaction (a label added to an enum). A
/// migration file ends at it, and a push commits there.
pub const COMMIT: &str = "commit;\nbegin";

impl Plan {
    /// The plan as the plans each transaction runs: one, or several where it commits partway, the
    /// last with what the whole loses, since those before it hold only an enum's new labels.
    pub fn transactions(&self) -> Vec<Plan> {
        let mut out = vec![Plan::default()];
        for s in &self.statements {
            if s == COMMIT {
                out.push(Plan::default());
            } else if let Some(last) = out.last_mut() {
                last.statements.push(s.clone());
            }
        }
        if let Some(last) = out.last_mut() {
            (last.losses, last.renames, last.narrowings) = (self.losses.clone(), self.renames.clone(), self.narrowings.clone());
        }
        out
    }

    /// The plan as a migration file: what it loses as comments, then each statement.
    pub fn sql(&self) -> String {
        let mut out = String::new();
        for loss in &self.losses {
            out.push_str(&format!("-- loses data: {}\n", loss.split_once(' ').map_or(loss.as_str(), |(_, name)| name)));
        }
        for (column, why) in &self.narrowings {
            out.push_str(&format!("-- loses data: {} {why}\n", column.trim_start_matches("column ")));
        }
        for s in &self.statements {
            out.push_str(s.trim_end());
            out.push_str(if s.starts_with("--") { "\n" } else { ";\n" });
        }
        out
    }

    /// The statements to run, comments left out.
    pub fn runnable(&self) -> impl Iterator<Item = &String> {
        self.statements.iter().filter(|s| !s.starts_with("--"))
    }
}

/// The objects `id` is dropped with: its owners, and what the server drops it with, nearest first.
fn owners<'a>(schema: &'a Schema, id: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut queue: std::collections::VecDeque<&str> = schema.objects.get(id).into_iter().flat_map(|o| o.owner.as_deref().into_iter().chain(o.goes_with.as_deref())).collect();
    while let Some(next) = queue.pop_front() {
        if out.contains(&next) {
            continue;
        }
        out.push(next);
        if let Some(o) = schema.objects.get(next) {
            queue.extend(o.owner.as_deref().into_iter().chain(o.goes_with.as_deref()));
        }
    }
    out
}

/// `id` and every object it owns, at any depth.
fn with_owned<'a>(schema: &'a Schema, id: &'a str) -> Vec<&'a str> {
    let mut out = vec![id];
    let mut k = 0;
    while k < out.len() {
        let at = out[k];
        out.extend(schema.objects.values().filter(|o| o.owner.as_deref() == Some(at)).map(|o| o.id.as_str()));
        k += 1;
    }
    out
}

pub use crate::sql::last_written;

/// `text` with the name `old` (a table's) written `new` wherever it stands as a name or as the start
/// of one (`users` in `users_pkey`, `nextval('users_id_seq')`), ignoring case.
/// `text` with each identifier that is `old` exactly (as written, quoted or not, an unquoted one in
/// any case) made `new`: never part of a longer name, nor inside a string literal.
fn renamed_identifier(text: &str, old: &str, new: &str) -> String {
    let ident = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        if c == '\'' {
            // A literal, kept as written, a doubled quote inside it included.
            let mut end = 1;
            let bytes = rest.as_bytes();
            while end < bytes.len() {
                if bytes[end] == b'\'' {
                    if bytes.get(end + 1) == Some(&b'\'') {
                        end += 2;
                        continue;
                    }
                    end += 1;
                    break;
                }
                end += 1;
            }
            out.push_str(&rest[..end]);
            rest = &rest[end..];
        } else if c == '"' {
            // A quoted name, a doubled quote inside it included.
            let bytes = rest.as_bytes();
            let mut end = 1;
            while end < bytes.len() {
                if bytes[end] == b'"' {
                    if bytes.get(end + 1) == Some(&b'"') {
                        end += 2;
                        continue;
                    }
                    end += 1;
                    break;
                }
                end += 1;
            }
            let word = &rest[..end];
            out.push_str(if word == old { new } else { word });
            rest = &rest[end..];
        } else if ident(c) {
            let end = rest.find(|c: char| !ident(c)).unwrap_or(rest.len());
            let word = &rest[..end];
            out.push_str(if !old.starts_with('"') && word.eq_ignore_ascii_case(old) { new } else { word });
            rest = &rest[end..];
        } else {
            out.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    out
}

pub fn swap_name(text: &str, old: &str, new: &str) -> String {
    if old.is_empty() {
        return text.to_string();
    }
    let ident = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '$';
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut before: Option<char> = None;
    while let Some(c) = rest.chars().next() {
        let starts = rest.len() >= old.len() && rest.is_char_boundary(old.len()) && rest[..old.len()].eq_ignore_ascii_case(old);
        if starts && !before.is_some_and(ident) {
            let after = rest[old.len()..].chars().next();
            if after.is_none_or(|a| a == '_' || !ident(a)) {
                out.push_str(new);
                rest = &rest[old.len()..];
                before = old.chars().last();
                continue;
            }
        }
        out.push(c);
        before = Some(c);
        rest = &rest[c.len_utf8()..];
    }
    out
}

/// The family of a column's type, from the first word of its definition, in any database's
/// spelling: numbers, strings, times, and so on; a type of none of them is its own.
fn family(def: &str) -> String {
    let first = def.trim_start().split(|c: char| c.is_whitespace() || c == '(').next().unwrap_or_default().to_lowercase();
    let of = |words: &[&str]| words.contains(&first.as_str());
    if of(&["smallint", "integer", "int", "int2", "int4", "int8", "bigint", "tinyint", "mediumint", "serial", "bigserial", "smallserial", "numeric", "decimal", "real", "double", "float", "float4", "float8", "number", "money"]) {
        "number".into()
    } else if of(&["text", "varchar", "char", "character", "nchar", "nvarchar", "citext", "name", "string", "clob", "tinytext", "mediumtext", "longtext"]) {
        "string".into()
    } else if of(&["date", "time", "timestamp", "timestamptz", "timetz", "datetime", "year"]) {
        "time".into()
    } else if of(&["blob", "bytea", "binary", "varbinary", "tinyblob", "mediumblob", "longblob"]) {
        "binary".into()
    } else {
        first
    }
}

/// The table a partition, or a table that inherits another, belongs to, by id.
/// Whether the object is a partition, or an inheriting child, of a table.
pub fn is_child(o: &Object) -> bool {
    parent_of(o).is_some()
}

fn parent_of(o: &Object) -> Option<String> {
    // The first name the line writes, which a space or a comma ends outside quotes: a partition's
    // table, or the first of the tables a child inherits from.
    let first = |text: &str| -> String {
        let mut quoted = false;
        let end = text.char_indices().find(|(_, c)| {
            if *c == '"' {
                quoted = !quoted;
            }
            !quoted && (*c == ' ' || *c == ',')
        });
        end.map_or(text, |(k, _)| &text[..k]).to_string()
    };
    o.extra.iter().find_map(|l| l.strip_prefix("partition of ").or_else(|| l.strip_prefix("inherits ")).map(|p| format!("table {}", first(p))))
}

/// `schema` without its partitions (and inheriting children) of a table `reference` has that
/// `reference` lacks, and what they own: children made at run time, which are data.
pub fn without_extra_children(schema: &mut Schema, reference: &Schema) {
    // A partition of a partition made at run time is made at run time too, as far down as they go.
    let mut extra: Vec<String> = Vec::new();
    loop {
        let more: Vec<String> = schema.objects.values().filter(|o| o.kind == Some(Kind::Table) && !reference.objects.contains_key(&o.id) && !extra.contains(&o.id) && parent_of(o).is_some_and(|p| reference.objects.contains_key(&p) || extra.contains(&p))).map(|o| o.id.clone()).collect();
        if more.is_empty() {
            break;
        }
        extra.extend(more);
    }
    for id in extra {
        let owned: Vec<String> = with_owned(schema, &id).into_iter().map(String::from).collect();
        for o in owned {
            schema.objects.remove(&o);
        }
    }
}

/// A table's id's parts (`table public.users` is public, users), unquoted.
fn table_parts(id: &str) -> Vec<String> {
    let rest = id.split_once(' ').map_or(id, |(_, r)| r);
    let mut out = vec![String::new()];
    let mut quoted: Option<char> = None;
    for ch in rest.chars() {
        match quoted {
            Some(q) if ch == q => quoted = None,
            Some(_) => out.last_mut().unwrap().push(ch),
            None if ch == '"' || ch == '`' => quoted = Some(ch),
            None if ch == '.' => out.push(String::new()),
            None => out.last_mut().unwrap().push(ch),
        }
    }
    out
}

/// The tables renamed from `from` to `to`, each its old id, its new id, and whether it was stated:
/// those `stated` names, and a table that goes while one comes in its schema with the same columns
/// (each its name and definition, the names derived from the table's, and from any table renamed
/// with it, following them), alone in that both ways, with no table that stays alike, and not one
/// `dropped` names. A partition is renamed with its table.
pub fn table_renames(from: &Schema, to: &Schema, stated: &[(String, String)], dropped: &BTreeSet<String>) -> Vec<(String, String, bool)> {
    let tables = |a: &Schema, b: &Schema| -> Vec<String> { a.objects.values().filter(|o| o.kind == Some(Kind::Table) && !b.objects.contains_key(&o.id)).map(|o| o.id.clone()).collect() };
    let (mut gone, come) = (tables(from, to), tables(to, from));
    if from.live {
        let kept_parent = |id: &String| from.objects[id].extra.iter().any(|l| l.strip_prefix("partition of ").or_else(|| l.strip_prefix("inherits ")).is_some_and(|p| to.objects.contains_key(&format!("table {}", p.split(' ').next().unwrap_or_default()))));
        gone.retain(|id| !kept_parent(id));
    }
    let stays: Vec<String> = from.objects.values().filter(|o| o.kind == Some(Kind::Table) && to.objects.contains_key(&o.id)).map(|o| o.id.clone()).collect();
    let mut out: Vec<(String, String, bool)> = stated.iter().filter(|(o, n)| gone.contains(o) && come.contains(n)).map(|(o, n)| (o.clone(), n.clone(), true)).collect();
    let bare = |id: &str| table_parts(id).pop().unwrap_or_default();
    let shape = |schema: &Schema, id: &str, swaps: &[(String, String)]| -> (String, Vec<(String, String)>) {
        let swapped = |text: &str| swaps.iter().fold(text.to_string(), |t, (old, new)| swap_name(&t, old, new));
        let mut columns: Vec<(String, String)> = schema.objects.values().filter(|o| o.kind == Some(Kind::Column) && o.owner.as_deref() == Some(id)).map(|o| (table_parts(&o.id).pop().unwrap_or_default(), swapped(&o.def))).collect();
        columns.sort();
        (swapped(&schema.objects[id].def), columns)
    };
    let same_schema = |a: &str, b: &str| {
        let (a, b) = (table_parts(a), table_parts(b));
        a.len() == b.len() && a[..a.len() - 1] == b[..b.len() - 1]
    };
    // Each pass may find a partition whose table the pass before renamed.
    loop {
        let known: Vec<(String, String)> = out.iter().map(|(o, n, _)| (bare(o), bare(n))).collect();
        let alike = |old: &String, new: &String| -> bool {
            let swaps: Vec<(String, String)> = std::iter::once((bare(old), bare(new))).chain(known.iter().cloned()).collect();
            let ours = shape(from, old, &swaps);
            same_schema(old, new) && !ours.1.is_empty() && ours == shape(to, new, &[])
        };
        let free_gone: Vec<&String> = gone.iter().filter(|g| !dropped.contains(*g) && !out.iter().any(|(o, _, _)| o == *g)).collect();
        let free_come: Vec<&String> = come.iter().filter(|c| !out.iter().any(|(_, n, _)| n == *c)).collect();
        let mut found = Vec::new();
        for old in &free_gone {
            let same: Vec<&&String> = free_come.iter().filter(|c| alike(old, c)).collect();
            if same.len() != 1 || free_gone.iter().filter(|g| alike(g, same[0])).count() != 1 {
                continue;
            }
            // A table that stays as the one that comes is: which of them is the old one is anyone's guess.
            if stays.iter().any(|t| same_schema(t, same[0]) && shape(to, t, &[(bare(t), bare(same[0]))]) == shape(to, same[0], &[])) {
                continue;
            }
            found.push(((*old).clone(), (*same[0]).clone(), false));
        }
        if found.is_empty() {
            // Last, a table that goes while one comes in its schema, alone both ways, with most of
            // the new one's columns by name: renamed, its columns then changed as any table's.
            // Columns most tables have (a key, timestamps) say nothing of which table it is.
            const COMMON: [&str; 5] = ["id", "created_at", "updated_at", "inserted_at", "deleted_at"];
            let names = |schema: &Schema, id: &str| -> BTreeSet<String> { schema.objects.values().filter(|o| o.kind == Some(Kind::Column) && o.owner.as_deref() == Some(id)).map(|o| table_parts(&o.id).pop().unwrap_or_default().to_lowercase()).filter(|n| !COMMON.contains(&n.as_str())).collect() };
            for old in &free_gone {
                let peers: Vec<&&String> = free_gone.iter().filter(|g| same_schema(g, old)).collect();
                let candidates: Vec<&&String> = free_come.iter().filter(|c| same_schema(c, old) && !stays.iter().any(|t| same_schema(t, c) && shape(to, t, &[(bare(t), bare(c))]) == shape(to, c, &[]))).collect();
                if peers.len() != 1 || candidates.len() != 1 {
                    continue;
                }
                let (theirs, ours) = (names(to, candidates[0]), names(from, old));
                let shared = theirs.intersection(&ours).count();
                if shared > 0 && shared * 2 > theirs.len() && shared * 2 > ours.len() {
                    found.push(((*old).clone(), (*candidates[0]).clone(), false));
                }
            }
            if found.is_empty() {
                break;
            }
        }
        out.extend(found);
    }
    out
}

/// How the columns of the table `old` of `from` differ from those of the table `new` of `to`: each
/// column that does, as its id and definition in `old`, in `new`, or in both where it changes. None
/// where they don't differ.
pub fn column_changes(from: &Schema, to: &Schema, old: &str, new: &str) -> Option<Vec<ColumnChange>> {
    fn bare(id: &str) -> String {
        table_parts(id).pop().unwrap_or_default()
    }
    fn columns<'a>(schema: &'a Schema, id: &str) -> BTreeMap<String, &'a Object> {
        schema.objects.values().filter(|o| o.kind == Some(Kind::Column) && o.owner.as_deref() == Some(id)).map(|o| (bare(&o.id), o)).collect()
    }
    let (old_name, new_name) = (bare(old), bare(new));
    let (ours, theirs) = (columns(from, old), columns(to, new));
    let side = |o: &Object| Some((o.id.clone(), o.def.clone()));
    let mut changes: Vec<ColumnChange> = Vec::new();
    for (n, a) in &ours {
        match theirs.get(n) {
            None => changes.push((side(a), None)),
            Some(b) if b.def != swap_name(&a.def, &old_name, &new_name) => changes.push((side(a), side(b))),
            Some(_) => {}
        }
    }
    changes.extend(theirs.iter().filter(|(n, _)| !ours.contains_key(*n)).map(|(_, b)| (None, side(b))));
    (!changes.is_empty()).then_some(changes)
}

/// A column that differs between two tables, as its id and definition in the one, in the other, or in
/// both.
pub type ColumnChange = (Option<(String, String)>, Option<(String, String)>);

/// The objects `drops` names that a drop of their owner would take with it, but that are dropped on
/// their own, before it, to break a circle: two tables whose foreign keys reference each other, or a
/// table whose check calls a function that takes the table's row, can't be dropped one after the
/// other, but each drop can once one of those constraints has gone first.
fn drops_apart(from: &Schema, drops: &BTreeSet<String>) -> BTreeSet<String> {
    let mut apart: BTreeSet<String> = BTreeSet::new();
    loop {
        // Each drop that is a statement of its own, and every object it takes with it: an object goes
        // with its nearest owner that is one.
        let units: BTreeSet<String> = drops.iter().filter(|id| apart.contains(*id) || !owners(from, id).iter().any(|o| drops.contains(*o))).cloned().collect();
        let unit_of = |id: &str| -> Option<String> {
            if units.contains(id) {
                return Some(id.to_string());
            }
            owners(from, id).into_iter().find(|o| units.contains(*o)).map(String::from)
        };
        // A unit drops before each unit that what it takes depends on.
        let mut before: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for o in from.objects.values() {
            let Some(mine) = unit_of(&o.id) else { continue };
            for d in &o.deps {
                if let Some(theirs) = unit_of(d).filter(|t| *t != mine) {
                    before.entry(theirs).or_default().insert(mine.clone());
                }
            }
        }
        // Kahn's order: what is left is a circle, or waits on one.
        let mut left: BTreeSet<String> = units.clone();
        loop {
            let ready: Vec<String> = left.iter().filter(|u| before.get(*u).is_none_or(|b| b.iter().all(|x| !left.contains(x)))).cloned().collect();
            if ready.is_empty() {
                break;
            }
            for u in ready {
                left.remove(&u);
            }
        }
        if left.is_empty() {
            return apart;
        }
        // An object one of them takes with it that can go on its own, and depends on another of them:
        // a constraint, an index or the like first, else a column of a table that goes anyway.
        let breaks = |o: &&Object| {
            let Some(mine) = unit_of(&o.id).filter(|u| *u != o.id && left.contains(u)) else { return false };
            !o.drop.is_empty() && o.deps.iter().any(|d| unit_of(d).is_some_and(|t| t != mine && left.contains(&t)))
        };
        let breaker = from
            .objects
            .values()
            .filter(|o| matches!(o.kind, Some(Kind::Constraint | Kind::Index | Kind::Trigger | Kind::Policy | Kind::Rule | Kind::Statistics)))
            .find(breaks)
            .or_else(|| from.objects.values().filter(|o| o.kind == Some(Kind::Column)).find(breaks));
        match breaker {
            Some(o) => {
                apart.insert(o.id.clone());
            }
            None => return apart,
        }
    }
}

/// Whether an object holds a value of the row type of the relation `rel` ([`HOLDS_ROW`]).
fn holds_row(o: &Object, rel: &str) -> bool {
    o.extra.iter().any(|l| l.strip_prefix(HOLDS_ROW) == Some(rel))
}

/// The relations the plan rewrites, each with the steps that do: a column whose values change (its
/// type, its collation, a stored expression), in place, under its new name, through the change that
/// converts it, or with the type made again under it; a column checked against its type's new
/// check; and a column added, or made again, that writes a value into each row.
#[allow(clippy::too_many_arguments)]
fn rewrites(from: &Schema, to: &Schema, alterer: &dyn Alterer, alters: &BTreeMap<String, Vec<String>>, creates: &BTreeSet<String>, renames: &BTreeMap<String, (String, Vec<String>)>, converted: &BTreeMap<String, Vec<String>>, remade: &BTreeSet<String>, taken_by: &BTreeMap<String, String>) -> BTreeMap<String, BTreeSet<Op>> {
    let mut out: BTreeMap<String, BTreeSet<Op>> = BTreeMap::new();
    let mut add = |column: &Object, op: Op| {
        if let Some(rel) = &column.owner {
            out.entry(rel.clone()).or_default().insert(op);
        }
    };
    let changed = |old: &str, new: &str| from.objects.get(old).zip(to.objects.get(new)).filter(|(a, b)| a.kind == Some(Kind::Column) && !alterer.keeps_values(a, b));
    for id in alters.keys() {
        if let Some((_, b)) = changed(id, id) {
            add(b, Op::Alter(id.clone()));
        }
    }
    for (new, (old, _)) in renames {
        if let Some((_, b)) = changed(old, new) {
            add(b, Op::Alter(new.clone()));
        }
    }
    for (op, columns) in converted {
        for c in columns.iter().filter_map(|c| from.objects.get(c)) {
            add(c, Op::Alter(op.clone()));
        }
    }
    // A column of a type made again (an enum that loses a label), or taken along by one (a domain
    // over it), changes with the type's change.
    for c in from.objects.values().filter(|c| c.kind == Some(Kind::Column) && remade.contains(&c.id) && !alters.contains_key(&c.id) && to.objects.contains_key(&c.id)) {
        for d in c.deps.iter().filter(|d| remade.contains(*d) && from.objects.get(*d).is_some_and(|t| t.kind == Some(Kind::Type))) {
            let step = if alters.contains_key(d) { Some(d) } else { taken_by.get(d) };
            if let Some(step) = step.filter(|s| alters.contains_key(*s)) {
                add(c, Op::Alter(step.clone()));
            }
        }
    }
    for id in alters.keys() {
        if from.objects.get(id).zip(to.objects.get(id)).is_some_and(|(a, b)| alterer.validates(a, b)) {
            for c in from.objects.values().filter(|c| c.kind == Some(Kind::Column) && c.deps.contains(id) && to.objects.contains_key(&c.id)) {
                add(c, Op::Alter(id.clone()));
            }
        }
    }
    for c in creates.iter().map(|id| &to.objects[id]) {
        if c.kind == Some(Kind::Column) && c.owner.as_ref().is_some_and(|w| from.objects.contains_key(w) && !creates.contains(w)) && alterer.fills(c, to) {
            add(c, Op::Create(c.id.clone()));
        }
    }
    out
}

/// Where a statement's ` set default ` is, read outside quoted names, which may hold the words.
fn setter_at(statement: &str) -> Option<usize> {
    const SET: &str = " set default ";
    let mut quote: Option<char> = None;
    statement.char_indices().find_map(|(k, c)| {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (None, '"' | '`') => quote = Some(c),
            (None, _) if statement[k..].starts_with(SET) => return Some(k + SET.len()),
            _ => {}
        }
        None
    })
}

/// The statements of `statements` that set the column's default `set` sets, taken out of them, with
/// what each opens with up to its default, on the table alone (`only`) or not alike.
fn default_set_apart(statements: &mut Vec<String>, set: &str) -> Option<(String, Vec<String>)> {
    let opening = |s: &str| setter_at(s).map(|k| s[..k].strip_prefix("alter table only ").map_or_else(|| s[..k].to_string(), |rest| format!("alter table {rest}")));
    let at = opening(set)?;
    let (later, now): (Vec<String>, Vec<String>) = statements.drain(..).partition(|s| opening(s).as_deref() == Some(at.as_str()));
    *statements = now;
    Some((set[..setter_at(set)?].to_string(), later))
}

/// The plan from `from` to `to`.
pub fn plan(from: &Schema, to: &Schema, alterer: &dyn Alterer) -> Plan {
    plan_with(from, to, alterer, &[], &BTreeSet::new())
}

/// The plan from `from` to `to`, with the columns `renames` names (each an old column's id and a new
/// one's, in one table) renamed whatever their definitions: a rename the person writing the
/// migration states, which may change the column's type as well; and the columns `dropped` names
/// dropped, never guessed renamed.
pub fn plan_with(from: &Schema, to: &Schema, alterer: &dyn Alterer, renames_stated: &[(String, String)], dropped: &BTreeSet<String>) -> Plan {
    if from.grants_unread || to.grants_unread {
        let without = |s: &Schema| Schema { objects: s.objects.iter().filter(|(_, o)| o.kind != Some(Kind::Grant)).map(|(k, o)| (k.clone(), o.clone())).collect(), grants_unread: false, ..s.clone() };
        return plan_with(&without(from), &without(to), alterer, renames_stated, dropped);
    }
    // The renames are decided first, once, for this planner and for the alterer, whose table
    // statements (MySQL's alter table, SQLite's rebuild) write them. A column that goes while one of
    // the same definition comes, alone in its table with that definition, is renamed, keeping its
    // rows, and the file says so above the rename; a rename the person states is renamed whatever
    // the definitions; a column the person drops is never guessed renamed.
    let column_of = |schema: &Schema, id: &String| -> Option<(String, String)> {
        let o = &schema.objects[id];
        (o.kind == Some(Kind::Column)).then(|| (o.owner.clone().unwrap_or_default(), o.def.clone()))
    };
    let gone: Vec<(String, (String, String))> = from.objects.keys().filter(|id| !to.objects.contains_key(*id)).filter_map(|id| column_of(from, id).map(|c| (id.clone(), c))).collect();
    let come: Vec<(String, (String, String))> = to.objects.keys().filter(|id| !from.objects.contains_key(*id)).filter_map(|id| column_of(to, id).map(|c| (id.clone(), c))).collect();
    // (new id, old id), and whether it was stated.
    let mut decided: BTreeMap<String, (String, bool)> = BTreeMap::new();
    for (old_id, new_id) in renames_stated {
        let (Some(a), Some(b)) = (gone.iter().find(|(id, _)| id == old_id), come.iter().find(|(id, _)| id == new_id)) else { continue };
        if a.1 .0 == b.1 .0 {
            decided.insert(new_id.clone(), (old_id.clone(), true));
        }
    }
    // A child table's column follows its parent's, which the server renames with it.
    let mut followers: BTreeSet<String> = BTreeSet::new();
    let follow = |decided: &mut BTreeMap<String, (String, bool)>, followers: &mut BTreeSet<String>| loop {
        let mut more = Vec::new();
        for (new_id, (old_id, was_stated)) in decided.iter() {
            let Some(parent) = from.objects[old_id].owner.as_deref() else { continue };
            let (old_name, new_name) = (last_written(old_id), last_written(new_id));
            for child in from.objects.values().filter(|o| o.kind == Some(Kind::Table) && parent_of(o).as_deref() == Some(parent)) {
                let table = child.id.strip_prefix("table ").unwrap_or(&child.id);
                let (old, new) = (format!("column {table}.{old_name}"), format!("column {table}.{new_name}"));
                if !followers.contains(&new) && from.objects.contains_key(&old) && to.objects.contains_key(&new) && !from.objects.contains_key(&new) && !to.objects.contains_key(&old) {
                    more.push((new, old, *was_stated));
                }
            }
        }
        if more.is_empty() {
            break;
        }
        for (new, old, was_stated) in more {
            followers.insert(new.clone());
            decided.insert(new, (old, was_stated));
        }
    };
    follow(&mut decided, &mut followers);
    let stated: BTreeSet<String> = decided.values().filter(|(_, was_stated)| *was_stated).map(|(old, _)| old.clone()).collect();
    let taken: BTreeSet<String> = decided.keys().cloned().collect();
    // A column a table takes from another (a parent's) is renamed with that one, never on its own:
    // none is guessed renamed, or the rename of one.
    let held = |s: &Schema, id: &str| s.objects.get(id).is_some_and(|c| c.deps.iter().any(|d| s.objects.get(d).is_some_and(|x| x.kind == Some(Kind::Column) && x.owner != c.owner)));
    // Nor one a child declares as well, which the server renames with it.
    let declared_below = |id: &str| from.objects.values().any(|c| c.kind == Some(Kind::Column) && c.deps.contains(id) && c.owner != from.objects[id].owner && !c.create.is_empty() && to.objects.contains_key(&c.id));
    let gone: Vec<(String, (String, String))> = gone.into_iter().filter(|(id, _)| stated.contains(id) || (!held(from, id) && !declared_below(id))).collect();
    // Nor is one renamed onto a name a child of its table has already: the child's merges with it.
    let child_has = |id: &str| -> bool {
        let Some(table) = to.objects.get(id).and_then(|c| c.owner.as_deref()) else { return false };
        let name = last_written(id.strip_prefix("column ").unwrap_or(id));
        from.objects.values().filter(|o| o.kind == Some(Kind::Table) && parent_of(o).as_deref() == Some(table)).any(|c| from.objects.contains_key(&format!("column {}.{name}", c.id.strip_prefix("table ").unwrap_or(&c.id))))
    };
    let come: Vec<(String, (String, String))> = come.into_iter().filter(|(id, _)| decided.contains_key(id) || (!held(to, id) && !child_has(id))).collect();
    for (old_id, (table, def)) in gone.iter().filter(|(id, _)| !stated.contains(id) && !dropped.contains(id)) {
        if !to.objects.contains_key(table) {
            continue;
        }
        let same: Vec<&String> = come.iter().filter(|(id, (t, d))| t == table && d == def && !taken.contains(id)).map(|(id, _)| id).collect();
        let rivals = gone.iter().filter(|(id, (t, d))| t == table && d == def && !dropped.contains(id) && !stated.contains(id)).count();
        if same.len() == 1 && rivals == 1 {
            decided.insert(same[0].clone(), (old_id.clone(), false));
        }
    }
    // Then a table where one column goes and one comes, of one family of types (numbers, strings,
    // times…): renamed, its type changed as the new one's (a change that loses values still needs
    // --drop). Across families (text to a date), they are two columns unless --rename says so.
    let tables: BTreeSet<&String> = gone.iter().map(|(_, (t, _))| t).filter(|t| to.objects.contains_key(*t)).collect();
    // Across families, the one that goes and the one that comes, which the person settles.
    let mut across: Vec<(String, String)> = Vec::new();
    for table in tables {
        let paired_old: BTreeSet<&String> = decided.values().map(|(old, _)| old).collect();
        let left: Vec<&String> = gone.iter().filter(|(id, (t, _))| t == table && !dropped.contains(id) && !stated.contains(id) && !paired_old.contains(id)).map(|(id, _)| id).collect();
        let came: Vec<&String> = come.iter().filter(|(id, (t, _))| t == table && !decided.contains_key(id)).map(|(id, _)| id).collect();
        if left.len() == 1 && came.len() == 1 {
            if family(&from.objects[left[0]].def) == family(&to.objects[came[0]].def) {
                decided.insert(came[0].clone(), (left[0].clone(), false));
            } else if parent_of(&from.objects[table.as_str()]).is_none() {
                across.push((left[0].clone(), came[0].clone()));
            }
        }
    }
    follow(&mut decided, &mut followers);
    alterer.schemas(from, to);
    alterer.decide(&decided.iter().map(|(new, (old, _))| (old.clone(), new.clone())).collect::<Vec<_>>());

    // A partition, or a table inheriting another, of a table the target keeps, which the target
    // doesn't name, was made at run time (pg_partman's, TimescaleDB's chunks): data, left as it is.
    // So is a partition of one of those, as far down as they go.
    let mut left: BTreeSet<String> = BTreeSet::new();
    loop {
        let more: Vec<&Object> = from.objects.values().filter(|o| from.live && o.kind == Some(Kind::Table) && !to.objects.contains_key(&o.id) && !left.contains(&o.id) && parent_of(o).is_some_and(|p| to.objects.contains_key(&p) || left.contains(&p))).collect();
        if more.is_empty() {
            break;
        }
        for o in more {
            left.extend(with_owned(from, &o.id).into_iter().map(String::from));
        }
    }
    // A default privilege of the live database the target doesn't name is its environment's (a
    // platform sets its own as it makes a database): left as it is.
    left.extend(from.objects.values().filter(|o| from.live && o.id.starts_with("default privileges ") && !to.objects.contains_key(&o.id)).map(|o| o.id.clone()));
    // So is a privilege on what an extension made that the target doesn't name: an extension the
    // environment provides is copied into a shadow as it is made, with none of the privileges the
    // environment has granted or revoked on it since.
    left.extend(from.objects.values().filter(|o| from.live && o.extra.iter().any(|l| l == ENVIRONMENTS) && !to.objects.contains_key(&o.id)).map(|o| o.id.clone()));
    // So is an extension of the live database the target doesn't have (one a platform installs, as
    // Supabase's `pgcrypto`), with the schema it is in where the target lacks that too: a plan from a
    // live database never drops one. A migration that means to says so itself.
    for o in from.objects.values().filter(|o| from.live && o.kind == Some(Kind::Extension) && !to.objects.contains_key(&o.id)) {
        left.insert(o.id.clone());
        let schema = format!("schema {}", o.def);
        if from.objects.contains_key(&schema) && !to.objects.contains_key(&schema) {
            left.extend(with_owned(from, &schema).into_iter().map(String::from));
        }
    }
    let mut drops: BTreeSet<String> = BTreeSet::new();
    let mut creates: BTreeSet<String> = BTreeSet::new();
    let mut alters: BTreeMap<String, Vec<String>> = BTreeMap::new();
    // Altered in a way a view, rule, policy or trigger on it blocks, and of those, made again.
    let mut blocking: BTreeSet<String> = BTreeSet::new();
    let mut remade: BTreeSet<String> = BTreeSet::new();
    // What the server renames with a renamed column (a key on it, a foreign key to it), whose
    // definition then is the target's, stays as it is, with the renamed columns it needs.
    let renamed_columns: BTreeMap<String, String> = decided.iter().map(|(new, (old, _))| (old.clone(), new.clone())).collect();
    let mut kept_through: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (id, a) in &from.objects {
        if let Some(b) = to.objects.get(id).filter(|b| a.def != b.def) {
            let under: Vec<String> = a.deps.iter().filter(|d| renamed_columns.contains_key(*d)).cloned().collect();
            // Not on a table with partitions or children, whose copies of it keep names made from
            // the old column's, nor on a column renamed with its parent's.
            let parented = a.owner.as_deref().is_some_and(|t| [from, to].iter().any(|s| s.objects.values().any(|o| o.kind == Some(Kind::Table) && parent_of(o).as_deref() == Some(t))));
            let follows = under.iter().any(|old| followers.contains(&renamed_columns[old]));
            // Nor where a column it holds changes its values (its type, its collation, a stored
            // expression), which the server may refuse under it.
            let changes = a.deps.iter().filter(|d| from.objects.get(*d).is_some_and(|c| c.kind == Some(Kind::Column))).any(|d| to.objects.get(renamed_columns.get(d).unwrap_or(d)).is_none_or(|c| !alterer.keeps_values(&from.objects[d], c)));
            if !under.is_empty() && !parented && !follows && !changes && alterer.renamed_under(a, &renamed_columns).is_some_and(|d| d == b.def) {
                kept_through.insert(id.clone(), under);
                continue;
            }
            if alterer.keeps(a, b) {
                continue;
            }
        }
        // A partitioned table (Postgres's) whose definition changes only by its own columns' new names (its partition key's,
        // which Postgres renames with the column, in the table and in each partition) is kept by
        // the renames, where making it again would drop its rows: where each renamed column of the
        // key keeps its values, as a key's column can't change type, and each partition stays
        // attached to it.
        if let Some(b) = to.objects.get(id).filter(|b| a.kind == Some(Kind::Table) && a.def != b.def && a.def.contains(" partition by ") && b.def.contains(" partition by ")) {
            let prefix = format!("column {}.", id.strip_prefix("table ").unwrap_or(id));
            let own: Vec<(&String, &String)> = renamed_columns.iter().filter(|(old, _)| old.starts_with(&prefix)).collect();
            // Each name as the ids write it, which is as the definition does.
            let swapped = own.iter().fold(a.def.clone(), |def, (old, new)| renamed_identifier(&def, &old[prefix.len()..], new.strip_prefix(&prefix).unwrap_or(new)));
            // The key's columns can't change type; the others change as any column does.
            let key = a.def.split_once(" partition by ").map_or("", |(_, k)| k);
            let in_key = |old: &str| renamed_identifier(key, old, "\u{1}") != key;
            let keeps = own.iter().filter(|(old, _)| in_key(&old[prefix.len()..])).all(|(old, new)| to.objects.get(*new).is_some_and(|n| alterer.keeps_values(&from.objects[*old], n)));
            // A partition made at run time, which the target doesn't declare, stays attached too.
            let attached = from.objects.iter().filter(|(_, o)| o.kind == Some(Kind::Table) && parent_of(o).as_deref() == Some(id.as_str())).all(|(p, _)| left.contains(p) || to.objects.get(p).is_some_and(|o| parent_of(o).as_deref() == Some(id.as_str())));
            if !own.is_empty() && swapped == b.def && keeps && attached {
                kept_through.insert(id.clone(), own.iter().map(|(old, _)| (*old).clone()).collect());
                continue;
            }
        }
        match to.objects.get(id) {
            None if left.contains(id) => {}
            None => {
                drops.insert(id.clone());
            }
            Some(b) if a.def != b.def => match (&b.change, alterer.alter(a, b)) {
                (Change::Alter { blocks }, Some(statements)) => {
                    let remakes = alterer.remakes(a, b);
                    if *blocks || remakes {
                        blocking.insert(id.clone());
                    }
                    if remakes {
                        remade.insert(id.clone());
                    }
                    alters.insert(id.clone(), statements);
                }
                _ => {
                    drops.insert(id.clone());
                    creates.insert(id.clone());
                }
            },
            Some(_) => {}
        }
    }
    for id in to.objects.keys() {
        if !from.objects.contains_key(id) {
            creates.insert(id.clone());
        }
    }
    // An index attached to one the plan drops goes with it: one the target keeps is made again after.
    for (id, o) in &from.objects {
        if o.kind == Some(Kind::Index) && o.goes_with.as_ref().is_some_and(|g| drops.contains(g)) && to.objects.contains_key(id) && !drops.contains(id) {
            alters.remove(id);
            drops.insert(id.clone());
            creates.insert(id.clone());
        }
    }
    // What a change makes again itself is no change of its own, and what needs it waits for that
    // change.
    let mut taken_by: BTreeMap<String, String> = BTreeMap::new();
    for id in alters.keys().cloned().collect::<Vec<_>>() {
        for along in alterer.takes_along(&from.objects[&id], &to.objects[&id]) {
            taken_by.insert(along.clone(), id.clone());
            alters.remove(&along);
            drops.remove(&along);
            creates.remove(&along);
        }
    }
    // What a change converts in place blocks as a column whose type changes does.
    let mut converted: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for id in alters.keys() {
        let columns: Vec<String> = alterer.converts(&from.objects[id], &to.objects[id]).into_iter().filter(|c| from.objects.contains_key(c) && to.objects.contains_key(c)).collect();
        for c in &columns {
            blocking.insert(c.clone());
            remade.insert(c.clone());
        }
        if !columns.is_empty() {
            converted.insert(id.clone(), columns);
        }
    }

    // Each rename's statements, where its table stays; a stated one then changes the column, under
    // its new name, as any column changes.
    let mut renames: BTreeMap<String, (String, Vec<String>)> = BTreeMap::new();
    for (new_id, (old_id, was_stated)) in &decided {
        let table = from.objects[old_id].owner.clone().unwrap_or_default();
        if drops.contains(&table) {
            continue;
        }
        if followers.contains(new_id) {
            // Renamed with its parent's, it changes as itself after.
            let statements = if from.objects[old_id].def != to.objects[new_id].def { alterer.alter(&from.objects[old_id], &to.objects[new_id]).unwrap_or_default() } else { vec![] };
            renames.insert(new_id.clone(), (old_id.clone(), statements));
            continue;
        }
        let Some(mut statements) = alterer.rename(&from.objects[old_id], &to.objects[new_id]) else { continue };
        let _ = was_stated;
        if from.objects[old_id].def != to.objects[new_id].def {
            // What the rename already did, such as a Postgres not null renamed with its column, the
            // change would do again, on a name no longer there.
            match alterer.alter(&from.objects[old_id], &to.objects[new_id]) {
                Some(more) => {
                    for s in more {
                        if !statements.contains(&s) {
                            statements.push(s);
                        }
                    }
                }
                None => continue,
            }
        }
        renames.insert(new_id.clone(), (old_id.clone(), statements));
    }
    // A partition's index under its table's index, named otherwise in the target (the server named
    // it after its table's column, a name a sibling held), is renamed: it is the one the target has.
    let attached = |s: &Schema| -> BTreeMap<(String, String), String> { s.objects.values().filter(|o| o.kind == Some(Kind::Index)).filter_map(|o| Some(((o.goes_with.clone()?, o.owner.clone()?), o.id.clone()))).collect() };
    let (was_attached, is_attached) = (attached(from), attached(to));
    for (key, old_id) in &was_attached {
        let Some(new_id) = is_attached.get(key).filter(|n| *n != old_id && to.objects.contains_key(&key.0) && from.objects.contains_key(&key.0)) else { continue };
        if renames.contains_key(new_id) || !alterer.renames_as(&from.objects[old_id], &to.objects[new_id]) {
            continue;
        }
        if let Some(statements) = alterer.rename(&from.objects[old_id], &to.objects[new_id]) {
            renames.insert(new_id.clone(), (old_id.clone(), statements));
        }
    }
    // An index of a table that goes while one alike but for its name comes is renamed, which builds
    // nothing: where each is the other's only match, nothing hangs on either (a comment, a setting,
    // a key that references it), and the new name is no relation's in the schema the plan starts from.
    let held_by = |s: &Schema, id: &str| s.objects.values().any(|o| o.owner.as_deref() == Some(id) || o.deps.contains(id) || o.goes_with.as_deref() == Some(id));
    let plain_index = |s: &Schema, id: &str| s.objects.get(id).is_some_and(|o| o.kind == Some(Kind::Index) && o.goes_with.is_none() && o.after.is_empty() && !o.def.contains('\n') && !held_by(s, id));
    // A constraint's name is its index's too.
    let names_in = |s: &Schema, but: &str| -> BTreeSet<String> { s.objects.values().filter(|o| o.id != but && matches!(o.kind, Some(Kind::Table | Kind::View | Kind::Sequence | Kind::Index | Kind::Constraint))).filter_map(|o| o.id.split_once(' ').map(|(_, n)| last_written(n))).collect() };
    let named_relations = names_in(from, "");
    let gone_indexes: Vec<String> = drops.iter().filter(|id| !to.objects.contains_key(id.as_str()) && plain_index(from, id.as_str()) && !renames.values().any(|(old, _)| old == *id)).cloned().collect();
    let come_indexes: Vec<String> = creates.iter().filter(|id| !from.objects.contains_key(id.as_str()) && plain_index(to, id.as_str()) && !renames.contains_key(id.as_str())).cloned().collect();
    let alike = |old: &str, new: &str| from.objects[old].owner == to.objects[new].owner && alterer.renames_as(&from.objects[old], &to.objects[new]);
    let mut index_renames = Vec::new();
    for old_id in &gone_indexes {
        let [new_id] = come_indexes.iter().filter(|n| alike(old_id.as_str(), n.as_str())).collect::<Vec<&String>>()[..] else { continue };
        // Nor where the target gives the old name to something else, which the plan may make first.
        let old_name = last_written(old_id.strip_prefix("index ").unwrap_or(old_id));
        if gone_indexes.iter().filter(|o| alike(o.as_str(), new_id.as_str())).count() != 1 || named_relations.contains(&last_written(new_id.strip_prefix("index ").unwrap_or(new_id))) || names_in(to, new_id).contains(&old_name) {
            continue;
        }
        if let Some(statements) = alterer.rename(&from.objects[old_id], &to.objects[new_id]) {
            index_renames.push((new_id.clone(), (old_id.clone(), statements)));
        }
    }
    renames.extend(index_renames);
    for (new_id, (old_id, _)) in &renames {
        drops.remove(old_id);
        creates.remove(new_id);
    }
    // One whose column the plan doesn't rename after all (its table made again) is made again.
    for (id, under) in &kept_through {
        if !under.iter().all(|old| renames.values().any(|(o, _)| o == old)) {
            drops.insert(id.clone());
            creates.insert(id.clone());
        }
    }

    // Whatever depends on an object dropped and created again goes and comes back with it, and so
    // does whatever a blocking change would refuse; an object whose owner is replaced is replaced.
    let mut dependents: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (id, o) in &from.objects {
        for d in &o.deps {
            dependents.entry(d.as_str()).or_default().push(id.as_str());
        }
        if let Some(owner) = &o.owner {
            dependents.entry(owner.as_str()).or_default().push(id.as_str());
        }
    }
    // What goes with an object made again goes and comes back too: a partition's index with its
    // table's.
    let mut goers: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (id, o) in &from.objects {
        if let Some(with) = &o.goes_with {
            goers.entry(with.as_str()).or_default().push(id.as_str());
        }
    }
    // The columns whose defaults are taken off and set again around what they read.
    let mut hooks: BTreeMap<String, (Vec<String>, Vec<String>)> = BTreeMap::new();
    // What a change drops itself (the columns a table leaves with a parent) goes as a drop does.
    let left_by_change: BTreeSet<String> = taken_by.keys().filter(|a| from.objects.contains_key(*a) && !to.objects.contains_key(*a)).cloned().collect();
    // What a change makes again takes along (an enum's domains) is made again too, under what
    // takes or gives it.
    let remade_along: Vec<String> = taken_by.iter().filter(|(a, t)| remade.contains(*t) && from.objects.contains_key(*a) && to.objects.contains_key(*a)).map(|(a, _)| a.clone()).collect();
    remade.extend(remade_along.iter().cloned());
    let mut queue: Vec<String> = drops.iter().cloned().chain(blocking.iter().cloned()).chain(left_by_change.iter().cloned()).chain(remade_along.iter().cloned()).collect();
    let mut seen: BTreeSet<String> = queue.iter().cloned().collect();
    loop {
        while let Some(id) = queue.pop() {
            let replaced = drops.contains(&id) && creates.contains(&id);
            let gone = (drops.contains(&id) && !creates.contains(&id)) || left_by_change.contains(&id);
            if replaced {
                for goer in goers.get(id.as_str()).into_iter().flatten() {
                    if to.objects.contains_key(*goer) && !(drops.contains(*goer) && creates.contains(*goer)) && !renames.contains_key(*goer) && !renames.values().any(|(old, _)| old == goer) {
                        alters.remove(*goer);
                        drops.insert(goer.to_string());
                        creates.insert(goer.to_string());
                        if seen.insert(goer.to_string()) {
                            queue.push(goer.to_string());
                        }
                    }
                }
            }
            for dependent in dependents.get(id.as_str()).into_iter().flatten() {
                let d = &from.objects[*dependent];
                let owned = d.owner.as_deref() == Some(id.as_str());
                // A column whose default calls a function that goes has its default taken off first.
                if gone && from.objects[&id].kind == Some(Kind::Function) && d.kind == Some(Kind::Column) && !owned && !d.extra.iter().any(|l| l == GENERATED) && !drops.contains(*dependent) {
                    if let Some(hook) = to.objects.get(*dependent).and_then(|t| alterer.unhook(d, t)) {
                        hooks.insert(dependent.to_string(), hook);
                        continue;
                    }
                }
                // A column another table takes from a column that goes, which the target keeps, is kept
                // before it goes.
                let source = &from.objects[&id];
                if gone && d.kind == Some(Kind::Column) && source.kind == Some(Kind::Column) && d.owner != source.owner && !drops.contains(*dependent) && source.owner.as_ref().is_some_and(|w| to.objects.contains_key(w)) {
                    if let Some(keep) = to.objects.get(*dependent).and_then(|t| alterer.kept_from(d, t, source)) {
                        // Once for its table, however many of its columns it keeps.
                        let held = hooks.entry(d.owner.clone().unwrap_or_else(|| dependent.to_string())).or_default();
                        for s in keep.0 {
                            if !held.0.contains(&s) {
                                held.0.push(s);
                            }
                        }
                        for s in keep.1 {
                            if !held.1.contains(&s) {
                                held.1.push(s);
                            }
                        }
                        continue;
                    }
                }
                // What the target keeps but depends on an object it drops (a foreign key on a unique
                // constraint the target makes a primary key) goes and comes back, depending on what the
                // target has instead. What holds rows (a table, a column, a type its columns have) is
                // never made again for it: it changes in place, as its own definition says, or the
                // drop fails on the database.
                if gone {
                    let holds_nothing = matches!(d.kind, Some(Kind::Constraint | Kind::Index | Kind::View | Kind::Trigger | Kind::Policy | Kind::Rule | Kind::Statistics | Kind::Function | Kind::Operator | Kind::Cast | Kind::Comment));
                    if owned || !holds_nothing || drops.contains(*dependent) || alters.contains_key(*dependent) || !to.objects.contains_key(*dependent) {
                        continue;
                    }
                    alters.remove(*dependent);
                    drops.insert(dependent.to_string());
                    creates.insert(dependent.to_string());
                    if seen.insert(dependent.to_string()) {
                        queue.push(dependent.to_string());
                    }
                    continue;
                }
                // A column whose default calls a function made again keeps its rows: the default goes
                // before the function, and comes back after.
                let generated = d.extra.iter().any(|l| l == GENERATED);
                if replaced && d.kind == Some(Kind::Column) && !owned && !generated && from.objects[&id].kind == Some(Kind::Function) && !drops.contains(*dependent) {
                    if let Some(hook) = to.objects.get(*dependent).and_then(|t| alterer.unhook(d, t)) {
                        hooks.insert(dependent.to_string(), hook);
                        continue;
                    }
                }
                // A blocking change refuses only views, rules, policies and triggers on it; the server
                // rebuilds an index or a constraint itself. A column of a type changed so changes
                // type too, and so blocks what is on it.
                if !replaced && d.kind == Some(Kind::Column) && !owned {
                    // What the column takes off around the change (a child's own default under its
                    // parent's retype) and puts back.
                    if !drops.contains(*dependent) {
                        if let Some(hook) = to.objects.get(*dependent).and_then(|t| alterer.around(d, t, &from.objects[&id])) {
                            hooks.insert(dependent.to_string(), hook);
                        }
                    }
                    // A generated column reading the column is made again around the change, which
                    // the server refuses under it: it holds nothing of its own.
                    if d.extra.iter().any(|l| l == GENERATED) && to.objects.contains_key(*dependent) && !drops.contains(*dependent) {
                        alters.remove(*dependent);
                        drops.insert(dependent.to_string());
                        creates.insert(dependent.to_string());
                        if seen.insert(dependent.to_string()) {
                            queue.push(dependent.to_string());
                        }
                        continue;
                    }
                    // A column of a type made again changes type, under what reads it.
                    if remade.contains(&id) {
                        remade.insert(dependent.to_string());
                    }
                    if seen.insert(dependent.to_string()) {
                        queue.push(dependent.to_string());
                    }
                    continue;
                }
                // A type made again takes the functions that take or give it along, and a column's
                // new type those whose bodies read it: each is made again around the change, as what
                // is on a column is.
                let made_again = remade.contains(&id) && d.kind == Some(Kind::Function);
                // What takes its column off and puts it back around the change keeps itself.
                if !replaced && !owned && !drops.contains(*dependent) {
                    if let Some(hook) = to.objects.get(*dependent).and_then(|t| alterer.around(d, t, &from.objects[&id])) {
                        // Taken off one column after another (a publication's tables), it comes back once.
                        let held = hooks.entry(dependent.to_string()).or_default();
                        for s in hook.0 {
                            if !held.0.contains(&s) {
                                held.0.push(s);
                            }
                        }
                        for s in hook.1 {
                            if !held.1.contains(&s) {
                                held.1.push(s);
                            }
                        }
                        continue;
                    }
                }
                if !replaced && !owned && !made_again && !matches!(d.kind, Some(Kind::View | Kind::Rule | Kind::Policy | Kind::Trigger)) {
                    continue;
                }
                if !replaced && owned {
                    continue;
                }
                if drops.contains(*dependent) && !creates.contains(*dependent) {
                    continue;
                }
                if !to.objects.contains_key(*dependent) {
                    continue;
                }
                alters.remove(*dependent);
                drops.insert(dependent.to_string());
                creates.insert(dependent.to_string());
                if seen.insert(dependent.to_string()) {
                    queue.push(dependent.to_string());
                }
            }
        }
        // What holds a value of the row of a relation the plan rewrites, which the server refuses
        // under the rewrite: a function or a view goes and comes back around it (and what is on it
        // with it), and a column's default is taken off, but where the column is moved to another
        // type and back, which takes it off itself.
        let mut held: Vec<String> = Vec::new();
        for rel in rewrites(from, to, alterer, &alters, &creates, &renames, &converted, &remade, &taken_by).keys() {
            for h in from.objects.values().filter(|h| holds_row(h, rel)) {
                if h.kind != Some(Kind::Column) {
                    if to.objects.contains_key(&h.id) && !(drops.contains(&h.id) && creates.contains(&h.id)) {
                        held.push(h.id.clone());
                    }
                    continue;
                }
                let moved = converted.values().flatten().any(|c| *c == h.id);
                // A column renamed has it taken off under its old name and set under its new.
                let now = renames.iter().find(|(_, (old, _))| *old == h.id).map_or(h.id.clone(), |(new, _)| new.clone());
                if let Some(hook) = to.objects.get(&now).filter(|_| !moved && !drops.contains(&h.id)).and_then(|t| alterer.unhook(h, t)) {
                    let on = hooks.entry(now).or_default();
                    for s in hook.0 {
                        if !on.0.contains(&s) {
                            on.0.push(s);
                        }
                    }
                    for s in hook.1 {
                        if !on.1.contains(&s) {
                            on.1.push(s);
                        }
                    }
                }
            }
        }
        if !held.is_empty() {
            for h in held {
                alters.remove(&h);
                drops.insert(h.clone());
                creates.insert(h.clone());
                if seen.insert(h.clone()) {
                    queue.push(h);
                }
            }
            continue;
        }
        // An index renamed under one the plan makes again goes with it, as the server drops a
        // partition's index with its table's: the target's is made then, under its name.
        let undone: Vec<String> = renames.iter().filter(|(_, (old, _))| from.objects[old].kind == Some(Kind::Index) && from.objects[old].goes_with.as_ref().is_some_and(|w| drops.contains(w))).map(|(new, _)| new.clone()).collect();
        if undone.is_empty() {
            break;
        }
        for new_id in undone {
            let Some((old_id, _)) = renames.remove(&new_id) else { continue };
            drops.insert(old_id.clone());
            creates.insert(new_id);
            if seen.insert(old_id.clone()) {
                queue.push(old_id);
            }
        }
    }

    // What the plan drops, itself or with its owner (an index's statistics, the index made again),
    // is taken off and put back around no change: it is made as the target has it after.
    hooks.retain(|id, _| !drops.contains(id) && !owners(from, id).iter().any(|w| drops.contains(*w)));

    // A revoke of what an object is given as it is made is made only with its owner, or with the
    // change of the column that makes it (an identity's sequence), and dropped only with its owner:
    // an object already there was never given it. One made is kept even where what gives it is new,
    // since the role the plan runs as makes the object, under its own default privileges.
    let as_made = |o: &Object| o.extra.iter().any(|l| l == AS_MADE);
    let made = |w: &String| creates.contains(w) || (alters.contains_key(w) && to.objects.get(w).is_some_and(|c| c.kind == Some(Kind::Column)));
    let unmade: Vec<String> = creates.iter().filter(|id| to.objects.get(*id).is_some_and(|o| as_made(o) && o.owner.as_ref().is_none_or(|w| !made(w)))).cloned().collect();
    let undropped: Vec<String> = drops.iter().filter(|id| from.objects.get(*id).is_some_and(|o| as_made(o) && o.owner.as_ref().is_none_or(|w| !drops.contains(w)))).cloned().collect();
    for id in unmade {
        creates.remove(&id);
    }
    for id in undropped {
        drops.remove(&id);
    }

    // An object goes with its owner: a dropped table's columns need no statement of their own, and
    // a created table's inline columns neither, unless the drops depend on each other in a circle
    // that dropping one of them first breaks.
    let mut apart = drops_apart(from, &drops);
    // An object the target keeps that would go with one it drops (a sequence a dropped table's
    // column owns) is cut loose first: what ties it there goes on its own, before that drop.
    for kept in from.objects.values().filter(|o| o.goes_with.is_some() && !drops.contains(&o.id) && owners(from, &o.id).iter().any(|w| drops.contains(*w))) {
        apart.extend(from.objects.values().filter(|o| o.owner.as_deref() == Some(kept.id.as_str()) && drops.contains(&o.id)).map(|o| o.id.clone()));
    }
    let dropped_with_owner = |id: &str| !apart.contains(id) && owners(from, id).iter().any(|o| drops.contains(*o));
    // What goes with another object is made with its owner only where that one is there already:
    // a new partition takes its table's indexes then, while a partition's index under an index the
    // plan makes too is made by name, before that one attaches it.
    let created_with_owner = |id: &str| {
        let o = &to.objects[id];
        o.inline && o.owner.as_deref().is_some_and(|w| creates.contains(w)) && o.goes_with.as_deref().is_none_or(|g| !creates.contains(g)) && !given_by_new(o, to, &creates)
    };

    // A column whose new default calls a function the plan makes, which reads the column, changes
    // first, the function is made, and then the default is set. So does one whose new default holds
    // the row of a relation the plan rewrites, whose rewrite it would refuse while set.
    let rewritten: BTreeSet<String> = rewrites(from, to, alterer, &alters, &creates, &renames, &converted, &remade, &taken_by).into_keys().collect();
    let mut deferred: BTreeSet<String> = BTreeSet::new();
    for (id, statements) in alters.iter_mut() {
        let (Some(a), Some(b)) = (from.objects.get(id), to.objects.get(id)) else { continue };
        let calls_back = b.deps.iter().any(|d| creates.contains(d) && to.objects.get(d).is_some_and(|f| f.kind == Some(Kind::Function) && f.deps.contains(id)));
        // A default calling a function whose other overload the plan drops, which the call would
        // name too while both stand: it goes before that one is dropped, and comes back after.
        let base = |f: &str| f.split('(').next().unwrap_or(f).to_string();
        let swapped = b.deps.iter().any(|g| creates.contains(g) && to.objects.get(g).is_some_and(|g| g.kind == Some(Kind::Function)) && a.deps.iter().any(|f| f != g && drops.contains(f) && !creates.contains(f) && base(f) == base(g)));
        let holds = rewritten.iter().any(|rel| holds_row(b, rel));
        if b.kind != Some(Kind::Column) || !(calls_back || swapped || holds) {
            continue;
        }
        let Some((unset, set)) = alterer.unhook(a, b) else { continue };
        let Some(set) = set.into_iter().next() else { continue };
        let Some((at, later)) = default_set_apart(statements, &set) else { continue };
        // What takes the default off already (its old one holding a row) stays.
        let on = hooks.entry(id.clone()).or_default();
        for s in if swapped { unset } else { vec![] } {
            if !on.0.contains(&s) {
                on.0.push(s);
            }
        }
        on.1.retain(|s| !s.starts_with(&at));
        on.1.extend(if later.is_empty() { vec![set] } else { later });
        deferred.insert(id.clone());
    }
    // A column renamed whose new default holds such a row has it set apart under its new name too.
    for (new_id, (old_id, statements)) in renames.iter_mut() {
        let (Some(a), Some(b)) = (from.objects.get(old_id.as_str()), to.objects.get(new_id.as_str())) else { continue };
        if b.kind != Some(Kind::Column) || !rewritten.iter().any(|rel| holds_row(b, rel)) {
            continue;
        }
        let Some(set) = alterer.unhook(a, b).and_then(|(_, set)| set.into_iter().next()) else { continue };
        let Some((at, later)) = default_set_apart(statements, &set) else { continue };
        let on = hooks.entry(new_id.clone()).or_default();
        on.1.retain(|s| !s.starts_with(&at));
        on.1.extend(if later.is_empty() { vec![set] } else { later });
        deferred.insert(new_id.clone());
    }

    let mut ops: Vec<Op> = Vec::new();
    for id in &drops {
        if !dropped_with_owner(id) {
            ops.push(Op::Drop(id.clone()));
        }
    }
    for (new_id, (_, statements)) in &renames {
        alters.insert(new_id.clone(), statements.clone());
    }
    for id in alters.keys() {
        ops.push(Op::Alter(id.clone()));
    }
    for id in &creates {
        if !created_with_owner(id) {
            ops.push(Op::Create(id.clone()));
        }
    }
    for id in hooks.keys() {
        ops.push(Op::Unhook(id.clone()));
        ops.push(Op::Rehook(id.clone()));
    }

    let renamed_as: BTreeMap<&str, &str> = renames.iter().map(|(new, (old, _))| (old.as_str(), new.as_str())).collect();
    // The names the plan drops relations and types under, each with the object holding it.
    let named_alike = |k: Option<Kind>| matches!(k, Some(Kind::Table | Kind::View | Kind::Sequence | Kind::Index | Kind::Type));
    let name_of = |id: &str| id.split_once(' ').map(|(_, n)| n.to_string());
    let dropped_names: BTreeMap<String, String> = drops.iter().filter(|d| !creates.contains(*d) && named_alike(from.objects[*d].kind)).filter_map(|d| Some((name_of(d)?, d.clone()))).collect();
    // The attributes the plan gives each composite type.
    let mut members_made: BTreeMap<&str, Vec<&String>> = BTreeMap::new();
    for id in &creates {
        let o = &to.objects[id];
        if let Some(owner) = o.owner.as_deref().filter(|w| o.kind == Some(Kind::Column) && to.objects.get(*w).is_some_and(|t| t.kind == Some(Kind::Type))) {
            members_made.entry(owner).or_default().push(id);
        }
    }
    // The objects whose change lets go of what of them something else holds.
    let releases = |id: &str| -> bool { alters.contains_key(id) && from.objects.get(id).zip(to.objects.get(id)).is_some_and(|(a, b)| alterer.releases(a, b)) };
    // The objects whose change binds their columns to another (a table made a table of a type).
    let binds = |id: &str| -> bool { alters.contains_key(id) && from.objects.get(id).zip(to.objects.get(id)).is_some_and(|(a, b)| alterer.binds(a, b)) };
    // What of a table its change may let go of: its indexes, and the columns it takes from another.
    let held_by_another = |d: &str| from.objects.get(d).is_some_and(|o| o.kind == Some(Kind::Index) || (o.kind == Some(Kind::Column) && o.deps.iter().any(|x| from.objects.get(x).is_some_and(|c| c.kind == Some(Kind::Column) && c.owner != o.owner))));
    // The edges: an op runs after every op in `after[op]`.
    let index: BTreeMap<Op, usize> = ops.iter().cloned().enumerate().map(|(k, op)| (op, k)).collect();
    let mut after: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); ops.len()];
    let find = |op: Op| index.get(&op).copied();
    // Where a created object's owner is created, or a dropped object's owner dropped, the owner's
    // op stands for it.
    let create_of = |id: &str| -> Option<usize> {
        let mut at = Some(id.to_string());
        while let Some(i) = at {
            if let Some(k) = find(Op::Create(i.clone())).or_else(|| find(Op::Alter(i.clone()))) {
                return Some(k);
            }
            at = to.objects.get(&i).filter(|o| o.inline).and_then(|o| o.owner.clone());
        }
        None
    };
    let drop_of = |id: &str| -> Option<usize> {
        let mut at = Some(id.to_string());
        while let Some(i) = at {
            if let Some(k) = find(Op::Drop(i.clone())) {
                return Some(k);
            }
            at = from.objects.get(&i).and_then(|o| o.owner.clone());
        }
        None
    };
    // The changes that drop copies of another object themselves, by what those copies depend on.
    let mut copies_need: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (k, op) in ops.iter().enumerate() {
        let Op::Alter(id) = op else { continue };
        let (Some(f), Some(t)) = (from.objects.get(id), to.objects.get(id)) else { continue };
        for d in alterer.copies_read(f, t) {
            copies_need.entry(d).or_default().push(k);
        }
    }
    for (k, op) in ops.iter().enumerate() {
        match op {
            Op::Create(id) | Op::Alter(id) => {
                let o = &to.objects[id];
                // After what it depends on, and its owner, exist as the target has them; a created
                // table waits for its inline columns' dependencies too, and an object on a column
                // waits for what the column's type is (an enum changed in place).
                let mut needs: BTreeSet<&String> = o.deps.iter().collect();
                for d in &o.deps {
                    if let Some(c) = to.objects.get(d).filter(|c| c.kind == Some(Kind::Column)) {
                        needs.extend(c.deps.iter());
                    }
                }
                // A column a table is to take from another (a parent's), on a table the plan
                // changes, is added (or changed, where it was the table's alone) before the change,
                // which may need it there as the other has it (a parent taken).
                let crosses = |o: &Object, s: &Schema| o.deps.iter().any(|d| s.objects.get(d).is_some_and(|c| c.kind == Some(Kind::Column) && c.owner != o.owner));
                let new_parent = |f: &Object| o.deps.iter().any(|d| to.objects.get(d).is_some_and(|c| c.kind == Some(Kind::Column) && c.owner != o.owner) && !f.deps.contains(d));
                let taken_from_another = o.kind == Some(Kind::Column) && crosses(o, to) && (matches!(op, Op::Create(_)) || from.objects.get(id).is_some_and(|f| !crosses(f, from) || new_parent(f)));
                match o.owner.as_ref().and_then(|w| find(Op::Alter(w.clone()))).filter(|_| taken_from_another) {
                    Some(j) => {
                        after[j].insert(k);
                    }
                    None => needs.extend(o.owner.iter()),
                }
                // A column the table had of its own, which another's new column is to merge with (a
                // parent's added), changes first: the server merges only columns alike.
                if matches!(op, Op::Alter(_)) && taken_from_another {
                    for d in o.deps.iter().filter(|d| to.objects.get(*d).is_some_and(|c| c.kind == Some(Kind::Column) && c.owner != o.owner) && !from.objects.contains_key(*d)) {
                        needs.remove(d);
                        if let Some(j) = find(Op::Create(d.clone())) {
                            after[j].insert(k);
                        }
                    }
                }
                if matches!(op, Op::Create(_)) {
                    needs.extend(o.after.iter());
                }
                // One made under a name the plan renames away is made after the rename.
                if let Some(j) = renamed_as.get(id.as_str()).filter(|_| matches!(op, Op::Create(_))).and_then(|new| find(Op::Alter(new.to_string()))) {
                    after[k].insert(j);
                }
                // A table, view, sequence, index or type made under a name one the plan drops holds
                // (a table's row type is a type of its name) is made after that drop.
                if matches!(op, Op::Create(_)) && named_alike(o.kind) {
                    if let Some(j) = name_of(id).and_then(|n| dropped_names.get(&n)).and_then(|d| find(Op::Drop(d.clone()))) {
                        after[k].insert(j);
                    }
                }
                // What needs an object a change makes again waits for that change.
                for d in needs.clone() {
                    if let Some(x) = taken_by.get(d.as_str()).filter(|x| *x != id) {
                        if let Some(j) = find(Op::Alter(x.clone())) {
                            after[k].insert(j);
                        }
                    }
                }
                // An alter after what takes it off (or its table), where it is taken off around
                // another's change.
                for hooked in [Some(id.clone()), o.owner.clone()].into_iter().flatten() {
                    if let Some(j) = find(Op::Unhook(hooked)).filter(|_| matches!(op, Op::Alter(_))) {
                        after[k].insert(j);
                    }
                }
                // A column's alter after the change that drops what it depended on (a column its
                // table drops as it leaves a parent, whose not null a child had of it).
                if matches!(op, Op::Alter(_)) && o.kind == Some(Kind::Column) {
                    for d in from.objects.get(id.as_str()).into_iter().flat_map(|f| f.deps.iter()) {
                        if let Some(j) = taken_by.get(d).filter(|t| *t != id && !to.objects.contains_key(d)).and_then(|t| find(Op::Alter(t.clone()))) {
                            after[k].insert(j);
                        }
                    }
                }
                if matches!(op, Op::Alter(_)) {
                    // A change that drops what it takes along waits for what keeps what depends on it.
                    for (along, _) in taken_by.iter().filter(|(a, t)| *t == id && !to.objects.contains_key(*a)) {
                        let (mut down, mut seen): (Vec<&str>, BTreeSet<&str>) = (dependents.get(along.as_str()).into_iter().flatten().copied().collect(), BTreeSet::new());
                        while let Some(d) = down.pop() {
                            if !seen.insert(d) {
                                continue;
                            }
                            if let Some(j) = find(Op::Unhook(d.to_string())) {
                                after[k].insert(j);
                            }
                            if from.objects.get(d).is_some_and(|c| c.kind == Some(Kind::Column)) && held_by_another(d) {
                                down.extend(dependents.get(d).into_iter().flatten().copied());
                            } else if d != id.as_str() && from.objects.get(d).is_some_and(|o| o.owner.as_deref() != Some(id.as_str())) {
                                // What is on it (a publication's column list) changes or goes first.
                                if let Some(j) = find(Op::Alter(d.to_string())).or_else(|| drop_of(d)).filter(|j| *j != k) {
                                    after[k].insert(j);
                                }
                            }
                        }
                    }
                }
                // And what its database says it needs beside.
                if let (Op::Alter(_), Some(f)) = (op, from.objects.get(id.as_str())) {
                    for d in alterer.waits_for(f, o) {
                        if let Some(j) = create_of(&d).filter(|j| *j != k) {
                            after[k].insert(j);
                        }
                    }
                    for d in alterer.waits_for_drops(f, o) {
                        if let Some(j) = drop_of(&d).filter(|j| *j != k) {
                            after[k].insert(j);
                        }
                    }
                }
                // A change that makes objects itself needs what they need, but for what is its own
                // or what it makes too.
                if matches!(op, Op::Alter(_)) {
                    for (along, taker) in &taken_by {
                        if taker != id {
                            continue;
                        }
                        for d in to.objects.get(along).into_iter().flat_map(|a| a.deps.iter()) {
                            if d != id && taken_by.get(d) != Some(id) && to.objects.get(d).is_some_and(|x| x.owner.as_deref() != Some(id.as_str())) {
                                needs.insert(d);
                            }
                        }
                    }
                }
                // What needs a composite type needs the attributes the plan gives it.
                for d in needs.clone() {
                    needs.extend(members_made.get(d.as_str()).into_iter().flatten().filter(|m| **m != id));
                }
                // A column added to a table is added after a table inheriting from it renames a
                // column of that name away, which the server would otherwise take for the new one.
                if matches!(op, Op::Create(_)) && o.kind == Some(Kind::Column) {
                    if let (Some(table), Some(rest)) = (o.owner.as_deref().and_then(name_of), id.strip_prefix("column ")) {
                        let column = last_written(rest);
                        let inherits = |t: &str| [from.objects.get(t), to.objects.get(t)].into_iter().flatten().any(|o| o.extra.iter().any(|l| l.strip_prefix("inherits ").is_some_and(|ps| ps.split(", ").any(|p| p == table))));
                        for (old, new) in &renamed_as {
                            let child = from.objects.get(*old).and_then(|c| c.owner.as_deref());
                            if old.strip_prefix("column ").is_some_and(|r| last_written(r) == column) && child.is_some_and(|c| inherits(c)) {
                                if let Some(j) = find(Op::Alter((*new).to_string())) {
                                    after[k].insert(j);
                                }
                            }
                        }
                    }
                }
                // A type made again after a table that holds a column of it from another leaves
                // that other: the column converts as its own then.
                if matches!(op, Op::Alter(_)) && remade.contains(id.as_str()) {
                    for d in dependents.get(id.as_str()).into_iter().flatten() {
                        if let Some(j) = from.objects.get(*d).filter(|c| c.kind == Some(Kind::Column) && held_by_another(d)).and_then(|c| c.owner.clone()).filter(|w| releases(w)).and_then(|w| find(Op::Alter(w))) {
                            after[k].insert(j);
                        }
                    }
                }
                // A change that converts columns after their tables leave what held them (a typed
                // table's type), which refused the conversion: but for a table's own column, where the
                // table's change binds it to a type, which converts nothing after.
                if matches!(op, Op::Alter(_)) {
                    for c in converted.get(id.as_str()).into_iter().flatten() {
                        if let Some(j) = from.objects.get(c).and_then(|c| c.owner.clone()).filter(|w| releases(w) && !(binds(w) && !held_by_another(c))).and_then(|w| find(Op::Alter(w))) {
                            after[k].insert(j);
                        }
                    }
                }
                // And a table that comes to be held so (made a table of a type) after the changes
                // that convert its own columns; one another held waits for the table to leave it.
                if let (Op::Alter(_), Some(f)) = (op, from.objects.get(id.as_str())) {
                    if alterer.binds(f, o) {
                        for (x, columns) in &converted {
                            if x != id && columns.iter().any(|c| from.objects.get(c).is_some_and(|c| c.owner.as_deref() == Some(id.as_str())) && !(releases(id) && held_by_another(c))) {
                                if let Some(j) = find(Op::Alter(x.clone())) {
                                    after[k].insert(j);
                                }
                            }
                        }
                    }
                }
                // What is on a column a change converts comes back after it.
                for (x, columns) in &converted {
                    if x != id && o.deps.iter().any(|d| columns.contains(d)) {
                        if let Some(j) = find(Op::Alter(x.clone())) {
                            after[k].insert(j);
                        }
                    }
                }
                for c in to.objects.values() {
                    if c.inline && c.owner.as_deref() == Some(id.as_str()) && matches!(op, Op::Create(_)) && created_with_owner(&c.id) {
                        needs.extend(c.deps.iter().filter(|d| *d != id));
                    }
                }
                for d in needs {
                    // A default the column sets after the function it calls is made.
                    if deferred.contains(id) && to.objects.get(d.as_str()).is_some_and(|f| f.kind == Some(Kind::Function)) {
                        continue;
                    }
                    // A function reads a column by its name and type: one whose other properties
                    // change (a default that calls it) is there for it already.
                    let kept_column = |d: &str| from.objects.get(d).is_some_and(|c| c.kind == Some(Kind::Column)) && !remade.contains(d) && !renames.contains_key(d);
                    if o.kind == Some(Kind::Function) && kept_column(d.as_str()) {
                        continue;
                    }
                    // Unless that change drops what this one is on, which this one changes before.
                    let before_it = matches!(op, Op::Alter(_)) && taken_by.iter().any(|(a, t)| t == d && !to.objects.contains_key(a) && from.objects.get(id.as_str()).is_some_and(|f| f.deps.contains(a)));
                    // Or its database needs nothing of that change first.
                    let needless = |j: usize| match (op, &ops[j]) {
                        (Op::Alter(_) | Op::Create(_), Op::Alter(x)) => from.objects.get(x).zip(to.objects.get(x)).is_some_and(|(a, b)| alterer.runs_before(o, a, b)),
                        _ => false,
                    };
                    if let Some(j) = create_of(d).filter(|j| !before_it && !needless(*j)) {
                        if j != k {
                            after[k].insert(j);
                        }
                    }
                }
                // After its own drop, where it is replaced, or the drop of what it goes with.
                if let Some(j) = find(Op::Drop(id.clone())) {
                    after[k].insert(j);
                } else if drops.contains(id) {
                    for o in owners(from, id) {
                        if let Some(j) = find(Op::Drop(o.to_string())) {
                            after[k].insert(j);
                        }
                    }
                }
                // An alter after the changes of the columns leaving a type that holds what it
                // changes (a composite type with an attribute of an enum, a domain over it).
                if matches!(op, Op::Alter(_)) {
                    for dependent in dependents.get(id.as_str()).into_iter().flatten() {
                        let d = &from.objects[*dependent];
                        let holder = match d.kind {
                            Some(Kind::Column) => d.owner.as_deref().filter(|w| from.objects.get(*w).is_some_and(|t| t.kind == Some(Kind::Type))),
                            Some(Kind::Type) => Some(*dependent),
                            _ => None,
                        };
                        for user in holder.and_then(|h| dependents.get(h)).into_iter().flatten() {
                            let holder = holder.unwrap_or_default().to_string();
                            // One leaving for what the change makes again comes after it instead.
                            let leaves = from.objects[*user].deps.contains(&holder) && to.objects.get(*user).is_some_and(|u| !u.deps.contains(&holder) && !u.deps.contains(id) && !u.deps.iter().any(|d| taken_by.get(d) == Some(id)));
                            if let Some(j) = find(Op::Alter(user.to_string())).filter(|_| leaves) {
                                after[k].insert(j);
                            }
                        }
                    }
                }
                // An alter after the changes of what stops depending on it (a column moved to
                // another enum, before the one it leaves is made again), but for what moves to an
                // object the change makes again, and where its database needs nothing of that
                // change first (a SQLite rebuild that makes the table again with it).
                if matches!(op, Op::Alter(_)) {
                    for dependent in dependents.get(id.as_str()).into_iter().flatten() {
                        let leaves = from.objects[*dependent].deps.contains(id) && to.objects.get(*dependent).is_some_and(|d| !d.deps.contains(id) && !d.deps.iter().any(|x| taken_by.get(x) == Some(id)));
                        let needless = || to.objects.get(*dependent).is_some_and(|d| alterer.runs_before(o, &from.objects[*dependent], d));
                        if let Some(j) = find(Op::Alter(dependent.to_string())).filter(|_| leaves && !needless()) {
                            after[k].insert(j);
                        }
                    }
                }
                // A type's change after the drops of its own attributes, which it is made without.
                if from.objects.get(id.as_str()).is_some_and(|t| t.kind == Some(Kind::Type)) {
                    for a in from.objects.values().filter(|a| a.owner.as_deref() == Some(id.as_str()) && a.kind == Some(Kind::Column)) {
                        if let Some(j) = find(Op::Drop(a.id.clone())) {
                            after[k].insert(j);
                        }
                    }
                }
                // A change that converts columns after the drops of what is on them.
                for c in converted.get(id.as_str()).into_iter().flatten() {
                    for dependent in dependents.get(c.as_str()).into_iter().flatten() {
                        if let Some(j) = drop_of(dependent) {
                            after[k].insert(j);
                        }
                    }
                }
                // An alter after the drops of what depends on it and is replaced (a view on a
                // column whose type changes).
                if matches!(op, Op::Alter(_)) && (blocking.contains(id.as_str()) || remade.contains(id.as_str()) || converted.contains_key(id.as_str())) {
                    // A sequence owned by the column blocks no change of it, and goes after the
                    // change takes the column's default off it; a function reading the column
                    // blocks only a change of its type.
                    let column_kept = from.objects.get(id.as_str()).is_some_and(|o| o.kind == Some(Kind::Column)) && !remade.contains(id.as_str());
                    // What the change lets go of is dropped after it.
                    let released = |d: &str| releases(id) && from.objects[d].owner.as_deref() == Some(id.as_str()) && held_by_another(d);
                    for dependent in dependents.get(id.as_str()).into_iter().flatten().filter(|d| !matches!(from.objects[**d].kind, Some(Kind::SequenceOwner | Kind::Sequence)) && !(column_kept && from.objects[**d].kind == Some(Kind::Function)) && !released(**d)) {
                        let mut reach = vec![*dependent];
                        // And what is on a column of it, or on what the change makes again itself.
                        if from.objects[*dependent].kind == Some(Kind::Column) || taken_by.get(*dependent) == Some(id) {
                            reach.extend(dependents.get(dependent).into_iter().flatten().filter(|d| !matches!(from.objects[**d].kind, Some(Kind::SequenceOwner | Kind::Sequence))));
                        }
                        for d in reach {
                            if let Some(j) = drop_of(d) {
                                after[k].insert(j);
                            }
                            // And after what takes itself off it.
                            if let Some(j) = find(Op::Unhook(d.to_string())) {
                                after[k].insert(j);
                            }
                        }
                    }
                }
            }
            Op::Unhook(id) => {
                // A table taken off its parents around their change, after the columns they gain
                // that it is to hold: added while it is off them, they would never reach it.
                for c in to.objects.values().filter(|c| c.kind == Some(Kind::Column) && c.owner.as_deref() == Some(id.as_str())) {
                    for d in c.deps.iter().filter(|d| to.objects.get(*d).is_some_and(|p| p.kind == Some(Kind::Column) && p.owner != c.owner)) {
                        if let Some(j) = find(Op::Create(d.clone())) {
                            after[k].insert(j);
                        }
                    }
                }
            }
            Op::Rehook(id) => {
                // A table kept around its parents' changes takes them again after its columns'
                // changes and the parents' that went.
                for c in from.objects.values().filter(|c| c.kind == Some(Kind::Column) && c.owner.as_deref() == Some(id.as_str())) {
                    if let Some(j) = find(Op::Alter(c.id.clone())) {
                        after[k].insert(j);
                    }
                    for d in c.deps.iter().filter(|d| from.objects.get(*d).is_some_and(|p| p.kind == Some(Kind::Column) && p.owner != c.owner)) {
                        if let Some(j) = find(Op::Drop(d.clone())).or_else(|| taken_by.get(d).and_then(|t| find(Op::Alter(t.clone())))) {
                            after[k].insert(j);
                        }
                    }
                }
                // After the change that drops what it read itself.
                for d in from.objects.get(id).into_iter().flat_map(|o| &o.deps) {
                    if let Some(j) = taken_by.get(d).and_then(|t| find(Op::Alter(t.clone()))) {
                        after[k].insert(j);
                    }
                }
                // After what the default reads is back, what it read is gone, and the column's own
                // change.
                for d in &to.objects[id].deps {
                    if let Some(j) = create_of(d) {
                        after[k].insert(j);
                    }
                }
                for d in from.objects.get(id).into_iter().flat_map(|o| &o.deps) {
                    if let Some(j) = find(Op::Drop(d.clone())) {
                        after[k].insert(j);
                    }
                }
                if let Some(j) = find(Op::Alter(id.clone())) {
                    after[k].insert(j);
                }
            }
            Op::Drop(id) => {
                // An index its table's change lets go of, after that change.
                if let Some(owner) = from.objects[id].owner.as_ref().filter(|w| held_by_another(id) && releases(w)) {
                    if let Some(j) = find(Op::Alter(owner.clone())) {
                        after[k].insert(j);
                    }
                }
                // After a change that drops copies depending on it (a table leaving a parent whose
                // check calls it, the table's copy of which is its own too).
                for j in copies_need.get(id.as_str()).into_iter().flatten().filter(|j| **j != k) {
                    after[k].insert(*j);
                }
                // After the drops of what it owns that go on their own, before it.
                for owned in with_owned(from, id).into_iter().filter(|o| *o != id.as_str()) {
                    if let Some(j) = find(Op::Drop(owned.to_string())) {
                        after[k].insert(j);
                    }
                }
                // After the drops (and the changes) of what depends on it, or on anything it owns:
                // another table's foreign key depends on this table's column.
                // What it owns, and what goes with that (a sequence a column of it owns), which the
                // server drops with it.
                let mut gone_with: Vec<&str> = with_owned(from, id);
                gone_with.extend(from.objects.values().filter(|o| o.goes_with.as_deref().is_some_and(|g| gone_with.contains(&g))).map(|o| o.id.as_str()).collect::<Vec<_>>());
                let reach: Vec<&str> = gone_with.iter().flat_map(|o| dependents.get(o).into_iter().flatten().copied()).filter(|d| !gone_with.contains(d)).collect();
                // What the drop takes with it down a table's children (a child's inherited column, and
                // its children's) is kept before it, where the target keeps it.
                let (mut down, mut seen): (Vec<&str>, BTreeSet<&str>) = (reach.clone(), BTreeSet::new());
                while let Some(d) = down.pop() {
                    if !seen.insert(d) {
                        continue;
                    }
                    if let Some(j) = find(Op::Unhook(d.to_string())) {
                        after[k].insert(j);
                    }
                    let owner = from.objects.get(d).and_then(|c| c.owner.clone());
                    if let Some(j) = owner.clone().and_then(|w| find(Op::Unhook(w))) {
                        after[k].insert(j);
                    }
                    // A child that leaves the parent for good leaves first, keeping the column.
                    if let Some(j) = owner.filter(|w| releases(w) && to.objects.contains_key(d)).and_then(|w| find(Op::Alter(w))) {
                        after[k].insert(j);
                    }
                    if from.objects.get(d).is_some_and(|c| c.kind == Some(Kind::Column)) && held_by_another(d) {
                        down.extend(dependents.get(d).into_iter().flatten().copied());
                    } else if !reach.contains(&d) {
                        // What is on a child's column it takes along goes or changes before it.
                        if let Some(j) = drop_of(d).filter(|j| *j != k) {
                            after[k].insert(j);
                        }
                        let now = renamed_as.get(d).map(|n| n.to_string()).unwrap_or_else(|| d.to_string());
                        if let Some(j) = find(Op::Alter(now)) {
                            after[k].insert(j);
                        }
                    }
                }
                // A column another table takes from this one (a child's), on a table that keeps it,
                // goes with this one: its own drop is after, for what is left.
                let owned: Vec<&str> = with_owned(from, id);
                let goes_along = |d: &str| {
                    from.objects.get(d).is_some_and(|c| c.kind == Some(Kind::Column) && c.deps.iter().any(|x| owned.contains(&x.as_str()) && from.objects.get(x).is_some_and(|p| p.kind == Some(Kind::Column))))
                        && held_by_another(d)
                        && !from.objects[d].owner.as_deref().is_some_and(|w| releases(w))
                };
                for dependent in reach.iter().filter(|d| goes_along(d) && !owners(from, d).contains(&id.as_str())) {
                    if let Some(j) = find(Op::Drop(dependent.to_string())) {
                        after[j].insert(k);
                    }
                }
                for dependent in reach.iter().filter(|d| !owners(from, d).contains(&id.as_str()) && **d != id.as_str()) {
                    if let Some(j) = drop_of(dependent).filter(|_| !goes_along(dependent)) {
                        if j != k {
                            after[k].insert(j);
                        }
                    }
                    // Or after the change that drops it itself (a column a table leaves with its type).
                    if let Some(j) = taken_by.get(*dependent).filter(|_| !to.objects.contains_key(*dependent)).and_then(|t| find(Op::Alter(t.clone()))).filter(|j| *j != k) {
                        after[k].insert(j);
                    }
                    if let Some(j) = find(Op::Unhook(dependent.to_string())) {
                        after[k].insert(j);
                    }
                    // A dependent renamed changes under its new name. A child's column this one's drop
                    // leaves (one it declares too) changes after, no longer held.
                    let now = renamed_as.get(*dependent).map(|n| n.to_string()).unwrap_or_else(|| dependent.to_string());
                    if let Some(j) = find(Op::Alter(now)) {
                        if goes_along(dependent) {
                            after[j].insert(k);
                        } else {
                            after[k].insert(j);
                        }
                    }
                }
            }
        }
    }

    // A rewrite of a relation after what holds a value of its row goes (or takes its default off),
    // and before what holds one comes back (or sets its default again). Before the rule below,
    // which then leaves a function made after such a rewrite alone.
    for (rel, steps) in rewrites(from, to, alterer, &alters, &creates, &renames, &converted, &remade, &taken_by) {
        for k in steps.into_iter().filter_map(|step| find(step)) {
            for h in from.objects.values().filter(|h| holds_row(h, &rel)) {
                // A column renamed takes its default off before its rename.
                let now = renamed_as.get(h.id.as_str()).copied().unwrap_or(h.id.as_str());
                let unhook = find(Op::Unhook(now.to_string()));
                if let Some((u, r)) = unhook.zip(find(Op::Alter(now.to_string()))).filter(|_| now != h.id) {
                    after[r].insert(u);
                }
                for j in [drop_of(&h.id), unhook].into_iter().flatten().filter(|j| *j != k) {
                    after[k].insert(j);
                }
            }
            for h in to.objects.values().filter(|h| holds_row(h, &rel)) {
                // A column made with its table, by the table's create. A column's own change waits
                // for nothing here where its default is set apart, which does.
                let made = find(Op::Create(h.id.clone())).or_else(|| h.owner.clone().and_then(|w| find(Op::Create(w))));
                let changed = find(Op::Alter(h.id.clone())).filter(|_| h.kind != Some(Kind::Column) || !deferred.contains(&h.id));
                for j in [made, changed, find(Op::Rehook(h.id.clone()))].into_iter().flatten().filter(|j| *j != k) {
                    after[j].insert(k);
                }
            }
        }
    }

    // What runs a function as it is made (a default or a generated column filling the rows, an
    // index, a check, a domain, a materialized view) waits for every function the plan makes: the
    // one it calls may call others, which no record names (a body the server keeps as text). Where
    // that function already waits on it, nothing is added.
    let made_function = |k: usize| matches!(&ops[k], Op::Create(id) | Op::Alter(id) if to.objects[id].kind == Some(Kind::Function));
    let functions: Vec<usize> = (0..ops.len()).filter(|k| made_function(*k)).collect();
    if functions.len() > 1 {
        let runs_one = |k: usize| -> bool {
            let (Op::Create(id) | Op::Alter(id)) = &ops[k] else { return false };
            let o = &to.objects[id];
            matches!(o.kind, Some(Kind::Column | Kind::Index | Kind::Constraint | Kind::Type | Kind::View)) && o.deps.iter().any(|d| to.objects.get(d).is_some_and(|f| f.kind == Some(Kind::Function)))
        };
        // Whether `from` already runs after `k`, through the edges so far.
        let waits_on = |after: &[BTreeSet<usize>], from: usize, k: usize| -> bool {
            let (mut stack, mut seen) = (vec![from], BTreeSet::new());
            while let Some(at) = stack.pop() {
                if at == k {
                    return true;
                }
                if seen.insert(at) {
                    stack.extend(after[at].iter().copied());
                }
            }
            false
        };
        for k in (0..ops.len()).filter(|k| runs_one(*k)) {
            for &f in &functions {
                if f != k && !waits_on(&after, f, k) {
                    after[k].insert(f);
                }
            }
        }
    }

    // Where the plan commits partway (an enum's labels added before what uses them), the change that
    // commits needs nothing but its type, which is there, and everything else runs after it: what
    // commits first is the labels alone, so a deploy or a push that stops after it has dropped
    // nothing, nor left an object to make again in a migration it never ran.
    let commits: BTreeSet<usize> = (0..ops.len()).filter(|k| matches!(&ops[*k], Op::Alter(id) if alters[id].iter().any(|s| s == COMMIT))).collect();
    for &k in &commits {
        after[k].clear();
        for other in (0..ops.len()).filter(|o| !commits.contains(o)) {
            after[other].insert(k);
        }
    }

    // Kahn's order, taking the ready op of the earliest kind (drops first, then changes, then
    // creates), so the plan reads in the order a person would write it.
    let rank = |op: &Op| -> (u8, i32, String) {
        match op {
            Op::Drop(id) => (0, -(from.objects[id].kind.map_or(0, |k| k as i32)), id.clone()),
            Op::Alter(id) => (1, to.objects[id].kind.map_or(0, |k| k as i32), id.clone()),
            Op::Create(id) => (1, to.objects[id].kind.map_or(0, |k| k as i32), id.clone()),
            Op::Unhook(id) => (0, -(Kind::Column as i32), id.clone()),
            Op::Rehook(id) => (1, Kind::ColumnSetting as i32, id.clone()),
        }
    };
    let mut done = vec![false; ops.len()];
    let mut order: Vec<usize> = Vec::new();
    while order.len() < ops.len() {
        let ready = (0..ops.len()).filter(|k| !done[*k] && after[*k].iter().all(|j| done[*j])).min_by_key(|k| rank(&ops[*k]));
        // A cycle: the op of the earliest kind goes first, and the shadow check says whether that held.
        let next = ready.unwrap_or_else(|| (0..ops.len()).filter(|k| !done[*k]).min_by_key(|k| rank(&ops[*k])).expect("an op left"));
        done[next] = true;
        order.push(next);
    }

    let mut plan = Plan::default();
    // A pair across families, where a rename could change the column's type in place.
    for (old_id, new_id) in &across {
        let (a, b) = (&from.objects[old_id], &to.objects[new_id]);
        if alterer.alter(a, b).is_some() {
            plan.pairs.push((old_id.clone(), last_written(new_id), (a.def.clone(), b.def.clone()), alterer.narrows(a, b)));
        }
    }
    // What a change in place drops with its rows.
    for id in alters.keys() {
        if let (Some(a), Some(b)) = (from.objects.get(id), to.objects.get(id)) {
            plan.losses.extend(alterer.loses(a, b));
        }
    }
    // A column kept, or renamed, whose type changes so that values are lost without failing.
    for (id, a) in from.objects.iter().filter(|(_, o)| o.kind == Some(Kind::Column)) {
        let to_id = renames.iter().find(|(_, (old, _))| old == id).map(|(new, _)| new).unwrap_or(id);
        if followers.contains(to_id) {
            continue;
        }
        let Some(b) = to.objects.get(to_id) else { continue };
        if a.def != b.def && !(drops.contains(id) && creates.contains(id)) {
            if let Some(why) = alterer.narrows(a, b) {
                plan.narrowings.push((id.clone(), why));
            }
        }
    }
    // What the order has written before each op, which a change written where it runs reads.
    let mut written = Written::default();
    for k in order {
        match &ops[k] {
            Op::Drop(id) => {
                let o = &from.objects[id];
                // A table or column dropped loses its rows, made again or not; a column whose table
                // goes is the table's loss.
                let in_lost_table = o.kind == Some(Kind::Column) && o.owner.as_ref().is_some_and(|t| drops.contains(t));
                // A foreign table's rows are its server's, and an external-content index's its
                // content table's, unless it is made again as a table that holds its own.
                let table = if o.kind == Some(Kind::Column) { o.owner.as_ref().and_then(|t| from.objects.get(t)) } else { Some(o) };
                let elsewhere = |t: &Object| t.extra.iter().any(|l| l == ROWS_ELSEWHERE);
                let foreign = table.is_some_and(|t| t.extra.iter().any(|l| l.starts_with("shape foreign")) || (elsewhere(t) && to.objects.get(&t.id).is_none_or(elsewhere)));
                // A generated column's values are its expression's, which loses nothing, and so
                // are those of a column held from one (a partition's).
                let marked = |c: &Object| c.extra.iter().any(|l| l == GENERATED);
                let generated = marked(o) || (o.kind == Some(Kind::Column) && o.deps.iter().any(|d| from.objects.get(d).is_some_and(|c| c.kind == Some(Kind::Column) && c.owner != o.owner && marked(c))));
                if matches!(o.kind, Some(Kind::Table | Kind::Column)) && !in_lost_table && !foreign && !generated {
                    plan.losses.push(id.clone());
                }
                plan.statements.extend(o.drop.clone());
            }
            Op::Alter(id) => {
                if let Some((old_id, _)) = renames.get(id).filter(|_| !followers.contains(id)) {
                    plan.renamed.push((old_id.clone(), id.clone()));
                }
                // A column's, which keeps its rows: an index renamed holds none, and is no guess.
                if let Some((old_id, _)) = renames.get(id).filter(|(old_id, _)| !stated.contains(old_id) && !followers.contains(id) && from.objects[old_id].kind == Some(Kind::Column)) {
                    // The guess is written down with what to write instead, should the two columns
                    // be two: the old one's drop and the new one's add.
                    let new_name = last_written(id);
                    let old_name = old_id.trim_start_matches("column ");
                    let instead: Vec<&String> = from.objects[old_id].drop.iter().chain(&to.objects[id].create).collect();
                    if instead.is_empty() {
                        plan.statements.push(format!("-- {old_name} is renamed {new_name}, keeping its rows. If they are two columns, drop the one and add the other instead."));
                    } else {
                        plan.statements.push(format!("-- {old_name} is renamed {new_name}, keeping its rows. If they are two columns, write instead:"));
                        plan.statements.extend(instead.iter().map(|s| format!("--   {};", s.trim_end())));
                    }
                    let (a, b) = (&from.objects[old_id].def, &to.objects[id].def);
                    plan.renames.push((old_id.clone(), new_name, (a != b).then(|| (a.clone(), b.clone()))));
                }
                let after = from.objects.get(id).zip(to.objects.get(id)).and_then(|(a, b)| alterer.alter_after(a, b, &written));
                plan.statements.extend(after.unwrap_or_else(|| alters[id].clone()));
            }
            Op::Create(id) => {
                let o = &to.objects[id];
                if let Some(caution) = &o.caution {
                    plan.statements.push(format!("-- {caution}"));
                }
                plan.statements.extend(o.create.iter().cloned());
            }
            Op::Unhook(id) => plan.statements.extend(hooks[id].0.iter().cloned()),
            Op::Rehook(id) => plan.statements.extend(hooks[id].1.iter().cloned()),
        }
        match &ops[k] {
            Op::Drop(id) => written.dropped.insert(id.clone()),
            Op::Alter(id) => written.altered.insert(id.clone()),
            Op::Create(id) => written.created.insert(id.clone()),
            Op::Unhook(_) | Op::Rehook(_) => false,
        };
    }
    alterer.finish(&mut plan.statements);
    plan
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NoAlter;
    impl Alterer for NoAlter {
        fn alter(&self, _: &Object, _: &Object) -> Option<Vec<String>> {
            None
        }
    }

    fn object(id: &str, kind: Kind, def: &str, deps: &[&str]) -> Object {
        Object {
            id: id.into(),
            kind: Some(kind),
            def: def.into(),
            create: vec![format!("create {id} {def}")],
            drop: vec![format!("drop {id}")],
            deps: deps.iter().map(|d| d.to_string()).collect(),
            ..Object::default()
        }
    }

    #[test]
    fn a_replaced_object_takes_its_dependents_with_it_in_order() {
        let mut a = Schema::default();
        a.add(object("t", Kind::Table, "1", &[]));
        a.add(object("v", Kind::View, "x", &["t"]));
        a.add(object("w", Kind::View, "y", &["v"]));
        let mut b = a.clone();
        b.add(object("t", Kind::Table, "2", &[]));
        let plan = plan(&a, &b, &NoAlter);
        assert_eq!(plan.statements, ["drop w", "drop v", "drop t", "create t 2", "create v x", "create w y"]);
    }

    #[test]
    fn creates_follow_dependencies_whatever_their_names() {
        let a = Schema::default();
        let mut b = Schema::default();
        b.add(object("a_view", Kind::View, "x", &["z_table"]));
        b.add(object("z_table", Kind::Table, "1", &["m_type"]));
        b.add(object("m_type", Kind::Type, "e", &[]));
        assert_eq!(plan(&a, &b, &NoAlter).statements, ["create m_type e", "create z_table 1", "create a_view x"]);
    }
}
