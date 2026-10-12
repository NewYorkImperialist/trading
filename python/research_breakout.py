"""Offline opening-range breakout research: cost levers vs a same-policy random baseline.

Usage: .venv/bin/python python/research_breakout.py [data/intraday_4y.json] [out.json]
Split 60/20/20 by session (dev unused: rules have no fitted parameters); choose on validation, report test once.
Portfolio: $100k, max 5 concurrent positions, fixed 10% notional or 0.25% equity risk (capped at 10%), flat by 15:50.
Costs: market entry 5 bp, limit entry 1 bp, every exit 5 bp.
"""
import itertools
import json
import multiprocessing as mp
import sys

import numpy as np

sys.path.insert(0, __file__.rsplit("/", 1)[0])
import breakout as B                                           # noqa: E402
from research_classic import load, bootstrap_p                 # noqa: E402

EXIT_COST = 0.0005
SEEDS = range(20)
DATA = None


def prev_stats(data):
    out = {}
    for s, days in data.items():
        last = None
        for d in sorted(days):
            out[(s, d)] = last
            a = days[d]
            last = {L: B.or_stats(a, L) for L in (3, 6)}
    return out


def grid():
    for L, entry, stop, ex, filt, sides in itertools.product((3, 6), ("market", "limit"), ("mid", "opp"),
                                                           (("time", 0), ("target", 2.0), ("trail", 0)),
                                                           ("", "rvol", "wid", "spy", "rvol+spy"), ("long", "both")):
        yield {"or": L, "entry": entry, "stop": stop, "exit": ex[0], "target": ex[1], "filter": filt, "sides": sides}


def trades_for(args):
    p, days = args
    data, prev, uni = DATA
    out = {}
    for d in days:
        spy = data["SPY"].get(d)
        tr = []
        for s in uni:
            a = data[s].get(d)
            if a is None:
                continue
            ps = prev.get((s, d))
            pv = {"w": ps[p["or"]][2], "orv": ps[p["or"]][3]} if ps else None
            st = B.replay(a, B.NB, pv, spy, p)
            if st.get("state") == "done" and "exit_k" in st:
                tr.append((s, st["side"], st["entry_k"], st["entry_px"], st["exit_k"], st["exit_px"], st["risk"], st["cost_in"]))
        out[d] = tr
    return p, out


def portfolio(trades_by_day, days, sizing, rng=None, long_only=True):
    """Daily returns with a 5-position cap. With rng: random symbol (and side) for each executed trade,
    same day, entry bar, exit bar, weight and costs."""
    data, _, uni = DATA
    daily, n_tr, rets = [], 0, []
    for d in days:
        pnl, open_until = 0.0, []
        for (s, side, ek, epx, xk, xpx, risk, cin) in sorted(trades_by_day.get(d, []), key=lambda t: t[2]):
            open_until = [x for x in open_until if x >= ek]
            if len(open_until) >= 5:
                continue
            open_until.append(xk)
            w = 0.10 if sizing == "fixed" else min(0.10, 0.0025 / max(risk, 1e-6))
            if rng is not None:
                cands = [u for u in uni if d in data[u]]
                a = data[cands[rng.integers(len(cands))]][d]
                side = 1 if long_only else (1 if rng.random() < .5 else -1)
                epx = a[ek, 0]
                xpx = a[xk, 0] if xk == B.EXIT else a[xk, 3]
            r = side * (xpx / epx - 1) - cin - EXIT_COST
            pnl += w * r
            rets.append(r)
            n_tr += 1
        daily.append(pnl)
    return np.array(daily), n_tr, rets


def stats(daily, n_tr):
    curve = np.cumprod(1 + daily)
    sd = daily.std()
    return {"total_pct": float((curve[-1] - 1) * 100), "daily_bp": float(daily.mean() * 1e4),
            "sharpe": float(daily.mean() / sd * np.sqrt(252)) if sd > 0 else 0.0,
            "max_dd_pct": float(np.min(curve / np.maximum.accumulate(curve) - 1) * 100), "trades_per_day": n_tr / len(daily)}


def evaluate(p, trades, days, sizing):
    lo = p["sides"] == "long"
    strat, n_tr, rets = portfolio(trades, days, sizing, long_only=lo)
    rand = np.mean([portfolio(trades, days, sizing, np.random.default_rng(seed), lo)[0] for seed in SEEDS], axis=0)
    gap = strat - rand
    return {"strategy": stats(strat, n_tr), "random": stats(rand, n_tr), "gap_bp": float(gap.mean() * 1e4),
            "p_gap": bootstrap_p(gap), "p_strat": bootstrap_p(strat), "hit_pct": float(np.mean(np.array(rets) > 0) * 100) if rets else 0.0}


def slot_sim(p, days, random_seed=None):
    """The live engine at 15-minute granularity: replay rules on completed bars at each slot, hold top 5 by |score|
    above threshold (10% each), exit when |score| <= thr/2 after a 3-slot minimum hold, trade at the slot's last
    close with 5 bp each way, flatten at 15:50. Random: same entry/exit slots, random symbol (and side)."""
    data, prev, uni = DATA
    rng = np.random.default_rng(random_seed) if random_seed is not None else None
    lo = p["sides"] == "long"
    daily, n_tr = [], 0
    for d in days:
        spy = data["SPY"].get(d)
        held = {}  # sym -> (side, entry_px, entry_slot)
        pnl = 0.0
        syms = [s for s in uni if d in data[s]]
        pvs = {}
        for s in syms:
            ps = prev.get((s, d))
            pvs[s] = {"w": ps[p["or"]][2], "orv": ps[p["or"]][3]} if ps else None
        def close(s, side, epx, xpx):
            nonlocal pnl, n_tr
            pnl += 0.10 * (side * (xpx / epx - 1) - 2 * EXIT_COST)
            n_tr += 1
        for j in range(24):
            n = 3 + 3 * j                       # completed bars at 09:45 + 15j
            scores = {}
            for s in syms:
                a = data[s][d]
                st = B.replay(a, n, pvs[s], spy, p)
                scores[s] = B.live_score(st, a[n - 1, 3])
            for s in list(held):
                side, epx, es, rs = held[s]
                if abs(scores[s]) <= B.THRESHOLD / 2 and j - es >= 3:
                    a = data[rs][d]
                    close(s, side, epx, a[n - 1, 3])
                    del held[s]
            cand = sorted((s for s in syms if abs(scores[s]) > B.THRESHOLD and s not in held), key=lambda s: -abs(scores[s]))
            for s in cand[:max(0, 5 - len(held))]:
                side = 1 if scores[s] > 0 else -1
                if lo and side < 0:
                    continue
                rs = s
                if rng is not None:
                    rs = syms[rng.integers(len(syms))]
                    side = 1 if lo else (1 if rng.random() < .5 else -1)
                held[s] = (side, data[rs][d][n - 1, 3], j, rs)
        for s, (side, epx, es, rs) in held.items():
            close(s, side, epx, data[rs][d][B.EXIT, 0])
        daily.append(pnl)
    return np.array(daily), n_tr


def init(data, prev, uni):
    global DATA
    DATA = (data, prev, uni)


def main():
    path = sys.argv[1] if len(sys.argv) > 1 else "data/intraday_4y.json"
    out_path = sys.argv[2] if len(sys.argv) > 2 else "breakout_results.json"
    data, full = load(path)
    uni = sorted(data)
    prev = prev_stats(data)
    n = len(full)
    val, test = full[int(n * .6) + 1:int(n * .8)], full[int(n * .8) + 1:]
    init(data, prev, uni)
    configs = list(grid())
    ctx = mp.get_context("fork")
    with ctx.Pool(6) as pool:   # fork: workers inherit DATA
        sims = pool.map(trades_for, [(p, val + test) for p in configs], chunksize=4)
    rows = []
    for p, trades in sims:
        for sizing in ("fixed", "risk"):
            rows.append({"params": p, "sizing": sizing, "val": evaluate(p, trades, val, sizing), "_trades": trades})
    results = {"data": path, "sessions": n, "val_range": [val[0], val[-1]], "test_range": [test[0], test[-1]], "best": {}}
    spy = np.array([data["SPY"][d][B.EXIT, 0] / data["SPY"][d][0, 0] - 1 for d in test if d in data["SPY"]])
    results["spy_test_bp"] = float(spy.mean() * 1e4)
    for sides in ("long", "both"):
        cands = [r for r in rows if r["params"]["sides"] == sides and r["val"]["strategy"]["trades_per_day"] >= 0.5]
        best = max(cands, key=lambda r: r["val"]["gap_bp"])
        best["test"] = evaluate(best["params"], best["_trades"], test, best["sizing"])
        sd, sn = slot_sim(best["params"], val + test)
        rd = np.mean([slot_sim(best["params"], val + test, seed)[0] for seed in range(5)], axis=0)
        nv = len(val)
        best["slot"] = {per: {"strategy": stats(x[0], int(sn * len(x[0]) / len(sd))), "random_bp": float(x[1].mean() * 1e4),
                              "gap_bp": float((x[0] - x[1]).mean() * 1e4), "p_gap": bootstrap_p(x[0] - x[1])}
                        for per, x in (("val", (sd[:nv], rd[:nv])), ("test", (sd[nv:], rd[nv:])))}
        results["best"][sides] = {k: v for k, v in best.items() if k != "_trades"}
        top = sorted(cands, key=lambda r: -r["val"]["gap_bp"])[:5]
        results["best"][sides]["runners_up"] = [{"params": r["params"], "sizing": r["sizing"], "val_gap_bp": r["val"]["gap_bp"],
                                                  "val_bp": r["val"]["strategy"]["daily_bp"]} for r in top]
    json.dump(results, open(out_path, "w"), indent=1, default=float)
    for sides, b in results["best"].items():
        print(sides, json.dumps({k: b[k] for k in ("params", "sizing")}))
        for per in ("val", "test"):
            e = b[per]
            print(f"  {per}: strat {e['strategy']['daily_bp']:+.2f}bp/d total {e['strategy']['total_pct']:+.2f}% sharpe {e['strategy']['sharpe']:.2f} "
                  f"dd {e['strategy']['max_dd_pct']:.2f}% tpd {e['strategy']['trades_per_day']:.2f} | random {e['random']['daily_bp']:+.2f} | "
                  f"gap {e['gap_bp']:+.2f} p {e['p_gap']:.3f} | p(strat>0) {e['p_strat']:.3f}")
        for per in ("val", "test"):
            e = b["slot"][per]
            print(f"  slot {per}: strat {e['strategy']['daily_bp']:+.2f}bp/d tpd {e['strategy']['trades_per_day']:.2f} random {e['random_bp']:+.2f} gap {e['gap_bp']:+.2f} p {e['p_gap']:.3f}")
    print("SPY test intraday bp/day", round(results["spy_test_bp"], 2))


if __name__ == "__main__":
    main()
