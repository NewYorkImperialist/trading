# python/promotion.py on synthetic daily returns (no network): a pure-beta challenger, a lucky two-day spike, a strong
# genuine edge, Holm across many challengers, trade-count and session minimums, the power note, and checkup.py's
# concise PROMOTION JUDGE lines built from the --json output.
import importlib.util, json, pathlib, sys, unittest
import numpy as np
ROOT = pathlib.Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "python"))


def load(name):
    spec = importlib.util.spec_from_file_location(name, ROOT / f"python/{name}.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


P = load("promotion")
C = load("checkup")
N = 60


def world(seed=0, n=N, spy_mu=0.0005, spy_sd=0.006):
    """SPY stand-in, a live book with beta 0.3 and its random with beta 0.3 (no skill either way)."""
    rng = np.random.default_rng(seed)
    spy = rng.normal(spy_mu, spy_sd, n)
    live = 0.3 * spy + rng.normal(0, 0.0010, n)
    rnd = 0.3 * spy + rng.normal(0, 0.0010, n)
    return rng, {"benchmark": spy, "ml": live, "random": rnd}


def judge(rets, trades=200, status=None):
    st = status if status is not None else P.status_with_trades([b for b in rets if b not in ("ml", "benchmark")], trades)
    res = P.evaluate("stocks", P.points_from_returns(rets), st)
    return res, {v["book"]: v for v in res["verdicts"] if v["role"] == "challenger"}


def check(v, name):
    return next(c for c in v["checks"] if c["check"] == name)


class PromotionTests(unittest.TestCase):
    def test_pure_beta_challenger_does_not_promote(self):
        # Same skill as live (none), but beta 1.0 instead of 0.3 in a rising market: the raw gap looks great.
        rng, rets = world(seed=1, spy_mu=0.0030, spy_sd=0.005)
        rets["levered"] = 1.0 * rets["benchmark"] + rng.normal(0, 0.0010, N)
        res, v = judge(rets)
        g = v["levered"]["vs_live"]
        self.assertGreater(g["mean_bp"], 15)                         # raw: ~ +21 bp/day ahead of live
        self.assertGreater(g["p_gt0"], 0.99)                         # and the raw bootstrap is convinced
        self.assertAlmostEqual(g["adj"]["beta_gap"], 0.7, delta=0.05)
        self.assertLess(abs(g["adj"]["mean_bp"]), 5)                 # matched beta: nothing left
        self.assertNotEqual(v["levered"]["verdict"], "PROMOTE")
        self.assertFalse(check(v["levered"], "beats live")["ok"])

    def test_lucky_two_day_spike_does_not_promote(self):
        rng, rets = world(seed=2)
        x = rets["ml"] - 0.0001 + rng.normal(0, 0.0005, N)           # slightly worse than live every day …
        x[[17, 41]] += 0.04                                          # … except two +400 bp days
        rets["lucky"] = x
        res, v = judge(rets)
        self.assertGreater(v["lucky"]["vs_live"]["adj"]["mean_bp"], 10)   # the average looks like a big edge
        self.assertEqual(v["lucky"]["verdict"], "WAIT")
        lucky = check(v["lucky"], "not a few lucky days")
        self.assertFalse(lucky["ok"])
        self.assertIn("comes from ≤2 days", lucky["why"])

    def test_strong_genuine_edge_promotes(self):
        rng, rets = world(seed=3)
        rets["good"] = rets["ml"] + 0.0015 + rng.normal(0, 0.0015, N)     # +15 bp/day, same beta as live
        res, v = judge(rets)
        self.assertEqual(v["good"]["verdict"], "PROMOTE", v["good"]["reasons"])
        self.assertEqual(v["good"]["reasons"], [])
        self.assertTrue(all(c["ok"] is not False for c in v["good"]["checks"]))
        self.assertIn("already enough", v["good"]["power_note"])
        self.assertEqual(res["judged"], 1)

    def test_holm_flips_the_verdict_with_many_challengers(self):
        rng, rets = world(seed=4, n=40)
        rets["edge"] = rets["ml"] + 0.0006 + np.random.default_rng(11).normal(0, 0.0015, 40)
        alone, v = judge({k: rets[k] for k in ("benchmark", "ml", "random", "edge")})
        p = v["edge"]["p"]
        self.assertTrue(0.01 < p <= 0.10, p)                         # significant alone, not at 0.10 / 10
        self.assertEqual(v["edge"]["verdict"], "PROMOTE", v["edge"]["reasons"])
        for i in range(9):                                           # nine no-skill challengers judged alongside it
            rets[f"null{i}"] = rets["ml"] - 0.0003 + np.random.default_rng(100 + i).normal(0, 0.0015, 40)
        crowd, v = judge(rets)
        self.assertEqual(crowd["judged"], 10)
        e = v["edge"]
        self.assertEqual(e["p"], p)                                  # same evidence …
        self.assertGreater(e["p_holm"], 0.10)                        # … but 10 looks at it: Holm says it could be luck
        self.assertEqual(e["verdict"], "WAIT")
        self.assertEqual([c["check"] for c in e["checks"] if c["ok"] is False], ["multiple testing"])
        self.assertIn("10 challenger(s) judged together", check(e, "multiple testing")["why"])

    def test_minimums_sessions_and_trades(self):
        rng, rets = world(seed=3)
        rets["good"] = rets["ml"] + 0.0015 + rng.normal(0, 0.0015, N)
        _, v = judge(rets, trades=12)
        self.assertEqual(v["good"]["verdict"], "WAIT")
        self.assertIn("need at least 30", check(v["good"], "trades")["why"])
        _, v = judge(rets, status={})                                # no trade counts: no promotion on faith
        self.assertEqual(v["good"]["verdict"], "WAIT")
        self.assertIn("unknown", check(v["good"], "trades")["why"])
        _, v = judge({k: r[:12] for k, r in rets.items()})
        self.assertEqual(v["good"]["verdict"], "WAIT")
        self.assertIn("8 more needed", check(v["good"], "sessions")["why"])

    def test_reject_needs_enough_data_and_nonpositive_adjusted_gap(self):
        rng, rets = world(seed=5)
        rets["bad"] = rets["ml"] - 0.0010 + rng.normal(0, 0.0010, N)
        _, v = judge(rets)
        self.assertEqual(v["bad"]["verdict"], "REJECT")
        self.assertIn("won't help", v["bad"]["power_note"])
        _, v = judge({k: r[:10] for k, r in rets.items()})           # same book, too little data: WAIT, not REJECT
        self.assertEqual(v["bad"]["verdict"], "WAIT")

    def test_power_note_counts_more_sessions(self):
        rng, rets = world(seed=6, n=25)
        rets["small"] = rets["ml"] + 0.0004 + rng.normal(0, 0.0015, 25)
        _, v = judge(rets)
        self.assertNotEqual(v["small"]["verdict"], "PROMOTE")
        self.assertRegex(v["small"]["power_note"], r"^at this effect size you'd need about \d+ more sessions")

    def test_own_baseline_from_books_meta_and_fallback(self):
        rng, rets = world(seed=7)
        rets["swing"] = rets["ml"] + rng.normal(0, 0.001, N)
        rets["swing_random"] = rets["ml"] + rng.normal(0, 0.001, N)
        _, v = judge(rets)
        self.assertEqual(v["swing"]["baseline"], "swing_random")
        self.assertNotIn("swing_random", v)
        st = P.status_with_trades(["swing"])
        st["books_meta"] = [{"key": "swing", "baseline": "random"}]
        _, v = judge(rets, status=st)
        self.assertEqual(v["swing"]["baseline"], "random")

    def test_holm_and_needed_sessions(self):
        self.assertEqual(P.holm([0.01, 0.04, 0.03]), [0.03, 0.06, 0.06])
        self.assertEqual(P.holm([]), [])
        self.assertEqual(P.holm([0.2]), [0.2])
        self.assertIsNone(P.needed_sessions(-1.0, 10.0, 0.1))
        # (z_0.9 + z_0.8)·sd/mean = (1.2816 + 0.8416)·2 → 18.03 → 19
        self.assertEqual(P.needed_sessions(5.0, 10.0, 0.10), 19)
        self.assertAlmostEqual(P.t_sf(2.093, 19), 0.025, places=4)       # t-table: t_0.975,19 = 2.093
        self.assertAlmostEqual(P.t_sf(-1.0, 5) + P.t_sf(1.0, 5), 1.0, places=6)

    def test_selftest_passes(self):
        import contextlib, io
        with contextlib.redirect_stdout(io.StringIO()):
            self.assertTrue(P.selftest())

    def test_checkup_lines_from_json(self):
        rng, rets = world(seed=3)
        rets["good"] = rets["ml"] + 0.0015 + rng.normal(0, 0.0015, N)
        rets["levered"] = 1.0 * rets["benchmark"] + rng.normal(0, 0.0010, N)
        res, _ = judge(rets)
        res = json.loads(json.dumps([res, {"kind": "crypto", "complete_sessions": 4, "min_sessions": 30, "verdicts": []}], default=float))
        text = "\n".join(C.promotion_lines(res))
        self.assertIn("stocks: 2 challenger(s) judged together (Holm-corrected, family α 0.10)", text)
        self.assertRegex(text, r"stocks: good → PROMOTE \[vs live raw \+\d+\.\d, beta-adj \+\d+\.\d bp/day\]")
        self.assertIn("stocks: levered → ", text)
        self.assertIn("crypto: not enough data yet (4/30 crypto days)", text)
        self.assertIn("Nothing changes without your OK.", text)


if __name__ == "__main__":
    unittest.main()
