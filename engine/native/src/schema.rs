//! Structured database schema descriptor (`SchemaDescriptor`) for code generators: a shared
//! relational core (tables, views, columns with RTD `Type`, primary keys, unique constraints,
//! foreign keys, indexes, check constraints, named types) plus dialect-specific `extras`.
//!
//! Column types come from each dialect's analysis engine (`SELECT * FROM <table>`), so enums,
//! domains, validated CHECK bounds, JSON Schema CHECKs, arrays and SQLite non-STRICT affinity
//! unions match `reylo analyze` exactly without duplicating type-inference logic.

use reylo_engine_core::types::{DialectVersion, Type};
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite", feature = "sqlserver", feature = "clickhouse", test))]
use reylo_engine_core::types::Kind;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
#[cfg(any(feature = "mysql", feature = "sqlite", feature = "sqlserver"))]
use std::collections::BTreeMap;
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite", feature = "sqlserver", feature = "clickhouse"))]
use std::collections::HashMap;

fn is_false(b: &bool) -> bool {
    !*b
}

/// The tables Reylo Migrate and other migration tools keep, left out of `SchemaDescriptor` so that
/// generators see only the application's.
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite", feature = "sqlserver", feature = "clickhouse"))]
fn is_history_table(name: &str) -> bool {
    reylo_engine_core::history::is_history(name)
}

#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite", feature = "sqlserver", feature = "clickhouse"))]
fn unknown_type() -> Type {
    Type { kind: Kind::Unknown, label: None, comment: None, title: None }
}

/// The full database schema as a structured descriptor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SchemaDescriptor {
    pub dialect: DialectVersion,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_schema: Option<String>,
    pub tables: Vec<SchemaTable>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub types: Vec<SchemaNamedType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extras: Option<DialectExtras>,
}

/// A table, view, materialized view or foreign table in the database.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SchemaTable {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    pub name: String,
    pub kind: TableKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    pub columns: Vec<SchemaColumn>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary_key: Option<PrimaryKey>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unique: Vec<UniqueConstraint>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub foreign_keys: Vec<ForeignKey>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub indexes: Vec<Index>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<CheckConstraint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extras: Option<Map<String, Value>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TableKind {
    Table,
    View,
    MaterializedView,
    ForeignTable,
}

/// A column of a table or view, carrying Reylo's RTD `Type`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SchemaColumn {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: Type,
    #[serde(default, skip_serializing_if = "is_false")]
    pub nullable: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub has_default: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_sql: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generated: Option<GeneratedKind>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub readonly: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extras: Option<Map<String, Value>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GeneratedKind {
    IdentityAlways,
    IdentityByDefault,
    Stored,
    Virtual,
    AutoIncrement,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrimaryKey {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub columns: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UniqueConstraint {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub columns: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub nulls_not_distinct: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForeignKey {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub columns: Vec<String>,
    pub references: ForeignKeyTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_delete: Option<ForeignKeyAction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_update: Option<ForeignKeyAction>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub deferrable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForeignKeyTarget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    pub table: String,
    pub columns: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForeignKeyAction {
    NoAction,
    Restrict,
    Cascade,
    SetNull,
    SetDefault,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Index {
    pub name: String,
    pub columns: Vec<IndexColumn>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub unique: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(rename = "where", default, skip_serializing_if = "Option::is_none")]
    pub where_clause: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexColumn {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expression: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub desc: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nulls: Option<IndexNulls>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexNulls {
    First,
    Last,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckConstraint {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub expression: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub not_valid: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SchemaNamedType {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    pub name: String,
    pub kind: NamedTypeKind,
    #[serde(rename = "type")]
    pub ty: Type,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NamedTypeKind {
    Enum,
    Domain,
    Composite,
    Range,
}

/// Dialect-specific objects outside the shared relational core.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "dialect", rename_all = "snake_case")]
pub enum DialectExtras {
    Postgres {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        schemas: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        extensions: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        functions: Vec<SchemaFunction>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        policies: Vec<SchemaPolicy>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        triggers: Vec<SchemaTrigger>,
    },
    Mysql {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        charset: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        collation: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        routines: Vec<MysqlRoutine>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        triggers: Vec<SchemaTrigger>,
    },
    Sqlite {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        triggers: Vec<SchemaTrigger>,
    },
    Sqlserver {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        schemas: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        triggers: Vec<SchemaTrigger>,
    },
    Clickhouse {},
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaFunction {
    pub schema: String,
    pub name: String,
    pub definition: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaPolicy {
    pub schema: String,
    pub table: String,
    pub name: String,
    pub definition: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaTrigger {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    pub table: String,
    pub name: String,
    pub definition: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MysqlRoutine {
    pub name: String,
    pub kind: String,
    pub definition: String,
}

// ---------------------------------------------------------------------------------------------
// Row value helpers.

#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite", feature = "sqlserver", feature = "clickhouse"))]
fn text(row: &[Value], i: usize) -> Option<String> {
    match row.get(i)? {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        other => Some(other.to_string()),
    }
}

#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite", feature = "sqlserver", feature = "clickhouse"))]
fn text_nonempty(row: &[Value], i: usize) -> Option<String> {
    text(row, i).filter(|s| !s.is_empty())
}

#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite", feature = "sqlserver"))]
fn flag(row: &[Value], i: usize) -> bool {
    match row.get(i) {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        Some(Value::String(s)) => matches!(s.to_ascii_lowercase().as_str(), "t" | "true" | "1" | "yes"),
        _ => false,
    }
}

#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite", feature = "sqlserver"))]
fn int(row: &[Value], i: usize) -> i64 {
    match row.get(i) {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(Value::String(s)) => s.parse().unwrap_or(0),
        _ => 0,
    }
}

#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite", feature = "sqlserver"))]
fn fk_action_str(raw: &str) -> Option<ForeignKeyAction> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "NO ACTION" | "NO_ACTION" | "A" => Some(ForeignKeyAction::NoAction),
        "RESTRICT" | "R" => Some(ForeignKeyAction::Restrict),
        "CASCADE" | "C" => Some(ForeignKeyAction::Cascade),
        "SET NULL" | "SET_NULL" | "N" => Some(ForeignKeyAction::SetNull),
        "SET DEFAULT" | "SET_DEFAULT" | "D" => Some(ForeignKeyAction::SetDefault),
        _ => None,
    }
}

#[cfg(any(feature = "postgres", feature = "sqlite"))]
fn quote_double(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

#[cfg(any(feature = "mysql", feature = "clickhouse"))]
fn quote_backtick(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

#[cfg(feature = "sqlserver")]
fn quote_bracket(name: &str) -> String {
    format!("[{}]", name.replace(']', "]]"))
}

/// Inserts `key` = `val` into `extras` when `val` is Some and non-empty.
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite", feature = "sqlserver", feature = "clickhouse"))]
fn put_str(map: &mut Map<String, Value>, key: &str, val: Option<String>) {
    if let Some(v) = val.filter(|s| !s.is_empty()) {
        map.insert(key.into(), Value::String(v));
    }
}

#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite", feature = "sqlserver", feature = "clickhouse"))]
fn non_empty_map(map: Map<String, Value>) -> Option<Map<String, Value>> {
    (!map.is_empty()).then_some(map)
}

#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite", feature = "sqlserver", feature = "clickhouse"))]
fn is_connection_failure(err: &crate::Failure) -> bool {
    matches!(err, crate::Failure::Unreachable(_) | crate::Failure::Refused(_) | crate::Failure::NotMysql(_) | crate::Failure::Locked(_))
}

#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite", feature = "sqlserver"))]
fn optional_rows(res: Result<Vec<Vec<Value>>, crate::Failure>) -> Result<Vec<Vec<Value>>, crate::Failure> {
    match res {
        Ok(rows) => Ok(rows),
        Err(err) if is_connection_failure(&err) => Err(err),
        Err(_) => Ok(Vec::new()),
    }
}

#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite", feature = "sqlserver", feature = "clickhouse"))]
fn analyzed_columns(res: Result<crate::Analysis, crate::Failure>) -> Result<HashMap<String, (Type, bool, Option<String>)>, crate::Failure> {
    match res {
        Ok(a) if a.diagnostics.is_empty() => Ok(a.columns.into_iter().map(|c| (c.name, (c.ty, c.nullable, c.comment))).collect()),
        Ok(_) => Ok(HashMap::new()),
        Err(err) if is_connection_failure(&err) => Err(err),
        Err(_) => Ok(HashMap::new()),
    }
}

/// Strips Postgres's `CHECK (...)` wrapper plus trailing `NO INHERIT` / `NOT VALID` modifiers.
#[cfg(any(feature = "postgres", test))]
fn strip_pg_check_def(def: &str) -> String {
    let mut s = def.trim();
    loop {
        if let Some(rest) = s.strip_suffix(" NOT VALID") {
            s = rest;
        } else if let Some(rest) = s.strip_suffix(" NO INHERIT") {
            s = rest;
        } else {
            break;
        }
    }
    s.strip_prefix("CHECK (").and_then(|inner| inner.strip_suffix(')')).unwrap_or(def).to_string()
}

/// Token yielded by [`sqlite_scan_tokens`]: skips comments and single-quoted string literals so
/// DDL inspection never matches inside comments or strings.
#[cfg(any(feature = "sqlite", test))]
enum SqliteTok {
    /// Unquoted keyword or identifier.
    Word { upper: String, raw: String, end: usize, depth: usize },
    /// Quoted identifier (`"..."`, `` `...` ``, `[...]`) with its unescaped name.
    QuotedIdent { name: String, depth: usize },
    /// Delimiter (`(`, `)`, `,`).
    Punct { ch: u8, start: usize, depth: usize },
}

#[cfg(any(feature = "sqlite", test))]
fn sqlite_scan_tokens(sql: &str) -> Vec<SqliteTok> {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut depth = 0usize;
    let mut tokens = Vec::new();
    while i < len {
        match bytes[i] {
            b'-' if i + 1 < len && bytes[i + 1] == b'-' => {
                i += 2;
                while i < len && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if i + 1 < len && bytes[i + 1] == b'*' => {
                i += 2;
                while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(len);
            }
            b'\'' => {
                i += 1;
                while i < len {
                    if bytes[i] == b'\'' {
                        if i + 1 < len && bytes[i + 1] == b'\'' {
                            i += 2;
                        } else {
                            i += 1;
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
            }
            b'"' | b'`' => {
                let q = bytes[i];
                i += 1;
                let start = i;
                while i < len {
                    if bytes[i] == q {
                        if i + 1 < len && bytes[i + 1] == q {
                            i += 2;
                        } else {
                            let raw = &sql[start..i];
                            let qstr = if q == b'"' { "\"" } else { "`" };
                            let doubled = if q == b'"' { "\"\"" } else { "``" };
                            tokens.push(SqliteTok::QuotedIdent { name: raw.replace(doubled, qstr), depth });
                            i += 1;
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
            }
            b'[' => {
                i += 1;
                let start = i;
                while i < len && bytes[i] != b']' {
                    i += 1;
                }
                if i < len {
                    tokens.push(SqliteTok::QuotedIdent { name: sql[start..i].to_string(), depth });
                    i += 1;
                }
            }
            b'(' => {
                tokens.push(SqliteTok::Punct { ch: b'(', start: i, depth });
                depth += 1;
                i += 1;
            }
            b')' => {
                depth = depth.saturating_sub(1);
                tokens.push(SqliteTok::Punct { ch: b')', start: i, depth });
                i += 1;
            }
            b',' => {
                tokens.push(SqliteTok::Punct { ch: b',', start: i, depth });
                i += 1;
            }
            b if b.is_ascii_alphabetic() || b == b'_' => {
                let start = i;
                while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'$') {
                    i += 1;
                }
                let raw = sql[start..i].to_string();
                tokens.push(SqliteTok::Word { upper: raw.to_ascii_uppercase(), raw, end: i, depth });
            }
            _ => {
                i += 1;
            }
        }
    }
    tokens
}

#[cfg(any(feature = "sqlite", test))]
fn is_sqlite_word(tok: &SqliteTok, depth: usize, word: &str) -> bool {
    matches!(tok, SqliteTok::Word { upper, depth: d, .. } if *d == depth && upper == word)
}

/// True when `CREATE TABLE` DDL declares `PRIMARY KEY ... AUTOINCREMENT` as SQL keywords
/// (ignoring comments, string literals, and quoted column names).
#[cfg(any(feature = "sqlite", test))]
fn sqlite_has_autoincrement(create_sql: &str) -> bool {
    let tokens = sqlite_scan_tokens(create_sql);
    let mut i = 0;
    while i + 1 < tokens.len() {
        if is_sqlite_word(&tokens[i], 1, "PRIMARY") && is_sqlite_word(&tokens[i + 1], 1, "KEY") {
            let mut j = i + 2;
            if j < tokens.len() && (is_sqlite_word(&tokens[j], 1, "ASC") || is_sqlite_word(&tokens[j], 1, "DESC")) {
                j += 1;
            }
            if j + 2 < tokens.len() && is_sqlite_word(&tokens[j], 1, "ON") && is_sqlite_word(&tokens[j + 1], 1, "CONFLICT") {
                j += 3;
            }
            if j < tokens.len() && is_sqlite_word(&tokens[j], 1, "AUTOINCREMENT") {
                return true;
            }
            if j < tokens.len() && matches!(tokens[j], SqliteTok::Punct { ch: b'(', depth: 1, .. }) {
                // Table-level constraint: PRIMARY KEY (col [ASC|DESC] AUTOINCREMENT)
                let mut k = j + 1;
                while k < tokens.len() {
                    if matches!(tokens[k], SqliteTok::Punct { ch: b')', depth: 1, .. }) {
                        break;
                    }
                    if is_sqlite_word(&tokens[k], 2, "AUTOINCREMENT") {
                        return true;
                    }
                    k += 1;
                }
            }
        }
        i += 1;
    }
    false
}

/// Extracts column-level and table-level `CHECK (...)` constraints from SQLite `CREATE TABLE` DDL.
#[cfg(any(feature = "sqlite", test))]
fn sqlite_extract_checks(create_sql: &str) -> Vec<CheckConstraint> {
    let tokens = sqlite_scan_tokens(create_sql);
    let mut checks = Vec::new();
    let mut i = 0;
    while i + 1 < tokens.len() {
        if is_sqlite_word(&tokens[i], 1, "CHECK") {
            if let SqliteTok::Punct { ch: b'(', start: open_pos, depth: 1 } = tokens[i + 1] {
                let name = if i >= 2 && is_sqlite_word(&tokens[i - 2], 1, "CONSTRAINT") {
                    match &tokens[i - 1] {
                        SqliteTok::Word { raw, depth: 1, .. } => Some(raw.clone()),
                        SqliteTok::QuotedIdent { name, depth: 1 } => Some(name.clone()),
                        _ => None,
                    }
                } else {
                    None
                };
                let mut j = i + 2;
                while j < tokens.len() {
                    if let SqliteTok::Punct { ch: b')', start: close_pos, depth: 1 } = tokens[j] {
                        let expression = create_sql[open_pos + 1..close_pos].trim().to_string();
                        if !expression.is_empty() {
                            checks.push(CheckConstraint { name, expression, not_valid: false });
                        }
                        i = j;
                        break;
                    }
                    j += 1;
                }
            }
        }
        i += 1;
    }
    checks
}

/// Extracts the top-level `WHERE` predicate of a SQLite `CREATE INDEX` statement.
#[cfg(any(feature = "sqlite", test))]
fn sqlite_index_where(create_sql: &str) -> Option<String> {
    let tokens = sqlite_scan_tokens(create_sql);
    let end = tokens.into_iter().find_map(|tok| match tok {
        SqliteTok::Word { upper, end, depth: 0, .. } if upper == "WHERE" => Some(end),
        _ => None,
    })?;
    let pred = create_sql[end..].trim();
    (!pred.is_empty()).then(|| pred.to_string())
}

// ---------------------------------------------------------------------------------------------
// Postgres.

#[cfg(feature = "postgres")]
pub async fn read_postgres(session: &mut crate::postgres::Session) -> Result<SchemaDescriptor, crate::Failure> {
    let default_schema = session.query("select current_schema()::text").await?.into_iter().next().and_then(|r| text_nonempty(&r, 0));
    let version_num: i64 = session.query("select current_setting('server_version_num')::int4").await?.into_iter().next().map(|r| int(&r, 0)).unwrap_or(0);

    // User schemas (excluding pg_* and information_schema and known migration tool schemas).
    let schema_rows = session
        .query(
            "select nspname::text from pg_catalog.pg_namespace \
             where nspname not like 'pg!_%' escape '!' and nspname <> 'information_schema' \
             and nspname not in ('drizzle', 'atlas_schema_revisions') \
             order by nspname",
        )
        .await?;
    let schemas: Vec<String> = schema_rows.into_iter().filter_map(|r| text_nonempty(&r, 0)).collect();

    // Tables, views, materialized views and foreign tables (excluding extension-owned objects).
    let table_rows = session
        .query(
            "select c.oid::int8, n.nspname::text, c.relname::text, c.relkind::text, \
             pg_catalog.obj_description(c.oid, 'pg_class'), c.relrowsecurity, \
             (select pn.nspname::text || '.' || pc.relname::text from pg_catalog.pg_inherits inh \
              join pg_catalog.pg_class pc on pc.oid = inh.inhparent \
              join pg_catalog.pg_namespace pn on pn.oid = pc.relnamespace \
              where inh.inhrelid = c.oid and c.relispartition limit 1) \
             from pg_catalog.pg_class c \
             join pg_catalog.pg_namespace n on n.oid = c.relnamespace \
             where c.relkind in ('r', 'p', 'v', 'm', 'f') \
             and n.nspname not like 'pg!_%' escape '!' and n.nspname <> 'information_schema' \
             and n.nspname not in ('drizzle', 'atlas_schema_revisions') \
             and not exists (select 1 from pg_catalog.pg_depend d where d.classid = 'pg_catalog.pg_class'::regclass and d.objid = c.oid and d.deptype = 'e') \
             order by n.nspname, c.relname",
        )
        .await?;

    struct PgTableMeta {
        oid: i64,
        schema: String,
        name: String,
        kind: TableKind,
        comment: Option<String>,
        rls: bool,
        partition_of: Option<String>,
    }

    let mut table_metas = Vec::new();
    for r in table_rows {
        let name = text(&r, 2).unwrap_or_default();
        if is_history_table(&name) {
            continue;
        }
        let kind = match text(&r, 3).as_deref() {
            Some("v") => TableKind::View,
            Some("m") => TableKind::MaterializedView,
            Some("f") => TableKind::ForeignTable,
            _ => TableKind::Table,
        };
        table_metas.push(PgTableMeta {
            oid: int(&r, 0),
            schema: text(&r, 1).unwrap_or_default(),
            name,
            kind,
            comment: text_nonempty(&r, 4),
            rls: flag(&r, 5),
            partition_of: text_nonempty(&r, 6),
        });
    }

    // Columns for all user tables/views.
    let col_rows = session
        .query(
            "select a.attrelid::int8, a.attnum::int4, a.attname::text, a.attnotnull, \
             pg_catalog.pg_get_expr(d.adbin, d.adrelid), a.attidentity::text, a.attgenerated::text, \
             pg_catalog.col_description(a.attrelid, a.attnum), \
             pg_catalog.format_type(a.atttypid, a.atttypmod), \
             case when a.attcollation <> 0 and a.attcollation <> t.typcollation then coll.collname::text else null end \
             from pg_catalog.pg_attribute a \
             join pg_catalog.pg_class c on c.oid = a.attrelid \
             join pg_catalog.pg_namespace n on n.oid = c.relnamespace \
             join pg_catalog.pg_type t on t.oid = a.atttypid \
             left join pg_catalog.pg_attrdef d on d.adrelid = a.attrelid and d.adnum = a.attnum \
             left join pg_catalog.pg_collation coll on coll.oid = a.attcollation \
             where a.attnum > 0 and not a.attisdropped \
             and c.relkind in ('r', 'p', 'v', 'm', 'f') \
             and n.nspname not like 'pg!_%' escape '!' and n.nspname <> 'information_schema' \
             order by a.attrelid, a.attnum",
        )
        .await?;

    struct PgColRow {
        name: String,
        notnull: bool,
        default_expr: Option<String>,
        identity: String,
        generated: String,
        comment: Option<String>,
        declared_type: Option<String>,
        collation: Option<String>,
    }

    let mut cols_by_rel: HashMap<i64, Vec<PgColRow>> = HashMap::new();
    let mut col_name_by_attnum: HashMap<(i64, i64), String> = HashMap::new();
    for r in col_rows {
        let relid = int(&r, 0);
        let attnum = int(&r, 1);
        let name = text(&r, 2).unwrap_or_default();
        col_name_by_attnum.insert((relid, attnum), name.clone());
        cols_by_rel.entry(relid).or_default().push(PgColRow {
            name,
            notnull: flag(&r, 3),
            default_expr: text_nonempty(&r, 4),
            identity: text(&r, 5).unwrap_or_default(),
            generated: text(&r, 6).unwrap_or_default(),
            comment: text_nonempty(&r, 7),
            declared_type: text_nonempty(&r, 8),
            collation: text_nonempty(&r, 9),
        });
    }

    // Constraints (PK, UNIQUE, FK, CHECK).
    let nnd_col = if version_num >= 150000 { "coalesce(ix.indnullsnotdistinct, false)" } else { "false" };
    let con_rows = session
        .query(&format!(
            "select con.conrelid::int8, con.conname::text, con.contype::text, \
             coalesce(array_to_json(con.conkey)::text, '[]'), \
             con.confrelid::int8, rn.nspname::text, rc.relname::text, \
             coalesce(array_to_json(con.confkey)::text, '[]'), \
             con.confdeltype::text, con.confupdtype::text, con.condeferrable, \
             con.convalidated, pg_catalog.pg_get_constraintdef(con.oid), {nnd_col} \
             from pg_catalog.pg_constraint con \
             join pg_catalog.pg_class c on c.oid = con.conrelid \
             join pg_catalog.pg_namespace n on n.oid = c.relnamespace \
             left join pg_catalog.pg_class rc on rc.oid = con.confrelid \
             left join pg_catalog.pg_namespace rn on rn.oid = rc.relnamespace \
             left join pg_catalog.pg_index ix on ix.indexrelid = con.conindid \
             where con.contype in ('p', 'u', 'f', 'c') \
             and n.nspname not like 'pg!_%' escape '!' and n.nspname <> 'information_schema' \
             order by con.conrelid, con.conname"
        ))
        .await?;

    let mut pks: HashMap<i64, PrimaryKey> = HashMap::new();
    let mut uniques: HashMap<i64, Vec<UniqueConstraint>> = HashMap::new();
    let mut fks: HashMap<i64, Vec<ForeignKey>> = HashMap::new();
    let mut checks: HashMap<i64, Vec<CheckConstraint>> = HashMap::new();
    for r in con_rows {
        let relid = int(&r, 0);
        let name = text_nonempty(&r, 1);
        let contype = text(&r, 2).unwrap_or_default();
        let key_nums: Vec<i64> = text(&r, 3).and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        let columns: Vec<String> = key_nums.iter().filter_map(|&k| col_name_by_attnum.get(&(relid, k)).cloned()).collect();
        match contype.as_str() {
            "p" => {
                pks.insert(relid, PrimaryKey { name, columns });
            }
            "u" => {
                uniques.entry(relid).or_default().push(UniqueConstraint { name, columns, nulls_not_distinct: flag(&r, 13) });
            }
            "f" => {
                let ref_relid = int(&r, 4);
                let ref_nums: Vec<i64> = text(&r, 7).and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
                let ref_cols: Vec<String> = ref_nums.iter().filter_map(|&k| col_name_by_attnum.get(&(ref_relid, k)).cloned()).collect();
                fks.entry(relid).or_default().push(ForeignKey {
                    name,
                    columns,
                    references: ForeignKeyTarget {
                        schema: text_nonempty(&r, 5),
                        table: text(&r, 6).unwrap_or_default(),
                        columns: ref_cols,
                    },
                    on_delete: text(&r, 8).and_then(|s| fk_action_str(&s)),
                    on_update: text(&r, 9).and_then(|s| fk_action_str(&s)),
                    deferrable: flag(&r, 10),
                });
            }
            "c" => {
                let def = text(&r, 12).unwrap_or_default();
                let expression = strip_pg_check_def(&def);
                checks.entry(relid).or_default().push(CheckConstraint { name, expression, not_valid: !flag(&r, 11) });
            }
            _ => {}
        }
    }

    // Indexes.
    let idx_rows = session
        .query(
            "select ix.indrelid::int8, i.relname::text, ix.indisunique, am.amname::text, \
             pg_catalog.pg_get_expr(ix.indpred, ix.indrelid), \
             ix.indnkeyatts::int4, coalesce(array_to_json(ix.indkey::int2[])::text, '[]'), \
             coalesce(array_to_json(ix.indoption::int2[])::text, '[]'), \
             coalesce((select array_to_json(array_agg(pg_catalog.pg_get_indexdef(ix.indexrelid, k, true) order by k))::text \
                       from pg_catalog.generate_series(1, ix.indnkeyatts) k), '[]') \
             from pg_catalog.pg_index ix \
             join pg_catalog.pg_class i on i.oid = ix.indexrelid \
             join pg_catalog.pg_class c on c.oid = ix.indrelid \
             join pg_catalog.pg_namespace n on n.oid = c.relnamespace \
             join pg_catalog.pg_am am on am.oid = i.relam \
             where ix.indisvalid and n.nspname not like 'pg!_%' escape '!' and n.nspname <> 'information_schema' \
             order by ix.indrelid, i.relname",
        )
        .await?;

    let mut indexes: HashMap<i64, Vec<Index>> = HashMap::new();
    for r in idx_rows {
        let relid = int(&r, 0);
        let name = text(&r, 1).unwrap_or_default();
        let unique = flag(&r, 2);
        let method = text_nonempty(&r, 3);
        let where_clause = text_nonempty(&r, 4);
        let nkeys = int(&r, 5).max(0) as usize;
        let keys: Vec<i64> = text(&r, 6).and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        let opts: Vec<i64> = text(&r, 7).and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        let exprs: Vec<String> = text(&r, 8).and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        let mut idx_cols = Vec::with_capacity(nkeys);
        for k in 0..nkeys {
            let attnum = keys.get(k).copied().unwrap_or(0);
            let opt = opts.get(k).copied().unwrap_or(0);
            // pg_index.indoption bit 0 = INDOPTION_DESC (1), bit 1 = INDOPTION_NULLS_FIRST (2).
            let desc = (opt & 1) != 0;
            let nulls_first = (opt & 2) != 0;
            let nulls = if desc {
                (!nulls_first).then_some(IndexNulls::Last)
            } else {
                nulls_first.then_some(IndexNulls::First)
            };
            let (col_name, expression) = if attnum > 0 {
                (col_name_by_attnum.get(&(relid, attnum)).cloned(), None)
            } else {
                (None, exprs.get(k).cloned())
            };
            idx_cols.push(IndexColumn { name: col_name, expression, desc, nulls });
        }
        indexes.entry(relid).or_default().push(Index { name, columns: idx_cols, unique, method, where_clause });
    }

    // Assemble tables, using the Postgres analysis engine (`SELECT * FROM schema.table`) for RTD column types.
    let mut tables = Vec::with_capacity(table_metas.len());
    for meta in table_metas {
        let qualified = format!("{}.{}", quote_double(&meta.schema), quote_double(&meta.name));
        let analyzed = analyzed_columns(session.analyze(&format!("select * from {qualified}")).await)?;
        let mut columns = Vec::new();
        for c in cols_by_rel.remove(&meta.oid).unwrap_or_default() {
            let (ty, nullable, comment) = analyzed.get(&c.name).cloned().unwrap_or_else(|| (unknown_type(), !c.notnull, c.comment.clone()));
            let generated = match (c.identity.as_str(), c.generated.as_str()) {
                ("a", _) => Some(GeneratedKind::IdentityAlways),
                ("d", _) => Some(GeneratedKind::IdentityByDefault),
                (_, "s") => Some(GeneratedKind::Stored),
                (_, "v") => Some(GeneratedKind::Virtual),
                _ => None,
            };
            let is_generated_expr = !c.generated.is_empty();
            let default_sql = if is_generated_expr { None } else { c.default_expr.clone() };
            let has_default = default_sql.is_some() || generated.is_some();
            let readonly = matches!(generated, Some(GeneratedKind::IdentityAlways | GeneratedKind::Stored | GeneratedKind::Virtual)) || meta.kind == TableKind::MaterializedView;
            let mut col_extras = Map::new();
            put_str(&mut col_extras, "declared_type", c.declared_type);
            put_str(&mut col_extras, "collation", c.collation);
            if is_generated_expr {
                put_str(&mut col_extras, "generated_expression", c.default_expr);
            }
            columns.push(SchemaColumn {
                name: c.name,
                ty,
                nullable,
                has_default,
                default_sql,
                generated,
                readonly,
                comment: comment.or(c.comment),
                extras: non_empty_map(col_extras),
            });
        }
        let mut table_extras = Map::new();
        if meta.rls {
            table_extras.insert("rls".into(), Value::Bool(true));
        }
        put_str(&mut table_extras, "partition_of", meta.partition_of);
        tables.push(SchemaTable {
            schema: Some(meta.schema),
            name: meta.name,
            kind: meta.kind,
            comment: meta.comment,
            columns,
            primary_key: pks.remove(&meta.oid),
            unique: uniques.remove(&meta.oid).unwrap_or_default(),
            foreign_keys: fks.remove(&meta.oid).unwrap_or_default(),
            indexes: indexes.remove(&meta.oid).unwrap_or_default(),
            checks: checks.remove(&meta.oid).unwrap_or_default(),
            extras: non_empty_map(table_extras),
        });
    }

    // Named user-defined types: enums, domains, composite types, ranges.
    let type_rows = session
        .query(
            "select n.nspname::text, t.typname::text, t.typtype::text, pg_catalog.obj_description(t.oid, 'pg_type') \
             from pg_catalog.pg_type t \
             join pg_catalog.pg_namespace n on n.oid = t.typnamespace \
             left join pg_catalog.pg_class c on c.oid = t.typrelid \
             where n.nspname not like 'pg!_%' escape '!' and n.nspname <> 'information_schema' \
             and n.nspname not in ('drizzle', 'atlas_schema_revisions') \
             and (t.typtype in ('e', 'd', 'r') or (t.typtype = 'c' and c.relkind = 'c')) \
             and not exists (select 1 from pg_catalog.pg_depend d where d.classid = 'pg_catalog.pg_type'::regclass and d.objid = t.oid and d.deptype = 'e') \
             order by n.nspname, t.typname",
        )
        .await?;
    let mut types = Vec::new();
    for r in type_rows {
        let schema = text(&r, 0).unwrap_or_default();
        let name = text(&r, 1).unwrap_or_default();
        let kind = match text(&r, 2).as_deref() {
            Some("e") => NamedTypeKind::Enum,
            Some("d") => NamedTypeKind::Domain,
            Some("c") => NamedTypeKind::Composite,
            Some("r") => NamedTypeKind::Range,
            _ => continue,
        };
        let comment = text_nonempty(&r, 3);
        let qualified = format!("{}.{}", quote_double(&schema), quote_double(&name));
        let ty = analyzed_columns(session.analyze(&format!("select null::{qualified} as v")).await)?
            .into_values()
            .next()
            .map(|(ty, _, _)| ty)
            .unwrap_or_else(unknown_type);
        types.push(SchemaNamedType { schema: Some(schema), name, kind, ty, comment });
    }

    // Dialect extras: extensions, functions, RLS policies, triggers.
    let ext_rows = session.query("select extname::text from pg_catalog.pg_extension where extname <> 'plpgsql' order by extname").await?;
    let extensions: Vec<String> = ext_rows.into_iter().filter_map(|r| text_nonempty(&r, 0)).collect();

    let fn_rows = optional_rows(
        session
            .query(
                "select n.nspname::text, p.proname::text, pg_catalog.pg_get_functiondef(p.oid) \
                 from pg_catalog.pg_proc p \
                 join pg_catalog.pg_namespace n on n.oid = p.pronamespace \
                 where n.nspname not like 'pg!_%' escape '!' and n.nspname <> 'information_schema' \
                 and n.nspname not in ('drizzle', 'atlas_schema_revisions') \
                 and p.prokind in ('f', 'p') \
                 and not exists (select 1 from pg_catalog.pg_depend d where d.classid = 'pg_catalog.pg_proc'::regclass and d.objid = p.oid and d.deptype in ('e', 'i')) \
                 order by n.nspname, p.proname, p.oid",
            )
            .await,
    )?;
    let functions: Vec<SchemaFunction> = fn_rows
        .into_iter()
        .filter_map(|r| Some(SchemaFunction { schema: text(&r, 0)?, name: text(&r, 1)?, definition: text(&r, 2)? }))
        .collect();

    let pol_rows = optional_rows(
        session
            .query(
                "select n.nspname::text, c.relname::text, pol.polname::text, \
                 concat_ws(' ', \
                   case when pol.polpermissive then 'permissive' else 'restrictive' end, \
                   case pol.polcmd when 'r' then 'for select' when 'a' then 'for insert' when 'w' then 'for update' when 'd' then 'for delete' else 'for all' end, \
                   case when pol.polqual is not null then 'using (' || pg_catalog.pg_get_expr(pol.polqual, pol.polrelid) || ')' end, \
                   case when pol.polwithcheck is not null then 'with check (' || pg_catalog.pg_get_expr(pol.polwithcheck, pol.polrelid) || ')' end) \
                 from pg_catalog.pg_policy pol \
                 join pg_catalog.pg_class c on c.oid = pol.polrelid \
                 join pg_catalog.pg_namespace n on n.oid = c.relnamespace \
                 where n.nspname not like 'pg!_%' escape '!' and n.nspname <> 'information_schema' \
                 and n.nspname not in ('drizzle', 'atlas_schema_revisions') \
                 and not exists (select 1 from pg_catalog.pg_depend d where d.classid = 'pg_catalog.pg_class'::regclass and d.objid = c.oid and d.deptype = 'e') \
                 order by n.nspname, c.relname, pol.polname",
            )
            .await,
    )?;
    let policies: Vec<SchemaPolicy> = pol_rows
        .into_iter()
        .filter_map(|r| {
            let table = text(&r, 1)?;
            if is_history_table(&table) {
                return None;
            }
            Some(SchemaPolicy { schema: text(&r, 0)?, table, name: text(&r, 2)?, definition: text(&r, 3)? })
        })
        .collect();

    let trig_rows = optional_rows(
        session
            .query(
                "select n.nspname::text, c.relname::text, t.tgname::text, pg_catalog.pg_get_triggerdef(t.oid) \
                 from pg_catalog.pg_trigger t \
                 join pg_catalog.pg_class c on c.oid = t.tgrelid \
                 join pg_catalog.pg_namespace n on n.oid = c.relnamespace \
                 where not t.tgisinternal and n.nspname not like 'pg!_%' escape '!' and n.nspname <> 'information_schema' \
                 and n.nspname not in ('drizzle', 'atlas_schema_revisions') \
                 and not exists (select 1 from pg_catalog.pg_depend d where d.classid = 'pg_catalog.pg_class'::regclass and d.objid = c.oid and d.deptype = 'e') \
                 and not exists (select 1 from pg_catalog.pg_depend d where d.classid = 'pg_catalog.pg_trigger'::regclass and d.objid = t.oid and d.deptype = 'e') \
                 order by n.nspname, c.relname, t.tgname",
            )
            .await,
    )?;
    let triggers: Vec<SchemaTrigger> = trig_rows
        .into_iter()
        .filter_map(|r| {
            let table = text(&r, 1)?;
            if is_history_table(&table) {
                return None;
            }
            Some(SchemaTrigger { schema: Some(text(&r, 0)?), table, name: text(&r, 2)?, definition: text(&r, 3)? })
        })
        .collect();

    Ok(SchemaDescriptor {
        dialect: DialectVersion { name: "postgres".into(), version: session.version.clone() },
        default_schema,
        tables,
        types,
        extras: Some(DialectExtras::Postgres { schemas, extensions, functions, policies, triggers }),
    })
}

// ---------------------------------------------------------------------------------------------
// MySQL.

#[cfg(feature = "mysql")]
pub async fn read_mysql(session: &mut crate::mysql::Session) -> Result<SchemaDescriptor, crate::Failure> {
    let db_info = session
        .query("select database(), @@character_set_database, @@collation_database")
        .await?
        .into_iter()
        .next()
        .unwrap_or_default();
    let default_schema = text_nonempty(&db_info, 0);
    let charset = text_nonempty(&db_info, 1);
    let collation = text_nonempty(&db_info, 2);

    let table_rows = session
        .query(
            "select table_name, table_type, table_comment, engine, table_collation \
             from information_schema.tables \
             where table_schema = database() and table_type in ('BASE TABLE', 'VIEW') \
             order by table_name",
        )
        .await?;

    let col_rows = session
        .query(
            "select table_name, column_name, is_nullable, column_default, extra, \
             generation_expression, column_comment, column_type, collation_name \
             from information_schema.columns \
             where table_schema = database() \
             order by table_name, ordinal_position",
        )
        .await?;

    struct MyColRow {
        name: String,
        nullable: bool,
        default_sql: Option<String>,
        extra: String,
        gen_expr: Option<String>,
        comment: Option<String>,
        column_type: Option<String>,
        collation: Option<String>,
    }

    let mut cols_by_table: HashMap<String, Vec<MyColRow>> = HashMap::new();
    for r in col_rows {
        let tname = text(&r, 0).unwrap_or_default();
        cols_by_table.entry(tname).or_default().push(MyColRow {
            name: text(&r, 1).unwrap_or_default(),
            nullable: text(&r, 2).as_deref().is_some_and(|s| s.eq_ignore_ascii_case("YES")),
            default_sql: text(&r, 3),
            extra: text(&r, 4).unwrap_or_default(),
            gen_expr: text_nonempty(&r, 5),
            comment: text_nonempty(&r, 6),
            column_type: text_nonempty(&r, 7),
            collation: text_nonempty(&r, 8),
        });
    }

    // Indexes, PKs and UNIQUE constraints from information_schema.statistics.
    let stat_rows = session
        .query(
            "select table_name, index_name, non_unique, seq_in_index, column_name, expression, collation, index_type \
             from information_schema.statistics \
             where table_schema = database() \
             order by table_name, index_name, seq_in_index",
        )
        .await?;

    let mut stats_grouped: BTreeMap<(String, String), (bool, Option<String>, Vec<IndexColumn>)> = BTreeMap::new();
    for r in stat_rows {
        let tname = text(&r, 0).unwrap_or_default();
        let iname = text(&r, 1).unwrap_or_default();
        let unique = int(&r, 2) == 0;
        let col_name = text_nonempty(&r, 4);
        let expression = text_nonempty(&r, 5);
        let desc = text(&r, 6).as_deref() == Some("D");
        let method = text_nonempty(&r, 7).map(|m| m.to_ascii_lowercase());
        let entry = stats_grouped.entry((tname, iname)).or_insert_with(|| (unique, method, Vec::new()));
        entry.2.push(IndexColumn { name: col_name, expression, desc, nulls: None });
    }

    let mut pks: HashMap<String, PrimaryKey> = HashMap::new();
    let mut uniques: HashMap<String, Vec<UniqueConstraint>> = HashMap::new();
    let mut indexes: HashMap<String, Vec<Index>> = HashMap::new();
    for ((tname, iname), (unique, method, cols)) in stats_grouped {
        if iname == "PRIMARY" {
            pks.insert(tname.clone(), PrimaryKey { name: Some(iname.clone()), columns: cols.iter().filter_map(|c| c.name.clone()).collect() });
        } else if unique && cols.iter().all(|c| c.name.is_some()) {
            uniques.entry(tname.clone()).or_default().push(UniqueConstraint {
                name: Some(iname.clone()),
                columns: cols.iter().filter_map(|c| c.name.clone()).collect(),
                nulls_not_distinct: false,
            });
        }
        indexes.entry(tname).or_default().push(Index { name: iname, columns: cols, unique, method, where_clause: None });
    }

    // Foreign keys.
    let fk_rows = session
        .query(
            "select kcu.table_name, kcu.constraint_name, kcu.column_name, \
             kcu.referenced_table_schema, kcu.referenced_table_name, kcu.referenced_column_name, \
             rc.delete_rule, rc.update_rule \
             from information_schema.key_column_usage kcu \
             join information_schema.referential_constraints rc \
               on rc.constraint_schema = kcu.table_schema \
              and rc.table_name = kcu.table_name \
              and rc.constraint_name = kcu.constraint_name \
             where kcu.table_schema = database() and kcu.referenced_table_name is not null \
             order by kcu.table_name, kcu.constraint_name, kcu.ordinal_position",
        )
        .await?;
    let mut fk_grouped: BTreeMap<(String, String), ForeignKey> = BTreeMap::new();
    for r in fk_rows {
        let tname = text(&r, 0).unwrap_or_default();
        let cname = text(&r, 1).unwrap_or_default();
        let col = text(&r, 2).unwrap_or_default();
        let ref_schema = text_nonempty(&r, 3).filter(|s| Some(s) != default_schema.as_ref());
        let ref_table = text(&r, 4).unwrap_or_default();
        let ref_col = text(&r, 5).unwrap_or_default();
        let fk = fk_grouped.entry((tname, cname.clone())).or_insert_with(|| ForeignKey {
            name: Some(cname),
            columns: Vec::new(),
            references: ForeignKeyTarget { schema: ref_schema, table: ref_table, columns: Vec::new() },
            on_delete: text(&r, 6).and_then(|s| fk_action_str(&s)),
            on_update: text(&r, 7).and_then(|s| fk_action_str(&s)),
            deferrable: false,
        });
        fk.columns.push(col);
        fk.references.columns.push(ref_col);
    }
    let mut fks: HashMap<String, Vec<ForeignKey>> = HashMap::new();
    for ((tname, _), fk) in fk_grouped {
        fks.entry(tname).or_default().push(fk);
    }

    // Check constraints.
    let chk_rows = optional_rows(
        session
            .query(
                "select tc.table_name, tc.constraint_name, cc.check_clause, tc.enforced \
                 from information_schema.table_constraints tc \
                 join information_schema.check_constraints cc \
                   on cc.constraint_schema = tc.constraint_schema \
                  and cc.constraint_name = tc.constraint_name \
                 where tc.table_schema = database() and tc.constraint_type = 'CHECK' \
                 order by tc.table_name, tc.constraint_name",
            )
            .await,
    )?;
    let mut checks: HashMap<String, Vec<CheckConstraint>> = HashMap::new();
    for r in chk_rows {
        let tname = text(&r, 0).unwrap_or_default();
        checks.entry(tname).or_default().push(CheckConstraint {
            name: text_nonempty(&r, 1),
            expression: text(&r, 2).unwrap_or_default(),
            not_valid: text(&r, 3).as_deref().is_some_and(|s| s.eq_ignore_ascii_case("NO")),
        });
    }

    // Assemble tables with RTD types from the MySQL engine.
    let mut tables = Vec::new();
    for r in table_rows {
        let name = text(&r, 0).unwrap_or_default();
        if is_history_table(&name) {
            continue;
        }
        let kind = if text(&r, 1).as_deref() == Some("VIEW") { TableKind::View } else { TableKind::Table };
        let comment = text_nonempty(&r, 2).filter(|c| !(kind == TableKind::View && c == "VIEW"));
        let table_cols = cols_by_table.remove(&name).unwrap_or_default();
        // List every catalog column explicitly so MySQL 8+ `INVISIBLE` columns (omitted by
        // `SELECT *`) get analyzed for their real RTD types.
        let analyzed = if table_cols.is_empty() {
            HashMap::new()
        } else {
            let select_list: Vec<String> = table_cols.iter().map(|c| quote_backtick(&c.name)).collect();
            analyzed_columns(session.analyze(&format!("select {} from {}", select_list.join(", "), quote_backtick(&name))).await)?
        };
        let mut columns = Vec::new();
        for c in table_cols {
            let (ty, nullable, comment) = analyzed.get(&c.name).cloned().unwrap_or_else(|| (unknown_type(), c.nullable, c.comment.clone()));
            let extra_lower = c.extra.to_ascii_lowercase();
            let generated = if extra_lower.contains("auto_increment") {
                Some(GeneratedKind::AutoIncrement)
            } else if extra_lower.contains("stored generated") {
                Some(GeneratedKind::Stored)
            } else if extra_lower.contains("virtual generated") {
                Some(GeneratedKind::Virtual)
            } else {
                None
            };
            let has_default = c.default_sql.is_some() || generated.is_some();
            let readonly = matches!(generated, Some(GeneratedKind::Stored | GeneratedKind::Virtual));
            let mut col_extras = Map::new();
            put_str(&mut col_extras, "declared_type", c.column_type);
            put_str(&mut col_extras, "collation", c.collation);
            put_str(&mut col_extras, "generated_expression", c.gen_expr);
            columns.push(SchemaColumn {
                name: c.name,
                ty,
                nullable,
                has_default,
                default_sql: c.default_sql,
                generated,
                readonly,
                comment: comment.or(c.comment),
                extras: non_empty_map(col_extras),
            });
        }
        let mut table_extras = Map::new();
        put_str(&mut table_extras, "engine", text_nonempty(&r, 3));
        put_str(&mut table_extras, "collation", text_nonempty(&r, 4));
        tables.push(SchemaTable {
            schema: None,
            name: name.clone(),
            kind,
            comment,
            columns,
            primary_key: pks.remove(&name),
            unique: uniques.remove(&name).unwrap_or_default(),
            foreign_keys: fks.remove(&name).unwrap_or_default(),
            indexes: indexes.remove(&name).unwrap_or_default(),
            checks: checks.remove(&name).unwrap_or_default(),
            extras: non_empty_map(table_extras),
        });
    }

    // Routines & triggers.
    let routine_rows = optional_rows(
        session
            .query("select routine_name, lower(routine_type), routine_definition from information_schema.routines where routine_schema = database() order by routine_name")
            .await,
    )?;
    let routines: Vec<MysqlRoutine> = routine_rows
        .into_iter()
        .filter_map(|r| Some(MysqlRoutine { name: text(&r, 0)?, kind: text(&r, 1)?, definition: text(&r, 2).unwrap_or_default() }))
        .collect();

    let trig_rows = optional_rows(
        session
            .query("select event_object_table, trigger_name, action_statement from information_schema.triggers where trigger_schema = database() order by event_object_table, trigger_name")
            .await,
    )?;
    let triggers: Vec<SchemaTrigger> = trig_rows
        .into_iter()
        .filter_map(|r| {
            let table = text(&r, 0)?;
            if is_history_table(&table) {
                return None;
            }
            Some(SchemaTrigger { schema: None, table, name: text(&r, 1)?, definition: text(&r, 2)? })
        })
        .collect();

    Ok(SchemaDescriptor {
        dialect: DialectVersion { name: "mysql".into(), version: session.version.clone() },
        default_schema,
        tables,
        types: Vec::new(),
        extras: Some(DialectExtras::Mysql { charset, collation, routines, triggers }),
    })
}

// ---------------------------------------------------------------------------------------------
// SQLite.

#[cfg(feature = "sqlite")]
pub fn read_sqlite(session: &mut crate::sqlite::Session) -> Result<SchemaDescriptor, crate::Failure> {
    let table_rows = session
        .query("select type, name, sql from sqlite_schema where type in ('table', 'view') and name not like 'sqlite!_%' escape '!' order by name")?;

    // strict & without_rowid flags from pragma_table_list.
    let mut table_flags: HashMap<String, (bool, bool)> = HashMap::new();
    for r in optional_rows(session.query("select name, wr, strict from pragma_table_list where schema = 'main'"))? {
        if let Some(name) = text(&r, 0) {
            table_flags.insert(name, (flag(&r, 1), flag(&r, 2)));
        }
    }

    let mut tables = Vec::new();
    for r in table_rows {
        let raw_kind = text(&r, 0).unwrap_or_default();
        let name = text(&r, 1).unwrap_or_default();
        let create_sql = text(&r, 2).unwrap_or_default();
        if is_history_table(&name) {
            continue;
        }
        let kind = if raw_kind == "view" { TableKind::View } else { TableKind::Table };
        let quoted = quote_double(&name);
        let literal_name = format!("'{}'", name.replace('\'', "''"));

        let analyzed = analyzed_columns(session.analyze(&format!("select * from {quoted}")))?;

        let col_rows = session.query(&format!("select cid, name, type, \"notnull\", dflt_value, pk, hidden from pragma_table_xinfo({literal_name}) order by cid"))?;
        let idx_list = if kind == TableKind::Table {
            optional_rows(session.query(&format!("select name, \"unique\", origin, partial from pragma_index_list({literal_name}) order by seq")))?
        } else {
            Vec::new()
        };
        let (without_rowid, strict) = table_flags.get(&name).copied().unwrap_or((false, false));
        let has_autoincrement = sqlite_has_autoincrement(&create_sql);
        // SQLite creates a separate `origin = 'pk'` index whenever the primary key is NOT a rowid
        // alias (including `INTEGER PRIMARY KEY DESC`, `WITHOUT ROWID`, composite and non-INTEGER PKs).
        let has_pk_index = idx_list.iter().any(|ix| text(ix, 2).as_deref() == Some("pk"));
        let pk_count = col_rows.iter().filter(|c| int(c, 6) != 1 && int(c, 5) > 0).count();
        let mut pk_cols: Vec<(i64, String)> = Vec::new();
        let mut columns = Vec::new();
        for c in col_rows {
            let hidden = int(&c, 6);
            if hidden == 1 {
                // Virtual-table hidden column (e.g. FTS5 internal columns): not part of the row shape.
                continue;
            }
            let col_name = text(&c, 1).unwrap_or_default();
            let declared_type = text_nonempty(&c, 2);
            let notnull = flag(&c, 3);
            let default_sql = text(&c, 4);
            let pk_ord = int(&c, 5);
            if pk_ord > 0 {
                pk_cols.push((pk_ord, col_name.clone()));
            }
            let is_int_pk = pk_count == 1
                && pk_ord == 1
                && !without_rowid
                && !has_pk_index
                && declared_type.as_deref().is_some_and(|t| t.eq_ignore_ascii_case("INTEGER"));
            let (ty, nullable, comment) = analyzed
                .get(&col_name)
                .cloned()
                .unwrap_or_else(|| (unknown_type(), !notnull && !(is_int_pk || (without_rowid && pk_ord > 0)), None));
            let generated = match hidden {
                2 => Some(GeneratedKind::Virtual),
                3 => Some(GeneratedKind::Stored),
                _ if is_int_pk && has_autoincrement => Some(GeneratedKind::AutoIncrement),
                _ => None,
            };
            let has_default = default_sql.is_some() || generated.is_some() || is_int_pk;
            let readonly = matches!(generated, Some(GeneratedKind::Stored | GeneratedKind::Virtual));
            let mut col_extras = Map::new();
            put_str(&mut col_extras, "declared_type", declared_type);
            columns.push(SchemaColumn {
                name: col_name,
                ty,
                nullable,
                has_default,
                default_sql,
                generated,
                readonly,
                comment,
                extras: non_empty_map(col_extras),
            });
        }
        pk_cols.sort_by_key(|(ord, _)| *ord);
        let primary_key = (!pk_cols.is_empty()).then(|| PrimaryKey { name: None, columns: pk_cols.into_iter().map(|(_, c)| c).collect() });

        // Unique constraints and indexes.
        let mut unique = Vec::new();
        let mut indexes = Vec::new();
        for ix in idx_list {
                let idx_name = text(&ix, 0).unwrap_or_default();
                let is_unique = flag(&ix, 1);
                let origin = text(&ix, 2).unwrap_or_default();
                let partial = flag(&ix, 3);
                let idx_lit = format!("'{}'", idx_name.replace('\'', "''"));
                let xinfo = optional_rows(session.query(&format!("select seqno, cid, name, desc, key from pragma_index_xinfo({idx_lit}) order by seqno")))?;
                let mut cols = Vec::new();
                for ic in xinfo {
                    if !flag(&ic, 4) {
                        continue;
                    }
                    let cid = int(&ic, 1);
                    let cname = text_nonempty(&ic, 2);
                    let desc = flag(&ic, 3);
                    cols.push(IndexColumn {
                        name: (cid >= 0).then_some(cname).flatten(),
                        expression: (cid == -2).then(|| "<expression>".to_string()),
                        desc,
                        nulls: None,
                    });
                }
                if origin == "u" && cols.iter().all(|c| c.name.is_some()) {
                    unique.push(UniqueConstraint {
                        name: (!idx_name.starts_with("sqlite_autoindex_")).then(|| idx_name.clone()),
                        columns: cols.iter().filter_map(|c| c.name.clone()).collect(),
                        nulls_not_distinct: false,
                    });
                }
                if origin == "c" {
                    // Extract WHERE predicate for partial indexes from sqlite_schema if present.
                    let where_clause = if partial {
                        optional_rows(session.query(&format!("select sql from sqlite_schema where type = 'index' and name = {idx_lit}")))?
                            .into_iter()
                            .next()
                            .and_then(|row| text(&row, 0))
                            .and_then(|sql| sqlite_index_where(&sql))
                    } else {
                        None
                    };
                    indexes.push(Index { name: idx_name, columns: cols, unique: is_unique, method: Some("btree".into()), where_clause });
                }
        }

        // Foreign keys.
        let mut fk_grouped: BTreeMap<i64, ForeignKey> = BTreeMap::new();
        if kind == TableKind::Table {
            for fk in optional_rows(session.query(&format!("select id, seq, \"table\", \"from\", \"to\", on_update, on_delete from pragma_foreign_key_list({literal_name}) order by id, seq")))? {
                let id = int(&fk, 0);
                let ref_table = text(&fk, 2).unwrap_or_default();
                let from_col = text(&fk, 3).unwrap_or_default();
                let to_col = text(&fk, 4).unwrap_or_default();
                let entry = fk_grouped.entry(id).or_insert_with(|| ForeignKey {
                    name: None,
                    columns: Vec::new(),
                    references: ForeignKeyTarget { schema: None, table: ref_table, columns: Vec::new() },
                    on_delete: text(&fk, 6).and_then(|s| fk_action_str(&s)),
                    on_update: text(&fk, 5).and_then(|s| fk_action_str(&s)),
                    deferrable: false,
                });
                entry.columns.push(from_col);
                if !to_col.is_empty() {
                    entry.references.columns.push(to_col);
                }
            }
        }
        let foreign_keys: Vec<ForeignKey> = fk_grouped.into_values().collect();

        let mut table_extras = Map::new();
        if strict {
            table_extras.insert("strict".into(), Value::Bool(true));
        }
        if without_rowid {
            table_extras.insert("without_rowid".into(), Value::Bool(true));
        }
        let checks = if kind == TableKind::Table { sqlite_extract_checks(&create_sql) } else { Vec::new() };
        tables.push(SchemaTable {
            schema: None,
            name,
            kind,
            comment: None,
            columns,
            primary_key,
            unique,
            foreign_keys,
            indexes,
            checks,
            extras: non_empty_map(table_extras),
        });
    }

    // Resolve SQLite foreign keys that omitted the parent column list (`REFERENCES parent`), which
    // `pragma_foreign_key_list` reports with `to = NULL`: SQLite binds them to the parent table's PK.
    let pk_by_table: HashMap<String, Vec<String>> = tables
        .iter()
        .filter_map(|t| t.primary_key.as_ref().map(|pk| (t.name.to_ascii_lowercase(), pk.columns.clone())))
        .collect();
    for table in &mut tables {
        for fk in &mut table.foreign_keys {
            if fk.references.columns.is_empty() {
                if let Some(pk_cols) = pk_by_table.get(&fk.references.table.to_ascii_lowercase()) {
                    if pk_cols.len() == fk.columns.len() {
                        fk.references.columns = pk_cols.clone();
                    }
                }
            }
        }
    }

    let trig_rows = optional_rows(
        session.query("select tbl_name, name, sql from sqlite_schema where type = 'trigger' and name not like 'sqlite!_%' escape '!' order by tbl_name, name"),
    )?;
    let triggers: Vec<SchemaTrigger> = trig_rows
        .into_iter()
        .filter_map(|r| {
            let table = text(&r, 0)?;
            if is_history_table(&table) {
                return None;
            }
            Some(SchemaTrigger { schema: None, table, name: text(&r, 1)?, definition: text(&r, 2)? })
        })
        .collect();

    Ok(SchemaDescriptor {
        dialect: DialectVersion { name: "sqlite".into(), version: session.version.clone() },
        default_schema: Some("main".into()),
        tables,
        types: Vec::new(),
        extras: Some(DialectExtras::Sqlite { triggers }),
    })
}

// ---------------------------------------------------------------------------------------------
// SQL Server.

#[cfg(feature = "sqlserver")]
pub async fn read_sqlserver(session: &mut crate::sqlserver::Session) -> Result<SchemaDescriptor, crate::Failure> {
    let default_schema = session.query("select schema_name()").await?.into_iter().next().and_then(|r| text_nonempty(&r, 0));

    let schema_rows = optional_rows(
        session
            .query("select name from sys.schemas where principal_id = 1 or schema_id >= 5 and schema_id < 16384 order by name")
            .await,
    )?;
    let schemas: Vec<String> = schema_rows.into_iter().filter_map(|r| text_nonempty(&r, 0)).collect();

    let table_rows = session
        .query(
            "select o.object_id, s.name, o.name, o.type \
             from sys.objects o \
             join sys.schemas s on s.schema_id = o.schema_id \
             where o.type in ('U', 'V') and o.is_ms_shipped = 0 \
             order by s.name, o.name",
        )
        .await?;

    let col_rows = session
        .query(
            "select c.object_id, c.column_id, c.name, c.is_nullable, c.is_identity, \
             c.is_computed, coalesce(cc.is_persisted, 0), dc.definition, cc.definition, \
             t.name, c.collation_name, c.system_type_id \
             from sys.columns c \
             join sys.objects o on o.object_id = c.object_id \
             join sys.types t on t.user_type_id = c.user_type_id \
             left join sys.default_constraints dc on dc.parent_object_id = c.object_id and dc.parent_column_id = c.column_id \
             left join sys.computed_columns cc on cc.object_id = c.object_id and cc.column_id = c.column_id \
             where o.type in ('U', 'V') and o.is_ms_shipped = 0 \
             order by c.object_id, c.column_id",
        )
        .await?;

    struct MssqlColRow {
        name: String,
        nullable: bool,
        is_identity: bool,
        is_computed: bool,
        is_persisted: bool,
        is_rowversion: bool,
        default_sql: Option<String>,
        computed_expr: Option<String>,
        declared_type: Option<String>,
        collation: Option<String>,
    }

    let mut cols_by_obj: HashMap<i64, Vec<MssqlColRow>> = HashMap::new();
    for r in col_rows {
        let obj_id = int(&r, 0);
        let name = text(&r, 2).unwrap_or_default();
        // SQL Server system_type_id 189 is `timestamp` / `rowversion`, which is server-generated
        // on every INSERT and UPDATE and cannot be written explicitly.
        let is_rowversion = int(&r, 11) == 189;
        cols_by_obj.entry(obj_id).or_default().push(MssqlColRow {
            name,
            nullable: flag(&r, 3),
            is_identity: flag(&r, 4),
            is_computed: flag(&r, 5),
            is_persisted: flag(&r, 6),
            is_rowversion,
            default_sql: text_nonempty(&r, 7),
            computed_expr: text_nonempty(&r, 8),
            declared_type: text_nonempty(&r, 9),
            collation: text_nonempty(&r, 10),
        });
    }

    // Indexes, PKs and UNIQUE constraints.
    let idx_rows = optional_rows(
        session
            .query(
                "select i.object_id, i.name, i.is_primary_key, i.is_unique, i.is_unique_constraint, \
                 i.type_desc, i.filter_definition, ic.key_ordinal, c.name, ic.is_descending_key \
                 from sys.indexes i \
                 join sys.objects o on o.object_id = i.object_id \
                 join sys.index_columns ic on ic.object_id = i.object_id and ic.index_id = i.index_id and ic.is_included_column = 0 and ic.key_ordinal > 0 \
                 join sys.columns c on c.object_id = ic.object_id and c.column_id = ic.column_id \
                 where o.type in ('U', 'V') and o.is_ms_shipped = 0 and i.name is not null and i.is_disabled = 0 \
                 order by i.object_id, i.name, ic.key_ordinal",
            )
            .await,
    )?;
    let mut idx_grouped: BTreeMap<(i64, String), (bool, bool, bool, Option<String>, Option<String>, Vec<IndexColumn>)> = BTreeMap::new();
    for r in idx_rows {
        let obj_id = int(&r, 0);
        let iname = text(&r, 1).unwrap_or_default();
        let entry = idx_grouped.entry((obj_id, iname)).or_insert_with(|| (flag(&r, 2), flag(&r, 3), flag(&r, 4), text_nonempty(&r, 5).map(|m| m.to_ascii_lowercase()), text_nonempty(&r, 6), Vec::new()));
        entry.5.push(IndexColumn { name: text_nonempty(&r, 8), expression: None, desc: flag(&r, 9), nulls: None });
    }
    let mut pks: HashMap<i64, PrimaryKey> = HashMap::new();
    let mut uniques: HashMap<i64, Vec<UniqueConstraint>> = HashMap::new();
    let mut indexes: HashMap<i64, Vec<Index>> = HashMap::new();
    for ((obj_id, iname), (is_pk, is_unique, is_uq_con, method, where_clause, cols)) in idx_grouped {
        if is_pk {
            pks.insert(obj_id, PrimaryKey { name: Some(iname.clone()), columns: cols.iter().filter_map(|c| c.name.clone()).collect() });
        } else if is_uq_con {
            uniques.entry(obj_id).or_default().push(UniqueConstraint {
                name: Some(iname.clone()),
                columns: cols.iter().filter_map(|c| c.name.clone()).collect(),
                nulls_not_distinct: false,
            });
        }
        indexes.entry(obj_id).or_default().push(Index { name: iname, columns: cols, unique: is_unique, method, where_clause });
    }

    // Foreign keys.
    let fk_rows = optional_rows(
        session
            .query(
                "select fk.parent_object_id, fk.name, pc.name, rs.name, ro.name, rc.name, \
                 fk.delete_referential_action_desc, fk.update_referential_action_desc \
                 from sys.foreign_keys fk \
                 join sys.foreign_key_columns fkc on fkc.constraint_object_id = fk.object_id \
                 join sys.columns pc on pc.object_id = fkc.parent_object_id and pc.column_id = fkc.parent_column_id \
                 join sys.objects ro on ro.object_id = fkc.referenced_object_id \
                 join sys.schemas rs on rs.schema_id = ro.schema_id \
                 join sys.columns rc on rc.object_id = fkc.referenced_object_id and rc.column_id = fkc.referenced_column_id \
                 order by fk.parent_object_id, fk.name, fkc.constraint_column_id",
            )
            .await,
    )?;
    let mut fk_grouped: BTreeMap<(i64, String), ForeignKey> = BTreeMap::new();
    for r in fk_rows {
        let obj_id = int(&r, 0);
        let cname = text(&r, 1).unwrap_or_default();
        let fk = fk_grouped.entry((obj_id, cname.clone())).or_insert_with(|| ForeignKey {
            name: Some(cname),
            columns: Vec::new(),
            references: ForeignKeyTarget { schema: text_nonempty(&r, 3), table: text(&r, 4).unwrap_or_default(), columns: Vec::new() },
            on_delete: text(&r, 6).and_then(|s| fk_action_str(&s)),
            on_update: text(&r, 7).and_then(|s| fk_action_str(&s)),
            deferrable: false,
        });
        if let Some(c) = text(&r, 2) {
            fk.columns.push(c);
        }
        if let Some(c) = text(&r, 5) {
            fk.references.columns.push(c);
        }
    }
    let mut fks: HashMap<i64, Vec<ForeignKey>> = HashMap::new();
    for ((obj_id, _), fk) in fk_grouped {
        fks.entry(obj_id).or_default().push(fk);
    }

    // Check constraints.
    let chk_rows = optional_rows(
        session
            .query("select parent_object_id, name, definition, is_not_trusted from sys.check_constraints order by parent_object_id, name")
            .await,
    )?;
    let mut checks: HashMap<i64, Vec<CheckConstraint>> = HashMap::new();
    for r in chk_rows {
        checks.entry(int(&r, 0)).or_default().push(CheckConstraint {
            name: text_nonempty(&r, 1),
            expression: text(&r, 2).unwrap_or_default(),
            not_valid: flag(&r, 3),
        });
    }

    let mut tables = Vec::new();
    for r in table_rows {
        let obj_id = int(&r, 0);
        let schema = text(&r, 1).unwrap_or_default();
        let name = text(&r, 2).unwrap_or_default();
        if is_history_table(&name) {
            continue;
        }
        let kind = if text(&r, 3).as_deref().map(str::trim) == Some("V") { TableKind::View } else { TableKind::Table };
        let qualified = format!("{}.{}", quote_bracket(&schema), quote_bracket(&name));
        let analyzed = analyzed_columns(session.analyze(&format!("select * from {qualified}")).await)?;
        let mut columns = Vec::new();
        for c in cols_by_obj.remove(&obj_id).unwrap_or_default() {
            let (ty, nullable, comment) = analyzed.get(&c.name).cloned().unwrap_or_else(|| (unknown_type(), c.nullable, None));
            let generated = if c.is_identity {
                Some(GeneratedKind::IdentityAlways)
            } else if c.is_computed {
                Some(if c.is_persisted { GeneratedKind::Stored } else { GeneratedKind::Virtual })
            } else {
                None
            };
            let has_default = c.default_sql.is_some() || generated.is_some() || c.is_rowversion;
            let readonly = c.is_identity || c.is_computed || c.is_rowversion;
            let mut col_extras = Map::new();
            put_str(&mut col_extras, "declared_type", c.declared_type);
            put_str(&mut col_extras, "collation", c.collation);
            put_str(&mut col_extras, "generated_expression", c.computed_expr);
            columns.push(SchemaColumn {
                name: c.name,
                ty,
                nullable,
                has_default,
                default_sql: c.default_sql,
                generated,
                readonly,
                comment,
                extras: non_empty_map(col_extras),
            });
        }
        tables.push(SchemaTable {
            schema: Some(schema),
            name,
            kind,
            comment: None,
            columns,
            primary_key: pks.remove(&obj_id),
            unique: uniques.remove(&obj_id).unwrap_or_default(),
            foreign_keys: fks.remove(&obj_id).unwrap_or_default(),
            indexes: indexes.remove(&obj_id).unwrap_or_default(),
            checks: checks.remove(&obj_id).unwrap_or_default(),
            extras: None,
        });
    }

    let trig_rows = optional_rows(
        session
            .query(
                "select s.name, o.name, tr.name, m.definition \
                 from sys.triggers tr \
                 join sys.objects o on o.object_id = tr.parent_id \
                 join sys.schemas s on s.schema_id = o.schema_id \
                 left join sys.sql_modules m on m.object_id = tr.object_id \
                 where tr.is_ms_shipped = 0 order by s.name, o.name, tr.name",
            )
            .await,
    )?;
    let triggers: Vec<SchemaTrigger> = trig_rows
        .into_iter()
        .filter_map(|r| {
            let table = text(&r, 1)?;
            if is_history_table(&table) {
                return None;
            }
            Some(SchemaTrigger { schema: Some(text(&r, 0)?), table, name: text(&r, 2)?, definition: text(&r, 3).unwrap_or_default() })
        })
        .collect();

    Ok(SchemaDescriptor {
        dialect: DialectVersion { name: "sqlserver".into(), version: session.version.clone() },
        default_schema,
        tables,
        types: Vec::new(),
        extras: Some(DialectExtras::Sqlserver { schemas, triggers }),
    })
}

// ---------------------------------------------------------------------------------------------
// ClickHouse.

#[cfg(feature = "clickhouse")]
pub fn read_clickhouse(session: &mut crate::clickhouse::Session) -> Result<SchemaDescriptor, crate::Failure> {
    let default_schema = session.query("select currentDatabase()")?.into_iter().next().and_then(|r| text_nonempty(&r, 0));

    let table_rows = session
        .query(
            "select name, engine, comment, sorting_key, primary_key, partition_key \
             from system.tables \
             where database = currentDatabase() and is_temporary = 0 and name not like '.inner%' \
             order by name",
        )?;

    let col_rows = session
        .query(
            "select table, name, type, default_kind, default_expression, comment \
             from system.columns \
             where database = currentDatabase() \
             order by table, position",
        )?;

    struct ChColRow {
        name: String,
        declared_type: Option<String>,
        default_kind: String,
        default_expr: Option<String>,
        comment: Option<String>,
    }

    let mut cols_by_table: HashMap<String, Vec<ChColRow>> = HashMap::new();
    for r in col_rows {
        let tname = text(&r, 0).unwrap_or_default();
        cols_by_table.entry(tname).or_default().push(ChColRow {
            name: text(&r, 1).unwrap_or_default(),
            declared_type: text_nonempty(&r, 2),
            default_kind: text(&r, 3).unwrap_or_default(),
            default_expr: text_nonempty(&r, 4),
            comment: text_nonempty(&r, 5),
        });
    }

    let mut tables = Vec::new();
    for r in table_rows {
        let name = text(&r, 0).unwrap_or_default();
        if is_history_table(&name) {
            continue;
        }
        let engine = text(&r, 1).unwrap_or_default();
        let kind = match engine.as_str() {
            "View" | "LiveView" | "WindowView" => TableKind::View,
            "MaterializedView" => TableKind::MaterializedView,
            _ => TableKind::Table,
        };
        let comment = text_nonempty(&r, 2);
        let table_cols = cols_by_table.remove(&name).unwrap_or_default();
        // List non-EPHEMERAL columns explicitly so MATERIALIZED and ALIAS columns (omitted by
        // `SELECT *` in ClickHouse) get analyzed for their real RTD types, while EPHEMERAL
        // input-only columns don't break the query.
        let select_list: Vec<String> = table_cols.iter().filter(|c| c.default_kind != "EPHEMERAL").map(|c| quote_backtick(&c.name)).collect();
        let analyzed = if select_list.is_empty() {
            HashMap::new()
        } else {
            let select_sql = format!("select {} from {}", select_list.join(", "), quote_backtick(&name));
            analyzed_columns(session.analyze(&select_sql))?
        };
        let mut columns = Vec::new();
        for c in table_cols {
            let (ty, nullable, comment) = analyzed.get(&c.name).cloned().unwrap_or_else(|| (unknown_type(), false, c.comment.clone()));
            let generated = match c.default_kind.as_str() {
                "MATERIALIZED" => Some(GeneratedKind::Stored),
                "ALIAS" => Some(GeneratedKind::Virtual),
                _ => None,
            };
            let is_generated = generated.is_some();
            let has_default = !c.default_kind.is_empty();
            let readonly = is_generated;
            let default_sql = if is_generated { None } else { c.default_expr.clone() };
            let mut col_extras = Map::new();
            put_str(&mut col_extras, "declared_type", c.declared_type);
            if is_generated {
                put_str(&mut col_extras, "generated_expression", c.default_expr);
            } else if c.default_kind == "EPHEMERAL" {
                col_extras.insert("default_kind".into(), Value::String("EPHEMERAL".into()));
            }
            columns.push(SchemaColumn {
                name: c.name,
                ty,
                nullable,
                has_default,
                default_sql,
                generated,
                readonly,
                comment: comment.or(c.comment),
                extras: non_empty_map(col_extras),
            });
        }
        let mut table_extras = Map::new();
        put_str(&mut table_extras, "engine", (!engine.is_empty()).then_some(engine));
        put_str(&mut table_extras, "sorting_key", text_nonempty(&r, 3));
        put_str(&mut table_extras, "primary_key", text_nonempty(&r, 4));
        put_str(&mut table_extras, "partition_key", text_nonempty(&r, 5));
        tables.push(SchemaTable {
            schema: None,
            name,
            kind,
            comment,
            columns,
            primary_key: None,
            unique: Vec::new(),
            foreign_keys: Vec::new(),
            indexes: Vec::new(),
            checks: Vec::new(),
            extras: non_empty_map(table_extras),
        });
    }

    Ok(SchemaDescriptor {
        dialect: DialectVersion { name: "clickhouse".into(), version: session.version.clone() },
        default_schema,
        tables,
        types: Vec::new(),
        extras: Some(DialectExtras::Clickhouse {}),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serializes_compact_rtd_style_json() {
        let schema = SchemaDescriptor {
            dialect: DialectVersion { name: "sqlite".into(), version: "3.53.0".into() },
            default_schema: Some("main".into()),
            tables: vec![SchemaTable {
                schema: None,
                name: "users".into(),
                kind: TableKind::Table,
                comment: None,
                columns: vec![SchemaColumn {
                    name: "id".into(),
                    ty: Type { kind: Kind::Integer(reylo_engine_core::types::IntegerType { bits: 64, ..Default::default() }), label: Some("INTEGER".into()), comment: None, title: None },
                    nullable: false,
                    has_default: true,
                    default_sql: None,
                    generated: None,
                    readonly: false,
                    comment: None,
                    extras: None,
                }],
                primary_key: Some(PrimaryKey { name: None, columns: vec!["id".into()] }),
                unique: Vec::new(),
                foreign_keys: Vec::new(),
                indexes: Vec::new(),
                checks: Vec::new(),
                extras: None,
            }],
            types: Vec::new(),
            extras: Some(DialectExtras::Sqlite { triggers: Vec::new() }),
        };
        let value = serde_json::to_value(&schema).unwrap();
        let col = &value["tables"][0]["columns"][0];
        // False flags and empty collections are omitted, matching RTD's convention.
        assert!(col.get("nullable").is_none());
        assert!(col.get("readonly").is_none());
        assert_eq!(col["has_default"], Value::Bool(true));
        assert_eq!(col["type"]["kind"], Value::String("integer".into()));
        assert!(value["tables"][0].get("foreign_keys").is_none());
        assert_eq!(value["extras"]["dialect"], Value::String("sqlite".into()));
    }

    #[test]
    fn strips_pg_check_modifiers() {
        assert_eq!(strip_pg_check_def("CHECK ((age >= 0))"), "(age >= 0)");
        assert_eq!(strip_pg_check_def("CHECK ((age >= 0)) NOT VALID"), "(age >= 0)");
        assert_eq!(strip_pg_check_def("CHECK ((age >= 0)) NO INHERIT"), "(age >= 0)");
        assert_eq!(strip_pg_check_def("CHECK ((age >= 0)) NO INHERIT NOT VALID"), "(age >= 0)");
    }

    #[test]
    fn detects_sqlite_autoincrement_without_false_positives() {
        assert!(sqlite_has_autoincrement("CREATE TABLE t (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT)"));
        assert!(sqlite_has_autoincrement("CREATE TABLE t (id INTEGER PRIMARY KEY DESC ON CONFLICT REPLACE AUTOINCREMENT)"));
        assert!(sqlite_has_autoincrement("CREATE TABLE t (id INTEGER, PRIMARY KEY (id AUTOINCREMENT))"));
        assert!(!sqlite_has_autoincrement("CREATE TABLE t (id INTEGER PRIMARY KEY, \"autoincrement\" TEXT DEFAULT 'autoincrement' -- autoincrement\n)"));
        assert!(!sqlite_has_autoincrement("CREATE TABLE t (id INTEGER PRIMARY KEY, note TEXT /* PRIMARY KEY AUTOINCREMENT */)"));
    }

    #[test]
    fn extracts_sqlite_partial_index_where_predicate() {
        assert_eq!(sqlite_index_where("CREATE INDEX idx ON posts (title)\nWHERE published = 1").as_deref(), Some("published = 1"));
        assert_eq!(
            sqlite_index_where("CREATE INDEX idx ON posts (title) WHERE note != 'foo where bar'").as_deref(),
            Some("note != 'foo where bar'"),
        );
        assert_eq!(
            sqlite_index_where("CREATE INDEX idx ON posts (\"where\") /* where comment */ WHERE \"where\" IS NOT NULL").as_deref(),
            Some("\"where\" IS NOT NULL"),
        );
        assert_eq!(sqlite_index_where("CREATE INDEX idx ON posts (title)"), None);
    }

    #[test]
    fn extracts_sqlite_check_constraints() {
        let sql = r#"
            CREATE TABLE users (
                id INTEGER PRIMARY KEY,
                age INTEGER CHECK (age >= 0),
                note TEXT DEFAULT 'check (1=1)' /* CHECK (0=1) */,
                "check" TEXT,
                CONSTRAINT age_cap CHECK ((age <= 150) AND (note != ')')),
                CONSTRAINT "quoted name" CHECK (length("check") > 0)
            )
        "#;
        let checks = sqlite_extract_checks(sql);
        assert_eq!(
            checks,
            vec![
                CheckConstraint { name: None, expression: "age >= 0".into(), not_valid: false },
                CheckConstraint { name: Some("age_cap".into()), expression: "(age <= 150) AND (note != ')')".into(), not_valid: false },
                CheckConstraint { name: Some("quoted name".into()), expression: "length(\"check\") > 0".into(), not_valid: false },
            ]
        );
    }
}
