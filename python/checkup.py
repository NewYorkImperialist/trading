"""Checkup: one plain-English report for everything that is waiting on time or data. Read-only.

    .venv/bin/python python/checkup.py [--url http://127.0.0.1:8080] [--no-pull] [--skip-backtest]

Needs the dashboard tunnel (`fly proxy 8080:8080 -a paper-lab-jl`; scripts/checkup.sh opens one if none is up) and
the `fly` CLI for the fee check and the market-making data pull. It never places orders, never swaps models and never
prints API keys: the fee check runs inside the Fly machine, reads the keys from its environment there, and prints
only counts.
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
def stocks(base):
    section("STOCKS: bot vs random vs SPY, per session")
    pts = get(base, "/api/equity?days=365").get("points", [])
    cap = get(base, "/api/status").get("capital") or 100000.0
    by = {}
    for p in pts:
        t = dt.datetime.fromisoformat(p["t"].replace("Z", "+00:00")).astimezone(ET)
        by.setdefault(t.date().isoformat(), {}).setdefault(p["s"], []).append((t, float(p["e"])))
    if not by:
        print("no sessions yet")
        return
    books = [b for b in ("ml", "random", "benchmark") if any(b in d for d in by.values())]
    print("  session     " + "".join(f"{STOCK_NAMES.get(b, b):>14}" for b in books) + "   bot−random")
    prev, wins, gaps = {}, 0, []
    for day in sorted(by):
        row, ret = f"  {day}  ", {}
        for b in books:
            s = sorted(by[day].get(b, []))
            if not s:
                row += f"{'—':>14}"
                continue
            start = prev.get(b, cap)
            ret[b] = s[-1][1] / start - 1
            prev[b] = s[-1][1]
            row += f"{ret[b] * 100:>13.2f}%"
        if "ml" in ret and "random" in ret:
            gap = (ret["ml"] - ret["random"]) * 1e4
            wins += gap > 0
            gaps.append(gap)
            row += f"   {gap:+7.1f} bp"
        print(row)
    if gaps:
        import numpy as np
        g = np.array(gaps)
        line = f"  overall: bot beat random on {wins}/{len(g)} session(s); average gap {g.mean():+.1f} bp/day"
        if len(g) > 1:
            boots = g[np.random.default_rng(0).integers(0, len(g), (5000, len(g)))].mean(1)
            lo, hi = np.percentile(boots, [2.5, 97.5])
            line += f" (95% range {lo:+.1f}..{hi:+.1f}); chance it's really no better: {(boots <= 0).mean():.0%}"
        print(line)
        if len(g) < 20:
            print(f"  (only {len(g)} session(s): far too few to call. Around 20 are needed.)")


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
    full_days = sum(1 for d in {p.split("/")[0] for p in local} if sum(1 for p in local if p.startswith(d + "/")) == 24)
    size = sum((local_dir / p).stat().st_size for p in local) / 1e6
    print(f"  on Fly: {len(remote)} hour files ({sum(remote.values()) / 1e6:.1f} MB), {len(complete)} complete")
    print(f"  here:   {hours} hours ({size:.1f} MB) in {MM_LOCAL.relative_to(ROOT)}; {full_days} full day(s); pulled {pulled} new")
    if full_days < 2:
        print(f"  backtest waits for 2 full days of data (have {full_days}). About {max(0, 48 - hours)} more hours.")
        return
    if not backtest:
        print("  backtest skipped (--skip-backtest)")
        return
    out = MM_LOCAL / "report.json"
    r = subprocess.run([sys.executable, str(ROOT / "python/mm_backtest.py"), "--data", str(MM_LOCAL), "--product", PRODUCT,
                        "--scenarios", "--out", str(out)], capture_output=True, text=True, timeout=3600)
    if r.returncode != 0:
        print(f"  backtest failed: {(r.stderr or r.stdout).strip()[-400:]}")
        return
    print("  backtest (naive quoting at several widths vs Avellaneda–Stoikov, each at several fee levels):")
    for line in r.stdout.strip().splitlines()[-25:]:
        print("    " + line)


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
    need = {"stocks": 20, "crypto": 30}
    for k in res:
        n, kind = k.get("complete_sessions", 0), k["kind"]
        unit = "stock sessions" if kind == "stocks" else "crypto days"
        decided = [v for v in k.get("verdicts", []) if v.get("verdict") and v.get("role") != "live"]
        if n < need[kind]:
            print(f"  {kind}: not enough data yet ({n}/{need[kind]} {unit})")
        elif not decided:
            print(f"  {kind}: {n} {unit}, no challenger books yet, keeping the live bot")
        for v in decided:
            if n >= need[kind]:
                print(f"  {kind}: {v['book']} → {v['verdict']}" + (f" ({'; '.join(v.get('reasons', []))})" if v.get("reasons") else ""))
    print("  (Read-only: a PROMOTE verdict only suggests a swap. Nothing changes without your OK.)")


def main():
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument("--url", default="http://127.0.0.1:8080")
    p.add_argument("--no-pull", action="store_true", help="don't download new market-making files")
    p.add_argument("--skip-backtest", action="store_true")
    a = p.parse_args()
    print(f"TRADING LAB CHECKUP · {dt.datetime.now(ET):%Y-%m-%d %H:%M} ET")
    for step in (lambda: stocks(a.url), lambda: crypto(a.url), fees,
                 lambda: mm(pull=not a.no_pull, backtest=not a.skip_backtest), lambda: promotion(a.url)):
        try:
            step()
        except Exception as e:
            print(f"  failed: {type(e).__name__}: {e}")


if __name__ == "__main__":
    main()
