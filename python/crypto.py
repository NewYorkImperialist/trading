"""Crypto bot signals. Version 1 JSON stdin/stdout protocol, like intraday.py.

`python python/crypto.py protocol` (or no args) reads one JSON request from stdin:
  {"protocol":1,"action":"protocol"} -> {"protocol":1}
  {"protocol":1,"action":"infer","now":ISO,"timeframe":"5Min"|"15Min","universe":[optional pair order],"bars":{PAIR:[bars t,o,h,l,c,v ascending]}}
    -> {"protocol":1,"model_version","threshold","signals":{PAIR:{"score","features"}}}
Score convention for the engine: score > threshold => hold long now; |score| <= threshold/2 => exit.
Strategy and parameters come from models/crypto-active.json (see research_crypto.py for how they were chosen).

CLI: `python python/crypto.py selfcheck` runs inference on the latest bars in data/crypto_5m.json.
"""
import datetime as dt, json, math, pathlib, sys

import numpy as np

ROOT = pathlib.Path(__file__).resolve().parents[1]
MODEL = ROOT / "models/crypto-active.json"
STEP = 15 * 60       # decisions on a 15-minute grid
THRESHOLD = 0.5      # held => 1.0, keep-only (hysteresis band) => 0.4, flat => 0.0


def parse_t(s):
    return dt.datetime.fromisoformat(s.replace("Z", "+00:00"))


def grid(bars_by_pair, now, bar_secs=300):
    """15-minute closes/highs on a common UTC grid, completed bars only, forward-filled. Input bars may be 5- or
    15-minute; a bar counts once it has completed (start + bar_secs <= now)."""
    end = int(now.timestamp()) // STEP * STEP          # start of the current (incomplete) 15-min bar
    pairs, cols = [], []
    t_min = None
    for p, bars in bars_by_pair.items():
        rows = [(int(parse_t(b["t"]).timestamp()), b) for b in bars]
        rows = [(ts, b) for ts, b in rows if ts + bar_secs <= now.timestamp() and ts < end]
        if not rows:
            continue
        pairs.append(p); cols.append(rows)
        t_min = rows[0][0] // STEP * STEP if t_min is None else min(t_min, rows[0][0] // STEP * STEP)
    if not pairs:
        return [], np.zeros(0), np.zeros((0, 0)), np.zeros((0, 0))
    T = np.arange(t_min, end, STEP)
    C = np.full((len(T), len(pairs)), np.nan); H = np.full_like(C, np.nan)
    for j, rows in enumerate(cols):
        for ts, b in rows:
            i = (ts // STEP * STEP - t_min) // STEP
            C[i, j] = b["c"]
            H[i, j] = b["h"] if np.isnan(H[i, j]) else max(H[i, j], b["h"])
    for j in range(len(pairs)):
        last = np.nan
        for i in range(len(T)):
            if np.isnan(C[i, j]):
                C[i, j] = last
            else:
                last = C[i, j]
            if np.isnan(H[i, j]):
                H[i, j] = C[i, j]
    return pairs, T, C, H


def ema(x, span):
    a = 2 / (span + 1)
    out, cur = np.empty_like(x), np.nan
    for i, v in enumerate(x):
        cur = v if math.isnan(cur) else (cur if math.isnan(v) else a * v + (1 - a) * cur)
        out[i] = cur
    return out


def signals(cfg, pairs, T, C, H):
    per_h = 3600 // STEP
    s = cfg["strategy"]
    out = {}
    if s in ("xs_mom", "xs_rev"):
        # Rank by past N-hour return at the most recent rebalance boundary; top-k hold, rank k is keep-only.
        N, k, Hh = cfg["N_h"] * per_h, cfg["k"], cfg["H_h"] * per_h
        idx = [i for i in range(len(T)) if (T[i] // STEP) % Hh == 0]
        if not idx or idx[-1] < N:
            return {p: {"score": 0.0, "features": {"reason": "warming up"}} for p in pairs}
        i = idx[-1]
        r = np.log(C[i]) - np.log(C[i - N])
        r = r if s == "xs_mom" else -r
        order = [j for j in np.argsort(-np.where(np.isfinite(r), r, -np.inf)) if np.isfinite(r[j])]
        rank = {j: q for q, j in enumerate(order)}
        for j, p in enumerate(pairs):
            q = rank.get(j)
            score = 1.0 if q is not None and q < k else 0.4 if q is not None and q < k + 1 else 0.0
            out[p] = {"score": score, "features": {"rank": q, f"ret_{cfg['N_h']}h": float(r[j]) if np.isfinite(r[j]) else None,
                                                   "rebalanced_at": dt.datetime.fromtimestamp(int(T[i]), dt.timezone.utc).isoformat()}}
        return out
    if s == "ts_trend":
        M, Hh = cfg["ema_h"] * per_h, cfg["H_h"] * per_h
        idx = [i for i in range(len(T)) if (T[i] // STEP) % Hh == 0]
        i = idx[-1] if idx else len(T) - 1
        btc = pairs.index("BTC/USD") if "BTC/USD" in pairs else None
        E = {j: ema(C[:, j], M) for j in range(len(pairs))}
        for j, p in enumerate(pairs):
            ok = i >= per_h and C[i, j] > E[j][i] and C[i, j] > C[i - per_h, j]
            if cfg.get("btc_regime") and btc is not None:
                ok = ok and C[i, btc] > E[btc][i]
            out[p] = {"score": 1.0 if ok else 0.0, "features": {"close": float(C[i, j]), "ema": float(E[j][i])}}
        return out
    if s == "breakout":
        # Replay: enter when close breaks the prior N-hour high, exit on a trailing stop; at most 3 slots.
        N, trail = cfg["N_h"] * per_h, cfg["trail"]
        inpos = np.zeros(len(pairs), bool); peak = np.zeros(len(pairs)); order = []
        for i in range(N, len(T)):
            hi = np.nanmax(H[i - N:i], axis=0)
            for j in range(len(pairs)):
                if inpos[j]:
                    peak[j] = max(peak[j], C[i, j])
                    if C[i, j] < peak[j] * (1 - trail):
                        inpos[j] = False; order.remove(j)
                elif np.isfinite(hi[j]) and C[i, j] > hi[j] and len(order) < 3:
                    inpos[j] = True; peak[j] = C[i, j]; order.append(j)
        for j, p in enumerate(pairs):
            out[p] = {"score": 1.0 if inpos[j] else 0.0,
                      "features": {"in_trade": bool(inpos[j]), "peak": float(peak[j]) if inpos[j] else None,
                                   "stop": float(peak[j] * (1 - trail)) if inpos[j] else None}}
        return out
    raise ValueError(f"Unknown strategy {s}")


def protocol(req):
    if req.get("protocol") != 1:
        raise ValueError("Unsupported protocol")
    if req["action"] == "protocol":
        return {"protocol": 1}
    if req["action"] == "infer":
        cfg = json.loads(MODEL.read_text())
        now = parse_t(req["now"])
        bar_secs = {"5Min": 300, "15Min": 900}[req.get("timeframe", "5Min")]
        bars = req["bars"]
        if req.get("universe"):  # explicit pair order: "first come" ties within a bar follow it (engine order)
            bars = {p: bars[p] for p in req["universe"] if p in bars}
        pairs, T, C, H = grid(bars, now, bar_secs)
        sig = signals(cfg, pairs, T, C, H) if pairs else {}
        # Never emit NaN (invalid JSON for the engine)
        for v in sig.values():
            v["features"] = {k: (None if isinstance(x, float) and not math.isfinite(x) else x) for k, x in v["features"].items()}
        return {"protocol": 1, "model_version": cfg["version"], "threshold": THRESHOLD, "signals": sig}
    raise ValueError("Unknown action")


def selfcheck():
    import time
    data = json.loads((ROOT / "data/crypto_5m.json").read_text())["bars"]
    last = max(parse_t(v[-1]["t"]) for v in data.values() if v)
    now = last + dt.timedelta(minutes=5)
    need = 21 * 24 * 12  # 21 days: the 7-day breakout lookback plus 14 days of replay to rebuild open trades
    req = {"protocol": 1, "action": "infer", "now": now.isoformat(), "bars": {p: v[-need:] for p, v in data.items()}}
    t0 = time.time()
    out = protocol(json.loads(json.dumps(req)))
    held = [p for p, v in out["signals"].items() if v["score"] > out["threshold"]]
    json.dumps(out, allow_nan=False)
    print(f"selfcheck ok: {len(out['signals'])} pairs scored in {time.time()-t0:.2f}s, model {out['model_version']}, hold now: {held}")


if __name__ == "__main__":
    if len(sys.argv) == 1 or sys.argv[1:] == ["protocol"]:
        try:
            print(json.dumps(protocol(json.load(sys.stdin)), allow_nan=False))
        except Exception as e:
            print(json.dumps({"protocol": 1, "error": str(e)}))
            sys.exit(2)
        sys.exit(0)
    if sys.argv[1:] == ["selfcheck"]:
        selfcheck()
    else:
        print(__doc__)
