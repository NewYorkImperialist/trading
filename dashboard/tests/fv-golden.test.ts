// CITADEL + MODEL: the TS fair-value features and predictions match Python's (tests/fixtures/fair_value_golden.json,
// written by python/research_fairvalue.py golden). Run: node --experimental-strip-types tests/fv-golden.test.ts
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { MarketSim, FV_FEATURES, loadFv, fvPredict, type Book, type Trade } from "../src/mm-sim.ts";
import FVJ from "../src/fv/fv-btc-v1.json" with { type: "json" };

const G = JSON.parse(readFileSync(new URL("../../tests/fixtures/fair_value_golden.json", import.meta.url), "utf8")).btc;
const MODELS = readFileSync(new URL("../../models/fv-btc-v1.json", import.meta.url), "utf8");
let failed = 0;
const check = (name: string, f: () => void) => { try { f(); console.log("ok  ", name); } catch (e) { failed++; console.log("FAIL", name, "\n   ", (e as Error).message); } };

/** Replays the golden BTC stream through MarketSim in time order (venue, then book, then trade at equal times). */
export function goldenRun(onAsOf: (sim: MarketSim, asOf: number, i: number) => void) {
  const fv = loadFv(FVJ, "5")!;
  const sim = new MarketSim({ fv, retailRate: 1e-9, seed: 1 });
  type Ev = { t: number; k: number; x: any };
  const ev: Ev[] = [...G.venue.map((x: any) => ({ t: x.t, k: 0, x })), ...G.books.map((x: any) => ({ t: x.t, k: 1, x })), ...G.trades.map((x: any, i: number) => ({ t: x.t, k: 2, x: { ...x, seq: i + 1 } }))];
  ev.sort((a, b) => a.t - b.t || a.k - b.k);
  let j = 0;
  G.as_of.forEach((asOf: number, i: number) => {
    for (; j < ev.length && ev[j].t <= asOf; j++) {
      const e = ev[j];
      if (e.k === 0) sim.feedVenue(e.t, e.x.px, e.x.px, e.x.qty, e.x.buy);
      else if (e.k === 1) sim.feed(e.x as Book, []);
      else sim.feed(null, [{ seq: e.x.seq, t: e.t, px: e.x.px, qty: e.x.qty, side: e.x.buy ? "buy" : "sell" } as Trade]);
    }
    onAsOf(sim, asOf, i);
  });
}

check("embedded model is the committed models/fv-btc-v1.json and the golden fixture's", () => {
  assert.deepEqual(FVJ, JSON.parse(MODELS));
  assert.deepEqual((FVJ as any).features, FV_FEATURES);
  assert.deepEqual(G.model.horizons, (FVJ as any).horizons);
});

check("features, mid, basis and ŷ match Python (rel 1e-7)", () => {
  const near = (what: string, a: number, b: number, tol = 1e-7) => assert.ok(Math.abs(a - b) <= tol * (1 + Math.abs(b)), `${what}: ts ${a} vs py ${b}`);
  let worst = 0;
  goldenRun((sim, asOf, i) => {
    const f = sim.fvFeatures(asOf);
    assert.ok(f, `features at ${asOf}`);
    near(`mid ${i}`, f!.mid, G.mid[i], 1e-12);
    near(`basis ${i}`, f!.basis!, G.basis[i], 1e-9);
    FV_FEATURES.forEach((n, k) => { near(`${n} row ${i}`, f!.x[k], G.X[i][k]); worst = Math.max(worst, Math.abs(f!.x[k] - G.X[i][k]) / (1 + Math.abs(G.X[i][k]))); });
    for (const h of ["1", "5", "30"]) near(`yhat ${h}s row ${i}`, fvPredict(loadFv(FVJ, h)!, f!.x), G.yhat_bp[h][i], 1e-7);
  });
  console.log(`     worst feature gap ${worst.toExponential(2)} (relative)`);
});

console.log(failed ? `${failed} failed` : "2 passed");
process.exit(failed ? 1 : 0);
