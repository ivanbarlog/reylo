import { test } from "node:test";
import assert from "node:assert/strict";
import { getEventListeners } from "node:events";
import { existsSync } from "node:fs";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { defineQuery, defineSqliteQuery } from "../src/index.ts";
import { syncSqliteDriver } from "../src/decode-sqlite.ts";
import { lite } from "./descriptors.ts";
import { whileRunning } from "../src/execute.ts";
import { CLICKHOUSE, clickhouseLive, DRIVERS, driver, MYSQL, mysqlLive, PG, pgLive } from "./helpers.ts";

// What a signal does to a call: an aborted one sends nothing, a driver that takes a signal gets it,
// a statement it cancels rejects with its reason, and one the database finished first resolves.
// Statements here are defined by hand, so they run as written.

const sleep = defineQuery<{ s: number }, string, "many", "postgres">({ dialect: "postgres", sql: "select pg_sleep($1)::text", params: ["s"], value: true });
// The same statement as the engine marks one that writes nothing, which a driver that rejects the moment its signal aborts takes a signal for.
const readSleep = defineQuery<{ s: number }, string, "many", "postgres">({ dialect: "postgres", sql: "select pg_sleep($1)::text", params: ["s"], value: true, readOnly: true });
const one = defineQuery<Record<never, never>, number, "one", "postgres">({ dialect: "postgres", sql: "select 1", params: [], cardinality: "one", value: true });

/** A client that fails the test if anything reaches it. */
const untouchable = new Proxy(
  {},
  {
    get(_target, key) {
      if (key === "then") return undefined;
      throw new Error(`the client was read (${String(key)}) after the signal had aborted`);
    },
  },
) as never;

/** The abort listeners on `signal`, as Node counts them. */
const listeners = (signal: AbortSignal) => getEventListeners(signal, "abort").length;

test("an aborted signal rejects with its reason and touches nothing: .run() and .try(), with parameters and without", async () => {
  const reason = new Error("gone");
  const signal = AbortSignal.abort(reason);
  await assert.rejects(sleep.run(untouchable, { s: 1 }, { signal }), (e) => e === reason);
  await assert.rejects(one.run(untouchable, {}, { signal }), (e) => e === reason);
  await assert.rejects(one.run(untouchable, undefined, { signal }), (e) => e === reason);
  await assert.rejects(sleep.try(untouchable, { s: 1 }, { signal }), (e) => e === reason);
  // The default reason is the AbortError the signal made.
  await assert.rejects(one.run(untouchable, {}, { signal: AbortSignal.abort() }), { name: "AbortError" });
});

test("the options are { signal } alone, and anything else is refused before the statement runs", async () => {
  const signal = new AbortController().signal;
  await assert.rejects(one.run(untouchable, {}, signal as never), { name: "TypeError", message: "The options after the parameters are an object, { signal }; got an AbortSignal itself: pass { signal }." });
  await assert.rejects(one.run(untouchable, {}, { sginal: signal } as never), { name: "TypeError", message: 'The options after the parameters take signal alone; got "sginal".' });
  await assert.rejects(one.run(untouchable, {}, { signal: "soon" } as never), { name: "TypeError", message: "The option signal takes an AbortSignal; got string." });
  await assert.rejects(one.try(untouchable, {}, null as never), { name: "TypeError", message: "The options after the parameters are an object, { signal }; got null." });
  // A signal among the parameters, which a statement that takes none would otherwise ignore.
  await assert.rejects(one.run(untouchable, { signal } as never), { name: "TypeError", message: "The statement takes no parameter named signal: pass the signal in the options after the parameters, as .run(db, {}, { signal })." });
  await assert.rejects(sleep.run(untouchable, { s: 1, signal } as never), { name: "TypeError", message: "The statement takes no parameter named signal: pass the signal in the options after the parameters, as .run(db, { ... }, { signal })." });
});

test(".runSync(), .trySync() and the function .with() returns take no options, and refuse a signal before the statement runs", async () => {
  const signal = new AbortController().signal;
  for (const options of [{ signal }, signal, {}, null, { sginal: signal }]) {
    const run = (...args: unknown[]) => (one.runSync as (...a: unknown[]) => unknown)(untouchable, {}, ...args);
    const tryRun = (...args: unknown[]) => (one.trySync as (...a: unknown[]) => unknown)(untouchable, {}, ...args);
    assert.throws(() => run(options), { name: "TypeError", message: "Only .run() and .try() take options after the parameters: .runSync() takes the parameters alone." });
    // Thrown, never returned as the database's error.
    assert.throws(() => tryRun(options), { name: "TypeError", message: "Only .run() and .try() take options after the parameters: .trySync() takes the parameters alone." });
  }
  // The function .with() returns is a callback too, so only an argument that carries a signal is refused.
  for (const options of [{ signal }, signal]) {
    await assert.rejects((one.with(untouchable) as (...a: unknown[]) => Promise<unknown>)({}, options), { name: "TypeError", message: "Only .run() and .try() take options after the parameters: the function .with() returns takes the parameters alone." });
  }
  // Its index and array, as Array.prototype.map passes them, go through.
  const db = new DatabaseSync(":memory:");
  const echo = defineSqliteQuery<{ v: number }, number, "one">({ sql: "select ? as v", params: ["v"], cardinality: "one", value: true, inputs: { v: { type: lite("integer"), kind: "int", nullable: false } }, columns: [["v", "int"]], drivers: [syncSqliteDriver] });
  assert.deepEqual(await Promise.all([{ v: 1 }, { v: 2 }].map(echo.with(db as never))), [1, 2]);
  db.close();
  assert.throws(() => one.runSync(untouchable, { signal } as never), { name: "TypeError", message: "The statement takes no parameter named signal, and .runSync() takes no signal: only .run() and .try() do." });
  assert.throws(() => one.trySync(untouchable, { signal } as never), { name: "TypeError", message: "The statement takes no parameter named signal, and .trySync() takes no signal: only .run() and .try() do." });
  await assert.rejects(sleep.with(untouchable)({ s: 1, signal } as never), { name: "TypeError", message: "The statement takes no parameter named signal, and the function .with() returns takes no signal: only .run() and .try() do." });
});

test("whileRunning: the cancel runs once, on abort, the listener goes when the statement settles, and the result waits for the cancel", async () => {
  const controller = new AbortController();
  let cancels = 0;
  let finish!: (v: string) => void;
  const running = whileRunning(new Promise<string>((resolve) => (finish = resolve)), controller.signal, async () => {
    cancels++;
    await new Promise((resolve) => setTimeout(resolve, 20));
    events.push("cancelled");
  });
  const events: string[] = [];
  assert.equal(listeners(controller.signal), 1);
  controller.abort();
  controller.abort();
  finish("done");
  assert.equal(await running.then((v) => (events.push(v), v)), "done");
  assert.deepEqual(events, ["cancelled", "done"]);
  assert.equal(cancels, 1);
  assert.equal(listeners(controller.signal), 0);
  // A statement that settles before any abort leaves no listener behind, and a cancel that throws leaves the statement to settle.
  const long = new AbortController();
  for (let i = 0; i < 50; i++) await whileRunning(Promise.resolve(i), long.signal, () => assert.fail("no abort"));
  assert.equal(listeners(long.signal), 0);
  const failing = whileRunning(Promise.reject(new Error("statement")), AbortSignal.abort(), () => {
    throw new Error("cancel");
  });
  await assert.rejects(failing, { message: "statement" });
});

test("a driver that can't cancel a statement once sent runs it to its end: PGlite resolves after a mid-statement abort", { skip: !existsSync(join(DRIVERS, "@electric-sql", "pglite")) && "lab/drivers is not installed" }, async () => {
  const { PGlite } = driver("@electric-sql/pglite");
  const db = new PGlite();
  try {
    const signal = AbortSignal.timeout(50);
    assert.deepEqual(await sleep.run(db, { s: 0.3 }, { signal }), [""]);
    assert.equal(signal.aborted, true);
    assert.equal(listeners(signal), 0);
  } finally {
    await db.close();
  }
});

/** Runs `run`, and how long it took to settle, with what. */
async function timed<T>(run: () => Promise<T>): Promise<{ ms: number; value?: T; error?: unknown }> {
  const start = performance.now();
  try {
    return { ms: performance.now() - start, value: await run() };
  } catch (error) {
    return { ms: performance.now() - start, error };
  }
}

/** A statement a 100 ms signal never reached: it ran to its end and resolved. */
async function runsToItsEnd<T>(run: (signal: AbortSignal) => Promise<T>): Promise<T> {
  const signal = AbortSignal.timeout(100);
  const value = await run(signal);
  assert.equal(signal.aborted, true);
  assert.equal(listeners(signal), 0);
  return value;
}

/** A statement of five seconds a signal of `after` ms (150 by default) cancelled on the server: rejected with the signal's reason well before it would have ended. */
async function cancels(run: (signal: AbortSignal) => Promise<unknown>, after = 150) {
  const signal = AbortSignal.timeout(after);
  const { ms, error } = await timed(() => run(signal));
  assert.equal(error, signal.reason, `rejected with ${String(error)}`);
  assert.ok(ms < 3000, `took ${ms} ms`);
  assert.equal(listeners(signal), 0);
}

test("pg: a signal is checked before the statement is sent, and a statement sent runs to its end, on a Pool, a Client and a PoolClient", { skip: pgLive || (!existsSync(join(DRIVERS, "pg")) && "lab/drivers is not installed") }, async () => {
  const pg = driver("pg");
  const pool = new pg.Pool({ connectionString: PG, max: 1 });
  const client = new pg.Client(PG);
  await client.connect();
  try {
    for (const c of [pool, client]) {
      assert.deepEqual(await runsToItsEnd((signal) => sleep.run(c, { s: 0.3 }, { signal })), [""]);
      await assert.rejects(sleep.run(c, { s: 1 }, { signal: AbortSignal.abort() }), { name: "AbortError" });
    }
    const checkedOut = await pool.connect();
    try {
      assert.deepEqual(await runsToItsEnd((signal) => sleep.run(checkedOut, { s: 0.3 }, { signal })), [""]);
    } finally {
      checkedOut.release();
    }
    // The database's own error stands on a driver that never took the signal: `.try()` still gives it.
    await client.query("create temp table taken (id int primary key); insert into taken values (1)");
    const duplicate = defineQuery<Record<never, never>, never, "none", "postgres">({ dialect: "postgres", sql: "insert into taken select 1 from pg_sleep(0.3)", params: [], cardinality: "none" });
    const signal = AbortSignal.timeout(100);
    const result = await duplicate.try(client, {}, { signal });
    assert.equal(signal.aborted, true);
    assert.equal(result.error?.code, "23505");
  } finally {
    await client.end();
    await pool.end();
  }
});

test("postgres.js 4.2 and Drizzle's Postgres driver: a running statement is cancelled on the server, inside a transaction too; on postgres.js 3 it runs to its end", { skip: pgLive }, async () => {
  const v3 = driver("postgres-3")(PG!, { max: 1, onnotice: () => {} });
  try {
    assert.deepEqual(await runsToItsEnd((signal) => sleep.run(v3, { s: 0.3 }, { signal })), [""]);
    await assert.rejects(sleep.run(v3, { s: 1 }, { signal: AbortSignal.abort() }), { name: "AbortError" });
  } finally {
    await v3.end();
  }
  for (const name of ["postgres"]) {
    const sql = driver(name)(PG!, { max: 1, onnotice: () => {} });
    try {
      await cancels((signal) => sleep.run(sql, { s: 5 }, { signal }));
      assert.equal(await one.run(sql), 1);
      // A query waiting for the pool's one connection is cancelled before it is sent, which postgres.js reports as its own 57014.
      const holding = sleep.run(sql, { s: 0.5 });
      await cancels((signal) => sleep.run(sql, { s: 5 }, { signal }), 100);
      assert.deepEqual(await holding, [""]);
      // A cancelled statement fails its transaction, as any error does, and postgres.js rolls it back.
      await assert.rejects(
        sql.begin(async (tx: unknown) => {
          await cancels((signal) => sleep.run(tx as never, { s: 5 }, { signal }));
          await one.run(tx as never);
        }),
        { name: "PostgresError" },
      );
      assert.equal(await one.run(sql), 1);
    } finally {
      await sql.end();
    }
  }
  // Drizzle's driver rejects the moment its signal aborts, before the cancel lands, so a statement that may write runs to its end.
  const { createPool } = driver("drizzle-orm/postgres/client");
  const pool = createPool(PG);
  try {
    await cancels((signal) => readSleep.run(pool, { s: 5 }, { signal }));
    assert.equal(await one.run(pool), 1);
    assert.deepEqual(await runsToItsEnd((signal) => sleep.run(pool, { s: 0.3 }, { signal })), [""]);
  } finally {
    await pool.end();
  }
});

test("Knex: a wait for a connection of an exhausted pool ends when the signal aborts, and the connection that comes later goes back unused", { skip: pgLive || (!existsSync(join(DRIVERS, "knex")) && "lab/drivers is not installed") }, async () => {
  const knex = driver("knex")({ client: "pg", connection: PG, pool: { min: 0, max: 1 } });
  try {
    const held = knex.transaction();
    const tx = await held;
    const { ms, error } = await timed(() => one.run(knex, {}, { signal: AbortSignal.timeout(150) }));
    assert.equal((error as Error)?.name, "TimeoutError");
    assert.ok(ms < 1000, `took ${ms} ms`);
    await tx.commit();
    assert.equal(await one.run(knex), 1);
    assert.deepEqual(await runsToItsEnd((signal) => sleep.run(knex, { s: 0.3 }, { signal })), [""]);
  } finally {
    await knex.destroy();
  }
});

test("ClickHouse: a running statement that writes nothing is killed on the server by its query id, and one that may write runs to its end", { skip: clickhouseLive }, async () => {
  const { createClient } = driver("@clickhouse/client");
  const client = createClient({ url: CLICKHOUSE, log: { level: 127 } });
  const slow = defineQuery<Record<never, never>, number, "many", "clickhouse">({ dialect: "clickhouse", sql: "select sleepEachRow(0.5) from numbers(10) settings max_block_size = 1", params: [], value: true, readOnly: true });
  // The same statement, defined as one that may write: ClickHouse keeps what a killed write wrote, so it isn't killed.
  const mayWrite = defineQuery<Record<never, never>, number, "many", "clickhouse">({ dialect: "clickhouse", sql: "select sleepEachRow(0.1) from numbers(3) settings max_block_size = 1", params: [], value: true });
  const once = defineQuery<Record<never, never>, number, "one", "clickhouse">({ dialect: "clickhouse", sql: "select 1", params: [], cardinality: "one", value: true });
  try {
    await cancels((signal) => slow.run(client, {}, { signal }));
    await cancels((signal) => slow.try(client, {}, { signal }));
    // On a client with one socket, which the statement holds, the abort frees it for the KILL, before the response has begun and once its rows are streaming.
    const single = createClient({ url: CLICKHOUSE, log: { level: 127 }, max_open_connections: 1 });
    try {
      await cancels((signal) => slow.run(single, {}, { signal }));
      await cancels((signal) => slow.run(single, {}, { signal }), 1200);
      assert.equal(await once.run(single), 1);
    } finally {
      await single.close();
    }
    assert.equal(await once.run(client), 1);
    assert.deepEqual(await runsToItsEnd((signal) => mayWrite.run(client, {}, { signal })), [0, 0, 0]);
    // The KILL is asynchronous: each killed query leaves the server's list of processes once it stops, within a few of its blocks.
    const running = async () => {
      const left = await client.query({ query: "select count() as n from system.processes where query like '%sleepEachRow(0.5)%' and query not like '%system.processes%'", format: "JSONEachRow" });
      return Number(((await left.json()) as { n: string | number }[])[0]?.n);
    };
    const until = performance.now() + 3000;
    while ((await running()) > 0 && performance.now() < until) await new Promise((resolve) => setTimeout(resolve, 100));
    assert.equal(await running(), 0);
  } finally {
    await client.close();
  }
});

// MySQL's SLEEP() returns 1 when its statement is killed, so a statement that only sleeps would
// succeed: sleeping on two rows, the second checks the kill and fails the statement.
const mysqlSleep = defineQuery<{ s: number }, bigint, "many", "mysql">({ dialect: "mysql", sql: "select sleep(?) from (select 1 union all select 2) t", params: ["s"], value: true });
const mysqlOne = defineQuery<Record<never, never>, bigint, "one", "mysql">({ dialect: "mysql", sql: "select 1", params: [], cardinality: "one", value: true });

test("mysql2 takes the signal of a statement that writes nothing, in execute()'s options, and none for one that may write", async () => {
  const seen: object[] = [];
  const client = { execute: async (options: object) => (seen.push(options), [[], []]), query: async () => [[], []] };
  const write = defineQuery<Record<never, never>, never, "none", "mysql">({ dialect: "mysql", sql: "delete from t", params: [], cardinality: "none" });
  const read = defineQuery<Record<never, never>, unknown, "many", "mysql">({ dialect: "mysql", sql: "select 1", params: [], readOnly: true });
  const signal = new AbortController().signal;
  await write.run(client as never, {}, { signal });
  await read.run(client as never, {}, { signal });
  assert.deepEqual(seen.map((options) => (options as { signal?: unknown }).signal), [undefined, signal]);
});

test("MySQL: a signal is checked before the statement is sent, and a statement sent runs to its end on a mysql2 that takes no signal, and on mariadb and Knex", { skip: mysqlLive || (!existsSync(join(DRIVERS, "mariadb")) && "lab/drivers is not installed") }, async () => {
  const mysql = driver("mysql2/promise");
  const conn = await mysql.createConnection(MYSQL);
  const pool = mysql.createPool({ uri: MYSQL, connectionLimit: 1 });
  const url = new URL(MYSQL!);
  const mariadb = driver("mariadb");
  const options = { host: url.hostname, port: Number(url.port), user: decodeURIComponent(url.username), password: decodeURIComponent(url.password) };
  const mariaPool = mariadb.createPool({ ...options, connectionLimit: 1 });
  const mariaConn = await mariadb.createConnection(options);
  const knex = driver("knex")({ client: "mysql2", connection: MYSQL, pool: { min: 0, max: 1 } });
  try {
    for (const client of [conn, pool, mariaPool, mariaConn, knex]) {
      assert.deepEqual(await runsToItsEnd((signal) => mysqlSleep.run(client, { s: 0.15 }, { signal })), [0n, 0n]);
      await assert.rejects(mysqlOne.run(client, {}, { signal: AbortSignal.abort() }), { name: "AbortError" });
    }
    const checkedOut = await pool.getConnection();
    try {
      assert.deepEqual(await runsToItsEnd((signal) => mysqlSleep.run(checkedOut, { s: 0.15 }, { signal })), [0n, 0n]);
    } finally {
      checkedOut.release();
    }
  } finally {
    await conn.end();
    await pool.end();
    await mariaPool.end();
    await mariaConn.end();
    await knex.destroy();
  }
});
