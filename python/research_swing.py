"""Offline: does holding across days (swing, 1-10 sessions) let the intraday ridge's edge over random survive costs?
Research only; nothing here runs live.

Usage: .venv/bin/python python/research_swing.py [data/bars5_4y.npz] [out.json]

Background (research_costs.py): trading less helps (hourly, q99.5 entry, keep > 0, 90-min hold: +2.5/+0.9 bp/day
val/test vs live -6/-11) but nothing was significant (p 0.22). Here positions carry overnight instead of flattening at
15:50, so cost is paid only on turnover and overnight gaps land in P&L (marks run close-to-close; the next morning's
first decision trades at that bar's open).

- models:   the live ridge recipe (z-scored features, lambda in 1..1e4 by validation rank IC), trained on the first 60%
            of sessions, labels from the entry bar's open (bar after the scored bar) to: +60 min open, today's close,
            or the close 1, 2, 3, 4, 5 sessions later. Feature sets: base 10; + calendar 4; + calendar + daily 6
            (ret_1d, ret_5d, ret_20d, vol_20d, rel_5d vs SPY from prior sessions' closes, ret_today from today's
            first open to the scored bar's close). All features use only bars closed by the decision.
            Train rows end 6 sessions before validation, validation-IC rows end 6 sessions before test (purge >= the
            5-day label).
- policy:   long-only, at most 5 names at a fixed 10% of a constant book each (no compounding, so net = gross -
            cost x turnover exactly). Each decision: rank available names by score; the top 5 with score > enter are
            entry candidates. A holding exits when it has been held max_hold sessions (forced), or when it has been
            held at least min_hold sessions AND is out of the ranked set AND score <= keep. A forced exit cannot re-enter
            on the same decision. Sessions held = session index now - session index at entry (an entry at 15:15 can
            exit next morning with min_hold 1). Open books are liquidated at the last close of the split.
- grid:     decision freq (hourly 09:45..15:45, open 09:45, close 15:50) x entry quantile of validation scores at
            that freq's decisions (q90 / q98 / q99.5) x keep (enter/2, 0, none=hold to max) x min_hold 1..5 x
            max_hold (= min_hold or 10; keep=none only uses max = min, a fixed hold).
- costs:    5 bp per side (the research bar) and 2 bp (IOC-limit fill improvement). Long only, no borrow.
- random:   same policy with scores permuted across available names at every decision (8 seeds screening, 32 finalists).
- market:   SPY buy-and-hold close-to-close over each split; book average end-of-day exposure; OLS beta of book daily
            returns on SPY and the beta-adjusted excess mean(r - beta * spy) with its block-bootstrap p.
Discipline: ranked on VALIDATION net bp/day only (>= 50 val trades), top 6 then reported on test. Pass bar: positive
after costs on val and test, beats its random book on both, test gap p < 0.05 (block bootstrap), >= 50 test trades.
"""
import datetime as dt, itertools, json, pathlib, sys, time
import numpy as np

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import intraday as I
import research_data as D
import research_features as RF
from research_pairs import block_boot_p

NB = 78
POS, W = I.POSITIONS, I.WEIGHT
COSTS = {"5bp": 0.0005, "2bp": 0.0002}
SEEDS_SCREEN, SEEDS_FINAL, FINALISTS = 8, 32, 6
CAL = [3, 4, 5, 6]  # calendar columns inside v["E"], see research_features.FAMILIES
DAILY = ["ret_1d", "ret_5d", "ret_20d", "vol_20d", "rel_5d", "ret_today"]
FEATSETS = {"base": list(range(10)), "calendar": list(range(14)), "daily": list(range(20))}
HORIZONS = ["60m", "close", "1d", "2d", "3d", "4d", "5d"]
PURGE = 6
LAMBDAS = [1, 10, 100, 1000, 10000]


# ---------------------------------------------------------------- simulator (pure numpy; unit-tested on a synthetic tape)
def sim(sc, op, step_day, cl_end, enter, keep, min_hold, max_hold, n_random=0, seed=0, model=True, pos=POS, w=W):
    """Swing book over one split. sc, op: (steps, N) score and entry/exit price (open of the bar after the scored bar)
    at each decision, NaN when unavailable; step_day: (steps,) session index 0..ndays-1, non-decreasing;
    cl_end: (ndays, N) last close of each session (forward-filled). Books: row 0 the model (if model), then n_random
    books with scores permuted across available names at each decision. Units: fraction of a constant book.
    Returns gross (B, ndays) daily P&L before costs, turn (B, ndays) traded notional, expo (B, ndays) end-of-day
    held value, trades (B,) entries."""
    steps, N = sc.shape
    ndays = cl_end.shape[0]
    B = int(model) + n_random
    rng = np.random.default_rng(seed)
    sh, mark = np.zeros((B, N)), np.zeros((B, N))
    d0 = np.zeros((B, N), np.int64)
    gross, turn, expo = np.zeros((B, ndays)), np.zeros((B, ndays)), np.zeros((B, ndays))
    trades = np.zeros(B, np.int64)
    ar = np.arange(N)
    i = 0
    for d in range(ndays):
        while i < steps and step_day[i] == d:
            s_raw, px = sc[i], op[i]
            pok = np.isfinite(px)
            avail = np.isfinite(s_raw) & pok
            S = np.full((B, N), -np.inf)
            if model:
                S[0, avail] = s_raw[avail]
            if n_random and avail.any():
                vals = s_raw[avail]
                S[int(model):, avail] = rng.permuted(np.broadcast_to(vals, (n_random, len(vals))), axis=1)
            held = sh > 0
            # mark to the decision price
            if pok.any():
                pxp = np.where(pok, px, 0.0)
                gross[:, d] += np.where(held & pok, sh * (pxp - mark), 0.0).sum(1)
                mark = np.where(held & pok, pxp, mark)
            order = np.argsort(-S, axis=1, kind="stable")
            rk = np.empty_like(order)
            np.put_along_axis(rk, order, np.broadcast_to(ar, (B, N)), axis=1)
            ranked = (rk < pos) & (S > enter)
            age = d - d0
            ex = held & avail[None, :] & ((age >= max_hold) | (~ranked & (age >= min_hold) & (S <= keep)))
            if ex.any():
                turn[:, d] += np.where(ex, sh * np.where(pok, px, 0.0), 0.0).sum(1)
                sh = np.where(ex, 0.0, sh)
            free = pos - (sh > 0).sum(1)
            cand = ranked & (sh == 0) & ~ex
            cs = np.take_along_axis(cand, order, axis=1)
            take_sorted = cs & (np.cumsum(cs, axis=1) <= free[:, None])
            new = np.zeros((B, N), bool)
            np.put_along_axis(new, order, take_sorted, axis=1)
            if new.any():
                pxp = np.where(pok, px, 1.0)
                sh = np.where(new, w / pxp, sh)
                mark = np.where(new, pxp, mark)
                d0 = np.where(new, d, d0)
                k = new.sum(1)
                turn[:, d] += w * k
                trades += k
            i += 1
        held = sh > 0
        c = cl_end[d]
        cok = np.isfinite(c)
        cp = np.where(cok, c, 0.0)
        gross[:, d] += np.where(held & cok, sh * (cp - mark), 0.0).sum(1)
        mark = np.where(held & cok, cp, mark)
        expo[:, d] = np.where(held, sh * mark, 0.0).sum(1)
    turn[:, -1] += np.where(sh > 0, sh * mark, 0.0).sum(1)  # liquidate at the last close
    return gross, turn, expo, trades


# ---------------------------------------------------------------- data
def grids(dates, S):
    """Dense (day, bar, sym) arrays: O open, C close, F the 10 live features + 4 calendar + 6 daily, close minute."""
    syms = list(I.UNIVERSE)
    nd, N = len(dates), len(syms)
    O = np.full((nd, NB, N), np.nan); C = np.full((nd, NB, N), np.nan)
    F = np.full((nd, NB, N, 20), np.nan, np.float32)
    close = np.zeros(nd, np.int32)
    for di, x in enumerate(dates):
        day = S[x]; close[di] = day["close"]
        for j, s in enumerate(syms):
            v = day["syms"].get(s)
            if v is None:
                continue
            g = np.clip(v["m"] // 5, 0, NB - 1)
            O[di, g, j] = v["o"]; C[di, g, j] = v["c"]
            F[di, g, j, :10] = v["F"]; F[di, g, j, 10:14] = v["E"][:, CAL]
    # last close of each session (raw, NaN if no bars) and forward-filled
    last = np.full((nd, N), np.nan)
    for di in range(nd):
        for j in range(N):
            col = C[di, :, j]; ok = np.flatnonzero(np.isfinite(col))
            if len(ok):
                last[di, j] = col[ok[-1]]
    ff = last.copy()
    for di in range(1, nd):
        m = ~np.isfinite(ff[di]); ff[di, m] = ff[di - 1, m]
    # daily features from prior sessions only
    lr = np.vstack([np.full((1, N), np.nan), ff[1:] / ff[:-1] - 1])            # ret of session d (close d-1 -> d)
    def lag_ret(k):                                                             # close d-1 vs close d-1-k
        out = np.full((nd, N), np.nan)
        out[1 + k:] = ff[k:-1] / ff[:-1 - k] - 1
        return out
    r1, r5, r20 = lag_ret(1), lag_ret(5), lag_ret(20)
    vol = np.full((nd, N), np.nan)
    for di in range(21, nd):
        vol[di] = np.nanstd(lr[di - 20:di], axis=0)
    spy = syms.index("SPY")
    rel5 = r5 - r5[:, [spy]]
    daily = np.nan_to_num(np.stack([r1, r5, r20, vol, rel5], -1), nan=0.0)
    F[:, :, :, 14:19] = np.clip(daily, -1, 1)[:, None, :, :]
    first = np.full((nd, N), np.nan)
    for di in range(nd):
        for j in range(N):
            col = O[di, :, j]; ok = np.flatnonzero(np.isfinite(col))
            if len(ok):
                first[di, j] = col[ok[0]]
    F[:, :, :, 19] = C / first[:, None, :] - 1
    F[~np.isfinite(O)] = np.nan
    return syms, O, C, F, close, last, ff


def labels(O, last, close, h):
    """Labels for every (day, bar k, sym): entry at O[d, k+1]; NaN when unavailable or outside the decision window."""
    nd = O.shape[0]
    Y = np.full(O.shape, np.nan)
    e = np.full(O.shape, np.nan); e[:, :-1] = O[:, 1:]
    mk5 = (np.arange(NB) + 1) * 5                                    # entry minute of bar k's successor
    if h == "60m":
        x = np.full(O.shape, np.nan); x[:, :-13] = O[:, 13:]
        win = (mk5[None, :] >= 15) & (mk5[None, :] <= close[:, None] - 45)
    else:
        n = 0 if h == "close" else int(h[0])
        x = np.full(O.shape, np.nan)
        x[:nd - n] = last[n:][:, None, :]
        win = (mk5[None, :] >= 15) & (mk5[None, :] <= close[:, None] - 10)
    Y = x / e - 1
    Y[~win] = np.nan
    return Y


def fit_lambdas(X, y, tr, va, lams):
    """I.fit for several lambdas from one Gram matrix; returns [(lam, val_ic, model)]."""
    Xt = X[tr].astype(np.float64)
    mean, std = Xt.mean(0), Xt.std(0); std[std < 1e-12] = 1
    Z = np.column_stack([np.ones(len(Xt)), (Xt - mean) / std]); del Xt
    G, b = Z.T @ Z, Z.T @ y[tr]; del Z
    Xv = X[va].astype(np.float64)
    out = []
    for lam in lams:
        pen = np.eye(G.shape[0]) * lam; pen[0, 0] = 0
        coef = np.linalg.solve(G + pen, b)
        m = {"mean": mean.tolist(), "std": std.tolist(), "coef": coef.tolist(), "ridge": lam}
        out.append((lam, I.rank_ic(I.score(m, Xv), y[va]), m))
    return out


def steps_for(freq, days, close, SC, O):
    """Decision arrays for a split: score (steps, N), price (steps, N), step_day (local index)."""
    sc, op, sd = [], [], []
    for li, d in enumerate(days):
        cm = int(close[d])
        Ts = list(range(15, cm - 10 + 1, 60)) if freq == "hourly" else [15] if freq == "open" else [cm - 10]
        for T in Ts:
            sc.append(SC[d, T // 5 - 1]); op.append(O[d, T // 5]); sd.append(li)
    return np.array(sc), np.array(op), np.array(sd)


# ---------------------------------------------------------------- evaluation
def stats(gross, turn, expo, trades, spy, cost, ndays):
    net = gross - cost * turn
    r, rnd = net[0], net[1:].mean(0)
    gap = r - rnd
    vs = spy.var()
    beta = float(np.cov(r, spy)[0, 1] / vs) if vs > 0 else 0.0
    exc = r - beta * spy
    return {"bp_day": float(r.mean() * 1e4), "random_bp_day": float(rnd.mean() * 1e4), "gap_bp": float(gap.mean() * 1e4),
            "p_gap": block_boot_p(gap), "trades": int(trades[0]), "trades_per_day": float(trades[0] / ndays),
            "random_trades_per_day": float(trades[1:].mean() / ndays), "exposure": float(expo[0].mean()),
            "random_exposure": float(expo[1:].mean()), "beta": beta, "beta_excess_bp": float(exc.mean() * 1e4),
            "p_excess": block_boot_p(exc), "spy_bh_bp_day": float(spy.mean() * 1e4),
            "sharpe": float(r.mean() / r.std() * np.sqrt(252)) if r.std() > 0 else 0.0}


def passes(v, t):
    return bool(v["bp_day"] > 0 and t["bp_day"] > 0 and v["gap_bp"] > 0 and t["gap_bp"] > 0 and t["p_gap"] < 0.05 and t["trades"] >= 50)


def main():
    path = pathlib.Path(sys.argv[1] if len(sys.argv) > 1 else I.ROOT / "data/bars5_4y.npz")
    out_path = pathlib.Path(sys.argv[2] if len(sys.argv) > 2 else "research_swing.json")
    t0 = time.time()
    log = lambda msg: print(f"[{time.time() - t0:5.0f}s] {msg}", flush=True)
    bars = D.load(path, set(I.UNIVERSE)); dates, S, _, _, _ = D.build_S(bars); del bars
    RF.extra_features(dates, S)
    syms, O, C, F, close, last, ff = grids(dates, S); del S
    n = len(dates); a, b = int(n * .6), int(n * .8)
    val, test = list(range(a + 1, b)), list(range(b + 1, n))
    log(f"{n} sessions  train {dates[0]}..{dates[a - PURGE - 1]}  val {dates[val[0]]}..{dates[val[-1]]}  test {dates[test[0]]}..{dates[-1]}")
    spy_j = syms.index("SPY")
    spy_r = np.r_[np.nan, ff[1:, spy_j] / ff[:-1, spy_j] - 1]
    dix = np.broadcast_to(np.arange(n)[:, None, None], O.shape)
    tr_rows, va_rows, te_rows = dix < a - PURGE, (dix > a) & (dix < b - PURGE), dix > b

    # ---- models
    models, ics = {}, {}
    for h in HORIZONS:
        Y = labels(O, last, close, h)
        ok = np.isfinite(Y) & np.all(np.isfinite(F), -1)
        y = Y[ok]; Xall = F[ok]
        tr, va, te = tr_rows[ok], va_rows[ok], te_rows[ok]
        for fs, cols in FEATSETS.items():
            X = Xall[:, cols]
            lam, ic, m = max(fit_lambdas(X, y, tr, va, LAMBDAS), key=lambda r: r[1])
            tic = I.rank_ic(I.score(m, X[te].astype(np.float64)), y[te])
            # score every bar of val + test sessions
            SC = np.full(O.shape, np.nan, np.float32)
            for d in val + test:
                Fd = F[d][:, :, cols].reshape(-1, len(cols)).astype(np.float64)
                SC[d] = I.score(m, Fd).reshape(NB, len(syms))
            models[(fs, h)] = SC
            ics[f"{fs}/{h}"] = {"lambda": lam, "val_ic": ic, "test_ic": tic, "n_train": int(tr.sum())}
            log(f"model {fs:8s} {h:5s} lam={lam:<6g} valIC={ic:+.4f} testIC={tic:+.4f}")
        del Y, Xall, X, y
    del F, C

    # ---- decision tapes and the screening grid
    cl_val, cl_test = ff[val], ff[test]
    spy_val, spy_test = spy_r[val], spy_r[test]
    tapes, configs = {}, []
    for (fs, h), SC in models.items():
        for freq in ("hourly", "open", "close"):
            tv = steps_for(freq, val, close, SC, O); tt = steps_for(freq, test, close, SC, O)
            tapes[(fs, h, freq)] = (tv, tt)
            vs = tv[0][np.isfinite(tv[0]) & np.isfinite(tv[1])]
            for qn, q in (("q90", .90), ("q98", .98), ("q995", .995)):
                e = float(np.quantile(vs, q))
                for kp in ("half", "zero", "none"):
                    keep = e / 2 if kp == "half" else 0.0 if kp == "zero" else np.inf
                    for mh in range(1, 6):
                        for mx in ((mh,) if kp == "none" else (mh, 10)):
                            configs.append({"features": fs, "horizon": h, "freq": freq, "enter_rule": qn, "enter": e,
                                            "keep_rule": kp, "keep": keep, "min_hold": mh, "max_hold": mx})
    log(f"screening {len(configs)} configs on validation ({SEEDS_SCREEN} random seeds each)")
    for i, p in enumerate(configs):
        (sc, op, sd), _ = tapes[(p["features"], p["horizon"], p["freq"])]
        g, tu, ex, trd = sim(sc, op, sd, cl_val, p["enter"], p["keep"], p["min_hold"], p["max_hold"], SEEDS_SCREEN, seed=i)
        p["screen"] = {"trades": int(trd[0]), "exposure": float(ex[0].mean())}
        for cn, c in COSTS.items():
            net = g - c * tu
            p["screen"][cn] = {"bp_day": float(net[0].mean() * 1e4), "random_bp_day": float(net[1:].mean() * 1e4)}
        if i % 500 == 499:
            log(f"screened {i + 1}/{len(configs)}")

    # ---- finalists: rank on validation only, then test
    results = {}
    for rank_cost in COSTS:
        for crit in ("bp_day", "gap"):
            key = (lambda p: p["screen"][rank_cost]["bp_day"]) if crit == "bp_day" else \
                  (lambda p: p["screen"][rank_cost]["bp_day"] - p["screen"][rank_cost]["random_bp_day"])
            ranked = sorted((p for p in configs if p["screen"]["trades"] >= 50), key=lambda p: -key(p))
            fin = []
            for p in ranked[:FINALISTS]:
                (tv, tt) = tapes[(p["features"], p["horizon"], p["freq"])]
                row = {k: p[k] for k in ("features", "horizon", "freq", "enter_rule", "enter", "keep_rule", "min_hold", "max_hold")}
                for split, (sc, op, sd), cl, spy in (("val", tv, cl_val, spy_val), ("test", tt, cl_test, spy_test)):
                    g, tu, ex, trd = sim(sc, op, sd, cl, p["enter"], p["keep"], p["min_hold"], p["max_hold"], SEEDS_FINAL, seed=12345)
                    row[split] = {cn: stats(g, tu, ex, trd, spy, c, len(cl)) for cn, c in COSTS.items()}
                row["passes"] = {cn: passes(row["val"][cn], row["test"][cn]) for cn in COSTS}
                fin.append(row)
            results[f"rank_val_{crit}_{rank_cost}"] = fin
            log(f"finalists ranked by val {crit} @ {rank_cost} done")

    spy_bh = {"val": float(np.mean(spy_val) * 1e4), "test": float(np.mean(spy_test) * 1e4),
              "val_total_pct": float((np.prod(1 + spy_val) - 1) * 100), "test_total_pct": float((np.prod(1 + spy_test) - 1) * 100)}
    print(f"\nSPY buy-and-hold: val {spy_bh['val']:.2f} bp/day ({spy_bh['val_total_pct']:.1f}%)  test {spy_bh['test']:.2f} bp/day ({spy_bh['test_total_pct']:.1f}%)")
    print("Validation IC by feature set (rows) and label horizon (cols):")
    print("          " + " ".join(f"{h:>7s}" for h in HORIZONS))
    for fs in FEATSETS:
        print(f"{fs:9s} " + " ".join(f"{ics[f'{fs}/{h}']['val_ic']:+7.4f}" for h in HORIZONS))
    hdr = (f"{'feat':8s} {'hz':5s} {'freq':6s} {'ent':4s} {'keep':4s} {'mn':>2s} {'mx':>2s} | "
           f"{'val':>6s} {'rnd':>6s} {'gap':>6s} {'p':>4s} | {'test':>6s} {'rnd':>6s} {'gap':>6s} {'p':>4s} {'tr/d':>4s} {'n':>4s} "
           f"{'expo':>4s} {'beta':>4s} {'xs':>6s} {'p':>4s}")
    for name, fin in results.items():
        rc = name.split("_")[-1]
        print(f"\nTOP {FINALISTS} by {name.replace('_', ' ')} (numbers at {rc}; xs = beta-adjusted test excess bp/day):\n{hdr}")
        for r in fin:
            v, t = r["val"][rc], r["test"][rc]
            print(f"{r['features']:8s} {r['horizon']:5s} {r['freq']:6s} {r['enter_rule']:4s} {r['keep_rule']:4s} {r['min_hold']:2d} {r['max_hold']:2d} | "
                  f"{v['bp_day']:6.2f} {v['random_bp_day']:6.2f} {v['gap_bp']:6.2f} {v['p_gap']:4.2f} | "
                  f"{t['bp_day']:6.2f} {t['random_bp_day']:6.2f} {t['gap_bp']:6.2f} {t['p_gap']:4.2f} {t['trades_per_day']:4.2f} {t['trades']:4d} "
                  f"{t['exposure']:4.2f} {t['beta']:4.2f} {t['beta_excess_bp']:6.2f} {t['p_excess']:4.2f}  {'PASS' if r['passes'][rc] else 'fail'}")
    for c in configs:
        if not np.isfinite(c["keep"]):
            c["keep"] = None
    out_path.write_text(json.dumps({"sessions": n, "val": [dates[val[0]], dates[val[-1]]], "test": [dates[test[0]], dates[-1]],
                                    "spy_buy_hold": spy_bh, "ics": ics, "finalists": results, "configs": configs}, indent=1))
    log(f"wrote {out_path}")


if __name__ == "__main__":
    main()
