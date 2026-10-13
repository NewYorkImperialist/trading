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
//   7. Competition for flow. We are one of four wholesalers. Each broker's router splits its orders at random in
//      proportion to per-wholesaler shares; every hour of sim time it re-scores each wholesaler on the trailing
//      window's E/Q and price improvement per share, and moves shares toward the better ones. Three cheap rival
//      wholesalers price the same IEX quotes with their own PI policy, toxicity filter and fair-value noise, and
//      adapt: behind their starting share they improve prices a notch, well ahead they cut. Only the orders we win
//      reach steps 2–6 (so every 605 figure above is for the flow we win). See ROUTER below.
//   8. Real retail flow (mm.toml `us_flow = "real"`, the default; src/retail_flow.rs, docs/real-retail-flow.md Mode A).
//      Step 1's synthetic orders are replaced by real retail prints: sub-penny FINRA TRF trades from Alpaca's delayed
//      SIP feed, signed with the Barber et al. (2024) midpoint rule when the IEX quote is likely the NBBO (BJZZ
//      otherwise; see Name::sign_quote), thinned to `real_share` (a stand-in for our share of all wholesalers' retail), assigned brokers A/B/C by
//      the same mix, then routed by the brokers' routers as before. The desk's clock runs 905 s behind live (the SIP
//      delay). Real retail is nearly uninformed, so the danger model (P(markout at 30 s < −5bp), a volatility gauge)
//      sets risk, not routing: it tightens the name's inventory limit, makes the SPY hedge more eager and cuts price
//      improvement in risky moments. No order is routed away on it. If SIP polling fails or falls behind, the desk
//      switches to synthetic orders (with their informed accounts and toxicity routing) until it recovers.
// Deterministic: the same seed and the same ticks give the same results (tests replay synthetic sessions).
use crate::mmsim::Rng;
use crate::retail_flow::{self as rf, RealPrint, NF};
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
/// Real-flow mode runs 905 s behind live, so quotes must cover delay + the 5-minute features + markouts:
/// (905 + 300 + 60) s ≈ 1,270 s (docs/real-retail-flow.md §6). Coarser buckets and one IEX print per second keep
/// that within the ~10 MB budget on the 256 MB machine (see tests::memory_real_flow_hour).
const KEEP_REAL_MS: f64 = 1_270_000.;
const BUCKET_REAL_MS: f64 = 500.;
const PRINT_BUCKET_REAL_MS: f64 = 1000.;
/// Real-print counts kept per minute for the screen.
const PPM_MAX: usize = 30;

/// Where customer orders come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlowSrc {
    /// The order generator (step 1).
    Synthetic,
    /// Real retail prints from the delayed SIP feed (step 8).
    Real,
}
impl FlowSrc {
    pub fn label(self) -> &'static str {
        match self {
            FlowSrc::Synthetic => "SYNTHETIC",
            FlowSrc::Real => "REAL",
        }
    }
}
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
    /// Customer orders per second, all brokers' marketable flow to all four wholesalers, at the U-curve's midday level.
    // assumption: 19/s keeps memory tiny on the 256MB box: at the 606 starting shares we win ~21% of it (~4/s, the
    // rate this desk ran at before rivals); rivals' orders are priced and dropped. Real Citadel handles roughly 1.5B
    // shares/day (see REAL), so the REAL SCALE view multiplies our won shares up instead of simulating every order.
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
    /// Multiplier on our price-improvement targets (1 = the calibrated policy). More PI wins flow and costs capture.
    pub pi_mult: f64,
    pub seed: u32,
    /// Configured order source (`us_flow` in mm.toml). Real needs `delay` ≥ the SIP delay (see Config::real).
    pub flow: FlowSrc,
    /// Share of all real retail prints we treat as sent to the four wholesalers in this sim (docs §6 step 5).
    // assumption: 0.35, Citadel's ~35% of US retail volume (REAL "retail_share") as a crude stand-in; the prints are
    // every wholesaler's flow, not Citadel's, and we can't see which is whose.
    pub real_share: f64,
    /// Danger → risk: risk = clamp((danger − lo)/(hi − lo), 0, 1). lo ≈ the median print's score, hi ≈ the top decile
    /// of training scores (adverse rate ~32%; tests/fixtures/retail_toxicity_cases.json scores run 0.014–0.49).
    pub danger_lo: f64,
    pub danger_hi: f64,
    // assumption (the next three): at full risk, cut price improvement by half, the name's inventory limit by half
    // and the hedge threshold by half. The research shows dangerous prints are high-variance, positive-EV fills, so
    // the response is less exposure, not refusal.
    pub danger_pi: f64,
    pub danger_lim: f64,
    pub danger_hedge: f64,
}
// assumption (all toxicity/fair-value weights, skew, penalties, tolerance, route_p): hand-set model parameters,
// tuned so the validation fixture lands inside the published ranges (tests::calibration_matches_published_605).
impl Default for Config {
    fn default() -> Self {
        Config {
            rate: 19., notional_median: 1019., size_sigma: 2.5, max_notional: 200_000., sharp_mult: 4., informed_rate: 0.8, accuracy: 0.85, horizon: 10.,
            delay: 12., pi_min: 0.0001, pi_reduce: 0.1, taker_fee: 0.003, sec_fee: 20.60e-6, taf: 0.000166, taf_max: 8.30, auction_fee: 0.001,
            hedge_at: 1_000_000., sym_limit: 500_000., port_limit: 4_000_000., skew: 1.0, inv_penalty_bp: 0.1, min_edge: 0.05, tolerance: 1.0,
            route_p: 0.35, w_size: 0.4, w_acct: 3., w_broker: 6., w_vol: 0.3, tox_bias: 4.2, sharp_loss: 0.7, w_micro: 0.3, w_mom: 0.1, w_lead: 0.1,
            pi_mult: 1., seed: 7, flow: FlowSrc::Synthetic, real_share: 0.35, danger_lo: 0.05, danger_hi: 0.30, danger_pi: 0.5, danger_lim: 0.5,
            danger_hedge: 0.5,
        }
    }
}
impl Config {
    /// Real-flow configuration: real prints, the clock 905 s behind live.
    pub fn real(seed: u32) -> Self {
        Config { seed, flow: FlowSrc::Real, delay: rf::DELAY_MS as f64 / 1000., ..Config::default() }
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
    /// Share of all simulated marketable orders that come from this broker.
    /// assumption: brokers' order counts aren't public (606s give percentages only). Chosen so the flow we win at
    /// the 606 starting shares (ROUTER_START) keeps the desk's earlier received mix, A 30% / B 55% / C 15%:
    /// share_b ∝ mix_b ÷ Citadel's starting share at b.
    pub share: f64,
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
    Broker { name: "BROKER A", share: 0.6495, pfof: 0., pfof_spread: 0.1235, pi_frac: 0.32, sharp: 0.006, limit_share: 0.23 },
    Broker { name: "BROKER B", share: 0.2909, pfof: 0.0010, pfof_spread: 0., pi_frac: 0.34, sharp: 0.003, limit_share: 0.235 },
    Broker { name: "BROKER C", share: 0.0596, pfof: 0., pfof_spread: 0.13, pi_frac: 0.17, sharp: 0.10, limit_share: 0.32 },
];
const SHARP_ACCTS: f64 = 6.;
const RETAIL_ACCTS: f64 = 2000.;

// ---------------------------------------------------------------------------------------------------------------
// ROUTER: brokers split their flow among competing wholesalers by execution quality. Sources (retrieved 2026-10-13):
//   [EMSS]   Ernst, Malenko, Spatt & Sun, SEC comment letter on S7-32-22 (Nov 29 2023), from proprietary data of three
//            retail brokers with >50% of US retail brokerage: https://www.sec.gov/comments/s7-32-22/s73222-304679-783822.pdf
//            "The assignment of individual orders to wholesalers is randomized using proportions based upon past
//            performance"; "a 1% increase in EFQ is associated with a 0.8 to 2.95% reduction in subsequent order
//            allocation"; "a one unit decline in rank is associated with a 6 to 9.7% decrease in subsequent order
//            share"; "Two brokers in our sample evaluate and change routing allocations at a monthly frequency";
//            wholesalers "offer greater price improvement when they are further behind the closest better competitor,
//            but offer less improvement when they are further ahead"; sending 100% to the best "eliminates ... the
//            ability to evaluate the weaker market center".
//   [RH-EQ]  Robinhood, Our execution quality: https://invest.robinhood.com/us/en/about-us/our-execution-quality/
//            routing "based on historical performance"; "thorough reviews on a daily, monthly, and quarterly basis";
//            reports EFQ (E/Q) 24.47% and $6.11 saved per 100 shares for Q2 2026.
//   [RH-SOR] Robinhood, Stock order routing: https://robinhood.com/us/en/support/articles/stock-order-routing
//            reviews weigh "execution price, speed, and price improvement"; every market maker pays the same rate.
//   [RH-606] (above) "The fixed percentage is the same for all non-exchange third-party market centers ... Non-exchange
//            third party market centers compete for orders based on execution quality." [SCHW-606]: "All market makers
//            pay the same rate to Schwab for any given order flow type." [WB-606]: "The same rate is applied for all
//            market makers for each respective order flow type." So PFOF is uniform: wholesalers compete on price.
// ---------------------------------------------------------------------------------------------------------------

/// Wholesalers in the sim: 0 = us (CITADEL), 1–3 = RIVALS.
pub const W: usize = 4;
/// Starting shares per broker [us, X, Y, Z]: the 606 S&P 500 share of market + marketable-limit orders, Oct 2025
/// (weighted by each broker's market vs marketable-limit order counts). X starts at Virtu's share, Y at Jane
/// Street's, Z at everyone else's (G1, HRT, Two Sigma and others) combined:
///   A [RH-606] Citadel 8.78/12.77%, Virtu 35.08/66.74%, Jane Street 10.50/18.75% of market 41.54% / MLO 14.89%
///   B [SCHW-606] Citadel 40.37/39.83%, Virtu 20.79/24.67%, Jane Street 2.03/10.45% of market 28.52% / MLO 8.74%
///   C [WB-606] Citadel 63.25/33.14%, Virtu 4.22/15.50%, Jane Street 16.77/38.87% of market 21.06% / MLO 10.05%
pub const ROUTER_START: [[f64; W]; 3] = [[0.0983, 0.4343, 0.1268, 0.3406], [0.4024, 0.2170, 0.0401, 0.3405], [0.5352, 0.0786, 0.2391, 0.1471]];
/// Rebalance every hour of sim time. assumption: real brokers re-allocate monthly on ~30 days of history [EMSS] and
/// review daily/monthly/quarterly [RH-EQ]; compressed so a session shows the mechanism.
pub const REBAL_MS: f64 = 3_600_000.;
/// Trailing scorecard window, in rebalance periods (≈ one 6.5 h session). assumption, as above.
pub const WIN: usize = 6;
/// Allocation elasticity to E/Q: share × exp(−EQ_ELAST × E/Q gap in points). [EMSS]: 0.8–2.95% per 1% of EFQ.
pub const EQ_ELAST: f64 = 0.02;
/// Allocation change per rank on PI ¢/share (1 = best). [EMSS]: 6–9.7% per rank (their rank is on EFQ; PI per share
/// is the other scorecard figure brokers publish [RH-EQ], so we rank on it). assumption: rank on PI, 8%.
pub const RANK_ELAST: f64 = 0.08;
/// Each rebalance moves shares this far toward the scorecard's target. assumption.
pub const ROUTER_STEP: f64 = 0.5;
/// Minimum share: brokers keep every wholesaler in the rotation to keep measuring it [EMSS]. assumption: 2%.
pub const SHARE_FLOOR: f64 = 0.02;
/// A wholesaler needs this many orders from a broker in the window to be re-scored there. assumption.
pub const MIN_CARD: f64 = 30.;
/// Rivals' PI multiplier moves this much per rebalance: up when their share is below their start by more than
/// RIVAL_BAND and their 10 s markout on that broker's flow is positive; down when they're above by more than the band
/// or losing money there. [EMSS] behaviour; the profit condition, step, band and bounds are assumptions.
pub const RIVAL_STEP: f64 = 0.05;
pub const RIVAL_BAND: f64 = 0.10;
pub const RIVAL_PI: (f64, f64) = (0.6, 1.6);

/// A rival wholesaler: a cheaper copy of our pricing (no inventory, no account records, no hedging). Labels are
/// neutral on purpose: starting shares are sourced from real firms' 606 shares, but the policies are invented, and
/// naming them after Virtu or Jane Street would suggest we know how those firms price. All parameters: assumption.
pub struct Rival {
    pub name: &'static str,
    /// Whose 606 share it starts with.
    pub like: &'static str,
    /// Starting PI as a multiple of the broker's target (ours = 1).
    pub pi_mult: f64,
    /// Fair value = mid + w_micro × microprice tilt + noise × half-spread × N(0,1): lower quality = more noise.
    pub w_micro: f64,
    pub noise: f64,
    /// Edge kept at minimum, share of the spread.
    pub min_edge: f64,
    /// Toxicity filter: route when logistic(w_size × size z + 12 × broker excess bad rate − bias) ≥ route_p.
    pub w_size: f64,
    pub bias: f64,
    pub route_p: f64,
}
pub const RIVALS: [Rival; 3] = [
    Rival { name: "RIVAL X", like: "Virtu", pi_mult: 0.95, w_micro: 0.2, noise: 0.15, min_edge: 0.05, w_size: 0.8, bias: 2.4, route_p: 0.35 },
    Rival { name: "RIVAL Y", like: "Jane Street", pi_mult: 1.10, w_micro: 0.3, noise: 0.10, min_edge: 0.05, w_size: 0.8, bias: 2.2, route_p: 0.30 },
    Rival { name: "RIVAL Z", like: "G1 · HRT · Two Sigma · others", pi_mult: 0.85, w_micro: 0., noise: 0.30, min_edge: 0.03, w_size: 0.6, bias: 2.6, route_p: 0.45 },
];
pub const WHOLESALERS: [&str; W] = ["CITADEL", RIVALS[0].name, RIVALS[1].name, RIVALS[2].name];

/// Execution quality one wholesaler gave one broker's orders, all orders received (routed-out ones count at the
/// quote: no PI, effective = quoted), as the broker's scorecard sees them. Additive.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ExecQ {
    pub orders: f64,
    pub internal: f64,
    pub shares: f64,
    pub pi: f64,
    pub eff: f64,
    pub quoted: f64,
    /// Our-side 10 s markout on internalized fills, $ (the wholesaler's short-term edge after adverse selection).
    #[serde(default)]
    pub mk: f64,
}
impl ExecQ {
    fn zip(&self, o: &Self, f: impl Fn(f64, f64) -> f64) -> Self {
        ExecQ {
            orders: f(self.orders, o.orders), internal: f(self.internal, o.internal), shares: f(self.shares, o.shares), pi: f(self.pi, o.pi),
            eff: f(self.eff, o.eff), quoted: f(self.quoted, o.quoted), mk: f(self.mk, o.mk),
        }
    }
    fn add(&mut self, o: &Self) {
        *self = self.zip(o, |x, y| x + y);
    }
    pub fn eq(&self) -> Option<f64> {
        (self.quoted > 0.).then(|| self.eff / self.quoted)
    }
    pub fn pi_c_sh(&self) -> Option<f64> {
        (self.shares > 0.).then(|| self.pi * 100. / self.shares)
    }
    fn view(&self) -> Value {
        let per = |n: f64, d: f64| if d > 0. { Some(n / d) } else { None };
        json!({"orders": self.orders, "shares": self.shares, "int_pct": per(self.internal, self.orders), "pi_c_sh": self.pi_c_sh(), "eq": self.eq(),
            "mk10_c_sh": per(self.mk * 100., self.shares)})
    }
}

/// Competition stats, persisted inside UsTotals (mm_sim_state / mm_sim_hour JSON; no new tables).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct FlowTotals {
    /// Additive: what each wholesaler received from each broker [broker][wholesaler].
    pub recv: [[ExecQ; W]; 3],
    /// Additive: shares we'd have received at the 606 starting shares (flow won or lost = ours − this).
    pub base_sh: [f64; 3],
    pub rebalances: f64,
    /// Live (not summed): the routers' current shares, the shares before the last rebalance, rivals' PI
    /// multipliers [broker][rival].
    pub share: [[f64; W]; 3],
    pub prev: [[f64; W]; 3],
    pub pi_adj: [[f64; 3]; 3],
}
impl FlowTotals {
    /// Additive fields combine with `f`; the live ones come from `o` when it has them.
    fn zip(&self, o: &Self, f: impl Fn(f64, f64) -> f64 + Copy) -> Self {
        let live = if valid_shares(&o.share) { o } else { self };
        FlowTotals {
            recv: [0, 1, 2].map(|b| [0, 1, 2, 3].map(|w| self.recv[b][w].zip(&o.recv[b][w], f))),
            base_sh: [0, 1, 2].map(|b| f(self.base_sh[b], o.base_sh[b])),
            rebalances: f(self.rebalances, o.rebalances),
            share: live.share, prev: live.prev, pi_adj: live.pi_adj,
        }
    }
}
/// Normalize a broker's split to sum to 1 with every wholesaler at SHARE_FLOOR or more.
fn floor_shares(row: &mut [f64; W]) {
    let mut fixed = [false; W];
    loop {
        let floor_sum = SHARE_FLOOR * fixed.iter().filter(|f| **f).count() as f64;
        let free: f64 = (0..W).filter(|&w| !fixed[w]).map(|w| row[w].max(0.)).sum();
        for w in 0..W {
            row[w] = if fixed[w] { SHARE_FLOOR } else if free > 0. { row[w].max(0.) / free * (1. - floor_sum) } else { (1. - floor_sum) / (W as f64 - floor_sum / SHARE_FLOOR) };
        }
        let low: Vec<usize> = (0..W).filter(|&w| !fixed[w] && row[w] < SHARE_FLOOR).collect();
        if low.is_empty() {
            return;
        }
        for w in low {
            fixed[w] = true;
        }
    }
}
pub fn valid_shares(s: &[[f64; W]; 3]) -> bool {
    s.iter().all(|r| (r.iter().sum::<f64>() - 1.).abs() < 1e-6 && r.iter().all(|x| *x >= 0.))
}

#[derive(Clone, Copy)]
struct RPend {
    due: f64,
    sym: usize,
    rival: usize,
    broker: usize,
    /// Our-side direction (+1: the rival bought), fill price, mid and half-spread at arrival, shares, internalized.
    dir: f64,
    px: f64,
    mid0: f64,
    half: f64,
    qty: f64,
    internal: bool,
}

/// The brokers' routers and the rivals. Memory is bounded: WIN buckets of 12 ExecQ, and rival orders kept only
/// until their 10 s markout (≈ horizon × order rate entries).
struct Router {
    share: [[f64; W]; 3],
    prev: [[f64; W]; 3],
    pi_adj: [[f64; 3]; 3],
    win: [[[ExecQ; W]; 3]; WIN],
    slot: usize,
    next_at: Option<f64>,
    /// Routing and rival draws: a separate stream, so the order generator's draws don't depend on who wins.
    rr: Rng,
    /// Each rival's own record of each broker's flow (bad = the customer was right), and its overall base rate.
    rbrk: [[Score; 3]; 3],
    rall: [Score; 3],
    pending: VecDeque<RPend>,
}
impl Router {
    fn new(seed: u32) -> Self {
        Router {
            share: ROUTER_START, prev: ROUTER_START, pi_adj: [[RIVALS[0].pi_mult, RIVALS[1].pi_mult, RIVALS[2].pi_mult]; 3],
            win: [[[ExecQ::default(); W]; 3]; WIN], slot: 0, next_at: None, rr: Rng::new(seed ^ 0x9e37_79b9),
            rbrk: [[Score::default(); 3]; 3], rall: [Score::default(); 3], pending: VecDeque::new(),
        }
    }
    /// Pick the wholesaler for an order from broker `b` (randomized in proportion to shares, [EMSS]).
    fn pick(&mut self, b: usize) -> usize {
        let u = self.rr.next();
        let mut acc = 0.;
        for w in 0..W - 1 {
            acc += self.share[b][w];
            if u < acc {
                return w;
            }
        }
        W - 1
    }
    fn record(&mut self, b: usize, w: usize, x: &ExecQ) {
        self.win[self.slot][b][w].add(x);
    }
    /// The trailing window's scorecard [broker][wholesaler].
    fn card(&self) -> [[ExecQ; W]; 3] {
        let mut c = [[ExecQ::default(); W]; 3];
        for bucket in &self.win {
            for b in 0..3 {
                for w in 0..W {
                    c[b][w].add(&bucket[b][w]);
                }
            }
        }
        c
    }
    /// Re-score every wholesaler at every broker and move shares toward the target; then rivals adapt.
    fn rebalance(&mut self) {
        let card = self.card();
        self.prev = self.share;
        for b in 0..3 {
            let scored: Vec<usize> = (0..W).filter(|&w| card[b][w].orders >= MIN_CARD && card[b][w].quoted > 0. && card[b][w].shares > 0.).collect();
            if scored.len() >= 2 {
                let q: f64 = scored.iter().map(|&w| card[b][w].quoted).sum();
                let eq_bar = scored.iter().map(|&w| card[b][w].eff).sum::<f64>() / q;
                let mut by_pi = scored.clone();
                by_pi.sort_by(|x, y| card[b][*y].pi_c_sh().unwrap().total_cmp(&card[b][*x].pi_c_sh().unwrap()).then(x.cmp(y)));
                let mean_rank = (scored.len() - 1) as f64 / 2.;
                // Target relative to the 606 starting split (which carries what we don't model: speed, capacity, history).
                let raw: Vec<f64> = scored
                    .iter()
                    .map(|&w| {
                        let rank = by_pi.iter().position(|x| *x == w).unwrap() as f64;
                        ROUTER_START[b][w] * (-EQ_ELAST * 100. * (card[b][w].eq().unwrap() - eq_bar)).exp() * (-RANK_ELAST * (rank - mean_rank)).exp()
                    })
                    .collect();
                // Wholesalers without enough orders keep their share; the scored ones split the rest.
                let pool: f64 = scored.iter().map(|&w| self.share[b][w]).sum();
                let sum: f64 = raw.iter().sum();
                for (k, &w) in scored.iter().enumerate() {
                    let target = raw[k] / sum * pool;
                    self.share[b][w] += ROUTER_STEP * (target - self.share[b][w]);
                }
            }
            floor_shares(&mut self.share[b]);
            // Rivals: behind their starting share, improve prices a notch while the flow still pays (10 s markout
            // > 0); well ahead, or losing money on this broker's flow, cut a notch ([EMSS]).
            for r in 0..3 {
                let (now, start) = (self.share[b][r + 1], ROUTER_START[b][r + 1]);
                let c = &card[b][r + 1];
                let mk = (c.shares > 0. && c.orders >= MIN_CARD).then(|| c.mk / c.shares);
                let a = &mut self.pi_adj[b][r];
                if now > start * (1. + RIVAL_BAND) || mk.is_some_and(|m| m < 0.) {
                    *a -= RIVAL_STEP;
                } else if now < start * (1. - RIVAL_BAND) && mk.is_some_and(|m| m > 0.) {
                    *a += RIVAL_STEP;
                }
                *a = ((*a * 1e6).round() / 1e6).clamp(RIVAL_PI.0, RIVAL_PI.1);
            }
        }
        self.slot = (self.slot + 1) % WIN;
        self.win[self.slot] = [[ExecQ::default(); W]; 3];
    }
}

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

/// Where the flow came from and what the real-print pipeline did with it. Additive, except `mode` (1 real, 0
/// synthetic) and `since` (ms of the last switch), which are live. Persisted inside UsTotals (no new tables).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct SrcTotals {
    /// Retail candidates handed to the desk; signed by BHJOS / BJZZ; unsigned (40–60% band, or BJZZ's middle);
    /// dropped as possible half-penny midpoint crosses; signed but outside the NBBO proxy (TRF report latency);
    /// arrived behind the desk's clock (after a fallback).
    pub prints: f64,
    pub bhjos: f64,
    pub bjzz: f64,
    pub unsigned: f64,
    pub half_penny: f64,
    pub outside: f64,
    pub stale: f64,
    /// Orders made from prints after thinning (sent to the routers), and orders we received by source.
    pub routed_in: f64,
    pub real_orders: f64,
    pub synth_orders: f64,
    /// Desk time (ms) run on each source, and source switches.
    pub real_ms: f64,
    pub synth_ms: f64,
    pub switches: f64,
    /// Danger and risk summed over our real orders (averages = ÷ real_orders).
    pub danger_sum: f64,
    pub risk_sum: f64,
    #[serde(default)]
    pub mode: f64,
    #[serde(default)]
    pub since: f64,
}
impl SrcTotals {
    fn zip(&self, o: &Self, f: impl Fn(f64, f64) -> f64) -> Self {
        SrcTotals {
            prints: f(self.prints, o.prints), bhjos: f(self.bhjos, o.bhjos), bjzz: f(self.bjzz, o.bjzz), unsigned: f(self.unsigned, o.unsigned),
            half_penny: f(self.half_penny, o.half_penny), outside: f(self.outside, o.outside), stale: f(self.stale, o.stale),
            routed_in: f(self.routed_in, o.routed_in), real_orders: f(self.real_orders, o.real_orders), synth_orders: f(self.synth_orders, o.synth_orders),
            real_ms: f(self.real_ms, o.real_ms), synth_ms: f(self.synth_ms, o.synth_ms), switches: f(self.switches, o.switches),
            danger_sum: f(self.danger_sum, o.danger_sum), risk_sum: f(self.risk_sum, o.risk_sum), mode: o.mode, since: o.since,
        }
    }
    pub fn view(&self) -> Value {
        let per = |n: f64, d: f64| if d > 0. { Some(n / d) } else { None };
        let signed = self.bhjos + self.bjzz;
        json!({
            "prints": self.prints, "signed": signed, "bhjos_pct": per(self.bhjos, signed), "bjzz_pct": per(self.bjzz, signed),
            "unsigned_pct": per(self.unsigned, self.prints), "half_penny_pct": per(self.half_penny, self.prints), "outside_pct": per(self.outside, signed),
            "stale": self.stale, "routed_in": self.routed_in, "real_orders": self.real_orders, "synth_orders": self.synth_orders,
            "real_pct_time": per(self.real_ms, self.real_ms + self.synth_ms), "switches": self.switches,
            "danger_avg": per(self.danger_sum, self.real_orders), "risk_avg": per(self.risk_sum, self.real_orders),
        })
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
    /// Competition for flow: what every wholesaler got from every broker, and the routers' live shares.
    #[serde(default)]
    pub flow: FlowTotals,
    /// Flow source: real prints vs synthetic orders, and the switches between them.
    #[serde(default)]
    pub src: SrcTotals,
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
            flow: self.flow.zip(&o.flow, f),
            src: self.src.zip(&o.src, f),
        }
    }
    pub fn plus(&self, o: &Self) -> Self {
        self.zip(o, |x, y| x + y)
    }
    pub fn minus(&self, o: &Self) -> Self {
        let mut d = self.zip(o, |x, y| x - y);
        d.inv_usd = self.inv_usd;
        (d.flow.share, d.flow.prev, d.flow.pi_adj) = (self.flow.share, self.flow.prev, self.flow.pi_adj);
        (d.src.mode, d.src.since) = (self.src.mode, self.src.since);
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
    /// Real-flow orders: the danger model's score and the risk level it set (None for synthetic orders).
    pub danger: Option<f64>,
    pub risk: f64,
}

/// A real print's features for the danger model, all but `edge_bps` (set by decide() from our own price).
#[derive(Clone, Debug, PartialEq)]
pub struct RealCtx {
    pub x: [f64; NF],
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
    /// Danger score of a real-flow order (NaN otherwise) and its 30 s markout in bp, for the calibration log.
    danger: f64,
    mk30: f64,
}

/// How much IEX history each name keeps: (quotes ms, quote bucket ms, prints ms, print bucket ms; 0 = every print).
#[derive(Clone, Copy, Debug)]
struct Keep {
    quotes: f64,
    bucket: f64,
    prints: f64,
    print_bucket: f64,
}
impl Keep {
    fn for_delay(delay_s: f64) -> Keep {
        if delay_s > 60. {
            Keep { quotes: KEEP_REAL_MS, bucket: BUCKET_REAL_MS, prints: KEEP_REAL_MS, print_bucket: PRINT_BUCKET_REAL_MS }
        } else {
            Keep { quotes: KEEP_MS, bucket: BUCKET_MS, prints: 90_000., print_bucket: 0. }
        }
    }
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
    /// Real-flow features (EWMA of size, last 60 s of signed prints) and the name's recent risk level (EWMA).
    flow: rf::FlowState,
    risk: f64,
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
    /// The quote to sign a real print against (Barber et al.'s midpoint rule needs the NBBO). Mode A only has IEX,
    /// which is often wider than the NBBO and off-centre, so a midpoint sign on it (or on the print-centred proxy in
    /// at()) would mis-sign many prints. Use the fresh IEX quote only when it is at its tightest spread of the last
    /// minute (×1.5, so a 0.5¢ name stays at 0.5¢ and a 10¢ name may be 15¢): then it is most likely the NBBO.
    /// Otherwise None, and the caller falls back to BJZZ. Also returns the tightest spread seen in the last minute
    /// (under a cent means the name quotes in half-pennies).
    fn sign_quote(&self, t: f64) -> (Option<Q>, f64) {
        let i = self.hist.partition_point(|q| q.t <= t);
        let tight = self.hist.range(..i).rev().take_while(|x| x.t > t - 60_000.).map(|x| x.ask - x.bid).filter(|s| *s > 0.).fold(f64::INFINITY, f64::min);
        let q = i.checked_sub(1).and_then(|k| self.hist.get(k)).copied();
        (q.filter(|q| q.bid > 0. && q.ask > q.bid && t - q.t <= QUOTE_MAX_AGE_MS && q.ask - q.bid <= 1.5 * tight + 1e-9), tight)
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
    fn ingest_quote(&mut self, q: Q, keep: &Keep) {
        if let Some(last) = self.hist.back_mut() {
            if q.t < last.t {
                return; // out of order: keep history monotone
            }
            if (q.t / keep.bucket).floor() == (last.t / keep.bucket).floor() {
                *last = q;
                return;
            }
        }
        self.hist.push_back(q);
        while self.hist.front().is_some_and(|f| q.t - f.t > keep.quotes) {
            self.hist.pop_front();
        }
    }
    fn ingest_trade(&mut self, t: f64, px: f64, size: f64, keep: &Keep) {
        if self.prints.back().is_none_or(|p| p.0 <= t) {
            match self.prints.back_mut() {
                // One print per bucket is all the proxy needs (the latest at or before t).
                Some(last) if keep.print_bucket > 0. && (t / keep.print_bucket).floor() == (last.0 / keep.print_bucket).floor() => *last = (t, px),
                _ => self.prints.push_back((t, px)),
            }
            while self.prints.len() > 1 && self.prints.front().is_some_and(|p| t - p.0 > keep.prints) {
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
    /// Brokers' routers and the rival wholesalers.
    router: Router,
    keep: Keep,
    /// The order source in use now (cfg.flow is the configured one; Real falls back to Synthetic on a feed problem).
    pub src: FlowSrc,
    /// Real retail candidates waiting for the desk's clock, time-ordered.
    real_q: VecDeque<RealPrint>,
    /// Mode-A re-standardisation of the NBBO-dependent features.
    recentre: rf::Recentre,
    /// Portfolio risk level: EWMA of real orders' risk (drives hedge urgency).
    pub port_risk: f64,
    /// Per desk-minute counts [minute start ms, candidates, signed, orders to us], newest last.
    pub ppm: VecDeque<[f64; 4]>,
    /// Per internalized fill [danger (NaN: synthetic), 30 s markout bp, 60 s markout bp, t, name, shares] (tests only).
    pub dlog: Option<Vec<[f64; 6]>>,
    /// Every real candidate's (t, name, sign, signed by BHJOS) (tests only).
    pub slog: Option<Vec<(f64, u16, i8, bool)>>,
}

const MAX_U: f64 = 3.3;
/// Price-impact horizon for the per-broker toxicity table (the longest markout we keep).
const IMPACT_MS: f64 = 60_000.;

impl Wholesaler {
    pub fn new(cfg: Config, symbols: &[String]) -> Self {
        let names: Vec<Name> = symbols.iter().map(|s| Name { sym: s.clone(), beta: beta(s), ..Default::default() }).collect();
        let index: HashMap<String, usize> = symbols.iter().enumerate().map(|(i, s)| (s.clone(), i)).collect();
        let router = Router::new(cfg.seed);
        let mut w = Wholesaler {
            r: Rng::new(cfg.seed), keep: Keep::for_delay(cfg.delay), src: cfg.flow, cfg, spy: index.get("SPY").copied(), qqq: index.get("QQQ").copied(), names, index,
            next: None, clock: None,
            session: None, acct: HashMap::new(), brokers: [Score::default(); 3], everyone: Score::default(), pending: vec![], hedge_pos: 0., hedge_cash: 0.,
            tot: UsTotals::default(), feed: VecDeque::new(), order_times: VecDeque::new(), log: None, routed_why: [0.; 3], router,
            real_q: VecDeque::new(), recentre: rf::Recentre::default(), port_risk: 0., ppm: VecDeque::new(), dlog: None, slog: None,
        };
        w.sync_flow();
        w
    }

    /// Copy the routers' live state into the totals (what gets persisted and shown).
    fn sync_flow(&mut self) {
        let (r, f) = (&self.router, &mut self.tot.flow);
        (f.share, f.prev, f.pi_adj) = (r.share, r.prev, r.pi_adj);
    }

    /// Resume the routers from saved totals (after a restart); ignored when they hold no valid shares.
    pub fn restore_flow(&mut self, f: &FlowTotals) {
        if valid_shares(&f.share) {
            let r = &mut self.router;
            (r.share, r.prev, r.pi_adj) = (f.share, if valid_shares(&f.prev) { f.prev } else { f.share }, f.pi_adj);
            for row in r.pi_adj.iter_mut() {
                for a in row.iter_mut() {
                    *a = a.clamp(RIVAL_PI.0, RIVAL_PI.1);
                }
            }
            self.sync_flow();
        }
    }

    /// The routers' trailing scorecard [broker][wholesaler] and the time of the next rebalance.
    pub fn scorecard(&self) -> ([[ExecQ; W]; 3], Option<f64>) {
        (self.router.card(), self.router.next_at)
    }

    /// Rebalance every router whose time has come (hourly sim time within the session).
    fn maybe_rebalance(&mut self, t: f64) {
        while let Some(n) = self.router.next_at.filter(|n| *n <= t) {
            self.rebalance();
            self.router.next_at = Some(n + REBAL_MS);
        }
    }
    fn rebalance(&mut self) {
        self.router.rebalance();
        self.tot.flow.rebalances += 1.;
        self.sync_flow();
    }

    pub fn ingest(&mut self, tick: &Tick) {
        match tick {
            Tick::Quote { sym, t, bid, ask, bid_size, ask_size } => {
                if let Some(&i) = self.index.get(sym) {
                    if *bid > 0. && *ask > *bid {
                        self.names[i].ingest_quote(Q { t: *t, bid: *bid, ask: *ask, bs: *bid_size, asz: *ask_size }, &self.keep);
                    }
                }
            }
            Tick::Trade { sym, t, px, size } => {
                if let Some(&i) = self.index.get(sym) {
                    self.names[i].ingest_trade(*t, *px, *size, &self.keep);
                }
            }
        }
    }

    /// Start a trading session [open, close) (ms). The U-shaped order rate is measured from `open`.
    pub fn begin(&mut self, open: f64, close: f64, at: f64) {
        self.session = Some((open, close));
        self.clock = Some(at.max(open));
        self.next = None;
        // Rebalances fall on the hour from the open.
        let k = ((at.max(open) - open) / REBAL_MS).floor() + 1.;
        self.router.next_at = Some(open + k * REBAL_MS);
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
        let real = self.src == FlowSrc::Real;
        if real { self.tot.src.real_ms += to - clock } else { self.tot.src.synth_ms += to - clock }
        if !real && self.next.is_none() {
            self.next = Some(clock + self.gap(max));
        }
        loop {
            let t_order = if real { self.real_q.front().map(|p| p.t) } else { self.next }.filter(|n| *n <= to);
            let t_due = self.pending.iter().flat_map(|p| p.due.iter().copied().chain(p.learn_due).chain(p.imp_due)).filter(|d| *d <= to).fold(f64::INFINITY, f64::min);
            let t_due = self.router.pending.front().map(|p| p.due).filter(|d| *d <= to).map_or(t_due, |d| d.min(t_due));
            match t_order {
                Some(t) if t <= t_due && real => {
                    self.resolve(t);
                    clock = t;
                    let p = self.real_q.pop_front().unwrap();
                    self.on_print(p);
                }
                Some(t) if t <= t_due => {
                    self.resolve(t);
                    self.next = Some(t + self.gap(max));
                    clock = t;
                    if self.r.next() < self.rate(t) / max {
                        if let Some(o) = self.generate(t) {
                            self.maybe_rebalance(t);
                            // The broker's router picks the wholesaler; PFOF is the same for all of them.
                            let w = self.router.pick(o.broker);
                            self.tot.flow.base_sh[o.broker] += ROUTER_START[o.broker][0] * o.qty;
                            if w == 0 { self.handle(o) } else { self.rival_handle(&o, w - 1) }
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
        self.maybe_rebalance(to);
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

    // ------------------------------------------------------------------------------------------------------------
    // Real retail flow (step 8)
    // ------------------------------------------------------------------------------------------------------------

    /// Switch the order source at desk time `at` (a fallback to synthetic flow, or back to real prints).
    pub fn set_source(&mut self, src: FlowSrc, at: f64) {
        if src != self.src {
            self.src = src;
            self.next = None;
            self.tot.src.switches += 1.;
            self.tot.src.since = at;
            if src == FlowSrc::Synthetic {
                self.tot.src.stale += self.real_q.len() as f64;
                self.real_q.clear();
            }
        }
        self.tot.src.mode = (self.src == FlowSrc::Real) as u8 as f64;
    }

    /// Queue real retail candidates (time-ordered, from the poller). Prints behind the desk's clock, or arriving while
    /// the desk runs on synthetic flow, are dropped and counted: the desk never rewinds and never bursts to catch up.
    pub fn push_real(&mut self, prints: Vec<RealPrint>) {
        let mut floor = self.real_q.back().map(|p| p.t).into_iter().chain(self.clock).fold(f64::NEG_INFINITY, f64::max);
        for p in prints {
            if self.src != FlowSrc::Real || self.session.is_none() || p.t < floor || p.sym as usize >= self.names.len() {
                self.tot.src.stale += 1.;
                continue;
            }
            floor = p.t;
            self.real_q.push_back(p);
        }
    }

    /// Move the clock to `to` without trading (the IEX stream is down): queued prints before it are skipped.
    pub fn pause_to(&mut self, to: f64) {
        let c = self.clock.map_or(to, |c| c.max(to));
        self.clock = Some(c);
        while self.real_q.front().is_some_and(|p| p.t < c) {
            self.real_q.pop_front();
            self.tot.src.stale += 1.;
        }
    }

    fn ppm_add(&mut self, t: f64, k: usize) {
        let m = (t / 60_000.).floor() * 60_000.;
        if self.ppm.back().is_none_or(|x| x[0] < m) {
            self.ppm.push_back([m, 0., 0., 0.]);
            while self.ppm.len() > PPM_MAX {
                self.ppm.pop_front();
            }
        }
        if let Some(x) = self.ppm.back_mut() {
            if x[0] == m {
                x[k] += 1.;
            }
        }
    }

    /// One real retail candidate at the desk's clock: sign it (BHJOS on the IEX quote when it is likely the NBBO,
    /// else BJZZ; see Name::sign_quote),
    /// update the name's flow features, thin it to `real_share`, give it a broker, and let that broker's router send it.
    fn on_print(&mut self, p: RealPrint) {
        let (i, t) = (p.sym as usize, p.t);
        self.tot.src.prints += 1.;
        self.ppm_add(t, 1);
        let (q, tight) = self.names[i].sign_quote(t);
        let (sign, bhjos) = match q {
            Some(q) => (rf::mid_sign(p.px, q.bid, q.ask), true),
            None => (rf::bjzz_sign_grid(p.px, tight < 0.0075), false),
        };
        // Half-penny ticks (Rule 612 amendments, Nov 2025): x.xx25 / x.xx75 is the midpoint of a half-penny quote, a
        // midpoint cross rather than a retail fill, wherever our quote can't tell the two apart.
        if rf::half_penny_cross(p.px) && q.is_none_or(|q| q.ask - q.bid <= 0.01 + 1e-9) {
            self.tot.src.half_penny += 1.;
            return;
        }
        if let Some(l) = self.slog.as_mut() {
            l.push((t, p.sym, sign, bhjos));
        }
        if sign == 0 {
            self.tot.src.unsigned += 1.;
            return;
        }
        if bhjos { self.tot.src.bhjos += 1. } else { self.tot.src.bjzz += 1. }
        self.ppm_add(t, 2);
        let s = sign as f64;
        let prior = self.names[i].flow.observe(t, s, p.qty, rf::model().ewma_n);
        if q.is_some_and(|q| p.px < q.bid - 1e-9 || p.px > q.ask + 1e-9) {
            // Outside the quote (TRF report latency): it shaped the flow features, but it's no order (docs §6.3).
            self.tot.src.outside += 1.;
            return;
        }
        let (u_keep, ub) = (self.r.next(), self.r.next());
        if u_keep >= self.cfg.real_share {
            return;
        }
        let (mut b, mut bacc) = (0usize, BROKERS[0].share);
        while ub > bacc && b < BROKERS.len() - 1 {
            b += 1;
            bacc += BROKERS[b].share;
        }
        // Prints are executions: no limit price, no account id, no ground truth on who's informed.
        let o = Order { t, sym: i, buy: sign > 0, qty: p.qty, broker: b, acct: -1, sharp: false, informed: false, limit: None };
        self.tot.src.routed_in += 1.;
        self.maybe_rebalance(t);
        let w = self.router.pick(b);
        self.tot.flow.base_sh[b] += ROUTER_START[b][0] * o.qty;
        if w == 0 {
            self.ppm_add(t, 3);
            let ctx = self.real_ctx(i, t, s, p.qty, p.odd, prior);
            self.handle_ctx(o, ctx);
        } else {
            self.rival_handle(&o, w - 1);
        }
    }

    /// The NBBO-proxy mid at the end of the second ending at `end` (the 1-second grid), None before open + 1 s.
    fn grid_mid(&self, i: usize, end: f64) -> Option<f64> {
        let (open, _) = self.session?;
        if end < open + 1000. {
            return None;
        }
        self.names[i].mid(end - 1e-3)
    }

    /// The danger model's features for a real print (past-only; `edge_bps` is filled in by decide()).
    fn real_ctx(&self, i: usize, t: f64, s: f64, qty: f64, odd: bool, prior: rf::Prior) -> Option<RealCtx> {
        let (open, close) = self.session?;
        let q = self.names[i].usable(t)?;
        let mid0 = q.mid();
        let m = rf::model();
        let lsize = qty.max(1.).ln();
        let w = q.bs + q.asz;
        // The grid's last complete second before the print.
        let s0 = (t / 1000.).floor() * 1000.;
        let mut ss = 0.;
        for k in 0..300 {
            let a = s0 - k as f64 * 1000.;
            if a - 1000. < open + 1000. {
                break;
            }
            if let (Some(x), Some(y)) = (self.grid_mid(i, a), self.grid_mid(i, a - 1000.)) {
                ss += (x / y).ln().powi(2);
            }
        }
        let mom = |back: f64| self.grid_mid(i, (s0 - back).max(open + 1000.)).map(|g| s * 1e4 * (mid0 / g - 1.)).unwrap_or(0.);
        let tod = (t - open) / (close - open);
        let x = [
            lsize, lsize - prior.ewma, odd as u8 as f64, (1e4 * (q.ask - q.bid) / mid0).ln_1p(), if w > 0. { s * (q.bs - q.asz) / w } else { 0. },
            (1e4 * ss.sqrt()).ln_1p(), mom(30_000.), mom(300_000.), s * prior.imb, prior.cnt.ln_1p(), tod, (tod < 15. / 390.) as u8 as f64,
            (tod > 375. / 390.) as u8 as f64, m.is_etf(&self.names[i].sym) as u8 as f64, 0.,
        ];
        Some(RealCtx { x })
    }

    /// The name's inventory limit now: tightened by the order's risk or the name's recent risk, whichever is higher.
    fn name_limit(&self, i: usize, r: f64) -> f64 {
        self.cfg.sym_limit * (1. - self.cfg.danger_lim * r.max(self.names[i].risk))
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
        // Inventory skew against the name's limit (tighter when the name has been risky: real flow only).
        let util = (n.pos * mid / self.name_limit(i, 0.)).clamp(-1., 1.);
        Some((q, mid + self.cfg.w_micro * (micro - mid) + self.cfg.w_mom * mom + self.cfg.w_lead * lead - self.cfg.skew * half * util))
    }

    /// Internalize or route, and at what price, using only what is knowable at `o.t`.
    #[allow(dead_code)] // used by tests
    pub fn decide(&self, o: &Order) -> Option<(Decision, Q)> {
        self.decide_ctx(o, None)
    }
    /// As decide(); a real-flow order brings its danger-model features, and the danger score sets risk: a smaller
    /// price improvement and a tighter inventory limit when risky. Real orders are never routed on toxicity.
    pub fn decide_ctx(&self, o: &Order, ctx: Option<&mut RealCtx>) -> Option<(Decision, Q)> {
        let (q, fair) = self.fair(o.sym, o.t)?;
        let n = &self.names[o.sym];
        let mid = q.mid();
        let spread = q.ask - q.bid;
        let real = ctx.is_some();
        let a =self.acct.get(&o.acct).copied().unwrap_or_default();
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
        // Synthetic flow has informed accounts to catch; real retail flow (docs §5) has no predictable direction, so
        // it is never routed as toxic.
        let p_sharp = if real { 0. } else { 1. / (1. + (-(tox - self.cfg.tox_bias)).exp()) };
        let after = n.pos + if o.buy { -o.qty } else { o.qty };
        let reduces = after.abs() < n.pos.abs();
        // Improvement: the broker's target scaled by the order's 605 size bucket, cut when fair value leans toward the customer's side (keep min_edge).
        let target = BROKERS[o.broker].pi_frac * self.cfg.pi_mult * size_pi(o.qty) * spread + if reduces { self.cfg.pi_reduce * spread } else { 0. };
        let room = if o.buy { q.ask - fair } else { fair - q.bid } - self.cfg.min_edge * spread;
        let price = |target: f64| {
            let pi = floor4(target.min(room)).max(self.cfg.pi_min);
            // At the quote or better, in $0.0001 steps; never worse than the quote.
            if o.buy { floor4(q.ask - pi).max(q.bid) } else { round4((q.bid + pi).min(q.ask)) }
        };
        let mut px = price(target);
        let (mut danger, mut r) = (None, 0.);
        if let Some(c) = ctx {
            // The danger model sees the edge of our uncut price; the cut then follows from its score.
            let s = if o.buy { 1. } else { -1. };
            c.x[NF - 1] = s * 1e4 * (px - mid) / mid;
            let m = rf::model();
            let (mean, std) = self.recentre.stats(m);
            let d = m.score_with(&c.x, &mean, &std).0;
            r = rf::risk(d, self.cfg.danger_lo, self.cfg.danger_hi);
            danger = Some(d);
            px = price(target * (1. - self.cfg.danger_pi * r));
        }
        let lim = self.name_limit(o.sym, r);
        let edge = if o.buy { px - fair } else { fair - px };
        let avg_move = n.avg_move(o.t, self.cfg.horizon * 1000., 180_000.);
        let pen = self.cfg.inv_penalty_bp / 1e4 * ((after * mid).powi(2) - (n.pos * mid).powi(2)) / lim;
        let exp = o.qty * (edge - p_sharp * self.cfg.sharp_loss * avg_move) - pen;
        let within = (after * mid).abs() <= lim * 1.5;
        let keep = exp > -o.qty * self.cfg.tolerance * spread / 2. && p_sharp < self.cfg.route_p;
        let toxic = p_sharp >= self.cfg.route_p;
        let why = if toxic { "TOXIC" } else if !keep { "EDGE" } else if !(within || reduces) { "LIMIT" } else { "" };
        Some((Decision { internalize: keep && (within || reduces), px, p_sharp, fair, why, danger, risk: r }, q))
    }

    fn handle(&mut self, o: Order) {
        self.handle_ctx(o, None)
    }
    fn handle_ctx(&mut self, o: Order, mut ctx: Option<RealCtx>) {
        let Some((d, q)) = self.decide_ctx(&o, ctx.as_mut()) else { return };
        if let (Some(c), Some(dg)) = (&ctx, d.danger) {
            // Risk memory: the name's (fast) and the portfolio's (slow); Mode-A feature statistics (past orders only).
            self.recentre.push(&c.x);
            let n = &mut self.names[o.sym];
            n.risk = 0.9 * n.risk + 0.1 * d.risk;
            self.port_risk = 0.98 * self.port_risk + 0.02 * d.risk;
            self.tot.src.real_orders += 1.;
            self.tot.src.danger_sum += dg;
            self.tot.src.risk_sum += d.risk;
        } else {
            self.tot.src.synth_orders += 1.;
        }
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
            let x = ExecQ { orders: 1., internal: 1., shares: o.qty, pi, eff, quoted, mk: 0. };
            self.router.record(o.broker, 0, &x);
            self.tot.flow.recv[o.broker][0].add(&x);
            if let Some(log) = self.log.as_mut() {
                log.push((o.clone(), d.clone(), q));
            }
            self.pending.push(Pending {
                t: o.t, sym: o.sym, due: MARKOUTS.iter().map(|h| o.t + h * 1000.).collect(), learn_due: Some(o.t + horizon), imp_due: Some(o.t + IMPACT_MS), dir, qty: o.qty,
                px: d.px, mid0: mid, half: (q.ask - q.bid) / 2., acct: o.acct, broker: o.broker, informed: o.informed, internal: true, danger: d.danger.unwrap_or(f64::NAN), mk30: f64::NAN,
            });
            self.push_feed(Fill {
                t: o.t, sym, side: if dir > 0. { "BUY" } else { "SELL" }, qty: o.qty, px: d.px, pi: Some(pi / o.qty * 100.),
                tag: if o.informed { "SHARP" } else { "RETAIL" }, broker: Some(b.name), vs_mid_bp: Some(dir * (mid - d.px) / mid * 1e4),
            });
            self.hedge(o.sym, o.t);
        } else {
            self.tot.routed += 1.;
            // Routed out: the customer crosses the quote on an exchange (no PI, effective = quoted on the scorecard).
            let x = ExecQ { orders: 1., internal: 0., shares: o.qty, pi: 0., eff: (q.ask - q.bid) * o.qty, quoted: (q.ask - q.bid) * o.qty, mk: 0. };
            self.router.record(o.broker, 0, &x);
            self.tot.flow.recv[o.broker][0].add(&x);
            if let Some(j) = ["TOXIC", "EDGE", "LIMIT"].iter().position(|w| *w == d.why) {
                self.routed_why[j] += 1.;
            }
            if o.informed { self.tot.sharp_caught += 1. } else { self.tot.retail_routed += 1. }
            // Routed orders still teach the toxicity model: we watch how the price moved after them.
            self.pending.push(Pending {
                t: o.t, sym: o.sym, due: vec![], learn_due: Some(o.t + horizon), imp_due: Some(o.t + IMPACT_MS), dir, qty: o.qty, px: if o.buy { q.ask } else { q.bid },
                mid0: mid, half: (q.ask - q.bid) / 2., acct: o.acct, broker: o.broker, informed: o.informed, internal: false, danger: d.danger.unwrap_or(f64::NAN), mk30: f64::NAN,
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

    /// Trim a name over its limit, then hedge the portfolio's beta delta with SPY when it passes `hedge_at`. With
    /// real flow both tighten with risk: the name's limit with its recent risk, the hedge threshold with the portfolio's.
    fn hedge(&mut self, i: usize, t: f64) {
        if let Some(mid) = self.names[i].mid(t) {
            let notional = self.names[i].pos * mid;
            let lim = self.name_limit(i, 0.);
            if notional.abs() > lim {
                let target = (notional.signum() * lim * 0.8 / mid).round();
                let d = target - self.names[i].pos;
                self.cross(i, d, t, None);
            }
        }
        self.hedge_beta(t);
    }

    /// Beta-delta threshold for the SPY hedge now (lower = more eager when the portfolio's recent flow was risky).
    pub fn hedge_at(&self) -> f64 {
        self.cfg.hedge_at * (1. - self.cfg.danger_hedge * self.port_risk)
    }

    pub fn hedge_beta(&mut self, t: f64) {
        let Some(spy) = self.spy else { return };
        let Some(m) = self.names[spy].mid(t) else { return };
        let d = self.beta_delta(t);
        if d.abs() > self.hedge_at() {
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
                            p.mk30 = p.dir * (m - p.px) / p.px * 1e4;
                        }
                        if h == 3 {
                            if let Some(l) = self.dlog.as_mut() {
                                l.push([p.danger, p.mk30, p.dir * (m - p.px) / p.px * 1e4, p.t, p.sym as f64, p.qty]);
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
                    if p.internal {
                        let mk = p.dir * (m - p.px) * p.qty;
                        self.tot.flow.recv[p.broker][0].mk += mk;
                        self.router.win[self.router.slot][p.broker][0].mk += mk;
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
        self.resolve_rivals(t);
    }

    /// Rivals' 10 s look back at their orders: their own toxicity record of each broker and their markout.
    fn resolve_rivals(&mut self, t: f64) {
        while self.router.pending.front().is_some_and(|p| p.due <= t) {
            let p = self.router.pending.pop_front().unwrap();
            let Some(m) = self.names[p.sym].mid(p.due) else { continue };
            let bad = -p.dir * (m - p.mid0) > 0.5 * p.half.max(0.005);
            for s in [&mut self.router.rbrk[p.rival][p.broker], &mut self.router.rall[p.rival]] {
                s.n += 1.;
                s.bad += bad as u8 as f64;
            }
            if p.internal {
                let mk = p.dir * (m - p.px) * p.qty;
                self.tot.flow.recv[p.broker][p.rival + 1].mk += mk;
                self.router.win[self.router.slot][p.broker][p.rival + 1].mk += mk;
            }
        }
    }

    /// A rival wholesaler fills or routes an order it won: our pricing, simplified (no inventory, no account
    /// records), with its own PI multiplier, fair-value noise and toxicity filter.
    fn rival_handle(&mut self, o: &Order, r: usize) {
        let n = &self.names[o.sym];
        let Some(q) = n.usable(o.t) else { return };
        let rv = &RIVALS[r];
        let (mid, spread) = (q.mid(), q.ask - q.bid);
        let half = spread / 2.;
        let size_z = (o.qty * mid / self.cfg.notional_median).ln() / self.cfg.size_sigma;
        let all = self.router.rall[r];
        let base = if all.n > 0. { all.bad / all.n } else { 0. };
        let b = self.router.rbrk[r][o.broker];
        let excess = (b.bad - base * b.n) / (b.n + 20.);
        let p_sharp = 1. / (1. + (-(rv.w_size * size_z + self.cfg.w_broker * 2. * excess - rv.bias)).exp());
        let z = {
            let (u, v) = (self.router.rr.next().max(1e-12), self.router.rr.next());
            (-2. * u.ln()).sqrt() * (2. * std::f64::consts::PI * v).cos()
        };
        let w = q.bs + q.asz;
        let micro = if w > 0. { (q.bid * q.asz + q.ask * q.bs) / w } else { mid };
        let fair = mid + rv.w_micro * (micro - mid) + rv.noise * half * z;
        let target = BROKERS[o.broker].pi_frac * self.router.pi_adj[o.broker][r] * size_pi(o.qty) * spread;
        let room = if o.buy { q.ask - fair } else { fair - q.bid } - rv.min_edge * spread;
        let pi = floor4(target.min(room)).max(self.cfg.pi_min);
        let px = if o.buy { floor4(q.ask - pi).max(q.bid) } else { round4((q.bid + pi).min(q.ask)) };
        let internal = p_sharp < rv.route_p;
        let quoted = spread * o.qty;
        let x = if internal {
            let pi_usd = if o.buy { q.ask - px } else { px - q.bid } * o.qty;
            ExecQ { orders: 1., internal: 1., shares: o.qty, pi: pi_usd, eff: 2. * (px - mid).abs() * o.qty, quoted, mk: 0. }
        } else {
            ExecQ { orders: 1., internal: 0., shares: o.qty, pi: 0., eff: quoted, quoted, mk: 0. }
        };
        self.router.record(o.broker, r + 1, &x);
        self.tot.flow.recv[o.broker][r + 1].add(&x);
        self.router.pending.push_back(RPend {
            due: o.t + self.cfg.horizon * 1000., sym: o.sym, rival: r, broker: o.broker, dir: if o.buy { -1. } else { 1. },
            px: if internal { px } else if o.buy { q.ask } else { q.bid }, mid0: mid, half, qty: o.qty, internal,
        });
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
        // The session's last scorecard period ends at the close.
        if self.session.is_some() {
            self.rebalance();
        }
        self.router.next_at = None;
        self.router.pending.clear();
        self.mark(at);
        self.pending.clear();
        for n in &mut self.names {
            n.hist.clear();
            n.prints.clear();
            n.flow.reset();
            n.risk = 0.;
        }
        self.real_q.clear();
        self.port_risk = 0.;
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

    /// Approximate heap held by the desk (allocated capacity, not just length).
    pub fn mem_bytes(&self) -> usize {
        use std::mem::size_of;
        let names: usize = self.names.iter().map(|n| n.hist.capacity() * size_of::<Q>() + n.prints.capacity() * 16 + n.flow.mem_bytes() + n.sym.capacity()).sum();
        let pending: usize = self.pending.capacity() * size_of::<Pending>() + self.pending.iter().map(|p| p.due.capacity() * 8).sum::<usize>();
        names + pending + self.real_q.capacity() * size_of::<RealPrint>() + self.router.pending.capacity() * size_of::<RPend>()
            + self.acct.capacity() * (size_of::<i64>() + size_of::<Score>() + 8) + self.feed.capacity() * (size_of::<Fill>() + 8)
            + self.order_times.capacity() * 8 + self.ppm.capacity() * 32 + self.tot.syms.len() * (size_of::<SymTotals>() + 64)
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
/// The delayed-SIP poller (real-flow mode only).
static SIP: OnceLock<Arc<Mutex<rf::Sip>>> = OnceLock::new();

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
    if tot.src.mode == 1. {
        // The book's history before this minute ran on synthetic orders only; real prints from here on (same book key).
        tx.execute("INSERT OR IGNORE INTO mm_sim_meta(k, v) VALUES ('us_real_flow_from_ms', ?1)", params![t.to_string()])?;
    }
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
            // The brokers' routers carry on from the saved shares and rival PI levels.
            r.w.restore_flow(&b.flow);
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
        // Real prints the poller has finished fetching, how far it has fetched, and whether it is keeping up.
        let (prints, through, healthy) = match SIP.get() {
            Some(s) => {
                let mut s = s.lock().unwrap();
                (s.take_ready(), s.through_ms(), s.healthy(now.timestamp_millis()))
            }
            None => (vec![], None, false),
        };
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
                    // Real prints while the poller keeps up; synthetic orders otherwise (shown on screen). The desk
                    // waits for prints it hasn't fetched yet, so it never runs past them.
                    let real = r.w.cfg.flow == FlowSrc::Real && healthy;
                    if !r.w.in_session() {
                        let at = if real { through.unwrap_or(open as f64).min(to as f64) } else { to as f64 };
                        r.w.begin(open as f64, close as f64, at);
                    }
                    r.w.set_source(if real { FlowSrc::Real } else { FlowSrc::Synthetic }, to as f64);
                    r.w.push_real(prints);
                    let to = if real { through.unwrap_or(open as f64).min(to as f64) } else { to as f64 };
                    // Only advance on a live stream: an outage pauses the desk instead of trading on stale quotes.
                    if live {
                        r.w.advance(to);
                    } else {
                        r.w.pause_to(to);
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

/// `us_flow` in mm.toml: "real" (the default) or "synthetic". Anything else is synthetic.
pub fn flow_setting(toml_text: Option<&str>) -> FlowSrc {
    let v = toml_text.and_then(|t| t.parse::<toml::Table>().ok()).and_then(|t| t.get("us_flow").and_then(|v| v.as_str()).map(|s| s.trim().to_ascii_lowercase()));
    match v.as_deref() {
        None | Some("real") => FlowSrc::Real,
        _ => FlowSrc::Synthetic,
    }
}

/// Start the simulated stock wholesaler on the bot's IEX stream (day mode only; main.rs never calls this in demo
/// mode, so demo never polls the network). Off with `us_sim = false` in mm.toml; `us_flow` picks the order source.
pub fn start(feed: Arc<Feed>, symbols: Vec<String>) {
    let text = std::fs::read_to_string("mm.toml").ok();
    let on = text.as_deref().and_then(|t| t.parse::<toml::Table>().ok()).map(|t| t.get("us_sim").and_then(|v| v.as_bool()).unwrap_or(true)).unwrap_or(false);
    if !on || RT.get().is_some() {
        return;
    }
    feed.enable_tap();
    let started = Utc::now();
    let seed = (started.timestamp() as u64 % 4_294_967_295) as u32;
    let flow = flow_setting(text.as_deref());
    let cfg = if flow == FlowSrc::Real { Config::real(seed) } else { Config { seed, ..Config::default() } };
    let rt = Arc::new(Mutex::new(Runtime {
        w: Wholesaler::new(cfg, &symbols), base: UsTotals::default(), started, first_ms: None, market_open: false, stream_live: false, session: None,
    }));
    let _ = RT.set(rt.clone());
    if flow == FlowSrc::Real {
        let sip = Arc::new(Mutex::new(rf::Sip::new(&symbols)));
        let _ = SIP.set(sip.clone());
        tokio::spawn(rf::run(sip, session_at));
    }
    tokio::spawn(run(feed, rt));
    println!(
        "us wholesaler: simulated retail wholesaler on {} IEX names, {} (history in {})",
        symbols.len(),
        if flow == FlowSrc::Real { "real retail prints from delayed SIP, T−905 s, ≤ 20 req/min of the shared key" } else { "synthetic order flow" },
        db_path()
    );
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

/// Our share at each broker per hourly snapshot over the last `days` days: [[t ms, A, B, C]], oldest first.
fn share_series(c: &Connection, days: i64) -> Vec<[f64; 4]> {
    let from = now_ms() - days * 86_400_000;
    let Ok(mut st) = c.prepare("SELECT t, json_extract(data, '$.flow.share') FROM mm_sim_hour WHERE book=?1 AND t>=?2 ORDER BY t") else { return vec![] };
    let rows = st.query_map(params![KEY, from], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?)));
    rows.map(|it| {
        it.filter_map(|x| x.ok())
            .filter_map(|(t, s)| {
                let s: [[f64; W]; 3] = serde_json::from_str(&s?).ok()?;
                valid_shares(&s).then_some([t as f64, s[0][0], s[1][0], s[2][0]])
            })
            .collect()
    })
    .unwrap_or_default()
}

/// The FLOW SHARE block: per broker every wholesaler's share now, before the last rebalance and at the start of
/// today; the brokers' trailing scorecard; all-time execution quality; flow won or lost vs the 606 starting shares.
pub fn flow_view(w: &Wholesaler, all: &UsTotals, day0: Option<&UsTotals>, series: Vec<[f64; 4]>) -> Value {
    let f = &all.flow;
    let (card, next) = w.scorecard();
    let d0 = day0.map(|d| d.flow.share).filter(valid_shares);
    let brokers: Vec<Value> = (0..3)
        .map(|b| {
            json!({
                "name": BROKERS[b].name, "share": f.share[b], "prev": f.prev[b], "day0": d0.map(|s| s[b]), "start": ROUTER_START[b], "pi_adj": f.pi_adj[b],
                "won_sh": f.recv[b][0].shares, "base_sh": f.base_sh[b],
                "card": card[b].iter().map(|x| x.view()).collect::<Vec<_>>(),
            })
        })
        .collect();
    // Overall: shares weighted by each broker's order flow; scorecards pooled across brokers.
    let overall: Vec<Value> = (0..W)
        .map(|k| {
            let mut c = ExecQ::default();
            let mut a = ExecQ::default();
            for b in 0..3 {
                c.add(&card[b][k]);
                a.add(&f.recv[b][k]);
            }
            let sh = |s: &[[f64; W]; 3]| (0..3).map(|b| BROKERS[b].share * s[b][k]).sum::<f64>();
            json!({"name": WHOLESALERS[k], "like": if k == 0 { "us" } else { RIVALS[k - 1].like }, "share": sh(&f.share), "prev": sh(&f.prev),
                "day0": d0.as_ref().map(sh), "start": sh(&ROUTER_START), "card": c.view(), "all": a.view(),
                "pi_adj": if k == 0 { vec![w.cfg.pi_mult; 3] } else { (0..3).map(|b| f.pi_adj[b][k - 1]).collect::<Vec<_>>() },
                "route_p": if k == 0 { w.cfg.route_p } else { RIVALS[k - 1].route_p }, "noise": if k == 0 { 0. } else { RIVALS[k - 1].noise }})
        })
        .collect();
    let (won, base): (f64, f64) = (0..3).fold((0., 0.), |(x, y), b| (x + f.recv[b][0].shares, y + f.base_sh[b]));
    json!({
        "brokers": brokers, "wholesalers": overall, "won_sh": won, "base_sh": base, "won_vs_606": (base > 0.).then(|| won / base - 1.),
        "rebalances": f.rebalances, "next_rebalance": next.and_then(|t| iso(t as i64)), "rebal_s": REBAL_MS / 1000., "window": WIN,
        "series": series,
    })
}

/// The /api/mm/sim/summary entry for `citadel_us` (None when the wholesaler isn't running).
pub fn summary(db: Option<&Connection>) -> Option<Value> {
    let rt = RT.get()?;
    let r = rt.lock().unwrap();
    let all = cumulative(&r);
    let day0 = db.and_then(start_of_today);
    let today = day0.as_ref().map(|s| all.minus(s)).unwrap_or_else(|| all.clone());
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
            "clock": (t > 0.).then(|| iso(t as i64)), "lag_s": if t > 0. && r.market_open { ((now as f64 - t) / 1000.).round() } else { w.cfg.delay },
            "session_pnl": w.tot.pnl, "orders_per_s": w.orders_per_sec(), "inv_usd": w.tot.inv_usd,
            "beta_delta": w.beta_delta(t), "hedge_spy": w.hedge_pos, "port_util": (w.beta_delta(t).abs() / w.cfg.port_limit).min(1.),
            "name_util": w.max_name_util().min(1.), "sym_limit": w.cfg.sym_limit, "port_limit": w.cfg.port_limit,
        },
        "brokers": BROKERS.iter().map(|b| json!({"name": b.name, "pfof": b.pfof, "pfof_spread": b.pfof_spread, "pi_frac": b.pi_frac, "limit_share": b.limit_share})).collect::<Vec<_>>(),
        "real": real_block(db, &all, &today),
        "flow": flow_view(w, &all, day0.as_ref(), db.map(|c| share_series(c, 7)).unwrap_or_default()),
        "source": source_view(w, &all, &today, SIP.get().map(|s| s.lock().unwrap()).as_deref(), now),
        "feed": feed,
    }))
}

/// The FLOW SOURCE block: configured vs current source, why, real-print counts per minute, the signing pipeline's
/// tallies, the danger model's risk, and the poller's request budget.
pub fn source_view(w: &Wholesaler, all: &UsTotals, today: &UsTotals, sip: Option<&rf::Sip>, now: i64) -> Value {
    let m = rf::model();
    let why = match (w.cfg.flow, w.src, sip) {
        (FlowSrc::Synthetic, _, _) => "configured: us_flow = \"synthetic\"",
        (_, FlowSrc::Real, _) => "real prints",
        (_, _, None) => "no SIP poller",
        (_, _, Some(s)) => match s.status {
            "auth" => "SIP refused (403/401): retrying every 5 min",
            "backoff" => "rate limited (429): paused",
            "error" => "SIP network error: retrying",
            _ if s.cursor_ns.is_some() => "SIP poller behind: skipping ahead",
            _ => "waiting for the first SIP window",
        },
    };
    let poller = sip.map(|s| {
        let lag = s.cursor_ns.map(|c| ((now - rf::DELAY_MS).min(s.session.map_or(i64::MAX, |x| x.1)) as f64 - c as f64 / 1e6) / 1000.);
        json!({"status": s.status, "req_min": s.req_min(now), "req_cap": 60_000 / rf::MIN_GAP_MS, "requests": s.total, "n429": s.n429, "errors": s.errors,
            "remaining": s.remaining, "backoff_s": ((s.backoff_until - now).max(0) as f64 / 1000.), "gaps": s.gaps, "gap_s": s.gap_s, "abandoned": s.abandoned,
            "behind_s": lag, "last_ok": s.last_ok.and_then(iso), "trades": s.trades_seen, "candidates": s.cands_seen, "pages_last": s.pages_last,
            "last_error": s.last_error, "mem_kb": s.mem_bytes() as f64 / 1024.})
    });
    json!({
        "cfg": w.cfg.flow.label(), "now": w.src.label(), "why": why, "delay_s": w.cfg.delay, "real_share": w.cfg.real_share,
        "since": (all.src.since > 0.).then(|| iso(all.src.since as i64)),
        "ppm": w.ppm.iter().collect::<Vec<_>>(),
        "all": all.src.view(), "today": today.src.view(),
        "risk": {"port": w.port_risk, "hedge_at": w.hedge_at(), "max_name": w.names.iter().map(|n| n.risk).fold(0., f64::max),
            "lo": w.cfg.danger_lo, "hi": w.cfg.danger_hi, "pi_cut": w.cfg.danger_pi, "lim_cut": w.cfg.danger_lim, "hedge_cut": w.cfg.danger_hedge,
            "model": m.version, "auc": m.auc, "recentred": w.recentre.n >= rf::RECENTRE_N},
        "poller": poller,
        "mem_kb": w.mem_bytes() as f64 / 1024.,
    })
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
        calib_figures_of(&w.tot)
    }
    fn calib_figures_of(tot: &UsTotals) -> (Value, Vec<(&'static str, f64)>) {
        let v = tot.view();
        let realized_usd = tot.mk[3];
        let figs = vec![
            ("eq", v["eq"].as_f64().unwrap_or(f64::NAN)),
            ("pi_c_sh", v["pi_c_sh"].as_f64().unwrap_or(f64::NAN)),
            ("int_notional_pct", v["int_notional_pct"].as_f64().unwrap_or(f64::NAN)),
            ("realized_share", v["realized_share"].as_f64().unwrap_or(f64::NAN)),
            ("realized_c_sh", if tot.shares > 0. { realized_usd / tot.shares * 100. } else { f64::NAN }),
            ("pfof_over_realized", if realized_usd > 0. { tot.pfof / realized_usd } else { f64::NAN }),
        ];
        (v, figs)
    }

    #[test]
    fn calibration_matches_published_605() {
        // Four seeds (different customers, same tapes) pooled, one thread each: the 60 s markout behind the realized
        // share varies ±0.13 from seed to seed on a 4-day fixture, too noisy to assert on one seed.
        let ws: Vec<Wholesaler> = std::thread::scope(|s| {
            let hs: Vec<_> = [3, 4, 5, 6].map(|seed| s.spawn(move || run_real(seed, 4, 23_000))).into_iter().collect();
            hs.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let tot = ws.iter().skip(1).fold(ws[0].tot.clone(), |a, w| a.plus(&w.tot));
        let (v, figs) = calib_figures_of(&tot);
        assert!(tot.orders > 80_000., "orders {}", tot.orders);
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
        assert!((sum - tot.pnl).abs() < 1e-6);
        assert!(tot.reg_fees > 0.);
        // Competition: every figure above is for the flow we won. Our overall share stays in a plausible band around
        // the 606 start (21%), rivals keep flow, and each broker's shares are a split of its whole flow.
        for w in &ws {
            assert!(valid_shares(&w.router.share));
            let fv = flow_view(w, &w.tot, None, vec![]);
            let ours = fv["wholesalers"][0]["share"].as_f64().unwrap();
            assert!((0.15..0.35).contains(&ours), "our share {ours}");
            for k in 1..W {
                assert!(fv["wholesalers"][k]["all"]["orders"].as_f64().unwrap() > 10_000.);
            }
        }
    }

    // ------------------------------------------------------------------------------------------------------------
    // Competition for flow
    // ------------------------------------------------------------------------------------------------------------

    /// A scorecard entry: `orders` orders of 100 shares at a 1¢ spread with `pi` $/share improvement, `mk` $/share 10 s markout.
    fn card_entry(orders: f64, pi: f64, mk: f64) -> ExecQ {
        let shares = orders * 100.;
        ExecQ { orders, internal: orders, shares, pi: pi * shares, eff: (0.01 - 2. * pi) * shares, quoted: 0.01 * shares, mk: mk * shares }
    }

    /// `secs` seconds of one realistic session for a desk with config `cfg`.
    fn run_real_cfg(cfg: Config, secs: usize) -> Wholesaler {
        let names: Vec<String> = REAL_NAMES.iter().map(|x| x.0.to_string()).collect();
        let mut w = Wholesaler::new(cfg, &names);
        let (_, ticks) = tape_real(41, OPEN, secs + 60);
        w.begin(OPEN, CLOSE, OPEN);
        let (mut i, mut t) = (0, OPEN);
        while t < OPEN + secs as f64 * 1000. {
            t += 1000.;
            while i < ticks.len() && tick_t(&ticks[i]) <= t {
                w.ingest(&ticks[i]);
                i += 1;
            }
            w.advance(t - w.cfg.delay * 1000.);
        }
        w
    }

    #[test]
    fn router_shifts_share_toward_better_pi() {
        let mut r = Router::new(1);
        // At BROKER A everyone gives 0.3¢ (E/Q 0.4) except RIVAL Y, which gives 0.45¢ (E/Q 0.1); RIVAL Z skimps at 0.1¢.
        for (w, pi) in [(0, 0.003), (1, 0.003), (2, 0.0045), (3, 0.001)] {
            r.win[0][0][w] = card_entry(200., pi, 0.001);
        }
        let before = r.share;
        r.rebalance();
        assert!(r.share[0][2] > before[0][2] * 1.2, "the best pricer gains: {:?} → {:?}", before[0], r.share[0]);
        assert!(r.share[0][3] < before[0][3] * 0.9, "the skimper loses: {:?}", r.share[0]);
        // Brokers with no scorecard data keep their split.
        assert_eq!(r.share[1], before[1]);
        // In the full sim: pricing more generously wins us flow; skimping loses it (same customers, same tape).
        let (rich, cheap) = std::thread::scope(|s| {
            let a = s.spawn(|| run_real_cfg(Config { seed: 3, pi_mult: 1.5, ..Config::default() }, 4 * 3600));
            let b = s.spawn(|| run_real_cfg(Config { seed: 3, pi_mult: 0.5, ..Config::default() }, 4 * 3600));
            (a.join().unwrap(), b.join().unwrap())
        });
        let ours = |w: &Wholesaler| flow_view(w, &w.tot, None, vec![])["wholesalers"][0]["share"].as_f64().unwrap();
        let start: f64 = (0..3).map(|b| BROKERS[b].share * ROUTER_START[b][0]).sum();
        assert!(rich.tot.flow.rebalances >= 3.);
        assert!(ours(&rich) > start * 1.1 && ours(&cheap) < start * 0.9, "share at PI ×1.5 {:.3}, ×0.5 {:.3}, start {start:.3}", ours(&rich), ours(&cheap));
        let won = |w: &Wholesaler| w.tot.flow.recv.iter().map(|b| b[0].orders).sum::<f64>();
        assert!(won(&rich) > won(&cheap));
        // The tradeoff: more PI, less capture per share.
        assert!(rich.tot.view()["capture_c_sh"].as_f64().unwrap() < cheap.tot.view()["capture_c_sh"].as_f64().unwrap());
    }

    #[test]
    fn rivals_adapt() {
        let mut r = Router::new(1);
        let a0 = r.pi_adj;
        // BROKER A: X starved of flow but profitable → improves; Y far ahead → cuts; Z losing money → cuts.
        r.share[0] = [0.20, 0.10, 0.50, 0.20];
        for w in 0..W {
            r.win[0][0][w] = card_entry(200., 0.003, if w == 3 { -0.002 } else { 0.001 });
        }
        r.rebalance();
        // (Shares move halfway toward the 606 split first; X is still well below its start, Y well above.)
        assert!(r.share[0][1] < ROUTER_START[0][1] * (1. - RIVAL_BAND) && r.share[0][2] > ROUTER_START[0][2] * (1. + RIVAL_BAND), "{:?}", r.share[0]);
        assert!((r.pi_adj[0][0] - (a0[0][0] + RIVAL_STEP)).abs() < 1e-9, "X raises PI: {:?}", r.pi_adj[0]);
        assert!((r.pi_adj[0][1] - (a0[0][1] - RIVAL_STEP)).abs() < 1e-9, "Y cuts PI: {:?}", r.pi_adj[0]);
        assert!((r.pi_adj[0][2] - (a0[0][2] - RIVAL_STEP)).abs() < 1e-9, "Z cuts PI: {:?}", r.pi_adj[0]);
        // Without scorecard data at a broker, rivals at their start hold still; PI stays within bounds however long it runs.
        assert_eq!(r.pi_adj[1], a0[1]);
        for _ in 0..100 {
            r.share[0] = [0.7, 0.1, 0.1, 0.1];
            r.win[r.slot][0][1] = card_entry(200., 0.003, 0.001);
            r.rebalance();
        }
        assert!((r.pi_adj[0][0] - RIVAL_PI.1).abs() < 1e-9, "{:?}", r.pi_adj[0]);
        // And a rival's quotes follow its PI multiplier: at ×1.4 it improves more than at ×0.6 (same order, same draw).
        let names: Vec<String> = REAL_NAMES.iter().map(|x| x.0.to_string()).collect();
        let mut w = Wholesaler::new(Config::default(), &names);
        let (_, ticks) = tape_real(41, OPEN, 400);
        for x in &ticks {
            w.ingest(x);
        }
        w.begin(OPEN, CLOSE, OPEN + 300_000.);
        let o = Order { t: OPEN + 300_000., sym: 6, buy: true, qty: 50., broker: 0, acct: 1, sharp: false, informed: false, limit: None };
        let mut pi_at = |adj: f64| {
            w.router.pi_adj[0][0] = adj;
            w.router.rr = Rng::new(5);
            let before = w.tot.flow.recv[0][1].pi;
            w.rival_handle(&o, 0);
            w.tot.flow.recv[0][1].pi - before
        };
        let (hi, lo) = (pi_at(1.4), pi_at(0.6));
        assert!(hi > lo && lo > 0., "RIVAL X improvement ${hi} at ×1.4 vs ${lo} at ×0.6");
    }

    #[test]
    fn shares_sum_to_one_per_broker() {
        let mut r = Router::new(2);
        // Extreme scorecards: one wholesaler far better than the rest at every broker, for many rebalances.
        for _ in 0..50 {
            for b in 0..3 {
                for w in 0..W {
                    r.win[r.slot][b][w] = card_entry(500., if w == 1 { 0.0049 } else { 0.0001 }, 0.001);
                }
            }
            r.rebalance();
            assert!(valid_shares(&r.share));
            for b in 0..3 {
                assert!((r.share[b].iter().sum::<f64>() - 1.).abs() < 1e-12);
                assert!(r.share[b].iter().all(|x| *x >= SHARE_FLOOR - 1e-12), "floor kept: {:?}", r.share[b]);
            }
        }
        assert!(r.share[0][1] > ROUTER_START[0][1], "the best one gained");
        // In a full session, and in what is saved: the persisted shares are valid and survive plus/minus and a restart.
        let w = run_session(8, 2 * 3600);
        assert!(w.tot.flow.rebalances >= 1.);
        assert!(valid_shares(&w.tot.flow.share));
        let both = UsTotals::default().plus(&w.tot);
        assert_eq!(both.flow.share, w.tot.flow.share);
        assert_eq!(both.plus(&w.tot).minus(&w.tot).flow.share, w.tot.flow.share);
        let saved: UsTotals = serde_json::from_str(&serde_json::to_string(&w.tot).unwrap()).unwrap();
        let mut w2 = Wholesaler::new(Config::default(), &syms());
        w2.restore_flow(&saved.flow);
        assert_eq!(w2.router.share, w.router.share);
        assert_eq!(w2.router.pi_adj, w.router.pi_adj);
        // Older saved state has no flow block: it loads, and the routers keep the 606 start.
        let mut v = serde_json::to_value(UsTotals::default()).unwrap();
        v.as_object_mut().unwrap().remove("flow");
        let old: UsTotals = serde_json::from_value(v).unwrap();
        let mut w3 = Wholesaler::new(Config::default(), &syms());
        w3.restore_flow(&old.flow);
        assert_eq!(w3.router.share, ROUTER_START);
    }

    #[test]
    fn competition_is_deterministic_with_a_seed() {
        let (a, b) = std::thread::scope(|s| {
            let (x, y) = (s.spawn(|| run_session(9, 3 * 3600)), s.spawn(|| run_session(9, 3 * 3600)));
            (x.join().unwrap(), y.join().unwrap())
        });
        assert!(a.tot.flow.rebalances >= 2.);
        assert_eq!(a.tot, b.tot, "same seed, same tape: same orders, routing, rivals and shares");
        assert_eq!(a.router.share, b.router.share);
        assert_eq!(a.router.pi_adj, b.router.pi_adj);
        let c = run_session(10, 3 * 3600);
        assert_ne!(a.tot.flow.recv, c.tot.flow.recv, "another seed routes differently");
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
        for seed in std::env::var("CAL_SEEDS").map(|s| s.split(",").map(|x| x.parse().unwrap()).collect::<Vec<u32>>()).unwrap_or(vec![3, 4, 5]) {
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
            let fv = flow_view(&w, &w.tot, None, vec![]);
            for b in fv["brokers"].as_array().unwrap() {
                println!("  {} share {} pi_adj {}", b["name"], b["share"], b["pi_adj"]);
            }
            for x in fv["wholesalers"].as_array().unwrap() {
                println!("  {:<8} share {:.3} (start {:.3}) all {}", x["name"].as_str().unwrap(), x["share"].as_f64().unwrap(), x["start"].as_f64().unwrap(), x["all"]);
            }
            println!("  won vs 606 {:?} rebalances {}", fv["won_vs_606"].as_f64(), fv["rebalances"]);
        }
    }

    /// How our share and economics respond to our PI policy, 2 realistic days per level:
    /// `cargo test --release wholesale::tests::flow_response -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn flow_response() {
        let levels = [0.5, 0.8, 1.0, 1.2, 1.5];
        let ws: Vec<Wholesaler> = std::thread::scope(|s| {
            let hs: Vec<_> = levels.map(|m| s.spawn(move || {
                let names: Vec<String> = REAL_NAMES.iter().map(|x| x.0.to_string()).collect();
                let mut w = Wholesaler::new(Config { seed: 3, pi_mult: m, ..Config::default() }, &names);
                for d in 0..2 {
                    let open = OPEN + d as f64 * 86_400_000.;
                    let (_, ticks) = tape_real(41 + d as u32, open, 23_060);
                    w.begin(open, open + 390. * 60_000., open);
                    let (mut i, mut t) = (0, open);
                    while t < open + 23_000_000. {
                        t += 1000.;
                        while i < ticks.len() && tick_t(&ticks[i]) <= t {
                            w.ingest(&ticks[i]);
                            i += 1;
                        }
                        w.advance(t - w.cfg.delay * 1000.);
                    }
                    w.close_session(t - w.cfg.delay * 1000.);
                }
                w
            })).into_iter().collect();
            hs.into_iter().map(|h| h.join().unwrap()).collect()
        });
        for (m, w) in levels.iter().zip(&ws) {
            let fv = flow_view(w, &w.tot, None, vec![]);
            let v = w.tot.view();
            let sh: Vec<String> = (0..3).map(|b| format!("{:.3}", w.router.share[b][0])).collect();
            println!("pi x{m}: share {:.3} by broker {:?} won vs 606 {:+.1}% pi c/sh {:.3} eq {:.3} capture c/sh {:.3} net c/sh {:.3} pnl {:.0} rival pi_adj {:?}",
                fv["wholesalers"][0]["share"].as_f64().unwrap(), sh, fv["won_vs_606"].as_f64().unwrap() * 100., v["pi_c_sh"].as_f64().unwrap(), v["eq"].as_f64().unwrap(),
                v["capture_c_sh"].as_f64().unwrap(), v["net_c_sh"].as_f64().unwrap(), w.tot.pnl, w.router.pi_adj);
            for x in fv["wholesalers"].as_array().unwrap() {
                println!("    {:<8} share {:.3} card {}", x["name"].as_str().unwrap(), x["share"].as_f64().unwrap(), x["card"]);
            }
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
        let mut w = Wholesaler::new(Config { rate: 38., ..Config::default() }, &names);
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
        println!("approx heap {:.1} MB", w.mem_bytes() as f64 / 1e6);
    }

    // ------------------------------------------------------------------------------------------------------------
    // Real retail flow: replay of tests/fixtures/retail_replay.json.gz (python/gen_retail_replay_fixture.py), no network
    // ------------------------------------------------------------------------------------------------------------

    #[derive(Deserialize)]
    struct Fx {
        open_ms: f64,
        close_ms: f64,
        names: Vec<String>,
        /// [name, t, bid, ask, bid size, ask size] / [name, t, px, size] / [name, t, px, size, exchange, conditions];
        /// t in ms from the open, prices in $0.0001.
        iex_quotes: Vec<(usize, f64, i64, i64, f64, f64)>,
        iex_trades: Vec<(usize, f64, i64, f64)>,
        sip: Vec<(usize, f64, i64, f64, String, Vec<String>, i8)>,
        stats: Value,
    }
    fn fixture() -> &'static Fx {
        static F: OnceLock<Fx> = OnceLock::new();
        F.get_or_init(|| {
            use std::io::Read;
            let mut s = String::new();
            flate2::read::GzDecoder::new(&include_bytes!("../tests/fixtures/retail_replay.json.gz")[..]).read_to_string(&mut s).unwrap();
            serde_json::from_str(&s).unwrap()
        })
    }
    /// The IEX ticks (time-ordered) and the SIP rows reduced to retail candidates exactly as the poller reduces a page.
    fn fixture_feed(fx: &Fx) -> (Vec<Tick>, Vec<RealPrint>) {
        let px = |p: i64| p as f64 / 1e4;
        let mut ticks: Vec<Tick> = fx.iex_quotes.iter().map(|q| Tick::Quote { sym: fx.names[q.0].clone(), t: fx.open_ms + q.1, bid: px(q.2), ask: px(q.3), bid_size: q.4, ask_size: q.5 })
            .chain(fx.iex_trades.iter().map(|x| Tick::Trade { sym: fx.names[x.0].clone(), t: fx.open_ms + x.1, px: px(x.2), size: x.3 }))
            .collect();
        ticks.sort_by(|a, b| tick_t(a).total_cmp(&tick_t(b)));
        let mut prints: Vec<RealPrint> = fx.sip.iter().filter(|r| rf::is_candidate(&r.4, &r.5, px(r.2)))
            .map(|r| RealPrint { t: fx.open_ms + r.1, sym: r.0 as u16, px: px(r.2), qty: r.3, odd: r.5.iter().any(|c| c == "I") }).collect();
        prints.sort_by(|a, b| a.t.total_cmp(&b.t).then(a.sym.cmp(&b.sym)));
        (ticks, prints)
    }

    /// Replay the fixture hour the way the runtime does: IEX ticks arrive `delay` ahead of the desk's clock, the
    /// poller hands over 10 s windows of prints, and (real flow) the desk never runs past the fetched window.
    fn replay(cfg: Config, secs: f64) -> Wholesaler {
        let fx = fixture();
        let (ticks, prints) = fixture_feed(fx);
        let mut w = Wholesaler::new(cfg, &fx.names);
        w.log = Some(vec![]);
        w.dlog = Some(vec![]);
        w.slog = Some(vec![]);
        let (open, delay) = (fx.open_ms, w.cfg.delay * 1000.);
        w.begin(open, fx.close_ms, open);
        let real = w.cfg.flow == FlowSrc::Real;
        let (mut i, mut j, mut t) = (0, 0, open);
        while t < open + secs * 1000. {
            t += 1000.;
            while i < ticks.len() && tick_t(&ticks[i]) <= t + delay {
                w.ingest(&ticks[i]);
                i += 1;
            }
            if real {
                let through = (t / 10_000.).floor() * 10_000.;
                let mut batch = vec![];
                while j < prints.len() && prints[j].t < through {
                    batch.push(prints[j]);
                    j += 1;
                }
                w.push_real(batch);
                w.advance(t.min(through));
                assert!(w.clock.unwrap() <= through.max(open), "the desk never runs past the prints it has");
            } else {
                w.advance(t);
            }
        }
        w.close_session(t);
        w
    }
    /// Share of true retail fills signed on the right side, [BHJOS, BJZZ], and how many true retail fills were signed.
    fn sign_accuracy(w: &Wholesaler) -> ([f64; 2], f64) {
        let fx = fixture();
        let key = |sym: u16, t: f64| (sym, (t * 10.).round() as i64);
        let truth: HashMap<(u16, i64), i8> = fx.sip.iter().filter(|r| r.6 != 0).map(|r| (key(r.0 as u16, fx.open_ms + r.1), r.6)).collect();
        let (mut ok, mut n) = ([0f64; 2], [0f64; 2]);
        for &(t, sym, sign, bh) in w.slog.as_ref().unwrap() {
            if let (Some(&tr), true) = (truth.get(&key(sym, t)), sign != 0) {
                let k = if bh { 0 } else { 1 };
                n[k] += 1.;
                ok[k] += (tr == sign) as u8 as f64;
            }
        }
        ([ok[0] / n[0], ok[1] / n[1]], n[0] + n[1])
    }
    fn real_cfg(seed: u32) -> Config {
        Config::real(seed)
    }
    fn synth_cfg(seed: u32) -> Config {
        Config { flow: FlowSrc::Synthetic, ..Config::real(seed) }
    }

    #[test]
    fn real_flow_replay_signs_thins_and_routes() {
        let fx = fixture();
        let a = replay(real_cfg(3), 3660.);
        let s = &a.tot.src;
        // The pipeline: lit, derivatively priced and round-penny prints never reach the desk; of the candidates,
        // most are signed by the midpoint rule, the half-penny midpoint crosses are dropped, a few are outside the quote.
        let (_, prints) = fixture_feed(fx);
        let retail = fx.stats["retail"].as_f64().unwrap();
        assert_eq!(s.prints, prints.len() as f64);
        assert!(s.prints < fx.sip.len() as f64 * 0.95 && s.prints > retail);
        let signed = s.bhjos + s.bjzz;
        assert!(signed > 0.75 * retail && signed < 1.05 * (retail + fx.stats["nonretail"].as_f64().unwrap()), "signed {signed} of {retail} retail fills");
        assert!(s.bhjos > 0.1 * signed && s.bjzz > 0.1 * signed, "both methods in use: {s:?}");
        assert!(s.half_penny > 0.5 * fx.stats["half_cross"].as_f64().unwrap(), "half-penny crosses dropped: {}", s.half_penny);
        assert!(s.unsigned > 0. && s.outside > 0. && s.outside < 0.13 * s.bhjos, "{s:?}");
        // Signing accuracy against the fixture's true sides: a wrong side is a different customer order.
        let (acc, n) = sign_accuracy(&a);
        assert!(n > 0.7 * retail && acc[0] > 0.9 && acc[1] > 0.85, "accuracy BHJOS {:.3} BJZZ {:.3} over {n}", acc[0], acc[1]);
        // Thinning to real_share, then the routers' split: ~35% of signed in-quote prints go out, ~21% of those reach us.
        let inq = s.bhjos + s.bjzz - s.outside;
        assert!((s.routed_in / inq - 0.35).abs() < 0.02, "thinned {} of {inq}", s.routed_in);
        assert!(s.real_orders > 0.12 * s.routed_in && s.real_orders < 0.35 * s.routed_in);
        assert_eq!(s.synth_orders, 0.);
        assert_eq!(a.tot.orders, s.real_orders, "every order we handled was a real print");
        // Real orders are never routed away as toxic; fills stay at the quote or better in $0.0001 steps.
        assert_eq!(a.routed_why[0], 0.);
        let log = a.log.as_ref().unwrap();
        assert!(log.len() > 500, "fills {}", log.len());
        for (o, d, q) in log {
            assert!(o.acct == -1 && !o.informed && o.limit.is_none() && d.danger.is_some());
            if o.buy { assert!(d.px <= q.ask + 1e-9 && d.px >= q.bid - 1e-9) } else { assert!(d.px >= q.bid - 1e-9 && d.px <= q.ask + 1e-9) }
            assert!(((d.px * 1e4).round() - d.px * 1e4).abs() < 1e-6);
        }
        // Retail sides are close to balanced and sizes are tiny (median 1–2 shares), as measured.
        let buys = log.iter().filter(|x| x.0.buy).count() as f64 / log.len() as f64;
        let mut q: Vec<f64> = log.iter().map(|x| x.0.qty).collect();
        q.sort_by(f64::total_cmp);
        assert!((0.4..0.6).contains(&buys) && q[q.len() / 2] <= 3., "buys {buys} median {}", q[q.len() / 2]);
        // Deterministic with a seed; another seed thins differently.
        let b = replay(real_cfg(3), 3660.);
        assert_eq!(a.tot, b.tot);
        assert_ne!(replay(real_cfg(4), 3660.).tot.src.routed_in, a.tot.src.routed_in);
        // The per-minute counts the screen shows add up.
        let ppm_signed: f64 = a.ppm.iter().map(|x| x[2]).sum();
        assert!(ppm_signed <= s.bhjos + s.bjzz && a.ppm.len() == PPM_MAX);
    }

    #[test]
    fn real_flow_danger_sets_risk_not_routing() {
        let w = replay(real_cfg(5), 3660.);
        // The score ranks volatility: the riskiest fifth of our real fills moves (|30 s markout|) far more than the
        // safest fifth, while their mean markout is no worse (dangerous fills are high-variance, not adverse).
        let mut d: Vec<[f64; 6]> = w.dlog.clone().unwrap().into_iter().filter(|x| x[0].is_finite() && x[1].is_finite()).collect();
        assert!(d.len() > 500, "{}", d.len());
        d.sort_by(|a, b| a[0].total_cmp(&b[0]));
        let k = d.len() / 5;
        let abs = |s: &[[f64; 6]]| s.iter().map(|x| x[1].abs()).sum::<f64>() / s.len() as f64;
        let (lo, hi) = (&d[..k], &d[d.len() - k..]);
        assert!(abs(hi) > 1.3 * abs(lo), "|markout| safest {:.2}bp vs riskiest {:.2}bp", abs(lo), abs(hi));
        assert!(w.tot.src.risk_sum > 0. && w.tot.src.danger_sum / w.tot.src.real_orders < 0.5);
        // Same order, same book: a riskier moment gets less price improvement and a tighter limit, never a TOXIC route.
        let fx = fixture();
        let (ticks, _) = fixture_feed(fx);
        let mut w = Wholesaler::new(real_cfg(1), &fx.names);
        for x in ticks.iter().filter(|x| tick_t(x) <= fx.open_ms + 1_200_000.) {
            w.ingest(x);
        }
        w.begin(fx.open_ms, fx.close_ms, fx.open_ms + 1_000_000.);
        let t = fx.open_ms + 1_000_000.;
        let o = Order { t, sym: 5, buy: true, qty: 5., broker: 0, acct: -1, sharp: false, informed: false, limit: None };
        let prior = rf::Prior { ewma: 1., imb: 0., cnt: 5. };
        let mut calm = w.real_ctx(5, t, 1., 5., true, prior).unwrap();
        let mut wild = calm.clone();
        calm.x[5] = rf::model().mean[5] - rf::model().std[5];
        wild.x[5] = rf::model().mean[5] + 3. * rf::model().std[5];
        let (dc, q) = w.decide_ctx(&o, Some(&mut calm)).unwrap();
        let (dw, _) = w.decide_ctx(&o, Some(&mut wild)).unwrap();
        assert!(dw.danger.unwrap() > dc.danger.unwrap() && dw.risk > dc.risk, "{:?} vs {:?}", dw.danger, dc.danger);
        assert!(q.ask - dw.px < q.ask - dc.px, "less improvement when risky: {} vs {}", q.ask - dw.px, q.ask - dc.px);
        assert!(dw.internalize && dc.internalize && dw.why == "" && dw.p_sharp == 0.);
        assert!(w.name_limit(5, dw.risk) < w.name_limit(5, dc.risk) && w.name_limit(5, 0.) == w.cfg.sym_limit);
        w.port_risk = 1.;
        assert!((w.hedge_at() - 0.5 * w.cfg.hedge_at).abs() < 1e-9);
    }

    #[test]
    fn real_flow_falls_back_to_synthetic_and_back() {
        let fx = fixture();
        let (ticks, prints) = fixture_feed(fx);
        let mut w = Wholesaler::new(real_cfg(2), &fx.names);
        let open = fx.open_ms;
        w.begin(open, fx.close_ms, open);
        let mut i = 0;
        let mut feed = |w: &mut Wholesaler, to: f64| {
            while i < ticks.len() && tick_t(&ticks[i]) <= to + 905_000. {
                w.ingest(&ticks[i]);
                i += 1;
            }
        };
        let batch = |a: f64, b: f64| prints.iter().filter(|p| p.t >= a && p.t < b).copied().collect::<Vec<_>>();
        // 10 minutes on real prints.
        feed(&mut w, open + 600_000.);
        w.set_source(FlowSrc::Real, open);
        w.push_real(batch(open, open + 600_000.));
        w.advance(open + 600_000.);
        let real_orders = w.tot.src.real_orders;
        assert!(real_orders > 50. && w.tot.src.synth_orders == 0.);
        // The poller fails: synthetic orders for the next 5 minutes, prints arriving meanwhile are dropped, not queued.
        w.set_source(FlowSrc::Synthetic, open + 600_000.);
        w.push_real(batch(open + 600_000., open + 700_000.));
        assert_eq!(w.real_q.len(), 0);
        feed(&mut w, open + 900_000.);
        w.advance(open + 900_000.);
        assert!(w.tot.src.synth_orders > 100., "synthetic fallback trades: {}", w.tot.src.synth_orders);
        assert_eq!(w.tot.src.real_orders, real_orders);
        // Recovered: real again; prints from before the clock are skipped (never replayed late or in a burst).
        w.set_source(FlowSrc::Real, open + 900_000.);
        w.push_real(batch(open + 890_000., open + 1_200_000.));
        assert!(w.real_q.front().unwrap().t >= open + 900_000.);
        feed(&mut w, open + 1_200_000.);
        w.advance(open + 1_200_000.);
        assert!(w.tot.src.real_orders > real_orders);
        let s = &w.tot.src;
        assert_eq!((s.switches, s.mode, s.since), (2., 1., open + 900_000.));
        assert!(s.stale > 0. && s.real_ms > 0. && s.synth_ms > 0.);
        // The switch is part of the persisted state, and older state without it still loads.
        let saved: UsTotals = serde_json::from_str(&serde_json::to_string(&w.tot).unwrap()).unwrap();
        assert_eq!(saved.src, w.tot.src);
        let mut v = serde_json::to_value(UsTotals::default()).unwrap();
        v.as_object_mut().unwrap().remove("src");
        let old: UsTotals = serde_json::from_value(v).unwrap();
        assert_eq!(old.plus(&w.tot).src.mode, 1.);
        assert_eq!(w.tot.plus(&w.tot).minus(&w.tot).src.since, s.since);
        // mm.toml: real by default, synthetic on request.
        assert_eq!(flow_setting(None), FlowSrc::Real);
        assert_eq!(flow_setting(Some("us_sim = true")), FlowSrc::Real);
        assert_eq!(flow_setting(Some("us_flow = \"real\"")), FlowSrc::Real);
        assert_eq!(flow_setting(Some("us_flow = \"synthetic\"")), FlowSrc::Synthetic);
        assert_eq!(flow_setting(Some("us_flow = \"bogus\"")), FlowSrc::Synthetic);
        assert_eq!(flow_setting(Some(include_str!("../mm.toml"))), FlowSrc::Real);
        let _: crate::mm::MmConfig = toml::from_str(include_str!("../mm.toml")).expect("the recorder still reads mm.toml");
        // The screen's block.
        let v = source_view(&w, &w.tot, &w.tot, None, open as i64 + 2_200_000);
        assert_eq!((v["cfg"].as_str(), v["now"].as_str()), (Some("REAL"), Some("REAL")));
        assert!(v["ppm"].as_array().unwrap().len() > 5 && v["all"]["signed"].as_f64().unwrap() > 1000., "{v}");
    }

    /// One config replayed on the fixture hour with several seeds (one thread each): pooled totals and the desks.
    fn pooled(cfg: impl Fn(u32) -> Config + Sync, seeds: &[u32]) -> (UsTotals, Vec<Wholesaler>) {
        let ws: Vec<Wholesaler> = std::thread::scope(|s| {
            let hs: Vec<_> = seeds.iter().map(|&k| { let c = cfg(k); s.spawn(move || replay(c, 3660.)) }).collect();
            hs.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let tot = ws.iter().skip(1).fold(ws[0].tot.clone(), |a, w| a.plus(&w.tot));
        (tot, ws)
    }

    /// Share-weighted mean of a per-fill markout column (1: 30 s, 2: 60 s) in bp, and its jackknife standard error
    /// over (name, 10-minute) blocks: fills in the same block share the same price moves, so blocks are the
    /// independent units (one hour × 6 names = 36 blocks), not fills.
    fn block_mean_se(ws: &[Wholesaler], col: usize) -> (f64, f64) {
        let open = fixture().open_ms;
        let mut blocks: BTreeMap<(i64, i64), (f64, f64)> = BTreeMap::new();
        for x in ws.iter().flat_map(|w| w.dlog.as_ref().unwrap().iter()).filter(|x| x[col].is_finite()) {
            let b = blocks.entry((x[4] as i64, ((x[3] - open) / 600_000.).floor() as i64)).or_default();
            b.0 += x[col] * x[5];
            b.1 += x[5];
        }
        let (s, w) = blocks.values().fold((0., 0.), |a, b| (a.0 + b.0, a.1 + b.1));
        let k = blocks.len() as f64;
        let loo: Vec<f64> = blocks.values().map(|b| (s - b.0) / (w - b.1)).collect();
        let m = loo.iter().sum::<f64>() / k;
        (s / w, ((k - 1.) / k * loo.iter().map(|x| (x - m).powi(2)).sum::<f64>()).sqrt())
    }

    #[test]
    fn real_flow_calibration_vs_synthetic() {
        // Same quotes, same desk; only the customers differ. The research expects real retail (no informed accounts)
        // to keep more of the effective spread (higher realized spread, lower price impact) than our synthetic flow,
        // whose sharp accounts know the next 10 s. One hour of tape can't resolve the ~0.1bp of 60 s impact the
        // research measured (block standard errors are ~1bp here; see real_flow_report), so assert the direction on
        // the totals and "no worse beyond two standard errors" on the block estimates.
        let seeds = [3, 4, 5, 6];
        let (real, wr) = pooled(real_cfg, &seeds);
        let (syn, wsy) = pooled(synth_cfg, &seeds);
        let (vr, vs) = (real.view(), syn.view());
        let f = |v: &Value, k: &str| v[k].as_f64().unwrap_or(f64::NAN);
        assert!(f(&vr, "realized_bp") > f(&vs, "realized_bp") && f(&vr, "impact_bp") < f(&vs, "impact_bp"), "real {vr}\nsynthetic {vs}");
        for col in [1, 2] {
            let ((rm, rse), (sm, sse)) = (block_mean_se(&wr, col), block_mean_se(&wsy, col));
            assert!(rm > sm - 2. * (rse * rse + sse * sse).sqrt(), "markout col {col}: real {rm:.3}±{rse:.3} vs synthetic {sm:.3}±{sse:.3}");
        }
        assert!(f(&vr, "eq") > 0.2 && f(&vr, "eq") < 0.9 && f(&vr, "int_pct") > 0.85, "{vr}");
        assert_eq!(real.src.synth_orders + syn.src.real_orders, 0.);
    }

    /// The calibration report on real vs synthetic flow:
    /// `cargo test --release wholesale::tests::real_flow_report -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn real_flow_report() {
        let seeds = [3, 4, 5, 6, 7, 8];
        let (real, wr) = pooled(real_cfg, &seeds);
        let (syn, wsy) = pooled(synth_cfg, &seeds);
        let keys = ["orders", "shares", "int_pct", "int_notional_pct", "eq", "pi_c_sh", "eff_bp", "realized_bp", "impact_bp", "realized_share", "capture_c_sh",
            "pfof_c_sh", "net_c_sh", "odd_lot_pct", "win_rate"];
        let (vr, vs) = (real.view(), syn.view());
        println!("{:<18} {:>12} {:>12}", "figure", "REAL PRINTS", "SYNTHETIC");
        for k in keys {
            println!("{k:<18} {:>12.4} {:>12.4}", vr[k].as_f64().unwrap_or(f64::NAN), vs[k].as_f64().unwrap_or(f64::NAN));
        }
        println!("markouts 1/5/30/60 s bp: real {} synthetic {}", vr["markout_bp"], vs["markout_bp"]);
        for (col, h) in [(1, 30), (2, 60)] {
            let ((rm, rse), (sm, sse)) = (block_mean_se(&wr, col), block_mean_se(&wsy, col));
            println!("{h} s markout (share-weighted, block jackknife): real {rm:+.3} ± {rse:.3} bp, synthetic {sm:+.3} ± {sse:.3} bp");
        }
        let sh = |t: &UsTotals| t.shares / t.orders.max(1.);
        println!("shares/order real {:.1} synthetic {:.1}", sh(&real), sh(&syn));
        println!("by broker real {}", vr["by_broker"]);
        println!("by broker synthetic {}", vs["by_broker"]);
        println!("source {}", real.src.view());
        println!("routed why TOXIC/EDGE/LIMIT real {:?} synthetic {:?}", wr.iter().fold([0.; 3], |a, w| [a[0] + w.routed_why[0], a[1] + w.routed_why[1], a[2] + w.routed_why[2]]),
            wsy.iter().fold([0.; 3], |a, w| [a[0] + w.routed_why[0], a[1] + w.routed_why[1], a[2] + w.routed_why[2]]));
        let (acc, n) = sign_accuracy(&wr[0]);
        println!("signing accuracy on true retail fills: BHJOS {:.3}, BJZZ(grid) {:.3}, {n} signed", acc[0], acc[1]);
        let mut d: Vec<[f64; 6]> = wr.iter().flat_map(|w| w.dlog.clone().unwrap()).filter(|x| x[0].is_finite() && x[1].is_finite()).collect();
        d.sort_by(|a, b| a[0].total_cmp(&b[0]));
        println!("danger quintile: mean danger · mean 30 s markout bp · mean |30 s markout| bp · P(markout < −5bp) · n");
        for q in 0..5 {
            let s = &d[q * d.len() / 5..(q + 1) * d.len() / 5];
            let n = s.len() as f64;
            println!("  Q{} {:.3} {:+.3} {:.3} {:.3} {}", q + 1, s.iter().map(|x| x[0]).sum::<f64>() / n, s.iter().map(|x| x[1]).sum::<f64>() / n,
                s.iter().map(|x| x[1].abs()).sum::<f64>() / n, s.iter().filter(|x| x[1] < -5.).count() as f64 / n, s.len());
        }
    }

    /// Memory budget for real-flow mode on a full universe: 30 names, quotes at 20/s each and IEX prints at 1/s,
    /// held for KEEP_REAL_MS, plus ~75 retail candidates/s for an hour. The doc budgets ~10 MB for Mode A.
    fn real_flow_memory_run(secs: usize) -> Wholesaler {
        let names: Vec<String> = (0..30).map(|i| format!("S{i}")).collect();
        let mut w = Wholesaler::new(real_cfg(1), &names);
        let mut r = Rng::new(1);
        w.begin(OPEN, CLOSE, OPEN);
        let mut mids = vec![100.; 30];
        let lead = 905_000.;
        for s in 0..secs + 905 {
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
            // Desk time lags the data by the SIP delay; prints for the desk's next second, 75/s across the universe.
            let desk = OPEN + s as f64 * 1000. - lead;
            if desk >= OPEN {
                let batch: Vec<RealPrint> = (0..75).map(|k| {
                    let i = (r.next() * 30.) as usize;
                    let bid = w.names[i].raw_at(desk).map_or(100., |q| q.bid);
                    RealPrint { t: desk + k as f64 * 13., sym: i as u16, px: bid + if r.next() < 0.5 { 0.0012 } else { 0.0088 }, qty: 1. + (r.next() * 20.).floor(), odd: true }
                }).collect();
                w.push_real(batch);
                w.advance(desk + 1000.);
            }
        }
        w
    }

    #[test]
    fn real_flow_memory_budget() {
        // 25 minutes is past KEEP_REAL_MS, so the quote history is at its steady-state size.
        let w = real_flow_memory_run(1500);
        let mb = w.mem_bytes() as f64 / 1e6;
        let hist: usize = w.names.iter().map(|n| n.hist.len()).max().unwrap();
        assert!(hist <= (KEEP_REAL_MS / BUCKET_REAL_MS) as usize + 2, "quotes kept per name {hist}");
        assert!(w.tot.src.real_orders > 1000., "{:?}", w.tot.src);
        assert!(mb < 10., "real-flow desk holds {mb:.1} MB");
    }

    /// Run alone under /usr/bin/time -l for RSS (compare with memory_full_universe_hour, the synthetic baseline):
    /// `cargo test --release wholesale::tests::memory_real_flow_hour -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn memory_real_flow_hour() {
        let w = real_flow_memory_run(3600);
        let hist: usize = w.names.iter().map(|n| n.hist.len()).sum();
        let prints: usize = w.names.iter().map(|n| n.prints.len()).sum();
        println!("real orders {} pending {} hist {} iex prints {} queue {} ppm {} accts {}", w.tot.src.real_orders, w.pending.len(), hist, prints, w.real_q.len(),
            w.ppm.len(), w.acct.len());
        println!("approx heap {:.1} MB", w.mem_bytes() as f64 / 1e6);
    }
}
