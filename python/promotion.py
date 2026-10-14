"""Promotion check for the self-improving loop: should a challenger replace the live strategy?

Read-only. Pulls equity history from the running service (through the local `fly proxy` tunnel) or from a
saved JSON file, turns it into per-session returns, and applies the explicit rule in RULES below. It never
POSTs and never swaps models.

    python python/promotion.py report [--stocks|--crypto] [--from-file F] [--json] [--url http://127.0.0.1:8080]
    python python/promotion.py selftest

Saved-file format for --from-file: {"stocks": {"equity": <GET /api/equity>, "status": <GET /api/status>},
"crypto": {"equity": <GET /api/crypto/equity>, "status": <GET /api/crypto/status>}}; either side may be omitted,
and a bare /api/equity response is accepted as the stock side.

The rule (one plain-English line per check in the report):
- sessions:   at least min_sessions complete sessions (20 stock sessions / 30 crypto days) shared with live and baseline.
- trades:     at least min_trades challenger trades over the window (unknown counts fail: no promotion on faith).
- beats live / beats baseline: the daily gap to the live book and to the challenger's same-policy random (books_meta
              `baseline`, else "random") after matching beta to the market (SPY hold / Hold BTC): gap − (β_c − β_ref)·market.
              Positive with one-sided block-bootstrap p ≤ alpha. Raw and beta-adjusted gaps are shown side by side.
- multiple testing: Holm–Bonferroni over every challenger judged in the same run (p = the larger of its two p's).
- not a few lucky days: drop the best 2 days of each beta-adjusted gap; both must stay positive.
- drawdown / behaviour: as before.
PROMOTE only if no check fails. REJECT when there are enough sessions and a beta-adjusted gap is ≤ 0. Otherwise WAIT,
with a power note: at the observed effect and gap volatility, about how many more sessions 80% power would need.

Design note: automating this in the Rust engine (later; nothing here runs automatically)
- After each stock session (16:05 ET) and once per UTC day for crypto, the engine runs this check (or a Rust
  port of it) and writes kv "promotion" = {"rules_version", "at", "verdicts": [...]}. The dashboard shows it.
- A PROMOTE verdict only proposes a swap. Promotion copies the challenger's model file over
  models/day-active.json (or models/crypto-active.json) **only after the user confirms** in the dashboard.
  The previous model is kept, so it can be rolled back. There are no automatic swaps yet.
- After a promotion, the old live strategy becomes a challenger shadow book, so the comparison continues.
"""
import argparse, datetime as dt, json, math, pathlib, sys, urllib.request
from statistics import NormalDist
from zoneinfo import ZoneInfo

import numpy as np

# ---------------------------------------------------------------- rule (versioned) ----
# Why the bar is this high (python/research_swing_robust.py): Swing's apparent edge over its random was mostly market
# beta (0.52 vs 0.43) and one regime; over 20 sessions a book with a small real edge leads its random only ~57% of the
# time and looks "significant" ~7% of the time; and with several challengers judged at once one will look good by luck.
# So a challenger is judged on its gap *after matching beta to the market*, the p-values of every challenger judged in
# the same run are Holm-corrected, and the edge must survive dropping its best two days and come from enough trades.
RULES = {
    "version": "2026-10-14.1",
    "stocks": {
        "live": "ml",                      # the book trading the Alpaca paper account
        "random": "random",                # same-policy random baseline (shuffled scores)
        "market": "benchmark",             # SPY hold: the market series each gap is beta-matched against
        "baselines": ["random", "benchmark", "rule", "patient_random", "swing_random"],   # never challengers
        # Books with their own same-policy random (books_meta `baseline`, src/books.rs BASELINES); used when the
        # status payload doesn't say. Every other challenger is judged against "random".
        "own_baseline": {"patient": "patient_random", "swing": "swing_random"},
        "min_sessions": 20,                # complete trading days (09:30 → 15:50 ET)
        "min_trades": 30,                  # challenger trades over the window (from /api/status portfolios)
        "complete_after": (15, 45),        # a session counts once it has a point at/after 15:45 ET
        # Model challengers (nightly retrain, src/books.rs CHALLENGERS): the file a user-confirmed promotion would
        # copy over models/day-active.json. Other non-baseline books are strategies (no model file to swap in).
        "model_files": {"challenger": "models/day-challenger.json", "challenger_cal": "models/day-challenger-cal.json"},
    },
    "crypto": {
        "live": "slow",
        "random": "random",
        "market": "hold_btc",
        "baselines": ["random", "random_fast", "hold_btc", "hold_all"],
        "own_baseline": {"fast": "random_fast"},
        "min_sessions": 30,                # complete UTC days
        "min_trades": 20,
    },
    "alpha": 0.10,                         # family-wise one-sided level, Holm-corrected across challengers in a run
    "power": 0.80,                         # power target for the "how many more sessions" note
    "drop_best": 2,                        # leave-two-days-out: the gap must stay positive without its best 2 days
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


def beta(y, x):
    """OLS slope of y on x (0 when x doesn't move)."""
    y, x = np.asarray(y, float), np.asarray(x, float)
    if len(x) < 2:
        return 0.0
    vx = float(((x - x.mean()) ** 2).sum())
    return float(((x - x.mean()) * (y - y.mean())).sum() / vx) if vx > 0 else 0.0


def t_sf(t, df):
    """One-sided Student-t tail P(T ≥ t) by numerical integration of the density (numpy only, no scipy)."""
    if df < 1:
        return 1.0
    x = np.linspace(abs(t), abs(t) + 400.0, 400001)
    c = math.exp(math.lgamma((df + 1) / 2) - math.lgamma(df / 2)) / math.sqrt(df * math.pi)
    tail = float(np.trapezoid(c * (1 + x * x / df) ** (-(df + 1) / 2), x))
    return tail if t >= 0 else 1.0 - tail


def series_stats(g):
    """Mean, sd, block-bootstrap 95% CI and P(mean > 0), and a one-sided p of "mean ≤ 0" (bp where relevant). The p is
    the larger of the centred block bootstrap (share of resampled means at least `mean` above the observed one) and a
    one-sided t-test: on 20-60 sessions the bootstrap alone can understate the spread, and the t-test alone ignores
    autocorrelation, so neither is allowed to make the evidence look stronger than the other says."""
    bs = RULES["bootstrap"]
    boots = block_bootstrap_means(g, bs["n"], bs["block"], bs["seed"])
    lo, hi = np.percentile(boots, [2.5, 97.5])
    mean, sd = float(g.mean()), float(g.std(ddof=1)) if len(g) > 1 else 0.0
    if mean <= 0 or len(g) < 2:
        p = 1.0
    else:
        p_boot = float((1 + ((boots - mean) >= mean).sum()) / (1 + len(boots)))
        p_t = t_sf(mean / (sd / math.sqrt(len(g))), len(g) - 1) if sd > 0 else 0.0
        p = max(p_boot, p_t)
    return {"mean_bp": mean * 1e4, "sd_bp": sd * 1e4, "ci95_bp": [float(lo * 1e4), float(hi * 1e4)],
            "p_gt0": float((boots > 0).mean()), "p": p}


def adjusted(a, b, m):
    """(β_a, β_b, beta-adjusted gap series): gap − (β_a − β_b)·m with both betas fitted on these sessions."""
    ba, bb = beta(a, m), beta(b, m)
    return ba, bb, (a - b) - (ba - bb) * m


def gap_stats(a, b, m=None):
    """Daily gap a − b over shared sessions: raw, and beta-adjusted against the market series m (gap − β_gap·m, with
    β_gap = β_a − β_b fitted over the same sessions: the gap after matching the two books' market exposure).
    Leave-two-days-out: the best `drop_best` days of the adjusted gap are dropped, the betas refitted on the rest (a
    spike can bend the fit) and the adjusted mean recomputed."""
    keys = sorted(set(a) & set(b))
    if not keys:
        return {"sessions": 0}
    g = np.array([a[k] - b[k] for k in keys])
    out = {"sessions": len(keys), **series_stats(g)}
    mk = [k for k in keys if m and k in m]
    if len(mk) >= 3:
        mx, xa, xb = (np.array([d[k] for k in mk]) for d in (m, a, b))
        ba, bb, adj = adjusted(xa, xb, mx)
        out["adj"] = {"sessions": len(mk), "beta_a": ba, "beta_b": bb, "beta_gap": ba - bb, **series_stats(adj)}
        k = RULES["drop_best"]
        if len(mk) > k + 2:
            keep = np.sort(np.argsort(adj)[:-k])
            out["adj"]["drop_best_mean_bp"] = float(adjusted(xa[keep], xb[keep], mx[keep])[2].mean() * 1e4)
    return out


def holm(ps):
    """Holm–Bonferroni adjusted p-values (same order as ps): sort ascending, p_adj(i) = max over j ≤ i of
    min(1, (m − j)·p(j)). A hypothesis is rejected at family level α iff its adjusted p ≤ α."""
    m = len(ps)
    order = sorted(range(m), key=lambda i: ps[i])
    out, run = [1.0] * m, 0.0
    for j, i in enumerate(order):
        run = max(run, min(1.0, (m - j) * ps[i]))
        out[i] = run
    return out


def needed_sessions(mean, sd, alpha, power=None):
    """Sessions for a one-sided test at level alpha to detect `mean` with `power` given the gap's daily sd (normal
    approximation, ignores autocorrelation). None when the effect isn't positive (no amount of data helps)."""
    power = RULES["power"] if power is None else power
    if mean is None or mean <= 0 or not np.isfinite(sd):
        return None
    if sd == 0:
        return 2
    z = NormalDist().inv_cdf(1 - alpha) + NormalDist().inv_cdf(power)
    return max(2, int(math.ceil((z * sd / mean) ** 2)))


def book_metrics(days, keys, rets, trades_total=None):
    r = np.array([rets[k] for k in keys if k in rets])
    if len(r) == 0:
        return {"sessions": 0}
    total = float(np.prod(1 + r) - 1)
    sharpe = float(r.mean() / r.std(ddof=1) * math.sqrt(252)) if len(r) > 1 and r.std(ddof=1) > 0 else None
    out = {"sessions": int(len(r)), "total_pct": total * 100, "mean_bp": float(r.mean() * 1e4),
           "sharpe": sharpe, "max_dd_pct": max_drawdown(days, keys) * 100}
    if trades_total is not None and len(r):
        out["trades"] = int(trades_total)
        out["trades_per_day"] = trades_total / len(r)
    return out


# ---------------------------------------------------------------- the rule --------------
def own_baselines(kind, status):
    """{book: its same-policy random}: books_meta `baseline` from the status payload, else RULES' fallback."""
    out = dict(RULES[kind].get("own_baseline", {}))
    for m in (status or {}).get("books_meta") or []:
        if isinstance(m, dict) and m.get("key") and m.get("baseline"):
            out[m["key"]] = m["baseline"]
    return out


def evaluate(kind, points, status, now=None):
    cfg = RULES[kind]
    by, keys = sessions(points, kind, now)
    rets = {b: daily_returns(by[b], keys) for b in by}
    trades = trades_by_book(kind, status, keys)
    metrics = {b: book_metrics(by[b], keys, rets[b], trades.get(b)) for b in by}
    live, rnd, mkt = cfg["live"], cfg["random"], rets.get(cfg["market"])
    own = own_baselines(kind, status)
    baselines = set(cfg["baselines"]) | set(own.values())
    challengers = sorted(b for b in by if b != live and b not in baselines)
    verdicts = []
    # The live book itself vs random: does the current strategy show skill? (Informational.)
    if live in rets and rnd in rets:
        verdicts.append({"book": live, "role": "live", "vs_random": gap_stats(rets[live], rets[rnd], mkt)})
    judged = []
    for c in challengers:
        base = own.get(c, rnd)
        v = {"book": c, "role": "challenger", "baseline": base}
        if c in cfg.get("model_files", {}):
            v["model_file"] = cfg["model_files"][c]   # informational: this script never copies it
        v["vs_live"] = gap_stats(rets[c], rets.get(live, {}), mkt)
        v["vs_baseline"] = gap_stats(rets[c], rets.get(base, {}), mkt)
        # Intersection–union: the challenger must beat both, so its p is the larger of the two beta-adjusted p's.
        v["p"] = max(v["vs_live"].get("adj", {}).get("p", 1.0), v["vs_baseline"].get("adj", {}).get("p", 1.0))
        judged.append(v)
    for v, pa in zip(judged, holm([v["p"] for v in judged])):
        v["p_holm"] = pa
        v["verdict"], v["checks"], v["power_note"] = decide(kind, v, metrics, len(judged))
        v["reasons"] = [c["why"] for c in v["checks"] if c["ok"] is False]
        verdicts.append(v)
    return {"kind": kind, "rules_version": RULES["version"], "complete_sessions": len(keys),
            "min_sessions": cfg["min_sessions"], "judged": len(judged), "alpha": RULES["alpha"],
            "books": metrics, "verdicts": verdicts}


def decide(kind, v, metrics, judged):
    """(verdict, checks, power note). One check per rule, each {"check", "ok" (True/False, None = not checkable),
    "why"}. PROMOTE only if no check fails; REJECT when there's enough data and the beta-adjusted gap vs live or vs
    the baseline is ≤ 0; otherwise WAIT."""
    cfg, c, a = RULES[kind], v["book"], RULES["alpha"]
    checks = []

    def add(name, ok, why):
        checks.append({"check": name, "ok": ok, "why": why})

    n = min(v["vs_live"].get("sessions", 0), v["vs_baseline"].get("sessions", 0))
    enough = n >= cfg["min_sessions"]
    add("sessions", enough, f"{n}/{cfg['min_sessions']} complete sessions" + ("" if enough else f": {cfg['min_sessions'] - n} more needed"))
    tr = metrics.get(c, {}).get("trades")
    if tr is None:
        add("trades", False, f"trade count unknown (need at least {cfg['min_trades']})")
    else:
        add("trades", tr >= cfg["min_trades"], f"{tr} trades" + (f" (need at least {cfg['min_trades']})" if tr < cfg["min_trades"] else ""))
    adjs = {}
    for name, ref, g in (("live", cfg["live"], v["vs_live"]), ("baseline", v["baseline"], v["vs_baseline"])):
        label = f"vs {name} ({ref})"
        if not g.get("sessions"):
            add(f"beats {name}", False, f"{label}: no overlapping sessions")
            continue
        if "adj" not in g:
            add(f"beats {name}", False, f"{label}: no {cfg['market']} series to match beta, so the gap can't be beta-adjusted")
            continue
        j = adjs[name] = g["adj"]
        txt = (f"{label}: {j['mean_bp']:+.1f} bp/day after matching beta (raw {g['mean_bp']:+.1f}; beta "
               f"{j['beta_a']:.2f} vs {j['beta_b']:.2f}), p {j['p']:.3f}")
        if j["mean_bp"] <= 0:
            add(f"beats {name}", False, txt + ": not ahead once market exposure is matched")
        else:
            add(f"beats {name}", j["p"] <= a, txt + ("" if j["p"] <= a else f" > {a:.2f}: could be luck"))
    add("multiple testing", v["p_holm"] <= a,
        f"{judged} challenger(s) judged together; Holm-adjusted p {v['p_holm']:.3f} " + ("≤" if v["p_holm"] <= a else ">") + f" {a:.2f}")
    k = RULES["drop_best"]
    drops = {nm: j.get("drop_best_mean_bp") for nm, j in adjs.items()}
    if len(drops) < 2 or any(d is None for d in drops.values()):
        add("not a few lucky days", False, f"can't drop the best {k} days yet (needs both beta-adjusted gaps)")
    else:
        ok = all(d > 0 for d in drops.values())
        add("not a few lucky days", ok, f"without its best {k} days the beta-adjusted gap is {drops['live']:+.1f} bp/day vs live, "
            f"{drops['baseline']:+.1f} vs baseline" + ("" if ok else f": the edge comes from ≤{k} days"
                                                         if all(j["mean_bp"] > 0 for j in adjs.values()) else ": no edge to begin with"))
    live = cfg["live"]
    if metrics.get(c, {}).get("sessions") and metrics.get(live, {}).get("sessions"):
        dd_c, dd_l = metrics[c]["max_dd_pct"] / 100, metrics[live]["max_dd_pct"] / 100
        ok = dd_c >= dd_l - RULES["max_dd_slack"]
        add("drawdown", ok, f"max drawdown {dd_c*100:.2f}% vs live {dd_l*100:.2f}%"
            + ("" if ok else f": worse by more than {RULES['max_dd_slack']*100:.0f} pp"))
    exp = RULES["expected_trades_per_day"].get(c)
    tpd = metrics.get(c, {}).get("trades_per_day")
    if exp and tpd is not None:
        ok = abs(tpd - exp) / exp <= RULES["behaviour_tolerance"]
        add("behaviour", ok, f"{tpd:.1f} trades/day vs backtest {exp:.1f}" + ("" if ok else ": behaviour mismatch"))
    else:
        add("behaviour", None, "unchecked (no backtest expectation or trade counts)")

    # Power: at the observed beta-adjusted effect and gap volatility, sessions for 80% power at the strictest Holm
    # level (α / number judged). The binding comparison (live or baseline) is the one that needs more.
    need, why = None, None
    for nm, j in adjs.items():
        s = needed_sessions(j["mean_bp"], j["sd_bp"], a / max(1, judged))
        if s is None:
            need, why = None, nm
            break
        need = max(need or 0, s)
    if adjs and why is None and need is not None:
        more = max(0, need - n)
        note = (f"at this effect size you'd need about {more} more sessions ({need} in all) for {RULES['power']:.0%} power"
                if more else f"{n} sessions is already enough for {RULES['power']:.0%} power at this effect size")
    elif why:
        note = f"the beta-adjusted gap vs {why} isn't positive, so more sessions won't help at this effect size"
    else:
        note = "no beta-adjusted gap yet, so power can't be estimated"

    failed = [x for x in checks if x["ok"] is False]
    if not failed:
        verdict = "PROMOTE"
    elif enough and any(j["mean_bp"] <= 0 for j in adjs.values()):
        verdict = "REJECT"
    else:
        verdict = "WAIT"
    return verdict, checks, note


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


def gap_line(name, s):
    """'vs live: raw +5.6 bp/day (95% ..) P>0 0.99 | beta-adj +0.2 bp/day p 0.450 (β 1.00 vs 0.30) n=40'."""
    if not s.get("sessions"):
        return f"{name}: n/a"
    out = f"{name}: raw {s['mean_bp']:+.1f} bp/day (95% {s['ci95_bp'][0]:+.1f}..{s['ci95_bp'][1]:+.1f}) P>0 {s['p_gt0']:.2f}"
    j = s.get("adj")
    out += (f" | beta-adj {j['mean_bp']:+.1f} bp/day p {j['p']:.3f} (β {j['beta_a']:.2f} vs {j['beta_b']:.2f})" if j
            else " | beta-adj n/a (no market series)")
    return out + f" n={s['sessions']}"


def print_report(res):
    print(f"\n{res['kind'].upper()} · rules {res['rules_version']} · complete sessions: {res['complete_sessions']}")
    print(f"  {'book':<15}{'sess':>5}{'total%':>9}{'mean bp':>9}{'sharpe':>8}{'maxDD%':>8}{'trades':>8}{'trades/d':>9}")
    for b, m in sorted(res["books"].items()):
        if not m.get("sessions"):
            print(f"  {b:<15}{0:>5}   (no complete sessions)")
            continue
        print(f"  {b:<15}{m['sessions']:>5}{m['total_pct']:>9.2f}{m['mean_bp']:>9.1f}{fmt(m['sharpe'], '8.2f', '       —')}"
              f"{m['max_dd_pct']:>8.2f}{fmt(m.get('trades'), '8d', '       —')}{fmt(m.get('trades_per_day'), '9.1f', '        —')}")
    if res.get("judged"):
        print(f"  {res['judged']} challenger(s) judged together: p-values Holm-corrected at family α {res['alpha']:.2f}")
    for v in res["verdicts"]:
        if v["role"] == "live":
            print(f"  LIVE {v['book']}: {gap_line('vs random', v['vs_random'])}")
            continue
        print(f"  {v['verdict']:<8}{v['book']}")
        print(f"           {gap_line('vs live', v['vs_live'])}")
        print(f"           {gap_line('vs ' + v['baseline'], v['vs_baseline'])}")
        for ch in v["checks"]:
            mark = {True: "ok  ", False: "FAIL", None: "--  "}[ch["ok"]]
            print(f"           {mark} {ch['check']}: {ch['why']}")
        print(f"           · power: {v['power_note']}")
        if v["verdict"] == "PROMOTE" and v.get("model_file"):
            print(f"           → proposal only: copy {v['model_file']} over models/day-active.json after you confirm")
    if not any(v["role"] == "challenger" for v in res["verdicts"]):
        print("  no challenger books yet → nothing to promote (KEEP live)")
    print("  (Read-only: a PROMOTE verdict only suggests a swap. Nothing changes without your OK.)")


# ---------------------------------------------------------------- synthetic data --------
def points_from_returns(rets, start=dt.date(2026, 1, 5)):
    """Equity points for complete stock sessions from explicit daily returns: {book: [r_1, r_2, ...]} (equal lengths).
    Each session has a 09:45 point (the previous close) and a 15:50 point (the new close)."""
    pts, day, eq = [], start, {b: 100000.0 for b in rets}
    n, i = len(next(iter(rets.values()))), 0
    while i < n:
        if day.weekday() < 5:
            o = dt.datetime.combine(day, dt.time(9, 45), ET).astimezone(dt.timezone.utc)
            c = dt.datetime.combine(day, dt.time(15, 50), ET).astimezone(dt.timezone.utc)
            for b, r in rets.items():
                pts.append({"t": o.isoformat(), "s": b, "e": eq[b]})
                eq[b] *= 1 + float(r[i])
                pts.append({"t": c.isoformat(), "s": b, "e": eq[b]})
            i += 1
        day += dt.timedelta(days=1)
    return pts


def synthetic(n_days, books, seed=1, market=("benchmark", 0.0003, 0.008)):
    """Stock-session equity points; books = {name: (mean daily return, sd) or (mean, sd, beta)}. Each book's return
    is mean + beta·(market − its mean) + idiosyncratic noise; the market book is the SPY stand-in."""
    rng = np.random.default_rng(seed)
    mname, mmu, msd = market
    mk = rng.normal(mmu, msd, n_days)
    rets = {mname: mk} if mname not in books else {}
    for b, spec in books.items():
        mu, sd, be = (spec + (0.0,))[:3]
        rets[b] = mk if b == mname else mu + be * (mk - mmu) + rng.normal(0, sd, n_days)
    return points_from_returns(rets)


def status_with_trades(books, trades=200):
    return {"portfolios": {b: {"trades": trades} for b in books}}


def selftest():
    books = {"ml": (0.0, 0.004), "random": (-0.0002, 0.004),
             "better": (0.0040, 0.003), "equal": (0.0, 0.004), "worse": (-0.0030, 0.004),
             "challenger": (0.0, 0.004), "challenger_cal": (0.0040, 0.003), "swing_random": (0.0040, 0.003)}
    st = status_with_trades(books)
    res = evaluate("stocks", synthetic(40, books), st)
    v = {x["book"]: x for x in res["verdicts"] if x["role"] == "challenger"}
    checks = {
        "both model challengers judged, with their files": v["challenger"].get("model_file") == "models/day-challenger.json"
            and v["challenger_cal"].get("model_file") == "models/day-challenger-cal.json",
        "calendar challenger clearly better → PROMOTE (proposal only)": v["challenger_cal"]["verdict"] == "PROMOTE",
        "strategy books carry no model file": "model_file" not in v["better"],
        "clearly better → PROMOTE": v["better"]["verdict"] == "PROMOTE",
        "equal → not PROMOTE": v["equal"]["verdict"] != "PROMOTE",
        "worse → REJECT, more data won't help": v["worse"]["verdict"] == "REJECT" and "won't help" in v["worse"]["power_note"],
        "baselines are never challengers": not ({"random", "benchmark", "swing_random"} & set(v)),
        "five challengers judged together": res["judged"] == 5,
    }
    short = evaluate("stocks", synthetic(10, books), st)
    vb = next(x for x in short["verdicts"] if x["book"] == "better")
    checks["too few sessions → WAIT"] = vb["verdict"] == "WAIT" and any("more needed" in r for r in vb["reasons"])
    # A large drawdown blocks promotion even with a positive gap.
    dd_books = {"ml": (0.0, 0.002), "random": (0.0, 0.002), "volatile": (0.004, 0.03)}
    vv = next(x for x in evaluate("stocks", synthetic(60, dd_books, seed=3), status_with_trades(dd_books))["verdicts"] if x["book"] == "volatile")
    checks["big drawdown blocks promotion"] = vv["verdict"] != "PROMOTE" and any("drawdown" in r for r in vv["reasons"])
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
