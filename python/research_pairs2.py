"""Offline research, round 2: cointegration-selected pairs from a wider same-industry universe, half-life exits,
intraday vs multi-day holding, each against a matched random book. Research only; nothing here runs live.

Usage: .venv/bin/python python/research_pairs2.py [data/bars5_4y.npz] [data/bars5_4y_wide.npz] [out.json]

Method
- Candidates: every pair inside a peer group (research_data.INDUSTRY: sector ETF + members + same-industry peers).
- Rolling selection (no look-ahead): on the first session of each month, use the prior F sessions only. Strict = the 5%
  EG critical value; relaxed = 10% (multi-day) or rank-only by mean-reversion t-stat (intraday, half-life clipped to a session).
  * multi-day: Engle-Granger on daily log closes (OLS hedge ratio, ADF t-stat of the residual, 1 lag); keep pairs with
    t < -3.37 (5% EG critical value) and an AR(1) half-life between 1 and 20 sessions; top K by t-stat.
  * intraday: open-anchored 5-minute spread (beta from 5-minute returns); keep pairs whose AR(1) half-life is 3-36 bars
    (15 min - 3 h) with significant mean reversion (t < -3.37); top K.
- Trading: z = (spread - mean) / sd from the formation window. Enter |z| > z_in (strongest first, a symbol in at most
  one open pair, max 5 pairs, 10% per leg dollar-neutral); exit when z crosses back inside z_out, |z| > 4 (stop), or
  after `hold` x half-life. Intraday positions are flat 10 minutes before the close; multi-day decide on the bar that
  closes at 15:45 and fill at the 15:50 open (overnight carry allowed).
- Costs 5 bp per side per leg. Random book: identical entry/exit times, a random candidate pair (from that month's
  candidate list) and a random direction. 24 seeds.
- Configs are chosen on validation (60/20/20 chronological split of sessions) and scored on test.
Pass = positive after costs AND beats random on both periods AND test gap significant (block bootstrap p < 0.05)
AND at least 50 test trades.
"""
import itertools, json, pathlib, sys, time
import numpy as np

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import intraday as I
import research_data as D
from research_pairs import block_boot_p

COST, LEG, BASE, MAXP, SEEDS, NB = 0.0005, 0.10, 100_000.0, 5, 24, 78
EG_CRIT = -3.37


# ---------- data ----------
def grids(bars):
    """Per-session 5-minute grids: O[d][s], C[d][s] (forward-filled), plus close minute per session."""
    dates, cal, idx = D.sessions(bars)
    O, C, CLOSE = {}, {}, {}
    for x in dates:
        CLOSE[x] = I.et_minute(__import__("datetime").datetime.fromtimestamp(cal[x][1], __import__("datetime").timezone.utc))
        O[x], C[x] = {}, {}
        t_open = cal[x][0]
        for s in bars:
            if x not in idx[s]:
                continue
            lo, hi = idx[s][x]
            t = bars[s]["t"][lo:hi]
            k = ((t - t_open) // 300).astype(int)
            ok = (k >= 0) & (k < NB)
            o = np.full(NB, np.nan); c = np.full(NB, np.nan)
            o[k[ok]] = bars[s]["o"][lo:hi][ok]; c[k[ok]] = bars[s]["c"][lo:hi][ok]
            if np.isnan(c[:4]).all():
                continue
            # forward fill: a missing bar's close = previous close, its open = previous close
            for j in range(NB):
                if np.isnan(c[j]) and j:
                    c[j] = c[j - 1]
                if np.isnan(o[j]):
                    o[j] = c[j - 1] if j else c[j]
            if np.isnan(c).any():
                first = np.flatnonzero(~np.isnan(c))[0]
                c[:first] = c[first]; o[:first] = o[first]
            O[x][s], C[x][s] = o, c
    return dates, O, C, CLOSE


def candidate_pairs(symbols):
    out = set()
    for g in D.INDUSTRY.values():
        mem = [s for s in g if s in symbols]
        out.update(tuple(sorted(p)) for p in itertools.combinations(mem, 2))
    return sorted(out)


# ---------- statistics ----------
def adf_t(e):
    """ADF t-stat (constant, 1 lag) and AR(1) half-life (in steps) for a residual series."""
    e = e[np.isfinite(e)]
    if len(e) < 30:
        return 0.0, np.inf
    de = np.diff(e)
    y, xl, dl = de[1:], e[1:-1], de[:-1]
    X = np.column_stack([np.ones(len(y)), xl, dl])
    beta, *_ = np.linalg.lstsq(X, y, rcond=None)
    res = y - X @ beta
    s2 = res @ res / max(1, len(y) - 3)
    cov = s2 * np.linalg.inv(X.T @ X)
    t = beta[1] / np.sqrt(cov[1, 1]) if cov[1, 1] > 0 else 0.0
    phi = 1 + beta[1]
    hl = -np.log(2) / np.log(phi) if 0 < phi < 1 else np.inf
    return float(t), float(hl)


def select_daily(dates, i, Cd, pairs, F, K, crit=EG_CRIT):
    """Multi-day selection at session index i from the prior F sessions' daily closes (15:45 bar close)."""
    win = dates[max(0, i - F):i]
    out = []
    for a, b in pairs:
        la = np.array([np.log(Cd[x].get(a, np.nan)) for x in win]); lb = np.array([np.log(Cd[x].get(b, np.nan)) for x in win])
        m = np.isfinite(la) & np.isfinite(lb)
        if m.sum() < 0.8 * F:
            continue
        X = np.column_stack([np.ones(m.sum()), lb[m]])
        (c0, beta), *_ = np.linalg.lstsq(X, la[m], rcond=None)
        if not (0.2 <= beta <= 5):
            continue
        e = la[m] - c0 - beta * lb[m]
        t, hl = adf_t(e)
        if t < crit and 1 <= hl <= 20:
            out.append((t, (a, b), {"c0": float(c0), "beta": float(beta), "mu": float(e.mean()), "sd": float(e.std()), "hl": hl}))
    out.sort(key=lambda r: r[0])
    return out[:K]


def select_intraday(dates, i, C, pairs, F, K, crit=EG_CRIT):
    """Intraday selection at session i: beta from 5-min returns and the open-anchored spread's AR(1) over prior F sessions."""
    win = [x for x in dates[max(0, i - F):i]]
    out = []
    for a, b in pairs:
        ra, rb, sp = [], [], []
        for x in win:
            ca, cb = C[x].get(a), C[x].get(b)
            if ca is None or cb is None:
                continue
            ra.append(np.diff(np.log(ca))); rb.append(np.diff(np.log(cb)))
        if len(ra) < 0.8 * F:
            continue
        xa, xb = np.concatenate(ra), np.concatenate(rb)
        vb = xb.var()
        if vb <= 0:
            continue
        beta = float(np.cov(xa, xb)[0, 1] / vb)
        if not (0.2 <= beta <= 3):
            continue
        # open-anchored spread per session; AR(1) estimated on pooled within-session steps
        es, ts = [], []
        for x in win:
            ca, cb = C[x].get(a), C[x].get(b)
            if ca is None or cb is None:
                continue
            s_ = (np.log(ca) - np.log(ca[0])) - beta * (np.log(cb) - np.log(cb[0]))
            es.append(s_)
        allsp = np.concatenate(es)
        sd = float(allsp.std())
        if sd <= 0:
            continue
        x_lag = np.concatenate([e[:-1] for e in es]); dx = np.concatenate([np.diff(e) for e in es])
        X = np.column_stack([np.ones(len(x_lag)), x_lag])
        coef, *_ = np.linalg.lstsq(X, dx, rcond=None)
        res = dx - X @ coef
        s2 = res @ res / max(1, len(dx) - 2)
        cov = s2 * np.linalg.inv(X.T @ X)
        t = coef[1] / np.sqrt(cov[1, 1]) if cov[1, 1] > 0 else 0.0
        phi = 1 + coef[1]
        hl = -np.log(2) / np.log(phi) if 0 < phi < 1 else np.inf
        if crit == 0:   # relaxed: rank by mean-reversion t-stat only, half-life clipped to [3 bars, one session]
            if t < 0 and np.isfinite(hl):
                out.append((float(t), (a, b), {"beta": beta, "sd": sd, "hl": float(min(max(hl, 3), 78))}))
        elif t < crit and 3 <= hl <= 36:
            out.append((float(t), (a, b), {"beta": beta, "sd": sd, "hl": float(hl)}))
    out.sort(key=lambda r: r[0])
    return out[:K]


# ---------- simulation ----------
def leg_pnl(pa0, pa1, pb0, pb1, dr):
    if not all(np.isfinite([pa0, pa1, pb0, pb1])):
        return 0.0
    n = LEG * BASE
    ra, rb = pa1 / pa0 - 1, pb1 / pb0 - 1
    return dr * n * (ra - rb) - (n * COST * 2 + n * COST * ((1 + ra) + (1 + rb)))


def sim_daily(dates, days_idx, Cd, Pd, sel, z_in, z_out, hold):
    """Multi-day pairs. Cd/Pd: decision closes (15:45 bar close) / fill prices (15:50 open) per day.
    sel[i] = selected [(t, pair, stats)] for session i. Returns daily pnl array (marked to market at Pd) and trades."""
    daily, trades = [], []
    open_ = {}   # pair -> (entry_i, dir, stats, pa0, pb0)
    prev_mark = {}
    for i in days_idx:
        x = dates[i]
        pnl = 0.0
        # mark open positions from the previous mark to today's fill price
        for p, (ei, dr, st, pa0, pb0) in open_.items():
            pa, pb = Pd[x].get(p[0], np.nan), Pd[x].get(p[1], np.nan)
            ma, mb = prev_mark[p]
            if np.isfinite([pa, pb, ma, mb]).all():
                pnl += dr * LEG * BASE * ((pa / ma - 1) * (ma / pa0) - (pb / mb - 1) * (mb / pb0))
                prev_mark[p] = (pa, pb)
        # exits
        for p in list(open_):
            ei, dr, st, pa0, pb0 = open_[p]
            ca, cb = Cd[x].get(p[0], np.nan), Cd[x].get(p[1], np.nan)
            if not np.isfinite([ca, cb]).all():
                continue
            z = (np.log(ca) - st["c0"] - st["beta"] * np.log(cb) - st["mu"]) / st["sd"]
            if (dr == 1 and z > -z_out) or (dr == -1 and z < z_out) or abs(z) > 4 or (i - ei) >= hold * st["hl"]:
                pa, pb = Pd[x][p[0]], Pd[x][p[1]]
                ra, rb = pa / pa0 - 1, pb / pb0 - 1
                pnl -= LEG * BASE * COST * ((1 + ra) + (1 + rb))
                trades.append((ei, i, p, dr)); del open_[p]; del prev_mark[p]
        # entries
        cands = []
        for t, p, st in sel.get(i, []):
            if p in open_:
                continue
            ca, cb = Cd[x].get(p[0], np.nan), Cd[x].get(p[1], np.nan)
            if not np.isfinite([ca, cb]).all() or not np.isfinite([Pd[x].get(p[0], np.nan), Pd[x].get(p[1], np.nan)]).all():
                continue
            z = (np.log(ca) - st["c0"] - st["beta"] * np.log(cb) - st["mu"]) / st["sd"]
            if z_in < abs(z) < 4:
                cands.append((abs(z), p, st, z))
        for _, p, st, z in sorted(cands, key=lambda r: -r[0]):
            if len(open_) >= MAXP:
                break
            busy = {s for q in open_ for s in q}
            if p[0] in busy or p[1] in busy:
                continue
            pa0, pb0 = Pd[x][p[0]], Pd[x][p[1]]
            open_[p] = (i, -1 if z > 0 else 1, st, pa0, pb0); prev_mark[p] = (pa0, pb0)
            pnl -= LEG * BASE * COST * 2
        daily.append(pnl / BASE)
    for p, (ei, dr, st, _, _) in open_.items():
        trades.append((ei, days_idx[-1], p, dr))
    return np.array(daily), trades


def random_daily(dates, days_idx, Pd, trades, cand_by_i, seed):
    """Same entry/exit sessions as `trades`; random candidate pair and direction; marked daily like sim_daily."""
    rng = np.random.default_rng(seed)
    pos = {i: 0.0 for i in days_idx}
    order = {i: k for k, i in enumerate(days_idx)}
    for (ei, xi, p, _) in trades:
        cands = [q for q in cand_by_i.get(ei, []) if np.isfinite([Pd[dates[ei]].get(q[0], np.nan), Pd[dates[ei]].get(q[1], np.nan)]).all()]
        if not cands:
            continue
        q = cands[rng.integers(len(cands))]; dr = 1 if rng.random() < .5 else -1
        pa0, pb0 = Pd[dates[ei]][q[0]], Pd[dates[ei]][q[1]]
        pos[ei] -= LEG * BASE * COST * 2
        ma, mb = pa0, pb0
        for i in days_idx[order[ei] + 1:order[xi] + 1]:
            pa, pb = Pd[dates[i]].get(q[0], np.nan), Pd[dates[i]].get(q[1], np.nan)
            if np.isfinite([pa, pb]).all():
                pos[i] += dr * LEG * BASE * ((pa / ma - 1) * (ma / pa0) - (pb / mb - 1) * (mb / pb0))
                ma, mb = pa, pb
        ra, rb = ma / pa0 - 1, mb / pb0 - 1
        if xi in pos:
            pos[xi] -= LEG * BASE * COST * ((1 + ra) + (1 + rb))
    return np.array([pos[i] / BASE for i in days_idx])


def sim_intraday(dates, days_idx, O, C, CLOSE, sel, z_in, z_out, hold):
    daily, trades = [], []
    for i in days_idx:
        x = dates[i]
        close_k = (CLOSE[x] - 10) // 5
        pnl, open_, used = 0.0, {}, set()
        Z = {}
        for t, p, st in sel.get(i, []):
            ca, cb = C[x].get(p[0]), C[x].get(p[1])
            if ca is None or cb is None:
                continue
            Z[p] = (((np.log(ca) - np.log(ca[0])) - st["beta"] * (np.log(cb) - np.log(cb[0]))) / st["sd"], st)
        for k in range(3, close_k):
            for p in list(open_):
                ek, dr, st = open_[p]
                z = Z[p][0][k - 1]
                if (dr == 1 and z > -z_out) or (dr == -1 and z < z_out) or abs(z) > 4 or (k - ek) >= hold * st["hl"]:
                    pnl += leg_pnl(O[x][p[0]][ek], O[x][p[0]][k], O[x][p[1]][ek], O[x][p[1]][k], dr)
                    trades.append((i, p, ek, k, dr)); del open_[p]
            if k * 5 > CLOSE[x] - 60:
                continue
            cands = sorted(((abs(z[k - 1]), p, z[k - 1], st) for p, (z, st) in Z.items()
                            if p not in open_ and p not in used and z_in < abs(z[k - 1]) < 4), key=lambda r: -r[0])
            for _, p, z, st in cands:
                if len(open_) >= MAXP:
                    break
                busy = {s for q in open_ for s in q}
                if p[0] in busy or p[1] in busy:
                    continue
                open_[p] = (k, -1 if z > 0 else 1, st); used.add(p)
        for p, (ek, dr, st) in open_.items():
            pnl += leg_pnl(O[x][p[0]][ek], O[x][p[0]][close_k], O[x][p[1]][ek], O[x][p[1]][close_k], dr)
            trades.append((i, p, ek, close_k, dr))
        daily.append(pnl / BASE)
    return np.array(daily), trades


def random_intraday(dates, days_idx, O, trades, cand_by_i, seed):
    rng = np.random.default_rng(seed)
    pos = {i: 0.0 for i in days_idx}
    for (i, p, ek, xk, _) in trades:
        x = dates[i]
        cands = [q for q in cand_by_i.get(i, []) if q[0] in O[x] and q[1] in O[x]]
        if not cands:
            continue
        q = cands[rng.integers(len(cands))]
        pos[i] += leg_pnl(O[x][q[0]][ek], O[x][q[0]][xk], O[x][q[1]][ek], O[x][q[1]][xk], 1 if rng.random() < .5 else -1)
    return np.array([pos[i] / BASE for i in days_idx])


def stats(d):
    sd = d.std()
    eq = np.cumsum(d) + 1
    return {"bp_day": float(d.mean() * 1e4), "sharpe": float(d.mean() / sd * np.sqrt(252)) if sd > 0 else 0.0,
            "maxdd_pct": float((eq / np.maximum.accumulate(eq) - 1).min() * 100)}


def main():
    base = pathlib.Path(sys.argv[1] if len(sys.argv) > 1 else I.ROOT / "data/bars5_4y.npz")
    wide = pathlib.Path(sys.argv[2] if len(sys.argv) > 2 else I.ROOT / "data/bars5_4y_wide.npz")
    out_path = pathlib.Path(sys.argv[3] if len(sys.argv) > 3 else "research_pairs2.json")
    t0 = time.time()
    bars = {**D.load(base), **(D.load(wide) if wide.exists() else {})}
    symbols = sorted(bars)
    dates, O, C, CLOSE = grids(bars)
    del bars
    # decision close (bar closing 15:45, i.e. index close_k-1) and fill (15:50 open) per day
    Cd = {x: {s: C[x][s][(CLOSE[x] - 10) // 5 - 1] for s in C[x]} for x in dates}
    Pd = {x: {s: O[x][s][(CLOSE[x] - 10) // 5] for s in O[x]} for x in dates}
    pairs = candidate_pairs(set(symbols))
    n = len(dates); a, b = int(n * .6), int(n * .8)
    val_idx, test_idx = list(range(a + 1, b)), list(range(b + 1, n))
    print(f"{len(symbols)} symbols, {len(pairs)} candidate pairs, {n} sessions; val {dates[a + 1]}..{dates[b - 1]} test {dates[b + 1]}..{dates[-1]} ({time.time() - t0:.0f}s)", flush=True)
    month_starts = [i for i in range(1, n) if dates[i][:7] != dates[i - 1][:7] and i >= a - 25]
    res = {"symbols": len(symbols), "candidates": len(pairs), "sessions": n,
           "split": {"val": [dates[a + 1], dates[b - 1]], "test": [dates[b + 1], dates[-1]]}, "modes": {}}

    for mode in ("multiday", "intraday"):
        sels = {}
        crits = (EG_CRIT, -3.04) if mode == "multiday" else (EG_CRIT, 0)
        for F, K, crit in itertools.product((60, 120) if mode == "multiday" else (20, 60), (5, 10), crits):
            sel, cand = {}, {}
            for j, ms in enumerate(month_starts):
                picked = (select_daily if mode == "multiday" else select_intraday)(dates, ms, Cd if mode == "multiday" else C, pairs, F, K, crit)
                end = month_starts[j + 1] if j + 1 < len(month_starts) else n
                for i in range(ms, end):
                    sel[i] = picked
                    cand[i] = pairs
            sels[(F, K, crit)] = (sel, cand)
            print(f"{mode} selection F={F} K={K} crit={crit}: avg {np.mean([len(v) for v in sel.values()]):.1f} pairs/month ({time.time() - t0:.0f}s)", flush=True)
        rows = []
        grid = list(itertools.product(sels, (1.5, 2.0, 2.5), (0.0, 0.5), (1.0, 2.0)))
        for (FK, zin, zout, hold) in grid:
            sel, cand = sels[FK]
            if mode == "multiday":
                dv, tv = sim_daily(dates, val_idx, Cd, Pd, sel, zin, zout, hold)
                rv = np.mean([random_daily(dates, val_idx, Pd, tv, cand, s) for s in range(6)], axis=0)
            else:
                dv, tv = sim_intraday(dates, val_idx, O, C, CLOSE, sel, zin, zout, hold)
                rv = np.mean([random_intraday(dates, val_idx, O, tv, cand, s) for s in range(6)], axis=0)
            rows.append({"cfg": [*FK, zin, zout, hold], "val_bp": float(dv.mean() * 1e4), "val_gap_bp": float((dv - rv).mean() * 1e4),
                         "val_trades": len(tv)})
        print(f"{mode} grid {len(grid)} ({time.time() - t0:.0f}s)", flush=True)

        def full(cfg):
            F, K, crit, zin, zout, hold = cfg
            sel, cand = sels[(F, K, crit)]
            out = {"cfg": cfg}
            for name, idx in (("val", val_idx), ("test", test_idx)):
                if mode == "multiday":
                    d, tr = sim_daily(dates, idx, Cd, Pd, sel, zin, zout, hold)
                    rnd = np.array([random_daily(dates, idx, Pd, tr, cand, s) for s in range(SEEDS)]).mean(0)
                else:
                    d, tr = sim_intraday(dates, idx, O, C, CLOSE, sel, zin, zout, hold)
                    rnd = np.array([random_intraday(dates, idx, O, tr, cand, s) for s in range(SEEDS)]).mean(0)
                out[name] = {**stats(d), "trades": len(tr), "random_bp_day": float(rnd.mean() * 1e4), "gap_bp": float((d - rnd).mean() * 1e4),
                             "p_gap": block_boot_p(d - rnd), "p_mean": block_boot_p(d)}
            out["passes"] = bool(out["val"]["bp_day"] > 0 and out["test"]["bp_day"] > 0 and out["val"]["gap_bp"] > 0 and out["test"]["gap_bp"] > 0
                                 and out["test"]["p_gap"] < 0.05 and out["test"]["trades"] >= 50)
            return out

        best_gap = max(rows, key=lambda r: r["val_gap_bp"])
        best_net = max(rows, key=lambda r: r["val_bp"])
        m = {"grid": rows, "best_gap": full(best_gap["cfg"])}
        m["best_net"] = full(best_net["cfg"]) if best_net["cfg"] != best_gap["cfg"] else m["best_gap"]
        # does validation rank carry to test? test gap for the top 8 by validation gap
        top = sorted(rows, key=lambda r: -r["val_gap_bp"])[:8]
        for r in top:
            F, K, crit, zin, zout, hold = r["cfg"]
            sel, cand = sels[(F, K, crit)]
            if mode == "multiday":
                d, tr = sim_daily(dates, test_idx, Cd, Pd, sel, zin, zout, hold)
                rnd = np.mean([random_daily(dates, test_idx, Pd, tr, cand, s) for s in range(6)], axis=0)
            else:
                d, tr = sim_intraday(dates, test_idx, O, C, CLOSE, sel, zin, zout, hold)
                rnd = np.mean([random_intraday(dates, test_idx, O, tr, cand, s) for s in range(6)], axis=0)
            r["test_bp"] = float(d.mean() * 1e4); r["test_gap_bp"] = float((d - rnd).mean() * 1e4)
        m["top8"] = top
        m["share_val_beats_random"] = float(np.mean([r["val_gap_bp"] > 0 for r in rows]))
        # which pairs got picked most (multi-day, best config)
        from collections import Counter
        cnt = Counter(p for i, v in sels[tuple(m["best_gap"]["cfg"][:3])][0].items() if i > a for _, p, _ in v)
        m["most_selected"] = [[f"{p[0]}-{p[1]}", c] for p, c in cnt.most_common(10)]
        res["modes"][mode] = m
        for k in ("best_gap", "best_net"):
            r = m[k]
            print(f"{mode:8s} {k:8s} cfg={r['cfg']}  val {r['val']['bp_day']:6.2f}bp (rnd {r['val']['random_bp_day']:6.2f}, gap {r['val']['gap_bp']:5.2f}, p {r['val']['p_gap']:.2f}) "
                  f"test {r['test']['bp_day']:6.2f}bp (rnd {r['test']['random_bp_day']:6.2f}, gap {r['test']['gap_bp']:5.2f}, p {r['test']['p_gap']:.2f})  trades v/t {r['val']['trades']}/{r['test']['trades']}  {'PASS' if r['passes'] else 'fail'}", flush=True)
        print(f"{mode} share of configs beating random on val: {m['share_val_beats_random']:.2f}; top8 val->test gaps: "
              + ", ".join(f"{r['val_gap_bp']:.1f}->{r['test_gap_bp']:.1f}" for r in top), flush=True)
    out_path.write_text(json.dumps(res, indent=1, default=str))
    print("wrote", out_path, f"({time.time() - t0:.0f}s)")


if __name__ == "__main__":
    main()
