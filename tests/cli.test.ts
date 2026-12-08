// The `reylo` command, src/cli.ts: the native binary run with the command's arguments, standard
// streams and exit code, and `reylo play`, which runs in JavaScript.
import { test } from "node:test";
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { DatabaseSync } from "node:sqlite";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createInterface } from "node:readline";
import type { TableType } from "../spec/index.ts";

const CLI = join(import.meta.dirname, "..", "src", "cli.ts");
const VERSION = (JSON.parse(readFileSync(join(import.meta.dirname, "..", "package.json"), "utf8")) as { version: string }).version;
// A child's environment is PATH alone, and REYLO_ENGINE_PATH where it names the engine, as on CI; without it, the child takes this checkout's cargo build.
const ENV = { PATH: process.env.PATH, ...(process.env.REYLO_ENGINE_PATH ? { REYLO_ENGINE_PATH: process.env.REYLO_ENGINE_PATH } : {}) };

function reylo(cwd: string, args: string[], options: { env?: Record<string, string>; input?: string } = {}) {
  const r = spawnSync(process.execPath, [CLI, ...args], { cwd, encoding: "utf8", input: options.input, env: { ...ENV, ...options.env } });
  return { status: r.status, out: r.stdout, err: r.stderr };
}

/** A package whose `.env` names a SQLite database of one table. */
function project(): string {
  const root = mkdtempSync(join(tmpdir(), "reylo-cli-"));
  writeFileSync(join(root, "package.json"), "{}");
  writeFileSync(join(root, ".env"), "DATABASE_URL=file:./app.db\n");
  const db = new DatabaseSync(join(root, "app.db"));
  db.exec("create table users (id integer primary key, name text not null)");
  db.close();
  return root;
}

test("the reylo command runs the binary with its arguments, standard input and exit code", () => {
  const root = project();
  const version = reylo(root, ["--version"]);
  assert.deepEqual(version, { status: 0, out: `reylo ${VERSION}\n`, err: "" });
  const typed = reylo(root, ["analyze", "-", "--format", "json"], { input: "select name from users where id = :id" });
  assert.equal(typed.status, 0, typed.err);
  const [line] = typed.out.trim().split("\n").map((l) => JSON.parse(l) as { result: TableType });
  assert.deepEqual([line!.result.columns.map((c) => c.name), line!.result.cardinality], [["name"], "at_most_one"]);
  // A statement with a diagnostic exits with 1, as the binary does.
  assert.equal(reylo(root, ["analyze", "--sql", "select nope from users"]).status, 1);
  const unknown = reylo(root, ["frobnicate"]);
  assert.equal(unknown.status, 2);
  assert.match(unknown.err, /^reylo: unknown command frobnicate\n\nUsage: reylo <command>/);
});

test("the migration commands and reylo run are the binary's, with their output and exit codes", () => {
  const root = project();
  const help = reylo(root, ["--help"]);
  assert.equal(help.status, 0, help.err);
  for (const usage of ["  migrate <command>", "  db <command>", "  run <sql>"]) assert.ok(help.out.includes(usage), usage);
  // Plumbing a language's tooling runs is no command of a person's.
  assert.doesNotMatch(help.out, /\n  (engine|lsp)\b/);
  const migrate = reylo(root, ["migrate", "--help"]);
  assert.equal(migrate.status, 0, migrate.err);
  assert.match(migrate.out, /^Usage: reylo migrate <command> \[flags\]\n/);
  assert.match(migrate.out, /\n  history push  /);
  assert.doesNotMatch(migrate.out, /\n  (push|reset|wipe|introspect)  /);
  const dbHelp = reylo(root, ["db", "--help"]);
  assert.equal(dbHelp.status, 0, dbHelp.err);
  assert.match(dbHelp.out, /^Usage: reylo db <command> \[flags\]\n/);
  assert.match(dbHelp.out, /\n  introspect  /);
  assert.doesNotMatch(dbHelp.out, /\n  (init|new|dev|deploy|status|lock|history)\b/);
  // The docs show each help as it is, the CLI page's Rust lines where the docs show Rust (site/lib/rust-content.ts).
  // A checkout on Windows may write a page with CRLF line endings.
  for (const page of ["migrate-cli.mdx", "cli.mdx"]) {
    const text = readFileSync(join(import.meta.dirname, "..", "site", "content", "docs", page), "utf8").replaceAll("\r\n", "\n").replace(/^<\/?Rust>\n/gm, "");
    for (const block of page === "cli.mdx" ? [help.out, migrate.out, dbHelp.out] : [migrate.out, dbHelp.out]) assert.ok(text.includes(`\`\`\`terminal\n${block}\`\`\``), `${page}: ${block.split("\n")[0]}`);
  }
  const run = reylo(root, ["run", "insert into users (name) values ('ada')", "insert into users (name) values ('grace')"]);
  assert.equal(run.status, 0, run.err);
  const db = new DatabaseSync(join(root, "app.db"));
  assert.deepEqual({ ...db.prepare("select count(*) as n from users").get() }, { n: 2 });
  db.close();
  // What a statement returns is printed under it, and a change prints its line alone.
  const rows = reylo(root, ["run", "select id, name from users order by id", "update users set name = name"]);
  assert.equal(rows.status, 0, rows.err);
  assert.equal(rows.out, "✓ select id, name from users order by id\n  id  name\n  ──  ─────\n   1  ada\n   2  grace\n  Returned 2 rows\n✓ update users set name = name\n");
  // A flag's value after an `=` is its value, so that this runs on the database it names.
  const other = join(root, "other.db");
  // A SQLite file that isn't there is refused, never made, as the migrations' commands refuse it.
  const absent = reylo(root, ["run", `--url=sqlite:${other}`, "create table here (id integer)"]);
  assert.equal(absent.status, 1);
  assert.match(absent.out + absent.err, /There's no SQLite database at /);
  assert.ok(!existsSync(other));
  new DatabaseSync(other).close();
  assert.equal(reylo(root, ["run", `--url=sqlite:${other}`, "create table here (id integer)"]).status, 0);
  const elsewhere = new DatabaseSync(other);
  assert.deepEqual({ ...elsewhere.prepare("select count(*) as n from sqlite_schema where name = 'here'").get() }, { n: 1 });
  elsewhere.close();
  const missing = reylo(root, ["run", "--file", "nope.sql"]);
  assert.equal(missing.status, 1);
  assert.match(missing.err, /^reylo run: no file nope\.sql\n/);
  assert.notEqual(reylo(root, ["migrate", "sideways"]).status, 0);
  // A flag a command doesn't take is refused, never passed over: this must not run deploy.
  const flag = reylo(root, ["migrate", "deploy", "--dev"]);
  assert.equal(flag.status, 2);
  assert.match(flag.err, /^reylo migrate deploy doesn't take --dev/);
  // A command of another group is named, the words being so near each other.
  const slip = reylo(root, ["migrate", "create", "add_bio"]);
  assert.equal(slip.status, 2);
  assert.match(slip.err, /^reylo migrate has no create: it's reylo migrate new\n/);
  assert.match(reylo(root, ["migrate", "push"]).err, /^reylo migrate has no push: it's reylo migrate history push, or reylo db push\n/);
  assert.match(reylo(root, ["db", "dev"]).err, /^reylo db has no dev: it's reylo migrate dev\n/);
  // With --json, a command that isn't one is the one JSON object too.
  for (const args of [["migrate", "create", "add_bio", "--json"], ["db", "deploy", "--json"]]) {
    const r = reylo(root, args);
    assert.equal(r.status, 2, args.join(" "));
    const out = JSON.parse(r.out);
    assert.equal(out.ok, false);
    assert.equal(out.exit, 2);
    assert.match(out.error, /^reylo (migrate|db)/);
  }
  for (const [args, said] of [[["db", "reset", "--force"], /reset doesn't take --force/], [["db", "wipe", "--drop", "users"], /wipe doesn't take --drop/], [["migrate", "dev", "--drop", "users.a"], /dev doesn't take --drop/], [["migrate", "deploy", "--schema", "x"], /deploy doesn't take --schema/], [["migrate", "deploy", "-f", "x.sql"], /deploy doesn't take --file/], [["migrate", "deploy", "dev"], /deploy doesn't take dev/], [["migrate", "new", "a", "b"], /new doesn't take b/], [["migrate", "new", "a", "--strict-checks", "--no-strict-checks"], /not both/], [["migrate", "deploy", "--no-strict-checks"], /deploy doesn't take --no-strict-checks/], [["run", "--bogus", "select 1"], /run doesn't take --bogus/], [["migrate", "dev", "--dir", "db"], /dev doesn't take --dir/], [["migrate", "status", "--offline"], /status doesn't take --offline/], [["migrate", "dev", "--dry-run"], /dev doesn't take --dry-run/], [["migrate", "history", "push", "--watch"], /history push doesn't take --watch/]] as const) {
    const r = reylo(root, [...args]);
    assert.equal(r.status, 2, args.join(" "));
    assert.match(r.err, said);
  }
  assert.match(reylo(root, ["migrate", "deploy", "--help"]).out, /^Usage: reylo migrate <command> \[flags\]\n/);
  assert.match(reylo(root, ["db", "push", "--help"]).out, /^Usage: reylo db <command> \[flags\]\n/);
});

test("reylo migrate init starts a project, and needs nothing in the project file", () => {
  const root = project();
  const refused = reylo(root, ["migrate", "deploy"]);
  assert.equal(refused.status, 1);
  assert.match(refused.err, /no reylo\/ directory here: start one with reylo migrate init, or set dir in \.reylo\.yaml/);
  const init = reylo(root, ["migrate", "init"]);
  assert.equal(init.status, 0, init.err + init.out);
  assert.match(init.out, /^✓ Initialized reylo\/ from \S+\n  reylo\/\n  ├── schema\.sql +this database's schema\n  ├── migrations\/\n  │   └── init\.sql +same schema, recorded as run here\n  └── reylo\.lock +the order the migrations run in\n$/);
  assert.equal(existsSync(join(root, ".reylo.yaml")), false);
  // With no more than that, every command runs on it.
  for (const args of [["migrate", "status"], ["migrate", "deploy", "--dry-run"], ["migrate", "deploy"], ["migrate", "history", "push"], ["migrate", "history", "pull"], ["db", "introspect"]]) {
    const r = reylo(root, args);
    assert.equal(r.status, 0, `${args.join(" ")}: ${r.err}${r.out}`);
  }
  // What db introspect prints is the schema init wrote, and it writes nothing. Into a pipe it is the
  // plain SQL alone: no colour, and no spinner on stderr.
  const introspected = reylo(root, ["db", "introspect"]);
  assert.equal(introspected.out, readFileSync(join(root, "reylo", "schema.sql"), "utf8"));
  assert.doesNotMatch(introspected.out, /\x1b/);
  assert.equal(introspected.err, "");
  // A key that has gone is refused, as any key the file can't have.
  writeFileSync(join(root, ".reylo.yaml"), "migrate:\n  lock: true\n");
  assert.notEqual(reylo(root, ["migrate", "status"]).status, 0);
  // Started once, it isn't started again.
  rmSync(join(root, ".reylo.yaml"));
  const again = reylo(root, ["migrate", "init"]);
  assert.equal(again.status, 1);
  assert.match(again.out, /^✗ This project is already initialized \(reylo\/schema\.sql exists\)\n/);
});

test("a schema migrate.schema declares takes schema.sql's place, its commands run by every command but a deploy", () => {
  const root = project();
  mkdirSync(join(root, "schema"));
  writeFileSync(join(root, "schema", "tables.sql"), "create table users (id integer primary key, name text not null);\n");
  writeFileSync(join(root, "schema", "generated.sql"), "");
  // The command leaves a mark, so that a deploy is seen to run none.
  // Each command reads the same on Windows, whose $(…) runs in Reylo's own shell.
  writeFileSync(join(root, ".reylo.yaml"), "migrate:\n  schema: $(echo ran > ran && cat schema/tables.sql schema/generated.sql)\n");
  const ran = join(root, "ran");
  const init = reylo(root, ["migrate", "init"]);
  assert.equal(init.status, 0, init.err + init.out);
  assert.match(init.out, /^✓ Initialized reylo\/ from \S+\n  reylo\/\n  ├── migrations\/\n  │   └── init\.sql +same schema, recorded as run here\n  └── reylo\.lock +the order the migrations run in\n/);
  assert.match(init.out, /The schema migrate\.schema names isn't checked against init\.sql yet/);
  assert.ok(!existsSync(join(root, "reylo", "schema.sql")), "init writes no schema.sql beside the declared one");
  assert.ok(!existsSync(ran), "init doesn't read the schema");
  // A change the command's output makes is the next migration's.
  writeFileSync(join(root, "schema", "generated.sql"), "create table posts (id integer primary key, title text not null);\n");
  const created = reylo(root, ["migrate", "new", "add_posts"]);
  assert.equal(created.status, 0, created.err + created.out);
  const [file] = readdirSync(join(root, "reylo", "migrations")).filter((f) => f.endsWith("_add_posts.sql"));
  assert.match(readFileSync(join(root, "reylo", "migrations", file!), "utf8"), /create table posts/i);
  const dev = reylo(root, ["migrate", "dev"]);
  assert.equal(dev.status, 0, dev.err + dev.out);
  const status = reylo(root, ["migrate", "status"]);
  assert.equal(status.status, 0, status.err + status.out);
  assert.match(status.out, /The migrations match migrate\.schema/);
  // A schema ahead of its migrations is the dry run's to refuse; a deploy runs no command, and runs.
  writeFileSync(join(root, "schema", "generated.sql"), "create table posts (id integer primary key, title text not null, body text);\n");
  rmSync(ran);
  const deploy = reylo(root, ["migrate", "deploy"]);
  assert.equal(deploy.status, 0, deploy.err + deploy.out);
  assert.ok(!existsSync(ran), "a deploy runs no command of migrate.schema's");
  const dry = reylo(root, ["migrate", "deploy", "--dry-run"]);
  assert.equal(dry.status, 1, dry.err + dry.out);
  assert.match(dry.out, /The schema is ahead of the migrations/);
  assert.ok(existsSync(ran));
  // The schema has one source: a schema.sql beside the key is refused by every command.
  writeFileSync(join(root, "reylo", "schema.sql"), "");
  const both = reylo(root, ["migrate", "status"]);
  assert.notEqual(both.status, 0);
  assert.match(both.err + both.out, /\.reylo\.yaml sets migrate\.schema, and reylo\/schema\.sql is here too/);
  rmSync(join(root, "reylo", "schema.sql"));
  // A command that fails, or prints nothing, is said so, by the key that runs it.
  writeFileSync(join(root, ".reylo.yaml"), "migrate:\n  schema: $(cat schema/missing.sql)\n");
  const failed = reylo(root, ["migrate", "new", "x"]);
  assert.equal(failed.status, 1);
  assert.match(failed.err + failed.out, /"migrate\.schema" runs `cat schema\/missing\.sql`, which exited with code 1/);
  writeFileSync(join(root, "schema", "empty.sql"), "");
  writeFileSync(join(root, ".reylo.yaml"), "migrate:\n  schema: $(cat schema/empty.sql)\n");
  const empty = reylo(root, ["migrate", "new", "x"]);
  assert.match(empty.err + empty.out, /which printed nothing/);
  // A schema of no SQL, as a variable set empty makes, is refused rather than read as dropping every table.
  writeFileSync(join(root, ".reylo.yaml"), "migrate:\n  schema: ${SCHEMA_SQL:-}\n");
  const blank = reylo(root, ["migrate", "new", "x"]);
  assert.equal(blank.status, 1);
  assert.match(blank.err + blank.out, /"migrate\.schema" declares no SQL/);
});

test("a deploy holds a migrate.schema of plain SQL to the lock, as it holds schema.sql", () => {
  const root = project();
  writeFileSync(join(root, ".reylo.yaml"), "migrate:\n  schema: create table users (id integer primary key, name text not null);\n");
  for (const args of [["migrate", "init"], ["migrate", "dev"]]) {
    const r = reylo(root, args);
    assert.equal(r.status, 0, `${args.join(" ")}: ${r.err}${r.out}`);
  }
  // A table added to the schema with no migration is refused, as an edit to schema.sql is.
  writeFileSync(join(root, ".reylo.yaml"), "migrate:\n  schema: |\n    create table users (id integer primary key, name text not null);\n    create table posts (id integer primary key);\n");
  const deploy = reylo(root, ["migrate", "deploy"]);
  assert.equal(deploy.status, 1, deploy.err + deploy.out);
  assert.match(deploy.out, /The schema changed since the lock was written/);
});

/** Every command that reads or writes the lock. */
const LOCK_COMMANDS = [["migrate", "init"], ["migrate", "new", "x"], ["migrate", "status"], ["migrate", "dev"], ["migrate", "deploy"], ["migrate", "deploy", "--dry-run"], ["migrate", "lock"], ["migrate", "history", "push"], ["migrate", "history", "pull"], ["db", "push"], ["db", "reset"]];

/** A project `reylo migrate init` started, with its lock moved to its name before 0.8.0, and what each command must leave of it. */
function oldLockProject() {
  const root = project();
  assert.equal(reylo(root, ["migrate", "init"]).status, 0);
  const lock = readFileSync(join(root, "reylo", "reylo.lock"), "utf8");
  rmSync(join(root, "reylo", "reylo.lock"));
  writeFileSync(join(root, "reylo", "reylo-lock.yaml"), lock);
  const files = () => readdirSync(join(root, "reylo"), { recursive: true }).map(String).filter((f) => !f.startsWith(".cache")).sort();
  return { root, lock, files };
}

test("every command that reads or writes the lock refuses it under its old name, rather than run with no lock", () => {
  const { root, files } = oldLockProject();
  const before = files();
  for (const args of LOCK_COMMANDS) {
    const r = reylo(root, args);
    assert.equal(r.status, 1, `${args.join(" ")}: ${r.err}${r.out}`);
    assert.match(r.out, /^✗ The lock still has its old name, reylo\/reylo-lock\.yaml\n[\s\S]*\n  Rename it in git:\n    git mv reylo\/reylo-lock\.yaml reylo\/reylo\.lock\n  Rename it in jj:\n    mv reylo\/reylo-lock\.yaml reylo\/reylo\.lock\n\nNothing was changed\.\n$/, args.join(" "));
    assert.deepEqual(files(), before, args.join(" "));
  }
  const json = JSON.parse(reylo(root, ["migrate", "deploy", "--json"]).out) as { ok: boolean; problems: { code: string; fixes: { commands: string[] }[] }[] };
  assert.equal(json.ok, false);
  assert.deepEqual(json.problems.map((p) => [p.code, p.fixes[0]!.commands]), [["lock-old-name", ["git mv reylo/reylo-lock.yaml reylo/reylo.lock"]]]);
  // Renamed, it is the lock.
  renameSync(join(root, "reylo", "reylo-lock.yaml"), join(root, "reylo", "reylo.lock"));
  const status = reylo(root, ["migrate", "status"]);
  assert.equal(status.status, 0, status.err + status.out);
});

test("every command that reads or writes the lock refuses a project that holds it under both names", () => {
  const { root, lock, files } = oldLockProject();
  writeFileSync(join(root, "reylo", "reylo.lock"), lock);
  const before = files();
  for (const args of LOCK_COMMANDS) {
    const r = reylo(root, args);
    assert.equal(r.status, 1, `${args.join(" ")}: ${r.err}${r.out}`);
    assert.match(r.out, /^✗ Both reylo\/reylo-lock\.yaml and reylo\/reylo\.lock exist\n[\s\S]*\n    git rm reylo\/reylo-lock\.yaml\n  Delete reylo\/reylo-lock\.yaml in jj:\n    rm reylo\/reylo-lock\.yaml\n\nNothing was changed\.\n$/, args.join(" "));
    assert.deepEqual(files(), before, args.join(" "));
  }
  assert.equal((JSON.parse(reylo(root, ["migrate", "status", "--json"]).out) as { problems: { code: string }[] }).problems[0]!.code, "lock-old-name");
});

test("reylo migrate init starts no project in the home directory, and passes over a package.json there", () => {
  const home = project();
  const refused = reylo(home, ["migrate", "init"], { env: { HOME: home, USERPROFILE: home } });
  assert.equal(refused.status, 1);
  assert.match(refused.err, /^reylo migrate: init won't write into your home directory: run it in your project's directory\n/);
  assert.equal(existsSync(join(home, "reylo")), false);
  // Below it, with no package.json of its own, a directory is its own project.
  const scratch = join(home, "scratch");
  mkdirSync(scratch);
  const init = reylo(scratch, ["migrate", "init", `--url=sqlite:${join(scratch, "dev.db")}`], { env: { HOME: home, USERPROFILE: home } });
  assert.equal(init.status, 0, init.err + init.out);
  assert.equal(existsSync(join(scratch, "reylo", "schema.sql")), true);
  assert.equal(existsSync(join(home, "reylo")), false);
});

test("reylo generate names its generators, and needs the file to write", () => {
  const bare = reylo(project(), ["generate"]);
  assert.equal(bare.status, 2);
  assert.match(bare.out, /^Usage: reylo generate \[<name>\] .* \[--url <url>\]\n {7}reylo generate <typescript \| rust-sqlx> .* --out <file>\n/);
  assert.match(bare.out, /\n  typescript {2,}/);
  assert.match(bare.out, /\n  rust-sqlx {2,}/);
  const unknown = reylo(project(), ["generate", "kotlin"]);
  assert.equal(unknown.status, 2);
  assert.equal(unknown.err, "reylo generate: no generator kotlin: use typescript or rust-sqlx (reylo generate --help)\n");
  const out = reylo(project(), ["generate", "rust-sqlx", "."]);
  assert.equal(out.status, 2);
  assert.equal(out.err, "reylo generate: name the file to write with --out, as --out src/queries.rs (reylo generate --help)\n");
  // The TypeScript generator renders TypeScript, and so runs in JavaScript (src/generate.ts).
  const typescript = reylo(project(), ["generate", "typescript", "--help"]);
  assert.equal(typescript.status, 0, typescript.err);
  assert.match(typescript.out, /^Usage: reylo generate typescript /);
});

test("reylo play is the playground's server, in JavaScript", () => {
  const help = reylo(project(), ["play", "--help"]);
  assert.equal(help.status, 0, help.err);
  assert.match(help.out, /^Usage: reylo play \[--port <n>\] \[--no-open\]/);
});

test("the reylo command names a binary it cannot find", () => {
  const missing = reylo(project(), ["--version"], { env: { REYLO_ENGINE_PATH: join(tmpdir(), "no-such-reylo") } });
  assert.equal(missing.status, 1);
  assert.match(missing.err, /^reylo: REYLO_ENGINE_PATH names .*no-such-reylo, which doesn't exist/);
});

test("a signal that stops the reylo command stops the binary, and the command reports it as a shell does", { skip: process.platform === "win32" && "Windows has no signals to pass on" }, async () => {
  // The engine's program waits on its standard input, so it ends only when the signal reaches it.
  const child = spawn(process.execPath, [CLI, "engine", "sqlite"], { env: ENV, stdio: ["pipe", "pipe", "inherit"] });
  const lines = createInterface({ input: child.stdout! });
  const answered = new Promise<string>((done) => lines.once("line", done));
  child.stdin!.write(`${JSON.stringify({ op: "ping" })}\n`);
  assert.match(await answered, /"status":"ok"/);
  const ended = new Promise<number | null>((done) => child.once("exit", (code) => done(code)));
  child.kill("SIGTERM");
  assert.equal(await ended, 128 + 15);
});
