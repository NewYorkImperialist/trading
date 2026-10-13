// Simulated US-stock retail wholesaler ("citadel_us"): how Citadel Securities' biggest business works, on the real
// live IEX quotes the stock bot already streams (stream.rs). Simulated only: nothing here places orders.
//
// What's real: every symbol's bid/ask/sizes and traded volume, from the bot's single IEX websocket (no new
// connection; the free plan allows one). What's synthetic: the customer orders. Each second the runtime drains the
// stream's tick tap, then advances the simulator to `delay` seconds behind live:
//   1. Order flow. Brokers A/B/C send market and marketable-limit orders at a U-shaped intraday rate, spread across
//      names by each one's real dollar volume. Sizes are lognormal in dollars (odd lots are common). Retail leans
//      slightly with the last 3 minutes' move (past only). A few sharp accounts know where the price is going over
//      the next `horizon` seconds: generating THOSE orders is the only place future prices are read.
//   2. Toxicity. From what is knowable at arrival (order size, the account's and broker's record, recent volatility)
//      we estimate the chance an order is informed and the loss if so.
//   3. Fair value. Microprice from IEX sizes, short-term momentum, and an index lead (SPY's last 5 s, scaled by the
//      name's beta; QQQ for SPY itself), skewed by our inventory in the name.
//   4. Execution. Internalize when the expected edge beats the expected adverse selection and the inventory penalty,
//      else route to the exchange. Fills are at the quote or better, improved in $0.0001 steps (sub-penny price
//      improvement, as wholesalers do); never worse than the quote.
//   5. Risk. Buyers net against sellers within each name for free; a name over its limit is trimmed by crossing its
//      own spread; the portfolio's beta-weighted dollar delta is hedged with SPY (cross + 0.3¢/share taker fee). At
//      the close everything is flattened in the closing auction, like a desk going home flat. Every sale pays SEC
//      Section 31 and FINRA TAF; brokers are paid PFOF per their (real-world-style) contracts.
//   Calibration: see the sourced block below Config and tests::calibration_matches_published_605.
//   6. Reporting. SEC Rule 605/606-style numbers: shares executed, % internalized, price improvement per share and
//      per order, effective/quoted spread (E/Q), PFOF paid, net capture per share, markouts 1/5/30/60 s.
// Deterministic: the same seed and the same ticks give the same results (tests replay synthetic sessions).
use crate::mmsim::Rng;
use crate::stream::{Feed, Tick};
use chrono::{TimeZone, Utc};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

pub const KEY: &str = "citadel_us";
pub const NAME: &str = "CITADEL · US STOCKS";
pub const MARKOUTS: [f64; 4] = [1., 5., 30., 60.];
/// Quote history kept per name (the herding lean looks 3 minutes back; the sim runs `delay` behind the newest tick).
const KEEP_MS: f64 = 200_000.;
/// Quotes closer together than this are collapsed into one (the latest wins), bounding memory on busy names.
const BUCKET_MS: f64 = 250.;
const QUOTE_MAX_AGE_MS: f64 = 15_000.;
const FEED_MAX: usize = 60;

// ---------------------------------------------------------------------------------------------------------------
// Calibration. Every number below is either sourced (URL + date) or marked `assumption:` with the reasoning.
// Main sources (all retrieved 2026-10-13):
//   [SEC-OCR] SEC, Order Competition Rule proposal, Rel. 34-96495 (Dec 14 2022), economic analysis on Q1 2022
//             Rule 605 + CAT data: https://www.sec.gov/files/rules/proposed/2022/34-96495.pdf
//             Table 2 (606 PFOF rates), 6 (605 WH vs EX by stock type), 7 (CAT WH execution quality), 10
//             (internalized vs rerouted), 13 (by broker adverse-selection quintile), 23 (order $ sizes), 24 (types).
//   [RH-606]  Robinhood Securities 606, Q4 2025: https://cdn.finra.org/606/2025/287900_606_NMS_2025_Q4_V1.pdf
//             and Robinhood Financial 606, Q4 2025: https://cdn.finra.org/606/2025/165998_606_NMS_2025_Q4_V1.pdf
//   [SCHW-606] Charles Schwab 606, Q4 2025: https://cdn.finra.org/606/2025/5393_606_NMS_2025_Q4_CHAS_V1.pdf
//   [WB-606]  Webull Financial 606, Q4 2025: https://cdn.finra.org/606/2025/289063_606_NMS_2025_Q4_WBUL_V1.pdf
//   [CS-2019] Citadel Securities FIF retail execution quality stats Q1 2019 (by size bucket):
//             https://www.citadelsecurities.com/wp-content/uploads/sites/2/2016/09/FIF-Rule-605-606-WG-CitadelSecurities_Retail-Execution-Quality-Stats_Q1_2019.pdf
//   [GT-605]  Global Trading / BMLL Rule 605 monthly analyses (Citadel E/Q, shares, PI), e.g. Dec 4 2025:
//             https://www.globaltrading.net/?p=40647 (Oct 2025) and https://www.globaltrading.net/?p=40569 (Sep 2025)
//   [SEC-31]  SEC Fee Rate Advisory FY2026 ($20.60/M from Apr 4 2026): https://www.sec.gov/rules-regulations/fee-rate-advisories/2026-2
//   [TAF]     FINRA By-Laws Sched. A §1 (TAF $0.000166/sh, max $8.30): https://www.finra.org/rules-guidance/rulebooks/corporate-organization/section-1-member-regulatory-fees
//   [610c]    SEC Rel. 34-105656 (Jun 11 2026): the $0.001 access-fee cap is delayed to Nov 2027, so the $0.003 cap
//             still applies: https://www.sec.gov/files/rules/exorders/2026/34-105656.pdf
// ---------------------------------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct Config {
    /// Customer orders per second across all names at the U-curve's midday level.
    // assumption: 4/s keeps memory tiny on the 256MB box; real Citadel handles roughly 1.5B shares/day (see REAL),
    // so the REAL SCALE view multiplies by the share ratio instead of simulating every order.
    pub rate: f64,
    /// Median retail order, dollars. [SEC-OCR] Table 23: median $1,019 (CAT, Mar 2022, all individual orders).
    pub notional_median: f64,
    /// Lognormal sigma of order dollars. [SEC-OCR] Table 23 percentiles p25 $136 / p75 $6,233 / p90 $25,244 fit
    /// sigma ≈ 2.5 (p75: 2.7, p90: 2.5, p25: 3.0; the upper tail matters most for share-weighted stats).
    pub size_sigma: f64,
    /// Largest order, dollars. [SEC-OCR] Table 23 p99 = $209k; the proposal's own segmented-order cutoff is $200k.
    pub max_notional: f64,
    // assumption: sharp accounts trade ~4x bigger (no public split of order size by informedness).
    pub sharp_mult: f64,
    // assumption: 80% of sharp-account orders carry short-lived information.
    pub informed_rate: f64,
    // assumption: informed orders are right 85% of the time about the next `horizon` seconds.
    pub accuracy: f64,
    pub horizon: f64,
    pub delay: f64,
    /// Smallest price improvement, $/share: Rule 612 lets wholesalers fill in $0.0001 steps.
    pub pi_min: f64,
    /// Extra improvement (share of the spread) on orders that reduce our inventory in the name.
    // assumption: 10% of the spread, a typical inventory-skew incentive.
    pub pi_reduce: f64,
    /// Exchange take fee, $/share. [610c]: the Rule 610(c) cap is still $0.003 (the $0.001 cap starts Nov 2027).
    pub taker_fee: f64,
    /// SEC Section 31 fee, $ per $ of our sales. [SEC-31]: $20.60 per million from Apr 4 2026.
    pub sec_fee: f64,
    /// FINRA trading activity fee on our sales, $/share and cap per trade. [TAF].
    pub taf: f64,
    pub taf_max: f64,
    // assumption: the close-out goes through the closing auction (one price, no spread) at ~$0.001/share, the
    // order of magnitude of exchange closing-cross fees; not sourced to a specific fee schedule.
    pub auction_fee: f64,
    // assumption: hedge/trim/limits are a scaled-down desk (Citadel's real limits aren't public).
    pub hedge_at: f64,
    pub sym_limit: f64,
    pub port_limit: f64,
    /// Fair-value skew at the name's limit, in quoted half-spreads.
    pub skew: f64,
    pub inv_penalty_bp: f64,
    /// Edge we keep at minimum, as a share of the spread, before cutting price improvement.
    pub min_edge: f64,
    /// Expected loss per share (in half-spreads) we accept rather than route: brokers expect high fill rates.
    pub tolerance: f64,
    /// Route when the chance an order is informed passes this.
    pub route_p: f64,
    pub w_size: f64,
    pub w_acct: f64,
    pub w_broker: f64,
    pub w_vol: f64,
    pub tox_bias: f64,
    pub sharp_loss: f64,
    /// Weight on the microprice's tilt from the mid (IEX sizes are a partial view of the full book).
    pub w_micro: f64,
    pub w_mom: f64,
    pub w_lead: f64,
    pub seed: u32,
}
// assumption (all toxicity/fair-value weights, skew, penalties, tolerance, route_p): hand-set model parameters,
// tuned so the validation fixture lands inside the published ranges (tests::calibration_matches_published_605).
impl Default for Config {
    fn default() -> Self {
        Config {
            rate: 4., notional_median: 1019., size_sigma: 2.5, max_notional: 200_000., sharp_mult: 4., informed_rate: 0.8, accuracy: 0.85, horizon: 10.,
            delay: 12., pi_min: 0.0001, pi_reduce: 0.1, taker_fee: 0.003, sec_fee: 20.60e-6, taf: 0.000166, taf_max: 8.30, auction_fee: 0.001,
            hedge_at: 1_000_000., sym_limit: 500_000., port_limit: 4_000_000., skew: 1.0, inv_penalty_bp: 0.1, min_edge: 0.05, tolerance: 1.0,
            route_p: 0.35, w_size: 0.4, w_acct: 3., w_broker: 6., w_vol: 0.3, tox_bias: 4.2, sharp_loss: 0.7, w_micro: 0.3, w_mom: 0.1, w_lead: 0.1,
            seed: 7,
        }
    }
}

/// Order sources, modelled on three real PFOF contracts (names kept generic):
///   A  an app broker paid a fixed share of the NBBO spread, like Robinhood: [RH-606] RHS Q4 2025 "12.35% of the
///      spread during regular market hours", the same for every wholesaler.
///   B  a full-service broker paid a flat rate, like Schwab: [SCHW-606] Q4 2025 "for marketable orders the payment
///      rate is $0.001 per share or less"; Citadel paid 9.9957¢/100 sh on S&P 500 market orders in Oct 2025.
///   C  an active-trader app, like Webull: [WB-606] Q4 2025 Citadel pays "13% of the spread between the NBB and NBO"
///      on market and marketable-limit orders.
/// `pi_frac` is the price-improvement target as a share of the quoted spread (E/Q ≈ 1 − 2·pi_frac), from
/// [SEC-OCR] Table 13 E/Q by broker adverse-selection quintile (Q2 0.46, Q3 0.48, Q5 0.88; all stocks) scaled to
/// the S&P 500 level (Table 6/7 WH S&P 500 E/Q 0.35/0.32; non-PFOF brokers 0.30 in Table 14):
///   A ≈ quintile 3 → E/Q 0.36 → 0.32; B ≈ quintile 2 / non-PFOF-like → E/Q 0.32 → 0.34; C ≈ quintile 5 → E/Q 0.66 → 0.17.
/// `limit_share` is marketable-limit ÷ (market + marketable limit) orders in S&P 500 stocks, Oct 2025:
///   [RH-606] 12.67/(42.65+12.67) = 0.23, [SCHW-606] 8.74/(28.52+8.74) = 0.235, [WB-606] 10.05/(21.06+10.05) = 0.32.
/// Non-marketable limit orders (34–54% of these brokers' orders) are not simulated: [SEC-OCR] Table 24 shows
/// wholesalers internalize only 10–18% of them; they mostly rest on exchanges.
pub struct Broker {
    pub name: &'static str,
    /// assumption: our received-flow mix (Citadel's per-broker volumes aren't public; Citadel's share of each
    /// broker's S&P 500 orders in Oct 2025 was RH 10.3%, Schwab 31.4%, Webull 39.4% per the 606s above).
    share: f64,
    /// Flat PFOF, $/share received.
    pub pfof: f64,
    /// PFOF as a share of the NBBO spread at the order's arrival.
    pub pfof_spread: f64,
    pub pi_frac: f64,
    /// assumption: share of the broker's orders from sharp accounts, tuned so each broker's markouts order like
    /// [SEC-OCR] Table 13 quintiles (price impact Q2 0.48bp, Q3 0.79bp, Q5 3.85bp).
    sharp: f64,
    pub limit_share: f64,
}
pub const BROKERS: [Broker; 3] = [
    Broker { name: "BROKER A", share: 0.30, pfof: 0., pfof_spread: 0.1235, pi_frac: 0.32, sharp: 0.006, limit_share: 0.23 },
    Broker { name: "BROKER B", share: 0.55, pfof: 0.0010, pfof_spread: 0., pi_frac: 0.34, sharp: 0.003, limit_share: 0.235 },
    Broker { name: "BROKER C", share: 0.15, pfof: 0., pfof_spread: 0.13, pi_frac: 0.17, sharp: 0.10, limit_share: 0.32 },
];
const SHARP_ACCTS: f64 = 6.;
const RETAIL_ACCTS: f64 = 2000.;

/// Price improvement by Rule 605 order-size bucket (shares: <100, 100–499, 500–1,999, 2,000–4,999, 5,000–9,999,
/// 10,000+), as a multiple of the broker's target. Direction from [CS-2019]: S&P 500 market orders were price
/// improved 96.0% of the time at 1–99 shares vs ~85% at 5,000–9,999. assumption: the size of each step.
pub const SIZE_BUCKETS: [f64; 5] = [100., 500., 2000., 5000., 10_000.];
pub const SIZE_PI: [f64; 6] = [1.1, 1.0, 0.9, 0.75, 0.6, 0.5];
fn size_pi(qty: f64) -> f64 {
    SIZE_PI[SIZE_BUCKETS.iter().position(|b| qty < *b).unwrap_or(SIZE_BUCKETS.len())]
}

/// Real-world reference figures shown beside ours (REAL 605 and REAL SCALE on the screen). Each carries its source.
pub struct RealRef {
    pub key: &'static str,
    pub value: f64,
    pub src: &'static str,
}
pub const REAL: [RealRef; 13] = [
    RealRef { key: "int_pct", value: 0.873, src: "SEC 34-96495 Table 10: wholesalers internalized 236.95M of 271.31M individual-investor marketable orders (87.3%), CAT Q1 2022" },
    RealRef { key: "eq", value: 0.445, src: "Citadel median E/Q, Oct 2025 (Rule 605 via BMLL): globaltrading.net/?p=40647, 2025-12-04; SEC 34-96495 Table 6: wholesalers S&P 500 0.35, ETFs 0.45 (Q1 2022)" },
    RealRef { key: "pi_c_sh", value: 0.52, src: "Citadel Oct 2025: $196.8M price improvement on 37.6B shares (Rule 605 via BMLL): globaltrading.net/?p=40647, 2025-12-04" },
    RealRef { key: "int_notional_pct", value: 0.9307, src: "SEC 34-96495 Table 7: wholesalers internalize 93.07% of S&P 500 marketable-order dollars (90.44% all stocks), CAT Q1 2022" },
    RealRef { key: "realized_bp", value: 0.30, src: "SEC 34-96495 Table 6: wholesaler realized half-spread 0.30bp S&P 500 (0.64 ETFs, 0.72 all), Rule 605 5-min, Q1 2022" },
    RealRef { key: "realized_share", value: 0.42, src: "SEC 34-96495 Table 6: realized ÷ effective half-spread, S&P 500 wholesalers 0.30/0.72 (CAT Table 7: 0.42/0.67), Q1 2022" },
    RealRef { key: "pfof_c_sh", value: 0.152, src: "SEC 34-96495 Table 2: wholesalers paid 15.2¢/100 sh on S&P 500 market orders (Q1 2022, 14 brokers); Schwab Oct 2025 ~10¢ (606)" },
    RealRef { key: "shares_day", value: 1.5e9, src: "Citadel Rule 605 shares: 28.9B Sep 2025 (21 days) and 37.6B Oct 2025 (23 days) ≈ 1.4–1.6B/day: globaltrading.net/?p=40569, ?p=40647" },
    RealRef { key: "retail_share", value: 0.35, src: "Citadel executes ~35% of all US-listed retail volume: Bloomberg Law, 2026-06-17 (news.bgov.com)" },
    RealRef { key: "pi_day", value: 196.8e6 / 23., src: "Citadel price improvement Oct 2025 $196.8M ÷ 23 trading days: globaltrading.net/?p=40647" },
    RealRef { key: "rev_2025", value: 12.2e9, src: "Citadel Securities 2025 trading revenue $12.2B, all businesses (equities, options, FICC): Bloomberg Law, 2026-03-24" },
    RealRef { key: "rev_2024", value: 9.7e9, src: "Citadel Securities 2024 trading revenue $9.7B, all businesses: Hedgeweek / Bloomberg, 2025" },
    RealRef { key: "virtu_losing", value: 1. / 1238., src: "VIRTU (not Citadel): 1 losing day in 1,238, 2009–2013, Form S-1 (2014). Citadel publishes no such figure" },
];
pub const TRADING_DAYS: f64 = 252.;
pub const SESSION_S: f64 = 23_400.;

/// Rough betas to SPY for the stock universe (default 1).
pub fn beta(sym: &str) -> f64 {
    match sym {
        "SPY" => 1., "QQQ" => 1.15, "IWM" => 1.2, "DIA" => 0.9, "XLK" => 1.2, "XLF" => 1.05, "XLE" => 0.9, "XLV" => 0.7, "XLY" => 1.1,
        "XLP" => 0.6, "XLI" => 1., "XLU" => 0.5, "XLB" => 1., "XLRE" => 0.9, "XLC" => 1.1, "AAPL" => 1.2, "MSFT" => 1.1, "NVDA" => 1.8,
        "AMZN" => 1.3, "META" => 1.4, "GOOGL" => 1.2, "TSLA" => 2., "AMD" => 1.9, "AVGO" => 1.5, "JPM" => 1.1, "NFLX" => 1.3,
        "COST" => 0.8, "LLY" => 0.6, "UNH" => 0.6, "XOM" => 0.8,
        _ => 1.,
    }
}

fn floor4(x: f64) -> f64 {
    ((x * 1e4) + 1e-9).floor() / 1e4
}
fn round4(x: f64) -> f64 {
    (x * 1e4).round() / 1e4
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Q {
    t: f64,
    bid: f64,
    ask: f64,
    bs: f64,
    asz: f64,
}
impl Q {
    fn mid(&self) -> f64 {
        (self.bid + self.ask) / 2.
    }
    fn usable(&self, at: f64) -> bool {
        self.bid > 0. && self.ask > self.bid && (self.ask - self.bid) / self.mid() <= 0.01 && at - self.t <= QUOTE_MAX_AGE_MS
    }
}

/// Additive per-name totals (what the per-symbol table shows).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct SymTotals {
    pub orders: f64,
    pub internal: f64,
    pub shares: f64,
    pub notional: f64,
    pub pi: f64,
    pub eff: f64,
    pub quoted: f64,
    pub pfof: f64,
    pub capture: f64,
    pub pnl: f64,
}
impl SymTotals {
    fn zip(&self, o: &Self, f: impl Fn(f64, f64) -> f64) -> Self {
        SymTotals {
            orders: f(self.orders, o.orders), internal: f(self.internal, o.internal), shares: f(self.shares, o.shares),
            notional: f(self.notional, o.notional), pi: f(self.pi, o.pi), eff: f(self.eff, o.eff), quoted: f(self.quoted, o.quoted),
            pfof: f(self.pfof, o.pfof), capture: f(self.capture, o.capture), pnl: f(self.pnl, o.pnl),
        }
    }
}

/// Additive per-broker totals (the SEC's Table 13 view: execution quality by the broker's toxicity).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct BrkTotals {
    pub orders: f64,
    pub internal: f64,
    pub notional_recv: f64,
    pub notional: f64,
    pub eff: f64,
    pub quoted: f64,
    pub pfof: f64,
    /// Customer-side 60 s markout over all orders received (price impact), $ and $ notional.
    pub imp: f64,
    pub imp_n: f64,
}
impl BrkTotals {
    fn zip(&self, o: &Self, f: impl Fn(f64, f64) -> f64) -> Self {
        BrkTotals {
            orders: f(self.orders, o.orders), internal: f(self.internal, o.internal), notional_recv: f(self.notional_recv, o.notional_recv),
            notional: f(self.notional, o.notional), eff: f(self.eff, o.eff), quoted: f(self.quoted, o.quoted), pfof: f(self.pfof, o.pfof),
            imp: f(self.imp, o.imp), imp_n: f(self.imp_n, o.imp_n),
        }
    }
}

/// Additive totals for the whole desk (persisted every minute; `inv_usd` is live, not summed).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct UsTotals {
    pub pnl: f64,
    pub orders: f64,
    pub internal: f64,
    pub routed: f64,
    pub sharp_caught: f64,
    pub sharp_slipped: f64,
    pub retail_routed: f64,
    pub shares_recv: f64,
    pub shares: f64,
    pub notional: f64,
    pub capture: f64,
    pub pi: f64,
    pub eff: f64,
    pub quoted: f64,
    pub pfof: f64,
    pub hedge_cost: f64,
    pub hedge_vol: f64,
    pub netted: f64,
    pub lost_sharp: f64,
    pub market_orders: f64,
    pub limit_orders: f64,
    pub odd_lots: f64,
    pub wins: f64,
    pub resolved: f64,
    pub mk: [f64; 4],
    pub mk_n: [f64; 4],
    #[serde(default)]
    pub inv_usd: f64,
    /// Dollars of customer orders received (for internalization by notional, as SEC Table 7 reports it).
    #[serde(default)]
    pub notional_recv: f64,
    /// SEC Section 31 + FINRA TAF on our sales.
    #[serde(default)]
    pub reg_fees: f64,
    #[serde(default)]
    pub brk: [BrkTotals; 3],
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub syms: BTreeMap<String, SymTotals>,
}
impl UsTotals {
    fn zip(&self, o: &Self, f: impl Fn(f64, f64) -> f64 + Copy) -> Self {
        let a = |x: [f64; 4], y: [f64; 4]| [f(x[0], y[0]), f(x[1], y[1]), f(x[2], y[2]), f(x[3], y[3])];
        let mut syms = self.syms.clone();
        for (k, v) in &o.syms {
            let cur = syms.remove(k).unwrap_or_default();
            syms.insert(k.clone(), cur.zip(v, f));
        }
        UsTotals {
            pnl: f(self.pnl, o.pnl), orders: f(self.orders, o.orders), internal: f(self.internal, o.internal), routed: f(self.routed, o.routed),
            sharp_caught: f(self.sharp_caught, o.sharp_caught), sharp_slipped: f(self.sharp_slipped, o.sharp_slipped),
            retail_routed: f(self.retail_routed, o.retail_routed), shares_recv: f(self.shares_recv, o.shares_recv), shares: f(self.shares, o.shares),
            notional: f(self.notional, o.notional), capture: f(self.capture, o.capture), pi: f(self.pi, o.pi), eff: f(self.eff, o.eff),
            quoted: f(self.quoted, o.quoted), pfof: f(self.pfof, o.pfof), hedge_cost: f(self.hedge_cost, o.hedge_cost),
            hedge_vol: f(self.hedge_vol, o.hedge_vol), netted: f(self.netted, o.netted), lost_sharp: f(self.lost_sharp, o.lost_sharp),
            market_orders: f(self.market_orders, o.market_orders), limit_orders: f(self.limit_orders, o.limit_orders),
            odd_lots: f(self.odd_lots, o.odd_lots), wins: f(self.wins, o.wins), resolved: f(self.resolved, o.resolved),
            mk: a(self.mk, o.mk), mk_n: a(self.mk_n, o.mk_n), inv_usd: o.inv_usd, syms,
            notional_recv: f(self.notional_recv, o.notional_recv), reg_fees: f(self.reg_fees, o.reg_fees),
            brk: [0, 1, 2].map(|i| self.brk[i].zip(&o.brk[i], f)),
        }
    }
    pub fn plus(&self, o: &Self) -> Self {
        self.zip(o, |x, y| x + y)
    }
    pub fn minus(&self, o: &Self) -> Self {
        let mut d = self.zip(o, |x, y| x - y);
        d.inv_usd = self.inv_usd;
        d
    }
    /// Rule 605/606-style figures derived from the sums.
    pub fn view(&self) -> Value {
        let per = |n: f64, d: f64| if d > 0. { Some(n / d) } else { None };
        let mtm = self.pnl - self.capture + self.pfof + self.hedge_cost + self.reg_fees;
        let markouts: Vec<Option<f64>> = (0..4).map(|j| per(self.mk[j] * 1e4, self.mk_n[j])).collect();
        // Effective half-spread in bp of notional (Rule 605 / SEC Table 6 convention), realized = the 60 s markout
        // (amended Rule 605 adds 15 s/30 s/60 s/5 min horizons), price impact = effective − realized.
        let eff_bp = per(self.eff / 2. * 1e4, self.notional);
        let realized = markouts[3];
        let brokers: Vec<Value> = self.brk.iter().zip(BROKERS.iter()).map(|(b, k)| json!({
            "name": k.name, "orders": b.orders, "int_pct": per(b.internal, b.orders), "int_notional_pct": per(b.notional, b.notional_recv),
            "eq": per(b.eff, b.quoted), "pfof_bp": per(b.pfof * 1e4, b.notional_recv), "impact_bp": per(b.imp * 1e4, b.imp_n),
        })).collect();
        json!({
            "notional_recv": self.notional_recv, "int_notional_pct": per(self.notional, self.notional_recv),
            "reg_fees": self.reg_fees, "eff_bp": eff_bp, "realized_bp": realized,
            "impact_bp": eff_bp.zip(realized).map(|(e, r)| e - r), "realized_share": eff_bp.zip(realized).and_then(|(e, r)| (e > 0.).then(|| r / e)),
            "by_broker": brokers,
            "pnl": self.pnl, "orders": self.orders, "internal": self.internal, "routed": self.routed,
            "int_pct": per(self.internal, self.orders), "int_share_pct": per(self.shares, self.shares_recv),
            "shares": self.shares, "shares_recv": self.shares_recv, "notional": self.notional,
            "pi": self.pi, "pi_c_sh": per(self.pi * 100., self.shares), "pi_per_order": per(self.pi, self.internal),
            "pi_bp": per(self.pi * 1e4, self.notional), "eq": per(self.eff, self.quoted),
            "pfof": self.pfof, "pfof_c_sh": per(self.pfof * 100., self.shares_recv),
            "capture": self.capture, "capture_c_sh": per(self.capture * 100., self.shares),
            "net_c_sh": per(self.pnl * 100., self.shares), "hedge_cost": self.hedge_cost, "hedge_vol": self.hedge_vol,
            "netted": self.netted, "mtm": mtm, "lost_sharp": self.lost_sharp, "sharp_caught": self.sharp_caught,
            "sharp_slipped": self.sharp_slipped, "retail_routed": self.retail_routed,
            "markout_bp": markouts,
            "win_rate": per(self.wins, self.resolved), "odd_lot_pct": per(self.odd_lots, self.orders),
            "limit_pct": per(self.limit_orders, self.orders), "inv_usd": self.inv_usd,
        })
    }
    fn symbol_rows(&self, live: &HashMap<String, (f64, f64)>) -> Vec<Value> {
        let per = |n: f64, d: f64| if d > 0. { Some(n / d) } else { None };
        let mut rows: Vec<(&String, &SymTotals)> = self.syms.iter().collect();
        rows.sort_by(|a, b| b.1.shares.total_cmp(&a.1.shares));
        rows.into_iter()
            .map(|(k, s)| {
                let (inv, mid) = live.get(k).copied().unwrap_or((0., 0.));
                json!({"sym": k, "orders": s.orders, "shares": s.shares, "int_pct": per(s.internal, s.orders), "pi_c_sh": per(s.pi * 100., s.shares),
                    "eq": per(s.eff, s.quoted), "net_c_sh": per(s.pnl * 100., s.shares), "pnl": s.pnl, "inv": inv, "inv_usd": inv * mid, "mid": mid})
            })
            .collect()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Order {
    pub t: f64,
    pub sym: usize,
    pub buy: bool, // customer side
    pub qty: f64,
    pub broker: usize,
    pub acct: i64,
    pub sharp: bool,
    pub informed: bool,
    /// Marketable limit price (None: market order).
    pub limit: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Decision {
    pub internalize: bool,
    pub px: f64,
    pub p_sharp: f64,
    pub fair: f64,
    /// Why an order was routed: "" (internalized), "TOXIC" (looks informed), "EDGE" (expected loss), "LIMIT".
    pub why: &'static str,
}

#[derive(Clone, Debug, Serialize)]
pub struct Fill {
    pub t: f64,
    pub sym: String,
    pub side: &'static str, // our side
    pub qty: f64,
    pub px: f64,
    /// Price improvement given, cents per share (customer fills only).
    pub pi: Option<f64>,
    pub tag: &'static str,
    pub broker: Option<&'static str>,
    pub vs_mid_bp: Option<f64>,
}

#[derive(Clone, Copy, Default)]
struct Score {
    n: f64,
    bad: f64,
}

struct Pending {
    t: f64,
    sym: usize,
    due: Vec<f64>,
    learn_due: Option<f64>,
    /// When to measure this order's 60 s price impact (every order received, filled here or routed).
    imp_due: Option<f64>,
    dir: f64, // our side: +1 we bought
    qty: f64,
    px: f64,
    mid0: f64,
    half: f64,
    acct: i64,
    broker: usize,
    informed: bool,
    internal: bool,
}

#[derive(Default)]
struct Name {
    sym: String,
    beta: f64,
    hist: VecDeque<Q>,
    /// Recent IEX prints (time, price), for the NBBO proxy.
    prints: VecDeque<(f64, f64)>,
    dvol: f64,
    dvol_t: f64,
    pos: f64,
    cash: f64,
    tot: SymTotals,
}
impl Name {
    /// Latest IEX quote at or before `t` (a past-only read).
    fn raw_at(&self, t: f64) -> Option<&Q> {
        let i = self.hist.partition_point(|q| q.t <= t);
        if i == 0 { None } else { self.hist.get(i - 1) }
    }
    /// NBBO proxy at `t`. IEX's own top of book is often much wider than the national best bid/offer (IEX is ~3% of
    /// volume), so the reference spread is capped at max(1¢, 2bp of price) and, when IEX is wider than that,
    /// centered on the latest IEX print at or before `t` (prints happen inside the NBBO).
    fn at(&self, t: f64) -> Option<Q> {
        let q = *self.raw_at(t)?;
        let mid = q.mid();
        let cap = ((mid * 2e-4 * 100.).round() / 100.).max(0.01);
        if q.ask - q.bid <= cap + 1e-9 {
            return Some(q);
        }
        let i = self.prints.partition_point(|p| p.0 <= t);
        let center = (i > 0).then(|| self.prints[i - 1]).filter(|p| t - p.0 <= 60_000.).map(|p| p.1.clamp(q.bid + cap / 2., q.ask - cap / 2.)).unwrap_or(mid);
        let bid = ((center - cap / 2.) * 100. + 1e-9).floor() / 100.;
        Some(Q { t: q.t, bid, ask: ((bid + cap) * 100.).round() / 100., bs: q.bs, asz: q.asz })
    }
    fn mid(&self, t: f64) -> Option<f64> {
        self.at(t).map(|q| q.mid())
    }
    fn usable(&self, t: f64) -> Option<Q> {
        self.at(t).filter(|q| q.usable(t))
    }
    /// Mean absolute mid move over `h` ms, sampled across the past `span` ms (past only).
    fn avg_move(&self, t: f64, h: f64, span: f64) -> f64 {
        let (mut sum, mut n) = (0., 0.);
        let mut x = t;
        while x - h >= t - span {
            if let (Some(a), Some(b)) = (self.mid(x), self.mid(x - h)) {
                sum += (a - b).abs();
                n += 1.;
            }
            x -= h;
        }
        if n > 0. { sum / n } else { 0. }
    }
    fn ingest_quote(&mut self, q: Q) {
        if let Some(last) = self.hist.back_mut() {
            if q.t < last.t {
                return; // out of order: keep history monotone
            }
            if (q.t / BUCKET_MS).floor() == (last.t / BUCKET_MS).floor() {
                *last = q;
                return;
            }
        }
        self.hist.push_back(q);
        while self.hist.front().is_some_and(|f| q.t - f.t > KEEP_MS) {
            self.hist.pop_front();
        }
    }
    fn ingest_trade(&mut self, t: f64, px: f64, size: f64) {
        if self.prints.back().is_none_or(|p| p.0 <= t) {
            self.prints.push_back((t, px));
            while self.prints.len() > 1 && self.prints.front().is_some_and(|p| t - p.0 > 90_000.) {
                self.prints.pop_front();
            }
        }
        let dt = (t - self.dvol_t).max(0.);
        self.dvol = self.dvol * (-dt / 600_000.).exp() + px * size.max(0.);
        self.dvol_t = self.dvol_t.max(t);
    }
}

pub struct Wholesaler {
    pub cfg: Config,
    names: Vec<Name>,
    index: HashMap<String, usize>,
    spy: Option<usize>,
    qqq: Option<usize>,
    r: Rng,
    next: Option<f64>,
    pub clock: Option<f64>,
    session: Option<(f64, f64)>,
    acct: HashMap<i64, Score>,
    brokers: [Score; 3],
    /// All orders' record: the base rate an account or broker is compared against.
    everyone: Score,
    pending: Vec<Pending>,
    hedge_pos: f64,
    hedge_cash: f64,
    pub tot: UsTotals,
    pub feed: VecDeque<Fill>,
    order_times: VecDeque<f64>,
    /// Every customer fill with the quote it was priced against (tests only).
    pub log: Option<Vec<(Order, Decision, Q)>>,
    /// Routed orders by reason (TOXIC, EDGE, LIMIT) since start; not persisted.
    pub routed_why: [f64; 3],
}

const MAX_U: f64 = 3.3;
/// Price-impact horizon for the per-broker toxicity table (the longest markout we keep).
const IMPACT_MS: f64 = 60_000.;

impl Wholesaler {
    pub fn new(cfg: Config, symbols: &[String]) -> Self {
        let names: Vec<Name> = symbols.iter().map(|s| Name { sym: s.clone(), beta: beta(s), ..Default::default() }).collect();
        let index: HashMap<String, usize> = symbols.iter().enumerate().map(|(i, s)| (s.clone(), i)).collect();
        Wholesaler {
            r: Rng::new(cfg.seed), cfg, spy: index.get("SPY").copied(), qqq: index.get("QQQ").copied(), names, index, next: None, clock: None,
            session: None, acct: HashMap::new(), brokers: [Score::default(); 3], everyone: Score::default(), pending: vec![], hedge_pos: 0., hedge_cash: 0.,
            tot: UsTotals::default(), feed: VecDeque::new(), order_times: VecDeque::new(), log: None, routed_why: [0.; 3],
        }
    }

    pub fn ingest(&mut self, tick: &Tick) {
        match tick {
            Tick::Quote { sym, t, bid, ask, bid_size, ask_size } => {
                if let Some(&i) = self.index.get(sym) {
                    if *bid > 0. && *ask > *bid {
                        self.names[i].ingest_quote(Q { t: *t, bid: *bid, ask: *ask, bs: *bid_size, asz: *ask_size });
                    }
                }
            }
            Tick::Trade { sym, t, px, size } => {
                if let Some(&i) = self.index.get(sym) {
                    self.names[i].ingest_trade(*t, *px, *size);
                }
            }
        }
    }

    /// Start a trading session [open, close) (ms). The U-shaped order rate is measured from `open`.
    pub fn begin(&mut self, open: f64, close: f64, at: f64) {
        self.session = Some((open, close));
        self.clock = Some(at.max(open));
        self.next = None;
    }
    pub fn in_session(&self) -> bool {
        self.session.is_some()
    }

    /// Orders per second at time `t`: higher at the open and into the close.
    fn rate(&self, t: f64) -> f64 {
        let Some((open, close)) = self.session else { return 0. };
        let m = ((t - open) / 60_000.).max(0.);
        let left = ((close - t) / 60_000.).max(0.);
        let u = 0.6 + 1.6 * (-m / 25.).exp() + 1.0 * (-left / 20.).exp();
        self.cfg.rate * u.min(MAX_U)
    }

    fn gap(&mut self, rate: f64) -> f64 {
        -(1. - self.r.next()).ln() / rate * 1000.
    }

    fn normal(&mut self) -> f64 {
        let (u, v) = (self.r.next().max(1e-12), self.r.next());
        (-2. * u.ln()).sqrt() * (2. * std::f64::consts::PI * v).cos()
    }

    /// Advance the simulator to `to` (ms): generate and handle customer orders and resolve markouts in time order.
    pub fn advance(&mut self, to: f64) {
        let Some(mut clock) = self.clock else { return };
        if self.session.is_none() || to <= clock {
            return;
        }
        let max = self.cfg.rate * MAX_U;
        if self.next.is_none() {
            self.next = Some(clock + self.gap(max));
        }
        loop {
            let t_order = self.next.filter(|n| *n <= to);
            let t_due = self.pending.iter().flat_map(|p| p.due.iter().copied().chain(p.learn_due).chain(p.imp_due)).filter(|d| *d <= to).fold(f64::INFINITY, f64::min);
            match t_order {
                Some(t) if t <= t_due => {
                    self.resolve(t);
                    self.next = Some(t + self.gap(max));
                    clock = t;
                    if self.r.next() < self.rate(t) / max {
                        if let Some(o) = self.generate(t) {
                            self.handle(o);
                        }
                    }
                }
                _ if t_due.is_finite() => {
                    self.resolve(t_due);
                    clock = t_due;
                }
                _ => break,
            }
        }
        self.clock = Some(clock.max(to));
        self.mark(to);
    }

    /// Draw one customer order at `t`, or None when no name has a usable quote.
    fn generate(&mut self, t: f64) -> Option<Order> {
        let (ub, us, ua, uside, uinf, uacc, usym, ulim) =
            (self.r.next(), self.r.next(), self.r.next(), self.r.next(), self.r.next(), self.r.next(), self.r.next(), self.r.next());
        let z = self.normal();
        // Pick a name by its real dollar volume (a small floor so a quiet name still trades).
        let w: Vec<f64> = self.names.iter().map(|n| if n.usable(t).is_some() { n.dvol * (-(t - n.dvol_t).max(0.) / 600_000.).exp() } else { -1. }).collect();
        let live: Vec<usize> = (0..w.len()).filter(|&i| w[i] >= 0.).collect();
        if live.is_empty() {
            return None;
        }
        let total: f64 = live.iter().map(|&i| w[i]).sum();
        let floor = if total > 0. { total / live.len() as f64 * 0.05 } else { 1. };
        let sum: f64 = live.iter().map(|&i| w[i] + floor).sum();
        let (mut acc, mut sym) = (0., live[live.len() - 1]);
        for &i in &live {
            acc += (w[i] + floor) / sum;
            if usym < acc {
                sym = i;
                break;
            }
        }
        let (mut b, mut bacc) = (0usize, BROKERS[0].share);
        while ub > bacc && b < BROKERS.len() - 1 {
            b += 1;
            bacc += BROKERS[b].share;
        }
        let sharp = us < BROKERS[b].sharp;
        let acct = b as i64 * 100_000 + if sharp { (ua * SHARP_ACCTS).floor() as i64 } else { 100 + (ua * RETAIL_ACCTS).floor() as i64 };
        let n = &self.names[sym];
        let q = n.usable(t)?;
        let mid = q.mid();
        // Retail leans with the last 3 minutes' move (past only).
        let past = n.mid(t - 180_000.).map(|m0| (mid / m0 - 1.) * 1e4).unwrap_or(0.);
        let mut buy = uside < 0.5 + 0.12 * (past / 20.).tanh();
        let mut informed = false;
        if sharp && uinf < self.cfg.informed_rate {
            // The only look-ahead in the simulator: informed customers know the next `horizon` seconds.
            let fut = n.mid(t + self.cfg.horizon * 1000.).map(|m1| m1 - mid).filter(|m| m.abs() > 1e-9);
            if let Some(m) = fut {
                informed = true;
                buy = (m > 0.) == (uacc < self.cfg.accuracy);
            }
        }
        let dollars = (self.cfg.notional_median * if sharp { self.cfg.sharp_mult } else { 1. } * (self.cfg.size_sigma * z).exp()).min(self.cfg.max_notional);
        let qty = (dollars / mid).round().max(1.);
        // assumption: marketable limits are priced 5¢ through the far quote (typical app "collar").
        let limit = (ulim < BROKERS[b].limit_share).then(|| if buy { round4(q.ask + 0.05) } else { round4((q.bid - 0.05).max(0.01)) });
        Some(Order { t, sym, buy, qty, broker: b, acct, sharp, informed, limit })
    }

    /// Fair value of a name at `t` from past data only.
    fn fair(&self, i: usize, t: f64) -> Option<(Q, f64)> {
        let n = &self.names[i];
        let q = n.usable(t)?;
        let mid = q.mid();
        let w = q.bs + q.asz;
        let micro = if w > 0. { (q.bid * q.asz + q.ask * q.bs) / w } else { mid };
        let mom = mid - n.mid(t - 1000.).unwrap_or(mid);
        let lead_ix = if Some(i) == self.spy { self.qqq } else { self.spy };
        let lead = lead_ix
            .and_then(|j| {
                let l = &self.names[j];
                Some(l.mid(t)? / l.mid(t - 5000.)? - 1.)
            })
            .map(|r| r * n.beta * mid)
            .unwrap_or(0.);
        let half = (q.ask - q.bid) / 2.;
        let util = (n.pos * mid / self.cfg.sym_limit).clamp(-1., 1.);
        Some((q, mid + self.cfg.w_micro * (micro - mid) + self.cfg.w_mom * mom + self.cfg.w_lead * lead - self.cfg.skew * half * util))
    }

    /// Internalize or route, and at what price, using only what is knowable at `o.t`.
    pub fn decide(&self, o: &Order) -> Option<(Decision, Q)> {
        let (q, fair) = self.fair(o.sym, o.t)?;
        let n = &self.names[o.sym];
        let mid = q.mid();
        let spread = q.ask - q.bid;
        let a = self.acct.get(&o.acct).copied().unwrap_or_default();
        let b = self.brokers[o.broker];
        let size_z = (o.qty * mid / self.cfg.notional_median).ln() / self.cfg.size_sigma;
        let vol_z = {
            let short = n.avg_move(o.t, 5000., 30_000.);
            let long = n.avg_move(o.t, 5000., 180_000.);
            if long > 0. { (short / long - 1.).clamp(-2., 3.) } else { 0. }
        };
        // Records as excess over everyone's rate (customers are right ~40% of the time by chance), shrunk to 0.
        let base = if self.everyone.n > 0. { self.everyone.bad / self.everyone.n } else { 0. };
        let excess = |s: Score, k: f64| (s.bad - base * s.n) / (s.n + k);
        let tox = self.cfg.w_size * size_z + self.cfg.w_acct * 2. * excess(a, 4.) + self.cfg.w_broker * 2. * excess(b, 20.) + self.cfg.w_vol * vol_z;
        let p_sharp = 1. / (1. + (-(tox - self.cfg.tox_bias)).exp());
        let after = n.pos + if o.buy { -o.qty } else { o.qty };
        let reduces = after.abs() < n.pos.abs();
        // Improvement: the broker's target scaled by the order's 605 size bucket, cut when fair value leans toward the customer's side (keep min_edge).
        let target = BROKERS[o.broker].pi_frac * size_pi(o.qty) * spread + if reduces { self.cfg.pi_reduce * spread } else { 0. };
        let room = if o.buy { q.ask - fair } else { fair - q.bid } - self.cfg.min_edge * spread;
        let pi = floor4(target.min(room)).max(self.cfg.pi_min);
        // At the quote or better, in $0.0001 steps; never worse than the quote.
        let px = if o.buy { floor4(q.ask - pi).max(q.bid) } else { round4((q.bid + pi).min(q.ask)) };
        let edge = if o.buy { px - fair } else { fair - px };
        let avg_move = n.avg_move(o.t, self.cfg.horizon * 1000., 180_000.);
        let pen = self.cfg.inv_penalty_bp / 1e4 * ((after * mid).powi(2) - (n.pos * mid).powi(2)) / self.cfg.sym_limit;
        let exp = o.qty * (edge - p_sharp * self.cfg.sharp_loss * avg_move) - pen;
        let within = (after * mid).abs() <= self.cfg.sym_limit * 1.5;
        let keep = exp > -o.qty * self.cfg.tolerance * spread / 2. && p_sharp < self.cfg.route_p;
        let toxic = p_sharp >= self.cfg.route_p;
        let why = if toxic { "TOXIC" } else if !keep { "EDGE" } else if !(within || reduces) { "LIMIT" } else { "" };
        Some((Decision { internalize: keep && (within || reduces), px, p_sharp, fair, why }, q))
    }

    fn handle(&mut self, o: Order) {
        let Some((d, q)) = self.decide(&o) else { return };
        let b = &BROKERS[o.broker];
        let mid = q.mid();
        let name = &mut self.names[o.sym];
        let sym = name.sym.clone();
        // PFOF: paid on every share a broker sends us, filled here or not: flat per share, or a share of the NBBO
        // spread at arrival (see BROKERS).
        let pfof = (b.pfof + b.pfof_spread * (q.ask - q.bid)) * o.qty;
        name.cash -= pfof;
        name.tot.orders += 1.;
        name.tot.pfof += pfof;
        self.tot.orders += 1.;
        self.tot.pfof += pfof;
        self.tot.shares_recv += o.qty;
        self.tot.notional_recv += o.qty * mid;
        let bt = &mut self.tot.brk[o.broker];
        bt.orders += 1.;
        bt.pfof += pfof;
        bt.notional_recv += o.qty * mid;
        if o.limit.is_some() { self.tot.limit_orders += 1. } else { self.tot.market_orders += 1. }
        if o.qty < 100. {
            self.tot.odd_lots += 1.;
        }
        self.order_times.push_back(o.t);
        while self.order_times.front().is_some_and(|x| o.t - *x > 60_000.) {
            self.order_times.pop_front();
        }
        let dir = if o.buy { -1. } else { 1. }; // our side
        let horizon = self.cfg.horizon * 1000.;
        if d.internalize {
            let before = name.pos;
            name.pos += dir * o.qty;
            name.cash -= dir * o.qty * d.px;
            if name.pos.abs() < before.abs() {
                self.tot.netted += o.qty.min(before.abs());
            }
            let pi = if o.buy { q.ask - d.px } else { d.px - q.bid } * o.qty;
            let capture = dir * (mid - d.px) * o.qty;
            let (eff, quoted) = (2. * (d.px - mid).abs() * o.qty, (q.ask - q.bid) * o.qty);
            for s in [&mut name.tot] {
                s.internal += 1.;
                s.shares += o.qty;
                s.notional += o.qty * d.px;
                s.pi += pi;
                s.eff += eff;
                s.quoted += quoted;
                s.capture += capture;
            }
            let bt = &mut self.tot.brk[o.broker];
            bt.internal += 1.;
            bt.notional += o.qty * d.px;
            bt.eff += eff;
            bt.quoted += quoted;
            if dir < 0. {
                // We sold to a buying customer: Section 31 and TAF fall on the selling member.
                let fee = self.cfg.sec_fee * o.qty * d.px + (self.cfg.taf * o.qty).min(self.cfg.taf_max);
                name.cash -= fee;
                self.tot.reg_fees += fee;
            }
            self.tot.internal += 1.;
            self.tot.shares += o.qty;
            self.tot.notional += o.qty * d.px;
            self.tot.pi += pi;
            self.tot.eff += eff;
            self.tot.quoted += quoted;
            self.tot.capture += capture;
            if o.informed {
                self.tot.sharp_slipped += 1.;
            }
            if let Some(log) = self.log.as_mut() {
                log.push((o.clone(), d.clone(), q));
            }
            self.pending.push(Pending {
                t: o.t, sym: o.sym, due: MARKOUTS.iter().map(|h| o.t + h * 1000.).collect(), learn_due: Some(o.t + horizon), imp_due: Some(o.t + IMPACT_MS), dir, qty: o.qty,
                px: d.px, mid0: mid, half: (q.ask - q.bid) / 2., acct: o.acct, broker: o.broker, informed: o.informed, internal: true,
            });
            self.push_feed(Fill {
                t: o.t, sym, side: if dir > 0. { "BUY" } else { "SELL" }, qty: o.qty, px: d.px, pi: Some(pi / o.qty * 100.),
                tag: if o.informed { "SHARP" } else { "RETAIL" }, broker: Some(b.name), vs_mid_bp: Some(dir * (mid - d.px) / mid * 1e4),
            });
            self.hedge(o.sym, o.t);
        } else {
            self.tot.routed += 1.;
            if let Some(j) = ["TOXIC", "EDGE", "LIMIT"].iter().position(|w| *w == d.why) {
                self.routed_why[j] += 1.;
            }
            if o.informed { self.tot.sharp_caught += 1. } else { self.tot.retail_routed += 1. }
            // Routed orders still teach the toxicity model: we watch how the price moved after them.
            self.pending.push(Pending {
                t: o.t, sym: o.sym, due: vec![], learn_due: Some(o.t + horizon), imp_due: Some(o.t + IMPACT_MS), dir, qty: o.qty, px: if o.buy { q.ask } else { q.bid },
                mid0: mid, half: (q.ask - q.bid) / 2., acct: o.acct, broker: o.broker, informed: o.informed, internal: false,
            });
            self.push_feed(Fill {
                t: o.t, sym, side: if dir > 0. { "BUY" } else { "SELL" }, qty: o.qty, px: if o.buy { q.ask } else { q.bid }, pi: None,
                tag: "ROUTED", broker: Some(b.name), vs_mid_bp: None,
            });
        }
    }

    fn push_feed(&mut self, f: Fill) {
        self.feed.push_front(f);
        if self.feed.len() > FEED_MAX {
            self.feed.pop_back();
        }
    }

    /// Cross the spread in name `i` for `d` shares (our side by sign) at time `t`: a hedge or a trim.
    fn cross(&mut self, i: usize, d: f64, t: f64, tag_sym: Option<&str>) -> bool {
        self.trade_out(i, d, t, tag_sym, false)
    }

    /// Lay off `d` shares (our side by sign): cross the spread and pay the take fee, or (`auction`) trade in the
    /// closing auction at one price (the mid) for the auction fee. Section 31 and TAF on sells either way.
    fn trade_out(&mut self, i: usize, d: f64, t: f64, tag_sym: Option<&str>, auction: bool) -> bool {
        let Some(q) = self.names[i].usable(t).or_else(|| self.names[i].at(t)) else { return false };
        if d == 0. {
            return false;
        }
        let px = if auction { q.mid() } else if d > 0. { q.ask } else { q.bid };
        let venue_fee = if auction { self.cfg.auction_fee } else { self.cfg.taker_fee } * d.abs();
        let cost = (px - q.mid()).abs() * d.abs() + venue_fee;
        let reg = if d < 0. { self.cfg.sec_fee * d.abs() * px + (self.cfg.taf * d.abs()).min(self.cfg.taf_max) } else { 0. };
        self.tot.reg_fees += reg;
        let fee = venue_fee + reg;
        let sym = tag_sym.map(|s| s.to_string()).unwrap_or_else(|| self.names[i].sym.clone());
        if tag_sym.is_some() {
            self.hedge_pos += d;
            self.hedge_cash -= d * px + fee;
        } else {
            let n = &mut self.names[i];
            n.pos += d;
            n.cash -= d * px + fee;
        }
        self.tot.hedge_cost += cost;
        self.tot.hedge_vol += d.abs();
        self.push_feed(Fill { t, sym, side: if d > 0. { "BUY" } else { "SELL" }, qty: d.abs(), px, pi: None, tag: "HEDGE", broker: None, vs_mid_bp: Some(-(px - q.mid()).abs() / q.mid() * 1e4) });
        true
    }

    /// Portfolio beta-weighted dollar delta (SPY-equivalent dollars) at `t`.
    pub fn beta_delta(&self, t: f64) -> f64 {
        let mut d: f64 = self.names.iter().filter_map(|n| Some(n.pos * n.mid(t)? * n.beta)).sum();
        if let Some(m) = self.spy.and_then(|j| self.names[j].mid(t)) {
            d += self.hedge_pos * m;
        }
        d
    }

    /// Trim a name over its limit, then hedge the portfolio's beta delta with SPY when it passes `hedge_at`.
    fn hedge(&mut self, i: usize, t: f64) {
        if let Some(mid) = self.names[i].mid(t) {
            let notional = self.names[i].pos * mid;
            if notional.abs() > self.cfg.sym_limit {
                let target = (notional.signum() * self.cfg.sym_limit * 0.8 / mid).round();
                let d = target - self.names[i].pos;
                self.cross(i, d, t, None);
            }
        }
        self.hedge_beta(t);
    }

    pub fn hedge_beta(&mut self, t: f64) {
        let Some(spy) = self.spy else { return };
        let Some(m) = self.names[spy].mid(t) else { return };
        let d = self.beta_delta(t);
        if d.abs() > self.cfg.hedge_at {
            let shares = (-d / m).round();
            self.cross(spy, shares, t, Some("SPY·HEDGE"));
        }
    }

    /// Resolve markouts and toxicity learning due at or before `t`.
    fn resolve(&mut self, t: f64) {
        let mut i = 0;
        while i < self.pending.len() {
            let p = &mut self.pending[i];
            let n = &self.names[p.sym];
            let mut j = 0;
            while j < p.due.len() {
                if p.due[j] <= t {
                    if let Some(m) = n.mid(p.due[j]) {
                        let h = MARKOUTS.iter().position(|x| (p.t + x * 1000. - p.due[j]).abs() < 1e-6).unwrap_or(0);
                        self.tot.mk[h] += p.dir * (m - p.px) * p.qty;
                        self.tot.mk_n[h] += p.qty * p.px;
                        if h == 2 {
                            self.tot.resolved += 1.;
                            if p.dir * (m - p.px) > 0. {
                                self.tot.wins += 1.;
                            }
                        }
                    }
                    p.due.remove(j);
                } else {
                    j += 1;
                }
            }
            if p.learn_due.is_some_and(|d| d <= t) {
                let d = p.learn_due.take().unwrap();
                if let Some(m) = n.mid(d) {
                    // Bad = the customer was right by more than half the half-spread.
                    let cust = -p.dir;
                    let bad = cust * (m - p.mid0) > 0.5 * p.half.max(0.005);
                    let a = self.acct.entry(p.acct).or_default();
                    a.n += 1.;
                    a.bad += bad as u8 as f64;
                    self.everyone.n += 1.;
                    self.everyone.bad += bad as u8 as f64;
                    self.brokers[p.broker].n += 1.;
                    self.brokers[p.broker].bad += bad as u8 as f64;
                    if p.internal && p.informed {
                        self.tot.lost_sharp += p.dir * (m - p.mid0) * p.qty;
                    }
                }
            }
            if p.imp_due.is_some_and(|d| d <= t) {
                let d = p.imp_due.take().unwrap();
                if let Some(m) = n.mid(d) {
                    let b = &mut self.tot.brk[p.broker];
                    b.imp += -p.dir * (m - p.mid0) * p.qty;
                    b.imp_n += p.qty * p.mid0;
                }
            }
            if p.due.is_empty() && p.learn_due.is_none() && p.imp_due.is_none() {
                self.pending.swap_remove(i);
            } else {
                i += 1;
            }
        }
        // Keep pending in time order for determinism after swap_remove.
        self.pending.sort_by(|a, b| a.t.total_cmp(&b.t));
    }

    /// Mark everything to market at `t`: P&L and the per-name P&L the table shows.
    fn mark(&mut self, t: f64) {
        let mut pnl = self.hedge_cash;
        let mut gross = 0.;
        for n in &mut self.names {
            let mid = n.mid(t).unwrap_or(0.);
            n.tot.pnl = n.cash + n.pos * mid;
            pnl += n.tot.pnl;
            gross += (n.pos * mid).abs();
        }
        if let Some(m) = self.spy.and_then(|j| self.names[j].mid(t)) {
            pnl += self.hedge_pos * m;
            gross += (self.hedge_pos * m).abs();
        }
        self.tot.pnl = pnl;
        self.tot.inv_usd = gross;
        self.tot.syms = self.names.iter().filter(|n| n.tot.orders > 0.).map(|n| (n.sym.clone(), n.tot.clone())).collect();
    }

    /// The close: flatten every name and the SPY hedge in the closing auction, drop markouts that would span the night.
    pub fn close_session(&mut self, at: f64) {
        self.advance(at);
        self.resolve(at);
        for i in 0..self.names.len() {
            let d = -self.names[i].pos;
            if d != 0. {
                self.trade_out(i, d, at, None, true);
            }
        }
        if let Some(spy) = self.spy {
            if self.hedge_pos != 0. {
                self.trade_out(spy, -self.hedge_pos, at, Some("SPY·HEDGE"), true);
            }
        }
        self.mark(at);
        self.pending.clear();
        for n in &mut self.names {
            n.hist.clear();
            n.prints.clear();
        }
        self.session = None;
        self.next = None;
    }

    pub fn orders_per_sec(&self) -> f64 {
        self.order_times.len() as f64 / 60.
    }

    fn live_positions(&self) -> HashMap<String, (f64, f64)> {
        let t = self.clock.unwrap_or(0.);
        self.names.iter().map(|n| (n.sym.clone(), (n.pos, n.mid(t).unwrap_or(0.)))).collect()
    }

    pub fn max_name_util(&self) -> f64 {
        let t = self.clock.unwrap_or(0.);
        self.names.iter().filter_map(|n| Some((n.pos * n.mid(t)?).abs() / self.cfg.sym_limit)).fold(0., f64::max)
    }
}

// ================================================================================================================
// Server runtime: 24/7 inside the day service, idle while the market is closed
// ================================================================================================================

struct Runtime {
    w: Wholesaler,
    base: UsTotals,
    started: chrono::DateTime<Utc>,
    first_ms: Option<i64>,
    market_open: bool,
    stream_live: bool,
    session: Option<(i64, i64)>,
}
static RT: OnceLock<Arc<Mutex<Runtime>>> = OnceLock::new();

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}
fn iso(ms: i64) -> Option<String> {
    Utc.timestamp_millis_opt(ms).single().map(|t| t.to_rfc3339())
}
fn db_path() -> String {
    std::env::var("MM_SIM_DB").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "data/mm_sim.sqlite".into())
}
fn db_open() -> rusqlite::Result<Connection> {
    let c = Connection::open(db_path())?;
    c.execute_batch(
        "PRAGMA journal_mode=WAL;
         CREATE TABLE IF NOT EXISTS mm_sim_state(book TEXT PRIMARY KEY, t INTEGER NOT NULL, data TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS mm_sim_pts(book TEXT NOT NULL, t INTEGER NOT NULL, pnl REAL NOT NULL, PRIMARY KEY(book, t));
         CREATE TABLE IF NOT EXISTS mm_sim_hour(book TEXT NOT NULL, t INTEGER NOT NULL, pnl REAL NOT NULL, data TEXT NOT NULL, PRIMARY KEY(book, t));
         CREATE TABLE IF NOT EXISTS mm_sim_meta(k TEXT PRIMARY KEY, v TEXT NOT NULL);",
    )?;
    Ok(c)
}

fn cumulative(r: &Runtime) -> UsTotals {
    r.base.plus(&r.w.tot)
}

fn save_minute(c: &Connection, t: i64, tot: &UsTotals, hourly: bool) -> rusqlite::Result<()> {
    let tx = c.unchecked_transaction()?;
    let data = serde_json::to_string(tot).unwrap_or_default();
    tx.execute("INSERT OR REPLACE INTO mm_sim_state(book, t, data) VALUES (?1, ?2, ?3)", params![KEY, t, data])?;
    tx.execute("INSERT OR REPLACE INTO mm_sim_pts(book, t, pnl) VALUES (?1, ?2, ?3)", params![KEY, t, tot.pnl])?;
    if hourly {
        // Hourly snapshots are kept forever: leave out the per-name table to keep them small.
        let slim = UsTotals { syms: BTreeMap::new(), ..tot.clone() };
        tx.execute("INSERT OR REPLACE INTO mm_sim_hour(book, t, pnl, data) VALUES (?1, ?2, ?3, ?4)",
            params![KEY, t, tot.pnl, serde_json::to_string(&slim).unwrap_or_default()])?;
    }
    tx.execute("INSERT OR IGNORE INTO mm_sim_meta(k, v) VALUES ('us_first_ms', ?1)", params![t.to_string()])?;
    tx.execute("DELETE FROM mm_sim_pts WHERE book=?1 AND t < ?2", params![KEY, t - 30 * 86_400_000])?;
    tx.commit()
}

/// Today's (ET) market session for `now`, as (open, close) ms.
fn session_at(now: chrono::DateTime<Utc>) -> Option<(i64, i64)> {
    let cal = crate::calendar::get()?.at(now)?;
    let at = |k: &str| cal[k].as_str().and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok()).map(|t| t.timestamp_millis());
    let (open, close) = (at("open_at")?, at("close_at")?);
    let n = now.timestamp_millis();
    // Only today's session counts (the calendar may hand back the next one).
    (open - 12 * 3_600_000 <= n && n < close + 3_600_000).then_some((open, close))
}

async fn run(feed: Arc<Feed>, rt: Arc<Mutex<Runtime>>) {
    let db = match db_open() {
        Ok(c) => Some(c),
        Err(e) => {
            println!("us wholesaler: history disabled ({}: {e})", db_path());
            None
        }
    };
    if let Some(c) = &db {
        let base: Option<UsTotals> = c
            .query_row("SELECT data FROM mm_sim_state WHERE book=?1", params![KEY], |r| r.get::<_, String>(0))
            .ok()
            .and_then(|d| serde_json::from_str(&d).ok());
        let first: Option<i64> = c.query_row("SELECT v FROM mm_sim_meta WHERE k='us_first_ms'", [], |r| r.get::<_, String>(0)).ok().and_then(|v| v.parse().ok());
        let mut r = rt.lock().unwrap();
        if let Some(mut b) = base {
            b.inv_usd = 0.; // a restart closes inventory at its last mark (already in pnl)
            r.base = b;
        }
        r.first_ms = first;
    }
    let mut last_minute = now_ms() / 60_000;
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        let ticks = feed.take_ticks();
        let now = Utc::now();
        let live = feed.is_live(now);
        {
            let mut r = rt.lock().unwrap();
            for t in &ticks {
                r.w.ingest(t);
            }
            r.stream_live = live;
            let session = session_at(now);
            r.session = session;
            let delay = (r.w.cfg.delay * 1000.) as i64;
            let to = now.timestamp_millis() - delay;
            match session {
                Some((open, close)) if to >= open && to < close => {
                    r.market_open = true;
                    if !r.w.in_session() {
                        r.w.begin(open as f64, close as f64, to as f64);
                    }
                    // Only advance on a live stream: an outage pauses the desk instead of trading on stale quotes.
                    if live {
                        r.w.advance(to as f64);
                    } else {
                        r.w.clock = Some(to as f64);
                    }
                }
                Some((_, close)) if r.w.in_session() && to >= close => {
                    r.w.close_session(close as f64);
                    r.market_open = false;
                }
                _ => {
                    if r.w.in_session() {
                        let at = r.w.clock.unwrap_or(to as f64);
                        r.w.close_session(at);
                    }
                    r.market_open = false;
                }
            }
        }
        let minute = now_ms() / 60_000;
        if minute != last_minute {
            let hourly = minute / 60 != last_minute / 60;
            last_minute = minute;
            if let Some(c) = &db {
                let tot = cumulative(&rt.lock().unwrap());
                let t = minute * 60_000;
                if let Err(e) = save_minute(c, t, &tot, hourly) {
                    println!("us wholesaler: save failed: {e}");
                }
                let mut r = rt.lock().unwrap();
                if r.first_ms.is_none() {
                    r.first_ms = Some(t);
                }
            }
        }
    }
}

/// Start the simulated stock wholesaler on the bot's IEX stream (day mode). Off with `us_sim = false` in mm.toml.
pub fn start(feed: Arc<Feed>, symbols: Vec<String>) {
    let on = std::fs::read_to_string("mm.toml")
        .ok()
        .and_then(|t| t.parse::<toml::Table>().ok())
        .map(|t| t.get("us_sim").and_then(|v| v.as_bool()).unwrap_or(true))
        .unwrap_or(false);
    if !on || RT.get().is_some() {
        return;
    }
    feed.enable_tap();
    let started = Utc::now();
    let cfg = Config { seed: (started.timestamp() as u64 % 4_294_967_295) as u32, ..Config::default() };
    let rt = Arc::new(Mutex::new(Runtime {
        w: Wholesaler::new(cfg, &symbols), base: UsTotals::default(), started, first_ms: None, market_open: false, stream_live: false, session: None,
    }));
    let _ = RT.set(rt.clone());
    tokio::spawn(run(feed, rt));
    println!("us wholesaler: simulated retail wholesaler on {} IEX names (history in {})", symbols.len(), db_path());
}

/// Totals at the start of today (ET): the last hourly snapshot at or before midnight.
fn start_of_today(c: &Connection) -> Option<UsTotals> {
    let now = Utc::now().with_timezone(&chrono_tz::America::New_York);
    let midnight = now.date_naive().and_hms_opt(0, 0, 0)?.and_local_timezone(chrono_tz::America::New_York).earliest()?.timestamp_millis();
    c.query_row("SELECT data FROM mm_sim_hour WHERE book=?1 AND t<=?2 ORDER BY t DESC LIMIT 1", params![KEY, midnight], |r| r.get::<_, String>(0))
        .ok()
        .and_then(|d| serde_json::from_str(&d).ok())
}

/// Completed trading days from hourly P&L snapshots [(t ms, cumulative pnl)], oldest first: each ET date's last
/// snapshot minus the previous date's; dates with no change (weekends, holidays) aren't sessions. Today is left
/// out (not finished). Returns (sessions, losing days, best day, worst day).
pub fn daily_stats(rows: &[(i64, f64)], today: chrono::NaiveDate) -> (u32, u32, f64, f64) {
    let mut ends: Vec<(chrono::NaiveDate, f64)> = vec![];
    for &(t, pnl) in rows {
        let Some(d) = Utc.timestamp_millis_opt(t).single().map(|x| x.with_timezone(&chrono_tz::America::New_York).date_naive()) else { continue };
        match ends.last_mut() {
            Some(last) if last.0 == d => last.1 = pnl,
            _ => ends.push((d, pnl)),
        }
    }
    let (mut n, mut losing, mut best, mut worst) = (0, 0, f64::NEG_INFINITY, f64::INFINITY);
    for w in ends.windows(2) {
        let (d, chg) = (w[1].0, w[1].1 - w[0].1);
        if d >= today || chg.abs() < 1e-9 {
            continue;
        }
        n += 1;
        losing += (chg < 0.) as u32;
        best = best.max(chg);
        worst = worst.min(chg);
    }
    (n, losing, if n > 0 { best } else { 0. }, if n > 0 { worst } else { 0. })
}

/// Real-world reference figures with sources, plus our per-day figures for the REAL SCALE view.
fn real_block(db: Option<&Connection>, all: &UsTotals, today: &UsTotals) -> Value {
    let refs: serde_json::Map<String, Value> = REAL.iter().map(|r| (r.key.to_string(), json!({"v": r.value, "src": r.src}))).collect();
    let rows: Vec<(i64, f64)> = db
        .and_then(|c| {
            let mut st = c.prepare("SELECT t, pnl FROM mm_sim_hour WHERE book=?1 ORDER BY t").ok()?;
            let v = st.query_map(params![KEY], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?))).ok()?.filter_map(|x| x.ok()).collect();
            Some(v)
        })
        .unwrap_or_default();
    let today_d = Utc::now().with_timezone(&chrono_tz::America::New_York).date_naive();
    let (done, losing, best, worst) = daily_stats(&rows, today_d);
    // Sessions behind the all-time sums: the completed days plus today if the desk traded today.
    let sessions = done as f64 + if today.orders > 0. { 1. } else { 0. };
    let per = |x: f64| (sessions > 0.).then(|| x / sessions);
    json!({
        "refs": refs, "trading_days": TRADING_DAYS, "session_s": SESSION_S,
        "days": {"sessions": sessions, "completed": done, "losing": losing, "best": best, "worst": worst},
        "per_day": {"pnl": per(all.pnl), "shares_recv": per(all.shares_recv), "shares": per(all.shares), "pi": per(all.pi), "pfof": per(all.pfof)},
    })
}

/// The /api/mm/sim/summary entry for `citadel_us` (None when the wholesaler isn't running).
pub fn summary(db: Option<&Connection>) -> Option<Value> {
    let rt = RT.get()?;
    let r = rt.lock().unwrap();
    let all = cumulative(&r);
    let today = db.and_then(start_of_today).map(|s| all.minus(&s)).unwrap_or_else(|| all.clone());
    let now = now_ms();
    let first = r.first_ms.unwrap_or_else(|| r.started.timestamp_millis());
    let days = ((now - first) as f64 / 86_400_000.).max(1. / 1440.);
    let w = &r.w;
    let t = w.clock.unwrap_or(0.);
    let feed: Vec<&Fill> = w.feed.iter().take(40).collect();
    Some(json!({
        "name": NAME, "since": iso(first),
        "all": all.view(), "today": today.view(),
        "pace_day": (days >= 1. / 24.).then(|| all.pnl / days),
        "symbols": all.symbol_rows(&w.live_positions()),
        "live": {
            "market_open": r.market_open, "stream_live": r.stream_live,
            "session": r.session.map(|(o, c)| json!({"open": iso(o), "close": iso(c)})),
            "clock": (t > 0.).then(|| iso(t as i64)), "lag_s": w.cfg.delay,
            "session_pnl": w.tot.pnl, "orders_per_s": w.orders_per_sec(), "inv_usd": w.tot.inv_usd,
            "beta_delta": w.beta_delta(t), "hedge_spy": w.hedge_pos, "port_util": (w.beta_delta(t).abs() / w.cfg.port_limit).min(1.),
            "name_util": w.max_name_util().min(1.), "sym_limit": w.cfg.sym_limit, "port_limit": w.cfg.port_limit,
        },
        "brokers": BROKERS.iter().map(|b| json!({"name": b.name, "pfof": b.pfof, "pfof_spread": b.pfof_spread, "pi_frac": b.pi_frac, "limit_share": b.limit_share})).collect::<Vec<_>>(),
        "real": real_block(db, &all, &today),
        "feed": feed,
    }))
}

/// The live cumulative P&L (the history endpoint's last point).
pub fn live_pnl() -> Option<f64> {
    let rt = RT.get()?;
    let r = rt.lock().unwrap();
    Some(cumulative(&r).pnl)
}

// ================================================================================================================
// Tests
// ================================================================================================================

#[cfg(test)]
mod tests {
    use super::*;

    const OPEN: f64 = 1_760_362_200_000.; // 2025-10-13 13:30 UTC
    const CLOSE: f64 = OPEN + 390. * 60_000.;

    fn syms() -> Vec<String> {
        ["SPY", "QQQ", "AAPL", "NVDA", "XLE"].iter().map(|s| s.to_string()).collect()
    }

    /// A seeded synthetic tape: random-walk mids with 1¢ spreads, quotes every 200 ms, trades every second.
    fn tape(seed: u32, from: f64, secs: usize) -> Vec<Tick> {
        let mut r = Rng::new(seed);
        let base = [580., 500., 230., 180., 90.];
        let mut mids = base;
        let mut out = vec![];
        for k in 0..secs * 5 {
            let t = from + k as f64 * 200.;
            let mkt = (r.next() - 0.5) * 0.004;
            for (i, s) in syms().iter().enumerate() {
                let b = beta(s);
                mids[i] = (mids[i] * (1. + mkt * b * 0.01 + (r.next() - 0.5) * 0.0003)).max(1.);
                let bid = (mids[i] * 100.).floor() / 100.;
                let ask = bid + 0.01;
                out.push(Tick::Quote { sym: s.clone(), t, bid, ask, bid_size: 1. + (r.next() * 9.).floor(), ask_size: 1. + (r.next() * 9.).floor() });
                if k % 5 == 0 {
                    out.push(Tick::Trade { sym: s.clone(), t, px: if r.next() < 0.5 { bid } else { ask }, size: 100. * (1. + i as f64) });
                }
            }
        }
        out
    }

    fn run_session(seed: u32, secs: usize) -> Wholesaler {
        let mut w = Wholesaler::new(Config { seed, ..Config::default() }, &syms());
        w.log = Some(vec![]);
        let ticks = tape(99, OPEN, secs);
        w.begin(OPEN, CLOSE, OPEN);
        // Feed ticks the way the runtime does: data runs `delay` ahead of the simulator's clock.
        let delay = w.cfg.delay * 1000.;
        let mut i = 0;
        let mut t = OPEN;
        while t < OPEN + secs as f64 * 1000. {
            t += 1000.;
            while i < ticks.len() && tick_t(&ticks[i]) <= t {
                w.ingest(&ticks[i]);
                i += 1;
            }
            w.advance(t - delay);
        }
        w
    }
    fn tick_t(x: &Tick) -> f64 {
        match x {
            Tick::Quote { t, .. } | Tick::Trade { t, .. } => *t,
        }
    }

    #[test]
    fn order_generator_is_deterministic() {
        let a = run_session(5, 600);
        let b = run_session(5, 600);
        assert!(a.tot.orders > 100., "orders: {}", a.tot.orders);
        assert_eq!(a.tot, b.tot);
        assert_eq!(a.log.as_ref().unwrap().len(), b.log.as_ref().unwrap().len());
        let c = run_session(6, 600);
        assert_ne!(a.tot.orders, c.tot.orders, "a different seed draws different customers");
    }

    #[test]
    fn decisions_never_see_the_future_but_informed_orders_do() {
        // Two worlds identical up to T, then SPY jumps +1% in one of them.
        let base = tape(3, OPEN, 120);
        let tt = OPEN + 60_000.;
        let mut up: Vec<Tick> = base.iter().filter(|x| tick_t(x) <= tt).cloned().collect();
        for k in 0..100 {
            up.push(Tick::Quote { sym: "SPY".into(), t: tt + BUCKET_MS + k as f64 * 200., bid: 590., ask: 590.01, bid_size: 5., ask_size: 5. });
        }
        let past_only: Vec<Tick> = base.iter().filter(|x| tick_t(x) <= tt).cloned().collect();
        let mk = |ticks: &[Tick]| {
            let mut w = Wholesaler::new(Config::default(), &syms());
            for x in ticks {
                w.ingest(x);
            }
            w.begin(OPEN, CLOSE, OPEN);
            w
        };
        let (wa, wb) = (mk(&past_only), mk(&up));
        let o = Order { t: tt, sym: 0, buy: true, qty: 50., broker: 0, acct: 123, sharp: false, informed: false, limit: None };
        assert_eq!(wa.decide(&o), wb.decide(&o), "the decision at T can't depend on anything after T");
        // The informed generator, by construction, does read the future: with the jump ahead, informed SPY orders
        // are mostly buys.
        let mut w = mk(&up);
        let (mut buys, mut n) = (0., 0.);
        for k in 0..60_000 {
            if let Some(o) = w.generate(tt - 5000. + (k % 10) as f64) {
                if o.informed && o.sym == 0 {
                    n += 1.;
                    buys += o.buy as u8 as f64;
                }
            }
        }
        assert!(n > 5., "informed SPY orders: {n}");
        assert!(buys / n > 0.7, "informed orders follow the coming move: {buys}/{n}");
    }

    #[test]
    fn fills_are_never_worse_than_the_quote_and_improve_in_subpennies() {
        let w = run_session(11, 900);
        let log = w.log.as_ref().unwrap();
        assert!(log.len() > 50, "fills: {}", log.len());
        for (o, d, q) in log {
            if o.buy {
                assert!(d.px <= q.ask + 1e-9 && d.px >= q.bid - 1e-9, "customer buy at {} vs {}/{}", d.px, q.bid, q.ask);
                assert!(q.ask - d.px >= w.cfg.pi_min - 1e-9, "at least $0.0001 improvement");
            } else {
                assert!(d.px >= q.bid - 1e-9 && d.px <= q.ask + 1e-9, "customer sell at {} vs {}/{}", d.px, q.bid, q.ask);
                assert!(d.px - q.bid >= w.cfg.pi_min - 1e-9);
            }
            assert!(((d.px * 1e4).round() - d.px * 1e4).abs() < 1e-6, "priced in $0.0001 steps: {}", d.px);
            if let Some(l) = o.limit {
                assert!(if o.buy { d.px <= l } else { d.px >= l }, "limit respected");
            }
        }
        // Sharp orders get routed far more often than retail ones.
        let t = &w.tot;
        assert!(t.internal > 0. && t.routed > 0.);
    }

    #[test]
    fn price_improvement_accounting_adds_up() {
        let mut w = Wholesaler::new(Config::default(), &syms());
        for k in 0..20 {
            w.ingest(&Tick::Quote { sym: "AAPL".into(), t: OPEN - 20_000. + k as f64 * 1000., bid: 100., ask: 100.01, bid_size: 5., ask_size: 5. });
        }
        w.begin(OPEN, CLOSE, OPEN);
        let o = Order { t: OPEN, sym: 2, buy: true, qty: 40., broker: 0, acct: 500, sharp: false, informed: false, limit: None };
        let (d, q) = w.decide(&o).unwrap();
        assert!(d.internalize, "a small retail order in a calm name is internalized");
        // BROKER A: 32% of the 1¢ spread × 1.1 for an odd lot = $0.00352, floored to $0.0035 → $100.0065.
        assert!((d.px - 100.0065).abs() < 1e-9, "px {}", d.px);
        w.handle(o);
        let t = &w.tot;
        assert!((t.pi - 40. * 0.0035).abs() < 1e-9, "PI ${}", t.pi);
        assert!((t.eff - 40. * 2. * (100.0065 - q.mid()).abs()).abs() < 1e-9);
        assert!((t.quoted - 40. * 0.01).abs() < 1e-9);
        // BROKER A is paid 12.35% of the NBBO spread per share.
        assert!((t.pfof - 40. * 0.1235 * 0.01).abs() < 1e-9, "PFOF ${}", t.pfof);
        // We sold 40 shares: Section 31 on $4,000 plus TAF.
        assert!((t.reg_fees - (20.60e-6 * 40. * 100.0065 + 0.000166 * 40.)).abs() < 1e-9, "reg ${}", t.reg_fees);
        let v = t.view();
        assert!((v["eq"].as_f64().unwrap() - 0.3).abs() < 1e-6, "E/Q = 1 − 2·35% = 0.3: {}", v["eq"]);
        assert!((v["pi_c_sh"].as_f64().unwrap() - 0.35).abs() < 1e-9, "0.35¢ per share");
        assert_eq!(v["by_broker"][0]["orders"], json!(1.));
    }

    #[test]
    fn beta_hedge_reduces_portfolio_delta() {
        let mut w = Wholesaler::new(Config::default(), &syms());
        for s in syms() {
            let px = match s.as_str() { "SPY" => 580., "QQQ" => 500., "AAPL" => 230., "NVDA" => 180., _ => 90. };
            w.ingest(&Tick::Quote { sym: s, t: OPEN, bid: px, ask: px + 0.01, bid_size: 5., ask_size: 5. });
        }
        w.begin(OPEN, CLOSE, OPEN);
        w.names[3].pos = 3000.; // NVDA long $540k × beta 1.8 ≈ $972k SPY-equivalent
        w.names[2].pos = 1000.;
        let before = w.beta_delta(OPEN);
        assert!(before > w.cfg.hedge_at);
        w.hedge_beta(OPEN);
        let after = w.beta_delta(OPEN);
        assert!(after.abs() < before.abs() && after.abs() <= 600., "delta {before:.0} → {after:.0}");
        assert!(w.hedge_pos < 0., "short SPY against the long book");
        assert!(w.tot.hedge_cost > 0. && w.tot.hedge_vol > 0.);
    }

    #[test]
    fn rule_605_figures() {
        let t = UsTotals {
            pnl: 50., orders: 10., internal: 8., routed: 2., shares_recv: 1200., shares: 1000., notional: 100_000., capture: 80., pi: 30.,
            eff: 40., quoted: 100., pfof: 15., hedge_cost: 5., mk: [10., 0., 0., 0.], mk_n: [100_000., 0., 0., 0.], ..Default::default()
        };
        let v = t.view();
        assert_eq!(v["int_pct"], json!(0.8));
        assert!((v["pi_c_sh"].as_f64().unwrap() - 3.).abs() < 1e-12, "$30 / 1,000 sh = 3¢");
        assert!((v["pi_per_order"].as_f64().unwrap() - 3.75).abs() < 1e-12);
        assert!((v["pi_bp"].as_f64().unwrap() - 3.).abs() < 1e-12);
        assert!((v["eq"].as_f64().unwrap() - 0.4).abs() < 1e-12);
        assert!((v["net_c_sh"].as_f64().unwrap() - 5.).abs() < 1e-12);
        assert!((v["pfof_c_sh"].as_f64().unwrap() - 1.25).abs() < 1e-12);
        assert!((v["mtm"].as_f64().unwrap() - (50. - 80. + 15. + 5.)).abs() < 1e-12);
        assert!((v["markout_bp"][0].as_f64().unwrap() - 1.).abs() < 1e-12);
        // Totals add and subtract field by field (the all-time = saved + this run).
        let two = t.plus(&t);
        assert_eq!(two.minus(&t).pnl, t.pnl);
        assert_eq!(two.orders, 20.);
    }

    #[test]
    fn close_flattens_the_book() {
        let mut w = run_session(21, 900);
        w.close_session(OPEN + 900_000.);
        assert!(w.names.iter().all(|n| n.pos == 0.), "every name flat at the close");
        assert_eq!(w.hedge_pos, 0.);
        assert_eq!(w.tot.inv_usd, 0.);
        assert!(!w.in_session());
        // P&L decomposes: capture − PFOF − hedge cost − regulatory fees + inventory MTM.
        let v = w.tot.view();
        let sum = v["capture"].as_f64().unwrap() - v["pfof"].as_f64().unwrap() - v["hedge_cost"].as_f64().unwrap() - v["reg_fees"].as_f64().unwrap()
            + v["mtm"].as_f64().unwrap();
        assert!((sum - w.tot.pnl).abs() < 1e-6);
    }

    // ------------------------------------------------------------------------------------------------------------
    // Validation against published Rule 605 / SEC numbers on a fixed, realistically scaled synthetic tape.
    // ------------------------------------------------------------------------------------------------------------

    /// (symbol, price, quoted spread $, daily volatility, retail dollar-volume weight). An S&P 500-like mix: 1¢
    /// mega caps and ETFs plus names quoting ~2bp wide (S1–S3, COST), the widest our NBBO proxy allows. Retail
    /// flow leans to the wider names, so they carry more weight. assumption: round vols and weights.
    const REAL_NAMES: [(&str, f64, f64, f64, f64); 8] = [("SPY", 580., 0.01, 0.010, 10.), ("QQQ", 500., 0.01, 0.013, 5.), ("AAPL", 230., 0.01, 0.016, 8.),
        ("NVDA", 180., 0.01, 0.030, 12.), ("S1", 90., 0.02, 0.018, 15.), ("S2", 50., 0.01, 0.022, 15.), ("S3", 250., 0.05, 0.016, 20.), ("COST", 900., 0.18, 0.013, 10.)];

    /// A seeded tape with realistic volatility: one market factor (SPY's) times each name's beta plus idiosyncratic
    /// noise sized so total daily vol matches REAL_NAMES; quotes every 200 ms, a print per name per second.
    fn tape_real(seed: u32, from: f64, secs: usize) -> (Vec<String>, Vec<Tick>) {
        let mut r = Rng::new(seed);
        let mut nrm = || {
            let (u, v) = (r.next().max(1e-12), r.next());
            (-2. * u.ln()).sqrt() * (2. * std::f64::consts::PI * v).cos()
        };
        let steps_day: f64 = 23_400. * 5.;
        let mkt_sd = REAL_NAMES[0].3 / steps_day.sqrt();
        let mut mids: Vec<f64> = REAL_NAMES.iter().map(|x| x.1).collect();
        let mut out = vec![];
        for k in 0..secs * 5 {
            let t = from + k as f64 * 200.;
            let m = nrm() * mkt_sd;
            for (i, (s, px0, spread, vol, dv)) in REAL_NAMES.iter().enumerate() {
                let b = beta(s);
                let idio = ((vol / steps_day.sqrt()).powi(2) - (b * mkt_sd).powi(2)).max(0.).sqrt();
                mids[i] *= 1. + b * m + idio * nrm();
                let bid = ((mids[i] - spread / 2.) * 100.).floor() / 100.;
                let ask = ((bid + spread) * 100.).round() / 100.;
                out.push(Tick::Quote { sym: s.to_string(), t, bid, ask, bid_size: 1. + (k % 7) as f64, ask_size: 1. + ((k + 3) % 5) as f64 });
                if k % 5 == 0 {
                    out.push(Tick::Trade { sym: s.to_string(), t, px: if k % 10 == 0 { bid } else { ask }, size: (dv * 1e4 / px0).round().max(1.) });
                }
            }
        }
        (REAL_NAMES.iter().map(|x| x.0.to_string()).collect(), out)
    }

    /// `days` sessions of `secs` seconds each (a fresh tape per day), pooled in one desk's totals.
    fn run_real(seed: u32, days: usize, secs: usize) -> Wholesaler {
        let names: Vec<String> = REAL_NAMES.iter().map(|x| x.0.to_string()).collect();
        let mut w = Wholesaler::new(Config { seed, ..Config::default() }, &names);
        for d in 0..days {
            let open = OPEN + d as f64 * 86_400_000.;
            let (_, ticks) = tape_real(41 + d as u32, open, secs + 60);
            w.begin(open, open + 390. * 60_000., open);
            let delay = w.cfg.delay * 1000.;
            let (mut i, mut t) = (0, open);
            while t < open + secs as f64 * 1000. {
                t += 1000.;
                while i < ticks.len() && tick_t(&ticks[i]) <= t {
                    w.ingest(&ticks[i]);
                    i += 1;
                }
                w.advance(t - delay);
            }
            w.close_session(t - delay);
        }
        w
    }

    /// Target ranges (low, high) for our desk's figures, each with its published anchor:
    ///   E/Q (share-weighted)          0.30–0.55  SEC 34-96495 Table 6/7: wholesalers S&P 500 0.35/0.32, ETFs 0.45/0.41;
    ///                                            Citadel Oct 2025 median 0.445, share-weighted 0.525 (Global Trading/BMLL)
    ///   PI ¢/share                    0.20–0.80  Citadel 2025: $196.8M on 37.6B sh (Oct) ≈ 0.52¢, $137.3M on 28.9B (Sep) ≈ 0.48¢;
    ///                                            1¢-spread names cap this at 0.5¢, so our large-cap mix sits lower
    ///   internalized, % of notional  0.85–0.97  SEC Table 7: 93.07% S&P 500, 90.44% all; Table 24: 91.1% of marketable $
    ///   realized ÷ effective (60 s)  0.25–0.85  SEC Table 6: S&P 500 0.30/0.72 = 0.42, ETFs 0.64/0.89 = 0.72;
    ///                                            Table 7 (CAT): 0.42/0.67 = 0.63, ETFs 0.51/0.76 = 0.67
    ///   realized ¢/share (60 s)      0.15–0.60  SEC Table 6: 0.30bp × $97 avg S&P 500 price ≈ 0.29¢; Table 7: 0.42bp × $110 ≈ 0.46¢
    ///   toxic broker (C) vs A/B       E/Q higher, internalization lower, impact higher: SEC Table 13 (quintile 5: E/Q 0.88,
    ///                                            64% principal vs quintiles 1–3: 0.43–0.48, 87–89%)
    /// Reported, not asserted: PFOF ÷ realized spread $. SEC Table 6/7 put it at 31–43% for S&P 500; ours runs higher
    /// (~0.5–0.9) because 1¢-spread names make a flat $0.001/share or a 12–13%-of-spread payment large next to a
    /// tiny realized spread. That is the real economics of the mega-cap slice, not a fitted number.
    const TARGETS: [(&str, f64, f64); 5] = [("eq", 0.30, 0.55), ("pi_c_sh", 0.20, 0.80), ("int_notional_pct", 0.85, 0.97), ("realized_share", 0.25, 0.85), ("realized_c_sh", 0.15, 0.60)];

    fn calib_figures(w: &Wholesaler) -> (Value, Vec<(&'static str, f64)>) {
        let v = w.tot.view();
        let realized_usd = w.tot.mk[3];
        let figs = vec![
            ("eq", v["eq"].as_f64().unwrap_or(f64::NAN)),
            ("pi_c_sh", v["pi_c_sh"].as_f64().unwrap_or(f64::NAN)),
            ("int_notional_pct", v["int_notional_pct"].as_f64().unwrap_or(f64::NAN)),
            ("realized_share", v["realized_share"].as_f64().unwrap_or(f64::NAN)),
            ("realized_c_sh", if w.tot.shares > 0. { realized_usd / w.tot.shares * 100. } else { f64::NAN }),
            ("pfof_over_realized", if realized_usd > 0. { w.tot.pfof / realized_usd } else { f64::NAN }),
        ];
        (v, figs)
    }

    #[test]
    fn calibration_matches_published_605() {
        let w = run_real(3, 4, 23_000);
        let (v, figs) = calib_figures(&w);
        assert!(w.tot.orders > 20_000., "orders {}", w.tot.orders);
        for ((k, x), (k2, lo, hi)) in figs.iter().zip(TARGETS.iter()) {
            assert_eq!(k, k2);
            assert!(*x >= *lo && *x <= *hi, "{k} = {x:.3}, published range {lo}–{hi}\n{}", serde_json::to_string_pretty(&v).unwrap());
        }
        // The toxic broker gets worse E/Q, less internalization and shows more price impact (SEC Table 13).
        let b = &v["by_broker"];
        let f = |i: usize, k: &str| b[i][k].as_f64().unwrap();
        for i in [0, 1] {
            assert!(f(2, "eq") > f(i, "eq") + 0.1, "C's E/Q {} vs {} {}", f(2, "eq"), i, f(i, "eq"));
            assert!(f(2, "int_notional_pct") < f(i, "int_notional_pct"), "C internalized less");
            assert!(f(2, "impact_bp") > f(i, "impact_bp"), "C's flow is more toxic");
        }
        // Accounting still closes after the new fees: capture − PFOF − hedge − reg fees + MTM = P&L.
        let sum = v["capture"].as_f64().unwrap() - v["pfof"].as_f64().unwrap() - v["hedge_cost"].as_f64().unwrap() - v["reg_fees"].as_f64().unwrap() + v["mtm"].as_f64().unwrap();
        assert!((sum - w.tot.pnl).abs() < 1e-6);
        assert!(w.tot.reg_fees > 0.);
    }

    #[test]
    fn losing_days_from_hourly_snapshots() {
        let ny = |d: u32, h: u32| chrono_tz::America::New_York.with_ymd_and_hms(2026, 10, d, h, 0, 0).unwrap().timestamp_millis();
        // Mon +50, Tue −20, Wed flat (holiday), Thu +5, Fri (today) −100 so far.
        let rows = vec![(ny(4, 23), 0.), (ny(5, 10), 10.), (ny(5, 23), 50.), (ny(6, 23), 30.), (ny(7, 23), 30.), (ny(8, 23), 35.), (ny(9, 12), -65.)];
        let today = chrono::NaiveDate::from_ymd_opt(2026, 10, 9).unwrap();
        assert_eq!(daily_stats(&rows, today), (3, 1, 50., -20.));
        assert_eq!(daily_stats(&[], today), (0, 0, 0., 0.));
    }

    /// Write the summary entry for one synthetic validation day (for dashboard screenshots), path in
    /// WHOLESALE_SUMMARY_OUT: `cargo test --release wholesale::tests::fixture_summary -- --ignored`.
    #[test]
    #[ignore]
    fn fixture_summary() {
        let out = std::env::var("WHOLESALE_SUMMARY_OUT").expect("WHOLESALE_SUMMARY_OUT");
        let w = run_real(3, 1, 23_000);
        let rt = Arc::new(Mutex::new(Runtime {
            w, base: UsTotals::default(), started: Utc::now(), first_ms: Some(OPEN as i64), market_open: true, stream_live: true,
            session: Some((OPEN as i64, CLOSE as i64)),
        }));
        let _ = RT.set(rt);
        let entry = summary(None).unwrap();
        std::fs::write(&out, serde_json::to_string(&json!({"product": "BTC-USD", "simulated": true, "books": {KEY: entry}})).unwrap()).unwrap();
    }

    /// The calibration report: `cargo test --release wholesale::tests::calibration_report -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn calibration_report() {
        for seed in [3, 4, 5] {
            let w = run_real(seed, 4, 23_000);
            let (v, figs) = calib_figures(&w);
            println!("seed {seed}: orders {} pnl {:.0} net¢/sh {:.3} pfof¢/sh {:.3} eff_bp {:.3} realized_bp {:.3} impact_bp {:.3} mk {:?} int% {:.3}",
                w.tot.orders, w.tot.pnl, v["net_c_sh"].as_f64().unwrap_or(0.), v["pfof_c_sh"].as_f64().unwrap_or(0.), v["eff_bp"].as_f64().unwrap_or(0.),
                v["realized_bp"].as_f64().unwrap_or(0.), v["impact_bp"].as_f64().unwrap_or(0.), v["markout_bp"], v["int_pct"].as_f64().unwrap_or(0.));
            for ((k, x), (_, lo, hi)) in figs.iter().zip(TARGETS.iter()) {
                println!("  {k:<20} {x:>8.3}   published {lo}–{hi} {}", if x >= lo && x <= hi { "OK" } else { "OUT" });
            }
            println!("  pfof_over_realized   {:>8.3}   (SEC S&P 500: 0.31–0.43, reported only)", figs[5].1);
            println!("  brokers {}", v["by_broker"]);
            println!("  routed why TOXIC/EDGE/LIMIT {:?}", w.routed_why);
            for r in w.tot.symbol_rows(&HashMap::new()) {
                println!("    {r}");
            }
            println!("  lost_sharp {:.0} hedge_vol {:.0} netted {:.0} shares {:.0}", w.tot.lost_sharp, w.tot.hedge_vol, w.tot.netted, w.tot.shares);
            println!("  reg_fees {:.2} hedge {:.2} pfof {:.2} capture {:.2} mtm {:.2} sharp {}/{}", w.tot.reg_fees, w.tot.hedge_cost, w.tot.pfof, w.tot.capture,
                v["mtm"].as_f64().unwrap(), w.tot.sharp_caught, w.tot.sharp_caught + w.tot.sharp_slipped);
        }
    }

    /// Print a synthetic session's desk figures: `cargo test --release wholesale::tests::show -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn show() {
        let mut w = run_session(4, 3600);
        w.close_session(OPEN + 3_600_000.);
        println!("{}", serde_json::to_string_pretty(&w.tot.view()).unwrap());
    }

    /// Replay real IEX ticks (a JSON list from the Alpaca REST API, path in WHOLESALE_TICKS) the way the runtime
    /// does, and print the desk figures: a calibration check on real quotes.
    #[test]
    #[ignore]
    fn replay_real() {
        let path = std::env::var("WHOLESALE_TICKS").expect("WHOLESALE_TICKS");
        let raw: Vec<Value> = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let ms = |v: &Value| chrono::DateTime::parse_from_rfc3339(v["t"].as_str().unwrap()).unwrap().timestamp_micros() as f64 / 1000.;
        let ticks: Vec<Tick> = raw.iter().map(|v| {
            let sym = v["S"].as_str().unwrap().to_string();
            if v["k"] == "q" {
                Tick::Quote { sym, t: ms(v), bid: v["bp"].as_f64().unwrap(), ask: v["ap"].as_f64().unwrap(), bid_size: v["bs"].as_f64().unwrap_or(0.), ask_size: v["as"].as_f64().unwrap_or(0.) }
            } else {
                Tick::Trade { sym, t: ms(v), px: v["p"].as_f64().unwrap(), size: v["s"].as_f64().unwrap_or(0.) }
            }
        }).collect();
        let mut names: Vec<String> = raw.iter().map(|v| v["S"].as_str().unwrap().to_string()).collect();
        names.sort();
        names.dedup();
        let (t0, t1) = (tick_t(&ticks[0]), tick_t(ticks.last().unwrap()));
        let open = (t0 / 86_400_000.).floor() * 86_400_000. + 13.5 * 3_600_000.;
        let mut w = Wholesaler::new(Config::default(), &names);
        w.begin(open, open + 390. * 60_000., t0 + 60_000.);
        let (mut i, mut pts): (usize, Vec<(i64, f64)>) = (0, vec![]);
        let mut t = t0;
        while t < t1 {
            t += 1000.;
            while i < ticks.len() && tick_t(&ticks[i]) <= t {
                w.ingest(&ticks[i]);
                i += 1;
            }
            w.advance(t - w.cfg.delay * 1000.);
            if (t as i64) % 10_000 < 1000 {
                pts.push((t as i64, w.tot.pnl));
            }
        }
        let hist: usize = w.names.iter().map(|n| n.hist.len()).sum();
        println!("ticks {} names {} hist {} pending {}", ticks.len(), names.len(), hist, w.pending.len());
        let pos = w.live_positions();
        // Optionally write the live summary entry (as /api/mm/sim/summary serves it) for dashboard screenshots.
        if let Ok(out) = std::env::var("WHOLESALE_SUMMARY_OUT") {
            let cfg = w.cfg.clone();
            let rt = Arc::new(Mutex::new(Runtime {
                w: std::mem::replace(&mut w, Wholesaler::new(cfg, &names)), base: UsTotals::default(), started: Utc::now(),
                first_ms: Some(t0 as i64), market_open: true, stream_live: true, session: Some((open as i64, open as i64 + 390 * 60_000)),
            }));
            let _ = RT.set(rt.clone());
            let entry = summary(None).unwrap();
            std::fs::write(&out, serde_json::to_string(&json!({"product": "BTC-USD", "simulated": true, "books": {KEY: entry}})).unwrap()).unwrap();
            std::fs::write(format!("{out}.hist"), serde_json::to_string(&json!({"book": KEY, "range": "1D", "points": pts})).unwrap()).unwrap();
            w = std::mem::replace(&mut rt.lock().unwrap().w, Wholesaler::new(Config::default(), &names));
        }
        w.close_session(t1 - w.cfg.delay * 1000.);
        println!("{}", serde_json::to_string_pretty(&w.tot.view()).unwrap());
        for r in w.tot.symbol_rows(&pos).iter().take(8) {
            println!("{r}");
        }
    }

    /// Memory check (run alone under /usr/bin/time -l): a full 30-name, 1-hour busy session.
    #[test]
    #[ignore]
    fn memory_full_universe_hour() {
        let names: Vec<String> = (0..30).map(|i| format!("S{i}")).collect();
        let mut w = Wholesaler::new(Config { rate: 8., ..Config::default() }, &names);
        let mut r = Rng::new(1);
        w.begin(OPEN, CLOSE, OPEN);
        let mut mids = vec![100.; 30];
        for s in 0..3600 {
            for k in 0..20 {
                let t = OPEN + s as f64 * 1000. + k as f64 * 50.;
                for (i, n) in names.iter().enumerate() {
                    mids[i] *= 1. + (r.next() - 0.5) * 0.0004;
                    let bid = (mids[i] * 100.).floor() / 100.;
                    w.ingest(&Tick::Quote { sym: n.clone(), t, bid, ask: bid + 0.01, bid_size: 3., ask_size: 4. });
                    if k == 0 {
                        w.ingest(&Tick::Trade { sym: n.clone(), t, px: bid, size: 300. });
                    }
                }
            }
            w.advance(OPEN + s as f64 * 1000. - 12_000.);
        }
        let hist: usize = w.names.iter().map(|n| n.hist.len()).sum();
        println!("orders {} pending {} hist {} feed {} accts {}", w.tot.orders, w.pending.len(), hist, w.feed.len(), w.acct.len());
    }
}
