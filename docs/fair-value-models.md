# Fair-value models: integration spec

Short-horizon price prediction for the simulated market makers: the pricing engine behind CITADEL (BTC,
`src/mmsim.rs` + `dashboard/src/mm-sim.ts`) and CITADEL · US STOCKS (`src/wholesale.rs`). Research and simulation
only; nothing here trades. Python reference: `python/fairvalue.py` (primitives) and `python/research_fairvalue.py`
(feature definitions, walk-forward, tests of the market-making effect). Data: `python/fv_fetch.py`.

This file is the contract for the Rust and TypeScript ports. When a formula here and the Python disagree, the
Python is the reference (it is what the coefficients were fitted on); fix this file.

## 0. Results (2026-10-13)

### Data

- **BTC-USD.** The Fly recorder's Kraken 1 s top-10 snapshots and trades, 2026-10-12 21:00 → 10-13 07:00 UTC:
  10 hour files, 34.6k snapshots, 92k trades. The L2 websocket stream (depth 10, 946k book events, Kraken CRC32
  checksum matched 3000/3000 on reconstruction) covers 7 of those hours. **No Coinbase data is recorded on Fly**:
  the simulator's Coinbase ticker lives only in memory. So 195k Coinbase BTC-USD prints for the same span were
  pulled from Coinbase's public REST `/trades` and stand in for it. Pulled read-only with `fly ssh sftp get`, the
  same way `python/checkup.py` does.
- **US stocks.** Alpaca historical data, sessions 2026-10-08, 10-09 and 10-12, for SPY, QQQ, AAPL, NVDA, TSLA, AMD,
  MSFT, META. Features use IEX quotes and trades (the live feed). **SIP historical quotes are available on our
  account** (15-minute-delayed data works), so the SIP NBBO mid is the truth for targets. 537k usable name-seconds.
  The IEX-based NBBO proxy the simulator uses is off the SIP mid by a median of 0.22 bp.

Walk-forward: BTC trains on all earlier hours and tests the next hour (7 test hours, 25k rows, 1 s grid). US trains
on earlier sessions and tests the next (2 test sessions, 357k rows). Rows whose label crosses into the test block
are purged. The ridge lambda is picked on the last 25% of each training window. R² is measured against the zero
forecast, which is the plain mid. "Scaled" means the baseline gets its best OLS multiplier fitted on the training
window.

### Out-of-sample prediction

BTC (target: the sim's own mid, bp):

| horizon | fair value | R² | IC | hit rate |
|---|---|---|---|---|
| 1 s | plain mid | 0 | – | – |
| 1 s | microprice (L1) | 0.070 | 0.30 | 0.76 |
| 1 s | current mmsim formula | −0.49 (scaled 0.22) | 0.47 | 0.77 |
| 1 s | **ridge model** | **0.374** | **0.61** | **0.79** |
| 5 s | microprice | 0.073 | 0.29 | 0.78 |
| 5 s | current mmsim formula | 0.265 | 0.51 | 0.80 |
| 5 s | **ridge model** | **0.312** | **0.56** | **0.82** |
| 30 s | microprice | 0.012 | 0.12 | 0.63 |
| 30 s | current mmsim formula | 0.056 | 0.24 | 0.63 |
| 30 s | **ridge model** | **0.060** | **0.24** | **0.64** |

Ridge IC by test hour at 5 s: 0.54 0.58 0.59 0.54 0.64 0.55 0.59. The model beats mmsim in 6 of 7 hours and ties in
the other. At 30 s the model is no better than the current formula. Stumps (gradient-boosted depth-1 trees) were
worse than ridge at every horizon (5 s IC 0.53), so ridge ships. What carries the signal, measured as 5 s IC without
each family: without Coinbase 0.48, without trades 0.54, all others ~0.56. The Coinbase lead and the last trade
print dominate. Coinbase delay sensitivity at 5 s IC: 0 ms 0.56, 250 ms 0.53, 1 s 0.49. The mmsim formula degrades
similarly.

Adding L2 websocket features (fresh L2 mid/micro, L2 OFI, add/cancel flow, event rate; 4 test hours) raises 1 s IC
from 0.59 to 0.65 and 5 s IC from 0.57 to 0.59. **Honesty check:** re-scored against the real L2 mid instead of the
sim's lagged snapshot mid, the model's IC is 0.36 / 0.36 / 0.18 at 1 / 5 / 30 s (R² 0.13 / 0.13 / 0.03). mmsim
scores 0.32 / 0.29 / 0.17 and the L1 microprice ≈ 0. So the model still wins, but a large share of the headline
skill is the sim's own data lag (section 5).

US (target: SIP mid at t+h vs the sim's proxy mid at t, bp):

| horizon | fair value | R² | IC | hit rate |
|---|---|---|---|---|
| 1 s | microprice (IEX sizes) | −0.036 | 0.02 | 0.55 |
| 1 s | current wholesale formula | −0.178 | 0.03 | 0.49 |
| 1 s | **ridge model** | **0.011** | **0.105** | **0.57** |
| 5 s | microprice | −0.012 | 0.01 | 0.52 |
| 5 s | current wholesale formula | −0.060 | 0.02 | 0.50 |
| 5 s | **ridge model** | **0.004** | **0.064** | **0.54** |
| 30 s | all | ≈ 0 | ≤ 0.01 | ~0.50 |

The stock signal is weak but real at 1–5 s. The current formula's raw R² is negative: its weights are too big for
IEX data. Stumps were slightly better than ridge (1 s IC 0.124 vs 0.105), a small gain with only 2 test sessions, so
ridge ships for simplicity. Per-symbol 5 s IC (ridge / wholesale): SPY 0.19/−0.24, QQQ 0.03/−0.03, AAPL 0.05/−0.02,
NVDA 0.03/−0.01, TSLA 0.07/0.05, AMD 0.11/0.08, MSFT 0.08/0.04, META 0.04/0.02.

### Market-making tests

**BTC, resting quotes (python/mm_backtest.py queue model)** on the 7 OOS hours. Conservative queue, size 0.01 BTC,
max inventory 0.05, quotes ±h around each fair value (h = 0: at the touch, never bidding above fair or offering
below it), zero fee, 200 ms latency. Markouts are signed by our side, bp of filled notional; negative = adverse.

| h | fair value | fills | notional $ | adverse 5 s $ | adverse 30 s $ | gross P&L $ | gross bp of notional |
|---|---|---|---|---|---|---|---|
| 0 | plain mid | 18,471 | 1.16M | −193 | −237 | −253 | −2.18 |
| 0 | microprice | 18,484 | 1.16M | −194 | −235 | −250 | −2.15 |
| 0 | current mmsim | 14,480 | 1.03M | −179 | −208 | −201 | −1.95 |
| 0 | model 5 s | 13,281 | 0.99M | −173 | −202 | −176 | −1.78 |
| 0 | **model 30 s** | 11,356 | 0.88M | −169 | −188 | **−147** | **−1.67** |
| 0.5 bp | current mmsim | 9,393 | 0.71M | −156 | −174 | −140 | −1.98 |
| 0.5 bp | **model 30 s** | 7,463 | 0.60M | −138 | −153 | **−100** | **−1.67** |
| 1 bp | current mmsim | 5,528 | 0.44M | −120 | −132 | −97 | −2.20 |
| 1 bp | **model 30 s** | 4,702 | 0.40M | −109 | −126 | **−69** | **−1.73** |

At 40 ms latency the picture is the same (h = 0: mid −252, mmsim −198, model 30 s −141). Total adverse selection in
dollars drops (5 s: −193 → −173 to −169; 30 s: −237 → −202 to −188), and the gross loss falls 30–42% vs plain mid
and 12–29% vs the current formula. **Per-dollar markouts do not improve** (5 s: −1.67 bp mid vs −1.74 to −1.92 bp
model). The gain comes from avoiding fills when the price is about to run through us, and from the fills we do take
being further from the moving mid. Every variant still loses money before fees: the queue model only fills us when
the level is swept.

**BTC, CITADEL-style pricing** (how mmsim actually uses fair value). One synthetic customer order per OOS second,
random side, 5% informed (know the next-5 s direction, 85% right). Reference quotes ≥ 3 bp wide, improvement 0.3 of
the distance to fair, internalize when the edge vs fair > 0. "Adverse" = the move after the fill in our direction,
per order (bp).

| fair value | internalized | P&L 5 s bp/order | adverse 1 s | adverse 5 s | adverse 30 s | total 5 s (bp) |
|---|---|---|---|---|---|---|
| plain mid | 100% | 1.017 | −0.015 | −0.036 | −0.058 | 25,597 |
| microprice | 99.7% | 1.023 | −0.011 | −0.028 | −0.050 | 25,671 |
| current mmsim | 97.8% | 1.057 | +0.008 | +0.017 | +0.002 | 25,996 |
| **model 5 s** | 97.0% | **1.071** | **+0.020** | **+0.036** | **+0.019** | **26,162** |

Adverse selection turns from −0.036 bp (mid) to +0.017 (current formula) to +0.036 bp (model): it doubles the
current formula's selection gain at 5 s. The effect on total P&L is small (+0.6% vs the current formula) because
the 3 bp reference spread dwarfs 5 s moves (σ ≈ 0.5 bp).

**US, wholesale-style pricing** (`decide()` without the toxicity model). Same synthetic flow on the 2 OOS sessions;
P&L vs the SIP mid.

| fair value | internalized | PI given bp | P&L 5 s bp/fill | adverse 1 s | adverse 5 s | adverse 30 s |
|---|---|---|---|---|---|---|
| plain mid | 100% | 0.458 | 0.269 | −0.015 | −0.037 | −0.037 |
| current wholesale | 92.9% | 0.419 | 0.335 | −0.012 | −0.033 | −0.038 |
| model 5 s (raw) | 99.5% | 0.455 | 0.275 | −0.015 | −0.037 | −0.037 |
| **model 5 s × lean_scale** | 92.3% | 0.415 | **0.350** | **−0.008** | **−0.028** | **−0.033** |

Used raw, the model's small forecasts barely change decisions. Scaled to the old formula's lean strength, the model
has lower markout losses at every horizon (1 s −0.012 → −0.008 bp, 5 s −0.033 → −0.028 bp) and higher P&L per fill
(0.335 → 0.350 bp, +4.5%), with the same internalization rate and price improvement. Much of the current formula's
"gain" over plain mid is simply giving customers less improvement.

### Model sizes

`fv-btc-v1.json`: 26 features × 3 horizons, 8.6 KB. `fv-us-v1.json`: 15 features × 3 horizons, 6.1 KB. In memory:
(2F + 1) f64 per horizon, under 1 KB per horizon.

## Status (2026-10-13)

- **BTC: shipped as `citadel_fv` (CITADEL + MODEL)** in `src/mmsim.rs` and `dashboard/src/mm-sim.ts`, side by side
  with `citadel` (same seed, flow and 1 µs latency). `fv = None` keeps every other book bit for bit (the old parity
  configs are unchanged). Both ports match `fair_value_golden.json` to a worst relative gap of 5e-12 on the 26
  features (`mmsim_fv_golden_matches_python`, `dashboard/tests/fv-golden.test.ts`); two model configs are in
  `mm_sim_parity.json`. The model is embedded: `src/fv/fv-btc-v1.json` (`include_str!`) and
  `dashboard/src/fv/fv-btc-v1.json` (bundled), kept byte-identical to `models/fv-btc-v1.json` by a test. After a
  re-export, copy the file to both places.
- `cb_tfi5` uses the Coinbase ticker's `last_size` and `side`. The ticker's `side` is the **taker's**: 36 of 36 trade
  ids checked live on 2026-10-13 were the opposite of REST `/products/BTC-USD/trades` (which reports the maker's).
- **US (`citadel_us_fv`): not done.** It needs per-print size and sign state in `wholesale.rs` and a second
  wholesaler instance with its own rivals and routers, which is not cheap; left for later.

## 1. The model files

`models/fv-btc-v1.json` (8.6 KB) and `models/fv-us-v1.json` (6.1 KB), committed with `git add -f` because
`models/` is otherwise gitignored (regenerate with the commands in section 7). Layout, in the style of
`models/day-active.json`:

```json
{ "protocol": 1, "kind": "fair_value", "version": "fv-btc-…", "market": "BTC-USD",
  "features": ["spread_bp", "micro1_bp", …],          // order = column order of mean/std/coef[1:]
  "zclip": 5.0,
  "horizons": { "1": {"horizon_s": 1, "mean": [...], "std": [...], "coef": [0.0, ...], "ridge": 0.01},
                "5": {...}, "30": {...} },
  …metadata (training range, out-of-sample scores, basis_alpha, venue_max_age_ms, tick)… }
```

Evaluation, per horizon (one dot product):

```
z_i     = clamp((x_i − mean_i) / std_i, −zclip, +zclip)
yhat_bp = coef[0] + Σ_i coef[i+1] · z_i            // coef[0] is always 0 (no drift term)
fair    = mid · (1 + yhat_bp / 1e4)                 // mid = the reference mid defined per market below
```

Which horizon to use: **5 s** for CITADEL (BTC) and for the US wholesaler (both price customer orders whose informed
flow looks 10 s ahead; the 5 s model was best or tied-best in both pricing tests). The 30 s model is the better
*quote lean* for a resting-order book (section 4.3). Keep the inventory skew exactly as today, applied after the
model (`fair − skew_bp/1e4 · mid · inv` in mmsim, `− skew · half · util` in wholesale).

Lean scale. The ridge forecast is the least-squares estimate, so it is small when the signal is weak (US: R² ≈ 1%).
Pricing that leans exactly by the forecast barely changes decisions. Each file stores `lean_scale_5s`: the
ratio of the old formula's spread of values to the forecast's (BTC 1.06, US 3.79). In the wholesaler use
`fair = mid · (1 + lean_scale_5s · yhat_5s / 1e4)`. That keeps the old formula's lean strength but takes the model's
*direction*: in the pricing test this beat the old formula on the same flow (table above). For BTC the scale is ~1,
so use it or not; the difference is negligible.

Every feature is a pure function of data with timestamp ≤ `as_of` (the decision time; in CITADEL that is
`o.t − latency`). Missing inputs give the documented default (almost always 0), never NaN. `bp(x) = (x − mid) / mid · 1e4`.
Windows are half-open `(as_of − w, as_of]`: a record exactly at `as_of` counts, one exactly at `as_of − w` does not.

## 2. BTC-USD features (26, `models/fv-btc-v1.json`)

Inputs the simulator already has: `TopHistory` (snapshot touch + trade-moved touch, as `MarketSim::record` builds
it), the `books` deque (last 30 raw snapshots), the `trades` deque (Kraken taker trades, exchange time), and
`VenueHistory` (Coinbase). **Reference mid** `mid = (bid + ask)/2` of `TopHistory::at(as_of)` (= `v.state()`).

| # | name | formula (all at `as_of`) |
|---|------|--------------------------|
| 1 | `spread_bp` | `(ask − bid) / mid · 1e4`, touch from `TopHistory::at(as_of)` |
| 2 | `micro1_bp` | `bp((bid·ask_sz + ask·bid_sz)/(bid_sz + ask_sz))`; `mid` if sizes sum to 0 (TopHistory touch and sizes) |
| 3–5 | `wmid{3,5,10}_bp` | latest raw snapshot with `t ≤ as_of` (books deque), top k levels per side: `VWb = Σp·q/Σq` (bids), `VWa` (asks), `Qb = Σq_bid`, `Qa = Σq_ask`; `bp((VWb·Qa + VWa·Qb)/(Qb + Qa))`. Empty side: VW = best price of that side; both empty: snapshot mid. Snapshots with fewer than k levels use what they have. |
| 6 | `imb1` | `(bid_sz − ask_sz)/(bid_sz + ask_sz)` from the TopHistory touch; 0 if the sum is 0 |
| 7–9 | `imb{3,5,10}` | `(Qb − Qa)/(Qb + Qa)` over the top k levels of the same raw snapshot; 0 if the sum is 0 |
| 10–12 | `tfi{1,5,30}` | Kraken trades with `t ∈ (as_of − w, as_of]`: `B` = Σ qty of taker buys, `S` = taker sells; `(B − S)/(B + S)`, 0 when no trades |
| 13–14 | `tfisv{5,30}` | `B − S` in BTC over the same windows (5 s, 30 s) |
| 15 | `last_trade_bp` | `bp(px)` of the newest trade with `t ≤ as_of`, if `as_of − t ≤ 30 000`; else 0 |
| 16–19 | `ret{1,5,30,120}` | `(mid − m_L)/m_L · 1e4`, `m_L = TopHistory::mid_at(as_of − L·1000)`; 0 if none (before the first record) |
| 20 | `rv60` | `sqrt( (1/60) Σ_{j=0..59} r_j² )`, `r_j` = ret1 computed at `as_of − j·1000` (i.e. `(mid_at(as_of−j s) − mid_at(as_of−(j+1) s))/mid_at(as_of−(j+1) s)·1e4`, 0 where undefined) |
| 21–22 | `ofi{5,30}` | Σ over TopHistory records `k` with `t_k ∈ (as_of − w, as_of]` of the Cont–Kukanov–Stoikov event `e_k = [b_k ≥ b_{k−1}]·qb_k − [b_k ≤ b_{k−1}]·qb_{k−1} − [a_k ≤ a_{k−1}]·qa_k + [a_k ≥ a_{k−1}]·qa_{k−1}` (record k−1 is the previous record, which may be outside the window; the very first record has e = 0) |
| 23 | `cb_lead_bp` | `bp(vm − basis_fv)` where `vm = VenueHistory::at(as_of, 5000)` (Coinbase price, ≤ 5 s old) and `basis_fv` as below; 0 if `vm` or `basis_fv` is missing |
| 24–25 | `cb_ret{1,5}` | if `vm` exists: `(vm − v_L)/v_L · 1e4` with `v_L` = newest Coinbase price with `t ≤ as_of − L·1000` (no age limit); 0 otherwise or if `v_L` is missing |
| 26 | `cb_tfi5` | Coinbase prints in `(as_of − 5000, as_of]`: `(B − S)/(B + S)` by taker side and size; 0 if none |

`basis_fv` (new state, separate from today's `basis`, which the old formula keeps using): an EWMA of
`vm − kraken_mid`, **updated once per Kraken book snapshot** in `feed()` right after `record()`: `vm` =
`VenueHistory::at(book_t, 5000)`, `kraken_mid` = `TopHistory::mid_at(book_t)`; first value initialises it, then
`basis_fv += 0.03 · (vm − kraken_mid − basis_fv)`; snapshots without a fresh `vm` leave it unchanged. Read at
`as_of` as "the value after the newest snapshot with `t ≤ as_of`" (for CITADEL, which runs 10 s behind, keep a small
ring of `(book_t, basis_fv)`; 30 entries = the books deque is enough).

Venue data. Training used Coinbase REST trade prints (price, size, maker side) as the venue price; the live
simulator's ticker gives `best_bid`/`best_ask`/`price`/`last_size`/`side`. Coinbase's BTC-USD spread is one cent, so
the ticker mid and the last price differ by < 0.001 bp: either works for `vm`. For `cb_tfi5`, `VenueHistory` must also
store size and taker side per message (Coinbase reports the *maker* side; taker = opposite — check one live sample
against `/products/BTC-USD/trades` before trusting the sign). If that is not wanted, set `cb_tfi5 = 0` always; it
carries the least weight of the Coinbase group (ablation in the report).

Timing. Kraken trades and Coinbase prints are indexed by exchange time, books by our receive time, exactly as the
simulator does today. CITADEL decides 10 s behind the market clock, so every trade with `t ≤ as_of` has arrived by
then (the REST trade poll lags ≤ 2 s). A real-time consumer (REALISTIC) must not assume that; see 4.3.

## 3. US-stock features (15, `models/fv-us-v1.json`)

Inputs: per `Name`, the bucketed IEX quote history (`hist`, 250 ms buckets, latest wins) and IEX prints. **Reference
mid** = mid of `Name::at(as_of)`, the NBBO proxy (IEX quote, capped at `max(1¢, 2 bp)` and re-centred on the last
print when wider). The model predicts the **SIP NBBO mid** `h` seconds later relative to that proxy mid, so it also
learns the proxy's current error. Lead name: SPY for every symbol, QQQ for SPY (as today).

| # | name | formula |
|---|------|---------|
| 1 | `spread_bp` | `(ask − bid)/mid · 1e4` of the proxy quote `Name::at(as_of)` |
| 2 | `iex_mid_bp` | `bp((raw_bid + raw_ask)/2)`, raw = `Name::raw_at(as_of)` (uncapped IEX quote) |
| 3 | `micro1_bp` | `bp((bid·as + ask·bs)/(bs + as))` with the proxy bid/ask and the IEX sizes; `mid` if sizes are 0 |
| 4 | `imb1` | `(bs − as)/(bs + as)`, IEX sizes; 0 if 0 |
| 5–7 | `ret{1,5,30}` | `(mid − m_L)/m_L · 1e4`, `m_L = Name::mid(as_of − L·1000)` (proxy mid); 0 if `as_of − L·1000` precedes the first quote |
| 8 | `last_print_bp` | `bp(px)` of the newest IEX print with `t ≤ as_of` if ≤ 60 s old, else 0 |
| 9–10 | `tsi{5,30}` | IEX prints in `(as_of − w, as_of]`, signed at ingest: `+1` if `px > raw IEX mid` at the print time (latest quote with `t < print t`), `−1` if below, else the tick rule (sign of `px − previous print px`, carrying the last non-zero change; 0 for the first print of the day); `(B − S)/(B + S)` by size; 0 if none |
| 11 | `tsisv30` | `B − S` in shares over 30 s |
| 12–14 | `lead_ret{1,5,30}` | lead name's proxy mid: `(l(as_of) − l(as_of − L))/l(as_of − L) · 1e4`; 0 if before its first quote |
| 15 | `lead_micro_bp` | lead's `(bid·as + ask·bs)/(bs + as)` vs the lead's proxy mid, in bp; 0 if sizes are 0 |

New state: `prints` must keep size and sign: `(t, px, size, sign)` (today `(t, px)`); keep 90 s as now. The sign
needs the raw IEX mid at the print time, which `raw_at(t)` already gives at ingest. Nothing else is new.

Quote bucketing note: training applied the same 250 ms collapse (`bucket()` in the Python) and then an as-of lookup,
matching `ingest_quote`.

## 4. How the simulators use it

### 4.1 mmsim.rs / mm-sim.ts (CITADEL)

1. `Config` gets `fv: Option<FvModel>` (TS: `fv: FvModel | null`), where `FvModel { features: Vec<String>,
   mean, std, coef: Vec<f64>, zclip: f64 }` is the chosen horizon (5 s) of the JSON. Loaded once at start from
   `models/fv-btc-v1.json` on the server; for the browser, serve it from an endpoint or bundle the numbers (it is
   2 KB of coefficients). `None` = today's behaviour, bit for bit, so the existing parity fixture stays valid.
2. `fair_value(v, c, basis)` keeps its signature: when `c.fv` is set, compute the 26 features above from `v`
   (PastView already clamps every lookup to `as_of`; add `books`, `venue` sizes and the `basis_fv` ring to it) and
   return `mid · (1 + yhat/1e4)`; otherwise the old formula. `cit_decide` is unchanged (skew is applied there).
3. Run it **side by side** first: a fourth server book `citadel_fv` = CITADEL with the model, same seed and flow,
   so the screen compares old and new fair value on identical customer orders.
4. Parity. The TS port must produce the same features to 1e-9: sum window terms oldest → newest (not as
   differences of running sums, which round differently), use the same `last_at_or_before` search, `Math.sqrt`
   = `f64::sqrt`, and clamp before the dot product. Regenerate `tests/fixtures/mm_sim_parity.json` with the model
   enabled (`node --experimental-strip-types tests/mm-parity-gen.ts` in dashboard/) and extend the Rust parity test.
5. Cross-check against Python: `tests/fixtures/fair_value_golden.json` (written by
   `python/research_fairvalue.py golden`) holds small event streams (books, trades, venue prints; for US: quotes and
   prints of a name and its lead), the `as_of` times, the expected feature matrix, `basis`, the old formula and
   `yhat_bp` per horizon, plus the coefficients used. Rust/TS should match to ~1e-9 relative (Python uses running-sum
   differences, so allow 1e-7 on the window sums). The BTC stream feeds books and trades through the same
   TopHistory logic (`move_book` on every trade, timestamps clamped monotone), so feed it through `MarketSim`.

### 4.2 wholesale.rs (US)

`fair(i, t)`: when the model is loaded, `fair = mid · (1 + lean_scale_5s · yhat_5s/1e4) − skew · half · util` (mid = proxy mid,
same skew term as now); else the current formula. Load `models/fv-us-v1.json` at start; one model for all names
(features are in bp and per-name z-scored statistics were pooled across names in training).

### 4.3 Optional: REALISTIC quote lean (resting quotes)

The queue replay (results above) shows the gain for a resting-order book comes from **not quoting the side the
model expects to be run over**. In `requote`, with `f = fair from the 30 s model` and the existing tick rounding:
`bid = min(b.bid − skew_b·tick, floor_tick(f))`, `ask = max(b.ask + skew_a·tick, ceil_tick(f))`, i.e. never bid
above fair or offer below it. Because REALISTIC is real-time, trade-flow features must use only trades that have
arrived (the REST poll is every 2 s): either feed the L2 websocket trades into `LiveBook` (they are already received
in `mm.rs::l2_session`), or retrain with `trade_delay=2000` (`btc_features(..., trade_delay=2000)`).

### 4.4 Cost per evaluation and memory (256 MB machine)

BTC, per call: ~130 binary searches over TopHistory (≤ 20 min of records, ~10⁴–10⁵ entries, ~17 steps each: the
60 lookups pairs of `rv60` dominate), one pass over ≤ 30 s of trades (~100–400) and of TopHistory records (OFI),
one pass over ≤ 5 s of Coinbase prints, 26 multiply-adds. Order of 5–20 µs in Rust; CITADEL calls it about 3 times a
second. `rv60` can be cached per whole second like `avg_move`. US, per call: ~10 proxy lookups (each a binary search
plus one into prints), one pass over ≤ 30 s of prints, 15 multiply-adds; called per customer order (~4/s).
Memory: model coefficients 3 × (2·F + 1) f64 ≈ 2 KB each (JSON files 8–5 KB); new state: `basis_fv` ring (30 ×
16 B), venue size/side (2 × 8 B per Coinbase message, 20 min ≈ 100 KB), print size/sign per US name (90 s, a few
KB). Well under 1 MB in total.

## 5. Limitations (what this cannot match versus real HFT pricing)

- **Very little data.** BTC: about 10 hours of one night (2026-10-12 21:00 → 10-13 07:00 UTC), 7 hours with the
  L2 stream; walk-forward over 7 test hours. US: 3 sessions. Per-hour ICs are stable, but this says nothing about
  weekends, news, crashes or other regimes. Retrain weekly as the recorder accumulates its 21 days and re-check.
  Overlapping labels (1 s grid, 30 s targets) mean the effective sample is much smaller than the row count.
- **Part of the BTC skill is the simulator's own lag, not prediction.** The sim's mid is a 1 s REST snapshot plus
  trade-moved touches; it lags the real book. Scored against the websocket L2 mid instead, the model's 1 s IC falls
  from ~0.61 to ~0.36 (R² 0.37 → 0.13). The model still beats the old formula there (0.36 vs 0.32 at 1 s, 0.36 vs
  0.29 at 5 s), but the larger headline numbers are "catching up with stale data" as much as "seeing the future".
  A real market maker on a fresh websocket book gets the smaller number.
- **The Coinbase lead is idealised.** Prints are timed by Coinbase's exchange clock against Kraken books timed by
  our receive clock, as the simulator does. Real network and processing delay erodes it: at 250 ms the 5 s IC drops
  0.56 → 0.53, at 1 s to 0.49. Real HFT runs colocated feeds from many venues (and CME futures) with µs timing;
  we have one REST-polled venue and one public websocket.
- **No queue position, no own impact, no hidden liquidity.** The queue replay joins at the back and fills only when
  volume trades through (conservative); real makers win queue priority, use hidden/iceberg orders, see L3 order IDs
  and react in microseconds. Our decisions happen once a second.
- **Stocks see only IEX** (~2–3% of volume) live. The model learns to correct the IEX-based NBBO proxy toward the
  SIP mid; a real wholesaler prices off direct feeds from every exchange plus futures (ES/NQ lead SPY by
  milliseconds) and its own internal flow, which carries most of its edge. Our "lead" is SPY's 1–30 s return.
- **Linear and stationary.** Ridge on fixed features; the stump ensemble did not beat it out of sample. No regime
  switching, no volatility scaling of the forecast, no learning of the toxicity of individual counterparties
  (CITADEL's toxicity model is separate and unchanged).
- **Customer flow in the pricing tests is synthetic** (random side + a fixed share of informed orders), the same
  modelling assumption as the simulators. Real retail flow has structure (herding, size patterns) this ignores.
- **Market-making still loses at the touch.** Even with the model, quoting BTC on Kraken at 40–200 ms latency loses
  about 1.5–1.8 bp of notional before fees in the replay; the model cuts the loss, it does not create a profitable
  maker.

## 6. Files

- `python/fairvalue.py` — primitives: as-of lookups, half-open windows, book/OFI/flow features, ridge with inner
  validation, stump ensemble, metrics, JSON export.
- `python/research_fairvalue.py` — BTC and US feature builders, the simulator formula ports (baselines),
  walk-forward, the queue replay and pricing tests, export, the golden fixture.
- `python/fv_fetch.py` — read-only data pulls: Fly MM hours (snapshots + L2), Coinbase REST prints, Alpaca IEX/SIP.
- `python/mm_backtest.py` — gains `quotes_at(t, …)` for clock-aware strategies and 5 s/30 s markouts in bp.
- `tests/test_fairvalue.py` — no-look-ahead (scramble everything after `as_of`, features must not move), window
  boundaries, availability delays, simulator-formula ports, walk-forward purge, JSON round trip, golden fixture.

## 7. Reproduce

```
.venv/bin/python python/fv_fetch.py btc                     # Fly MM hours (read-only sftp), into data/mm_fly
.venv/bin/python python/fv_fetch.py coinbase                # Coinbase BTC-USD prints over that span, data/fv
.venv/bin/python python/fv_fetch.py stocks --days 3         # Alpaca IEX quotes/trades + SIP quotes, data/fv/stocks
.venv/bin/python python/research_fairvalue.py btc --export models/fv-btc-v1.json
.venv/bin/python python/research_fairvalue.py stocks --export models/fv-us-v1.json
.venv/bin/python python/research_fairvalue.py golden        # tests/fixtures/fair_value_golden.json
.venv/bin/python -m unittest discover -s tests -v
```

Reports: `data/fv/report_btc.json`, `data/fv/report_us.json`.
