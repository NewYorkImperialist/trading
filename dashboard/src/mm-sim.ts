// Market-making simulator for the MARKET MAKING screen. Plain TS, no DOM, no clock and no Math.random: every
// step is driven by book/trade/venue events with exchange timestamps (ms) and a seeded generator, so the same
// event stream always gives the same numbers. Nothing here places orders. Everything is simulated.
//
// PORTING SPEC (the contract for a server-side port). Inputs: book snapshots {t, bids, asks}, trades
// {seq, t, px, qty, aggressor side}, optional 2nd-venue quotes {t, bid, ask}. All three books mark to the
// mid; P&L = cash + inventory × mid.
//   FANTASY   lot 0.05 BTC at the touch, first in queue: every trade on our side fills min(lot, trade qty) at the
//             best price, plus rebateBp 0.2; inventory flattened at mid instantly. No adverse selection.
//   CITADEL   retail internalizer, runs `horizon` (10 s) behind the market clock (only to generate informed
//             orders; decisions use data as of t − latency):
//             flow     Poisson, rate retailRate 3/s × (1 + 0.5·sin(2πt/15 min)) by thinning; 3 brokers
//                      (BROKERS: flow share, PFOF bp, sharp share); 4 sharp accounts + 600 retail accounts each;
//                      retail size lognormal(retailMedian 0.01, retailSigma 1.1), sharp sharpMedian 0.04;
//                      retail side herds: P(buy) = 0.5 + 0.12·tanh(3-min move bp / 5); sharp orders are
//                      informed with p informedRate 0.8 and pick the right side of the next-horizon move with
//                      p accuracy 0.85. A fixed number of draws per order, so times/sizes/accounts never
//                      depend on prices.
//             value    fair = microprice + wImb 0.3·trade imbalance(2 s)·σ1s + wMom 0.2·1 s mid change
//                      + wLead 0.5·(2nd-venue mid − mid − EMA basis); skewed by skewBp 2 per BTC held.
//             toxicity tox = wSize 0.8·ln(q/median)/σ + wAcct 3·acct + wBroker 2·broker + wVol 0.3·volZ;
//                      pSharp = logistic(tox − toxBias 2.5); acct/broker = shrunk mean of past
//                      customer-was-right markouts (horizon, normalised by mean |move|), known only once the
//                      markout window has passed.
//             price    retail=true (default, RETAIL APPS): the customer pays the app's quote, mid ± custBp of the
//                      broker (BROKERS) of the venue mid at arrival, no price improvement; the app keeps
//                      (custBp − mmBp) of notional as PFOF, charged only on orders we fill, so we net mid ± mmBp.
//                      retail=false (old comparison modes): reference best = venue best widened to ±refSpreadBp/2
//                      (3 = stock-like, 0 = the venue's real best); customer buy pays refAsk − improve 0.6·(refAsk −
//                      fair)+, never above refAsk (sell symmetric, never below refBid).
//             route    internalize if q·(edge vs fair [− PFOF per unit when retail] − pSharp·sharpLoss 0.7·mean|move|)
//                      − invPenaltyBp 2·mid·(inv_after² − inv²)/1e4 > 0 and |inv_after| ≤ invHard 0.6 (or it
//                      reduces |inv|); otherwise route to the exchange (no P&L). retail=false: PFOF paid on every
//                      order received (per broker: pfofBp of notional + pfofSpread × (refAsk − refBid) per unit).
//             hedge    after internal netting, if |inv| > hedgeAt 0.4: cross the venue for |inv| − hedgeAt/2
//                      at bid/ask ∓ volBpSqrtS 0.85bp·√latency, plus takerBp 5. netting=false hedges every fill.
//   REALISTIC quotes lot 0.05 at the best bid/ask seen as of t − latency, behind the shown queue (queue depletes
//             with traded volume at our price; a trade through our price sweeps us = picked off); a filled side
//             can't re-post until t_fill + latency; skew 1 tick per invLimit/3 held, invLimit 0.25; burst guard
//             guardMs 60; maker fee makerBp (16 retail tier). Server port: latencies 40 ms, 1 ms, 1 µs.
// Markouts for every book: signed (mid(t+h) − mid at fill) per fill, at 1 s / 5 s / 30 s.
//   CITADEL + MODEL (fv set): the same CITADEL, but fair = mid·(1 + ŷ/1e4) from the learned ridge model
//             (models/fv-btc-v1.json, 5 s horizon, 26 features as of t − latency; docs/fair-value-models.md §2).
//             fv = null leaves every number above unchanged, bit for bit.

export type Level = [number, number];
export type Book = { t: number; bids: Level[]; asks: Level[] };
export type Trade = { seq: number; t: number; px: number; qty: number; side: "buy" | "sell" }; // side = aggressor
export type ModeKey = "fan" | "cit" | "real";
export type Tag = "MAKER" | "PICKED" | "RETAIL" | "SHARP" | "ROUTED" | "HEDGE";
export type Fill = { t: number; side: "BUY" | "SELL"; px: number; qty: number; note: string; edge: number; tag: Tag; vsMidBp: number };
export type Quote = { bid: number | null; ask: number | null; qBid: number; qAsk: number; remBid: number; remAsk: number; bidFree: number; askFree: number }; // *Free: when we learn of a fill and may re-post
export const MARKOUTS = [1, 5, 30]; // seconds
export type ModeState = {
  cash: number; inv: number; pnl: number; fills: number; wins: number; resolved: number;
  spread: number; adverse: number; fees: number; // fees: rebates (+), fees and hedging costs (−)
  notional: number;                              // $ traded as maker (for bp figures)
  mk: number[]; mkN: number[];                   // markout sums ($, positive = good for us) and $ notional resolved, per MARKOUTS
  fillTimes: number[]; hist: { t: number; v: number }[]; feed: Fill[]; start: number | null;
  quote?: Quote;  // REALISTIC only
  cit?: CitStats; // CITADEL only
};
export type CitStats = {
  orders: number; internal: number; routed: number; sharpCaught: number; sharpSlipped: number; retailRouted: number;
  internalQty: number; netted: number; hedgeVol: number;
  pfof: number; given: number; gross: number; kept: number; hedgeCost: number; mtm: number; lostSharp: number;
};

export type Config = {
  lot: number;            // BTC per quote (FANTASY and REALISTIC)
  rebateBp: number;       // FANTASY maker rebate, basis points of notional
  // CITADEL flow
  retailRate: number;     // orders per second (Poisson, time-varying)
  retailMedian: number;   // median retail order size, BTC (lognormal)
  retailSigma: number;    // lognormal sigma of order sizes
  sharpMedian: number;    // median size from sharp accounts
  informedRate: number;   // share of sharp-account orders that are informed
  accuracy: number;       // how often an informed order picks the right side of the next move
  horizon: number;        // seconds: the move informed orders know about, and CITADEL's delay behind the market
  // CITADEL pricing, routing and hedging
  retail: boolean;        // RETAIL APPS pricing (sourced, see BROKERS); false = the refSpreadBp reference below
  refSpreadBp: number;    // retail=false only: spread customers are protected against: max(venue spread, this); 0 = the venue's real best
  improve: number;        // share of (reference − fair) handed back to the customer as price improvement
  skewBp: number;         // fair value shift per BTC held, bp (pushes inventory back toward flat)
  invPenaltyBp: number;   // inventory cost per BTC², bp of mid, in the routing decision
  invHard: number;        // never internalize past this inventory, BTC
  hedgeAt: number;        // hedge when |inventory| exceeds this, BTC (down to half of it)
  takerBp: number;        // fee when crossing the spread to hedge (large-firm tier)
  netting: boolean;       // false: hedge every internalized order in full (for comparison)
  wSize: number; wAcct: number; wBroker: number; wVol: number; toxBias: number; sharpLoss: number;
  wImb: number; wMom: number; wLead: number;
  // REALISTIC
  makerBp: number;        // maker fee (Kraken retail tier: 16bp)
  invLimit: number;       // inventory limit, BTC (quotes skew away as it fills up)
  guardMs: number;        // pulls the side being run over for this long after a price-moving trade
  // shared
  volBpSqrtS: number;     // price noise per sqrt(second), bp: slippage while a slow order is in flight
  latency: number;        // reaction time, seconds
  tick: number;
  seed: number;
  fv: FvModel | null;     // CITADEL + MODEL: learned fair value (null = the hand-set formula above)
};

export const DEFAULTS: Config = {
  lot: 0.05, rebateBp: 0.2,
  retailRate: 3, retailMedian: 0.01, retailSigma: 1.1, sharpMedian: 0.04, informedRate: 0.8, accuracy: 0.85, horizon: 10,
  // improve 0.6: hands back ~30% of the spread when fair ≈ mid, an E/Q ≈ 0.4 like US wholesalers (SEC 34-96495 Table 6:
  // S&P 500 0.35, ETFs 0.45; Citadel Oct 2025 median 0.445 per globaltrading.net/?p=40647); extrapolated to BTC.
  // takerBp 5: Kraken Pro's top tier taker fee, 0.05% at $500M+ 30-day volume (kraken.com/features/fee-schedule, 2026-10-13).
  // retailMedian 0.01 BTC ≈ $1,100: close to the SEC's median US retail order, $1,019 (34-96495 Table 23). assumption:
  // retailSigma 1.1 (the equities fit is ≈2.5, but BTC limits here are sized to the narrower spread of sizes).
  // refSpreadBp only prices the old non-retail comparison modes (STOCK-LIKE 3bp); retail books quote off the app
  // markup and hedge at Kraken's real best bid/offer.
  retail: true, refSpreadBp: 3, improve: 0.6, skewBp: 2, invPenaltyBp: 2, invHard: 0.6, hedgeAt: 0.4, takerBp: 5, netting: true,
  wSize: 0.8, wAcct: 3, wBroker: 2, wVol: 0.3, toxBias: 2.5, sharpLoss: 0.7, wImb: 0.3, wMom: 0.2, wLead: 0.5,
  makerBp: 16, invLimit: 0.25, guardMs: 60,
  volBpSqrtS: 0.85, latency: 0.04, tick: 0.1, seed: 7, fv: null,
};

/** Brokers sending orders to CITADEL: share of flow, share from sharp accounts, and two price models.
 *
 *  RETAIL APPS (retail=true, the default and the server book): custBp = the half-spread vs mid the customer pays
 *  in the app (what the app shows as its buy/sell spread), mmBp = what the market maker keeps vs the venue mid; the
 *  app is paid the rest, (custBp − mmBp) of notional, on each order we fill. We then hedge on the real venue at its
 *  real (≈0.01bp) spread plus takerBp.
 *  APP-A like Robinhood Crypto: "for every $100 of notional crypto order volume, Robinhood Crypto receives $0.95 from
 *    its market maker"; "if you place a $100 buy order and the buy spread is 0.96%, Robinhood Crypto will receive $0.95
 *    of the $0.96 buy spread"; buy spread = ask − mid; "orders are filled at the bid or ask price, not at the mid
 *    price" (https://robinhood.com/us/en/support/articles/360022216832/, as of 2026-06-15, read 2026-10-13).
 *    So custBp 96, mmBp 1.
 *  APP-B like Cash App: the app widens its price by a spread of 0% to 1% "depending on market conditions", plus a
 *    separate fee (https://cash.app/help/3103, read via search 2026-10-13; the page itself didn't render).
 *    assumption: custBp 50 (middle of 0–1%) and the same 1bp market-maker keep as Robinhood's disclosed split.
 *  PRO-X: assumption: an active-trader app with a tighter 10bp spread, market maker keeps 2bp (no public figure).
 *  For scale: Coinbase's own simple-trade spread is "about 0.50%" plus a fee (Coinbase user agreement, quoted by
 *    secondary sources 2026-10-13; coinbase.com returned 403), but Coinbase fills those itself, not via a wholesaler.
 *  Fees are paid to the app, not the market maker, so they don't enter the market maker's P&L.
 *
 *  STOCK-LIKE / VENUE BEST (retail=false, old comparison modes): payment for order flow is a flat bp of notional
 *  plus a share of the reference spread. EXTRAPOLATED FROM US EQUITIES (no public BTC wholesaler contracts):
 *  APP-A like Robinhood's stock contract, 12.35% of the NBBO spread (RHS 606 Q4 2025,
 *  https://cdn.finra.org/606/2025/287900_606_NMS_2025_Q4_V1.pdf); APP-B like Schwab's flat $0.001/share
 *  (606 Q4 2025, https://cdn.finra.org/606/2025/5393_606_NMS_2025_Q4_CHAS_V1.pdf), ≈0.1bp on a ~$100 share;
 *  PRO-X like Webull's 13% of the spread (606 Q4 2025, https://cdn.finra.org/606/2025/289063_606_NMS_2025_Q4_WBUL_V1.pdf).
 *  assumption: flow shares (B largest, as Citadel takes ~31% of Schwab's S&P 500 orders vs ~10% of Robinhood's in
 *  Oct 2025 per those 606s) and sharp shares (crypto app flow assumed sharper than stock flow). */
export const BROKERS = [
  { name: "APP-A", share: 0.30, pfofBp: 0, pfofSpread: 0.1235, sharp: 0.03, custBp: 96, mmBp: 1 },
  { name: "APP-B", share: 0.55, pfofBp: 0.10, pfofSpread: 0, sharp: 0.06, custBp: 50, mmBp: 1 },
  { name: "PRO-X", share: 0.15, pfofBp: 0, pfofSpread: 0.13, sharp: 0.40, custBp: 10, mmBp: 2 },
];
const SHARP_ACCTS = 4, RETAIL_ACCTS = 600;

export const MODE_KEYS: ModeKey[] = ["fan", "cit", "real"];
const FEED_MAX = 60, HIST_MAX = 3600, KEEP_MS = 20 * 60000;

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
const lastAtOrBefore = (ts: number[], t: number) => { let lo = 0, hi = ts.length - 1, k = -1; while (lo <= hi) { const m = (lo + hi) >> 1; if (ts[m] <= t) { k = m; lo = m + 1; } else hi = m - 1; } return k; };

/** Top of book over time (every snapshot and every trade that moved it), for looking things up "as of" a time. */
export class TopHistory {
  t: number[] = []; bid: number[] = []; ask: number[] = []; bSz: number[] = []; aSz: number[] = [];
  push(t: number, bid: number, ask: number, bSz: number, aSz: number) {
    const n = this.t.length;
    if (n && t < this.t[n - 1]) t = this.t[n - 1];
    this.t.push(t); this.bid.push(bid); this.ask.push(ask); this.bSz.push(bSz); this.aSz.push(aSz);
    if (n > 4000 && this.t[0] < t - KEEP_MS) { const k = lastAtOrBefore(this.t, t - KEEP_MS) + 1; for (const a of [this.t, this.bid, this.ask, this.bSz, this.aSz]) a.splice(0, k); }
  }
  at(t: number) { const k = lastAtOrBefore(this.t, t); return k < 0 ? null : { t: this.t[k], bid: this.bid[k], ask: this.ask[k], bSz: this.bSz[k], aSz: this.aSz[k] }; }
  midAt(t: number) { const k = lastAtOrBefore(this.t, t); return k < 0 ? null : (this.bid[k] + this.ask[k]) / 2; }
  get first() { return this.t.length ? this.t[0] : null; }
}

/** Second venue (e.g. Coinbase) mids over time, with each ticker's last trade size and taker side (0/false if unknown). */
export class VenueHistory {
  t: number[] = []; mid: number[] = []; qty: number[] = []; buy: boolean[] = [];
  push(t: number, bid: number, ask: number, qty = 0, buy = false) {
    if (!(bid > 0 && ask > 0)) return;
    const n = this.t.length; if (n && t < this.t[n - 1]) t = this.t[n - 1];
    this.t.push(t); this.mid.push((bid + ask) / 2); this.qty.push(qty); this.buy.push(buy);
    if (n > 4000 && this.t[0] < t - KEEP_MS) { const k = lastAtOrBefore(this.t, t - KEEP_MS) + 1; for (const a of [this.t, this.mid, this.qty, this.buy]) a.splice(0, k); }
  }
  at(t: number, maxAge: number) { const k = lastAtOrBefore(this.t, t); return k < 0 || t - this.t[k] > maxAge ? null : this.mid[k]; }
}

/**
 * Everything CITADEL may know when it decides at `asOf`: every lookup is clamped to times ≤ asOf, so a decision
 * can't see the future even though the simulator holds it (it runs `horizon` behind the market).
 */
export class PastView {
  private top: TopHistory; private trades: Trade[]; private venue: VenueHistory; private cache: Map<string, number>; readonly asOf: number;
  constructor(top: TopHistory, trades: Trade[], venue: VenueHistory, asOf: number, cache: Map<string, number>) { this.top = top; this.trades = trades; this.venue = venue; this.asOf = asOf; this.cache = cache; }
  private c(t: number) { return Math.min(t, this.asOf); }
  state(t = this.asOf) { return this.top.at(this.c(t)); }
  mid(t = this.asOf) { return this.top.midAt(this.c(t)); }
  venueMid(maxAge = 5000) { return this.venue.at(this.asOf, maxAge); }
  /** Net aggressor volume over the last `ms`, −1 (all selling) … +1 (all buying). */
  imbalance(ms: number) {
    let b = 0, s = 0;
    for (let i = this.trades.length - 1; i >= 0; i--) { const x = this.trades[i]; if (x.t > this.asOf) continue; if (x.t <= this.asOf - ms) break; if (x.side === "buy") b += x.qty; else s += x.qty; }
    return b + s > 0 ? (b - s) / (b + s) : 0;
  }
  /** Mean |mid move| over `h` seconds, sampled each second over the last `window` ms (cached per second). */
  avgMove(h: number, window = 600000) {
    const key = `${h}:${window}:${Math.floor(this.asOf / 1000)}`, hit = this.cache.get(key); if (hit != null) return hit;
    const end = Math.floor(this.asOf / 1000) * 1000, first = this.top.first;
    let sum = 0, n = 0;
    for (let t = end - h * 1000; first != null && t >= end - window && t >= first; t -= 1000) { const a = this.top.midAt(t), b = this.top.midAt(t + h * 1000); if (a != null && b != null) { sum += Math.abs(b - a); n++; } }
    const v = n >= 5 ? sum / n : 0; if (this.cache.size > 400) this.cache.clear(); this.cache.set(key, v);
    return v;
  }
  /** Last 30 seconds' 1-second moves against the 10-minute norm, minus one (0 = normal, +1 = twice as jumpy). */
  volZ() { const short = this.avgMove(1, 30000), long = this.avgMove(1); return long > 0 ? Math.max(-1, Math.min(3, short / long - 1)) : 0; }
  /** Mid move over the last `ms`, bp. */
  moveBp(ms: number) { const a = this.mid(this.asOf - ms), b = this.mid(); return a && b ? (b / a - 1) * 1e4 : 0; }
}

export type Order = { t: number; side: "buy" | "sell"; qty: number; broker: number; acct: number; sharp: boolean; informed: boolean };

// ---- Learned fair value (docs/fair-value-models.md §1–2; Python reference python/research_fairvalue.py) ----------
export const FV_FEATURES = ["spread_bp", "micro1_bp", "wmid3_bp", "wmid5_bp", "wmid10_bp", "imb1", "imb3", "imb5", "imb10",
  "tfi1", "tfi5", "tfi30", "tfisv5", "tfisv30", "last_trade_bp", "ret1", "ret5", "ret30", "ret120", "rv60", "ofi5", "ofi30",
  "cb_lead_bp", "cb_ret1", "cb_ret5", "cb_tfi5"];
export const FV_BASIS_ALPHA = 0.03;
export type FvModel = { mean: number[]; std: number[]; coef: number[]; zclip: number };
/** One horizon of a models/fv-*.json file; null if its features aren't the 26 above. */
export function loadFv(j: any, horizon = "5"): FvModel | null {
  const h = j?.horizons?.[horizon];
  if (!h || JSON.stringify(j.features) !== JSON.stringify(FV_FEATURES)) return null;
  return { mean: h.mean, std: h.std, coef: h.coef, zclip: j.zclip };
}
/** ŷ in bp: coef[0] + Σ coef[i+1]·clamp((x_i − mean_i)/std_i, ±zclip). */
export function fvPredict(m: FvModel, x: number[]) {
  let y = m.coef[0];
  for (let i = 0; i < x.length; i++) y += m.coef[i + 1] * Math.max(-m.zclip, Math.min(m.zclip, (x[i] - m.mean[i]) / m.std[i]));
  return y;
}

/**
 * Order stream for CITADEL. Arrival times, brokers, accounts and sizes come only from the seeded generator, a
 * fixed number of draws per order: never from prices. Retail sides lean with the PAST few minutes (herding);
 * informed sides use the move over the next `horizon` seconds (the only use of future data in the simulator).
 */
export class OrderFlow {
  private r: () => number; private next: number | null = null; private cfg: Config;
  constructor(cfg: Config, seed: number) { this.cfg = cfg; this.r = rng(seed); }
  rate(t: number) { return this.cfg.retailRate * (1 + 0.5 * Math.sin(2 * Math.PI * t / 900000)); }
  between(from: number, to: number, past3mBp: (t: number) => number, futureMove: (t: number) => number | null) {
    const out: Order[] = [], max = this.cfg.retailRate * 1.5;
    if (this.next == null) this.next = from + this.gap(max);
    while (this.next <= to) {
      const t = this.next; this.next += this.gap(max);
      if (this.r() >= this.rate(t) / max) continue; // thinning: keeps the Poisson rate time-varying
      const ub = this.r(), us = this.r(), ua = this.r(), uside = this.r(), uinf = this.r(), uacc = this.r(), z = normal(this.r);
      let b = 0, acc = BROKERS[0].share; while (ub > acc && b < BROKERS.length - 1) acc += BROKERS[++b].share;
      const sharp = us < BROKERS[b].sharp, acct = b * 10000 + (sharp ? Math.floor(ua * SHARP_ACCTS) : 100 + Math.floor(ua * RETAIL_ACCTS));
      let side: "buy" | "sell" = uside < 0.5 + 0.12 * Math.tanh(past3mBp(t) / 5) ? "buy" : "sell", informed = false;
      if (sharp && uinf < this.cfg.informedRate) {
        const m = futureMove(t);
        if (m != null && m !== 0) { informed = true; side = (m > 0) === (uacc < this.cfg.accuracy) ? "buy" : "sell"; }
      }
      const qty = +((sharp ? this.cfg.sharpMedian : this.cfg.retailMedian) * Math.exp(this.cfg.retailSigma * z)).toFixed(6);
      out.push({ t, side, qty, broker: b, acct, sharp, informed });
    }
    return out;
  }
  private gap(rate: number) { return -Math.log(1 - this.r()) / rate * 1000; }
}

type Score = { n: number; bad: number };
export type CitFeatures = { sizeZ: number; acct: number; broker: number; volZ: number; avgMove: number; fair: number; lead: number; state: { bid: number; ask: number; bSz: number; aSz: number } };

/** Fair value as of the view: microprice, plus trade imbalance, momentum and the 2nd venue's lead. */
export function fairValue(v: PastView, c: Config, basis: number | null) {
  const s = v.state(); if (!s) return null;
  const mid = (s.bid + s.ask) / 2, w = s.bSz + s.aSz;
  const micro = w > 0 ? (s.bid * s.aSz + s.ask * s.bSz) / w : mid;
  const sig = v.avgMove(1), prev = v.mid(v.asOf - 1000) ?? mid, vm = v.venueMid();
  const lead = vm != null && basis != null ? vm - mid - basis : 0;
  return { fair: micro + c.wImb * v.imbalance(2000) * sig + c.wMom * (mid - prev) + c.wLead * lead, lead, venue: vm, mid };
}

/** What CITADEL knows about one order at decision time: only past data (via the PastView) and past markouts. */
export function citFeatures(o: Order, v: PastView, c: Config, acct: Map<number, Score>, broker: Score[], basis: number | null): CitFeatures | null {
  const f = fairValue(v, c, basis), s = v.state(); if (!f || !s) return null;
  const a = acct.get(o.acct), b = broker[o.broker];
  return { sizeZ: Math.log(o.qty / c.retailMedian) / c.retailSigma, acct: a ? a.bad / (a.n + 4) : 0, broker: b ? b.bad / (b.n + 20) : 0,
    volZ: v.volZ(), avgMove: v.avgMove(c.horizon), fair: f.fair, lead: f.lead, state: { bid: s.bid, ask: s.ask, bSz: s.bSz, aSz: s.aSz } };
}

/** Reference best prices the customer is protected against: the venue's best, widened to at least refSpreadBp. */
export function refQuotes(bid: number, ask: number, c: Config) {
  const mid = (bid + ask) / 2, h = mid * c.refSpreadBp / 2e4;
  return { bid: Math.min(bid, mid - h), ask: Math.max(ask, mid + h), mid };
}

/** RETAIL APPS: the app's quote to its customer, venue mid ± custBp (never inside the venue's own best). */
export function appQuotes(bid: number, ask: number, custBp: number) {
  const mid = (bid + ask) / 2, h = mid * custBp / 1e4;
  return { bid: Math.min(bid, mid - h), ask: Math.max(ask, mid + h), mid };
}

/** Internalize or route, and at what price. Pure: uses only the features, current inventory and the actual market's
 *  reference prices. `cost`: PFOF per unit owed only if we fill (RETAIL APPS); retail fills at the app's quote. */
export function citDecide(o: Order, f: CitFeatures, ref: { bid: number; ask: number; mid: number }, inv: number, c: Config, cost = 0) {
  const tox = c.wSize * f.sizeZ + c.wAcct * f.acct + c.wBroker * f.broker + c.wVol * f.volZ;
  const pSharp = 1 / (1 + Math.exp(-(tox - c.toxBias)));
  const fair = f.fair - c.skewBp / 1e4 * ref.mid * inv;
  const buy = o.side === "buy"; // the customer buys, we sell
  const px = c.retail ? (buy ? ref.ask : ref.bid) : buy ? ref.ask - c.improve * Math.max(0, ref.ask - fair) : ref.bid + c.improve * Math.max(0, fair - ref.bid);
  const edge = (buy ? px - fair : fair - px) - cost, after = inv + (buy ? -o.qty : o.qty);
  const pen = c.invPenaltyBp / 1e4 * ref.mid * (after * after - inv * inv);
  const exp = o.qty * (edge - pSharp * c.sharpLoss * f.avgMove) - pen;
  const reduces = Math.abs(after) < Math.abs(inv);
  return { internalize: exp > 0 && (Math.abs(after) <= c.invHard || reduces), px, pSharp, exp, tox };
}

type Pending = { t: number; due: number[]; side: "BUY" | "SELL"; q: number; mid0: number; kept: number; acct?: number; broker?: number; informed?: boolean; internal: boolean };

const noQuote = (): Quote => ({ bid: null, ask: null, qBid: 0, qAsk: 0, remBid: 0, remAsk: 0, bidFree: -Infinity, askFree: -Infinity });
const freshCit = (): CitStats => ({ orders: 0, internal: 0, routed: 0, sharpCaught: 0, sharpSlipped: 0, retailRouted: 0, internalQty: 0, netted: 0, hedgeVol: 0,
  pfof: 0, given: 0, gross: 0, kept: 0, hedgeCost: 0, mtm: 0, lostSharp: 0 });
const fresh = (k: ModeKey): ModeState => ({ cash: 0, inv: 0, pnl: 0, fills: 0, wins: 0, resolved: 0, spread: 0, adverse: 0, fees: 0, notional: 0,
  mk: MARKOUTS.map(() => 0), mkN: MARKOUTS.map(() => 0), fillTimes: [], hist: [], feed: [], start: null,
  ...(k === "real" ? { quote: noQuote() } : {}), ...(k === "cit" ? { cit: freshCit() } : {}) });

export class MarketSim {
  cfg: Config;
  modes: Record<ModeKey, ModeState>;
  book: Book | null = null;          // the market right now (latest snapshot, updated by trades since)
  top = new TopHistory();            // top of book over time
  venue = new VenueHistory();        // 2nd venue mids over time
  private books: Book[] = [];        // recent snapshots, for REALISTIC's delayed view
  private trades: Trade[] = [];      // recent trades
  private lastSeq = -1;
  private clock: number | null = null;
  // CITADEL state
  citClock: number | null = null;
  private flow: OrderFlow;
  private acct = new Map<number, Score>();
  private broker: Score[] = BROKERS.map(() => ({ n: 0, bad: 0 }));
  private basis: number | null = null;
  private citMid: number | null = null;
  private cache = new Map<string, number>();
  private pending: Record<ModeKey, Pending[]> = { fan: [], cit: [], real: [] };
  // CITADEL + MODEL: Coinbase−Kraken basis EWMA, updated once per Kraken snapshot, as it stood after each snapshot.
  private basisFv: number | null = null;
  private basisRing: { t: number; b: number | null }[] = [];
  log: (Order & { internal: boolean; future: number | null })[] | null = null; // set to [] to record CITADEL's orders (tests)

  constructor(cfg: Partial<Config> = {}) {
    this.cfg = { ...DEFAULTS, ...cfg };
    this.modes = { fan: fresh("fan"), cit: fresh("cit"), real: fresh("real") };
    this.flow = new OrderFlow(this.cfg, this.cfg.seed);
  }

  reset(keys: ModeKey[] = MODE_KEYS) {
    for (const k of keys) { this.modes[k] = fresh(k); this.pending[k] = []; }
    if (keys.includes("cit")) { this.flow = new OrderFlow(this.cfg, this.cfg.seed); this.acct.clear(); this.broker = BROKERS.map(() => ({ n: 0, bad: 0 })); this.citClock = null; this.citMid = null; }
  }

  setLatency(s: number) { if (s !== this.cfg.latency) { this.cfg.latency = s; this.reset(["real"]); } }

  /** A quote from a second venue (e.g. Coinbase), with its exchange timestamp. */
  feedVenue(t: number, bid: number, ask: number, qty = 0, buy = false) { this.venue.push(t, bid, ask, qty, buy); }

  /**
   * Feed one poll's worth of data: new trades (any order, duplicates ignored by seq) and the latest snapshot.
   * Events are processed in time order.
   */
  feed(book: Book | null, trades: Trade[]) {
    const incoming = trades.filter(t => t.seq > this.lastSeq).sort((a, b) => a.t - b.t || a.seq - b.seq);
    for (const tr of incoming) { this.until(tr.t); this.onTrade(tr); this.lastSeq = Math.max(this.lastSeq, tr.seq); }
    if (book && book.bids.length && book.asks.length) {
      this.until(Math.max(book.t, this.clock ?? book.t));
      const copy = (): Book => ({ t: book.t, bids: book.bids.map(l => [l[0], l[1]]), asks: book.asks.map(l => [l[0], l[1]]) });
      this.book = copy(); // the live book, moved by trades until the next snapshot
      this.books.push(copy()); if (this.books.length > 30) this.books.shift(); // snapshots as they were, for the delayed view
      this.record(this.clock ?? book.t);
      if (this.cfg.fv) this.updateBasisFv(book.t);
      this.requote(this.clock ?? book.t);
    }
    if (this.clock != null) this.citAdvance(this.clock - this.cfg.horizon * 1000);
    this.mark();
  }

  /** The cursor seq was reset (server restart): accept lower sequence numbers again. */
  resync() { this.lastSeq = -1; }

  private record(t: number) { const b = best(this.book); if (b) this.top.push(t, b.bid, b.ask, b.bidSz, b.askSz); }

  private updateBasisFv(bt: number) {
    const vm = this.venue.at(bt, 5000), km = this.top.midAt(bt);
    if (vm != null && km != null) this.basisFv = this.basisFv == null ? vm - km : this.basisFv + FV_BASIS_ALPHA * (vm - km - this.basisFv);
    this.basisRing.push({ t: bt, b: this.basisFv }); if (this.basisRing.length > 30) this.basisRing.shift();
  }

  /** The 26 fair-value features as of `asOf` (every input clamped to t ≤ asOf), the reference mid and basis. */
  fvFeatures(asOf: number): { x: number[]; mid: number; basis: number | null } | null {
    const s = this.top.at(asOf); if (!s) return null;
    let snap: Book | null = null;
    for (let i = this.books.length - 1; i >= 0; i--) if (this.books[i].t <= asOf) { snap = this.books[i]; break; }
    if (!snap || !snap.bids.length || !snap.asks.length) return null;
    const m = (s.bid + s.ask) / 2, bp = (x: number) => (x - m) / m * 1e4, ratio = (a: number, b: number) => a + b > 0 ? (a - b) / (a + b) : 0;
    const w = s.bSz + s.aSz, micro = w > 0 ? (s.bid * s.aSz + s.ask * s.bSz) / w : m;
    const ms = (snap.bids[0][0] + snap.asks[0][0]) / 2, wmid: number[] = [], imb: number[] = [];
    for (const k of [3, 5, 10]) {
      let qb = 0, pb = 0, qa = 0, pa = 0;
      for (let i = 0; i < Math.min(k, snap.bids.length); i++) { qb += snap.bids[i][1]; pb += snap.bids[i][0] * snap.bids[i][1]; }
      for (let i = 0; i < Math.min(k, snap.asks.length); i++) { qa += snap.asks[i][1]; pa += snap.asks[i][0] * snap.asks[i][1]; }
      const vb = qb > 0 ? pb / qb : snap.bids[0][0], va = qa > 0 ? pa / qa : snap.asks[0][0];
      const wm = qb + qa > 0 ? (vb * qa + va * qb) / (qb + qa) : ms;
      wmid.push(bp(ms * (1 + (wm - ms) / ms * 1e4 / 1e4))); imb.push(ratio(qb, qa)); // via the snapshot mid, as the Python
    }
    // Kraken trades in (asOf − w, asOf], newest first.
    const B = [0, 0, 0], S = [0, 0, 0], W = [1000, 5000, 30000];
    let last: number | null = null;
    for (let i = this.trades.length - 1; i >= 0; i--) {
      const x = this.trades[i]; if (x.t > asOf) continue; if (x.t <= asOf - 30000) break;
      if (last == null) last = x.px;
      for (let j = 0; j < 3; j++) if (x.t > asOf - W[j]) { if (x.side === "buy") B[j] += x.qty; else S[j] += x.qty; }
    }
    if (last == null) { for (let i = this.trades.length - 1; i >= 0; i--) { const x = this.trades[i]; if (x.t <= asOf) { if (asOf - x.t <= 30000) last = x.px; break; } } }
    const ret = (L: number) => { const a = this.top.midAt(asOf - L * 1000); return a != null ? (m - a) / a * 1e4 : 0; };
    let acc = 0;
    for (let j = 0; j < 60; j++) { const a = this.top.midAt(asOf - j * 1000), b = this.top.midAt(asOf - (j + 1) * 1000); const r = a != null && b != null ? (a - b) / b * 1e4 : 0; acc += r * r; }
    const T = this.top, hi = lastAtOrBefore(T.t, asOf);
    const ofi = (wms: number) => {
      let e = 0;
      for (let k = lastAtOrBefore(T.t, asOf - wms) + 1; k <= hi; k++) if (k > 0)
        e += (T.bid[k] >= T.bid[k - 1] ? T.bSz[k] : 0) - (T.bid[k] <= T.bid[k - 1] ? T.bSz[k - 1] : 0) - (T.ask[k] <= T.ask[k - 1] ? T.aSz[k] : 0) + (T.ask[k] >= T.ask[k - 1] ? T.aSz[k - 1] : 0);
      return e;
    };
    // Coinbase: lead vs the basis as of the newest snapshot ≤ asOf, past returns, taker flow.
    const V = this.venue, vi = lastAtOrBefore(V.t, asOf), vm = V.at(asOf, 5000);
    let basis: number | null = null;
    for (let i = this.basisRing.length - 1; i >= 0; i--) if (this.basisRing[i].t <= asOf) { basis = this.basisRing[i].b; break; }
    const cbRet = (L: number) => { if (vm == null) return 0; const j = lastAtOrBefore(V.t, asOf - L * 1000); return j >= 0 ? (V.mid[vi] - V.mid[j]) / V.mid[j] * 1e4 : 0; };
    let cb = 0, cs = 0;
    for (let i = vi; i >= 0 && V.t[i] > asOf - 5000; i--) { if (V.buy[i]) cb += V.qty[i]; else cs += V.qty[i]; }
    const x = [(s.ask - s.bid) / m * 1e4, bp(micro), wmid[0], wmid[1], wmid[2], ratio(s.bSz, s.aSz), imb[0], imb[1], imb[2],
      ratio(B[0], S[0]), ratio(B[1], S[1]), ratio(B[2], S[2]), B[1] - S[1], B[2] - S[2], last != null ? bp(last) : 0,
      ret(1), ret(5), ret(30), ret(120), Math.sqrt(acc / 60), ofi(5000), ofi(30000),
      vm != null && basis != null ? bp(vm - basis) : 0, cbRet(1), cbRet(5), ratio(cb, cs)];
    return { x, mid: m, basis };
  }
  /** CITADEL + MODEL's fair value as of `asOf`: mid · (1 + ŷ/1e4), or null without enough data. */
  fvFair(asOf: number, fv: FvModel) { const f = this.fvFeatures(asOf); return f ? f.mid * (1 + fvPredict(fv, f.x) / 1e4) : null; }

  // Advance the market clock to t and let REALISTIC re-quote.
  private until(t: number) {
    if (this.clock == null) { this.clock = t; return; }
    if (t <= this.clock) return;
    this.clock = t;
    this.resolve("fan", t); this.resolve("real", t);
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
    this.trades.push(tr); if (this.trades.length > 4000) this.trades.splice(0, 1000);
    if (!b || !this.book) return;
    const c = this.cfg, f = this.modes.fan;
    // FANTASY: first in line at the touch; the whole trade (up to our size) is ours, at our quote, plus a rebate.
    {
      const q = Math.min(c.lot, tr.qty), px = tr.side === "buy" ? b.ask : b.bid, mid = (b.bid + b.ask) / 2;
      const rebate = c.rebateBp / 1e4 * px * q;
      this.fill(f, "fan", tr.t, tr.side === "buy" ? "SELL" : "BUY", px, q, mid, "first in queue", rebate, "MAKER");
      f.cash += f.inv * mid; f.inv = 0; // flattened at mid instantly
    }
    this.moveBook(tr);
    this.record(tr.t);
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
        const swept = tr.px < q.bid - eps;
        this.fill(this.modes.real, "real", tr.t, "BUY", q.bid, n, mid, swept ? "picked off" : "queue filled", -c.makerBp / 1e4 * q.bid * n, swept ? "PICKED" : "MAKER");
        q.remBid -= n; if (q.remBid <= 1e-12) { q.bid = null; q.bidFree = tr.t + c.latency * 1000; }
      }
    }
    if (tr.side === "buy" && q.ask != null) {
      let n = 0;
      if (tr.px > q.ask + eps) n = Math.min(q.remAsk, tr.qty);
      else if (tr.px >= q.ask - eps) { n = Math.min(q.remAsk, Math.max(0, tr.qty - q.qAsk)); q.qAsk = Math.max(0, q.qAsk - tr.qty); }
      if (n > 0) {
        const swept = tr.px > q.ask + eps;
        this.fill(this.modes.real, "real", tr.t, "SELL", q.ask, n, mid, swept ? "picked off" : "queue filled", -c.makerBp / 1e4 * q.ask * n, swept ? "PICKED" : "MAKER");
        q.remAsk -= n; if (q.remAsk <= 1e-12) { q.ask = null; q.askFree = tr.t + c.latency * 1000; }
      }
    }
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

  // ---- CITADEL ------------------------------------------------------------------------------------------------

  /** Process CITADEL's orders up to `to` (the market clock minus the horizon, so informed orders can be generated). */
  private citAdvance(to: number) {
    const first = this.top.first;
    if (first == null) return;
    if (this.citClock == null) { if (to <= first) return; this.citClock = to; this.citMid = this.top.midAt(to); return; }
    if (to <= this.citClock) return;
    const H = this.cfg.horizon * 1000;
    const past = (t: number) => { const a = this.top.midAt(t - 180000), b = this.top.midAt(t); return a && b ? (b / a - 1) * 1e4 : 0; };
    const fut = (t: number) => { const a = this.top.midAt(t), b = this.top.midAt(t + H); return a != null && b != null ? b - a : null; };
    for (const o of this.flow.between(this.citClock, to, past, fut)) this.citOrder(o);
    this.citClock = to;
    this.resolve("cit", to);
  }

  /** What CITADEL can see at `asOf` (public for tests). */
  pastView(asOf: number) { return this.citView(asOf); }
  private citView(asOf: number) { return new PastView(this.top, this.trades, this.venue, asOf, this.cache); }

  /** CITADEL's mark: inventory revalued as the mid moves (kept separately so the P&L sums reconcile). */
  private citMark(t: number) {
    const mid = this.top.midAt(t); if (mid == null) return null;
    const s = this.modes.cit;
    if (this.citMid != null) s.cit!.mtm += s.inv * (mid - this.citMid);
    this.citMid = mid;
    return mid;
  }

  private citOrder(o: Order) {
    const c = this.cfg, s = this.modes.cit, st = s.cit!;
    this.resolve("cit", o.t);
    const now = this.top.at(o.t); if (!now) return;
    const mid = this.citMark(o.t)!;
    const view = this.citView(o.t - c.latency * 1000);
    // 2nd-venue basis (its usual gap to Kraken), learned slowly; the lead is today's gap minus that.
    const vm = view.venueMid(), km = view.mid();
    if (vm != null && km != null) this.basis = this.basis == null ? vm - km : this.basis + 0.01 * (vm - km - this.basis);
    const f = citFeatures(o, view, c, this.acct, this.broker, this.basis); if (!f) return;
    if (c.fv) { const fv = this.fvFair(o.t - c.latency * 1000, c.fv); if (fv != null) f.fair = fv; }
    const B = BROKERS[o.broker];
    const ref = c.retail ? appQuotes(now.bid, now.ask, B.custBp) : refQuotes(now.bid, now.ask, c);
    // Payment for order flow. RETAIL APPS: the app's share of its spread, (custBp − mmBp) of notional, owed only on
    // orders we fill. Otherwise owed for every order the broker sends us, kept or routed (flat bp + a share of the
    // reference spread, like the stock contracts BROKERS cites).
    const unit = c.retail ? (B.custBp - B.mmBp) / 1e4 * mid : 0;
    st.orders++;
    if (!c.retail) { const pfof = (B.pfofBp / 1e4 * mid + B.pfofSpread * (ref.ask - ref.bid)) * o.qty; st.pfof += pfof; s.cash -= pfof; s.fees -= pfof; }
    const d = citDecide(o, f, ref, s.inv, c, unit);
    this.log?.push({ ...o, internal: d.internalize, future: (() => { const b = this.top.midAt(o.t + c.horizon * 1000); return b == null ? null : b - mid; })() });
    const us: "BUY" | "SELL" = o.side === "buy" ? "SELL" : "BUY";
    if (!d.internalize) {
      st.routed++; if (o.informed) st.sharpCaught++; else st.retailRouted++;
      this.push(s, { t: o.t, side: us, px: o.side === "buy" ? ref.ask : ref.bid, qty: o.qty, note: `${BROKERS[o.broker].name} p${Math.round(d.pSharp * 100)}`, edge: 0, tag: "ROUTED", vsMidBp: 0 });
      this.pending.cit.push({ t: o.t, due: [c.horizon], side: us, q: o.qty, mid0: mid, kept: 0, acct: o.acct, broker: o.broker, informed: o.informed, internal: false });
      return;
    }
    if (c.retail) { const pfof = unit * o.qty; st.pfof += pfof; s.cash -= pfof; s.fees -= pfof; }
    const px = d.px, q = o.qty, before = s.inv;
    const gross = (o.side === "buy" ? ref.ask - mid : mid - ref.bid) * q, given = (o.side === "buy" ? ref.ask - px : px - ref.bid) * q, kept = gross - given;
    s.cash += us === "BUY" ? -px * q : px * q; s.inv += us === "BUY" ? q : -q;
    st.gross += gross; st.given += given; st.kept += kept; st.internal++; st.internalQty += q;
    if (Math.sign(before) && Math.sign(before) !== Math.sign(s.inv - before)) st.netted += Math.min(q, Math.abs(before));
    if (o.informed) st.sharpSlipped++;
    s.spread += kept; s.notional += mid * q; s.fills++; s.fillTimes.push(o.t); if (s.start == null) s.start = o.t;
    this.push(s, { t: o.t, side: us, px, qty: q, note: `${BROKERS[o.broker].name} p${Math.round(d.pSharp * 100)}`, edge: kept, tag: o.informed ? "SHARP" : "RETAIL", vsMidBp: (us === "BUY" ? mid - px : px - mid) / mid * 1e4 });
    this.pending.cit.push({ t: o.t, due: [...MARKOUTS, c.horizon], side: us, q, mid0: mid, kept, acct: o.acct, broker: o.broker, informed: o.informed, internal: true });
    if (!c.netting) this.hedge(q, us === "BUY", o.t, now, mid);
    else if (Math.abs(s.inv) > c.hedgeAt) this.hedge(Math.abs(s.inv) - c.hedgeAt / 2, s.inv > 0, o.t, now, mid);
  }

  // Cross the venue to lay off inventory: half the spread, the taker fee, and slippage while the order travels.
  private hedge(q: number, sell: boolean, t: number, now: { bid: number; ask: number }, mid: number) {
    const c = this.cfg, s = this.modes.cit, st = s.cit!, slip = mid * c.volBpSqrtS / 1e4 * Math.sqrt(c.latency);
    const hpx = sell ? now.bid - slip : now.ask + slip, fee = c.takerBp / 1e4 * hpx * q;
    s.cash += sell ? hpx * q : -hpx * q; s.cash -= fee; s.inv += sell ? -q : q;
    const cost = (sell ? mid - hpx : hpx - mid) * q + fee;
    st.hedgeCost += cost; st.hedgeVol += q; s.fees -= cost;
    this.push(s, { t, side: sell ? "SELL" : "BUY", px: hpx, qty: q, note: "lay off on venue", edge: -cost, tag: "HEDGE", vsMidBp: -cost / (mid * q) * 1e4 });
  }

  // ---- shared ---------------------------------------------------------------------------------------------------

  // Markouts: once a fill is h seconds old, score (mid then − mid at fill) for us. CITADEL also learns which accounts
  // and brokers were right, from its horizon markout (kept or routed), only once that window has passed.
  private resolve(k: ModeKey, now: number) {
    const list = this.pending[k]; if (!list.length) return;
    const s = this.modes[k], H = this.cfg.horizon;
    for (let i = 0; i < list.length; i++) {
      const p = list[i];
      p.due = p.due.filter(h => {
        if (p.t + h * 1000 > now) return true;
        const m1 = this.top.midAt(p.t + h * 1000); if (m1 == null) return false;
        const mk = (m1 - p.mid0) * (p.side === "BUY" ? 1 : -1);
        const j = MARKOUTS.indexOf(h);
        if (j >= 0 && p.internal) { s.mk[j] += mk * p.q; s.mkN[j] += p.mid0 * p.q; }
        if (k === "cit" && h === H) {
          const avg = this.citView(now).avgMove(H) || 1, bad = -mk / avg;
          if (p.acct != null) { const a = this.acct.get(p.acct) ?? { n: 0, bad: 0 }; a.n++; a.bad += bad; this.acct.set(p.acct, a); }
          if (p.broker != null) { this.broker[p.broker].n++; this.broker[p.broker].bad += bad; }
          if (p.internal) { s.resolved++; if (p.kept + mk * p.q > 0) s.wins++; if (p.informed && mk < 0) s.cit!.lostSharp += mk * p.q; }
        } else if (k !== "cit" && j === MARKOUTS.length - 1) { s.resolved++; if (p.kept + mk * p.q > 0) s.wins++; }
        return false;
      });
    }
    this.pending[k] = list.filter(p => p.due.length);
  }

  private fill(s: ModeState, k: ModeKey, t: number, side: "BUY" | "SELL", px: number, qty: number, mid: number, note: string, fee: number, tag: Tag) {
    if (!(qty > 0)) return;
    s.cash += side === "BUY" ? -px * qty : px * qty; s.inv += side === "BUY" ? qty : -qty; s.cash += fee;
    const edge = (side === "BUY" ? mid - px : px - mid) * qty;
    if (edge >= 0) s.spread += edge; else s.adverse += edge;
    s.fees += fee; s.fills++; s.fillTimes.push(t); s.notional += mid * qty;
    if (s.start == null) s.start = t;
    this.pending[k].push({ t, due: [...MARKOUTS], side, q: qty, mid0: mid, kept: edge + fee, internal: true });
    this.push(s, { t, side, px, qty, note, edge: edge + fee, tag, vsMidBp: edge / (mid * qty) * 1e4 });
  }
  private push(s: ModeState, f: Fill) { s.feed.unshift(f); if (s.feed.length > FEED_MAX) s.feed.pop(); }

  // Mark every inventory and record a P&L point. CITADEL marks at its own (delayed) clock.
  private mark() {
    const mid = midOf(this.book), t = this.clock;
    if (mid == null || t == null) return;
    for (const k of MODE_KEYS) {
      const s = this.modes[k], at = k === "cit" ? this.citClock : t;
      if (at == null) continue;
      const m = k === "cit" ? this.citMark(at) : mid; if (m == null) continue;
      s.pnl = s.cash + s.inv * m;
      if (s.start == null) s.start = at;
      s.hist.push({ t: at, v: s.pnl }); if (s.hist.length > HIST_MAX) s.hist.shift();
      const cut = at - 10000; while (s.fillTimes.length && s.fillTimes[0] < cut) s.fillTimes.shift();
    }
  }

  /** The mid each book is marked at (CITADEL's is `horizon` behind). */
  markMid(k: ModeKey) { return k === "cit" ? (this.citClock != null ? this.top.midAt(this.citClock) : null) : midOf(this.book); }
  /** Fills per second over the last 10 seconds of data. */
  fps(k: ModeKey) { return this.modes[k].fillTimes.length / 10; }
  /** P&L pace per hour since the mode started. */
  pace(k: ModeKey) { const s = this.modes[k], now = (k === "cit" ? this.citClock : this.clock) ?? 0, h = now - (s.start ?? now); return h > 5000 ? s.pnl / (h / 36e5) : 0; }
  /** Markout at MARKOUTS[j] in bp of notional (positive = the price moved our way after we traded). */
  markoutBp(k: ModeKey, j: number) { const s = this.modes[k]; return s.mkN[j] > 0 ? s.mk[j] / s.mkN[j] * 1e4 : null; }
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
