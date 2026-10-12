"""Opening-range breakout: shared rule engine for research and the live day-mode protocol.

Live use (same stdin protocol as intraday.py): `python python/breakout.py protocol` with
{"protocol":1,"action":"infer","now":ISO,"bars":{SYM:[5-min bars incl. extended hours]}}.
Score convention for the Rust engine: score > threshold => hold long now; score < -threshold => hold short now;
|score| <= threshold/2 => be flat. The score is a deterministic replay of today's completed bars, so a stopped-out
or finished trade scores 0 and the one-entry-per-day rule holds across slots.
"""
import datetime as dt
import json
import pathlib
import sys
from zoneinfo import ZoneInfo

import numpy as np

ROOT = pathlib.Path(__file__).resolve().parents[1]
ET = ZoneInfo("America/New_York")
NB = 78            # 5-minute bars 09:30..15:55
EXIT = 76          # 15:50 bar: time exit at its open
LAST_TRIGGER = 69  # trigger bar must start by 15:15
LAST_ENTRY = 70    # pending entries expire after the 15:20 bar
THRESHOLD = 0.5    # live score scale: ±1 (plus a small strength term) when in a trade


def session_array(bars):
    """Regular-session 5-minute bars -> (NB x 5) array of o,h,l,c,v; gaps filled flat at the previous close."""
    a = np.full((NB, 5), np.nan)
    for b in bars:
        t = dt.datetime.fromisoformat(b["t"].replace("Z", "+00:00")).astimezone(ET)
        k = (t.hour * 60 + t.minute - 570) // 5
        if 0 <= k < NB:
            a[k] = (b["o"], b["h"], b["l"], b["c"], b["v"])
    return a


def fill_gaps(a, n):
    for k in range(1, n):
        if np.isnan(a[k, 3]) and not np.isnan(a[k - 1, 3]):
            a[k, :4] = a[k - 1, 3]
            a[k, 4] = 0
    return a


def or_stats(a, L):
    """Opening range high, low, width (fraction of mid) and volume over the first L bars."""
    hi, lo = np.nanmax(a[:L, 1]), np.nanmin(a[:L, 2])
    mid = (hi + lo) / 2
    return hi, lo, (hi - lo) / mid if mid > 0 else 0.0, float(np.nansum(a[:L, 4]))


def passes_filters(p, width, orv, prev, spy, k, side):
    f = p["filter"]
    if "rvol" in f and not (prev and prev["orv"] > 0 and orv / prev["orv"] > 1.2):
        return False
    if "wid" in f and not (prev and prev["w"] > 0 and 0.3 * prev["w"] <= width <= 2 * prev["w"]):
        return False
    if "spy" in f:
        if spy is None or np.isnan(spy[k, 3]) or np.isnan(spy[0, 0]):
            return False
        if side * (spy[k, 3] / spy[0, 0] - 1) <= 0:
            return False
    return True


def replay(a, n, prev, spy, p):
    """Apply the rules to the first n completed bars of one symbol-session.
    Returns dict(state=wait|pending|in|done|none, side, entry_k, entry_px, exit_k, exit_px, risk, cost_in)."""
    L = p["or"]
    out = {"state": "none"}
    if n <= L or np.isnan(a[:L, 3]).any():
        return out
    hi, lo, width, orv = or_stats(a, L)
    if not hi > lo:
        return out
    sides = (1, -1) if p["sides"] == "both" else (1,)
    st = {"state": "wait"}
    stop = target = None
    for k in range(L, min(n, NB)):
        o, h, l, c = a[k, :4]
        if np.isnan(c):
            continue
        s = st["state"]
        if s == "in" and k == EXIT:
            st.update(state="done", exit_k=k, exit_px=o, why="time")
            break
        if s == "wait":
            if k > LAST_TRIGGER:
                st["state"] = "done"
                break
            side = 1 if c > hi else -1 if c < lo else 0
            if side and side in sides and passes_filters(p, width, orv, prev, spy, k, side):
                st.update(state="pending", side=side, trig_k=k)
            elif side:
                st["state"] = "done"   # one decision per day: a filtered-out break ends the day
                break
            continue
        if s == "pending":
            side = st["side"]
            if k > LAST_ENTRY:
                st["state"] = "done"
                break
            if p["entry"] == "market":
                px, filled = o, True
            else:
                lim = hi if side == 1 else lo
                filled = (l <= lim - 0.01) if side == 1 else (h >= lim + 0.01)
                px = min(o, lim) if side == 1 else max(o, lim)
            if not filled:
                continue
            stop = (hi + lo) / 2 if p["stop"] == "mid" else (lo if side == 1 else hi)
            risk = abs(px - stop)
            if risk <= 0 or (side == 1 and px <= stop) or (side == -1 and px >= stop):
                st["state"] = "done"
                break
            target = px + side * p["target"] * risk if p["exit"] == "target" else None
            st.update(state="in", entry_k=k, entry_px=px, risk=risk / px, best=px, R=risk)
            s = "in"
        if s == "in":
            side, px = st["side"], st["entry_px"]
            if (side == 1 and l <= stop) or (side == -1 and h >= stop):
                fill = min(o, stop) if side == 1 else max(o, stop)
                st.update(state="done", exit_k=k, exit_px=fill, why="stop")
                break
            if target is not None and ((side == 1 and h >= target) or (side == -1 and l <= target)):
                st.update(state="done", exit_k=k, exit_px=target, why="target")
                break
            if p["exit"] == "trail":
                st["best"] = max(st["best"], h) if side == 1 else min(st["best"], l)
                if side * (st["best"] - px) >= st["R"]:
                    stop = max(stop, st["best"] - st["R"]) if side == 1 else min(stop, st["best"] + st["R"])
    st["cost_in"] = 0.0001 if p["entry"] == "limit" else 0.0005
    return st


def live_score(st, last_close):
    if st.get("state") != "in":
        return 0.0
    side, px = st["side"], st["entry_px"]
    strength = float(np.clip(side * (last_close / px - 1) * 100, -0.4, 0.4))   # +/-0.4 at most: never crosses thr/2
    return side * (1.0 + strength)


# Live protocol
def protocol(req):
    if req.get("protocol") != 1:
        raise ValueError("Unsupported protocol")
    if req["action"] == "protocol":
        return {"protocol": 1}
    if req["action"] != "infer":
        raise ValueError("Unknown action")
    model = json.loads((ROOT / "models/breakout-active.json").read_text())
    p = model["params"]
    now = dt.datetime.fromisoformat(req["now"].replace("Z", "+00:00"))
    today = now.astimezone(ET).date().isoformat()
    def sessions(bars):
        out = {}
        for b in bars:
            t = dt.datetime.fromisoformat(b["t"].replace("Z", "+00:00"))
            if t + dt.timedelta(minutes=5) > now:
                continue
            e = t.astimezone(ET)
            if 570 <= e.hour * 60 + e.minute < 960:
                out.setdefault(e.date().isoformat(), []).append(b)
        return out
    per = {s: sessions(b) for s, b in req["bars"].items()}
    spy_today = per.get("SPY", {}).get(today)
    spy = fill_gaps(session_array(spy_today), NB) if spy_today else None
    signals = {}
    for s, days in per.items():
        bars = days.get(today)
        if not bars:
            continue
        a = session_array(bars)
        n = int(max(np.nonzero(~np.isnan(a[:, 3]))[0])) + 1 if (~np.isnan(a[:, 3])).any() else 0
        fill_gaps(a, n)
        prior = [d for d in days if d < today]
        prev = None
        if prior:
            pa = fill_gaps(session_array(days[max(prior)]), NB)
            if not np.isnan(pa[:p["or"], 3]).any():
                _, _, w, v = or_stats(pa, p["or"])
                prev = {"w": w, "orv": v}
        st = replay(a, n, prev, spy, p)
        last = a[n - 1, 3] if n else np.nan
        sc = live_score(st, last) if n else 0.0
        hi, lo, width, orv = or_stats(a, p["or"]) if n >= p["or"] else (np.nan, np.nan, np.nan, np.nan)
        fin = lambda x: float(x) if x is not None and np.isfinite(x) else None   # JSON has no NaN
        signals[s] = {"score": float(sc), "side": "long" if sc > THRESHOLD else "short" if sc < -THRESHOLD else None,
                      "features": {"or_high": fin(hi), "or_low": fin(lo), "or_width": fin(width), "state": st.get("state"),
                                   "entry_px": fin(st.get("entry_px")), "bars": n}}
    return {"protocol": 1, "model_version": model["version"], "threshold": THRESHOLD, "signals": signals}


if __name__ == "__main__":
    if len(sys.argv) == 1 or sys.argv[1:] == ["protocol"]:
        try:
            print(json.dumps(protocol(json.load(sys.stdin))))
        except Exception as e:
            print(json.dumps({"protocol": 1, "error": str(e)}))
            sys.exit(2)
        sys.exit(0)
    print("Research lives in python/research_breakout.py", file=sys.stderr)
    sys.exit(1)
