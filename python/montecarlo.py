"""Monte Carlo tools: skill-vs-luck permutation tests, bootstrap outcome cones, live-vs-random comparison.

Pure numpy functions plus a small CLI:
  python python/montecarlo.py selftest
  python python/montecarlo.py backtest [--data data/intraday_4y.json] [--n 2000]
  python python/montecarlo.py cone --returns FILE.json   (JSON list of daily returns, or {"daily": [...]})
"""
import argparse, json, pathlib, sys
from zoneinfo import ZoneInfo
import numpy as np

ROOT = pathlib.Path(__file__).resolve().parents[1]
ET = ZoneInfo("America/New_York")


# Policy and permutation test
def policy_pnl(scores, returns, session, k_long=5, k_short=0, weight=0.10, cost_bp=5.0, threshold=None, counts=None, rng=None):
    """Daily returns of a slot-by-slot top-k policy.

    scores, returns: (n_slots, n_symbols); NaN = symbol unavailable in that slot. `returns` is the forward return of
    holding from this slot's entry to its exit (non-overlapping holds). session: (n_slots,) int session index.
    Each pick is entered and exited within its slot, paying cost_bp on both sides, at `weight` of equity.
    With `counts` (n_slots, 2) and `rng`, picks that many available symbols at random instead (the null).
    Returns (daily_returns, counts) where counts are the (long, short) picks per slot actually used.
    """
    n_slots, n_sym = scores.shape
    avail = ~np.isnan(scores) & ~np.isnan(returns)
    r = np.where(avail, returns, 0.0)
    c = cost_bp / 1e4
    if rng is None:
        s = np.where(avail, scores, np.nan)
        order_desc = np.argsort(np.where(avail, -s, np.inf), axis=1)
        rank_desc = np.empty_like(order_desc); np.put_along_axis(rank_desc, order_desc, np.arange(n_sym)[None, :].repeat(n_slots, 0), 1)
        order_asc = np.argsort(np.where(avail, s, np.inf), axis=1)
        rank_asc = np.empty_like(order_asc); np.put_along_axis(rank_asc, order_asc, np.arange(n_sym)[None, :].repeat(n_slots, 0), 1)
        long_ok = avail & (rank_desc < k_long)
        short_ok = avail & (rank_asc < k_short)
        if threshold is not None:
            long_ok &= s > threshold
            short_ok &= s < -threshold
        short_ok &= ~long_ok
        counts = np.column_stack([long_ok.sum(1), short_ok.sum(1)])
    else:
        u = np.where(avail, rng.random(scores.shape), np.inf)
        rk = np.argsort(np.argsort(u, axis=1), axis=1)
        long_ok = avail & (rk < counts[:, :1])
        short_ok = avail & (rk >= counts[:, :1]) & (rk < counts[:, :1] + counts[:, 1:2])
    slot_ret = weight * ((r - 2 * c) * long_ok + (-r - 2 * c) * short_ok).sum(1)
    daily = np.bincount(session, weights=slot_ret, minlength=session.max() + 1)
    return daily, counts


def _stats(daily):
    curve = np.cumprod(1 + daily)
    sd = daily.std()
    return {"total_return_pct": float((curve[-1] - 1) * 100), "daily_mean_bp": float(daily.mean() * 1e4),
            "sharpe": float(daily.mean() / sd * np.sqrt(252)) if sd > 0 else 0.0,
            "max_drawdown_pct": float((curve / np.maximum.accumulate(curve) - 1).min() * 100)}


def permutation_test(scores, returns, session, n=2000, seed=0, **policy):
    """Shuffle scores across symbols within each slot (same pick counts and timing) and recompute the policy's
    after-cost P&L. p = P(random total ≥ observed total), with the +1 correction."""
    obs, counts = policy_pnl(scores, returns, session, **policy)
    rng = np.random.default_rng(seed)
    null = np.array([policy_pnl(scores, returns, session, counts=counts, rng=rng, **policy)[0].sum() for _ in range(n)])
    o = float(obs.sum())
    return {"observed": _stats(obs), "observed_sum_bp": o * 1e4, "null_mean_sum_bp": float(null.mean() * 1e4),
            "null_p5_p50_p95_sum_bp": [float(x * 1e4) for x in np.percentile(null, [5, 50, 95])],
            "p_value": float((1 + (null >= o).sum()) / (n + 1)), "permutations": n, "sessions": int(len(obs)),
            "picks_per_slot": float(counts.sum(1).mean())}


# Bootstrap outcome cone
def _stationary_indices(n_obs, length, block, rng, n_paths):
    """Politis-Romano stationary bootstrap indices, shape (n_paths, length)."""
    idx = np.empty((n_paths, length), int)
    idx[:, 0] = rng.integers(0, n_obs, n_paths)
    restart = rng.random((n_paths, length)) < 1.0 / max(block, 1)
    fresh = rng.integers(0, n_obs, (n_paths, length))
    for t in range(1, length):
        idx[:, t] = np.where(restart[:, t], fresh[:, t], (idx[:, t - 1] + 1) % n_obs)
    return idx


def bootstrap_cone(daily_returns, horizon_days=(5, 20, 60), n=5000, block=5, seed=0):
    """Percentile bands (5/25/50/75/95) of cumulative equity multiple for each horizon, plus P(below start)."""
    d = np.asarray(daily_returns, float)
    d = d[np.isfinite(d)]
    if len(d) < 2:
        raise ValueError("Need at least 2 daily returns")
    rng = np.random.default_rng(seed)
    H = max(horizon_days)
    paths = np.cumprod(1 + d[_stationary_indices(len(d), H, block, rng, n)], axis=1)
    out = {"n_paths": n, "block": block, "history_days": int(len(d)), "horizons": {}}
    for h in horizon_days:
        end = paths[:, h - 1]
        out["horizons"][str(h)] = {"p5": float(np.percentile(end, 5)), "p25": float(np.percentile(end, 25)),
                                   "p50": float(np.percentile(end, 50)), "p75": float(np.percentile(end, 75)),
                                   "p95": float(np.percentile(end, 95)), "prob_below_start": float((end < 1).mean())}
    out["band"] = {q: [float(x) for x in np.percentile(paths, q, axis=0)] for q in (5, 25, 50, 75, 95)}
    return out


# Live book vs random shadow book
def _daily_from_snapshots(points, strategy):
    """Last equity per ET date for one strategy → daily returns (first day vs its first snapshot)."""
    import datetime as dt
    rows = sorted((p["t"], float(p["e"])) for p in points if p.get("s") == strategy)
    by_day = {}
    for t, e in rows:
        day = dt.datetime.fromisoformat(t.replace("Z", "+00:00")).astimezone(ET).date().isoformat()
        by_day.setdefault(day, []).append(e)
    days = sorted(by_day)
    out, prev = {}, None
    for d in days:
        start = prev if prev is not None else by_day[d][0]
        out[d] = by_day[d][-1] / start - 1 if start else 0.0
        prev = by_day[d][-1]
    return out


def live_vs_random(decisions=None, fills=None, snapshots=None, real="ml", shadow="random", n=5000, seed=0):
    """Daily gap (real − shadow) from equity snapshots shaped like /api/equity points {t, s, e}, with a bootstrap CI.
    decisions/fills are accepted for counts only (rows shaped like /api/status)."""
    a, b = _daily_from_snapshots(snapshots or [], real), _daily_from_snapshots(snapshots or [], shadow)
    days = sorted(set(a) & set(b))
    out = {"days": len(days), "decisions": len(decisions or []), "fills": len(fills or [])}
    if not days:
        return {**out, "note": "no overlapping days for both books yet"}
    gap = np.array([a[d] - b[d] for d in days])
    rng = np.random.default_rng(seed)
    boots = gap[rng.integers(0, len(gap), (n, len(gap)))].mean(1) if len(gap) > 1 else np.repeat(gap.mean(), n)
    lo, hi = np.percentile(boots, [2.5, 97.5])
    return {**out, "mean_gap_bp_per_day": float(gap.mean() * 1e4), "ci95_bp": [float(lo * 1e4), float(hi * 1e4)],
            "share_days_real_ahead": float((gap > 0).mean()), "cumulative_gap_pct": float((np.prod(1 + gap) - 1) * 100),
            "p_real_not_better": float((boots <= 0).mean())}


# Backtest on the live model's scores
def build_panel(data_path, model, start_date, hold_minutes=30, slot_minutes=30):
    """(scores, returns, session, dates, symbols) for decisions every `slot_minutes` from 09:45, entering at the
    next bar's open and exiting `hold_minutes` later, using intraday.py's features and the active model."""
    sys.path.insert(0, str(ROOT / "python"))
    import intraday
    obj = json.loads(pathlib.Path(data_path).read_text())
    dates, S, *_ = intraday.build(obj)
    dates = [d for d in dates if d >= start_date]
    symbols = sorted({s for d in dates for s in S[d]["syms"]})
    col = {s: j for j, s in enumerate(symbols)}
    sc_rows, rt_rows, sess = [], [], []
    for di, d in enumerate(dates):
        day = S[d]
        last = day["close"] - 10 - hold_minutes
        scored = {s: intraday.score(model, v["F"]) for s, v in day["syms"].items()}
        for T in range(15, last + 1, slot_minutes):
            srow, rrow = np.full(len(symbols), np.nan), np.full(len(symbols), np.nan)
            for s, v in day["syms"].items():
                k, e, x = v["at"].get(T - 5), v["at"].get(T), v["at"].get(T + hold_minutes)
                if k is None or e is None or x is None:
                    continue
                srow[col[s]] = scored[s][k]
                rrow[col[s]] = v["o"][x] / v["o"][e] - 1
            sc_rows.append(srow); rt_rows.append(rrow); sess.append(di)
    return np.array(sc_rows), np.array(rt_rows), np.array(sess), dates, symbols


def backtest(data_path, n):
    model = json.loads((ROOT / "models/day-active.json").read_text())
    start = model["test_range"][0][:10]  # out-of-sample for the active model
    scores, returns, session, dates, _ = build_panel(data_path, model, start)
    base = dict(k_long=5, weight=0.10, cost_bp=5.0)
    out = {"model": model["version"], "test_from": start, "test_to": dates[-1], "slots": int(len(scores))}
    out["top5_long_30min"] = permutation_test(scores, returns, session, n=n, seed=1, **base)
    out["top5_long_above_threshold"] = permutation_test(scores, returns, session, n=n, seed=2, threshold=model["threshold"], **base)
    out["top5_long_zero_cost"] = permutation_test(scores, returns, session, n=n, seed=3, k_long=5, weight=0.10, cost_bp=0.0)
    out["top5_long_short_30min"] = permutation_test(scores, returns, session, n=n, seed=4, k_short=5, **base)
    return out


# Self-test with synthetic data
def selftest():
    rng = np.random.default_rng(42)
    n_slots, n_sym = 2400, 30
    session = np.repeat(np.arange(200), 12)
    signal = rng.normal(size=(n_slots, n_sym))
    noise = rng.normal(scale=0.004, size=(n_slots, n_sym))
    results = {}
    for name, beta in [("no_edge", 0.0), ("real_edge", 0.0008)]:
        returns = beta * signal + noise
        sc = signal.copy(); sc[rng.random(sc.shape) < 0.05] = np.nan
        results[name] = permutation_test(sc, returns, session, n=500, seed=7, k_long=5, cost_bp=0.0)
    assert results["real_edge"]["p_value"] < 0.01, results["real_edge"]
    assert results["no_edge"]["p_value"] > 0.01, results["no_edge"]
    cone = bootstrap_cone(rng.normal(0.0005, 0.01, 250), n=2000, seed=1)
    h = cone["horizons"]["20"]
    assert h["p5"] < h["p50"] < h["p95"] and 0 <= h["prob_below_start"] <= 1
    t0 = np.datetime64("2026-10-05T14:00")
    snaps = []
    for day in range(30):
        for s, mu in [("ml", 0.002), ("random", 0.0)]:
            e = 100000 * np.prod(1 + np.full(day + 1, mu))
            snaps.append({"t": str(t0 + np.timedelta64(day, "D")) + ":00Z", "s": s, "e": e})
    lv = live_vs_random([], [], snaps)
    assert lv["days"] == 30 and lv["mean_gap_bp_per_day"] > 15 and lv["p_real_not_better"] < 0.05, lv
    empty = live_vs_random([], [], [])
    assert "note" in empty
    return {"permutation": {k: {"p_value": v["p_value"], "observed_sum_bp": round(v["observed_sum_bp"], 1),
                                "null_mean_sum_bp": round(v["null_mean_sum_bp"], 1)} for k, v in results.items()},
            "cone_20d": h, "live_vs_random": {k: lv[k] for k in ("days", "mean_gap_bp_per_day", "ci95_bp", "p_real_not_better")},
            "ok": True}


if __name__ == "__main__":
    p = argparse.ArgumentParser()
    p.add_argument("command", choices=["selftest", "backtest", "cone"])
    p.add_argument("--data", default=str(ROOT / "data/intraday_4y.json"))
    p.add_argument("--n", type=int, default=2000)
    p.add_argument("--returns")
    a = p.parse_args()
    if a.command == "selftest":
        print(json.dumps(selftest(), indent=2))
    elif a.command == "backtest":
        print(json.dumps(backtest(a.data, a.n), indent=2))
    else:
        raw = json.loads(pathlib.Path(a.returns).read_text())
        print(json.dumps(bootstrap_cone(raw["daily"] if isinstance(raw, dict) else raw)))
