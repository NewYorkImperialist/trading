// Unit tests for src/leaderboard.ts. Run: node --experimental-strip-types tests/leaderboard.test.ts
import assert from "node:assert/strict";
import { dayReturns, excessVs, signFlipP, verdict, leaderboard, baseline, etSession, utcDay, type Point } from "../src/leaderboard.ts";

const close = (a: number, b: number, e = 1e-12) => assert.ok(Math.abs(a - b) < e, `${a} ≈ ${b}`);
const tests: [string, () => void][] = [];
const test = (name: string, f: () => void) => tests.push([name, f]);
// A session of points for one book: start equity, then a list of later equities (times 09:45 ET onward).
const day = (s: string, date: string, eqs: number[]): Point[] =>
  eqs.map((e, i) => ({ s, t: new Date(Date.parse(`${date}T13:45:00Z`) + i * 15 * 60e3).toISOString(), e }));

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
  const pts: Point[] = [];
  dates.forEach((d, i) => {
    pts.push(...day("random", d, [100, 100]));
    pts.push(...day("ml", d, [100, 100.1]));                 // +10bp/day
    pts.push(...day("dip", d, [100, i === 0 ? 100.35 : 99.9])); // +35, −10, −10 → avg +5
    pts.push(...day("yolo", d, [100, 99.8]));                // −20bp/day
  });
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
  const pts: Point[] = [];
  for (const d of dates) {
    pts.push(...day("random", d, [100, 100.3]));          // +30bp
    pts.push(...day("patient_random", d, [100, 99.9]));   // −10bp
    pts.push(...day("patient", d, [100, 100]));           // 0: −30 vs random, +10 vs its own random
    pts.push(...day("ml", d, [100, 100.1]));              // +10: −20 vs random
  }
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

let failed = 0;
for (const [name, f] of tests) {
  try { f(); console.log("ok  ", name); } catch (e) { failed++; console.error("FAIL", name, "\n", e); }
}
if (failed) { console.error(`${failed} failed`); process.exit(1); }
console.log(`${tests.length} passed`);
