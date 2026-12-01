# Trading Lab: final findings

The lab ran live on paper money from **2026-10-12 to 2026-11-30** (35 US stock sessions, 7 weeks of 24/7 crypto and market-making simulation) and was shut down on 2026-11-30. This is the closing write-up. The final data snapshot, with account identifiers scrubbed, is attached to the [`final-data` release](../../releases/tag/final-data).

**The question:** does an active trading bot beat a same-policy random picker, live, after costs?

**The answer: no.** Nothing beat its own random yardstick by more than luck, live or in research.

## Stocks ($100,000 paper account, 35 sessions)

| Book | Return | vs its same-policy random |
|---|---|---|
| **Live bot** (ridge model, 15-minute slots, top 5 long) | **−6.7%** | −4.9 bp/day; beat random 17/35 sessions; sign-flip p = 0.43 |
| Random picks (yardstick) | −5.1% | |
| Hold SPY | −5.8% | |
| Patient (hourly, high threshold) | −5.8% | −9.4 bp/day; 7/34 sessions; p = 0.19 |
| Swing (multi-day holds) | −2.9% | +5.2 bp/day; 17/34 sessions; p = 0.70 (noise) |
| Pairs | −1.0% | WAIT: needs ~100 more sessions |
| Challenger (nightly retrain) | −9.3% | REJECT |
| Challenger + calendar | −8.6% | REJECT |
| Most-active scan | −14.2% | REJECT |
| Shorts only | −17.8% | REJECT |
| Buy the dip | −20.2% | REJECT |
| Top-2 momentum | −20.2% | REJECT |
| YOLO (2x long/short) | −61.3% | REJECT |

- **Costs were not the problem.** 1,363 live fills cost **+1.7 bp per side** against the expected price (+1.5 bp vs quote mid), cheaper than the 5 bp the research assumed. 19% of orders filled only partly, 5% not at all, and 59% needed a re-price. The median fill took 0.9 s.
- **The model just doesn't pick better than random.** Its validation information coefficient was 0.0009. Live, it trailed its random twin.
- **Promotion judge** (Holm-corrected across 10 challengers, beta-adjusted, robust to dropping the best two days): 8 REJECT, 2 WAIT (pairs, swing), 0 PROMOTE. The live model was never replaced.
- The market fell over the period (SPY −5.8%), so every long-only book lost money in absolute terms.

## Crypto ($1,000,000 paper account)

| Book | Return | Fees paid |
|---|---|---|
| Slow breakout (the only real-order book) | 0.00% (never filled, see below) | 0 |
| Random picks | −16.2% | 32k |
| Hold BTC | −26.8% | 3k |
| Hold all 13 | −32.4% | 4k |
| Mean reversion | −57.4% | 304k |
| Trend 4h | −81.1% | 1.17M |
| Buy the dip | −99.99% | 894k |
| Fast momentum | −100% | 1.15M |
| Random (fast) | −100% | 968k |

- **At retail crypto fees, turnover is fatal.** Each fast book paid about its whole starting capital in fees. The slow random picker lost less than buying and holding.
- **Bug: the real crypto bot never traded.** Slow breakout signaled 26 times (BTC, ETH, SOL, XRP, UNI, LTC, LINK, BCH) and Alpaca refused every buy with HTTP 403. The account was healthy (active, crypto enabled, $1M cash), and none of the orders ever reached it. The likely cause is size: each buy was a third of the account (~$333k), above the $200k per-order crypto cap in Alpaca's older docs. The bot kept only the status code (`src/main.rs`, `Broker/data HTTP {status}`), so the broker's reason was never recorded. Lessons: log the broker's error body, and split orders below venue caps.

## Market-making simulations (no account, no orders)

All-time results on live Kraken/Coinbase BTC, IEX stock and Alpaca option data:

| Simulator | All-time P&L | Note |
|---|---|---|
| CITADEL (retail crypto wholesaler) | +$1.98M | Customers pay a ~1% app spread; wins on every fill |
| CITADEL + learned fair value | +$2.02M | Fair-value model adds ~2% |
| FANTASY (first in every queue) | +$0.30M | Impossible queue position |
| REALISTIC Kraken maker, 1µs, no fees | −$0.08M | Adverse selection exceeds spread captured |
| REALISTIC Kraken maker, 1ms | −$0.60M | |
| REALISTIC Kraken maker, 40ms | −$1.12M | |
| CITADEL · US stocks (vs 3 rival wholesalers) | ~−$39k/day | Captures 1.3¢/share, but −1.9¢/share net after mark-to-market and hedging |
| CITADEL · options | −$398M | **Broken:** carried ~$114M of unhedged delta; the hedger is buggy, so this number says nothing about markets |

- **The edge in retail market making is the customer's spread, not speed.** A plain exchange maker loses at every latency tier, because getting picked off by informed flow costs more than the spread earns.
- The Kraken order-book backtest (`python/mm_backtest.py`) never ran on the full recording. An early run showed adverse selection exceeding the spread at retail fees.

## Research (offline, before and during the live run)

The bar everywhere: profitable after costs in both validation and test, ahead of its own same-policy random in both, significant on test, and enough trades. **Nothing passed.**

- Intraday ridge: beats random before costs, loses after.
- Calendar features: improve it, still lose after costs.
- Trading less: the biggest lever, but the best config (p 0.22) still fails. It ran live as Patient and lost.
- Swing holds: a three-year walk-forward shrinks the edge to +1.7 bp/day (p 0.12), all of it after mid-2025, and +1.0 bp/day (p 0.25) after beta.
- Wider universe (30 → 149 names): the lead over random comes from trading less, not better picks.
- Idea lab: 9 new features, none passed.
- Pairs (cointegration), intraday shorts (gap fade, relative strength, VWAP fade), breakout, stocks-in-play, LightGBM and every crypto strategy failed.

## Lessons

1. **Always race a same-policy random book.** Without it, any of these books could have been explained away by the market falling. With it, the absence of skill was obvious within weeks.
2. **Costs and turnover decide crypto.** In stocks, measured costs were lower than assumed and the model still lost.
3. **Small live samples can't confirm small edges.** The promotion judge estimated hundreds of sessions to detect Swing's apparent edge.
4. **Log the broker's error bodies and test order sizing against venue limits.** One missing log line hid a bot that never traded for 7 weeks.
5. **Verify simulators with conservation checks on risk, not just P&L.** The options sim's P&L attribution summed correctly while its hedge was wrong.

## Infrastructure as shut down

- One Fly.io machine (`shared-cpu-1x`, 256MB) ran the whole lab for about $3/month. It was stopped on 2026-11-30.
- Both Alpaca accounts were paper only; no real money was involved at any point.
- Local download caches (`data/`) are gitignored and can be re-created with `python/research_data.py fetch`.
