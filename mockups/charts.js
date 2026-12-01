// Shared sample-data and chart helpers for the Paper Lab mockups.
const PL = (() => {
  let seed = 7;
  const rnd = () => (seed = (seed * 16807) % 2147483647) / 2147483647;
  const setSeed = s => { seed = s; };
  const gauss = () => { let u = 0, v = 0; while (!u) u = rnd(); while (!v) v = rnd(); return Math.sqrt(-2 * Math.log(u)) * Math.cos(2 * Math.PI * v); };
  const NS = "http://www.w3.org/2000/svg";

  function sessions(n, end = new Date(2026, 9, 9)) {
    const out = [], d = new Date(end);
    while (out.length < n) { if (d.getDay() % 6) out.unshift(new Date(d)); d.setDate(d.getDate() - 1); }
    return out;
  }

  function bars(n, lastClose, vol, drift, baseVol) {
    let c = 100; const raw = [];
    for (let i = 0; i < n; i++) {
      const o = i ? c * (1 + gauss() * vol * .25) : c;
      c = o * (1 + drift + gauss() * vol);
      const h = Math.max(o, c) * (1 + Math.abs(gauss()) * vol * .45);
      const l = Math.min(o, c) * (1 - Math.abs(gauss()) * vol * .45);
      raw.push({ o, h, l, c, v: baseVol * (.55 + rnd() * .7) * (1 + Math.abs(c / o - 1) / vol * .6) });
    }
    const k = lastClose / raw[n - 1].c;
    return raw.map(b => ({ o: b.o * k, h: b.h * k, l: b.l * k, c: b.c * k, v: b.v }));
  }

  function daily(n, lastClose, vol, drift, baseVol) {
    const days = sessions(n), b = bars(n, lastClose, vol, drift, baseVol);
    return b.map((x, i) => ({ ...x, t: days[i] }));
  }

  function intraday(count, lastClose, vol, baseVol) {
    const b = bars(count, lastClose, vol, 0, baseVol);
    return b.map((x, i) => {
      const t = new Date(2026, 9, 12, 9, 30 + i * 5);
      const u = 1 + 1.4 * Math.pow(Math.cos(Math.PI * i / 77), 2); // U-shaped session volume
      return { ...x, v: x.v * u, t };
    });
  }

  // Bars over several sessions, `perDay` bars of `minutes` each starting 09:30.
  function sessionBars(days, perDay, minutes, lastClose, vol, baseVol) {
    const b = bars(days.length * perDay, lastClose, vol, 0, baseVol);
    return b.map((x, i) => {
      const k = i % perDay, t = new Date(days[Math.floor(i / perDay)]);
      t.setHours(9, 30 + k * minutes, 0, 0);
      return { ...x, v: x.v * (1 + 1.4 * Math.pow(Math.cos(Math.PI * k / (perDay - 1)), 2)), t };
    });
  }

  // Aggregate consecutive bars into groups of `k`.
  function group(src, k) {
    const out = [];
    for (let i = 0; i < src.length; i += k) {
      const g = src.slice(i, i + k);
      out.push({ t: g[0].t, o: g[0].o, c: g[g.length - 1].c, h: Math.max(...g.map(b => b.h)), l: Math.min(...g.map(b => b.l)), v: g.reduce((a, b) => a + b.v, 0) });
    }
    return out;
  }

  // Symbol data for every range: today's 5-min bars, 5 sessions of 30-min bars, 250 daily bars.
  function symbolData(px, vol) {
    const intra = intraday(64, px, vol, 1.2e6);
    const daily_ = daily(250, px, vol * 5, .0004, 6e7);
    const prevClose = daily_[248].c;
    const last = daily_[249];
    last.t = new Date(2026, 9, 12); last.o = intra[0].o; last.c = px;
    last.h = Math.max(...intra.map(b => b.h)); last.l = Math.min(...intra.map(b => b.l));
    const prior = daily_.slice(245, 249).map(b => b.t);
    const week = sessionBars(prior, 13, 30, intra[0].o, vol * 1.6, 7e6).concat(group(intra, 6));
    return { intra, week, daily: daily_, prevClose };
  }

  const MON = d => d.toLocaleDateString("en-US", { month: "short" });
  const MD = d => d.toLocaleDateString("en-US", { month: "short", day: "numeric" });
  const HM = d => d.toTimeString().slice(0, 5);
  const WD = d => d.toLocaleDateString("en-US", { weekday: "short" }) + " " + (d.getMonth() + 1) + "/" + d.getDate();
  const ISO = d => d.getFullYear() + "-" + String(d.getMonth() + 1).padStart(2, "0") + "-" + String(d.getDate()).padStart(2, "0");

  // Pick bars and axis formatting for a range: 1D, 1W, 1M, 3M, 6M, 1Y or {from, to} dates.
  function view(sd, range) {
    if (range === "1D") return { bars: sd.intra, kind: "intra", vwap: true, title: "5-MIN · TODAY",
      label: (b, i, full) => HM(b.t), tickAt: (b, i) => b.t.getMinutes() === 0 || i === 0, today: 0 };
    if (range === "1W") return { bars: sd.week, kind: "week", vwap: false, title: "30-MIN · 5 SESSIONS",
      label: (b, i, full) => full ? WD(b.t) + " " + HM(b.t) : WD(b.t),
      tickAt: (b, i, a) => i === 0 || b.t.getDate() !== a[i - 1].t.getDate(), today: sd.week.length - Math.ceil(sd.intra.length / 6) };
    let bars, title;
    if (typeof range === "object") {
      const from = new Date(range.from + "T00:00"), to = new Date(range.to + "T23:59");
      bars = sd.daily.filter(b => b.t >= from && b.t <= to);
      title = "DAILY · " + range.from + " → " + range.to;
    } else {
      const n = { "1M": 22, "3M": 63, "6M": 126, "1Y": 250 }[range];
      bars = sd.daily.slice(-n); title = "DAILY · " + range;
    }
    const long = bars.length > 45;
    const last = sd.daily[sd.daily.length - 1];
    return { bars, kind: "daily", vwap: false, title,
      label: (b, i, full) => full ? ISO(b.t) : long ? MON(b.t) : MD(b.t),
      tickAt: long ? (b, i, a) => i > 0 && b.t.getMonth() !== a[i - 1].t.getMonth() : null,
      today: bars[bars.length - 1] === last ? bars.length - 1 : -1 };
  }

  function walk(n, drift, vol) { let v = 10000; const o = [v]; for (let i = 1; i < n; i++) { v *= 1 + drift + gauss() * vol; o.push(v); } return o; }

  function niceTicks(lo, hi, count) {
    const span = hi - lo, raw = span / count, mag = Math.pow(10, Math.floor(Math.log10(raw)));
    const step = [1, 2, 2.5, 5, 10].map(m => m * mag).find(s => s >= raw);
    const out = []; for (let v = Math.ceil(lo / step) * step; v <= hi + 1e-9; v += step) out.push(+v.toFixed(10));
    return { ticks: out, step };
  }

  function el(tag, attrs, parent) {
    const e = document.createElementNS(NS, tag);
    for (const k in attrs) e.setAttribute(k, attrs[k]);
    if (parent) parent.appendChild(e);
    return e;
  }

  const fmt = (v, d = 2) => v.toLocaleString("en-US", { minimumFractionDigits: d, maximumFractionDigits: d });

  // Candlestick chart with volume, SMA/VWAP overlays, trade markers, last-price tag and crosshair.
  function candles(svg, data, o) {
    const C = o.colors, font = o.font || "monospace", fs = o.fontSize || 11;
    let mouse = null;
    function draw() {
      const W = svg.clientWidth, H = svg.clientHeight;
      if (!W || !H) return;
      svg.setAttribute("viewBox", `0 0 ${W} ${H}`);
      svg.innerHTML = "";
      const axisW = o.axisW || 68, timeH = 22, pad = 8;
      const plotW = W - axisW, volH = Math.max(36, (H - timeH) * .2), priceH = H - timeH - volH - 6;
      const n = data.length, sp = plotW / n, bw = Math.max(1, Math.min(sp * .72, 18));
      const xc = i => sp * i + sp / 2;
      const sma = o.sma ? data.map((b, i) => i < o.sma - 1 ? null : data.slice(i - o.sma + 1, i + 1).reduce((a, x) => a + x.c, 0) / o.sma) : [];
      let cpv = 0, cv = 0;
      const vwap = o.vwap ? data.map(b => { cpv += (b.h + b.l + b.c) / 3 * b.v; cv += b.v; return cpv / cv; }) : [];
      let lo = Math.min(...data.map(b => b.l)), hi = Math.max(...data.map(b => b.h));
      [...sma, ...vwap].forEach(v => { if (v != null) { lo = Math.min(lo, v); hi = Math.max(hi, v); } });
      const m = (hi - lo) * .06; lo -= m; hi += m;
      const y = v => pad + (hi - v) / (hi - lo) * (priceH - pad);
      const vmax = Math.max(...data.map(b => b.v));
      const vy0 = priceH + 6 + volH;
      const g = el("g", {}, svg);

      // Grid + price axis
      const { ticks } = niceTicks(lo, hi, Math.max(3, Math.floor(priceH / 48)));
      const lastY = y(data[n - 1].c);
      ticks.forEach(v => {
        el("line", { x1: 0, x2: plotW, y1: y(v), y2: y(v), stroke: C.grid }, g);
        if (Math.abs(y(v) - lastY) > fs + 4) el("text", { x: plotW + 8, y: y(v) + 4, fill: C.axis, "font-size": fs, "font-family": font }, g).textContent = fmt(v);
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
      const path = (vals, color, dash) => {
        let d = ""; vals.forEach((v, i) => { if (v != null) d += (d ? "L" : "M") + xc(i).toFixed(1) + "," + y(v).toFixed(1); });
        el("path", { d, fill: "none", stroke: color, "stroke-width": 1.25, "stroke-dasharray": dash || "" }, g);
      };
      if (o.sma) path(sma, C.sma);
      if (o.vwap) path(vwap, C.vwap);

      // Trade markers
      (o.markers || []).forEach(mk => {
        const b = data[mk.i]; if (!b) return;
        const x = xc(mk.i), buy = mk.side === "B", col = buy ? C.up : C.down;
        const yy = buy ? y(b.l) + 8 : y(b.h) - 8, s = 5;
        el("path", { d: buy ? `M${x},${yy} l${s},${s * 1.6} l${-2 * s},0 z` : `M${x},${yy} l${s},${-s * 1.6} l${-2 * s},0 z`, fill: col }, g);
        const edge = x < 40 ? "start" : x > plotW - 40 ? "end" : "middle";
        el("text", { x: edge === "start" ? Math.max(2, x - s) : edge === "end" ? x + s : x, y: buy ? yy + s * 1.6 + 12 : yy - s * 1.6 - 5, fill: col, "font-size": fs - 1, "font-family": font, "text-anchor": edge, "font-weight": 600 }, g).textContent = mk.label;
      });

      // Last price line + tag
      const last = data[n - 1], lc = last.c >= (o.prevClose ?? last.o) ? C.up : C.down;
      el("line", { x1: 0, x2: plotW, y1: y(last.c), y2: y(last.c), stroke: lc, "stroke-dasharray": "2 3", "stroke-opacity": .8 }, g);
      el("rect", { x: plotW + 1, y: y(last.c) - 9, width: axisW - 1, height: 18, fill: lc }, g);
      el("text", { x: plotW + 8, y: y(last.c) + 4, fill: C.tagText, "font-size": fs, "font-family": font, "font-weight": 600 }, g).textContent = fmt(last.c);

      // Crosshair
      const ch = el("g", { visibility: "hidden" }, svg);
      const vx = el("line", { y1: 0, y2: vy0, stroke: C.cross, "stroke-dasharray": "3 3" }, ch);
      const hz = el("line", { x1: 0, x2: plotW, stroke: C.cross, "stroke-dasharray": "3 3" }, ch);
      const pr = el("rect", { x: plotW + 1, width: axisW - 1, height: 18, fill: C.crossTag }, ch);
      const pt = el("text", { x: plotW + 8, fill: C.crossText, "font-size": fs, "font-family": font }, ch);
      const tr = el("rect", { y: H - timeH + 2, height: 18, fill: C.crossTag }, ch);
      const tt = el("text", { y: H - 7, fill: C.crossText, "font-size": fs, "font-family": font, "text-anchor": "middle" }, ch);
      const show = (mx, my) => {
        const i = Math.max(0, Math.min(n - 1, Math.floor(mx / sp)));
        const b = data[i]; o.onHover && o.onHover(b, i);
        if (mx > plotW || my > vy0) { ch.setAttribute("visibility", "hidden"); return; }
        ch.setAttribute("visibility", "visible");
        vx.setAttribute("x1", xc(i)); vx.setAttribute("x2", xc(i));
        hz.setAttribute("y1", my); hz.setAttribute("y2", my);
        if (my <= priceH) {
          const v = hi - (my - pad) / (priceH - pad) * (hi - lo);
          pr.setAttribute("y", my - 9); pt.setAttribute("y", my + 4); pt.textContent = fmt(v);
          pr.setAttribute("visibility", "visible"); pt.setAttribute("visibility", "visible");
        } else { pr.setAttribute("visibility", "hidden"); pt.setAttribute("visibility", "hidden"); }
        const label = o.timeLabel(b, i, true), tw = label.length * fs * .62 + 12;
        tr.setAttribute("x", xc(i) - tw / 2); tr.setAttribute("width", tw);
        tt.setAttribute("x", xc(i)); tt.textContent = label;
      };
      svg.onmousemove = e => { const r = svg.getBoundingClientRect(); mouse = [e.clientX - r.left, e.clientY - r.top]; show(...mouse); };
      svg.onmouseleave = () => { mouse = null; ch.setAttribute("visibility", "hidden"); o.onHover && o.onHover(data[n - 1], n - 1); };
      if (mouse) show(...mouse); else o.onHover && o.onHover(data[n - 1], n - 1);
    }
    new ResizeObserver(draw).observe(svg);
    draw();
    return { redraw: draw, setData: d => { data = d; draw(); } };
  }

  // Equity chart: the primary series is green above its start value and red below.
  function equity(svg, series, dates, o) {
    let S = series, Dt = dates;
    const C = o.colors, font = o.font || "monospace", fs = o.fontSize || 11, base = o.base ?? 10000;
    let uid = Math.random().toString(36).slice(2);
    function draw() {
      const W = svg.clientWidth, H = svg.clientHeight;
      if (!W || !H) return;
      svg.setAttribute("viewBox", `0 0 ${W} ${H}`);
      svg.innerHTML = "";
      const axisW = o.axisW || 68, timeH = 20, pad = 8, plotW = W - axisW, plotH = H - timeH;
      const n = Dt.length, all = S.flatMap(s => s.values).concat(base);
      let lo = Math.min(...all), hi = Math.max(...all); const m = (hi - lo) * .08 || 10; lo -= m; hi += m;
      const x = i => i / (n - 1) * plotW, y = v => pad + (hi - v) / (hi - lo) * (plotH - pad);
      const g = el("g", {}, svg);
      const tagY = y(S[0].values[n - 1]);
      niceTicks(lo, hi, Math.max(3, Math.floor(plotH / 44))).ticks.forEach(v => {
        el("line", { x1: 0, x2: plotW, y1: y(v), y2: y(v), stroke: C.grid }, g);
        if (Math.abs(y(v) - tagY) > fs + 4) el("text", { x: plotW + 8, y: y(v) + 4, fill: C.axis, "font-size": fs, "font-family": font }, g).textContent = fmt(v, 0);
      });
      const every = Math.max(1, Math.ceil(n / Math.max(2, Math.floor(plotW / 90))));
      Dt.forEach((d, i) => { if (i % every === 0) el("text", { x: x(i), y: H - 5, fill: C.axis, "font-size": fs, "font-family": font, "text-anchor": i ? "middle" : "start" }, g).textContent = o.dateLabel(d); });
      el("line", { x1: plotW, x2: plotW, y1: 0, y2: plotH, stroke: C.axisLine || C.grid }, g);
      const by = y(base);
      const defs = el("defs", {}, svg);
      const above = el("clipPath", { id: "ab" + uid }, defs); el("rect", { x: 0, y: 0, width: plotW, height: by }, above);
      const below = el("clipPath", { id: "be" + uid }, defs); el("rect", { x: 0, y: by, width: plotW, height: plotH - by }, below);
      S.slice(1).forEach(s => {
        el("path", { d: s.values.map((v, i) => (i ? "L" : "M") + x(i).toFixed(1) + "," + y(v).toFixed(1)).join(""), fill: "none", stroke: s.color, "stroke-width": 1, "stroke-opacity": .8 }, g);
      });
      const p = S[0], line = p.values.map((v, i) => (i ? "L" : "M") + x(i).toFixed(1) + "," + y(v).toFixed(1)).join("");
      const area = line + `L${x(n - 1)},${by}L0,${by}Z`;
      [["ab", C.up], ["be", C.down]].forEach(([k, col]) => {
        el("path", { d: area, fill: col, "fill-opacity": .14, "clip-path": `url(#${k}${uid})` }, g);
        el("path", { d: line, fill: "none", stroke: col, "stroke-width": 1.6, "clip-path": `url(#${k}${uid})` }, g);
      });
      el("line", { x1: 0, x2: plotW, y1: by, y2: by, stroke: C.axis, "stroke-dasharray": "2 3" }, g);
      const lv = p.values[n - 1], lc = lv >= base ? C.up : C.down;
      el("rect", { x: plotW + 1, y: y(lv) - 9, width: axisW - 1, height: 18, fill: lc }, g);
      el("text", { x: plotW + 8, y: y(lv) + 4, fill: C.tagText, "font-size": fs, "font-family": font, "font-weight": 600 }, g).textContent = fmt(lv, 0);
      const ch = el("line", { y1: 0, y2: plotH, stroke: C.cross, "stroke-dasharray": "3 3", visibility: "hidden" }, svg);
      svg.onmousemove = e => {
        const r = svg.getBoundingClientRect(), i = Math.max(0, Math.min(n - 1, Math.round((e.clientX - r.left) / plotW * (n - 1))));
        ch.setAttribute("x1", x(i)); ch.setAttribute("x2", x(i)); ch.setAttribute("visibility", "visible"); o.onHover && o.onHover(i);
      };
      svg.onmouseleave = () => { ch.setAttribute("visibility", "hidden"); o.onHover && o.onHover(n - 1); };
      o.onHover && o.onHover(n - 1);
    }
    new ResizeObserver(draw).observe(svg);
    draw();
    return { redraw: draw, set: (s2, d2) => { S = s2; Dt = d2; draw(); } };
  }

  function spark(values, w, h, up, down) {
    const lo = Math.min(...values), hi = Math.max(...values), n = values.length;
    const d = values.map((v, i) => (i ? "L" : "M") + (i / (n - 1) * w).toFixed(1) + "," + (h - 1 - (v - lo) / (hi - lo || 1) * (h - 2)).toFixed(1)).join("");
    return `<svg width="${w}" height="${h}" viewBox="0 0 ${w} ${h}" style="display:block"><path d="${d}" fill="none" stroke="${values[n - 1] >= values[0] ? up : down}" stroke-width="1.25"/></svg>`;
  }

  return { rnd, setSeed, gauss, sessions, daily, intraday, walk, candles, equity, spark, fmt, symbolData, view, ISO, MD };
})();
