import { test } from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, readdirSync, readFileSync, realpathSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { nativeBinary } from "../src/native.ts";
import { DRIVERS, driver } from "./helpers.ts";

// A project on Turso's own engine whose SQL holds its full-text index, which Reylo's SQLite can't
// read: every command reaches the file, and its shadow databases, through the project's
// @tursodatabase/database.
// Each project's shadow files go to a temporary directory of its own, which every command leaves without one.
function reylo(root: string, args: string[]) {
  const env: NodeJS.ProcessEnv = { ...process.env, REYLO_NODE: process.execPath, TMPDIR: join(root, "tmp") };
  delete env.CI;
  const r = spawnSync(nativeBinary(), args, { cwd: root, encoding: "utf8", env });
  assert.deepEqual(readdirSync(join(root, "tmp")).filter((f) => f.startsWith("reylo-shadow-")), [], `${args.join(" ")} left its shadows`);
  return { status: r.status, out: r.stdout + r.stderr };
}

function project(prefix: string, turso = true, javascript = true) {
  const root = realpathSync(mkdtempSync(join(tmpdir(), prefix)));
  mkdirSync(join(root, "tmp"));
  if (javascript) writeFileSync(join(root, "package.json"), `{ "type": "module" }`);
  writeFileSync(join(root, ".reylo.yaml"), "direct_url: file:./dev.db\n");
  if (turso) {
    mkdirSync(join(root, "node_modules", "@tursodatabase"), { recursive: true });
    symlinkSync(join(DRIVERS, "@tursodatabase", "database"), join(root, "node_modules", "@tursodatabase", "database"));
  }
  return root;
}

const { connect } = driver("@tursodatabase/database");
const ok = (r: { status: number | null; out: string }) => assert.equal(r.status, 0, r.out);
const migration = (root: string, name: string) => readFileSync(join(root, "reylo", "migrations", readdirSync(join(root, "reylo", "migrations")).find((f) => f.endsWith(`_${name}.sql`))!), "utf8");

test("reylo migrate adds a full-text index to a file on Turso's engine, and keeps running on it, through the project's own Turso", async () => {
  const root = project("reylo-migrate-turso-");
  const made = await connect(join(root, "dev.db"));
  await made.exec("create table docs (id integer primary key, body text not null); insert into docs (body) values ('kiwi venture')");
  await made.close();
  ok(reylo(root, ["migrate", "init"]));

  // The first full-text index, planned on shadow databases and run on the file by Turso's engine.
  writeFileSync(join(root, "reylo", "schema.sql"), "create table docs (id integer primary key, body text not null, title text);\ncreate index docs_fts on docs using fts (body);\ncreate index docs_title_fts on docs using fts (title);\n");
  ok(reylo(root, ["migrate", "new", "search"]));
  assert.match(migration(root, "search"), /using fts \(title\)/i);
  ok(reylo(root, ["migrate", "dev"]));
  ok(reylo(root, ["migrate", "status"]));
  const sqlite = new DatabaseSync(join(root, "dev.db"));
  assert.throws(() => sqlite.prepare("select 1 from docs").all(), /malformed database schema/);
  // Turso's engine locks its file to one process at a time.
  sqlite.close();

  // A renamed column rewrites the index on the file and in the shadows alike, so nothing drifts.
  writeFileSync(join(root, "reylo", "schema.sql"), "create table docs (id integer primary key, content text not null, title text);\ncreate index docs_fts on docs using fts (content);\ncreate index docs_title_fts on docs using fts (title);\n");
  ok(reylo(root, ["migrate", "new", "content", "--rename", "docs.body=docs.content"]));
  ok(reylo(root, ["migrate", "dev"]));
  ok(reylo(root, ["migrate", "status"]));

  // A migration can use the index, since its shadows are on Turso's engine too.
  writeFileSync(join(root, "reylo", "migrations", "20991231000000_backfill.sql"), "update docs set title = 'kiwi' where fts_match(content, 'kiwi') and title is null;\n");
  ok(reylo(root, ["migrate", "dev"]));
  ok(reylo(root, ["migrate", "status"]));

  // A feature the file isn't opened with, as the app opens it, is refused in a shadow, before it reaches the file.
  writeFileSync(join(root, "reylo", "schema.sql"), "create table docs (id integer primary key, content text not null, title text);\ncreate index docs_fts on docs using fts (content);\ncreate index docs_title_fts on docs using fts (title);\ncreate table doubled (a int, b int as (a * 2));\n");
  const generated = reylo(root, ["migrate", "new", "doubled"]);
  assert.notEqual(generated.status, 0);
  assert.match(generated.out, /Generated columns require/);
  writeFileSync(join(root, "reylo", "schema.sql"), "create table docs (id integer primary key, content text not null, title text);\ncreate index docs_fts on docs using fts (content);\ncreate index docs_title_fts on docs using fts (title);\n");

  // A migration that leaves a row with no parent is refused and rolled back, though Turso's engine before 0.9 checks no foreign key.
  writeFileSync(join(root, "reylo", "migrations", "20991231000001_orphans.sql"), "create table notes (id integer primary key, doc_id integer references docs (id));\ninsert into notes (doc_id) values (999);\n");
  const orphan = reylo(root, ["migrate", "dev"]);
  assert.notEqual(orphan.status, 0);
  assert.match(orphan.out, /1 rows break a foreign key after this migration/);
  // A rename Turso's engine would write back as a file it can't open is refused before it runs.
  writeFileSync(join(root, "reylo", "migrations", "20991231000001_orphans.sql"), "alter table docs rename column title to \"title text\";\n");
  const rename = reylo(root, ["migrate", "dev"]);
  assert.notEqual(rename.status, 0);
  assert.match(rename.out, /would leave a file Turso's engine can't open again/);
  // An index the same migration makes before the rename is held to the guard too, and the migration rolls back whole.
  writeFileSync(join(root, "reylo", "migrations", "20991231000001_orphans.sql"), "create table notes (id integer primary key, body text);\ncreate index notes_fts on notes using fts (body);\nalter table notes rename column body to \"note body\";\n");
  assert.match(reylo(root, ["migrate", "dev"]).out, /would leave a file Turso's engine can't open again/);
  // So is a column the index's weights name, which Turso's engine itself refuses to read back.
  writeFileSync(join(root, "reylo", "migrations", "20991231000001_orphans.sql"), "create table notes (id integer primary key, body text, title text);\ncreate index \"notes using backing_btree\" on notes using 'fts' (body, title) with (weights = 'body=2.0');\nalter table notes rename column body to content;\n");
  assert.match(reylo(root, ["migrate", "dev"]).out, /would leave a file Turso's engine can't open again, since it can't read the full-text index it writes back: .*weights/);
  rmSync(join(root, "reylo", "migrations", "20991231000001_orphans.sql"));
  ok(reylo(root, ["migrate", "status"]));

  // reylo run reads through Turso's engine too, and the index answers a search.
  const ran = reylo(root, ["run", "select content from docs where fts_match(content, 'kiwi')"]);
  ok(ran);
  assert.match(ran.out, /kiwi venture/);
  const db = await connect(join(root, "dev.db"), { experimental: ["index_method"] });
  await db.exec("update docs set title = 'tropical fruit' where title = 'kiwi'");
  const found = (await (await db.prepare("select id from docs where fts_match(title, 'tropical') and fts_match(content, 'kiwi')")).all()) as { id: number }[];
  assert.deepEqual(found.map((r) => Number(r.id)), [1]);
  await db.close();
});

test("reylo migrate init reads a file that already holds a full-text index", async () => {
  const root = project("reylo-migrate-turso-init-");
  const made = await connect(join(root, "dev.db"), { experimental: ["index_method"] });
  await made.exec("create table docs (id integer primary key, body text); create index docs_fts on docs using fts (body)");
  await made.close();
  ok(reylo(root, ["migrate", "init"]));
  const schema = readFileSync(join(root, "reylo", "schema.sql"), "utf8");
  assert.match(schema, /using fts \(body\)/i);
  assert.doesNotMatch(schema, /__turso_internal/);
  ok(reylo(root, ["migrate", "status"]));
});

test("reylo migrate init reads a file in Turso's MVCC journal, which SQLite can't open at all", async () => {
  const root = project("reylo-migrate-turso-mvcc-");
  const made = await connect(join(root, "dev.db"), { experimental: ["index_method"] });
  await made.exec("pragma journal_mode = 'mvcc'");
  await made.exec("create table docs (id integer primary key, body text); create index docs_fts on docs using fts (body)");
  await made.close();
  ok(reylo(root, ["migrate", "init"]));
  assert.match(readFileSync(join(root, "reylo", "schema.sql"), "utf8"), /using fts \(body\)/i);
  ok(reylo(root, ["migrate", "status"]));
});

test("reylo migrate refuses an index method no engine has, and says what it needs where the project has no Turso", async () => {
  const root = project("reylo-migrate-turso-missing-", false);
  const plain = new DatabaseSync(join(root, "dev.db"));
  plain.exec("create table docs (id integer primary key, body text)");
  plain.close();
  ok(reylo(root, ["migrate", "init"]));
  writeFileSync(join(root, "reylo", "schema.sql"), "create table docs (id integer primary key, body text);\ncreate index docs_fts on docs using ftx (body);\n");
  // A method Turso's engine doesn't have is no SQL of Turso's: SQLite refuses it, and nothing reaches the file.
  const typo = reylo(root, ["migrate", "new", "search"]);
  assert.notEqual(typo.status, 0);
  assert.match(typo.out, /near "using": syntax error/);
  // A real one runs on the file through Turso's engine alone, which this project doesn't have: the file stays SQLite's.
  writeFileSync(join(root, "reylo", "schema.sql"), "create table docs (id integer primary key, body text);\ncreate index docs_fts on docs using fts (body);\n");
  const dev = reylo(root, ["migrate", "new", "search"]);
  assert.notEqual(dev.status, 0);
  assert.match(dev.out, /the project's SQL needs Turso's own engine, since it holds a full-text or vector index\. Reylo Migrate reaches that engine through the project's @tursodatabase\/database, and the project has none \(Cannot find module '@tursodatabase\/database'\): install @tursodatabase\/database in the project/);
  const after = new DatabaseSync(join(root, "dev.db"));
  assert.deepEqual(after.prepare("select name from sqlite_schema where sql like '%using fts%'").all(), []);
  after.close();
});

test("reylo migrate says what reaches Turso's engine, and advises no install, in a project of another language", async () => {
  const root = project("reylo-migrate-turso-other-", false, false);
  const plain = new DatabaseSync(join(root, "dev.db"));
  plain.exec("create table docs (id integer primary key, body text)");
  plain.close();
  ok(reylo(root, ["migrate", "init"]));
  writeFileSync(join(root, "reylo", "schema.sql"), "create table docs (id integer primary key, body text);\ncreate index docs_fts on docs using fts (body);\n");
  const dev = reylo(root, ["migrate", "new", "search"]);
  assert.notEqual(dev.status, 0);
  assert.match(dev.out, /the project's SQL needs Turso's own engine, since it holds a full-text or vector index\. Reylo Migrate reaches that engine only through the JavaScript package @tursodatabase\/database, which Node resolves from the project\. `reylo migrate deploy` to a Turso Cloud URL needs no engine on this machine/);
  assert.doesNotMatch(dev.out, /install/);

  // A file Turso's engine made says what in it needs the engine.
  rmSync(join(root, "dev.db"));
  const made = await connect(join(root, "dev.db"));
  await made.exec("pragma journal_mode = 'mvcc'");
  await made.exec("create table docs (id integer primary key, body text)");
  await made.close();
  const status = reylo(root, ["migrate", "status"]);
  assert.notEqual(status.status, 0);
  assert.match(status.out, /dev\.db needs Turso's own engine, since it's in Turso's MVCC journal\. Reylo Migrate reaches that engine only through the JavaScript package/);

});

test("reylo migrate reaches Turso's engine through an installed package where the project has no package.json", async () => {
  const root = project("reylo-migrate-turso-bare-", true, false);
  const made = await connect(join(root, "dev.db"), { experimental: ["index_method"] });
  await made.exec("create table docs (id integer primary key, body text); create index docs_fts on docs using fts (body)");
  await made.close();
  ok(reylo(root, ["migrate", "init"]));
  ok(reylo(root, ["migrate", "status"]));
});
