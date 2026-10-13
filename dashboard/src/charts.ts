// Candlestick, equity and sparkline charts drawn as SVG at the element's real pixel size.
export type Bar = { t: Date; o: number; h: number; l: number; c: number; v: number };
const NS = "http://www.w3.org/2000/svg";
export const fmt = (v: number, d = 2) => v.toLocaleString("en-US", { minimumFractionDigits: d, maximumFractionDigits: d });
function niceTicks(lo, hi, count) {
  const span = hi - lo || Math.abs(hi) * .01 || 1, raw = span / count, mag = Math.pow(10, Math.floor(Math.log10(raw)));
  const step = [1, 2, 2.5, 5, 10].map(m => m * mag).find(s => s >= raw) ?? 10 * mag;
  const out: number[] = []; for (let v = Math.ceil(lo / step) * step; v <= hi + 1e-9; v += step) out.push(+v.toFixed(10));
  return { ticks: out, step };
}
function empty(svg, W, H, text, color, font, fs) {
  el("text", { x: W / 2, y: H / 2, fill: color, "font-size": fs, "font-family": font, "text-anchor": "middle" }, svg).textContent = text;
}
function el(tag, attrs, parent?) {
  const e = document.createElementNS(NS, tag);
  for (const k in attrs) e.setAttribute(k, attrs[k]);
  if (parent) parent.appendChild(e);
  return e;
}
// Floating multi-line label that follows the cursor and flips away from the right/bottom edges.
function tooltip(parent, C, font, fs) {
  const g = el("g", { visibility: "hidden", "pointer-events": "none" }, parent);
  const bg = el("rect", { fill: C.tipBg || "#111", stroke: C.tipLine || "#333", rx: 0 }, g);
  const tx = el("text", { "font-size": fs, "font-family": font, fill: C.crossText || "#fff" }, g);
  return {
    show(x, y, W, H, lines) {
      tx.innerHTML = "";
      lines.forEach((l, k) => {
        const t = el("tspan", { x: 8, dy: k ? fs * 1.35 : fs + 4, fill: l.color || C.crossText || "#fff" }, tx);
        t.textContent = l.text;
      });
      const w = Math.max(...lines.map(l => l.text.length)) * fs * .62 + 16, h = lines.length * fs * 1.35 + 10;
      const px = x + 14 + w > W ? x - 14 - w : x + 14, py = Math.min(Math.max(4, y + 14), Math.max(4, H - h - 4));
      bg.setAttribute("width", w); bg.setAttribute("height", h);
      g.setAttribute("transform", `translate(${px},${py})`); g.setAttribute("visibility", "visible");
    },
    hide() { g.setAttribute("visibility", "hidden"); },
  };
}
const pctText = (x: number) => (x > 0 ? "+" : x < 0 ? "−" : "") + Math.abs(x * 100).toFixed(2) + "%";
const diffText = (x: number, d: number) => (x > 0 ? "+" : x < 0 ? "−" : "") + fmt(Math.abs(x), d);

export function candles(svg, data, o) {
  const C = o.colors, font = o.font || "monospace", fs = o.fontSize || 11;
  let mouse: [number, number] | null = null;
  // Drag-to-measure: anchor and end as (bar index, price); kept across redraws until the next click.
  let measure: { i0: number; v0: number; i1: number; v1: number } | null = null, dragging = false;
  function draw() {
    const W = svg.clientWidth, H = svg.clientHeight;
    if (!W || !H) return;
    svg.setAttribute("viewBox", `0 0 ${W} ${H}`);
    svg.innerHTML = "";
    if (data.length < 2) { empty(svg, W, H, o.emptyText || "NO DATA", C.axis, font, fs); return; }
    const axisW = o.axisW || 68, timeH = 22, pad = 8;
    const plotW = W - axisW, volH = Math.max(36, (H - timeH) * .2), priceH = H - timeH - volH - 6;
    const n = data.length, sp = plotW / n, bw = Math.max(1, Math.min(sp * .72, 18));
    const xc = i => sp * i + sp / 2;
    const sma = o.sma ? data.map((b, i) => i < o.sma - 1 ? null : data.slice(i - o.sma + 1, i + 1).reduce((a, x) => a + x.c, 0) / o.sma) : [];
    let cpv = 0, cv = 0;
    const vwap = o.vwap ? data.map(b => { cpv += (b.h + b.l + b.c) / 3 * b.v; cv += b.v; return cpv / cv; }) : [];
    let lo = Math.min(...data.map(b => b.l)), hi = Math.max(...data.map(b => b.h));
    [...sma, ...vwap].forEach(v => { if (v != null) { lo = Math.min(lo, v); hi = Math.max(hi, v); } });
    // Optional horizontal reference (e.g. a 7-day high); only widens the range when it is reasonably close.
    const ref = o.refLine && isFinite(o.refLine.value) ? o.refLine : null;
    if (ref && ref.value > lo * .85 && ref.value < hi * 1.15) { lo = Math.min(lo, ref.value); hi = Math.max(hi, ref.value); }
    const m = (hi - lo) * .06; lo -= m; hi += m;
    const y = v => pad + (hi - v) / (hi - lo) * (priceH - pad);
    const vmax = Math.max(...data.map(b => b.v));
    const vy0 = priceH + 6 + volH;
    const g = el("g", {}, svg);

    // Grid + price axis
    const { ticks } = niceTicks(lo, hi, Math.max(3, Math.floor(priceH / 48)));
    const lastY = y(data[n - 1].c), dp = o.decimals ?? 2;
    ticks.forEach(v => {
      el("line", { x1: 0, x2: plotW, y1: y(v), y2: y(v), stroke: C.grid }, g);
      if (Math.abs(y(v) - lastY) > fs + 4) el("text", { x: plotW + 8, y: y(v) + 4, fill: C.axis, "font-size": fs, "font-family": font }, g).textContent = fmt(v, dp);
    });
    // Time axis
    const every = Math.max(1, Math.ceil(n / Math.max(2, Math.floor(plotW / 90))));
    data.forEach((b, i) => {
      if (o.tickAt ? !o.tickAt(b, i, data) : i % every) return;
      el("line", { x1: xc(i), x2: xc(i), y1: 0, y2: vy0, stroke: C.grid }, g);
      el("text", { x: i ? xc(i) : 2, y: H - 7, fill: C.axis, "font-size": fs, "font-family": font, "text-anchor": i ? "middle" : "start" }, g).textContent = o.timeLabel(b, i);
    });
    el("line", { x1: 0, x2: plotW, y1: priceH + 3, y2: priceH + 3, stroke: C.grid }, g);
    el("line", { x1: plotW, x2: plotW, y1: 0, y2: vy0, stroke: C.axisLine || C.grid }, g);

    // Volume
    data.forEach((b, i) => {
      const h = b.v / vmax * (volH - 4);
      el("rect", { x: xc(i) - bw / 2, y: vy0 - h, width: bw, height: h, fill: b.c >= b.o ? C.up : C.down, "fill-opacity": .35 }, g);
    });
    // Candles
    data.forEach((b, i) => {
      const col = b.c >= b.o ? C.up : C.down, x = xc(i);
      el("line", { x1: x, x2: x, y1: y(b.h), y2: y(b.l), stroke: col, "stroke-width": 1 }, g);
      const top = y(Math.max(b.o, b.c)), hgt = Math.max(1, Math.abs(y(b.o) - y(b.c)));
      el("rect", { x: x - bw / 2, y: top, width: bw, height: hgt, fill: col }, g);
    });
    const path = (vals, color, dash = "") => {
      let d = ""; vals.forEach((v, i) => { if (v != null) d += (d ? "L" : "M") + xc(i).toFixed(1) + "," + y(v).toFixed(1); });
      el("path", { d, fill: "none", stroke: color, "stroke-width": 1.25, "stroke-dasharray": dash || "" }, g);
    };
    if (o.sma) path(sma, C.sma);
    if (o.vwap) path(vwap, C.vwap);

    if (ref && ref.value >= lo && ref.value <= hi) {
      el("line", { x1: 0, x2: plotW, y1: y(ref.value), y2: y(ref.value), stroke: ref.color || C.sma, "stroke-dasharray": "6 4" }, g);
      if (ref.label) el("text", { x: 4, y: y(ref.value) - 4, fill: ref.color || C.sma, "font-size": fs - 1, "font-family": font }, g).textContent = ref.label;
    }
    // Trade markers
    (o.markers || []).forEach(mk => {
      const b = data[mk.i]; if (!b) return;
      const x = xc(mk.i), buy = mk.side === "B", col = mk.color || (buy ? C.up : C.down);
      const yy = buy ? y(b.l) + 8 : y(b.h) - 8, s = 5;
      el("path", { d: buy ? `M${x},${yy} l${s},${s * 1.6} l${-2 * s},0 z` : `M${x},${yy} l${s},${-s * 1.6} l${-2 * s},0 z`, fill: col }, g);
      const edge = x < 40 ? "start" : x > plotW - 40 ? "end" : "middle";
      el("text", { x: edge === "start" ? Math.max(2, x - s) : edge === "end" ? x + s : x, y: buy ? yy + s * 1.6 + 12 : yy - s * 1.6 - 5, fill: col, "font-size": fs - 1, "font-family": font, "text-anchor": edge, "font-weight": 600 }, g).textContent = mk.label;
    });

    // Last price line + tag
    const last = data[n - 1], lc = last.c >= (o.prevClose ?? last.o) ? C.up : C.down;
    el("line", { x1: 0, x2: plotW, y1: y(last.c), y2: y(last.c), stroke: lc, "stroke-dasharray": "2 3", "stroke-opacity": .8 }, g);
    el("rect", { x: plotW + 1, y: y(last.c) - 9, width: axisW - 1, height: 18, fill: lc }, g);
    el("text", { x: plotW + 8, y: y(last.c) + 4, fill: C.tagText, "font-size": fs, "font-family": font, "font-weight": 600 }, g).textContent = fmt(last.c, dp);

    // Crosshair
    const ch = el("g", { visibility: "hidden" }, svg);
    const vx = el("line", { y1: 0, y2: vy0, stroke: C.cross, "stroke-dasharray": "3 3" }, ch);
    const hz = el("line", { x1: 0, x2: plotW, stroke: C.cross, "stroke-dasharray": "3 3" }, ch);
    const pr = el("rect", { x: plotW + 1, width: axisW - 1, height: 18, fill: C.crossTag }, ch);
    const pt = el("text", { x: plotW + 8, fill: C.crossText, "font-size": fs, "font-family": font }, ch);
    const tr = el("rect", { y: H - timeH + 2, height: 18, fill: C.crossTag }, ch);
    const tt = el("text", { y: H - 7, fill: C.crossText, "font-size": fs, "font-family": font, "text-anchor": "middle" }, ch);
    const tip = tooltip(svg, C, font, fs);
    const mg = el("g", {}, svg);
    const priceAt = (my: number) => hi - (my - pad) / (priceH - pad) * (hi - lo);
    const drawMeasure = () => {
      mg.innerHTML = "";
      if (!measure) return;
      const { i0, v0, i1, v1 } = measure, upMove = v1 >= v0, col = upMove ? C.up : C.down;
      const xa = xc(Math.min(i0, i1)), xb = xc(Math.max(i0, i1)), ya = y(Math.max(v0, v1)), yb = y(Math.min(v0, v1));
      el("rect", { x: xa, y: ya, width: Math.max(1, xb - xa), height: Math.max(1, yb - ya), fill: col, "fill-opacity": .14, stroke: col, "stroke-opacity": .7 }, mg);
      el("line", { x1: xc(i0), y1: y(v0), x2: xc(i1), y2: y(v1), stroke: col, "stroke-width": 1.5 }, mg);
      const label = `${pctText(v1 / v0 - 1)}  ${diffText(v1 - v0, dp)}  ${Math.abs(i1 - i0)} bars`;
      const lw = label.length * fs * .62 + 12, lx = Math.min(Math.max(0, (xa + xb) / 2 - lw / 2), plotW - lw), ly = Math.max(2, ya - fs - 10);
      el("rect", { x: lx, y: ly, width: lw, height: fs + 8, fill: col }, mg);
      el("text", { x: lx + 6, y: ly + fs + 2, fill: C.tagText, "font-size": fs, "font-family": font, "font-weight": 600 }, mg).textContent = label;
    };
    drawMeasure();
    const show = (mx, my) => {
      const i = Math.max(0, Math.min(n - 1, Math.floor(mx / sp)));
      const b = data[i]; o.onHover && o.onHover(b, i);
      if (mx > plotW || my > vy0) { ch.setAttribute("visibility", "hidden"); tip.hide(); return; }
      if (dragging && measure && my <= priceH) { measure.i1 = i; measure.v1 = priceAt(my); drawMeasure(); }
      const prev = i ? data[i - 1].c : b.o, first = data[0].o, lastC = data[n - 1].c;
      const lines: { text: string; color?: string }[] = [
        { text: o.timeLabel(b, i, true) },
        { text: `C ${fmt(b.c, dp)}  candle ${pctText(b.c / prev - 1)}`, color: b.c >= prev ? C.up : C.down },
        { text: `since range start ${pctText(b.c / first - 1)} (${diffText(b.c - first, dp)})`, color: b.c >= first ? C.up : C.down },
      ];
      if (my <= priceH) {
        const v = priceAt(my);
        lines.push({ text: `cursor ${fmt(v, dp)} · vs now ${pctText(lastC / v - 1)}`, color: C.axis });
      }
      if (!dragging) lines.push({ text: "drag to measure", color: C.axis });
      tip.show(mx, my, plotW, vy0, lines);
      ch.setAttribute("visibility", "visible");
      vx.setAttribute("x1", xc(i)); vx.setAttribute("x2", xc(i));
      hz.setAttribute("y1", my); hz.setAttribute("y2", my);
      if (my <= priceH) {
        const v = hi - (my - pad) / (priceH - pad) * (hi - lo);
        pr.setAttribute("y", my - 9); pt.setAttribute("y", my + 4); pt.textContent = fmt(v, dp);
        pr.setAttribute("visibility", "visible"); pt.setAttribute("visibility", "visible");
      } else { pr.setAttribute("visibility", "hidden"); pt.setAttribute("visibility", "hidden"); }
      const label = o.timeLabel(b, i, true), tw = label.length * fs * .62 + 12;
      tr.setAttribute("x", xc(i) - tw / 2); tr.setAttribute("width", tw);
      tt.setAttribute("x", xc(i)); tt.textContent = label;
    };
    svg.onmousemove = e => { const r = svg.getBoundingClientRect(); mouse = [e.clientX - r.left, e.clientY - r.top]; show(mouse[0], mouse[1]); };
    svg.onmouseleave = () => { mouse = null; dragging = false; ch.setAttribute("visibility", "hidden"); tip.hide(); o.onHover && o.onHover(data[n - 1], n - 1); };
    svg.onmousedown = e => {
      const r = svg.getBoundingClientRect(), mx = e.clientX - r.left, my = e.clientY - r.top;
      if (mx > plotW || my > priceH) return;
      const i = Math.max(0, Math.min(n - 1, Math.floor(mx / sp))), v = priceAt(my);
      measure = { i0: i, v0: v, i1: i, v1: v }; dragging = true; drawMeasure();
    };
    svg.onmouseup = () => {
      dragging = false;
      // A click without a drag clears the measurement.
      if (measure && measure.i0 === measure.i1 && Math.abs(measure.v1 - measure.v0) < 1e-12) { measure = null; drawMeasure(); }
    };
    if (mouse) show(mouse[0], mouse[1]); else o.onHover && o.onHover(data[n - 1], n - 1);
  }
  new ResizeObserver(draw).observe(svg);
  draw();
  return { redraw: draw, setData: d => { if (d !== data) measure = null; data = d; draw(); } };
}
export function equity(svg, series, dates, o) {
  let S = series, Dt = dates;
  const C = o.colors, font = o.font || "monospace", fs = o.fontSize || 11;
  let uid = Math.random().toString(36).slice(2);
  function draw() {
    // Read the baseline on every draw: callers set it once the bot's capital is known.
    const base = o.base ?? 10000;
    const W = svg.clientWidth, H = svg.clientHeight;
    if (!W || !H) return;
    svg.setAttribute("viewBox", `0 0 ${W} ${H}`);
    svg.innerHTML = "";
    if (Dt.length < 2) { empty(svg, W, H, o.emptyText || "NO HISTORY YET", C.axis, font, fs); return; }
    const axisW = o.axisW || 68, timeH = 20, pad = 8, plotW = W - axisW, plotH = H - timeH;
    const band = o.band && o.band.lo?.length === Dt.length ? o.band : null;
    const n = Dt.length, all = S.flatMap(s => s.values).concat(band ? [...band.lo, ...band.hi] : []).filter(v => v != null && isFinite(v)).concat(base);
    let lo = Math.min(...all), hi = Math.max(...all); const m = (hi - lo) * .08 || 10; lo -= m; hi += m;
    // Points are placed by time (snapshots can be every 15 min or every minute), not by index.
    const t0 = +Dt[0], tn = +Dt[n - 1], tspan = tn - t0 || 1;
    const x = i => (+Dt[i] - t0) / tspan * plotW, y = v => pad + (hi - v) / (hi - lo) * (plotH - pad);
    const nearest = (px: number) => {
      const t = t0 + px / plotW * tspan;
      let lo2 = 0, hi2 = n - 1;
      while (hi2 - lo2 > 1) { const mid = (lo2 + hi2) >> 1; if (+Dt[mid] < t) lo2 = mid; else hi2 = mid; }
      return Math.abs(+Dt[lo2] - t) <= Math.abs(+Dt[hi2] - t) ? lo2 : hi2;
    };
    const g = el("g", {}, svg);
    const tagY = y(S[0].values[n - 1]);
    // In percent mode, pick round percentages (e.g. every 0.05%) rather than round dollar amounts.
    const tickCount = Math.max(4, Math.floor(plotH / 26));
    const ticks = o.percent ? niceTicks(lo / base - 1, hi / base - 1, tickCount).ticks.map(t => base * (1 + t)) : niceTicks(lo, hi, tickCount).ticks;
    ticks.forEach(v => {
      el("line", { x1: 0, x2: plotW, y1: y(v), y2: y(v), stroke: C.grid }, g);
      if (Math.abs(y(v) - tagY) > fs + 4) el("text", { x: plotW + 8, y: y(v) + 4, fill: C.axis, "font-size": fs, "font-family": font }, g).textContent = o.percent ? pctText(v / base - 1) : fmt(v, 0);
    });
    const span = +Dt[n - 1] - +Dt[0];
    // Label where the text changes (e.g. a new day) and at least ~85 px apart, so labels never repeat.
    let lastX = -1e9, prevLabel = "";
    Dt.forEach((d, i) => {
      const label = o.dateLabel(d, span);
      if (label !== prevLabel && x(i) - lastX >= 85 && x(i) < plotW - 30) {
        el("text", { x: x(i), y: H - 5, fill: C.axis, "font-size": fs, "font-family": font, "text-anchor": i ? "middle" : "start" }, g).textContent = label;
        lastX = x(i);
      }
      prevLabel = label;
    });
    el("line", { x1: plotW, x2: plotW, y1: 0, y2: plotH, stroke: C.axisLine || C.grid }, g);
    const by = y(base);
    const defs = el("defs", {}, svg);
    const above = el("clipPath", { id: "ab" + uid }, defs); el("rect", { x: 0, y: 0, width: plotW, height: by }, above);
    const below = el("clipPath", { id: "be" + uid }, defs); el("rect", { x: 0, y: by, width: plotW, height: plotH - by }, below);
    // Luck range: a shaded band (e.g. 5th–95th percentile of random-picking outcomes) under every line.
    if (band) {
      const top = band.hi.map((v, i) => (i ? "L" : "M") + x(i).toFixed(1) + "," + y(v).toFixed(1)).join("");
      const bot = band.lo.map((v, i) => "L" + x(n - 1 - i).toFixed(1) + "," + y(band.lo[n - 1 - i]).toFixed(1)).join("");
      el("path", { d: top + bot + "Z", fill: band.color, "fill-opacity": .10 }, g);
      [band.hi, band.lo].forEach(vs => el("path", { d: vs.map((v, i) => (i ? "L" : "M") + x(i).toFixed(1) + "," + y(v).toFixed(1)).join(""), fill: "none", stroke: band.color, "stroke-opacity": .45, "stroke-width": 1, "stroke-dasharray": "2 3" }, g));
    }
    // Other books; a gap (null) in a book's values breaks its line instead of drawing to zero.
    S.slice(1).forEach(s => {
      let d = "", pen = false;
      s.values.forEach((v, i) => { if (v == null) { pen = false; return; } d += (pen ? "L" : "M") + x(i).toFixed(1) + "," + y(v).toFixed(1); pen = true; });
      if (d) el("path", { d, fill: "none", stroke: s.color, "stroke-width": s.width ?? 1, "stroke-opacity": s.opacity ?? .8, "stroke-dasharray": s.dash || "" }, g);
    });
    const p = S[0], line = p.values.map((v, i) => (i ? "L" : "M") + x(i).toFixed(1) + "," + y(v).toFixed(1)).join("");
    const area = line + `L${x(n - 1)},${by}L0,${by}Z`;
    [["ab", C.up], ["be", C.down]].forEach(([k, col]) => {
      el("path", { d: area, fill: col, "fill-opacity": .14, "clip-path": `url(#${k}${uid})` }, g);
      el("path", { d: line, fill: "none", stroke: col, "stroke-width": 1.6, "clip-path": `url(#${k}${uid})` }, g);
    });
    el("line", { x1: 0, x2: plotW, y1: by, y2: by, stroke: o.percent ? C.crossText || "#fff" : C.axis, "stroke-opacity": o.percent ? .45 : 1, "stroke-dasharray": o.percent ? "" : "2 3" }, g);
    const lv = p.values[n - 1], lc = lv >= base ? C.up : C.down;
    el("rect", { x: plotW + 1, y: y(lv) - 9, width: axisW - 1, height: 18, fill: lc }, g);
    el("text", { x: plotW + 8, y: y(lv) + 4, fill: C.tagText, "font-size": fs, "font-family": font, "font-weight": 600 }, g).textContent = o.percent ? pctText(lv / base - 1) : fmt(lv, 0);
    const ch = el("line", { y1: 0, y2: plotH, stroke: C.cross, "stroke-dasharray": "3 3", visibility: "hidden" }, svg);
    const tip = tooltip(svg, C, font, fs);
    svg.onmousemove = e => {
      const r = svg.getBoundingClientRect(), mx = e.clientX - r.left, my = e.clientY - r.top;
      const i = nearest(Math.max(0, Math.min(plotW, mx)));
      ch.setAttribute("x1", x(i)); ch.setAttribute("x2", x(i)); ch.setAttribute("visibility", "visible"); o.onHover && o.onHover(i);
      if (mx > plotW) { tip.hide(); return; }
      // Each book: value, change since the start of the visible range, and change since the previous point.
      const lines: { text: string; color?: string }[] = [{ text: o.tipLabel ? o.tipLabel(Dt[i]) : o.dateLabel(Dt[i]) }];
      S.forEach((s, k) => {
        const v = s.values[i], v0 = s.values.find(x => x != null), vp = i && s.values[i - 1] != null ? s.values[i - 1] : v0;
        if (v == null || v0 == null) return;
        lines.push({ text: `${(s.name || "series " + (k + 1)).padEnd(13)} ${fmt(v, 0).padStart(11)}  ${pctText(v / v0 - 1).padStart(7)} (${diffText(v - v0, 0)})  step ${pctText(v / vp - 1)}`,
          color: k === 0 ? (v >= v0 ? C.up : C.down) : s.color });
      });
      if (band && band.lo[i] != null) lines.push({ text: `${"Luck range".padEnd(13)} ${fmt(band.lo[i], 0)} – ${fmt(band.hi[i], 0)}  (${pctText(band.lo[i] / band.lo[0] - 1)} to ${pctText(band.hi[i] / band.hi[0] - 1)})`, color: band.color });
      tip.show(mx, my, plotW, plotH, lines);
    };
    svg.onmouseleave = () => { ch.setAttribute("visibility", "hidden"); tip.hide(); o.onHover && o.onHover(n - 1); };
    // Click: select the line closest to the pointer at that moment (the caller re-orders it to be the main line).
    if (o.onPick) {
      svg.style.cursor = "pointer";
      svg.onclick = e => {
        const r = svg.getBoundingClientRect(), mx = e.clientX - r.left, my = e.clientY - r.top;
        if (mx > plotW) return;
        const i = nearest(Math.max(0, mx));
        let best = -1, dist = Infinity;
        S.forEach((s, k) => { const v = s.values[i]; if (v == null || !s.key) return; const d = Math.abs(y(v) - my); if (d < dist) { dist = d; best = k; } });
        if (best >= 0 && dist < 40) o.onPick(S[best].key);
      };
    }
    o.onHover && o.onHover(n - 1);
  }
  new ResizeObserver(draw).observe(svg);
  draw();
  return { redraw: draw, set: (s2, d2) => { S = s2; Dt = d2; draw(); } };
}
export function spark(values, w, h, up, down) {
  const lo = Math.min(...values), hi = Math.max(...values), n = values.length;
  const d = values.map((v, i) => (i ? "L" : "M") + (i / (n - 1) * w).toFixed(1) + "," + (h - 1 - (v - lo) / (hi - lo || 1) * (h - 2)).toFixed(1)).join("");
  return `<svg width="${w}" height="${h}" viewBox="0 0 ${w} ${h}" style="display:block"><path d="${d}" fill="none" stroke="${values[n - 1] >= values[0] ? up : down}" stroke-width="1.25"/></svg>`;
}

/**
 * Luck range for a random-picking book: resample its own step-to-step returns (with replacement, a fixed seed so
 * the band doesn't flicker) into `paths` alternative histories from the same start, and return the `q` and 1−q
 * percentiles at each point. Returns null when there is too little movement to say anything (e.g. still in cash).
 */
export function luckBand(values: (number | null)[], start: number, paths = 400, q = .05): { lo: number[]; hi: number[] } | null {
  const steps: number[] = [];
  for (let i = 1; i < values.length; i++) { const a = values[i - 1], b = values[i]; if (a && b) steps.push(b / a - 1); }
  const moving = steps.filter(r => r !== 0).length;
  if (values.length < 12 || moving < 8) return null;
  let seed = 0x9e3779b9;
  const rnd = () => { seed ^= seed << 13; seed ^= seed >>> 17; seed ^= seed << 5; return (seed >>> 0) / 4294967296; };
  const n = values.length, cols: Float64Array[] = Array.from({ length: n }, () => new Float64Array(paths));
  for (let p = 0; p < paths; p++) {
    let v = start; cols[0][p] = v;
    for (let i = 1; i < n; i++) { v *= 1 + steps[Math.floor(rnd() * steps.length)]; cols[i][p] = v; }
  }
  const lo: number[] = [], hi: number[] = [];
  for (const c of cols) { c.sort(); lo.push(c[Math.floor(q * (paths - 1))]); hi.push(c[Math.ceil((1 - q) * (paths - 1))]); }
  return { lo, hi };
}
