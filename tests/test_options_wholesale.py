"""Unit tests for python/options_wholesale.py on synthetic data (no network).
Run: .venv/bin/python -m unittest tests.test_options_wholesale"""
import importlib.util, math, pathlib, unittest
import numpy as np

ROOT = pathlib.Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location("ow", ROOT / "python/options_wholesale.py")
W = importlib.util.module_from_spec(spec); spec.loader.exec_module(W)


def synthetic_frames(M=60, seed=0, S0=100.0, vol=0.25, skew=-0.1, hs=0.02):
    """Minute frames for one expiry, 9 strikes x call/put: GBM spot, a fixed smile, mid = Black-76 at the smile."""
    rng = np.random.default_rng(seed)
    K = np.repeat(np.arange(96.0, 105.0), 2); call = np.tile([True, False], 9); C = len(K)
    t = 1_800_000_000 + 60.0 * (np.arange(M) + 1); texp = np.full(C, t[-1] + 2 * 86400.0)
    S = S0 * np.exp(np.cumsum(rng.normal(0, vol / math.sqrt(252 * 390), M)))
    T = (texp[None, :] - t[:, None]) / W.YEAR; df = np.exp(-W.PARAMS["r"] * T); F = S[:, None] * np.ones((1, C))
    sig = vol + skew * np.log(K / S0)
    mid = W.black(F, K[None, :], T, sig[None, :], df, call[None, :])
    bid = np.round((mid - hs) / .01) * .01; ask = bid + 2 * hs
    return dict(u="TEST", day="2030-01-01", t=t, S=S, K=K, call=call, texp=texp, exps=np.array(["2030-01-03"] * C), F=F, T=T,
                df=df, bid=bid, ask=ask, mid=mid, vol=np.full((M, C), 40.0), prints={"m": np.zeros(0, int), "c": np.zeros(0, int),
                "p": np.zeros(0), "s": np.zeros(0)}, brate=None, symbols=[str(i) for i in range(C)])


class Pricing(unittest.TestCase):
    def test_erfc_accuracy(self):
        x = np.linspace(-6, 6, 241)
        ref = np.array([math.erfc(v) for v in x])
        self.assertLess(np.max(np.abs(W.erfc(x) - ref) / np.maximum(ref, 1e-300)), 2e-7)

    def test_atm_value_and_parity(self):
        # ATM Black-76, df=1: F (2 N(sigma sqrt(T)/2) - 1) = 100 (2 N(0.1) - 1) = 7.965567...
        self.assertAlmostEqual(float(W.black(100, 100, 1.0, 0.2, 1.0, True)), 7.9655674554, places=4)   # erfc approximation: |error| < 1e-5 on a 100 forward
        F, K, T, s, df = 103.0, np.array([90., 100., 110.]), 0.3, 0.35, 0.98
        c = W.black(F, K, T, s, df, True); p = W.black(F, K, T, s, df, False)
        np.testing.assert_allclose(c - p, df * (F - K), atol=1e-6)

    def test_intrinsic_at_expiry(self):
        np.testing.assert_allclose(W.black(105, [100, 110], 0.0, 0.3, 1.0, [True, False]), [5.0, 5.0])

    def test_greeks_match_finite_differences(self):
        S, b, K, T, s, r = 100.0, 0.01, np.array([90., 100., 115.]), 0.25, 0.3, 0.04
        df = math.exp(-r * T)
        def V(S_, T_, s_, call):
            return W.black(S_ * math.exp(b * T_), K, T_, s_, math.exp(-r * T_), call)
        for call in (True, False):
            g = W.greeks(S, S * math.exp(b * T), K, T, s, df, call)
            h = 1e-3
            np.testing.assert_allclose(g["delta"], (V(S + h, T, s, call) - V(S - h, T, s, call)) / (2 * h), atol=1e-5)
            np.testing.assert_allclose(g["gamma"], (V(S + h, T, s, call) - 2 * V(S, T, s, call) + V(S - h, T, s, call)) / h ** 2, atol=1e-3)
            np.testing.assert_allclose(g["vega"], (V(S, T, s + 1e-4, call) - V(S, T, s - 1e-4, call)) / 2e-4, rtol=1e-4)
            # theta = dV/dt = -dV/dT, holding spot, rate and carry
            np.testing.assert_allclose(g["theta"], -(V(S, T + 1e-5, s, call) - V(S, T - 1e-5, s, call)) / 2e-5, rtol=1e-3, atol=1e-3)


class ImpliedVol(unittest.TestCase):
    def test_roundtrip(self):
        F, T, df = 250.0, 5 / 365, 0.999
        K = np.array([200., 230., 245., 250., 255., 270., 300.]); sig = np.array([.6, .45, .35, .3, .28, .3, .5])
        for call in (True, False):
            px = W.black(F, K, T, sig, df, call)
            np.testing.assert_allclose(W.implied_vol(px, F, K, T, df, call), sig, atol=1e-6)

    def test_out_of_bounds_is_nan(self):
        iv = W.implied_vol([0.0, 1e6, 4.0], 100.0, 95.0, 0.1, 1.0, True)   # zero price, above F, below intrinsic (5)
        self.assertTrue(np.all(np.isnan(iv)))

    def test_smile_fit_recovers_quadratic(self):
        k = np.linspace(-.1, .1, 15); T = 0.05; w = (0.04 - 0.1 * k + 0.5 * k * k) * T
        coef, lo, hi = W.fit_smile(k, w, np.ones_like(k))
        np.testing.assert_allclose(coef, np.array([.04, -.1, .5]) * T, atol=1e-10)
        np.testing.assert_allclose(W.smile_vol((coef, lo, hi), np.array([0.0]), T), [0.2], atol=1e-9)


class Attribution(unittest.TestCase):
    def test_fill_edge_fees_and_cash(self):
        b = W.Book(2)
        b.fill(0, -10, 2.05, 2.00, 0.07)             # we sell 10 to retail 5c above theo
        self.assertAlmostEqual(b.pnl["edge"], 10 * 0.05 * 100)
        self.assertAlmostEqual(b.pnl["pfof"], -10 * W.PARAMS["pfof"])
        fees = 10 * (0.07 + W.PARAMS["occ"] + W.PARAMS["orf"] + W.PARAMS["taf"] + W.PARAMS["sec_fee"] * 205)
        self.assertAlmostEqual(b.pnl["fees"], -fees)
        # carry the short at theo; equity = cash + position at theo = sum of the ledger
        self.assertAlmostEqual(b.cash + b.pos[0] * 100 * 2.00, b.total(), places=9)

    def test_mark_components_sum_to_value_change(self):
        b = W.Book(1); b.pos[0] = -5
        S0, S1, K, T0, T1, s0, s1 = 100.0, 100.8, np.array([101.0]), 3 / 365, 3 / 365 - 60 / W.YEAR, np.array([.3]), np.array([.31])
        th0 = W.black(S0, K, T0, s0, 1, True); th1 = W.black(S1, K, T1, s1, 1, True)
        v_t = W.black(S0, K, T1, s0, 1, True); v_tv = W.black(S0, K, T1, s1, 1, True)
        gk0 = W.greeks(S0, S0, K, T0, s0, 1.0, True)
        total = b.mark(th0, v_t, v_tv, th1, gk0, S1 - S0)
        self.assertAlmostEqual(total, float(-5 * 100 * (th1 - th0)[0]), places=9)
        self.assertAlmostEqual(sum(b.pnl[k] for k in ("theta", "vega", "opt_delta", "gamma", "residual")), total, places=9)
        self.assertGreater(b.pnl["theta"], 0)                                                  # short option earns theta
        self.assertLess(b.pnl["vega"], 0)                                                     # short vega, vol up
        self.assertLess(abs(b.pnl["residual"]), 0.05 * abs(total))                             # Taylor in S is close

    def test_simulation_ledger_equals_cash_accounting(self):
        fr = synthetic_frames()
        for flow_seed in (1, 2):
            summ, series = W.simulate(fr, seed=flow_seed)
            self.assertGreater(summ["contracts"], 0)
            self.assertAlmostEqual(summ["equity_check"], 0.0, places=4)
            self.assertAlmostEqual(sum(summ["pnl"].values()), summ["total"], places=1)

    def test_theo_matches_true_smile(self):
        fr = synthetic_frames(skew=0.0)          # flat 25% vol: the fitted surface must price at the mids
        surf = W.fit_surface(fr, 10, {}); theo, sig, gk = W.theo_at(fr, 10, surf)
        np.testing.assert_allclose(sig, 0.25, atol=1e-4)
        np.testing.assert_allclose(theo, fr["mid"][10], atol=1e-3)


class AuctionRules(unittest.TestCase):
    def setUp(self):
        self.rng = np.random.default_rng(0)

    def test_penny_wide_small_order_goes_lit(self):
        kind, px, share = W.auction(self.rng, +1, 1.54, 1.55, 1.543, 0.005, 0.0, True, qty=3)
        self.assertEqual((kind, px, share), ("lit", 1.55, W.PARAMS["lit_share"]))

    def test_stop_inside_nbbo_and_on_grid(self):
        for _ in range(200):
            kind, px, share = W.auction(self.rng, -1, 2.00, 2.10, 2.04, 0.05, 0.0, False, qty=5)   # retail sells
            self.assertIn(kind, ("auction", "lost"))
            if kind == "auction":
                self.assertTrue(2.00 - 1e-9 <= px <= 2.04 + 1e-9)      # at/above bid, never above theo (we buy)
                self.assertAlmostEqual(px * 100, round(px * 100), places=6)

    def test_decline_over_limit_or_negative_edge(self):
        self.assertEqual(W.auction(self.rng, +1, 2.0, 2.1, 2.05, .05, 1.2, True, 5)[0], "limit")
        self.assertEqual(W.auction(self.rng, +1, 2.0, 2.1, 2.20, .05, 0.0, False, 5)[0], "decline")   # theo above ask
        self.assertEqual(W.auction(self.rng, +1, 2.0, 2.1, 2.05, .05, 1.2, False, 5)[0] in ("auction", "lost"), True)


class Golden(unittest.TestCase):
    """tests/fixtures/options_golden.json (the Rust port's reference, `cargo test options`) is what this code writes."""
    def test_fixture_is_current(self):
        import json, tempfile, types
        with tempfile.TemporaryDirectory() as d:
            out = pathlib.Path(d) / "g.json"
            W.cmd_golden(types.SimpleNamespace(out=str(out)))
            self.assertEqual(json.loads(out.read_text()), json.loads((ROOT / "tests/fixtures/options_golden.json").read_text()))

    def test_snapshot_frame_forward_and_ledger(self):
        import json
        g = json.loads((ROOT / "tests/fixtures/options_golden.json").read_text())["pipeline"]
        self.assertAlmostEqual(g["equity"], g["total"], places=6)                  # cash + positions at theo = ledger
        fr = W.frame_from_snapshot(g["snapshots"][0], 660.0, g["polls"][0]["t"], g["texp"])
        F = fr["F"][0]
        self.assertTrue(all(abs(f - 660.0) < 2.0 for f in F))                      # carry is small over ~1 day
        self.assertEqual(len(set(np.round(F[fr["exps"] == "2027-01-15"], 9))), 1)  # one forward per expiry


if __name__ == "__main__":
    unittest.main()
