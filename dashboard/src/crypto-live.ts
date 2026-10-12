// Live data for the crypto views (served by the crypto bot under /api/crypto/*).
import type { Bar } from "./charts";
import { et, type Obj } from "./live";

export type CRange = "1H" | "1D" | "1W" | "1M" | "3M" | { from: string; to: string };
export const CRANGES: CRange[] = ["1H", "1D", "1W", "1M", "3M"];
export const DEFAULT_PAIRS = ["BTC/USD", "ETH/USD", "XRP/USD", "SOL/USD", "UNI/USD", "LINK/USD", "AVAX/USD", "LTC/USD", "DOT/USD", "AAVE/USD", "ADA/USD", "DOGE/USD", "BCH/USD"];
export const COIN_NAMES: Record<string, string> = { BTC: "Bitcoin", ETH: "Ethereum", XRP: "XRP", SOL: "Solana", UNI: "Uniswap", LINK: "Chainlink",
  AVAX: "Avalanche", LTC: "Litecoin", DOT: "Polkadot", AAVE: "Aave", ADA: "Cardano", DOGE: "Dogecoin", BCH: "Bitcoin Cash" };

// Book order, names and colors (CSS variables) for the race.
export const BOOKS = [
  { key: "slow", id: "SLOW BREAKOUT", name: "Slow breakout", color: "--up" },
  { key: "fast", id: "FAST MOMENTUM", name: "Fast momentum", color: "--fast" },
  { key: "random", id: "RANDOM PICKS", name: "Random picks", color: "--rand" },
  { key: "hold_btc", id: "HOLD BTC", name: "Hold BTC", color: "--btc" },
  { key: "hold_all", id: "HOLD ALL 13", name: "Hold all 13", color: "--all" },
];

export class NotRunning extends Error {}

async function getJSON(url: string) {
  let r: Response;
  try { r = await fetch(url, { cache: "no-store" }); } catch { throw new NotRunning("Service unreachable"); }
  if (r.status === 404 || r.status === 503) throw new NotRunning("Crypto bot not running yet");
  if (!r.ok) throw new Error(`${url} → HTTP ${r.status}`);
  return r.json();
}
export const getCStatus = () => getJSON("/api/crypto/status");
export const getCEquity = () => getJSON("/api/crypto/equity");
export async function getCQuotes(): Promise<Record<string, { px: number; ref24: number }>> { return getJSON("/api/crypto/quotes"); }

const toBars = (raw: any[]): Bar[] => (raw || []).map(b => ({ t: new Date(b.t), o: +b.o, h: +b.h, l: +b.l, c: +b.c, v: +b.v }));
export async function getCBars(symbol: string, tf: string, start: string, end: string): Promise<Bar[]> {
  const q = new URLSearchParams({ symbol, tf, start, end });
  return toBars((await getJSON("/api/crypto/bars?" + q)).bars);
}

const utcDay = (offsetDays = 0) => { const d = new Date(Date.now() + offsetDays * 864e5); return d.toISOString().slice(0, 10); };
const MONTHS = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

export type CView = { bars: Bar[]; daily: boolean; title: string; stepMs: number;
  label: (b: Bar, i: number, full?: boolean) => string; tickAt: ((b: Bar, i: number, a: Bar[]) => boolean) | null };

/** Bars and axis formatting for a crypto chart range (times shown in Eastern). */
export async function loadCView(symbol: string, range: CRange): Promise<CView> {
  const now = Date.now(), hm = (b: Bar) => et(b.t).hm;
  if (range === "1H") {
    const bars = (await getCBars(symbol, "1Min", utcDay(-1), utcDay(0))).filter(b => now - +b.t <= 60 * 6e4);
    return { bars, daily: false, title: "1-MIN · LAST HOUR", stepMs: 6e4, label: hm, tickAt: (b, i, a) => i > 0 && Math.floor(b.t.getUTCMinutes() / 10) !== Math.floor(a[i - 1].t.getUTCMinutes() / 10) };
  }
  if (range === "1D") {
    const bars = (await getCBars(symbol, "5Min", utcDay(-2), utcDay(0))).filter(b => now - +b.t <= 864e5);
    return { bars, daily: false, title: "5-MIN · LAST 24H", stepMs: 3e5, label: (b, i, full) => full ? `${et(b.t).md} ${hm(b)}` : hm(b),
      tickAt: (b, i, a) => i > 0 && b.t.getUTCHours() !== a[i - 1].t.getUTCHours() && b.t.getUTCHours() % 3 === 0 };
  }
  if (range === "1W") {
    const bars = (await getCBars(symbol, "1Hour", utcDay(-8), utcDay(0))).filter(b => now - +b.t <= 7 * 864e5);
    return { bars, daily: false, title: "1-HOUR · 7 DAYS", stepMs: 36e5, label: (b, i, full) => { const e = et(b.t); return full ? `${e.wd} ${e.md} ${e.hm}` : `${e.wd} ${e.md}`; },
      tickAt: (b, i, a) => i > 0 && et(b.t).date !== et(a[i - 1].t).date };
  }
  let start: string, end = utcDay(0), keep = Infinity, title: string;
  if (typeof range === "object") { start = range.from; end = range.to; title = `DAILY · ${range.from} → ${range.to}`; }
  else { keep = range === "1M" ? 30 : 90; start = utcDay(-(keep + 5)); title = `DAILY · ${range}`; }
  const bars = (await getCBars(symbol, "1Day", start, end)).slice(-keep);
  const long = bars.length > 45;
  return { bars, daily: true, title, stepMs: 864e5,
    label: (b, i, full) => { const d = b.t; return full ? d.toISOString().slice(0, 10) : long ? MONTHS[d.getUTCMonth()] : `${MONTHS[d.getUTCMonth()]} ${d.getUTCDate()}`; },
    tickAt: long ? (b, i, a) => i > 0 && b.t.getUTCMonth() !== a[i - 1].t.getUTCMonth() : null };
}

/** Fold a live price into the newest bar for intraday ranges. */
export function applyCQuote(view: CView | null, px: number | undefined) {
  if (!view || view.daily || px == null || !view.bars.length) return false;
  const b = view.bars[view.bars.length - 1];
  if (Date.now() - +b.t > view.stepMs * 2) return false;
  b.c = px; b.h = Math.max(b.h, px); b.l = Math.min(b.l, px);
  return true;
}

/** Trade-feed entries for one pair as chart markers: slow bot ▲/▼ in green/red, fast bot in amber. */
export function feedMarkers(view: CView, feed: Obj[], symbol: string, fastColor: string) {
  const out: Obj[] = [];
  const bars = view.bars;
  if (!bars.length) return out;
  const last = +bars[bars.length - 1].t + view.stepMs;
  for (const f of feed || []) {
    if (f.symbol !== symbol || !f.time || (f.book !== "slow" && f.book !== "fast")) continue;
    const t = +new Date(f.time);
    if (t < +bars[0].t || t > last) continue;
    let idx = 0;
    bars.forEach((b, i) => { if (+b.t <= t) idx = i; });
    const buy = f.side === "buy";
    out.push({ i: idx, side: buy ? "B" : "S", label: (f.book === "slow" ? "slow " : "fast ") + (buy ? "B" : "S"), color: f.book === "fast" ? fastColor : undefined });
  }
  return out;
}

/** Equity history grouped by book. */
export function cEquitySeries(points: Obj[], range: "1D" | "1W" | "1M" | "ALL") {
  const now = Date.now(), span = { "1D": 1, "1W": 7, "1M": 31, ALL: Infinity }[range] * 864e5;
  const by: Record<string, { t: Date; e: number }[]> = {};
  for (const p of points || []) if (now - Date.parse(p.t) <= span) (by[p.s] ||= []).push({ t: new Date(p.t), e: +p.e });
  const slow = by.slow || [];
  const n = slow.length;
  const out: Record<string, number[]> = {};
  for (const b of BOOKS) { const s = by[b.key] || []; out[b.key] = s.length >= n ? s.slice(s.length - n).map(p => p.e) : []; }
  return { dates: slow.map(p => p.t), series: out };
}

/** Fees shown in the leaderboard: actual broker fees, or simulated fees for shadow books. */
export function feesOf(book: Obj) {
  const paid = +book?.fees_paid || 0, sim = +book?.fees_simulated || 0;
  return paid > 0 ? { value: paid, sim: false } : { value: sim, sim: sim > 0 };
}

/** Price decimals for coins worth anywhere from $0.10 to $100k. */
export const dpOf = (p: number) => (p >= 100 ? 2 : p >= 1 ? 3 : p >= 0.1 ? 4 : 5);
export const base = (pair: string) => pair.split("/")[0];

export async function cControl(action: string, token: string) {
  const r = await fetch("/api/crypto/control", { method: "POST", headers: { "Content-Type": "application/json", "X-Lab-Token": token }, body: JSON.stringify({ action }) });
  if (!r.ok) throw new Error(r.status === 401 ? "Control token rejected" : r.status === 404 ? "Crypto bot not running yet" : `Control failed (${r.status})`);
}
