"""Offline: turnover-reduction policies for the intraday model. Research only; nothing here is used live.

Usage: .venv/bin/python python/research_intraday.py [out.json]
"""
import json, pathlib, sys
import numpy as np

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import intraday as I

POS, W = I.POSITIONS, I.WEIGHT


def sim(dates, S, model, enter, keep=None, min_hold=0, shuffle_seed=None):
    """enter: entry threshold (must also rank top-POS). keep: hold while score > keep even outside top-POS.
    min_hold: slots a position must be held before it can exit. shuffle_seed: permute scores across symbols each slot."""
    rng = np.random.default_rng(shuffle_seed) if shuffle_seed is not None else None
    eq, daily, trades, holds = 100000.0, [], [], []
    for d in dates:
        day = S[d]
        close = day["close"]
        notional = eq * W
        sc = {s: I.score(model, v["F"]) for s, v in day["syms"].items()}
        held, pnl = {}, 0.0  # s -> (entry price, entry minute, slots held)

        def px(s, minute):
            v = day["syms"][s]
            i = v["at"].get(minute)
            if i is not None:
                return v["o"][i]
            j = np.searchsorted(v["m"], minute) - 1
            return v["c"][j] if j >= 0 else None

        def close_pos(s, minute):
            nonlocal pnl
            entry, t0, _ = held.pop(s)
            r = px(s, minute) / entry - 1
            pnl += notional * r - notional * (1 + r) * I.COST
            trades.append(r)
            holds.append(minute - t0)

        for T in range(15, close - 30 + 1, I.SLOT):
            avail = {}
            for s, v in day["syms"].items():
                k, e = v["at"].get(T - 5), v["at"].get(T)
                if k is not None and e is not None:
                    avail[s] = sc[s][k]
            if rng is not None and avail:
                keys = list(avail)
                vals = rng.permutation([avail[k] for k in keys])
                avail = dict(zip(keys, vals))
            ranked = [s for s, x in sorted(avail.items(), key=lambda kv: -kv[1]) if x > enter][:POS]
            for s in list(held):
                e, t0, n = held[s]
                held[s] = (e, t0, n + 1)
                if s in ranked or n + 1 <= min_hold:
                    continue
                if keep is not None and avail.get(s, -np.inf) > keep:
                    continue
                close_pos(s, T)
            for s in ranked:
                if len(held) >= POS:
                    break
                if s not in held:
                    held[s] = (day["syms"][s]["o"][day["syms"][s]["at"][T]], T, 0)
                    pnl -= notional * I.COST
        for s in list(held):
            close_pos(s, close - 10)
        daily.append(pnl / eq)
        eq += pnl
    return np.array(daily), np.array(trades), np.array(holds)


def row(daily, trades, holds):
    out = I.summarize(daily, trades)
    out["avg_hold_min"] = float(holds.mean()) if len(holds) else 0.0
    return out


def main():
    obj = json.loads(I.DATA.read_text())
    model = json.loads((I.ROOT / "models/day-active.json").read_text())
    dates, S, X, Y, meta = I.build(obj)
    n = len(dates)
    a, b = int(n * .6), int(n * .8)
    di = np.array([m[0] for m in meta])
    va_mask = (di > a) & (di < b)
    thr = float(model["threshold"])
    thr98 = float(np.quantile(I.score(model, X[va_mask]), .98))
    splits = {"validation": dates[a + 1:b], "test": dates[b + 1:]}
    policies = {
        "a_current": dict(enter=thr),
        "b_hyst_keep0": dict(enter=thr, keep=0.0),
        "b_hyst_keep_half": dict(enter=thr, keep=thr / 2),
        "c_minhold2": dict(enter=thr, min_hold=2),
        "d_hyst0_minhold2": dict(enter=thr, keep=0.0, min_hold=2),
        "d_hyst_half_minhold2": dict(enter=thr, keep=thr / 2, min_hold=2),
        "e_thr98_hyst0": dict(enter=thr98, keep=0.0),
        "e_thr98_hyst_half": dict(enter=thr98, keep=thr98 / 2),
    }
    res = {"threshold": thr, "threshold_98": thr98, "splits": {k: [v[0], v[-1], len(v)] for k, v in splits.items()}, "policies": {}}
    for name, p in policies.items():
        res["policies"][name] = {"params": p}
        for split, ds in splits.items():
            m = row(*sim(ds, S, model, **p))
            rnd = row(*sim(ds, S, model, **p, shuffle_seed=7))
            res["policies"][name][split] = {"model": m, "random": rnd}
    out = sys.argv[1] if len(sys.argv) > 1 else None
    if out:
        pathlib.Path(out).write_text(json.dumps(res, indent=2))
    print(f"thr={thr:.6f} thr98={thr98:.6f} splits={res['splits']}")
    print(f"{'policy':24s} {'split':5s} {'tot%':>7s} {'bp/d':>7s} {'shrp':>6s} {'dd%':>6s} {'tr/d':>5s} {'hold':>5s} | {'rnd tot%':>8s} {'rnd bp/d':>8s}")
    for name, r in res["policies"].items():
        for split in ("validation", "test"):
            m, q = r[split]["model"], r[split]["random"]
            print(f"{name:24s} {split[:5]:5s} {m['total_return_pct']:7.2f} {m['daily_mean_bp']:7.2f} {m['sharpe']:6.2f} {m['max_drawdown_pct']:6.2f} "
                  f"{m['trades_per_day']:5.1f} {m['avg_hold_min']:5.0f} | {q['total_return_pct']:8.2f} {q['daily_mean_bp']:8.2f}")


if __name__ == "__main__":
    main()
