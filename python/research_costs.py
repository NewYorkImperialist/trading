"""Offline: can trading less turn the intraday ridge's edge over random into a profit after costs? Research only.

Usage: .venv/bin/python python/research_costs.py [data/bars5_4y.npz] [out.json]

The ridge beats its random book but loses after 5 bp/side, so this tests cost-aware policies instead of new signals:
- slot:     decide every 15, 30 or 60 minutes (live: 15)
- enter:    entry threshold = 95th / 98th / 99.5th pct of validation scores, or "edge > cost" (score > round trip, 10 bp)
- keep:     hold while score > enter/2 (live) or > 0
- min hold: minutes a position must be held before it can exit (live: 45)
- horizon:  label horizon the ridge is trained on, 30 (live) or 60 minutes
- features: base 10 or base + calendar (challenger_cal)
Discipline: every config is ranked on VALIDATION only; the top few by validation net bp/day are then reported on test.
Same bar as round 2: positive after costs on val and test, beats its same-policy random book on both, test gap
p < 0.05 (block bootstrap), and >= 50 test trades. Anything less is a fail.
"""
import itertools, json, pathlib, sys, time
import numpy as np

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import intraday as I
import research_data as D
import research_features as RF
from research_pairs import block_boot_p

POS, W, COST = I.POSITIONS, I.WEIGHT, I.COST
SEEDS_SCREEN, SEEDS_FINAL, FINALISTS = 4, 16, 6
CAL = [3, 4, 5, 6]  # calendar columns inside v["E"] (after the 3 volume features), see research_features.FAMILIES


def sim(dates, S, sc_by_day, enter, keep, min_hold_min, slot, shuffle_seed=None):
    """Long-only top-POS at W each; entries need score > enter and a top-POS rank, holds exit when out of the ranking
    and score <= keep, after min_hold_min. Flat 10 minutes before the close. Returns daily returns and trade count."""
    rng = np.random.default_rng(shuffle_seed) if shuffle_seed is not None else None
    eq, daily, ntrades = 100000.0, [], 0
    for d in dates:
        day, sc = S[d], sc_by_day[d]
        close, notional, held, pnl = day["close"], eq * W, {}, 0.0

        def px(s, minute):
            v = day["syms"][s]; i = v["at"].get(minute)
            if i is not None:
                return v["o"][i]
            j = np.searchsorted(v["m"], minute) - 1
            return v["c"][j] if j >= 0 else None

        def close_pos(s, minute):
            nonlocal pnl, ntrades
            entry, _ = held.pop(s); r = px(s, minute) / entry - 1
            pnl += notional * r - notional * (1 + r) * COST; ntrades += 1

        for T in range(15, close - 30 + 1, slot):
            avail = {}
            for s, v in day["syms"].items():
                k, e = v["at"].get(T - 5), v["at"].get(T)
                if k is not None and e is not None:
                    avail[s] = sc[s][k]
            if rng is not None and avail:
                keys = list(avail); avail = dict(zip(keys, rng.permutation([avail[k] for k in keys])))
            ranked = [s for s, x in sorted(avail.items(), key=lambda kv: -kv[1]) if x > enter][:POS]
            for s in list(held):
                if s in ranked or T - held[s][1] < min_hold_min or avail.get(s, -np.inf) > keep:
                    continue
                close_pos(s, T)
            for s in ranked:
                if len(held) >= POS:
                    break
                if s not in held:
                    held[s] = (day["syms"][s]["o"][day["syms"][s]["at"][T]], T); pnl -= notional * COST
        for s in list(held):
            close_pos(s, close - 10)
        daily.append(pnl / eq); eq += pnl
    return np.array(daily), ntrades


def train(dates, S, cols, horizon, a, b):
    """Ridge with the live recipe (lambda by validation IC) on the given label horizon. Returns model and val scores."""
    old = I.HORIZON; I.HORIZON = horizon
    try:
        X, Y, di = RF.samples(dates, S, cols)
    finally:
        I.HORIZON = old
    tr, va = di < a, (di > a) & (di < b)
    best = None
    for lam in [1, 10, 100, 1000, 10000]:
        m = I.fit(X[tr], Y[tr], lam); ic = I.rank_ic(I.score(m, X[va]), Y[va])
        if best is None or ic > best[1]:
            best = (lam, ic, m)
    return best[2], I.score(best[2], X[va]), best[0], best[1]


def run(ds, Sx, sc, p, seeds):
    dly, n = sim(ds, Sx, sc, p["enter"], p["keep"], p["min_hold"], p["slot"])
    rnd = np.array([sim(ds, Sx, sc, p["enter"], p["keep"], p["min_hold"], p["slot"], shuffle_seed=s)[0] for s in range(seeds)]).mean(0)
    return {"bp_day": float(dly.mean() * 1e4), "random_bp_day": float(rnd.mean() * 1e4), "gap_bp": float((dly - rnd).mean() * 1e4),
            "p_gap": block_boot_p(dly - rnd), "trades": n, "trades_per_day": n / max(1, len(ds)), "daily": dly}


def main():
    path = pathlib.Path(sys.argv[1] if len(sys.argv) > 1 else I.ROOT / "data/bars5_4y.npz")
    out_path = pathlib.Path(sys.argv[2] if len(sys.argv) > 2 else "research_costs.json")
    t0 = time.time()
    bars = D.load(path, set(I.UNIVERSE)); dates, S, _, _, _ = D.build_S(bars); del bars
    RF.extra_features(dates, S)
    n = len(dates); a, b = int(n * .6), int(n * .8)
    val, test = dates[a + 1:b], dates[b + 1:]
    print(f"{n} sessions  val {val[0]}..{val[-1]}  test {test[0]}..{test[-1]}  ({time.time() - t0:.0f}s)", flush=True)

    configs, models = [], {}
    for feats, horizon in itertools.product(("base", "calendar"), (6, 12)):
        cols = [] if feats == "base" else CAL
        model, vs, lam, ic = train(dates, S, cols, horizon, a, b)
        Sx = RF.with_features(dates, S, cols)
        sc = {d: {s: I.score(model, v["F"]) for s, v in Sx[d]["syms"].items()} for d in val + test}
        models[(feats, horizon)] = (Sx, sc)
        enters = {"q95": float(np.quantile(vs, .95)), "q98": float(np.quantile(vs, .98)), "q995": float(np.quantile(vs, .995)), "cost": 2 * COST}
        print(f"{feats}/{5 * horizon}m lam={lam} valIC={ic:.4f} enters={ {k: round(v * 1e4, 1) for k, v in enters.items()} } bp", flush=True)
        for (en, e), kp, mh, slot in itertools.product(enters.items(), ("half", "zero"), (45, 90), (15, 30, 60)):
            configs.append({"features": feats, "horizon_min": 5 * horizon, "enter_rule": en, "enter": e, "keep_rule": kp,
                            "keep": e / 2 if kp == "half" else 0.0, "min_hold": mh, "slot": slot})

    for i, p in enumerate(configs):
        Sx, sc = models[(p["features"], p["horizon_min"] // 5)]
        p["val"] = run(val, Sx, sc, p, SEEDS_SCREEN)
        if i % 24 == 23:
            print(f"screened {i + 1}/{len(configs)} ({time.time() - t0:.0f}s)", flush=True)
    live = next(p for p in configs if p["features"] == "base" and p["horizon_min"] == 30 and p["enter_rule"] == "q95"
                and p["keep_rule"] == "half" and p["min_hold"] == 45 and p["slot"] == 15)
    ranked = sorted((p for p in configs if p["val"]["trades"] >= 50), key=lambda p: -p["val"]["bp_day"])
    finalists = ranked[:FINALISTS]
    if live not in finalists:
        finalists.append(live)
    for p in finalists:
        Sx, sc = models[(p["features"], p["horizon_min"] // 5)]
        p["val"] = run(val, Sx, sc, p, SEEDS_FINAL)
        p["test"] = run(test, Sx, sc, p, SEEDS_FINAL)
        v, t = p["val"], p["test"]
        p["passes"] = bool(v["bp_day"] > 0 and t["bp_day"] > 0 and v["gap_bp"] > 0 and t["gap_bp"] > 0 and t["p_gap"] < 0.05 and t["trades"] >= 50)
        p["live"] = p is live

    hdr = f"{'features':8s} {'hz':>3s} {'enter':>5s} {'keep':>4s} {'hold':>4s} {'slot':>4s} | {'val bp':>7s} {'rnd':>6s} {'gap':>6s} {'p':>5s} {'tr/d':>5s} | {'test bp':>7s} {'rnd':>6s} {'gap':>6s} {'p':>5s} {'tr/d':>5s}"
    print("\nFINALISTS (top by validation net bp/day, then test) + the live policy:\n" + hdr)
    for p in finalists:
        v, t = p["val"], p["test"]
        print(f"{p['features']:8s} {p['horizon_min']:3d} {p['enter_rule']:>5s} {p['keep_rule']:>4s} {p['min_hold']:4d} {p['slot']:4d} | "
              f"{v['bp_day']:7.2f} {v['random_bp_day']:6.2f} {v['gap_bp']:6.2f} {v['p_gap']:5.2f} {v['trades_per_day']:5.1f} | "
              f"{t['bp_day']:7.2f} {t['random_bp_day']:6.2f} {t['gap_bp']:6.2f} {t['p_gap']:5.2f} {t['trades_per_day']:5.1f}  "
              f"{'PASS' if p['passes'] else 'fail'}{'  <- live' if p['live'] else ''}")
    print("\nVALIDATION ONLY, by slot (best config each):")
    for slot in (15, 30, 60):
        best = max((p for p in configs if p["slot"] == slot), key=lambda p: p["val"]["bp_day"])
        print(f"  {slot:2d}m  best val {best['val']['bp_day']:6.2f} bp/day  ({best['features']}/{best['horizon_min']}m {best['enter_rule']} keep={best['keep_rule']} hold={best['min_hold']})")
    for p in configs:
        for sp in ("val", "test"):
            if sp in p:
                p[sp].pop("daily", None)
    out_path.write_text(json.dumps({"sessions": n, "val": [val[0], val[-1]], "test": [test[0], test[-1]], "configs": configs}, indent=1))
    print("wrote", out_path, f"({time.time() - t0:.0f}s)")


if __name__ == "__main__":
    main()
