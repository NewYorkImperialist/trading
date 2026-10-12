"""Stocks-in-play day trading: morning scan + opening-range-breakout scores. Version 1 JSON stdin/stdout protocol.

  python python/inplay.py protocol   < request.json   (also: no arguments)
Actions:
  protocol  -> {"protocol":1}
  scan      snapshots + recent daily bars -> ranked in-play symbols (call once at/after 09:45 ET)
  infer     5-min bars -> {"signals":{SYM:{"score","features"}}, "threshold"}; score > threshold = hold long now

Strategy logic lives here so research (python/research_inplay.py) and live trading share one code path.
"""
import datetime as dt, json, pathlib, sys
from zoneinfo import ZoneInfo

ROOT = pathlib.Path(__file__).resolve().parents[1]
ET = ZoneInfo("America/New_York")
FIRST15_SHARE = 0.12  # typical share of daily volume in 09:30-09:45; rvol = volume so far / (avg daily volume * share)

# Default parameters; models/inplay-active.json (written by research) overrides them.
# Defaults = the ORB-long rule chosen on validation in research_inplay.py (it did NOT qualify: net-negative on test).
DEFAULT = {"version": "inplay-orb-long-v1", "top_n": 5, "long_gap_only": True, "min_gap": 0.0, "or_minutes": 30,
           "stop": "low", "target_r": 0.0, "vwap_filter": False, "last_entry": 14 * 60 + 30, "threshold": 0.5}


def params():
    p = ROOT / "models/inplay-active.json"
    return {**DEFAULT, **(json.loads(p.read_text()) if p.exists() else {})}


def parse_t(s):
    return dt.datetime.fromisoformat(s.replace("Z", "+00:00"))


def et_parts(t):
    e = t.astimezone(ET)
    return e.date().isoformat(), e.hour * 60 + e.minute


# ---- selection -------------------------------------------------------------------------------------------
def inplay_score(gap, rvol, p):
    if p["long_gap_only"] and gap <= p["min_gap"]:
        return None
    if abs(gap) < p["min_gap"]:
        return None
    return abs(gap) * min(max(rvol, 0.0), 20.0)


def scan(req, p):
    today = et_parts(parse_t(req["now"]))[0]
    ranked, reasons = [], {}
    for s, snap in (req.get("snapshots") or {}).items():
        day, prev = snap.get("dailyBar") or {}, snap.get("prevDailyBar") or {}
        hist = (req.get("daily") or {}).get(s) or []
        if not day or not prev or et_parts(parse_t(day["t"]))[0] != today or not prev.get("c"):
            continue
        past = [b for b in hist if et_parts(parse_t(b["t"]))[0] < today][-20:]
        if len(past) < 10:
            continue
        closes = sorted(b["c"] for b in past)
        if closes[len(closes) // 2] <= 10:
            continue
        avgv = sum(b["v"] for b in past) / len(past)
        gap = day["o"] / prev["c"] - 1
        rvol = day["v"] / (avgv * FIRST15_SHARE) if avgv > 0 else 0.0
        sc = inplay_score(gap, rvol, p)
        if sc is None:
            continue
        ranked.append((sc, s))
        reasons[s] = {"gap": gap, "rvol": rvol, "score": sc}
    ranked.sort(reverse=True)
    syms = [s for _, s in ranked[: p["top_n"]]]
    return {"protocol": 1, "symbols": syms, "reasons": {s: reasons[s] for s in syms}}


# ---- opening-range breakout ------------------------------------------------------------------------------
def orb_trade(bars, p, upto=None):
    """bars: [[minute,o,h,l,c,v],...] regular session, ascending. Returns the day's first long trade as
    dict(entry_m, entry_px, stop, target, exit_m, exit_px, why) using only bars with minute < upto (if given)."""
    orm = 570 + p["or_minutes"]
    use = [b for b in bars if upto is None or b[0] + 5 <= upto]
    ob = [b for b in use if b[0] < orm]
    if len(ob) < max(1, p["or_minutes"] // 5) or not use or use[-1][0] + 5 < orm:
        return None
    hi, lo = max(b[2] for b in ob), min(b[3] for b in ob)
    stop = lo if p["stop"] == "low" else (hi + lo) / 2
    pv = vv = 0.0
    for b in ob:
        pv += (b[2] + b[3] + b[4]) / 3 * b[5]; vv += b[5]
    after = [b for b in use if b[0] >= orm]
    for k, b in enumerate(after):
        pv += (b[2] + b[3] + b[4]) / 3 * b[5]; vv += b[5]
        vwap = pv / vv if vv else b[4]
        if b[0] + 5 > p["last_entry"]:
            return None
        if b[4] > hi and (not p["vwap_filter"] or b[4] > vwap):
            nxt = after[k + 1] if k + 1 < len(after) else None
            entry_m = b[0] + 5
            entry_px = nxt[1] if nxt else b[4]
            r = entry_px - stop
            if r <= 0:
                return None
            target = entry_px + p["target_r"] * r if p["target_r"] > 0 else None
            t = {"entry_m": entry_m, "entry_px": entry_px, "stop": stop, "target": target, "or_high": hi, "or_low": lo,
                 "exit_m": None, "exit_px": None, "why": None}
            for c in after[k + 1:]:
                if c[3] <= stop:
                    t.update(exit_m=c[0], exit_px=min(c[1], stop), why="stop"); return t
                if target and c[2] >= target:
                    t.update(exit_m=c[0], exit_px=max(c[1], target), why="target"); return t
                if c[0] >= 945:  # bar starting 15:45 -> out at its close (15:50 flatten)
                    t.update(exit_m=950, exit_px=c[4], why="time"); return t
            return t  # still open
    return None


def infer(req, p):
    now = parse_t(req["now"])
    today, now_m = et_parts(now)
    out = {}
    for s, raw in (req.get("bars") or {}).items():
        bars = []
        for b in raw:
            d, m = et_parts(parse_t(b["t"]))
            if d == today and 570 <= m < 960 and parse_t(b["t"]) + dt.timedelta(minutes=5) <= now:
                bars.append([m, b["o"], b["h"], b["l"], b["c"], b["v"]])
        if not bars:
            continue
        t = orb_trade(bars, p, upto=now_m)
        last = bars[-1][4]
        if t is None:
            score, state = -0.5, "waiting"          # no breakout yet: not a buy
        elif t["exit_m"] is not None:
            score, state = -1.0, t["why"]           # stopped / target / time: exit and do not re-enter today
        else:
            # Holding: rank fresher, stronger breakouts first; small spread keeps scores comparable.
            score, state = 1.0 + min(max((last - t["or_high"]) / t["or_high"], 0.0), 0.05), "long"
        f = {"state": state, "last": last}
        if t:
            f.update({k: t[k] for k in ("or_high", "or_low", "stop", "entry_m")})
        out[s] = {"score": score, "features": f}
    return {"protocol": 1, "model_version": p["version"], "threshold": p["threshold"], "signals": out}


def protocol(req):
    if req.get("protocol") != 1:
        raise ValueError("Unsupported protocol")
    p = params()
    if req["action"] == "protocol":
        return {"protocol": 1}
    if req["action"] == "scan":
        return scan(req, p)
    if req["action"] == "infer":
        return infer(req, p)
    raise ValueError("Unknown action")


if __name__ == "__main__":
    if len(sys.argv) == 1 or sys.argv[1:] == ["protocol"]:
        try:
            print(json.dumps(protocol(json.load(sys.stdin))))
        except Exception as e:
            print(json.dumps({"protocol": 1, "error": str(e)}))
            sys.exit(2)
        sys.exit(0)
    sys.exit("usage: inplay.py protocol < request.json  (research: python/research_inplay.py)")
