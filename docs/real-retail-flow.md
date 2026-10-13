# Real retail flow for the `citadel_us` wholesaler (integration spec)

Research only, paper only. This document says how `src/wholesale.rs` could swap its synthetic customer orders for
**real retail prints** taken from Alpaca's delayed SIP feed, and how it could score each one with the danger model
trained in `python/retail_toxicity.py`. Nothing in `src/` or `dashboard/` was changed for this. The measurements below
come from data pulled on 2026-10-13 (sessions 2026-10-06 to 2026-10-12).

Code:
- `python/retail_flow.py`: download, identify and sign prints (BJZZ and BHJOS), plus stats and markouts
- `python/retail_toxicity.py`: features, walk-forward evaluation and JSON export
- `python/gen_retail_tox_fixture.py`: parity cases for a Rust port
- `tests/test_retail_flow.py`: tests on synthetic data
- `tests/fixtures/retail_toxicity_cases.json`: the model plus 40 rows with expected outputs, so Rust can check it matches

## 1. Data access (measured)

| | Result |
|---|---|
| Feed | `feed=sip` works on our key for `/v2/stocks/trades` and `/v2/stocks/quotes`, historical only |
| Delay | The cutoff is exactly **900 s**. A request with `end = now-902s` returns 200. A request with `end = now-898s` returns 403 `subscription does not permit querying recent SIP data`. Leaving out `end` is fine when `start` is older than 15 min. `start` inside the window also gets 403. `/v2/stocks/trades/latest?feed=sip` gets 403. |
| Rate limit | `X-Ratelimit-Limit: 200` per minute for the **whole key**. That budget is shared with the live bot and every local script. On 2026-10-13 from about 07:00 to 07:15 UTC, other local research fetchers drove `X-Ratelimit-Remaining` to 0 and caused 429s. |
| Trade fields | `t` (RFC3339 in ns), `p`, `s`, `x` (exchange code, **`D` = FINRA TRF/ADF**), `c` (conditions, e.g. `" "`, `"I"` odd lot, `"4"` derivatively priced, `"T"` extended hours), `i`, `z` (tape) |
| Quote fields | NBBO: `bp/bs/bx`, `ap/as/ax`, `c`, `t`, `z`. Bid and ask often come from different venues, so this is the consolidated best, not one venue's quote. |
| Paging | `limit` max 10000. Several symbols per request work (`symbols=SPY,QQQ,AAPL`) and share one page budget. |

Pulled for this study (5,800 requests at no more than 60 per minute, finished by 09:00 UTC):
- **Windowed set** (`data/retail/`, 43 MB, 125 files): 23 symbols × 5 sessions, four 30-minute windows per day (09:30, 11:30, 13:30, 15:30 ET), plus SPY/QQQ in two windows. Totals: 14.7M trades and 28.3M quotes, reduced to 4.2M sub-penny TRF candidates, each with its fill-time NBBO and 1/5/30/60/300 s midpoints. The other five heavy ETFs (IWM, DIA, XLK, XLC, XLI) have no quotes because their quote streams are too large.
- **Full-day set** (`data/retail_full/`, 18 MB): trades only for all 30 symbols on 2026-10-12. That is 8.0M prints and 2.9M candidates, signed with BJZZ, used for stats and time-of-day.
- Raw JSON would be about 6 GB. Each symbol-session is reduced in memory to one compressed npz.

## 2. Identifying retail prints

- **BJZZ.** Boehmer, Jones, Zhang & Zhang (2021), *JF* 76(5), doi:10.1111/jofi.13033. It takes TRF prints (`x == "D"`) and computes Z = 100·mod(p, 0.01). Z in (0, 0.4) is a retail sell. Z in (0.6, 1) is a retail buy. Round-penny prints and Z in [0.4, 0.6] are not classified.
- **BHJOS.** Barber, Huang, Jorion, Odean & Schwarz (2024), *JF* 79(4), doi:10.1111/jofi.13334. It uses the same candidates but signs them against the NBBO midpoint. Above 60% of the spread is a buy, below 40% is a sell, and the band in between is left unsigned.
- **What BHJOS found** from about 85k real retail trades: BJZZ flags only about 35% of retail trades and mis-signs about 28% of the ones it flags. The midpoint sign cuts that error to about 5% without changing identification.
- **Our extra filter:** only regular and odd-lot conditions (`" "`, `"@"`, `"I"`) count. This drops derivatively priced (`4`) sub-penny prints, which are not retail.
- **On our data:** BJZZ and BHJOS disagree on 11-58% of jointly signed prints in single stocks (AAPL 0.48, GOOGL 0.58, TSLA 0.58, NVDA 0.11), and on 2-21% in ETFs. That fits BHJOS's point that BJZZ breaks down where spreads are wider than a penny.

## 3. Retail flow stats

Rates are BHJOS-signed prints per covered minute, from the windowed set. Shares of volume are relative to all regular-session shares. Volume share is a **lower bound**: BHJOS show the sub-penny method sees only about 35% of retail.

| | retail prints/min | retail % of volume | TRF % of volume | odd lots | median size |
|---|---|---|---|---|---|
| NVDA | 1596 | 13.1% | 48% | 96% | 1 sh |
| TSLA | 656 | 13.2% | 54% | 91% | 1 |
| AAPL | 403 | 8.2% | 43% | 92% | 1 |
| GOOGL | 365 | 8.2% | 46% | 94% | 1 |
| MSFT | 250 | 7.4% | 44% | 93% | 1 |
| SPY | 191 | 5.9% | 36% | 81% | 1 |
| QQQ | 203 | 6.8% | 39% | 81% | 1 |
| LLY / COST / UNH | 30-45 | 5-8% | 46-49% | 86-96% | 1 |
| sector ETFs (XLB…XLY) | 4-20 | 1.5-4.7% | 25-41% | 70-89% | 3-20 |

- **Sizes.** In single stocks, p90 is 10-100 shares and p99 is 100-1000. ETFs run larger, with p99 1,000-8,000.
- **Imbalance.** Five-day buy/sell imbalance (shares) is about 0 in single stocks (within ±0.07). It is larger in ETFs (XLE +0.33, XLF +0.25, XLRE −0.14).
- **Time of day.** It is U-shaped for most names, especially ETFs, whose last 30 minutes run 1.5-3.7× the daily average. NVDA, TSLA, GOOGL, QQQ and AAPL instead peak at 10:00-12:00 ET (2-3× average) and fall to 0.1-0.3× after 13:30. This shows up on every day we pulled. The 11:30 window is heavily buy-skewed in sub-penny prints. One possible cause is batched fractional or recurring-investment programs; we have not checked that.
- **Outside the NBBO.** 1-13% of signed prints fall outside the prevailing NBBO (NVDA 12.8%). That points to timestamp differences between TRF reports and quotes. These prints are excluded from the markouts and the model.

## 4. Real markouts (wholesaler side)

Wholesaler markout = sign × (p − mid_h), where sign is the retail side; we take the other side of the trade. It is reported in bps of mid₀, equal-weighted per print, for prints at or inside the NBBO. **Rule 605 realized spread = 2 × markout.**

| BHJOS sign (2.40M prints) | eff. half-spread | 1 s | 5 s | 30 s | 60 s | 5 min |
|---|---|---|---|---|---|---|
| all | 0.64 | 0.62 | 0.61 | 0.56 | 0.55 | 0.31 |
| odd lot (<100) | 0.64 | 0.62 | 0.61 | 0.56 | 0.54 | 0.30 |
| 100-499 | 0.76 | 0.66 | 0.62 | 0.60 | 0.56 | 0.42 |
| 500-1999 | 0.81 | 0.71 | 0.69 | 0.78 | 0.80 | 0.44 |
| 2000-4999 | 0.80 | 0.63 | 0.62 | 0.60 | 0.81 | 0.75 |
| ≥5000 | 0.90 | 0.56 | 0.59 | 0.74 | 0.85 | 1.33 |
| 09:30-10:00 | 1.11 | 1.07 | 1.08 | 1.05 | 1.09 | 0.88 |
| 11:30-12:00 | 0.46 | 0.45 | 0.44 | 0.38 | 0.33 | 0.03 |
| 13:30-14:00 | 0.61 | 0.57 | 0.55 | 0.49 | 0.49 | 0.60 |
| 15:30-16:00 | 0.41 | 0.38 | 0.36 | 0.33 | 0.32 | 0.13 |

- **By symbol, 60 s:** SPY 0.05, QQQ 0.22, NVDA 0.38, AAPL 0.62, TSLA 0.06 (−1.09 at 5 min), META 1.08, AMD 1.32, UNH 1.92, LLY 3.27. Wide-spread and high-priced names earn the most per print.
- **Adverse selection is small at every horizon up to 60 s.** Markouts fall only from 0.62 bps at 1 s to 0.55 at 60 s. Most of the decay comes at 5 minutes. Retail flow in these mega-caps is close to uninformed at short horizons.
- **The two signing methods bracket the true numbers.** BHJOS signs by price versus mid, so the captured edge is ≥ 10% of the spread by construction, which biases effective spread up. BJZZ mis-signs, which pushes edges toward zero: it gives 0.18 bps effective, 0.19 bps at 60 s and 0.30 bps at 5 min.
- **Implied realized spread (605 definition).** About 1.1 bps at 60 s and about 0.6 bps at 5 min with BHJOS. With BJZZ it is about 0.4 and 0.6 bps.

### Published 605 comparison

- **Dyhrberg, Shkilko & Werner, "The Retail Execution Quality Landscape"** (2022 working paper; [AEA 2024 program](https://www.aeaweb.org/conference/2024/program/paper/5Gtsa7ra)). Rule 605 data for 2019-2022, eight largest wholesalers, all stocks equal-weighted, mostly small caps:
  - wholesaler realized spread at the 605 5-minute horizon: **16.36 bps** (exchanges −1.42)
  - price impact: 36.80 bps (exchanges 52.73)
  - effective-to-quoted ratio: 0.76
  - in **S&P 500 stocks**, wholesaler realized spreads are only **+1.91 bps** above exchanges'
  - the top two wholesalers execute about 70% of wholesaler marketable flow
- **Our result fits that S&P 500 picture.** Our universe is mega-cap. A 5-minute realized spread of about 0.6 bps (BHJOS) is in the low single digits. The 16 bps figure is not comparable because small caps dominate it.
- **Amended Rule 605.** Under the 2024 amendments, summary reports carry realized spread at **15 s and 1 min** ([SEC press release 2024-32](https://www.sec.gov/newsroom/press-releases/2024-32)). Citadel's own 605 files are linked from [its Rule 605/606 page](https://www.citadelsecurities.com/rule-605-606-statements/), but that page refused automated download (HTTP 403), so we have **no Citadel-specific figure**. Another agent is collecting them, and its numbers should replace this paragraph.
- **PFOF for context.** Q1 2025 broker 606 data shows about $0.0019/share for market orders and $0.0067/share for marketable limits ([Global Trading](https://www.globaltrading.net/?p=38554)).

## 5. Danger model (`models/retail-toxicity.json`, numpy, linear)

**Setup.**
- Rows: BHJOS-signed prints at or inside the NBBO, up to 40k per symbol-session. That gives 1.62M rows, 25 symbols, 5 sessions.
- Walk-forward by day, expanding: train on all earlier days, test on the next one. That gives 3 out-of-sample days.
- Two linear heads: a ridge on the signed midpoint move ("move") and a logistic on P(markout < −X bps at +h) ("danger").

**Main results.** Pooled out-of-sample over the 3 test days, 0.96M rows.

| target | fold AUCs | pooled AUC | stumps AUC | reading |
|---|---|---|---|---|
| P(markout_30s < −5 bp), **exported** | 0.763 / 0.753 / 0.769 | **0.762** | 0.773 | adverse rate by decile 2.0% → 32.4% |
| P(markout_60s < −5 bp) | 0.715 / 0.696 / 0.715 | 0.708 | 0.713 | |
| P(markout_60s < 0) | 0.512 / 0.519 / 0.556 | 0.529 | 0.531 | "this fill loses money": near coin-flip |
| P(markout_5s < −5 bp) | | 0.851 | | |
| move ridge (signed mid move, 30-60 s), Spearman IC | −0.04 to +0.03 | | | no directional signal |

**What the danger score means.** It ranks **tail risk, not adverse selection**.
- One feature, log 5-minute realized volatility, already scores an AUC of 0.773 on the 30 s / 5 bp target and 0.717 on the 60 s target. Spread (0.67) and fill-price edge (0.64) come next.
- The direction features are all near 0.5: size, momentum, quote imbalance and recent retail imbalance.
- Mean markout **rises** with the danger decile: from +0.40 bps (safest) to +1.40 bps (most dangerous). Dangerous prints are high-variance, wide-spread fills with positive expected value.
- So routing the top danger decile would give up expected profit. The score belongs in **risk control**: inventory limits, hedge urgency, the size of the price-improvement cut. It should not drive a route/internalize EV rule.
- The 60 s "loses money" target (AUC 0.53) confirms there is almost nothing predictable about direction.

**Export format.**
- Fields: `features`, `mean`, `std`, `clip` (5), `danger.coef` (bias + 15) and `move.coef` (bias + 14).
- Also: `horizon_s` 30, `adverse_bps` 5, `ewma_n` 500, `etfs`, `version`, `dataset_range` and `oos`.
- About 3.7 KB, 30 multiply-adds per print.
- Inference: z = clip((x−mean)/std, ±5); danger = σ(c₀ + c·z); move_bps = m₀ + m·z[move features].
- `models/` is gitignored, like `day-active.json`. Regenerate it with `.venv/bin/python python/retail_toxicity.py`, whose defaults are 30 s and 5 bp. A committed copy is inside `tests/fixtures/retail_toxicity_cases.json`.

## 6. Live integration in `src/wholesale.rs` (proposed)

### Clock

Run the wholesaler **905 s behind live**: `delay = 905` instead of 12. Every poll asks for trades in `[cursor, now − 905 s)` and keeps a cursor at the last `t` it saw. The simulator's quote history must cover the same past, so `KEEP_MS` goes from 200 s to at least (905 + 300 + 60) s ≈ 1,270 s.

### Poll loop (every 10 s, one task)

1. Trades: `GET /v2/stocks/trades?symbols=<all 30>&start=<cursor>&end=<now-905s>&feed=sip&limit=10000&sort=asc`, following `next_page_token`.
   - Average load is 3.4k prints per 10 s, which is 1 page (measured on 2026-10-12, 30 symbols).
   - p95 is 6k (1 page). The opening minute peaks at 36k per 10 s (4 pages).
2. NBBO, one of two modes:
   - **Mode A (cheap, default).** Use the IEX quotes the bot already streams, kept for about 21 min, with the existing `Name::at()` NBBO proxy at the print's timestamp. No extra requests. The cost is that IEX quotes are wider than the NBBO and the proxy is approximate, so `log_spread_bps` and `signed_qimb` drift from training. Before scoring with the model in Mode A, recompute `mean`/`std` on Mode-A features or retrain on them.
   - **Mode B (faithful).** Also poll `GET /v2/stocks/quotes?symbols=<names>&start=<qcursor>&end=<now-905s>&feed=sip&limit=10000`. Measured on the 23 lighter names, quotes run about 680/s during active windows, close to 1,500/s with SPY/QQQ/IWM/XLK/XLC. Keep only a per-name 1-second NBBO grid (last bid/ask/sizes per second) and the latest quote. Do not keep raw quotes.
3. For each trade in time order:
   - keep it if `x == "D"`, its conditions are a subset of `{" ", "@", "I"}`, and the price is sub-penny (`Z = round(round(p·100, 6) mod 1, 6) > 0`)
   - sign it with BHJOS against the prevailing NBBO, dropping the 40-60% band, or with BJZZ if Mode A has no usable quote
   - drop prints outside the NBBO
4. Each signed print becomes an `Order` with:
   - `buy` = retail side, `qty = s`
   - `limit: None`, since prints are executions and we cannot tell market orders from marketable limits
   - `broker` drawn by share, or a single "REAL FLOW" broker
   - `acct = -1`, because there are no account ids
   - `sharp/informed = false`; ground truth is unknown, so markouts are the only score
5. **Subsample.** `real_share = 0.35` keeps a random 35% of prints, as a stand-in for Citadel's share of all wholesaler flow. At the measured rate of about 75 signed prints/s for the universe (BJZZ, 2026-10-12), that is about 26 orders/s. Seed it so runs are deterministic.
6. `decide()`: keep the existing fair-value and price-improvement logic, but replace `p_sharp` with the model.
   - `danger` sets risk instead of routing. Suggested: route when `danger` is in the top decile of training scores (about 32% adverse rate) and the name's inventory utilisation is above 0.8. Otherwise internalize, shrinking price improvement by `k·danger`.
   - `move_bps` can tilt fair value, but its out-of-sample IC is about 0, so give it weight 0 until it shows otherwise.

### Features Rust must compute, per print, in `FEATURES` order (past-only)

| feature | definition |
|---|---|
| `log_size` | ln(max(s, 1)) |
| `rel_size` | ln(max(s,1)) − EWMA of ln(size) over the name's **previous** signed retail prints. α = 2/(ewma_n+1), ewma_n = 500. The EWMA starts at the session's first print (that print sees itself). Reset each session. |
| `odd_lot` | 1 if conditions contain `I`, else 0 |
| `log_spread_bps` | ln(1 + 10⁴·(ask−bid)/mid₀) at the prevailing NBBO, i.e. the last quote with t_q ≤ t |
| `signed_qimb` | sign·(bsz − asz)/(bsz + asz) |
| `log_rv_5m_bps` | ln(1 + 10⁴·sqrt(Σ r²)). r = 1 s log returns of the NBBO-mid grid over the 300 seconds ending at the last *complete* second before the print. Grid value = NBBO at the end of each second. |
| `signed_mom_30s_bps` | sign·10⁴·(mid₀ / gridmid[j−30] − 1), with j the last complete second |
| `signed_mom_5m_bps` | same with j−300 (skip the print if the grid lacks it) |
| `signed_rimb_60s` | sign · Σ(sign·s) / Σ s over the name's signed retail prints in (t−60 s, t), excluding this one. 0 if none. |
| `log_rate_60s` | ln(1 + count of those prints) |
| `tod` | (t − open)/(close − open) |
| `open_15m`, `close_15m` | tod < 15/390, tod > 375/390 |
| `is_etf` | 1 for SPY QQQ IWM DIA and the XL* names (list in `etfs`) |
| `edge_bps` | sign·10⁴·(px − mid₀)/mid₀, where px is **our** proposed fill price. In training it was the real wholesaler's price. |

Per-name state: a 300-entry ring of 1-second mids, a 60 s deque of (t, signed size), and one EWMA float. That is about 10 KB per name.

### Memory and bandwidth on the Fly machine (256 MB, about 150 MB free)

| item | Mode A | Mode B |
|---|---|---|
| requests/min (avg / open peak) | 6 / 24 | +9 / about 40, so 15 / 65 |
| inbound bytes/day (JSON, about 110 B/trade, 117 B/quote) | about 0.9 GB | +about 4 GB |
| transient per poll | one 10k-trade page: 1.1 MB raw. Parse into typed structs, not `serde_json::Value` (about 5-8× bloat). Under 3 MB. | + one quote page, under 3 MB |
| steady state | IEX hist at 1,270 s × 4 buckets/s × 30 names about 6 MB; feature rings about 0.3 MB; pending markouts (26/s × 300 s ≈ 8k × about 100 B) about 1 MB | + 1 s NBBO grid 30 × 1,270 × 32 B about 1.2 MB |
| total added RSS | about 10 MB | about 15 MB |

**Rate-limit budget.** The key allows 200 requests/min across the stock bot (IEX websocket plus REST bars, snapshots and latest), the crypto bot and any local scripts.
- Mode A stays under 25/min even at the open. Mode B stays under 65/min.
- Cap the poller at **40 requests/min**: at most 4 pages per poll.
- Back off on 429, and whenever `X-Ratelimit-Remaining < 40`, wait until reset.
- If the poller falls more than 60 s behind, **skip ahead** and log the gap. Do not burst to catch up. Today's measurement shows other users can drain the budget to 0 for 15+ minutes.
- In Mode B, quotes can be limited to the names actually being traded.

## 7. Limitations (read before trusting any number)

1. **It is all wholesalers, not Citadel.** TRF sub-penny prints include Citadel (about 35% of US retail volume by its own account), Virtu, Jane Street, G1, Two Sigma, UBS and others. `real_share` is a crude random thinning, not Citadel's real flow, which we cannot see.
2. **Misclassification.**
   - BJZZ catches only about 35% of retail and mis-signs about 28% (BHJOS 2024). The midpoint sign cuts the mis-signing to about 5%, but the 40-60% band leaves 20-84% of candidates unsigned (more in tight-spread ETFs).
   - Non-retail sub-penny TRF prints (riskless-principal, some ATS, non-retail single-dealer platforms) leak in, and retail fills at round pennies or half-pennies are missed.
3. **Post-2025 market structure breaks parts of BJZZ.**
   - Under the Rule 612 amendments ([Sidley summary](https://www.sidley.com/en/insights/newsupdates/2024/10/sec-adopts-rules-modifying-minimum-pricing-increments-access-fee-caps-and-order-transparency)), tick-constrained names have quoted in **$0.005 increments since 2025-11-03**.
   - Midpoint crosses in those names now print at x.xx25 or x.xx75, which BJZZ reads as retail sells or buys. Half-penny on-tick prices (Z = 0.5) are excluded either way.
   - The round-lot redefinition also changes what the `I` odd-lot flag means for high-priced names.
   - BHJOS signing is far less exposed, which is one more reason to prefer it.
4. **15-minute delay.** The simulator replays reality 15 minutes late. Its "live" P&L is a replay, and anything it learns intraday is 15 minutes stale. It still never sees the future relative to its own clock: markouts resolve 1 s to 5 min after the delayed print, from data that is still more than 15 min old.
5. **Prints are not orders.** One retail order can print as several fills, or be partly filled on exchanges. Limit orders that rested and then filled are mixed in. Rejected or routed-away orders are invisible, so "route" decisions in the sim have no real counterpart.
6. **Timestamps.** 1-13% of signed prints sit outside the prevailing NBBO (TRF report latency versus SIP quote time). Markouts at 1 s are the most sensitive to this.
7. **Small sample.** 5 sessions, 4 windows a day, 25 names with quotes, all in one calm week of October 2026. The windows over-weight the open and close. The fold AUCs are stable (0.75-0.77), but 3 test days is not a regime study.
8. **The danger model is a volatility gauge.** See §5: it does not predict direction, and using it as an EV router would reduce profit.

## 8. As implemented (Mode A, `src/retail_flow.rs` + `src/wholesale.rs` step 8)

Switch: `us_flow = "real" | "synthetic"` in `mm.toml` (default real). Same book key `citadel_us`; the source, its
switches and the signing tallies are in the persisted totals (`src`), and `mm_sim_meta.us_real_flow_from_ms` marks the
first minute on real prints. Demo mode never starts the wholesaler, so it never polls.

Where it differs from §6:
- **Signing quote.** BHJOS runs on the raw IEX quote only when it is at its tightest spread of the last minute (×1.5),
  i.e. when IEX is most likely at the NBBO. The print-centred proxy in `Name::at()` and wider IEX quotes mis-sign too
  often, so those prints fall back to BJZZ. In names quoted in half-pennies, BJZZ runs on the half-penny grid (a buy
  improved from an x.xx5 ask has Z ≈ 0.3–0.5, which penny BJZZ calls a sell). "Outside the NBBO" is checked only on
  BHJOS-signed prints.
- **Half-penny crosses.** x.xx25 / x.xx75 prints are dropped unless the signing quote is wider than 1¢.
- **Danger.** Mode-A features `log_spread_bps`, `signed_qimb`, `log_rv_5m_bps` and `edge_bps` are re-standardised
  online after 500 orders (§6 says to recompute their mean/std). risk = clamp((danger − 0.05)/0.25, 0, 1). At full
  risk, price improvement is cut 50%, the name's inventory limit 50% and the SPY-hedge threshold 50% (name and
  portfolio risk are EWMAs). No order is routed on it. Real orders get `p_sharp = 0`, so the synthetic toxicity router
  stays only for the synthetic fallback.
- **Budget.** ≤ 20 requests/min (one per 3 s, ~6/min steady), not 40. A window needing more than 8 pages is dropped
  and counted as a gap.

Replay fixture `tests/fixtures/retail_replay.json.gz` (`python/gen_retail_replay_fixture.py`) is synthetic but built on
§3–4: one hour from the open, 6 names. Its signing accuracy on true sides is BHJOS 0.95 and BJZZ(grid) 0.86. The
danger quintiles show |30 s markout| rising 6 → 21 bp with a flat mean, so the score behaves as a volatility gauge.
One hour of tape gives block standard errors of about 1 bp on 30–60 s markouts, so the ~0.1 bp impact gap the research
measured cannot be resolved there. Run `cargo test --release wholesale::tests::real_flow_report -- --ignored --nocapture`.

## Sources

- Boehmer, Jones, Zhang & Zhang (2021), "Tracking Retail Investor Activity", *Journal of Finance* 76(5): 2249-2305, doi:10.1111/jofi.13033. Classification rule checked against the authors' [ABFER 2017 slides](https://www.abfer.org/media/abfer-events-2017/annual-conference/investment-finance/22-3-a-xiaoyan-zhang.pdf).
- Barber, Huang, Jorion, Odean & Schwarz (2024), "A (Sub)penny for Your Thoughts: Tracking Retail Investor Activity in TAQ", *Journal of Finance* 79(4): 2403-2427, doi:10.1111/jofi.13334 ([SSRN 4202874](https://papers.ssrn.com/abstract=4202874), [RePEc](https://ideas.repec.org/a/bla/jfinan/v79y2024i4p2403-2427.html)).
- Dyhrberg, Shkilko & Werner, "The Retail Execution Quality Landscape" (working paper; [AEA 2024](https://www.aeaweb.org/conference/2024/program/paper/5Gtsa7ra), [RePEc](https://ideas.repec.org/p/ecl/ohidic/2022-14.html)).
- SEC Rule 605 amendments ([press release 2024-32](https://www.sec.gov/newsroom/press-releases/2024-32)) and Rule 612 tick-size amendments ([Sidley](https://www.sidley.com/en/insights/newsupdates/2024/10/sec-adopts-rules-modifying-minimum-pricing-increments-access-fee-caps-and-order-transparency)).
