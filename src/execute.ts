// Runtime execution over a caller-supplied client, typed structurally so that
// reylo has no dependency (not even a type-only one) on any driver package.
// Each type is the smallest slice of the real driver that execution needs, and
// the query's dialect selects which clients are accepted at compile time. A
// transaction, savepoint, reserved or checked-out connection has the same shape
// as the client it came from, so it is accepted wherever that client is.
//
// Each database's drivers, errors and raw values are its own module's (`Runtime` below), which
// this module never imports: a query reaches them through its module, so that a bundle holds only
// the databases its queries are written for.

import { readingRetyped, retypedOf } from "./trace.ts";
import type { QueryError } from "./query-error.ts";
import { given, isLevel, ParameterError, stale, type numbersInJson, type withinDimensions, type writeJson, rowMasks, vectorText, type Columns, type JsonNumbers, type Kind } from "./values.ts";
import { schemaOf, type EngineType } from "./engine-type.ts";
import { withSqlcommenter } from "./sqlcommenter.ts";
import type { JsonSchema } from "./engine-type.ts";
import type { SqlMode } from "./engine-core.ts";
import type { ValueChecks } from "./value-checks.ts";
import type { Checks } from "./checks.ts";
import type { Members, Structured } from "./rows.ts";
import type { RowBuilder } from "./row.ts";
import type { CodecRuntime, Libraries, Plan } from "./codecs.ts";

export type Dialect = "postgres" | "mysql" | "sqlite" | "clickhouse" | "sqlserver";

/**
 * pg's Pool, Client and PoolClient; PGlite and its transactions; Neon's Pool and Client;
 * pg-promise's database, tasks and transactions; @vercel/postgres; Drizzle's Postgres driver's
 * Pool and Connection: query(text, values) → { rows } (pg-promise resolves to the rows themselves,
 * and its types say any).
 */
export type PgQueryClient = {
  query(text: string, values?: any[]): PromiseLike<{ rows: unknown[] }>;
  /** mariadb's query() resolves to any as well; its escapeId() tells it apart. */
  escapeId?: never;
};
/**
 * Neon's neon() function from 1.0: query(text, values) → rows. Its transaction() tells it from
 * mysql2/promise, whose query(text, values) resolves to a [rows, fields] array as well.
 */
export type NeonHttpClient = {
  query(text: string, values?: any[]): PromiseLike<Record<string, unknown>[]>;
  transaction(...args: any[]): unknown;
};
/** postgres.js `sql`, its begin and savepoint transactions and reserved connections; Bun.sql, likewise: unsafe(text, params) → rows. */
export type UnsafeClient = {
  unsafe(text: string, params?: any[]): PromiseLike<unknown[]>;
};
/** Bun.sql on MySQL or SQLite; commitDistributed() tells it from postgres.js, which has unsafe() too. */
export type BunSqlClient = UnsafeClient & { commitDistributed(name: string): Promise<unknown> };
/** Neon's neon() function before 1.0, which is called with (text, params). */
export type CallableClient = (text: string, params?: any[]) => PromiseLike<unknown[] | { rows: unknown[] }>;
/** Slonik's pool, connections, transactions and savepoints, whose query() takes only its sql tag's queries. */
export type SlonikClient = { query(sql: any): PromiseLike<unknown>; maybeOneFirst(...args: any[]): unknown; anyFirst(...args: any[]): unknown };
/**
 * mysql2/promise Pool, Connection and PoolConnection (→ [rows, fields]); PlanetScale's Connection,
 * Client and transaction from 1.x (→ { rows }). PlanetScale 2.0 binds no parameters, so its
 * execute(query, options) is not one of these.
 */
export type MysqlExecuteClient = {
  execute(text: string, values?: any[]): PromiseLike<[unknown, unknown] | { rows: unknown[]; statement: string }>;
};
/** mysql2's callback Pool, Connection and PoolConnection, run through their promise() wrapper. */
export type Mysql2CallbackClient = { promise(): MysqlExecuteClient };
/** mariadb's Pool, Connection and PoolConnection: query(text, values) → rows, or an OK packet for a write. */
export type MariadbClient = {
  query(text: string, values?: any): Promise<unknown>;
  batch(text: string, values?: any): Promise<unknown>;
};
/** The same from mariadb's callback API (`mariadb/callback`): query(text, values, callback). */
export type MariadbCallbackClient = {
  query(text: string, values: any, callback: (error: Error | null, rows?: any) => void): void;
  batch(text: string, values: any, callback: (error: Error | null, result?: any) => void): void;
};
/**
 * better-sqlite3, node:sqlite's DatabaseSync, bun:sqlite's Database and the Database of Turso's
 * `@tursodatabase/database/compat`, which answer at once: `runSync` takes them and returns the
 * result itself, so it works inside their `db.transaction(fn)`, whose function must not await.
 */
export type SyncSqliteClient = {
  prepare(sql: string): { all(...params: any[]): unknown[] };
};
/**
 * The `oo1` Database of SQLite Wasm, `@sqlite.org/sqlite-wasm`, and the `OpfsDb` and
 * `OpfsSAHPoolDb` that keep one in the browser's origin-private file system, which answer at once:
 * `runSync` takes them. Their statements have no all(), and are read row by row with step().
 */
export type SqliteWasmDatabase = {
  prepare(sql: string): { bind(values: any[]): unknown; step(): boolean; get(row: any[]): unknown[]; getColumnNames(): string[]; finalize(): unknown };
  selectObjects(sql: string, bind?: any): unknown[];
};
/**
 * sql.js's Database, which answers at once: `runSync` takes it. Its statements have no all(), and
 * are read row by row with step(), every INTEGER as a BigInt.
 */
export type SqlJsDatabase = {
  prepare(sql: string): { bind(values?: any): boolean; step(): boolean; get(params?: any, config?: { useBigInt?: boolean }): unknown[]; getColumnNames(): string[]; free(): boolean };
  getRowsModified(): number;
};
/**
 * A SQLite-backed Durable Object's SQL storage, `ctx.storage.sql`: exec(sql, ...values) answers at
 * once with a cursor, so `runSync` takes it, inside `ctx.storage.transactionSync(fn)` too.
 */
export type DurableObjectSql = {
  exec(query: string, ...bindings: any[]): { toArray(): unknown[] };
  readonly databaseSize: number;
};
/** A Durable Object's storage, `ctx.storage`, which `drizzle-orm/durable-sqlite` keeps: `run` takes its `sql`. */
export type DurableObjectStorage = { readonly sql: DurableObjectSql };
/** Cloudflare D1's database and sessions: prepare(sql).bind(...values).all() → { results }. */
export type D1Client = {
  prepare(sql: string): { bind(...values: any[]): { all(): Promise<{ results: unknown[] }> } };
};
/** The clients `batch()` takes: Cloudflare D1's database and sessions, whose batch() runs D1's statements as one, and a Drizzle database over one. */
export type BatchClient = (D1Client & { batch(statements: any[]): Promise<unknown[]> }) | DrizzleDatabase<D1Client & { batch(statements: any[]): Promise<unknown[]> }>;
/** @libsql/client's Client and Transaction: execute({ sql, args }) → { rows }. */
export type LibsqlClient = {
  execute(statement: { sql: string; args: any[] }): Promise<{ rows: unknown[] }>;
  /** mariadb's execute() takes an object with sql and resolves to any; executeMultiple() tells libSQL apart. */
  executeMultiple(sql: string): Promise<unknown>;
};
/**
 * Turso's new engine, `@tursodatabase/database`: the Database `connect()` resolves to and the
 * Transaction `transactionAsync()` hands its callback, whose statements answer through a promise:
 * prepare(sql).all(...values) → rows. Its types say prepare() returns a promise of the statement
 * from 0.6, and the statement itself before; it returns the statement itself in every release.
 */
export type TursoClient = {
  prepare(sql: string): TursoStatement | PromiseLike<TursoStatement>;
  /** postgres.js's transaction has a prepare(name) of any type too; exec() tells Turso's apart. */
  exec(sql: string): Promise<unknown>;
  /** Turso Cloud's HTTP client, @tursodatabase/serverless, has reconnect(), and its statement's all() takes one array: run refuses it. */
  reconnect?: never;
};
type TursoStatement = { all(...params: any[]): Promise<unknown[]> };
/** The sqlite3 package's callback Database: all(sql, params, callback). */
export type Sqlite3Client = {
  all(sql: string, params: any[], callback: (error: Error | null, rows: any[]) => void): unknown;
  /** Turso Cloud's HTTP client has an all(sql, ...values) that this type would take, and reconnect(), which sqlite3's Database lacks. */
  reconnect?: never;
};
/** The sqlite package's promise Database: all(sql, params) → rows. */
export type SqlitePromiseClient = {
  all(sql: string, params?: any): Promise<unknown[]>;
  getDatabaseInstance(): unknown;
};

/**
 * A Drizzle database over one of these clients (`drizzle(pool)`, whose `$client` is the pool):
 * `run` runs on the driver client underneath, so the values are what Reylo decodes on that driver.
 */
export type DrizzleDatabase<C> = { readonly $client: C };
/**
 * A transaction or savepoint a Drizzle database hands out (`db.transaction(async (tx) => …)`),
 * which `run` runs on through the transaction's own connection. Each dialect's is known by what
 * only it has: `setTransaction()` on Postgres, `get()` and `all()` on SQLite, neither on MySQL.
 */
export type DrizzlePgTransaction = { rollback(): never; setTransaction(config: any): Promise<unknown> };
export type DrizzleMysqlTransaction = { rollback(): never; execute(query: any): unknown; setTransaction?: never; get?: never };
export type DrizzleSqliteTransaction = { rollback(): never; get(query: any): unknown; all(query: any): unknown };
/** A transaction of a synchronous SQLite driver's Drizzle database, whose `all()` returns the rows themselves. */
export type DrizzleSyncSqliteTransaction = { rollback(): never; get(query: any): unknown; all(query: any): unknown[] };
/**
 * A Knex instance, or a transaction or savepoint it hands out (`knex.transaction(async (trx) => …)`):
 * `run` runs on a connection its `client` acquires from the pool and releases after, which inside
 * a transaction is the transaction's own, so the values are what Reylo decodes on that driver
 * (`pg`, `mysql2`, `better-sqlite3` or `sqlite3`). Knex types `client` as any, so the type cannot
 * say which database an instance is for: a statement for another one is refused when it runs.
 */
export type KnexClient = {
  readonly client: { acquireConnection(): Promise<unknown>; releaseConnection(connection: any): unknown };
  raw(...args: any[]): unknown;
  transaction(...args: any[]): unknown;
};
// Each dialect's drivers' own clients, once: a Drizzle database takes any of them as its `$client`,
// so a driver added to the list is taken under Drizzle too.
type PostgresDriverClient = PgQueryClient | NeonHttpClient | UnsafeClient | CallableClient | SlonikClient;
type MysqlDriverClient = MysqlExecuteClient | Mysql2CallbackClient | MariadbClient | MariadbCallbackClient | BunSqlClient;
type SyncSqliteDriverClient = SyncSqliteClient | SqliteWasmDatabase | SqlJsDatabase | DurableObjectSql;
type SqliteDriverClient = SyncSqliteDriverClient | D1Client | LibsqlClient | TursoClient | Sqlite3Client | SqlitePromiseClient | BunSqlClient;
/** Every Postgres client `run` takes, or a transaction, savepoint or connection taken from one. */
export type PostgresClient = PostgresDriverClient | DrizzleDatabase<PostgresDriverClient> | DrizzlePgTransaction | KnexClient;
/** Every MySQL client `run` takes, or a transaction or connection taken from one. */
export type MysqlClient = MysqlDriverClient | DrizzleDatabase<MysqlDriverClient> | DrizzleMysqlTransaction | KnexClient;
/**
 * `@clickhouse/client`'s and `@clickhouse/client-web`'s client: exec() runs a statement and hands
 * back the response's bytes, which Reylo reads itself.
 */
export type ClickhouseClient = { exec(params: any): PromiseLike<unknown>; query(params: any): PromiseLike<unknown>; insert(params: any): PromiseLike<unknown>; command(params: any): PromiseLike<unknown> };
/**
 * mssql's ConnectionPool and Transaction, which make a request for each statement (`request()`),
 * and a Request of either: input(name, type, value) and query(text) → { recordset }.
 */
export type MssqlClient = { request(): unknown; begin?(...args: any[]): unknown; connect?(...args: any[]): unknown } | { input(name: string, ...args: any[]): unknown; query(text: string): PromiseLike<unknown>; batch(text: string): PromiseLike<unknown> };
/** Every SQL Server client `run` takes, or a transaction or a request taken from one. */
export type SqlserverClient = MssqlClient;
/** Every SQLite client `run` takes, or a transaction taken from one. */
export type SqliteClient = SqliteDriverClient | DrizzleDatabase<SqliteDriverClient | DurableObjectStorage> | DrizzleSqliteTransaction | KnexClient;

// Each dialect's clients are one named union, so a hover over `run` reads
// `run(client: PostgresClient, …)` rather than listing every client's shape.
export type ClientFor<D extends Dialect> = D extends "postgres" ? PostgresClient : D extends "mysql" ? MysqlClient : D extends "clickhouse" ? ClickhouseClient : D extends "sqlserver" ? SqlserverClient : SqliteClient;

/** The clients `runSync` takes: the synchronous SQLite drivers, and none for Postgres or MySQL. */
export type SyncClientFor<D extends Dialect> = D extends "sqlite" ? SyncSqliteDriverClient | DrizzleDatabase<SyncSqliteDriverClient | DurableObjectStorage> | DrizzleSyncSqliteTransaction : never;

export type QueryModule<D extends Dialect = Dialect> = {
  readonly dialect: D;
  /** The statement as written, with Reylo's placeholders (`:id`) left in place: the query's `raw`. */
  readonly sql: string;
  /** Parameter names in placeholder order, so an object of params binds positionally. */
  readonly params: readonly string[];
  /** The statement as the engine compiled it for the database, when a build step ran: the query's `sql`. A query without it is taken as written (`compile` below). */
  readonly text?: string | undefined;
  /** The binding order for `text`: one name per placeholder of the rewritten statement. */
  readonly order?: readonly string[] | undefined;
  /** Each placeholder's place in `text`, as the engine found it: where Reylo splits the statement for a driver that takes it in pieces (Slonik's tag) or writes the values into it (mysql2 on a server that refuses prepared statements, src/decode-mysql.ts). A ClickHouse placeholder carries its parameter's type, which Reylo reads at its mark to write the value (src/decode-clickhouse.ts). A build step writes them for every dialect; those two drivers and a ClickHouse statement with parameters refuse a query without them. */
  readonly marks?: Marks | undefined;
  /** How the MySQL session the statement was built on reads strings, where another `sql_mode` would read the statement otherwise: Reylo writes values into its text only on a session that reads it the same way (src/decode-mysql.ts). */
  readonly sqlMode?: SqlMode | undefined;
  /** What the analysis found of each parameter, by name (every build step puts it in the module). */
  readonly inputs?: Inputs | undefined;
  /** Each output column's name and kind (src/values.ts), in order: what the run time gives each value (every build step puts it in the module). */
  readonly columns?: Columns | undefined;
  /** Where each JSON column, by position beside `columns`, holds a 64-bit integer, whose number past 2^53 - 1 the run time refuses, or on Postgres a float or a decimal that may be NaN or an infinity, which the run time gives as that number, or a Postgres array it holds to one level (src/values.ts, `numbersInJson`); `null` for a column that holds none. */
  readonly nonFinite?: readonly (JsonNumbers | null)[] | undefined;
  /** The reading of `nonFinite`'s plans (src/values.ts, `numbersInJson`), which a build step passes where a column has one. */
  readonly jsonNumbers?: typeof numbersInJson | undefined;
  /** The writer of a JSON parameter's text (src/values.ts, `writeJson`), which a build step passes where a parameter is JSON. */
  readonly jsonWriter?: typeof writeJson | undefined;
  /** Each row as an object of the columns' names, one shape for every row (src/row.ts): every build step puts it in the module, beside `columns`. */
  readonly row?: RowBuilder | undefined;
  /** The result key: output columns, by name, that identify each row of the result, where the analysis proves one. */
  readonly key?: readonly string[] | undefined;
  /** Whether the statement's ORDER BY orders its rows totally, where the analysis proves it. */
  readonly ordered?: boolean | undefined;
  /** How many rows the statement returns, which a query's Standard Query says beside its `decode`. */
  readonly cardinality?: "many" | "one" | "maybeOne" | "none" | undefined;
  /** Whether the engine finds nothing in the statement that could write: the query's `readOnly`, which lets a driver whose cancel rejects before the database answers take a signal. */
  readonly readOnly?: boolean | undefined;
  /** Whether the result is its one column's values, a column the statement gives no name, so that whatever name the database makes up for it says nothing. */
  readonly value?: boolean | undefined;
  /** The columns that hold a family the project file's `js.codecs` gives another type, by name, each with where in its value the codecs stand (src/codecs.ts). */
  readonly codecs?: Readonly<Record<string, Plan>> | undefined;
  /** The classes the codecs build values with, which the module imports from the app's install (src/codecs.ts). */
  readonly libraries?: Libraries | undefined;
  /** `js.codecs` at run time (src/codecs.ts), which a build step passes where the statement holds a value a codec gives another type. */
  readonly codecRuntime?: CodecRuntime | undefined;
  /** Each structured parameter in insert position, with the lists of `text` the run time writes again for the keys a call carries. */
  readonly structured?: readonly Structured[] | undefined;
  /** The `.sql` file the module was built from, relative to the project's root, for messages. */
  readonly source?: string | undefined;
  /** Whether a Postgres array column may hold nested arrays, as `allow_nested_arrays: true` says: none is refused. */
  readonly nestedArrays?: boolean | undefined;
  /** Whether the statement Reylo sends carries a sqlcommenter comment naming `source` (src/sqlcommenter.ts); `text`, the query's `sql`, leaves it out. */
  readonly sqlcommenter?: boolean | undefined;
  /** The checks of a typed JSON, structured or cast parameter (src/checks.ts), which a build step passes where the statement has one. */
  readonly checks?: Checks | undefined;
  /** The hold of an array column to its dimensions (src/values.ts, `withinDimensions`), which a build step passes where a Postgres column holds an array. */
  readonly dimensions?: typeof withinDimensions | undefined;
  /** The checks of a parameter's value by its kind (src/value-checks.ts), each of which a build step passes where a parameter needs it. */
  readonly valueChecks?: ValueChecks | undefined;
  /** The dialect's half of the run time, which its define function passes (src/index.ts). */
  readonly runtime: Runtime<D>;
  /** The drivers the statement runs on, which a build step passes for the ones the project installs (src/loader.ts, `moduleDrivers`), in the order they are tried. */
  readonly drivers?: readonly DriverClient<D, any>[] | undefined;
};

/**
 * One driver's way of running a statement: a module passes the drivers its project installs
 * (src/loader.ts, `moduleDrivers`), so that an app's bundle holds those drivers' code and no
 * other. `P` is what the dialect's run time hands each, its statement bound for its drivers.
 */
export type DriverClient<D extends Dialect = Dialect, P = Bound> = {
  /** What this driver takes, as the refusal of any other client names it. */
  readonly label: string;
  /** The rows of the statement on `c`, or undefined where `c` is not this driver's. */
  run?(c: AnyClient, prepared: P): Promise<unknown[]> | undefined;
  /** Whether `c` is this driver's and answers at once (SQLite's synchronous clients), which `runSync` then runs on. */
  atOnce?(c: AnyClient): boolean;
  /** The rows of the statement on a client `atOnce` took: at once, or a promise where its statement answers with one. */
  runSync?(c: AnyClient, prepared: P): unknown[] | Promise<unknown[]>;
  /** How `c` runs statements as one batch of the driver's own (Cloudflare D1's batch()), or undefined where `c` is not this driver's or runs no batch. */
  batch?(c: AnyClient): Batcher<P> | undefined;
  /** The rows of `run` on a connection a wrapper lends (a Knex instance's), or undefined where `c` is no such wrapper. */
  lend?(c: AnyClient, dialect: Dialect, run: (connection: AnyClient) => unknown[] | Promise<unknown[]>, signal?: AbortSignal): Promise<unknown[]> | undefined;
};

/** The drivers a query runs on: a module passes them, and a query defined by hand with `defineQuery` has every one. */
export function driversOf<D extends Dialect>(query: QueryModule<D>): readonly DriverClient<D, any>[] {
  if (query.drivers) return query.drivers;
  throw stale(query.source, "the drivers it runs on");
}

/**
 * The driver's client under a Drizzle database, transaction or savepoint, else `c` itself. Every
 * module unwraps one, whether or not the build found drizzle-orm: one taken for its driver's client
 * would be run by another driver's way (a Drizzle MySQL database has PlanetScale's execute()).
 */
function unwrapped(query: QueryModule, c: AnyClient): AnyClient {
  return query.drivers ? underneath(c) : (query.runtime.wrappers?.underneath(c) ?? c);
}

/** The rows of `run` on a connection a wrapper lends (a Knex instance), by the drivers that know one, or undefined where `c` is no such wrapper. */
function lent(query: QueryModule, c: AnyClient, run: (connection: AnyClient) => unknown[] | Promise<unknown[]>, signal: AbortSignal | undefined): Promise<unknown[]> | undefined {
  if (!query.drivers) return query.runtime.wrappers?.knex(c, query.dialect, run, signal);
  for (const d of query.drivers) {
    const rows = d.lend?.(c, query.dialect, run, signal);
    if (rows !== undefined) return rows;
  }
  return undefined;
}

/**
 * What the run time does differently on each database, each in its database's own module: running
 * a statement on that database's drivers (src/decode.ts for Postgres, decode-mysql.ts,
 * decode-sqlite.ts), reading their errors (src/query-error.ts) and decoding a
 * Standard Query's raw values (src/standard-query.ts). A module a build step writes calls its
 * dialect's define function, which alone names its runtime, so a bundle holds the runtimes of the
 * dialects its queries are written for and no other.
 */
export type Runtime<D extends Dialect = Dialect> = {
  readonly dialect: D;
  /** The rows of the bound statement on `c`, or undefined where `c` is none of this database's clients that answer through a promise. */
  run(c: AnyClient, query: QueryModule<D>, bound: Bound): Promise<unknown[] | undefined>;
  /** How `c` runs bound statements as one batch, by the first of the module's drivers that runs one there (`executeBatch`), or undefined where none does. */
  batch?(c: AnyClient, query: QueryModule<D>): Batcher<{ readonly query: QueryModule<D>; readonly bound: Bound }> | undefined;
  /** SQLite's synchronous clients (better-sqlite3, node:sqlite, bun:sqlite, Turso's compat Database, SQLite Wasm's and sql.js's Database, a Durable Object's SQL storage): the rows at once, or a promise where a statement answers with one. */
  runSync?(c: AnyClient, query: QueryModule<D>, bound: Bound): unknown[] | Promise<unknown[]>;
  /** Whether `c` is one of the clients `runSync` takes, which `.run()` hands to it too. */
  answersAtOnce?(c: AnyClient, query: QueryModule<D>): boolean;
  /** `.runSync()`'s whole path (`executeSync`), for the database whose clients answer at once: any other database's refuses (`refuseSync`). */
  executeSync?(client: SyncClientFor<D>, query: QueryModule<D>, params: ParamsInput): unknown[];
  /** The clients Drizzle and Knex wrap, for the databases they run on (`wrappers`). */
  readonly wrappers?: Wrappers;
  /** What `.run()` checks on the client before the statement runs (Postgres's `lc_monetary`, for a `money` parameter). */
  before?(c: AnyClient, query: QueryModule<D>): Promise<void>;
  /** The rows of an asynchronous client as `.run()` returns them, where the driver's need more (Postgres's numbers inside JSON, and its arrays' dimensions). */
  after?(query: QueryModule<D>, rows: unknown[]): unknown[];
  /** The bound statement as the database's drivers take it, after each value is bound (`statement`); `run` is false for a Standard Query's values, which bind to the module's own text. */
  bind?(query: QueryModule<D>, bound: Bound, run: boolean): Bound;
  /** A parameter's value of the engine's type `type`, checked, as the database's drivers bind it (`statement`): neither is null or undefined. */
  encode: (type: EngineType, kind: Kind, v: unknown, name: string) => unknown;
  /** A bound value as the database reads it with no declared type, which a Standard Query's `encode` returns (Postgres's text, `rawStatement`); every other database's as it is bound. */
  rawValue?(query: QueryModule<D>, name: string, v: unknown): unknown;
  /** The clients `.run()` takes, in the refusal of any other (`unsupported`), for a dialect whose module names no drivers. */
  readonly clients?: string;
  /** The database's error `error` is, or undefined where it is another (`.try()`). */
  readError(error: unknown): QueryError<D> | undefined | Promise<QueryError<D> | undefined>;
  /** The same at once, for the synchronous clients (`.trySync()`). */
  readErrorSync?(error: unknown): QueryError<D> | undefined;
  /** A column's raw value as `.run()` gives it, as a Standard Query's `decode` maps it (src/standard-query.ts). */
  decoder(name: string, kind: Kind, delim: string | undefined, inJson: ((v: unknown) => unknown) | undefined, nestedArrays: boolean | undefined, dropped?: boolean, dimensions?: typeof withinDimensions): (v: never) => unknown;
};

/** Placeholders' places in a statement: `[start, end]` for each, at JavaScript's offsets, in text order. */
export type Marks = readonly (readonly [number, number])[];

/** The statement as Reylo sends it, its values in binding order, the parameter each binds, each placeholder's place in the text sent, where the module carries them, and the call's signal, which a driver that can cancel a statement it sent cancels it on. */
export type Bound = { text: string; values: unknown[]; names: readonly string[]; marks: Marks | undefined; signal?: AbortSignal | undefined; taken?: boolean };

/**
 * An AbortSignal, as Reylo reads one: typed here rather than by the DOM's or Node's lib, which a
 * project that type-checks Reylo's sources may leave out. Every runtime Reylo runs on has the class.
 */
export type AbortSignal = {
  readonly aborted: boolean;
  readonly reason: any;
  addEventListener(type: "abort", listener: () => void, options?: { once?: boolean }): void;
  removeEventListener(type: "abort", listener: () => void): void;
};

/** What `.run()` and `.try()` take after the parameters. */
export type RunOptions = {
  /**
   * Cancels the statement. Already aborted, the call rejects with `signal.reason` and sends nothing;
   * aborted while the statement runs, the driver cancels it where it takes the signal, and a statement
   * that then fails rejects with `signal.reason`; on any other driver the statement runs to its end,
   * with the database's own outcome. One the database finished first resolves as it would have,
   * except where a cancel can leave a write behind it (Drizzle's Postgres driver, Neon's HTTP and
   * mysql2, which reject the moment the signal aborts, and ClickHouse), which take it only for a
   * statement that writes nothing (`readOnly`).
   */
  readonly signal?: AbortSignal | undefined;
};

/**
 * A connection a pool or a wrapper hands out, waited for no longer than `signal` lasts: aborted
 * first, it rejects with the signal's reason, and the connection, once it comes, goes straight back
 * through `giveBack`, having run nothing.
 */
export function checkedOut<T>(getting: PromiseLike<T>, signal: AbortSignal | undefined, giveBack: (connection: T) => unknown): Promise<T> {
  const got = Promise.resolve(getting);
  if (signal === undefined) return got;
  return new Promise<T>((resolve, reject) => {
    let gone = false;
    const abort = () => {
      gone = true;
      reject(signal.reason);
    };
    if (signal.aborted) abort();
    else signal.addEventListener("abort", abort, { once: true });
    got.then(
      (connection) => {
        signal.removeEventListener("abort", abort);
        if (!gone) return resolve(connection);
        try {
          Promise.resolve(giveBack(connection)).catch(() => {});
        } catch {}
      },
      (error) => {
        signal.removeEventListener("abort", abort);
        reject(error);
      },
    );
  });
}

/**
 * The call's signal, for a driver that hands it to its own cancellation, which marks it taken: a
 * statement that then fails with the cancellation's own error (`cancellation`) rejects with the
 * signal's reason, where on any other driver, or with any other error, the statement's own stands. `readOnly` alone: where the driver's cancel can leave a write behind
 * it, one that rejects the moment its signal aborts, before the database has answered (Neon's HTTP,
 * Drizzle's driver, mysql2), and ClickHouse, which keeps what a killed write wrote, a statement that
 * may write takes none, so that a write the database made is never reported as cancelled.
 */
export function takeSignal(query: QueryModule, bound: Bound, readOnly: boolean): AbortSignal | undefined {
  if (bound.signal === undefined || (readOnly && query.readOnly !== true)) return undefined;
  bound.taken = true;
  return bound.signal;
}

/**
 * Whether `error` is the cancellation's own, which a statement its driver cancelled on the signal
 * fails with: the signal's reason, an AbortError, or Postgres's query_canceled (57014), which
 * postgres.js also gives a query it cancels before sending it, itself or as what the driver's error
 * wraps (`cause`, or Neon's `sourceError`). ClickHouse's cancellation is Reylo's own abort of its
 * request (src/decode-clickhouse.ts). Any other error, a unique violation or a lost connection, is
 * the statement's own, and the call rejects with it.
 */
function cancellation(error: unknown, signal: AbortSignal): boolean {
  let e: unknown = error;
  for (let depth = 0; depth < 4; depth++) {
    if (e === signal.reason) return true;
    if (e === null || typeof e !== "object") return false;
    const { name, code, cause, sourceError } = e as { name?: unknown; code?: unknown; cause?: unknown; sourceError?: unknown };
    if (name === "AbortError" || code === "57014") return true;
    e = cause ?? sourceError;
  }
  return false;
}

/** The signal of a call's options (`RunOptions`), refused where the options are anything else, so that a mistyped one never runs a statement that cannot be cancelled. */
export function signalOf(options: unknown): AbortSignal | undefined {
  if (options === undefined) return undefined;
  if (options === null || typeof options !== "object" || isSignal(options)) throw new TypeError(`The options after the parameters are an object, { signal }; got ${isSignal(options) ? "an AbortSignal itself: pass { signal }" : String(options)}.`);
  for (const key of Object.keys(options)) if (key !== "signal") throw new TypeError(`The options after the parameters take signal alone; got ${JSON.stringify(key)}.`);
  const { signal } = options as RunOptions;
  if (signal === undefined || isSignal(signal)) return signal;
  throw new TypeError(`The option signal takes an AbortSignal; got ${signal === null ? "null" : typeof signal}.`);
}

export const isSignal = (s: unknown): s is AbortSignal => s !== null && typeof s === "object" && typeof (s as AbortSignal).aborted === "boolean" && typeof (s as AbortSignal).addEventListener === "function" && typeof (s as AbortSignal).removeEventListener === "function";

/**
 * `running`, with `cancel` run once if `signal` aborts before it settles: the driver's own way of
 * cancelling the statement it sent. The listener is removed once `running` settles, so a signal
 * that outlives many statements holds none of them, and the result waits for a cancel that
 * started to finish.
 */
export function whileRunning<T>(running: Promise<T>, signal: AbortSignal | undefined, cancel: () => unknown): Promise<T> {
  if (signal === undefined) return running;
  let cancelling: Promise<unknown> | undefined;
  const abort = () => {
    try {
      // A cancel that fails leaves the statement to finish as it would have.
      cancelling = Promise.resolve(cancel()).catch(() => {});
    } catch {}
  };
  if (signal.aborted) abort();
  else signal.addEventListener("abort", abort, { once: true });
  const settle = () => {
    signal.removeEventListener("abort", abort);
    return cancelling;
  };
  return running.then(
    async (value) => (await settle(), value),
    async (error) => {
      await settle();
      throw error;
    },
  );
}

/**
 * Each parameter by name: `type` is the engine's type for it. The run time reads it where a
 * driver binds a value of one type wrong (an array to a SQL array on postgres.js and Bun.sql, to
 * JSON on pg); a query without it, defined by hand or built before 2026-10-12, binds every value
 * as it is. A typed JSON parameter (wiki/typed-json-params.md) carries its schema beside it, and
 * a parameter cast with `::` on MySQL or SQLite the type as written (src/rows.ts, `checkCast`).
 * `nullable` is false where the statement takes no null for the parameter, which the run time
 * then refuses, given or left out, except that a JSON parameter's null there is JSON's null; a
 * query defined by hand without it binds what it is given.
 */
export type Inputs = Readonly<Record<string, { readonly type: EngineType; readonly kind?: Kind; readonly schema?: JsonSchema; readonly cast?: string; readonly members?: Members; readonly delimiter?: string; readonly nullable?: boolean; readonly codec?: Plan }>>;

export type AnyClient = Record<string, any> & ((...args: any[]) => any);

/** Where the client `effect` from `reylo/effect` passes to `.run()` for a SQLite or Postgres statement keeps the Effect SQL client it reads through (src/effect.ts). */
export const EFFECT_SQL: unique symbol = Symbol.for("reylo.effectSql");

/**
 * A statement's run on an Effect SQL client (src/effect.ts), each rejecting with the `SqlError`
 * Effect's client raised. On SQLite, `driver` is the client's own name for its driver
 * (`sqlite-node`, `d1`, …), `exact` whether it reads every INTEGER as a BigInt, and `raw` the
 * statement's result as the driver returned it. On Postgres, `text` runs the statement with
 * every column in the text format, each value the server's text, and `key` is the client, under
 * which Reylo keeps what it learned of the database's own types.
 */
export type EffectSql = {
  readonly [EFFECT_SQL]:
    | {
        readonly dialect: "sqlite";
        readonly driver: string;
        readonly exact: boolean;
        raw(text: string, values: unknown[]): Promise<unknown>;
      }
    | {
        readonly dialect: "postgres";
        readonly key: object;
        text(text: string, values: (string | null)[]): Promise<{ readonly fields: readonly { readonly name: string; readonly dataTypeId: number }[]; readonly values: readonly (readonly (string | null)[])[] }>;
      };
};

/**
 * The parameters: an object keyed by name, or by number for positional placeholders (`$1` and
 * `?` give `{ 1: ..., 2: ... }`, and `params` is `["1", "2"]`). An array is refused, since
 * 2026-10-20 (wiki/design.md §9).
 */
export type ParamsInput = Record<string, unknown>;

/**
 * Runs the statement and returns its rows (an empty array for a statement that returns none).
 * On a synchronous SQLite client the rows come back at once and an error is thrown; on every
 * other client they come back as a promise, which rejects with the driver's own error.
 */
export function execute<D extends Dialect>(
  client: ClientFor<D>,
  query: QueryModule<D>,
  params: ParamsInput = {},
  signal?: AbortSignal,
): unknown[] | Promise<unknown[]> {
  const { runtime } = query;
  const c = unwrapped(query, client as AnyClient);
  const onConnection = lent(query, c, (connection) => execute(connection as ClientFor<D>, query, params, signal), signal);
  if (onConnection) return onConnection;
  if (runtime.answersAtOnce?.(c, query)) {
    // A connection a wrapper lent may have come after the signal aborted.
    if (signal?.aborted) throw signal.reason;
    return withCodecs(query, syncRows(c, query, params));
  }
  const rows = executeAsync(c, query, params, signal);
  if (!jsonPlans(query).length && !runtime.after && !(query.codecs !== undefined && Object.keys(query.codecs).length > 0)) return rows;
  // What a later step throws carries the columns the decoder found retyped, which are often why.
  return rows.then((r) => readingRetyped(retypedOf(r), () => finished(query, r) as unknown[]));
}

/** A driver's rows as `.run()` returns them: what each JSON column's plan reads inside its document, the database's own last step (`Runtime`, `after`), then the codecs. */
function finished(query: QueryModule, rows: unknown[]): unknown[] | Promise<unknown[]> {
  const plans = jsonPlans(query);
  const after = query.runtime.after;
  return withCodecs(query, after ? after(query, inJson(query, rows, plans)) : inJson(query, rows, plans));
}

/** A driver's batch, in three steps, so that an error in one statement's names its query: each bound statement as the driver's own, all of them run as one, then each one's rows from its result. */
export type Batcher<P> = {
  statement(prepared: P): unknown;
  run(statements: unknown[]): Promise<readonly unknown[]>;
  rows(prepared: P, result: unknown): unknown[];
};

const COMMITTED = "The batch committed, and a result could not be read: ";

/** An error reading a batch's result, which comes once the database has committed every statement of it: its message says so, since nothing was rolled back. */
export function committed(error: unknown): unknown {
  if (error instanceof Error && error.message.startsWith(COMMITTED)) return error;
  try {
    if (!(error instanceof Error)) throw error;
    const message = error.message;
    error.message = COMMITTED + message;
    if (typeof error.stack === "string" && !error.stack.includes(error.message)) error.stack = error.stack.replace(message, () => error.message);
    return error;
  } catch {
    // A value that is no Error, or one whose message can't be written (a frozen error, a DOMException).
    return new Error(COMMITTED + (error instanceof Error ? error.message : String(error)), { cause: error });
  }
}

/** A statement of a batch (`executeBatch`): its query, its parameters, and the naming of Reylo's errors about it with its file. */
export type BatchItem = { readonly query: QueryModule; readonly params: ParamsInput; named(error: unknown): unknown };

/**
 * Runs the statements on `client` as one batch of its driver's own, which commits all of them or
 * none (`batch()`, src/index.ts): each bound as `.run()` binds it, so a value is refused before
 * anything is sent, and each one's rows read as `.run()` reads them. A client whose driver runs no
 * batch is refused, naming the ones that do.
 */
export async function executeBatch(client: BatchClient, items: readonly BatchItem[]): Promise<(() => Promise<unknown[]>)[]> {
  const first = items[0]?.query;
  if (first === undefined) return [];
  const c = unwrapped(first, client as unknown as AnyClient);
  const prepared: { query: QueryModule; bound: Bound }[] = [];
  const statements: unknown[] = [];
  let batcher: Batcher<{ query: QueryModule; bound: Bound }> | undefined;
  for (const { query, params, named } of items) {
    try {
      if (query.dialect !== first.dialect) throw new TypeError(`batch() runs the statements of one database, and has a ${first.dialect} statement beside a ${query.dialect} one.`);
      // Each query runs on the client only where its own drivers run a batch there, as `.run()` runs it only where its drivers take the client.
      const own = c != null && (typeof c === "object" || typeof c === "function") ? query.runtime.batch?.(c, query) : undefined;
      if (own === undefined) throw refuseBatch(query);
      batcher ??= own;
      checkParams(query, params);
      if (query.runtime.before) await query.runtime.before(c!, query);
      const p = { query, bound: statement(query, params) };
      statements.push(batcher.statement(p));
      prepared.push(p);
    } catch (error) {
      throw named(error);
    }
  }
  const results = await batcher!.run(statements);
  // Each query's rows are read when its result is, so that an error reading one names it alone.
  return prepared.map((p, i) => async () => {
    try {
      const rows = batcher!.rows(p, results[i]);
      return await readingRetyped(retypedOf(rows), () => finished(p.query, rows));
    } catch (error) {
      throw committed(items[i]!.named(error));
    }
  });
}

/** A client the query's drivers run no batch on, naming the ones that do. */
function refuseBatch(query: QueryModule): TypeError {
  const takes = (query.drivers ?? []).filter((d) => d.batch).map((d) => d.label);
  const where = query.source ? `${query.source}: ` : "";
  if (!takes.length) return new TypeError(`${where}batch() runs no ${query.dialect} statement${query.dialect === "sqlite" ? " on the drivers this query's app depends on" : ""}: run each query with .run() inside the driver's own transaction.`);
  return new TypeError(`${where}batch() takes ${takes.concat("a Drizzle database over one of them").join("; ")}, whose batch runs the statements as one. On any other client, run each query with .run() inside the driver's own transaction.`);
}

/**
 * Each JSON column's plan of what the run time reads inside its document, by name: inside JSON a
 * statement builds, Postgres writes a non-finite float or decimal as text, and JSON.parse rounds an
 * integer past 2^53 - 1, whichever driver reads it.
 */
function jsonPlans(query: QueryModule): (readonly [name: string, at: JsonNumbers])[] {
  return query.nonFinite !== undefined && query.columns !== undefined ? rowMasks(query.columns, query.nonFinite) : [];
}

/** The rows with what each JSON column's plan reads inside its document read there. */
function inJson(query: QueryModule, rows: unknown[], plans: readonly (readonly [name: string, at: JsonNumbers])[]): unknown[] {
  if (!plans.length) return rows;
  const read = jsonNumbersOf(query);
  for (const row of rows as Record<string, unknown>[]) for (const [name, at] of plans) row[name] = read(row[name], at, name);
  return rows;
}

/** The reading of what a JSON column's plan reads inside its document (src/values.ts, `numbersInJson`): every build step passes it where a column has a plan. */
export function jsonNumbersOf(query: QueryModule): typeof numbersInJson {
  if (query.jsonNumbers) return query.jsonNumbers;
  throw stale(query.source, "jsonNumbers, which reads the numbers inside the JSON it returns");
}

/** The rows with the codecs of the module's columns applied where they stand (src/codecs.ts): one pass, where a column holds one. */
function withCodecs(query: QueryModule, rows: unknown[] | Promise<unknown[]>): unknown[] | Promise<unknown[]> {
  const codecs = query.codecs;
  if (codecs === undefined || Object.keys(codecs).length === 0) return rows;
  return Array.isArray(rows) ? codecsOf(query).decodeCodecs(rows, codecs, query.libraries) : rows.then((r) => codecsOf(query).decodeCodecs(r, codecs, query.libraries));
}

/** `js.codecs` at run time (src/codecs.ts): every build step passes it where the statement holds a value a codec gives another type. */
export function codecsOf(query: QueryModule): CodecRuntime {
  if (query.codecRuntime) return query.codecRuntime;
  throw stale(query.source, "codecRuntime, which converts the values js.codecs gives another type");
}

/**
 * The driver client a Drizzle database, transaction or savepoint runs on, which its session
 * keeps on `session.client` (the pool for a database, the transaction's own connection inside
 * one), or on `session.tx` inside a libSQL transaction, whose `client` stays the base client;
 * any other client as it is.
 */
function underneath(c: AnyClient): AnyClient {
  const o = c as unknown as { select?: unknown; session?: { client?: unknown; tx?: unknown; dialect?: unknown } } | null | undefined;
  const session = o != null && typeof o === "object" && typeof o.select === "function" ? o.session : undefined;
  if (session == null || typeof session !== "object" || session.dialect == null) return c;
  const client = ((session.tx ?? session.client) as AnyClient | undefined) ?? c;
  // drizzle-orm/durable-sqlite keeps the Durable Object's storage, whose SQL storage is its sql.
  const sql = (client as { sql?: AnyClient }).sql;
  return isDurableObjectSql(sql) ? sql! : client;
}

// A Knex instance, transaction or savepoint: a function with raw() and transaction(), whose client
// hands out the driver's connections. Checked before every other client, since the instance is a
// function, as Neon's neon() is, and calling it starts a query builder on a table of that name.
function isKnex(c: AnyClient | null | undefined): boolean {
  if (typeof c !== "function" || typeof c.raw !== "function" || typeof c.transaction !== "function") return false;
  const client = (c as { client?: { acquireConnection?: unknown; releaseConnection?: unknown } }).client;
  return typeof client?.acquireConnection === "function" && typeof client.releaseConnection === "function";
}

// The drivers Knex names on its client, `client.driverName`, whose connections Reylo reads, each with
// its database. Any other (pgnative, mysql, cockroachdb, pg-redshift, mssql, oracledb) is refused.
const knexDrivers: Readonly<Record<string, Dialect>> = { pg: "postgres", mysql2: "mysql", mariadb: "mysql", "better-sqlite3": "sqlite", sqlite3: "sqlite" };

/**
 * Runs on a connection a Knex instance or transaction hands out: one its pool lends, given back
 * after, or the transaction's own, whose release does nothing. A transaction that has committed or
 * rolled back has given its connection back to the pool, so it is refused, as Knex refuses it. Its
 * type cannot say which database an instance is for, so one for another database is refused here.
 */
async function onKnexConnection(knex: AnyClient, dialect: Dialect, run: (connection: AnyClient) => unknown[] | Promise<unknown[]>, signal?: AbortSignal): Promise<unknown[]> {
  const driver: unknown = knex.client.driverName;
  const database = typeof driver === "string" && Object.hasOwn(knexDrivers, driver) ? knexDrivers[driver] : undefined;
  if (typeof driver === "string" && database === undefined) throw new TypeError(`reylo cannot run on a Knex instance over ${driver}: it reads the connections of ${Object.keys(knexDrivers).join(", ")}.`);
  if (database !== undefined && database !== dialect) throw new TypeError(`reylo cannot run a ${dialect} statement on a Knex instance for ${driver}, a ${database} driver: pass a Knex instance for ${dialect}.`);
  if (typeof knex.isCompleted === "function" && knex.isCompleted()) throw new Error("reylo cannot run a statement on a Knex transaction that has already committed or rolled back: its connection is back in the pool.");
  const connection: AnyClient = await checkedOut(knex.client.acquireConnection(), signal, (connection) => knex.client.releaseConnection(connection));
  try {
    return await run(connection);
  } finally {
    await knex.client.releaseConnection(connection);
  }
}

/** A Drizzle database's client and a Knex instance's connections, for the databases Drizzle and Knex run on (`Runtime`), so that a bundle of another holds neither. */
export type Wrappers = {
  /** The driver's client a Drizzle database runs on (`underneath`), else `c` itself. */
  underneath(c: AnyClient): AnyClient;
  /** The rows of `run` on a connection a Knex instance lends, or undefined where `c` is none. */
  knex(c: AnyClient, dialect: Dialect, run: (connection: AnyClient) => unknown[] | Promise<unknown[]>, signal?: AbortSignal): Promise<unknown[]> | undefined;
};
export const wrappers: Wrappers = { underneath, knex: (c, dialect, run, signal) => (isKnex(c) ? onKnexConnection(c, dialect, run, signal) : undefined) };

/** A Knex instance, transaction or savepoint over one of the dialect's drivers: Reylo runs on a connection it lends. */
export const knexDriver: DriverClient = {
  label: "a Knex instance over one of them",
  lend: (c, dialect, run, signal) => (isKnex(c) ? onKnexConnection(c, dialect, run, signal) : undefined),
};

/** The synchronous path alone, for `runSync`: any other client is refused before anything runs. */
export function executeSync<D extends Dialect>(client: SyncClientFor<D>, query: QueryModule<D>, params: ParamsInput = {}): unknown[] {
  const c = unwrapped(query, client as unknown as AnyClient);
  if (!query.runtime.runSync) throw refuseSync(`a ${query.dialect} statement has none`);
  if (!query.runtime.answersAtOnce?.(c, query)) {
    const atOnce = query.drivers?.filter((d) => d.atOnce).map((d) => d.label);
    throw refuseSync(`this client answers through a promise, or is none of the synchronous drivers its app declares (${atOnce?.join("; ") || "none"})`);
  }
  const rows = syncRows(c, query, params);
  if (Array.isArray(rows)) return withCodecs(query, rows) as unknown[];
  rows.catch(() => {});
  throw refuseSync("this client's statement answered with a promise");
}

/** `.runSync()` on a client that does not answer at once, naming the synchronous drivers the module runs on, or a statement of a database that has none. */
export function refuseSync(why: string): TypeError {
  return new TypeError(`.runSync() takes a synchronous SQLite client; ${why}. .run() takes every client.`);
}

/** The rows of a client that answers at once (`Runtime`, `answersAtOnce`). */
function syncRows<D extends Dialect>(c: AnyClient, query: QueryModule<D>, params: ParamsInput): unknown[] | Promise<unknown[]> {
  checkParams(query, params);
  const rows = query.runtime.runSync!(c, query, statement(query, params));
  const plans = jsonPlans(query);
  if (!plans.length) return rows;
  return Array.isArray(rows) ? inJson(query, rows, plans) : rows.then((r) => inJson(query, r, plans));
}

// A SQLite-backed Durable Object's `ctx.storage.sql`: exec() and databaseSize, and no prepare().
// sqlite3's Database has exec() too, beside all().
export function isDurableObjectSql(c: AnyClient | null | undefined): boolean {
  return c != null && typeof c.exec === "function" && typeof c.prepare !== "function" && typeof c.all !== "function" && "databaseSize" in c;
}

async function executeAsync(c: AnyClient | null | undefined, query: QueryModule, params: ParamsInput, signal: AbortSignal | undefined): Promise<unknown[]> {
  if (c == null || (typeof c !== "object" && typeof c !== "function")) throw unsupported(c, query);
  // Effect SQL's client has an unsafe() whose statement is an Effect, which an await never runs:
  // taken for Bun.sql's on SQLite, a read gave no rows and a write ran nothing. Effect 4 brands
  // the client with a string, Effect 3's @effect/sql with a symbol.
  if ("~effect/sql/SqlClient" in c || Symbol.for("@effect/sql/SqlClient") in c) throw new TypeError(`reylo cannot run a statement on an Effect SQL client: .run() takes a driver's own client. Inside an Effect, run the query with effect(query, params) from reylo/effect.`);
  checkParams(query, params);
  // Only a database with a check to make awaits one, so that a driver is handed the statement before anything else is awaited where none is made.
  if (query.runtime.before) await query.runtime.before(c, query);
  const bound = statement(query, params);
  // A signal that aborted while a check or a wrapper's connection was awaited sends nothing.
  if (signal !== undefined) {
    if (signal.aborted) throw signal.reason;
    bound.signal = signal;
  }
  let rows: unknown[] | undefined;
  try {
    rows = await query.runtime.run(c, query, bound);
  } catch (error) {
    if (bound.taken && signal?.aborted && cancellation(error, signal)) throw signal.reason;
    throw error;
  }
  if (rows === undefined) throw unsupported(c, query);
  return rows;
}

// The parameters are an object, refused before anything reaches the database otherwise: an
// array, which `run` took in the order of `params` from 2026-10-03, was dropped on 2026-10-20
// (wiki/design.md §9), so the call says which key each value binds.
function checkParams(query: QueryModule, input: unknown): asserts input is Record<string, unknown> {
  if (input !== null && typeof input === "object" && !Array.isArray(input)) return;
  const keys = query.params.map((name) => `${/^(?:[A-Za-z_$][\w$]*|\d+)$/.test(name) ? name : JSON.stringify(name)}: ...`);
  const takes = keys.length ? `This statement takes { ${keys.join(", ")} }.` : "This statement takes none: leave them out.";
  throw new ParameterError(`The parameters must be an object keyed by parameter name, or by number for positional placeholders ({ 1: ..., 2: ... }); got ${Array.isArray(input) ? "an array" : String(input)}. ${takes}`);
}

// The rows are bound positionally in every dialect. A value left out binds NULL, as pg,
// PGlite, better-sqlite3 and Bun.sql already do; postgres.js, mysql2, node:sqlite and libSQL
// would reject it instead.
function statement(query: QueryModule, params: ParamsInput, run = true) {
  // A column of a family js.codecs gives another type is refused before the statement runs, not
  // after a write it returns from has committed, where its module passes no codecRuntime.
  if (query.codecs !== undefined && Object.keys(query.codecs).length) codecsOf(query);
  // The build step already compiled the statement; only the values need ordering.
  const compiled = compile(query);
  const bound: Bound = { text: compiled.text, values: compiled.order.map((name) => value(params, name)), names: compiled.order, marks: compiled.marks };
  bound.names.forEach((name, i) => {
    const input = query.inputs?.[name];
    const type = input?.type;
    // A typed JSON parameter (`:p::jsonb('…')`): a value left out takes the schema's default, a
    // key under `properties` too, and the value is checked against the schema before the
    // statement runs (wiki/typed-json-params.md). Null is SQL NULL where the statement takes SQL
    // NULL for the parameter, and elsewhere JSON's null, where the schema admits it; a value left
    // out there is refused.
    const schema = input?.schema;
    if (schema !== undefined) {
      let v = given(params, name);
      const { cloneJson, validate, withDefaults } = checksFor(query, name);
      if (v === undefined && schema !== null && typeof schema === "object" && "default" in schema) v = cloneJson(schema.default);
      if (v !== undefined && v !== null) {
        v = withDefaults(schema, v);
        const failure = validate(schema, v);
        if (failure) throw new ParameterError(`Parameter "${name}"${failure.path ? ` at ${failure.path}` : ""} ${failure.message}.`);
      } else if (input?.nullable === false) {
        if (v === undefined || validate(schema, null)) refuseNull(name, v);
        v = JSON_NULL;
      }
      bound.values[i] = v === undefined ? null : v;
      return;
    }
    // A value of a family the project file's `js.codecs` gives another type takes that type alone,
    // wherever it stands in the parameter, a structured parameter's members among them, and is
    // bound as the text or the bytes its type reads (src/codecs.ts).
    if (input?.codec !== undefined) bound.values[i] = codecsOf(query).encodePlan(input.codec, bound.values[i], name, query.dialect, query.libraries);
    // A structured parameter is checked against its column list and written as the JSON the
    // statement reads; in an insert, its lists name only the keys the call carries. It refuses
    // null itself, saying what to pass.
    if (type !== undefined && input?.members !== undefined) {
      const structured = query.structured?.find((s) => s.name === name);
      const { prepareRows, rowsOf, variant } = checksFor(query, name);
      const rows = rowsOf(type, input.members);
      const prepared = prepareRows(name, rows, bound.values[i], query.dialect, structured !== undefined);
      bound.values[i] = prepared.value;
      if (structured) ({ text: bound.text, marks: bound.marks } = variant(bound.text, bound.marks, structured, rows.fields, prepared.present));
      return;
    }
    // A parameter the statement takes no null for, which its types rely on (a column it alone
    // fills, an expression of it typed non-null), refuses null and refuses to be left out, which
    // would bind NULL: exactly where its declared type takes no null (src/render.ts,
    // `renderParamType`). One typed `unknown` is declared `unknown` and takes anything. A JSON one
    // takes JSON's null there instead, unless the schema its type carries refuses null, and is
    // refused only when left out.
    let jsonNull = false;
    if (input?.nullable === false && bound.values[i] === null) {
      if (type?.kind === "json" && given(params, name) !== undefined && !refusesNull(query, type)) jsonNull = true;
      else if (type?.kind === "json" || refusesNull(query, type)) refuseNull(name, given(params, name));
    }
    // An array parameter takes no NULL element, as its type says (`:ids::int[]` is `number[]`):
    // a NULL in `= any(:ids)` matches nothing. An array inside a
    // structured parameter's member keeps its NULL elements (src/rows.ts).
    // A ClickHouse array's type says whether an element may be NULL, and its binder holds each to it.
    if (type?.kind === "array" && Array.isArray(bound.values[i]) && query.dialect !== "clickhouse") {
      const kind = kindOf(query, name);
      const at = nullElement(bound.values[i] as unknown[], kind.endsWith("[]") ? kind.slice(0, -2) : undefined);
      if (at !== undefined) throw new ParameterError(`Parameter "${name}" is an array whose elements may not be null, and the element at ${at} is. Leave it out of the array.`);
    }
    // A `::type` written on MySQL or SQLite, whose cast turns a value it cannot read into 0 or
    // NULL: the value is checked against the type as written.
    const cast = query.inputs?.[name]?.cast;
    if (cast !== undefined && type !== undefined) checksFor(query, name).checkCast(name, cast, type, bound.values[i], query.dialect);
    const kind = type === undefined ? undefined : kindOf(query, name);
    const v = bound.values[i];
    if (v != null) checkValue(query, kind, type, name, v);
    bound.values[i] = jsonNull ? JSON_NULL : type === undefined || kind === undefined || v == null ? v : query.runtime.encode(type, kind, v, name);
  });
  // Every MySQL and SQLite driver binds JSON text as text, which the database reads as JSON (a
  // structured parameter's is written already).
  if (query.dialect !== "postgres") bound.values = bound.values.map((v, i) => (isJsonValue(query, bound.names[i]!, v) && query.inputs?.[bound.names[i]!]?.members === undefined ? jsonText(query, v, bound.names[i]!) : v));
  // What the database's drivers need of the bound values beyond each one's: SQLite's 64-bit
  // integers, and the numbers it writes into the statement.
  if (query.runtime.bind) Object.assign(bound, query.runtime.bind(query, bound, run));
  // The comment naming the file goes on last, after a structured parameter's lists are written. It
  // ends the statement on Postgres and MySQL, so every mark keeps its place; on SQLite and ClickHouse
  // it opens the statement, and every mark moves by its length.
  const sent = sentText(query, bound.text);
  const moved = sent.length - bound.text.length;
  if ((query.dialect === "sqlite" || query.dialect === "clickhouse") && moved > 0 && bound.marks !== undefined) bound.marks = bound.marks.map(([start, end]) => [start + moved, end + moved] as const);
  bound.text = sent;
  return bound;
}

/** Whether a parameter's kind takes a float, alone or as one of the kinds its value decides between, or is no kind the run time knows, so that -0 keeps its sign there. */
export function takesFloat(kind: Kind): boolean {
  const kinds = kind.split("|");
  return kinds.includes("float") || kinds.includes("unknown");
}

/**
 * A parameter's kind (src/values.ts, `columnKind`), which a build step writes beside its type, so
 * that the run time binds by it with no reading of the type: a query defined by hand with
 * `defineQuery` has each one.
 */
export function kindOf(query: QueryModule, name: string): Kind {
  const kind = query.inputs?.[name]?.kind;
  if (kind !== undefined) return kind;
  throw stale(query.source, `the kind of parameter "${name}"`);
}

/** `text` as Reylo sends it: with the comment naming the query's file, where the module asks for one (src/sqlcommenter.ts). */
export function sentText(query: QueryModule, text: string): string {
  return query.sqlcommenter && query.source ? withSqlcommenter(text, query.source, query.dialect) : text;
}

/**
 * The statement and its values in the database's raw form, which a Standard Query's `encode`
 * returns (src/standard-query.ts), bound as `.run()` binds them, its checks included: on Postgres
 * each value's text, which a driver binds with no declared type, so the server reads it as the
 * parameter's type; on MySQL and SQLite each value as a driver binds it, with no number written
 * into the text, since the values bind to the module's own (a -0 or an infinity goes as it is).
 * ClickHouse has no such form, and a Standard Query on it binds nothing (src/standard-query.ts).
 */
export function rawStatement(query: QueryModule, params: unknown): { text: string; values: unknown[] } {
  checkParams(query, params);
  const bound = statement(query, params, false);
  const { text, values, names } = bound;
  const raw = query.runtime.rawValue;
  return raw ? { text, values: values.map((v, i) => raw(query, names[i]!, v)) } : { text, values };
}

/** A bound value as the text Postgres's input function reads, as `.run()` sends it through pg. */
export function postgresText(query: QueryModule, name: string, v: unknown): string | null {
  if (v == null) return null;
  const t = query.inputs?.[name]?.type;
  if (isJsonValue(query, name, v)) return jsonText(query, v, name) ?? null;
  if (Array.isArray(v) && t?.kind === "array") return arrayLiteral(t.element.type.kind === "json" ? jsonElements(query, v, name) : v, query.inputs?.[name]?.delimiter);
  if (Array.isArray(v)) return arrayLiteral(v);
  if (v instanceof Uint8Array) return asByteaHex(v) as string;
  if (typeof v === "boolean") return v ? "t" : "f";
  if (v instanceof Date) return dateText(v);
  if (typeof v === "object") return JSON.stringify(v);
  return String(v);
}

/** A `json[]` or `jsonb[]` parameter's elements, each as its JSON text (`jsonText`) or NULL. */
export function jsonElements(query: QueryModule, array: readonly unknown[], name: string): unknown[] {
  return array.map((e, i) => (e == null ? e : jsonText(query, e, name, `[${i}]`)));
}

/** The checks a parameter needs (src/checks.ts): every build step passes them where its statement has such a parameter. */
function checksFor(query: QueryModule, name: string): Checks {
  if (query.checks) return query.checks;
  throw stale(query.source, `checks, which checks parameter "${name}"`);
}

/** Where an array, or an array inside it (a multidimensional one), holds null or undefined: `[2]`, `[1][0]`. */
function nullElement(array: readonly unknown[], element: Kind | undefined, path = ""): string | undefined {
  for (let i = 0; i < array.length; i++) {
    const e = array[i];
    if (e == null) return `${path}[${i}]`;
    // Only a level of the array is looked into (src/values.ts, `isLevel`): a JSON element's own null is its value's.
    if (Array.isArray(e) && (element === undefined || isLevel(element, e))) {
      const inner = nullElement(e, element, `${path}[${i}]`);
      if (inner !== undefined) return inner;
    }
  }
  return undefined;
}

/** Whether a parameter the statement takes no null for is declared with a type that takes no null: for a JSON one, whether the schema its type carries refuses JSON's null too. */
function refusesNull(query: QueryModule, type: EngineType | undefined): boolean {
  if (type === undefined || type.kind === "unknown") return false;
  if (type.kind !== "json") return true;
  const schema = schemaOf(type);
  return schema !== undefined && query.checks !== undefined && query.checks.validate(schema, null) !== undefined;
}

/** A parameter the statement takes no null for, given null or left out. */
function refuseNull(name: string, v: unknown): never {
  throw new ParameterError(`Parameter "${name}" ${v === undefined ? "is missing" : "is null"}, and the statement takes no null for it: pass a value.`);
}

function value(params: Record<string, unknown>, name: string) {
  const v = given(params, name);
  return v === undefined ? null : v;
}

// A JSON parameter's value is a JavaScript value, which reaches the database as its JSON text
// (JSON.stringify), so a string is a JSON string on every driver; null is SQL NULL where the
// statement takes SQL NULL for the parameter, and JSON's null elsewhere (`JSON_NULL`). Each driver
// left to itself did something else (wiki/driver-decoding.md, 2026-10-12): pg wrote an array as
// an array literal and a string as raw JSON text, mariadb expanded an array into a list, the
// SQLite drivers refused an object, and mysql2 bound 5 as 5.0.
export function isJsonValue(query: QueryModule, name: string, v: unknown): boolean {
  const input = query.inputs?.[name];
  return v != null && (input?.type.kind === "json" || input?.members !== undefined);
}

/**
 * JSON's null, which a JSON parameter's null stands for where the statement takes no SQL NULL for
 * it, as the engine reports it: a NOT NULL `jsonb` column holds JSON's null and refuses SQL NULL.
 * A `coalesce` or a null test of the parameter takes no SQL NULL either, as for every other type,
 * so `coalesce(:p::jsonb, col)` given null keeps JSON's null rather than `col`; a cast to
 * `nullable(jsonb)` is what passes SQL NULL there. It stays apart from SQL NULL until each driver's
 * binding writes it as the JSON text `null`.
 */
const JSON_NULL: unique symbol = Symbol("JSON null");

/** A JSON parameter's value as JSON: `JSON_NULL` as null. */
export const jsonValue = (v: unknown) => (v === JSON_NULL ? null : v);

/** A JSON parameter's value as the JSON text a driver binds (src/values.ts, `writeJson`), refusing a number the database's JSON holds none for. */
export const jsonText = (query: QueryModule, v: unknown, name: string, at = "") =>
  jsonWriterOf(query)(
    jsonValue(v),
    query.dialect,
    (message) => {
      throw new ParameterError(`Parameter "${name}" ${message}`);
    },
    at,
  );

/** The writer of a JSON parameter's text (src/values.ts, `writeJson`), which every build step passes where a parameter is JSON. */
function jsonWriterOf(query: QueryModule): typeof writeJson {
  if (query.jsonWriter) return query.jsonWriter;
  throw stale(query.source, "jsonWriter, which writes its JSON parameters");
}

/**
 * A parameter's value held to its kind by the checks its module passes (src/value-checks.ts): a
 * date or a time, binary data, and a NaN or an infinity, where its database holds none. A module
 * that lacks the check its parameter needs is refused as stale.
 */
function checkValue(query: QueryModule, kind: Kind | undefined, type: EngineType | undefined, name: string, v: unknown): void {
  const checks = query.valueChecks;
  if (kind !== undefined && TIME.test(kind)) (checks?.time ?? needs(query, "timeCheck"))(kind, name, v);
  if (kind !== undefined && BYTES.test(kind)) (checks?.binary ?? needs(query, "binaryCheck"))(kind, name, v);
  if (typeof v === "number" && !Number.isFinite(v) && query.dialect !== "clickhouse") {
    if (checks?.nonFinite) checks.nonFinite(type, name, v, query.dialect);
    else if (query.dialect !== "postgres" || type?.kind === "float" || type?.kind === "decimal") needs(query, "nonFiniteCheck");
  }
}

const TIME = /\b(?:timestamptz|timestamp|date)\b/;
const BYTES = /\bbytes\b/;
const needs = (query: QueryModule, piece: string): never => {
  throw stale(query.source, `${piece}, which checks its parameters`);
};

/** Whether a value of `kind` is a date or a time: a `timestamp`, a `timestamptz` or a `date`, alone or as each of the kinds its value decides between. */
export const isTime = (kind: Kind) => kind.split("|").every((part) => part === "timestamp" || part === "timestamptz" || part === "date");

/** A vector's floats as the text a VECTOR's `to_vector` and pgvector's input read (src/values.ts), which hold no NaN or infinity, so those are refused. */
export function vectorParameter(v: readonly unknown[], name: string, what: string): string {
  v.forEach((e, i) => {
    if (typeof e !== "number" || !Number.isFinite(e)) {
      throw new ParameterError(`Parameter "${name}" is ${what}, an array of finite numbers, and the element at [${i}] is ${typeof e === "string" ? JSON.stringify(e) : typeof e === "number" ? e : typeof e}.`);
    }
  });
  return vectorText(v as readonly number[]);
}

/** Binary data as Postgres's hex form, `\x0102ff`: Neon's neon() before 0.10 sends a Buffer as JSON, and 0.10 and later send one as this form themselves. */
export function asByteaHex(v: unknown) {
  if (!(v instanceof Uint8Array)) return v;
  let hex = "\\x";
  for (const byte of v) hex += (byte < 16 ? "0" : "") + byte.toString(16);
  return hex;
}

/**
 * A Postgres array literal, written as pg writes one (`arrayString` in pg/lib/utils.js): a nested
 * array in braces, null and undefined as NULL, binary data as `\\x` and its hex, and every other
 * element quoted, with `"` and `\` escaped: a Date as its local time and offset, an object as
 * its JSON, anything else as its string. The elements are separated by `delim`, the element type's
 * delimiter: the server reads `{"a","b"}` as one element of a `geometry[]`, whose delimiter is `:`.
 */
export function arrayLiteral(array: readonly unknown[], delim = ","): string {
  let out = "{";
  for (let i = 0; i < array.length; i++) {
    const v = array[i];
    if (i) out += delim;
    if (v == null) out += "NULL";
    else if (Array.isArray(v)) out += arrayLiteral(v, delim);
    else if (ArrayBuffer.isView(v)) out += "\\" + asByteaHex(new Uint8Array(v.buffer, v.byteOffset, v.byteLength));
    else out += `"${(v instanceof Date ? dateText(v) : typeof v === "object" ? JSON.stringify(v) : String(v)).replace(/[\\"]/g, "\\$&")}"`;
  }
  return out + "}";
}

/** pg's `dateToString`: the local date and time to the millisecond, then the offset; BC for a year before 1. */
function dateText(d: Date): string {
  const pad = (n: number, width = 2) => String(n).padStart(width, "0");
  const year = d.getFullYear();
  const offset = -d.getTimezoneOffset();
  const abs = Math.abs(offset);
  return `${pad(year < 1 ? 1 - year : year, 4)}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}T${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}.${pad(d.getMilliseconds(), 3)}${offset < 0 ? "-" : "+"}${pad(Math.floor(abs / 60))}:${pad(abs % 60)}${year < 1 ? " BC" : ""}`;
}

/**
 * The statement as Reylo sends it to the database, the parameter each value binds, and each
 * placeholder's place in it: the engine's compiled text where a build step wrote one into the
 * module. A query defined by hand without it is taken as written: its `sql` is the statement the
 * database receives, in the database's own placeholders (`$1` on Postgres, `?` on MySQL and
 * SQLite, `@p_1` on SQL Server, whose driver binds by name), and its `params` the binding order,
 * one name per value. Nothing in the run time reads
 * a placeholder off the text: only the engine's lexer knows every string and comment of each dialect.
 */
export function compile(query: QueryModule): { text: string; order: readonly string[]; marks: Marks | undefined } {
  if (query.text && query.order) return { text: query.text, order: query.order, marks: query.marks };
  return { text: query.sql, order: query.params, marks: query.marks };
}

function unsupported(c: unknown, { dialect, runtime, drivers }: QueryModule): TypeError {
  let seen: string;
  if (c === null || (typeof c !== "object" && typeof c !== "function")) seen = String(c);
  else {
    const names = new Set<string>();
    for (let o: object | null = c; o && o !== Object.prototype && o !== Function.prototype; o = Object.getPrototypeOf(o)) {
      for (const key of Object.getOwnPropertyNames(o)) {
        const d = Object.getOwnPropertyDescriptor(o, key);
        if (key !== "constructor" && typeof d?.value === "function") names.add(key);
      }
    }
    seen = names.size ? `an object with ${[...names].slice(0, 12).join(", ")}${names.size > 12 ? ", ..." : ""}` : "an object with no methods";
  }
  // node:sqlite's tag store keeps its database on db. Kysely and Prisma decode every value of a
  // raw query themselves, by their own rules or the driver's parsers, before it returns.
  // Neither hands out a transaction's connection.
  const o = c as { db?: { prepare?: unknown }; selectFrom?: unknown; executeQuery?: unknown; isTransaction?: unknown; $queryRawUnsafe?: unknown; $transaction?: unknown } | null;
  const inTx = " and does not hand out its transaction's connection: take the transaction from the driver's client instead.";
  const hint =
    typeof o?.db?.prepare === "function"
      ? " A tag store is not a client: pass its database, store.db."
      : typeof o?.selectFrom === "function" && typeof o.executeQuery === "function"
        ? ` Kysely decodes the values of its queries itself${o.isTransaction === true ? inTx : ": pass the pool or database its dialect was made with."}`
        : typeof o?.$queryRawUnsafe === "function"
          ? ` Prisma decodes the values of its queries itself${typeof o.$transaction !== "function" ? inTx : ": pass a client of your database's driver, such as the pool its driver adapter was made with."}`
          : dialect === "postgres" && (typeof c === "function" || typeof (o as { query?: unknown } | null)?.query === "function" || typeof (o as { unsafe?: unknown } | null)?.unsafe === "function")
              ? " A wrapper around a driver's client hands back the values its driver already converted, a Date for a timestamp and a string for a bigint, which reylo cannot read back: pass the driver's own pool, client or transaction, or keep the wrapper one of them, as a subclass or a proxy."
              : "";
  // The drivers' own clients first, then the wrappers over them.
  const labels = drivers && [...drivers.filter((d) => d.run || d.atOnce), ...drivers.filter((d) => !d.run && !d.atOnce)].map((d) => d.label).concat("a Drizzle database over one of them");
  const takes = labels ? `It takes ${labels.join("; ")}. A module a bundler builds, or reylo generate typescript writes, takes the drivers its app declares: add your client's driver to the app's package.json, or to a package of its workspace it depends on, or name it in js.drivers in the project file, then build or generate again.` : `It takes a client with ${runtime.clients}.`;
  return new TypeError(`reylo cannot run a ${dialect} statement on ${seen}. ${takes}${hint}`);
}
