# python/retrain.py on synthetic bars (no network): the extra threshold_q995 key, with `threshold` unchanged, and the
# swing recipe (next-session-close label without look-ahead, q98 threshold, 5-session hold simulator, never day-active).
import importlib.util, json, pathlib, sys, unittest, unittest.mock
import numpy as np
ROOT = pathlib.Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "python"))
spec = importlib.util.spec_from_file_location("retrain", ROOT / "python/retrain.py"); R = importlib.util.module_from_spec(spec); spec.loader.exec_module(R)


def synthetic(n_sessions=70, syms=("SPY", "AAA", "BBB", "CCC")):
    """Full regular sessions of 5-minute bars (random walks) for the first `n_sessions` XNYS sessions of 2025."""
    sessions = [s for s in json.loads(R.CAL.read_text())["sessions"] if s[0] >= "2025-01-01"][:n_sessions]
    rng, out = np.random.default_rng(3), {}
    for s in syms:
        t = np.concatenate([np.arange(o, c, 300, dtype=float) for _, o, c in sessions])
        c = 100 * np.exp(np.cumsum(rng.normal(0, .002, len(t))))
        o = np.concatenate([[100.], c[:-1]])
        out[s] = {"t": t, "o": o, "c": c, "h": (np.maximum(o, c) * 1.001).astype(np.float32),
                  "l": (np.minimum(o, c) * .999).astype(np.float32), "v": rng.uniform(1e4, 2e4, len(t)).astype(np.float32)}
    return out


def tiny_S(prices, close=390, syms=("AAA", "BBB", "CCC")):
    """Hand-made S for the swing simulator: per session {sym: (score, price)}, constant within the session. Feature 0
    is the score (the test model scores F[:, 0]); every bar opens and closes at the price."""
    S, m = {}, np.arange(0, close, 5, dtype=np.int32)
    for i, day in enumerate(prices):
        S[f"d{i:02d}"] = {"close": close, "syms": {s: {"m": m, "o": np.full(len(m), px), "c": np.full(len(m), px),
                                                       "F": np.tile(np.r_[sc, np.zeros(9)], (len(m), 1)).astype(np.float32), "at": R.At(m)}
                                                   for s, (sc, px) in day.items() if s in syms}}
    return S


SCORE0 = {"mean": [0.0] * 10, "std": [1.0] * 10, "coef": [0.0, 1.0] + [0.0] * 9}


class RetrainTests(unittest.TestCase):
    def test_q995_threshold_is_an_extra_key(self):
        bars = synthetic()
        models = R.train(bars, "0" * 64, ("base", "calendar"))
        dates, S, M, X, Y, di, a, b, MC, CB, MS = R.build(bars)
        va = slice(0, int(np.searchsorted(di, b, side="left")))
        for recipe, m in models.items():
            vs = R.score(m, X[va], cal_bits=CB[va])
            # `threshold` is still the 95th percentile of validation scores; the new key is the 99.5th of the same.
            self.assertEqual(m["threshold"], float(np.quantile(vs, .95)), recipe)
            self.assertEqual(m["threshold_q995"], float(np.quantile(vs, .995)), recipe)
            self.assertGreater(m["threshold_q995"], m["threshold"], recipe)
        self.assertEqual(len(models["calendar"]["features"]), 14)

    def test_swing_label_enters_next_bar_open_and_exits_next_close(self):
        m = np.arange(0, 390, 5)
        o = 100 + np.arange(len(m), dtype=float)
        k, y = R.swing_label(m, o, R.At(m), 390, 150.0)
        # Entry minute (the next bar's start) in [15, 380]: rows m = 10 ... 375, i.e. k = 2 ... 75.
        self.assertEqual((k[0], k[-1], len(k)), (2, 75, 74))
        np.testing.assert_allclose(y, 150.0 / o[k + 1] - 1)             # the NEXT bar's open, never row k's own bar
        # Early close (13:00 = 210 min): entries up to 200; a missing next bar gives no label; no next close, no rows.
        self.assertEqual(R.swing_label(m[:42], o[:42], R.At(m[:42]), 210, 150.0)[0][-1], 39)
        gap = np.delete(m, 10)
        self.assertNotIn(9, R.swing_label(gap, np.delete(o, 10), R.At(gap), 390, 150.0)[0])
        self.assertEqual(len(R.swing_label(m, o, R.At(m), 390, float("nan"))[0]), 0)

    def test_swing_rows_have_no_look_ahead(self):
        bars = synthetic(n_sessions=6, syms=("SPY", "AAA"))
        sessions = [s for s in json.loads(R.CAL.read_text())["sessions"] if s[0] >= "2025-01-01"][:6]
        (d1, o1, c1), (d2, o2, c2) = sessions[1], sessions[2]
        sl = lambda s, lo, hi: {f: v[(bars[s]["t"] >= lo) & (bars[s]["t"] < hi)] for f, v in bars[s].items()}
        prev = {s: sl(s, sessions[0][1], sessions[0][2]) for s in bars}
        today = {s: sl(s, o1, c1) for s in bars}
        full = R.features_arrays(today, prev, o1)["AAA"][1]
        # Features of row k only use bars up to k: cutting the session after bar k leaves row k unchanged.
        k = 30
        cut = {s: {f: v[:k + 1] for f, v in d.items()} for s, d in today.items()}
        np.testing.assert_array_equal(R.features_arrays(cut, prev, o1)["AAA"][1][k], full[k])
        # The label is the next session's last close over the open of bar k + 1 (after the decision), so it is known
        # only once the next session has closed; the training moments use exactly these rows.
        nxt = sl("AAA", o2, c2)
        m = ((today["AAA"]["t"] - o1) // 60).astype(np.int32)
        ks, y = R.swing_label(m, today["AAA"]["o"], R.At(m), 390, float(nxt["c"][-1]))
        self.assertIn(k, ks)
        self.assertAlmostEqual(y[list(ks).index(k)], nxt["c"][-1] / today["AAA"]["o"][k + 1] - 1)

    def test_swing_moments_cover_training_sessions_with_a_next_close(self):
        bars = synthetic()
        dates, S, M, X, Y, di, a, b, MC, CB, MS = R.build(bars)
        cal = R.calendar(dates[0], dates[-1])
        n, sy = 0, 0.0
        for i in range(a):                       # training sessions; session a-1 reads the purge session's close
            o, c = cal[dates[i]]; o2, c2 = cal[dates[i + 1]]
            for s in bars:
                t = bars[s]["t"]
                today, nx = (t >= o) & (t < c), (t >= o2) & (t < c2)
                if today.any() and nx.any():
                    m = ((t[today] - o) // 60).astype(np.int32)
                    k, y = R.swing_label(m, bars[s]["o"][today], R.At(m), 390, float(bars[s]["c"][nx][-1]))
                    n += len(k); sy += y.sum()
        self.assertEqual(MS.n, n)
        self.assertAlmostEqual(MS.sy, sy, places=9)

    def test_swing_recipe_threshold_q98_and_metadata(self):
        bars = synthetic()
        models = R.train(bars, "0" * 64, ("base", "swing"))
        self.assertEqual(list(models), ["base", "swing"])
        sw = models["swing"]
        dates, S, *_, MS = R.build(bars)
        a, b = int(len(dates) * .6), int(len(dates) * .8)
        vs = R.swing_decision_scores(S, dates[a + 1:b], sw)
        self.assertEqual(sw["threshold"], float(np.quantile(vs, .98)))
        # One score per symbol at each hourly decision 09:45 ... 14:45 (6 a day) of each validation session.
        self.assertEqual(len(vs), (b - a - 1) * len(bars) * 6)
        self.assertEqual(sw["features"], R.I.FEATURES)
        self.assertEqual((sw["label"], sw["horizon_sessions"], sw["hold_sessions"], sw["recipe"]), ("next_close", 1, 5, "swing"))
        self.assertEqual(sw["decision_minutes_after_open"], [15, 75, 135, 195, 255, 315])
        self.assertIn(sw["ridge"], [1, 10, 100, 1000])
        self.assertNotIn("threshold_q995", sw)
        self.assertTrue(sw["version"].endswith("-swing"))
        for split in ("validation", "test"):
            self.assertGreater(sw[split]["samples"], 0)
            self.assertIn("daily_mean_bp", sw[split]["model"])
        # The intraday recipes are unchanged by training swing alongside them.
        alone = R.train(synthetic(), "0" * 64, ("base",))["base"]
        self.assertEqual((alone["threshold"], alone["coef"]), (models["base"]["threshold"], models["base"]["coef"]))

    def test_swing_sim_holds_five_sessions_and_random_shuffles(self):
        # AAA scores above the bar every session; BBB, CCC below. Price of AAA rises 1 per session.
        days = [{"AAA": (0.01, 100.0 + i), "BBB": (0.0, 50.0), "CCC": (-0.01, 20.0)} for i in range(12)]
        S = tiny_S(days)
        ds = sorted(S)
        daily, trades = R.simulate_swing(ds, S, SCORE0, 0.005)
        # Entered d00 09:45 at 100, sold at d05 09:45 (5 sessions later) at 105, re-entered d05 10:45 (a forced exit
        # does not re-enter on the same decision), sold d10 10:45 at 110, re-entered d10 11:45, liquidated at the end.
        np.testing.assert_allclose(trades, [105 / 100 - 1, 110 / 105 - 1, 111 / 110 - 1])
        cost = R.I.COST * R.I.WEIGHT
        self.assertAlmostEqual(daily[0], -cost)                         # entry cost, flat price inside the day
        self.assertAlmostEqual(daily[1], R.I.WEIGHT / 100 * 1)          # overnight move 100 -> 101 carried
        self.assertAlmostEqual(daily[5], R.I.WEIGHT / 100 * 1 - cost * 105 / 100 - cost)
        # Nothing clears the bar: no trades. The random twin trades on shuffled scores (seeded, so reproducible).
        self.assertEqual(len(R.simulate_swing(ds, S, SCORE0, 0.05)[1]), 0)
        rd, rt = R.simulate_swing(ds, S, SCORE0, 0.005, random_seed=7)
        self.assertGreater(len(rt), 0)
        self.assertNotEqual(rd.tolist(), daily.tolist())
        self.assertEqual(rd.tolist(), R.simulate_swing(ds, S, SCORE0, 0.005, random_seed=7)[0].tolist())

    def test_never_writes_day_active(self):
        for args in (["--out-swing", str(ROOT / "models/day-active.json")],
                     ["--out-swing", str(ROOT / "models/day-challenger.json")]):
            with unittest.mock.patch.object(sys, "argv", ["retrain.py", *args, "--no-fetch", "--cache", "/nonexistent.npz"]):
                with self.assertRaises(SystemExit) as e:
                    R.main()
                self.assertIn("refusing", str(e.exception))


if __name__ == "__main__":
    unittest.main()
