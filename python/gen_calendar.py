"""Generate the XNYS session table the Rust service reads instead of spawning Python every minute.

  python python/gen_calendar.py                 # writes python/calendar_xnys.json (sessions 2019-12..2035-12)
  python python/gen_calendar.py --fixture       # also writes tests/fixtures/calendar_cases.json.gz: sampled
                                                # timestamps with lab.py's own calendar answers, for the Rust test

Rerun once a year (or when the exchange publishes new holidays) and redeploy.
"""
import argparse, datetime as dt, gzip, json, pathlib, random, sys

ROOT = pathlib.Path(__file__).resolve().parents[1]


def sessions():
    import exchange_calendars as xc
    cal = xc.get_calendar("XNYS", start="2000-01-01", end="2035-12-31")
    out = []
    for s in cal.sessions_in_range("2019-12-01", "2035-12-31"):
        out.append([str(s.date()), int(cal.session_open(s).timestamp()), int(cal.session_close(s).timestamp())])
    return out


def cases(table, n_random=4200, seed=7):
    """Timestamps that exercise weekends, holidays, early closes, DST changes and slot boundaries."""
    rnd = random.Random(seed)
    lo = dt.datetime(2020, 1, 2, tzinfo=dt.timezone.utc).timestamp()
    hi = dt.datetime(2035, 12, 15, tzinfo=dt.timezone.utc).timestamp()
    ts = [rnd.uniform(lo, hi) for _ in range(n_random)]
    for date, op, cl in table:
        y = int(date[:4])
        if not 2020 <= y <= 2035 or cl >= dt.datetime(2035, 12, 15, tzinfo=dt.timezone.utc).timestamp():
            continue
        early = (cl - op) < 6.5 * 3600 - 1
        boundary = rnd.random() < 0.04
        if early or boundary:
            for off in (-1, 0, 1, 1799, 1800, 1801):
                ts.append(op + off)
            for off in (-1800, -1, 0, 1, 3600 * 4):
                ts.append(cl + off)
    # DST changes (2nd Sunday of March, 1st Sunday of November): around midnight and the weekend/Monday open.
    for y in range(2020, 2036):
        for month, nth in ((3, 2), (11, 1)):
            d = dt.date(y, month, 1)
            sundays = [d + dt.timedelta(days=i) for i in range(31) if (d + dt.timedelta(days=i)).month == month and (d + dt.timedelta(days=i)).weekday() == 6]
            sun = sundays[nth - 1]
            for days in (-1, 0, 1):
                for hour in (0, 4, 6, 7, 12, 13, 14, 15, 20, 21, 23):
                    ts.append(dt.datetime(sun.year, sun.month, sun.day, hour, 17, tzinfo=dt.timezone.utc).timestamp() + days * 86400)
    return sorted(set(int(t) for t in ts))


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--fixture", action="store_true")
    a = p.parse_args()
    table = sessions()
    path = ROOT / "python/calendar_xnys.json"
    path.write_text(json.dumps({"exchange": "XNYS", "generated": dt.date.today().isoformat(), "sessions": table}, separators=(",", ":")))
    print(f"wrote {path} ({len(table)} sessions, {path.stat().st_size} bytes)")
    if a.fixture:
        sys.path.insert(0, str(ROOT / "python"))
        import lab
        rows = []
        for t in cases(table):
            now = dt.datetime.fromtimestamp(t, dt.timezone.utc).isoformat()
            rows.append([now, lab.protocol({"protocol": 1, "action": "calendar", "now": now})])
        out = ROOT / "tests/fixtures/calendar_cases.json.gz"
        out.parent.mkdir(parents=True, exist_ok=True)
        out.write_bytes(gzip.compress(json.dumps(rows, separators=(",", ":")).encode(), 9))
        print(f"wrote {out} ({len(rows)} cases, {out.stat().st_size} bytes)")


if __name__ == "__main__":
    main()
