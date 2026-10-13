<script lang="ts">
  // Second monitor, stocks mode: trading-app view of the stock bot.
  import { onMount, untrack } from "svelte";
  import Candles from "./Candles.svelte";
  import Equity from "./Equity.svelte";
  import Hero from "./Hero.svelte";
  import Leaderboard from "./Leaderboard.svelte";
  import { spark, luckBand, type Bar } from "../charts";
  import {
    RANGES, et, fmtNum as f, signed as sg, money, tone as cl, getBars, loadView, applyQuote, fillMarkers, breakdown, decisionHistory,
    equitySeries, books, bookColor as paletteColor, hiddenBooks, saveHiddenBooks, positionsOf, isDay, threshold, featureLabel, nextDecision, universeOf, poll, type Obj, type Range, type View,
  } from "../live";
  import { sStatus, sQuotes, sEquity } from "../stock-stores";
  import { now } from "../stores";

  const statusStore = sStatus.store, quotesStore = sQuotes.store;
  const css = getComputedStyle(document.documentElement), v = (k: string) => css.getPropertyValue(k).trim();
  const COLORS = { up: v("--up"), down: v("--down"), grid: "#161616", axis: "#6b6b6b", axisLine: "#262626", cross: "#9a9a9a",
    crossTag: "#2a2a2a", crossText: "#fff", tagText: "#000", sma: v("--sma"), vwap: v("--vwap") };
  const FONT = "IBM Plex Mono";
  const NAMES: Record<string, string> = { SPY: "SPDR S&P 500 ETF", QQQ: "Invesco QQQ Trust", IWM: "iShares Russell 2000", DIA: "SPDR Dow Jones", TLT: "iShares 20+ Yr Treasury",
    XLK: "Technology Select", XLF: "Financial Select", XLE: "Energy Select", XLV: "Health Care Select", XLY: "Consumer Discretionary", XLP: "Consumer Staples",
    XLI: "Industrial Select", XLU: "Utilities Select", XLB: "Materials Select", XLRE: "Real Estate Select", XLC: "Communication Services",
    AAPL: "Apple", MSFT: "Microsoft", NVDA: "NVIDIA", AMZN: "Amazon", META: "Meta Platforms", GOOGL: "Alphabet", TSLA: "Tesla", AMD: "Advanced Micro Devices",
    AVGO: "Broadcom", JPM: "JPMorgan Chase", NFLX: "Netflix", COST: "Costco", LLY: "Eli Lilly", UNH: "UnitedHealth", XOM: "Exxon Mobil" };
  const fs = () => parseFloat(getComputedStyle(document.body).fontSize) * .92;
  const lower = (s: string) => s.charAt(0) + s.slice(1).toLowerCase();
  const bookColor = (k: string) => paletteColor(k, v);
  // Standings rows toggle each book's line on the chart (shared with the main terminal); the bot always shows.
  let hidden = $state(hiddenBooks());
  const toggle = (k: string) => { if (k === "ml") return; const h = new Set(hidden); h.has(k) ? h.delete(k) : h.add(k); hidden = h; saveHiddenBooks(h); };

  let st: Obj | null = $derived($statusStore.data);
  let quotes = $derived($quotesStore.data || {});
  let universe: string[] = $derived(st ? universeOf(st) : []);
  let sel = $state(""), range: Range = $state("1D"), eqRange: "1D" | "1W" | "1M" | "ALL" = $state("1D"), tab = $state("pos");
  let view: View | null = $state(null), chartVersion = $state(0), hover: Bar | null = $state(null), eqHover = $state(-1);
  let daily: Record<string, Bar[]> = $state({}), intraSpark: Record<string, number[]> = $state({});
  const todayET = et(new Date()).date;
  let fromDate = $state(new Date(Date.now() - 62 * 864e5).toISOString().slice(0, 10)), toDate = $state(todayET);
  let eqStore = $derived(sEquity(eqRange).store);
  let eqPoints: Obj[] = $derived($eqStore.data?.points || []);

  $effect(() => { if (universe.length && !universe.includes(sel)) sel = universe.includes("QQQ") ? "QQQ" : universe[0]; });

  const opts: Obj = { colors: COLORS, font: FONT, fontSize: fs(), sma: 20, vwap: true, axisW: 72, markers: [], emptyText: "Loading",
    timeLabel: (b: Bar, i: number, full: boolean) => view ? view.label(b, i, full) : "",
    onHover: (b: Bar) => { hover = b ?? null; } };
  let viewKey = "";
  async function loadChart(force = false) {
    if (!sel) return;
    const key = JSON.stringify([sel, range]);
    if (!force && key === viewKey && view) return;
    try {
      const next = await loadView(sel, range);
      if (JSON.stringify([sel, range]) !== key) return;
      view = next; viewKey = key; opts.emptyText = "No bars in range";
      if (range === "1D") intraSpark = { ...intraSpark, [sel]: next.bars.map(b => b.c) };
    } catch {
      view = null; viewKey = key; opts.emptyText = st?.mode === "demo" ? "No market data in demo mode" : "Market data unavailable";
    }
  }
  $effect(() => { void sel; void range; loadChart(); });
  $effect(() => {
    opts.fontSize = fs(); opts.vwap = !!view?.vwap; opts.tickAt = view?.tickAt; opts.prevClose = quotes[sel]?.ref;
    opts.markers = view ? fillMarkers(view, st?.fills, sel).map(m => ({ ...m, label: (m.side === "B" ? "Buy " : "Sell ") + m.label.split(" ")[1] })) : [];
    untrack(() => chartVersion++);
  });
  $effect(() => { if (applyQuote(view, quotes[sel])) untrack(() => chartVersion++); });

  async function loadDaily() {
    const list = universe.slice();
    if (!list.length) return;
    const end = et(new Date()).date, start = new Date(Date.now() - 50 * 864e5).toISOString().slice(0, 10);
    const out: Record<string, Bar[]> = {};
    await Promise.all(list.map(async s => { try { out[s] = await getBars(s, "1Day", start, end); } catch { /* optional */ } }));
    daily = out;
  }
  $effect(() => { if (universe.length) untrack(() => loadDaily()); });

  let head = $derived.by(() => { const q = quotes[sel], bar = hover || view?.bars[view.bars.length - 1]; return { q, bar, ch: q ? q.px - q.ref : 0 }; });
  let sig = $derived(st?.signals?.signals || {});
  let thr = $derived(threshold(st));

  let signal = $derived.by(() => {
    if (!st) return null;
    const s = st.signals?.signals?.[sel], model = st.model;
    if (!s || !model?.mean) return { s: null } as Obj;
    const lim = .0025, pos = (x: number) => 50 + Math.max(-1, Math.min(1, x / lim)) * 50;
    const b = breakdown(model, s.features), mx = Math.max(...b.parts.map(p => Math.abs(p.c)), 1e-9);
    return { s, b, mx, pos, buy: s.score > thr };
  });

  // Equity card + standings
  const eqOpts: Obj = { tipLabel: (d: Date) => `${et(d).date} ${et(d).hm} ET`, colors: COLORS, font: FONT, fontSize: fs() * .9, axisW: 56, base: 10000, emptyText: "No snapshots yet",
    percent: true, dateLabel: (d: Date, span = 0) => span < 36 * 36e5 ? et(d).hm : et(d).md, onHover: (i: number) => { eqHover = i; }, onPick: (k: string) => { focus = k; } };
  // The selected book (shared idea with the main terminal): drawn as the main line; the headline follows it.
  let focus = $state("ml");
  $effect(() => { if (focus !== "ml" && hidden.has(focus)) focus = "ml"; });
  let eqSeries = $derived(equitySeries(eqPoints, eqRange));
  let eqChart = $derived.by(() => {
    if (!st) return { series: [], dates: [] as Date[] };
    eqOpts.fontSize = fs() * .9; eqOpts.base = st.capital || 10000;
    const es = eqSeries as Obj;
    const others = books(st).filter(b => b.key !== "ml" && !hidden.has(b.key) && es[b.key]?.length)
      .map(b => ({ key: b.key, values: es[b.key], color: bookColor(b.key), name: b.name + (b.sim && b.key !== "benchmark" ? " (sim)" : ""), width: 1, opacity: .7 }));
    const band = isDay(st) && !hidden.has("luck") && es.random?.length ? luckBand(es.random, es.ml?.[0] ?? eqOpts.base) : null;
    eqOpts.band = band ? { ...band, color: v("--vwap") } : null;
    const series = [{ key: "ml", values: eqSeries.ml, color: COLORS.up, name: isDay(st) ? "Day bot" : "ML ridge", width: 1.4, opacity: .85 }, ...others];
    const fi = series.findIndex(x => x.key === focus);
    if (fi > 0) series.unshift(...series.splice(fi, 1));
    return { series, dates: eqSeries.dates, band: !!band };
  });
  let hero = $derived.by(() => {
    if (!st) return null;
    const b = books(st).find(x => x.key === focus) || books(st)[0], p = b?.p || {};
    const live = +p.equity || null, s: (number | null)[] = (eqSeries as Obj)[b?.key] || [], i = eqHover;
    const hovering = i >= 0 && i < s.length - 1 && s[i] != null;
    return { name: b?.key === "ml" ? (isDay(st) ? "DAY BOT" : "ML BOT") : b?.id + (b?.sim && b?.key !== "benchmark" ? " (SIM)" : ""),
      value: hovering ? s[i] : live, start: s.find(x => x != null) ?? live, at: hovering ? `${et(eqSeries.dates[i]).date.slice(5)} ${et(eqSeries.dates[i]).hm}` : null,
      cash: hovering || p.cash == null ? null : +p.cash, color: b?.key === "ml" ? COLORS.up : bookColor(b?.key) };
  });
  let race = $derived.by(() => {
    if (!st) return [];
    const cap = st.capital || 10000;
    return books(st).map(b => ({ ...b, e: +b.p.equity || cap, c: bookColor(b.key) })).sort((a, b) => b.e - a.e).map(b => ({ ...b, t: b.e / cap - 1 }));
  });
  let topBar = $derived.by(() => {
    const ml = st?.portfolios?.ml || {}, cap = st?.capital || 10000, nav = +ml.equity || 0, last = +ml.last_equity || 0;
    return { ml, cap, nav, last, open: !!st?.calendar?.open };
  });
  const age = (t: any) => t ? Math.max(0, Math.round((Date.now() - Date.parse(t)) / 1000)) + "s ago" : "—";
  let sysState = $derived(!st ? null : st.stop_orders ? ["New orders stopped", "down"] : st.paused ? ["Paused", "down"] : st.error ? ["Blocked", "down"] : ["Running", "up"]);

  // Bottom tabs
  let posTab = $derived.by(() => {
    const ml = st?.portfolios?.ml || {}, nav = +ml.equity || st?.capital || 10000;
    return { ml, nav, rows: positionsOf(ml) };
  });
  let fills = $derived((st?.fills || []).filter((x: Obj) => x.strategy === "ml"));
  let decRows: any[] = $derived(!st ? [] : isDay(st)
    ? (st.decisions || []).filter((d: Obj) => d.output?.score != null).slice(0, 60).map((d: Obj) => ({ s: d.symbol, session: `${et(new Date(d.time)).md} ${d.slot || ""}`, score: d.output.score, buy: d.action === "BUY" || d.action === "HOLD", action: d.action, r: null }))
    : universe.flatMap(s => decisionHistory(st!.decisions, daily[s] || [], s, 5).map(h => ({ s, ...h }))).sort((a, b) => b.session.localeCompare(a.session)));

  function applyCustom() { if (fromDate && toDate && fromDate <= toDate) range = { from: fromDate, to: toDate }; }
  const rangeOn = (r: Range) => typeof range === "string" && range === r;

  onMount(() => {
    let fetched = Date.now();
    poll(() => { if (view?.kind === "daily" && Date.now() - fetched < 6e5) return; fetched = Date.now(); return loadChart(true); }, 30000, 90000);
    poll(loadDaily, 600000, 600000);
    const onResize = () => { opts.fontSize = fs(); eqOpts.fontSize = fs() * .9; };
    window.addEventListener("resize", onResize);
    return () => window.removeEventListener("resize", onResize);
  });
</script>

<header class="top">
  <div class="brand"><i></i>TRADING LAB</div>
  <span class="modes"><button data-mode="stocks">Stocks</button><button data-mode="crypto">Crypto</button><button data-mode="mm">Market making</button></span>
  <div class="stat"><span class="l">Net value</span><span class="v">{topBar.nav ? money(topBar.nav) : "—"}</span></div>
  <div class="stat"><span class="l">Today</span><span class="v">{#if topBar.nav && topBar.last}<span class={cl(topBar.nav - topBar.last)}>{sg(topBar.nav - topBar.last)} ({sg((topBar.nav / topBar.last - 1) * 100)}%)</span>{:else}—{/if}</span></div>
  <div class="stat"><span class="l">Cash</span><span class="v">{topBar.ml.cash != null ? money(+topBar.ml.cash) : "—"}</span></div>
  <div class="stat"><span class="l">Since start</span><span class="v">{#if topBar.nav}<span class={cl(topBar.nav - topBar.cap)}>{sg((topBar.nav / topBar.cap - 1) * 100)}%</span>{:else}—{/if}</span></div>
  <span class="grow"></span>
  <span class="mkt"><b style="background:{topBar.open ? 'var(--up)' : 'var(--faint)'}"></b><span>{st ? (topBar.open ? "Market open" : "Market closed") : "—"}</span> · <span>{et($now).hms}</span> ET</span>
  <a class="btn" href="/" target="paperlab-main" style="text-decoration:none">Terminal ↗</a>
</header>

<div class="app">
  <aside class="col left">
    <div class="ph"><h3 class="cond">Watchlist</h3><span class="muted" style="font-size:.82em">Model signal</span></div>
    <div class="scroll">
      {#if st}
        {#each universe as s (s)}{@const q = quotes[s]}{@const ch = q ? q.px - q.ref : 0}{@const sc = sig[s]?.score}
          {@const line = intraSpark[s]?.length > 1 ? intraSpark[s] : (daily[s] || []).slice(-20).map(b => b.c)}
          <!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_static_element_interactions -->
          <div class="wl-row" class:sel={s === sel} onclick={() => (sel = s)}>
            <span class="wl-sym">{s}</span><span class="wl-px">{q ? f(q.px) : "—"}</span>
            <span class="wl-name">{NAMES[s] || ""}</span><span class="wl-ch {cl(ch)}">{q ? sg(ch / q.ref * 100) + "%" : ""}</span>
            <div class="wl-spark">{#if line.length > 1}{@html spark(line, 150, 22, COLORS.up, COLORS.down)}{:else}<span></span>{/if}
              <span class="sig {sc > thr ? 'buy' : 'cash'} cond">{sc == null ? "—" : sc > thr ? (isDay(st) ? "Pick" : "Buy") : isDay(st) ? "—" : "Cash"}</span></div>
          </div>
        {/each}
      {/if}
    </div>
  </aside>

  <section class="center">
    <div class="symhead">
      <div><div class="t">{sel}</div><div class="n">{NAMES[sel] || ""}</div></div>
      <div class="price">{head.q ? f(head.q.px) : "—"}</div><div class="chg {cl(head.ch)}">{head.q ? `${sg(head.ch)} (${sg(head.ch / head.q.ref * 100)}%)` : ""}</div>
      {#if head.bar}{@const bar = head.bar}
        <div class="ohlc"><span>O<b>{f(bar.o)}</b></span><span>H<b>{f(bar.h)}</b></span><span>L<b>{f(bar.l)}</b></span><span>C<b>{f(bar.c)}</b></span>
          <span>Vol<b>{(bar.v / 1e6).toFixed(2)}M</b></span><span>{view?.label(bar, 0, true) || ""}</span></div>
      {/if}
    </div>
    <div class="chartbox">
      <div class="toolbar">
        <div class="legend" style="padding:0"><span><i style="background:var(--sma)"></i>SMA 20</span>{#if view?.vwap}<span><i style="background:var(--vwap)"></i>VWAP</span>{/if}<span>▲ bot buy &nbsp;▼ bot sell</span><span class="muted">{view ? lower(view.title) : ""}</span></div>
        <div class="tfs">
          <span style="display:flex;gap:2px">{#each RANGES as r}<button class:on={rangeOn(r)} onclick={() => (range = r)}>{r}</button>{/each}</span>
          <span class="custom"><input type="date" bind:value={fromDate} max={todayET}><span>to</span><input type="date" bind:value={toDate} max={todayET}><button onclick={applyCustom}>Apply</button></span>
        </div>
      </div>
      <div class="fill"><Candles bars={view?.bars || []} {opts} version={chartVersion} /></div>
    </div>
    <div class="bottom">
      <div class="btabs">
        {#each [["pos", "Positions"], ["ord", "Orders"], ["dec", "Decisions"], ["perf", "Performance"]] as [k, label]}<button class:on={tab === k} onclick={() => (tab = k)}>{label}</button>{/each}
      </div>
      <div class="scroll">
        {#if st}
          {#if tab === "pos"}
            <table><thead><tr><th>Symbol</th><th>Shares</th><th>Avg cost</th><th>Last</th><th>Market value</th><th>Weight</th><th>Today</th><th>Unrealized</th></tr></thead><tbody>
              {#each posTab.rows as p (p.symbol)}{@const q = quotes[p.symbol]}{@const px = q?.px ?? p.px}{@const mv = px * p.qty}{@const pl = (px - p.avg) * p.qty}{@const d = q ? (q.px - q.ref) * p.qty : 0}
                <tr><td class="tsym">{p.symbol}</td><td>{p.qty}</td><td>{f(p.avg)}</td><td class="hi">{f(px)}</td><td>{money(mv)}</td>
                  <td>{(mv / posTab.nav * 100).toFixed(1)}%</td><td class={cl(d)}>{sg(d)}</td><td class={cl(pl)}>{sg(pl)} ({sg((px / p.avg - 1) * 100)}%)</td></tr>
              {/each}
              <tr><td class="tsym">Cash</td><td></td><td></td><td></td><td>{money(+posTab.ml.cash || 0)}</td><td>{((+posTab.ml.cash || 0) / posTab.nav * 100).toFixed(1)}%</td><td></td><td></td></tr>
            </tbody></table>
          {:else if tab === "ord"}
            {#if !(st.orders || []).length}<div class="muted" style="padding:14px 16px">No orders yet.</div>
            {:else}
              <table><thead><tr><th>Time</th><th>Side</th><th>Symbol</th><th>Qty</th><th>Fill price</th><th>Amount</th><th>Status</th></tr></thead><tbody>
                {#each st.orders.slice(0, 30) as o}{@const fill = fills.find((x: Obj) => x.symbol === o.symbol && x.side === o.side)}{@const t = o.created_at || o.time || fill?.time}
                  <tr><td class="muted">{t ? `${et(new Date(t)).md} ${et(new Date(t)).hms}` : "—"}</td><td class={o.side === "buy" ? "up" : "down"} style="font-weight:600">{o.side === "buy" ? "Buy" : "Sell"}</td>
                    <td class="tsym">{o.symbol}</td><td>{o.qty}</td><td>{fill ? f(+fill.price) : "—"}</td><td>{fill ? money(+fill.price * +fill.qty) : "—"}</td><td>{o.status}</td></tr>
                {/each}
              </tbody></table>
            {/if}
          {:else if tab === "dec"}
            {#if !decRows.length}<div class="muted" style="padding:14px 16px">No decisions recorded yet.</div>
            {:else}
              <table><thead><tr><th>Session</th><th>Symbol</th><th>Prediction</th><th>Threshold</th><th>Decision</th><th>Next day</th><th>Result</th></tr></thead><tbody>
                {#each decRows as h}
                  <tr><td class="muted">{h.session}</td><td class="tsym">{h.s}</td><td class={cl(h.score)}>{sg(h.score * 100, 3)}%</td><td class="muted">{sg(thr * 100, 3)}%</td>
                    <td style="color:{h.buy ? 'var(--accent)' : h.action === 'SELL' ? 'var(--down)' : 'var(--muted)'};font-weight:600">{h.action ? h.action.charAt(0) + h.action.slice(1).toLowerCase() : h.buy ? "Buy" : "Cash"}</td>
                    <td class={h.r == null ? "muted" : cl(h.r)}>{h.r == null ? "Pending" : sg(h.r * 100) + "%"}</td>
                    <td class={h.r == null || !h.buy ? "muted" : h.r > 0 ? "up" : "down"}>{h.r == null ? "…" : !h.buy ? "—" : h.r > 0 ? "Hit" : "Miss"}</td></tr>
                {/each}
              </tbody></table>
            {/if}
          {:else}
            {@const cap = st.capital || 10000}{@const test = st.model?.test || {}}
            <table><thead><tr><th>Strategy</th><th>Live value</th><th>Live return</th><th>Max drawdown</th><th>Turnover</th><th>Backtest (test)</th><th>Backtest max DD</th></tr></thead><tbody>
              {#each books(st) as b (b.key)}{@const e = +b.p.equity || cap}{@const t = e / cap - 1}{@const bt = isDay(st) ? null : test[b.key]}
                <tr><td class="tsym"><span style="display:inline-block;width:8px;height:8px;background:{b.key === "random" ? v("--accent") : bookColor(b.key)};margin-right:8px"></span>{b.name}{#if b.note}<span class="muted" title={b.note}> · flat</span>{/if}</td><td>{money(e)}</td>
                  <td class={cl(t)}>{sg(t * 100)}%</td><td class="down">{sg((+b.p.drawdown || 0) * 100)}%</td><td>{f(+b.p.turnover || 0)}×</td>
                  <td class={bt ? cl(bt.return_pct) : ""}>{bt ? sg(bt.return_pct) + "%" : "—"}</td><td class="down">{bt ? sg(bt.drawdown_pct) + "%" : "—"}</td></tr>
              {/each}
            </tbody></table>
          {/if}
        {/if}
      </div>
    </div>
  </section>

  <aside class="col right scroll">
    <div class="card">
      <div class="ph" style="padding:12px 0 6px"><h3 class="cond">{isDay(st) ? "Day bot · paper account" : "ML Ridge · paper account"}</h3>
        <span class="eqr">{#each [["1D", "1D"], ["1W", "1W"], ["1M", "1M"], ["ALL", "All"]] as [k, label]}<button class:on={eqRange === k} onclick={() => (eqRange = k as any)}>{label}</button>{/each}</span></div>
      {#if hero && st}<div class="herobox"><Hero compact name={hero.name} color={hero.color} value={hero.value} start={hero.start} capital={st.capital || 10000} range={eqRange} at={hero.at} cash={hero.cash} /></div>{/if}
      <div class="eqbox"><Equity series={eqChart.series} dates={eqChart.dates} opts={eqOpts} /></div>
      {#if isDay(st)}<button class="luckkey" class:off={hidden.has("luck")} onclick={() => toggle("luck")}
        title="Where a random picker would land 90% of the time, from reshuffling the Random picks book's own moves 400 times. Above the band hints at skill; inside it looks like luck."><i></i>Luck range{#if !eqChart.band && !hidden.has("luck")}<span class="muted"> · needs more data</span>{/if}</button>{/if}
    </div>
    <div class="card">
      <div class="ph" style="padding:12px 0 6px"><h3 class="cond">Standings</h3><span class="muted" style="font-size:.82em">click a book to see its numbers · ● shows/hides</span></div>
      <div class="race">
        {#each race as b, i (b.key)}
          <span class="rank">{i + 1}</span><button class="nm" class:focus={b.key === focus} class:off={b.key !== "ml" && hidden.has(b.key)} title={b.desc || (b.key === "ml" ? "The real bot" : b.name)} onclick={() => { if (b.key === "ml" || !hidden.has(b.key)) focus = b.key; }}><i style="background:{b.c}"></i>{b.name}{#if b.sim && b.key !== "benchmark"}<em> sim</em>{/if}</button><span class="hi">{money(b.e, 0)}</span><span class={cl(b.t)} style="font-weight:600">{sg(b.t * 100)}%</span>
          <button class="eye" class:off={hidden.has(b.key)} disabled={b.key === "ml"} title={b.key === "ml" ? "The bot always shows" : hidden.has(b.key) ? "Show on chart" : "Hide from chart"} onclick={() => toggle(b.key)}>{hidden.has(b.key) ? "○" : "●"}</button>
        {/each}
      </div>
    </div>
    <div class="card"><Leaderboard compact /></div>
    <div class="card">
      {#if signal && signal.s}{@const sg2 = signal}
        <div class="ph" style="padding:12px 0 6px"><h3 class="cond">Model signal · {sel}</h3><span class="muted" style="font-size:.82em">latest decision</span></div>
        <div class="bigv {sg2.s.score > 0 ? 'up' : 'down'}">{sg(sg2.s.score * 100, 3)}%</div><div class="muted">predicted {isDay(st) ? "next 30-minute" : "next-session"} return</div>
        <div class="meter"><div class="bar" style="left:{Math.min(50, sg2.pos(sg2.s.score))}%;width:{Math.abs(sg2.pos(sg2.s.score) - 50)}%;background:{sg2.s.score >= 0 ? 'var(--up)' : 'var(--down)'}"></div>
          <div class="zero"></div><div class="mk" style="left:{sg2.pos(thr)}%" title="Threshold"></div></div>
        <div class="scale"><span>−0.25%</span><span>0</span><span>{isDay(st) ? "pick" : "buy"} at {sg(thr * 100, 3)}%</span><span>+0.25%</span></div>
        <div class="verdict"><span class="muted">Decision</span><b style="color:{sg2.buy ? 'var(--accent)' : 'var(--muted)'}">{sg2.buy ? (isDay(st) ? "CANDIDATE · TOP 5 GET 10%" : "BUY · UP TO 20%") : "STAY IN CASH"}</b></div>
        <div class="contrib">
          {#each sg2.b.parts as p}{@const w = Math.abs(p.c) / sg2.mx * 50}
            <span class="muted">{featureLabel(st, p.k, true)}</span>
            <span class="cbar"><span style="left:{p.c >= 0 ? 50 : 50 - w}%;width:{w}%;background:{p.c >= 0 ? 'var(--up)' : 'var(--down)'}"></span><em></em></span>
            <span class={cl(p.c)} style="text-align:right">{sg(p.c * 1e4, 1)}bp</span>
          {/each}
        </div>
      {:else if st}
        <div class="ph" style="padding:12px 0 6px"><h3 class="cond">Model signal · {sel}</h3></div>
        <div class="muted">No signal yet. The first one is computed at the next decision slot during market hours.</div>
      {/if}
    </div>
    <div class="card">
      <div class="ph" style="padding:12px 0 6px"><h3 class="cond">System</h3><span class="muted" style="font-size:.82em">{st?.mode === "demo" ? "demo · synthetic" : "Alpaca paper"}</span></div>
      <dl class="kv">
        {#if !st}<dt>Status</dt><dd class="down">{$statusStore.error ? "Service unreachable" : "Connecting"}</dd>
        {:else}{@const n = nextDecision(st)}
          <dt>Status</dt><dd><span class={sysState?.[1]}>{sysState?.[0]}</span></dd>
          <dt>Last check</dt><dd>{($now, age(st.updated))}</dd>
          <dt>Market data</dt><dd>{st.data?.retrieved_at ? `IEX, ${($now, age(st.data.retrieved_at))}` : "Awaiting first slot"}</dd>
          <dt>Next decision</dt><dd>{n ? `${et(n).md} ${et(n).hm} ET` : "—"}</dd>
          <dt>Open orders</dt><dd>{(st.orders || []).filter((o: Obj) => !/fill|cancel|reject|expire/i.test(o.status || "")).length}</dd>
          <dt>Model</dt><dd>{st.model?.version?.split("-").pop() || "none"}</dd>
          {#if st.error}<dt>Error</dt><dd><span class="down">{st.error}</span></dd>{/if}
        {/if}
      </dl>
    </div>
  </aside>
</div>
