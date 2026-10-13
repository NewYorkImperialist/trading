"""Fetch raw data for the fair-value research (python/research_fairvalue.py). Read-only market data, no orders.

    .venv/bin/python python/fv_fetch.py stocks [--days 3] [--symbols SPY,QQQ,...] [--feeds iex,sip]
    .venv/bin/python python/fv_fetch.py coinbase [--data data/mm_fly]     # Coinbase BTC-USD trades over the recorded span
    .venv/bin/python python/fv_fetch.py btc [--data data/mm_fly]          # pull complete Kraken MM hours from Fly (like checkup)

Stocks: Alpaca historical /v2/stocks/quotes (feed=iex and feed=sip, regular session only) and /v2/stocks/trades
(feed=iex) for the last `--days` XNYS sessions that closed before now. SIP is only used as the *truth* for targets
(the live wholesaler only has the IEX websocket). Keys come from the repo's .env (APCA_API_KEY_ID /
APCA_API_SECRET_KEY) and are never printed or written. Market-data endpoints only.
Output: data/fv/stocks/<feed>_<quotes|trades>_<SYM>_<YYYY-MM-DD>.npz with float64 columns
  quotes: t (epoch ms), bp, ap, bs, as      trades: t, p, s
Coinbase: public REST /products/BTC-USD/trades paged backwards with `after` (no keys) until the first recorded Kraken
book; data/fv/coinbase_BTC-USD.npz with t (exchange ms), p, s, side (+1 taker buy, -1 taker sell), id.
"""
import argparse, array, datetime as dt, glob, gzip, json, os, pathlib, ssl, subprocess, sys, time, urllib.error, urllib.parse, urllib.request
import numpy as np

ROOT = pathlib.Path(__file__).resolve().parent.parent
OUT = ROOT / "data/fv"
CAL = ROOT / "python/calendar_xnys.json"
SYMBOLS = ["SPY", "QQQ", "AAPL", "NVDA", "TSLA", "MSFT", "AMD", "META"]
try:
    import certifi
    CTX = ssl.create_default_context(cafile=certifi.where())
except ImportError:
    CTX = ssl.create_default_context()


def log(*a):
    print(*a, file=sys.stderr, flush=True)


def load_env():
    """Same effect as `set -a; . ./.env`: only fills variables that are not already set. Never prints values."""
    p = ROOT / ".env"
    if p.exists():
        for line in p.read_text().splitlines():
            if "=" in line and not line.lstrip().startswith("#"):
                k, v = line.split("=", 1)
                os.environ.setdefault(k.strip(), v.strip().strip("\"'"))


def get_json(url, headers=None, tries=8):
    req = urllib.request.Request(url, headers={"User-Agent": "trading-lab-research/1.0", "Accept": "application/json", **(headers or {})})
    for attempt in range(tries):
        try:
            with urllib.request.urlopen(req, context=CTX, timeout=60) as r:
                return json.loads(r.read())
        except urllib.error.HTTPError as e:
            if e.code != 429 and e.code < 500:
                raise
        except (urllib.error.URLError, TimeoutError, ConnectionError):
            pass
        time.sleep(min(30, 2 ** attempt))
    raise RuntimeError("retries exhausted")


def rfc_ms(s):
    """'2026-10-09T14:00:00.022790629Z' → epoch ms (float, µs precision kept)."""
    head, _, frac = s.rstrip("Z").partition(".")
    base = _base(head[:16]) + float(head[17:19])
    return base * 1000 + (float("0." + frac) * 1000 if frac else 0.0)


_BASE = {}


def _base(ymdhm):
    """Epoch seconds of 'YYYY-MM-DDTHH:MM' (memoized: quotes share the minute)."""
    v = _BASE.get(ymdhm)
    if v is None:
        v = _BASE[ymdhm] = dt.datetime.fromisoformat(ymdhm).replace(tzinfo=dt.timezone.utc).timestamp()
    return v


def sessions(n):
    now = time.time()
    s = [x for x in json.loads(CAL.read_text())["sessions"] if x[2] + 1200 < now]
    return s[-n:]


def fetch_stock(kind, feed, sym, day, o, c, headers):
    path = OUT / "stocks" / f"{feed}_{kind}_{sym}_{day}.npz"
    if path.exists():
        return path, 0
    cols = ("t", "bp", "ap", "bs", "as") if kind == "quotes" else ("t", "p", "s")
    out = {k: array.array("d") for k in cols}  # compact: SIP SPY is millions of quotes a day
    token, n = None, 0
    start = dt.datetime.fromtimestamp(o, dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    end = dt.datetime.fromtimestamp(c, dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    while True:
        q = dict(symbols=sym, start=start, end=end, feed=feed, limit=10000, sort="asc")
        if token:
            q["page_token"] = token
        d = get_json(f"https://data.alpaca.markets/v2/stocks/{kind}?" + urllib.parse.urlencode(q), headers)
        n += 1
        for r in (d.get(kind) or {}).get(sym, []):
            out["t"].append(rfc_ms(r["t"]))
            if kind == "quotes":
                out["bp"].append(r["bp"]); out["ap"].append(r["ap"]); out["bs"].append(r["bs"]); out["as"].append(r["as"])
            else:
                out["p"].append(r["p"]); out["s"].append(r["s"])
        token = d.get("next_page_token")
        if not token:
            break
        time.sleep(0.3)  # free plan: 200 requests/minute
    path.parent.mkdir(parents=True, exist_ok=True)
    np.savez_compressed(path, **{k: np.frombuffer(v, np.float64) for k, v in out.items()})
    return path, n


def stocks(a):
    load_env()
    headers = {"APCA-API-KEY-ID": os.environ["APCA_API_KEY_ID"], "APCA-API-SECRET-KEY": os.environ["APCA_API_SECRET_KEY"]}
    jobs = [(k, f) for f in a.feeds.split(",") for k in ("quotes", "trades") if not (f == "sip" and k == "trades")]
    for day, o, c in sessions(a.days):
        for sym in a.symbols.split(","):
            for kind, feed in jobs:
                t0 = time.time()
                p, n = fetch_stock(kind, feed, sym, day, o, c, headers)
                if n:
                    log(f"{day} {sym} {feed} {kind}: {n} pages, {time.time() - t0:.0f}s → {p.name}")


def kraken_span(data):
    files = sorted(glob.glob(os.path.join(data, "mm", "BTC-USD", "*", "*.jsonl.gz")))
    t = []
    for f in (files[0], files[-1]):
        try:
            with gzip.open(f, "rt") as fh:
                for line in fh:
                    t.append(json.loads(line)["t"])
        except (OSError, EOFError, ValueError):
            pass
    return min(t), max(t)


def coinbase(a):
    t_lo, t_hi = kraken_span(a.data)
    path = OUT / "coinbase_BTC-USD.npz"
    rows = {}
    if path.exists():
        z = np.load(path)
        rows = {int(i): (t, p, s, sd) for t, p, s, sd, i in zip(z["t"], z["p"], z["s"], z["side"], z["id"])}
    after, n = None, 0
    while True:
        url = "https://api.exchange.coinbase.com/products/BTC-USD/trades?limit=1000" + (f"&after={after}" if after else "")
        d = get_json(url)
        n += 1
        if not d:
            break
        for x in d:
            tid = int(x["trade_id"])
            s = x["time"].rstrip("Z")
            # Coinbase "side" is the maker side; the taker is the opposite.
            rows[tid] = (rfc_ms(s + "Z"), float(x["price"]), float(x["size"]), 1.0 if x["side"] == "sell" else -1.0)
        oldest = min(int(x["trade_id"]) for x in d)
        t_old = rows[oldest][0]
        if t_old < t_lo - 60_000:
            break
        after = oldest
        if n % 50 == 0:
            log(f"coinbase: {n} pages, back to {dt.datetime.fromtimestamp(t_old / 1000, dt.timezone.utc):%Y-%m-%d %H:%M}")
        time.sleep(0.12)
    ids = np.array(sorted(rows), np.int64)
    arr = np.array([rows[i] for i in ids])
    OUT.mkdir(parents=True, exist_ok=True)
    np.savez_compressed(path, t=arr[:, 0], p=arr[:, 1], s=arr[:, 2], side=arr[:, 3], id=ids)
    log(f"coinbase: {len(ids)} trades, {n} pages → {path}")


def btc(a):
    """Pull complete hour files (snapshots and -l2) from the Fly volume, read-only, same way as python/checkup.py."""
    lister = ("import json,os\nout={}\nfor p in ('BTC-USD','BTC-USD-l2'):\n r='/app/var/mm/'+p\n for d in sorted(os.listdir(r)) if os.path.isdir(r) else []:\n"
              "  for f in sorted(os.listdir(os.path.join(r,d))):\n   if f.endswith('.jsonl.gz'): out[p+'/'+d+'/'+f]=os.path.getsize(os.path.join(r,d,f))\nprint(json.dumps(out))")
    import base64
    b64 = base64.b64encode(lister.encode()).decode()
    r = subprocess.run(["fly", "ssh", "console", "-a", "paper-lab-jl", "-C", f"python3 -c \"import base64;exec(base64.b64decode('{b64}'))\""],
                       capture_output=True, text=True, timeout=120)
    remote = json.loads([l for l in r.stdout.splitlines() if l.startswith("{")][-1])
    cur = dt.datetime.now(dt.timezone.utc).strftime("%Y-%m-%d/%H.jsonl.gz")
    local = pathlib.Path(a.data) / "mm"
    for rel, size in sorted(remote.items()):
        if rel.endswith(cur):
            continue
        dst = local / rel
        if dst.exists() and dst.stat().st_size == size:
            continue
        dst.parent.mkdir(parents=True, exist_ok=True)
        tmp = dst.with_suffix(".part")
        tmp.unlink(missing_ok=True)
        r = subprocess.run(["fly", "ssh", "sftp", "get", "-a", "paper-lab-jl", f"/app/var/mm/{rel}", str(tmp)], capture_output=True, text=True, timeout=600)
        if r.returncode == 0 and tmp.exists():
            tmp.rename(dst)
            log(f"pulled {rel} ({size / 1e6:.1f} MB)")
        else:
            tmp.unlink(missing_ok=True)
            log(f"pull failed {rel}: {(r.stderr or r.stdout).strip()[:200]}")


def main():
    p = argparse.ArgumentParser()
    sub = p.add_subparsers(dest="cmd", required=True)
    s = sub.add_parser("stocks"); s.add_argument("--days", type=int, default=3); s.add_argument("--symbols", default=",".join(SYMBOLS)); s.add_argument("--feeds", default="iex,sip")
    c = sub.add_parser("coinbase"); c.add_argument("--data", default=str(ROOT / "data/mm_fly"))
    b = sub.add_parser("btc"); b.add_argument("--data", default=str(ROOT / "data/mm_fly"))
    a = p.parse_args()
    {"stocks": stocks, "coinbase": coinbase, "btc": btc}[a.cmd](a)


if __name__ == "__main__":
    main()
