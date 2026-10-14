"""What live stock trades really cost, from the real (ml) book's fills. Read-only, no network.

Each live fill carries an `exec` object (src/day.rs fill_costs) once the bot recorded it: the price it expected
when it decided (`expected`), the quote mid and spread when it sent the first order, the limit, qty requested vs
filled and attempts. Fills from before that have no `exec` and are skipped. Executions (GET /api/costs) are one
record per order the bot wanted, including ones that never filled.

Cost per side, in basis points (1 bp = 0.01%): how much worse the fill was than the reference price, positive when
the bot paid more on a buy or got less on a sell. Averages are weighted by dollars traded.
"""
import datetime as dt
from zoneinfo import ZoneInfo

ET = ZoneInfo("America/New_York")
ASSUMED = 0.0005     # the research assumption, COST in python/intraday.py: 5 bp per side
MIN_FILLS = 200      # measured fills needed before research should trust the measured cost


def _cost_bp(f, ref):
    x = (f.get("exec") or {}).get(ref)
    p, q = float(f.get("price") or 0), float(f.get("qty") or 0)
    if not x or float(x) <= 0 or p <= 0 or q <= 0:
        return None
    sign = 1 if f.get("side") == "buy" else -1
    return sign * (p / float(x) - 1) * 1e4


def _session(f):
    return dt.datetime.fromisoformat(str(f["time"]).replace("Z", "+00:00")).astimezone(ET).date().isoformat()


def _avg(rows):
    """Dollar-weighted mean of (bp, notional) pairs, or None."""
    w = sum(n for _, n in rows)
    return sum(b * n for b, n in rows) / w if w > 0 else None


def measured(fills):
    """Live (ml) fills that have cost fields, and how many older ones were skipped."""
    live = [f for f in fills if f.get("strategy", "ml") == "ml"]
    have = [f for f in live if _cost_bp(f, "expected") is not None]
    return have, len(live) - len(have)


def summarize(fills, executions=()):
    """Cost report as a dict: per session and overall bp per side vs expected and vs quote mid, fill counts, and
    from the execution records the full / partial / unfilled / re-priced counts."""
    have, skipped = measured(fills)
    by = {}
    for f in have:
        n = float(f["qty"]) * float(f["price"])
        d = by.setdefault(_session(f), {"fills": 0, "exp": [], "mid": []})
        d["fills"] += 1
        d["exp"].append((_cost_bp(f, "expected"), n))
        if _cost_bp(f, "mid") is not None:
            d["mid"].append((_cost_bp(f, "mid"), n))
    sessions = {k: {"fills": v["fills"], "vs_expected_bp": _avg(v["exp"]), "vs_mid_bp": _avg(v["mid"]), "with_quote": len(v["mid"])}
                for k, v in sorted(by.items())}
    exp = [x for v in by.values() for x in v["exp"]]
    mid = [x for v in by.values() for x in v["mid"]]
    lat = sorted(float(f["exec"]["latency_ms"]) for f in have if f["exec"].get("latency_ms") is not None)
    spreads = [float(f["exec"]["spread_bp"]) for f in have if f["exec"].get("spread_bp") is not None]
    # Orders the bot actually sent (an order refused before sending, e.g. while paused, is not a trading cost).
    ex = [e for e in executions if not e.get("unsent") and int(e.get("attempts") or 0) > 0 and int(e.get("requested") or 0) > 0]
    filled = lambda e: int(e.get("filled") or 0)
    return {
        "fills": len(have), "skipped": skipped, "sessions": sessions,
        "vs_expected_bp": _avg(exp), "vs_mid_bp": _avg(mid), "with_quote": len(mid),
        "median_latency_ms": lat[len(lat) // 2] if lat else None,
        "avg_spread_bp": sum(spreads) / len(spreads) if spreads else None,
        "orders": len(ex),
        "full": sum(filled(e) >= int(e["requested"]) for e in ex),
        "partial": sum(0 < filled(e) < int(e["requested"]) for e in ex),
        "unfilled": sum(filled(e) == 0 for e in ex),
        "repriced": sum(int(e["attempts"]) > 1 for e in ex),
    }


def measured_cost_per_side(fills, min_fills=MIN_FILLS):
    """Measured live cost per side as a fraction (0.0005 = 5 bp), vs the price the bot expected, once at least
    `min_fills` fills carry cost fields; None before that.

    Hook for the self-improving loop: once this returns a number, python/retrain.py and python/promotion.py should
    use it in place of the fixed 5 bp COST assumption (python/intraday.py) when they score models and books. They
    do not yet; switching is a deliberate later change. The value can be below zero (fills better than expected),
    so a caller may want to floor it at 0 before charging it as a cost.
    """
    s = summarize(fills)
    if s["fills"] < min_fills or s["vs_expected_bp"] is None:
        return None
    return s["vs_expected_bp"] / 1e4


def report(fills, executions=()):
    """Plain-English lines for python/checkup.py."""
    s = summarize(fills, executions)
    out = ["  cost per side: how much worse each fill was than the price the bot expected when it decided (+ = paid more",
           "  on a buy, got less on a sell), and than the middle of the bid/ask quote. In bp (1 bp = 0.01%), weighted by dollars."]
    old = f"; skipped {s['skipped']} older fill(s) recorded before costs were tracked" if s["skipped"] else ""
    if not s["fills"]:
        out.append(f"  no fills with cost data yet{old}")
        return out
    out.append("  session       fills   vs expected   vs quote mid")
    fmt = lambda x: f"{x:+9.1f} bp" if x is not None else f"{'—':>12}"
    for day, d in s["sessions"].items():
        out.append(f"  {day}  {d['fills']:>6}  {fmt(d['vs_expected_bp'])}  {fmt(d['vs_mid_bp'])}")
    out.append(f"  overall: {s['fills']} fill(s), {s['vs_expected_bp']:+.1f} bp per side vs expected"
               + (f", {s['vs_mid_bp']:+.1f} bp vs quote mid ({s['with_quote']} had a quote)" if s["vs_mid_bp"] is not None else ", no quotes recorded"))
    if old:
        out.append("  " + old[2:])
    if s["orders"]:
        pct = lambda n: f"{n / s['orders']:.0%}"
        out.append(f"  orders: {s['orders']} sent; {s['full']} filled in full, {s['partial']} only partly ({pct(s['partial'])}),"
                   f" {s['unfilled']} not filled at all ({pct(s['unfilled'])}); {s['repriced']} needed a re-price ({pct(s['repriced'])})")
    bits = []
    if s["median_latency_ms"] is not None:
        bits.append(f"median {s['median_latency_ms'] / 1000:.1f} s from sending an order to its fill")
    if s["avg_spread_bp"] is not None:
        bits.append(f"average bid/ask spread when sending {s['avg_spread_bp']:.1f} bp")
    if bits:
        out.append("  " + "; ".join(bits))
    m, a = s["vs_expected_bp"], ASSUMED * 1e4
    word = "cheaper than" if m < a else "dearer than" if m > a else "the same as"
    line = f"  vs research: research assumes {a:.1f} bp per side; live trades measured {m:+.1f} bp, {word} assumed"
    if s["fills"] < MIN_FILLS:
        line += f" (only {s['fills']} fill(s); about {MIN_FILLS} are needed before research should use the measured number)"
    out.append(line)
    return out
