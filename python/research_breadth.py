"""Offline: does a wider universe (breadth) turn the weak intraday ridge signal into a usable edge?
Research only; nothing here runs live.

Usage:
  .venv/bin/python python/research_breadth.py fetch --env /path/.env [--days 1460] [--out data/bars5_wide.npz]
  .venv/bin/python python/research_breadth.py run [data/bars5_wide.npz] [out.json]

Universe rule (deterministic, universe() below): the 30 live names (intraday.UNIVERSE) first, then names from the
fixed POOL ranked by median daily dollar volume (sum of close x volume over a session's IEX 5-minute bars) over the
TRAINING sessions only (the first 60% of the sample, so the ranking uses no validation/test data), descending, ties by
symbol. A pool name is eligible only if it has bars in >= 95% of training sessions and in >= 95% of all sessions (this
drops recent IPOs / listings such as ARM). Nested sizes: 30 = live, 60 / 100 / 150 = live + the top 30 / 70 / 120.
POOL is today's (2026) large / liquid S&P 500 members plus plain, unlevered ETFs (no leveraged or inverse products,
no volatility ETNs, one share class per company: GOOGL, not GOOG). Survivorship: POOL is picked with hindsight
(today's large caps, several added to the S&P 500 because they rose during the sample: PLTR, COIN, SMCI, DELL, CRWD,
UBER, ABNB, KKR, APO), so absolute returns of a wider book are biased upward. The same bias hits the model book and its
same-policy random book, so the model-minus-random gap is the cleaner comparison, but not bias-free (a winner-heavy
universe rewards momentum-like scores).

Download: Alpaca market-data REST only (v2/stocks/bars, feed=iex, adjustment=split, the retrain.fetch code path), 5
symbols per request over one kept-alive TLS connection (the API returns ~2000 bars per page whatever the limit, so
4 years is ~30-40 pages per symbol), paced to <= 1 request per 1.05 s (< 60/min; the live bot shares the key) with
exponential backoff on 429 / 5xx, per-group checkpoints (--ckpt; a rerun resumes) and a hard deadline after which it
stops and saves what it has. Keys are read from --env into this process's environment only. Saved compactly: t as
uint32 epoch seconds, prices / volume as float32, np.savez_compressed (~13.6 bytes per bar).
The data/bars5_wide.npz made on 2026-10-14 holds the 30 live names + the first 120 POOL names (through JNJ): the Mac
slept on battery mid-download, so the rest of health care, industrials and consumer were never fetched. The rule
then ranks within what is in the file (the pool is tilted to tech / financials / energy / ETFs).

Experiment (run): for each nested universe size, the live recipes trained only on that universe:
- intraday: the live ridge (10 features, 30-minute label, lambda in 1..1000 by validation rank IC), threshold = 95th
  pct of validation scores, every 15 min top 5 above it at 10% each, flat 10 min before the close; random book =
  same pick counts, names drawn at random (retrain / intraday.simulate semantics, vectorised).
- swing: the retrain swing recipe (1-day next-close label, hourly decisions 09:45..14:45, q98 entry of validation
  decision scores, top 5 at 10%, fixed 5-session hold, carried overnight); random book = scores permuted across
  available names at each decision (research_swing.sim).
60/20/20 chronological split with one-session purge (intraday) / 6-session purge (swing); 5 bp per side. Configs are
fixed in advance (no search), so "rank on validation" reduces to: choose lambda and thresholds on validation only,
report validation and test. Random books average 32 seeds; p = research_pairs.block_boot_p of the daily gap.
Variant "scaled": positions grow with breadth (5 x N / 30, weight 0.5 / positions, same gross), to spend the extra
breadth on more simultaneous bets rather than a pickier top 5.
"""
import argparse, datetime as dt, http.client, json, os, pathlib, sys, time, urllib.parse
import numpy as np

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import intraday as I
import retrain as R
import research_data as D
import research_swing as RS
from research_pairs import block_boot_p

POOL = [
    # ETFs (unlevered): bonds, commodities, international, industry
    "TLT", "IEF", "HYG", "LQD", "GLD", "SLV", "USO", "EEM", "EFA", "FXI", "EWZ", "EWJ", "KWEB", "SMH", "SOXX", "XBI",
    "KRE", "KBE", "XOP", "XRT", "XHB", "ITB", "GDX", "ARKK", "VNQ", "IYR", "VTI", "VOO", "IVV", "RSP",
    # tech / communication
    "ORCL", "CRM", "ADBE", "INTC", "QCOM", "TXN", "CSCO", "IBM", "MU", "AMAT", "LRCX", "KLAC", "ADI", "ON", "MCHP",
    "NXPI", "INTU", "NOW", "PANW", "CRWD", "SNPS", "CDNS", "ANET", "DELL", "HPQ", "HPE", "WDC", "STX", "ACN", "PLTR",
    "UBER", "ABNB", "PYPL", "COIN", "SMCI", "ARM", "ENPH", "FSLR", "DIS", "CMCSA", "T", "VZ", "TMUS", "CHTR", "WBD",
    "EBAY",
    # financials
    "BAC", "WFC", "C", "GS", "MS", "SCHW", "V", "MA", "AXP", "BLK", "COF", "USB", "PNC", "MET", "AIG", "PGR", "CB",
    "SPGI", "ICE", "CME", "KKR", "BX", "APO",
    # energy / materials / utilities / real estate
    "CVX", "COP", "SLB", "EOG", "OXY", "MPC", "PSX", "VLO", "HAL", "DVN", "FCX", "NEM", "LIN", "DOW", "NEE", "DUK",
    "SO", "PLD", "AMT", "EQIX",
    # health care
    "JNJ", "PFE", "MRK", "ABBV", "ABT", "AMGN", "GILD", "BMY", "CVS", "CI", "ELV", "HUM", "TMO", "DHR", "ISRG", "MDT",
    "SYK", "BSX", "REGN", "VRTX", "MRNA", "ZTS",
    # industrials / transport
    "CAT", "DE", "HON", "GE", "UPS", "FDX", "BA", "LMT", "RTX", "NOC", "GD", "MMM", "UNP", "CSX", "NSC", "DAL", "UAL",
    "AAL",
    # consumer
    "HD", "LOW", "MCD", "SBUX", "NKE", "WMT", "TGT", "KO", "PEP", "PG", "CCL", "RCL", "MAR", "BKNG", "EXPE", "F", "GM",
    "MDLZ", "MO", "PM", "CL", "KHC", "GIS", "TJX", "ROST", "LULU", "CMG", "YUM", "DG", "DLTR", "ORLY", "AZO", "ADP",
]
SIZES = (30, 60, 100, 150)
COVERAGE = 0.95
TRAIN_FRAC, VAL_FRAC = 0.6, 0.8
LAMBDAS = [1, 10, 100, 1000]  # retrain.train's grid
SEEDS = 32


# ---------------------------------------------------------------- universe rule (unit-tested: tests/test_research_breadth.py)
def dollar_volume(bars, bounds):
    """{sym: (median daily dollar volume, sessions with bars)} over sessions given as [(open_epoch, close_epoch)]."""
    b = np.asarray(bounds, float).reshape(-1, 2)
    out = {}
    for s, d in bars.items():
        t = np.asarray(d["t"], float)
        lo, hi = np.searchsorted(t, b[:, 0]), np.searchsorted(t, b[:, 1])
        cs = np.r_[0.0, np.cumsum(np.asarray(d["c"], float) * np.asarray(d["v"], float))]
        dv, have = cs[hi] - cs[lo], hi > lo
        out[s] = (float(np.median(dv[have])) if have.any() else 0.0, int(have.sum()))
    return out


def universe(base, pool, dv, n_train, cover_all, size):
    """The first `size` names: `base` (in its order) then eligible pool names by (-median dollar volume, symbol).
    dv: {sym: (median dollar volume over training sessions, training sessions with bars)}; cover_all: {sym: fraction
    of all sessions with bars}. Pool names already in base, or under COVERAGE on either count, are skipped."""
    seen = set(base)
    elig = [s for s in dict.fromkeys(pool) if s not in seen and s in dv
            and dv[s][1] >= COVERAGE * n_train and cover_all.get(s, 0.0) >= COVERAGE]
    ranked = sorted(elig, key=lambda s: (-dv[s][0], s))
    return (list(base) + ranked)[:size]


# ---------------------------------------------------------------- download (market data only)
def load_env(path):
    """KEY=VALUE lines into os.environ (lab.py parsing); nothing is printed."""
    for line in pathlib.Path(path).read_text().splitlines():
        if "=" in line and not line.lstrip().startswith("#"):
            key, value = line.split("=", 1)
            os.environ.setdefault(key.strip(), value.strip().strip(chr(34)).strip(chr(39)))


class Pacer:
    def __init__(self, interval):
        self.interval, self.last, self.requests, self.throttled, self.failures = interval, 0.0, 0, 0, 0

    conn = None

    def get(self, q, headers):
        """retrain._get with pacing, a 429 counter, logged (code-only) failures, and one kept-alive TLS connection
        (lab.HTTPS_CONTEXT; a fresh handshake per page was slow here). Redirects are refused like lab.HTTPS_OPENER."""
        path = "/v2/stocks/bars?" + urllib.parse.urlencode(q)
        for attempt in range(8):
            while time.time() < self.last + self.interval:  # spin: on the Mac at night time.sleep(1) stretched to minutes
                pass
            self.last = time.time()
            self.requests += 1
            try:
                if self.conn is None:
                    self.conn = http.client.HTTPSConnection("data.alpaca.markets", timeout=30, context=I.lab.HTTPS_CONTEXT)
                self.conn.request("GET", path, headers=headers)
                r = self.conn.getresponse()
                body = r.read()
                if r.status == 200:
                    dt_req = time.time() - self.last
                    if dt_req > 5:
                        R.log(f"slow request: {dt_req:.1f} s")
                    return json.loads(body)
                if r.status == 429:
                    self.throttled += 1
                elif r.status < 500:
                    raise RuntimeError(f"data API HTTP {r.status}")
                why = f"HTTP {r.status}"
            except (http.client.HTTPException, OSError) as e:
                why = type(e).__name__
                if self.conn is not None:
                    self.conn.close()
                self.conn = None
            self.failures += 1
            R.log(f"request failed ({why}), retry {attempt + 1} in {2 ** (attempt + 1)} s")
            time.sleep(2 ** (attempt + 1))
        raise RuntimeError("data API retries exhausted")


def fetch(symbols, days, pacer, deadline, ckpt_dir):
    """retrain.fetch with 10000-bar pages, pacing, a deadline (epoch s: groups not started by then are skipped) and
    per-group checkpoints in ckpt_dir (a rerun resumes). Returns ({sym: {field: array}}, complete)."""
    import array
    headers = {"APCA-API-KEY-ID": os.environ["APCA_API_KEY_ID"], "APCA-API-SECRET-KEY": os.environ["APCA_API_SECRET_KEY"]}
    ckpt_dir = pathlib.Path(ckpt_dir); ckpt_dir.mkdir(parents=True, exist_ok=True)
    end = dt.datetime.combine(dt.datetime.now(dt.timezone.utc).date(), dt.time(), dt.timezone.utc)  # midnight: resumable
    start = end - dt.timedelta(days=days)
    bounds = np.array(sorted(R.calendar(start.date().isoformat(), end.date().isoformat()).values()), float)
    bars, complete = {}, True
    for g in range(0, len(symbols), 5):
        group, token = symbols[g:g + 5], None
        ck = ckpt_dir / f"{end.date()}-{days}-{'_'.join(group)}.npz"
        if ck.exists():
            bars.update(D.load(ck))
            continue
        if time.time() > deadline:
            complete = False
            R.log(f"deadline reached: stopping before {symbols[g]}")
            break
        raw = {s: {f: array.array("d") for f in R.FIELDS} for s in group}
        t0, n0 = time.time(), pacer.requests
        while True:
            q = dict(symbols=",".join(group), timeframe="5Min", start=start.strftime("%Y-%m-%dT%H:%M:%SZ"),
                     end=end.strftime("%Y-%m-%dT%H:%M:%SZ"), feed="iex", adjustment="split", limit=10000, sort="asc")
            if token:
                q["page_token"] = token
            page = pacer.get(q, headers)
            if pacer.requests % 100 == 0:
                R.log(f"{pacer.requests} requests, {time.time() - t0:.0f} s into {group[0]}..")
            for s, v in (page.get("bars") or {}).items():
                dst = raw.get(s)
                if dst is None:
                    continue
                for b in v:
                    t = I.parse_t(b["t"]).timestamp()
                    j = np.searchsorted(bounds[:, 0], t, side="right") - 1
                    if j >= 0 and t < bounds[j, 1]:
                        dst["t"].append(t)
                        for f in R.FIELDS[1:]:
                            dst[f].append(float(b[f]))
            token = page.get("next_page_token")
            del page
            if not token:
                break
        got = {s: {f: np.asarray(a) for f, a in d.items()} for s, d in raw.items() if len(d["t"])}
        save_compact(ck, got)
        bars.update(D.load(ck))
        R.log(f"fetched {','.join(group)} ({pacer.requests - n0} requests in {time.time() - t0:.0f} s; total "
              f"{pacer.requests} requests, {pacer.throttled} x 429, {pacer.failures} failures)")
    return bars, complete


def save_compact(path, bars):
    out = {}
    for s, d in bars.items():
        out[f"{s}|t"] = np.asarray(d["t"]).astype(np.uint32)
        for f in R.FIELDS[1:]:
            out[f"{s}|{f}"] = np.asarray(d[f], np.float32)
    np.savez_compressed(path, **out)


def cmd_fetch(a):
    load_env(a.env)
    syms = list(dict.fromkeys(list(I.UNIVERSE) + POOL))
    deadline = dt.datetime.fromisoformat(a.deadline).timestamp()
    pacer, t0 = Pacer(a.interval), time.time()
    bars, complete = fetch(syms, a.days, pacer, deadline, a.ckpt)
    save_compact(a.out, bars)
    print(json.dumps({"saved": a.out, "bytes": os.path.getsize(a.out), "symbols": len(bars), "complete": complete,
                      "missing": sorted(set(syms) - set(bars)), "bars": sum(len(d["t"]) for d in bars.values()),
                      "requests": pacer.requests, "http_429": pacer.throttled, "failed_requests": pacer.failures, "seconds": round(time.time() - t0)}))


# ---------------------------------------------------------------- grids
NB = 78


def grids(bars, syms, dates, cal, idx):
    """Dense (day, bar, sym) arrays for `syms` (column order): O open, C close (float64), F the 10 live features
    (float32, retrain.features_arrays: the live code path), close minute per day. NaN where a bar is missing."""
    nd, N = len(dates), len(syms)
    O = np.full((nd, NB, N), np.nan); C = np.full((nd, NB, N), np.nan)
    F = np.full((nd, NB, N, len(I.FEATURES)), np.nan, np.float32)
    close = np.zeros(nd, np.int32)
    col = {s: j for j, s in enumerate(syms)}
    sl = lambda s, y: {f: bars[s][f][idx[s][y][0]:idx[s][y][1]] for f in R.FIELDS}
    for di, x in enumerate(dates):
        open_epoch, close_epoch = cal[x]
        close[di] = int((close_epoch - open_epoch) // 60)
        prev_x = dates[di - 1] if di else None
        today = {s: sl(s, x) for s in syms if x in idx[s]}
        prev = {s: sl(s, prev_x) for s in today if prev_x and prev_x in idx[s]}
        for s, (m, Fs) in R.features_arrays(today, prev, open_epoch).items():
            j = col[s]
            g = np.clip(np.asarray(m) // 5, 0, NB - 1)
            O[di, g, j] = today[s]["o"]; C[di, g, j] = today[s]["c"]; F[di, g, j] = Fs
    return O, C, F, close


def last_close(C):
    """(raw last close per (day, sym), NaN when no bars; forward-filled)."""
    nd, _, N = C.shape
    ok = np.isfinite(C)
    k = NB - 1 - np.argmax(ok[:, ::-1, :], axis=1)
    last = np.take_along_axis(C, k[:, None, :], axis=1)[:, 0, :]
    last[~ok.any(1)] = np.nan
    ff = last.copy()
    for d in range(1, nd):
        m = ~np.isfinite(ff[d]); ff[d, m] = ff[d - 1, m]
    return last, ff


def intraday_labels(O, close):
    """The live 30-minute label per (day, bar k, sym): open of bar k+7 / open of bar k+1 - 1, entry minute in
    [15, close - 45] (intraday.build)."""
    Y = np.full(O.shape, np.nan)
    h = I.HORIZON + 1
    Y[:, :-h] = O[:, h:] / O[:, 1:NB - h + 1] - 1
    em = (np.arange(NB) + 1) * 5
    Y[~((em[None, :] >= 15) & (em[None, :] <= close[:, None] - 45))] = np.nan
    return Y


def swing_labels(O, last, close):
    """retrain.swing_label on the grid: next session's last close / open of bar k+1 - 1, entry minute in [15, close-10]."""
    e = np.full(O.shape, np.nan); e[:, :-1] = O[:, 1:]
    nxt = np.full(last.shape, np.nan); nxt[:-1] = last[1:]
    Y = nxt[:, None, :] / e - 1
    em = (np.arange(NB) + 1) * 5
    Y[~((em[None, :] >= 15) & (em[None, :] <= close[:, None] - 10))] = np.nan
    return Y


# ---------------------------------------------------------------- intraday book (intraday.simulate, vectorised over books)
def price_at(O, C, d, T):
    """intraday.simulate's price_at for every name: open of the bar starting at T, else the last close before T."""
    g = T // 5
    p = O[d, g].copy()
    if g:
        Cb = C[d, :g]
        ok = np.isfinite(Cb)
        k = g - 1 - np.argmax(ok[::-1], axis=0)
        lastc = np.where(ok.any(0), Cb[k, np.arange(Cb.shape[1])], np.nan)
        p = np.where(np.isfinite(p), p, lastc)
    return p


def intraday_tape(days, close, SC, O, C):
    """Decisions every SLOT minutes from 15 to close-30: the score of the bar ending at T where it and the bar at T
    exist (else NaN = unavailable), entry price (open at T), exit price (price_at T), and each day's flatten price
    (price_at close-10). Returns (sc, entry, exitpx, step_day, flat)."""
    sc, en, ex, sd = [], [], [], []
    flat = np.full((len(days), O.shape[2]), np.nan)
    for li, d in enumerate(days):
        cm = int(close[d])
        for T in range(15, cm - 30 + 1, I.SLOT):
            k, g = T // 5 - 1, T // 5
            avail = np.isfinite(O[d, k]) & np.isfinite(O[d, g]) & np.isfinite(SC[d, k])
            sc.append(np.where(avail, SC[d, k], np.nan)); en.append(O[d, g]); ex.append(price_at(O, C, d, T)); sd.append(li)
        flat[li] = price_at(O, C, d, cm - 10)
    return np.array(sc), np.array(en), np.array(ex), np.array(sd), flat


def sim_intraday(sc, en, ex, sd, flat, thr, n_random=0, seed=0, pos=I.POSITIONS, w=I.WEIGHT, cost=I.COST):
    """intraday.simulate over one split for the model (row 0) and n_random books that draw the model's pick count at
    each decision uniformly from the available names (retrain's random book). At each decision the top `pos`
    available names above thr are the target set: holdings outside it are sold at the exit price, new names bought
    at the entry price; all flat at close-10. P&L in fractions of the day's starting equity (intraday.simulate's
    daily return): an exit adds w x (r - (1 + r) x cost), an entry costs w x cost. Returns (daily (B, ndays),
    trades (B,)); unit-tested against intraday.simulate in tests/test_research_breadth.py."""
    steps, N = sc.shape
    ndays = flat.shape[0]
    B = 1 + n_random
    rng = np.random.default_rng(seed)
    entry = np.full((B, N), np.nan)
    daily, trades = np.zeros((B, ndays)), np.zeros(B, np.int64)

    def close_out(mask, price, d):
        nonlocal entry
        p = np.where(np.isfinite(price), price, entry)
        r = np.where(mask, p / np.where(mask, entry, 1.0) - 1, 0.0)
        daily[:, d] += np.where(mask, w * (r - (1 + r) * cost), 0.0).sum(1)
        trades[:] += mask.sum(1)
        entry = np.where(mask, np.nan, entry)

    for i in range(steps):
        d = sd[i]
        avail = np.isfinite(sc[i])
        s = np.where(avail, sc[i], -np.inf)
        top = np.argsort(-s, kind="stable")[:pos]
        top = top[s[top] > thr]
        chosen = np.zeros((B, N), bool)
        chosen[0, top] = True
        k = min(len(top), int(avail.sum()))
        if n_random and k:
            u = np.where(avail[None, :], rng.random((n_random, N)), -1.0)
            np.put_along_axis(chosen[1:], np.argsort(-u, axis=1)[:, :k], True, axis=1)
        close_out(np.isfinite(entry) & ~chosen, ex[i][None, :], d)
        new = chosen & ~np.isfinite(entry)
        entry = np.where(new, en[i][None, :], entry)
        daily[:, d] -= w * cost * new.sum(1)
        if i == steps - 1 or sd[i + 1] != d:
            close_out(np.isfinite(entry), flat[d][None, :], d)
    return daily, trades


def swing_tape(days, close, SC, O):
    """research_swing.steps_for at the live swing decisions (retrain.swing_decisions: 09:45 .. 14:45 hourly)."""
    sc, op, sd = [], [], []
    for li, d in enumerate(days):
        for T in R.swing_decisions(int(close[d])):
            sc.append(SC[d, T // 5 - 1]); op.append(O[d, T // 5]); sd.append(li)
    return np.array(sc), np.array(op), np.array(sd)


def summary(daily, trades, gross):
    """Book stats; gross = the same books before costs, so the gap splits into picking (gross gap) and turnover."""
    r, rnd = daily[0], daily[1:].mean(0)
    gap, ggap = r - rnd, gross[0] - gross[1:].mean(0)
    return {"gross_gap_bp": float(ggap.mean() * 1e4), "p_gross_gap": block_boot_p(ggap), "bp_day": float(r.mean() * 1e4), "random_bp_day": float(rnd.mean() * 1e4), "gap_bp": float(gap.mean() * 1e4),
            "p_gap": block_boot_p(gap), "trades_per_day": float(trades[0] / len(r)),
            "random_trades_per_day": float(trades[1:].mean() / len(r)),
            "sharpe": float(r.mean() / r.std() * np.sqrt(252)) if r.std() > 0 else 0.0}


# ---------------------------------------------------------------- experiment
def run(a):
    t0 = time.time()
    log = lambda msg: print(f"[{time.time() - t0:5.0f}s] {msg}", flush=True)
    bars = D.load(a.data)
    dates, cal, idx = D.sessions(bars)
    n = len(dates)
    ta, tb = int(n * TRAIN_FRAC), int(n * VAL_FRAC)
    dv = dollar_volume(bars, [cal[x] for x in dates[:ta]])
    cover = {s: len(v) / n for s, v in idx.items()}
    full = universe(I.UNIVERSE, POOL, dv, ta, cover, max(SIZES))
    sizes = sorted({k for k in SIZES if k < len(full)} | {len(full)})
    dropped = sorted(s for s in POOL if s in bars and s not in full and (dv[s][1] < COVERAGE * ta or cover[s] < COVERAGE))
    log(f"{n} sessions {dates[0]}..{dates[-1]}; universe {len(full)} names, sizes {sizes}; ineligible (coverage): {dropped}")
    O, C, F, close = grids(bars, full, dates, cal, idx)
    del bars
    log("grids built")
    last, ff = last_close(C)
    labels = {"intraday": intraday_labels(O, close), "swing": swing_labels(O, last, close)}
    okF = np.all(np.isfinite(F), -1)
    dix = np.broadcast_to(np.arange(n)[:, None, None], O.shape)
    jix = np.broadcast_to(np.arange(len(full))[None, None, :], O.shape)
    val, test = list(range(ta + 1, tb)), list(range(tb + 1, n))
    splits = {"intraday": (dix < ta, (dix > ta) & (dix < tb), dix > tb),                      # retrain: 1-session purge
              "swing": (dix < ta - RS.PURGE, (dix > ta) & (dix < tb - RS.PURGE), dix > tb)}  # research_swing purge
    out = {"sessions": n, "range": [dates[0], dates[-1]], "train": [dates[0], dates[ta - 1]],
           "val": [dates[val[0]], dates[val[-1]]], "test": [dates[test[0]], dates[-1]], "seeds": SEEDS, "universe": full,
           "ineligible": dropped, "median_dollar_volume_train": {s: dv[s][0] for s in full}, "results": {}}
    gaps = {}
    for N in sizes:
        res = out["results"][str(N)] = {}
        for policy, Y in labels.items():
            tr_m, va_m, te_m = splits[policy]
            ok = np.isfinite(Y) & okF & (jix < N)
            y, X = Y[ok], F[ok]
            tr, va, te = tr_m[ok], va_m[ok], te_m[ok]
            lam, vic, m = max(RS.fit_lambdas(X, y, tr, va, LAMBDAS), key=lambda r: r[1])
            tic = I.rank_ic(I.score(m, X[te].astype(np.float64)), y[te])
            row = {"lambda": lam, "val_ic": vic, "test_ic": tic, "n_train": int(tr.sum()), "n_test": int(te.sum())}
            if policy == "intraday":  # retrain: 95th pct of validation-row scores
                thr = float(np.quantile(I.score(m, X[va].astype(np.float64)), .95))
            del X, y
            SC = np.full(O.shape[:2] + (N,), np.nan)
            for d in val + test:
                SC[d] = I.score(m, F[d, :, :N].reshape(-1, F.shape[-1]).astype(np.float64)).reshape(NB, N)
            variants = {"live": (I.POSITIONS, I.WEIGHT)}
            scaled = max(I.POSITIONS, int(round(I.POSITIONS * N / 30)))
            if scaled != I.POSITIONS:  # same 50% gross, spread over more names
                variants["scaled"] = (scaled, I.POSITIONS * I.WEIGHT / scaled)
            for split, days in (("val", val), ("test", test)):
                if policy == "intraday":
                    tape = intraday_tape(days, close, SC, O[:, :, :N], C[:, :, :N])
                else:
                    tape = swing_tape(days, close, SC, O[:, :, :N])
                    if split == "val":  # retrain.train_swing: q98 of validation scores at the decisions
                        thr = float(np.quantile(tape[0][np.isfinite(tape[0]) & np.isfinite(tape[1])], R.SWING_Q))
                for vn, (pos, w) in variants.items():
                    if policy == "intraday":
                        daily, trades = sim_intraday(*tape, thr, SEEDS, seed=1, pos=pos, w=w)
                        gross, _ = sim_intraday(*tape, thr, SEEDS, seed=1, pos=pos, w=w, cost=0.0)  # same draws
                    else:
                        g, tu, _, trades = RS.sim(*tape, ff[days, :N], thr, np.inf, R.SWING_HOLD, R.SWING_HOLD, SEEDS,
                                                  seed=1, pos=pos, w=w)
                        daily, gross = g - I.COST * tu, g
                    st = row.setdefault(vn, {"positions": pos, "weight": w})[split] = summary(daily, trades, gross)
                    gap = daily[0] - daily[1:].mean(0)
                    gaps[(policy, vn, split, N)] = gap
                    base_gap = gaps.get((policy, "live", split, sizes[0]))
                    if N != sizes[0] and base_gap is not None:  # is the wider book's edge over random bigger than N=30's?
                        st["gap_vs_30_bp"] = float((gap - base_gap).mean() * 1e4)
                        st["p_vs_30"] = block_boot_p(gap - base_gap)
            row["threshold"] = thr
            res[policy] = row
            del SC
            log(f"N={N:3d} {policy:8s} lam={lam:<5g} IC val {vic:+.4f} test {tic:+.4f} | " + " | ".join(
                f"{vn} test {row[vn]['test']['bp_day']:+.2f} rnd {row[vn]['test']['random_bp_day']:+.2f} "
                f"p {row[vn]['test']['p_gap']:.2f}" for vn in variants))
    print_table(out)
    pathlib.Path(a.out).write_text(json.dumps(out, indent=1))
    log(f"wrote {a.out}")


def print_table(out):
    print(f"\n{out['sessions']} sessions {out['range'][0]}..{out['range'][1]}; val {out['val'][0]}..{out['val'][1]}, "
          f"test {out['test'][0]}..{out['test'][1]}; 5 bp/side; bp/day of a constant book; random = mean of "
          f"{out['seeds']} same-policy books; p = block-bootstrap P(gap <= 0); d30v/d30t = val/test gap minus the "
          f"N=30 live gap (p = P(difference <= 0)); rtr = random trades/day; ggap = test gap before costs (picking alone)")
    print(f"{'policy':8s} {'N':>3s} {'var':6s} {'pos':>3s} {'valIC':>7s} {'testIC':>7s} | {'val':>6s} {'rnd':>6s} {'gap':>6s} "
          f"{'p':>4s} {'tr/d':>5s} | {'test':>6s} {'rnd':>6s} {'gap':>6s} {'p':>4s} {'tr/d':>5s} {'rtr':>5s} {'ggap':>6s} {'p':>4s} | {'d30v':>5s} {'p':>4s} {'d30t':>5s} {'p':>4s}")
    for policy in ("intraday", "swing"):
        for N, res in out["results"].items():
            row = res[policy]
            for vn in ("live", "scaled"):
                if vn in row:
                    v, t = row[vn]["val"], row[vn]["test"]
                    print(f"{policy:8s} {N:>3s} {vn:6s} {row[vn]['positions']:3d} {row['val_ic']:+7.4f} {row['test_ic']:+7.4f} | "
                          f"{v['bp_day']:6.2f} {v['random_bp_day']:6.2f} {v['gap_bp']:6.2f} {v['p_gap']:4.2f} {v['trades_per_day']:5.1f} | "
                          f"{t['bp_day']:6.2f} {t['random_bp_day']:6.2f} {t['gap_bp']:6.2f} {t['p_gap']:4.2f} {t['trades_per_day']:5.1f} "
                          f"{t['random_trades_per_day']:5.1f} {t['gross_gap_bp']:6.2f} {t['p_gross_gap']:4.2f} | "
                          + (f"{v['gap_vs_30_bp']:5.2f} {v['p_vs_30']:4.2f} {t['gap_vs_30_bp']:5.2f} {t['p_vs_30']:4.2f}" if "p_vs_30" in t else ""))


def main():
    p = argparse.ArgumentParser()
    sub = p.add_subparsers(dest="command", required=True)
    f = sub.add_parser("fetch")
    f.add_argument("--env", required=True)
    f.add_argument("--days", type=int, default=1460)
    f.add_argument("--out", default=str(I.ROOT / "data/bars5_wide.npz"))
    f.add_argument("--interval", type=float, default=1.05)
    f.add_argument("--ckpt", default=str(I.ROOT / "data/bars5_wide_parts"), help="per-group checkpoints (delete after)")
    f.add_argument("--deadline", default="2026-10-14T08:40:00-04:00")
    r = sub.add_parser("run")
    r.add_argument("data", nargs="?", default=str(I.ROOT / "data/bars5_wide.npz"))
    r.add_argument("out", nargs="?", default="research_breadth.json")
    a = p.parse_args()
    cmd_fetch(a) if a.command == "fetch" else run(a)


if __name__ == "__main__":
    main()
