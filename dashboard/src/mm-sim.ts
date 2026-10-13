// Market-making simulator for the MARKET MAKING screen. Plain TS, no DOM: it runs in the browser on the real
// Kraken book/trade feed (/api/mm/book) or on the synthetic demo feed below. Three simulated market makers:
//   FANTASY       first in line at the best prices, filled by every trade on its side, never picked off.
//   CITADEL-STYLE fills a stream of made-up retail orders (uninformed: they never see future prices) at the
//                 exchange's best price, keeps the gap, and hedges leftover inventory on the real book.
//   REALISTIC     quotes on the real book from a delayed view (our speed), waits behind the size already
//                 shown at its price, and gets swept when the price moves through a quote it hasn't moved yet.
// Nothing here places orders. Everything is simulated.

export type Level = [number, number];
export type Book = { t: number; bids: Level[]; asks: Level[] };
export type Trade = { seq: number; t: number; px: number; qty: number; side: "buy" | "sell" }; // side = aggressor
export type ModeKey = "fan" | "cit" | "real";
export type Fill = { t: number; side: "BUY" | "SELL"; px: number; qty: number; note: string; edge: number };
export type Quote = { bid: number | null; ask: number | null; qBid: number; qAsk: number; remBid: number; remAsk: number; bidFree: number; askFree: number }; // *Free: when we learn of a fill and may re-post
export type ModeState = {
  cash: number; inv: number; pnl: number; fills: number; wins: number;
  spread: number; adverse: number; fees: number; // fees: rebates (+), fees and hedging costs (−)
  fillTimes: number[]; hist: { t: number; v: number }[]; feed: Fill[]; start: number | null;
  quote?: Quote; // REALISTIC only
};

export type Config = {
  lot: number;            // BTC per quote (FANTASY and REALISTIC)
  rebateBp: number;       // FANTASY maker rebate, basis points of notional
  retailRate: number;     // CITADEL retail orders per second (Poisson)
  retailMedian: number;   // median retail order size, BTC (lognormal)
  retailSigma: number;    // lognormal sigma of retail sizes
  retailMarkupBp: number; // retail price vs the exchange's best price (like an app's quoted price); 0 = pure NBBO
  improve: number;        // share of our edge handed back as price improvement (0..1)
  hedgeAt: number;        // CITADEL hedges when |inventory| exceeds this, BTC
  takerBp: number;        // fee when crossing the spread to hedge
  makerBp: number;        // REALISTIC maker fee (Kraken retail tier: 16bp)
  invLimit: number;       // REALISTIC inventory limit, BTC (quotes skew away as it fills up)
  volBpSqrtS: number;     // price noise per sqrt(second), bp: slippage while a slow hedge is in flight
  latency: number;        // our speed, seconds (REALISTIC quotes act on the market as of t − latency)
  guardMs: number;        // REALISTIC pulls the side being run over for this long after a price-moving trade
  tick: number;
  seed: number;
};

export const DEFAULTS: Config = {
  lot: 0.05, rebateBp: 0.2, retailRate: 3, retailMedian: 0.01, retailSigma: 1, retailMarkupBp: 3, improve: 0.1,
  hedgeAt: 0.5, takerBp: 2.5, makerBp: 16, invLimit: 0.25, volBpSqrtS: 0.85, latency: 0.05, guardMs: 60, tick: 0.1, seed: 7,
};

export const MODE_KEYS: ModeKey[] = ["fan", "cit", "real"];
const FEED_MAX = 60, HIST_MAX = 3600;

/** Small deterministic generator (mulberry32) so runs and tests are reproducible. */
export function rng(seed: number) {
  let a = seed >>> 0;
  return () => { a = (a + 0x6d2b79f5) >>> 0; let t = a; t = Math.imul(t ^ (t >>> 15), t | 1); t ^= t + Math.imul(t ^ (t >>> 7), t | 61); return ((t ^ (t >>> 14)) >>> 0) / 4294967296; };
}
const normal = (r: () => number) => { let u = 0; while (!u) u = r(); return Math.sqrt(-2 * Math.log(u)) * Math.cos(2 * Math.PI * r()); };

export const best = (b: Book | null) => b && b.bids.length && b.asks.length ? { bid: b.bids[0][0], ask: b.asks[0][0], bidSz: b.bids[0][1], askSz: b.asks[0][1] } : null;
export const midOf = (b: Book | null) => { const x = best(b); return x ? (x.bid + x.ask) / 2 : null; };
const same = (a: number, b: number, tick: number) => Math.abs(a - b) < tick * 1e-3;
const sizeAt = (levels: Level[], px: number, tick: number) => levels.find(l => same(l[0], px, tick))?.[1] ?? 0;

/**
 * Retail order stream for CITADEL-STYLE: arrival times and sizes come only from the seeded generator, never from
 * prices, so the flow can't know where the market goes next (that's what "uninformed" means).
 */
export class RetailFlow {
  private r: () => number; private next: number | null = null; private cfg: Pick<Config, "retailRate" | "retailMedian" | "retailSigma">;
  constructor(cfg: Pick<Config, "retailRate" | "retailMedian" | "retailSigma">, seed: number) { this.cfg = cfg; this.r = rng(seed); }
  /** Orders arriving in (from, to], in time order. */
  between(from: number, to: number) {
    const out: { t: number; side: "buy" | "sell"; qty: number }[] = [];
    if (this.next == null) this.next = from + this.gap();
    while (this.next <= to) {
      const side = this.r() < .5 ? "buy" : "sell", qty = this.cfg.retailMedian * Math.exp(this.cfg.retailSigma * normal(this.r));
      out.push({ t: this.next, side, qty: +qty.toFixed(6) });
      this.next += this.gap();
    }
    return out;
  }
  private gap() { return -Math.log(1 - this.r()) / this.cfg.retailRate * 1000; }
}

const noQuote = (): Quote => ({ bid: null, ask: null, qBid: 0, qAsk: 0, remBid: 0, remAsk: 0, bidFree: -Infinity, askFree: -Infinity });
const fresh = (): ModeState => ({ cash: 0, inv: 0, pnl: 0, fills: 0, wins: 0, spread: 0, adverse: 0, fees: 0, fillTimes: [], hist: [], feed: [], start: null });

export class MarketSim {
  cfg: Config;
  modes: Record<ModeKey, ModeState>;
  book: Book | null = null;          // the market right now (latest snapshot, updated by trades since)
  private books: Book[] = [];        // recent snapshots, for the delayed view
  private trades: Trade[] = [];      // recent trades, for the delayed view
  private lastSeq = -1;
  private clock: number | null = null;
  private flow: RetailFlow;

  constructor(cfg: Partial<Config> = {}) {
    this.cfg = { ...DEFAULTS, ...cfg };
    this.modes = { fan: fresh(), cit: fresh(), real: fresh() };
    this.modes.real.quote = noQuote();
    this.flow = new RetailFlow(this.cfg, this.cfg.seed);
  }

  reset(keys: ModeKey[] = MODE_KEYS) {
    for (const k of keys) { this.modes[k] = fresh(); if (k === "real") this.modes.real.quote = noQuote(); }
    if (keys.includes("cit")) this.flow = new RetailFlow(this.cfg, this.cfg.seed);
  }

  setLatency(s: number) { if (s !== this.cfg.latency) { this.cfg.latency = s; this.reset(["real"]); } }

  /**
   * Feed one poll's worth of data: new trades (any order, duplicates ignored by seq) and the latest snapshot.
   * Events are processed in time order; retail orders arriving between them are filled on the market as it was
   * at that moment.
   */
  feed(book: Book | null, trades: Trade[]) {
    const incoming = trades.filter(t => t.seq > this.lastSeq).sort((a, b) => a.t - b.t || a.seq - b.seq);
    for (const tr of incoming) { this.until(tr.t); this.onTrade(tr); this.lastSeq = Math.max(this.lastSeq, tr.seq); }
    if (book && book.bids.length && book.asks.length) {
      this.until(Math.max(book.t, this.clock ?? book.t));
      const copy = (): Book => ({ t: book.t, bids: book.bids.map(l => [l[0], l[1]]), asks: book.asks.map(l => [l[0], l[1]]) });
      this.book = copy(); // the live book, moved by trades until the next snapshot
      this.books.push(copy()); if (this.books.length > 30) this.books.shift(); // snapshots as they were, for the delayed view
      this.requote(this.clock ?? book.t);
    }
    this.mark();
  }

  /** The cursor seq was reset (server restart): accept lower sequence numbers again. */
  resync() { this.lastSeq = -1; }

  // Advance the clock to t: fill retail orders that arrived since, then let REALISTIC re-quote.
  private until(t: number) {
    if (this.clock == null) { this.clock = t; return; }
    if (t <= this.clock) return;
    if (this.book) for (const o of this.flow.between(this.clock, t)) this.retail(o);
    this.clock = t;
    this.requote(t);
  }

  /** The market as someone `lag` seconds behind would see it at time t: last snapshot then, moved by trades then. */
  view(t: number, lag: number): (Book & { moved: { sell: number; buy: number } }) | null {
    const at = t - lag * 1000;
    let snap: Book | null = null;
    for (let i = this.books.length - 1; i >= 0; i--) if (this.books[i].t <= at) { snap = this.books[i]; break; }
    if (!snap) snap = this.books[0] ?? null;
    if (!snap) return null;
    let bid = snap.bids[0][0], ask = snap.asks[0][0];
    const moved = { sell: -Infinity, buy: -Infinity }; // last time sellers / buyers pushed the price through the best
    for (const tr of this.trades) {
      if (tr.t <= snap.t || tr.t > at) continue;
      if (tr.side === "sell" && tr.px < bid) { bid = tr.px; moved.sell = tr.t; if (ask <= bid) ask = bid + this.cfg.tick; }
      if (tr.side === "buy" && tr.px > ask) { ask = tr.px; moved.buy = tr.t; if (bid >= ask) bid = ask - this.cfg.tick; }
    }
    return { t: at, moved, bids: [[bid, bid === snap.bids[0][0] ? snap.bids[0][1] : 0], ...snap.bids.filter(l => l[0] < bid)],
      asks: [[ask, ask === snap.asks[0][0] ? snap.asks[0][1] : 0], ...snap.asks.filter(l => l[0] > ask)] };
  }

  private onTrade(tr: Trade) {
    const b = best(this.book);
    this.trades.push(tr); if (this.trades.length > 2000) this.trades.splice(0, 500);
    if (!b || !this.book) return;
    const c = this.cfg, f = this.modes.fan;
    // FANTASY: first in line at the touch; the whole trade (up to our size) is ours, at our quote, plus a rebate.
    {
      const q = Math.min(c.lot, tr.qty), px = tr.side === "buy" ? b.ask : b.bid, mid = (b.bid + b.ask) / 2;
      const rebate = c.rebateBp / 1e4 * px * q;
      this.fill(f, "fan", tr.t, tr.side === "buy" ? "SELL" : "BUY", px, q, mid, "first in line", rebate);
      f.cash += f.inv * mid; f.inv = 0; // flattened at mid instantly
    }
    this.moveBook(tr);
    this.realisticTrade(tr);
  }

  // A trade moves the market: through the best price it takes those levels out; at the best price it eats size.
  private moveBook(tr: Trade) {
    const bk = this.book!, eps = this.cfg.tick * 1e-3, tk = this.cfg.tick;
    if (tr.side === "sell") {
      bk.bids = bk.bids.filter(l => l[0] <= tr.px + eps);
      if (!bk.bids.length || bk.bids[0][0] < tr.px - eps) bk.bids.unshift([tr.px, 0]); else bk.bids[0] = [bk.bids[0][0], Math.max(0, bk.bids[0][1] - tr.qty)];
      if (bk.asks.length && bk.asks[0][0] <= bk.bids[0][0] + eps) bk.asks = bk.asks.filter(l => l[0] > bk.bids[0][0] + eps);
      if (!bk.asks.length) bk.asks = [[bk.bids[0][0] + tk, 0]];
    } else {
      bk.asks = bk.asks.filter(l => l[0] >= tr.px - eps);
      if (!bk.asks.length || bk.asks[0][0] > tr.px + eps) bk.asks.unshift([tr.px, 0]); else bk.asks[0] = [bk.asks[0][0], Math.max(0, bk.asks[0][1] - tr.qty)];
      if (bk.bids.length && bk.bids[0][0] >= bk.asks[0][0] - eps) bk.bids = bk.bids.filter(l => l[0] < bk.asks[0][0] - eps);
      if (!bk.bids.length) bk.bids = [[bk.asks[0][0] - tk, 0]];
    }
  }

  // REALISTIC: a trade at our price eats the queue ahead of us first. A trade at a worse price means every order at
  // ours was already filled, ours included: we were swept (picked off) because our quote was stale.
  private realisticTrade(tr: Trade) {
    const q = this.modes.real.quote!, c = this.cfg, mid = midOf(this.book)!, eps = c.tick * 1e-3;
    if (tr.side === "sell" && q.bid != null) {
      let n = 0;
      if (tr.px < q.bid - eps) n = Math.min(q.remBid, tr.qty);
      else if (tr.px <= q.bid + eps) { n = Math.min(q.remBid, Math.max(0, tr.qty - q.qBid)); q.qBid = Math.max(0, q.qBid - tr.qty); }
      if (n > 0) {
        this.realFill("BUY", q.bid, n, tr.t, mid, tr.px < q.bid - eps ? "picked off: price ran through our quote" : "our turn in line");
        q.remBid -= n; if (q.remBid <= 1e-12) { q.bid = null; q.bidFree = tr.t + c.latency * 1000; }
      }
    }
    if (tr.side === "buy" && q.ask != null) {
      let n = 0;
      if (tr.px > q.ask + eps) n = Math.min(q.remAsk, tr.qty);
      else if (tr.px >= q.ask - eps) { n = Math.min(q.remAsk, Math.max(0, tr.qty - q.qAsk)); q.qAsk = Math.max(0, q.qAsk - tr.qty); }
      if (n > 0) {
        this.realFill("SELL", q.ask, n, tr.t, mid, tr.px > q.ask + eps ? "picked off: price ran through our quote" : "our turn in line");
        q.remAsk -= n; if (q.remAsk <= 1e-12) { q.ask = null; q.askFree = tr.t + c.latency * 1000; }
      }
    }
  }
  private realFill(side: "BUY" | "SELL", px: number, n: number, t: number, mid: number, note: string) {
    this.fill(this.modes.real, "real", t, side, px, n, mid, note, -this.cfg.makerBp / 1e4 * px * n);
  }

  // REALISTIC re-quotes from its delayed view: best bid/ask, skewed away from the side it already holds too much of.
  private requote(t: number) {
    const view = this.view(t, this.cfg.latency), r = this.modes.real, q = r.quote!, c = this.cfg;
    const b = best(view); if (!b || !view) return;
    const v = { ...view, at: t - c.latency * 1000 };
    const skewB = Math.floor(Math.max(0, r.inv) / c.invLimit * 3), skewA = Math.floor(Math.max(0, -r.inv) / c.invLimit * 3);
    // Same rule at every speed: pull the side that's being run over until the burst has been quiet for a moment.
    // Only a fast quoter sees the burst in time for this to help.
    const hitBid = v.at - v.moved.sell < c.guardMs, hitAsk = v.at - v.moved.buy < c.guardMs;
    const bid = r.inv >= c.invLimit || hitBid ? null : +(b.bid - skewB * c.tick).toFixed(8), ask = -r.inv >= c.invLimit || hitAsk ? null : +(b.ask + skewA * c.tick).toFixed(8);
    // Joining a price puts us behind everything already shown there (as we saw it).
    // We only hear about a fill `latency` later, so a filled side can't be re-posted before then.
    if (bid == null) q.bid = null; else if (t < q.bidFree) { /* waiting to hear about the fill */ } else if (q.bid == null || !same(bid, q.bid, c.tick)) { q.bid = bid; q.qBid = sizeAt(v.bids, bid, c.tick); q.remBid = c.lot; }
    if (ask == null) q.ask = null; else if (t < q.askFree) { /* waiting */ } else if (q.ask == null || !same(ask, q.ask, c.tick)) { q.ask = ask; q.qAsk = sizeAt(v.asks, ask, c.tick); q.remAsk = c.lot; }
  }

  // CITADEL-STYLE: fill one retail order at the exchange's best price (plus the app's markup, minus improvement).
  private retail(o: { t: number; side: "buy" | "sell"; qty: number }) {
    const b = best(this.book); if (!b) return;
    const c = this.cfg, s = this.modes.cit, mid = (b.bid + b.ask) / 2;
    const base = o.side === "buy" ? b.ask + mid * c.retailMarkupBp / 1e4 : b.bid - mid * c.retailMarkupBp / 1e4;
    const px = base - c.improve * (base - mid);
    this.fill(s, "cit", o.t, o.side === "buy" ? "SELL" : "BUY", px, o.qty, mid, "retail order", 0);
    if (Math.abs(s.inv) > c.hedgeAt) {
      // Hedge on the exchange: cross the spread, pay the taker fee, and slip a little while a slow order travels.
      const q = Math.abs(s.inv), sell = s.inv > 0, slip = mid * c.volBpSqrtS / 1e4 * Math.sqrt(c.latency);
      const hpx = sell ? b.bid - slip : b.ask + slip, fee = c.takerBp / 1e4 * hpx * q;
      s.cash += sell ? hpx * q : -hpx * q; s.cash -= fee; s.inv = 0;
      const cost = (sell ? mid - hpx : hpx - mid) * q + fee;
      s.fees -= cost; s.fills++; s.fillTimes.push(o.t);
      this.push(s, { t: o.t, side: sell ? "SELL" : "BUY", px: hpx, qty: q, note: "hedge on exchange", edge: -cost });
    }
  }

  private fill(s: ModeState, _k: ModeKey, t: number, side: "BUY" | "SELL", px: number, qty: number, mid: number, note: string, fee: number) {
    if (!(qty > 0)) return;
    s.cash += side === "BUY" ? -px * qty : px * qty; s.inv += side === "BUY" ? qty : -qty; s.cash += fee;
    const edge = (side === "BUY" ? mid - px : px - mid) * qty;
    if (edge >= 0) s.spread += edge; else s.adverse += edge;
    s.fees += fee; s.fills++; s.fillTimes.push(t);
    if (edge + fee > 0) s.wins++;
    if (s.start == null) s.start = t;
    this.push(s, { t, side, px, qty, note, edge: edge + fee });
  }
  private push(s: ModeState, f: Fill) { s.feed.unshift(f); if (s.feed.length > FEED_MAX) s.feed.pop(); }

  // Mark every inventory at the current mid and record a P&L point.
  private mark() {
    const mid = midOf(this.book), t = this.clock;
    if (mid == null || t == null) return;
    for (const k of MODE_KEYS) {
      const s = this.modes[k];
      s.pnl = s.cash + s.inv * mid;
      if (s.start == null) s.start = t;
      s.hist.push({ t, v: s.pnl }); if (s.hist.length > HIST_MAX) s.hist.shift();
      const cut = t - 10000; while (s.fillTimes.length && s.fillTimes[0] < cut) s.fillTimes.shift();
    }
  }

  /** Fills per second over the last 10 seconds of data. */
  fps(k: ModeKey) { return this.modes[k].fillTimes.length / 10; }
  /** P&L pace per hour since the mode started. */
  pace(k: ModeKey) { const s = this.modes[k], h = (this.clock ?? 0) - (s.start ?? this.clock ?? 0); return h > 5000 ? s.pnl / (h / 36e5) : 0; }
}

/**
 * Demo feed shaped like the real one, for when /api/mm/book isn't deployed: a random-walk BTC book with a few
 * trades a second and occasional jumps (the moves that pick off slow quotes).
 */
export class DemoFeed {
  // Prices live on an integer tick grid (best bid = m ticks, best ask = m + 1) so levels never collide.
  private r: () => number; private m: number; private seq = 0; private t: number; private tick: number;
  constructor(seed = 11, start = Date.now(), tick = 0.1) { this.r = rng(seed); this.t = start; this.tick = tick; this.m = Math.round(81365.4 / tick); }
  /** Advance to `now` and return one poll: the book at `now` and the trades since the last call. */
  poll(now: number): { book: Book; trades: Trade[] } {
    const trades: Trade[] = [], step = 100, tk = this.tick, px = (n: number) => +(n * tk).toFixed(2);
    for (let t = this.t + step; t <= now; t += step) {
      if (this.r() < .02) {
        // A burst: one side keeps hitting for a few dozen milliseconds and walks the price (where slow quotes die).
        const dir = this.r() < .5 ? -1 : 1, n = 3 + Math.floor(this.r() * 5);
        for (let i = 0, at = t; i < n; i++, at += 4 + Math.floor(this.r() * 18)) {
          this.m += dir * (1 + Math.floor(this.r() * 2));
          trades.push({ seq: ++this.seq, t: at, px: px(dir > 0 ? this.m + 1 : this.m), qty: +(0.01 + this.r() * .12).toFixed(5), side: dir > 0 ? "buy" : "sell" });
        }
      } else {
        this.m += Math.round(normal(this.r) * .35);
        const n = this.r() < .4 ? 1 + Math.floor(this.r() * 2) : 0;
        for (let i = 0; i < n; i++) {
          const side = this.r() < .5 ? "buy" : "sell";
          trades.push({ seq: ++this.seq, t: t + Math.floor(this.r() * step), px: px(side === "buy" ? this.m + 1 : this.m), qty: +(0.0005 + this.r() * this.r() * .08).toFixed(5), side });
        }
      }
      this.t = t;
    }
    const lv = (i: number, s: number) => +(0.02 + Math.abs(Math.sin(this.m * .037 + i * 1.7 + s)) * 1.4 + i * .08).toFixed(4);
    const bids: Level[] = [], asks: Level[] = [];
    for (let i = 0; i < 25; i++) { bids.push([px(this.m - i), lv(i, 0)]); asks.push([px(this.m + 1 + i), lv(i, 9)]); }
    return { book: { t: now, bids, asks }, trades };
  }
}

/** Parse /api/mm/book (numbers may arrive as strings; times as ISO strings or ms). */
export function parseBook(j: any): { book: Book | null; trades: Trade[]; seq: number; live: boolean } {
  const ms = (x: any) => typeof x === "number" ? x : Date.parse(x);
  const lv = (a: any[]): Level[] => (a || []).map(l => [+l[0], +l[1]] as Level).filter(l => isFinite(l[0]) && isFinite(l[1]));
  const bids = lv(j?.bids), asks = lv(j?.asks), t = j?.t ? ms(j.t) : Date.now();
  const trades: Trade[] = (j?.trades || []).map((x: any) => ({ seq: +x.seq, t: ms(x.t), px: +x.px, qty: +x.qty, side: x.side === "sell" ? "sell" : "buy" }))
    .filter((x: Trade) => isFinite(x.t) && isFinite(x.px) && x.qty > 0);
  return { book: bids.length && asks.length ? { t, bids, asks } : null, trades, seq: +j?.seq || 0, live: !!j?.live };
}

// Latency slider: 0..5 on a log scale from 100 ms down to 1 µs.
export const LAT = [100e-3, 10e-3, 1e-3, 100e-6, 10e-6, 1e-6];
export const latencyAt = (x: number) => { const i = Math.floor(x), f = x - i; return i >= 5 ? LAT[5] : LAT[i] * Math.pow(LAT[i + 1] / LAT[i], f); };
export const latText = (s: number) => s >= 1e-3 ? (s * 1e3).toFixed(s >= 1e-2 ? 0 : 1) + " ms" : (s * 1e6).toFixed(s >= 1e-5 ? 0 : 1) + " µs";
export const whoAt = (s: number) => s > 20e-3 ? "≈ us (Fly, Virginia)" : s > 1e-3 ? "≈ a cloud pro" : s > 50e-6 ? "≈ colocated firm" : "≈ Citadel / Jane St";
