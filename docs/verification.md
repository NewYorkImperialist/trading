# Verification — October 12, 2026

- Rust build, React/TypeScript production build: passed.
- Rust: 10 tests passed. Python: 8 tests passed.
- Verified actual authenticated Alpaca paper balance: $10,000 equity and cash; no positions/orders.
- Actual IEX history retrieved for five ETFs: 1,560 common daily sessions, 2020-07-27 through 2026-10-09. Pagination exercised.
- Initial ridge candidate trained once on the training partition; coefficients were not retuned. Historical evaluator accounting was corrected to use fractional adjusted units and match forward top-up/exit holding logic. Final frozen results are in initial-evaluation.json.
- Inference verified with the real last 63 daily bars for all five symbols and the October 12 information cutoff.
- Free corporate-actions retrieval verified with real cash-dividend records. Dividend entitlement/payment accounting tested with local fixtures.
- Dashboard inspected in a browser in separate demo and paper modes. Protected controls tested locally; token absent/wrong-origin requests rejected.
- Paper process restarted and reconciled from saved state; final dashboard has three $10,000 portfolios, enabled new orders and no errors. No order intents exist at verification time. A mode-specific PID and exclusive lock are present.

Not verified: actual order submission, actual partial/full broker fills, current regular-session IEX freshness at the opening check, broker-side timeout/rate-limit responses, physical Mac sleep/wake, launchd, Linux deployment. Order state failure tests are local persistence/status fixtures, not a simulated full Alpaca HTTP server. No paid services were introduced. No real-money orders, account reset, system power changes, or launchd installation occurred.

Known limitation: non-cash corporate actions block new orders for explicit book review. Paper and shadow execution assumptions differ; historical total-return units differ from raw whole-share forward books.
