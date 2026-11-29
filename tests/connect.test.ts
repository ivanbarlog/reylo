import { test } from "node:test";
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { connect, createServer, type AddressInfo, type Server } from "node:net";
import { Session } from "../src/analyze.ts";
import { engine, reason, Unreachable } from "../src/engine.ts";
import { hostUrl } from "../src/host-url.ts";
import { nativeBinary } from "../src/native.ts";
import { mysqlStandIn } from "./mysql-stand-in.ts";
import { PG, PG_TLS, MYSQL, driver, mysqlDatabase, mysqlLive, pgLive, postgresDatabase } from "./helpers.ts";

const noPg = !PG && "REYLO_TEST_PG names no server";
const noPgTls = !PG_TLS && "REYLO_TEST_PG_TLS names no server";
const noMysql = !MYSQL && "REYLO_TEST_MYSQL names no server";
// Node listens on no Unix socket on Windows, where a path names a named pipe.
const noUnixSockets = process.platform === "win32" && "Node opens no Unix socket on Windows";

/** A Unix socket in a directory of its own that pipes each connection to the TCP server `url` names, as a server listening on its socket. */
async function socketFor(url: string, name: string): Promise<{ dir: string; path: string; server: Server }> {
  const { hostname, port } = new URL(url);
  const dir = mkdtempSync(join(tmpdir(), "reylo-sock-"));
  const path = join(dir, name);
  const server = createServer((client) => {
    const upstream = connect(Number(port), hostname);
    client.on("error", () => upstream.destroy());
    upstream.on("error", () => client.destroy());
    client.pipe(upstream).pipe(client);
  });
  await new Promise<void>((done) => server.listen(path, done));
  return { dir, path, server };
}

test("reason reads a refused connection, an AggregateError with no message of its own", () => {
  const refused = Object.assign(new AggregateError([new Error("connect ECONNREFUSED ::1:1"), new Error("connect ECONNREFUSED 127.0.0.1:1")], ""), { code: "ECONNREFUSED" });
  assert.equal(reason(refused), "connect ECONNREFUSED ::1:1; connect ECONNREFUSED 127.0.0.1:1");
  assert.equal(reason(Object.assign(new Error(""), { code: "ETIMEDOUT" })), "ETIMEDOUT");
});

test("the engine reports a connection the server refuses as Unreachable, on Postgres and on MySQL", async () => {
  // A URL that names its user, which a machine's PGUSER (a Windows runner's) would otherwise make a refusal.
  for (const [dialect, url] of [["postgres", "postgres://postgres@127.0.0.1:1/x"], ["mysql", "mysql://root@127.0.0.1:1/x"]] as const) {
    const [r] = await Promise.allSettled([(await engine(dialect)).open(url)]);
    assert.equal(r!.status, "rejected", dialect);
    const e = (r as PromiseRejectedResult).reason;
    assert.ok(e instanceof Unreachable, `${dialect}: expected Unreachable, got ${e}`);
    assert.match(e.message, /refused/i, dialect);
  }
});

test("a Postgres URL that requires channel binding signs in over TLS, as a hosted Postgres's URLs ask", { skip: noPgTls }, async () => {
  // SCRAM's channel binding ties the password exchange to the TLS connection by the hash of the
  // server's certificate; `channel_binding=require` alone asks for TLS too.
  for (const query of ["sslmode=require&channel_binding=require", "channel_binding=require"]) {
    const c = await (await engine("postgres")).open(`${PG_TLS}?${query}`);
    assert.deepEqual((await c.analyze("select 1 as x")).columns.map((col) => col.name), ["x"], query);
    await c.close();
  }
});

test("a connection that fails at every address reports what a server answered, not only the last address's error", { skip: noPg }, async () => {
  // The server answers first, and an address that refuses the connection comes last: tokio-postgres
  // keeps only the last address's error, which alone would read as a network problem.
  const { username, host } = new URL(PG!);
  const [r] = await Promise.allSettled([(await engine("postgres")).open(`postgres://${username}@${host},127.0.0.1:1/reylo_no_such_database`)]);
  assert.equal(r!.status, "rejected");
  const message = reason((r as PromiseRejectedResult).reason);
  assert.match(message, /^[^;]*database "reylo_no_such_database" does not exist/);
  assert.match(message, /127\.0\.0\.1:1: error connecting to server/);
});

test("analyses waiting on a server that never answers fail together, at the one connect timeout", { timeout: 30_000 }, async () => {
  // A server that accepts the socket and never says anything: the engine gives up after its connect
  // timeout, and every analysis that waited on that one connection fails with it.
  const silent = createServer((socket) => socket.on("error", () => {}));
  await new Promise<void>((resolve) => silent.listen(0, "127.0.0.1", resolve));
  const root = mkdtempSync(join(tmpdir(), "reylo-silent-"));
  writeFileSync(join(root, "package.json"), "{}");
  const session = await Session.open(root, { DATABASE_URL: `postgres://postgres@127.0.0.1:${(silent.address() as AddressInfo).port}/x` });
  try {
    const t0 = Date.now();
    const results = await Promise.all([session.analyze("select 1"), session.analyze("select 2"), session.analyze("select 3")]);
    for (const r of results) {
      assert.ok(!r.ok);
      assert.equal(r.code, 5);
      assert.match(r.message, /^Cannot connect to the database at 127\.0\.0\.1:\d+\/x/);
    }
    assert.ok(Date.now() - t0 < 15_000, `took ${Date.now() - t0} ms`);
  } finally {
    await session.close();
    silent.close();
  }
});

test("the files a Postgres URL names are resolved from the working directory, as libpq resolves them", async () => {
  const { url } = await hostUrl("postgres://u@h/d?sslmode=verify-ca&sslrootcert=certs/root.pem&sslcert=%2Fabs%2Fc.pem&sslkey=k.pem&application_name=a+b");
  const params = new URLSearchParams(url.slice(url.indexOf("?") + 1));
  assert.equal(params.get("sslrootcert"), resolve("certs/root.pem"));
  assert.equal(params.get("sslcert"), resolve("/abs/c.pem"));
  assert.equal(params.get("sslkey"), resolve("k.pem"));
  // Every other parameter is passed on as written.
  assert.match(url, /&application_name=a\+b$/);
  assert.equal((await hostUrl("postgres://u@h/d?sslrootcert=system")).url, "postgres://u@h/d?sslrootcert=system");
  assert.equal((await hostUrl("mysql://root@h/d?ssl=true")).url, "mysql://root@h/d?ssl=true");
});

test("the engine refuses Supabase's transaction pooler before it connects, naming the session pooler, and keeps the password out of the message", async () => {
  const [r] = await Promise.allSettled([(await engine("postgres")).open("postgresql://postgres.abc:secret@aws-1-us-east-1.pooler.supabase.com:6543/postgres?sslmode=require")]);
  assert.equal(r!.status, "rejected");
  const e = (r as PromiseRejectedResult).reason as Error;
  assert.ok(!(e instanceof Unreachable), `expected a refusal, got ${e}`);
  assert.match(e.message, /^aws-1-us-east-1\.pooler\.supabase\.com:6543 is Supabase's transaction pooler, .*: point direct_url in \.reylo\.yaml at its session pooler, port 5432 on the same host, or at the direct connection$/);
  assert.doesNotMatch(e.message, /secret/);
});

test("a URL that names a Unix socket is opened through a bridge, on Postgres and on MySQL", { skip: noUnixSockets || noPg || noMysql }, async () => {
  const pg = await socketFor(PG!, ".s.PGSQL.5432");
  const my = await socketFor(MYSQL!, "mysql.sock");
  const { pathname: database, username } = new URL(PG!);
  try {
    for (const [dialect, url] of [
      ["postgres", `postgres://${username}@/${database.slice(1)}?host=${pg.dir}`],
      ["postgres", `postgres://${username}@${encodeURIComponent(pg.dir)}/${database.slice(1)}`],
      // A socket carries no TLS, whichever way the URL asks for it.
      ["postgres", `postgres://${username}@/${database.slice(1)}?host=${pg.dir}&ssl=true`],
      ["postgres", `postgres://${username}@/${database.slice(1)}?host=${pg.dir}&sslmode=verify-full`],
      ["mysql", `mysql://root@localhost/?socketPath=${encodeURIComponent(my.path)}`],
    ] as const) {
      const c = await (await engine(dialect)).open(url);
      assert.deepEqual((await c.analyze("select 1 as x")).columns.map((col) => col.name), ["x"], url);
      // The bridge's token never reaches the server, which shows a session's attributes to its accounts.
      if (dialect === "mysql") assert.deepEqual(await c.query("select count(*) from performance_schema.session_connect_attrs where attr_name = 'reylo_bridge'", []), [[0]]);
      await c.close();
    }
  } finally {
    pg.server.close();
    my.server.close();
  }
});

test("reylo analyze opens a Postgres Unix socket itself, without TLS, and reads no certificate file named for TLS", { skip: noUnixSockets || noPg }, async () => {
  const pg = await socketFor(PG!, ".s.PGSQL.5432");
  const { pathname: database, username } = new URL(PG!);
  const project = mkdtempSync(join(tmpdir(), "reylo-sock-project-"));
  try {
    const url = `postgres://${username}@/${database.slice(1)}?host=${pg.dir}&sslmode=verify-ca&sslrootcert=${encodeURIComponent(join(pg.dir, "missing.pem"))}`;
    writeFileSync(join(project, ".reylo.yaml"), `direct_url: ${JSON.stringify(url)}\n`);
    writeFileSync(join(project, "q.sql"), "select 1 as x");
    // Run asynchronously: the socket's server is this process's, which a synchronous run would stall.
    const run = await new Promise<{ code: number | null; stdout: string; stderr: string }>((done) => {
      const child = spawn(nativeBinary(), ["analyze", "q.sql", "--format", "json"], { cwd: project, timeout: 30_000 });
      let stdout = "", stderr = "";
      child.stdout.on("data", (chunk) => (stdout += chunk));
      child.stderr.on("data", (chunk) => (stderr += chunk));
      child.on("close", (code) => done({ code, stdout, stderr }));
    });
    assert.equal(run.code, 0, run.stderr + run.stdout);
    assert.deepEqual(JSON.parse(run.stdout).result.columns.map((col: { name: string }) => col.name), ["x"]);
  } finally {
    pg.server.close();
  }
});

test("a json or jsonb column of a Postgres query reads as its value, as the server-side extension's answers do", { skip: noPg }, async () => {
  const c = await (await engine("postgres")).open(PG!);
  try {
    const rows = await c.query(`select '{"a": [1, null]}'::pg_catalog.jsonb as b, '[true]'::pg_catalog.json as j, null::pg_catalog.jsonb as n`, []);
    assert.deepEqual(rows, [[{ a: [1, null] }, [true], null]]);
  } finally {
    await c.close();
  }
});

test("Postgres: where the role or the database sets another DateStyle than ISO, a statement that returns a date is an error before it runs", { skip: pgLive }, async () => {
  const { url, sql, drop } = await postgresDatabase("reylo_datestyle", "create table orders (id int primary key, ships_on date not null, placed_at timestamptz not null, days date[] not null)");
  try {
    await sql.unsafe(`alter database ${new URL(url).pathname.slice(1)} set datestyle = 'SQL, DMY'`);
    const diagnostics = async (at: string, statement: string) => {
      const c = await (await engine("postgres")).open(at);
      try {
        return (await c.analyze(statement)).diagnostics.map((d) => [d.code, d.message] as const);
      } finally {
        await c.close();
      }
    };
    const dated = await diagnostics(url, "select id, ships_on from orders");
    assert.deepEqual(dated.map(([code]) => code), [24]);
    assert.match(dated[0]![1], /^Column "ships_on" holds a date or a time, which this database writes in the SQL style \(its DateStyle is SQL, DMY, set on the role, the database or the server\) and \.run\(\) reads in the ISO style alone: set it to ISO, /);
    // Inside an array too; not inside JSON, which is ISO's text under every style, and not where no date is returned.
    assert.deepEqual((await diagnostics(url, "select days from orders")).map(([code]) => code), [24]);
    assert.deepEqual(await diagnostics(url, "select to_jsonb(o) as o, placed_at::text as written from orders o"), []);
    assert.deepEqual(await diagnostics(url, "select id from orders"), []);
    // The style the URL sets is the session's, as the message says.
    assert.deepEqual(await diagnostics(`${url}?options=-c%20datestyle%3DISO`, "select id, ships_on from orders"), []);
  } finally {
    await drop();
  }
});

test("Postgres: an analysis waits on another session's lock for at most 10 s, or the session's own shorter lock_timeout, once per statement, and nothing is kept as the statement's error", { skip: pgLive }, async () => {
  const { url, sql, drop } = await postgresDatabase("reylo_lock_wait", "create table users (id bigint primary key, name text not null); create table orders (id bigint primary key)");
  const e = await engine("postgres");
  const setting = async (at: string, name = "lock_timeout") => {
    const c = await e.open(at);
    try {
      return ((await c.query(`select pg_catalog.current_setting('${name}')`, [])) as [[string]])[0][0];
    } finally {
      await c.close();
    }
  };
  const c = await e.open(`${url}?options=-c%20lock_timeout%3D1s`);
  try {
    assert.equal(await setting(url), "10s");
    assert.equal(await setting(`${url}?options=-c%20lock_timeout%3D1min`), "10s");
    assert.equal(await setting(`${url}?options=-c%20lock_timeout%3D1s`), "1s");
    // A backend waiting on a lock notices its client gone by this check alone, which a server on a platform it cannot check on refuses; the bound on the wait holds either way.
    const checks = await sql.begin((tx: any) => tx.unsafe("set local client_connection_check_interval = '100ms'")).then(() => true, () => false);
    assert.equal(await setting(url, "client_connection_check_interval"), checks ? "100ms" : "0");
    const locked = (err: Error) => !(err instanceof Unreachable) && err.message === "A table this statement names is locked by another session, and the analysis stopped waiting for it at lock_timeout. Run it again once the lock is released: pg_locks lists the session that holds it";
    // An alter table left open in another session holds the table's lock until its transaction ends.
    await sql.begin(async (tx: any) => {
      await tx.unsafe("alter table users add column email text");
      await assert.rejects(c.analyze("select id, name from users where id = :id"), locked);
      // A statement that the engine describes more than once, for its JSON shape, waits out the lock once.
      const started = Date.now();
      await assert.rejects(c.analyze("select to_jsonb(u) as u from users u"), locked);
      assert.ok(Date.now() - started < 1800, `waited ${Date.now() - started} ms`);
      // The next statement waits behind none of those describes.
      const next = Date.now();
      assert.deepEqual((await c.analyze("select id from orders")).columns.map((col) => col.name), ["id"]);
      assert.ok(Date.now() - next < 900, `waited ${Date.now() - next} ms`);
    });
    assert.deepEqual((await c.analyze("select id, name from users where id = :id")).columns.map((col) => col.name), ["id", "name"]);
  } finally {
    await c.close();
    await drop();
  }
});

test("Postgres: an analysis cancelled while it waits on another session's lock, as by a statement_timeout shorter than the engine's bound, fails and nothing is kept as the statement's error", { skip: pgLive }, async () => {
  const { url, sql, drop } = await postgresDatabase("reylo_lock_cancel", "create table users (id bigint primary key, name text not null)");
  const c = await (await engine("postgres")).open(`${url}?options=-c%20statement_timeout%3D1s`);
  try {
    await sql.begin(async (tx: any) => {
      await tx.unsafe("alter table users add column email text");
      await assert.rejects(c.analyze("select id, name from users where id = :id"), (err: Error) => !(err instanceof Unreachable) && err.message === "The server cancelled the analysis of this statement: canceling statement due to statement timeout (57014)");
    });
    assert.deepEqual((await c.analyze("select id, name from users where id = :id")).columns.map((col) => col.name), ["id", "name"]);
  } finally {
    await c.close();
    await drop();
  }
});

test("Postgres: an analysis whose describe is cancelled before another of its round waits out lock_timeout fails at the lock timeout, and the next statement on the same handle answers while the lock is still held", { skip: pgLive }, async () => {
  const { url, sql, drop } = await postgresDatabase("reylo_lock_cancel_round", "create table posts (id bigint primary key); create table orders (id bigint primary key)");
  const e = await engine("postgres");
  const c = await e.open(`${url}?options=-c%20lock_timeout%3D1s`);
  const watch = await e.open(url);
  // Three WITH queries over one table, which the engine describes together in one round once the catalog's answers are kept.
  const statement = (x: number, y: number, z: number) => `with a as (select id from posts where id = ${x}), b as (select id from posts where id = ${y}), c as (select id from posts where id = ${z}) select a.id as a_id, b.id as b_id, c.id as c_id from a, b, c`;
  try {
    const session = Number(((await c.query("select pg_catalog.pg_backend_pid()", [])) as [[unknown]])[0][0]);
    await c.analyze(statement(4, 5, 6));
    await sql.begin(async (tx: any) => {
      await tx.unsafe("lock table posts in access exclusive mode");
      const analyzing = c.analyze(statement(1, 2, 3));
      for (let tries = 0; ((await watch.query(`select pid from pg_catalog.pg_stat_activity where pid = ${session} and wait_event_type = 'Lock'`, [])) as unknown[]).length === 0; tries++) {
        assert.ok(tries < 100, "the analysis never waited for the table's lock");
        await new Promise((done) => setTimeout(done, 50));
      }
      // The round's first describe is cancelled; the next waits out lock_timeout, the rest still queued behind it.
      await watch.query(`select pg_catalog.pg_cancel_backend(${session})`, []);
      await assert.rejects(analyzing, (err: Error) => !(err instanceof Unreachable) && err.message === "A table this statement names is locked by another session, and the analysis stopped waiting for it at lock_timeout. Run it again once the lock is released: pg_locks lists the session that holds it");
      assert.deepEqual((await c.analyze("select id from orders")).columns.map((col) => col.name), ["id"]);
      // The session is given up on, with the round's last describe still queued on it: the handle goes on in another.
      assert.notEqual(Number(((await c.query("select pg_catalog.pg_backend_pid()", [])) as [[unknown]])[0][0]), session);
    });
  } finally {
    await watch.close();
    await c.close();
    await drop();
  }
});

test("Postgres: an analysis whose describe is the deadlock victim of a session that locks the tables it joins in the other order fails, and nothing is kept as the statement's error", { skip: pgLive }, async () => {
  const { url, sql, drop } = await postgresDatabase("reylo_deadlock", "create table t1 (id bigint primary key, a text not null); create table t2 (id bigint primary key, b text not null)");
  const e = await engine("postgres");
  const c = await e.open(url);
  const watch = await e.open(url);
  const statement = "select t1.a, t2.b from t1 join t2 on t2.id = t1.id where t1.id = :id";
  try {
    const session = Number(((await c.query("select pg_catalog.pg_backend_pid()", [])) as [[unknown]])[0][0]);
    let analyzing: Promise<unknown> | undefined;
    await sql.begin(async (tx: any) => {
      // This session checks for a deadlock long after the analysis's does, at its default of 1 s, so the analysis is the one chosen to end it.
      await tx.unsafe("set local deadlock_timeout = '30s'");
      await tx.unsafe("lock table t2 in access exclusive mode");
      // The describe holds t1, which it reads first, and waits for t2.
      analyzing = c.analyze(statement).then(() => "answered", (err: Error) => err);
      for (let tries = 0; ((await watch.query(`select pid from pg_catalog.pg_stat_activity where pid = ${session} and wait_event_type = 'Lock'`, [])) as unknown[]).length === 0; tries++) {
        assert.ok(tries < 100, "the analysis never waited for t2's lock");
        await new Promise((done) => setTimeout(done, 50));
      }
      // Waiting for t1 closes the cycle, and the lock is granted once the describe has ended.
      await tx.unsafe("lock table t1 in access exclusive mode");
    });
    const failed = await analyzing;
    assert.ok(failed instanceof Error && !(failed instanceof Unreachable), `the analysis ${String(failed)}`);
    assert.equal(failed.message, "The server failed the analysis of this statement for a reason of its own, so run it again: deadlock detected (40P01)");
    assert.deepEqual((await c.analyze(statement)).columns.map((col) => col.name), ["a", "b"]);
  } finally {
    await watch.close();
    await c.close();
    await drop();
  }
});

test("Postgres: a session a lock timeout gives up on is closed, so a role allowed one connection analyzes the next statement while the lock is still held", { skip: pgLive }, async (t) => {
  const { url, sql, drop } = await postgresDatabase("reylo_lock_one", "create table users (id bigint primary key, name text not null); create table orders (id bigint primary key)");
  if (!(await sql.begin((tx: any) => tx.unsafe("set local client_connection_check_interval = '100ms'")).then(() => true, () => false))) {
    await drop();
    t.skip("this server cannot notice a client gone while a statement waits on a lock, as Postgres on Windows cannot");
    return;
  }
  const role = `reylo_lock_one_${process.pid}`;
  const sessions = async () => ((await sql.unsafe(`select pid from pg_catalog.pg_stat_activity where usename = '${role}'`)) as unknown[]).length;
  await sql.unsafe(`drop role if exists ${role}`);
  await sql.unsafe(`create role ${role} login connection limit 1`);
  const at = new URL(url);
  at.username = role;
  // Longer than the replacement is asked again for, so that only the server's check for a client gone ends the old session's queued wait in time.
  const c = await (await engine("postgres")).open(`${at.href}?options=-c%20lock_timeout%3D3s`);
  try {
    await sql.begin(async (tx: any) => {
      await tx.unsafe("alter table users add column email text");
      // The engine describes this statement more than once, for its JSON shape, so a describe is still queued behind the lock on the session given up on.
      await assert.rejects(c.analyze("select to_jsonb(u) as u from users u"), (err: Error) => err.message.startsWith("A table this statement names is locked by another session"));
      // At once, on the same handle: the role's one slot is the old session's until the server has seen it close.
      assert.deepEqual((await c.analyze("select id from orders")).columns.map((col) => col.name), ["id"]);
    });
    assert.equal(await sessions(), 1);
  } finally {
    await c.close();
    await sql.unsafe(`select pg_catalog.pg_terminate_backend(pid) from pg_catalog.pg_stat_activity where usename = '${role}'`);
    await sql.unsafe(`drop role if exists ${role}`);
    await drop();
  }
});

test("reylo analyze and reylo generate stop waiting on another session's lock at 10 s, as the type check does", { skip: pgLive }, async () => {
  const { url, sql, drop } = await postgresDatabase("reylo_lock_wait_cli", "create table users (id bigint primary key, name text not null)");
  const project = mkdtempSync(join(tmpdir(), "reylo-lock-project-"));
  writeFileSync(join(project, ".reylo.yaml"), `direct_url: ${JSON.stringify(url)}\n`);
  writeFileSync(join(project, "q.sql"), "select id, name from users where id = :id");
  try {
    await sql.begin(async (tx: any) => {
      await tx.unsafe("alter table users add column email text");
      // The lock is the server's to hold, so a synchronous run stalls nothing it needs.
      // The generator runs under no lock_timeout of its own, so only the engine's bound ends its wait; it reads the schema's fingerprint first, whose catalog functions wait on the same lock. The analysis takes a shorter one from its URL.
      for (const [args, said] of [
        [["analyze", "q.sql", "--url", `${url}?options=-c%20lock_timeout%3D1s`], /A table this statement names is locked by another session, and the analysis stopped waiting for it at lock_timeout/],
        [["generate", "rust-sqlx", "q.sql", "--out", "queries.rs"], /the schema fingerprint failed: canceling statement due to lock timeout/],
      ] as const) {
        const run = spawnSync(nativeBinary(), args, { cwd: project, encoding: "utf8", timeout: 20_000 });
        assert.equal(run.signal, null, `reylo ${args.join(" ")} was still waiting after 20 s`);
        assert.notEqual(run.status, 0, args.join(" "));
        assert.match(run.stderr + run.stdout, said, args.join(" "));
      }
    });
  } finally {
    await drop();
  }
});

test("MySQL: an analysis queued behind an alter table waits for at most 10 s, or the session's own shorter lock_wait_timeout, and nothing is kept as the statement's error", { skip: mysqlLive }, async () => {
  const { url, db, rows, drop } = await mysqlDatabase("reylo_lock_wait", "create table users (id bigint primary key, name text not null)");
  const u = new URL(url);
  const alterer = await driver("mysql2/promise").createConnection({ host: u.hostname, port: Number(u.port), user: decodeURIComponent(u.username) || "root", password: decodeURIComponent(u.password), database: u.pathname.slice(1) });
  const c = await (await engine("mysql")).open(url);
  let altering: Promise<unknown> | undefined;
  try {
    assert.equal(Number(((await c.query("select @@session.lock_wait_timeout", [])) as [[unknown]])[0][0]), 10);
    await c.query("set session lock_wait_timeout = 1", []);
    const statement = "select id, name from users where id = :id";
    // A transaction that has read the table, and an alter table waiting for it to end: every new statement on the table queues behind the alter.
    await db.query("begin");
    await db.query("select * from users");
    altering = alterer.query("alter table users add column email text");
    for (let tries = 0; (await rows("select id from performance_schema.processlist where state = 'Waiting for table metadata lock'")).length === 0; tries++) {
      assert.ok(tries < 100, "the alter table never waited for the table's metadata lock");
      await new Promise((done) => setTimeout(done, 50));
    }
    await assert.rejects(c.analyze(statement), (err: Error) => !(err instanceof Unreachable) && err.message === "A table this statement names is locked by another session, and the analysis stopped waiting for it at lock_wait_timeout. Run it again once the lock is released: SHOW PROCESSLIST lists the session that holds it");
    await db.query("commit");
    await altering;
    assert.deepEqual((await c.analyze(statement)).columns.map((col) => col.name), ["id", "name"]);
  } finally {
    // The open transaction is what the alter waits for: ended first, so that nothing below waits behind it.
    await db.query("rollback").catch(() => {});
    await altering?.catch(() => {});
    await c.close();
    await alterer.end();
    await drop();
  }
});

test("MySQL: an analysis interrupted by KILL QUERY while it waits behind an alter table fails and nothing is kept as the statement's error", { skip: mysqlLive }, async () => {
  const { url, db, rows, drop } = await mysqlDatabase("reylo_lock_kill", "create table users (id bigint primary key, name text not null)");
  const u = new URL(url);
  const alterer = await driver("mysql2/promise").createConnection({ host: u.hostname, port: Number(u.port), user: decodeURIComponent(u.username) || "root", password: decodeURIComponent(u.password), database: u.pathname.slice(1) });
  const c = await (await engine("mysql")).open(url);
  let altering: Promise<unknown> | undefined;
  try {
    const session = Number(((await c.query("select connection_id()", [])) as [[unknown]])[0][0]);
    const altererSession = Number(((await alterer.query("select connection_id() as id")) as [[{ id: unknown }]])[0][0].id);
    const statement = "select id, name from users where id = :id";
    // A transaction that has read the table, and an alter table waiting for it to end: the analysis's prepare, sent once the alter waits, queues behind it, within the engine's 10 s bound, until it is killed.
    await db.query("begin");
    await db.query("select * from users");
    altering = alterer.query("alter table users add column email text");
    for (let tries = 0; (await rows(`select id from performance_schema.processlist where id = ${altererSession} and state = 'Waiting for table metadata lock'`)).length === 0; tries++) {
      assert.ok(tries < 100, "the alter table never waited for the table's metadata lock");
      await new Promise((done) => setTimeout(done, 50));
    }
    const analyzing = c.analyze(statement);
    for (let tries = 0; (await rows(`select id from performance_schema.processlist where id = ${session} and state = 'Waiting for table metadata lock'`)).length === 0; tries++) {
      assert.ok(tries < 100, "the analysis never waited for the table's metadata lock");
      await new Promise((done) => setTimeout(done, 50));
    }
    // Its rejection is handled from before the kill, so it is never unhandled for a moment.
    await Promise.all([assert.rejects(analyzing, (err: Error) => !(err instanceof Unreachable) && err.message === "The server interrupted the analysis of this statement: Query execution was interrupted (1317)"), db.query(`kill query ${session}`)]);
    await db.query("commit");
    await altering;
    assert.deepEqual((await c.analyze(statement)).columns.map((col) => col.name), ["id", "name"]);
  } finally {
    // The open transaction is what the alter waits for: ended first, so that nothing below waits behind it.
    await db.query("rollback").catch(() => {});
    await altering?.catch(() => {});
    await c.close();
    await alterer.end();
    await drop();
  }
});

test("a connection the server closed while it sat idle is opened again for the next request, on Postgres and on MySQL", { skip: noPg || noMysql }, async () => {
  for (const [dialect, url, id, kill] of [
    ["postgres", PG!, "select pg_backend_pid()", (n: unknown) => `select pg_terminate_backend(${n})`],
    ["mysql", MYSQL!, "select connection_id()", (n: unknown) => `kill ${n}`],
  ] as const) {
    const e = await engine(dialect);
    const [c, other] = [await e.open(url), await e.open(url)];
    try {
      const [[backend]] = (await c.query(id, [])) as [[unknown]];
      await other.query(kill(backend), []).catch(() => {});
      await new Promise((done) => setTimeout(done, 300));
      assert.deepEqual((await c.analyze("select 2 as y")).columns.map((col) => col.name), ["y"], dialect);
      const [[again]] = (await c.query(id, [])) as [[unknown]];
      assert.notEqual(again, backend, dialect);
    } finally {
      await c.close();
      await other.close();
    }
  }
});

test("a connection waiting on a server that never answers holds up no other connection", { skip: noPg }, async () => {
  const silent = createServer((socket) => socket.on("error", () => {}));
  await new Promise<void>((done) => silent.listen(0, "127.0.0.1", done));
  try {
    const e = await engine("postgres");
    const waiting = e.open(`postgres://postgres@127.0.0.1:${(silent.address() as AddressInfo).port}/x`).catch((err: unknown) => err);
    const healthy = (async () => {
      const c = await e.open(PG!);
      try {
        return (await c.analyze("select 3 as z")).columns.map((col) => col.name);
      } finally {
        await c.close();
      }
    })();
    // The healthy connection's analysis ends while the other still waits out its connect timeout.
    assert.equal(await Promise.race([healthy.then(() => "healthy"), waiting.then(() => "silent")]), "healthy");
    assert.deepEqual(await healthy, ["z"]);
    assert.ok((await waiting) instanceof Unreachable);
  } finally {
    silent.close();
  }
});

test("the engine runs under Node's watch mode", () => {
  // `node --watch` runs its process with WATCH_REPORT_DEPENDENCIES set, which reports each module
  // the process and its workers load to the watcher; the engine's children are no Node processes.
  const script = `const { engine } = await import(${JSON.stringify(new URL("../src/engine.ts", import.meta.url).href)});
const c = await (await engine("sqlite")).open(":memory:");
console.log((await c.analyze("select 1 as x")).columns[0].name);
await c.close();`;
  const run = spawnSync(process.execPath, ["--input-type=module", "-e", script], { env: { ...process.env, WATCH_REPORT_DEPENDENCIES: "1" }, encoding: "utf8", timeout: 30_000 });
  assert.equal(run.stderr, "");
  assert.equal(run.stdout.trim(), "x");
});

/** A connection to `url`'s host and port that writes `bytes`, and resolves with what it read once the bridge closed it. */
async function knock(url: string, bytes: Buffer): Promise<Buffer> {
  const { hostname, port } = new URL(url.replace(/^[a-z]+:/, "http:"));
  const socket = connect(Number(port), hostname);
  const read: Buffer[] = [];
  socket.on("data", (chunk: Buffer) => read.push(chunk));
  socket.on("error", () => {});
  socket.write(bytes);
  await new Promise((done) => socket.on("close", done));
  return Buffer.concat(read);
}

test("the bridge to a Unix socket closes a connection that does not carry its token, before the server reads it", { skip: noUnixSockets }, async () => {
  // Postgres: the socket is not even opened for a connection that does not open with the token.
  const dir = mkdtempSync(join(tmpdir(), "reylo-sock-"));
  let reached = 0;
  const pgSocket = createServer((socket) => {
    reached++;
    socket.destroy();
  });
  await new Promise<void>((done) => pgSocket.listen(join(dir, ".s.PGSQL.5432"), done));
  // MySQL: the server speaks first, so the stand-in is reached, but no login reaches it.
  const standIn = await mysqlStandIn({ version: "8.4.6" });
  const my = await socketFor(`mysql://root@127.0.0.1:${standIn.port}`, "mysql.sock");
  try {
    const pg = await hostUrl(`postgres://postgres@/app?host=${dir}`);
    assert.ok(pg.bridge && pg.url.startsWith("postgres://postgres@127.0.0.1:"), pg.url);
    // A startup message for user postgres, as another local process would send it.
    const startup = Buffer.from("\0\0\0\x24\0\x03\0\0user\0postgres\0database\0app\0\0", "latin1");
    assert.equal((await knock(pg.url, Buffer.concat([startup, startup]))).length, 0);
    assert.equal(reached, 0);
    pg.close();
    const mysql = await hostUrl(`mysql://root@localhost/app?socketPath=${encodeURIComponent(my.path)}`);
    assert.ok(mysql.bridge && mysql.url.startsWith("mysql://root@127.0.0.1:"), mysql.url);
    // A login with no connection attributes, after the greeting the bridge passes on.
    const login = Buffer.alloc(36);
    login.writeUIntLE(32, 0, 3);
    login[3] = 1;
    login.writeUInt32LE(0x200 | 0x8000, 4);
    const greeting = await knock(mysql.url, login);
    assert.ok(greeting.length > 4 && greeting[4] === 10, "the greeting reached the client");
    // The greeting's capabilities offer no TLS, so the login that answers it is read in plain text.
    // After the protocol byte and the version, the connection id (4), the scramble's first part (8) and a filler byte.
    const capabilities = greeting.readUInt16LE(greeting.indexOf(0, 5) + 1 + 4 + 8 + 1);
    assert.equal(capabilities & 0x0800, 0);
    assert.deepEqual(standIn.tried, []);
    mysql.close();
  } finally {
    pgSocket.close();
    my.server.close();
    await standIn.close();
  }
});

test("a socket the bridge cannot open is reported with its reason, a Unix socket or a Windows named pipe", async () => {
  const path = process.platform === "win32" ? String.raw`\\.\pipe\reylo-no-such-socket` : join(mkdtempSync(join(tmpdir(), "reylo-sock-")), "mysql.sock");
  await assert.rejects((await engine("mysql")).open(`mysql://root@localhost/app?socketPath=${encodeURIComponent(path)}`), (e: Error) => e instanceof Unreachable && e.message.startsWith(`cannot open the socket ${path}: connect ENOENT`));
});

test("the bridge opens the MySQL socket mysql2 would, socketPath before socket, a + in its path a space", { skip: process.platform === "win32" && "its paths are Unix sockets, which Windows names as pipes" }, async () => {
  const dir = mkdtempSync(join(tmpdir(), "reylo-sock-"));
  for (const [query, path] of [
    [`socket=${dir}/a.sock&socketPath=${dir}/b.sock`, `${dir}/b.sock`],
    [`socketPath=${dir}/b.sock&socket=${dir}/a.sock`, `${dir}/b.sock`],
    [`socketPath=${dir}/a+b.sock`, `${dir}/a b.sock`],
  ]) {
    await assert.rejects((await engine("mysql")).open(`mysql://root@localhost/app?${query}`), (e: Error) => e instanceof Unreachable && e.message.startsWith(`cannot open the socket ${path}: connect ENOENT`), query);
  }
});

test("the URL alone names a Unix socket: PGHOST and PGPORT are never read", async () => {
  const saved = { PGHOST: process.env.PGHOST, PGPORT: process.env.PGPORT };
  process.env.PGHOST = "/var/run/postgresql";
  process.env.PGPORT = "5433";
  try {
    // As on a system with Unix sockets: the bridge itself is a TCP server, which every system opens.
    assert.equal((await hostUrl("postgres://u@/d", "linux")).bridge, undefined);
    const bridged = await hostUrl("postgres://u@/d?host=/var/run/postgresql", "linux");
    assert.ok(bridged.bridge);
    assert.match(bridged.url, /^postgres:\/\/u@127\.0\.0\.1:\d+\/d$/);
    bridged.close();
    // A port the URL leaves out is 5432, and a `port=` it names, even empty, replaces the URL's: libpq reads an empty one as 5432.
    await assert.rejects(hostUrl("postgres://u@/d?host=/var/run/postgresql", "win32"), (e: Error) => /\.s\.PGSQL\.5432,/.test(e.message));
    await assert.rejects(hostUrl("postgres://u@:6543/d?host=/var/run/postgresql&port=", "win32"), (e: Error) => /\.s\.PGSQL\.5432,/.test(e.message));
  } finally {
    for (const [name, value] of Object.entries(saved)) {
      if (value === undefined) delete process.env[name];
      else process.env[name] = value;
    }
  }
  // Node opens no Unix socket on Windows, so the URL is refused with what to write instead.
  await assert.rejects(hostUrl("postgres://u@/d?host=/var/run/postgresql", "win32"), (e: Error) => e instanceof Unreachable && /names the Unix socket \/var\/run\/postgresql\/\.s\.PGSQL\.5432, which Node cannot open on Windows: name the server's host and port/.test(e.message));
});
