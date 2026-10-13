# Simulated retail options wholesaler (CITADEL · OPTIONS)

Paper and simulation only. This document covers:

- the research behind the prototype in `python/options_wholesale.py`, with tests in `tests/test_options_wholesale.py`;
- the spec for a later Rust `options_wholesale` module on the Fly machine.

Nothing here places orders. Every Alpaca call is a market-data `GET` on `data.alpaca.markets`.

## 1. What Alpaca options data our key can get (tested 2026-10-13)

Run `python python/options_wholesale.py probe`. Results:

| Endpoint | Result | Notes |
|---|---|---|
| `GET /v1beta1/options/snapshots/{underlying}?feed=indicative` (option chain) | **200** | Returns `latestQuote` (bid, ask, sizes, exchanges, condition, ns timestamp), `latestTrade`, `minuteBar`, `dailyBar` and `prevDailyBar`. `greeks` (delta, gamma, theta, vega, rho) and `impliedVolatility` are present for most contracts but missing on deep ITM and some same-day contracts (e.g. SPY 10,516 of 12,954). Filters work: `expiration_date[_gte/_lte]`, `strike_price_gte/lte`, `type`. Page limit 1,000; full chains are SPY 12,954 contracts (13 pages), QQQ 11,166, AAPL 3,542, NVDA 4,624, TSLA 4,832. About 630 bytes of JSON per contract. |
| same with `feed=opra` | **403** `OPRA agreement is not signed` | OPRA needs the Algo Trader Plus subscription plus the agreement. |
| `GET /v1beta1/options/quotes/latest?feed=indicative` | **200** | Same quote fields as the snapshot. |
| `GET /v1beta1/options/trades/latest` | **200** | — |
| `GET /v1beta1/options/quotes` (historical quotes) | **404** | **No historical option quotes.** |
| `GET /v1beta1/options/trades` (historical) | **200**, no `feed` parameter | Every print has price, size, exchange code (`x`) and condition code (`c`). History starts **2024-02**: a 2024-03-14 contract works, December 2023 is empty. That matches the docs: "historical option data since February 2024". |
| `GET /v1beta1/options/bars` (1Min / 1Day) | **200** | OHLC, volume, trade count, VWAP. |
| `GET /v1beta1/options/meta/conditions/trade`, `/meta/exchanges` | **200** | Codes are listed in the next table. |
| `GET /v2/stocks/bars?feed=sip`, `/v2/stocks/quotes?feed=sip` | **200** for data older than 15 minutes | Used for the hedge leg. SPY SIP NBBO was 1 cent wide. |

**Rate limit:**

- 200 requests/min per key (`X-Ratelimit-Limit: 200`). This is the Basic plan; Algo Trader Plus is 10,000/min.
- During this work the key returned **429s even when the script was limited to 60 requests/min**. Other consumers of the same key were active (the Fly engine and other sessions), so the budget really is shared.

**Delay:**

- Alpaca's docs say: "Indicative Pricing Feed is a free derivative of the original OPRA feed… The trades are also derivatives and they're delayed by 15 minutes" (https://docs.alpaca.markets/docs/historical-option-data, accessed 2026-10-13).
- The quote delay could not be measured: the market was closed during this work, and the latest quote was the 2026-10-12 close (20:14:59Z for SPY/QQQ, 19:59:59Z for single names).
- First thing for the live module: log `now − latestQuote.t` on every poll.

**Alpaca's IV and greeks are not reliable enough for theo.**

- `snapshot` compares our IV (from the mid at the quote time, with the forward from put-call parity) against Alpaca's `impliedVolatility`. The median absolute gap is 4–24 vol points.
- Our smile fits the mid IVs within 0.1–0.4 vol points.
- So the module computes its own IVs. Alpaca's IV is shown at most as a reference.

**Indicative quotes:** the sizes and penny-wide markets look like real NBBO (e.g. SPY 261014C780 bid 1.54 × 155 / ask 1.55 × 1). Alpaca still calls them "not actual OPRA quotes".

### Trade conditions: real auction prints are identifiable

`/meta/conditions/trade` lists:

- `a` SLAN, Single Leg Auction Non ISO
- `b` SLAI, single-leg auction ISO
- `c`/`d` single-leg cross
- `f`–`m` multi-leg
- `I` AUTO electronic
- `S` ISO

Code `a` is the print of an exchange price-improvement auction (Cboe AIM, Phlx PIXL, BOX PIP, ISE PIM, MIAX PRIME). That is the mechanism wholesalers use for retail options orders.

The table below comes from `prints --days 5` on our subset: nearest 2 expiries, ±10 listed strikes, single session 2026-10-12. Each cell is a share of contract volume.

| Underlying | Prints | Contracts | `a` auction | `I` auto | `S` ISO | Multi-leg | Calls | Same-day expiry | OTM | Auction print size (mean / median / p90) | 1-lots |
|---|---|---|---|---|---|---|---|---|---|---|---|
| SPY | 775,932 | 6.61M | 29.7% | 60.7% | 2.6% | ~7% | 50.3% | 88.0% | 73.7% | 13.4 / 2 / 21 | 40.9% |
| QQQ | 703,230 | 4.56M | 19.0% | 71.7% | 4.2% | ~5% | 55.7% | 87.4% | 70.9% | 7.8 / 2 / 12 | 45.4% |
| AAPL | 144,793 | 0.81M | 33.8% | 56.5% | 3.9% | ~6% | 64.9% | 81.4% | 81.3% | 5.5 / 1 / 10 | 50.9% |
| NVDA | 152,235 | 1.15M | 38.0% | 52.2% | 2.7% | ~7% | 64.8% | 67.7% | 83.0% | 10.0 / 2 / 20 | 43.7% |
| TSLA | 224,672 | 1.10M | 31.6% | 59.5% | 2.1% | ~7% | 57.5% | 84.9% | 77.5% | 5.1 / 1 / 10 | 51.1% |

**Takeaways:**

- 20–38% of the volume in these short-dated, near-the-money contracts prints through single-leg auctions.
- Those prints are small: median 1–2 contracts and 41–51% 1-lots. That is the same shape as the retail size distribution in [BPS] Table I.
- The auctions do not identify the initiator or the customer. "Auction print" does not mean "retail order".
- See section 4 for the 5-day version, `prints --days 5`.

## 2. Sourced parameters

Every number is cited in `PARAMS` in `python/options_wholesale.py`, with URLs. All sources were accessed 2026-10-13.

| Parameter | Value used | Source / evidence |
|---|---|---|
| Retail share of options volume | 62% | [BPS] Bryzgalova, Pavlova & Sikorskaya, J. Finance 2023, intro (sample 2019–2021) |
| Our (Citadel-like) share of retail flow | 35% | Rule 606, Q2 2026, Citadel's share of non-directed option orders: Robinhood 45.6%, Webull 39.2%, Fidelity 32.4%, tastytrade 27.8%, Schwab 25.8%, MSSB/E\*TRADE 18.1%. Other wholesalers: Dash/IMC 23–35%, Jane Street 7–21%, Global Execution Brokers (Susquehanna) 7–14%, Wolverine 7–24% |
| Marketable share of retail option orders | 31% | Robinhood 606, June 2026: market 3.20% + marketable limit 28.05%; non-marketable 52.79%, other 15.95%. Webull: 16.19% market + 17.68% marketable limit. Schwab: 8.28% + 5.23% |
| Retail buy share | 48.4% | [BPS] Table I: buys 46.6%, sells 49.6%, midpoint 3.8% of trades |
| Order size pmf (contracts) | 1: 46.2%, ~3: 30.9%, ~9: 11.6%, ~36: 10.7%, ~139: 0.5% (mean 7.0) | [BPS] Table I size buckets. Bucket means are backed out of the volume shares |
| PFOF paid | $0.41/contract | Robinhood 606, June 2026, from Citadel: 34.94¢ market, 41.73¢ marketable limit. Robinhood schedule $0.30–$1.20 by symbol spread ($0.15–$0.60 for 101+ contracts, $0 index options). Others: MSSB $0.43 flat, Schwab ≤$0.67, Fidelity $0.30–0.40, tastytrade $0.69–0.71, Webull $0.23–$1.00. Robinhood options revenue ≈ $0.44/contract (Q2 2026: $342M / 774M contracts, press) |
| Exchange fee as auction contra | $0.07/contract | Cboe market-maker Simple AIM Contra fee, effective 2026-05-01 (SR-CBOE-2026-046) |
| Fee when trading on the lit book | $0.48/contract | Cboe market maker $0.23 plus marketing fee $0.25 (Penny classes), Cboe Fees Schedule 2026-10-01 |
| Options Regulatory Fee (ORF) | $0 on our side | Charged on customer-range trades ($0.01248/contract on Cboe from 2026-07-01, SR-CBOE-2026-072), so the retail side's clearing firm pays it |
| OCC clearing fee | $0.025/contract | SR-OCC-2025-019 Exhibit 5A |
| FINRA trading activity fee (TAF) | $0.00329/contract sold | SR-FINRA-2024-019 (search snippet) |
| SEC Section 31 | $20.60 per $1M of sales | SEC Fee Rate Advisory 2026-2 (search snippet); applies to option premium and stock sales |
| AIM initiator allocation | 50% with one improver (40% with two or more) | Cboe Rule 5.37(e), SEC Rel. 34-105049 (2026-03-24) |
| Auction length / increment | 100 ms / $0.01 | Cboe crossing-orders page; SR-CBOE-2025-095 says timers are "currently set to 100 milliseconds" |
| One-tick NBBO rule | ≤ 49 contracts must be stopped one tick better | Cboe crossing-orders page |
| How often outside responders improve | 11–23% of auctions | Phlx PIXL, Oct 2025 vs Apr 2026, SEC Rel. 34-105854. We tune κ to land in this range |
| Effective spread paid by retail | 6.7% of premium (quoted 13.7%); weeklies 6.6% (quoted 12.6%) | [BPS] Table I |
| Retail options losses | −$2.1B (10-day horizon), $6.4B trading cost vs midquote over Nov 2019–Jun 2021 | [BPS] |
| Retail 0DTE SPX losses | ~$358k/day after May 2022 | Beckmeyer, Branger & Gayda, SSRN 4404704 (snippet; Fu, Li, Musto & Pearson, SEC DERA 2025, dispute the method) |
| Expiry / moneyness / call mix | <1 week 49.9% of volume; ATM 71.7% of trades; calls 69.4% of volume | [BPS] Table I. The sim instead draws contracts from the real tape in our subset (section 1) |

**How execution actually works, and how it is modeled.**

- Options cannot be internalized. Fidelity's 606: "All options trades must occur on an exchange". Ernst & Spatt (NBER w29883): "options markets do not have off-exchange internalization".
- A wholesaler that receives a retail order pairs it with its own contra order. It then runs that pair through an exchange price-improvement auction, which lasts 100 ms.
- Responders can improve the price. The initiator auto-matches and keeps 40–50%.
- When the NBBO is one tick wide, an AIM order of 49 contracts or fewer must be stopped a full tick better. On penny-wide SPY that means giving away the whole spread. The sim therefore sends those orders to the lit book, where our market maker's quote at the touch gets a 25% share (assumption).
- The exchange "marketing fee" pools ($0.25 Penny / $0.70 other) are a second, exchange-run PFOF channel.

## 3. Prototype (`python/options_wholesale.py`)

Commands (usage docstring at the top of the file):

- `probe`
- `fetch --days N`: caches to `data/options/hist/<day>/<U>.npz` (gitignored). About 320 requests and 5 minutes per day at 60 req/min. SPY alone is about 780k trades per day.
- `prints`
- `snapshot`
- `record --every 30`
- `sim [--flow synthetic|auction] [--source hist|rec] [--set key=value]`

### Market state per minute

- **Historical days (`--source hist`).** Alpaca has no historical option quotes, so the NBBO is rebuilt:
  1. Compute IVs from single-leg trade VWAPs per contract-minute. Black-76 uses a forward basis implied from put-call parity on same-minute call/put VWAPs.
  2. Pool the call and put IV per strike (OTM side weighted 4×), then apply an EWMA with a 5-minute half-life.
  3. Mid = Black-76 at that IV. The spread width comes from the spread table measured on a real indicative chain snapshot (`SPREAD_TABLE`).

  Theo is therefore real-tape-anchored, but the NBBO is a reconstruction.
- **Recorded days (`--source rec`).** Real indicative NBBO from `record` snapshots. Theo is the smile fit to the mids.

### Theo

- One smile per expiry: total variance w(k) = a + b k + c k² in k = ln(K/F).
- Weighted least squares on OTM mid IVs, with weights vega / spread.
- c ≥ 0, a ridge pull toward the previous minute's fit, and no extrapolation beyond the fitted k range.
- Black-76 on the implied forward. American exercise is ignored, which mainly affects deep ITM puts; those are not in the fit.
- `erfc` is the numpy-only Numerical Recipes approximation (error < 1.2e-7), easy to port to Rust.

### Flow

- **Synthetic (default).** Each minute and contract gets Poisson(observed single-leg contracts × 62% × 35% × 31% / mean size) orders. Size comes from [BPS], side is buy with p = 0.484, and the contract mix follows the real tape.
- **Auction.** A 35% sample of real `a` auction prints, filled at the print price. The side is inferred from price vs reconstructed mid. That inference is biased toward positive edge, so treat this mode as an upper bound.

### Handling each order

| Route | When | What happens |
|---|---|---|
| `limit` | The order adds vega/gamma risk while the book is over a limit | Declined (route counted) |
| `lit` | One-tick-wide NBBO and ≤ 49 contracts | Fill at the far touch × 25%; PFOF only on our fill |
| `auction` | Otherwise | Stop price = theo ± (60% of the room to the far touch ± risk skew), at or inside the NBBO, on the penny grid. A responder improves one tick with probability 1 − exp(−edge_ticks/12); we match and keep 50%, or lose the order if the new price is below our floor. PFOF is paid on the full order |
| `decline` | Edge vs theo < 0 at the best allowed price | The order goes to the exchange without us |

### Hedge and risk

- Each minute, once the net delta exceeds 100 shares, the whole net delta is hedged at the SIP 1-minute close ± $0.005, plus Section 31 on sales.
- Limits: vega $250k per vol point and gamma $2M per 1% move, per underlying. Both are assumptions.

### P&L attribution

Each minute, the option book is revalued step by step:

- theta = V(S₀, t₁, σ₀) − V(S₀, t₀, σ₀)
- vega = V(S₀, t₁, σ₁) − V(S₀, t₁, σ₀), sticky strike
- spot leg = Δ₀·dS + ½Γ₀·dS² + residual

Other terms:

- edge = Σ −q (px − theo) × 100 at fill
- stock = shares × dS
- PFOF, fees and hedge costs are cash
- Expiring contracts settle at intrinsic at the close; the difference goes to residual.

The components sum exactly to an independent cash ledger plus positions marked at theo (`equity_check`; unit-tested).

## 4. Results: 5 sessions, 2026-10-06 to 2026-10-12

Commands: `fetch --days 5`, then `sim --days 5 --out data/options/sim-synthetic.json` (seed 1).

**Data volume.**

- 1,335 requests at ≤ 60/min, with many 429 backoffs because other users of the key were active.
- 12.5M trade prints and 92.5M contracts in the subset. SPY alone is 1.1–1.4M prints per day.

### Real tape, 5 days (`prints --days 5`)

| Underlying | `a` auction share of volume | Auction print size (mean / median) | 1-lots | Calls | Same-day expiry |
|---|---|---|---|---|---|
| SPY | 28.9% | 11.6 / 2 | 42% | 52% | 88% |
| QQQ | 21.2% | 7.7 / 2 | 45% | 54% | 87% |
| AAPL | 34.1% | 5.5 / 1 | 52% | 65% | 56% |
| NVDA | 32.9% | 7.9 / 2 | 45% | 63% | 44% |
| TSLA | 34.1% | 4.4 / 1 | 54% | 58% | 64% |

### Synthetic retail flow, Citadel-like 35% share: daily results

Net per contract = edge − PFOF − fees − hedge cost + inventory.

| Day | Orders | Contracts | Net P&L | Net/contract | Edge/contract | PFOF/contract | Fees/contract | Hedge cost/contract | Inventory (γ+θ+vega+resid)/contract |
|---|---|---|---|---|---|---|---|---|---|
| 10-06 | 162,960 | 432k | +$946k | $2.19 | $2.19 | $0.44 | $0.21 | $0.20 | +$0.84 |
| 10-07 | 165,024 | 436k | +$588k | $1.35 | $2.23 | $0.44 | $0.20 | $0.31 | +$0.08 |
| 10-08 | 192,999 | 531k | −$216k | −$0.41 | $2.38 | $0.44 | $0.18 | $0.28 | −$1.88 |
| 10-09 | 171,970 | 454k | +$1.18M | $2.60 | $2.27 | $0.44 | $0.18 | $0.44 | +$1.40 |
| 10-12 | 126,646 | 307k | +$736k | $2.40 | $2.09 | $0.44 | $0.18 | $0.36 | +$1.29 |
| **5 days** | 819,599 | 2.16M | **+$3.24M** | **$1.50** | **$2.25** | $0.44 | $0.19 | $0.32 | +$0.25 |

**Ledger totals over the 5 days:**

| Component | Amount |
|---|---|
| Edge | +$4.86M |
| Option delta + stock | −$0.2k |
| Gamma | −$5.58M |
| Theta | +$5.60M |
| Vega | −$0.12M |
| Residual | +$0.53M |
| PFOF | −$0.96M |
| Fees | −$0.41M |
| Hedge cost | −$0.68M |

`equity_check` (ledger vs independent cash + positions at theo): |error| ≤ $0.0002.

### By underlying, 5 days

| Underlying | Contracts | Net | Net/contract | Edge/contract | Routes (auction / lit / decline / limit) |
|---|---|---|---|---|---|
| SPY | 518k | −$12k | −$0.02 | $1.47 | 7.6k / 216k / 97k / 82k |
| QQQ | 1.07M | +$599k | $0.56 | $2.01 | 146k / 58k / 35k / 4.6k |
| AAPL | 97k | +$553k | $5.72 | $5.86 | 12.5k / 13.9k / 14.6k / 0 |
| NVDA | 193k | +$302k | $1.56 | $2.66 | 22.9k / 23.5k / 15.5k / 0 |
| TSLA | 285k | +$1.79M | $6.30 | $3.05 | 45.7k / 0 / 20.8k / 1.6k |

### What the numbers say

- **PFOF is about 20% of edge.**
  - Edge captured vs theo averages $2.25/contract. PFOF ($0.44 including full-order payment on shared auctions), venue/OCC/TAF fees ($0.19) and hedge costs ($0.32) consume about 42% of it.
  - This matches the public picture: wholesalers pay tens of cents per contract (Robinhood ≈ $0.44/contract of options revenue) out of an effective spread that [BPS] puts at about 6.7% of premium.
  - No wholesaler publishes per-contract profit, so there is no direct benchmark for the $1.50 net.
- **SPY is roughly break-even.**
  - Penny-wide markets plus the Cboe one-tick rule push 54% of SPY orders to the lit book, where we get a 25% share at the touch and pay the $0.48 lit fee.
  - Only 2% of SPY orders run an auction. The rest are declined (theo outside the touch) or hit the gamma limit near expiry.
  - Wider names (AAPL, TSLA, NVDA $3+ options) are where the edge per contract is.
- **Outside improvement.** About 20% of our auctions got outside improvement (we kept 50%), inside the 11–23% PIXL range.
- **Inventory P&L dominates the day-to-day swing.**
  - It ranges from −$1.88 to +$1.40 per contract per day. Retail flow is nearly balanced (48.4% buys), but the book still ends up short same-day options on most days.
  - Theta (+$5.6M) and gamma (−$5.6M) almost cancel over 5 days, so the variance risk premium in these 5 days was about zero.
  - The one losing day (10-08) is a gamma/vega day, not an edge day.
- **Greeks behaviour.**
  - Peak |vega| per underlying was $8k–$65k per vol point, inside the $250k limit.
  - The gamma limit binds for SPY in the last hours of 0DTE (82k "limit" declines over 5 days).
  - Close-of-day vega is −$63k to +$41k per point.
  - Net delta is held within ±100 shares each minute.
  - The stock left after the close is the hedge of expiring in-the-money (ITM) 0DTE options, which in reality would be offset by exercise and assignment.
- **`--flow auction` (35% sample of real `a` prints)** gives +$11.7M and $4.38 edge per contract on 6.3M contracts. Its side inference (print above/below the reconstructed mid) mechanically creates edge, so treat it as an upper bound only.

## 5. Rust `options_wholesale` module on the Fly machine (integration spec)

**Status (2026-10-13): implemented** in `src/options_wholesale.rs` (book `citadel_opt`, MARKET MAKING → OPTIONS).
Differences from the plan below:

- Polls every 30 s per underlying with at least 4 s between requests, so there is no faster SPY/QQQ poll. Discovery
  runs at the first poll of each session (expiries within 7 days, strikes ±6%, up to 3 pages), or again when spot
  leaves the window, at most every 30 minutes.
- State lives in the existing `data/mm_sim.sqlite` tables, not the engine SQLite. Positions and the previous marks
  go in the one `mm_sim_state` row (so they survive restarts); hourly rows hold only totals.
- Expiry is the session close from the XNYS calendar. Settlement happens at the close, with no 16:15 extension for
  SPY/QQQ.
- Quotes that come back without both sides keep the previous poll's quote, as `frames_from_recording` does.
- The Rust port matches Python on `tests/fixtures/options_golden.json`. Pricing/greeks agree to a worst relative gap
  of 4e-14. The snapshot pipeline (forward, smile fits, theo, greeks, fills, hedge, mark, ledger) agrees to 1e-7.
- Measured live, read only (2026-10-13 04:57 ET, market closed):
  - SPY discovery returned 988 contracts in one page; the window was 80 contracts. TSLA: 108 and 72.
  - One poll step takes 0.4–1.1 ms.
  - About 24 KB per underlying with no positions.

**Placement.** A new task in the existing process, like the MM recorder. It needs no new machine and no scheduler. It runs only during the XNYS session (calendar already in the engine) plus 15 minutes for SPY/QQQ.

**Polling and rate budget.** Basic allows 200 requests/min per key, and the IEX stream plus the engine's existing REST already share that key.

| Call | Cadence | Requests/min |
|---|---|---|
| Chain discovery at 09:25 ET: one snapshot per underlying with `expiration_date_gte=today&expiration_date_lte=today+7` and `strike_price` ±6% (1–2 pages each) | daily | ~10/day |
| Poll: one `GET /v1beta1/options/snapshots/{U}?feed=indicative&expiration_date_gte=E1&expiration_date_lte=E2&strike_price_gte=..&strike_price_lte=..` per underlying, nearest 2 expiries, ±10 strikes, ~84 contracts, 1 page | every 30 s | **10** |
| Optional faster poll for SPY/QQQ | every 15 s | +4 |
| Underlying price | existing IEX stream | 0 |
| Flow volume | `dailyBar.v` difference between polls, per contract, from the same response | 0 |

- **Total: about 10–14 requests/min, 5–7% of the budget.**
- On 429, back off exponentially and skip polls. Never retry in a tight loop.
- A per-key token bucket shared with the rest of the engine is recommended. This work hit 429s at 60/min because other consumers were using the key.
- Do **not** pull historical trades live: SPY alone is about 80 pages of 10k prints per day.

**Memory** (256 MB machine, ~150 MB free):

| Item | Size |
|---|---|
| Per contract: symbol (inline 24 B), K, expiry, call flag, bid/ask/sizes, mid, IV, theo, 4 greeks, position, last dailyBar.v, ~20 × 8 B | ≈ 200 B |
| 5 underlyings × 84 contracts = 420 contracts | ≈ 85 KB |
| Smile fit per expiry: 3 coefficients + k range + previous fit | < 100 B × 10 |
| One poll response: ~84 contracts × ~650 B JSON ≈ 55 KB | parsed with serde into structs, then dropped |
| Per-minute UI series (P&L, net delta, vega, gamma, contracts) × 390 min × 5 underlyings × 8 B × ~6 | ≈ 94 KB |
| Ledger + fills ring buffer (last 500 fills × 64 B) | ≈ 32 KB |
| **Total steady state** | **< 1 MB** (budget 5 MB) |

**CPU, IV and surface fit.**

- Per expiry: ~21 IV solves (60-step bisection; Newton with a bisection fallback is faster), one 3×3 weighted least-squares solve, and 84 Black-76 prices plus greeks.
- Python/numpy cost: 4.6 ms per expiry. Rust should be about 50–100× faster, roughly 0.05–0.1 ms, so 10 expiries per poll come to under 1 ms.
- The synthetic order handling is O(orders), a few thousand per minute at most.

**State and persistence.**

- Positions, stock hedge, ledger and cash live in the engine's existing SQLite.
- Expiring contracts settle at intrinsic at the 16:00 close.
- Other positions carry overnight and are re-marked at the first poll. Overnight gaps then show up in the vega/delta lines, which the prototype does not test.
- Daily stats roll into the history retention scheme (90 days full, then hourly).

**Config.**

- New `options.toml`, or a section of `mm.toml`, with the `PARAMS` numbers and their citations.
- Defaults: underlyings, poll seconds, strikes, expiries, limits.

**MARKET MAKING screen → CITADEL · OPTIONS view.**

- **Headline:**
  - P&L today and month to date
  - contracts/day
  - orders
  - edge per contract
  - PFOF paid (total and per contract)
  - fees
  - net P&L per contract
- **Attribution bar:** edge | delta (options + stock) | gamma | theta | vega | residual | PFOF | fees | hedge cost.
- **Risk:**
  - net delta (shares and $)
  - net vega ($/vol pt) against its limit
  - net gamma ($ per 1%) against its limit
  - per underlying
- **Routing:** auction / lit / declined / limit / lost, and the share of auctions improved by others.
- **Chain panel** (candlestick-style per contract is overkill): smile chart per expiry, with mid IVs as dots and the fitted curve as a line, plus the ATM IV per expiry.
- **Data health:** quote age (`now − latestQuote.t`), indicative-feed badge, requests/min used.

## 6. Honest limitations

- **Indicative, not OPRA.**
  - Quotes are a "derivative" of OPRA, and trades are 15 minutes delayed. We could not measure quote latency with the market closed.
  - With OPRA (Algo Trader Plus) the same code would read the real NBBO.
  - The latency slider and "Citadel mode" timing ideas cannot be calibrated on this feed.
- **No historical quotes.** Multi-day backtests rebuild the NBBO from trade-implied IVs plus a snapshot-measured spread table. The table was measured at the close, when spreads are wider, so $3+ options look wider than intraday.
- **No auction participation data.**
  - Prints show that an auction happened (condition `a`) and the exchange. They do not show the initiator, the responders, the stop price, or whether the customer was retail.
  - Our improve probability, allocation and lit share are rule-based (Cboe 5.37) or assumed.
  - In `--flow auction`, the side inferred from print vs mid biases edge upward.
- **Synthetic retail flow.**
  - Sizes and sides come from [BPS] (2019–2021 data).
  - The contract mix follows the whole tape, institutional flow included, not retail-only. That gives fewer calls than BPS's 69%.
  - No information content or toxicity is modeled: retail flow is assumed independent of future moves.
- **Simple IV model.**
  - One quadratic in k per expiry, Black-76 (European) on an implied forward, ATM IV in calendar time.
  - No term-structure coupling, no event/earnings vol, no early exercise.
  - 0DTE in the last minutes is fragile. T is floored at 60 s, and the smile fit is skipped once T = 0.
- **Scale.**
  - With these shares the book trades about 200k contracts/day across the five names, which is Citadel-scale for this subset. P&L scales linearly with `wholesaler_share`, apart from limits and the auction lottery.
  - Inventory P&L (theta/gamma/vega) dominates the daily number and swings with realized vs implied vol. A 5-day sample is far too short to call it an "edge".
- **Not modeled:**
  - multi-leg orders
  - index options (no PFOF)
  - 101+ contract PFOF tiers
  - break-up credits
  - marketing-fee rebates
  - the capital charge
  - overnight carry (the prototype is day-flat with mark to theo)
