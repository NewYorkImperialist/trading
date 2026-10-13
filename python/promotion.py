"""Promotion check for the self-improving loop: should a challenger replace the live strategy?

Read-only. Pulls equity history from the running service (through the local `fly proxy` tunnel) or from a
saved JSON file, turns it into per-session returns, and applies the explicit rule in RULES below. It never
POSTs and never swaps models.

    python python/promotion.py report [--stocks|--crypto] [--from-file F] [--json] [--url http://127.0.0.1:8080]
    python python/promotion.py selftest

Saved-file format for --from-file: {"stocks": {"equity": <GET /api/equity>, "status": <GET /api/status>},
"crypto": {"equity": <GET /api/crypto/equity>, "status": <GET /api/crypto/status>}}; either side may be omitted,
and a bare /api/equity response is accepted as the stock side.

Design note: automating this in the Rust engine (later; nothing here runs automatically)
- After each stock session (16:05 ET) and once per UTC day for crypto, the engine runs this check (or a Rust
  port of it) and writes kv "promotion" = {"rules_version", "at", "verdicts": [...]}. The dashboard shows it.
- A PROMOTE verdict only proposes a swap. Promotion copies the challenger's model file over
  models/day-active.json (or models/crypto-active.json) **only after the user confirms** in the dashboard.
  The previous model is kept, so it can be rolled back. There are no automatic swaps yet.
- After a promotion, the old live strategy becomes a challenger shadow book, so the comparison continues.
"""
import argparse, datetime as dt, json, math, pathlib, sys, urllib.request
from zoneinfo import ZoneInfo

import numpy as np

# ---------------------------------------------------------------- rule (versioned) ----
RULES = {
    "version": "2026-10-13.2",
    "stocks": {
        "live": "ml",                      # the book trading the Alpaca paper account
        "random": "random",                # same-policy random baseline (shuffled scores)
        "baselines": ["random", "benchmark", "rule", "patient_random", "swing_random"],   # never challengers
        "min_sessions": 20,                # complete trading days (09:30 → 15:50 ET)
        "complete_after": (15, 45),        # a session counts once it has a point at/after 15:45 ET
        # Model challengers (nightly retrain, src/books.rs CHALLENGERS): the file a user-confirmed promotion would
        # copy over models/day-active.json. Other non-baseline books are strategies (no model file to swap in).
        "model_files": {"challenger": "models/day-challenger.json", "challenger_cal": "models/day-challenger-cal.json"},
    },
    "crypto": {
        "live": "slow",
        "random": "random",
        "baselines": ["random", "hold_btc", "hold_all"],
        "min_sessions": 30,                # complete UTC days
    },
    "p_beat": 0.90,                        # bootstrap P(mean daily gap > 0) needed vs live AND vs random
    "max_dd_slack": 0.02,                  # challenger max drawdown may be at most 2 pp worse than live's
    "behaviour_tolerance": 0.50,           # live trades/day within ±50% of the backtest expectation
    # Backtest trades/day by book (None = unknown → behaviour check reported as "unchecked", not failed).
    "expected_trades_per_day": {"ml": 7.8, "slow": None, "fast": None},
    "bootstrap": {"n": 5000, "block": 5, "seed": 7},
}
ET = ZoneInfo("America/New_York")


# ---------------------------------------------------------------- data ------------------
def fetch(url):
    with urllib.request.urlopen(urllib.request.Request(url, headers={"User-Agent": "trading-lab-promotion"}), timeout=20) as r:
        return json.load(r)


def load(kind, base_url, from_file):
    """Return (equity points, status dict or {}) for 'stocks' or 'crypto'."""
    if from_file:
        obj = json.loads(pathlib.Path(from_file).read_text())
        side = obj.get(kind) if isinstance(obj, dict) and kind in obj else (obj if kind == "stocks" else None)
        if side is None:
            return [], {}
        eq = side.get("equity", side) if isinstance(side, dict) else side
        pts = eq.get("points", eq) if isinstance(eq, dict) else eq
        return pts or [], (side.get("status") or {}) if isinstance(side, dict) else {}
    prefix = "/api" if kind == "stocks" else "/api/crypto"
    pts = fetch(base_url + prefix + "/equity").get("points", [])
    try:
        status = fetch(base_url + prefix + "/status")
    except Exception:
        status = {}
    return pts, status


def parse_t(s):
    return dt.datetime.fromisoformat(s.replace("Z", "+00:00"))


def sessions(points, kind, now=None):
    """{book: {session_key: [(t, equity), ...]}} restricted to complete sessions, plus the list of keys."""
    now = now or dt.datetime.now(dt.timezone.utc)
    by = {}
    for p in points:
        if p.get("e") is None or not p.get("s"):
            continue
        t = parse_t(p["t"])
        if kind == "stocks":
            e = t.astimezone(ET)
            if not (dt.time(9, 30) <= e.time() <= dt.time(16, 0)):
                continue
            key = e.date().isoformat()
        else:
            key = t.astimezone(dt.timezone.utc).date().isoformat()
        by.setdefault(p["s"], {}).setdefault(key, []).append((t, float(p["e"])))
    for days in by.values():
        for v in days.values():
            v.sort()
    complete = set()
    all_keys = {k for days in by.values() for k in days}
    for k in all_keys:
        if kind == "stocks":
            hh, mm = RULES["stocks"]["complete_after"]
            late = any(t.astimezone(ET).time() >= dt.time(hh, mm) for days in by.values() for t, _ in days.get(k, []))
            if late:
                complete.add(k)
        elif k < now.astimezone(dt.timezone.utc).date().isoformat():
            complete.add(k)
    return by, sorted(complete)


def daily_returns(days, keys):
    """Session returns chained close-to-close (previous session's last point → this session's last point;
    the first session is measured from its own first point)."""
    out, prev = {}, None
    for k in keys:
        if k not in days or not days[k]:
            prev = None if prev is None else prev
            continue
        last = days[k][-1][1]
        start = prev if prev is not None else days[k][0][1]
        if start > 0:
            out[k] = last / start - 1
        prev = last
    return out


def max_drawdown(days, keys):
    curve = [e for k in keys for _, e in days.get(k, [])]
    if not curve:
        return 0.0
    c = np.array(curve)
    return float((c / np.maximum.accumulate(c) - 1).min())


# ---------------------------------------------------------------- statistics ------------
def block_bootstrap_means(x, n, block, seed):
    x = np.asarray(x, float)
    m = len(x)
    if m == 0:
        return np.array([])
    if m == 1:
        return np.repeat(x.mean(), n)
    rng = np.random.default_rng(seed)
    b = max(1, min(block, m))
    nb = math.ceil(m / b)
    starts = rng.integers(0, m, (n, nb))
    idx = (starts[..., None] + np.arange(b)) % m       # circular blocks
    return x[idx.reshape(n, -1)[:, :m]].mean(1)


def gap_stats(a, b):
    """Daily gap a − b over shared sessions, with block-bootstrap P(mean gap > 0) and a 95% CI."""
    keys = sorted(set(a) & set(b))
    if not keys:
        return {"sessions": 0}
    g = np.array([a[k] - b[k] for k in keys])
    bs = RULES["bootstrap"]
    boots = block_bootstrap_means(g, bs["n"], bs["block"], bs["seed"])
    lo, hi = np.percentile(boots, [2.5, 97.5])
    mean, sd = float(g.mean()), float(g.std(ddof=1)) if len(g) > 1 else 0.0
    return {"sessions": len(keys), "mean_bp": mean * 1e4, "ci95_bp": [float(lo * 1e4), float(hi * 1e4)],
            "p_gt0": float((boots > 0).mean()), "sd_bp": sd * 1e4,
            "needed_sessions": needed_sessions(mean, sd)}


def needed_sessions(mean, sd):
    """Rough sessions needed for P(gap > 0) ≈ p_beat at the observed effect size (one-sided normal approx)."""
    if mean <= 0 or not np.isfinite(sd):
        return None                     # never, at the current (non-positive) effect
    if sd == 0:
        return 2
    z = {0.90: 1.2816, 0.95: 1.6449}.get(RULES["p_beat"], 1.2816)
    return int(math.ceil((z * sd / mean) ** 2))


def book_metrics(days, keys, rets, trades_total=None):
    r = np.array([rets[k] for k in keys if k in rets])
    if len(r) == 0:
        return {"sessions": 0}
    total = float(np.prod(1 + r) - 1)
    sharpe = float(r.mean() / r.std(ddof=1) * math.sqrt(252)) if len(r) > 1 and r.std(ddof=1) > 0 else None
    out = {"sessions": int(len(r)), "total_pct": total * 100, "mean_bp": float(r.mean() * 1e4),
           "sharpe": sharpe, "max_dd_pct": max_drawdown(days, keys) * 100}
    if trades_total is not None and len(r):
        out["trades_per_day"] = trades_total / len(r)
    return out


# ---------------------------------------------------------------- the rule --------------
def evaluate(kind, points, status, now=None):
    cfg = RULES[kind]
    by, keys = sessions(points, kind, now)
    rets = {b: daily_returns(by[b], keys) for b in by}
    trades = trades_by_book(kind, status, keys)
    metrics = {b: book_metrics(by[b], keys, rets[b], trades.get(b)) for b in by}
    live, rnd = cfg["live"], cfg["random"]
    challengers = [b for b in by if b != live and b not in cfg["baselines"]]
    verdicts = []
    # The live book itself vs random: does the current strategy show skill? (Informational.)
    if live in rets and rnd in rets:
        verdicts.append({"book": live, "role": "live", "vs_random": gap_stats(rets[live], rets[rnd])})
    for c in challengers:
        v = {"book": c, "role": "challenger"}
        if c in cfg.get("model_files", {}):
            v["model_file"] = cfg["model_files"][c]   # informational: this script never copies it
        v["vs_live"] = gap_stats(rets[c], rets.get(live, {}))
        v["vs_random"] = gap_stats(rets[c], rets.get(rnd, {}))
        v["verdict"], v["reasons"] = decide(kind, c, v, metrics)
        verdicts.append(v)
    return {"kind": kind, "rules_version": RULES["version"], "complete_sessions": len(keys),
            "books": metrics, "verdicts": verdicts}


def decide(kind, c, v, metrics):
    cfg, reasons = RULES[kind], []
    n = min(v["vs_live"].get("sessions", 0), v["vs_random"].get("sessions", 0))
    if n < cfg["min_sessions"]:
        need = cfg["min_sessions"] - n
        reasons.append(f"insufficient data: {n}/{cfg['min_sessions']} complete sessions ({need} more)")
    for name, g in (("live", v["vs_live"]), ("random", v["vs_random"])):
        if g.get("sessions", 0) == 0:
            reasons.append(f"no overlapping sessions with {name}")
            continue
        if g["p_gt0"] < RULES["p_beat"]:
            more = g.get("needed_sessions")
            hint = (f"; ~{max(0, more - g['sessions'])} more sessions at the observed effect" if more
                    else "; gap is not positive, more data won't help at this effect")
            reasons.append(f"P(beats {name}) {g['p_gt0']:.2f} < {RULES['p_beat']:.2f}{hint}")
    live = cfg["live"]
    if metrics.get(c, {}).get("sessions") and metrics.get(live, {}).get("sessions"):
        dd_c, dd_l = metrics[c]["max_dd_pct"] / 100, metrics[live]["max_dd_pct"] / 100
        if dd_c < dd_l - RULES["max_dd_slack"]:
            reasons.append(f"max drawdown {dd_c*100:.2f}% worse than live {dd_l*100:.2f}% by more than {RULES['max_dd_slack']*100:.0f} pp")
    exp = RULES["expected_trades_per_day"].get(c)
    tpd = metrics.get(c, {}).get("trades_per_day")
    if exp and tpd is not None and abs(tpd - exp) / exp > RULES["behaviour_tolerance"]:
        reasons.append(f"behaviour mismatch: {tpd:.1f} trades/day vs backtest {exp:.1f}")
    elif exp is None or tpd is None:
        v["behaviour_check"] = "unchecked (no backtest expectation or trade counts)"
    return ("PROMOTE" if not reasons else "KEEP"), reasons


def trades_by_book(kind, status, keys):
    """Total trades per book over the window, where the status payload allows it."""
    out = {}
    if not status:
        return out
    if kind == "stocks":
        keyset = set(keys)
        fills = [f for f in status.get("fills", []) if f.get("strategy") == "ml" and f.get("time")]
        out["ml"] = sum(1 for f in fills if parse_t(f["time"]).astimezone(ET).date().isoformat() in keyset)
        for k, p in (status.get("portfolios") or {}).items():
            if isinstance(p, dict) and isinstance(p.get("trades"), (int, float)) and k != "ml":
                out[k] = p["trades"]
    else:
        for k, b in (status.get("books") or {}).items():
            if isinstance(b, dict) and isinstance(b.get("trades"), (int, float)):
                out[k] = b["trades"]
    return out


# ---------------------------------------------------------------- output ----------------
def fmt(x, spec, dash="—"):
    return dash if x is None else format(x, spec)


def print_report(res):
    print(f"\n{res['kind'].upper()} · rules {res['rules_version']} · complete sessions: {res['complete_sessions']}")
    print(f"  {'book':<12}{'sess':>5}{'total%':>9}{'mean bp':>9}{'sharpe':>8}{'maxDD%':>8}{'trades/d':>9}")
    for b, m in sorted(res["books"].items()):
        if not m.get("sessions"):
            print(f"  {b:<12}{0:>5}   (no complete sessions)")
            continue
        print(f"  {b:<12}{m['sessions']:>5}{m['total_pct']:>9.2f}{m['mean_bp']:>9.1f}{fmt(m['sharpe'], '8.2f', '       —')}"
              f"{m['max_dd_pct']:>8.2f}{fmt(m.get('trades_per_day'), '9.1f', '        —')}")
    for v in res["verdicts"]:
        def g(name):
            s = v.get(name, {})
            if not s.get("sessions"):
                return f"{name}: n/a"
            return f"{name}: {s['mean_bp']:+.1f} bp/day (95% {s['ci95_bp'][0]:+.1f}..{s['ci95_bp'][1]:+.1f}) P>0 {s['p_gt0']:.2f} n={s['sessions']}"
        if v["role"] == "live":
            print(f"  LIVE {v['book']}: {g('vs_random')}")
        else:
            print(f"  {v['verdict']:<8}{v['book']}: {g('vs_live')} | {g('vs_random')}")
            for r in v["reasons"]:
                print(f"           - {r}")
            if v["verdict"] == "PROMOTE" and v.get("model_file"):
                print(f"           → proposal only: copy {v['model_file']} over models/day-active.json after you confirm")
            if v.get("behaviour_check"):
                print(f"           · behaviour {v['behaviour_check']}")
    if not any(v["role"] == "challenger" for v in res["verdicts"]):
        print("  no challenger books yet → nothing to promote (KEEP live)")


# ---------------------------------------------------------------- selftest --------------
def synthetic(n_days, books, seed=1):
    """Equity points for complete stock sessions; books = {name: (mean daily return, sd)}."""
    rng = np.random.default_rng(seed)
    pts, day = [], dt.date(2026, 1, 5)
    eq = {b: 100000.0 for b in books}
    made = 0
    while made < n_days:
        if day.weekday() < 5:
            for b, (mu, sd) in books.items():
                o = dt.datetime.combine(day, dt.time(9, 45), ET).astimezone(dt.timezone.utc)
                c = dt.datetime.combine(day, dt.time(15, 50), ET).astimezone(dt.timezone.utc)
                pts.append({"t": o.isoformat(), "s": b, "e": eq[b]})
                eq[b] *= 1 + rng.normal(mu, sd)
                pts.append({"t": c.isoformat(), "s": b, "e": eq[b]})
            made += 1
        day += dt.timedelta(days=1)
    return pts


def selftest():
    books = {"ml": (0.0, 0.004), "random": (-0.0002, 0.004), "benchmark": (0.0002, 0.006),
             "better": (0.0040, 0.003), "equal": (0.0, 0.004), "worse": (-0.0030, 0.004),
             "challenger": (0.0, 0.004), "challenger_cal": (0.0040, 0.003), "swing_random": (0.0040, 0.003)}
    res = evaluate("stocks", synthetic(40, books), {})
    v = {x["book"]: x for x in res["verdicts"] if x["role"] == "challenger"}
    checks = {
        "both model challengers judged, with their files": v["challenger"].get("model_file") == "models/day-challenger.json"
            and v["challenger_cal"].get("model_file") == "models/day-challenger-cal.json",
        "calendar challenger clearly better → PROMOTE (proposal only)": v["challenger_cal"]["verdict"] == "PROMOTE",
        "strategy books carry no model file": "model_file" not in v["better"],
        "clearly better → PROMOTE": v["better"]["verdict"] == "PROMOTE",
        "equal → KEEP": v["equal"]["verdict"] == "KEEP",
        "worse → KEEP, more data won't help": v["worse"]["verdict"] == "KEEP"
            and any("won't help" in r for r in v["worse"]["reasons"]),
        "baselines are never challengers": not ({"random", "benchmark", "swing_random"} & set(v)),
    }
    short = evaluate("stocks", synthetic(10, books), {})
    vb = next(x for x in short["verdicts"] if x["book"] == "better")
    checks["too few sessions → KEEP (insufficient data)"] = vb["verdict"] == "KEEP" and any("insufficient" in r for r in vb["reasons"])
    # A large drawdown blocks promotion even with a positive gap.
    dd_books = {"ml": (0.0, 0.002), "random": (0.0, 0.002), "volatile": (0.004, 0.03)}
    vv = next(x for x in evaluate("stocks", synthetic(60, dd_books, seed=3), {})["verdicts"] if x["book"] == "volatile")
    checks["big drawdown blocks promotion"] = vv["verdict"] == "KEEP" and any("drawdown" in r for r in vv["reasons"])
    print_report(res)
    print()
    for k, ok in checks.items():
        print(("PASS " if ok else "FAIL ") + k)
    return all(checks.values())


# ---------------------------------------------------------------- CLI -------------------
def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    r = sub.add_parser("report")
    grp = r.add_mutually_exclusive_group()
    grp.add_argument("--stocks", action="store_true")
    grp.add_argument("--crypto", action="store_true")
    r.add_argument("--from-file")
    r.add_argument("--json", action="store_true")
    r.add_argument("--url", default="http://127.0.0.1:8080")
    sub.add_parser("selftest")
    a = ap.parse_args()
    if a.cmd == "selftest":
        sys.exit(0 if selftest() else 1)
    kinds = ["stocks"] if a.stocks else ["crypto"] if a.crypto else ["stocks", "crypto"]
    out = []
    for kind in kinds:
        try:
            pts, status = load(kind, a.url, a.from_file)
        except Exception as e:
            out.append({"kind": kind, "error": f"could not load: {e}"})
            continue
        out.append(evaluate(kind, pts, status))
    if a.json:
        print(json.dumps(out, indent=2, default=float))
        return
    for res in out:
        if "error" in res:
            print(f"\n{res['kind'].upper()}: {res['error']}")
        else:
            print_report(res)


if __name__ == "__main__":
    main()
