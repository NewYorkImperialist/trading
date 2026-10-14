"""Market-making backtest on recorded order books + trades (python/mm_recorder.py format). Research only.

Data: <data>/mm/<product>/<YYYY-MM-DD>/<HH>.jsonl.gz, records
  {"k":"b","t":ms,"b":[["px","sz"],...],"a":[...]}   top-10 book snapshot (~1/s)
  {"k":"t","t":ms,"p":"px","s":"sz","side":"buy"|"sell","id":..}   trade, side = TAKER side

Why not hftbacktest: it is built around incremental L2/L3 depth events (and pulls numba/llvmlite, ~150 MB of disk);
our recorder stores 1-second top-10 snapshots. This file is a small, transparent queue-position simulator instead.

ASSUMPTIONS (read these before trusting any number)
 1. One resting order per side. A new order JOINS THE BACK of the queue at its price: queue_ahead = displayed size at
    that level in the latest snapshot when the order becomes live (0 if the level is empty / inside the spread).
 2. Queue ahead shrinks ONLY by trades at our price (taker sells for our bid, taker buys for our ask). A trade
    THROUGH our price (sell below our bid / buy above our ask) means the level was exhausted: we fill.
    Size reductions in snapshots are treated as cancellations BEHIND us ("conservative", default) or removed
    proportionally from the queue ahead ("proportional"). If our level vanishes from the book, queue_ahead = 0.
 3. Fill size per trade = min(our remaining qty, trade size left after the queue ahead). Our orders never change
    other traders' behaviour (no market impact, no information leakage) — optimistic for real life.
 4. Latency: new quotes go live, and cancels take effect, `latency_ms` after the decision; a quote can still be
    filled until its cancel lands. Decisions are made on book snapshots (≈1 s), not on every tick.
 5. 1-second snapshots miss intra-second book changes; trades are complete (Kraken `since` cursor). Queue
    positions are therefore approximate. Prices never cross: our bid ≤ best ask − tick, ask ≥ best bid + tick.
 6. Maker fee is charged on fill notional (negative = rebate). P&L is marked to mid. No funding, no slippage on exit:
    any end inventory is marked at the last mid.
 Metrics: spread captured = Σ qty·(mid − px) for buys and qty·(px − mid) for sells at fill time; adverse selection
 at 1 s / 10 s = Σ signed qty·(mid(t+Δ) − mid(t)) (negative = picked off); break-even maker fee = gross P&L / filled
 notional (a fee above it loses money).

CLI:
  python python/mm_backtest.py --data data/mm_sample --product BTC-USD --strategy as|naive [--fee F] --out report.json
  python python/mm_backtest.py --data ... --scenarios     # all strategies × fee scenarios
  python python/mm_backtest.py --data data/mm_fly --scenarios --days 2026-10-13,2026-10-14 --out r.json
 The CLI streams the hour files (one hour in memory at a time, re-read per strategy), so multi-day runs stay small.
  python python/mm_backtest.py --selftest
"""
import argparse, bisect, glob, gzip, json, math, os, sys, time
from array import array

FEE_SCENARIOS = {"retail_0.40%": 0.0040, "retail_0.25%": 0.0025, "mid_0.05%": 0.0005, "zero": 0.0, "rebate_-0.01%": -0.0001}


# ---------------- data ----------------
def list_files(data_dir, product, days=None):
    """Hour files, oldest first; `days` (iterable of "YYYY-MM-DD") keeps only those day directories."""
    files = sorted(glob.glob(os.path.join(data_dir, "mm", product, "*", "*.jsonl.gz")))
    if days is not None:
        keep = set(days)
        files = [f for f in files if os.path.basename(os.path.dirname(f)) in keep]
    return files


def read_file(f):
    """One hour file as sorted events. The recorder files each record by its own timestamp's hour, but trades and
    books within an hour are appended out of order, so each file is sorted on its own."""
    ev = []
    try:
        with gzip.open(f, "rt") as fh:
            for line in fh:
                try:
                    r = json.loads(line)
                except ValueError:
                    continue
                if r.get("k") == "b":
                    b = [(float(p), float(s)) for p, s in r.get("b", [])]
                    a = [(float(p), float(s)) for p, s in r.get("a", [])]
                    if b and a:
                        ev.append((r["t"], 0, b, a))
                elif r.get("k") == "t":
                    ev.append((r["t"], 1, float(r["p"]), float(r["s"]), r.get("side")))
    except (OSError, EOFError):
        pass  # a partially written current hour: keep what was read
    ev.sort(key=lambda e: (e[0], e[1]))
    return ev


def stream(files):
    """Events of all `files` in time order, holding one hour in memory at a time (multi-day runs stay small)."""
    for f in files:
        yield from read_file(f)


def load(data_dir, product):
    """Everything in memory, globally sorted (fine for hours of data; use stream() for days)."""
    files = list_files(data_dir, product)
    ev = [e for f in files for e in read_file(f)]
    ev.sort(key=lambda e: (e[0], e[1]))
    return ev, files


def infer_tick(ev):
    px = sorted({p for e in ev[:2000] if e[1] == 0 for side in (e[2], e[3]) for p, _ in side})
    diffs = [round(b - a, 8) for a, b in zip(px, px[1:]) if b - a > 1e-9]
    return min(diffs) if diffs else 0.01


# ---------------- strategies ----------------
class Naive:
    """Symmetric quotes at ±h around mid; stops quoting the side that would exceed the inventory limit."""
    name = "naive"
    def __init__(self, h_bp=2.0, size=0.01, max_inv=0.05):
        self.h, self.size, self.max_inv = h_bp / 1e4, size, max_inv
    def quotes(self, mid, inv, sigma):
        bid = mid * (1 - self.h) if inv + self.size <= self.max_inv + 1e-12 else None
        ask = mid * (1 + self.h) if inv - self.size >= -self.max_inv - 1e-12 else None
        return bid, ask


class AvellanedaStoikov:
    """Reservation price skewed against inventory; half-spread scales with recent volatility."""
    name = "as"
    def __init__(self, size=0.01, max_inv=0.05, h_min_bp=1.0, vol_mult=1.5, horizon_s=10, skew_bp=3.0):
        self.size, self.max_inv, self.h_min, self.vol_mult, self.horizon, self.skew = size, max_inv, h_min_bp / 1e4, vol_mult, horizon_s, skew_bp / 1e4
    def quotes(self, mid, inv, sigma):
        q = inv / self.max_inv                                   # −1 … 1
        r = mid * (1 - q * self.skew)                            # long → lower both quotes to sell
        h = max(self.h_min, self.vol_mult * sigma * math.sqrt(self.horizon))
        bid = r * (1 - h) if inv + self.size <= self.max_inv + 1e-12 else None
        ask = r * (1 + h) if inv - self.size >= -self.max_inv - 1e-12 else None
        return bid, ask


# ---------------- simulator ----------------
class Order:
    __slots__ = ("side", "px", "qty", "live_at", "cancel_at", "queue", "placed")
    def __init__(self, side, px, qty, live_at):
        self.side, self.px, self.qty, self.live_at, self.cancel_at, self.queue, self.placed = side, px, qty, live_at, None, None, False


def level_size(levels, px, tick):
    for p, s in levels:
        if abs(p - px) < tick / 2:
            return s
    return 0.0


def simulate(ev, strat, fee=0.0, latency_ms=200, refresh_ms=1000, queue_mode="conservative", tick=None, vol_window_s=60):
    """`ev` is a list or any time-ordered iterable of events (e.g. stream(files)); with an iterable, pass `tick`."""
    tick = tick or infer_tick(ev)
    rnd = lambda x, up: (math.ceil(x / tick - 1e-9) if up else math.floor(x / tick + 1e-9)) * tick
    cash = inv = 0.0
    orders = {"bid": None, "ask": None}
    pending = []                                   # orders not yet live
    fills = []                                     # (t, side_sign, px, qty, mid)
    mids_t, mids = array("d"), array("d")          # compact: a 2-day run keeps ~170k of each
    first_t = last_t = None
    n_ev = [0, 0]                                  # books, trades seen
    book = None
    last_decision = -1e18
    traded_at_level = {"bid": 0.0, "ask": 0.0}      # trade volume at our level since the last snapshot
    inv_samples = array("d")

    def mid_at(t):
        i = bisect.bisect_right(mids_t, t) - 1
        return mids[i] if i >= 0 else None

    def fill(o, q, t, mid):
        nonlocal cash, inv
        sgn = 1 if o.side == "bid" else -1
        cash -= sgn * q * o.px + abs(q * o.px) * fee
        inv += sgn * q
        o.qty -= q
        fills.append((t, sgn, o.px, q, mid))

    for e in ev:
        t = e[0]
        if first_t is None:
            first_t = t
        last_t = t
        n_ev[e[1]] += 1
        # Activate pending quotes and apply cancels whose latency has elapsed.
        for side in ("bid", "ask"):
            o = orders[side]
            if o and o.cancel_at is not None and t >= o.cancel_at:
                orders[side] = None
        still = []
        for o in pending:
            if t >= o.live_at and book:
                o.queue = level_size(book[0] if o.side == "bid" else book[1], o.px, tick)
                o.placed = True
                orders[o.side] = o
                traded_at_level[o.side] = 0.0
            else:
                still.append(o)
        pending = still

        if e[1] == 1:  # trade
            _, _, p, s, taker = e
            mid = mids[-1] if mids else p
            o = orders["bid"] if taker == "sell" else orders["ask"] if taker == "buy" else None
            if o and o.placed and o.qty > 1e-12:
                through = p < o.px - tick / 2 if o.side == "bid" else p > o.px + tick / 2
                at = abs(p - o.px) < tick / 2
                if through:
                    fill(o, min(o.qty, s), t, mid)
                elif at:
                    traded_at_level[o.side] += s
                    left = s - o.queue
                    o.queue = max(0.0, o.queue - s)
                    if left > 1e-12:
                        fill(o, min(o.qty, left), t, mid)
                if o.qty <= 1e-12:
                    orders[o.side] = None
            continue

        # Book snapshot
        _, _, b, a = e
        best_bid, best_ask = b[0][0], a[0][0]
        mid = (best_bid + best_ask) / 2
        if book:
            for side, levels, old_levels in (("bid", b, book[0]), ("ask", a, book[1])):
                o = orders[side]
                if not (o and o.placed):
                    continue
                new, old = level_size(levels, o.px, tick), level_size(old_levels, o.px, tick)
                if new == 0.0 and not any(abs(p - o.px) < tick / 2 for p, _ in levels):
                    # Our level is gone from the visible book; if price moved beyond the top 10 we keep position.
                    inside = (o.px >= levels[-1][0]) if side == "bid" else (o.px <= levels[-1][0])
                    if inside:
                        o.queue = 0.0
                elif queue_mode == "proportional" and old > 0:
                    cancelled = max(0.0, old - new - traded_at_level[side])
                    if cancelled > 0 and old > 0:
                        o.queue = max(0.0, o.queue - cancelled * min(1.0, o.queue / old))
                traded_at_level[side] = 0.0
        book = (b, a)
        mids_t.append(t); mids.append(mid)
        inv_samples.append(inv)

        if t - last_decision < refresh_ms:
            continue
        last_decision = t
        # Volatility: std of 1-snapshot log mid returns over the window.
        k = bisect.bisect_left(mids_t, t - vol_window_s * 1000)
        w = mids[k:]
        rets = [math.log(w[i + 1] / w[i]) for i in range(len(w) - 1) if w[i] > 0]
        sigma = (sum(r * r for r in rets) / len(rets)) ** .5 if len(rets) > 5 else 0.0
        # Strategies that need the clock (e.g. a fair-value model looked up as of t) implement quotes_at.
        qb, qa = strat.quotes_at(t, mid, inv, sigma) if hasattr(strat, "quotes_at") else strat.quotes(mid, inv, sigma)
        want = {"bid": None if qb is None else min(rnd(qb, False), best_ask - tick),
                "ask": None if qa is None else max(rnd(qa, True), best_bid + tick)}
        for side in ("bid", "ask"):
            cur = orders[side]
            pend = next((o for o in pending if o.side == side), None)
            target = want[side]
            live_px = cur.px if (cur and cur.cancel_at is None) else (pend.px if pend else None)
            if target is not None and live_px is not None and abs(target - live_px) < tick / 2:
                continue  # already quoting there
            if cur and cur.cancel_at is None:
                cur.cancel_at = t + latency_ms
            if pend:
                pending.remove(pend)
            if target is not None:
                pending.append(Order(side, target, strat.size, t + latency_ms))

    last_mid = mids[-1] if mids else 0.0
    pnl = cash + inv * last_mid
    notional = sum(px * q for _, _, px, q, _ in fills)
    fees = notional * fee
    gross = pnl + fees
    spread = sum(q * (m - px) if s > 0 else q * (px - m) for _, s, px, q, m in fills)
    adv = {}
    for d in (1, 5, 10, 30):
        tot = 0.0
        for tt, s, px, q, m in fills:
            m2 = mid_at(tt + d * 1000)
            if m2 is not None:
                tot += s * q * (m2 - m)
        adv[f"{d}s"] = tot
    hours = (last_t - first_t) / 3.6e6 if first_t is not None else 0
    return {
        "strategy": strat.name, "params": {k: v for k, v in vars(strat).items()}, "fee": fee, "latency_ms": latency_ms,
        "queue_mode": queue_mode, "tick": tick, "hours": round(hours, 3),
        "events": n_ev[0] + n_ev[1], "books": n_ev[0], "trades": n_ev[1], "from_ms": first_t, "to_ms": last_t,
        "fills": len(fills), "buys": sum(1 for f in fills if f[1] > 0), "sells": sum(1 for f in fills if f[1] < 0),
        "filled_notional": round(notional, 2), "spread_captured": round(spread, 4),
        "adverse_selection_1s": round(adv["1s"], 4), "adverse_selection_10s": round(adv["10s"], 4),
        "adverse_selection_5s": round(adv["5s"], 4), "adverse_selection_30s": round(adv["30s"], 4),
        "markout_bp": {k: round(v / notional * 1e4, 4) if notional else None for k, v in adv.items()},
        "fees": round(fees, 4), "gross_pnl": round(gross, 4), "net_pnl": round(pnl, 4),
        "break_even_fee": (gross / notional) if notional else None,
        "inventory": {"final": round(inv, 6), "max_abs": round(max((abs(x) for x in inv_samples), default=0), 6),
                      "mean_abs": round(sum(abs(x) for x in inv_samples) / len(inv_samples), 6) if inv_samples else 0},
    }


def make(name, args):
    if name == "naive":
        return Naive(h_bp=args.h_bp, size=args.size, max_inv=args.max_inv)
    if name == "as":
        return AvellanedaStoikov(size=args.size, max_inv=args.max_inv, h_min_bp=args.h_min_bp, vol_mult=args.vol_mult, skew_bp=args.skew_bp)
    raise SystemExit("strategy must be as|naive")


# ---------------- self-test ----------------
def selftest():
    def book(t, bid=100.0, ask=101.0, bsz=5.0, asz=5.0):
        return (t, 0, [(bid, bsz), (bid - 1, 9.0)], [(ask, asz), (ask + 1, 9.0)])
    class Fixed:
        name = "fixed"; size = 1.0
        def __init__(self, bid, ask): self.b, self.a = bid, ask
        def quotes(self, mid, inv, sigma): return self.b, self.a
    # 1) Queue: our bid at 100 joins behind 5; trades of 3 then 3 → first only shrinks the queue, second fills 1.
    ev = [book(0), book(1000), (1500, 1, 100.0, 3.0, "sell"), (1600, 1, 100.0, 3.0, "sell"), book(2000)]
    r = simulate(ev, Fixed(100.0, None), latency_ms=100, tick=1.0)
    assert r["fills"] == 1 and r["buys"] == 1, r
    # 2) Not enough volume: 4 < queue 5 → no fill.
    ev = [book(0), book(1000), (1500, 1, 100.0, 4.0, "sell"), book(2000)]
    assert simulate(ev, Fixed(100.0, None), latency_ms=100, tick=1.0)["fills"] == 0
    # 3) Trade through our price fills immediately (queue irrelevant).
    ev = [book(0), book(1000), (1500, 1, 99.0, 0.5, "sell"), book(2000)]
    r = simulate(ev, Fixed(100.0, None), latency_ms=100, tick=1.0)
    assert r["fills"] == 1, r
    # 4) Latency: order decided at t=1000 goes live at 1300; a through-trade at 1100 must not fill it.
    ev = [book(1000), (1100, 1, 99.0, 5.0, "sell"), book(2000)]
    assert simulate(ev, Fixed(100.0, None), latency_ms=300, tick=1.0)["fills"] == 0
    ev = [book(1000), (1400, 1, 99.0, 5.0, "sell"), book(2000)]
    assert simulate(ev, Fixed(100.0, None), latency_ms=300, tick=1.0)["fills"] == 1
    # 5) Round trip with zero fee: buy at 100, sell at 101 with mid 100.5 → +1 gross, break-even fee = 1/201.
    ev = [book(0, bsz=0.0001), (500, 1, 99.0, 1.0, "sell"), (600, 1, 102.0, 1.0, "buy"), book(1000)]
    r = simulate(ev, Fixed(100.0, 101.0), latency_ms=100, tick=1.0)
    assert r["fills"] == 2 and abs(r["gross_pnl"] - 1.0) < 1e-9 and abs(r["break_even_fee"] - 1 / 201) < 1e-9, r
    # 6) Fees: 0.25% on 201 notional = 0.5025 → net 0.4975.
    r = simulate(ev, Fixed(100.0, 101.0), fee=0.0025, latency_ms=100, tick=1.0)
    assert abs(r["net_pnl"] - (1.0 - 201 * 0.0025)) < 1e-9, r
    # 7) Inventory skew: AS quotes lower when long.
    s = AvellanedaStoikov(max_inv=1.0, skew_bp=10)
    b0, a0 = s.quotes(100.0, 0.0, 0.0); b1, a1 = s.quotes(100.0, 0.5, 0.0)
    assert b1 < b0 and a1 < a0
    print("selftest ok: queue joins at back, fills only after volume trades through, latency, fees, break-even, skew")


def main():
    p = argparse.ArgumentParser(description="Queue-aware market-making backtest on recorded books + trades.")
    p.add_argument("--data", default="data/mm_sample")
    p.add_argument("--product", default="BTC-USD")
    p.add_argument("--strategy", default="as")
    p.add_argument("--fee", type=float, default=0.0)
    p.add_argument("--latency-ms", type=int, default=200)
    p.add_argument("--refresh-ms", type=int, default=1000)
    p.add_argument("--queue-mode", choices=["conservative", "proportional"], default="conservative")
    p.add_argument("--size", type=float, default=0.01)
    p.add_argument("--max-inv", type=float, default=0.05)
    p.add_argument("--h-bp", type=float, default=2.0, help="naive half-spread in bp")
    p.add_argument("--h-min-bp", type=float, default=1.0)
    p.add_argument("--vol-mult", type=float, default=1.5)
    p.add_argument("--skew-bp", type=float, default=3.0)
    p.add_argument("--scenarios", action="store_true", help="naive (several h) + as, each × all fee scenarios, + do-nothing")
    p.add_argument("--days", help="comma-separated YYYY-MM-DD day directories to use (default: all)")
    p.add_argument("--out")
    p.add_argument("--selftest", action="store_true")
    a = p.parse_args()
    if a.selftest:
        return selftest()
    t0 = time.time()
    # Streamed: each run re-reads the hour files one at a time instead of holding days of events in memory.
    files = list_files(a.data, a.product, a.days.split(",") if a.days else None)
    head = next((h for h in map(read_file, files) if h), None)
    if not head:
        raise SystemExit(f"no data under {a.data}/mm/{a.product}" + (f" for {a.days}" if a.days else ""))
    ev = lambda: stream(files)
    meta = {"files": len(files), "days": sorted({os.path.basename(os.path.dirname(f)) for f in files})}
    kw = dict(latency_ms=a.latency_ms, refresh_ms=a.refresh_ms, queue_mode=a.queue_mode, tick=infer_tick(head))
    if a.scenarios:
        runs = [{"strategy": "do_nothing", "net_pnl": 0.0, "fills": 0}]
        strats = [Naive(h, a.size, a.max_inv) for h in (0.5, 1.0, 2.0, 5.0)] + [AvellanedaStoikov(a.size, a.max_inv, a.h_min_bp, a.vol_mult, skew_bp=a.skew_bp)]
        for s in strats:
            base = simulate(ev(), s, fee=0.0, **kw)       # fills don't depend on fee; reprice fees per scenario
            for name, f in FEE_SCENARIOS.items():
                r = dict(base); r["fee_scenario"] = name; r["fee"] = f
                r["fees"] = round(base["filled_notional"] * f, 4); r["net_pnl"] = round(base["gross_pnl"] - r["fees"], 4)
                runs.append(r)
        out = {"meta": meta, "runs": runs}
    else:
        out = {"meta": meta, "run": simulate(ev(), make(a.strategy, a), fee=a.fee, **kw)}
    first = out["runs"][1] if a.scenarios else out["run"]
    meta.update({k: first[k] for k in ("events", "books", "trades", "from_ms", "to_ms")})
    out["meta"]["runtime_s"] = round(time.time() - t0, 2)
    text = json.dumps(out, indent=2)
    if a.out:
        with open(a.out, "w") as fh:
            fh.write(text)
    print(text if not a.scenarios else json.dumps({"meta": out["meta"], "summary": [
        {k: r.get(k) for k in ("strategy", "fee_scenario", "fills", "spread_captured", "adverse_selection_10s", "gross_pnl", "net_pnl", "break_even_fee")}
        | ({"h_bp": round(r["params"].get("h", 0) * 1e4, 2)} if "params" in r and r["strategy"] == "naive" else {})
        for r in out["runs"] if r.get("fee_scenario") in (None, "zero", "retail_0.25%")]}, indent=1))


if __name__ == "__main__":
    main()
