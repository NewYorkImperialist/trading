<script lang="ts">
  // MARKET MAKING screen: three simulated books side by side on the real Kraken BTC-USD book (/api/mm/book), or on
  // a demo feed when that endpoint isn't deployed. A desk-style layout: numbers first, explanations in tooltips.
  // Nothing places orders.
  import { onMount } from "svelte";
  import { live } from "../stores";
  import { now } from "../stores";
  import { et } from "../live";
  import { MarketSim, DemoFeed, parseBook, latencyAt, latText, whoAt, MODE_KEYS, MARKOUTS, best, midOf, loadFv, type ModeKey, type Trade, type Tag } from "../mm-sim";
  // CITADEL + MODEL: the learned fair value (5 s ridge, models/fv-btc-v1.json), bundled with the page.
  import FVJ from "../fv/fv-btc-v1.json" with { type: "json" };
  const FV = loadFv(FVJ, "5");
  const FV_TIP = "CITADEL + MODEL: the same CITADEL on the same customer orders, but its fair value comes from a ridge model trained on the recorder's Kraken book, trades and Coinbase (26 features, 5 s horizon; docs/fair-value-models.md). Dashed line on the chart. Δ = model minus CITADEL.";

  const PRODUCT = "BTC-USD";
  const MODES: { key: ModeKey; name: string; color: string; sub: string; tip: string; limit: number }[] = [
    { key: "fan", name: "FANTASY", color: "var(--fan)", sub: "TOUCH · FIRST IN QUEUE", limit: .05,
      tip: "Unrealistic on purpose: first in line at the best prices, filled by every trade on our side, flattened at mid for free, plus a rebate." },
    { key: "cit", name: "CITADEL", color: "var(--cit)", sub: "INTERNALIZER · RETAIL FLOW", limit: .6,
      tip: "How a retail crypto wholesaler earns: apps charge their customers a spread (Robinhood ~0.96% each way) and pass most of it back as payment (0.95%); we fill at the app's price, keep the ~1–2bp left, route away the orders that look sharp, net buyers against sellers and hedge the rest on Kraken at its real spread plus taker fees. Customer orders are simulated (mostly uninformed retail, some informed); prices, spreads and hedges use the real book. Runs 10 s behind live so the simulator can create orders that know the next move; decisions never see it." },
    { key: "real", name: "REALISTIC", color: "var(--real)", sub: "KRAKEN MAKER · QUEUE", limit: .25,
      tip: "Us quoting on the real book: behind the queue at our price, picked off when a burst moves the price before we move our quote. Faster firms also see moves on other venues first." },
  ];
  const FEES: [string, string][] = [["auto", "AUTO"], ["16", "16bp"], ["8", "8bp"], ["0", "0bp"]];
  // AUTO: firms that fast trade huge volume and sit in the exchange's lowest fee tiers.
  const autoFee = (lat: number) => lat >= 20e-3 ? 16 : lat >= 1e-3 ? 8 : lat >= 50e-6 ? 2 : 0;
  const REFS: [string, string][] = [["retail", "RETAIL APPS"], ["3", "STOCK-LIKE 3bp"], ["0", "VENUE BEST"]];
  const refCfg = (x: string) => x === "retail" ? { retail: true, refSpreadBp: 3 } : { retail: false, refSpreadBp: +x };
  const TAG_COLOR: Record<Tag, string> = { MAKER: "var(--dim)", PICKED: "var(--down)", RETAIL: "var(--up)", SHARP: "var(--down)", ROUTED: "var(--dim)", HEDGE: "var(--label)" };

  // ALL TIME: the same simulators running 24/7 on the server (src/mmsim.rs) with fixed settings; LIVE SESSION is
  // this window's own run (resets on reload, follows the latency slider). Server books per column:
  const REAL_KEYS: [string, string][] = [["real_40ms", "40ms"], ["real_1ms", "1ms"], ["real_1us", "1µs"]];
  const RANGES = ["1H", "1D", "1W", "1M", "ALL"];
  let span: "session" | "all" = $state("session"), picked = false, range = $state("1D"), realKey = $state("real_40ms");
  let simApi: "wait" | "ok" | "off" = $state("wait");
  const serverKey = (k: ModeKey) => k === "fan" ? "fantasy" : k === "cit" ? "citadel" : realKey;
  const sumSrc = live<any>("mm-sim-summary", async () => {
    const r = await fetch("/api/mm/sim/summary", { cache: "no-store" });
    if (!r.ok) throw new Error(`HTTP ${r.status}`);
    return r.json();
  }, 5000, 15000);
  const histSrc = (book: string, rg: string) => live<any>(`mm-sim-hist-${book}-${rg}`, async () => {
    const r = await fetch(`/api/mm/sim/history?book=${book}&range=${rg}`, { cache: "no-store" });
    if (!r.ok) throw new Error(`HTTP ${r.status}`);
    return r.json();
  }, rg === "1H" ? 15000 : 60000, 180000);
  const sumStore = sumSrc.store;
  let hFan = $derived(histSrc("fantasy", range).store), hCit = $derived(histSrc("citadel", range).store), hReal = $derived(histSrc(realKey, range).store);
  let hFv = $derived(histSrc("citadel_fv", range).store);
  // CITADEL + MODEL, ALL TIME: the server book citadel_fv (absent on servers without it).
  let allFv = $derived.by(() => {
    const b = $sumStore.data?.books?.citadel_fv; if (simApi !== "ok" || !b) return null;
    const a = b.all;
    return { pnl: a.pnl as number, today: b.today.pnl as number, mk: a.markout_bp as (number | null)[], int: a.cit ? a.cit.internal / Math.max(1, a.cit.orders) : null,
      hist: (($hFv.data?.points || []) as [number, number][]).map(([t, v]) => ({ t, v })) };
  });
  function pickSpan(x: "session" | "all") { picked = true; span = x; }
  $effect(() => {
    const st = $sumStore;
    if (st.data?.books) { if (simApi !== "ok") { simApi = "ok"; if (!picked) span = "all"; } }
    else if (st.error && simApi === "wait") simApi = "off";
  });
  let allModes = $derived.by(() => {
    const sum = $sumStore.data;
    if (simApi !== "ok" || !sum?.books) return null;
    const hs = { fan: $hFan.data?.points, cit: $hCit.data?.points, real: $hReal.data?.points } as Record<ModeKey, [number, number][] | undefined>;
    return MODE_KEYS.map(k => {
      const b = sum.books[serverKey(k)]; if (!b) return null;
      const a = b.all;
      const s = { pnl: a.pnl, inv: a.inv, fills: a.fills, notional: a.notional, spread: a.spread, fees: a.fees, adverse: a.adverse,
        resolved: a.resolved, wins: (a.win_rate ?? 0) * a.resolved, cit: a.cit ?? undefined,
        feed: (b.feed || []).map((f: any) => ({ ...f, vsMidBp: f.vs_mid_bp })),
        hist: (hs[k] || []).map(([t, v]) => ({ t, v })) };
      return { k, s, fps: b.live.fps, pace: b.pace_day as number | null, mid: b.live.mid, mk: a.markout_bp as (number | null)[], today: b.today.pnl as number,
        lat: b.latency_s as number, maker: b.maker_bp as number };
    });
  });
  let histSince = $derived($sumStore.data?.since ? new Date($sumStore.data.since) : null);

  // Desk: the crypto screen (three simulators on Kraken BTC-USD) or the US-stock wholesaler (server only, on the
  // stock bot's IEX quotes; wholesale.rs). ?desk=us|crypto overrides the remembered choice.
  const DESK_KEY = "tl-mm-desk";
  const qd = new URLSearchParams(location.search).get("desk");
  type Desk = "crypto" | "us" | "opt";
  const isDesk = (x: any): x is Desk => x === "us" || x === "crypto" || x === "opt";
  let desk: Desk = $state(isDesk(qd) ? qd : (() => { try { const x = localStorage.getItem(DESK_KEY); return isDesk(x) ? x : "crypto"; } catch { return "crypto"; } })());
  function pickDesk(x: Desk) { desk = x; try { localStorage.setItem(DESK_KEY, x); } catch { /* private window */ } }
  // OPTIONS desk (server only, options_wholesale.rs): indicative option quotes for five underlyings during the session.
  let hOpt = $derived(histSrc("citadel_opt", range).store);
  let opt = $derived(($sumStore.data?.books?.citadel_opt ?? null) as any);
  let optHist = $derived(desk === "opt" ? (($hOpt.data?.points || []) as [number, number][]).map(([t, v]) => ({ t, v })) : []);
  let optScale = $state(new URLSearchParams(location.search).get("scale") === "real");
  const usd0 = (x: number | null | undefined) => x == null || !isFinite(x) ? "—" : (x < 0 ? "−" : "") + "$" + Math.abs(x).toLocaleString("en-US", { maximumFractionDigits: 0 });
  const pc = (x: number | null | undefined, signed = false) => x == null || !isFinite(x) ? "—" : (signed && x > 0 ? "+" : x < 0 ? "−" : "") + "$" + Math.abs(x).toFixed(3);
  const age = (s: number | null | undefined) => s == null || !isFinite(s) ? "—" : s < 120 ? Math.round(s) + "s" : s < 7200 ? Math.round(s / 60) + "m" : (s / 3600).toFixed(1) + "h";
  // Attribution: what the P&L is made of (sums exactly to the total, see docs/options-wholesaler.md §3).
  const ATTR: [string, (l: any) => number, string][] = [
    ["EDGE", l => l.edge, "Edge at fill vs our theo: Σ −qty × (price − theo) × 100"],
    ["Δ OPT+STK", l => l.opt_delta + l.stock, "Option delta × spot move plus the stock hedge × spot move (≈ 0 when hedged)"],
    ["GAMMA", l => l.gamma, "½ Γ dS² on the option book: short options lose when the underlying moves"],
    ["THETA", l => l.theta, "Time decay of the book (sequential revaluation at the old spot and vol)"],
    ["VEGA", l => l.vega, "Smile changes on the book, sticky strike"],
    ["RESID", l => l.residual, "Higher-order terms, new strikes and settlement at intrinsic"],
    ["PFOF", l => l.pfof, "Payment for order flow, $0.41/contract (Robinhood 606 Jun 2026: 34.94¢ market, 41.73¢ marketable limit)"],
    ["FEES", l => l.fees, "Cboe AIM contra $0.07 or lit $0.48, OCC $0.025, FINRA TAF and Section 31 on sales"],
    ["HEDGE", l => l.hedge_cost, "Half a cent per share on stock hedges plus Section 31 on sales"]];
  const ROUTES: [string, string, string][] = [["auction", "AUCTION", "var(--cit)"], ["lit", "LIT", "var(--label)"], ["decline", "DECLINE", "var(--dim)"], ["lost", "LOST", "var(--down)"], ["limit", "LIMIT", "#7a4fe8"]];
  const ROUTE_TIP = "AUCTION: we stop the order in an exchange price-improvement auction (Cboe AIM / PIXL / PIP, 100 ms) and keep it, or 50% if a responder improves. LIT: penny-wide NBBO and ≤ 49 contracts, where the one-tick rule would give away the whole spread, so it trades on the lit book and our quote gets 25%. DECLINE: theo outside the touch. LOST: an improver beat our floor. LIMIT: the order adds vega or gamma past a limit.";
  const DIFF_OPT = ["Indicative feed, not OPRA: Alpaca's free derivative of the real quotes; trades (and so the flow volume) are 15 minutes late",
    "Customer orders are synthetic: sizes and sides from 2019–2021 retail data (Bryzgalova, Pavlova & Sikorskaya), contract mix from the real tape",
    "No information content in the flow: retail orders don't know the next move", "Five underlyings, nearest 2 expiries, ±10 strikes, polled every 30 s",
    "One quadratic smile per expiry (Black-76, European); no early exercise, events or term structure",
    "Auction outcomes are rule-based (Cboe 5.37) plus an assumed improver rate; the real responders aren't visible",
    "No multi-leg, index or 101+ contract orders; no marketing-fee rebates, break-up credits or capital charge",
    "Expiring contracts settle at intrinsic in cash (really: exercise/assignment into stock)"];
  let hUs = $derived(histSrc("citadel_us", range).store);
  // REAL SCALE: our results multiplied up to Citadel's size (shares per day), next to Citadel's published figures.
  let usScale = $state(new URLSearchParams(location.search).get("scale") === "real");
  let cScale = $state(new URLSearchParams(location.search).get("scale") === "real");
  // Crypto REAL SCALE (server only): Citadel's estimated retail crypto $/day (sourced app volume × an assumed share) ÷ ours.
  let cReal = $derived(($sumStore.data?.books?.citadel?.real ?? null) as any);
  const cRealTip = (R: any) => R ? `k = ${abbr(R.real_usd_day)}/day estimated Citadel retail crypto ÷ ${abbr(R.our_usd_day)}/day ours = ×${R.k == null ? "—" : abbr(R.k, false)} · crypto ≈ ${(R.crypto_vs_stock * 100).toFixed(2)}% of its retail stock dollars · ` +
    Object.values(R.refs).map((x: any) => x.src).join(" · ") : "";
  let us = $derived(($sumStore.data?.books?.citadel_us ?? null) as any);
  let usHist = $derived(desk === "us" ? (($hUs.data?.points || []) as [number, number][]).map(([t, v]) => ({ t, v })) : []);

  const q = new URLSearchParams(location.search).get("lat");
  const initX = q != null && isFinite(+q) ? Math.max(0, Math.min(5, +q)) : 0.4; // ≈40 ms: about our real speed
  let latX = $state(initX), feeSel = $state("auto"), refSel = $state("retail"), info = $state(false);
  let lat = $derived(latencyAt(latX));
  let makerBp = $derived(feeSel === "auto" ? autoFee(lat) : +feeSel);

  const make = () => new MarketSim({ latency: lat, makerBp, ...refCfg(refSel) });
  const makeFv = () => new MarketSim({ latency: lat, makerBp, ...refCfg(refSel), fv: FV });
  let sim = new MarketSim({ latency: latencyAt(initX), makerBp: autoFee(latencyAt(initX)) });
  // CITADEL + MODEL, LIVE SESSION: a second simulator fed the same data (only its CITADEL book is shown).
  let simFv = new MarketSim({ latency: latencyAt(initX), makerBp: autoFee(latencyAt(initX)), fv: FV });
  const feedAll = (book: any, trades: Trade[]) => { sim.feed(book, trades); simFv.feed(book, trades); };
  let v = $state(0), source: "wait" | "live" | "demo" = $state("wait"), stale = $state(false), feedErr = $state("");
  let venue: "off" | "connecting" | "live" = $state("off");
  let since = 0, tape: Trade[] = [], lastAt = 0, demo: DemoFeed | null = null, demoTimer: ReturnType<typeof setInterval> | undefined;

  function applySpeed() { sim.cfg.makerBp = makerBp; sim.setLatency(lat); simFv.cfg.makerBp = makerBp; simFv.setLatency(lat); v++; } // a new speed restarts REALISTIC only
  function changeFee() { sim.cfg.makerBp = makerBp; sim.reset(["real"]); v++; }
  function changeRef() { Object.assign(sim.cfg, refCfg(refSel)); sim.reset(["cit"]); Object.assign(simFv.cfg, refCfg(refSel)); simFv.reset(["cit"]); v++; }
  function reset() { sim.reset(); simFv.reset(); v++; }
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
    for (let t = t0 - 119000; t <= t0; t += 1000) { const p = demo.poll(t); feedAll(p.book, p.trades); remember(p.trades); }
    v++;
    demoTimer = setInterval(() => {
      if (document.visibilityState === "hidden" || !demo) return;
      const p = demo.poll(Date.now()); feedAll(p.book, p.trades); remember(p.trades); v++;
    }, 1000);
  }
  function stopDemo() { clearInterval(demoTimer); demo = null; }

  // Second venue: Coinbase's public ticker straight from the browser, a lead signal for CITADEL's fair value.
  // Only with the live Kraken book (the demo's prices are made up). Fails quietly to "off".
  let ws: WebSocket | null = null, wsRetry: ReturnType<typeof setTimeout> | undefined, wsBackoff = 2000, closing = false;
  function connectVenue() {
    if (ws || closing) return;
    venue = "connecting";
    try { ws = new WebSocket("wss://ws-feed.exchange.coinbase.com"); } catch { venue = "off"; ws = null; return; }
    ws.onopen = () => ws?.send(JSON.stringify({ type: "subscribe", product_ids: ["BTC-USD"], channels: ["ticker"] }));
    ws.onmessage = e => {
      try {
        const m = JSON.parse(e.data);
        if (m.type !== "ticker") return;
        const t = Date.parse(m.time), b = +m.best_bid, a = +m.best_ask;
        // The ticker's `side` is the taker's (checked against Coinbase's REST trades, which report the maker's).
        if (isFinite(t) && b > 0 && a > 0) { const q = +m.last_size || 0; sim.feedVenue(t, b, a, q, m.side === "buy"); simFv.feedVenue(t, b, a, q, m.side === "buy"); venue = "live"; wsBackoff = 2000; }
      } catch { /* ignore malformed */ }
    };
    ws.onclose = ws.onerror = () => {
      ws = null; venue = "off";
      if (!closing) { clearTimeout(wsRetry); wsRetry = setTimeout(connectVenue, wsBackoff); wsBackoff = Math.min(60000, wsBackoff * 2); }
    };
  }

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
      sim = make(); simFv = makeFv();
      source = "live";
      connectVenue();
    }
    const p = parseBook(s.data);
    if (p.seq < since) { sim.resync(); simFv.resync(); } // the server restarted and its trade counter began again
    since = p.seq;
    feedAll(p.book, p.trades);
    remember(p.trades);
    stale = !p.live; feedErr = "";
    v++;
  }

  onMount(() => {
    const unsub = feedSrc.store.subscribe(onFeed);
    return () => { unsub(); stopDemo(); closing = true; clearTimeout(wsRetry); ws?.close(); };
  });

  // Everything the template reads, recomputed on each tick (v).
  let view = $derived.by(() => {
    void v;
    // Copies of each mode's numbers: the sim mutates its objects in place, so the same reference wouldn't re-render.
    const b = best(sim.book), mid = midOf(sim.book), rq = { ...sim.modes.real.quote! };
    return { b, mid, rq, t: sim.book?.t ?? null, tape: tape.slice(0, 18), citLag: sim.citClock != null && sim.book ? (sim.book.t - sim.citClock) / 1000 : null,
      modes: MODE_KEYS.map(k => { const m = sim.modes[k]; return { k, s: { ...m, cit: m.cit ? { ...m.cit } : undefined, feed: m.feed.slice(0, 40) }, fps: sim.fps(k), pace: sim.pace(k), mid: sim.markMid(k),
        mk: MARKOUTS.map((_, j) => sim.markoutBp(k, j)) }; }),
      fv: (() => { const c = simFv.modes.cit; return { pnl: c.pnl, today: null as number | null, mk: MARKOUTS.map((_, j) => simFv.markoutBp("cit", j)), int: c.cit!.orders ? c.cit!.internal / c.cit!.orders : null, hist: c.hist.slice() }; })() };
  });

  // Order-book ladder: as many levels as fit, our quotes tagged (CITADEL fills off-exchange, so it has no quote here).
  // A stale REALISTIC quote that's no longer in the book (the price ran through it) still gets its own row.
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
      if (near(px, side === "ask" ? view.b!.ask : view.b!.bid)) t.push(["F", "var(--fan)"]);
      const r = side === "ask" ? rq.ask : rq.bid;
      if (r != null && near(px, r)) t.push(["R", "var(--real)"]);
      return t;
    };
    return { asks: asks.reverse().map(l => ({ ...l, w: l.sz / mx * 100, tags: tags(l.px, "ask") })), bids: bids.map(l => ({ ...l, w: l.sz / mx * 100, tags: tags(l.px, "bid") })), spread: view.b.ask - view.b.bid };
  });

  const money = (x: number) => (x < 0 ? "−" : x > 0 ? "+" : "") + "$" + Math.abs(x).toLocaleString("en-US", { minimumFractionDigits: 2, maximumFractionDigits: 2 });
  const usd = (x: number, d = 1) => x.toLocaleString("en-US", { minimumFractionDigits: d, maximumFractionDigits: d });
  const big = (x: number) => "$" + Math.abs(x).toLocaleString("en-US", { maximumFractionDigits: 0 });
  const bp = (x: number | null, d = 2) => x == null || !isFinite(x) ? "—" : (x > 0 ? "+" : x < 0 ? "−" : "") + Math.abs(x).toFixed(d);
  const pct = (a: number, b: number) => b > 0 ? (a / b * 100).toFixed(1) + "%" : "—";
  const hms = (t: number) => { const d = new Date(t); return d.toLocaleTimeString("en-US", { hour12: false, timeZone: "America/New_York" }) + "." + String(d.getMilliseconds()).padStart(3, "0").slice(0, 1); };
  const tone = (x: number | null) => x == null ? "" : x > 0 ? "up" : x < 0 ? "down" : "";

  type Row = [string, string, string?, string?]; // label, value, tone class, tooltip
  // One column's numbers: from this window's simulator (LIVE SESSION) or the server's totals (ALL TIME).
  type ModeView = { s: any; fps: number; pace: number | null; mk: (number | null)[] };
  function rows(k: ModeKey, x: ModeView): Row[] {
    const s = x.s, capt = s.notional > 0 ? s.spread / s.notional * 1e4 : null;
    const mk: Row[] = MARKOUTS.map((h, j) => [`MKOUT ${h}s bp`, bp(x.mk[j]), tone(x.mk[j]), `Average price move ${h} s after our fills, in basis points of what we traded. Negative = the price moved against us (adverse selection).`]);
    const common: Row[] = [
      ["FILLS", s.fills.toLocaleString()],
      ["FILLS / S", x.fps.toFixed(1)],
      ["NOTIONAL", big(s.notional), "", "Dollar value we traded as the maker."],
      ["SPREAD CAPT bp", bp(capt), tone(capt), "Edge at the moment of each fill vs the mid price, in basis points (1bp = 0.01%)."],
      ...mk,
    ];
    if (k === "cit") {
      const c = s.cit!;
      return [
        ["ORDERS RECV", c.orders.toLocaleString(), "", "Customer orders sent to us by brokers."],
        ["INTERNALIZED", pct(c.internal, c.orders), "", "Share we filled ourselves; the rest went to the exchange."],
        ["ROUTED OUT", c.routed.toLocaleString(), "", "Orders our toxicity model sent to the exchange instead of filling them."],
        ["SHARP CAUGHT", `${c.sharpCaught} / ${c.sharpCaught + c.sharpSlipped}`, "", "Informed orders routed away vs all informed orders (the simulator knows which were informed; the model doesn't)."],
        ...common,
        ["NETTED BTC", c.netted.toFixed(3), "", "Customer buys offset against customer sells: inventory that never had to be hedged."],
        ["HEDGED BTC", c.hedgeVol.toFixed(3)],
        ["PFOF PAID", money(-c.pfof), "down", "Payment for order flow. RETAIL APPS: the app's share of the spread its customer paid (Robinhood: 0.95% of the 0.96%), on each order we fill. Other REF modes: paid to brokers for every order they send."],
        ["PX IMPROVEMENT", money(-c.given), "", "Given back to customers: how much better than the reference best price they got."],
        ["HEDGE COST", money(-c.hedgeCost), "down", "Crossing the spread on the exchange to lay off inventory, plus the taker fee."],
        ["INV MTM", money(c.mtm), tone(c.mtm), "Gain or loss from price moves on the inventory we held."],
        ["LOST TO SHARP", money(c.lostSharp), tone(c.lostSharp), "What informed orders that slipped through cost us."],
        ["WIN RATE 10s", s.resolved ? Math.round(s.wins / s.resolved * 100) + "%" : "—"],
      ];
    }
    return [
      ...common,
      [k === "fan" ? "REBATES" : "FEES", money(s.fees), tone(s.fees)],
      ["PICKED OFF", s.adverse ? money(s.adverse) : "$0.00", s.adverse ? "down" : "", "Fills at a worse price than the mid: our quote was stale when the price ran through it."],
      ["GROSS P&L", money(s.pnl - s.fees), tone(s.pnl - s.fees), "P&L before fees and rebates."],
      ["WIN RATE 30s", s.resolved ? Math.round(s.wins / s.resolved * 100) + "%" : "—"],
    ];
  }

  const cents = (x: number | null | undefined, d = 2, signed = false) => x == null || !isFinite(x) ? "—" : (signed ? (x > 0 ? "+" : x < 0 ? "−" : "") : x < 0 ? "−" : "") + Math.abs(x).toFixed(d);
  const share = (x: number | null | undefined) => x == null ? "—" : (x * 100).toFixed(1) + "%";
  const n0 = (x: number) => Math.round(x).toLocaleString("en-US");
  // The stock wholesaler's Rule 605/606-style figures (all-time sums from the server), each with the published
  // real-world figure beside it where one exists (REAL 605; source in the tooltip).
  type URow = [string, string, string?, string?, string?, string?]; // + real reference value, its source
  function usRows(a: any, refs: Record<string, { v: number; src: string }>): URow[] {
    const r = (k: string, f: (v: number) => string): [string?, string?] => refs?.[k] ? [f(refs[k].v), refs[k].src] : [undefined, undefined];
    const mk: URow[] = (a.markout_bp as (number | null)[]).map((x, j) => [`MKOUT ${[1, 5, 30, 60][j]}s bp`, bp(x), tone(x),
      `Average price move ${[1, 5, 30, 60][j]} s after our fills, in basis points of the fill price (realized half-spread). Negative = adverse selection.`]);
    return [
      ["ORDERS RECV", n0(a.orders), "", "Customer orders brokers' routers sent us: the flow we won from rivals. Every figure here is for this flow."],
      ["INTERNALIZED", share(a.int_pct), "", "Orders we filled ourselves (share of orders received); the rest went to an exchange.", ...r("int_pct", v => "~" + Math.round(v * 100) + "%")],
      ["INT % $", share(a.int_notional_pct), "", "Dollars internalized ÷ dollars received.", ...r("int_notional_pct", v => "~" + Math.round(v * 100) + "%")],
      ["SHARES EXEC", n0(a.shares), "", "Shares we executed as principal."],
      ["SHARE INT %", share(a.int_share_pct), "", "Shares internalized ÷ shares received."],
      ["ROUTED OUT", n0(a.routed), "", "Orders the toxicity model sent to an exchange."],
      ["SHARP CAUGHT", `${n0(a.sharp_caught)} / ${n0(a.sharp_caught + a.sharp_slipped)}`, "", "Informed orders routed away vs all informed orders (the simulator knows which were informed; the model doesn't)."],
      ["PI ¢/SH", cents(a.pi_c_sh, 3), "", "Price improvement per share executed: how much better than the quote customers got.", ...r("pi_c_sh", v => "~" + v.toFixed(2))],
      ["PI $/ORDER", a.pi_per_order == null ? "—" : "$" + a.pi_per_order.toFixed(3), "", "Average price improvement per internalized order."],
      ["PI bp", bp(a.pi_bp, 3), "", "Price improvement as basis points of the dollars traded."],
      ["E/Q", a.eq == null ? "—" : a.eq.toFixed(3), "", "Effective spread ÷ quoted spread (Rule 605). Below 1 = customers paid less than the quoted spread.", ...r("eq", v => "~" + v.toFixed(2))],
      ["EFF ½SPRD bp", bp(a.eff_bp, 3), "", "Effective half-spread: customers' cost vs the mid, bp of dollars traded."],
      ["REALIZED bp", bp(a.realized_bp, 3), tone(a.realized_bp), "Realized half-spread at 60 s: what we kept after the price moved (effective − price impact).", ...r("realized_bp", v => "~" + v.toFixed(2))],
      ["REALIZED ÷ EFF", a.realized_share == null ? "—" : a.realized_share.toFixed(2), "", "Share of the effective spread kept after 60 s.", ...r("realized_share", v => "~" + v.toFixed(2))],
      ["IMPACT bp", bp(a.impact_bp, 3), "", "Price impact: how far the price moved toward the customer within 60 s (adverse selection)."],
      ["PFOF ¢/SH", cents(a.pfof_c_sh, 3), "", "Payment for order flow per share received.", ...r("pfof_c_sh", v => "~" + v.toFixed(2))],
      ["PFOF PAID", money(-a.pfof), "down", "Paid to brokers for every share they send, filled here or not."],
      ["CAPTURE ¢/SH", cents(a.capture_c_sh, 3, true), tone(a.capture_c_sh), "Edge vs the mid at each fill, per share (after price improvement)."],
      ["NET ¢/SH", cents(a.net_c_sh, 3, true), tone(a.net_c_sh), "Net P&L per share executed, after PFOF, fees, hedging and inventory moves."],
      ["HEDGE COST", money(-a.hedge_cost), "down", "Crossing spreads to trim names and hedge beta with SPY, plus 0.3¢/share taker fees; the close-out goes through the closing auction."],
      ["REG FEES", money(-(a.reg_fees ?? 0)), "down", "SEC Section 31 ($20.60 per $1M sold) and FINRA TAF ($0.000166/share sold) on our sales."],
      ["HEDGED SH", n0(a.hedge_vol), "", "Shares traded on exchanges to lay off risk."],
      ["NETTED SH", n0(a.netted), "", "Customer buys offset against customer sells in the same name: risk that never needed a hedge."],
      ["INV MTM", money(a.mtm), tone(a.mtm), "Gain or loss from price moves on the inventory we held."],
      ["LOST TO SHARP", money(a.lost_sharp), tone(a.lost_sharp), "What informed orders that slipped through cost us."],
      ["WIN RATE 30s", share(a.win_rate)],
      ...mk,
      ["ODD LOTS", share(a.odd_lot_pct), "", "Orders under 100 shares (most retail orders today)."],
      ["LIMIT ORDERS", share(a.limit_pct), "", "Marketable limit orders; the rest are market orders."],
    ];
  }
  // Compact money/count: $48.4M, 1.52B.
  const abbr = (x: number | null | undefined, cur = true) => {
    if (x == null || !isFinite(x)) return "—";
    const a = Math.abs(x), [d, u] = a >= 1e9 ? [1e9, "B"] : a >= 1e6 ? [1e6, "M"] : a >= 1e3 ? [1e3, "K"] : [1, ""];
    return (x < 0 ? "−" : "") + (cur ? "$" : "") + (a / d).toFixed(a >= 1e3 ? (a / d >= 100 ? 0 : 1) : cur ? 2 : 0) + u;
  };
  const sgn = (x: number | null | undefined) => x == null || !isFinite(x) ? "—" : (x > 0 ? "+" : "") + abbr(x);
  // k = Citadel's real shares per day ÷ the simulated shares we won per day (brokers' routers send the rest to
  // rivals); every scaled figure is ours × k.
  function scaleView(u: any) {
    const R = u?.real; if (!R?.refs || !R.per_day) return null;
    const ref = R.refs, pd = R.per_day, days = R.days;
    const k = pd.shares_recv ? ref.shares_day.v / pd.shares_recv : null;
    const x = (v: number | null | undefined) => k == null || v == null ? null : v * k;
    const revDay = ref.rev_2025.v / R.trading_days, revDay24 = ref.rev_2024.v / R.trading_days;
    const kTip = k == null ? "No simulated volume yet" : `k = ${abbr(ref.shares_day.v, false)} real shares/day ÷ ${n0(pd.shares_recv)} simulated shares won/day from brokers' routers (${days.sessions} sessions) = ×${abbr(k, false)} · REAL: ${ref.shares_day.src}`;
    const revTip = `${ref.rev_2025.src} ÷ ${R.trading_days} trading days. 2024: ${abbr(revDay24)}/day (${ref.rev_2024.src})`;
    const rows: URow[] = [
      ["SCALE k", k == null ? "—" : "×" + abbr(k, false), "", kTip],
      ["P&L / DAY", sgn(x(pd.pnl)), tone(pd.pnl), "Our average P&L per session × k", "≈" + abbr(revDay), revTip],
      ["P&L / SEC", sgn(x(pd.pnl) == null ? null : x(pd.pnl)! / R.session_s), tone(pd.pnl), "P&L per day ÷ 23,400 s (6.5 h session)", "≈" + abbr(revDay / R.session_s), revTip + ` ÷ ${n0(R.session_s)} s`],
      ["TODAY", sgn(x(u.today.pnl)), tone(u.today.pnl), "Today's P&L × k"],
      ["SHARES INT / DAY", abbr(x(pd.shares), false), "", "Shares we internalize per session × k", "~" + abbr(ref.shares_day.v, false), "Shares executed: " + ref.shares_day.src],
      ["PI / DAY", abbr(x(pd.pi)), "", "Price improvement given per session × k", "≈" + abbr(ref.pi_day.v), ref.pi_day.src],
      ["PFOF / DAY", abbr(x(pd.pfof) == null ? null : -x(pd.pfof)!), "down", "PFOF paid per session × k (Citadel's total PFOF is not public)"],
      ["LOSING DAYS", `${days.losing} / ${days.completed}`, days.losing ? "down" : "", "Completed sessions with a loss / all completed sessions", "VIRTU 1/1,238", ref.virtu_losing.src],
      ["BEST DAY", days.completed ? sgn(x(days.best)) : "—", "up", "Best completed session × k"],
      ["WORST DAY", days.completed ? sgn(x(days.worst)) : "—", tone(days.worst), "Worst completed session × k"],
      ["RETAIL SHARE", "~" + Math.round(ref.retail_share.v * 100) + "%", "", ref.retail_share.src],
    ];
    return { k, rows, day: x(pd.pnl), revDay, revTip };
  }
  let usScaled = $derived(usScale && us ? scaleView(us) : null);

  // FLOW SHARE: brokers' routers split each broker's orders among us and three rivals by execution quality.
  const fpct = (x: number | null | undefined, d = 1) => x == null || !isFinite(x) ? "—" : (x * 100).toFixed(d) + "%";
  // Change in share, percentage points: ▲ gained, ▼ lost.
  const chg = (now: number, was: number | null | undefined) => {
    if (was == null) return { t: "", c: "dim" };
    const d = (now - was) * 100;
    return Math.abs(d) < 0.05 ? { t: "·", c: "dim" } : { t: (d > 0 ? "▲" : "▼") + Math.abs(d).toFixed(1), c: d > 0 ? "up" : "down" };
  };
  const FLOW_TIP = "Each broker's router sends every order to one wholesaler at random, in proportion to these shares (Ernst, Malenko, Spatt & Sun, SEC comment letter S7-32-22, 2023-11-29). Each hour of sim time it re-scores everyone on the trailing window's E/Q and PI ¢/share and moves shares toward the better ones (0.8–2.95% share per point of E/Q, 6–9.7% per rank). Starting shares: Oct 2025 606 reports (Robinhood, Schwab, Webull). PFOF is the same for every wholesaler at a broker, so they compete on price. ▲/▼ = change at the last rebalance, points.";
  const WH_TIP = ["Us: the simulated Citadel desk.",
    "Rival, starting at Virtu's 606 share. Invented policy: PI ×0.95 of the broker's target, mild fair-value noise, routes very large orders.",
    "Rival, starting at Jane Street's 606 share. Invented policy: PI ×1.10, best fair value, strictest toxicity filter (routes the most).",
    "Rival, starting at the combined 606 share of G1, HRT, Two Sigma and others. Invented policy: PI ×0.85, noisy fair value, routes almost nothing."];
  // FLOW SOURCE: real retail prints (delayed SIP) or the synthetic order generator; method and limits in the tooltip.
  function srcTip(s: any): string {
    if (!s) return "Order source: this server has no real-flow block yet";
    const a = s.all ?? {}, p = s.poller, r = s.risk ?? {};
    const pct = (x: number | null | undefined) => x == null ? "—" : Math.round(x * 100) + "%";
    const method = "REAL PRINTS: sub-penny FINRA TRF trades (exchange D, regular/odd-lot only) from Alpaca's delayed SIP feed · signed by the midpoint rule (Barber et al. 2024) when IEX sits at the NBBO, else BJZZ (Boehmer et al. 2021) · x.xx25/x.xx75 half-penny crosses dropped · "
      + `thinned to ${pct(s.real_share)} as our share, brokers A/B/C by the usual mix, then the routers`;
    const limits = "LIMITS: every wholesaler's retail, not Citadel's · sub-penny identification finds only ~35% of retail trades · desk runs 15 min behind live · prints are executions, not orders";
    const risk = `DANGER MODEL (AUC ${r.auc?.toFixed(2) ?? "—"}): a volatility gauge, so it sets risk, never routing · at full risk: PI −${pct(r.pi_cut)}, name limit −${pct(r.lim_cut)}, hedge threshold −${pct(r.hedge_cut)} · now port risk ${pct(r.port)}`;
    const now = `NOW: ${s.why} · ${n0(a.signed ?? 0)} signed (${pct(a.bhjos_pct)} midpoint, ${pct(a.bjzz_pct)} BJZZ) · ${pct(a.outside_pct)} outside the quote · ${n0(a.switches ?? 0)} source switches`
      + (p ? ` · SIP ${p.req_min}/${p.req_cap} req/min${p.remaining != null ? `, key ${p.remaining} left` : ""}, ${p.n429} × 429, ${n0(p.gaps)} gaps skipped` : "");
    const synth = "SYNTHETIC: generated customer orders (lognormal sizes, U-shaped rate, a few sharp accounts that know the next 10 s), toxicity routing on";
    return s.now === "REAL" ? [method, limits, risk, now].join("\n") : [synth, s.cfg === "REAL" ? `FALLBACK: ${s.why} · real prints resume automatically` : "us_flow = \"synthetic\" in mm.toml", limits, now].join("\n");
  }
  // Real-print counts per desk minute [t, candidates, signed, ours]: the last complete minute.
  const ppmLast = (s: any) => { const v = s?.ppm ?? []; return v.length > 1 ? v[v.length - 2] : v[0] ?? null; };
  function spark(pts: number[]): string {
    if (pts.length < 2) return "";
    const lo = Math.min(...pts), hi = Math.max(...pts), r = hi - lo || 1e-9;
    return pts.map((v, i) => `${(i / (pts.length - 1) * 48).toFixed(1)},${(11 - (v - lo) / r * 10).toFixed(1)}`).join(" ");
  }
  function flowTip(f: any, b: any, k: number): string {
    const w = f.wholesalers[k], c = b.card?.[k];
    const d0 = b.day0 ? ` · since midnight ET ${chg(b.share[k], b.day0[k]).t || "·"}` : "";
    return `${w.name} at ${b.name}: ${fpct(b.share[k])} now, ${fpct(b.prev[k])} before the last rebalance, ${fpct(b.start[k])} at the 606 start${d0}` +
      (c?.orders ? ` · scorecard: PI ${cents(c.pi_c_sh, 3)}¢/sh, E/Q ${c.eq?.toFixed(3) ?? "—"}, ${n0(c.orders)} orders` : " · not enough orders to score") +
      (k > 0 ? ` · PI ×${b.pi_adj[k - 1].toFixed(2)}` : "");
  }
  const signedPct = (x: number | null | undefined) => x == null || !isFinite(x) ? "—" : (x > 0 ? "+" : x < 0 ? "−" : "") + Math.abs(x * 100).toFixed(1) + "%";

  const DIFF_US = ["Customer orders are synthetic (real wholesalers receive millions of real retail orders a day)",
    "Quotes are IEX only (~3% of volume), not the full NBBO: the reference spread is capped at max(1¢, 2bp) around IEX's latest print",
    "No options, a large part of real retail wholesaling", "30 names, not ~8,000; real scale is billions of shares a day",
    "Infrastructure: microsecond systems, colocation, custom hardware", "Toxicity and fair-value models are simple hand-set formulas; hedges use rough fixed betas",
    "Large caps quoting ~1¢ only: wholesalers earn far more in wider small caps (SEC 34-96495 Table 7: realized 2.00bp non-S&P vs 0.42bp S&P 500)",
    "No non-marketable limit, fractional, extended-hours or options orders; hedges cross the spread instead of working passively",
    "REAL revenue covers all of Citadel Securities (options, rates, FX, institutional), not just US equity wholesaling",
    "Best execution, capital and inventory financing aren't modelled; SEC Section 31 and FINRA TAF fees are",
    "Three rivals instead of six-plus real wholesalers; their policies are invented (only their starting shares come from 606 reports) and they carry no inventory or P&L beyond a 10 s markout",
    "Routers rebalance hourly on a ~1-session window; real brokers re-allocate about monthly on ~30 days, per stock and size bucket, and also weigh speed and fill rates"];

  // P&L line on a canvas: green above zero, red below.
  function chart(cv: HTMLCanvasElement, arg: { hist: { t: number; v: number }[]; v: number; hist2?: { t: number; v: number }[] | null }) {
    const draw = (a: typeof arg) => {
      const d = devicePixelRatio || 1, W = cv.clientWidth, H = cv.clientHeight;
      if (!W || !H) return;
      if (cv.width !== W * d || cv.height !== H * d) { cv.width = W * d; cv.height = H * d; }
      const g = cv.getContext("2d")!; g.setTransform(d, 0, 0, d, 0, 0); g.clearRect(0, 0, W, H);
      const h = a.hist.map(p => p.v); if (h.length < 2) return;
      const h2 = a.hist2 && a.hist2.length > 1 ? a.hist2 : null;
      let lo = Math.min(0, ...h, ...(h2 ? h2.map(p => p.v) : [])), hi = Math.max(0, ...h, ...(h2 ? h2.map(p => p.v) : [])); const pad = (hi - lo) * .1 || 1; lo -= pad; hi += pad;
      // With a second series both are placed by time; alone, by index (as before).
      const t0 = h2 ? Math.min(a.hist[0].t, h2[0].t) : 0, t1 = h2 ? Math.max(a.hist[a.hist.length - 1].t, h2[h2.length - 1].t) : 1;
      const xt = (t: number) => t1 > t0 ? (t - t0) / (t1 - t0) * W : W;
      const x = (i: number) => h2 ? xt(a.hist[i].t) : i / (h.length - 1) * W, y = (val: number) => (hi - val) / (hi - lo) * H;
      g.strokeStyle = "#262626"; g.lineWidth = 1; g.beginPath(); g.moveTo(0, y(0)); g.lineTo(W, y(0)); g.stroke();
      const last = h[h.length - 1];
      g.beginPath(); h.forEach((val, i) => i ? g.lineTo(x(i), y(val)) : g.moveTo(x(i), y(val)));
      g.strokeStyle = last >= 0 ? "#1dc46e" : "#ff4646"; g.lineWidth = 1.5; g.stroke();
      g.lineTo(x(h.length - 1), y(0)); g.lineTo(x(0), y(0)); g.closePath(); g.fillStyle = last >= 0 ? "rgba(29,196,110,.10)" : "rgba(255,70,70,.10)"; g.fill();
      if (h2) { g.beginPath(); h2.forEach((p, i) => i ? g.lineTo(xt(p.t), y(p.v)) : g.moveTo(xt(p.t), y(p.v))); g.setLineDash([4, 3]); g.strokeStyle = "#d8d8d8"; g.lineWidth = 1.2; g.stroke(); g.setLineDash([]); }
    };
    draw(arg);
    const ro = new ResizeObserver(() => draw(arg)); ro.observe(cv);
    return { update(a: typeof arg) { arg = a; draw(a); }, destroy() { ro.disconnect(); } };
  }

  const LAT_TIP = "Reaction time: how long it takes to see a price change and update our offers. 40 ms ≈ us (a server in Virginia talking to Kraken over the internet); µs ≈ firms with computers inside the exchange. Slower = our old offers get traded against at stale prices (picked off). Affects REALISTIC fully, CITADEL mildly (staler fair value, hedge slippage).";
  const DIFF = ["Crypto on one exchange, vs US stocks and options across 60+ venues", "Customer orders are synthetic (real wholesalers receive millions of real retail orders a day)",
    "Scale: real wholesalers trade billions of shares a day; tiny edges add up", "Infrastructure: microsecond systems, colocation, custom hardware, microwave links",
    "Regulation: best-execution rules, order-handling and execution-quality disclosures, capital requirements", "The toxicity and fair-value models here are simple hand-set formulas, not trained models"];
</script>

<div class="mm-head">
  <div class="name">TRADING LAB</div>
  <div class="modes"><b data-mode="stocks">STOCKS</b><b data-mode="crypto">CRYPTO</b><b data-mode="mm">MARKET MAKING</b></div>
  <div class="mm-span" title="Which desk: the crypto book (Kraken BTC-USD) or the simulated US-stock wholesaler (IEX quotes)">
    <button class:on={desk === "crypto"} onclick={() => pickDesk("crypto")}>CRYPTO · BTC-USD</button><button class:on={desk === "us"} onclick={() => pickDesk("us")}>US STOCKS</button><button class:on={desk === "opt"} onclick={() => pickDesk("opt")}>OPTIONS</button></div>
  {#if desk === "opt"}
    <div class="mm-rng" title="P&L chart range"><span>RANGE</span>{#each RANGES as r}<button class:on={range === r} onclick={() => (range = r)}>{r}</button>{/each}</div>
    <div title="When the options desk started keeping history"><span>SINCE</span><b>{opt?.since ? `${et(new Date(opt.since)).date.slice(5)} ${et(new Date(opt.since)).hm}` : "—"}</b></div>
    <div title="US market session (polls only while open)"><span>MKT</span><b class={opt?.live?.market_open ? "up" : "dim"}>{opt ? (opt.live.market_open ? "OPEN" : "CLOSED") : "—"}</b></div>
    <div title="Alpaca's indicative options feed: a free derivative of OPRA, not the real NBBO; trades 15 minutes delayed (docs.alpaca.markets/docs/historical-option-data)"><b class="mm-ind">INDICATIVE</b></div>
    <div title="Average of each underlying's median quote age (now − latestQuote.t) at its last poll"><span>QUOTE AGE</span><b class={(opt?.live?.quote_age_s ?? 0) > 60 ? "down" : ""}>{age(opt?.live?.quote_age_s)}</b></div>
    <div title="This module's Alpaca requests in the last minute ÷ its cap (the key is shared with the live stock bot, 200/min in all). {opt?.live?.n429 ?? 0} rate-limit replies so far.{opt?.live?.backoff_s > 0 ? ` Paused ${Math.round(opt.live.backoff_s)} s.` : ''}"><span>REQ/MIN</span><b class={opt?.live?.status === "backoff" || opt?.live?.status === "auth" ? "down" : ""}>{opt ? `${opt.live.req_min}/${opt.live.req_cap}` : "—"}</b></div>
    <div class="mm-span" title="OUR SIZE: the simulated desk as it runs. REAL SCALE: our results × k, k = Citadel's estimated retail marketable contracts per day ÷ ours.">
      <button class:on={!optScale} onclick={() => (optScale = false)}>OUR SIZE</button><button class:on={optScale} onclick={() => (optScale = true)}>REAL SCALE</button></div>
    <div title="Everything on this screen is simulated: no orders are placed."><b class="mm-sim">SIM</b><span>OPTIONS WHOLESALER</span></div>
  {:else if desk === "us"}
    <div class="mm-rng" title="P&L chart range"><span>RANGE</span>{#each RANGES as r}<button class:on={range === r} onclick={() => (range = r)}>{r}</button>{/each}</div>
    <div title="When the stock wholesaler started keeping history"><span>SINCE</span><b>{us?.since ? `${et(new Date(us.since)).date.slice(5)} ${et(new Date(us.since)).hm}` : "—"}</b></div>
    <div title="US market session"><span>MKT</span><b class={us?.live?.market_open ? "up" : "dim"}>{us ? (us.live.market_open ? "OPEN" : "CLOSED") : "—"}</b></div>
    <div title="The stock bot's IEX websocket (trades and quotes for 30 names)"><span>FEED</span><b class={us?.live?.stream_live ? "up" : "dim"}>{us?.live?.stream_live ? "IEX ●" : "OFF"}</b></div>
    <div title="How far the desk's clock runs behind live: ~905 s on real prints (the SIP feed's 15-minute delay, plus the 10 s poll), 12 s on synthetic flow (so informed orders can be generated). Decisions never see ahead."><span>LAG</span><b>T−{us?.live?.lag_s ?? 12}s</b></div>
    <div title={srcTip(us?.source)}><span>FLOW SOURCE</span><b class={us?.source?.now === "REAL" ? "mm-real" : us?.source?.cfg === "REAL" ? "mm-fallback" : "mm-ind"}>{us?.source ? (us.source.now === "REAL" ? "REAL PRINTS · 15m DELAY" : "SYNTHETIC") : "—"}</b></div>
    <div class="mm-span" title="OUR SIZE: the simulated desk as it runs. REAL SCALE: our results × k, where k = Citadel's real shares per day ÷ our simulated shares per day; Citadel's published figures beside them.">
      <button class:on={!usScale} onclick={() => (usScale = false)}>OUR SIZE</button><button class:on={usScale} onclick={() => (usScale = true)}>REAL SCALE</button></div>
    <div title="Everything on this screen is simulated: no orders are placed."><b class="mm-sim">SIM</b><span>US WHOLESALER</span></div>
  {:else}
  <div><span>BTC-USD</span><b>KRAKEN</b></div>
  <div class="mm-span" title={simApi === "ok" ? "LIVE SESSION: this window's own run (resets on reload). ALL TIME: the same simulators running 24/7 on the server with fixed settings." : "ALL TIME needs the server simulators (not deployed yet)."}>
    <button class:on={span === "session"} onclick={() => pickSpan("session")}>LIVE SESSION</button><button class:on={span === "all"} disabled={simApi !== "ok"} onclick={() => pickSpan("all")}>ALL TIME</button></div>
  {#if span === "all" && allModes}
    <div class="mm-rng" title="P&L chart range"><span>RANGE</span>{#each RANGES as r}<button class:on={range === r} onclick={() => (range = r)}>{r}</button>{/each}</div>
    <div title="When the server simulators started keeping history"><span>SINCE</span><b>{histSince ? `${et(histSince).date.slice(5)} ${et(histSince).hm}` : "—"}</b></div>
    <div class="mm-span" title="OUR SIZE: the simulated books as they run. REAL SCALE: CITADEL's results × k, where k = Citadel's estimated retail crypto dollars per day ÷ ours. Crypto is a small business next to its stocks.">
      <button class:on={!cScale} onclick={() => (cScale = false)}>OUR SIZE</button><button class:on={cScale} onclick={() => (cScale = true)}>REAL SCALE</button></div>
    <div title="Coinbase ticker on the server, CITADEL's lead signal"><span>2ND VENUE</span><b class={$sumStore.data?.venue?.live ? "up" : "dim"}>{$sumStore.data?.venue?.live ? "CB ●" : "OFF"}</b></div>
  {/if}
  <div title="Everything on this screen is simulated: no orders are placed."><b class="mm-sim">SIM</b><span>{source === "live" ? "LIVE BOOK" : source === "demo" ? "DEMO FEED" : "CONNECTING"}</span></div>
  {#if span === "session"}
  <div class="mm-lat" title={LAT_TIP}><span>LATENCY</span>
    <input type="range" min="0" max="5" step="0.01" bind:value={latX} oninput={applySpeed}><b class="val">{latText(lat)}</b><span>{whoAt(lat).replace("≈ ", "")}</span></div>
  <div title="REALISTIC's maker fee per fill. AUTO assumes the fee tier improves with speed, since fast firms trade huge volume."><span>FEE</span>
    <select bind:value={feeSel} onchange={changeFee}>{#each FEES as [k, label]}<option value={k}>{label}</option>{/each}</select><b>{makerBp}bp</b></div>
  <div title="How CITADEL's customers are priced. RETAIL APPS (sourced): the customer pays the app's spread (Robinhood 0.96%, Cash App 0–1%), the app keeps most of it as payment, we keep 1–2bp of the venue mid. STOCK-LIKE (old): Kraken's $0.10 spread widened to a US stock's ~3bp. VENUE BEST: Kraken's real best bid/ask (so tight a wholesaler earns almost nothing)."><span>REF</span>
    <select bind:value={refSel} onchange={changeRef}>{#each REFS as [k, label]}<option value={k}>{label}</option>{/each}</select></div>
  <div title="Coinbase's live ticker, used by CITADEL as a lead signal for fair value (fast firms watch other venues). Only with the live Kraken book."><span>2ND VENUE</span><b class={venue === "live" ? "up" : "dim"}>{venue === "live" ? "CB ●" : venue === "connecting" ? "CB …" : "OFF"}</b></div>
  <div><button class="reset" onclick={reset}>RESET</button></div>
  {/if}
  {/if}
  <div class="grow"></div>
  {#if desk === "opt"}
    <div title="Last options poll (now: {et($now).hms} ET)"><span>POLL</span><b>{opt?.live?.last_poll ? et(new Date(opt.live.last_poll)).hms : "—"}</b></div>
  {:else if desk === "us"}
    <div title="The desk's simulated clock (now: {et($now).hms} ET)"><span>DESK</span><b>{us?.live?.clock ? et(new Date(us.live.clock)).hms : "—"}</b></div>
  {:else}
    <div title="Time of the latest book update (now: {et($now).hms} ET)"><span>BOOK</span><b>{view.t ? et(new Date(view.t)).hms : "—"}</b></div>
  {/if}
</div>
{#if desk === "opt"}
  {#if !opt}
    <div class="mm-banner"><b>OPTIONS WHOLESALER NOT DEPLOYED YET</b> this release has no options desk · switch to CRYPTO · BTC-USD</div>
  {:else if opt.live.status === "auth"}
    <div class="mm-banner"><b>MARKET DATA REFUSED</b> options snapshots not authorised · retrying hourly</div>
  {:else if opt.live.status === "backoff"}
    <div class="mm-banner"><b>RATE LIMITED</b> shared key busy · options polls paused {Math.round(opt.live.backoff_s)} s · trading unaffected</div>
  {:else if !opt.live.market_open}
    <div class="mm-banner"><b>MARKET CLOSED</b> positions carry at theo · expiries settled · resumes at the open</div>
  {/if}
{:else if desk === "us"}
  {#if !us}
    <div class="mm-banner"><b>US WHOLESALER NOT DEPLOYED YET</b> this release has no stock wholesaler · switch to CRYPTO · BTC-USD</div>
  {:else if !us.live.market_open}
    <div class="mm-banner"><b>MARKET CLOSED</b> desk flat · resumes at the open · all-time history below</div>
  {:else if !us.live.stream_live}
    <div class="mm-banner"><b>FEED DOWN</b> IEX stream quiet · desk paused</div>
  {:else if us.source?.cfg === "REAL" && us.source?.now !== "REAL"}
    <div class="mm-banner" title={srcTip(us.source)}><b>SYNTHETIC FALLBACK</b> {us.source.why} · real prints resume automatically</div>
  {/if}
{:else if source === "demo"}
  <div class="mm-banner" title={feedErr}><b>DEMO FEED</b> live book not deployed · synthetic prices · switches to Kraken automatically</div>
{:else if source === "live" && stale}
  <div class="mm-banner"><b>BOOK STALE</b> no update in the last few seconds · simulators paused</div>
{/if}

{#if desk === "opt"}
<div class="mm-main mm-us mm-opt">
  <section class="mm-p">
    <h2 class="mm-h2" title="Per underlying, all time. Δ/vega/gamma are the live book's.">UNDERLYINGS<span class="r">NEAREST 2 EXPIRIES · ±10 STRIKES</span></h2>
    <div class="mm-und">
      <div class="hd"><span>UND</span><span>SPOT</span><span title="Contracts traded, all time">CTS</span><span title="Edge vs theo per contract">EDGE/CT</span><span title="Net P&L per contract">NET/CT</span><span>P&L</span><span title="ATM implied vol of the nearest expiry (our smile)">ATM IV</span><span title="Median quote age at the last poll">AGE</span></div>
      {#each opt?.unders ?? [] as x (x.u)}
        <div title="{x.n} contracts tracked · expiries {(x.exps || []).join(', ') || '—'} · {n0(x.orders)} orders · open {n0(x.open)} contracts"><span class="hi">{x.u}</span><span>{x.spot ? usd(x.spot, 2) : "—"}</span><span>{n0(x.contracts)}</span>
          <span>{pc(x.edge_pc)}</span><span class={tone(x.net_pc)}>{pc(x.net_pc, true)}</span><span class={tone(x.pnl)}>{usd0(x.pnl)}</span><span>{x.atm_iv == null ? "—" : (x.atm_iv * 100).toFixed(1) + "%"}</span><span class={(x.quote_age_s ?? 0) > 60 ? "down" : "dim"}>{age(x.quote_age_s)}</span></div>
      {:else}
        <div><span class="dim">no polls yet</span></div>
      {/each}
    </div>
    <h2 class="mm-h2" title="Net greeks per underlying against the desk's limits (vega $250k per vol point, gamma $2M per 1% move; both assumptions). Δ is hedged with the stock once past 100 shares.">RISK<span class="r">Δ $ · VEGA $/PT · GAMMA $/1%</span></h2>
    <div class="mm-risk">
      {#each opt?.unders ?? [] as x (x.u)}
        <div title="{x.u}: Δ {n0(x.delta_sh)} sh ({usd0(x.delta_usd)}) · vega {usd0(x.vega)}/pt ({Math.round(x.vega_util * 100)}% of limit) · gamma {usd0(x.gamma)}/1% ({Math.round(x.gamma_util * 100)}%)">
          <span class="hi">{x.u}</span><span>{usd0(x.delta_usd)}</span><span>{usd0(x.vega)}</span><span class="g"><b style="width:{Math.min(1, x.vega_util) * 100}%;background:{x.vega_util > .8 ? 'var(--down)' : x.vega_util > .5 ? 'var(--label)' : 'var(--cit)'}"></b></span>
          <span>{usd0(x.gamma)}</span><span class="g"><b style="width:{Math.min(1, x.gamma_util) * 100}%;background:{x.gamma_util > .8 ? 'var(--down)' : x.gamma_util > .5 ? 'var(--label)' : 'var(--cit)'}"></b></span></div>
      {/each}
      {#if opt}<div class="tot" title="All underlyings"><span>ALL</span><span>{usd0(opt.risk.delta_usd)}</span><span>{usd0(opt.risk.vega)}</span><span></span><span>{usd0(opt.risk.gamma)}</span><span></span></div>{/if}
    </div>
  </section>
  {#if opt}{@const a = opt.all}{@const L = opt.live}{@const R = opt.real}{@const mx = Math.max(1e-9, ...ATTR.map(([, f]) => Math.abs(f(a.ledger))))}
  {@const rt = a.routes}{@const tot = Math.max(1, ROUTES.reduce((s, [k]) => s + (rt[k] ?? 0), 0))}
  <section class="mm-mode">
    <h2 class="mm-h2" title="A retail options wholesaler: brokers send marketable option orders and get paid PFOF; options can't be internalized, so we stop each order in an exchange price-improvement auction (or trade it on the lit book), keep the edge vs our smile theo, and delta-hedge with the stock. Quotes are real (indicative); customer orders are simulated."><i style="background:var(--cit)"></i>CITADEL · OPTIONS<span class="r">SPY QQQ AAPL NVDA TSLA · AUCTION / LIT</span></h2>
    {#if optScale && R}
    <div class="mm-pnl"><b class={(R.pnl_day ?? 0) >= 0 ? "up" : "down"} title="Our average P&L per session × k">{R.pnl_day == null ? "—" : sgn(R.pnl_day)}</b><span>P&L / DAY · REAL SCALE</span>
      <span class="pace" title="k = {abbr(R.real_contracts_day, false)} contracts/day ÷ {opt.contracts_day == null ? '—' : n0(opt.contracts_day)} ours · {R.src}"><span>k</span> <b>{R.k == null ? "—" : "×" + abbr(R.k, false)}</b> · {abbr(R.real_contracts_day, false)} CTS/DAY</span></div>
    {:else}
    <div class="mm-pnl"><b class={a.pnl >= 0 ? "up" : "down"}>{money(a.pnl)}</b><span>ALL-TIME P&L</span>
      <span class="pace" title="This session (or the last one) and today since midnight ET"><span>SESSION</span> <b class={tone(L.session_pnl)}>{money(L.session_pnl)}</b> · <span>TODAY</span> <b class={tone(opt.today.pnl)}>{money(opt.today.pnl)}</b></span></div>
    {/if}
    <div class="mm-chart"><canvas use:chart={{ hist: optHist, v: $sumStore.at }}></canvas></div>
    <div class="mm-stats">
      <div title="Contracts we traded per session (all time ÷ sessions)"><span>CONTRACTS / DAY</span><b>{opt.contracts_day == null ? "—" : n0(opt.contracts_day)}</b></div>
      <div title="Contracts traded, all time (auction fills count our allocation)"><span>CONTRACTS</span><b>{n0(a.contracts)}</b></div>
      <div title="Customer orders received"><span>ORDERS</span><b>{n0(a.orders)}</b></div>
      <div title="Today: contracts traded since midnight ET"><span>TODAY CTS</span><b>{n0(opt.today.contracts)}</b></div>
      <div title="Edge captured vs theo, per contract"><span>EDGE / CT</span><b class={tone(a.edge_pc)}>{pc(a.edge_pc, true)}</b></div>
      <div title="Payment for order flow per contract traded (auctions pay on the whole order)"><span>PFOF / CT</span><b class="down">{pc(a.pfof_pc)}</b></div>
      <div title="Exchange, OCC, TAF and Section 31 fees per contract"><span>FEES / CT</span><b class="down">{pc(a.fees_pc)}</b></div>
      <div title="Stock hedging cost per contract"><span>HEDGE / CT</span><b class="down">{pc(a.hedge_pc)}</b></div>
      <div title="Inventory P&L per contract: Δ, gamma, theta, vega and residual"><span>INV / CT</span><b class={tone(a.inv_pc)}>{pc(a.inv_pc, true)}</b></div>
      <div title="Net P&L per contract = edge − PFOF − fees − hedge + inventory"><span>NET / CT</span><b class={tone(a.net_pc)}>{pc(a.net_pc, true)}</b></div>
      <div title="Share of our auctions where an outside responder improved on our stop and we kept 50% (Phlx PIXL: 11–23%, SEC 34-105854)"><span>AUCT IMPROVED</span><b>{a.improved_share == null ? "—" : (a.improved_share * 100).toFixed(1) + "%"}</b></div>
      <div title="Average P&L per session since history began"><span>P&L / DAY</span><b class={tone(opt.pace_day)}>{opt.pace_day == null ? "—" : money(opt.pace_day)}</b></div>
    </div>
    <h2 class="mm-h2" title="Where the all-time P&L comes from; the parts sum exactly to the total">ATTRIBUTION<span class="r">ALL TIME</span></h2>
    <div class="mm-attr">
      {#each ATTR as [label, f, tip]}{@const val = f(a.ledger)}
        <div title={tip}><span>{label}</span><span class="bar"><b class={val >= 0 ? "pos" : "neg"} style="width:{Math.abs(val) / mx * 50}%"></b></span><b class={tone(val)}>{money(val)}</b></div>
      {/each}
    </div>
  </section>
  <section class="mm-mode">
    <h2 class="mm-h2" title={ROUTE_TIP}>ROUTING<span class="r">ORDERS · ALL TIME</span></h2>
    <div class="mm-route" title={ROUTE_TIP}>{#each ROUTES as [k, label, c]}{#if rt[k] > 0}<b style="width:{rt[k] / tot * 100}%;background:{c}" title="{label}: {n0(rt[k])} orders ({(rt[k] / tot * 100).toFixed(1)}%)"></b>{/if}{/each}</div>
    <div class="mm-rleg">{#each ROUTES as [k, label, c]}<span title="{n0(rt[k] ?? 0)} orders"><i style="background:{c}"></i>{label} {((rt[k] ?? 0) / tot * 100).toFixed(1)}%</span>{/each}</div>
    <h2 class="mm-h2" title="Rate budget and data health: the Alpaca key is shared with the live stock bot (200 req/min in all); this module keeps ≥ 4 s between its requests and pauses on 429.">DATA<span class="r">INDICATIVE FEED</span></h2>
    <div class="mm-stats">
      <div title="Requests in the last minute ÷ this module's cap"><span>REQ / MIN</span><b>{L.req_min} / {L.req_cap}</b></div>
      <div title="All requests since start"><span>REQUESTS</span><b>{n0(L.requests)}</b></div>
      <div title="Rate-limit replies (429) since start"><span>429s</span><b class={L.n429 ? "down" : ""}>{n0(L.n429)}</b></div>
      <div title={L.last_error ?? "no errors"}><span>ERRORS</span><b class={L.errors ? "down" : ""}>{n0(L.errors)}</b></div>
      <div title="Underlyings are polled every {L.poll_s} s"><span>STATUS</span><b class={L.status === "ok" ? "up" : L.status === "idle" ? "dim" : "down"}>{(L.status || "—").toUpperCase()}</b></div>
      <div title="Approximate memory held by the options book"><span>MEM</span><b>{L.mem_kb.toFixed(0)} KB</b></div>
    </div>
    <h2 class="mm-h2">BLOTTER<span class="r">NEWEST FIRST · OUR SIDE</span></h2>
    <div class="mm-blot mm-oblot">
      <div class="hd"><span>TIME</span><span>CONTRACT</span><span>SIDE</span><span>QTY</span><span>PX</span><span title="Edge vs theo, $ per contract">EDGE</span><span>ROUTE</span></div>
      {#each opt.fills ?? [] as f}
        <div title="theo {f.theo.toFixed(3)}{f.improved ? ' · improved by a responder, we kept 50%' : ''}"><span class="dim">{hms(f.t)}</span><span class="hi">{f.sym}</span><span class={f.side === "BUY" ? "up" : "down"}>{f.side}</span>
          <span>{f.qty % 1 ? f.qty.toFixed(2) : f.qty}</span><span>{f.px.toFixed(2)}</span><span class={tone((f.side === "BUY" ? f.theo - f.px : f.px - f.theo))}>{((f.side === "BUY" ? f.theo - f.px : f.px - f.theo) * 100).toFixed(1)}</span>
          <span style="color:{f.route === 'auction' ? 'var(--cit)' : 'var(--label)'}">{f.route.toUpperCase()}{f.improved ? "½" : ""}</span></div>
      {/each}
    </div>
  </section>
  {:else}
  <section class="mm-mode"><div class="mm-pnl"><span>waiting for the server options desk…</span></div></section>
  <section class="mm-mode"></section>
  {/if}
</div>
{:else if desk === "us"}
<div class="mm-main mm-us">
  <section class="mm-p">
    <h2 class="mm-h2" title="All-time per name, most shares first">BY SYMBOL<span class="r">ALL TIME · {us?.symbols?.length ?? 0} NAMES</span></h2>
    <div class="mm-sym">
      <div class="hd"><span>SYM</span><span title="Shares executed">SHARES</span><span title="Orders internalized ÷ received">INT%</span><span title="Price improvement, cents per share">PI ¢/SH</span>
        <span title="Effective ÷ quoted spread">E/Q</span><span title="Net P&L per share, cents (excludes the portfolio's SPY hedge)">NET ¢/SH</span><span>P&L</span><span title="Live inventory, shares">INV</span></div>
      {#each us?.symbols ?? [] as r (r.sym)}
        <div><span class="hi">{r.sym}</span><span>{n0(r.shares)}</span><span>{share(r.int_pct)}</span><span>{cents(r.pi_c_sh, 3)}</span><span>{r.eq == null ? "—" : r.eq.toFixed(2)}</span>
          <span class={tone(r.net_c_sh)}>{cents(r.net_c_sh, 2, true)}</span><span class={tone(r.pnl)}>{money(r.pnl)}</span><span title={r.inv ? big(r.inv_usd) : ""}>{r.inv ? (r.inv > 0 ? "+" : "−") + n0(Math.abs(r.inv)) : "0"}</span></div>
      {:else}
        <div><span class="dim">no customer orders yet</span></div>
      {/each}
    </div>
  </section>
  {#if us}{@const a = us.all}{@const L = us.live}
  <section class="mm-mode">
    <h2 class="mm-h2" title="A retail wholesaler on US stocks: pay brokers for their customers' orders, fill them at the quote or better in $0.0001 steps, route the sharp ones to an exchange, net buyers against sellers, hedge the rest with SPY, go home flat. Quotes are real (IEX); customer orders are real retail prints from the delayed SIP feed, or simulated (see FLOW SOURCE). No orders are placed."><i style="background:var(--cit)"></i>CITADEL<span class="r">WHOLESALER · US EQUITIES · IEX</span></h2>
    {#if usScaled}
    <div class="mm-pnl"><b class={(usScaled.day ?? 0) >= 0 ? "up" : "down"} title="Our average P&L per session × k">{sgn(usScaled.day)}</b><span>P&L / DAY · REAL SCALE</span>
      <span class="pace" title={usScaled.revTip}><span>REAL</span> <b>≈{abbr(usScaled.revDay)}</b>/DAY · ALL BUSINESSES</span></div>
    {:else}
    <div class="mm-pnl"><b class={a.pnl >= 0 ? "up" : "down"}>{money(a.pnl)}</b><span>ALL-TIME P&L</span>
      <span class="pace" title="Today (since midnight ET) and the average P&L per day since history began"><span>TODAY</span> <b class={tone(us.today.pnl)}>{money(us.today.pnl)}</b> · {us.pace_day != null ? money(us.pace_day) : "—"}/DAY</span></div>
    {/if}
    <div class="mm-chart"><canvas use:chart={{ hist: usHist, v: $sumStore.at }}></canvas></div>
    {#if usScaled}
    <div class="mm-stats mm-scale">
      {#each usScaled.rows as [label, val, cls, tip, ref, refTip]}<div title={tip || ""}><span>{label}</span><b class={cls || ""}>{val}{#if ref}<i class="mm-ref" title={refTip}>&nbsp;· REAL {ref}</i>{/if}</b></div>{/each}
    </div>
    {/if}
    <div class="mm-stats">
      {#each usRows(a, us.real?.refs) as [label, val, cls, tip, ref, refTip]}<div title={tip || ""}><span>{label}</span><b class={cls || ""}>{val}{#if ref}<i class="mm-ref" title={refTip}>&nbsp;· REAL {ref}</i>{/if}</b></div>{/each}
    </div>
    <div class="mm-inv">
      <div class="l"><span>GROSS INV</span><b class="hi">{big(L.inv_usd)}</b><span title="Beta-weighted dollar delta, in SPY-equivalent dollars">β-Δ</span><b>{(L.beta_delta < 0 ? "−" : "") + big(L.beta_delta)}</b>
        <span title="SPY shares held as the portfolio hedge">SPY HEDGE</span><b>{(L.hedge_spy > 0 ? "+" : L.hedge_spy < 0 ? "−" : "") + n0(Math.abs(L.hedge_spy))}</b><span title="|β-Δ| ÷ {big(L.port_limit)}">PORT {Math.round(L.port_util * 100)}%</span></div>
      <div class="g"><b style="width:{L.port_util * 100}%;background:{L.port_util > .8 ? 'var(--down)' : L.port_util > .5 ? 'var(--label)' : 'var(--cit)'}"></b></div>
      {#if us.source}{@const pm = ppmLast(us.source)}
      <div class="l mm-ppm" style="margin-top:4px" title="Real retail prints per desk minute (last complete minute): candidates received · signed · orders that reached us after thinning and routing. Line: signed prints, last {us.source.ppm?.length ?? 0} min."><span>PRINTS / MIN</span><b>{pm ? n0(pm[1]) : "—"}</b><span>SIGNED</span><b>{pm ? n0(pm[2]) : "—"}</b><span>TO US</span><b>{pm ? n0(pm[3]) : "—"}</b>
        <span class="sp">{#if us.source.ppm?.length > 2}<svg viewBox="0 0 48 12" preserveAspectRatio="none"><polyline points={spark(us.source.ppm.slice(0, -1).map((r: number[]) => r[2]))} /></svg>{/if}</span></div>
      {/if}
      <div class="l" style="margin-top:4px"><span>ORDERS / S</span><b>{L.orders_per_s.toFixed(1)}</b><span>SESSION</span><b class={tone(L.session_pnl)}>{money(L.session_pnl)}</b><span title="Largest single-name position ÷ {big(L.sym_limit)}">NAME {Math.round(L.name_util * 100)}%</span></div>
      <div class="g"><b style="width:{L.name_util * 100}%;background:{L.name_util > .8 ? 'var(--down)' : L.name_util > .5 ? 'var(--label)' : 'var(--cit)'}"></b></div>
    </div>
  </section>
  <section class="mm-mode">
    <h2 class="mm-h2 dimh" title="FANTASY and REALISTIC quote on an exchange's order book; they run on the crypto desk">FANTASY · REALISTIC<span class="r">CRYPTO DESK ONLY</span></h2>
    <h2 class="mm-h2">BROKERS<span class="r">PFOF · PI TARGET · INT% · E/Q · IMPACT</span></h2>
    <div class="mm-brk">{#each us.brokers as b, i}{@const s = a.by_broker?.[i]}<div>
      <span>{b.name}</span><span title={b.pfof_spread ? "Payment for order flow: a fixed share of the NBBO spread (like Robinhood 12.35%, Webull 13%, 606 Q4 2025)" : "Payment for order flow per share (like Schwab $0.001, 606 Q4 2025)"}>{b.pfof_spread ? (b.pfof_spread * 100).toFixed(2) + "% SPRD" : (b.pfof * 100).toFixed(2) + "¢/SH"}</span>
      <span title="Price improvement target, share of the quoted spread">{Math.round(b.pi_frac * 100)}% PI</span>
      <span title="Orders internalized ÷ received">{share(s?.int_pct)}</span><span title="Effective ÷ quoted spread for this broker's orders">{s?.eq == null ? "—" : s.eq.toFixed(2)}</span>
      <span title="60 s price impact of this broker's orders, bp: how toxic its customers are (SEC 34-96495 Table 13: wholesalers give the most toxic broker quintile E/Q 0.88 and internalize 64%, vs 0.43–0.48 and 87–89%)" class={tone(-(s?.impact_bp ?? 0))}>{bp(s?.impact_bp ?? null)}</span></div>{/each}</div>
    {#if us.flow}{@const F = us.flow}
    <h2 class="mm-h2" title={FLOW_TIP}>FLOW SHARE<span class="r" title="Shares we won ÷ shares we'd have got at the 606 starting split · {n0(F.won_sh)} vs {n0(F.base_sh)}">WON <b class={tone(F.won_vs_606)}>{signedPct(F.won_vs_606)}</b> VS 606 · {n0(F.rebalances)} REBAL{F.next_rebalance ? " · NEXT " + et(new Date(F.next_rebalance)).hm : ""}</span></h2>
    <div class="mm-flow">
      <div class="hd"><span>BROKER</span>{#each F.wholesalers as w, k}<span title={WH_TIP[k]} class={k === 0 ? "cit" : ""}>{k === 0 ? "CITADEL" : w.name}</span>{/each}<span title="Our share at this broker, hourly, last 7 days">7D</span></div>
      {#each F.brokers as b, i}<div>
        <span title="{us.brokers[i]?.pfof_spread ? (us.brokers[i].pfof_spread * 100).toFixed(2) + '% of spread' : ((us.brokers[i]?.pfof ?? 0) * 100).toFixed(2) + '¢/sh'} PFOF, the same for every wholesaler">{b.name}</span>
        {#each b.share as x, k}{@const d = chg(x, b.prev[k])}<span title={flowTip(F, b, k)} class={k === 0 ? "cit" : ""}>{fpct(x)} <i class={d.c}>{d.t}</i></span>{/each}
        <span class="sp">{#if F.series?.length > 1}<svg viewBox="0 0 48 12" preserveAspectRatio="none"><polyline points={spark(F.series.map((r: number[]) => r[i + 1]))} /></svg>{/if}</span></div>{/each}
      <div class="tot" title="Weighted by each broker's share of all simulated orders">
        <span>ALL</span>{#each F.wholesalers as w, k}{@const d = chg(w.share, w.prev)}<span class={k === 0 ? "cit" : ""} title="{w.name}: {fpct(w.share)} of all orders · 606 start {fpct(w.start)}{w.day0 != null ? ' · since midnight ET ' + (chg(w.share, w.day0).t || '·') : ''}">{fpct(w.share)} <i class={d.c}>{d.t}</i></span>{/each}<span></span></div>
    </div>
    <h2 class="mm-h2" title="The brokers' scorecard over the trailing window (about one session), all orders each wholesaler received; routed-out orders count at the quote (no PI, E/Q 1). Hover a row for all-time figures.">WHOLESALERS<span class="r">SCORECARD · {F.window}H WINDOW</span></h2>
    <div class="mm-riv">
      <div class="hd"><span>NAME</span><span title="Share of all orders (broker-weighted)">SHARE</span><span title="Price improvement per share, cents (trailing window)">PI ¢/SH</span><span title="Effective ÷ quoted spread, all orders received (trailing window). Lower = better for customers.">E/Q</span><span title="Orders filled in-house ÷ received">INT%</span><span title="10 s markout on in-house fills, ¢/share: the edge kept after adverse selection">MK10</span><span title="PI policy: multiple of each broker's target, at brokers A B C. Rivals adapt: below their 606 start they raise it a notch while the flow still pays; well above it, or losing money, they cut.">PI × A B C</span></div>
      {#each F.wholesalers as w, k}<div title="{WH_TIP[k]} All time: PI {cents(w.all.pi_c_sh, 3)}¢/sh · E/Q {w.all.eq?.toFixed(3) ?? '—'} · INT {share(w.all.int_pct)} · {n0(w.all.orders)} orders">
        <span class={k === 0 ? "cit" : "hi"}>{w.name}</span><span>{fpct(w.share)}</span><span>{cents(w.card.pi_c_sh, 3)}</span><span>{w.card.eq == null ? "—" : w.card.eq.toFixed(3)}</span>
        <span>{share(w.card.int_pct)}</span><span class={tone(w.card.mk10_c_sh)}>{cents(w.card.mk10_c_sh, 2, true)}</span><span>{w.pi_adj.map((x: number) => x.toFixed(2)).join(" ")}</span></div>{/each}
    </div>
    {/if}
    <h2 class="mm-h2">BLOTTER<span class="r">NEWEST FIRST · OUR SIDE</span></h2>
    <div class="mm-blot mm-ublot">
      <div class="hd"><span>TIME</span><span>SYM</span><span>SIDE</span><span>QTY</span><span>PX</span><span title="Price improvement, cents per share">PI ¢</span><span>TAG</span></div>
      {#each us.feed as f}
        <div title={f.broker ? `${f.broker}${f.vs_mid_bp != null ? ` · ${bp(f.vs_mid_bp)}bp vs mid` : ""}` : "exchange hedge"}><span class="dim">{hms(f.t)}</span><span class="hi">{f.sym}</span><span class={f.side === "BUY" ? "up" : "down"}>{f.side}</span>
          <span>{n0(f.qty)}</span><span class="hi">{f.px.toFixed(4)}</span><span>{f.pi == null ? "—" : f.pi.toFixed(2)}</span><span style="color:{TAG_COLOR[f.tag as Tag] ?? 'var(--dim)'}">{f.tag}</span></div>
      {/each}
    </div>
  </section>
  {:else}
  <section class="mm-mode"><div class="mm-pnl"><span>waiting for the server wholesaler…</span></div></section>
  <section class="mm-mode"></section>
  {/if}
</div>
{:else}
<div class="mm-main">
  <section class="mm-p">
    <h2 class="mm-h2">BOOK<span class="r">BTC-USD · 25 LVL</span></h2>
    <div class="mm-ladder" bind:clientHeight={ladderH}>
      {#if ladder}
        {#each ladder.asks as l}
          <div class="mm-row ask" class:stale={l.stale}><span class="tags">{#each l.tags as [k, c]}<i style="background:{c}">{k}</i>{/each}</span><span></span>
            <span class="px">{usd(l.px)}</span><span class="sz r"><b style="width:{l.w}%"></b><span>{l.sz ? l.sz.toFixed(4) : l.stale ? "stale" : ""}</span></span></div>
        {/each}
        <div class="mm-mid">{usd(view.mid ?? 0, 2)} <span>MID · SPRD ${usd(ladder.spread, 2)} · {bp(view.mid ? ladder.spread / view.mid * 1e4 : null, 3)}bp</span></div>
        {#each ladder.bids as l}
          <div class="mm-row bid" class:stale={l.stale}><span class="tags">{#each l.tags as [k, c]}<i style="background:{c}">{k}</i>{/each}</span>
            <span class="sz l"><b style="width:{l.w}%"></b><span>{l.sz ? l.sz.toFixed(4) : l.stale ? "stale" : ""}</span></span><span class="px">{usd(l.px)}</span><span></span></div>
        {/each}
      {:else}
        <div class="mm-row"><span></span><span class="dim">waiting for book…</span></div>
      {/if}
    </div>
    <h2 class="mm-h2">TAPE<span class="r">TAKER SIDE</span></h2>
    <div class="mm-tape">
      {#each view.tape as t (t.seq)}
        <div><span class="dim">{hms(t.t)}</span><span class={t.side === "buy" ? "up" : "down"}>{usd(t.px)}</span><span style="text-align:right">{t.qty.toFixed(4)}</span></div>
      {/each}
    </div>
  </section>

  <div class="mm-modes">
    {#each MODES as m, i (m.key)}{@const ax = span === "all" ? allModes?.[i] ?? null : null}{@const x = ax ?? view.modes[i]}{@const s = x.s}
      {@const util = Math.min(1, Math.abs(s.inv) / m.limit)}{@const fvx = m.key === "cit" ? (ax ? allFv : view.fv) : null}
      <section class="mm-mode">
        <h2 class="mm-h2" title={m.tip}><i style="background:{m.color}"></i>{m.name}<span class="r">{#if ax}{m.sub} · {latText(ax.lat).replace(" ", "")}{#if m.key === "real"} · {ax.maker}bp{/if}{:else}{m.sub}{#if m.key === "cit" && view.citLag != null} · T−{Math.round(view.citLag)}s{/if}{/if}</span>
          {#if ax && m.key === "real"}<span class="mm-speed" title="Which server book to show: REALISTIC at 40 ms (≈ us), 1 ms, or 1 µs (≈ Citadel speed)">{#each REAL_KEYS as [k, label]}<button class:on={realKey === k} onclick={() => (realKey = k)}>{label}</button>{/each}</span>{/if}</h2>
        {#if ax && cScale && cReal && (m.key === "cit")}
        <div class="mm-pnl"><b class={(cReal.pnl_day ?? 0) >= 0 ? "up" : "down"} title={cRealTip(cReal)}>{cReal.pnl_day == null ? "—" : sgn(cReal.pnl_day)}</b><span>P&L / DAY · REAL SCALE</span>
          <span class="pace" title={cRealTip(cReal)}><span>k</span> <b>{cReal.k == null ? "—" : "×" + abbr(cReal.k, false)}</b> · {abbr(cReal.real_usd_day)}/DAY · {(cReal.crypto_vs_stock * 100).toFixed(2)}% OF STOCK $</span></div>
        {:else}
        <div class="mm-pnl"><b class={s.pnl >= 0 ? "up" : "down"}>{money(s.pnl)}</b><span>{ax ? "ALL-TIME P&L" : "SESSION P&L"}</span>
          {#if ax}<span class="pace" title="Today (since midnight ET) and the average P&L per day since history began"><span>TODAY</span> <b class={tone(ax.today)}>{money(ax.today)}</b> · {ax.pace != null ? money(ax.pace) : "—"}/DAY</span>
          {:else}<span class="pace" title="P&L pace per hour since this book started">{x.pace ? money(x.pace) + "/H" : ""}</span>{/if}</div>
        {/if}
        <div class="mm-chart"><canvas use:chart={{ hist: s.hist, v, hist2: fvx?.hist ?? null }}></canvas></div>
        {#if fvx}<div class="mm-fv" title={FV_TIP}><span class="k">CITADEL + MODEL</span><b class={tone(fvx.pnl)}>{money(fvx.pnl)}</b>
          <span title="Model P&L minus CITADEL's, same orders">Δ <b class={tone(fvx.pnl - s.pnl)}>{money(fvx.pnl - s.pnl)}</b></span>
          <span title="Markout 5 s after our fills, bp (CITADEL's in the table below)">MK5 <b class={tone(fvx.mk[1])}>{bp(fvx.mk[1])}</b></span>
          <span title="Orders internalized ÷ received">INT <b>{fvx.int == null ? "—" : Math.round(fvx.int * 100) + "%"}</b></span></div>{/if}
        <div class="mm-stats">
          {#each rows(m.key, x) as [label, val, cls, tip]}<div title={tip || ""}><span>{label}</span><b class={cls || ""}>{val}</b></div>{/each}
        </div>
        <div class="mm-inv">
          <div class="l"><span>INV</span><b class="hi">{s.inv >= 0 ? "+" : "−"}{Math.abs(s.inv).toFixed(4)} BTC</b><b>{x.mid ? big(s.inv * x.mid) : "—"}</b>
            <span title="Inventory as a share of this book's limit">LIMIT {Math.round(util * 100)}%</span></div>
          <div class="g" title="Limit utilization: |inventory| ÷ {m.limit} BTC"><b style="width:{util * 100}%;background:{util > .8 ? 'var(--down)' : util > .5 ? 'var(--label)' : m.color}"></b></div>
        </div>
        <div class="mm-blot">
          <div class="hd"><span>TIME</span><span>SIDE</span><span>QTY</span><span>PX</span><span>VS MID bp</span><span>TAG</span></div>
          {#each s.feed as f}
            <div title={f.note}><span class="dim">{hms(f.t)}</span><span class={f.side === "BUY" ? "up" : "down"}>{f.side}</span><span>{f.qty.toFixed(4)}</span>
              <span class="hi">{usd(f.px)}</span><span class={f.tag === "ROUTED" ? "dim" : tone(f.vsMidBp)}>{f.tag === "ROUTED" ? "—" : bp(f.vsMidBp)}</span><span style="color:{TAG_COLOR[f.tag]}">{f.tag}</span></div>
          {/each}
        </div>
      </section>
    {/each}
  </div>
</div>
{/if}

<div class="mm-status">
  {#if desk === "opt"}<div>Δ delta · vega $/vol pt · gamma $ per 1% move · theo = our smile, Black-76</div>
  {:else if desk === "us"}<div>PI = price improvement · E/Q = effective ÷ quoted spread · CITADEL fills off-exchange</div>
  {:else}<div>F FANTASY · R REALISTIC quote · CITADEL fills off-exchange</div>{/if}
  <div>1bp = 0.01%</div>
  {#if desk === "opt"}<div title="Alpaca indicative option snapshots every 30 s; spot from the stock bot's IEX stream">QUOTES INDICATIVE · SPOT IEX</div>
  {:else if desk === "us"}<div title="Real IEX quotes and prints; the NBBO is approximated (IEX only)">QUOTES IEX · NBBO PROXY</div>
  {:else}<div title="Book snapshots arrive about once a second; trades carry exchange timestamps. Sub-second latencies are approximate.">BOOK ~1/s · TRADES EXCH-TS</div>{/if}
  <div class="info"><button onclick={() => (info = !info)} title="What's still different from real Citadel">ⓘ vs real Citadel</button>
    {#if info}<div class="pop"><b>STILL DIFFERENT FROM REAL CITADEL{desk === "opt" ? " · OPTIONS" : desk === "us" ? " · US STOCKS" : " · CRYPTO"}</b>{#each desk === "opt" ? DIFF_OPT : desk === "us" ? DIFF_US : DIFF as d}<span>· {d}</span>{/each}</div>{/if}</div>
  <div class="grow"></div>
  <div>SIMULATED ONLY · NO ORDERS</div>
</div>
