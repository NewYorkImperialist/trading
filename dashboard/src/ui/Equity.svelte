<script lang="ts">
  // Svelte wrapper around the SVG equity chart in charts.ts.
  import { onMount } from "svelte";
  import { equity } from "../charts";

  type Series = { values: (number | null)[]; color: string; name?: string; key?: string; width?: number; opacity?: number };
  let { series = [], dates = [], opts }: { series: Series[]; dates: Date[]; opts: Record<string, any> } = $props();
  let svg: SVGSVGElement;
  let chart: { set: (s: Series[], d: Date[]) => void } | null = null;

  onMount(() => { chart = equity(svg, series.length ? series : [{ values: [], color: "#fff" }], dates, opts); });
  $effect(() => { chart?.set(series.length ? series : [{ values: [], color: "#fff" }], dates); });
</script>

<svg bind:this={svg}></svg>
