// The live check of what Aurora DSQL supports (lab/aurora-dsql/src/replay.ts), on answers made up here.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { type Entry, replay } from "../lab/aurora-dsql/src/replay.ts";

const accepted: Entry = { name: "a", sql: "a", verdict: "accepted" };
const refused: Entry = { name: "r", sql: "r", verdict: "refused", code: "0A000", message: "not supported" };
const setup: Entry = { name: "s", sql: "s", verdict: "setup", code: "40001", message: "conflict" };

/** Replays entries, each statement's answers in turn (an error's code, or null for none), the last one again after. */
async function answered(entries: Entry[], answers: Record<string, (string | null)[]>) {
  const ran: string[] = [];
  const waits: number[] = [];
  const run = async (sql: string) => {
    const codes = answers[sql] ?? [null];
    const code = codes[Math.min(ran.filter((s) => s === sql).length, codes.length - 1)];
    ran.push(sql);
    if (code != null) throw Object.assign(new Error("made up"), code && { code });
  };
  const { ran: completed, checked, changed, unsettled } = await replay(entries, run, async (ms) => waits.push(ms));
  const names = (list: string[]) => list.map((line) => line.split(":")[0]);
  return { completed, checked, changed: names(changed), unsettled: names(unsettled), ran, waits: waits.length };
}

test("answers as recorded change nothing", async () => {
  const { ran, waits, completed, ...report } = await answered([accepted, refused], { r: ["0A000"] });
  assert.deepEqual(report, { checked: 2, changed: [], unsettled: [] });
});

test("a verdict that flips either way is a change", async () => {
  const { ran, waits, completed, ...report } = await answered([accepted, refused], { a: ["0A000"] });
  assert.deepEqual(report, { checked: 2, changed: ["a", "r"], unsettled: [] });
});

test("a lost race is run again, and says nothing of DSQL where it never clears", async () => {
  const cleared = await answered([accepted, refused], { a: ["40001", "40001", null], r: ["40001", "0A000"] });
  assert.deepEqual([cleared.checked, cleared.changed, cleared.unsettled, cleared.waits], [2, [], [], 3]);
  const stuck = await answered([accepted, refused], { a: ["40001"], r: ["40001"] });
  assert.deepEqual([stuck.checked, stuck.changed, stuck.unsettled, stuck.ran.length], [0, [], ["a", "r"], 20]);
});

test("a setup statement is run and never compared", async () => {
  for (const code of [null, "40001", "42P01", "0A000"]) {
    const { checked, changed, unsettled, ran } = await answered([setup, accepted], { s: [code] });
    assert.deepEqual([checked, changed, unsettled, ran.at(-1)], [1, [], [], "a"]);
  }
});

test("another error can't be judged, and a lost connection ends the run", async () => {
  const missing = await answered([accepted, refused], { a: ["42P01"], r: ["42P01"] });
  assert.deepEqual([missing.checked, missing.changed, missing.unsettled], [0, [], ["a", "r"]]);
  for (const code of ["", "ECONNRESET", "08006", "57P01"]) {
    const gone = await answered([accepted, setup, refused], { s: [code], r: ["0A000"] });
    assert.deepEqual([gone.completed, gone.checked, gone.changed, gone.unsettled, gone.ran], [1, 1, [], ["s"], ["a", "s"]]);
  }
});

test("the record replays as itself", async () => {
  const { statements } = JSON.parse(readFileSync(new URL("../engine/migrate/tests/dsql/capabilities.json", import.meta.url), "utf8")) as { statements: Entry[] };
  const verdicts = statements.filter((s) => s.verdict === "accepted" || s.verdict === "refused");
  const { checked, changed, unsettled } = await answered(statements, Object.fromEntries(statements.map((s) => [s.sql, [s.code ?? null]])));
  assert.deepEqual([checked, changed, unsettled], [verdicts.length, [], []]);
});
