# python/idea_lab.py on synthetic bars (no network): every idea (and the base features) is causal, the vectorised
# Patient policy matches research_costs.sim, and a whole run produces a leaderboard entry that appends to the file.
import json, pathlib, sys, tempfile, unittest
import numpy as np

ROOT = pathlib.Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "python"))
import idea_lab as L
import research_costs as RC
import research_pairs as RP
import research_swing as RS
import retrain as R

SYMS = ("SPY", "XLK", "XLY", "AAPL", "MSFT", "AMZN")


def grids(nd=30, syms=SYMS, seed=5, missing=0.05, early_close=(7,)):
    """Random-walk 5-minute grids with some missing bars and an early-close session."""
    rng = np.random.default_rng(seed)
    N = len(syms)
    C = 100 * np.exp(np.cumsum(rng.normal(0, .002, (nd * L.NB, N)), 0)).reshape(nd, L.NB, N)
    gap = np.exp(rng.normal(0, .01, (nd, 1, N)))
    C = C * np.cumprod(gap, 0)
    O = np.concatenate([C[:, :1] / rng.uniform(.998, 1.002, (nd, 1, N)), C[:, :-1]], 1)
    H = (np.maximum(O, C) * 1.001).astype(np.float32); Lo = (np.minimum(O, C) * .999).astype(np.float32)
    V = rng.uniform(1e4, 2e4, O.shape).astype(np.float32)
    close = np.full(nd, 390)
    drop = rng.random(O.shape) < missing
    for d in early_close:
        close[d] = 210; drop[d, 42:] = True
    for G in (O, H, Lo, C, V):
        G[drop] = np.nan
    return list(syms), [f"d{i:03d}" for i in range(nd)], close, O, H, Lo, C, V


def leaky(ctx, d):
    """A deliberately look-ahead feature (today's last close), to show the causality check can fail."""
    return np.broadcast_to((ctx.last[d] / ctx.prior_close[d] - 1)[None, :, None], (L.NB, ctx.N, 1)).copy()


class CausalityTests(unittest.TestCase):
    def shuffled_future(self, g, d, k_cut, seed):
        """Same grids with every bar after (session d, bar k_cut) shuffled among those future slots (whole bars move
        together, so missing-bar patterns change too)."""
        syms, dates, close, *G = g
        fut = np.zeros(G[0].shape, bool)
        fut[d, k_cut + 1:] = True; fut[d + 1:] = True
        idx = np.flatnonzero(fut.reshape(-1))
        perm = np.random.default_rng(seed).permutation(idx)
        out = []
        for A in G:
            B = A.copy().reshape(-1); B[idx] = A.reshape(-1)[perm]; out.append(B.reshape(A.shape))
        return L.Ctx(syms, dates, close, *out)

    def check(self, fn, g, d, k_cut, seed=0):
        ctx = L.Ctx(*g)
        F0 = np.asarray(fn(ctx, d), float)
        F1 = np.asarray(fn(self.shuffled_future(g, d, k_cut, seed), d), float)
        rows = np.isfinite(ctx.O[d, :k_cut + 1])                       # rows scored by the policies: bars that exist
        return np.allclose(np.nan_to_num(F0[:k_cut + 1][rows]), np.nan_to_num(F1[:k_cut + 1][rows]), rtol=0, atol=1e-12)

    def test_ideas_and_base_ignore_future_bars(self):
        g = grids()
        fns = [(i.name, lambda c, d, i=i: L.idea_day(i, c, d)) for i in L.IDEAS] + [("base", L.base_day)]
        for name, fn in fns:
            for d in (6, 7, 8, 25):
                for k_cut in (0, 2, 5, 6, 20, 41, 60, 77):
                    with self.subTest(idea=name, d=d, k_cut=k_cut):
                        self.assertTrue(self.check(fn, g, d, k_cut, seed=d * 100 + k_cut))

    def test_check_catches_a_leak(self):
        self.assertFalse(self.check(leaky, grids(), 25, 20))

    def test_label_does_look_ahead(self):
        # sanity: the label (unlike features) must change when the future is shuffled
        g = grids()
        a = L.label_day(L.Ctx(*g), 25, "30m")
        b = L.label_day(self.shuffled_future(g, 25, 20, 1), 25, "30m")
        self.assertFalse(np.allclose(np.nan_to_num(a[:20]), np.nan_to_num(b[:20])))


class PatientSimTests(unittest.TestCase):
    def test_matches_research_costs_sim(self):
        syms, dates, close, O, H, Lo, C, V = grids(nd=12, seed=9)
        rng = np.random.default_rng(1)
        sc_full = rng.normal(0, 1, O.shape); sc_full[~np.isfinite(O)] = np.nan
        S, sc_by = {}, {}
        for d, x in enumerate(dates):
            S[x] = {"close": int(close[d]), "syms": {}}; sc_by[x] = {}
            for j, s in enumerate(syms):
                k = np.flatnonzero(np.isfinite(O[d, :, j]))
                m = (k * 5).astype(np.int32)
                S[x]["syms"][s] = {"m": m, "o": O[d, k, j], "c": C[d, k, j], "at": R.At(m)}
                sc_by[x][s] = sc_full[d, k, j]
        days = list(range(len(dates)))
        for enter, keep, mh, slot in ((0.5, 0.0, 90, 60), (1.0, 0.5, 45, 15), (-9.0, 0.0, 0, 30)):
            ref, ntr = RC.sim(dates, S, sc_by, enter, keep, mh, slot)
            mine, tr = L.sim_patient([sc_full[d][L.SUB] for d in days], O, C, close, days, enter, keep, mh, slot, n_random=3)
            np.testing.assert_allclose(mine[0], ref, rtol=1e-12, atol=1e-15)
            self.assertEqual(int(tr[0]), ntr)
            self.assertEqual(mine.shape, (4, len(days)))


class StatsTests(unittest.TestCase):
    def test_chunked_bootstrap_and_swing_stats_match_research(self):
        rng = np.random.default_rng(4)
        for T in (5, 12, 199, 230):
            x = rng.normal(0.0001, 0.001, T)
            a, b = L.block_boot_p(x), RP.block_boot_p(x)
            self.assertTrue((np.isnan(a) and np.isnan(b)) or a == b)
        g, tu, ex = rng.normal(0, 1e-3, (5, 40)), rng.uniform(0, .2, (5, 40)), rng.uniform(0, .5, (5, 40))
        trd, spy = np.array([60, 55, 70, 40, 50]), rng.normal(0, 1e-2, 40)
        ref, mine = RS.stats(g, tu, ex, trd, spy, L.COST, 40), L.swing_stats(g, tu, ex, trd, spy, 40)
        for k, v in ref.items():
            self.assertAlmostEqual(mine[k], v, places=12, msg=k)


def synthetic_bars(n_sessions=80, syms=SYMS):
    """Full regular sessions of random-walk 5-minute bars on the first XNYS sessions of 2025 (as tests/test_retrain)."""
    sessions = [s for s in json.loads(R.CAL.read_text())["sessions"] if s[0] >= "2025-01-01"][:n_sessions]
    rng, out = np.random.default_rng(3), {}
    for s in syms:
        t = np.concatenate([np.arange(o, c, 300, dtype=float) for _, o, c in sessions])
        keep = rng.random(len(t)) > .02
        t = t[keep]
        c = 100 * np.exp(np.cumsum(rng.normal(0, .002, len(t))))
        o = np.concatenate([[100.], c[:-1]])
        out[s] = {"t": t, "o": o, "c": c, "h": (np.maximum(o, c) * 1.001).astype(np.float32),
                  "l": (np.minimum(o, c) * .999).astype(np.float32), "v": rng.uniform(1e4, 2e4, len(t)).astype(np.float32)}
    return out


class SmokeTests(unittest.TestCase):
    def test_run_end_to_end_and_append(self):
        bars = synthetic_bars()
        with tempfile.TemporaryDirectory() as tmp:
            npz = pathlib.Path(tmp) / "bars.npz"
            np.savez(npz, **{f"{s}|{f}": a for s, d in bars.items() for f, a in d.items()})
            ctx = L.ctx_from_bars(L.npz_items(npz))
            self.assertEqual(ctx.nd, 80)
            self.assertEqual(ctx.syms[0], "SPY")
            self.assertEqual(int(np.isfinite(ctx.O).sum()), sum(len(d["t"]) for d in bars.values()))
            entry = L.run(ctx, L.IDEAS, seeds_intraday=2, seeds_swing=2)
            self.assertEqual(entry["ideas_tried"], len(L.IDEAS))
            self.assertEqual(sorted(entry["bases"]), ["1d", "30m", "60m"])
            self.assertEqual({r["name"] for r in entry["ideas"]}, {i.name for i in L.IDEAS})
            vg = [r["val"]["gap_bp"] for r in entry["ideas"]]
            self.assertEqual(vg, sorted(vg, reverse=True))                 # ranked on validation only
            for r in entry["ideas"]:
                self.assertIn(r["verdict"], ("fail", "PASS (needs confirmation)"))
                self.assertEqual(r["policy"], "swing" if r["horizon"] == "1d" else "patient")
                self.assertTrue(np.isfinite(r["val_ic"]) and np.isfinite(r["test"]["bp_day"]))
                self.assertNotIn("daily", r["val"])
            out = pathlib.Path(tmp) / "board.json"
            L.append_run(out, {"date": "2026-01-01", **entry})
            board = L.append_run(out, {"date": "2026-01-02", **entry})
            self.assertEqual([r["date"] for r in json.loads(out.read_text())["runs"]], ["2026-01-01", "2026-01-02"])
            self.assertEqual(len(board["runs"]), 2)
            self.assertIn("ideas tried", L.table(entry))


if __name__ == "__main__":
    unittest.main()
