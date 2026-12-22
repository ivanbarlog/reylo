// Judges what a cluster answers now against engine/migrate/tests/dsql/capabilities.json, apart from
// the connection (capabilities.ts), so that tests/dsql-capabilities.test.ts holds it with no cluster.
export type Entry = { name: string; sql: string; verdict: "accepted" | "refused" | "invalid" | "setup"; code?: string; message?: string };
export type Report = {
  /** How many entries ran: all of them, unless the cluster went away. */
  ran: number;
  /** How many entries said what DSQL supports, and were answered so that it could be judged. */
  checked: number;
  /** The entries DSQL took and now refuses, or refused and now takes. */
  changed: string[];
  /** The entries whose answer says nothing of what DSQL supports. */
  unsettled: string[];
};

const ATTEMPTS = 10;
/** SQLSTATE of a feature DSQL doesn't support, and of a transaction that lost a race. */
const [UNSUPPORTED, CONFLICT] = ["0A000", "40001"];

/** The error a statement ends in, or none; one that lost a race with another change is run again. */
async function answer(sql: string, run: (sql: string) => Promise<unknown>, wait: (ms: number) => Promise<unknown>): Promise<{ code: string; message: string } | undefined> {
  for (let attempt = 1; ; attempt++) {
    try {
      await run(sql);
      return undefined;
    } catch (error) {
      const { code = "", message } = error as Error & { code?: string };
      if (code !== CONFLICT || attempt === ATTEMPTS) return { code, message };
      await wait(100 * 2 ** Math.min(attempt, 5));
    }
  }
}

/**
 * Runs every statement in the record's order, which later ones rest on, and compares those that say
 * what DSQL supports: one recorded as `setup` failed for want of an object, and one as `invalid` is
 * no Postgres either.
 */
export async function replay(statements: Entry[], run: (sql: string) => Promise<unknown>, wait: (ms: number) => Promise<unknown>): Promise<Report> {
  const report: Report = { ran: 0, checked: 0, changed: [], unsettled: [] };
  for (const [at, { name, sql, verdict, code, message }] of statements.entries()) {
    const now = await answer(sql, run, wait);
    // An error with no SQLSTATE, or of class 08 or 57, is the connection's or the server's going away.
    if (now && !/^(?!08|57)[0-9A-Z]{5}$/.test(now.code)) {
      report.unsettled.push(`${name}: the cluster went away (${now.message}), so it and the ${statements.length - at - 1} statements after it weren't checked`);
      break;
    }
    report.ran++;
    if (verdict !== "accepted" && verdict !== "refused") continue;
    const told = `${name}: ${sql}\n  recorded: ${verdict}${code ? ` (${code}: ${message})` : ""}\n  now:      ${now ? `${now.code}: ${now.message}` : "accepted"}`;
    const same = now ? verdict === "refused" && (now.code === code || now.code === UNSUPPORTED) : verdict === "accepted";
    // Any other error, such as a missing table, may only follow from an earlier statement's answer.
    if (!same && now && now.code !== UNSUPPORTED) {
      report.unsettled.push(told);
      continue;
    }
    report.checked++;
    if (!same) report.changed.push(told);
  }
  return report;
}
