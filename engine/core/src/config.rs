//! The project file, `.reylo.yaml`: the settings the content mapper reads, parsed once here so
//! every host reads the same YAML the same way. A host that serves the project's queries itself
//! reads the file too: the top-level `env`, `url`, its connection, which the importer never reads,
//! and its own settings, the `api` section, which it parses itself.
//!
//! A host finds the file (beside the project's `package.json`), reads it and hands the text over;
//! what the file names outside itself (the environment, `.env` files, the database) is the host's
//! to resolve, and a `${VAR}` in a URL stays as written. There is no dialect key: the URL's scheme
//! names the dialect. A key the library does not know is an error, so a typo does not pass for a
//! default; the `api` and `rest` sections, which the importer does not read, are accepted as they
//! are, and a top-level `$schema` (the JSON Schema an editor validates the file
//! against, which `reylo schema --config` prints) is ignored.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Built-in generator names handled by `reylo generate <name>`, which a custom generator under
/// `generators:` may not shadow.
pub const BUILTIN_GENERATORS: &[&str] = &["typescript", "rust-sqlx"];

#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Project {
    /// The published schema an editor validates the file against; no host reads it.
    #[serde(rename = "$schema", default, skip_serializing)]
    pub schema: Option<serde_yaml::Value>,
    /// The connection a host that serves the queries runs them through, usually `${DATABASE_URL}`.
    /// Parsed for that host: the importer's type check never connects through it, and tells a file
    /// that sets it without `direct_url` so.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// The dev database the importer's type check reads, `${DATABASE_URL}` when absent: a
    /// connection that bypasses a pooler, since describing a statement through a transaction
    /// pooler can fail. The importer's alone: a host that serves the queries runs them through `url`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub direct_url: Option<String>,
    /// A server to make the migrations' shadow databases on, where the database's own refuses
    /// `create database`; the database's own server when absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shadow_url: Option<String>,
    /// The `.env` files the importer and every other host read, relative to the project file
    /// (`.env.local`, then `.env`, when absent); the first that sets a variable wins, and the
    /// process environment wins over all of them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env: Option<Vec<String>>,
    /// Whether a parameter the statement does not type is `unknown` (`true`) rather than an error.
    /// The key was `strict` until 2026-10-20 and `strict_params`, the other way round, until 0.8.0.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_untyped_params: Option<bool>,
    /// Whether a Postgres array column may hold nested arrays (`true`): typed at any depth, and
    /// nothing refused. Off, it is typed with one dimension, and a value of more is refused.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_nested_arrays: Option<bool>,
    /// Whether each statement the importer builds ends with a sqlcommenter comment naming its
    /// `.sql` file (`/*file='queries%2Fget_user.sql'*/`), which a database's monitoring reads as
    /// the statement's tags. On when absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sqlcommenter: Option<bool>,
    /// The directory of the project's own files, beside the project file (`reylo` when absent):
    /// `schema.sql`, the migrations in `migrations/`, the lock `reylo.lock`, and the cache in
    /// `.cache/`, which the type check and the migrations keep there, out of git.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    /// How the importer represents values in JavaScript and TypeScript.
    #[serde(default, skip_serializing_if = "Js::is_empty")]
    pub js: Js,
    /// Reylo Migrate's settings.
    #[serde(default, skip_serializing_if = "Migrate::is_empty")]
    pub migrate: Migrate,
    /// Third-party code generators run by `reylo generate`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub generators: BTreeMap<String, Generator>,
    #[serde(default, skip_serializing)]
    pub rest: Option<serde_yaml::Value>,
    /// The settings of a host that serves the queries, which that host parses.
    #[serde(default, skip_serializing)]
    pub api: Option<serde_yaml::Value>,
}

/// The importer's JavaScript settings.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Js {
    #[serde(default, skip_serializing_if = "Codecs::is_empty")]
    pub codecs: Codecs,
    /// The drivers the app runs on, by the package's name, or `node:sqlite`, `bun:sqlite`, `bun`,
    /// `d1` and `durable-object` for those no package brings: what a bundle and the module
    /// `reylo generate typescript` writes take, and what the type check prepares a SQLite
    /// statement on, in place of the ones the app declares. The names are checked by the type
    /// check, which knows each dialect's (src/installed-drivers.ts).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drivers: Option<Vec<String>>,
}

impl Js {
    fn is_empty(&self) -> bool {
        self.codecs.is_empty() && self.drivers.is_none()
    }
}

/// Reylo Migrate's settings.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Migrate {
    /// The schema the migrations are to reach, as SQL, in place of `schema.sql`: each `${VAR}` in it
    /// replaced as in `direct_url`, and each `$(command)` by what the command prints, so that a
    /// command can write the schema (`$(npx drizzle-kit export)`, `$(cat a.sql b.sql)`). Kept here as
    /// written: the host replaces them, and refuses the key beside a `schema.sql`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    #[serde(default, skip_serializing_if = "Exclude::is_empty")]
    pub exclude: Exclude,
    /// Whether `reylo migrate new` prepends a lock-free `do $$` pre-check before split Postgres
    /// `check` and `set not null` constraints (`not valid`), failing the first migration before
    /// any constraint is dropped or added when existing rows break it. On when absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strict_checks: Option<bool>,
}

impl Migrate {
    fn is_empty(&self) -> bool {
        self.schema.is_none() && self.exclude.is_empty() && self.strict_checks.is_none()
    }
}

/// One configured third-party code generator: either an `argv` command list directly, or an object
/// carrying `command` and optional free-form `options` passed in the JSON-RPC `generate` request.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum Generator {
    Command(Vec<String>),
    Detailed(GeneratorConfig),
}

impl Generator {
    pub fn command(&self) -> &[String] {
        match self {
            Generator::Command(cmd) => cmd,
            Generator::Detailed(cfg) => &cfg.command,
        }
    }

    pub fn options(&self) -> Option<&serde_json::Map<String, serde_json::Value>> {
        match self {
            Generator::Command(_) => None,
            Generator::Detailed(cfg) => cfg.options.as_ref(),
        }
    }
}

/// The object form of a generator entry in `.reylo.yaml`.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GeneratorConfig {
    pub command: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<serde_json::Map<String, serde_json::Value>>,
}

/// The objects Reylo Migrate leaves out of every read, as it leaves out a migration tool's history:
/// a list of names for each type of object, since objects of two types may share a name (a table and
/// a function, a schema and a publication). Each name is written as the database stores it, a
/// Postgres one with its schema (`public.orders`, a trigger `public.orders.notify`), and `*` in it
/// stands for any run of characters, `?` for any one. What comes with a table (its indexes, its
/// sequences, its triggers) goes with it, and so does all a schema holds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Exclude {
    /// Postgres's schemas.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub schemas: Vec<String>,
    /// Tables, and views and sequences, which share their names.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tables: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub triggers: Vec<String>,
    /// Functions, each name every overload of it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub functions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub procedures: Vec<String>,
    /// Postgres's publications.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub publications: Vec<String>,
    /// Postgres's event triggers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub event_triggers: Vec<String>,
    /// MySQL's events.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub events: Vec<String>,
    /// Postgres's roles that something else manages, as a platform's access step does: the
    /// privileges granted to them, on every kind of object and in default privileges. The roles
    /// themselves are no part of what Reylo reads.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub roles: Vec<String>,
}

impl Exclude {
    pub fn is_empty(&self) -> bool {
        self.lists().iter().all(|(_, list)| list.is_empty())
    }

    /// Each list, by its key.
    pub fn lists(&self) -> [(&'static str, &[String]); 9] {
        [
            ("schemas", &self.schemas),
            ("tables", &self.tables),
            ("triggers", &self.triggers),
            ("functions", &self.functions),
            ("procedures", &self.procedures),
            ("publications", &self.publications),
            ("event_triggers", &self.event_triggers),
            ("events", &self.events),
            ("roles", &self.roles),
        ]
    }
}

/// Each family of values and the TypeScript type `.run()` returns its values as, and takes its
/// parameters as. A family is a kind of the type descriptor format (spec/index.ts), and a family
/// left out keeps its default, the first value of its type here; every other value is exact, or
/// refuses a value it cannot hold. A 64-bit integer has none: a bigint is its one exact type.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Codecs {
    /// An exact decimal: Postgres's `numeric` and MySQL's `DECIMAL`. A `number` refuses
    /// a value a double cannot hold; a decimal library, named by its package, is that library's
    /// value, from the app's own install.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decimal: Option<DecimalCodec>,
    /// Bytes: Postgres's `bytea`, MySQL's `BINARY`, `VARBINARY` and `BLOB`, and SQLite's
    /// `BLOB`. A `string` is their base64.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes: Option<BytesCodec>,
    /// A date: `date` and MySQL's `DATE`. SQLite has no date type, and enforces no declared
    /// type that names one, so no SQLite column takes this codec, nor `time`'s or `datetime`'s.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date: Option<DateCodec>,
    /// A time of day with no zone: Postgres's `time`. One that keeps its offset (`timetz`)
    /// keeps its text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time: Option<TimeCodec>,
    /// A date and time of day as a wall clock reads, with no zone: Postgres's `timestamp`,
    /// MySQL's `DATETIME` and `TIMESTAMP`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub datetime: Option<DateTimeCodec>,
    /// An instant: Postgres's `timestamptz`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instant: Option<InstantCodec>,
    /// A duration: Postgres's `interval`, MySQL's `TIME`. A
    /// `Temporal.Duration` refuses one whose parts differ in sign, which it cannot hold.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration: Option<DurationCodec>,
    /// A set of members: MySQL's `SET`, a `Set` by default, or an `Array` of its members.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub set: Option<SetCodec>,
    /// A vector of floats: pgvector's `vector` and `halfvec` and MySQL's `VECTOR`, an array of
    /// numbers by default, or a `TypedArray`: a `Float32Array`, and for a `halfvec` a
    /// `Float16Array`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vector: Option<VectorCodec>,
    /// A geometry: PostGIS's `geometry` and `geography`, and MySQL's `GEOMETRY`.
    /// `GeoJSON` is a GeoJSON geometry, with its SRID as an `srid` member.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub geometry: Option<GeometryCodec>,
    /// A network address: Postgres's `inet` and `cidr`. `ip-address` is that library's
    /// `Address4` or `Address6`, from the app's own install.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inet: Option<InetCodec>,
}

impl Codecs {
    fn is_empty(&self) -> bool {
        *self == Codecs::default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub enum DecimalCodec {
    #[serde(rename = "string")]
    String,
    #[serde(rename = "number")]
    Number,
    #[serde(rename = "decimal.js")]
    DecimalJs,
    #[serde(rename = "bignumber.js")]
    BigNumberJs,
    #[serde(rename = "big.js")]
    BigJs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub enum BytesCodec {
    Uint8Array,
    #[serde(rename = "string")]
    String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub enum DateCodec {
    #[serde(rename = "string")]
    String,
    #[serde(rename = "Temporal.PlainDate")]
    Temporal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub enum TimeCodec {
    #[serde(rename = "string")]
    String,
    #[serde(rename = "Temporal.PlainTime")]
    Temporal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub enum DateTimeCodec {
    #[serde(rename = "string")]
    String,
    #[serde(rename = "Temporal.PlainDateTime")]
    Temporal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub enum InstantCodec {
    #[serde(rename = "string")]
    String,
    #[serde(rename = "Temporal.Instant")]
    Temporal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub enum DurationCodec {
    #[serde(rename = "string")]
    String,
    #[serde(rename = "Temporal.Duration")]
    Temporal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub enum SetCodec {
    Set,
    Array,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub enum VectorCodec {
    TypedArray,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub enum GeometryCodec {
    #[serde(rename = "GeoJSON")]
    GeoJson,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub enum InetCodec {
    #[serde(rename = "ip-address")]
    IpAddress,
}

/// Why the file does not parse, at byte offsets in its text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConfigError {
    pub message: String,
    pub start: usize,
    pub end: usize,
}

pub fn parse(text: &str) -> Result<Project, ConfigError> {
    // An empty file, or one holding only comments, is a project with every default.
    if text.lines().all(|l| l.trim().is_empty() || l.trim_start().starts_with('#')) {
        return Ok(Project::default());
    }
    let masked = mask_placeholders(text);
    let mut project: Project = serde_yaml::from_str(&masked).map_err(|e| {
        let start = e.location().map(|l| l.index()).unwrap_or(0);
        // The message carries its own " at line L column C"; the host places the error itself.
        let message = e.to_string();
        let message = match message.rfind(" at line ") {
            Some(i) if message[i..].contains(" column ") => message[..i].to_string(),
            _ => message,
        };
        let end = text[start.min(text.len())..].find(['\n', ':']).map_or(text.len(), |n| start + n);
        // `strict` was renamed `strict_params` on 2026-10-20, and that became `allow_untyped_params`,
        // reading the other way round, in 0.8.0: an old key is unknown like any other, and its
        // error says what to write instead.
        // The `cli` section said which files `reylo generate` analyzed, and went with it in 0.8.0.
        let renamed = |key: &str| format!("unknown field `{key}`: the key is `allow_untyped_params` since 0.8.0, and reads the other way round: write `allow_untyped_params: true` for `{key}: false`, and delete `{key}: true`, the default");
        let message = if message.starts_with("unknown field `strict`,") {
            renamed("strict")
        } else if message.starts_with("unknown field `strict_params`,") {
            renamed("strict_params")
        } else if message.starts_with("unknown field `cli`,") {
            "unknown field `cli`: the section said which files reylo generate analyzed, and went with it in 0.8.0; delete it".to_string()
        } else {
            message
        };
        ConfigError { message: unmask_placeholders(message.trim_end()), start, end }
    })?;
    if masked != text {
        project = unmasked(project);
    }
    validate_generators(text, &project.generators)?;
    Ok(project)
}

/// Checks each entry under `generators:`: non-empty name, not shadowing a built-in generator, and
/// a non-empty `command` whose program (`command[0]`) is non-empty.
fn validate_generators(text: &str, generators: &BTreeMap<String, Generator>) -> Result<(), ConfigError> {
    let section = text.find("generators:").unwrap_or(0);
    let locate = |needle: &str| -> (usize, usize) {
        let start = text[section..].find(needle).map_or(section, |rel| section + rel);
        let end = (start + needle.len()).min(text.len());
        (start, end)
    };
    for (name, generator) in generators {
        if name.trim().is_empty() || name.starts_with('-') {
            let (start, end) = (section, (section + "generators:".len()).min(text.len()));
            return Err(ConfigError { message: format!("invalid generator name `{name}`: a generator name must be non-empty and cannot start with `-`"), start, end });
        }
        if BUILTIN_GENERATORS.contains(&name.as_str()) {
            let (start, end) = locate(name);
            return Err(ConfigError { message: format!("generator `{name}` is a built-in generator; choose another name"), start, end });
        }
        let cmd = generator.command();
        if cmd.is_empty() || cmd[0].trim().is_empty() {
            let (start, end) = locate(name);
            return Err(ConfigError { message: format!("generator `{name}` must specify a non-empty command list"), start, end });
        }
    }
    Ok(())
}

/// The project with each `$<VAR>` in a value of the library's own keys spelled `${VAR}` again:
/// every string of them, through their serialized form, so that a key added later is read as
/// written too. The sections other hosts read (`api`, `rest`) are theirs, and stay as parsed.
fn unmasked(project: Project) -> Project {
    fn walk(value: &mut serde_yaml::Value) {
        match value {
            serde_yaml::Value::String(s) => *s = unmask_placeholders(s),
            serde_yaml::Value::Sequence(items) => items.iter_mut().for_each(walk),
            serde_yaml::Value::Mapping(map) => {
                let entries: Vec<(serde_yaml::Value, serde_yaml::Value)> = std::mem::take(map)
                    .into_iter()
                    .map(|(mut k, mut v)| {
                        walk(&mut k);
                        walk(&mut v);
                        (k, v)
                    })
                    .collect();
                for (k, v) in entries {
                    map.insert(k, v);
                }
            }
            _ => {}
        }
    }
    let Ok(mut value) = serde_yaml::to_value(&project) else { return project };
    walk(&mut value);
    match serde_yaml::from_value::<Project>(value) {
        Ok(own) => Project { schema: project.schema, rest: project.rest, api: project.api, ..own },
        Err(_) => project,
    }
}

/// The text with each `${VAR}` spelled `$<VAR>`. A bare `${VAR}` inside a flow mapping or
/// sequence is not YAML (its `{` opens a nested mapping), and the `api` section is often
/// written so (`jwt: { jwks: ${JWKS_URL} }`): the host that reads it interpolates before it parses,
/// but the importer keeps a URL's `${VAR}` as written. The spelling has the same length, so an
/// error's offsets still point into the text, and `unmask_placeholders` turns it back in what
/// the parse returns. A text that already holds `$<` is parsed as written.
fn mask_placeholders(text: &str) -> std::borrow::Cow<'_, str> {
    if text.contains("$<") || !text.contains("${") {
        return std::borrow::Cow::Borrowed(text);
    }
    std::borrow::Cow::Owned(respell(text, "${", '}', "$<", '>'))
}

fn unmask_placeholders(text: &str) -> String {
    respell(text, "$<", '>', "${", '}')
}

/// Each `<open>NAME<close>` with a variable name between, spelled with the other delimiters.
fn respell(text: &str, open: &str, close: char, to_open: &str, to_close: char) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(open) {
        out.push_str(&rest[..at]);
        let after = &rest[at + open.len()..];
        let name_len = after.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(after.len());
        if name_len > 0 && after[name_len..].starts_with(close) {
            out.push_str(to_open);
            out.push_str(&after[..name_len]);
            out.push(to_close);
            rest = &after[name_len + close.len_utf8()..];
        } else {
            out.push_str(open);
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_library_keys_and_leaves_the_later_sections_alone() {
        let p = parse("url: ${DATABASE_URL}\ndirect_url: ${DIRECT_URL}\nenv: [.env]\nallow_untyped_params: true\nallow_nested_arrays: true\nsqlcommenter: false\napi:\n  routes: api\nrest:\n  anything: { x: 1 }\n").unwrap();
        assert_eq!(p.url.as_deref(), Some("${DATABASE_URL}"));
        assert_eq!(p.direct_url.as_deref(), Some("${DIRECT_URL}"));
        assert_eq!(p.env, Some(vec![".env".to_string()]));
        assert_eq!(p.allow_untyped_params, Some(true));
        assert_eq!(p.allow_nested_arrays, Some(true));
        assert_eq!(p.sqlcommenter, Some(false));
        assert!(p.api.is_some() && p.rest.is_some());
        // What a host reads back: the later sections are not its business.
        assert_eq!(serde_json::to_value(&p).unwrap(), serde_json::json!({ "url": "${DATABASE_URL}", "direct_url": "${DIRECT_URL}", "env": [".env"], "allow_untyped_params": true, "allow_nested_arrays": true, "sqlcommenter": false }));
        assert_eq!(parse("").unwrap(), Project::default());
        assert_eq!(parse("# nothing yet\n").unwrap(), Project::default());
    }

    #[test]
    fn reads_the_migrations_keys() {
        let p = parse("dir: db\nshadow_url: ${SHADOW_URL}\n").unwrap();
        assert_eq!(serde_json::to_value(&p).unwrap(), serde_json::json!({ "dir": "db", "shadow_url": "${SHADOW_URL}" }));
        assert_eq!(p.migrate.strict_checks, None);
        let off = parse("migrate:\n  strict_checks: false\n").unwrap();
        assert_eq!(off.migrate.strict_checks, Some(false));
        assert_eq!(serde_json::to_value(&off).unwrap(), serde_json::json!({ "migrate": { "strict_checks": false } }));
        let on = parse("migrate:\n  strict_checks: true\n").unwrap();
        assert_eq!(on.migrate.strict_checks, Some(true));
        assert!(parse("migrate:\n  strict_checks: always\n").is_err());
        assert!(parse("migrate:\n  lock: true\n").is_err(), "the lock is always kept, and needs no setting");
        assert_eq!(parse("shadow_url: null\n").unwrap().shadow_url, None, "null is the default the docs show");
    }

    #[test]
    fn reads_what_the_migrations_leave_out() {
        let p = parse("migrate:\n  exclude:\n    schemas: [hdb_catalog]\n    tables: [public.flow_*]\n    triggers: [public.orders.notify_*]\n").unwrap();
        assert_eq!(p.migrate.exclude.schemas, ["hdb_catalog"]);
        assert_eq!(p.migrate.exclude.tables, ["public.flow_*"]);
        assert_eq!(p.migrate.exclude.triggers, ["public.orders.notify_*"]);
        assert!(p.migrate.exclude.functions.is_empty());
        // A type of object with no list of its own is an error, so a typo does not pass for one.
        assert!(parse("migrate:\n  exclude:\n    views: [v]\n").is_err());
        assert!(parse("migrate:\n  exclude: [public.x]\n").is_err(), "a list per type, never one list");
    }

    #[test]
    fn reads_the_schema_as_written() {
        let p = parse("migrate:\n  schema: $(npx drizzle-kit export)\n").unwrap();
        assert_eq!(p.migrate.schema.as_deref(), Some("$(npx drizzle-kit export)"));
        let p = parse("migrate:\n  schema: |\n    create table t (id int);\n    $(cat gen.sql)\n").unwrap();
        assert_eq!(p.migrate.schema.as_deref(), Some("create table t (id int);\n$(cat gen.sql)\n"));
        assert_eq!(serde_json::to_value(&p).unwrap(), serde_json::json!({ "migrate": { "schema": "create table t (id int);\n$(cat gen.sql)\n" } }));
        assert!(parse("migrate:\n  schema: [a.sql, b.sql]\n").is_err(), "one text, never a list of files");
        // A variable in it is kept as written, as in every key of the library's.
        let p = parse("direct_url: ${DATABASE_URL}\nmigrate:\n  schema: create schema ${SCHEMA};\n").unwrap();
        assert_eq!(p.migrate.schema.as_deref(), Some("create schema ${SCHEMA};"));
    }

    #[test]
    fn a_key_the_library_does_not_know_is_an_error_at_its_place() {
        let text = "url: postgres://x/db\ndialect: sqlite\n";
        let e = parse(text).unwrap_err();
        assert!(e.message.starts_with("unknown field `dialect`"), "{}", e.message);
        assert_eq!(&text[e.start..e.end], "dialect");
        // The types section was removed on 2026-10-20: it is a key like any other the library
        // does not know (the loader refuses it before the engine reads the file, with its own
        // message).
        let text = "url: postgres://x/db\ntypes:\n  dates: temporal\n";
        let e = parse(text).unwrap_err();
        assert!(e.message.starts_with("unknown field `types`"), "{}", e.message);
        assert_eq!(&text[e.start..e.end], "types");
        let text = "cli:\n  include: [\"src/**/*.sql\"]\n";
        let e = parse(text).unwrap_err();
        assert_eq!(e.message, "unknown field `cli`: the section said which files reylo generate analyzed, and went with it in 0.8.0; delete it");
        assert_eq!(&text[e.start..e.end], "cli");
        let e = parse("allow_untyped_params: sometimes\n").unwrap_err();
        assert!(e.message.contains("invalid type"), "{}", e.message);
        // The old names have no alias: each is unknown, and its error says what to write instead.
        let e = parse("strict_params: false\n").unwrap_err();
        assert_eq!(e.message, "unknown field `strict_params`: the key is `allow_untyped_params` since 0.8.0, and reads the other way round: write `allow_untyped_params: true` for `strict_params: false`, and delete `strict_params: true`, the default");
        let text = "url: postgres://x/db\nstrict: true\n";
        let e = parse(text).unwrap_err();
        assert_eq!(e.message, "unknown field `strict`: the key is `allow_untyped_params` since 0.8.0, and reads the other way round: write `allow_untyped_params: true` for `strict: false`, and delete `strict: true`, the default");
        assert_eq!(&text[e.start..e.end], "strict");
    }

    #[test]
    fn js_codecs_name_a_typescript_type_per_family() {
        let text = "js:\n  codecs:\n    decimal: number\n    bytes: string\n    date: Temporal.PlainDate\n    time: Temporal.PlainTime\n    datetime: Temporal.PlainDateTime\n    instant: Temporal.Instant\n    duration: Temporal.Duration\n    set: Array\n";
        let p = parse(text).unwrap();
        assert_eq!(p.js.codecs.instant, Some(InstantCodec::Temporal));
        assert_eq!(p.js.codecs.set, Some(SetCodec::Array));
        assert_eq!(
            serde_json::to_value(&p).unwrap(),
            serde_json::json!({ "js": { "codecs": { "decimal": "number", "bytes": "string", "date": "Temporal.PlainDate", "time": "Temporal.PlainTime", "datetime": "Temporal.PlainDateTime", "instant": "Temporal.Instant", "duration": "Temporal.Duration", "set": "Array" } } })
        );
        // A default spelled out is a setting like any other; an empty section reads back as none.
        assert_eq!(serde_json::to_value(parse("js:\n  codecs:\n    set: Set\n    bytes: Uint8Array\n").unwrap()).unwrap(), serde_json::json!({ "js": { "codecs": { "set": "Set", "bytes": "Uint8Array" } } }));
        assert_eq!(serde_json::to_value(parse("js:\n  codecs: {}\n").unwrap()).unwrap(), serde_json::json!({}));
        assert_eq!(serde_json::to_value(parse("js:\n  drivers: [d1, node:sqlite]\n").unwrap()).unwrap(), serde_json::json!({ "js": { "drivers": ["d1", "node:sqlite"] } }));
        assert!(parse("js:\n  drivers: d1\n").is_err());
        // A family or a type the section does not know is an error that names what it takes.
        // A decimal library is named by its package.
        for (library, codec) in [("decimal.js", DecimalCodec::DecimalJs), ("bignumber.js", DecimalCodec::BigNumberJs), ("big.js", DecimalCodec::BigJs)] {
            let p = parse(&format!("js:\n  codecs:\n    decimal: {library}\n")).unwrap();
            assert_eq!(p.js.codecs.decimal, Some(codec));
            assert_eq!(serde_json::to_value(&p).unwrap(), serde_json::json!({ "js": { "codecs": { "decimal": library } } }));
        }
        // A vector's typed array, a geometry's GeoJSON and a network address's library.
        let p = parse("js:\n  codecs:\n    vector: TypedArray\n    geometry: GeoJSON\n    inet: ip-address\n").unwrap();
        assert_eq!((p.js.codecs.vector, p.js.codecs.geometry, p.js.codecs.inet), (Some(VectorCodec::TypedArray), Some(GeometryCodec::GeoJson), Some(InetCodec::IpAddress)));
        assert_eq!(serde_json::to_value(&p).unwrap(), serde_json::json!({ "js": { "codecs": { "vector": "TypedArray", "geometry": "GeoJSON", "inet": "ip-address" } } }));
        let e = parse("js:\n  codecs:\n    vector: Float32Array\n").unwrap_err();
        assert!(e.message.contains("unknown variant `Float32Array`, expected `TypedArray`"), "{}", e.message);
        let e = parse("js:\n  codecs:\n    decimal: Decimal\n").unwrap_err();
        assert!(e.message.contains("unknown variant `Decimal`, expected one of `string`, `number`, `decimal.js`, `bignumber.js`, `big.js`"), "{}", e.message);
        let e = parse("js:\n  codecs:\n    instant: Date\n").unwrap_err();
        assert!(e.message.contains("unknown variant `Date`, expected `string` or `Temporal.Instant`"), "{}", e.message);
        let e = parse("js:\n  codecs:\n    decimal: number\n    interval: Temporal.Duration\n").unwrap_err();
        assert!(e.message.contains("unknown field `interval`"), "{}", e.message);
        // A 64-bit integer is always a bigint.
        let e = parse("js:\n  codecs:\n    int64: string\n").unwrap_err();
        assert!(e.message.contains("unknown field `int64`"), "{}", e.message);
        let e = parse("js:\n  codecs:\n    local_datetime: Temporal.PlainDateTime\n").unwrap_err();
        assert!(e.message.contains("unknown field `local_datetime`"), "{}", e.message);
        let e = parse("js:\n  decode: {}\n").unwrap_err();
        assert!(e.message.contains("unknown field `decode`, expected `codecs`"), "{}", e.message);
    }

    #[test]
    fn a_framework_project_file_reads_with_its_schema_and_api_section() {
        let text = "$schema: https://example.test/reylo.schema.json\nurl: ${DATABASE_URL}\nenv: [.env.local, .env]\napi:\n  authenticators:\n    clerk:\n      jwt:\n        jwks: ${JWKS_URL}\n  codegen:\n    typescript: { out: web/src/api }\n";
        let p = parse(text).unwrap();
        assert_eq!(p.url.as_deref(), Some("${DATABASE_URL}"));
        assert!(p.schema.is_some() && p.api.is_some());
        // Neither `$schema` nor `api` is the host's to read back.
        assert_eq!(serde_json::to_value(&p).unwrap(), serde_json::json!({ "url": "${DATABASE_URL}", "env": [".env.local", ".env"] }));
    }

    #[test]
    fn a_placeholder_in_a_flow_mapping_parses_and_reads_back_as_written() {
        let text = "url: ${DATABASE_URL}\ndirect_url: \"${DIRECT_URL}\"\nenv: [${ENV_FILE}, .env]\napi:\n  authenticators:\n    clerk:\n      jwt: { from: { header: Authorization, scheme: Bearer }, jwks: ${JWKS_URL}, issuer: ${ISSUER} }\n";
        let p = parse(text).unwrap();
        assert_eq!(p.url.as_deref(), Some("${DATABASE_URL}"));
        assert_eq!(p.direct_url.as_deref(), Some("${DIRECT_URL}"));
        assert_eq!(p.env, Some(vec!["${ENV_FILE}".to_string(), ".env".to_string()]));
        assert_eq!(p.api.unwrap()["authenticators"]["clerk"]["jwt"]["jwks"].as_str(), Some("$<JWKS_URL>"), "the api section is its own host's to read");
        // The offsets of an error still point into the text as written.
        let text = "url: ${DATABASE_URL}\napi: { a: ${X} }\ndialect: x\n";
        let e = parse(text).unwrap_err();
        assert_eq!(&text[e.start..e.end], "dialect");
        // A text that writes `$<` itself is read as written.
        assert!(parse("url: $<x>\napi: { a: ${X} }\n").is_err());
    }

    #[test]
    fn reads_and_validates_generators() {
        let text = "generators:\n  zod: [bun, scripts/gen-zod.ts, --out, src/zod.ts]\n  py:\n    command: [uvx, reylo-gen-python]\n    options:\n      out: app/queries.py\n      banner: ${BANNER}\n";
        let p = parse(text).unwrap();
        assert_eq!(p.generators.len(), 2);
        assert_eq!(p.generators["zod"].command(), ["bun", "scripts/gen-zod.ts", "--out", "src/zod.ts"]);
        assert_eq!(p.generators["zod"].options(), None);
        assert_eq!(p.generators["py"].command(), ["uvx", "reylo-gen-python"]);
        assert_eq!(serde_json::to_value(p.generators["py"].options()).unwrap(), serde_json::json!({ "out": "app/queries.py", "banner": "${BANNER}" }));
        // Reserved built-in names and empty commands are refused.
        let e = parse("generators:\n  typescript: [node, gen.js]\n").unwrap_err();
        assert!(e.message.contains("built-in generator"), "{}", e.message);
        let e = parse("generators:\n  rust-sqlx: [node, gen.js]\n").unwrap_err();
        assert!(e.message.contains("built-in generator"), "{}", e.message);
        let e = parse("generators:\n  empty: []\n").unwrap_err();
        assert!(e.message.contains("non-empty command"), "{}", e.message);
        let e = parse("generators:\n  bad:\n    command: []\n").unwrap_err();
        assert!(e.message.contains("non-empty command"), "{}", e.message);
        let e = parse("generators:\n  bad:\n    command: [node, gen.js]\n    unknown: true\n").unwrap_err();
        assert!(e.message.contains("unknown") || e.message.contains("did not match"), "{}", e.message);
        // Error span points into `generators:`, not an earlier occurrence of the same name.
        let text = "url: postgres://localhost/typescript\ngenerators:\n  typescript: [node, gen.js]\n";
        let e = parse(text).unwrap_err();
        assert!(e.start > text.find("generators:").unwrap(), "span {}..{} should be inside generators", e.start, e.end);
        assert_eq!(&text[e.start..e.end], "typescript");
        // `${VAR}` placeholders in mapping keys under `options` survive masking.
        let text = "generators:\n  gen:\n    command: [node, gen.js]\n    options:\n      ${KEY}: ${VAL}\n";
        let p = parse(text).unwrap();
        assert_eq!(serde_json::to_value(p.generators["gen"].options()).unwrap(), serde_json::json!({ "${KEY}": "${VAL}" }));
    }
}
