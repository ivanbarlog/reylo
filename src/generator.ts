// Helper and TypeScript types for third-party Reylo code generators (`reylo/generator`).
//
// A generator configured under `generators:` in `.reylo.yaml` is spawned by `reylo generate` and
// speaks one-shot NDJSON JSON-RPC 2.0 over stdio:
//
//   import { writeFileSync } from "node:fs";
//   import { defineGenerator } from "reylo/generator";
//
//   defineGenerator(({ schema, queries, options }) => {
//     writeFileSync("src/generated.ts", render(schema, queries));
//     return { files: ["src/generated.ts"] };
//   });
//
// `defineGenerator` redirects `console.log` (and other stdout-writing console methods) to stderr
// so stray logs never corrupt the JSON-RPC stream on stdout.
import { Console } from "node:console";
import { createInterface } from "node:readline";
import type { Readable, Writable } from "node:stream";
import type { Dialect, StatementDescriptor, Type } from "../spec/index.ts";

export type * from "../spec/index.ts";

/** The `params` object sent in a JSON-RPC 2.0 `generate` request. */
export interface GenerateParams {
  /** Protocol major version. */
  version: 1;
  /** Reylo CLI version (e.g. "0.10.0"). */
  reylo_version: string;
  /** Database dialect and server version (RTD `Dialect`). */
  dialect: Dialect;
  /** Absolute path to the project root (directory of `.reylo.yaml` / `package.json`). */
  root: string;
  /** Present and true when `reylo generate` was invoked with an explicit path or glob filter. */
  scoped?: true;
  /** Full database schema descriptor. */
  schema: SchemaDescriptor;
  /** Analyzed `.sql` query files, sorted deterministically by `file`. */
  queries: QueryEntry[];
  /** Free-form options object from this generator's entry in `.reylo.yaml`, if configured. */
  options?: Record<string, unknown>;
}

/** One analyzed `.sql` query file passed to a generator. */
export interface QueryEntry {
  /** Path relative to `root`, with forward slashes (e.g. "src/queries/get_user.sql"). */
  file: string;
  /** Raw `.sql` file text as written on disk. */
  raw: string;
  /** Full RTD `StatementDescriptor` (same shape as `reylo analyze --format json`). */
  descriptor: StatementDescriptor;
}

/** The optional `result` returned from a generator handler. */
export interface GenerateResult {
  /** Paths written (relative to `root` or absolute), printed by `reylo generate`. */
  files?: string[];
  /** Non-fatal warnings printed by `reylo generate`. */
  warnings?: string[];
}

/** Structured database schema descriptor using RTD `Type` on every column. */
export interface SchemaDescriptor {
  dialect: Dialect;
  /** Active default namespace ("public" on Postgres, current DB on MySQL/ClickHouse, "main" on SQLite, "dbo" on SQL Server). */
  default_schema?: string;
  /** Tables and views, sorted deterministically by `(schema, name)`. */
  tables: SchemaTable[];
  /** Named user-defined types (Postgres enums, domains, composites, ranges). */
  types?: SchemaNamedType[];
  /** Dialect-specific objects outside the shared relational core. */
  extras?: DialectExtras;
}

export type TableKind = "table" | "view" | "materialized_view" | "foreign_table";

export interface SchemaTable {
  /** Namespace where the dialect has schemas (e.g. "public" on Postgres, "dbo" on SQL Server). */
  schema?: string;
  name: string;
  kind: TableKind;
  comment?: string;
  /** Columns in ordinal position order. */
  columns: SchemaColumn[];
  primary_key?: PrimaryKey;
  unique?: UniqueConstraint[];
  foreign_keys?: ForeignKey[];
  indexes?: Index[];
  /** Raw CHECK expressions (enforced type narrowings are already folded into `column.type`). */
  checks?: CheckConstraint[];
  /** Dialect-specific table metadata (e.g. Postgres `rls`/`partition_of`, MySQL `engine`/`collation`, SQLite `strict`/`without_rowid`, ClickHouse `engine`/`sorting_key`). */
  extras?: Record<string, unknown>;
}

export type GeneratedKind = "identity_always" | "identity_by_default" | "stored" | "virtual" | "auto_increment";

export interface SchemaColumn {
  name: string;
  /** Full RTD `Type`, matching `StatementDescriptor`. */
  type: Type;
  /** Accepts NULL (matches RTD `Slot.nullable`). */
  nullable?: true;
  /** Omittable on INSERT (has DEFAULT, IDENTITY, SERIAL, AUTO_INCREMENT, or GENERATED). */
  has_default?: true;
  /** Server-rendered default expression (e.g. "now()", "gen_random_uuid()"). */
  default_sql?: string;
  /** Auto-generated or identity column kind, when applicable. */
  generated?: GeneratedKind;
  /** Cannot be supplied directly on INSERT/UPDATE (e.g. `GENERATED ALWAYS AS`, materialized views). */
  readonly?: true;
  comment?: string;
  /** Dialect-specific column metadata (e.g. `declared_type`, `collation`, `generated_expression`). */
  extras?: Record<string, unknown>;
}

export interface PrimaryKey {
  name?: string;
  columns: string[];
}

export interface UniqueConstraint {
  name?: string;
  columns: string[];
  /** Postgres `NULLS NOT DISTINCT`. */
  nulls_not_distinct?: true;
}

export type ForeignKeyAction = "no_action" | "restrict" | "cascade" | "set_null" | "set_default";

export interface ForeignKeyTarget {
  schema?: string;
  table: string;
  columns: string[];
}

export interface ForeignKey {
  name?: string;
  columns: string[];
  references: ForeignKeyTarget;
  on_delete?: ForeignKeyAction;
  on_update?: ForeignKeyAction;
  deferrable?: true;
}

export type IndexNulls = "first" | "last";

export interface IndexColumn {
  name?: string;
  expression?: string;
  desc?: true;
  nulls?: IndexNulls;
}

export interface Index {
  name: string;
  columns: IndexColumn[];
  unique?: true;
  /** Access method (e.g. "btree", "gin", "gist", "hash", "hnsw"). */
  method?: string;
  /** Partial index `WHERE` predicate, as rendered by the server. */
  where?: string;
}

export interface CheckConstraint {
  name?: string;
  expression: string;
  /** Postgres `NOT VALID` or SQL Server `is_not_trusted` (unvalidated — not reflected in `column.type`). */
  not_valid?: true;
}

export type NamedTypeKind = "enum" | "domain" | "composite" | "range";

export interface SchemaNamedType {
  schema?: string;
  name: string;
  kind: NamedTypeKind;
  /** RTD representation (`EnumType`, `StructType`, `RangeType`, or narrowed base `Type` for domains). */
  type: Type;
  comment?: string;
}

export interface SchemaFunction {
  schema: string;
  name: string;
  definition: string;
}

export interface SchemaPolicy {
  schema: string;
  table: string;
  name: string;
  definition: string;
}

export interface SchemaTrigger {
  schema?: string;
  table: string;
  name: string;
  definition: string;
}

export interface MysqlRoutine {
  name: string;
  kind: string;
  definition: string;
}

export type DialectExtras =
  | {
      dialect: "postgres";
      schemas?: string[];
      extensions?: string[];
      functions?: SchemaFunction[];
      policies?: SchemaPolicy[];
      triggers?: SchemaTrigger[];
    }
  | {
      dialect: "mysql";
      charset?: string;
      collation?: string;
      routines?: MysqlRoutine[];
      triggers?: SchemaTrigger[];
    }
  | {
      dialect: "sqlite";
      triggers?: SchemaTrigger[];
    }
  | {
      dialect: "sqlserver";
      schemas?: string[];
      triggers?: SchemaTrigger[];
    }
  | {
      dialect: "clickhouse";
    };

export type GeneratorHandler = (params: GenerateParams) => void | GenerateResult | Promise<void | GenerateResult>;

interface RpcRequest {
  jsonrpc?: string;
  id?: number | string | null;
  method?: string;
  params?: unknown;
}

function writeLine(output: Writable, payload: unknown): Promise<void> {
  return new Promise((resolve, reject) => {
    output.write(`${JSON.stringify(payload)}\n`, "utf8", (err) => (err ? reject(err) : resolve()));
  });
}

/**
 * Serves one or more NDJSON JSON-RPC 2.0 `generate` requests from `input`, writing responses to
 * `output`. Useful for testing a generator handler against in-memory streams.
 */
export async function runGenerator(handler: GeneratorHandler, input: Readable, output: Writable): Promise<void> {
  const rl = createInterface({ input, crlfDelay: Infinity });
  for await (const rawLine of rl) {
    const line = rawLine.trim();
    if (!line) continue;
    let parsed: unknown;
    try {
      parsed = JSON.parse(line);
    } catch (err) {
      await writeLine(output, {
        jsonrpc: "2.0",
        id: null,
        error: { code: -32700, message: `Parse error: ${err instanceof Error ? err.message : String(err)}` },
      });
      continue;
    }
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
      await writeLine(output, {
        jsonrpc: "2.0",
        id: null,
        error: { code: -32600, message: "Invalid Request: expected a JSON object" },
      });
      continue;
    }
    const request = parsed as RpcRequest;
    const id = request.id;
    if (request.jsonrpc !== "2.0") {
      await writeLine(output, {
        jsonrpc: "2.0",
        id: id ?? null,
        error: { code: -32600, message: `Invalid Request: expected jsonrpc "2.0"` },
      });
      continue;
    }
    if (request.method === "generate") {
      const params = request.params as { version?: unknown } | null | undefined;
      if (!params || typeof params !== "object" || Array.isArray(params) || params.version !== 1) {
        if (id !== undefined) {
          await writeLine(output, {
            jsonrpc: "2.0",
            id,
            error: {
              code: -32602,
              message: `Unsupported generator protocol version: ${JSON.stringify(params && typeof params === "object" && !Array.isArray(params) ? params.version : undefined)} (expected 1)`,
            },
          });
        }
        continue;
      }
      try {
        const result = (await handler(request.params as GenerateParams)) ?? {};
        if (id !== undefined) {
          await writeLine(output, { jsonrpc: "2.0", id, result });
        }
      } catch (err) {
        if (id !== undefined) {
          await writeLine(output, {
            jsonrpc: "2.0",
            id,
            error: { code: -32000, message: err instanceof Error ? err.message : String(err) },
          });
        }
      }
    } else if (id !== undefined) {
      await writeLine(output, {
        jsonrpc: "2.0",
        id,
        error: { code: -32601, message: `Method not found: ${String(request.method)}` },
      });
    }
  }
}

/**
 * Registers a third-party Reylo generator on stdio.
 *
 * Redirects stdout-writing `console` methods (`log`, `info`, `debug`, `dir`, `table`, etc.) to
 * `process.stderr` so user logs never corrupt the JSON-RPC stream on `process.stdout`, then runs
 * `handler` for each incoming `generate` request until `process.stdin` closes.
 */
export async function defineGenerator(handler: GeneratorHandler): Promise<void> {
  const stderrConsole = new Console(process.stderr, process.stderr);
  const methods = [
    "log",
    "info",
    "debug",
    "dir",
    "dirxml",
    "table",
    "trace",
    "assert",
    "count",
    "countReset",
    "group",
    "groupCollapsed",
    "groupEnd",
    "time",
    "timeEnd",
    "timeLog",
  ] as const;
  for (const method of methods) {
    (console as unknown as Record<string, unknown>)[method] = stderrConsole[method].bind(stderrConsole);
  }
  await runGenerator(handler, process.stdin, process.stdout);
}
