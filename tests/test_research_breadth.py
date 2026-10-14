import pathlib, sys, unittest
import numpy as np

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[1] / "python"))
import intraday as I
import research_breadth as B


class UniverseRuleTests(unittest.TestCase):
    base = ["SPY", "QQQ", "AAPL"]
    pool = ["MU", "AAPL", "BAC", "ARM", "KO", "C", "MU"]          # AAPL is in base, MU listed twice, ARM is new
    dv = {"MU": (5e8, 100), "AAPL": (9e9, 100), "BAC": (7e8, 100), "ARM": (9e8, 40), "KO": (7e8, 100), "C": (1e8, 96)}
    cover = {"MU": 1.0, "AAPL": 1.0, "BAC": 1.0, "ARM": 0.4, "KO": 0.99, "C": 0.97}

    def test_base_first_then_dollar_volume_ties_by_symbol(self):
        u = B.universe(self.base, self.pool, self.dv, 100, self.cover, 10)
        # ARM fails coverage; BAC and KO tie on dollar volume -> alphabetical
        self.assertEqual(u, ["SPY", "QQQ", "AAPL", "BAC", "KO", "MU", "C"])

    def test_deterministic_under_input_order_and_nested(self):
        rev_dv = dict(reversed(list(self.dv.items())))
        rev_cover = dict(reversed(list(self.cover.items())))
        full = B.universe(self.base, self.pool, self.dv, 100, self.cover, 10)
        self.assertEqual(full, B.universe(self.base, self.pool[::-1], rev_dv, 100, rev_cover, 10))
        for k in range(1, len(full) + 1):
            self.assertEqual(B.universe(self.base, self.pool, self.dv, 100, self.cover, k), full[:k])

    def test_coverage_threshold(self):
        cover = dict(self.cover, C=0.94)
        self.assertNotIn("C", B.universe(self.base, self.pool, self.dv, 100, cover, 10))
        self.assertNotIn("C", B.universe(self.base, self.pool, self.dv, 102, self.cover, 10))  # 96 < 0.95 x 102

    def test_pool_has_no_live_names_duplicates_or_leveraged_etfs(self):
        self.assertEqual(len(B.POOL), len(set(B.POOL)))
        self.assertFalse(set(B.POOL) & set(I.UNIVERSE))
        for lev in ("TQQQ", "SQQQ", "SOXL", "SOXS", "UPRO", "SPXU", "TNA", "UVXY", "VXX", "NVDL", "TSLL", "GOOG"):
            self.assertNotIn(lev, B.POOL)

    def test_dollar_volume_median_over_given_sessions(self):
        t = np.array([0, 300, 1000, 1300, 2000.0])
        bars = {"X": {"t": t, "c": np.array([10, 10, 20, 20, 99.0]), "v": np.array([1, 2, 1, 1, 5.0])}}
        dv = B.dollar_volume(bars, [(0, 600), (1000, 1600), (5000, 5600)])   # third session has no bars
        self.assertEqual(dv["X"], (float(np.median([30.0, 40.0])), 2))


class IntradaySimTests(unittest.TestCase):
    def test_matches_intraday_simulate(self):
        """sim_intraday's model book reproduces intraday.simulate on a random tape with missing bars."""
        rng = np.random.default_rng(3)
        nd, N, close = 3, 4, 390
        O = 100 * np.exp(np.cumsum(rng.normal(0, 0.002, (nd, B.NB, N)), axis=1))
        C = O * np.exp(rng.normal(0, 0.001, O.shape))
        miss = rng.random(O.shape) < 0.08
        O[miss] = np.nan; C[miss] = np.nan
        F = rng.normal(0, 1, (nd, B.NB, N, 10))
        model = {"mean": [0.0] * 10, "std": [1.0] * 10, "coef": [0.0, 1.0] + [0.3] * 9}
        S = {}
        for d in range(nd):
            syms = {}
            for j in range(N):
                g = np.flatnonzero(np.isfinite(O[d, :, j]))
                m = g * 5
                syms[f"S{j}"] = {"m": m, "o": O[d, g, j], "c": C[d, g, j], "F": F[d, g, j], "at": {int(x): i for i, x in enumerate(m)}}
            S[d] = {"close": close, "syms": syms}
        thr = 0.5
        daily, trades, _ = I.simulate(list(range(nd)), S, model, thr)
        SC = np.where(np.isfinite(O), I.score(model, F.reshape(-1, 10)).reshape(O.shape), np.nan)
        tape = B.intraday_tape(list(range(nd)), np.full(nd, close), SC, O, C)
        d2, t2 = B.sim_intraday(*tape, thr, n_random=3, seed=0)
        np.testing.assert_allclose(d2[0], daily, rtol=1e-9, atol=1e-12)
        self.assertEqual(t2[0], len(trades))
        self.assertGreater(len(trades), 10)


if __name__ == "__main__":
    unittest.main()
