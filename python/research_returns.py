"""Offline research: return-focused variants on the walk-forward ridge scores.

Same protocol as research_walkforward.py (expanding-window retrain every 63 sessions
after 500, out-of-sample scores only, signal after close t, trade next open, 10 bp each
way, long only, max 20% per symbol). Adds: core + tilt sizing, lower-turnover rules for
the current threshold strategy, and a 5-session horizon model. Does not touch models/,
data/ or the live service.
"""
import json, pathlib, sys
import numpy as np
sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import lab
import research_walkforward as wf

START, BLOCK, COST, CAP = wf.START, wf.BLOCK, wf.COST, wf.CAP


def wf_scores(al, n, horizon=1):
    """Walk-forward scores plus the in-sample score std of each block's model."""
    syms = list(al)
    if horizon == 1:
        samples = {s: {i: (x, y) for i, x, y in lab.samples(al[s])} for s in syms}
        purge = 2
    else:
        samples = {s: {i: (lab.features(al[s], i), al[s][i + 1 + horizon]['o'] / al[s][i + 1]['o'] - 1)
                       for i in range(20, len(al[s]) - 1 - horizon)} for s in syms}
        purge = 1 + horizon  # label exit (i+1+h) must be before the block start
    scores = {s: {} for s in syms}; sd = {}; blocks = []
    for t0 in range(START, n - 2, BLOCK):
        t1 = min(t0 + BLOCK, n - 2)
        rows = [(i, x, y) for s in syms for i, (x, y) in samples[s].items() if i + purge < t0]
        model = lab.fit(rows)
        ins = np.array([lab.score(model, x) for _, x, _ in rows])
        for s in syms:
            for i in range(t0, t1):
                x = samples[s][i][0] if i in samples[s] else lab.features(al[s], i)
                scores[s][i] = lab.score(model, x); sd[i] = float(ins.std())
        blocks.append((t0, t1))
    return scores, sd, blocks


def simulate(al, lo, hi, policy, mode='topup', band=0.0):
    """policy(i, held) -> target weights or None. mode 'topup' = lab.evaluate (never trims a held
    name); 'rebalance' trims to target. band: skip a symbol's trade unless |weight change| > band
    (exits to zero always trade)."""
    syms = list(al); cash = 10000.; qty = {s: 0. for s in syms}; curve = [cash]; turnover = 0.; invested = []
    for i in range(lo, hi):
        px = {s: al[s][i + 1]['o'] for s in syms}
        tg = policy(i, {s: qty[s] > 1e-12 for s in syms})
        if tg:
            eq = cash + sum(qty[s] * px[s] for s in syms)
            desired = {s: eq * tg[s] / (px[s] * (1 + COST)) for s in syms}
            for side in ('sell', 'buy'):
                for s in syms:
                    d = desired[s] - qty[s]
                    if mode == 'topup' and tg[s] > 0: d = max(0., d)
                    if band and tg[s] > 0 and abs(d * px[s]) / eq <= band: d = 0.
                    if side == 'sell' and d < 0:
                        cash += -d * px[s] * (1 - COST); turnover += -d * px[s] / 10000; qty[s] += d
                    if side == 'buy' and d > 0:
                        q = min(d, cash / (px[s] * (1 + COST))); cash -= q * px[s] * (1 + COST); qty[s] += q; turnover += q * px[s] / 10000
        eq_open = cash + sum(qty[s] * px[s] for s in syms)
        invested.append(1 - cash / eq_open if eq_open else 0)
        curve.append(cash + sum(qty[s] * al[s][i + 2]['o'] for s in syms))
    return np.array(curve), turnover, float(np.mean(invested))


def main():
    root = pathlib.Path(__file__).resolve().parents[1]
    out_dir = pathlib.Path(sys.argv[1]) if len(sys.argv) > 1 else root / 'data'
    dates, al = wf.aligned_bars(root / 'data/history.json'); n = len(dates); syms = list(al)
    sc1, sd1, blocks = wf_scores(al, n, 1)
    sc5, sd5, blocks5 = wf_scores(al, n, 5)
    assert blocks == blocks5
    lo, hi = blocks[0][0], blocks[-1][1]

    # Policies -------------------------------------------------------------
    def current(i, held): return {s: CAP if sc1[s][i] > 0.001 else 0. for s in syms}
    def buyhold_first(i, held): return {s: CAP for s in syms} if i == lo else None
    def core_daily(i, held): return {s: CAP for s in syms}            # 20% each, topped up daily
    def tilt(k):
        return lambda i, held: {s: CAP * float(np.clip(1 + k * sc1[s][i] / sd1[i], 0, 1)) for s in syms}
    def step_out(thr):
        return lambda i, held: {s: 0. if sc1[s][i] < -thr else CAP for s in syms}
    def hysteresis(enter, exit_, sc=sc1):
        def p(i, held):
            return {s: CAP if (sc[s][i] > enter or (held[s] and sc[s][i] > exit_)) else 0. for s in syms}
        return p
    def min_hold(days):
        since = {s: None for s in syms}
        def p(i, held):
            out = {}
            for s in syms:
                if not held[s]: since[s] = None
                if sc1[s][i] > 0.001:
                    out[s] = CAP; since[s] = since[s] if since[s] is not None else i
                elif held[s] and since[s] is not None and i - since[s] < days:
                    out[s] = CAP
                else:
                    out[s] = 0.
            return out
        return p
    def weekly(thr):
        def p(i, held):
            if (i - lo) % 5: return None
            return {s: CAP if sc5[s][i] > thr else 0. for s in syms}
        return p
    def tranches(thr):
        def p(i, held):
            return {s: CAP * np.mean([sc5[s][j] > thr for j in range(max(lo, i - 4), i + 1)]) for s in syms}
        return p
    def weekly_hyst(enter, exit_):
        h = hysteresis(enter, exit_, sc5)
        return lambda i, held: None if (i - lo) % 5 else h(i, held)

    runs = {
        'current':        (current, 'topup', 0.),
        'buyhold':        (buyhold_first, 'topup', 0.),
        'core_daily':     (core_daily, 'topup', 0.),
        'tilt_k0.5':      (tilt(0.5), 'rebalance', 0.),
        'tilt_k1':        (tilt(1.0), 'rebalance', 0.),
        'stepout_5bp':    (step_out(0.0005), 'topup', 0.),
        'stepout_10bp':   (step_out(0.001), 'topup', 0.),
        'hyst_10/0':      (hysteresis(0.001, 0.0), 'topup', 0.),
        'hyst_10/5':      (hysteresis(0.001, 0.0005), 'topup', 0.),
        'hyst_10/-5':     (hysteresis(0.001, -0.0005), 'topup', 0.),
        'minhold5':       (min_hold(5), 'topup', 0.),
        'band5pp':        (current, 'topup', 0.05),
        'h5_weekly':      (weekly(0.005), 'rebalance', 0.),
        'h5_tranche':     (tranches(0.005), 'rebalance', 0.),
        'h5_weekly_hyst': (weekly_hyst(0.005, 0.0), 'rebalance', 0.),
    }
    res = {}
    for name, (pol, mode, band) in runs.items():
        curve, to, inv = simulate(al, lo, hi, pol, mode, band)
        res[name] = {'curve': curve, **wf.stats(curve, to, inv)}
        res[name]['blocks'] = [float(curve[t1 - lo] / curve[t0 - lo] - 1) for t0, t1 in blocks]

    # Sanity: 'current' must reproduce research_walkforward.py's simulator exactly
    ref, _, _ = wf.simulate('current', al, sc1, lo, hi)
    assert np.allclose(ref, res['current']['curve']), 'current does not match research_walkforward'

    r = {k: v['curve'][1:] / v['curve'][:-1] - 1 for k, v in res.items()}
    rb = r['buyhold']
    report = {'oos_sessions': hi - lo, 'oos_range': [dates[lo], dates[hi + 1]], 'blocks': len(blocks),
              'h5_score_std_mean': float(np.mean(list(sd5.values()))), 'h1_score_std_mean': float(np.mean(list(sd1.values()))),
              'strategies': {}}
    for name, v in res.items():
        beta = float(np.cov(r[name], rb)[0, 1] / rb.var())
        alpha = float((r[name].mean() - beta * rb.mean()) * 252)
        report['strategies'][name] = {k: v[k] for k in ('total', 'ann', 'vol', 'sharpe', 'maxdd', 'turnover', 'invested')}
        report['strategies'][name].update({
            'vs_buyhold_total': v['total'] - res['buyhold']['total'], 'beta': beta, 'alpha_ann': alpha,
            'blocks_beat_current': int(sum(a > b for a, b in zip(v['blocks'], res['current']['blocks']))),
            'blocks_beat_buyhold': int(sum(a > b for a, b in zip(v['blocks'], res['buyhold']['blocks']))),
            'p_beats_current': wf.block_bootstrap(r[name] - r['current']),
            'p_beats_buyhold': wf.block_bootstrap(r[name] - rb)})
    (out_dir / 'research_returns.json').write_text(json.dumps(report, indent=2))
    print(f"OOS {hi - lo} sessions ({dates[lo][:10]} to {dates[hi + 1][:10]}), {len(blocks)} blocks; "
          f"mean in-sample score std h1 {report['h1_score_std_mean']*1e4:.1f}bp h5 {report['h5_score_std_mean']*1e4:.1f}bp")
    print(f"{'strategy':15} {'total':>7} {'ann':>6} {'vol':>5} {'shrp':>5} {'maxDD':>6} {'turn':>5} {'inv':>4} {'vsBH':>7} {'beta':>5} {'alpha':>6} {'>cur':>5} {'>BH':>5} {'P>cur':>5} {'P>BH':>5}")
    for name, v in report['strategies'].items():
        print(f"{name:15} {v['total']*100:+6.1f}% {v['ann']*100:+5.1f}% {v['vol']*100:4.1f}% {v['sharpe']:5.2f} {v['maxdd']*100:+5.1f}% {v['turnover']:5.0f} {v['invested']*100:3.0f}% "
              f"{v['vs_buyhold_total']*100:+6.1f}% {v['beta']:5.2f} {v['alpha_ann']*100:+5.1f}% {v['blocks_beat_current']:2d}/{len(blocks)} {v['blocks_beat_buyhold']:2d}/{len(blocks)} "
              f"{v['p_beats_current']:5.2f} {v['p_beats_buyhold']:5.2f}")


if __name__ == '__main__':
    main()
