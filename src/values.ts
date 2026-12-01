// How Reylo represents a SQL value in JavaScript: one table, which the type renderer
// (src/render.ts) and the run time's decoders (src/decode.ts, src/decode-mysql.ts,
// src/decode-sqlite.ts) all read, so that the type a module declares and the value `run` returns
// cannot drift apart. Reylo sets every value's type itself, on every driver, whatever the app
// configured its driver to return: one representation per SQL type.
//
// A value's representation is its kind, which the build writes into the module for each output
// column (`columns`, as `[name, kind]`): `bool` is a boolean; `int` and `float` a number; `int8` a
// BigInt; `decimal` the exact decimal text; `money` a Postgres `money`'s exact decimal text too; `date` the text `YYYY-MM-DD`; `timestamp` the server's
// wall-clock text with `T` between the date and the time (a year of either outside 0000–9999 in
// ISO 8601's extended form, `+012345` or `-000001` for 2 BC); `timestamptz` the instant's ISO 8601 text
// in UTC, with `Z` and the server's fraction; `interval` an ISO 8601 duration with its sign in
// front; `json` the parsed value; `bytes` a Uint8Array (a Buffer is one); `vector` pgvector's
// `vector` or `halfvec` as an array of its numbers; `hstore` an hstore's keys as an object, each
// value a string or null; `text` the server's text, which every other type is (time, uuid, an
// enum's label, a row value whose fields are not known); `unknown` whatever the driver gives (a
// SQLite column with no declared type); `geometry` a MySQL GEOMETRY's bytes, which a driver may parse unless asked for them; `(…)` a Postgres row value of known fields as an object
// of them, each field listed as `[name, kind]` (`(["id","int8"],["name","text"])`); `point`,
// `line`, `lseg`, `box`, `path`, `polygon` and `circle` Postgres's geometric types as objects of
// their fields, as the type descriptor gives them; and `range:k` and `multirange:k` a range of `k`
// as an object of its bounds and a multirange as an array of them. `k[]` is an array of `k`, a NULL
// element `null`; `{k}` one whole array of kind `k` standing as an element of another, which
// Postgres writes as its own quoted text (an array of a domain over an array type, `{int[]}[]`);
// and `a|b` either (a MySQL expression whose type the bound value decides). No kind
// is a JavaScript Date. An array's text separates its elements with a comma, or with its element
// type's own delimiter (`:` for PostGIS's `geometry`), which a column carries beside its kind.
//
// This module runs in every generated module's process, so it names no Node type: a Buffer is
// reached through `globalThis` where one exists.
import { bareName, holdsWholeArrays, isMysqlSet, type EngineType } from "./engine-type.ts";
import type { AnyClient, QueryModule } from "./execute.ts";
import { lastOfEach } from "./row.ts";

export type Dialect = "postgres" | "mysql" | "sqlite" | "clickhouse";

/** A scalar value's representation. */
export type ScalarKind = "bool" | "int" | "float" | "int8" | "decimal" | "money" | "text" | "date" | "timestamp" | "timestamptz" | "interval" | "json" | "bytes" | "vector" | "hstore" | Geometric | "enum" | "set" | "geometry" | "unknown";
/** Postgres's built-in geometric types, each an object of its fields (`point` is `{ x, y }`). */
export type Geometric = "point" | "line" | "lseg" | "box" | "path" | "polygon" | "circle";
/**
 * What an object holds under a name, for a parameter or a row's member read by its name: its own
 * value, or one it inherits as data, as an instance of a class with getters gives. An inherited
 * function is no value (`constructor` and `toString`, which every object answers), and neither is
 * the prototype that `__proto__` reads: such a name the object does not hold is left out.
 */
export function given(from: Record<string, unknown>, name: string): unknown {
  const v = from[name];
  return v !== undefined && (typeof v === "function" || name === "__proto__") && !Object.hasOwn(from, name) ? undefined : v;
}

/** A column's kind as a module carries it: a scalar kind, `k[]` for an array of `k`, `{k}` for a whole array of kind `k` standing as an element, `a|b` for either, `(…)` for a Postgres row value of the fields it lists, `range:k` and `multirange:k` for a range of `k` and a multirange. */
export type Kind = string;
/** The output columns a module carries, in the statement's order; an array's `delimiter` where it is not a comma, or on ClickHouse, which has none, the column's type as the server names it. */
export type Columns = readonly (readonly [name: string, kind: Kind, delimiter?: string])[];

/**
 * What the run time reads inside a document a statement builds (src/render.ts, `jsonNumbers`):
 * where it holds a float or a decimal that may be NaN or an infinity, which Postgres writes there
 * as text, `true` for such a value; where it holds an integer wider than a double holds exactly,
 * `"integer"`, or `"unsigned"` for an unsigned one; for an array, `items` for its elements (`false` where they need nothing), the first
 * of them by place in `elements` where they differ, through nested arrays where `deep`, and `flat`
 * where it is a Postgres array held to one level; and `keys` for an object's fields, `others` for
 * every key they don't name.
 */
export type JsonNumbers =
  | true
  | "integer"
  | "unsigned"
  | { readonly items: JsonNumbers | false; readonly elements?: readonly (JsonNumbers | null)[]; readonly deep?: true; readonly flat?: true }
  | { readonly keys: readonly (readonly [key: string, at: JsonNumbers])[]; readonly others?: JsonNumbers };

/**
 * The JSON columns of a row whose non-finite numbers `.run()` gives as numbers: each name's last
 * column, the one a row keeps (src/row.ts), where its mask, by position beside `columns`, has any.
 */
export function rowMasks(columns: Columns, nonFinite: readonly (JsonNumbers | null)[]): (readonly [name: string, at: JsonNumbers])[] {
  const last = new Map<string, JsonNumbers | null>();
  columns.forEach(([name], i) => last.set(name, nonFinite[i] ?? null));
  return [...last].flatMap(([name, at]) => (at === null ? [] : [[name, at] as const]));
}

/** An integer inside a document that JSON.parse may have rounded, and where it stands, built up as the walk returns. */
class Rounded {
  readonly value: number;
  readonly path: string[] = [];
  constructor(value: number) {
    this.value = value;
  }
}

/**
 * The widest value a signed and an unsigned 64-bit integer hold, as doubles: a number past it inside
 * a document is a float, which JSON.parse reads exactly, as a non-STRICT SQLite INTEGER column may
 * store one.
 */
const SIGNED_64 = 2 ** 63;
const UNSIGNED_64 = 2 ** 64;

/**
 * A parsed JSON value with the text Postgres writes for each non-finite float or decimal at
 * `at`, `"NaN"`, `"Infinity"` or `"-Infinity"`, as that number, in place: JSON has no number for
 * one, and a float outside a document is one already. A Postgres array there is written with as
 * many levels as its value has, which Postgres doesn't hold to the one its type has, so one of
 * more is refused, naming `column`, as `withinDimensions` refuses a column's. So is a number past
 * 2^53 - 1 where a 64-bit integer stands, which JSON.parse may already have rounded to it: a column
 * of the integer is an exact BigInt, and a number refuses such a value rather than round it.
 */
export function numbersInJson(v: unknown, at: JsonNumbers, column = ""): unknown {
  try {
    return read(v, at, column);
  } catch (e) {
    if (!(e instanceof Rounded)) throw e;
    const where = e.path.length ? ` at /${e.path.reverse().join("/")}` : "";
    throw new DecodeError(`Column "${column}" holds, inside its JSON${where}, the integer ${BigInt(e.value)}, which is ${e.value < 0 ? "below -(2^53 - 1)" : "past 2^53 - 1"}, where JSON.parse rounds a number, so it may have been another one. Write it into the document as text and read that with BigInt().`);
  }
}

function read(v: unknown, at: JsonNumbers, column: string): unknown {
  if (at === true) return v === "NaN" ? NaN : v === "Infinity" ? Infinity : v === "-Infinity" ? -Infinity : v;
  if (at === "integer" || at === "unsigned") {
    if (typeof v === "number" && Math.abs(v) > Number.MAX_SAFE_INTEGER && Math.abs(v) <= (at === "integer" ? SIGNED_64 : UNSIGNED_64)) throw new Rounded(v);
    return v;
  }
  if (v === null || typeof v !== "object") return v;
  if ("items" in at) {
    if (!Array.isArray(v)) return v;
    if (at.flat === true && v.some(Array.isArray)) {
      throw new DecodeError(`Column "${column}" holds, inside its JSON, a Postgres array of more than one dimension, and its type has one: Reylo types a Postgres array with one dimension, which Postgres doesn't enforce. Write to_jsonb(<the array>) into the document to read it as JSON, or set allow_nested_arrays: true in .reylo.yaml to type it at any depth.`);
    }
    const { items, elements = [] } = at;
    if (items === false && !elements.length) return v;
    // A Postgres array nests to any depth, each level an array; where its element is a JSON array
    // as well, an array is read as the element, since the two cannot be told apart.
    const nested = at.deep === true && !(typeof items === "object" && "items" in items);
    for (let i = 0; i < v.length; i++) {
      const inner = i < elements.length ? elements[i]! : items;
      if (inner === null || inner === false) continue;
      try {
        v[i] = nested && Array.isArray(v[i]) ? read(v[i], at, column) : read(v[i], inner, column);
      } catch (e) {
        if (e instanceof Rounded) e.path.push(String(i));
        throw e;
      }
    }
    return v;
  }
  const o = v as Record<string, unknown>;
  const named = new Set<string>();
  const each = (key: string, inner: JsonNumbers) => {
    let value: unknown;
    try {
      value = read(o[key], inner, column);
    } catch (e) {
      if (e instanceof Rounded) e.path.push(key.replace(/~/g, "~0").replace(/\//g, "~1"));
      throw e;
    }
    // `__proto__` is an own key JSON.parse made, which an assignment would not reach.
    if (key === "__proto__") Object.defineProperty(o, key, { value, writable: true, enumerable: true, configurable: true });
    else o[key] = value;
  };
  for (const [key, inner] of at.keys) {
    named.add(key);
    if (Object.prototype.hasOwnProperty.call(o, key)) each(key, inner);
  }
  if (at.others !== undefined) for (const key of Object.keys(o)) if (!named.has(key)) each(key, at.others);
  return v;
}

/** JSON text the writer puts in as it is (src/rows.ts: a 64-bit integer's digits, a float's -0 or infinity). */
export class RawJson {
  readonly text: string;
  constructor(text: string) {
    this.text = text;
  }
}

/**
 * A value as the JSON text the database reads, written as JSON.stringify writes it (each value's
 * `toJSON()` read, a key whose value is undefined left out) but for the numbers JSON.stringify
 * writes as null or 0, the inverse of `numbersInJson`. -0 keeps its sign: `-0` on Postgres, which a
 * `json` value keeps as written (`jsonb` holds no -0), and `-0e0` on MySQL and SQLite, whose JSON
 * reads `-0` as the integer 0. An infinity goes in on SQLite as a number past a double's range, as
 * SQLite writes one. NaN, and an infinity on Postgres and MySQL, whose JSON holds no number for
 * one, are refused through `fail`, with the place in the value where each stands (`at /n`, after
 * `at`), rather than stored as null.
 */
export function writeJson(v: unknown, dialect: Dialect, fail: (message: string) => never, at = ""): string | undefined {
  const special = (n: unknown): n is number => typeof n === "number" && (!Number.isFinite(n) || Object.is(n, -0));
  // One pass of JSON.stringify, each such number written as its own text with JSON.rawJSON, so that
  // each value's `toJSON()` and getters are read once. The replacer sees a value after its
  // `toJSON()` and before a boxed number is unboxed, and each object's place is kept for a refusal.
  // An app's `BigInt.prototype.toJSON` runs before any replacer sees the BigInt it turns into text
  // or a rounded number, so then the value is written by the algorithm below, which reads each
  // property once and a BigInt before its toJSON().
  // Found by its property, its own or one it inherits, whose getter runs only when JSON.stringify reads it.
  const bigintHook = "toJSON" in BigInt.prototype;
  if (rawJson !== undefined && !bigintHook) {
    const places = new WeakMap<object, string>();
    return JSON.stringify(v, function (this: object, key: string, x: unknown) {
      const parent = places.get(this);
      const place = parent === undefined ? at : `${parent}/${key.replace(/~/g, "~0").replace(/\//g, "~1")}`;
      // A BigInt as its digits, as it stands or as a value's own toJSON() returns it.
      if (typeof x === "bigint") return rawJson(bigintText(x, place, dialect, fail));
      if (x !== null && typeof x === "object") places.set(x, place);
      // JSON.rawJSON takes a primitive's text alone, so a document's is read back, each number and
      // string as its own text.
      if (x instanceof RawJson) return JSON.parse(x.text, (_k, y: unknown, context?: { source?: string }) => ((typeof y === "number" || typeof y === "string") && context?.source !== undefined ? rawJson(context.source) : typeof y === "number" ? rawJson(String(y)) : y));
      const n = x instanceof Number ? Number(x) : x;
      return special(n) ? rawJson(jsonNumber(n, place, dialect, fail)) : x;
    });
  }
  // Without JSON.rawJSON, JSON.stringify's own text where no such number is in the value; else the
  // value written again by its algorithm, which reads each `toJSON()` a second time.
  let found = bigintHook;
  const plain = found
    ? undefined
    : JSON.stringify(v, (_key: string, x: unknown) => {
        if (typeof x === "bigint") {
          found = true;
          return null;
        }
        if (x instanceof RawJson || special(x instanceof Number ? Number(x) : x)) found = true;
        return x;
      });
  return found ? jsonOf("", v, at, (n, place) => (typeof n === "bigint" ? bigintText(n, place, dialect, fail) : jsonNumber(n, place, dialect, fail))) : plain;
}

/** The 64-bit integers MySQL and SQLite read from JSON as integers: SQLite's signed ones, and MySQL's signed and unsigned ones. */
const JSON_INTEGERS: Partial<Record<Dialect, readonly [bigint, bigint]>> = {
  sqlite: [-(BigInt(2) ** BigInt(63)), BigInt(2) ** BigInt(63) - BigInt(1)],
  mysql: [-(BigInt(2) ** BigInt(63)), BigInt(2) ** BigInt(64) - BigInt(1)],
};

/** A BigInt inside a document as its digits (`writeJson`), which a schema's `integer` takes (src/json-schema.ts); on MySQL and SQLite, one their JSON reads as a float is refused through `fail`. */
function bigintText(n: bigint, at: string, dialect: Dialect, fail: (message: string) => never): string {
  const range = JSON_INTEGERS[dialect];
  if (range !== undefined && (n < range[0] || n > range[1])) return fail(`${at ? `at ${at} ` : ""}is the BigInt ${n}, which ${dialect === "sqlite" ? "SQLite" : "MySQL"} reads from JSON as a float: its 64-bit integers run from ${range[0]} to ${range[1]}.`);
  return String(n);
}

/** JSON.rawJSON, which JSON.stringify writes as its text, where the runtime has it (Node 21 and later, Bun, Deno, workerd). */
const rawJson = (JSON as { rawJSON?: (text: string) => unknown }).rawJSON;

/** A number inside a document as the database reads it (`writeJson`). */
function jsonNumber(n: number, at: string, dialect: Dialect, fail: (message: string) => never): string {
  if (Object.is(n, -0)) return dialect === "postgres" ? "-0" : "-0e0";
  if (Number.isFinite(n)) return String(n);
  if (dialect === "sqlite" && !Number.isNaN(n)) return n > 0 ? "9e999" : "-9e999";
  return fail(`${at ? `at ${at} ` : ""}is ${n}, which ${dialect === "mysql" ? "MySQL holds no value" : dialect === "sqlite" ? "SQLite holds no value" : "JSON holds no number"} for: write null or a string in its place.`);
}

/**
 * JSON.stringify's algorithm (SerializeJSONProperty), each number and BigInt written by `number` and each
 * place named by its JSON Pointer, `at`, for a runtime without JSON.rawJSON. It runs on a value
 * JSON.stringify has written once already (`writeJson`), which has thrown on a BigInt or a cycle.
 */
function jsonOf(key: string, value: unknown, at: string, number: (n: number | bigint, at: string) => string): string | undefined {
  if (value !== null && (typeof value === "object" || typeof value === "function")) {
    const toJSON = (value as { toJSON?: unknown }).toJSON;
    if (typeof toJSON === "function") value = Reflect.apply(toJSON, value, [key]);
  }
  if (value instanceof RawJson) return value.text;
  if (value instanceof Number) value = Number(value);
  else if (value instanceof String) value = String(value);
  // A boxed boolean is the one it holds, as JSON.stringify reads it, whatever its valueOf() says.
  else if (value instanceof Boolean) value = Boolean.prototype.valueOf.call(value);
  else if (isRawJson(value)) return value.rawJSON;
  if (typeof value === "number" || typeof value === "bigint") return number(value, at);
  if (value === null || typeof value !== "object") return JSON.stringify(value);
  const o = value as Record<string, unknown>;
  if (Array.isArray(value)) return `[${Array.from({ length: value.length }, (_, i) => jsonOf(String(i), o[i], `${at}/${i}`, number) ?? "null").join(",")}]`;
  return `{${Object.keys(o)
    .flatMap((k) => {
      const text = jsonOf(k, o[k], `${at}/${k.replace(/~/g, "~0").replace(/\//g, "~1")}`, number);
      return text === undefined ? [] : [`${JSON.stringify(k)}:${text}`];
    })
    .join(",")}}`;
}

/** A value `JSON.rawJSON()` made, which JSON.stringify writes as its text. */
function isRawJson(v: unknown): v is { rawJSON: string } {
  const is = (JSON as { isRawJSON?: (v: unknown) => boolean }).isRawJSON;
  return typeof is === "function" && is(v);
}

/** The TypeScript type of each scalar kind: what a value of that kind is at run time. */
const TS_TYPE: Readonly<Record<ScalarKind, string>> = {
  bool: "boolean",
  int: "number",
  float: "number",
  int8: "bigint",
  decimal: "string",
  money: "string",
  text: "string",
  date: "string",
  timestamp: "string",
  timestamptz: "string",
  interval: "string",
  // Any JSON value, the type `reylo` exports (src/render.ts).
  json: "Json",
  bytes: "Uint8Array",
  vector: "number[]",
  hstore: "Record<string, string | null>",
  // The geometric types' fields, as the type descriptor names them (engine/postgres pgtypes.rs).
  point: "{ x: number; y: number }",
  line: "{ a: number; b: number; c: number }",
  lseg: "{ x: number; y: number }[]",
  box: "{ high: { x: number; y: number }; low: { x: number; y: number } }",
  path: "{ closed: boolean; points: { x: number; y: number }[] }",
  polygon: "{ x: number; y: number }[]",
  circle: "{ center: { x: number; y: number }; radius: number }",
  // A MySQL ENUM's label, whose union its descriptor says (src/render.ts).
  enum: "string",
  // A MySQL SET's members, which MySQL keeps once each, in the order the column declares them.
  set: "Set<string>",
  // A GEOMETRY's bytes, `unknown` as the type of a value its WKB alone describes.
  geometry: "unknown",
  unknown: "unknown",
};

/**
 * The kind of a Postgres base type by its catalog name, for a value whose type a driver names
 * (src/decode.ts; a value the engine typed takes its kind from its descriptor, `columnKind`). Every
 * type not named here is its text: Reylo owns every oid, so the driver never parses one (an enum's label, `time`,
 * `uuid`, `xml`); a range and a row value take their kinds from their oids or their
 * descriptors (src/decode.ts). pgvector's `vector` and `halfvec`, and an
 * `hstore`, are extensions' types, named by their names as every created type is.
 */
const SQL_KINDS: Readonly<Record<string, ScalarKind>> = {
  bool: "bool",
  int2: "int",
  int4: "int",
  oid: "int",
  float4: "float",
  float8: "float",
  int8: "int8",
  numeric: "decimal",
  money: "money",
  date: "date",
  timestamp: "timestamp",
  timestamptz: "timestamptz",
  interval: "interval",
  json: "json",
  jsonb: "json",
  bytea: "bytes",
  vector: "vector",
  halfvec: "vector",
  hstore: "hstore",
  point: "point",
  line: "line",
  lseg: "lseg",
  box: "box",
  path: "path",
  polygon: "polygon",
  circle: "circle",
};

/**
 * The kind of a Postgres type by its catalog name, which the run time decodes an array's elements
 * by where a driver names their type (src/decode.ts): every type not named above is its text.
 */
export function scalarKind(name: string): Kind {
  return SQL_KINDS[name] ?? "text";
}

/** Whether a SQLite declared type names a 64-bit integer: `BIGINT`, `INT8` or `UNSIGNED BIG INT`, a size after it ignored (engine/sqlite `is_int8_declared`). */
function sqliteWide(declared: string): boolean {
  const base = declared.split("(")[0]!.trim().toLowerCase().split(/\s+/).join(" ");
  return base === "bigint" || base === "int8" || base === "unsigned big int";
}

/** SQLite's affinity of a declared type, by its five rules (engine/sqlite `affinity`). */
function sqliteAffinity(declared: string): "integer" | "text" | "blob" | "real" | "numeric" {
  const d = declared.toUpperCase();
  if (d.includes("INT")) return "integer";
  if (d.includes("CHAR") || d.includes("CLOB") || d.includes("TEXT")) return "text";
  if (d.includes("BLOB") || d === "") return "blob";
  if (d.includes("REAL") || d.includes("FLOA") || d.includes("DOUB")) return "real";
  return "numeric";
}

/**
 * The kind of a SQLite value the engine traced to a column's declared type, by that type's name:
 * a BOOLEAN's a truth value, an integer's a number or, declared 64 bits wide, a BigInt, and a
 * NUMERIC's whichever storage class the row stored. A client reads SQLite's declared type, which
 * the store does not enforce, and refuses a value it does not admit (src/decode-sqlite.ts).
 */
function sqliteDeclaredKind(declared: string): Kind {
  const d = declared.trim();
  if (/^bool(ean)?$/i.test(d)) return "bool";
  switch (sqliteAffinity(d)) {
    case "integer": return sqliteWide(d) ? "int8" : "int";
    case "real": return "float";
    case "text": return "text";
    case "blob": return "bytes";
    case "numeric": return "int|float|text";
  }
}

/** Postgres's built-in geometric types, which the type descriptor structures as records (`lseg` and `polygon` as arrays of points) and names with no schema, as it names every built-in type. */
const GEOMETRIC: ReadonlySet<string> = new Set<Geometric>(["point", "line", "lseg", "box", "path", "polygon", "circle"]);
/** The geometric type a descriptor is, by its whole name: a created type of the same name is named with its schema. */
const geometric = (t: EngineType): Geometric | undefined => ("label" in t && t.label !== undefined && GEOMETRIC.has(t.label) ? (t.label as Geometric) : undefined);

/** A Postgres row value's kind: `(…)`, each field `[name, kind]`, and an array field's delimiter third where it is not a comma. */
export const isRowKind = (kind: Kind): boolean => kind.startsWith("(");
const rowFieldsCache = new Map<Kind, Columns>();
/** The fields a row value's kind lists, in order. */
export function rowFields(kind: Kind): Columns {
  let fields = rowFieldsCache.get(kind);
  if (fields === undefined) rowFieldsCache.set(kind, (fields = JSON.parse(`[${kind.slice(1, -1)}]`) as Columns));
  return fields;
}

/** What separates the elements of an array of `element` in Postgres's text: its type's `typdelim`, `;` for a box and `:` for PostGIS's types. */
export function delimiterOf(element: EngineType): string | undefined {
  if (geometric(element) === "box") return ";";
  return element.kind === "geometry" && (bareName(element) === "geometry" || bareName(element) === "geography") ? ":" : undefined;
}

/** Kinds that may each be the value's, one `a|b` kind: a BigInt absorbs a narrower integer, a BigInt either way, where no float shares the column. */
function either(kinds: Kind[]): Kind {
  const parts = [...new Set(kinds.flatMap((k) => k.split("|")))];
  const wide = parts.includes("int8") && !parts.includes("float") ? parts.filter((k) => k !== "int") : parts;
  return wide.join("|");
}

/**
 * The kind of a value of the engine's type `t`, standing in a result row (not inside a JSON
 * document): its one representation (the table above). An integer is a number up to 32 bits and a
 * BigInt past them, a time of day, an enum's label, a range and every type the run time does not
 * convert the server's text, and a structured type a driver hands over as text (a Postgres row
 * value, a bit string, an `inet`) that text. A name decides where the type is a client's
 * convention: MySQL's `tinyint(1)` and a SQLite column declared BOOLEAN are truth values, a SQLite
 * column declared BIGINT a BigInt, and pgvector's vectors and an hstore their own kinds.
 */
export function columnKind(t: EngineType, dialect: Dialect): Kind {
  const name = bareName(t);
  switch (t.kind) {
    case "boolean":
      return "bool";
    case "integer":
      if (dialect === "sqlite") return sqliteWide(name) ? "int8" : "int";
      if (dialect === "mysql" && name === "tinyint(1)") return "bool";
      return t.bits > 32 ? "int8" : "int";
    case "float":
      return "float";
    case "decimal":
      return "decimal";
    case "bytes":
      return dialect === "postgres" && (name === "macaddr" || name === "macaddr8") ? "text" : "bytes";
    case "array": {
      // A MySQL SET is a Set of its members; a distinct array elsewhere is its text.
      if (isMysqlSet(t)) return dialect === "mysql" ? "set" : "text";
      if (dialect === "postgres") {
        if (name === "vector" || name === "halfvec") return "vector";
        if (name === "bit" || name === "varbit" || name === "sparsevec") return "text";
        const shape = geometric(t);
        if (shape !== undefined) return shape;
        // An array of row values whose fields are not known is the text Postgres prints.
        const element = t.element.type;
        if (element.kind === "opaque" && bareName(element) === "record") return "text";
        // An array of whole arrays holds each as its own; one whose elements' elements another
        // delimiter separates (a domain over `box[]`) is the text Postgres prints.
        if (holdsWholeArrays(t)) {
          const inner = columnKind(element, dialect);
          return inner.endsWith("[]") && element.kind === "array" && delimiterOf(element.element.type) === undefined ? `{${inner}}[]` : "text";
        }
      }
      if (dialect === "mysql" && name === "bit") return t.size?.exact === 1 ? "bool" : "bytes";
      return `${columnKind(t.element.type, dialect)}[]`;
    }
    case "json":
      return "json";
    case "date":
      return "date";
    case "datetime":
      return "timestamp";
    case "instant":
      // A MySQL TIMESTAMP reaches the client as the session's wall-clock time.
      return dialect === "mysql" ? "timestamp" : "timestamptz";
    case "duration":
      // MySQL's TIME is its text.
      return dialect === "mysql" ? "text" : "interval";
    case "map":
      return dialect === "postgres" && name === "hstore" ? "hstore" : "unknown";
    case "union":
      // SQLite: what a declared column stores, or a number SQLite computes as an INTEGER or a REAL.
      if (dialect === "sqlite" && "label" in t && t.label !== undefined) return sqliteDeclaredKind(t.label);
      if (dialect === "postgres" && (name === "inet" || name === "cidr")) return "text";
      return either(t.members.map((m) => columnKind(m, dialect)));
    case "tagged_union":
      return "unknown";
    case "struct": {
      if (dialect !== "postgres") return "unknown";
      // A Postgres row value is an object of its fields, each decoded from its text as a column of
      // its type is.
      const shape = geometric(t);
      if (shape !== undefined) return shape;
      return `(${t.fields.map((f) => {
        const kind = columnKind(f.type, dialect);
        const delim = f.type.kind === "array" && kind.endsWith("[]") ? delimiterOf(f.type.element.type) : undefined;
        return JSON.stringify(delim === undefined ? [f.name, kind] : [f.name, kind, delim]);
      }).join(",")})`;
    }
    case "text":
      return "text";
    // One of a few values of its type: a MySQL ENUM of known labels holds one of them or `''`,
    // which the run time refuses, and any other is its type's.
    case "enum":
      return dialect === "mysql" && name === "enum" && t.type.kind === "text" && !t.values.some((v) => v.value === "") ? "enum" : columnKind(t.type, dialect);
    case "range":
    case "multirange":
      // A Postgres range is an object of its bounds, each decoded from its text as its subtype is.
      return dialect === "postgres" ? `${t.kind}:${columnKind(t.subtype, dialect)}` : "text";
    case "geometry":
      // A MySQL GEOMETRY is its bytes, which `.run()` asks each driver for.
      return dialect === "postgres" ? "text" : dialect === "mysql" ? "geometry" : "unknown";
    case "opaque":
      // A Postgres `money` is a decimal, written in the session's locale.
      if (dialect === "postgres" && name === "money") return "money";
      return dialect === "postgres" ? "text" : "unknown";
    case "unknown":
    case "tuple":
    case "table":
    case "intersection":
    case "null":
      return "unknown";
    default:
      return "text";
  }
}

/** Each parameter with its kind beside its type (`columnKind`), as a build step writes it, for a query defined by hand. */
export function withKinds<I extends Readonly<Record<string, { readonly type: EngineType; readonly kind?: Kind }>>>(inputs: I | undefined, dialect: Dialect): I | undefined {
  if (inputs === undefined) return undefined;
  return Object.fromEntries(Object.entries(inputs).map(([name, input]) => [name, input.kind === undefined ? { ...input, kind: columnKind(input.type, dialect) } : input])) as unknown as I;
}

/** The TypeScript type of a scalar kind, `a|b` as the union of both; `unknown` where any part is. */
export function kindType(kind: Kind): string {
  const parts = kind.split("|").map((k) => TS_TYPE[k as ScalarKind] ?? "unknown");
  return parts.includes("unknown") ? "unknown" : [...new Set(parts)].join(" | ");
}

// ---------------------------------------------------------------------------------------------
// The value of each kind from the server's text, as every Postgres driver but Bun.sql hands it
// over (pg, pg-promise, Neon, PGlite, and postgres.js through `.raw()`), at the server's default
// DateStyle (ISO), IntervalStyle and bytea_output, which the drivers' own parsers read too. A date
// or a timestamp written under another DateStyle is refused (`isoStyle`).

export type Decoder = (text: string) => unknown;

const identity: Decoder = (x) => x;
const number: Decoder = (x) => +x;

/**
 * A date's or timestamp's text with its year as `isoYear` writes it: Postgres writes a year past
 * 9999 with more digits (`12345-01-01`) and one before 1 AD in its own form (`0002-06-01 BC`), which
 * `Temporal.PlainDate.from` refuses, so `12345-01-01` is `+012345-01-01` and `0002-06-01 BC` is
 * `-000001-06-01`. A four-digit year after 1 BC, `infinity` and `-infinity` are left as they are.
 */
function isoDate(x: string): string {
  const dash = x.indexOf("-");
  const bc = x.endsWith(" BC");
  if (dash < 4 || (dash === 4 && !bc)) return x;
  const digits = x.slice(0, dash);
  if (!/^\d+$/.test(digits)) return x;
  return isoYear(bc ? 1 - +digits : +digits) + x.slice(dash, bc ? -3 : undefined);
}

/**
 * A date's, a timestamp's or a timestamptz's text, where it is ISO's: the year first, of four
 * digits or more, or an infinity. Under another DateStyle the server writes `04/03/2026`,
 * `04.03.2026` or `Wed Mar 04 10:00:00 2026`, which reads as another day or as none, so it is
 * refused rather than returned as the type's string.
 */
function isoStyle(x: string): string {
  if ((x.length >= 4 && digits(x, 0, 4)) || x === "infinity" || x === "-infinity") return x;
  throw new DecodeError(`The database wrote a date or a time as ${JSON.stringify(x)}, which is not ISO 8601: the connection's DateStyle is another style, set on the session, the role or the database. Reylo reads the ISO style alone, so set it there (set datestyle = 'ISO').`);
}

/**
 * A Postgres `money`'s exact decimal text, from the text the server writes in the session's
 * lc_monetary: `$1,234.56` and `-$1,234.56` in the C locale and the ones that write it alike, as en_US does. Another locale
 * writes another symbol, separators and number of digits (`1.234,56 €`), which would read as
 * another amount, so it is refused, as Prisma's Postgres driver refuses it.
 */
export function money(x: string): string {
  const m = /^(-?)\$((?:\d{1,3})(?:,\d{3})*)(\.\d+)?$/.exec(x);
  if (m !== null) return `${m[1]}${m[2]!.replaceAll(",", "")}${m[3] ?? ""}`;
  throw new DecodeError(`The database wrote a money value as ${JSON.stringify(x)}, which is not the C locale's form ($1,234.56): the connection's lc_monetary names another locale, set on the session, the role or the database. Reylo reads the C locale's alone, so set it there (set lc_monetary = 'C'), or cast the column to numeric in the statement.`);
}

/** `2026-10-20` as it is; `0002-06-01 BC` → `-000001-06-01` and `12345-01-01` → `+012345-01-01` (`isoDate`). */
const date: Decoder = (x) => isoDate(isoStyle(x));

/** `2026-10-20 10:00:00.5` → `2026-10-20T10:00:00.500000`, its year as a date's (`isoDate`) and its fraction six digits (`sixDigits`); `infinity` as written. */
const timestamp: Decoder = (x) => sixDigits(isoDate(isoStyle(x).replace(" ", "T")));

/**
 * A Postgres `timestamp`'s ISO 8601 text with a fraction of six digits, the microseconds Postgres
 * keeps, where the server writes as many as the value needs: so two of them sort as strings in the
 * order of their times. Any other text as it is.
 */
export function sixDigits(x: string): string {
  const m = /^(.*T\d\d:\d\d:\d\d)(?:\.(\d{1,6}))?$/.exec(x);
  return m === null ? x : `${m[1]}.${(m[2] ?? "").padEnd(6, "0")}`;
}

/** A fraction of a second as the server wrote it (`.5`, or none), as six digits (`.500000`). */
const micros = (fraction: string) => (fraction === "" ? ".000000" : fraction.padEnd(7, "0"));

// timestamptz in DateStyle ISO: `2026-10-20 03:03:00.123456-07`, offsets with seconds before
// standard time (`-07:52:58`), of three digits of hours under a POSIX zone (`XXX-100` writes
// `+100`), years past 9999, ` BC`. `new Date(text)`, which postgres.js and
// PGlite use, returns Invalid Date for the last three and reads year 0001 as 2001
// (wiki/driver-decoding/spike/postgres.md); and a Date holds milliseconds, not the server's
// microseconds. So Reylo moves the wall-clock time to UTC itself, in whole seconds on a day count,
// and keeps the fraction as the server wrote it.
const TSTZ = /^(\d{4,})-(\d\d)-(\d\d) (\d\d):(\d\d):(\d\d)(\.\d{1,6})?([+-])(\d\d|1\d\d)(?::(\d\d))?(?::(\d\d))?( BC)?$/;

/** Days from 1970-01-01 to a date of the proleptic Gregorian calendar, year 0 being 1 BC (Howard Hinnant's days_from_civil). */
function daysFromCivil(y: number, m: number, d: number): number {
  y -= m <= 2 ? 1 : 0;
  const era = Math.floor(y / 400);
  const yoe = y - era * 400;
  const doy = Math.floor((153 * (m + (m > 2 ? -3 : 9)) + 2) / 5) + d - 1;
  const doe = yoe * 365 + Math.floor(yoe / 4) - Math.floor(yoe / 100) + doy;
  return era * 146097 + doe - 719468;
}

/** The date `days` after 1970-01-01, the inverse of `daysFromCivil`. */
export function civilFromDays(days: number): [number, number, number] {
  const z = days + 719468;
  const era = Math.floor(z / 146097);
  const doe = z - era * 146097;
  const yoe = Math.floor((doe - Math.floor(doe / 1460) + Math.floor(doe / 36524) - Math.floor(doe / 146096)) / 365);
  const doy = doe - (365 * yoe + Math.floor(yoe / 4) - Math.floor(yoe / 100));
  const mp = Math.floor((5 * doy + 2) / 153);
  const d = doy - Math.floor((153 * mp + 2) / 5) + 1;
  const m = mp + (mp < 10 ? 3 : -9);
  return [era * 400 + yoe + (m <= 2 ? 1 : 0), m, d];
}

const pad = (n: number, width = 2) => String(n).padStart(width, "0");

/**
 * An ISO 8601 year: four digits from 0000 (1 BC) to 9999, and the extended form, a sign and six
 * digits, outside them (`+010000`, `-000001` for 2 BC), as `Temporal` reads and writes it. A year
 * past 999999, which only a Postgres `date` reaches (up to 5874897), takes the digits it needs after
 * the sign (`+5874897`): ISO 8601 leaves the number of extended digits to the parties that exchange
 * them, Temporal holds no such date in any form, and a sign keeps the rule that every year outside
 * 0000–9999 has one, which `postgresYear` reads back.
 */
export const isoYear = (y: number) => (y >= 0 && y <= 9999 ? pad(y, 4) : `${y < 0 ? "-" : "+"}${pad(Math.abs(y), 6)}`);

/**
 * A date or time parameter's text as Postgres reads it, the inverse of `isoYear` for what `run`
 * returns (the round-trip rule): Postgres 18 refuses an ISO 8601 extended year (`+010000-01-01`,
 * "time zone displacement out of range") and the year 0000 ("date/time field value out of range"),
 * and reads `10000-01-01` and a year before 1 as its own ` BC` form, year 1 − n, so `-000001` is
 * `0002 … BC` and `0000` or `+000000` is `0001 … BC`. Any other text is left as it is.
 */
export function postgresYear(text: string): string {
  const m = /^([+-]\d{6,}|0000)(-.*)$/.exec(text);
  if (m === null || /\sbc$/i.test(text)) return text;
  const year = +m[1]!;
  return year > 0 ? `${pad(year, 4)}${m[2]}` : `${pad(1 - year, 4)}${m[2]} BC`;
}

/**
 * A timestamptz's text as the instant's ISO 8601 text in UTC: `2026-10-20 10:00:00.5+02` is
 * `2026-10-20T08:00:00.500000Z`, the fraction six digits where the server writes as many as the
 * value needs, so that two instants sort as strings in the order of their times. `Temporal.Instant.from`
 * reads it. `infinity` and `-infinity` stay those words.
 */
export function instant(x: string): string {
  // The server's usual text, `YYYY-MM-DD HH:MM:SS[.f]±HH[:MM[:SS]]` with a year from 1000 to 9999,
  // is read by position, every character checked, and moved to UTC in integer arithmetic: a
  // third of the pattern's cost. Any other text (BC, a year outside those, infinity) is the
  // pattern's, and so is an instant in UTC outside those years, so that both give the same text.
  const n = x.length;
  if (n < 22 || !digits(x, 0, 4) || x.charCodeAt(0) === 48 || x.charCodeAt(4) !== 45 || !digits(x, 5, 7) || x.charCodeAt(7) !== 45 || !digits(x, 8, 10) || x.charCodeAt(10) !== 32) return instantByPattern(x);
  if (!digits(x, 11, 13) || x.charCodeAt(13) !== 58 || !digits(x, 14, 16) || x.charCodeAt(16) !== 58 || !digits(x, 17, 19)) return instantByPattern(x);
  let i = 19;
  if (x.charCodeAt(19) === 46) {
    i = 20;
    while (i < n && i < 26 && isDigit(x, i)) i++;
    if (i === 20) return instantByPattern(x);
  }
  const sign = x.charCodeAt(i);
  if (sign !== 43 && sign !== 45) return instantByPattern(x);
  const zone = n - i - 1;
  if (!(zone === 2 || (zone === 5 && x.charCodeAt(i + 3) === 58) || (zone === 8 && x.charCodeAt(i + 3) === 58 && x.charCodeAt(i + 6) === 58))) return instantByPattern(x);
  if (!digits(x, i + 1, i + 3) || (zone >= 5 && !digits(x, i + 4, i + 6)) || (zone === 8 && !digits(x, i + 7, i + 9))) return instantByPattern(x);
  const fraction = i > 19 ? x.slice(19, i) : "";
  const offset = (sign === 45 ? -1 : 1) * (two(x, i + 1) * 3600 + (zone >= 5 ? two(x, i + 4) * 60 : 0) + (zone === 8 ? two(x, i + 7) : 0));
  const seconds = daysFromCivil(two(x, 0) * 100 + two(x, 2), two(x, 5), two(x, 8)) * 86400 + two(x, 11) * 3600 + two(x, 14) * 60 + two(x, 17) - offset;
  const days = Math.floor(seconds / 86400);
  const s = seconds - days * 86400;
  // `civilFromDays`, inline, without its array.
  const z = days + 719468;
  const era = Math.floor(z / 146097);
  const doe = z - era * 146097;
  const yoe = Math.floor((doe - Math.floor(doe / 1460) + Math.floor(doe / 36524) - Math.floor(doe / 146096)) / 365);
  const doy = doe - (365 * yoe + Math.floor(yoe / 4) - Math.floor(yoe / 100));
  const mp = Math.floor((5 * doy + 2) / 153);
  const d = doy - Math.floor((153 * mp + 2) / 5) + 1;
  const mo = mp + (mp < 10 ? 3 : -9);
  const y = era * 400 + yoe + (mo <= 2 ? 1 : 0);
  if (y < 1000 || y > 9999) return instantByPattern(x);
  return `${y}-${TWO[mo]}-${TWO[d]}T${TWO[Math.floor(s / 3600)]}:${TWO[Math.floor(s / 60) % 60]}:${TWO[s % 60]}${micros(fraction)}Z`;
}

/** `00` to `99`, by number. */
const TWO = Array.from({ length: 100 }, (_, i) => pad(i));
const isDigit = (x: string, i: number) => {
  const c = x.charCodeAt(i);
  return c >= 48 && c <= 57;
};
/** Whether every character of `x` from `start` to `end` is a digit. */
function digits(x: string, start: number, end: number): boolean {
  for (let i = start; i < end; i++) if (!isDigit(x, i)) return false;
  return true;
}
/** The two digits at `i` as a number. */
const two = (x: string, i: number) => (x.charCodeAt(i) - 48) * 10 + x.charCodeAt(i + 1) - 48;

/** `instant` by the pattern, for every text: BC, any year, infinity, and text that is not a timestamptz's, returned as it is where it is ISO's (`isoStyle`). */
function instantByPattern(x: string): string {
  const m = TSTZ.exec(x);
  if (m === null) return isoStyle(x);
  const year = m[12] === undefined ? +m[1]! : 1 - +m[1]!;
  const offset = (m[8] === "-" ? -1 : 1) * (+m[9]! * 3600 + (m[10] === undefined ? 0 : +m[10] * 60) + (m[11] === undefined ? 0 : +m[11]));
  const seconds = daysFromCivil(year, +m[2]!, +m[3]!) * 86400 + +m[4]! * 3600 + +m[5]! * 60 + +m[6]! - offset;
  const days = Math.floor(seconds / 86400);
  const s = seconds - days * 86400;
  const [y, mo, d] = civilFromDays(days);
  return `${isoYear(y)}-${pad(mo)}-${pad(d)}T${pad(Math.floor(s / 3600))}:${pad(Math.floor(s / 60) % 60)}:${pad(s % 60)}${micros(m[7] ?? "")}Z`;
}

/**
 * The instant a driver already decoded to a Date (Bun.sql's timestamptz), as the same text: to the
 * millisecond, which is all a Date holds, in six digits as `instant` writes them, so that a value
 * the driver did not cut reads alike on every driver.
 */
export function instantOfDate(d: Date, column: string): string {
  validDate(d, column);
  return d.toISOString().replace(/Z$/, "000Z");
}

// interval in IntervalStyle postgres: `1 year 2 mons 3 days 04:05:06.789`. Postgres keeps three
// parts, each signed on its own: months (written as years and months), days, and a time that may
// pass 24 hours; a part after a negative one carries `+` (`-1 days +01:00:00`).
const INTERVAL = /^(?:([+-]?\d+) years? ?)?(?:([+-]?\d+) mons? ?)?(?:([+-]?\d+) days? ?)?(?:([+-]?)(\d+):(\d\d):(\d\d)(?:\.(\d+))?)?$/;

/**
 * An interval's text as an ISO 8601 duration, which `Temporal.Duration.from` reads: `1 year 2 mons
 * 3 days 04:05:06.789` is `P1Y2M3DT4H5M6.789S` and zero is `PT0S`, as Postgres writes them in
 * IntervalStyle iso_8601, and a negative interval has one sign in front, `-1 days` being `-P1D`
 * (Postgres writes `P-1D`, which ISO 8601 and Temporal refuse). An interval whose parts differ in
 * sign has no ISO 8601 form, so it keeps Postgres's, each part signed on its own: `1 mon -1 days`
 * is `P1M-1D`, which Postgres reads back and Temporal refuses. `infinity` and `-infinity` stay
 * those words.
 */
export function duration(x: string): string {
  const m = INTERVAL.exec(x);
  if (m === null || x === "") return x;
  const time = m[4] === "-" ? -1 : 1;
  // Each designator Postgres writes, its magnitude and its sign; a zero is left out.
  const parts: [designator: string, magnitude: string, sign: number][] = [];
  for (const [designator, digits] of [["Y", m[1]], ["M", m[2]], ["D", m[3]]] as const) {
    if (digits !== undefined && +digits !== 0) parts.push([designator, String(Math.abs(+digits)), digits.startsWith("-") ? -1 : 1]);
  }
  const date = parts.length;
  if (+(m[5] ?? 0) !== 0) parts.push(["H", String(+m[5]!), time]);
  if (+(m[6] ?? 0) !== 0) parts.push(["M", String(+m[6]!), time]);
  const fraction = (m[8] ?? "").replace(/0+$/, "");
  if (+(m[7] ?? 0) !== 0 || fraction !== "") parts.push(["S", `${+(m[7] ?? 0)}${fraction && `.${fraction}`}`, time]);
  if (parts.length === 0) return "PT0S";
  const negative = parts.every(([, , sign]) => sign < 0);
  const write = ([designator, magnitude, sign]: [string, string, number]) => `${sign < 0 && !negative ? "-" : ""}${magnitude}${designator}`;
  const clock = parts.slice(date).map(write).join("");
  return `${negative ? "-" : ""}P${parts.slice(0, date).map(write).join("")}${clock && `T${clock}`}`;
}

/**
 * An interval parameter's text as Postgres reads it, the inverse of `duration` for a negative
 * interval (the round-trip rule): Postgres refuses a sign before the `P` (`-P1DT2H`, as `.run()`
 * returns it and Temporal writes it), and reads each part signed instead (`P-1DT-2H`). Any other
 * text is left as it is.
 */
export function postgresInterval(text: string): string {
  const m = /^\s*([+-])(P[^+-]*)$/i.exec(text);
  if (m === null) return text;
  return m[1] === "+" ? m[2]! : m[2]!.replace(/(\d+(?:[.,]\d+)?)([YMWDHS])/gi, "-$1$2");
}

type BufferClass = { from(data: string, encoding: string): Uint8Array; isBuffer(v: unknown): boolean };
const NodeBuffer = (globalThis as { Buffer?: BufferClass }).Buffer;
// TextDecoder is a global in every runtime Reylo supports; it is typed here rather than through
// the DOM lib or Node's, which a project that type-checks Reylo's sources need not have.
const Utf8 = (globalThis as unknown as { TextDecoder: new (label?: string, options?: { ignoreBOM?: boolean }) => { decode(bytes: Uint8Array): string } }).TextDecoder;
let utf8Decoder: { decode(bytes: Uint8Array): string } | undefined;

/** UTF-8 bytes as text: a Buffer's own toString where the bytes are one, and either way a leading U+FEFF is the value's, kept. */
export function utf8(bytes: Uint8Array): string {
  return NodeBuffer?.isBuffer(bytes) ? (bytes as Uint8Array & { toString(encoding: string): string }).toString("utf8") : (utf8Decoder ??= new Utf8("utf-8", { ignoreBOM: true })).decode(bytes);
}
const fromHex = (Uint8Array as unknown as { fromHex?: (hex: string) => Uint8Array }).fromHex;

/** bytea's text: hex (`\x0102ff`, the server's default) or the escape format (`bytea_output = escape`). */
export function bytea(x: string): Uint8Array {
  if (x.charCodeAt(0) === 92 && x.charCodeAt(1) === 120) {
    const hex = x.slice(2);
    if (NodeBuffer) return NodeBuffer.from(hex, "hex");
    if (fromHex) return fromHex(hex);
    const out = new Uint8Array(hex.length / 2);
    for (let i = 0; i < out.length; i++) out[i] = parseInt(hex.slice(2 * i, 2 * i + 2), 16);
    return out;
  }
  const out: number[] = [];
  for (let i = 0; i < x.length; i++) {
    if (x[i] !== "\\") out.push(x.charCodeAt(i));
    else if (x[i + 1] === "\\") out.push(92), i++;
    else out.push(parseInt(x.slice(i + 1, i + 4), 8)), (i += 3);
  }
  return Uint8Array.from(out);
}

/**
 * An hstore's text as an object of its keys: `"a"=>"1", "b c"=>NULL` is `{ a: "1", "b c": null }`.
 * The server quotes every key and value, escapes `"` and `\` with a backslash, writes a null value
 * as a bare NULL and separates the pairs with `, `. A key such as `__proto__` is a key like any other.
 */
export function hstore(x: string): Record<string, string | null> {
  const pairs: [string, string | null][] = [];
  const n = x.length;
  let i = 0;
  const quoted = (): string => {
    let s = "";
    let from = ++i;
    while (i < n && x[i] !== '"') {
      if (x[i] === "\\") (s += x.slice(from, i)), (from = ++i);
      i++;
    }
    s += x.slice(from, i++);
    return s;
  };
  while (i < n) {
    while (x[i] === " " || x[i] === ",") i++;
    if (i >= n || x[i] !== '"') break;
    const key = quoted();
    i += 2;
    if (x[i] === '"') pairs.push([key, quoted()]);
    else (pairs.push([key, null]), (i += 4));
  }
  return Object.fromEntries(pairs);
}

/**
 * An hstore, as `.run()` returns it, in the text its input reads: each key and value quoted, `"`
 * and `\` escaped, a null value a bare NULL. A key whose value is undefined is left out, as JSON
 * leaves it out.
 */
export function hstoreText(v: object, fail: (message: string) => never): string {
  // Only a plain object's own keys are its pairs: a Map, a Set or a class instance would be written
  // as an empty hstore, so anything else is refused, its constructor named.
  const proto = Object.getPrototypeOf(v);
  if (proto !== Object.prototype && proto !== null) {
    const name = Array.isArray(v) || v instanceof Date || ArrayBuffer.isView(v) ? undefined : (v.constructor as { name?: unknown } | undefined)?.name;
    return fail(`is an hstore, an object of its keys whose values are strings or null; got ${typeof name === "string" && name ? `a ${name}` : describe(v)}.`);
  }
  const quote = (s: string) => `"${s.replace(/[\\"]/g, "\\$&")}"`;
  const pairs: string[] = [];
  for (const [key, value] of Object.entries(v)) {
    if (value === undefined) continue;
    if (value !== null && typeof value !== "string") fail(`is an hstore, whose values are strings or null, and its key ${JSON.stringify(key)} holds ${describe(value)}.`);
    pairs.push(`${quote(key)}=>${value === null ? "NULL" : quote(value)}`);
  }
  return pairs.join(", ");
}

// Postgres's geometric types from their text (geo_ops.c): a point `(x,y)`, a line `{a,b,c}`, a
// segment `[(x1,y1),(x2,y2)]`, a box `(x1,y1),(x2,y2)` with its upper right corner first, a path
// `[…]` when open and `(…)` when closed, a polygon `(…)`, a circle `<(x,y),r>`; each number as
// float8 writes it (`1.5`, `-2`, `1e+300`, `Infinity`, `NaN`), which `+` reads.
type Point = { x: number; y: number };
const POINTS = /\(([^,()]+),([^,()]+)\)/g;
const points = (x: string): Point[] => Array.from(x.matchAll(POINTS), (m) => ({ x: +m[1]!, y: +m[2]! }));

/**
 * The text of each field of a Postgres row value, `(1,"a b",,"x""y")` (record_out), null where a
 * field is empty: a field is quoted when it holds a comma, a parenthesis, a quote, a backslash or
 * white space, or is empty, and a quote inside quotes is doubled; a backslash escapes the next
 * character anywhere. `count` is the row's number of fields, since one NULL field and none both
 * print `()`.
 */
export function parseRow(text: string, count: number, ends = ",)"): (string | null)[] {
  const out: (string | null)[] = [];
  let i = 1;
  for (let f = 0; f < count; f++) {
    if (f) i++;
    if (ends.includes(text[i]!)) {
      out.push(null);
      continue;
    }
    let s = "";
    let quoted = false;
    let from = i;
    while (i < text.length) {
      const c = text[i];
      if (c === "\\") {
        s += text.slice(from, i) + (text[i + 1] ?? "");
        from = i += 2;
      } else if (c === '"') {
        s += text.slice(from, i);
        if (quoted && text[i + 1] === '"') (s += '"'), (i += 2);
        else (quoted = !quoted), i++;
        from = i;
      } else if (!quoted && ends.includes(c!)) break;
      else i++;
    }
    out.push(s + text.slice(from, i));
  }
  return out;
}

// A Postgres range: `empty`, or its two bounds between `[` or `(` and `]` or `)`, each quoted as a
// row value's field is and absent where that end is unbounded (range_out); a multirange its ranges
// in braces, `{[1,3),[5,7)}`. As an object, a range is `{ empty: true }`, or its `lower` and `upper`
// bounds, each in its subtype's own form and left out where that end is unbounded, and `bounds`,
// the brackets Postgres writes around them, which its range constructors take (`int4range(1, 5,
// '[)')`): an unbounded end is always exclusive.
export const RANGE_BOUNDS = ["[)", "[]", "(]", "()"] as const;

/** A range's kind, `range:<subtype's kind>`, and a multirange's, `multirange:<subtype's kind>`. */
export const isRangeKind = (kind: Kind): boolean => kind.startsWith("range:");
export const isMultirangeKind = (kind: Kind): boolean => kind.startsWith("multirange:");
/** Whether one value of `kind` is itself a JavaScript array (a vector, a segment, a polygon, a multirange), so that an array of them is no deeper dimension. */
export const isArrayValued = (kind: Kind): boolean => kind === "vector" || kind === "lseg" || kind === "polygon" || isMultirangeKind(kind);

/**
 * Whether a JavaScript array standing where an element of `element` goes is a level of the array
 * around it rather than one element: the one rule `.run()` counts a Postgres array's dimensions by
 * and a parameter writes them by. A value of most types is no array, so an array there is a level.
 * One that is an array itself (`isArrayValued`) holds neither an array nor a null (a vector its
 * numbers, a segment and a polygon their points, a multirange its ranges), so an array holding
 * either, or a hole, is a level and any other is one value, `[]` an empty multirange. A JSON value may be any
 * array, so an array there is one JSON value.
 */
export function isLevel(element: Kind, a: readonly unknown[]): boolean {
  if (element === "json") return false;
  if (!isArrayValued(element)) return true;
  // A hole is an undefined too, which `some` would skip.
  for (let i = 0; i < a.length; i++) if (!(i in a) || a[i] === null || a[i] === undefined || Array.isArray(a[i])) return true;
  return false;
}
/** The kind of a whole array standing as an element, `int[]` of `{int[]}`; undefined for any other kind. */
export const wholeArrayKind = (kind: Kind): Kind | undefined => (kind.startsWith("{") && kind.endsWith("}") ? kind.slice(1, -1) : undefined);

/**
 * The dimensions of each array of whole arrays, and of each whole array in it, as its text had them,
 * a `{` for each before its first element (after any bounds, `[0:1]=`), or as a driver's own arrays
 * of each element's text nest: its value alone can't tell its own levels from its elements'
 * (`[[null]]` is one level of an element `{NULL}`, or two of NULL elements), which
 * `withinDimensions` reads here.
 */
const wholeDepths = new WeakMap<unknown[], number>();
function recordDepth(text: string, v: unknown): unknown {
  if (Array.isArray(v)) wholeDepths.set(v, /^(?:\[[^=]*=)?(\{*)/.exec(text)![1]!.length);
  return v;
}
const subtypeKind = (kind: Kind): Kind => kind.slice(kind.indexOf(":") + 1);

/** A range from its text, each bound by `bound`. */
function parseRange(text: string, bound: Decoder): Record<string, unknown> {
  if (text === "empty") return { empty: true };
  const [lower, upper] = parseRow(text, 2, ",)]");
  const range: Record<string, unknown> = {};
  if (lower !== null && lower !== undefined) range.lower = bound(lower);
  if (upper !== null && upper !== undefined) range.upper = bound(upper);
  range.bounds = text[0]! + text[text.length - 1]!;
  return range;
}

/** Each range's text in a multirange's, `{[1,3),[5,7)}`: a range ends at the first `]` or `)` outside quotes. */
function multirangeParts(text: string): string[] {
  const parts: string[] = [];
  let i = 1;
  while (i < text.length && text[i] !== "}") {
    const from = i;
    let quoted = false;
    for (i++; i < text.length; i++) {
      const c = text[i];
      if (c === "\\") i++;
      else if (c === '"') quoted = !quoted;
      else if (!quoted && (c === "]" || c === ")")) break;
    }
    parts.push(text.slice(from, ++i));
    if (text[i] === ",") i++;
  }
  return parts;
}

const COMMA = 44;
const RIGHT_PAREN = 41;
const RIGHT_BRACE = 125;
const LEFT_BRACE = 123;
const BACKSLASH = 92;
const QUOTE = 34;
const LETTER_N = 78;

const rowDecoders = new Map<Kind, Decoder>();
/** A row value of `kind` from its text, as an object of its fields, each from its text as a column of its kind. */
function rowDecoder(kind: Kind): Decoder {
  let d = rowDecoders.get(kind);
  if (d !== undefined) return d;
  const fields = rowFields(kind);
  const count = fields.length;
  const names = fields.map(([name]) => name);
  const decoders = fields.map(([, k, delim]) => textDecoder(k, delim));
  const plainNames = !names.includes("__proto__");
  // One pass over the text, as record_out writes it (parseRow): each field's text is cut where it stands, and copied piece by piece only where it holds an escape.
  d = (x) => {
    const row: Record<string, unknown> = {};
    const n = x.length;
    let i = 1;
    for (let f = 0; f < count; f++) {
      let c = x.charCodeAt(i);
      let v: unknown = null;
      if (c === COMMA || c === RIGHT_PAREN || i >= n) i++;
      else {
        let from = i;
        let text = "";
        let quoted = false;
        for (; i < n; i++) {
          c = x.charCodeAt(i);
          if (c === BACKSLASH) {
            text += x.slice(from, i) + (x[i + 1] ?? "");
            from = ++i + 1;
          } else if (c === QUOTE) {
            text += x.slice(from, i);
            if (quoted && x.charCodeAt(i + 1) === QUOTE) text += '"', i++;
            else quoted = !quoted;
            from = i + 1;
          } else if (!quoted && (c === COMMA || c === RIGHT_PAREN)) break;
        }
        v = decoders[f]!(text === "" ? x.slice(from, i) : text + x.slice(from, i));
        i++;
      }
      if (plainNames) row[names[f]!] = v;
      else setKey(row, names[f]!, v);
    }
    return row;
  };
  rowDecoders.set(kind, d);
  return d;
}

/** `row[name] = v`, a field named `__proto__` among them, which an assignment would take for the object's prototype. */
function setKey(row: Record<string, unknown>, name: string, v: unknown): void {
  if (name === "__proto__") Object.defineProperty(row, name, { value: v, enumerable: true, writable: true, configurable: true });
  else row[name] = v;
}

// The text Postgres's input functions read, for a value Reylo writes as text itself: a row value,
// a geometric type and a range, from the object `.run()` returns for them.

/** A number as float8's input reads it: `Infinity`, `-Infinity` and `NaN` as JavaScript writes them, and -0 with its sign. */
const floatText = (n: number): string => (Object.is(n, -0) ? "-0" : String(n));
/** A vector's finite floats as the text pgvector's input and a MySQL VECTOR's `to_vector` read: JSON's, but -0 as `-0`, whose sign JSON.stringify drops and both keep. */
export const vectorText = (v: readonly number[]): string => (v.some((n) => Object.is(n, -0)) ? `[${v.map(floatText).join(",")}]` : JSON.stringify(v));
const isObject = (v: unknown): v is Record<string, unknown> => v !== null && typeof v === "object" && !Array.isArray(v) && !(v instanceof Uint8Array);
/** Whether `v` is an object of exactly the keys `keys`. */
const hasKeys = (v: unknown, keys: readonly string[]): v is Record<string, unknown> => isObject(v) && Object.keys(v).length === keys.length && keys.every((k) => k in v);

/** A geometric type's text from its object, or undefined where `v` is not one. */
function geometricText(shape: Geometric, v: unknown): string | undefined {
  const num = (n: unknown) => (typeof n === "number" ? floatText(n) : undefined);
  const pt = (p: unknown) => {
    if (!hasKeys(p, ["x", "y"])) return undefined;
    const x = num(p.x);
    const y = num(p.y);
    return x === undefined || y === undefined ? undefined : `(${x},${y})`;
  };
  const pts = (a: unknown, count?: number) => {
    if (!Array.isArray(a) || !a.length || (count !== undefined && a.length !== count)) return undefined;
    const each = a.map(pt);
    return each.includes(undefined) ? undefined : each.join(",");
  };
  const all = (...parts: (string | undefined)[]) => (parts.includes(undefined) ? undefined : parts.join(","));
  switch (shape) {
    case "point":
      return pt(v);
    case "line": {
      if (!hasKeys(v, ["a", "b", "c"])) return undefined;
      const abc = all(num(v.a), num(v.b), num(v.c));
      return abc === undefined ? undefined : `{${abc}}`;
    }
    case "lseg": {
      const ends = pts(v, 2);
      return ends === undefined ? undefined : `[${ends}]`;
    }
    case "box":
      return hasKeys(v, ["high", "low"]) ? all(pt(v.high), pt(v.low)) : undefined;
    case "path": {
      if (!hasKeys(v, ["closed", "points"]) || typeof v.closed !== "boolean") return undefined;
      const each = pts(v.points);
      return each === undefined ? undefined : v.closed ? `(${each})` : `[${each}]`;
    }
    case "polygon": {
      const each = pts(v);
      return each === undefined ? undefined : `(${each})`;
    }
    case "circle": {
      if (!hasKeys(v, ["center", "radius"])) return undefined;
      const parts = all(pt(v.center), num(v.radius));
      return parts === undefined ? undefined : `<${parts}>`;
    }
  }
}

/** A range's text from its object: `empty`, or its bounds, each quoted, an unbounded end empty. */
function rangeText(t: Extract<EngineType, { kind: "range" | "multirange" }>, v: unknown, fail: (message: string) => never): string {
  const what = `${bareName(t) || "a range"}, { empty: true } or { lower, upper, bounds } (each bound left out where that end is unbounded, bounds one of ${RANGE_BOUNDS.map((b) => JSON.stringify(b)).join(", ")})`;
  if (!isObject(v)) return fail(`${what}; got ${describe(v)}.`);
  const keys = Object.keys(v).filter((k) => v[k] !== undefined);
  if (keys.length === 1 && v.empty === true) return "empty";
  if (keys.some((k) => k !== "lower" && k !== "upper" && k !== "bounds")) return fail(`${what}; got { ${keys.join(", ")} }.`);
  // Bounds left out are `[)`, as Postgres's range constructors take them.
  const bounds = v.bounds ?? "[)";
  if (!(RANGE_BOUNDS as readonly unknown[]).includes(bounds)) return fail(`${what}; got bounds ${describe(bounds)}.`);
  const bound = (key: "lower" | "upper") => (v[key] === undefined ? "" : v[key] === null ? fail(`${what}, whose ${key} is a bound, never null; leave it out for an unbounded end.`) : quoted(postgresLiteral(t.subtype, v[key], (message) => fail(`${what}, whose ${key} is ${message}`))));
  return `${(bounds as string)[0]}${bound("lower")},${bound("upper")}${(bounds as string)[1]}`;
}

/** A value inside an array's or a row value's text: quoted, with each quote and backslash escaped. */
const quoted = (text: string) => `"${text.replace(/["\\]/g, "\\$&")}"`;

/**
 * A value of the Postgres type `t` as the text its input function reads: a row value from an
 * object of its fields, a geometric type from its object, and each part of either as a parameter
 * of its type takes it (binary data as `\x` and its hex, a date or a timestamp with its year as
 * Postgres writes it, an interval from its ISO 8601 text, JSON from its value). `fail` says why
 * `v` is not such a value, after "is".
 */
export function postgresLiteral(t: EngineType, v: unknown, fail: (message: string) => never): string {
  const shape = geometric(t);
  if (shape !== undefined) return geometricText(shape, v) ?? fail(`a ${shape}, ${TS_TYPE[shape]}; got ${describe(v)}.`);
  const kind = columnKind(t, "postgres");
  if (t.kind === "struct" && isRowKind(kind)) {
    const name = t.label ?? "a row value";
    if (!isObject(v)) return fail(`${name}, an object of its fields (${t.fields.map((f) => f.name).join(", ")}); got ${describe(v)}.`);
    const names = new Set(t.fields.map((f) => f.name));
    const extra = Object.keys(v).find((key) => !names.has(key));
    if (extra !== undefined) fail(`${name}, which has no field ${JSON.stringify(extra)}; its fields are ${t.fields.map((f) => f.name).join(", ")}.`);
    // A field left out, or undefined, is NULL, as an empty field is in the text.
    return `(${t.fields.map((f) => {
      const field = Object.prototype.hasOwnProperty.call(v, f.name) ? v[f.name] : undefined;
      return field === null || field === undefined ? "" : quoted(postgresLiteral(f.type, field, (message) => fail(`${name}, whose field ${JSON.stringify(f.name)} is ${message}`)));
    }).join(",")})`;
  }
  if (t.kind === "range") return rangeText(t, v, fail);
  if (t.kind === "multirange") {
    if (!Array.isArray(v)) return fail(`${bareName(t) || "a multirange"}, an array of ranges; got ${describe(v)}.`);
    return `{${v.map((r) => rangeText(t, r, fail)).join(",")}}`;
  }
  if (t.kind === "array" && kind.endsWith("[]")) {
    const element = t.element.type;
    const delim = delimiterOf(element) ?? ",";
    const write = (a: unknown): string => {
      if (!Array.isArray(a)) return fail(`an array; got ${describe(a)}.`);
      return `{${a.map((e) => (e === null || e === undefined ? "NULL" : Array.isArray(e) && !holdsWholeArrays(t) && isLevel(columnKind(element, "postgres"), e) ? write(e) : quoted(postgresLiteral(element, e, fail)))).join(delim)}}`;
    };
    return write(v);
  }
  if (t.kind === "json") return writeJson(v, "postgres", fail) as string;
  if (kind === "hstore" && isObject(v)) return hstoreText(v, (message) => fail(message.replace(/^is /, "")));
  if (kind === "vector" && Array.isArray(v) && v.every((n) => typeof n === "number" && Number.isFinite(n))) return vectorText(v);
  if (v instanceof Uint8Array) {
    let hex = "\\x";
    for (const byte of v) hex += (byte < 16 ? "0" : "") + byte.toString(16);
    return hex;
  }
  switch (typeof v) {
    case "boolean":
      return v ? "t" : "f";
    case "number":
      return floatText(v);
    case "bigint":
      return String(v);
    case "string":
      if (kind === "date" || kind === "timestamp" || kind === "timestamptz") return postgresYear(v);
      return kind === "interval" ? postgresInterval(v) : v;
  }
  return fail(`${bareName(t) || t.kind}; got ${describe(v)}.`);
}

/** A MySQL SET from its text, its members joined by commas (`a,c`), none for an empty one. */
const members = (x: string): Set<string> => new Set(x === "" ? [] : x.split(","));

/** Postgres's readers of the kinds whose text is not the value itself, each its own export, so that a module imports the ones its columns read (src/loader.ts, `moduleReaders`). */
export const readBool: Decoder = (x) => x === "t";
export const readNumber: Decoder = number;
export const readInt8: Decoder = (x) => BigInt(x);
export const readDate: Decoder = date;
export const readTimestamp: Decoder = timestamp;
export const readTimestamptz: Decoder = instant;
export const readInterval: Decoder = duration;
export const readJson: Decoder = (x) => JSON.parse(x);
export const readBytes: Decoder = bytea;
// pgvector prints the shortest text of each float, `[1,2.5,1e-07]`, which JSON reads exactly.
export const readVector: Decoder = (x) => JSON.parse(x);
export const readSet: Decoder = (x) => members(x);

/** The kinds whose text is not the value itself, each read by its own reader (`allReaders`). */
export const READ_KINDS = /^(?:bool|int|float|int8|date|timestamp|timestamptz|interval|json|bytes|vector|set)$/;

/** Readers by kind: each kind whose text is not its value, with its reader. A kind left out is read as its text. */
export type Readers = Readonly<Partial<Record<Kind, Decoder>>>;

/** Every reader, by kind, which `defineQuery` passes and a module that reads none of them never names. */
export const allReaders: Readers = { bool: readBool, int: readNumber, float: readNumber, int8: readInt8, date: readDate, timestamp: readTimestamp, timestamptz: readTimestamptz, interval: readInterval, json: readJson, bytes: readBytes, vector: readVector, set: readSet };

/** The export of each reader, by its kind, which a module imports (src/loader.ts). */
export const READER_EXPORTS: Readonly<Record<string, string>> = { bool: "readBool", int: "readNumber", float: "readNumber", int8: "readInt8", date: "readDate", timestamp: "readTimestamp", timestamptz: "readTimestamptz", interval: "readInterval", json: "readJson", bytes: "readBytes", vector: "readVector", set: "readSet" };

/**
 * The readers the queries of this process passed, by kind: a define function installs each
 * query's, so that a value of a kind no query declares (a column a migration added under
 * `select *`) is read as its text, as one no reader names is.
 */
const readers: Record<Kind, Decoder> = {};

/** A query's readers, for every query of the process (src/index.ts, `define`). */
export function installReaders(r: Readers): void {
  // Each kind has one reader for the process: the first query's, which every module's is.
  for (const [kind, reader] of Object.entries(r)) if (reader && !(kind in readers)) readers[kind] = reader;
}

/** The kinds a kind holds a scalar of: itself, an array's or a whole array's elements, a row value's fields, a range's bounds, and an either's members. */
export function scalarKinds(kind: Kind, into = new Set<Kind>()): Set<Kind> {
  const whole = wholeArrayKind(kind);
  if (whole !== undefined) return scalarKinds(whole, into);
  if (kind.endsWith("[]")) return scalarKinds(elementKind(kind), into);
  if (isRowKind(kind)) {
    for (const [, k] of rowFields(kind)) scalarKinds(k, into);
    return into;
  }
  if (isRangeKind(kind) || isMultirangeKind(kind)) return scalarKinds(subtypeKind(kind), into);
  if (kind.includes("|")) {
    for (const k of kind.split("|")) scalarKinds(k, into);
    return into;
  }
  into.add(kind);
  return into;
}

/** Postgres's kinds whose readers come with its rarer types (`postgresTypes`): the geometric types, hstore and money. */
type RareKind = Geometric | "hstore" | "money";
const RARE_DECODERS: Readonly<Record<RareKind, Decoder>> = {
  money,
  hstore,
  point: (x) => points(x)[0],
  line: (x) => {
    const [a, b, c] = x.slice(1, -1).split(",").map(Number);
    return { a, b, c };
  },
  lseg: points,
  box: (x) => {
    const [high, low] = points(x);
    return { high, low };
  },
  path: (x) => ({ closed: x[0] === "(", points: points(x) }),
  polygon: points,
  circle: (x) => ({ center: points(x)[0], radius: +x.slice(x.lastIndexOf(",") + 1, -1) }),
};

/**
 * Postgres's array output: `{a,"b,c",NULL,{d}}`, optionally after its bounds (`[0:1]={...}`).
 * An element is quoted when it holds the delimiter, a brace, a quote, a backslash or white space,
 * or is empty or the word NULL; inside quotes a backslash escapes the next character.
 */
export function parseArray(text: string, element: (text: string) => unknown, delim = ","): unknown[] {
  const n = text.length;
  let i = text[0] === "[" ? text.indexOf("=") + 1 : 0;
  const level = (): unknown[] => {
    const out: unknown[] = [];
    i++;
    if (text[i] === "}") return i++, out;
    while (i < n) {
      if (text[i] === "{") out.push(level());
      else if (text[i] === '"') {
        let s = "";
        let from = ++i;
        while (i < n && text[i] !== '"') {
          if (text[i] === "\\") (s += text.slice(from, i)), (from = ++i);
          i++;
        }
        out.push(element(s + text.slice(from, i++)));
      } else {
        const from = i;
        while (i < n && text[i] !== delim && text[i] !== "}") i++;
        const s = text.slice(from, i);
        out.push(s === "NULL" ? null : element(s));
      }
      if (text[i++] === "}") return out;
    }
    return out;
  };
  return level();
}

/**
 * A Postgres array held to the dimensions its kind declares, one per `[]`. Postgres lets an array
 * column hold any number of dimensions, whatever it declares (one `int4[]` column holds `{1,2}` and
 * `{{1,2},{3,4}}`), and Reylo types a column's value as one dimension, which nearly every array
 * column holds, so a value of more is refused, naming the column. An array the statement builds
 * of arrays (`array_agg` over an array column) is declared with a `[]` per level, and holds them.
 * Postgres's arrays are rectangular, so the depth of the first element at each level is every one's.
 * An element that is an array itself (a vector, a segment, a polygon, a multirange) is told from a
 * level as a parameter tells it (`isLevel`); a JSON element may be one at any depth, which its type
 * holds whatever the dimensions around it.
 * A whole array standing as an element (`{k}`) is held to its own kind's, and the array around it to
 * its own by the dimensions its text had (`recordDepth`). An array a row value's field holds is held
 * to the field's kind, in a column of rows or an array of them, and named by its field.
 */
export function withinDimensions(v: unknown, kind: Kind, column: string, path?: FieldPath, jsonOnly = false): unknown {
  if (!kind.endsWith("[]")) {
    // Of two fields of one name the row holds the last one's value, and its type shows that field.
    if (isRowKind(kind) && isObject(v)) for (const [name, inner] of lastOfEach(rowFields(kind))) if (jsonOnly ? holdsJsonArray(inner) : holdsArray(inner)) withinDimensions(v[name], inner, column, { fields: [...(path?.fields ?? []), name], inArray: path?.inArray ?? false }, jsonOnly);
    return v;
  }
  if (!Array.isArray(v)) return v;
  const element = elementKind(kind);
  const declared = (kind.length - element.length) / 2;
  const whole = wholeArrayKind(element);
  // Under allow_nested_arrays only an array of JSON is held to its dimensions: its type has no deeper form, since its value can't tell a level from a JSON array.
  const holds = !jsonOnly || element === "json";
  const rows = (level: unknown[]): void => {
    if (!holdsArray(element)) return;
    const inside: FieldPath = { fields: path?.fields ?? [], inArray: true };
    const each = (at: unknown[]): void => {
      for (const e of at) Array.isArray(e) ? each(e) : withinDimensions(e, element, column, inside, jsonOnly);
    };
    each(level);
  };
  // A whole array's own dimensions, from its text, whatever its elements are.
  const recorded = wholeDepths.get(v);
  if (recorded !== undefined && whole === undefined) {
    if (holds && recorded > declared) throw tooDeep(column, recorded, declared, path, element === "json");
    rows(v);
    return v;
  }
  if (element === "json") return v;
  if (whole !== undefined) {
    // An array of whole arrays: only its text told its own levels from its elements' (a driver's
    // own arrays are taken at the levels declared); each element is held to its own.
    const depth = recorded ?? declared;
    if (holds && depth > declared) throw tooDeep(column, depth, declared, path);
    const each = (level: unknown[], at: number): void => {
      for (const e of level) if (Array.isArray(e)) at > 1 ? each(e, at - 1) : withinDimensions(e, whole, column, path && { ...path, inArray: true }, jsonOnly);
    };
    // Under allow_nested_arrays the levels around them may be more than declared, which their text recorded.
    each(v, recorded ?? declared);
    return v;
  }
  let depth = 0;
  for (let level: unknown = v; Array.isArray(level) && (depth === 0 || isLevel(element, level)); level = level.find((e) => e !== null)) depth++;
  if (holds && depth > declared) throw tooDeep(column, depth, declared, path, element === "json");
  rows(v);
  return v;
}

const holdsJsonArrayCache = new Map<Kind, boolean>();
/** Whether a value of `kind` is an array of JSON or holds one in a row value's field: what `withinDimensions` holds to its dimensions under allow_nested_arrays too. */
export function holdsJsonArray(kind: Kind): boolean {
  // A whole array standing as an element (a domain's over jsonb[]) is one as its own kind is.
  const whole = wholeArrayKind(kind);
  if (whole !== undefined) return holdsJsonArray(whole);
  if (kind.endsWith("[]")) return elementKind(kind) === "json" || holdsJsonArray(elementKind(kind));
  if (!isRowKind(kind)) return false;
  let holds = holdsJsonArrayCache.get(kind);
  if (holds === undefined) holdsJsonArrayCache.set(kind, (holds = rowFields(kind).some(([, inner]) => holdsJsonArray(inner))));
  return holds;
}

/** The row value's fields that lead to an array, from the column, and whether an array of rows stands between, so that the field can't be read off the column alone. */
type FieldPath = { readonly fields: readonly string[]; readonly inArray: boolean };

const holdsArrayCache = new Map<Kind, boolean>();
/** Whether a value of `kind` is a Postgres array or holds one in a row value's field: what `withinDimensions` holds to its dimensions. */
export function holdsArray(kind: Kind): boolean {
  if (kind.endsWith("[]")) return true;
  if (!isRowKind(kind)) return false;
  let holds = holdsArrayCache.get(kind);
  if (holds === undefined) holdsArrayCache.set(kind, (holds = rowFields(kind).some(([, inner]) => holdsArray(inner))));
  return holds;
}

/** A name as SQL reads it whatever it is, a keyword (`current_date`) or mixed case included: quoted. */
const ident = (name: string) => `"${name.replace(/"/g, '""')}"`;

/** Why a Postgres array is refused: it holds `depth` dimensions, and its type `declared`; `path` names the row value's field that holds it. */
function tooDeep(column: string, depth: number, declared: number, path?: FieldPath, json = false): DecodeError {
  // allow_nested_arrays types no array of JSON at any depth, so for one it is no way out.
  const nesting = json ? "" : " allow_nested_arrays: true in .reylo.yaml to type it at any depth.";
  if (path !== undefined) {
    // The field read off the column, a column expression, is typed as JSON through to_jsonb, where the whole row's to_jsonb holds the field's array to its dimensions too. A field of a row inside an array can be read so only once that row is.
    const read = path.inArray ? (nesting ? ` Set${nesting}` : "") : ` Select to_jsonb((${ident(column)}).${path.fields.map(ident).join(".")}) to read that field as JSON${nesting ? `, or set${nesting}` : "."}`;
    return new DecodeError(`Column "${column}" holds, in its row value's field ${JSON.stringify(path.fields.join("."))}, an array of ${depth} dimensions, and its type has ${declared === 1 ? "one" : declared}: Reylo types a Postgres array with the dimensions its type declares, which Postgres doesn't enforce.${read}`);
  }
  // An array built of arrays is too deep only where an array column it collects is.
  return new DecodeError(
    declared === 1
      ? `Column "${column}" holds an array of ${depth} dimensions, and its type has one: Reylo types a Postgres array column with one dimension, which Postgres doesn't enforce. Select to_jsonb(${column}) to read it as JSON${nesting ? `, or set${nesting}` : "."}`
      : `Column "${column}" holds an array of ${depth} dimensions, and its type has ${declared}: an array column it collects holds more than one dimension, which Postgres doesn't enforce. Collect to_jsonb(<that column>) instead to read it as JSON.`,
  );
}

/**
 * The kind of an array's innermost elements, `int` for `int[][]`: Postgres's text of an array
 * nests its levels itself, so every element it spells is one of these.
 */
export function elementKind(kind: Kind): Kind {
  return kind.replace(/(?:\[\])+$/, "") as Kind;
}

/** The decoder of an array of row values: parseArray, in one pass over a flat array's text, which is nearly every array of rows. An element is quoted, a backslash escaping within it, unless it is `NULL` or a row with no character to quote. */
export function rowsDecoder(element: Decoder): Decoder {
  return (x) => {
    if (x.charCodeAt(0) !== LEFT_BRACE || x.charCodeAt(1) === LEFT_BRACE) return parseArray(x, element);
    const out: unknown[] = [];
    if (x.charCodeAt(1) === RIGHT_BRACE) return out;
    const n = x.length;
    let i = 1;
    while (i < n) {
      if (x.charCodeAt(i) === QUOTE) {
        let text = "";
        let from = ++i;
        for (; i < n; i++) {
          const c = x.charCodeAt(i);
          if (c === BACKSLASH) {
            text += x.slice(from, i);
            from = ++i;
          } else if (c === QUOTE) break;
        }
        out.push(element(text === "" ? x.slice(from, i) : text + x.slice(from, i)));
        i += 2;
      } else {
        const from = i;
        for (; i < n; i++) {
          const c = x.charCodeAt(i);
          if (c === COMMA || c === RIGHT_BRACE) break;
        }
        const s = x.slice(from, i++);
        out.push(s.charCodeAt(0) === LETTER_N && s === "NULL" ? null : element(s));
      }
    }
    return out;
  };
}

/** The decoder of a Postgres value of `kind` from its text; `delim` is an array's (`;` for `box[]`). */
export function textDecoder(kind: Kind, delim = ","): Decoder {
  const whole = wholeArrayKind(kind);
  if (whole !== undefined) {
    const inner = textDecoder(whole);
    return (x) => recordDepth(x, inner(x));
  }
  if (kind.endsWith("[]")) {
    const element = textDecoder(elementKind(kind), delim);
    // An array of whole arrays, or of JSON, which may be arrays themselves: only the text tells its levels from its elements'.
    if (wholeArrayKind(elementKind(kind)) !== undefined || elementKind(kind) === "json") return (x) => recordDepth(x, parseArray(x, element, delim));
    return isRowKind(elementKind(kind)) && delim === "," ? rare(kind, (types) => types.rowsDecoder(element)) : (x) => parseArray(x, element, delim);
  }
  if (isRareKind(kind)) return rare(kind, (types) => types.decoder(kind));
  // A kind with a reader no query of the process has installed yet is looked up again as it reads:
  // a decoder built for a result's type, which a driver's table keeps by oid, would otherwise read
  // its text for good, past the module a later import defines.
  const reader = readers[kind];
  if (reader) return reader;
  return READ_KINDS.test(kind) ? (x) => (readers[kind] ?? identity)(x) : identity;
}

/**
 * A decoder of Postgres's rarer types, `of` the installed ones; where none are installed yet, taken
 * from them on the first value it reads, and refused then if there are still none. Building one
 * never throws: a driver's table of every built-in type's decoder (PGlite's, pg's) is built for
 * statements that read none of them.
 */
function rare(kind: Kind, of: (types: PostgresTypes) => Decoder): Decoder {
  if (installed) return of(installed);
  let decode: Decoder | undefined;
  return (x) => (decode ??= of(postgresTypesFor(kind)))(x);
}

/** The text decoder of a kind of Postgres's rarer types (`isRareKind`). */
export function rareDecoder(kind: Kind): Decoder {
  if (isRowKind(kind)) return rowDecoder(kind);
  if (isRangeKind(kind)) {
    const bound = textDecoder(subtypeKind(kind));
    return (x) => parseRange(x, bound);
  }
  if (isMultirangeKind(kind)) {
    const bound = textDecoder(subtypeKind(kind));
    return (x) => multirangeParts(x).map((r) => parseRange(r, bound));
  }
  return RARE_DECODERS[kind as RareKind];
}

// ---------------------------------------------------------------------------------------------
// Postgres's rarer types: row values, ranges and multiranges, the geometric types, hstore and
// money. A build step's module passes them,
// `postgresTypes` from "reylo" (src/postgres-types.ts), where its statement reads or binds one, and
// its define function installs them, so that an app none of whose statements holds one bundles
// none of their readers and writers. They are installed once for the process rather than handed
// down with each query, since every driver's path reads values by kind alone.

/** A kind of Postgres's rarer types, itself and not in an array's elements: a row value, a range, a multirange, a geometric type, an hstore or a money. */
export const isRareKind = (kind: Kind): boolean => isRowKind(kind) || isRangeKind(kind) || isMultirangeKind(kind) || RARE_KIND.test(kind);
const RARE_KIND = /^(?:point|line|lseg|box|path|polygon|circle|hstore|money)$/;

/** Whether a kind holds one of Postgres's rarer types anywhere: in its elements, a row value's fields, or a range's bounds. What the module a build step writes imports them for (src/loader.ts). */
export const holdsRareKind = (kind: Kind): boolean => /\(|range:|\b(?:point|line|lseg|box|path|polygon|circle|hstore|money)\b/.test(kind);

/** Postgres's rarer types' readers and writers, `postgresTypes` (src/postgres-types.ts). */
export type PostgresTypes = {
  readonly decoder: (kind: Kind) => Decoder;
  readonly rowsDecoder: (element: Decoder) => Decoder;
  readonly literal: (t: EngineType, v: unknown, fail: (message: string) => never) => string;
  readonly hstoreText: (v: object, fail: (message: string) => never) => string;
  /** The check that a session writes a `money` in the C locale's form, before a statement with a `money` parameter, `name`, runs. */
  readonly checkMoney: (c: AnyClient, query: QueryModule<"postgres">, name: string) => Promise<void>;
};

let installed: PostgresTypes | undefined;

/** Postgres's rarer types for every query of the process, as a define function is handed them. */
export function installPostgresTypes(types: PostgresTypes): void {
  installed = types;
}

/** Postgres's rarer types, which a value of `kind` needs; refused where no query installed them, naming the query's file where it is known. */
export function postgresTypesFor(kind: Kind, source?: string): PostgresTypes {
  if (installed) return installed;
  const base = kind.replace(/(?:\[\])+$/, "");
  throw stale(source, `postgresTypes, which reads and writes a Postgres ${isRowKind(base) ? "row value" : isRangeKind(base) ? "range" : isMultirangeKind(base) ? "multirange" : base}`);
}

// ---------------------------------------------------------------------------------------------
// The value of each kind from whatever a driver decoded it to: for the drivers that take no
// decoder (Bun.sql; the SQLite drivers, whose JSON is text and whose truth values are integers),
// and for the rare value a driver decoded before Reylo could name its type. Each converts the
// forms a driver is measured to give (wiki/driver-decoding/spike/) and leaves a value already in
// Reylo's form as it is.

/** Why a value cannot be given its kind: Reylo's error, naming the column. */
export class DecodeError extends TypeError {}

/**
 * The error of a query whose module doesn't pass a piece of the run time its statement needs,
 * which every build step writes: a module an earlier reylo wrote, or a query defined by hand with
 * a dialect's own define function rather than `defineQuery`, which passes every piece.
 */
export function stale(source: string | undefined, needs: string): TypeError {
  return new TypeError(`${source ? `${source}: ` : ""}This query needs ${needs}, which its module doesn't pass: build it again with this version of reylo (reylo generate typescript writes the files it wrote), or define it by hand with defineQuery.`);
}

/** Why a parameter's value cannot be bound: Reylo's error, naming the parameter. */
export class ParameterError extends TypeError {}

/**
 * A string for a `timestamptz` names its zone: without one the server reads it in the session's
 * TimeZone, which the driver or the server sets.
 */
export const zoned = /(?:\d:\d\d(?::\d\d(?:\.\d+)?)?(?:\s*(?:z|[+-]\d\d?(?::?\d\d){0,2})|\s+[a-z][\w/+-]*)|^-?infinity|^epoch|^now)(?:\s+bc)?$/i;

/** A value as a message about a parameter names it: its kind, or a short form of itself. */
export function describe(v: unknown): string {
  if (v === null) return "null";
  if (v instanceof Date) return "a Date";
  if (Array.isArray(v)) return "an array";
  if (v instanceof Uint8Array) return "binary data";
  if (typeof v === "bigint") return `${v}n`;
  if (typeof v === "string") return JSON.stringify(v.length > 60 ? `${v.slice(0, 57)}...` : v);
  if (typeof v === "object") return "an object";
  return String(v);
}

/** An integer as a number, refused where a number cannot hold it exactly. */
export function exactInteger(v: number | bigint, column: string): number {
  if (typeof v === "bigint") {
    // Exact: a BigInt past ±(2^53 - 1) converts to a number at least 2^53 in magnitude, since
    // rounding keeps the order and 2^53 is a number. Comparing BigInts instead took a five-column
    // row with a SQLite BIGINT, beside which better-sqlite3 reads every integer as a BigInt, from
    // 3.3 to 5.2 ms per 10,000 rows.
    const n = Number(v);
    if (n > Number.MAX_SAFE_INTEGER || n < -Number.MAX_SAFE_INTEGER) throw outOfRange(String(v), column);
    return n;
  }
  if (v > Number.MAX_SAFE_INTEGER || v < -Number.MAX_SAFE_INTEGER) throw outOfRange(String(v), column, true);
  return v;
}

function outOfRange(value: string, column: string, rounded = false): DecodeError {
  return new DecodeError(
    rounded
      ? `Column "${column}" holds an integer past ±(2^53 - 1), which the driver already rounded to ${value}: a number cannot hold it exactly, so Reylo refuses it rather than return a rounded value. Cast it to text in the statement (cast(${column} as text)) to read it exactly.`
      : `Column "${column}" holds ${value}, an integer past ±(2^53 - 1), which a number cannot hold exactly, so Reylo refuses it rather than return a rounded value. Cast it to text in the statement (cast(${column} as text)) to read it exactly.`,
  );
}

const INTEGER = /^[+-]?\d+$/;

/**
 * A 64-bit integer as a BigInt, from the driver's BigInt, its digits, or a number: a number past
 * ±(2^53 - 1) is one the driver already rounded, which no BigInt makes exact again, so it is
 * refused. Anything else (a SQLite REAL a column of INTEGER affinity kept) is left as it is.
 */
export function bigInteger(v: number | bigint | string, column: string): unknown {
  if (typeof v === "bigint") return v;
  if (typeof v === "string") return INTEGER.test(v) ? BigInt(v) : v;
  if (Number.isSafeInteger(v)) return BigInt(v);
  if (Number.isInteger(v)) throw new DecodeError(`Column "${column}" is a 64-bit integer, and the driver already rounded its value to ${v}, past ±(2^53 - 1): Reylo refuses it rather than return a BigInt of a rounded value.`);
  return v;
}

/**
 * A truth value as a boolean: true, false, 1, 0, `1n`, `0n`, `t`, `f`, `true`, `false`, `1`, `0`,
 * and a BIT(1)'s one byte. MySQL and SQLite have no boolean type and store one as an integer (a
 * TINYINT(1), a BIT(1), a column SQLite declares BOOLEAN), which neither database holds to 0 and 1:
 * any other value is refused, naming the column, rather than read as true.
 */
export function truth(v: unknown, column: string): boolean {
  switch (typeof v) {
    case "boolean":
      return v;
    case "number":
      if (v === 0 || v === 1) return v === 1;
      break;
    case "bigint":
      if (v === BigInt(0) || v === BigInt(1)) return v === BigInt(1);
      break;
    case "string":
      if (v === "t" || v === "true" || v === "1") return true;
      if (v === "f" || v === "false" || v === "0") return false;
      break;
    case "object":
      if (v instanceof Uint8Array && v.length === 1 && v[0]! <= 1) return v[0] === 1;
      break;
  }
  const shown = v instanceof Uint8Array ? `the bytes 0x${Array.from(v, (b) => b.toString(16).padStart(2, "0")).join("")}` : typeof v === "string" ? JSON.stringify(v) : String(v);
  return refuseTruth(column, shown);
}

/** The error for a value of a boolean column that is not 0 or 1, `shown` as the message names it. */
export function refuseTruth(column: string, shown: string): never {
  throw new DecodeError(
    `Column "${column}" is a boolean, stored as 0 or 1, and holds ${shown}, which is neither: the database does not hold the column to 0 and 1, so Reylo refuses the value rather than guess its truth. Store 0 or 1 in it, or read the stored number with ${column} + 0 in the statement.`,
  );
}

/**
 * A Date a driver handed back must hold a time. Bun.sql decodes a date, timestamp or timestamptz it
 * cannot read into a Date as an Invalid Date: a MySQL date with a zero month or day, one after the
 * last day a Date holds (13 September 275760), and before 1.4.4 one before 1 AD (its infinities
 * come as the numbers ±Infinity). So an Invalid Date is a value the driver lost, and Reylo refuses
 * it rather than return a wrong one.
 */
function validDate(d: Date, column: string): void {
  if (Number.isNaN(d.getTime())) throw new DecodeError(`Column "${column}": the driver returned an Invalid Date, which is how Bun.sql decodes a date or timestamp it cannot read into a JavaScript Date (a MySQL date with a zero month or day, one after 13 September 275760, and before Bun 1.4.4 one before 1 AD). Reylo refuses it rather than return a wrong value.`);
}

/**
 * A Date a driver read as UTC (Bun.sql's date and timestamp) back to the text the server's would
 * decode to: `YYYY-MM-DD`, or with `T` and the fraction the driver kept, the year as `isoYear`
 * writes it.
 */
function utcText(d: Date, kind: "date" | "timestamp", column: string, postgres: boolean): string {
  validDate(d, column);
  const date = `${isoYear(d.getUTCFullYear())}-${pad(d.getUTCMonth() + 1)}-${pad(d.getUTCDate())}`;
  if (kind === "date") return date;
  const ms = d.getUTCMilliseconds();
  // A Postgres `timestamp`'s six digits, as `sixDigits` writes them; a MySQL DATETIME's as the driver kept them.
  const fraction = postgres ? `.${pad(ms, 3)}000` : ms ? `.${pad(ms, 3).replace(/0+$/, "")}` : "";
  return `${date}T${pad(d.getUTCHours())}:${pad(d.getUTCMinutes())}:${pad(d.getUTCSeconds())}${fraction}`;
}

/**
 * A MySQL time's text with its column's `digits` of fraction, the zeros a driver dropped written
 * back: `09:31:00` of a DATETIME(3) is `09:31:00.000`, and `09:31:00.5` `09:31:00.500`.
 */
export function withFraction(text: string, digits: number): string {
  if (digits <= 0) return text;
  const dot = text.indexOf(".");
  return dot < 0 ? `${text}.${"0".repeat(digits)}` : text.padEnd(dot + 1 + digits, "0");
}

const isBytes = (v: unknown): v is Uint8Array => v instanceof Uint8Array;

/**
 * A MySQL VECTOR's floats from its bytes, 32-bit and little-endian, which mariadb and PlanetScale
 * hand over as they are (mysql2 decodes them itself).
 */
export function float32s(bytes: Uint8Array, column: string): number[] {
  if (bytes.byteLength % 4 !== 0) throw new DecodeError(`Column "${column}" is a VECTOR, whose value is 4 bytes per 32-bit float, and holds ${bytes.byteLength} bytes.`);
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  return Array.from({ length: bytes.byteLength / 4 }, (_, i) => view.getFloat32(i * 4, true));
}

/**
 * `v` as a value of `kind`, from the form a MySQL or SQLite driver decoded it to; `column` names it
 * in an error. A number past ±(2^53 - 1) in an integer column is one the driver already rounded, and
 * is refused. `postgres` says the value is a Postgres one, whose `timestamp` takes six fraction
 * digits: a kind only Postgres has goes through `coercePostgres`, so that no other database's
 * bundle holds its readers.
 */
export function coerce(kind: Kind, v: unknown, column: string, postgres = false): unknown {
  if (v === null || v === undefined) return null;
  if (kind.endsWith("[]")) return coerceArray(kind, v, column, (k, e) => coerce(k, e, column, postgres));
  if (kind.includes("|")) return coerceEither(kind, v, column);
  switch (kind as ScalarKind) {
    case "bool":
      return truth(v, column);
    case "int":
    case "float":
      if (typeof v === "number") return kind === "int" ? exactInteger(v, column) : v;
      if (typeof v === "bigint") return exactInteger(v, column);
      if (typeof v === "string" && v !== "" && (!Number.isNaN(+v) || (kind === "float" && v === "NaN"))) return kind === "int" && /^[+-]?\d+$/.test(v) ? exactInteger(BigInt(v), column) : +v;
      return v;
    case "int8":
      if (typeof v === "bigint" || typeof v === "number" || typeof v === "string") return bigInteger(v, column);
      return v;
    case "decimal":
      if (typeof v === "bigint" || typeof v === "number") return String(v);
      return v;
    case "date":
    case "timestamp":
      if (v instanceof Date) return utcText(v, kind as "date" | "timestamp", column, postgres);
      // Bun.sql's `infinity`.
      if (v === Infinity || v === -Infinity) return v > 0 ? "infinity" : "-infinity";
      return v;
    case "json":
    case "vector":
      return typeof v === "string" ? JSON.parse(v) : v;
    case "bytes":
      return toBytes(v);
    case "enum":
      // MySQL stores `''` for a value an ENUM does not list, under INSERT IGNORE or outside strict
      // mode, which the column's union does not admit.
      if (v === "") throw new DecodeError(`Column "${column}" holds "", which is none of its ENUM's labels: MySQL stores it for a value the column does not list, under INSERT IGNORE or outside strict mode. Select nullif(${column}, '') to read such a row.`);
      return v;
    case "set":
      // mysql2's SET is its text, mariadb's an array of its members.
      if (typeof v === "string") return members(v);
      if (Array.isArray(v)) return new Set(v as unknown[]);
      return v;
    case "text":
      if (typeof v === "string") return v;
      // mariadb's SET is an array of its members.
      if (Array.isArray(v)) return v.join(",");
      if (typeof v === "number" || typeof v === "bigint") return String(v);
      return v;
    default:
      return v;
  }
}

/** Binary data as a Uint8Array, from whatever a driver read: D1's BLOB is an array of numbers, mariadb's and Bun.sql's BIT(1) a truth value, and a string Postgres's text of it. */
export function toBytes(v: unknown): unknown {
  if (isBytes(v)) return v;
  if (v instanceof ArrayBuffer) return new Uint8Array(v);
  if (Array.isArray(v)) return Uint8Array.from(v as number[]);
  if (typeof v === "boolean") return Uint8Array.of(v ? 1 : 0);
  if (typeof v === "string") return bytea(v);
  return v;
}

/** An array's elements as values of its element kind, `each` reading each one; a nested array is a level of the same array. */
function coerceArray(kind: Kind, v: unknown, column: string, each: (kind: Kind, v: unknown) => unknown): unknown {
  const element = elementKind(kind);
  if (Array.isArray(v)) return v.map((e) => (Array.isArray(e) ? coerceArray(kind, e, column, each) : each(element, e)));
  // A MySQL VECTOR's bytes: no driver gives any other array of floats as bytes.
  if (element === "float" && isBytes(v)) return float32s(v, column);
  // Bun.sql's int4[] and float4[] are typed arrays.
  if (ArrayBuffer.isView(v) && !(v instanceof DataView)) return Array.from(v as unknown as ArrayLike<unknown>, (e) => each(element, e));
  return v;
}

/**
 * How a driver's own array of JSON holds each value: `text`, its text, so that the array's levels
 * are its dimensions (Slonik's tag); `decoded`, a value the driver read, which may be an array
 * itself (Bun.sql's own decoder); unknown otherwise, where each string is read as JSON text and the
 * levels are taken as they are.
 */
export type JsonElements = "text" | "decoded" | undefined;

/**
 * `v` as a Postgres value of `kind`, from the form a driver decoded it to (`coerce`): the kinds only
 * Postgres has, and an array's text, which `delim` separates; `jsonElements` says how a driver's own
 * array of JSON holds each value.
 */
export function coercePostgres(kind: Kind, v: unknown, column: string, delim = ",", jsonElements?: JsonElements): unknown {
  if (v === null || v === undefined) return null;
  const whole = wholeArrayKind(kind);
  // A whole array still in its text is the server's text, which a driver that parsed the array
  // around it left as it was.
  if (whole !== undefined) return typeof v === "string" ? textDecoder(kind)(v) : coercePostgres(whole, v, column);
  if (kind.endsWith("[]")) {
    const element = elementKind(kind);
    if (typeof v === "string") {
      const parsed = parseArray(v, (s) => coercePostgres(element, s, column), delim);
      return wholeArrayKind(element) === undefined && element !== "json" ? parsed : recordDepth(v, parsed);
    }
    // A driver that decoded each JSON value itself gives them as values, a string among them a JSON string, never text to read again.
    if (Array.isArray(v) && element === "json" && jsonElements === "decoded") return v;
    if (Array.isArray(v) && (wholeArrayKind(element) !== undefined || element === "json")) {
      // A driver's own array, as PGlite's parser gives one, whose arrays are its levels: each whole
      // array in it is still its text.
      const out = v.map((e) => (Array.isArray(e) ? coercePostgres(kind, e, column, delim, jsonElements) : coercePostgres(element, e, column)));
      // Its levels are the array's where each whole array, or each JSON value, is still its text, as the caller that passes `text` knows.
      if (wholeArrayKind(element) !== undefined || jsonElements === "text") {
        let depth = 0;
        for (let level: unknown = v; Array.isArray(level); level = level.find((e) => e !== null)) depth++;
        wholeDepths.set(out, depth);
      }
      return out;
    }
    return coerceArray(kind, v, column, (k, e) => coercePostgres(k, e, column));
  }
  // A row value, a range, a geometric type, an hstore and a money are their text where no driver parses them.
  if (isRareKind(kind)) return typeof v === "string" ? textDecoder(kind)(v) : v;
  switch (kind) {
    case "timestamptz":
      if (typeof v === "string") return instant(v);
      if (v instanceof Date) return instantOfDate(v, column);
      // Bun.sql's `infinity`.
      if (v === Infinity || v === -Infinity) return v > 0 ? "infinity" : "-infinity";
      return v;
    case "interval":
      return typeof v === "string" ? duration(v) : v;
    default:
      return coerce(kind, v, column, true);
  }
}

/**
 * A value of `a|b`: by what the driver gave, since only the value says which it is. A string is a
 * DECIMAL's or a text's, never a BIGINT's: each MySQL driver's BIGINT reaches here as a BigInt
 * already (src/decode-mysql.ts reads it by the result's own column type, and mariadb gives one).
 */
function coerceEither(kind: Kind, v: unknown, column: string): unknown {
  const kinds = kind.split("|");
  // A MySQL BIGINT is a BigInt; a SQLite INTEGER a number, exact or refused.
  if (typeof v === "bigint") return kinds.includes("int8") ? v : exactInteger(v, column);
  if (typeof v === "number") {
    // Where the column may hold a float, a number past 2^53 may be one.
    if (kinds.includes("float") || !Number.isInteger(v)) return v;
    if (kinds.includes("int")) return exactInteger(v, column);
    return kinds.includes("int8") ? bigInteger(v, column) : v;
  }
  if (v instanceof Date) return kinds.includes("timestamp") ? utcText(v, "timestamp", column, false) : kinds.includes("date") ? utcText(v, "date", column, false) : kinds.includes("timestamptz") ? instantOfDate(v, column) : v;
  if (v instanceof ArrayBuffer || (Array.isArray(v) && kinds.includes("bytes"))) return coerce("bytes", v, column);
  return v;
}
