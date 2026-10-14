# python/checkup.py on synthetic dashboard API payloads (no network): per-session returns, the sign-flip luck test
# and scoring books against their own books_meta baseline (patient → patient_random, swing → swing_random), including
# flat days and a position carried overnight.
import contextlib, importlib.util, io, pathlib, sys, unittest
from unittest import mock
ROOT = pathlib.Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location("checkup", ROOT / "python/checkup.py"); C = importlib.util.module_from_spec(spec); spec.loader.exec_module(C)

CAP = 100000.0
# Session closes (ET 15:59 = 19:59Z in October) per book; one earlier point too, so "last of the day" matters.
CLOSES = {
    "ml":             [100500, 100200, 101000],
    "random":         [100100, 100300, 100400],
    "benchmark":      [100050, 100100, 100150],
    "patient":        [100000, 100000, 100800],   # flat the first two sessions
    "patient_random": [99900, 100100, 100300],
}
DAYS = ["2026-10-07", "2026-10-08", "2026-10-09"]


def points(closes=CLOSES):
    out = []
    for s, es in closes.items():
        for d, e in zip(DAYS, es):
            out.append({"s": s, "t": f"{d}T14:00:00Z", "e": CAP * 3})          # mid-session point, not the close
            out.append({"s": s, "t": f"{d}T19:59:00Z", "e": e})
    return out


def status(note=None, baseline="patient_random"):
    meta = [{"key": "random", "name": "Random picks"}, {"key": "patient", "name": "Patient", "baseline": baseline},
            {"key": "patient_random", "name": "Patient random"}, {"key": "benchmark", "name": "Hold SPY"}]
    books = {"patient": {"equity": 100800.0, **({"note": note} if note else {})},
             "patient_random": {"equity": 100300.0, **({"note": note} if note else {})}}
    return {"capital": CAP, "books_meta": meta, "portfolios": books}


def fake_get(note=None):
    return lambda base, path: {"points": points()} if path.startswith("/api/equity") else status(note)


class CheckupTests(unittest.TestCase):
    def test_session_returns_chain_from_previous_close(self):
        r = C.session_returns(points(), CAP)
        self.assertAlmostEqual(r["patient"]["2026-10-07"], 0.0)
        self.assertAlmostEqual(r["patient"]["2026-10-09"], 100800 / 100000 - 1)
        self.assertAlmostEqual(r["ml"]["2026-10-08"], 100200 / 100500 - 1)

    def test_sign_flip_exact_and_sampled(self):
        self.assertIsNone(C.sign_flip_p([]))
        self.assertEqual(C.sign_flip_p([1.0]), 1.0)
        self.assertAlmostEqual(C.sign_flip_p([1.0, 1.0, 1.0]), 2 / 8)       # only +++ and −−− reach |sum| = 3
        self.assertAlmostEqual(C.sign_flip_p([1.0, -1.0]), 1.0)
        p = C.sign_flip_p([1.0] * 20)
        self.assertLess(p, .01)
        self.assertEqual(p, C.sign_flip_p([1.0] * 20))                     # seeded: same input, same p

    def test_patient_scored_against_its_own_baseline(self):
        lines = C.baseline_report(status(), C.session_returns(points(), CAP))
        text = "\n".join(lines)
        self.assertIn("Patient vs Patient random (its same-policy random)", text)
        rows = [l for l in lines if l.startswith("  2026-")]
        self.assertEqual(len(rows), 3)
        self.assertIn("+10.0 bp", rows[0])                                 # 0% vs −0.10%
        self.assertTrue(rows[0].endswith("flat") and rows[1].endswith("flat"))
        self.assertFalse(rows[2].endswith("flat"))
        self.assertIn("beat Patient random on 2/3 session(s)", text)
        self.assertIn("luck test (sign-flip) p = 0.750", text)              # +10, −20, +50 bp: 6 of 8 flips as far
        self.assertIn("sat flat (equity unchanged) on 2/3", text)
        self.assertNotIn("SITTING FLAT", text)
        # Only books with a declared baseline get a section: not random, ml or the baselines themselves.
        self.assertEqual(sum(l.startswith("== ") for l in lines), 1)

    def test_note_shows_why_patient_is_flat(self):
        text = "\n".join(C.baseline_report(status(note="challenger_cal model has no threshold_q995"), C.session_returns(points(), CAP)))
        self.assertIn("Patient is SITTING FLAT right now: challenger_cal model has no threshold_q995", text)
        self.assertNotIn("Patient random is sitting flat", text)           # same reason: said once

    def test_generic_baseline_and_no_sessions(self):
        st = status()
        st["books_meta"].append({"key": "newbook", "name": "New book", "baseline": "random"})
        st["portfolios"]["newbook"] = {"note": "model missing"}
        text = "\n".join(C.baseline_report(st, C.session_returns(points(), CAP)))
        self.assertIn("New book vs Random picks", text)
        self.assertIn("no sessions yet for New book", text)
        self.assertIn("New book is SITTING FLAT right now: model missing", text)
        self.assertEqual(C.baseline_report({"books_meta": []}, {}), [])

    def test_swing_overnight_carry_counts_the_gap(self):
        # Swing holds overnight: day 1 closes at 100500; day 2 opens at 101500 (the gap) and closes there. The session
        # return chains from the previous close, so day 2 is +99.5 bp (within-day last/first would be 0).
        pts = [{"s": "swing", "t": "2026-10-07T13:45:00Z", "e": 100000}, {"s": "swing", "t": "2026-10-07T19:59:00Z", "e": 100500},
               {"s": "swing", "t": "2026-10-08T13:31:00Z", "e": 101500}, {"s": "swing", "t": "2026-10-08T19:59:00Z", "e": 101500}]
        pts += [{"s": "swing_random", "t": f"{d}T19:59:00Z", "e": CAP} for d in DAYS[:2]]
        r = C.session_returns(pts, CAP)
        self.assertAlmostEqual(r["swing"]["2026-10-07"], 100500 / CAP - 1)
        self.assertAlmostEqual(r["swing"]["2026-10-08"], 101500 / 100500 - 1)
        st = {"capital": CAP, "portfolios": {}, "books_meta": [{"key": "swing", "name": "Swing", "baseline": "swing_random"},
                                                               {"key": "swing_random", "name": "Swing random"}]}
        text = "\n".join(C.baseline_report(st, r))
        self.assertIn("Swing vs Swing random (its same-policy random)", text)
        self.assertIn("beat Swing random on 2/2 session(s)", text)

    def test_stocks_prints_both_sections_from_the_api(self):
        buf = io.StringIO()
        with mock.patch.object(C, "get", fake_get()), contextlib.redirect_stdout(buf):
            C.stocks("http://test")
        out = buf.getvalue()
        self.assertIn("bot beat random on 2/3", out)
        self.assertIn("Patient vs Patient random", out)
        self.assertEqual(out.count("luck test (sign-flip)"), 2)


def fill(sym, side, qty, price, expected=None, mid=None, t="2026-10-13T14:00:00Z", strategy="ml", **ex):
    f = {"strategy": strategy, "symbol": sym, "side": side, "qty": qty, "price": price, "time": t}
    if expected is not None:
        f["exec"] = {"expected": expected, "mid": mid, "spread_bp": 2.0 if mid else None, "latency_ms": ex.get("ms", 400),
                     "attempts": ex.get("attempts", 1), "requested": qty, "filled": qty}
    return f


# Two sessions of live fills with cost fields, one older fill without them and one shadow fill (not live).
FILLS = [
    fill("AAPL", "buy", 100, 100.03, 100.00, 100.00, ms=300),                       # paid 3 bp over both
    fill("AAPL", "sell", 100, 100.98, 101.00, 100.99, t="2026-10-13T16:00:00Z"),  # got 1.98 bp under expected
    fill("MSFT", "buy", 50, 400.40, 400.00, None, t="2026-10-14T15:00:00Z", ms=2500, attempts=2),  # +10 bp, no quote
    fill("NVDA", "buy", 10, 180.0, t="2026-10-10T14:00:00Z"),                       # before cost tracking
    fill("SPY", "buy", 5, 600.0, 590.0, 590.0, strategy="random"),                  # shadow book: ignored
]
EXECS = [
    {"requested": 100, "filled": 100, "attempts": 1}, {"requested": 100, "filled": 100, "attempts": 1},
    {"requested": 50, "filled": 50, "attempts": 2}, {"requested": 40, "filled": 25, "attempts": 3},
    {"requested": 30, "filled": 0, "attempts": 3}, {"requested": 20, "filled": 0, "attempts": 1, "unsent": True},
]


def fake_costs(base, path):
    assert path == "/api/costs"
    return {"fills": FILLS, "executions": EXECS}


class CostTests(unittest.TestCase):
    def test_summary_per_session_and_overall(self):
        import trade_costs as T
        s = T.summarize(FILLS, EXECS)
        self.assertEqual((s["fills"], s["skipped"]), (3, 1))
        a = s["sessions"]["2026-10-13"]
        n1, n2 = 100 * 100.03, 100 * 100.98
        sell = -(100.98 / 101 - 1) * 1e4
        self.assertAlmostEqual(a["vs_expected_bp"], (3 * n1 + sell * n2) / (n1 + n2), places=6)
        self.assertAlmostEqual(a["vs_mid_bp"], (3 * n1 - (100.98 / 100.99 - 1) * 1e4 * n2) / (n1 + n2), places=6)
        b = s["sessions"]["2026-10-14"]
        self.assertAlmostEqual(b["vs_expected_bp"], 10.0)
        self.assertIsNone(b["vs_mid_bp"])                                   # no quote that time
        self.assertEqual(s["with_quote"], 2)
        # Sent orders only (the unsent one is not a trading cost): 3 full, 1 partial, 1 never filled, 3 re-priced.
        self.assertEqual((s["orders"], s["full"], s["partial"], s["unfilled"], s["repriced"]), (5, 3, 1, 1, 3))
        self.assertEqual(s["median_latency_ms"], 400)

    def test_measured_cost_hook_waits_for_enough_fills(self):
        import trade_costs as T
        self.assertIsNone(T.measured_cost_per_side(FILLS))
        many = [fill("AAPL", "buy", 10, 100.04, 100.00, 100.0) for _ in range(T.MIN_FILLS)]
        self.assertAlmostEqual(T.measured_cost_per_side(many), 0.0004)
        self.assertIsNone(T.measured_cost_per_side(many[:-1]))
        self.assertIsNone(T.measured_cost_per_side([]))

    def test_checkup_section(self):
        buf = io.StringIO()
        with mock.patch.object(C, "get", fake_costs), contextlib.redirect_stdout(buf):
            C.costs("http://test")
        out = buf.getvalue()
        self.assertIn("== STOCKS: what trading really costs", out)
        self.assertIn("  2026-10-13       2", out)
        self.assertRegex(out, r"  2026-10-14 +1 +\+10.0 bp +—\n")
        self.assertIn("overall: 3 fill(s)", out)
        self.assertIn("skipped 1 older fill(s)", out)
        self.assertIn("5 sent; 3 filled in full, 1 only partly (20%), 1 not filled at all (20%); 3 needed a re-price (60%)", out)
        self.assertIn("research assumes 5.0 bp per side", out)
        self.assertIn("only 3 fill(s)", out)

    def test_checkup_section_without_cost_data(self):
        old = [fill("NVDA", "buy", 10, 180.0)]
        buf = io.StringIO()
        with mock.patch.object(C, "get", lambda b, p: {"fills": old, "executions": []}), contextlib.redirect_stdout(buf):
            C.costs("http://test")
        self.assertIn("no fills with cost data yet; skipped 1 older fill(s)", buf.getvalue())


if __name__ == "__main__":
    if sys.argv[1:] == ["--demo"]:
        with mock.patch.object(C, "get", fake_get("challenger_cal model has no threshold_q995")):
            C.stocks("http://test")
    elif sys.argv[1:] == ["--costs-demo"]:
        with mock.patch.object(C, "get", fake_costs):
            C.costs("http://test")
    else:
        unittest.main()
