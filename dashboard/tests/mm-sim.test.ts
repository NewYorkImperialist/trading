// Unit tests for src/mm-sim.ts. Run: node --experimental-strip-types tests/mm-sim.test.ts
import assert from "node:assert/strict";
import { MarketSim, OrderFlow, DemoFeed, parseBook, latencyAt, citFeatures, refQuotes, appQuotes, DEFAULTS, BROKERS, type Book, type Trade, type Order } from "../src/mm-sim.ts";

const book = (t: number, bid: number, ask: number, bidSz = 1, askSz = 1): Book =>
  ({ t, bids: [[bid, bidSz], [bid - .1, 1], [bid - .2, 1]], asks: [[ask, askSz], [ask + .1, 1], [ask + .2, 1]] });
let seq = 0;
const tr = (t: number, side: "buy" | "sell", px: number, qty: number): Trade => ({ seq: ++seq, t, px, qty, side });
const close = (a: number, b: number, e = 1e-9) => assert.ok(Math.abs(a - b) < e, `${a} ≈ ${b}`);
const tests: [string, () => void][] = [];
const test = (name: string, f: () => void) => tests.push([name, f]);

test("fantasy fills are capped at our size and at the trade's size", () => {
  const s = new MarketSim({ lot: .05, retailRate: 1e-9 });
  s.feed(book(0, 100, 100.2), []);
  s.feed(null, [tr(10, "buy", 100.2, .01)]);
  s.feed(null, [tr(20, "buy", 100.2, 1)]);
  const f = s.modes.fan;
  assert.equal(f.fills, 2);
  close(f.feed[1].qty, .01); close(f.feed[0].qty, .05);
  assert.equal(f.feed[0].side, "SELL"); close(f.feed[0].px, 100.2);
  assert.equal(f.inv, 0);
  close(f.spread, .1 * .01 + .1 * .05, 1e-9);
  assert.ok(f.pnl > f.spread, "rebate adds to the spread");
});

test("citadel order flow: times, sizes and accounts never depend on prices", () => {
  const run = (drift: number) => {
    const s = new MarketSim({ seed: 3 }); s.log = [];
    for (let t = 0; t <= 60000; t += 1000) s.feed(book(t, 100 + drift * t / 1000, 100.2 + drift * t / 1000), []);
    return s.log.map(o => [o.t, o.qty, o.acct, o.broker]);
  };
  const up = run(+.5), down = run(-.5);
  assert.ok(up.length > 60, `expected ~150 orders, got ${up.length}`);
  assert.deepEqual(up, down);
  const f = () => new OrderFlow(DEFAULTS, 9).between(0, 20000, () => 0, () => null);
  assert.deepEqual(f(), f());
});

// A long demo run: 40 minutes of the synthetic feed, with CITADEL's orders logged.
const demoRun = (cfg: Partial<typeof DEFAULTS> = {}, minutes = 40) => {
  seq = 0;
  const s = new MarketSim({ seed: 5, ...cfg }); s.log = [];
  const d = new DemoFeed(21, 0);
  for (let t = 1000; t <= minutes * 60000; t += 1000) { const p = d.poll(t); s.feed(p.book, p.trades); }
  return s;
};
const base = demoRun({ retail: false, refSpreadBp: 0 });

test("informed orders lean the right way on the NEXT move; retail orders don't", () => {
  const agree = (xs: { side: string; future: number | null }[]) => { const v = xs.filter(o => o.future); return v.filter(o => (o.future! > 0) === (o.side === "buy")).length / v.length; };
  const inf = base.log!.filter(o => o.informed), ret = base.log!.filter(o => !o.informed);
  assert.ok(inf.length > 100, `informed orders: ${inf.length}`);
  const share = inf.length / base.log!.length;
  assert.ok(share > .04 && share < .1, `informed share ${share}`);
  assert.ok(agree(inf) > .75, `informed agree ${agree(inf)}`);
  assert.ok(Math.abs(agree(ret) - .5) < .08, `retail agree ${agree(ret)}`);
});

test("decisions only use the past: the same features with the future cut off", () => {
  // Feed a second simulator only up to asOf; features computed at asOf must be identical.
  seq = 0;
  const full = new MarketSim({ seed: 5 }), cut = new MarketSim({ seed: 5 }), d1 = new DemoFeed(21, 0), d2 = new DemoFeed(21, 0), asOf = 300000;
  for (let t = 1000; t <= 600000; t += 1000) { const p = d1.poll(t); full.feed(p.book, p.trades); }
  seq = 0;
  for (let t = 1000; t <= asOf; t += 1000) { const p = d2.poll(t); cut.feed(p.book, p.trades); }
  const o: Order = { t: asOf, side: "buy", qty: .03, broker: 2, acct: 20001, sharp: true, informed: true };
  const a = citFeatures(o, full.pastView(asOf), DEFAULTS, new Map(), BROKERS.map(() => ({ n: 0, bad: 0 })), 1);
  const b = citFeatures(o, cut.pastView(asOf), DEFAULTS, new Map(), BROKERS.map(() => ({ n: 0, bad: 0 })), 1);
  assert.ok(a && b); assert.deepEqual(a, b);
});

test("the toxicity model routes away more informed orders than retail ones", () => {
  // On the stock-like reference: at the venue's own best there's almost no spread to earn, so nearly everything routes.
  const run = demoRun({ retail: false }), st = run.modes.cit.cit!;
  const inf = run.log!.filter(o => o.informed), ret = run.log!.filter(o => !o.informed);
  const routedInf = inf.filter(o => !o.internal).length / inf.length, routedRet = ret.filter(o => !o.internal).length / ret.length;
  assert.ok(routedInf > routedRet + .1, `routed informed ${routedInf} vs retail ${routedRet}`);
  assert.equal(st.sharpCaught + st.sharpSlipped, inf.length);
  assert.equal(st.routed, st.sharpCaught + st.retailRouted);
});

test("netting buyers against sellers needs far less hedging than hedging every order", () => {
  const net = base.modes.cit.cit!, each = demoRun({ retail: false, refSpreadBp: 0, netting: false }).modes.cit.cit!;
  assert.ok(net.hedgeVol < each.hedgeVol * .5, `hedged ${net.hedgeVol} BTC with netting vs ${each.hedgeVol} without`);
  assert.ok(net.netted > 0);
});

test("customers never get a worse price than the reference best, and the P&L sums reconcile", () => {
  for (const cfg of [{ retail: false, refSpreadBp: 0 }, { retail: false, refSpreadBp: 3 }]) {
    const s = cfg.refSpreadBp ? demoRun(cfg, 15) : base, c = s.modes.cit, st = c.cit!;
    assert.ok(st.given >= -1e-9, "price improvement is never negative");
    close(st.gross, st.kept + st.given, 1e-6);
    const mid = s.markMid("cit")!;
    close(c.cash + c.inv * mid, st.kept - st.pfof - st.hedgeCost + st.mtm, 1e-6);
    close(c.pnl, c.cash + c.inv * mid, 1e-6);
    for (const f of c.feed.filter(f => f.tag === "RETAIL" || f.tag === "SHARP")) assert.ok(f.vsMidBp <= cfg.refSpreadBp / 2 + 1e-6 || cfg.refSpreadBp === 0);
  }
  // Price check on its own: buy at or below the reference ask, sell at or above the reference bid.
  const ref = refQuotes(100, 100.1, { ...DEFAULTS, refSpreadBp: 3 });
  assert.ok(ref.ask >= 100.1 && ref.bid <= 100);
});

test("retail apps: customers pay the app's quote, the app gets custBp − mmBp on our fills only, we net ≈ mmBp", () => {
  const s = demoRun({}, 20), c = s.modes.cit, st = c.cit!;
  assert.ok(st.internal > 100, `internalized ${st.internal}`);
  assert.equal(st.given, 0, "apps fill at their bid/ask: no price improvement");
  // Each fill sits exactly custBp from the mid (for its broker).
  for (const f of c.feed.filter(f => f.tag === "RETAIL" || f.tag === "SHARP")) {
    const b = BROKERS.find(b => f.note.startsWith(b.name))!;
    close(f.vsMidBp, b.custBp, 1e-6);
  }
  const bp = (st.kept - st.pfof) / c.notional * 1e4; // what we keep vs mid before hedging and markouts
  assert.ok(bp > 0.9 && bp < 2.1, `net keep ${bp} bp should be between the brokers' mmBp (1–2)`);
  close(st.gross, st.kept + st.given, 1e-6);
  const mid = s.markMid("cit")!;
  close(c.cash + c.inv * mid, st.kept - st.pfof - st.hedgeCost + st.mtm, 1e-6);
  const q = appQuotes(100, 100.1, 96);
  close(q.ask, 100.05 * 1.0096, 1e-9); close(q.bid, 100.05 * (1 - 0.0096), 1e-9);
});

test("payment for order flow is paid on every order received, per broker", () => {
  const st = base.modes.cit.cit!;
  assert.ok(st.pfof > 0 && st.orders === base.log!.length);
});

test("realistic waits behind the queue shown at its price before it fills", () => {
  const s = new MarketSim({ lot: .05, latency: 1e-6, retailRate: 1e-9 });
  s.feed(book(0, 100, 100.2, 2), []);
  const q = s.modes.real.quote!;
  close(q.bid!, 100); close(q.qBid, 2);
  s.feed(null, [tr(100, "sell", 100, 1.5)]);
  assert.equal(s.modes.real.fills, 0, "1.5 of the 2 ahead of us traded: no fill yet");
  close(q.qBid, .5);
  s.feed(null, [tr(200, "sell", 100, .52)]);
  assert.equal(s.modes.real.fills, 1);
  close(s.modes.real.feed[0].qty, .02);
  assert.equal(s.modes.real.feed[0].note, "queue filled");
});

test("a slow market maker gets picked off when the price moves before it can re-quote", () => {
  // The market drops by a dollar through quote updates alone; 50 ms later a seller trades at the new bid.
  const run = (lat: number) => {
    seq = 0;
    const s = new MarketSim({ lot: .05, latency: lat, retailRate: 1e-9, makerBp: 0 });
    s.feed(book(0, 100, 100.2), []);
    s.feed(book(1000, 99, 99.2), []);
    s.feed(book(2000, 99, 99.2), [tr(1050, "sell", 99, .5)]);
    return s.modes.real;
  };
  const slow = run(.1), fast = run(1e-6);
  assert.equal(slow.fills, 1, "slow still shows a 100 bid and gets hit far above the market");
  assert.match(slow.feed[0].note, /picked off/);
  close(slow.feed[0].px, 100);
  assert.ok(slow.adverse < -.04, `slow lost ${slow.adverse}`);
  assert.equal(fast.fills, 0, "fast moved its bid to 99 and waits behind the size there");
  assert.ok(slow.pnl < fast.pnl);
});

test("after a fill we can't re-post until we've heard about it", () => {
  seq = 0;
  const s = new MarketSim({ lot: .05, latency: .1, retailRate: 1e-9, makerBp: 0 });
  s.feed(book(0, 100, 100.2, .01), []);
  s.feed(null, [tr(1000, "sell", 99.5, .5), tr(1020, "sell", 99.4, .5), tr(1040, "sell", 99.3, .5)]);
  assert.equal(s.modes.real.fills, 1, "one sweep, then silence until 1100 ms (we hear of the fill) plus the burst guard");
  s.feed(null, [tr(1250, "sell", 99.2, .5)]);
  assert.equal(s.modes.real.fills, 2, "re-posted once the burst looked over (at 99.3, as of 1150 ms) and swept again");
  close(s.modes.real.feed[0].px, 99.3);
});

test("demo feed and parser produce well-formed data", () => {
  const d = new DemoFeed(1, 0), p = d.poll(5000);
  assert.ok(p.trades.length > 0 && p.book.bids[0][0] < p.book.asks[0][0]);
  const j = parseBook({ t: "2026-10-12T20:00:00Z", bids: [["100.1", "0.5"]], asks: [[100.2, 1]], trades: [{ seq: 4, t: "2026-10-12T20:00:00.250Z", px: "100.2", qty: "0.01", side: "buy" }], seq: 4, live: true });
  assert.equal(j.book!.bids[0][0], 100.1); assert.equal(j.trades[0].t, Date.parse("2026-10-12T20:00:00.250Z")); assert.equal(j.live, true);
  close(latencyAt(0), .1); close(latencyAt(5), 1e-6); close(latencyAt(1), .01);
});

let failed = 0;
for (const [name, f] of tests) { try { f(); console.log("ok  ", name); } catch (e) { failed++; console.log("FAIL", name, "\n   ", (e as Error).message); } }
console.log(failed ? `${failed} failed` : `${tests.length} passed`);
process.exit(failed ? 1 : 0);
