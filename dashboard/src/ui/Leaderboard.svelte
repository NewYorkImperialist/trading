<script lang="ts">
  // WHO'S BEATING RANDOM: every book's daily return minus the random book's over the same day, ranked, with a
  // sign-flip luck test. Full panel on the stock terminal (view 3), compact card on aux. A stock book can name its own
  // same-policy random book in books_meta (`baseline`, e.g. Patient → Patient random); it is then judged against that.
  import { untrack } from "svelte";
  import { leaderboard, baseline, etSession, utcDay, MIN_SESSIONS, type Row } from "../leaderboard";
  import { books, bookColor, isDay, signed as sg, tone as cl, type Obj } from "../live";
  import { BOOKS as CRYPTO_BOOKS } from "../crypto-live";
  import { sStatus, sEquityLB } from "../stock-stores";
  import { cEquity } from "../crypto-stores";

  let { compact = false, market: initial = "stocks" }: { compact?: boolean; market?: "stocks" | "crypto" } = $props();
  let market = $state<"stocks" | "crypto">(untrack(() => initial));  // starting market only; the toggle owns it after

  const css = getComputedStyle(document.documentElement), v = (k: string) => css.getPropertyValue(k).trim();
  const statusStore = sStatus.store;
  let eqStore = $derived(market === "stocks" ? sEquityLB.store : cEquity.store);
  let st: Obj | null = $derived($statusStore.data);
  let points: Obj[] = $derived($eqStore.data?.points || []);
  let loading = $derived(!$eqStore.data && !$eqStore.error);

  const REAL: Record<string, string> = { stocks: "ml", crypto: "slow" };
  const LUCK_TIP = "Sign-flip test: if this book had no edge over random, each day's gap would be a coin flip. " +
    "This is how often coin flips alone give an average gap this big (p). Under 5 days: too early to tell.";
  const SHORT: Record<string, string> = { "REAL EDGE?": "EDGE?", MAYBE: "MAYBE", "COULD BE LUCK": "LUCK", "TOO EARLY": "EARLY", "WORSE THAN RANDOM": "WORSE" };
  const VCLASS: Record<string, string> = { "REAL EDGE?": "up", MAYBE: "warn", "COULD BE LUCK": "dim", "TOO EARLY": "dim", "WORSE THAN RANDOM": "down" };

  // Book list and names: stocks from /api/status (books_meta + the bot); crypto from the keys in the equity history.
  let meta = $derived.by(() => {
    if (market === "stocks") {
      // Every book the engine reports (books_meta), even before its first point, so new books show as "—".
      const list = st && isDay(st) ? books(st) : [], metaList: Obj[] = Array.isArray(st?.books_meta) ? st!.books_meta : [];
      const keys = [...new Set(["ml", ...list.map(b => b.key), ...metaList.map(m => String(m.key)), ...points.map(p => String(p.s))])];
      const by = new Map<string, Obj>([...metaList.map(m => [String(m.key), { name: m.name, sim: m.simulated, desc: m.description }] as [string, Obj]),
        ...list.map(b => [b.key, { name: b.name, sim: b.sim, desc: b.desc }] as [string, Obj])]);
      return keys.map(k => ({ key: k, name: String(by.get(k)?.name || (k === "ml" ? "Day bot" : k)), sim: by.get(k)?.sim ?? k !== "ml", desc: String(by.get(k)?.desc || ""),
        baseline: String(metaList.find(m => String(m.key) === k)?.baseline || "") }));
    }
    const keys = [...new Set([...CRYPTO_BOOKS.map(b => b.key).filter(k => points.some(p => p.s === k)), ...points.map(p => String(p.s))])];
    return keys.map(k => ({ key: k, name: CRYPTO_BOOKS.find(b => b.key === k)?.name || k.replace(/_/g, " "), sim: k !== "slow", desc: "", baseline: "" }));
  });
  let dayOf = $derived(market === "stocks" ? etSession : utcDay);
  let rows: (Row & { name: string; sim: boolean; desc: string; baseline: string })[] = $derived.by(() => {
    const m = new Map(meta.map(x => [x.key, x]));
    // Declared baselines (books_meta `baseline`): that book is compared with its own random twin, which gets no row.
    const own = Object.fromEntries(meta.filter(x => x.baseline).map(x => [x.key, x.baseline]));
    return leaderboard(points as any, meta.map(x => x.key), dayOf, "random", own).map(r => ({ ...r, ...m.get(r.key)! }));
  });
  let base = $derived(baseline(points as any, dayOf));
  let hasRandom = $derived(points.some(p => p.s === "random"));
  const color = (k: string) => market === "crypto" ? (CRYPTO_BOOKS.find(b => b.key === k) ? v(CRYPTO_BOOKS.find(b => b.key === k)!.color) || bookColor(k, v) : bookColor(k, v)) : bookColor(k, v);
  const nameOf = (k: string) => meta.find(x => x.key === k)?.name || k;
  const bp = (x: number | null, d = 1) => x == null ? "—" : sg(x, d);
  const pct = (bpv: number) => sg(bpv / 100, 2) + "%";
  const pTxt = (p: number | null) => p == null ? "" : p < .001 ? "p<0.001" : "p=" + p.toFixed(p < .1 ? 3 : 2);
  const unit = $derived(market === "stocks" ? "SESSION" : "DAY");
  // Tiny per-day bar strip: green = beat random that day, red = lost to it.
  const strip = (xs: number[]) => {
    const last = xs.slice(-20), mx = Math.max(1e-6, ...last.map(Math.abs));
    return last.map(x => `<i class="${x > 0 ? "u" : x < 0 ? "d" : "z"}" style="height:${Math.max(8, Math.abs(x) / mx * 100)}%"></i>`).join("");
  };
</script>

<div class="lb" class:compact>
  <div class="lbh">
    <b>WHO'S BEATING RANDOM</b>
    <span class="seg">{#each ["stocks", "crypto"] as m}<button class:on={market === m} onclick={() => (market = m as any)}>{m.toUpperCase()}</button>{/each}</span>
    <span class="r" title={`Each ${unit.toLowerCase()}: the book's return minus Random picks' return over the same ${unit.toLowerCase()}. ${market === "stocks" ? "Sessions are Eastern-time trading days." : "Crypto days are UTC calendar days (it trades 24/7)."}`}>
      vs RANDOM PICKS · per {unit.toLowerCase()} · bp = 0.01%</span>
  </div>
  {#if loading}
    <div class="empty">LOADING</div>
  {:else if !hasRandom}
    <div class="empty">NO RANDOM BOOK HISTORY YET</div>
  {:else}
    <table>
      <thead><tr>
        <th>#</th><th class="l">BOOK</th><th title={`${unit === "SESSION" ? "Trading sessions" : "Days"} with both this book and Random picks`}>{compact ? "N" : unit + "S"}</th>
        <th title={`Average ${unit.toLowerCase()} return minus Random picks', in bp (0.01%)`}>{compact ? "AVG bp" : "AVG vs RND"}</th>
        <th title={`${unit === "SESSION" ? "Sessions" : "Days"} this book beat Random picks`}>WINS</th>
        {#if !compact}<th title="Sum of the daily gaps over every day shown">TOTAL vs RND</th><th class="l" title="Last 20 days: green = beat random, red = lost">LAST 20</th>{/if}
        <th class="l" title={LUCK_TIP}>{compact ? "LUCK" : "LUCK?"}</th>
      </tr></thead>
      <tbody>
        {#each rows as r, i (r.key)}
          <tr class:real={r.key === REAL[market]} title={r.desc}>
            <td class="dim">{r.sessions ? i + 1 : "—"}</td>
            <td class="l"><span class="sw" style="background:{color(r.key)}"></span>{r.name}{#if r.key === REAL[market]}<em class="tag">REAL</em>{:else if !compact && r.sim && r.key !== "benchmark" && r.key !== "hold_btc" && r.key !== "hold_all"}<em>SIM</em>{/if}{#if r.vs !== "random"}<em title={`Judged against ${nameOf(r.vs)}: the same policy and timing on shuffled scores, not Random picks`}>vs {nameOf(r.vs).toUpperCase()}</em>{/if}</td>
            <td>{r.sessions}</td>
            <td class={r.avgBp == null ? "dim" : cl(r.avgBp)}><b>{bp(r.avgBp)}</b></td>
            <td>{r.sessions ? `${r.wins}/${r.sessions}` : "—"}</td>
            {#if !compact}<td class={r.sessions ? cl(r.totalBp) : "dim"}>{r.sessions ? pct(r.totalBp) : "—"}</td>
              <td class="l"><span class="strip">{@html strip(r.excess)}</span></td>{/if}
            <td class="l {VCLASS[r.verdict]}" title={`${LUCK_TIP}${r.p != null ? ` · ${pTxt(r.p)}` : ""}${r.sessions < MIN_SESSIONS ? ` · ${r.sessions}/${MIN_SESSIONS} ${unit.toLowerCase()}s so far` : ""}`}>
              {compact ? SHORT[r.verdict] : r.verdict}{#if !compact && r.p != null && r.sessions >= MIN_SESSIONS}<span class="dim"> · {pTxt(r.p)}</span>{/if}</td>
          </tr>
        {/each}
      </tbody>
    </table>
    <div class="foot">
      <span><span class="sw" style="background:{color('random')}"></span>RANDOM PICKS · BASELINE</span>
      <span>{base.sessions} {unit.toLowerCase()}{base.sessions === 1 ? "" : "s"}</span>
      <span>AVG <b class={base.avgBp == null ? "dim" : cl(base.avgBp)}>{bp(base.avgBp)}</b> bp / {unit.toLowerCase()}</span>
      {#if !compact}<span class="dim" title={LUCK_TIP}>LUCK? needs {MIN_SESSIONS}+ {unit.toLowerCase()}s · REAL EDGE? = ahead of random, p&lt;0.05 · MAYBE = p&lt;0.1 · WORSE = reliably behind</span>{/if}
    </div>
  {/if}
</div>

<style>
  .lb { display: flex; flex-direction: column; min-height: 0; font-variant-numeric: tabular-nums; }
  .lbh { display: flex; align-items: center; gap: 14px; padding: 3px 10px; background: var(--bar); color: var(--label); flex-wrap: wrap; }
  .lbh b { font-weight: 500; }
  .lbh .r { margin-left: auto; color: var(--dim); }
  .seg { display: flex; }
  .seg button { all: unset; cursor: pointer; padding: 0 8px; color: var(--text); border-left: 1px solid var(--rule); }
  .seg button:first-child { border-left: 0; padding-left: 0; }
  .seg button.on { color: var(--label); }
  table { width: 100%; border-collapse: collapse; white-space: nowrap; }
  th { color: var(--dim); font-weight: 400; text-align: right; padding: 4px 10px; border-bottom: 1px solid var(--rule); position: sticky; top: 0; background: var(--panel, #0a0a0a); }
  td { text-align: right; padding: 4px 10px; border-bottom: 1px solid var(--grid); }
  .l { text-align: left; }
  tr.real td { background: #0d1a12; }
  tr.real td:nth-child(2) { box-shadow: inset 2px 0 0 var(--up); color: #fff; }
  .sw { display: inline-block; width: 8px; height: 8px; margin-right: 7px; vertical-align: 0; }
  em { font-style: normal; color: var(--dim); margin-left: 6px; font-size: .85em; }
  em.tag { color: var(--up); }
  .warn { color: var(--label); }
  .dim { color: var(--dim); }
  .up { color: var(--up); } .down { color: var(--down); }
  .strip { display: inline-flex; align-items: center; gap: 2px; height: 1.1em; vertical-align: middle; }
  .strip :global(i) { display: inline-block; width: 5px; }
  .strip :global(i.u) { background: var(--up); } .strip :global(i.d) { background: var(--down); } .strip :global(i.z) { background: var(--dim); }
  .foot { display: flex; flex-wrap: wrap; gap: 4px 20px; padding: 6px 10px; color: var(--dim); border-top: 1px solid var(--rule); }
  .foot b { font-weight: 600; }
  .empty { padding: 14px 10px; color: var(--dim); }
  .compact .lbh { margin: 0 -16px 4px; padding: 3px 16px; }
  .compact .lbh .r { display: none; }
  .compact th, .compact td { padding: 3px 4px; }
  .compact th:first-child, .compact td:first-child { padding-left: 0; }
  .compact .foot { padding: 6px 0; }
</style>
