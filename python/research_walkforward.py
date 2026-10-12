"""Offline research: walk-forward comparison of position sizing for the ridge model.

Expanding-window retrain every BLOCK sessions, out-of-sample scores only, then the
same execution conventions as lab.evaluate (signal after close t, trade next open,
10 bp each way, long only, max 20% per symbol, top-up only while a target is held).
Does not touch models/, data/ or the live service.
"""
import json, pathlib, sys
import numpy as np
sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import lab

START, BLOCK, COST, CAP = 500, 63, 0.001, 0.2


def aligned_bars(path):
    obj = lab.load(path); bars = obj['bars']
    dates = sorted(set.intersection(*[set(b['t'] for b in v) for v in bars.values()]))
    return dates, {s: [{b['t']: b for b in v}[d] for d in dates] for s, v in sorted(bars.items())}


def walk_forward_scores(al, n):
    symbols = list(al)
    samples = {s: {i: (x, y) for i, x, y in lab.samples(al[s])} for s in symbols}
    scores = {s: {} for s in symbols}; blocks = []
    for t0 in range(START, n - 2, BLOCK):
        t1 = min(t0 + BLOCK, n - 2)
        rows = [(i, x, y) for s in symbols for i, (x, y) in samples[s].items() if i + 2 < t0]  # label exit before block
        model = lab.fit(rows)
        for s in symbols:
            for i in range(t0, t1):
                if i in samples[s]: scores[s][i] = lab.score(model, samples[s][i][0])
        blocks.append((t0, t1))
    return scores, blocks


def targets_for(name, al, scores, i, first):
    syms = list(al); sc = {s: scores[s][i] for s in syms}
    ranked = sorted(syms, key=lambda s: -sc[s])
    if name == 'current': return {s: CAP if sc[s] > 0.001 else 0. for s in syms}
    if name.startswith('top'):
        k = int(name[3]); uncond = name.endswith('any')
        return {s: CAP if s in ranked[:k] and (uncond or sc[s] > 0) else 0. for s in syms}
    if name == 'scaled': return {s: CAP * float(np.clip(sc[s] / 0.0015, 0, 1)) for s in syms}
    if name == 'trend': return {s: CAP if al[s][i]['c'] > np.mean([b['c'] for b in al[s][i - 19:i + 1]]) else 0. for s in syms}
    if name == 'buyhold': return {s: CAP for s in syms} if first else None
    raise ValueError(name)


def simulate(name, al, scores, lo, hi):
    syms = list(al); cash = 10000.; qty = {s: 0. for s in syms}; curve = [cash]; turnover = 0.; invested = []
    for i in range(lo, hi):
        tg = targets_for(name, al, scores, i, i == lo)
        px = {s: al[s][i + 1]['o'] for s in syms}
        if tg:
            eq = cash + sum(qty[s] * px[s] for s in syms)
            desired = {s: eq * tg[s] / (px[s] * (1 + COST)) for s in syms}
            for side in ('sell', 'buy'):
                for s in syms:
                    d = desired[s] - qty[s]; d = max(0., d) if tg[s] > 0 else d
                    if side == 'sell' and d < 0:
                        cash += -d * px[s] * (1 - COST); turnover += -d * px[s] / 10000; qty[s] += d
                    if side == 'buy' and d > 0:
                        q = min(d, cash / (px[s] * (1 + COST))); cash -= q * px[s] * (1 + COST); qty[s] += q; turnover += q * px[s] / 10000
        eq_open = cash + sum(qty[s] * px[s] for s in syms)
        invested.append(1 - cash / eq_open if eq_open else 0)
        curve.append(cash + sum(qty[s] * al[s][i + 2]['o'] for s in syms))
    return np.array(curve), turnover, float(np.mean(invested))


def stats(curve, turnover, inv):
    r = curve[1:] / curve[:-1] - 1; yrs = len(r) / 252
    peak = np.maximum.accumulate(curve); dd = (curve / peak - 1).min()
    return {'total': curve[-1] / curve[0] - 1, 'ann': (curve[-1] / curve[0]) ** (1 / yrs) - 1, 'vol': r.std() * np.sqrt(252),
            'sharpe': r.mean() / r.std() * np.sqrt(252) if r.std() else 0., 'maxdd': dd, 'turnover': turnover, 'invested': inv}


def block_bootstrap(diff, reps=2000, L=20, seed=0):
    rng = np.random.default_rng(seed); n = len(diff); out = []
    for _ in range(reps):
        idx = np.concatenate([np.arange(st, st + L) % n for st in rng.integers(0, n, n // L + 1)])[:n]
        out.append(diff[idx].mean())
    return float((np.array(out) > 0).mean())


def main():
    root = pathlib.Path(__file__).resolve().parents[1]
    out_dir = pathlib.Path(sys.argv[1]) if len(sys.argv) > 1 else root / 'data'
    dates, al = aligned_bars(root / 'data/history.json'); n = len(dates)
    scores, blocks = walk_forward_scores(al, n)
    lo, hi = blocks[0][0], blocks[-1][1]

    # Pooled walk-forward rank IC of score vs next-session open-to-open return
    sc, y = [], []
    for s in al:
        for i, x, yy in lab.samples(al[s]):
            if lo <= i < hi: sc.append(scores[s][i]); y.append(yy)
    rk = lambda z: np.argsort(np.argsort(z))
    ic = float(np.corrcoef(rk(np.array(sc)), rk(np.array(y)))[0, 1])

    main_set = ['current', 'top2', 'top2any', 'scaled', 'trend', 'buyhold']
    sens = ['top1', 'top3']
    res = {}
    for name in main_set + sens:
        curve, to, inv = simulate(name, al, scores, lo, hi)
        res[name] = {'curve': curve, **stats(curve, to, inv)}
    # Per-block returns from the full-period curves (curve index k = after decision lo+k-1)
    for name in res:
        c = res[name]['curve']
        res[name]['blocks'] = [float(c[t1 - lo] / c[t0 - lo] - 1) for t0, t1 in blocks]
    r = {k: v['curve'][1:] / v['curve'][:-1] - 1 for k, v in res.items()}
    report = {'oos_sessions': hi - lo, 'oos_range': [dates[lo], dates[hi + 1]], 'blocks': len(blocks), 'rank_ic': ic, 'strategies': {}}
    for name, v in res.items():
        report['strategies'][name] = {k: v[k] for k in ('total', 'ann', 'vol', 'sharpe', 'maxdd', 'turnover', 'invested')}
        report['strategies'][name]['blocks_beat_current'] = int(sum(a > b for a, b in zip(v['blocks'], res['current']['blocks'])))
        report['strategies'][name]['blocks_beat_buyhold'] = int(sum(a > b for a, b in zip(v['blocks'], res['buyhold']['blocks'])))
        report['strategies'][name]['p_beats_current'] = block_bootstrap(r[name] - r['current'])
        report['strategies'][name]['p_beats_buyhold'] = block_bootstrap(r[name] - r['buyhold'])
        report['strategies'][name]['sensitivity_only'] = name in sens
    (out_dir / 'walkforward.json').write_text(json.dumps(report, indent=2))
    print(f"OOS sessions {hi - lo} ({dates[lo][:10]} to {dates[hi + 1][:10]}), {len(blocks)} blocks of {BLOCK}, walk-forward rank IC {ic:+.3f}")
    print(f"{'strategy':10} {'total':>8} {'ann':>7} {'vol':>6} {'sharpe':>6} {'maxDD':>7} {'turn':>6} {'inv':>5} {'>cur':>5} {'>B&H':>5} {'P>cur':>6} {'P>B&H':>6}")
    for name, v in report['strategies'].items():
        print(f"{name + ('*' if v['sensitivity_only'] else ''):10} {v['total']*100:+7.1f}% {v['ann']*100:+6.1f}% {v['vol']*100:5.1f}% {v['sharpe']:6.2f} {v['maxdd']*100:+6.1f}% {v['turnover']:6.1f} {v['invested']*100:4.0f}% "
              f"{v['blocks_beat_current']:2d}/{len(blocks)} {v['blocks_beat_buyhold']:2d}/{len(blocks)} {v['p_beats_current']:6.2f} {v['p_beats_buyhold']:6.2f}")


if __name__ == '__main__':
    main()
