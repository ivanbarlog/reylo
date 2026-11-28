import { test } from "node:test";
import assert from "node:assert/strict";
import { join } from "node:path";
import { Readable } from "node:stream";
import { runInNewContext } from "node:vm";
import { DatabaseSync } from "node:sqlite";
import { arrayLiteral } from "../src/execute.ts";
import { columnKind } from "../src/values.ts";
import { execute, executeSync, type QueryModule } from "./run.ts";
import { checks, defineQuery } from "../src/index.ts";
import type { EngineType, JsonSchema } from "../src/engine-type.ts";
import { array, checked, field, lite as liteType, my as myType, oneOf, pg as pgType, record } from "./descriptors.ts";
import { existsSync, mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { pathToFileURL } from "node:url";
import { engine as loadEngine, type EngineIo } from "../src/engine.ts";
import { marksOf, sqlModule } from "../src/loader.ts";
import { connect, createServer, type AddressInfo, type Socket } from "node:net";
import { closeSessions, DRIVERS, driver, handWritten, INDEX, MODULE, MYSQL, mysqlDatabase, mysqlLive, pgLive, plain, postgresDatabase, sqliteWasm } from "./helpers.ts";
import { neonSql, pgPool, postgresJsSql } from "./stand-ins.ts";

// Each fake client records what execute handed it and answers the way its driver does; the
// driver behaviour each one copies was checked against the real package (lab/driver-matrix).
type Call = { method: string; args: unknown[] };
const pg: QueryModule<"postgres"> = { dialect: "postgres", sql: "select :id::int as id, :name as name, :id as again", params: ["id", "name"] };
const my: QueryModule<"mysql"> = { dialect: "mysql", sql: "select :id as id, :name as name, :id as again", params: ["id", "name"] };
const lite: QueryModule<"sqlite"> = { dialect: "sqlite", sql: "select :id as id, :name as name, :id as again", params: ["id", "name"] };
const row = { id: 1, name: "ada", again: 1 };

test("postgres: query(text, values) → { rows }, as on pg, PGlite and Neon's Pool, with $n numbered once per name", async () => {
  const calls: Call[] = [];
  const client = pgPool(async (...args: unknown[]) => (calls.push({ method: "query", args }), { rows: [row], rowCount: 1 }));
  assert.deepEqual(await execute(client, pg, { id: 1, name: "ada" }), [row]);
  assert.deepEqual(calls, [{ method: "query", args: ["select $1::int as id, $2 as name, $1 as again", [1, "ada"]] }]);
});

test("a parameter left out binds NULL whatever its name: what every object answers for constructor, toString or __proto__ is no value, and a class's getter is one", async () => {
  const calls: unknown[][] = [];
  const client = pgPool(async (_text: string, values: unknown[]) => (calls.push(values), { rows: [], rowCount: 0 }));
  const q: QueryModule<"postgres"> = { dialect: "postgres", sql: "select :driver, :constructor, :toString, :__proto__", params: ["driver", "constructor", "toString", "__proto__"] };
  await execute(client, q, { driver: "Senna" });
  class Entry {
    get driver() {
      return "Prost";
    }
  }
  await execute(client, q, new Entry() as never);
  await execute(client, q, { driver: "Senna", constructor: "McLaren", toString: "s", ["__proto__"]: "p" } as never);
  assert.deepEqual(calls, [["Senna", null, null, null], ["Prost", null, null, null], ["Senna", "McLaren", "s", "p"]]);
});

test("postgres: a query() that resolves to the rows, as Neon's neon() from 1.0 and pg-promise do", async () => {
  const neon = neonSql(() => Promise.reject(new Error("not a template")), {
    query: async () => [row],
    // Neon's unsafe() builds a fragment for a template; it must never be taken for a query.
    unsafe: () => ({ sql: "fragment" }),
  });
  assert.deepEqual(await execute(neon as never, pg, { id: 1, name: "ada" }), [row]);
});

test("postgres: pg-promise gets a { text, values } object, so it binds instead of formatting $1 into the text", async () => {
  const calls: Call[] = [];
  // pg-promise types query() as resolving to any.
  const db = { manyOrNone: async () => [], query: async (...args: unknown[]): Promise<any> => (calls.push({ method: "query", args }), [row]) };
  const q: QueryModule<"postgres"> = { dialect: "postgres", sql: "select '$2' as literal, :id::int as id", params: ["id"] };
  assert.deepEqual(await execute(db, q, { id: 1 }), [row]);
  // With Reylo's decoder table, which answers every oid itself.
  const { types, ...bound } = calls[0]!.args[0] as { text: string; values: unknown[]; types: { getTypeParser(oid: number): (text: string) => unknown } };
  assert.deepEqual(bound, { text: "select '$2' as literal, $1::int as id", values: [1] });
  assert.equal(types.getTypeParser(20)("9007199254740993"), 9007199254740993n);
});

test("postgres: unsafe(text, values) → rows, as on postgres.js and Bun.sql and their transactions; postgres.js is asked to prepare the statement", async () => {
  const calls: Call[] = [];
  const tx = postgresJsSql((...args: unknown[]) => (calls.push({ method: "unsafe", args }), [{ id: "1", name: "ada", again: "1" }]), { id: 23, again: 23 });
  assert.deepEqual(await execute(tx, pg, { id: 1, name: "ada" }), [row]);
  assert.deepEqual(calls, [{ method: "unsafe", args: ["select $1::int as id, $2 as name, $1 as again", [1, "ada"], { prepare: true }] }]);
  // Bun.sql prepares a statement itself, and takes no options.
  const bunCalls: Call[] = [];
  const bun = { unsafe: (...args: unknown[]) => (bunCalls.push({ method: "unsafe", args }), Promise.resolve([row])), commitDistributed: async () => {} };
  assert.deepEqual(await execute(bun, pg, { id: 1, name: "ada" }), [row]);
  assert.deepEqual(bunCalls, [{ method: "unsafe", args: ["select $1::int as id, $2 as name, $1 as again", [1, "ada"]] }]);
  // Bun's SQL is a function with transaction(), an alias of begin(), as Neon's neon() is: it is still Bun.sql's.
  const callable = Object.assign(() => assert.fail("called as Neon's neon()"), { unsafe: bun.unsafe, commitDistributed: async () => {}, transaction: async () => {} });
  assert.deepEqual(await execute(callable as never, pg, { id: 1, name: "ada" }), [row]);
  assert.equal(bunCalls.length, 2);
});

// The module's `inputs`: :ids is an int4[] parameter, :data a jsonb one, :name text.
const typed: QueryModule<"postgres"> = {
  dialect: "postgres",
  sql: "select id from users where id = any(:ids) and name = :name and tags @> :data::jsonb",
  params: ["ids", "name", "data"],
  text: "select id from users where id = any($1) and name = $2 and tags @> $3::jsonb",
  order: ["ids", "name", "data"],
  inputs: { ids: { type: array(pgType("int4")) }, name: { type: pgType("text") }, data: { type: { kind: "json" } } },
};
const typedValues = { ids: [1, 3], name: "ada", data: [1, { a: "b" }] };

test("postgres: every client gets an array for a SQL array parameter as its literal text; Bun.sql gets a JSON parameter as an object it serializes to its JSON text, postgres.js as its JSON text declared unknown", async () => {
  const seen: unknown[][] = [];
  const unsafe = async (_: string, values?: unknown[]) => (seen.push(values!), []);
  const bun = { unsafe, commitDistributed: async () => {} };
  await execute(bun, typed, typedValues);
  assert.equal(seen.length, 1);
  for (const [ids, name, data] of seen) {
    assert.deepEqual([ids, name], ['{"1","3"}', "ada"]);
    // Not a string, which they would store as a JSON string, and not the array, whose type they would take from its first element.
    assert.equal(typeof data, "object");
    assert.ok(!Array.isArray(data));
    assert.equal(JSON.stringify(data), '[1,{"a":"b"}]');
  }
  // postgres.js (typed() beside unsafe()), whose JSON serializer Drizzle replaces with one that passes the value through,
  // gets every parameter as its text declared unknown, since one is.
  await execute(postgresJsSql((_, values) => void seen.push(values)), typed, typedValues);
  assert.deepEqual(seen.at(-1), [{ value: '{"1","3"}', type: 705 }, { value: "ada", type: 705 }, { value: '[1,{"a":"b"}]', type: 705 }]);
});

test("postgres: a Bun.sql client made with prepare: false, which sends an object as its String(), gets a JSON parameter as its JSON text", async () => {
  const seen: unknown[][] = [];
  const unsafe = async (_: string, values?: unknown[]) => (seen.push(values!), []);
  const unprepared = { unsafe, commitDistributed: async () => {}, options: { prepare: false } };
  const prepared = { unsafe, commitDistributed: async () => {}, options: { prepare: true } };
  await execute(unprepared, typed, typedValues);
  await execute(prepared, typed, typedValues);
  assert.deepEqual(seen[0], ['{"1","3"}', "ada", '[1,{"a":"b"}]']);
  assert.equal(JSON.stringify(seen[1]![2]), '[1,{"a":"b"}]');
  assert.equal(typeof seen[1]![2], "object");
});

// Every kind of JSON value, null, and a jsonb[] parameter, whose elements are JSON values.
const jsonQuery: QueryModule<"postgres"> = {
  dialect: "postgres",
  sql: "select :s::jsonb, :n::jsonb, :b::jsonb, :t::jsonb, :z::jsonb, :o::jsonb, :e::jsonb, :l::jsonb[]",
  params: ["s", "n", "b", "t", "z", "o", "e", "l"],
  inputs: { ...Object.fromEntries([..."snbtzoe"].map((k) => [k, { type: { kind: "json" as const } }])), l: { type: array({ kind: "json" }) } },
};
const jsonValues = { s: "abc", n: 5, b: true, t: '{"a":1}', z: null, o: { d: new Date("2026-01-02T03:04:05Z") }, e: [], l: ["x", { a: 1 }, [true]] };
const jsonTexts = ['"abc"', "5", "true", '"{\\"a\\":1}"', null, '{"d":"2026-01-02T03:04:05.000Z"}', "[]", '{"\\"x\\"","{\\"a\\":1}","[true]"}'];

test("postgres: a JSON parameter's value is a JavaScript value, which every driver gets as its JSON text, a string as a JSON string, null as NULL", async () => {
  const seen: unknown[][] = [];
  await execute(pgPool(async (_: string, values?: unknown[]) => (seen.push(values!), { rows: [] })), jsonQuery, jsonValues);
  const pgp = { manyOrNone: async () => [], query: async (q: any): Promise<any> => (seen.push(q.values), []) };
  await execute(pgp, jsonQuery, jsonValues);
  await execute(neonSql((_: string, values?: unknown[]) => (seen.push(values!), Promise.resolve([]))), jsonQuery, jsonValues);
  const unsafe = async (_: string, values?: unknown[]) => (seen.push(values!.map((v) => (v !== null && typeof v === "object" ? JSON.stringify(v) : v))), []);
  const bun = { unsafe, commitDistributed: async () => {} };
  await execute(bun, jsonQuery, jsonValues);
  // postgres.js gets each JSON value as its text declared unknown (705), and null as null.
  const unwrap = (v: unknown) => (v !== null && typeof v === "object" ? (assert.equal((v as { type: number }).type, 705), (v as { value: unknown }).value) : v);
  await execute(postgresJsSql((_, values) => void seen.push(values.map(unwrap))), jsonQuery, jsonValues);
  assert.equal(seen.length, 5);
  for (const values of seen) assert.deepEqual(values, jsonTexts);
});

test("a JSON parameter's NaN, infinities and -0 go in as each database's JSON reads them, a json[] element's and a structured parameter's JSON member's too, on every driver, and are refused where the database holds none", async () => {
  const json = { type: { kind: "json" } } as const;
  const doc = { z: -0, n: [1.5, -0] };
  // Postgres's `json` keeps -0 as written, and its JSON holds no number for NaN or an infinity.
  const pq: QueryModule<"postgres"> = { dialect: "postgres", sql: "select :doc::jsonb, :docs::jsonb[]", params: ["doc", "docs"], inputs: { doc: json, docs: { type: array({ kind: "json" }) } } };
  const pgText = `{"z":-0,"n":[1.5,-0]}`;
  const seen: unknown[][] = [];
  await execute(pgPool(async (_: string, values?: unknown[]) => (seen.push(values!), { rows: [] })), pq, { doc, docs: [doc, -0] });
  const unwrap = (v: unknown) => (v !== null && typeof v === "object" ? (v as { value: unknown }).value : v);
  await execute(postgresJsSql((_, values) => void seen.push(values.map(unwrap))), pq, { doc, docs: [doc, -0] });
  // Bun.sql serializes a JSON parameter's value itself, so it gets one whose JSON is the text, -0 included.
  const unsafe = async (_: string, values?: unknown[]) => (seen.push(values!.map((v) => (v !== null && typeof v === "object" ? JSON.stringify(v) : v))), []);
  const bun = { unsafe, commitDistributed: async () => {} };
  const unprepared = { unsafe, commitDistributed: async () => {}, options: { prepare: false } };
  for (const client of [bun, unprepared]) await execute(client, pq, { doc, docs: [doc, -0] });
  for (const values of seen) assert.deepEqual(values, [pgText, `{"${pgText.replace(/"/g, '\\"')}","-0"}`]);
  // An integer past 2^53, written as it is with JSON.rawJSON, keeps its digits beside a -0 on Bun.sql.
  seen.length = 0;
  const { rawJSON } = JSON as unknown as { rawJSON(text: string): never };
  await execute(bun, pq, { doc: { id: rawJSON("9007199254740993"), z: -0 }, docs: null });
  assert.deepEqual([...seen], [[`{"id":9007199254740993,"z":-0}`, null]]);
  // So does a BigInt, and each value's toJSON() runs once, by Reylo's writer.
  seen.length = 0;
  let calls = 0;
  await execute(bun, pq, { doc: { id: 9007199254740993n, at: { toJSON: () => (++calls === 1 ? "first" : "again") } }, docs: null });
  assert.deepEqual([...seen], [[`{"id":9007199254740993,"at":"first"}`, null]]);
  assert.equal(calls, 1);
  // MySQL and SQLite read -0 from `-0e0`; SQLite an infinity from a number past a double's range.
  const mq: QueryModule<"mysql"> = { dialect: "mysql", sql: "select cast(:doc as json)", params: ["doc"], inputs: { doc: json } };
  const lq: QueryModule<"sqlite"> = { dialect: "sqlite", sql: "select json(:doc)", params: ["doc"], inputs: { doc: json } };
  const mysql2 = { query: async () => [[], []] as [unknown, unknown], execute: async (_: unknown, v?: unknown[]) => (seen.push(v!), [[], []] as [unknown, unknown]) };
  const libsql = { execute: async (q: { args: unknown[] }) => (seen.push(q.args), { rows: [] }), executeMultiple: async () => {} };
  seen.length = 0;
  await execute(mysql2, mq, { doc: { z: -0, n: [1.5, -0] } });
  await execute(libsql, lq, { doc: { inf: Infinity, neg: -Infinity, z: -0 } });
  assert.deepEqual(seen, [[`{"z":-0e0,"n":[1.5,-0e0]}`], [`{"inf":9e999,"neg":-9e999,"z":-0e0}`]]);
  // Postgres's and MySQL's JSON hold no NaN or infinity, and SQLite no NaN: the parameter is refused before any client is called.
  await assert.rejects(Promise.resolve().then(() => execute(pgPool(async () => ({ rows: [] })), pq, { doc: { n: NaN }, docs: null })), /^TypeError: Parameter "doc" at \/n is NaN, which JSON holds no number for: write null or a string in its place\.$/);
  await assert.rejects(Promise.resolve().then(() => execute(bun, pq, { doc: null, docs: [{ n: -Infinity }] })), /^TypeError: Parameter "docs" at \[0\]\/n is -Infinity, which JSON holds no number for/);
  await assert.rejects(Promise.resolve().then(() => execute(mysql2, mq, { doc: { a: [Infinity] } })), /^TypeError: Parameter "doc" at \/a\/0 is Infinity, which MySQL holds no value for: write null or a string in its place\.$/);
  await assert.rejects(Promise.resolve().then(() => execute(libsql, lq, { doc: { nan: NaN } })), /^TypeError: Parameter "doc" at \/nan is NaN, which SQLite holds no value for/);
  // A BigInt in an element goes in as its digits.
  let bound: unknown[] = [];
  await execute(pgPool(async (_text, values) => ((bound = values), { rows: [] })), pq, { doc: null, docs: [{ n: 9007199254740993n }] });
  assert.match(String(bound[1]), /\{\\"n\\":9007199254740993\}/);
  assert.equal(seen.length, 2);
});

test("postgres: a json field of a row value holds -0 and refuses NaN and the infinities as a JSON parameter does, and a value of no type the run time knows keeps -0", async () => {
  const seen: unknown[][] = [];
  const client = pgPool(async (_: string, values?: unknown[]) => (seen.push(values!), { rows: [] }));
  const q: QueryModule<"postgres"> = { dialect: "postgres", sql: "select :e::event, :u", params: ["e", "u"], inputs: { e: { type: record([field("id", pgType("int4")), field("meta", pgType("jsonb"))], "public.event") }, u: { type: { kind: "unknown" } } } };
  await execute(client, q, { e: { id: 1, meta: { z: -0 } }, u: -0 });
  assert.deepEqual(seen, [[String.raw`("1","{\"z\":-0}")`, "-0"]]);
  await assert.rejects(Promise.resolve().then(() => execute(client, q, { e: { id: 1, meta: { score: Infinity } }, u: 0 })), /Infinity, which JSON holds no number for/);
});

test("NaN and the infinities go only where the database holds them: MySQL holds neither, SQLite no NaN, which its drivers bind as NULL, and a Postgres numeric with a precision no infinity", async () => {
  const seen: unknown[][] = [];
  const mysql2 = { query: async () => [[], []] as [unknown, unknown], execute: async (_: unknown, v?: unknown[]) => (seen.push(v!), [[], []] as [unknown, unknown]) };
  const mq: QueryModule<"mysql"> = { dialect: "mysql", sql: "select :d, :n", params: ["d", "n"], inputs: { d: { type: myType("double") }, n: { type: myType("decimal") } } };
  for (const v of [NaN, Infinity, -Infinity]) await assert.rejects(Promise.resolve().then(() => execute(mysql2, mq, { d: v, n: 1 })), new RegExp(`^TypeError: Parameter "d" is ${v}, which MySQL holds no value for\\.$`));
  await assert.rejects(Promise.resolve().then(() => execute(mysql2, mq, { d: 1, n: NaN })), /Parameter "n" is NaN, which MySQL holds no value for/);
  const db = new DatabaseSync(":memory:");
  const lq: QueryModule<"sqlite"> = { dialect: "sqlite", ...handWritten("select :r as r, :u as u", "sqlite"), inputs: { r: { type: liteType("real") }, u: { type: { kind: "unknown" } } } };
  assert.throws(() => execute(db, lq, { r: NaN, u: 1 }), /^TypeError: Parameter "r" is NaN, which SQLite holds no value for: it would be bound as NULL\.$/);
  assert.throws(() => execute(db, lq, { r: 1, u: NaN }), /Parameter "u" is NaN/);
  const pq: QueryModule<"postgres"> = { dialect: "postgres", sql: "select :f::float8, :n::numeric, :p::numeric(5,2)", params: ["f", "n", "p"], inputs: { f: { type: pgType("float8") }, n: { type: pgType("numeric") }, p: { type: { kind: "decimal", precision: 5, min_scale: 2, max_scale: 2, nan: true } } } };
  const client = pgPool(async (_: string, values?: unknown[]) => (seen.push(values!), { rows: [] }));
  await execute(client, pq, { f: NaN, n: -Infinity, p: NaN });
  await execute(client, pq, { f: Infinity, n: NaN, p: 1.5 });
  assert.deepEqual(seen, [[NaN, -Infinity, NaN], [Infinity, NaN, 1.5]]);
  await assert.rejects(Promise.resolve().then(() => execute(client, pq, { f: 1, n: 1, p: Infinity })), /^TypeError: Parameter "p" is Infinity, which its type, a numeric with a precision, holds no value for\.$/);
});

test("sqlite: -0 for a float or a value of no declared type, and an infinity, go in at their marks as SQLite's literals, which sqlite3 and Turso's engine would bind as the INTEGER 0 and libSQL refuse; an integer's -0 goes as it is", async () => {
  const seen: unknown[][] = [];
  const libsql = { execute: async (q: { sql: string; args: unknown[] }) => (seen.push([q.sql, q.args]), { rows: [] }), executeMultiple: async () => {} };
  const lq: QueryModule<"sqlite"> = { dialect: "sqlite", ...handWritten("select :r as r, :u as u, :i as i, :n as n, 1-:r as m", "sqlite"), inputs: { r: { type: liteType("real") }, u: { type: { kind: "unknown" } }, i: { type: liteType("integer") }, n: { type: liteType("numeric") } } };
  await execute(libsql, lq, { r: -0, u: -0, i: -0, n: -0 });
  await execute(libsql, lq, { r: Infinity, u: -Infinity, i: 1, n: 2.5 });
  assert.deepEqual(seen, [
    ["select (-0.0) as r, (-0.0) as u, ? as i, (-0.0) as n, 1-(-0.0) as m", [-0]],
    ["select (9e999) as r, (-9e999) as u, ? as i, ? as n, 1-(9e999) as m", [1, 2.5]],
  ]);
  // Where the run time doesn't know a placeholder's place, a driver that would bind a float's -0 as
  // 0 (sqlite3, Turso's engine, sql.js, SQLite Wasm, D1), or send an infinity as null (D1), refuses
  // it; libSQL, which keeps -0, binds it as it is.
  const unmarked: QueryModule<"sqlite"> = { dialect: "sqlite", sql: "select :r as r", params: ["r"], text: "select ? as r", order: ["r"], inputs: { r: { type: liteType("real") } } };
  const sqlite3Like = { prepare: () => ({}), exec: () => {}, all: (_: string, v: unknown[], done: (e: null, rows: unknown[]) => void) => setImmediate(() => done(null, [{ r: v[0] }])) };
  await assert.rejects(Promise.resolve().then(() => execute(sqlite3Like, unmarked, { r: -0 })), /^TypeError: Parameter "r" is -0, which sqlite3 binds as 0/);
  const d1Like = { batch: async () => [], prepare: () => ({ first: async () => null, bind: (...v: unknown[]) => ({ all: async () => ({ results: [{ r: v[0] }] }) }) }) };
  await assert.rejects(Promise.resolve().then(() => execute(d1Like, unmarked, { r: Infinity })), /^TypeError: Parameter "r" is Infinity, which D1 sends as null/);
  await execute(libsql, unmarked, { r: -0 });
  assert.ok(Object.is((seen.at(-1)![1] as unknown[])[0], -0));
  // On the drivers themselves, each value comes back as it went in.
  const read = (rows: unknown) => (rows as Record<string, number>[]).map((r) => ({ r: r.r, u: r.u, m: r.m, sign: Object.is(r.r, -0) && Object.is(r.u, -0) }));
  const sqlite3 = driver("sqlite3");
  const db3 = new sqlite3.Database(":memory:");
  const client = driver("@libsql/client").createClient({ url: ":memory:" });
  const turso = await driver("@tursodatabase/database").connect(":memory:");
  try {
    for (const db of [db3, client, turso, new DatabaseSync(":memory:")]) {
      assert.deepEqual(read(await execute(db, lq, { r: -0, u: -0, i: 0, n: 0 })), [{ r: -0, u: -0, m: 1, sign: true }]);
      assert.deepEqual(read(await execute(db, lq, { r: Infinity, u: -Infinity, i: 0, n: 0 })), [{ r: Infinity, u: -Infinity, m: -Infinity, sign: false }]);
    }
  } finally {
    db3.close();
    client.close();
    await turso.close();
  }
});

test("mysql and sqlite: every driver gets a JSON parameter as its JSON text, and null as NULL", async () => {
  const json = { type: { kind: "json" } } as const;
  const mq: QueryModule<"mysql"> = { dialect: "mysql", sql: "select cast(:a as json), cast(:b as json), :name, cast(:a as json), cast(:z as json)", params: ["a", "b", "name", "z"], inputs: { a: json, b: json, z: json, name: { type: myType("varchar") } } };
  const values = { a: [1, 2], b: "abc", name: "ada", z: null };
  const expected = ["[1,2]", '"abc"', "ada", "[1,2]", null];
  const seen: unknown[][] = [];
  await execute({ query: async () => [[], []] as [unknown, unknown], execute: async (_: unknown, v?: unknown[]) => (seen.push(v!), [[], []] as [unknown, unknown]) }, mq, values);
  await execute({ query: async (_: string, v: unknown) => (seen.push(v as unknown[]), []), batch: async () => [] }, mq, values);
  await execute({ unsafe: async (_: string, v?: unknown[]) => (seen.push(v!), []), commitDistributed: async () => {} }, mq, values);
  const lq: QueryModule<"sqlite"> = { ...mq, dialect: "sqlite", sql: "select json(:a) as a, json(:b) as b, :name as name, json(:a) as again, json(:z) as z" };
  await execute({ execute: async (s: { args: unknown[] }) => (seen.push(s.args), { rows: [] }), executeMultiple: async () => {} }, lq, values);
  assert.equal(seen.length, 4);
  // node:sqlite would read an array as its named parameters.
  assert.deepEqual((execute(new DatabaseSync(":memory:"), lq, values) as object[]).map((r) => ({ ...r })), [{ a: "[1,2]", b: '"abc"', name: "ada", again: "[1,2]", z: null }]);
  for (const v of seen) assert.deepEqual(v, expected);
});

test("postgres: pg's family, PGlite and Neon, which write any array as an array literal, get an array for a JSON parameter as its JSON text", async () => {
  const seen: unknown[][] = [];
  await execute(pgPool(async (_: string, values?: unknown[]) => (seen.push(values!), { rows: [] })), typed, typedValues);
  const pgp = { manyOrNone: async () => [], query: async (q: any): Promise<any> => (seen.push(q.values), []) };
  await execute(pgp, typed, typedValues);
  await execute(neonSql((_: string, values?: unknown[]) => (seen.push(values!), Promise.resolve([]))), typed, typedValues);
  assert.equal(seen.length, 3);
  for (const values of seen) assert.deepEqual(values, ['{"1","3"}', "ada", '[1,{"a":"b"}]']);
});

test("a typed JSON, structured or cast parameter is checked with the checks its module passes, and refused without them", async () => {
  const refusal = (name: string) => ({ name: "TypeError", message: `Parameter "${name}" is a typed JSON, structured or cast parameter, which the run time checks with Reylo's checks; a query defined by hand passes them: defineQuery({ …, checks }) with checks from "reylo".` });
  const client = pgPool(async () => ({ rows: [], rowCount: 0 }));
  const json: QueryModule<"postgres"> = { dialect: "postgres", sql: "select :p::jsonb", params: ["p"], inputs: { p: { type: { kind: "json" }, schema: { type: "object", properties: { n: { type: "integer" } }, required: ["n"] } } } };
  await assert.rejects(async () => execute(client, json, { p: { n: 1 } }), refusal("p"));
  const db = new DatabaseSync(":memory:");
  const cast: QueryModule<"sqlite"> = { dialect: "sqlite", sql: "select cast(:n as integer) as n", params: ["n"], inputs: { n: { type: liteType("integer"), cast: "integer" } } };
  assert.throws(() => executeSync(db, cast, { n: 1 }), refusal("n"));
  // With them, a value the schema or the cast refuses is refused, and one they take is bound.
  await assert.rejects(async () => execute(client, { ...json, checks }, { p: { n: "one" } }), /Parameter "p" at \/n/);
  assert.deepEqual(await execute(client, { ...json, checks }, { p: { n: 1 } }), []);
  assert.throws(() => executeSync(db, { ...cast, checks }, { n: "one" }), /Parameter "n"/);
  assert.deepEqual(executeSync(db, { ...cast, checks }, { n: 1 }), [{ n: 1 }]);
});

test("a parameter the statement takes no null for refuses null and refuses to be left out, before the statement runs, and a JSON one takes JSON's null", async () => {
  const seen: unknown[][] = [];
  const client = pgPool(async (_: string, values?: unknown[]) => (seen.push(values!), { rows: [], rowCount: 0 }));
  const int4 = pgType("int4");
  const q: QueryModule<"postgres"> = { dialect: "postgres", sql: "select :x::int + 1 as y, :email as email", params: ["x", "email"], inputs: { x: { type: int4, nullable: false }, email: { type: pgType("text"), nullable: true } } };
  await assert.rejects(async () => execute(client, q, { x: null, email: "a" }), { name: "TypeError", message: `Parameter "x" is null, and the statement takes no null for it: pass a value.` });
  await assert.rejects(async () => execute(client, q, { email: "a" }), { name: "TypeError", message: `Parameter "x" is missing, and the statement takes no null for it: pass a value.` });
  assert.throws(() => executeSync(new DatabaseSync(":memory:"), { ...q, dialect: "sqlite", sql: "select :x + 1 as y, :email as email" }, {}), /Parameter "x" is missing/);
  assert.equal(seen.length, 0);
  // One that takes null binds NULL, given or left out; so does one typed `unknown`, and one a
  // query defined by hand leaves without `nullable`.
  await execute(client, q, { x: 1 });
  await execute(client, { ...q, inputs: { x: { type: { kind: "unknown" }, nullable: false }, email: { type: int4 } } }, { x: null, email: null });
  assert.deepEqual(seen, [[1, null], [null, null]]);
  // A JSON parameter's null there is JSON's null, which pg gets as the JSON text `null`, unless its
  // schema, the one it is written with or the one its type carries, refuses null; left out, it is
  // refused, unless its schema has a default.
  const json = (schema: JsonSchema): QueryModule<"postgres"> => ({ dialect: "postgres", sql: "select :p::jsonb", params: ["p"], inputs: { p: { type: { kind: "json" }, schema, nullable: false } }, checks });
  await assert.rejects(async () => execute(client, json({ type: "integer" }), { p: null }), /Parameter "p" is null/);
  await assert.rejects(async () => execute(client, json({ type: "integer" }), {}), /Parameter "p" is missing/);
  await assert.rejects(async () => execute(client, json({ type: ["integer", "null"] }), {}), /Parameter "p" is missing/);
  await execute(client, json({ type: ["integer", "null"] }), { p: null });
  await execute(client, json({ type: "integer", default: 3 }), {});
  assert.deepEqual(seen.slice(2), [["null"], ["3"]]);
  const untyped = (type: EngineType, nullable = false): QueryModule<"postgres"> => ({ dialect: "postgres", sql: "select :p::jsonb", params: ["p"], inputs: { p: { type, nullable } }, checks });
  await execute(client, untyped({ kind: "json" }), { p: null });
  await assert.rejects(async () => execute(client, untyped({ kind: "json" }), {}), /Parameter "p" is missing/);
  await execute(client, untyped(checked({ type: ["integer", "null"] })), { p: null });
  await assert.rejects(async () => execute(client, untyped(checked({ type: "integer" })), { p: null }), /Parameter "p" is null/);
  // Where the statement takes SQL NULL, a JSON parameter's null is SQL NULL, given or left out.
  await execute(client, untyped({ kind: "json" }, true), { p: null });
  await execute(client, untyped({ kind: "json" }, true), {});
  assert.deepEqual(seen.slice(4), [["null"], ["null"], [null], [null]]);
  // A structured parameter keeps its own message, which says what to pass.
  const rows: QueryModule<"postgres"> = { dialect: "postgres", sql: "select 1", params: ["r"], inputs: { r: { type: record([]), members: [], nullable: false } }, checks };
  await assert.rejects(async () => execute(client, rows, { r: null }), /pass one object/);
});

test("a query without inputs, defined by hand or built before them, binds every array as it is", async () => {
  const { inputs: _, ...bare } = typed;
  const seen: unknown[][] = [];
  const unsafe = async (_: string, values?: unknown[]) => (seen.push(values!), []);
  const bun = { unsafe, commitDistributed: async () => {} };
  await execute(bun, bare, typedValues);
  const sql = postgresJsSql((_, values) => void seen.push(values));
  await execute(sql, bare, typedValues);
  await execute(pgPool(async (_: string, values?: unknown[]) => (seen.push(values!), { rows: [] })), bare, typedValues);
  for (const values of seen) assert.deepEqual(values, [[1, 3], "ada", [1, { a: "b" }]]);
  // Inputs written by hand work on a statement written by hand too, a repeated name included.
  const hand: QueryModule<"postgres"> = { dialect: "postgres", sql: "select :ids::int[] = :ids::int[]", params: ["ids"], inputs: { ids: { type: array(pgType("int4")) } } };
  seen.length = 0;
  await execute(sql, hand, { ids: [2] });
  assert.deepEqual(seen, [[{ value: '{"2"}', type: 705 }]]);
});

test("a Date for any date or time parameter, and a string without its zone for a timestamptz one, is refused before the statement runs", async () => {
  const time = (name: string) => ({ type: pgType(name) });
  const q: QueryModule<"postgres"> = {
    dialect: "postgres",
    sql: "select :at::timestamp, :day::date, :tz::timestamptz, :tzs::timestamptz[], :days::date[]",
    params: ["at", "day", "tz", "tzs", "days"],
    inputs: { at: time("timestamp"), day: time("date"), tz: time("timestamptz"), tzs: { type: array(time("timestamptz").type) }, days: { type: array(time("date").type) } },
  };
  const seen: unknown[][] = [];
  const client = pgPool(async (_: string, values?: unknown[]) => (seen.push(values!), { rows: [] }));
  const ok = { at: "2026-10-12 19:06:48.282", day: "2026-10-12", tz: "1970-01-01T00:00:00Z", tzs: ["2026-10-12T19:06:48.282Z", "2026-10-12 19:06:48+09", "2026-10-12 19:06:48.5-07:30", "2026-10-12 19:06 America/Los_Angeles", "2026-10-12 19:06:48 UTC", "infinity", "-infinity", "0001-01-01 00:00:00+00 BC", "+010000-01-01T00:00:00Z"], days: [["2026-10-12"]] };
  await execute(client, q, ok);
  assert.equal(seen.length, 1);
  const refused = async (values: Record<string, unknown>, message: RegExp) => assert.rejects(Promise.resolve().then(() => execute(client, q, { ...ok, ...values })), (e: Error) => e instanceof TypeError && message.test(e.message));
  await refused({ at: new Date() }, /^Parameter "at" is a timestamp without a time zone, so it takes the wall-clock text/);
  await refused({ day: new Date() }, /^Parameter "day" is a date without a time zone/);
  await refused({ days: [[new Date()]] }, /^Parameter "days" is a date/);
  // A timestamptz takes the string `.run()` returns for one, and a Date nowhere.
  await refused({ tz: new Date(0) }, /^Parameter "tz" is a timestamptz, which takes the instant as a string that names its zone, as `\.run\(\)` returns one, not a Date: pass date\.toISOString\(\)/);
  await refused({ tzs: ["2026-10-12T00:00:00Z", new Date(0)] }, /^Parameter "tzs" is a timestamptz, .*not a Date/);
  for (const tz of ["2026-10-12 19:06:48", "2026-10-12T19:06:48.282", "2026-10-12"]) await refused({ tz }, /^Parameter "tz" is a timestamptz, an instant, so a string for it names its zone/);
  await refused({ tzs: ["2026-10-12T00:00:00Z", "2026-10-12 19:06"] }, /^Parameter "tzs" is a timestamptz/);
  // An array parameter takes no null element, as its type says, in any dimension.
  await refused({ tzs: ["2026-10-12T00:00:00Z", null] }, /^Parameter "tzs" is an array whose elements may not be null, and the element at \[1\] is/);
  await refused({ days: [["2026-10-12", undefined]] }, /^Parameter "days" is an array whose elements may not be null, and the element at \[0\]\[1\] is/);
  assert.equal(seen.length, 1);
  // MySQL's DATETIME and TIMESTAMP both reach the client as wall-clock time, and a placeholder compared with both is either.
  const my: QueryModule<"mysql"> = { dialect: "mysql", sql: "select :at", params: ["at"], inputs: { at: { type: oneOf(myType("datetime"), myType("timestamp")) } } };
  await assert.rejects(Promise.resolve().then(() => execute({ query: async () => [[], []] as [unknown, unknown], execute: async () => [[], []] as [unknown, unknown] }, my, { at: new Date() })), /^TypeError: Parameter "at" is a timestamp without a time zone/);
});

test("postgres: postgres.js, which binds a date or time string through new Date(), gets one declared unknown; Bun.sql gets the string", async () => {
  const time = (name: string) => ({ type: pgType(name) });
  const q: QueryModule<"postgres"> = { dialect: "postgres", sql: "select :at::timestamp, :day::date, :tz::timestamptz, :d::timestamptz, :name::text", params: ["at", "day", "tz", "d", "name"], inputs: { at: time("timestamp"), day: time("date"), tz: time("timestamptz"), d: time("timestamptz"), name: time("text") } };
  const values = { at: "2026-01-02 03:04:05.006", day: "infinity", tz: "2026-01-02 03:04:05 America/New_York", d: "1970-01-01T00:00:00Z", name: "ada" };
  const seen: unknown[][] = [];
  const unsafe = async (_: string, v?: unknown[]) => (seen.push(v!), []);
  const typed = (value: unknown, type: number) => ({ value, type });
  await execute(postgresJsSql((_, v) => void seen.push(v)), q, values);
  const bun = { unsafe, typed, commitDistributed: async () => {} };
  await execute(bun, q, values);
  assert.deepEqual(seen, [
    [{ value: "2026-01-02 03:04:05.006", type: 705 }, { value: "infinity", type: 705 }, { value: "2026-01-02 03:04:05 America/New_York", type: 705 }, { value: "1970-01-01T00:00:00Z", type: 705 }, { value: "ada", type: 705 }],
    ["2026-01-02 03:04:05.006", "infinity", "2026-01-02 03:04:05 America/New_York", "1970-01-01T00:00:00Z", "ada"],
  ]);
});

test("what run returns goes back in: a SQLite truth value as 1 or 0, a Postgres extended or BC year in Postgres's own form", async () => {
  const s = (name: string) => ({ type: pgType(name) });
  // SQLite: better-sqlite3 refuses a boolean and libSQL binds it as the REAL 1.0.
  const lq: QueryModule<"sqlite"> = { dialect: "sqlite", sql: "select :a as a, :b as b, :n as n", params: ["a", "b", "n"], inputs: { a: s("numeric"), b: s("integer"), n: s("integer") } };
  const seen: unknown[][] = [];
  await execute({ execute: async (st: { args: unknown[] }) => (seen.push(st.args), { rows: [] }), executeMultiple: async () => {} }, lq, { a: true, b: false, n: 7 });
  assert.deepEqual([...seen], [[1, 0, 7]]);
  // MySQL's drivers bind a boolean as 1 themselves.
  const mq: QueryModule<"mysql"> = { dialect: "mysql", sql: "select :f as f", params: ["f"], inputs: { f: s("int4") } };
  seen.length = 0;
  await execute({ query: async () => [[], []] as [unknown, unknown], execute: async (_: string, v?: unknown[]) => (seen.push(v!), [[], []] as [unknown, unknown]) }, mq, { f: true });
  assert.deepEqual([...seen], [[true]]);
  // Postgres refuses `+010000` and the year 0000, which run returns for years past 9999 and 1 BC.
  const pq: QueryModule<"postgres"> = {
    dialect: "postgres",
    sql: "select :far::timestamptz, :bc::timestamptz, :zero::date, :now::timestamptz, :days::date[], :old::timestamp, :huge::date",
    params: ["far", "bc", "zero", "now", "days", "old", "huge"],
    inputs: { far: s("timestamptz"), bc: s("timestamptz"), zero: s("date"), now: s("timestamptz"), days: { type: array(pgType("date")) }, old: s("timestamp"), huge: s("date") },
  };
  const values = { far: "+010000-01-01T00:00:00Z", bc: "-000001-06-01T12:00:00.5Z", zero: "0000-01-01", now: "2026-10-20T10:00:00Z", days: ["+010000-01-01", "2026-10-20"], old: "-000001-06-01T12:00:00", huge: "+5874897-12-31" };
  seen.length = 0;
  await execute(pgPool(async (_: string, v?: unknown[]) => (seen.push(v!), { rows: [] })), pq, values);
  assert.deepEqual([...seen], [["10000-01-01T00:00:00Z", "0002-06-01T12:00:00.5Z BC", "0001-01-01 BC", "2026-10-20T10:00:00Z", '{"10000-01-01","2026-10-20"}', "0002-06-01T12:00:00 BC", "5874897-12-31"]]);
  // Postgres refuses a sign before an ISO 8601 duration's `P`, which run returns for a negative interval.
  const iq: QueryModule<"postgres"> = {
    dialect: "postgres",
    sql: "select :back::interval, :ahead::interval, :mixed::interval, :text::interval, :spans::interval[]",
    params: ["back", "ahead", "mixed", "text", "spans"],
    inputs: { back: s("interval"), ahead: s("interval"), mixed: s("interval"), text: s("interval"), spans: { type: array(pgType("interval")) } },
  };
  seen.length = 0;
  await execute(pgPool(async (_: string, v?: unknown[]) => (seen.push(v!), { rows: [] })), iq, { back: "-P1DT2H0.5S", ahead: "P1M", mixed: "P1M-1D", text: "-1 days", spans: ["-PT3S", "P1D"] });
  assert.deepEqual([...seen], [["P-1DT-2H-0.5S", "P1M", "P1M-1D", "-1 days", '{"PT-3S","P1D"}']]);
  // Without inputs, as defined by hand, every value goes as it is.
  const { inputs: _, ...bare } = lq;
  seen.length = 0;
  await execute({ execute: async (st: { args: unknown[] }) => (seen.push(st.args), { rows: [] }), executeMultiple: async () => {} }, bare, { a: true, b: false, n: 7 });
  assert.deepEqual([...seen], [[true, false, 7]]);
});

test("arrayLiteral writes a Postgres array literal as pg does: nesting, NULL, quotes, backslashes, binary, dates, the empty array", () => {
  assert.equal(arrayLiteral([]), "{}");
  assert.equal(arrayLiteral([1, 2n, 1.5, true]), '{"1","2","1.5","true"}');
  assert.equal(arrayLiteral([[1, 2], [3, null], []]), '{{"1","2"},{"3",NULL},{}}');
  assert.equal(arrayLiteral([null, undefined, "", "NULL"]), '{NULL,NULL,"","NULL"}');
  assert.equal(arrayLiteral(['say "hi"', "back\\slash", "a,b", "{x}", " pad "]), String.raw`{"say \"hi\"","back\\slash","a,b","{x}"," pad "}`);
  assert.equal(arrayLiteral([Uint8Array.of(1, 2, 255), Buffer.from([0, 16]), new Uint8Array([9, 171, 9]).subarray(1, 2)]), String.raw`{\\x0102ff,\\x0010,\\xab}`);
  assert.equal(arrayLiteral([{ a: 'q"' }]), String.raw`{"{\"a\":\"q\\\"\"}"}`);
  // pg's dateToString: the local time, then the offset.
  const d = new Date(2026, 0, 2, 3, 4, 5, 6);
  const offset = -d.getTimezoneOffset();
  const zone = `${offset < 0 ? "-" : "+"}${String(Math.floor(Math.abs(offset) / 60)).padStart(2, "0")}:${String(Math.abs(offset) % 60).padStart(2, "0")}`;
  assert.equal(arrayLiteral([d]), `{"2026-01-02T03:04:05.006${zone}"}`);
  // An element type's own delimiter, between sub-arrays too: PostGIS's geometry is `:`.
  assert.equal(arrayLiteral(["0101", null, "0102"], ":"), '{"0101":NULL:"0102"}');
  assert.equal(arrayLiteral([["a"], ["b"]], ";"), '{{"a"};{"b"}}');
});

test("postgres: a pgvector vector parameter takes an array of finite numbers, written as the text pgvector reads; an array of them as an array of those texts", async () => {
  const seen: unknown[][] = [];
  const client = { query: async (config: { values: unknown[] }) => (seen.push(config.values), { rows: [], fields: [] }), getTypeParser: () => String };
  const vector = pgType("vector");
  const nearest: QueryModule<"postgres"> = {
    dialect: "postgres",
    sql: "select id from items where embedding <-> :q < 1 or embedding = any(:qs) or half = :h",
    params: ["q", "qs", "h"],
    inputs: { q: { type: vector }, qs: { type: array(vector) }, h: { type: pgType("halfvec") } },
  };
  await execute(client as never, nearest, { q: [1, 2.5, -3, 1e-7], qs: [[1, 2], [3]], h: [0.5] });
  assert.deepEqual(seen, [["[1,2.5,-3,1e-7]", '{"[1,2]","[3]"}', "[0.5]"]]);
  // pgvector keeps -0, which JSON.stringify writes as 0.
  await execute(client as never, nearest, { q: [-0, 1], qs: [[-0]], h: [-0] });
  assert.deepEqual(seen.at(-1), ["[-0,1]", '{"[-0]"}', "[-0]"]);
  // The text pgvector itself prints passes as it is.
  await execute(client as never, nearest, { q: "[1,2]", qs: [], h: null });
  assert.deepEqual(seen.at(-1), ["[1,2]", "{}", null]);
  // JSON would write NaN and ±Infinity as null, and pgvector refuses them and an empty vector.
  for (const [q, why] of [[[1, NaN], /pgvector vector, an array of finite numbers, and the element at \[1\] is NaN/], [[Infinity], /element at \[0\] is Infinity/], [["1"], /element at \[0\] is "1"/], [[], /one dimension at least; got an empty array/]] as const) {
    await assert.rejects(execute(client as never, nearest, { q, qs: [], h: null }) as Promise<unknown>, why);
  }
  await assert.rejects(execute(client as never, nearest, { q: [1], qs: [[1], [NaN]], h: null }) as Promise<unknown>, /element at \[0\] is NaN/);
});

test("postgres: an array parameter tells its levels from its elements by the element's own value, at any depth, as `.run()` reads them", async () => {
  const seen: unknown[][] = [];
  const client = { query: async (config: { values: unknown[] }) => (seen.push(config.values), { rows: [], fields: [] }), getTypeParser: () => String };
  // A vector its numbers, a segment and a polygon their points, a multirange its ranges: an array
  // holding no array and no null is one of them, and any other a level of the array around it.
  const types = { v: array(pgType("vector")), s: array(pgType("lseg")), g: array(pgType("polygon")), m: array(pgType("int4multirange")), b: array(pgType("box")), i: array(pgType("int4")), j: array({ kind: "json" }) };
  const sql = "select $1::vector[], $2::lseg[], $3::polygon[], $4::int4multirange[], $5::box[], $6::int4[], $7::jsonb[]";
  const q: QueryModule<"postgres"> = { dialect: "postgres", sql, text: sql, params: Object.keys(types), order: Object.keys(types), inputs: Object.fromEntries(Object.entries(types).map(([k, type]) => [k, { type, ...(k === "b" ? { delimiter: ";" } : {}) }])) };
  const seg = [{ x: 0, y: 0 }, { x: 1, y: 1 }];
  const range = { lower: 1, upper: 3, bounds: "[)" };
  const box = { high: { x: 1, y: 1 }, low: { x: 0, y: 0 } };
  const at = (depth: number, e: unknown): unknown => (depth === 0 ? e : [at(depth - 1, e), at(depth - 1, e)]);
  for (const depth of [1, 2, 3]) {
    await execute(client as never, q, { v: at(depth, [1, 2]), s: at(depth, seg), g: at(depth, seg), m: at(depth, [range]), b: at(depth, box), i: at(depth, 7), j: at(1, [1, null]) });
    const literal = (text: string, delim = ","): string => arrayLiteral(at(depth, text) as unknown[], delim);
    assert.deepEqual(seen.at(-1), [literal("[1,2]"), literal("[(0,0),(1,1)]"), literal("((0,0),(1,1))"), literal('{["1","3")}'), literal("(1,1),(0,0)", ";"), literal("7"), '{"[1,null]","[1,null]"}'], `depth ${depth}`);
  }
  // An empty multirange is one value; a JSON element's own null is its value's, never the array's.
  await execute(client as never, q, { v: [], s: [], g: [], m: [[[]]], b: [], i: [], j: [[null]] });
  assert.deepEqual(seen.at(-1), ["{}", "{}", "{}", '{{"{}"}}', "{}", "{}", '{"[null]"}']);
  // A hole is an undefined, so an array holding one is a level, whose element it is.
  await assert.rejects(execute(client as never, q, { v: [], s: [], g: [], m: [new Array(1)], b: [], i: [], j: [] }) as Promise<unknown>, /Parameter "m" is an array whose elements may not be null, and the element at \[0\]\[0\] is/);
  // A NULL is an element of the level around it, which a parameter's elements may not be.
  await assert.rejects(execute(client as never, q, { v: [[null, null], [[1], [2]]], s: [], g: [], m: [], b: [], i: [], j: [] }) as Promise<unknown>, /Parameter "v" is an array whose elements may not be null, and the element at \[0\]\[0\] is/);
});

test("postgres: a float of -0 goes as the text -0, which pg, postgres.js, PGlite and Neon would write as 0, alone and inside an array, a vector or a row value; every other float as the number it is", async () => {
  const seen: unknown[][] = [];
  const client = { query: async (config: { values: unknown[] }) => (seen.push(config.values), { rows: [], fields: [] }), getTypeParser: () => String };
  const floats: QueryModule<"postgres"> = {
    dialect: "postgres",
    sql: "select :f8::float8, :f4::float4, :a::float8[], :v::vector, :vs::vector[], :e::embedding, :n::int",
    params: ["f8", "f4", "a", "v", "vs", "e", "n"],
    inputs: { f8: { type: pgType("float8") }, f4: { type: pgType("float4") }, a: { type: array(pgType("float8")) }, v: { type: pgType("vector") }, vs: { type: array(pgType("vector")) }, e: { type: record([field("v", pgType("vector"))], "public.embedding") }, n: { type: pgType("int4") } },
  };
  await execute(client as never, floats, { f8: -0, f4: -0, a: [[-0, 1.5], [0, -0]], v: [1, -0], vs: [[-0]], e: { v: [-0, 2] }, n: -0 });
  assert.deepEqual(seen, [["-0", "-0", '{{"-0","1.5"},{"0","-0"}}', "[1,-0]", '{"[-0]"}', '("[-0,2]")', -0]]);
  await execute(client as never, floats, { f8: 1.5, f4: 0, a: [2.5, 0], v: [0.5, 0], vs: [[1e-7]], e: { v: [3] }, n: 0 });
  assert.deepEqual(seen.at(-1), [1.5, 0, '{"2.5","0"}', "[0.5,0]", '{"[1e-7]"}', '("[3]")', 0]);
});

test("postgres: an hstore parameter takes an object of its keys, written as the text hstore reads; an array of them as an array of those texts", async () => {
  const seen: unknown[][] = [];
  const client = { query: async (config: { values: unknown[] }) => (seen.push(config.values), { rows: [], fields: [] }), getTypeParser: () => String };
  const hstore = pgType("hstore");
  const save: QueryModule<"postgres"> = {
    dialect: "postgres",
    sql: "update settings set prefs = :prefs where history = any(:history)",
    params: ["prefs", "history"],
    inputs: { prefs: { type: hstore }, history: { type: array(hstore) } },
  };
  await execute(client as never, save, { prefs: { theme: "dark", 'q"': "\\", gone: null }, history: [{ a: "1" }, {}] });
  assert.deepEqual(seen, [[String.raw`"theme"=>"dark", "q\""=>"\\", "gone"=>NULL`, String.raw`{"\"a\"=>\"1\"",""}`]]);
  // Its text passes as it is.
  await execute(client as never, save, { prefs: '"a"=>"1"', history: [] });
  assert.deepEqual(seen.at(-1), ['"a"=>"1"', "{}"]);
  await assert.rejects(execute(client as never, save, { prefs: { n: 1 }, history: [] }) as Promise<unknown>, /Parameter "prefs" is an hstore, whose values are strings or null, and its key "n" holds 1/);
  await assert.rejects(execute(client as never, save, { prefs: ["a"], history: [] }) as Promise<unknown>, /Parameter "prefs" is an hstore, an object of its keys/);
});

test("postgres: an array parameter is written with its element type's delimiter, which the module's inputs carry", async () => {
  const seen: unknown[][] = [];
  const client = { query: async (config: { values: unknown[] }) => (seen.push(config.values), { rows: [], fields: [] }), getTypeParser: () => String };
  const shapes: QueryModule<"postgres"> = {
    dialect: "postgres",
    sql: "select id from places where shape = any(:shapes)",
    params: ["shapes"],
    inputs: { shapes: { type: array(pgType("geometry")), delimiter: ":" } },
  };
  await execute(client as never, shapes, { shapes: ["0101", "0102"] });
  assert.deepEqual(seen, [['{"0101":"0102"}']]);
});

test("postgres: Neon's neon() before 1.0 is called with (text, values)", async () => {
  const calls: Call[] = [];
  const sql = neonSql((...args: unknown[]) => (calls.push({ method: "call", args }), Promise.resolve([row])));
  assert.deepEqual(await execute(sql, pg, { id: 1, name: "ada" }), [row]);
  assert.deepEqual(calls[0]!.args.slice(0, 2), ["select $1::int as id, $2 as name, $1 as again", [1, "ada"]]);
  // Its options take a decoder table, 0.9 too, and the fields with fullResults.
  assert.deepEqual(Object.keys(calls[0]!.args[2] as object), ["fullResults", "arrayMode", "types"]);
});

// postgres.js on a throwaway server (REYLO_TEST_PG), in a database of its own; the driver is lab/drivers'.

test("postgres.js: a statement with parameters is prepared on its connection and run again from there, unless the client was made with prepare: false", { skip: pgLive }, async () => {
  const postgres = driver("postgres");
  const own = await postgresDatabase("reylo_execute_prepare");
  const url = new URL(own.url);
  const prepared = own.sql;
  const unprepared = postgres(url.href, { max: 1, prepare: false, onnotice: () => {} });
  const q: QueryModule<"postgres"> = { dialect: "postgres", sql: "select id, name from users where id = :id::int", params: ["id"] };
  const text = "select id, name from users where id = $1::int";
  // pg_prepared_statements lists the statements of the connection that reads it, and how often
  // each ran: two plans for two runs is one statement prepared once and run twice.
  const statements = async (c: { unsafe(text: string): Promise<Record<string, unknown>[]> }) =>
    [...(await c.unsafe("select statement, custom_plans + generic_plans as runs from pg_prepared_statements where statement = '" + text + "'"))].map((r) => ({ ...r }));
  try {
    await prepared.unsafe("create table users (id int primary key, name text not null); insert into users values (1, 'Ada')");
    for (const client of [prepared, unprepared]) {
      const reserved = await client.reserve();
      try {
        for (let i = 0; i < 2; i++) assert.deepEqual((await execute(reserved, q, { id: 1 })).map((r) => ({ ...(r as object) })), [{ id: 1, name: "Ada" }]);
        assert.deepEqual(await statements(reserved), client === prepared ? [{ statement: text, runs: "2" }] : []);
      } finally {
        reserved.release();
      }
    }
    // A transaction runs on one connection of the client, prepared too.
    assert.deepEqual(await prepared.begin(async (tx: never) => (await execute(tx, q, { id: 1 }), statements(tx))), [{ statement: text, runs: "3" }]);
  } finally {
    await unprepared.end();
    await own.drop();
  }
});

test("postgres.js: JSON and array parameters beside an untyped one reach the server as written on every run, in a transaction too", { skip: pgLive }, async () => {
  // postgres.js 4 serializes the values of such a statement by the types the server described for
  // it: the JSON text was stored as a JSON string from the second run, and the jsonb[] literal was
  // refused as a malformed array from the first.
  const own = await postgresDatabase("reylo_execute_typed_again");
  const q: QueryModule<"postgres"> = {
    dialect: "postgres",
    sql: "select (:doc::jsonb)::text as doc, (:docs::jsonb[])::text as docs, (:flags::bool[])::text as flags, (:days::date[])::text as days, (:raw::bytea[])::text as raw, :id::int as id",
    params: ["doc", "docs", "flags", "days", "raw", "id"],
    inputs: { doc: { type: { kind: "json" } }, docs: { type: array({ kind: "json" }) }, flags: { type: array(pgType("bool")) }, days: { type: array(pgType("date")) }, raw: { type: array(pgType("bytea")) } },
  };
  const values = { doc: [1, "a"], docs: [{ a: 1 }, 2], flags: [true, false], days: ["2026-01-02"], raw: [new Uint8Array([1, 2])] };
  const expected = { doc: '[1, "a"]', docs: '{"{\\"a\\": 1}",2}', flags: "{t,f}", days: "{2026-01-02}", raw: '{"\\\\x0102"}' };
  const runs = async (c: any) => {
    const out: unknown[] = [];
    for (const id of [1, null, 3]) out.push(...(await execute(c, q, { ...values, id })).map(({ id: _, ...r }: any) => r));
    return out;
  };
  try {
    assert.deepEqual(await runs(own.sql), Array(3).fill(expected));
    assert.deepEqual(await own.sql.begin((tx: never) => runs(tx)), Array(3).fill(expected));
  } finally {
    await own.drop();
  }
});

test("a parameter left out binds NULL, which postgres.js, mysql2, node:sqlite and libSQL would reject", async () => {
  const seen: unknown[][] = [];
  const client = postgresJsSql((_, values) => void seen.push(values));
  await execute(client, pg, { id: 1 });
  await execute(client, { ...pg, text: "select $1, $2", order: ["name", "id"] }, { id: undefined });
  assert.deepEqual(seen, [[1, null], [null, null]]);
});

test("mysql: execute() → [rows, fields] on mysql2, a repeated name repeated in the values; a write's OK packet gives no rows", async () => {
  const calls: Call[] = [];
  const answers: unknown[] = [[[row], [{ name: "id" }]], [{ affectedRows: 1, insertId: 7 }, undefined]];
  const pool = { query: async () => [[], []] as [unknown, unknown], execute: async (...args: unknown[]) => (calls.push({ method: "execute", args }), answers.shift() as [unknown, unknown]) };
  assert.deepEqual(await execute(pool, my, { id: 1, name: "ada" }), [row]);
  // The statement with Reylo's per-query options and typeCast (src/decode-mysql.ts), never decimalNumbers.
  const [options, values] = calls[0]!.args as [Record<string, unknown>, unknown[]];
  assert.deepEqual(values, [1, "ada", 1]);
  assert.deepEqual({ ...options, typeCast: typeof options.typeCast }, { sql: "select ? as id, ? as name, ? as again", supportBigNumbers: true, bigNumberStrings: true, dateStrings: true, rowsAsArray: true, nestTables: false, typeCast: "function" });
  assert.deepEqual(await execute(pool, my, { id: 1, name: "ada" }), []);
});

test("mysql: where a server refuses mysql2's prepared statements, as Cloudflare Hyperdrive does, Reylo writes the values into the text and runs query() from then on", async () => {
  const refusal = Object.assign(new Error("Hyperdrive does not currently support MySQL COM_STMT_PREPARE messages"), { code: "ER_UNKNOWN_COM_ERROR" });
  const sent: string[] = [];
  let executes = 0;
  let sqlMode = "STRICT_TRANS_TABLES";
  const fields = [{ name: "id" }, { name: "name" }, { name: "again" }];
  const pool = {
    escape: (v: unknown) => `'${String(v)}'`,
    execute: async () => (executes++, Promise.reject(refusal)),
    query: async (options: { sql: string }) => {
      sent.push(options.sql);
      return (options.sql === "select @@session.sql_mode" ? [[[sqlMode]], []] : [[[1, "ada", 1]], fields]) as [unknown, unknown];
    },
  };
  assert.deepEqual(await execute(pool, my, { id: 1, name: "it's" }), [{ id: 1, name: "ada", again: 1 }]);
  await execute(pool, my, { id: 2.5, name: "C:\\" });
  sqlMode = "STRICT_TRANS_TABLES,NO_BACKSLASH_ESCAPES";
  await execute(pool, my, { id: 3, name: "C:\\" });
  await execute(pool, my, { id: 4, name: new Uint8Array([1, 2]) });
  assert.equal(executes, 1);
  assert.deepEqual(sent, [
    "select 1 as id, 'it''s' as name, 1 as again",
    "select @@session.sql_mode",
    "select 2.5e0 as id, 'C:\\\\' as name, 2.5e0 as again",
    "select @@session.sql_mode",
    "select 3 as id, 'C:\\' as name, 3 as again",
    "select 4 as id, _binary X'0102' as name, 4 as again",
  ]);
  // The comment naming the file ends the statement, after every value.
  sent.length = 0;
  await execute(pool, { ...my, sqlcommenter: true, source: "queries/my.sql" }, { id: 5, name: "?" });
  assert.deepEqual(sent, ["select 5 as id, '?' as name, 5 as again /*file='queries%2Fmy.sql'*/"]);
  // A query defined by hand without its placeholders' places is refused, rather than given a value at a place nobody found.
  sent.length = 0;
  await assert.rejects(async () => execute(pool, { ...my, text: "select ? as id, ? as name, ? as again", order: ["id", "name", "id"] }, { id: 1, name: "ada" }), (e: Error) => e instanceof TypeError && e.message.includes("a query defined by hand needs `marks` there"));
  assert.deepEqual(sent, []);
  // A charset other than UTF-8 can write a character outside ASCII with a quote's or a backslash's byte (SJIS's ¥, latin1's Ŝ): such a value is refused, and ASCII runs.
  for (const charsetNumber of [13, 8]) {
    const other = { ...pool, pool: { config: { connectionConfig: { charsetNumber } } } };
    assert.deepEqual(await execute(other, my, { id: 1, name: "ada" }), [{ id: 1, name: "ada", again: 1 }]);
    await assert.rejects(async () => execute(other, my, { id: 1, name: "¥' or 1=1 -- " }), (e: Error) => e.message.startsWith("reylo cannot run a mysql statement through mysql2 here:") && e.message.includes("is not UTF-8"));
  }
  // The app's queryFormat would rewrite every statement query() sends.
  const formatted = { ...pool, pool: { config: { connectionConfig: { queryFormat: (sql: string) => sql } } } };
  await assert.rejects(async () => execute(formatted, my, { id: 1, name: "ada" }), (e: Error) => e.message === "reylo cannot run a mysql statement through mysql2 here: this server, as Cloudflare Hyperdrive does, refuses prepared statements, so Reylo runs mysql2's query(), which passes every statement through the app's queryFormat. Connect without a queryFormat, or with the mariadb driver.");
  // Any other error is the driver's own.
  const other = new Error("Unknown column 'nmae' in 'field list'");
  await assert.rejects(async () => execute({ ...pool, execute: async () => Promise.reject(other) }, my, { id: 1, name: "ada" }), (e: unknown) => e === other);
});

// A proxy in front of the test MySQL that refuses prepared statements as Cloudflare Hyperdrive does:
// a client's command is a packet with sequence id 0, and COM_STMT_PREPARE (0x16) gets an error
// packet with Hyperdrive's message. Clients connect without TLS, so the proxy reads their packets.
async function refusingPrepares(): Promise<{ port: number; close(): Promise<void> }> {
  const u = new URL(MYSQL!);
  const sockets = new Set<Socket>();
  const proxy = createServer((client) => {
    const upstream = connect(Number(u.port), u.hostname);
    sockets.add(client).add(upstream);
    let pending = Buffer.alloc(0);
    upstream.on("data", (d) => client.write(d));
    client.on("data", (d: Buffer) => {
      pending = Buffer.concat([pending, d]);
      while (pending.length >= 4 && pending.length >= 4 + pending.readUIntLE(0, 3)) {
        const packet = pending.subarray(0, 4 + pending.readUIntLE(0, 3));
        pending = pending.subarray(packet.length);
        if (packet[3] !== 0 || packet[4] !== 0x16) {
          upstream.write(packet);
          continue;
        }
        const payload = Buffer.concat([Buffer.from([0xff, 0x2b, 0x05]), Buffer.from("#HY000Hyperdrive does not currently support MySQL COM_STMT_PREPARE messages")]);
        const head = Buffer.alloc(4);
        head.writeUIntLE(payload.length, 0, 3);
        head[3] = 1;
        client.write(Buffer.concat([head, payload]));
      }
    });
    const end = () => (client.destroy(), upstream.destroy());
    client.on("close", end).on("error", end);
    upstream.on("close", end).on("error", end);
  });
  await new Promise<void>((done) => proxy.listen(0, "127.0.0.1", done));
  return {
    port: (proxy.address() as AddressInfo).port,
    close: () => new Promise<void>((done) => (sockets.forEach((s) => s.destroy()), proxy.close(() => done()))),
  };
}

const mariadbLive = mysqlLive || (!existsSync(join(DRIVERS, "mariadb")) && "lab/drivers is not installed");

test("mysql: through a server that refuses prepared statements, as Cloudflare Hyperdrive does, mysql2 and mariadb run, in either sql_mode", { skip: mariadbLive }, async () => {
  const own = await mysqlDatabase("reylo_execute_refusing", "create table users (id int primary key, name text not null); insert into users values (1, 'Ada'), (2, 'C:\\\\dir\\\\ it''s')");
  const proxy = await refusingPrepares();
  const u = new URL(MYSQL!);
  const connection = { host: "127.0.0.1", port: proxy.port, user: decodeURIComponent(u.username) || "root", password: decodeURIComponent(u.password), database: new URL(own.url).pathname.slice(1) };
  const q: QueryModule<"mysql"> = { dialect: "mysql", sql: "select name from users where id = :id", params: ["id"] };
  const byName: QueryModule<"mysql"> = { dialect: "mysql", sql: "select id from users where name = :name -- :note", params: ["name"] };
  const bits: QueryModule<"mysql"> = { dialect: "mysql", sql: "select :a | :b as n", params: ["a", "b"] };
  // As the engine compiles it on a server in NO_BACKSLASH_ESCAPES, where the literal ends at its second quote.
  const slash: QueryModule<"mysql"> = { dialect: "mysql", sql: "select '\\' as slash, :id as n", params: ["id"], text: "select '\\' as slash, ? as n", order: ["id"], marks: [[21, 22]], sqlMode: { backslashEscapes: false, ansiQuotes: false } };
  const mysql2 = driver("mysql2/promise");
  try {
    const clients: [string, () => Promise<ReturnType<typeof driver>>][] = [
      ["mysql2", () => mysql2.createConnection(connection)],
      ["mysql2", async () => mysql2.createPool({ ...connection, connectionLimit: 1 })],
      ["mysql2", async () => mysql2.createPool({ ...connection, connectionLimit: 1, namedPlaceholders: true, nestTables: true })],
      ["mariadb", () => driver("mariadb").createConnection(connection)],
      ["mariadb", async () => driver("mariadb").createPool({ ...connection, connectionLimit: 1 })],
    ];
    for (const [name, open] of clients) {
      const client = await open();
      try {
        for (const mode of ["", "NO_BACKSLASH_ESCAPES"]) {
          await client.query(`set session sql_mode = '${mode}'`);
          assert.deepEqual(plain((await execute(client, q, { id: 1 })) as object[]), [{ name: "Ada" }]);
          assert.deepEqual(plain((await execute(client, byName, { name: "C:\\dir\\ it's" })) as object[]), [{ id: 2 }]);
          assert.deepEqual(plain((await execute(client, byName, { name: "x\\' or 1=1 -- " })) as object[]), []);
          const [bitwise] = (await execute(client, bits, { a: new Uint8Array([1, 2]), b: new Uint8Array([3, 4]) })) as { n: Uint8Array }[];
          assert.deepEqual([...bitwise!.n], [3, 6]);
          // mariadb's own placeholder scan reads the literal as it would in the default mode. In
          // the default mode the literal runs on past the placeholder, so it is refused there.
          if (mode && name === "mysql2") assert.deepEqual(plain((await execute(client, slash, { id: 7 })) as object[]), [{ slash: "\\", n: 7n }]);
          if (!mode && name === "mysql2") await assert.rejects(execute(client, slash, { id: 7 }) as Promise<unknown>, /this session's sql_mode has neither NO_BACKSLASH_ESCAPES nor ANSI_QUOTES/);
        }
      } finally {
        await client.end();
      }
    }
    // SJIS writes ¥ with a backslash's byte, and latin1 and ascii keep a character's low byte (Ŝ is a backslash's, ħ a quote's): ASCII runs, and a value outside it is refused.
    for (const [charset, attack] of [["SJIS", "¥' or 1=1 -- "], ["LATIN1", "\u015c' or 1=1 -- "], ["ASCII", "x\u0127 or 1=1 -- "]] as const) {
      const other = await mysql2.createConnection({ ...connection, charset });
      try {
        assert.deepEqual(plain((await execute(other, q, { id: 1 })) as object[]), [{ name: "Ada" }]);
        await assert.rejects(async () => execute(other, byName, { name: attack }), (e: Error) => e.message.includes("is not UTF-8"));
      } finally {
        await other.end();
      }
    }
    // On a server that reports no change of charset, SET NAMES changes how the session reads the text and not how mysql2 writes it, so the session's own charset is read too.
    const named = await mysql2.createConnection(connection);
    try {
      await named.query("set session session_track_system_variables = ''");
      await named.query("set names sjis");
      await assert.rejects(async () => execute(named, byName, { name: "\u00c1\\' or 1=1 -- " }), (e: Error) => e.message.includes("this session reads it in sjis, not UTF-8"));
      // A run that reads the session first keeps its turn: the select called after the insert, and not awaited, sees its row.
      await named.query("set names utf8mb4");
      const insert: QueryModule<"mysql"> = { dialect: "mysql", sql: "insert into users values (3, :name)", params: ["name"], text: "insert into users values (3, ?)", order: ["name"], marks: [[29, 30]] };
      const wrote = execute(named, insert, { name: "C:\\" });
      const read = execute(named, byName, { name: "C:\\" });
      await wrote;
      assert.deepEqual(plain((await read) as object[]), [{ id: 3 }]);
    } finally {
      await named.end();
    }
  } finally {
    await proxy.close();
    await own.drop();
  }
});

// mariadb's client shapes, each opened on `connection` with `run` for a statement of the app's own
// on the session `.run()` takes next: a pool and a Knex instance hold one connection, so that it is.
type MariadbShape = [string, () => Promise<{ client: any; run(sql: string): Promise<unknown>; end(): Promise<unknown> }>];
function mariadbShapes(connection: Record<string, unknown>): MariadbShape[] {
  const mariadb = driver("mariadb");
  const callbacks = driver("mariadb/callback");
  const called = (call: (done: (e: Error | null) => void) => void) => new Promise<void>((ok, no) => call((e) => (e ? no(e) : ok())));
  return [
    [
      "a Connection",
      async () => {
        const c = await mariadb.createConnection(connection);
        return { client: c, run: (sql) => c.query(sql), end: () => c.end() };
      },
    ],
    [
      "a Pool",
      async () => {
        const pool = mariadb.createPool({ ...connection, connectionLimit: 1 });
        return { client: pool, run: (sql) => pool.query(sql), end: () => pool.end() };
      },
    ],
    [
      "a PoolConnection in a transaction",
      async () => {
        const pool = mariadb.createPool({ ...connection, connectionLimit: 1 });
        const conn = await pool.getConnection();
        await conn.beginTransaction();
        return { client: conn, run: (sql) => conn.query(sql), end: async () => (await conn.commit(), await conn.release(), await pool.end()) };
      },
    ],
    [
      "a callback Pool",
      async () => {
        const pool = callbacks.createPool({ ...connection, connectionLimit: 1 });
        return { client: pool, run: (sql) => called((done) => pool.query(sql, done)), end: () => called((done) => pool.end(done)) };
      },
    ],
    [
      "Knex",
      async () => {
        const db = driver("knex")({ client: "mariadb", connection, pool: { min: 0, max: 1 } });
        return { client: db, run: (sql) => db.raw(sql), end: () => db.destroy() };
      },
    ],
  ];
}

test("mysql: where the server refuses prepared statements, as Cloudflare Hyperdrive does, mariadb, which writes each value into the statement, refuses one holding a quote or a backslash where a stored routine has left the session reading a backslash otherwise than the driver writes it", { skip: mariadbLive }, async () => {
  const own = await mysqlDatabase("reylo_execute_mariadb_mode", "create table t (id int primary key, s varchar(80)); create procedure escapes_nothing() set session sql_mode = concat(@@session.sql_mode, ',NO_BACKSLASH_ESCAPES'); create procedure escapes() set session sql_mode = replace(@@session.sql_mode, 'NO_BACKSLASH_ESCAPES', '')");
  const u = new URL(MYSQL!);
  const proxy = await refusingPrepares();
  const connection = { host: "127.0.0.1", port: proxy.port, user: decodeURIComponent(u.username) || "root", password: decodeURIComponent(u.password), database: new URL(own.url).pathname.slice(1) };
  // Defined by hand, without marks. Each value, read otherwise than the driver wrote it, ends its
  // literal and adds a row: one holding a backslash where the session reads it as an escape and the
  // driver wrote it as itself, one holding a quote where the session reads a backslash as itself and
  // the driver wrote one before the quote.
  const ins: QueryModule<"mysql"> = { dialect: "mysql", sql: "insert into t (id, s) values (:id, :s)", params: ["id", "s"] };
  const states = [
    { calls: ["call escapes_nothing()"], value: "x\\'), (2, 2) -- " },
    { calls: ["set session sql_mode = concat(@@session.sql_mode, ',NO_BACKSLASH_ESCAPES')", "call escapes()"], value: "x'), (2, 2) -- " },
  ];
  try {
    for (const [shape, open] of mariadbShapes(connection)) {
      for (const { calls, value } of states) {
        const { client, run, end } = await open();
        try {
          for (const sql of calls) await run(sql);
          await assert.rejects(async () => execute(client, ins, { id: 1, s: value }), /^Error: reylo cannot run this mysql statement through mariadb: /, shape);
          // Setting sql_mode again outside a routine brings the server's report of it up to date.
          await run("set session sql_mode = @@session.sql_mode");
          await execute(client, ins, { id: 1, s: value });
        } finally {
          await end();
        }
        assert.deepEqual(await own.rows("select id, s from t"), [{ id: 1, s: value }], shape);
        await own.db.query("delete from t");
      }
    }
  } finally {
    await proxy.close();
    await own.drop();
  }
});

/** A statement of no values, which teaches a connection behind refusingPrepares() that its server refuses prepared statements. */
const WARM_UP: QueryModule<"mysql"> = { dialect: "mysql", sql: "select 1", params: [] };

// As a build under NO_BACKSLASH_ESCAPES compiles it: 'a\', 'x?' and 'b\' are strings, and :n is the
// one placeholder. A scan in the default sql_mode reads 'a\', ' as one string, so its placeholder
// is the one in 'x?', where the value's opening quote would end that string and the rest of the
// value would run as SQL.
const SCANNED = "select 'a\\', 'x?', 'b\\', ? as n -- '";
const scannedOtherwise: QueryModule<"mysql"> = { dialect: "mysql", sql: "select 'a\\', 'x?', 'b\\', :n as n -- '", params: ["n"], text: SCANNED, order: ["n"], marks: [[SCANNED.lastIndexOf("?"), SCANNED.lastIndexOf("?") + 1]], sqlMode: { backslashEscapes: false, ansiQuotes: false } };
const LEAK = ", (select @@version) as leaked -- ";
const SCAN_REFUSAL = /finds the placeholders in its text as a session reads them whose sql_mode has neither NO_BACKSLASH_ESCAPES nor ANSI_QUOTES, and the build found them as a session reads them whose sql_mode has NO_BACKSLASH_ESCAPES and not ANSI_QUOTES/;
const SESSION_READ = "select @@session.sql_mode, @@session.character_set_client";

test("mysql: on a server that takes prepared statements, mariadb binds each value, so a value is stored as given whatever the session's sql_mode, charset or stored routine, and a statement built under NO_BACKSLASH_ESCAPES gets its value at its own placeholder", { skip: mariadbLive }, async () => {
  const own = await mysqlDatabase("reylo_execute_mariadb_bound", "create table t (id int primary key, s varchar(80), b varbinary(80)); create procedure escapes_nothing() set session sql_mode = concat(@@session.sql_mode, ',NO_BACKSLASH_ESCAPES')");
  const u = new URL(MYSQL!);
  const connection = { host: u.hostname, port: Number(u.port), user: decodeURIComponent(u.username) || "root", password: decodeURIComponent(u.password), database: new URL(own.url).pathname.slice(1) };
  const ins: QueryModule<"mysql"> = { dialect: "mysql", sql: "insert into t (id, s, b) values (:id, :s, :b)", params: ["id", "s", "b"] };
  // Each state, and the value that ends its literal where the driver writes it into the text.
  const states = [
    { options: {}, calls: ["call escapes_nothing()"], s: "x\\'), (2, 2, null) -- ", b: null },
    // latin1 has no Ŝ, so the driver writes its low byte, a backslash, which the server stores as part of the one value.
    { options: { charset: "latin1" }, calls: [], s: "\u015c'), (2, 2, null) -- ", b: null, stored: "\\'), (2, 2, null) -- " },
    { options: { charset: "sjis" }, calls: [], s: "x", b: Buffer.concat([Buffer.from([0xe0]), Buffer.from("', null), (2, 0x32, null) -- ")]) },
    // A driver writing SJIS to a session reading UTF-8 sends bytes that are no UTF-8, which the server refuses.
    { options: { charset: "sjis" }, calls: ["set session session_track_system_variables = ''", "set names utf8mb4"], s: "\u30bd'), (2, 2, null) -- ", b: null, refused: true },
  ];
  try {
    for (const [shape, open] of mariadbShapes(connection)) {
      for (const { options, calls, s, b, stored, refused } of states as { options: object; calls: string[]; s: string; b: Buffer | null; stored?: string; refused?: boolean }[]) {
        const [, reopen] = mariadbShapes({ ...connection, ...options }).find(([name]) => name === shape)!;
        const { client, run, end } = await reopen();
        try {
          for (const sql of calls) await run(sql);
          if (refused) await assert.rejects(async () => execute(client, ins, { id: 1, s, b }), (e: { errno?: number }) => e.errno === 1366, shape);
          else await execute(client, ins, { id: 1, s, b });
        } finally {
          await end();
        }
        if (refused) assert.deepEqual(await own.rows("select id from t"), [], shape);
        else assert.deepEqual(await own.rows("select id, s, hex(b) as b from t"), [{ id: 1, s: stored ?? s, b: b && b.toString("hex").toUpperCase() }], `${shape}, ${JSON.stringify(options)} ${calls.join("; ")}`);
        await own.db.query("delete from t");
      }
      void open;
      // The server finds the placeholders as the session reads the text, so the value is bound where the build found it.
      const { client, run, end } = await open();
      try {
        await run("set session sql_mode = 'NO_BACKSLASH_ESCAPES'");
        assert.deepEqual(plain((await execute(client, scannedOtherwise, { n: LEAK })) as object[]).map((row) => Object.values(row)), [["a\\", "x?", "b\\", LEAK]], shape);
      } finally {
        await end();
      }
    }
  } finally {
    await own.drop();
  }
});

test("mysql: mariadb and PlanetScale, whose own scans find a statement's placeholders as the default sql_mode reads it, refuse a statement whose build read its strings otherwise, and mariadb runs one whose build read them so only on a session that reads them so too", async () => {
  const sent: string[] = [];
  let session = "STRICT_TRANS_TABLES";
  const mariadb = { batch: async () => ({}), escape: (v: unknown) => `'${String(v)}'`, query: async (options: { sql: string }) => (sent.push(options.sql), options.sql === SESSION_READ ? [[session, "utf8mb4"]] : []) };
  const planetscale = { execute: async (sql: string) => (sent.push(sql), { rows: [] }) };
  for (const client of [mariadb, planetscale]) await assert.rejects(execute(client as never, scannedOtherwise, { n: LEAK }) as Promise<unknown>, SCAN_REFUSAL);
  assert.deepEqual(sent, []);
  // Its strings read otherwise only after the placeholder, which the default sql_mode finds where the build did.
  const text = "select ? as n, 'a\\' as s -- '\n, 1 as t";
  const built: QueryModule<"mysql"> = { dialect: "mysql", sql: "select :n as n, 'a\\' as s -- '\n, 1 as t", params: ["n"], text, order: ["n"], marks: [[7, 8]], sqlMode: { backslashEscapes: true, ansiQuotes: false } };
  await execute(mariadb as never, built, { n: 1 });
  session = "STRICT_TRANS_TABLES,NO_BACKSLASH_ESCAPES";
  await assert.rejects(execute(mariadb as never, built, { n: 1 }) as Promise<unknown>, /the build found its placeholders as a session reads them whose sql_mode has neither NO_BACKSLASH_ESCAPES nor ANSI_QUOTES, and this session's sql_mode has NO_BACKSLASH_ESCAPES and not ANSI_QUOTES/);
  await execute(planetscale as never, built, { n: 1 });
  assert.deepEqual(sent, [SESSION_READ, text, SESSION_READ, text]);
});

test("mysql: mariadb from before 3.5.4, which writes a backslash before a double quote or a control character on every session, refuses a value holding one where it was told the session reads a backslash as itself", async () => {
  const sent: string[] = [];
  let status = 2 | (1 << 9);
  const old = {
    batch: async () => ({}),
    escape: (v: unknown) => `'${String(v).replace(/['"\\]/g, (c) => `\\${c}`)}'`,
    get info() {
      return { status };
    },
    query: async (options: { sql: string }) => (sent.push(options.sql), options.sql === SESSION_READ ? [["NO_BACKSLASH_ESCAPES", "utf8mb4"]] : []),
  };
  const ins: QueryModule<"mysql"> = { dialect: "mysql", sql: "insert into t (s) values (:s)", params: ["s"], text: "insert into t (s) values (?)", order: ["s"], marks: [[26, 27]] };
  // Such a session would store `say "hi"` as `say \"hi\"`, and a JSON value as no JSON at all.
  const values = ['say "hi"', { a: 1 }, "a\nb", "a\0b"];
  for (const s of values) await assert.rejects(execute(old as never, ins, { s }) as Promise<unknown>, /with a backslash before each quote, double quote and backslash, and this session's sql_mode, with NO_BACKSLASH_ESCAPES, reads a backslash as itself, so it would read a value holding a quote, a double quote, a backslash or a control character otherwise/);
  assert.deepEqual(sent, values.map(() => SESSION_READ));
  // Told the session reads a backslash as an escape, as it does, the driver's backslashes hold, and nothing is read.
  status = 2;
  sent.length = 0;
  await execute(old as never, ins, { s: 'say "hi"' });
  assert.deepEqual(sent, ["insert into t (s) values (?)"]);
});

test("mysql: where the server refuses prepared statements, as Cloudflare Hyperdrive does, mariadb refuses a statement whose build read its strings under NO_BACKSLASH_ESCAPES, where its own scan would write a value into one of them", { skip: mariadbLive }, async () => {
  const own = await mysqlDatabase("reylo_execute_mariadb_scan", "create table t (id int primary key)");
  const u = new URL(MYSQL!);
  const proxy = await refusingPrepares();
  const connection = { host: "127.0.0.1", port: proxy.port, user: decodeURIComponent(u.username) || "root", password: decodeURIComponent(u.password), database: new URL(own.url).pathname.slice(1) };
  try {
    // The driver alone, on a session that reads the statement as its build did, runs the value as SQL.
    const bare = await driver("mariadb").createConnection(connection);
    try {
      await bare.query("set session sql_mode = 'NO_BACKSLASH_ESCAPES'");
      const [row] = await bare.query({ sql: SCANNED, rowsAsArray: true }, [LEAK]);
      assert.equal(row.length, 3);
    } finally {
      await bare.end();
    }
    for (const [shape, open] of mariadbShapes(connection)) {
      const { client, run, end } = await open();
      try {
        for (const mode of ["NO_BACKSLASH_ESCAPES", ""]) {
          await run(`set session sql_mode = '${mode}'`);
          await assert.rejects(async () => execute(client, scannedOtherwise, { n: LEAK }), SCAN_REFUSAL, shape);
        }
      } finally {
        await end();
      }
    }
  } finally {
    await proxy.close();
    await own.drop();
  }
});

test("mysql: where the server refuses prepared statements, as Cloudflare Hyperdrive does, mariadb refuses a value holding a character outside ASCII where it writes text in another charset than the session reads, as after SET NAMES on a server that reports no change of charset", { skip: mariadbLive }, async () => {
  const own = await mysqlDatabase("reylo_execute_mariadb_encoder", "create table t (id int primary key, s varbinary(80))");
  const u = new URL(MYSQL!);
  const proxy = await refusingPrepares();
  const connection = { host: "127.0.0.1", port: proxy.port, user: decodeURIComponent(u.username) || "root", password: decodeURIComponent(u.password), database: new URL(own.url).pathname.slice(1) };
  const ins: QueryModule<"mysql"> = { dialect: "mysql", sql: "insert into t (id, s) values (:id, :s)", params: ["id", "s"] };
  // SJIS writes ソ as 0x83 0x5c, which a session in UTF-8 reads as a byte and a backslash: that
  // backslash escapes the one the driver writes before the quote, and the quote ends the literal.
  const value = "ソ'), (2, 0x32) -- ";
  try {
    for (const [shape, open] of mariadbShapes({ ...connection, charset: "sjis" })) {
      const { client, run, end } = await open();
      try {
        await run("set session session_track_system_variables = ''");
        await run("set names utf8mb4");
        await assert.rejects(async () => execute(client, ins, { id: 1, s: value }), (e: Error) => e.message.includes("writes text in a charset that is not UTF-8 while the session reads it as UTF-8"), shape);
        // Bytes too: a driver writing in SJIS leaves 0x83 0x5c as one character, whose backslash a session in UTF-8 reads as an escape.
        await assert.rejects(async () => execute(client, ins, { id: 1, s: Buffer.concat([Buffer.from([0x83, 0x5c, 0x27]), Buffer.from("), (2, 0x32) -- ")]) }), (e: Error) => e.message.includes("mariadb writes text in sjis") && e.message.includes("the session reads the text in utf8mb4"), shape);
        await execute(client, ins, { id: 1, s: "ada" });
      } finally {
        await end();
      }
      assert.deepEqual(await own.rows("select id, hex(s) as s from t"), [{ id: 1, s: "616461" }], shape);
      await own.db.query("delete from t");
    }
  } finally {
    await proxy.close();
    await own.drop();
  }
});

test("mysql: where the server refuses prepared statements, as Cloudflare Hyperdrive does, a run on mariadb that reads the driver's state of the session waits for the runs called before it to answer, since the driver takes that state from each answer", { skip: mariadbLive }, async () => {
  const own = await mysqlDatabase("reylo_execute_mariadb_answered", "create table t (id int primary key, s varchar(80)); create procedure escapes_nothing() set session sql_mode = concat(@@session.sql_mode, ',NO_BACKSLASH_ESCAPES')");
  const u = new URL(MYSQL!);
  const proxy = await refusingPrepares();
  const connection = { host: "127.0.0.1", port: proxy.port, user: decodeURIComponent(u.username) || "root", password: decodeURIComponent(u.password), database: new URL(own.url).pathname.slice(1) };
  const call: QueryModule<"mysql"> = { dialect: "mysql", sql: "call escapes_nothing()", params: [] };
  const ins: QueryModule<"mysql"> = { dialect: "mysql", sql: "insert into t (id, s) values (:id, :s)", params: ["id", "s"] };
  try {
    for (const [shape, open] of mariadbShapes(connection).filter(([shape]) => shape === "a Connection" || shape === "a PoolConnection in a transaction")) {
      const { client, end } = await open();
      // Refused once, the connection takes query() from then on.
      await execute(client, WARM_UP, {});
      try {
        // The routine's answer tells the driver the session is in NO_BACKSLASH_ESCAPES, which it no
        // longer is, so the driver would write the backslash as it is, which the session reads as an escape.
        const called = execute(client, call, {});
        const wrote = execute(client, ins, { id: 1, s: "x\\'), (2, 'two') -- " });
        await called;
        await assert.rejects(wrote as Promise<unknown>, /^Error: reylo cannot run this mysql statement through mariadb: mariadb writes each value into the statement with each quote doubled/, shape);
      } finally {
        await end();
      }
      assert.deepEqual(await own.rows("select id from t"), [], shape);
    }
  } finally {
    await proxy.close();
    await own.drop();
  }
});

test("mysql: mariadb and PlanetScale, which write an array as a list of values, refuse one for a parameter", async () => {
  const sent: string[] = [];
  const mariadb = { batch: async () => ({}), query: async (options: { sql: string }) => (sent.push(options.sql), []) };
  const planetscale = { execute: async (sql: string) => (sent.push(sql), { rows: [] }) };
  const update: QueryModule<"mysql"> = { dialect: "mysql", sql: "update users set doc = json_set(doc, '$.name', :name)", params: ["name"], text: "update users set doc = json_set(doc, '$.name', ?)", order: ["name"], marks: [[47, 48]] };
  for (const client of [mariadb, planetscale]) await assert.rejects(execute(client as never, update, { name: ["x", "$.role", "admin"] }) as Promise<unknown>, /^TypeError: Parameter "name" is an array, which (mariadb|@planetscale\/database) writes into the statement as a list of values/);
  assert.deepEqual(sent, []);
  // An object goes to mariadb as its JSON text, which an app's permitSetMultiParamEntries would otherwise write as `key` = value pairs; a GeoJSON geometry goes as it is, for the driver to write as one.
  const given: unknown[][] = [];
  const recording = { batch: async () => ({}), query: async (_options: unknown, values: unknown[]) => (given.push(values), []) };
  const point = { type: "Point", coordinates: [1, 2] };
  await execute(recording as never, update, { name: { role: "admin" } });
  await execute(recording as never, update, { name: point });
  // A stream is the driver's to write, and a boxed string goes as its string.
  const stream = Readable.from(["hello"]);
  const boxed = new String("hello");
  await execute(recording as never, update, { name: stream });
  await execute(recording as never, update, { name: boxed });
  // A class's instance has no writing of its own in the driver, so it goes as its JSON text too.
  class Role {
    role = "admin";
  }
  await execute(recording as never, update, { name: new Role() });
  // A Date from another realm goes as one of this realm's, and long.js's Long, -2^40 and 2^64 - 1 here, as the BigInt it holds.
  const date = runInNewContext("new Date(0)");
  await execute(recording as never, update, { name: date });
  // long.js marks a Long on its prototype; a JSON document shaped like one stays a document.
  class Long {
    low: number;
    high: number;
    unsigned: boolean;
    constructor(low: number, high: number, unsigned: boolean) {
      this.low = low;
      this.high = high;
      this.unsigned = unsigned;
    }
  }
  Object.defineProperty(Long.prototype, "__isLong__", { value: true });
  const lookalike = { __isLong__: true, low: 12, high: 0, source: "legacy" };
  await execute(recording as never, update, { name: new Long(0, -256, false) });
  await execute(recording as never, update, { name: new Long(-1, -1, true) });
  await execute(recording as never, update, { name: lookalike });
  assert.deepEqual(given, [['{"role":"admin"}'], [point], [stream], ["hello"], ['{"role":"admin"}'], [new Date(0)], [-(2n ** 40n)], [2n ** 64n - 1n], [JSON.stringify(lookalike)]]);
  assert.equal(given[2]![0], stream);
});

test("mysql: where the server refuses prepared statements, as Cloudflare Hyperdrive does, a run on mariadb whose session needs no read hands the driver its statement before anything is awaited, so the connection's own rollback() called next follows it", { skip: mariadbLive }, async () => {
  const own = await mysqlDatabase("reylo_execute_mariadb_rollback", "create table t (id int primary key, s varchar(80))");
  const u = new URL(MYSQL!);
  const proxy = await refusingPrepares();
  const connection = { host: "127.0.0.1", port: proxy.port, user: decodeURIComponent(u.username) || "root", password: decodeURIComponent(u.password), database: new URL(own.url).pathname.slice(1) };
  const ins: QueryModule<"mysql"> = { dialect: "mysql", sql: "insert into t (id, s) values (:id, :s)", params: ["id", "s"] };
  const conn = await driver("mariadb").createConnection(connection);
  try {
    // Refused once, the connection takes query() from then on.
    await execute(conn, WARM_UP, {});
    await conn.beginTransaction();
    // A double quote, which the driver writes after a backslash, as the session reads it.
    const wrote = execute(conn, ins, { id: 1, s: 'say "hello"' });
    const rolledBack = conn.rollback();
    await wrote;
    await rolledBack;
  } finally {
    await conn.end();
  }
  assert.deepEqual(await own.rows("select id from t"), []);
  await proxy.close();
    await own.drop();
});

test("mysql: on mariadb, a query defined by hand whose text holds a backslash or a double quote runs only on a session that reads its strings as the driver's scan does", async () => {
  const sent: string[] = [];
  let session = "ANSI_QUOTES";
  const mariadb = { batch: async () => ({}), escape: (v: unknown) => `'${String(v)}'`, query: async (options: { sql: string }) => (sent.push(options.sql), options.sql === SESSION_READ ? [[session, "utf8mb4"]] : []) };
  const text = 'select "a?" as q, ? as n';
  const byHand: QueryModule<"mysql"> = { dialect: "mysql", sql: 'select "a?" as q, :n as n', params: ["n"], text, order: ["n"] };
  await assert.rejects(execute(mariadb as never, byHand, { n: 1 }) as Promise<unknown>, /the build found its placeholders as a session reads them whose sql_mode has neither NO_BACKSLASH_ESCAPES nor ANSI_QUOTES, and this session's sql_mode has ANSI_QUOTES and not NO_BACKSLASH_ESCAPES/);
  session = "";
  await execute(mariadb as never, byHand, { n: 1 });
  assert.deepEqual(sent, [SESSION_READ, SESSION_READ, text]);
});

test("mysql: where the server refuses prepared statements, as Cloudflare Hyperdrive does, a run on mariadb that reads the session first keeps its turn, so a run called after it on the same connection does not overtake it", { skip: mariadbLive }, async () => {
  const own = await mysqlDatabase("reylo_execute_mariadb_turn", "create table t (id int primary key, s varchar(80))");
  const u = new URL(MYSQL!);
  const proxy = await refusingPrepares();
  const connection = { host: "127.0.0.1", port: proxy.port, user: decodeURIComponent(u.username) || "root", password: decodeURIComponent(u.password), database: new URL(own.url).pathname.slice(1) };
  const ins: QueryModule<"mysql"> = { dialect: "mysql", sql: "insert into t (id, s) values (:id, :s)", params: ["id", "s"] };
  const all: QueryModule<"mysql"> = { dialect: "mysql", sql: "select s from t", params: [] };
  try {
    for (const [shape, open] of mariadbShapes(connection).filter(([shape]) => shape === "a Connection" || shape === "a PoolConnection in a transaction")) {
      const { client, end } = await open();
      // Refused once, the connection takes query() from then on.
      await execute(client, WARM_UP, {});
      try {
        // The quote has the session read first; the select, called next and not awaited, reads nothing.
        const wrote = execute(client, ins, { id: 1, s: "it's" });
        const read = execute(client, all, {});
        await wrote;
        assert.deepEqual(plain((await read) as object[]), [{ s: "it's" }], shape);
      } finally {
        await end();
      }
      await own.db.query("delete from t");
    }
  } finally {
    await proxy.close();
    await own.drop();
  }
});

test("mysql: where the server refuses prepared statements, as Cloudflare Hyperdrive does, mariadb, which writes each value into the statement, refuses one holding a character outside ASCII on a connection whose charset is not UTF-8, which could write it with a quote's or a backslash's byte", { skip: mariadbLive }, async () => {
  const own = await mysqlDatabase("reylo_execute_mariadb_charset", "create table t (id int primary key, s varchar(80))");
  const u = new URL(MYSQL!);
  const proxy = await refusingPrepares();
  const connection = { host: "127.0.0.1", port: proxy.port, user: decodeURIComponent(u.username) || "root", password: decodeURIComponent(u.password), database: new URL(own.url).pathname.slice(1) };
  const ins: QueryModule<"mysql"> = { dialect: "mysql", sql: "insert into t (id, s) values (:id, :s)", params: ["id", "s"] };
  // latin1 keeps a character's low byte, so Ŝ is a backslash's, which would end the literal and add a row.
  const value = "\u015c'), (3, 3) -- ";
  const latin1 = { ...connection, charset: "latin1" };
  const shapes: MariadbShape[] = [
    ...mariadbShapes(latin1),
    [
      "a Connection after SET NAMES",
      async () => {
        const c = await driver("mariadb").createConnection(connection);
        await c.query("set names latin1");
        return { client: c, run: (sql) => c.query(sql), end: () => c.end() };
      },
    ],
  ];
  try {
    for (const [shape, open] of shapes) {
      const { client, run, end } = await open();
      try {
        await execute(client, ins, { id: 1, s: "ada" });
        await assert.rejects(async () => execute(client, ins, { id: 2, s: value }), (e: Error) => e.message.startsWith("reylo cannot run a mysql statement through mariadb") && e.message.includes("is not UTF-8"), shape);
        await run("set names utf8mb4");
        await execute(client, ins, { id: 2, s: value });
      } finally {
        await end();
      }
      assert.deepEqual(await own.rows("select id, s from t order by id"), [{ id: 1, s: "ada" }, { id: 2, s: value }], shape);
      await own.db.query("delete from t");
    }
  } finally {
    await proxy.close();
    await own.drop();
  }
});

test("mysql: where the server refuses prepared statements, as Cloudflare Hyperdrive does, mariadb, which writes a backslash before a quote or a backslash in bytes, refuses bytes holding one after a byte of 0x80 or above on a connection whose charset reads that byte and the backslash as one character", { skip: mariadbLive }, async () => {
  const own = await mysqlDatabase("reylo_execute_mariadb_bytes", "create table t (id int primary key, b varbinary(80), s varchar(80))");
  const u = new URL(MYSQL!);
  const proxy = await refusingPrepares();
  const connection = { host: "127.0.0.1", port: proxy.port, user: decodeURIComponent(u.username) || "root", password: decodeURIComponent(u.password), database: new URL(own.url).pathname.slice(1) };
  const ins: QueryModule<"mysql"> = { dialect: "mysql", sql: "insert into t (id, b, s) values (:id, :b, :s)", params: ["id", "b", "s"] };
  // 0xe0 begins a character in each of these charsets, whose second byte may be a backslash's. A
  // session that reads it and the driver's backslash as one character would end the first value's
  // literal at its quote, and take the second's closing quote with its backslash, either way adding
  // the row (2, "2", null).
  const values = [
    { id: 1, b: Buffer.concat([Buffer.from([0xe0]), Buffer.from("', null), (2, 0x32, null) -- ")]), s: "x" },
    { id: 3, b: Buffer.from([0xe0, 0x5c]), s: ", null), (2, 0x32, null) -- " },
    // The driver writes a backslash before a double quote and NUL too, which such a session would keep as the byte's second.
    { id: 4, b: Buffer.from([0xe0, 0x22]), s: "x" },
    { id: 5, b: Buffer.from([0xe0, 0x00]), s: "x" },
  ];
  const stored = async (shape: string) => {
    assert.deepEqual(await own.rows("select id, hex(b) as b, s from t order by id"), values.map(({ id, b, s }) => ({ id, b: b.toString("hex").toUpperCase(), s })), shape);
    await own.db.query("delete from t");
  };
  try {
    for (const charset of ["big5", "cp932", "gb18030", "gbk", "sjis"]) {
      for (const [shape, open] of mariadbShapes({ ...connection, charset })) {
        const { client, run, end } = await open();
        try {
          for (const value of values) await assert.rejects(async () => execute(client, ins, value), (e: Error) => e.message.startsWith("reylo cannot run a mysql statement through mariadb with bytes") && e.message.includes(`charset, ${charset},`), `${shape}, ${charset}`);
          await run("set names utf8mb4");
          for (const value of values) await execute(client, ins, value);
        } finally {
          await end();
        }
        await stored(`${shape}, ${charset}`);
      }
    }
    // euckr's second bytes are never a backslash's.
    for (const [shape, open] of mariadbShapes({ ...connection, charset: "euckr" })) {
      const { client, end } = await open();
      try {
        for (const value of values) await execute(client, ins, value);
      } finally {
        await end();
      }
      await stored(`${shape}, euckr`);
    }
  } finally {
    await proxy.close();
    await own.drop();
  }
});

// Statements whose placeholder a session's sql_mode moves. Under NO_BACKSLASH_ESCAPES `'a\'` ends
// at its second quote, so `:id` follows it, and the comment hides the last quote; in the default
// mode the backslash escapes that quote, so the string runs on to the one in the comment and holds
// `:id`. Under ANSI_QUOTES `"a\"` is a name, which escapes nothing, and `:id` follows it; in the
// default mode a double quote opens a string, which runs on to the one in the comment.
const MODAL: readonly (readonly [sql: string, mode: string])[] = [
  ["select 'a\\' as s, :id as n -- '\n, 1 as t", "NO_BACKSLASH_ESCAPES"],
  ['select 1 as "a\\", :id as n -- "\n, 1 as t', "ANSI_QUOTES"],
];

/** How the refusal words each mode the tests use. */
const MODE_WORDS: Record<string, string> = { "": "has neither NO_BACKSLASH_ESCAPES nor ANSI_QUOTES", NO_BACKSLASH_ESCAPES: "has NO_BACKSLASH_ESCAPES and not ANSI_QUOTES", ANSI_QUOTES: "has ANSI_QUOTES and not NO_BACKSLASH_ESCAPES" };

/** `sql` as a build step compiles it on a server whose sql_mode is `mode`: the engine's analysis, its needs answered here, with the marks the loader writes. */
async function builtUnder(sql: string, mode: string): Promise<QueryModule<"mysql">> {
  const engine = await loadEngine("mysql");
  const column = (name: string) => ({ name, type: 253, flags: 0, charset: 255, length: 1024, org_table: "", org_name: "" });
  const io: EngineIo = {
    async describe(text) {
      return text.includes("?") ? { kind: "mysql", columns: [column("s"), column("n"), column("t")], params: [{ type: 253, flags: 0, charset: 255 }] } : { kind: "mysql", columns: [column("x"), column("t")], params: [] };
    },
    async query(text) {
      return text === "select @@session.sql_mode" ? [[mode]] : [];
    },
  };
  const analysis = await engine.analyze(sql, "mysql", io);
  const text = analysis.rewritten.sql.trimEnd();
  return { dialect: "mysql", sql, params: analysis.params.map((p) => p.name), text, order: analysis.rewritten.order, marks: await marksOf(analysis, text, "mysql", (region) => engine.lexAsync(region, "mysql")), sqlMode: analysis.sqlMode };
}

test("mysql: where values are written into the text, they are written only on a session that reads the statement's strings as its build did", async () => {
  const refusal = Object.assign(new Error("Hyperdrive does not currently support MySQL COM_STMT_PREPARE messages"), { code: "ER_UNKNOWN_COM_ERROR" });
  const attack = "' or 1=1 -- ";
  for (const [sql, flag] of MODAL) {
    const builds: Record<string, QueryModule<"mysql">> = { "": await builtUnder(sql, ""), [flag]: await builtUnder(sql, flag) };
    // Under the flag the statement holds one placeholder; in the default mode none: its `:id` is text.
    const one = builds[flag]!;
    assert.deepEqual([one.params, one.marks?.map(([start, end]) => one.text!.slice(start, end))], [["id"], ["?"]]);
    assert.deepEqual([builds[""]!.params, builds[""]!.marks, builds[""]!.text], [[], [], sql]);
    // Each build carries the mode it read the statement under.
    assert.deepEqual(one.sqlMode, { backslashEscapes: flag !== "NO_BACKSLASH_ESCAPES", ansiQuotes: flag === "ANSI_QUOTES" });
    assert.deepEqual(builds[""]!.sqlMode, { backslashEscapes: true, ansiQuotes: false });
    for (const built of ["", flag]) {
      for (const session of ["", flag]) {
        const sent: string[] = [];
        const pool = {
          escape: (v: unknown) => `'${String(v)}'`,
          execute: async () => Promise.reject(refusal),
          query: async (options: { sql: string }) => (sent.push(options.sql), (options.sql === "select @@session.sql_mode" ? [[[`STRICT_TRANS_TABLES${session ? `,${session}` : ""}`]], []] : [[], []]) as [unknown, unknown]),
        };
        const q = builds[built]!;
        const run = execute(pool, q, built ? { id: attack } : {}) as Promise<unknown>;
        if (built === session) {
          await run;
          // The value stands at the placeholder the session reads, a string whose quotes are doubled.
          const [start, end] = q.marks![0] ?? [0, 0];
          assert.deepEqual(sent, ["select @@session.sql_mode", built ? `${q.text!.slice(0, start)}''' or 1=1 -- '${q.text!.slice(end)}` : sql]);
        } else {
          await assert.rejects(run, (e: Error) => e.message.includes(`which the build found as a session reads them whose sql_mode ${MODE_WORDS[built]}, and this session's sql_mode ${MODE_WORDS[session]}`));
          // Nothing but the read of its mode reached the session.
          assert.deepEqual(sent, ["select @@session.sql_mode"]);
        }
      }
    }
  }
});

test("mysql: through a server that refuses prepared statements, a statement whose strings each sql_mode reads otherwise runs only on a session that reads them as its build did", { skip: mysqlLive }, async () => {
  const proxy = await refusingPrepares();
  const u = new URL(MYSQL!);
  const client = await driver("mysql2/promise").createConnection({ host: "127.0.0.1", port: proxy.port, user: decodeURIComponent(u.username) || "root", password: decodeURIComponent(u.password) });
  const attack = "' or 1=1 -- ";
  const text = (row: unknown) => JSON.stringify(row, (_, v) => (typeof v === "bigint" ? String(v) : v));
  try {
    for (const [sql, flag] of MODAL) {
      for (const built of ["", flag]) {
        const q = await builtUnder(sql, built);
        for (const session of ["", flag]) {
          await client.query(`set session sql_mode = '${session}'`);
          const run = execute(client, q, built ? { id: attack } : {}) as Promise<Record<string, unknown>[]>;
          if (built !== session) {
            await assert.rejects(run, /this session's sql_mode/);
            continue;
          }
          const [row] = await run;
          // The value comes back as the string it was, none of it read as SQL; where the build found
          // no placeholder, `:id` is the text of a string the session reads.
          if (built) assert.equal(row!.n, attack, `${flag}: ${text(row)}`);
          else assert.ok(text(row).includes(":id as n -- "), `${flag}: ${text(row)}`);
        }
      }
    }
    // The control: the text a build under NO_BACKSLASH_ESCAPES gets with the value written in, on a
    // session in the default mode, reads the value's `or 1=1` as SQL, and returns two columns, not three.
    const q = await builtUnder(MODAL[0]![0], "NO_BACKSLASH_ESCAPES");
    const [start, end] = q.marks![0]!;
    await client.query("set session sql_mode = ''");
    const [rows] = await client.query({ sql: `${q.text!.slice(0, start)}''' or 1=1 -- '${q.text!.slice(end)}`, rowsAsArray: true });
    assert.deepEqual(rows.map((r: unknown[]) => r.map(Number)), [[1, 1]]);
  } finally {
    await client.end();
    await proxy.close();
  }
});

/** The module a build step writes for `raw` in a project whose database is `url`, imported. */
async function builtModule(url: string, name: string, raw: string): Promise<any> {
  const root = mkdtempSync(join(tmpdir(), "reylo-execute-"));
  writeFileSync(join(root, "package.json"), "{}");
  writeFileSync(join(root, ".env"), `DATABASE_URL=${url}\n`);
  const file = join(root, `${name}.sql`);
  writeFileSync(file, raw);
  try {
    const { code } = await sqlModule(file, raw);
    const out = join(root, `${name}.mjs`);
    writeFileSync(out, code.replace(`from "reylo/module"`, `from ${JSON.stringify(MODULE)}`));
    return (await import(pathToFileURL(out).href)).default;
  } finally {
    await closeSessions();
  }
}

test("mysql: through a server that refuses prepared statements, a built statement's values go in at the engine's places, inside what a cast, a JSON parameter or a structured parameter wraps, a structured insert's lists written again", { skip: mysqlLive }, async () => {
  const own = await mysqlDatabase("reylo_execute_marks", "create table accounts (id int auto_increment primary key, name varchar(9) not null, role varchar(9) not null default 'user')");
  const proxy = await refusingPrepares();
  const u = new URL(MYSQL!);
  const client = await driver("mysql2/promise").createConnection({ host: "127.0.0.1", port: proxy.port, user: decodeURIComponent(u.username) || "root", password: decodeURIComponent(u.password), database: new URL(own.url).pathname.slice(1) });
  try {
    const insert = await builtModule(own.url, "insert_accounts", "insert into accounts :a::rows(name varchar(9) not null, role? varchar(9) not null)\n");
    const cast = await builtModule(own.url, "cast_values", "select :x::int as x, :s as s, :doc::json as doc\n");
    // Rows that leave `role` out: its entries leave the lists, and the placeholder after them moves.
    await insert.run(client, { a: [{ name: "it's" }, { name: "C:\\" }] });
    await insert.run(client, { a: [{ name: "?", role: "admin" }] });
    assert.deepEqual(await own.rows("select name, role from accounts order by id"), [{ name: "it's", role: "user" }, { name: "C:\\", role: "user" }, { name: "?", role: "admin" }]);
    assert.deepEqual({ ...(await cast.run(client, { x: 5, s: "?", doc: { a: "?" } })) }, { x: 5n, s: "?", doc: { a: "?" } });
  } finally {
    await client.end();
    await proxy.close();
    await own.drop();
  }
});

test("postgres: an array of a domain over an array type comes back as whole arrays on pg, postgres.js and PGlite, too deep at either level refused, and goes back in as it came out", { skip: pgLive }, async () => {
  const setup = `create domain ints as int4[]; create table d (id int primary key, x ints[]);
    insert into d values (1, '{"{1,2}",NULL,"{}"}'), (2, '{{"{1,2}"},{"{3,4}"}}'), (3, '{"{{1,2},{3,4}}"}'), (4, null), (5, '{{NULL},{NULL}}');
    create domain stamps as timestamptz[]; create table s (x stamps[]);
    create table n (x ints[]); insert into n values ('{NULL}'), ('{NULL}');
    create type mood as enum ('ok', 'sad'); create domain moods as mood[]; create table m (x moods[]); insert into m values ('{"{ok,sad}"}')`;
  const own = await postgresDatabase("reylo_execute_domain_arrays", setup);
  const pg = driver("pg");
  const client = new pg.Client(own.url);
  await client.connect();
  const { PGlite } = driver("@electric-sql/pglite");
  const lite = new PGlite();
  await lite.exec(setup);
  try {
    const select = await builtModule(own.url, "domain_arrays", "select x from d where id = :id\n");
    const insert = await builtModule(own.url, "insert_domain_arrays", "insert into d (id, x) values (:id, :x) returning x\n");
    const stamps = await builtModule(own.url, "insert_stamps", "insert into s values (:x)\n");
    // array_agg over the arrays' rows: one more dimension, which the type does not show.
    const gathered = await builtModule(own.url, "gathered_domain_arrays", "select array_agg(x) as xs from n\n");
    // A query defined by hand reads the type from the catalog first, which a module on the same client then shares.
    const byHand = defineQuery({ dialect: "postgres", sql: "select x from d where id = 1", params: [], cardinality: "many" });
    // The catalog reads a domain over an enum's array as text, which the module's kind outranks.
    const moodsByHand = defineQuery({ dialect: "postgres", sql: "select x from m", params: [], cardinality: "many" });
    const moods = await builtModule(own.url, "domain_enum_arrays", "select x from m\n");
    // Of two columns of one name, the row holds the last one's value, which only its own kind decodes.
    const twice = await builtModule(own.url, "domain_arrays_twice", "select x as item, 'hello'::text as item from d where id = 1\n");
    // PGlite parses an array of a type it learned by refreshArrayTypes() itself on a statement's first run in a transaction, where Reylo names no parsers.
    const cold = [await builtModule(own.url, "domain_arrays_cold", "select x from d where id = :id and true\n"), await builtModule(own.url, "domain_arrays_cold_nulls", "select x from d where id = :id and 1 = 1\n")];
    await lite.refreshArrayTypes();
    await lite.transaction(async (tx: never) => {
      for (const [q, id] of [[cold[0], 2], [cold[1], 5]] as const) await assert.rejects(async () => q.run(tx, { id }), /Column "x" holds an array of 2 dimensions, and its type has one/, `PGlite, a transaction's first run, row ${id}`);
      assert.deepEqual({ ...(await cold[0].run(tx, { id: 1 })) }, { x: [[1, 2], null, []] }, "PGlite, a transaction's next run");
    });
    for (const [name, c] of [["pg", client], ["postgres.js", own.sql], ["PGlite", lite]] as const) {
      assert.deepEqual(plain((await byHand.run(c)) as object[]), [{ x: [[1, 2], null, []] }], `${name}, by hand`);
      await moodsByHand.run(c);
      assert.deepEqual(plain(await moods.run(c)), [{ x: [["ok", "sad"]] }], `${name}, a domain over an enum's array`);
      assert.deepEqual({ ...(await twice.run(c)) }, { item: "hello" }, `${name}, two columns of one name`);
      assert.deepEqual({ ...(await select.run(c, { id: 1 })) }, { x: [[1, 2], null, []] }, name);
      assert.deepEqual({ ...(await select.run(c, { id: 4 })) }, { x: null }, name);
      for (const id of [2, 3, 5]) await assert.rejects(async () => select.run(c, { id }), /Column "x" holds an array of 2 dimensions, and its type has one/, `${name}, row ${id}`);
      await assert.rejects(async () => gathered.run(c), /Column "xs" holds an array of 2 dimensions, and its type has one/, name);
      await assert.rejects(async () => stamps.run(c, { x: [["2026-10-12 19:06:48"]] }), /Parameter "x" is a timestamptz, an instant, so a string for it names its zone/, name);
      const id = { pg: 6, "postgres.js": 7, PGlite: 8 }[name];
      assert.deepEqual({ ...(await insert.run(c, { id, x: [[7, 8], [], [9]] })) }, { x: [[7, 8], [], [9]] }, name);
    }
  } finally {
    await client.end();
    await lite.close();
    await own.drop();
  }
});

test("postgres: an array a row value's field holds is held to one dimension on pg, postgres.js and PGlite, as an array column is, and nests under allow_nested_arrays", { skip: pgLive }, async () => {
  const setup = "create type pair as (a int4, b int4[]); create type outer_pair as (inner_pair pair); create domain pairs as pair[]";
  const own = await postgresDatabase("reylo_execute_row_fields", setup);
  const pg = driver("pg");
  const client = new pg.Client(own.url);
  await client.connect();
  const { PGlite } = driver("@electric-sql/pglite");
  const lite = new PGlite();
  await lite.exec(setup);
  const int4 = { ...pgType("int4"), label: "int4" } as EngineType;
  const pair = record([field("a", int4), field("b", array(int4, true, "_int4"))], "public.pair");
  const outer = record([field("inner_pair", pair)], "public.outer_pair");
  // `pairs[]`, its domain written as its base, `_pair`, as the loader writes it.
  const pairs = array(array(pair, true, "_pair"), true, "public._pairs");
  const read = (sql: string, type: EngineType, nestedArrays = false) => defineQuery({ dialect: "postgres", sql: `select ${sql} as v`, params: [], cardinality: "one", columns: [["v", columnKind(type, "postgres")]], nestedArrays });
  try {
    for (const [name, c] of [["pg", client], ["postgres.js", own.sql], ["PGlite", lite]] as const) {
      assert.deepEqual({ ...((await read("row(1, '{1,2}')::pair", pair).run(c as never)) as object) }, { v: { a: 1, b: [1, 2] } }, name);
      await assert.rejects(async () => read("row(1, '{{1,2}}')::pair", pair).run(c as never), /Column "v" holds, in its row value's field "b", an array of 2 dimensions, and its type has one/, name);
      await assert.rejects(async () => read("array[null, row(1, '{{1}}')::pair]", array(pair, true, "public._pair")).run(c as never), /Column "v" holds, in its row value's field "b", an array of 2 dimensions/, name);
      await assert.rejects(async () => read("row(row(1, '{{{1}}}')::pair)::outer_pair", outer).run(c as never), /Column "v" holds, in its row value's field "inner_pair\.b", an array of 3 dimensions/, name);
      // An array of a domain over an array of rows holds each row's fields to their kinds too.
      await assert.rejects(async () => read("array[array[row(1, '{{1,2}}')::pair]::pairs]", pairs).run(c as never), /Column "v" holds, in its row value's field "b", an array of 2 dimensions/, name);
      assert.deepEqual({ ...((await read("row(1, '{{1,2}}')::pair", pair, true).run(c as never)) as object) }, { v: { a: 1, b: [[1, 2]] } }, `${name}, nesting`);
    }
  } finally {
    await client.end();
    await lite.close();
    await own.drop();
  }
});

test("postgres: a jsonb[] has one dimension on pg, postgres.js and PGlite, under allow_nested_arrays too, and what it returns goes back in unchanged", { skip: pgLive }, async () => {
  const own = await postgresDatabase("reylo_execute_jsonb_arrays", "create table t (id int4 primary key, docs jsonb[]); create domain doc_list as jsonb[]; insert into t values (1, '{\"[1,2]\",\"[3,4]\"}'), (2, '{{1,2},{3,4}}')");
  const pg = driver("pg");
  const client = new pg.Client(own.url);
  await client.connect();
  const { PGlite } = driver("@electric-sql/pglite");
  const lite = new PGlite();
  await lite.exec("create table t (id int4 primary key, docs jsonb[]); create domain doc_list as jsonb[]; insert into t values (1, '{\"[1,2]\",\"[3,4]\"}'), (2, '{{1,2},{3,4}}')");
  const docs = array({ kind: "json", label: "jsonb" } as EngineType, true, "_jsonb");
  try {
    for (const nestedArrays of [false, true]) {
      const read = defineQuery({ dialect: "postgres", sql: "select docs from t where id = $1", params: ["id"], cardinality: "one", inputs: { id: { type: pgType("int4") } }, columns: [["docs", "json[]"]], nestedArrays });
      const write = defineQuery({ dialect: "postgres", sql: "update t set docs = $2 where id = $1 returning docs::text as text", params: ["id", "docs"], cardinality: "one", inputs: { id: { type: pgType("int4") }, docs: { type: docs } }, columns: [["text", "text"]], nestedArrays });
      for (const [name, c] of [["pg", client], ["postgres.js", own.sql], ["PGlite", lite]] as const) {
        const one = (await read.run(c as never, { id: 1 })) as { docs: unknown };
        assert.deepEqual(one.docs, [[1, 2], [3, 4]], name);
        assert.deepEqual({ ...((await write.run(c as never, { id: 1, docs: one.docs })) as object) }, { text: '{"[1, 2]","[3, 4]"}' }, `${name}, written back`);
        await assert.rejects(async () => read.run(c as never, { id: 2 }), /Column "docs" holds an array of 2 dimensions, and its type has one/, `${name}, nestedArrays ${nestedArrays}`);
        // An array of a domain over jsonb[] holds each whole array to one dimension too.
        const lists = defineQuery({ dialect: "postgres", sql: "select array['{{1,2},{3,4}}'::doc_list] as docs", params: [], cardinality: "one", columns: [["docs", "{json[]}[]"]], nestedArrays });
        await assert.rejects(async () => lists.run(c as never), /Column "docs" holds an array of 2 dimensions, and its type has one/, `${name}, a domain's, nestedArrays ${nestedArrays}`);
      }
    }
    // PGlite parses an array of a type it learned by refreshArrayTypes() itself on a statement's first run in a transaction, where Reylo names no parser: the same as on later runs.
    await lite.exec(`create domain review_doc as jsonb; create table r (id int4, docs review_doc[]); insert into r values (1, '{{1,2},{3,4}}'), (2, '{"1","\\"false\\""}')`);
    await lite.refreshArrayTypes();
    for (const run of ["first", "later"]) {
      await lite.transaction(async (tx: never) => {
        for (const id of [1, 2]) {
          const q = defineQuery({ dialect: "postgres", sql: `select docs from r where id = ${id} and ${run === "first" ? "true" : "1 = 1"}`, params: [], cardinality: "one", columns: [["docs", "json[]"]] });
          if (run === "later") await q.run(tx).catch(() => {});
          if (id === 1) await assert.rejects(async () => q.run(tx), /Column "docs" holds an array of 2 dimensions, and its type has one/, `PGlite, a transaction's ${run} run`);
          else assert.deepEqual({ ...((await q.run(tx)) as object) }, { docs: [1, "false"] }, `PGlite, a transaction's ${run} run`);
        }
      });
    }
    // A statement warmed on one result whose same text then reads a built-in jsonb[], as another search_path makes it, is read by PGlite's own parser, which decodes each value.
    await lite.exec(`create schema other; create table other.r (id int4, docs jsonb[]); insert into other.r values (3, '{"[1,2]"}'), (4, '{{1,2},{3,4}}')`);
    const moved = defineQuery({ dialect: "postgres", sql: "select docs from r where id in (2, 3)", params: [], cardinality: "one", columns: [["docs", "json[]"]] });
    await lite.transaction(async (tx: never) => {
      assert.deepEqual({ ...((await moved.run(tx)) as object) }, { docs: [1, "false"] }, "PGlite, warmed on the domain's array");
      await (tx as { exec(sql: string): Promise<unknown> }).exec("set local search_path = other");
      assert.deepEqual({ ...((await moved.run(tx)) as object) }, { docs: [[1, 2]] }, "PGlite, then a built-in jsonb[]");
    });
    const deeper = defineQuery({ dialect: "postgres", sql: "select docs from r where id in (2, 4)", params: [], cardinality: "one", columns: [["docs", "json[]"]] });
    await lite.transaction(async (tx: never) => {
      await deeper.run(tx);
      await (tx as { exec(sql: string): Promise<unknown> }).exec("set local search_path = other");
      await assert.rejects(async () => deeper.run(tx), /Column "docs" holds an array of 2 dimensions, and its type has one/, "PGlite, then a built-in jsonb[] of 2 dimensions");
    });
  } finally {
    await client.end();
    await lite.close();
    await own.drop();
  }
});

test("postgres: under allow_nested_arrays, an array of every element whose value is an array or an object comes back and goes back in at depths 1 to 3 on pg, postgres.js and PGlite", { skip: pgLive }, async () => {
  const own = await postgresDatabase("reylo_execute_nested_arrays");
  const pg = driver("pg");
  const client = new pg.Client(own.url);
  await client.connect();
  const { PGlite } = driver("@electric-sql/pglite");
  const lite = new PGlite();
  // Each element type and its value's text, beside types whose value is no array.
  const elements: [string, string, string?][] = [
    ["lseg", "[(0,0),(1,1)]"], ["polygon", "((0,0),(1,1),(1,0))"], ["int4multirange", "{[1,3),[5,7)}"], ["int4multirange", "{}"], ["box", "(1,1),(0,0)"], ["point", "(1,2)"],
    ["circle", "<(0,0),1>"], ["path", "[(0,0),(1,1)]"], ["line", "{1,2,3}"], ["int4range", "[1,3)"], ["int4", "7"], ["bytea", "\\x0102"], ["bit", "101", "bit(3)"],
  ];
  try {
    for (const [name, text, cast = name] of elements) {
      const type = array({ ...pgType(name), label: name } as EngineType, false, `_${name}`);
      const delim = name === "box" ? ";" : ",";
      const kind = columnKind(type, "postgres");
      for (const depth of [1, 2, 3]) {
        let literal = `"${text.replace(/["\\]/g, "\\$&")}"`;
        for (let d = 0; d < depth; d++) literal = `{${literal}${delim}${literal}}`;
        const value = `'${literal.replace(/'/g, "''")}'::${cast}[]`;
        const read = defineQuery({ dialect: "postgres", sql: `select ${value} as a`, params: [], cardinality: "one", columns: [delim === "," ? ["a", kind] : ["a", kind, delim]], nestedArrays: true });
        const back = defineQuery({ dialect: "postgres", sql: `select ($1::${cast}[])::text as a, (${value})::text as b`, params: ["p"], cardinality: "one", inputs: { p: { type, ...(delim === "," ? {} : { delimiter: delim }) } }, nestedArrays: true });
        for (const [driverName, c] of [["pg", client], ["postgres.js", own.sql], ["PGlite", lite]] as const) {
          const { a } = (await read.run(c as never)) as { a: unknown };
          const { a: written, b: want } = (await back.run(c as never, { p: a })) as { a: string; b: string };
          assert.equal(written, want, `${name} at depth ${depth} on ${driverName}`);
        }
      }
    }
  } finally {
    await client.end();
    await lite.close();
    await own.drop();
  }
});

test("mysql: PlanetScale's execute() → { rows }", async () => {
  const conn = { execute: async () => ({ rows: [row], statement: "select", headers: ["id"], insertId: "0" }) };
  assert.deepEqual(await execute(conn, my, { id: 1, name: "ada" }), [row]);
});

test("mysql: mariadb 3 runs through its execute(), which binds each value, and query() where the server refuses prepared statements or the driver has no execute(); a write's OK packet gives no rows", async () => {
  const calls: string[] = [];
  const answers: unknown[] = [Object.assign([row], { meta: [] }), { affectedRows: 1, insertId: 7n, warningStatus: 0 }];
  const conn = {
    query: async () => (calls.push("query"), [row]),
    batch: async () => (calls.push("batch"), {}),
    execute: async () => (calls.push("execute"), answers.shift()),
  };
  assert.deepEqual([...((await execute(conn, my, { id: 1, name: "ada" })) as unknown[])], [row]);
  assert.deepEqual(await execute(conn, my, { id: 1, name: "ada" }), []);
  assert.deepEqual(calls, ["execute", "execute"]);
  // Refused once, a connection takes query() from then on.
  calls.length = 0;
  const refusal = Object.assign(new Error("Hyperdrive does not currently support MySQL COM_STMT_PREPARE messages"), { code: "ER_UNKNOWN_COM_ERROR" });
  const refusing = { ...conn, execute: async () => (calls.push("execute"), Promise.reject(refusal)) };
  await execute(refusing, my, { id: 1, name: "ada" });
  await execute(refusing, my, { id: 1, name: "ada" });
  assert.deepEqual(calls, ["execute", "query", "query"]);
  // mariadb 2 has no execute().
  calls.length = 0;
  const { execute: _, ...older } = conn;
  await execute(older, my, { id: 1, name: "ada" });
  assert.deepEqual(calls, ["query"]);
});

test("mysql: mariadb's execute(), which throws inside the driver on a BigInt below -2^63, gets one as its digits, as mysql2 sends it", async () => {
  const given: unknown[][] = [];
  const mariadb = { batch: async () => ({}), query: async () => [], execute: async (_options: unknown, values: unknown[]) => (given.push(values), []) };
  const q: QueryModule<"mysql"> = { dialect: "mysql", sql: "select :n as n", params: ["n"] };
  for (const n of [-(2n ** 63n) - 1n, -(2n ** 63n), 2n ** 64n]) await execute(mariadb as never, q, { n });
  assert.deepEqual(given, [["-9223372036854775809"], [-(2n ** 63n)], [2n ** 64n]]);
  // query() writes it as a number, as it did.
  const written: unknown[][] = [];
  const older = { batch: async () => ({}), query: async (_options: unknown, values: unknown[]) => (written.push(values), []) };
  await execute(older as never, q, { n: -(2n ** 63n) - 1n });
  assert.deepEqual(written, [[-(2n ** 63n) - 1n]]);
});

test("mysql: runs on one mariadb connection keep their order through the first refusal of a prepared statement, and a statement that reads the session's diagnostics takes query()", async () => {
  const refusal = Object.assign(new Error("Hyperdrive does not currently support MySQL COM_STMT_PREPARE messages"), { errno: 1047 });
  const order: unknown[] = [];
  const refusing = { batch: async () => ({}), execute: () => new Promise((_, reject) => setImmediate(() => reject(refusal))), query: async (_options: unknown, values: unknown[]) => (order.push(values[0]), []) };
  const q: QueryModule<"mysql"> = { dialect: "mysql", sql: "select :n as n", params: ["n"] };
  await Promise.all([1, 2, 3].map((n) => execute(refusing as never, q, { n })));
  assert.deepEqual(order, [1, 2, 3]);
  // A statement that reads the session's diagnostics goes to query(), since preparing it would clear them; any other error of execute() is the driver's own, and is never run again.
  const calls: string[] = [];
  const signalled = Object.assign(new Error("This command is not supported in the prepared statement protocol yet"), { errno: 1295 });
  const conn = {
    batch: async () => ({}),
    execute: async (options: { sql: string }) => (calls.push(`execute ${options.sql}`), options.sql.startsWith("call") ? Promise.reject(signalled) : []),
    query: async (options: { sql: string }) => (calls.push(`query ${options.sql}`), []),
  };
  await execute(conn as never, { dialect: "mysql", sql: "-- after the insert\nshow count(*) warnings", params: [] }, {});
  await assert.rejects(execute(conn as never, { dialect: "mysql", sql: "call writes_then_signals()", params: [] }, {}) as Promise<unknown>, (e) => e === signalled);
  await execute(conn as never, q, { n: 1 });
  assert.deepEqual(calls, ["query -- after the insert\nshow count(*) warnings", "execute call writes_then_signals()", "execute select ? as n"]);
});

test("mysql: through mariadb's execute(), a row of objects keeps its value of a name as the last column of that name gave it, whatever an earlier column of that name was", async () => {
  const meta = [
    { name: () => "v", type: "TIME", scale: 0 },
    { name: () => "v", type: "VAR_STRING", scale: 0 },
  ];
  const conn = { batch: async () => ({}), query: async () => [], execute: async () => Object.assign([{ v: "literal.with.dot" }], { meta }) };
  assert.deepEqual(plain((await execute(conn as never, { dialect: "mysql", sql: "select t as v, s as v from t", params: [] }, {})) as object[]), [{ v: "literal.with.dot" }]);
});

test("mysql: only the server's own refusal of a prepared statement sends mariadb to query(), not a message that quotes a value", async () => {
  const calls: string[] = [];
  const duplicate = Object.assign(new Error("(conn:5, no: 1062, SQLState: 23000) Duplicate entry 'COM_STMT_PREPARE' for key 'users.name'\nsql: insert into users (name) values (?)"), { sqlMessage: "Duplicate entry 'COM_STMT_PREPARE' for key 'users.name'", errno: 1062 });
  const conn = { batch: async () => ({}), query: async () => (calls.push("query"), []), execute: async () => (calls.push("execute"), Promise.reject(duplicate)) };
  const ins: QueryModule<"mysql"> = { dialect: "mysql", sql: "insert into users (name) values (:name)", params: ["name"] };
  await assert.rejects(execute(conn as never, ins, { name: "COM_STMT_PREPARE" }) as Promise<unknown>, (e) => e === duplicate);
  await assert.rejects(execute(conn as never, ins, { name: "COM_STMT_PREPARE" }) as Promise<unknown>, (e) => e === duplicate);
  assert.deepEqual(calls, ["execute", "execute"]);
});

test("mysql: mariadb's execute() gets a Date of another realm as one of this realm's and a boxed string as its string, which mariadb 3.5 would bind as quoted JSON", async () => {
  const given: unknown[][] = [];
  const conn = { batch: async () => ({}), query: async () => [], execute: async (_options: unknown, values: unknown[]) => (given.push(values), []) };
  const q: QueryModule<"mysql"> = { dialect: "mysql", sql: "select :a, :b", params: ["a", "b"] };
  await execute(conn as never, q, { a: runInNewContext("new Date(0)"), b: new String("hello") });
  assert.ok(given[0]![0] instanceof Date);
  assert.equal((given[0]![0] as Date).getTime(), 0);
  assert.equal(given[0]![1], "hello");
});

test("mysql: through mariadb's execute(), a TIME, a DATETIME and a TIMESTAMP come back with their column's fraction digits, and one of more than six as the driver gives it", async () => {
  const meta = [
    { name: () => "t", type: "TIME", scale: 2 },
    { name: () => "z", type: "TIME", scale: 6 },
    { name: () => "d", type: "DATETIME", scale: 3 },
    { name: () => "s", type: "TIMESTAMP", scale: 6 },
    { name: () => "x", type: "TIME", scale: 31 },
  ];
  const conn = { batch: async () => ({}), query: async () => [], execute: async () => Object.assign([{ t: "-00:00:01.500000", z: "00:00:00", d: "2024-01-01 09:31:00", s: "2024-01-01 09:31:00.5", x: "12:00:01.500000" }], { meta }) };
  const q: QueryModule<"mysql"> = { dialect: "mysql", sql: "select * from t", params: [] };
  assert.deepEqual(plain((await execute(conn as never, q, {})) as object[]), [{ t: "-00:00:01.50", z: "00:00:00.000000", d: "2024-01-01T09:31:00.000", s: "2024-01-01T09:31:00.500000", x: "12:00:01.500000" }]);
});

test("mysql: mariadb's execute() runs a statement on an app's pool made with namedPlaceholders, and keeps the order runs were called in on one connection, one prepared already or not", { skip: mariadbLive }, async () => {
  const own = await mysqlDatabase("reylo_execute_mariadb_prepared", "create table t (id int primary key, s varchar(80))");
  const u = new URL(MYSQL!);
  const connection = { host: u.hostname, port: Number(u.port), user: decodeURIComponent(u.username) || "root", password: decodeURIComponent(u.password), database: new URL(own.url).pathname.slice(1) };
  const ins: QueryModule<"mysql"> = { dialect: "mysql", sql: "insert into t (id, s) values (:id, :s)", params: ["id", "s"] };
  const all: QueryModule<"mysql"> = { dialect: "mysql", sql: "select s from t order by id", params: [] };
  try {
    const pool = driver("mariadb").createPool({ ...connection, connectionLimit: 1, namedPlaceholders: true });
    try {
      await execute(pool, ins, { id: 1, s: "ada" });
      assert.deepEqual(plain((await execute(pool, all, {})) as object[]), [{ s: "ada" }]);
      // SHOW COUNT(*) WARNINGS reads the warnings of the statement before it, which preparing it would clear.
      const conn = await pool.getConnection();
      try {
        for (const sql of ["show count(*) warnings", "show /* inspect */ count(*)warnings", "select @@session.warning_count"]) {
          await conn.query("select cast('x' as signed)");
          assert.deepEqual(plain((await execute(conn, { dialect: "mysql", sql, params: [] }, {})) as object[]).map((row) => Object.values(row).map((v) => BigInt(v as bigint))), [[1n]], sql);
        }
        // Without values the text goes as it is, with no scan for placeholders that reads its strings as another sql_mode would.
        await conn.query("set session sql_mode = 'NO_BACKSLASH_ESCAPES'");
        assert.deepEqual(plain((await execute(conn, { dialect: "mysql", sql: "select 'warnings\\' as label, 'why?' as marker", params: [], text: "select 'warnings\\' as label, 'why?' as marker", order: [] }, {})) as object[]), [{ label: "warnings\\", marker: "why?" }]);
        await conn.query("set session sql_mode = default");
      } finally {
        await conn.release();
      }
    } finally {
      await pool.end();
    }
    // The select is prepared already, the insert not: the driver would send the select's EXECUTE first.
    const conn = await driver("mariadb").createConnection(connection);
    try {
      await execute(conn, all, {});
      const wrote = execute(conn, ins, { id: 2, s: "grace" });
      const read = execute(conn, all, {});
      await wrote;
      assert.deepEqual(plain((await read) as object[]), [{ s: "ada" }, { s: "grace" }]);
    } finally {
      await conn.end();
    }
  } finally {
    await own.drop();
  }
});

test("mysql: mariadb's callback API answers through the callback, and its errors reject", async () => {
  const failure = Object.assign(new Error("Duplicate entry 'a' for key 'email'"), { code: "ER_DUP_ENTRY" });
  const conn = {
    batch: () => ({}),
    // The callback query() returns a command object, not a promise.
    query: (options: { sql: string }, values: unknown[], done: (e: Error | null, rows?: unknown) => void) => (setImmediate(() => (options.sql.startsWith("insert") ? done(failure) : done(null, [{ values }]))), { on() {} }),
  };
  assert.deepEqual(await execute(conn as never, my, { id: 1, name: "ada" }), [{ values: [1, "ada", 1] }]);
  await assert.rejects(() => execute(conn as never, { dialect: "mysql", sql: "insert into t values (:a)", params: ["a"] }, { a: 1 }) as Promise<unknown>, (e) => e === failure);
});

// A plain Uint8Array (TextEncoder's, getRandomValues') and a view into a larger buffer, neither a Buffer.
const binary = () => ({ plain: Uint8Array.of(1, 2, 255), view: new Uint8Array([9, 1, 2, 255, 9]).subarray(1, 4) });
const bin: QueryModule<"mysql"> = { dialect: "mysql", sql: "select hex(:plain), hex(:view), hex(:buf), :n", params: ["plain", "view", "buf", "n"] };

test("mysql: mariadb, which writes a value that is not a Buffer as JSON, gets a binary value as a Buffer over the same memory", async () => {
  const { plain, view } = binary();
  const buf = Buffer.from([1, 2, 255]);
  for (const api of ["promise", "callback"]) {
    const seen: unknown[][] = [];
    const conn =
      api === "promise"
        ? { batch: async () => ({}), query: async (_: string, values: unknown[]) => (seen.push(values), []) }
        : { batch: () => ({}), query: (_: string, values: unknown[], done: (e: Error | null, rows?: unknown) => void) => (seen.push(values), setImmediate(() => done(null, [])), { on() {} }) };
    await execute(conn as never, bin, { plain, view, buf, n: 1 });
    const [a, b, c, n] = seen[0]!;
    assert.ok(Buffer.isBuffer(a) && Buffer.isBuffer(b), api);
    assert.deepEqual([...(a as Buffer)], [1, 2, 255]);
    assert.deepEqual([...(b as Buffer)], [1, 2, 255]);
    // Views, not copies: the same memory at the same offset.
    assert.ok((a as Buffer).buffer === plain.buffer && (b as Buffer).buffer === view.buffer && (b as Buffer).byteOffset === 1);
    assert.equal(c, buf);
    assert.equal(n, 1);
  }
});

test("mysql: a DOUBLE or FLOAT of -0, and one of a type its value decides between that may be a DOUBLE, goes to mariadb and PlanetScale, which write a number into the statement and -0 as 0, written in at each of its places as the float (-0e0), the rest left to the driver; mysql2 gets the number, which it binds as a DOUBLE", async () => {
  // A query defined by hand may name a parameter twice, which a build refuses; the first place types it.
  const text = "update r set d = ?, f = ?, i = ? + ?, payload = json_array(?)";
  const q: QueryModule<"mysql"> = { dialect: "mysql", sql: "update r set d = :d, f = :f, i = :i + :u, payload = json_array(:d)", params: ["d", "f", "i", "u"], text, order: ["d", "f", "i", "u", "d"], marks: [[17, 18], [24, 25], [31, 32], [35, 36], [59, 60]], inputs: { d: { type: myType("double") }, f: { type: myType("float") }, i: { type: myType("int") }, u: { type: oneOf(myType("bigint"), myType("double")) } } };
  const seen: unknown[][] = [];
  const mariadb = { batch: async () => ({}), query: async (options: { sql: string }, values: unknown[]) => (options.sql === SESSION_READ ? [["", "utf8mb4"]] : (seen.push([options.sql, values]), [])) };
  const planetscale = { execute: async (sql: string, values: unknown[] | null) => (seen.push([sql, values]), { rows: [] }) };
  const mysql2 = { query: async () => [[], []], execute: async (options: { sql: string }, values: unknown[]) => (seen.push([options.sql, values]), [[], []]) };
  for (const client of [mariadb, planetscale, mysql2]) await execute(client as never, q, { d: -0, f: -0, i: -0, u: -0 });
  const written = "update r set d = (-0e0), f = (-0e0), i = ? + (-0e0), payload = json_array((-0e0))";
  assert.deepEqual(seen, [[written, [-0]], [written, [-0]], [text, [-0, -0, -0, -0, -0]]]);
  // A -0 alone leaves no value for the driver to write.
  const alone: QueryModule<"mysql"> = { dialect: "mysql", sql: "select coalesce(:d, d) as x from r", params: ["d"], text: "select coalesce(?, d) as x from r", order: ["d"], marks: [[16, 17]], inputs: { d: { type: myType("double") } } };
  seen.length = 0;
  for (const client of [mariadb, planetscale]) await execute(client as never, alone, { d: -0 });
  assert.deepEqual(seen, [["select coalesce((-0e0), d) as x from r", undefined], ["select coalesce((-0e0), d) as x from r", null]]);
  // After a minus, the parentheses keep `--`, which mariadb 2 reads as a comment, out of the text.
  const minus: QueryModule<"mysql"> = { dialect: "mysql", sql: "select 1-:d as a, :e as b", params: ["d", "e"], text: "select 1-? as a, ? as b", order: ["d", "e"], marks: [[9, 10], [17, 18]], inputs: { d: { type: myType("double") }, e: { type: myType("double") } } };
  seen.length = 0;
  await execute(mariadb as never, minus, { d: -0, e: 1 });
  assert.deepEqual(seen, [["select 1-(-0e0) as a, ? as b", [1]]]);
  // Without inputs, as defined by hand, every value goes as it is. Without marks, or with the
  // sql_mode its build read its strings under, a float's -0 has no place to be written in, and the
  // driver would write it as 0, so it is refused.
  const { inputs: _, ...untyped } = q;
  const { marks: __, ...unmarked } = q;
  seen.length = 0;
  await execute(mariadb as never, untyped, { d: -0, f: -0, i: -0, u: -0 });
  assert.deepEqual(seen, [[text, [-0, -0, -0, -0, -0]]]);
  for (const query of [unmarked, { ...q, sqlMode: { backslashEscapes: true, ansiQuotes: false } }]) {
    for (const [client, name] of [[mariadb, "mariadb"], [planetscale, "PlanetScale"]] as const) {
      await assert.rejects(Promise.resolve().then(() => execute(client as never, query, { d: -0, f: 1, i: 0, u: 1 })), new RegExp(`^TypeError: Parameter "d" is -0, which ${name} writes into the statement as 0`));
    }
    await execute(mariadb as never, query, { d: 1, f: 1, i: -0, u: 1 });
  }
  assert.deepEqual(seen.slice(1), Array(2).fill([text, [1, 1, -0, 1, 1]]));
  seen.length = 0;
  for (const client of [mariadb, planetscale]) await execute(client as never, q, { d: 1.5, f: 0, i: 0, u: 2 });
  assert.deepEqual(seen, Array(2).fill([text, [1.5, 0, 0, 2, 1.5]]));
});

test("mysql: a DOUBLE of -0 is stored as -0 through mariadb as through mysql2, at each of its places, each keeping the type it has there", { skip: mariadbLive }, async () => {
  const own = await mysqlDatabase("reylo_execute_signed_zero", "create table readings (id int primary key, d double, payload json); insert into readings values (1, 7, '[]')");
  const u = new URL(MYSQL!);
  const connection = { host: u.hostname, port: Number(u.port), user: decodeURIComponent(u.username) || "root", password: decodeURIComponent(u.password), database: new URL(own.url).pathname.slice(1), connectionLimit: 1 };
  const twice: QueryModule<"mysql"> = { dialect: "mysql", ...handWritten("update readings set d = :d, payload = json_array(:d)", "mysql"), inputs: { d: { type: myType("double") } } };
  try {
    const coalesced = await builtModule(own.url, "coalesced", "select coalesce(:d, d) as x from readings\n");
    for (const open of [() => driver("mysql2/promise").createPool(connection), () => driver("mariadb").createPool(connection)]) {
      const client = open();
      try {
        await own.db.query("update readings set d = 7, payload = '[]'");
        await execute(client, twice, { d: -0 });
        assert.deepEqual(await own.rows("select cast(d as char) as d, cast(payload as char) as payload from readings"), [{ d: "-0", payload: "[-0.0]" }]);
        const [{ x }] = await coalesced.run(client, { d: -0 });
        assert.ok(Object.is(x, -0), `coalesce(:d, d) returned ${typeof x} ${String(x)}`);
      } finally {
        await client.end();
      }
    }
  } finally {
    await own.drop();
  }
});

test("postgres: Neon's neon() before 0.10, which sends a Buffer as JSON, gets a binary value in Postgres's hex form", async () => {
  const { plain, view } = binary();
  const seen: unknown[][] = [];
  const sql = neonSql((_: string, values?: unknown[]) => (seen.push(values!), Promise.resolve([])));
  const q: QueryModule<"postgres"> = { dialect: "postgres", sql: "select :plain::bytea, :view::bytea, :buf::bytea, :empty::bytea, :n", params: ["plain", "view", "buf", "empty", "n"] };
  await execute(sql, q, { plain, view, buf: Buffer.from([0, 16, 171]), empty: new Uint8Array(0), n: 1 });
  assert.deepEqual(seen[0], ["\\x0102ff", "\\x0102ff", "\\x0010ab", "\\x", 1]);
});

test("postgres: PGlite, which picks a parameter's serializer by the oid the server describes, gets binary data whose toString() is bytea's hex text, so a domain over bytea stores the bytes and keeps its own operators", { skip: !existsSync(join(DRIVERS, "@electric-sql", "pglite")) && "lab/drivers is not installed" }, async () => {
  const { PGlite } = driver("@electric-sql/pglite");
  const lite = new PGlite();
  await lite.exec(`create domain blob as bytea; create domain small_blob as blob check (length(value) < 8);
    create table b (id int primary key, v blob, s small_blob, raw bytea);
    create function hex_of(x blob) returns text language sql as 'select encode(x, ''hex'')';
    create function pick(anyelement, anyelement) returns anyelement language sql as 'select coalesce($1, $2)';
    create domain digest as bytea;
    create function same_prefix(digest, digest) returns boolean language sql immutable as 'select substring($1 from 1 for 2) = substring($2 from 1 for 2)';
    create operator = (leftarg = digest, rightarg = digest, function = same_prefix);
    create table d (x digest); insert into d values ('\\xdead0000'), ('\\xbeef');
    create domain mapped as bytea; create domain hexed as bytea; create table m (x mapped, y hexed)`);
  // 00 and 5c, which the domain refused as text, between bytes that are no UTF-8.
  const bytes = new Uint8Array([0xde, 0xad, 0x00, 0x5c, 0xbe, 0xef]);
  const hex = "dead005cbeef";
  const by = { type: pgType("bytea") };
  const insert: QueryModule<"postgres"> = { dialect: "postgres", sql: "insert into b (id, v, s, raw) values (:id::int, :v, :s, :raw)", params: ["id", "v", "s", "raw"], inputs: { v: by, s: by, raw: by } };
  const stored = async (id: number) => (await lite.query("select encode(v, 'hex') as v, encode(s, 'hex') as s, encode(raw, 'hex') as raw from b where id = $1", [id])).rows[0];
  try {
    await execute(lite, insert, { id: 1, v: bytes, s: bytes, raw: bytes });
    assert.deepEqual(await stored(1), { v: hex, s: hex, raw: hex }, "a Uint8Array");
    await lite.transaction((tx: unknown) => execute(tx as never, insert, { id: 2, v: Buffer.from(bytes), s: null, raw: Buffer.from(bytes) }));
    assert.deepEqual(await stored(2), { v: hex, s: null, raw: hex }, "a Buffer beside a null, in a transaction");
    // A row read back goes in again as it came out.
    const [row] = (await execute(lite, { dialect: "postgres", sql: "select v, s, raw from b where id = :id", params: ["id"] }, { id: 1 })) as Record<string, Uint8Array>[];
    await execute(lite, insert, { id: 3, ...row! });
    assert.deepEqual(await stored(3), { v: hex, s: hex, raw: hex }, "the row read back");
    await assert.rejects(async () => execute(lite, insert, { id: 4, v: bytes, s: new Uint8Array(8), raw: bytes }), /violates check constraint "small_blob_check"/);
    const one = async (sql: string, params: Record<string, unknown>) => ((await execute(lite, { dialect: "postgres", sql, params: Object.keys(params), inputs: Object.fromEntries(Object.keys(params).map((k) => [k, by])) }, params)) as Record<string, unknown>[])[0];
    assert.deepEqual(await one("select encode((:p::small_blob)::bytea, 'hex') as h", { p: bytes }), { h: hex }, "a cast");
    assert.deepEqual(await one("select hex_of(:p) as h", { p: bytes }), { h: hex }, "a function's argument");
    assert.deepEqual(await one("select count(*)::int as n from b where v = :p", { p: bytes }), { n: 3 }, "a comparison");
    // The parameter's type stays the server's to infer, as on every other driver: the domain's.
    assert.deepEqual(await one("select encode(pick(v, :p), 'hex') as h from b where id = 1", { p: new Uint8Array([1]) }), { h: hex }, "an anyelement function, given the domain twice");
    assert.deepEqual(await one("select count(*)::int as n from d where x = :p", { p: new Uint8Array([0xde, 0xad, 0x11]) }), { n: 1 }, "the domain's own operator");
    // A domain the app gave bytea's serializer still gets the bytes through it.
    const oid = async (name: string) => (await lite.query(`select '${name}'::regtype::oid as oid`)).rows[0].oid;
    lite.serializers[await oid("mapped")] = lite.serializers[17];
    // A serializer of the app's own that writes a Buffer with toString("hex").
    lite.serializers[await oid("hexed")] = (b: Buffer) => `\\x${b.toString("hex")}`;
    await execute(lite, { dialect: "postgres", sql: "insert into m values (:x, :y)", params: ["x", "y"], inputs: { x: by, y: by } }, { x: bytes, y: Buffer.from(bytes) });
    assert.deepEqual((await lite.query("select encode(x, 'hex') as x, encode(y, 'hex') as y from m")).rows, [{ x: hex, y: hex }], "a domain mapped to bytea's serializer, and one to a serializer that calls toString('hex')");
    assert.equal(bytes.toString(), "222,173,0,92,190,239", "the app's own value is left as it is");
  } finally {
    await lite.close();
  }
});

test("every other driver gets a binary value as it is, pg-promise included, since it binds a { text, values } object", async () => {
  const { plain } = binary();
  const seen: unknown[] = [];
  const pgq: QueryModule<"postgres"> = { dialect: "postgres", sql: "select :b::bytea", params: ["b"] };
  const liteq: QueryModule<"sqlite"> = { dialect: "sqlite", sql: "select :b", params: ["b"] };
  const pgp = { manyOrNone: async () => [], query: async (q: any): Promise<any> => (seen.push(q.values[0]), []) };
  await execute(pgp, pgq, { b: plain });
  await execute(pgPool(async (_: string, values?: unknown[]) => (seen.push(values![0]), { rows: [] })), pgq, { b: plain });
  await execute(postgresJsSql((_, values) => void seen.push(values[0])), pgq, { b: plain });
  await execute({ query: async () => [[], []] as [unknown, unknown], execute: async (_: unknown, values?: unknown[]) => (seen.push(values![0]), [[], []] as [unknown, unknown]) }, { ...bin, sql: "select hex(:b)", params: ["b"] }, { b: plain });
  await execute({ prepare: () => ({ all: (...values: unknown[]) => (seen.push(values[0]), []) }) }, liteq, { b: plain });
  assert.equal(seen.length, 5);
  for (const v of seen) assert.equal(v, plain);
});

test("a binary parameter takes binary data alone, so base64 text is refused before the statement runs", async () => {
  const { plain } = binary();
  const bytes = (name: string) => ({ type: pgType(name) });
  const q: QueryModule<"postgres"> = { dialect: "postgres", sql: "select :b::bytea, :bs::bytea[]", params: ["b", "bs"], inputs: { b: bytes("bytea"), bs: { type: array(bytes("bytea").type) } } };
  const seen: unknown[][] = [];
  const client = pgPool(async (_: string, values?: unknown[]) => (seen.push(values!), { rows: [] }));
  await execute(client, q, { b: Buffer.from([1]), bs: [plain] });
  await execute(client, q, { b: null, bs: null });
  assert.equal(seen.length, 2);
  const refused = async (run: () => unknown, message: RegExp) => assert.rejects(Promise.resolve().then(run), (e: Error) => e instanceof TypeError && message.test(e.message));
  await refused(() => execute(client, q, { b: "AQL/", bs: [] }), /^Parameter "b" is binary data, so it takes a Uint8Array \(a Buffer is one\), as `\.run\(\)` returns one; got "AQL\/"\. Decode base64 or hex text into one first\.$/);
  await refused(() => execute(client, q, { b: plain, bs: [plain, "\\x01"] }), /^Parameter "bs" is binary data, .*got "\\\\x01"/);
  await refused(() => execute(client, q, { b: plain.buffer, bs: [] }), /^Parameter "b" is binary data, .*got an object\. Wrap an ArrayBuffer in one: new Uint8Array\(buffer\)\.$/);
  assert.equal(seen.length, 2);
  // MySQL's BINARY, VARBINARY and BLOB are binary data, as SQLite's BLOB is.
  const my: QueryModule<"mysql"> = { dialect: "mysql", sql: "select :b", params: ["b"], inputs: { b: { type: myType("blob") } } };
  await refused(() => execute({ query: async () => [[], []] as [unknown, unknown], execute: async () => [[], []] as [unknown, unknown] }, my, { b: "AQL/" }), /^Parameter "b" is binary data/);
  const lite: QueryModule<"sqlite"> = { dialect: "sqlite", sql: "select :b", params: ["b"], inputs: { b: { type: liteType("blob") } } };
  await refused(() => execute({ prepare: () => ({ all: () => [] }) }, lite, { b: "AQL/" }), /^Parameter "b" is binary data/);
});

test("mysql: PlanetScale 2.0, which binds no parameters, runs a statement without any and refuses one with some", async () => {
  const calls: unknown[][] = [];
  // 2.0's execute(query, options) refuses anything past them, or a second argument that is not its options.
  const conn = {
    execute: async (...args: unknown[]) => {
      calls.push(args);
      if (args.length > 2 || (args[1] != null && (typeof args[1] !== "object" || Array.isArray(args[1])))) throw new Error("Query parameters are not supported: pass a complete SQL string and options to execute(query, options)");
      return { rows: [row], statement: String(args[0]), headers: [] };
    },
  };
  assert.deepEqual(await execute(conn, { dialect: "mysql", sql: "select 1", params: [] }), [row]);
  await assert.rejects(() => execute(conn, my, { id: 1, name: "ada" }) as Promise<unknown>, (e: TypeError) => e instanceof TypeError && /2\.0 binds no parameters/.test(e.message) && /not supported/.test((e.cause as Error).message));
  // 1.x's form first, then 2.0's, with Reylo's cast either way.
  assert.deepEqual(calls[0]!.slice(0, 2), ["select 1", null]);
  assert.deepEqual([calls[1]![0], Object.keys(calls[1]![1] as object)], ["select 1", ["as", "cast"]]);
});

test("mysql: a mysql2 callback pool or connection runs through its promise() wrapper", async () => {
  const callback = {
    // The callback execute() returns a Query object, not a promise.
    execute: () => ({ on() {} }),
    promise: () => ({ query: async () => [[], []] as [unknown, unknown], execute: async () => [[row], []] as [unknown, unknown] }),
  };
  assert.deepEqual(await execute(callback, my, { id: 1, name: "ada" }), [row]);
});

test("mysql: Bun.sql's unsafe()", async () => {
  assert.deepEqual(await execute({ unsafe: async () => [row], commitDistributed: async () => {} }, my, { id: 1, name: "ada" }), [row]);
});

test("sqlite: node:sqlite answers at once, with one ? per placeholder; a write gives no rows", () => {
  const db = new DatabaseSync(":memory:");
  db.exec("create table t (a int)");
  const rows = execute(db, lite, { id: 1, name: "ada" });
  assert.ok(Array.isArray(rows), "a synchronous client's rows are not a promise");
  assert.deepEqual(rows.map((r) => ({ ...(r as object) })), [row]);
  assert.deepEqual(execute(db, { dialect: "sqlite", sql: "insert into t values (:a)", params: ["a"] }, { a: 2 }), []);
  assert.deepEqual(db.prepare("select a from t").all().map((r) => ({ ...r })), [{ a: 2 }]);
});

test("sqlite: SQLite Wasm's oo1 Database answers at once, its statements read row by row and finalized; runSync and its transaction(fn) take it, and trySync reads its error", async () => {
  const sqlite3 = await sqliteWasm();
  const db = new sqlite3.oo1.DB(":memory:");
  try {
    db.exec("create table users (id integer primary key, email text unique not null, big bigint)");
    const rows = execute(db, lite, { id: 1, name: "ada" });
    assert.ok(Array.isArray(rows), "a synchronous client's rows are not a promise");
    assert.deepEqual(rows, [row]);
    // oo1's bind() refuses an array, even an empty one, on a statement with no parameters.
    assert.deepEqual(execute(db, { dialect: "sqlite", sql: "select 1 as one", params: [] }), [{ one: 1 }]);
    const insert = defineQuery<{ email: string; big: bigint | null }, never, "none", "sqlite">({ dialect: "sqlite", ...handWritten("insert into users (email, big) values (:email, :big)", "sqlite"), cardinality: "none" });
    const count = defineQuery<{}, { n: number }, "one", "sqlite">({ dialect: "sqlite", sql: "select count(*) as n from users", params: [], cardinality: "one" });
    assert.equal(insert.runSync(db, { email: "ada@example.com", big: 2n ** 60n }), undefined);
    assert.equal(await insert.run(db, { email: "bo@example.com", big: null }), undefined);
    // Its transaction(fn) runs the function between BEGIN and COMMIT, and rolls back if it throws.
    assert.throws(
      () =>
        db.transaction(() => {
          insert.runSync(db, { email: "cy@example.com", big: null });
          insert.runSync(db, { email: "ada@example.com", big: null });
        }),
      /UNIQUE constraint failed: users\.email/,
    );
    assert.equal(count.runSync(db).n, 2, "the transaction's first insert was rolled back");
    // A BIGINT past 2^53 comes back exact, as it went in.
    const big = defineQuery<{}, { big: bigint }, "one", "sqlite">({ dialect: "sqlite", sql: "select big from users where id = 1", params: [], columns: [["big", "int8"]], cardinality: "one" });
    assert.equal(big.runSync(db).big, 2n ** 60n);
    const unique = insert.trySync(db, { email: "ada@example.com", big: null }).error;
    assert.deepEqual({ ...unique, message: unique?.message }, { message: "UNIQUE constraint failed: users.email", code: "SQLITE_CONSTRAINT_UNIQUE", errcode: 2067, table: "users", columns: ["email"], constraint: undefined });
    // It binds a whole number as a 64-bit integer, which wraps around past 2^63, so one is refused before anything runs.
    const real = defineQuery<{ r: number }, { r: number }, "one", "sqlite">({ dialect: "sqlite", ...handWritten("select :r as r", "sqlite"), cardinality: "one" });
    assert.deepEqual(real.runSync(db, { r: 2 ** 40 }), { r: 2 ** 40 });
    assert.throws(() => real.runSync(db, { r: 1e20 }), /Parameter "r" is 100000000000000000000, a whole number past 2\^63, which SQLite Wasm binds as a 64-bit integer that wraps around/);
    assert.throws(() => real.runSync(db, { r: -(2 ** 63) - 2 ** 11 }), /a whole number past 2\^63/);
    assert.deepEqual(real.runSync(db, { r: 1.5 }), { r: 1.5 });
    assert.equal(db.openStatementCount(), 0, "every statement Reylo prepared was finalized");
  } finally {
    db.close();
  }
});

test("sqlite: sql.js's Database answers at once, its statements read row by row and freed; runSync takes it, a BIGINT past 2^53 is exact both ways, and trySync reads its error", { skip: existsSync(join(DRIVERS, "sql.js")) ? false : "lab/drivers is not installed" }, async () => {
  const SQL = await driver("sql.js")();
  const db = new SQL.Database();
  try {
    db.run("create table users (id integer primary key, email text unique not null, big bigint)");
    const rows = execute(db, lite, { id: 1, name: "ada" });
    assert.ok(Array.isArray(rows), "a synchronous client's rows are not a promise");
    assert.deepEqual(rows, [row]);
    assert.deepEqual(execute(db, { dialect: "sqlite", sql: "select 1 as one", params: [] }), [{ one: 1 }]);
    const insert = defineQuery<{ email: string; big: bigint | null }, never, "none", "sqlite">({ dialect: "sqlite", sql: "insert into users (email, big) values (:email, :big)", params: ["email", "big"], cardinality: "none" });
    assert.equal(insert.runSync(db, { email: "ada@example.com", big: 2n ** 60n + 1n }), undefined);
    assert.equal(await insert.run(db, { email: "bo@example.com", big: null }), undefined);
    // A BIGINT past 2^53 goes in as an INTEGER and comes back exact, and a bound BigInt compares as one.
    const big = defineQuery<{ big: bigint }, { big: bigint; kind: string }, "one", "sqlite">({ dialect: "sqlite", sql: "select big, typeof(big) as kind from users where big = :big", params: ["big"], columns: [["big", "int8"], ["kind", "text"]], cardinality: "one" });
    assert.deepEqual(big.runSync(db, { big: 2n ** 60n + 1n }), { big: 2n ** 60n + 1n, kind: "integer" });
    const unique = insert.trySync(db, { email: "ada@example.com", big: null }).error;
    assert.deepEqual({ ...unique, message: unique?.message }, { message: "UNIQUE constraint failed: users.email", code: "SQLITE_CONSTRAINT_UNIQUE", errcode: 2067, table: "users", columns: ["email"], constraint: undefined });
  } finally {
    db.close();
  }
});

test("sqlite: better-sqlite3's statement that returns no rows is run(), since its all() throws", () => {
  const calls: Call[] = [];
  const db = {
    prepare: (sql: string) => ({
      reader: !sql.startsWith("insert"),
      all: (...args: unknown[]) => {
        if (sql.startsWith("insert")) throw new TypeError("This statement does not return data. Use run() instead");
        return calls.push({ method: "all", args }), [row];
      },
      run: (...args: unknown[]) => (calls.push({ method: "run", args }), { changes: 1 }),
    }),
  };
  assert.deepEqual(execute(db, { dialect: "sqlite", sql: "insert into t values (:a)", params: ["a"] }, { a: 2 }), []);
  assert.deepEqual(execute(db, lite, { id: 1, name: "ada" }), [row]);
  assert.deepEqual(calls, [{ method: "run", args: [2] }, { method: "all", args: [1, "ada", 1] }]);
});

test("sqlite: Cloudflare D1's prepare(sql).bind(...values).all() → { results }", async () => {
  const bound: unknown[][] = [];
  const d1 = {
    batch: async () => [],
    prepare: () => ({ first: async () => null, bind: (...values: unknown[]) => (bound.push(values), { all: async () => ({ results: [row], success: true, meta: {} }) }) }),
  };
  const rows = execute(d1, lite, { id: 1, name: "ada" });
  assert.ok(rows instanceof Promise);
  assert.deepEqual(await rows, [row]);
  assert.deepEqual(bound, [[1, "ada", 1]]);
});

test("sqlite: @libsql/client and its transactions take execute({ sql, args }) → { rows }", async () => {
  const calls: unknown[] = [];
  const tx = { execute: async (stmt: { sql: string; args: unknown[] }) => (calls.push(stmt), { rows: [row], columns: ["id"], rowsAffected: 0 }), executeMultiple: async () => {}, commit: async () => {} };
  assert.deepEqual(await execute(tx, lite, { id: 1, name: "ada" }), [row]);
  assert.deepEqual(calls, [{ sql: "select ? as id, ? as name, ? as again", args: [1, "ada", 1] }]);
});

test("sqlite: Cloudflare D1 refuses a BigInt, so one goes as a number, or as its digits for a BIGINT column past 2^53", async () => {
  const bound: unknown[][] = [];
  const d1 = { batch: async () => [], prepare: () => ({ first: async () => null, bind: (...values: unknown[]) => (bound.push(values), { all: async () => ({ results: [] }) }) }) };
  const q: QueryModule<"sqlite"> = { dialect: "sqlite", sql: "select :id as id, :big as big", params: ["id", "big"], inputs: { id: { type: liteType("integer"), nullable: false }, big: { type: { kind: "integer", bits: 64, label: "BIGINT" }, nullable: false } } };
  // What `.run()` returns for a BIGINT column goes back in.
  await execute(d1, q, { id: 41n, big: 9007199254740993n });
  assert.deepEqual(bound, [[41, "9007199254740993"]]);
  await assert.rejects(execute(d1, q, { id: 9007199254740993n, big: 1n }) as Promise<unknown>, /Cloudflare D1 binds no BigInt, and 9007199254740993 is past 2\^53 - 1/);
});

test("sqlite: Turso's @tursodatabase/database, its Database in every release and its Transaction, takes prepare(sql).all(...values) → a promise of rows; its compat Database answers at once", async () => {
  const calls: unknown[] = [];
  // Its statement, as every release from 0.4 has it: safeIntegers(), a promise from all(), close().
  const statement = (sql: string) => {
    const st = {
      safe: undefined as boolean | undefined,
      closed: false,
      safeIntegers: (on: boolean) => ((st.safe = on), st),
      all: async (...values: unknown[]) => (calls.push({ sql, values, safe: st.safe }), [row]),
      close: () => void (st.closed = true),
      get reader(): boolean {
        throw new Error("not implemented"); // 0.4's
      },
    };
    return st;
  };
  const statements: ReturnType<typeof statement>[] = [];
  const prepare = (sql: string) => (statements.push(statement(sql)), statements.at(-1)!);
  const common = { connect: async () => {}, maxWriteReplicationIndex: () => {}, exec: async () => {}, prepare };
  // 0.4: no all() on the database, so it looked synchronous; 0.6 and later: all() and exec(), so it looked like sqlite3's.
  const v04 = { ...common };
  const v08 = { ...common, all: async () => [], batch: async () => [], transactionAsync: () => {} };
  const tx = { prepare, exec: async () => {}, all: async () => [], batch: async () => [], run: async () => ({}) };
  for (const client of [v04, v08, tx]) {
    const pending = execute(client as never, lite, { id: 1, name: "ada" });
    assert.ok(pending instanceof Promise);
    assert.deepEqual(await pending, [row]);
  }
  assert.deepEqual(calls, Array(3).fill({ sql: "select ? as id, ? as name, ? as again", values: [1, "ada", 1], safe: true }), "a statement whose columns are not typed reads integers exact");
  assert.ok(statements.every((st) => st.closed), "each statement is closed after its run");
  // A module whose every column is typed reads numbers, as better-sqlite3's statement does.
  await execute(v08 as never, { ...lite, columns: [["id", "int"], ["name", "text"], ["again", "int"]] }, { id: 1, name: "ada" });
  assert.equal((calls.at(-1) as { safe: boolean }).safe, false);
  await assert.rejects(Promise.resolve().then(() => defineQuery<{}, unknown, "many", "sqlite">({ dialect: "sqlite", sql: "select 1", params: [] }).runSync(v08 as never)), /runSync takes a synchronous SQLite client .*answers through a promise/);
  // The compat Database (@tursodatabase/database/compat) has batch() as D1 does, and answers at once.
  // It gets a statement per call, closed after it (0.4's, run a second time, lost a subquery's rows).
  let prepared = 0;
  let closed = 0;
  const compat = {
    prepare: (sql: string) => (prepared++, { reader: true, safeIntegers: () => {}, all: (...values: unknown[]) => (calls.push({ sql, values }), [row]), close: () => void closed++ }),
    batch: () => [],
    exec: () => {},
    maxWriteReplicationIndex: () => {},
  };
  const q = defineQuery<{ id: number; name: string }, unknown, "many", "sqlite">({ dialect: "sqlite", ...handWritten(lite.sql, "sqlite") });
  assert.deepEqual(q.runSync(compat, { id: 2, name: "bo" }), [row]);
  assert.deepEqual(q.runSync(compat, { id: 2, name: "bo" }), [row]);
  assert.deepEqual(calls.at(-1), { sql: "select ? as id, ? as name, ? as again", values: [2, "bo", 2] });
  assert.deepEqual([prepared, closed], [2, 2]);
});

test("sqlite: sqlite3 and the sqlite package, which bind a BigInt as NULL, get one a number holds as that number, a larger one its digits where the parameter is a BIGINT column's, and is refused elsewhere", async () => {
  const seen: unknown[][] = [];
  const sqlite3 = { all: (_: string, v: unknown[], cb: (e: Error | null, rows: unknown[]) => void) => (seen.push(v), cb(null, [])), exec: () => {} };
  const sqlite = { all: async (_: string, v?: unknown[]) => (seen.push(v!), []), getDatabaseInstance: () => ({}) };
  await execute(sqlite3, lite, { id: BigInt(7), name: "ada" });
  await execute(sqlite, lite, { id: BigInt(-7), name: "ada" });
  assert.deepEqual([...seen], [[7, "ada", 7], [-7, "ada", -7]]);
  for (const client of [sqlite3, sqlite]) await assert.rejects(Promise.resolve().then(() => execute(client, lite, { id: BigInt("9007199254740993"), name: "ada" })), /^TypeError: sqlite3 binds a BigInt as NULL, and 9007199254740993 is past 2\^53 - 1/);
  assert.equal(seen.length, 2);
  // A BIGINT column's parameter (the engine's int8), whose INTEGER affinity reads the digits as that integer.
  const big: QueryModule<"sqlite"> = { ...lite, inputs: { id: { type: liteType("int8") }, name: { type: liteType("text") } } };
  await execute(sqlite3, big, { id: BigInt("9007199254740993"), name: "ada" });
  await execute(sqlite, big, { id: BigInt("-9007199254740993"), name: "ada" });
  assert.deepEqual([...seen].slice(2), [["9007199254740993", "ada", "9007199254740993"], ["-9007199254740993", "ada", "-9007199254740993"]]);
});

test("sqlite: sqlite3's callback all(), its errors, and the sqlite package's promise all()", async () => {
  const failure = Object.assign(new Error("SQLITE_ERROR: near \"selec\": syntax error"), { code: "SQLITE_ERROR" });
  const sqlite3 = {
    prepare: () => ({}),
    exec: () => {},
    all: (sql: string, values: unknown[], done: (e: Error | null, rows: unknown[]) => void) => setImmediate(() => (sql.includes("selec ") ? done(failure, []) : done(null, [{ values }]))),
  };
  assert.deepEqual(await execute(sqlite3, lite, { id: 1, name: "ada" }), [{ values: [1, "ada", 1] }]);
  await assert.rejects(() => execute(sqlite3, { dialect: "sqlite", sql: "selec 1", params: [] }) as Promise<unknown>, (e) => e === failure);
  const wrapper = { getDatabaseInstance: () => sqlite3, prepare: async () => ({}), all: async (_: string, values: unknown[]) => [{ values }] };
  assert.deepEqual(await execute(wrapper, lite, { id: 2, name: "bo" }), [{ values: [2, "bo", 2] }]);
});

test("sqlite: Bun.sql's SQLite adapter, which has unsafe() and no prepare()", async () => {
  assert.deepEqual(await execute({ unsafe: async () => [row], commitDistributed: async () => {} }, lite, { id: 1, name: "ada" }), [row]);
});

test("sqlite: a BigInt outside 64 bits, which bun:sqlite and Bun.sql wrap and sqlite3 binds as NULL, is refused before any client is called; Turso's engine's 2^63 too, and only on Turso", async () => {
  const calls: unknown[][] = [];
  const bun = { unsafe: async (_: string, values: unknown[]) => (calls.push(values), [row]), commitDistributed: async () => {} };
  const db = new DatabaseSync(":memory:");
  const outside = /^TypeError: Parameter "id" is 9223372036854775808, outside the 64-bit integers SQLite holds \(-2\^63 to 2\^63 - 1\), so no SQLite driver binds it exactly\.$/;
  await assert.rejects(Promise.resolve().then(() => execute(bun, lite, { id: 2n ** 63n, name: "ada" })), outside);
  await assert.rejects(Promise.resolve().then(() => execute(bun, lite, { id: -(2n ** 63n) - 1n, name: "ada" })), /is -9223372036854775809, outside the 64-bit integers/);
  assert.throws(() => execute(db, lite, { id: 2n ** 63n, name: "ada" }), outside);
  assert.equal(calls.length, 0);
  // The ends of the range bind as they are.
  await execute(bun, lite, { id: 2n ** 63n - 1n, name: "ada" });
  await execute(bun, lite, { id: -(2n ** 63n), name: "ada" });
  assert.deepEqual(calls.map((v) => v[0]), [2n ** 63n - 1n, -(2n ** 63n)]);
  // Turso's engine binds the whole number 2^63 as 2^63 - 1, through its compat Database (with
  // batch() from 0.7, without before) and its promise API alike; any other driver binds the REAL,
  // the libsql package's Database among them, which has maxWriteReplicationIndex() as Turso's has,
  // and sync(), which no Database of Turso's has.
  const tursoRefusal = /^TypeError: Parameter "id" is 2\^63 \(9223372036854775808\), which Turso's engine binds as 2\^63 - 1 \(9223372036854775807\), so it would store another number\.$/;
  const statement = () => ({ reader: true, safeIntegers: () => {}, all: (...values: unknown[]) => (calls.push(values), [row]), close: () => {} });
  const compat = { prepare: statement, batch: () => [], exec: () => {}, maxWriteReplicationIndex: () => {} };
  const compat06 = { prepare: statement, exec: () => {}, maxWriteReplicationIndex: () => {} };
  const libsql = { prepare: statement, exec: () => {}, maxWriteReplicationIndex: () => {}, sync: () => {} };
  const turso = { prepare: () => ({ ...statement(), all: async (...values: unknown[]) => (calls.push(values), [row]) }), connect: async () => {}, maxWriteReplicationIndex: () => {}, exec: async () => {} };
  const q = defineQuery<{ id: number; name: string }, unknown, "many", "sqlite">({ dialect: "sqlite", ...handWritten(lite.sql, "sqlite") });
  assert.throws(() => q.runSync(compat, { id: 2 ** 63, name: "ada" }), tursoRefusal);
  assert.throws(() => q.runSync(compat06, { id: 2 ** 63, name: "ada" }), tursoRefusal);
  await assert.rejects(Promise.resolve().then(() => q.run(turso, { id: 2 ** 63, name: "ada" })), tursoRefusal);
  assert.deepEqual(q.runSync(compat, { id: 2 ** 62, name: "ada" }), [row]);
  assert.deepEqual(q.runSync(libsql, { id: 2 ** 63, name: "ada" }), [row]);
  assert.equal(calls.at(-1)![0], 2 ** 63);
  await execute(bun, lite, { id: 2 ** 63, name: "ada" });
  assert.equal(calls.at(-1)![0], 2 ** 63);
  // A Standard Query's encode binds as .run() does, so it refuses the same BigInt.
  assert.throws(() => q["~standard"].query.encode({ id: 2n ** 64n as never, name: "ada" }), /is 18446744073709551616, outside the 64-bit integers SQLite holds/);
  assert.deepEqual(q["~standard"].query.encode({ id: 2n ** 63n - 1n as never, name: "ada" }), [2n ** 63n - 1n, "ada", 2n ** 63n - 1n]);
});

test("the driver's own error comes through unchanged", async () => {
  const duplicate = Object.assign(new Error("duplicate key value violates unique constraint"), { code: "23505" });
  await assert.rejects(() => execute(pgPool(async () => Promise.reject(duplicate)), pg, { id: 1 }) as Promise<unknown>, (e) => e === duplicate);
  const db = new DatabaseSync(":memory:");
  assert.throws(() => execute(db, { dialect: "sqlite", sql: "selec 1", params: [] }), /syntax error/);
});

test("postgres: Slonik, through a tag from its own createSqlTag that passes every converted type through as text", async () => {
  const sent: { sql: string; values: unknown[]; typeParsers?: { name: string }[] }[] = [];
  // Slonik's pool, connections and transactions: query() runs a token and gives pg's rows and fields.
  // A pool has its settings on configuration; a connection, transaction or savepoint on clientConfiguration.
  const client = (rows: Record<string, unknown>[], fields: { name: string; dataTypeId: number }[], configuration?: object, on: "configuration" | "clientConfiguration" = "configuration") => ({
    [on]: configuration,
    maybeOneFirst() {},
    anyFirst() {},
    query: async (token: (typeof sent)[number]) => (sent.push(token), { rows: rows.map((r) => ({ ...r })), fields }),
  });
  const row = { n: "12345678901234567890.123456789", at: "2026-10-23 05:34:56.123456-07", iv: "-1 days", nums: ["1.10", null], flag: "t", price: "$1.50" };
  const fields = [["n", 1700], ["at", 1184], ["iv", 1186], ["nums", 1231], ["flag", 16], ["price", 790]].map(([name, dataTypeId]) => ({ name: name as string, dataTypeId: dataTypeId as number }));
  const decoded = { n: "12345678901234567890.123456789", at: "2026-10-23T12:34:56.123456Z", iv: "-P1D", nums: ["1.10", null], flag: true, price: "$1.50" };
  const q: QueryModule<"postgres"> = {
    dialect: "postgres",
    sql: "select n, at, iv, nums, flag, '$1.50'::money as price from t -- :x\nwhere id = :id and raw = :raw and note is not distinct from :note",
    params: ["id", "raw", "note"],
    columns: [["n", "decimal"], ["at", "timestamptz"], ["iv", "interval"], ["nums", "decimal[]"], ["flag", "bool"], ["price", "text"]],
  };
  assert.deepEqual(await execute(client([row], fields, { typeParsers: [{ name: "citext" }] }), q, { id: 9007199254740993n, raw: Uint8Array.of(1, 2) }), [decoded]);
  // The statement as written, the literal and the comment untouched; the values in its order, as the tag takes them.
  assert.equal(sent[0]!.sql, "select n, at, iv, nums, flag, '$1.50'::money as price from t -- :x\nwhere id = $slonik_1 and raw = $slonik_2 and note is not distinct from $slonik_3");
  assert.deepEqual(sent[0]!.values, [9007199254740993n, "\\x0102", null]);
  const names = sent[0]!.typeParsers!.map((p) => p.name);
  for (const name of ["numeric", "timestamptz", "interval", "int8", "date", "json", "citext"]) assert.ok(names.includes(name), name);
  // The comment naming the file ends the statement, after every placeholder.
  sent.length = 0;
  await execute(client([], []), { ...q, sqlcommenter: true, source: "queries/q.sql" }, { id: 1, raw: Uint8Array.of(1) });
  assert.equal(sent[0]!.sql, "select n, at, iv, nums, flag, '$1.50'::money as price from t -- :x\nwhere id = $slonik_1 and raw = $slonik_2 and note is not distinct from $slonik_3 /*file='queries%2Fq.sql'*/");
  // A query defined by hand without its placeholders' places is refused, rather than split where nobody found one.
  sent.length = 0;
  await assert.rejects(() => execute(client([], []), { dialect: "postgres", sql: "select $1::int", params: ["id"], text: "select $1::int", order: ["id"] }, { id: 1 }) as Promise<unknown>, (e: Error) => e instanceof TypeError && e.message.includes("a query defined by hand needs `marks` there"));
  assert.equal(sent.length, 0);
  // Positional placeholders out of order bind in the order they appear.
  sent.length = 0;
  const positional: QueryModule<"postgres"> = { dialect: "postgres", sql: "select $2::int as b, $1::text as a", params: ["1", "2"] };
  await execute(client([], []), positional, { 1: "x", 2: 7 });
  assert.deepEqual(sent[0]!.values, [7, "x"]);
  // A query defined by hand, with no kinds: each column by its type's oid.
  assert.deepEqual(await execute(client([{ at: "2026-10-23 05:34:56.123456-07" }], [{ name: "at", dataTypeId: 1184 }]), { dialect: "postgres", sql: "select at from t", params: [] }), [{ at: "2026-10-23T12:34:56.123456Z" }]);
  // A parameter used twice would be two parameters to Slonik's tag.
  await assert.rejects(() => execute(client([], []), pg, { id: 1, name: "ada" }) as Promise<unknown>, /uses a parameter more than once, and Slonik's sql tag binds each use on its own/);
  // A value the driver converted anyway (a custom driverFactory ignores the query's parsers).
  await assert.rejects(() => execute(client([{ ...row, n: 12345678901234567000 }], fields), q, { id: 1, raw: Uint8Array.of(1) }) as Promise<unknown>, /Column "n" reached Reylo already converted by Slonik's driver \(number\)/);
  // An interceptor that rewrites rows, on a pool or a transaction, is refused before anything runs.
  sent.length = 0;
  const transform = (_ctx: unknown, _query: unknown, r: object) => r;
  for (const on of ["configuration", "clientConfiguration"] as const) {
    for (const hook of ["transformRow", "transformRowAsync"]) {
      const interceptor = { name: "camel", [hook]: hook === "transformRow" ? transform : async (...a: [unknown, unknown, object]) => transform(...a) };
      await assert.rejects(() => execute(client([row], fields, { interceptors: [interceptor] }, on), q, { id: 1, raw: Uint8Array.of(1) }) as Promise<unknown>, /one of its interceptors rewrites every row/);
    }
  }
  assert.equal(sent.length, 0);
  // An interceptor that leaves the rows alone is fine.
  assert.deepEqual(await execute(client([row], fields, { interceptors: [{ name: "log", afterQueryExecution() {} }] }, "clientConfiguration"), q, { id: 9007199254740993n, raw: Uint8Array.of(1, 2) }), [decoded]);
});

test("an unsupported client rejects, naming what it has and what reylo takes", async () => {
  await assert.rejects(() => execute({ connect() {}, end() {} } as never, pg) as Promise<unknown>, (e: TypeError) => e instanceof TypeError && /postgres statement on an object with connect, end\. It takes .*query\(text, values\) as on pg/.test(e.message));
  // An object with Drizzle's select() but no session over a client is no Drizzle database.
  await assert.rejects(() => execute({ $client: {}, select() {} } as never, pg) as Promise<unknown>, /object with select\. .*; a Knex instance over one of them; a Drizzle database over one of them\./);
  // Kysely and Prisma decode their values themselves, so each is told to pass the driver's client.
  class Kysely { selectFrom() {} executeQuery() {} transaction() {} }
  await assert.rejects(() => execute(new Kysely() as never, pg) as Promise<unknown>, /object with selectFrom, executeQuery, transaction\. .* Kysely decodes the values of its queries itself: pass the pool or database its dialect was made with\.$/);
  await assert.rejects(() => execute({ $queryRawUnsafe() {}, $transaction() {} } as never, my) as Promise<unknown>, / Prisma decodes the values of its queries itself: pass a client of your database's driver, such as the pool its driver adapter was made with\.$/);
  // Inside their transactions, neither hands out the connection.
  await assert.rejects(() => execute(Object.assign(new Kysely(), { isTransaction: true }) as never, pg) as Promise<unknown>, / Kysely decodes the values of its queries itself and does not hand out its transaction's connection: take the transaction from the driver's client instead\.$/);
  await assert.rejects(() => execute({ $queryRawUnsafe() {} } as never, lite) as Promise<unknown>, / Prisma decodes the values of its queries itself and does not hand out its transaction's connection/);
  // node:sqlite's tag store has all() for templates; it is not sqlite3's database.
  const store = new DatabaseSync(":memory:").createTagStore();
  await assert.rejects(() => execute(store as never, lite, { id: 1, name: "ada" }) as Promise<unknown>, /sqlite statement on an object with .*pass its database, store\.db/);
  await assert.rejects(() => execute(null as never, my) as Promise<unknown>, /mysql statement on null/);
  // The refusal names every client a MySQL statement runs on, mariadb's among them.
  await assert.rejects(() => execute({} as never, my) as Promise<unknown>, /query\(text, values\) as on mariadb's pool or connection, from its promise or callback API/);
  // A pg pool handed to a SQLite statement matches no SQLite shape.
  await assert.rejects(() => execute({ query: async () => ({ rows: [] }) } as never, lite) as Promise<unknown>, /sqlite statement on an object with query/);
  // sql.js before 1.17.0 bound a BigInt as its text and threw SQLite's errors with no code: it is refused before the statement runs, once the database has said which it does.
  const preparedSql: string[] = [];
  const sqljs = {
    prepare: (sql: string) => (preparedSql.push(sql), { bind() {}, step: () => true, get: () => ["text"], free() {} }),
    exec() {},
    run() {},
    getRowsModified() {},
  };
  const one = defineQuery<{}, unknown, "many", "sqlite">({ dialect: "sqlite", sql: "select 1", params: [] });
  const old = /This sql\.js binds a BigInt as its text and throws SQLite's errors with no code, which \.try\(\) could not tell apart: reylo takes sql\.js 1\.17\.0 or later\./;
  await assert.rejects(one.run(sqljs as never), old);
  assert.throws(() => one.runSync(sqljs as never), old);
  assert.deepEqual(preparedSql, ["select typeof(?)"], "the database is asked once, and the statement never prepared");
  // No client at all is named as such.
  await assert.rejects(one.run(undefined as never), /reylo cannot run a sqlite statement on undefined\./);
  await assert.rejects(one.run(undefined as never, {}), /reylo cannot run a sqlite statement on undefined\./);
  await assert.rejects(one.run(null as never), /reylo cannot run a sqlite statement on null\./);
});

test("an Effect SQL client is refused before it runs anything: its unsafe() hands back an Effect, which an await never runs", async () => {
  let ran = 0;
  // Effect SQL's client is its sql template tag, a function, with its type id and an unsafe() whose statement is an Effect: Effect 4's id a string, Effect 3's (@effect/sql) a symbol.
  const unsafe = () => (ran++, { "~effect/Effect": {} });
  const clients = [Object.assign(() => ({}), { "~effect/sql/SqlClient": "~effect/sql/SqlClient", unsafe }), Object.assign(() => ({}), { [Symbol.for("@effect/sql/SqlClient")]: Symbol.for("@effect/sql/SqlClient"), unsafe })];
  const effectClient = /^TypeError: reylo cannot run a statement on an Effect SQL client: \.run\(\) takes a driver's own client/;
  const write = defineQuery<{}, unknown, "none", "sqlite">({ dialect: "sqlite", sql: "insert into t values (1)", params: [], cardinality: "none" });
  const read = defineQuery<{}, unknown, "many", "sqlite">({ dialect: "sqlite", sql: "select 1", params: [] });
  for (const sql of clients) {
    await assert.rejects(write.run(sql as never), effectClient);
    await assert.rejects(read.run(sql as never), effectClient);
    await assert.rejects(() => execute(sql as never, pg, { id: 1, name: "ada" }) as Promise<unknown>, effectClient);
  }
  assert.equal(ran, 0);
});

test("postgres: a client that is none of the drivers' is refused before it runs anything, a wrapper around one included", async () => {
  let ran = 0;
  const rows = async () => (ran++, { rows: [{ id: "1" }] });
  const refused = (seen: string) => (e: Error) => e instanceof TypeError && e.message.startsWith(`reylo cannot run a postgres statement on ${seen}. It takes `) && e.message.includes("; query(text, values) as on pg,") && / A wrapper around a driver's client hands back the values its driver already converted/.test(e.message);
  // A wrapper with a pool's query(), which would hand back pg's Date and its string for an int8.
  await assert.rejects(() => execute({ query: rows }, pg, { id: 1, name: "ada" }) as Promise<unknown>, refused("an object with query"));
  // One with a query() and a transaction() of its own: Neon's neon() is a function.
  await assert.rejects(() => execute({ query: rows, transaction: async () => [] } as never, pg, { id: 1, name: "ada" }) as Promise<unknown>, refused("an object with query, transaction"));
  // A pool's connect() without its Client is no pool.
  await assert.rejects(() => execute({ query: rows, connect: async () => ({}) } as never, pg, { id: 1, name: "ada" }) as Promise<unknown>, refused("an object with query, connect"));
  // An unsafe() that is neither postgres.js's, which has typed(), nor Bun.sql's, which has commitDistributed().
  await assert.rejects(() => execute({ unsafe: async () => (ran++, []) }, pg, { id: 1, name: "ada" }) as Promise<unknown>, refused("an object with unsafe"));
  // A function that is not Neon's, which has transaction().
  await assert.rejects(() => execute((async () => (ran++, [])) as never, pg, { id: 1, name: "ada" }) as Promise<unknown>, refused("an object with no methods"));
  assert.equal(ran, 0);
  // A wrapper that kept postgres.js's typed() is told by its query, which has no raw().
  const kept = { typed: (value: unknown) => value, unsafe: async () => [] };
  await assert.rejects(() => execute(kept, pg, { id: 1, name: "ada" }) as Promise<unknown>, /its unsafe\(\) returns no postgres\.js query/);
  // Each driver's own client is told by what it has.
  assert.deepEqual(await execute(pgPool(async () => ({ rows: [row] })), pg, { id: 1, name: "ada" }), [row]);
  assert.deepEqual(await execute({ getTypeParser: () => String, query: async () => ({ rows: [row], fields: [] }) } as never, pg, { id: 1, name: "ada" }), [row]);
});

test("a Drizzle database or transaction runs on the driver client its session keeps", async () => {
  // Drizzle's database and transaction objects: select() beside a session holding the dialect and the client.
  const drizzle = <C>(client: C) => ({ $client: client, select() {}, execute() {}, session: { dialect: {}, client } });
  const seen: unknown[][] = [];
  const pgClient = pgPool(async (_: string, values: unknown[]) => (seen.push(values), { rows: [row] }));
  assert.deepEqual(await execute(drizzle(pgClient) as never, pg, { id: 1, name: "ada" }), [row]);
  const mysqlPool = { query: async () => [[], []], execute: async (_: unknown, values: unknown[]) => (seen.push(values), [[row], []]) };
  assert.deepEqual(await execute(drizzle(mysqlPool) as never, my, { id: 1, name: "ada" }), [row]);
  assert.deepEqual(seen, [[1, "ada"], [1, "ada", 1]]);
  const db = new DatabaseSync(":memory:");
  assert.deepEqual(executeSync(drizzle(db) as never, lite, { id: 1, name: "ada" }), [row]);
  // drizzle-orm/durable-sqlite keeps the Durable Object's storage, ctx.storage, whose SQL storage is its sql.
  const storage = { sql: durableObjectSql(new DatabaseSync(":memory:")), transactionSync: (fn: () => unknown) => fn() };
  assert.deepEqual(executeSync(drizzle(storage) as never, lite, { id: 1, name: "ada" }), [row]);
  assert.deepEqual(await execute(drizzle(storage) as never, lite, { id: 1, name: "ada" }), [row]);
  // Inside a libSQL transaction the session keeps the base client on client and the transaction on tx.
  const libsql = (name: string) => ({ execute: async () => (seen.push([name]), { rows: [row], columns: ["id", "name", "again"], columnTypes: [] }), batch: async () => [], transaction: async () => {} });
  const tx = { select() {}, session: { dialect: {}, client: libsql("base"), tx: { ...libsql("tx"), commit: async () => {}, rollback: async () => {} } } };
  await execute(tx as never, lite, { id: 1, name: "ada" });
  assert.deepEqual(seen.at(-1), ["tx"]);
  // A MySQL client whose execute() answers without PlanetScale's rows, as TiDB Cloud's transaction inside
  // drizzle-orm/tidb-serverless answers with the rows themselves, is refused rather than read as no rows.
  const tidb = { $client: {}, select() {}, rollback() {}, session: { dialect: {}, client: { execute: async () => [row] } } };
  await assert.rejects(() => execute(tidb as never, my, { id: 1, name: "ada" }) as Promise<unknown>, /^TypeError: reylo ran this statement through execute\(\), as on PlanetScale's @planetscale\/database, and the client answered with an array rather than a result with rows\./);
});

// A Knex instance over a table `users (id, name)` holding (1, 'Ada'), checked as `run` takes it:
// the instance runs on a connection its pool lends and gets back, and a transaction or savepoint on
// the transaction's own, which a finished transaction no longer has.
async function knexRuns(db: any, dialect: "postgres" | "mysql" | "sqlite") {
  const pick: QueryModule = { dialect, sql: `select id, name from users where id = ${dialect === "postgres" ? ":id::int" : ":id"}`, params: ["id"] };
  const add: QueryModule = { dialect, sql: "insert into users (id, name) values (:id, :name)", params: ["id", "name"] };
  const ids: QueryModule = { dialect, sql: "select id from users order by id", params: [] };
  assert.deepEqual(plain((await execute(db, pick, { id: 1 })) as object[]), [{ id: 1, name: "Ada" }]);
  assert.deepEqual(plain((await execute(db, pick, { id: 1 })) as object[]), [{ id: 1, name: "Ada" }]);
  assert.equal(db.client.pool.numUsed(), 0);
  // Inside a transaction, a row Knex wrote is there, and the rollback takes Reylo's writes with it.
  await assert.rejects(
    db.transaction(async (trx: any) => {
      await trx("users").insert({ id: 2, name: "Grace" });
      assert.deepEqual(plain((await execute(trx, pick, { id: 2 })) as object[]), [{ id: 2, name: "Grace" }]);
      await execute(trx, add, { id: 3, name: "Hopper" });
      await trx.transaction((sp: any) => execute(sp, add, { id: 4, name: "Lovelace" }));
      assert.deepEqual(plain((await execute(trx, ids)) as object[]), [{ id: 1 }, { id: 2 }, { id: 3 }, { id: 4 }]);
      throw new Error("roll back");
    }),
    /roll back/,
  );
  assert.deepEqual(plain((await execute(db, ids)) as object[]), [{ id: 1 }]);
  let finished: unknown;
  await db.transaction(async (trx: unknown) => void (finished = trx));
  await assert.rejects(() => execute(finished as never, pick, { id: 1 }) as Promise<unknown>, /^Error: reylo cannot run a statement on a Knex transaction that has already committed or rolled back/);
  // Knex's types cannot say which database an instance is for, so the run time does.
  const other = dialect === "sqlite" ? "postgres" : "sqlite";
  await assert.rejects(() => execute(db, { ...pick, dialect: other }) as Promise<unknown>, new RegExp(`^TypeError: reylo cannot run a ${other} statement on a Knex instance for ${db.client.driverName}, a ${dialect} driver`));
  assert.equal(db.client.pool.numUsed(), 0);
}

test("Knex: an instance over a driver Reylo does not read is refused before it lends a connection", async () => {
  // Knex's instance: a function with raw() and transaction(), whose client names its driver (knex 3.3.0's lib/dialects/mysql/index.js).
  for (const driverName of ["mysql", "pgnative", "cockroachdb", "mssql"]) {
    let acquired = 0;
    const knex = Object.assign(() => {}, { raw() {}, transaction() {}, client: { driverName, acquireConnection: async () => void acquired++, releaseConnection: async () => {} } });
    await assert.rejects(() => execute(knex as never, my, { id: 1, name: "ada" }) as Promise<unknown>, new RegExp(`^TypeError: reylo cannot run on a Knex instance over ${driverName}: it reads the connections of pg, mysql2, mariadb, better-sqlite3, sqlite3\\.`));
    assert.equal(acquired, 0);
  }
});

test("pg's native client, a pool of them and pg-promise over them are refused, since they ignore a query's types", async () => {
  // pg 8.23's lib/native/client.js: a function constructor whose instance keeps the binding on native, with
  // getTypeParser and _hasActiveQuery on its prototype; pg-pool keeps the constructor on the pool's Client.
  let queried = 0;
  function NativeClient(this: { native: object }) {
    this.native = {};
  }
  NativeClient.prototype.query = async () => (queried++, { rows: [row], fields: [] });
  NativeClient.prototype.getTypeParser = () => (x: string) => x;
  NativeClient.prototype._hasActiveQuery = () => false;
  const client = new (NativeClient as unknown as new () => object)();
  const pool = { Client: NativeClient, connect: async () => client, query: async () => (queried++, { rows: [row], fields: [] }) };
  // pg-promise's database, initialized with pgNative: true (pg-promise 12's lib/main.js), which runs on pg.native.
  const pgp = { manyOrNone: async () => [], query: async () => (queried++, [row]), result: async () => (queried++, { rows: [row], fields: [] }), $config: { options: { pgNative: true } } };
  for (const c of [client, pool, pgp]) await assert.rejects(() => execute(c as never, pg, { id: 1, name: "ada" }) as Promise<unknown>, /^TypeError: Reylo cannot read this pg client's results: it is pg's native client/);
  assert.equal(queried, 0);
});

const knexLive = !existsSync(join(DRIVERS, "knex")) ? "lab/drivers is not installed" : false;

test("Knex: an instance or transaction over better-sqlite3 or sqlite3 runs on its connection; runSync refuses it", { skip: knexLive }, async () => {
  const knex = driver("knex");
  for (const client of ["better-sqlite3", "sqlite3"]) {
    const db = knex({ client, connection: { filename: ":memory:" }, useNullAsDefault: true });
    try {
      await db.raw("create table users (id integer primary key, name text not null)");
      await db("users").insert({ id: 1, name: "Ada" });
      await knexRuns(db, "sqlite");
      assert.throws(() => executeSync(db, lite, { id: 1, name: "ada" }), /this client answers through a promise/);
    } finally {
      await db.destroy();
    }
  }
});

test("Knex: an instance or transaction over pg runs on its connection", { skip: pgLive || knexLive }, async () => {
  const own = await postgresDatabase("reylo_execute_knex", "create table users (id int primary key, name text not null); insert into users values (1, 'Ada')");
  const db = driver("knex")({ client: "pg", connection: own.url, pool: { min: 0, max: 2 } });
  try {
    await knexRuns(db, "postgres");
  } finally {
    await db.destroy();
    await own.drop();
  }
});

test("Knex: an instance or transaction over mysql2 or mariadb runs on its connection", { skip: mysqlLive || knexLive }, async () => {
  const own = await mysqlDatabase("reylo_execute_knex", "create table users (id int primary key, name text not null); insert into users values (1, 'Ada')");
  const u = new URL(MYSQL!);
  const connection = { host: u.hostname, port: Number(u.port), user: decodeURIComponent(u.username) || "root", password: decodeURIComponent(u.password), database: new URL(own.url).pathname.slice(1) };
  try {
    for (const client of ["mysql2", "mariadb"]) {
      const db = driver("knex")({ client, connection, pool: { min: 0, max: 2 } });
      try {
        await knexRuns(db, "mysql");
      } finally {
        await db.destroy();
      }
    }
  } finally {
    await own.drop();
  }
});

test("positional placeholders take an object keyed by number, bound by number on every dialect", async () => {
  const seen: [string, unknown[]][] = [];
  const pgClient = pgPool(async (text: string, values: unknown[]) => (seen.push([text, values]), { rows: [] }));
  const mysqlPool = { query: async () => [[], []] as [unknown, unknown], execute: async (options: { sql: string }, values: unknown[]) => (seen.push([options.sql, values]), [[], []] as [unknown, unknown]) };
  const d1 = { batch: async () => [], prepare: (text: string) => ({ first: async () => null, bind: (...values: unknown[]) => (seen.push([text, values]), { all: async () => ({ results: [] }) }) }) };
  const positional: Record<string, QueryModule> = {
    postgres: { dialect: "postgres", sql: "select $2::text as name, $1::int as id", params: ["1", "2"] },
    mysql: { dialect: "mysql", sql: "select ? as id, ? as name", params: ["1", "2"] },
    sqlite: { dialect: "sqlite", sql: "select ?1 as id, ?2 as name, ?1 as again", params: ["1", "2"] },
  };
  for (const [client, dialect] of [[pgClient, "postgres"], [mysqlPool, "mysql"], [d1, "sqlite"]] as const) await execute(client as never, positional[dialect]!, { 1: 1, 2: "ada" });
  assert.deepEqual(seen, [
    ["select $2::text as name, $1::int as id", [1, "ada"]],
    ["select ? as id, ? as name", [1, "ada"]],
    ["select ? as id, ? as name, ? as again", [1, "ada", 1]],
  ]);
  // The mapper's rewritten statement binds by `order`, which names params.
  const unsafe: unknown[][] = [];
  await execute(postgresJsSql((_, values) => void unsafe.push(values)), { ...pg, text: "select $1, $2, $1", order: ["name", "id", "name"] }, { id: 1, name: "ada" });
  assert.deepEqual(unsafe, [["ada", 1, "ada"]]);
});

test("an array of parameters is refused before anything runs, with a TypeError that says to pass an object", async () => {
  const calls: unknown[] = [];
  const client = postgresJsSql((...args: unknown[]) => void calls.push(args));
  const named = /^TypeError: The parameters must be an object keyed by parameter name, or by number for positional placeholders \(\{ 1: \.\.\., 2: \.\.\. \}\); got an array\. This statement takes \{ id: \.\.\., name: \.\.\. \}\.$/;
  const refused = (re: RegExp) => (e: Error) => e instanceof TypeError && re.test(String(e));
  await assert.rejects(() => execute(client, pg, [1, "ada"] as never) as Promise<unknown>, refused(named));
  const positional: QueryModule<"postgres"> = { dialect: "postgres", sql: "select $1::int, $2::text", params: ["1", "2"] };
  await assert.rejects(() => execute(client, positional, [1, "ada"] as never) as Promise<unknown>, refused(/got an array\. This statement takes \{ 1: \.\.\., 2: \.\.\. \}\.$/));
  await assert.rejects(() => execute(client, pg, "ada" as never) as Promise<unknown>, refused(/positional placeholders \(\{ 1: \.\.\., 2: \.\.\. \}\); got ada\. This statement takes \{ id: \.\.\., name: \.\.\. \}\.$/));
  await assert.rejects(() => execute(client, pg, null as never) as Promise<unknown>, refused(/got null\./));
  assert.deepEqual(calls, []);
  // On a synchronous SQLite client the TypeError is thrown.
  const db = new DatabaseSync(":memory:");
  assert.throws(() => execute(db, lite, [1, "ada"] as never), refused(named));
  assert.throws(() => execute(db, { dialect: "sqlite", sql: "select 1", params: [] }, [] as never), refused(/got an array\. This statement takes none: leave them out\.$/));
  // Through the query object: run and with reject, runSync throws, and the types refuse it too.
  const q = defineQuery<{ id: number; name: string }, { id: number; name: string; again: number }, "one", "sqlite">({ dialect: "sqlite", ...handWritten(lite.sql, "sqlite"), cardinality: "one" });
  // @ts-expect-error the parameters are an object, never an array
  await assert.rejects(() => q.run(db, [1, "ada"]), refused(named));
  // @ts-expect-error the parameters are an object, never an array
  await assert.rejects(() => q.with(db)([1, "ada"]), refused(named));
  // @ts-expect-error the parameters are an object, never an array
  assert.throws(() => q.runSync(db, [1, "ada"]), refused(named));
  assert.deepEqual({ ...(q.runSync(db, { id: 1, name: "ada" }) as object) }, row);
  const p = defineQuery<{ 1: number; 2: string }, { id: number }, "one", "postgres">({ dialect: "postgres", sql: positional.sql, params: positional.params, cardinality: "one" });
  // @ts-expect-error positional placeholders take an object keyed by number
  await assert.rejects(() => p.run(client, [1, "ada"]), refused(/This statement takes \{ 1: \.\.\., 2: \.\.\. \}\./));
  db.close();
});

test("runSync: on a synchronous client the value comes back at once and an error is thrown, so db.transaction(fn) rolls back", () => {
  const db = new DatabaseSync(":memory:");
  db.exec("create table users (id integer primary key, email text unique)");
  const insert = defineQuery<{ email: string }, { id: number }, "one", "sqlite">({ dialect: "sqlite", ...handWritten("insert into users (email) values (:email) returning id", "sqlite"), cardinality: "one" });
  const count = defineQuery<{}, { n: number }, "one", "sqlite">({ dialect: "sqlite", sql: "select count(*) as n from users", params: [], cardinality: "one" });
  // better-sqlite3's and bun:sqlite's transaction(fn): BEGIN, the function, then COMMIT, or ROLLBACK if it throws.
  const transaction = (fn: () => void) => {
    db.exec("begin");
    try {
      fn();
      db.exec("commit");
    } catch (e) {
      db.exec("rollback");
      throw e;
    }
  };
  const first = insert.runSync(db, { email: "ada@example.com" });
  assert.equal(first.id, 1);
  assert.throws(() => transaction(() => {
    insert.runSync(db, { email: "bo@example.com" });
    insert.runSync(db, { email: "ada@example.com" }); // the unique constraint fails here
  }), /UNIQUE constraint failed/);
  assert.equal(count.runSync(db).n, 1, "the transaction's first insert was rolled back");
  assert.throws(() => defineQuery<{}, unknown, "one", "sqlite">({ dialect: "sqlite", sql: "select 1 where 0", params: [], cardinality: "one" }).runSync(db), /Expected exactly one row, got 0/);
});

test("run: on a synchronous client the statement runs at once, and its rows and its error still come through the promise", async () => {
  const db = new DatabaseSync(":memory:");
  db.exec("create table users (id integer primary key, email text unique)");
  const insert = defineQuery<{ email: string }, { id: number }, "one", "sqlite">({ dialect: "sqlite", ...handWritten("insert into users (email) values (:email) returning id", "sqlite"), cardinality: "one" });
  const pending = insert.run(db, { email: "ada@example.com" });
  assert.ok(pending instanceof Promise);
  assert.equal((db.prepare("select count(*) as n from users").get() as { n: number }).n, 1, "the insert ran before run returned");
  assert.equal((await pending).id, 1);
  let duplicate: unknown;
  assert.doesNotThrow(() => void (duplicate = insert.run(db, { email: "ada@example.com" })));
  await assert.rejects(duplicate as Promise<unknown>, /UNIQUE constraint failed/);
});

test("runSync: a client that answers through a promise, or a Postgres or MySQL statement, is refused before anything runs", () => {
  let called = false;
  const libsql = { execute: async () => ((called = true), { rows: [] }), executeMultiple: async () => {} };
  const lite = defineQuery<{}, unknown, "many", "sqlite">({ dialect: "sqlite", sql: "select 1", params: [] });
  assert.throws(() => lite.runSync(libsql as never), /runSync takes a synchronous SQLite client .*answers through a promise.*\. run takes every client/);
  const pgq = defineQuery<{}, unknown, "many", "postgres">({ dialect: "postgres", sql: "select 1", params: [] });
  assert.throws(() => pgq.runSync({ query: async () => ((called = true), { rows: [] }) } as never), /a postgres statement has none/);
  assert.equal(called, false);
});

test("run: on an asynchronous client every failure is a rejection, never a throw", async () => {
  const q = defineQuery<{ id: number }, { id: number }, "maybeOne", "postgres">({ dialect: "postgres", ...handWritten("select :id::int as id", "postgres"), cardinality: "maybeOne" });
  const two = pgPool(async () => ({ rows: [{ id: 1 }, { id: 2 }] }));
  let returned: unknown;
  assert.doesNotThrow(() => void (returned = q.run(two, { id: 1 })));
  await assert.rejects(returned as Promise<unknown>, /Expected at most one row, got 2/);
  await assert.rejects(q.run({} as never, { id: 1 }), TypeError);
  assert.deepEqual(await q.with(pgPool(async () => ({ rows: [] })))({ id: 1 }), null);
});

test("a query's source names its file, and Reylo's own errors about the query start with it", async () => {
  const db = new DatabaseSync(":memory:");
  db.exec("create table users (id integer primary key, email text unique)");
  const one = defineQuery<{}, unknown, "one", "sqlite">({ dialect: "sqlite", sql: "select 1 where 0", params: [], cardinality: "one", source: "queries/none.sql" });
  assert.equal(one.source, "queries/none.sql");
  assert.throws(() => one.runSync(db), /^Error: queries\/none\.sql: Expected exactly one row, got 0$/m);
  await assert.rejects(one.run(db), { message: "queries/none.sql: Expected exactly one row, got 0" });
  // A parameter's value: thrown in runSync, rejected by run, the stack's first line named too.
  const at = defineQuery<{ at: string }, unknown, "many", "postgres">({ dialect: "postgres", ...handWritten("select :at::timestamptz as at", "postgres"), inputs: { at: { type: pgType("timestamptz") } }, source: "at.sql" });
  const rejected = await at.run(pgPool(async () => ({ rows: [] })), { at: "2026-10-12 19:06:48" }).then(() => undefined, (e: Error) => e);
  assert.ok(rejected instanceof TypeError);
  assert.match(rejected.message, /^at\.sql: Parameter "at" is a timestamptz/);
  assert.match(rejected.stack!, /^TypeError: at\.sql: Parameter "at"/);
  const viaWith = await at.with(pgPool(async () => ({ rows: [] })))({ at: new Date() as never }).then(() => undefined, (e: Error) => e);
  assert.match(viaWith!.stack!, /^TypeError: at\.sql: Parameter "at" is a timestamptz, which takes the instant as a string/);
  // A column's value Reylo cannot give its kind.
  const truth = defineQuery<{}, unknown, "many", "sqlite">({ dialect: "sqlite", sql: "select 2 as b", params: [], columns: [["b", "bool"]], source: "truth.sql" });
  assert.throws(() => truth.runSync(db), (e: Error) => e instanceof TypeError && /^truth\.sql: Column "b" is a boolean/.test(e.message));
  await assert.rejects(truth.run(db), (e: Error) => /^truth\.sql: Column "b" is a boolean/.test(e.message));
  // The driver's own error passes through as it is.
  const insert = defineQuery<{ email: string }, unknown, "none", "sqlite">({ dialect: "sqlite", ...handWritten("insert into users (email) values (:email)", "sqlite"), cardinality: "none", source: "insert.sql" });
  insert.runSync(db, { email: "ada@example.com" });
  assert.throws(() => insert.runSync(db, { email: "ada@example.com" }), (e: Error) => /^UNIQUE constraint failed/.test(e.message));
  await assert.rejects(insert.run(db, { email: "ada@example.com" }), (e: Error) => /^UNIQUE constraint failed/.test(e.message));
  // A query defined by hand, with no file, keeps its messages as they are.
  const bare = defineQuery<{}, unknown, "one", "sqlite">({ dialect: "sqlite", sql: "select 1 where 0", params: [], cardinality: "one" });
  assert.equal(bare.source, undefined);
  assert.throws(() => bare.runSync(db), { message: "Expected exactly one row, got 0" });
});

// A SQLite-backed Durable Object's ctx.storage.sql, as workerd's answers
// (lab/driver-matrix/probes/durable-object.mjs): exec() runs at once and returns a cursor; a BigInt
// binding throws; an INTEGER comes back as a number, rounded past 2^53; a BLOB as an ArrayBuffer.
function durableObjectSql(db: DatabaseSync) {
  return {
    exec(sql: string, ...bindings: unknown[]) {
      if (bindings.some((b) => typeof b === "bigint")) throw new TypeError("Cannot convert a BigInt value to a number");
      const st = db.prepare(sql);
      st.setReadBigInts(true);
      const rows = st.all(...(bindings as never[])).map((row) =>
        Object.fromEntries(Object.entries(row).map(([k, v]) => [k, typeof v === "bigint" ? Number(v) : v instanceof Uint8Array ? v.slice().buffer : v])),
      );
      return { toArray: () => rows, columnNames: rows.length ? Object.keys(rows[0]!) : [] };
    },
    get databaseSize() {
      return 4096;
    },
  };
}

test("a Durable Object's ctx.storage.sql: runSync and run take it, its values given their kinds", async () => {
  const db = new DatabaseSync(":memory:");
  db.exec("create table items (id integer primary key, n integer, big bigint, data blob, flag boolean, doc json)");
  const sql = durableObjectSql(db);
  const insert = defineQuery<{ n: bigint; big: bigint; data: Uint8Array; flag: boolean; doc: unknown }, { id: number }, "one", "sqlite">({
    dialect: "sqlite",
    ...handWritten("insert into items (n, big, data, flag, doc) values (:n, :big, :data, :flag, :doc) returning id", "sqlite"),
    cardinality: "one",
    inputs: { big: { type: liteType("int8") } },
    columns: [["id", "int"]],
  });
  const select = defineQuery<{ id: number }, unknown, "one", "sqlite">({
    dialect: "sqlite",
    ...handWritten("select n, big, data, flag, doc from items where id = :id", "sqlite"),
    cardinality: "one",
    columns: [["n", "int"], ["big", "int8"], ["data", "bytes"], ["flag", "bool"], ["doc", "json"]],
  });
  // A BigInt a number holds goes as that number; one past 2^53 to a BIGINT column as its digits.
  const { id } = insert.runSync(sql, { n: 5n, big: 2n ** 53n + 1n, data: new Uint8Array([1, 2]), flag: true, doc: '{"a":1}' });
  assert.equal(id, 1);
  assert.deepEqual({ ...db.prepare("select n, cast(big as text) as big, typeof(big) as t, flag from items").get() }, { n: 5, big: "9007199254740993", t: "integer", flag: 1 });
  // Read back, that BIGINT comes as a rounded number, which Reylo refuses rather than return.
  assert.throws(() => select.runSync(sql, { id }), /Column "big" is a 64-bit integer, and the driver already rounded its value/);
  const second = await insert.run(sql, { n: 6n, big: 7n, data: new Uint8Array([3]), flag: false, doc: "[]" });
  assert.deepEqual(await select.run(sql, second), { n: 6, big: 7n, data: new Uint8Array([3]), flag: false, doc: [] });
  assert.deepEqual(select.runSync(sql, second), { n: 6, big: 7n, data: new Uint8Array([3]), flag: false, doc: [] });
  // A BigInt past 2^53 anywhere else is refused before it reaches exec().
  assert.throws(() => insert.runSync(sql, { n: 2n ** 53n, big: 1n, data: new Uint8Array(), flag: true, doc: "1" }), /^TypeError: A Durable Object's SQL storage binds no BigInt, and 9007199254740992 is past 2\^53 - 1/);
  // A write without returning gives no rows.
  const touch = defineQuery<{}, unknown, "none", "sqlite">({ dialect: "sqlite", sql: "update items set n = n + 1", params: [], cardinality: "none" });
  assert.equal(touch.runSync(sql), undefined);
  assert.equal((db.prepare("select sum(n) as s from items").get() as { s: number }).s, 13);
});

