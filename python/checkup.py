"""Checkup: one plain-English report for everything that is waiting on time or data. Read-only.

    .venv/bin/python python/checkup.py [--url http://127.0.0.1:8080] [--no-pull] [--skip-backtest]

Needs the dashboard tunnel (`fly proxy 8080:8080 -a paper-lab-jl`; scripts/checkup.sh opens one if none is up) and
the `fly` CLI for the fee check and the market-making data pull. It never places orders, never swaps models and never
prints API keys: the fee check runs inside the Fly machine, reads the keys from its environment there, and prints
only counts.

Market-making backtest: once data/mm_fly holds 2 full UTC days (all 24 hour files each), the checkup runs
python/mm_backtest.py --scenarios over the full days only (streamed hour by hour, so memory stays small) and caches the
result in data/mm_fly/backtest/, keyed by the set of days and their file sizes; reruns print the cached result
instantly. --skip-backtest never starts a new run (the first one takes about a minute) but still prints a cached result.
"""
import argparse, base64, datetime as dt, json, pathlib, subprocess, sys, urllib.request
from zoneinfo import ZoneInfo

ROOT = pathlib.Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "python"))
ET = ZoneInfo("America/New_York")
APP = "paper-lab-jl"
MM_REMOTE = "/app/var/mm"
MM_LOCAL = ROOT / "data/mm_fly"
PRODUCT = "BTC-USD"
STOCK_NAMES = {"ml": "Bot", "random": "Random picks", "benchmark": "Hold SPY"}
CRYPTO_ORDER = ["slow", "fast", "random", "hold_btc", "hold_all"]


def get(base, path):
    with urllib.request.urlopen(base + path, timeout=30) as r:
        return json.load(r)


def fly(cmd, timeout=120):
    r = subprocess.run(["fly", "ssh", "console", "-a", APP, "-C", cmd], capture_output=True, text=True, timeout=timeout)
    lines = [l for l in r.stdout.splitlines() if not l.startswith("Connecting to")]
    return r.returncode, "\n".join(lines).strip()


def remote_python(src, timeout=120):
    b64 = base64.b64encode(src.encode()).decode()
    return fly(f"python3 -c \"import base64;exec(base64.b64decode('{b64}'))\"", timeout)


def section(title):
    print(f"\n== {title} " + "=" * max(0, 60 - len(title)))


# 1. stocks --------------------------------------------------------------------------------------------------------
def session_returns(points, cap):
    """{book: {ET session: return}}: each session's last equity over the previous session's last (or `cap`) − 1."""
    by = {}
    for p in points:
        t = dt.datetime.fromisoformat(p["t"].replace("Z", "+00:00")).astimezone(ET)
        by.setdefault(p["s"], {}).setdefault(t.date().isoformat(), []).append((t, float(p["e"])))
    out = {}
    for b, days in by.items():
        prev, out[b] = cap, {}
        for day in sorted(days):
            last = max(days[day])[1]
            out[b][day] = last / prev - 1
            prev = last
    return out


def sign_flip_p(xs, draws=4000, seed=12345):
    """Two-sided sign-flip test of "mean excess = 0" (as dashboard/src/leaderboard.ts): exact over all 2^n sign
    flips for n <= 12, otherwise `draws` seeded random flips. None without data."""
    import numpy as np
    x = np.asarray(xs, float)
    n = len(x)
    if not n:
        return None
    obs = abs(x.sum()) - 1e-15
    if n <= 12:
        signs = 1 - 2 * ((np.arange(1 << n)[:, None] >> np.arange(n)) & 1)
    else:
        signs = np.where(np.random.default_rng(seed).random((draws, n)) < .5, -1, 1)
    return float((np.abs(signs @ x) >= obs).mean())


def stocks(base):
    section("STOCKS: bot vs random vs SPY, per session")
    pts = get(base, "/api/equity?days=365").get("points", [])
    st = get(base, "/api/status")
    cap = st.get("capital") or 100000.0
    rets = session_returns(pts, cap)
    days = sorted({d for r in rets.values() for d in r})
    if not days:
        print("no sessions yet")
        return
    books = [b for b in ("ml", "random", "benchmark") if b in rets]
    print("  session     " + "".join(f"{STOCK_NAMES.get(b, b):>14}" for b in books) + "   bot−random")
    wins, gaps = 0, []
    for day in days:
        row = f"  {day}  " + "".join(f"{rets[b][day] * 100:>13.2f}%" if day in rets[b] else f"{'—':>14}" for b in books)
        if day in rets.get("ml", {}) and day in rets.get("random", {}):
            gap = (rets["ml"][day] - rets["random"][day]) * 1e4
            wins += gap > 0
            gaps.append(gap)
            row += f"   {gap:+7.1f} bp"
        print(row)
    if gaps:
        import numpy as np
        g = np.array(gaps)
        line = f"  overall: bot beat random on {wins}/{len(g)} session(s); average gap {g.mean():+.1f} bp/day, cumulative {g.sum():+.1f} bp"
        if len(g) > 1:
            boots = g[np.random.default_rng(0).integers(0, len(g), (5000, len(g)))].mean(1)
            lo, hi = np.percentile(boots, [2.5, 97.5])
            line += f" (95% range {lo:+.1f}..{hi:+.1f}); chance it's really no better: {(boots <= 0).mean():.0%}"
        print(line)
        print(f"  luck test (sign-flip): p = {sign_flip_p(g):.3f}")
        if len(g) < 20:
            print(f"  (only {len(g)} session(s): far too few to call. Around 20 are needed.)")
    for line in baseline_report(st, rets):
        print(line)


def baseline_report(status, rets):
    """Lines scoring every book that declares a `baseline` in books_meta (e.g. patient → patient_random) against that
    same-policy random book, per session. Sessions where the book's equity didn't move are marked flat; a book's
    current `note` (why it is sitting flat, e.g. no threshold_q995) is printed under its table."""
    meta = status.get("books_meta") or []
    names = {m.get("key"): m.get("name") or m.get("key") for m in meta}
    books = status.get("portfolios") or {}
    out = []
    for m in meta:
        key, vs = m.get("key"), m.get("baseline")
        if not key or not vs:
            continue
        name, vname = names.get(key, key), names.get(vs, vs)
        out.append("")
        title = f"STOCKS: {name} vs {vname} (its same-policy random), per session"
        out.append(f"== {title} " + "=" * max(0, 60 - len(title)))
        note = (books.get(key) or {}).get("note")
        vnote = (books.get(vs) or {}).get("note")
        mine, theirs = rets.get(key, {}), rets.get(vs, {})
        days = sorted(set(mine) | set(theirs)) if mine else []
        if not days:
            out.append(f"  no sessions yet for {name}")
        else:
            out.append(f"  session     {name:>14}{vname:>16}      excess")
        xs, wins, flat = [], 0, 0
        for day in days:
            a, b = mine.get(day), theirs.get(day)
            row = f"  {day}  " + (f"{a * 100:>13.2f}%" if a is not None else f"{'—':>14}") + (f"{b * 100:>15.2f}%" if b is not None else f"{'—':>16}")
            if a is not None and b is not None:
                x = (a - b) * 1e4
                xs.append(x)
                wins += x > 0
                row += f"   {x:+7.1f} bp"
            if a is not None and abs(a) < 1e-12:
                flat += 1
                row += "   flat"
            out.append(row)
        if xs:
            p = sign_flip_p(xs)
            out.append(f"  overall: {name} beat {vname} on {wins}/{len(xs)} session(s); average {sum(xs) / len(xs):+.1f} bp/day,"
                       f" cumulative {sum(xs):+.1f} bp; luck test (sign-flip) p = {p:.3f}")
            if len(xs) < 20:
                out.append(f"  (only {len(xs)} session(s): far too few to call. Around 20 are needed.)")
        if flat:
            out.append(f"  {name} sat flat (equity unchanged) on {flat}/{len(mine)} session(s).")
        if note:
            out.append(f"  ** {name} is SITTING FLAT right now: {note}")
        if vnote and vnote != note:
            out.append(f"  ** {vname} is sitting flat right now: {vnote}")
    return out


def costs(base):
    """What the real bot's trades cost vs the price it expected and vs the quote mid (python/trade_costs.py).
    Reads /api/costs (every live fill and order); an older service without it falls back to /api/status, which
    only has the latest 100 fills and no order records."""
    import trade_costs
    section("STOCKS: what trading really costs")
    try:
        d = get(base, "/api/costs")
        fills, execs = d.get("fills") or [], d.get("executions") or []
    except Exception:
        fills, execs = get(base, "/api/status").get("fills") or [], []
        print("  (service has no /api/costs yet: using the latest 100 fills only, no partial/unfilled counts)")
    for line in trade_costs.report(fills, execs):
        print(line)


# 2. crypto --------------------------------------------------------------------------------------------------------
def crypto(base):
    section("CRYPTO: the race since $1,000,000")
    st = get(base, "/api/crypto/status")
    cap = st.get("capital") or 1_000_000.0
    books = st.get("books") or {}
    print(f"  {'book':<22}{'return':>9}{'profit':>13}{'fees paid':>12}{'trades':>8}{'holding':>9}")
    for k in CRYPTO_ORDER + [k for k in books if k not in CRYPTO_ORDER]:
        b = books.get(k)
        if not b:
            continue
        eq = float(b.get("equity", cap))
        tag = " (real)" if k == "slow" else ""
        print(f"  {(b.get('name') or k) + tag:<22}{(eq / cap - 1) * 100:>8.2f}%{eq - cap:>13,.0f}{float(b.get('fees_paid', 0)):>12,.0f}"
              f"{int(b.get('trades', 0)):>8}{len(b.get('positions') or []):>9}")
    if st.get("error"):
        print(f"  engine error: {st['error']}")
    print("  (Every book except Slow breakout is simulated. Fees are what each trade would cost at Alpaca's crypto rate.)")
    return st


# 3. crypto fee records ------------------------------------------------------------------------------------------
FEE_CHECK = r'''
import json, os, urllib.request
k, s = os.environ.get("CRYPTO_APCA_API_KEY_ID"), os.environ.get("CRYPTO_APCA_API_SECRET_KEY")
if not k or not s:
    print(json.dumps({"error": "crypto keys not set on the machine"})); raise SystemExit
def get(path):
    req = urllib.request.Request("https://paper-api.alpaca.markets" + path, headers={"APCA-API-KEY-ID": k, "APCA-API-SECRET-KEY": s})
    with urllib.request.urlopen(req, timeout=30) as r:
        return json.load(r)
out = {}
for t in ("FILL", "CFEE"):
    rows, token = [], None
    for _ in range(20):
        page = get(f"/v2/account/activities/{t}?page_size=100&direction=desc" + (f"&page_token={token}" if token else ""))
        rows += page
        if len(page) < 100:
            break
        token = page[-1]["id"]
    out[t] = {"count": len(rows), "net": sum(float(r.get("net_amount") or 0) for r in rows),
              "qty": sum(abs(float(r.get("qty") or 0)) for r in rows), "symbols": sorted({r.get("symbol") for r in rows if r.get("symbol")}),
              "first": min((r.get("transaction_time") or r.get("date") or "" for r in rows), default=None)}
print(json.dumps(out))
'''


def fees():
    section("CRYPTO FEE RECORDS (real Alpaca paper account)")
    try:
        code, out = remote_python(FEE_CHECK)
        d = json.loads(out.splitlines()[-1])
    except Exception as e:
        print(f"  could not check: {e}")
        return None
    if "error" in d:
        print(f"  could not check: {d['error']}")
        return None
    fills, cfee = d["FILL"]["count"], d["CFEE"]["count"]
    if fills == 0:
        verdict = "no trades yet"
        print("  no trades yet: Slow breakout hasn't bought anything, so there's nothing to charge a fee on.")
    elif cfee:
        verdict = "fees recorded"
        print(f"  fees recorded: {fills} fills and {cfee} fee records (CFEE). Alpaca charges the fee in the coin itself,"
              f" so the records show coin amounts ({', '.join(d['CFEE']['symbols'])}).")
    else:
        verdict = "trades but no fee records"
        print(f"  trades but no fee records: {fills} fills, 0 CFEE records. The dashboard's fee number is an estimate (25 bp per trade).")
    return verdict


# 4. market-making data --------------------------------------------------------------------------------------------
LIST_MM = f'''
import json, os
root = "{MM_REMOTE}/{PRODUCT}"
out = {{}}
for d in sorted(os.listdir(root)) if os.path.isdir(root) else []:
    for f in sorted(os.listdir(os.path.join(root, d))):
        if f.endswith(".jsonl.gz"):
            out[d + "/" + f] = os.path.getsize(os.path.join(root, d, f))
print(json.dumps(out))
'''


def mm(pull=True, backtest=True):
    section("MARKET-MAKING DATA (Kraken BTC order book, recorded on Fly)")
    try:
        code, out = remote_python(LIST_MM)
        remote = json.loads(out.splitlines()[-1])
    except Exception as e:
        print(f"  could not list remote files: {e}")
        remote = {}
    now = dt.datetime.now(dt.timezone.utc)
    current = now.strftime("%Y-%m-%d") + "/" + now.strftime("%H") + ".jsonl.gz"
    complete = {k: v for k, v in remote.items() if k != current}
    local_dir = MM_LOCAL / "mm" / PRODUCT
    pulled = 0
    if pull:
        for rel in sorted(complete):
            dst = local_dir / rel
            if dst.exists() and dst.stat().st_size == complete[rel]:
                continue
            dst.parent.mkdir(parents=True, exist_ok=True)
            tmp = dst.with_suffix(".part")
            tmp.unlink(missing_ok=True)
            r = subprocess.run(["fly", "ssh", "sftp", "get", "-a", APP, f"{MM_REMOTE}/{PRODUCT}/{rel}", str(tmp)],
                               capture_output=True, text=True, timeout=300)
            if r.returncode == 0 and tmp.exists():
                tmp.rename(dst)
                pulled += 1
            else:
                tmp.unlink(missing_ok=True)
                print(f"  pull failed for {rel}: {(r.stderr or r.stdout).strip()[:200]}")
    local = sorted(p.relative_to(local_dir).as_posix() for p in local_dir.glob("*/*.jsonl.gz")) if local_dir.exists() else []
    hours = len(local)
    full_days = len(full_mm_days(local_dir)) if local_dir.exists() else 0
    size = sum((local_dir / p).stat().st_size for p in local) / 1e6
    print(f"  on Fly: {len(remote)} hour files ({sum(remote.values()) / 1e6:.1f} MB), {len(complete)} complete")
    print(f"  here:   {hours} hours ({size:.1f} MB) in {MM_LOCAL.relative_to(ROOT)}; {full_days} full day(s); pulled {pulled} new")
    if full_days < MM_MIN_DAYS:
        print(f"  backtest waits for {MM_MIN_DAYS} full days of data (have {full_days}). About {max(0, 24 * MM_MIN_DAYS - hours)} more hours.")
        return
    mm_backtest_report(local_dir, run=backtest)


MM_MIN_DAYS = 2
KRAKEN_MAKER = ("retail_0.25%", 0.0025)  # Kraken Pro's entry-tier maker fee (under $10k 30-day volume)


def full_mm_days(local_dir):
    """UTC day directories holding all 24 hour files, oldest first."""
    days = sorted(p.name for p in local_dir.glob("*") if p.is_dir())
    return [d for d in days if len(list((local_dir / d).glob("*.jsonl.gz"))) == 24]


def mm_cache_path(local_dir, days):
    """Result cache keyed by the set of full days plus their file sizes (a re-pulled, larger hour invalidates it)."""
    import hashlib
    key = hashlib.sha1(json.dumps([(d, sorted((p.name, p.stat().st_size) for p in (local_dir / d).glob("*.jsonl.gz")))
                                   for d in days]).encode()).hexdigest()[:10]
    return local_dir.parent.parent / "backtest" / f"{days[0]}_{days[-1]}_{len(days)}d_{key}.json"


def mm_backtest_report(local_dir, run=True):
    """Run (or reuse) python/mm_backtest.py --scenarios over the full days only and print a short summary."""
    days = full_mm_days(local_dir)
    if len(days) < MM_MIN_DAYS:
        print(f"  backtest waits for {MM_MIN_DAYS} full days of data (have {len(days)}).")
        return
    cache = mm_cache_path(local_dir, days)
    cached = cache.exists()
    if not cached and not run:
        print("  backtest skipped (--skip-backtest); no cached result for these days yet")
        return
    if not cached:
        print(f"  running the backtest over {len(days)} full days (5 strategies, one pass each; about a minute)...", flush=True)
        cache.parent.mkdir(parents=True, exist_ok=True)
        tmp = cache.with_suffix(".part")
        r = subprocess.run([sys.executable, str(ROOT / "python/mm_backtest.py"), "--data", str(local_dir.parent.parent), "--product", PRODUCT,
                            "--scenarios", "--days", ",".join(days), "--out", str(tmp)], capture_output=True, text=True, timeout=3600)
        if r.returncode != 0 or not tmp.exists():
            tmp.unlink(missing_ok=True)
            print(f"  backtest failed: {(r.stderr or r.stdout).strip()[-400:]}")
            return
        tmp.rename(cache)
    for line in mm_summary(json.loads(cache.read_text()), cached):
        print(line)


def mm_summary(rep, cached=False):
    meta = rep.get("meta", {})
    fee_name, fee = KRAKEN_MAKER
    rows = [r for r in rep.get("runs", []) if r.get("fee_scenario") == fee_name]
    days = meta.get("days") or []
    hrs = (meta.get("to_ms", 0) - meta.get("from_ms", 0)) / 3.6e6
    how = "cached" if cached else f"ran in {meta.get('runtime_s', 0):.0f}s"
    out = [f"  backtest over {len(days)} full day{'' if len(days) == 1 else 's'} ({', '.join(days)} UTC; {hrs:.0f} h, {meta.get('books', 0):,} book snapshots,"
           f" {meta.get('trades', 0):,} trades) · {how}",
           f"  {'strategy':<24}{'fills':>7}{'before fees':>13}{f'after {fee * 100:.2f}% fee':>17}{'markout 10s':>13}{'break-even fee':>16}"]
    for r in rows:
        p = r.get("params") or {}
        name = f"Naive ±{p.get('h', 0) * 1e4:g} bp" if r["strategy"] == "naive" else "Avellaneda–Stoikov" if r["strategy"] == "as" else r["strategy"]
        mk = (r.get("markout_bp") or {}).get("10s")
        be = r.get("break_even_fee")
        out.append(f"  {name:<24}{r.get('fills', 0):>7,}{money(r.get('gross_pnl', 0)):>13}{money(r.get('net_pnl', 0)):>17}"
                   f"{(f'{mk:+.2f} bp' if mk is not None else '—'):>13}{(f'{be * 100:+.4f}%' if be is not None else '—'):>16}")
    if rows:
        best = max(rows, key=lambda r: r.get("gross_pnl", 0))
        winners = [r for r in rows if r.get("net_pnl", 0) > 0]
        out.append(f"  {len(winners)}/{len(rows)} strategies make money after Kraken's {fee * 100:.2f}% maker fee; best before fees:"
                   f" {money(best.get('gross_pnl', 0))}. A strategy only pays if its break-even fee is above the fee it pays.")
    out.append("  (markout 10s = how the mid moved in our favour in the 10 s after each fill, per $ traded; negative = picked off.)")
    out.append("  Honest read: this is a simulation of 0.01 BTC quotes on real recorded Kraken book data (our own queue model, 200 ms"
               " latency, no market impact). It is expected to lose at retail fees; it says nothing about live trading.")
    return out


def money(x):
    return f"{'-' if x < 0 else ''}${abs(x):,.2f}"


# 5. promotion judge -----------------------------------------------------------------------------------------------
def promotion(base):
    section("PROMOTION JUDGE (should a challenger replace the live bot?)")
    r = subprocess.run([sys.executable, str(ROOT / "python/promotion.py"), "report", "--json", "--url", base],
                       capture_output=True, text=True, timeout=300)
    try:
        res = json.loads(r.stdout)
    except Exception:
        print(f"  could not run: {(r.stderr or r.stdout).strip()[-300:]}")
        return
    for line in promotion_lines(res):
        print(line)


def promotion_lines(res):
    """Concise lines from `promotion.py report --json`: per kind, how many challengers were judged together (Holm),
    then per challenger its verdict, raw vs beta-adjusted gap to live, failing checks and the power note."""
    need = {"stocks": 20, "crypto": 30}
    out = []
    for k in res:
        kind = k["kind"]
        if "error" in k:
            out.append(f"  {kind}: {k['error']}")
            continue
        n, m = k.get("complete_sessions", 0), k.get("min_sessions", need[kind])
        unit = "stock sessions" if kind == "stocks" else "crypto days"
        decided = [v for v in k.get("verdicts", []) if v.get("verdict") and v.get("role") != "live"]
        if n < m:
            out.append(f"  {kind}: not enough data yet ({n}/{m} {unit})")
        elif not decided:
            out.append(f"  {kind}: {n} {unit}, no challenger books yet, keeping the live bot")
        else:
            out.append(f"  {kind}: {k.get('judged', len(decided))} challenger(s) judged together (Holm-corrected, family α {k.get('alpha', 0.10):.2f})")
        for v in decided:
            if n < m:
                continue
            g = v.get("vs_live", {})
            failed = [c["check"] for c in v.get("checks", []) if c.get("ok") is False] or v.get("reasons", [])
            gap = (f"vs live raw {g['mean_bp']:+.1f}, beta-adj {g['adj']['mean_bp']:+.1f} bp/day" if g.get("adj")
                   else f"vs live raw {g['mean_bp']:+.1f} bp/day" if g.get("sessions") else "")
            out.append(f"  {kind}: {v['book']} → {v['verdict']}" + (f" [{gap}]" if gap else "")
                       + (f" (failed: {', '.join(failed)})" if failed else ""))
            if v.get("power_note") and v["verdict"] != "PROMOTE":
                out.append(f"      {v['power_note']}")
    if any(v.get("checks") for k in res for v in k.get("verdicts", [])):
        out.append("  (one reason per check: .venv/bin/python python/promotion.py report)")
    out.append("  (Read-only: a PROMOTE verdict only suggests a swap. Nothing changes without your OK.)")
    return out


def main():
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument("--url", default="http://127.0.0.1:8080")
    p.add_argument("--no-pull", action="store_true", help="don't download new market-making files")
    p.add_argument("--skip-backtest", action="store_true",
                   help="don't start a new market-making backtest run; a cached result for the same days is still shown")
    a = p.parse_args()
    print(f"TRADING LAB CHECKUP · {dt.datetime.now(ET):%Y-%m-%d %H:%M} ET")
    for step in (lambda: stocks(a.url), lambda: costs(a.url), lambda: crypto(a.url), fees,
                 lambda: mm(pull=not a.no_pull, backtest=not a.skip_backtest), lambda: promotion(a.url)):
        try:
            step()
        except Exception as e:
            print(f"  failed: {type(e).__name__}: {e}")


if __name__ == "__main__":
    main()
