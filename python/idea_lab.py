"""Offline idea lab: evaluate candidate signal ideas the same disciplined way every time and keep a leaderboard.
Research only; nothing here runs live, trades, fetches data or reads API keys.

Usage: .venv/bin/python python/idea_lab.py [data/bars5_4y.npz] [--out data/idea_lab.json] [--ideas a,b,...]
       [--seeds-intraday 16] [--seeds-swing 32]

An idea is an Idea(name, horizon, columns, fn, doc): fn(ctx, d) returns a (NB, N, len(columns)) array of extra
feature columns for session index d (row k = the bar starting 5k minutes after the open, N = symbols in ctx.syms).
Row k may use only today's bars 0..k and earlier sessions (tests/test_idea_lab.py shuffles every later bar and
checks nothing changes). Non-finite outputs become 0. horizon is the label the ridge is trained on and picks the
live book whose policy it is judged under:
- "30m" / "60m": entry at the open of the bar after the scored bar, exit at the open 30 / 60 minutes later
  (research_features.samples / research_costs.train). Judged under the Patient policy (research_costs.sim best
  cost-aware config, src/books.rs): decide hourly 09:45 ... 14:45, enter above the 99.5th pct of validation scores,
  top 5 long at 10%, keep while score > 0, min hold 90 minutes, flat 10 minutes before the close.
- "1d": the next session's last close over the open of the bar after the scored bar (research_swing.labels "1d",
  retrain.swing_label). Judged under the Swing policy (retrain.simulate_swing / research_swing.sim): decide at the
  live hourly slots (retrain.SWING_DECISIONS), enter above the 98th pct of validation scores at those decisions,
  top 5 long at 10% of a constant book, fixed 5-session hold, carried overnight.
Every idea is base 10 + its columns vs base 10 alone on the SAME horizon and policy:
- split: sessions 60/20/20 by date, as every research script: train < a, val a+1 .. b-1, test b+1 .. end
  (1d: train rows end PURGE sessions before val and val-IC rows end PURGE sessions before test, as research_swing).
- model: the live ridge recipe (z-scored features, lambda in 1..1e4 by validation rank IC), fitted from running
  moments over every training bar (retrain.Moments / retrain.fit, identical to intraday.fit).
- held-out rows are kept only on the 15-minute decision grid (bars 2, 5, 8, ... = the live slots; every policy
  decision is on it), so validation / test IC and the 99.5th-pct threshold are computed on that 1/3 subsample.
- costs: 5 bp per side. random: the same policy with scores shuffled across available names at every decision
  (16 books intraday as research_costs, 32 swing as research_swing), gap = model - mean random, p = block bootstrap
  (research_pairs.block_boot_p) of the daily gap.
- bar (research_costs / research_swing): positive after costs on val and test, beats its random book on both, test
  gap p < 0.05, >= 50 test trades. An idea PASSes only if it also beats base on val and test bp/day
  (research_features). The leaderboard is ordered by VALIDATION gap only; test is reported, never used to rank.
Many ideas are tried per run, so a PASS is multiple-testing luck until confirmed (more data, the next runs, a
fresh period); the table flags it "needs confirmation" and whether it also clears p < 0.05 / ideas tried.

Results append to data/idea_lab.json ({"runs": [...]}, one dated entry per run) and print as a compact table.

Memory (aimed at the 256 MB Fly box): bars stream from the npz one symbol at a time into dense (session, bar, symbol)
grids (float32, ~47 MB for 30 symbols x 4 years; float32 prices move returns by ~1e-7 relative); one pass over
sessions computes the base features (retrain.features_arrays, the live code path) and every idea's columns per
session, adds training rows to running moments and keeps held-out rows only on the decision grid as float32 (~35 MB
for 9 ideas); highs / lows / volume are then released; scoring and the bootstrap work in chunks. Peak RSS is printed
and stored with each run. Measured on the Mac, 30 symbols x 1000 sessions, 9 ideas: ~14 s, max RSS 180-190 MB
(macOS keeps freed pages resident), peak phys footprint 126 MB.

Plugging into the nightly job (NOT wired in): retrain.py already holds a year of bars for the live universe. After its
recipes, it could call run(ctx_from_bars(bars), IDEAS) on the same bars (or the cached 4-year npz), append the run
with append_run(), and log the leaderboard line. An idea that PASSes on several consecutive nightly runs and on a
fresh period would then become a new challenger recipe in retrain.RECIPES (its own challenger file, judged by its
own shadow book and random baseline) -- never auto-promoted; promotion stays manual (python/promotion.py).
"""
import argparse, datetime as dt, json, pathlib, sys, time, warnings
from types import SimpleNamespace
from dataclasses import dataclass
from typing import Callable
import numpy as np

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import intraday as I
import retrain as R
import research_swing as RS

NB = 78                       # 5-minute bars in a full session
SUB = np.arange(2, NB, 3)     # held-out rows kept: bars ending at 09:45, 10:00, ... (the live 15-minute slots)
NBS = len(SUB)
POS, W, COST = I.POSITIONS, I.WEIGHT, I.COST
LAMBDAS = [1, 10, 100, 1000, 10000]
PURGE = RS.PURGE
HORIZON_BARS = {"30m": 6, "60m": 12}
PATIENT = {"slot": 60, "q": 0.995, "keep": 0.0, "min_hold": 90}  # research_costs best config / src/books.rs Patient
SWING = {"q": R.SWING_Q, "hold": R.SWING_HOLD}
FIELDS = ("o", "h", "l", "c", "v")
# Sector ETF for the cross-sectional reversal idea; ETFs and anything unlisted are measured against SPY.
SECTOR = {"AAPL": "XLK", "MSFT": "XLK", "NVDA": "XLK", "AMD": "XLK", "AVGO": "XLK", "AMZN": "XLY", "TSLA": "XLY",
          "META": "XLC", "GOOGL": "XLC", "NFLX": "XLC", "JPM": "XLF", "COST": "XLP", "LLY": "XLV", "UNH": "XLV", "XOM": "XLE"}


# ---------------------------------------------------------------- data
class Ctx:
    """Dense grids for one run: O, H, L, C, V (sessions, NB, N), NaN where a symbol has no bar; close (sessions,)
    minutes after the open; dates. Daily summaries are derived here from the grids; the prior_* / vol20 / rv20 rows
    at index d use sessions < d only (so ideas can read row d directly)."""

    def __init__(self, syms, dates, close, O, H, L, C, V):
        self.syms, self.dates, self.close = list(syms), list(dates), np.asarray(close, np.int32)
        self.O, self.H, self.L, self.C, self.V = O, H, L, C, V
        self.nd, self.N = O.shape[0], O.shape[2]
        self.j = {s: i for i, s in enumerate(self.syms)}
        self.spy = self.j.get("SPY", 0)
        self.sector = np.array([self.j.get(SECTOR.get(s, "SPY"), self.spy) for s in self.syms])
        ok = np.isfinite(O)
        has = ok.any(1)
        first_k, last_k = ok.argmax(1), NB - 1 - ok[:, ::-1].argmax(1)
        take = lambda G, k: np.where(has, np.take_along_axis(G, k[:, None, :], 1)[:, 0], np.nan)
        self.first, self.last = take(O, first_k), take(C, last_k)               # session's first open / last close
        self.dhi, self.dlo = np.fmax.reduce(H, 1).astype(float), np.fmin.reduce(L, 1).astype(float)  # NaN-skipping
        ff = self.last.copy()
        for d in range(1, self.nd):
            m = ~np.isfinite(ff[d]); ff[d, m] = ff[d - 1, m]
        self.ff = ff                                                             # forward-filled last close
        nan = np.full((1, self.N), np.nan)
        self.prior_close = np.vstack([nan, ff[:-1]])                             # last close before session d
        with np.errstate(all="ignore"):
            lr = np.vstack([nan, ff[1:] / ff[:-1] - 1])                          # close d-1 -> d
        rv = np.full((self.nd, self.N), np.nan)                                  # session's realized 5m vol
        for d in range(self.nd):
            r = bar_returns(C[d])
            n = np.isfinite(r).sum(0)
            rv[d] = np.where(n >= 3, np.sqrt(np.nansum(r ** 2, 0) / np.maximum(n, 1)), np.nan)
        self.vol20 = trailing(lr, 20, np.nanstd, min_obs=10)
        self.rv20 = trailing(rv, 20, np.nanmean, min_obs=5)
        self._today = None

    def today(self, d):
        """Today's bars for session d: o, h, l, c, v (NB, N) views plus cff (close forward-filled across missing bars,
        NaN before the first bar) and first (first open). Row k of every cumulative helper uses bars <= k only."""
        if self._today is None or self._today[0] != d:
            t = SimpleNamespace(o=self.O[d], h=self.H[d], l=self.L[d], c=self.C[d], v=self.V[d],
                                   cff=ffill_bars(self.C[d]), first=self.first[d])
            self._today = (d, t)
        return self._today[1]

    def release_hlv(self):
        """Drop highs / lows / volume once every feature is built (labels and policies need opens / closes only)."""
        self.H = self.L = self.V = None
        self._today = None


def ffill_bars(c):
    """Forward-fill a (NB, N) close grid along bars; NaN before each symbol's first bar."""
    ok = np.isfinite(c)
    idx = np.where(ok, np.arange(c.shape[0])[:, None], 0)
    np.maximum.accumulate(idx, axis=0, out=idx)
    out = c[idx, np.arange(c.shape[1])[None, :]]
    out[~np.maximum.accumulate(ok, axis=0)] = np.nan
    return out


def bar_returns(c):
    """(NB, N) 5-minute close-to-close returns of one session (across missing bars); NaN at missing bars and bar 0."""
    cf = ffill_bars(c)
    r = np.full(c.shape, np.nan)
    with np.errstate(all="ignore"):
        r[1:] = cf[1:] / cf[:-1] - 1
    r[~np.isfinite(c)] = np.nan
    return r


def trailing(x, n, fn, min_obs):
    """Row d = fn over rows d-n .. d-1 of x (sessions, N), NaN with fewer than min_obs finite values."""
    out = np.full(x.shape, np.nan)
    with np.errstate(all="ignore"), warnings.catch_warnings():
        warnings.simplefilter("ignore", RuntimeWarning)
        for d in range(1, len(x)):
            w = x[max(0, d - n):d]
            out[d] = np.where(np.isfinite(w).sum(0) >= min_obs, fn(w, axis=0), np.nan)
    return out


def ctx_from_bars(bars, cal=None):
    """Ctx from {sym: {t, o, h, l, c, v}} or a function returning an iterator of (sym, arrays) (npz_items: the npz
    streams one symbol at a time: times twice, then every field once), regular-session bars on the 5-minute grid of the XNYS calendar
    (retrain.calendar); sessions without any bar are dropped, as research_data.sessions."""
    get = bars if callable(bars) else (lambda fields=None: iter(bars.items()))
    syms, lo, hi = [], np.inf, -np.inf
    for s, d in get(("t",)):
        syms.append(s); lo = min(lo, float(d["t"].min())); hi = max(hi, float(d["t"].max()))
    syms = [s for s in I.UNIVERSE if s in syms] + [s for s in syms if s not in I.UNIVERSE]
    j = {s: i for i, s in enumerate(syms)}
    day = lambda t: dt.datetime.fromtimestamp(t, dt.timezone.utc).date().isoformat()
    cal = cal or R.calendar(day(lo), day(hi))
    dates = sorted(cal)
    opens = np.array([cal[x][0] for x in dates], float); closes = np.array([cal[x][1] for x in dates], float)

    def place(t):
        di = np.searchsorted(opens, t, side="right") - 1
        o = opens[np.maximum(di, 0)]
        ok = (di >= 0) & (t < closes[np.maximum(di, 0)]) & ((t - o) % 300 == 0) & ((t - o) // 300 < NB)
        return di, ((t - o) // 300).astype(int), ok

    used = np.zeros(len(dates), bool)
    for s, d in get(("t",)):                                # times only: sessions with any bar
        di, k, ok = place(np.asarray(d["t"], float)); used[di[ok]] = True
    row = np.cumsum(used) - 1
    nd, N = int(used.sum()), len(syms)
    G = {f: np.full((nd, NB, N), np.nan, np.float32) for f in FIELDS}   # float32: ~47 MB for 30 symbols x 4 years
    for s, d in get():                                       # scatter one symbol at a time
        di, k, ok = place(np.asarray(d["t"], float))
        for f in FIELDS:
            G[f][row[di[ok]], k[ok], j[s]] = d[f][ok]
    close = np.array([I.et_minute(dt.datetime.fromtimestamp(c, dt.timezone.utc)) for c in closes[used]])
    return Ctx(syms, [x for x, u in zip(dates, used) if u], close, G["o"], G["h"], G["l"], G["c"], G["v"])


def npz_items(path, symbols=None):
    """Stream (sym, arrays) from a research_data / retrain npz cache one symbol at a time (dtypes as retrain.TYPE)."""
    def gen(fields=R.FIELDS):
        with np.load(path) as z:
            names = sorted({k.split("|")[0] for k in z.files})
            for s in names:
                if symbols is None or s in symbols:
                    yield s, {f: z[f"{s}|{f}"].astype(np.float64 if R.TYPE[f] == "d" else np.float32) for f in fields}
    return gen


# ---------------------------------------------------------------- features and labels
def base_day(ctx, d):
    """The live 10 features (retrain.features_arrays, the live code path; float32-rounded prices) for
    session d on the grid: (NB, N, 10) float32, NaN where a symbol has no bar. Previous session = d - 1."""
    out = np.full((NB, ctx.N, len(I.FEATURES)), np.nan, np.float32)
    today, prev, ks = {}, {}, {}
    for j, s in enumerate(ctx.syms):
        k = np.flatnonzero(np.isfinite(ctx.O[d, :, j]))
        if not len(k):
            continue
        ks[s] = (k, j)
        today[s] = {"t": k * 300.0, **{f: getattr(ctx, f.upper())[d, k, j] for f in FIELDS}}
        if d > 0:
            pk = np.flatnonzero(np.isfinite(ctx.O[d - 1, :, j]))
            if len(pk):
                prev[s] = {"c": ctx.C[d - 1, pk, j], "v": ctx.V[d - 1, pk, j]}
    for s, (m, F) in R.features_arrays(today, prev, 0.0).items():
        k, j = ks[s]
        out[k, j] = F
    return out


def idea_day(idea, ctx, d):
    F = np.asarray(idea.fn(ctx, d), float)
    if F.shape != (NB, ctx.N, len(idea.columns)):
        raise ValueError(f"{idea.name}: expected shape {(NB, ctx.N, len(idea.columns))}, got {F.shape}")
    return np.nan_to_num(F, nan=0.0, posinf=0.0, neginf=0.0).astype(np.float32)


def label_day(ctx, d, horizon):
    """(NB, N) label of every bar of session d for the horizon; NaN when unavailable or outside the decision window."""
    O = ctx.O[d]
    e = np.full(O.shape, np.nan); e[:-1] = O[1:]                           # entry: open of the next bar
    mk5 = (np.arange(NB) + 1) * 5
    cm = int(ctx.close[d])
    with np.errstate(all="ignore"):
        if horizon in HORIZON_BARS:
            h = HORIZON_BARS[horizon]
            x = np.full(O.shape, np.nan); x[:NB - 1 - h] = O[1 + h:]
            Y = x / e - 1
            Y[~((mk5 >= 15) & (mk5 <= cm - 45))] = np.nan
        else:
            nl = ctx.last[d + 1] if d + 1 < ctx.nd else np.full(ctx.N, np.nan)
            Y = nl[None, :] / e - 1
            Y[~((mk5 >= 15) & (mk5 <= cm - 10))] = np.nan
    return Y


# ---------------------------------------------------------------- ideas (each causal: row k uses bars <= k and earlier sessions)
@dataclass
class Idea:
    name: str
    horizon: str
    columns: list
    fn: Callable
    doc: str


def _ret_back(cff, n):
    """Return over the last n bars of today's forward-filled closes (from the first close when fewer exist)."""
    back = cff[np.maximum(np.arange(len(cff)) - n, 0)]
    fb = cff[np.isfinite(cff).argmax(0), np.arange(cff.shape[1])]           # first close (row <= any row with a bar)
    with np.errstate(all="ignore"):
        return cff / np.where(np.isfinite(back), back, fb[None, :]) - 1


def _nanmean0(a):
    cnt = np.isfinite(a).sum(0)
    return np.where(cnt > 0, np.nansum(a, 0) / np.maximum(cnt, 1), np.nan)


def gap_reversal(ctx, d):
    t = ctx.today(d); pc, vol = ctx.prior_close[d], ctx.vol20[d]
    with np.errstate(all="ignore"):
        g = t.first / pc - 1
        gz = np.clip(g / vol, -10, 10)
        den = t.first - pc
        fill = np.where(np.abs(g) > 1e-3, (t.cff - t.first) / np.where(den != 0, den, 1), 0.0)
    return np.stack([np.broadcast_to(gz, (NB, ctx.N)), np.clip(fill, -3, 3)], -1)


def opening_range(ctx, d):
    t = ctx.today(d)
    h = np.where(np.isfinite(t.h), t.h, -np.inf); l = np.where(np.isfinite(t.l), t.l, np.inf)
    orh, orl = np.max(h[:6], 0), np.min(l[:6], 0)                         # first 30 minutes (bars 0..5)
    with np.errstate(all="ignore"):
        up = np.maximum(t.cff / orh - 1, 0); dn = np.minimum(t.cff / orl - 1, 0)
    early = np.arange(NB)[:, None] < 5
    return np.stack([np.where(early, 0.0, up), np.where(early, 0.0, dn)], -1)


def vol_regime(ctx, d):
    t = ctx.today(d)
    with np.errstate(all="ignore"):
        r = np.vstack([np.full((1, ctx.N), np.nan), t.cff[1:] / t.cff[:-1] - 1])
        r[~np.isfinite(t.c)] = np.nan
        sq = np.cumsum(np.nan_to_num(r ** 2), 0); n = np.cumsum(np.isfinite(r), 0)
        rv = np.where(n >= 3, np.sqrt(sq / np.maximum(n, 1)), np.nan)
        reg = np.clip(rv / ctx.rv20[d][None, :], 0, 10)
        r30 = _ret_back(t.cff, 6)
    return np.stack([reg, np.clip(r30 * reg, -1, 1)], -1)


def sector_reversal(ctx, d):
    t = ctx.today(d)
    r30 = _ret_back(t.cff, 6)
    with np.errstate(all="ignore"):
        rt = t.cff / t.first[None, :] - 1
    return np.stack([r30 - r30[:, ctx.sector], rt - rt[:, ctx.sector]], -1)


def spy_rel_momentum(ctx, d):
    t, ff, sp = ctx.today(d), ctx.ff, ctx.spy
    out = np.zeros((NB, ctx.N, 3))
    with np.errstate(all="ignore"):
        if d >= 2:
            r1 = ff[d - 1] / ff[d - 2] - 1; out[:, :, 0] = r1 - r1[sp]
        if d >= 4:
            r3 = ff[d - 1] / ff[d - 4] - 1; out[:, :, 1] = r3 - r3[sp]
        rt = t.cff / ctx.prior_close[d][None, :] - 1
        out[:, :, 2] = rt - rt[:, [sp]]
    return np.clip(out, -1, 1)


def volume_surprise(ctx, d):
    t = ctx.today(d)
    hist = ctx.V[max(0, d - 20):d].astype(float)
    with np.errstate(all="ignore"):
        mv = _nanmean0(hist) if len(hist) else np.full((NB, ctx.N), np.nan)
        vs = np.clip(t.v / mv, 0, 10)
        r5 = np.vstack([np.zeros((1, ctx.N)), t.cff[1:] / t.cff[:-1] - 1])
        cv = np.nancumsum(t.v.astype(float), 0)
        hc = np.where(np.isfinite(hist), hist, 0).cumsum(1)
        hc[~np.isfinite(hist).any(1)[:, None, :].repeat(NB, 1)] = np.nan       # sessions without any bar don't count
        mcv = _nanmean0(hc) if len(hist) else np.full((NB, ctx.N), np.nan)
        rvol = np.clip(cv / mcv, 0, 10)
        rt = t.cff / t.first[None, :] - 1
    return np.stack([np.minimum(vs, 5) * np.sign(r5), rvol * np.sign(rt)], -1)


def multiday_hilo(ctx, d):
    t = ctx.today(d)
    lo_d = max(0, d - 10)
    with np.errstate(all="ignore"):
        ph = np.nanmax(np.where(np.isfinite(ctx.dhi[lo_d:d]), ctx.dhi[lo_d:d], -np.inf), 0) if d else np.full(ctx.N, -np.inf)
        pl = np.nanmin(np.where(np.isfinite(ctx.dlo[lo_d:d]), ctx.dlo[lo_d:d], np.inf), 0) if d else np.full(ctx.N, np.inf)
        hi = np.maximum(ph[None, :], np.maximum.accumulate(np.where(np.isfinite(t.h), t.h, -np.inf), 0))
        lo = np.minimum(pl[None, :], np.minimum.accumulate(np.where(np.isfinite(t.l), t.l, np.inf), 0))
        out = np.stack([t.cff / hi - 1, t.cff / lo - 1], -1)
    return np.clip(out, -1, 1)


def close_location(ctx, d):
    out = np.zeros((NB, ctx.N, 2))
    if d == 0:
        return out
    with np.errstate(all="ignore"):
        rng = ctx.dhi - ctx.dlo
        clv = np.where(rng > 0, (2 * ctx.last - ctx.dhi - ctx.dlo) / np.where(rng > 0, rng, 1), np.nan)
        out[:, :, 0] = clv[d - 1]
        out[:, :, 1] = _nanmean0(clv[max(0, d - 5):d])
    return out


def overnight_intraday(ctx, d):
    out = np.zeros((NB, ctx.N, 2))
    if d < 2:
        return out
    lo = max(1, d - 5)
    with np.errstate(all="ignore"):
        on = ctx.first[lo:d] / ctx.ff[lo - 1:d - 1] - 1                     # close d'-1 -> open d'
        intr = ctx.last[lo:d] / ctx.first[lo:d] - 1                         # open d' -> close d'
    out[:, :, 0] = np.clip(np.nansum(on, 0), -1, 1); out[:, :, 1] = np.clip(np.nansum(intr, 0), -1, 1)
    return out


IDEAS = [
    Idea("gap_reversal", "60m", ["gap_z", "gap_fill"], gap_reversal,
         "overnight gap / 20-session daily vol, and how much of the gap today has filled (c - open) / (open - prior close)"),
    Idea("opening_range", "60m", ["orb_up", "orb_dn"], opening_range,
         "distance above the first-30-minute high / below its low, from 10:00 on (0 before)"),
    Idea("vol_regime", "30m", ["vol_regime", "ret30_x_regime"], vol_regime,
         "today's realized 5m vol so far / prior 20 sessions' average, and its product with the 30m return"),
    Idea("sector_reversal", "30m", ["rel_sector_30m", "rel_sector_today"], sector_reversal,
         "30m and since-open return minus the sector ETF's (ETFs vs SPY)"),
    Idea("volume_surprise", "30m", ["vsurge_x_sign", "rvol_x_dir"], volume_surprise,
         "bar volume vs the prior 20 sessions at that time x sign of the bar's return; cumulative rvol x sign of the day"),
    Idea("spy_rel_momentum", "1d", ["rel_1d", "rel_3d", "rel_today"], spy_rel_momentum,
         "1- and 3-session return minus SPY's from prior closes, and today's return since the prior close minus SPY's"),
    Idea("multiday_hilo", "1d", ["dist_hi10", "dist_lo10"], multiday_hilo,
         "distance from the 10-session high / low (prior sessions plus today so far)"),
    Idea("close_location", "1d", ["clv_1d", "clv_5d"], close_location,
         "close location value (2C - H - L) / (H - L) of the prior session and its 5-session mean"),
    Idea("overnight_intraday", "1d", ["overnight_5d", "intraday_5d"], overnight_intraday,
         "sum of the prior 5 sessions' overnight (close -> open) and intraday (open -> close) returns, separately"),
]


def block_boot_p(x, n=4000, block=5, seed=0, chunk=250):
    """research_pairs.block_boot_p, bit-identical (same random starts, same index arithmetic), with the bootstrap
    means taken `chunk` replicates at a time so the (n, T) resample never exists at once (a ~13 MB transient there)."""
    x = np.asarray(x)
    T = len(x)
    if T < 10:
        return float("nan")
    nb = int(np.ceil(T / block))
    starts = np.random.default_rng(seed).integers(0, T, size=(n, nb))
    means = np.empty(n)
    for i in range(0, n, chunk):
        idx = (starts[i:i + chunk, :, None] + np.arange(block)[None, None, :]) % T
        means[i:i + chunk] = x[idx.reshape(len(idx), -1)[:, :T]].mean(1)
    return float((means <= 0).mean())


# ---------------------------------------------------------------- policies (vectorised over model + random books)
def sim_patient(sc, O, C, close, days, enter, keep, min_hold, slot, n_random=0, seed=0, pos=POS, w=W, cost=COST):
    """research_costs.sim for 1 + n_random books at once. sc[i]: (NBS, N) scores on the SUB grid for session days[i];
    O, C: (sessions, NB, N) grids; long-only top `pos` at weight w; entries need score > enter and a top-pos rank;
    holdings exit when out of the ranking and score <= keep after min_hold minutes (unavailable names exit); flat at
    close - 10. Book 0 is the model, books 1.. shuffle the scores across available names at each decision.
    Returns (daily (B, days) net returns, round trips (B,))."""
    B = 1 + n_random
    rng = np.random.default_rng(seed)
    N = O.shape[2]
    daily, trades = np.zeros((B, len(days))), np.zeros(B, np.int64)
    ar = np.broadcast_to(np.arange(N), (B, N))
    for li, d in enumerate(days):
        cm, o, cf = int(close[d]), O[d], ffill_bars(C[d])
        held = np.zeros((B, N), bool); ent = np.ones((B, N)); t0 = np.zeros((B, N)); pnl = np.zeros(B)

        def px(T):
            po = o[T // 5] if T // 5 < NB else np.full(N, np.nan)
            return np.where(np.isfinite(po), po, cf[T // 5 - 1])

        def close_out(mask, T):
            nonlocal pnl, held
            with np.errstate(all="ignore"):
                r = px(T)[None, :] / ent - 1
                pnl += np.where(mask, w * r - w * (1 + r) * cost, 0.0).sum(1)
            trades[:] += mask.sum(1); held = held & ~mask

        for T in range(15, cm - 30 + 1, slot):
            k = T // 5 - 1
            s, po = sc[li][(k - 2) // 3], o[T // 5]
            avail = np.isfinite(s) & np.isfinite(po)
            S = np.full((B, N), -np.inf)
            S[0, avail] = s[avail]
            if n_random and avail.any():
                S[1:, avail] = rng.permuted(np.broadcast_to(s[avail], (n_random, int(avail.sum()))), axis=1)
            order = np.argsort(-S, axis=1, kind="stable")
            rk = np.empty_like(order); np.put_along_axis(rk, order, ar, axis=1)
            ranked = (rk < pos) & (S > enter)
            ex = held & ~ranked & (T - t0 >= min_hold) & ~(S > keep)
            if ex.any():
                close_out(ex, T)
            free = pos - held.sum(1)
            cs = np.take_along_axis(ranked & ~held, order, axis=1)
            new = np.zeros((B, N), bool)
            np.put_along_axis(new, order, cs & (np.cumsum(cs, axis=1) <= free[:, None]), axis=1)
            if new.any():
                ent = np.where(new, po[None, :], ent); t0 = np.where(new, T, t0); held = held | new
                pnl -= w * cost * new.sum(1)
        if held.any():
            close_out(held, cm - 10)
        daily[:, li] = pnl
    return daily, trades


def swing_tape(sc, O, close, days):
    """research_swing tape on the live swing decisions: (scores, prices, local day) per decision."""
    s_, p_, d_ = [], [], []
    for li, d in enumerate(days):
        for T in R.swing_decisions(int(close[d])):
            k = T // 5 - 1
            s_.append(sc[li][(k - 2) // 3]); p_.append(O[d, T // 5]); d_.append(li)
    return np.array(s_), np.array(p_), np.array(d_)


def patient_stats(daily, trades, ndays):
    r, rnd = daily[0], daily[1:].mean(0)
    return {"bp_day": float(r.mean() * 1e4), "random_bp_day": float(rnd.mean() * 1e4), "gap_bp": float((r - rnd).mean() * 1e4),
            "p_gap": block_boot_p(r - rnd), "trades": int(trades[0]), "trades_per_day": float(trades[0] / max(1, ndays)),
            "random_trades_per_day": float(trades[1:].mean() / max(1, ndays)), "daily": r}


def swing_stats(gross, turn, expo, trades, spy, ndays, cost=COST):
    """research_swing.stats (same fields and formulas) with the chunked bootstrap, plus the model's daily series."""
    net = gross - cost * turn
    r = net[0]
    out = patient_stats(net, trades, ndays)
    vs = spy.var()
    beta = float(np.cov(r, spy)[0, 1] / vs) if vs > 0 else 0.0
    exc = r - beta * spy
    out.update(exposure=float(expo[0].mean()), random_exposure=float(expo[1:].mean()), beta=beta,
               beta_excess_bp=float(exc.mean() * 1e4), p_excess=block_boot_p(exc), spy_bh_bp_day=float(spy.mean() * 1e4),
               sharpe=float(r.mean() / r.std() * np.sqrt(252)) if r.std() > 0 else 0.0)
    return out


# ---------------------------------------------------------------- the run
def collect(ctx, ideas, a, log=lambda m: None):
    """One pass over sessions: training moments for base and each idea per horizon; held-out rows on the SUB grid."""
    horizons = sorted({i.horizon for i in ideas})
    n, h0 = ctx.nd, a + 1
    nh = max(0, n - h0)
    FBH = np.full((nh, NBS, ctx.N, len(I.FEATURES)), np.nan, np.float32)
    IH = {i.name: np.zeros((nh, NBS, ctx.N, len(i.columns)), np.float32) for i in ideas}
    MB = {h: R.Moments(len(I.FEATURES)) for h in horizons}
    MI = {i.name: R.Moments(len(I.FEATURES) + len(i.columns)) for i in ideas}
    for d in range(n):
        train = {h: d < (a - PURGE if h == "1d" else a) for h in horizons}
        if d <= a and not any(train.values()):
            continue
        Fb = base_day(ctx, d)
        Fi = {i.name: idea_day(i, ctx, d) for i in ideas}
        if d > a:
            FBH[d - h0] = Fb[SUB]
            for i in ideas:
                IH[i.name][d - h0] = Fi[i.name][SUB]
        for h in horizons:
            if not train[h]:
                continue
            Y = label_day(ctx, d, h)
            mask = np.isfinite(Y) & np.isfinite(Fb).all(-1)
            if not mask.any():
                continue
            Xb, y = Fb[mask].astype(np.float64), Y[mask]
            MB[h].add(Xb, y)
            for i in ideas:
                if i.horizon == h:
                    MI[i.name].add(np.column_stack([Xb, Fi[i.name][mask].astype(np.float64)]), y)
        if d % 200 == 199:
            log(f"features: session {d + 1}/{n}, peak rss {R.peak_rss_mb()} MB")
    return FBH, IH, MB, MI


def score_rows(model, parts, rows, chunk=8192):
    """intraday.score of the feature rows `rows` (indices) of the column blocks `parts` (2D float32 views, side by
    side = the model's features), in chunks so the widened float64 rows never all exist at once."""
    mean, std, coef = np.array(model["mean"]), np.array(model["std"]), np.array(model["coef"])
    out = np.empty(len(rows))
    for i in range(0, len(rows), chunk):
        r = rows[i:i + chunk]
        z = (np.column_stack([P[r] for P in parts]).astype(np.float64) - mean) / std
        out[i:i + chunk] = coef[0] + np.einsum("ni,i->n", z, coef[1:])
    return out


def evaluate(ctx, parts, M, horizon, Yh, a, b, seeds, spy_r, feat_ok):
    """Fit, score and judge one feature set on the held-out sessions. parts: column blocks, each (nh, NBS, N, k)
    float32 (base, then the idea's); Yh: labels on SUB; feat_ok: (nh * NBS * N,) rows whose bar exists."""
    n, h0 = ctx.nd, a + 1
    shape = parts[0].shape[:3]
    parts = [P.reshape(-1, P.shape[-1]) for P in parts]                    # views, no copies
    y2 = Yh.reshape(-1)
    day = h0 + np.arange(len(y2)) // (shape[1] * shape[2])
    lab_ok = feat_ok & np.isfinite(y2)
    purge = PURGE if horizon == "1d" else 0
    va = np.flatnonzero(lab_ok & (day > a) & (day < b - purge)); te = np.flatnonzero(lab_ok & (day > b))
    if M.n < 100 or len(va) < 10:
        raise RuntimeError(f"too few rows ({M.n} training, {len(va)} validation)")
    rv = R.ranks(y2[va])
    best = None
    for lam in LAMBDAS:
        m = R.fit(M, lam)
        ic = R.rank_ic(score_rows(m, parts, va), rv)
        if best is None or ic > best[1]:
            best = (lam, ic, m)
    lam, val_ic, model = best
    SC = np.full(len(y2), np.nan, np.float32)
    ok = np.flatnonzero(feat_ok)
    SC[ok] = score_rows(model, parts, ok)
    test_ic = R.rank_ic(SC[te].astype(np.float64), R.ranks(y2[te])) if len(te) > 2 else float("nan")
    SC = SC.reshape(shape)
    val_days, test_days = list(range(a + 1, b)), list(range(b + 1, n))
    sc_of = lambda days: [SC[d - h0] for d in days]
    out = {"lambda": lam, "val_ic": float(val_ic), "test_ic": float(test_ic), "train_rows": int(M.n)}
    if horizon in HORIZON_BARS:
        P = PATIENT
        enter = float(np.quantile(SC.reshape(-1)[va], P["q"]))
        out.update(policy="patient", enter=enter)
        for name, days in (("val", val_days), ("test", test_days)):
            dl, tr = sim_patient(sc_of(days), ctx.O, ctx.C, ctx.close, days, enter, P["keep"], P["min_hold"], P["slot"],
                                 seeds, seed=12345)
            out[name] = patient_stats(dl, tr, len(days))
    else:
        tv = swing_tape(sc_of(val_days), ctx.O, ctx.close, val_days)
        ok = np.isfinite(tv[0]) & np.isfinite(tv[1])
        enter = float(np.quantile(tv[0][ok], SWING["q"]))
        out.update(policy="swing", enter=enter)
        for name, days in (("val", val_days), ("test", test_days)):
            sc, op, sd = tv if name == "val" else swing_tape(sc_of(days), ctx.O, ctx.close, days)
            g, tu, ex, trd = RS.sim(sc, op, sd, ctx.ff[days], enter, np.inf, SWING["hold"], SWING["hold"], seeds, seed=12345)
            out[name] = swing_stats(g, tu, ex, trd, spy_r[days], len(days))
    return out


def run(ctx, ideas=IDEAS, seeds_intraday=16, seeds_swing=32, log=lambda m: None):
    """Evaluate every idea against its horizon's base. Returns the leaderboard entry (daily series stripped)."""
    t0 = time.time()
    n = ctx.nd
    a, b = int(n * .6), int(n * .8)
    log(f"{n} sessions {ctx.dates[0]}..{ctx.dates[-1]}  val {ctx.dates[a + 1]}..{ctx.dates[b - 1]}  test {ctx.dates[b + 1]}..{ctx.dates[-1]}")
    FBH, IH, MB, MI = collect(ctx, ideas, a, log)
    ctx.release_hlv()
    log(f"features done ({time.time() - t0:.0f}s, peak rss {R.peak_rss_mb()} MB)")
    spy_r = np.r_[np.nan, ctx.ff[1:, ctx.spy] / ctx.ff[:-1, ctx.spy] - 1]
    Y = {h: np.stack([label_day(ctx, d, h)[SUB] for d in range(a + 1, n)]) for h in MB}
    seeds = lambda h: seeds_intraday if h in HORIZON_BARS else seeds_swing
    feat_ok = np.isfinite(FBH.reshape(-1, FBH.shape[-1])).all(1)            # idea columns are always finite
    bases = {h: evaluate(ctx, [FBH], MB[h], h, Y[h], a, b, seeds(h), spy_r, feat_ok) for h in MB}
    log(f"bases done ({time.time() - t0:.0f}s, peak rss {R.peak_rss_mb()} MB)")
    rows = []
    for i in ideas:
        r = evaluate(ctx, [FBH, IH[i.name]], MI[i.name], i.horizon, Y[i.horizon], a, b, seeds(i.horizon), spy_r, feat_ok)
        base = bases[i.horizon]
        r.update(name=i.name, horizon=i.horizon, columns=i.columns, doc=i.doc,
                 d_val_ic=r["val_ic"] - base["val_ic"], d_test_ic=r["test_ic"] - base["test_ic"])
        dv, dtt = r["val"]["daily"] - base["val"]["daily"], r["test"]["daily"] - base["test"]["daily"]
        r["vs_base_bp"] = {"val": float(dv.mean() * 1e4), "test": float(dtt.mean() * 1e4)}
        r["p_vs_base_test"] = block_boot_p(dtt)
        r["passes_bar"] = RS.passes(r["val"], r["test"])
        r["beats_base"] = bool(r["vs_base_bp"]["val"] > 0 and r["vs_base_bp"]["test"] > 0)
        r["passes"] = bool(r["passes_bar"] and r["beats_base"])
        r["bonferroni"] = bool(r["passes"] and r["test"]["p_gap"] < 0.05 / len(ideas))
        r["verdict"] = "PASS (needs confirmation)" if r["passes"] else "fail"
        rows.append(r)
        log(f"{i.name} done ({time.time() - t0:.0f}s, peak rss {R.peak_rss_mb()} MB)")
    for r in bases.values():
        r["passes_bar"] = RS.passes(r["val"], r["test"])
    for r in [*rows, *bases.values()]:
        for sp in ("val", "test"):
            r[sp].pop("daily", None)
    rows.sort(key=lambda r: -r["val"]["gap_bp"])  # validation only
    return {"sessions": n, "split": {"train": [ctx.dates[0], ctx.dates[a - 1]], "val": [ctx.dates[a + 1], ctx.dates[b - 1]],
                                      "test": [ctx.dates[b + 1], ctx.dates[-1]]},
            "symbols": len(ctx.syms), "cost_per_side": COST, "ideas_tried": len(ideas),
            "seeds": {"intraday": seeds_intraday, "swing": seeds_swing}, "policies": {"patient": PATIENT, "swing": SWING},
            "bases": bases, "ideas": rows, "seconds": round(time.time() - t0, 1), "peak_rss_mb": R.peak_rss_mb()}


def append_run(path, entry):
    """Append a dated run to the leaderboard file ({"runs": [...]}) atomically."""
    path = pathlib.Path(path)
    board = json.loads(path.read_text()) if path.exists() else {"runs": []}
    board["runs"].append(entry)
    tmp = path.with_suffix(path.suffix + ".tmp")
    tmp.write_text(json.dumps(board, indent=1, default=float))
    tmp.replace(path)
    return board


def table(entry):
    """Compact leaderboard text: bases first, then ideas by validation gap."""
    hdr = (f"{'idea':19s} {'hz':3s} {'lam':>5s} {'dIC v/t':>13s} | {'val bp':>6s} {'gap':>6s} {'p':>4s} | "
           f"{'test bp':>7s} {'gap':>6s} {'p':>4s} {'tr/d':>5s} | {'vs base v/t':>13s}  verdict")
    lines = [hdr]
    for h, r in sorted(entry["bases"].items()):
        v, t = r["val"], r["test"]
        lines.append(f"{'BASE ' + h:19s} {h:3s} {r['lambda']:5g} {'ic ' + format(r['val_ic'], '+.3f') + '/' + format(r['test_ic'], '+.3f'):>13s} | "
                     f"{v['bp_day']:6.2f} {v['gap_bp']:6.2f} {v['p_gap']:4.2f} | {t['bp_day']:7.2f} {t['gap_bp']:6.2f} {t['p_gap']:4.2f} "
                     f"{t['trades_per_day']:5.2f} | {'':13s}  {'(bar ' + ('met' if r['passes_bar'] else 'not met') + ')'}")
    for r in entry["ideas"]:
        v, t, vb = r["val"], r["test"], r["vs_base_bp"]
        lines.append(f"{r['name']:19s} {r['horizon']:3s} {r['lambda']:5g} {r['d_val_ic']:+6.3f}/{r['d_test_ic']:+6.3f} | "
                     f"{v['bp_day']:6.2f} {v['gap_bp']:6.2f} {v['p_gap']:4.2f} | {t['bp_day']:7.2f} {t['gap_bp']:6.2f} {t['p_gap']:4.2f} "
                     f"{t['trades_per_day']:5.2f} | {vb['val']:+6.2f}/{vb['test']:+6.2f}  {r['verdict']}"
                     f"{' (survives Bonferroni)' if r['bonferroni'] else ''}")
    npass = sum(r["passes"] for r in entry["ideas"])
    lines.append(f"{entry['ideas_tried']} ideas tried, {npass} PASS at {entry['cost_per_side'] * 1e4:g} bp/side; "
                 f"with {entry['ideas_tried']} tries, P(>= 1 lucky pass at p<0.05) ~ {1 - 0.95 ** entry['ideas_tried']:.0%}.")
    return "\n".join(lines)


def main():
    p = argparse.ArgumentParser()
    p.add_argument("data", nargs="?", default=str(I.ROOT / "data/bars5_4y.npz"))
    p.add_argument("--out", default=str(I.ROOT / "data/idea_lab.json"))
    p.add_argument("--ideas", help="comma-separated subset of: " + ",".join(i.name for i in IDEAS))
    p.add_argument("--seeds-intraday", type=int, default=16)
    p.add_argument("--seeds-swing", type=int, default=32)
    a = p.parse_args()
    ideas = IDEAS if not a.ideas else [i for i in IDEAS if i.name in a.ideas.split(",")]
    if not ideas:
        raise SystemExit("no ideas selected")
    t0 = time.time()
    log = lambda m: print(f"[{time.time() - t0:5.0f}s] {m}", file=sys.stderr, flush=True)
    ctx = ctx_from_bars(npz_items(a.data, set(I.UNIVERSE)))
    log(f"grids built, peak rss {R.peak_rss_mb()} MB")
    entry = run(ctx, ideas, a.seeds_intraday, a.seeds_swing, log)
    entry = {"date": dt.datetime.now(dt.timezone.utc).date().isoformat(),
             "run_at": dt.datetime.now(dt.timezone.utc).isoformat(timespec="seconds"),
             "data": pathlib.Path(a.data).name, **entry, "seconds": round(time.time() - t0, 1), "peak_rss_mb": R.peak_rss_mb()}
    append_run(a.out, entry)
    print(table(entry))
    print(f"peak rss {entry['peak_rss_mb']} MB, {entry['seconds']:.0f}s; appended to {pathlib.Path(a.out).name}")


if __name__ == "__main__":
    main()
