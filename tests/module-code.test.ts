import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { moduleCode, moduleImports, type ModuleInput } from "../src/loader.ts";
import { withBases, type EngineType } from "../src/engine-type.ts";
import { array, field, pg, record } from "./descriptors.ts";

// Statements' analyses as the engine gave them, each with the project's settings, and the module a
// build step wrote for it, held character for character: Postgres with a decimal codec and its
// library, a JSON column that may hold NaN, a lone value, a structured insert, and a total order
// with nested arrays and no sqlcommenter comment; MySQL's structured insert with the lists it
// writes again, and a cast beside a typed JSON parameter; SQLite.
const FIXTURES: { name: string; input: ModuleInput; code: string }[] = JSON.parse(readFileSync(new URL("./module-code.json", import.meta.url), "utf8"));

test("a module is its imports, its exports and its query's definition, each field written as it was", () => {
  assert.equal(FIXTURES.length, 8);
  for (const { name, input, code } of FIXTURES) assert.equal(moduleCode(input), code, name);
});

test("a Postgres module imports its rarer types where a column or a parameter holds one, a structured parameter's money included, and nowhere else", () => {
  const template = FIXTURES.find((f) => f.name.startsWith("postgres"))!.input;
  const typed = (columns: EngineType[], params: { type: EngineType; members?: { written: string }[] }[] = []) =>
    moduleImports({ ...template, codecs: {}, analysis: { ...template.analysis, columns: columns.map((type, i) => ({ name: `c${i}`, type })), params: params.map((p, i) => ({ name: `p${i}`, ...p })) } as ModuleInput["analysis"] }).typed;
  for (const name of ["point", "box", "int4range", "int4multirange", "money", "hstore"]) {
    assert.equal(typed([pg(name)]), true, name);
    assert.equal(typed([array(pg(name))]), true, `${name}[]`);
    assert.equal(typed([], [{ type: pg(name) }]), true, `a ${name} parameter`);
  }
  assert.equal(typed([record([field("a", pg("int4"))])]), true, "a row value");
  for (const name of ["int4", "text", "timestamptz", "interval", "jsonb", "bytea", "uuid", "numeric"]) assert.equal(typed([pg(name)], [{ type: pg(name) }]), false, name);
  // An array of a domain over an array type is read without them, and written as each element's literal with them.
  const ints = withBases(array(array(pg("int4"), true, "public.ints"), true, "public._ints"), { "public.ints": "_int4" });
  assert.equal(typed([ints]), false);
  assert.equal(typed([], [{ type: ints }]), true);
  // One over box[], whose elements a semicolon separates, is read as text, and still written as each element's literal.
  const boxes = withBases(array(array(pg("box"), true, "public.boxes"), true, "public._boxes"), { "public.boxes": "_box" });
  assert.equal(typed([boxes]), false);
  assert.equal(typed([], [{ type: boxes }]), true);
  // A structured parameter is written by checks, but its money is checked against the session's locale first.
  const rows = (type: EngineType) => [{ type: array(record([field("amount", type)])), members: [{ written: "amount" }] }];
  assert.equal(typed([], rows(pg("money"))), true);
  assert.equal(typed([], rows(pg("text"))), false);
});

test("a module imports each piece its parameters and columns need, and no other: the value checks by its parameters' kinds, and the hold of an array column to its dimensions", () => {
  const template = FIXTURES.find((f) => f.name.startsWith("postgres"))!.input;
  const of = (columns: EngineType[], params: EngineType[] = [], dialect: ModuleInput["dialect"] = "postgres", allowNestedArrays = false) =>
    moduleImports({ ...template, dialect, allowNestedArrays, codecs: {}, analysis: { ...template.analysis, columns: columns.map((type, i) => ({ name: `c${i}`, type })), params: params.map((type, i) => ({ name: `p${i}`, type })) } as ModuleInput["analysis"] }).pieces.filter((p) => /Check$|^arrayDimensions$/.test(p));
  assert.deepEqual(of([pg("int4")], [pg("int4"), pg("text")]), []);
  assert.deepEqual(of([array(pg("int4"))]), ["arrayDimensions"]);
  assert.deepEqual(of([array(pg("int4"))], [], "postgres", true), [], "under allow_nested_arrays an array of no JSON nests freely");
  assert.deepEqual(of([array(pg("jsonb"))], [], "postgres", true), ["arrayDimensions"]);
  // A column a later one of its name replaces is never returned, so its array is held to nothing; the last one's is.
  const shadow = (columns: [string, EngineType][]) => moduleImports({ ...template, dialect: "postgres", allowNestedArrays: false, codecs: {}, analysis: { ...template.analysis, columns: columns.map(([name, type]) => ({ name, type })), params: [] } as ModuleInput["analysis"] }).pieces.includes("arrayDimensions");
  assert.equal(shadow([["v", array(pg("int4"))], ["v", pg("int4")]]), false, "an array a later column of its name hides");
  assert.equal(shadow([["v", pg("int4")], ["v", array(pg("int4"))]]), true, "the last column of its name, an array");
  assert.deepEqual(of([], [pg("timestamptz")]), ["timeCheck"]);
  assert.deepEqual(of([], [array(pg("date"))]), ["timeCheck"]);
  assert.deepEqual(of([], [pg("bytea")]), ["binaryCheck"]);
  assert.deepEqual(of([], [pg("float8")]), ["nonFiniteCheck"]);
  assert.deepEqual(of([], [pg("numeric")]), ["nonFiniteCheck"]);
});

test("a Postgres module with an array column and no hold of its dimensions is refused when it's defined, before its statement can run", async () => {
  const { definePostgresQuery } = await import("../src/index.ts");
  const { pgDriver } = await import("../src/decode.ts");
  const def = { sql: "insert into t (tags) values ('{a}') returning tags", params: [], cardinality: "one" as const, columns: [["tags", "text[]"]] as const, readers: {}, drivers: [pgDriver], source: "t.sql" };
  assert.throws(() => definePostgresQuery(def as never), { name: "TypeError", message: /^t\.sql: This query needs arrayDimensions, which holds each array column to its dimensions, which its module doesn't pass/ });
  // Under allow_nested_arrays, an array of no JSON nests freely and needs none.
  definePostgresQuery({ ...def, nestedArrays: true } as never);
  // Nor does an array a later column of its name hides.
  definePostgresQuery({ ...def, columns: [["tags", "text[]"], ["tags", "text"]] } as never);
});
