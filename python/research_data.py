"""Offline research data: compact 5-minute bar caches (npz) and session builders that avoid JSON-of-dicts.

Usage:
  .venv/bin/python python/research_data.py fetch --days 1460 --out data/bars5_4y.npz [--symbols A,B,...] [--wide]
Research only; nothing here runs live. Regenerable: delete the npz when done.
"""
import argparse, datetime as dt, json, pathlib, sys, time
import numpy as np

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import intraday as I
import retrain as R

# Same-industry stocks for a wider pairs/shorts universe (sector ETF constituents and natural peers).
WIDE = ["ORCL", "CRM", "ADBE", "INTC", "QCOM", "TXN", "CSCO", "IBM", "MU", "SMH",
        "BAC", "WFC", "C", "GS", "MS", "SCHW", "V", "MA",
        "CVX", "COP", "SLB", "EOG",
        "JNJ", "PFE", "MRK", "ABBV", "ABT",
        "HD", "LOW", "MCD", "SBUX", "NKE", "WMT", "TGT", "KO", "PEP", "PG",
        "CAT", "DE", "HON", "GE", "UPS", "FDX",
        "DIS", "CMCSA", "T", "VZ"]
INDUSTRY = {  # peer groups used to form candidate pairs (ETF + members + peers)
    "semis": ["SMH", "NVDA", "AMD", "AVGO", "INTC", "QCOM", "TXN", "MU"],
    "software": ["XLK", "MSFT", "ORCL", "CRM", "ADBE", "IBM", "CSCO", "AAPL"],
    "banks": ["XLF", "JPM", "BAC", "WFC", "C", "GS", "MS", "SCHW"],
    "payments": ["V", "MA"],
    "energy": ["XLE", "XOM", "CVX", "COP", "SLB", "EOG"],
    "pharma": ["XLV", "LLY", "UNH", "JNJ", "PFE", "MRK", "ABBV", "ABT"],
    "home_improve": ["HD", "LOW"],
    "restaurants": ["MCD", "SBUX"],
    "retail": ["XLP", "COST", "WMT", "TGT"],
    "staples": ["KO", "PEP", "PG"],
    "machinery": ["XLI", "CAT", "DE", "HON", "GE"],
    "parcel": ["UPS", "FDX"],
    "telecom_media": ["XLC", "DIS", "CMCSA", "T", "VZ", "META", "GOOGL", "NFLX"],
    "index": ["SPY", "QQQ", "IWM", "DIA"],
}


def save(path, bars):
    np.savez_compressed(path, **{f"{s}|{f}": a for s, d in bars.items() for f, a in d.items()})


def load(path, symbols=None):
    out = {}
    with np.load(path) as z:
        for k in z.files:
            s, f = k.split("|")
            if symbols is None or s in symbols:
                out.setdefault(s, {})[f] = z[k].astype(np.float64)
    return out


def sessions(bars):
    """(dates, cal, idx): session dates with any bars, the calendar, and {sym: {date: (lo, hi)}} slices."""
    t_all = np.concatenate([d["t"] for d in bars.values()])
    first = dt.datetime.fromtimestamp(t_all.min(), dt.timezone.utc).date().isoformat()
    last = dt.datetime.fromtimestamp(t_all.max(), dt.timezone.utc).date().isoformat()
    cal = R.calendar(first, last)
    dates = sorted(cal)
    opens = np.array([cal[x][0] for x in dates]); closes = np.array([cal[x][1] for x in dates])
    idx = {}
    for s, d in bars.items():
        lo, hi = np.searchsorted(d["t"], opens), np.searchsorted(d["t"], closes)
        idx[s] = {x: (int(a), int(b)) for x, a, b in zip(dates, lo, hi) if b > a}
    dates = [x for x in dates if any(x in v for v in idx.values())]
    return dates, cal, idx


def minutes_of(t):
    """Minutes since 09:30 ET for epoch seconds (vectorised; ET offset from the session open is not needed because
    5-minute bars are aligned: use the zoneinfo conversion once per session)."""
    return np.array([I.et_minute(dt.datetime.fromtimestamp(x, dt.timezone.utc)) for x in t], np.int32)


def build_S(bars, symbols=None, features=True):
    """intraday.build-shaped output for research: S[date] = {"close", "syms": {s: {m, o, h, l, c, v, F?, at}}}, plus
    labelled samples (X, Y, meta) for the 30-minute horizon when features=True. F is float32."""
    symbols = symbols or list(bars)
    sub = {s: bars[s] for s in symbols if s in bars}
    dates, cal, idx = sessions(sub)
    S, Xs, Ys, meta = {}, [], [], []
    for di, x in enumerate(dates):
        prev_x = dates[di - 1] if di else None
        close_min = I.et_minute(dt.datetime.fromtimestamp(cal[x][1], dt.timezone.utc))
        day = {"close": close_min, "syms": {}}
        sl = {s: idx[s][x] for s in sub if x in idx[s]}
        if features:
            today = {s: R.session_bars({f: sub[s][f][lo:hi] for f in R.FIELDS}, s) for s, (lo, hi) in sl.items()}
            prev = {s: R.session_bars({f: sub[s][f][idx[s][prev_x][0]:idx[s][prev_x][1]] for f in R.FIELDS}, s)
                    for s in today if prev_x and prev_x in idx[s]}
            feats = I.features_for(today, prev)
            del today, prev
        for s, (lo, hi) in sl.items():
            d = {f: sub[s][f][lo:hi] for f in R.FIELDS}
            if features:
                if s not in feats:
                    continue
                m, F = feats[s]
                m = np.asarray(m, np.int32)
            else:
                m, F = minutes_of(d["t"]), None
            at = R.At(m)
            v = {"m": m, "o": d["o"].copy(), "h": d["h"].copy(), "l": d["l"].copy(), "c": d["c"].copy(), "v": d["v"].copy(), "at": at}
            if F is not None:
                v["F"] = F.astype(np.float32)
                rows, ys = [], []
                for k, mk in enumerate(m):
                    e, ex = at.get(int(mk) + 5), at.get(int(mk) + 5 * (I.HORIZON + 1))
                    if e is None or ex is None or not (15 <= mk + 5 <= close_min - 45):
                        continue
                    rows.append(k); ys.append(d["o"][ex] / d["o"][e] - 1); meta.append((di, s, int(mk)))
                if rows:
                    Xs.append(F[rows].astype(np.float32)); Ys.append(np.array(ys))
            day["syms"][s] = v
        S[x] = day
    X = np.concatenate(Xs) if Xs else np.zeros((0, len(I.FEATURES)), np.float32)
    Y = np.concatenate(Ys) if Ys else np.zeros(0)
    return dates, S, X, Y, meta


def main():
    p = argparse.ArgumentParser()
    p.add_argument("command", choices=["fetch"])
    p.add_argument("--days", type=int, default=1460)
    p.add_argument("--out", required=True)
    p.add_argument("--symbols")
    p.add_argument("--wide", action="store_true", help="add the same-industry WIDE list to the live universe")
    a = p.parse_args()
    syms = a.symbols.split(",") if a.symbols else list(I.UNIVERSE) + (WIDE if a.wide else [])
    t0 = time.time()
    bars, req = R.fetch(syms, a.days)
    save(a.out, bars)
    n = sum(len(d["t"]) for d in bars.values())
    print(json.dumps({"saved": a.out, "symbols": len(bars), "missing": sorted(set(syms) - set(bars)), "bars": n, "requests": req,
                      "seconds": round(time.time() - t0)}))


if __name__ == "__main__":
    main()
