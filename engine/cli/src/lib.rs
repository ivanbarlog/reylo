//! `reylo`, one program for every database: the analysis engine a language's frontend talks to over
//! standard input and output (`reylo engine <database>`, one JSON request per line, one answer per
//! line), each statement's type descriptor on the command line (`reylo analyze`), and the
//! migrations (`reylo migrate`, `reylo db`, `reylo run`), and each query's Rust module
//! (`reylo generate`). npm's `reylo` command runs it (src/cli.ts), but for
//! `reylo play`, the playground's server, which renders TypeScript and so runs in JavaScript.
//!
//! The binary is [`main`], which a project can also call from a binary of its own, to run the CLI at
//! the version its `Cargo.lock` holds, the same as its `reylo` crate's:
//!
//! ```toml
//! # tools/Cargo.toml
//! [dependencies]
//! reylo-cli = "…"
//! ```
//!
//! ```ignore
//! // tools/src/main.rs
//! fn main() {
//!     reylo_cli::main()
//! }
//! ```
//!
//! With `reylo = "run -q -p tools --"` under `[alias]` in `.cargo/config.toml`, `cargo reylo db push`
//! runs it.

mod analyze;
mod compact_json;
mod generators;
mod lint;
mod lsp;
mod matched;
mod scans;
mod typescript;
mod yaml;

use reylo_engine::project::{self, Project};
use reylo_migrate::Options;
use std::collections::HashMap;
use std::io::IsTerminal;
use std::path::Path;

/// The CLI page's own block (site/content/docs/cli.mdx), which shows the Rust lines only where the
/// docs show Rust. `engine` and `lsp` are left out: a language's tooling runs them, not a person.
const USAGE: &str = "Usage: reylo <command> [flags]

Commands:
  analyze <paths>          Print the types Reylo infers for each statement
    --sql <statement>      Analyze this statement instead of files
    --url <url>            Use this database instead of the project's
    --format <format>      json (the default), yaml or typescript
    --format rust          Print each statement's Rust module for sqlx
  lint <paths>             Find filters and joins without an index
    --url <url>            Use this database instead of the project's
  generate [generator]     Run generators from .reylo.yaml, or a built-in generator
    --out <file>           The file to write (built-in generators)
    --url <url>            Use this database instead of the project's
  migrate <command>        Write, check and run migrations
  db <command>             Push, reset, wipe or print a development database
  run <sql>                Run SQL as written, recording nothing
    --file <path>          Run a file's SQL too, after the text
    --url <url>            Use this database instead of the project's
  play                     Serve the playground on this machine
    --port <n>             The port, 4983 by default
    --no-open              Leave the browser closed

Flags:
  -h, --help               Print this help
  --version                Print the version";

pub(crate) const GENERATE_USAGE: &str = "Usage: reylo generate [<name>] [<file.sql | directory | 'glob'> ...] [--url <url>]
       reylo generate <typescript | rust-sqlx> [<file.sql | directory | 'glob'> ...] --out <file>

Runs generators configured under `generators:` in .reylo.yaml, or a built-in generator.

Generators:
  typescript                Each query as an export, with .run() and its types; runs from the
                            reylo npm package, which the file imports
  rust-sqlx                 Query, Row and .run() on sqlx, as #[reylo::query] writes them, for
                            the crate's reylo dependency

Third-party generators (configured in .reylo.yaml):
  generators:
    zod: [\"node\", \"scripts/gen-zod.ts\", \"--out\", \"src/zod.ts\"]

With no generator name, `reylo generate` runs every generator declared under `generators:`.
Passing paths or globs scopes the `queries` array to matching .sql files and sets `scoped: true`.
Each generator receives a one-shot NDJSON JSON-RPC 2.0 `generate` request on stdin carrying the
database `schema` and analyzed `queries`, writes its own files, and replies with one JSON-RPC
response line on stdout. Exits with 1 when any statement or generator fails.";

const RUN_USAGE: &str = "Usage: reylo run \"<sql>\"… [--file <path>]…

Runs SQL as written, inline and from each --file (-f), in order, without recording it in the
migrations' history. A statement that returns rows prints the first 50 as a table, and how many
more. It runs on the project's database; --url names another.";

const MIGRATE_USAGE: &str = "Usage: reylo migrate <command> [flags]

Commands:
  init                     Start migrations from this database
    --schema <name>        A schema to read; repeat for more (Postgres; all by default)
  new <name>               Write the next migration, from schema.sql or this database
    --drop <names>         Allow dropping these tables, columns or partitions
    --rename <old>=<new>   Mark a table or column as renamed
    --blocking             Allow a statement that blocks writes while it reads every row
    --no-strict-checks     Skip the pre-check before split Postgres check constraints
  dev                      Apply pending migrations, rewinding if needed (may drop data), and write the lock
  deploy                   Run what the lock lists, with no shadow database
    --dry-run              Try it on a shadow database, without running it here
      -- <command>         Then run the command, such as your build, typed against that shadow
  status                   Check that this database and the files are in step
  lock                     Write the lock from this database's history
  release                  Free this database from an interrupted run (Aurora DSQL, Turso Cloud)
  history push             Record the migrations this database's schema has
  history pull             Write the migrations this database ran into files

Flags:
  --url <url>              Use this database instead of direct_url
  --json                   Print the result as one JSON object
  -h, --help               Print this help";

const DB_USAGE: &str = "Usage: reylo db <command> [flags]

Commands:
  push                     Sync this database with schema.sql (may drop data)
    --drop <names>         Allow dropping these tables, columns or partitions
    --rename <old>=<new>   Mark a table or column as renamed
    --force                Allow every drop
    --watch                Push again on each save
  reset                    Rebuild this database from the migrations
  wipe                     Delete every row, keeping the schema
  introspect               Print this database's schema as SQL
    --schema <name>        A schema to read; repeat for more (Postgres; all by default)

Flags:
  --url <url>              Use this database instead of direct_url
  --json                   Print the result as one JSON object
  -h, --help               Print this help";

/// A group's help: `reylo migrate`'s or `reylo db`'s, or with none, `reylo`'s own.
fn usage(group: &str) -> &'static str {
    match group {
        "db" => DB_USAGE,
        "migrate" => MIGRATE_USAGE,
        _ => USAGE,
    }
}

/// Every command of those groups, as it's typed.
const COMMANDS: [&str; 13] = ["migrate init", "migrate new", "migrate dev", "migrate deploy", "migrate status", "migrate lock", "migrate release", "migrate history push", "migrate history pull", "db push", "db reset", "db wipe", "db introspect"];

/// Names another tool gives these commands, and the one each is here.
const ALSO_KNOWN_AS: [(&str, &str); 3] = [("create", "migrate new"), ("generate", "migrate new"), ("pull", "db introspect")];

/// A help as a terminal shows it: its headings bold, each command cyan, each flag yellow and what it
/// takes dim. Piped, it is the text alone.
fn painted_usage(group: &str) -> String {
    use reylo_migrate::commands::paint;
    let name = regex::Regex::new(r"^(\s+)(--?[a-z-]+(?:, --[a-z-]+)?(?: [a-z]+)?|[a-z][a-z -]*?)( [<\[]\S+)?(\s{2}.*)$").unwrap();
    let lines = usage(group).lines().map(|line| {
        if let Some(rest) = line.strip_prefix("Usage: ") {
            return format!("{} {rest}", paint("bold", "Usage:"));
        }
        if !line.starts_with(' ') && line.ends_with(':') {
            return paint("bold", line);
        }
        let Some(c) = name.captures(line) else { return line.to_string() };
        let style = if c[2].starts_with('-') { "yellow" } else { "cyan" };
        let takes = c.get(3).map_or(String::new(), |t| paint("dim", t.as_str()));
        format!("{}{}{takes}{}", &c[1], paint(style, &c[2]), &c[4])
    });
    lines.collect::<Vec<_>>().join("\n")
}

/// The arguments after a command: flags with values, lists, switches and the rest.
#[derive(Default)]
struct Args {
    values: HashMap<String, String>,
    schemas: Vec<String>,
    files: Vec<String>,
    drops: Vec<String>,
    renames: Vec<(String, String)>,
    switches: Vec<String>,
    rest: Vec<String>,
}

/// The names a `--drop` value lists, split at each comma outside a quoted name, as a name with a
/// comma in it is written: `public."net.price,usd",tags`.
fn drop_names(value: &str) -> Vec<String> {
    let (mut out, mut name, mut quote) = (Vec::new(), String::new(), None::<char>);
    for ch in value.chars() {
        match (quote, ch) {
            (None, ',') => out.push(std::mem::take(&mut name)),
            (None, '"' | '`') => {
                quote = Some(ch);
                name.push(ch);
            }
            (Some(q), _) if ch == q => {
                quote = None;
                name.push(ch);
            }
            _ => name.push(ch),
        }
    }
    out.push(name);
    out.into_iter().map(|n| n.trim().to_string()).filter(|n| !n.is_empty()).collect()
}

fn parse(args: &[String]) -> Result<Args, String> {
    let mut out = Args::default();
    let mut k = 0;
    while k < args.len() {
        let a = &args[k];
        // A flag's value may follow an `=`: --url=<url>, --rename=<old>=<new>.
        let (a, inline) = match a.split_once('=') {
            Some((flag, v)) if flag.starts_with("--") => (flag, Some(v.to_string())),
            _ => (a.as_str(), None),
        };
        let mut value = || -> Result<String, String> {
            if let Some(v) = &inline {
                return Ok(v.clone());
            }
            k += 1;
            args.get(k).filter(|v| !v.starts_with("--")).cloned().ok_or_else(|| format!("{a} needs a value"))
        };
        match a {
            "--url" => {
                let v = value()?;
                out.values.insert(a[2..].to_string(), v);
            }
            "--schema" => out.schemas.push(value()?),
            "--file" | "-f" => out.files.push(value()?),
            "--drop" => out.drops.extend(drop_names(&value()?)),
            "--rename" => {
                let v = value()?;
                let (old, new) = v.split_once('=').ok_or_else(|| format!("--rename takes <old name>=<new name>, a table as users=accounts or a column as users.bio=about, not {v}"))?;
                out.renames.push((old.trim().to_string(), new.trim().to_string()));
            }
            s if s.starts_with("--") => out.switches.push(args[k][2..].to_string()),
            _ => out.rest.push(args[k].clone()),
        }
        k += 1;
    }
    Ok(out)
}

/// The project's settings for these commands, `--url` over the file; each needs a database.
/// `schema` is how the command reads the project's schema ([`SchemaRead`]).
fn settings(args: &Args, schema: SchemaRead) -> Result<Options, String> {
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let project = Project::resolve(&cwd, environment())?;
    let url = match args.values.get("url") {
        Some(url) => url.clone(),
        None => project.type_check_url().unwrap_or_default().map(|(url, _)| url).unwrap_or_default(),
    };
    if url.is_empty() {
        return Err("no database: set direct_url in .reylo.yaml, or DATABASE_URL".into());
    }
    let dialect = reylo_migrate::Dialect::of_url(&url).map_err(|e| e.message)?;
    reylo_migrate::exclude::check(&project.config.migrate.exclude, dialect)?;
    let shadow_url = project.config.shadow_url.as_deref().map(|u| project.expand("shadow_url", u)).transpose()?;
    // The project's own files, in the directory `dir` names (`reylo`).
    let home = project.root.join(project.config.dir.as_deref().unwrap_or("reylo"));
    let schema_sql = home.join("schema.sql");
    Ok(Options {
        url,
        shadow_url,
        dir: home.join("migrations"),
        declared: declared(&project, &cwd, &schema_sql, schema)?,
        schema: schema_sql,
        lock: home.join(reylo_migrate::lock::LOCK),
        cache: home.join(".cache"),
        root: project.root.clone(),
        embedded: None,
        exclude: project.config.migrate.exclude.clone(),
        strict_checks: project.config.migrate.strict_checks.unwrap_or(true),
    })
}

/// How a command reads the project's schema.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SchemaRead {
    /// It holds the migrations to the schema, so it reads it, running its commands.
    Always,
    /// A deploy: it holds the schema to the lock where reading it runs no command, and never runs one.
    WithoutCommands,
    /// It doesn't read the schema at all.
    Never,
}

/// The schema the project file's `migrate.schema` declares, refused beside a `schema.sql`, so that a
/// project's schema has one source. Each read resolves the project file again, as it then reads,
/// which `db push --watch` makes once for each run.
fn declared(project: &Project, cwd: &Path, schema_sql: &Path, mode: SchemaRead) -> Result<Option<std::sync::Arc<reylo_migrate::Declared>>, String> {
    if project.config.migrate.schema.is_none() {
        return Ok(None);
    }
    let file = project.file.clone().unwrap_or_else(|| project.root.join(".reylo.yaml"));
    let shown = |p: &Path| p.strip_prefix(cwd).unwrap_or(p).to_string_lossy().replace('\\', "/");
    let both = format!("{} sets migrate.schema, and {} is here too: the schema is declared in one place, so delete {1}, or take migrate.schema out of {0}", shown(&file), shown(schema_sql));
    if schema_sql.exists() {
        return Err(both);
    }
    let runs = project.migrate_schema_runs();
    if mode == SchemaRead::Never || (mode == SchemaRead::WithoutCommands && runs) {
        return Ok(Some(std::sync::Arc::new(reylo_migrate::Declared::unread(file, runs))));
    }
    // A deploy reads the schema of plain SQL the file it parsed declares, never the file as it
    // reads later, which could run a command.
    if mode == SchemaRead::WithoutCommands {
        let read = project.migrate_schema().and_then(|t| t.ok_or_else(|| "The project file no longer sets migrate.schema".to_string()));
        return Ok(Some(std::sync::Arc::new(reylo_migrate::Declared::new(file, false, move || read.clone()))));
    }
    let (cwd, read_cwd, schema_sql) = (cwd.to_path_buf(), cwd.to_path_buf(), schema_sql.to_path_buf());
    let declared = reylo_migrate::Declared::new(file, runs, move || {
        // A schema.sql that appeared since the command started is refused as at its start.
        if schema_sql.exists() {
            return Err(both.clone());
        }
        let project = Project::resolve(&read_cwd, environment())?;
        project.migrate_schema()?.ok_or_else(|| "The project file no longer sets migrate.schema".to_string())
    })
    .probed(move || Project::resolve(&cwd, environment()).is_ok_and(|p| p.migrate_schema_runs()));
    Ok(Some(std::sync::Arc::new(declared)))
}

/// The process environment, a variable that isn't UTF-8 read lossily, as `reylo analyze` reads it.
fn environment() -> std::collections::HashMap<String, String> {
    std::env::vars_os().map(|(name, value)| (name.to_string_lossy().into_owned(), value.to_string_lossy().into_owned())).collect()
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread().enable_all().build().expect("a runtime")
}

/// A command's line on stdout, clear of the spinner's.
fn print(line: &str) {
    reylo_migrate::terminal::println(line);
}

fn eprint(line: &str) {
    reylo_migrate::terminal::eprintln(line);
}

/// A command that isn't one, said on stderr with exit 2; with `--json`, as the one JSON object every
/// command prints, `extra` (the usage) left out.
fn usage_error(group: &str, args: &[String], message: &str, extra: &str) -> i32 {
    if args.iter().take_while(|a| *a != "--").any(|a| a == "--json") {
        let named: Vec<&str> = args.iter().take_while(|a| !a.starts_with('-')).map(String::as_str).collect();
        let out = serde_json::json!({ "command": format!("reylo {group} {}", named.join(" ")).trim_end(), "ok": false, "exit": 2, "error": message, "log": [] });
        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
    } else {
        eprintln!("{message}{extra}");
    }
    2
}

/// The commands of `reylo migrate` and `reylo db`; with `--json`, a command refused before it starts
/// is one JSON object too.
fn group_command(group: &str, args: &[String]) -> Result<i32, String> {
    let result = group_command_checked(group, args);
    match result {
        Err(e) if args.iter().take_while(|a| *a != "--").any(|a| a == "--json") => {
            let named: Vec<&str> = args.iter().take_while(|a| !a.starts_with('-')).map(String::as_str).collect();
            let out = serde_json::json!({ "command": format!("reylo {group} {}", named.join(" ")).trim_end(), "ok": false, "exit": 1, "error": e, "log": [] });
            println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
            Ok(1)
        }
        other => other,
    }
}

fn group_command_checked(group: &str, args: &[String]) -> Result<i32, String> {
    if args.is_empty() || args[0] == "help" || args.iter().take_while(|a| *a != "--").any(|a| matches!(a.as_str(), "--help" | "-h")) {
        println!("{}", painted_usage(group));
        return Ok(0);
    }
    // The words that name the command: `migrate history` takes one more.
    let words = if group == "migrate" && args[0] == "history" { args.len().min(2) } else { 1 };
    let command = format!("{group} {}", args[..words].join(" "));
    if group == "migrate" && args[0] == "history" && !COMMANDS.contains(&command.as_str()) {
        let message = match args.get(1).filter(|a| !a.starts_with('-')) {
            Some(word) => format!("reylo migrate history has no {word}: it takes push or pull"),
            None => "reylo migrate history takes push or pull".to_string(),
        };
        return Ok(usage_error(group, args, &message, ""));
    }
    if !COMMANDS.contains(&command.as_str()) {
        // A command of another group, whose names are near each other's, is named.
        let word = args[words - 1].as_str();
        let mut theirs: Vec<String> = COMMANDS.iter().filter(|c| c.rsplit(' ').next() == Some(word) && **c != command).map(|c| format!("reylo {c}")).collect();
        if theirs.is_empty() {
            theirs = ALSO_KNOWN_AS.iter().filter(|(name, _)| *name == word).map(|(_, c)| format!("reylo {c}")).collect();
        }
        if !theirs.is_empty() {
            return Ok(usage_error(group, args, &format!("reylo {group} has no {word}: it's {}", theirs.join(", or ")), ""));
        }
        return Ok(usage_error(group, args, &format!("reylo {group} has no command {word} (reylo {group} --help lists them)"), ""));
    }
    let command = command.as_str();
    // What follows `--` is a command to run, not flags: `deploy --dry-run -- next build`.
    let (flags, then) = match args[words..].iter().position(|a| a == "--") {
        Some(k) => (&args[words..words + k], Some(&args[words + k + 1..])),
        None => (&args[words..], None),
    };
    let parsed = parse(flags)?;
    let has = |s: &str| parsed.switches.iter().any(|x| x == s);
    // What a command doesn't take is refused, never passed over: deploy --dev must not run deploy, and
    // db reset --force must not seem to have overridden anything.
    let takes: &[&str] = match command {
        "db push" => &["watch", "force"],
        "migrate deploy" => &["dry-run"],
        "migrate new" => &["blocking", "strict-checks", "no-strict-checks"],
        _ => &[],
    };
    let short = args[..words].join(" ");
    let refused = |flag: &str| Ok(usage_error(group, args, &format!("reylo {group} {short} doesn't take {flag} (reylo {group} --help)"), ""));
    // Every command takes --json, but for one that runs until it's stopped.
    if let Some(flag) = parsed.switches.iter().find(|s| *s != "json" && !takes.contains(&s.as_str())) {
        return refused(&format!("--{flag}"));
    }
    let json = has("json");
    if let Some(then) = then {
        if command != "migrate deploy" || !has("dry-run") {
            return Ok(usage_error(group, args, &format!("reylo {group} {short} runs no command after --: reylo migrate deploy --dry-run -- <command> does"), ""));
        }
        if then.is_empty() {
            return Ok(usage_error(group, args, "-- needs the command to run on the shadow database, as reylo migrate deploy --dry-run -- next build", ""));
        }
        if json {
            return Ok(usage_error(group, args, "reylo migrate deploy --dry-run -- <command> prints the command's output, so it can't print one JSON object", ""));
        }
    }
    if json && has("watch") {
        return Ok(usage_error(group, args, "reylo db push --watch runs until it's stopped, so it can't print one JSON object", ""));
    }
    if has("strict-checks") && has("no-strict-checks") {
        return Ok(usage_error(group, args, "reylo migrate new takes --strict-checks or --no-strict-checks, not both", ""));
    }
    if !matches!(command, "migrate new" | "db push") && !parsed.drops.is_empty() {
        return refused("--drop");
    }
    if !matches!(command, "migrate new" | "db push") && !parsed.renames.is_empty() {
        return refused("--rename");
    }
    if !matches!(command, "migrate init" | "db introspect") && !parsed.schemas.is_empty() {
        return refused("--schema");
    }
    if !parsed.files.is_empty() {
        return refused("--file");
    }
    if let Some(word) = parsed.rest.get(if command == "migrate new" { 1 } else { 0 }) {
        return refused(word);
    }
    if !json {
        let mut sql = None;
        // Introspect's stdout is its SQL alone, for a redirect: what it says goes to stderr.
        let code = if command == "db introspect" { run_group(command, &parsed, then, &mut eprint, &mut sql) } else { run_group(command, &parsed, then, &mut print, &mut sql) };
        // The schema alone on stdout, so that it can be saved with a redirect.
        if let Some(sql) = sql {
            print!("{sql}");
        }
        return code;
    }
    // With --json, one JSON object on stdout: whether it succeeded, each refusal with its code, what
    // the command found (status's rows), and every line it would have printed, plain.
    reylo_migrate::commands::set_color(false);
    reylo_migrate::terminal::set_spinner(false);
    reylo_migrate::commands::set_json(true);
    let mut lines: Vec<String> = Vec::new();
    let mut sql = None;
    let outcome = run_group(command, &parsed, None, &mut |l: &str| lines.push(l.to_string()), &mut sql);
    let named = if command == "migrate deploy" && has("dry-run") { "migrate deploy --dry-run".to_string() } else { command.to_string() };
    let mut out = serde_json::json!({ "command": format!("reylo {named}") });
    let (code, error) = match outcome {
        Ok(code) => (code, None),
        Err(e) => (1, Some(e)),
    };
    out["ok"] = (code == 0).into();
    out["exit"] = code.into();
    if let Some(e) = error {
        out["error"] = e.into();
    }
    let problems = reylo_migrate::commands::reported();
    if !problems.is_empty() {
        out["problems"] = problems.into();
    }
    if let Some(result) = reylo_migrate::commands::result() {
        out["result"] = result;
    }
    if let Some(sql) = sql {
        out["sql"] = sql.into();
    }
    out["log"] = lines.into();
    println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
    Ok(code)
}

/// Runs one command of `reylo migrate` or `reylo db`, its flags checked, and `then`, the command after
/// `--` that `deploy --dry-run` runs on its shadow; `db introspect`'s SQL goes to `sql`, for the caller
/// to print.
fn run_group(command: &str, parsed: &Args, then: Option<&[String]>, log: reylo_migrate::commands::Log<'_>, sql: &mut Option<String>) -> Result<i32, String> {
    let has = |s: &str| parsed.switches.iter().any(|x| x == s);
    // The commands that hold the migrations to the schema read it; a deploy runs none of
    // `migrate.schema`'s commands where it runs, and the rest don't read it.
    let schema = match command {
        "migrate new" | "migrate dev" | "migrate status" | "migrate lock" | "migrate history push" | "db push" => SchemaRead::Always,
        "migrate deploy" if has("dry-run") => SchemaRead::Always,
        "migrate deploy" => SchemaRead::WithoutCommands,
        _ => SchemaRead::Never,
    };
    let opts = settings(parsed, schema)?;
    // A run holds a session, which a transaction pooler shares out; `reylo run` holds none.
    for (url, key) in std::iter::once((&opts.url, "direct_url")).chain(opts.shadow_url.as_ref().map(|u| (u, "shadow_url"))) {
        if let Some(refusal) = reylo_migrate::db::transaction_pooler(url, key) {
            return Err(refusal);
        }
    }
    // The home directory is no project's (project.rs), so nothing makes one there.
    if matches!(command, "migrate init" | "migrate history pull") && project::is_home(&opts.root, &environment()) {
        return Err(format!("{} won't write into your home directory: run it in your project's directory", command.trim_start_matches("migrate ")));
    }
    // These start from the database; the rest need a project to work on.
    if !matches!(command, "migrate init" | "migrate history pull" | "migrate release" | "db introspect" | "db wipe") && !opts.schema.exists() && !opts.dir.exists() {
        let home = opts.schema.parent().unwrap_or(&opts.root);
        return Err(format!("no {}/ directory here: start one with reylo migrate init, or set dir in .reylo.yaml", home.strip_prefix(&opts.root).unwrap_or(home).display()));
    }
    // A declared schema is read before any database is opened, and a schema that can't be read is
    // the command's refusal.
    // `--watch` reads it afresh for each run.
    if let (Some(declared), false) = (&opts.declared, has("watch")) {
        declared.read()?;
    }
    // The development commands change a database in ways no deploy wants.
    let in_ci = ci(std::env::var_os("CI").as_deref());
    let mut log = log;
    let rt = runtime();
    let result = rt.block_on(reylo_migrate::exclude::scope(opts.exclude.clone(), async {
        match command {
            "migrate init" => reylo_migrate::init(&opts, &parsed.schemas, &mut log).await,
            "migrate new" => {
                let strict_checks = if has("no-strict-checks") {
                    Some(false)
                } else if has("strict-checks") {
                    Some(true)
                } else {
                    None
                };
                let choices = reylo_migrate::Choices { drop: parsed.drops.clone(), rename: parsed.renames.clone(), blocking: has("blocking"), strict_checks };
                reylo_migrate::create(&opts, parsed.rest.first().map(String::as_str).unwrap_or_default(), &choices, &mut log).await
            }
            "migrate history push" => reylo_migrate::history_push(&opts, &mut log).await,
            "migrate history pull" => reylo_migrate::history_pull(&opts, &mut log).await,
            "migrate status" => reylo_migrate::status(&opts, &mut log).await,
            "migrate lock" => reylo_migrate::lock_from_history(&opts, &mut log).await,
            "migrate release" => reylo_migrate::release_database(&opts, &mut log).await,
            "migrate dev" => reylo_migrate::dev(&opts, in_ci, &mut log).await,
            "migrate deploy" if has("dry-run") => reylo_migrate::dry_run_then(&opts, then, &mut log).await,
            "migrate deploy" => reylo_migrate::deploy(&opts, &mut log).await,
            "db push" => {
                let push = reylo_migrate::Push { choices: reylo_migrate::Choices { drop: parsed.drops.clone(), rename: parsed.renames.clone(), ..Default::default() }, force: has("force") };
                if has("watch") {
                    reylo_migrate::db_push_watch(&opts, in_ci, &push, None, &mut log).await
                } else {
                    reylo_migrate::db_push(&opts, in_ci, &push, &mut log).await
                }
            }
            // Coloured only where stdout is a terminal, so never with --json.
            "db introspect" => reylo_migrate::db_introspect(&opts, &parsed.schemas, &mut log).await.map(|text| match text {
                Ok(text) => {
                    *sql = Some(reylo_migrate::terminal::highlight(&text, reylo_migrate::Dialect::of_url(&opts.url).unwrap_or(reylo_migrate::Dialect::Postgres)));
                    0
                }
                Err(code) => code,
            }),
            "db reset" => reylo_migrate::db_reset(&opts, in_ci, &mut log).await,
            "db wipe" => reylo_migrate::db_wipe(&opts, in_ci, &mut log).await,
            other => Err(reylo_migrate::Error::new(format!("unknown command {other}"))),
        }
    }));
    result.map_err(|e| e.message)
}

/// Whether `CI` says this is CI: set, to anything but empty, `false` or `0`, which say it isn't.
fn ci(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|v| !(v.is_empty() || v.eq_ignore_ascii_case("false") || v == "0"))
}

/// `reylo generate [generator] [paths...] [--url <url>] [--out <file>]`.
fn generate_command(args: &[String]) -> i32 {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{GENERATE_USAGE}");
        return 0;
    }
    if let Some("typescript") = args.first().map(String::as_str) {
        eprintln!("reylo generate: the typescript generator runs from the reylo npm package: npx reylo generate typescript");
        return 2;
    }
    if args.first().map(String::as_str) != Some("rust-sqlx") {
        return generators::run(args);
    }
    if !args[1..].iter().any(|a| a == "--out" || a == "-o" || a.starts_with("--out=")) {
        eprintln!("reylo generate: name the file to write with --out, as --out src/queries.rs (reylo generate --help)");
        return 2;
    }
    let mut builder = reylo_build::generate::rust_sqlx();
    let mut rest = args[1..].iter();
    while let Some(arg) = rest.next() {
        if arg == "--out" || arg == "-o" {
            match rest.next() {
                Some(file) => builder = builder.out(file),
                None => {
                    eprintln!("reylo generate: --out takes a file");
                    return 2;
                }
            }
        } else if let Some(file) = arg.strip_prefix("--out=") {
            builder = builder.out(file);
        } else if arg.starts_with('-') {
            eprintln!("reylo generate: unknown option {arg} (reylo generate --help)");
            return 2;
        } else {
            builder = builder.input(arg);
        }
    }
    use reylo_migrate::commands::paint;
    let cwd = std::env::current_dir().unwrap_or_default();
    match builder.run() {
        Ok(written) => {
            for file in &written {
                let path = file.path.strip_prefix(&cwd).unwrap_or(&file.path).display();
                if file.changed {
                    println!("{} Wrote {path}", paint("green", "✓"));
                } else {
                    println!("{}", paint("dim", &format!("» No change to {path}")));
                }
            }
            0
        }
        Err(e) => {
            for line in e.to_string().lines() {
                eprintln!("{} {line}", paint("bold red", "✗"));
            }
            1
        }
    }
}

fn run_command(args: &[String]) -> Result<i32, String> {
    if args.is_empty() || args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{RUN_USAGE}");
        return Ok(0);
    }
    let parsed = parse(args)?;
    if let Some(flag) = parsed.switches.first() {
        eprintln!("reylo run doesn't take --{flag} (reylo run --help)");
        return Ok(2);
    }
    if !parsed.drops.is_empty() || !parsed.renames.is_empty() || !parsed.schemas.is_empty() {
        return Err("takes only SQL, --file and --url".into());
    }
    let opts = settings(&parsed, SchemaRead::Never)?;
    let mut items: Vec<(String, String)> = parsed.rest.iter().map(|sql| (if sql.chars().count() > 60 { format!("{}…", sql.chars().take(57).collect::<String>()) } else { sql.clone() }, sql.clone())).collect();
    for f in &parsed.files {
        let sql = std::fs::read_to_string(Path::new(f)).map_err(|e| if e.kind() == std::io::ErrorKind::NotFound { format!("no file {f}") } else { format!("can't read {f}: {}", e.kind()) })?;
        items.push((f.clone(), sql));
    }
    if items.is_empty() {
        println!("{RUN_USAGE}");
        return Ok(2);
    }
    let mut log = print;
    runtime().block_on(reylo_migrate::exclude::scope(opts.exclude.clone(), reylo_migrate::run_sql(&opts, &items, &mut log))).map_err(|e| e.message)
}

fn engine_command(args: &[String]) -> i32 {
    let call = args.get(1).map(String::as_str) == Some("call");
    match args.first().map(String::as_str) {
        Some("postgres") => reylo_engine::serve(reylo_engine::postgres::Postgres::default(), call),
        Some("mysql") => reylo_engine::serve(reylo_engine::mysql::Mysql::default(), call),
        Some("sqlite") => reylo_engine::serve(reylo_engine::sqlite::Sqlite::default(), call),
        Some("sqlserver") => reylo_engine::serve(reylo_engine::sqlserver::Sqlserver::default(), call),
        Some("clickhouse") => reylo_engine::serve(reylo_engine::clickhouse::Clickhouse::default(), call),
        other => {
            eprintln!("reylo engine: name a database: postgres, mysql, sqlite, clickhouse or sqlserver{}", other.map(|o| format!(" (not {o})")).unwrap_or_default());
            return 2;
        }
    }
    0
}

/// Runs the `reylo` command on the process's arguments, and exits with its status. In a Rust
/// project whose `Cargo.lock` locks another version of the `reylo` crate, it runs that version's
/// binary instead (`matched`).
pub fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(code) = matched::elsewhere(&args) {
        std::process::exit(code);
    }
    reylo_migrate::commands::set_color(std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none());
    // A spinner repaints its line on stderr, so it needs a terminal there that can, and none at all
    // where stdout goes elsewhere: a redirect or a pipe takes the output alone, as it always was.
    reylo_migrate::terminal::set_spinner(std::io::stdout().is_terminal() && std::io::stderr().is_terminal() && std::env::var("TERM").map_or(true, |t| t != "dumb"));
    let code = match args.first().map(String::as_str) {
        None | Some("--help" | "-h" | "help") => {
            println!("{}", painted_usage("reylo"));
            0
        }
        Some("--version" | "-V") => {
            println!("reylo {}", env!("CARGO_PKG_VERSION"));
            0
        }
        Some("analyze") => analyze::run(&args[1..]),
        Some("lint") => lint::run(&args[1..]),
        Some("lsp") => lsp::run(&args[1..]),
        Some("engine") => engine_command(&args[1..]),
        // The shell a project file's `$(command)` runs in on Windows, for the type check's TypeScript
        // side: plumbing, as `engine` and `lsp` are.
        #[cfg(windows)]
        Some("shell") if args.get(1).is_some_and(|a| a == "-c") && args.len() == 3 => reylo_engine::shell::run(&args[2]),
        Some("play") => {
            eprintln!("reylo play: the playground runs from the reylo npm package: npx reylo play");
            2
        }
        Some("generate") => generate_command(&args[1..]),
        Some(group @ ("migrate" | "db")) => group_command(group, &args[1..]).unwrap_or_else(|e| {
            eprintln!("reylo {group}: {e}");
            1
        }),
        Some("run") => run_command(&args[1..]).unwrap_or_else(|e| {
            eprintln!("reylo run: {e}");
            1
        }),
        Some(other) => {
            eprintln!("reylo: unknown command {other}\n\n{USAGE}");
            2
        }
    };
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::{ci, drop_names, painted_usage, usage, COMMANDS};

    #[test]
    fn a_drop_list_splits_at_commas_outside_quoted_names() {
        assert_eq!(drop_names(r#"public.events."net.price,usd",archive.events."net.price,usd""#), [r#"public.events."net.price,usd""#, r#"archive.events."net.price,usd""#]);
        assert_eq!(drop_names("users.bio, tags,,"), ["users.bio", "tags"]);
        assert_eq!(drop_names("t.`a,b`,t.c"), ["t.`a,b`", "t.c"]);
    }

    #[test]
    fn ci_is_any_value_but_empty_false_or_0() {
        for (value, is) in [(None, false), (Some(""), false), (Some("false"), false), (Some("FALSE"), false), (Some("False"), false), (Some("0"), false), (Some("true"), true), (Some("1"), true), (Some("yes"), true), (Some("woodpecker"), true)] {
            assert_eq!(ci(value.map(std::ffi::OsStr::new)), is, "CI={value:?}");
        }
    }

    #[test]
    fn the_help_is_its_text_when_nothing_paints_it() {
        for group in ["migrate", "db", "reylo"] {
            assert_eq!(painted_usage(group), usage(group));
        }
    }

    #[test]
    fn each_group_lists_its_own_commands() {
        for command in COMMANDS {
            let (group, name) = command.split_once(' ').unwrap();
            let help = usage(group);
            assert!(help.contains(&format!("  {name}  ")) || help.contains(&format!("  {name} <")), "{command}");
            let other = usage(if group == "db" { "migrate" } else { "db" });
            assert!(!other.contains(&format!("  {name}  ")) && !other.contains(&format!("  {name} <")), "{command} is in the other group's help");
        }
    }
}
