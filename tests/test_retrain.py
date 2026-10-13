# python/retrain.py on synthetic bars (no network): the extra threshold_q995 key, with `threshold` unchanged.
import importlib.util, json, pathlib, sys, unittest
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


class RetrainTests(unittest.TestCase):
    def test_q995_threshold_is_an_extra_key(self):
        bars = synthetic()
        models = R.train(bars, "0" * 64, ("base", "calendar"))
        dates, S, M, X, Y, di, a, b, MC, CB = R.build(bars)
        va = slice(0, int(np.searchsorted(di, b, side="left")))
        for recipe, m in models.items():
            vs = R.score(m, X[va], cal_bits=CB[va])
            # `threshold` is still the 95th percentile of validation scores; the new key is the 99.5th of the same.
            self.assertEqual(m["threshold"], float(np.quantile(vs, .95)), recipe)
            self.assertEqual(m["threshold_q995"], float(np.quantile(vs, .995)), recipe)
            self.assertGreater(m["threshold_q995"], m["threshold"], recipe)
        self.assertEqual(len(models["calendar"]["features"]), 14)


if __name__ == "__main__":
    unittest.main()
