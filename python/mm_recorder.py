"""Market-making data recorder: public crypto order books and trades, small and bounded.

README
------
Records, for each product (default BTC-USD), from PUBLIC REST APIs (no account, no keys):
  * Kraken (default): top 10 order-book levels each side once per second (GET /0/public/Depth?count=10, ~0.8 KB)
    and every new trade via the Trades `since` cursor (polled every --trade-every cycles; nothing is missed).
  * Coinbase (--source coinbase): top of book only (GET /products/<p>/book?level=1, ~0.2 KB) plus trades
    (GET /products/<p>/trades, de-duplicated by trade_id). Coinbase's REST has no top-N depth: level=2 returns the
    whole book (~1 MB, ~0.7 s per request, ~90 GB/day at 1/s), so it is only used with --coinbase-level2, truncated
    to 10 levels, and is not suitable for the Fly machine. --fallback-kraken switches a failing Coinbase feed to Kraken.

Storage: <out>/mm/<product>/<YYYY-MM-DD>/<HH>.jsonl.gz (UTC hour). Each minute the buffered lines are
appended as a new gzip member, so a crash loses at most the current minute and never corrupts earlier data.
Records:
  {"k":"b","t":<ms>,"b":[["px","sz"],...],"a":[["px","sz"],...]}            book snapshot (top 10)
  {"k":"t","t":<ms>,"p":"px","s":"sz","side":"buy"|"sell","id":<trade id>}   trade (side = taker side)
Disk is bounded: date directories older than --keep-days are deleted, and the oldest hours are deleted
whenever the total exceeds --max-gb.

Standard library only (certifi used for TLS if installed). Designed for the 256 MB Fly machine.

Usage:
  python python/mm_recorder.py --out /app/var --products BTC-USD --keep-days 21 --max-gb 1.5
  python python/mm_recorder.py --fallback-kraken ...   # switch to Kraken after persistent Coinbase failures
  python python/mm_recorder.py stats --out /app/var    # per-day sizes and record counts
  python python/mm_recorder.py --selftest              # offline checks of format, storage and pruning
"""
import argparse, datetime as dt, gzip, json, os, pathlib, resource, shutil, signal, ssl, sys, tempfile, time, urllib.parse, urllib.request

UA = "trading-lab-mm-recorder/1.0 (research; public market data only)"
COINBASE = "https://api.exchange.coinbase.com"
KRAKEN = "https://api.kraken.com/0/public"
LEVELS = 10

try:
    import certifi
    CTX = ssl.create_default_context(cafile=certifi.where())
except ImportError:
    CTX = ssl.create_default_context()


def maxrss_mb():
    r = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
    return r / 1e6 if sys.platform == "darwin" else r / 1024  # macOS reports bytes, Linux kilobytes


def log(*a):
    print(dt.datetime.now(dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"), *a, flush=True)


def get_json(url, timeout=10):
    req = urllib.request.Request(url, headers={"User-Agent": UA, "Accept": "application/json"})
    with urllib.request.urlopen(req, context=CTX, timeout=timeout) as r:
        return json.loads(r.read())


def now_ms():
    return int(time.time() * 1000)


def iso_ms(s):
    """Coinbase ISO time (e.g. 2026-10-12T17:40:01.123456Z) → epoch ms."""
    s = s.rstrip("Z")
    if "." in s:
        head, frac = s.split(".", 1)
        s = head + "." + (frac + "000000")[:6]
    return int(dt.datetime.fromisoformat(s).replace(tzinfo=dt.timezone.utc).timestamp() * 1000)


# ---------- sources ----------

class Coinbase:
    name = "coinbase"

    def __init__(self, product, level2=False):
        self.product, self.last_id, self.level = product, None, 2 if level2 else 1

    def book(self):
        d = get_json(f"{COINBASE}/products/{self.product}/book?level={self.level}")
        return {"k": "b", "t": now_ms(), "b": [[x[0], x[1]] for x in d["bids"][:LEVELS]], "a": [[x[0], x[1]] for x in d["asks"][:LEVELS]]}

    def trades(self):
        d = get_json(f"{COINBASE}/products/{self.product}/trades?limit=100")
        out = []
        for x in reversed(d):  # API returns newest first
            tid = int(x["trade_id"])
            if self.last_id is not None and tid <= self.last_id:
                continue
            # Coinbase "side" is the maker side; store the taker side (the aggressor).
            taker = "buy" if x["side"] == "sell" else "sell"
            out.append({"k": "t", "t": iso_ms(x["time"]), "p": x["price"], "s": x["size"], "side": taker, "id": tid})
        if d:
            self.last_id = max(self.last_id or 0, max(int(x["trade_id"]) for x in d))
        return out


def kraken_pair(product):
    base, quote = product.split("-")
    return ("XBT" if base == "BTC" else base) + quote


class Kraken:
    name = "kraken"

    def __init__(self, product):
        self.product, self.pair, self.since = product, kraken_pair(product), None

    def book(self):
        d = get_json(f"{KRAKEN}/Depth?pair={self.pair}&count={LEVELS}")
        if d.get("error"):
            raise RuntimeError(f"kraken: {d['error']}")
        r = next(iter(d["result"].values()))
        return {"k": "b", "t": now_ms(), "b": [[x[0], x[1]] for x in r["bids"][:LEVELS]], "a": [[x[0], x[1]] for x in r["asks"][:LEVELS]]}

    def trades(self):
        q = f"{KRAKEN}/Trades?pair={self.pair}" + (f"&since={self.since}" if self.since else "")
        d = get_json(q)
        if d.get("error"):
            raise RuntimeError(f"kraken: {d['error']}")
        res = d["result"]
        last = res.pop("last", None)
        rows = next(iter(res.values()), [])
        first = self.since is None
        self.since = last
        if first:
            return []  # the first call only establishes the cursor
        return [{"k": "t", "t": int(float(x[2]) * 1000), "p": x[0], "s": x[1], "side": "buy" if x[3] == "b" else "sell",
                 "id": int(x[6]) if len(x) > 6 else None} for x in rows]


# ---------- storage ----------

class Store:
    def __init__(self, root, product):
        self.dir = pathlib.Path(root) / "mm" / product
        self.buf, self.hour = [], None

    def path_for(self, ms):
        t = dt.datetime.fromtimestamp(ms / 1000, dt.timezone.utc)
        return self.dir / t.strftime("%Y-%m-%d") / f"{t:%H}.jsonl.gz"

    def add(self, rec):
        p = self.path_for(rec["t"])
        if self.hour is not None and p != self.hour:
            self.flush()  # hour rolled over: close out the previous file's buffer
        self.hour = p
        self.buf.append(json.dumps(rec, separators=(",", ":")))

    def flush(self):
        if not self.buf or self.hour is None:
            return
        self.hour.parent.mkdir(parents=True, exist_ok=True)
        data = ("\n".join(self.buf) + "\n").encode()
        # One gzip member per flush, appended: readers see concatenated members as one stream.
        with open(self.hour, "ab") as f:
            f.write(gzip.compress(data, compresslevel=6))
            f.flush()
            os.fsync(f.fileno())
        self.buf = []


def hour_files(root):
    base = pathlib.Path(root) / "mm"
    return sorted(base.glob("*/*/*.jsonl.gz"), key=lambda p: (p.parent.name, p.name)) if base.exists() else []


def prune(root, keep_days, max_bytes, today=None):
    """Delete date dirs older than keep_days, then oldest hour files until total <= max_bytes. Returns removed paths."""
    removed = []
    base = pathlib.Path(root) / "mm"
    if not base.exists():
        return removed
    today = today or dt.datetime.now(dt.timezone.utc).date()
    cutoff = today - dt.timedelta(days=keep_days)
    for d in base.glob("*/*"):
        try:
            day = dt.date.fromisoformat(d.name)
        except ValueError:
            continue
        if day < cutoff:
            shutil.rmtree(d, ignore_errors=True)
            removed.append(str(d))
    files = hour_files(root)
    total = sum(f.stat().st_size for f in files)
    for f in files:
        if total <= max_bytes:
            break
        total -= f.stat().st_size
        f.unlink(missing_ok=True)
        removed.append(str(f))
    for d in base.glob("*/*"):
        if d.is_dir() and not any(d.iterdir()):
            d.rmdir()
    return removed


def read_records(path):
    """Yield records from an hour file, tolerating a truncated final member from a crash."""
    try:
        with gzip.open(path, "rt") as f:
            for line in f:
                if line.strip():
                    yield json.loads(line)
    except (EOFError, gzip.BadGzipFile, json.JSONDecodeError):
        return


# ---------- recorder loop ----------

def run(a):
    products = [p.strip().upper() for p in a.products.split(",") if p.strip()]
    sources = {p: (Kraken(p) if a.source == "kraken" else Coinbase(p, a.coinbase_level2)) for p in products}
    stores = {p: Store(a.out, p) for p in products}
    fails = {p: 0 for p in products}
    stop = {"now": False}

    def handle(sig, _):
        stop["now"] = True
    signal.signal(signal.SIGTERM, handle)
    signal.signal(signal.SIGINT, handle)

    max_bytes = int(a.max_gb * 1024 ** 3)
    removed = prune(a.out, a.keep_days, max_bytes)
    log(f"recording {products} from {a.source} to {pathlib.Path(a.out) / 'mm'}; pruned {len(removed)} on start")
    last_flush = last_prune = last_stat = time.monotonic()
    counts = {p: [0, 0] for p in products}
    deadline = time.monotonic() + a.duration if a.duration else None
    cycle = 0
    while not stop["now"] and (deadline is None or time.monotonic() < deadline):
        t0 = time.monotonic()
        cycle += 1
        for p in products:
            src = sources[p]
            try:
                b = src.book()
                stores[p].add(b)
                counts[p][0] += 1
                if cycle % max(1, a.trade_every) == 0:
                    for tr in src.trades():
                        stores[p].add(tr)
                        counts[p][1] += 1
                fails[p] = 0
            except Exception as e:  # network/HTTP/parse: back off, never crash-loop
                fails[p] += 1
                code = getattr(e, "code", "")
                if fails[p] in (1, 5) or fails[p] % 30 == 0:
                    log(f"{p} {src.name} error #{fails[p]}: {type(e).__name__} {code} {str(e)[:120]}")
                if a.fallback_kraken and src.name == "coinbase" and fails[p] >= 30:
                    log(f"{p}: switching to Kraken after {fails[p]} consecutive Coinbase failures")
                    sources[p], fails[p] = Kraken(p), 0
                    continue
                time.sleep(min(60, 2 ** min(fails[p], 6)))
        now = time.monotonic()
        if now - last_flush >= 60:
            for s in stores.values():
                s.flush()
            last_flush = now
        if now - last_prune >= 600:
            prune(a.out, a.keep_days, max_bytes)
            last_prune = now
        if now - last_stat >= 3600:
            log("hourly:", {p: {"books": c[0], "trades": c[1]} for p, c in counts.items()}, f"maxrss={maxrss_mb():.1f}MB")
            last_stat = now
        time.sleep(max(0.0, a.interval - (time.monotonic() - t0)))
    for s in stores.values():
        s.flush()
    log("stopped; flushed buffers", {p: {"books": c[0], "trades": c[1]} for p, c in counts.items()}, f"maxrss={maxrss_mb():.1f}MB")


def stats(a):
    files = hour_files(a.out)
    if not files:
        print("no data")
        return
    days = {}
    for f in files:
        key = (f.parent.parent.name, f.parent.name)
        d = days.setdefault(key, {"bytes": 0, "hours": 0, "books": 0, "trades": 0})
        d["bytes"] += f.stat().st_size
        d["hours"] += 1
        if not a.no_count:
            for r in read_records(f):
                d["books" if r.get("k") == "b" else "trades"] += 1
    print(f"{'product':10} {'day':10} {'hours':>5} {'MB':>8} {'books':>9} {'trades':>9}")
    for (p, day), d in sorted(days.items()):
        print(f"{p:10} {day:10} {d['hours']:5d} {d['bytes'] / 1e6:8.2f} {d['books']:9d} {d['trades']:9d}")
    print(f"total {sum(d['bytes'] for d in days.values()) / 1e6:.2f} MB")


def selftest():
    with tempfile.TemporaryDirectory() as tmp:
        s = Store(tmp, "BTC-USD")
        base = int(dt.datetime(2026, 10, 12, 17, 59, 50, tzinfo=dt.timezone.utc).timestamp() * 1000)
        s.add({"k": "b", "t": base, "b": [["60000.01", "0.5"]], "a": [["60000.02", "0.25"]]})
        s.flush()
        s.add({"k": "t", "t": base + 1000, "p": "60000.02", "s": "0.01", "side": "buy", "id": 1})
        s.flush()  # second gzip member in the same hour file
        s.add({"k": "t", "t": base + 20000, "p": "60001", "s": "0.02", "side": "sell", "id": 2})  # next hour
        s.flush()
        h17 = pathlib.Path(tmp) / "mm/BTC-USD/2026-10-12/17.jsonl.gz"
        h18 = pathlib.Path(tmp) / "mm/BTC-USD/2026-10-12/18.jsonl.gz"
        assert [r["k"] for r in read_records(h17)] == ["b", "t"], "multi-member gzip read"
        assert [r["id"] for r in read_records(h18)] == [2], "hour rollover"
        with open(h17, "ab") as f:
            f.write(gzip.compress(b'{"k":"t"}\n')[:-6])  # simulate a crash mid-member
        assert len(list(read_records(h17))) >= 2, "truncated tail tolerated"
        assert iso_ms("2026-10-12T17:40:01.5Z") == int(dt.datetime(2026, 10, 12, 17, 40, 1, 500000, tzinfo=dt.timezone.utc).timestamp() * 1000)
        assert kraken_pair("BTC-USD") == "XBTUSD" and kraken_pair("ETH-USD") == "ETHUSD"
        # Coinbase trade parsing: newest-first input, dedupe, taker side
        cb = Coinbase("BTC-USD")
        cb.last_id = 10
        rows = [{"trade_id": 12, "time": "2026-10-12T17:40:02Z", "price": "1", "size": "2", "side": "sell"},
                {"trade_id": 11, "time": "2026-10-12T17:40:01Z", "price": "1", "size": "2", "side": "buy"},
                {"trade_id": 10, "time": "2026-10-12T17:40:00Z", "price": "1", "size": "2", "side": "buy"}]
        global get_json
        real, get_json = get_json, (lambda url, timeout=10: rows)
        try:
            got = cb.trades()
        finally:
            get_json = real
        assert [g["id"] for g in got] == [11, 12] and got[1]["side"] == "buy" and cb.last_id == 12, "trade dedupe/side"
        # Pruning by age and by size cap
        old = pathlib.Path(tmp) / "mm/BTC-USD/2026-09-01"
        old.mkdir(parents=True)
        (old / "00.jsonl.gz").write_bytes(b"x" * 100)
        removed = prune(tmp, 21, 10 ** 9, today=dt.date(2026, 10, 12))
        assert any("2026-09-01" in r for r in removed) and not old.exists(), "age prune"
        big = pathlib.Path(tmp) / "mm/BTC-USD/2026-10-11"
        big.mkdir(parents=True)
        for h in range(3):
            (big / f"{h:02}.jsonl.gz").write_bytes(b"y" * 1000)
        prune(tmp, 21, 1500, today=dt.date(2026, 10, 12))
        left = hour_files(tmp)
        assert sum(f.stat().st_size for f in left) <= 1500 and all(f.parent.name == "2026-10-12" or f.name == "02.jsonl.gz" for f in left), "size cap keeps newest"
    print("selftest ok")


def main():
    p = argparse.ArgumentParser(description="Record public crypto order books and trades for market-making research.")
    p.add_argument("command", nargs="?", choices=["record", "stats"], default="record")
    p.add_argument("--out", default="data")
    p.add_argument("--products", default="BTC-USD")
    p.add_argument("--keep-days", type=int, default=21)
    p.add_argument("--max-gb", type=float, default=1.5)
    p.add_argument("--interval", type=float, default=1.0, help="seconds between polls per cycle")
    p.add_argument("--source", choices=["kraken", "coinbase"], default="kraken")
    p.add_argument("--fallback-kraken", action="store_true", help="with --source coinbase: switch to Kraken after 30 straight failures")
    p.add_argument("--coinbase-level2", action="store_true", help="full Coinbase book truncated to 10 levels (~1 MB/request; not for Fly)")
    p.add_argument("--trade-every", type=int, default=2, help="poll trades every N cycles (Kraken's since cursor loses nothing)")
    p.add_argument("--duration", type=float, default=0, help="stop after N seconds (testing)")
    p.add_argument("--no-count", action="store_true", help="stats: sizes only, skip decompressing")
    p.add_argument("--selftest", action="store_true")
    a = p.parse_args()
    if a.selftest:
        selftest()
    elif a.command == "stats":
        stats(a)
    else:
        run(a)


if __name__ == "__main__":
    main()
