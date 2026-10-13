"""Simulated retail OPTIONS wholesaler (the options side of a Citadel Securities-style business). Paper / research only.

What it models (see docs/options-wholesaler.md for the full spec and the sourced parameter table in PARAMS below):
- A broker routes marketable retail option orders to us and we pay it PFOF per contract. Unlike equities we cannot
  internalize: listed options must print on an exchange, so we "stop" the order at or inside the NBBO and run it
  through an exchange price-improvement auction (Cboe C-AIM / BOX PIP / PHLX PIXL / ISE PIM / MIAX PRIME). Other
  responders may improve on us; then we only get the initiator's allocation share.
- Theo comes from a Black-76 surface: per expiry, total variance w(k) = a + b k + c k^2 in log-moneyness k = ln(K/F),
  fit to mid IVs; the forward F = S exp(b T) uses a basis implied from put-call parity, so dividends / rates are implied.
- Inventory is delta-hedged with the underlying (SIP 1-minute bars + half-spread + fees). Vega / gamma have simple
  limits; auction edge is skewed by whether an order adds to or reduces risk; risk-increasing orders over a limit
  are declined (they go to the exchange book without us).
- P&L attribution per minute: edge at fill vs theo, option delta + stock hedge, gamma, theta, vega, residual,
  PFOF paid, exchange/clearing fees, hedge costs. Components sum exactly to the mark-to-theo total.

Data (Alpaca, market-data endpoints only; Basic plan = indicative options feed, OPRA needs a signed agreement):
- Historical option QUOTES are not available (404), only trades (since 2024-02, with exchange and condition codes)
  and bars. So `hist` days rebuild a per-minute NBBO: per-strike IV from single-leg trade VWAPs (EWMA), mid at that
  IV, half-spread from the spread table measured on a real indicative chain snapshot (SPREAD_TABLE). Theo is the
  smooth smile through those mids, so edge vs theo is real-trade-anchored but the NBBO is reconstructed.
- `record` stores real indicative chain snapshots (real NBBO) for later replay with `sim --source rec`.
- Condition 'a' (SLAN, single-leg auction non-ISO) prints are exchange price-improvement auction executions, the
  mechanism wholesalers use for retail options flow; `prints` reports them and `sim --flow auction` treats each
  one as an order we initiated and won.

Usage:
  .venv/bin/python python/options_wholesale.py probe                       # which options endpoints/feeds work
  .venv/bin/python python/options_wholesale.py fetch --days 5              # trades + SIP bars -> data/options/hist/
  .venv/bin/python python/options_wholesale.py prints --days 5             # trade-condition / size / mix stats
  .venv/bin/python python/options_wholesale.py snapshot                    # one chain snapshot -> spread table, IV check
  .venv/bin/python python/options_wholesale.py record --every 30           # poll snapshots during the session
  .venv/bin/python python/options_wholesale.py sim --days 5 [--flow synthetic|auction] [--seed 1] [--out f.json]
  .venv/bin/python python/options_wholesale.py sim --source rec --day 2026-10-14
Credentials: APCA_API_KEY_ID / APCA_API_SECRET_KEY from the environment or the repo .env (never printed).
Caches: data/options/ (gitignored, regenerable). numpy only.
"""
import argparse, datetime as dt, gzip, json, math, os, pathlib, ssl, sys, time, urllib.error, urllib.parse, urllib.request
import numpy as np

ROOT = pathlib.Path(__file__).resolve().parents[1]
CACHE = ROOT / "data" / "options"
CAL = pathlib.Path(__file__).resolve().parent / "calendar_xnys.json"
UNDERLYINGS = ("SPY", "QQQ", "AAPL", "NVDA", "TSLA")
DATA = "https://data.alpaca.markets"
YEAR = 365.0 * 86400.0
SINGLE_LEG = set("ISabcdJ")       # AUTO, ISO, single-leg auction (non-ISO / ISO), single-leg cross (non-ISO / ISO), reopen
CANCELLED = set("ACEG")           # CANC / CNCL / CNCO / CNOL
# Option trade condition codes from GET /v1beta1/options/meta/conditions/trade (queried 2026-10-13).
COND_NAMES = {"I": "AUTO electronic", "S": "ISO", "a": "single-leg auction", "b": "single-leg auction ISO",
              "c": "single-leg cross", "d": "single-leg cross ISO", "e": "single-leg floor", "f": "multi-leg electronic",
              "g": "multi-leg auction", "h": "multi-leg cross", "i": "multi-leg floor", "j": "multi-leg vs single legs",
              "k": "stock-option auction", "l": "multi-leg auction vs single legs",
              "n": "stock-option electronic", "p": "stock-option floor"}

# ---------------------------------------------------------------------------------------------------------------
# Parameters. Every sourced number cites URL + access date; "assumption" marks modelling choices with no public value.
# ---------------------------------------------------------------------------------------------------------------
# Sources (all accessed 2026-10-13):
#  [BPS]  Bryzgalova, Pavlova & Sikorskaya, "Retail Trading in Options and the Rise of the Big Three Wholesalers",
#         J. Finance 78(6) 2023, https://lbsresearch.london.edu/id/eprint/2827/ (sample Nov 2019 - Jun 2021, Table I)
#  [RH]   Robinhood Securities Rule 606, Q2 2026, https://cdn.finra.org/606/2026/287900_606_NMS_2026_Q2_V1.pdf
#  [606]  Webull https://cdn.finra.org/606/2026/289063_606_NMS_2026_Q2_WBUL_V1.pdf ; Schwab
#         https://cdn.finra.org/606/2026/5393_606_NMS_2026_Q2_CHAS_V1.pdf ; MSSB/E*TRADE
#         https://cdn.finra.org/606/2026/149777_606_NMS_2026_Q2_MSWM_V1.pdf ; Fidelity
#         https://cdn.finra.org/606/2026/7784_606_NMS_2026_Q2_V1.pdf ; tastytrade
#         https://cdn.finra.org/606/2026/277027_606_NMS_2026_Q2_TWTT_V1.pdf (all Q2 2026)
#  [AIM]  Cboe crossing orders https://www.cboe.com/markets/us/options/trading/crossing-orders/ ; SEC Rel. 34-105049,
#         91 FR 14057 (2026-03-24) https://www.govinfo.gov/content/pkg/FR-2026-03-24/pdf/2026-05659.pdf
#  [PIXL] SEC Rel. 34-105854 (SR-Phlx-2026-42, 2026-07-07) https://www.sec.gov/files/rules/sro/phlx/2026/34-105854.pdf
#  [CBOEF] Cboe Fees Schedule (Oct 1, 2026) https://cdn.cboe.com/resources/membership/Cboe_FeeSchedule.pdf ; SEC Rel.
#         34-105437 (SR-CBOE-2026-046) https://www.sec.gov/files/rules/sro/cboe/2026/34-105437.pdf
#  [ORF]  SR-CBOE-2026-072 https://cdn.cboe.com/resources/regulation/rule_filings/approved/2026/SR-CBOE-2026-072.pdf
#  [OCC]  SR-OCC-2025-019 Exhibit 5A https://www.sec.gov/files/rules/sro/occ/2025/34-104274-ex5a.pdf
#  [S31]  SEC Fee Rate Advisory 2026-2 https://www.sec.gov/rules-regulations/fee-rate-advisories/2026-2
#  [TAF]  FINRA SR-FINRA-2024-019 https://www.finra.org/rules-guidance/rule-filings/sr-finra-2024-019/fee-adjustment-schedule
PARAMS = {
    "r": 0.04,                        # assumption: discount rate; only enters via df ~ 1 for <=1 week (forward is implied)
    "retail_share": 0.62,             # [BPS] intro: "retail investors constitute 62% of the total trading volume in options"
    "wholesaler_share": 0.35,         # [RH]/[606] Citadel share of non-directed option orders, Jun 2026: RH 45.6%, Webull
                                      #   39.2%, Fidelity 32.4% (Apr), tastytrade 27.8%, Schwab 25.8%, MSSB 18.1% -> ~35%
    "marketable": 0.31,               # [RH] Jun 2026 option orders: market 3.20% + marketable limit 28.05% (non-marketable
                                      #   52.79%, other 15.95%); order-count share, the executed-volume share is likely higher
    "p_buy": 0.484,                   # [BPS] Table I: buys 46.6% / sells 49.6% / midpoint 3.8% of retail trades -> 46.6/96.2
    # [BPS] Table I trade-size buckets (share of trades): 1: 46.2%, 2-5: 30.9%, 6-10: 11.6%, 11-100: 10.7%, >100: 0.5%;
    # bucket means from the volume shares (6.6/13.9/14.9/54.7/9.9%) with the implied mean 0.462/0.066 = 7.0 contracts.
    "size_pmf": {1: .462, 3: .309, 9: .116, 36: .107, 139: .005},
    "pfof": 0.41,                     # [RH] Jun 2026 avg net payment from Citadel: market 34.94c, marketable limit 41.73c per
                                      #   contract; RH schedule $0.30-$1.20/contract by symbol spread; Robinhood options revenue
                                      #   ~$0.44/contract (Q2 2026: $342M / 774M contracts, press); MSSB flat $0.43
    "exch_fee": 0.07,                 # [CBOEF] Cboe market-maker Simple AIM Contra fee $0.07/contract from 2026-05-01
    "lit_fee": 0.48,                  # [CBOEF] when we trade on the lit book instead: MM electronic $0.23 + marketing fee $0.25
                                      #   (Penny classes) per contract
    "orf": 0.0,                       # [ORF] ORF ($0.01248/contract on Cboe from 2026-07-01) is assessed on customer-range
                                      #   trades, i.e. the retail side's clearing firm, not on our market-maker side
    "occ": 0.025,                     # [OCC] $0.025 per contract cleared
    "taf": 0.00329,                   # [TAF] FINRA TAF $0.00329 per option contract sold (2026)
    "sec_fee": 0.0000206,             # [S31] $20.60 per $1M of sale proceeds (option premium and stock) from 2026-04-04
    "alloc": 0.50,                    # [AIM] Cboe Rule 5.37(e): initiator gets 50% with one other participant at the best
                                      #   price (40% with two or more); we model one outside improver and auto-match
    "comp_kappa": 12.0,                # assumption, tuned so ~15-20% of auctions get outside improvement ([PIXL]: 23% of PIXL
                                      #   auctions improved on the initiator in Oct 2025, 11% in Apr 2026)
    "penny_rule_max": 49,             # [AIM] orders <= 49 contracts must be stopped one tick better when the NBBO is one tick
                                      #   wide: we send those to the lit book instead (see lit_share)
    "lit_share": 0.25,                # assumption: our affiliated MM's share at the touch when the order trades on the lit book
    "tick": 0.01,                     # [AIM] $0.01 auction increment (all five names are Penny classes)
    "edge_floor": 0.0,                # assumption: decline orders whose stop edge vs theo would be below this ($/share)
    "edge_frac": 0.6,                 # assumption: keep this share of (far touch - theo) as edge, improve the rest
    "skew": 0.5,                      # assumption: +-this share of the half-spread per unit of limit utilisation
    "vega_limit": 250_000.0,          # assumption: $ per vol point per underlying (~2x SPY's peak in a no-limit run)
    "gamma_limit": 2_000_000.0,       # assumption: $ P&L of a 1% move from gamma, 0.5 gamma (0.01 S)^2 100, per underlying
    "hedge_min_shares": 100,          # assumption: hedge the whole net delta each minute once |net delta| > 100 shares
    "stock_half_spread": 0.005,       # SIP NBBO is 1 cent wide for these five most of the day (Alpaca SIP quotes, 2026-10-12)
    "stock_fee_per_share": 0.0,       # assumption: wholesaler's own equity desk (no take fee, no PFOF)
}

# Half-spread ($) by option mid bucket, measured on the real Alpaca indicative chain snapshot at the 2026-10-12 close,
# nearest two expiries, +-10 strikes (`snapshot` recomputes it). Buckets: mid < .5, < 1, < 3, < 10, >= 10.
SPREAD_EDGES = np.array([0.5, 1.0, 3.0, 10.0])
SPREAD_TABLE = {"SPY": [.005, .005, .005, .13, .365], "QQQ": [.005, .025, .022, .092, .257],
                "AAPL": [.005, .03, .023, .087, .80], "NVDA": [.005, .008, .03, .13, .245],
                "TSLA": [.01, .01, .015, .075, .245]}


# ------------------------------------------------- pricing ----------------------------------------------------
def erfc(x):
    """Complementary error function, fractional error < 1.2e-7 (Numerical Recipes erfcc). numpy-only, Rust-portable."""
    x = np.asarray(x, float); z = np.abs(x); t = 1.0 / (1.0 + 0.5 * z)
    r = t * np.exp(-z * z - 1.26551223 + t * (1.00002368 + t * (0.37409196 + t * (0.09678418 + t * (-0.18628806 + t * (
        0.27886807 + t * (-1.13520398 + t * (1.48851587 + t * (-0.82215223 + t * 0.17087277)))))))))
    return np.where(x >= 0, r, 2.0 - r)


def ncdf(x):
    return 0.5 * erfc(-np.asarray(x, float) / math.sqrt(2.0))


def npdf(x):
    x = np.asarray(x, float); return np.exp(-0.5 * x * x) / math.sqrt(2.0 * math.pi)


def _d1d2(F, K, T, sig):
    sT = np.maximum(sig * np.sqrt(np.maximum(T, 0.0)), 1e-12)
    d1 = (np.log(F / K) + 0.5 * sT * sT) / sT
    return d1, d1 - sT, sT


def black(F, K, T, sig, df, call):
    """Black-76 price of a European option on forward F (call: bool array). T in years; T <= 0 gives intrinsic."""
    F, K, T, sig, df, call = np.broadcast_arrays(*(np.asarray(a, float) for a in (F, K, T, sig, df)), np.asarray(call, bool))
    d1, d2, sT = _d1d2(F, K, T, sig)
    c = df * (F * ncdf(d1) - K * ncdf(d2)); p = df * (K * ncdf(-d2) - F * ncdf(-d1))
    v = np.where(call, c, p)
    intr = df * np.where(call, np.maximum(F - K, 0.0), np.maximum(K - F, 0.0))
    return np.where((T <= 0) | (sT <= 1e-10), intr, np.maximum(v, intr * (T <= 0)))


def greeks(S, F, K, T, sig, df, call):
    """Spot greeks with F = S exp(b T): delta dV/dS, gamma d2V/dS2, vega dV/dsigma (per 1.00), theta dV/dt per year."""
    S, F, K, T, sig, df, call = np.broadcast_arrays(*(np.asarray(a, float) for a in (S, F, K, T, sig, df)), np.asarray(call, bool))
    Tp = np.maximum(T, 1e-9)
    d1, d2, sT = _d1d2(F, K, Tp, sig)
    g = F / S; n1 = npdf(d1)
    delta = np.where(call, g * df * ncdf(d1), g * df * (ncdf(d1) - 1.0))
    gamma = g * g * df * n1 / (F * sT)
    vega = df * F * n1 * np.sqrt(Tp)
    r = -np.log(df) / Tp; b = np.log(g) / Tp
    base = -F * df * n1 * sig / (2.0 * np.sqrt(Tp))
    theta = np.where(call, base - (b - r) * F * df * ncdf(d1) - r * K * df * ncdf(d2),
                     base + (b - r) * F * df * ncdf(-d1) + r * K * df * ncdf(-d2))
    dead = T <= 0
    return {k: np.where(dead, 0.0, v) if k != "delta" else np.where(dead, np.where(call, (F > K) * 1.0, -1.0 * (F < K)), v)
            for k, v in (("delta", delta), ("gamma", gamma), ("vega", vega), ("theta", theta))}


def implied_vol(price, F, K, T, df, call, lo=1e-3, hi=5.0, iters=60):
    """Vectorized bisection IV (price is monotone in sigma). NaN when the price is outside the no-arbitrage bounds."""
    price, F, K, T, df, call = np.broadcast_arrays(*(np.asarray(a, float) for a in (price, F, K, T, df)), np.asarray(call, bool))
    intr = df * np.where(call, np.maximum(F - K, 0.0), np.maximum(K - F, 0.0))
    upper = df * np.where(call, F, K)
    ok = (T > 0) & (price > intr + 1e-9) & (price < upper)
    a = np.full(price.shape, lo); z = np.full(price.shape, hi)
    for _ in range(iters):
        m = 0.5 * (a + z); high = black(F, K, T, m, df, call) > price
        z = np.where(high, m, z); a = np.where(high, a, m)
    iv = 0.5 * (a + z)
    return np.where(ok & (iv > lo * 1.01) & (iv < hi * 0.99), iv, np.nan)


def fit_smile(k, w, wt, prior=None, lam=0.0):
    """Weighted least squares w(k) = a + b k + c k^2 (total variance), c >= 0, optional ridge pull to a prior fit.
    Returns (coef[3], k_lo, k_hi) or None when there is too little data and no prior."""
    k = np.asarray(k, float); w = np.asarray(w, float); wt = np.asarray(wt, float)
    m = np.isfinite(k) & np.isfinite(w) & (wt > 0)
    if m.sum() < 4 and prior is None:
        return None
    X = np.stack([np.ones(m.sum()), k[m], k[m] ** 2], 1); W = wt[m]
    A = X.T @ (X * W[:, None]); y = X.T @ (W * w[m])
    if prior is not None and lam > 0:
        coef0, plo, phi = prior
        g = np.linspace(plo, phi, 5); Xg = np.stack([np.ones(5), g, g * g], 1); s = lam * max(W.sum(), 1e-12) / 5
        A = A + s * Xg.T @ Xg; y = y + s * Xg.T @ (Xg @ coef0)
    A = A + 1e-12 * np.eye(3) * max(np.trace(A), 1e-30)
    coef = np.linalg.solve(A, y)
    if coef[2] < 0:   # no concave smiles: refit linear
        A2 = A[:2, :2]; coef = np.append(np.linalg.solve(A2, y[:2]), 0.0)
    klo = float(np.min(k[m])) if m.any() else prior[1]; khi = float(np.max(k[m])) if m.any() else prior[2]
    return coef, klo, khi


def smile_vol(fit, k, T):
    coef, klo, khi = fit
    kk = np.clip(k, klo, khi)
    w = coef[0] + coef[1] * kk + coef[2] * kk * kk
    return np.sqrt(np.maximum(w, 1e-8) / np.maximum(T, 1e-9))


def half_spread(sym, mid):
    tab = np.asarray(SPREAD_TABLE.get(sym, SPREAD_TABLE["TSLA"]))
    return tab[np.searchsorted(SPREAD_EDGES, np.asarray(mid, float), side="right")]


# ------------------------------------------------- data ------------------------------------------------------
def _load_env():
    for d in (ROOT, *ROOT.parents[:3]):           # worktrees live under <repo>/.claude/worktrees/<name>
        p = d / ".env"
        if p.exists():
            for line in p.read_text().splitlines():
                if "=" in line and not line.lstrip().startswith("#"):
                    k, v = line.split("=", 1); os.environ.setdefault(k.strip(), v.strip().strip(chr(34)).strip(chr(39)))
            return


def _ctx():
    try:
        import certifi; return ssl.create_default_context(cafile=certifi.where())
    except ImportError:
        return ssl.create_default_context()


REQUESTS = [0]
MAX_PER_MIN = 60      # Basic allows 200/min per key and the key is shared with the live Fly engine (IEX stream + REST)
_last = [0.0]


def get(path, q, allow=(200,)):
    """GET a market-data endpoint (data.alpaca.markets only). Returns (status, json-or-text). Never logs headers."""
    _load_env()
    headers = {"APCA-API-KEY-ID": os.environ["APCA_API_KEY_ID"], "APCA-API-SECRET-KEY": os.environ["APCA_API_SECRET_KEY"]}
    req = urllib.request.Request(DATA + path + "?" + urllib.parse.urlencode(q), headers=headers)
    for attempt in range(8):
        wait = _last[0] + 60.0 / MAX_PER_MIN - time.time()
        if wait > 0: time.sleep(wait)
        _last[0] = time.time(); REQUESTS[0] += 1
        try:
            with urllib.request.urlopen(req, timeout=60, context=_ctx()) as r:
                return r.status, json.load(r)
        except urllib.error.HTTPError as e:
            if e.code == 429 or e.code >= 500:
                print(f"  {path}: HTTP {e.code}, retry {attempt + 1}", file=sys.stderr); time.sleep(min(60, 5 * 2 ** attempt)); continue
            return e.code, e.read().decode(errors="replace")[:200]
        except (urllib.error.URLError, TimeoutError, ConnectionError) as e:
            print(f"  {path}: {type(e).__name__}, retry {attempt + 1}", file=sys.stderr); time.sleep(min(60, 5 * 2 ** attempt))
    raise RuntimeError("data API retries exhausted")


def paged(path, q, key):
    out, tok = {}, None
    while True:
        qq = dict(q, **({"page_token": tok} if tok else {}))
        s, b = get(path, qq)
        if s != 200:
            raise RuntimeError(f"{path} -> {s}: {b}")
        for sym, v in (b.get(key) or {}).items():
            if isinstance(v, list): out.setdefault(sym, []).extend(v)
            else: out[sym] = v
        tok = b.get("next_page_token")
        if not tok:
            return out


def sessions(n_days, end=None):
    s = json.loads(CAL.read_text())["sessions"]
    end = end or dt.datetime.now(dt.timezone.utc).date().isoformat()
    now = time.time()
    done = [x for x in s if x[0] <= end and x[2] + 1800 < now]
    return done[-n_days:]


def occ(u, exp, call, K):
    return f"{u}{exp[2:4]}{exp[5:7]}{exp[8:10]}{'C' if call else 'P'}{int(round(K * 1000)):08d}"


def parse_occ(sym):
    i = len(sym) - 15
    return sym[:i], f"20{sym[i:i+2]}-{sym[i+2:i+4]}-{sym[i+4:i+6]}", sym[i + 6] == "C", int(sym[i + 7:]) / 1000.0


def iso(t):
    return dt.datetime.fromtimestamp(t, dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def ts(s):
    """RFC3339 with nanoseconds -> epoch seconds (float)."""
    s = s.rstrip("Z"); base, _, frac = s.partition(".")
    return dt.datetime.fromisoformat(base).replace(tzinfo=dt.timezone.utc).timestamp() + (float("0." + frac) if frac else 0.0)


def fetch_day(day, o, c, unders=UNDERLYINGS, n_strikes=10, n_exp=2, log=print):
    """Cache one session: SIP 1-minute bars for the underlyings and all trades of the nearest n_exp expiries,
    +-n_strikes listed strikes around the open. Files: data/options/hist/<day>/<U>.npz and stock.npz."""
    out = CACHE / "hist" / day; out.mkdir(parents=True, exist_ok=True)
    bars = paged("/v2/stocks/bars", dict(symbols=",".join(unders), timeframe="1Min", feed="sip", adjustment="raw",
                                          start=iso(o), end=iso(c + 900), limit=10000), "bars")
    st = {}
    for u in unders:
        b = bars.get(u, [])
        st[u] = np.array([[ts(x["t"]), x["o"], x["h"], x["l"], x["c"], x["vw"], x["v"]] for x in b], float)
    np.savez_compressed(out / "stock.npz", **st)
    cal = [x[0] for x in json.loads(CAL.read_text())["sessions"] if x[0] >= day][:12]
    for u in unders:
        s0 = st[u][0, 1]
        # 1) which expiries exist: daily bars of near-ATM calls for each upcoming session date
        cands = {occ(u, e, True, K): e for e in cal for K in (round(s0), round(s0 / 2.5) * 2.5, round(s0 / 5) * 5)}
        db = paged("/v1beta1/options/bars", dict(symbols=",".join(cands), timeframe="1Day", start=day, end=day, limit=10000), "bars")
        exps = sorted({cands[s] for s in db})[:n_exp]
        # 2) which strikes exist: daily bars on a 0.5 grid within +-8% of the open
        grid = np.arange(math.floor(s0 * 0.92 * 2) / 2, s0 * 1.08, 0.5)
        syms = [occ(u, e, cp, K) for e in exps for K in grid for cp in (True, False)]
        listed = set()
        for i in range(0, len(syms), 100):
            listed |= set(paged("/v1beta1/options/bars", dict(symbols=",".join(syms[i:i + 100]), timeframe="1Day",
                                                              start=day, end=day, limit=10000), "bars"))
        keep = []
        for e in exps:
            Ks = sorted({parse_occ(s)[3] for s in listed if parse_occ(s)[1] == e})
            j = int(np.searchsorted(Ks, s0)); Ks = Ks[max(0, j - n_strikes):j + n_strikes]
            keep += [occ(u, e, cp, K) for K in Ks for cp in (True, False)]
        # 3) all trades for those contracts during the session (+15 min for the SPY/QQQ 16:15 close)
        tr = {}
        for i in range(0, len(keep), 50):
            tr.update(paged("/v1beta1/options/trades", dict(symbols=",".join(keep[i:i + 50]), start=iso(o), end=iso(c + 900),
                                                            limit=10000), "trades"))
        idx = {s: i for i, s in enumerate(keep)}
        rows = [(idx[s], ts(x["t"]), x["p"], x["s"], ord(x["c"][0] if x["c"] else " "), ord(x["x"][0]))
                for s, v in tr.items() for x in v]
        rows.sort(key=lambda r: r[1])
        a = np.array(rows, float) if rows else np.zeros((0, 6))
        np.savez_compressed(out / f"{u}.npz", symbols=np.array(keep), c=a[:, 0].astype(np.int16), t=a[:, 1], p=a[:, 2],
                            s=a[:, 3].astype(np.int32), cond=a[:, 4].astype(np.uint8), x=a[:, 5].astype(np.uint8),
                            expiries=np.array(exps), open=o, close=c)
        log(f"{day} {u}: expiries {exps}, {len(keep)} contracts, {len(a)} trades, requests so far {REQUESTS[0]}")


def load_day(day, u):
    p = CACHE / "hist" / day
    z = np.load(p / f"{u}.npz"); st = np.load(p / "stock.npz")
    return {k: z[k] for k in z.files}, st[u]


# ------------------------------------------------- frames ----------------------------------------------------
def expiry_close(exp):
    for d, o, c in json.loads(CAL.read_text())["sessions"]:
        if d == exp:
            return c
    raise KeyError(exp)


def frames_from_trades(day, u, ewma_halflife=5.0):
    """Per-minute market state for one underlying from cached trades.
    Returns dict: t[M], S[M], K[C], call[C], texp[C], F[M,E-indexed per contract via F[M,C]], bid/ask/mid[M,C],
    vol[M,C] (single-leg contracts traded in minute m), auction prints."""
    z, sb = load_day(day, u)
    syms = list(z["symbols"]); o, c = float(z["open"]), float(z["close"])
    meta = [parse_occ(s) for s in syms]
    K = np.array([m[3] for m in meta]); call = np.array([m[2] for m in meta]); exps = [m[1] for m in meta]
    texp = np.array([expiry_close(e) for e in exps], float)
    M = int(round((c - o) / 60)); C = len(syms)
    tend = o + 60.0 * (np.arange(M) + 1)                     # state as of the end of minute m
    bt = sb[:, 0]; mi = np.clip(((bt - o) // 60).astype(int), -1, M)
    S = np.full(M, np.nan); Smid = np.full(M, np.nan)
    ok = (mi >= 0) & (mi < M); S[mi[ok]] = sb[ok, 4]; Smid[mi[ok]] = sb[ok, 5]
    for arr in (S, Smid):                                   # forward fill quiet minutes
        for m in range(M):
            if not np.isfinite(arr[m]): arr[m] = arr[m - 1] if m else sb[0, 1]
    cond = z["cond"]; good = np.isin(cond, [ord(x) for x in SINGLE_LEG])
    tm = ((z["t"] - o) // 60).astype(int); inwin = (tm >= 0) & (tm < M)
    g = good & inwin
    vol = np.zeros((M, C)); pv = np.zeros((M, C))
    np.add.at(vol, (tm[g], z["c"][g]), z["s"][g]); np.add.at(pv, (tm[g], z["c"][g]), z["s"][g] * z["p"][g])
    with np.errstate(invalid="ignore", divide="ignore"):
        vwap = pv / vol
    df = np.exp(-PARAMS["r"] * np.maximum(texp[None, :] - (tend[:, None] - 30), 0) / YEAR)
    Tmid = np.maximum(texp[None, :] - (tend[:, None] - 30), 60.0) / YEAR
    # forward basis rate per expiry from same-minute call/put VWAP pairs near the money (put-call parity)
    strikes = sorted(set(K)); b_rate = {}
    for e in sorted(set(exps)):
        num = []
        for k in strikes:
            ci = [i for i in range(C) if K[i] == k and call[i] and exps[i] == e]; pi = [i for i in range(C) if K[i] == k and not call[i] and exps[i] == e]
            if not ci or not pi or abs(k / S[0] - 1) > 0.01: continue
            ci, pi = ci[0], pi[0]; both = (vol[:, ci] > 0) & (vol[:, pi] > 0)
            if both.sum() == 0: continue
            Fi = k + (vwap[both, ci] - vwap[both, pi]) / df[both, ci]
            num += list(np.log(Fi / Smid[both]) / Tmid[both, ci])
        b_rate[e] = float(np.clip(np.median(num), -0.5, 0.5)) if len(num) >= 5 else 0.0
    brate = np.array([b_rate[e] for e in exps])
    F_mid = Smid[:, None] * np.exp(brate[None, :] * Tmid)
    iv = np.where(vol > 0, implied_vol(np.where(vol > 0, vwap, 1.0), F_mid, K[None, :], Tmid, df, call[None, :]), np.nan)
    # pool call and put IV per (expiry, strike): weight volume * vega, OTM side weighted 4x (ITM prints are noisier)
    gk = greeks(Smid[:, None], F_mid, K[None, :], Tmid, np.where(np.isfinite(iv), iv, 0.3), df, call[None, :])
    otm = np.where(call[None, :], K[None, :] >= F_mid, K[None, :] < F_mid)
    w = np.where(np.isfinite(iv), vol * gk["vega"] * np.where(otm, 4.0, 1.0), 0.0)
    pairs = {}
    for i in range(C): pairs.setdefault((exps[i], K[i]), []).append(i)
    a = 1 - 0.5 ** (1 / ewma_halflife)
    ivk = np.full((M, C), np.nan)
    for (e, k), ids in pairs.items():
        num = np.nansum(np.where(w[:, ids] > 0, w[:, ids] * iv[:, ids], 0), 1); den = w[:, ids].sum(1)
        s_num = s_den = 0.0; cur = np.full(M, np.nan)
        for m in range(M):
            s_num = (1 - a) * s_num + a * num[m] * 1e3; s_den = (1 - a) * s_den + a * den[m] * 1e3
            if s_den > 0: cur[m] = s_num / s_den
        for i in ids: ivk[:, i] = cur
    T = np.maximum(texp[None, :] - tend[:, None], 0.0) / YEAR
    dfe = np.exp(-PARAMS["r"] * T)
    F = S[:, None] * np.exp(brate[None, :] * T)
    mid = np.where(np.isfinite(ivk), black(F, K[None, :], T, np.where(np.isfinite(ivk), ivk, 0.3), dfe, call[None, :]), np.nan)
    hs = half_spread(u, np.nan_to_num(mid))
    tick = PARAMS["tick"]
    nt = np.maximum(np.round(2 * hs / tick), 1)                # spread width in ticks (1 tick = a penny-wide market)
    bid = np.round((mid - nt * tick / 2) / tick) * tick; ask = bid + nt * tick
    ask = np.where(bid < 0, nt * tick, ask); bid = np.maximum(bid, 0.0)
    au = (cond == ord("a")) & inwin
    prints = {"m": tm[au], "c": z["c"][au].astype(int), "p": z["p"][au], "s": z["s"][au]}
    return dict(u=u, day=day, t=tend, S=S, K=K, call=call, texp=texp, exps=np.array(exps), F=F, T=T, df=dfe,
                bid=bid, ask=ask, mid=mid, vol=vol, prints=prints, brate=brate, symbols=syms)


def fit_surface(fr, m, prev):
    """Fit one smile per expiry at minute m to the frame's mid IVs (OTM side). Returns {exp: fit}."""
    K, call, exps = fr["K"], fr["call"], fr["exps"]
    F, T, dfm, mid = fr["F"][m], fr["T"][m], fr["df"][m], fr["mid"][m]
    out = {}
    for e in np.unique(exps):
        sel = (exps == e) & np.isfinite(mid) & (mid > 0.02)
        sel &= np.where(call, K >= F, K < F)
        if T[exps == e][0] <= 0:
            out[e] = prev.get(e); continue
        ivs = implied_vol(mid[sel], F[sel], K[sel], T[sel], dfm[sel], call[sel])
        k = np.log(K[sel] / F[sel]); tt = T[sel]
        hs = np.maximum(fr["ask"][m][sel] - fr["bid"][m][sel], 0.01)
        vg = greeks(F[sel], F[sel], K[sel], tt, np.where(np.isfinite(ivs), ivs, .3), dfm[sel], call[sel])["vega"]
        wt = np.where(np.isfinite(ivs), vg / hs, 0.0)
        fit = fit_smile(k, ivs ** 2 * tt, wt, prior=prev.get(e), lam=0.3 if prev.get(e) is not None else 0.0)
        out[e] = fit if fit is not None else prev.get(e)
    return out


def theo_at(fr, m, surf):
    """Theo, IV and greeks for every contract at minute m from the surface (NaN where no fit yet)."""
    K, call, exps = fr["K"], fr["call"], fr["exps"]
    F, T, dfm, S = fr["F"][m], fr["T"][m], fr["df"][m], fr["S"][m]
    sig = np.full(len(K), np.nan)
    for e, fit in surf.items():
        if fit is None: continue
        s = exps == e; sig[s] = smile_vol(fit, np.log(K[s] / F[s]), np.maximum(T[s], 60 / YEAR))
    s0 = np.where(np.isfinite(sig), sig, 0.3)
    theo = np.where(np.isfinite(sig) | (T <= 0), black(F, K, T, s0, dfm, call), np.nan)
    gk = greeks(S, F, K, T, s0, dfm, call)
    return theo, sig, gk


def revalue(fr, m, S0, sig0, sig1):
    """Prices at minute m's time-to-expiry but the previous spot: with the previous vols, then with the new ones.
    The forward is the new forward scaled back to the old spot (keeps the implied carry)."""
    K, call, T, dfm = fr["K"], fr["call"], fr["T"][m], fr["df"][m]
    F = fr["F"][m] * S0 / fr["S"][m]
    a = np.where(np.isfinite(sig0), sig0, 0.3); b = np.where(np.isfinite(sig1), sig1, 0.3)
    v_t = np.where(np.isfinite(sig0) | (T <= 0), black(F, K, T, a, dfm, call), np.nan)
    v_tv = np.where(np.isfinite(sig1) | (T <= 0), black(F, K, T, b, dfm, call), np.nan)
    return v_t, v_tv


# ------------------------------------------------- book & attribution ----------------------------------------
class Book:
    """Option positions (contracts, + = long), stock hedge (shares), cash, and the P&L ledger."""
    KEYS = ("edge", "opt_delta", "stock", "gamma", "theta", "vega", "residual", "pfof", "fees", "hedge_cost")

    def __init__(self, C):
        self.pos = np.zeros(C); self.stock = 0.0; self.cash = 0.0; self.pnl = dict.fromkeys(self.KEYS, 0.0)
        self.contracts = 0.0; self.orders = 0; self.kinds = {}; self.edge_ticks = []

    def fill(self, c, qty, px, theo, fee_per_contract, pfof_contracts=None):
        """We trade qty contracts (+ buy from retail, - sell to retail) at px; the position is carried at theo.
        Fees: venue fee + OCC per contract; on our sales also FINRA TAF and Section 31 on the premium.
        PFOF is paid on pfof_contracts (default |qty|): the whole order when we initiated its auction."""
        P = PARAMS
        self.pos[c] += qty
        self.pnl["edge"] += -qty * (px - theo) * 100.0
        pf = (abs(qty) if pfof_contracts is None else pfof_contracts) * P["pfof"]
        fe = abs(qty) * (fee_per_contract + P["occ"] + P["orf"]) + (abs(qty) * (P["taf"] + P["sec_fee"] * px * 100) if qty < 0 else 0.0)
        self.pnl["pfof"] -= pf; self.pnl["fees"] -= fe
        self.cash -= qty * px * 100.0 + pf + fe                  # independent cash ledger (tests check it equals the P&L sum)
        self.contracts += abs(qty)

    def hedge(self, shares, S, half_spread, fee_per_share, sec_fee):
        self.stock += shares
        cost = abs(shares) * (half_spread + fee_per_share) + (sec_fee * abs(shares) * S if shares < 0 else 0.0)
        self.pnl["hedge_cost"] -= cost; self.cash -= shares * S + cost

    def mark(self, theo0, v_t, v_tv, theo1, gk0, dS):
        """Attribute the option book's mark-to-theo change over one step by sequential revaluation:
        theta = V(S0, t1, sig0) - V(S0, t0, sig0); vega = V(S0, t1, sig1) - V(S0, t1, sig0) (sticky strike);
        spot leg V(S1, t1, sig1) - V(S0, t1, sig1) = delta0 dS + 0.5 gamma0 dS^2 + residual (higher order)."""
        live = np.isfinite(theo0) & np.isfinite(theo1) & np.isfinite(v_t) & np.isfinite(v_tv) & (self.pos != 0)
        q = self.pos[live] * 100.0
        parts = {"theta": np.sum(q * (v_t[live] - theo0[live])), "vega": np.sum(q * (v_tv[live] - v_t[live])),
                 "opt_delta": np.sum(q * gk0["delta"][live]) * dS, "gamma": np.sum(q * 0.5 * gk0["gamma"][live]) * dS * dS}
        total = np.sum(q * (theo1[live] - theo0[live]))
        for k, v in parts.items(): self.pnl[k] += float(v)
        self.pnl["residual"] += float(total - sum(parts.values()))
        self.pnl["stock"] += self.stock * dS
        return float(total)

    def total(self):
        return float(sum(self.pnl.values()))


# ------------------------------------------------- simulation -------------------------------------------------
def draw_sizes(rng, n):
    ks = np.array(list(PARAMS["size_pmf"])); p = np.array(list(PARAMS["size_pmf"].values())); p = p / p.sum()
    return rng.choice(ks, size=n, p=p)


def auction(rng, side, bid, ask, theo, hs, risk_util, adds_risk, qty=1):
    """Wholesaler handling of one marketable retail order (side +1 = retail buys at the ask).
    Returns ("auction", px, share) | ("lit", px, share) | ("lost" | "limit" | "decline", None, 0).
    - Decline when the order adds risk beyond a limit, or the edge vs theo at the best allowed price is below the floor
      (the broker's order then goes to the exchange without us).
    - One-tick-wide NBBO and qty <= penny_rule_max: an AIM stop must be a full tick better (customer buys at the bid),
      so we do not auction; the order trades on the lit book and our quote at the touch gets lit_share.
    - Otherwise stop price = theo + side * (edge_frac * room +- skew * utilisation * half-spread), at or inside the
      NBBO, on the $0.01 grid. An outside responder improves one tick with probability 1 - exp(-edge_ticks / kappa);
      we auto-match (if still above the floor) and keep `alloc`, otherwise we lose the order."""
    P, tick = PARAMS, PARAMS["tick"]
    far = ask if side > 0 else bid
    room = side * (far - theo)                                  # $/share edge if filled at the far touch
    if adds_risk and risk_util >= 1.0:
        return ("limit", None, 0.0)
    if ask - bid <= tick + 1e-9 and qty <= P["penny_rule_max"]:
        return ("lit", far, P["lit_share"]) if room >= P["edge_floor"] else ("decline", None, 0.0)
    target = max(P["edge_frac"] * room + (1 if adds_risk else -1) * P["skew"] * min(risk_util, 1.0) * hs, P["edge_floor"])
    stop = theo + side * target
    stop = (math.ceil(stop / tick - 1e-9) if side > 0 else math.floor(stop / tick + 1e-9)) * tick
    stop = min(stop, ask) if side > 0 else max(stop, bid)       # at or inside the NBBO
    edge = side * (stop - theo)
    if edge < P["edge_floor"] - 1e-12:
        return ("decline", None, 0.0)
    if rng.random() < 1 - math.exp(-max(edge, 0) / tick / P["comp_kappa"]):
        better = stop - side * tick
        if side * (better - theo) < P["edge_floor"]:
            return ("lost", None, 0.0)
        return ("auction", better, P["alloc"])
    return ("auction", stop, 1.0)


def simulate(fr, flow="synthetic", seed=1, log=None):
    """Run one underlying-day. Returns the summary dict plus per-minute series for plots."""
    P = PARAMS; rng = np.random.default_rng(seed)
    M, C = fr["mid"].shape; book = Book(C); surf = {}
    prev = None; series = {"pnl": [], "delta": [], "vega": [], "gamma": [], "contracts": []}
    pr = fr["prints"]; by_m = {}
    if flow == "auction":
        for j in range(len(pr["m"])): by_m.setdefault(int(pr["m"][j]), []).append(j)
    scale = P["retail_share"] * P["wholesaler_share"] * P["marketable"]
    mean_size = sum(k * v for k, v in P["size_pmf"].items()) / sum(P["size_pmf"].values())
    for m in range(M):
        surf = fit_surface(fr, m, surf)
        theo, sig, gk = theo_at(fr, m, surf)
        S = fr["S"][m]
        if prev is not None:
            th0, gk0, S0, sig0, t0 = prev
            v_t, v_tv = revalue(fr, m, S0, sig0, sig)
            book.mark(th0, v_t, v_tv, theo, gk0, S - S0)
        # ---- order flow arriving during minute m, handled on minute-m state
        bid, ask = fr["bid"][m], fr["ask"][m]
        orders = []
        if flow == "synthetic":
            lam = fr["vol"][m] * scale / mean_size
            n = rng.poisson(lam)
            for c in np.nonzero(n)[0]:
                sz = draw_sizes(rng, n[c]); sd = np.where(rng.random(n[c]) < P["p_buy"], 1, -1)
                orders += [(int(c), int(s), int(q), None) for s, q in zip(sd, sz)]
        else:
            for j in by_m.get(m, []):                            # we initiated a wholesaler_share sample of the real auctions
                if rng.random() >= P["wholesaler_share"]: continue
                c = int(pr["c"][j]); mid = 0.5 * (bid[c] + ask[c])
                if not np.isfinite(mid) or pr["p"][j] == mid: continue
                orders.append((c, 1 if pr["p"][j] > mid else -1, int(pr["s"][j]), float(pr["p"][j])))
        rng.shuffle(orders)
        for c, side, qty, px_real in orders:
            if not (np.isfinite(theo[c]) and np.isfinite(bid[c]) and ask[c] > bid[c] >= 0) or fr["T"][m][c] <= 0:
                continue
            book.orders += 1
            vega_c = gk["vega"][c] * 100 / 100.0                  # $ per vol point per contract
            gam_c = 0.5 * gk["gamma"][c] * (0.01 * S) ** 2 * 100
            nv = float(np.nansum(book.pos * gk["vega"] * 100 / 100.0)); ng = float(np.nansum(book.pos * 0.5 * gk["gamma"] * (0.01 * S) ** 2 * 100))
            dq = -side * qty                                     # our position change
            adds = (nv * dq * vega_c > 0) or (ng * dq * gam_c > 0) or (nv == 0 and ng == 0)
            util = max(abs(nv) / P["vega_limit"], abs(ng) / P["gamma_limit"])
            hs = 0.5 * (ask[c] - bid[c])
            if px_real is not None:                              # auction print: we initiated and won at the print
                res = ("auction", px_real, 1.0) if not (adds and util >= 1.0) else ("limit", None, 0.0)
            else:
                res = auction(rng, side, bid[c], ask[c], theo[c], hs, util, adds, qty)
            kind, px, share = res
            book.kinds[kind] = book.kinds.get(kind, 0) + 1
            if kind == "auction" and share < 1: book.kinds["improved"] = book.kinds.get("improved", 0) + 1
            if kind in ("decline", "lost", "limit"): continue
            q = dq * share
            book.fill(c, q, px, theo[c], P["exch_fee"] if kind == "auction" else P["lit_fee"], qty if kind == "auction" else None)
            book.edge_ticks.append(side * (px - theo[c]) / P["tick"])
        # ---- delta hedge
        live = np.isfinite(theo) & (book.pos != 0)
        net = float(np.sum(book.pos[live] * gk["delta"][live] * 100)) + book.stock
        if abs(net) > P["hedge_min_shares"]:
            book.hedge(-round(net), S, P["stock_half_spread"], P["stock_fee_per_share"], P["sec_fee"]); net += -round(net)
        prev = (theo, gk, S, sig, fr["t"][m])
        nv = float(np.nansum(np.where(live, book.pos * gk["vega"], 0))); ng = float(np.nansum(np.where(live, book.pos * gk["gamma"] * 100, 0)))
        series["pnl"].append(round(book.total(), 2)); series["delta"].append(round(net, 1))
        series["vega"].append(round(nv, 1)); series["gamma"].append(round(ng, 2)); series["contracts"].append(book.contracts)
    # ---- close: expiring contracts settle at intrinsic on the close; the rest stay marked at theo
    th0, gk0, S0, sig0, t0 = prev
    expiring = fr["texp"] <= fr["t"][-1] + 1
    final = th0.copy()
    final[expiring] = np.where(fr["call"][expiring], np.maximum(S0 - fr["K"][expiring], 0), np.maximum(fr["K"][expiring] - S0, 0))
    book.pnl["residual"] += float(np.nansum(np.where(expiring & np.isfinite(th0), book.pos * 100 * (final - th0), 0)))
    et = np.array(book.edge_ticks) if book.edge_ticks else np.zeros(1)
    live = np.isfinite(th0) & ~expiring
    equity = book.cash + float(np.nansum(np.where(np.isfinite(final), book.pos * 100 * final, 0))) + book.stock * S0
    summ = {"equity_check": round(equity - book.total(), 6), "underlying": fr["u"], "day": fr["day"], "flow": flow, "orders": book.orders, "routes": book.kinds,
            "auction_improved_share": round(book.kinds.get("improved", 0) / max(book.kinds.get("auction", 0), 1), 3),
            "contracts": round(book.contracts, 1), "pnl": {k: round(v, 2) for k, v in book.pnl.items()}, "total": round(book.total(), 2),
            "per_contract": round(book.total() / max(book.contracts, 1), 3),
            "edge_per_contract": round(book.pnl["edge"] / max(book.contracts, 1), 3),
            "median_edge_ticks": round(float(np.median(et)), 2),
            "close_inventory": {"contracts_open": float(np.abs(book.pos[live]).sum()), "vega_per_pt": round(float(np.nansum(book.pos[live] * gk0["vega"][live])), 1),
                                "stock_shares": book.stock},
            "max_abs_vega_per_pt": round(float(np.max(np.abs(series["vega"]))) if series["vega"] else 0, 1),
            "max_abs_gamma_shares_per_$": round(float(np.max(np.abs(series["gamma"]))) if series["gamma"] else 0, 1)}
    return summ, series


# ------------------------------------------------- commands ---------------------------------------------------
def cmd_probe(a):
    tests = [("snapshots indicative", "/v1beta1/options/snapshots/SPY", {"feed": "indicative", "limit": 1}),
             ("snapshots opra", "/v1beta1/options/snapshots/SPY", {"feed": "opra", "limit": 1}),
             ("latest quotes indicative", "/v1beta1/options/quotes/latest", {"symbols": "SPY261016C00780000", "feed": "indicative"}),
             ("historical quotes", "/v1beta1/options/quotes", {"symbols": "SPY261016C00780000", "start": "2026-10-12T19:00:00Z", "limit": 1}),
             ("historical trades", "/v1beta1/options/trades", {"symbols": "SPY261016C00780000", "start": "2026-10-12T19:00:00Z", "limit": 1}),
             ("trades since 2024-03", "/v1beta1/options/trades", {"symbols": "SPY240315C00510000", "start": "2024-03-14T19:00:00Z", "limit": 1}),
             ("trades 2023-12 (pre-history)", "/v1beta1/options/trades", {"symbols": "SPY231215C00460000", "start": "2023-12-14T19:00:00Z", "limit": 1}),
             ("bars 1Min", "/v1beta1/options/bars", {"symbols": "SPY261016C00780000", "timeframe": "1Min", "start": "2026-10-12T19:00:00Z", "limit": 1}),
             ("trade conditions", "/v1beta1/options/meta/conditions/trade", {}), ("exchanges", "/v1beta1/options/meta/exchanges", {})]
    for name, path, q in tests:
        s, b = get(path, q)
        body = json.dumps(b)[:160] if s == 200 else b
        print(f"{name:30s} {s} {body}")


def cmd_fetch(a):
    for d, o, c in sessions(a.days, a.end):
        if (CACHE / "hist" / d / "TSLA.npz").exists() and not a.force:
            print(d, "cached"); continue
        fetch_day(d, o, c, n_strikes=a.strikes)
    print("requests", REQUESTS[0])


def cmd_prints(a):
    """Real trade-tape facts for the cached contract subset: volume share by condition, size distribution,
    call/put, expiry (0DTE) and moneyness mix."""
    out = {}
    for d, o, c in sessions(a.days, a.end):
        for u in UNDERLYINGS:
            try: z, sb = load_day(d, u)
            except FileNotFoundError: continue
            cond = z["cond"]; s = z["s"].astype(float); meta = [parse_occ(x) for x in z["symbols"]]
            call = np.array([m[2] for m in meta])[z["c"]]; zero = np.array([m[1] == d for m in meta])[z["c"]]
            K = np.array([m[3] for m in meta])[z["c"]]; S0 = sb[np.searchsorted(sb[:, 0], z["t"]).clip(0, len(sb) - 1), 4]
            otm = np.where(call, K > S0, K < S0)
            r = out.setdefault(u, {"vol": 0.0, "by_cond": {}, "sizes": {}, "call": 0.0, "dte0": 0.0, "otm": 0.0, "n": 0})
            r["vol"] += s.sum(); r["n"] += len(s); r["call"] += s[call].sum(); r["dte0"] += s[zero].sum(); r["otm"] += s[otm].sum()
            for ch in np.unique(cond):
                k = chr(ch); mm = cond == ch; e = r["by_cond"].setdefault(k, [0, 0.0]); e[0] += int(mm.sum()); e[1] += float(s[mm].sum())
                r["sizes"].setdefault(k, []).extend(s[mm].tolist())
    for u, r in out.items():
        print(f"\n{u}: {r['n']} prints, {r['vol']:.0f} contracts; calls {r['call']/r['vol']:.1%}, same-day expiry {r['dte0']/r['vol']:.1%}, OTM {r['otm']/r['vol']:.1%}")
        for k, (n, v) in sorted(r["by_cond"].items(), key=lambda kv: -kv[1][1]):
            sz = np.array(r["sizes"][k])
            print(f"  {k} {COND_NAMES.get(k, '?'):24s} prints {n/r['n']:6.1%} volume {v/r['vol']:6.1%}  size mean {sz.mean():6.1f} median {np.median(sz):4.0f} p90 {np.percentile(sz, 90):5.0f}  share size=1 {np.mean(sz == 1):5.1%}")
    if a.out:
        pathlib.Path(a.out).write_text(json.dumps({u: {k: v for k, v in r.items() if k != "sizes"} for u, r in out.items()}, indent=1))


_CHAIN = {}   # (underlying, day) -> (expiries, strike_lo, strike_hi) found by the first (discovery) call of the day


def snapshot_chain(u, n_exp=2, n_strikes=10):
    """Real indicative NBBO + Alpaca IV/greeks for the nearest n_exp expiries, +-n_strikes around the spot.
    The first call of the day discovers expiries/strikes (expiries within 10 days, strikes +-6%); later calls are a
    single page: expiration_date_gte/lte = first/last kept expiry and the kept strike window."""
    s, b = get("/v2/stocks/trades/latest", {"symbols": u, "feed": "iex"})
    spot = b["trades"][u]["p"]
    today = dt.datetime.now(dt.timezone.utc).date().isoformat()
    known = _CHAIN.get((u, today))
    if known and known[1] < spot < known[2]:
        exps, lo, hi = known
        q = {"expiration_date_gte": exps[0], "expiration_date_lte": exps[-1], "strike_price_gte": lo, "strike_price_lte": hi}
    else:
        q = {"expiration_date_gte": today, "expiration_date_lte": (dt.date.fromisoformat(today) + dt.timedelta(days=10)).isoformat(),
             "strike_price_gte": round(spot * 0.94, 2), "strike_price_lte": round(spot * 1.06, 2)}
    snaps = paged(f"/v1beta1/options/snapshots/{u}", dict(q, feed="indicative", limit=1000), "snapshots")
    exps = sorted({parse_occ(k)[1] for k in snaps})[:n_exp]
    keep = {}; bounds = []
    for e in exps:
        Ks = sorted({parse_occ(k)[3] for k in snaps if parse_occ(k)[1] == e}); j = int(np.searchsorted(Ks, spot))
        Ks = Ks[max(0, j - n_strikes):j + n_strikes]; bounds += [Ks[0], Ks[-1]]
        keep.update({k: v for k, v in snaps.items() if parse_occ(k)[1] == e and Ks[0] <= parse_occ(k)[3] <= Ks[-1]})
    if exps:
        _CHAIN[(u, today)] = (exps, min(bounds), max(bounds))
    return spot, keep


def cmd_snapshot(a):
    """Record one real chain snapshot, rebuild the spread table and compare our smile IVs with Alpaca's IVs."""
    CACHE.mkdir(parents=True, exist_ok=True); res = {}
    for u in UNDERLYINGS:
        spot, ch = snapshot_chain(u)
        rows = []
        for k, v in ch.items():
            q = v.get("latestQuote") or {}
            if q.get("bp", 0) > 0 and q.get("ap", 0) > q["bp"]:
                _, e, cp, K = parse_occ(k); rows.append((e, cp, K, q["bp"], q["ap"], v.get("impliedVolatility") or np.nan, ts(q["t"])))
        if not rows: continue
        mid = np.array([(r[3] + r[4]) / 2 for r in rows]); hs = np.array([(r[4] - r[3]) / 2 for r in rows])
        b = np.searchsorted(SPREAD_EDGES, mid, side="right")
        table = [round(float(np.median(hs[b == i])), 3) if (b == i).any() else None for i in range(5)]
        # our IV vs Alpaca's: forward from parity at the closest strike, smile fit on OTM mids
        diffs = []; tq = max(r[6] for r in rows)
        for e in sorted({r[0] for r in rows}):
            R = [r for r in rows if r[0] == e]; T = max(expiry_close(e) - tq, 300) / YEAR; df = math.exp(-PARAMS["r"] * T)
            byK = {}
            for r in R: byK.setdefault(r[2], {})[r[1]] = (r[3] + r[4]) / 2
            both = [K for K, d in byK.items() if len(d) == 2]
            if not both: continue
            K0 = min(both, key=lambda K: abs(byK[K][True] - byK[K][False])); F = K0 + (byK[K0][True] - byK[K0][False]) / df
            Ks = np.array([r[2] for r in R]); cp = np.array([r[1] for r in R]); md = np.array([(r[3] + r[4]) / 2 for r in R])
            ours = implied_vol(md, F, Ks, T, df, cp); otm = np.where(cp, Ks >= F, Ks < F)
            fit = fit_smile(np.log(Ks / F)[otm], (ours ** 2 * T)[otm], np.where(np.isfinite(ours[otm]), 1.0, 0))
            alp = np.array([r[5] for r in R])
            if fit is not None:
                sm = smile_vol(fit, np.log(Ks / F), T)
                diffs.append({"exp": e, "F": round(F, 2), "atm_iv_ours": round(float(smile_vol(fit, np.array([0.0]), T)[0]), 4),
                              "median_abs(ours_mid_iv - alpaca_iv)": round(float(np.nanmedian(np.abs(ours - alp))), 4),
                              "median_abs(smile - mid_iv) vol pts": round(float(np.nanmedian(np.abs(sm - ours)[otm])) * 100, 2)})
        res[u] = {"spot": spot, "contracts": len(ch), "spread_table": table, "quote_time": iso(tq), "iv_check": diffs}
        print(u, json.dumps(res[u]))
    stamp = dt.datetime.now(dt.timezone.utc).strftime("%Y%m%dT%H%M%S")
    (CACHE / f"snapshot-{stamp}.json").write_text(json.dumps(res, indent=1))
    print("requests", REQUESTS[0])


def cmd_record(a):
    """Poll real chain snapshots (nearest 2 expiries, +-10 strikes, 5 underlyings) every `every` s during the session.
    Appends compact rows to data/options/rec/<day>.jsonl.gz: {t, u, spot, q: {sym: [bid, ask, bs, as, iv]}}."""
    (CACHE / "rec").mkdir(parents=True, exist_ok=True)
    while True:
        now = time.time(); day = dt.datetime.now(dt.timezone.utc).date().isoformat()
        sess = [x for x in json.loads(CAL.read_text())["sessions"] if x[0] == day]
        if not sess or now > sess[0][2] + 60:
            print("no open session; stopping"); return
        if now < sess[0][1]:
            time.sleep(min(60, sess[0][1] - now)); continue
        with gzip.open(CACHE / "rec" / f"{day}.jsonl.gz", "at") as f:
            for u in UNDERLYINGS:
                spot, ch = snapshot_chain(u)
                q = {k: [v.get("latestQuote", {}).get("bp"), v.get("latestQuote", {}).get("ap"), v.get("latestQuote", {}).get("bs"),
                         v.get("latestQuote", {}).get("as"), v.get("impliedVolatility")] for k, v in ch.items()}
                f.write(json.dumps({"t": now, "u": u, "spot": spot, "q": q}) + "\n")
        time.sleep(max(1.0, a.every - (time.time() - now)))


def frames_from_recording(day, u):
    """Per-minute frames from recorded real snapshots (real indicative NBBO); flow volume from cached trades if present."""
    recs = [json.loads(l) for l in gzip.open(CACHE / "rec" / f"{day}.jsonl.gz", "rt")]
    recs = [r for r in recs if r["u"] == u]
    syms = sorted({k for r in recs for k in r["q"]}); idx = {s: i for i, s in enumerate(syms)}
    meta = [parse_occ(s) for s in syms]; K = np.array([m[3] for m in meta]); call = np.array([m[2] for m in meta])
    exps = np.array([m[1] for m in meta]); texp = np.array([expiry_close(e) for e in exps], float)
    o, c = [(x[1], x[2]) for x in json.loads(CAL.read_text())["sessions"] if x[0] == day][0]
    M = int(round((c - o) / 60)); C = len(syms); tend = o + 60.0 * (np.arange(M) + 1)
    bid = np.full((M, C), np.nan); ask = np.full((M, C), np.nan); S = np.full(M, np.nan)
    for r in recs:
        m = int((r["t"] - o) // 60)
        if 0 <= m < M:
            S[m] = r["spot"]
            for k, v in r["q"].items():
                if v[0] and v[1]: bid[m, idx[k]], ask[m, idx[k]] = v[0], v[1]
    for arr in (S, bid, ask):
        for m in range(1, M):
            bad = ~np.isfinite(arr[m]); arr[m][bad] = arr[m - 1][bad] if arr.ndim > 1 else arr[m - 1]
    T = np.maximum(texp[None, :] - tend[:, None], 0.0) / YEAR; df = np.exp(-PARAMS["r"] * T)
    mid = 0.5 * (bid + ask); F = np.repeat(S[:, None], C, 1)
    for e in np.unique(exps):                                 # forward from parity per minute at the closest pair
        for m in range(M):
            s = exps == e; Ks = np.unique(K[s]); best = None
            for k in Ks:
                ci = np.nonzero(s & call & (K == k))[0]; pi = np.nonzero(s & ~call & (K == k))[0]
                if len(ci) and len(pi) and np.isfinite(mid[m, ci[0]]) and np.isfinite(mid[m, pi[0]]):
                    d = mid[m, ci[0]] - mid[m, pi[0]]
                    if best is None or abs(d) < abs(best[1]): best = (k, d)
            if best: F[m, s] = best[0] + best[1] / df[m, s]
    vol = np.zeros((M, C)); prints = {"m": np.zeros(0, int), "c": np.zeros(0, int), "p": np.zeros(0), "s": np.zeros(0)}
    try:
        z, _ = load_day(day, u); ti = {s: i for i, s in enumerate(z["symbols"])}
        g = np.isin(z["cond"], [ord(x) for x in SINGLE_LEG]); tm = ((z["t"] - o) // 60).astype(int)
        for j in np.nonzero(g & (tm >= 0) & (tm < M))[0]:
            s = z["symbols"][z["c"][j]]
            if s in idx: vol[tm[j], idx[s]] += z["s"][j]
    except FileNotFoundError:
        print(f"{day} {u}: no cached trades, synthetic flow uses a flat 1 contract/min/contract rate", file=sys.stderr)
        vol[:] = 1.0
    return dict(u=u, day=day, t=tend, S=S, K=K, call=call, texp=texp, exps=exps, F=F, T=T, df=df, bid=bid, ask=ask, mid=mid,
                vol=vol, prints=prints, brate=None, symbols=syms)


# ------------------------------------------------- live-module reference (src/options_wholesale.rs) -----------
def frame_from_snapshot(snaps, spot, t, texp_of, prev=None):
    """One-poll frame (M = 1) from an Alpaca options snapshot response, the way the Rust live module builds it:
    real indicative bid/ask (a missing side keeps `prev` frame's quote, as frames_from_recording forward-fills), forward per expiry from put-call parity at the strike with the smallest |call - put|
    mid gap (spot if no pair), T to the expiry's session close. `texp_of`: {expiry date: close epoch s}."""
    syms = sorted(snaps); meta = [parse_occ(s) for s in syms]
    K = np.array([m[3] for m in meta]); call = np.array([m[2] for m in meta]); exps = np.array([m[1] for m in meta])
    texp = np.array([texp_of[e] for e in exps], float); C = len(syms)
    bid = np.full((1, C), np.nan); ask = np.full((1, C), np.nan)
    for i, s in enumerate(syms):
        q = snaps[s].get("latestQuote") or {}
        if q.get("bp") and q.get("ap"): bid[0, i], ask[0, i] = q["bp"], q["ap"]
        elif prev is not None and s in prev["symbols"]:
            j = prev["symbols"].index(s); bid[0, i], ask[0, i] = prev["bid"][0, j], prev["ask"][0, j]
    T = np.maximum(texp[None, :] - t, 0.0) / YEAR; df = np.exp(-PARAMS["r"] * T)
    mid = 0.5 * (bid + ask); F = np.full((1, C), float(spot))
    for e in np.unique(exps):
        s = exps == e; best = None
        for k in np.unique(K[s]):
            ci = np.nonzero(s & call & (K == k))[0]; pi = np.nonzero(s & ~call & (K == k))[0]
            if len(ci) and len(pi) and np.isfinite(mid[0, ci[0]]) and np.isfinite(mid[0, pi[0]]):
                d = mid[0, ci[0]] - mid[0, pi[0]]
                if best is None or abs(d) < abs(best[1]): best = (k, d)
        if best: F[0, s] = best[0] + best[1] / df[0, s]
    return dict(u=parse_occ(syms[0])[0], day="", t=np.array([t]), S=np.array([float(spot)]), K=K, call=call, texp=texp, exps=exps,
                F=F, T=T, df=df, bid=bid, ask=ask, mid=mid, vol=np.zeros((1, C)), prints=None, brate=None, symbols=syms)


class FixedRng:
    """rng.random() returning a fixed sequence (golden auction cases)."""
    def __init__(self, xs): self.xs = list(xs)
    def random(self): return self.xs.pop(0)


def synthetic_snapshot(rng, spot, t, exps, strikes, vol0=0.18, skew=-0.3, curv=2.0, carry=0.02, vol_base=None):
    """Alpaca-shaped snapshot (latestQuote, dailyBar) for a smile vol0 + skew k + curv k^2 on a penny grid."""
    out = {}
    for e, texp in exps.items():
        T = max(texp - t, 0) / YEAR; df = math.exp(-PARAMS["r"] * T); F = spot * math.exp(carry * T)
        for K in strikes:
            for cp in (True, False):
                k = math.log(K / F); sig = vol0 + skew * k + curv * k * k
                mid = float(black(F, K, T, sig, df, cp)); h = max(0.005, 0.015 * mid)
                bp_ = max(math.floor((mid - h) / .01 + 1e-9) * .01, 0.0); ap = max(math.ceil((mid + h) / .01 - 1e-9) * .01, bp_ + .01)
                sym = occ("SPY", e, cp, K)
                v = (vol_base or {}).get(sym, 0) + int(rng.integers(0, 400))
                out[sym] = {"latestQuote": {"bp": round(bp_, 2), "ap": round(ap, 2), "bs": int(rng.integers(1, 300)), "as": int(rng.integers(1, 300)),
                                            "t": iso(t - float(rng.uniform(0, 20)))},
                            "dailyBar": {"v": v}}
    return out


def cmd_golden(a):
    """tests/fixtures/options_golden.json: pricing, IV, smile, auction, snapshot pipeline and ledger reference values
    for the Rust port (src/options_wholesale.rs, tests options_golden_*)."""
    rng = np.random.default_rng(5); out = {"note": "generated by python/options_wholesale.py golden; see docs/options-wholesaler.md"}
    xs = [-6.0, -2.5, -1.0, -0.3, 0.0, 0.2, 0.7, 1.5, 3.0, 5.5]
    out["erfc"] = [[x, float(erfc(x))] for x in xs]
    rows = []
    for F in (95.0, 100.0, 250.0):
        for K in (80.0, 100.0, 260.0):
            for T in (0.0, 1 / 365 / 24, 5 / 365, 0.5):
                for sig in (0.15, 0.6):
                    for cp in (True, False):
                        df = math.exp(-PARAMS["r"] * T); S = F * 0.995
                        px = float(black(F, K, T, sig, df, cp)); g = greeks(S, F, K, T, sig, df, cp)
                        iv = float(implied_vol(px, F, K, T, df, cp))
                        rows.append([F, K, T, sig, df, cp, S, px, float(g["delta"]), float(g["gamma"]), float(g["vega"]), float(g["theta"]),
                                     None if not np.isfinite(iv) else iv])
    out["pricing"] = rows
    k = np.linspace(-.08, .1, 13); T = 0.02; w = (0.04 - 0.1 * k + 0.5 * k * k) * T + rng.normal(0, 1e-5, 13); wt = rng.uniform(0.5, 2, 13)
    f1 = fit_smile(k, w, wt); w2 = w.copy(); w2[3] = np.nan
    f2 = fit_smile(k, w2, wt, prior=f1, lam=0.3)
    f3 = fit_smile(k, (0.04 + 0.1 * k - 2.0 * k * k) * T, wt)      # concave: refit linear
    ser = lambda f: {"coef": [float(x) for x in f[0]], "lo": f[1], "hi": f[2]}
    out["smile"] = {"k": k.tolist(), "w": w.tolist(), "w2": [None if not np.isfinite(x) else x for x in w2], "wt": wt.tolist(), "T": T,
                    "fit": ser(f1), "fit_prior": ser(f2), "fit_concave": ser(f3), "concave_w": ((0.04 + 0.1 * k - 2.0 * k * k) * T).tolist(),
                    "vol": [float(smile_vol(f1, np.array([x]), T)[0]) for x in (-0.2, -0.05, 0.0, 0.03, 0.3)]}
    cases = [(+1, 1.54, 1.55, 1.543, .005, 0.0, True, 3, [0.5]), (-1, 2.00, 2.10, 2.04, .05, 0.0, False, 5, [0.9]),
             (-1, 2.00, 2.10, 2.04, .05, 0.0, False, 5, [0.01]), (+1, 2.0, 2.1, 2.05, .05, 1.2, True, 5, [0.5]),
             (+1, 2.0, 2.1, 2.20, .05, 0.0, False, 5, [0.5]), (+1, 2.0, 2.1, 2.05, .05, 0.5, True, 60, [0.99]),
             (+1, 2.0, 2.1, 2.05, .05, 0.5, False, 60, [0.001]), (-1, 0.40, 0.55, 0.47, .075, 0.9, True, 9, [0.3]),
             (+1, 3.10, 3.40, 3.37, .15, 0.0, True, 12, [0.0001])]
    out["auction"] = [[*c[:8], c[8][0], list(auction(FixedRng(c[8]), *c[:7], qty=c[7]))] for c in cases]
    # snapshot pipeline: two polls 30 s apart, two expiries, 21 strikes, then a fixed ledger scenario
    t0 = 1_800_000_000.0; exps = {"2027-01-15": t0 + 0.3 * 86400, "2027-01-16": t0 + 1.3 * 86400}
    strikes = [650.0 + i for i in range(21)]
    s1 = synthetic_snapshot(rng, 660.0, t0, exps, strikes)
    s1[occ("SPY", "2027-01-16", False, 650.0)]["latestQuote"]["bp"] = 0          # a missing bid
    vb = {s: v["dailyBar"]["v"] for s, v in s1.items()}
    s2 = synthetic_snapshot(rng, 661.3, t0 + 30, exps, strikes, vol0=0.185, vol_base=vb)
    polls = []; surf = {}; prev = None; fr = None
    book = Book(len(s1)); fills = [(5, -3.0, None), (30, 2.0, None), (47, -10.0, None), (60, -0.5, None)]
    for i, (snap, spot, t) in enumerate(((s1, 660.0, t0), (s2, 661.3, t0 + 30))):
        fr = frame_from_snapshot(snap, spot, t, exps, prev=fr)
        surf = fit_surface(fr, 0, surf); theo, sig, gk = theo_at(fr, 0, surf)
        if prev is not None:
            th0, gk0, S0, sig0 = prev
            v_t, v_tv = revalue(fr, 0, S0, sig0, sig); book.mark(th0, v_t, v_tv, theo, gk0, spot - S0)
        if i == 0:
            for c, q, _ in fills:
                px = fr["ask"][0][c] if q < 0 else fr["bid"][0][c]
                book.fill(c, q, px, theo[c], PARAMS["exch_fee"], abs(q) * 2 if c == 47 else None)
        live = np.isfinite(theo) & (book.pos != 0)
        net = float(np.sum(book.pos[live] * gk["delta"][live] * 100)) + book.stock
        if abs(net) > PARAMS["hedge_min_shares"]:
            book.hedge(-round(net), spot, PARAMS["stock_half_spread"], PARAMS["stock_fee_per_share"], PARAMS["sec_fee"])
        prev = (theo, gk, spot, sig)
        nz = lambda x: [None if not np.isfinite(v) else float(v) for v in x]
        polls.append({"t": t, "spot": spot, "symbols": fr["symbols"], "F": nz(fr["F"][0]), "theo": nz(theo), "sig": nz(sig),
                      "delta": nz(gk["delta"]), "gamma": nz(gk["gamma"]), "vega": nz(gk["vega"]), "theta": nz(gk["theta"]),
                      "fits": {e: (ser(f) if f is not None else None) for e, f in surf.items()}, "net_delta": net,
                      "pnl": dict(book.pnl), "cash": book.cash, "stock": book.stock})
    th, _, S, _ = prev
    equity = book.cash + float(np.nansum(np.where(np.isfinite(th), book.pos * 100 * th, 0))) + book.stock * S
    out["pipeline"] = {"texp": exps, "snapshots": [s1, s2], "fills": [[c, q] for c, q, _ in fills], "pfof_double": 47, "polls": polls,
                       "equity": equity, "total": book.total(), "params": {k: v for k, v in PARAMS.items() if k != "size_pmf"}}
    pathlib.Path(a.out).write_text(json.dumps(out, separators=(",", ":")))
    print(f"wrote {a.out} ({os.path.getsize(a.out) / 1e3:.0f} KB); equity - ledger = {equity - book.total():.2e}")


def cmd_sim(a):
    for kv in a.set:
        k, v = kv.split("=", 1); PARAMS[k] = float(v)
    results = []
    days = [a.day] if a.day else [d for d, _, _ in sessions(a.days, a.end)]
    unders = a.under.split(",") if a.under else UNDERLYINGS
    for d in days:
        for u in unders:
            try:
                fr = frames_from_recording(d, u) if a.source == "rec" else frames_from_trades(d, u)
            except FileNotFoundError:
                print(d, u, "no data (run fetch / record first)", file=sys.stderr); continue
            t0 = time.time(); summ, series = simulate(fr, flow=a.flow, seed=a.seed)
            summ["sec"] = round(time.time() - t0, 1); results.append((summ, series))
            p = summ["pnl"]
            rt = summ["routes"]
            print(f"{d} {u:4s} orders {summ['orders']:6d} auct {rt.get('auction', 0):6d} (impr {summ['auction_improved_share']:.0%}) lit {rt.get('lit', 0):6d} decl {rt.get('decline', 0):5d} limit {rt.get('limit', 0):5d} lost {rt.get('lost', 0):4d} contracts {summ['contracts']:8.0f} "
                  f"total ${summ['total']:9.0f} (${summ['per_contract']:.3f}/ct) edge ${p['edge']:8.0f} PFOF ${p['pfof']:7.0f} fees ${p['fees']:6.0f} "
                  f"hedgeΔ ${p['opt_delta'] + p['stock']:7.0f} gamma ${p['gamma']:7.0f} theta ${p['theta']:7.0f} vega ${p['vega']:7.0f} resid ${p['residual']:6.0f} "
                  f"hedgecost ${p['hedge_cost']:5.0f} maxvega {summ['max_abs_vega_per_pt']:.0f}", flush=True)
    if not results: return
    tot = {k: sum(r[0]["pnl"][k] for r in results) for k in Book.KEYS}; ct = sum(r[0]["contracts"] for r in results)
    byday = {}
    for s, _ in results: byday[s["day"]] = byday.get(s["day"], 0) + s["total"]
    print("\nper day:", {d: round(v) for d, v in byday.items()})
    print("totals:", {k: round(v) for k, v in tot.items()}, f"contracts {ct:.0f}, net ${sum(tot.values()):.0f}, ${sum(tot.values()) / max(ct, 1):.3f}/contract, "
          f"edge ${tot['edge'] / max(ct, 1):.3f}/ct, PFOF ${-tot['pfof'] / max(ct, 1):.3f}/ct")
    if a.out:
        pathlib.Path(a.out).write_text(json.dumps({"params": PARAMS, "results": [s for s, _ in results], "per_day": byday,
                                                   "totals": tot, "contracts": ct}, indent=1, default=float))


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0]); sub = ap.add_subparsers(dest="cmd", required=True)
    sub.add_parser("probe")
    for name in ("fetch", "prints", "sim"):
        p = sub.add_parser(name); p.add_argument("--days", type=int, default=5); p.add_argument("--end", default=None)
        if name == "fetch": p.add_argument("--strikes", type=int, default=10); p.add_argument("--force", action="store_true")
        if name in ("prints", "sim"): p.add_argument("--out", default=None)
        if name == "sim":
            p.add_argument("--flow", choices=("synthetic", "auction"), default="synthetic"); p.add_argument("--seed", type=int, default=1)
            p.add_argument("--source", choices=("hist", "rec"), default="hist"); p.add_argument("--day", default=None); p.add_argument("--under", default=None)
            p.add_argument("--set", action="append", default=[], help="override a PARAMS number, e.g. --set gamma_limit=1e6")
    sub.add_parser("snapshot")
    p = sub.add_parser("golden"); p.add_argument("--out", default=str(ROOT / "tests" / "fixtures" / "options_golden.json"))
    p = sub.add_parser("record"); p.add_argument("--every", type=float, default=30.0)
    a = ap.parse_args(argv)
    {"probe": cmd_probe, "fetch": cmd_fetch, "prints": cmd_prints, "snapshot": cmd_snapshot, "record": cmd_record, "sim": cmd_sim, "golden": cmd_golden}[a.cmd](a)


if __name__ == "__main__":
    main()
