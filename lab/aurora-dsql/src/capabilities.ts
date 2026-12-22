// Runs each statement of engine/migrate/tests/dsql/capabilities.json on the cluster DATABASE_URL
// names, in the file's order, and fails where the cluster now answers otherwise: Aurora DSQL takes
// what it used to refuse as AWS adds to it, and Reylo Migrate refuses by this record. It needs an
// empty cluster and drops nothing, so it runs on one made for it.
import { readFileSync } from "node:fs";
import { setTimeout as sleep } from "node:timers/promises";
import { DsqlSigner } from "@aws-sdk/dsql-signer";
import pg from "pg";
import { type Entry, replay } from "./replay.ts";

const record = new URL("../../../engine/migrate/tests/dsql/capabilities.json", import.meta.url);
const { statements } = JSON.parse(readFileSync(record, "utf8")) as { statements: Entry[] };

const { hostname } = new URL(process.env.DATABASE_URL ?? "");
const signer = new DsqlSigner({ hostname, region: hostname.split(".")[2] });
// One connection, as the record was made: a statement may set what a later one reads.
const client = new pg.Client({ host: hostname, user: "admin", database: "postgres", ssl: true, password: () => signer.getDbConnectAdminAuthToken() });
// A connection lost fails the query it was running, or the next one.
client.on("error", () => {});
await client.connect();
const { ran, checked, changed, unsettled } = await replay(statements, (sql) => client.query(sql), sleep);
await client.end().catch(() => {});

const verdicts = statements.filter((s) => s.verdict === "accepted" || s.verdict === "refused").length;
if (changed.length) console.error(`DSQL changed its answer to ${changed.length}:\n${changed.join("\n")}`);
if (unsettled.length) console.error(`Couldn't tell for ${unsettled.length}:\n${unsettled.join("\n")}`);
console.log(`${changed.length || unsettled.length ? "failed" : "ok"}: ran ${ran} of ${statements.length} statements, and checked ${checked} of the ${verdicts} that say what DSQL supports`);
process.exit(changed.length || unsettled.length ? 1 : 0);
