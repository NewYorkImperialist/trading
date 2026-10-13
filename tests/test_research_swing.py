import pathlib, sys, unittest
import numpy as np

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[1] / "python"))
import research_swing as RS

NAN = np.nan


class SwingSimTests(unittest.TestCase):
    """Synthetic tape: two names, one decision per session (at the open), three sessions."""

    def tape(self):
        sc = np.array([[1.0, 0.0], [1.0, 0.0], [1.0, 0.0]])            # name 0 always the pick
        op = np.array([[100.0, 50.0], [104.0, 50.0], [101.0, 50.0]])   # decision prices (opens)
        cl = np.array([[102.0, 50.0], [103.0, 50.0], [100.0, 50.0]])   # session closes
        return sc, op, np.arange(3), cl

    def test_fixed_hold_accounting_with_overnight_gap(self):
        sc, op, sd, cl = self.tape()
        g, tu, ex, tr = RS.sim(sc, op, sd, cl, enter=0.5, keep=np.inf, min_hold=2, max_hold=2, pos=1, w=0.1)
        sh = 0.1 / 100
        # day 0: entry 100 -> close 102; day 1: gap to 104 then close 103; day 2: open 101, forced exit (held 2)
        np.testing.assert_allclose(g[0], [sh * 2, sh * (104 - 102) + sh * (103 - 104), sh * (101 - 103)])
        self.assertAlmostEqual(g[0].sum(), sh * (101 - 100))
        np.testing.assert_allclose(tu[0], [0.1, 0.0, sh * 101])        # forced exit cannot re-enter the same decision
        np.testing.assert_allclose(ex[0], [sh * 102, sh * 103, 0.0])
        self.assertEqual(tr[0], 1)
        net = g - 0.0005 * tu
        self.assertAlmostEqual(net[0].sum(), sh - 0.0005 * (0.1 + sh * 101))

    def test_liquidates_at_last_close_and_skips_missing_price(self):
        sc, op, sd, cl = self.tape()
        op[1, 0] = NAN                                                   # no bar at day 1's decision: no mark, no exit
        g, tu, ex, tr = RS.sim(sc, op, sd, cl, enter=0.5, keep=0.0, min_hold=5, max_hold=10, pos=1, w=0.1)
        sh = 0.1 / 100
        np.testing.assert_allclose(g[0], [sh * 2, sh * 1, sh * (101 - 103) + sh * (100 - 101)])
        np.testing.assert_allclose(tu[0], [0.1, 0.0, sh * 100])         # still held at the end: sold at the last close
        self.assertEqual(tr[0], 1)

    def test_keep_rule_and_random_books(self):
        sc, op, sd, cl = self.tape()
        sc[1] = [-1.0, 2.0]                                              # day 1: name 0 drops below keep, name 1 ranks first
        g, tu, ex, tr = RS.sim(sc, op, sd, cl, enter=0.5, keep=0.0, min_hold=1, max_hold=10, pos=1, w=0.1, n_random=5, seed=3)
        self.assertEqual(g.shape, (6, 3))
        # model: buys 0 at 100, sells at 104 on day 1 and buys 1 at 50; day 2 name 1 is out of rank and score 0 <= keep ->
        # sells at 50, buys 0 at 101, which is liquidated at the last close (100)
        np.testing.assert_allclose(tu[0], [0.1, 0.1 / 100 * 104 + 0.1, 0.1 + 0.1 + 0.1 / 101 * 100])
        np.testing.assert_allclose(g[0], [0.1 / 100 * 2, 0.1 / 100 * (104 - 102), 0.1 / 101 * (100 - 101)])
        self.assertEqual(tr[0], 3)
        self.assertTrue(np.all(tr[1:] >= 1))                             # every random book trades the same policy
        self.assertTrue(np.all(ex[1:, 0] > 0))


if __name__ == "__main__":
    unittest.main()
