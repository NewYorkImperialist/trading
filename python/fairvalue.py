"""Short-horizon fair-value models: feature construction, ridge / stump fits, metrics, JSON export. Research only.

Imported by python/research_fairvalue.py (experiments) and tests/test_fairvalue.py (no-look-ahead checks). numpy only.
The exact formulas Rust must reproduce are in docs/fair-value-models.md; keep the two in sync.

Conventions
  * Every feature at decision time g uses only records with timestamp <= g (minus an optional availability delay):
    books via as-of lookup (last snapshot with t <= g), trades/venue prints via half-open windows (g - w, g].
  * Prices are turned into basis points of the current reference mid m(g): dev = (x - m) / m * 1e4.
  * Targets: y_h(g) = (m_true(g + h) - m(g)) / m(g) * 1e4, the only place future data is read.
  * Models: z = clip((x - mean) / std, -5, 5); yhat_bp = coef[0] + coef[1:] . z (coef[0] fixed at 0: no drift);
    fair = m * (1 + yhat_bp / 1e4).
"""
import json
import numpy as np

ZCLIP = 5.0


# ------------------------------------------------------------------ lookups
def asof(ts, g, delay=0.0):
    """Index of the last ts[k] <= g - delay (−1 if none). ts sorted ascending."""
    return np.searchsorted(ts, np.asarray(g, float) - delay, side="right") - 1


def window_sum(ts, cs, g, w, delay=0.0):
    """Sum over records with ts in (g - delay - w, g - delay]; cs = cumulative sum with a leading 0 (len(ts) + 1)."""
    hi = np.searchsorted(ts, g - delay, side="right")
    lo = np.searchsorted(ts, g - delay - w, side="right")
    return cs[hi] - cs[lo]


def csum(x):
    return np.concatenate([[0.0], np.cumsum(x, dtype=float)])


def bp(x, m):
    return (x - m) / m * 1e4


def ratio(a, b):
    s = a + b
    return np.where(s > 0, (a - b) / np.where(s > 0, s, 1.0), 0.0)


# ------------------------------------------------------------------ book features (one row per snapshot)
def book_features(bp_, bq, ap, aq, depths=(1, 3, 5, 10)):
    """bp_/bq/ap/aq: (n, L) best-first levels (missing levels: qty 0). Returns dict of (n,) arrays.
    mid, spread_bp, micro1_bp, wmid{k}_bp, imb{k}."""
    b1, a1, qb1, qa1 = bp_[:, 0], ap[:, 0], bq[:, 0], aq[:, 0]
    m = (b1 + a1) / 2
    out = {"mid": m, "spread_bp": (a1 - b1) / m * 1e4}
    w = qb1 + qa1
    micro = np.where(w > 0, (b1 * qa1 + a1 * qb1) / np.where(w > 0, w, 1), m)
    out["micro1_bp"] = bp(micro, m)
    L = bq.shape[1]
    for k in depths:
        k = min(k, L)
        Qb, Qa = bq[:, :k].sum(1), aq[:, :k].sum(1)
        out[f"imb{k}"] = ratio(Qb, Qa)
        if k > 1:
            vb = np.where(Qb > 0, (bp_[:, :k] * bq[:, :k]).sum(1) / np.where(Qb > 0, Qb, 1), b1)
            va = np.where(Qa > 0, (ap[:, :k] * aq[:, :k]).sum(1) / np.where(Qa > 0, Qa, 1), a1)
            wm = np.where(Qb + Qa > 0, (vb * Qa + va * Qb) / np.where(Qb + Qa > 0, Qb + Qa, 1), m)
            out[f"wmid{k}_bp"] = bp(wm, m)
    return out


def ofi_events(b1, qb1, a1, qa1):
    """Cont–Kukanov–Stoikov order-flow imbalance between consecutive L1 states (first row 0)."""
    e = np.zeros(len(b1))
    pb, pqb, pa, pqa = b1[:-1], qb1[:-1], a1[:-1], qa1[:-1]
    cb, cqb, ca, cqa = b1[1:], qb1[1:], a1[1:], qa1[1:]
    e[1:] = (cb >= pb) * cqb - (cb <= pb) * pqb - (ca <= pa) * cqa + (ca >= pa) * pqa
    return e


def past_return_bp(ts, m, g, lag):
    """(m(g) - m(g - lag)) / m(g - lag) * 1e4 with as-of mids; 0 when g - lag precedes the data."""
    i, j = asof(ts, g), asof(ts, g - lag)
    ok = (i >= 0) & (j >= 0)
    mi, mj = m[np.maximum(i, 0)], m[np.maximum(j, 0)]
    return np.where(ok, (mi - mj) / mj * 1e4, 0.0)


def realized_vol_bp(ts, m, g, window, step=1000.0):
    """sqrt(mean squared `step` returns in bp over (g - window, g]), sampled on a step grid ending at g (as-of mids)."""
    k = int(window // step)
    acc = np.zeros(len(g))
    for j in range(k):
        acc += past_return_bp(ts, m, g - j * step, step) ** 2
    return np.sqrt(acc / k)


def trade_flow(tt, tq, tside, g, windows, delay=0.0, prefix="tfi"):
    """Taker-flow imbalance (B - S) / (B + S) and signed volume B - S over (g - delay - w, g - delay]."""
    cb, cs = csum(np.where(tside > 0, tq, 0.0)), csum(np.where(tside < 0, tq, 0.0))
    out = {}
    for w in windows:
        B, S = window_sum(tt, cb, g, w, delay), window_sum(tt, cs, g, w, delay)
        out[f"{prefix}{int(w // 1000)}"] = ratio(B, S)
        out[f"{prefix}sv{int(w // 1000)}"] = B - S
    return out


def last_print_bp(tt, tp, g, m, max_age, delay=0.0):
    i = asof(tt, g, delay)
    ok = (i >= 0) & ((g - delay) - tt[np.maximum(i, 0)] <= max_age)
    return np.where(ok, bp(tp[np.maximum(i, 0)], m), 0.0)


def ewma_basis(x, ok, alpha):
    """Sequential EWMA of x where ok (starts at the first ok value; holds while not ok). Causal by construction."""
    out = np.zeros(len(x))
    b, have = 0.0, False
    for i in range(len(x)):
        if ok[i]:
            b = x[i] if not have else b + alpha * (x[i] - b)
            have = True
        out[i] = b if have else np.nan
    return out


# ------------------------------------------------------------------ models
def zfit(X):
    mean = X.mean(0)
    std = X.std(0)
    std = np.where(std > 1e-12, std, 1.0)
    return mean, std


def zapply(X, mean, std):
    return np.clip((X - mean) / std, -ZCLIP, ZCLIP)


def ridge_fit(X, y, lam):
    mean, std = zfit(X)
    z = zapply(X, mean, std)
    w = np.linalg.solve(z.T @ z + lam * len(z) * np.eye(z.shape[1]), z.T @ y)
    return {"mean": mean, "std": std, "coef": np.concatenate([[0.0], w]), "ridge": lam}


def ridge_predict(model, X):
    z = zapply(X, np.asarray(model["mean"]), np.asarray(model["std"]))
    c = np.asarray(model["coef"])
    return c[0] + z @ c[1:]


def ridge_cv(X, y, lams=(1e-4, 1e-3, 1e-2, 0.03, 0.1, 0.3, 1.0), val_frac=0.25):
    """Pick lambda on the last `val_frac` of the (time-ordered) training rows by validation MSE, refit on all."""
    n = len(y)
    k = int(n * (1 - val_frac))
    best = None
    for lam in lams:
        m = ridge_fit(X[:k], y[:k], lam)
        e = np.mean((y[k:] - ridge_predict(m, X[k:])) ** 2)
        if best is None or e < best[0]:
            best = (e, lam)
    return ridge_fit(X, y, best[1])


def stumps_fit(X, y, rounds=400, lr=0.05, bins=16, val_frac=0.25, min_leaf=200):
    """Gradient-boosted depth-1 trees on z-scored features (thresholds at training quantiles); rounds chosen by
    validation MSE on the last `val_frac` of rows, then refit on all rows with that many rounds."""
    def fit(Xa, ya, R):
        mean, std = zfit(Xa)
        z = zapply(Xa, mean, std)
        F = z.shape[1]
        qs = [np.unique(np.quantile(z[:, j], np.linspace(0, 1, bins + 1)[1:-1])) for j in range(F)]
        codes = [np.searchsorted(q, z[:, j], side="left") for j, q in enumerate(qs)]  # bin c: z <= q[c] for c < len(q)
        cnt = [np.cumsum(np.bincount(c, minlength=len(q) + 1))[:-1] for c, q in zip(codes, qs)]
        r = ya.astype(float).copy()
        n, trees = len(r), []
        for _ in range(R):
            tot, best = r.sum(), None
            for j in range(F):
                if not len(qs[j]):
                    continue
                sl = np.cumsum(np.bincount(codes[j], weights=r, minlength=len(qs[j]) + 1))[:-1]
                nl = cnt[j]
                ok = (nl >= min_leaf) & (n - nl >= min_leaf)
                if not ok.any():
                    continue
                gain = np.where(ok, sl * sl / np.maximum(nl, 1) + (tot - sl) ** 2 / np.maximum(n - nl, 1), -np.inf)
                c = int(np.argmax(gain))
                if best is None or gain[c] > best[0]:
                    best = (gain[c], j, c, sl[c] / nl[c], (tot - sl[c]) / (n - nl[c]))
            if best is None:
                break
            _, j, c, vl, vr = best
            left = codes[j] <= c
            r -= lr * np.where(left, vl, vr)
            trees.append((int(j), float(qs[j][c]), float(lr * vl), float(lr * vr)))
        return {"mean": mean, "std": std, "trees": trees}
    n = len(y)
    k = int(n * (1 - val_frac))
    m = fit(X[:k], y[:k], rounds)
    zv = zapply(X[k:], m["mean"], m["std"])
    pred, errs = np.zeros(n - k), []
    for j, thr, vl, vr in m["trees"]:
        pred += np.where(zv[:, j] <= thr, vl, vr)
        errs.append(np.mean((y[k:] - pred) ** 2))
    R = int(np.argmin(errs)) + 1 if errs and min(errs) < np.mean(y[k:] ** 2) else 0
    return fit(X, y, R) if R else {"mean": m["mean"], "std": m["std"], "trees": []}


def stumps_predict(model, X):
    z = zapply(X, np.asarray(model["mean"]), np.asarray(model["std"]))
    out = np.zeros(len(X))
    for j, thr, vl, vr in model["trees"]:
        out += np.where(z[:, j] <= thr, vl, vr)
    return out


# ------------------------------------------------------------------ metrics
def metrics(y, yhat):
    """R² vs the zero forecast (= plain mid), Pearson IC, directional hit rate on rows where both are non-zero."""
    y, yhat = np.asarray(y, float), np.asarray(yhat, float)
    ok = np.isfinite(y) & np.isfinite(yhat)
    y, yhat = y[ok], yhat[ok]
    sst = np.sum(y * y)
    r2 = 1 - np.sum((y - yhat) ** 2) / sst if sst > 0 else float("nan")
    ic = float(np.corrcoef(y, yhat)[0, 1]) if np.std(yhat) > 0 and np.std(y) > 0 else float("nan")
    nz = (y != 0) & (yhat != 0)
    hit = float(np.mean(np.sign(y[nz]) == np.sign(yhat[nz]))) if nz.any() else float("nan")
    return {"n": int(len(y)), "r2": float(r2), "ic": ic, "hit": hit, "coverage": float(nz.mean()) if len(y) else 0.0}


def scaled(y_tr, b_tr, b_te):
    """OLS slope (no intercept) of y on a baseline signal, fit on train: gives a raw baseline its best scale."""
    d = np.sum(b_tr * b_tr)
    return b_te * (np.sum(b_tr * y_tr) / d if d > 0 else 0.0)


# ------------------------------------------------------------------ export
def export(path, *, version, market, features, horizons, models, extra=None):
    """models: {horizon_s: ridge model}. Small JSON, same layout as models/day-active.json (mean/std/coef)."""
    out = {"protocol": 1, "kind": "fair_value", "version": version, "market": market, "features": list(features),
           "zclip": ZCLIP, "target": "bp change of the reference mid over horizon_s; fair = mid * (1 + yhat_bp / 1e4)",
           "horizons": {}}
    for h in horizons:
        m = models[h]
        out["horizons"][str(h)] = {"horizon_s": h, "mean": np.asarray(m["mean"]).tolist(), "std": np.asarray(m["std"]).tolist(),
                                   "coef": np.asarray(m["coef"]).tolist(), "ridge": m["ridge"]}
    out.update(extra or {})
    with open(path, "w") as fh:
        json.dump(out, fh, indent=1)
    return out
