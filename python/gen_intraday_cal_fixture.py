"""Regenerates tests/fixtures/intraday_cal_cases.json.gz: Rust/Python parity cases for a model with the calendar
features (src/intraday.rs test `calendar_model_matches_python`). Reuses the real bars in intraday_cases.json.gz and
the fixture model, extended with made-up calendar weights so every calendar column moves the score.

Usage: .venv/bin/python python/gen_intraday_cal_fixture.py
"""
import datetime as dt, gzip, json, pathlib, sys

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import intraday as I

FIX = I.ROOT / "tests/fixtures"


def main():
    days = json.load(gzip.open(FIX / "intraday_cases.json.gz"))
    model = json.loads((FIX / "intraday_model.json").read_text())
    model.update(features=I.FEATURES + I.CALENDAR, mean=model["mean"] + [0.2, 0.2, 0.15, 0.15], std=model["std"] + [0.4, 0.4, 0.36, 0.36],
                 coef=model["coef"] + [3e-4, -2e-4, 5e-4, -4e-4], version=model["version"] + "-cal")
    out = []
    for day in days:
        # The original cases plus later times, so the last-hour flag is exercised wherever the bars reach it.
        last = max(I.parse_t(b["t"]) for v in day["bars"].values() for b in v) + dt.timedelta(minutes=5)
        nows = [I.parse_t(c["now"]) for c in day["cases"]]
        first = min(nows)
        nows += [t for t in (first.replace(hour=h, minute=mm) for h, mm in ((17, 2), (19, 5), (19, 33), (19, 50))) if t <= last]
        cases = [{"now": t.isoformat(), "expected": I.infer(model, {"now": t.isoformat(), "bars": day["bars"]})} for t in sorted(set(nows))]
        out.append({"bars": day["bars"], "cases": cases})
    with gzip.open(FIX / "intraday_cal_cases.json.gz", "wt") as f:
        json.dump({"model": model, "days": out}, f)
    n = sum(len(c["expected"]["signals"]) for d in out for c in d["cases"])
    late = sum(1 for d in out for c in d["cases"] for v in c["expected"]["signals"].values() if v["features"]["tod_close"] == 1.0)
    print(f"wrote {FIX / 'intraday_cal_cases.json.gz'}: {sum(len(d['cases']) for d in out)} cases, {n} symbol-scores, {late} in the last hour")


if __name__ == "__main__":
    main()
