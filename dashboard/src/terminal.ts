// Main monitor: dense terminal view.
import { candles, equity, spark } from "./charts";
import {
  RANGES, et, fmtNum as f, signed as sg, tone as cl, esc, getStatus, getEquity, equityDays, getQuotes, getBars,
  loadView, applyQuote, fillMarkers, breakdown, decisionHistory, slotHistory, equitySeries, control, store, books, positionsOf,
  isDay, threshold, featureLabel, nextDecision, universeOf,
  type Obj, type Range, type View, type Quote,
} from "./live";
import type { Bar } from "./charts";

const css = getComputedStyle(document.documentElement), v = (k: string) => css.getPropertyValue(k).trim();
const COLORS = { up: v("--up"), down: v("--down"), grid: "#161616", axis: "#6b6b6b", axisLine: "#262626", cross: "#9a9a9a",
  crossTag: "#2a2a2a", crossText: "#fff", tagText: "#000", sma: v("--label"), vwap: v("--vwap") };
const FONT = "IBM Plex Mono";
const $ = (id: string) => document.getElementById(id)!;
const fs = () => parseFloat(getComputedStyle(document.body).fontSize);

let st: Obj | null = null, quotes: Record<string, Quote> = {}, eqPoints: Obj[] = [];
let universe: string[] = [], sel = "", range: Range = "1D", eqRange: "1D" | "1W" | "1M" | "ALL" = "1D";
let view: View | null = null, viewKey = "";
const daily: Record<string, Bar[]> = {};

// Candles
const opts: Obj = {
  colors: COLORS, font: FONT, fontSize: fs(), sma: 20, vwap: true, axisW: 74, markers: [], emptyText: "LOADING",
  timeLabel: (b: Bar, i: number, full: boolean) => view ? view.label(b, i, full) : "",
  onHover: (b: Bar) => {
    if (!b) return;
    const q = quotes[sel], ref = view?.kind === "intra" && q ? q.ref : b.o, ch = b.c - ref;
    $("ohlc").innerHTML = `<span class="sym">${esc(sel)} US</span><span>O<b>${f(b.o)}</b></span><span>H<b>${f(b.h)}</b></span>
      <span>L<b>${f(b.l)}</b></span><span>C<b>${f(b.c)}</b></span><span class="${cl(ch)}">${sg(ch)} (${sg(ch / ref * 100)}%)</span>
      <span>VOL<b>${(b.v / 1e6).toFixed(2)}M</b></span><span>${esc(view?.label(b, 0, true) || "")}</span>`;
  },
};
const chart = candles($("candles") as any, [], opts);

async function loadChart(force = false) {
  if (!sel) return;
  const key = JSON.stringify([sel, range]);
  if (!force && key === viewKey && view) return;
  try {
    const next = await loadView(sel, range);
    if (JSON.stringify([sel, range]) !== key) return;
    view = next; viewKey = key;
    opts.emptyText = "NO BARS IN RANGE";
  } catch (e) {
    view = null; viewKey = key; opts.emptyText = st?.mode === "demo" ? "NO MARKET DATA IN DEMO MODE" : "MARKET DATA UNAVAILABLE";
  }
  drawChart();
}
function drawChart() {
  opts.fontSize = fs();
  opts.vwap = !!view?.vwap; opts.tickAt = view?.tickAt; opts.prevClose = quotes[sel]?.ref;
  opts.markers = view ? fillMarkers(view, st?.fills, sel) : [];
  $("vwapLeg").style.display = view?.vwap ? "" : "none";
  $("chartTitle").textContent = view?.title || "";
  chart.setData(view?.bars || []);
  document.querySelectorAll<HTMLElement>("#symTabs button").forEach(b => b.classList.toggle("on", b.textContent === sel));
  const symSel = document.getElementById("symSel") as HTMLSelectElement | null;
  if (symSel && symSel.value !== sel) symSel.value = sel;
  document.querySelectorAll<HTMLElement>("#tf button").forEach(b => b.classList.toggle("on", b.dataset.r === range));
}

// Equity
const eqOpts: Obj = { tipLabel: (d: Date) => `${et(d).date} ${et(d).hm} ET`, colors: COLORS, font: FONT, fontSize: fs(), axisW: 74, base: 10000,
  percent: true, dateLabel: (d: Date, span = 0) => span < 36 * 36e5 ? et(d).hm : et(d).md, emptyText: "NO SNAPSHOTS YET · FIRST AFTER A DECISION SLOT",
  onHover: (i: number) => renderBooks(i) };
let eqSeries = equitySeries([], "ALL");
const eqChart = equity($("equity") as any, [{ values: [], color: COLORS.up }], [], eqOpts);
let eqBase: number | undefined;
function drawEquity() {
  if (!st) return; // the baseline comes from the bot's capital; wait for the first status
  eqSeries = equitySeries(eqPoints, eqRange);
  eqOpts.fontSize = fs();
  eqOpts.base = st?.capital || 10000;
  const others = [{ values: eqSeries.rule, color: v("--s-rule"), name: "Trend rule" }, { values: eqSeries.random || [], color: v("--vwap"), name: "Random picks" }, { values: eqSeries.benchmark, color: v("--s-bh"), name: isDay(st) ? "SPY hold" : "Buy & hold" }].filter(x => x.values?.length);
  eqChart.set([{ values: eqSeries.ml, color: COLORS.up, name: isDay(st) ? "Day bot" : "ML ridge" }, ...others], eqSeries.dates);
  if (eqSeries.dates.length < 2) renderBooks(-1);
}
// Big "today" numbers: each book's change since its first point today (ET), plus the gap vs random picks.
function renderHeadline() {
  if (!st) return;
  const today = et(new Date()).date, cap = st.capital || 10000;
  const startOf = (key: string) => eqPoints.find(p => p.s === key && et(new Date(p.t)).date === today)?.e ?? cap;
  const rows = books(st).map(b => {
    const now = +b.p.equity || cap, start = startOf(b.key), chg = now / start - 1;
    return { b, chg, usd: now - start };
  });
  const color = (k: string) => (({ ml: COLORS.up, rule: v("--s-rule"), benchmark: v("--s-bh"), random: v("--vwap") } as Obj)[k] || v("--label"));
  const ml = rows.find(r => r.b.key === "ml"), rnd = rows.find(r => r.b.key === "random");
  const gap = ml && rnd ? ml.chg - rnd.chg : null;
  $("headline").innerHTML = rows.map(r => `<span class="h"><span><span class="sw" style="background:${color(r.b.key)}"></span>${r.b.id} TODAY</span>
      <b class="${cl(r.chg)}">${sg(r.chg * 100)}%</b><span class="${cl(r.usd)}">${sg(r.usd)}</span></span>`).join("") +
    (gap == null ? "" : `<span class="h gap"><span>VS RANDOM</span><b class="${cl(gap)}">${sg(gap * 100)}%</b></span>`);
}
function renderBooks(i: number) {
  renderHeadline();
  if (!st) return;
  const hist = i >= 0 && eqSeries.dates[i];
  $("eqDate").textContent = hist ? `${et(eqSeries.dates[i]).date} ${et(eqSeries.dates[i]).hm}` : "LIVE";
  const cap = st.capital || 10000;
  $("books").innerHTML = `<thead><tr><th>BOOK</th><th>EQUITY</th><th>TOTAL%</th><th>MAX DD</th><th>CASH</th><th>TURN</th></tr></thead><tbody>` +
    books(st).map(b => {
      const series = (eqSeries as any)[b.key] as number[];
      const val = hist && series?.[i] != null ? series[i] : +b.p.equity || cap;
      const color = ({ ml: COLORS.up, rule: v("--s-rule"), benchmark: v("--s-bh"), random: v("--vwap") } as Obj)[b.key] || v("--label");
      return `<tr><td><span class="sw" style="background:${color}"></span>${b.id}</td><td class="hi">${f(val)}</td>
        <td class="${cl(val - cap)}">${sg((val / cap - 1) * 100)}%</td><td class="down">${sg((+b.p.drawdown || 0) * 100)}%</td>
        <td>${f(+b.p.cash || 0)}</td><td>${f(+b.p.turnover || 0)}x</td></tr>`;
    }).join("") + `</tbody>`;
}

// Watchlist + decision panel
function renderWatch() {
  if (!st) return;
  const sig = st.signals?.signals || {}, thr = threshold(st);
  $("thrNote").textContent = `${isDay(st) ? "top 5 picks above" : "buy if score >"} ${sg(thr, 5)}`;
  $("watch").innerHTML = `<thead><tr><th>SYM</th><th>LAST</th><th>CHG</th><th>CHG%</th><th>20D</th><th>SCORE</th><th>SIG</th></tr></thead><tbody>` +
    universe.map(s => {
      const q = quotes[s], ch = q ? q.px - q.ref : 0, sc = sig[s]?.score;
      const closes = (daily[s] || []).slice(-20).map(b => b.c);
      return `<tr data-s="${esc(s)}" class="${s === sel ? "sel" : ""}"><td class="sym">${esc(s)}</td>
        <td class="hi px" data-px="${esc(s)}">${q ? f(q.px) : "—"}</td><td class="${cl(ch)}">${q ? sg(ch) : ""}</td>
        <td class="${cl(ch)}">${q ? sg(ch / q.ref * 100) + "%" : ""}</td>
        <td>${closes.length > 1 ? spark(closes, 56, 14, COLORS.up, COLORS.down) : ""}</td>
        <td class="hi">${sc != null ? sg(sc, 5) : "—"}</td>
        <td class="${sc > thr ? "up" : "dim"}">${sc == null ? "—" : sc > thr ? (isDay(st) ? "PICK" : "BUY") : isDay(st) ? "—" : "CASH"}</td></tr>`;
    }).join("") + `</tbody>`;
  document.querySelectorAll<HTMLElement>("#watch tbody tr").forEach(r => r.onclick = () => select(r.dataset.s!));
}
function gauge(c: number, scale: number) {
  const w = Math.min(50, Math.abs(c) / scale * 50);
  return `<span class="gauge"><i style="left:${c >= 0 ? 50 : 50 - w}%;width:${w}%;background:${c >= 0 ? "var(--up)" : "var(--down)"}"></i><i class="z"></i></span>`;
}
function renderDecision() {
  if (!st) return;
  const s = st.signals?.signals?.[sel], model = st.model;
  const slot = st.signals ? `CUTOFF ${esc(st.decisions?.find((d: Obj) => d.symbol === sel)?.cutoff || "")}` : "";
  $("decTitle").innerHTML = `ML DECISION · <span class="sym">${esc(sel)}</span><span class="r">${slot} · ${isDay(st) ? "NEXT 30-MIN" : "NEXT-SESSION"} RETURN</span>`;
  let html = "";
  if (!s || !model?.mean) html = `<div class="empty">No signal yet. The first one is computed at the next decision slot during market hours.</div>`;
  else {
    const b = breakdown(model, s.features), mx = Math.max(.0012, ...b.parts.map(p => Math.abs(p.c)));
    const held = positionsOf(st.portfolios?.ml || {}).some(p => p.symbol === sel);
    html = `<table><thead><tr><th>FEATURE</th><th>VALUE</th><th>Z</th><th>WEIGHT</th><th>CONTRIB</th><th style="width:28%"></th></tr></thead><tbody>` +
      b.parts.map(p => `<tr><td>${featureLabel(st, p.k)}</td><td class="${cl(p.x)}">${sg(p.x * 100)}%</td><td>${sg(p.z)}</td>
        <td class="dim">${sg(p.w * 1e4, 1)}bp</td><td class="${cl(p.c)}">${sg(p.c * 1e4, 1)}bp</td><td>${gauge(p.c, mx)}</td></tr>`).join("") +
      `<tr><td>INTERCEPT</td><td></td><td></td><td></td><td class="${cl(b.intercept)}">${sg(b.intercept * 1e4, 1)}bp</td><td>${gauge(b.intercept, mx)}</td></tr></tbody></table>
      <div class="verdict"><span>SCORE <b class="hi">${sg(s.score * 1e4, 1)}bp</b> <span class="dim">vs threshold ${sg(threshold(st) * 1e4, 1)}bp</span></span>
        <b class="${s.score > threshold(st) ? "up" : "dim"}">${s.score > threshold(st) ? (isDay(st) ? "CANDIDATE · TOP 5 GET 10%" : "BUY · HOLD UP TO 20%") : held ? "EXIT TO CASH" : "STAY IN CASH"}</b></div>`;
  }
  const hist = isDay(st) ? slotHistory(st.decisions, view?.kind === "intra" ? view.bars : [], sel) : decisionHistory(st.decisions, daily[sel] || [], sel);
  const hmx = Math.max(.0015, ...hist.map(h => Math.abs(h.score)));
  html += `<div class="sub">RECENT ${isDay(st) ? "SLOTS" : "DECISIONS"} · ${esc(sel)}</div>` + (hist.length ?
    `<table><thead><tr><th>${isDay(st) ? "SLOT" : "SESSION"}</th><th>SCORE</th><th style="width:34%"></th><th>ACTION</th><th>${isDay(st) ? "NEXT 30M" : "NEXT DAY"}</th><th>RESULT</th></tr></thead><tbody>` +
    hist.map((h: any) => `<tr><td class="dim">${esc(isDay(st) ? h.session : h.session.slice(5))}</td><td class="hi">${sg(h.score * 1e4, 1)}bp</td><td>${gauge(h.score, hmx)}</td>
      <td class="${h.buy ? "up" : h.action === "SELL" ? "down" : "dim"}">${h.action || (h.buy ? "BUY" : "CASH")}</td><td class="${h.r == null ? "dim" : cl(h.r)}">${h.r == null ? "PENDING" : sg(h.r * 100) + "%"}</td>
      <td class="${h.r == null || !h.buy ? "dim" : h.r > 0 ? "up" : "down"}">${h.r == null ? "…" : !h.buy ? "—" : h.r > 0 ? "HIT" : "MISS"}</td></tr>`).join("") + `</tbody></table>`
    : `<div class="empty">No decisions recorded yet.</div>`);
  $("decision").innerHTML = html;
}

// Positions, blotter, system
function renderBook() {
  if (!st) return;
  const ml = st.portfolios?.ml || {}, nav = +ml.equity || st.capital || 10000, pos = positionsOf(ml);
  $("pos").innerHTML = `<thead><tr><th>SYM</th><th>QTY</th><th>AVG</th><th>LAST</th><th>MKT VAL</th><th>WT%</th><th>UNRL P&amp;L</th></tr></thead><tbody>` +
    (pos.length ? pos.map(p => {
      const last = quotes[p.symbol]?.px ?? p.px, mv = last * p.qty, pl = (last - p.avg) * p.qty;
      return `<tr><td class="sym">${esc(p.symbol)}</td><td>${p.qty}</td><td>${f(p.avg)}</td><td class="hi">${f(last)}</td><td>${f(mv)}</td><td>${f(mv / nav * 100, 1)}</td><td class="${cl(pl)}">${sg(pl)}</td></tr>`;
    }).join("") : `<tr><td colspan="7" class="dim">FLAT · ${f(+ml.cash || nav)} CASH</td></tr>`) + `</tbody>`;
  const fills = (st.fills || []).filter((x: Obj) => x.strategy === "ml");
  const orders = st.orders || [];
  const statusOf = (o: Obj) => (o.status || "").toUpperCase();
  $("blotter").innerHTML = `<thead><tr><th>TIME</th><th>SIDE</th><th>SYM</th><th>QTY</th><th>PRICE</th><th>STATUS</th><th>ID</th></tr></thead><tbody>` +
    (orders.length || fills.length ? [
      ...orders.slice(0, 20).map((o: Obj) => {
        const fill = fills.find((x: Obj) => x.symbol === o.symbol && x.side === o.side);
        const t = o.created_at || o.time || fill?.time;
        return `<tr><td class="dim">${t ? esc(et(new Date(t)).date.slice(5) + " " + et(new Date(t)).hms) : "—"}</td>
          <td class="${o.side === "buy" ? "up" : "down"}">${esc((o.side || "").toUpperCase())}</td><td class="sym">${esc(o.symbol)}</td><td>${esc(o.qty)}</td>
          <td class="hi">${fill ? f(+fill.price) : "—"}</td><td class="${/FILL/.test(statusOf(o)) ? "up" : /REJECT|CANCEL|EXPIRE|FAIL/.test(statusOf(o)) ? "down" : ""}">${esc(statusOf(o))}</td>
          <td class="dim">${esc(String(o.client_order_id || "").slice(-12))}</td></tr>`;
      }),
    ].join("") : `<tr><td colspan="7" class="dim">NO ORDERS YET</td></tr>`) + `</tbody>`;

  const cal = st.calendar || {}, data = st.data || {};
  const state = st.stop_orders ? ["NEW ORDERS STOPPED", "down"] : st.paused ? ["PAUSED", "down"] : st.error ? ["BLOCKED", "down"] : ["RUNNING · ORDERS ENABLED", "up"];
  const age = (t: any) => t ? Math.max(0, Math.round((Date.now() - Date.parse(t)) / 1000)) + "s AGO" : "—";
  $("sys").innerHTML = [
    ["STATE", `<span class="${state[1]}">${state[0]}</span>`],
    ["LAST TICK", st.updated ? `${et(new Date(st.updated)).hms} ET · ${age(st.updated)}` : "—"],
    ["DATA", data.retrieved_at ? `IEX · ${age(data.retrieved_at)}` : "IEX · AWAITING FIRST SLOT"],
    ["NEXT", (() => { const n = nextDecision(st); return n ? `${et(n).date.slice(5)} ${et(n).hm} ET` : "—"; })()],
    ["OPEN ORDERS", String(orders.filter((o: Obj) => !/FILL|CANCEL|REJECT|EXPIRE/.test(statusOf(o))).length)],
    ["ERROR", st.error ? `<span class="down">${esc(st.error)}</span>` : "NONE"],
    ["LAST EVENT", st.events?.[0]?.message ? esc(st.events[0].message) : "—"],
  ].map(([k, val]) => `<dt>${k}</dt><dd>${val}</dd>`).join("");
  $("pauseBtn").textContent = st.paused ? "RESUME" : "PAUSE";
  $("stopBtn").textContent = st.stop_orders ? "ENABLE NEW ORDERS" : "STOP NEW ORDERS";
  $("statusBar").innerHTML = `<div class="${st.error ? "alert" : "up"}">● ${st.error ? "ATTENTION" : "CONNECTED"}</div><div>RECON 60s</div><div>SLOTS ${isDay(st) ? "15m · 09:45–15:30 · FLAT 15:50" : "30m"}</div>
    <div>${st.mode === "demo" ? "DEMO DATA" : "PAPER MONEY ONLY"}</div>`;
}
function renderHeader() {
  if (!st) return;
  const ml = st.portfolios?.ml || {}, nav = +ml.equity || 0, last = +ml.last_equity || 0;
  $("mode").textContent = st.mode === "demo" ? "DEMO (SYNTHETIC)" : isDay(st) ? "ALPACA PAPER · DAY" : "ALPACA PAPER";
  $("nav").textContent = nav ? f(nav) : "—";
  $("navDay").innerHTML = nav && last ? `<span class="${cl(nav - last)}">${sg(nav - last)} (${sg((nav / last - 1) * 100)}%)</span>` : "—";
  $("modelVer").textContent = st.model?.version ? (isDay(st) ? "intraday " : "ridge ") + st.model.version.split("-").pop() : "NONE";
  $("posNote").textContent = isDay(st) ? "10% each · top 5 · flat by 15:50" : "max 20% / symbol";
  $("mkt").innerHTML = st.calendar?.open ? `<span class="up">OPEN</span>` : `<span class="dim">CLOSED</span>`;
}

function select(s: string) { sel = s; renderWatch(); renderDecision(); loadChart(); }

// Controls
const tokenEl = $("token") as HTMLInputElement;
tokenEl.value = store.get("paperlab-token");
tokenEl.onchange = () => store.set("paperlab-token", tokenEl.value);
async function act(action: string) {
  try { await control(action, tokenEl.value); $("msg").innerHTML = `<span class="up">${action.toUpperCase()} OK</span>`; await refreshStatus(); }
  catch (e: any) { $("msg").innerHTML = `<span class="down">${esc(e.message)}</span>`; }
}
$("pauseBtn").onclick = () => act(st?.paused ? "resume" : "pause");
$("stopBtn").onclick = () => act(st?.stop_orders ? "enable" : "stop");

// Range controls
$("tf").innerHTML = RANGES.map(r => `<button data-r="${r}">${r}</button>`).join("");
document.querySelectorAll<HTMLElement>("#tf button").forEach(b => b.onclick = () => { range = b.dataset.r as Range; loadChart(); });
const fromEl = $("from") as HTMLInputElement, toEl = $("to") as HTMLInputElement;
const todayET = et(new Date()).date;
toEl.value = toEl.max = fromEl.max = todayET;
fromEl.value = new Date(Date.now() - 62 * 864e5).toISOString().slice(0, 10);
$("go").onclick = () => { if (fromEl.value && toEl.value && fromEl.value <= toEl.value) { range = { from: fromEl.value, to: toEl.value }; loadChart(); } };
document.querySelectorAll<HTMLElement>("#eqr button").forEach(b => b.onclick = () => {
  eqRange = b.dataset.r as any; document.querySelectorAll("#eqr button").forEach(x => x.classList.toggle("on", x === b)); refreshEquity();
});

// Refresh loops
async function refreshStatus() {
  try {
    st = await getStatus();
    const next = universeOf(st!);
    if (next.join() !== universe.join()) {
      universe = next;
      if (!universe.includes(sel)) sel = universe.includes("QQQ") ? "QQQ" : universe[0];
      if (universe.length > 8) {
        $("symTabs").innerHTML = `<select id="symSel" class="tok" style="width:auto">${universe.map(s => `<option>${esc(s)}</option>`).join("")}</select>`;
        ($("symSel") as HTMLSelectElement).onchange = e => select((e.target as HTMLSelectElement).value);
      } else {
        $("symTabs").innerHTML = universe.map(s => `<button>${esc(s)}</button>`).join("");
        document.querySelectorAll<HTMLElement>("#symTabs button").forEach(b => b.onclick = () => select(b.textContent!));
      }
      $("ruleLeg").style.display = isDay(st) ? "none" : "";
      document.querySelector("#eqLegMl")!.textContent = isDay(st) ? "BOT" : "ML";
      document.querySelector("#eqLegBh")!.textContent = isDay(st) ? "SPY" : "B&H";
      loadDaily(); loadChart();
    }
    renderHeader(); renderBook(); renderWatch(); renderDecision(); renderBooks(-1);
    if (eqBase !== st!.capital) { eqBase = st!.capital; drawEquity(); }
    drawChart();
  } catch (e: any) {
    $("statusBar").innerHTML = `<div class="alert">● SERVICE UNREACHABLE · ${esc(e.message)}</div>`;
  }
}
async function refreshQuotes() {
  try {
    quotes = await getQuotes();
    if (applyQuote(view, quotes[sel])) chart.redraw();
    renderWatch(); renderBook();
  } catch { /* quotes optional (demo mode or data outage) */ }
}
async function loadDaily() {
  const end = et(new Date()).date, start = new Date(Date.now() - 50 * 864e5).toISOString().slice(0, 10);
  await Promise.all(universe.map(async s => { try { daily[s] = await getBars(s, "1Day", start, end); } catch { /* optional */ } }));
  renderWatch(); renderDecision();
}
async function refreshEquity() { try { eqPoints = (await getEquity(equityDays(eqRange))).points; drawEquity(); } catch { /* keep last */ } }

const clock = () => { $("clock").textContent = et(new Date()).hms + " ET"; };
clock(); setInterval(clock, 1000);
refreshStatus(); refreshQuotes(); refreshEquity();
setInterval(refreshStatus, 5000);
setInterval(refreshQuotes, 3000);
setInterval(refreshEquity, 60000);
setInterval(() => loadChart(true), 30000);
setInterval(loadDaily, 600000);
window.addEventListener("resize", () => { opts.fontSize = eqOpts.fontSize = fs(); });
