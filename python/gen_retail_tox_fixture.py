"""Parity fixture for a future Rust port of the retail danger model (src/wholesale.rs is not touched here).

Writes tests/fixtures/retail_toxicity_cases.json: the exported model (models/retail-toxicity.json) plus raw feature
rows sampled from the cached real retail prints and the expected outputs of the reference formula in score():
  z = clip((x - mean) / std, -clip, clip);  danger = sigmoid(c0 + c . z);  move_bps = m0 + m . z[move features]
Usage: .venv/bin/python python/gen_retail_tox_fixture.py [--n 40]
"""
import argparse, json, pathlib, sys
import numpy as np

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import retail_toxicity as T

OUT = T.F.ROOT / "tests" / "fixtures" / "retail_toxicity_cases.json"


def score(model, x):
    """Reference inference on one raw feature vector (dict or list in model["features"] order)."""
    x = np.array([x[f] for f in model["features"]] if isinstance(x, dict) else x, float)
    z = np.clip((x - np.array(model["mean"])) / np.array(model["std"]), -model["clip"], model["clip"])
    c = np.array(model["danger"]["coef"])
    danger = 1 / (1 + np.exp(-(c[0] + z @ c[1:])))
    mi = [model["features"].index(f) for f in model["move"]["features"]]
    m = np.array(model["move"]["coef"])
    return float(danger), float(m[0] + z[mi] @ m[1:])


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--n", type=int, default=40)
    ap.add_argument("--model", default=str(T.F.ROOT / "models" / "retail-toxicity.json"))
    a = ap.parse_args()
    model = json.loads(pathlib.Path(a.model).read_text())
    X, y, days, syms, _ = T.build(model["horizon_s"], 2000, seed=1)
    rng = np.random.default_rng(7)
    idx = rng.choice(len(y), a.n, replace=False)
    X[idx[0]] = X[idx[0]] * 0 + 1e6  # one row far outside the clip range
    cases = []
    for i in idx:
        d, mv = score(model, X[i])
        cases.append(dict(sym=str(syms[i]), x=[float(v) for v in X[i]], danger=d, move_bps=mv))
    OUT.write_text(json.dumps(dict(model=model, cases=cases), indent=1))
    print(f"wrote {OUT} ({len(cases)} cases)")


if __name__ == "__main__":
    main()
