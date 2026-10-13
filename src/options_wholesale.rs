// Simulated retail OPTIONS wholesaler ("citadel_opt", MARKET MAKING → OPTIONS): the options side of a Citadel
// Securities-style business, live during market hours inside the day service. Simulated only: nothing here places
// orders; every Alpaca call is a market-data GET on data.alpaca.markets. Port of python/options_wholesale.py (the
// reference; spec and sources in docs/options-wholesaler.md). Keep the two in sync: tests/fixtures/options_golden.json
// (`python python/options_wholesale.py golden`) holds Python's numbers and `cargo test options` checks them.
//
// Each poll (every 30 s per underlying, SPY QQQ AAPL NVDA TSLA, nearest 2 expiries, ±10 strikes):
//   1. Market. Real indicative NBBO from /v1beta1/options/snapshots/{U}?feed=indicative (forward-filled when a quote
//      is missing); spot from the stock bot's IEX stream (read only). Forward per expiry from put-call parity at the
//      strike with the smallest |call − put| mid gap.
//   2. Theo. One smile per expiry, total variance w(k) = a + b k + c k² in k = ln(K/F), weighted least squares on OTM
//      mid IVs (weight vega / spread), c ≥ 0, ridge pull to the previous fit; Black-76 on the forward.
//   3. Mark. Positions are revalued step by step: theta, vega (sticky strike), Δ·dS, ½Γ·dS², residual; stock × dS.
//   4. Flow. Synthetic retail orders: Poisson(new tape volume since the last poll (dailyBar.v) × retail 62% × our
//      35% share × 31% marketable ÷ mean size 7.0) per contract; sizes and sides from [BPS] Table I.
//   5. Execution. Options can't be internalized: we stop each order in an exchange price-improvement auction (or
//      trade it on the lit book when the one-tick rule bites), pay PFOF, exchange/OCC/TAF/Section 31 fees.
//   6. Hedge. Net delta beyond 100 shares is hedged with the underlying at the IEX price ± half a cent.
//   7. Close. Contracts expiring today settle at intrinsic at the close; the rest carry overnight, marked at theo.
// Rate budget: the key is SHARED with the live stock bot (200 req/min in all). This module spaces its requests at
// least 4 s apart (≤ 15/min; ~10/min in steady state), backs off exponentially on 429, and never retries in a loop.
// Its failures are logged and skipped: it holds no lock the trading paths use and never touches day.rs/books.rs.
// History: data/mm_sim.sqlite tables mm_sim_state / mm_sim_pts / mm_sim_hour under book "citadel_opt" (no new tables).
use crate::mmsim::Rng;
use crate::stream::Feed;
use chrono::{TimeZone, Utc};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

pub const KEY: &str = "citadel_opt";
pub const NAME: &str = "CITADEL · OPTIONS";
pub const UNDERLYINGS: [&str; 5] = ["SPY", "QQQ", "AAPL", "NVDA", "TSLA"];
const DATA: &str = "https://data.alpaca.markets";
pub const YEAR: f64 = 365. * 86400.;
const POLL_MS: i64 = 30_000;
/// At least this long between this module's requests: ≤ 15 requests/min of the shared 200/min key.
const MIN_GAP_MS: i64 = 4_000;
const N_EXP: usize = 2;
const N_STRIKES: usize = 10;
const FILLS_MAX: usize = 60;

// ---------------------------------------------------------------------------------------------------------------
// Parameters: PARAMS in python/options_wholesale.py, with the same sources (all accessed 2026-10-13):
//  [BPS]  Bryzgalova, Pavlova & Sikorskaya, J. Finance 78(6) 2023, https://lbsresearch.london.edu/id/eprint/2827/
//  [RH]   Robinhood Securities Rule 606 Q2 2026, https://cdn.finra.org/606/2026/287900_606_NMS_2026_Q2_V1.pdf
//  [606]  Webull/Schwab/MSSB/Fidelity/tastytrade 606s Q2 2026 (URLs in the Python)
//  [AIM]  Cboe crossing orders https://www.cboe.com/markets/us/options/trading/crossing-orders/ ; SEC Rel. 34-105049
//  [PIXL] SEC Rel. 34-105854 https://www.sec.gov/files/rules/sro/phlx/2026/34-105854.pdf
//  [CBOEF] Cboe Fees Schedule 2026-10-01 https://cdn.cboe.com/resources/membership/Cboe_FeeSchedule.pdf ; SR-CBOE-2026-046
//  [ORF]  SR-CBOE-2026-072 ; [OCC] SR-OCC-2025-019 Ex. 5A ; [S31] SEC Fee Rate Advisory 2026-2 ; [TAF] SR-FINRA-2024-019
// ---------------------------------------------------------------------------------------------------------------
pub struct Params {
    pub r: f64,
    pub retail_share: f64,
    pub wholesaler_share: f64,
    pub marketable: f64,
    pub p_buy: f64,
    pub size_pmf: [(f64, f64); 5],
    pub pfof: f64,
    pub exch_fee: f64,
    pub lit_fee: f64,
    pub orf: f64,
    pub occ: f64,
    pub taf: f64,
    pub sec_fee: f64,
    pub alloc: f64,
    pub comp_kappa: f64,
    pub penny_rule_max: f64,
    pub lit_share: f64,
    pub tick: f64,
    pub edge_floor: f64,
    pub edge_frac: f64,
    pub skew: f64,
    pub vega_limit: f64,
    pub gamma_limit: f64,
    pub hedge_min_shares: f64,
    pub stock_half_spread: f64,
    pub stock_fee_per_share: f64,
}
pub const P: Params = Params {
    r: 0.04,                  // assumption: discount rate; only enters via df ≈ 1 for ≤ 1 week (the forward is implied)
    retail_share: 0.62,       // [BPS] intro: retail is 62% of options volume
    wholesaler_share: 0.35,   // [RH]/[606] Citadel's share of non-directed option orders, Jun 2026: RH 45.6% … MSSB 18.1%
    marketable: 0.31,         // [RH] Jun 2026: market 3.20% + marketable limit 28.05% of option orders
    p_buy: 0.484,             // [BPS] Table I: buys 46.6% / sells 49.6% of retail trades
    size_pmf: [(1., 0.462), (3., 0.309), (9., 0.116), (36., 0.107), (139., 0.005)], // [BPS] Table I size buckets
    pfof: 0.41,               // [RH] Jun 2026 net payment from Citadel: 34.94¢ market, 41.73¢ marketable limit
    exch_fee: 0.07,           // [CBOEF] Simple AIM Contra fee from 2026-05-01
    lit_fee: 0.48,            // [CBOEF] MM electronic $0.23 + marketing fee $0.25 (Penny classes)
    orf: 0.0,                 // [ORF] assessed on the customer side, not ours
    occ: 0.025,               // [OCC] per contract cleared
    taf: 0.00329,             // [TAF] per option contract sold
    sec_fee: 0.0000206,       // [S31] $20.60 per $1M of sales
    alloc: 0.50,              // [AIM] Cboe 5.37(e): initiator keeps 50% with one improver
    comp_kappa: 12.0,         // assumption, tuned so ~15–20% of auctions are improved by others ([PIXL]: 11–23%)
    penny_rule_max: 49.,      // [AIM] ≤ 49 contracts must be stopped a tick better when the NBBO is one tick wide
    lit_share: 0.25,          // assumption: our quote's share at the touch on the lit book
    tick: 0.01,               // [AIM] $0.01 increment (all five are Penny classes)
    edge_floor: 0.0,          // assumption: decline below zero edge vs theo
    edge_frac: 0.6,           // assumption: keep 60% of (far touch − theo), improve the rest
    skew: 0.5,                // assumption: ± half-spread × limit utilisation
    vega_limit: 250_000.,     // assumption: $ per vol point per underlying
    gamma_limit: 2_000_000.,  // assumption: $ of a 1% move from gamma per underlying
    hedge_min_shares: 100.,   // assumption: hedge the whole net delta once beyond 100 shares
    stock_half_spread: 0.005, // SIP NBBO one cent wide for these five most of the day (Alpaca SIP quotes, 2026-10-12)
    stock_fee_per_share: 0.0, // assumption: the wholesaler's own equity desk
};
fn mean_size() -> f64 {
    let (a, b) = P.size_pmf.iter().fold((0., 0.), |(a, b), (k, p)| (a + k * p, b + p));
    a / b
}

// REAL SCALE: OCC's 2026 YTD average daily options volume, 70,539,849 contracts (OCC August 2026 volume report,
// https://www.theocc.com/newsroom/views/2026/09-02-august-2026-monthly-volume-report, 2026-09-02). Citadel's retail
// marketable flow ≈ OCC ADV × retail 62% × Citadel 35% × marketable 31% (the PARAMS above; OCC includes index options,
// which retail wholesalers mostly don't get, so this is an upper estimate).
pub const OCC_ADV: f64 = 70_539_849.;
const OCC_SRC: &str = "OCC 2026 YTD ADV 70.5M contracts (August 2026 volume report, theocc.com, 2026-09-02) × retail 62% [BPS] × Citadel 35% (606 Q2 2026) × marketable 31% (RH 606 Jun 2026); includes index options, so an upper estimate";

// ================================================================================================================
// Pricing (Black-76), greeks, implied vol, smile
// ================================================================================================================

/// Complementary error function, fractional error < 1.2e-7 (Numerical Recipes erfcc), as the Python.
pub fn erfc(x: f64) -> f64 {
    let z = x.abs();
    let t = 1. / (1. + 0.5 * z);
    let r = t * (-z * z - 1.26551223
        + t * (1.00002368 + t * (0.37409196 + t * (0.09678418 + t * (-0.18628806 + t * (0.27886807 + t * (-1.13520398 + t * (1.48851587 + t * (-0.82215223 + t * 0.17087277)))))))))
        .exp();
    if x >= 0. { r } else { 2. - r }
}
pub fn ncdf(x: f64) -> f64 {
    0.5 * erfc(-x / std::f64::consts::SQRT_2)
}
pub fn npdf(x: f64) -> f64 {
    (-0.5 * x * x).exp() / (2. * std::f64::consts::PI).sqrt()
}
fn d1d2(f: f64, k: f64, t: f64, sig: f64) -> (f64, f64, f64) {
    let st = (sig * t.max(0.).sqrt()).max(1e-12);
    let d1 = ((f / k).ln() + 0.5 * st * st) / st;
    (d1, d1 - st, st)
}
/// Black-76 price on forward `f`; T in years; T ≤ 0 gives (discounted) intrinsic.
pub fn black(f: f64, k: f64, t: f64, sig: f64, df: f64, call: bool) -> f64 {
    let (d1, d2, st) = d1d2(f, k, t, sig);
    let intr = df * if call { (f - k).max(0.) } else { (k - f).max(0.) };
    if t <= 0. || st <= 1e-10 {
        return intr;
    }
    let v = if call { df * (f * ncdf(d1) - k * ncdf(d2)) } else { df * (k * ncdf(-d2) - f * ncdf(-d1)) };
    v.max(0.)
}
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Greeks {
    pub delta: f64,
    pub gamma: f64,
    pub vega: f64,
    pub theta: f64,
}
/// Spot greeks with F = S·exp(b·T): delta dV/dS, gamma d²V/dS², vega dV/dσ (per 1.00), theta dV/dt per year.
pub fn greeks(s: f64, f: f64, k: f64, t: f64, sig: f64, df: f64, call: bool) -> Greeks {
    if t <= 0. {
        return Greeks { delta: if call { if f > k { 1. } else { 0. } } else if f < k { -1. } else { 0. }, ..Default::default() };
    }
    let tp = t.max(1e-9);
    let (d1, d2, st) = d1d2(f, k, tp, sig);
    let g = f / s;
    let n1 = npdf(d1);
    let delta = if call { g * df * ncdf(d1) } else { g * df * (ncdf(d1) - 1.) };
    let gamma = g * g * df * n1 / (f * st);
    let vega = df * f * n1 * tp.sqrt();
    let r = -df.ln() / tp;
    let b = g.ln() / tp;
    let base = -f * df * n1 * sig / (2. * tp.sqrt());
    let theta = if call {
        base - (b - r) * f * df * ncdf(d1) - r * k * df * ncdf(d2)
    } else {
        base + (b - r) * f * df * ncdf(-d1) + r * k * df * ncdf(-d2)
    };
    Greeks { delta, gamma, vega, theta }
}
/// Bisection IV (60 steps on [0.001, 5]); NaN outside the no-arbitrage bounds or at the search edges.
pub fn implied_vol(price: f64, f: f64, k: f64, t: f64, df: f64, call: bool) -> f64 {
    let (lo, hi) = (1e-3, 5.0);
    let intr = df * if call { (f - k).max(0.) } else { (k - f).max(0.) };
    let upper = df * if call { f } else { k };
    let ok = t > 0. && price > intr + 1e-9 && price < upper;
    let (mut a, mut z) = (lo, hi);
    for _ in 0..60 {
        let m = 0.5 * (a + z);
        if black(f, k, t, m, df, call) > price {
            z = m;
        } else {
            a = m;
        }
    }
    let iv = 0.5 * (a + z);
    if ok && iv > lo * 1.01 && iv < hi * 0.99 { iv } else { f64::NAN }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Smile {
    pub coef: [f64; 3],
    pub lo: f64,
    pub hi: f64,
}
fn solve(a: &[[f64; 3]; 3], y: &[f64; 3], n: usize) -> [f64; 3] {
    // Gaussian elimination with partial pivoting on the leading n×n block.
    let mut m = [[0.; 4]; 3];
    for r in 0..n {
        for c in 0..n {
            m[r][c] = a[r][c];
        }
        m[r][3] = y[r];
    }
    for col in 0..n {
        let p = (col..n).max_by(|&i, &j| m[i][col].abs().partial_cmp(&m[j][col].abs()).unwrap_or(std::cmp::Ordering::Equal)).unwrap();
        m.swap(col, p);
        for r in col + 1..n {
            let f = m[r][col] / m[col][col];
            for c in col..n {
                m[r][c] -= f * m[col][c];
            }
            m[r][3] -= f * m[col][3];
        }
    }
    let mut x = [0.; 3];
    for r in (0..n).rev() {
        let mut s = m[r][3];
        for c in r + 1..n {
            s -= m[r][c] * x[c];
        }
        x[r] = s / m[r][r];
    }
    x
}
/// Weighted least squares w(k) = a + b k + c k² (total variance), c ≥ 0, optional ridge pull to a prior fit.
pub fn fit_smile(k: &[f64], w: &[f64], wt: &[f64], prior: Option<&Smile>, lam: f64) -> Option<Smile> {
    let idx: Vec<usize> = (0..k.len()).filter(|&i| k[i].is_finite() && w[i].is_finite() && wt[i] > 0.).collect();
    if idx.len() < 4 && prior.is_none() {
        return None;
    }
    let (mut a, mut y, mut wsum) = ([[0.; 3]; 3], [0.; 3], 0.);
    for &i in &idx {
        let x = [1., k[i], k[i] * k[i]];
        wsum += wt[i];
        for r in 0..3 {
            for c in 0..3 {
                a[r][c] += x[r] * (x[c] * wt[i]);
            }
            y[r] += x[r] * (wt[i] * w[i]);
        }
    }
    if let Some(p) = prior.filter(|_| lam > 0.) {
        let s = lam * wsum.max(1e-12) / 5.;
        for j in 0..5 {
            let g = p.lo + j as f64 * ((p.hi - p.lo) / 4.);
            let g = if j == 4 { p.hi } else { g };
            let x = [1., g, g * g];
            let v = p.coef[0] + p.coef[1] * g + p.coef[2] * g * g;
            for r in 0..3 {
                for c in 0..3 {
                    a[r][c] += s * x[r] * x[c];
                }
                y[r] += s * x[r] * v;
            }
        }
    }
    let tr = (a[0][0] + a[1][1] + a[2][2]).max(1e-30);
    for (i, row) in a.iter_mut().enumerate() {
        row[i] += 1e-12 * tr;
    }
    let mut coef = solve(&a, &y, 3);
    if coef[2] < 0. {
        // no concave smiles: refit linear
        let c2 = solve(&a, &y, 2);
        coef = [c2[0], c2[1], 0.];
    }
    let (lo, hi) = if idx.is_empty() {
        (prior?.lo, prior?.hi)
    } else {
        (idx.iter().map(|&i| k[i]).fold(f64::INFINITY, f64::min), idx.iter().map(|&i| k[i]).fold(f64::NEG_INFINITY, f64::max))
    };
    Some(Smile { coef, lo, hi })
}
pub fn smile_vol(f: &Smile, k: f64, t: f64) -> f64 {
    let kk = k.clamp(f.lo, f.hi);
    let w = f.coef[0] + f.coef[1] * kk + f.coef[2] * kk * kk;
    (w.max(1e-8) / t.max(1e-9)).sqrt()
}

// ================================================================================================================
// Auction / lit routing (one order)
// ================================================================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Route {
    Auction,
    Lit,
    Decline,
    Lost,
    Limit,
}
impl Route {
    pub fn name(self) -> &'static str {
        match self {
            Route::Auction => "auction",
            Route::Lit => "lit",
            Route::Decline => "decline",
            Route::Lost => "lost",
            Route::Limit => "limit",
        }
    }
}
/// One marketable retail order (side +1 = retail buys at the ask). Returns (route, price, our share). `u` is drawn
/// only when an auction runs (whether an outside responder improves on our stop).
#[allow(clippy::too_many_arguments)]
pub fn auction(u: &mut dyn FnMut() -> f64, side: f64, bid: f64, ask: f64, theo: f64, hs: f64, util: f64, adds: bool, qty: f64) -> (Route, Option<f64>, f64) {
    let tick = P.tick;
    let far = if side > 0. { ask } else { bid };
    let room = side * (far - theo);
    if adds && util >= 1. {
        return (Route::Limit, None, 0.);
    }
    if ask - bid <= tick + 1e-9 && qty <= P.penny_rule_max {
        return if room >= P.edge_floor { (Route::Lit, Some(far), P.lit_share) } else { (Route::Decline, None, 0.) };
    }
    let target = (P.edge_frac * room + if adds { 1. } else { -1. } * P.skew * util.min(1.) * hs).max(P.edge_floor);
    let stop = theo + side * target;
    let stop = if side > 0. { (stop / tick - 1e-9).ceil() } else { (stop / tick + 1e-9).floor() } * tick;
    let stop = if side > 0. { stop.min(ask) } else { stop.max(bid) };
    let edge = side * (stop - theo);
    if edge < P.edge_floor - 1e-12 {
        return (Route::Decline, None, 0.);
    }
    if u() < 1. - (-(edge.max(0.)) / tick / P.comp_kappa).exp() {
        let better = stop - side * tick;
        if side * (better - theo) < P.edge_floor {
            return (Route::Lost, None, 0.);
        }
        return (Route::Auction, Some(better), P.alloc);
    }
    (Route::Auction, Some(stop), 1.)
}

// ================================================================================================================
// Ledger, contracts, one underlying's book
// ================================================================================================================

/// P&L by source (Book.KEYS in the Python, same order): sums exactly to cash + positions at theo + stock.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Ledger {
    pub edge: f64,
    pub opt_delta: f64,
    pub stock: f64,
    pub gamma: f64,
    pub theta: f64,
    pub vega: f64,
    pub residual: f64,
    pub pfof: f64,
    pub fees: f64,
    pub hedge_cost: f64,
}
impl Ledger {
    fn arr(&self) -> [f64; 10] {
        [self.edge, self.opt_delta, self.stock, self.gamma, self.theta, self.vega, self.residual, self.pfof, self.fees, self.hedge_cost]
    }
    fn from(a: [f64; 10]) -> Ledger {
        Ledger { edge: a[0], opt_delta: a[1], stock: a[2], gamma: a[3], theta: a[4], vega: a[5], residual: a[6], pfof: a[7], fees: a[8], hedge_cost: a[9] }
    }
    pub fn total(&self) -> f64 {
        self.arr().iter().sum()
    }
    fn zip(&self, o: &Ledger, f: impl Fn(f64, f64) -> f64) -> Ledger {
        let (a, b) = (self.arr(), o.arr());
        Ledger::from(std::array::from_fn(|i| f(a[i], b[i])))
    }
}
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Routes {
    pub auction: f64,
    pub lit: f64,
    pub decline: f64,
    pub lost: f64,
    pub limit: f64,
    pub improved: f64,
}
impl Routes {
    fn arr(&self) -> [f64; 6] {
        [self.auction, self.lit, self.decline, self.lost, self.limit, self.improved]
    }
    fn zip(&self, o: &Routes, f: impl Fn(f64, f64) -> f64) -> Routes {
        let (a, b) = (self.arr(), o.arr());
        Routes { auction: f(a[0], b[0]), lit: f(a[1], b[1]), decline: f(a[2], b[2]), lost: f(a[3], b[3]), limit: f(a[4], b[4]), improved: f(a[5], b[5]) }
    }
    fn add(&mut self, r: Route) {
        match r {
            Route::Auction => self.auction += 1.,
            Route::Lit => self.lit += 1.,
            Route::Decline => self.decline += 1.,
            Route::Lost => self.lost += 1.,
            Route::Limit => self.limit += 1.,
        }
    }
}

/// Additive totals (all underlyings, or one): what the hourly snapshots keep and the screen shows.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct OptTotals {
    pub pnl: f64,
    pub ledger: Ledger,
    pub contracts: f64,
    pub orders: f64,
    pub routes: Routes,
}
impl OptTotals {
    fn plus(&self, o: &OptTotals) -> OptTotals {
        OptTotals { pnl: self.pnl + o.pnl, ledger: self.ledger.zip(&o.ledger, |a, b| a + b), contracts: self.contracts + o.contracts, orders: self.orders + o.orders, routes: self.routes.zip(&o.routes, |a, b| a + b) }
    }
    fn minus(&self, o: &OptTotals) -> OptTotals {
        OptTotals { pnl: self.pnl - o.pnl, ledger: self.ledger.zip(&o.ledger, |a, b| a - b), contracts: self.contracts - o.contracts, orders: self.orders - o.orders, routes: self.routes.zip(&o.routes, |a, b| a - b) }
    }
    fn view(&self) -> Value {
        let n = self.contracts.max(1.);
        let pc = |x: f64| (self.contracts > 0.).then(|| x / n);
        let l = &self.ledger;
        let inv = l.opt_delta + l.stock + l.gamma + l.theta + l.vega + l.residual;
        json!({
            "pnl": self.pnl, "ledger": l, "contracts": self.contracts, "orders": self.orders, "routes": self.routes,
            "edge_pc": pc(l.edge), "pfof_pc": pc(-l.pfof), "fees_pc": pc(-l.fees), "hedge_pc": pc(-l.hedge_cost), "inv_pc": pc(inv), "net_pc": pc(self.pnl),
            "improved_share": (self.routes.auction > 0.).then(|| self.routes.improved / self.routes.auction),
        })
    }
}

#[derive(Clone, Debug)]
pub struct Contract {
    pub sym: String,
    pub exp: String,
    pub call: bool,
    pub k: f64,
    pub texp: f64, // expiry: that session's close, epoch seconds
    pub bid: f64,
    pub ask: f64,
    pub bs: f64,
    pub asz: f64,
    pub qt: f64, // quote time, epoch seconds
    pub vol: Option<f64>,
    pub vol_prev: Option<f64>,
    // this poll
    pub f: f64,
    pub t: f64,
    pub df: f64,
    pub mid: f64,
    pub theo: f64,
    pub sig: f64,
    pub g: Greeks,
    // position and last poll (what marking starts from)
    pub pos: f64,
    pub theo0: f64,
    pub sig0: f64,
    pub g0: Greeks,
}
impl Contract {
    fn new(sym: &str, texp: f64) -> Option<Contract> {
        let (_, exp, call, k) = parse_occ(sym)?;
        let n = f64::NAN;
        Some(Contract {
            sym: sym.to_string(), exp, call, k, texp, bid: n, ask: n, bs: 0., asz: 0., qt: n, vol: None, vol_prev: None, f: n, t: 0., df: 1., mid: n,
            theo: n, sig: n, g: Greeks::default(), pos: 0., theo0: n, sig0: n, g0: Greeks::default(),
        })
    }
}
/// OCC symbol → (underlying, expiry YYYY-MM-DD, call, strike).
pub fn parse_occ(s: &str) -> Option<(String, String, bool, f64)> {
    if s.len() < 16 || !s.is_ascii() {
        return None;
    }
    let i = s.len() - 15;
    let (u, rest) = s.split_at(i);
    let exp = format!("20{}-{}-{}", &rest[0..2], &rest[2..4], &rest[4..6]);
    let call = match &rest[6..7] {
        "C" => true,
        "P" => false,
        _ => return None,
    };
    let k = rest[7..].parse::<f64>().ok()? / 1000.;
    Some((u.to_string(), exp, call, k))
}

/// One snapshot entry as Alpaca returns it (only the fields used; the rest are skipped).
#[derive(Deserialize, Debug, Clone, Default)]
pub struct Snap {
    #[serde(rename = "latestQuote")]
    pub q: Option<LatestQuote>,
    #[serde(rename = "dailyBar")]
    pub d: Option<DailyBar>,
}
#[derive(Deserialize, Debug, Clone, Default)]
pub struct LatestQuote {
    #[serde(default)]
    pub bp: f64,
    #[serde(default)]
    pub ap: f64,
    #[serde(default)]
    pub bs: f64,
    #[serde(rename = "as", default)]
    pub asz: f64,
    pub t: Option<String>,
}
#[derive(Deserialize, Debug, Clone, Default)]
pub struct DailyBar {
    #[serde(default)]
    pub v: f64,
}
#[derive(Deserialize, Debug, Default)]
pub struct SnapResp {
    #[serde(default)]
    pub snapshots: HashMap<String, Snap>,
    pub next_page_token: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct OFill {
    pub t: i64,
    pub u: String,
    pub sym: String,
    pub side: &'static str, // ours
    pub qty: f64,
    pub px: f64,
    pub theo: f64,
    pub route: &'static str,
    pub improved: bool,
}

pub struct Under {
    pub sym: String,
    pub cs: Vec<Contract>,
    pub fits: BTreeMap<String, Smile>,
    pub ledger: Ledger,
    pub stock: f64,
    pub cash: f64,
    pub contracts: f64,
    pub orders: f64,
    pub routes: Routes,
    pub s0: Option<f64>,
    pub spot: Option<f64>,
    /// Polling window from the day's discovery: expiries, strike range, the ET date and time it was found.
    pub exps: Vec<String>,
    pub lo: f64,
    pub hi: f64,
    pub disc_date: Option<String>,
    pub disc_at: f64,
    pub quote_age: Option<f64>,
    pub fills: VecDeque<OFill>,
}

impl Under {
    pub fn new(sym: &str) -> Under {
        Under {
            sym: sym.into(), cs: vec![], fits: BTreeMap::new(), ledger: Ledger::default(), stock: 0., cash: 0., contracts: 0., orders: 0., routes: Routes::default(),
            s0: None, spot: None, exps: vec![], lo: 0., hi: 0., disc_date: None, disc_at: 0., quote_age: None, fills: VecDeque::new(),
        }
    }
    pub fn totals(&self) -> OptTotals {
        OptTotals { pnl: self.ledger.total(), ledger: self.ledger.clone(), contracts: self.contracts, orders: self.orders, routes: self.routes.clone() }
    }

    /// Take a snapshot response: new contracts are added (kept sorted by symbol, like the Python), quotes replace the
    /// previous ones when both sides are present (otherwise the last quote stays), dailyBar.v is the tape volume.
    pub fn apply(&mut self, snaps: &HashMap<String, Snap>, texp_of: &dyn Fn(&str) -> Option<f64>, now: f64) {
        let mut added = false;
        for sym in snaps.keys() {
            if !self.cs.iter().any(|c| &c.sym == sym) {
                if let Some(c) = parse_occ(sym).filter(|p| p.0 == self.sym).and_then(|p| Contract::new(sym, texp_of(&p.1)?)) {
                    self.cs.push(c);
                    added = true;
                }
            }
        }
        if added {
            self.cs.sort_by(|a, b| a.sym.cmp(&b.sym));
        }
        let mut ages = vec![];
        for c in self.cs.iter_mut() {
            let Some(s) = snaps.get(&c.sym) else { continue };
            if let Some(q) = &s.q {
                if q.bp != 0. && q.ap != 0. {
                    (c.bid, c.ask, c.bs, c.asz) = (q.bp, q.ap, q.bs, q.asz);
                    if let Some(t) = q.t.as_deref().and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok()) {
                        c.qt = t.timestamp_micros() as f64 / 1e6;
                        ages.push(now - c.qt);
                    }
                }
            }
            if let Some(d) = &s.d {
                c.vol = Some(d.v);
            }
        }
        if !ages.is_empty() {
            ages.sort_by(|a, b| a.partial_cmp(b).unwrap());
            self.quote_age = Some(ages[ages.len() / 2]);
        }
    }

    /// Theo for every contract at time `t` (epoch s) and spot `s`: forward per expiry from parity, smile fits, Black-76.
    pub fn price(&mut self, t: f64, s: f64) {
        for c in self.cs.iter_mut() {
            c.t = (c.texp - t).max(0.) / YEAR;
            c.df = (-P.r * c.t).exp();
            c.mid = if c.bid.is_finite() && c.ask.is_finite() { 0.5 * (c.bid + c.ask) } else { f64::NAN };
            c.f = s;
        }
        let mut exps: Vec<String> = self.cs.iter().map(|c| c.exp.clone()).collect();
        exps.sort();
        exps.dedup();
        for e in &exps {
            let mut ks: Vec<f64> = self.cs.iter().filter(|c| &c.exp == e).map(|c| c.k).collect();
            ks.sort_by(|a, b| a.partial_cmp(b).unwrap());
            ks.dedup();
            let mut best: Option<(f64, f64)> = None;
            for k in ks {
                let ci = self.cs.iter().find(|c| &c.exp == e && c.call && c.k == k);
                let pi = self.cs.iter().find(|c| &c.exp == e && !c.call && c.k == k);
                if let (Some(ci), Some(pi)) = (ci, pi) {
                    if ci.mid.is_finite() && pi.mid.is_finite() {
                        let d = ci.mid - pi.mid;
                        if best.is_none_or(|b| d.abs() < b.1.abs()) {
                            best = Some((k, d));
                        }
                    }
                }
            }
            if let Some((k, d)) = best {
                for c in self.cs.iter_mut().filter(|c| &c.exp == e) {
                    c.f = k + d / c.df;
                }
            }
        }
        // One smile per expiry, fit to the OTM mids (ridge pull to the previous fit).
        let mut fits = BTreeMap::new();
        for e in &exps {
            let prev = self.fits.get(e);
            let first = self.cs.iter().find(|c| &c.exp == e).unwrap();
            if first.t <= 0. {
                if let Some(p) = prev {
                    fits.insert(e.clone(), p.clone());
                }
                continue;
            }
            let (mut kk, mut w, mut wt) = (vec![], vec![], vec![]);
            for c in self.cs.iter().filter(|c| &c.exp == e && c.mid.is_finite() && c.mid > 0.02 && if c.call { c.k >= c.f } else { c.k < c.f }) {
                let iv = implied_vol(c.mid, c.f, c.k, c.t, c.df, c.call);
                let hs = (c.ask - c.bid).max(0.01);
                let vg = greeks(c.f, c.f, c.k, c.t, if iv.is_finite() { iv } else { 0.3 }, c.df, c.call).vega;
                kk.push((c.k / c.f).ln());
                w.push(iv * iv * c.t);
                wt.push(if iv.is_finite() { vg / hs } else { 0. });
            }
            let fit = fit_smile(&kk, &w, &wt, prev, if prev.is_some() { 0.3 } else { 0. }).or_else(|| prev.cloned());
            if let Some(f) = fit {
                fits.insert(e.clone(), f);
            }
        }
        self.fits = fits;
        for c in self.cs.iter_mut() {
            c.sig = self.fits.get(&c.exp).map(|f| smile_vol(f, (c.k / c.f).ln(), c.t.max(60. / YEAR))).unwrap_or(f64::NAN);
            let s0 = if c.sig.is_finite() { c.sig } else { 0.3 };
            c.theo = if c.sig.is_finite() || c.t <= 0. { black(c.f, c.k, c.t, s0, c.df, c.call) } else { f64::NAN };
            c.g = greeks(s, c.f, c.k, c.t, s0, c.df, c.call);
        }
        self.spot = Some(s);
    }

    /// Attribute the change in value since the last poll (Book.mark + revalue in the Python).
    pub fn mark(&mut self, s: f64) {
        let Some(s0) = self.s0 else { return };
        let ds = s - s0;
        let (mut th, mut vg, mut dl, mut gm, mut total) = (0., 0., 0., 0., 0.);
        for c in &self.cs {
            if c.pos == 0. {
                continue;
            }
            let f0 = c.f * s0 / s;
            let v_t = if c.sig0.is_finite() || c.t <= 0. { black(f0, c.k, c.t, if c.sig0.is_finite() { c.sig0 } else { 0.3 }, c.df, c.call) } else { f64::NAN };
            let v_tv = if c.sig.is_finite() || c.t <= 0. { black(f0, c.k, c.t, if c.sig.is_finite() { c.sig } else { 0.3 }, c.df, c.call) } else { f64::NAN };
            if !(c.theo0.is_finite() && c.theo.is_finite() && v_t.is_finite() && v_tv.is_finite()) {
                continue;
            }
            let q = c.pos * 100.;
            th += q * (v_t - c.theo0);
            vg += q * (v_tv - v_t);
            dl += q * c.g0.delta;
            gm += q * 0.5 * c.g0.gamma;
            total += q * (c.theo - c.theo0);
        }
        let (dl, gm) = (dl * ds, gm * ds * ds);
        let l = &mut self.ledger;
        l.theta += th;
        l.vega += vg;
        l.opt_delta += dl;
        l.gamma += gm;
        l.residual += total - (th + vg + dl + gm);
        l.stock += self.stock * ds;
    }

    /// We trade `qty` contracts of `c` (+ we buy) at `px`; carried at theo. PFOF on `pfof_contracts` (default |qty|).
    pub fn fill(&mut self, c: usize, qty: f64, px: f64, theo: f64, fee: f64, pfof_contracts: Option<f64>) {
        self.cs[c].pos += qty;
        self.ledger.edge += -qty * (px - theo) * 100.;
        let pf = pfof_contracts.unwrap_or(qty.abs()) * P.pfof;
        let fe = qty.abs() * (fee + P.occ + P.orf) + if qty < 0. { qty.abs() * (P.taf + P.sec_fee * px * 100.) } else { 0. };
        self.ledger.pfof -= pf;
        self.ledger.fees -= fe;
        self.cash -= qty * px * 100. + pf + fe;
        self.contracts += qty.abs();
    }

    pub fn hedge_shares(&mut self, shares: f64, s: f64) {
        self.stock += shares;
        let cost = shares.abs() * (P.stock_half_spread + P.stock_fee_per_share) + if shares < 0. { P.sec_fee * shares.abs() * s } else { 0. };
        self.ledger.hedge_cost -= cost;
        self.cash -= shares * s + cost;
    }
    /// Net delta in shares (options + stock).
    pub fn net_delta(&self) -> f64 {
        self.cs.iter().filter(|c| c.theo.is_finite() && c.pos != 0.).map(|c| c.pos * c.g.delta * 100.).sum::<f64>() + self.stock
    }
    /// Hedge the whole net delta once it passes hedge_min_shares; returns the net delta before hedging.
    pub fn hedge(&mut self, s: f64) -> f64 {
        let net = self.net_delta();
        if net.abs() > P.hedge_min_shares {
            self.hedge_shares(-net.round_ties_even(), s);
        }
        net
    }
    /// Net vega ($ per vol point) and gamma ($ of a 1% move) at this poll's greeks.
    pub fn risk(&self) -> (f64, f64) {
        let s = self.spot.or(self.s0).unwrap_or(0.);
        let nv: f64 = self.cs.iter().map(|c| c.pos * c.g.vega).sum();
        let ng: f64 = self.cs.iter().map(|c| c.pos * 0.5 * c.g.gamma * (0.01 * s) * (0.01 * s) * 100.).sum();
        (nv, ng)
    }

    /// Synthetic retail orders for the new tape volume since the last poll, handled in random order.
    pub fn trade(&mut self, r: &mut Rng, now_ms: i64) {
        let scale = P.retail_share * P.wholesaler_share * P.marketable / mean_size();
        let mut orders: Vec<(usize, f64, f64)> = vec![];
        for i in 0..self.cs.len() {
            let c = &mut self.cs[i];
            if let (Some(v), Some(vp)) = (c.vol, c.vol_prev) {
                let n = poisson(r, (v - vp).max(0.) * scale);
                for _ in 0..n {
                    let qty = draw_size(r);
                    let side = if r.next() < P.p_buy { 1. } else { -1. };
                    orders.push((i, side, qty));
                }
            }
            c.vol_prev = c.vol;
        }
        for i in (1..orders.len()).rev() {
            let j = (r.next() * (i + 1) as f64) as usize;
            orders.swap(i, j.min(i));
        }
        let s = self.spot.unwrap_or(0.);
        for (c, side, qty) in orders {
            let k = &self.cs[c];
            if !(k.theo.is_finite() && k.bid.is_finite() && k.ask > k.bid && k.bid >= 0.) || k.t <= 0. {
                continue;
            }
            self.orders += 1.;
            let vega_c = k.g.vega;
            let gam_c = 0.5 * k.g.gamma * (0.01 * s) * (0.01 * s) * 100.;
            let (nv, ng) = self.risk();
            let dq = -side * qty;
            let adds = nv * dq * vega_c > 0. || ng * dq * gam_c > 0. || (nv == 0. && ng == 0.);
            let util = (nv.abs() / P.vega_limit).max(ng.abs() / P.gamma_limit);
            let (bid, ask, theo) = (k.bid, k.ask, k.theo);
            let (route, px, share) = auction(&mut || r.next(), side, bid, ask, theo, 0.5 * (ask - bid), util, adds, qty);
            self.routes.add(route);
            if route == Route::Auction && share < 1. {
                self.routes.improved += 1.;
            }
            let Some(px) = px.filter(|_| matches!(route, Route::Auction | Route::Lit)) else { continue };
            let q = dq * share;
            let fee = if route == Route::Auction { P.exch_fee } else { P.lit_fee };
            self.fill(c, q, px, theo, fee, (route == Route::Auction).then_some(qty));
            let sym = self.cs[c].sym.clone();
            self.fills.push_front(OFill { t: now_ms, u: self.sym.clone(), sym, side: if q > 0. { "BUY" } else { "SELL" }, qty: q.abs(), px, theo, route: route.name(), improved: share < 1. && route == Route::Auction });
            if self.fills.len() > FILLS_MAX {
                self.fills.pop_back();
            }
        }
    }

    /// Remember this poll as the starting point of the next mark.
    pub fn save_prev(&mut self, s: f64) {
        for c in self.cs.iter_mut() {
            (c.theo0, c.sig0, c.g0) = (c.theo, c.sig, c.g);
        }
        self.s0 = Some(s);
    }

    /// One full poll: price, mark, trade, hedge, remember.
    pub fn step(&mut self, t: f64, s: f64, r: &mut Rng) {
        self.price(t, s);
        self.mark(s);
        self.trade(r, (t * 1000.) as i64);
        self.hedge(s);
        self.save_prev(s);
    }

    /// Settle contracts expiring at or before `t` (epoch s) at intrinsic on the last spot; the rest carry.
    pub fn settle(&mut self, t: f64) {
        let s = self.s0.unwrap_or(0.);
        let mut keep = Vec::with_capacity(self.cs.len());
        for c in self.cs.drain(..) {
            if c.texp > t + 1. {
                keep.push(c);
                continue;
            }
            if c.pos != 0. {
                let fin = if c.call { (s - c.k).max(0.) } else { (c.k - s).max(0.) };
                if c.theo0.is_finite() {
                    self.ledger.residual += c.pos * 100. * (fin - c.theo0);
                }
                self.cash += c.pos * 100. * fin;
            }
        }
        self.cs = keep;
        self.fits.retain(|e, _| self.cs.iter().any(|c| &c.exp == e));
    }

    /// Cash + positions at the last theo + stock at the last spot (equals the ledger total).
    pub fn equity(&self) -> f64 {
        let s = self.s0.unwrap_or(0.);
        self.cash + self.cs.iter().filter(|c| c.theo0.is_finite()).map(|c| c.pos * 100. * c.theo0).sum::<f64>() + self.stock * s
    }

    /// The day's polling window from a discovery response: nearest N_EXP expiries, ±N_STRIKES strikes around spot.
    /// Contracts outside it are dropped unless we hold them (they keep being priced off their expiry's smile).
    pub fn discover(&mut self, snaps: &HashMap<String, Snap>, spot: f64) -> bool {
        let mut by: BTreeMap<String, Vec<f64>> = BTreeMap::new();
        for s in snaps.keys() {
            if let Some((u, e, _, k)) = parse_occ(s).filter(|p| p.0 == self.sym) {
                let _ = u;
                by.entry(e).or_default().push(k);
            }
        }
        let exps: Vec<String> = by.keys().take(N_EXP).cloned().collect();
        if exps.is_empty() {
            return false;
        }
        let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
        for e in &exps {
            let ks = by.get_mut(e).unwrap();
            ks.sort_by(|a, b| a.partial_cmp(b).unwrap());
            ks.dedup();
            let j = ks.partition_point(|k| *k < spot);
            let sel = &ks[j.saturating_sub(N_STRIKES)..(j + N_STRIKES).min(ks.len())];
            if let (Some(a), Some(b)) = (sel.first(), sel.last()) {
                lo = lo.min(*a);
                hi = hi.max(*b);
            }
        }
        if !(lo <= hi) {
            return false;
        }
        (self.exps, self.lo, self.hi) = (exps, lo, hi);
        let (ex, lo, hi) = (self.exps.clone(), self.lo, self.hi);
        self.cs.retain(|c| c.pos != 0. || (ex.contains(&c.exp) && c.k >= lo - 1e-9 && c.k <= hi + 1e-9));
        true
    }
    /// Only the window's contracts from a (wider) discovery response.
    pub fn in_window(&self, snaps: HashMap<String, Snap>) -> HashMap<String, Snap> {
        snaps.into_iter().filter(|(s, _)| parse_occ(s).is_some_and(|p| self.exps.contains(&p.1) && p.3 >= self.lo - 1e-9 && p.3 <= self.hi + 1e-9)).collect()
    }

    /// Approximate heap bytes held (for the memory budget).
    pub fn mem_bytes(&self) -> usize {
        self.cs.iter().map(|c| std::mem::size_of::<Contract>() + c.sym.capacity() + c.exp.capacity()).sum::<usize>()
            + self.fits.len() * (std::mem::size_of::<Smile>() + 32)
            + self.fills.iter().map(|f| std::mem::size_of::<OFill>() + f.u.capacity() + f.sym.capacity()).sum::<usize>()
    }
}

fn poisson(r: &mut Rng, lam: f64) -> usize {
    if !(lam > 0.) {
        return 0;
    }
    if lam > 30. {
        let mut u = 0.;
        while u == 0. {
            u = r.next();
        }
        let z = (-2. * u.ln()).sqrt() * (2. * std::f64::consts::PI * r.next()).cos();
        return (lam + lam.sqrt() * z).round().max(0.) as usize;
    }
    let (l, mut k, mut p) = ((-lam).exp(), 0usize, 1.);
    loop {
        p *= r.next();
        if p <= l {
            return k;
        }
        k += 1;
    }
}
fn draw_size(r: &mut Rng) -> f64 {
    let tot: f64 = P.size_pmf.iter().map(|x| x.1).sum();
    let u = r.next() * tot;
    let mut acc = 0.;
    for (k, p) in P.size_pmf {
        acc += p;
        if u < acc {
            return k;
        }
    }
    P.size_pmf[4].0
}

// ================================================================================================================
// Persistence
// ================================================================================================================

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
struct Held {
    sym: String,
    pos: f64,
    theo0: Option<f64>,
    sig0: Option<f64>,
    delta0: f64,
    gamma0: f64,
}
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
struct UnderState {
    sym: String,
    ledger: Ledger,
    stock: f64,
    cash: f64,
    contracts: f64,
    orders: f64,
    routes: Routes,
    s0: Option<f64>,
    fits: BTreeMap<String, Smile>,
    held: Vec<Held>,
}
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
struct State {
    totals: OptTotals,
    unders: Vec<UnderState>,
    session_date: Option<String>,
    session_pnl0: f64,
}
fn fin(x: f64) -> Option<f64> {
    x.is_finite().then_some(x)
}
impl Under {
    fn state(&self) -> UnderState {
        UnderState {
            sym: self.sym.clone(), ledger: self.ledger.clone(), stock: self.stock, cash: self.cash, contracts: self.contracts, orders: self.orders, routes: self.routes.clone(),
            s0: self.s0, fits: self.fits.clone(),
            held: self.cs.iter().filter(|c| c.pos != 0.).map(|c| Held { sym: c.sym.clone(), pos: c.pos, theo0: fin(c.theo0), sig0: fin(c.sig0), delta0: c.g0.delta, gamma0: c.g0.gamma }).collect(),
        }
    }
    fn restore(&mut self, s: &UnderState, texp_of: &dyn Fn(&str) -> Option<f64>) {
        (self.ledger, self.stock, self.cash, self.contracts, self.orders, self.routes, self.s0, self.fits) =
            (s.ledger.clone(), s.stock, s.cash, s.contracts, s.orders, s.routes.clone(), s.s0, s.fits.clone());
        self.cs = s
            .held
            .iter()
            .filter_map(|h| {
                let mut c = Contract::new(&h.sym, texp_of(&parse_occ(&h.sym)?.1)?)?;
                c.pos = h.pos;
                c.theo0 = h.theo0.unwrap_or(f64::NAN);
                c.sig0 = h.sig0.unwrap_or(f64::NAN);
                c.g0 = Greeks { delta: h.delta0, gamma: h.gamma0, ..Default::default() };
                Some(c)
            })
            .collect();
        self.cs.sort_by(|a, b| a.sym.cmp(&b.sym));
    }
}

/// Expiry time for a date: that session's close from the XNYS calendar, else 16:00 ET.
pub fn texp_of(date: &str) -> Option<f64> {
    if let Some(c) = crate::calendar::get().and_then(|c| c.close_of(date)) {
        return Some(c as f64);
    }
    let d = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
    let t = d.and_hms_opt(16, 0, 0)?.and_local_timezone(chrono_tz::America::New_York).earliest()?;
    Some(t.timestamp() as f64)
}

// ================================================================================================================
// Server runtime
// ================================================================================================================

#[derive(Default)]
struct Http {
    times: VecDeque<i64>,
    total: u64,
    errors: u64,
    n429: u64,
    fails: u32,
    backoff_until: i64,
    last_req: i64,
    last_error: Option<String>,
    status: &'static str,
}

struct Runtime {
    unders: Vec<Under>,
    rng: Rng,
    started: chrono::DateTime<Utc>,
    first_ms: Option<i64>,
    market_open: bool,
    session: Option<(i64, i64)>,
    session_date: Option<String>,
    session_pnl0: f64,
    http: Http,
    last_poll: Option<i64>,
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
fn lock(rt: &Arc<Mutex<Runtime>>) -> std::sync::MutexGuard<'_, Runtime> {
    rt.lock().unwrap_or_else(|e| e.into_inner())
}
fn totals(unders: &[Under]) -> OptTotals {
    unders.iter().fold(OptTotals::default(), |a, u| a.plus(&u.totals()))
}

fn save_minute(c: &Connection, t: i64, st: &State, hourly: bool) -> rusqlite::Result<()> {
    let tx = c.unchecked_transaction()?;
    tx.execute("INSERT OR REPLACE INTO mm_sim_state(book, t, data) VALUES (?1, ?2, ?3)", params![KEY, t, serde_json::to_string(st).unwrap_or_default()])?;
    tx.execute("INSERT OR REPLACE INTO mm_sim_pts(book, t, pnl) VALUES (?1, ?2, ?3)", params![KEY, t, st.totals.pnl])?;
    if hourly {
        // Hourly rows are kept forever: totals only, no positions.
        tx.execute("INSERT OR REPLACE INTO mm_sim_hour(book, t, pnl, data) VALUES (?1, ?2, ?3, ?4)", params![KEY, t, st.totals.pnl, serde_json::to_string(&st.totals).unwrap_or_default()])?;
    }
    tx.execute("INSERT OR IGNORE INTO mm_sim_meta(k, v) VALUES ('opt_first_ms', ?1)", params![t.to_string()])?;
    tx.execute("DELETE FROM mm_sim_pts WHERE book=?1 AND t < ?2", params![KEY, t - 30 * 86_400_000])?;
    tx.commit()
}
fn load_state(c: &Connection) -> Option<State> {
    c.query_row("SELECT data FROM mm_sim_state WHERE book=?1", params![KEY], |r| r.get::<_, String>(0)).ok().and_then(|d| serde_json::from_str(&d).ok())
}
fn state_of(r: &Runtime) -> State {
    State { totals: totals(&r.unders), unders: r.unders.iter().map(|u| u.state()).collect(), session_date: r.session_date.clone(), session_pnl0: r.session_pnl0 }
}

/// Today's (ET) session as (open, close) ms, when `now` is within it (or about to be).
fn session_at(now: chrono::DateTime<Utc>) -> Option<(i64, i64)> {
    let cal = crate::calendar::get()?.at(now)?;
    let at = |k: &str| cal[k].as_str().and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok()).map(|t| t.timestamp_millis());
    let (open, close) = (at("open_at")?, at("close_at")?);
    let n = now.timestamp_millis();
    (open - 12 * 3_600_000 <= n && n < close + 3_600_000).then_some((open, close))
}

/// Spot for an underlying from the stock bot's IEX stream (read only): the usable quote's mid, else the last print.
fn spot_of(feed: &Feed, sym: &str, now: chrono::DateTime<Utc>) -> Option<f64> {
    if let Some((b, a)) = feed.quote(sym, now) {
        return Some(0.5 * (b + a));
    }
    feed.trades(&[sym.to_string()], now)[sym]["p"].as_f64().filter(|p| *p > 0.)
}

enum FetchErr {
    RateLimited,
    Auth(u16),
    Other(String),
}
/// One market-data GET. Keys come from the environment on each call and are never logged.
async fn fetch(client: &reqwest::Client, path: &str, q: &[(&str, String)]) -> Result<SnapResp, FetchErr> {
    let (Ok(k), Ok(s)) = (std::env::var("APCA_API_KEY_ID"), std::env::var("APCA_API_SECRET_KEY")) else { return Err(FetchErr::Auth(0)) };
    let r = client.get(format!("{DATA}{path}")).query(q).header("APCA-API-KEY-ID", k).header("APCA-API-SECRET-KEY", s).send().await.map_err(|e| {
        FetchErr::Other(if e.is_timeout() { "timeout".into() } else if e.is_connect() { "connect".into() } else { "network".into() })
    })?;
    let st = r.status().as_u16();
    if st == 429 {
        return Err(FetchErr::RateLimited);
    }
    if st == 401 || st == 403 {
        return Err(FetchErr::Auth(st));
    }
    if !r.status().is_success() {
        return Err(FetchErr::Other(format!("HTTP {st}")));
    }
    let b = r.bytes().await.map_err(|_| FetchErr::Other("body".into()))?;
    serde_json::from_slice(&b).map_err(|_| FetchErr::Other("json".into()))
}

/// Wait for this module's request slot (≥ MIN_GAP_MS since its last request); counts the request.
async fn slot(rt: &Arc<Mutex<Runtime>>) {
    loop {
        let wait = {
            let mut r = lock(rt);
            let now = now_ms();
            let w = r.http.last_req + MIN_GAP_MS - now;
            if w <= 0 {
                r.http.last_req = now;
                r.http.total += 1;
                r.http.times.push_back(now);
                while r.http.times.front().is_some_and(|t| *t < now - 60_000) {
                    r.http.times.pop_front();
                }
                0
            } else {
                w
            }
        };
        if wait <= 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(wait as u64)).await;
    }
}

fn et_date(ms: i64) -> String {
    Utc.timestamp_millis_opt(ms).single().map(|t| t.with_timezone(&chrono_tz::America::New_York).date_naive().to_string()).unwrap_or_default()
}

/// One poll of underlying `i` (discovery first when needed). Network errors are reported, never propagated.
async fn poll(rt: &Arc<Mutex<Runtime>>, client: &reqwest::Client, i: usize, spot: f64) -> Result<(), FetchErr> {
    let now = now_ms();
    let today = et_date(now);
    let (sym, disc, window) = {
        let r = lock(rt);
        let u = &r.unders[i];
        let stale = u.disc_date.as_deref() != Some(today.as_str()) || u.exps.is_empty();
        let left = (spot < u.lo || spot > u.hi) && (now as f64 / 1000. - u.disc_at) > 1800.;
        (u.sym.clone(), stale || left, (u.exps.clone(), u.lo, u.hi))
    };
    let path = format!("/v1beta1/options/snapshots/{sym}");
    let mut snaps: HashMap<String, Snap> = HashMap::new();
    if disc {
        let to = (chrono::NaiveDate::parse_from_str(&today, "%Y-%m-%d").map_err(|_| FetchErr::Other("date".into()))? + chrono::Duration::days(7)).to_string();
        let mut token: Option<String> = None;
        for _ in 0..3 {
            let mut q = vec![("feed", "indicative".to_string()), ("limit", "1000".into()), ("expiration_date_gte", today.clone()), ("expiration_date_lte", to.clone()),
                ("strike_price_gte", format!("{:.2}", spot * 0.94)), ("strike_price_lte", format!("{:.2}", spot * 1.06))];
            if let Some(t) = &token {
                q.push(("page_token", t.clone()));
            }
            slot(rt).await;
            let resp = fetch(client, &path, &q).await?;
            snaps.extend(resp.snapshots);
            token = resp.next_page_token.filter(|t| !t.is_empty());
            if token.is_none() {
                break;
            }
        }
    } else {
        let q = vec![("feed", "indicative".to_string()), ("limit", "1000".into()), ("expiration_date_gte", window.0[0].clone()),
            ("expiration_date_lte", window.0[window.0.len() - 1].clone()), ("strike_price_gte", format!("{:.2}", window.1)), ("strike_price_lte", format!("{:.2}", window.2))];
        slot(rt).await;
        snaps = fetch(client, &path, &q).await?.snapshots;
    }
    let mut r = lock(rt);
    let r = &mut *r;
    let u = &mut r.unders[i];
    let t = now_ms() as f64 / 1000.;
    if disc {
        if !u.discover(&snaps, spot) {
            return Err(FetchErr::Other("no contracts".into()));
        }
        u.disc_date = Some(today);
        u.disc_at = t;
        snaps = u.in_window(snaps);
    }
    u.apply(&snaps, &|d| texp_of(d), t);
    drop(snaps);
    let rng = &mut r.rng;
    // A panic in the simulator must not take the module (or the shared screen) down: skip this poll instead.
    let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| u.step(t, spot, rng))).is_ok();
    if !ok {
        println!("options wholesaler: poll of {sym} panicked; skipped");
    }
    r.last_poll = Some(now_ms());
    Ok(())
}

async fn run(feed: Arc<Feed>, rt: Arc<Mutex<Runtime>>) {
    let db = match db_open() {
        Ok(c) => Some(c),
        Err(e) => {
            println!("options wholesaler: history disabled ({}: {e})", db_path());
            None
        }
    };
    if let Some(c) = &db {
        let first: Option<i64> = c.query_row("SELECT v FROM mm_sim_meta WHERE k='opt_first_ms'", [], |r| r.get::<_, String>(0)).ok().and_then(|v| v.parse().ok());
        let st = load_state(c);
        let mut r = lock(&rt);
        r.first_ms = first;
        if let Some(st) = st {
            for us in &st.unders {
                if let Some(u) = r.unders.iter_mut().find(|u| u.sym == us.sym) {
                    u.restore(us, &|d| texp_of(d));
                }
            }
            (r.session_date, r.session_pnl0) = (st.session_date, st.session_pnl0);
        }
    }
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .connect_timeout(Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("TradingLab research")
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            println!("options wholesaler: no HTTP client ({e}); off");
            return;
        }
    };
    let mut next = [0i64; UNDERLYINGS.len()];
    let mut last_minute = now_ms() / 60_000;
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut logged = 0u64;
    loop {
        tick.tick().await;
        let now = Utc::now();
        let n = now.timestamp_millis();
        let open = {
            let mut r = lock(&rt);
            let session = session_at(now);
            r.session = session;
            let open = session.is_some_and(|(o, c)| n >= o && n < c);
            let today = et_date(n);
            if open && r.session_date.as_deref() != Some(today.as_str()) {
                // A new session: tape volumes restart, discovery runs again, the session P&L starts here.
                for u in r.unders.iter_mut() {
                    for c in u.cs.iter_mut() {
                        (c.vol, c.vol_prev) = (None, None);
                    }
                }
                r.session_pnl0 = totals(&r.unders).pnl;
                r.session_date = Some(today);
            }
            if !open {
                // After the close (or a restart past an expiry): expired contracts settle at intrinsic on the last
                // spot. Idempotent; nothing expires while the market is open.
                let t = n as f64 / 1000.;
                for u in r.unders.iter_mut() {
                    u.settle(t);
                }
            }
            r.market_open = open;
            if !open {
                r.http.status = "idle";
            }
            open
        };
        if open {
            let (blocked, due) = {
                let r = lock(&rt);
                let due = (0..UNDERLYINGS.len()).filter(|&i| next[i] <= n).min_by_key(|&i| next[i]);
                (n < r.http.backoff_until || n < r.http.last_req + MIN_GAP_MS, due)
            };
            if let (false, Some(i)) = (blocked, due) {
                let sym = UNDERLYINGS[i];
                match spot_of(&feed, sym, now) {
                    None => next[i] = n + 5_000, // no live IEX price yet
                    Some(spot) => {
                        let res = poll(&rt, &client, i, spot).await;
                        let mut r = lock(&rt);
                        let h = &mut r.http;
                        let t = now_ms();
                        match res {
                            Ok(()) => {
                                next[i] = t + POLL_MS;
                                (h.fails, h.status) = (0, "ok");
                            }
                            Err(FetchErr::RateLimited) => {
                                h.n429 += 1;
                                h.fails += 1;
                                let wait = (60_000i64 << (h.fails - 1).min(4)).min(900_000);
                                h.backoff_until = t + wait;
                                h.status = "backoff";
                                if h.n429 == 1 || h.n429 % 10 == 0 {
                                    println!("options wholesaler: 429 from Alpaca (shared key); pausing {} s", wait / 1000);
                                }
                            }
                            Err(FetchErr::Auth(code)) => {
                                h.errors += 1;
                                h.backoff_until = t + 3_600_000;
                                h.status = "auth";
                                h.last_error = Some(format!("auth {code}"));
                                println!("options wholesaler: market data refused ({code}); retrying in an hour");
                            }
                            Err(FetchErr::Other(e)) => {
                                h.errors += 1;
                                next[i] = t + 60_000;
                                if logged < 5 || h.errors % 50 == 0 {
                                    println!("options wholesaler: {sym} poll failed ({e})");
                                    logged += 1;
                                }
                                h.last_error = Some(e);
                            }
                        }
                    }
                }
            }
        }
        let minute = now_ms() / 60_000;
        if minute != last_minute {
            let hourly = minute / 60 != last_minute / 60;
            last_minute = minute;
            if let Some(c) = &db {
                let st = state_of(&lock(&rt));
                let t = minute * 60_000;
                if let Err(e) = save_minute(c, t, &st, hourly) {
                    println!("options wholesaler: save failed: {e}");
                }
                let mut r = lock(&rt);
                if r.first_ms.is_none() {
                    r.first_ms = Some(t);
                }
            }
        }
    }
}

/// Start the options wholesaler (day mode). Off with `options_sim = false` in mm.toml.
pub fn start(feed: Arc<Feed>) {
    let on = std::fs::read_to_string("mm.toml")
        .ok()
        .and_then(|t| t.parse::<toml::Table>().ok())
        .map(|t| t.get("options_sim").and_then(|v| v.as_bool()).unwrap_or(true))
        .unwrap_or(false);
    if !on || RT.get().is_some() {
        return;
    }
    let started = Utc::now();
    let rt = Arc::new(Mutex::new(Runtime {
        unders: UNDERLYINGS.iter().map(|u| Under::new(u)).collect(),
        rng: Rng::new((started.timestamp() as u64 % 4_294_967_295) as u32 ^ 0x5eed_0b75),
        started, first_ms: None, market_open: false, session: None, session_date: None, session_pnl0: 0., http: Http { status: "idle", ..Default::default() }, last_poll: None,
    }));
    let _ = RT.set(rt.clone());
    tokio::spawn(run(feed, rt));
    println!("options wholesaler: simulated retail options desk on {} (indicative feed, ≤ 15 req/min, history in {})", UNDERLYINGS.join(" "), db_path());
}

fn start_of_today(c: &Connection) -> Option<OptTotals> {
    let now = Utc::now().with_timezone(&chrono_tz::America::New_York);
    let midnight = now.date_naive().and_hms_opt(0, 0, 0)?.and_local_timezone(chrono_tz::America::New_York).earliest()?.timestamp_millis();
    c.query_row("SELECT data FROM mm_sim_hour WHERE book=?1 AND t<=?2 ORDER BY t DESC LIMIT 1", params![KEY, midnight], |r| r.get::<_, String>(0))
        .ok()
        .and_then(|d| serde_json::from_str(&d).ok())
}

/// The /api/mm/sim/summary entry for `citadel_opt` (None when the module isn't running).
pub fn summary(db: Option<&Connection>) -> Option<Value> {
    let rt = RT.get()?;
    let r = lock(rt);
    let all = totals(&r.unders);
    let today = db.and_then(start_of_today).map(|s| all.minus(&s)).unwrap_or_else(|| all.clone());
    let now = now_ms();
    let first = r.first_ms.unwrap_or_else(|| r.started.timestamp_millis());
    // Sessions behind the all-time sums (for contracts and P&L per day): completed sessions plus today if traded.
    let rows: Vec<(i64, f64)> = db
        .and_then(|c| {
            let mut st = c.prepare("SELECT t, json_extract(data, '$.contracts') FROM mm_sim_hour WHERE book=?1 ORDER BY t").ok()?;
            let v = st.query_map(params![KEY], |x| Ok((x.get::<_, i64>(0)?, x.get::<_, Option<f64>>(1)?.unwrap_or(0.)))).ok()?.filter_map(|x| x.ok()).collect();
            Some(v)
        })
        .unwrap_or_default();
    let today_d = Utc::now().with_timezone(&chrono_tz::America::New_York).date_naive();
    let (done, _, _, _) = crate::wholesale::daily_stats(&rows, today_d);
    let sessions = done as f64 + if today.contracts > 0. { 1. } else { 0. };
    let per_day = |x: f64| (sessions > 0.).then(|| x / sessions);
    let real_day = OCC_ADV * P.retail_share * P.wholesaler_share * P.marketable;
    let ours_day = per_day(all.contracts);
    let k = ours_day.filter(|x| *x > 0.).map(|x| real_day / x);
    let unders: Vec<Value> = r
        .unders
        .iter()
        .map(|u| {
            let (nv, ng) = u.risk();
            let s = u.spot.or(u.s0).unwrap_or(0.);
            let net = u.net_delta();
            let t = u.totals();
            json!({
                "u": u.sym, "spot": u.spot.or(u.s0), "pnl": t.pnl, "contracts": t.contracts, "orders": t.orders,
                "edge_pc": (t.contracts > 0.).then(|| t.ledger.edge / t.contracts), "net_pc": (t.contracts > 0.).then(|| t.pnl / t.contracts),
                "delta_sh": net, "delta_usd": net * s, "vega": nv, "gamma": ng,
                "vega_util": nv.abs() / P.vega_limit, "gamma_util": ng.abs() / P.gamma_limit,
                "ledger_check": u.equity() - t.pnl, "open": u.cs.iter().map(|c| c.pos.abs()).sum::<f64>(), "n": u.cs.len(), "exps": u.exps, "quote_age_s": u.quote_age,
                "atm_iv": u.fits.values().next().map(|f| smile_vol(f, 0., u.cs.iter().find(|c| Some(&c.exp) == u.fits.keys().next()).map(|c| c.t).unwrap_or(1.).max(60. / YEAR))),
            })
        })
        .collect();
    let (dv, dg, dd): (f64, f64, f64) = r.unders.iter().fold((0., 0., 0.), |a, u| {
        let (v, g) = u.risk();
        (a.0 + v, a.1 + g, a.2 + u.net_delta() * u.spot.or(u.s0).unwrap_or(0.))
    });
    let mut fills: Vec<&OFill> = r.unders.iter().flat_map(|u| u.fills.iter()).collect();
    fills.sort_by(|a, b| b.t.cmp(&a.t));
    fills.truncate(40);
    let ages: Vec<f64> = r.unders.iter().filter_map(|u| u.quote_age).collect();
    let h = &r.http;
    Some(json!({
        "name": NAME, "since": iso(first), "feed": "indicative",
        "all": all.view(), "today": today.view(),
        "pace_day": per_day(all.pnl), "contracts_day": ours_day, "sessions": sessions,
        "live": {
            "market_open": r.market_open, "session": r.session.map(|(o, c)| json!({"open": iso(o), "close": iso(c)})),
            "session_pnl": all.pnl - if r.market_open || r.session_date.as_deref() == Some(et_date(now).as_str()) { r.session_pnl0 } else { all.pnl },
            "last_poll": r.last_poll.and_then(iso), "quote_age_s": if ages.is_empty() { None } else { Some(ages.iter().sum::<f64>() / ages.len() as f64) },
            "req_min": h.times.iter().filter(|t| **t >= now - 60_000).count(), "req_cap": 60_000 / MIN_GAP_MS, "requests": h.total, "errors": h.errors, "n429": h.n429,
            "backoff_s": ((h.backoff_until - now).max(0) as f64 / 1000.), "status": h.status, "last_error": h.last_error,
            "mem_kb": r.unders.iter().map(|u| u.mem_bytes()).sum::<usize>() as f64 / 1024., "poll_s": POLL_MS / 1000,
        },
        "risk": {"delta_usd": dd, "vega": dv, "gamma": dg, "vega_limit": P.vega_limit, "gamma_limit": P.gamma_limit},
        "unders": unders,
        "real": {"real_contracts_day": real_day, "k": k, "pnl_day": k.and_then(|k| per_day(all.pnl).map(|p| p * k)), "src": OCC_SRC, "occ_adv": OCC_ADV},
        "fills": fills,
    }))
}

/// The live cumulative P&L (the history endpoint's last point).
pub fn live_pnl() -> Option<f64> {
    Some(totals(&lock(RT.get()?).unders).pnl)
}

// ================================================================================================================
// Tests (Python reference values: tests/fixtures/options_golden.json, from `options_wholesale.py golden`)
// ================================================================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn golden() -> Value {
        serde_json::from_str(include_str!("../tests/fixtures/options_golden.json")).unwrap()
    }
    fn near(what: &str, a: f64, b: f64, tol: f64) {
        assert!((a - b).abs() <= tol * (1. + b.abs()), "{what}: rust {a} vs python {b}");
    }
    fn fx(v: &Value) -> f64 {
        v.as_f64().unwrap_or(f64::NAN)
    }

    #[test]
    fn options_erfc_matches_libm_and_python() {
        for p in golden()["erfc"].as_array().unwrap() {
            near("erfc", erfc(fx(&p[0])), fx(&p[1]), 1e-14);
        }
        near("ncdf(0)", ncdf(0.), 0.5, 2e-7);
        near("ncdf(1.96)", ncdf(1.96), 0.9750021048517795, 2e-7);
    }

    #[test]
    fn options_black_atm_parity_and_intrinsic() {
        // ATM Black-76, df = 1: F (2 N(σ√T/2) − 1) = 100 (2 N(0.1) − 1) = 7.965567...
        near("atm", black(100., 100., 1., 0.2, 1., true), 7.9655674554, 1e-6);
        let (f, t, s, df) = (103., 0.3, 0.35, 0.98);
        for k in [90., 100., 110.] {
            near("parity", black(f, k, t, s, df, true) - black(f, k, t, s, df, false), df * (f - k), 1e-6);
        }
        assert_eq!(black(105., 100., 0., 0.3, 1., true), 5.);
        assert_eq!(black(105., 110., 0., 0.3, 1., false), 5.);
    }

    #[test]
    fn options_greeks_match_finite_differences() {
        let (s, b, t, sig, r): (f64, f64, f64, f64, f64) = (100., 0.01, 0.25, 0.3, 0.04);
        let df = (-r * t).exp();
        let v = |s_: f64, t_: f64, sg: f64, k: f64, call: bool| black(s_ * (b * t_).exp(), k, t_, sg, (-r * t_).exp(), call);
        for k in [90., 100., 115.] {
            for call in [true, false] {
                let g = greeks(s, s * (b * t).exp(), k, t, sig, df, call);
                let h = 1e-3;
                near("delta", g.delta, (v(s + h, t, sig, k, call) - v(s - h, t, sig, k, call)) / (2. * h), 1e-5);
                near("gamma", g.gamma, (v(s + h, t, sig, k, call) - 2. * v(s, t, sig, k, call) + v(s - h, t, sig, k, call)) / (h * h), 1e-3);
                near("vega", g.vega, (v(s, t, sig + 1e-4, k, call) - v(s, t, sig - 1e-4, k, call)) / 2e-4, 1e-4);
                near("theta", g.theta, -(v(s, t + 1e-5, sig, k, call) - v(s, t - 1e-5, sig, k, call)) / 2e-5, 1e-3);
            }
        }
    }

    #[test]
    fn options_iv_roundtrip_and_bounds() {
        let (f, t, df) = (250., 5. / 365., 0.999);
        for (k, sg) in [(200., 0.6), (230., 0.45), (245., 0.35), (250., 0.3), (255., 0.28), (270., 0.3), (300., 0.5)] {
            for call in [true, false] {
                near("iv", implied_vol(black(f, k, t, sg, df, call), f, k, t, df, call), sg, 1e-6);
            }
        }
        for px in [0., 1e6, 4.] {
            assert!(implied_vol(px, 100., 95., 0.1, 1., true).is_nan());
        }
    }

    #[test]
    fn options_pricing_matches_python() {
        let mut worst = 0f64;
        for row in golden()["pricing"].as_array().unwrap() {
            let a: Vec<f64> = row.as_array().unwrap().iter().map(fx).collect();
            let call = row[5].as_bool().unwrap();
            let (f, k, t, sg, df, s) = (a[0], a[1], a[2], a[3], a[4], a[6]);
            let px = black(f, k, t, sg, df, call);
            let g = greeks(s, f, k, t, sg, df, call);
            for (n, x, y) in [("px", px, a[7]), ("delta", g.delta, a[8]), ("gamma", g.gamma, a[9]), ("vega", g.vega, a[10]), ("theta", g.theta, a[11])] {
                near(&format!("{n} {row}"), x, y, 1e-9);
                worst = worst.max((x - y).abs() / (1. + y.abs()));
            }
            let iv = implied_vol(px, f, k, t, df, call);
            match row[12].as_f64() {
                Some(py) => near(&format!("iv {row}"), iv, py, 1e-9),
                None => assert!(iv.is_nan(), "iv {row}: rust {iv}, python NaN"),
            }
        }
        println!("pricing: worst relative gap vs Python {worst:e}");
    }

    #[test]
    fn options_smile_fit_matches_python_and_recovers_quadratic() {
        let k: Vec<f64> = (0..15).map(|i| -0.1 + 0.2 * i as f64 / 14.).collect();
        let t = 0.05;
        let w: Vec<f64> = k.iter().map(|k| (0.04 - 0.1 * k + 0.5 * k * k) * t).collect();
        let f = fit_smile(&k, &w, &vec![1.; 15], None, 0.).unwrap();
        for (a, b) in f.coef.iter().zip([0.04 * t, -0.1 * t, 0.5 * t]) {
            near("coef", *a, b, 1e-8); // the 1e-12·trace ridge biases c by ~2e-9, in the Python too
        }
        near("atm vol", smile_vol(&f, 0., t), 0.2, 1e-9);
        let g = golden();
        let s = &g["smile"];
        let v = |k: &str| s[k].as_array().unwrap().iter().map(fx).collect::<Vec<_>>();
        let sm = |x: &Value| Smile { coef: [fx(&x["coef"][0]), fx(&x["coef"][1]), fx(&x["coef"][2])], lo: fx(&x["lo"]), hi: fx(&x["hi"]) };
        let (kk, ww, w2, wt) = (v("k"), v("w"), v("w2"), v("wt"));
        let f1 = fit_smile(&kk, &ww, &wt, None, 0.).unwrap();
        let p1 = sm(&s["fit"]);
        for i in 0..3 {
            near("fit", f1.coef[i], p1.coef[i], 1e-8);
        }
        assert_eq!((f1.lo, f1.hi), (p1.lo, p1.hi));
        let f2 = fit_smile(&kk, &w2, &wt, Some(&f1), 0.3).unwrap();
        let p2 = sm(&s["fit_prior"]);
        for i in 0..3 {
            near("fit_prior", f2.coef[i], p2.coef[i], 1e-8);
        }
        let f3 = fit_smile(&kk, &v("concave_w"), &wt, None, 0.).unwrap();
        let p3 = sm(&s["fit_concave"]);
        assert_eq!(f3.coef[2], 0.);
        for i in 0..2 {
            near("fit_concave", f3.coef[i], p3.coef[i], 1e-8);
        }
        for (x, py) in [-0.2, -0.05, 0., 0.03, 0.3].iter().zip(v("vol")) {
            near("smile_vol", smile_vol(&p1, *x, fx(&s["T"])), py, 1e-12);
        }
        assert!(fit_smile(&kk[..3], &ww[..3], &wt[..3], None, 0.).is_none(), "too few points and no prior");
    }

    #[test]
    fn options_auction_rules_match_python() {
        for c in golden()["auction"].as_array().unwrap() {
            let a: Vec<f64> = c.as_array().unwrap().iter().map(fx).collect();
            let mut used = false;
            let u = a[8];
            let (route, px, share) = auction(&mut || { used = true; u }, a[0], a[1], a[2], a[3], a[4], a[5], c[6].as_bool().unwrap(), a[7]);
            let want = &c[9];
            assert_eq!(route.name(), want[0].as_str().unwrap(), "{c}");
            match want[1].as_f64() {
                Some(p) => near(&format!("px {c}"), px.unwrap(), p, 1e-12),
                None => assert!(px.is_none()),
            }
            near("share", share, fx(&want[2]), 0.);
            let _ = used;
        }
        // Stops are inside the NBBO, on the penny grid, never through theo.
        let mut r = Rng::new(3);
        for _ in 0..200 {
            let (route, px, _) = auction(&mut || r.next(), -1., 2.0, 2.1, 2.04, 0.05, 0., false, 5.);
            assert!(matches!(route, Route::Auction | Route::Lost));
            if let Some(p) = px {
                assert!((2.0 - 1e-9..=2.04 + 1e-9).contains(&p));
                assert!(((p * 100.).round() - p * 100.).abs() < 1e-6);
            }
        }
    }

    #[test]
    fn options_attribution_sums_to_value_change() {
        let mut u = Under::new("SPY");
        let mut c = Contract::new("SPY270115C00101000", 0.).unwrap();
        let (s0, s1, k, t0, t1) = (100., 100.8, 101., 3. / 365., 3. / 365. - 60. / YEAR);
        let (sg0, sg1) = (0.3, 0.31);
        c.pos = -5.;
        c.theo0 = black(s0, k, t0, sg0, 1., true);
        c.sig0 = sg0;
        c.g0 = greeks(s0, s0, k, t0, sg0, 1., true);
        (c.f, c.t, c.df, c.sig) = (s1, t1, 1., sg1);
        c.theo = black(s1, k, t1, sg1, 1., true);
        u.cs.push(c);
        u.s0 = Some(s0);
        u.mark(s1);
        let total = -5. * 100. * (u.cs[0].theo - u.cs[0].theo0);
        let l = &u.ledger;
        near("sum", l.theta + l.vega + l.opt_delta + l.gamma + l.residual, total, 1e-9);
        assert!(l.theta > 0. && l.vega < 0., "short option: earns theta, loses on vol up");
        assert!(l.residual.abs() < 0.05 * total.abs());
        // A fill: edge, PFOF and fees, and cash + position at theo = the ledger.
        let mut u = Under::new("SPY");
        u.cs.push(Contract::new("SPY270115C00100000", 0.).unwrap());
        u.cs[0].theo0 = 2.0;
        u.fill(0, -10., 2.05, 2.0, 0.07, None);
        near("edge", u.ledger.edge, 50., 1e-12);
        near("pfof", u.ledger.pfof, -10. * P.pfof, 1e-12);
        near("fees", u.ledger.fees, -10. * (0.07 + P.occ + P.orf + P.taf + P.sec_fee * 205.), 1e-12);
        u.s0 = Some(100.);
        near("equity", u.equity(), u.ledger.total(), 1e-9);
    }

    /// Replays the golden snapshot pipeline: forward, smile fits, theo and greeks, fixed fills, hedge and mark.
    #[test]
    fn options_pipeline_matches_python() {
        let g = golden();
        let p = &g["pipeline"];
        let texp: HashMap<String, f64> = p["texp"].as_object().unwrap().iter().map(|(k, v)| (k.clone(), fx(v))).collect();
        let tx = |d: &str| texp.get(d).copied();
        let mut u = Under::new("SPY");
        for (i, poll) in p["polls"].as_array().unwrap().iter().enumerate() {
            let snaps: HashMap<String, Snap> = serde_json::from_value(p["snapshots"][i].clone()).unwrap();
            let (t, s) = (fx(&poll["t"]), fx(&poll["spot"]));
            u.apply(&snaps, &tx, t);
            u.price(t, s);
            let syms: Vec<&str> = poll["symbols"].as_array().unwrap().iter().map(|x| x.as_str().unwrap()).collect();
            assert_eq!(u.cs.iter().map(|c| c.sym.as_str()).collect::<Vec<_>>(), syms);
            for (j, c) in u.cs.iter().enumerate() {
                for (n, x) in [("F", c.f), ("theo", c.theo), ("sig", c.sig), ("delta", c.g.delta), ("gamma", c.g.gamma), ("vega", c.g.vega), ("theta", c.g.theta)] {
                    match poll[n][j].as_f64() {
                        Some(py) => near(&format!("poll {i} {} {n}", c.sym), x, py, 1e-7),
                        None => assert!(x.is_nan(), "poll {i} {} {n}: rust {x}, python NaN", c.sym),
                    }
                }
            }
            for (e, f) in poll["fits"].as_object().unwrap() {
                let mine = &u.fits[e];
                for k in 0..3 {
                    near(&format!("fit {e}"), mine.coef[k], fx(&f["coef"][k]), 1e-7);
                }
            }
            u.mark(s);
            if i == 0 {
                for fl in p["fills"].as_array().unwrap() {
                    let (c, q) = (fl[0].as_u64().unwrap() as usize, fx(&fl[1]));
                    let px = if q < 0. { u.cs[c].ask } else { u.cs[c].bid };
                    let theo = u.cs[c].theo;
                    u.fill(c, q, px, theo, P.exch_fee, (c as u64 == p["pfof_double"].as_u64().unwrap()).then_some(q.abs() * 2.));
                }
            }
            let net = u.hedge(s);
            near(&format!("net delta {i}"), net, fx(&poll["net_delta"]), 1e-7);
            u.save_prev(s);
            for (k, v) in poll["pnl"].as_object().unwrap() {
                let mine = serde_json::to_value(&u.ledger).unwrap()[k].as_f64().unwrap();
                near(&format!("poll {i} ledger {k}"), mine, fx(v), 1e-7);
            }
            near("cash", u.cash, fx(&poll["cash"]), 1e-9);
            near("stock", u.stock, fx(&poll["stock"]), 0.);
        }
        near("equity", u.equity(), fx(&p["equity"]), 1e-7);
        near("equity = ledger", u.equity(), u.ledger.total(), 1e-9);
    }

    fn fixture_run(seed: u32) -> (Under, Rng) {
        let g = golden();
        let p = &g["pipeline"];
        let texp: HashMap<String, f64> = p["texp"].as_object().unwrap().iter().map(|(k, v)| (k.clone(), fx(v))).collect();
        let tx = |d: &str| texp.get(d).copied();
        let mut u = Under::new("SPY");
        let mut r = Rng::new(seed);
        // Three polls: the two fixture snapshots, then the second again with 5x the volume increment.
        for (i, poll) in p["polls"].as_array().unwrap().iter().enumerate() {
            let snaps: HashMap<String, Snap> = serde_json::from_value(p["snapshots"][i].clone()).unwrap();
            u.apply(&snaps, &tx, fx(&poll["t"]));
            u.step(fx(&poll["t"]), fx(&poll["spot"]), &mut r);
        }
        let mut snaps: HashMap<String, Snap> = serde_json::from_value(p["snapshots"][1].clone()).unwrap();
        for s in snaps.values_mut() {
            if let Some(d) = s.d.as_mut() {
                d.v += 2000.;
            }
        }
        let t = fx(&p["polls"][1]["t"]) + 30.;
        u.apply(&snaps, &tx, t);
        u.step(t, 660.9, &mut r);
        (u, r)
    }

    #[test]
    fn options_determinism_on_snapshot_fixture() {
        let (a, _) = fixture_run(11);
        let (b, _) = fixture_run(11);
        let (c, _) = fixture_run(12);
        assert!(a.orders > 50., "orders {}", a.orders);
        assert!(a.contracts > 0.);
        assert_eq!(a.ledger, b.ledger, "same seed, same snapshots → same ledger");
        assert_eq!((a.orders, a.contracts, &a.routes), (b.orders, b.contracts, &b.routes));
        assert_ne!(a.ledger, c.ledger, "another seed draws other orders");
        near("equity = ledger", a.equity(), a.ledger.total(), 1e-9);
        assert!(a.net_delta().abs() <= P.hedge_min_shares + 1e-9, "hedged within the band");
        let r = &a.routes;
        assert!(r.auction + r.lit > 0. && r.improved <= r.auction);
        // The close: expiring contracts settle at intrinsic; the identity still holds and they're gone.
        let mut a = a;
        let t = fx(&golden()["pipeline"]["texp"]["2027-01-15"]);
        a.settle(t);
        assert!(a.cs.iter().all(|c| c.exp != "2027-01-15"));
        near("equity after settle", a.equity(), a.ledger.total(), 1e-9);
    }

    #[test]
    fn options_state_round_trip_and_memory() {
        let (a, _) = fixture_run(5);
        let st = a.state();
        let js = serde_json::to_string(&st).unwrap();
        let back: UnderState = serde_json::from_str(&js).unwrap();
        let g = golden();
        let texp: HashMap<String, f64> = g["pipeline"]["texp"].as_object().unwrap().iter().map(|(k, v)| (k.clone(), fx(v))).collect();
        let mut b = Under::new("SPY");
        b.restore(&back, &|d| texp.get(d).copied());
        // (serde_json's default float parser may differ from the written value in the last bit)
        for (x, y) in b.ledger.arr().iter().zip(a.ledger.arr()) {
            near("restored ledger", *x, y, 1e-12);
        }
        assert_eq!(b.cs.len(), a.cs.iter().filter(|c| c.pos != 0.).count());
        near("restored equity", b.equity(), a.equity(), 1e-9);
        // Memory: this run's 84 contracts; five underlyings at this size stay far under the 2MB budget.
        let mem = a.mem_bytes();
        println!("one underlying: {} contracts, ~{} KB; persisted state {} KB", a.cs.len(), mem / 1024, js.len() / 1024);
        assert!(mem * 5 < 512 * 1024, "{mem} bytes per underlying");
    }

    /// Real data, read only, a handful of requests 4 s apart (keys from .env, never printed):
    /// `cargo test --release options_live_probe -- --ignored --nocapture`. Discovery + one poll for SPY and TSLA.
    #[tokio::test]
    #[ignore]
    async fn options_live_probe() {
        for d in [".", "..", "../..", "../../.."] {
            if dotenvy::from_path(std::path::Path::new(d).join(".env")).is_ok() {
                break;
            }
        }
        let client = reqwest::Client::builder().timeout(Duration::from_secs(20)).user_agent("TradingLab research").build().unwrap();
        let (k, s) = (std::env::var("APCA_API_KEY_ID").unwrap(), std::env::var("APCA_API_SECRET_KEY").unwrap());
        let mut r = Rng::new(1);
        for sym in ["SPY", "TSLA"] {
            let last: Value = client.get(format!("{DATA}/v2/stocks/trades/latest")).query(&[("symbols", sym), ("feed", "iex")])
                .header("APCA-API-KEY-ID", &k).header("APCA-API-SECRET-KEY", &s).send().await.unwrap().json().await.unwrap();
            let spot = last["trades"][sym]["p"].as_f64().unwrap();
            tokio::time::sleep(Duration::from_millis(MIN_GAP_MS as u64)).await;
            let today = et_date(now_ms());
            let to = (chrono::NaiveDate::parse_from_str(&today, "%Y-%m-%d").unwrap() + chrono::Duration::days(7)).to_string();
            let q = vec![("feed", "indicative".to_string()), ("limit", "1000".into()), ("expiration_date_gte", today), ("expiration_date_lte", to),
                ("strike_price_gte", format!("{:.2}", spot * 0.94)), ("strike_price_lte", format!("{:.2}", spot * 1.06))];
            let t0 = std::time::Instant::now();
            let Ok(d) = fetch(&client, &format!("/v1beta1/options/snapshots/{sym}"), &q).await else { panic!("discovery failed") };
            println!("{sym}: spot {spot}, discovery {} contracts in {:?}, more pages: {}", d.snapshots.len(), t0.elapsed(), d.next_page_token.is_some());
            let mut u = Under::new(sym);
            assert!(u.discover(&d.snapshots, spot));
            let w = u.in_window(d.snapshots);
            println!("  window {:?} strikes {}..{}: {} contracts", u.exps, u.lo, u.hi, w.len());
            tokio::time::sleep(Duration::from_millis(MIN_GAP_MS as u64)).await;
            let q = vec![("feed", "indicative".to_string()), ("limit", "1000".into()), ("expiration_date_gte", u.exps[0].clone()),
                ("expiration_date_lte", u.exps[u.exps.len() - 1].clone()), ("strike_price_gte", format!("{:.2}", u.lo)), ("strike_price_lte", format!("{:.2}", u.hi))];
            let Ok(p) = fetch(&client, &format!("/v1beta1/options/snapshots/{sym}"), &q).await else { panic!("poll failed") };
            let now = now_ms() as f64 / 1000.;
            u.apply(&p.snapshots, &|d| texp_of(d), now);
            let t1 = std::time::Instant::now();
            u.step(now, spot, &mut r);
            println!("  poll {} contracts, step {:?}, median quote age {:.0} s, fits {:?}", p.snapshots.len(), t1.elapsed(), u.quote_age.unwrap_or(f64::NAN),
                u.fits.iter().map(|(e, f)| (e.clone(), (smile_vol(f, 0., u.cs.iter().find(|c| &c.exp == e).unwrap().t.max(60. / YEAR)) * 1000.).round() / 10.)).collect::<Vec<_>>());
            let atm = u.cs.iter().filter(|c| c.theo.is_finite() && c.mid.is_finite()).min_by(|a, b| (a.k - spot).abs().partial_cmp(&(b.k - spot).abs()).unwrap()).unwrap();
            println!("  ATM {}: bid {} ask {} theo {:.3} iv {:.3} Δ {:.2}; mem {} KB", atm.sym, atm.bid, atm.ask, atm.theo, atm.sig, atm.g.delta, u.mem_bytes() / 1024);
            tokio::time::sleep(Duration::from_millis(MIN_GAP_MS as u64)).await;
        }
    }

    /// The summary JSON the screen reads, from the fixture run (for UI work without a market):
    /// `OPT_SUMMARY_OUT=/tmp/s.json cargo test --release options_summary_dump -- --ignored`.
    #[test]
    #[ignore]
    fn options_summary_dump() {
        let mut unders: Vec<Under> = UNDERLYINGS.iter().map(|u| Under::new(u)).collect();
        unders[0] = fixture_run(7).0;
        let rt = Arc::new(Mutex::new(Runtime {
            unders, rng: Rng::new(1), started: Utc::now(), first_ms: Some(now_ms() - 3 * 86_400_000), market_open: true, session: None,
            session_date: Some(et_date(now_ms())), session_pnl0: 0., http: Http { status: "ok", total: 42, ..Default::default() }, last_poll: Some(now_ms()),
        }));
        let _ = RT.set(rt);
        let v = summary(None).unwrap();
        std::fs::write(std::env::var("OPT_SUMMARY_OUT").unwrap(), v.to_string()).unwrap();
    }

    #[test]
    fn options_occ_symbols_parse() {
        assert_eq!(parse_occ("SPY261016C00780000"), Some(("SPY".into(), "2026-10-16".into(), true, 780.)));
        assert_eq!(parse_occ("TSLA261016P00432500"), Some(("TSLA".into(), "2026-10-16".into(), false, 432.5)));
        assert_eq!(parse_occ("bad"), None);
    }

    #[test]
    fn options_discovery_keeps_two_expiries_and_ten_strikes_each_side() {
        let mut snaps = HashMap::new();
        for e in ["261014", "261015", "261016"] {
            for k in 600..720 {
                snaps.insert(format!("SPY{e}C{:08}", k * 1000), Snap::default());
            }
        }
        let mut u = Under::new("SPY");
        assert!(u.discover(&snaps, 660.4));
        assert_eq!(u.exps, vec!["2026-10-14", "2026-10-15"]);
        assert_eq!((u.lo, u.hi), (651., 670.));
        assert_eq!(u.in_window(snaps).len(), 2 * 20);
    }
}
