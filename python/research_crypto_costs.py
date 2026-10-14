"""Offline: can a cost-aware version of the fast crypto practice books beat Hold BTC and its same-policy random book
after Alpaca's real crypto fees? Research only; nothing here runs live or touches an account.

Usage:
  .venv/bin/python python/research_crypto_costs.py fetch [--data data/crypto_bars15.npz] [--years 3]
  .venv/bin/python python/research_crypto_costs.py run [--data ...] [--out data/crypto_costs.json]

Data: Alpaca v1beta3 crypto bars (public market data, no keys sent), 15-minute bars for the crypto.toml universe,
saved as float32 OHLCV on a common UTC grid (closes forward-filled). Paced to <= 60 requests/minute, backoff on 429.

Simulator (`Book`) mirrors src/crypto.rs: every fill pays `notional * (SIM_FEE + half_spread[sym])`, buys are sized
at equity / max_positions (capped at 99.5% of cash) padded by 0.4% like `size()`, sells first then buys, at most
`max_positions` coins. Alpaca's published tier 1 (30-day volume < $100k) is 15 bp maker / 25 bp taker; the live sim
charges the taker rate on every fill, so this does too (the `maker` column is a cost what-if only: the live sim has
no limit-order fill model, so maker-style entries are not simulated).

Timing: a decision at the close of 15-min bar i (on a D-minute grid) fills at bar i+1's (open + close) / 2, roughly
the live slot's minute-7 latest trade price. Equity is marked at decision closes; days are UTC.

Turnover controls swept per strategy (live values first):
- every:    decision interval, minutes (15, 60, 240, 1440)
- look:     signal lookback (fast: 1h; dip: 4h; also 4h / 24h for both)
- keep:     hysteresis, a held coin is kept while its rank < keep (live: 3 = top-3 only)
- thr:      entry threshold on the signal (fast: 1h return > thr; dip: 4h return < -thr; trend: 4h momentum > thr;
            revert: z < -thr)
- min_hold: hours a position must be held before any exit (0 live)
- max_buys: entries allowed per UTC day (inf live)
Discipline (same as research_costs.py): rank on VALIDATION only (net bp/day), shortlist the top few, pick the one with
the best validation gap over its random book, and report it on TEST. Random = same-policy: each entry is replaced by a
random coin not already held, exited when the strategy exits (identical trade count and holding times). Pass bar:
beats random AND Hold BTC on val and test, test p < 0.05 for both gaps (block bootstrap, research_pairs.block_boot_p),
>= 50 test trades. A fail is a fine result.
"""
import argparse, datetime as dt, itertools, json, math, pathlib, ssl, sys, time, urllib.error, urllib.parse, urllib.request
import certifi
import numpy as np

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
from research_pairs import block_boot_p

ROOT = pathlib.Path(__file__).resolve().parents[1]
UNIVERSE = ["BTC/USD", "ETH/USD", "XRP/USD", "SOL/USD", "UNI/USD", "LINK/USD", "AVAX/USD", "LTC/USD",
            "DOT/USD", "AAVE/USD", "ADA/USD", "DOGE/USD", "BCH/USD"]
API = "https://data.alpaca.markets/v1beta3/crypto/us"
STEP = 15 * 60
BPD = 96                              # 15-minute bars per day
SIM_FEE, MAKER = 0.0025, 0.0015       # Alpaca crypto tier 1 taker / maker (src/crypto.rs SIM_FEE)
CAPITAL, MAX_POS = 1_000_000.0, 3
SEEDS = 12


# ---------- data ----------

class Fetcher:
    """GET with <= 60 requests/minute and exponential backoff on 429 / 5xx. Public endpoint: no auth headers."""

    def __init__(self, per_min=60):
        self.gap, self.last, self.n, self.n429 = 60.0 / per_min, 0.0, 0, 0
        self.opener = urllib.request.build_opener(urllib.request.HTTPSHandler(context=ssl.create_default_context(cafile=certifi.where())))

    def get(self, url):
        for attempt in range(8):
            wait = self.last + self.gap - time.time()
            if wait > 0:
                time.sleep(wait)
            self.last = time.time()
            self.n += 1
            try:
                with self.opener.open(urllib.request.Request(url, headers={"Accept": "application/json"}), timeout=60) as r:
                    return json.load(r)
            except urllib.error.HTTPError as e:
                if e.code == 429 or e.code >= 500:
                    self.n429 += e.code == 429
                    time.sleep(min(60, 2 ** (attempt + 1)))
                    continue
                raise
        raise RuntimeError("retries exhausted")


def fetch(path, years, deadline=None):
    end = dt.datetime.now(dt.timezone.utc).replace(minute=0, second=0, microsecond=0)
    start = end - dt.timedelta(days=int(365 * years))
    f, rows = Fetcher(), {s: [] for s in UNIVERSE}
    cur = start
    while cur < end:
        nxt = min(cur + dt.timedelta(days=60), end)
        token = None
        while True:
            if deadline and dt.datetime.now(dt.timezone.utc) > deadline:
                raise SystemExit("download deadline passed; nothing saved")
            q = {"symbols": ",".join(UNIVERSE), "timeframe": "15Min", "start": cur.strftime("%Y-%m-%dT%H:%M:%SZ"),
                 "end": nxt.strftime("%Y-%m-%dT%H:%M:%SZ"), "limit": 10000, "sort": "asc"}
            if token:
                q["page_token"] = token
            page = f.get(API + "/bars?" + urllib.parse.urlencode(q))
            for s, bars in (page.get("bars") or {}).items():
                rows[s].extend((b["t"], b["o"], b["h"], b["l"], b["c"], b["v"]) for b in bars)
            token = page.get("next_page_token")
            if not token:
                break
        cur = nxt
        print(f"  through {cur.date()}  requests={f.n}  429s={f.n429}", flush=True)
    t0 = int(start.timestamp()) // STEP * STEP
    T = np.arange(t0, int(end.timestamp()) // STEP * STEP, STEP)
    arr = {k: np.full((len(T), len(UNIVERSE)), np.nan, np.float32) for k in "ohlc"}
    arr["v"] = np.zeros((len(T), len(UNIVERSE)), np.float32)
    for j, s in enumerate(UNIVERSE):
        for t, o, h, l, c, v in rows[s]:
            i = (int(dt.datetime.fromisoformat(t.replace("Z", "+00:00")).timestamp()) - t0) // STEP
            if 0 <= i < len(T):
                arr["o"][i, j], arr["h"][i, j], arr["l"][i, j], arr["c"][i, j], arr["v"][i, j] = o, h, l, c, v
    path = pathlib.Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    np.savez_compressed(path.with_suffix(".tmp.npz"), T=T, symbols=np.array(UNIVERSE), **arr)
    path.with_suffix(".tmp.npz").replace(path)
    print(f"Saved {path} ({path.stat().st_size / 1e6:.1f} MB), {len(T)} bars {start.date()}..{end.date()}, "
          f"{f.n} requests, {f.n429} x 429:", {s: len(v) for s, v in rows.items()})


def load(path):
    z = np.load(path)
    T, syms = z["T"].astype(np.int64), [str(s) for s in z["symbols"]]
    O, H, L, C = (z[k].astype(np.float64) for k in "ohlc")
    for j in range(C.shape[1]):  # forward-fill closes; empty bars take the previous close (as src/crypto.rs grid())
        c = C[:, j]
        ok = np.isfinite(c)
        idx = np.where(ok, np.arange(len(c)), 0)
        np.maximum.accumulate(idx, out=idx)
        C[:, j] = np.where(ok | (np.cumsum(ok) > 0), c[idx], np.nan)
        for A in (O, H, L):
            A[:, j] = np.where(np.isfinite(A[:, j]), A[:, j], C[:, j])
    return T, syms, O, H, L, C


def half_spreads(syms, path):
    """Half the measured median quoted spread per pair (what models/crypto-active.json stores); 10 bp fallback."""
    med = json.loads(pathlib.Path(path).read_text())["median_spread"] if pathlib.Path(path).exists() else {}
    return np.array([med[s] / 2 if med.get(s, 0) > 0 else 0.001 for s in syms])


# ---------- simulator (fee accounting = src/crypto.rs book_trade / Sim::rebalance) ----------

def floor_to(x, inc=1e-9):
    return math.floor(x / inc + 1e-9) * inc if inc > 0 and math.isfinite(x) else 0.0


def size(notional, px, inc=1e-9):
    """crypto.rs size(): quantity for a notional, padded 0.4% for the limit band and fee, floored to the increment."""
    return floor_to(notional / (px * 1.004), inc) if px > 0 else 0.0


class Book:
    def __init__(self, capital=CAPITAL, max_pos=MAX_POS):
        self.capital, self.max, self.cash, self.fees, self.trades, self.turnover = capital, max_pos, capital, 0.0, 0, 0.0
        self.pos = {}  # coin -> qty

    def trade(self, j, qty, px, cost):
        """book_trade: cash -= qty * px + |qty| * px * cost; fees += |qty| * px * cost."""
        notional = abs(qty) * px
        self.cash -= qty * px + notional * cost
        self.fees += notional * cost
        self.turnover += notional / self.capital
        self.trades += 1
        nxt = self.pos.get(j, 0.0) + qty
        if abs(nxt) < 1e-12:
            self.pos.pop(j, None)
        else:
            self.pos[j] = nxt

    def equity(self, px):
        return self.cash + sum(q * px[j] for j, q in self.pos.items())

    def rebalance(self, sells, buys, px, cost):
        """Sim::rebalance: sells first, then buys at min(equity / max, 99.5% of cash) each, up to `max` positions."""
        for j in sells:
            q = self.pos.get(j, 0.0)
            if q > 0 and px[j] > 0:
                self.trade(j, -q, px[j], cost[j])
        eq = self.equity(px)
        for j in buys:
            if len(self.pos) >= self.max or j in self.pos or not px[j] > 0:
                continue
            q = size(min(eq / self.max, self.cash * 0.995), px[j])
            if q > 0:
                self.trade(j, q, px[j], cost[j])


# ---------- signals ----------

def rank_desc(S):
    """Rank 0 = largest finite score per row; NaN scores get rank m (never in the top)."""
    m = S.shape[1]
    Z = np.where(np.isfinite(S), S, -np.inf)
    R = np.argsort(np.argsort(-Z, axis=1, kind="stable"), axis=1, kind="stable")
    return np.where(np.isfinite(S), R, m)


def rolling_mean_std(C, n):
    cs = np.vstack([np.zeros((1, C.shape[1])), np.nancumsum(C, 0)])
    cs2 = np.vstack([np.zeros((1, C.shape[1])), np.nancumsum(C * C, 0)])
    mu = np.full_like(C, np.nan); sd = np.full_like(C, np.nan)
    mu[n - 1:] = (cs[n:] - cs[:-n]) / n
    var = (cs2[n:] - cs2[:-n]) / n - mu[n - 1:] ** 2
    sd[n - 1:] = np.sqrt(np.maximum(var, 0))
    bad = ~np.isfinite(C)
    badn = np.vstack([np.zeros((1, C.shape[1])), np.cumsum(bad, 0)])
    w = np.zeros_like(C, bool); w[n - 1:] = (badn[n:] - badn[:-n]) > 0
    mu[w] = np.nan; sd[w] = np.nan
    return mu, sd


def ret(C, n):
    out = np.full_like(C, np.nan)
    out[n:] = C[n:] / C[:-n] - 1
    return out


def rules(strategy, C, p, cache):
    """(EL eligible-to-enter, KEY entry priority, EX exit, max_hold_bars) on the 15-min grid for one config."""
    if strategy in ("fast", "dip"):
        look = p["look_h"] * 4
        k = ("ret", look)
        if k not in cache:
            cache[k] = ret(C, look)
        S = cache[k] if strategy == "fast" else -cache[k]
        rk = ("rank", strategy, look)
        if rk not in cache:
            cache[rk] = rank_desc(S)
        R = cache[rk]
        with np.errstate(invalid="ignore"):
            EL = (R < MAX_POS) & (S > p["thr"])
        return EL, S, R >= p["keep"], None
    if strategy == "trend":
        for n in (16, 96):
            if ("ms", n) not in cache:
                cache[("ms", n)] = rolling_mean_std(C, n)
        if ("ret", 16) not in cache:
            cache[("ret", 16)] = ret(C, 16)
        ma4, ma24, r4 = cache[("ms", 16)][0], cache[("ms", 96)][0], cache[("ret", 16)]
        with np.errstate(invalid="ignore"):
            EL = (C > ma4) & (C > ma24) & (r4 > p["thr"])
            EX = ~(C >= ma4 * (1 - p["keep"]))          # live: back below the 4h average (keep = band, 0 live)
        return EL, r4, EX, None
    if strategy == "revert":
        if ("ms", 96) not in cache:
            cache[("ms", 96)] = rolling_mean_std(C, 96)
        mu, sd = cache[("ms", 96)]
        with np.errstate(invalid="ignore", divide="ignore"):
            z = np.where(sd > 0, (C - mu) / sd, 0.0)
            EL = z < -p["thr"]
            EX = ~(C < mu + p["keep"] * sd)             # live: back at the 24h mean (keep = 0) or no history
        return EL, -z, EX, 48                          # 12-hour time limit
    raise ValueError(strategy)


def policy(T, EL, KEY, EX, lo, hi, every_min, min_hold_h, max_buys, max_hold=None):
    """Decisions at 15-min closes i in [lo, hi) on the `every_min` grid. Returns events [(i, sells, buys)], with the
    exits/entries of the rule (min hold blocks exits; max_buys caps entries per UTC day)."""
    e_bars, mh = every_min // 15, min_hold_h * 4
    held, events, day, nbuys = {}, [], -1, 0
    for i in range(lo, hi):
        if ((T[i] // STEP) + 1) % e_bars:
            continue
        d = T[i] // 86400
        if d != day:
            day, nbuys = d, 0
        sells = [j for j, e in held.items() if (i - e >= mh and EX[i, j]) or (max_hold and i - e >= max_hold)]
        for j in sells:
            del held[j]
        buys = []
        if len(held) < MAX_POS and nbuys < max_buys:
            cand = np.flatnonzero(EL[i])
            if len(cand):
                for j in cand[np.argsort(-KEY[i, cand], kind="stable")]:
                    if len(held) >= MAX_POS or nbuys >= max_buys:
                        break
                    if j not in held:
                        held[j] = i; buys.append(int(j)); nbuys += 1
        if sells or buys:
            events.append((i, sells, buys))
    return events


def randomize(events, valid, seed):
    """Same-policy random: each entry becomes a random coin not already held; it exits when the original exits."""
    rng = np.random.default_rng(seed)
    m, mapping, out = valid.shape[1], {}, []
    for i, sells, buys in events:
        s2 = [mapping.pop(j) for j in sells if j in mapping]
        b2 = []
        for j in buys:
            used = set(mapping.values())
            ch = [x for x in range(m) if x not in used and valid[i, x]]
            if ch:
                mapping[j] = int(rng.choice(ch)); b2.append(mapping[j])
        out.append((i, s2, b2))
    return out


def execute(events, X, C, T, lo, hi, cost):
    """Run events on a Book: fills at X[i] (next bar's mid), equity marked at each UTC day's last close before that
    step's trades. Returns daily returns, daily fees (as a fraction of the prior day's equity), trades."""
    b = Book()
    ends = [i for i in range(lo, hi) if (T[i] + STEP) % 86400 == 0]
    k, eq, fees_prev, rets, fee_d = 0, [CAPITAL], 0.0, [], []
    for i in ends:
        while k < len(events) and events[k][0] < i:
            ei, s, bb = events[k]; b.rebalance(s, bb, X[ei], cost); k += 1
        e = b.equity(C[i])
        rets.append(e / eq[-1] - 1); fee_d.append((b.fees - fees_prev) / eq[-1]); eq.append(e); fees_prev = b.fees
        while k < len(events) and events[k][0] == i:
            ei, s, bb = events[k]; b.rebalance(s, bb, X[ei], cost); k += 1
    return np.array(rets[1:]), np.array(fee_d[1:]), b.trades, b.fees


# ---------- experiment ----------

LIVE = {
    "fast":   {"every": 15, "look_h": 1, "keep": 3, "thr": -np.inf, "min_hold_h": 0, "max_buys": np.inf},
    "dip":    {"every": 15, "look_h": 4, "keep": 3, "thr": -np.inf, "min_hold_h": 0, "max_buys": np.inf},
    "trend":  {"every": 15, "thr": 0.0, "keep": 0.0, "min_hold_h": 0, "max_buys": np.inf},
    "revert": {"every": 15, "thr": 2.0, "keep": 0.0, "min_hold_h": 0, "max_buys": np.inf},
}
EVERY = [15, 60, 240, 1440]
GRID = {
    "fast":   {"every": EVERY, "look_h": [1, 4, 24], "keep": [3, 5, 7], "thr": [-np.inf, 0.0, 0.01], "min_hold_h": [0, 4, 24], "max_buys": [np.inf, 4]},
    "dip":    {"every": EVERY, "look_h": [4, 1, 24], "keep": [3, 5, 7], "thr": [-np.inf, 0.0, 0.02], "min_hold_h": [0, 4, 24], "max_buys": [np.inf, 4]},
    "trend":  {"every": EVERY, "thr": [0.0, 0.01, 0.02], "keep": [0.0, 0.005, 0.01], "min_hold_h": [0, 4, 24], "max_buys": [np.inf, 4]},
    "revert": {"every": EVERY, "thr": [2.0, 2.5, 3.0], "keep": [0.0, -0.5, 0.5], "min_hold_h": [0, 4], "max_buys": [np.inf, 4]},
}
# One-at-a-time changes from the live config: which single knob stops the fee bleed?
ABLATE = {
    "fast":   [{"every": 60}, {"every": 240}, {"every": 1440}, {"keep": 5}, {"keep": 7}, {"min_hold_h": 4}, {"min_hold_h": 24},
               {"max_buys": 4}, {"max_buys": 2}, {"thr": 0.01}, {"look_h": 4}, {"look_h": 24},
               {"every": 60, "keep": 5}, {"every": 240, "keep": 5}, {"keep": 5, "min_hold_h": 4}],
    "dip":    [{"every": 60}, {"every": 240}, {"every": 1440}, {"keep": 5}, {"keep": 7}, {"min_hold_h": 4}, {"min_hold_h": 24},
               {"max_buys": 4}, {"max_buys": 2}, {"thr": 0.02}, {"look_h": 24},
               {"every": 60, "keep": 5}, {"every": 240, "keep": 5}, {"keep": 5, "min_hold_h": 4}],
    "trend":  [{"every": 60}, {"every": 240}, {"keep": 0.005}, {"keep": 0.01}, {"min_hold_h": 4}, {"min_hold_h": 24}, {"max_buys": 4},
               {"thr": 0.02}],
    "revert": [{"every": 60}, {"every": 240}, {"thr": 2.5}, {"thr": 3.0}, {"keep": -0.5}, {"min_hold_h": 4}, {"max_buys": 4}],
}
SHORTLIST = 8
G = {}  # per-process data (set by setup)


def setup(path, spreads_path):
    T, syms, O, H, L, C = load(path)
    first = int(np.argmax(T % 86400 == 0))                     # start on a UTC midnight
    T, O, C = T[first:], O[first:], C[first:]
    n = len(T) - len(T) % BPD
    T, O, C = T[:n], O[:n], C[:n]
    X = np.empty_like(C); X[:-1] = (O[1:] + C[1:]) / 2; X[-1] = C[-1]
    days = n // BPD
    a, b = int(days * .6) * BPD, int(days * .8) * BPD
    G.update(T=T, C=C, X=X, syms=syms, valid=np.isfinite(C) & np.isfinite(X), half=half_spreads(syms, spreads_path),
             parts={"validation": (a, b), "test": (b, n)}, cache={}, btc=syms.index("BTC/USD"))
    return G


def hold_btc(lo, hi, cost):
    """Hold BTC: bought once at the first fill with the same fee + half-spread (like the live hold_btc book)."""
    T, C, X, j = G["T"], G["C"], G["X"], G["btc"]
    q = CAPITAL / (X[lo, j] * (1 + cost[j]))
    ends = [i for i in range(lo, hi) if (T[i] + STEP) % 86400 == 0]
    eq = np.array([CAPITAL] + [q * C[i, j] for i in ends])
    return (eq[1:] / eq[:-1] - 1)[1:]


def stats(r, fee_d, trades):
    eq = np.cumprod(1 + r)
    return {"total_pct": float((eq[-1] - 1) * 100), "bp_day": float(r.mean() * 1e4),
            "sharpe": float(r.mean() / (r.std() + 1e-12) * np.sqrt(365)), "maxdd_pct": float((eq / np.maximum.accumulate(eq) - 1).min() * 100),
            "fee_bp_day": float(fee_d.mean() * 1e4), "trades": int(trades), "trades_day": float(trades / len(r))}


def evaluate(strategy, p, part, seeds=0, fee=SIM_FEE):
    lo, hi = G["parts"][part]
    cost = fee + G["half"]
    EL, KEY, EX, mh = rules(strategy, G["C"], p, G["cache"])
    ev = policy(G["T"], EL, KEY, EX, lo, hi, p["every"], p["min_hold_h"], p["max_buys"], mh)
    r, fd, tr, _ = execute(ev, G["X"], G["C"], G["T"], lo, hi, cost)
    out = stats(r, fd, tr)
    btc = hold_btc(lo, hi, cost)
    out["btc_bp_day"], out["btc_total_pct"] = float(btc.mean() * 1e4), float((np.prod(1 + btc) - 1) * 100)
    out["gap_btc_bp_day"], out["p_btc"] = float((r - btc).mean() * 1e4), block_boot_p(r - btc)
    if seeds:
        rr = [execute(randomize(ev, G["valid"], s), G["X"], G["C"], G["T"], lo, hi, cost)[0] for s in range(seeds)]
        rm = np.mean(rr, 0)
        out["random_bp_day"] = float(rm.mean() * 1e4)
        out["random_total_pct"] = float(np.mean([np.prod(1 + x) - 1 for x in rr]) * 100)
        out["gap_rand_bp_day"], out["p_rand"] = float((r - rm).mean() * 1e4), block_boot_p(r - rm)
        out["gross_bp_day"] = float(execute(ev, G["X"], G["C"], G["T"], lo, hi, np.zeros_like(cost))[0].mean() * 1e4)
    return out


def configs(strategy):
    keys = list(GRID[strategy])
    for vals in itertools.product(*GRID[strategy].values()):
        p = dict(zip(keys, vals))
        if strategy == "revert" and p["min_hold_h"] * 4 >= 48:
            continue
        yield p


def show(p):
    return " ".join(f"{k}={'inf' if v == np.inf else '-inf' if v == -np.inf else v}" for k, v in p.items())


def work(args):
    strategy, data, spreads = args
    setup(data, spreads)
    t0 = time.time()
    screen = []
    for p in configs(strategy):
        v = evaluate(strategy, p, "validation")
        screen.append((v["bp_day"], p, v))
    screen.sort(key=lambda x: -x[0])
    print(f"[{strategy}] screened {len(screen)} configs on validation in {time.time()-t0:.0f}s", flush=True)
    short = []
    for _, p, _ in screen[:SHORTLIST]:
        v = evaluate(strategy, p, "validation", SEEDS)
        short.append((v["gap_rand_bp_day"], p, v))
        print(f"[{strategy}] val {show(p):70s} net {v['bp_day']:+6.1f} rnd {v['random_bp_day']:+6.1f} btc {v['btc_bp_day']:+6.1f} "
              f"fee {v['fee_bp_day']:5.1f} tr/d {v['trades_day']:.2f}", flush=True)
    short.sort(key=lambda x: -x[0])
    chosen = short[0][1]
    rows = {"strategy": strategy, "screened": len(screen), "chosen": show(chosen),
            "shortlist": [{"params": show(p), "validation": v} for _, p, v in short], "rows": []}
    variants = [("live", LIVE[strategy])] + [("live + " + show(d), {**LIVE[strategy], **d}) for d in ABLATE[strategy]] + [("chosen (val)", chosen)]
    for label, p in variants:
        row = {"label": label, "params": show(p)}
        for part in ("validation", "test"):
            row[part] = evaluate(strategy, p, part, SEEDS)
        row["test"]["bp_day_tier7_taker"] = evaluate(strategy, p, "test", 0, fee=0.0012)["bp_day"]
        row["test"]["bp_day_maker"] = evaluate(strategy, p, "test", 0, fee=MAKER)["bp_day"]
        rows["rows"].append(row)
        v, t = row["validation"], row["test"]
        print(f"[{strategy}] {label:42s} | val net {v['bp_day']:+6.1f} gapR {v['gap_rand_bp_day']:+6.1f} gapB {v['gap_btc_bp_day']:+6.1f} fee {v['fee_bp_day']:5.1f} "
              f"| test net {t['bp_day']:+6.1f} gapR {t['gap_rand_bp_day']:+6.1f} (p {t['p_rand']:.2f}) gapB {t['gap_btc_bp_day']:+6.1f} (p {t['p_btc']:.2f}) "
              f"fee {t['fee_bp_day']:5.1f} tr/d {t['trades_day']:.2f}", flush=True)
    v, t = rows["rows"][-1]["validation"], rows["rows"][-1]["test"]
    rows["pass"] = bool(v["gap_rand_bp_day"] > 0 and v["gap_btc_bp_day"] > 0 and t["gap_rand_bp_day"] > 0 and t["gap_btc_bp_day"] > 0
                        and t["p_rand"] < 0.05 and t["p_btc"] < 0.05 and t["trades"] >= 50)
    print(f"[{strategy}] done in {time.time()-t0:.0f}s; chosen {show(chosen)} pass={rows['pass']}", flush=True)
    return rows


def run(data, out, strategies):
    import multiprocessing as mp
    spreads = pathlib.Path(data).parent / "crypto_spreads.json"
    g = setup(data, spreads)
    ctx = {part: {"start": dt.datetime.fromtimestamp(int(g["T"][lo]), dt.timezone.utc).date().isoformat(),
                  "end": dt.datetime.fromtimestamp(int(g["T"][hi - 1]), dt.timezone.utc).date().isoformat(), "days": (hi - lo) // BPD}
           for part, (lo, hi) in g["parts"].items()}
    print("periods", json.dumps(ctx), "half-spread bp", dict(zip(g["syms"], np.round(g["half"] * 1e4, 1).tolist())), flush=True)
    with mp.get_context("fork").Pool(len(strategies)) as pool:
        res = pool.map(work, [(s, data, spreads) for s in strategies])
    pathlib.Path(out).write_text(json.dumps({"fee": SIM_FEE, "seeds": SEEDS, "periods": ctx, "results": res}, default=str, indent=1))
    print("saved", out)


if __name__ == "__main__":
    ap = argparse.ArgumentParser()
    ap.add_argument("command", choices=["fetch", "run"])
    ap.add_argument("--data", default=str(ROOT / "data/crypto_bars15.npz"))
    ap.add_argument("--years", type=float, default=3)
    ap.add_argument("--out", default=str(ROOT / "data/crypto_costs.json"))
    ap.add_argument("--strategies", default="fast,dip,trend,revert")
    a = ap.parse_args()
    if a.command == "fetch":
        fetch(a.data, a.years)
    else:
        run(a.data, a.out, a.strategies.split(","))
