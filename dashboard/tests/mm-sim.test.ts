// Unit tests for src/mm-sim.ts. Run: node --experimental-strip-types tests/mm-sim.test.ts
import assert from "node:assert/strict";
import { MarketSim, RetailFlow, DemoFeed, parseBook, latencyAt, type Book, type Trade } from "../src/mm-sim.ts";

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

test("citadel retail flow doesn't depend on prices (same seed → same orders on different markets)", () => {
  const run = (drift: number) => {
    const s = new MarketSim({ seed: 3, hedgeAt: 1e9 });
    for (let t = 0; t <= 30000; t += 1000) s.feed(book(t, 100 + drift * t / 1000, 100.2 + drift * t / 1000), []);
    return s.modes.cit.feed.filter(f => f.note === "retail order").map(f => [f.t, f.side, f.qty]);
  };
  const up = run(+.5), down = run(-.5);
  assert.ok(up.length > 30, `expected ~90 orders, got ${up.length}`);
  assert.deepEqual(up, down);
  const a = new RetailFlow({ retailRate: 3, retailMedian: .01, retailSigma: 1 }, 9).between(0, 10000);
  const b = new RetailFlow({ retailRate: 3, retailMedian: .01, retailSigma: 1 }, 9).between(0, 10000);
  assert.deepEqual(a, b);
  const buys = a.filter(o => o.side === "buy").length;
  assert.ok(buys > 0 && buys < a.length);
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
  assert.equal(s.modes.real.feed[0].note, "our turn in line");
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
