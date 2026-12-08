// The runtime query object behind `import query from "./file.sql"`.
// Types come from the content mapper; values come from the runtime loader.
import { committed, compile, execute, executeBatch, isSignal, refuseSync, signalOf, type BatchClient, type DriverClient, type ClientFor, type Dialect, type Inputs, type Marks, type QueryModule, type Runtime, type SyncClientFor } from "./execute.ts";
import type { SqlMode } from "./engine-core.ts";
import type { CodecRuntime, Libraries, Plan } from "./codecs.ts";
import type { StandardTypedV1 } from "./standard.ts";
import { standardQuery, type StandardQueryV1 } from "./standard-query.ts";
import type { Structured } from "./rows.ts";
import { lastOfEach, type RowBuilder } from "./row.ts";
import type { Checks } from "./checks.ts";
import { allValueChecks, type ValueChecks } from "./value-checks.ts";
import { allReaders, DecodeError, numbersInJson, READ_KINDS, withKinds, writeJson, installPostgresTypes, installReaders, ParameterError, scalarKinds, stale, withinDimensions, holdsArray, holdsJsonArray, type Columns, type JsonNumbers, type PostgresTypes, type Readers } from "./values.ts";
import { postgresTypes } from "./postgres-types.ts";
import { codecRuntime } from "./codecs.ts";
import type { QueryError } from "./query-error.ts";
import type { AbortSignal, RunOptions } from "./execute.ts";
import { installPostgresCatalog, postgres, postgresCatalog, postgresDrivers } from "./decode.ts";
import { mysql, mysqlDrivers } from "./decode-mysql.ts";
import { sqlite, sqliteDrivers } from "./decode-sqlite.ts";
import { clickhouse } from "./decode-clickhouse.ts";
import { sqlserver } from "./decode-sqlserver.ts";
import { listening, retypedOf, warnRetyped, type QueryTrace } from "./trace.ts";
import { buildTime, type AnalyzeInput, type StatementDescriptor } from "./build-time.ts";

export type { BatchClient, ClickhouseClient, ClientFor, Dialect, Inputs, MysqlClient, PostgresClient, RunOptions, SqliteClient, SqlserverClient, SyncClientFor } from "./execute.ts";
export type { QueryTrace } from "./trace.ts";
export type { StandardQueryV1 } from "./standard-query.ts";
export { checks } from "./checks.ts";
export { codecRuntime, type CodecRuntime } from "./codecs.ts";
export { postgresTypes } from "./postgres-types.ts";
export type { PostgresTypes } from "./values.ts";
export { migrate, type MigrationStorage, type MigrationConnection } from "./migrate.ts";
export type { MigrateOptions } from "./build-time.ts";
export type { AnalyzeInput } from "./build-time.ts";
export type * as TypeDefs from "../spec/index.ts";
export type { ClickhouseCode, ClickhouseErrorFields, ClickhouseQueryError, MysqlCode, MysqlErrorFields, MysqlNarrowing, MysqlQueryError, PostgresCode, PostgresCondition, PostgresErrorFields, PostgresNarrowing, PostgresQueryError, QueryError, SqliteCode, SqliteErrorFields, SqliteNarrowing, SqliteQueryError, SqlserverErrorFields, SqlserverQueryError } from "./query-error.ts";
export type { MysqlErrno } from "./error-codes-mysql.ts";
export { clickhouseErrors, mysqlErrors, postgresErrors } from "./errors.ts";

/**
 * One statement's types as plain data that serializes to JSON, in Reylo Type Defs: its parameters and
 * columns with their types and nullability, its cardinality, its kind, and `sql` with the database's
 * own placeholders. It is what `reylo analyze` prints, for a tool that reads a statement's types
 * rather than running it.
 *
 * It reads the database the type check reads (`direct_url` in the project file, else `DATABASE_URL`),
 * unless `url` names another, and the project file's `allow_untyped_params`. A statement the database or the
 * engine refuses comes back with its diagnostics, each at its place, and no columns. It rejects only
 * where it cannot analyze at all: no database named, a project file it cannot read, no engine to run,
 * or a database it cannot reach. Calls with the same URL share one connection, which closes a moment
 * after the last. Each reads the catalog as it stands when it is made, so a migration run between two
 * calls shows in the second.
 *
 * It runs on Node and Bun, at build time or in a script, and the bundle of an app that does not call
 * it holds none of it.
 *
 * @preview Reylo Type Defs is a preview until 1.0.0, and a new release may change anything in
 * it. Each descriptor names the format in `$schema`.
 */
export async function analyze(input: AnalyzeInput): Promise<StatementDescriptor> {
  return buildTime().analyze(input);
}

/** How many rows a statement returns: `none` is a data-modifying statement without RETURNING. */
export type Cardinality = "many" | "one" | "maybeOne" | "none";

export type Materialize<Row, C extends Cardinality> = C extends "many" ? Row[] : C extends "one" ? Row : C extends "none" ? void : Row | null;

/**
 * Any JSON value: what a `json` or `jsonb` value is when nothing in the schema or the statement
 * gives its shape, and what any value inside JSON a statement builds is where Reylo cannot type it.
 * A key's value may be `undefined`, which a read of a missing key gives and `JSON.stringify` leaves
 * out of a parameter.
 */
export type Json = string | number | boolean | null | { [key: string]: Json | undefined } | Json[];

/** A Postgres array column or parameter under `allow_nested_arrays: true`: an array of `T` at any depth, since Postgres doesn't enforce an array's dimensions. */
export type NestedArray<T> = (T | NestedArray<T>)[];

/**
 * What a JSON parameter with no schema takes: any value `JSON.stringify` writes as JSON, as `.run()`
 * sends it. That is `Json`, and at any depth a value with a `toJSON()`, such as a `Date` or a
 * Temporal value, which writes itself as its text.
 */
export type JsonInput = string | number | boolean | null | { toJSON(key: string): unknown } | { readonly [key: string]: JsonInput | undefined } | readonly JsonInput[];

export type ReyloTypes<Params, Row, C extends Cardinality> = {
  readonly element: Row;
  readonly cardinality: C;
  readonly input: Params;
};

/**
 * What `try` returns: the value, or the error the database raised. The other field is undefined,
 * so either can be read first, as `if (result.error)`; the shape is Standard Schema's result, with one
 * error where it has a list of issues.
 */
export type TryResult<Value, E> = { readonly value: Value; readonly error?: undefined } | { readonly error: E; readonly value?: undefined };

/** A query: its statement, its parameters and result types (`Params`, `Row`), and the error its database may raise (`E`). */
export interface Query<Params, Row, C extends Cardinality, D extends Dialect, E = QueryError<D>>
  extends StandardTypedV1<Params, Materialize<Row, C>>, StandardQueryV1<Params, Materialize<Row, C>, D> {
  readonly dialect: D;
  // `sql` and `raw` carry no doc comment: each module declares them as their own text, which a
  // hover shows. `sql` is the base text: a structured parameter (`::rows`, `::row`, src/rows.ts) in a
  // MySQL insert has its column lists written again for the keys each call carries, and the
  // statement Reylo sends ends with the comment naming its file, which `sql` leaves out.
  readonly sql: string;
  readonly raw: string;
  /** Parameter names in binding order. */
  readonly params: readonly string[];
  /**
   * The `.sql` file the query was built from, relative to the project's root: a name for logs and
   * traces. Reylo's own errors about the query start with it. A query defined by hand has none.
   */
  readonly source: string | undefined;
  readonly cardinality: C;
  /**
   * Whether the engine finds nothing in the statement that could write, so that it can be run again after a lost
   * connection. False for any write, and for a query that locks rows or may call a volatile function.
   */
  readonly readOnly: boolean;
  /** Standard Query's `query`: a driver that supports Standard Query runs the import with the same input and output as `.run()`. A ClickHouse query maps no values, and runs through `.run()` alone (src/standard-query.ts). */
  readonly "~standard": StandardQueryV1.Props<Params, Materialize<Row, C>, D> & { readonly query: { readonly cardinality: C; output(rows: readonly Record<string, unknown>[]): Materialize<Row, C> } };
  readonly "~reylo": ReyloTypes<Params, Row, C>;
  /**
   * Runs the statement on the client, or on a transaction or connection taken from it. The
   * parameters are an object keyed by name (by number, `{ 1: … }`, for positional placeholders),
   * left out when the statement takes none. Always a promise, which rejects with the driver's own error.
   * After them, `{ signal }` cancels the statement: it rejects with `signal.reason`, unless the
   * database finished the statement first.
   */
  run(client: ClientFor<D>, ...args: RunArgs<Params>): Promise<Materialize<Row, C>>;
  /**
   * Runs the statement on a synchronous SQLite client (better-sqlite3, node:sqlite, bun:sqlite)
   * and returns the result itself, throwing the driver's error, so it works inside their
   * `db.transaction(fn)`, whose function cannot await.
   */
  runSync(client: SyncClientFor<D>, ...params: ParamsArg<Params>): Materialize<Row, C>;
  /**
   * Runs the statement as `run` does, and resolves to `{ value }`, or to `{ error }` where the
   * database raised an error: its code from the database's own list, and the constraint, table or
   * column it names. Every other error rejects, as from `run`: a refused connection, a client
   * Reylo cannot run on, a value Reylo refuses, and a statement `{ signal }` cancelled, which rejects
   * with `signal.reason`.
   */
  try(client: ClientFor<D>, ...args: RunArgs<Params>): Promise<TryResult<Materialize<Row, C>, E>>;
  /** `try` on a synchronous SQLite client, as `runSync`: it returns the result itself. */
  trySync(client: SyncClientFor<D>, ...params: ParamsArg<Params>): TryResult<Materialize<Row, C>, E>;
  /** The statement bound to a client, such as a transaction: `const get = q.with(tx); await get({ id: 1 })`. */
  with(client: ClientFor<D>): (...params: ParamsArg<Params>) => Promise<Materialize<Row, C>>;
  /** The statement with its parameters bound, which `batch()` runs: `await batch(env.DB, [q.bind({ id: 1 }), …])`. */
  bind(...params: ParamsArg<Params>): BoundQuery<Params, Row, C, D>;
}

/** A query with its parameters bound (`.bind()`), which `batch()` runs. */
export interface BoundQuery<Params, Row, C extends Cardinality, D extends Dialect> {
  readonly query: Query<Params, Row, C, D>;
  readonly params: Params;
}

/** Each bound query's result, as its `.run()` resolves to it, in the queries' order. */
export type BatchResults<T extends readonly BoundQuery<any, any, Cardinality, Dialect>[]> = { -readonly [K in keyof T]: BatchResult<T[K]> };
/** One bound query's result; a union of bound queries gives each one's own. */
type BatchResult<B> = B extends BoundQuery<any, infer Row, infer C, Dialect> ? Materialize<Row, C> : never;

/** What `batch()` reads of each query that `define` made, kept off the query object: its module, the naming of Reylo's errors about it, and its result from the batch's rows, published on the tracing channel as `.run()`'s is. */
type Batched = { readonly module: QueryModule; named(error: unknown): unknown; result(client: unknown, params: Record<string, unknown>, rows: () => Promise<unknown[]>): Promise<unknown> };
const batched = new WeakMap<object, Batched>();

/**
 * Runs the bound queries on Cloudflare D1 as one batch, which writes all of them or none, and
 * resolves to each one's result as its `.run()` would. Each value is checked before anything is
 * sent. A statement that fails rejects with D1's error, and nothing is written.
 */
export function batch<const T extends readonly BoundQuery<any, any, Cardinality, "sqlite">[]>(db: BatchClient, queries: T): Promise<BatchResults<T>> {
  try {
    const each = queries.map((bound) => {
      const b = batched.get(bound?.query);
      if (b === undefined) throw new TypeError("batch() takes queries with their parameters bound, as query.bind(params) returns them.");
      return { b, params: bound.params as Record<string, unknown> };
    });
    // The batch is sent when the first query's result is read, inside its trace, as `.run()` sends its
    // statement inside its own. An error before the commit fails the batch, so each query's trace
    // reports it; each query's rows are read in its own.
    let all: Promise<(() => Promise<unknown[]>)[]> | undefined;
    const sent = () => (all ??= executeBatch(db, each.map(({ b, params }) => ({ query: b.module, params, named: b.named }))));
    return Promise.all(each.map(({ b, params }, i) => b.result(db, params, () => sent().then((read) => read[i]!())))) as Promise<BatchResults<T>>;
  } catch (error) {
    return Promise.reject(error);
  }
}

/** The parameters argument, always an object: required when the statement takes any, optional when it takes none. */
export type ParamsArg<Params> = {} extends Params ? [params?: Params] : [params: Params];

/** The parameters argument, then the options (`{ signal }`): the parameters may be left out, as `{}` or `undefined` before options, when the statement takes none. */
export type RunArgs<Params> = {} extends Params ? [params?: Params, options?: RunOptions] : [params: Params, options?: RunOptions];

export type QueryDefinition = {
  dialect: Dialect;
  /** The statement as written, Reylo's placeholders in place: the query's `raw`. */
  sql: string;
  params: readonly string[];
  /**
   * The statement as the engine compiled it for the database, the query's `sql`, and its binding
   * order: every build step puts them in the module. A query defined by hand without them is taken
   * as written: `sql` is the statement the database receives, in its own placeholders (`$1` on
   * Postgres, `?` on MySQL and SQLite), and `params` its binding order, one name per value.
   */
  text?: string;
  order?: readonly string[];
  /** Each placeholder's place in `text` (else `sql`), `[start, end]` at JavaScript's offsets, in text order, as the engine found them: a build step writes them for Postgres and MySQL. Slonik, whose tag takes the statement in pieces, and mysql2 on a server that refuses prepared statements, where Reylo writes the values into the text, refuse a query without them. */
  marks?: Marks;
  /** How the MySQL session the statement was built on reads strings, where another `sql_mode` would read it otherwise: a build step writes it, and Reylo writes values into the text only on a session that reads it the same way. */
  sqlMode?: SqlMode;
  /** Each parameter's type, by name, as the engine found it: every build step puts it in the module, and a driver that binds some values wrong gets them converted by it. */
  inputs?: Inputs;
  /** Each output column's name and kind (src/values.ts), in order: every build step puts them in the module, and the run time gives each value its kind by them. */
  columns?: Columns;
  /** Where each JSON column, by position beside `columns`, holds a 64-bit integer or, on Postgres, a float or a decimal that may be NaN or an infinity, which Postgres writes there as text, `null` for one that holds none: a build step puts it in the module, and the run time refuses such an integer past 2^53 - 1 and gives each such float or decimal as the number it is. */
  nonFinite?: readonly (JsonNumbers | null)[];
  /** Each row as an object of the columns' names, one shape for every row (src/row.ts): every build step writes it beside `columns`; a query defined by hand without it builds the same object in a loop. */
  row?: RowBuilder;
  /** The result key: output columns, by name, no two rows of the result agree on all of, where the analysis proves one for a result that can hold more than one row. A build step puts it in the module; the query's Standard Query `key` (src/standard-query.ts). */
  key?: readonly string[];
  /** Whether the statement's ORDER BY orders its rows totally, so the order is the same on every run, where the analysis proves it. A build step puts it in the module; the query's Standard Query `ordered` (src/standard-query.ts). */
  ordered?: boolean;
  /** The columns that hold a family the project file's `js.codecs` gives another type, by name, each with where in its value the codecs stand (src/codecs.ts): a build step writes them where there are any. */
  codecs?: Readonly<Record<string, Plan>>;
  /** The classes the codecs build values with (`decimal`, the class of `js.codecs.decimal`'s library), which a build step's module imports from the app's install where a codec needs one. */
  libraries?: Libraries;
  /** `js.codecs` at run time, `codecRuntime` from "reylo": a build step passes it where `codecs` or a parameter names a codec, so that an app none of whose statements holds such a value bundles none of it. A query defined with `defineQuery` has it. */
  codecRuntime?: CodecRuntime;
  /** Postgres's rarer types at run time, `postgresTypes` from "reylo": a build step passes it where the statement reads or binds a row value, a range, a geometric type, an hstore or a money, so that an app none of whose statements does bundles none of it. A query defined with `defineQuery` has it. */
  postgresTypes?: PostgresTypes;
  /** Postgres's readers of the kinds its columns hold whose text is not the value itself (`readInt8`, `readTimestamptz`, …, from "reylo"), by kind: a build step passes the ones the statement reads, so that an app bundles the readers its statements use and no other. A query defined with `defineQuery` has every one. */
  readers?: Readers;
  /** The reading of the numbers inside a JSON column's document, `nonFinite`'s plans: a build step passes it where a column has one. A query defined with `defineQuery` has it. */
  jsonNumbers?: typeof numbersInJson;
  /** The writer of a JSON parameter's text: a build step passes it where a parameter is JSON. A query defined with `defineQuery` has it. */
  jsonWriter?: typeof writeJson;
  /** The hold of a Postgres array column to its dimensions (`arrayDimensions`): a build step passes it where a column holds an array. A query defined with `defineQuery` has it. */
  dimensions?: typeof withinDimensions;
  /** The checks of a parameter's value by its kind (`timeCheck`, `binaryCheck`, `nonFiniteCheck`): a build step passes the ones its parameters need. A query defined with `defineQuery` has every one. */
  valueChecks?: ValueChecks;
  /** The drivers the statement runs on, in the order they are tried: a build step passes the ones its project installs, so that an app bundles those drivers' code and no other. A query defined with `defineQuery` runs on every one. */
  drivers?: readonly DriverClient<any, any>[];
  /** Each structured parameter in a MySQL insert, with the lists of `text` the run time writes again for the keys a call carries (a Postgres or SQLite insert copies its defaults instead). */
  structured?: readonly Structured[];
  /** The `.sql` file, relative to the project's root and written with `/`: the query's `source`. Every build step puts it in the module. */
  source?: string;
  /** Whether a Postgres array column may hold nested arrays, as a build step writes where the project file says `allow_nested_arrays: true`: none is refused. */
  nestedArrays?: boolean;
  /** Whether the statement Reylo sends carries a sqlcommenter comment naming `source` (src/sqlcommenter.ts), as a build step writes unless the project file says `sqlcommenter: false`. The query's `sql` leaves it out. */
  sqlcommenter?: boolean;
  cardinality?: Cardinality;
  /** Whether the result is the one column's values rather than rows that hold them, as a build step writes where the statement gives the column no name: the query's `Row` is that value's type. */
  value?: boolean;
  /** Whether the engine finds nothing in the statement that could write: the query's `readOnly`. */
  readOnly?: boolean;
  /** The checks of a typed JSON, structured or cast parameter, `checks` from "reylo": a build step passes them where the statement has one, so that an app none of whose statements has one bundles none of them. */
  checks?: Checks;
};

/** The value of a row of one column. Its key is a name the database or the driver made up, which can differ from the one the analysis read, so the value is read without it. */
function onlyValue(row: unknown): unknown {
  for (const name in row as Record<string, unknown>) return (row as Record<string, unknown>)[name];
  return undefined;
}

/** A Postgres query's readers, installed for the process where they cover every kind its columns hold; a query whose own readers leave one out is refused, as one an earlier reylo wrote would be. */
function checkReaders(columns: Columns | undefined, readers: Readers | undefined, source: string | undefined): void {
  if (readers) installReaders(readers);
  for (const [, kind] of columns ?? []) {
    for (const k of scalarKinds(kind)) {
      if (READ_KINDS.test(k) && !readers?.[k]) throw stale(source, `the reader of a Postgres ${k}`);
    }
  }
}

/** Each dialect's drivers, every one, for a query defined by hand; a dialect whose module names none runs on its runtime's own. */
const DRIVERS: { readonly [D in Dialect]: readonly DriverClient<D, any>[] | undefined } = { postgres: postgresDrivers, mysql: mysqlDrivers, sqlite: sqliteDrivers, clickhouse: undefined, sqlserver: undefined };

/** Each dialect's half of the run time, for a query defined by hand, which names its dialect. */
const RUNTIMES: { readonly [D in Dialect]: Runtime<D> } = { postgres, mysql, sqlite, clickhouse, sqlserver };

/**
 * A query, from its definition: a query defined by hand names its dialect. A module a build step
 * writes calls its dialect's own define function instead (`definePostgresQuery`, `defineMysqlQuery`,
 * `defineSqliteQuery`, `defineSqlserverQuery`), which alone names that dialect's half of the run time,
 * so that a bundle holds no other dialect's drivers and error codes.
 */
export function defineQuery<Params, Row, C extends Cardinality, D extends Dialect>(def: QueryDefinition & { dialect: D; cardinality?: C }): Query<Params, Row, C, D> {
  // A query defined by hand may name no columns, whose created types the catalog says.
  if (def.dialect === "postgres") installPostgresCatalog(postgresCatalog);
  const drivers = def.drivers ?? DRIVERS[def.dialect];
  const postgres = def.dialect === "postgres" ? { postgresTypes: def.postgresTypes ?? postgresTypes, readers: def.readers ?? allReaders } : {};
  if (def.dialect === "postgres") installReaders(postgres.readers!);
  const inputs = withKinds(def.inputs, def.dialect);
  return define(RUNTIMES[def.dialect] as Runtime<D>, { ...def, ...(inputs ? { inputs } : {}), codecRuntime: def.codecRuntime ?? codecRuntime, jsonNumbers: def.jsonNumbers ?? numbersInJson, jsonWriter: def.jsonWriter ?? writeJson, valueChecks: def.valueChecks ?? allValueChecks, dimensions: def.dimensions ?? withinDimensions, ...(drivers ? { drivers } : {}), ...postgres });
}

/** A Postgres query, as a module a build step writes defines one (`defineQuery`). */
export function definePostgresQuery<Params, Row, C extends Cardinality>(def: Omit<QueryDefinition, "dialect"> & { cardinality?: C }): Query<Params, Row, C, "postgres"> {
  checkReaders(def.columns, def.readers, def.source);
  // An array column is held to its dimensions after the statement answers, so a module without the
  // hold is refused here, before a write it returns from could commit.
  if (!def.dimensions && lastOfEach(def.columns ?? []).some(([, kind]) => (def.nestedArrays ? holdsJsonArray(kind) : holdsArray(kind)))) throw stale(def.source, "arrayDimensions, which holds each array column to its dimensions");
  return define(postgres, def);
}

/** A MySQL query, as a module a build step writes defines one (`defineQuery`). */
export function defineMysqlQuery<Params, Row, C extends Cardinality>(def: Omit<QueryDefinition, "dialect"> & { cardinality?: C }): Query<Params, Row, C, "mysql"> {
  return define(mysql, def);
}

/** A SQLite query, as a module a build step writes defines one (`defineQuery`). */
export function defineSqliteQuery<Params, Row, C extends Cardinality>(def: Omit<QueryDefinition, "dialect"> & { cardinality?: C }): Query<Params, Row, C, "sqlite"> {
  return define(sqlite, def);
}

/** A SQL Server query, as a module a build step writes defines one (`defineQuery`). */
export function defineSqlserverQuery<Params, Row, C extends Cardinality>(def: Omit<QueryDefinition, "dialect"> & { cardinality?: C }): Query<Params, Row, C, "sqlserver"> {
  return define(sqlserver, def);
}

/** A ClickHouse query, as a module a build step writes defines one (`defineQuery`). */
export function defineClickhouseQuery<Params, Row, C extends Cardinality>(def: Omit<QueryDefinition, "dialect"> & { cardinality?: C }): Query<Params, Row, C, "clickhouse"> {
  return define(clickhouse, def);
}

function define<Params, Row, C extends Cardinality, D extends Dialect>(runtime: Runtime<D>, def: Omit<QueryDefinition, "dialect"> & { cardinality?: C }): Query<Params, Row, C, D> {
  const dialect = runtime.dialect;
  if (def.postgresTypes) installPostgresTypes(def.postgresTypes);
  const cardinality = (def.cardinality ?? "many") as C;
  // Reylo's own errors about the query start with its file.
  const where = def.source ? `${def.source}: ` : "";
  // What the run time reads, kept off the query object, whose `sql` is the compiled statement.
  const module: QueryModule<D> = {
    dialect,
    runtime,
    sql: def.sql,
    params: def.params,
    text: def.text,
    order: def.order,
    marks: def.marks,
    sqlMode: def.sqlMode,
    inputs: def.inputs,
    columns: def.columns,
    nonFinite: def.nonFinite,
    row: def.row,
    key: def.key,
    ordered: def.ordered,
    cardinality,
    value: def.value,
    readOnly: def.readOnly,
    codecs: def.codecs,
    libraries: def.libraries,
    codecRuntime: def.codecRuntime,
    structured: def.structured,
    source: def.source,
    sqlcommenter: def.sqlcommenter,
    nestedArrays: def.nestedArrays,
    checks: def.checks,
    drivers: def.drivers,
    jsonNumbers: def.jsonNumbers,
    jsonWriter: def.jsonWriter,
    valueChecks: def.valueChecks,
    dimensions: def.dimensions,
  };
  const query: Query<Params, Row, C, D> = {
    dialect,
    sql: compile(module).text,
    raw: def.sql,
    params: def.params,
    source: def.source,
    cardinality,
    readOnly: def.readOnly ?? false,
    "~standard": {
      version: 1,
      vendor: "reylo",
      query: standardQuery(module, (rows) => materialize(rows as Row[])) as ReturnType<typeof standardQuery<D, Materialize<Row, C>>> & { readonly cardinality: C },
    },
    "~reylo": undefined as unknown as ReyloTypes<Params, Row, C>,
    run: ((client: ClientFor<D>, params?: Params, options?: RunOptions) => call(client, params, options)) as Query<Params, Row, C, D>["run"],
    runSync: ((client: SyncClientFor<D>, params?: Params, ...rest: unknown[]) => {
      argumentsOf(".runSync()", params, rest, false);
      const values = (params ?? {}) as Record<string, unknown>;
      const runOnce = () => {
        try {
          if (!runtime.executeSync) throw refuseSync(`a ${dialect} statement has none`);
          return materialize(runtime.executeSync(client, module, values) as Row[]);
        } catch (error) {
          throw named(error);
        }
      };
      const tracing = listening();
      return tracing ? tracing.traceSync(runOnce, trace(client, values, true)) : runOnce();
    }) as Query<Params, Row, C, D>["runSync"],
    try: ((client: ClientFor<D>, params?: Params, options?: RunOptions) =>
      call(client, params, options).then(
        (value) => ({ value }),
        async (error) => {
          // A statement the signal cancelled rejects with its reason, even where the database
          // reported the cancellation as its own error, or the reason is one.
          if (options?.signal?.aborted && error === options.signal.reason) throw error;
          const read = await runtime.readError(error);
          if (read) return { error: read };
          throw error;
        },
      )) as Query<Params, Row, C, D>["try"],
    trySync: ((client: SyncClientFor<D>, params?: Params, ...rest: unknown[]) => {
      // A call made wrong is thrown, as `.runSync()` throws it, never returned as the database's error.
      argumentsOf(".trySync()", params, rest, false);
      try {
        return { value: query.runSync(client, ...([params] as ParamsArg<Params>)) };
      } catch (error) {
        const read = runtime.readErrorSync?.(error);
        if (read) return { error: read };
        throw error;
      }
    }) as Query<Params, Row, C, D>["trySync"],
    with: ((client: ClientFor<D>) =>
      (params?: Params, ...rest: unknown[]) => {
        try {
          argumentsOf("the function .with() returns", params, rest, false, true);
        } catch (error) {
          return Promise.reject(error);
        }
        return run(client, params ?? ({} as Params), undefined);
      }) as Query<Params, Row, C, D>["with"],
    bind: ((params?: Params) => ({ query, params: params ?? ({} as Params) })) as Query<Params, Row, C, D>["bind"],
  };
  batched.set(query, {
    module,
    named,
    result(client, params, rows) {
      const read = (context?: QueryTrace) =>
        rows().then((r) => {
          try {
            return materialize(retyped(r, context) as Row[]);
          } catch (error) {
            throw committed(named(error));
          }
        });
      const tracing = listening();
      if (!tracing) return read();
      const context = trace(client, params, false);
      return tracing.tracePromise(() => read(context), context);
    },
  });
  // `.run()`, `.try()` and the function `.with()` returns, `.run()` and `.try()` with the options after the parameters.
  function call(client: ClientFor<D>, params: Params | undefined, options: RunOptions | undefined): Promise<Materialize<Row, C>> {
    let signal: AbortSignal | undefined;
    try {
      signal = argumentsOf(".run()", params, [options], true);
    } catch (error) {
      return Promise.reject(error);
    }
    return run(client, params ?? ({} as Params), signal);
  }
  // What follows the client in every way to run the statement: the parameters, then the options,
  // which `.run()` and `.try()` alone take. The others refuse them, and a signal among the
  // parameters, rather than run a statement nothing can cancel as though it could be. The function
  // `.with()` returns is also a callback (`inputs.map(q.with(db))`), so it refuses only an argument
  // that carries a signal, and lets a caller's index and array through.
  function argumentsOf(method: string, params: Params | undefined, rest: readonly unknown[], takesOptions: boolean, callback = false): AbortSignal | undefined {
    const options = rest[0];
    if (!takesOptions && rest.some((a) => (callback ? carriesSignal(a) : a !== undefined))) {
      throw new TypeError(`${where}Only .run() and .try() take options after the parameters: ${method} takes the parameters alone.`);
    }
    const signal = takesOptions ? signalOf(options) : undefined;
    // A signal among the parameters of a statement that takes none of that name was meant as an option, and would cancel nothing.
    if (params !== null && typeof params === "object" && Object.hasOwn(params, "signal") && !def.params.includes("signal")) {
      throw new TypeError(
        takesOptions
          ? `${where}The statement takes no parameter named signal: pass the signal in the options after the parameters, as .run(db, ${def.params.length ? "{ ... }" : "{}"}, { signal }).`
          : `${where}The statement takes no parameter named signal, and ${method} takes no signal: only .run() and .try() do.`,
      );
    }
    return signal;
  }
  function carriesSignal(a: unknown): boolean {
    return isSignal(a) || (a !== null && typeof a === "object" && Object.hasOwn(a, "signal"));
  }
  // `.run()`, `.try()` and the function `.with()` returns, published on the tracing channel as one
  // call each (src/trace.ts).
  function run(client: ClientFor<D>, params: Params, signal: AbortSignal | undefined): Promise<Materialize<Row, C>> {
    const tracing = listening();
    if (!tracing) return runOnce(client, params, signal);
    const context = trace(client, params as Record<string, unknown>, false);
    return tracing.tracePromise(() => runOnce(client, params, signal, context), context);
  }
  function trace(client: unknown, params: Record<string, unknown>, sync: boolean): QueryTrace {
    return { query: query as unknown as QueryTrace["query"], client, params, sync };
  }
  // A synchronous client answers before run returns, but its rows and its error still come
  // back through the promise, so run means the same on every client.
  // A signal already aborted sends nothing (src/execute.ts, `takeSignal`, for one that aborts later).
  function runOnce(client: ClientFor<D>, params: Params, signal: AbortSignal | undefined, context?: QueryTrace): Promise<Materialize<Row, C>> {
    try {
      if (signal?.aborted) return Promise.reject(signal.reason);
      const rows = execute(client, module, params as Record<string, unknown>, signal);
      return Array.isArray(rows)
        ? Promise.resolve(materialize(rows as Row[]))
        : rows.then(
            (rows) => materialize(retyped(rows, context) as Row[]),
            (error) => Promise.reject(signal?.aborted && error === signal.reason ? error : named(retyped(error, context))),
          );
    } catch (error) {
      return Promise.reject(named(error));
    }
  }
  // The columns the decoder found retyped since the build (src/trace.ts, `markRetyped`): on the
  // call's trace, and in one warning per query in a process.
  let warned = false;
  function retyped<T>(rows: T, context: QueryTrace | undefined): T {
    const changed = retypedOf(rows);
    if (changed === undefined) return rows;
    if (context) context.changed = changed.map(([column]) => column);
    if (!warned) {
      warned = true;
      warnRetyped(def.source, changed);
    }
    return rows;
  }
  // Reylo's errors about a parameter's value or a column's value take the file, as the row counts'
  // below do. The driver's own errors, and Reylo's about the client, pass through as they are.
  function named(error: unknown): unknown {
    if (where && (error instanceof ParameterError || error instanceof DecodeError) && !error.message.startsWith(where)) {
      const message = error.message;
      error.message = where + message;
      // V8 writes the stack when it is first read, with the message as it is then; a stack written
      // earlier (read before, or on Bun) still has the old message in its first line.
      if (typeof error.stack === "string" && !error.stack.includes(error.message)) error.stack = error.stack.replace(message, () => error.message);
    }
    return error;
  }
  const element = def.value ? onlyValue : (row: unknown) => row;
  function materialize(rows: Row[]): Materialize<Row, C> {
    switch (cardinality) {
      case "none":
        return undefined as Materialize<Row, C>;
      case "many":
        return (def.value ? rows.map(onlyValue) : rows) as Materialize<Row, C>;
      case "one":
        if (rows.length !== 1) throw new Error(`${where}Expected exactly one row, got ${rows.length}`);
        return element(rows[0]) as Materialize<Row, C>;
      default:
        if (rows.length > 1) throw new Error(`${where}Expected at most one row, got ${rows.length}`);
        return (rows.length ? element(rows[0]) : null) as Materialize<Row, C>;
    }
  }
  return query;
}
