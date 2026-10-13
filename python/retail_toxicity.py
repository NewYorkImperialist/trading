"""Danger (toxicity) model for real retail flow: how the NBBO midpoint moves after a retail fill, and the chance the
wholesaler's markout is worse than -X bps at +h seconds, from features known at fill time. Research only; numpy only.

Rows are retail prints from python/retail_flow.py caches (data/retail) (sub-penny TRF candidates signed with the BHJOS midpoint
rule, valid NBBO, printed at or inside the NBBO). Two linear models share one standardised feature vector:
- move: ridge regression of the signed midpoint move  y = sign * (mid_60s - mid_0) / mid_0  in bps (winsorised).
  Positive = the market moved toward the retail trader = adverse for the wholesaler that took the other side.
- danger: logistic regression of P(wholesaler markout at 60s < -X bps), markout = edge - move, where
  edge = sign * (p - mid_0) / mid_0 is the half-spread the wholesaler captured at the fill (known at fill time,
  since the wholesaler sets the fill price). Defaults h = 30 s, X = 5 bps (the exported model). Out of sample this is
  mostly a volatility / tail-risk gauge: log realised vol alone scores about the same AUC, and the direction of the
  move is not predictable (move IC ~ 0); see docs/real-retail-flow.md.
Walk-forward by day: train on all sessions before day k (expanding), test on day k. Reports out-of-sample IC
(Spearman) of the move model, AUC of the danger model, and decile lift (mean markout and adverse rate by decile).
Export (models/retail-toxicity.json): feature names, means/stds, clip, both coefficient vectors, version,
plus per-feature definitions so src/wholesale.rs can compute them (see docs/real-retail-flow.md).

Usage: .venv/bin/python python/retail_toxicity.py [--horizon 30] [--adverse-bps 5] [--per-file 40000]
       [--out models/retail-toxicity.json] [--json report.json]
"""
import argparse, datetime as dt, hashlib, json, pathlib, sys
import numpy as np

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import retail_flow as F

NS = F.NS
ETFS = {"SPY", "QQQ", "IWM", "DIA", "XLK", "XLF", "XLE", "XLV", "XLY", "XLP", "XLI", "XLU", "XLB", "XLRE", "XLC"}
FEATURES = ["log_size", "rel_size", "odd_lot", "log_spread_bps", "signed_qimb", "log_rv_5m_bps", "signed_mom_30s_bps",
            "signed_mom_5m_bps", "signed_rimb_60s", "log_rate_60s", "tod", "open_15m", "close_15m", "is_etf", "edge_bps"]
MOVE_FEATURES = FEATURES[:-1]  # the move model does not see the fill price edge (pricing is the decision variable)
CLIP = 5.0
EWMA_N = 500  # rel_size: log size minus an EWMA of log size over the symbol's recent retail prints (alpha = 2/(N+1))


def ewma_prev(x, n=EWMA_N):
    """EWMA of x strictly before each element (first element sees its own value as the prior)."""
    a, out, m = 2.0 / (n + 1), np.empty(len(x)), x[0] if len(x) else 0.0
    for i, v in enumerate(x):
        out[i] = m
        m += a * (v - m)
    return out


def window_sums(t, v, w):
    """For each i: sum of v[j] over j < i with t[j] > t[i] - w (strictly earlier rows, trailing window w)."""
    c = np.concatenate([[0.0], np.cumsum(v)])
    lo = np.searchsorted(t, t - w, side="right")
    i = np.arange(len(t))
    return c[i] - c[lo]


def features(r, sym, horizon=60):
    """Feature matrix + targets for one cached symbol-session. Causal: every feature uses the fill-time NBBO,
    the 1-second grid strictly before the fill's second, and retail prints strictly before the fill."""
    o, c = int(r["meta"][0]), int(r["meta"][1])
    t, p, s, sg = r["cand_t"], r["cand_p"], r["cand_s"].astype(float), r["mid"].astype(float)
    bid, ask, bsz, asz = r["cand_bid"], r["cand_ask"], r["cand_bsz"].astype(float), r["cand_asz"].astype(float)
    mid0 = (bid + ask) / 2
    keep = (sg != 0) & np.isfinite(bid) & (p >= bid) & (p <= ask)
    # retail-flow features use every signed retail print, then rows are filtered
    tr = t[sg != 0] / NS
    vs, ss = s[sg != 0], (s * sg)[sg != 0]
    W = 60.0
    tot = window_sums(tr, vs, W); net = window_sums(tr, ss, W); cnt = window_sums(tr, np.ones(len(tr)), W)
    lsz = np.log(np.maximum(vs, 1))
    ew = ewma_prev(lsz)

    def full(a):  # scatter values computed on signed prints back to all candidate rows
        out = np.zeros(len(t)); out[sg != 0] = a
        return out
    rimb = full(np.where(tot > 0, net / np.maximum(tot, 1), 0.0))
    rate = full(np.log1p(cnt))
    rel = full(lsz - ew)
    # 1-second grid: index j = end of second (o + j + 1); last complete second before the fill
    gm = (r["g_bid"] + r["g_ask"]) / 2
    sec = (t // NS - o).astype(int)
    j = np.clip(sec - 1, 0, len(gm) - 1)
    lr = np.diff(np.log(np.where(np.isfinite(gm), gm, np.nan)), prepend=np.nan)
    lr = np.where(np.isfinite(lr), lr, 0.0)
    csq = np.concatenate([[0.0], np.cumsum(lr ** 2)])
    rv5 = 1e4 * np.sqrt(csq[j + 1] - csq[np.maximum(j + 1 - 300, 0)])
    past = lambda k: gm[np.maximum(j - k, 0)]
    with np.errstate(invalid="ignore", divide="ignore"):
        mom30 = 1e4 * (mid0 / past(30) - 1)
        mom5 = 1e4 * (mid0 / past(300) - 1)
        qimb = (bsz - asz) / (bsz + asz)
    tod = (t / NS - o) / (c - o)
    X = np.column_stack([
        np.log(np.maximum(s, 1)), rel, r["cand_odd"].astype(float), np.log1p(1e4 * (ask - bid) / mid0), sg * qimb,
        np.log1p(rv5),
        sg * mom30, sg * mom5, sg * rimb, rate, tod, (tod < 15 / 390).astype(float), (tod > 375 / 390).astype(float),
        np.full(len(t), float(sym in ETFS)), 1e4 * sg * (p - mid0) / mid0])
    mh = r[f"cand_m{horizon}"]
    move = 1e4 * sg * (mh - mid0) / mid0
    keep &= np.isfinite(move) & np.all(np.isfinite(X), axis=1)
    return X[keep], move[keep], tod[keep]


def build(horizon, per_file, seed=0):
    rng = np.random.default_rng(seed)
    days, Xs, ys, ds, syms, tods = [], [], [], [], [], []
    for f in sorted(F.CACHE.glob("*_*.npz")):
        if ".tmp" in f.name:
            continue
        s, d = f.stem.split("_")
        with np.load(f) as z:
            r = {k: z[k] for k in z.files}
        r["mid"] = F.mid_sign(r["cand_p"], r["cand_bid"], r["cand_ask"])
        X, y, tod = features(r, s, horizon)
        if len(y) > per_file:
            i = np.sort(rng.choice(len(y), per_file, replace=False))
            X, y, tod = X[i], y[i], tod[i]
        Xs.append(X.astype(np.float32)); ys.append(y.astype(np.float32)); tods.append(tod.astype(np.float32))
        ds += [d] * len(y); syms += [s] * len(y)
    return np.concatenate(Xs), np.concatenate(ys), np.array(ds), np.array(syms), np.concatenate(tods)


# ---------------------------------------------------------------- fitting (numpy only)
def standardize(X, mean=None, std=None):
    if mean is None:
        mean, std = X.mean(0), X.std(0)
        std = np.where(std > 1e-9, std, 1.0)
    return np.clip((X - mean) / std, -CLIP, CLIP), mean, std


def ridge(Z, y, lam):
    A = Z.T @ Z + lam * len(y) * np.eye(Z.shape[1])
    w = np.linalg.solve(A, Z.T @ (y - y.mean()))
    return np.concatenate([[y.mean()], w])


def logistic(Z, y, lam=1e-4, iters=25):
    """L2 logistic regression by Newton/IRLS. Returns [bias, w...]."""
    Z1 = np.column_stack([np.ones(len(y)), Z])
    w = np.zeros(Z1.shape[1]); w[0] = np.log(max(y.mean(), 1e-6) / max(1 - y.mean(), 1e-6))
    R = lam * len(y) * np.eye(len(w)); R[0, 0] = 0
    for _ in range(iters):
        pr = 1 / (1 + np.exp(-np.clip(Z1 @ w, -30, 30)))
        g = Z1.T @ (pr - y) + R @ w
        H = (Z1 * (pr * (1 - pr))[:, None]).T @ Z1 + R
        step = np.linalg.solve(H, g)
        w -= step
        if np.abs(step).max() < 1e-7:
            break
    return w


def stumps(Z, y, rounds=150, lr=0.2, bins=16, min_leaf=500):
    """Gradient-boosted depth-1 trees on the logistic loss (Newton leaf values), thresholds on per-feature quantiles.
    Returns {"base", "trees": [[feature, threshold, left, right], ...]}: score = base + sum(left if z[f] <= thr else right)."""
    p0 = min(max(y.mean(), 1e-6), 1 - 1e-6)
    base = float(np.log(p0 / (1 - p0)))
    F_ = np.full(len(y), base)
    cuts = [np.unique(np.quantile(Z[:, j], np.linspace(0, 1, bins + 1)[1:-1])) for j in range(Z.shape[1])]
    codes = np.column_stack([np.searchsorted(cuts[j], Z[:, j], side="left") for j in range(Z.shape[1])])  # z <= cut[k] -> code <= k
    trees = []
    for _ in range(rounds):
        pr = 1 / (1 + np.exp(-F_))
        g, h = y - pr, pr * (1 - pr)
        best = None
        for j in range(Z.shape[1]):
            G = np.bincount(codes[:, j], g, minlength=len(cuts[j]) + 1).cumsum()
            H = np.bincount(codes[:, j], h, minlength=len(cuts[j]) + 1).cumsum()
            N = np.bincount(codes[:, j], minlength=len(cuts[j]) + 1).cumsum()
            for k in range(len(cuts[j])):
                gl, hl, nl = G[k], H[k], N[k]
                gr, hr, nr = G[-1] - gl, H[-1] - hl, N[-1] - nl
                if nl < min_leaf or nr < min_leaf:
                    continue
                gain = gl * gl / (hl + 1e-9) + gr * gr / (hr + 1e-9)
                if best is None or gain > best[0]:
                    best = (gain, j, k, gl / (hl + 1e-9), gr / (hr + 1e-9))
        if best is None:
            break
        _, j, k, vl, vr = best
        vl, vr = lr * vl, lr * vr
        F_ += np.where(codes[:, j] <= k, vl, vr)
        trees.append([int(j), float(cuts[j][k]), float(vl), float(vr)])
    return dict(base=base, trees=trees)


def predict_stumps(m, Z):
    out = np.full(len(Z), m["base"])
    for j, thr, vl, vr in m["trees"]:
        out += np.where(Z[:, j] <= thr, vl, vr)
    return out


def predict(w, Z):
    return w[0] + Z @ w[1:]


def auc(score, y):
    """Mann-Whitney AUC with tie handling."""
    r = rankdata(score)
    n1 = y.sum(); n0 = len(y) - n1
    return float((r[y == 1].sum() - n1 * (n1 + 1) / 2) / max(n1 * n0, 1))


def rankdata(a):
    o = np.argsort(a, kind="mergesort")
    r = np.empty(len(a)); r[o] = np.arange(1, len(a) + 1)
    sa = a[o]
    b = np.flatnonzero(np.diff(sa) != 0) + 1
    starts, ends = np.concatenate([[0], b]), np.concatenate([b, [len(a)]])
    for s_, e_ in zip(starts, ends):
        if e_ - s_ > 1:
            r[o[s_:e_]] = (s_ + e_ + 1) / 2
    return r


def spearman(a, b):
    return float(np.corrcoef(rankdata(a), rankdata(b))[0, 1])


def deciles(score, markout, adverse):
    q = np.quantile(score, np.linspace(0, 1, 11))
    k = np.clip(np.searchsorted(q, score, side="right") - 1, 0, 9)
    return [dict(decile=i + 1, n=int((k == i).sum()), mean_markout_bps=float(markout[k == i].mean()),
                 adverse_rate=float(adverse[k == i].mean())) for i in range(10)]


def evaluate(X, y, days, syms, adverse_bps, lam_move=1e-2, lam_log=1e-4, wins=50.0, use_stumps=True):
    ud = sorted(set(days))
    yw = np.clip(y, -wins, wins)
    mi = [FEATURES.index(f) for f in MOVE_FEATURES]
    markout = X[:, FEATURES.index("edge_bps")] - y
    adverse = (markout < -adverse_bps).astype(float)
    folds = []
    agg = dict(move=[], danger=[], stumps=[], mk=[], adv=[], sym=[])
    for k in range(2, len(ud)):
        tr, te = np.isin(days, ud[:k]), days == ud[k]
        Ztr, mean, std = standardize(X[tr].astype(float))
        Zte, _, _ = standardize(X[te].astype(float), mean, std)
        wm = ridge(Ztr[:, mi], yw[tr], lam_move)
        wl = logistic(Ztr, adverse[tr], lam_log)
        pm, pl = predict(wm, Zte[:, mi]), predict(wl, Zte)
        st = stumps(Ztr, adverse[tr]) if use_stumps else None
        ps = predict_stumps(st, Zte) if st else pl
        folds.append(dict(test_day=ud[k], train_days=ud[:k], n_train=int(tr.sum()), n_test=int(te.sum()),
                          move_ic=spearman(pm, y[te]), move_pearson=float(np.corrcoef(pm, yw[te])[0, 1]),
                          danger_auc=auc(pl, adverse[te]), stumps_auc=auc(ps, adverse[te]) if st else None,
                          base_adverse_rate=float(adverse[te].mean()),
                          danger_auc_edge_only=auc(-X[te, FEATURES.index("edge_bps")], adverse[te])))
        agg["move"].append(pm); agg["danger"].append(pl); agg["stumps"].append(ps); agg["mk"].append(markout[te]); agg["adv"].append(adverse[te])
        agg["sym"].append(syms[te])
    pm, pl, ps, mk, adv, sy = (np.concatenate(agg[k]) for k in ("move", "danger", "stumps", "mk", "adv", "sym"))
    out = dict(folds=folds, oos=dict(n=int(len(mk)), danger_auc=auc(pl, adv), stumps_auc=auc(ps, adv),
                                     stumps_deciles=deciles(ps, mk, adv),
                                     move_ic_vs_markout=spearman(-pm, mk),
                                     danger_deciles=deciles(pl, mk, adv), move_deciles=deciles(pm, mk, adv)))
    out["oos"]["per_symbol_auc"] = {s: round(auc(pl[sy == s], adv[sy == s]), 4) for s in sorted(set(sy))
                                    if (sy == s).sum() > 1000 and 0 < adv[sy == s].mean() < 1}
    return out


def fit_final(X, y, adverse_bps, lam_move=1e-2, lam_log=1e-4, wins=50.0):
    mi = [FEATURES.index(f) for f in MOVE_FEATURES]
    Z, mean, std = standardize(X.astype(float))
    wm = ridge(Z[:, mi], np.clip(y, -wins, wins), lam_move)
    adverse = ((X[:, FEATURES.index("edge_bps")] - y) < -adverse_bps).astype(float)
    wl = logistic(Z, adverse, lam_log)
    return mean, std, wm, wl


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--horizon", type=int, default=30, choices=F.HORIZONS)
    ap.add_argument("--adverse-bps", type=float, default=5.0)
    ap.add_argument("--per-file", type=int, default=40000)
    ap.add_argument("--out", default=str(F.ROOT / "models" / "retail-toxicity.json"))
    ap.add_argument("--json")
    a = ap.parse_args()
    X, y, days, syms, _ = build(a.horizon, a.per_file)
    print(f"{len(y)} rows, {len(set(days))} sessions, {len(set(syms))} symbols", file=sys.stderr)
    rep = evaluate(X, y, days, syms, a.adverse_bps)
    mean, std, wm, wl = fit_final(X, y, a.adverse_bps)
    ud = sorted(set(days))
    now = dt.datetime.now(dt.timezone.utc)
    h = hashlib.sha256(np.ascontiguousarray(X[:: max(1, len(X) // 100000)]).tobytes()).hexdigest()[:8]
    model = dict(
        protocol=1, kind="retail-toxicity", version=f"retail-tox-{now:%Y%m%dT%H%M%SZ}-{h}", trained_at=now.isoformat(),
        features=FEATURES, mean=mean.tolist(), std=std.tolist(), clip=CLIP,
        move=dict(features=MOVE_FEATURES, coef=wm.tolist(), target=f"signed mid move at +{a.horizon}s, bps (winsorised 50)"),
        danger=dict(features=FEATURES, coef=wl.tolist(), target=f"P(wholesaler markout at +{a.horizon}s < -{a.adverse_bps} bps)"),
        horizon_s=a.horizon, adverse_bps=a.adverse_bps, ewma_n=EWMA_N, etfs=sorted(ETFS),
        signing="BHJOS midpoint (40-60% band unsigned) on sub-penny TRF prints", dataset_range=[ud[0], ud[-1]],
        n_rows=int(len(y)), symbols=sorted(set(syms)), oos=dict(danger_auc=rep["oos"]["danger_auc"],
                                                                 move_ic_vs_markout=rep["oos"]["move_ic_vs_markout"]))
    out = pathlib.Path(a.out)
    out.parent.mkdir(parents=True, exist_ok=True)
    tmp = out.with_suffix(".tmp")
    tmp.write_text(json.dumps(model, indent=2))
    tmp.replace(out)
    rep["model"] = dict(path=str(out), version=model["version"],
                        move_coef=dict(zip(["bias"] + MOVE_FEATURES, np.round(wm, 4).tolist())),
                        danger_coef=dict(zip(["bias"] + FEATURES, np.round(wl, 4).tolist())))
    txt = json.dumps(rep, indent=1)
    if a.json:
        pathlib.Path(a.json).write_text(txt)
    print(txt)


if __name__ == "__main__":
    main()
