"""Offline backtests of classic intraday strategies on 5-minute IEX bars.

Usage: .venv/bin/python python/research_classic.py [data/intraday.json] [out.json]
Conventions: $100k, 5 bp cost each way, flat by 15:50 ET, no overnight, early-close days skipped.
Chronological split by session: 60% development, 20% validation (parameter choice), 20% test (reported once).
Each trade gets 1/len(universe) of capital, so gross exposure never exceeds 100%.
"""
import json, sys, datetime as dt, itertools
from zoneinfo import ZoneInfo
import numpy as np

ET = ZoneInfo("America/New_York")
COST = 0.0005
NB = 78                      # 5-minute bars 09:30..15:55
EXIT = 76                    # 15:50 bar open
ETFS = ["SPY", "QQQ", "IWM", "DIA", "XLK", "XLF", "XLE", "XLV", "XLY", "XLP", "XLI", "XLU", "XLB", "XLRE", "XLC"]
STOCKS = ["AAPL", "MSFT", "NVDA", "AMZN", "META", "GOOGL", "TSLA", "AMD", "AVGO", "JPM", "NFLX", "COST", "LLY", "UNH", "XOM"]
RNG_SEEDS = range(20)


def load(path):
    raw = json.load(open(path))["bars"]
    data = {}
    for s, bars in raw.items():
        days = {}
        for b in bars:
            t = dt.datetime.fromisoformat(b["t"].replace("Z", "+00:00")).astimezone(ET)
            k = (t.hour * 60 + t.minute - 570) // 5
            if 0 <= k < NB:
                days.setdefault(t.date().isoformat(), {})[k] = (b["o"], b["h"], b["l"], b["c"], b["v"])
        out = {}
        for d, m in days.items():
            if 0 not in m:
                continue
            a = np.full((NB, 5), np.nan)
            for k, row in m.items():
                a[k] = row
            for k in range(1, NB):   # missing bars: flat at previous close, zero volume
                if np.isnan(a[k, 3]):
                    a[k, :4] = a[k - 1, 3]; a[k, 4] = 0
            out[d] = a
        data[s] = out
    spy = data["SPY"]
    # full sessions only: SPY has every bar up to 15:55 (early closes end at 13:00 and get skipped)
    full = [d for d in sorted(spy) if spy[d][EXIT + 1, 4] > 0 or spy[d][EXIT, 4] > 0]
    return data, full


def prev_closes(data, dates):
    pc = {}
    for s, days in data.items():
        last = None
        for d in sorted(days):
            pc[(s, d)] = last
            last = days[d][NB - 1, 3]
    return pc


def summarize(daily, trades):
    r = np.array(daily) if len(daily) else np.zeros(1)
    curve = np.cumprod(1 + r)
    dd = float(np.min(curve / np.maximum.accumulate(curve) - 1))
    sd = r.std()
    tr = np.array([t[0] for t in trades]) if trades else np.zeros(0)
    hold = np.array([t[1] for t in trades]) if trades else np.zeros(0)
    return {"total_pct": float((curve[-1] - 1) * 100), "daily_bp": float(r.mean() * 1e4), "sharpe": float(r.mean() / sd * np.sqrt(252)) if sd > 0 else 0.0,
            "max_dd_pct": dd * 100, "trades_per_day": len(trades) / max(1, len(daily)), "hit_pct": float((tr > 0).mean() * 100) if len(tr) else 0.0,
            "hold_min": float(hold.mean()) if len(hold) else 0.0, "days": len(daily)}


def bootstrap_p(daily, block=5, n=2000, seed=0):
    r = np.array(daily)
    if len(r) < 10:
        return 1.0
    rng = np.random.default_rng(seed)
    obs, z = r.mean(), r - r.mean()
    nb = int(np.ceil(len(r) / block))
    hits = 0
    for _ in range(n):
        idx = np.concatenate([np.arange(i, i + block) % len(r) for i in rng.integers(0, len(r), nb)])[:len(r)]
        hits += z[idx].mean() >= obs
    return hits / n


# Each strategy returns a list of trades per date: (symbol, side, entry_bar, entry_px, exit_bar, exit_px)
def momentum(data, dates, pc, p):
    out = {}
    for d in dates:
        tr = []
        for s in ETFS:
            a = data.get(s, {}).get(d)
            prev = pc.get((s, d))
            if a is None or prev is None:
                continue
            r1 = a[5, 3] / (prev if p["gap"] else a[0, 0]) - 1
            sig = r1
            if p["r12"]:
                sig = np.sign(r1) + np.sign(a[69, 3] / a[64, 0] - 1)
                if sig == 0:
                    continue
                if abs(r1) < p["thr"]:
                    continue
            elif abs(r1) < p["thr"]:
                continue
            tr.append((s, int(np.sign(sig)), 70, a[70, 0], EXIT, a[EXIT, 0]))
        out[d] = tr
    return out, ETFS


def orb(data, dates, pc, p):
    uni = ["SPY", "QQQ"] + STOCKS
    n = p["n"] // 5
    out = {}
    for d in dates:
        tr = []
        for s in uni:
            a = data.get(s, {}).get(d)
            if a is None:
                continue
            hi, lo = a[:n, 1].max(), a[:n, 2].min()
            rng_ = hi - lo
            if rng_ <= 0:
                continue
            last_entry = (p["until"] - 570) // 5
            for k in range(n, min(last_entry, EXIT)):
                side = 1 if a[k, 1] > hi else -1 if a[k, 2] < lo else 0
                if side == 0:
                    continue
                if a[k, 1] > hi and a[k, 2] < lo:
                    break  # ambiguous bar: skip the day
                entry = max(a[k, 0], hi) if side == 1 else min(a[k, 0], lo)
                stop = entry - side * p["stop"] * rng_
                exit_k, exit_px = EXIT, a[EXIT, 0]
                for j in range(k + 1, EXIT):
                    if (side == 1 and a[j, 2] <= stop) or (side == -1 and a[j, 1] >= stop):
                        exit_k = j
                        exit_px = min(a[j, 0], stop) if side == 1 else max(a[j, 0], stop)
                        break
                # same-bar stop check after entry
                if (side == 1 and a[k, 2] <= stop) or (side == -1 and a[k, 1] >= stop):
                    exit_k, exit_px = k, stop
                tr.append((s, side, k, entry, exit_k, exit_px))
                break
        out[d] = tr
    return out, uni


def vwap_mr(data, dates, pc, p):
    uni = ETFS + STOCKS
    out = {}
    for d in dates:
        tr = []
        for s in uni:
            a = data.get(s, {}).get(d)
            if a is None:
                continue
            tp = (a[:, 1] + a[:, 2] + a[:, 3]) / 3
            vol = np.maximum(a[:, 4], 1e-9)
            vwap = np.cumsum(tp * vol) / np.cumsum(vol)
            rets = np.diff(np.log(a[:, 3]))
            k = 6
            while k < (15 * 60 - 570) // 5:
                sd = rets[:k].std() * np.sqrt(6)       # ~30-minute volatility so far
                dev = a[k, 3] / vwap[k] - 1
                if sd > 0 and abs(dev) > p["k"] * sd:
                    side = -int(np.sign(dev))
                    ek, epx = k + 1, a[k + 1, 0]
                    xk = min(EXIT, ek + p["cap"] // 5)
                    for j in range(ek, xk):
                        if (side == 1 and a[j, 3] >= vwap[j]) or (side == -1 and a[j, 3] <= vwap[j]):
                            xk = j + 1
                            break
                    xk = min(xk, EXIT)
                    tr.append((s, side, ek, epx, xk, a[xk, 0]))
                    k = xk
                else:
                    k += 1
        out[d] = tr
    return out, uni


def gap(data, dates, pc, p):
    uni = ETFS + STOCKS
    out = {}
    xk = EXIT if p["exit"] == "close" else (10 * 60 + 30 - 570) // 5
    for d in dates:
        tr = []
        for s in uni:
            a = data.get(s, {}).get(d)
            prev = pc.get((s, d))
            if a is None or prev is None:
                continue
            g = a[0, 0] / prev - 1
            if abs(g) < p["g"]:
                continue
            first = a[2, 3] / a[0, 0] - 1
            if p["rule"] == "go":
                side = int(np.sign(g))
            elif p["rule"] == "fade":
                side = -int(np.sign(g))
            else:   # follow the first 15 minutes
                side = int(np.sign(first))
                if side == 0:
                    continue
            tr.append((s, side, 3, a[3, 0], xk, a[xk, 0]))
        out[d] = tr
    return out, uni


def evaluate(trades_by_day, uni, dates, long_only=False, random_seed=None, data=None):
    w = 1 / len(uni)
    rng = np.random.default_rng(random_seed) if random_seed is not None else None
    daily, trades = [], []
    for d in dates:
        pnl = 0.0
        for (s, side, ek, epx, xk, xpx) in trades_by_day.get(d, []):
            if rng is not None:
                if long_only:   # random symbol, same timing, long
                    s2 = uni[rng.integers(len(uni))]
                    a = data[s2].get(d)
                    if a is None:
                        continue
                    epx, xpx, side = a[ek, 0] if ek < NB else a[-1, 3], a[min(xk, EXIT), 0], 1
                else:
                    side = 1 if rng.random() < .5 else -1
            if long_only and side < 0:
                continue
            r = side * (xpx / epx - 1) - 2 * COST
            pnl += w * r
            trades.append((r, (xk - ek) * 5))
        daily.append(pnl)
    return daily, trades


STRATS = {
    "momentum": (momentum, [dict(gap=g, r12=r12, thr=t) for g in (False, True) for r12 in (False, True) for t in (0.0, 0.001)]),
    "orb": (orb, [dict(n=n, stop=st, until=u) for n in (15, 30) for st in (1.0, 0.5) for u in (12 * 60, 15 * 60)]),
    "vwap_mr": (vwap_mr, [dict(k=k, cap=c) for k in (1.5, 2.0, 2.5) for c in (30, 60)]),
    "gap": (gap, [dict(g=g, rule=r, exit=e) for g in (0.005, 0.01) for r in ("go", "fade", "follow") for e in ("close", "1030")]),
}


def run(path):
    data, dates = load(path)
    pc = prev_closes(data, dates)
    n = len(dates)
    dev, val, test = dates[:int(n * .6)], dates[int(n * .6):int(n * .8)], dates[int(n * .8):]
    res = {"data": path, "sessions": n, "range": [dates[0], dates[-1]], "split": {"dev": [dev[0], dev[-1]], "val": [val[0], val[-1]], "test": [test[0], test[-1]]}, "strategies": {}}
    for name, (fn, grid) in STRATS.items():
        best = {}
        for p in grid:
            tb, uni = fn(data, val, pc, p)
            for lo in (False, True):
                s = summarize(*evaluate(tb, uni, val, lo))
                key = "long_only" if lo else "long_short"
                if key not in best or s["sharpe"] > best[key][1]["sharpe"]:
                    best[key] = (p, s)
        entry = {}
        for key, (p, vs) in best.items():
            lo = key == "long_only"
            tb, uni = fn(data, test, pc, p)
            daily, trades = evaluate(tb, uni, test, lo)
            ts = summarize(daily, trades)
            rand = [summarize(*evaluate(tb, uni, test, lo, seed, data)) for seed in RNG_SEEDS]
            rand_val = [summarize(*evaluate(*fn(data, val, pc, p), val, lo, seed, data)) for seed in RNG_SEEDS]
            entry[key] = {"params": p, "validation": vs, "test": ts,
                          "random_test_daily_bp": float(np.mean([r["daily_bp"] for r in rand])),
                          "random_val_daily_bp": float(np.mean([r["daily_bp"] for r in rand_val])),
                          "test_p_value": bootstrap_p(daily)}
        res["strategies"][name] = entry
    return res


def table(res):
    print(f"{res['data']}: {res['sessions']} sessions {res['range']} test {res['split']['test']}")
    print(f"{'strategy':10} {'mode':10} {'val bp/d':>8} {'test tot%':>9} {'bp/d':>6} {'Shrp':>5} {'MDD%':>6} {'tr/d':>5} {'hit%':>5} {'hold':>5} {'rnd v/t bp':>11} {'p':>5}  params")
    for name, e in res["strategies"].items():
        for key, x in e.items():
            v, t = x["validation"], x["test"]
            print(f"{name:10} {key:10} {v['daily_bp']:8.1f} {t['total_pct']:9.2f} {t['daily_bp']:6.1f} {t['sharpe']:5.2f} {t['max_dd_pct']:6.2f} {t['trades_per_day']:5.1f} {t['hit_pct']:5.1f} {t['hold_min']:5.0f} {x['random_val_daily_bp']:5.1f}/{x['random_test_daily_bp']:5.1f} {x['test_p_value']:5.2f}  {x['params']}")


if __name__ == "__main__":
    paths = [sys.argv[1]] if len(sys.argv) > 1 and sys.argv[1].endswith(".json") and "out" not in sys.argv[1] else ["data/intraday.json"]
    out = sys.argv[2] if len(sys.argv) > 2 else None
    results = []
    for path in paths:
        r = run(path); table(r); results.append(r)
    if out:
        json.dump(results, open(out, "w"), indent=1)
