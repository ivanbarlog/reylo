import { test } from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, readdirSync, readFileSync, realpathSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { nativeBinary } from "../src/native.ts";
import { DRIVERS, driver } from "./helpers.ts";

// A project on Turso's own engine whose file holds its full-text index, which Reylo's SQLite can't
// read: every command reaches the file through the project's @tursodatabase/database, and shadow
// databases hold the index as the row Turso writes for it.
function reylo(root: string, args: string[]) {
  const env: NodeJS.ProcessEnv = { ...process.env, REYLO_NODE: process.execPath };
  delete env.CI;
  const r = spawnSync(nativeBinary(), args, { cwd: root, encoding: "utf8", env });
  return { status: r.status, out: r.stdout + r.stderr };
}

test("reylo migrate runs on a Turso file that holds a full-text index, through the project's own Turso", async () => {
  const root = realpathSync(mkdtempSync(join(tmpdir(), "reylo-migrate-turso-")));
  writeFileSync(join(root, "package.json"), `{ "type": "module" }`);
  writeFileSync(join(root, ".reylo.yaml"), "direct_url: file:./dev.db\n");
  mkdirSync(join(root, "node_modules", "@tursodatabase"), { recursive: true });
  symlinkSync(join(DRIVERS, "@tursodatabase", "database"), join(root, "node_modules", "@tursodatabase", "database"));
  const { connect } = driver("@tursodatabase/database");
  const made = await connect(join(root, "dev.db"), { experimental: ["index_method"] });
  await made.exec("create table docs (id integer primary key, body text not null); create index docs_fts on docs using fts (body); insert into docs (body) values ('kiwi venture')");
  await made.close();
  // SQLite itself refuses the file.
  const sqlite = new DatabaseSync(join(root, "dev.db"));
  assert.throws(() => sqlite.prepare("select 1 from docs").all(), /malformed database schema/);
  // Turso's engine locks its file to one process at a time.
  sqlite.close();

  const init = reylo(root, ["migrate", "init"]);
  assert.equal(init.status, 0, init.out);
  const schema = readFileSync(join(root, "reylo", "schema.sql"), "utf8");
  assert.match(schema, /using fts \(body\)/i);
  assert.doesNotMatch(schema, /__turso_internal/);

  // A new column and a second full-text index, planned on shadow databases and run on the file.
  writeFileSync(join(root, "reylo", "schema.sql"), "create table docs (id integer primary key, body text not null, title text);\ncreate index docs_fts on docs using fts (body);\ncreate index docs_title_fts on docs using fts (title);\n");
  const planned = reylo(root, ["migrate", "new", "titles"]);
  assert.equal(planned.status, 0, planned.out);
  const file = readdirSync(join(root, "reylo", "migrations")).find((f) => f.endsWith("_titles.sql"))!;
  assert.match(readFileSync(join(root, "reylo", "migrations", file), "utf8"), /using fts \(title\)/i);
  const dev = reylo(root, ["migrate", "dev"]);
  assert.equal(dev.status, 0, dev.out);
  const status = reylo(root, ["migrate", "status"]);
  assert.equal(status.status, 0, status.out);
  // reylo run shows what a statement returns, through Turso's engine too.
  const ran = reylo(root, ["run", "select body from docs where fts_match(body, 'kiwi')"]);
  assert.equal(ran.status, 0, ran.out);
  assert.match(ran.out, /kiwi venture/);

  // The file is Turso's still: the new index answers a full-text search, and the old one kept its rows.
  const db = await connect(join(root, "dev.db"), { experimental: ["index_method"] });
  await db.exec("update docs set title = 'tropical fruit' where id = 1");
  const found = (await (await db.prepare("select id from docs where fts_match(title, 'tropical') and fts_match(body, 'kiwi')")).all()) as { id: number }[];
  assert.deepEqual(found.map((r) => Number(r.id)), [1]);
  await db.close();
});

test("reylo migrate says what it needs where the project has no @tursodatabase/database to open such a file", async () => {
  const root = realpathSync(mkdtempSync(join(tmpdir(), "reylo-migrate-turso-missing-")));
  writeFileSync(join(root, "package.json"), `{ "type": "module" }`);
  writeFileSync(join(root, ".reylo.yaml"), "direct_url: file:./dev.db\n");
  const { connect } = driver("@tursodatabase/database");
  const made = await connect(join(root, "dev.db"), { experimental: ["index_method"] });
  await made.exec("create table docs (id integer primary key, body text); create index docs_fts on docs using fts (body)");
  await made.close();
  const init = reylo(root, ["migrate", "init"]);
  assert.notEqual(init.status, 0);
  assert.match(init.out, /holds Turso's own SQL, such as an index `using fts`, which only Turso's engine reads: reylo reaches it through the project's @tursodatabase\/database, which a JavaScript runtime hosts, and it couldn't open it: Cannot find module '@tursodatabase\/database': install @tursodatabase\/database in the project\n$/);
});
