"""Real retail order flow from delayed SIP trades: identify, sign, cache, describe, and mark out. Research only.

Identification (both methods use the same candidate set: off-exchange TRF prints, exchange code D, at a sub-penny price):
- BJZZ: Boehmer, Jones, Zhang & Zhang (2021), "Tracking Retail Investor Activity", Journal of Finance 76(5),
  2249-2305, doi:10.1111/jofi.13033. For TRF trades (exchange code D) let Z = 100 * mod(price, 0.01), the fraction
  of a cent. Z in (0, 0.4) -> retail seller-initiated, Z in (0.6, 1) -> retail buyer-initiated. Round-penny prints
  (Z = 0) and prints near the half-penny (0.4 <= Z <= 0.6, likely midpoint crosses) are not classified.
- BHJOS: Barber, Huang, Jorion, Odean & Schwarz (2024), "A (Sub)penny for Your Thoughts: Tracking Retail Investor
  Activity in TAQ", Journal of Finance 79(4), 2403-2427, doi:10.1111/jofi.13334. They placed ~85,000 real retail
  trades in six brokerage accounts (Dec 2021 - Jun 2022): BJZZ identified only ~35% of them as retail, and signed
  ~28% of the identified ones in the wrong direction (worse for stocks with spreads wider than a penny). Their fix
  keeps the identification but signs against the NBBO midpoint: above the midpoint -> buy, below -> sell, and trades
  between 40% and 60% of the NBBO spread are left unsigned. Signing error drops to ~5%; identification is unchanged.
  This module uses BHJOS as the default sign and keeps BJZZ for comparison.

Data: Alpaca market data v2, feed=sip (free plan: historical only, the most recent 15 minutes are refused with 403
"subscription does not permit querying recent SIP data"; 200 requests/minute). Trades carry exchange code `x` and
condition codes `c`; quotes are NBBO with sizes and exchange codes. Raw quotes are far too big to keep (~30M/day for
the universe), so each (symbol, session) job downloads trades + quotes, reduces them in memory, and writes one npz:
  cand_*  every sub-penny TRF candidate with regular conditions: t (ns), p, s, odd-lot flag, NBBO at fill time
          (bid, ask, bsz, asz) and the NBBO midpoint at fill + HORIZONS seconds (NaN past the fetched quotes)
  g_*     1-second NBBO grid (prevailing bid/ask/sizes at the end of each second; NaN where no quotes were fetched)
  m_*     per-minute aggregates of all trades (shares and prints: all / TRF / sub-penny TRF) and m_cov, the minutes
          whose trades were fetched
Caches live in data/retail/ (gitignored, regenerable, ~0.1-2 MB per symbol-session). Windows (minutes since the open)
bound the quote download: the 2026-10 study used four 30-minute windows (raw quotes for the universe are ~35M/day).

Usage:
  .venv/bin/python python/retail_flow.py fetch [--dates 2026-10-05,...|--sessions 6] [--symbols A,B] [--rpm 60]
      [--windows 0-30,120-150,240-270,360-390] [--no-quotes] [--cache data/retail_full]
    (the key's 200 req/min is shared with the live bot: keep --rpm <= 60 and never bulk-fetch during market hours)
  .venv/bin/python python/retail_flow.py stats [--cache DIR] [--json out.json]     per-symbol flow stats
  .venv/bin/python python/retail_flow.py markouts [--sign mid|bjzz] [--json out.json]   wholesaler markouts
Credentials come from APCA_API_KEY_ID / APCA_API_SECRET_KEY in the environment; never printed. Market data only.
"""
import argparse, datetime as dt, json, os, pathlib, sys, threading, time, urllib.error, urllib.parse, urllib.request
from concurrent.futures import ThreadPoolExecutor
import numpy as np

HERE = pathlib.Path(__file__).resolve().parent
ROOT = HERE.parent
CACHE = ROOT / "data" / "retail"
CAL = HERE / "calendar_xnys.json"
UNIVERSE = ["SPY", "QQQ", "IWM", "DIA", "XLK", "XLF", "XLE", "XLV", "XLY", "XLP", "XLI", "XLU", "XLB", "XLRE", "XLC",
            "AAPL", "MSFT", "NVDA", "AMZN", "META", "GOOGL", "TSLA", "AMD", "AVGO", "JPM", "NFLX", "COST", "LLY", "UNH", "XOM"]
HORIZONS = (1, 5, 30, 60, 300)  # markout horizons, seconds
OK_COND = set(" @I")  # regular sale / odd lot only; drops derivatively priced (4), average price (W), QCT (7), etc.
NS = 1_000_000_000


# ---------------------------------------------------------------- classification (pure; unit-tested)
def subpenny(p):
    """Z = 100 * mod(price, 0.01) in [0, 1), the fraction of a cent, robust to float noise (prices have <= 4-6 dp)."""
    c = np.round(np.asarray(p, float) * 100.0, 6)
    z = np.round(c - np.floor(c), 6)
    return np.where((z < 1e-6) | (z > 1 - 1e-6), 0.0, z)


def _z(p):
    """Scalar subpenny() for the download loop."""
    z = round(round(p * 100.0, 6) % 1.0, 6)
    return 0.0 if z < 1e-6 or z > 1 - 1e-6 else z


def bjzz_sign(p):
    """BJZZ (2021): +1 retail buy if Z in (0.6, 1), -1 retail sell if Z in (0, 0.4), 0 otherwise (round penny / mid)."""
    z = subpenny(p)
    return np.where((z > 0.6) & (z < 1), 1, np.where((z > 0) & (z < 0.4), -1, 0)).astype(np.int8)


def mid_sign(p, bid, ask):
    """BHJOS (2024): sign a sub-penny TRF print against the NBBO: position (p - bid) / (ask - bid) > 0.6 -> +1 buy,
    < 0.4 -> -1 sell, within [0.4, 0.6] or with no valid two-sided quote -> 0. Prints outside the NBBO keep the side
    they are on (above the ask is a buy, below the bid a sell)."""
    p, bid, ask = (np.asarray(a, float) for a in (p, bid, ask))
    w = ask - bid
    ok = (bid > 0) & (ask > 0) & (w > 0)
    pos = np.where(ok, (p - bid) / np.where(ok, w, 1.0), 0.5)
    return np.where(ok & (pos > 0.6), 1, np.where(ok & (pos < 0.4), -1, 0)).astype(np.int8)


def is_candidate(x, conds, p):
    """A retail candidate: TRF print (exchange D), only regular/odd-lot conditions, sub-penny price."""
    return x == "D" and set(conds) <= OK_COND and _z(p) > 0


# ---------------------------------------------------------------- markout math (pure; unit-tested)
def prevailing(qt, t):
    """Index of the last quote with time <= t (vectorised), -1 if none."""
    return np.searchsorted(qt, t, side="right") - 1


def markouts(sign, p, mid0, mid_h):
    """Wholesaler P&L per share marked to the midpoint at the horizon, given the retail sign (+1 buy / -1 sell).
    The wholesaler takes the other side: sells to a retail buyer at p, so it earns p - mid_h; buys from a seller,
    earns mid_h - p. Returns ($/share, bps of mid0). Rule 605's realized spread is twice this (2*D*(p - mid_h)); with
    mid_h = mid0 it is the effective half-spread the wholesaler captured (>= 0 for a correctly signed fill inside the
    touch; BHJOS signing makes it >= 0.1 spread by construction, BJZZ mis-signs pull it toward 0)."""
    sign, p, mid0, mid_h = (np.asarray(a, float) for a in (sign, p, mid0, mid_h))
    usd = sign * (p - mid_h)
    return usd, 1e4 * usd / mid0


# ---------------------------------------------------------------- fetch
class Limiter:
    """Global request pacing (requests/minute) shared by worker threads; also backs off when the server says the
    per-minute budget is nearly used up (the live bot shares this key)."""
    def __init__(self, rpm, floor=15):
        self.gap, self.floor, self.lock, self.next, self.n = 60.0 / rpm, floor, threading.Lock(), 0.0, 0
        self.slept, self.backoffs, self.remaining, self.t0 = 0.0, 0, None, time.time()

    def wait(self):
        with self.lock:
            now = time.time()
            t = max(now, self.next)
            self.next = t + self.gap
            self.n += 1
            self.slept += max(0.0, t - now)
            if self.n % 200 == 0:
                log(f"  {self.n} requests, {time.time() - self.t0:.0f}s, paced/backed-off {self.slept:.0f}s, "
                    f"{self.backoffs} backoffs, server remaining {self.remaining}")
        time.sleep(max(0.0, t - now))

    def seen(self, headers):
        try:
            rem, reset = int(headers.get("X-Ratelimit-Remaining", 999)), int(headers.get("X-Ratelimit-Reset", 0))
        except (TypeError, ValueError):
            return
        self.remaining = rem
        if rem < self.floor:
            with self.lock:
                self.backoffs += 1
                self.next = max(self.next, min(reset + 1.0, time.time() + 60))


def _opener():
    import ssl, certifi
    return urllib.request.build_opener(urllib.request.HTTPSHandler(context=ssl.create_default_context(cafile=certifi.where())))


OPENER = None


def get(path, q, lim):
    global OPENER
    OPENER = OPENER or _opener()
    headers = {"APCA-API-KEY-ID": os.environ["APCA_API_KEY_ID"], "APCA-API-SECRET-KEY": os.environ["APCA_API_SECRET_KEY"]}
    req = urllib.request.Request("https://data.alpaca.markets" + path + "?" + urllib.parse.urlencode(q), headers=headers)
    for attempt in range(8):
        lim.wait()
        try:
            with OPENER.open(req, timeout=90) as r:
                lim.seen(r.headers)
                return json.loads(r.read())
        except urllib.error.HTTPError as e:
            lim.seen(e.headers)
            if e.code != 429 and e.code < 500:
                raise RuntimeError(f"HTTP {e.code} for {path}: {e.read()[:200].decode(errors='replace')}")
        except (urllib.error.URLError, TimeoutError, ConnectionError):
            pass
        time.sleep(min(60, 2 ** attempt))
    raise RuntimeError("data API retries exhausted")


def ts_ns(s, base):
    """RFC3339 'YYYY-MM-DDTHH:MM:SS[.fffffffff]Z' (same UTC date as base midnight epoch ns) -> epoch ns."""
    sec = int(s[11:13]) * 3600 + int(s[14:16]) * 60 + int(s[17:19])
    frac = s[20:-1] if len(s) > 20 else ""
    return base + sec * NS + (int((frac + "000000000")[:9]) if frac else 0)


def pages(path, sym, start, end, lim):
    q, tok = dict(symbols=sym, start=start, end=end, feed="sip", limit=10000, sort="asc"), None
    key = "trades" if path.endswith("trades") else "quotes"
    while True:
        if tok:
            q["page_token"] = tok
        r = get(path, q, lim)
        yield r.get(key, {}).get(sym, [])
        tok = r.get("next_page_token")
        if not tok:
            return


def iso(epoch):
    return dt.datetime.fromtimestamp(epoch, dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


QUOTE_LEAD = 300  # quotes fetched before each window: a prevailing NBBO for the first prints and 5-minute features


def parse_windows(spec):
    """'0-30,240-270' (minutes since the open) -> [(0, 30), (240, 270)]; 'all' -> whole session."""
    return [(0, 390)] if spec in (None, "", "all") else [tuple(int(x) for x in w.split("-")) for w in spec.split(",")]


def reduce_window(sym, base, o, c, w0, w1, quotes, lim, agg, cov, g, res):
    """Trades in [w0, w1) and (optionally) quotes in [w0 - QUOTE_LEAD, min(w1 + 300 s, close)): append candidate
    rows with fill-time NBBO and horizon mids; fill the per-minute aggregates and the 1-second grid in place."""
    nmin = len(agg)
    ct, cp, cs, codd, ntr = [], [], [], [], 0
    for page in pages("/v2/stocks/trades", sym, iso(w0), iso(w1), lim):
        ntr += len(page)
        for r in page:
            t = ts_ns(r["t"], base)
            m = (t // NS - o) // 60
            if not 0 <= m < nmin:
                continue
            s, p, x = r["s"], r["p"], r["x"]
            agg[m, 0] += s; agg[m, 1] += 1
            if x == "D":
                agg[m, 2] += s; agg[m, 3] += 1
                conds = r.get("c") or ()
                if is_candidate(x, conds, p):
                    agg[m, 4] += s; agg[m, 5] += 1
                    ct.append(t); cp.append(p); cs.append(s); codd.append("I" in conds)
    cov[(w0 - o) // 60:(w1 - o) // 60] = 1
    ct = np.array(ct, np.int64); cp = np.array(cp, float)
    nq, q1 = 0, min(w1 + max(HORIZONS), c)
    qt = np.zeros(0, np.int64)
    if quotes:
        cols = [[] for _ in range(5)]
        for page in pages("/v2/stocks/quotes", sym, iso(w0 - QUOTE_LEAD), iso(q1), lim):
            nq += len(page)
            a = np.empty((len(page), 5)); k = 0
            for r in page:
                bp, ap = r["bp"], r["ap"]
                if bp > 0 and ap > bp:  # drop one-sided / locked / crossed
                    a[k] = (ts_ns(r["t"], base), bp, ap, r["bs"], r["as"]); k += 1
            for col, v in zip(cols, a[:k].T):
                col.append(v)
        qt, qb, qa, qbs, qas = (np.concatenate(v) if v else np.zeros(0) for v in cols)
        qt = qt.astype(np.int64)
        oq = np.argsort(qt, kind="stable"); qt, qb, qa, qbs, qas = qt[oq], qb[oq], qa[oq], qbs[oq], qas[oq]
    if len(qt) == 0:
        qb = qa = qbs = qas = np.zeros(0)
    take = lambda arr, i: np.where(i >= 0, arr[np.maximum(i, 0)], np.nan) if len(arr) else np.full(len(i), np.nan)
    i0 = prevailing(qt, ct)
    res["cand_t"].append(ct); res["cand_p"].append(cp); res["cand_s"].append(np.array(cs, np.float32))
    res["cand_odd"].append(np.array(codd, np.uint8))
    res["cand_bid"].append(take(qb, i0)); res["cand_ask"].append(take(qa, i0))
    res["cand_bsz"].append(take(qbs, i0).astype(np.float32)); res["cand_asz"].append(take(qas, i0).astype(np.float32))
    mid = (qb + qa) / 2
    for h in HORIZONS:
        th = ct + h * NS
        res[f"cand_m{h}"].append(np.where(th <= q1 * NS, take(mid, prevailing(qt, th)), np.nan))
    if len(qt):
        k0, k1 = max(0, w0 - QUOTE_LEAD - o), min(c, q1) - o  # grid seconds covered by fetched quotes
        gt = (np.arange(o + k0 + 1, o + k1 + 1, dtype=np.int64)) * NS
        gi = prevailing(qt, gt - 1)
        for key, arr in (("g_bid", qb), ("g_ask", qa), ("g_bsz", qbs), ("g_asz", qas)):
            g[key][k0:k1] = take(arr, gi)
    return ntr, nq, len(ct)


def fetch_one(sym, date, o, c, lim, out, windows=((0, 390),), quotes=True):
    """Download one symbol-session (only the given windows, minutes since the open) and write the reduced npz."""
    base = int(dt.datetime.fromisoformat(date).replace(tzinfo=dt.timezone.utc).timestamp()) * NS
    nmin = (c - o) // 60
    agg = np.zeros((nmin, 6))  # shares/prints: all, TRF, sub-penny TRF candidates
    cov = np.zeros(nmin, np.uint8)  # minutes whose trades were fetched
    g = {k: np.full(c - o, np.nan, np.float32 if k.endswith("sz") else float) for k in ("g_bid", "g_ask", "g_bsz", "g_asz")}
    keys = ["cand_t", "cand_p", "cand_s", "cand_odd", "cand_bid", "cand_ask", "cand_bsz", "cand_asz"] + [f"cand_m{h}" for h in HORIZONS]
    res = {k: [] for k in keys}
    tot = np.zeros(3, np.int64)
    for a, b in windows:
        w0, w1 = o + 60 * a, min(c, o + 60 * b)
        if w1 > w0:
            tot += reduce_window(sym, base, o, c, w0, w1, quotes, lim, agg, cov, g, res)
    res = {k: np.concatenate(v) for k, v in res.items()}
    res.update(g, m_agg=agg, m_cov=cov, meta=np.array([o, c, tot[0], tot[1], int(np.isfinite(res["cand_bid"]).sum())], np.int64))
    tmp = out.with_suffix(".tmp.npz")
    np.savez_compressed(tmp, **res)
    os.replace(tmp, out)
    return tuple(int(x) for x in tot)


def log(msg):
    print(msg, file=sys.stderr, flush=True)


def sessions(dates=None, n=None):
    cal = {d: (o, c) for d, o, c in json.loads(CAL.read_text())["sessions"]}
    today = dt.datetime.now(dt.timezone.utc)
    done = [d for d in sorted(cal) if cal[d][1] + 16 * 60 < today.timestamp()]  # closed and past the SIP delay
    picked = dates or done[-n:]
    return {d: cal[d] for d in picked}


def fetch(args):
    global CACHE
    CACHE = pathlib.Path(args.cache) if args.cache else CACHE
    CACHE.mkdir(parents=True, exist_ok=True)
    syms = args.symbols.split(",") if args.symbols else UNIVERSE
    cal = sessions(args.dates.split(",") if args.dates else None, args.sessions)
    lim = Limiter(args.rpm)
    jobs = [(s, d) for d in sorted(cal, reverse=True) for s in syms if not (CACHE / f"{s}_{d}.npz").exists()]
    log(f"{len(jobs)} symbol-sessions to fetch over {sorted(cal)} at <= {args.rpm} req/min")
    t0 = time.time()

    def run(job):
        s, d = job
        try:
            ntr, nq, nc = fetch_one(s, d, *cal[d], lim, CACHE / f"{s}_{d}.npz", parse_windows(args.windows),
                                    not args.no_quotes)
            log(f"{s} {d}: {ntr} trades, {nq} quotes, {nc} candidates; {lim.n} req, {time.time() - t0:.0f}s")
        except Exception as e:  # keep going; a rerun resumes the missing files
            log(f"{s} {d}: FAILED {e}")

    with ThreadPoolExecutor(args.workers) as ex:
        list(ex.map(run, jobs))
    log(f"done: {lim.n} requests in {time.time() - t0:.0f}s")


# ---------------------------------------------------------------- load / stats / markouts
def load(symbols=None, dates=None, cache=None):
    """{(sym, date): dict of arrays} for cached symbol-sessions, with derived sign columns."""
    out = {}
    for f in sorted(pathlib.Path(cache or CACHE).glob("*_*.npz")):
        if ".tmp" in f.name:
            continue
        s, d = f.stem.split("_")
        if (symbols and s not in symbols) or (dates and d not in dates):
            continue
        with np.load(f) as z:
            r = {k: z[k] for k in z.files}
        r.setdefault("m_cov", np.ones(len(r["m_agg"]), np.uint8))
        r["bjzz"] = bjzz_sign(r["cand_p"])
        r["mid"] = mid_sign(r["cand_p"], r["cand_bid"], r["cand_ask"])
        out[s, d] = r
    return out


SIZE_BUCKETS = [(1, 99, "odd <100"), (100, 499, "100-499"), (500, 1999, "500-1999"), (2000, 4999, "2000-4999"),
                (5000, 1e12, ">=5000")]
# Time-of-day bands; the default fetch windows (0-30,120-150,240-270,360-390) are the four 30-minute bands.
TOD = [(0, 30, "09:30-10:00"), (30, 120, "10:00-11:30"), (120, 150, "11:30-12:00"), (150, 240, "12:00-13:30"),
       (240, 270, "13:30-14:00"), (270, 360, "14:00-15:30"), (360, 390, "15:30-16:00")]


def stats(data):
    """Per-symbol retail flow stats using the BHJOS (midpoint) sign; BJZZ shown alongside."""
    rows = {}
    for s in sorted({k[0] for k in data}):
        days = [data[k] for k in sorted(data) if k[0] == s]
        n_min = sum(int(d["m_cov"].sum()) for d in days)
        cov_min = np.sum([d["m_cov"] for d in days], axis=0)  # sessions covering each minute of the day
        agg = sum(d["m_agg"].sum(0) for d in days)
        sg = np.concatenate([d["mid"] for d in days]); bj = np.concatenate([d["bjzz"] for d in days])
        has_nbbo = float(np.isfinite(np.concatenate([d["cand_bid"] for d in days])).mean()) if len(sg) else 0.0
        if has_nbbo < 0.5:  # trades-only cache: fall back to the BJZZ sign
            sg = bj
        sz = np.concatenate([d["cand_s"] for d in days]).astype(float)
        t = np.concatenate([(d["cand_t"] // NS - d["meta"][0]) / 60 for d in days])
        r = sg != 0
        rv = sz[r]
        buy, sell = rv[sg[r] > 0].sum(), rv[sg[r] < 0].sum()
        prof = [float((r & (t >= a) & (t < b)).sum() / max(1, cov_min[a:b].sum())) for a, b, _ in TOD]
        rows[s] = dict(
            sessions=len(days), sign="BHJOS midpoint" if has_nbbo >= 0.5 else "BJZZ (no NBBO)", total_prints=int(agg[1]), total_shares=float(agg[0]),
            trf_share_of_volume=float(agg[2] / agg[0]), subpenny_trf_share=float(agg[4] / agg[0]),
            retail_trades_per_min=float(r.sum() / n_min), retail_share_of_volume=float(rv.sum() / agg[0]),
            bjzz_trades_per_min=float((bj != 0).sum() / n_min),
            bjzz_vs_mid_sign_disagree=float(((bj != 0) & r & (bj != sg)).sum() / max(1, ((bj != 0) & r).sum()))
            if has_nbbo >= 0.5 else None,
            unsigned_share=float((~r).mean()),
            outside_nbbo_share=float(np.mean(np.concatenate([((d["cand_p"] < d["cand_bid"]) | (d["cand_p"] > d["cand_ask"]))[
                np.isfinite(d["cand_bid"])] for d in days]))) if has_nbbo >= 0.5 else None,
            size_p10_50_90_99=[float(x) for x in np.percentile(rv, [10, 50, 90, 99])] if len(rv) else [],
            size_mean=float(rv.mean()) if len(rv) else 0.0, odd_lot_share=float(np.concatenate(
                [d["cand_odd"] for d in days])[r].mean()) if len(rv) else 0.0,
            buy_sell_imbalance=float((buy - sell) / max(1, buy + sell)),
            daily_imbalance=[float(((d["cand_s"] * d["mid"]).sum()) / max(1, (d["cand_s"] * (d["mid"] != 0)).sum()))
                             for d in days],
            covered_minutes=n_min,
            tod_rate_vs_avg={lab: round(v / (r.sum() / n_min), 3) if r.sum() and cov_min[a:b].sum() else None
                             for (a, b, lab), v in zip(TOD, prof)})
    return rows


def markout_table(data, sign_key="mid"):
    """Retail trades with a valid NBBO: per-trade wholesaler markouts at each horizon. Returns flat arrays."""
    cols = {k: [] for k in ["sym", "tod", "size", "p", "mid0", "spread_bps", "sign"] + [f"m{h}" for h in HORIZONS]}
    for (s, d), r in sorted(data.items()):
        # at or inside the NBBO only: a wholesaler fill can't trade through; outside prints are stale or mis-timed
        g = (r[sign_key] != 0) & np.isfinite(r["cand_bid"]) & (r["cand_p"] >= r["cand_bid"]) & (r["cand_p"] <= r["cand_ask"])
        mid0 = ((r["cand_bid"] + r["cand_ask"]) / 2)[g]
        cols["sym"] += [s] * int(g.sum())
        cols["tod"].append(((r["cand_t"][g] // NS - r["meta"][0]) / 60))
        cols["size"].append(r["cand_s"][g].astype(float)); cols["p"].append(r["cand_p"][g]); cols["mid0"].append(mid0)
        cols["spread_bps"].append(1e4 * (r["cand_ask"] - r["cand_bid"])[g] / mid0); cols["sign"].append(r[sign_key][g])
        for h in HORIZONS:
            cols[f"m{h}"].append(r[f"cand_m{h}"][g])
    return {k: (np.array(v) if k == "sym" else np.concatenate(v)) for k, v in cols.items()}


def summarize_markouts(T):
    def block(mask):
        o = dict(n=int(mask.sum()), shares=float(T["size"][mask].sum()))
        es_usd, es_bps = markouts(T["sign"][mask], T["p"][mask], T["mid0"][mask], T["mid0"][mask])
        o["eff_half_spread_bps"] = float(es_bps.mean()); o["eff_half_spread_usd"] = float(es_usd.mean())
        for h in HORIZONS:
            mh = T[f"m{h}"][mask]
            f = np.isfinite(mh)
            usd, bps = markouts(T["sign"][mask][f], T["p"][mask][f], T["mid0"][mask][f], mh[f])
            w = T["size"][mask][f]
            o[f"ws_markout_bps_{h}s"] = float(bps.mean())
            o[f"ws_markout_usd_{h}s"] = float(usd.mean())
            o[f"ws_markout_usd_sw_{h}s"] = float((usd * w).sum() / w.sum())  # share-weighted, like Rule 605
            o[f"adverse_share_{h}s"] = float((bps < 0).mean())
        return o
    out = dict(all=block(np.ones(len(T["p"]), bool)))
    out["by_size"] = {lab: block((T["size"] >= a) & (T["size"] <= b)) for a, b, lab in SIZE_BUCKETS}
    out["by_tod"] = {lab: block((T["tod"] >= a) & (T["tod"] < b)) for a, b, lab in TOD}
    out["by_symbol"] = {s: block(T["sym"] == s) for s in sorted(set(T["sym"]))}
    return out


def main():
    ap = argparse.ArgumentParser()
    sub = ap.add_subparsers(dest="cmd", required=True)
    f = sub.add_parser("fetch")
    f.add_argument("--dates"); f.add_argument("--sessions", type=int, default=6); f.add_argument("--symbols")
    f.add_argument("--rpm", type=int, default=60); f.add_argument("--workers", type=int, default=2)
    f.add_argument("--windows", default="all", help="minutes since the open, e.g. 0-30,240-270 (default all)")
    f.add_argument("--no-quotes", action="store_true", help="trades only (BJZZ stats; no NBBO, no markouts)")
    f.add_argument("--cache", help="cache directory (default data/retail)")
    for name in ("stats", "markouts"):
        p = sub.add_parser(name); p.add_argument("--json"); p.add_argument("--symbols"); p.add_argument("--sign", default="mid")
        p.add_argument("--cache")
    a = ap.parse_args()
    if a.cmd == "fetch":
        return fetch(a)
    data = load(a.symbols.split(",") if a.symbols else None, cache=a.cache)
    if a.cmd == "stats":
        res = stats(data)
    else:
        res = summarize_markouts(markout_table(data, a.sign))
    txt = json.dumps(res, indent=1)
    if a.json:
        pathlib.Path(a.json).write_text(txt)
    print(txt)


if __name__ == "__main__":
    main()
