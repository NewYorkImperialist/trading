"""Fair-value feature construction: no look-ahead, window boundaries, simulator-formula ports, model export.
Synthetic data only. Run: .venv/bin/python -m unittest discover -s tests -v"""
import json, pathlib, sys, tempfile, unittest
import numpy as np

ROOT = pathlib.Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "python"))
import fairvalue as F
import research_fairvalue as R


def synth_btc(seed=1, secs=400, l2=True):
    """Kraken-like snapshots (~1 s, jittered), taker trades, Coinbase prints and L2 L1 events, all on one clock (ms)."""
    r = np.random.default_rng(seed)
    t0 = 1.7e12
    ts = t0 + np.cumsum(r.uniform(800, 1200, secs))
    mid = 80000 + np.cumsum(r.normal(0, 2, secs)).round(1)
    S = {"t": ts, "bp": np.zeros((secs, 10)), "bq": r.uniform(0.01, 3, (secs, 10)), "ap": np.zeros((secs, 10)), "aq": r.uniform(0.01, 3, (secs, 10))}
    for j in range(10):
        S["bp"][:, j] = mid - 0.05 - 0.1 * j
        S["ap"][:, j] = mid + 0.05 + 0.1 * j
    n = secs * 3
    tt = np.sort(r.uniform(ts[0], ts[-1], n))
    k = np.maximum(np.searchsorted(ts, tt, side="right") - 1, 0)
    side = np.where(r.random(n) < 0.5, 1.0, -1.0)
    T = {"t": tt, "p": np.where(side > 0, S["ap"][k, 0], S["bp"][k, 0]), "q": r.uniform(1e-4, 0.5, n), "side": side}
    ev = [(t, 0, list(zip(S["bp"][i], S["bq"][i])), list(zip(S["ap"][i], S["aq"][i]))) for i, t in enumerate(ts)]
    ev += [(t, 1, p, q, "buy" if s > 0 else "sell") for t, p, q, s in zip(T["t"], T["p"], T["q"], T["side"])]
    ev.sort(key=lambda e: (e[0], e[1]))
    top = R.replay_top(ev)
    top["mid"] = (top["bid"] + top["ask"]) / 2
    nc = secs * 4
    ct = np.sort(r.uniform(ts[0], ts[-1], nc))
    kc = np.maximum(np.searchsorted(ts, ct, side="right") - 1, 0)
    cb = {"t": ct, "p": (S["bp"][kc, 0] + S["ap"][kc, 0]) / 2 + 7 + r.normal(0, 1, nc), "q": r.uniform(1e-4, 0.3, nc),
          "side": np.where(r.random(nc) < 0.5, 1.0, -1.0)}
    L = None
    if l2:
        nl = secs * 20
        lt = np.sort(r.uniform(ts[0], ts[-1], nl))
        kl = np.maximum(np.searchsorted(ts, lt, side="right") - 1, 0)
        L = {"t": lt, "b": S["bp"][kl, 0], "a": S["ap"][kl, 0], "qb": r.uniform(0.01, 3, nl), "qa": r.uniform(0.01, 3, nl)}
        for f in ("add_b", "cut_b", "add_a", "cut_a"):
            L[f] = r.uniform(0, 1, nl)
    return ev, S, T, top, cb, L


def scramble_after(d, cut, seed, cols):
    """Copy of record dict d with every column in `cols` replaced by noise for records with t > cut."""
    r = np.random.default_rng(seed)
    o = {k: v.copy() for k, v in d.items()}
    late = o["t"] > cut
    for c in cols:
        x = o[c]
        if x.ndim == 2:
            x[late] = x[late] * r.uniform(0.5, 1.5, x[late].shape)
        else:
            x[late] = x[late] * r.uniform(0.9, 1.1, late.sum()) + r.normal(0, 1, late.sum())
    return o


class Primitives(unittest.TestCase):
    def test_window_boundaries(self):
        ts = np.array([1000., 2000., 3000.])
        cs = F.csum(np.array([1., 10., 100.]))
        # (g − w, g]: a record exactly at g counts, one exactly at g − w does not.
        self.assertEqual(F.window_sum(ts, cs, np.array([3000.]), 1000.)[0], 100.)
        self.assertEqual(F.window_sum(ts, cs, np.array([2999.]), 1000.)[0], 10.)
        self.assertEqual(F.window_sum(ts, cs, np.array([3000.]), 2000.)[0], 110.)
        self.assertEqual(F.window_sum(ts, cs, np.array([3500.]), 1000., delay=500.)[0], 100.)
        self.assertEqual(F.asof(ts, np.array([999., 1000., 2500.])).tolist(), [-1, 0, 1])

    def test_ewma_is_causal(self):
        x = np.arange(10.)
        ok = np.ones(10, bool)
        a = F.ewma_basis(x, ok, 0.1)
        x2 = x.copy(); x2[6:] = 1e6
        b = F.ewma_basis(x2, ok, 0.1)
        np.testing.assert_array_equal(a[:6], b[:6])

    def test_ofi_and_book(self):
        b1, qb, a1, qa = np.array([10., 10., 10.1]), np.array([1., 3., 2.]), np.array([10.2, 10.2, 10.2]), np.array([1., 1., 4.])
        e = F.ofi_events(b1, qb, a1, qa)
        # step 1: bid size 1 → 3 at same price: +2; step 2: bid up a tick (+2 new), ask size 1 → 4: −3
        self.assertEqual(e.tolist(), [0., 2., 2. - 3.])
        bk = F.book_features(np.array([[100., 99.]]), np.array([[3., 1.]]), np.array([[101., 102.]]), np.array([[1., 1.]]), depths=(1, 2))
        self.assertAlmostEqual(bk["imb1"][0], 0.5)
        self.assertAlmostEqual(bk["micro1_bp"][0], (100.75 - 100.5) / 100.5 * 1e4)

    def test_move_book_like_mmsim(self):
        bids, asks = [[100.0, 1.0], [99.9, 2.0]], [[100.1, 1.0]]
        b, a = R.move_book(bids, asks, 99.9, 0.5, buy=False)      # sell through the touch
        self.assertEqual(b[0], [99.9, 1.5]); self.assertEqual(a[0], [100.1, 1.0])
        b, a = R.move_book(bids, asks, 100.0, 0.4, buy=False)     # sell at the touch
        self.assertAlmostEqual(b[0][1], 0.6)


class NoLookAheadBTC(unittest.TestCase):
    def setUp(self):
        self.ev, self.S, self.T, self.top, self.cb, self.L = synth_btc()
        self.g = np.arange(self.S["t"][0] + 130500., self.S["t"][-1] - 31000., 1000.)

    def feats(self, S, T, top, cb, L, g, **kw):
        X, names, m, ok, aux = R.btc_features(g, S, T, top, cb, l2=L, **kw)
        return X, m, R.mmsim_fair_bp(g, top, T, aux, m)

    def test_features_ignore_the_future(self):
        k = len(self.g) // 2
        cut = self.g[k]
        X0, m0, f0 = self.feats(self.S, self.T, self.top, self.cb, self.L, self.g)
        S2 = scramble_after(self.S, cut, 2, ("bq", "aq", "bp", "ap"))
        T2 = scramble_after(self.T, cut, 3, ("q", "p"))
        top2 = scramble_after(self.top, cut, 4, ("bid", "ask", "qb", "qa"))
        top2["mid"] = (top2["bid"] + top2["ask"]) / 2
        cb2 = scramble_after(self.cb, cut, 5, ("p", "q"))
        L2 = scramble_after(self.L, cut, 6, ("b", "a", "qb", "qa", "add_b", "cut_b", "add_a", "cut_a"))
        X1, m1, f1 = self.feats(S2, T2, top2, cb2, L2, self.g)
        np.testing.assert_array_equal(X0[:k + 1], X1[:k + 1])
        np.testing.assert_array_equal(m0[:k + 1], m1[:k + 1])
        np.testing.assert_array_equal(f0[:k + 1], f1[:k + 1])
        self.assertFalse(np.array_equal(X0[k + 1:], X1[k + 1:]))     # the scramble did change later rows

    def test_availability_delays(self):
        """With a venue delay d, Coinbase prints in (g − d, g] must not matter; same for trades with trade_delay."""
        d = 400.
        k = len(self.g) // 3
        cut = self.g[k] - d
        X0, _, _ = self.feats(self.S, self.T, self.top, self.cb, None, self.g, venue_delay=d, trade_delay=d)
        cb2 = scramble_after(self.cb, cut, 7, ("p", "q"))
        T2 = scramble_after(self.T, cut, 8, ("q", "p"))
        X1, _, _ = self.feats(self.S, T2, self.top, cb2, None, self.g, venue_delay=d, trade_delay=d)
        cols = [i for i, n in enumerate(R.BTC_FEATURES) if n.startswith(("cb_", "tfi", "last_trade"))]
        np.testing.assert_array_equal(X0[:k + 1][:, cols], X1[:k + 1][:, cols])

    def test_targets_read_the_future_only(self):
        _, m, _ = self.feats(self.S, self.T, self.top, self.cb, None, self.g)
        Y = R.targets(self.top, self.g, m)
        k = 50
        i = F.asof(self.top["t"], self.g[k] + 5000.)
        self.assertAlmostEqual(Y[5][k], (self.top["mid"][i] - m[k]) / m[k] * 1e4)
        self.assertTrue(np.isnan(Y[30][-1]) or self.g[-1] + 30000. <= self.top["t"][-1])

    def test_walk_forward_purges_and_never_trains_on_test(self):
        """A label that is pure noise except inside the test hour must not help the test hour."""
        g = np.arange(0., 4 * 3.6e6, 1000.)
        hours = np.floor(g / 3.6e6).astype(int)
        r = np.random.default_rng(0)
        X = r.normal(size=(len(g), 3))
        y = r.normal(size=len(g))
        y[hours == 3] = 10 * X[hours == 3, 0]       # relation exists only in the last hour
        P, _, models, tests = R.walk_forward(X, {5: y}, hours, {}, min_train=3, stumps=False, g=g)
        self.assertEqual(list(tests), [3])
        self.assertLess(abs(models[(3, 5)]["coef"][1]), 0.5)     # would be ≈ 10 if test rows leaked into training
        self.assertLess(F.metrics(y[hours == 3], P[5]["ridge"][hours == 3])["r2"], 0.01)


class NoLookAheadStocks(unittest.TestCase):
    def synth(self, seed):
        r = np.random.default_rng(seed)
        n = 3000
        t = np.sort(r.uniform(0, 600000, n))
        mid = 100 + np.cumsum(r.normal(0, 0.01, n))
        sp = np.where(r.random(n) < 0.3, 0.05, 0.01)
        q = {"t": t, "bp": np.round(mid - sp / 2, 2), "ap": np.round(mid + sp / 2, 2) + 0.01, "bs": r.integers(1, 500, n) * 1., "as": r.integers(1, 500, n) * 1.}
        m = 400
        tt = np.sort(r.uniform(0, 600000, m))
        k = np.maximum(np.searchsorted(t, tt, side="right") - 1, 0)
        tr = {"t": tt, "p": (q["bp"][k] + q["ap"][k]) / 2 + r.choice([-1, 1], m) * 0.005, "s": r.integers(1, 200, m) * 1.}
        return {"q": q, "tr": tr}

    def test_stock_features_ignore_the_future(self):
        D, Lq = self.synth(1), self.synth(2)
        g = np.arange(60000., 540000., 1000.)
        X0, m0, ok0, aux0 = R.stock_features(g, D, Lq)
        k = len(g) // 2
        cut = g[k]
        D2 = {"q": scramble_after(D["q"], cut, 3, ("bp", "ap", "bs", "as")), "tr": scramble_after(D["tr"], cut, 4, ("p", "s"))}
        L2 = {"q": scramble_after(Lq["q"], cut, 5, ("bp", "ap", "bs", "as")), "tr": scramble_after(Lq["tr"], cut, 6, ("p", "s"))}
        X1, m1, ok1, aux1 = R.stock_features(g, D2, L2)
        np.testing.assert_array_equal(X0[:k + 1], X1[:k + 1])
        np.testing.assert_array_equal(R.wholesale_fair_bp("AAPL", aux0, m0)[:k + 1], R.wholesale_fair_bp("AAPL", aux1, m1)[:k + 1])

    def test_proxy_caps_wide_iex_quotes(self):
        q = {"t": np.array([0.]), "bp": np.array([99.0]), "ap": np.array([101.0]), "bs": np.array([1.]), "as": np.array([1.])}
        tr = {"t": np.array([0.]), "p": np.array([100.37]), "s": np.array([1.])}
        b, a, *_ = R.proxy(q, tr, np.array([10.]))
        self.assertAlmostEqual(a[0] - b[0], 0.02)                 # max(1¢, 2 bp of $100) = 2¢
        self.assertTrue(b[0] <= 100.37 <= a[0])


GOLDEN = ROOT / "tests/fixtures/fair_value_golden.json"


@unittest.skipUnless(GOLDEN.exists(), "golden fixture not generated")
class Golden(unittest.TestCase):
    """The fixture the Rust/TS ports replay must stay what the Python reference computes from its event streams."""
    @classmethod
    def setUpClass(cls):
        cls.fx = json.loads(GOLDEN.read_text())

    def test_btc(self):
        b = self.fx["btc"]
        S, T, top, cb = R.btc_inputs(b["books"], b["trades"], b["venue"])
        g = np.array(b["as_of"])
        X, names, m, ok, aux = R.btc_features(g, S, T, top, cb)
        self.assertEqual(names, b["features"])
        np.testing.assert_allclose(X, np.array(b["X"]), rtol=1e-12, atol=1e-12)
        np.testing.assert_allclose(R.mmsim_fair_bp(g, top, T, aux, m), b["mmsim_fair_bp"], rtol=1e-12, atol=1e-12)
        for h, y in b["yhat_bp"].items():
            np.testing.assert_allclose(F.ridge_predict(b["model"]["horizons"][h], X), y, rtol=1e-12, atol=1e-12)

    def test_us(self):
        u = self.fx["us"]
        arr = lambda d: {k: np.array(v, float) for k, v in d.items()}
        D = {"q": arr(u["name"]["quotes"]), "tr": arr(u["name"]["trades"])}
        L = {"q": arr(u["lead_data"]["quotes"]), "tr": arr(u["lead_data"]["trades"])}
        X, m, ok, aux = R.stock_features(np.array(u["as_of"]), D, L)
        np.testing.assert_allclose(X, np.array(u["X"]), rtol=1e-12, atol=1e-12)
        np.testing.assert_allclose(R.wholesale_fair_bp("AAPL", aux, m), u["wholesale_fair_bp"], rtol=1e-12, atol=1e-12)


class Export(unittest.TestCase):
    def test_json_roundtrip_matches_predict(self):
        r = np.random.default_rng(0)
        X = r.normal(size=(2000, 4)) * [1, 10, 0.1, 5]
        y = X @ [0.5, 0.01, 2.0, 0.0] + r.normal(0, 0.1, 2000)
        m = F.ridge_cv(X, y)
        with tempfile.TemporaryDirectory() as d:
            p = pathlib.Path(d) / "m.json"
            F.export(p, version="t", market="X", features=list("abcd"), horizons=(5,), models={5: m})
            j = json.loads(p.read_text())
        h = j["horizons"]["5"]
        z = np.clip((X - h["mean"]) / np.array(h["std"]), -j["zclip"], j["zclip"])
        np.testing.assert_allclose(h["coef"][0] + z @ np.array(h["coef"][1:]), F.ridge_predict(m, X), rtol=1e-12)
        self.assertEqual(h["coef"][0], 0.0)


if __name__ == "__main__":
    unittest.main()
