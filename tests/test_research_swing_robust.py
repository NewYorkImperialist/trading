import datetime as dt, pathlib, sys, unittest
import numpy as np

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[1] / "python"))
import research_swing as RS
import research_swing_robust as RR

NB, N = RR.NB, 4


def weekdays(start, n):
    out, d = [], dt.date.fromisoformat(start)
    while len(out) < n:
        if d.weekday() < 5:
            out.append(d.isoformat())
        d += dt.timedelta(days=1)
    return out


def synthetic(nd=400, seed=0):
    """Random walk bars on a dense grid with a few holes; one feature carries a little of the next-day return."""
    rng = np.random.default_rng(seed)
    px = 100 * np.exp(np.cumsum(rng.normal(0, 1e-3, (nd * NB, N)), 0)).reshape(nd, NB, N).astype(np.float32)
    O = px.copy()
    O[rng.random(O.shape) < 0.02] = np.nan
    F = rng.normal(0, 1, (nd, NB, N, RR.NF)).astype(np.float32)
    last = px[:, -1, :].astype(np.float64)
    F[:-1, :, :, 0] += 50 * (last[1:] / last[:-1] - 1)[:, None, :].astype(np.float32)
    F[~np.isfinite(O)] = np.nan
    close = np.full(nd, 390, np.int32)
    return weekdays("2024-01-01", nd), O, F, last, close


class WalkForwardTests(unittest.TestCase):
    def test_refit_plan_uses_only_the_trailing_year_before_the_session(self):
        dates = weekdays("2024-01-01", 400)
        traded = 0
        for d in range(len(dates)):
            plan = RR.refit_plan(dates, d)
            if plan is None:
                continue
            traded += 1
            (t0, t1), (v0, v1) = plan
            # train labels look one session ahead (<= t1 = the purged session); validation labels reach v1 <= d - 1
            self.assertLess(t1, v0)
            self.assertEqual(v0, t1 + 1)
            self.assertLessEqual(v1, d - 1)
            self.assertGreater(dates[t0], (dt.date.fromisoformat(dates[d - 1]) - dt.timedelta(days=365)).isoformat())
            self.assertGreater(dates[t0], dates[0])
        self.assertGreater(traded, 100)
        self.assertIsNone(RR.refit_plan(dates, 200))  # less than a full year of history

    def test_future_data_never_changes_the_model_used_for_a_session(self):
        dates, O, F, last, close = synthetic()
        DX, DP = RR.decision_tape(O, F, close)
        rows, mom = RR.label_rows(O, F, last, close)
        SC, THR, first, info = RR.walk_forward(dates, rows, mom, DX, DP)
        self.assertIsNotNone(first)
        d = first + 5
        O2, F2, last2 = O.copy(), F.copy(), last.copy()
        O2[d:] *= 3; F2[d:] = np.random.default_rng(9).normal(0, 5, F2[d:].shape); last2[d:] *= 0.5
        DX2, DP2 = RR.decision_tape(O2, F2, close)
        rows2, mom2 = RR.label_rows(O2, F2, last2, close)
        SC2, THR2, first2, info2 = RR.walk_forward(dates, rows2, mom2, DX2, DP2)
        self.assertEqual(first, first2)
        for k in RR.QS:   # thresholds (fit products) through session d are identical; scores before d too
            np.testing.assert_array_equal(THR[k][:d + 1], THR2[k][:d + 1])
            self.assertNotEqual(THR[k][-1], THR2[k][-1])   # ...and do change once the window reaches the edits
        np.testing.assert_array_equal(SC[:d], SC2[:d])
        self.assertEqual(info[:d - first + 1], info2[:d - first + 1])
        self.assertTrue(np.isnan(SC[:first]).all())
        # one refit per traded session, each stamped with its own session and a validation window ending before it
        self.assertEqual(len(info), len(dates) - first)
        for r in info:
            self.assertLess(r["val"][1], r["session"])

    def test_threshold_shift_and_model_replay_match_the_simulator(self):
        dates, O, F, last, close = synthetic(nd=60, seed=3)
        rng = np.random.default_rng(4)
        DP = RR.decision_tape(O, F, close)[1]
        SC = rng.normal(0, 1, DP.shape).astype(np.float32)
        SC[rng.random(SC.shape) < 0.05] = np.nan
        days = list(range(60))
        thr = np.full(60, 1.2)
        sc, op, sd = RR.tape(SC, thr, DP, days)
        cl = last[days]
        for hold in (1, 3, 5):
            g0 = RS.sim(sc, op, sd, cl, 0.0, np.inf, hold, hold, model=True)[0][0]
            raw = RR.tape(SC, np.zeros(60), DP, days)
            g1 = RS.sim(*raw, cl, 1.2, np.inf, hold, hold)[0][0]
            np.testing.assert_allclose(g0, g1)
            mg, trades, ent = RR.model_trades(sc, op, sd, cl, hold)
            g, tu, ex, tr = RS.sim(sc, op, sd, cl, 0.0, np.inf, hold, hold, 4, seed=1)
            np.testing.assert_allclose(mg, g[0], atol=1e-12)
            self.assertEqual(int(ent.sum()), int(tr[0]))
            self.assertEqual(len(trades), int(tr[0]))
            self.assertEqual(g.shape[0], 5)


if __name__ == "__main__":
    unittest.main()
