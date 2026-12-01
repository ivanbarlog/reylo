import { test } from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, realpathSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { defineQuery } from "../src/index.ts";
import { DRIVERS, ROOT, driver, handWritten } from "./helpers.ts";

// A Drizzle database over each of Drizzle's SQLite drivers, as lab/drivers installs drizzle-orm 1.0:
// a query runs on the database, on its $client and inside its transactions, which commit, roll back
// and keep a savepoint's rollback to the savepoint; .runSync() runs where the driver answers at once;
// and TypeScript takes each database and transaction where run time does.
const DRIZZLE = join(DRIVERS, "drizzle-orm");
const skip = existsSync(DRIZZLE) ? false : "lab/drivers is not installed";

/**
 * Every SQLite driver drizzle-orm ships, by its directory: those this file runs (tursodatabase by its
 * Node entry), the one it checks Reylo refuses, and for each other why it does not. A driver a new
 * drizzle-orm adds fails the last test until it is one of them.
 */
const RUN = ["node-sqlite", "better-sqlite3", "sql-js", "libsql", "tursodatabase/database"] as const;
const REFUSED = ["tursodatabase-serverless"] as const;
const ELSEWHERE: Record<string, string> = {
  "bun-sqlite": "Bun's own SQLite, which this Node cannot load; the driver matrix runs drizzle-orm 0.45's under Bun",
  "bun-sql/sqlite": "Bun.sql, which this Node cannot load",
  d1: "Cloudflare D1, which needs workerd; the driver matrix runs drizzle-orm 0.45's in Miniflare",
  "durable-sqlite": "a Durable Object's storage, which needs workerd; execute.test.ts runs its shape",
  "tursodatabase-sync": "Turso's sync client, @tursodatabase/sync, which lab/drivers does not install",
  "sqlite-cloud": "SQLite Cloud, which needs a server",
  "sqlite-proxy": "a callback that sends SQL elsewhere, which holds no client Reylo can run on",
  "expo-sqlite": "React Native",
  "expo-sqlite/async": "React Native",
  "op-sqlite": "React Native",
  "effect-d1": "Effect, whose queries run through reylo/effect",
  "effect-libsql": "Effect, whose queries run through reylo/effect",
  "effect-sqlite-bun": "Effect, whose queries run through reylo/effect",
  "effect-sqlite-do": "Effect, whose queries run through reylo/effect",
  "effect-sqlite-node": "Effect, whose queries run through reylo/effect",
  "effect-sqlite-wasm": "Effect, whose queries run through reylo/effect",
};

const SETUP = "create table t (id integer primary key, name text not null); insert into t values (1, 'ada')";
const get = defineQuery<{ id: number }, { id: number; name: string }, "maybeOne", "sqlite">({ dialect: "sqlite", ...handWritten("select id, name from t where id = :id", "sqlite", ["id"]), cardinality: "maybeOne" });
const add = defineQuery<{ id: number; name: string }, { id: number }, "one", "sqlite">({ dialect: "sqlite", ...handWritten("insert into t (id, name) values (:id, :name) returning id", "sqlite", ["id", "name"]), cardinality: "one" });

/** A Drizzle database over each driver, on a database of its own, and whether its transactions are synchronous. */
async function open(name: (typeof RUN)[number], dir: string): Promise<{ db: any; sync: boolean }> {
  const file = join(dir, `${name.replace("/", "-")}.db`);
  if (name === "node-sqlite") {
    const client = new DatabaseSync(file);
    client.exec(SETUP);
    return { db: driver("drizzle-orm/node-sqlite").drizzle({ client }), sync: true };
  }
  if (name === "better-sqlite3") {
    const client = new (driver("better-sqlite3"))(file);
    client.exec(SETUP);
    return { db: driver("drizzle-orm/better-sqlite3").drizzle({ client }), sync: true };
  }
  if (name === "sql-js") {
    const SQL = await driver("sql.js")();
    const client = new SQL.Database();
    client.run(SETUP);
    return { db: driver("drizzle-orm/sql-js").drizzle(client), sync: true };
  }
  if (name === "libsql") {
    const client = driver("@libsql/client").createClient({ url: `file:${file}` });
    await client.executeMultiple(SETUP);
    return { db: driver("drizzle-orm/libsql").drizzle({ client }), sync: false };
  }
  const client = await driver("@tursodatabase/database").connect(file);
  await client.exec(SETUP);
  return { db: driver("drizzle-orm/tursodatabase/database").drizzle({ client }), sync: false };
}

for (const name of RUN) {
  test(`SQLite: a Drizzle database over ${name} runs a query, inside its transactions too`, { skip }, async () => {
    const { db, sync } = await open(name, realpathSync(mkdtempSync(join(tmpdir(), "reylo-drizzle-"))));
    const ada = { id: 1, name: "ada" };
    assert.deepEqual({ ...(await get.run(db, { id: 1 })) }, ada);
    assert.deepEqual({ ...(await get.run(db.$client, { id: 1 })) }, ada);
    if (sync) {
      assert.deepEqual({ ...get.runSync(db, { id: 1 })! }, ada);
      db.transaction((tx: any) => void add.runSync(tx, { id: 2, name: "committed" }));
      assert.throws(() => db.transaction((tx: any) => (add.runSync(tx, { id: 3, name: "rolled back" }), tx.rollback())));
      db.transaction((tx: any) => {
        add.runSync(tx, { id: 4, name: "outer" });
        assert.throws(() => tx.transaction((sp: any) => (add.runSync(sp, { id: 5, name: "savepoint" }), sp.rollback())));
      });
    } else {
      assert.throws(() => get.runSync(db, { id: 1 }), /\.runSync\(\) takes a synchronous SQLite client/);
      await db.transaction(async (tx: any) => void (await add.run(tx, { id: 2, name: "committed" })));
      await assert.rejects(db.transaction(async (tx: any) => (await add.run(tx, { id: 3, name: "rolled back" }), tx.rollback())));
      await db.transaction(async (tx: any) => {
        await add.run(tx, { id: 4, name: "outer" });
        await assert.rejects(tx.transaction(async (sp: any) => (await add.run(sp, { id: 5, name: "savepoint" }), sp.rollback())));
      });
    }
    const names = await Promise.all([2, 3, 4, 5].map(async (id) => (await get.run(db, { id }))?.name ?? null));
    assert.deepEqual(names, ["committed", null, "outer", null]);
  });
}

test("SQLite: Turso Cloud's HTTP client, and a Drizzle database over it, are refused rather than run with one value bound", { skip }, async () => {
  const client = driver("@tursodatabase/serverless").connect({ url: "https://reylo.invalid", authToken: "t" });
  const refused = /Reylo does not run on @tursodatabase\/serverless/;
  await assert.rejects(add.run(client, { id: 2, name: "b" }), refused);
  await assert.rejects(add.run(driver("drizzle-orm/tursodatabase-serverless").drizzle({ client }), { id: 2, name: "b" }), refused);
  // Its Transaction, which transactionAsync() hands its callback after a round trip, by its shape.
  const transaction = { prepare() {}, all() {}, batch() {}, execute() {}, finish() {}, exec() {} };
  await assert.rejects(add.run(transaction as never, { id: 2, name: "b" }), refused);
});

test("SQLite: TypeScript takes a Drizzle database over each driver, and its transactions, where run time does", { skip, timeout: 120_000 }, () => {
  const root = realpathSync(mkdtempSync(join(tmpdir(), "reylo-drizzle-types-")));
  writeFileSync(join(root, "package.json"), `{ "type": "module" }`);
  // lab/drivers' packages, and reylo itself, as an app's install holds them.
  mkdirSync(join(root, "node_modules"));
  for (const entry of readdirSync(DRIVERS)) if (!entry.startsWith(".")) symlinkSync(join(DRIVERS, entry), join(root, "node_modules", entry));
  symlinkSync(ROOT, join(root, "node_modules", "reylo"));
  const compilerOptions = { target: "esnext", module: "nodenext", lib: ["esnext"], types: ["node"], strict: true, noEmit: true, skipLibCheck: true, allowImportingTsExtensions: true };
  writeFileSync(join(root, "tsconfig.json"), JSON.stringify({ compilerOptions, include: ["main.ts"] }));
  writeFileSync(
    join(root, "main.ts"),
    [
      `import { DatabaseSync } from "node:sqlite";`,
      `import Database from "better-sqlite3";`,
      `import type { Database as SqlJsDatabase } from "sql.js";`,
      `import { createClient } from "@libsql/client";`,
      `import { connect } from "@tursodatabase/database";`,
      `import { defineQuery } from "reylo";`,
      `import { drizzle as nodeSqlite } from "drizzle-orm/node-sqlite";`,
      `import { drizzle as betterSqlite3 } from "drizzle-orm/better-sqlite3";`,
      `import { drizzle as sqlJs } from "drizzle-orm/sql-js";`,
      `import { drizzle as libsql } from "drizzle-orm/libsql";`,
      `import { drizzle as turso } from "drizzle-orm/tursodatabase/database";`,
      `import { connect as cloud } from "@tursodatabase/serverless";`,
      `import { drizzle as tursoCloud } from "drizzle-orm/tursodatabase-serverless";`,
      `const get = defineQuery<{ id: number }, { id: number; name: string }, "maybeOne", "sqlite">({ dialect: "sqlite", sql: "select id, name from t where id = :id", params: ["id"] });`,
      `const pg = defineQuery<{ id: number }, { id: number }, "maybeOne", "postgres">({ dialect: "postgres", sql: "select :id::int as id", params: ["id"] });`,
      `declare const sqlJsClient: SqlJsDatabase;`,
      // Turso Cloud's HTTP client, which run time refuses, bare and under Drizzle.
      `const cloudClient = cloud({ url: "https://example.turso.io" });`,
      `// @ts-expect-error Turso Cloud's HTTP client`,
      `get.run(cloudClient, { id: 1 });`,
      `// @ts-expect-error a Drizzle database over it`,
      `get.run(tursoCloud({ client: cloudClient }), { id: 1 });`,
      // One block per database: a refusal checked against a union of them would pass on any one member's.
      ...[`nodeSqlite({ client: new DatabaseSync("app.db") })`, `betterSqlite3({ client: new Database("app.db") })`, `sqlJs(sqlJsClient)`].flatMap((make) => [
        `{`,
        `  const db = ${make};`,
        `  const row: { id: number; name: string } | null = get.runSync(db, { id: 1 });`,
        `  await get.run(db, { id: 1 });`,
        `  get.runSync(db.$client, { id: 1 });`,
        `  db.transaction((tx) => get.runSync(tx, { id: 1 }));`,
        `  // @ts-expect-error a parameter of the wrong type`,
        `  get.runSync(db, { id: "1" });`,
        `  // @ts-expect-error a Postgres query`,
        `  pg.run(db, { id: 1 });`,
        `  void row;`,
        `}`,
      ]),
      ...[`libsql({ client: createClient({ url: "file:app.db" }) })`, `turso({ client: await connect("app.db") })`].flatMap((make) => [
        `{`,
        `  const db = ${make};`,
        `  await get.run(db, { id: 1 });`,
        `  await get.run(db.$client, { id: 1 });`,
        `  await db.transaction(async (tx) => get.run(tx, { id: 1 }));`,
        `  // @ts-expect-error a client that answers through a promise`,
        `  get.runSync(db, { id: 1 });`,
        `  // @ts-expect-error a transaction of one`,
        `  await db.transaction(async (tx) => get.runSync(tx, { id: 1 }));`,
        `  // @ts-expect-error a Postgres query`,
        `  pg.run(db, { id: 1 });`,
        `}`,
      ]),
      ``,
    ].join("\n"),
  );
  const r = spawnSync(process.execPath, [join(ROOT, "node_modules", "typescript", "bin", "tsc"), "-p", "tsconfig.json", "--pretty", "false"], { cwd: root, encoding: "utf8" });
  assert.equal((r.stdout + r.stderr).trim(), "");
});

test("SQLite: every SQLite driver drizzle-orm ships is run here, or says why not", { skip }, () => {
  // A driver is a directory, at any depth, whose session is over the SQLite dialect.
  const shipped: string[] = [];
  const walk = (dir: string) => {
    for (const entry of readdirSync(join(DRIZZLE, dir), { withFileTypes: true })) {
      if (!entry.isDirectory() || entry.name === "node_modules" || (dir === "" && entry.name === "sqlite-core")) continue;
      const path = dir ? `${dir}/${entry.name}` : entry.name;
      const session = join(DRIZZLE, path, "session.d.ts");
      if (existsSync(session) && /sqlite-core/.test(readFileSync(session, "utf8"))) shipped.push(path);
      walk(path);
    }
  };
  walk("");
  const run: string[] = RUN.map((path) => (path.startsWith("tursodatabase/") ? "tursodatabase" : path));
  const known = [...run, ...REFUSED, ...Object.keys(ELSEWHERE)];
  const missing = shipped.filter((dir) => !known.includes(dir));
  assert.deepEqual(missing, [], "a SQLite driver this file neither runs nor explains");
  const gone = known.filter((dir) => !shipped.includes(dir));
  assert.deepEqual(gone, [], "a driver drizzle-orm no longer ships");
});
