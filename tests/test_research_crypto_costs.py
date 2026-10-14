import pathlib, sys, unittest
import numpy as np

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[1] / "python"))
import research_crypto_costs as RC


class FeeAccountingTests(unittest.TestCase):
    """The research Book must charge fees exactly like src/crypto.rs book_trade / Sim::rebalance."""

    def test_book_trade_matches_live_formula(self):
        # Same toy sequence as crypto.rs `simulated_fee_accounting`.
        b = RC.Book(1_000_000.)
        b.trade(0, 2., 50_000., 0.003)
        self.assertAlmostEqual(b.cash, 1_000_000. - 100_000. - 300., places=6)
        self.assertAlmostEqual(b.fees, 300., places=9)
        b.trade(0, -2., 51_000., 0.003)
        self.assertEqual(b.pos, {})
        expected = 1_000_000. - 100_000. - 300. + 102_000. - 306.
        self.assertAlmostEqual(b.cash, expected, places=6)
        self.assertEqual(b.trades, 2)
        self.assertAlmostEqual(b.equity({}), expected, places=6)
        self.assertAlmostEqual(b.turnover, (100_000. + 102_000.) / 1_000_000.)

    def test_rebalance_sizes_like_live_sim(self):
        # Sells first, then each buy at equity / max padded 0.4% (size()), fee = notional * (taker + half-spread).
        b = RC.Book(1_000_000., max_pos=3)
        px, cost = np.array([100., 20., 5.]), np.array([0.0025 + 0.0001, 0.0025 + 0.002, 0.0025])
        b.rebalance([], [0, 1], px, cost)
        q0, q1 = (1_000_000. / 3) / (100. * 1.004), (1_000_000. / 3) / (20. * 1.004)
        self.assertAlmostEqual(b.pos[0], q0, places=6)
        self.assertAlmostEqual(b.pos[1], q1, places=6)
        fees = q0 * 100. * cost[0] + q1 * 20. * cost[1]
        self.assertAlmostEqual(b.fees, fees, places=4)
        self.assertAlmostEqual(b.cash, 1_000_000. - q0 * 100. - q1 * 20. - fees, places=4)
        # Price moves, sell coin 1, buy coin 2 with the post-sale equity / 3.
        px2 = np.array([110., 22., 5.])
        cash1 = b.cash + q1 * 22. - q1 * 22. * cost[1]
        eq = cash1 + q0 * 110.
        b.rebalance([1], [2], px2, cost)
        q2 = min(eq / 3, cash1 * 0.995) / (5. * 1.004)
        self.assertAlmostEqual(b.pos[2], q2, places=6)
        self.assertAlmostEqual(b.cash, cash1 - q2 * 5. * (1 + cost[2]), places=4)
        self.assertEqual(b.trades, 4)
        self.assertNotIn(1, b.pos)

    def test_execute_marks_daily_and_counts_fees(self):
        n = RC.BPD * 3
        T = np.arange(n) * RC.STEP
        C = np.column_stack([np.full(n, 100.), np.linspace(50., 60., n)])
        X = C.copy()
        cost = np.array([0.003, 0.003])
        last0 = RC.BPD - 1                                   # day 0's last bar: mark first, then trade
        ev = [(last0, [], [0]), (RC.BPD + 10, [0], [1])]
        r, fee_d, trades, fees = RC.execute(ev, X, C, T, 0, n, cost)
        q0 = (1_000_000. / 3) / (100. * 1.004)
        f0 = q0 * 100. * 0.003
        cash = 1_000_000. - q0 * 100. - f0 + q0 * 100. * (1 - 0.003)
        eq = cash
        q1 = min(eq / 3, cash * 0.995) / (X[RC.BPD + 10, 1] * 1.004)
        f1 = q0 * 100. * 0.003 + q1 * X[RC.BPD + 10, 1] * 0.003
        self.assertEqual(trades, 3)
        self.assertAlmostEqual(fees, f0 + f1, places=4)
        # two daily returns (day 1 and day 2 marks relative to the prior mark); day 1 holds the round trip + new buy
        self.assertEqual(len(r), 2)
        eq_day0 = 1_000_000.
        eq_day1 = cash - q1 * X[RC.BPD + 10, 1] * 1.003 + q1 * C[2 * RC.BPD - 1, 1]
        self.assertAlmostEqual(r[0], eq_day1 / eq_day0 - 1, places=9)
        self.assertAlmostEqual(fee_d[0], (f0 + f1) / eq_day0, places=9)

    def test_random_book_keeps_trade_count_and_holding_times(self):
        valid = np.ones((100, 5), bool)
        ev = [(1, [], [0, 1]), (5, [0], [2]), (9, [1, 2], [])]
        rnd = RC.randomize(ev, valid, seed=3)
        self.assertEqual([(i, len(s), len(b)) for i, s, b in rnd], [(i, len(s), len(b)) for i, s, b in ev])
        held = set()
        for _, s, b in rnd:
            self.assertTrue(set(s) <= held)
            held -= set(s)
            self.assertFalse(set(b) & held)
            held |= set(b)
        self.assertEqual(held, set())


if __name__ == "__main__":
    unittest.main()
