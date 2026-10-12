"""Crypto day-trading research: data download, strategy grid, same-policy random baselines.

Usage:
  .venv/bin/python python/research_crypto.py fetch [--days 730]
  .venv/bin/python python/research_crypto.py spreads
  .venv/bin/python python/research_crypto.py run [--out FILE]
"""
import argparse, datetime as dt, json, os, pathlib, sys, time, urllib.error, urllib.parse, urllib.request
import numpy as np

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import lab  # loads .env, HTTPS opener

ROOT = lab.ROOT
DATA = ROOT / "data/crypto_5m.json"
SPREADS = ROOT / "data/crypto_spreads.json"
# Most liquid non-stablecoin USD pairs on Alpaca (by 30-day venue dollar volume, 2026-10-12)
UNIVERSE = ["BTC/USD", "ETH/USD", "XRP/USD", "SOL/USD", "UNI/USD", "LINK/USD", "AVAX/USD", "LTC/USD",
            "DOT/USD", "AAVE/USD", "ADA/USD", "DOGE/USD", "BCH/USD"]
TAKER, MAKER = 0.0025, 0.0015
API = "https://data.alpaca.markets/v1beta3/crypto/us"


def headers():
    return {"APCA-API-KEY-ID": os.environ["APCA_API_KEY_ID"], "APCA-API-SECRET-KEY": os.environ["APCA_API_SECRET_KEY"]}


def get(url):
    for attempt in range(6):
        try:
            with lab.HTTPS_OPENER.open(urllib.request.Request(url, headers=headers()), timeout=60) as r:
                return json.load(r)
        except urllib.error.HTTPError as e:
            if e.code == 429 or e.code >= 500:
                time.sleep(2 ** attempt)
                continue
            raise
    raise RuntimeError("retries exhausted")


def fetch(days):
    end = dt.datetime.now(dt.timezone.utc).replace(second=0, microsecond=0)
    start = end - dt.timedelta(days=days)
    out = {s: [] for s in UNIVERSE}
    t0, n = time.time(), 0
    # Monthly windows keep pages bounded; multi-symbol requests.
    cur = start
    while cur < end:
        nxt = min(cur + dt.timedelta(days=30), end)
        token = None
        while True:
            q = {"symbols": ",".join(UNIVERSE), "timeframe": "5Min", "start": cur.isoformat().replace("+00:00", "Z"),
                 "end": nxt.isoformat().replace("+00:00", "Z"), "limit": 10000, "sort": "asc"}
            if token:
                q["page_token"] = token
            page = get(API + "/bars?" + urllib.parse.urlencode(q))
            n += 1
            for s, bars in (page.get("bars") or {}).items():
                out[s].extend({"t": b["t"], "o": b["o"], "h": b["h"], "l": b["l"], "c": b["c"], "v": b["v"]} for b in bars)
            token = page.get("next_page_token")
            if not token:
                break
        cur = nxt
        print(f"  through {cur.date()}  requests={n}", flush=True)
    tmp = DATA.with_suffix(".json.tmp")
    tmp.write_text(json.dumps({"timeframe": "5Min", "source": "alpaca crypto us", "bars": out}))
    tmp.replace(DATA)
    print(f"Saved {DATA} in {time.time()-t0:.0f}s, {n} requests:", {s: len(v) for s, v in out.items()})


def spreads(samples=6, wait=10):
    acc = {s: [] for s in UNIVERSE}
    for i in range(samples):
        q = get(API + "/latest/quotes?symbols=" + urllib.parse.quote(",".join(UNIVERSE)))["quotes"]
        for s, v in q.items():
            if v["ap"] > 0 and v["bp"] > 0:
                acc[s].append((v["ap"] - v["bp"]) / ((v["ap"] + v["bp"]) / 2))
        if i < samples - 1:
            time.sleep(wait)
    med = {s: float(np.median(v)) for s, v in acc.items() if v}
    SPREADS.write_text(json.dumps({"measured_at": dt.datetime.now(dt.timezone.utc).isoformat(), "median_spread": med}))
    print({s: round(x * 1e4, 1) for s, x in med.items()})


# ---------- research ----------

def load_grid(minutes=15):
    """Aligned close/high/low/volume matrices on a common UTC grid of `minutes` bars (forward-filled closes)."""
    raw = json.loads(DATA.read_text())["bars"]
    syms = [s for s in UNIVERSE if raw.get(s)]
    step = minutes * 60
    t_all = sorted({int(dt.datetime.fromisoformat(b["t"].replace("Z", "+00:00")).timestamp()) // step * step for s in syms for b in raw[s]})
    t0, t1 = t_all[0], t_all[-1]
    T = np.arange(t0, t1 + step, step)
    n, m = len(T), len(syms)
    C = np.full((n, m), np.nan); O = np.full((n, m), np.nan); Hh = np.full((n, m), np.nan); L = np.full((n, m), np.nan); V = np.zeros((n, m))
    for j, s in enumerate(syms):
        for b in raw[s]:
            ts = int(dt.datetime.fromisoformat(b["t"].replace("Z", "+00:00")).timestamp())
            i = (ts // step * step - t0) // step
            if np.isnan(O[i, j]):
                O[i, j] = b["o"]; Hh[i, j] = b["h"]; L[i, j] = b["l"]
            else:
                Hh[i, j] = max(Hh[i, j], b["h"]); L[i, j] = min(L[i, j], b["l"])
            C[i, j] = b["c"]; V[i, j] += b["v"] * b["c"]
    # forward-fill closes; bars with no trades take the previous close
    for j in range(m):
        last = np.nan
        for i in range(n):
            if np.isnan(C[i, j]):
                C[i, j] = last
            else:
                last = C[i, j]
            if np.isnan(O[i, j]):
                O[i, j] = C[i, j]; Hh[i, j] = C[i, j]; L[i, j] = C[i, j]
    return T, syms, O, Hh, L, C, V


def simulate(W, C, cost):
    """Target weights W (n×m, decided at bar close i, executed at close i) → equity curve.
    Returns per-bar net returns, turnover per bar, traded notional."""
    R = np.zeros_like(C)
    R[1:] = C[1:] / C[:-1] - 1
    R = np.nan_to_num(R)
    W = np.nan_to_num(W)
    # holdings during bar i+1 are W[i]; weights drift ignored between rebalances (rebalance only when target changes)
    gross = (W[:-1] * R[1:]).sum(1)
    dW = np.abs(np.diff(np.vstack([np.zeros(W.shape[1]), W]), axis=0))
    tc = (dW * cost).sum(1)
    net = np.concatenate([[0.], gross]) - tc
    return net, dW.sum(1)


def metrics(net, turnover, bars_per_day):
    eq = np.cumprod(1 + net)
    days = len(net) / bars_per_day
    peak = np.maximum.accumulate(eq)
    daily = net.reshape(-1, bars_per_day).sum(1) if len(net) % bars_per_day == 0 else np.add.reduceat(net, np.arange(0, len(net), bars_per_day))
    sharpe = daily.mean() / (daily.std() + 1e-12) * np.sqrt(365)
    return {"total_pct": float((eq[-1] - 1) * 100), "bp_day": float(daily.mean() * 1e4), "sharpe": float(sharpe),
            "maxdd_pct": float((eq / peak - 1).min() * 100), "turnover_day": float(turnover.sum() / days),
            "days": float(days)}


def block_boot_p(diff_daily, block=10, n=2000, seed=0):
    rng = np.random.default_rng(seed)
    d = np.asarray(diff_daily)
    k = len(d)
    if k < block * 2:
        return float("nan")
    obs = d.mean()
    centered = d - obs
    cnt = 0
    for _ in range(n):
        idx = np.concatenate([np.arange(s, s + block) % k for s in rng.integers(0, k, k // block + 1)])[:k]
        if centered[idx].mean() >= obs:
            cnt += 1
    return cnt / n


def policy_weights(score, k, hold_bars, rebalance, thr=None, hyst=None):
    """Hold the top-k by score (above thr if given), rebalanced every `rebalance` bars, at 1/k weight each.
    Hysteresis: a held name is kept while its rank ≤ hyst (or score > thr/2). Positions persist ≥ hold_bars."""
    n, m = score.shape
    W = np.zeros((n, m))
    held = {}  # j -> entry bar
    for i in range(n):
        if i % rebalance == 0:
            s = score[i]
            valid = np.isfinite(s)
            order = [j for j in np.argsort(-np.where(valid, s, -np.inf)) if valid[j]]
            ranks = {j: r for r, j in enumerate(order)}
            keep = {}
            for j, e in held.items():
                ok_rank = ranks.get(j, 10 ** 9) < (hyst or k)
                ok_thr = thr is None or (np.isfinite(s[j]) and s[j] > thr / 2)
                if i - e < hold_bars or (ok_rank and ok_thr):
                    keep[j] = e
            for j in order:
                if len(keep) >= k:
                    break
                if j in keep:
                    continue
                if ranks[j] < k and (thr is None or s[j] > thr):
                    keep[j] = i
            held = keep
        for j in held:
            W[i, j] = 1.0 / k
    return W


def random_like(W, seed, valid=None):
    """Same-policy random: at every bar where the set of held names changes, replace each new entry with a random
    name not already held; keep holding durations and counts identical."""
    rng = np.random.default_rng(seed)
    n, m = W.shape
    out = np.zeros_like(W)
    mapping = {}
    prev = set()
    for i in range(n):
        cur = set(np.nonzero(W[i] > 0)[0])
        for j in list(mapping):
            if j not in cur:
                del mapping[j]
        for j in cur - prev:
            used = set(mapping.values())
            choices = [x for x in range(m) if x not in used and (valid is None or valid[i, x])] or [x for x in range(m) if x not in used]
            mapping[j] = int(rng.choice(choices))
        for j in cur:
            out[i, mapping[j]] = W[i, j]
        prev = cur
    return out


def ema(x, span):
    a = 2 / (span + 1)
    out = np.empty_like(x)
    out[0] = x[0]
    for i in range(1, len(x)):
        out[i] = a * x[i] + (1 - a) * out[i - 1]
    return out


def run(out_path):
    minutes = 15
    T, syms, O, H, L, C, V = load_grid(minutes)
    bpd = 24 * 60 // minutes
    n = len(T) - len(T) % bpd
    T, O, H, L, C, V = T[:n], O[:n], H[:n], L[:n], C[:n], V[:n]
    spreads = json.loads(SPREADS.read_text())["median_spread"] if SPREADS.exists() else {}
    half = np.array([spreads.get(s, 0.003) / 2 for s in syms])
    cost_t = TAKER + half          # per-symbol taker cost per side
    days = n // bpd
    a, b = int(days * .6) * bpd, int(days * .8) * bpd
    parts = {"validation": (a, b), "test": (b, n)}
    logc = np.log(C)
    ret = lambda h: np.vstack([np.full((h, C.shape[1]), np.nan), logc[h:] - logc[:-h]])
    results = []

    def evaluate(name, params, W, cost_vec):
        row = {"name": name, "params": params}
        for part, (lo, hi) in parts.items():
            w = W[lo:hi]; c = C[lo:hi]
            net, to = simulate_vec(w, c, cost_vec)
            m_ = metrics(net, to, bpd)
            rnd_daily, rnd_tot = [], []
            for seed in range(20):
                rw = random_like(w, seed, np.isfinite(c))
                rn, _ = simulate_vec(rw, c, cost_vec)
                rnd_daily.append(rn.reshape(-1, bpd).sum(1)); rnd_tot.append(np.prod(1 + rn) - 1)
            rd = np.mean(rnd_daily, 0)
            sd = net.reshape(-1, bpd).sum(1)
            m_["random_bp_day"] = float(rd.mean() * 1e4)
            m_["random_total_pct"] = float(np.mean(rnd_tot) * 100)
            m_["gap_bp_day"] = float((sd - rd).mean() * 1e4)
            m_["p_gap"] = block_boot_p(sd - rd)
            mk, _ = simulate_vec(w, c, MAKER + half)
            m_["maker_bp_day"] = float(mk.reshape(-1, bpd).sum(1).mean() * 1e4)
            gross, _ = simulate_vec(w, c, np.zeros_like(cost_vec))
            m_["cost_drag_bp_day"] = float((gross - net).reshape(-1, bpd).sum(1).mean() * 1e4)
            row[part] = m_
        results.append(row)
        v, t = row["validation"], row["test"]
        print(f"{name:10s} {json.dumps(params):60s} val {v['bp_day']:+7.1f} (rnd {v['random_bp_day']:+7.1f}, gap {v['gap_bp_day']:+6.1f}, p {v['p_gap']:.2f})  "
              f"test {t['bp_day']:+7.1f} (rnd {t['random_bp_day']:+7.1f}, gap {t['gap_bp_day']:+6.1f}, p {t['p_gap']:.2f}) to/day {t['turnover_day']:.2f}", flush=True)
        return row

    def simulate_vec(W, Cc, cost_vec):
        R = np.zeros_like(Cc); R[1:] = Cc[1:] / Cc[:-1] - 1; R = np.nan_to_num(R); W = np.nan_to_num(W)
        gross = np.concatenate([[0.], (W[:-1] * R[1:]).sum(1)])
        dW = np.abs(np.diff(np.vstack([np.zeros(W.shape[1]), W]), axis=0))
        return gross - (dW * cost_vec).sum(1), dW.sum(1)

    per_h = 60 // minutes
    # a. cross-sectional momentum / reversal
    for N in (4, 24, 72):
        r = ret(N * per_h)
        for sign, label in ((1, "xs_mom"), (-1, "xs_rev")):
            for k in (1, 2, 3):
                for H_ in (4, 24, 72, 168):
                    W = policy_weights(sign * r, k, hold_bars=H_ * per_h, rebalance=H_ * per_h, hyst=k + 1)
                    evaluate(label, {"N_h": N, "k": k, "H_h": H_}, W, cost_t)
    # b. time-series trend: price > EMA(M) and 1h momentum > 0, optional BTC regime
    btc = syms.index("BTC/USD")
    for M_h in (24, 72, 168):
        E = np.column_stack([ema(C[:, j], M_h * per_h) for j in range(C.shape[1])])
        mom = ret(per_h)
        for regime in (False, True):
            cond = (C > E) & (mom > 0)
            if regime:
                cond &= (C[:, [btc]] > E[:, [btc]])
            for H_ in (4, 24):
                # decide every H hours; each pair that qualifies holds a fixed 1/m slot (no re-weighting churn)
                W = np.zeros_like(C)
                cur = np.zeros(C.shape[1])
                for i in range(len(C)):
                    if i % (H_ * per_h) == 0:
                        cur = cond[i].astype(float) / C.shape[1]
                    W[i] = cur
                evaluate("ts_trend", {"ema_h": M_h, "btc_regime": regime, "H_h": H_}, W, cost_t)
    # c. breakout of prior-N-hour high with trailing stop
    for N in (24, 72, 168):
        hi = np.vstack([np.full((N * per_h, C.shape[1]), np.nan),
                        np.array([np.nanmax(H[i - N * per_h:i], axis=0) for i in range(N * per_h, len(C))])])
        for trail in (0.03, 0.06, 0.10):
            W = np.zeros_like(C)
            inpos = np.zeros(C.shape[1], bool); peak = np.zeros(C.shape[1])
            for i in range(len(C)):
                for j in range(C.shape[1]):
                    if not inpos[j] and np.isfinite(hi[i, j]) and C[i, j] > hi[i, j]:
                        inpos[j] = True; peak[j] = C[i, j]
                    elif inpos[j]:
                        peak[j] = max(peak[j], C[i, j])
                        if C[i, j] < peak[j] * (1 - trail):
                            inpos[j] = False
                if inpos.sum() > 3:  # only 3 slots: keep the earliest entries (drop newest beyond capacity)
                    extra = [j for j in np.nonzero(inpos)[0] if W[i - 1, j] == 0][: int(inpos.sum() - 3)] if i else []
                    for j in extra:
                        inpos[j] = False
                W[i] = inpos / 3
            evaluate("breakout", {"N_h": N, "trail": trail}, W, cost_t)
    # d. ridge on simple features predicting next-H return; train on first 60%
    feats = []
    for h in (1, 4, 16, 96):
        feats.append(ret(h))
    rv = np.vstack([np.full((16, C.shape[1]), np.nan), np.array([np.nanstd(np.diff(logc[i - 16:i + 1], axis=0), axis=0) for i in range(16, len(C))])])
    feats.append(rv)
    vr = V / (np.vstack([np.full((96, C.shape[1]), np.nan), np.array([V[i - 96:i].mean(0) for i in range(96, len(C))])]) + 1e-9)
    feats.append(np.log1p(np.clip(vr, 0, 50)))
    feats.append(np.repeat(ret(4)[:, [btc]], C.shape[1], 1))
    hour = ((T // 3600) % 24)[:, None].repeat(C.shape[1], 1)
    feats.append(np.sin(2 * np.pi * hour / 24)); feats.append(np.cos(2 * np.pi * hour / 24))
    X = np.stack(feats, -1)
    for Hh in (16, 96):  # 4h, 24h ahead (15-min bars)
        y = np.vstack([logc[Hh:] - logc[:-Hh], np.full((Hh, C.shape[1]), np.nan)])
        tr = slice(96, a - Hh - 1)
        Xt, yt = X[tr].reshape(-1, X.shape[-1]), y[tr].reshape(-1)
        ok = np.isfinite(Xt).all(1) & np.isfinite(yt)
        mu, sd = Xt[ok].mean(0), Xt[ok].std(0) + 1e-12
        Z = np.column_stack([np.ones(ok.sum()), (Xt[ok] - mu) / sd])
        best = None
        for lam in (10., 1000.):
            P = np.eye(Z.shape[1]) * lam; P[0, 0] = 0
            coef = np.linalg.solve(Z.T @ Z + P, Z.T @ yt[ok])
            S = np.einsum("nmf,f->nm", np.nan_to_num((X - mu) / sd), coef[1:]) + coef[0]
            S[~np.isfinite(X).all(-1)] = np.nan
            vs = S[a:b].reshape(-1); vy = y[a:b].reshape(-1); okv = np.isfinite(vs) & np.isfinite(vy)
            ic = np.corrcoef(np.argsort(np.argsort(vs[okv])), np.argsort(np.argsort(vy[okv])))[0, 1]
            if best is None or ic > best[0]:
                best = (ic, lam, coef, S)
        ic, lam, coef, S = best
        thr = float(np.nanquantile(S[a:b], 0.9))
        for k in (1, 2):
            W = policy_weights(S, k, hold_bars=Hh, rebalance=4 * per_h, thr=thr, hyst=k + 1)
            row = evaluate("ridge", {"H_bars": Hh, "k": k, "lam": lam, "val_ic": round(float(ic), 4), "thr": thr}, W, cost_t)
            row["model"] = {"mu": mu.tolist(), "sd": sd.tolist(), "coef": coef.tolist(), "thr": thr, "H_bars": Hh}
    # context: BTC hold and equal-weight hold
    ctx = {}
    for part, (lo, hi_) in parts.items():
        c = C[lo:hi_]
        btc_r = c[-1, btc] / c[0, btc] - 1
        ew = np.nanmean(c[-1] / c[0]) - 1
        ctx[part] = {"btc_hold_pct": float(btc_r * 100), "equal_weight_hold_pct": float(ew * 100),
                     "start": dt.datetime.fromtimestamp(int(T[lo]), dt.timezone.utc).date().isoformat(),
                     "end": dt.datetime.fromtimestamp(int(T[hi_ - 1]), dt.timezone.utc).date().isoformat()}
    out = {"symbols": syms, "minutes": minutes, "days": days, "context": ctx, "spreads": spreads, "results": results}
    pathlib.Path(out_path).write_text(json.dumps(out, default=float))
    print("context", json.dumps(ctx))
    return out


if __name__ == "__main__":
    p = argparse.ArgumentParser()
    p.add_argument("command", choices=["fetch", "spreads", "run"])
    p.add_argument("--days", type=int, default=730)
    p.add_argument("--out", default=str(ROOT / "data/crypto_results.json"))
    a = p.parse_args()
    if a.command == "fetch":
        fetch(a.days)
    elif a.command == "spreads":
        spreads()
    else:
        run(a.out)
