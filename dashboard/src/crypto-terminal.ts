// Main monitor, crypto mode: terminal view of the slow and fast crypto bots against their benchmarks.
import "./crypto.css";
import { candles, equity } from "./charts";
import type { Bar } from "./charts";
import { et, fmtNum as f, signed as sg, tone as cl, esc, store, type Obj } from "./live";
import {
  CRANGES, DEFAULT_PAIRS, BOOKS, NotRunning, getCStatus, getCEquity, getCQuotes, loadCView, applyCQuote, feedMarkers,
  cEquitySeries, feesOf, dpOf, base, cControl, type CRange, type CView,
} from "./crypto-live";
import { wireToggle } from "./mode";

document.title = "Trading Lab Terminal · Crypto";
document.body.className = "cterm";
document.body.innerHTML = `
  <div class="head">
    <div class="f name">TRADING LAB</div>
    <div class="mode"><b data-mode="stocks">STOCKS</b><b data-mode="crypto">CRYPTO</b></div>
    <div class="f"><span>ACCT</span>ALPACA PAPER · CRYPTO</div>
    <div class="f"><span>SLOW BOT</span><b class="hi" id="nav">—</b></div>
    <div class="f"><span>24H</span><b id="navDay">—</b></div>
    <div class="f"><span>MKT</span><span class="up" style="margin:0">24/7</span></div>
    <div class="f grow"></div>
    <div class="f"><a href="/aux?mode=crypto" target="paperlab-aux" style="color:var(--label);text-decoration:none">AUX VIEW ↗</a></div>
    <div class="f hi" id="clock">--:--:-- ET</div>
  </div>
  <div class="tabs" id="viewTabs"><button data-view="portfolio"><b>1</b>PORTFOLIO</button><button data-view="market"><b>2</b>MARKET</button></div>
  <main class="crypto">
    <section class="p" style="grid-area: chart">
      <h2>
        <span class="seg" id="coinTabs"></span>
        <span class="seg" id="tf"></span>
        <span class="rng"><input type="date" id="from"><span>→</span><input type="date" id="to"><button id="go">GO</button></span>
        <span class="legend"><span><i style="background:var(--label)"></i>7-DAY HIGH</span><span><b class="up">▲</b> slow <b class="fastmark">▲</b> fast</span></span>
        <span class="r" id="chartTitle"></span>
      </h2>
      <div class="readout" id="ohlc"></div>
      <div class="fill"><svg id="candles"></svg></div>
    </section>
    <section class="p" style="grid-area: race">
      <h2>THE RACE <span class="legend" id="raceLegend"></span>
        <span class="seg" id="eqr"><button data-r="1D">1D</button><button data-r="1W">1W</button><button data-r="1M">1M</button><button data-r="ALL" class="on">ALL</button></span>
        <span class="r">from $1,000,000</span></h2>
      <div class="body" style="flex:none;overflow:visible;padding-bottom:2px"><table id="board"></table></div>
      <div class="fill"><svg id="equity"></svg></div>
    </section>
    <section class="p" style="grid-area: feed">
      <h2>TRADE FEED <span class="r">both bots · newest first</span></h2>
      <div class="body cfeed" id="feed"></div>
    </section>
    <section class="p" style="grid-area: radar">
      <h2>BREAKOUT RADAR <span class="r">slow bot buys at the 7-day high</span></h2>
      <div class="body">
        <table id="radar" class="click"></table>
        <div class="sub">SLOW BREAKOUT · POSITIONS · 6% TRAILING STOP</div>
        <table id="slowPos"></table>
        <div class="sub">FAST MOMENTUM · TOP 3 · RE-PICKS EVERY 15 MIN</div>
        <table id="fastPos"></table>
        <div class="sub">SYSTEM</div>
        <dl class="kv" id="sys"></dl>
        <div class="ctl">
          <input class="tok" id="token" type="password" placeholder="crypto control token" autocomplete="off">
          <button id="pauseBtn">PAUSE</button><button id="stopBtn">STOP NEW ORDERS</button>
        </div>
        <div class="msg" id="msg"></div>
      </div>
    </section>
  </main>
  <div class="status" id="statusBar"></div>`;
wireToggle("terminal", "crypto");

const css = getComputedStyle(document.documentElement), v = (k: string) => css.getPropertyValue(k).trim();
const COLORS = { up: v("--up"), down: v("--down"), grid: "#161616", axis: "#6b6b6b", axisLine: "#262626", cross: "#9a9a9a",
  crossTag: "#2a2a2a", crossText: "#fff", tagText: "#000", sma: v("--label"), vwap: v("--vwap") };
const FONT = "IBM Plex Mono";
const $ = (id: string) => document.getElementById(id)!;
const fs = () => parseFloat(getComputedStyle(document.body).fontSize);

let st: Obj | null = null, down = "", quotes: Record<string, { px: number; ref24: number }> = {}, eqPoints: Obj[] = [];
let pairs = DEFAULT_PAIRS.slice(), sel = "BTC/USD", range: CRange = "1W", eqRange: "1D" | "1W" | "1M" | "ALL" = "ALL";
let view: CView | null = null, viewKey = "";

// Big candles with the 7-day-high reference line and both bots' trades
const opts: Obj = { colors: COLORS, font: FONT, fontSize: fs(), axisW: 86, markers: [], emptyText: "LOADING", decimals: 2,
  timeLabel: (b: Bar, i: number, full: boolean) => view ? view.label(b, i, full) : "",
  onHover: (b: Bar) => {
    if (!b) return;
    const r = st?.radar?.[sel] || {}, dp = dpOf(b.c), ch = b.c - b.o;
    $("ohlc").innerHTML = `<span class="sym">${esc(sel)}</span><span>O<b>${f(b.o, dp)}</b></span><span>H<b>${f(b.h, dp)}</b></span>
      <span>L<b>${f(b.l, dp)}</b></span><span>C<b>${f(b.c, dp)}</b></span><span class="${cl(ch)}">${sg(ch / b.o * 100)}%</span>
      ${r.hi7 ? `<span>7D HIGH<b>${f(r.hi7, dpOf(r.hi7))}</b></span><span>TO HIGH<b class="${r.dist >= 0 ? "up" : ""}">${sg(r.dist * 100)}%</b></span>` : ""}
      <span>${esc(view?.label(b, 0, true) || "")}</span>`;
  } };
const chart = candles($("candles") as any, [], opts);

async function loadChart(force = false) {
  const key = JSON.stringify([sel, range]);
  if (!force && key === viewKey && view) return;
  try {
    const next = await loadCView(sel, range);
    if (JSON.stringify([sel, range]) !== key) return;
    view = next; viewKey = key; opts.emptyText = "NO BARS IN RANGE";
  } catch (e) {
    view = null; viewKey = key; opts.emptyText = e instanceof NotRunning ? "CRYPTO BOT NOT RUNNING YET" : "MARKET DATA UNAVAILABLE";
  }
  drawChart();
}
function drawChart() {
  const r = st?.radar?.[sel];
  const last = view?.bars[view.bars.length - 1]?.c ?? r?.px ?? 1;
  opts.fontSize = fs(); opts.tickAt = view?.tickAt; opts.decimals = dpOf(last);
  opts.refLine = r?.hi7 ? { value: +r.hi7, color: v("--label"), label: "7-DAY HIGH" } : null;
  opts.markers = view ? feedMarkers(view, st?.feed || [], sel, v("--fast")) : [];
  $("chartTitle").textContent = view?.title || "";
  chart.setData(view?.bars || []);
  document.querySelectorAll<HTMLElement>("#coinTabs button").forEach(b => b.classList.toggle("on", b.dataset.p === sel));
  document.querySelectorAll<HTMLElement>("#tf button").forEach(b => b.classList.toggle("on", b.dataset.r === range));
  document.querySelectorAll<HTMLElement>("#radar tbody tr").forEach(t => t.classList.toggle("sel", t.dataset.p === sel));
}
function renderCoinTabs() {
  $("coinTabs").innerHTML = pairs.map(p => `<button data-p="${esc(p)}">${esc(base(p))}</button>`).join("");
  document.querySelectorAll<HTMLElement>("#coinTabs button").forEach(b => b.onclick = () => { sel = b.dataset.p!; loadChart(); drawChart(); });
}

// The race
const eqOpts: Obj = { tipLabel: (d: Date) => new Date(d).toLocaleString("en-US", { timeZone: "America/New_York", month: "numeric", day: "numeric", hour: "2-digit", minute: "2-digit", hour12: false }) + " ET", colors: COLORS, font: FONT, fontSize: fs(), axisW: 86, base: 1e6, emptyText: "NO HISTORY YET · FIRST POINT AFTER A DECISION SLOT",
  percent: true, dateLabel: (d: Date, span = 0) => span < 36 * 36e5 ? et(d).hm : et(d).md };
const eqChart = equity($("equity") as any, [{ values: [], color: COLORS.up }], [], eqOpts);
$("raceLegend").innerHTML = BOOKS.map(b => `<span><i style="background:var(${b.color})"></i>${b.id.split(" ")[0] === "HOLD" ? b.id.replace("HOLD ", "") : b.id.split(" ")[0]}</span>`).join("");
function drawEquity() {
  const { dates, series } = cEquitySeries(eqPoints, eqRange);
  eqOpts.fontSize = fs(); eqOpts.base = st?.capital || 1e6;
  eqChart.set(BOOKS.map(b => ({ values: series[b.key] || [], color: v(b.color), name: b.name })).filter((s, i) => i === 0 || s.values.length), dates);
}
function renderBoard() {
  const cap = st?.capital || 1e6;
  const rows = BOOKS.map(b => {
    const bk = st?.books?.[b.key] || {}, e = bk.equity != null ? +bk.equity : null, fees = feesOf(bk);
    return { ...b, e, fees, trades: bk.trades };
  }).sort((a, b) => (b.e ?? -1) - (a.e ?? -1));
  $("board").innerHTML = `<thead><tr><th>#</th><th style="text-align:left">BOOK</th><th>EQUITY</th><th>RETURN</th><th>FEES PAID</th><th>BEFORE FEES</th><th>TRADES</th></tr></thead><tbody>` +
    rows.map((b, i) => {
      if (b.e == null) return `<tr><td class="dim">${i + 1}</td><td style="text-align:left"><span class="sw" style="background:var(${b.color})"></span>${b.id}</td><td class="dim">—</td><td></td><td></td><td></td><td></td></tr>`;
      const r = b.e / cap - 1, gross = (b.e + b.fees.value) / cap - 1;
      return `<tr><td class="dim">${i + 1}</td><td style="text-align:left"><span class="sw" style="background:var(${b.color})"></span>${b.id}</td><td class="hi">${f(b.e, 0)}</td>
        <td class="${cl(r)}">${sg(r * 100)}%</td><td class="down">${b.fees.value ? "−" + f(b.fees.value, 0) : "0"}${b.fees.sim ? ' <span class="dim">(sim)</span>' : ""}</td>
        <td class="${cl(gross)}">${sg(gross * 100)}%</td><td>${b.trades != null ? f(+b.trades, 0) : "—"}</td></tr>`;
    }).join("") + `</tbody>`;
}

// Feed, radar, positions, system
function renderFeed() {
  const feed = st?.feed || [];
  $("feed").innerHTML = feed.length ? feed.slice(0, 80).map((r: Obj) => {
    const t = new Date(r.time), slow = r.book === "slow";
    return `<div class="row"><span class="dim">${et(t).md} ${et(t).hm}</span><span style="color:var(${slow ? "--up" : "--fast"})">${slow ? "SLOW BREAKOUT" : r.book === "fast" ? "FAST MOMENTUM" : esc(String(r.book).toUpperCase())}</span>
      <span class="${r.side === "buy" ? "up" : "down"}">${esc(String(r.side).toUpperCase())}</span><span class="sym">${esc(base(r.symbol || ""))}</span>
      <span title="${esc(r.reason)}">${esc(r.reason || "")}${r.price ? ` <span class="dim">@ ${f(+r.price, dpOf(+r.price))}</span>` : ""}</span></div>`;
  }).join("") : `<div class="cbanner">${down ? esc(down) : "No trades yet. The slow bot waits for a 7-day-high breakout; the fast bot trades every 15 minutes."}</div>`;
}
function renderRadar() {
  const radar = st?.radar || {};
  const rows = pairs.map(p => ({ p, ...(radar[p] || {}) })).sort((a: Obj, b: Obj) => (b.dist ?? -9) - (a.dist ?? -9));
  $("radar").innerHTML = `<thead><tr><th>COIN</th><th>PRICE</th><th>24H</th><th>TO 7D HIGH</th><th style="width:24%"></th><th>STATUS</th></tr></thead><tbody>` +
    rows.map((r: Obj) => {
      const q = quotes[r.p], px = q?.px ?? r.px, ch = q && q.ref24 ? q.px / q.ref24 - 1 : r.ch24;
      const d = r.dist, w = d == null ? 0 : Math.min(100, Math.abs(d) / .15 * 100);
      const status = r.status === "in_trade" ? `<span class="ctag in">IN TRADE</span>` : r.status === "near" ? `<span class="ctag near">NEAR</span>` : `<span class="dim">watching</span>`;
      return `<tr data-p="${esc(r.p)}" class="${r.p === sel ? "sel" : ""}"><td class="sym">${esc(base(r.p))}${r.fast ? ' <span class="fastmark">◆</span>' : ""}</td>
        <td class="hi">${px != null ? f(+px, dpOf(+px)) : "—"}</td><td class="${ch == null ? "dim" : cl(ch)}">${ch == null ? "—" : sg(ch * 100) + "%"}</td>
        <td class="${d >= 0 ? "up" : ""}">${d == null ? "—" : sg(d * 100) + "%"}</td>
        <td>${d == null ? "" : `<span class="cdist"><i style="width:${d >= 0 ? 100 : 100 - w}%;background:${d >= 0 ? v("--up") : d > -.03 ? v("--label") : "#333"}"></i></span>`}</td>
        <td>${r.status ? status : ""}</td></tr>`;
    }).join("") + `</tbody>`;
  document.querySelectorAll<HTMLElement>("#radar tbody tr").forEach(t => t.onclick = () => { sel = t.dataset.p!; loadChart(); drawChart(); });

  const slow = st?.books?.slow?.positions || [], fast = st?.books?.fast?.positions || [];
  $("slowPos").innerHTML = `<thead><tr><th>COIN</th><th>QTY</th><th>ENTRY</th><th>NOW</th><th>PEAK</th><th>STOP</th><th>P&amp;L</th></tr></thead><tbody>` +
    (slow.length ? slow.map((p: Obj) => { const now = quotes[p.symbol]?.px ?? +p.px, dp = dpOf(now), pl = p.pl != null ? +p.pl : (now - +p.avg) * +p.qty;
      return `<tr><td class="sym">${esc(base(p.symbol))}</td><td>${f(+p.qty, 4)}</td><td>${f(+p.avg, dp)}</td><td class="hi">${f(now, dp)}</td><td>${p.peak != null ? f(+p.peak, dp) : "—"}</td>
        <td class="down">${p.stop != null ? f(+p.stop, dp) : "—"}</td><td class="${cl(pl)}">${sg(pl, 0)}</td></tr>`; }).join("") : "") +
    `<tr><td class="dim" colspan="7">${3 - slow.length} OF 3 SLOTS FREE · next breakout gets 1/3 of equity</td></tr></tbody>`;
  $("fastPos").innerHTML = `<thead><tr><th>COIN</th><th>QTY</th><th>ENTRY</th><th>NOW</th><th>HELD</th><th>P&amp;L</th></tr></thead><tbody>` +
    (fast.length ? fast.map((p: Obj) => { const now = quotes[p.symbol]?.px ?? +p.px, dp = dpOf(now), pl = p.pl != null ? +p.pl : (now - +p.avg) * +p.qty;
      return `<tr><td class="sym">${esc(base(p.symbol))}</td><td>${f(+p.qty, 4)}</td><td>${f(+p.avg, dp)}</td><td class="hi">${f(now, dp)}</td><td>${p.held_minutes != null ? f(+p.held_minutes, 0) + " min" : "—"}</td>
        <td class="${cl(pl)}">${sg(pl, 0)}</td></tr>`; }).join("") : `<tr><td class="dim" colspan="6">FLAT</td></tr>`) + `</tbody>`;
}
function renderSystem() {
  const age = (t: any) => t ? Math.max(0, Math.round((Date.now() - Date.parse(t)) / 1000)) + "s AGO" : "—";
  if (!st) {
    $("sys").innerHTML = `<dt>STATE</dt><dd class="down">${esc(down || "CONNECTING")}</dd><dt>NOTE</dt><dd>Crypto bot not running yet. Panels fill in once it is deployed.</dd>`;
    $("statusBar").innerHTML = `<div class="alert">● ${esc(down || "CONNECTING")}</div><div>SLOT 15m · 24/7</div><div>FEE ~0.25% PER TRADE</div><div>PAPER MONEY ONLY</div>`;
    return;
  }
  const state = st.stop_orders ? ["NEW ORDERS STOPPED", "down"] : st.paused ? ["PAUSED", "down"] : st.error ? ["BLOCKED", "down"] : ["RUNNING · ORDERS ENABLED", "up"];
  const next = st.next_slot ? new Date(st.next_slot) : null;
  $("sys").innerHTML = [
    ["STATE", `<span class="${state[1]}">${state[0]}</span>`],
    ["LAST CHECK", st.updated ? `${et(new Date(st.updated)).hms} ET · ${age(st.updated)}` : "—"],
    ["NEXT DECISION", next ? `${et(next).md} ${et(next).hm} ET (every 15 min)` : "—"],
    ["OPEN ORDERS", String((st.orders || []).filter((o: Obj) => !/fill|cancel|reject|expire|not_found/i.test(o.status || "")).length)],
    ["ERRORS", st.error ? `<span class="down">${esc(st.error)}</span>` : "NONE"],
    ["LAST EVENT", st.events?.[0]?.message ? esc(st.events[0].message) : "—"],
  ].map(([k, val]) => `<dt>${k}</dt><dd>${val}</dd>`).join("");
  $("pauseBtn").textContent = st.paused ? "RESUME" : "PAUSE";
  $("stopBtn").textContent = st.stop_orders ? "ENABLE NEW ORDERS" : "STOP NEW ORDERS";
  $("statusBar").innerHTML = `<div class="${st.error ? "alert" : "up"}">● ${st.error ? "ATTENTION" : "CONNECTED"}</div><div>SLOT 15m · 24/7</div><div>FEE ~0.25% PER TRADE</div><div>PAPER MONEY ONLY</div>`;
}
function renderHeader() {
  const slow = st?.books?.slow, cap = st?.capital || 1e6;
  $("nav").textContent = slow?.equity != null ? f(+slow.equity, 0) : "—";
  const pts = eqPoints.filter(p => p.s === "slow"), now = Date.now();
  const ago = pts.filter(p => now - Date.parse(p.t) >= 864e5).pop() || pts[0];
  if (slow?.equity != null && ago) {
    const d = +slow.equity - +ago.e;
    $("navDay").innerHTML = `<span class="${cl(d)}">${sg(d, 0)} (${sg(d / +ago.e * 100)}%)</span>`;
  } else $("navDay").textContent = slow?.equity != null ? `${sg((+slow.equity / cap - 1) * 100)}% total` : "—";
}

// Controls
const tokenEl = $("token") as HTMLInputElement;
tokenEl.value = store.get("tradinglab-crypto-token");
tokenEl.onchange = () => store.set("tradinglab-crypto-token", tokenEl.value);
async function act(action: string) {
  try { await cControl(action, tokenEl.value); $("msg").innerHTML = `<span class="up">${action.toUpperCase()} OK</span>`; await refreshStatus(); }
  catch (e: any) { $("msg").innerHTML = `<span class="down">${esc(e.message)}</span>`; }
}
$("pauseBtn").onclick = () => act(st?.paused ? "resume" : "pause");
$("stopBtn").onclick = () => act(st?.stop_orders ? "enable" : "stop");

// Ranges
$("tf").innerHTML = CRANGES.map(r => `<button data-r="${r}">${r}</button>`).join("");
document.querySelectorAll<HTMLElement>("#tf button").forEach(b => b.onclick = () => { range = b.dataset.r as CRange; loadChart(); });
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
    if (next.join() !== pairs.join()) { pairs = next; if (!pairs.includes(sel)) sel = pairs[0]; renderCoinTabs(); }
  } catch (e: any) { st = null; down = e instanceof NotRunning ? "CRYPTO BOT NOT RUNNING YET" : "CRYPTO STATUS ERROR"; }
  renderHeader(); renderBoard(); renderFeed(); renderRadar(); renderSystem(); drawChart();
}
async function refreshQuotes() {
  try { quotes = await getCQuotes(); if (applyCQuote(view, quotes[sel]?.px)) chart.redraw(); renderRadar(); } catch { /* optional */ }
}
async function refreshEquity() { try { eqPoints = (await getCEquity()).points || []; drawEquity(); renderHeader(); } catch { /* keep last */ } }

renderCoinTabs();
const clock = () => { $("clock").textContent = et(new Date()).hms + " ET"; };
clock(); setInterval(clock, 1000);
refreshStatus(); refreshQuotes(); refreshEquity(); loadChart();
setInterval(refreshStatus, 5000);
setInterval(refreshQuotes, 3000);
setInterval(refreshEquity, 60000);
setInterval(() => loadChart(true), 30000);
window.addEventListener("resize", () => { opts.fontSize = eqOpts.fontSize = fs(); });
