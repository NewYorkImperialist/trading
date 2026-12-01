# Trading Lab

> **Archived 2026-11-30.** The lab ran live on paper money from 2026-10-12 to 2026-11-30 and has been shut down. Results and lessons are in [FINDINGS.md](FINDINGS.md); the final data snapshot is in the [`final-data` release](../../releases/tag/final-data). The rest of this README describes the lab as it ran.

A paper-money trading lab. One Rust service runs an intraday stock bot, a 24/7 crypto bot and a set of simulated market makers. Python trains small models and runs research. A Svelte dashboard, also packaged as the **Trading Lab** desktop app, shows everything live. **Paper money only:** the trading host is hard-coded to Alpaca's paper API, and no live mode exists. This is an educational experiment, not financial advice.

The question it is built to answer: **does an active trading bot beat a same-policy random picker, live, after costs?**

## What runs

Everything runs in one process, `paper-lab day`, on one Fly machine (see [Running on Fly.io](#running-on-flyio)).

**Stock day bot** (`src/day.rs`, `day.toml`). This is a $100,000 Alpaca paper account on a 30-symbol universe: index and sector ETFs plus large caps.
- **Decision slots:** every 15 minutes from 09:45 to 15:30 ET. The bot holds its top 5 picks at 10% each and is long only.
- **Hysteresis:** a pick stays while its score is above half the threshold, or for at least 3 slots.
- **Flat every day:** it starts closing at 15:50 (10 minutes before an early close), switching to market orders in the last 5 minutes. The close-out runs even if reconciliation fails.
- **Model:** a ridge model on 10 features from 5-minute bars (`python/intraday.py`). Live inference is in Rust (`src/intraday.rs`), verified against Python.
- **Prices:** streamed from Alpaca's IEX websocket (`src/stream.rs`). If the stream is stale for more than 60 seconds, the bot falls back to REST.
- **Orders:** IOC limit orders priced from the live quote. Unfilled remainders are re-priced up to 3 times, and each retry is a new intent sent only after the previous order is final.

**Simulated stock books.** These are shadow books, not orders: the same prices, slots, 5bp cost and 15:50 close-out as the real bot. They run after the real slot.

| Key | Name | Rule |
|---|---|---|
| `random` | Random picks | The bot's own scores shuffled each slot, same policy. This is the yardstick. |
| `dip` | Buy the dip | Worst 5 by 60-minute return |
| `top2` | Top-2 momentum | Best 2 by 60-minute return, 25% each |
| `yolo` | YOLO | Top 5 long and bottom 5 short by model score, 2x gross |
| `short` | Shorts only | Bottom 5 by model score |
| `pairs` | Pairs | Correlated pairs at \|z\| > 2.5, exit at z = 0, dollar-neutral |
| `scan` | Most-active scan | The bot's policy on the day's 40 most-active stocks |
| `challenger` | Challenger model | Last night's retrained model |
| `challenger_cal` | Challenger + calendar | Same, plus time-of-day and weekday features |
| `patient` | Patient | `challenger_cal` scores, trading less: decides hourly (09:45 … 14:45), enters above the 99.5th-pct validation score (`threshold_q995`), top 5 long at 10%, holds while score > 0, 90-minute minimum hold. Flat until the model has `threshold_q995`. Judged against `patient_random` |
| `patient_random` | Patient random | Patient's policy and timing on shuffled scores: Patient's own yardstick |
| `swing` | Swing | Holds for days (`python/research_swing.py` config `base/1d/hourly/q98/half/5/5`): `models/day-challenger-swing.json`, the base 10 features trained nightly on the next session's close, decides hourly (09:45 … 14:45), enters above its 98th-pct validation score, top 5 long at 10%, sells at the first decision 5 NYSE sessions after entry. **Carries overnight: exempt from the 15:50 close-out**, marked to market instead. Flat until the retrain writes the file. Judged against `swing_random` |
| `swing_random` | Swing random | Swing's policy, timing and overnight holds on shuffled scores: Swing's own yardstick |
| `benchmark` | SPY hold | |

`stop_loss_pct` in `day.toml` is an optional protective stop, applied identically to the real and shadow books. It is off by default.

**Crypto bot** (`src/crypto.rs`, `crypto.toml`). This is a separate $1,000,000 Alpaca paper account trading 13 USD pairs around the clock, on 15-minute slots.
- **Slow breakout** places real paper orders. It buys on a break of the 7-day high, exits on a 6% trailing stop, and holds up to 3 coins at a third each.
- **Simulated books:** Fast momentum, Random picks, Random (fast), Buy the dip, Mean reversion, Trend 4h, Hold BTC and Hold all 13. They pay 25bp plus half the spread.

**Market making, simulation only** (`src/mm.rs`, `src/mmsim.rs`, `src/wholesale.rs`, `src/retail_flow.rs`, `src/options_wholesale.rs`, `mm.toml`). No account is involved and no orders are placed.
- **Recorder:** records Kraken's public BTC-USD book: 1-second top-10 snapshots kept 21 days, plus every L2 update kept 2–3 days.
- **Simulated books, run 24/7 with all-time history:**
  - FANTASY: first in every queue.
  - CITADEL: a retail crypto wholesaler with synthetic retail and informed flow, toxicity routing, a fair value with a Coinbase lead, netting and hedging. Customers pay the app's spread (Robinhood Crypto 0.96%, of which the app receives 0.95%, as of 2026-06-15); the market maker keeps the rest and hedges on Kraken at its real spread plus taker fees. History from the old 3bp-reference model is kept as `citadel_ref3`. REAL SCALE uses Citadel's estimated retail crypto dollars per day (Robinhood app volume × an assumed 10% share).
  - REALISTIC: a Kraken maker with queue position, at 40ms, 1ms and 1µs.
  - CITADEL + MODEL (`citadel_fv`): CITADEL on the same orders with the learned fair value (`fv-btc-v1`, 5 s ridge, 26 features; `docs/fair-value-models.md`). The model is embedded in the binary (`src/fv/`) and bundled with the dashboard (`dashboard/src/fv/`), so it doesn't depend on the volume. Shown as a dashed series under CITADEL.
- **CITADEL · US STOCKS:** the wholesaler on live IEX stock quotes during market hours, reporting 605-style stats. These are internalization rate, price improvement per share, the effective-to-quoted spread ratio (E/Q) and net capture per share.
  - It competes for flow with three simulated rival wholesalers (RIVAL X/Y/Z). Each broker's router splits its orders at random by share. Every hour of sim time the router re-scores each wholesaler on E/Q and PI per share and moves share toward the better ones.
  - Starting shares come from Oct 2025 606 reports, and the elasticities from Ernst, Malenko, Spatt & Sun (SEC comment letter, 2023). Rivals raise or cut PI when they are behind or ahead.
  - **Order flow:** real retail prints by default (`src/retail_flow.rs`, `us_flow = "real"` in `mm.toml`). It polls delayed SIP trades (about 905 s behind live, ≤ 20 requests/min, about 6 in steady state), keeps sub-penny TRF prints, signs them with the Barber et al. midpoint rule or BJZZ, and keeps 35% as our flow. A danger model (`docs/real-retail-flow.md`) scales price improvement and limits in volatile moments; it never routes orders away. The desk falls back to synthetic flow on errors or lag, and the FLOW SOURCE badge shows which is in use.
  - The 605 stats and REAL SCALE cover only the flow we win. The FLOW SHARE and WHOLESALERS blocks show the split. History lives in the existing `mm_sim_state` and `mm_sim_hour` JSON, with no new tables.
- **CITADEL · OPTIONS** (`src/options_wholesale.rs`, `citadel_opt`): the retail options wholesaler of `docs/options-wholesaler.md`, live during market hours. It polls Alpaca's indicative option snapshots for SPY, QQQ, AAPL, NVDA and TSLA (nearest 2 expiries, ±10 strikes, every 30 s, plus a daily discovery call).
  - **Rate budget:** the key is shared with the stock bot, so the module keeps at least 4 s between its requests (≤ 15/min, about 10/min in steady state) and pauses exponentially on 429. Its errors are logged and skipped and never reach the trading loop.
  - **Model:** its own smile fit and Black-76 theo, synthetic retail flow from tape volume, auction/lit routing with the one-tick rule, delta hedging off the IEX stream price, and P&L attribution that sums exactly to cash plus positions at theo. Expiring contracts settle at intrinsic at the close; the rest carry overnight.
  - **Parity:** `tests/fixtures/options_golden.json` (`python/options_wholesale.py golden`) checks the Rust port against Python.
  - **Storage:** history in `mm_sim_state`/`mm_sim_pts`/`mm_sim_hour` (positions only in the single state row). Memory is about 35 KB per underlying. Turn it off with `options_sim = false` in `mm.toml`.
- **Parity:** `dashboard/src/mm-sim.ts` is the same simulator for the in-browser LIVE SESSION mode. A fixture test keeps the TypeScript and Rust versions identical.

**Nightly retraining.** On weekdays at 17:10 ET the service runs `python/retrain.py`, which uses numpy only and peaks at about 118MB. It trains the three challenger recipes (base, calendar, swing) and writes them to `models/day-challenger*.json`. It never writes `models/day-active.json`. `python/promotion.py` gives read-only verdicts (PROMOTE / WAIT / REJECT). A challenger is judged on its gap to the live book and to its own random after matching market beta, Holm-corrected across every challenger judged at once, and the gap must survive dropping its best two days and come from enough trades. **Promoting a model is a manual, user-confirmed step.**

## Dashboard and desktop app

- **Main terminal (`/`):** STOCKS, CRYPTO and MARKET MAKING modes. Keys 1, 2 and 3 switch between PORTFOLIO, MARKET and LEADERBOARD views.
- **Second-monitor view (`/aux`):** the same data in the same terminal theme.
- **Equity charts:** a Robinhood-style headline with value, range change, net since start, and cash and invested. Click any line, headline number or book row to select that book. A **luck range** band shows where random picking plausibly lands.
- **Leaderboard ("who's beating random"):** each book's per-session return minus the random book's, with wins and a sign-flip luck test.
- **Desktop app:** `desktop/` is a Tauri v2 app (`desktop/dist-app/Trading Lab.app`). It has two windows, and manages its own `fly proxy`. It has no menu-bar readout, Dock badge or notifications.

`dashboard/` uses Svelte 5 and Vite. Build it with `./scripts/dashboard.sh`. Run the dashboard tests with `cd dashboard && npm test`.

## Checking on it

```sh
scripts/checkup.sh            # scores vs random, live trading costs, crypto race, crypto fee check, MM data pull + backtest, promotion verdicts
scripts/checkup.sh --no-pull --skip-backtest
```

`checkup.sh` is read-only. It reuses an open tunnel on port 8080, or opens a temporary one. Once 2 full UTC days of the Kraken book are on the Mac, it runs the market-making backtest over those days by itself (about a minute, streamed hour by hour) and caches the result in `data/mm_fly/backtest/`; `--skip-backtest` only prints a cached result.

## Running on Fly.io

`Dockerfile` and `fly.toml` run **one** machine: app `paper-lab-jl` in iad, shared-cpu-1x, 256MB plus 512MB swap, and a 1GB volume at `/app/var`. `data/` and `models/` are symlinks into the volume. There is no public IP. Open the dashboard with:

```sh
fly proxy 18917:8080 -a paper-lab-jl    # then http://127.0.0.1:18917, or just open the Trading Lab app (not 8080: macOS's web filter breaks it; the app falls back to 28917, then 38917, if 18917 is ever taken)
```

- **Secrets:** `APCA_API_KEY_ID`/`APCA_API_SECRET_KEY` for the stock account and `CRYPTO_APCA_API_KEY_ID`/`CRYPTO_APCA_API_SECRET_KEY` for the crypto account. Import them from `.env` and `.env.crypto` with `fly secrets import`, and never print them.
- **Deploy:** `fly deploy -a paper-lab-jl --remote-only`. When uncommitted work is in the tree, deploy from a clean `git worktree`.
- **Budget:** the cap is about $3 a month, so stay on this machine and volume.
- **Uptime:** the machine runs 24/7 with restart-on-failure. `.github/workflows/fly-machine.yml` is a manual start/stop button.
- **First boot:** a new machine waits until `/app/var/READY` exists. `./scripts/fly-migrate.sh` uploads an experiment.
- **One host only:** never run the paper, day or crypto bot locally against these accounts.

**Retention keeps the volume from filling.**
- Equity history: every point for 90 days, then the last point per book per hour.
- Market-making simulation points: minute points for 30 days, then hourly.
- Recorder caps are set in `mm.toml`.

## Safeguards

- **Paper only:** the trading host is hard-coded, there's no endpoint override, and redirects are disabled for authenticated requests.
- **Clean start:** the bot requires a clean account starting at exactly the configured capital. It refuses unmanaged orders, other account identities and stale data.
- **Orders are never duplicated.** Each intent is committed before its one POST, and POSTs are never retried. A 4xx response means rejected, and a 404 lookup means not found. Ambiguous orders are resolved by looking up their exact client ID.
- **Pausing still allows exits:** risk-reducing exits go through while paused. Pause and Stop never cancel orders or liquidate positions.
- **Crashes don't stop trading:** each trading tick runs isolated, so a panic is logged and the loop continues. Order settling has a 10-second cap so the close-out can't stall.
- **Control token:** Pause/Resume and Stop/Enable need the local control token in `data/control-token` (for crypto, `data/crypto-control-token`). This is not an Alpaca key.

## Research

Research runs on the Mac. The scripts are `python/research_*.py`, `python/mm_backtest.py` and `python/montecarlo.py`. Downloads are regenerable and gitignored; `python/research_data.py fetch` re-creates them.

The standard for a strategy is the same everywhere: profitable after costs in both a validation and a test period, ahead of its own same-policy random book in both, significant on test, and enough trades.

So far nothing qualifies:
- The ridge model beats random, but loses after costs.
- Calendar features improve it, but it still loses after costs. They're running as `challenger_cal`.
- Trading less (`python/research_costs.py`) is the biggest lever but doesn't pass either; the best config (p 0.22) runs live as `patient`.
- Holding across days (`python/research_swing.py`) pays costs only on turnover; its recommended config runs live as `swing`.
- A nightly walk-forward replay of that live Swing recipe over three years (`python/research_swing_robust.py`) shrinks its edge over random to +1.7 bp/day (p 0.12), all of it after mid-2025, and to +1.0 (p 0.25) after beta to SPY.
- `python/idea_lab.py` screens new feature ideas (base + idea vs base, same policy as the live book, same bar) and appends a leaderboard to `data/idea_lab.json`; its first run tried 9 ideas and none passed.
- A wider universe (`python/research_breadth.py`, 30 → 149 liquid names) doesn't help. The intraday book's lead over random grows, but it comes from trading less than random, not from better picks; it loses more after costs. Swing's gaps stay noise.
- Pairs (cointegration, wide universe), intraday shorts (gap fade, relative-strength, VWAP fade), breakout, in-play, LightGBM and the crypto strategies all fail.
- An early market-making backtest shows adverse selection exceeding the spread captured at retail fees.

## Development

```sh
./scripts/setup.sh            # Rust, Python venv, dashboard deps
cargo run -- demo             # synthetic data, own sqlite, never calls Alpaca → http://127.0.0.1:8080
cargo test --release
.venv/bin/python -m unittest discover -s tests -v
cargo run -- check-day        # read-only account checks (no orders)
cargo run -- check-crypto
```

Dependencies: Rust stable, Python 3.12, Node 22.12+ with pnpm.

The original daily-ETF experiment (`paper` mode, `config.toml`, `python/lab.py`) is retired, but still builds and runs. Its frozen evaluation is in `docs/initial-evaluation.json`.

## License

MIT. See `LICENSE`.
