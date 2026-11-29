// Each database's error names, by the code its errors carry, which an app imports to name an error
// `.try()` gave (src/query-error.ts): `postgresErrors[error.code]`, `mysqlErrors[error.errno]`,
// `clickhouseErrors[error.number]`. An error carries its code alone, so that a bundle holds a list
// only where the app imports it.
import { POSTGRES_CODES } from "./error-codes-postgres.ts";
import { MYSQL_ERRORS } from "./error-codes-mysql.ts";
import { CLICKHOUSE_CODES } from "./error-codes-clickhouse.ts";
import type { ClickhouseCode, MysqlCode, PostgresCondition } from "./query-error.ts";

/** A list kept as runs of consecutive numbers, `[first, names]`, as one name by number. */
function byNumber<Name extends string>(runs: readonly (readonly [number, readonly Name[]])[]): { readonly [n: number]: Name | undefined } {
  const out: Record<number, Name> = {};
  for (const [first, names] of runs) names.forEach((name, i) => (out[first + i] = name));
  return out;
}

/** The condition name of each SQLSTATE Postgres defines, as `postgresErrors["23505"]`, `"unique_violation"`. */
export const postgresErrors: { readonly [code: string]: PostgresCondition | undefined } = POSTGRES_CODES;

/** The name of each error number a MySQL Reylo supports sends a client, as `mysqlErrors[1062]`, `"ER_DUP_ENTRY"`: its newest, where a later version renamed it. */
export const mysqlErrors = /* @__PURE__ */ byNumber<MysqlCode>(MYSQL_ERRORS);

/** The name of each error number ClickHouse raises, as `clickhouseErrors[60]`, `"UNKNOWN_TABLE"`. */
export const clickhouseErrors = /* @__PURE__ */ byNumber<ClickhouseCode>(CLICKHOUSE_CODES);
