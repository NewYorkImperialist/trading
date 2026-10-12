// Second monitor, crypto mode: trading-app view of the crypto bots.
import "./crypto.css";
import { candles, equity } from "./charts";
import type { Bar } from "./charts";
import { et, fmtNum as f, signed as sg, money, tone as cl, esc, type Obj } from "./live";
import {
  CRANGES, DEFAULT_PAIRS, COIN_NAMES, BOOKS, NotRunning, getCStatus, getCEquity, getCQuotes, loadCView, applyCQuote, feedMarkers,
  cEquitySeries, feesOf, dpOf, base, type CRange, type CView,
} from "./crypto-live";
import { wireToggle } from "./mode";

document.title = "Trading Lab Aux · Crypto";
document.body.innerHTML = `
  <header class="top">
    <div class="brand"><i></i>TRADING LAB</div>
    <span class="modes"><button data-mode="stocks">Stocks</button><button data-mode="crypto">Crypto</button></span>
    <div class="stat"><span class="l">Slow breakout</span><span class="v" id="nav">—</span></div>
    <div class="stat"><span class="l">Last 24h</span><span class="v" id="navDay">—</span></div>
    <div class="stat"><span class="l">Fees paid</span><span class="v" id="fees">—</span></div>
    <div class="stat"><span class="l">Since start</span><span class="v" id="navTot">—</span></div>
    <span class="grow"></span>
    <span class="mkt"><b id="mktDot"></b><span id="mkt">Crypto · 24/7</span> · <span id="clock">--:--:--</span> ET</span>
    <a class="btn" href="/?mode=crypto" target="paperlab-main" style="text-decoration:none">Terminal ↗</a>
  </header>
  <div class="app">
    <aside class="col left">
      <div class="ph"><h3 class="cond">Coins</h3><span class="muted" style="font-size:.82em">7-day high radar</span></div>
      <div class="scroll" id="watch"></div>
    </aside>
    <section class="center">
      <div class="symhead" id="symhead"></div>
      <div class="chartbox">
        <div class="toolbar">
          <div class="legend" style="padding:0"><span><i style="background:var(--sma)"></i>7-day high</span><span><b class="up">▲</b> slow bot <b class="fastmark">▲</b> fast bot</span><span class="muted" id="chartTitle"></span></div>
          <div class="tfs"><span id="tfButtons" style="display:flex;gap:2px"></span>
            <span class="custom"><input type="date" id="from"><span>to</span><input type="date" id="to"><button id="go">Apply</button></span></div>
        </div>
        <div class="fill"><svg id="candles"></svg></div>
      </div>
      <div class="bottom">
        <div class="btabs" id="btabs">
          <button class="on" data-t="pos">Positions</button><button data-t="feed">Trade feed</button><button data-t="radar">Radar</button><button data-t="ord">Orders</button>
        </div>
        <div class="scroll" id="btab"></div>
      </div>
    </section>
    <aside class="col right scroll">
      <div class="card">
        <div class="ph" style="padding:12px 0 6px"><h3 class="cond">The race · from $1M</h3><span class="eqr" id="eqr"><button data-r="1D">1D</button><button data-r="1W">1W</button><button data-r="1M">1M</button><button data-r="ALL" class="on">All</button></span></div>
        <div class="eqbox" style="height:clamp(160px, 22vh, 300px)"><svg id="equity"></svg></div>
      </div>
      <div class="card">
        <div class="ph" style="padding:12px 0 6px"><h3 class="cond">Standings</h3><span class="muted" style="font-size:.82em">return · fees</span></div>
        <div class="race" id="race" style="grid-template-columns:auto 1fr auto auto auto"></div>
      </div>
      <div class="card">
        <div class="ph" style="padding:12px 0 6px"><h3 class="cond">System</h3><span class="muted" style="font-size:.82em">Alpaca crypto paper</span></div>
        <dl class="kv" id="sys"></dl>
      </div>
    </aside>
  </div>`;
wireToggle("aux", "crypto");

const css = getComputedStyle(document.documentElement), v = (k: string) => css.getPropertyValue(k).trim();
const COLORS = { up: v("--up"), down: v("--down"), grid: "#1a1d23", axis: "#7f8592", axisLine: "#23272f", cross: "#7f8592",
  crossTag: "#2a2f38", crossText: "#f4f5f7", tagText: "#fff", sma: v("--sma"), vwap: v("--vwap") };
const $ = (id: string) => document.getElementById(id)!;
const fs = () => parseFloat(getComputedStyle(document.body).fontSize) * .92;

let st: Obj | null = null, down = "", quotes: Record<string, { px: number; ref24: number }> = {}, eqPoints: Obj[] = [];
let pairs = DEFAULT_PAIRS.slice(), sel = "BTC/USD", range: CRange = "1D", eqRange: "1D" | "1W" | "1M" | "ALL" = "ALL", tab = "pos";
let view: CView | null = null, viewKey = "";

const opts: Obj = { colors: COLORS, font: "Barlow", fontSize: fs(), axisW: 80, markers: [], emptyText: "Loading", decimals: 2,
  timeLabel: (b: Bar, i: number, full: boolean) => view ? view.label(b, i, full) : "",
  onHover: (b: Bar) => renderHead(b) };
const chart = candles($("candles") as any, [], opts);

async function loadChart(force = false) {
  const key = JSON.stringify([sel, range]);
  if (!force && key === viewKey && view) return;
  try {
    const next = await loadCView(sel, range);
    if (JSON.stringify([sel, range]) !== key) return;
    view = next; viewKey = key; opts.emptyText = "No bars in range";
  } catch (e) {
    view = null; viewKey = key; opts.emptyText = e instanceof NotRunning ? "Crypto bot not running yet" : "Market data unavailable";
  }
  drawChart();
}
function drawChart() {
  const r = st?.radar?.[sel];
  const last = view?.bars[view.bars.length - 1]?.c ?? r?.px ?? 1;
  opts.fontSize = fs(); opts.tickAt = view?.tickAt; opts.decimals = dpOf(last);
  opts.refLine = r?.hi7 ? { value: +r.hi7, color: v("--sma"), label: "7-day high" } : null;
  opts.markers = view ? feedMarkers(view, st?.feed || [], sel, v("--fast")).map(m => ({ ...m, label: m.label.replace("slow ", "Slow ").replace("fast ", "Fast ").replace(/ B$/, " buy").replace(/ S$/, " sell") })) : [];
  $("chartTitle").textContent = view ? view.title.charAt(0) + view.title.slice(1).toLowerCase() : "";
  chart.setData(view?.bars || []);
  if (!view?.bars.length) renderHead();
  document.querySelectorAll<HTMLElement>("#tfButtons button").forEach(b => b.classList.toggle("on", b.dataset.r === range));
  document.querySelectorAll<HTMLElement>(".wl-row").forEach(row => row.classList.toggle("sel", row.dataset.p === sel));
}
function renderHead(b?: Bar) {
  const q = quotes[sel], r = st?.radar?.[sel] || {}, px = q?.px ?? r.px, ch = q && q.ref24 ? q.px / q.ref24 - 1 : r.ch24;
  const bar = b || view?.bars[view.bars.length - 1], dp = dpOf(px ?? bar?.c ?? 1);
  $("symhead").innerHTML = `<div><div class="t">${esc(sel)}</div><div class="n">${esc(COIN_NAMES[base(sel)] || "")}</div></div>
    <div class="price">${px != null ? f(+px, dp) : "—"}</div><div class="chg ${ch == null ? "muted" : cl(ch)}">${ch == null ? "" : sg(ch * 100) + "% · 24h"}</div>
    ${bar ? `<div class="ohlc"><span>O<b>${f(bar.o, dp)}</b></span><span>H<b>${f(bar.h, dp)}</b></span><span>L<b>${f(bar.l, dp)}</b></span><span>C<b>${f(bar.c, dp)}</b></span>
      ${r.hi7 ? `<span>7-day high<b>${f(+r.hi7, dpOf(+r.hi7))}</b></span><span>To high<b class="${r.dist >= 0 ? "up" : ""}">${sg(r.dist * 100)}%</b></span>` : ""}
      <span>${esc(view?.label(bar, 0, true) || "")}</span></div>` : ""}`;
}

function statusOf(r: Obj) {
  return r.status === "in_trade" ? ["In trade", "in"] : r.status === "near" ? ["Near", "near"] : r.status ? ["Watching", "watch"] : ["—", "watch"];
}
function renderWatch() {
  const radar = st?.radar || {};
  $("watch").innerHTML = pairs.map(p => {
    const r = radar[p] || {}, q = quotes[p], px = q?.px ?? r.px, ch = q && q.ref24 ? q.px / q.ref24 - 1 : r.ch24;
    const d = r.dist, w = d == null ? 0 : Math.min(100, Math.abs(d) / .15 * 100), [label, k] = statusOf(r);
    return `<div class="wl-row ${p === sel ? "sel" : ""}" data-p="${esc(p)}">
      <span class="wl-sym">${esc(base(p))}${r.fast ? ' <span class="fastmark">◆</span>' : ""}</span><span class="wl-px">${px != null ? f(+px, dpOf(+px)) : "—"}</span>
      <span class="wl-name">${esc(COIN_NAMES[base(p)] || "")}</span><span class="wl-ch ${ch == null ? "muted" : cl(ch)}">${ch == null ? "" : sg(ch * 100) + "%"}</span>
      <div class="wl-radar"><span class="bar"><i style="width:${d == null ? 0 : d >= 0 ? 100 : 100 - w}%;background:${d >= 0 ? v("--up") : d > -.03 ? v("--sma") : "#3a3f48"}"></i></span>
        <span class="st ${k}">${label}${d != null ? ` ${sg(d * 100, 1)}%` : ""}</span></div></div>`;
  }).join("");
  document.querySelectorAll<HTMLElement>(".wl-row").forEach(r => r.onclick = () => { sel = r.dataset.p!; renderWatch(); renderHead(); loadChart(); });
}

// Race + standings
const eqOpts: Obj = { tipLabel: (d: Date) => new Date(d).toLocaleString("en-US", { timeZone: "America/New_York", month: "numeric", day: "numeric", hour: "2-digit", minute: "2-digit", hour12: false }) + " ET", colors: COLORS, font: "Barlow", fontSize: fs() * .9, axisW: 64, base: 1e6, emptyText: "No history yet",
  percent: true, dateLabel: (d: Date, span = 0) => span < 36 * 36e5 ? et(d).hm : et(d).md };
const eqChart = equity($("equity") as any, [{ values: [], color: COLORS.up }], [], eqOpts);
function drawEquity() {
  const { dates, series } = cEquitySeries(eqPoints, eqRange);
  eqOpts.fontSize = fs() * .9; eqOpts.base = st?.capital || 1e6;
  eqChart.set(BOOKS.map(b => ({ values: series[b.key] || [], color: v(b.color), name: b.name })).filter((s, i) => i === 0 || s.values.length), dates);
}
function renderRace() {
  const cap = st?.capital || 1e6;
  const rows = BOOKS.map(b => ({ ...b, bk: st?.books?.[b.key] || {} })).map(b => ({ ...b, e: b.bk.equity != null ? +b.bk.equity : null, fees: feesOf(b.bk) }))
    .sort((a, b) => (b.e ?? -1) - (a.e ?? -1));
  $("race").innerHTML = rows.map((b, i) => {
    const t = b.e == null ? null : b.e / cap - 1;
    return `<span class="rank">${i + 1}</span><span class="nm"><i style="background:var(${b.color})"></i>${b.name}</span>
      <span class="hi">${b.e == null ? "—" : money(b.e, 0)}</span><span class="${t == null ? "muted" : cl(t)}" style="font-weight:600">${t == null ? "" : sg(t * 100) + "%"}</span>
      <span class="muted" title="${b.fees.sim ? "simulated fees" : "fees paid"}">${b.fees.value ? "−" + money(b.fees.value, 0) + (b.fees.sim ? " sim" : "") : ""}</span>`;
  }).join("");
}
function renderTop() {
  const slow = st?.books?.slow, cap = st?.capital || 1e6;
  $("nav").textContent = slow?.equity != null ? money(+slow.equity, 0) : "—";
  const fees = feesOf(slow || {});
  $("fees").textContent = slow ? money(fees.value, 0) + (fees.sim ? " (sim)" : "") : "—";
  $("navTot").innerHTML = slow?.equity != null ? `<span class="${cl(+slow.equity - cap)}">${sg((+slow.equity / cap - 1) * 100)}%</span>` : "—";
  const pts = eqPoints.filter(p => p.s === "slow"), now = Date.now(), ago = pts.filter(p => now - Date.parse(p.t) >= 864e5).pop() || pts[0];
  $("navDay").innerHTML = slow?.equity != null && ago ? `<span class="${cl(+slow.equity - +ago.e)}">${sg(+slow.equity - +ago.e, 0)} (${sg((+slow.equity / +ago.e - 1) * 100)}%)</span>` : "—";
  ($("mktDot") as HTMLElement).style.background = st ? (st.error ? "var(--down)" : "var(--up)") : "var(--faint)";
  const age = (t: any) => t ? Math.max(0, Math.round((Date.now() - Date.parse(t)) / 1000)) + "s ago" : "—";
  if (!st) { $("sys").innerHTML = `<dt>Status</dt><dd class="down">${esc(down || "Connecting")}</dd><dt>Note</dt><dd>Panels fill in once the crypto bot is deployed.</dd>`; return; }
  const state = st.stop_orders ? ["New orders stopped", "down"] : st.paused ? ["Paused", "down"] : st.error ? ["Blocked", "down"] : ["Running", "up"];
  const next = st.next_slot ? new Date(st.next_slot) : null;
  $("sys").innerHTML = [
    ["Status", `<span class="${state[1]}">${state[0]}</span>`],
    ["Last check", age(st.updated)],
    ["Next decision", next ? `${et(next).md} ${et(next).hm} ET` : "—"],
    ["Open orders", String((st.orders || []).filter((o: Obj) => !/fill|cancel|reject|expire|not_found/i.test(o.status || "")).length)],
    ...(st.error ? [["Error", `<span class="down">${esc(st.error)}</span>`]] : []),
  ].map(([k, val]) => `<dt>${k}</dt><dd>${val}</dd>`).join("");
}

// Bottom tabs
const tabs: Record<string, () => string> = {
  pos: () => {
    const rows = (["slow", "fast"] as const).flatMap(k => (st?.books?.[k]?.positions || []).map((p: Obj) => ({ k, ...p })));
    if (!rows.length) return `<div class="muted" style="padding:14px 16px">${esc(down || "No open positions. The slow bot waits for a 7-day-high breakout.")}</div>`;
    return `<table><thead><tr><th>Bot</th><th>Coin</th><th>Qty</th><th>Entry</th><th>Now</th><th>Peak</th><th>Trailing stop</th><th>Held</th><th>Unrealized</th></tr></thead><tbody>` +
      rows.map((p: Obj) => { const now = quotes[p.symbol]?.px ?? +p.px, dp = dpOf(now), pl = p.pl != null ? +p.pl : (now - +p.avg) * +p.qty;
        return `<tr><td style="color:var(${p.k === "slow" ? "--up" : "--fast"});font-weight:600">${p.k === "slow" ? "Slow breakout" : "Fast momentum"}</td><td class="tsym">${esc(base(p.symbol))}</td>
          <td>${f(+p.qty, 4)}</td><td>${f(+p.avg, dp)}</td><td class="hi">${f(now, dp)}</td><td>${p.peak != null ? f(+p.peak, dp) : "—"}</td>
          <td class="down">${p.stop != null ? f(+p.stop, dp) : "—"}</td><td>${p.held_minutes != null ? f(+p.held_minutes, 0) + " min" : "—"}</td>
          <td class="${cl(pl)}">${sg(pl, 0)}</td></tr>`; }).join("") + `</tbody></table>`;
  },
  feed: () => {
    const feed = st?.feed || [];
    if (!feed.length) return `<div class="muted" style="padding:14px 16px">${esc(down || "No trades yet.")}</div>`;
    return `<table class="afeed"><thead><tr><th>Time</th><th>Bot</th><th>Side</th><th>Coin</th><th>Qty</th><th>Price</th><th style="text-align:left">Reason</th></tr></thead><tbody>` +
      feed.slice(0, 100).map((r: Obj) => `<tr><td class="muted">${et(new Date(r.time)).md} ${et(new Date(r.time)).hm}</td>
        <td style="color:var(${r.book === "slow" ? "--up" : "--fast"});font-weight:600">${r.book === "slow" ? "Slow breakout" : r.book === "fast" ? "Fast momentum" : esc(r.book)}</td>
        <td class="${r.side === "buy" ? "up" : "down"}" style="font-weight:600">${r.side === "buy" ? "Buy" : "Sell"}</td><td class="tsym">${esc(base(r.symbol || ""))}</td>
        <td>${r.qty != null ? f(+r.qty, 4) : ""}</td><td>${r.price != null ? f(+r.price, dpOf(+r.price)) : ""}</td><td>${esc(r.reason || "")}</td></tr>`).join("") + `</tbody></table>`;
  },
  radar: () => {
    const radar = st?.radar || {};
    return `<table><thead><tr><th>Coin</th><th>Price</th><th>24h</th><th>7-day high</th><th>Distance</th><th>Status</th><th>Fast bot</th></tr></thead><tbody>` +
      pairs.map(p => ({ p, ...(radar[p] || {}) })).sort((a: Obj, b: Obj) => (b.dist ?? -9) - (a.dist ?? -9)).map((r: Obj) => {
        const [label, k] = statusOf(r);
        return `<tr><td class="tsym">${esc(base(r.p))}</td><td>${r.px != null ? f(+r.px, dpOf(+r.px)) : "—"}</td><td class="${r.ch24 == null ? "muted" : cl(r.ch24)}">${r.ch24 == null ? "—" : sg(r.ch24 * 100) + "%"}</td>
          <td>${r.hi7 != null ? f(+r.hi7, dpOf(+r.hi7)) : "—"}</td><td class="${r.dist >= 0 ? "up" : ""}">${r.dist == null ? "—" : sg(r.dist * 100) + "%"}</td>
          <td class="st ${k}">${label}</td><td>${r.fast ? '<span class="fastmark">Holding</span>' : ""}</td></tr>`;
      }).join("") + `</tbody></table>`;
  },
  ord: () => {
    const orders = st?.orders || [];
    if (!orders.length) return `<div class="muted" style="padding:14px 16px">No orders yet.</div>`;
    return `<table><thead><tr><th>Time</th><th>Side</th><th>Coin</th><th>Qty</th><th>Status</th><th>ID</th></tr></thead><tbody>` +
      orders.slice(0, 40).map((o: Obj) => { const t = o.created_at || o.time;
        return `<tr><td class="muted">${t ? `${et(new Date(t)).md} ${et(new Date(t)).hms}` : "—"}</td><td class="${o.side === "buy" ? "up" : "down"}" style="font-weight:600">${o.side === "buy" ? "Buy" : "Sell"}</td>
          <td class="tsym">${esc(base(o.symbol || ""))}</td><td>${esc(o.qty)}</td><td>${esc(o.status)}</td><td class="muted">${esc(String(o.client_order_id || "").slice(-12))}</td></tr>`; }).join("") + `</tbody></table>`;
  },
};
function renderTab() {
  $("btab").innerHTML = tabs[tab]();
  document.querySelectorAll<HTMLElement>("#btabs button").forEach(b => b.classList.toggle("on", b.dataset.t === tab));
}
document.querySelectorAll<HTMLElement>("#btabs button").forEach(b => b.onclick = () => { tab = b.dataset.t!; renderTab(); });

// Ranges
$("tfButtons").innerHTML = CRANGES.map(r => `<button data-r="${r}">${r}</button>`).join("");
document.querySelectorAll<HTMLElement>("#tfButtons button").forEach(b => b.onclick = () => { range = b.dataset.r as CRange; loadChart(); });
const fromEl = $("from") as HTMLInputElement, toEl = $("to") as HTMLInputElement;
toEl.value = toEl.max = fromEl.max = new Date().toISOString().slice(0, 10);
fromEl.value = new Date(Date.now() - 60 * 864e5).toISOString().slice(0, 10);
$("go").onclick = () => { if (fromEl.value && toEl.value && fromEl.value <= toEl.value) { range = { from: fromEl.value, to: toEl.value }; loadChart(); } };
document.querySelectorAll<HTMLElement>("#eqr button").forEach(b => b.onclick = () => {
  eqRange = b.dataset.r as any; document.querySelectorAll("#eqr button").forEach(x => x.classList.toggle("on", x === b)); drawEquity();
});

async function refreshStatus() {
  try {
    st = await getCStatus(); down = "";
    const next = st!.universe?.length ? st!.universe : DEFAULT_PAIRS;
    if (next.join() !== pairs.join()) { pairs = next; if (!pairs.includes(sel)) sel = pairs[0]; }
  } catch (e: any) { st = null; down = e instanceof NotRunning ? "Crypto bot not running yet" : "Crypto status error"; }
  renderTop(); renderWatch(); renderRace(); renderTab(); drawChart();
}
async function refreshQuotes() {
  try { quotes = await getCQuotes(); if (applyCQuote(view, quotes[sel]?.px)) chart.redraw(); else renderHead(); renderWatch(); if (tab === "pos") renderTab(); } catch { /* optional */ }
}
async function refreshEquity() { try { eqPoints = (await getCEquity()).points || []; drawEquity(); renderTop(); } catch { /* keep last */ } }

const clock = () => { $("clock").textContent = et(new Date()).hms; };
clock(); setInterval(clock, 1000);
refreshStatus(); refreshQuotes(); refreshEquity(); loadChart();
setInterval(refreshStatus, 5000);
setInterval(refreshQuotes, 3000);
setInterval(refreshEquity, 60000);
setInterval(() => loadChart(true), 30000);
window.addEventListener("resize", () => { opts.fontSize = fs(); eqOpts.fontSize = fs() * .9; });
