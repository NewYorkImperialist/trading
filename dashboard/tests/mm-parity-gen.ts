// Writes the parity fixture shared with the Rust port (src/mmsim.rs): the TS simulator's numbers at checkpoints on a
// fixed synthetic event stream. Both sides regenerate the same events (DemoFeed + a formula for the 2nd venue), so
// only the expected numbers are stored. Re-run after any change to src/mm-sim.ts, then run `cargo test mmsim`:
//   node --experimental-strip-types tests/mm-parity-gen.ts
import { writeFileSync } from "node:fs";
import { MarketSim, DemoFeed, midOf, MODE_KEYS, loadFv, type ModeState } from "../src/mm-sim.ts";
import FVJ from "../src/fv/fv-btc-v1.json" with { type: "json" };

export const CONFIGS = [
  { name: "lat40ms", latency: 0.04, makerBp: 16, retail: false, refSpreadBp: 3, seed: 5 },
  { name: "lat1ms", latency: 0.001, makerBp: 8, retail: false, refSpreadBp: 3, seed: 5 },
  { name: "lat1us", latency: 1e-6, makerBp: 0, retail: false, refSpreadBp: 3, seed: 5 },
  { name: "venuebest_nonet", latency: 0.04, makerBp: 16, retail: false, refSpreadBp: 0, netting: false, seed: 9 },
  { name: "retail_1us", latency: 1e-6, makerBp: 0, retail: true, refSpreadBp: 3, seed: 5 },
  { name: "retail_40ms_nonet", latency: 0.04, makerBp: 16, retail: true, refSpreadBp: 3, netting: false, seed: 9 },
  { name: "model_retail_1us", latency: 1e-6, makerBp: 0, retail: true, refSpreadBp: 3, seed: 5, fv: true },
  { name: "model_ref3_40ms", latency: 0.04, makerBp: 16, retail: false, refSpreadBp: 3, seed: 5, fv: true },
];
const MINUTES = 30, EVERY = 5;
/** Second-venue quote for a poll at `t` given the Kraken mid: a drifting basis plus a wobble. */
export const venueQuote = (t: number, mid: number) => { const m = mid + 1.5 + 2 * Math.sin(t / 37000); return { t: t - 250, bid: m - 0.05, ask: m + 0.05, qty: 0.01 + 0.05 * Math.abs(Math.sin(t / 7000)), buy: Math.sin(t / 11000) > 0 }; };

const pick = (s: ModeState) => ({
  cash: s.cash, inv: s.inv, pnl: s.pnl, fills: s.fills, wins: s.wins, resolved: s.resolved, spread: s.spread, adverse: s.adverse,
  fees: s.fees, notional: s.notional, mk: [...s.mk], mkN: [...s.mkN], cit: s.cit ? { ...s.cit } : null, // copies: the sim mutates these in place
});

const out: any = { minutes: MINUTES, every: EVERY, demo: { seed: 21, start: 0 }, configs: [] as any[] };
let events = { trades: 0, sumT: 0, sumPx: 0, sumQty: 0, books: 0, sumBid: 0 };
for (const [ci, cfg] of CONFIGS.entries()) {
  const { name, fv, ...c } = cfg as typeof cfg & { fv?: boolean };
  const sim = new MarketSim({ ...c, fv: fv ? loadFv(FVJ, "5") : null }), d = new DemoFeed(21, 0), checkpoints: any[] = [];
  for (let t = 1000; t <= MINUTES * 60000; t += 1000) {
    const p = d.poll(t), mid = midOf(p.book)!, v = venueQuote(t, mid);
    sim.feedVenue(v.t, v.bid, v.ask, v.qty, v.buy);
    sim.feed(p.book, p.trades);
    if (ci === 0) {
      events.books++; events.sumBid += p.book.bids[0][0] + p.book.bids[24][1];
      for (const x of p.trades) { events.trades++; events.sumT += x.t; events.sumPx += x.px; events.sumQty += x.qty; }
    }
    if (t % (EVERY * 60000) === 0) checkpoints.push({ t, citClock: sim.citClock, modes: Object.fromEntries(MODE_KEYS.map(k => [k, pick(sim.modes[k])])) });
  }
  out.configs.push({ ...cfg, checkpoints });
}
out.events = events;
const path = new URL("../../tests/fixtures/mm_sim_parity.json", import.meta.url);
writeFileSync(path, JSON.stringify(out));
const last = out.configs.map((c: any) => `${c.name}: ` + MODE_KEYS.map(k => `${k} ${c.checkpoints.at(-1).modes[k].pnl.toFixed(4)}`).join(" "));
console.log(`wrote ${path.pathname}\n${events.trades} trades\n${last.join("\n")}`);
