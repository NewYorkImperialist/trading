"""Intraday (5-minute) model for the day-trading bot. Version 1 JSON stdin/stdout protocol, like lab.py."""
import argparse, datetime as dt, hashlib, json, os, pathlib, shutil, sys, time, urllib.parse, urllib.request, urllib.error
from zoneinfo import ZoneInfo
import numpy as np

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import lab  # loads local .env into os.environ; provides the HTTPS opener

ROOT = lab.ROOT
DATA = ROOT / "data/intraday.json"
ET = ZoneInfo("America/New_York")
UNIVERSE = ["SPY", "QQQ", "IWM", "DIA", "XLK", "XLF", "XLE", "XLV", "XLY", "XLP", "XLI", "XLU", "XLB", "XLRE", "XLC",
            "AAPL", "MSFT", "NVDA", "AMZN", "META", "GOOGL", "TSLA", "AMD", "AVGO", "JPM", "NFLX", "COST", "LLY", "UNH", "XOM"]
FEATURES = ["ret_5m", "ret_15m", "ret_30m", "dist_vwap", "range_pos", "vol_ratio", "gap", "minutes_since_open", "spy_ret_30m", "rel_ret_30m"]
# Optional calendar features (python/research_features.py "calendar" family), appended after FEATURES when a model's
# "features" list includes them: Monday, Friday, bar starts in the first hour, bar starts in the last hour.
CALENDAR = ["dow_mon", "dow_fri", "tod_open", "tod_close"]
HORIZON = 6          # bars held: entry open of t+1 to open of t+7
COST = 0.0005        # 5 bp each way
SLOT = 15            # minutes between decisions
POSITIONS, WEIGHT = 5, 0.10


def parse_t(s):
    return dt.datetime.fromisoformat(s.replace("Z", "+00:00"))


def et_minute(t):
    """Minutes since 09:30 ET for a UTC datetime."""
    e = t.astimezone(ET)
    return e.hour * 60 + e.minute - 570


def by_session(bars):
    """Group ascending bars by ET date."""
    out = {}
    for b in bars:
        out.setdefault(parse_t(b["t"]).astimezone(ET).date().isoformat(), []).append(b)
    return out


# Features: one code path for training and inference
def base_features(today, prev):
    """Per-bar features for one symbol-session, excluding the SPY-relative ones. Rows align with `today`."""
    o, h, l, c, v = (np.array([b[k] for b in today], float) for k in "ohlcv")
    pc = np.array([b["c"] for b in prev], float) if prev else np.zeros(0)
    pv = np.array([b["v"] for b in prev], float) if prev else np.zeros(0)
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
    mins = np.array([(et_minute(parse_t(b["t"])) + 5) / 390 for b in today])
    minutes = np.array([et_minute(parse_t(b["t"])) for b in today], int)
    F = np.column_stack([ret(1), ret(3), ret(6), c / vwap - 1, pos, vr, np.full(n, gap), mins])
    return minutes, F


def add_market(minutes, F, spy_minutes, spy_r30):
    """Append spy_ret_30m (latest SPY value at or before each bar) and rel_ret_30m."""
    if spy_minutes is None or not len(spy_minutes):
        s = np.zeros(len(minutes))
    else:
        j = np.searchsorted(spy_minutes, minutes, side="right") - 1
        s = np.where(j >= 0, spy_r30[np.maximum(j, 0)], 0.0)
    return np.column_stack([F, s, F[:, 2] - s])


def features_for(sessions_today, sessions_prev):
    """{sym: bars today}, {sym: bars previous session} -> {sym: (minutes, F)} with all 10 features."""
    base = {s: base_features(b, sessions_prev.get(s)) for s, b in sessions_today.items() if b}
    spy = base.get("SPY")
    sm, sr = (spy[0], spy[1][:, 2]) if spy else (None, None)
    return {s: (m, add_market(m, F, sm, sr)) for s, (m, F) in base.items()}


def calendar_features(minutes, session_date):
    """Calendar columns for bars starting `minutes` after 09:30 ET in the session on `session_date` (ISO date)."""
    dow = dt.date.fromisoformat(session_date).weekday()
    m = np.asarray(minutes)
    n = len(m)
    return np.column_stack([np.full(n, dow == 0), np.full(n, dow == 4), m < 60, m >= 330]).astype(float)


def model_features(model):
    """FEATURES, or FEATURES + CALENDAR, per the model's "features" list (anything else is an error)."""
    names = model.get("features", FEATURES)
    if names not in (FEATURES, FEATURES + CALENDAR):
        raise ValueError(f"Unsupported model features: {names}")
    return names


def score(model, F):
    z = (F - np.array(model["mean"])) / np.array(model["std"])
    return model["coef"][0] + z @ np.array(model["coef"][1:])


def regular_minute(t):
    e = t.astimezone(ET)
    return 570 <= e.hour * 60 + e.minute < 960


# Protocol
def protocol(req):
    if req.get("protocol") != 1:
        raise ValueError("Unsupported protocol")
    if req["action"] == "protocol":
        return {"protocol": 1}
    if req["action"] == "infer":
        model = json.loads((ROOT / "models/day-active.json").read_text())
        return infer(model, req)
    raise ValueError("Unknown action")


def infer(model, req):
    """Scores the last completed bar of each symbol (the protocol's "infer" action, for any model file)."""
    names = model_features(model)
    now = parse_t(req["now"])
    today = now.astimezone(ET).date().isoformat()
    cur, prev = {}, {}
    for s, bars in req["bars"].items():
        # Completed regular-session bars only (09:30-16:00 ET), matching what training saw.
        done = [b for b in bars if parse_t(b["t"]) + dt.timedelta(minutes=5) <= now and regular_minute(parse_t(b["t"]))]
        sess = by_session(done)
        if len(sess.get(today, [])) < 3:
            continue
        cur[s] = sess[today]
        before = [d for d in sess if d < today]
        if before:
            prev[s] = sess[max(before)]
    feats = features_for(cur, prev)
    out = {}
    for s, (m, F) in feats.items():
        x = F[-1:]
        if len(names) > len(FEATURES):
            x = np.column_stack([x, calendar_features(m[-1:], today)])
        sc = float(score(model, x)[0])
        if np.isfinite(sc):
            out[s] = {"score": sc, "features": dict(zip(names, map(float, x[0]))), "bar_minute": int(m[-1])}
    return {"protocol": 1, "model_version": model["version"], "threshold": model["threshold"], "signals": out}


# Data download
def calendar_sessions(start, end):
    import exchange_calendars as xc
    cal = xc.get_calendar("XNYS")
    out = {}
    for s in cal.sessions_in_range(start, end):
        op, cl = cal.session_open(s), cal.session_close(s)
        out[str(s.date())] = (op.to_pydatetime(), cl.to_pydatetime())
    return out


def fetch(days, out=None):
    headers = {"APCA-API-KEY-ID": os.environ["APCA_API_KEY_ID"], "APCA-API-SECRET-KEY": os.environ["APCA_API_SECRET_KEY"]}
    end = dt.datetime.now(dt.timezone.utc)
    start = end - dt.timedelta(days=days)
    sessions = calendar_sessions(start.date().isoformat(), end.date().isoformat())
    bars = {s: [] for s in UNIVERSE}
    requests = 0
    for g in range(0, len(UNIVERSE), 5):
        group, token = UNIVERSE[g:g + 5], None
        while True:
            q = dict(symbols=",".join(group), timeframe="5Min", start=start.strftime("%Y-%m-%dT%H:%M:%SZ"),
                     end=end.strftime("%Y-%m-%dT%H:%M:%SZ"), feed="iex", adjustment="split", limit=10000, sort="asc")
            if token:
                q["page_token"] = token
            req = urllib.request.Request("https://data.alpaca.markets/v2/stocks/bars?" + urllib.parse.urlencode(q), headers=headers)
            for attempt in range(6):
                try:
                    with lab.HTTPS_OPENER.open(req, timeout=60) as r:
                        page = json.load(r)
                    break
                except urllib.error.HTTPError as e:
                    if e.code == 429 or e.code >= 500:
                        time.sleep(2 ** attempt)
                        continue
                    raise
            else:
                raise RuntimeError("Data API retries exhausted")
            requests += 1
            for s, v in (page.get("bars") or {}).items():
                for b in v:
                    t = parse_t(b["t"])
                    se = sessions.get(t.astimezone(ET).date().isoformat())
                    if se and se[0] <= t < se[1]:
                        bars[s].append({k: b[k] for k in ("t", "o", "h", "l", "c", "v")})
            token = page.get("next_page_token")
            if not token:
                break
            time.sleep(0.25)
        print(f"fetched {','.join(group)} ({requests} requests so far)", file=sys.stderr)
    empty = [s for s, v in bars.items() if not v]
    for s in empty:
        del bars[s]
    obj = {"feed": "iex", "timeframe": "5Min", "adjustment": "split", "retrieved_at": end.isoformat(), "dropped": empty, "bars": bars}
    dest = pathlib.Path(out) if out else DATA
    tmp = dest.with_suffix(dest.suffix + ".tmp")
    tmp.write_text(json.dumps(obj))
    tmp.replace(dest)
    print(json.dumps({"saved": str(dest), "symbols": len(bars), "dropped": empty, "bars": sum(map(len, bars.values())), "requests": requests}))


# Training
def build(obj):
    """Per session/symbol arrays plus labelled samples."""
    raw = {s: by_session(v) for s, v in obj["bars"].items()}
    dates = sorted(set().union(*[set(r) for r in raw.values()]))
    sessions = calendar_sessions(dates[0], dates[-1])
    dates = [d for d in dates if d in sessions]
    S, X, Y, meta = {}, [], [], []
    for di, d in enumerate(dates):
        prev_d = dates[di - 1] if di else None
        today = {s: r[d] for s, r in raw.items() if d in r}
        prev = {s: raw[s][prev_d] for s in today if prev_d and prev_d in raw[s]}
        feats = features_for(today, prev)
        close_min = et_minute(sessions[d][1])
        S[d] = {"close": close_min, "syms": {}}
        for s, (m, F) in feats.items():
            bars = today[s]
            opens = np.array([b["o"] for b in bars], float)
            closes = np.array([b["c"] for b in bars], float)
            at = {int(x): i for i, x in enumerate(m)}
            S[d]["syms"][s] = {"m": m, "o": opens, "c": closes, "F": F, "at": at}
            for k, mk in enumerate(m):
                entry, exit_ = at.get(int(mk) + 5), at.get(int(mk) + 5 * (HORIZON + 1))
                if entry is None or exit_ is None or not (15 <= mk + 5 <= close_min - 45):
                    continue
                X.append(F[k]); Y.append(opens[exit_] / opens[entry] - 1); meta.append((di, s, int(mk)))
    return dates, S, np.array(X), np.array(Y), meta


def fit(X, y, lam):
    mean, std = X.mean(0), X.std(0)
    std[std < 1e-12] = 1
    z = np.column_stack([np.ones(len(X)), (X - mean) / std])
    pen = np.eye(z.shape[1]) * lam
    pen[0, 0] = 0
    coef = np.linalg.solve(z.T @ z + pen, z.T @ y)
    return {"mean": mean.tolist(), "std": std.tolist(), "coef": coef.tolist(), "ridge": lam}


def rank_ic(a, b):
    ra, rb = np.argsort(np.argsort(a)), np.argsort(np.argsort(b))
    return float(np.corrcoef(ra, rb)[0, 1]) if len(a) > 2 else float("nan")


def simulate(dates, S, model, thr, random_seed=None, counts=None):
    """Top-5 above threshold every 15 min, 10% each, flatten 10 min before close, 5 bp each way."""
    rng = np.random.default_rng(random_seed) if random_seed is not None else None
    eq, daily, trades, picks_log = 100000.0, [], [], []
    ci = 0
    for d in dates:
        day = S[d]
        close_min = day["close"]
        notional = eq * WEIGHT
        held, pnl = {}, 0.0
        sc = {s: score(model, v["F"]) for s, v in day["syms"].items()} if rng is None else None

        def price_at(s, minute):
            v = day["syms"][s]
            i = v["at"].get(minute)
            if i is not None:
                return v["o"][i]
            j = np.searchsorted(v["m"], minute) - 1
            return v["c"][j] if j >= 0 else None

        for T in range(15, close_min - 30 + 1, SLOT):
            avail = {}
            for s, v in day["syms"].items():
                k, e = v["at"].get(T - 5), v["at"].get(T)
                if k is not None and e is not None:
                    avail[s] = sc[s][k] if sc is not None else 0.0
            if rng is None:
                chosen = [s for s, x in sorted(avail.items(), key=lambda kv: -kv[1]) if x > thr][:POSITIONS]
                picks_log.append(len(chosen))
            else:
                want = counts[ci] if ci < len(counts) else 0
                ci += 1
                chosen = list(rng.choice(sorted(avail), size=min(want, len(avail)), replace=False)) if want and avail else []
            for s in list(held):
                if s not in chosen:
                    px = price_at(s, T)
                    r = px / held[s] - 1
                    pnl += notional * r - notional * (1 + r) * COST
                    trades.append(r)
                    del held[s]
            for s in chosen:
                if s not in held:
                    held[s] = day["syms"][s]["o"][day["syms"][s]["at"][T]]
                    pnl -= notional * COST
        for s, entry in held.items():
            px = price_at(s, close_min - 10)
            r = px / entry - 1
            pnl += notional * r - notional * (1 + r) * COST
            trades.append(r)
        daily.append(pnl / eq)
        eq += pnl
    return np.array(daily), np.array(trades), picks_log


def summarize(daily, trades=None):
    if not len(daily):
        return {}
    curve = np.cumprod(1 + daily)
    dd = float((curve / np.maximum.accumulate(curve) - 1).min())
    sd = daily.std()
    out = {"sessions": int(len(daily)), "total_return_pct": float((curve[-1] - 1) * 100), "daily_mean_bp": float(daily.mean() * 1e4),
           "sharpe": float(daily.mean() / sd * np.sqrt(252)) if sd > 0 else 0.0, "max_drawdown_pct": dd * 100}
    if trades is not None:
        out.update(trades_per_day=float(len(trades) / len(daily)), hit_rate=float((trades > 0).mean()) if len(trades) else 0.0)
    return out


def spy_intraday(dates, S):
    r = []
    for d in dates:
        v = S[d]["syms"].get("SPY")
        r.append(v["c"][-1] / v["o"][0] - 1 if v is not None else 0.0)
    return np.array(r)


def train():
    obj = json.loads(DATA.read_text())
    digest = hashlib.sha256(DATA.read_bytes()).hexdigest()
    dates, S, X, Y, meta = build(obj)
    di = np.array([m[0] for m in meta])
    n = len(dates)
    a, b = int(n * .6), int(n * .8)
    tr, va, te = di < a, (di > a) & (di < b), di > b  # one-session purge at each boundary
    best = None
    for lam in [1, 10, 100, 1000]:
        m = fit(X[tr], Y[tr], lam)
        ic = rank_ic(score(m, X[va]), Y[va])
        if best is None or ic > best[1]:
            best = (lam, ic, m)
    lam, val_ic, model = best
    val_scores = score(model, X[va])
    thr = float(np.quantile(val_scores, .95))
    val_dates, test_dates = dates[a + 1:b], dates[b + 1:]
    results = {}
    for name, ds, mask in [("validation", val_dates, va), ("test", test_dates, te)]:
        daily, trades, picks = simulate(ds, S, model, thr)
        rd, rt, _ = simulate(ds, S, model, thr, random_seed=7, counts=picks)
        results[name] = {"model": summarize(daily, trades), "random": summarize(rd, rt), "spy_intraday": summarize(spy_intraday(ds, S)),
                         "ic": rank_ic(score(model, X[mask]), Y[mask]), "samples": int(mask.sum())}
    now = dt.datetime.now(dt.timezone.utc)
    version = "day-" + now.strftime("%Y%m%dT%H%M%SZ") + "-" + digest[:8]
    model.update(protocol=1, version=version, trained_at=now.isoformat(), features=FEATURES, threshold=thr, horizon_bars=HORIZON,
                 slot_minutes=SLOT, positions=POSITIONS, weight=WEIGHT, cost_each_way=COST, universe=sorted(obj["bars"]),
                 dataset_sha256=digest, dataset_range=[dates[0], dates[-1]], train_range=[dates[0], dates[a - 1]],
                 validation_range=[val_dates[0], val_dates[-1]], test_range=[test_dates[0], test_dates[-1]], validation_ic_for_lambda=val_ic, **results)
    out = ROOT / "models" / f"{version}.json"
    out.write_text(json.dumps(model, indent=2))
    print(json.dumps({"candidate": str(out), "ridge": lam, "threshold": thr, "validation": results["validation"], "test": results["test"]}, indent=2))


def selfcheck():
    """Infer on the last two sessions in data/intraday.json via the stdin protocol."""
    import subprocess
    obj = json.loads(DATA.read_text())
    last = {s: by_session(v) for s, v in obj["bars"].items()}
    dates = sorted(set().union(*[set(r) for r in last.values()]))[-2:]
    bars = {s: [b for d in dates for b in r.get(d, [])] for s, r in last.items()}
    end = max(parse_t(b["t"]) for v in bars.values() for b in v) + dt.timedelta(minutes=5)
    req = {"protocol": 1, "action": "infer", "now": end.isoformat(), "bars": bars}
    t0 = time.time()
    p = subprocess.run([sys.executable, __file__], input=json.dumps(req), capture_output=True, text=True, timeout=30)
    out = json.loads(p.stdout)
    ok = sum(np.isfinite(v["score"]) for v in out["signals"].values())
    print(json.dumps({"symbols_scored": int(ok), "seconds": round(time.time() - t0, 2), "pass": bool(ok >= 25),
                      "top": sorted(((v["score"], s) for s, v in out["signals"].items()), reverse=True)[:5]}))
    if ok < 25:
        sys.exit(1)


if __name__ == "__main__":
    # The Rust service runs `intraday.py protocol` with the JSON request on stdin, like lab.py.
    if len(sys.argv) == 1 or sys.argv[1:] == ["protocol"]:
        try:
            print(json.dumps(protocol(json.load(sys.stdin))))
        except Exception as e:
            print(json.dumps({"protocol": 1, "error": str(e)}))
            sys.exit(2)
        sys.exit(0)
    p = argparse.ArgumentParser()
    p.add_argument("command", choices=["fetch", "train", "activate", "selfcheck"])
    p.add_argument("--days", type=int, default=365)
    p.add_argument("--model")
    p.add_argument("--out")
    a = p.parse_args()
    if a.command == "fetch":
        fetch(a.days, a.out)
    elif a.command == "train":
        train()
    elif a.command == "activate":
        m = json.loads(pathlib.Path(a.model).read_text())
        assert m["protocol"] == 1 and "test" in m and m["version"].startswith("day-")
        shutil.copyfile(a.model, ROOT / "models/day-active.json")
        print("Activated", m["version"])
    else:
        selfcheck()
