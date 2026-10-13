// Live data shared by the terminal (/) and auxiliary (/aux) views.
import type { Bar } from "./charts";

export type Obj = Record<string, any>;
export type Range = "1D" | "1W" | "1M" | "3M" | "6M" | "1Y" | { from: string; to: string };
export const RANGES: Range[] = ["1D", "1W", "1M", "3M", "6M", "1Y"];
export const FEATURE_LABELS = ["RET 1D", "MOM 5D", "MOM 20D", "VOL 20D", "VS SMA20"];
export const FEATURE_NAMES = ["Previous day", "5-day momentum", "20-day momentum", "20-day volatility", "vs 20-day average"];
export const THRESHOLD = 0.001;

// Eastern-time formatting regardless of the viewer's time zone
const etf = new Intl.DateTimeFormat("en-US", {
  timeZone: "America/New_York", year: "numeric", month: "2-digit", day: "2-digit",
  hour: "2-digit", minute: "2-digit", second: "2-digit", weekday: "short", hourCycle: "h23",
});
export function et(d: Date) {
  const p: Obj = {};
  for (const x of etf.formatToParts(d)) p[x.type] = x.value;
  return { date: `${p.year}-${p.month}-${p.day}`, hm: `${p.hour}:${p.minute}`, hms: `${p.hour}:${p.minute}:${p.second}`,
    min: +p.hour * 60 + +p.minute, wd: p.weekday, md: `${+p.month}/${+p.day}`, month: +p.month };
}
const MONTHS = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
export const isoDay = (d: Date) => d.toISOString().slice(0, 10);
const addDays = (s: string, n: number) => { const d = new Date(s + "T12:00:00Z"); d.setUTCDate(d.getUTCDate() + n); return isoDay(d); };

export const fmtNum = (v: number, d = 2) => (v ?? 0).toLocaleString("en-US", { minimumFractionDigits: d, maximumFractionDigits: d });
export const signed = (v: number, d = 2) => { const r = +(+v || 0).toFixed(d); return (r > 0 ? "+" : r < 0 ? "−" : "") + fmtNum(Math.abs(r), d); };
export const money = (v: number, d = 2) => (v < 0 ? "−" : "") + "$" + fmtNum(Math.abs(v || 0), d);
export const tone = (v: number) => (v > 0 ? "up" : v < 0 ? "down" : "dim");
export const esc = (s: any) => String(s ?? "").replace(/[&<>"']/g, c => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]!));

async function getJSON(url: string) {
  const r = await fetch(url, { cache: "no-store" });
  if (!r.ok) throw new Error(`${url} → HTTP ${r.status}`);
  return r.json();
}
export const getStatus = () => getJSON("/api/status");
export const getEquity = (days?: number) => getJSON("/api/equity" + (days ? `?days=${days}` : ""));
export const equityDays = (range: string) => ({ "1D": 2, "1W": 8, "1M": 32 } as Record<string, number>)[range];

// Quotes: price, reference close for the change, and today's bar if any.
export type Quote = { px: number; ref: number; t: Date | null };
export async function getQuotes(): Promise<Record<string, Quote>> {
  const snap = await getJSON("/api/quotes");
  const today = et(new Date()).date, out: Record<string, Quote> = {};
  for (const [s, v] of Object.entries<any>(snap)) {
    const day = v.dailyBar, prev = v.prevDailyBar;
    const sameDay = day && et(new Date(day.t)).date === today;
    const px = v.latestTrade?.p ?? day?.c;
    if (px == null) continue;
    out[s] = { px, ref: sameDay ? prev?.c ?? day.o : day?.c ?? px, t: v.latestTrade ? new Date(v.latestTrade.t) : null };
  }
  return out;
}

const toBars = (raw: any[]): Bar[] => (raw || []).map(b => ({ t: new Date(b.t), o: b.o, h: b.h, l: b.l, c: b.c, v: b.v }));
export async function getBars(symbol: string, tf: string, start: string, end: string): Promise<Bar[]> {
  const q = new URLSearchParams({ symbol, tf, start, end });
  return toBars((await getJSON("/api/bars?" + q)).bars);
}
const regular = (b: Bar) => { const m = et(b.t).min; return m >= 570 && m < 960; };

// Bars plus axis formatting for a chart range.
export type View = { bars: Bar[]; kind: "intra" | "week" | "daily"; vwap: boolean; title: string;
  label: (b: Bar, i: number, full?: boolean) => string; tickAt: ((b: Bar, i: number, a: Bar[]) => boolean) | null };
export async function loadView(symbol: string, range: Range): Promise<View> {
  const today = et(new Date()).date;
  if (range === "1D") {
    const all = (await getBars(symbol, "5Min", addDays(today, -6), today)).filter(regular);
    const last = all.length ? et(all[all.length - 1].t).date : today;
    return { bars: all.filter(b => et(b.t).date === last), kind: "intra", vwap: true, title: `5-MIN · ${last === today ? "TODAY" : last}`,
      label: b => et(b.t).hm, tickAt: (b, i) => i === 0 || et(b.t).min % 60 === 30 };
  }
  if (range === "1W") {
    const all = (await getBars(symbol, "30Min", addDays(today, -10), today)).filter(regular);
    const days = [...new Set(all.map(b => et(b.t).date))].slice(-5);
    return { bars: all.filter(b => days.includes(et(b.t).date)), kind: "week", vwap: false, title: "30-MIN · 5 SESSIONS",
      label: (b, i, full) => { const e = et(b.t); return `${e.wd} ${e.md}` + (full ? ` ${e.hm}` : ""); },
      tickAt: (b, i, a) => i === 0 || et(b.t).date !== et(a[i - 1].t).date };
  }
  let start: string, end = today, keep = Infinity, title: string;
  if (typeof range === "object") { start = range.from; end = range.to; title = `DAILY · ${range.from} → ${range.to}`; }
  else {
    keep = { "1M": 22, "3M": 63, "6M": 126, "1Y": 252 }[range]!;
    start = addDays(today, -Math.ceil(keep * 1.5) - 7); title = `DAILY · ${range}`;
  }
  const bars = (await getBars(symbol, "1Day", start, end)).slice(-keep);
  const long = bars.length > 45;
  return { bars, kind: "daily", vwap: false, title,
    label: (b, i, full) => { const e = et(b.t); return full ? e.date : long ? MONTHS[e.month - 1] : `${MONTHS[e.month - 1]} ${+e.date.slice(8)}`; },
    tickAt: long ? (b, i, a) => i > 0 && et(b.t).month !== et(a[i - 1].t).month : null };
}

// Fold a live trade price into the latest bar so the chart moves between refreshes.
export function applyQuote(view: View | null, q: Quote | undefined) {
  if (!view || !q || !view.bars.length) return false;
  const b = view.bars[view.bars.length - 1];
  const sameDay = et(b.t).date === et(new Date()).date;
  if (!sameDay || (q.t && q.t < b.t)) return false;
  b.c = q.px; b.h = Math.max(b.h, q.px); b.l = Math.min(b.l, q.px);
  return true;
}

// Bot fills drawn on the chart: bar containing the fill time (or same session for daily bars).
export function fillMarkers(view: View, fills: Obj[], symbol: string) {
  const out: Obj[] = [];
  for (const f of fills || []) {
    if (f.strategy !== "ml" || f.symbol !== symbol || !f.time) continue;
    const t = new Date(f.time); let idx = -1;
    if (view.kind === "daily") idx = view.bars.findIndex(b => et(b.t).date === et(t).date);
    else view.bars.forEach((b, i) => { if (b.t <= t && et(b.t).date === et(t).date) idx = i; });
    if (idx >= 0) out.push({ i: idx, side: f.side === "buy" ? "B" : "S", label: `${f.side === "buy" ? "B" : "S"} ${f.qty}` });
  }
  return out;
}

// Contribution of each standardized feature to the score, from the active model.
export function breakdown(model: Obj, features: Obj | number[]) {
  const x = Array.isArray(features) ? features : (model.features as string[]).map(k => features[k]);
  const parts = x.map((xi: number, k: number) => {
    const z = (xi - model.mean[k]) / model.std[k];
    return { k, x: xi, z, w: model.coef[k + 1], c: z * model.coef[k + 1] };
  });
  return { parts, intercept: model.coef[0], score: model.coef[0] + parts.reduce((a, p) => a + p.c, 0) };
}

// Daily ML decisions for one symbol, with the realised label return (next open → following open).
export function decisionHistory(decisions: Obj[], daily: Bar[], symbol: string, limit = 10) {
  const bySession = new Map<string, Obj>();
  for (const d of decisions || []) {
    if (d.strategy !== "ml" || d.symbol !== symbol || !d.cutoff || d.output?.score == null) continue;
    if (!bySession.has(d.cutoff)) bySession.set(d.cutoff, d);
  }
  const idx = new Map(daily.map((b, i) => [et(b.t).date, i]));
  return [...bySession.values()].slice(0, limit).map(d => {
    const i = idx.get(d.cutoff);
    const r = i != null && daily[i + 2] ? daily[i + 2].o / daily[i + 1].o - 1 : null;
    return { session: d.cutoff, score: d.output.score as number, buy: d.output.score > THRESHOLD, r };
  });
}

// Equity history grouped by strategy, cut to a range.
export function equitySeries(points: Obj[], range: "1D" | "1W" | "1M" | "ALL") {
  const now = Date.now(), span = { "1D": 1, "1W": 7, "1M": 31, ALL: Infinity }[range] * 864e5;
  const by: Record<string, Map<number, number>> = {};
  for (const p of points || []) { const t = Date.parse(p.t); if (now - t <= span) (by[p.s] ||= new Map()).set(t, +p.e); }
  // The bot's timestamps are the x axis; other books are matched by timestamp (null where a book has no point,
  // e.g. a book added later), so a new book never truncates the history of the others.
  const times = [...(by.ml || new Map()).keys()].sort((a, b) => a - b);
  const out: Record<string, any> = { dates: times.map(t => new Date(t)), ml: [], rule: [], benchmark: [] };
  for (const [k, m] of Object.entries(by)) {
    // Exact timestamp match, else the nearest point within 90 s (books written in a slightly later write).
    const ts = [...m.keys()].sort((a, b) => a - b);
    let j = 0;
    const vals = times.map(t => {
      if (m.has(t)) return m.get(t)!;
      while (j + 1 < ts.length && ts[j + 1] <= t) j++;
      const c = [ts[j], ts[j + 1]].filter(x => x != null && Math.abs(x - t) <= 90e3).sort((a, b) => Math.abs(a - t) - Math.abs(b - t))[0];
      return c != null ? m.get(c)! : null;
    });
    out[k] = vals.some(v => v != null) ? vals : [];
  }
  return out as { dates: Date[]; ml: number[]; rule: number[]; benchmark: number[]; [k: string]: any };
}

// Day-mode slot decisions for one symbol, scored against the next 30 minutes of 5-minute bars.
export function slotHistory(decisions: Obj[], intra: Bar[], symbol: string, limit = 10) {
  return (decisions || []).filter(d => d.strategy === "ml" && d.symbol === symbol && d.output?.score != null).slice(0, limit).map(d => {
    const t = new Date(d.time);
    const i = intra.findIndex(b => b.t > t);
    const r = i >= 0 && intra[i + 6] && et(intra[i].t).date === et(intra[i + 6].t).date ? intra[i + 6].o / intra[i].o - 1 : null;
    return { session: `${et(t).md} ${d.slot || et(t).hm}`, score: d.output.score as number, buy: d.action === "BUY" || d.action === "HOLD", action: d.action as string, r };
  });
}

// Next decision time: day mode's first slot is 15 minutes after the open.
export function nextDecision(st: Obj | null): Date | null {
  const n = st?.calendar?.next ? new Date(st.calendar.next) : null;
  if (!n || !isDay(st)) return n;
  const open = st!.calendar.open_at ? new Date(st!.calendar.open_at) : null;
  return open && n.getTime() - open.getTime() < 15 * 6e4 ? new Date(open.getTime() + 15 * 6e4) : n;
}

export async function control(action: string, token: string) {
  const r = await fetch("/api/control", { method: "POST", headers: { "Content-Type": "application/json", "X-Lab-Token": token }, body: JSON.stringify({ action }) });
  if (!r.ok) throw new Error(r.status === 401 ? "Control token rejected" : `Control failed (${r.status})`);
}
export const store = {
  get: (k: string) => { try { return localStorage.getItem(k) || ""; } catch { return ""; } },
  set: (k: string, v: string) => { try { localStorage.setItem(k, v); } catch { /* storage unavailable */ } },
};
export const isDay = (st: Obj | null) => st?.mode === "day";
// Books present for this mode. Day mode: the real bot first, the SPY benchmark last, and every simulated book the
// engine reports in books_meta in between (falling back to whatever portfolios exist when books_meta is absent).
// Daily mode adds the trend rule.
// `note`: why a simulated book is sitting flat (e.g. Patient without its model's q995 threshold), else "".
export type Book = { key: string; id: string; name: string; p: Obj; sim: boolean; desc: string; note: string };
const DAY_NAMES: Obj = { ml: "Day bot", random: "Random picks", benchmark: "SPY hold" };
export const books = (st: Obj): Book[] => {
  if (!isDay(st)) return [
    { key: "ml", id: "ML RIDGE", name: "ML Ridge", p: st.portfolios?.ml || {}, sim: false, desc: "", note: "" },
    { key: "rule", id: "TREND RULE", name: "Trend rule", p: st.portfolios?.rule || {}, sim: true, desc: "", note: "" },
    { key: "benchmark", id: "BUY & HOLD", name: "Buy & hold", p: st.portfolios?.benchmark || {}, sim: true, desc: "", note: "" }];
  const meta: Obj[] = Array.isArray(st.books_meta) ? st.books_meta : [];
  const keys = meta.length ? meta.map(m => String(m.key)) : ["ml", "random", ...Object.keys(st.portfolios || {}).filter(k => !["ml", "random", "benchmark"].includes(k)), "benchmark"];
  const order = [...new Set(["ml", ...keys.filter(k => k !== "ml" && k !== "benchmark"), ...(keys.includes("benchmark") || st.portfolios?.benchmark ? ["benchmark"] : [])])];
  return order.filter(k => k === "ml" || st.portfolios?.[k]).map(k => {
    const m = meta.find(x => x.key === k) || {}, name = String(m.name || DAY_NAMES[k] || k), p = st.portfolios?.[k] || {};
    const note = String(p.note || ""), desc = String(m.description || "");
    return { key: k, id: name.toUpperCase(), name, p, sim: m.simulated ?? k !== "ml", desc: note ? `${desc} · FLAT: ${note}` : desc, note };
  });
};
// Book colors: fixed for the three originals, then a muted, distinct palette in a stable order per key.
const BOOK_PALETTE = ["#e8a33d", "#4fb3e8", "#e06c9f", "#5fd4c4", "#d9d36a", "#8f9cff", "#ff8a5c", "#9bd46a"];
const paletteSlot: Record<string, number> = {};
export function bookColor(key: string, cssVar: (k: string) => string) {
  const fixed: Obj = { ml: cssVar("--up"), random: cssVar("--vwap"), benchmark: cssVar("--s-bh"), rule: cssVar("--s-rule") };
  if (fixed[key]) return fixed[key];
  if (paletteSlot[key] == null) paletteSlot[key] = Object.keys(paletteSlot).length;
  return BOOK_PALETTE[paletteSlot[key] % BOOK_PALETTE.length];
}
// Books hidden from the equity chart (click a legend entry to toggle); remembered per browser.
export function hiddenBooks(): Set<string> {
  try { return new Set(JSON.parse(store.get("tl-hidden-books") || "[]")); } catch { return new Set(); }
}
export function saveHiddenBooks(h: Set<string>) { store.set("tl-hidden-books", JSON.stringify([...h])); }
// Symbols to show: the scanner's list for today (plus held names) when the bot scans, otherwise everything it scores.
export function universeOf(st: Obj): string[] {
  const held = positionsOf(st.portfolios?.ml || {}).map(p => p.symbol);
  const scanned: string[] = st.universe_today?.symbols || [];
  const base = scanned.length ? scanned : Object.keys(st.signals?.signals || {}).length ? Object.keys(st.signals.signals) : (st.model?.universe || ["SPY", "QQQ", "IWM", "DIA", "TLT"]);
  return [...new Set([...base, ...held])];
}
export const threshold = (st: Obj | null) => +(st?.signals?.threshold ?? st?.model?.threshold ?? THRESHOLD);
export const featureLabel = (st: Obj | null, k: number, long = false) =>
  isDay(st) ? String(st?.model?.features?.[k] ?? `F${k}`).replace(/_/g, " ").toUpperCase() : (long ? FEATURE_NAMES : FEATURE_LABELS)[k];
// Positions as a list for any book (ML uses Alpaca's array, shadow books use a symbol map)
export function positionsOf(p: Obj): Obj[] {
  if (Array.isArray(p.positions)) return p.positions.map((x: Obj) => ({ symbol: x.symbol, qty: +x.qty, avg: +x.avg_entry_price, px: +x.current_price }));
  return Object.entries<Obj>(p.positions || {}).map(([symbol, x]) => ({ symbol, qty: +x.qty, avg: +(x.cost ?? x.avg ?? 0), px: +(x.price ?? 0) })).filter(x => x.qty > 0);
}

// Polls `fn` every `focusedMs` while the window has focus, every `blurredMs` while visible but unfocused, and not at
// all while the page is hidden (minimized, other tab/desktop). Refreshes immediately when the page becomes visible.
export function poll(fn: () => unknown, focusedMs: number, blurredMs = focusedMs * 3) {
  let timer: ReturnType<typeof setTimeout> | undefined, last = Date.now(), running = false;
  const every = () => (document.hasFocus() ? focusedMs : blurredMs);
  const schedule = () => {
    clearTimeout(timer);
    if (document.visibilityState === "hidden") return;
    timer = setTimeout(tick, Math.max(0, every() - (Date.now() - last)));
  };
  const tick = async () => {
    if (running) return;
    running = true; last = Date.now();
    try { await fn(); } catch { /* each caller handles its own errors */ }
    running = false; schedule();
  };
  document.addEventListener("visibilitychange", () => {
    if (document.visibilityState !== "visible") { clearTimeout(timer); return; }
    if (Date.now() - last >= Math.min(every(), 2000)) tick(); else schedule();
  });
  window.addEventListener("focus", schedule);
  window.addEventListener("blur", schedule);
  schedule();
}

// Readable label for a client order id (the full id goes in a tooltip). Stock ids look like day-<session>-<slot>-<SYM>-<tag>
// or day-<session>-flat<minute>-<SYM>; crypto ids look like cx-<slot key>-<PAIR>-<b|s>.
export function shortOrderId(id: string): string {
  const hm = (m: number) => `${String(Math.floor(m / 60)).padStart(2, "0")}:${String(m % 60).padStart(2, "0")}`;
  const tags: Record<string, string> = { b: "entry", t: "short", x: "exit", s: "exit", h: "hold" };
  let m = id.match(/^day-\d{4}-\d\d-\d\d-(\d+)-[A-Z.]+-(\w)$/);
  if (m) return `slot ${hm(585 + 15 * +m[1])} ${tags[m[2]] || m[2]}`;
  m = id.match(/^day-\d{4}-\d\d-\d\d-flat(\d+)-[A-Z.]+$/);
  if (m) return `flatten ${hm(+m[1])}`;
  m = id.match(/^cx-(.+)-[A-Z0-9]+-(b|s)$/);
  if (m) return `${m[1].replace(/^\d{4}-/, "").slice(-11)} ${m[2] === "b" ? "entry" : "exit"}`;
  return id.length > 14 ? "…" + id.slice(-13) : id;
}
