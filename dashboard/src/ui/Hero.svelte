<script lang="ts">
  // Robinhood-style readout above an equity chart: the value at the hovered moment (or live),
  // the gain/loss over the selected range, and the all-time result against starting capital.
  import { fmtNum as f, signed as sg, tone as cl } from "../live";

  let { value, start, capital, range, at = null, cash = null, name, color = "", hint = "", compact = false }: {
    value: number | null; start: number | null; capital: number; range: string; at?: string | null; cash?: number | null; name: string; color?: string; hint?: string; compact?: boolean;
  } = $props();

  const LABEL: Record<string, string> = { "1D": "past day", "1W": "past week", "1M": "past month", ALL: "all time" };
  const money = (x: number) => (x < 0 ? "−$" : "$") + f(Math.abs(x));
  const change = (x: number) => (x > 0 ? "+" : x < 0 ? "−" : "") + "$" + f(Math.abs(x));
  let rng = $derived(value != null && start ? { usd: value - start, pct: (value / start - 1) * 100 } : null);
  let all = $derived(value != null ? { usd: value - capital, pct: (value / capital - 1) * 100 } : null);
</script>

<div class="hero" class:compact>
  <div class="v"><span class="nm">{#if color}<i style="background:{color}"></i>{/if}{name}</span><b>{value != null ? money(value) : "—"}</b>{#if hint}<em>{hint}</em>{/if}</div>
  {#if rng}
    <div class="c {cl(rng.usd)}">{rng.usd > 0 ? "▲" : rng.usd < 0 ? "▼" : "■"} {change(rng.usd)} ({sg(rng.pct)}%)<span>{at ? `at ${at} ET · vs start of ${LABEL[range] || range}` : LABEL[range] || range}</span></div>
  {/if}
  {#if all}
    <div class="s"><span>NET GAIN/LOSS</span><b class={cl(all.usd)}>{change(all.usd)} ({sg(all.pct)}%)</b><span>since {money(capital)}</span>
      {#if cash != null && value != null}<span class="sep">CASH</span><b>{money(cash)}</b><span class="sep">INVESTED</span><b>{money(value - cash)}</b>{/if}</div>
  {/if}
</div>

<style>
  .hero { padding: 10px 12px 8px; border-bottom: 1px solid var(--grid); display: flex; flex-direction: column; gap: 3px; }
  .v { display: flex; align-items: baseline; gap: 12px; }
  .v b { font-size: 2.6em; font-weight: 600; color: #fff; letter-spacing: -.01em; font-variant-numeric: tabular-nums; }
  .nm { color: var(--dim); display: inline-flex; align-items: center; gap: 6px; }
  .nm i { width: 10px; height: 10px; display: inline-block; }
  .v em { margin-left: auto; color: var(--dim); font-style: normal; font-size: .85em; opacity: .7; }
  .c { font-size: 1.25em; font-weight: 600; font-variant-numeric: tabular-nums; }
  .c span { color: var(--dim); font-weight: 400; font-size: .8em; margin-left: 10px; }
  .s { display: flex; flex-wrap: wrap; gap: 4px 8px; align-items: baseline; font-variant-numeric: tabular-nums; }
  .s span { color: var(--dim); }
  .s .sep { margin-left: 14px; }
  .v { flex-wrap: wrap; }
  .compact { padding: 4px 0 6px; border-bottom: 0; }
  .compact .v { flex-direction: column; align-items: flex-start; gap: 0; }
  .compact .v b { font-size: 2em; }
  .compact .c { font-size: 1.05em; }
  .compact .c span { display: block; margin: 0; }
  .compact .s .sep { margin-left: 0; }
</style>
