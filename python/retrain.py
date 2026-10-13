"""Nightly challenger trainer for the stock day bot. Runs on the Fly machine after the close (spawned by the engine).

Fetches about a year of 5-minute IEX bars for the live universe once and trains two recipes from it, sequentially:
- base: the live recipe from python/intraday.py (ridge on the same 10 features, 60/20/20 chronological split, lambda
  picked on validation IC, threshold = 95th percentile of validation scores) -> models/day-challenger.json
- calendar: the same plus intraday.CALENDAR (Monday, Friday, first hour, last hour) -> models/day-challenger-cal.json
- swing: the base 10 features and ridge recipe on a multi-day label (python/research_swing.py, config
  base/1d/hourly/q98/half/5/5): the next session's last close over the open of the bar after the scored bar; threshold
  = 98th percentile of validation scores at the hourly decisions -> models/day-challenger-swing.json, read by the
  Swing shadow book (src/books.rs), never by the bot's policy
All are written in the day-active.json format, atomically. It never touches models/day-active.json: promotion is
manual and user-confirmed (python/promotion.py).

Memory: numpy only (no pandas / exchange_calendars; sessions come from python/calendar_xnys.json). Bars live in flat
arrays (highs/lows/volume as float32), features are computed from arrays (bit-identical to intraday.features_for on
the same inputs), training rows are reduced to running moments, and only validation/test sessions are kept. The
calendar recipe adds a second 14-column moment matrix and one byte per held-out row (its calendar flags); its
widened features are built per chunk / per session on demand, so the peak is the same as training the base alone.
The swing recipe adds one more 10-column moment matrix (its training labels look one session ahead in the bars,
which are all in memory) and rebuilds its held-out rows from S as index lists, so it stores no feature rows; it runs
first, before the calendar recipe's peak. The fetched bars are released once built (train(release=True)).
Measured on the Mac for 30 symbols x 1 year from a cache: max RSS 123-132 MB before the swing recipe and bar release,
113-130 MB after (phys footprint 91-94 -> 83-89 MB); ~5 s plus the data download (~160 s).
Output keys match day-active.json plus "role": "challenger", "recipe", "trainer", "champion" (the active version) and
"threshold_q995" (99.5th percentile of validation scores, the Patient book's entry bar). The swing file also has
"label", "label_definition", "horizon_sessions", "hold_sessions", "threshold_quantile", "decision_minutes_after_open".

Usage: .venv/bin/python python/retrain.py [--days 365] [--out models/day-challenger.json]
       [--out-cal models/day-challenger-cal.json] [--out-swing models/day-challenger-swing.json]
       [--recipes base,calendar,swing] [--cache file.npz] [--no-fetch]
Prints one summary line (JSON) per trained model on stdout; progress goes to stderr. Exit 0 on success, 1 on failure.
"""
import argparse, array, datetime as dt, hashlib, json, os, pathlib, sys, time, urllib.error, urllib.parse, urllib.request
import numpy as np

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import intraday as I  # features, fit, score, simulate: the same code path as training and live inference

ROOT = I.ROOT
CAL = pathlib.Path(__file__).resolve().parent / "calendar_xnys.json"
FIELDS = ("t", "o", "h", "l", "c", "v")
TYPE = {"t": "d", "o": "d", "c": "d", "h": "f", "l": "f", "v": "f"}  # highs/lows/volume only feed features: float32 is plenty


def peak_rss_mb():
    import resource
    r = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
    return round(r / 1e6 if sys.platform == "darwin" else r / 1e3)  # bytes on macOS, KiB on Linux


def log(msg):
    print(msg, file=sys.stderr, flush=True)


def calendar(start, end):
    """{date: (open_epoch, close_epoch)} for XNYS sessions in [start, end] from the generated session table."""
    return {d: (o, c) for d, o, c in json.loads(CAL.read_text())["sessions"] if start <= d <= end}


def _get(q, headers):
    req = urllib.request.Request("https://data.alpaca.markets/v2/stocks/bars?" + urllib.parse.urlencode(q), headers=headers)
    for attempt in range(6):
        try:
            with I.lab.HTTPS_OPENER.open(req, timeout=60) as r:
                return json.load(r)
        except urllib.error.HTTPError as e:
            if e.code != 429 and e.code < 500:
                raise
        except (urllib.error.URLError, TimeoutError):
            pass
        time.sleep(2 ** attempt)
    raise RuntimeError("data API retries exhausted")


def fetch(symbols, days):
    """5-minute IEX bars (split-adjusted) for the last `days` calendar days, regular session only.
    Returns ({sym: {field: float64 array}}, requests)."""
    headers = {"APCA-API-KEY-ID": os.environ["APCA_API_KEY_ID"], "APCA-API-SECRET-KEY": os.environ["APCA_API_SECRET_KEY"]}
    end = dt.datetime.now(dt.timezone.utc)
    start = end - dt.timedelta(days=days)
    bounds = np.array(sorted(calendar(start.date().isoformat(), end.date().isoformat()).values()), float)
    raw = {s: {f: array.array(TYPE[f]) for f in FIELDS} for s in symbols}
    requests = 0
    for g in range(0, len(symbols), 5):
        group, token = symbols[g:g + 5], None
        while True:
            q = dict(symbols=",".join(group), timeframe="5Min", start=start.strftime("%Y-%m-%dT%H:%M:%SZ"),
                     end=end.strftime("%Y-%m-%dT%H:%M:%SZ"), feed="iex", adjustment="split", limit=5000, sort="asc")  # smaller pages: less JSON in memory at once
            if token:
                q["page_token"] = token
            page = _get(q, headers)
            requests += 1
            for s, v in (page.get("bars") or {}).items():
                dst = raw.get(s)
                if dst is None:
                    continue
                for b in v:
                    t = I.parse_t(b["t"]).timestamp()
                    j = np.searchsorted(bounds[:, 0], t, side="right") - 1
                    if j >= 0 and t < bounds[j, 1]:
                        dst["t"].append(t)
                        for f in FIELDS[1:]:
                            dst[f].append(float(b[f]))
            token = page.get("next_page_token")
            del page
            if not token:
                break
            time.sleep(0.25)
        log(f"fetched {','.join(group)} ({requests} requests)")
    return {s: {f: np.frombuffer(a, np.float64 if TYPE[f] == "d" else np.float32) for f, a in d.items()} for s, d in raw.items() if len(d["t"])}, requests


def save_cache(path, bars):
    np.savez(path, **{f"{s}|{f}": a for s, d in bars.items() for f, a in d.items()})


def load_cache(path):
    out = {}
    with np.load(path) as z:
        for k in z.files:
            s, f = k.split("|")
            out.setdefault(s, {})[f] = z[k].astype(np.float64 if TYPE[f] == "d" else np.float32)
    return out


class At:
    """Minute -> bar index lookup with the dict interface intraday.simulate expects (`.get(m)` and `[m]`),
    backed by the sorted minute array instead of a per-session dict (much smaller)."""
    __slots__ = ("m",)

    def __init__(self, m):
        self.m = m

    def get(self, minute, default=None):
        i = int(np.searchsorted(self.m, minute))
        return i if i < len(self.m) and self.m[i] == minute else default

    def __getitem__(self, minute):
        i = self.get(minute)
        if i is None:
            raise KeyError(minute)
        return i


def base_features_arrays(d, p, open_epoch):
    """intraday.base_features on arrays (same expressions, so bit-identical): d/p = today's / previous session's
    {field: array}; open_epoch = today's 09:30 ET. Avoids building a dict per bar."""
    o, h, l, c, v = (np.asarray(d[k], float) for k in "ohlcv")
    pc = np.asarray(p["c"], float) if p is not None else np.zeros(0)
    pv = np.asarray(p["v"], float) if p is not None else np.zeros(0)
    n = len(c)
    tail_c = pc[-6:]
    allc = np.concatenate([tail_c, c])
    idx = np.arange(n) + len(tail_c)
    ret = lambda k: allc[idx] / allc[np.maximum(idx - k, 0)] - 1
    tp = (h + l + c) / 3
    cv = np.cumsum(v)
    vwap = np.where(cv > 0, np.cumsum(tp * v) / np.where(cv > 0, cv, 1), c)
    hi, lo = np.maximum.accumulate(h), np.minimum.accumulate(l)
    rng = hi - lo
    pos = np.where(rng > 0, (c - lo) / np.where(rng > 0, rng, 1), 0.5)
    tail_v = pv[-12:]
    allv = np.concatenate([tail_v, v])
    vr = np.ones(n)
    for k in range(n):
        i = k + len(tail_v)
        w = allv[max(0, i - 12):i]
        m = w.mean() if len(w) else 0.0
        vr[k] = v[k] / m if m > 0 else 1.0
    vr = np.clip(vr, 0, 10)
    gap = o[0] / pc[-1] - 1 if len(pc) else 0.0
    minutes = ((np.asarray(d["t"]) - open_epoch) // 60).astype(int)
    mins = (minutes + 5) / 390
    F = np.column_stack([ret(1), ret(3), ret(6), c / vwap - 1, pos, vr, np.full(n, gap), mins])
    return minutes, F


def features_arrays(today, prev, open_epoch):
    """intraday.features_for on arrays: {sym: arrays today}, {sym: arrays previous session} -> {sym: (minutes, F)}."""
    base = {s: base_features_arrays(d, prev.get(s), open_epoch) for s, d in today.items() if len(d["t"])}
    spy = base.get("SPY")
    sm, sr = (spy[0], spy[1][:, 2]) if spy else (None, None)
    return {s: (m, I.add_market(m, F, sm, sr)) for s, (m, F) in base.items()}


def session_bars(d, sym):
    """List-of-dict bars for one symbol-session (the shape intraday.features_for takes)."""
    t = d["t"]
    return [{"t": dt.datetime.fromtimestamp(t[i], dt.timezone.utc).isoformat(), "o": float(d["o"][i]), "h": float(d["h"][i]),
             "l": float(d["l"][i]), "c": float(d["c"][i]), "v": float(d["v"][i])} for i in range(len(t))]


class Moments:
    """Running sums over training rows (n, Σx, Σxxᵀ, Σxy, Σy): enough for the standardized ridge fit, so training
    rows never need to be stored."""
    def __init__(self, p):
        self.n, self.sx, self.sxx, self.sxy, self.sy = 0, np.zeros(p), np.zeros((p, p)), np.zeros(p), 0.0

    def add(self, F, y):
        self.n += len(y); self.sx += F.sum(0); self.sy += y.sum()
        self.sxx += np.einsum("ni,nj->ij", F, F); self.sxy += np.einsum("ni,n->i", F, y)  # einsum: no BLAS scratch


def fit(M, lam):
    """intraday.fit from training moments. With z = (x - mean) / std on the same rows, Σz = 0, so the normal equations
    split into intercept = mean(y) and (ZᵀZ + λI) w = Zᵀy with ZᵀZ = D⁻¹(Σxxᵀ - n·mean·meanᵀ)D⁻¹, Zᵀy = D⁻¹(Σxy - mean·Σy)."""
    mean = M.sx / M.n
    cov = M.sxx - M.n * np.outer(mean, mean)
    std = np.sqrt(np.maximum(np.diag(cov) / M.n, 0))
    std[std < 1e-12] = 1
    zz = cov / np.outer(std, std)
    zy = (M.sxy - mean * M.sy) / std
    w = np.linalg.solve(zz + np.eye(len(zz)) * lam, zy)
    return {"mean": mean.tolist(), "std": std.tolist(), "coef": [M.sy / M.n, *w.tolist()], "ridge": lam}


def pack_calendar(C):
    """Calendar columns (n x 4 of 0/1) -> one byte per row."""
    return (C @ np.array([1, 2, 4, 8])).astype(np.uint8)


def unpack_calendar(bits):
    """One byte per row -> calendar columns (n x 4 of 0.0/1.0), the inverse of pack_calendar."""
    return ((bits[:, None] >> np.arange(4)) & 1).astype(float)


class CalendarView:
    """S with each session's features widened by the calendar columns, built per session on access (what
    intraday.simulate reads for a 14-feature model), so the widened arrays never all exist at once."""
    def __init__(self, S):
        self.S = S

    def __getitem__(self, x):
        day = self.S[x]
        return {"close": day["close"], "syms": {s: {**v, "F": np.column_stack([v["F"], I.calendar_features(v["m"], x)])}
                                                for s, v in day["syms"].items()}}


def build(bars):
    """The compact equivalent of intraday.build. Returns (dates, S, moments, X, Y, di, a, b, cal_moments, cal_bits,
    swing_moments): training sessions (< a) go into running moments (base 10, base + calendar 14, and base 10 against
    the swing label, see swing_label); only validation/test sessions keep per-session arrays (S), float32 base feature
    rows (X) and their packed calendar flags. The swing recipe's held-out rows are rebuilt from S (swing_rows), so it
    adds no per-row buffers here."""
    t_all = np.concatenate([d["t"] for d in bars.values()])
    first = dt.datetime.fromtimestamp(t_all.min(), dt.timezone.utc).date().isoformat()
    last = dt.datetime.fromtimestamp(t_all.max(), dt.timezone.utc).date().isoformat()
    del t_all
    cal = calendar(first, last)
    dates = sorted(cal)
    # Slice each symbol's arrays by session once.
    idx = {}
    opens = np.array([cal[x][0] for x in dates]); closes = np.array([cal[x][1] for x in dates])
    for s, d in bars.items():
        lo, hi = np.searchsorted(d["t"], opens), np.searchsorted(d["t"], closes)
        idx[s] = {x: (int(a), int(b)) for x, a, b in zip(dates, lo, hi) if b > a}
    dates = [x for x in dates if any(x in v for v in idx.values())]
    n = len(dates)
    a, b = int(n * .6), int(n * .8)

    def sl(s, x):
        lo, hi = idx[s][x]
        return {f: bars[s][f][lo:hi] for f in FIELDS}

    # Held-out rows go into buffers sized by the bar count of the held-out sessions (an upper bound), not a list + concat.
    held = set(dates[a + 1:])
    cap = sum(hi - lo for s in idx for x, (lo, hi) in idx[s].items() if x in held)
    S, M, MC, MS, k_out = {}, Moments(len(I.FEATURES)), Moments(len(I.FEATURES) + len(I.CALENDAR)), Moments(len(I.FEATURES)), 0
    X, Y, DI = np.empty((cap, len(I.FEATURES)), np.float32), np.empty(cap), np.empty(cap, np.int32)
    CB = np.empty(cap, np.uint8)
    for di, x in enumerate(dates):
        if di == a:
            continue  # purge session between train and validation
        prev_x = dates[di - 1] if di else None
        today = {s: sl(s, x) for s in bars if x in idx[s]}
        prev = {s: sl(s, prev_x) for s in today if prev_x and prev_x in idx[s]}
        feats = features_arrays(today, prev, cal[x][0])
        del today, prev
        close_min = I.et_minute(dt.datetime.fromtimestamp(cal[x][1], dt.timezone.utc))
        keep = di > a
        next_x = dates[di + 1] if di + 1 < n else None
        if keep:
            S[x] = {"close": close_min, "syms": {}}
        for s, (m, F) in feats.items():
            d = sl(s, x)
            m = np.asarray(m, np.int32)
            at = At(m)
            if keep:
                S[x]["syms"][s] = {"m": m, "o": d["o"].copy(), "c": d["c"].copy(), "F": F.astype(np.float32), "at": at}
            if not keep and next_x is not None and next_x in idx[s]:
                # Swing label on training rows: the next session's last close (bars are all in memory, so no buffering).
                k_sw, y_sw = swing_label(m, d["o"], at, close_min, float(bars[s]["c"][idx[s][next_x][1] - 1]))
                if len(k_sw):
                    MS.add(F[k_sw], y_sw)
            rows, ys = [], []
            for k, mk in enumerate(m):
                e, ex = at.get(int(mk) + 5), at.get(int(mk) + 5 * (I.HORIZON + 1))
                if e is None or ex is None or not (15 <= mk + 5 <= close_min - 45):
                    continue
                rows.append(k); ys.append(d["o"][ex] / d["o"][e] - 1)
            if not rows:
                continue
            C = I.calendar_features(m[rows], x)
            if keep:
                j = k_out + len(rows)
                X[k_out:j] = F[rows]; Y[k_out:j] = ys; DI[k_out:j] = di; CB[k_out:j] = pack_calendar(C); k_out = j
            else:
                y = np.array(ys)
                M.add(F[rows], y)
                MC.add(np.column_stack([F[rows], C]), y)
        del feats
    return dates, S, M, X[:k_out], Y[:k_out], DI[:k_out], a, b, MC, CB[:k_out], MS


def score(model, X, chunk=8192, cal_bits=None):
    """intraday.score over float32 rows in chunks (einsum, no BLAS scratch). A calendar model (14 features) gets
    each chunk widened with its rows' calendar columns from `cal_bits`."""
    mean, std, coef = np.array(model["mean"]), np.array(model["std"]), np.array(model["coef"])
    wide = len(mean) > X.shape[1]
    out = np.empty(len(X))
    for i in range(0, len(X), chunk):
        x = X[i:i + chunk].astype(np.float64)
        if wide:
            x = np.column_stack([x, unpack_calendar(cal_bits[i:i + chunk])])
        z = (x - mean) / std
        out[i:i + chunk] = coef[0] + np.einsum("ni,i->n", z, coef[1:])
    return out


def ranks(x):
    """Ordinal ranks, identical to np.argsort(np.argsort(x)) (the inverse of the same sort permutation)."""
    r = np.empty(len(x))
    r[np.argsort(x)] = np.arange(len(x))
    return r


def rank_ic(scores, y_ranks):
    """intraday.rank_ic with the target ranks computed once."""
    return float(np.corrcoef(ranks(scores), y_ranks)[0, 1]) if len(scores) > 2 else float("nan")


# ---------------------------------------------------------------- swing recipe (python/research_swing.py)
# Recommended config base/1d/hourly/q98/half/5/5: the base 10 features, label = the next session's last close over the
# open of the bar after the scored bar (research_swing.labels, horizon "1d"), entry above the 98th percentile of
# validation scores at the hourly decisions, top 5 long at 10%, a fixed 5-session hold (min = max, so the keep rule
# never matters), carried overnight. The live Swing book (src/books.rs, src/day.rs swing_step) runs it.
SWING_DECISIONS = (15, 75, 135, 195, 255, 315)  # minutes after the open: the live hourly slots 09:45 ... 14:45
# (books::patient_slot). Research also decided at 15:45, but live slots end at 15:30.
SWING_Q = 0.98
SWING_HOLD = 5          # sessions held, counted on the trading calendar


def swing_label(m, o, at, close_min, next_last):
    """Swing label rows for one symbol-session: (row indices k, labels). Row k (the bar starting m[k] minutes after the
    open, scored once it has closed) enters at the open of the bar after it (minute m[k] + 5) and is labelled
    next_last / that open - 1, where next_last is the symbol's last close of the NEXT session. Rows whose entry minute
    is outside [15, close - 10] (research_swing.labels) or whose next bar is missing get no label."""
    m = np.asarray(m)
    if not len(m) or not (np.isfinite(next_last) and next_last > 0):
        return np.zeros(0, int), np.zeros(0)
    em = m + 5
    e = np.minimum(np.searchsorted(m, em), len(m) - 1)
    k = np.flatnonzero((m[e] == em) & (em >= 15) & (em <= close_min - 10))
    return k, next_last / np.asarray(o, float)[e[k]] - 1


def swing_rows(S, ds, next_of):
    """Held-out swing rows rebuilt from S for sessions `ds` whose next session is in S: (groups, labels) with groups
    a list of (that symbol-session's F in S, row indices) in label order. No feature rows are copied."""
    groups, ys = [], [np.zeros(0)]
    for x in ds:
        nx = next_of.get(x)
        if nx not in S:
            continue
        nd = S[nx]["syms"]
        for sym, v in S[x]["syms"].items():
            if sym in nd:
                k, y = swing_label(v["m"], v["o"], v["at"], S[x]["close"], float(nd[sym]["c"][-1]))
                if len(k):
                    groups.append((v["F"], k)); ys.append(y)
    return groups, np.concatenate(ys)


def score_groups(model, groups):
    """Scores of swing_rows groups, concatenated in label order."""
    return np.concatenate([np.zeros(0)] + [score(model, F[k]) for F, k in groups])


def swing_decisions(close_min):
    """Decision minutes (after the open) on a session closing `close_min` minutes after the open."""
    return [T for T in SWING_DECISIONS if T <= close_min - 10]


def swing_decision_scores(S, ds, model):
    """Scores at the swing decisions (the bar ending at T, with the next bar's open available): the threshold sample."""
    out = []
    for x in ds:
        day = S[x]
        for v in day["syms"].values():
            sc = None
            for T in swing_decisions(day["close"]):
                k, e = v["at"].get(T - 5), v["at"].get(T)
                if k is not None and e is not None:
                    sc = score(model, v["F"]) if sc is None else sc
                    out.append(sc[k])
    return np.array(out)


def simulate_swing(ds, S, model, thr, random_seed=None, hold=SWING_HOLD):
    """research_swing.sim for one book over consecutive sessions `ds` (constant book: net = gross - cost x turnover).
    At each decision: mark holdings to the price (open of the bar after the scored one), sell those held >= `hold`
    sessions, then buy the top POSITIONS names (by score) above `thr` not already held at WEIGHT each (a forced exit
    does not re-enter on the same decision). Mark at each session's last close; liquidate at the end. With random_seed
    the scores are shuffled across the available names at every decision (the same-policy random book).
    Returns (daily net returns, per-trade returns)."""
    rng = np.random.default_rng(random_seed) if random_seed is not None else None
    held, daily, trades = {}, [], []   # sym -> [shares, entry session index, mark, entry price]
    for li, x in enumerate(ds):
        day = S[x]
        gross = turn = 0.0
        sc = {sym: score(model, v["F"]) for sym, v in day["syms"].items()}
        for T in swing_decisions(day["close"]):
            px, avail = {}, {}
            for sym, v in day["syms"].items():
                k, e = v["at"].get(T - 5), v["at"].get(T)
                if e is not None:
                    px[sym] = float(v["o"][e])
                    if k is not None:
                        avail[sym] = float(sc[sym][k])
            if rng is not None and avail:
                names = sorted(avail)
                avail = dict(zip(names, rng.permutation([avail[n] for n in names]).tolist()))
            for sym, h in held.items():
                if sym in px:
                    gross += h[0] * (px[sym] - h[2]); h[2] = px[sym]
            ranked = [sym for sym, v in sorted(avail.items(), key=lambda kv: (-kv[1], kv[0]))[:I.POSITIONS] if v > thr]
            exits = [sym for sym, h in held.items() if sym in avail and li - h[1] >= hold]
            for sym in exits:
                h = held.pop(sym)
                turn += h[0] * px[sym]; trades.append(px[sym] / h[3] - 1)
            for sym in ranked:
                if len(held) < I.POSITIONS and sym not in held and sym not in exits:
                    held[sym] = [I.WEIGHT / px[sym], li, px[sym], px[sym]]
                    turn += I.WEIGHT
        for sym, h in held.items():
            v = day["syms"].get(sym)
            if v is not None and len(v["c"]):
                c = float(v["c"][-1]); gross += h[0] * (c - h[2]); h[2] = c
        if li == len(ds) - 1:
            for h in held.values():
                turn += h[0] * h[2]; trades.append(h[2] / h[3] - 1)
        daily.append(gross - I.COST * turn)
    return np.array(daily), np.array(trades)


def train_swing(dates, S, MS, a, b, lambdas=(1, 10, 100, 1000)):
    """The swing recipe from its training moments and S: (model, val_ic, threshold, results). Lambda by validation
    rank IC like the other recipes; threshold = the SWING_Q quantile of validation scores at the swing decisions."""
    next_of = dict(zip(dates, dates[1:]))
    val_dates, test_dates = dates[a + 1:b], dates[b + 1:]
    gv, yv = swing_rows(S, val_dates, next_of)
    if MS.n < 100 or len(yv) < 3:
        raise RuntimeError(f"swing: too few rows ({MS.n} training, {len(yv)} validation)")
    rv = ranks(yv)
    best = None
    for lam in lambdas:
        m = fit(MS, lam)
        ic = rank_ic(score_groups(m, gv), rv)
        if best is None or ic > best[1]:
            best = (lam, ic, m)
    lam, val_ic, model = best
    del gv, yv, rv
    log(f"swing: fit ridge={lam}, peak rss {peak_rss_mb()} MB")
    thr = float(np.quantile(swing_decision_scores(S, val_dates, model), SWING_Q))
    results = {}
    for name, ds in [("validation", val_dates), ("test", test_dates)]:
        g, y = swing_rows(S, ds, next_of)
        daily, trades = simulate_swing(ds, S, model, thr)
        rd, rt = simulate_swing(ds, S, model, thr, random_seed=7)
        results[name] = {"model": I.summarize(daily, trades), "random": I.summarize(rd, rt),
                         "ic": rank_ic(score_groups(model, g), ranks(y)), "samples": int(len(y))}
        del g, y
    return model, val_ic, thr, results


RECIPES = {"base": I.FEATURES, "calendar": I.FEATURES + I.CALENDAR, "swing": I.FEATURES}


def train(bars, digest, recipes=("base",), release=False):
    """Trains each recipe on one shared build, sequentially. Returns {recipe: model}. With release=True the caller's
    `bars` dict is emptied once built (nothing after the build reads raw bars; S keeps the held-out sessions), which
    frees the fetched arrays before the recipes' peaks."""
    dates, S, M, X, Y, di, a, b, MC, CB, MS = build(bars)
    universe = sorted(bars)
    if release:
        bars.clear()
    n = len(dates)
    log(f"built {n} sessions, {M.n} training + {len(Y)} held-out samples, peak rss {peak_rss_mb()} MB")
    if n < 60:
        raise RuntimeError(f"only {n} sessions of data")
    # Samples are in session order, so the splits are contiguous slices (views, no copies); one-session purge at each boundary.
    cut = lambda d: int(np.searchsorted(di, d, side="left"))
    va, te = slice(0, cut(b)), slice(cut(b + 1), len(di))
    Xva, Yva = X[va], Y[va]
    rva = ranks(Yva)
    val_dates, test_dates = dates[a + 1:b], dates[b + 1:]
    now = dt.datetime.now(dt.timezone.utc)
    swing = None
    if "swing" in recipes:
        # Trained first, while memory is lowest (its small allocations then sit under the calendar recipe's peak);
        # it needs no per-row buffers, only its training moments and S. Still reported last.
        model, val_ic, thr, results = train_swing(dates, S, MS, a, b)
        version = "day-" + now.strftime("%Y%m%dT%H%M%SZ") + "-" + digest[:8] + "-swing"
        model.update(protocol=1, version=version, trained_at=now.isoformat(), features=RECIPES["swing"], threshold=thr,
                     threshold_quantile=SWING_Q, label="next_close",
                     label_definition="next session's last close / open of the bar after the scored bar - 1",
                     horizon_sessions=1, hold_sessions=SWING_HOLD, decision_minutes_after_open=list(SWING_DECISIONS),
                     positions=I.POSITIONS, weight=I.WEIGHT, cost_each_way=I.COST, universe=universe,
                     dataset_sha256=digest, dataset_range=[dates[0], dates[-1]], train_range=[dates[0], dates[a - 1]],
                     validation_range=[val_dates[0], val_dates[-1]], test_range=[test_dates[0], test_dates[-1]], validation_ic_for_lambda=val_ic,
                     role="challenger", recipe="swing", trainer="python/retrain.py", **results)
        swing = model
    models = {}
    for recipe in [r for r in recipes if r != "swing"]:
        features = RECIPES[recipe]
        moments, view = (M, S) if recipe == "base" else (MC, CalendarView(S))
        best = None
        for lam in [1, 10, 100, 1000]:
            m = fit(moments, lam)
            ic = rank_ic(score(m, Xva, cal_bits=CB[va]), rva)
            if best is None or ic > best[1]:
                best = (lam, ic, m)
        lam, val_ic, model = best
        log(f"{recipe}: fit ridge={lam}, peak rss {peak_rss_mb()} MB")
        vs = score(model, Xva, cal_bits=CB[va])
        # The policy threshold (95th pct) plus the 99.5th pct for the Patient shadow book (src/books.rs), from the
        # same validation scores: an extra key, so `threshold` and everything that reads it are unchanged.
        thr, thr_q995 = float(np.quantile(vs, .95)), float(np.quantile(vs, .995))
        del vs
        results = {}
        for name, ds, mask in [("validation", val_dates, va), ("test", test_dates, te)]:
            daily, trades, picks = I.simulate(ds, view, model, thr)
            rd, rt, _ = I.simulate(ds, view, model, thr, random_seed=7, counts=picks)
            results[name] = {"model": I.summarize(daily, trades), "random": I.summarize(rd, rt), "spy_intraday": I.summarize(I.spy_intraday(ds, S)),
                             "ic": rank_ic(score(model, X[mask], cal_bits=CB[mask]), ranks(Y[mask])), "samples": int(len(Y[mask]))}
        version = "day-" + now.strftime("%Y%m%dT%H%M%SZ") + "-" + digest[:8] + ("" if recipe == "base" else "-cal")
        model.update(protocol=1, version=version, trained_at=now.isoformat(), features=features, threshold=thr, threshold_q995=thr_q995, horizon_bars=I.HORIZON,
                     slot_minutes=I.SLOT, positions=I.POSITIONS, weight=I.WEIGHT, cost_each_way=I.COST, universe=universe,
                     dataset_sha256=digest, dataset_range=[dates[0], dates[-1]], train_range=[dates[0], dates[a - 1]],
                     validation_range=[val_dates[0], val_dates[-1]], test_range=[test_dates[0], test_dates[-1]], validation_ic_for_lambda=val_ic,
                     role="challenger", recipe=recipe, trainer="python/retrain.py", **results)
        models[recipe] = model
    if swing is not None:
        models["swing"] = swing
    return models


def digest_of(bars):
    h = hashlib.sha256()
    for s in sorted(bars):
        h.update(s.encode())
        for f in FIELDS:
            h.update(bars[s][f].tobytes())
    return h.hexdigest()


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--days", type=int, default=365)
    p.add_argument("--out", default=str(ROOT / "models/day-challenger.json"))
    p.add_argument("--out-cal", default=str(ROOT / "models/day-challenger-cal.json"))
    p.add_argument("--out-swing", default=str(ROOT / "models/day-challenger-swing.json"))
    p.add_argument("--recipes", default="base,calendar,swing", help="comma-separated: base, calendar, swing")
    p.add_argument("--cache", help="save fetched bars here (npz), or read them with --no-fetch")
    p.add_argument("--no-fetch", action="store_true")
    a = p.parse_args()
    recipes = [r.strip() for r in a.recipes.split(",") if r.strip()]
    if not recipes or any(r not in RECIPES for r in recipes):
        raise SystemExit(f"--recipes must be a subset of {','.join(RECIPES)}")
    outs = {"base": pathlib.Path(a.out), "calendar": pathlib.Path(a.out_cal), "swing": pathlib.Path(a.out_swing)}
    if any(outs[r].resolve().name == "day-active.json" for r in recipes) or len({o.resolve() for o in outs.values()}) < len(outs):
        raise SystemExit("refusing to write day-active.json (promotion is manual) or two recipes to one file")
    t0 = time.time()
    active_path = ROOT / "models/day-active.json"
    active = json.loads(active_path.read_text()) if active_path.exists() else {}
    symbols = active.get("universe") or I.UNIVERSE
    if a.no_fetch:
        bars, requests = load_cache(a.cache), 0
    else:
        bars, requests = fetch(symbols, a.days)
        if a.cache:
            save_cache(a.cache, bars)
    t_fetch = time.time() - t0
    log(f"bars ready: {len(bars)} symbols, peak rss {peak_rss_mb()} MB")
    n_symbols = len(bars)
    models = train(bars, digest_of(bars), recipes, release=True)  # empties `bars` once built
    for recipe, model in models.items():
        out = outs[recipe]
        model["champion"] = active.get("version")
        tmp = out.with_suffix(out.suffix + ".tmp")
        tmp.write_text(json.dumps(model, indent=2))
        tmp.replace(out)
        v, te = model["validation"], model["test"]
        print(json.dumps({"ok": True, "recipe": recipe, "challenger": model["version"], "champion": model["champion"], "out": str(out),
                          "dataset_range": model["dataset_range"], "symbols": n_symbols, "requests": requests,
                          "ridge": model["ridge"], "threshold": model["threshold"],
                          "test_bp_day": round(te["model"]["daily_mean_bp"], 2), "test_random_bp_day": round(te["random"]["daily_mean_bp"], 2),
                          "val_bp_day": round(v["model"]["daily_mean_bp"], 2), "val_random_bp_day": round(v["random"]["daily_mean_bp"], 2),
                          "fetch_s": round(t_fetch), "total_s": round(time.time() - t0), "peak_rss_mb": peak_rss_mb()}), flush=True)


if __name__ == "__main__":
    try:
        main()
    except SystemExit:
        raise
    except Exception as e:
        print(json.dumps({"ok": False, "error": f"{type(e).__name__}: {e}"}))
        sys.exit(1)
