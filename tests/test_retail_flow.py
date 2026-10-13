"""Synthetic-data tests for the retail-flow classifiers, markout math and toxicity features (no network, no caches)."""
import importlib.util, pathlib, sys, unittest
import numpy as np

ROOT = pathlib.Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "python"))
import retail_flow as F
import retail_toxicity as T


class SubpennyTests(unittest.TestCase):
    def test_fraction_of_a_cent(self):
        np.testing.assert_allclose(F.subpenny([100.0012, 100.0088, 100.005, 100.01, 778.6696, 0.29, 12.3456]),
                                   [0.12, 0.88, 0.5, 0.0, 0.96, 0.0, 0.56], atol=1e-6)

    def test_float_noise_is_round_penny(self):
        # 0.1 + 0.2 style float error must not look like a sub-penny print
        self.assertEqual(float(F.subpenny(0.1 + 0.2)), 0.0)
        self.assertEqual(float(F.subpenny(1186.69 + 1e-10)), 0.0)

    def test_bjzz_bands(self):
        # (0, 0.4) sell, (0.6, 1) buy, round penny and [0.4, 0.6] unclassified (boundaries excluded)
        p = [50.0001, 50.0039, 50.004, 50.005, 50.006, 50.0061, 50.0099, 50.00, 50.01]
        self.assertEqual(F.bjzz_sign(p).tolist(), [-1, -1, 0, 0, 0, 1, 1, 0, 0])

    def test_scalar_matches_vector(self):
        rng = np.random.default_rng(1)
        p = np.round(rng.uniform(1, 2000, 2000), 4)
        self.assertTrue(np.allclose([F._z(x) for x in p], F.subpenny(p), atol=1e-9))

    def test_candidate_filter(self):
        self.assertTrue(F.is_candidate("D", [" ", "I"], 10.0012))
        self.assertFalse(F.is_candidate("N", [" "], 10.0012))  # lit exchange
        self.assertFalse(F.is_candidate("D", [" "], 10.01))  # round penny
        self.assertFalse(F.is_candidate("D", [" ", "4", "I"], 10.0012))  # derivatively priced
        self.assertFalse(F.is_candidate("D", [" ", "T"], 10.0012))  # extended hours


class MidpointSignTests(unittest.TestCase):
    def test_bhjos_bands(self):
        bid, ask = 100.00, 100.10  # 10-cent spread: 40%/60% at 100.04 / 100.06
        p = [100.0012, 100.0399, 100.045, 100.0555, 100.0601, 100.0988, 100.1012, 99.9988]
        self.assertEqual(F.mid_sign(p, [bid] * 8, [ask] * 8).tolist(), [-1, -1, 0, 0, 1, 1, 1, -1])

    def test_disagrees_with_bjzz_on_wide_spread(self):
        # 0.0012 fraction says "sell" to BJZZ, but at 100.0812 inside a 100.00/100.10 market it is above the mid: buy
        self.assertEqual(int(F.bjzz_sign(100.0812)), -1)
        self.assertEqual(int(F.mid_sign(100.0812, 100.0, 100.1)), 1)
        self.assertEqual(int(F.bjzz_sign(100.0288)), 1)  # 0.88 of a cent: BJZZ buy, but below the mid: sell
        self.assertEqual(int(F.mid_sign(100.0288, 100.0, 100.1)), -1)

    def test_invalid_quote_unsigned(self):
        self.assertEqual(F.mid_sign([10.0012, 10.0012, 10.0012], [0, 10.01, np.nan], [10.01, 10.01, 10.02]).tolist(), [0, 0, 0])


class MarkoutTests(unittest.TestCase):
    def test_wholesaler_side(self):
        # retail buys at 100.004 with mid 100.00; mid later 100.02: wholesaler (short) loses 1.6 cents
        usd, bps = F.markouts(1, 100.004, 100.0, 100.02)
        self.assertAlmostEqual(float(usd), -0.016, places=9); self.assertAlmostEqual(float(bps), -1.6, places=6)
        # retail sells at 99.996, mid unchanged: wholesaler earns the 0.4-cent half-spread it kept
        usd, bps = F.markouts(-1, 99.996, 100.0, 100.0)
        self.assertAlmostEqual(float(usd), 0.004, places=9); self.assertAlmostEqual(float(bps), 0.4, places=6)

    def test_realized_spread_is_twice_markout(self):
        rng = np.random.default_rng(0)
        s, mid0 = rng.choice([-1, 1], 100), 50 + rng.normal(0, 1, 100)
        p, mh = mid0 + s * 0.003, mid0 + rng.normal(0, 0.02, 100)
        usd, _ = F.markouts(s, p, mid0, mh)
        np.testing.assert_allclose(2 * usd, 2 * s * (p - mh))  # Rule 605 realized spread definition (D = side)

    def test_prevailing_quote(self):
        qt = np.array([10, 20, 20, 30])
        self.assertEqual(F.prevailing(qt, np.array([5, 10, 15, 20, 29, 99])).tolist(), [-1, 0, 0, 2, 2, 3])

    def test_summary_on_synthetic_table(self):
        n = 1000
        Tb = dict(sym=np.array(["AAA"] * n), tod=np.linspace(0, 389, n), size=np.full(n, 10.0), p=np.full(n, 100.004),
                  mid0=np.full(n, 100.0), sign=np.ones(n))
        for h in F.HORIZONS:
            Tb[f"m{h}"] = np.full(n, 100.001)
        out = F.summarize_markouts(Tb)["all"]
        self.assertAlmostEqual(out["eff_half_spread_bps"], 0.4, places=6)
        self.assertAlmostEqual(out["ws_markout_bps_60s"], 0.3, places=6)
        self.assertEqual(out["adverse_share_60s"], 0.0)


class ToxicityTests(unittest.TestCase):
    def synthetic(self, n=400, seed=3):
        rng = np.random.default_rng(seed)
        o = 1_700_000_000
        c = o + 23400
        t = np.sort(rng.integers(o + 400, c - 400, n)) * F.NS + rng.integers(0, F.NS, n)
        grid_mid = 100 + np.cumsum(rng.normal(0, 0.002, c - o))
        sec = (t // F.NS - o).astype(int)
        mid0 = grid_mid[sec]
        sg = rng.choice([-1, 1], n)
        p = np.round(mid0 + sg * 0.0031, 4)
        r = dict(meta=np.array([o, c, 0, 0, 0]), cand_t=t, cand_p=p, cand_s=rng.integers(1, 300, n).astype(np.float32),
                 cand_odd=np.zeros(n, np.uint8), cand_bid=mid0 - 0.005, cand_ask=mid0 + 0.005,
                 cand_bsz=np.full(n, 100, np.float32), cand_asz=np.full(n, 300, np.float32),
                 g_bid=grid_mid - 0.005, g_ask=grid_mid + 0.005)
        for h in F.HORIZONS:
            r[f"cand_m{h}"] = grid_mid[np.minimum(sec + h, len(grid_mid) - 1)]
        r["mid"] = F.mid_sign(p, r["cand_bid"], r["cand_ask"])
        return r

    def test_features_are_causal(self):
        r = self.synthetic()
        X, y, _ = T.features(r, "AAA")
        k = 200
        r2 = {key: (v.copy() if isinstance(v, np.ndarray) else v) for key, v in r.items()}
        r2["cand_s"][k + 1:] *= 50  # future sizes
        r2["mid"][k + 1:] = 1  # future signs
        cut = (r["cand_t"][k] // F.NS - r["meta"][0])
        r2["g_bid"][cut:] += 5; r2["g_ask"][cut:] += 5  # the grid from the fill's own second on
        X2, _, _ = T.features(r2, "AAA")
        np.testing.assert_allclose(X[:k + 1], X2[:k + 1])

    def test_signed_features(self):
        X, y, _ = T.features(self.synthetic(), "AAA")
        f = {n: X[:, i] for i, n in enumerate(T.FEATURES)}
        np.testing.assert_allclose(f["edge_bps"], 0.31, atol=0.02)  # sign * (p - mid) / mid
        np.testing.assert_allclose(np.abs(f["signed_qimb"]), 0.5)  # (100 - 300) / 400, signed by side
        np.testing.assert_allclose(f["log_spread_bps"], np.log(2.0), atol=0.01)  # log1p(1 bp)
        self.assertEqual(f["is_etf"].max(), 0.0)

    def test_window_sums_exclude_self(self):
        t = np.array([0.0, 10, 20, 100])
        np.testing.assert_allclose(T.window_sums(t, np.ones(4), 60), [0, 1, 2, 0])

    def test_auc_and_logistic(self):
        rng = np.random.default_rng(5)
        x = rng.normal(size=(5000, 2))
        y = (rng.random(5000) < 1 / (1 + np.exp(-(2 * x[:, 0] - 1)))).astype(float)
        w = T.logistic(x, y)
        self.assertAlmostEqual(w[1], 2, delta=0.25); self.assertAlmostEqual(w[2], 0, delta=0.15)
        self.assertGreater(T.auc(T.predict(w, x), y), 0.75)
        self.assertAlmostEqual(T.auc(np.array([1, 2, 3, 4.]), np.array([0, 0, 1, 1.])), 1.0)
        self.assertAlmostEqual(T.auc(np.ones(4), np.array([0, 1, 0, 1.])), 0.5)

    def test_fixture_matches_training_pipeline(self):
        """The committed Rust-parity fixture agrees with standardize()/predict() used in training."""
        import json
        fx = json.loads((ROOT / "tests" / "fixtures" / "retail_toxicity_cases.json").read_text())
        m = fx["model"]
        X = np.array([c["x"] for c in fx["cases"]])
        Z, _, _ = T.standardize(X, np.array(m["mean"]), np.array(m["std"]))
        self.assertEqual(m["clip"], T.CLIP); self.assertEqual(m["features"], T.FEATURES)
        d = 1 / (1 + np.exp(-T.predict(np.array(m["danger"]["coef"]), Z)))
        mi = [T.FEATURES.index(f) for f in m["move"]["features"]]
        mv = T.predict(np.array(m["move"]["coef"]), Z[:, mi])
        np.testing.assert_allclose(d, [c["danger"] for c in fx["cases"]], rtol=1e-12)
        np.testing.assert_allclose(mv, [c["move_bps"] for c in fx["cases"]], rtol=1e-12, atol=1e-12)
        self.assertTrue(np.all((d > 0) & (d < 1)))


if __name__ == "__main__":
    unittest.main()
