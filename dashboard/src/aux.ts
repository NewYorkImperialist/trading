// Auxiliary monitor: trading-app view of the same live data.
import { candles, equity, spark } from "./charts";
import {
  RANGES, et, fmtNum as f, signed as sg, money, tone as cl, esc, getStatus, getEquity, equityDays, getQuotes, getBars,
  loadView, applyQuote, fillMarkers, breakdown, decisionHistory, slotHistory, equitySeries, books, positionsOf, isDay, threshold, featureLabel, nextDecision, universeOf,
  type Obj, type Range, type View, type Quote,
} from "./live";
import type { Bar } from "./charts";

const css = getComputedStyle(document.documentElement), v = (k: string) => css.getPropertyValue(k).trim();
const COLORS = { up: v("--up"), down: v("--down"), grid: "#1a1d23", axis: "#7f8592", axisLine: "#23272f", cross: "#7f8592",
  crossTag: "#2a2f38", crossText: "#f4f5f7", tagText: "#fff", sma: v("--sma"), vwap: v("--vwap") };
const FONT = "Barlow";
const NAMES: Record<string, string> = { SPY: "SPDR S&P 500 ETF", QQQ: "Invesco QQQ Trust", IWM: "iShares Russell 2000", DIA: "SPDR Dow Jones", TLT: "iShares 20+ Yr Treasury",
  XLK: "Technology Select", XLF: "Financial Select", XLE: "Energy Select", XLV: "Health Care Select", XLY: "Consumer Discretionary", XLP: "Consumer Staples",
  XLI: "Industrial Select", XLU: "Utilities Select", XLB: "Materials Select", XLRE: "Real Estate Select", XLC: "Communication Services",
  AAPL: "Apple", MSFT: "Microsoft", NVDA: "NVIDIA", AMZN: "Amazon", META: "Meta Platforms", GOOGL: "Alphabet", TSLA: "Tesla", AMD: "Advanced Micro Devices",
  AVGO: "Broadcom", JPM: "JPMorgan Chase", NFLX: "Netflix", COST: "Costco", LLY: "Eli Lilly", UNH: "UnitedHealth", XOM: "Exxon Mobil" };
const $ = (id: string) => document.getElementById(id)!;
const fs = () => parseFloat(getComputedStyle(document.body).fontSize) * .92;
const muted = (s: string) => s.charAt(0) + s.slice(1).toLowerCase();

let st: Obj | null = null, quotes: Record<string, Quote> = {}, eqPoints: Obj[] = [];
let universe: string[] = [], sel = "", range: Range = "1D", eqRange: "1D" | "1W" | "1M" | "ALL" = "1D", tab = "pos";
let view: View | null = null, viewKey = "";
const daily: Record<string, Bar[]> = {};
const intraSpark: Record<string, number[]> = {};

const opts: Obj = { colors: COLORS, font: FONT, fontSize: fs(), sma: 20, vwap: true, axisW: 72, markers: [], emptyText: "Loading",
  timeLabel: (b: Bar, i: number, full: boolean) => view ? view.label(b, i, full) : "",
  onHover: (b: Bar) => renderHead(b) };
const chart = candles($("candles") as any, [], opts);

async function loadChart(force = false) {
  if (!sel) return;
  const key = JSON.stringify([sel, range]);
  if (!force && key === viewKey && view) return;
  try {
    const next = await loadView(sel, range);
    if (JSON.stringify([sel, range]) !== key) return;
    view = next; viewKey = key; opts.emptyText = "No bars in range";
    if (range === "1D") intraSpark[sel] = next.bars.map(b => b.c);
  } catch {
    view = null; viewKey = key; opts.emptyText = st?.mode === "demo" ? "No market data in demo mode" : "Market data unavailable";
  }
  drawChart();
}
function drawChart() {
  opts.fontSize = fs(); opts.vwap = !!view?.vwap; opts.tickAt = view?.tickAt; opts.prevClose = quotes[sel]?.ref;
  opts.markers = view ? fillMarkers(view, st?.fills, sel).map(m => ({ ...m, label: (m.side === "B" ? "Buy " : "Sell ") + m.label.split(" ")[1] })) : [];
  $("vwapLeg").style.display = view?.vwap ? "" : "none";
  $("chartTitle").textContent = view ? muted(view.title) : "";
  chart.setData(view?.bars || []);
  if (!view?.bars.length) renderHead();
  document.querySelectorAll<HTMLElement>("#tfButtons button").forEach(b => b.classList.toggle("on", b.dataset.r === range));
  document.querySelectorAll<HTMLElement>(".wl-row").forEach(r => r.classList.toggle("sel", r.dataset.s === sel));
}

function renderHead(b?: Bar) {
  const q = quotes[sel], bar = b || view?.bars[view.bars.length - 1];
  const ch = q ? q.px - q.ref : 0;
  $("symhead").innerHTML = `<div><div class="t">${esc(sel)}</div><div class="n">${esc(NAMES[sel] || "")}</div></div>
    <div class="price">${q ? f(q.px) : "—"}</div><div class="chg ${cl(ch)}">${q ? `${sg(ch)} (${sg(ch / q.ref * 100)}%)` : ""}</div>
    ${bar ? `<div class="ohlc"><span>O<b>${f(bar.o)}</b></span><span>H<b>${f(bar.h)}</b></span><span>L<b>${f(bar.l)}</b></span><span>C<b>${f(bar.c)}</b></span>
      <span>Vol<b>${(bar.v / 1e6).toFixed(2)}M</b></span><span>${esc(view?.label(bar, 0, true) || "")}</span></div>` : ""}`;
}

function renderWatch() {
  if (!st) return;
  const sig = st.signals?.signals || {}, thr = threshold(st);
  $("watch").innerHTML = universe.map(s => {
    const q = quotes[s], ch = q ? q.px - q.ref : 0, sc = sig[s]?.score;
    const line = intraSpark[s]?.length > 1 ? intraSpark[s] : (daily[s] || []).slice(-20).map(b => b.c);
    return `<div class="wl-row ${s === sel ? "sel" : ""}" data-s="${esc(s)}">
      <span class="wl-sym">${esc(s)}</span><span class="wl-px">${q ? f(q.px) : "—"}</span>
      <span class="wl-name">${esc(NAMES[s] || "")}</span><span class="wl-ch ${cl(ch)}">${q ? sg(ch / q.ref * 100) + "%" : ""}</span>
      <div class="wl-spark">${line.length > 1 ? spark(line, 150, 22, COLORS.up, COLORS.down) : "<span></span>"}
        <span class="sig ${sc > thr ? "buy" : "cash"} cond">${sc == null ? "—" : sc > thr ? (isDay(st) ? "Pick" : "Buy") : isDay(st) ? "—" : "Cash"}</span></div></div>`;
  }).join("");
  document.querySelectorAll<HTMLElement>(".wl-row").forEach(r => r.onclick = () => { sel = r.dataset.s!; renderWatch(); renderSignal(); loadChart(); });
}

function renderSignal() {
  if (!st) return;
  const s = st.signals?.signals?.[sel], model = st.model;
  if (!s || !model?.mean) {
    $("signal").innerHTML = `<div class="ph" style="padding:12px 0 6px"><h3 class="cond">Model signal · ${esc(sel)}</h3></div>
      <div class="muted">No signal yet. The first one is computed at the next decision slot during market hours.</div>`;
    return;
  }
  const lim = .0025, pos = (x: number) => 50 + Math.max(-1, Math.min(1, x / lim)) * 50;
  const b = breakdown(model, s.features), mx = Math.max(...b.parts.map(p => Math.abs(p.c)), 1e-9);
  const thr = threshold(st), buy = s.score > thr;
  $("signal").innerHTML = `<div class="ph" style="padding:12px 0 6px"><h3 class="cond">Model signal · ${esc(sel)}</h3><span class="muted" style="font-size:.82em">latest decision</span></div>
    <div class="bigv ${s.score > 0 ? "up" : "down"}">${sg(s.score * 100, 3)}%</div><div class="muted">predicted ${isDay(st) ? "next 30-minute" : "next-session"} return</div>
    <div class="meter"><div class="bar" style="left:${Math.min(50, pos(s.score))}%;width:${Math.abs(pos(s.score) - 50)}%;background:${s.score >= 0 ? "var(--up)" : "var(--down)"}"></div>
      <div class="zero"></div><div class="mk" style="left:${pos(thr)}%" title="Threshold"></div></div>
    <div class="scale"><span>−0.25%</span><span>0</span><span>${isDay(st) ? "pick" : "buy"} at ${sg(thr * 100, 3)}%</span><span>+0.25%</span></div>
    <div class="verdict"><span class="muted">Decision</span><b style="color:${buy ? "var(--accent)" : "var(--muted)"}">${buy ? (isDay(st) ? "CANDIDATE · TOP 5 GET 10%" : "BUY · UP TO 20%") : "STAY IN CASH"}</b></div>
    <div class="contrib">${b.parts.map(p => { const w = Math.abs(p.c) / mx * 50; return `<span class="muted">${featureLabel(st, p.k, true)}</span>
      <span class="cbar"><span style="left:${p.c >= 0 ? 50 : 50 - w}%;width:${w}%;background:${p.c >= 0 ? "var(--up)" : "var(--down)"}"></span><em></em></span>
      <span class="${cl(p.c)}" style="text-align:right">${sg(p.c * 1e4, 1)}bp</span>`; }).join("")}</div>`;
}

// Equity card + standings
const eqOpts: Obj = { tipLabel: (d: Date) => `${et(d).date} ${et(d).hm} ET`, colors: COLORS, font: FONT, fontSize: fs() * .9, axisW: 56, base: 10000, emptyText: "No snapshots yet",
  percent: true, dateLabel: (d: Date, span = 0) => span < 36 * 36e5 ? et(d).hm : et(d).md,
  onHover: (i: number) => renderMl(i) };
let eqSeries = equitySeries([], "ALL");
const eqChart = equity($("equity") as any, [{ values: [], color: COLORS.up }], [], eqOpts);
let eqBase: number | undefined;
function drawEquity() {
  if (!st) return; // the baseline comes from the bot's capital; wait for the first status
  eqSeries = equitySeries(eqPoints, eqRange); eqOpts.fontSize = fs() * .9;
  eqOpts.base = st?.capital || 10000;
  eqChart.set([{ values: eqSeries.ml, color: COLORS.up, name: isDay(st) ? "Day bot" : "ML ridge" }], eqSeries.dates);
  if (eqSeries.dates.length < 2) renderMl(-1);
}
function renderMl(i: number) {
  if (!st) return;
  const cap = st.capital || 10000, live = +st.portfolios?.ml?.equity || cap;
  document.querySelector(".right .card .cond")!.textContent = isDay(st) ? "Day bot · paper account" : "ML Ridge · paper account";
  const val = i >= 0 && eqSeries.ml[i] != null ? eqSeries.ml[i] : live;
  $("mlv").textContent = money(val);
  $("mlch").innerHTML = `<span class="${cl(val - cap)}">${sg(val - cap)} (${sg((val / cap - 1) * 100)}%)</span>
    <span class="muted" style="font-weight:400">${i >= 0 && eqSeries.dates[i] ? `${et(eqSeries.dates[i]).md} ${et(eqSeries.dates[i]).hm}` : "now"}</span>`;
}
function renderRace() {
  if (!st) return;
  const cap = st.capital || 10000, colors: Obj = { ml: COLORS.up, rule: v("--s-rule"), benchmark: v("--s-bh"), random: v("--vwap") };
  $("race").innerHTML = books(st).map(b => ({ ...b, e: +b.p.equity || cap, c: colors[b.key] || v("--accent") })).sort((a, b) => b.e - a.e).map((b, i) => {
    const t = b.e / cap - 1;
    return `<span class="rank">${i + 1}</span><span class="nm"><i style="background:${b.c}"></i>${b.name}</span><span class="hi">${money(b.e, 0)}</span><span class="${cl(t)}" style="font-weight:600">${sg(t * 100)}%</span>`;
  }).join("");
}

function renderTop() {
  if (!st) return;
  const ml = st.portfolios?.ml || {}, cap = st.capital || 10000, nav = +ml.equity || 0, last = +ml.last_equity || 0;
  $("nav").textContent = nav ? money(nav) : "—";
  $("navDay").innerHTML = nav && last ? `<span class="${cl(nav - last)}">${sg(nav - last)} (${sg((nav / last - 1) * 100)}%)</span>` : "—";
  $("cash").textContent = ml.cash != null ? money(+ml.cash) : "—";
  $("navTot").innerHTML = nav ? `<span class="${cl(nav - cap)}">${sg((nav / cap - 1) * 100)}%</span>` : "—";
  const open = !!st.calendar?.open;
  $("mkt").textContent = open ? "Market open" : "Market closed";
  ($("mktDot") as HTMLElement).style.background = open ? "var(--up)" : "var(--faint)";
  $("modeTag").textContent = st.mode === "demo" ? "demo · synthetic" : "Alpaca paper";
  const state = st.stop_orders ? ["New orders stopped", "down"] : st.paused ? ["Paused", "down"] : st.error ? ["Blocked", "down"] : ["Running", "up"];
  const age = (t: any) => t ? Math.max(0, Math.round((Date.now() - Date.parse(t)) / 1000)) + "s ago" : "—";
  const openOrders = (st.orders || []).filter((o: Obj) => !/fill|cancel|reject|expire/i.test(o.status || "")).length;
  $("sys").innerHTML = [
    ["Status", `<span class="${state[1]}">${state[0]}</span>`],
    ["Last check", age(st.updated)],
    ["Market data", st.data?.retrieved_at ? `IEX, ${age(st.data.retrieved_at)}` : "Awaiting first slot"],
    ["Next decision", (() => { const n = nextDecision(st); return n ? `${et(n).md} ${et(n).hm} ET` : "—"; })()],
    ["Open orders", String(openOrders)],
    ["Model", esc(st.model?.version?.split("-").pop() || "none")],
    ...(st.error ? [["Error", `<span class="down">${esc(st.error)}</span>`]] : []),
  ].map(([k, val]) => `<dt>${k}</dt><dd>${val}</dd>`).join("");
}

const tabs: Record<string, () => string> = {
  pos: () => {
    const ml = st!.portfolios?.ml || {}, nav = +ml.equity || st!.capital || 10000, pos = positionsOf(ml);
    return `<table><thead><tr><th>Symbol</th><th>Shares</th><th>Avg cost</th><th>Last</th><th>Market value</th><th>Weight</th><th>Today</th><th>Unrealized</th></tr></thead><tbody>` +
      pos.map(p => {
        const q = quotes[p.symbol], px = q?.px ?? p.px, mv = px * p.qty, pl = (px - p.avg) * p.qty, d = q ? (q.px - q.ref) * p.qty : 0;
        return `<tr><td class="tsym">${esc(p.symbol)}</td><td>${p.qty}</td><td>${f(p.avg)}</td><td class="hi">${f(px)}</td><td>${money(mv)}</td>
          <td>${(mv / nav * 100).toFixed(1)}%</td><td class="${cl(d)}">${sg(d)}</td><td class="${cl(pl)}">${sg(pl)} (${sg((px / p.avg - 1) * 100)}%)</td></tr>`;
      }).join("") + `<tr><td class="tsym">Cash</td><td></td><td></td><td></td><td>${money(+ml.cash || 0)}</td><td>${((+ml.cash || 0) / nav * 100).toFixed(1)}%</td><td></td><td></td></tr></tbody></table>`;
  },
  ord: () => {
    const fills = (st!.fills || []).filter((x: Obj) => x.strategy === "ml"), orders = st!.orders || [];
    if (!orders.length) return `<div class="muted" style="padding:14px 16px">No orders yet.</div>`;
    return `<table><thead><tr><th>Time</th><th>Side</th><th>Symbol</th><th>Qty</th><th>Fill price</th><th>Amount</th><th>Status</th></tr></thead><tbody>` +
      orders.slice(0, 30).map((o: Obj) => {
        const fill = fills.find((x: Obj) => x.symbol === o.symbol && x.side === o.side), t = o.created_at || o.time || fill?.time;
        return `<tr><td class="muted">${t ? `${et(new Date(t)).md} ${et(new Date(t)).hms}` : "—"}</td><td class="${o.side === "buy" ? "up" : "down"}" style="font-weight:600">${o.side === "buy" ? "Buy" : "Sell"}</td>
          <td class="tsym">${esc(o.symbol)}</td><td>${esc(o.qty)}</td><td>${fill ? f(+fill.price) : "—"}</td><td>${fill ? money(+fill.price * +fill.qty) : "—"}</td><td>${esc(o.status)}</td></tr>`;
      }).join("") + `</tbody></table>`;
  },
  dec: () => {
    const rows: any[] = isDay(st)
      ? (st!.decisions || []).filter((d: Obj) => d.output?.score != null).slice(0, 60).map((d: Obj) => ({ s: d.symbol, session: `${et(new Date(d.time)).md} ${d.slot || ""}`, score: d.output.score, buy: d.action === "BUY" || d.action === "HOLD", action: d.action, r: null }))
      : universe.flatMap(s => decisionHistory(st!.decisions, daily[s] || [], s, 5).map(h => ({ s, ...h }))).sort((a, b) => b.session.localeCompare(a.session));
    if (!rows.length) return `<div class="muted" style="padding:14px 16px">No decisions recorded yet.</div>`;
    return `<table><thead><tr><th>Session</th><th>Symbol</th><th>Prediction</th><th>Threshold</th><th>Decision</th><th>Next day</th><th>Result</th></tr></thead><tbody>` +
      rows.map(h => `<tr><td class="muted">${esc(h.session)}</td><td class="tsym">${esc(h.s)}</td><td class="${cl(h.score)}">${sg(h.score * 100, 3)}%</td><td class="muted">${sg(threshold(st) * 100, 3)}%</td>
        <td style="color:${h.buy ? "var(--accent)" : h.action === "SELL" ? "var(--down)" : "var(--muted)"};font-weight:600">${h.action ? h.action.charAt(0) + h.action.slice(1).toLowerCase() : h.buy ? "Buy" : "Cash"}</td>
        <td class="${h.r == null ? "muted" : cl(h.r)}">${h.r == null ? "Pending" : sg(h.r * 100) + "%"}</td>
        <td class="${h.r == null || !h.buy ? "muted" : h.r > 0 ? "up" : "down"}">${h.r == null ? "…" : !h.buy ? "—" : h.r > 0 ? "Hit" : "Miss"}</td></tr>`).join("") + `</tbody></table>`;
  },
  perf: () => {
    const cap = st!.capital || 10000, test = st!.model?.test || {}, colors: Obj = { ml: COLORS.up, rule: v("--s-rule"), benchmark: v("--s-bh") };
    return `<table><thead><tr><th>Strategy</th><th>Live value</th><th>Live return</th><th>Max drawdown</th><th>Turnover</th><th>Backtest (test)</th><th>Backtest max DD</th></tr></thead><tbody>` +
      books(st!).map(b => {
        const e = +b.p.equity || cap, t = e / cap - 1, bt = isDay(st) ? null : test[b.key];
        return `<tr><td class="tsym"><span style="display:inline-block;width:8px;height:8px;background:${colors[b.key] || v("--accent")};margin-right:8px"></span>${b.name}</td><td>${money(e)}</td>
          <td class="${cl(t)}">${sg(t * 100)}%</td><td class="down">${sg((+b.p.drawdown || 0) * 100)}%</td><td>${f(+b.p.turnover || 0)}×</td>
          <td class="${bt ? cl(bt.return_pct) : ""}">${bt ? sg(bt.return_pct) + "%" : "—"}</td><td class="down">${bt ? sg(bt.drawdown_pct) + "%" : "—"}</td></tr>`;
      }).join("") + `</tbody></table>`;
  },
};
function renderTab() {
  if (!st) return;
  $("btab").innerHTML = tabs[tab]();
  document.querySelectorAll<HTMLElement>("#btabs button").forEach(b => b.classList.toggle("on", b.dataset.t === tab));
}
document.querySelectorAll<HTMLElement>("#btabs button").forEach(b => b.onclick = () => { tab = b.dataset.t!; renderTab(); });

// Range controls
$("tfButtons").innerHTML = RANGES.map(r => `<button data-r="${r}">${r}</button>`).join("");
document.querySelectorAll<HTMLElement>("#tfButtons button").forEach(b => b.onclick = () => { range = b.dataset.r as Range; loadChart(); });
const fromEl = $("from") as HTMLInputElement, toEl = $("to") as HTMLInputElement;
toEl.value = toEl.max = fromEl.max = et(new Date()).date;
fromEl.value = new Date(Date.now() - 62 * 864e5).toISOString().slice(0, 10);
$("go").onclick = () => { if (fromEl.value && toEl.value && fromEl.value <= toEl.value) { range = { from: fromEl.value, to: toEl.value }; loadChart(); } };
document.querySelectorAll<HTMLElement>("#eqr button").forEach(b => b.onclick = () => {
  eqRange = b.dataset.r as any; document.querySelectorAll("#eqr button").forEach(x => x.classList.toggle("on", x === b)); refreshEquity();
});

async function refreshStatus() {
  try {
    st = await getStatus();
    const next = universeOf(st!);
    if (next.join() !== universe.join()) {
      universe = next;
      if (!universe.includes(sel)) sel = universe.includes("QQQ") ? "QQQ" : universe[0];
      loadDaily(); loadChart();
    }
    renderTop(); renderWatch(); renderSignal(); renderRace(); renderMl(-1); renderTab(); drawChart();
    if (eqBase !== st!.capital) { eqBase = st!.capital; drawEquity(); }
  } catch (e: any) {
    $("sys").innerHTML = `<dt>Status</dt><dd class="down">Service unreachable</dd>`;
  }
}
async function refreshQuotes() {
  try {
    quotes = await getQuotes();
    if (applyQuote(view, quotes[sel])) chart.redraw(); else renderHead();
    renderWatch(); if (tab === "pos") renderTab();
  } catch { /* quotes optional */ }
}
async function loadDaily() {
  const end = et(new Date()).date, start = new Date(Date.now() - 50 * 864e5).toISOString().slice(0, 10);
  await Promise.all(universe.map(async s => { try { daily[s] = await getBars(s, "1Day", start, end); } catch { /* optional */ } }));
  renderWatch(); if (tab === "dec") renderTab();
}
async function refreshEquity() { try { eqPoints = (await getEquity(equityDays(eqRange))).points; drawEquity(); } catch { /* keep last */ } }

const clock = () => { $("clock").textContent = et(new Date()).hms; };
clock(); setInterval(clock, 1000);
refreshStatus(); refreshQuotes(); refreshEquity();
setInterval(refreshStatus, 5000);
setInterval(refreshQuotes, 3000);
setInterval(refreshEquity, 60000);
setInterval(() => loadChart(true), 30000);
setInterval(loadDaily, 600000);
window.addEventListener("resize", () => { opts.fontSize = fs(); eqOpts.fontSize = fs() * .9; });
