// "Who's beating random": per-day (stocks: ET trading session; crypto: UTC day) return of every book against the
// random book's return over the same day, plus a sign-flip test of whether the average daily edge could be luck.
// Pure functions (no DOM), so tests/leaderboard.test.ts can run them under node.

export type Point = { s: string; t: string; e: number };
export type Verdict = "TOO EARLY" | "COULD BE LUCK" | "MAYBE" | "REAL EDGE?" | "WORSE THAN RANDOM";
export type Row = {
  key: string; sessions: number; avgBp: number | null; wins: number; totalBp: number; p: number | null; verdict: Verdict;
  excess: number[]; days: string[]; vs: string;
};

const etDay = new Intl.DateTimeFormat("en-CA", { timeZone: "America/New_York", year: "numeric", month: "2-digit", day: "2-digit" });
/** Trading-session key for a stock point: its Eastern-time calendar date. */
export const etSession = (t: Date) => etDay.format(t);
/** Day key for a crypto point: its UTC calendar date (crypto trades 24/7, so there is no session close). */
export const utcDay = (t: Date) => t.toISOString().slice(0, 10);

/**
 * Per book, per day: the day's last equity over the previous day's last − 1 (close to close, as python/checkup.py
 * session_returns and promotion.py), so a book that carries positions overnight (Swing) has the gap in that day's
 * return; a book's first day is measured from its own first point. For books that are flat overnight this equals
 * last/first. Days with fewer than two points are skipped (their last point still anchors the next day).
 */
export function dayReturns(points: Point[], dayOf: (t: Date) => string): Record<string, Record<string, number>> {
  const span: Record<string, Record<string, { t0: number; e0: number; t1: number; e1: number }>> = {};
  for (const p of points || []) {
    const t = Date.parse(p.t), e = +p.e;
    if (!isFinite(t) || !(e > 0)) continue;
    const d = dayOf(new Date(t)), b = (span[p.s] ||= {}), x = b[d];
    if (!x) b[d] = { t0: t, e0: e, t1: t, e1: e };
    else {
      if (t < x.t0) { x.t0 = t; x.e0 = e; }
      if (t >= x.t1) { x.t1 = t; x.e1 = e; }
    }
  }
  const out: Record<string, Record<string, number>> = {};
  for (const [k, days] of Object.entries(span)) {
    out[k] = {};
    let prev: number | null = null;
    for (const d of Object.keys(days).sort()) {
      const x = days[d];
      if (x.t1 > x.t0) out[k][d] = x.e1 / (prev ?? x.e0) - 1;
      prev = x.e1;
    }
  }
  return out;
}

/** Daily excess returns of `book` over `base` on the days both have. */
export function excessVs(book: Record<string, number> = {}, base: Record<string, number> = {}) {
  const days = Object.keys(book).filter(d => d in base).sort();
  return { days, excess: days.map(d => book[d] - base[d]) };
}

/** Deterministic xorshift32 in [0, 1). */
function rng(seed: number) {
  let s = seed >>> 0 || 0x9e3779b9;
  return () => { s ^= s << 13; s >>>= 0; s ^= s >>> 17; s ^= s << 5; s >>>= 0; return s / 4294967296; };
}

/**
 * Two-sided sign-flip test of "mean daily excess = 0": if the book had no edge, each day's excess is equally likely
 * to be positive or negative, so flipping signs at random shows how often noise alone gives an average this far from
 * zero. Exact over all 2^n flips for n ≤ 12, otherwise `draws` seeded random flips (same input → same p).
 */
export function signFlipP(xs: number[], draws = 4000, seed = 12345): number | null {
  const n = xs.length;
  if (!n) return null;
  const obs = Math.abs(xs.reduce((a, b) => a + b, 0)) - 1e-15;
  let hit = 0, total = 0;
  if (n <= 12) {
    for (let m = 0; m < 1 << n; m++) {
      let s = 0;
      for (let i = 0; i < n; i++) s += m & (1 << i) ? -xs[i] : xs[i];
      if (Math.abs(s) >= obs) hit++;
      total++;
    }
  } else {
    const r = rng(seed);
    for (let k = 0; k < draws; k++) {
      let s = 0;
      for (let i = 0; i < n; i++) s += r() < .5 ? -xs[i] : xs[i];
      if (Math.abs(s) >= obs) hit++;
      total++;
    }
  }
  return hit / total;
}

export const MIN_SESSIONS = 5;
/** The test is two-sided: a book reliably behind random is flagged as worse, not as an edge. */
export function verdict(n: number, p: number | null, mean = 1): Verdict {
  if (n < MIN_SESSIONS || p == null) return "TOO EARLY";
  if (p < .05) return mean > 0 ? "REAL EDGE?" : "WORSE THAN RANDOM";
  return p < .1 && mean > 0 ? "MAYBE" : "COULD BE LUCK";
}

/**
 * One row per book (except the random baselines), ranked by average daily excess over its baseline (bp): `randomKey`,
 * or the book's own same-policy random book from `baselines` (books_meta `baseline`, e.g. patient → patient_random).
 * Books with no comparable days sort last, in the given order.
 */
export function leaderboard(points: Point[], keys: string[], dayOf: (t: Date) => string, randomKey = "random", baselines: Record<string, string> = {}): Row[] {
  const r = dayReturns(points, dayOf), bases = new Set([randomKey, ...Object.values(baselines)]);
  const rows = keys.filter(k => !bases.has(k)).map(key => {
    const vs = baselines[key] || randomKey;
    const { days, excess } = excessVs(r[key], r[vs] || {}), n = excess.length;
    const sum = excess.reduce((a, b) => a + b, 0), p = n ? signFlipP(excess) : null;
    return { key, sessions: n, avgBp: n ? sum / n * 1e4 : null, wins: excess.filter(x => x > 0).length, totalBp: sum * 1e4, p, verdict: verdict(n, p, sum), excess, days, vs };
  });
  const idx = new Map(keys.map((k, i) => [k, i]));
  return rows.sort((a, b) => (b.avgBp ?? -Infinity) - (a.avgBp ?? -Infinity) || idx.get(a.key)! - idx.get(b.key)!);
}

/** The random book's own days (for the baseline line under the table). */
export function baseline(points: Point[], dayOf: (t: Date) => string, randomKey = "random") {
  const days = dayReturns(points, dayOf)[randomKey] || {}, xs = Object.values(days);
  return { sessions: xs.length, avgBp: xs.length ? xs.reduce((a, b) => a + b, 0) / xs.length * 1e4 : null };
}
