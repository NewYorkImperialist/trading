<script lang="ts">
  // MARKET MAKING screen (Citadel mode): three simulated market makers running side by side on the real Kraken
  // BTC-USD book (/api/mm/book), or on a demo feed when that endpoint isn't deployed. Nothing places orders.
  import { onMount } from "svelte";
  import { live } from "../stores";
  import { now } from "../stores";
  import { et } from "../live";
  import { MarketSim, DemoFeed, parseBook, latencyAt, latText, whoAt, MODE_KEYS, best, midOf, type ModeKey, type Trade } from "../mm-sim";

  const PRODUCT = "BTC-USD";
  const MODES: { key: ModeKey; name: string; color: string; tag: string; sub: string; explain: string; cap: number }[] = [
    { key: "fan", name: "FANTASY", color: "var(--fan)", tag: "F", sub: "not possible", cap: .05,
      explain: "Pretend we're first in line at the best prices: every trade on our side fills us, and whatever we're left holding vanishes at the mid price for free, plus a small rebate. Not possible in real life." },
    { key: "cit", name: "CITADEL-STYLE", color: "var(--cit)", tag: "C", sub: "how wholesalers earn", cap: .5,
      explain: "Made-up retail orders (like Robinhood's) arrive at random. We fill them at the exchange's best price plus the small markup a retail app shows. They don't know where price goes next, so the gap mostly sticks. Leftover coins get hedged on the real book." },
    { key: "real", name: "REALISTIC", color: "var(--real)", tag: "R", sub: "physics on", cap: .25,
      explain: "Us quoting on the real book. We wait in line behind everyone already at our price, and when a burst of trades moves the price before we move our quote, they trade against our stale quote. Drag OUR SPEED. (Real fast firms also see moves coming from other exchanges; we can't simulate that.)" },
  ];
  const FEES: [string, string][] = [["auto", "AUTO · follows speed"], ["16", "0.16% retail"], ["8", "0.08% mid tier"], ["0", "0% top tier"]];
  // AUTO: firms that fast trade huge volume and sit in the exchange's lowest fee tiers.
  const autoFee = (lat: number) => lat >= 20e-3 ? 16 : lat >= 1e-3 ? 8 : lat >= 50e-6 ? 2 : 0;

  const q = new URLSearchParams(location.search).get("lat");
  const initX = q != null && isFinite(+q) ? Math.max(0, Math.min(5, +q)) : 0.4; // ≈40 ms: about our real speed
  let latX = $state(initX), feeSel = $state("auto");
  let lat = $derived(latencyAt(latX));
  let makerBp = $derived(feeSel === "auto" ? autoFee(lat) : +feeSel);

  let sim = new MarketSim({ latency: latencyAt(initX), makerBp: autoFee(latencyAt(initX)) });
  let v = $state(0), source: "wait" | "live" | "demo" = $state("wait"), stale = $state(false), feedErr = $state("");
  let since = 0, tape: Trade[] = [], lastAt = 0, demo: DemoFeed | null = null, demoTimer: ReturnType<typeof setInterval> | undefined;

  function applySpeed() {
    sim.cfg.makerBp = makerBp;
    sim.setLatency(lat); // a new speed starts REALISTIC over, so its numbers belong to that speed
    v++;
  }
  function changeFee() { sim.cfg.makerBp = makerBp; sim.reset(["real"]); v++; }
  function reset() { sim.reset(); v++; }
  $effect(() => { void makerBp; sim.cfg.makerBp = makerBp; });

  function remember(trades: Trade[]) {
    if (!trades.length) return;
    tape = [...trades.slice().sort((a, b) => b.t - a.t), ...tape].slice(0, 40);
  }

  // Live feed: one poll a second while visible (the shared store pauses when the window is hidden).
  const feedSrc = live<any>(`mm-book-${PRODUCT}`, async () => {
    const r = await fetch(`/api/mm/book?product=${PRODUCT}&since=${since}`, { cache: "no-store" });
    if (!r.ok) throw new Error(`HTTP ${r.status}`);
    return r.json();
  }, 1000, 3000);

  function startDemo() {
    if (demo) return;
    source = "demo";
    const t0 = Date.now();
    demo = new DemoFeed(11, t0 - 120000);
    for (let t = t0 - 119000; t <= t0; t += 1000) { const p = demo.poll(t); sim.feed(p.book, p.trades); remember(p.trades); }
    v++;
    demoTimer = setInterval(() => {
      if (document.visibilityState === "hidden" || !demo) return;
      const p = demo.poll(Date.now()); sim.feed(p.book, p.trades); remember(p.trades); v++;
    }, 1000);
  }
  function stopDemo() { clearInterval(demoTimer); demo = null; }

  function onFeed(s: { data: any; error: unknown; at: number }) {
    if (!s.at || s.at === lastAt) return;
    lastAt = s.at;
    if (s.error || !s.data) {
      feedErr = String((s.error as any)?.message || s.error || "no data");
      if (source === "live") stale = true; else startDemo();
      return;
    }
    if (source !== "live") {
      // The real feed came up: drop the demo and start every simulator fresh on real data.
      stopDemo(); tape = []; since = 0;
      sim = new MarketSim({ latency: lat, makerBp });
      source = "live";
    }
    const p = parseBook(s.data);
    if (p.seq < since) sim.resync(); // the server restarted and its trade counter began again
    since = p.seq;
    sim.feed(p.book, p.trades);
    remember(p.trades);
    stale = !p.live; feedErr = "";
    v++;
  }

  onMount(() => {
    const unsub = feedSrc.store.subscribe(onFeed);
    return () => { unsub(); stopDemo(); };
  });

  // Everything the template reads, recomputed on each tick (v).
  let view = $derived.by(() => {
    void v;
    // Copies of each mode's numbers: the sim mutates its objects in place, so the same reference wouldn't re-render.
    const b = best(sim.book), mid = midOf(sim.book), rq = { ...sim.modes.real.quote! };
    return { b, mid, rq, modes: MODE_KEYS.map(k => { const m = sim.modes[k]; return { k, s: { ...m, feed: m.feed.slice(0, 24) }, fps: sim.fps(k), pace: sim.pace(k) }; }), t: sim.book?.t ?? null, tape: tape.slice(0, 14) };
  });

  // Order-book ladder: as many levels as fit, our quotes tagged. A stale REALISTIC quote that's no longer in the
  // book (the price ran through it) still gets its own row so you can see it.
  let ladderH = $state(400);
  let ladder = $derived.by(() => {
    void v;
    const bk = sim.book, n = Math.max(5, Math.floor((ladderH - 26) / 36));
    if (!bk || !view.b) return null;
    const rq = view.rq, tick = sim.cfg.tick;
    const asks = bk.asks.slice(0, n).map(l => ({ px: l[0], sz: l[1], stale: false })), bids = bk.bids.slice(0, n).map(l => ({ px: l[0], sz: l[1], stale: false }));
    const near = (a: number, b: number) => Math.abs(a - b) < tick * 1e-3;
    if (rq.ask != null && !asks.some(l => near(l.px, rq.ask!)) && rq.ask < asks[asks.length - 1].px) { asks.push({ px: rq.ask, sz: 0, stale: rq.ask < view.b.ask }); asks.sort((a, b) => a.px - b.px); asks.length = Math.min(asks.length, n); }
    if (rq.bid != null && !bids.some(l => near(l.px, rq.bid!)) && rq.bid > bids[bids.length - 1].px) { bids.push({ px: rq.bid, sz: 0, stale: rq.bid > view.b.bid }); bids.sort((a, b) => b.px - a.px); bids.length = Math.min(bids.length, n); }
    const mx = Math.max(...asks.map(l => l.sz), ...bids.map(l => l.sz), 1e-9);
    const tags = (px: number, side: "bid" | "ask") => {
      const t: [string, string][] = [];
      if (near(px, side === "ask" ? view.b!.ask : view.b!.bid)) t.push(["F", "var(--fan)"], ["C", "var(--cit)"]);
      const r = side === "ask" ? rq.ask : rq.bid;
      if (r != null && near(px, r)) t.push(["R", "var(--real)"]);
      return t;
    };
    return { asks: asks.reverse().map(l => ({ ...l, w: l.sz / mx * 100, tags: tags(l.px, "ask") })), bids: bids.map(l => ({ ...l, w: l.sz / mx * 100, tags: tags(l.px, "bid") })), spread: view.b.ask - view.b.bid };
  });

  const money = (x: number) => (x < 0 ? "−$" : "+$") + Math.abs(x).toLocaleString("en-US", { minimumFractionDigits: 2, maximumFractionDigits: 2 });
  const usd = (x: number, d = 1) => x.toLocaleString("en-US", { minimumFractionDigits: d, maximumFractionDigits: d });
  const hms = (t: number) => { const d = new Date(t); return d.toLocaleTimeString("en-US", { hour12: false, timeZone: "America/New_York" }) + "." + String(d.getMilliseconds()).padStart(3, "0").slice(0, 1); };
  const tone = (x: number) => x > 0 ? "up" : x < 0 ? "down" : "";

  // P&L sparkline on a canvas: green above zero, red below.
  function chart(cv: HTMLCanvasElement, arg: { hist: { t: number; v: number }[]; v: number }) {
    const draw = (a: typeof arg) => {
      const d = devicePixelRatio || 1, W = cv.clientWidth, H = cv.clientHeight;
      if (!W || !H) return;
      if (cv.width !== W * d || cv.height !== H * d) { cv.width = W * d; cv.height = H * d; }
      const g = cv.getContext("2d")!; g.setTransform(d, 0, 0, d, 0, 0); g.clearRect(0, 0, W, H);
      const h = a.hist.map(p => p.v); if (h.length < 2) return;
      let lo = Math.min(0, ...h), hi = Math.max(0, ...h); const pad = (hi - lo) * .1 || 1; lo -= pad; hi += pad;
      const x = (i: number) => i / (h.length - 1) * W, y = (val: number) => (hi - val) / (hi - lo) * H;
      g.strokeStyle = "#262626"; g.lineWidth = 1; g.beginPath(); g.moveTo(0, y(0)); g.lineTo(W, y(0)); g.stroke();
      const last = h[h.length - 1];
      g.beginPath(); h.forEach((val, i) => i ? g.lineTo(x(i), y(val)) : g.moveTo(x(i), y(val)));
      g.strokeStyle = last >= 0 ? "#1dc46e" : "#ff4646"; g.lineWidth = 1.5; g.stroke();
      g.lineTo(W, y(0)); g.lineTo(0, y(0)); g.closePath(); g.fillStyle = last >= 0 ? "rgba(29,196,110,.12)" : "rgba(255,70,70,.12)"; g.fill();
    };
    draw(arg);
    const ro = new ResizeObserver(() => draw(arg)); ro.observe(cv);
    return { update(a: typeof arg) { arg = a; draw(a); }, destroy() { ro.disconnect(); } };
  }
</script>

<div class="mm-head">
  <div class="name">TRADING LAB</div>
  <div class="modes"><b data-mode="stocks">STOCKS</b><b data-mode="crypto">CRYPTO</b><b data-mode="mm">MARKET MAKING</b></div>
  <div><span>MARKET</span><b>BTC-USD · KRAKEN BOOK</b></div>
  <div><b class="mm-sim">SIMULATION · {source === "live" ? "LIVE BOOK" : source === "demo" ? "DEMO DATA" : "CONNECTING"}</b></div>
  <div class="mm-lat" title="How long it takes us to see the market and move our quote. Slower quotes get traded against when the price moves."><span>OUR SPEED</span>
    <input type="range" min="0" max="5" step="0.01" bind:value={latX} oninput={applySpeed}><span class="val">{latText(lat)} {whoAt(lat)}</span></div>
  <div title="REALISTIC's maker fee per fill. Fast firms trade huge volume and sit in the exchange's lowest fee tiers; AUTO assumes your tier improves with your speed."><span>FEE TIER</span>
    <select bind:value={feeSel} onchange={changeFee}>{#each FEES as [k, label]}<option value={k}>{label}</option>{/each}</select><b>{makerBp === 0 ? "0%" : (makerBp / 100).toFixed(2) + "%"}</b></div>
  <div><button class="reset" onclick={reset}>RESET</button></div>
  <div class="grow"></div>
  <div title="Time of the latest book update (now: {et($now).hms} ET)"><span>BOOK</span><b>{view.t ? et(new Date(view.t)).hms : "—"} ET</b></div>
</div>
{#if source === "demo"}
  <div class="mm-banner"><b>LIVE BOOK FEED NOT DEPLOYED YET</b> — showing replay demo (made-up prices shaped like the real feed). It switches to the real Kraken book by itself once the server has it. {#if feedErr}<span class="dim">({feedErr})</span>{/if}</div>
{:else if source === "live" && stale}
  <div class="mm-banner"><b>BOOK FEED STALE</b> — the recorder hasn't updated the book in the last few seconds; the simulators pause until it does.</div>
{/if}

<div class="mm-main">
  <section class="mm-p">
    <h2 class="mm-h2">ORDER BOOK<span class="r">our quotes tagged</span></h2>
    <div class="mm-ladder" bind:clientHeight={ladderH}>
      {#if ladder}
        {#each ladder.asks as l}
          <div class="mm-row ask" class:stale={l.stale}><span class="tags">{#each l.tags as [k, c]}<i style="background:{c}">{k}</i>{/each}</span><span></span>
            <span class="px">{usd(l.px)}</span><span class="sz r"><b style="width:{l.w}%"></b><span>{l.sz ? l.sz.toFixed(4) : l.stale ? "stale" : ""}</span></span></div>
        {/each}
        <div class="mm-mid">{usd(view.mid ?? 0, 2)} <span>mid · spread ${usd(ladder.spread, 2)}</span></div>
        {#each ladder.bids as l}
          <div class="mm-row bid" class:stale={l.stale}><span class="tags">{#each l.tags as [k, c]}<i style="background:{c}">{k}</i>{/each}</span>
            <span class="sz l"><b style="width:{l.w}%"></b><span>{l.sz ? l.sz.toFixed(4) : l.stale ? "stale" : ""}</span></span><span class="px">{usd(l.px)}</span><span></span></div>
        {/each}
      {:else}
        <div class="mm-row"><span></span><span class="dim">waiting for the book…</span></div>
      {/if}
    </div>
    <h2 class="mm-h2">MARKET TRADES<span class="r">everyone · taker side</span></h2>
    <div class="mm-tape">
      {#each view.tape as t (t.seq)}
        <div><span class="dim">{hms(t.t)}</span><span class={t.side === "buy" ? "up" : "down"}>{usd(t.px)}</span><span style="text-align:right">{t.qty.toFixed(4)}</span></div>
      {/each}
    </div>
  </section>

  <div class="mm-modes">
    {#each MODES as m, i (m.key)}{@const x = view.modes[i]}{@const s = x.s}{@const bf = s.pnl - s.fees}
      {@const w = Math.min(50, Math.abs(s.inv) / m.cap * 50)}
      <section class="mm-mode">
        <h2 class="mm-h2"><i style="background:{m.color}"></i>{m.name}<span class="r">{m.sub}</span></h2>
        <div class="mm-explain">{m.explain}</div>
        <div class="mm-pnl"><b class={s.pnl >= 0 ? "up" : "down"}>{money(s.pnl)}</b><span>P&amp;L this session</span></div>
        <div class="mm-chart"><canvas use:chart={{ hist: s.hist, v }}></canvas></div>
        <div class="mm-stats">
          <div><span>FILLS / SEC</span><b>{x.fps.toFixed(1)}</b></div>
          <div><span>TOTAL FILLS</span><b>{s.fills.toLocaleString()}</b></div>
          <div><span>SPREAD EARNED</span><b class="up">{money(s.spread)}</b></div>
          <div><span>PICKED OFF</span><b class={s.adverse ? "down" : ""}>{s.adverse ? money(s.adverse) : "$0.00"}</b></div>
          <div><span>{m.key === "fan" ? "REBATES" : m.key === "cit" ? "HEDGING" : "FEES"}</span><b class={tone(s.fees)}>{money(s.fees)}</b></div>
          <div><span>WIN RATE</span><b>{s.fills ? Math.round(s.wins / s.fills * 100) + "%" : "—"}</b></div>
          <div><span>BEFORE FEES</span><b class={tone(bf)}>{money(bf)}</b></div>
          <div><span>PACE / HOUR</span><b class={tone(x.pace)}>{x.pace ? money(x.pace) : "—"}</b></div>
        </div>
        <div class="mm-inv"><div class="l"><span>INVENTORY (BTC held)</span><span class="hi">{s.inv.toFixed(4)}</span></div>
          <div class="g"><em></em><b style="left:{s.inv >= 0 ? 50 : 50 - w}%;width:{w}%;background:{Math.abs(s.inv) > m.cap * .8 ? 'var(--down)' : m.color}"></b></div>
          <div class="l"><span>short</span><span>flat = safe</span><span>long</span></div></div>
        <h2 class="mm-h2" style="color:var(--dim)">OUR FILLS<span class="r">newest first</span></h2>
        <div class="mm-feed">
          {#each s.feed as f}
            <div><span class="dim">{hms(f.t)}</span><span class={f.side === "BUY" ? "up" : "down"}>{f.side}</span><span class={/picked|hedge/.test(f.note) ? "down" : "dim"}>{f.note}</span><span style="text-align:right" class="hi">{usd(f.px)}</span></div>
          {/each}
        </div>
      </section>
    {/each}
  </div>
</div>

<div class="mm-status">
  <div>F = FANTASY quote · C = CITADEL-STYLE quote · R = REALISTIC quote</div>
  <div>SPREAD = gap between the best buy and sell offers; market makers earn it</div>
  <div>Book updates ~1/s, trades carry exchange timestamps; sub-second speeds are approximate</div>
  <div>SIMULATED ONLY · NO ORDERS</div>
</div>
