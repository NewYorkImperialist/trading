# Trading Lab

A local autonomous experiment: Rust owns scheduling, orders and SQLite; Python produces daily features and a small ridge model; React shows forward results and historical evaluation. No LLM API, live-trading switch, hosted service, or deployment. Runs comfortably on an M1 with 8 GB RAM. **Paper money only.** Educational experiment; not financial advice.

## Start here

Dependencies: Rust stable, Python 3.12, Node 22.12+ (or 24 LTS). From this directory:

```sh
./scripts/setup.sh
cargo run -- demo
```

Open http://127.0.0.1:8080. Demo uses synthetic fixtures and its own `data/demo.sqlite`. It never calls Alpaca. Stop the foreground service with Ctrl-C, or run `./scripts/stop.sh demo` (`./scripts/stop.sh paper` for the paper service). The dashboard does not run the scheduler; closing the tab does not stop it.

The dashboard build uses pnpm (or `corepack pnpm`, falling back to npm). To build with a specific Node install, run `NODE_HOME=/path/to/node ./scripts/dashboard.sh`.

## Your Alpaca account

1. Create a free [Alpaca Paper Only account](https://app.alpaca.markets/signup). Skip live brokerage onboarding and paid data upgrades. In the account switcher (Alpaca logo), choose **New Paper Account**, name it **Paper Lab ML**, and set funds to **10000**. Select this account. Leave any other accounts untouched.
2. Overview → API Keys → Generate New Keys. Verify the endpoint is `https://paper-api.alpaca.markets/v2`. Copy the key ID and secret directly into a local `.env` (copy `.env.example` if it does not exist). Never paste secrets into chat. `chmod 600 .env`. `.env`, databases and control tokens are ignored. The backend loads the file; the frontend never receives broker credentials.
3. Run the read-only check, fetch history, train, explicitly activate the initial candidate, then start:

```sh
cargo run -- check
.venv/bin/python python/lab.py fetch --start 2020-01-01
.venv/bin/python python/lab.py train
# The training command prints its candidate path. Select that exact path:
.venv/bin/python python/lab.py activate --model models/REPLACE_WITH_CANDIDATE.json
.venv/bin/python python/lab.py backtest > data/backtest.json
cargo run -- paper
```

**This workspace already has real downloaded history and the initial activated model.** You can skip fetching/training/activation unless intentionally starting a new experiment. The read-only check verified $10,000 equity and cash with no positions or orders. No order execution has yet been verified.

The service refuses a dirty starting account, another account identity, unmanaged orders, blocked accounts, shorts, stale data, or unresolved submissions. It does not reset Alpaca. After an experiment starts, do not reset its broker account or change its keys to another account; use a separate experiment directory and fresh account instead. Do not place manual orders in the designated account.

The dashboard's password field accepts a separate local **control token**, stored at `data/control-token`. Read it locally and paste into the dashboard when you need Pause/Resume or Stop/Enable new orders. This is not an Alpaca API key. Controls persist across restarts. Pause/Stop do not cancel existing orders or liquidate positions. Manage an explicit cancellation or sale in Alpaca only after stopping the service; manual orders will make reconciliation block subsequent automation.

## Architecture and modes

- `src/main.rs`: loopback HTTP service on port 8080, 60-second health/reconciliation loop, 30-minute exchange-session decision slots, broker REST integration and risk checks.
- `python/lab.py`: versioned JSON stdin/stdout subprocess interface (`protocol: 1`), XNYS exchange calendar, features, ridge fitting, inference, historical evaluation. Only a short-lived subprocess is started; no FFI or ML server.
- `dashboard/`: React/TypeScript production build served by Rust.
- `data/{demo,paper}.sqlite`: WAL SQLite, decisions, intents, exact broker execution activities, shadow fills, portfolio books, snapshots, controls, reconciliation state and errors. Back up all SQLite files together while stopped (WAL can contain recent state).
- `models/`: immutable candidate files and explicitly selected `active.json`. `docs/initial-evaluation.json` records the initial experiment metadata and frozen evaluation. Downloads and model artifacts remain local; no automatic uploads.

Historical mode is a Python command, separate from both forward databases. Demo fixtures are never used for model fitting or real-data backtests. No scheduled retraining: activation is an explicit local command after evaluation. Changing the universe requires retraining and a new experiment, not a hot configuration edit.

## Strategy definitions

Default universe: SPY, QQQ, IWM, DIA, TLT. Configure up to five US stock/ETF symbols and a lower allocation limit in `config.toml`. Each book starts at $10,000. Long only, cash allowed, no leverage, integer shares in forward trading, at most 20% of portfolio value per symbol **when sizing new purchases**. Price appreciation can cause allocation drift; it is shown as exposure rather than silently forcing a sale.

All signals use the **previous completed exchange session's close**, never the current day's unfinished bar. Features are 1-, 5-, and 20-session returns, 20-session daily-return volatility and distance from the 20-session simple mean. Completed daily history is all-adjusted; execution marks are raw, current IEX trades.

- **ML:** ridge regression with fixed penalty 10 and train-only standardization. Predicts next-open to following-open return (one session). Target 20% per symbol when output exceeds 0.001 (0.10%), otherwise target zero. The score is an uncalibrated return estimate, not a confidence probability.
- **Rule:** target 20% when previous close exceeds its 20-session mean; otherwise zero. Intended holding period continues until a later daily rule changes.
- **Benchmark:** buy each symbol up to 20% once at the first eligible fresh-price check, then hold. No periodic forced rebalance.

Check at session open and every 30 minutes until close. A daily cutoff is processed once; later checks record holds and update marks. Positive allocations are topped up only on a new daily signal; zero targets sell held whole shares. Predictions do not force liquidation after exactly one day: the next daily signal determines whether to continue holding. Pending orders block ML rebalancing. Sales do not finance simultaneous purchases until their proceeds appear in reconciled cash; cash may therefore remain idle until another day's signal. Rejected/canceled IOC proposals are not resubmitted on the same signal. Holding cash is a valid result.

## Isolation and execution

Alpaca currently permits up to three paper accounts, confirmed in this account's signup UI and [official guidance](https://alpaca.markets/learn/start-paper-trading). This release deliberately uses **one designated ML paper account**, with separate rule and benchmark shadow books, so no shared strategy can sell another's shares. Multiple-account integration is a future extension, not something the lab silently assumes.

Alpaca orders are regular-session whole-share **IOC limit orders**. Buy limits are up to 10bp above the fresh trade, rounded down to cents; sell limits are up to 10bp below, rounded up. Unfilled remainders cancel. Sizing reserves 20bp cash headroom and sizes allocations against the buy price bound. These bounds prevent buying through unlimited gaps; fills are not guaranteed. Use actual `FILL` account activities for partial and full execution records. Alpaca simulates execution using its own quote/fill engine, which differs from the data feed used for decisions.

Shadow fills are immediate at the fresh IEX trade plus 10bp for buys/minus 10bp for sells, without volume/queue modeling; the 10bp includes an assumed all-in cost. Fractional quantities can exist after corporate actions, though new orders are whole shares. Shadow cash dividends accrue using quantities held before the ex-date, enter equity as a receivable, and become available cash on the payable date. Corporate actions are queried using the verified free endpoint. Non-cash actions (splits, mergers, name changes, etc.) stop new orders for explicit book review rather than silently corrupting positions. Automatic non-cash action processing is a known limitation. Broker equity reflects Alpaca's own processing; dividend timing may differ.

**Alpaca versus shadow differences include execution and accounting assumptions, not just strategy quality.** Average-cost realized trade P&L excludes dividend income; shadow income and receivables are separate. This lab is not tax accounting.

## Data and historical evaluation

[Paper Only entitlement](https://docs.alpaca.markets/us/docs/paper-trading) provides IEX data. [Market-data FAQ](https://docs.alpaca.markets/us/docs/market-data-faq) and [historical bars](https://docs.alpaca.markets/us/reference/stockbars) describe feed/adjustment controls. Every request explicitly selects **IEX**, a single exchange, not full-market coverage. No SIP subscription is assumed. Missing/stale IEX trades (default over 180 seconds) block new orders; the dashboard shows source, feed, raw timestamps and age. Sparse IEX activity can prevent a decision at the opening check; another check may succeed. No fallback silently substitutes synthetic or paid data.

Initial real download: 1,560 common sessions, July 27, 2020–October 9, 2026. Alpaca returned no earlier IEX bars for this request; the lab records the actual range. Fixed 60% training / 20% validation / 20% final-test chronological partition, two-session purges at boundaries so labels never cross splits. All feature windows end at signal close; fills occur at the next open. Train means/variances and regression weights are fit only on training rows. Validation and test use the same frozen model; no search, final-test tuning or cherry-picking.

Backtests use **all-adjusted normalized total-return price units**, including corporate-action adjustment, and fractional normalized units (not raw share counts). They apply 10bp costs each side; dividends are implicit in total-return prices and are not added twice. Buy-and-hold uses the same costs and allocation limits. Forward books use raw whole shares plus explicit cash dividends instead. Different trade timing (next open in backtest versus first eligible check forward), adjusted-unit rounding and dividend reinvestment/timing mean historical curves are not precise predictions of paper results. No point-in-time correction archive is available: Alpaca history may be revised, the fixed ETF universe has selection bias, and provider-adjusted data is not a full corporate-action simulator.

Initial frozen test after costs: ML +6.94% (maximum drawdown −2.25%), rule +0.74% (−9.78%), benchmark +20.61% (−7.25%). These are **historical backtests**, not forward paper profits. Detailed ranges, feature names, parameters, hash, training timestamp, version and curves are saved in `docs/initial-evaluation.json` and the active model. Benchmark outperformed ML; parameters were not tuned to reverse that result.

## Recovery and safeguards

The trading base URL is hard-coded to `https://paper-api.alpaca.markets`; market data uses a separate hard-coded host. No endpoint override or live mode exists. Redirects are disabled for authenticated Rust requests. See [supported orders](https://docs.alpaca.markets/us/docs/orders-at-alpaca) and [client order identifiers](https://docs.alpaca.markets/us/docs/working-with-orders).

An intent is committed before its one POST. Deterministic client IDs include daily cutoff, symbol and side; SQLite uniqueness survives restarts. An ambiguous network response is **not blindly retried**. The next reconciliation looks up that exact client ID; unresolved/404 intents remain blocked. This deliberately favors missing a fake trade over duplicating one. If a POST never reached Alpaca, inspect the broker and local intent before manually resolving it; there is no automatic destructive reset or retry button. Partial fills remain pending until their broker order is terminal. Unknown statuses block. GET retries are bounded (three attempts with backoff for 429/server errors), all requests have timeouts, and failures are summarized without headers/secrets.

A file lock prevents two schedulers for the same mode. Reconciliation runs on startup and each minute. There is no catch-up queue: on wake the calendar computes the current session slot, stale quotes block, broker state is reconciled, and only the current daily signal is eligible. Missed checks are not replayed. During Mac sleep the bot does not operate; already-submitted orders can still fill at Alpaca. Closing the process prevents new submissions but is not a broker cancellation.

## Tests and verification

```sh
cargo test
.venv/bin/python -m unittest discover -s tests -v
./scripts/dashboard.sh
cargo run -- check
```

Automated coverage includes future-feature leakage, target execution chronology, split purging, training-only preprocessing, holiday/early-close/DST calendar behavior, missed-slot calculation, cost accounting, paper endpoint enforcement, cash/position limits, duplicate persistent intents and pending partial/ambiguous states. Additional local HTTP checks cover controls, mode isolation and exclusive scheduling. Credentials enabled actual history, read-only account and corporate-action retrieval. **Actual order submission, fills, entitlement under other accounts, and real sleep/wake execution have not been verified.** Broker failure behavior uses local fixtures rather than claiming real execution success.

## Running on Fly.io

`Dockerfile` and `fly.toml` run one machine (shared-cpu-1x, 256 MB plus 512 MB swap) with a 1 GB volume at `/app/var`; `data/` and `models/` are symlinks into it. There is no public IP. Open the dashboard with `fly proxy 8080:8080` and browse to http://127.0.0.1:8080.

Set broker secrets with `fly secrets set` (or `fly secrets import`), then `fly deploy --ha=false`. Keep exactly one machine. A new machine waits and does nothing until `/app/var/READY` exists. To move an existing experiment, stop the local service after market close, then run `./scripts/fly-migrate.sh`; it uploads the SQLite files, history, control token and models, marks the volume ready and restarts. Never run the local paper service again after migrating. Fly takes daily volume snapshots (5-day retention).

To save cost, `.github/workflows/fly-market-hours.yml` starts the machine at 12:07, 12:37 and 13:07 UTC and stops it at 21:43 UTC on weekdays. It needs a `FLY_API_TOKEN` repository secret (`fly tokens create deploy -a paper-lab-jl`). In public repositories GitHub disables scheduled workflows after 60 days without activity; the workflow re-enables itself on each run to prevent this. If runs ever stop appearing in the Actions tab, re-enable it there. A Cloudflare Worker in `cloudflare/fly-starter` is an independent backup: it starts the machine at 12:23 and 13:17 UTC and stops it at 22:13 UTC on weekdays, using its own app-scoped Fly token (`wrangler secret put FLY_API_TOKEN`). Deploy it with `pnpm install && pnpm run deploy` in that folder. While stopped, the dashboard is unavailable; start it with `fly machine start` if needed.

## Optional launchd and Linux migration

Do not run launchd and a foreground paper process together. A template is in `docs/com.paperlab.plist.example`; edit absolute paths, then copy it yourself to `~/Library/LaunchAgents/com.paperlab.plist` and load with:

```sh
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.paperlab.plist
# Stop and unload:
launchctl bootout gui/$(id -u) ~/Library/LaunchAgents/com.paperlab.plist
```

No launchd job or power setting has been installed/changed. launchd does not keep a sleeping Mac awake. Use logs only for sanitized operational messages. On Linux, copy the source plus local model/data files securely, recreate `.venv`, build Rust/React, keep port 8080 bound to loopback, and run the binary in a systemd service with this directory as its working directory. Access remotely through an SSH tunnel. A new host must not run concurrently with the Mac against the same account. No Docker, Redis, Kubernetes or deployment is required.

## License

MIT. See `LICENSE`.
