// Unit tests for src/leaderboard.ts. Run: node --experimental-strip-types tests/leaderboard.test.ts
import assert from "node:assert/strict";
import { dayReturns, excessVs, signFlipP, verdict, leaderboard, baseline, etSession, utcDay, type Point } from "../src/leaderboard.ts";

const close = (a: number, b: number, e = 1e-12) => assert.ok(Math.abs(a - b) < e, `${a} ≈ ${b}`);
const tests: [string, () => void][] = [];
const test = (name: string, f: () => void) => tests.push([name, f]);
// A session of points for one book: start equity, then a list of later equities (times 09:45 ET onward).
const day = (s: string, date: string, eqs: number[]): Point[] =>
  eqs.map((e, i) => ({ s, t: new Date(Date.parse(`${date}T13:45:00Z`) + i * 15 * 60e3).toISOString(), e }));
// A book's equity over several sessions, continuous like a real book: each session opens where the last one closed
// and returns rets[i], so close-to-close and within-day returns agree (nothing moves overnight).
const run = (s: string, dates: string[], rets: number[]): Point[] => {
  let e = 100;
  return dates.flatMap((d, i) => { const p = day(s, d, [e, e * (1 + rets[i])]); e *= 1 + rets[i]; return p; });
};

test("sessions bucket by Eastern date, not UTC", () => {
  // 23:30 ET on Oct 12 is 03:30 UTC on Oct 13.
  assert.equal(etSession(new Date("2026-10-13T03:30:00Z")), "2026-10-12");
  assert.equal(utcDay(new Date("2026-10-13T03:30:00Z")), "2026-10-13");
  assert.equal(etSession(new Date("2026-10-13T13:45:00Z")), "2026-10-13");
});

test("day return is last/first − 1 within each session; single-point days are skipped", () => {
  const pts = [...day("ml", "2026-10-12", [100, 101, 99]), ...day("ml", "2026-10-13", [99, 102]), ...day("ml", "2026-10-14", [50])];
  const r = dayReturns(pts.reverse(), etSession);
  close(r.ml["2026-10-12"], 99 / 100 - 1);
  close(r.ml["2026-10-13"], 102 / 99 - 1);
  assert.ok(!("2026-10-14" in r.ml));
});

test("excess only counts days both books have", () => {
  const { days, excess } = excessVs({ a: .01, b: .02, c: .03 }, { b: .01, c: .05, d: 0 });
  assert.deepEqual(days, ["b", "c"]);
  close(excess[0], .01); close(excess[1], -.02);
});

test("sign-flip p is exact for small n and deterministic for large n", () => {
  // n = 3, all +1: only the two all-same-sign flips reach |sum| = 3 → p = 2/8.
  close(signFlipP([1, 1, 1])!, 2 / 8);
  // Mixed signs with zero sum: every flip is at least as extreme → p = 1.
  close(signFlipP([1, -1])!, 1);
  const xs = Array.from({ length: 40 }, (_, i) => ((i * 7919) % 13 - 6) / 1e4 + 2e-4);
  const p1 = signFlipP(xs), p2 = signFlipP(xs);
  assert.equal(p1, p2, "same input → same p");
  assert.ok(p1! < .05, "a steady positive edge over 40 days is unlikely to be luck");
  assert.equal(signFlipP([]), null);
});

test("verdict thresholds", () => {
  assert.equal(verdict(4, .001), "TOO EARLY");
  assert.equal(verdict(5, .01), "REAL EDGE?");
  assert.equal(verdict(5, .07), "MAYBE");
  assert.equal(verdict(20, .4), "COULD BE LUCK");
  assert.equal(verdict(20, null), "TOO EARLY");
  assert.equal(verdict(20, .01, -1), "WORSE THAN RANDOM", "reliably behind random is not an edge");
  assert.equal(verdict(20, .07, -1), "COULD BE LUCK");
});

test("leaderboard ranks by average daily excess over random, excludes the random book, empties last", () => {
  const dates = ["2026-10-12", "2026-10-13", "2026-10-14"];
  const pts: Point[] = [
    ...run("random", dates, [0, 0, 0]),
    ...run("ml", dates, [.001, .001, .001]),                 // +10bp/day
    ...run("dip", dates, [.0035, -.001, -.001]),             // +35, −10, −10 → avg +5
    ...run("yolo", dates, [-.002, -.002, -.002]),            // −20bp/day
  ];
  const rows = leaderboard(pts, ["ml", "random", "dip", "yolo", "scan"], etSession);
  assert.deepEqual(rows.map(r => r.key), ["ml", "dip", "yolo", "scan"]);
  const ml = rows[0];
  assert.equal(ml.sessions, 3); assert.equal(ml.wins, 3);
  close(ml.avgBp!, 10, 1e-9); close(ml.totalBp, 30, 1e-9);
  assert.equal(ml.verdict, "TOO EARLY");
  assert.equal(rows[1].wins, 1);
  assert.equal(rows[3].sessions, 0); assert.equal(rows[3].avgBp, null);
  const b = baseline(pts, etSession);
  assert.equal(b.sessions, 3); close(b.avgBp!, 0);
});

test("a book with a declared baseline is judged against it, and that baseline gets no row", () => {
  const dates = ["2026-10-12", "2026-10-13"];
  const pts: Point[] = [
    ...run("random", dates, [.003, .003]),                // +30bp
    ...run("patient_random", dates, [-.001, -.001]),      // −10bp
    ...run("patient", dates, [0, 0]),                     // 0: −30 vs random, +10 vs its own random
    ...run("ml", dates, [.001, .001]),                    // +10: −20 vs random
  ];
  const rows = leaderboard(pts, ["ml", "random", "patient", "patient_random"], etSession, "random", { patient: "patient_random" });
  assert.deepEqual(rows.map(r => r.key), ["patient", "ml"]);
  close(rows[0].avgBp!, 10, 1e-9); assert.equal(rows[0].vs, "patient_random"); assert.equal(rows[0].wins, 2);
  close(rows[1].avgBp!, -20, 1e-9); assert.equal(rows[1].vs, "random");
  // Without the declaration it falls back to random and patient_random is just another book.
  const plain = leaderboard(pts, ["ml", "random", "patient", "patient_random"], etSession);
  assert.equal(plain.find(r => r.key === "patient")!.vs, "random");
  close(plain.find(r => r.key === "patient")!.avgBp!, -30, 1e-9);
  assert.ok(plain.some(r => r.key === "patient_random"));
});

test("a book carried overnight gets the gap in the next session's return (close to close)", () => {
  // Swing holds overnight: closes 15:59 at 100.5, opens the next morning at 101.5 (gap), ends that day at 101.5.
  // Within-day last/first would say 0 for day 2; close to close it is 101.5 / 100.5 − 1. Its random twin is flat.
  const at = (s: string, iso: string, e: number): Point => ({ s, t: iso, e });
  const pts: Point[] = [
    at("swing", "2026-10-12T13:45:00Z", 100), at("swing", "2026-10-12T19:59:00Z", 100.5),
    at("swing", "2026-10-13T13:31:00Z", 101.5), at("swing", "2026-10-13T19:59:00Z", 101.5),
    at("swing", "2026-10-14T13:31:00Z", 101), at("swing", "2026-10-14T19:59:00Z", 101.5),
    ...day("swing_random", "2026-10-12", [100, 100]), ...day("swing_random", "2026-10-13", [100, 100]), ...day("swing_random", "2026-10-14", [100, 100]),
    ...day("random", "2026-10-12", [100, 100]), ...day("random", "2026-10-13", [100, 100]), ...day("random", "2026-10-14", [100, 100]),
  ];
  const r = dayReturns(pts, etSession);
  close(r.swing["2026-10-12"], 100.5 / 100 - 1);
  close(r.swing["2026-10-13"], 101.5 / 100.5 - 1);
  close(r.swing["2026-10-14"], 0);                     // dipped overnight and recovered: no change close to close
  const rows = leaderboard(pts, ["random", "swing", "swing_random"], etSession, "random", { swing: "swing_random" });
  assert.deepEqual(rows.map(x => x.key), ["swing"]);
  assert.equal(rows[0].vs, "swing_random");
  close(rows[0].totalBp, (100.5 / 100 - 1 + 101.5 / 100.5 - 1) * 1e4, 1e-6); // the overnight gap is counted once
});

let failed = 0;
for (const [name, f] of tests) {
  try { f(); console.log("ok  ", name); } catch (e) { failed++; console.error("FAIL", name, "\n", e); }
}
if (failed) { console.error(`${failed} failed`); process.exit(1); }
console.log(`${tests.length} passed`);
