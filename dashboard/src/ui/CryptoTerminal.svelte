<script lang="ts">
  // Main monitor, crypto mode: the slow and fast crypto bots against their benchmarks.
  import { onMount, untrack } from "svelte";
  import Candles from "./Candles.svelte";
  import Equity from "./Equity.svelte";
  import Hero from "./Hero.svelte";
  import { luckBand } from "../charts";
  import type { Bar } from "../charts";
  import { et, fmtNum as f, signed as sg, tone as cl, store, poll, shortOrderId, type Obj } from "../live";
  import {
    CRANGES, DEFAULT_PAIRS, cBooks, hiddenCBooks, saveHiddenCBooks, NotRunning, loadCView, applyCQuote, feedMarkers, cEquitySeries, feesOf, dpOf, base, cControl,
    type CBook, type CRange, type CView,
  } from "../crypto-live";
  import { cStatus, cQuotes, cEquity } from "../crypto-stores";
  import { now } from "../stores";

  const statusStore = cStatus.store, quotesStore = cQuotes.store, equityStore = cEquity.store;
  const css = getComputedStyle(document.documentElement), v = (k: string) => css.getPropertyValue(k).trim();
  const COLORS = { up: v("--up"), down: v("--down"), grid: "#161616", axis: "#6b6b6b", axisLine: "#262626", cross: "#9a9a9a",
    crossTag: "#2a2a2a", crossText: "#fff", tagText: "#000", sma: v("--label"), vwap: v("--vwap") };
  const FONT = "IBM Plex Mono";
  const fs = () => parseFloat(getComputedStyle(document.body).fontSize);
  void shortOrderId;

  let st: Obj | null = $derived($statusStore.data && !$statusStore.error ? $statusStore.data : null);
  let down = $derived($statusStore.error ? ($statusStore.error instanceof NotRunning ? "CRYPTO BOT NOT RUNNING YET" : "CRYPTO STATUS ERROR") : "");
  let quotes = $derived($quotesStore.data || {});
  let eqPoints: Obj[] = $derived($equityStore.data?.points || []);
  let pairs: string[] = $derived(st?.universe?.length ? st.universe : DEFAULT_PAIRS);

  let sel = $state("BTC/USD"), range: CRange = $state("1W"), eqRange: "1D" | "1W" | "1M" | "ALL" = $state("ALL");
  let view: CView | null = $state(null), chartVersion = $state(0), hover: Bar | null = $state(null);
  let token = $state(store.get("tradinglab-crypto-token")), msg = $state(""), msgOk = $state(true);
  let fromDate = $state(new Date(Date.now() - 60 * 864e5).toISOString().slice(0, 10)), toDate = $state(new Date().toISOString().slice(0, 10));
  const today = new Date().toISOString().slice(0, 10);

  $effect(() => { if (!pairs.includes(sel)) sel = pairs[0]; });

  // Candles: options are read on every draw; bump chartVersion after changing them.
  const opts: Obj = { colors: COLORS, font: FONT, fontSize: fs(), axisW: 86, markers: [], emptyText: "LOADING", decimals: 2,
    timeLabel: (b: Bar, i: number, full: boolean) => view ? view.label(b, i, full) : "",
    onHover: (b: Bar) => { hover = b ?? null; } };
  let viewKey = "";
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
  }
  $effect(() => { void sel; void range; loadChart(); });
  $effect(() => {
    const r = st?.radar?.[sel];
    const last = view?.bars[view.bars.length - 1]?.c ?? r?.px ?? 1;
    opts.fontSize = fs(); opts.tickAt = view?.tickAt; opts.decimals = dpOf(last);
    opts.refLine = r?.hi7 ? { value: +r.hi7, color: v("--label"), label: "7-DAY HIGH" } : null;
    opts.markers = view ? feedMarkers(view, st?.feed || [], sel, v("--fast")) : [];
    untrack(() => chartVersion++);
  });
  $effect(() => { if (applyCQuote(view, quotes[sel]?.px)) untrack(() => chartVersion++); });

  // The race
  const eqOpts: Obj = { tipLabel: (d: Date) => new Date(d).toLocaleString("en-US", { timeZone: "America/New_York", month: "numeric", day: "numeric", hour: "2-digit", minute: "2-digit", hour12: false }) + " ET",
    colors: COLORS, font: FONT, fontSize: fs(), axisW: 86, base: 1e6, emptyText: "NO HISTORY YET · FIRST POINT AFTER A DECISION SLOT",
    percent: true, dateLabel: (d: Date, span = 0) => span < 36 * 36e5 ? et(d).hm : et(d).md, onHover: (i: number) => { eqHover = i; }, onPick: (k: string) => { focus = k; } };
  let eqHover = $state(-1);
  // The selected book: drawn as the main (filled) line, and the big headline follows it.
  let focus = $state("slow");
  // Books from the server's books_meta; legend entries hide or show their line (Slow breakout always shows).
  let books: CBook[] = $derived(cBooks(st));
  let hidden = $state(hiddenCBooks());
  const toggle = (k: string) => {
    if (k === "slow") return;
    const h = new Set<string>(hidden); h.has(k) ? h.delete(k) : h.add(k); hidden = h; saveHiddenCBooks(h);
    if (h.has(focus)) focus = "slow";
  };
  const bookOf = (k: string) => books.find(b => b.key === k);
  let race = $derived.by(() => {
    const { dates, series } = cEquitySeries(eqPoints, eqRange);
    eqOpts.base = st?.capital || 1e6; eqOpts.fontSize = fs();
    // Luck range vs Random picks; empty while the random book is still in cash (no moves to reshuffle).
    const band = series.random?.length && series.slow?.length ? luckBand(series.random, series.slow[0]) : null;
    eqOpts.band = band ? { ...band, color: v("--rand") } : null;
    const list = books.filter(b => b.key === "slow" || !hidden.has(b.key))
      .map(b => ({ key: b.key, values: series[b.key] || [], color: v(b.color), name: b.name + (b.sim ? " (sim)" : ""), width: b.key === "slow" ? 1.4 : 1, opacity: .8 }))
      .filter(s => s.key === "slow" || s.values.length);
    const fi = list.findIndex(x => x.key === focus);
    if (fi > 0) list.unshift(...list.splice(fi, 1));
    return { band: !!band, dates, series: list };
  });
  let hero = $derived.by(() => {
    const meta = bookOf(focus) || books[0], bk = st?.books?.[meta.key], live = bk?.equity != null ? +bk.equity : null;
    const s = race.series.find(x => x.key === meta.key)?.values || [], i = eqHover;
    const hovering = i >= 0 && i < s.length - 1;
    return { name: meta.id + (meta.sim ? " (SIM)" : ""), color: v(meta.color), value: hovering ? s[i] : live, start: s[0] ?? live, at: hovering ? `${et(race.dates[i]).date.slice(5)} ${et(race.dates[i]).hm}` : null,
      cash: !hovering && bk?.cash != null ? +bk.cash : null };
  });
  let board = $derived.by(() => {
    const cap = st?.capital || 1e6;
    return books.map(b => {
      const bk = st?.books?.[b.key] || {}, e = bk.equity != null ? +bk.equity : null, fees = feesOf(bk);
      return { ...b, e, fees, trades: bk.trades, r: e == null ? 0 : e / cap - 1, gross: e == null ? 0 : (e + fees.value) / cap - 1 };
    }).sort((a, b) => (b.e ?? -1) - (a.e ?? -1));
  });

  let radarRows = $derived(pairs.map(p => {
    const r: Obj = st?.radar?.[p] || {}, q = quotes[p];
    const px = q?.px ?? r.px, ch = q && q.ref24 ? q.px / q.ref24 - 1 : r.ch24, d = r.dist;
    return { p, r, px, ch, d, w: d == null ? 0 : Math.min(100, Math.abs(d) / .15 * 100) };
  }).sort((a, b) => (b.d ?? -9) - (a.d ?? -9)));
  let slowPos: Obj[] = $derived(st?.books?.slow?.positions || []);
  let fastPos: Obj[] = $derived(st?.books?.fast?.positions || []);
  const pl = (p: Obj) => { const nowPx = quotes[p.symbol]?.px ?? +p.px; return { nowPx, dp: dpOf(nowPx), pl: p.pl != null ? +p.pl : (nowPx - +p.avg) * +p.qty }; };

  const age = (t: any) => t ? Math.max(0, Math.round((Date.now() - Date.parse(t)) / 1000)) + "s AGO" : "—";
  let state = $derived(!st ? null : st.stop_orders ? ["NEW ORDERS STOPPED", "down"] : st.paused ? ["PAUSED", "down"] : st.error ? ["BLOCKED", "down"] : ["RUNNING · ORDERS ENABLED", "up"]);
  let openOrders = $derived((st?.orders || []).filter((o: Obj) => !/fill|cancel|reject|expire|not_found/i.test(o.status || "")).length);

  let nav = $derived.by(() => {
    const slow = st?.books?.slow, cap = st?.capital || 1e6;
    if (slow?.equity == null) return { value: "—", day: "—", tone: "dim" };
    const pts = eqPoints.filter(p => p.s === "slow"), t = Date.now();
    const ago = pts.filter(p => t - Date.parse(p.t) >= 864e5).pop() || pts[0];
    if (ago) { const d = +slow.equity - +ago.e; return { value: f(+slow.equity, 0), day: `${sg(d, 0)} (${sg(d / +ago.e * 100)}%)`, tone: cl(d) }; }
    return { value: f(+slow.equity, 0), day: `${sg((+slow.equity / cap - 1) * 100)}% total`, tone: "dim" };
  });

  async function act(action: string) {
    try { await cControl(action, token); msg = `${action.toUpperCase()} OK`; msgOk = true; await cStatus.refresh(); }
    catch (e: any) { msg = e.message; msgOk = false; }
  }
  function applyCustom() { if (fromDate && toDate && fromDate <= toDate) range = { from: fromDate, to: toDate }; }
  const rangeOn = (r: CRange) => typeof range === "string" && range === r;

  onMount(() => {
    // Candles refresh: intraday every 30 s; daily ranges at most every 10 minutes.
    let fetched = Date.now();
    poll(() => { if (view?.daily && Date.now() - fetched < 6e5) return; fetched = Date.now(); return loadChart(true); }, 30000, 90000);
    const onResize = () => { opts.fontSize = eqOpts.fontSize = fs(); };
    window.addEventListener("resize", onResize);
    return () => window.removeEventListener("resize", onResize);
  });
</script>

<div class="head">
  <div class="f name">TRADING LAB</div>
  <div class="mode"><b data-mode="stocks">STOCKS</b><b data-mode="crypto">CRYPTO</b><b data-mode="mm">MARKET MAKING</b></div>
  <div class="f"><span>ACCT</span>ALPACA PAPER · CRYPTO</div>
  <div class="f"><span>SLOW BOT</span><b class="hi">{nav.value}</b></div>
  <div class="f"><span>24H</span><b><span class={nav.tone}>{nav.day}</span></b></div>
  <div class="f"><span>MKT</span><span class="up" style="margin:0">24/7</span></div>
  <div class="f grow"></div>
  <div class="f"><a href="/aux?mode=crypto" target="paperlab-aux" style="color:var(--label);text-decoration:none">AUX VIEW ↗</a></div>
  <div class="f hi">{et($now).hms} ET</div>
</div>
<div class="tabs" id="viewTabs"><button data-view="portfolio"><b>1</b>PORTFOLIO</button><button data-view="market"><b>2</b>MARKET</button></div>
<main class="crypto">
  <section class="p" style="grid-area: chart">
    <h2>
      <span class="seg">{#each pairs as p (p)}<button class:on={p === sel} onclick={() => (sel = p)}>{base(p)}</button>{/each}</span>
      <span class="seg">{#each CRANGES as r}<button class:on={rangeOn(r)} onclick={() => (range = r)}>{r}</button>{/each}</span>
      <span class="rng"><input type="date" bind:value={fromDate} max={today}><span>→</span><input type="date" bind:value={toDate} max={today}><button onclick={applyCustom}>GO</button></span>
      <span class="legend"><span><i style="background:var(--label)"></i>7-DAY HIGH</span><span><b class="up">▲</b> slow <b class="fastmark">▲</b> fast</span></span>
      <span class="r">{view?.title || ""}</span>
    </h2>
    <div class="readout">
      {#if hover}
        {@const b = hover}{@const r = st?.radar?.[sel] || {}}{@const dp = dpOf(b.c)}{@const ch = b.c - b.o}
        <span class="sym">{sel}</span><span>O<b>{f(b.o, dp)}</b></span><span>H<b>{f(b.h, dp)}</b></span>
        <span>L<b>{f(b.l, dp)}</b></span><span>C<b>{f(b.c, dp)}</b></span><span class={cl(ch)}>{sg(ch / b.o * 100)}%</span>
        {#if r.hi7}<span>7D HIGH<b>{f(r.hi7, dpOf(r.hi7))}</b></span><span>TO HIGH<b class={r.dist >= 0 ? "up" : ""}>{sg(r.dist * 100)}%</b></span>{/if}
        <span>{view?.label(b, 0, true) || ""}</span>
      {/if}
    </div>
    <div class="fill"><Candles bars={view?.bars || []} {opts} version={chartVersion} /></div>
  </section>

  <section class="p" style="grid-area: race">
    <h2>THE RACE <span class="legend books">{#each books as b (b.key)}<button class:off={b.key !== "slow" && hidden.has(b.key)} disabled={b.key === "slow"}
          title={(b.desc || b.name) + (b.key === "slow" ? "" : " · click to show/hide")} onclick={() => toggle(b.key)}><i style="background:var({b.color})"></i>{b.short}</button>{/each}{#if race.band}<span title="Where a random picker would land 90% of the time, from reshuffling the Random picks book's own moves 400 times."><i style="height:7px;vertical-align:0;background:color-mix(in srgb, var(--rand) 22%, transparent);border-top:1px dashed var(--rand);border-bottom:1px dashed var(--rand)"></i>LUCK</span>{/if}</span>
      <span class="seg">{#each ["1D", "1W", "1M", "ALL"] as r}<button class:on={eqRange === r} onclick={() => (eqRange = r as any)}>{r}</button>{/each}</span>
      <span class="r">from $1,000,000</span></h2>
    <Hero name={hero.name} color={hero.color} hint={focus === "slow" ? "click any line or row to see its numbers" : "click Slow breakout to go back"} value={hero.value} start={hero.start} capital={st?.capital || 1e6} range={eqRange} at={hero.at} cash={hero.cash} />
    <div class="body" style="flex:none;overflow:visible;padding-bottom:2px">
      <table>
        <thead><tr><th>#</th><th style="text-align:left">BOOK</th><th>EQUITY</th><th>RETURN</th><th>FEES PAID</th><th>BEFORE FEES</th><th>TRADES</th></tr></thead>
        <tbody>
          {#each board as b, i (b.key)}
            <tr class="pick" class:focus={b.key === focus} class:dimrow={hidden.has(b.key)} title={b.desc} onclick={() => { if (!hidden.has(b.key)) focus = b.key; }}><td class="dim">{i + 1}</td>
              <td style="text-align:left"><span class="sw" style="background:var({b.color})"></span>{b.id}{#if b.sim && !b.key.startsWith("hold")}<span class="dim">&nbsp;(sim)</span>{/if}</td>
              {#if b.e == null}<td class="dim">—</td><td></td><td></td><td></td><td></td>
              {:else}
                <td class="hi">{f(b.e, 0)}</td><td class={cl(b.r)}>{sg(b.r * 100)}%</td>
                <td class="down">{b.fees.value ? "−" + f(b.fees.value, 0) : "0"}{#if b.fees.sim}&nbsp;<span class="dim">(sim)</span>{/if}</td>
                <td class={cl(b.gross)}>{sg(b.gross * 100)}%</td><td>{b.trades != null ? f(+b.trades, 0) : "—"}</td>
              {/if}</tr>
          {/each}
        </tbody>
      </table>
    </div>
    <div class="fill"><Equity series={race.series} dates={race.dates} opts={eqOpts} /></div>
  </section>

  <section class="p" style="grid-area: feed">
    <h2>TRADE FEED <span class="r">every book · newest first</span></h2>
    <div class="body cfeed">
      {#each (st?.feed || []).filter((r: Obj) => !hidden.has(r.book)).slice(0, 80) as r}
        {@const t = new Date(r.time)}{@const b = bookOf(r.book)}
        <div class="row"><span class="dim">{et(t).md} {et(t).hm}</span>
          <span style="color:var({b?.color || '--fast'})">{b?.id || String(r.book).toUpperCase()}</span>
          <span class={r.side === "buy" ? "up" : "down"}>{String(r.side).toUpperCase()}</span><span class="sym">{base(r.symbol || "")}</span>
          <span title={r.reason}>{r.reason || ""}{#if r.price}&nbsp;<span class="dim">@ {f(+r.price, dpOf(+r.price))}</span>{/if}</span></div>
      {:else}
        <div class="cbanner">{down || "No trades yet. The slow bot waits for a 7-day-high breakout; the fast bot trades every 15 minutes."}</div>
      {/each}
    </div>
  </section>

  <section class="p" style="grid-area: radar">
    <h2>BREAKOUT RADAR <span class="r">slow bot buys at the 7-day high</span></h2>
    <div class="body">
      <table class="click">
        <thead><tr><th>COIN</th><th>PRICE</th><th>24H</th><th>TO 7D HIGH</th><th style="width:24%"></th><th>STATUS</th></tr></thead>
        <tbody>
          {#each radarRows as row (row.p)}
            <tr class:sel={row.p === sel} onclick={() => (sel = row.p)}>
              <td class="sym">{base(row.p)}{#if row.r.fast}&nbsp;<span class="fastmark">◆</span>{/if}</td>
              <td class="hi">{row.px != null ? f(+row.px, dpOf(+row.px)) : "—"}</td>
              <td class={row.ch == null ? "dim" : cl(row.ch)}>{row.ch == null ? "—" : sg(row.ch * 100) + "%"}</td>
              <td class={row.d >= 0 ? "up" : ""}>{row.d == null ? "—" : sg(row.d * 100) + "%"}</td>
              <td>{#if row.d != null}<span class="cdist"><i style="width:{row.d >= 0 ? 100 : 100 - row.w}%;background:{row.d >= 0 ? v('--up') : row.d > -.03 ? v('--label') : '#333'}"></i></span>{/if}</td>
              <td>{#if row.r.status === "in_trade"}<span class="ctag in">IN TRADE</span>{:else if row.r.status === "near"}<span class="ctag near">NEAR</span>{:else if row.r.status}<span class="dim">watching</span>{/if}</td>
            </tr>
          {/each}
        </tbody>
      </table>
      <div class="sub">SLOW BREAKOUT · POSITIONS · 6% TRAILING STOP</div>
      <table>
        <thead><tr><th>COIN</th><th>QTY</th><th>ENTRY</th><th>NOW</th><th>PEAK</th><th>STOP</th><th>P&amp;L</th></tr></thead>
        <tbody>
          {#each slowPos as p}{@const x = pl(p)}
            <tr><td class="sym">{base(p.symbol)}</td><td>{f(+p.qty, 4)}</td><td>{f(+p.avg, x.dp)}</td><td class="hi">{f(x.nowPx, x.dp)}</td>
              <td>{p.peak != null ? f(+p.peak, x.dp) : "—"}</td><td class="down">{p.stop != null ? f(+p.stop, x.dp) : "—"}</td><td class={cl(x.pl)}>{sg(x.pl, 0)}</td></tr>
          {/each}
          <tr><td class="dim" colspan="7">{3 - slowPos.length} OF 3 SLOTS FREE · next breakout gets 1/3 of equity</td></tr>
        </tbody>
      </table>
      <div class="sub">FAST MOMENTUM · TOP 3 · RE-PICKS EVERY 15 MIN</div>
      <table>
        <thead><tr><th>COIN</th><th>QTY</th><th>ENTRY</th><th>NOW</th><th>HELD</th><th>P&amp;L</th></tr></thead>
        <tbody>
          {#each fastPos as p}{@const x = pl(p)}
            <tr><td class="sym">{base(p.symbol)}</td><td>{f(+p.qty, 4)}</td><td>{f(+p.avg, x.dp)}</td><td class="hi">{f(x.nowPx, x.dp)}</td>
              <td>{p.held_minutes != null ? f(+p.held_minutes, 0) + " min" : "—"}</td><td class={cl(x.pl)}>{sg(x.pl, 0)}</td></tr>
          {:else}
            <tr><td class="dim" colspan="6">FLAT</td></tr>
          {/each}
        </tbody>
      </table>
      <div class="sub">SYSTEM</div>
      <dl class="kv">
        {#if !st}
          <dt>STATE</dt><dd class="down">{down || "CONNECTING"}</dd><dt>NOTE</dt><dd>Crypto bot not running yet. Panels fill in once it is deployed.</dd>
        {:else}
          {@const next = st.next_slot ? new Date(st.next_slot) : null}
          <dt>STATE</dt><dd><span class={state?.[1]}>{state?.[0]}</span></dd>
          <dt>LAST CHECK</dt><dd>{st.updated ? `${et(new Date(st.updated)).hms} ET · ${($now, age(st.updated))}` : "—"}</dd>
          <dt>NEXT DECISION</dt><dd>{next ? `${et(next).md} ${et(next).hm} ET (every 15 min)` : "—"}</dd>
          <dt>OPEN ORDERS</dt><dd>{openOrders}</dd>
          <dt>ERRORS</dt><dd>{#if st.error}<span class="down">{st.error}</span>{:else}NONE{/if}</dd>
          <dt>LAST EVENT</dt><dd>{st.events?.[0]?.message || "—"}</dd>
        {/if}
      </dl>
      <div class="ctl">
        <input class="tok" type="password" placeholder="crypto control token" autocomplete="off" bind:value={token} onchange={() => store.set("tradinglab-crypto-token", token)}>
        <button onclick={() => act(st?.paused ? "resume" : "pause")}>{st?.paused ? "RESUME" : "PAUSE"}</button>
        <button onclick={() => act(st?.stop_orders ? "enable" : "stop")}>{st?.stop_orders ? "ENABLE NEW ORDERS" : "STOP NEW ORDERS"}</button>
      </div>
      <div class="msg">{#if msg}<span class={msgOk ? "up" : "down"}>{msg}</span>{/if}</div>
    </div>
  </section>
</main>
<div class="status">
  {#if !st}<div class="alert">● {down || "CONNECTING"}</div>{:else}<div class={st.error ? "alert" : "up"}>● {st.error ? "ATTENTION" : "CONNECTED"}</div>{/if}
  <div>SLOT 15m · 24/7</div><div>FEE ~0.25% PER TRADE</div><div>PAPER MONEY ONLY</div>
</div>
