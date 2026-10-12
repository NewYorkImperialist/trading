"""Offline: stronger intraday models vs the live baseline (ridge, 10 features, 30-min target, policy d_half).
Research only; nothing here is used live.

Usage: DYLD_LIBRARY_PATH=<dir with libomp.dylib> .venv/bin/python python/research_ml.py [data.json] [out.json]
Compares ridge vs LightGBM, raw vs SPY-relative targets, 30/60/120-minute horizons, 10 vs 19 features.
"""
import json, pathlib, sys, time
import numpy as np

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import intraday as I

POS, W, COST, SLOT = I.POSITIONS, I.WEIGHT, I.COST, I.SLOT
SECTOR = {"AAPL": "XLK", "MSFT": "XLK", "NVDA": "XLK", "AMD": "XLK", "AVGO": "XLK", "AMZN": "XLY", "TSLA": "XLY",
          "META": "XLC", "GOOGL": "XLC", "NFLX": "XLC", "JPM": "XLF", "COST": "XLP", "LLY": "XLV", "UNH": "XLV", "XOM": "XLE"}
EXTRA = ["tod_open", "tod_lunch", "tod_close", "ret_60m", "ret_120m", "rv_60m", "prior_day_ret", "xs_rank_r30", "sector_r30"]
FEATS = I.FEATURES + EXTRA
HORIZONS = {6: "30m", 12: "60m", 24: "120m"}
SEEDS = [7, 11, 13]


def build(obj):
    """All bars of every symbol-session with 19 features, plus labelled samples per horizon and target."""
    raw = {s: I.by_session(v) for s, v in obj["bars"].items()}
    dates = sorted(set().union(*[set(r) for r in raw.values()]))
    cal = I.calendar_sessions(dates[0], dates[-1])
    dates = [d for d in dates if d in cal]
    S, rows, offset = {}, [], 0
    for di, d in enumerate(dates):
        prev_d = dates[di - 1] if di else None
        today = {s: r[d] for s, r in raw.items() if d in r}
        prev = {s: raw[s][prev_d] for s in today if prev_d and prev_d in raw[s]}
        feats = I.features_for(today, prev)
        close_min = I.et_minute(cal[d][1])
        day = {"close": close_min, "syms": {}}
        r30 = {s: (m, F[:, 2]) for s, (m, F) in feats.items()}
        # cross-sectional rank of ret_30m at each minute
        minute_vals = {}
        for s, (m, F) in feats.items():
            for k, mk in enumerate(m):
                minute_vals.setdefault(int(mk), []).append(F[k, 2])
        for s, (m, F) in feats.items():
            bars, pbars = today[s], prev.get(s) or []
            o = np.array([b["o"] for b in bars], float); c = np.array([b["c"] for b in bars], float)
            pc = np.array([b["c"] for b in pbars], float); po = np.array([b["o"] for b in pbars], float)
            n = len(c)
            tail = pc[-24:]
            allc = np.concatenate([tail, c]); idx = np.arange(n) + len(tail)
            ret = lambda k: allc[idx] / allc[np.maximum(idx - k, 0)] - 1
            lr = np.diff(np.log(allc), prepend=np.log(allc[0]))
            rv = np.array([lr[max(0, i - 11):i + 1].std() for i in idx])
            pdr = pc[-1] / po[0] - 1 if len(pc) and len(po) else 0.0
            xs = np.array([(np.array(minute_vals[int(mk)]) < F[k, 2]).mean() for k, mk in enumerate(m)])
            sec = SECTOR.get(s, "SPY")
            if sec in r30 and sec != s:
                sm, sr = r30[sec]
                j = np.searchsorted(sm, m, side="right") - 1
                sect = np.where(j >= 0, sr[np.maximum(j, 0)], 0.0)
            else:
                sect = F[:, 8]  # SPY ret_30m for ETFs
            tod = np.column_stack([(m < 60), (m >= 120) & (m < 240), (m >= 330)]).astype(float)
            Fx = np.column_stack([F, tod, ret(12), ret(24), rv, np.full(n, pdr), xs, sect]).astype(np.float32)
            at = {int(x): i for i, x in enumerate(m)}
            day["syms"][s] = {"m": m, "o": o, "c": c, "at": at, "off": offset, "n": n}
            rows.append(Fx); offset += n
        S[d] = day
    ALL = np.concatenate(rows)
    # Labelled samples: entry at the open after bar t, exit H bars later, inside the session.
    samples = {}
    for H in HORIZONS:
        X_idx, Yraw, Yrel, di_list = [], [], [], []
        for di, d in enumerate(dates):
            day = S[d]; spy = day["syms"].get("SPY")
            for s, v in day["syms"].items():
                for k, mk in enumerate(v["m"]):
                    e_min, x_min = int(mk) + 5, int(mk) + 5 * (H + 1)
                    if not (15 <= e_min <= day["close"] - 15 - 5 * H):
                        continue
                    e, x = v["at"].get(e_min), v["at"].get(x_min)
                    if e is None or x is None or spy is None:
                        continue
                    se, sx = spy["at"].get(e_min), spy["at"].get(x_min)
                    if se is None or sx is None:
                        continue
                    r = v["o"][x] / v["o"][e] - 1
                    X_idx.append(v["off"] + k); Yraw.append(r); Yrel.append(r - (spy["o"][sx] / spy["o"][se] - 1)); di_list.append(di)
        samples[H] = (np.array(X_idx), np.array(Yraw), np.array(Yrel), np.array(di_list))
    return dates, S, ALL, samples


def rank_ic(a, b):
    return I.rank_ic(a, b) if len(a) > 2 else float("nan")


def fit_ridge(X, y, Xv, yv):
    best = None
    for lam in [1, 10, 100, 1000, 10000]:
        m = I.fit(X, y, lam)
        ic = rank_ic(I.score(m, Xv), yv)
        if best is None or ic > best[1]:
            best = (lam, ic, m)
    m = best[2]
    return (lambda Z: I.score(m, Z)), {"kind": "ridge", "ridge": best[0], "val_ic_tune": best[1], "model": m}


def fit_lgbm(X, y, Xv, yv):
    import lightgbm as lgb
    lo, hi = np.quantile(y, [.01, .99])
    yt = np.clip(y, lo, hi)
    best = None
    for leaves in (15, 31):
        params = dict(objective="regression", learning_rate=0.05, num_leaves=leaves, min_data_in_leaf=1000, feature_fraction=0.8,
                      bagging_fraction=0.8, bagging_freq=1, lambda_l2=10.0, verbose=-1, num_threads=8, seed=1)
        bst = lgb.train(params, lgb.Dataset(X, yt), num_boost_round=300, valid_sets=[lgb.Dataset(Xv, np.clip(yv, lo, hi))],
                        callbacks=[lgb.early_stopping(30, verbose=False)])
        ic = rank_ic(bst.predict(Xv, num_iteration=bst.best_iteration), yv)
        if best is None or ic > best[1]:
            best = (leaves, ic, bst)
    bst = best[2]
    return (lambda Z: bst.predict(Z, num_iteration=bst.best_iteration)), {"kind": "lgbm", "num_leaves": best[0], "trees": int(bst.best_iteration), "val_ic_tune": best[1]}


def sim(dates, S, P, enter, keep, min_hold, short=None, shuffle_seed=None):
    """Policy d_half generalised: enter top-POS above `enter`; hold while top pick, score > keep, or within min_hold slots.
    short=(enter_s, keep_s) adds a mirrored short book (bottom-POS below enter_s). P: predictions for every bar row."""
    rng = np.random.default_rng(shuffle_seed) if shuffle_seed is not None else None
    eq, daily, trades = 100000.0, [], 0
    for d in dates:
        day = S[d]; close = day["close"]; notional = eq * W; pnl = 0.0
        books = {1: {}, -1: {}}  # side -> {sym: (entry, slots held)}

        def px(s, minute):
            v = day["syms"][s]; i = v["at"].get(minute)
            if i is not None:
                return v["o"][i]
            j = np.searchsorted(v["m"], minute) - 1
            return v["c"][j] if j >= 0 else None

        def close_pos(side, s, minute):
            nonlocal pnl, trades
            entry, _ = books[side].pop(s)
            r = side * (px(s, minute) / entry - 1)
            pnl += notional * r - notional * (1 + r) * COST
            trades += 1

        for T in range(15, close - 30 + 1, SLOT):
            avail = {}
            for s, v in day["syms"].items():
                k, e = v["at"].get(T - 5), v["at"].get(T)
                if k is not None and e is not None:
                    avail[s] = P[v["off"] + k]
            if rng is not None and avail:
                keys = list(avail); avail = dict(zip(keys, rng.permutation([avail[k] for k in keys])))
            order = sorted(avail.items(), key=lambda kv: -kv[1])
            sides = [(1, [s for s, x in order if x > enter][:POS], lambda x: x > keep)]
            if short:
                sides.append((-1, [s for s, x in reversed(order) if x < short[0]][:POS], lambda x, ks=short[1]: x < ks))
            for side, ranked, keeps in sides:
                book = books[side]
                for s in list(book):
                    e, nh = book[s]; book[s] = (e, nh + 1)
                    if s in ranked or nh + 1 <= min_hold or keeps(avail.get(s, -side * np.inf)):
                        continue
                    close_pos(side, s, T)
                for s in ranked:
                    if len(book) >= POS:
                        break
                    if s not in book and s not in books[-side]:
                        book[s] = (day["syms"][s]["o"][day["syms"][s]["at"][T]], 0)
                        pnl -= notional * COST
        for side in (1, -1):
            for s in list(books[side]):
                close_pos(side, s, close - 10)
        daily.append(pnl / eq); eq += pnl
    return np.array(daily), trades


def stats(daily, trades):
    out = I.summarize(daily)
    out["trades_per_day"] = trades / max(1, len(daily))
    return out


def evaluate(dates, S, ALL, samples, cfg, splits, rows_split):
    H, target, kind, nf = cfg
    X_idx, Yraw, Yrel, di = samples[H]
    Y = Yraw if target == "raw" else Yrel
    cols = slice(0, nf)
    tr, va, te = rows_split[H]
    Xtr, Xva = ALL[X_idx[tr], cols].astype(float), ALL[X_idx[va], cols].astype(float)
    pred, info = (fit_ridge if kind == "ridge" else fit_lgbm)(Xtr, Y[tr], Xva, Y[va])
    P = pred(ALL[:, cols].astype(float))
    thr = float(np.quantile(P[X_idx[va]], .95)); thr_s = float(np.quantile(P[X_idx[va]], .05))
    min_hold = H // 3
    res = {"cfg": {"horizon": HORIZONS[H], "target": target, "model": kind, "features": nf}, "fit": {k: v for k, v in info.items() if k != "model"},
           "threshold": thr}
    for name, ds, mask in [("validation", splits["validation"], va), ("test", splits["test"], te)]:
        out = {"ic_raw": rank_ic(P[X_idx[mask]], Yraw[mask]), "ic_target": rank_ic(P[X_idx[mask]], Y[mask])}
        for book, short in [("long", None), ("long_short", (thr_s, thr_s / 2))]:
            m = stats(*sim(ds, S, P, thr, thr / 2, min_hold, short))
            rnd = [stats(*sim(ds, S, P, thr, thr / 2, min_hold, short, shuffle_seed=sd)) for sd in SEEDS]
            out[book] = {"model": m, "random_mean_total_pct": float(np.mean([r["total_return_pct"] for r in rnd])),
                         "random_mean_daily_bp": float(np.mean([r["daily_mean_bp"] for r in rnd]))}
        res[name] = out
    return res, info


def main():
    data = pathlib.Path(sys.argv[1]) if len(sys.argv) > 1 else I.DATA
    out_path = pathlib.Path(sys.argv[2]) if len(sys.argv) > 2 else None
    t0 = time.time()
    obj = json.loads(data.read_text())
    dates, S, ALL, samples = build(obj)
    n = len(dates); a, b = int(n * .6), int(n * .8)
    splits = {"validation": dates[a + 1:b], "test": dates[b + 1:]}
    rows_split = {H: ((di < a), (di > a) & (di < b), (di > b)) for H, (_, _, _, di) in samples.items()}
    spy = {k: I.summarize(I.spy_intraday(ds, S)) for k, ds in splits.items()}
    print(f"data={data.name} sessions={n} rows={len(ALL)} val={splits['validation'][0]}..{splits['validation'][-1]} "
          f"test={splits['test'][0]}..{splits['test'][-1]} build={time.time()-t0:.0f}s", flush=True)
    configs = [(H, tgt, kind, nf) for H in HORIZONS for tgt in ("raw", "rel") for kind in ("ridge", "lgbm") for nf in (10, len(FEATS))]
    results, infos = [], {}
    for cfg in configs:
        t1 = time.time()
        r, info = evaluate(dates, S, ALL, samples, cfg, splits, rows_split)
        results.append(r); infos[cfg] = info
        v, t = r["validation"], r["test"]
        print(f"{HORIZONS[cfg[0]]:>4s} {cfg[1]:3s} {cfg[2]:5s} f{cfg[3]:2d} | IC v {v['ic_target']:+.4f} t {t['ic_target']:+.4f} | "
              f"long v {v['long']['model']['total_return_pct']:+6.2f}% (rnd {v['long']['random_mean_total_pct']:+6.2f}) "
              f"t {t['long']['model']['total_return_pct']:+6.2f}% (rnd {t['long']['random_mean_total_pct']:+6.2f}) tr/d {t['long']['model']['trades_per_day']:4.1f} | "
              f"LS v {v['long_short']['model']['total_return_pct']:+6.2f} t {t['long_short']['model']['total_return_pct']:+6.2f} [{time.time()-t1:.0f}s]", flush=True)
    summary = {"data": str(data), "sessions": n, "rows": int(len(ALL)), "splits": {k: [v[0], v[-1], len(v)] for k, v in splits.items()},
               "spy_intraday": spy, "features": FEATS, "results": results}
    if out_path:
        out_path.write_text(json.dumps(summary, indent=2, default=float))
    # Qualifying: net-positive and beats random on both splits (long-only, live-comparable)
    q = [r for r in results if all(r[s]["long"]["model"]["total_return_pct"] > 0 and r[s]["long"]["model"]["total_return_pct"] > r[s]["long"]["random_mean_total_pct"]
                                   for s in ("validation", "test"))]
    print("QUALIFYING:", [r["cfg"] for r in q])
    print("SPY intraday:", {k: round(v["total_return_pct"], 2) for k, v in spy.items()})
    return summary, infos, (dates, S, ALL, samples, splits, rows_split)


if __name__ == "__main__":
    main()
