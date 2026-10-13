"""Synthetic-but-realistic replay fixture for the real-retail-flow mode of src/wholesale.rs (no network, no keys).

Writes two files:
  tests/fixtures/retail_replay.json.gz   one hour from the open (2026-10-12 09:30-10:30 ET) for 6 names:
      iex     the IEX quotes and trades the stock bot would stream (what the wholesaler prices on); quotes once a
              second per name, often wider than the NBBO (IEX is ~3% of volume), from 5 minutes before the open
      sip     delayed-SIP trades as /v2/stocks/trades returns them, reduced to rows: real retail fills (sub-penny TRF
              prints at the wholesaler's price) plus the noise the filters must reject or tolerate: midpoint
              crosses (x.xx5, and x.xx25/x.xx75 in the half-penny-quoted name), derivatively priced "4" prints,
              round-penny TRF blocks, lit-exchange prints, non-retail sub-penny TRF prints, and late TRF reports
  tests/fixtures/sip_trades_page.json    one multi-symbol page in Alpaca's exact JSON shape (parser test)

The generator encodes what docs/real-retail-flow.md measured, not more: retail sides are close to uninformed (a
small herding lean on the past 5 minutes and a faint +60 s lean), median size 1 share, odd lots ~90%, a U-shaped
rate peaking at the open, more retail when volatility is high, 1-13% of prints outside the NBBO from TRF report
latency, and volatility bursts so the danger model (a volatility gauge) has something to rank. Deterministic.

Usage: .venv/bin/python python/gen_retail_replay_fixture.py
"""
import datetime as dt, gzip, json, pathlib
import numpy as np

ROOT = pathlib.Path(__file__).resolve().parents[1]
OUT = ROOT / "tests" / "fixtures" / "retail_replay.json.gz"
PAGE = ROOT / "tests" / "fixtures" / "sip_trades_page.json"
OPEN = int(dt.datetime(2026, 10, 12, 13, 30, tzinfo=dt.timezone.utc).timestamp() * 1000)
CLOSE = OPEN + 390 * 60_000
PRE, SECS, POST = 300, 3600, 360  # seconds of IEX quotes before the open / of prints / of quotes after the last print
STEP = 1.0  # NBBO path resolution, seconds: one NBBO per second, so the 1-per-second IEX quotes see every change

# sym, price, daily vol, NBBO spread choices ($) with probabilities, tick, retail prints/min at the full rate (half is kept), beta
NAMES = [
    ("SPY", 580.0, 0.010, ([0.01, 0.02], [0.92, 0.08]), 0.01, 70, 1.0),
    ("QQQ", 500.0, 0.013, ([0.01, 0.02], [0.90, 0.10]), 0.01, 60, 1.15),
    ("AAPL", 230.0, 0.016, ([0.01, 0.02], [0.85, 0.15]), 0.01, 110, 1.2),
    ("NVDA", 180.0, 0.030, ([0.005, 0.01], [0.60, 0.40]), 0.005, 260, 1.8),  # tick-constrained: half-penny quotes
    ("TSLA", 430.0, 0.035, ([0.01, 0.02, 0.03], [0.5, 0.3, 0.2]), 0.01, 170, 2.0),
    ("LLY", 900.0, 0.018, ([0.10, 0.20, 0.35], [0.4, 0.4, 0.2]), 0.01, 18, 0.6),
]


def r4(x):
    return int(np.round(x * 1e4))  # prices are stored in $0.0001 units


def main():
    rng = np.random.default_rng(20261013)
    n = int((PRE + SECS + POST) / STEP)
    t = OPEN - PRE * 1000 + np.arange(n) * STEP * 1000  # ms
    m = (t - OPEN) / 60_000
    # Volatility regime: elevated at the open (x2 decaying over ~15 min) plus a few 2-4 minute bursts (x2.5-4).
    reg = 1 + 1.0 * np.exp(-np.maximum(m, 0) / 15)
    for _ in range(5):
        c, w, h = rng.uniform(5, 60), rng.uniform(2, 4), rng.uniform(1.5, 3.0)
        reg += h * np.exp(-0.5 * ((m - c) / (w / 2)) ** 2)
    mkt_sd = NAMES[0][2] * np.sqrt(STEP / 23_400)
    mkt = rng.standard_normal(n) * mkt_sd * reg
    iex_q, iex_t, sip = [], [], []
    stats = dict(retail=0, mid_cross=0, half_cross=0, deriv=0, block=0, lit=0, nonretail=0, late=0)
    for k, (sym, px0, vol, (spreads, probs), tick, rate, beta) in enumerate(NAMES):
        idio = np.sqrt(max((vol * np.sqrt(STEP / 23_400)) ** 2 - (beta * mkt_sd) ** 2, 0))
        lr = beta * mkt + rng.standard_normal(n) * idio * reg
        mid = px0 * np.exp(np.cumsum(lr))
        # NBBO: a spread drawn per 10 s (wider when volatile), bid on the tick grid
        sp = np.repeat(rng.choice(spreads, size=n // int(10 / STEP) + 1, p=probs), int(10 / STEP))[:n]
        sp = np.where((reg > 2.2) & (rng.random(n) < 0.5), sp + tick, sp)
        bid = np.floor((mid - sp / 2) / tick + 1e-9) * tick
        ask = np.round((bid + sp) / tick) * tick
        bsz = rng.integers(1, 12, n) * 100
        asz = rng.integers(1, 12, n) * 100
        nb_mid = (bid + ask) / 2
        # IEX: one quote per second, often wider than the NBBO (IEX is ~3% of volume)
        for j in range(0, n, int(1 / STEP)):
            wb, wa = rng.choice([0, 0, 1, 2, 5], 2, p=[0.3, 0.25, 0.2, 0.15, 0.1])
            iex_q.append([k, int(t[j] - OPEN), r4(bid[j] - wb * tick), r4(ask[j] + wa * tick), int(rng.integers(1, 9)), int(rng.integers(1, 9))])
            if rng.random() < 0.35:  # an IEX print at the NBBO touch
                iex_t.append([k, int(t[j] - OPEN), r4(bid[j] if rng.random() < 0.5 else ask[j]), int(rng.integers(1, 5) * 100)])
        # Retail fills: Poisson, U-shaped from the open, more when volatile
        i0 = int(PRE / STEP)
        i1 = i0 + int(SECS / STEP)
        lam = 0.5 * rate / 60 * STEP * (1 + 1.2 * np.exp(-np.maximum(m, 0) / 20)) * (0.6 + 0.4 * reg)
        cnt = rng.poisson(lam[i0:i1])
        idx = np.repeat(np.arange(i0, i1), cnt)
        for j in idx:
            tf = t[j] + rng.uniform(0, STEP * 1000)
            past = 1e4 * (nb_mid[j] / nb_mid[max(j - int(300 / STEP), 0)] - 1)  # 5-minute move, bp
            fut = 1e4 * (nb_mid[min(j + int(60 / STEP), n - 1)] / nb_mid[j] - 1)  # +60 s move, bp (a faint lean only)
            pbuy = 0.5 + 0.04 * np.tanh(past / 15) + 0.004 * np.tanh(fut / 10)
            buy = rng.random() < pbuy
            s = int(min(max(np.round(np.exp(rng.normal(np.log(1.5), 2.0))), 1), 5000))
            spread = ask[j] - bid[j]
            # the real wholesaler's price: 5-35% of the spread inside the touch, in $0.0001 steps, sub-penny
            pi = max(np.floor(rng.uniform(0.05, 0.35) * spread * 1e4) / 1e4, 0.0001)
            p = ask[j] - pi if buy else bid[j] + pi
            p = np.round(p, 4)
            if abs(p * 100 - np.round(p * 100)) < 1e-6:
                p = np.round(p - 0.0001 if buy else p + 0.0001, 4)
            late = rng.random() < 0.06  # TRF report latency: the print lands seconds after the fill
            tp = tf + (rng.uniform(800, 4000) if late else rng.exponential(40))
            stats["late"] += late
            stats["retail"] += 1
            cond = ["@", "I"] if s < 100 else ["@"]
            sip.append([k, round(tp - OPEN, 1), r4(p), s, "D", cond, 1 if buy else -1])
        # Noise prints over the same span (all at the prevailing NBBO of a random step)
        def at(jj):
            return bid[jj], ask[jj]
        for kind, per_min in (("mid", rate * 0.12), ("deriv", rate * 0.03), ("block", rate * 0.05), ("lit", rate * 0.15), ("nonretail", rate * 0.04)):
            c = rng.poisson(per_min / 60 * SECS)
            for j in rng.integers(i0, i1, c):
                b, a = at(j)
                tp = t[j] + rng.uniform(0, STEP * 1000)
                s = int(rng.choice([100, 200, 300, 500, 1000]) if kind in ("block", "lit") else max(1, np.round(np.exp(rng.normal(3, 1.5)))))
                if kind == "mid":
                    p, x, cond = (b + a) / 2, "D", ["@"]
                    if abs((p * 100) % 1 - 0.25) < 1e-6 or abs((p * 100) % 1 - 0.75) < 1e-6:
                        stats["half_cross"] += 1
                    stats["mid_cross"] += 1
                elif kind == "deriv":
                    p, x, cond = b + rng.uniform(0, 1) * (a - b) + 0.0037, "D", ["@", "4"]
                    stats["deriv"] += 1
                elif kind == "block":
                    p, x, cond = (b if rng.random() < 0.5 else a), "D", ["@"]
                    stats["block"] += 1
                elif kind == "lit":
                    p, x, cond = (b if rng.random() < 0.5 else a), str(rng.choice(list("VQNPKZ"))), ["@"]
                    stats["lit"] += 1
                else:  # a sub-penny TRF print that isn't retail (riskless principal, ATS): leaks into the candidates
                    p, x, cond = b + rng.uniform(0.02, 0.98) * (a - b), "D", ["@"]
                    stats["nonretail"] += 1
                sip.append([k, round(tp - OPEN, 1), r4(p), s, x, cond, 0])
    sip.sort(key=lambda r: (r[1], r[0]))
    iex_q.sort(key=lambda r: (r[1], r[0]))
    iex_t.sort(key=lambda r: (r[1], r[0]))
    doc = dict(
        note="synthetic but realistic; see python/gen_retail_replay_fixture.py. Times are ms from open_ms; prices in $0.0001 units.",
        open_ms=OPEN, close_ms=CLOSE, names=[x[0] for x in NAMES], stats=stats,
        iex_quotes=iex_q, iex_trades=iex_t,  # [name, t, bid, ask, bid_size, ask_size] / [name, t, px, size]
        sip=sip,  # [name, t, price, size, exchange, conditions, true retail side (0: not a retail fill)]
    )
    raw = json.dumps(doc, separators=(",", ":")).encode()
    OUT.write_bytes(gzip.compress(raw, 9, mtime=0))
    # One multi-symbol page as Alpaca returns it (grouped by symbol, time ascending within each).
    first = [r for r in sip if 60_000 <= r[1] < 62_000][:60]
    trades = {}
    for i, r in enumerate(sorted(first, key=lambda r: (NAMES[r[0]][0], r[1]))):
        ts = dt.datetime.fromtimestamp((OPEN + r[1]) / 1000, dt.timezone.utc)
        ns = int(round((OPEN + r[1]) * 1e6)) % 1_000_000_000
        trades.setdefault(NAMES[r[0]][0], []).append(
            {"t": ts.strftime("%Y-%m-%dT%H:%M:%S.") + f"{ns:09d}Z", "x": r[4], "p": r[2] / 1e4, "s": r[3], "c": r[5], "i": 52983525029000 + i, "z": "C" if NAMES[r[0]][0] in ("QQQ", "NVDA", "TSLA", "AAPL") else "B"})
    PAGE.write_text(json.dumps({"trades": trades, "next_page_token": "U1BZfDIwMjYtMTAtMTJUMTM6MzE6MDIuMDAwMDAwMDAwWnwxMjM0NQ=="}, indent=1))
    print(f"wrote {OUT} ({OUT.stat().st_size} bytes, {len(sip)} SIP rows, {len(iex_q)} IEX quotes) {stats}")


if __name__ == "__main__":
    main()
