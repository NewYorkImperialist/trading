"""Offline: is the live Swing book's edge over its random baseline real and stable? Rolling walk-forward stress test.
Research only; nothing here runs live.

Usage: .venv/bin/python python/research_swing_robust.py [data/bars5_4y.npz] [data/research_swing_robust.json]

Background (research_swing.py): base/1d/hourly/q98/fixed 5-session hold made +6-9 bp/day on test, +3 to +7 vs random,
but the validation-ranked top config failed significance (p 0.19), so the edge may be luck. Here the live recipe is
replayed night by night instead of fitted once:

- refit:    every session (REFIT_EVERY = 1), as the nightly retrain does. After session d-1 closes, the window is the
            sessions within WINDOW_DAYS calendar days back to d-1 (retrain.py --days 365); split 60/20/20 like
            retrain.build: train = window sessions < a (labels look one session ahead, at most to session a), session a
            purged, validation = a+1 .. b-1 (labels at most to session b). The test fifth is not used. Ridge on the
            base 10 features from per-session moments (retrain.fit), lambda in 1..1000 by validation rank IC, entry
            threshold = the q quantile of validation scores at the decision slots. That model and threshold score
            session d only. Nothing at or after session d enters the fit (refit_plan; tests/test_research_swing_robust).
- policy:   the live Swing book exactly (retrain.simulate_swing / research_swing.sim): decisions at 09:45 .. 14:45 ET
            (retrain.SWING_DECISIONS), score of the bar ending at the slot, trade at the open of the next bar, top 5
            above the threshold at 10% of a constant book, sold at the first slot >= hold sessions after entry, carried
            overnight, one continuous book across refits (holdings survive a model swap), liquidated at the last close.
            The per-day threshold is applied by shifting each decision's scores (score - thr > 0), which keeps the
            ranking within a decision unchanged.
- random:   N_PERM same-policy books with scores shuffled across available names at every decision (= swing_random).
            "random" below is their mean; the permutation p is (1 + #books with mean net >= Swing's) / (1 + N_PERM).
- stitched: only sessions with a full trailing year are traded, so the out-of-sample curve starts a year in.
- report:   per half-year and calendar year: Swing / random / gap bp/day, SPY buy-and-hold bp/day, beta, beta-adjusted
            gap (gap - beta_gap * SPY); full period: block-bootstrap p of the gap (blocks 5 and 20), permutation p, hit
            rates, max drawdown, trades/day. Sensitivity grid hold 3/5/10 x entry q95/q98/q99 x cost 5/10 bp, not to
            pick a winner, only to see whether the live config sits on a knife-edge. Live 20-session outlook: every
            rolling 20-session window of the stitched curve, Swing vs ONE random book (what the dashboard compares).

Results (bars5_4y, 748 nightly refits, out-of-sample 2023-10-17..2026-10-12, 256 random books, ~80 s, peak RSS ~850 MB
mostly the bar load + research_data.build_S): Swing +3.9 bp/day, random +2.2, gap +1.7 (90% CI -0.8..+4.3; block p
0.12, block-20 p 0.15, permutation p 0.06); beta 0.52 vs random 0.43, beta-adjusted gap +1.0 (p 0.25), Swing's own
excess over beta x SPY -0.3 (SPY +8.2). The gap is negative in every half-year through 2025H1 (-0.4 to -3.8) and +5.4
to +6.8 from 2025H2 on: a recent regime, which is also the window research_swing.py tested on. Refit validation IC
median -0.007 (44% > 0), lambda flips between 1 and 1000. Grid: all 18 cells positive (+0.1..+2.5), none significant
by block bootstrap, the live cell is not a knife-edge but not special either. 20 live sessions vs one random book: gap
10-90% -13..+17 bp/day, P(gap > 0) 57%, P(it looks significant) 7%. Verdict: not shown to be real; mostly beta + noise.
"""
import datetime as dt, json, pathlib, sys, time, types
import numpy as np

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import intraday as I
import research_data as D
import research_swing as RS
import retrain as R
from research_pairs import block_boot_p

NB = RS.NB
NF = len(I.FEATURES)
DECISIONS = R.SWING_DECISIONS
WINDOW_DAYS = 365
REFIT_EVERY = 1
LAMBDAS = (1, 10, 100, 1000)
QS = {"q95": .95, "q98": R.SWING_Q, "q99": .99}
HOLDS = (3, R.SWING_HOLD, 10)
COSTS = {"5bp": 0.0005, "10bp": 0.0010}
LIVE = ("q98", R.SWING_HOLD, "5bp")
N_PERM = 256
LIVE_N = 20


# ---------------------------------------------------------------- data
def grids(dates, S):
    """Dense float32 grids: O open (day, bar, sym), F the 10 base features, last raw last close (day, sym), ff it
    forward-filled, close minute per session."""
    syms = list(I.UNIVERSE)
    nd, N = len(dates), len(syms)
    O = np.full((nd, NB, N), np.nan, np.float32)
    F = np.full((nd, NB, N, NF), np.nan, np.float32)
    last = np.full((nd, N), np.nan)
    close = np.zeros(nd, np.int32)
    for di, x in enumerate(dates):
        day = S[x]; close[di] = day["close"]
        for j, s in enumerate(syms):
            v = day["syms"].get(s)
            if v is None or not len(v["m"]):
                continue
            g = np.clip(v["m"] // 5, 0, NB - 1)
            O[di, g, j] = v["o"]; F[di, g, j] = v["F"]
            last[di, j] = v["c"][-1]
    F[~np.isfinite(O)] = np.nan
    ff = last.copy()
    for di in range(1, nd):
        m = ~np.isfinite(ff[di]); ff[di, m] = ff[di - 1, m]
    return syms, O, F, last, ff, close


def decision_tape(O, F, close):
    """Decision features DX (day, slot, sym, 10) of the bar ending at each slot, and the trade price DP (day, slot,
    sym) = the next bar's open; NaN where the slot is past close - 10 or a bar is missing."""
    nd, _, N = O.shape
    DX = np.full((nd, len(DECISIONS), N, NF), np.nan, np.float32)
    DP = np.full((nd, len(DECISIONS), N), np.nan, np.float32)
    for d in range(nd):
        for t, T in enumerate(R.swing_decisions(int(close[d]))):
            DX[d, t] = F[d, T // 5 - 1]; DP[d, t] = O[d, T // 5]
    return DX, DP


def label_rows(O, F, last, close):
    """Swing-label training rows (research_swing.labels "1d" = retrain.swing_label) in session order: X (rows, 10)
    float32, y, session index, plus per-session moments (n, sx, sxx, sxy, sy) as arrays over sessions."""
    nd = O.shape[0]
    Xs, ys, ds = [], [], []
    mn = np.zeros(nd); msx = np.zeros((nd, NF)); msxx = np.zeros((nd, NF, NF)); msxy = np.zeros((nd, NF)); msy = np.zeros(nd)
    mk5 = (np.arange(NB) + 1) * 5
    for d in range(nd - 1):
        e = np.full(O.shape[1:], np.nan); e[:-1] = O[d, 1:]
        y = last[d + 1][None, :] / e - 1
        y[~((mk5 >= 15) & (mk5 <= close[d] - 10))] = np.nan
        ok = np.isfinite(y) & np.all(np.isfinite(F[d]), -1)
        if not ok.any():
            continue
        X = F[d][ok]; yy = y[ok]; X64 = X.astype(np.float64)
        mn[d] = len(yy); msx[d] = X64.sum(0); msy[d] = yy.sum()
        msxx[d] = np.einsum("ni,nj->ij", X64, X64); msxy[d] = np.einsum("ni,n->i", X64, yy)
        Xs.append(X); ys.append(yy); ds.append(np.full(len(yy), d, np.int32))
    return (np.concatenate(Xs), np.concatenate(ys), np.concatenate(ds)), (mn, msx, msxx, msxy, msy)


# ---------------------------------------------------------------- walk-forward
def refit_plan(dates, d, window_days=WINDOW_DAYS):
    """The nightly retrain run after session d-1, as session index ranges into `dates`: (train_lo, train_hi) half-open
    training sessions, (val_lo, val_hi) validation sessions, or None when the window is not a full year. Training
    labels of session i look at session i+1, so the latest session touched is val_hi (<= d - 1)."""
    if d < 1:
        return None
    end = dt.date.fromisoformat(dates[d - 1])
    start = (end - dt.timedelta(days=window_days)).isoformat()
    if dates[0] > start:
        return None
    w0 = next(i for i in range(d) if dates[i] > start)
    n = d - w0
    a, b = int(n * .6), int(n * .8)
    if a < 2 or b - a < 3:
        return None
    return (w0, w0 + a), (w0 + a + 1, w0 + b)


def fit_window(plan, rows, mom, DX, DP, qs=QS, lambdas=LAMBDAS):
    """retrain.train_swing on one plan: (model, val_ic, {q: threshold})."""
    (t0, t1), (v0, v1) = plan
    X, y, rd = rows
    mn, msx, msxx, msxy, msy = mom
    M = types.SimpleNamespace(n=mn[t0:t1].sum(), sx=msx[t0:t1].sum(0), sxx=msxx[t0:t1].sum(0), sxy=msxy[t0:t1].sum(0),
                              sy=msy[t0:t1].sum())
    lo, hi = np.searchsorted(rd, v0), np.searchsorted(rd, v1)
    Xv, rv = X[lo:hi].astype(np.float64), R.ranks(y[lo:hi])
    best = None
    for lam in lambdas:
        m = R.fit(M, lam)
        ic = R.rank_ic(I.score(m, Xv), rv)
        if best is None or ic > best[1]:
            best = (lam, ic, m)
    lam, ic, m = best
    dx, dp = DX[v0:v1].reshape(-1, NF), DP[v0:v1].reshape(-1)
    ok = np.all(np.isfinite(dx), -1) & np.isfinite(dp)
    vs = I.score(m, dx[ok].astype(np.float64))
    return m, ic, {k: float(np.quantile(vs, q)) for k, q in qs.items()}


def walk_forward(dates, rows, mom, DX, DP, every=REFIT_EVERY, qs=QS, log=None):
    """Scores SC (day, slot, sym) float32 and thresholds {q: (day,)} for every tradable session d, each from the model
    of the latest refit at r <= d (fitted with refit_plan(dates, r)); NaN before the first full-year window.
    Returns (SC, THR, first traded session, refit log)."""
    nd = len(dates)
    SC = np.full(DP.shape, np.nan, np.float32)
    THR = {k: np.full(nd, np.nan) for k in qs}
    first, cur, info = None, None, []
    for d in range(nd):
        plan = refit_plan(dates, d)
        if plan is None:
            continue
        if first is None:
            first = d
        if cur is None or (d - first) % every == 0:
            m, ic, thr = fit_window(plan, rows, mom, DX, DP, qs)
            cur = (m, thr)
            info.append({"session": dates[d], "train": [dates[plan[0][0]], dates[plan[0][1] - 1]],
                         "val": [dates[plan[1][0]], dates[plan[1][1] - 1]], "ridge": m["ridge"], "val_ic": ic, **thr})
            if log and len(info) % 100 == 0:
                log(f"refit {len(info)} ({dates[d]})")
        m, thr = cur
        x = DX[d].reshape(-1, NF)
        ok = np.all(np.isfinite(x), -1)
        s = np.full(len(x), np.nan)
        s[ok] = I.score(m, x[ok].astype(np.float64))
        SC[d] = s.reshape(DP.shape[1:])
        for k in qs:
            THR[k][d] = thr[k]
    return SC, THR, first, info


def tape(SC, THR, DP, days):
    """research_swing.sim inputs for consecutive sessions `days`: score minus that session's threshold (enter at 0),
    price, local step day. Slots with no tradable price anywhere are dropped."""
    sc, op, sd = [], [], []
    for li, d in enumerate(days):
        for t in range(DP.shape[1]):
            if np.isfinite(DP[d, t]).any():
                sc.append(SC[d, t] - THR[d]); op.append(DP[d, t]); sd.append(li)
    return np.array(sc, np.float64), np.array(op, np.float64), np.array(sd)


def model_trades(sc, op, sd, cl_end, hold, enter=0.0, pos=I.POSITIONS, w=I.WEIGHT):
    """The model book alone (research_swing.sim row 0 with keep = inf, min = max = hold), keeping each round trip:
    (daily gross (ndays,), per-trade gross returns, entries per day). For the hit rate; the test checks it matches sim."""
    ndays, N = cl_end.shape
    held = {}  # j -> [shares, entry day, mark, entry price]
    gross, ent, trades, i = np.zeros(ndays), np.zeros(ndays), [], 0
    for d in range(ndays):
        while i < len(sd) and sd[i] == d:
            s, px = sc[i], op[i]
            avail = np.isfinite(s) & np.isfinite(px)
            for j, h in held.items():
                if np.isfinite(px[j]):
                    gross[d] += h[0] * (px[j] - h[2]); h[2] = px[j]
            exits = [j for j, h in held.items() if avail[j] and d - h[1] >= hold]
            for j in exits:
                h = held.pop(j); trades.append(px[j] / h[3] - 1)
            Sv = np.where(avail, s, -np.inf)
            order = np.argsort(-Sv, kind="stable")[:pos]
            for j in order:
                if Sv[j] > enter and j not in held and j not in exits and len(held) < pos:
                    held[j] = [w / px[j], d, px[j], px[j]]; ent[d] += 1
            i += 1
        for j, h in held.items():
            if np.isfinite(cl_end[d, j]):
                gross[d] += h[0] * (cl_end[d, j] - h[2]); h[2] = cl_end[d, j]
    trades += [h[2] / h[3] - 1 for h in held.values()]
    return gross, np.array(trades), ent


# ---------------------------------------------------------------- evaluation
def beta_of(r, m):
    v = m.var()
    return float(np.cov(r, m)[0, 1] / v) if v > 0 and len(r) > 2 else 0.0


def max_dd(x):
    """Max drawdown of the cumulative sum (constant book: % of book when x is a daily fraction)."""
    c = np.cumsum(x)
    return float((np.maximum.accumulate(np.r_[0.0, c]) - np.r_[0.0, c]).max())


def period_stats(net, spy, trades, sl):
    r, rnd, s = net[0, sl], net[1:, sl].mean(0), spy[sl]
    gap = r - rnd
    bg = beta_of(gap, s)
    return {"days": int(len(r)), "swing_bp": float(r.mean() * 1e4), "random_bp": float(rnd.mean() * 1e4),
            "gap_bp": float(gap.mean() * 1e4), "spy_bp": float(s.mean() * 1e4), "spy_total_pct": float((np.prod(1 + s) - 1) * 100),
            "beta": beta_of(r, s), "random_beta": beta_of(rnd, s), "gap_beta": bg,
            "beta_adj_gap_bp": float((gap - bg * s).mean() * 1e4), "swing_excess_bp": float((r - beta_of(r, s) * s).mean() * 1e4),
            "p_gap": block_boot_p(gap), "trades_per_day": float(trades[sl].sum() / max(len(r), 1))}


def run(tp, cl, hold, n_perm, seed):
    """Swing + n_perm random books on one tape: gross, turnover, exposure, trades (B,) and model entries per day."""
    sc, op, sd = tp
    g, tu, ex, tr = RS.sim(sc, op, sd, cl, 0.0, np.inf, hold, hold, n_perm, seed=seed)
    return g, tu, ex, tr


def perm_p(net):
    m = net.mean(1)
    return float((1 + (m[1:] >= m[0]).sum()) / len(m))


def live_outlook(net, n=LIVE_N):
    """Rolling n-session windows, Swing vs each single random book: the spread of the gap a live comparison sees."""
    diff = net[0][None, :] - net[1:]                       # (books, days)
    c = np.cumsum(np.pad(diff, ((0, 0), (1, 0))), 1)
    g = (c[:, n:] - c[:, :-n]) / n                          # (books, windows) mean gap
    c2 = np.cumsum(np.pad(diff ** 2, ((0, 0), (1, 0))), 1)
    var = ((c2[:, n:] - c2[:, :-n]) / n - g ** 2) * n / (n - 1)
    t = g / np.sqrt(np.maximum(var, 1e-18) / n)
    q = np.quantile(g, [.1, .25, .5, .75, .9]) * 1e4
    return {"sessions": n, "windows": int(g.shape[1]), "random_books": int(g.shape[0]),
            "gap_bp_q10_q25_q50_q75_q90": [float(x) for x in q], "p_gap_positive": float((g > 0).mean()),
            "p_looks_significant": float((t > 1.729).mean()),   # one-sided 5%, t with 19 df
            "sd_gap_bp": float(g.std() * 1e4)}


def boot_ci(x, n=4000, block=5, seed=1, lo=.05, hi=.95):
    rng = np.random.default_rng(seed)
    T = len(x); nb = int(np.ceil(T / block))
    st = rng.integers(0, T, size=(n, nb))
    idx = ((st[:, :, None] + np.arange(block)) % T).reshape(n, -1)[:, :T]
    m = x[idx].mean(1)
    return [float(np.quantile(m, lo)), float(np.quantile(m, hi))]


def halves(dates, days):
    """{label: slice into the stitched days} by half-year and by calendar year."""
    keys_h = [f"{dates[d][:4]}H{1 if int(dates[d][5:7]) <= 6 else 2}" for d in days]
    keys_y = [dates[d][:4] for d in days]
    out = {}
    for keys in (keys_h, keys_y):
        for k in dict.fromkeys(keys):
            ix = [i for i, x in enumerate(keys) if x == k]
            out[k] = slice(ix[0], ix[-1] + 1)
    return out


def main():
    path = pathlib.Path(sys.argv[1] if len(sys.argv) > 1 else I.ROOT / "data/bars5_4y.npz")
    out_path = pathlib.Path(sys.argv[2] if len(sys.argv) > 2 else I.ROOT / "data/research_swing_robust.json")
    t0 = time.time()
    log = lambda msg: print(f"[{time.time() - t0:5.0f}s] {msg}  (peak rss {R.peak_rss_mb()} MB)", flush=True)
    bars = D.load(path, set(I.UNIVERSE)); dates, S, _, _, _ = D.build_S(bars); del bars
    syms, O, F, last, ff, close = grids(dates, S); del S
    nd = len(dates)
    log(f"{nd} sessions {dates[0]}..{dates[-1]}, {len(syms)} symbols")
    DX, DP = decision_tape(O, F, close)
    rows, mom = label_rows(O, F, last, close); del O, F
    log(f"{len(rows[1])} swing-label rows")
    SC, THR, first, info = walk_forward(dates, rows, mom, DX, DP, log=log); del rows, DX
    days = list(range(first, nd))
    log(f"{len(info)} refits; out-of-sample {dates[first]}..{dates[-1]} ({len(days)} sessions)")
    spy_j = syms.index("SPY")
    spy = (ff[first:, spy_j] / ff[first - 1:-1, spy_j] - 1)
    cl = ff[days]

    # ---- the live config, and the sensitivity grid
    grid, live = {}, None
    for qn in QS:
        tp = tape(SC, THR[qn], DP, days)
        for hold in HOLDS:
            g, tu, ex, tr = run(tp, cl, hold, N_PERM, seed=hold * 100 + int(QS[qn] * 100))
            for cn, c in COSTS.items():
                net = g - c * tu
                gap = net[0] - net[1:].mean(0)
                per = halves(dates, days)
                hs = [k for k in per if "H" in k]
                cell = {"swing_bp": float(net[0].mean() * 1e4), "random_bp": float(net[1:].mean() * 1e4), "gap_bp": float(gap.mean() * 1e4),
                        "p_boot": block_boot_p(gap), "p_perm": perm_p(net), "trades_per_day": float(tr[0] / len(days)),
                        "halves_gap_positive": f"{sum(gap[per[k]].mean() > 0 for k in hs)}/{len(hs)}",
                        "beta_adj_gap_bp": float((gap - beta_of(gap, spy) * spy).mean() * 1e4)}
                grid[f"{qn}/hold{hold}/{cn}"] = cell
                if (qn, hold, cn) == LIVE:
                    live = (g, tu, ex, tr, net, tp)
            log(f"grid {qn} hold {hold} done")

    g, tu, ex, tr, net, tp = live
    cost = COSTS[LIVE[2]]
    gap = net[0] - net[1:].mean(0)
    mg, mtr, ent = model_trades(*tp, cl, LIVE[1])   # the model book replayed alone: round trips and entries per day
    assert np.allclose(mg, g[0]), "model_trades disagrees with research_swing.sim"
    assert int(ent.sum()) == int(tr[0])
    per = halves(dates, days)
    periods = {k: period_stats(net, spy, ent, sl) for k, sl in per.items()}
    full = period_stats(net, spy, ent, slice(0, len(days)))
    full.update({"p_gap_block20": block_boot_p(gap, block=20), "p_perm": perm_p(net), "n_perm": N_PERM,
                 "gap_ci90_bp": [x * 1e4 for x in boot_ci(gap)], "gap_ci90_bp_block20": [x * 1e4 for x in boot_ci(gap, block=20)],
                 "p_beta_adj_gap": block_boot_p(gap - full["gap_beta"] * spy),
                 "trades": int(tr[0]), "trade_hit_rate_net": float((mtr > 2 * cost).mean()), "trade_mean_net_bp": float((mtr.mean() - 2 * cost) * 1e4),
                 "day_hit_rate": float((net[0] > 0).mean()), "gap_day_hit_rate": float((gap > 0).mean()),
                 "max_dd_pct": max_dd(net[0]) * 100, "random_max_dd_pct": float(np.median([max_dd(x) for x in net[1:]]) * 100),
                 "spy_max_dd_pct": float((1 - np.exp(np.log1p(spy).cumsum()) / np.maximum.accumulate(np.exp(np.log1p(spy).cumsum()))).max() * 100),
                 "gap_max_dd_pct": max_dd(gap) * 100, "exposure": float(ex[0].mean()), "random_exposure": float(ex[1:].mean()),
                 "sharpe": float(net[0].mean() / net[0].std() * np.sqrt(252))})
    outlook = live_outlook(net)
    refit_ic = np.array([r["val_ic"] for r in info])
    lam = {str(l): int(sum(r["ridge"] == l for r in info)) for l in LAMBDAS}

    # ---- report
    print(f"\nWALK-FORWARD SWING (nightly refit on a trailing {WINDOW_DAYS}-day window, 60/20/20 like retrain.py; "
          f"{len(info)} refits; out-of-sample {dates[first]}..{dates[-1]}, {len(days)} sessions; {N_PERM} random books)")
    print(f"refit validation IC: median {np.median(refit_ic):+.4f}, {np.mean(refit_ic > 0) * 100:.0f}% > 0; lambda picks {lam}")
    print(f"\nLive config q98 / hold 5 / 5 bp, bp/day:\n{'period':7s} {'days':>4s} {'swing':>6s} {'random':>6s} {'gap':>6s} {'p':>4s} "
          f"{'SPY':>6s} {'beta':>5s} {'rbeta':>5s} {'bAdjGap':>7s} {'tr/d':>4s}")
    for k, v in list(periods.items()) + [("FULL", full)]:
        print(f"{k:7s} {v['days']:4d} {v['swing_bp']:6.2f} {v['random_bp']:6.2f} {v['gap_bp']:6.2f} {v['p_gap']:4.2f} "
              f"{v['spy_bp']:6.2f} {v['beta']:5.2f} {v['random_beta']:5.2f} {v['beta_adj_gap_bp']:7.2f} {v['trades_per_day']:4.2f}")
    f = full
    print(f"\nfull: gap {f['gap_bp']:+.2f} bp/day (90% CI {f['gap_ci90_bp'][0]:+.2f}..{f['gap_ci90_bp'][1]:+.2f}; block-20 "
          f"{f['gap_ci90_bp_block20'][0]:+.2f}..{f['gap_ci90_bp_block20'][1]:+.2f}); p block5 {f['p_gap']:.3f}, block20 {f['p_gap_block20']:.3f}, "
          f"permutation {f['p_perm']:.3f}; beta-adjusted gap {f['beta_adj_gap_bp']:+.2f} (p {f['p_beta_adj_gap']:.3f}); "
          f"Swing excess over its own beta {f['swing_excess_bp']:+.2f}")
    print(f"      trades {f['trades']} ({f['trades_per_day']:.2f}/day), trade hit rate net {f['trade_hit_rate_net'] * 100:.1f}% "
          f"(mean {f['trade_mean_net_bp']:+.1f} bp/trade), day hit {f['day_hit_rate'] * 100:.1f}%, gap-day hit {f['gap_day_hit_rate'] * 100:.1f}%; "
          f"max DD {f['max_dd_pct']:.2f}% of book (random median {f['random_max_dd_pct']:.2f}%, SPY {f['spy_max_dd_pct']:.1f}%), "
          f"exposure {f['exposure']:.2f} vs random {f['random_exposure']:.2f}, Sharpe {f['sharpe']:.2f}")
    o = outlook
    print(f"\nlive outlook, {o['sessions']} sessions vs ONE random book ({o['windows']} windows x {o['random_books']} books): gap quantiles "
          f"10/25/50/75/90% = {' / '.join(f'{x:+.1f}' for x in o['gap_bp_q10_q25_q50_q75_q90'])} bp/day; "
          f"P(gap > 0) {o['p_gap_positive'] * 100:.0f}%, P(looks significant, t > 1.73) {o['p_looks_significant'] * 100:.0f}%")
    print(f"\nSensitivity (NOT for picking; is the live cell a knife-edge?). gap bp/day [p_boot / p_perm, half-years with gap > 0]:")
    print(f"{'':10s} " + " ".join(f"{f'hold {h}':>27s}" for h in HOLDS))
    for cn in COSTS:
        for qn in QS:
            cells = [grid[f"{qn}/hold{h}/{cn}"] for h in HOLDS]
            print(f"{qn} {cn:5s}  " + " ".join(f"{c['gap_bp']:+6.2f} [{c['p_boot']:.2f}/{c['p_perm']:.2f}, {c['halves_gap_positive']:>4s}] {c['trades_per_day']:4.2f}/d" for c in cells))
    out = {"generated_by": "python/research_swing_robust.py", "data": path.name, "sessions": nd, "out_of_sample": [dates[first], dates[-1]],
           "oos_sessions": len(days), "refit_every_sessions": REFIT_EVERY, "window_days": WINDOW_DAYS, "split": "60/20/20 like retrain.py",
           "n_perm": N_PERM, "live_config": {"entry": LIVE[0], "hold": LIVE[1], "cost": LIVE[2]}, "full": full, "periods": periods,
           "live_outlook_20": outlook, "sensitivity": grid, "refit_val_ic_median": float(np.median(refit_ic)),
           "refit_val_ic_pos_frac": float(np.mean(refit_ic > 0)), "lambda_picks": lam,
           "refits": info[::20], "runtime_s": round(time.time() - t0), "peak_rss_mb": R.peak_rss_mb()}
    out_path.write_text(json.dumps(out, indent=1))
    log(f"wrote {out_path}")


if __name__ == "__main__":
    main()
