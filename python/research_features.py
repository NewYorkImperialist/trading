"""Offline: do cheap extra features improve the live intraday ridge? Research only; nothing here runs live.

Usage: .venv/bin/python python/research_features.py [data/bars5_4y.npz] [out.json]

Families added to the live 10 features (all computed from bars that closed by the decision, like the live ones):
- volume:   rvol_cum (cumulative volume today vs the prior 20 sessions' average at the same time of day),
            vsurge (this bar's volume vs the prior 20 sessions at the same time), ret5_x_surge (ret_5m * min(vsurge, 5))
- calendar: dow_mon, dow_fri, tod_open (first hour), tod_close (last hour)
- range:    rng_rel (today's high-low range so far / the prior 20 sessions' average full-day range)
Same recipe as live: ridge on z-scored features, lambda by validation IC, threshold = 95th pct of validation scores,
policy d_half (top 5 above threshold, keep while score > thr/2, min hold 3 slots), 5 bp per side, 60/20/20 split.
Bar to pass: beat the base model AND the shuffled-random book on BOTH validation and test, with the test gap vs
random significant (block bootstrap p < 0.05), and positive after costs on both. Anything less is reported as a fail.
"""
import json, pathlib, sys, time
import numpy as np

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import intraday as I
import research_data as D
import research_intraday as RI
from research_pairs import block_boot_p

FAMILIES = {"volume": ["rvol_cum", "vsurge", "ret5_x_surge"], "calendar": ["dow_mon", "dow_fri", "tod_open", "tod_close"], "range": ["rng_rel"]}
SEEDS = 12
NB = 78


def extra_features(dates, S):
    """Adds v["E"] (float32, columns = all family features in FAMILIES order) to every symbol-session."""
    names = [f for fam in FAMILIES.values() for f in fam]
    hist_cv, hist_v, hist_rng = {}, {}, {}   # sym -> list of per-session grids / full-day ranges
    for x in dates:
        dow = __import__("datetime").date.fromisoformat(x).weekday()
        for s, v in S[x]["syms"].items():
            m, vol, h, l, c = v["m"], v["v"].astype(float), v["h"].astype(float), v["l"].astype(float), v["c"]
            g = np.clip(m // 5, 0, NB - 1)
            cv = np.cumsum(vol)
            grid_cv, grid_v = np.full(NB, np.nan), np.full(NB, np.nan)
            grid_cv[g] = cv; grid_v[g] = vol
            # forward-fill cumulative volume on the grid; missing bars have zero volume
            last = 0.0
            for k in range(NB):
                if np.isnan(grid_cv[k]):
                    grid_cv[k] = last
                if np.isnan(grid_v[k]):
                    grid_v[k] = 0.0
                last = grid_cv[k]
            hc, hv, hr = hist_cv.setdefault(s, []), hist_v.setdefault(s, []), hist_rng.setdefault(s, [])
            if len(hc) >= 5:
                mcv = np.mean(hc[-20:], axis=0)[g]; mv = np.mean(hv[-20:], axis=0)[g]
                rvol = np.where(mcv > 0, cv / np.where(mcv > 0, mcv, 1), 1.0)
                vs = np.where(mv > 0, vol / np.where(mv > 0, mv, 1), 1.0)
                ar = np.mean(hr[-20:])
            else:
                rvol, vs, ar = np.ones(len(m)), np.ones(len(m)), np.nan
            rvol, vs = np.clip(rvol, 0, 10), np.clip(vs, 0, 10)
            ret5 = v["F"][:, 0].astype(float)
            hi, lo = np.maximum.accumulate(h), np.minimum.accumulate(l)
            rng_rel = ((hi - lo) / c) / ar if np.isfinite(ar) and ar > 0 else np.ones(len(m))
            E = np.column_stack([rvol, vs, ret5 * np.minimum(vs, 5),
                                 np.full(len(m), dow == 0), np.full(len(m), dow == 4), m < 60, m >= 330,
                                 np.clip(rng_rel, 0, 10)]).astype(np.float32)
            v["E"] = E
            hc.append(grid_cv); hv.append(grid_v); hr.append(float((h.max() - l.min()) / c[-1]))
    return names


def samples(dates, S, cols):
    """Labelled samples (30-minute forward return), using base features + chosen extra columns."""
    Xs, Ys, di_list = [], [], []
    for di, x in enumerate(dates):
        day = S[x]; close = day["close"]
        for s, v in day["syms"].items():
            m, at = v["m"], v["at"]
            rows, ys = [], []
            for k, mk in enumerate(m):
                e, ex = at.get(int(mk) + 5), at.get(int(mk) + 5 * (I.HORIZON + 1))
                if e is None or ex is None or not (15 <= mk + 5 <= close - 45):
                    continue
                rows.append(k); ys.append(v["o"][ex] / v["o"][e] - 1)
            if rows:
                F = v["F"][rows] if not cols else np.column_stack([v["F"][rows], v["E"][rows][:, cols]])
                Xs.append(F.astype(np.float64)); Ys.append(np.array(ys)); di_list.append(np.full(len(rows), di))
    return np.concatenate(Xs), np.concatenate(Ys), np.concatenate(di_list)


def with_features(dates, S, cols):
    """A shallow copy of S whose F has the extra columns appended (what research_intraday.sim scores)."""
    out = {}
    for x in dates:
        day = S[x]
        out[x] = {"close": day["close"], "syms": {s: {**v, "F": v["F"] if not cols else np.column_stack([v["F"], v["E"][:, cols]])}
                                                  for s, v in day["syms"].items()}}
    return out


def evaluate(dates, S, cols, a, b):
    X, Y, di = samples(dates, S, cols)
    tr, va, te = di < a, (di > a) & (di < b), di > b
    best = None
    for lam in [1, 10, 100, 1000, 10000]:
        m = I.fit(X[tr], Y[tr], lam)
        ic = I.rank_ic(I.score(m, X[va]), Y[va])
        if best is None or ic > best[1]:
            best = (lam, ic, m)
    lam, val_ic, model = best
    thr = float(np.quantile(I.score(model, X[va]), .95))
    Sx = with_features(dates, S, cols)
    out = {"ridge": lam, "threshold": thr, "val_ic": val_ic, "test_ic": I.rank_ic(I.score(model, X[te]), Y[te])}
    for name, ds in (("val", dates[a + 1:b]), ("test", dates[b + 1:])):
        dly, trades, holds = RI.sim(ds, Sx, model, thr, keep=thr / 2, min_hold=3)
        rnd = np.array([RI.sim(ds, Sx, model, thr, keep=thr / 2, min_hold=3, shuffle_seed=s)[0] for s in range(SEEDS)]).mean(0)
        out[name] = {"bp_day": float(dly.mean() * 1e4), "random_bp_day": float(rnd.mean() * 1e4), "gap_bp": float((dly - rnd).mean() * 1e4),
                     "p_gap": block_boot_p(dly - rnd), "trades_per_day": float(len(trades) / max(1, len(ds))), "daily": dly}
    return out


def main():
    path = pathlib.Path(sys.argv[1] if len(sys.argv) > 1 else I.ROOT / "data/bars5_4y.npz")
    out_path = pathlib.Path(sys.argv[2] if len(sys.argv) > 2 else "research_features.json")
    t0 = time.time()
    bars = D.load(path, set(I.UNIVERSE))
    dates, S, _, _, _ = D.build_S(bars)
    del bars
    names = extra_features(dates, S)
    n = len(dates); a, b = int(n * .6), int(n * .8)
    print(f"{n} sessions {dates[0]}..{dates[-1]}  val {dates[a + 1]}..{dates[b - 1]}  test {dates[b + 1]}..{dates[-1]}  ({time.time() - t0:.0f}s)", flush=True)
    variants = {"base": []}
    for fam, fs in FAMILIES.items():
        variants[fam] = [names.index(f) for f in fs]
    variants["all"] = list(range(len(names)))
    res = {"sessions": n, "split": {"val": [dates[a + 1], dates[b - 1]], "test": [dates[b + 1], dates[-1]]}, "variants": {}}
    for k, cols in variants.items():
        res["variants"][k] = evaluate(dates, S, cols, a, b)
        print(f"{k} done ({time.time() - t0:.0f}s)", flush=True)
    base = res["variants"]["base"]
    print(f"{'variant':9s} {'lam':>6s} {'valIC':>7s} {'testIC':>7s} | {'val bp':>7s} {'rnd':>7s} {'gap':>6s} {'p':>5s} | {'test bp':>7s} {'rnd':>7s} {'gap':>6s} {'p':>5s} | {'vs base val/test':>16s}")
    for k, r in res["variants"].items():
        vb = (r["val"]["daily"] - base["val"]["daily"]).mean() * 1e4
        tb = (r["test"]["daily"] - base["test"]["daily"]).mean() * 1e4
        r["vs_base_bp"] = {"val": float(vb), "test": float(tb)}
        r["passes"] = bool(r["val"]["gap_bp"] > 0 and r["test"]["gap_bp"] > 0 and r["test"]["p_gap"] < 0.05 and vb > 0 and tb > 0
                           and r["val"]["bp_day"] > 0 and r["test"]["bp_day"] > 0)
        print(f"{k:9s} {r['ridge']:6g} {r['val_ic']:7.4f} {r['test_ic']:7.4f} | {r['val']['bp_day']:7.2f} {r['val']['random_bp_day']:7.2f} {r['val']['gap_bp']:6.2f} {r['val']['p_gap']:5.2f} | "
              f"{r['test']['bp_day']:7.2f} {r['test']['random_bp_day']:7.2f} {r['test']['gap_bp']:6.2f} {r['test']['p_gap']:5.2f} | {vb:7.2f}/{tb:7.2f}  {'PASS' if r['passes'] else 'fail'}")
    for r in res["variants"].values():
        for sp in ("val", "test"):
            r[sp].pop("daily")
    out_path.write_text(json.dumps(res, indent=1))
    print("wrote", out_path)


if __name__ == "__main__":
    main()
