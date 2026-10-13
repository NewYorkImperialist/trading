<script lang="ts">
  // Main monitor, stocks mode: dense terminal view of the stock bot.
  import { onMount, untrack } from "svelte";
  import Candles from "./Candles.svelte";
  import Equity from "./Equity.svelte";
  import Hero from "./Hero.svelte";
  import Leaderboard from "./Leaderboard.svelte";
  import { spark, luckBand, type Bar } from "../charts";
  import {
    RANGES, et, fmtNum as f, signed as sg, tone as cl, getBars, loadView, applyQuote, fillMarkers, breakdown, decisionHistory, slotHistory,
    equitySeries, control, store, books, bookColor as paletteColor, hiddenBooks, saveHiddenBooks, positionsOf, isDay, threshold, featureLabel, nextDecision, universeOf, shortOrderId, poll,
    type Obj, type Range, type View,
  } from "../live";
  import { sStatus, sQuotes, sEquity } from "../stock-stores";
  import { now } from "../stores";

  const statusStore = sStatus.store, quotesStore = sQuotes.store;
  const css = getComputedStyle(document.documentElement), v = (k: string) => css.getPropertyValue(k).trim();
  const COLORS = { up: v("--up"), down: v("--down"), grid: "#161616", axis: "#6b6b6b", axisLine: "#262626", cross: "#9a9a9a",
    crossTag: "#2a2a2a", crossText: "#fff", tagText: "#000", sma: v("--label"), vwap: v("--vwap") };
  const FONT = "IBM Plex Mono";
  const fs = () => parseFloat(getComputedStyle(document.body).fontSize);
  const bookColor = (k: string) => paletteColor(k, v);
  // Legend clicks hide/show books (and the luck range) on the equity chart; the real bot always stays.
  let hidden = $state(hiddenBooks());
  const toggle = (k: string) => { const h = new Set(hidden); h.has(k) ? h.delete(k) : h.add(k); hidden = h; saveHiddenBooks(h); };
  const LUCK_TIP = "LUCK RANGE: where a random picker would land 90% of the time. Built by reshuffling the Random picks book's own moves 400 times. The bot staying above the band hints at skill; inside it is indistinguishable from luck.";

  let st: Obj | null = $derived($statusStore.data);
  let unreachable = $derived($statusStore.error ? String(($statusStore.error as any)?.message || $statusStore.error) : "");
  let quotes = $derived($quotesStore.data || {});
  let universe: string[] = $derived(st ? universeOf(st) : []);

  let sel = $state(""), range: Range = $state("1D"), eqRange: "1D" | "1W" | "1M" | "ALL" = $state("1D");
  let view: View | null = $state(null), chartVersion = $state(0), hover: Bar | null = $state(null), eqHover = $state(-1);
  let daily: Record<string, Bar[]> = $state({});
  let token = $state(store.get("paperlab-token")), msg = $state(""), msgOk = $state(true);
  const todayET = et(new Date()).date;
  let fromDate = $state(new Date(Date.now() - 62 * 864e5).toISOString().slice(0, 10)), toDate = $state(todayET);

  // Equity history for the selected range (its own shared source per range).
  let eqStore = $derived(sEquity(eqRange).store);
  let eqPoints: Obj[] = $derived($eqStore.data?.points || []);

  $effect(() => { if (universe.length && !universe.includes(sel)) sel = universe.includes("QQQ") ? "QQQ" : universe[0]; });

  // Candles
  const opts: Obj = {
    colors: COLORS, font: FONT, fontSize: fs(), sma: 20, vwap: true, axisW: 74, markers: [], emptyText: "LOADING",
    timeLabel: (b: Bar, i: number, full: boolean) => view ? view.label(b, i, full) : "",
    onHover: (b: Bar) => { hover = b ?? null; },
  };
  let viewKey = "";
  async function loadChart(force = false) {
    if (!sel) return;
    const key = JSON.stringify([sel, range]);
    if (!force && key === viewKey && view) return;
    try {
      const next = await loadView(sel, range);
      if (JSON.stringify([sel, range]) !== key) return;
      view = next; viewKey = key; opts.emptyText = "NO BARS IN RANGE";
    } catch {
      view = null; viewKey = key; opts.emptyText = st?.mode === "demo" ? "NO MARKET DATA IN DEMO MODE" : "MARKET DATA UNAVAILABLE";
    }
  }
  $effect(() => { void sel; void range; loadChart(); });
  $effect(() => {
    opts.fontSize = fs(); opts.vwap = !!view?.vwap; opts.tickAt = view?.tickAt; opts.prevClose = quotes[sel]?.ref;
    opts.markers = view ? fillMarkers(view, st?.fills, sel) : [];
    untrack(() => chartVersion++);
  });
  $effect(() => { if (applyQuote(view, quotes[sel])) untrack(() => chartVersion++); });

  // Daily bars for the watchlist sparklines and decision outcomes (every 10 minutes).
  async function loadDaily() {
    const list = universe.slice();
    if (!list.length) return;
    const end = et(new Date()).date, start = new Date(Date.now() - 50 * 864e5).toISOString().slice(0, 10);
    const out: Record<string, Bar[]> = {};
    await Promise.all(list.map(async s => { try { out[s] = await getBars(s, "1Day", start, end); } catch { /* optional */ } }));
    daily = out;
  }
  $effect(() => { if (universe.length) untrack(() => loadDaily()); });

  // Equity chart and books
  const eqOpts: Obj = { tipLabel: (d: Date) => `${et(d).date} ${et(d).hm} ET`, colors: COLORS, font: FONT, fontSize: fs(), axisW: 74, base: 10000,
    percent: true, dateLabel: (d: Date, span = 0) => span < 36 * 36e5 ? et(d).hm : et(d).md, emptyText: "NO SNAPSHOTS YET · FIRST AFTER A DECISION SLOT",
    onHover: (i: number) => { eqHover = i; }, onPick: (k: string) => { focus = k; } };
  // The selected book: its line is drawn as the main (filled) line and the big headline follows it.
  let focus = $state("ml");
  $effect(() => { if (focus !== "ml" && hidden.has(focus)) focus = "ml"; });
  let eqSeries = $derived(equitySeries(eqPoints, eqRange));
  let eqChartData = $derived.by(() => {
    if (!st) return { series: [], dates: [] as Date[] };
    eqOpts.fontSize = fs(); eqOpts.base = st.capital || 10000;
    const all = books(st), es = eqSeries as Obj;
    const series = all.filter(b => b.key === "ml" || (!hidden.has(b.key) && es[b.key]?.length)).map(b => ({
      key: b.key, values: es[b.key] || [], color: b.key === "ml" ? COLORS.up : bookColor(b.key), name: b.name + (b.sim && b.key !== "benchmark" ? " (sim)" : ""),
      width: b.key === "ml" ? 1.4 : b.key === "random" || b.key === "benchmark" || b.key === "rule" ? 1.2 : .9, opacity: b.key === "ml" || b.key === "random" || b.key === "benchmark" ? .85 : .7 }));
    const fi = series.findIndex(x => x.key === focus);
    if (fi > 0) series.unshift(...series.splice(fi, 1));
    const band = isDay(st) && !hidden.has("luck") && es.random?.length ? luckBand(es.random, es.ml?.[0] ?? eqOpts.base) : null;
    eqOpts.band = band ? { ...band, color: v("--vwap") } : null;
    return { series, dates: eqSeries.dates, band: !!band };
  });
  let headline = $derived.by(() => {
    if (!st) return null;
    const today = et(new Date()).date, cap = st.capital || 10000;
    const startOf = (key: string) => eqPoints.find(p => p.s === key && et(new Date(p.t)).date === today)?.e ?? cap;
    // Big numbers only for the bot and its two yardsticks; every other book is in the table below.
    const rows = books(st).filter(b => ["ml", "random", "benchmark", "rule"].includes(b.key) && (b.key === "ml" || !hidden.has(b.key))).map(b => { const n = +b.p.equity || cap, s0 = startOf(b.key); return { b, chg: n / s0 - 1, usd: n - s0 }; });
    const ml = rows.find(r => r.b.key === "ml"), rnd = rows.find(r => r.b.key === "random");
    return { rows, gap: ml && rnd ? ml.chg - rnd.chg : null };
  });
  let bookRows = $derived.by(() => {
    if (!st) return [];
    const i = eqHover, hist = i >= 0 && eqSeries.dates[i], cap = st.capital || 10000;
    return books(st).map(b => {
      const series = (eqSeries as any)[b.key] as number[];
      const val = hist && series?.[i] != null ? series[i] : +b.p.equity || cap;
      return { b, val, cap, color: bookColor(b.key) };
    });
  });
  // Hover past the last point (or off the chart) shows the live value.
  let hero = $derived.by(() => {
    if (!st) return null;
    const b = books(st).find(x => x.key === focus) || books(st)[0], p = b?.p || {};
    const live = +p.equity || null, s: (number | null)[] = (eqSeries as Obj)[b?.key] || [], i = eqHover;
    const hovering = i >= 0 && i < s.length - 1 && s[i] != null;
    return { name: b?.key === "ml" ? (isDay(st) ? "DAY BOT" : "ML BOT") : b?.id + (b?.sim && b?.key !== "benchmark" ? " (SIM)" : ""),
      value: hovering ? s[i] : live, start: s.find(x => x != null) ?? live, at: hovering ? `${et(eqSeries.dates[i]).date.slice(5)} ${et(eqSeries.dates[i]).hm}` : null,
      cash: hovering || p.cash == null ? null : +p.cash, color: b?.key === "ml" ? COLORS.up : bookColor(b?.key) };
  });
  let eqDateLabel = $derived(eqHover >= 0 && eqSeries.dates[eqHover] ? `${et(eqSeries.dates[eqHover]).date} ${et(eqSeries.dates[eqHover]).hm}` : "LIVE");

  // Watchlist and decision panel
  let sig = $derived(st?.signals?.signals || {});
  let thr = $derived(threshold(st));
  const gauge = (c: number, scale: number) => {
    const w = Math.min(50, Math.abs(c) / scale * 50);
    return `<span class="gauge"><i style="left:${c >= 0 ? 50 : 50 - w}%;width:${w}%;background:${c >= 0 ? "var(--up)" : "var(--down)"}"></i><i class="z"></i></span>`;
  };
  let decision = $derived.by(() => {
    if (!st) return null;
    const s = st.signals?.signals?.[sel], model = st.model;
    const slot = st.signals ? `CUTOFF ${st.decisions?.find((d: Obj) => d.symbol === sel)?.cutoff || ""}` : "";
    const b = s && model?.mean ? breakdown(model, s.features) : null;
    const mx = b ? Math.max(.0012, ...b.parts.map(p => Math.abs(p.c))) : 1;
    const held = positionsOf(st.portfolios?.ml || {}).some(p => p.symbol === sel);
    const hist: any[] = isDay(st) ? slotHistory(st.decisions, view?.kind === "intra" ? view.bars : [], sel) : decisionHistory(st.decisions, daily[sel] || [], sel);
    const hmx = Math.max(.0015, ...hist.map(h => Math.abs(h.score)));
    return { s, b, mx, held, slot, hist, hmx };
  });

  // Positions, blotter, system
  let ml = $derived(st?.portfolios?.ml || {});
  let nav = $derived(+ml.equity || st?.capital || 10000);
  let positions = $derived(positionsOf(ml));
  let fills = $derived((st?.fills || []).filter((x: Obj) => x.strategy === "ml"));
  let orders: Obj[] = $derived(st?.orders || []);
  const statusOf = (o: Obj) => (o.status || "").toUpperCase();
  const age = (t: any) => t ? Math.max(0, Math.round((Date.now() - Date.parse(t)) / 1000)) + "s AGO" : "—";
  let sysState = $derived(!st ? null : st.stop_orders ? ["NEW ORDERS STOPPED", "down"] : st.paused ? ["PAUSED", "down"] : st.error ? ["BLOCKED", "down"] : ["RUNNING · ORDERS ENABLED", "up"]);
  let navHead = $derived.by(() => { const n = +ml.equity || 0, last = +ml.last_equity || 0; return { n, last }; });

  async function act(action: string) {
    try { await control(action, token); msg = `${action.toUpperCase()} OK`; msgOk = true; await sStatus.refresh(); }
    catch (e: any) { msg = e.message; msgOk = false; }
  }
  function applyCustom() { if (fromDate && toDate && fromDate <= toDate) range = { from: fromDate, to: toDate }; }
  const rangeOn = (r: Range) => typeof range === "string" && range === r;

  onMount(() => {
    let fetched = Date.now();
    poll(() => { if (view?.kind === "daily" && Date.now() - fetched < 6e5) return; fetched = Date.now(); return loadChart(true); }, 30000, 90000);
    poll(loadDaily, 600000, 600000);
    const onResize = () => { opts.fontSize = eqOpts.fontSize = fs(); };
    window.addEventListener("resize", onResize);
    return () => window.removeEventListener("resize", onResize);
  });
</script>

<div class="head">
  <div class="f name">TRADING LAB</div>
  <div class="mode"><b data-mode="stocks">STOCKS</b><b data-mode="crypto">CRYPTO</b><b data-mode="mm">MARKET MAKING</b></div>
  <div class="f"><span>ACCT</span><b>{!st ? "—" : st.mode === "demo" ? "DEMO (SYNTHETIC)" : isDay(st) ? "ALPACA PAPER · DAY" : "ALPACA PAPER"}</b></div>
  <div class="f"><span>NAV</span><b class="hi">{navHead.n ? f(navHead.n) : "—"}</b></div>
  <div class="f"><span>DAY</span><b>{#if navHead.n && navHead.last}<span class={cl(navHead.n - navHead.last)}>{sg(navHead.n - navHead.last)} ({sg((navHead.n / navHead.last - 1) * 100)}%)</span>{:else}—{/if}</b></div>
  <div class="f"><span>MODEL</span><b>{st?.model?.version ? (isDay(st) ? "intraday " : "ridge ") + st.model.version.split("-").pop() : st ? "NONE" : "—"}</b></div>
  <div class="f"><span>MKT</span><b>{#if !st}—{:else if st.calendar?.open}<span class="up">OPEN</span>{:else}<span class="dim">CLOSED</span>{/if}</b></div>
  <div class="f grow"></div>
  <div class="f"><a href="/aux" target="paperlab-aux" style="color:var(--label);text-decoration:none">AUX VIEW ↗</a></div>
  <div class="f hi">{et($now).hms} ET</div>
</div>
<div class="tabs" id="viewTabs"><button data-view="portfolio"><b>1</b>PORTFOLIO</button><button data-view="market"><b>2</b>MARKET</button><button data-view="leaderboard"><b>3</b>LEADERBOARD</button></div>

<main>
  <section class="p lbfull" style="grid-area: lb"><div class="body" style="padding:0"><Leaderboard /></div></section>
  <section class="p" style="grid-area: chart">
    <h2>
      <span class="seg">
        {#if universe.length > 8}
          <select class="tok" style="width:auto" bind:value={sel}>{#each universe as s (s)}<option>{s}</option>{/each}</select>
        {:else}
          {#each universe as s (s)}<button class:on={s === sel} onclick={() => (sel = s)}>{s}</button>{/each}
        {/if}
      </span>
      <span class="seg">{#each RANGES as r}<button class:on={rangeOn(r)} onclick={() => (range = r)}>{r}</button>{/each}</span>
      <span class="rng"><input type="date" bind:value={fromDate} max={todayET}><span>→</span><input type="date" bind:value={toDate} max={todayET}><button onclick={applyCustom}>GO</button></span>
      <span class="legend"><span><i style="background:var(--label)"></i>SMA20</span>{#if view?.vwap}<span><i style="background:var(--vwap)"></i>VWAP</span>{/if}
        <span><b class="up">▲</b> buy <b class="down">▼</b> sell</span></span>
      <span class="r">{view?.title || ""}</span>
    </h2>
    <div class="readout">
      {#if hover}{@const b = hover}{@const q = quotes[sel]}{@const ref = view?.kind === "intra" && q ? q.ref : b.o}{@const ch = b.c - ref}
        <span class="sym">{sel} US</span><span>O<b>{f(b.o)}</b></span><span>H<b>{f(b.h)}</b></span>
        <span>L<b>{f(b.l)}</b></span><span>C<b>{f(b.c)}</b></span><span class={cl(ch)}>{sg(ch)} ({sg(ch / ref * 100)}%)</span>
        <span>VOL<b>{(b.v / 1e6).toFixed(2)}M</b></span><span>{view?.label(b, 0, true) || ""}</span>
      {/if}
    </div>
    <div class="fill"><Candles bars={view?.bars || []} {opts} version={chartVersion} /></div>
  </section>

  <section class="p" style="grid-area: equity">
    <h2>EQUITY <span class="legend books">{#if st}{#each books(st) as b (b.key)}<button class:off={b.key !== "ml" && hidden.has(b.key)} disabled={b.key === "ml"} title={b.desc || b.name}
          onclick={() => toggle(b.key)}><i style="background:{bookColor(b.key)}"></i>{b.id.replace(" PICKS", "").replace(" HOLD", "")}{#if b.sim && b.key !== "benchmark" && b.key !== "random"}<em>SIM</em>{/if}</button>{/each}
        {#if isDay(st)}<button class="luck" class:off={hidden.has("luck")} title={LUCK_TIP} onclick={() => toggle("luck")}><i></i>LUCK RANGE{#if !eqChartData.band && !hidden.has("luck")}<em>NEEDS DATA</em>{/if}</button>{/if}{/if}</span>
      <span class="seg">{#each ["1D", "1W", "1M", "ALL"] as r}<button class:on={eqRange === r} onclick={() => (eqRange = r as any)}>{r}</button>{/each}</span><span class="r">{eqDateLabel}</span></h2>
    {#if hero && st}<Hero name={hero.name} color={hero.color} hint={focus === "ml" ? "click any line to see its numbers" : "click the bot's line or row to go back"} value={hero.value} start={hero.start} capital={st.capital || 10000} range={eqRange} at={hero.at} cash={hero.cash} />{/if}
    <div class="headline">
      {#if headline}
        {#each headline.rows as r (r.b.key)}
          <span class="h pick" class:focus={r.b.key === focus} role="button" tabindex="0" onclick={() => (focus = r.b.key)} onkeydown={e => e.key === "Enter" && (focus = r.b.key)}><span><span class="sw" style="background:{bookColor(r.b.key)}"></span>{r.b.id} TODAY</span>
            <b class={cl(r.chg)}>{sg(r.chg * 100)}%</b><span class={cl(r.usd)}>{sg(r.usd)}</span></span>
        {/each}
        {#if headline.gap != null}<span class="h gap"><span>VS RANDOM</span><b class={cl(headline.gap)}>{sg(headline.gap * 100)}%</b></span>{/if}
      {/if}
    </div>
    <div class="body" style="flex:none;overflow:visible;padding-bottom:2px">
      <table>
        {#if st}
          <thead><tr><th>BOOK</th><th>EQUITY</th><th>TOTAL%</th><th>MAX DD</th><th>CASH</th><th>TURN</th></tr></thead>
          <tbody>
            {#each bookRows as r (r.b.key)}
              <tr class="pick" class:focus={r.b.key === focus} class:dimrow={r.b.key !== "ml" && hidden.has(r.b.key)} title={r.b.desc} onclick={() => { if (r.b.key === "ml" || !hidden.has(r.b.key)) focus = r.b.key; }}><td><span class="sw" style="background:{r.color}"></span>{r.b.id}{#if r.b.sim && r.b.key !== "benchmark"}<span class="dim">&nbsp;(sim)</span>{/if}</td><td class="hi">{f(r.val)}</td>
                <td class={cl(r.val - r.cap)}>{sg((r.val / r.cap - 1) * 100)}%</td><td class="down">{sg((+r.b.p.drawdown || 0) * 100)}%</td>
                <td>{f(+r.b.p.cash || 0)}</td><td>{f(+r.b.p.turnover || 0)}x</td></tr>
            {/each}
          </tbody>
        {/if}
      </table>
    </div>
    <div class="fill"><Equity series={eqChartData.series} dates={eqChartData.dates} opts={eqOpts} /></div>
  </section>

  <section class="p" style="grid-area: book">
    <h2>POSITIONS<span class="r">{isDay(st) ? "10% each · top 5 · flat by 15:50" : "max 20% / symbol"}</span></h2>
    <div class="body" style="flex:none">
      <table>
        {#if st}
          <thead><tr><th>SYM</th><th>QTY</th><th>AVG</th><th>LAST</th><th>MKT VAL</th><th>WT%</th><th>UNRL P&amp;L</th></tr></thead>
          <tbody>
            {#each positions as p (p.symbol)}{@const last = quotes[p.symbol]?.px ?? p.px}{@const mv = last * p.qty}{@const pl = (last - p.avg) * p.qty}
              <tr><td class="sym">{p.symbol}</td><td>{p.qty}</td><td>{f(p.avg)}</td><td class="hi">{f(last)}</td><td>{f(mv)}</td><td>{f(mv / nav * 100, 1)}</td><td class={cl(pl)}>{sg(pl)}</td></tr>
            {:else}
              <tr><td colspan="7" class="dim">FLAT · {f(+ml.cash || nav)} CASH</td></tr>
            {/each}
          </tbody>
        {/if}
      </table>
    </div>
    <h2>ORDER BLOTTER<span class="r">latest</span></h2>
    <div class="body" style="flex:1">
      <table>
        {#if st}
          <thead><tr><th>TIME</th><th>SIDE</th><th>SYM</th><th>QTY</th><th>PRICE</th><th>STATUS</th><th>ID</th></tr></thead>
          <tbody>
            {#each orders.slice(0, 20) as o}
              {@const fill = fills.find((x: Obj) => x.symbol === o.symbol && x.side === o.side)}{@const t = o.created_at || o.time || fill?.time}{@const s = statusOf(o)}
              <tr><td class="dim">{t ? et(new Date(t)).date.slice(5) + " " + et(new Date(t)).hms : "—"}</td>
                <td class={o.side === "buy" ? "up" : "down"}>{(o.side || "").toUpperCase()}</td><td class="sym">{o.symbol}</td><td>{o.qty}</td>
                <td class="hi">{fill ? f(+fill.price) : "—"}</td><td class={/FILL/.test(s) ? "up" : /REJECT|CANCEL|EXPIRE|FAIL/.test(s) ? "down" : ""}>{s}</td>
                <td class="dim" title={o.client_order_id || ""}>{shortOrderId(String(o.client_order_id || ""))}</td></tr>
            {:else}
              <tr><td colspan="7" class="dim">NO ORDERS YET</td></tr>
            {/each}
          </tbody>
        {/if}
      </table>
    </div>
  </section>

  <div class="side">
    <section class="p">
      <h2>WATCHLIST · SIGNALS<span class="r">{st ? `${isDay(st) ? "top 5 picks above" : "buy if score >"} ${sg(thr, 5)}` : ""}</span></h2>
      <div class="body">
        <table class="click">
          {#if st}
            <thead><tr><th>SYM</th><th>LAST</th><th>CHG</th><th>CHG%</th><th>20D</th><th>SCORE</th><th>SIG</th></tr></thead>
            <tbody>
              {#each universe as s (s)}{@const q = quotes[s]}{@const ch = q ? q.px - q.ref : 0}{@const sc = sig[s]?.score}{@const closes = (daily[s] || []).slice(-20).map(b => b.c)}
                <tr class:sel={s === sel} onclick={() => (sel = s)}><td class="sym">{s}</td>
                  <td class="hi px">{q ? f(q.px) : "—"}</td><td class={cl(ch)}>{q ? sg(ch) : ""}</td>
                  <td class={cl(ch)}>{q ? sg(ch / q.ref * 100) + "%" : ""}</td>
                  <td>{#if closes.length > 1}{@html spark(closes, 56, 14, COLORS.up, COLORS.down)}{/if}</td>
                  <td class="hi">{sc != null ? sg(sc, 5) : "—"}</td>
                  <td class={sc > thr ? "up" : "dim"}>{sc == null ? "—" : sc > thr ? (isDay(st) ? "PICK" : "BUY") : isDay(st) ? "—" : "CASH"}</td></tr>
              {/each}
            </tbody>
          {/if}
        </table>
      </div>
    </section>
    <section class="p">
      <h2>ML DECISION · <span class="sym">{sel}</span>{#if decision}<span class="r">{decision.slot} · {isDay(st) ? "NEXT 30-MIN" : "NEXT-SESSION"} RETURN</span>{/if}</h2>
      <div class="body">
        {#if decision}
          {#if !decision.b || !decision.s}
            <div class="empty">No signal yet. The first one is computed at the next decision slot during market hours.</div>
          {:else}
            {@const d = decision}{@const b = d.b!}
            <table><thead><tr><th>FEATURE</th><th>VALUE</th><th>Z</th><th>WEIGHT</th><th>CONTRIB</th><th style="width:28%"></th></tr></thead><tbody>
              {#each b.parts as p}
                <tr><td>{featureLabel(st, p.k)}</td><td class={cl(p.x)}>{sg(p.x * 100)}%</td><td>{sg(p.z)}</td>
                  <td class="dim">{sg(p.w * 1e4, 1)}bp</td><td class={cl(p.c)}>{sg(p.c * 1e4, 1)}bp</td><td>{@html gauge(p.c, d.mx)}</td></tr>
              {/each}
              <tr><td>INTERCEPT</td><td></td><td></td><td></td><td class={cl(b.intercept)}>{sg(b.intercept * 1e4, 1)}bp</td><td>{@html gauge(b.intercept, d.mx)}</td></tr>
            </tbody></table>
            <div class="verdict"><span>SCORE <b class="hi">{sg(d.s.score * 1e4, 1)}bp</b> <span class="dim">vs threshold {sg(thr * 1e4, 1)}bp</span></span>
              <b class={d.s.score > thr ? "up" : "dim"}>{d.s.score > thr ? (isDay(st) ? "CANDIDATE · TOP 5 GET 10%" : "BUY · HOLD UP TO 20%") : d.held ? "EXIT TO CASH" : "STAY IN CASH"}</b></div>
          {/if}
          <div class="sub">RECENT {isDay(st) ? "SLOTS" : "DECISIONS"} · {sel}</div>
          {#if decision.hist.length}
            <table><thead><tr><th>{isDay(st) ? "SLOT" : "SESSION"}</th><th>SCORE</th><th style="width:34%"></th><th>ACTION</th><th>{isDay(st) ? "NEXT 30M" : "NEXT DAY"}</th><th>RESULT</th></tr></thead><tbody>
              {#each decision.hist as h}
                <tr><td class="dim">{isDay(st) ? h.session : h.session.slice(5)}</td><td class="hi">{sg(h.score * 1e4, 1)}bp</td><td>{@html gauge(h.score, decision.hmx)}</td>
                  <td class={h.buy ? "up" : h.action === "SELL" ? "down" : "dim"}>{h.action || (h.buy ? "BUY" : "CASH")}</td><td class={h.r == null ? "dim" : cl(h.r)}>{h.r == null ? "PENDING" : sg(h.r * 100) + "%"}</td>
                  <td class={h.r == null || !h.buy ? "dim" : h.r > 0 ? "up" : "down"}>{h.r == null ? "…" : !h.buy ? "—" : h.r > 0 ? "HIT" : "MISS"}</td></tr>
              {/each}
            </tbody></table>
          {:else}
            <div class="empty">No decisions recorded yet.</div>
          {/if}
        {/if}
      </div>
    </section>
    <section class="p">
      <h2>SYSTEM<span class="r">paper</span></h2>
      <div class="body">
        <dl class="kv">
          {#if st}{@const data = st.data || {}}{@const n = nextDecision(st)}
            <dt>STATE</dt><dd><span class={sysState?.[1]}>{sysState?.[0]}</span></dd>
            <dt>LAST TICK</dt><dd>{st.updated ? `${et(new Date(st.updated)).hms} ET · ${($now, age(st.updated))}` : "—"}</dd>
            <dt>DATA</dt><dd>{data.retrieved_at ? `IEX · ${($now, age(data.retrieved_at))}` : "IEX · AWAITING FIRST SLOT"}</dd>
            <dt>NEXT</dt><dd>{n ? `${et(n).date.slice(5)} ${et(n).hm} ET` : "—"}</dd>
            <dt>OPEN ORDERS</dt><dd>{orders.filter((o: Obj) => !/FILL|CANCEL|REJECT|EXPIRE/.test(statusOf(o))).length}</dd>
            <dt>ERROR</dt><dd>{#if st.error}<span class="down">{st.error}</span>{:else}NONE{/if}</dd>
            <dt>LAST EVENT</dt><dd>{st.events?.[0]?.message || "—"}</dd>
          {/if}
        </dl>
        <div class="ctl">
          <input class="tok" type="password" placeholder="control token" autocomplete="off" bind:value={token} onchange={() => store.set("paperlab-token", token)}>
          <button onclick={() => act(st?.paused ? "resume" : "pause")}>{st?.paused ? "RESUME" : "PAUSE"}</button>
          <button onclick={() => act(st?.stop_orders ? "enable" : "stop")}>{st?.stop_orders ? "ENABLE NEW ORDERS" : "STOP NEW ORDERS"}</button>
        </div>
        <div class="msg">{#if msg}<span class={msgOk ? "up" : "down"}>{msg}</span>{/if}</div>
      </div>
    </section>
  </div>
</main>

<div class="status">
  {#if unreachable && !st}<div class="alert">● SERVICE UNREACHABLE · {unreachable}</div>
  {:else if st}<div class={st.error ? "alert" : "up"}>● {st.error ? "ATTENTION" : "CONNECTED"}</div><div>RECON 60s</div><div>SLOTS {isDay(st) ? "15m · 09:45–15:30 · FLAT 15:50" : "30m"}</div>
    <div>{st.mode === "demo" ? "DEMO DATA" : "PAPER MONEY ONLY"}</div>{/if}
</div>
