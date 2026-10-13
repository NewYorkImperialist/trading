"""Offline research: intraday short-side strategies on large caps vs same-rule random books. Research only.

Usage: .venv/bin/python python/research_shorts.py [data/bars5_4y.npz] [data/bars5_4y_wide.npz] [out.json]

Strategies (5-minute bars; decide on a bar's close, fill at the next bar's open; flat 10 minutes before the close;
5 bp per side, plus the same on the SPY hedge leg when hedged; 10% of $100k per position; max 5 at once):
1. gap_fade   short a stock whose open gapped up > g vs the prior close, entering at 09:35 or 09:45 (optionally only if
              price is below the open by then: "the gap is failing"); cover after `hold` minutes or at a stop
              s above entry (bar high touches the stop: filled at the stop). Optional SPY hedge (long SPY, same notional).
2. rs_short   every 15 minutes from 09:45 to 15:00, short the k weakest stocks by return since the open minus SPY's
              (or, variant "fade", the k strongest), hold `hold` minutes, always SPY-hedged; notional per position is
              10% / (hold/15) so gross exposure stays <= k x 10%.
3. vwap_fade  short when the close is > x above VWAP and the 30-minute return > y; cover when a bar closes at/below
              VWAP, after 60 minutes, or at a stop s above entry. One entry per symbol per day.
Random book: the SAME entry times, hold rules, stops and hedges, applied to a random stock from that day's universe.
Configs are chosen on validation (60/20/20 split by session) and scored on test.
Pass = positive after costs on both periods AND beats random on both AND test gap significant (block bootstrap p < 0.05)
AND at least 50 test trades.
Borrow fees are ignored (intraday only, easy-to-borrow large caps).
"""
import datetime as dt, itertools, json, pathlib, sys, time
import numpy as np

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import intraday as I
import research_data as D
from research_pairs import block_boot_p

COST, BASE, W, MAXPOS, NB, SEEDS = 0.0005, 100_000.0, 0.10, 5, 78, 24
ETFS = {"SPY", "QQQ", "IWM", "DIA", "XLK", "XLF", "XLE", "XLV", "XLY", "XLP", "XLI", "XLU", "XLB", "XLRE", "XLC", "SMH"}


def grids(bars):
    """{day: {"close_k", "syms": {s: dict(o,h,l,c,v,vwap,pc)}}} on the 5-minute grid, forward filled."""
    dates, cal, idx = D.sessions(bars)
    G = {}
    prev_close = {}
    for x in dates:
        close_k = (I.et_minute(dt.datetime.fromtimestamp(cal[x][1], dt.timezone.utc)) - 10) // 5
        day = {"close_k": close_k, "syms": {}}
        for s in bars:
            if x not in idx[s]:
                continue
            lo, hi = idx[s][x]
            t = bars[s]["t"][lo:hi]
            k = ((t - cal[x][0]) // 300).astype(int)
            ok = (k >= 0) & (k < NB)
            g = {f: np.full(NB, np.nan) for f in "ohlcv"}
            for f in "ohlcv":
                g[f][k[ok]] = bars[s][f][lo:hi][ok]
            if np.isnan(g["c"][:3]).any():
                prev_close[s] = bars[s]["c"][hi - 1]
                continue
            for j in range(1, NB):
                if np.isnan(g["c"][j]):
                    g["c"][j] = g["c"][j - 1]; g["o"][j] = g["h"][j] = g["l"][j] = g["c"][j - 1]; g["v"][j] = 0.0
            tp = (g["h"] + g["l"] + g["c"]) / 3
            cv = np.cumsum(g["v"])
            g["vwap"] = np.where(cv > 0, np.cumsum(tp * g["v"]) / np.where(cv > 0, cv, 1), g["c"])
            g["pc"] = prev_close.get(s, np.nan)
            day["syms"][s] = g
            prev_close[s] = bars[s]["c"][hi - 1]
        G[x] = day
    return dates, G


def short_trade(g, ek, hold_k, stop, close_k, exit_vwap=False):
    """Short from the open of bar ek; returns (return of the short (positive = profit, before costs), exit bar)."""
    entry = g["o"][ek]
    if not np.isfinite(entry) or entry <= 0:
        return None
    stp = entry * (1 + stop) if stop else np.inf
    last = min(close_k, ek + hold_k) if hold_k else close_k
    for k in range(ek, last):
        if g["h"][k] >= stp:
            return -(stp / entry - 1), k
        if exit_vwap and k > ek and g["c"][k] <= g["vwap"][k]:
            return -(g["o"][k + 1] / entry - 1), k + 1
    return -(g["o"][last] / entry - 1), last


def pnl_of(r, n, hedge_r=None):
    """Dollar P&L of a short with notional n and short return r (before costs), plus an optional SPY long hedge."""
    out = n * r - n * COST * (2 - r)       # entry + exit costs (exit notional (1 - r) for a short)
    if hedge_r is not None:
        out += n * hedge_r - n * COST * (2 + hedge_r)
    return out


def spy_ret(G, x, ek, xk):
    g = G[x]["syms"].get("SPY")
    return g["o"][xk] / g["o"][ek] - 1 if g is not None else 0.0


# ---------- strategies: each returns daily pnl and the list of trades (x, sym, ek, rule) ----------
def gap_fade(days, G, stocks, gap, enter_k, failing, hold, stop, hedge, pick=None):
    daily, trades = [], []
    rng = np.random.default_rng(pick) if pick is not None else None
    for x in days:
        day = G[x]; ck = day["close_k"]; pnl = 0.0
        cands = []
        for s in stocks:
            g = day["syms"].get(s)
            if g is None or not np.isfinite(g["pc"]):
                continue
            gp = g["o"][0] / g["pc"] - 1
            if gp > gap and (not failing or g["c"][enter_k - 1] < g["o"][0]):
                cands.append((gp, s))
        chosen = [s for _, s in sorted(cands, reverse=True)[:MAXPOS]]
        if rng is not None:
            pool = [s for s in stocks if s in day["syms"]]
            chosen = list(rng.choice(pool, size=min(len(chosen), len(pool)), replace=False)) if chosen else []
        for s in chosen:
            t = short_trade(day["syms"][s], enter_k, hold // 5 if hold else 0, stop, ck)
            if t is None:
                continue
            r, xk = t
            pnl += pnl_of(r, BASE * W, spy_ret(G, x, enter_k, xk) if hedge else None)
            trades.append((x, s, enter_k, xk))
        daily.append(pnl / BASE)
    return np.array(daily), trades


def rs_short(days, G, stocks, k, hold, fade, pick=None):
    daily, trades = [], []
    rng = np.random.default_rng(pick) if pick is not None else None
    n = BASE * W / (hold / 15)
    for x in days:
        day = G[x]; ck = day["close_k"]; pnl = 0.0
        spy = day["syms"].get("SPY")
        if spy is None:
            daily.append(0.0); continue
        for T in range(3, min(ck - hold // 5, 66) + 1, 3):          # every 15 min, 09:45 .. 15:00
            rel = []
            for s in stocks:
                g = day["syms"].get(s)
                if g is None:
                    continue
                rel.append((g["c"][T - 1] / g["o"][0] - 1 - (spy["c"][T - 1] / spy["o"][0] - 1), s))
            if len(rel) < 2 * k:
                continue
            rel.sort()
            chosen = [s for _, s in (rel[-k:] if fade else rel[:k])]
            if rng is not None:
                chosen = list(rng.choice([s for _, s in rel], size=k, replace=False))
            for s in chosen:
                g = day["syms"][s]; xk = min(ck, T + hold // 5)
                r = -(g["o"][xk] / g["o"][T] - 1)
                pnl += pnl_of(r, n, spy["o"][xk] / spy["o"][T] - 1)
                trades.append((x, s, T, xk))
        daily.append(pnl / BASE)
    return np.array(daily), trades


def vwap_fade(days, G, stocks, xdist, y30, stop, hedge, pick=None):
    daily, trades = [], []
    rng = np.random.default_rng(pick) if pick is not None else None
    for x in days:
        day = G[x]; ck = day["close_k"]; pnl = 0.0
        open_until, done = {}, set()
        for k in range(7, min(ck - 1, 66)):
            live = sum(1 for e in open_until.values() if e > k)
            for s in stocks:
                if live >= MAXPOS:
                    break
                g = day["syms"].get(s)
                if g is None or s in done:
                    continue
                c = g["c"][k - 1]
                if c / g["vwap"][k - 1] - 1 > xdist and c / g["c"][k - 7] - 1 > y30:
                    done.add(s)
                    s2 = s
                    if rng is not None:
                        pool = [q for q in stocks if q in day["syms"] and q not in open_until]
                        if not pool:
                            continue
                        s2 = pool[rng.integers(len(pool))]
                    t = short_trade(day["syms"][s2], k, 12, stop, ck, exit_vwap=True)
                    if t is None:
                        continue
                    r, xk = t
                    pnl += pnl_of(r, BASE * W, spy_ret(G, x, k, xk) if hedge else None)
                    open_until[s2] = xk; live += 1
                    trades.append((x, s2, k, xk))
        daily.append(pnl / BASE)
    return np.array(daily), trades


def evaluate(fn, val, test, G, stocks, cfg):
    out = {"cfg": cfg}
    for name, days in (("val", val), ("test", test)):
        d, tr = fn(days, G, stocks, *cfg)
        rnd = np.array([fn(days, G, stocks, *cfg, pick=s)[0] for s in range(SEEDS)]).mean(0)
        sd = d.std()
        out[name] = {"trades": len(tr), "bp_day": float(d.mean() * 1e4), "sharpe": float(d.mean() / sd * np.sqrt(252)) if sd > 0 else 0.0,
                     "trades_per_day": len(tr) / max(1, len(days)), "random_bp_day": float(rnd.mean() * 1e4),
                     "gap_bp": float((d - rnd).mean() * 1e4), "p_gap": block_boot_p(d - rnd), "p_mean": block_boot_p(d)}
    out["passes"] = bool(out["val"]["bp_day"] > 0 and out["test"]["bp_day"] > 0 and out["val"]["gap_bp"] > 0 and out["test"]["gap_bp"] > 0
                         and out["test"]["p_gap"] < 0.05 and out["test"]["trades"] >= 50)
    return out


def main():
    base = pathlib.Path(sys.argv[1] if len(sys.argv) > 1 else I.ROOT / "data/bars5_4y.npz")
    wide = pathlib.Path(sys.argv[2] if len(sys.argv) > 2 else I.ROOT / "data/bars5_4y_wide.npz")
    out_path = pathlib.Path(sys.argv[3] if len(sys.argv) > 3 else "research_shorts.json")
    t0 = time.time()
    bars = {**D.load(base), **(D.load(wide) if wide.exists() else {})}
    stocks = sorted(s for s in bars if s not in ETFS)
    dates, G = grids(bars)
    del bars
    n = len(dates); a, b = int(n * .6), int(n * .8)
    val, test = dates[a + 1:b], dates[b + 1:]
    print(f"{len(stocks)} stocks, {n} sessions; val {val[0]}..{val[-1]} test {test[0]}..{test[-1]} ({time.time() - t0:.0f}s)", flush=True)
    grids_ = {
        "gap_fade": (gap_fade, list(itertools.product((0.01, 0.02, 0.03), (1, 3), (False, True), (60, 0), (0.01, 0.0), (False, True)))),
        "rs_short": (rs_short, list(itertools.product((3, 5), (30, 60, 120), (False, True)))),
        "vwap_fade": (vwap_fade, list(itertools.product((0.01, 0.015, 0.02), (0.005, 0.01), (0.01, 0.0), (False, True)))),
    }
    res = {"stocks": len(stocks), "sessions": n, "split": {"val": [val[0], val[-1]], "test": [test[0], test[-1]]}, "strategies": {}}
    for name, (fn, grid) in grids_.items():
        rows = []
        for cfg in grid:
            d, tr = fn(val, G, stocks, *cfg)
            rnd = np.array([fn(val, G, stocks, *cfg, pick=s)[0] for s in range(6)]).mean(0)
            rows.append({"cfg": list(cfg), "val_bp": float(d.mean() * 1e4), "val_gap_bp": float((d - rnd).mean() * 1e4), "trades": len(tr)})
        rows = [r for r in rows if r["trades"] >= 20]
        best_gap = max(rows, key=lambda r: r["val_gap_bp"]); best_net = max(rows, key=lambda r: r["val_bp"])
        r_gap = evaluate(fn, val, test, G, stocks, tuple(best_gap["cfg"]))
        r_net = evaluate(fn, val, test, G, stocks, tuple(best_net["cfg"])) if best_net["cfg"] != best_gap["cfg"] else r_gap
        top = sorted(rows, key=lambda r: -r["val_gap_bp"])[:6]
        for r in top:
            d, tr = fn(test, G, stocks, *r["cfg"])
            rnd = np.array([fn(test, G, stocks, *r["cfg"], pick=s)[0] for s in range(6)]).mean(0)
            r["test_bp"] = float(d.mean() * 1e4); r["test_gap_bp"] = float((d - rnd).mean() * 1e4)
        res["strategies"][name] = {"grid": rows, "best_gap": r_gap, "best_net": r_net, "top6": top,
                                   "share_val_beats_random": float(np.mean([r["val_gap_bp"] > 0 for r in rows]))}
        for k, r in (("best_gap", r_gap), ("best_net", r_net)):
            print(f"{name:9s} {k:8s} cfg={r['cfg']}  val {r['val']['bp_day']:6.2f}bp (rnd {r['val']['random_bp_day']:6.2f}, gap {r['val']['gap_bp']:5.2f}, p {r['val']['p_gap']:.2f}) "
                  f"test {r['test']['bp_day']:6.2f}bp (rnd {r['test']['random_bp_day']:6.2f}, gap {r['test']['gap_bp']:5.2f}, p {r['test']['p_gap']:.2f}) tr/d {r['test']['trades_per_day']:.1f}  {'PASS' if r['passes'] else 'fail'}", flush=True)
        print(f"{name} configs beating random on val: {res['strategies'][name]['share_val_beats_random']:.2f}; top6 val->test gap: "
              + ", ".join(f"{r['val_gap_bp']:.1f}->{r['test_gap_bp']:.1f}" for r in top) + f" ({time.time() - t0:.0f}s)", flush=True)
    out_path.write_text(json.dumps(res, indent=1, default=str))
    print("wrote", out_path)


if __name__ == "__main__":
    main()
