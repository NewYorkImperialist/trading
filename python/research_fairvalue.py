"""Offline: short-horizon fair-value models for the simulated market makers (src/mmsim.rs BTC, src/wholesale.rs US
stocks). Research only; nothing here trades. numpy only.

Usage:
  .venv/bin/python python/fv_fetch.py btc && .venv/bin/python python/fv_fetch.py coinbase   # data (read-only)
  .venv/bin/python python/fv_fetch.py stocks --days 3
  .venv/bin/python python/research_fairvalue.py btc    [--data data/mm_fly] [--export models/fv-btc-v1.json]
  .venv/bin/python python/research_fairvalue.py stocks [--export models/fv-us-v1.json]

What it does, per market:
  1. Rebuilds exactly what the Rust simulator can see at decision time g (past-only, see python/fairvalue.py):
     BTC: Kraken 1 s top-10 REST snapshots + Kraken trades replayed like mmsim.rs TopHistory (trades move the top of
          book between snapshots), Coinbase BTC-USD prints (the second-venue lead; REST history stands in for the live
          ticker), optional Kraken L2 websocket book (the recorder's -l2 stream, same process on Fly).
     US:  IEX quotes + IEX trades (the only live feed the wholesaler has) and the wholesale.rs NBBO proxy; SPY/QQQ lead.
  2. Targets: reference-mid change in bp over +1 s, +5 s, +30 s. BTC truth = the sim's own Kraken mid. US truth =
     the SIP NBBO mid (15-min-delayed historical), measured from the proxy mid the sim uses at g.
  3. Walk-forward: BTC by hour, US by session; train on everything before the test block, purge rows whose label
     reaches into it. Ridge per horizon (lambda by inner time-ordered validation); stump ensemble as a challenger.
  4. Baselines: plain mid (zero change), L1 microprice, and the simulator's current hand-built fair value.
  5. Market-making test. BTC: python/mm_backtest.py queue simulator quoting around each fair value.
     US: synthetic retail orders priced like wholesale.rs decide(), markouts on SIP truth.
Reports go to data/fv/report_<market>.json; models to models/fv-*.json (gitignored, like the other models).
"""
import argparse, bisect, glob, gzip, json, math, os, pathlib, sys, time, zlib
import numpy as np

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import fairvalue as F
import mm_backtest as MB

ROOT = pathlib.Path(__file__).resolve().parent.parent
FV = ROOT / "data/fv"
HORIZONS = (1, 5, 30)
TICK = 0.1


def log(*a):
    print(*a, file=sys.stderr, flush=True)


# ================================================================================================ BTC: data
def move_book(bids, asks, px, qty, buy, tick=TICK):
    """mmsim.rs MarketSim::move_book on [[px, qty], ...] lists (best first): a taker trade eats the touch."""
    eps = tick * 1e-3
    if not buy:
        bids = [l for l in bids if l[0] <= px + eps]
        if not bids or bids[0][0] < px - eps:
            bids.insert(0, [px, 0.0])
        else:
            bids[0] = [bids[0][0], max(bids[0][1] - qty, 0.0)]
        if asks and asks[0][0] <= bids[0][0] + eps:
            asks = [l for l in asks if l[0] > bids[0][0] + eps]
        if not asks:
            asks = [[bids[0][0] + tick, 0.0]]
    else:
        asks = [l for l in asks if l[0] >= px - eps]
        if not asks or asks[0][0] > px + eps:
            asks.insert(0, [px, 0.0])
        else:
            asks[0] = [asks[0][0], max(asks[0][1] - qty, 0.0)]
        if bids and bids[0][0] >= asks[0][0] - eps:
            bids = [l for l in bids if l[0] < asks[0][0] - eps]
        if not bids:
            bids = [[asks[0][0] - tick, 0.0]]
    return bids, asks


def replay_top(ev):
    """TopHistory as mmsim.rs builds it: a record per snapshot and per trade (after move_book), times monotone."""
    T, B, A, QB, QA = [], [], [], [], []
    bids = asks = None
    last = -1e18
    for e in ev:
        t = max(e[0], last)
        if e[1] == 0:
            bids, asks = [list(x) for x in e[2]], [list(x) for x in e[3]]
        elif bids is not None:
            bids, asks = move_book(bids, asks, e[2], e[3], e[4] != "sell")
        else:
            continue
        last = t
        T.append(t); B.append(bids[0][0]); A.append(asks[0][0]); QB.append(bids[0][1]); QA.append(asks[0][1])
    return {k: np.asarray(v, float) for k, v in zip(("t", "bid", "ask", "qb", "qa"), (T, B, A, QB, QA))}


def load_btc(data):
    ev, files = MB.load(data, "BTC-USD")
    snaps = [e for e in ev if e[1] == 0]
    L = 10
    S = {k: np.zeros((len(snaps), L)) for k in ("bp", "bq", "ap", "aq")}
    for i, e in enumerate(snaps):
        for side, (pk, qk) in ((e[2], ("bp", "bq")), (e[3], ("ap", "aq"))):
            for j, (p, q) in enumerate(side[:L]):
                S[pk][i, j], S[qk][i, j] = p, q
            for j in range(len(side), L):          # pad: repeat the last price with zero size
                S[pk][i, j] = S[pk][i, len(side) - 1]
    S["t"] = np.array([e[0] for e in snaps], float)
    tr = [e for e in ev if e[1] == 1]
    T = {"t": np.array([e[0] for e in tr], float), "p": np.array([e[2] for e in tr]), "q": np.array([e[3] for e in tr]),
         "side": np.array([1.0 if e[4] == "buy" else -1.0 for e in tr])}
    top = replay_top(ev)
    top["mid"] = (top["bid"] + top["ask"]) / 2
    cb = None
    p = FV / "coinbase_BTC-USD.npz"
    if p.exists():
        z = np.load(p)
        o = np.argsort(z["t"], kind="stable")
        cb = {"t": z["t"][o], "p": z["p"][o], "q": z["s"][o], "side": z["side"][o]}
    log(f"btc: {len(files)} hour files, {len(snaps)} snapshots, {len(tr)} trades, top records {len(top['t'])}, "
        f"coinbase {0 if cb is None else len(cb['t'])} prints")
    return ev, S, T, top, cb


def kraken_crc(bids, asks):
    def f(s):
        return s.replace(".", "").lstrip("0")
    a = sorted(asks.items(), key=lambda x: float(x[0]))[:10]
    b = sorted(bids.items(), key=lambda x: -float(x[0]))[:10]
    return zlib.crc32("".join(f(p) + f(q) for p, q in a + b).encode()) & 0xFFFFFFFF


def load_l2(data, depth=10, top_n=3):
    """Rebuild the Kraken L2 book (websocket book-10 deltas) and per-event flow at the top `top_n` levels.
    Returns arrays over events: t (recv ms), b, qb, a, qa (L1 after the event), add_b, cut_b, add_a, cut_a,
    and the checksum match rate on deltas that carry one."""
    files = sorted(glob.glob(os.path.join(data, "mm", "BTC-USD-l2", "*", "*.jsonl.gz")))
    out = {k: [] for k in ("t", "b", "qb", "a", "qa", "add_b", "cut_b", "add_a", "cut_a")}
    bids, asks, ok = {}, {}, False
    crc_ok = crc_n = 0
    for f in files:
        try:
            fh = gzip.open(f, "rt")
            lines = list(fh)
        except (OSError, EOFError):
            continue
        for line in lines:
            try:
                r = json.loads(line)
            except ValueError:
                continue
            k = r.get("k")
            if k == "s":
                bids = {x[0]: x[1] for x in r["b"]}
                asks = {x[0]: x[1] for x in r["a"]}
                ok = True
            elif k == "d" and ok:
                flow = [0.0, 0.0, 0.0, 0.0]
                for side, book, ia in ((r.get("b", []), bids, 0), (r.get("a", []), asks, 2)):
                    if not side:
                        continue
                    top = sorted(book, key=(lambda p: -float(p)) if ia == 0 else float)[:top_n]
                    worst = float(top[-1]) if len(top) >= top_n else None
                    for x in side:
                        p, q = x[0], x[1]
                        old = float(book.get(p, 0.0))
                        if float(q) == 0.0:
                            book.pop(p, None)
                        else:
                            book[p] = q
                        if len(x) > 3:                      # republish: a level re-entering the window, not new flow
                            continue
                        inside = worst is None or (float(p) >= worst if ia == 0 else float(p) <= worst)
                        if inside:
                            d = float(q) - old
                            flow[ia + (0 if d > 0 else 1)] += abs(d)
                    keep = sorted(book, key=(lambda p: -float(p)) if ia == 0 else float)[:depth]
                    if len(book) > depth:
                        for p in [p for p in book if p not in set(keep)]:
                            book.pop(p)
                if "c" in r and crc_n < 3000:
                    crc_n += 1
                    crc_ok += kraken_crc(bids, asks) == int(r["c"])
                if not bids or not asks:
                    continue
                bb = max(bids, key=float); aa = min(asks, key=float)
                out["t"].append(r["r"] / 1000.0)
                out["b"].append(float(bb)); out["qb"].append(float(bids[bb])); out["a"].append(float(aa)); out["qa"].append(float(asks[aa]))
                for kk, v in zip(("add_b", "cut_b", "add_a", "cut_a"), flow):
                    out[kk].append(v)
    o = {k: np.asarray(v, float) for k, v in out.items()}
    o["crc_match"] = crc_ok / crc_n if crc_n else float("nan")
    log(f"l2: {len(files)} hour files, {len(o['t'])} book events, checksum match {o['crc_match']:.3f} on {crc_n} deltas")
    return o


# ================================================================================================ BTC: features
BTC_FEATURES = ["spread_bp", "micro1_bp", "wmid3_bp", "wmid5_bp", "wmid10_bp", "imb1", "imb3", "imb5", "imb10",
                "tfi1", "tfi5", "tfi30", "tfisv5", "tfisv30", "last_trade_bp", "ret1", "ret5", "ret30", "ret120", "rv60",
                "ofi5", "ofi30", "cb_lead_bp", "cb_ret1", "cb_ret5", "cb_tfi5"]
L2_FEATURES = ["l2_mid_bp", "l2_micro_bp", "l2_ofi5", "l2_flow5", "l2_rate5"]
BASIS_ALPHA = 0.03


def btc_features(g, S, T, top, cb, l2=None, trade_delay=0.0, venue_delay=0.0):
    """Feature matrix at decision times g (ms, ascending) from data with timestamps <= g only."""
    g = np.asarray(g, float)
    i = F.asof(top["t"], g)
    ok = i >= 0
    i = np.maximum(i, 0)
    b, a, qb, qa = top["bid"][i], top["ask"][i], top["qb"][i], top["qa"][i]
    m = (b + a) / 2
    f = {}
    l1 = F.book_features(b[:, None], qb[:, None], a[:, None], qa[:, None], depths=(1,))
    f["spread_bp"], f["micro1_bp"], f["imb1"] = l1["spread_bp"], l1["micro1_bp"], l1["imb1"]
    j = np.maximum(F.asof(S["t"], g), 0)
    ok &= F.asof(S["t"], g) >= 0
    bk = F.book_features(S["bp"][j], S["bq"][j], S["ap"][j], S["aq"][j], depths=(3, 5, 10))
    for k in (3, 5, 10):
        f[f"imb{k}"] = bk[f"imb{k}"]
        f[f"wmid{k}_bp"] = F.bp(bk["mid"] * (1 + bk[f"wmid{k}_bp"] / 1e4), m)
    f.update(F.trade_flow(T["t"], T["q"], T["side"], g, (1000., 5000., 30000.), trade_delay))
    del f["tfisv1"]
    f["last_trade_bp"] = F.last_print_bp(T["t"], T["p"], g, m, 30000., trade_delay)
    for L in (1, 5, 30, 120):
        f[f"ret{L}"] = F.past_return_bp(top["t"], top["mid"], g, L * 1000.)
    f["rv60"] = F.realized_vol_bp(top["t"], top["mid"], g, 60000.)
    e = F.ofi_events(top["bid"], top["qb"], top["ask"], top["qa"])
    ce = F.csum(e)
    for w in (5, 30):
        f[f"ofi{w}"] = F.window_sum(top["t"], ce, g, w * 1000.)
    vm, have = venue_mid(cb, g, venue_delay)
    # Basis (Coinbase − Kraken level gap): EWMA updated once per Kraken book snapshot, read as of g. Grid-independent.
    vs, hs = venue_mid(cb, S["t"], venue_delay)
    ks = top["mid"][np.maximum(F.asof(top["t"], S["t"]), 0)]
    bs = F.ewma_basis(np.where(hs, vs - ks, 0.0), hs, BASIS_ALPHA)
    basis = np.where(j >= 0, bs[np.maximum(F.asof(S["t"], g), 0)], np.nan)
    f["cb_lead_bp"] = np.where(have & np.isfinite(basis), F.bp(vm - np.nan_to_num(basis), m), 0.0)
    for L in (1, 5):
        if cb is None:
            f[f"cb_ret{L}"] = np.zeros(len(g))
        else:
            f[f"cb_ret{L}"] = np.where(have, F.past_return_bp(cb["t"], cb["p"], g - venue_delay, L * 1000.), 0.0)
    f["cb_tfi5"] = F.trade_flow(cb["t"], cb["q"], cb["side"], g, (5000.,), venue_delay)["tfi5"] if cb is not None else np.zeros(len(g))
    names = list(BTC_FEATURES)
    if l2 is not None:
        k = F.asof(l2["t"], g)
        okl = (k >= 0) & (g - l2["t"][np.maximum(k, 0)] < 5000.)
        k = np.maximum(k, 0)
        lb = F.book_features(l2["b"][k, None], l2["qb"][k, None], l2["a"][k, None], l2["qa"][k, None], depths=(1,))
        f["l2_mid_bp"] = np.where(okl, F.bp(lb["mid"], m), 0.0)
        f["l2_micro_bp"] = np.where(okl, F.bp(lb["mid"] * (1 + lb["micro1_bp"] / 1e4), m), 0.0)
        e2 = F.csum(F.ofi_events(l2["b"], l2["qb"], l2["a"], l2["qa"]))
        f["l2_ofi5"] = F.window_sum(l2["t"], e2, g, 5000.)
        up = F.csum(l2["add_b"] + l2["cut_a"]); dn = F.csum(l2["add_a"] + l2["cut_b"])
        f["l2_flow5"] = F.ratio(F.window_sum(l2["t"], up, g, 5000.), F.window_sum(l2["t"], dn, g, 5000.))
        f["l2_rate5"] = np.log1p(F.window_sum(l2["t"], F.csum(np.ones(len(l2["t"]))), g, 5000.))
        names += L2_FEATURES
        ok &= okl
    X = np.column_stack([f[n] for n in names])
    return X, names, m, ok, {"vm": vm, "have_vm": have, "basis": basis, "b": b, "a": a, "qb": qb, "qa": qa}


def venue_mid(cb, g, delay=0.0, max_age=5000.0):
    """Last Coinbase print at or before g - delay, if not older than max_age (the sim's VenueHistory::at)."""
    if cb is None:
        return np.zeros(len(g)), np.zeros(len(g), bool)
    k = F.asof(cb["t"], g, delay)
    have = (k >= 0) & ((g - delay) - cb["t"][np.maximum(k, 0)] <= max_age)
    return cb["p"][np.maximum(k, 0)], have


def mmsim_fair_bp(g, top, T, aux, m, w_imb=0.3, w_mom=0.2, w_lead=0.5):
    """mmsim.rs fair_value(): micro + w_imb·imbalance(2 s)·avg_move(1 s, 600 s) + w_mom·(mid − mid(−1 s)) + w_lead·lead."""
    b, a, qb, qa = aux["b"], aux["a"], aux["qb"], aux["qa"]
    w = qb + qa
    micro = np.where(w > 0, (b * qa + a * qb) / np.where(w > 0, w, 1), m)
    imb = F.trade_flow(T["t"], T["q"], T["side"], g, (2000.,))["tfi2"]
    sig = avg_move_1s(top, g)
    prev = top["mid"][np.maximum(F.asof(top["t"], g - 1000.), 0)]
    prev = np.where(F.asof(top["t"], g - 1000.) >= 0, prev, m)
    lead = np.where(aux["have_vm"] & np.isfinite(aux["basis"]), aux["vm"] - m - np.nan_to_num(aux["basis"]), 0.0)
    fair = micro + w_imb * imb * sig + w_mom * (m - prev) + w_lead * lead
    return F.bp(fair, m)


def avg_move_1s(top, g, window=600000.0):
    """PastView::avg_move(1, 600 000): mean |mid(t + 1 s) − mid(t)| for t = end − 1 s, end − 2 s, … (end = whole second)."""
    end = np.floor(g / 1000.) * 1000.
    first = top["t"][0]
    s, n = np.zeros(len(g)), np.zeros(len(g))
    for k in range(1, int(window // 1000) + 1):
        t = end - k * 1000.
        okk = t >= first
        i0, i1 = F.asof(top["t"], t), F.asof(top["t"], t + 1000.)
        d = np.abs(top["mid"][np.maximum(i1, 0)] - top["mid"][np.maximum(i0, 0)])
        s += np.where(okk & (i0 >= 0), d, 0.0)
        n += okk & (i0 >= 0)
    return np.where(n >= 5, s / np.maximum(n, 1), 0.0)


def targets(top, g, m, horizons=HORIZONS):
    Y = {}
    tmax = top["t"][-1]
    for h in horizons:
        k = F.asof(top["t"], g + h * 1000.)
        Y[h] = np.where(g + h * 1000. <= tmax, F.bp(top["mid"][k], m), np.nan)
    return Y


# ================================================================================================ walk-forward
def walk_forward(X, Y, blocks, base, min_train=3, stumps=True, purge_ms=None, g=None):
    """blocks: block id per row (hour or session), ascending in time. base: {name: raw baseline yhat_bp}.
    Returns OOS predictions per horizon and model/baseline name, per-block metrics, the fitted models per block."""
    ub = np.unique(blocks)
    tests = ub[min_train:]
    P = {h: {k: np.full(len(blocks), np.nan) for k in ["ridge", "stumps", *base, *[b + "_scaled" for b in base]]} for h in Y}
    per_block, models = [], {}
    for tb in tests:
        te = blocks == tb
        t0 = g[te].min()
        for h, y in Y.items():
            tr = (blocks < tb) & np.isfinite(y) & (g + h * 1000. <= t0)
            if tr.sum() < 500:
                continue
            mdl = F.ridge_cv(X[tr], y[tr])
            P[h]["ridge"][te] = F.ridge_predict(mdl, X[te])
            models[(tb, h)] = mdl
            if stumps:
                sm = F.stumps_fit(X[tr], y[tr])
                P[h]["stumps"][te] = F.stumps_predict(sm, X[te])
            for k, v in base.items():
                P[h][k][te] = v[te]
                P[h][k + "_scaled"][te] = F.scaled(y[tr], v[tr], v[te])
            yt = y[te]
            per_block.append({"block": int(tb), "h": h, "n": int(np.isfinite(yt).sum()), "lambda": mdl["ridge"],
                              **{k: F.metrics(yt, P[h][k][te])["ic"] for k in ("ridge", "stumps", *base)}})
    return P, per_block, models, tests


def summarize(Y, P, mask_rows):
    out = {}
    for h, y in Y.items():
        out[h] = {}
        for k, yhat in P[h].items():
            sel = mask_rows & np.isfinite(yhat) & np.isfinite(y)
            out[h][k] = F.metrics(y[sel], yhat[sel]) if sel.any() else None
        out[h]["mid"] = {"r2": 0.0, "ic": float("nan"), "hit": float("nan")}
    return out


def print_summary(title, S):
    print(f"\n{title}")
    print(f"  {'horizon':>7} {'fair value':<16} {'R2 (oos)':>9} {'IC':>7} {'hit':>6}  {'n':>7}")
    for h, rows in S.items():
        for k in ("mid", *[k for k in rows if k != "mid"]):
            r = rows[k]
            if not r:
                continue
            print(f"  {str(h) + 's':>7} {k:<16} {r['r2']:>9.4f} {r['ic']:>7.3f} {r['hit']:>6.3f}  {r.get('n', ''):>7}")


# ================================================================================================ BTC: MM backtest
class FairQuote:
    """Quote ±h around a fair value looked up at the decision time (exact grid times), inventory-skewed like AS."""
    def __init__(self, name, grid, fair_bp, h_bp=0.0, size=0.01, max_inv=0.05, skew_bp=1.0):
        self.name, self.grid, self.fair = name, grid, fair_bp
        self.h, self.size, self.max_inv, self.skew = h_bp / 1e4, size, max_inv, skew_bp / 1e4

    def quotes_at(self, t, mid, inv, sigma):
        k = bisect.bisect_right(self.grid, t) - 1
        fb = self.fair[k] if k >= 0 and np.isfinite(self.fair[k]) else 0.0
        c = mid * (1 + fb / 1e4) * (1 - inv / self.max_inv * self.skew)
        bid = c * (1 - self.h) if inv + self.size <= self.max_inv + 1e-12 else None
        ask = c * (1 + self.h) if inv - self.size >= -self.max_inv - 1e-12 else None
        return bid, ask

    def quotes(self, mid, inv, sigma):  # pragma: no cover - simulate() always uses quotes_at
        raise NotImplementedError


def btc_backtest(ev, grid, fairs, t_from, t_to, hs=(0.0, 0.5, 1.0), latencies=(200, 40)):
    sub = [e for e in ev if t_from - 120000 <= e[0] < t_to]
    rows = []
    gl = grid.tolist()
    for lat in latencies:
        for h in hs:
            for name, fb in fairs.items():
                r = MB.simulate(sub, FairQuote(name, gl, fb, h_bp=h), fee=0.0, latency_ms=lat, tick=TICK)
                rows.append({"fair": name, "h_bp": h, "latency_ms": lat, "fills": r["fills"], "notional": r["filled_notional"],
                             "spread_captured": r["spread_captured"], "gross_pnl": r["gross_pnl"],
                             "markout_bp": r["markout_bp"], "break_even_fee_bp": None if r["break_even_fee"] is None else r["break_even_fee"] * 1e4,
                             "max_abs_inv": r["inventory"]["max_abs"]})
    return rows


def print_bt(rows):
    print(f"\n  {'lat':>4} {'h_bp':>5} {'fair value':<14} {'fills':>6} {'notional$':>11} {'spread$':>9} {'mk1s bp':>8} {'mk5s bp':>8} {'mk30s bp':>8} "
          f"{'adv5s$':>8} {'adv30s$':>8} {'gross$':>9} {'b/e fee bp':>10}")
    for r in rows:
        mk = r["markout_bp"]
        f = lambda x: f"{x:8.3f}" if x is not None else "     n/a"
        usd = lambda x: f"{x * r['notional'] / 1e4:8.1f}" if x is not None else "     n/a"
        be = f"{r['break_even_fee_bp']:10.3f}" if r["break_even_fee_bp"] is not None else "       n/a"
        print(f"  {r['latency_ms']:>4} {r['h_bp']:>5} {r['fair']:<14} {r['fills']:>6} {r['notional']:>11.0f} {r['spread_captured']:>9.2f} "
              f"{f(mk['1s'])} {f(mk['5s'])} {f(mk['30s'])} {usd(mk['5s'])} {usd(mk['30s'])} {r['gross_pnl']:>9.2f} {be}")


# ================================================================================================ BTC: main
def run_btc(a):
    ev, S, T, top, cb = load_btc(a.data)
    t0, t1 = top["t"][0], top["t"][-1]
    g = np.arange(math.ceil(t0 / 1000.) * 1000. + 500., t1 - 31000., 1000.)
    X, names, m, ok, aux = btc_features(g, S, T, top, cb, venue_delay=a.venue_delay)
    warm = g >= t0 + 130000.                     # every lookback (ret120, rv60) has data
    ok &= warm
    Y = targets(top, g, m)
    hours = np.floor(g / 3.6e6).astype(int)
    base = {"micro": X[:, names.index("micro1_bp")], "mmsim": mmsim_fair_bp(g, top, T, aux, m)}
    rows = ok
    P, per_block, models, tests = walk_forward(X[rows], {h: y[rows] for h, y in Y.items()}, hours[rows],
                                               {k: v[rows] for k, v in base.items()}, min_train=a.min_train, g=g[rows])
    Yr = {h: y[rows] for h, y in Y.items()}
    test_mask = np.isin(hours[rows], tests)
    summ = summarize(Yr, P, test_mask)
    print(f"BTC-USD: {len(g)} grid seconds ({(t1 - t0) / 3.6e6:.1f} h), {rows.sum()} usable, test hours {len(tests)} "
          f"({test_mask.sum()} rows); venue delay {a.venue_delay:.0f} ms")
    print_summary("BTC out-of-sample (walk-forward by hour; R2 vs plain mid; IC = Pearson; hit = sign agreement):", summ)
    report = {"market": "BTC-USD", "rows": int(rows.sum()), "test_hours": [int(x) for x in tests], "features": names,
              "summary": {str(h): v for h, v in summ.items()}, "per_hour_ic": per_block, "venue_delay_ms": a.venue_delay}
    # per-hour stability
    for h in HORIZONS:
        pb = [r for r in per_block if r["h"] == h]
        print(f"  {h}s ridge IC by test hour: " + " ".join(f"{r['ridge']:.2f}" for r in pb) + f"   (mmsim: " + " ".join(f"{r['mmsim']:.2f}" for r in pb) + ")")

    # Coinbase-lead delay sensitivity (the lead is the most fragile input: real network delay erodes it)
    sens = {}
    for d in (250., 1000.):
        Xd, _, md, okd, auxd = btc_features(g, S, T, top, cb, venue_delay=d)
        okd &= warm
        Pd, _, _, _ = walk_forward(Xd[okd], {h: y[okd] for h, y in Y.items()}, hours[okd],
                                   {"mmsim": mmsim_fair_bp(g, top, T, auxd, md)[okd]}, min_train=a.min_train, stumps=False, g=g[okd])
        sd = summarize({h: y[okd] for h, y in Y.items()}, Pd, np.isin(hours[okd], tests))
        sens[str(int(d))] = {str(h): {k: sd[h][k] for k in ("ridge", "mmsim")} for h in HORIZONS}
        print(f"  venue delay {d:.0f} ms: " + "  ".join(f"{h}s ridge IC {sd[h]['ridge']['ic']:.3f} / mmsim {sd[h]['mmsim']['ic']:.3f}" for h in HORIZONS))
    report["venue_delay_sensitivity"] = sens

    # Feature-family ablation (ridge, 5 s): what carries the signal
    fam = {"book": [n for n in names if n.startswith(("spread", "micro", "wmid", "imb"))], "trades": [n for n in names if n.startswith(("tfi", "last_trade"))],
           "returns+vol": [n for n in names if n.startswith(("ret", "rv"))], "ofi": [n for n in names if n.startswith("ofi")],
           "coinbase": [n for n in names if n.startswith("cb_")]}
    abl = {}
    for fname, cols in fam.items():
        keep = [k for k, n in enumerate(names) if n not in cols]
        Pa, _, _, _ = walk_forward(X[rows][:, keep], Yr, hours[rows], {}, min_train=a.min_train, stumps=False, g=g[rows])
        sa = summarize(Yr, Pa, test_mask)
        abl[fname] = {str(h): sa[h]["ridge"]["ic"] for h in HORIZONS}
    print("  ablation (ridge IC without the family): " + "; ".join(f"-{k}: " + "/".join(f"{v[str(h)]:.3f}" for h in HORIZONS) for k, v in abl.items()))
    report["ablation_ic_without"] = abl

    # L2 extension on the hours that have the websocket book
    l2 = load_l2(a.data)
    if len(l2["t"]) > 1000:
        X2, names2, _, ok2, _ = btc_features(g, S, T, top, cb, l2=l2, venue_delay=a.venue_delay)
        ok2 &= warm
        hrs2 = hours[ok2]
        Y2 = {h: y[ok2] for h, y in Y.items()}
        b2 = {"mmsim": base["mmsim"][ok2]}
        mt = max(2, min(a.min_train, len(np.unique(hrs2)) - 2))
        Pn, _, _, t2 = walk_forward(X[ok2], Y2, hrs2, b2, min_train=mt, stumps=False, g=g[ok2])
        Pl, _, _, _ = walk_forward(X2[ok2], Y2, hrs2, b2, min_train=mt, stumps=False, g=g[ok2])
        msk = np.isin(hrs2, t2)
        s_no, s_l2 = summarize(Y2, Pn, msk), summarize(Y2, Pl, msk)
        report["l2"] = {"crc_match": l2["crc_match"], "rows": int(ok2.sum()), "test_hours": len(t2),
                        "without_l2": {str(h): s_no[h]["ridge"] for h in HORIZONS}, "with_l2": {str(h): s_l2[h]["ridge"] for h in HORIZONS},
                        "mmsim": {str(h): s_no[h]["mmsim"] for h in HORIZONS}}
        print(f"\n  L2 websocket features on {len(np.unique(hrs2))} L2 hours ({len(t2)} test): checksum match {l2['crc_match']:.3f}")
        for h in HORIZONS:
            print(f"    {h:>2}s  base ridge R2 {s_no[h]['ridge']['r2']:.4f} IC {s_no[h]['ridge']['ic']:.3f}  |  +L2 R2 {s_l2[h]['ridge']['r2']:.4f} IC {s_l2[h]['ridge']['ic']:.3f}  |  mmsim IC {s_no[h]['mmsim']['ic']:.3f}")
        # Honesty check: the sim's mid (1 s REST snapshots + trade-moved touch) lags the real book. Re-score against the
        # websocket L2 mid: y = L2 mid(g + h) vs L2 mid(g). Part of the headline skill is catching up with that lag.
        lm = (l2["b"] + l2["a"]) / 2
        m2 = lm[np.maximum(F.asof(l2["t"], g), 0)]
        Yl = {}
        for h in HORIZONS:
            k = F.asof(l2["t"], g + h * 1000.)
            Yl[h] = np.where(g + h * 1000. <= l2["t"][-1], F.bp(lm[np.maximum(k, 0)], m2), np.nan)[ok2]
        bl = {"mmsim": (base["mmsim"] - F.bp(m2, m))[ok2], "micro": (base["micro"] - F.bp(m2, m))[ok2]}
        Pt, _, _, _ = walk_forward(X2[ok2], Yl, hrs2, bl, min_train=mt, stumps=False, g=g[ok2])
        st = summarize(Yl, Pt, msk)
        report["l2"]["vs_l2_truth"] = {str(h): {k: st[h][k] for k in ("ridge", "mmsim", "micro")} for h in HORIZONS}
        print("  re-scored against the real (websocket L2) mid instead of the sim's snapshot mid:")
        for h in HORIZONS:
            print(f"    {h:>2}s  ridge(+L2) R2 {st[h]['ridge']['r2']:.4f} IC {st[h]['ridge']['ic']:.3f} hit {st[h]['ridge']['hit']:.3f}  |  "
                  f"mmsim IC {st[h]['mmsim']['ic']:.3f}  micro IC {st[h]['micro']['ic']:.3f}")

    # ---- market-making P&L test on the OOS hours: fair values at every snapshot decision time
    gs = S["t"][(S["t"] >= hours_start(tests[0])) & (S["t"] < hours_start(tests[-1] + 1))]
    Xs, _, ms, oks, auxs = btc_features(gs, S, T, top, cb, venue_delay=a.venue_delay)
    hs_ = np.floor(gs / 3.6e6).astype(int)
    fairs = {"mid": np.zeros(len(gs)), "micro": Xs[:, names.index("micro1_bp")], "mmsim": mmsim_fair_bp(gs, top, T, auxs, ms)}
    for h in HORIZONS:
        fb = np.full(len(gs), np.nan)
        for tb in tests:
            sel = hs_ == tb
            if (tb, h) in models and sel.any():
                fb[sel] = F.ridge_predict(models[(tb, h)], Xs[sel])
        fairs[f"model{h}s"] = np.where(oks, fb, 0.0)
    bt = btc_backtest(ev, gs, fairs, gs[0], gs[-1] + 1)
    print("\nBTC market-making replay (python/mm_backtest.py queue model, conservative queue, size 0.01, max inv 0.05, "
          "quotes ±h around each fair value, zero fee; markout = mid move after our fills, bp of notional, + = good for us):")
    print_bt(bt)
    report["mm_backtest"] = bt

    # ---- CITADEL-style pricing test (how mmsim.rs actually uses fair value): a synthetic customer order every grid
    # second on the test hours, random side, 5% informed (know the sign of the next 5 s, 85% right).
    sel = np.where(test_mask)[0]
    rng = np.random.default_rng(7)
    side = np.where(rng.random(len(sel)) < 0.5, 1.0, -1.0)
    informed = rng.random(len(sel)) < 0.05
    fut = Yr[5][sel]
    side = np.where(informed & (fut != 0), np.where(rng.random(len(sel)) < 0.85, np.sign(fut), -np.sign(fut)), side)
    ys = {h: Yr[h][sel] for h in HORIZONS}
    spread = X[rows][sel, names.index("spread_bp")]
    ct = {}
    for name, fb in (("mid", np.zeros(len(sel))), ("micro", base["micro"][rows][sel]), ("mmsim", base["mmsim"][rows][sel]),
                     *[(f"model{h}s", P[h]["ridge"][sel]) for h in HORIZONS],
                     ("model5s_x", P[5]["ridge"][sel] * np.nanstd(base["mmsim"][rows][sel]) / np.nanstd(P[5]["ridge"][sel]))):
        ct[name] = pricing_test(ys, np.nan_to_num(fb), spread, side, informed, rule="citadel")
    print("\nBTC CITADEL-style internalization (ref quotes >= 3 bp wide, improve 0.3 of the distance to fair, internalize when "
          "edge vs fair > 0; P&L per internalized order vs the sim mid, bp; + = good for us):")
    print_pricing(ct)
    report["citadel_pricing_test"] = ct

    # ---- export: fit on everything, per horizon
    if a.export:
        allm = {}
        for h in HORIZONS:
            sel = rows & np.isfinite(Y[h])
            allm[h] = F.ridge_cv(X[sel], Y[h][sel])
        meta = {"trained_rows": int(rows.sum()), "trained_range_ms": [float(g[rows][0]), float(g[rows][-1])], "basis_alpha": BASIS_ALPHA,
                "venue_max_age_ms": 5000, "venue_delay_ms": a.venue_delay, "trade_delay_ms": 0, "tick": TICK,
                "reference_mid": "mmsim TopHistory (snapshots + trade-moved touch)",
                "lean_scale_5s": float(np.std(base["mmsim"][rows]) / np.std(F.ridge_predict(allm[5], X[rows]))),
                "oos": {str(h): {k: summ[h][k] for k in ("ridge", "micro", "mmsim")} for h in HORIZONS}}
        out = F.export(a.export, version=f"fv-btc-{time.strftime('%Y%m%dT%H%M%SZ', time.gmtime())}", market="BTC-USD",
                       features=names, horizons=HORIZONS, models=allm, extra=meta)
        print(f"\nexported {a.export} ({os.path.getsize(a.export)} bytes, {len(names)} features × {len(HORIZONS)} horizons)")
        report["export"] = {"path": str(a.export), "bytes": os.path.getsize(a.export), "coef": {str(h): out["horizons"][str(h)]["coef"] for h in HORIZONS}}
    FV.mkdir(parents=True, exist_ok=True)
    (FV / "report_btc.json").write_text(json.dumps(report, indent=1, default=float))


def hours_start(h):
    return h * 3.6e6


# ================================================================================================ US stocks
US_FEATURES = ["spread_bp", "iex_mid_bp", "micro1_bp", "imb1", "ret1", "ret5", "ret30", "last_print_bp", "tsi5", "tsi30", "tsisv30",
               "lead_ret1", "lead_ret5", "lead_ret30", "lead_micro_bp"]
LEAD_BETA = {"SPY": 1., "QQQ": 1.15, "AAPL": 1.2, "NVDA": 1.8, "TSLA": 2., "AMD": 1.9, "MSFT": 1.1, "META": 1.4}


def load_stock(sym, day):
    d = FV / "stocks"
    p = {k: d / f"{k}_{sym}_{day}.npz" for k in ("iex_quotes", "iex_trades", "sip_quotes")}
    if not all(x.exists() for x in p.values()):
        return None
    q = dict(np.load(p["iex_quotes"]))
    s = dict(np.load(p["sip_quotes"]))
    tr = dict(np.load(p["iex_trades"]))
    for z in (q, s):
        good = (z["bp"] > 0) & (z["ap"] > z["bp"])
        for k in list(z):
            z[k] = z[k][good]
    return {"q": q, "sip": s, "tr": tr}


def bucket(q, ms=250.0):
    """wholesale.rs ingest_quote: quotes in the same 250 ms bucket collapse to the latest (keeps that one's time)."""
    b = np.floor(q["t"] / ms)
    last = np.r_[b[1:] != b[:-1], True]
    return {k: v[last] for k, v in q.items()}


def proxy(q, tr, g):
    """wholesale.rs Name::at(): IEX quote, but when wider than max(1¢, 2 bp) re-centred on the last IEX print
    (within 60 s, clamped inside the IEX quote) with that capped width. Returns bid, ask, bs, as, ok."""
    k = F.asof(q["t"], g)
    ok = k >= 0
    k = np.maximum(k, 0)
    bid, ask, bs, as_ = q["bp"][k], q["ap"][k], q["bs"][k], q["as"][k]
    mid = (bid + ask) / 2
    cap = np.maximum(np.round(mid * 2e-4 * 100.) / 100., 0.01)
    wide = ask - bid > cap + 1e-9
    j = F.asof(tr["t"], g)
    have = (j >= 0) & (g - tr["t"][np.maximum(j, 0)] <= 60000.)
    center = np.where(have, np.clip(tr["p"][np.maximum(j, 0)], bid + cap / 2, ask - cap / 2), mid)
    pb = np.floor((center - cap / 2) * 100. + 1e-9) / 100.
    pa = np.round((pb + cap) * 100.) / 100.
    nb, na = np.where(wide, pb, bid), np.where(wide, pa, ask)
    usable = ok & (nb > 0) & (na > nb) & ((na - nb) / mid <= 0.01) & (g - q["t"][k] <= 15000.)   # Q::usable on the proxy
    return nb, na, bs, as_, usable, bid, ask


def sign_trades(tr, q):
    """Trade sign from the prevailing IEX quote (quote rule; tick rule when at the mid)."""
    k = np.maximum(F.asof(q["t"], tr["t"] - 1e-6), 0)
    mid = (q["bp"][k] + q["ap"][k]) / 2
    s = np.sign(tr["p"] - mid)
    tick = np.sign(np.diff(tr["p"], prepend=tr["p"][0]))
    for i in range(1, len(tick)):          # carry the last non-zero tick
        if tick[i] == 0:
            tick[i] = tick[i - 1]
    return np.where(s != 0, s, tick)


def stock_features(g, D, L):
    """Features for one name at g from its IEX data (D) and the lead name's IEX data (L)."""
    q, tr = bucket(D["q"]), D["tr"]
    b, a, bs, as_, ok, rb, ra = proxy(q, tr, g)
    m = (b + a) / 2
    f = {"spread_bp": (a - b) / m * 1e4, "iex_mid_bp": F.bp((rb + ra) / 2, m)}
    w = bs + as_
    micro = np.where(w > 0, (b * as_ + a * bs) / np.where(w > 0, w, 1), m)
    f["micro1_bp"] = F.bp(micro, m)
    f["imb1"] = F.ratio(bs, as_)
    pm = lambda t: (lambda x: (x[0] + x[1]) / 2)(proxy(q, tr, t)[:2])
    for Lg in (1, 5, 30):
        prev = pm(g - Lg * 1000.)
        f[f"ret{Lg}"] = np.where(g - Lg * 1000. >= q["t"][0], (m - prev) / prev * 1e4, 0.0)
    f["last_print_bp"] = F.last_print_bp(tr["t"], tr["p"], g, m, 60000.)
    sgn = sign_trades(tr, q)   # against the bucketed history, as Rust sees it at ingest
    tf = F.trade_flow(tr["t"], tr["s"], sgn, g, (5000., 30000.), prefix="tsi")
    f["tsi5"], f["tsi30"], f["tsisv30"] = tf["tsi5"], tf["tsi30"], tf["tsisv30"]
    lq, ltr = bucket(L["q"]), L["tr"]
    lm = lambda t: (lambda x: (x[0] + x[1]) / 2)(proxy(lq, ltr, t)[:2])
    lnow = lm(g)
    for Lg in (1, 5, 30):
        prev = lm(g - Lg * 1000.)
        f[f"lead_ret{Lg}"] = np.where(g - Lg * 1000. >= lq["t"][0], (lnow - prev) / prev * 1e4, 0.0)
    lb, la, lbs, las, lok, _, _ = proxy(lq, ltr, g)
    lw = lbs + las
    f["lead_micro_bp"] = np.where(lw > 0, F.bp((lb * las + la * lbs) / np.where(lw > 0, lw, 1), (lb + la) / 2), 0.0)
    X = np.column_stack([f[n] for n in US_FEATURES])
    return X, m, ok & lok, {"b": b, "a": a, "bs": bs, "as": as_, "lead_ret5": f["lead_ret5"], "ret1": f["ret1"]}


def wholesale_fair_bp(sym, aux, m, w_micro=0.3, w_mom=0.2, w_lead=0.5):
    """wholesale.rs fair(): mid + w_micro·(micro − mid) + w_mom·(mid − mid(−1 s)) + w_lead·lead(5 s)·beta·mid (no inventory skew)."""
    b, a, bs, as_ = aux["b"], aux["a"], aux["bs"], aux["as"]
    w = bs + as_
    micro = np.where(w > 0, (b * as_ + a * bs) / np.where(w > 0, w, 1), m)
    mom = m * aux["ret1"] / 1e4 / (1 + aux["ret1"] / 1e4)
    lead = aux["lead_ret5"] / 1e4 * LEAD_BETA.get(sym, 1.) * m
    return F.bp(m + w_micro * (micro - m) + w_mom * mom + w_lead * lead, m)


def sip_targets(sip, g, m, horizons=HORIZONS):
    Y = {}
    smid = (sip["bp"] + sip["ap"]) / 2
    tmax = sip["t"][-1]
    for h in horizons:
        k = F.asof(sip["t"], g + h * 1000.)
        Y[h] = np.where((k >= 0) & (g + h * 1000. <= tmax), F.bp(smid[np.maximum(k, 0)], m), np.nan)
    k = F.asof(sip["t"], g)
    Y[0] = np.where(k >= 0, F.bp(smid[np.maximum(k, 0)], m), np.nan)   # the proxy's error right now (not a target)
    return Y


def pricing_test(y_by_h, fair_bp, spread_bp, side, informed, rule="wholesale", h_eval=HORIZONS):
    """One synthetic customer order per row (side +1 = customer buys); everything in bp of the reference mid.
    rule="wholesale" (wholesale.rs decide(), no toxicity model): improvement = min(0.3·spread, room to fair −
      0.05·spread), floored at 0; internalize when edge vs fair ≥ −0.25·half-spread, else route.
    rule="citadel" (mmsim.rs cit_decide(), no toxicity model): reference quotes at least 3 bp wide around mid;
      px = ref_ask − 0.3·max(ref_ask − fair, 0) for a customer buy (mirror for sells); internalize when edge > 0.
    Our P&L per internalized order at h = dir·(y_h − px), dir = −side (customer buys → we sell)."""
    half = spread_bp / 2
    if rule == "citadel":
        half = np.maximum(half, 1.5)
        ask, bid = half, -half
        px = np.where(side > 0, ask - 0.3 * np.maximum(ask - fair_bp, 0), bid + 0.3 * np.maximum(fair_bp - bid, 0))
        edge = np.where(side > 0, px - fair_bp, fair_bp - px)
        keep = edge > 0
    else:
        ask, bid = half, -half
        room = np.where(side > 0, ask - fair_bp, fair_bp - bid) - 0.05 * spread_bp
        pi = np.maximum(np.minimum(0.3 * spread_bp, room), 0.0)
        px = np.where(side > 0, ask - pi, bid + pi)
        edge = np.where(side > 0, px - fair_bp, fair_bp - px)
        keep = edge >= -0.25 * half
    pi = np.where(side > 0, ask - px, px - bid)
    dirn = -side
    out = {"internalized": float(keep.mean()), "pi_bp": float(pi[keep].mean()) if keep.any() else float("nan"),
           "informed_internalized": float(keep[informed].mean()) if informed.any() else float("nan")}
    for h in h_eval:
        pnl = dirn * (y_by_h[h] - px)
        okh = keep & np.isfinite(pnl)
        out[f"pnl{h}s_bp"] = float(pnl[okh].mean()) if okh.any() else float("nan")
        out[f"pnl{h}s_sum_bp"] = float(pnl[okh].sum())
        # P&L = capture (dir·(0 − px): half-spread minus improvement given) + adverse move (dir·y_h): the second part
        # is the one a better fair value should improve; the first only reflects how much improvement we hand out.
        out[f"adverse{h}s_bp"] = float((dirn * y_by_h[h])[okh].mean()) if okh.any() else float("nan")
        out[f"informed_pnl{h}s_bp"] = float(pnl[okh & informed].mean()) if (okh & informed).any() else float("nan")
    return out


def print_pricing(ct):
    print(f"  {'fair value':<12} {'internal%':>9} {'PI bp':>7} {'1s bp':>7} {'5s bp':>7} {'30s bp':>7} {'sum 5s bp':>10} {'adv 1s':>7} {'adv 5s':>7} {'adv 30s':>7} {'informed int%':>13} {'informed 5s':>11}")
    for k, r in ct.items():
        print(f"  {k:<12} {r['internalized'] * 100:>8.1f}% {r['pi_bp']:>7.3f} {r['pnl1s_bp']:>7.3f} {r['pnl5s_bp']:>7.3f} {r['pnl30s_bp']:>7.3f} "
              f"{r['pnl5s_sum_bp']:>10.0f} {r['adverse1s_bp']:>7.3f} {r['adverse5s_bp']:>7.3f} {r['adverse30s_bp']:>7.3f} "
              f"{r['informed_internalized'] * 100:>12.1f}% {r['informed_pnl5s_bp']:>11.3f}")


def run_stocks(a):
    syms = a.symbols.split(",")
    days = sorted({p.name.split("_")[-1][:-4] for p in (FV / "stocks").glob("sip_quotes_*.npz")})
    rows = []
    for day in days:
        cal = {d: (o, c) for d, o, c in json.loads((ROOT / "python/calendar_xnys.json").read_text())["sessions"]}
        o, c = cal[day]
        g = np.arange(o * 1000. + 300000., c * 1000. - 300000., 1000.)     # skip the first and last 5 minutes
        data = {s: load_stock(s, day) for s in {*syms, "SPY", "QQQ"}}
        for s in syms:
            D = data[s]
            lead = "QQQ" if s == "SPY" else "SPY"
            if D is None or data.get(lead) is None:
                continue
            X, m, ok, aux = stock_features(g, D, data[lead])
            Y = sip_targets(D["sip"], g, m)
            base = {"micro": X[:, US_FEATURES.index("micro1_bp")], "wholesale": wholesale_fair_bp(s, aux, m)}
            rows.append({"sym": s, "day": day, "g": g, "X": X, "Y": Y, "ok": ok & np.isfinite(Y[30]), "base": base, "spread_bp": X[:, 0]})
            log(f"{day} {s}: {ok.sum()} usable seconds; proxy-vs-SIP mid error now: median |{np.nanmedian(np.abs(Y[0][ok])):.2f}| bp")
    if not rows:
        raise SystemExit("no stock data: run python/fv_fetch.py stocks first")
    dayix = {d: i for i, d in enumerate(days)}
    X = np.vstack([r["X"][r["ok"]] for r in rows])
    Y = {h: np.concatenate([r["Y"][h][r["ok"]] for r in rows]) for h in (0, *HORIZONS)}
    g = np.concatenate([r["g"][r["ok"]] for r in rows])
    blocks = np.concatenate([np.full(r["ok"].sum(), dayix[r["day"]]) for r in rows])
    symcol = np.concatenate([np.full(r["ok"].sum(), r["sym"]) for r in rows])
    base = {k: np.concatenate([r["base"][k][r["ok"]] for r in rows]) for k in ("micro", "wholesale")}
    # Time-order within each day block is by symbol then time; walk-forward uses whole days, so that is fine. The
    # purge uses g, and the inner validation split (last 25% of rows) is then "the last symbols of the last day".
    order = np.lexsort((g, blocks))
    X, g, blocks, symcol = X[order], g[order], blocks[order], symcol[order]
    Y = {h: y[order] for h, y in Y.items()}
    base = {k: v[order] for k, v in base.items()}
    Yt = {h: Y[h] for h in HORIZONS}
    P, per_block, models, tests = walk_forward(X, Yt, blocks, base, min_train=1, stumps=not a.no_stumps, g=g)
    msk = np.isin(blocks, tests)
    summ = summarize(Yt, P, msk)
    print(f"US stocks: {len(days)} sessions {days}, {len(syms)} names, {len(g)} usable name-seconds; test sessions {len(tests)} ({msk.sum()} rows)")
    print(f"  proxy (IEX-based NBBO estimate) vs SIP mid right now: median |err| {np.median(np.abs(Y[0])):.2f} bp, mean err {np.mean(Y[0]):.3f} bp")
    print_summary("US out-of-sample (walk-forward by session; target = SIP mid at t+h vs the sim's proxy mid at t, bp):", summ)
    report = {"market": "US", "days": days, "symbols": syms, "rows": int(len(g)), "summary": {str(h): v for h, v in summ.items()},
              "per_session_ic": per_block, "proxy_err_now_bp": {"median_abs": float(np.median(np.abs(Y[0]))), "mean": float(np.mean(Y[0]))}}
    per_sym = {}
    for s in syms:
        sel = msk & (symcol == s)
        if sel.any():
            per_sym[s] = {str(h): {k: F.metrics(Yt[h][sel], P[h][k][sel])["ic"] for k in ("ridge", "wholesale", "micro")} for h in HORIZONS}
    report["per_symbol_ic"] = per_sym
    print("  per-symbol 5s IC ridge / wholesale: " + "  ".join(f"{s} {v['5']['ridge']:.2f}/{v['5']['wholesale']:.2f}" for s, v in per_sym.items()))

    # markout test: one synthetic order per name-second on test sessions, random side; 5% "sharp" orders know
    # the 10 s SIP move sign (85% accuracy), like the simulator's informed flow.
    rng = np.random.default_rng(7)
    sel = np.where(msk)[0]
    side = np.where(rng.random(len(sel)) < 0.5, 1.0, -1.0)
    informed = rng.random(len(sel)) < 0.05
    fut = Yt[5][sel]
    right = rng.random(len(sel)) < 0.85
    side = np.where(informed & (fut != 0), np.where(right, np.sign(fut), -np.sign(fut)), side)
    ysel = {h: Yt[h][sel] for h in HORIZONS}
    spread = X[sel, 0]
    mk = {}
    for name, fb in (("mid", np.zeros(len(sel))), ("micro", base["micro"][sel]), ("wholesale", base["wholesale"][sel]),
                     ("model1s", P[1]["ridge"][sel]), ("model5s", P[5]["ridge"][sel]), ("model30s", P[30]["ridge"][sel]),
                     # Same forecast, stretched to the old formula's spread of values: a pricing-policy knob (how hard
                     # to lean), not extra information. Separates "better direction" from "leaning harder".
                     ("model5s_x", P[5]["ridge"][sel] * np.nanstd(base["wholesale"][sel]) / np.nanstd(P[5]["ridge"][sel]))):
        mk[name] = pricing_test(ysel, np.nan_to_num(fb), spread, side, informed, rule="wholesale")
    print("\nUS markout test (synthetic retail flow + 5% informed, priced like wholesale.rs decide(); P&L per internalized "
          "fill vs SIP mid, bp; + = good for us):")
    print_pricing(mk)
    report["markout_test"] = mk
    if a.export:
        allm = {h: F.ridge_cv(X, Yt[h]) for h in HORIZONS}
        meta = {"trained_rows": int(len(g)), "days": days, "symbols": syms, "lead": "SPY for every name, QQQ for SPY",
                "reference_mid": "wholesale.rs Name::at() NBBO proxy from IEX", "truth": "SIP NBBO mid (historical)",
                "bucket_ms": 250, "lean_scale_5s": float(np.std(base["wholesale"]) / np.std(F.ridge_predict(allm[5], X))), "oos": {str(h): {k: summ[h][k] for k in ("ridge", "micro", "wholesale")} for h in HORIZONS}}
        F.export(a.export, version=f"fv-us-{time.strftime('%Y%m%dT%H%M%SZ', time.gmtime())}", market="US", features=US_FEATURES,
                 horizons=HORIZONS, models=allm, extra=meta)
        print(f"\nexported {a.export} ({os.path.getsize(a.export)} bytes)")
        report["export"] = {"path": str(a.export), "bytes": os.path.getsize(a.export)}
    FV.mkdir(parents=True, exist_ok=True)
    (FV / "report_us.json").write_text(json.dumps(report, indent=1, default=float))


# ================================================================================================ golden fixture
def btc_inputs(books, trades, venue):
    """Event streams as the simulator receives them ({t, bids, asks}, {t, px, qty, buy}, {t, px, qty, buy}) → the
    arrays btc_features() takes. Books must have 10 levels per side."""
    ev = [(b["t"], 0, [tuple(x) for x in b["bids"]], [tuple(x) for x in b["asks"]]) for b in books]
    ev += [(x["t"], 1, x["px"], x["qty"], "buy" if x["buy"] else "sell") for x in trades]
    ev.sort(key=lambda e: (e[0], e[1]))
    S = {"t": np.array([b["t"] for b in books], float), **{k: np.array([[lv[i] for lv in b[side]] for b in books], float) for k, side, i in
                                                          (("bp", "bids", 0), ("bq", "bids", 1), ("ap", "asks", 0), ("aq", "asks", 1))}}
    arr = lambda xs: {"t": np.array([x["t"] for x in xs], float), "p": np.array([x["px"] for x in xs], float),
                      "q": np.array([x["qty"] for x in xs], float), "side": np.array([1.0 if x["buy"] else -1.0 for x in xs])}
    top = replay_top(ev)
    top["mid"] = (top["bid"] + top["ask"]) / 2
    return S, arr(trades), top, arr(venue)


def run_golden(a):
    """Small deterministic event streams + the features and predictions Python computes for them, for the Rust/TS
    ports to replay (tests/fixtures/fair_value_golden.json). Uses the coefficients of the exported models."""
    r = np.random.default_rng(11)
    out = {"note": "generated by python/research_fairvalue.py golden; times ms; see docs/fair-value-models.md"}
    # --- BTC: 200 s of books (~1 Hz), trades, Coinbase prints
    t0 = 1.79e12
    bt = np.round(t0 + np.cumsum(r.uniform(850, 1150, 200)))
    mid = 80000 + np.round(np.cumsum(r.normal(0, 3, 200)), 1)
    books = []
    for t, m0 in zip(bt, mid):
        bids = [[round(m0 - 0.05 - 0.1 * j - (0.3 * j if j > 4 else 0), 1), round(float(r.uniform(0.001, 2.5)), 6)] for j in range(10)]
        asks = [[round(m0 + 0.05 + 0.1 * j + (0.3 * j if j > 4 else 0), 1), round(float(r.uniform(0.001, 2.5)), 6)] for j in range(10)]
        books.append({"t": float(t), "bids": bids, "asks": asks})
    trades = []
    for t in np.sort(np.round(r.uniform(bt[0], bt[-1], 600))):
        k = int(np.searchsorted(bt, t, side="right") - 1)
        buy = bool(r.random() < 0.5)
        px = books[k]["asks"][0][0] if buy else books[k]["bids"][0][0]
        trades.append({"t": float(t), "px": px, "qty": round(float(r.uniform(1e-4, 0.4)), 6), "buy": buy})
    venue = []
    for t in np.sort(np.round(r.uniform(bt[0], bt[-1], 800))):
        k = int(np.searchsorted(bt, t, side="right") - 1)
        venue.append({"t": float(t), "px": round((books[k]["bids"][0][0] + books[k]["asks"][0][0]) / 2 + 6 + float(r.normal(0, 1.5)), 2),
                      "qty": round(float(r.uniform(1e-4, 0.3)), 6), "buy": bool(r.random() < 0.5)})
    S, T, top, cb = btc_inputs(books, trades, venue)
    g = np.round(np.linspace(bt[0] + 130000., bt[-1] - 1000., 25)) + 0.5
    X, names, m, ok, aux = btc_features(g, S, T, top, cb)
    model = json.loads(pathlib.Path(a.btc_model).read_text())
    assert model["features"] == names
    pred = {h: F.ridge_predict(model["horizons"][h], X).tolist() for h in model["horizons"]}
    out["btc"] = {"books": books, "trades": trades, "venue": venue, "as_of": g.tolist(), "features": names, "X": X.tolist(), "mid": m.tolist(),
                  "basis": aux["basis"].tolist(), "mmsim_fair_bp": mmsim_fair_bp(g, top, T, aux, m).tolist(), "yhat_bp": pred, "model": model}
    # --- US: one name + its lead (SPY), 300 s
    def us_stream(p0, n_q, n_t):
        qt = np.sort(np.round(r.uniform(0, 300000, n_q)))
        mm = p0 + np.round(np.cumsum(r.normal(0, 0.01, n_q)), 2)
        wide = r.random(n_q) < 0.3
        q = {"t": qt, "bp": np.round(mm - np.where(wide, 0.25, 0.01), 2), "ap": np.round(mm + np.where(wide, 0.25, 0.01), 2) + 0.0,
             "bs": r.integers(1, 9, n_q) * 100., "as": r.integers(1, 9, n_q) * 100.}
        tt = np.sort(np.round(r.uniform(0, 300000, n_t)))
        k = np.maximum(np.searchsorted(qt, tt, side="right") - 1, 0)
        tr = {"t": tt, "p": np.round(mm[k] + r.choice([-0.01, 0.0, 0.01], n_t), 2), "s": r.integers(1, 300, n_t) * 1.}
        return {"q": q, "tr": tr}
    base_t = 1.79e12
    D, L = us_stream(250., 1500, 300), us_stream(700., 3000, 400)
    for z in (D, L):
        z["q"]["t"] += base_t; z["tr"]["t"] += base_t
    gu = base_t + np.round(np.linspace(40000., 299000., 25)) + 0.25
    Xu, mu, oku, auxu = stock_features(gu, D, L)
    mus = json.loads(pathlib.Path(a.us_model).read_text())
    predu = {h: F.ridge_predict(mus["horizons"][h], Xu).tolist() for h in mus["horizons"]}
    ser = lambda z: {k: v.tolist() for k, v in z.items()}
    out["us"] = {"symbol": "AAPL", "lead": "SPY", "name": {"quotes": ser(D["q"]), "trades": ser(D["tr"])}, "lead_data": {"quotes": ser(L["q"]), "trades": ser(L["tr"])},
                 "as_of": gu.tolist(), "features": US_FEATURES, "X": Xu.tolist(), "ok": oku.tolist(), "mid": mu.tolist(),
                 "wholesale_fair_bp": wholesale_fair_bp("AAPL", auxu, mu).tolist(), "yhat_bp": predu, "model": mus}
    pathlib.Path(a.out).write_text(json.dumps(out, separators=(",", ":")))
    print(f"wrote {a.out} ({os.path.getsize(a.out) / 1e3:.0f} KB)")


def main():
    p = argparse.ArgumentParser()
    sub = p.add_subparsers(dest="cmd", required=True)
    gd = sub.add_parser("golden")
    gd.add_argument("--btc-model", default=str(ROOT / "models/fv-btc-v1.json"))
    gd.add_argument("--us-model", default=str(ROOT / "models/fv-us-v1.json"))
    gd.add_argument("--out", default=str(ROOT / "tests/fixtures/fair_value_golden.json"))
    b = sub.add_parser("btc")
    b.add_argument("--data", default=str(ROOT / "data/mm_fly"))
    b.add_argument("--min-train", type=int, default=3)
    b.add_argument("--venue-delay", type=float, default=0.0, help="ms the Coinbase print is assumed to take to reach us")
    b.add_argument("--export")
    s = sub.add_parser("stocks")
    s.add_argument("--symbols", default="SPY,QQQ,AAPL,NVDA,TSLA,AMD")
    s.add_argument("--no-stumps", action="store_true")
    s.add_argument("--export")
    a = p.parse_args()
    {"btc": run_btc, "stocks": run_stocks, "golden": run_golden}[a.cmd](a)


if __name__ == "__main__":
    main()
