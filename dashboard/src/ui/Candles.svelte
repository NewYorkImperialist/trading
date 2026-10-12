<script lang="ts">
  // Svelte wrapper around the SVG candle chart in charts.ts. `opts` is read on every draw, so callers
  // mutate it and bump `version` (or pass new bars) to redraw.
  import { onMount } from "svelte";
  import { candles, type Bar } from "../charts";

  let { bars = [], opts, version = 0 }: { bars: Bar[]; opts: Record<string, any>; version?: number } = $props();
  let svg: SVGSVGElement;
  let chart: { redraw: () => void; setData: (d: Bar[]) => void } | null = null;

  onMount(() => { chart = candles(svg, bars, opts); });
  $effect(() => { void version; chart?.setData(bars); });
</script>

<svg bind:this={svg}></svg>
