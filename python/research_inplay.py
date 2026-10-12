"""Stocks-in-play research: liquid pool, gap/relative-volume selection, intraday strategies on selected names.

Stages (each caches to data/inplay_*):
  pool      active US equities -> 4y daily IEX bars -> per-day liquid pool (~500 names)
  intraday  5-min bars for each day's top gap candidates (+SPY)
  backtest  strategies, validation/test, random and SPY baselines, engine approximation
"""
import json, sys, time, urllib.error, urllib.parse, urllib.request, datetime as dt, pathlib, random
from zoneinfo import ZoneInfo
import numpy as np

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import lab  # loads .env, HTTPS opener

ROOT = lab.ROOT
ET = ZoneInfo("America/New_York")
D = ROOT / "data"
H = lambda: {"APCA-API-KEY-ID": lab.os.environ["APCA_API_KEY_ID"], "APCA-API-SECRET-KEY": lab.os.environ["APCA_API_SECRET_KEY"]}
CANDIDATES_PER_DAY = 40      # top |gap| names per day that get 5-min bars
FIRST15_SHARE = 0.12         # typical share of daily volume traded 09:30-09:45 (used for rvol, same as live scan)


def get(url, tries=6):
    for k in range(tries):
        try:
            with lab.HTTPS_OPENER.open(urllib.request.Request(url, headers=H()), timeout=60) as r:
                return json.load(r)
        except urllib.error.HTTPError as e:
            if e.code == 429 or e.code >= 500:
                time.sleep(2 + 3 * k); continue
            raise
        except (urllib.error.URLError, TimeoutError):
            time.sleep(2 + 3 * k)
    raise RuntimeError("request failed: " + url.split("?")[0])


def bars_multi(symbols, timeframe, start, end):
    out, token = {s: [] for s in symbols}, None
    while True:
        q = {"symbols": ",".join(symbols), "timeframe": timeframe, "start": start, "end": end, "feed": "iex",
             "adjustment": "split", "limit": 10000, "sort": "asc"}
        if token: q["page_token"] = token
        page = get("https://data.alpaca.markets/v2/stocks/bars?" + urllib.parse.urlencode(q))
        for s, b in (page.get("bars") or {}).items():
            out.setdefault(s, []).extend({"t": x["t"], "o": x["o"], "h": x["h"], "l": x["l"], "c": x["c"], "v": x["v"]} for x in b)
        token = page.get("next_page_token")
        if not token: return out


ETF_WORDS = (" etf", "etf ", " fund", "ishares", "proshares", "direxion", "spdr", "invesco", "vanguard", " trust",
             "etn", "ultra", "leveraged", "2x", "3x", "-1x", "bull ", "bear ", "index", "shares")


def stage_pool():
    assets = get("https://paper-api.alpaca.markets/v2/assets?status=active&asset_class=us_equity")
    cands = sorted(a["symbol"] for a in assets if a.get("tradable") and a.get("exchange") in ("NYSE", "NASDAQ", "BATS", "AMEX", "ARCA")
                   and a["symbol"].isalpha() and not any(w in (" " + (a.get("name") or "").lower() + " ") for w in ETF_WORDS))
    print("candidate assets", len(cands), flush=True)
    end = dt.date.today().isoformat()
    # Screen on the last ~70 days first, then fetch 4 years for the liquid survivors.
    recent = {}
    for i in range(0, len(cands), 200):
        recent.update(bars_multi(cands[i:i + 200], "1Day", (dt.date.today() - dt.timedelta(days=100)).isoformat(), end))
    dv = {s: np.median([b["c"] * b["v"] for b in v[-20:]]) for s, v in recent.items() if len(v) >= 20 and np.median([b["c"] for b in v[-20:]]) > 10}
    keep = sorted(dv, key=lambda s: -dv[s])[:1500]
    print("liquid screen", len(dv), "-> fetching 4y for", len(keep), flush=True)
    daily = {}
    start = (dt.date.today() - dt.timedelta(days=1460 + 40)).isoformat()
    for i in range(0, len(keep), 50):
        daily.update({s: v for s, v in bars_multi(keep[i:i + 50], "1Day", start, end).items() if v})
        print(f"  daily {min(i + 50, len(keep))}/{len(keep)}", flush=True)
    spy = bars_multi(["SPY"], "1Day", start, end)["SPY"]
    tmp = D / "inplay_daily.json.tmp"
    tmp.write_text(json.dumps({"daily": daily, "spy": spy})); tmp.rename(D / "inplay_daily.json")
    # Current pool for the live engine: top ~600 by recent median IEX dollar volume, price > $10.
    cur = sorted(dv, key=lambda s: -dv[s])[:600]
    (D / "inplay_pool_symbols.json").write_text(json.dumps(sorted(cur)))
    print("saved daily for", len(daily), "pool symbols", len(cur), flush=True)


def session_date(t):
    return dt.datetime.fromisoformat(t.replace("Z", "+00:00")).astimezone(ET).date().isoformat()


def build_days():
    """Per session: liquid pool (prior-20-day medians) and top |gap| candidates. Uses only data before the session open."""
    obj = json.loads((D / "inplay_daily.json").read_text())
    daily = obj["daily"]
    dates = sorted({session_date(b["t"]) for b in obj["spy"]})
    idx = {s: {session_date(b["t"]): i for i, b in enumerate(v)} for s, v in daily.items()}
    days = {}
    for d in dates[25:]:
        rows = []
        for s, v in daily.items():
            i = idx[s].get(d)
            if i is None or i < 21: continue
            prev = v[i - 20:i]
            if session_date(prev[-1]["t"]) >= d: continue
            mc = np.median([b["c"] for b in prev]); mdv = np.median([b["c"] * b["v"] for b in prev])
            if mc <= 10: continue
            rows.append((s, mdv, v[i]["o"] / prev[-1]["c"] - 1, np.mean([b["v"] for b in prev]), prev[-1]["c"]))
        rows.sort(key=lambda r: -r[1])
        pool = rows[:500]
        gapc = sorted(pool, key=lambda r: -abs(r[2]))[:CANDIDATES_PER_DAY]
        days[d] = {"pool": len(pool), "cands": [{"s": r[0], "gap": r[2], "avgv": r[3], "pc": r[4]} for r in gapc]}
    return days


def stage_intraday():
    days = build_days()
    out_path = D / "inplay_intraday.json"
    have = json.loads(out_path.read_text()) if out_path.exists() else {}
    todo = [d for d in sorted(days) if d not in have]
    print("sessions", len(days), "to fetch", len(todo), flush=True)
    for k, d in enumerate(todo):
        syms = [c["s"] for c in days[d]["cands"]] + ["SPY"]
        nd = (dt.date.fromisoformat(d) + dt.timedelta(days=1)).isoformat()
        b = bars_multi(syms, "5Min", d + "T13:00:00Z", nd + "T01:00:00Z")
        reg = {}
        for s, v in b.items():
            keepb = []
            for x in v:
                t = dt.datetime.fromisoformat(x["t"].replace("Z", "+00:00")).astimezone(ET)
                m = t.hour * 60 + t.minute
                if t.date().isoformat() == d and 570 <= m < 960:
                    keepb.append([m, x["o"], x["h"], x["l"], x["c"], x["v"]])
            if keepb: reg[s] = keepb
        have[d] = {"cands": days[d]["cands"], "bars": reg}
        if k % 50 == 49 or k == len(todo) - 1:
            tmp = out_path.with_suffix(".tmp"); tmp.write_text(json.dumps(have)); tmp.rename(out_path)
            print(f"  intraday {k + 1}/{len(todo)}", flush=True)


# ---------------------------------------------------------------------------------------------------------
# Backtest
import inplay  # noqa: E402

COST = 0.001      # 10 bp each way on notional
SIZE = 0.10       # of start-of-day equity per position
MAXPOS = 5


def mirror(bars):
    return [[b[0], -b[1], -b[3], -b[2], -b[4], b[5]] for b in bars]


def bar_at(bars, m):
    for b in bars:
        if b[0] >= m:
            return b
    return None


def select(day, p, side):
    """side: which gap direction to select ("long" = gap-ups, "short" = gap-downs)."""
    rows = []
    for c in day["cands"]:
        bars = day["bars"].get(c["s"])
        if not bars:
            continue
        v15 = sum(b[5] for b in bars if b[0] < 585)
        rvol = v15 / (c["avgv"] * inplay.FIRST15_SHARE) if c["avgv"] > 0 else 0
        g = c["gap"] if side == "long" else -c["gap"]
        sc = inplay.inplay_score(g, rvol, {**p, "long_gap_only": True})
        if sc is not None:
            rows.append((sc, c["s"]))
    rows.sort(reverse=True)
    return [s for _, s in rows[: p["top_n"]]]


def trades_orb(bars, p, side):
    b = bars if side == "long" else mirror(bars)
    t = inplay.orb_trade(b, p)
    if not t or t["exit_m"] is None:
        return None
    e, x = abs(t["entry_px"]), abs(t["exit_px"])
    return (t["entry_m"], t["exit_m"], (x / e - 1) if side == "long" else (1 - x / e), t["why"])


def trades_momo(bars, p, side):
    """At p['start'] if close is on the gap side of VWAP, hold until a 5-min close crosses VWAP, or 15:50."""
    b = bars if side == "long" else mirror(bars)
    pv = vv = 0.0
    entry = None
    for k, c in enumerate(b):
        pv += (c[2] + c[3] + c[4]) / 3 * c[5]; vv += c[5]
        vwap = pv / vv if vv else c[4]
        if entry is None:
            if c[0] + 5 == p["start"]:
                if c[4] <= vwap or k + 1 >= len(b):
                    return None
                entry = (b[k + 1][0], b[k + 1][1])
            continue
        if c[0] >= 945 or c[4] < vwap:
            ex = (950, c[4]) if c[0] >= 945 else ((b[k + 1][0], b[k + 1][1]) if k + 1 < len(b) else (c[0] + 5, c[4]))
            e, x = abs(entry[1]), abs(ex[1])
            return (entry[0], ex[0], (x / e - 1) if side == "long" else (1 - x / e), "vwap" if c[0] < 945 else "time")
    return None


def trades_fade(bars, p, side, gap):
    """Gap fade: long a gap-down whose first 15 minutes closed up (short: gap-up whose first 15 min closed down).
    Stop at the session extreme so far; exit 15:50."""
    if (side == "long" and gap > -p["min_gap"]) or (side == "short" and gap < p["min_gap"]):
        return None
    b = bars if side == "long" else mirror(bars)
    first = [c for c in b if c[0] < 585]
    rest = [c for c in b if c[0] >= 585]
    if len(first) < 3 or not rest or first[-1][4] <= first[0][1]:
        return None
    stop = min(c[3] for c in first)
    e = rest[0][1]
    for c in rest:
        if c[3] <= stop:
            x, m, why = min(c[1], stop), c[0], "stop"; break
        if c[0] >= 945:
            x, m, why = c[4], 950, "time"; break
    else:
        return None
    e, x = abs(e), abs(x)
    return (585, m, (x / e - 1) if side == "long" else (1 - x / e), why)


def run(days, dates, strat, p, side, rng=None):
    """Daily returns (fraction of equity) and trade list. rng: random-name baseline with identical timing."""
    daily, trades = [], []
    for d in dates:
        day = days[d]
        # Fades trade against the gap: a long fade needs gap-downs, a short fade needs gap-ups.
        sel = select(day, p, ("short" if side == "long" else "long") if strat is trades_fade else side)
        cand = [t for t in ((s, strat(day["bars"][s], p, side) if strat is not trades_fade else
                             trades_fade(day["bars"][s], p, side, next(c["gap"] for c in day["cands"] if c["s"] == s))) for s in sel) if t[1]]
        cand.sort(key=lambda x: x[1][0])
        open_, r = [], 0.0
        for s, (em, xm, ret, why) in cand:
            open_ = [x for x in open_ if x > em]
            if len(open_) >= MAXPOS:
                continue
            if rng is not None:
                pool = [c["s"] for c in day["cands"] if c["s"] in day["bars"]]
                rs = rng.choice(pool)
                bb = day["bars"][rs]
                eb, xb = bar_at(bb, em), bar_at(bb, min(xm, 945))
                if not eb or not xb:
                    continue
                xpx = xb[4] if xm >= 950 else xb[1]
                ret = (xpx / eb[1] - 1) if side == "long" else (1 - xpx / eb[1])
            open_.append(xm)
            r += SIZE * (ret - 2 * COST)
            trades.append((d, s, ret - 2 * COST, why, xm - em))
        daily.append(r)
    return np.array(daily), trades


def metrics(daily, trades, ndays):
    eq = np.cumprod(1 + daily)
    dd = (eq / np.maximum.accumulate(eq) - 1).min() if len(eq) else 0
    rets = np.array([t[2] for t in trades]) if trades else np.array([0.0])
    sd = daily.std()
    return {"total_pct": 100 * (eq[-1] - 1) if len(eq) else 0, "daily_bp": 1e4 * daily.mean(), "sharpe": daily.mean() / sd * np.sqrt(252) if sd > 0 else 0,
            "maxdd_pct": 100 * dd, "trades_day": len(trades) / max(ndays, 1), "hit_pct": 100 * (rets > 0).mean(),
            "avg_win_bp": 1e4 * rets[rets > 0].mean() if (rets > 0).any() else 0, "avg_loss_bp": 1e4 * rets[rets <= 0].mean() if (rets <= 0).any() else 0,
            "avg_hold_min": float(np.mean([t[4] for t in trades])) if trades else 0}


def boot_p(daily, block=5, n=4000, seed=7):
    rng = np.random.default_rng(seed)
    if len(daily) < block * 2:
        return 1.0
    k = len(daily) // block
    means = []
    for _ in range(n):
        idx = rng.integers(0, len(daily) - block + 1, size=k)
        means.append(np.concatenate([daily[i:i + block] for i in idx]).mean())
    return float((np.array(means) <= 0).mean())


def spy_daily(days, dates):
    out = []
    for d in dates:
        b = days[d]["bars"].get("SPY")
        o, c = (bar_at(b, 570), bar_at(b, 945)) if b else (None, None)
        out.append(c[4] / o[1] - 1 if o and c else 0.0)
    return np.array(out)


def evaluate(days, dates, strat, p, side):
    d, t = run(days, dates, strat, p, side)
    rd, rt = run(days, dates, strat, p, side, rng=random.Random(11))
    m, rm = metrics(d, t, len(dates)), metrics(rd, rt, len(dates))
    m["random_total_pct"], m["random_daily_bp"], m["p_mean_le_0"] = rm["total_pct"], rm["daily_bp"], boot_p(d)
    return m


def engine_sim(days, dates, p, bypass_stop=False):
    """Replicates src/day.rs: 15-min slots 09:45-15:30, top MAXPOS with score > thr, keep while score > thr/2 or
    within 3 slots of entry, enter at the slot's bar open, flatten at 15:50."""
    thr = p["threshold"]
    daily, trades = [], []
    for d in dates:
        day = days[d]
        sel = select(day, p, "long")
        held, r = {}, 0.0
        for slot, S in enumerate(range(585, 931, 15)):
            sc = {}
            for s in sel:
                bars = [b for b in day["bars"][s] if b[0] + 5 <= S]
                t = inplay.orb_trade(day["bars"][s], p, upto=S)
                last = bars[-1][4] if bars else None
                if t is None or last is None:
                    sc[s] = -0.5
                elif t["exit_m"] is not None:
                    sc[s] = -1.0
                else:
                    sc[s] = 1.0 + min(max((last - t["or_high"]) / t["or_high"], 0), 0.05)
            top = [s for s in sorted(sc, key=lambda s: (-sc[s], s)) if sc[s] > thr][:MAXPOS]
            px = {s: (bar_at(day["bars"][s], S) or [None, None])[1] for s in sel}
            for s in list(held):
                keep = s in top or sc[s] > thr / 2 or (slot - held[s][0] < 3 and not (bypass_stop and sc[s] <= -1))
                if not keep and px[s]:
                    ret = px[s] / held[s][1] - 1 - 2 * COST
                    r += SIZE * ret; trades.append((d, s, ret, "exit", S - held[s][2])); del held[s]
            for s in top:
                if s not in held and len(held) < MAXPOS and px[s]:
                    held[s] = (slot, px[s], S)
        for s, (sl, e, S0) in held.items():
            b = bar_at(day["bars"][s], 945)
            if b:
                ret = b[4] / e - 1 - 2 * COST
                r += SIZE * ret; trades.append((d, s, ret, "flat", 950 - S0))
        daily.append(r)
    return metrics(np.array(daily), trades, len(dates))


def stage_backtest():
    days = json.loads((D / "inplay_intraday.json").read_text())
    dates = sorted(days)
    (D / "inplay_pool.json").write_text(json.dumps({d: {"candidates": days[d]["cands"]} for d in dates}))
    n = len(dates); a, b = int(n * .6), int(n * .8)
    val, test = dates[a:b], dates[b:]
    base = dict(inplay.DEFAULT)
    grids = {
        "orb": (trades_orb, [{"top_n": t, "or_minutes": o, "stop": st} for t in (5, 10, 20) for o in (15, 30) for st in ("low", "mid")]),
        "momentum": (trades_momo, [{"top_n": t, "start": st} for t in (5, 10, 20) for st in (585, 600)]),
        "fade": (trades_fade, [{"top_n": t, "min_gap": g} for t in (5, 10, 20) for g in (0.01, 0.02)]),
    }
    res = {"sessions": n, "validation": [val[0], val[-1]], "test": [test[0], test[-1]],
           "spy": {"validation_bp": 1e4 * spy_daily(days, val).mean(), "test_bp": 1e4 * spy_daily(days, test).mean(),
                   "validation_total_pct": 100 * (np.prod(1 + spy_daily(days, val)) - 1), "test_total_pct": 100 * (np.prod(1 + spy_daily(days, test)) - 1)},
           "strategies": {}}
    for name, (fn, grid) in grids.items():
        for side in ("long", "short"):
            scored = []
            for g in grid:
                p = {**base, **g}
                m = evaluate(days, val, fn, p, side)
                scored.append((m["daily_bp"], g, m))
            scored.sort(key=lambda x: -x[0])
            _, g, vm = scored[0]
            tm = evaluate(days, test, fn, {**base, **g}, side)
            res["strategies"][f"{name}_{side}"] = {"params": g, "validation": vm, "test": tm, "grid": [(x[1], round(x[0], 2)) for x in scored]}
            print(f"{name}_{side}: {g} val {vm['daily_bp']:+.1f}bp/day (rand {vm['random_daily_bp']:+.1f}) test {tm['daily_bp']:+.1f}bp/day (rand {tm['random_daily_bp']:+.1f}) p={tm['p_mean_le_0']:.2f}", flush=True)
    # ORB long sensitivity: target and VWAP filter on the chosen ORB parameters
    g0 = res["strategies"]["orb_long"]["params"]
    sens = {}
    for tr in (0.0, 2.0):
        for vf in (False, True):
            p = {**base, **g0, "target_r": tr, "vwap_filter": vf}
            sens[f"target{tr}_vwap{vf}"] = {"validation": evaluate(days, val, trades_orb, p, "long"), "test": evaluate(days, test, trades_orb, p, "long")}
    res["orb_long_sensitivity"] = sens
    pbest = {**base, **g0}
    res["engine_approx"] = {"validation": engine_sim(days, val, pbest), "test": engine_sim(days, test, pbest),
                            "test_stop_bypasses_min_hold": engine_sim(days, test, pbest, bypass_stop=True),
                            "validation_stop_bypasses_min_hold": engine_sim(days, val, pbest, bypass_stop=True)}
    out = D / "inplay_results.json"
    out.write_text(json.dumps(res, indent=1, default=float))
    print("saved", out)


if __name__ == "__main__":
    {"pool": stage_pool, "intraday": stage_intraday, "backtest": stage_backtest}[sys.argv[1]]()
