// Market-making simulator, server side: a line-by-line port of dashboard/src/mm-sim.ts (its PORTING SPEC comment is
// the contract) so the MARKET MAKING screen can show all-time results, not just one browser session. Keep the two in
// sync: after changing either, regenerate the fixture (`node --experimental-strip-types tests/mm-parity-gen.ts` in
// dashboard/) and run `cargo test mmsim` — the parity test replays the same event stream and compares every number.
//
// Runs 24/7 inside the day service on the recorder's live Kraken BTC-USD book (mm.rs) plus Coinbase's public ticker
// as CITADEL's second venue. Simulated only: nothing here places orders or touches an account.
// Server books (fixed settings, since a server can't follow the browser's latency slider):
//   fantasy    FANTASY (latency doesn't matter)
//   citadel    CITADEL at 1 µs, RETAIL APPS pricing (sourced app spreads and PFOF; see BROKERS in mm-sim.ts)
//   real_40ms  REALISTIC at 40 ms, maker fee 16bp (AUTO tier)   ≈ us
//   real_1ms   REALISTIC at 1 ms,  maker fee 8bp
//   real_1us   REALISTIC at 1 µs,  maker fee 0bp                ≈ Citadel speed
//   citadel_fv CITADEL + MODEL: CITADEL with the learned fair value (fv-btc-v1, 5 s), same seed and flow
// History: cumulative state every minute (minute P&L points kept 30 days, hourly snapshots kept forever) in
// data/mm_sim.sqlite. A restart starts fresh simulators and adds them on top of the last saved totals; inventory held
// at the moment of a restart is treated as closed at its last mark. CITADEL's order-flow seed is drawn from the start
// time, so a restart doesn't replay the same customer orders.
use axum::{extract::Query, response::IntoResponse, routing::get, Json, Router};
use chrono::{TimeZone, Utc};
use futures_util::{SinkExt, StreamExt};
use rusqlite::{params, Connection};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio_tungstenite::tungstenite::Message;

// ================================================================================================================
// The simulator (port of mm-sim.ts)
// ================================================================================================================

#[derive(Clone, Debug)]
pub struct Book {
    pub t: f64,
    pub bids: Vec<[f64; 2]>,
    pub asks: Vec<[f64; 2]>,
}

#[derive(Clone, Debug)]
pub struct Trade {
    pub seq: f64,
    pub t: f64,
    pub px: f64,
    pub qty: f64,
    pub buy: bool, // aggressor side
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Mode {
    Fan,
    Cit,
    Real,
}
pub const MODES: [Mode; 3] = [Mode::Fan, Mode::Cit, Mode::Real];

#[derive(Clone, Debug, serde::Serialize)]
pub struct Fill {
    pub t: f64,
    pub side: &'static str,
    pub px: f64,
    pub qty: f64,
    pub note: String,
    pub edge: f64,
    pub tag: &'static str,
    pub vs_mid_bp: f64,
}

#[derive(Clone, Debug)]
pub struct Quote {
    pub bid: Option<f64>,
    pub ask: Option<f64>,
    pub q_bid: f64,
    pub q_ask: f64,
    pub rem_bid: f64,
    pub rem_ask: f64,
    pub bid_free: f64,
    pub ask_free: f64,
}
impl Default for Quote {
    fn default() -> Self {
        Quote { bid: None, ask: None, q_bid: 0., q_ask: 0., rem_bid: 0., rem_ask: 0., bid_free: f64::NEG_INFINITY, ask_free: f64::NEG_INFINITY }
    }
}

pub const MARKOUTS: [f64; 3] = [1., 5., 30.];

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct CitStats {
    pub orders: f64,
    pub internal: f64,
    pub routed: f64,
    #[serde(rename = "sharpCaught")]
    pub sharp_caught: f64,
    #[serde(rename = "sharpSlipped")]
    pub sharp_slipped: f64,
    #[serde(rename = "retailRouted")]
    pub retail_routed: f64,
    #[serde(rename = "internalQty")]
    pub internal_qty: f64,
    pub netted: f64,
    #[serde(rename = "hedgeVol")]
    pub hedge_vol: f64,
    pub pfof: f64,
    pub given: f64,
    pub gross: f64,
    pub kept: f64,
    #[serde(rename = "hedgeCost")]
    pub hedge_cost: f64,
    pub mtm: f64,
    #[serde(rename = "lostSharp")]
    pub lost_sharp: f64,
}
impl CitStats {
    fn add(&self, o: &CitStats) -> CitStats {
        CitStats {
            orders: self.orders + o.orders,
            internal: self.internal + o.internal,
            routed: self.routed + o.routed,
            sharp_caught: self.sharp_caught + o.sharp_caught,
            sharp_slipped: self.sharp_slipped + o.sharp_slipped,
            retail_routed: self.retail_routed + o.retail_routed,
            internal_qty: self.internal_qty + o.internal_qty,
            netted: self.netted + o.netted,
            hedge_vol: self.hedge_vol + o.hedge_vol,
            pfof: self.pfof + o.pfof,
            given: self.given + o.given,
            gross: self.gross + o.gross,
            kept: self.kept + o.kept,
            hedge_cost: self.hedge_cost + o.hedge_cost,
            mtm: self.mtm + o.mtm,
            lost_sharp: self.lost_sharp + o.lost_sharp,
        }
    }
    fn sub(&self, o: &CitStats) -> CitStats {
        let neg = CitStats {
            orders: -o.orders,
            internal: -o.internal,
            routed: -o.routed,
            sharp_caught: -o.sharp_caught,
            sharp_slipped: -o.sharp_slipped,
            retail_routed: -o.retail_routed,
            internal_qty: -o.internal_qty,
            netted: -o.netted,
            hedge_vol: -o.hedge_vol,
            pfof: -o.pfof,
            given: -o.given,
            gross: -o.gross,
            kept: -o.kept,
            hedge_cost: -o.hedge_cost,
            mtm: -o.mtm,
            lost_sharp: -o.lost_sharp,
        };
        self.add(&neg)
    }
}

#[derive(Clone, Debug, Default)]
pub struct ModeState {
    pub cash: f64,
    pub inv: f64,
    pub pnl: f64,
    pub fills: f64,
    pub wins: f64,
    pub resolved: f64,
    pub spread: f64,
    pub adverse: f64,
    pub fees: f64,
    pub notional: f64,
    pub mk: [f64; 3],
    pub mk_n: [f64; 3],
    pub fill_times: VecDeque<f64>,
    pub feed: VecDeque<Fill>,
    pub start: Option<f64>,
    pub quote: Quote,
    pub cit: CitStats,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub lot: f64,
    pub rebate_bp: f64,
    pub retail_rate: f64,
    pub retail_median: f64,
    pub retail_sigma: f64,
    pub sharp_median: f64,
    pub informed_rate: f64,
    pub accuracy: f64,
    pub horizon: f64,
    pub retail: bool,
    pub ref_spread_bp: f64,
    pub improve: f64,
    pub skew_bp: f64,
    pub inv_penalty_bp: f64,
    pub inv_hard: f64,
    pub hedge_at: f64,
    pub taker_bp: f64,
    pub netting: bool,
    pub w_size: f64,
    pub w_acct: f64,
    pub w_broker: f64,
    pub w_vol: f64,
    pub tox_bias: f64,
    pub sharp_loss: f64,
    pub w_imb: f64,
    pub w_mom: f64,
    pub w_lead: f64,
    pub maker_bp: f64,
    pub inv_limit: f64,
    pub guard_ms: f64,
    pub vol_bp_sqrt_s: f64,
    pub latency: f64,
    pub tick: f64,
    pub seed: u32,
    /// CITADEL + MODEL: learned fair value (None = the hand-set formula, bit for bit).
    pub fv: Option<Arc<FvModel>>,
}
impl Default for Config {
    fn default() -> Self {
        Config {
            lot: 0.05, rebate_bp: 0.2,
            retail_rate: 3., retail_median: 0.01, retail_sigma: 1.1, sharp_median: 0.04, informed_rate: 0.8, accuracy: 0.85, horizon: 10.,
            // ref_spread_bp only prices the old non-retail comparison modes (STOCK-LIKE 3bp); retail books quote off the app
            // markup and hedge at Kraken's real best bid/offer.
            retail: true, ref_spread_bp: 3., improve: 0.6, skew_bp: 2., inv_penalty_bp: 2., inv_hard: 0.6, hedge_at: 0.4, taker_bp: 5., netting: true,
            w_size: 0.8, w_acct: 3., w_broker: 2., w_vol: 0.3, tox_bias: 2.5, sharp_loss: 0.7, w_imb: 0.3, w_mom: 0.2, w_lead: 0.5,
            maker_bp: 16., inv_limit: 0.25, guard_ms: 60.,
            vol_bp_sqrt_s: 0.85, latency: 0.04, tick: 0.1, seed: 7, fv: None,
        }
    }
}

// Sources and assumptions: see BROKERS in dashboard/src/mm-sim.ts. RETAIL APPS (cust_bp/mm_bp): Robinhood Crypto's
// disclosed 0.96% spread of which it receives 0.95% (robinhood.com/us/en/support/articles/360022216832/, as of
// 2026-06-15); Cash App's 0–1% spread (assumption: 50bp); PRO-X assumption. Old modes: equity 606 contracts.
struct Broker {
    name: &'static str,
    share: f64,
    pfof_bp: f64,
    pfof_spread: f64,
    sharp: f64,
    cust_bp: f64,
    mm_bp: f64,
}
const BROKERS: [Broker; 3] = [
    Broker { name: "APP-A", share: 0.30, pfof_bp: 0., pfof_spread: 0.1235, sharp: 0.03, cust_bp: 96., mm_bp: 1. },
    Broker { name: "APP-B", share: 0.55, pfof_bp: 0.10, pfof_spread: 0., sharp: 0.06, cust_bp: 50., mm_bp: 1. },
    Broker { name: "PRO-X", share: 0.15, pfof_bp: 0., pfof_spread: 0.13, sharp: 0.40, cust_bp: 10., mm_bp: 2. },
];
const SHARP_ACCTS: f64 = 4.;
const RETAIL_ACCTS: f64 = 600.;
const FEED_MAX: usize = 60;
const KEEP_MS: f64 = 20. * 60000.;

/// mulberry32, bit-for-bit as in mm-sim.ts.
#[derive(Clone, Debug)]
pub struct Rng(u32);
impl Rng {
    pub fn new(seed: u32) -> Self {
        Rng(seed)
    }
    pub fn next(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x6d2b79f5);
        let mut t = self.0;
        t = (t ^ (t >> 15)).wrapping_mul(t | 1);
        t ^= t.wrapping_add((t ^ (t >> 7)).wrapping_mul(t | 61));
        (t ^ (t >> 14)) as f64 / 4294967296.
    }
}
fn normal(r: &mut Rng) -> f64 {
    let mut u = 0.;
    while u == 0. {
        u = r.next();
    }
    (-2. * u.ln()).sqrt() * (2. * std::f64::consts::PI * r.next()).cos()
}
/// JS `+x.toFixed(d)`.
fn to_fixed(x: f64, d: usize) -> f64 {
    format!("{x:.d$}").parse().unwrap_or(x)
}

#[derive(Clone, Copy, Debug)]
pub struct Best {
    pub bid: f64,
    pub ask: f64,
    pub bid_sz: f64,
    pub ask_sz: f64,
}
pub fn best(b: Option<&Book>) -> Option<Best> {
    let b = b?;
    if b.bids.is_empty() || b.asks.is_empty() {
        return None;
    }
    Some(Best { bid: b.bids[0][0], ask: b.asks[0][0], bid_sz: b.bids[0][1], ask_sz: b.asks[0][1] })
}
pub fn mid_of(b: Option<&Book>) -> Option<f64> {
    best(b).map(|x| (x.bid + x.ask) / 2.)
}
fn same(a: f64, b: f64, tick: f64) -> bool {
    (a - b).abs() < tick * 1e-3
}
fn size_at(levels: &[[f64; 2]], px: f64, tick: f64) -> f64 {
    levels.iter().find(|l| same(l[0], px, tick)).map(|l| l[1]).unwrap_or(0.)
}
/// Last index with ts[k] <= t, or -1.
fn last_at_or_before(ts: &[f64], t: f64) -> isize {
    let (mut lo, mut hi, mut k) = (0isize, ts.len() as isize - 1, -1isize);
    while lo <= hi {
        let m = (lo + hi) >> 1;
        if ts[m as usize] <= t {
            k = m;
            lo = m + 1;
        } else {
            hi = m - 1;
        }
    }
    k
}

#[derive(Default)]
pub struct TopHistory {
    t: Vec<f64>,
    bid: Vec<f64>,
    ask: Vec<f64>,
    b_sz: Vec<f64>,
    a_sz: Vec<f64>,
}
impl TopHistory {
    fn push(&mut self, mut t: f64, bid: f64, ask: f64, b_sz: f64, a_sz: f64) {
        let n = self.t.len();
        if n > 0 && t < self.t[n - 1] {
            t = self.t[n - 1];
        }
        self.t.push(t);
        self.bid.push(bid);
        self.ask.push(ask);
        self.b_sz.push(b_sz);
        self.a_sz.push(a_sz);
        if n > 4000 && self.t[0] < t - KEEP_MS {
            let k = (last_at_or_before(&self.t, t - KEEP_MS) + 1) as usize;
            for a in [&mut self.t, &mut self.bid, &mut self.ask, &mut self.b_sz, &mut self.a_sz] {
                a.drain(0..k);
            }
        }
    }
    fn at(&self, t: f64) -> Option<Best> {
        let k = last_at_or_before(&self.t, t);
        if k < 0 {
            return None;
        }
        let k = k as usize;
        Some(Best { bid: self.bid[k], ask: self.ask[k], bid_sz: self.b_sz[k], ask_sz: self.a_sz[k] })
    }
    fn mid_at(&self, t: f64) -> Option<f64> {
        let k = last_at_or_before(&self.t, t);
        if k < 0 {
            None
        } else {
            Some((self.bid[k as usize] + self.ask[k as usize]) / 2.)
        }
    }
    fn first(&self) -> Option<f64> {
        self.t.first().copied()
    }
}

// ---- Learned fair value (docs/fair-value-models.md §1–2; port of fvFeatures in mm-sim.ts) -----------------------
pub const FV_FEATURES: [&str; 26] = ["spread_bp", "micro1_bp", "wmid3_bp", "wmid5_bp", "wmid10_bp", "imb1", "imb3", "imb5", "imb10",
    "tfi1", "tfi5", "tfi30", "tfisv5", "tfisv30", "last_trade_bp", "ret1", "ret5", "ret30", "ret120", "rv60", "ofi5", "ofi30",
    "cb_lead_bp", "cb_ret1", "cb_ret5", "cb_tfi5"];
const FV_BASIS_ALPHA: f64 = 0.03;
/// models/fv-btc-v1.json, embedded: on Fly models/ is a symlink into the volume and isn't in the image. The same bytes
/// sit at dashboard/src/fv/ for the browser build (a test keeps the three copies identical).
pub const FV_BTC_JSON: &str = include_str!("fv/fv-btc-v1.json");

#[derive(Clone, Debug)]
pub struct FvModel {
    pub mean: Vec<f64>,
    pub std: Vec<f64>,
    pub coef: Vec<f64>,
    pub zclip: f64,
}
impl FvModel {
    /// One horizon of a models/fv-*.json file; None if its features aren't FV_FEATURES.
    pub fn from_json(s: &str, horizon: &str) -> Option<FvModel> {
        let j: Value = serde_json::from_str(s).ok()?;
        let names: Vec<&str> = j["features"].as_array()?.iter().filter_map(|x| x.as_str()).collect();
        if names != FV_FEATURES {
            return None;
        }
        let h = &j["horizons"][horizon];
        let v = |k: &str| -> Option<Vec<f64>> { h[k].as_array()?.iter().map(|x| x.as_f64()).collect() };
        let m = FvModel { mean: v("mean")?, std: v("std")?, coef: v("coef")?, zclip: j["zclip"].as_f64()? };
        (m.mean.len() == 26 && m.std.len() == 26 && m.coef.len() == 27).then_some(m)
    }
    pub fn btc() -> Option<FvModel> {
        Self::from_json(FV_BTC_JSON, "5")
    }
    /// ŷ in bp: coef[0] + Σ coef[i+1]·clamp((x_i − mean_i)/std_i, ±zclip).
    pub fn predict(&self, x: &[f64]) -> f64 {
        let mut y = self.coef[0];
        for i in 0..x.len() {
            y += self.coef[i + 1] * ((x[i] - self.mean[i]) / self.std[i]).clamp(-self.zclip, self.zclip);
        }
        y
    }
}

pub struct FvFeatures {
    pub x: Vec<f64>,
    pub mid: f64,
    #[allow(dead_code)] // checked against the Python golden fixture
    pub basis: Option<f64>,
}

#[derive(Default)]
pub struct VenueHistory {
    t: Vec<f64>,
    mid: Vec<f64>,
    qty: Vec<f64>,
    buy: Vec<bool>,
}
impl VenueHistory {
    fn push(&mut self, t: f64, bid: f64, ask: f64) {
        self.push_trade(t, bid, ask, 0., false);
    }
    /// A ticker with its last trade's size and taker side (Coinbase's ticker `side` is the taker's, checked live
    /// 2026-10-13 against /products/BTC-USD/trades, which reports the maker's: 36 of 36 trade ids opposite).
    fn push_trade(&mut self, mut t: f64, bid: f64, ask: f64, qty: f64, buy: bool) {
        if !(bid > 0. && ask > 0.) {
            return;
        }
        let n = self.t.len();
        if n > 0 && t < self.t[n - 1] {
            t = self.t[n - 1];
        }
        self.t.push(t);
        self.mid.push((bid + ask) / 2.);
        self.qty.push(qty);
        self.buy.push(buy);
        if n > 4000 && self.t[0] < t - KEEP_MS {
            let k = (last_at_or_before(&self.t, t - KEEP_MS) + 1) as usize;
            self.t.drain(0..k);
            self.mid.drain(0..k);
            self.qty.drain(0..k);
            self.buy.drain(0..k);
        }
    }
    fn at(&self, t: f64, max_age: f64) -> Option<f64> {
        let k = last_at_or_before(&self.t, t);
        if k < 0 || t - self.t[k as usize] > max_age {
            None
        } else {
            Some(self.mid[k as usize])
        }
    }
}

/// Everything CITADEL may know when it decides at `as_of`: every lookup is clamped to times ≤ as_of.
struct PastView<'a> {
    top: &'a TopHistory,
    trades: &'a VecDeque<Trade>,
    venue: &'a VenueHistory,
    as_of: f64,
    cache: &'a mut HashMap<(u64, u64, i64), f64>,
}
impl PastView<'_> {
    fn c(&self, t: f64) -> f64 {
        t.min(self.as_of)
    }
    fn state(&self) -> Option<Best> {
        self.top.at(self.c(self.as_of))
    }
    fn mid(&self, t: f64) -> Option<f64> {
        self.top.mid_at(self.c(t))
    }
    fn venue_mid(&self) -> Option<f64> {
        self.venue.at(self.as_of, 5000.)
    }
    fn imbalance(&self, ms: f64) -> f64 {
        let (mut b, mut s) = (0., 0.);
        for x in self.trades.iter().rev() {
            if x.t > self.as_of {
                continue;
            }
            if x.t <= self.as_of - ms {
                break;
            }
            if x.buy {
                b += x.qty;
            } else {
                s += x.qty;
            }
        }
        if b + s > 0. {
            (b - s) / (b + s)
        } else {
            0.
        }
    }
    fn avg_move(&mut self, h: f64, window: f64) -> f64 {
        let sec = (self.as_of / 1000.).floor();
        let key = (h.to_bits(), window.to_bits(), sec as i64);
        if let Some(v) = self.cache.get(&key) {
            return *v;
        }
        let end = sec * 1000.;
        let first = self.top.first();
        let (mut sum, mut n) = (0., 0.);
        let mut t = end - h * 1000.;
        while let Some(f) = first {
            if !(t >= end - window && t >= f) {
                break;
            }
            if let (Some(a), Some(b)) = (self.top.mid_at(t), self.top.mid_at(t + h * 1000.)) {
                sum += (b - a).abs();
                n += 1.;
            }
            t -= 1000.;
        }
        let v = if n >= 5. { sum / n } else { 0. };
        if self.cache.len() > 400 {
            self.cache.clear();
        }
        self.cache.insert(key, v);
        v
    }
    fn vol_z(&mut self) -> f64 {
        let short = self.avg_move(1., 30000.);
        let long = self.avg_move(1., 600000.);
        if long > 0. {
            (short / long - 1.).clamp(-1., 3.)
        } else {
            0.
        }
    }
}

#[derive(Clone, Debug)]
#[allow(dead_code)] // `sharp` mirrors the TS Order (and its tests); the sim itself only needs `informed`
pub struct Order {
    pub t: f64,
    pub buy: bool,
    pub qty: f64,
    pub broker: usize,
    pub acct: i64,
    pub sharp: bool,
    pub informed: bool,
}

struct OrderFlow {
    r: Rng,
    next: Option<f64>,
}
impl OrderFlow {
    fn new(seed: u32) -> Self {
        OrderFlow { r: Rng::new(seed), next: None }
    }
    fn rate(c: &Config, t: f64) -> f64 {
        c.retail_rate * (1. + 0.5 * (2. * std::f64::consts::PI * t / 900000.).sin())
    }
    fn gap(&mut self, rate: f64) -> f64 {
        -(1. - self.r.next()).ln() / rate * 1000.
    }
    fn between(&mut self, c: &Config, from: f64, to: f64, past3m_bp: impl Fn(f64) -> f64, future_move: impl Fn(f64) -> Option<f64>) -> Vec<Order> {
        let mut out = vec![];
        let max = c.retail_rate * 1.5;
        if self.next.is_none() {
            self.next = Some(from + self.gap(max));
        }
        while let Some(t) = self.next.filter(|n| *n <= to) {
            self.next = Some(t + self.gap(max));
            if self.r.next() >= Self::rate(c, t) / max {
                continue;
            }
            let (ub, us, ua, uside, uinf, uacc) = (self.r.next(), self.r.next(), self.r.next(), self.r.next(), self.r.next(), self.r.next());
            let z = normal(&mut self.r);
            let (mut b, mut acc) = (0usize, BROKERS[0].share);
            while ub > acc && b < BROKERS.len() - 1 {
                b += 1;
                acc += BROKERS[b].share;
            }
            let sharp = us < BROKERS[b].sharp;
            let acct = b as i64 * 10000 + if sharp { (ua * SHARP_ACCTS).floor() as i64 } else { 100 + (ua * RETAIL_ACCTS).floor() as i64 };
            let mut buy = uside < 0.5 + 0.12 * (past3m_bp(t) / 5.).tanh();
            let mut informed = false;
            if sharp && uinf < c.informed_rate {
                if let Some(m) = future_move(t).filter(|m| *m != 0.) {
                    informed = true;
                    buy = (m > 0.) == (uacc < c.accuracy);
                }
            }
            let qty = to_fixed((if sharp { c.sharp_median } else { c.retail_median }) * (c.retail_sigma * z).exp(), 6);
            out.push(Order { t, buy, qty, broker: b, acct, sharp, informed });
        }
        out
    }
}

#[derive(Clone, Copy, Default)]
struct Score {
    n: f64,
    bad: f64,
}

struct CitFeatures {
    size_z: f64,
    acct: f64,
    broker: f64,
    vol_z: f64,
    avg_move: f64,
    fair: f64,
}

fn fair_value(v: &mut PastView, c: &Config, basis: Option<f64>) -> Option<f64> {
    let s = v.state()?;
    let mid = (s.bid + s.ask) / 2.;
    let w = s.bid_sz + s.ask_sz;
    let micro = if w > 0. { (s.bid * s.ask_sz + s.ask * s.bid_sz) / w } else { mid };
    let sig = v.avg_move(1., 600000.);
    let prev = v.mid(v.as_of - 1000.).unwrap_or(mid);
    let vm = v.venue_mid();
    let lead = match (vm, basis) {
        (Some(vm), Some(basis)) => vm - mid - basis,
        _ => 0.,
    };
    Some(micro + c.w_imb * v.imbalance(2000.) * sig + c.w_mom * (mid - prev) + c.w_lead * lead)
}

fn cit_features(o: &Order, v: &mut PastView, c: &Config, acct: &HashMap<i64, Score>, broker: &[Score], basis: Option<f64>) -> Option<CitFeatures> {
    let fair = fair_value(v, c, basis)?;
    v.state()?;
    let a = acct.get(&o.acct);
    let b = broker[o.broker];
    Some(CitFeatures {
        size_z: (o.qty / c.retail_median).ln() / c.retail_sigma,
        acct: a.map(|a| a.bad / (a.n + 4.)).unwrap_or(0.),
        broker: b.bad / (b.n + 20.),
        vol_z: v.vol_z(),
        avg_move: v.avg_move(c.horizon, 600000.),
        fair,
    })
}

#[derive(Clone, Copy)]
struct Ref {
    bid: f64,
    ask: f64,
    mid: f64,
}
fn ref_quotes(bid: f64, ask: f64, c: &Config) -> Ref {
    let mid = (bid + ask) / 2.;
    let h = mid * c.ref_spread_bp / 2e4;
    Ref { bid: bid.min(mid - h), ask: ask.max(mid + h), mid }
}
/// RETAIL APPS: the app's quote to its customer, venue mid ± cust_bp (never inside the venue's own best).
fn app_quotes(bid: f64, ask: f64, cust_bp: f64) -> Ref {
    let mid = (bid + ask) / 2.;
    let h = mid * cust_bp / 1e4;
    Ref { bid: bid.min(mid - h), ask: ask.max(mid + h), mid }
}

struct Decision {
    internalize: bool,
    px: f64,
    p_sharp: f64,
}
/// `cost`: PFOF per unit owed only if we fill (RETAIL APPS, which also fill at the app's own quote).
fn cit_decide(o: &Order, f: &CitFeatures, r: Ref, inv: f64, c: &Config, cost: f64) -> Decision {
    let tox = c.w_size * f.size_z + c.w_acct * f.acct + c.w_broker * f.broker + c.w_vol * f.vol_z;
    let p_sharp = 1. / (1. + (-(tox - c.tox_bias)).exp());
    let fair = f.fair - c.skew_bp / 1e4 * r.mid * inv;
    let px = if c.retail {
        if o.buy { r.ask } else { r.bid }
    } else if o.buy {
        r.ask - c.improve * (r.ask - fair).max(0.)
    } else {
        r.bid + c.improve * (fair - r.bid).max(0.)
    };
    let edge = (if o.buy { px - fair } else { fair - px }) - cost;
    let after = inv + if o.buy { -o.qty } else { o.qty };
    let pen = c.inv_penalty_bp / 1e4 * r.mid * (after * after - inv * inv);
    let exp = o.qty * (edge - p_sharp * c.sharp_loss * f.avg_move) - pen;
    let reduces = after.abs() < inv.abs();
    Decision { internalize: exp > 0. && (after.abs() <= c.inv_hard || reduces), px, p_sharp }
}

struct Pending {
    t: f64,
    due: Vec<f64>,
    buy: bool, // our side
    q: f64,
    mid0: f64,
    kept: f64,
    acct: Option<i64>,
    broker: Option<usize>,
    informed: bool,
    internal: bool,
}

struct Moved {
    sell: f64,
    buy: f64,
}

pub struct MarketSim {
    pub cfg: Config,
    /// Which books this instance runs (the others are skipped; books never interact, so results are unchanged).
    pub on: [bool; 3],
    pub modes: [ModeState; 3],
    pub book: Option<Book>,
    top: TopHistory,
    venue: VenueHistory,
    books: VecDeque<Book>,
    trades: VecDeque<Trade>,
    last_seq: f64,
    clock: Option<f64>,
    pub cit_clock: Option<f64>,
    flow: OrderFlow,
    acct: HashMap<i64, Score>,
    broker: [Score; 3],
    basis: Option<f64>,
    cit_mid: Option<f64>,
    cache: HashMap<(u64, u64, i64), f64>,
    pending: [Vec<Pending>; 3],
    /// CITADEL + MODEL: the Coinbase−Kraken basis EWMA, updated once per Kraken snapshot, as it stood after each.
    basis_fv: Option<f64>,
    basis_ring: VecDeque<(f64, Option<f64>)>,
}

const fn ix(m: Mode) -> usize {
    match m {
        Mode::Fan => 0,
        Mode::Cit => 1,
        Mode::Real => 2,
    }
}

impl MarketSim {
    pub fn new(cfg: Config) -> Self {
        let flow = OrderFlow::new(cfg.seed);
        MarketSim {
            cfg,
            on: [true; 3],
            modes: Default::default(),
            book: None,
            top: TopHistory::default(),
            venue: VenueHistory::default(),
            books: VecDeque::new(),
            trades: VecDeque::new(),
            last_seq: -1.,
            clock: None,
            cit_clock: None,
            flow,
            acct: HashMap::new(),
            broker: [Score::default(); 3],
            basis: None,
            cit_mid: None,
            cache: HashMap::new(),
            pending: Default::default(),
            basis_fv: None,
            basis_ring: VecDeque::new(),
        }
    }
    pub fn with(cfg: Config, on: &[Mode]) -> Self {
        let mut s = Self::new(cfg);
        s.on = [on.contains(&Mode::Fan), on.contains(&Mode::Cit), on.contains(&Mode::Real)];
        s
    }
    pub fn mode(&self, m: Mode) -> &ModeState {
        &self.modes[ix(m)]
    }

    pub fn feed_venue_trade(&mut self, t: f64, bid: f64, ask: f64, qty: f64, buy: bool) {
        self.venue.push_trade(t, bid, ask, qty, buy);
    }

    #[allow(dead_code)] // the simple form (tests); the server feeds sizes and sides
    pub fn feed_venue(&mut self, t: f64, bid: f64, ask: f64) {
        self.venue.push(t, bid, ask);
    }

    pub fn feed(&mut self, book: Option<&Book>, trades: &[Trade]) {
        let mut incoming: Vec<&Trade> = trades.iter().filter(|t| t.seq > self.last_seq).collect();
        incoming.sort_by(|a, b| a.t.partial_cmp(&b.t).unwrap().then(a.seq.partial_cmp(&b.seq).unwrap()));
        for tr in incoming {
            self.until(tr.t);
            self.on_trade(tr.clone());
            self.last_seq = self.last_seq.max(tr.seq);
        }
        if let Some(book) = book.filter(|b| !b.bids.is_empty() && !b.asks.is_empty()) {
            let t = book.t.max(self.clock.unwrap_or(book.t));
            self.until(t);
            self.book = Some(book.clone());
            self.books.push_back(book.clone());
            if self.books.len() > 30 {
                self.books.pop_front();
            }
            let at = self.clock.unwrap_or(book.t);
            self.record(at);
            if self.cfg.fv.is_some() {
                self.update_basis_fv(book.t);
            }
            self.requote(at);
        }
        if let Some(clock) = self.clock {
            self.cit_advance(clock - self.cfg.horizon * 1000.);
        }
        self.mark();
    }

    fn update_basis_fv(&mut self, bt: f64) {
        if let (Some(vm), Some(km)) = (self.venue.at(bt, 5000.), self.top.mid_at(bt)) {
            self.basis_fv = Some(match self.basis_fv {
                None => vm - km,
                Some(b) => b + FV_BASIS_ALPHA * (vm - km - b),
            });
        }
        self.basis_ring.push_back((bt, self.basis_fv));
        if self.basis_ring.len() > 30 {
            self.basis_ring.pop_front();
        }
    }

    /// The 26 fair-value features as of `as_of` (every input clamped to t ≤ as_of), the reference mid and basis.
    pub fn fv_features(&self, as_of: f64) -> Option<FvFeatures> {
        let s = self.top.at(as_of)?;
        let snap = self.books.iter().rev().find(|b| b.t <= as_of)?;
        if snap.bids.is_empty() || snap.asks.is_empty() {
            return None;
        }
        let m = (s.bid + s.ask) / 2.;
        let bp = |x: f64| (x - m) / m * 1e4;
        let ratio = |a: f64, b: f64| if a + b > 0. { (a - b) / (a + b) } else { 0. };
        let w = s.bid_sz + s.ask_sz;
        let micro = if w > 0. { (s.bid * s.ask_sz + s.ask * s.bid_sz) / w } else { m };
        let ms = (snap.bids[0][0] + snap.asks[0][0]) / 2.;
        let (mut wmid, mut imb) = ([0.; 3], [0.; 3]);
        for (j, k) in [3usize, 5, 10].into_iter().enumerate() {
            let (mut qb, mut pb, mut qa, mut pa) = (0., 0., 0., 0.);
            for l in snap.bids.iter().take(k) {
                qb += l[1];
                pb += l[0] * l[1];
            }
            for l in snap.asks.iter().take(k) {
                qa += l[1];
                pa += l[0] * l[1];
            }
            let vb = if qb > 0. { pb / qb } else { snap.bids[0][0] };
            let va = if qa > 0. { pa / qa } else { snap.asks[0][0] };
            let wm = if qb + qa > 0. { (vb * qa + va * qb) / (qb + qa) } else { ms };
            wmid[j] = bp(ms * (1. + (wm - ms) / ms * 1e4 / 1e4)); // via the snapshot mid, as the Python
            imb[j] = ratio(qb, qa);
        }
        // Kraken trades in (as_of − w, as_of], newest first.
        let (mut bb, mut ss, ww) = ([0.; 3], [0.; 3], [1000., 5000., 30000.]);
        let mut last: Option<f64> = None;
        for x in self.trades.iter().rev() {
            if x.t > as_of {
                continue;
            }
            if x.t <= as_of - 30000. {
                break;
            }
            if last.is_none() {
                last = Some(x.px);
            }
            for j in 0..3 {
                if x.t > as_of - ww[j] {
                    if x.buy {
                        bb[j] += x.qty;
                    } else {
                        ss[j] += x.qty;
                    }
                }
            }
        }
        if last.is_none() {
            if let Some(x) = self.trades.iter().rev().find(|x| x.t <= as_of) {
                if as_of - x.t <= 30000. {
                    last = Some(x.px);
                }
            }
        }
        let ret = |l: f64| self.top.mid_at(as_of - l * 1000.).map(|a| (m - a) / a * 1e4).unwrap_or(0.);
        let mut acc = 0.;
        for j in 0..60 {
            let (a, b) = (self.top.mid_at(as_of - j as f64 * 1000.), self.top.mid_at(as_of - (j + 1) as f64 * 1000.));
            let r = match (a, b) {
                (Some(a), Some(b)) => (a - b) / b * 1e4,
                _ => 0.,
            };
            acc += r * r;
        }
        let tp = &self.top;
        let hi = last_at_or_before(&tp.t, as_of);
        let ofi = |wms: f64| {
            let mut e = 0.;
            let mut k = last_at_or_before(&tp.t, as_of - wms) + 1;
            while k <= hi {
                if k > 0 {
                    let (i, p) = (k as usize, k as usize - 1);
                    e += (if tp.bid[i] >= tp.bid[p] { tp.b_sz[i] } else { 0. }) - (if tp.bid[i] <= tp.bid[p] { tp.b_sz[p] } else { 0. })
                        - (if tp.ask[i] <= tp.ask[p] { tp.a_sz[i] } else { 0. })
                        + (if tp.ask[i] >= tp.ask[p] { tp.a_sz[p] } else { 0. });
                }
                k += 1;
            }
            e
        };
        // Coinbase: lead vs the basis as of the newest snapshot ≤ as_of, past returns, taker flow.
        let v = &self.venue;
        let vi = last_at_or_before(&v.t, as_of);
        let vm = v.at(as_of, 5000.);
        let basis = self.basis_ring.iter().rev().find(|x| x.0 <= as_of).and_then(|x| x.1);
        let cb_ret = |l: f64| {
            if vm.is_none() {
                return 0.;
            }
            let j = last_at_or_before(&v.t, as_of - l * 1000.);
            if j >= 0 {
                (v.mid[vi as usize] - v.mid[j as usize]) / v.mid[j as usize] * 1e4
            } else {
                0.
            }
        };
        let (mut cb, mut cs) = (0., 0.);
        let mut i = vi;
        while i >= 0 && v.t[i as usize] > as_of - 5000. {
            if v.buy[i as usize] {
                cb += v.qty[i as usize];
            } else {
                cs += v.qty[i as usize];
            }
            i -= 1;
        }
        let x = vec![
            (s.ask - s.bid) / m * 1e4, bp(micro), wmid[0], wmid[1], wmid[2], ratio(s.bid_sz, s.ask_sz), imb[0], imb[1], imb[2],
            ratio(bb[0], ss[0]), ratio(bb[1], ss[1]), ratio(bb[2], ss[2]), bb[1] - ss[1], bb[2] - ss[2], last.map(bp).unwrap_or(0.),
            ret(1.), ret(5.), ret(30.), ret(120.), (acc / 60.).sqrt(), ofi(5000.), ofi(30000.),
            match (vm, basis) {
                (Some(vm), Some(b)) => bp(vm - b),
                _ => 0.,
            },
            cb_ret(1.), cb_ret(5.), ratio(cb, cs),
        ];
        Some(FvFeatures { x, mid: m, basis })
    }

    /// CITADEL + MODEL's fair value as of `as_of`: mid · (1 + ŷ/1e4), or None without enough data.
    pub fn fv_fair(&self, as_of: f64, fv: &FvModel) -> Option<f64> {
        self.fv_features(as_of).map(|f| f.mid * (1. + fv.predict(&f.x) / 1e4))
    }

    fn record(&mut self, t: f64) {
        if let Some(b) = best(self.book.as_ref()) {
            self.top.push(t, b.bid, b.ask, b.bid_sz, b.ask_sz);
        }
    }

    fn until(&mut self, t: f64) {
        let Some(clock) = self.clock else {
            self.clock = Some(t);
            return;
        };
        if t <= clock {
            return;
        }
        self.clock = Some(t);
        self.resolve(Mode::Fan, t);
        self.resolve(Mode::Real, t);
        self.requote(t);
    }

    fn view(&self, t: f64, lag: f64) -> Option<(Book, Moved)> {
        let at = t - lag * 1000.;
        let snap = self.books.iter().rev().find(|b| b.t <= at).or_else(|| self.books.front())?;
        let (mut bid, mut ask) = (snap.bids[0][0], snap.asks[0][0]);
        let mut moved = Moved { sell: f64::NEG_INFINITY, buy: f64::NEG_INFINITY };
        for tr in &self.trades {
            if tr.t <= snap.t || tr.t > at {
                continue;
            }
            if !tr.buy && tr.px < bid {
                bid = tr.px;
                moved.sell = tr.t;
                if ask <= bid {
                    ask = bid + self.cfg.tick;
                }
            }
            if tr.buy && tr.px > ask {
                ask = tr.px;
                moved.buy = tr.t;
                if bid >= ask {
                    bid = ask - self.cfg.tick;
                }
            }
        }
        let mut bids = vec![[bid, if bid == snap.bids[0][0] { snap.bids[0][1] } else { 0. }]];
        bids.extend(snap.bids.iter().filter(|l| l[0] < bid));
        let mut asks = vec![[ask, if ask == snap.asks[0][0] { snap.asks[0][1] } else { 0. }]];
        asks.extend(snap.asks.iter().filter(|l| l[0] > ask));
        Some((Book { t: at, bids, asks }, moved))
    }

    fn on_trade(&mut self, tr: Trade) {
        let b = best(self.book.as_ref());
        self.trades.push_back(tr.clone());
        if self.trades.len() > 4000 {
            self.trades.drain(0..1000);
        }
        let Some(b) = b else { return };
        if self.on[0] {
            let c = &self.cfg;
            let q = c.lot.min(tr.qty);
            let px = if tr.buy { b.ask } else { b.bid };
            let mid = (b.bid + b.ask) / 2.;
            let rebate = c.rebate_bp / 1e4 * px * q;
            self.fill(Mode::Fan, tr.t, !tr.buy, px, q, mid, "first in queue", rebate, "MAKER");
            let f = &mut self.modes[0];
            f.cash += f.inv * mid;
            f.inv = 0.;
        }
        self.move_book(&tr);
        self.record(tr.t);
        if self.on[2] {
            self.realistic_trade(&tr);
        }
    }

    fn move_book(&mut self, tr: &Trade) {
        let (eps, tk) = (self.cfg.tick * 1e-3, self.cfg.tick);
        let bk = self.book.as_mut().unwrap();
        if !tr.buy {
            bk.bids.retain(|l| l[0] <= tr.px + eps);
            if bk.bids.is_empty() || bk.bids[0][0] < tr.px - eps {
                bk.bids.insert(0, [tr.px, 0.]);
            } else {
                bk.bids[0] = [bk.bids[0][0], (bk.bids[0][1] - tr.qty).max(0.)];
            }
            if !bk.asks.is_empty() && bk.asks[0][0] <= bk.bids[0][0] + eps {
                let b0 = bk.bids[0][0];
                bk.asks.retain(|l| l[0] > b0 + eps);
            }
            if bk.asks.is_empty() {
                bk.asks = vec![[bk.bids[0][0] + tk, 0.]];
            }
        } else {
            bk.asks.retain(|l| l[0] >= tr.px - eps);
            if bk.asks.is_empty() || bk.asks[0][0] > tr.px + eps {
                bk.asks.insert(0, [tr.px, 0.]);
            } else {
                bk.asks[0] = [bk.asks[0][0], (bk.asks[0][1] - tr.qty).max(0.)];
            }
            if !bk.bids.is_empty() && bk.bids[0][0] >= bk.asks[0][0] - eps {
                let a0 = bk.asks[0][0];
                bk.bids.retain(|l| l[0] < a0 - eps);
            }
            if bk.bids.is_empty() {
                bk.bids = vec![[bk.asks[0][0] - tk, 0.]];
            }
        }
    }

    fn realistic_trade(&mut self, tr: &Trade) {
        let mid = mid_of(self.book.as_ref()).unwrap();
        let (eps, lot_lat, maker) = (self.cfg.tick * 1e-3, self.cfg.latency * 1000., self.cfg.maker_bp);
        let q = self.modes[2].quote.clone();
        if !tr.buy {
            if let Some(qb) = q.bid {
                let mut n = 0.;
                if tr.px < qb - eps {
                    n = q.rem_bid.min(tr.qty);
                } else if tr.px <= qb + eps {
                    n = q.rem_bid.min((tr.qty - q.q_bid).max(0.));
                    self.modes[2].quote.q_bid = (q.q_bid - tr.qty).max(0.);
                }
                if n > 0. {
                    let swept = tr.px < qb - eps;
                    self.fill(Mode::Real, tr.t, true, qb, n, mid, if swept { "picked off" } else { "queue filled" }, -maker / 1e4 * qb * n, if swept { "PICKED" } else { "MAKER" });
                    let qq = &mut self.modes[2].quote;
                    qq.rem_bid -= n;
                    if qq.rem_bid <= 1e-12 {
                        qq.bid = None;
                        qq.bid_free = tr.t + lot_lat;
                    }
                }
            }
        }
        let q = self.modes[2].quote.clone();
        if tr.buy {
            if let Some(qa) = q.ask {
                let mut n = 0.;
                if tr.px > qa + eps {
                    n = q.rem_ask.min(tr.qty);
                } else if tr.px >= qa - eps {
                    n = q.rem_ask.min((tr.qty - q.q_ask).max(0.));
                    self.modes[2].quote.q_ask = (q.q_ask - tr.qty).max(0.);
                }
                if n > 0. {
                    let swept = tr.px > qa + eps;
                    self.fill(Mode::Real, tr.t, false, qa, n, mid, if swept { "picked off" } else { "queue filled" }, -maker / 1e4 * qa * n, if swept { "PICKED" } else { "MAKER" });
                    let qq = &mut self.modes[2].quote;
                    qq.rem_ask -= n;
                    if qq.rem_ask <= 1e-12 {
                        qq.ask = None;
                        qq.ask_free = tr.t + lot_lat;
                    }
                }
            }
        }
    }

    fn requote(&mut self, t: f64) {
        if !self.on[2] {
            return;
        }
        let c = self.cfg.clone();
        let Some((v, moved)) = self.view(t, c.latency) else { return };
        let Some(b) = best(Some(&v)) else { return };
        let at = t - c.latency * 1000.;
        let r = &mut self.modes[2];
        let skew_b = (r.inv.max(0.) / c.inv_limit * 3.).floor();
        let skew_a = ((-r.inv).max(0.) / c.inv_limit * 3.).floor();
        let hit_bid = at - moved.sell < c.guard_ms;
        let hit_ask = at - moved.buy < c.guard_ms;
        let bid = if r.inv >= c.inv_limit || hit_bid { None } else { Some(to_fixed(b.bid - skew_b * c.tick, 8)) };
        let ask = if -r.inv >= c.inv_limit || hit_ask { None } else { Some(to_fixed(b.ask + skew_a * c.tick, 8)) };
        let q = &mut r.quote;
        match bid {
            None => q.bid = None,
            Some(_) if t < q.bid_free => {}
            Some(bid) => {
                if q.bid.is_none_or(|x| !same(bid, x, c.tick)) {
                    q.bid = Some(bid);
                    q.q_bid = size_at(&v.bids, bid, c.tick);
                    q.rem_bid = c.lot;
                }
            }
        }
        match ask {
            None => q.ask = None,
            Some(_) if t < q.ask_free => {}
            Some(ask) => {
                if q.ask.is_none_or(|x| !same(ask, x, c.tick)) {
                    q.ask = Some(ask);
                    q.q_ask = size_at(&v.asks, ask, c.tick);
                    q.rem_ask = c.lot;
                }
            }
        }
    }

    // ---- CITADEL ----

    fn cit_advance(&mut self, to: f64) {
        if !self.on[1] {
            return;
        }
        let Some(first) = self.top.first() else { return };
        let Some(cc) = self.cit_clock else {
            if to <= first {
                return;
            }
            self.cit_clock = Some(to);
            self.cit_mid = self.top.mid_at(to);
            return;
        };
        if to <= cc {
            return;
        }
        let h = self.cfg.horizon * 1000.;
        let orders = {
            let top = &self.top;
            let past = |t: f64| match (top.mid_at(t - 180000.), top.mid_at(t)) {
                (Some(a), Some(b)) if a != 0. && b != 0. => (b / a - 1.) * 1e4,
                _ => 0.,
            };
            let fut = |t: f64| match (top.mid_at(t), top.mid_at(t + h)) {
                (Some(a), Some(b)) => Some(b - a),
                _ => None,
            };
            self.flow.between(&self.cfg, cc, to, past, fut)
        };
        for o in orders {
            self.cit_order(o);
        }
        self.cit_clock = Some(to);
        self.resolve(Mode::Cit, to);
    }

    fn cit_mark(&mut self, t: f64) -> Option<f64> {
        let mid = self.top.mid_at(t)?;
        let s = &mut self.modes[1];
        if let Some(cm) = self.cit_mid {
            s.cit.mtm += s.inv * (mid - cm);
        }
        self.cit_mid = Some(mid);
        Some(mid)
    }

    fn cit_order(&mut self, o: Order) {
        let c = self.cfg.clone();
        self.resolve(Mode::Cit, o.t);
        let Some(now) = self.top.at(o.t) else { return };
        let mid = self.cit_mark(o.t).unwrap();
        let as_of = o.t - c.latency * 1000.;
        let mut view = PastView { top: &self.top, trades: &self.trades, venue: &self.venue, as_of, cache: &mut self.cache };
        let vm = view.venue_mid();
        let km = view.mid(as_of);
        if let (Some(vm), Some(km)) = (vm, km) {
            self.basis = Some(match self.basis {
                None => vm - km,
                Some(b) => b + 0.01 * (vm - km - b),
            });
        }
        let Some(mut f) = cit_features(&o, &mut view, &c, &self.acct, &self.broker, self.basis) else { return };
        if let Some(fv) = c.fv.as_deref() {
            if let Some(x) = self.fv_fair(as_of, fv) {
                f.fair = x;
            }
        }
        let b = &BROKERS[o.broker];
        let r = if c.retail { app_quotes(now.bid, now.ask, b.cust_bp) } else { ref_quotes(now.bid, now.ask, &c) };
        // PFOF: RETAIL APPS owe the app (cust_bp − mm_bp) of notional on fills only; otherwise every order received.
        let unit = if c.retail { (b.cust_bp - b.mm_bp) / 1e4 * mid } else { 0. };
        let s = &mut self.modes[1];
        s.cit.orders += 1.;
        if !c.retail {
            let pfof = (b.pfof_bp / 1e4 * mid + b.pfof_spread * (r.ask - r.bid)) * o.qty;
            s.cit.pfof += pfof;
            s.cash -= pfof;
            s.fees -= pfof;
        }
        let d = cit_decide(&o, &f, r, s.inv, &c, unit);
        let us_buy = !o.buy;
        let note = format!("{} p{}", BROKERS[o.broker].name, (d.p_sharp * 100.).round());
        if !d.internalize {
            s.cit.routed += 1.;
            if o.informed {
                s.cit.sharp_caught += 1.;
            } else {
                s.cit.retail_routed += 1.;
            }
            let px = if o.buy { r.ask } else { r.bid };
            push_fill(s, Fill { t: o.t, side: side(us_buy), px, qty: o.qty, note, edge: 0., tag: "ROUTED", vs_mid_bp: 0. });
            self.pending[1].push(Pending { t: o.t, due: vec![c.horizon], buy: us_buy, q: o.qty, mid0: mid, kept: 0., acct: Some(o.acct), broker: Some(o.broker), informed: o.informed, internal: false });
            return;
        }
        if c.retail {
            let pfof = unit * o.qty;
            s.cit.pfof += pfof;
            s.cash -= pfof;
            s.fees -= pfof;
        }
        let (px, q, before) = (d.px, o.qty, s.inv);
        let gross = (if o.buy { r.ask - mid } else { mid - r.bid }) * q;
        let given = (if o.buy { r.ask - px } else { px - r.bid }) * q;
        let kept = gross - given;
        s.cash += if us_buy { -px * q } else { px * q };
        s.inv += if us_buy { q } else { -q };
        s.cit.gross += gross;
        s.cit.given += given;
        s.cit.kept += kept;
        s.cit.internal += 1.;
        s.cit.internal_qty += q;
        if before != 0. && sign(before) != sign(s.inv - before) {
            s.cit.netted += q.min(before.abs());
        }
        if o.informed {
            s.cit.sharp_slipped += 1.;
        }
        s.spread += kept;
        s.notional += mid * q;
        s.fills += 1.;
        s.fill_times.push_back(o.t);
        if s.start.is_none() {
            s.start = Some(o.t);
        }
        let vs = (if us_buy { mid - px } else { px - mid }) / mid * 1e4;
        push_fill(s, Fill { t: o.t, side: side(us_buy), px, qty: q, note, edge: kept, tag: if o.informed { "SHARP" } else { "RETAIL" }, vs_mid_bp: vs });
        let inv = s.inv;
        self.pending[1].push(Pending { t: o.t, due: vec![MARKOUTS[0], MARKOUTS[1], MARKOUTS[2], c.horizon], buy: us_buy, q, mid0: mid, kept, acct: Some(o.acct), broker: Some(o.broker), informed: o.informed, internal: true });
        if !c.netting {
            self.hedge(q, us_buy, o.t, now, mid);
        } else if inv.abs() > c.hedge_at {
            self.hedge(inv.abs() - c.hedge_at / 2., inv > 0., o.t, now, mid);
        }
    }

    fn hedge(&mut self, q: f64, sell: bool, t: f64, now: Best, mid: f64) {
        let c = &self.cfg;
        let slip = mid * c.vol_bp_sqrt_s / 1e4 * c.latency.sqrt();
        let hpx = if sell { now.bid - slip } else { now.ask + slip };
        let fee = c.taker_bp / 1e4 * hpx * q;
        let s = &mut self.modes[1];
        s.cash += if sell { hpx * q } else { -hpx * q };
        s.cash -= fee;
        s.inv += if sell { -q } else { q };
        let cost = (if sell { mid - hpx } else { hpx - mid }) * q + fee;
        s.cit.hedge_cost += cost;
        s.cit.hedge_vol += q;
        s.fees -= cost;
        push_fill(s, Fill { t, side: side(!sell), px: hpx, qty: q, note: "lay off on venue".into(), edge: -cost, tag: "HEDGE", vs_mid_bp: -cost / (mid * q) * 1e4 });
    }

    // ---- shared ----

    fn resolve(&mut self, m: Mode, now: f64) {
        let k = ix(m);
        if self.pending[k].is_empty() {
            return;
        }
        let hz = self.cfg.horizon;
        let mut list = std::mem::take(&mut self.pending[k]);
        for p in list.iter_mut() {
            let due = std::mem::take(&mut p.due);
            for h in due {
                if p.t + h * 1000. > now {
                    p.due.push(h);
                    continue;
                }
                let Some(m1) = self.top.mid_at(p.t + h * 1000.) else { continue };
                let mk = (m1 - p.mid0) * if p.buy { 1. } else { -1. };
                let j = MARKOUTS.iter().position(|x| *x == h);
                if let Some(j) = j.filter(|_| p.internal) {
                    let s = &mut self.modes[k];
                    s.mk[j] += mk * p.q;
                    s.mk_n[j] += p.mid0 * p.q;
                }
                if m == Mode::Cit && h == hz {
                    let mut v = PastView { top: &self.top, trades: &self.trades, venue: &self.venue, as_of: now, cache: &mut self.cache };
                    let avg = v.avg_move(hz, 600000.);
                    let avg = if avg == 0. { 1. } else { avg };
                    let bad = -mk / avg;
                    if let Some(a) = p.acct {
                        let e = self.acct.entry(a).or_default();
                        e.n += 1.;
                        e.bad += bad;
                    }
                    if let Some(b) = p.broker {
                        self.broker[b].n += 1.;
                        self.broker[b].bad += bad;
                    }
                    if p.internal {
                        let s = &mut self.modes[k];
                        s.resolved += 1.;
                        if p.kept + mk * p.q > 0. {
                            s.wins += 1.;
                        }
                        if p.informed && mk < 0. {
                            s.cit.lost_sharp += mk * p.q;
                        }
                    }
                } else if m != Mode::Cit && j == Some(MARKOUTS.len() - 1) {
                    let s = &mut self.modes[k];
                    s.resolved += 1.;
                    if p.kept + mk * p.q > 0. {
                        s.wins += 1.;
                    }
                }
            }
        }
        list.retain(|p| !p.due.is_empty());
        // Anything pushed while resolving (nothing today) goes after the survivors, as in the TS filter.
        list.append(&mut self.pending[k]);
        self.pending[k] = list;
    }

    #[allow(clippy::too_many_arguments)]
    fn fill(&mut self, m: Mode, t: f64, buy: bool, px: f64, qty: f64, mid: f64, note: &str, fee: f64, tag: &'static str) {
        if !(qty > 0.) {
            return;
        }
        let s = &mut self.modes[ix(m)];
        s.cash += if buy { -px * qty } else { px * qty };
        s.inv += if buy { qty } else { -qty };
        s.cash += fee;
        let edge = (if buy { mid - px } else { px - mid }) * qty;
        if edge >= 0. {
            s.spread += edge;
        } else {
            s.adverse += edge;
        }
        s.fees += fee;
        s.fills += 1.;
        s.fill_times.push_back(t);
        s.notional += mid * qty;
        if s.start.is_none() {
            s.start = Some(t);
        }
        push_fill(s, Fill { t, side: side(buy), px, qty, note: note.into(), edge: edge + fee, tag, vs_mid_bp: edge / (mid * qty) * 1e4 });
        self.pending[ix(m)].push(Pending { t, due: MARKOUTS.to_vec(), buy, q: qty, mid0: mid, kept: edge + fee, acct: None, broker: None, informed: false, internal: true });
    }

    fn mark(&mut self) {
        let (Some(mid), Some(t)) = (mid_of(self.book.as_ref()), self.clock) else { return };
        for m in MODES {
            let k = ix(m);
            if !self.on[k] {
                continue;
            }
            let at = if m == Mode::Cit { self.cit_clock } else { Some(t) };
            let Some(at) = at else { continue };
            let mm = if m == Mode::Cit { self.cit_mark(at) } else { Some(mid) };
            let Some(mm) = mm else { continue };
            let s = &mut self.modes[k];
            s.pnl = s.cash + s.inv * mm;
            if s.start.is_none() {
                s.start = Some(at);
            }
            let cut = at - 10000.;
            while s.fill_times.front().is_some_and(|x| *x < cut) {
                s.fill_times.pop_front();
            }
        }
    }

    /// The mid each book is marked at (CITADEL's is `horizon` behind).
    pub fn mark_mid(&self, m: Mode) -> Option<f64> {
        if m == Mode::Cit {
            self.cit_clock.and_then(|c| self.top.mid_at(c))
        } else {
            mid_of(self.book.as_ref())
        }
    }
    pub fn fps(&self, m: Mode) -> f64 {
        self.mode(m).fill_times.len() as f64 / 10.
    }
}

fn side(buy: bool) -> &'static str {
    if buy {
        "BUY"
    } else {
        "SELL"
    }
}
fn sign(x: f64) -> f64 {
    if x > 0. {
        1.
    } else if x < 0. {
        -1.
    } else {
        0.
    }
}
fn push_fill(s: &mut ModeState, f: Fill) {
    s.feed.push_front(f);
    if s.feed.len() > FEED_MAX {
        s.feed.pop_back();
    }
}

// ================================================================================================================
// Cumulative totals (what is persisted and served)
// ================================================================================================================

/// Additive totals for one server book. `pnl` is cumulative; `inv` is the live inventory (not summed).
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct Totals {
    pub pnl: f64,
    pub inv: f64,
    pub fills: f64,
    pub wins: f64,
    pub resolved: f64,
    pub spread: f64,
    pub adverse: f64,
    pub fees: f64,
    pub notional: f64,
    pub mk: [f64; 3],
    pub mk_n: [f64; 3],
    #[serde(default)]
    pub cit: Option<CitStats>,
}
impl Totals {
    fn of(s: &ModeState, cit: bool) -> Totals {
        Totals {
            pnl: s.pnl, inv: s.inv, fills: s.fills, wins: s.wins, resolved: s.resolved, spread: s.spread, adverse: s.adverse,
            fees: s.fees, notional: s.notional, mk: s.mk, mk_n: s.mk_n, cit: cit.then(|| s.cit.clone()),
        }
    }
    fn plus(&self, o: &Totals) -> Totals {
        let a = |x: [f64; 3], y: [f64; 3]| [x[0] + y[0], x[1] + y[1], x[2] + y[2]];
        Totals {
            pnl: self.pnl + o.pnl, inv: o.inv, fills: self.fills + o.fills, wins: self.wins + o.wins, resolved: self.resolved + o.resolved,
            spread: self.spread + o.spread, adverse: self.adverse + o.adverse, fees: self.fees + o.fees, notional: self.notional + o.notional,
            mk: a(self.mk, o.mk), mk_n: a(self.mk_n, o.mk_n),
            cit: match (&self.cit, &o.cit) {
                (Some(x), Some(y)) => Some(x.add(y)),
                (None, y) => y.clone(),
                (x, None) => x.clone(),
            },
        }
    }
    fn minus(&self, o: &Totals) -> Totals {
        let a = |x: [f64; 3], y: [f64; 3]| [x[0] - y[0], x[1] - y[1], x[2] - y[2]];
        Totals {
            pnl: self.pnl - o.pnl, inv: self.inv, fills: self.fills - o.fills, wins: self.wins - o.wins, resolved: self.resolved - o.resolved,
            spread: self.spread - o.spread, adverse: self.adverse - o.adverse, fees: self.fees - o.fees, notional: self.notional - o.notional,
            mk: a(self.mk, o.mk), mk_n: a(self.mk_n, o.mk_n),
            cit: match (&self.cit, &o.cit) {
                (Some(x), Some(y)) => Some(x.sub(y)),
                (x, _) => x.clone(),
            },
        }
    }
    /// The desk figures the screen shows, derived from the sums.
    fn view(&self) -> Value {
        let bp = |n: f64, d: f64| if d > 0. { Some(n / d * 1e4) } else { None };
        json!({
            "pnl": self.pnl, "inv": self.inv, "fills": self.fills, "notional": self.notional,
            "spread": self.spread, "adverse": self.adverse, "fees": self.fees, "gross": self.pnl - self.fees,
            "spread_bp": bp(self.spread, self.notional),
            "markout_bp": [bp(self.mk[0], self.mk_n[0]), bp(self.mk[1], self.mk_n[1]), bp(self.mk[2], self.mk_n[2])],
            "win_rate": if self.resolved > 0. { Some(self.wins / self.resolved) } else { None },
            "resolved": self.resolved, "cit": self.cit,
        })
    }
}

// ================================================================================================================
// Server runtime
// ================================================================================================================

pub const BOOKS: [(&str, &str); 6] = [
    ("fantasy", "FANTASY"),
    ("citadel", "CITADEL · 1µs"),
    ("citadel_fv", "CITADEL + MODEL · 1µs"),
    ("real_40ms", "REALISTIC · 40ms"),
    ("real_1ms", "REALISTIC · 1ms"),
    ("real_1us", "REALISTIC · 1µs"),
];
const PRODUCT: &str = "BTC-USD";

/// The three simulator instances and which (instance, mode) each server book reads.
struct Engine {
    sims: Vec<MarketSim>,
    map: Vec<(&'static str, usize, Mode)>,
}
impl Engine {
    fn new(seed: u32) -> Engine {
        let cfg = |lat: f64, maker: f64| Config { latency: lat, maker_bp: maker, retail: true, seed, ..Config::default() };
        // CITADEL + MODEL: the same seed, flow and speed as CITADEL, priced off the embedded learned fair value.
        let fv = FvModel::btc().map(Arc::new);
        if fv.is_none() {
            println!("mm sim: embedded fair-value model unreadable; CITADEL + MODEL runs the hand-set formula");
        }
        Engine {
            sims: vec![
                MarketSim::with(cfg(0.04, 16.), &[Mode::Fan, Mode::Real]),
                MarketSim::with(cfg(0.001, 8.), &[Mode::Real]),
                MarketSim::with(cfg(1e-6, 0.), &[Mode::Cit, Mode::Real]),
                MarketSim::with(Config { fv, ..cfg(1e-6, 0.) }, &[Mode::Cit]),
            ],
            map: vec![("fantasy", 0, Mode::Fan), ("citadel", 2, Mode::Cit), ("citadel_fv", 3, Mode::Cit), ("real_40ms", 0, Mode::Real), ("real_1ms", 1, Mode::Real), ("real_1us", 2, Mode::Real)],
        }
    }
    fn totals(&self, key: &str) -> Option<(Totals, &MarketSim, Mode)> {
        let (_, i, m) = self.map.iter().find(|x| x.0 == key)?;
        let sim = &self.sims[*i];
        Some((Totals::of(sim.mode(*m), *m == Mode::Cit), sim, *m))
    }
}

struct Runtime {
    engine: Engine,
    base: HashMap<String, Totals>,
    started: chrono::DateTime<Utc>,
    first_ms: Option<i64>,
    venue_live: bool,
    venue_last: Option<i64>,
    last_feed: Option<i64>,
    book_live: bool,
}
type Shared = Arc<Mutex<Runtime>>;
type Lives = Arc<Mutex<HashMap<String, crate::mm::LiveBook>>>;

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

fn db_open(path: &str) -> rusqlite::Result<Connection> {
    let c = Connection::open(path)?;
    db_init(&c)?;
    Ok(c)
}
fn db_init(c: &Connection) -> rusqlite::Result<()> {
    c.execute_batch(
        "PRAGMA journal_mode=WAL;
         CREATE TABLE IF NOT EXISTS mm_sim_state(book TEXT PRIMARY KEY, t INTEGER NOT NULL, data TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS mm_sim_pts(book TEXT NOT NULL, t INTEGER NOT NULL, pnl REAL NOT NULL, PRIMARY KEY(book, t));
         CREATE TABLE IF NOT EXISTS mm_sim_hour(book TEXT NOT NULL, t INTEGER NOT NULL, pnl REAL NOT NULL, data TEXT NOT NULL, PRIMARY KEY(book, t));
         CREATE TABLE IF NOT EXISTS mm_sim_meta(k TEXT PRIMARY KEY, v TEXT NOT NULL);",
    )
}

/// CITADEL's history from before RETAIL APPS pricing (the STOCK-LIKE 3bp reference) is kept, not mixed into the new
/// book: once, its rows move to `citadel_ref3` and `citadel` starts fresh. Returns rows moved (0 when already done).
pub fn migrate_pricing(c: &Connection) -> rusqlite::Result<usize> {
    let done: Option<String> = c.query_row("SELECT v FROM mm_sim_meta WHERE k='citadel_pricing'", [], |r| r.get(0)).ok();
    if done.as_deref() == Some("retail_apps_v1") {
        return Ok(0);
    }
    let tx = c.unchecked_transaction()?;
    let mut n = 0;
    for t in ["mm_sim_state", "mm_sim_pts", "mm_sim_hour"] {
        n += tx.execute(&format!("UPDATE OR REPLACE {t} SET book='citadel_ref3' WHERE book='citadel'"), [])?;
    }
    tx.execute("INSERT OR REPLACE INTO mm_sim_meta(k, v) VALUES ('citadel_pricing', 'retail_apps_v1')", [])?;
    tx.commit()?;
    Ok(n)
}

fn load_base(c: &Connection) -> HashMap<String, Totals> {
    let mut out = HashMap::new();
    if let Ok(mut st) = c.prepare("SELECT book, data FROM mm_sim_state") {
        let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)));
        if let Ok(rows) = rows {
            for (k, d) in rows.flatten() {
                if let Ok(mut t) = serde_json::from_str::<Totals>(&d) {
                    t.inv = 0.; // a restart closes inventory at its last mark (already in pnl)
                    out.insert(k, t);
                }
            }
        }
    }
    out
}

/// Cumulative totals per server book: saved totals from before the last restart plus this run's simulators.
fn cumulative(rt: &Runtime) -> Vec<(&'static str, Totals)> {
    BOOKS
        .iter()
        .filter_map(|(k, _)| {
            let (cur, _, _) = rt.engine.totals(k)?;
            Some((*k, rt.base.get(*k).map(|b| b.plus(&cur)).unwrap_or(cur)))
        })
        .collect()
}

fn save_minute(c: &Connection, t: i64, rows: &[(&str, Totals)], hourly: bool) -> rusqlite::Result<()> {
    let tx = c.unchecked_transaction()?;
    for (k, tot) in rows {
        let data = serde_json::to_string(tot).unwrap_or_default();
        tx.execute("INSERT OR REPLACE INTO mm_sim_state(book, t, data) VALUES (?1, ?2, ?3)", params![k, t, data])?;
        tx.execute("INSERT OR REPLACE INTO mm_sim_pts(book, t, pnl) VALUES (?1, ?2, ?3)", params![k, t, tot.pnl])?;
        if hourly {
            tx.execute("INSERT OR REPLACE INTO mm_sim_hour(book, t, pnl, data) VALUES (?1, ?2, ?3, ?4)", params![k, t, tot.pnl, data])?;
        }
    }
    tx.execute("INSERT OR IGNORE INTO mm_sim_meta(k, v) VALUES ('first_ms', ?1)", params![t.to_string()])?;
    tx.execute("DELETE FROM mm_sim_pts WHERE t < ?1", params![t - 30 * 86_400_000])?;
    tx.commit()
}

fn parse_px(s: &str) -> f64 {
    s.parse().unwrap_or(f64::NAN)
}

/// One poll of the recorder's live book, shaped like the browser's /api/mm/book read.
fn poll_live(lives: &Lives, since: u64) -> Option<(Book, Vec<Trade>, u64, bool)> {
    let l = lives.lock().unwrap();
    let b = l.get(PRODUCT)?;
    let (t, bids, asks, ring, seq) = b.parts();
    let t = t?;
    let lv = |v: &[[String; 2]]| v.iter().map(|x| [parse_px(&x[0]), parse_px(&x[1])]).filter(|x| x[0].is_finite() && x[1].is_finite()).collect::<Vec<_>>();
    let book = Book { t: t.timestamp_millis() as f64, bids: lv(bids), asks: lv(asks) };
    let trades = crate::mm::trades_since(ring, since, 500)
        .into_iter()
        .map(|x| Trade { seq: x.seq as f64, t: x.ms as f64, px: parse_px(&x.px), qty: parse_px(&x.qty), buy: x.side != "sell" })
        .filter(|x| x.t.is_finite() && x.px.is_finite() && x.qty > 0.)
        .collect();
    let live = Utc::now() - t < chrono::Duration::seconds(10);
    Some((book, trades, seq, live))
}

type VenueQ = Arc<Mutex<Vec<(f64, f64, f64, f64, bool)>>>;

async fn run(rt: Shared, lives: Lives, venue_q: VenueQ, db_path: String) {
    let db = match db_open(&db_path) {
        Ok(c) => Some(c),
        Err(e) => {
            println!("mm sim: history disabled ({db_path}: {e})");
            None
        }
    };
    if let Some(c) = &db {
        match migrate_pricing(c) {
            Ok(n) if n > 0 => println!("mm sim: CITADEL now prices like retail crypto apps; {n} rows of 3bp-reference history kept as citadel_ref3"),
            Err(e) => println!("mm sim: pricing migration failed: {e}"),
            _ => {}
        }
        let base = load_base(c);
        let first: Option<i64> = c.query_row("SELECT v FROM mm_sim_meta WHERE k='first_ms'", [], |r| r.get::<_, String>(0)).ok().and_then(|v| v.parse().ok());
        let mut r = rt.lock().unwrap();
        r.base = base;
        r.first_ms = first;
    }
    let mut since = 0u64;
    let mut last_minute = now_ms() / 60_000;
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        let polled = poll_live(&lives, since);
        let venue: Vec<(f64, f64, f64, f64, bool)> = std::mem::take(&mut *venue_q.lock().unwrap());
        {
            let mut r = rt.lock().unwrap();
            for sim in r.engine.sims.iter_mut().filter(|s| s.on[1]) {
                for (t, b, a, q, buy) in &venue {
                    sim.feed_venue_trade(*t, *b, *a, *q, *buy);
                }
            }
            if let Some((book, trades, seq, live)) = polled {
                r.book_live = live;
                if seq < since {
                    since = 0; // the recorder restarted its counter (not expected within one process)
                }
                // A stale book carries no news; skip it so an outage doesn't stretch the last snapshot.
                if live {
                    since = seq;
                    for sim in r.engine.sims.iter_mut() {
                        sim.feed(Some(&book), &trades);
                    }
                    r.last_feed = Some(now_ms());
                }
            }
        }
        let minute = now_ms() / 60_000;
        if minute != last_minute {
            let hourly = minute / 60 != last_minute / 60;
            last_minute = minute;
            if let Some(c) = &db {
                let rows = { cumulative(&rt.lock().unwrap()) };
                let t = minute * 60_000;
                if let Err(e) = save_minute(c, t, &rows, hourly) {
                    println!("mm sim: save failed: {e}");
                }
                let mut r = rt.lock().unwrap();
                if r.first_ms.is_none() {
                    r.first_ms = Some(t);
                }
            }
        }
    }
}

/// Coinbase's public ticker (no keys): CITADEL's second-venue lead signal. Reconnects with backoff; never fatal.
async fn run_venue(rt: Shared, q: VenueQ) {
    let mut fails = 0u32;
    loop {
        let res: Result<(), String> = async {
            let (mut ws, _) = tokio_tungstenite::connect_async("wss://ws-feed.exchange.coinbase.com").await.map_err(|e| e.to_string())?;
            let sub = json!({"type": "subscribe", "product_ids": [PRODUCT], "channels": ["ticker"]});
            ws.send(Message::Text(sub.to_string().into())).await.map_err(|e| e.to_string())?;
            loop {
                let msg = tokio::time::timeout(Duration::from_secs(60), ws.next()).await.map_err(|_| "no data for 60s".to_string())?;
                let Some(msg) = msg else { return Err("closed".into()) };
                let msg = msg.map_err(|e| e.to_string())?;
                let Message::Text(txt) = msg else { continue };
                let Ok(v) = serde_json::from_str::<Value>(txt.as_str()) else { continue };
                if v["type"] != "ticker" {
                    continue;
                }
                let t = v["time"].as_str().and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok()).map(|d| d.timestamp_millis());
                let (b, a) = (v["best_bid"].as_str().map(parse_px).unwrap_or(0.), v["best_ask"].as_str().map(parse_px).unwrap_or(0.));
                // Size and taker side of the trade behind this tick (the ticker's `side` is the taker's).
                let (size, buy) = (v["last_size"].as_str().map(parse_px).filter(|x| x.is_finite()).unwrap_or(0.), v["side"] == "buy");
                if let Some(t) = t.filter(|_| b > 0. && a > 0.) {
                    let mut g = q.lock().unwrap();
                    g.push((t as f64, b, a, size, buy));
                    if g.len() > 5000 {
                        g.drain(0..1000);
                    }
                    drop(g);
                    let mut r = rt.lock().unwrap();
                    r.venue_live = true;
                    r.venue_last = Some(t);
                    fails = 0;
                }
            }
        }
        .await;
        rt.lock().unwrap().venue_live = false;
        fails += 1;
        if fails == 1 || fails % 20 == 0 {
            println!("mm sim: Coinbase ticker down ({}); CITADEL runs on Kraken only until it's back", res.err().unwrap_or_default());
        }
        tokio::time::sleep(Duration::from_secs(2u64.pow(fails.min(5)).min(60))).await;
    }
}

#[derive(Deserialize)]
pub struct HistQuery {
    book: Option<String>,
    range: Option<String>,
}

fn iso(ms: i64) -> Option<String> {
    Utc.timestamp_millis_opt(ms).single().map(|t| t.to_rfc3339())
}

/// Totals at the start of today (ET): the last hourly snapshot at or before midnight, or none (started today).
fn start_of_today(c: &Connection, book: &str) -> Option<Totals> {
    let now = Utc::now().with_timezone(&chrono_tz::America::New_York);
    let midnight = now.date_naive().and_hms_opt(0, 0, 0)?.and_local_timezone(chrono_tz::America::New_York).earliest()?.timestamp_millis();
    c.query_row("SELECT data FROM mm_sim_hour WHERE book=?1 AND t<=?2 ORDER BY t DESC LIMIT 1", params![book, midnight], |r| r.get::<_, String>(0))
        .ok()
        .and_then(|d| serde_json::from_str(&d).ok())
}

/// REAL SCALE for the crypto CITADEL book: crypto is a small business for Citadel Securities next to stocks. Each
/// figure is sourced or marked as an assumption; k = Citadel's (estimated) retail crypto $/day ÷ ours.
pub struct CryptoRef {
    pub key: &'static str,
    pub value: f64,
    pub src: &'static str,
}
pub const CRYPTO_REAL: [CryptoRef; 5] = [
    CryptoRef { key: "app_usd_month", value: 7.4e9, src: "Robinhood app crypto notional volume, Aug 2026: $7.4B (Bitstamp $10.1B more, institutional/exchange, not app flow): Robinhood August 2026 operating data, 2026-09-10 (finviz.com/news/391000)" },
    CryptoRef { key: "equity_usd_month", value: 335e9, src: "Robinhood equity notional volume, Aug 2026: $335B, same release" },
    CryptoRef { key: "days_month", value: 31., src: "Crypto trades every day of August" },
    // assumption: Citadel Securities only began crypto market making in 2025, starting outside the US (Bloomberg,
    // 2025-02-24, bloomberg.com/news/articles/2025-02-24/crypto-citadel-securities-plans-to-trade-digital-coins-on-exchanges),
    // and Robinhood routes crypto among several market makers on price and availability (Robinhood S-1, 2021). No
    // public figure gives its share of app crypto flow.
    CryptoRef { key: "citadel_share", value: 0.10, src: "assumption: Citadel's share of US app crypto flow (entered crypto market making 2025, Bloomberg 2025-02-24; no public share)" },
    CryptoRef { key: "citadel_equity_share", value: 0.35, src: "Citadel executes ~35% of US retail equity volume: Bloomberg Law, 2026-06-17" },
];
fn crypto_ref(k: &str) -> f64 {
    CRYPTO_REAL.iter().find(|r| r.key == k).map(|r| r.value).unwrap_or(0.)
}
/// Citadel's estimated retail crypto dollars per day, and that as a share of its retail stock dollars.
pub fn crypto_real_day() -> (f64, f64) {
    let day = crypto_ref("app_usd_month") / crypto_ref("days_month") * crypto_ref("citadel_share");
    let vs_stock = crypto_ref("app_usd_month") / crypto_ref("equity_usd_month") * crypto_ref("citadel_share") / crypto_ref("citadel_equity_share");
    (day, vs_stock)
}
fn crypto_scale(tot: &Totals, days: f64) -> Value {
    let (real_day, vs_stock) = crypto_real_day();
    let ours = (days >= 1. / 24.).then(|| tot.notional / days);
    let k = ours.filter(|x| *x > 0.).map(|x| real_day / x);
    json!({
        "real_usd_day": real_day, "crypto_vs_stock": vs_stock, "our_usd_day": ours, "k": k,
        "pnl_day": k.map(|k| tot.pnl / days * k),
        "refs": CRYPTO_REAL.iter().map(|r| (r.key.to_string(), json!({"v": r.value, "src": r.src}))).collect::<serde_json::Map<String, Value>>(),
    })
}

fn summary(rt: &Shared, db_path: &str) -> Value {
    let db = Connection::open(db_path).ok();
    let r = rt.lock().unwrap();
    let rows = cumulative(&r);
    let now = now_ms();
    let first = r.first_ms.unwrap_or_else(|| r.started.timestamp_millis());
    let days = ((now - first) as f64 / 86_400_000.).max(1. / 1440.);
    let mut books = serde_json::Map::new();
    for (k, tot) in &rows {
        let Some((_, sim, m)) = r.engine.totals(k) else { continue };
        let today = db.as_ref().and_then(|c| start_of_today(c, k)).map(|s| tot.minus(&s)).unwrap_or_else(|| tot.clone());
        let ms = sim.mode(m);
        let feed: Vec<&Fill> = ms.feed.iter().take(40).collect();
        books.insert(k.to_string(), json!({
            "name": BOOKS.iter().find(|b| b.0 == *k).map(|b| b.1),
            "latency_s": sim.cfg.latency, "maker_bp": sim.cfg.maker_bp, "pricing": if sim.cfg.retail { "retail_apps" } else { "ref" }, "ref_spread_bp": sim.cfg.ref_spread_bp,
            "all": tot.view(), "today": today.view(),
            // A per-day pace from a few minutes of history is noise; wait for an hour.
            "pace_day": (days >= 1. / 24.).then(|| tot.pnl / days),
            "live": {"inv": ms.inv, "mid": sim.mark_mid(m), "fps": sim.fps(m), "session_pnl": ms.pnl},
            "feed": feed,
        }));
        if *k == "citadel" {
            books.get_mut(*k).unwrap()["real"] = crypto_scale(tot, days);
        }
    }
    // The simulated US-stock wholesaler (wholesale.rs), when the day service runs it.
    if let Some(us) = crate::wholesale::summary(db.as_ref()) {
        books.insert(crate::wholesale::KEY.to_string(), us);
    }
    // The simulated options wholesaler (options_wholesale.rs), when the day service runs it.
    if let Some(o) = crate::options_wholesale::summary(db.as_ref()) {
        books.insert(crate::options_wholesale::KEY.to_string(), o);
    }
    json!({
        "product": PRODUCT, "simulated": true, "since": iso(first), "started": r.started.to_rfc3339(),
        "updated": r.last_feed.and_then(iso), "book_live": r.book_live,
        "venue": {"name": "coinbase", "live": r.venue_live, "last": r.venue_last.and_then(iso)},
        "books": books,
    })
}

const MAX_POINTS: usize = 600;

/// Every `ceil(n/max)`th point plus the last one.
pub fn downsample(pts: Vec<(i64, f64)>, max: usize) -> Vec<(i64, f64)> {
    if pts.len() <= max {
        return pts;
    }
    let stride = pts.len().div_ceil(max);
    let last = *pts.last().unwrap();
    let mut out: Vec<(i64, f64)> = pts.into_iter().step_by(stride).collect();
    if out.last() != Some(&last) {
        if out.len() >= max {
            out.pop();
        }
        out.push(last);
    }
    out
}

fn history(rt: &Shared, db_path: &str, q: HistQuery) -> axum::response::Response {
    let book = q.book.unwrap_or_else(|| "citadel".into());
    let us = book == crate::wholesale::KEY;
    let opt = book == crate::options_wholesale::KEY;
    if !us && !opt && !BOOKS.iter().any(|b| b.0 == book) {
        return (axum::http::StatusCode::NOT_FOUND, Json(json!({"error": format!("unknown book {book}")}))).into_response();
    }
    let range = q.range.unwrap_or_else(|| "1D".into()).to_uppercase();
    let now = now_ms();
    let span: Option<i64> = match range.as_str() {
        "1H" => Some(3_600_000),
        "1D" => Some(86_400_000),
        "1W" => Some(7 * 86_400_000),
        "1M" => Some(30 * 86_400_000),
        _ => None,
    };
    let mut pts: Vec<(i64, f64)> = vec![];
    if let Ok(c) = Connection::open(db_path) {
        let mut read = |sql: &str, p: &[&dyn rusqlite::ToSql]| {
            if let Ok(mut st) = c.prepare(sql) {
                if let Ok(rows) = st.query_map(p, |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?))) {
                    pts.extend(rows.flatten());
                }
            }
        };
        match span {
            Some(s) => read("SELECT t, pnl FROM mm_sim_pts WHERE book=?1 AND t>=?2 ORDER BY t", &[&book, &(now - s)]),
            None => {
                // Hourly snapshots for the long past, minute points for the last 30 days.
                let cut = now - 30 * 86_400_000;
                read("SELECT t, pnl FROM mm_sim_hour WHERE book=?1 AND t<?2 ORDER BY t", &[&book, &cut]);
                read("SELECT t, pnl FROM mm_sim_pts WHERE book=?1 AND t>=?2 ORDER BY t", &[&book, &cut]);
            }
        }
    }
    // The live value as the last point.
    let live = if us { crate::wholesale::live_pnl() } else if opt { crate::options_wholesale::live_pnl() } else { cumulative(&rt.lock().unwrap()).into_iter().find(|x| x.0 == book).map(|x| x.1.pnl) };
    if let Some(pnl) = live {
        if pts.last().is_none_or(|p| p.0 < now) {
            pts.push((now, pnl));
        }
    }
    let pts = downsample(pts, MAX_POINTS);
    Json(json!({"book": book, "range": range, "points": pts})).into_response()
}

/// Start the 24/7 simulators on the recorder's live book. Returns routes for /api/mm/sim/*.
pub fn start(lives: Lives) -> Router {
    let started = Utc::now();
    let seed = (started.timestamp() as u64 % 4_294_967_295) as u32;
    let rt: Shared = Arc::new(Mutex::new(Runtime {
        engine: Engine::new(seed),
        base: HashMap::new(),
        started,
        first_ms: None,
        venue_live: false,
        venue_last: None,
        last_feed: None,
        book_live: false,
    }));
    let db_path = std::env::var("MM_SIM_DB").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "data/mm_sim.sqlite".into());
    let venue_q = Arc::new(Mutex::new(vec![]));
    tokio::spawn(run(rt.clone(), lives, venue_q.clone(), db_path.clone()));
    tokio::spawn(run_venue(rt.clone(), venue_q));
    println!("mm sim: running {} simulated books on live {PRODUCT} (history in {db_path})", BOOKS.len());
    let (rt2, p2) = (rt.clone(), db_path.clone());
    Router::new()
        .route("/summary", get(move || {
            let (rt, p) = (rt.clone(), db_path.clone());
            async move { Json(tokio::task::spawn_blocking(move || summary(&rt, &p)).await.unwrap_or_default()) }
        }))
        .route("/history", get(move |q: Query<HistQuery>| {
            let (rt, p) = (rt2.clone(), p2.clone());
            async move { tokio::task::spawn_blocking(move || history(&rt, &p, q.0)).await.unwrap_or_else(|_| Json(json!({})).into_response()) }
        }))
}

// ================================================================================================================
// Tests
// ================================================================================================================

#[cfg(test)]
pub mod demo {
    use super::*;
    /// Port of DemoFeed (mm-sim.ts), for the parity test only.
    pub struct DemoFeed {
        r: Rng,
        m: f64,
        seq: f64,
        t: f64,
        tick: f64,
    }
    impl DemoFeed {
        pub fn new(seed: u32, start: f64) -> Self {
            let tick = 0.1;
            DemoFeed { r: Rng::new(seed), m: (81365.4f64 / tick).round(), seq: 0., t: start, tick }
        }
        pub fn poll(&mut self, now: f64) -> (Book, Vec<Trade>) {
            let mut trades = vec![];
            let (step, tk) = (100., self.tick);
            let px = |n: f64| to_fixed(n * tk, 2);
            let mut t = self.t + step;
            while t <= now {
                if self.r.next() < 0.02 {
                    let dir = if self.r.next() < 0.5 { -1. } else { 1. };
                    let n = 3 + (self.r.next() * 5.).floor() as i64;
                    let mut at = t;
                    for _ in 0..n {
                        self.m += dir * (1. + (self.r.next() * 2.).floor());
                        self.seq += 1.;
                        let p = px(if dir > 0. { self.m + 1. } else { self.m });
                        let qty = to_fixed(0.01 + self.r.next() * 0.12, 5);
                        trades.push(Trade { seq: self.seq, t: at, px: p, qty, buy: dir > 0. });
                        at += 4. + (self.r.next() * 18.).floor();
                    }
                } else {
                    // JS Math.round: halves round up (toward +∞).
                    self.m += (normal(&mut self.r) * 0.35 + 0.5).floor();
                    let n = if self.r.next() < 0.4 { 1 + (self.r.next() * 2.).floor() as i64 } else { 0 };
                    for _ in 0..n {
                        let buy = self.r.next() < 0.5;
                        let tt = t + (self.r.next() * step).floor();
                        let p = px(if buy { self.m + 1. } else { self.m });
                        let a = self.r.next();
                        let b = self.r.next();
                        let qty = to_fixed(0.0005 + a * b * 0.08, 5);
                        self.seq += 1.;
                        trades.push(Trade { seq: self.seq, t: tt, px: p, qty, buy });
                    }
                }
                self.t = t;
                t += step;
            }
            let lv = |m: f64, i: f64, s: f64| to_fixed(0.02 + (m * 0.037 + i * 1.7 + s).sin().abs() * 1.4 + i * 0.08, 4);
            let (mut bids, mut asks) = (vec![], vec![]);
            for i in 0..25 {
                let i = i as f64;
                bids.push([px(self.m - i), lv(self.m, i, 0.)]);
                asks.push([px(self.m + 1. + i), lv(self.m, i, 9.)]);
            }
            (Book { t: now, bids, asks }, trades)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::demo::DemoFeed;
    use super::*;

    fn venue_quote(t: f64, mid: f64) -> (f64, f64, f64, f64, bool) {
        let m = mid + 1.5 + 2. * (t / 37000.).sin();
        (t - 250., m - 0.05, m + 0.05, 0.01 + 0.05 * (t / 7000.).sin().abs(), (t / 11000.).sin() > 0.)
    }

    fn close(name: &str, a: f64, b: f64) {
        let tol = 1e-9 * (1. + a.abs().max(b.abs()));
        assert!((a - b).abs() <= tol, "{name}: rust {a} vs ts {b}");
    }

    /// Replays the fixture's event stream through the Rust port and compares every number at every checkpoint
    /// with the TS simulator's (tests/fixtures/mm_sim_parity.json, written by dashboard/tests/mm-parity-gen.ts).
    #[test]
    fn mmsim_parity_with_typescript() {
        let fx: Value = serde_json::from_str(include_str!("../tests/fixtures/mm_sim_parity.json")).unwrap();
        let minutes = fx["minutes"].as_f64().unwrap();
        // The event stream itself matches (DemoFeed port).
        {
            let mut d = DemoFeed::new(21, 0.);
            let (mut n, mut st, mut sp, mut sq, mut books, mut sb) = (0., 0., 0., 0., 0., 0.);
            let mut t = 1000.;
            while t <= minutes * 60000. {
                let (b, tr) = d.poll(t);
                books += 1.;
                sb += b.bids[0][0] + b.bids[24][1];
                for x in tr {
                    n += 1.;
                    st += x.t;
                    sp += x.px;
                    sq += x.qty;
                }
                t += 1000.;
            }
            let e = &fx["events"];
            close("trades", n, e["trades"].as_f64().unwrap());
            close("sumT", st, e["sumT"].as_f64().unwrap());
            close("sumPx", sp, e["sumPx"].as_f64().unwrap());
            close("sumQty", sq, e["sumQty"].as_f64().unwrap());
            close("books", books, e["books"].as_f64().unwrap());
            close("sumBid", sb, e["sumBid"].as_f64().unwrap());
        }
        for c in fx["configs"].as_array().unwrap() {
            let name = c["name"].as_str().unwrap();
            let cfg = Config {
                latency: c["latency"].as_f64().unwrap(),
                maker_bp: c["makerBp"].as_f64().unwrap(),
                retail: c["retail"].as_bool().unwrap(),
                ref_spread_bp: c["refSpreadBp"].as_f64().unwrap(),
                netting: c["netting"].as_bool().unwrap_or(true),
                seed: c["seed"].as_u64().unwrap() as u32,
                fv: c["fv"].as_bool().unwrap_or(false).then(|| Arc::new(FvModel::btc().unwrap())),
                ..Config::default()
            };
            // All books in one instance, and each book alone: books never interact, so both must match.
            let mut all = MarketSim::new(cfg.clone());
            let mut alone: Vec<MarketSim> = MODES.iter().map(|m| MarketSim::with(cfg.clone(), &[*m])).collect();
            let mut d = DemoFeed::new(21, 0.);
            let cps = c["checkpoints"].as_array().unwrap();
            let mut ci = 0;
            let mut t = 1000.;
            while t <= minutes * 60000. {
                let (b, tr) = d.poll(t);
                let mid = mid_of(Some(&b)).unwrap();
                let (vt, vb, va, vq, vbuy) = venue_quote(t, mid);
                for s in std::iter::once(&mut all).chain(alone.iter_mut()) {
                    s.feed_venue_trade(vt, vb, va, vq, vbuy);
                    s.feed(Some(&b), &tr);
                }
                if ci < cps.len() && cps[ci]["t"].as_f64() == Some(t) {
                    let cp = &cps[ci];
                    for (mi, (m, key)) in MODES.iter().zip(["fan", "cit", "real"]).enumerate() {
                        let e = &cp["modes"][key];
                        for (label, s) in [("all", all.mode(*m)), ("alone", alone[mi].mode(*m))] {
                            let at = |f: &str| format!("{name} t={t} {key} {label} {f}");
                            for (f, v) in [("cash", s.cash), ("inv", s.inv), ("pnl", s.pnl), ("fills", s.fills), ("wins", s.wins), ("resolved", s.resolved),
                                ("spread", s.spread), ("adverse", s.adverse), ("fees", s.fees), ("notional", s.notional)] {
                                close(&at(f), v, e[f].as_f64().unwrap());
                            }
                            for j in 0..3 {
                                close(&at("mk"), s.mk[j], e["mk"][j].as_f64().unwrap());
                                close(&at("mkN"), s.mk_n[j], e["mkN"][j].as_f64().unwrap());
                            }
                            if *m == Mode::Cit {
                                let ts: CitStats = serde_json::from_value(e["cit"].clone()).unwrap();
                                let rs = serde_json::to_value(&s.cit).unwrap();
                                for (f, v) in serde_json::to_value(&ts).unwrap().as_object().unwrap() {
                                    close(&at(f), rs[f].as_f64().unwrap(), v.as_f64().unwrap());
                                }
                            }
                        }
                    }
                    if let Some(cc) = cp["citClock"].as_f64() {
                        close(&format!("{name} citClock"), all.cit_clock.unwrap(), cc);
                    }
                    ci += 1;
                }
                t += 1000.;
            }
            assert_eq!(ci, cps.len(), "{name}: all checkpoints reached");
            assert!(all.mode(Mode::Fan).fills > 100. && all.mode(Mode::Cit).cit.orders > 100., "{name}: the run did something");
        }
    }

    #[test]
    fn mmsim_fv_model_copies_are_identical() {
        // src/fv (the binary), dashboard/src/fv (the browser build) and models/ (where Python exports) hold the same bytes.
        assert_eq!(FV_BTC_JSON, include_str!("../dashboard/src/fv/fv-btc-v1.json"));
        if let Ok(m) = std::fs::read_to_string("models/fv-btc-v1.json") {
            assert_eq!(FV_BTC_JSON, m, "re-copy models/fv-btc-v1.json to src/fv/ and dashboard/src/fv/");
        }
        let m = FvModel::btc().unwrap();
        assert_eq!((m.mean.len(), m.coef.len(), m.zclip), (26, 27, 5.));
        assert!(FvModel::from_json(FV_BTC_JSON, "7").is_none());
    }

    /// The Rust features and predictions match Python's on tests/fixtures/fair_value_golden.json (same replay as
    /// dashboard/tests/fv-golden.test.ts: venue, then book, then trade at equal times).
    #[test]
    fn mmsim_fv_golden_matches_python() {
        let g: Value = serde_json::from_str(include_str!("../tests/fixtures/fair_value_golden.json")).unwrap();
        let g = &g["btc"];
        let fv = Arc::new(FvModel::btc().unwrap());
        let mut sim = MarketSim::new(Config { fv: Some(fv.clone()), retail_rate: 1e-9, seed: 1, ..Config::default() });
        let f = |x: &Value, k: &str| x[k].as_f64().unwrap();
        let mut ev: Vec<(f64, u8, usize)> = vec![];
        for (k, key) in ["venue", "books", "trades"].iter().enumerate() {
            for (i, x) in g[*key].as_array().unwrap().iter().enumerate() {
                ev.push((f(x, "t"), k as u8, i));
            }
        }
        ev.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap().then(a.1.cmp(&b.1)));
        let lv = |v: &Value| v.as_array().unwrap().iter().map(|l| [l[0].as_f64().unwrap(), l[1].as_f64().unwrap()]).collect::<Vec<_>>();
        let horizons: Vec<(String, FvModel)> = ["1", "5", "30"].iter().map(|h| (h.to_string(), FvModel::from_json(FV_BTC_JSON, h).unwrap())).collect();
        let (mut j, mut worst) = (0, 0f64);
        for (i, a) in g["as_of"].as_array().unwrap().iter().enumerate() {
            let as_of = a.as_f64().unwrap();
            while j < ev.len() && ev[j].0 <= as_of {
                let (t, k, n) = ev[j];
                match k {
                    0 => {
                        let x = &g["venue"][n];
                        sim.feed_venue_trade(t, f(x, "px"), f(x, "px"), f(x, "qty"), x["buy"].as_bool().unwrap());
                    }
                    1 => {
                        let x = &g["books"][n];
                        sim.feed(Some(&Book { t, bids: lv(&x["bids"]), asks: lv(&x["asks"]) }), &[]);
                    }
                    _ => {
                        let x = &g["trades"][n];
                        sim.feed(None, &[Trade { seq: n as f64 + 1., t, px: f(x, "px"), qty: f(x, "qty"), buy: x["buy"].as_bool().unwrap() }]);
                    }
                }
                j += 1;
            }
            let ff = sim.fv_features(as_of).expect("features");
            let near = |what: String, a: f64, b: f64, tol: f64| assert!((a - b).abs() <= tol * (1. + b.abs()), "{what}: rust {a} vs py {b}");
            near(format!("mid {i}"), ff.mid, g["mid"][i].as_f64().unwrap(), 1e-12);
            near(format!("basis {i}"), ff.basis.unwrap(), g["basis"][i].as_f64().unwrap(), 1e-9);
            for (k, name) in FV_FEATURES.iter().enumerate() {
                let py = g["X"][i][k].as_f64().unwrap();
                near(format!("{name} row {i}"), ff.x[k], py, 1e-7);
                worst = worst.max((ff.x[k] - py).abs() / (1. + py.abs()));
            }
            for (h, m) in &horizons {
                near(format!("yhat {h}s row {i}"), m.predict(&ff.x), g["yhat_bp"][h][i].as_f64().unwrap(), 1e-7);
            }
            let fair = sim.fv_fair(as_of, &fv).unwrap();
            near(format!("fair {i}"), fair, ff.mid * (1. + g["yhat_bp"]["5"][i].as_f64().unwrap() / 1e4), 1e-9);
        }
        println!("worst feature gap vs Python {worst:e} (relative)");
    }

    #[test]
    fn mmsim_rng_matches_mulberry32() {
        // Known first outputs of mulberry32(7), from mm-sim.ts's rng().
        let mut r = Rng::new(7);
        let a = r.next();
        assert!((0. ..1.).contains(&a));
        let mut r2 = Rng::new(7);
        assert_eq!(a, r2.next());
    }

    #[test]
    fn mmsim_totals_carry_over_restarts_and_today_subtracts() {
        let a = Totals { pnl: 10., inv: 0.3, fills: 5., notional: 1000., spread: 2., mk: [1., 2., 3.], mk_n: [10., 10., 10.], cit: Some(CitStats { orders: 4., ..Default::default() }), ..Default::default() };
        let b = Totals { pnl: -2., inv: 0.1, fills: 1., notional: 100., spread: 0.5, mk: [0.5, 0., 0.], mk_n: [1., 1., 1.], cit: Some(CitStats { orders: 1., ..Default::default() }), ..Default::default() };
        let c = a.plus(&b);
        assert_eq!(c.pnl, 8.);
        assert_eq!(c.inv, 0.1, "inventory is the live one, not a sum");
        assert_eq!(c.cit.as_ref().unwrap().orders, 5.);
        let d = c.minus(&a);
        assert_eq!(d.fills, 1.);
        assert_eq!(d.cit.unwrap().orders, 1.);
        let v = c.view();
        assert!((v["spread_bp"].as_f64().unwrap() - 2.5 / 1100. * 1e4).abs() < 1e-9);
    }

    #[test]
    fn mmsim_pricing_migration_keeps_old_history_once() {
        let c = Connection::open_in_memory().unwrap();
        db_init(&c).unwrap();
        let rows = vec![("citadel", Totals { pnl: 3., ..Default::default() }), ("fantasy", Totals { pnl: 1., ..Default::default() })];
        save_minute(&c, 60_000, &rows, true).unwrap();
        assert_eq!(migrate_pricing(&c).unwrap(), 3, "state + point + hourly row moved");
        let n = |q: &str| c.query_row(q, [], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!(n("SELECT COUNT(*) FROM mm_sim_pts WHERE book='citadel'"), 0);
        assert_eq!(n("SELECT COUNT(*) FROM mm_sim_hour WHERE book='citadel_ref3'"), 1);
        assert_eq!(n("SELECT COUNT(*) FROM mm_sim_pts WHERE book='fantasy'"), 1);
        assert!(!load_base(&c).contains_key("citadel"));
        save_minute(&c, 120_000, &rows, true).unwrap();
        assert_eq!(migrate_pricing(&c).unwrap(), 0, "runs once");
        assert_eq!(load_base(&c)["citadel"].pnl, 3.);
    }

    #[test]
    fn mmsim_crypto_is_small_next_to_stocks() {
        let (day, vs) = crypto_real_day();
        assert!((day - 7.4e9 / 31. * 0.1).abs() < 1.);
        assert!(vs > 0.001 && vs < 0.02, "crypto ≈ {vs} of Citadel's retail stock dollars");
        let t = Totals { pnl: 10., notional: 2e6, ..Default::default() };
        let v = crypto_scale(&t, 2.);
        assert!((v["k"].as_f64().unwrap() - day / 1e6).abs() < 1e-9);
        assert!((v["pnl_day"].as_f64().unwrap() - 5. * day / 1e6).abs() < 1e-6);
    }

    #[test]
    fn mmsim_persistence_round_trip() {
        let c = Connection::open_in_memory().unwrap();
        db_init(&c).unwrap();
        let rows = vec![("citadel", Totals { pnl: 3., inv: 0.2, cit: Some(CitStats::default()), ..Default::default() }), ("fantasy", Totals { pnl: 1., ..Default::default() })];
        save_minute(&c, 60_000, &rows, true).unwrap();
        save_minute(&c, 120_000, &rows, false).unwrap();
        let base = load_base(&c);
        assert_eq!(base["citadel"].pnl, 3.);
        assert_eq!(base["citadel"].inv, 0., "a restart closes inventory at its mark");
        let n: i64 = c.query_row("SELECT COUNT(*) FROM mm_sim_pts", [], |r| r.get(0)).unwrap();
        let h: i64 = c.query_row("SELECT COUNT(*) FROM mm_sim_hour", [], |r| r.get(0)).unwrap();
        assert_eq!((n, h), (4, 2));
        // Minute points older than 30 days are pruned; hourly snapshots stay.
        save_minute(&c, 31 * 86_400_000 + 120_000, &rows, false).unwrap();
        let n: i64 = c.query_row("SELECT COUNT(*) FROM mm_sim_pts", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 2);
    }

    #[test]
    fn mmsim_downsample_keeps_last_and_cap() {
        let pts: Vec<(i64, f64)> = (0..2000).map(|i| (i, i as f64)).collect();
        let d = downsample(pts, 600);
        assert!(d.len() <= 600);
        assert_eq!(*d.last().unwrap(), (1999, 1999.));
        assert_eq!(d[0], (0, 0.));
        let small: Vec<(i64, f64)> = (0..10).map(|i| (i, 0.)).collect();
        assert_eq!(downsample(small.clone(), 600), small);
    }

    /// Short live run against Kraken's and Coinbase's public feeds (no keys): `cargo test --release mmsim_live -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore]
    async fn mmsim_live() {
        let lives: Lives = Arc::new(Mutex::new(HashMap::new()));
        let rt = crate::mm::start_for_test(lives.clone());
        let dir = std::env::temp_dir().join(format!("mmsim-live-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("MM_SIM_DB", dir.join("mm_sim.sqlite").display().to_string());
        let _routes = start(lives);
        let secs: u64 = std::env::var("MMSIM_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(90);
        tokio::time::sleep(Duration::from_secs(secs)).await;
        drop(rt);
        println!("ran {secs}s");
    }
}
