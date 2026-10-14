// Crypto mode: runs inside the day-mode process with its own account, database, config and control token.
// 15-minute slots, 24/7, long only.
// - "slow" (Slow breakout) trades the dedicated Alpaca crypto PAPER account: buy when a 15-min close breaks the
//   prior 168h high (max 3 positions, 1/3 equity each, first come), exit on a trailing stop from the peak close.
// - "fast" (top-3 by 1h return), "random" (slow policy, random picks), "random_fast" (fast policy, random picks),
//   "dip", "revert", "trend" (practice strategies), "hold_btc", "hold_all" are simulated
//   with taker fee + half-spread per side.
// The decision rules mirror python/crypto.py (strategy "breakout"); `check-crypto` compares the two replays.
// crypto.toml's optional [books] section adds turnover controls to the practice books (daily entry cap, decision
// cadence, entry/exit thresholds; python/research_crypto_costs.py). Absent, the rules are exactly as described here.
use super::{db_init, event, market_get, num, py_script, put, terminal, val, App, Config, Result, DATA};
use axum::{
    extract::{Query, State},
    http::StatusCode,
    routing::{get, post},
    Json, Router,
};
use chrono::{DateTime, Duration, TimeZone, Timelike, Utc};
use fs2::FileExt;
use rusqlite::{params, Connection};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

pub const STEP: i64 = 15 * 60;
/// Slot work runs from minute 7 of each quarter hour, so it never coincides with stock slot work at :00/:15/...
pub const STAGGER_MIN: u32 = 7;
pub const SIM_FEE: f64 = 0.0025;

// ---------- Pure helpers (unit tested) ----------

/// Alpaca positions/activities use "BTCUSD"; orders and market data use "BTC/USD".
pub fn norm(s: &str) -> String {
    if s.contains('/') {
        s.to_string()
    } else if let Some(base) = s.strip_suffix("USD") {
        format!("{base}/USD")
    } else {
        s.to_string()
    }
}

/// Start of the 15-minute bar containing `t`.
pub fn floor15(t: DateTime<Utc>) -> DateTime<Utc> {
    Utc.timestamp_opt(t.timestamp().div_euclid(STEP) * STEP, 0).unwrap()
}

/// Slot key for a bar start: UTC date + hour + quarter, e.g. "2026-10-12T17q2".
pub fn slot_key(bar: DateTime<Utc>) -> String {
    format!("{}q{}", bar.format("%Y-%m-%dT%H"), bar.minute() / 15)
}

/// Round down to an increment (fractional crypto quantities).
pub fn floor_to(x: f64, inc: f64) -> f64 {
    if inc <= 0. || !x.is_finite() {
        return 0.;
    }
    let d = decimals(inc);
    let v = (x / inc + 1e-9).floor() * inc;
    (v * 10f64.powi(d as i32)).round() / 10f64.powi(d as i32)
}

pub fn decimals(inc: f64) -> usize {
    if inc >= 1. {
        0
    } else {
        ((-inc.log10()) - 1e-9).ceil().max(0.) as usize
    }
}

/// Quantity for a target notional at `px`, padded for the limit band and fee, floored to the trade increment.
pub fn size(notional: f64, px: f64, inc: f64) -> f64 {
    if px <= 0. {
        return 0.;
    }
    floor_to(notional / (px * 1.004), inc)
}

/// Prior-N-bar high at index i (excluding bar i), like python/crypto.py's `np.nanmax(H[i - N:i])`.
pub fn level(highs: &[f64], i: usize, n: usize) -> f64 {
    if i < n {
        return f64::NAN;
    }
    highs[i - n..i].iter().copied().filter(|x| x.is_finite()).fold(f64::NAN, |m, x| if m.is_nan() || x > m { x } else { m })
}

/// Stateless replay of the breakout rule over aligned series (columns = pairs), identical to python/crypto.py.
/// Returns (in_trade, peak) per pair at the last bar.
pub fn replay(closes: &[Vec<f64>], highs: &[Vec<f64>], n: usize, trail: f64, max: usize) -> Vec<(bool, f64)> {
    let pairs = closes.len();
    let len = closes.first().map(|c| c.len()).unwrap_or(0);
    let mut inpos = vec![false; pairs];
    let mut peak = vec![0f64; pairs];
    let mut order: Vec<usize> = vec![];
    for i in n..len {
        let hi: Vec<f64> = (0..pairs).map(|j| level(&highs[j], i, n)).collect();
        for j in 0..pairs {
            let c = closes[j][i];
            if inpos[j] {
                peak[j] = peak[j].max(c);
                if c < peak[j] * (1. - trail) {
                    inpos[j] = false;
                    order.retain(|&x| x != j);
                }
            } else if hi[j].is_finite() && c > hi[j] && order.len() < max {
                inpos[j] = true;
                peak[j] = c;
                order.push(j);
            }
        }
    }
    (0..pairs).map(|j| (inpos[j], peak[j])).collect()
}

/// Deterministic shuffle for the random book (reproducible per slot).
pub fn shuffle<T>(items: &mut [T], seed: &str) {
    let mut x = seed.bytes().fold(0xcbf29ce484222325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3)) | 1;
    for i in (1..items.len()).rev() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        items.swap(i, (x % (i as u64 + 1)) as usize);
    }
}

// ---------- Practice book rules (simulated only, on the 15-minute close grid) ----------

pub const H4: usize = 16; // 4 hours of 15-minute bars
pub const H24: usize = 96; // 24 hours
pub const REVERT_MAX_SLOTS: i64 = 48; // mean-reversion time limit: 12 hours

/// Return over the last `n` bars ending at `i` (NaN without enough history).
pub fn ret(cl: &[f64], i: usize, n: usize) -> f64 {
    if i >= n && cl[i - n] > 0. && cl[i].is_finite() { cl[i] / cl[i - n] - 1. } else { f64::NAN }
}

/// Mean and (population) standard deviation of the `n` closes ending at `i`; None without a full finite window.
pub fn mean_std(cl: &[f64], i: usize, n: usize) -> Option<(f64, f64)> {
    if n == 0 || i + 1 < n { return None; }
    let w = &cl[i + 1 - n..=i];
    if w.iter().any(|x| !x.is_finite()) { return None; }
    let mean = w.iter().sum::<f64>() / n as f64;
    let var = w.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / n as f64;
    Some((mean, var.sqrt()))
}

/// Buy the dip: the `k` pairs with the worst trailing 4h return (worst first).
pub fn dip_pick(closes: &[Vec<f64>], i: usize, k: usize) -> Vec<(usize, f64)> {
    let mut r: Vec<(usize, f64)> = closes.iter().enumerate().map(|(j, cl)| (j, ret(cl, i, H4))).filter(|x| x.1.is_finite()).collect();
    r.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap().then(a.0.cmp(&b.0)));
    r.truncate(k);
    r
}

/// Trend 4h entry: above both the 4h and 24h averages with positive 4h momentum; Some(momentum) when eligible.
pub fn trend_entry(cl: &[f64], i: usize) -> Option<f64> {
    let (ma4, _) = mean_std(cl, i, H4)?;
    let (ma24, _) = mean_std(cl, i, H24)?;
    let r = ret(cl, i, H4);
    (cl[i] > ma4 && cl[i] > ma24 && r > 0.).then_some(r)
}

/// Trend 4h exit: more than `band` below the 4h average (live band 0: back below it), or the average can't be computed.
pub fn trend_exit(cl: &[f64], i: usize, band: f64) -> bool {
    mean_std(cl, i, H4).is_none_or(|(ma4, _)| !(cl[i] >= ma4 * (1. - band)))
}

/// Mean reversion entry: more than `entry_z` (live 2) standard deviations below the 24h mean; Some(z-score) when eligible.
pub fn revert_entry(cl: &[f64], i: usize, entry_z: f64) -> Option<f64> {
    let (mean, sd) = mean_std(cl, i, H24)?;
    let z = if sd > 0. { (cl[i] - mean) / sd } else { 0. };
    (z < -entry_z).then_some(z)
}

/// Mean reversion exit: back at the 24h mean, or held for 12 hours.
pub fn revert_exit(cl: &[f64], i: usize, held_slots: i64) -> Option<&'static str> {
    if held_slots >= REVERT_MAX_SLOTS { return Some("12h time limit"); }
    match mean_std(cl, i, H24) {
        Some((mean, _)) if cl[i] >= mean => Some("back at 24h mean"),
        None => Some("no 24h history"),
        _ => None,
    }
}

/// Random (fast): Fast momentum's policy with random coins. Each slot it swaps out as many coins as Fast momentum
/// did (so both pay the same turnover), picked at random with a per-slot seed, then fills back up to `max`.
pub fn random_fast_swap(held: &[String], pairs: &[String], swaps: usize, max: usize, seed: &str) -> (Vec<String>, Vec<String>) {
    let mut h = held.to_vec();
    h.sort();
    shuffle(&mut h, &format!("{seed}:rf-sell"));
    let sells: Vec<String> = h.into_iter().take(swaps).collect();
    let keep = held.len() - sells.len();
    let mut free: Vec<String> = pairs.iter().filter(|p| !held.contains(p)).cloned().collect();
    shuffle(&mut free, &format!("{seed}:rf-buy"));
    let buys = free.into_iter().take(max.saturating_sub(keep)).collect();
    (sells, buys)
}

// ---------- [books]: opt-in turnover controls (python/research_crypto_costs.py) ----------

/// crypto.toml `[books]`. Every field is optional and absent means today's rule. There is deliberately no
/// `[books.random_fast]`: Random (fast) always takes Fast momentum's cadence and entry cap (see practice_books).
#[derive(Deserialize, Clone, Default, Debug)]
#[serde(deny_unknown_fields)]
pub struct Books {
    /// New entries per UTC day for each of fast, random_fast, dip, trend and revert (research `max_buys`).
    pub max_buys_per_day: Option<usize>,
    #[serde(default)]
    pub fast: FastRules,
    #[serde(default)]
    pub dip: DipRules,
    #[serde(default)]
    pub trend: TrendRules,
    #[serde(default)]
    pub revert: RevertRules,
}

/// Per-book rules. In each, `every_minutes`: decide only on slots whose close is on this many minutes' grid from
/// 00:00 UTC (research `every`); between decisions the book holds and is still marked every slot. A multiple of 15
/// that divides 1440; absent = every 15-minute slot.
#[derive(Deserialize, Clone, Default, Debug)]
#[serde(deny_unknown_fields)]
pub struct FastRules {
    pub every_minutes: Option<u32>,
    /// Enter a top-3 coin only if its 1h return is above this (research fast `thr`); exits unchanged.
    pub min_entry_return_1h: Option<f64>,
}

#[derive(Deserialize, Clone, Default, Debug)]
#[serde(deny_unknown_fields)]
pub struct DipRules {
    pub every_minutes: Option<u32>,
    /// Enter a bottom-3 coin only if its 4h return is below minus this (research dip `thr`).
    pub min_drop_4h: Option<f64>,
    /// Keep a held coin while it is among the worst `keep_rank` 4h performers (research `keep`; live = max_positions).
    pub keep_rank: Option<usize>,
}

#[derive(Deserialize, Clone, Default, Debug)]
#[serde(deny_unknown_fields)]
pub struct TrendRules {
    pub every_minutes: Option<u32>,
    /// Sell only when the close is more than this fraction below the 4h average (research trend `keep`; live 0).
    pub exit_band: Option<f64>,
}

#[derive(Deserialize, Clone, Default, Debug)]
#[serde(deny_unknown_fields)]
pub struct RevertRules {
    pub every_minutes: Option<u32>,
    /// Enter more than this many standard deviations below the 24h mean (research revert `thr`; live 2).
    pub entry_z: Option<f64>,
}

pub const REVERT_Z: f64 = 2.;

impl Books {
    /// Reject values the research never meant (so a typo can't silently stop or distort a book).
    pub fn check(&self, max_positions: usize) -> std::result::Result<(), String> {
        for (name, every) in [("fast", self.fast.every_minutes), ("dip", self.dip.every_minutes), ("trend", self.trend.every_minutes), ("revert", self.revert.every_minutes)] {
            if every.is_some_and(|e| e == 0 || e % 15 != 0 || 1440 % e != 0) {
                return Err(format!("[books.{name}] every_minutes must be a multiple of 15 that divides 1440"));
            }
        }
        let finite = |x: Option<f64>| x.is_none_or(|v| v.is_finite());
        if self.max_buys_per_day == Some(0) { return Err("[books] max_buys_per_day must be at least 1".into()); }
        if self.dip.keep_rank.is_some_and(|k| k < max_positions) { return Err("[books.dip] keep_rank must be >= max_positions".into()); }
        if !finite(self.fast.min_entry_return_1h) || !finite(self.dip.min_drop_4h) { return Err("[books] thresholds must be finite".into()); }
        if self.trend.exit_band.is_some_and(|b| !(0. ..1.).contains(&b)) { return Err("[books.trend] exit_band must be in [0, 1)".into()); }
        if self.revert.entry_z.is_some_and(|z| !(z.is_finite() && z > 0.)) { return Err("[books.revert] entry_z must be > 0".into()); }
        Ok(())
    }
}

/// Whether the slot for the bar starting at `bar` decides: its close (bar + 15 min) is on the `every`-minute grid
/// from 00:00 UTC, like the research's `((T // STEP) + 1) % (every / 15) == 0`. None = every slot.
pub fn decides(bar: i64, every: Option<u32>) -> bool {
    every.is_none_or(|e| (bar + STEP).rem_euclid(e as i64 * 60) == 0)
}

/// UTC day of a slot (its bar start), the day its entries count against.
fn utc_day(bar: i64) -> String {
    Utc.timestamp_opt(bar, 0).unwrap().format("%Y-%m-%d").to_string()
}

/// Entries the book has made on the slot's UTC day. The count is stored in the book itself (`buys_day`, persisted
/// with it in kv), so it survives restarts and starts over on a new UTC day.
fn buys_today(book: &Value, bar: i64) -> usize {
    if book["buys_day"]["day"] == json!(utc_day(bar)) { book["buys_day"]["n"].as_u64().unwrap_or(0) as usize } else { 0 }
}

/// Entries the book may still make today under `cap` (None = unlimited).
pub fn buys_left(book: &Value, bar: i64, cap: Option<usize>) -> usize {
    cap.map_or(usize::MAX, |cap| cap.saturating_sub(buys_today(book, bar)))
}

/// Record `n` entries made this slot. Only written when a cap is set, so books without one keep today's JSON.
pub fn count_buys(book: &mut Value, bar: i64, cap: Option<usize>, n: usize) {
    if cap.is_some() {
        book["buys_day"] = json!({"day":utc_day(bar),"n":buys_today(book, bar) + n});
    }
}

/// Practice books shown next to the real bot: (key, plain name, description). The slow breakout is the real book.
pub const BOOKS_META: &[(&str, &str, &str)] = &[
    ("fast", "Fast momentum", "Holds the 3 coins with the best 1-hour return, re-picked every 15 minutes"),
    ("random", "Random picks", "The slow breakout's timing and trailing stop with randomly chosen coins"),
    ("random_fast", "Random (fast)", "Fast momentum's turnover with randomly chosen coins: its fair luck baseline"),
    ("dip", "Buy the dip", "Holds the 3 coins with the worst 4-hour return; trades only when that set changes"),
    ("revert", "Mean reversion", "Buys coins more than 2 standard deviations below their 24-hour mean; sells back at the mean or after 12 hours"),
    ("trend", "Trend 4h", "Holds up to 3 coins above their 4h and 24h averages with the strongest 4h momentum; sells below the 4h average"),
    ("hold_btc", "Hold BTC", "Bought Bitcoin once at the start"),
    ("hold_all", "Hold all 13", "Bought all 13 coins equally once at the start"),
];

// ---------- Simulated books ----------

pub fn new_book(name: &str, capital: f64) -> Value {
    json!({"name":name,"cash":capital,"positions":{},"fees":0.,"trades":0,"turnover":0.,"peak_eq":capital,"drawdown":0.,"equity":capital})
}

/// Simulated trade at `px` with `cost` (fee + half-spread) per side. `qty` > 0 buys, < 0 sells.
pub fn book_trade(book: &mut Value, sym: &str, qty: f64, px: f64, cost: f64, capital: f64, now: &str) {
    let notional = qty.abs() * px;
    book["cash"] = json!(num(&book["cash"]) - qty * px - notional * cost);
    book["fees"] = json!(num(&book["fees"]) + notional * cost);
    book["turnover"] = json!(num(&book["turnover"]) + notional / capital);
    book["trades"] = json!(book["trades"].as_u64().unwrap_or(0) + 1);
    let held = num(&book["positions"][sym]["qty"]);
    let next = held + qty;
    if next.abs() < 1e-12 {
        book["positions"].as_object_mut().unwrap().remove(sym);
    } else if qty > 0. {
        let avg = (held * num(&book["positions"][sym]["avg"]) + qty * px) / next;
        let entered = book["positions"][sym]["entered"].as_str().unwrap_or(now).to_string();
        let peak = num(&book["positions"][sym]["peak"]).max(px);
        book["positions"][sym] = json!({"qty":next,"avg":avg,"peak":peak,"entered":entered});
    } else {
        book["positions"][sym]["qty"] = json!(next);
    }
}

pub fn book_equity(book: &Value, px: &HashMap<String, f64>) -> f64 {
    let mark: f64 = book["positions"].as_object().map(|m| m.iter().map(|(s, p)| num(&p["qty"]) * px.get(s).copied().unwrap_or(num(&p["avg"]))).sum()).unwrap_or(0.);
    num(&book["cash"]) + mark
}

fn mark_book(book: &mut Value, px: &HashMap<String, f64>) {
    let e = book_equity(book, px);
    let peak = num(&book["peak_eq"]).max(e);
    book["equity"] = json!(e);
    book["peak_eq"] = json!(peak);
    book["drawdown"] = json!((e / peak - 1.).min(num(&book["drawdown"])));
}

// ---------- Setup ----------

fn crypto_keys() -> Option<(String, String)> {
    let mut id = std::env::var("CRYPTO_APCA_API_KEY_ID").ok().filter(|s| !s.is_empty());
    let mut secret = std::env::var("CRYPTO_APCA_API_SECRET_KEY").ok().filter(|s| !s.is_empty());
    if id.is_none() || secret.is_none() {
        // Local development: .env.crypto holds APCA_API_KEY_ID / APCA_API_SECRET_KEY for the crypto account.
        if let Ok(text) = std::fs::read_to_string(".env.crypto") {
            for line in text.lines() {
                if line.trim_start().starts_with('#') {
                    continue;
                }
                if let Some((k, v)) = line.split_once('=') {
                    let v = v.trim().trim_matches('"').trim_matches('\'').to_string();
                    match k.trim() {
                        "APCA_API_KEY_ID" | "CRYPTO_APCA_API_KEY_ID" if !v.is_empty() => id = Some(v),
                        "APCA_API_SECRET_KEY" | "CRYPTO_APCA_API_SECRET_KEY" if !v.is_empty() => secret = Some(v),
                        _ => {}
                    }
                }
            }
        }
    }
    Some((id?, secret?))
}

fn crypto_db_init(c: &Connection) -> Result<()> {
    db_init(c)?;
    c.execute_batch("CREATE TABLE IF NOT EXISTS bars(symbol TEXT,t INTEGER,o REAL,h REAL,l REAL,c REAL,v REAL,PRIMARY KEY(symbol,t)); CREATE TABLE IF NOT EXISTS acts(id TEXT PRIMARY KEY,body TEXT); CREATE TABLE IF NOT EXISTS feed(id INTEGER PRIMARY KEY,time TEXT,body TEXT);")?;
    Ok(())
}

fn load_config() -> Result<Config> {
    let cfg: Config = toml::from_str(&std::fs::read_to_string("crypto.toml")?)?;
    cfg.books.check(cfg.max_positions)?;
    let pairs_ok = !cfg.universe.is_empty() && cfg.universe.len() <= 40 && cfg.universe.iter().all(|s| s.ends_with("/USD") && s.len() > 4);
    if !pairs_ok || cfg.capital <= 0. || cfg.max_positions == 0 || cfg.max_positions > 10 {
        return Err("Invalid crypto.toml (universe of */USD pairs, capital, max_positions)".into());
    }
    Ok(cfg)
}

fn make_app(db: Connection, cfg: Config, token: String, keys: (String, String)) -> Result<App> {
    Ok(App {
        db: Arc::new(Mutex::new(db)),
        cfg,
        mode: "crypto".into(),
        token,
        client: super::http_client()?,
        cache: Arc::new(Mutex::new(HashMap::new())),
        keys: Some(keys),
        feed: Default::default(),
    })
}

/// Start the crypto worker when crypto.toml and the crypto account keys exist. Returns its routes.
pub async fn start() -> Result<Option<Router>> {
    if !std::path::Path::new("crypto.toml").exists() {
        return Ok(None);
    }
    let Some(keys) = crypto_keys() else {
        println!("crypto.toml present but CRYPTO_APCA_API_KEY_ID/CRYPTO_APCA_API_SECRET_KEY missing; crypto bot disabled");
        return Ok(None);
    };
    let cfg = load_config()?;
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open("data/crypto.lock")?;
    lock.try_lock_exclusive().map_err(|_| "A crypto worker is already running")?;
    let db = Connection::open("data/crypto.sqlite")?;
    crypto_db_init(&db)?;
    let token = std::env::var("CRYPTO_LAB_CONTROL_TOKEN").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| {
        std::fs::read_to_string("data/crypto-control-token").unwrap_or_else(|_| uuid::Uuid::new_v4().to_string())
    });
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new().create(true).truncate(true).write(true).mode(0o600).open("data/crypto-control-token")?;
        f.write_all(token.as_bytes())?;
    }
    let c = make_app(db, cfg, token, keys)?;
    let worker = c.clone();
    tokio::spawn(async move {
        let _lock = lock;
        loop {
            if let Err(e) = tick(&worker).await {
                let message = e.to_string();
                if val(&worker, "error") != message {
                    event(&worker, &message);
                }
                let _ = put(&worker, "error", &json!(message));
            }
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        }
    });
    println!("Crypto bot running ({} pairs) — control token stored in data/crypto-control-token", c.cfg.universe.len());
    Ok(Some(routes(c)))
}

pub fn routes(c: App) -> Router {
    Router::new()
        .route("/status", get(status))
        .route("/equity", get(equity))
        .route("/bars", get(bars))
        .route("/quotes", get(quotes))
        .route("/control", post(super::control))
        .with_state(c)
}

// ---------- Market data ----------

fn enc(sym: &str) -> String {
    sym.replace('/', "%2F")
}

/// Incrementally cache 15-minute bars in crypto.sqlite (≈9 days kept), refetching the last 2 hours each time.
async fn update_bars(c: &App) -> Result<()> {
    let now = Utc::now();
    let last: Option<i64> = {
        let db = c.db.lock().unwrap();
        let mut worst: Option<i64> = None;
        for s in &c.cfg.universe {
            let t: Option<i64> = db.query_row("SELECT max(t) FROM bars WHERE symbol=?1", [s], |r| r.get(0)).ok().flatten();
            worst = match (worst, t) {
                (_, None) => Some(i64::MIN),
                (None, Some(t)) => Some(t),
                (Some(w), Some(t)) => Some(w.min(t)),
            };
        }
        worst
    };
    let floor = (now - Duration::days(9)).timestamp();
    let start = match last {
        Some(t) if t != i64::MIN => (t - 7200).max(floor),
        _ => floor,
    };
    let start = Utc.timestamp_opt(start, 0).unwrap().format("%Y-%m-%dT%H:%M:%SZ");
    let list = c.cfg.universe.iter().map(|s| enc(s)).collect::<Vec<_>>().join(",");
    let mut token = String::new();
    for _ in 0..40 {
        let url = format!("{DATA}/v1beta3/crypto/us/bars?symbols={list}&timeframe=15Min&start={start}&limit=10000&sort=asc{token}");
        let page = c.api(reqwest::Method::GET, url, None).await?;
        {
            let db = c.db.lock().unwrap();
            if let Some(m) = page["bars"].as_object() {
                for (sym, bars) in m {
                    for b in bars.as_array().into_iter().flatten() {
                        let t = DateTime::parse_from_rfc3339(b["t"].as_str().unwrap_or("")).map(|d| d.timestamp()).unwrap_or(0);
                        if t > 0 {
                            db.execute("INSERT INTO bars VALUES(?1,?2,?3,?4,?5,?6,?7) ON CONFLICT(symbol,t) DO UPDATE SET o=excluded.o,h=excluded.h,l=excluded.l,c=excluded.c,v=excluded.v",
                                params![sym, t, num(&b["o"]), num(&b["h"]), num(&b["l"]), num(&b["c"]), num(&b["v"])])?;
                        }
                    }
                }
            }
        }
        match page["next_page_token"].as_str() {
            Some(t) => token = format!("&page_token={t}"),
            None => break,
        }
    }
    let db = c.db.lock().unwrap();
    db.execute("DELETE FROM bars WHERE t < ?1", [(now - Duration::days(10)).timestamp()])?;
    // Same retention as the stock history: every point for 90 days, hourly after that.
    crate::thin_snapshots(&db, now, crate::SNAPSHOT_KEEP_DAYS)?;
    Ok(())
}

/// Aligned 15-minute closes and highs per pair (universe order) up to and including `last_bar`, forward-filled.
fn grid(c: &App, last_bar: i64) -> (Vec<i64>, Vec<Vec<f64>>, Vec<Vec<f64>>) {
    let db = c.db.lock().unwrap();
    let t0: Option<i64> = db.query_row("SELECT min(t) FROM bars", [], |r| r.get(0)).ok().flatten();
    let Some(t0) = t0 else { return (vec![], vec![], vec![]) };
    let t0 = t0.div_euclid(STEP) * STEP;
    if last_bar < t0 {
        return (vec![], vec![], vec![]);
    }
    let times: Vec<i64> = (0..=((last_bar - t0) / STEP)).map(|k| t0 + k * STEP).collect();
    let mut closes = vec![];
    let mut highs = vec![];
    for s in &c.cfg.universe {
        let mut cl = vec![f64::NAN; times.len()];
        let mut hi = vec![f64::NAN; times.len()];
        let mut st = db.prepare("SELECT t,h,c FROM bars WHERE symbol=?1 AND t<=?2 ORDER BY t").unwrap();
        let rows = st.query_map(params![s, last_bar], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?, r.get::<_, f64>(2)?))).unwrap();
        for (t, h, cv) in rows.filter_map(|r| r.ok()) {
            let i = ((t.div_euclid(STEP) * STEP - t0) / STEP) as usize;
            if i < cl.len() {
                cl[i] = cv;
                hi[i] = if hi[i].is_nan() { h } else { hi[i].max(h) };
            }
        }
        let mut last = f64::NAN;
        for i in 0..cl.len() {
            if cl[i].is_nan() { cl[i] = last } else { last = cl[i] }
            if hi[i].is_nan() { hi[i] = cl[i] }
        }
        closes.push(cl);
        highs.push(hi);
    }
    (times, closes, highs)
}

async fn latest(c: &App) -> Result<(HashMap<String, f64>, HashMap<String, f64>)> {
    let list = c.cfg.universe.iter().map(|s| enc(s)).collect::<Vec<_>>().join(",");
    let trades = c.api(reqwest::Method::GET, format!("{DATA}/v1beta3/crypto/us/latest/trades?symbols={list}"), None).await?;
    let quotes = c.api(reqwest::Method::GET, format!("{DATA}/v1beta3/crypto/us/latest/quotes?symbols={list}"), None).await?;
    let mut px = HashMap::new();
    let mut half = HashMap::new();
    for s in &c.cfg.universe {
        let p = num(&trades["trades"][s]["p"]);
        if p > 0. {
            px.insert(s.clone(), p);
        }
        let (a, b) = (num(&quotes["quotes"][s]["ap"]), num(&quotes["quotes"][s]["bp"]));
        if a > 0. && b > 0. && a >= b {
            half.insert(s.clone(), (a - b) / (a + b));
        }
    }
    put(c, "prices", &json!(px))?;
    put(c, "half_spreads", &json!(half))?;
    Ok((px, half))
}

fn model() -> Value {
    std::fs::read_to_string("models/crypto-active.json").ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(json!({}))
}

fn cost(sym: &str, half: &HashMap<String, f64>, m: &Value) -> f64 {
    SIM_FEE + half.get(sym).copied().unwrap_or_else(|| { let h = num(&m["costs"]["half_spread"][sym]); if h > 0. { h } else { 0.001 } })
}

// ---------- Broker ----------

/// Crypto-aware reconciliation for the dedicated crypto paper account.
async fn reconcile(c: &App) -> Result<()> {
    let account = c.get("/v2/account").await?;
    if account["trading_blocked"] == true || account["account_blocked"] == true || account["status"] != "ACTIVE" || account["crypto_status"] != "ACTIVE" {
        return Err("Crypto account is blocked or crypto trading inactive".into());
    }
    let positions = c.get("/v2/positions").await?;
    let orders = c.get("/v2/orders?status=all&limit=500&direction=desc").await?;
    let baseline = val(c, "baseline");
    if baseline.is_null() {
        if !positions.as_array().ok_or("Invalid positions")?.is_empty()
            || !orders.as_array().ok_or("Invalid orders")?.is_empty()
            || (num(&account["equity"]) - c.cfg.capital).abs() > 1.
        {
            return Err(format!("Crypto account must start clean with exactly ${:.0}; use a dedicated paper account", c.cfg.capital).into());
        }
        put(c, "baseline", &json!({"account_id":account["id"],"equity":num(&account["equity"]),"at":Utc::now()}))?;
    } else if baseline["account_id"] != account["id"] {
        return Err("Crypto paper account identity changed".into());
    }
    {
        let db = c.db.lock().unwrap();
        for o in orders.as_array().ok_or("Invalid orders")? {
            let id = o["client_order_id"].as_str().unwrap_or("");
            let known = db.query_row("SELECT count(*) FROM intents WHERE id=?1", [id], |r| r.get::<_, i64>(0))? > 0;
            if !known {
                return Err("Unmanaged order in the crypto account; dedicated account required".into());
            }
            db.execute("UPDATE intents SET status=?2,body=json_set(body,'$.order',json(?3)) WHERE id=?1", params![id, o["status"].as_str().unwrap_or("unknown"), o.to_string()])?;
        }
    }
    let pending: Vec<String> = {
        let db = c.db.lock().unwrap();
        let mut st = db.prepare("SELECT id,status FROM intents")?;
        let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        rows.filter_map(|r| r.ok()).filter(|(_, s)| !terminal(s)).map(|(i, _)| i).collect()
    };
    for id in pending {
        let o = match c.get(&format!("/v2/orders:by_client_order_id?client_order_id={id}")).await {
            Ok(o) => o,
            Err(e) if e.to_string().contains("HTTP 404") => json!({"status":"not_found"}),
            Err(e) => return Err(e),
        };
        c.db.lock().unwrap().execute("UPDATE intents SET status=?2,body=json_set(body,'$.order',json(?3)) WHERE id=?1", params![id, o["status"].as_str().unwrap_or("unknown"), o.to_string()])?;
    }
    // Activities since the baseline, incrementally from the last seen id.
    let date = val(c, "baseline")["at"].as_str().unwrap_or("").get(..10).unwrap_or("").to_string();
    let mut cursor = val(c, "activity_cursor").as_str().map(|s| format!("&page_token={s}")).unwrap_or_default();
    for _ in 0..50 {
        let acts = c.get(&format!("/v2/account/activities?activity_types=FILL,CFEE,FEE&after={date}&direction=asc&page_size=100{cursor}")).await?;
        let list = acts.as_array().ok_or("Invalid activities")?;
        for f in list {
            let id = f["id"].as_str().ok_or("Activity missing id")?.to_string();
            let fresh = c.db.lock().unwrap().execute("INSERT OR IGNORE INTO acts VALUES(?1,?2)", params![id, f.to_string()])? > 0;
            if fresh && f["activity_type"] == "FILL" {
                let sym = norm(f["symbol"].as_str().unwrap_or(""));
                let reason = {
                    let db = c.db.lock().unwrap();
                    db.query_row("SELECT json_extract(body,'$.reason') FROM intents WHERE json_extract(body,'$.order.id')=?1", [f["order_id"].as_str().unwrap_or("")], |r| r.get::<_, Option<String>>(0)).ok().flatten()
                };
                c.db.lock().unwrap().execute("INSERT INTO feed(time,body) VALUES(?1,?2)", params![f["transaction_time"].as_str().unwrap_or(""),
                    json!({"time":f["transaction_time"],"book":"slow","side":f["side"],"symbol":sym,"qty":num(&f["qty"]),"price":num(&f["price"]),"reason":reason.unwrap_or_else(|| "fill".into())}).to_string()])?;
            }
            cursor = format!("&page_token={id}");
            put(c, "activity_cursor", &json!(id))?;
        }
        if list.len() < 100 {
            break;
        }
    }
    // Ledger: fills (+ asset-denominated fees) must match broker positions.
    let (mut expected, mut fees_usd, mut fill_notional, mut fills) = (HashMap::<String, f64>::new(), 0., 0., 0u64);
    {
        let db = c.db.lock().unwrap();
        let mut st = db.prepare("SELECT body FROM acts")?;
        for b in st.query_map([], |r| r.get::<_, String>(0))?.filter_map(|r| r.ok()) {
            let f: Value = serde_json::from_str(&b).unwrap_or(json!({}));
            let sym = norm(f["symbol"].as_str().unwrap_or(""));
            match f["activity_type"].as_str() {
                Some("FILL") => {
                    let q = num(&f["qty"]);
                    *expected.entry(sym).or_default() += if f["side"] == "buy" { q } else { -q };
                    fill_notional += q * num(&f["price"]);
                    fills += 1;
                }
                Some(_) => {
                    // Crypto fees: asset quantity (negative) at a price, or a cash amount.
                    let (q, p) = (num(&f["qty"]), num(&f["price"]));
                    if q != 0. && !sym.is_empty() {
                        *expected.entry(sym).or_default() += q;
                    }
                    fees_usd += if q != 0. && p > 0. { q.abs() * p } else { num(&f["net_amount"]).abs() };
                }
                None => {}
            }
        }
    }
    for p in positions.as_array().ok_or("Invalid positions")? {
        let sym = norm(p["symbol"].as_str().unwrap_or(""));
        if p["side"] != "long" || !c.cfg.universe.contains(&sym) {
            return Err("Unexpected or short crypto position".into());
        }
    }
    for sym in &c.cfg.universe {
        let actual = positions.as_array().unwrap().iter().find(|p| norm(p["symbol"].as_str().unwrap_or("")) == *sym).map(|p| num(&p["qty"])).unwrap_or(0.);
        let exp = expected.get(sym).copied().unwrap_or(0.);
        if (exp - actual).abs() > 1e-8 + 0.005 * exp.abs().max(actual.abs()) {
            return Err(format!("Crypto position {sym} differs from execution ledger; new orders blocked until consistent").into());
        }
    }
    put(c, "fees_paid", &json!(fees_usd))?;
    put(c, "fills_summary", &json!({"fills":fills,"notional":fill_notional}))?;
    put(c, "account", &c.get("/v2/account").await?)?;
    put(c, "positions", &c.get("/v2/positions").await?)?;
    put(c, "orders", &orders)?;
    Ok(())
}

async fn asset(c: &App, sym: &str) -> Value {
    let mut cache = val(c, "assets");
    if cache.is_null() {
        cache = json!({});
    }
    if !cache[sym].is_null() {
        return cache[sym].clone();
    }
    let a = c.get(&format!("/v2/assets/{}", sym.replace('/', ""))).await.unwrap_or(json!({}));
    let info = json!({"min_order_size":num(&a["min_order_size"]),"qty_inc":num(&a["min_trade_increment"]),"px_inc":num(&a["price_increment"]),"tradable":a["tradable"]});
    cache[sym] = info.clone();
    let _ = put(c, "assets", &cache);
    info
}

fn fmt_inc(x: f64, inc: f64) -> String {
    format!("{:.*}", decimals(inc), x)
}

/// Persist the intent, then POST a limit IOC order ±0.2% from the last trade. Buys are blocked while paused;
/// trailing-stop exits are allowed (risk reducing).
async fn submit(c: &App, id: &str, sym: &str, side: &str, qty: f64, px: f64, reason: &str) -> Result<()> {
    if side == "buy" && (val(c, "paused") == true || val(c, "stop_orders") == true) {
        return Err("New orders paused by operator".into());
    }
    let a = asset(c, sym).await;
    let qty_inc = if num(&a["qty_inc"]) > 0. { num(&a["qty_inc"]) } else { 1e-6 };
    let px_inc = if num(&a["px_inc"]) > 0. { num(&a["px_inc"]) } else { 1e-6 };
    let q = floor_to(qty, qty_inc);
    if q <= 0. || q < num(&a["min_order_size"]) {
        return Err(format!("{side} {sym}: quantity below the minimum order size").into());
    }
    let limit = if side == "buy" { px * 1.002 } else { px * 0.998 };
    let limit = (limit / px_inc).round() * px_inc;
    let inserted = c.db.lock().unwrap().execute("INSERT OR IGNORE INTO intents VALUES(?1,?2,?3,?4,'submitting',?5)",
        params![id, sym, side, q, json!({"reason":reason,"limit":limit}).to_string()])?;
    if inserted == 0 {
        return Ok(());
    }
    let body = json!({"symbol":sym,"qty":fmt_inc(q, qty_inc),"side":side,"type":"limit","limit_price":fmt_inc(limit, px_inc),"time_in_force":"ioc","client_order_id":id});
    match c.api(reqwest::Method::POST, super::paper_url("/v2/orders")?, Some(body)).await {
        Ok(o) => {
            c.db.lock().unwrap().execute("UPDATE intents SET status=?2,body=json_set(body,'$.order',json(?3)) WHERE id=?1", params![id, o["status"].as_str().unwrap_or("unknown"), o.to_string()])?;
            Ok(())
        }
        Err(e) => {
            let status = if e.to_string().contains("HTTP 4") { "rejected" } else { "uncertain" };
            c.db.lock().unwrap().execute("UPDATE intents SET status=?2 WHERE id=?1", params![id, status])?;
            Err(e)
        }
    }
}

fn outstanding(c: &App) -> bool {
    let db = c.db.lock().unwrap();
    let mut st = db.prepare("SELECT status FROM intents").unwrap();
    let r = st.query_map([], |r| r.get::<_, String>(0)).unwrap().filter_map(|r| r.ok()).any(|s| !terminal(&s));
    r
}

fn held_real(c: &App) -> Vec<(String, f64)> {
    val(c, "positions").as_array().map(|ps| ps.iter().map(|p| (norm(p["symbol"].as_str().unwrap_or("")), num(&p["qty"]))).filter(|(_, q)| *q > 0.).collect()).unwrap_or_default()
}

fn feed_sim(c: &App, book: &str, side: &str, sym: &str, qty: f64, price: f64, reason: &str) {
    let now = Utc::now().to_rfc3339();
    let _ = c.db.lock().unwrap().execute("INSERT INTO feed(time,body) VALUES(?1,?2)", params![now,
        json!({"time":now,"book":book,"side":side,"symbol":sym,"qty":qty,"price":price,"reason":reason}).to_string()]);
}

// ---------- Slot ----------

pub async fn tick(c: &App) -> Result<()> {
    reconcile(c).await?;
    update_bars(c).await?;
    let (px, half) = latest(c).await?;
    let now = Utc::now();
    let bar = floor15(now) - Duration::seconds(STEP);
    let key = slot_key(bar);
    if (now.minute() % 15) >= STAGGER_MIN && val(c, "checked_slot") != json!(key) {
        if outstanding(c) {
            return Err("Previous crypto orders still pending; waiting before the next slot".into());
        }
        run_slot(c, bar.timestamp(), &key, &px, &half).await?;
        put(c, "checked_slot", &json!(key))?;
    }
    put(c, "updated", &json!(Utc::now()))?;
    put(c, "error", &Value::Null)?;
    Ok(())
}

async fn run_slot(c: &App, bar: i64, key: &str, px: &HashMap<String, f64>, half: &HashMap<String, f64>) -> Result<()> {
    let m = model();
    let n = (num(&m["N_h"]).max(1.) as usize) * 4;
    let trail = if num(&m["trail"]) > 0. { num(&m["trail"]) } else { 0.06 };
    let max = c.cfg.max_positions;
    let (times, closes, highs) = grid(c, bar);
    let len = times.len();
    if len <= n || times.last() != Some(&bar) {
        event(c, &format!("Crypto warming up: {} of {} 15-min bars cached", len, n + 1));
        return Ok(());
    }
    let i = len - 1;
    let pairs = c.cfg.universe.clone();
    let close = |j: usize| closes[j][i];
    let signal: Vec<bool> = (0..pairs.len()).map(|j| { let lv = level(&highs[j], i, n); lv.is_finite() && close(j).is_finite() && close(j) > lv }).collect();
    put(c, "levels", &json!(pairs.iter().enumerate().map(|(j, s)| (s.clone(), json!({"hi7":level(&highs[j], i + 1, n),"close":close(j),"ref24":if i >= 96 { closes[j][i - 96] } else { f64::NAN }}))).collect::<serde_json::Map<_, _>>()))?;
    let price = |s: &str| px.get(s).copied().unwrap_or_else(|| pairs.iter().position(|p| p == s).map(|j| close(j)).unwrap_or(0.));

    // Real slow book: trailing-stop exits, then breakouts in universe order (first come) up to `max`.
    let account = val(c, "account");
    let equity = num(&account["equity"]);
    let mut cash = num(&account["cash"]);
    let mut peaks = val(c, "peaks");
    if !peaks.is_object() {
        peaks = json!({});
    }
    let holding = held_real(c);
    let mut slots_used = holding.len();
    let paused = val(c, "paused") == true || val(c, "stop_orders") == true;
    for (sym, qty) in &holding {
        let j = pairs.iter().position(|p| p == sym);
        let cl = j.map(|j| close(j)).unwrap_or(f64::NAN);
        let peak = num(&peaks[sym]).max(if cl.is_finite() { cl } else { 0. });
        peaks[sym] = json!(peak);
        if cl.is_finite() && cl < peak * (1. - trail) {
            let reason = format!("trailing stop hit: {:.0}% below peak {peak}", trail * 100.);
            match submit(c, &format!("cx-{key}-{}-s", sym.replace('/', "")), sym, "sell", *qty, price(sym), &reason).await {
                Ok(()) => slots_used -= 1,
                Err(e) => event(c, &format!("Sell {sym} failed: {e}")),
            }
        }
    }
    for (j, sym) in pairs.iter().enumerate() {
        if slots_used >= max || !signal[j] || holding.iter().any(|(h, _)| h == sym) {
            continue;
        }
        let notional = (equity / max as f64).min(cash * 0.995);
        let q = size(notional, price(sym), 1e-9);
        if paused || q <= 0. {
            continue;
        }
        let reason = format!("broke 7-day high {:.6} → {:.6}", level(&highs[j], i, n), close(j));
        match submit(c, &format!("cx-{key}-{}-b", sym.replace('/', "")), sym, "buy", q, price(sym), &reason).await {
            Ok(()) => { slots_used += 1; cash -= notional; peaks[sym] = json!(close(j)); }
            Err(e) => event(c, &format!("Buy {sym} failed: {e}")),
        }
    }
    if let Some(p) = peaks.as_object_mut() {
        let names: Vec<String> = p.keys().cloned().collect();
        for s in names {
            if !holding.iter().any(|(h, _)| *h == s) && !pairs.iter().enumerate().any(|(j, x)| *x == s && signal[j]) {
                p.remove(&s);
            }
        }
    }
    put(c, "peaks", &peaks)?;

    // Simulated books at the latest trade price.
    let now = Utc::now().to_rfc3339();
    practice_books(c, bar, i, &closes, px, half, &m, key, &signal, trail, &now)?;

    // Equity snapshots for the race.
    let db = c.db.lock().unwrap();
    let mut snaps = vec![("slow", equity)];
    snaps.extend(BOOKS_META.iter().map(|(k, _, _)| (*k, num(&val_db(&db, &format!("book:{k}"))["equity"]))));
    for (s, e) in snaps {
        db.execute("INSERT INTO snapshots(time,strategy,body) VALUES(?1,?2,?3)", params![now, s, json!({"strategy":s,"equity":e}).to_string()])?;
    }
    Ok(())
}

/// The simulated books for one slot, on the 15-minute close grid ending at index `i` (latest trade prices in `px`).
/// `bar` is the slot's bar start: it decides the [books] cadence and the UTC day an entry counts against.
#[allow(clippy::too_many_arguments)]
fn practice_books(c: &App, bar: i64, i: usize, closes: &[Vec<f64>], px: &HashMap<String, f64>, half: &HashMap<String, f64>, m: &Value, key: &str,
    signal: &[bool], trail: f64, now: &str) -> Result<()> {
    let max = c.cfg.max_positions;
    let pairs = c.cfg.universe.clone();
    let close = |j: usize| closes[j][i];
    let price = |s: &str| px.get(s).copied().unwrap_or_else(|| pairs.iter().position(|p| p == s).map(close).unwrap_or(0.));
    let cap = c.cfg.capital;
    let pxmap: HashMap<String, f64> = pairs.iter().map(|s| (s.clone(), price(s))).collect();
    let load = |name: &str| { let b = val(c, &format!("book:{name}")); if b.is_null() { new_book(name, cap) } else { b } };
    let rules = &c.cfg.books;
    let day_cap = rules.max_buys_per_day;
    let sim = Sim { c, pxmap: &pxmap, half, m, cap, now, max };
    let held_of = |b: &Value| -> Vec<String> { b["positions"].as_object().map(|m| m.keys().cloned().collect()).unwrap_or_default() };
    let idx = |s: &str| pairs.iter().position(|p| p == s);

    // Fast momentum: hold the top `max` by trailing 1h return, re-picked each slot.
    let mut fast = load("fast");
    let fast_decides = decides(bar, rules.fast.every_minutes);
    let mut fast_swaps = 0;
    if fast_decides {
        let mut ranked: Vec<(usize, f64)> = (0..pairs.len()).filter_map(|j| { let r = if i >= 4 { close(j) / closes[j][i - 4] - 1. } else { f64::NAN }; r.is_finite().then_some((j, r)) }).collect();
        ranked.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
        let top: Vec<String> = ranked.iter().take(max).map(|(j, _)| pairs[*j].clone()).collect();
        let fast_held: Vec<(String, f64)> = fast["positions"].as_object().map(|m| m.iter().map(|(s, p)| (s.clone(), num(&p["qty"]))).collect()).unwrap_or_default();
        for (s, q) in &fast_held {
            if !top.contains(s) {
                book_trade(&mut fast, s, -q, pxmap[s], cost(s, half, m), cap, now);
                feed_sim(c, "fast", "sell", s, *q, pxmap[s], "dropped out of top 3");
            }
        }
        let fast_eq = book_equity(&fast, &pxmap);
        let (left, mut bought) = (buys_left(&fast, bar, day_cap), 0);
        for (rank, s) in top.iter().enumerate() {
            let r = ranked.iter().find(|(j, _)| pairs[*j] == *s).map(|x| x.1).unwrap_or(0.);
            if fast["positions"][s].is_null() && pxmap[s] > 0. && bought < left && rules.fast.min_entry_return_1h.is_none_or(|t| r > t) {
                let q = size(fast_eq / max as f64, pxmap[s], 1e-9);
                if q > 0. {
                    book_trade(&mut fast, s, q, pxmap[s], cost(s, half, m), cap, now);
                    bought += 1;
                    feed_sim(c, "fast", "buy", s, q, pxmap[s], &format!("momentum rank #{} ({:+.1}% / 1h)", rank + 1, r * 100.));
                }
            }
        }
        count_buys(&mut fast, bar, day_cap, bought);
        fast_swaps = fast_held.iter().filter(|(s, _)| !top.contains(s)).count();
    }
    mark_book(&mut fast, &pxmap);
    put(c, "book:fast", &fast)?;

    // Random (fast): Fast momentum's turnover with random coins. It decides exactly when Fast momentum does and has
    // the same daily entry cap (it has no [books] section of its own). When Fast momentum can hold fewer than `max`
    // (entry threshold or cap), it refills only to Fast momentum's coin count, so both stay equally invested.
    let mut rf = load("random_fast");
    if fast_decides {
        let follow = rules.fast.min_entry_return_1h.is_some() || day_cap.is_some();
        let target = if follow { held_of(&fast).len() } else { max };
        let (sells, buys) = random_fast_swap(&held_of(&rf), &pairs, fast_swaps, target, key);
        let left = buys_left(&rf, bar, day_cap);
        let bought = sim.rebalance(&mut rf, "random_fast", sells.into_iter().map(|s| (s, "random swap (matches Fast momentum's turnover)".to_string())).collect(),
            buys.into_iter().map(|s| (s, "random pick".to_string())).collect(), left);
        count_buys(&mut rf, bar, day_cap, bought);
    } else {
        mark_book(&mut rf, &pxmap);
    }
    put(c, "book:random_fast", &rf)?;

    // Buy the dip: the 3 worst 4h performers; trades only when that set changes.
    let mut dip = load("dip");
    let worst = if decides(bar, rules.dip.every_minutes) { dip_pick(closes, i, max) } else { vec![] };
    let held = held_of(&dip);
    if worst.is_empty() {
        mark_book(&mut dip, &pxmap);
    } else {
        // Kept while among the worst `keep_rank` (live: the same bottom 3 it buys from).
        let keep = dip_pick(closes, i, rules.dip.keep_rank.unwrap_or(max));
        let target: Vec<String> = keep.iter().map(|(j, _)| pairs[*j].clone()).collect();
        let why = rules.dip.keep_rank.map_or("no longer a bottom-3 performer over 4h".to_string(), |k| format!("no longer a bottom-{k} performer over 4h"));
        let sells = held.iter().filter(|s| !target.contains(s)).map(|s| (s.clone(), why.clone())).collect();
        let buys = worst.iter().enumerate().filter(|(_, (j, r))| !held.contains(&pairs[*j]) && rules.dip.min_drop_4h.is_none_or(|d| *r < -d))
            .map(|(rank, (j, r))| (pairs[*j].clone(), format!("{:+.1}% over 4h (#{} worst)", r * 100., rank + 1))).collect();
        let left = buys_left(&dip, bar, day_cap);
        let bought = sim.rebalance(&mut dip, "dip", sells, buys, left);
        count_buys(&mut dip, bar, day_cap, bought);
    }
    put(c, "book:dip", &dip)?;

    // Mean reversion: more than 2 standard deviations below the 24h mean; out at the mean or after 12h.
    let mut rev = load("revert");
    if decides(bar, rules.revert.every_minutes) {
        let held = held_of(&rev);
        let slots_held = |b: &Value, s: &str| b["positions"][s]["entered"].as_str().and_then(|t| DateTime::parse_from_rfc3339(t).ok())
            .map(|t| (Utc::now() - t.with_timezone(&Utc)).num_seconds() / STEP).unwrap_or(0);
        let sells: Vec<(String, String)> = held.iter()
            .filter_map(|s| idx(s).map_or(Some("no price history"), |j| revert_exit(&closes[j], i, slots_held(&rev, s))).map(|why| (s.clone(), why.to_string()))).collect();
        let z_in = rules.revert.entry_z.unwrap_or(REVERT_Z);
        let mut cands: Vec<(usize, f64)> = (0..pairs.len()).filter(|j| !held.contains(&pairs[*j])).filter_map(|j| revert_entry(&closes[j], i, z_in).map(|z| (j, z))).collect();
        cands.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap());
        let room = max.saturating_sub(held.len() - sells.len());
        let buys = cands.into_iter().take(room).map(|(j, z)| (pairs[j].clone(), format!("{:.1} std below its 24h mean", -z))).collect();
        let left = buys_left(&rev, bar, day_cap);
        let bought = sim.rebalance(&mut rev, "revert", sells, buys, left);
        count_buys(&mut rev, bar, day_cap, bought);
    } else {
        mark_book(&mut rev, &pxmap);
    }
    put(c, "book:revert", &rev)?;

    // Trend 4h: above the 4h and 24h averages with positive momentum; out below the 4h average.
    let mut tr = load("trend");
    if decides(bar, rules.trend.every_minutes) {
        let held = held_of(&tr);
        let band = rules.trend.exit_band.unwrap_or(0.);
        let why = if band > 0. { format!("fell more than {:.1}% below its 4h average", band * 100.) } else { "fell below its 4h average".to_string() };
        let sells: Vec<(String, String)> = held.iter().filter(|s| idx(s).is_none_or(|j| trend_exit(&closes[j], i, band))).map(|s| (s.clone(), why.clone())).collect();
        let mut cands: Vec<(usize, f64)> = (0..pairs.len()).filter(|j| !held.contains(&pairs[*j])).filter_map(|j| trend_entry(&closes[j], i).map(|r| (j, r))).collect();
        cands.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
        let room = max.saturating_sub(held.len() - sells.len());
        let buys = cands.into_iter().take(room).map(|(j, r)| (pairs[j].clone(), format!("above 4h & 24h averages, {:+.1}% / 4h", r * 100.))).collect();
        let left = buys_left(&tr, bar, day_cap);
        let bought = sim.rebalance(&mut tr, "trend", sells, buys, left);
        count_buys(&mut tr, bar, day_cap, bought);
    } else {
        mark_book(&mut tr, &pxmap);
    }
    put(c, "book:trend", &tr)?;

    // Random: the slow policy (same number of entry signals, same trailing stop) with randomly chosen pairs.
    let mut random = load("random");
    let rnd_held: Vec<(String, f64)> = random["positions"].as_object().map(|m| m.iter().map(|(s, p)| (s.clone(), num(&p["qty"]))).collect()).unwrap_or_default();
    for (s, q) in &rnd_held {
        let j = pairs.iter().position(|p| p == s).unwrap_or(0);
        let peak = num(&random["positions"][s]["peak"]).max(close(j));
        random["positions"][s]["peak"] = json!(peak);
        if close(j) < peak * (1. - trail) {
            book_trade(&mut random, s, -q, pxmap[s], cost(s, half, m), cap, now);
        }
    }
    let k = signal.iter().filter(|x| **x).count();
    let mut free: Vec<String> = pairs.iter().filter(|s| random["positions"][s.as_str()].is_null()).cloned().collect();
    shuffle(&mut free, key);
    let rnd_eq = book_equity(&random, &pxmap);
    let open = random["positions"].as_object().map(|m| m.len()).unwrap_or(0);
    for s in free.into_iter().take(k.min(max.saturating_sub(open))) {
        let q = size(rnd_eq / max as f64, pxmap[&s], 1e-9);
        if q > 0. && pxmap[&s] > 0. {
            book_trade(&mut random, &s, q, pxmap[&s], cost(&s, half, m), cap, now);
            let j = pairs.iter().position(|p| *p == s).unwrap();
            random["positions"][&s]["peak"] = json!(close(j));
        }
    }
    mark_book(&mut random, &pxmap);
    put(c, "book:random", &random)?;

    // Buy-and-hold benchmarks, entered once at the first slot.
    for name in ["hold_btc", "hold_all"] {
        let mut b = load(name);
        if b["trades"].as_u64().unwrap_or(0) == 0 {
            let targets: Vec<String> = if name == "hold_btc" { vec!["BTC/USD".into()] } else { pairs.clone() };
            let per = cap / targets.len() as f64;
            for s in &targets {
                if let Some(&p) = pxmap.get(s) {
                    if p > 0. {
                        let co = cost(s, half, m);
                        book_trade(&mut b, s, per / (p * (1. + co)), p, co, cap, now);
                    }
                }
            }
        }
        mark_book(&mut b, &pxmap);
        put(c, &format!("book:{name}"), &b)?;
    }

    Ok(())
}

/// Shared trading for the simulated practice books: sells first, then equal-weight buys (equity / max each), at most
/// `limit` of them (the [books] daily entry cap). Returns the number of buys made.
struct Sim<'a> { c: &'a App, pxmap: &'a HashMap<String, f64>, half: &'a HashMap<String, f64>, m: &'a Value, cap: f64, now: &'a str, max: usize }

impl Sim<'_> {
    fn rebalance(&self, book: &mut Value, name: &str, sells: Vec<(String, String)>, buys: Vec<(String, String)>, limit: usize) -> usize {
        let px = |s: &str| self.pxmap.get(s).copied().unwrap_or(0.);
        for (s, why) in sells {
            let q = num(&book["positions"][s.as_str()]["qty"]);
            if q > 0. && px(&s) > 0. {
                book_trade(book, &s, -q, px(&s), cost(&s, self.half, self.m), self.cap, self.now);
                feed_sim(self.c, name, "sell", &s, q, px(&s), &why);
            }
        }
        let eq = book_equity(book, self.pxmap);
        let mut bought = 0;
        for (s, why) in buys {
            if bought >= limit { break; }
            let open = book["positions"].as_object().map(|m| m.len()).unwrap_or(0);
            if open >= self.max || !book["positions"][s.as_str()].is_null() || px(&s) <= 0. { continue; }
            let notional = (eq / self.max as f64).min(num(&book["cash"]) * 0.995);
            let q = size(notional, px(&s), 1e-9);
            if q > 0. {
                book_trade(book, &s, q, px(&s), cost(&s, self.half, self.m), self.cap, self.now);
                feed_sim(self.c, name, "buy", &s, q, px(&s), &why);
                bought += 1;
            }
        }
        mark_book(book, self.pxmap);
        bought
    }
}

fn val_db(db: &Connection, k: &str) -> Value {
    db.query_row("SELECT v FROM kv WHERE k=?1", [k], |r| r.get::<_, String>(0)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(Value::Null)
}

// ---------- HTTP ----------

fn query_rows(c: &App, sql: &str) -> Vec<Value> {
    let db = c.db.lock().unwrap();
    let mut st = db.prepare(sql).unwrap();
    let rows = st.query_map([], |r| r.get::<_, String>(0)).unwrap().filter_map(|r| r.ok()).filter_map(|s| serde_json::from_str(&s).ok()).collect();
    rows
}

async fn status(State(c): State<App>) -> Json<Value> {
    let prices: HashMap<String, f64> = serde_json::from_value(val(&c, "prices")).unwrap_or_default();
    let account = val(&c, "account");
    let peaks = val(&c, "peaks");
    let m = model();
    let trail = if num(&m["trail"]) > 0. { num(&m["trail"]) } else { 0.06 };
    let fees_paid = num(&val(&c, "fees_paid"));
    let fs = val(&c, "fills_summary");
    let eq = num(&account["equity"]);
    let snaps: Vec<f64> = query_rows(&c, "SELECT body FROM snapshots WHERE strategy='slow' ORDER BY id").iter().map(|v| num(&v["equity"])).collect();
    let mut peak = c.cfg.capital;
    let mut dd: f64 = 0.;
    for e in snaps.iter().copied().chain([eq]) {
        if e > 0. { peak = peak.max(e); dd = dd.min(e / peak - 1.); }
    }
    let slow_positions: Vec<Value> = val(&c, "positions").as_array().cloned().unwrap_or_default().iter().map(|p| {
        let s = norm(p["symbol"].as_str().unwrap_or(""));
        let pk = num(&peaks[&s]);
        json!({"symbol":s,"qty":num(&p["qty"]),"avg":num(&p["avg_entry_price"]),"px":prices.get(&s).copied().unwrap_or(num(&p["current_price"])),
            "peak":pk,"stop":if pk > 0. { pk * (1. - trail) } else { 0. },"pl":num(&p["unrealized_pl"])})
    }).collect();
    let slow = json!({"name":"Slow breakout","equity":eq,"cash":num(&account["cash"]),"fees_paid":fees_paid,"fees_simulated":num(&fs["notional"]) * SIM_FEE,
        "trades":fs["fills"].as_u64().unwrap_or(0),"turnover":num(&fs["notional"]) / c.cfg.capital,"drawdown":dd,"positions":slow_positions});
    let now = Utc::now();
    let sim = |name: &str, label: &str| {
        let b = val(&c, &format!("book:{name}"));
        let b = if b.is_null() { new_book(name, c.cfg.capital) } else { b };
        let positions: Vec<Value> = b["positions"].as_object().map(|m| m.iter().map(|(s, p)| {
            let px = prices.get(s).copied().unwrap_or(num(&p["avg"]));
            let held = p["entered"].as_str().and_then(|t| DateTime::parse_from_rfc3339(t).ok()).map(|t| (now - t.with_timezone(&Utc)).num_minutes()).unwrap_or(0);
            json!({"symbol":s,"qty":num(&p["qty"]),"avg":num(&p["avg"]),"px":px,"peak":num(&p["peak"]),"stop":num(&p["peak"]) * (1. - trail),"held_minutes":held,"pl":(px - num(&p["avg"])) * num(&p["qty"])})
        }).collect()).unwrap_or_default();
        json!({"name":label,"equity":num(&b["equity"]),"cash":num(&b["cash"]),"fees_paid":num(&b["fees"]),"fees_simulated":num(&b["fees"]),
            "trades":b["trades"],"turnover":num(&b["turnover"]),"drawdown":num(&b["drawdown"]),"positions":positions})
    };
    let levels = val(&c, "levels");
    let fast_book = val(&c, "book:fast");
    let held: Vec<String> = slow_positions_symbols(&c);
    let radar: serde_json::Map<String, Value> = c.cfg.universe.iter().map(|s| {
        let px = prices.get(s).copied().unwrap_or(num(&levels[s]["close"]));
        let hi7 = num(&levels[s]["hi7"]);
        let r24 = num(&levels[s]["ref24"]);
        let dist = if hi7 > 0. { px / hi7 - 1. } else { 0. };
        let status = if held.contains(s) { "in_trade" } else if hi7 > 0. && dist > -0.01 { "near" } else { "watching" };
        (s.clone(), json!({"px":px,"ch24":if r24 > 0. { px / r24 - 1. } else { 0. },"hi7":hi7,"dist":dist,"status":status,"fast":!fast_book["positions"][s.as_str()].is_null()}))
    }).collect();
    let next = floor15(now) + Duration::minutes(STAGGER_MIN as i64) + if (now.minute() % 15) >= STAGGER_MIN { Duration::seconds(STEP) } else { Duration::zero() };
    Json(json!({"mode":"crypto","updated":val(&c,"updated"),"error":val(&c,"error"),"paused":val(&c,"paused"),"stop_orders":val(&c,"stop_orders"),
        "capital":c.cfg.capital,
        "books":std::iter::once(("slow".to_string(), slow)).chain(BOOKS_META.iter().map(|(k, n, _)| (k.to_string(), sim(k, n)))).collect::<serde_json::Map<_, _>>(),
        "books_meta":std::iter::once(json!({"key":"slow","name":"Slow breakout","simulated":false,"description":"The real bot: buys a 7-day-high breakout with real paper orders, sells on a 6% trailing stop"}))
            .chain(BOOKS_META.iter().map(|(k, n, d)| json!({"key":k,"name":n,"simulated":true,"description":d}))).collect::<Vec<_>>(),
        "radar":radar,
        "feed":query_rows(&c, "SELECT body FROM feed ORDER BY time DESC, id DESC LIMIT 100"),
        "orders":query_rows(&c, "SELECT json_object('id',id,'symbol',symbol,'side',side,'qty',qty,'status',status,'reason',json_extract(body,'$.reason'),'time',json_extract(body,'$.order.created_at')) FROM intents ORDER BY rowid DESC LIMIT 50"),
        "events":query_rows(&c, "SELECT json_set(body,'$.time',time) FROM events ORDER BY id DESC LIMIT 30"),
        "next_slot":next,"universe":c.cfg.universe,"model":m["version"]}))
}

fn slow_positions_symbols(c: &App) -> Vec<String> {
    held_real(c).into_iter().map(|(s, _)| s).collect()
}

async fn equity(State(c): State<App>) -> Json<Value> {
    let db = c.db.lock().unwrap();
    let mut st = db.prepare("SELECT time,strategy,body FROM snapshots ORDER BY id").unwrap();
    let points: Vec<Value> = st.query_map([], |r| {
        let b: String = r.get(2)?;
        let v: Value = serde_json::from_str(&b).unwrap_or(json!({}));
        Ok(json!({"t":r.get::<_, String>(0)?,"s":r.get::<_, String>(1)?,"e":num(&v["equity"])}))
    }).unwrap().filter_map(|r| r.ok()).collect();
    Json(json!({"capital":c.cfg.capital,"points":points}))
}

pub fn bars_params(c: &App, q: &HashMap<String, String>) -> Option<(String, String, String, String)> {
    let symbol = q.get("symbol")?.to_string();
    let tf = q.get("tf")?.to_string();
    let start = chrono::NaiveDate::parse_from_str(q.get("start")?, "%Y-%m-%d").ok()?;
    let end = chrono::NaiveDate::parse_from_str(q.get("end")?, "%Y-%m-%d").ok()?;
    let max_days = match tf.as_str() { "1Min" => 3, "5Min" => 14, "15Min" => 31, "1Hour" => 120, "1Day" => 800, _ => return None };
    if !c.cfg.universe.contains(&symbol) || end < start || (end - start).num_days() > max_days {
        return None;
    }
    Some((symbol, tf, start.to_string(), end.to_string()))
}

async fn bars(State(c): State<App>, Query(q): Query<HashMap<String, String>>) -> std::result::Result<Json<Value>, StatusCode> {
    let (symbol, tf, start, end) = bars_params(&c, &q).ok_or(StatusCode::BAD_REQUEST)?;
    let ttl = if tf == "1Day" { 600 } else { 20 };
    let mut out: Vec<Value> = vec![];
    let mut token = String::new();
    for _ in 0..10 {
        let url = format!("{DATA}/v1beta3/crypto/us/bars?symbols={}&timeframe={tf}&start={start}T00:00:00Z&end={end}T23:59:59Z&limit=10000&sort=asc{token}", enc(&symbol));
        let page = market_get(&c, url, ttl).await.map_err(|_| StatusCode::BAD_GATEWAY)?;
        out.extend(page["bars"][&symbol].as_array().cloned().unwrap_or_default());
        match page["next_page_token"].as_str() { Some(t) => token = format!("&page_token={t}"), None => break }
    }
    Ok(Json(json!({"symbol":symbol,"tf":tf,"bars":out})))
}

async fn quotes(State(c): State<App>) -> std::result::Result<Json<Value>, StatusCode> {
    let list = c.cfg.universe.iter().map(|s| enc(s)).collect::<Vec<_>>().join(",");
    let trades = market_get(&c, format!("{DATA}/v1beta3/crypto/us/latest/trades?symbols={list}"), 3).await.map_err(|_| StatusCode::BAD_GATEWAY)?;
    let levels = val(&c, "levels");
    let out: serde_json::Map<String, Value> = c.cfg.universe.iter().map(|s| (s.clone(), json!({"px":num(&trades["trades"][s]["p"]),"ref24":num(&levels[s]["ref24"])}))).collect();
    Ok(Json(Value::Object(out)))
}

// ---------- check-crypto ----------

/// Dry run against the crypto paper account: reconcile into a TEMP database (no orders), cache bars, and compare
/// the Rust breakout replay with python/crypto.py on the same 15-minute bars.
pub async fn check() -> Result<()> {
    let keys = crypto_keys().ok_or("Crypto keys missing (CRYPTO_APCA_API_* or .env.crypto)")?;
    let cfg = load_config()?;
    let path = std::env::temp_dir().join(format!("crypto-check-{}.sqlite", std::process::id()));
    let db = Connection::open(&path)?;
    crypto_db_init(&db)?;
    let c = make_app(db, cfg, "check".into(), keys)?;
    let result = async {
        reconcile(&c).await?;
        update_bars(&c).await?;
        let (px, _) = latest(&c).await?;
        let ac = val(&c, "account");
        println!("Crypto account verified: equity ${:.2}, cash ${:.2}, positions {}, orders {}; no orders submitted",
            num(&ac["equity"]), num(&ac["cash"]), val(&c, "positions").as_array().map(|a| a.len()).unwrap_or(0), val(&c, "orders").as_array().map(|a| a.len()).unwrap_or(0));
        let bar = (floor15(Utc::now()) - Duration::seconds(STEP)).timestamp();
        let (times, closes, highs) = grid(&c, bar);
        let m = model();
        let n = (num(&m["N_h"]).max(1.) as usize) * 4;
        let trail = if num(&m["trail"]) > 0. { num(&m["trail"]) } else { 0.06 };
        println!("Cached {} 15-min bars per pair (need {} for the 7-day level)", times.len(), n + 1);
        let rust = replay(&closes, &highs, n, trail, c.cfg.max_positions);
        // Same bars to python/crypto.py (15-minute timeframe).
        let mut bars = json!({});
        {
            let db = c.db.lock().unwrap();
            for s in &c.cfg.universe {
                let mut st = db.prepare("SELECT t,o,h,l,c,v FROM bars WHERE symbol=?1 AND t<=?2 ORDER BY t")?;
                let rows: Vec<Value> = st.query_map(params![s, bar], |r| Ok(json!({"t":Utc.timestamp_opt(r.get::<_, i64>(0)?, 0).unwrap().to_rfc3339(),"o":r.get::<_, f64>(1)?,"h":r.get::<_, f64>(2)?,"l":r.get::<_, f64>(3)?,"c":r.get::<_, f64>(4)?,"v":r.get::<_, f64>(5)?})))?.filter_map(|r| r.ok()).collect();
                bars[s] = json!(rows);
            }
        }
        let now = Utc.timestamp_opt(bar + STEP, 0).unwrap();
        let t0 = std::time::Instant::now();
        let out = py_script(&c, "python/crypto.py", json!({"protocol":1,"action":"infer","timeframe":"15Min","universe":c.cfg.universe,"now":now.to_rfc3339(),"bars":bars}))?;
        let py_ms = t0.elapsed().as_millis();
        let mut agree = true;
        for (j, s) in c.cfg.universe.iter().enumerate() {
            let p_in = out["signals"][s]["score"].as_f64().unwrap_or(0.) > 0.5;
            let lv = level(&highs[j], times.len(), n);
            let pxs = px.get(s).copied().unwrap_or(0.);
            if p_in != rust[j].0 { agree = false; }
            println!("  {s:9} price {pxs:>12.6}  7d-high {lv:>12.6}  to-high {:>+6.2}%  replay rust={} python={}", if lv > 0. { (pxs / lv - 1.) * 100. } else { 0. }, rust[j].0, p_in);
        }
        println!("Replay agreement at the latest bar (Rust vs python/crypto.py): {}  · python infer {} ms", if agree { "MATCH" } else { "MISMATCH" }, py_ms);
        // Also compare at earlier cut points inside the cached window, so in-trade states get exercised.
        let (mut checked, mut in_trade, mut mismatches) = (0, 0, 0);
        for back in (0..times.len().saturating_sub(n + 1)).step_by(12).take(16) {
            let cut = times.len() - 1 - back;
            let cl: Vec<Vec<f64>> = closes.iter().map(|v| v[..=cut].to_vec()).collect();
            let hi: Vec<Vec<f64>> = highs.iter().map(|v| v[..=cut].to_vec()).collect();
            let r = replay(&cl, &hi, n, trail, c.cfg.max_positions);
            let cut_t = times[cut];
            let sub: serde_json::Map<String, Value> = c.cfg.universe.iter().map(|s| (s.clone(), json!(bars[s].as_array().unwrap().iter()
                .filter(|b| DateTime::parse_from_rfc3339(b["t"].as_str().unwrap()).map(|d| d.timestamp() <= cut_t).unwrap_or(false)).cloned().collect::<Vec<_>>()))).collect();
            let now = Utc.timestamp_opt(cut_t + STEP, 0).unwrap();
            let out = py_script(&c, "python/crypto.py", json!({"protocol":1,"action":"infer","timeframe":"15Min","universe":c.cfg.universe,"now":now.to_rfc3339(),"bars":sub}))?;
            for (j, s) in c.cfg.universe.iter().enumerate() {
                let p_in = out["signals"][s]["score"].as_f64().unwrap_or(0.) > 0.5;
                checked += 1;
                in_trade += r[j].0 as usize;
                mismatches += (p_in != r[j].0) as usize;
            }
        }
        println!("Historical cut points: {checked} pair-states compared, {in_trade} in trade, {mismatches} mismatches");
        // Synthetic series with breakouts and trailing-stop exits, through both implementations.
        let (mut syn_in, mut syn_bad, mut syn_n) = (0, 0, 0);
        for seed in 0..6u64 {
            let len = n + 400;
            let t0 = (Utc::now().timestamp() / STEP - len as i64 - 2) * STEP;
            let mut cl = vec![]; let mut hi = vec![]; let mut sb = serde_json::Map::new();
            for (j, s) in c.cfg.universe.iter().enumerate() {
                let mut x = 0x9e3779b97f4a7c15u64 ^ (seed * 131 + j as u64 + 1);
                let mut p = 100.;
                let (mut cv, mut hv, mut rows) = (vec![], vec![], vec![]);
                for k in 0..len {
                    x ^= x << 13; x ^= x >> 7; x ^= x << 17;
                    let u = (x % 10_000) as f64 / 10_000. - 0.5;
                    let drift = if (k / 150 + j) % 3 == 0 { 0.004 } else { -0.001 };
                    let o = p; p *= 1. + drift + u * 0.02;
                    let h = o.max(p) * (1. + (x % 97) as f64 / 97. * 0.004);
                    cv.push(p); hv.push(h);
                    rows.push(json!({"t":Utc.timestamp_opt(t0 + k as i64 * STEP, 0).unwrap().to_rfc3339(),"o":o,"h":h,"l":o.min(p),"c":p,"v":1.}));
                }
                cl.push(cv); hi.push(hv); sb.insert(s.clone(), json!(rows));
            }
            let r = replay(&cl, &hi, n, trail, c.cfg.max_positions);
            let now = Utc.timestamp_opt(t0 + len as i64 * STEP, 0).unwrap();
            let out = py_script(&c, "python/crypto.py", json!({"protocol":1,"action":"infer","timeframe":"15Min","universe":c.cfg.universe,"now":now.to_rfc3339(),"bars":sb}))?;
            for (j, s) in c.cfg.universe.iter().enumerate() {
                let p_in = out["signals"][s]["score"].as_f64().unwrap_or(0.) > 0.5;
                let p_peak = out["signals"][s]["features"]["peak"].as_f64();
                syn_n += 1; syn_in += r[j].0 as usize;
                if p_in != r[j].0 || (r[j].0 && p_peak.map(|pp| (pp - r[j].1).abs() > 1e-6 * pp).unwrap_or(true)) { syn_bad += 1; }
            }
        }
        println!("Synthetic replays: {syn_n} pair-states, {syn_in} in trade, {syn_bad} mismatches (state and peak)");
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    }.await;
    drop(c);
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(path.with_extension("sqlite-wal"));
    let _ = std::fs::remove_file(path.with_extension("sqlite-shm"));
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn symbols_normalize() {
        assert_eq!(norm("BTCUSD"), "BTC/USD");
        assert_eq!(norm("BTC/USD"), "BTC/USD");
        assert_eq!(norm("AAVEUSD"), "AAVE/USD");
    }
    #[test]
    fn slot_keys_and_floor() {
        let t = Utc.with_ymd_and_hms(2026, 10, 12, 17, 22, 5).unwrap();
        assert_eq!(floor15(t), Utc.with_ymd_and_hms(2026, 10, 12, 17, 15, 0).unwrap());
        assert_eq!(slot_key(floor15(t)), "2026-10-12T17q1");
        assert_eq!(slot_key(Utc.with_ymd_and_hms(2026, 10, 12, 0, 45, 0).unwrap()), "2026-10-12T00q3");
    }
    #[test]
    fn fractional_sizing() {
        assert_eq!(decimals(1e-6), 6);
        assert_eq!(decimals(0.01), 2);
        assert_eq!(decimals(1.), 0);
        assert_eq!(floor_to(1.23456789, 1e-6), 1.234567);
        assert_eq!(floor_to(0.0000009, 1e-6), 0.);
        let q = size(333_333.33, 61_240., 1e-6);
        assert!(q > 5.4 && q < 5.45, "{q}");
        assert!(q * 61_240. * 1.004 <= 333_333.34);
    }
    #[test]
    fn breakout_replay_and_trailing_stop() {
        // One pair: flat at 100 (high 101) for 4 bars, breaks to 102, rises to 110, falls 7% → stop at 6%.
        let c = vec![vec![100., 100., 100., 100., 102., 110., 102.]];
        let h = vec![vec![101., 101., 101., 101., 102., 110., 103.]];
        let r = replay(&c, &h, 4, 0.06, 3);
        assert!(!r[0].0);
        let r = replay(&[c[0][..6].to_vec()], &[h[0][..6].to_vec()], 4, 0.06, 3);
        assert!(r[0].0);
        assert_eq!(r[0].1, 110.);
        assert_eq!(level(&h[0], 4, 4), 101.);
        assert!(level(&h[0], 3, 4).is_nan());
    }
    #[test]
    fn replay_respects_max_positions_first_come() {
        let mk = |v: f64| vec![100., 100., v];
        let c = vec![mk(105.), mk(106.), mk(107.)];
        let h = vec![vec![101.; 3], vec![101.; 3], vec![101.; 3]];
        let r = replay(&c, &h, 2, 0.06, 2);
        assert_eq!(r.iter().map(|x| x.0).collect::<Vec<_>>(), vec![true, true, false]);
    }
    #[test]
    fn simulated_fee_accounting() {
        let mut b = new_book("fast", 1_000_000.);
        book_trade(&mut b, "BTC/USD", 2., 50_000., 0.003, 1_000_000., "t0");
        assert!((num(&b["cash"]) - (1_000_000. - 100_000. - 300.)).abs() < 1e-6);
        assert!((num(&b["fees"]) - 300.).abs() < 1e-9);
        book_trade(&mut b, "BTC/USD", -2., 51_000., 0.003, 1_000_000., "t1");
        assert!(b["positions"].as_object().unwrap().is_empty());
        let expected = 1_000_000. - 100_000. - 300. + 102_000. - 306.;
        assert!((num(&b["cash"]) - expected).abs() < 1e-6);
        assert_eq!(b["trades"], 2);
        let px = HashMap::new();
        assert!((book_equity(&b, &px) - expected).abs() < 1e-6);
    }
    #[tokio::test]
    async fn status_shape_matches_dashboard_contract() {
        let db = Connection::open_in_memory().unwrap();
        crypto_db_init(&db).unwrap();
        let cfg: Config = toml::from_str(&std::fs::read_to_string("crypto.toml").unwrap()).unwrap();
        let c = make_app(db, cfg, "t".into(), ("k".into(), "s".into())).unwrap();
        put(&c, "positions", &json!([{"symbol":"SOLUSD","qty":"10","avg_entry_price":"100","current_price":"110","unrealized_pl":"100","side":"long"}])).unwrap();
        put(&c, "peaks", &json!({"SOL/USD":112.})).unwrap();
        let Json(v) = status(State(c.clone())).await;
        assert_eq!(v["mode"], "crypto");
        assert_eq!(v["capital"], 1_000_000.);
        for k in ["slow", "fast", "random", "random_fast", "dip", "revert", "trend", "hold_btc", "hold_all"] {
            for f in ["name", "equity", "fees_paid", "positions"] {
                assert!(!v["books"][k][f].is_null(), "{k}.{f}");
            }
        }
        let meta = v["books_meta"].as_array().unwrap();
        assert_eq!(meta.len(), 1 + BOOKS_META.len());
        assert_eq!(meta[0]["key"], "slow");
        assert_eq!(meta[0]["simulated"], false);
        assert!(meta[1..].iter().all(|m| m["simulated"] == true && m["name"].is_string() && m["description"].is_string()));
        let p = &v["books"]["slow"]["positions"][0];
        assert_eq!(p["symbol"], "SOL/USD");
        assert!((num(&p["stop"]) - 112. * 0.94).abs() < 1e-9);
        assert_eq!(v["radar"]["SOL/USD"]["status"], "in_trade");
        assert_eq!(v["universe"].as_array().unwrap().len(), 13);
        assert!(v["feed"].is_array() && v["orders"].is_array() && v["events"].is_array() && v["next_slot"].is_string());
        let Json(e) = equity(State(c)).await;
        assert!(e["points"].is_array());
    }
    #[test]
    fn random_book_shuffle_is_reproducible_permutation() {
        let mut a = vec!["A", "B", "C", "D", "E"];
        let mut b = a.clone();
        shuffle(&mut a, "2026-10-12T17q1");
        shuffle(&mut b, "2026-10-12T17q1");
        assert_eq!(a, b);
        let mut s = a.clone();
        s.sort();
        assert_eq!(s, vec!["A", "B", "C", "D", "E"]);
    }

    /// `n` closes rising linearly from `start` by `step` per bar, ending at `last`.
    fn line(n: usize, start: f64, step: f64) -> Vec<f64> { (0..n).map(|k| start + step * k as f64).collect() }

    #[test]
    fn dip_picks_worst_4h_returns_first() {
        let i = H4 + 4;
        let closes = vec![line(i + 1, 100., 1.), line(i + 1, 100., -1.), line(i + 1, 100., -2.), line(i + 1, 100., 0.), vec![f64::NAN; i + 1]];
        let p = dip_pick(&closes, i, 3);
        assert_eq!(p.iter().map(|x| x.0).collect::<Vec<_>>(), vec![2, 1, 3], "worst first; the coin without history is skipped");
        assert!(p[0].1 < p[1].1 && p[1].1 < 0. && p[2].1 == 0.);
        assert!(dip_pick(&closes, H4 - 1, 3).is_empty(), "no picks without 4h of history");
    }

    #[test]
    fn trend_needs_both_averages_and_momentum() {
        let up = line(H24 + 1, 100., 0.5);
        assert!(trend_entry(&up, H24).is_some_and(|r| r > 0.));
        assert!(!trend_exit(&up, H24, 0.));
        let down = line(H24 + 1, 200., -0.5);
        assert!(trend_entry(&down, H24).is_none());
        assert!(trend_exit(&down, H24, 0.));
        // Long downtrend, then a 4h bounce: above the 4h average with positive momentum, but still below the 24h one.
        let mut bounce = line(H24 + 1, 200., -1.);
        for k in 0..H4 { bounce[H24 - H4 + 1 + k] = 121. + k as f64; }
        let i = H24;
        assert!(bounce[i] > mean_std(&bounce, i, H4).unwrap().0 && ret(&bounce, i, H4) > 0.);
        assert!(bounce[i] < mean_std(&bounce, i, H24).unwrap().0);
        assert!(trend_entry(&bounce, i).is_none(), "below the 24h average: no entry");
        assert!(trend_entry(&up, H24 - 2).is_none(), "needs 24h of history");
    }

    #[test]
    fn mean_reversion_enters_below_two_std_and_exits() {
        let mut cl: Vec<f64> = (0..H24).map(|k| 100. + if k % 2 == 0 { 1. } else { -1. }).collect();
        cl.push(90.);
        let i = H24;
        assert!(revert_entry(&cl, i, REVERT_Z).is_some_and(|z| z < -2.));
        assert!(revert_entry(&cl, i - 1, REVERT_Z).is_none(), "an ordinary bar isn't 2 std below");
        assert_eq!(revert_exit(&cl, i, 0), None, "still below the mean: hold");
        assert_eq!(revert_exit(&cl, i, REVERT_MAX_SLOTS), Some("12h time limit"));
        cl.push(105.);
        assert_eq!(revert_exit(&cl, i + 1, 3), Some("back at 24h mean"));
    }

    #[test]
    fn random_fast_matches_fast_turnover_and_is_seeded() {
        let pairs: Vec<String> = ["A", "B", "C", "D", "E", "F", "G"].iter().map(|s| s.to_string()).collect();
        let (s0, b0) = random_fast_swap(&[], &pairs, 2, 3, "k1");
        assert!(s0.is_empty() && b0.len() == 3, "first slot fills up to max");
        let held = b0.clone();
        let (s1, b1) = random_fast_swap(&held, &pairs, 2, 3, "k2");
        assert_eq!(s1.len(), 2, "swaps as many coins as Fast momentum did");
        assert_eq!(b1.len(), 2, "refills back to max");
        assert!(s1.iter().all(|s| held.contains(s)) && b1.iter().all(|b| !held.contains(b)));
        assert_eq!(random_fast_swap(&held, &pairs, 2, 3, "k2"), (s1.clone(), b1.clone()), "same seed, same picks");
        let (s2, b2) = random_fast_swap(&held, &pairs, 0, 3, "k3");
        assert!(s2.is_empty() && b2.is_empty(), "no swaps when Fast momentum held still");
        // Different slots give different picks at least sometimes.
        let picks: std::collections::HashSet<Vec<String>> = (0..20).map(|k| random_fast_swap(&[], &pairs, 0, 3, &format!("s{k}")).1).collect();
        assert!(picks.len() > 5);
    }

    // ---------- Practice-book replays on a synthetic path ----------

    const T0: i64 = 1_790_812_800; // 2026-10-01 00:00 UTC

    /// Seeded 15-minute closes per coin: a random walk with drifting regimes and occasional jumps, so every practice
    /// rule enters and exits.
    fn synth(pairs: usize, len: usize, seed: u64) -> Vec<Vec<f64>> {
        (0..pairs).map(|j| {
            let mut x = 0x9e3779b97f4a7c15u64 ^ (seed * 131 + j as u64 + 1);
            let mut p = 100.;
            (0..len).map(|k| {
                x ^= x << 13; x ^= x >> 7; x ^= x << 17;
                let u = (x % 10_000) as f64 / 10_000. - 0.5;
                let drift = match (k / 60 + j) % 4 { 0 => 0.002, 2 => -0.0015, _ => 0. };
                let jump = if x.is_multiple_of(211) { -0.04 } else if x.is_multiple_of(223) { 0.03 } else { 0. };
                p *= 1. + drift + u * 0.012 + jump;
                p
            }).collect()
        }).collect()
    }

    const TEST_TOML: &str = r#"universe = ["BTC/USD", "ETH/USD", "SOL/USD", "XRP/USD", "ADA/USD", "DOGE/USD", "LTC/USD", "DOT/USD"]
capital = 1000000.0
max_allocation = 0.3333
max_positions = 3
stale_seconds = 900
python = ".venv/bin/python"
"#;

    fn sim_app(db: Connection, extra: &str) -> App {
        crypto_db_init(&db).unwrap();
        let cfg: Config = toml::from_str(&format!("{TEST_TOML}{extra}")).unwrap();
        make_app(db, cfg, "t".into(), ("k".into(), "s".into())).unwrap()
    }

    /// Run the practice books over slots `from..to` of `cl`; one line per feed entry ("slot book side symbol qty price
    /// reason"), as recorded by feed_sim.
    fn run_books(c: &App, cl: &[Vec<f64>], from: usize, to: usize) -> Vec<String> {
        let mut out = vec![];
        let mut last: i64 = c.db.lock().unwrap().query_row("SELECT coalesce(max(id),0) FROM feed", [], |r| r.get(0)).unwrap();
        let half: HashMap<String, f64> = c.cfg.universe.iter().enumerate().map(|(j, s)| (s.clone(), 0.0004 + 0.0001 * j as f64)).collect();
        let signal = vec![false; c.cfg.universe.len()];
        for i in from..to {
            let bar = T0 + i as i64 * STEP;
            let px: HashMap<String, f64> = c.cfg.universe.iter().enumerate().map(|(j, s)| (s.clone(), cl[j][i])).collect();
            practice_books(c, bar, i, cl, &px, &half, &json!({}), &slot_key(Utc.timestamp_opt(bar, 0).unwrap()), &signal, 0.06, &Utc::now().to_rfc3339()).unwrap();
            let db = c.db.lock().unwrap();
            let mut st = db.prepare("SELECT id, body FROM feed WHERE id > ?1 ORDER BY id").unwrap();
            for (id, b) in st.query_map([last], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))).unwrap().filter_map(|r| r.ok()) {
                let v: Value = serde_json::from_str(&b).unwrap();
                out.push(format!("{i} {} {} {} {:.9e} {:.6} {}", v["book"].as_str().unwrap(), v["side"].as_str().unwrap(), v["symbol"].as_str().unwrap(),
                    num(&v["qty"]), num(&v["price"]), v["reason"].as_str().unwrap()));
                last = id;
            }
        }
        out
    }

    fn summary(c: &App) -> Vec<String> {
        ["fast", "random_fast", "dip", "revert", "trend"].iter().map(|k| {
            let b = val(c, &format!("book:{k}"));
            format!("{k} cash {:.4} fees {:.4} trades {} eq {:.4}", num(&b["cash"]), num(&b["fees"]), b["trades"], num(&b["equity"]))
        }).collect()
    }

    /// tests/fixtures/crypto_books_baseline.txt.gz was recorded from run_slot before the [books] knobs existed (same
    /// path, same costs). Without a [books] section every practice decision must match it exactly.
    #[test]
    fn practice_books_match_pinned_baseline() {
        let c = sim_app(Connection::open_in_memory().unwrap(), "");
        let cl = synth(8, 700, 7);
        let mut got = run_books(&c, &cl, 100, 700);
        got.extend(summary(&c));
        let mut want = String::new();
        std::io::Read::read_to_string(&mut flate2::read::GzDecoder::new(std::fs::File::open("tests/fixtures/crypto_books_baseline.txt.gz").unwrap()), &mut want).unwrap();
        let want: Vec<&str> = want.lines().collect();
        for (k, (g, w)) in got.iter().zip(&want).enumerate() {
            assert_eq!(g, w, "first difference at line {k}");
        }
        assert_eq!(got.len(), want.len());
    }

    /// A feed line from run_books: (slot index, book, side, symbol).
    fn parse(line: &str) -> (usize, String, String, String) {
        let f: Vec<&str> = line.splitn(5, ' ').collect();
        (f[0].parse().unwrap(), f[1].into(), f[2].into(), f[3].into())
    }

    fn of<'a>(trace: &'a [String], book: &'a str, side: &'a str) -> impl Iterator<Item = (usize, String)> + 'a {
        trace.iter().map(|l| parse(l)).filter(move |(_, b, s, _)| b == book && s == side).map(|(i, _, _, sym)| (i, sym))
    }

    fn day_of(i: usize) -> i64 { (T0 + i as i64 * STEP).div_euclid(86400) }

    /// `[books]` block of crypto.toml's commented example `name` ("A" or "B"), uncommented.
    fn example(name: &str) -> String {
        let text = std::fs::read_to_string("crypto.toml").unwrap();
        let start = text.lines().position(|l| l.starts_with(&format!("# Option {name}:"))).unwrap();
        text.lines().skip(start + 1).take_while(|l| *l != "#" && l.starts_with("# ")).map(|l| &l[2..]).collect::<Vec<_>>().join("\n") + "\n"
    }

    const SLOTS: (usize, usize) = (100, 700);

    fn replay_with(extra: &str) -> Vec<String> {
        let c = sim_app(Connection::open_in_memory().unwrap(), extra);
        run_books(&c, &synth(8, SLOTS.1, 7), SLOTS.0, SLOTS.1)
    }

    #[test]
    fn books_config_is_optional_and_validated() {
        let cfg: Config = toml::from_str(TEST_TOML).unwrap();
        let b = &cfg.books;
        assert!(b.max_buys_per_day.is_none() && b.fast.every_minutes.is_none() && b.fast.min_entry_return_1h.is_none());
        assert!(b.dip.every_minutes.is_none() && b.dip.min_drop_4h.is_none() && b.dip.keep_rank.is_none());
        assert!(b.trend.every_minutes.is_none() && b.trend.exit_band.is_none() && b.revert.every_minutes.is_none() && b.revert.entry_z.is_none());
        // The live crypto.toml sets nothing: merging this changes no live book.
        let live: Config = toml::from_str(&std::fs::read_to_string("crypto.toml").unwrap()).unwrap();
        assert!(live.books.max_buys_per_day.is_none() && live.books.fast.every_minutes.is_none() && live.books.dip.keep_rank.is_none());
        // Both commented examples parse and pass the checks, with the research's values.
        let a: Config = toml::from_str(&format!("{TEST_TOML}{}", example("A"))).unwrap();
        a.books.check(3).unwrap();
        assert_eq!(a.books.max_buys_per_day, Some(2));
        assert!(a.books.fast.every_minutes.is_none());
        let bb: Config = toml::from_str(&format!("{TEST_TOML}{}", example("B"))).unwrap();
        bb.books.check(3).unwrap();
        let r = &bb.books;
        assert_eq!((r.max_buys_per_day, r.fast.every_minutes, r.fast.min_entry_return_1h), (Some(2), Some(1440), Some(0.01)));
        assert_eq!((r.dip.every_minutes, r.dip.min_drop_4h, r.dip.keep_rank), (Some(1440), Some(0.02), Some(5)));
        assert_eq!((r.trend.every_minutes, r.trend.exit_band, r.revert.every_minutes, r.revert.entry_z), (Some(1440), Some(0.01), Some(1440), Some(3.)));
        // Random (fast) can't be configured apart from Fast momentum; knobs only go to the book they belong to.
        for bad in ["[books.random_fast]\nevery_minutes = 60\n", "[books.trend]\nentry_z = 3.0\n", "[books]\nmax_buys = 2\n"] {
            assert!(toml::from_str::<Config>(&format!("{TEST_TOML}{bad}")).is_err(), "{bad}");
        }
        for bad in ["[books.fast]\nevery_minutes = 20\n", "[books.dip]\nevery_minutes = 0\n", "[books.revert]\nevery_minutes = 420\n",
            "[books]\nmax_buys_per_day = 0\n", "[books.dip]\nkeep_rank = 2\n", "[books.trend]\nexit_band = 1.5\n", "[books.revert]\nentry_z = -1.0\n"] {
            let c: Config = toml::from_str(&format!("{TEST_TOML}{bad}")).unwrap();
            assert!(c.books.check(3).is_err(), "{bad}");
        }
    }

    #[test]
    fn cadence_is_aligned_to_utc_midnight() {
        let midnight = T0;
        assert!(decides(midnight - STEP, Some(1440)), "the 23:45 bar closes at 00:00: the daily decision");
        assert!(!decides(midnight, Some(1440)) && !decides(midnight + 3600, Some(1440)));
        assert!(decides(midnight + 45 * 60, Some(60)) && !decides(midnight + 30 * 60, Some(60)));
        assert!(decides(midnight + 3 * 3600 + 45 * 60, Some(240)) && !decides(midnight + 2 * 3600 + 45 * 60, Some(240)));
        assert!((0..96).all(|k| decides(midnight + k * STEP, None) && decides(midnight + k * STEP, Some(15))));
    }

    #[test]
    fn every_minutes_trades_only_on_its_grid_and_still_marks() {
        let c = sim_app(Connection::open_in_memory().unwrap(),
            "[books.fast]\nevery_minutes = 240\n[books.dip]\nevery_minutes = 1440\n[books.trend]\nevery_minutes = 60\n[books.revert]\nevery_minutes = 240\n");
        let cl = synth(8, SLOTS.1, 7);
        let grid = |book: &str| match book { "dip" => 96, "trend" => 4, _ => 16 };
        let mut trace = vec![];
        let mut eq_moved = HashMap::<&str, usize>::new();
        for i in SLOTS.0..SLOTS.1 {
            let before: Vec<(f64, u64)> = ["fast", "random_fast", "dip", "trend", "revert"].iter()
                .map(|k| { let b = val(&c, &format!("book:{k}")); (num(&b["equity"]), b["trades"].as_u64().unwrap_or(0)) }).collect();
            trace.extend(run_books(&c, &cl, i, i + 1));
            for (k, (e0, t0)) in ["fast", "random_fast", "dip", "trend", "revert"].iter().zip(before) {
                let b = val(&c, &format!("book:{k}"));
                if (i + 1) % grid(k) != 0 {
                    assert_eq!(b["trades"].as_u64().unwrap_or(0), t0, "{k} traded off its grid at slot {i}");
                    if num(&b["equity"]) != e0 { *eq_moved.entry(k).or_default() += 1; }
                }
            }
        }
        for book in ["fast", "random_fast", "dip", "trend", "revert"] {
            let slots: Vec<usize> = trace.iter().map(|l| parse(l)).filter(|x| x.1 == book).map(|x| x.0).collect();
            assert!(!slots.is_empty(), "{book} never traded");
            assert!(slots.iter().all(|i| (i + 1) % grid(book) == 0), "{book} decided off its grid");
            assert!(eq_moved.get(book).copied().unwrap_or(0) > 10, "{book} not marked between decisions");
        }
        // Fewer trades than the 15-minute books.
        let base = replay_with("");
        for book in ["fast", "random_fast", "dip", "trend"] {
            assert!(of(&trace, book, "buy").count() < of(&base, book, "buy").count(), "{book}");
        }
    }

    #[test]
    fn daily_cap_limits_entries_and_resets_at_utc_midnight() {
        let trace = replay_with("[books]\nmax_buys_per_day = 2\n");
        let base = replay_with("");
        for book in ["fast", "random_fast", "dip", "trend", "revert"] {
            let mut per_day = std::collections::BTreeMap::<i64, usize>::new();
            for (i, _) in of(&trace, book, "buy") { *per_day.entry(day_of(i)).or_default() += 1; }
            assert!(per_day.values().all(|n| *n <= 2), "{book}: {per_day:?}");
            if book != "revert" {
                // Busy books hit the cap and buy again after midnight, every day of the path.
                assert!(per_day.len() >= 6 && per_day.values().filter(|n| **n == 2).count() >= 5, "{book}: {per_day:?}");
                assert!(of(&trace, book, "buy").count() < of(&base, book, "buy").count());
            }
        }
        // The first entries of each new day come at its very first slots (the count starts over at 00:00 UTC).
        let fast_days: Vec<(usize, i64)> = of(&trace, "fast", "buy").map(|(i, _)| (i, day_of(i))).collect();
        let starts = fast_days.windows(2).filter(|w| w[1].1 != w[0].1).map(|w| w[1].0 % 96).collect::<Vec<_>>();
        assert!(starts.iter().all(|k| *k < 4), "first fast buy of a day lands right after midnight: {starts:?}");
    }

    #[test]
    fn daily_cap_survives_a_restart() {
        let extra = "[books]\nmax_buys_per_day = 2\n";
        let cl = synth(8, SLOTS.1, 7);
        let straight = replay_with(extra);
        // Restart right after Fast momentum's first capped day filled up, mid-day.
        let (k, _) = of(&straight, "fast", "buy").nth(1).unwrap();
        let (k, day) = (k + 1, day_of(k));
        assert!(day_of(k + 8) == day, "restart point is mid-day");
        let path = std::env::temp_dir().join(format!("crypto-books-restart-{}.sqlite", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let run = |wipe: bool| {
            let _ = std::fs::remove_file(&path);
            let c = sim_app(Connection::open(&path).unwrap(), extra);
            let mut t = run_books(&c, &cl, SLOTS.0, k);
            let fast_before = val(&c, "book:fast");
            drop(c);
            let c = sim_app(Connection::open(&path).unwrap(), extra);
            assert_eq!(val(&c, "book:fast")["buys_day"], fast_before["buys_day"], "the count is in the persisted book");
            if wipe {
                for b in ["fast", "random_fast", "dip", "trend", "revert"] {
                    let mut v = val(&c, &format!("book:{b}"));
                    v.as_object_mut().unwrap().remove("buys_day");
                    put(&c, &format!("book:{b}"), &v).unwrap();
                }
            }
            t.extend(run_books(&c, &cl, k, SLOTS.1));
            drop(c);
            t
        };
        assert_eq!(run(false), straight, "a restart changes no decision");
        let forgot = run(true);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("sqlite-wal"));
        let _ = std::fs::remove_file(path.with_extension("sqlite-shm"));
        // Sanity: had the count been lost at the restart, the same day would have gone past the cap.
        assert!(of(&forgot, "fast", "buy").filter(|(i, _)| day_of(*i) == day).count() > 2);
    }

    /// Per slot: (buys, sells) of a book.
    fn turnover(trace: &[String], book: &str) -> std::collections::BTreeMap<usize, (usize, usize)> {
        let mut m = std::collections::BTreeMap::new();
        for (i, b, side, _) in trace.iter().map(|l| parse(l)) {
            if b == book {
                let e: &mut (usize, usize) = m.entry(i).or_default();
                if side == "buy" { e.0 += 1 } else { e.1 += 1 }
            }
        }
        m
    }

    #[test]
    fn random_fast_follows_fast_cadence_cap_and_turnover() {
        for extra in ["", "[books]\nmax_buys_per_day = 2\n", "[books.fast]\nevery_minutes = 60\n",
            "[books]\nmax_buys_per_day = 3\n[books.fast]\nevery_minutes = 60\nmin_entry_return_1h = 0.005\n", &example("B")] {
            let trace = replay_with(extra);
            let (f, r) = (turnover(&trace, "fast"), turnover(&trace, "random_fast"));
            assert!(!f.is_empty(), "{extra}");
            assert_eq!(f, r, "random_fast trades in the same slots, as many coins each way, as fast ({extra})");
        }
        // With an entry threshold, Fast momentum is sometimes not fully invested; Random (fast) matches its coin count.
        let c = sim_app(Connection::open_in_memory().unwrap(), "[books.fast]\nmin_entry_return_1h = 0.01\n");
        let cl = synth(8, SLOTS.1, 7);
        let mut partial = 0;
        for i in SLOTS.0..SLOTS.1 {
            run_books(&c, &cl, i, i + 1);
            let n = |k: &str| val(&c, &format!("book:{k}"))["positions"].as_object().map(|m| m.len()).unwrap_or(0);
            assert_eq!(n("fast"), n("random_fast"), "slot {i}");
            partial += (n("fast") < 3) as usize;
        }
        assert!(partial > 20);
    }

    #[test]
    fn entry_thresholds_and_exit_band_follow_the_research_rules() {
        let cl = synth(8, SLOTS.1, 7);
        let j = |s: &str| ["BTC/USD", "ETH/USD", "SOL/USD", "XRP/USD", "ADA/USD", "DOGE/USD", "LTC/USD", "DOT/USD"].iter().position(|p| *p == s).unwrap();
        let base = replay_with("");

        // Fast: buys a top-3 coin only above +1% / 1h; exits unchanged (dropped out of the top 3).
        let t = replay_with("[books.fast]\nmin_entry_return_1h = 0.01\n");
        assert!(of(&t, "fast", "buy").count() > 10);
        assert!(of(&t, "fast", "buy").all(|(i, s)| ret(&cl[j(&s)], i, 4) > 0.01));
        assert!(of(&base, "fast", "buy").any(|(i, s)| ret(&cl[j(&s)], i, 4) <= 0.01), "the live rule buys below the threshold");

        // Dip: buys a bottom-3 coin only below -2% / 4h, keeps it while among the worst 5.
        let t = replay_with("[books.dip]\nmin_drop_4h = 0.02\nkeep_rank = 5\n");
        assert!(of(&t, "dip", "buy").count() > 5);
        assert!(of(&t, "dip", "buy").all(|(i, s)| ret(&cl[j(&s)], i, H4) < -0.02 && dip_pick(&cl, i, 3).iter().any(|x| x.0 == j(&s))));
        assert!(of(&t, "dip", "sell").all(|(i, s)| !dip_pick(&cl, i, 5).iter().any(|x| x.0 == j(&s))));
        assert!(of(&base, "dip", "sell").any(|(i, s)| dip_pick(&cl, i, 5).iter().any(|x| x.0 == j(&s))), "the live rule sells ranks 4-5");
        assert!(of(&t, "dip", "buy").count() < of(&base, "dip", "buy").count());
        // keep_rank alone: same entries rule, fewer sells.
        let k = replay_with("[books.dip]\nkeep_rank = 5\n");
        assert!(of(&k, "dip", "sell").count() < of(&base, "dip", "sell").count());

        // Trend: sells only more than 1% below the 4h average.
        let t = replay_with("[books.trend]\nexit_band = 0.01\n");
        assert!(of(&t, "trend", "sell").count() > 3);
        assert!(of(&t, "trend", "sell").all(|(i, s)| { let c = &cl[j(&s)]; c[i] < mean_std(c, i, H4).unwrap().0 * 0.99 }));
        assert!(of(&base, "trend", "sell").any(|(i, s)| { let c = &cl[j(&s)]; c[i] >= mean_std(c, i, H4).unwrap().0 * 0.99 }));
        assert!(of(&t, "trend", "sell").count() < of(&base, "trend", "sell").count());

        // Mean reversion: enters only more than 3 std below the 24h mean.
        let t = replay_with("[books.revert]\nentry_z = 3.0\n");
        let z = |i: usize, s: &str| { let c = &cl[j(s)]; let (mu, sd) = mean_std(c, i, H24).unwrap(); (c[i] - mu) / sd };
        assert!(of(&t, "revert", "buy").count() > 0);
        assert!(of(&t, "revert", "buy").all(|(i, s)| z(i, &s) < -3.));
        assert!(of(&base, "revert", "buy").any(|(i, s)| z(i, &s) >= -3.));
        assert!(of(&t, "revert", "buy").count() < of(&base, "revert", "buy").count());

        // No knob for one book touches another.
        let only = |t: &[String], book: &str| t.iter().filter(|l| parse(l).1 == book).cloned().collect::<Vec<_>>();
        let t = replay_with("[books.trend]\nexit_band = 0.01\n[books.revert]\nentry_z = 3.0\n");
        for book in ["fast", "random_fast", "dip"] { assert_eq!(only(&t, book), only(&base, book), "{book}"); }
    }
}
