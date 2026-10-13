"""Nightly challenger trainer for the stock day bot. Runs on the Fly machine after the close (spawned by the engine).

Fetches about a year of 5-minute IEX bars for the live universe, trains the live recipe from python/intraday.py
(ridge on the same 10 features, 60/20/20 chronological split, lambda picked on validation IC, threshold = 95th
percentile of validation scores) and writes models/day-challenger.json in the day-active.json format, atomically.
It never touches models/day-active.json: promotion is manual and user-confirmed (python/promotion.py).

Memory: numpy only (no pandas / exchange_calendars; sessions come from python/calendar_xnys.json). Bars live in flat
arrays (highs/lows/volume as float32), features are computed from arrays (bit-identical to intraday.features_for on
the same inputs), training rows are reduced to running moments, and only validation/test sessions are kept.
Measured on the Mac for 30 symbols x 1 year: peak RSS ~110-116 MB, ~160 s (almost all of it the data download).
Output keys match day-active.json plus "role": "challenger", "trainer" and "champion" (the active version).

Usage: .venv/bin/python python/retrain.py [--days 365] [--out models/day-challenger.json] [--cache file.npz] [--no-fetch]
Prints one summary line (JSON) on stdout; progress goes to stderr. Exit 0 on success, 1 on failure.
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


def build(bars):
    """The compact equivalent of intraday.build. Returns (dates, S, moments, X, Y, di, a, b): training sessions (< a)
    go into running moments; only validation/test sessions keep per-session arrays (S) and float32 feature rows (X)."""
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
    S, M, k_out = {}, Moments(len(I.FEATURES)), 0
    X, Y, DI = np.empty((cap, len(I.FEATURES)), np.float32), np.empty(cap), np.empty(cap, np.int32)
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
        if keep:
            S[x] = {"close": close_min, "syms": {}}
        for s, (m, F) in feats.items():
            d = sl(s, x)
            m = np.asarray(m, np.int32)
            at = At(m)
            if keep:
                S[x]["syms"][s] = {"m": m, "o": d["o"].copy(), "c": d["c"].copy(), "F": F.astype(np.float32), "at": at}
            rows, ys = [], []
            for k, mk in enumerate(m):
                e, ex = at.get(int(mk) + 5), at.get(int(mk) + 5 * (I.HORIZON + 1))
                if e is None or ex is None or not (15 <= mk + 5 <= close_min - 45):
                    continue
                rows.append(k); ys.append(d["o"][ex] / d["o"][e] - 1)
            if not rows:
                continue
            if keep:
                j = k_out + len(rows)
                X[k_out:j] = F[rows]; Y[k_out:j] = ys; DI[k_out:j] = di; k_out = j
            else:
                M.add(F[rows], np.array(ys))
        del feats
    return dates, S, M, X[:k_out], Y[:k_out], DI[:k_out], a, b


def score(model, X, chunk=8192):
    """intraday.score over float32 rows in chunks (einsum, no BLAS scratch)."""
    mean, std, coef = np.array(model["mean"]), np.array(model["std"]), np.array(model["coef"])
    out = np.empty(len(X))
    for i in range(0, len(X), chunk):
        z = (X[i:i + chunk].astype(np.float64) - mean) / std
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


def train(bars, digest):
    dates, S, M, X, Y, di, a, b = build(bars)
    n = len(dates)
    log(f"built {n} sessions, {M.n} training + {len(Y)} held-out samples, peak rss {peak_rss_mb()} MB")
    if n < 60:
        raise RuntimeError(f"only {n} sessions of data")
    # Samples are in session order, so the splits are contiguous slices (views, no copies); one-session purge at each boundary.
    cut = lambda d: int(np.searchsorted(di, d, side="left"))
    va, te = slice(0, cut(b)), slice(cut(b + 1), len(di))
    Xva, Yva = X[va], Y[va]
    rva = ranks(Yva)
    best = None
    for lam in [1, 10, 100, 1000]:
        m = fit(M, lam)
        ic = rank_ic(score(m, Xva), rva)
        if best is None or ic > best[1]:
            best = (lam, ic, m)
    lam, val_ic, model = best
    log(f"fit ridge={lam}, peak rss {peak_rss_mb()} MB")
    thr = float(np.quantile(score(model, Xva), .95))
    val_dates, test_dates = dates[a + 1:b], dates[b + 1:]
    results = {}
    for name, ds, mask in [("validation", val_dates, va), ("test", test_dates, te)]:
        daily, trades, picks = I.simulate(ds, S, model, thr)
        rd, rt, _ = I.simulate(ds, S, model, thr, random_seed=7, counts=picks)
        results[name] = {"model": I.summarize(daily, trades), "random": I.summarize(rd, rt), "spy_intraday": I.summarize(I.spy_intraday(ds, S)),
                         "ic": rank_ic(score(model, X[mask]), ranks(Y[mask])), "samples": int(len(Y[mask]))}
    now = dt.datetime.now(dt.timezone.utc)
    version = "day-" + now.strftime("%Y%m%dT%H%M%SZ") + "-" + digest[:8]
    model.update(protocol=1, version=version, trained_at=now.isoformat(), features=I.FEATURES, threshold=thr, horizon_bars=I.HORIZON,
                 slot_minutes=I.SLOT, positions=I.POSITIONS, weight=I.WEIGHT, cost_each_way=I.COST, universe=sorted(bars),
                 dataset_sha256=digest, dataset_range=[dates[0], dates[-1]], train_range=[dates[0], dates[a - 1]],
                 validation_range=[val_dates[0], val_dates[-1]], test_range=[test_dates[0], test_dates[-1]], validation_ic_for_lambda=val_ic,
                 role="challenger", trainer="python/retrain.py", **results)
    return model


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
    p.add_argument("--cache", help="save fetched bars here (npz), or read them with --no-fetch")
    p.add_argument("--no-fetch", action="store_true")
    a = p.parse_args()
    out = pathlib.Path(a.out)
    if out.resolve().name == "day-active.json":
        raise SystemExit("refusing to write day-active.json; promotion is manual")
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
    model = train(bars, digest_of(bars))
    model["champion"] = active.get("version")
    tmp = out.with_suffix(out.suffix + ".tmp")
    tmp.write_text(json.dumps(model, indent=2))
    tmp.replace(out)
    v, te = model["validation"], model["test"]
    print(json.dumps({"ok": True, "challenger": model["version"], "champion": model["champion"], "out": str(out),
                      "dataset_range": model["dataset_range"], "symbols": len(bars), "requests": requests,
                      "ridge": model["ridge"], "threshold": model["threshold"],
                      "test_bp_day": round(te["model"]["daily_mean_bp"], 2), "test_random_bp_day": round(te["random"]["daily_mean_bp"], 2),
                      "val_bp_day": round(v["model"]["daily_mean_bp"], 2), "val_random_bp_day": round(v["random"]["daily_mean_bp"], 2),
                      "fetch_s": round(t_fetch), "total_s": round(time.time() - t0), "peak_rss_mb": peak_rss_mb()}))


if __name__ == "__main__":
    try:
        main()
    except SystemExit:
        raise
    except Exception as e:
        print(json.dumps({"ok": False, "error": f"{type(e).__name__}: {e}"}))
        sys.exit(1)
