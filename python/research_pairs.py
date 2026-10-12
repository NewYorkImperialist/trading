"""Offline research: intraday pairs / stat-arb and short-side strategies vs same-policy random baselines.

Nothing here runs live. Usage: .venv/bin/python python/research_pairs.py [data/intraday_4y.json] [out.json]

Conventions (shared with python/research_intraday.py):
- 5-minute regular-session bars; a decision at minute T (minutes since 09:30 ET) uses bars that closed by T and fills at
  the open of the bar starting at T; everything is flat 10 minutes before the close (15:50 on normal days).
- 5 bp per side per leg, $100,000 base (fixed notional, no compounding), chronological 60/20/20 split by session.
"""
import itertools, json, pathlib, sys, time
import numpy as np

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import intraday as I

COST = 0.0005
BASE = 100_000.0
LEG = 0.10            # notional per leg as a fraction of BASE (dollar-neutral pair = 10% long + 10% short)
MAX_PAIRS = 5
GRID = np.arange(0, 390, 5)   # bar start minutes since 09:30
NB = len(GRID)
HAND_PAIRS = [("XLK", "AAPL"), ("XLK", "MSFT"), ("XLK", "NVDA"), ("XLF", "JPM"), ("XLE", "XOM"), ("XLV", "LLY"),
              ("XLV", "UNH"), ("XLC", "META"), ("XLC", "GOOGL"), ("XLY", "AMZN"), ("XLY", "TSLA"), ("XLP", "COST"),
              ("SPY", "QQQ"), ("SPY", "DIA"), ("QQQ", "XLK")]
SEEDS = 24


# ---------- data: per-session grids of opens/closes ----------
def grids(dates, S, symbols):
    """O[d][sym], C[d][sym]: arrays over GRID (NaN-free inside the session after forward fill; NaN before first bar)."""
    O, C, CLOSE = {}, {}, {}
    for d in dates:
        day = S[d]
        CLOSE[d] = day["close"]
        O[d], C[d] = {}, {}
        for s in symbols:
            v = day["syms"].get(s)
            if v is None:
                continue
            o = np.full(NB, np.nan); c = np.full(NB, np.nan)
            idx = (np.asarray(v["m"]) // 5).astype(int)
            ok = (idx >= 0) & (idx < NB)
            o[idx[ok]] = v["o"][ok]; c[idx[ok]] = v["c"][ok]
            # forward fill closes; a missing bar's open is the previous close
            last = np.nan
            for k in range(NB):
                if np.isnan(c[k]):
                    c[k] = last
                if np.isnan(o[k]):
                    o[k] = last if not np.isnan(last) else np.nan
                last = c[k]
            if np.isnan(c[3]):   # need the opening range bars
                continue
            O[d][s], C[d][s] = o, c
    return O, C, CLOSE


def returns_matrix(dates, C, symbols):
    """Stacked 5-min log returns per symbol over a list of sessions (within-session only)."""
    out = {s: [] for s in symbols}
    for d in dates:
        for s in symbols:
            c = C[d].get(s)
            if c is None:
                out[s].append(np.full(NB - 1, np.nan))
            else:
                out[s].append(np.diff(np.log(c)))
    return {s: np.concatenate(v) for s, v in out.items()}


# ---------- pairs ----------
def pair_stats(dates, C, a, b, N):
    """For each session index i: hedge ratio beta (OLS of A on B 5-min returns over the trailing N sessions before i)
    and sigma (std of the open-anchored spread over those sessions). Uses only data before session i."""
    ra, rb, spreads = [], [], []
    for d in dates:
        ca, cb = C[d].get(a), C[d].get(b)
        if ca is None or cb is None:
            ra.append(None); rb.append(None); spreads.append(None)
            continue
        ra.append(np.diff(np.log(ca))); rb.append(np.diff(np.log(cb)))
        spreads.append((np.log(ca), np.log(cb)))
    betas, sigmas = [None] * len(dates), [None] * len(dates)
    for i in range(len(dates)):
        win = [j for j in range(max(0, i - N), i) if ra[j] is not None]
        if len(win) < max(3, N // 2):
            continue
        x = np.concatenate([rb[j] for j in win]); y = np.concatenate([ra[j] for j in win])
        m = np.isfinite(x) & np.isfinite(y)
        if m.sum() < 100 or np.var(x[m]) <= 0:
            continue
        beta = float(np.cov(x[m], y[m])[0, 1] / np.var(x[m]))
        if not (0.2 <= beta <= 3.0):
            continue
        sp = []
        for j in win:
            la, lb = spreads[j]
            sp.append((la - la[0]) - beta * (lb - lb[0]))
        sp = np.concatenate(sp)
        sd = float(np.nanstd(sp))
        if sd > 0:
            betas[i], sigmas[i] = beta, sd
    return betas, sigmas


def zscores(dates, C, pairs, N):
    """Z[d][(a,b)] = open-anchored spread / sigma at every bar close; None where stats are unavailable."""
    Z = {d: {} for d in dates}
    for (a, b) in pairs:
        betas, sigmas = pair_stats(dates, C, a, b, N)
        for i, d in enumerate(dates):
            if betas[i] is None:
                continue
            ca, cb = C[d].get(a), C[d].get(b)
            if ca is None or cb is None:
                continue
            la, lb = np.log(ca), np.log(cb)
            Z[d][(a, b)] = ((la - la[0]) - betas[i] * (lb - lb[0])) / sigmas[i]
    return Z


def sim_pairs(days, O, CLOSE, Z, pairs, z_in, z_out, step, time_stop, z_stop=4.0):
    """Returns (daily pnl fractions, trades list). Trade: (day, pair, entry_k, exit_k, dir) where dir=+1 means
    long A / short B (entered when z < -z_in), dir=-1 short A / long B (z > z_in). Decision at bar close k-1 → fill at open k."""
    daily, trades = [], []
    for d in days:
        close_k = (CLOSE[d] - 10) // 5          # flatten at the open of this bar (15:50 normally)
        zd = Z[d]
        open_ = {}                               # pair -> (entry_k, dir)
        pnl = 0.0
        used = set()
        for k in range(3, close_k + 1, step // 5):
            if k >= close_k:
                break
            T_k = k                               # fill bar index
            zprev = {p: zd[p][k - 1] for p in pairs if p in zd and np.isfinite(zd[p][k - 1])}
            # exits
            for p in list(open_):
                ek, dr = open_[p]
                z = zprev.get(p)
                if z is None:
                    continue
                if abs(z) < z_out or abs(z) > z_stop or (time_stop and (k - ek) * 5 >= time_stop) or (dr == 1 and z > z_out) or (dr == -1 and z < -z_out):
                    pnl += leg_pnl(O, d, p, ek, T_k, dr)
                    trades.append((d, p, ek, T_k, dr)); del open_[p]
            # entries, strongest |z| first; a symbol may appear in only one open pair
            if k * 5 > CLOSE[d] - 60:
                continue
            cand = sorted(((abs(z), p, z) for p, z in zprev.items() if abs(z) > z_in and abs(z) < z_stop and p not in open_ and p not in used), reverse=True)
            for _, p, z in cand:
                if len(open_) >= MAX_PAIRS:
                    break
                busy = {s for q in open_ for s in q}
                if p[0] in busy or p[1] in busy:
                    continue
                if not (np.isfinite(O[d][p[0]][T_k]) and np.isfinite(O[d][p[1]][T_k])):
                    continue
                open_[p] = (T_k, -1 if z > 0 else 1); used.add(p)
        for p, (ek, dr) in list(open_.items()):
            pnl += leg_pnl(O, d, p, ek, close_k, dr)
            trades.append((d, p, ek, close_k, dr))
        daily.append(pnl / BASE)
    return np.array(daily), trades


def leg_pnl(O, d, p, ek, xk, dr):
    """Dollar P&L of a dollar-neutral pair with LEG*BASE per leg, 5 bp per side per leg."""
    a, b = p
    pa0, pa1, pb0, pb1 = O[d][a][ek], O[d][a][xk], O[d][b][ek], O[d][b][xk]
    if not all(np.isfinite([pa0, pa1, pb0, pb1])):
        return 0.0
    n = LEG * BASE
    ra, rb = pa1 / pa0 - 1, pb1 / pb0 - 1
    gross = dr * n * (ra - rb)
    cost = n * COST * 2 + n * COST * ((1 + ra) + (1 + rb))
    return gross - cost


def random_pairs(days, O, CLOSE, trades, pairs, seed, mode):
    """Same entry/exit bars as `trades`. mode 'pair': random pair (from `pairs`, both legs priced) and random direction;
    mode 'dir': same pair, random direction."""
    rng = np.random.default_rng(seed)
    by_day = {}
    for t in trades:
        by_day.setdefault(t[0], []).append(t)
    out = []
    for d in days:
        pnl = 0.0
        for (_, p, ek, xk, dr) in by_day.get(d, []):
            if mode == "pair":
                avail = [q for q in pairs if q[0] in O[d] and q[1] in O[d]]
                q = avail[rng.integers(len(avail))]
                pnl += leg_pnl(O, d, q, ek, xk, 1 if rng.random() < .5 else -1)
            else:
                pnl += leg_pnl(O, d, p, ek, xk, 1 if rng.random() < .5 else -1)
        out.append(pnl / BASE)
    return np.array(out)


def data_driven_pairs(train_days, C, symbols, k=10):
    """Top-k most correlated 5-min return pairs on the TRAINING split, excluding hand-picked ones."""
    R = returns_matrix(train_days, C, symbols)
    hand = {tuple(sorted(p)) for p in HAND_PAIRS}
    scored = []
    for a, b in itertools.combinations(symbols, 2):
        x, y = R[a], R[b]
        m = np.isfinite(x) & np.isfinite(y)
        if m.sum() < 1000:
            continue
        r = float(np.corrcoef(x[m], y[m])[0, 1])
        if tuple(sorted((a, b))) not in hand:
            scored.append((r, (a, b)))
    scored.sort(reverse=True)
    return [p for _, p in scored[:k]], scored[:k]


# ---------- shorts ----------
def sim_model_shorts(dates, S, model, enter, keep, min_hold=3, shuffle_seed=None, step=15):
    """Mirror of research_intraday.sim (policy d_half) on the SHORT side: short the bottom-5 with score < enter (<0),
    keep while score < keep or inside the minimum hold; 10% per position; flat 10 min before close."""
    rng = np.random.default_rng(shuffle_seed) if shuffle_seed is not None else None
    daily, ntr = [], 0
    for d in dates:
        day = S[d]; close = day["close"]
        n = BASE * I.WEIGHT
        sc = {s: I.score(model, v["F"]) for s, v in day["syms"].items()}
        held, pnl = {}, 0.0

        def px(s, minute):
            v = day["syms"][s]; i = v["at"].get(minute)
            if i is not None:
                return v["o"][i]
            j = np.searchsorted(v["m"], minute) - 1
            return v["c"][j] if j >= 0 else None

        def cover(s, minute):
            nonlocal pnl, ntr
            entry, _, _ = held.pop(s)
            r = px(s, minute) / entry - 1
            pnl += -n * r - n * (1 + r) * COST
            ntr += 1

        for T in range(15, close - 30 + 1, step):
            avail = {}
            for s, v in day["syms"].items():
                k, e = v["at"].get(T - 5), v["at"].get(T)
                if k is not None and e is not None:
                    avail[s] = sc[s][k]
            if rng is not None and avail:
                keys = list(avail); avail = dict(zip(keys, rng.permutation([avail[q] for q in keys])))
            ranked = [s for s, x in sorted(avail.items(), key=lambda kv: kv[1]) if x < enter][:I.POSITIONS]
            for s in list(held):
                e, t0, c = held[s]; held[s] = (e, t0, c + 1)
                if s in ranked or c + 1 <= min_hold or avail.get(s, np.inf) < keep:
                    continue
                cover(s, T)
            for s in ranked:
                if len(held) >= I.POSITIONS:
                    break
                if s not in held:
                    held[s] = (day["syms"][s]["o"][day["syms"][s]["at"][T]], T, 0); pnl -= n * COST
        for s in list(held):
            cover(s, close - 10)
        daily.append(pnl / BASE)
    return np.array(daily), ntr


def sim_orb_short(days, O, C, H, L, CLOSE, symbols, or_bars=3, stop="high"):
    """ORB short: opening range = first `or_bars` bars; short at the next open after a bar closes below the OR low
    (from 09:45 to 15:00), stop at OR high (or OR mid) on bar highs (filled at the stop), else cover at close-10.
    One entry per symbol per day, max 5 concurrent, 10% each. Returns daily, trades (day, sym, ek, xk, r_short)."""
    daily, trades = [], []
    for d in days:
        close_k = (CLOSE[d] - 10) // 5
        pnl, open_, done = 0.0, {}, set()
        n = BASE * 0.10
        for k in range(or_bars, close_k + 1):
            # stops / exits on bar k (intrabar high vs stop)
            for s in list(open_):
                ek, entry, stp = open_[s]
                if k >= close_k:
                    r = O[d][s][close_k] / entry - 1; xk = close_k
                elif H[d][s][k] >= stp:
                    r = stp / entry - 1; xk = k
                else:
                    continue
                pnl += -n * r - n * COST * (2 + r); trades.append((d, s, ek, xk, -r)); del open_[s]
            if k >= close_k or k * 5 > 330 or k < or_bars + 1:
                continue
            for s in symbols:
                if s in open_ or s in done or s not in O[d] or len(open_) >= MAX_PAIRS:
                    continue
                orh, orl = np.nanmax(H[d][s][:or_bars]), np.nanmin(L[d][s][:or_bars])
                if C[d][s][k - 1] < orl and np.isfinite(O[d][s][k]):
                    stp = orh if stop == "high" else (orh + orl) / 2
                    open_[s] = (k, O[d][s][k], stp); done.add(s)
        for s, (ek, entry, _) in open_.items():
            r = O[d][s][close_k] / entry - 1
            pnl += -n * r - n * COST * (2 + r); trades.append((d, s, ek, close_k, -r))
        daily.append(pnl / BASE)
    return np.array(daily), trades


def random_shorts(days, O, CLOSE, trades, symbols, seed):
    """Same entry/exit bars as `trades`, random available symbol, shorted (time exit at the same bar, no stop)."""
    rng = np.random.default_rng(seed)
    by = {}
    for t in trades:
        by.setdefault(t[0], []).append(t)
    out = []
    n = BASE * 0.10
    for d in days:
        pnl = 0.0
        for (_, _, ek, xk, _) in by.get(d, []):
            av = [s for s in symbols if s in O[d] and np.isfinite(O[d][s][ek]) and np.isfinite(O[d][s][xk])]
            s = av[rng.integers(len(av))]
            r = O[d][s][xk] / O[d][s][ek] - 1
            pnl += -n * r - n * COST * (2 + r)
        out.append(pnl / BASE)
    return np.array(out)


# ---------- stats ----------
def stats(daily, ntrades=None, cost_drag=None):
    eq = np.cumsum(daily) + 1
    peak = np.maximum.accumulate(eq)
    sd = daily.std()
    out = {"total_pct": float(daily.sum() * 100), "daily_bp": float(daily.mean() * 1e4),
           "sharpe": float(daily.mean() / sd * np.sqrt(252)) if sd > 0 else 0.0,
           "maxdd_pct": float((eq / peak - 1).min() * 100)}
    if ntrades is not None:
        out["trades_per_day"] = ntrades / max(1, len(daily))
    if cost_drag is not None:
        out["cost_drag_bp_day"] = cost_drag
    return out


def block_boot_p(x, n=4000, block=5, seed=0):
    """P(mean <= 0) by circular block bootstrap (small = significant positive mean)."""
    rng = np.random.default_rng(seed)
    T = len(x)
    if T < 10:
        return float("nan")
    nb = int(np.ceil(T / block))
    starts = rng.integers(0, T, size=(n, nb))
    idx = (starts[:, :, None] + np.arange(block)[None, None, :]) % T
    means = x[idx.reshape(n, -1)[:, :T]].mean(1)
    return float((means <= 0).mean())


def main():
    data = pathlib.Path(sys.argv[1] if len(sys.argv) > 1 else I.ROOT / "data/intraday_4y.json")
    out_path = pathlib.Path(sys.argv[2] if len(sys.argv) > 2 else "research_pairs.json")
    t0 = time.time()
    obj = json.loads(data.read_text())
    print("loaded", data, f"{time.time() - t0:.0f}s", flush=True)
    dates, S, X, Y, meta = I.build(obj)
    symbols = [s for s in I.UNIVERSE if s in obj["bars"]]
    # highs/lows on the grid for ORB stops (from the raw bars, regular session)
    H, L = {}, {}
    raw = {s: I.by_session(v) for s, v in obj["bars"].items()}
    del obj
    O, C, CLOSE = grids(dates, S, symbols)
    for d in dates:
        H[d], L[d] = {}, {}
        for s in O[d]:
            h = np.full(NB, np.nan); l = np.full(NB, np.nan)
            for b in raw[s].get(d, []):
                m = I.et_minute(I.parse_t(b["t"]))
                if 0 <= m < 390 and m % 5 == 0:
                    h[m // 5] = b["h"]; l[m // 5] = b["l"]
            # missing bars: use the forward-filled close
            bad = ~np.isfinite(h); h[bad] = C[d][s][bad]; l[bad] = C[d][s][bad]
            H[d][s], L[d][s] = h, l
    del raw
    n = len(dates); a, b = int(n * .6), int(n * .8)
    train, val, test = dates[:a], dates[a + 1:b], dates[b + 1:]
    print(f"sessions {n}: train {train[0]}..{train[-1]} val {val[0]}..{val[-1]} test {test[0]}..{test[-1]}  build {time.time() - t0:.0f}s", flush=True)
    res = {"sessions": n, "split": {"train": [train[0], train[-1]], "val": [val[0], val[-1]], "test": [test[0], test[-1]]}}

    # ---- PAIRS ----
    dd_pairs, dd_scores = data_driven_pairs(train, C, symbols)
    res["data_driven_pairs"] = [{"pair": list(p), "corr": r} for r, p in dd_scores]
    sets = {"hand": HAND_PAIRS, "data": dd_pairs, "both": HAND_PAIRS + [p for p in dd_pairs if p not in HAND_PAIRS]}
    allp = sets["both"]
    Zs = {N: zscores(dates, C, allp, N) for N in (5, 20)}
    print(f"z-scores done {time.time() - t0:.0f}s", flush=True)
    grid = list(itertools.product(sets, (5, 20), (1.5, 2.0, 2.5), (0.0, 0.5), (60, 0), (5, 15)))
    rows = []
    for (sname, N, zin, zout, tstop, step) in grid:
        pairs = sets[sname]
        dv, tv = sim_pairs(val, O, CLOSE, Zs[N], pairs, zin, zout, step, tstop)
        rnd = np.mean([random_pairs(val, O, CLOSE, tv, pairs, s, "pair") for s in range(8)], axis=0)
        rows.append({"cfg": [sname, N, zin, zout, tstop, step], "val_bp": float(dv.mean() * 1e4), "val_rand_bp": float(rnd.mean() * 1e4),
                     "val_gap_bp": float((dv - rnd).mean() * 1e4), "trades": len(tv)})
    print(f"pairs grid {len(grid)} configs {time.time() - t0:.0f}s", flush=True)
    res["pairs_grid"] = rows

    def full_eval(cfg):
        sname, N, zin, zout, tstop, step = cfg
        pairs = sets[sname]
        out = {"cfg": cfg}
        for name, days in (("val", val), ("test", test)):
            dly, tr = sim_pairs(days, O, CLOSE, Zs[N], pairs, zin, zout, step, tstop)
            rp = np.array([random_pairs(days, O, CLOSE, tr, pairs, s, "pair") for s in range(SEEDS)])
            rd = np.array([random_pairs(days, O, CLOSE, tr, pairs, s, "dir") for s in range(SEEDS)])
            rpm, rdm = rp.mean(0), rd.mean(0)
            drag = len(tr) * 4 * LEG * COST / max(1, len(days)) * 1e4
            out[name] = {**stats(dly, len(tr), drag),
                         "random_pair_bp": float(rpm.mean() * 1e4), "random_dir_bp": float(rdm.mean() * 1e4),
                         "gap_vs_random_pair_bp": float((dly - rpm).mean() * 1e4), "gap_vs_random_dir_bp": float((dly - rdm).mean() * 1e4),
                         "p_gap_pair": block_boot_p(dly - rpm), "p_gap_dir": block_boot_p(dly - rdm), "p_mean": block_boot_p(dly),
                         "gross_bp": float(dly.mean() * 1e4 + drag)}
        return out

    best = max(rows, key=lambda r: r["val_gap_bp"])
    best_net = max(rows, key=lambda r: r["val_bp"])
    best15 = max((r for r in rows if r["cfg"][5] == 15), key=lambda r: r["val_gap_bp"])
    res["pairs_best_gap"] = full_eval(best["cfg"])
    res["pairs_best_net"] = full_eval(best_net["cfg"]) if best_net["cfg"] != best["cfg"] else res["pairs_best_gap"]
    res["pairs_best_15m"] = full_eval(best15["cfg"]) if best15["cfg"] not in (best["cfg"], best_net["cfg"]) else (res["pairs_best_gap"] if best15["cfg"] == best["cfg"] else res["pairs_best_net"])
    # validation-to-test consistency across configs (cheap: test gap for the top 12 by validation gap)
    top = sorted(rows, key=lambda r: -r["val_gap_bp"])[:12]
    for r in top:
        sname, N, zin, zout, tstop, step = r["cfg"]
        dt_, tt = sim_pairs(test, O, CLOSE, Zs[N], sets[sname], zin, zout, step, tstop)
        rt = np.mean([random_pairs(test, O, CLOSE, tt, sets[sname], s, "pair") for s in range(8)], axis=0)
        r["test_gap_bp"] = float((dt_ - rt).mean() * 1e4); r["test_bp"] = float(dt_.mean() * 1e4)
    res["pairs_top12"] = top
    res["pairs_val_beats_random_share"] = float(np.mean([r["val_gap_bp"] > 0 for r in rows]))
    print(f"pairs eval {time.time() - t0:.0f}s", flush=True)

    # ---- SHORTS (i): ridge model refit on the 4y training split, bottom-k shorts with d_half ----
    di = np.array([m[0] for m in meta])
    tr_mask = di < a - 1
    model = I.fit(X[tr_mask], Y[tr_mask], 1000.0)
    va_scores = np.column_stack([np.ones(len(X)), (X - model["mean"]) / model["std"]]) @ np.array(model["coef"])
    vmask = (di > a) & (di < b)
    thr = float(np.quantile(va_scores[vmask], 0.05))      # bottom 5% of validation scores
    res["short_model"] = {"threshold": thr, "ridge": 1000.0}
    for name, days in (("val", val), ("test", test)):
        dly, ntr = sim_model_shorts(days, S, model, thr, thr / 2)
        rnd = np.array([sim_model_shorts(days, S, model, thr, thr / 2, shuffle_seed=s)[0] for s in range(12)])
        rm = rnd.mean(0)
        res["short_model"][name] = {**stats(dly, ntr, ntr * 2 * 0.10 * COST / max(1, len(days)) * 1e4), "random_bp": float(rm.mean() * 1e4),
                                    "gap_bp": float((dly - rm).mean() * 1e4), "p_gap": block_boot_p(dly - rm), "p_mean": block_boot_p(dly)}
    print(f"model shorts {time.time() - t0:.0f}s", flush=True)

    # ---- SHORTS (ii): ORB short; choose OR length / stop on validation ----
    orb_rows = []
    for orb, stp in itertools.product((3, 6), ("high", "mid")):
        dv, tv = sim_orb_short(val, O, C, H, L, CLOSE, symbols, orb, stp)
        rv = np.mean([random_shorts(val, O, CLOSE, tv, symbols, s) for s in range(8)], axis=0)
        orb_rows.append({"cfg": [orb, stp], "val_bp": float(dv.mean() * 1e4), "val_gap_bp": float((dv - rv).mean() * 1e4)})
    bo = max(orb_rows, key=lambda r: r["val_gap_bp"])
    res["orb_short_grid"] = orb_rows
    res["orb_short_best"] = {"cfg": bo["cfg"]}
    for name, days in (("val", val), ("test", test)):
        dly, tr = sim_orb_short(days, O, C, H, L, CLOSE, symbols, *bo["cfg"])
        rnd = np.array([random_shorts(days, O, CLOSE, tr, symbols, s) for s in range(SEEDS)])
        rm = rnd.mean(0)
        res["orb_short_best"][name] = {**stats(dly, len(tr), len(tr) * 2 * 0.10 * COST / max(1, len(days)) * 1e4), "random_bp": float(rm.mean() * 1e4),
                                       "gap_bp": float((dly - rm).mean() * 1e4), "p_gap": block_boot_p(dly - rm), "p_mean": block_boot_p(dly)}
    print(f"orb shorts {time.time() - t0:.0f}s", flush=True)
    out_path.write_text(json.dumps(res, indent=1, default=str))
    print("wrote", out_path)


if __name__ == "__main__":
    main()
