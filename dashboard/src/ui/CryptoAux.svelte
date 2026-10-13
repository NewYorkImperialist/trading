<script lang="ts">
  // Second monitor, crypto mode: trading-app view of the crypto bots.
  import { onMount, untrack } from "svelte";
  import Candles from "./Candles.svelte";
  import Equity from "./Equity.svelte";
  import Hero from "./Hero.svelte";
  import type { Bar } from "../charts";
  import { et, fmtNum as f, signed as sg, money, tone as cl, poll, shortOrderId, type Obj } from "../live";
  import { CRANGES, DEFAULT_PAIRS, COIN_NAMES, cBooks, hiddenCBooks, saveHiddenCBooks, NotRunning, loadCView, applyCQuote, feedMarkers, cEquitySeries, feesOf, dpOf, base,
    type CBook, type CRange, type CView } from "../crypto-live";
  import { cStatus, cQuotes, cEquity } from "../crypto-stores";
  import { now } from "../stores";

  const statusStore = cStatus.store, quotesStore = cQuotes.store, equityStore = cEquity.store;
  const css = getComputedStyle(document.documentElement), v = (k: string) => css.getPropertyValue(k).trim();
  const COLORS = { up: v("--up"), down: v("--down"), grid: "#161616", axis: "#6b6b6b", axisLine: "#262626", cross: "#9a9a9a",
    crossTag: "#2a2f38", crossText: "#f4f5f7", tagText: "#fff", sma: v("--sma"), vwap: v("--vwap") };
  const fs = () => parseFloat(getComputedStyle(document.body).fontSize) * .92;

  let st: Obj | null = $derived($statusStore.data && !$statusStore.error ? $statusStore.data : null);
  let down = $derived($statusStore.error ? ($statusStore.error instanceof NotRunning ? "Crypto bot not running yet" : "Crypto status error") : "");
  let quotes = $derived($quotesStore.data || {});
  let eqPoints: Obj[] = $derived($equityStore.data?.points || []);
  let pairs: string[] = $derived(st?.universe?.length ? st.universe : DEFAULT_PAIRS);

  let sel = $state("BTC/USD"), range: CRange = $state("1D"), eqRange: "1D" | "1W" | "1M" | "ALL" = $state("ALL"), tab = $state("pos");
  let view: CView | null = $state(null), chartVersion = $state(0), hover: Bar | null = $state(null);
  let fromDate = $state(new Date(Date.now() - 60 * 864e5).toISOString().slice(0, 10)), toDate = $state(new Date().toISOString().slice(0, 10));
  const today = new Date().toISOString().slice(0, 10);
  $effect(() => { if (!pairs.includes(sel)) sel = pairs[0]; });

  const opts: Obj = { colors: COLORS, font: "IBM Plex Mono", fontSize: fs(), axisW: 80, markers: [], emptyText: "Loading", decimals: 2,
    timeLabel: (b: Bar, i: number, full: boolean) => view ? view.label(b, i, full) : "",
    onHover: (b: Bar) => { hover = b ?? null; } };
  let viewKey = "";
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
  }
  $effect(() => { void sel; void range; loadChart(); });
  $effect(() => {
    const r = st?.radar?.[sel];
    const last = view?.bars[view.bars.length - 1]?.c ?? r?.px ?? 1;
    opts.fontSize = fs(); opts.tickAt = view?.tickAt; opts.decimals = dpOf(last);
    opts.refLine = r?.hi7 ? { value: +r.hi7, color: v("--sma"), label: "7-day high" } : null;
    opts.markers = view ? feedMarkers(view, st?.feed || [], sel, v("--fast")).map(m => ({ ...m, label: m.label.replace("slow ", "Slow ").replace("fast ", "Fast ").replace(/ B$/, " buy").replace(/ S$/, " sell") })) : [];
    untrack(() => chartVersion++);
  });
  $effect(() => { if (applyCQuote(view, quotes[sel]?.px)) untrack(() => chartVersion++); });

  // Header readout for the selected coin (hovered bar, or the latest one)
  let head = $derived.by(() => {
    const q = quotes[sel], r: Obj = st?.radar?.[sel] || {}, px = q?.px ?? r.px, ch = q && q.ref24 ? q.px / q.ref24 - 1 : r.ch24;
    const bar = hover || view?.bars[view.bars.length - 1];
    return { r, px, ch, bar, dp: dpOf(px ?? bar?.c ?? 1) };
  });
  const statusOf = (r: Obj) => r.status === "in_trade" ? ["In trade", "in"] : r.status === "near" ? ["Near", "near"] : r.status ? ["Watching", "watch"] : ["—", "watch"];

  let watch = $derived(pairs.map(p => {
    const r: Obj = st?.radar?.[p] || {}, q = quotes[p], px = q?.px ?? r.px, ch = q && q.ref24 ? q.px / q.ref24 - 1 : r.ch24, d = r.dist;
    return { p, r, px, ch, d, w: d == null ? 0 : Math.min(100, Math.abs(d) / .15 * 100), st: statusOf(r) };
  }));

  // Race + standings
  const eqOpts: Obj = { tipLabel: (d: Date) => new Date(d).toLocaleString("en-US", { timeZone: "America/New_York", month: "numeric", day: "numeric", hour: "2-digit", minute: "2-digit", hour12: false }) + " ET",
    colors: COLORS, font: "IBM Plex Mono", fontSize: fs() * .9, axisW: 64, base: 1e6, emptyText: "No history yet",
    percent: true, dateLabel: (d: Date, span = 0) => span < 36 * 36e5 ? et(d).hm : et(d).md, onHover: (i: number) => { eqHover = i; }, onPick: (k: string) => { focus = k; } };
  let eqHover = $state(-1), focus = $state("slow");
  // Books from the server's books_meta; the dot in Standings hides or shows a line (shared with the main terminal).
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
    eqOpts.base = st?.capital || 1e6; eqOpts.fontSize = fs() * .9;
    const list = books.filter(b => b.key === "slow" || !hidden.has(b.key))
      .map(b => ({ key: b.key, values: series[b.key] || [], color: v(b.color), name: b.name + (b.sim ? " (sim)" : ""), width: b.key === "slow" ? 1.4 : 1, opacity: .8 }))
      .filter(s => s.key === "slow" || s.values.length);
    const fi = list.findIndex(x => x.key === focus);
    if (fi > 0) list.unshift(...list.splice(fi, 1));
    return { dates, series: list };
  });
  let hero = $derived.by(() => {
    const meta = bookOf(focus) || books[0], bk = st?.books?.[meta.key], live = bk?.equity != null ? +bk.equity : null;
    const s = race.series.find(x => x.key === meta.key)?.values || [], i = eqHover;
    const hovering = i >= 0 && i < s.length - 1;
    return { name: meta.id + (meta.sim ? " (SIM)" : ""), color: v(meta.color), value: hovering ? s[i] : live, start: s[0] ?? live,
      at: hovering ? `${et(race.dates[i]).date.slice(5)} ${et(race.dates[i]).hm}` : null, cash: !hovering && bk?.cash != null ? +bk.cash : null };
  });
  let standings = $derived.by(() => {
    const cap = st?.capital || 1e6;
    return books.map(b => { const bk = st?.books?.[b.key] || {}, e = bk.equity != null ? +bk.equity : null; return { ...b, e, fees: feesOf(bk), t: e == null ? null : e / cap - 1 }; })
      .sort((a, b) => (b.e ?? -1) - (a.e ?? -1));
  });
  let top = $derived.by(() => {
    const slow = st?.books?.slow, cap = st?.capital || 1e6, fees = feesOf(slow || {});
    const pts = eqPoints.filter(p => p.s === "slow"), t = Date.now(), ago = pts.filter(p => t - Date.parse(p.t) >= 864e5).pop() || pts[0];
    return { slow, cap, fees, ago };
  });
  const age = (t: any) => t ? Math.max(0, Math.round((Date.now() - Date.parse(t)) / 1000)) + "s ago" : "—";
  let sysState = $derived(!st ? null : st.stop_orders ? ["New orders stopped", "down"] : st.paused ? ["Paused", "down"] : st.error ? ["Blocked", "down"] : ["Running", "up"]);

  let posRows: Obj[] = $derived((["slow", "fast"] as const).flatMap(k => (st?.books?.[k]?.positions || []).map((p: Obj) => ({ k, ...p }))));
  const pl = (p: Obj) => { const n = quotes[p.symbol]?.px ?? +p.px; return { n, dp: dpOf(n), pl: p.pl != null ? +p.pl : (n - +p.avg) * +p.qty }; };
  let radarRows = $derived(pairs.map(p => ({ p, ...(st?.radar?.[p] || {}) })).sort((a: Obj, b: Obj) => (b.dist ?? -9) - (a.dist ?? -9)));

  function applyCustom() { if (fromDate && toDate && fromDate <= toDate) range = { from: fromDate, to: toDate }; }
  const rangeOn = (r: CRange) => typeof range === "string" && range === r;
  const lower = (s: string) => s.charAt(0) + s.slice(1).toLowerCase();

  onMount(() => {
    let fetched = Date.now();
    poll(() => { if (view?.daily && Date.now() - fetched < 6e5) return; fetched = Date.now(); return loadChart(true); }, 30000, 90000);
    const onResize = () => { opts.fontSize = fs(); eqOpts.fontSize = fs() * .9; };
    window.addEventListener("resize", onResize);
    return () => window.removeEventListener("resize", onResize);
  });
</script>

<header class="top">
  <div class="brand"><i></i>TRADING LAB</div>
  <span class="modes"><button data-mode="stocks">Stocks</button><button data-mode="crypto">Crypto</button><button data-mode="mm">Market making</button></span>
  <div class="stat"><span class="l">Slow breakout</span><span class="v">{top.slow?.equity != null ? money(+top.slow.equity, 0) : "—"}</span></div>
  <div class="stat"><span class="l">Last 24h</span><span class="v">{#if top.slow?.equity != null && top.ago}<span class={cl(+top.slow.equity - +top.ago.e)}>{sg(+top.slow.equity - +top.ago.e, 0)} ({sg((+top.slow.equity / +top.ago.e - 1) * 100)}%)</span>{:else}—{/if}</span></div>
  <div class="stat"><span class="l">Fees paid</span><span class="v">{top.slow ? money(top.fees.value, 0) + (top.fees.sim ? " (sim)" : "") : "—"}</span></div>
  <div class="stat"><span class="l">Since start</span><span class="v">{#if top.slow?.equity != null}<span class={cl(+top.slow.equity - top.cap)}>{sg((+top.slow.equity / top.cap - 1) * 100)}%</span>{:else}—{/if}</span></div>
  <span class="grow"></span>
  <span class="mkt"><b style="background:{st ? (st.error ? 'var(--down)' : 'var(--up)') : 'var(--faint)'}"></b><span>Crypto · 24/7</span> · <span>{et($now).hms}</span> ET</span>
  <a class="btn" href="/?mode=crypto" target="paperlab-main" style="text-decoration:none">Terminal ↗</a>
</header>
<div class="app">
  <aside class="col left">
    <div class="ph"><h3 class="cond">Coins</h3><span class="muted" style="font-size:.82em">7-day high radar</span></div>
    <div class="scroll">
      {#each watch as w (w.p)}
        <!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_static_element_interactions -->
        <div class="wl-row" class:sel={w.p === sel} onclick={() => (sel = w.p)}>
          <span class="wl-sym">{base(w.p)}{#if w.r.fast}&nbsp;<span class="fastmark">◆</span>{/if}</span><span class="wl-px">{w.px != null ? f(+w.px, dpOf(+w.px)) : "—"}</span>
          <span class="wl-name">{COIN_NAMES[base(w.p)] || ""}</span><span class="wl-ch {w.ch == null ? 'muted' : cl(w.ch)}">{w.ch == null ? "" : sg(w.ch * 100) + "%"}</span>
          <div class="wl-radar"><span class="bar"><i style="width:{w.d == null ? 0 : w.d >= 0 ? 100 : 100 - w.w}%;background:{w.d >= 0 ? v('--up') : w.d > -.03 ? v('--sma') : '#3a3f48'}"></i></span>
            <span class="st {w.st[1]}">{w.st[0]}{w.d != null ? ` ${sg(w.d * 100, 1)}%` : ""}</span></div>
        </div>
      {/each}
    </div>
  </aside>
  <section class="center">
    <div class="symhead">
      <div><div class="t">{sel}</div><div class="n">{COIN_NAMES[base(sel)] || ""}</div></div>
      <div class="price">{head.px != null ? f(+head.px, head.dp) : "—"}</div>
      <div class="chg {head.ch == null ? 'muted' : cl(head.ch)}">{head.ch == null ? "" : sg(head.ch * 100) + "% · 24h"}</div>
      {#if head.bar}{@const bar = head.bar}
        <div class="ohlc"><span>O<b>{f(bar.o, head.dp)}</b></span><span>H<b>{f(bar.h, head.dp)}</b></span><span>L<b>{f(bar.l, head.dp)}</b></span><span>C<b>{f(bar.c, head.dp)}</b></span>
          {#if head.r.hi7}<span>7-day high<b>{f(+head.r.hi7, dpOf(+head.r.hi7))}</b></span><span>To high<b class={head.r.dist >= 0 ? "up" : ""}>{sg(head.r.dist * 100)}%</b></span>{/if}
          <span>{view?.label(bar, 0, true) || ""}</span></div>
      {/if}
    </div>
    <div class="chartbox">
      <div class="toolbar">
        <div class="legend" style="padding:0"><span><i style="background:var(--sma)"></i>7-day high</span><span><b class="up">▲</b> slow bot <b class="fastmark">▲</b> fast bot</span><span class="muted">{view ? lower(view.title) : ""}</span></div>
        <div class="tfs"><span style="display:flex;gap:2px">{#each CRANGES as r}<button class:on={rangeOn(r)} onclick={() => (range = r)}>{r}</button>{/each}</span>
          <span class="custom"><input type="date" bind:value={fromDate} max={today}><span>to</span><input type="date" bind:value={toDate} max={today}><button onclick={applyCustom}>Apply</button></span></div>
      </div>
      <div class="fill"><Candles bars={view?.bars || []} {opts} version={chartVersion} /></div>
    </div>
    <div class="bottom">
      <div class="btabs">
        {#each [["pos", "Positions"], ["feed", "Trade feed"], ["radar", "Radar"], ["ord", "Orders"]] as [k, label]}<button class:on={tab === k} onclick={() => (tab = k)}>{label}</button>{/each}
      </div>
      <div class="scroll">
        {#if tab === "pos"}
          {#if !posRows.length}<div class="muted" style="padding:14px 16px">{down || "No open positions. The slow bot waits for a 7-day-high breakout."}</div>
          {:else}
            <table><thead><tr><th>Bot</th><th>Coin</th><th>Qty</th><th>Entry</th><th>Now</th><th>Peak</th><th>Trailing stop</th><th>Held</th><th>Unrealized</th></tr></thead><tbody>
              {#each posRows as p}{@const x = pl(p)}
                <tr><td style="color:var({p.k === 'slow' ? '--up' : '--fast'});font-weight:600">{p.k === "slow" ? "Slow breakout" : "Fast momentum"}</td><td class="tsym">{base(p.symbol)}</td>
                  <td>{f(+p.qty, 4)}</td><td>{f(+p.avg, x.dp)}</td><td class="hi">{f(x.n, x.dp)}</td><td>{p.peak != null ? f(+p.peak, x.dp) : "—"}</td>
                  <td class="down">{p.stop != null ? f(+p.stop, x.dp) : "—"}</td><td>{p.held_minutes != null ? f(+p.held_minutes, 0) + " min" : "—"}</td><td class={cl(x.pl)}>{sg(x.pl, 0)}</td></tr>
              {/each}
            </tbody></table>
          {/if}
        {:else if tab === "feed"}
          {#if !(st?.feed || []).length}<div class="muted" style="padding:14px 16px">{down || "No trades yet."}</div>
          {:else}
            <table class="afeed"><thead><tr><th>Time</th><th>Bot</th><th>Side</th><th>Coin</th><th>Qty</th><th>Price</th><th style="text-align:left">Reason</th></tr></thead><tbody>
              {#each st?.feed.filter((r: Obj) => !hidden.has(r.book)).slice(0, 100) as r}
                <tr><td class="muted">{et(new Date(r.time)).md} {et(new Date(r.time)).hm}</td>
                  <td style="color:var({bookOf(r.book)?.color || '--fast'});font-weight:600">{bookOf(r.book)?.name || r.book}</td>
                  <td class={r.side === "buy" ? "up" : "down"} style="font-weight:600">{r.side === "buy" ? "Buy" : "Sell"}</td><td class="tsym">{base(r.symbol || "")}</td>
                  <td>{r.qty != null ? f(+r.qty, 4) : ""}</td><td>{r.price != null ? f(+r.price, dpOf(+r.price)) : ""}</td><td>{r.reason || ""}</td></tr>
              {/each}
            </tbody></table>
          {/if}
        {:else if tab === "radar"}
          <table><thead><tr><th>Coin</th><th>Price</th><th>24h</th><th>7-day high</th><th>Distance</th><th>Status</th><th>Fast bot</th></tr></thead><tbody>
            {#each radarRows as r (r.p)}{@const s = statusOf(r)}
              <tr><td class="tsym">{base(r.p)}</td><td>{r.px != null ? f(+r.px, dpOf(+r.px)) : "—"}</td><td class={r.ch24 == null ? "muted" : cl(r.ch24)}>{r.ch24 == null ? "—" : sg(r.ch24 * 100) + "%"}</td>
                <td>{r.hi7 != null ? f(+r.hi7, dpOf(+r.hi7)) : "—"}</td><td class={r.dist >= 0 ? "up" : ""}>{r.dist == null ? "—" : sg(r.dist * 100) + "%"}</td>
                <td class="st {s[1]}">{s[0]}</td><td>{#if r.fast}<span class="fastmark">Holding</span>{/if}</td></tr>
            {/each}
          </tbody></table>
        {:else}
          {#if !(st?.orders || []).length}<div class="muted" style="padding:14px 16px">No orders yet.</div>
          {:else}
            <table><thead><tr><th>Time</th><th>Side</th><th>Coin</th><th>Qty</th><th>Status</th><th>ID</th></tr></thead><tbody>
              {#each st?.orders.slice(0, 40) as o}{@const t = o.created_at || o.time}
                <tr><td class="muted">{t ? `${et(new Date(t)).md} ${et(new Date(t)).hms}` : "—"}</td><td class={o.side === "buy" ? "up" : "down"} style="font-weight:600">{o.side === "buy" ? "Buy" : "Sell"}</td>
                  <td class="tsym">{base(o.symbol || "")}</td><td>{o.qty}</td><td>{o.status}</td><td class="muted" title={o.client_order_id || ""}>{shortOrderId(String(o.client_order_id || ""))}</td></tr>
              {/each}
            </tbody></table>
          {/if}
        {/if}
      </div>
    </div>
  </section>
  <aside class="col right scroll">
    <div class="card">
      <div class="ph" style="padding:12px 0 6px"><h3 class="cond">The race · from $1M</h3>
        <span class="eqr">{#each [["1D", "1D"], ["1W", "1W"], ["1M", "1M"], ["ALL", "All"]] as [k, label]}<button class:on={eqRange === k} onclick={() => (eqRange = k as any)}>{label}</button>{/each}</span></div>
      <div class="herobox"><Hero compact name={hero.name} color={hero.color} value={hero.value} start={hero.start} capital={st?.capital || 1e6} range={eqRange} at={hero.at} cash={hero.cash} /></div>
      <div class="eqbox" style="height:clamp(160px, 22vh, 300px)"><Equity series={race.series} dates={race.dates} opts={eqOpts} /></div>
    </div>
    <div class="card">
      <div class="ph" style="padding:12px 0 6px"><h3 class="cond">Standings</h3><span class="muted" style="font-size:.82em">click a book to see its numbers · ● shows/hides</span></div>
      <div class="race" style="grid-template-columns:auto 1fr auto auto auto auto">
        {#each standings as b, i (b.key)}
          <span class="rank">{i + 1}</span><button class="nm" class:focus={b.key === focus} class:off={hidden.has(b.key)} title={b.desc || b.name}
            onclick={() => { if (!hidden.has(b.key)) focus = b.key; }}><i style="background:var({b.color})"></i>{b.name}{#if b.sim && !b.key.startsWith("hold")}<em> sim</em>{/if}</button>
          <span class="hi">{b.e == null ? "—" : money(b.e, 0)}</span><span class={b.t == null ? "muted" : cl(b.t)} style="font-weight:600">{b.t == null ? "" : sg(b.t * 100) + "%"}</span>
          <span class="muted" title={b.fees.sim ? "simulated fees" : "fees paid"}>{b.fees.value ? "−" + money(b.fees.value, 0) + (b.fees.sim ? " sim" : "") : ""}</span>
          <button class="eye" class:off={hidden.has(b.key)} disabled={b.key === "slow"} title={b.key === "slow" ? "The real bot always shows" : hidden.has(b.key) ? "Show on chart" : "Hide from chart"}
            onclick={() => toggle(b.key)}>{hidden.has(b.key) ? "○" : "●"}</button>
        {/each}
      </div>
    </div>
    <div class="card">
      <div class="ph" style="padding:12px 0 6px"><h3 class="cond">System</h3><span class="muted" style="font-size:.82em">Alpaca crypto paper</span></div>
      <dl class="kv">
        {#if !st}<dt>Status</dt><dd class="down">{down || "Connecting"}</dd><dt>Note</dt><dd>Panels fill in once the crypto bot is deployed.</dd>
        {:else}{@const next = st.next_slot ? new Date(st.next_slot) : null}
          <dt>Status</dt><dd><span class={sysState?.[1]}>{sysState?.[0]}</span></dd>
          <dt>Last check</dt><dd>{($now, age(st.updated))}</dd>
          <dt>Next decision</dt><dd>{next ? `${et(next).md} ${et(next).hm} ET` : "—"}</dd>
          <dt>Open orders</dt><dd>{(st.orders || []).filter((o: Obj) => !/fill|cancel|reject|expire|not_found/i.test(o.status || "")).length}</dd>
          {#if st.error}<dt>Error</dt><dd><span class="down">{st.error}</span></dd>{/if}
        {/if}
      </dl>
    </div>
  </aside>
</div>
