// Intraday mode: 15-minute decision slots, long (and optionally short), flat by 15:50 ET.
// Reuses the paper-mode safety rails: clean dedicated account, persisted intents, execution-ledger reconciliation.
// Shadow books (random + challengers) are simulated next to the real book with the same policy and costs.
use super::{event, num, put, py_script, reconcile, safe_qty, submit, submit_order, terminal, val, App, Result, DATA};
use chrono::{Timelike, Utc};
use chrono_tz::America::New_York;
use rusqlite::params;
use serde_json::{json, Value};

pub const FIRST_SLOT: u32 = 9 * 60 + 45;
pub const LAST_SLOT: u32 = 15 * 60 + 30;
pub const FLATTEN: u32 = 15 * 60 + 50;
pub const SLOT_MINUTES: u32 = 15;
pub const MIN_HOLD_SLOTS: u32 = 3;
/// Simulated cost per side for shadow books (matches the research cost assumption).
pub const SHADOW_COST: f64 = 0.0005;

/// Slot index for an ET minute-of-day, or None outside 09:45–15:30.
pub fn slot(minute: u32) -> Option<u32> {
    (FIRST_SLOT..=LAST_SLOT).contains(&minute).then(|| (minute - FIRST_SLOT) / SLOT_MINUTES)
}

/// Strongest picks: longs with score > threshold and (if allowed) shorts with score < −threshold,
/// ranked by |score|, at most `max`. Side is +1 long, −1 short.
pub fn targets(signals: &Value, threshold: f64, max: usize, allow_short: bool) -> Vec<(String, f64)> {
    let mut ranked: Vec<(String, f64, f64)> = signals
        .as_object()
        .map(|m| {
            m.iter()
                .filter_map(|(s, v)| {
                    let x = v["score"].as_f64().filter(|x| x.is_finite())?;
                    if x > threshold {
                        Some((s.clone(), 1., x))
                    } else if allow_short && x < -threshold {
                        Some((s.clone(), -1., -x))
                    } else {
                        None
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    ranked.sort_by(|a, b| b.2.partial_cmp(&a.2).unwrap().then(a.0.cmp(&b.0)));
    ranked.into_iter().take(max).map(|(s, side, _)| (s, side)).collect()
}

/// Slot plan with hysteresis (policy "d_half" from python/research_intraday.py): keep a holding while it is a
/// top pick on the same side, its side-adjusted score stays above half the threshold, or it was entered fewer
/// than MIN_HOLD_SLOTS slots ago. `held` is (symbol, side, entry slot). Returns (keep, enter with side, exit).
pub fn plan(signals: &Value, threshold: f64, max: usize, allow_short: bool, held: &[(String, f64, u32)], slot: u32)
    -> (Vec<String>, Vec<(String, f64)>, Vec<String>) {
    let top = targets(signals, threshold, max, allow_short);
    let (mut keep, mut exit) = (vec![], vec![]);
    for (sym, side, entered) in held {
        let score = signals[sym]["score"].as_f64().unwrap_or(f64::NAN);
        let same_side_pick = top.iter().any(|(s, d)| s == sym && d == side);
        if same_side_pick || side * score > threshold / 2. || slot.saturating_sub(*entered) < MIN_HOLD_SLOTS {
            keep.push(sym.clone());
        } else {
            exit.push(sym.clone());
        }
    }
    let room = max.saturating_sub(keep.len());
    let enter = top.into_iter().filter(|(s, _)| !held.iter().any(|(h, _, _)| h == s)).take(room).collect();
    (keep, enter, exit)
}

/// Deterministic xorshift for the random shadow book (reproducible per session and slot).
fn rng(seed: &str) -> impl FnMut() -> u64 {
    let mut x = seed.bytes().fold(0xcbf29ce484222325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3)) | 1;
    move || { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x }
}

/// Same-policy random baseline: the real scores shuffled across symbols (same count above threshold, same timing).
pub fn shuffled(signals: &Value, seed: &str) -> Value {
    let Some(m) = signals.as_object() else { return json!({}) };
    let syms: Vec<&String> = m.keys().collect();
    let mut scores: Vec<Value> = m.values().map(|v| v["score"].clone()).collect();
    let mut next = rng(seed);
    for i in (1..scores.len()).rev() {
        scores.swap(i, (next() % (i as u64 + 1)) as usize);
    }
    Value::Object(syms.into_iter().zip(scores).map(|(s, x)| (s.clone(), json!({"score":x}))).collect())
}

fn outstanding(a: &App) -> Result<bool> {
    let db = a.db.lock().unwrap();
    let mut st = db.prepare("SELECT status FROM intents")?;
    let states = st.query_map([], |r| r.get::<_, String>(0))?;
    let answer = states.filter_map(|r| r.ok()).any(|s| !terminal(&s));
    Ok(answer)
}

/// Signed broker quantity: negative for shorts regardless of how the broker signs `qty`.
pub fn signed_qty(p: &Value) -> f64 {
    let q = num(&p["qty"]).abs();
    if p["side"] == "short" { -q } else { q }
}

fn positions_of(list: &Value) -> Vec<(String, f64)> {
    list.as_array()
        .map(|ps| ps.iter().map(|p| (p["symbol"].as_str().unwrap_or("").to_string(), signed_qty(p))).filter(|(_, q)| *q != 0.).collect())
        .unwrap_or_default()
}

fn held(a: &App) -> Vec<(String, f64)> {
    positions_of(&val(a, "positions"))
}

/// Symbols traded today. With a scanner: today's scanned list plus anything held plus SPY (benchmark and
/// market features). Without one: the configured universe.
pub fn working_set(a: &App) -> Vec<String> {
    if a.cfg.scanner.is_none() {
        return a.cfg.universe.clone();
    }
    let mut out: Vec<String> = val(a, "universe_today")["symbols"]
        .as_array()
        .map(|v| v.iter().filter_map(|s| s.as_str().map(String::from)).collect())
        .unwrap_or_default();
    for (s, _) in held(a) {
        if !out.contains(&s) {
            out.push(s);
        }
    }
    if !out.iter().any(|s| s == "SPY") {
        out.push("SPY".into());
    }
    out.retain(|s| a.cfg.universe.contains(s) || s == "SPY");
    out
}

async fn latest_prices(a: &App, symbols: &[String]) -> Result<Value> {
    let mut prices = json!({});
    for chunk in symbols.chunks(100) {
        let page = a
            .api(reqwest::Method::GET, format!("{DATA}/v2/stocks/trades/latest?symbols={}&feed=iex", chunk.join(",")), None)
            .await?;
        if let Some(m) = page["trades"].as_object() {
            for (k, v) in m {
                prices[k] = v.clone();
            }
        }
    }
    Ok(prices)
}

/// Multi-symbol bars since `start` (a date), in chunks of 100 symbols, following page tokens.
async fn bars_for(a: &App, symbols: &[String], tf: &str, start: &str) -> Result<Value> {
    let end = Utc::now().format("%Y-%m-%dT%H:%M:%SZ");
    let mut bars = json!({});
    for chunk in symbols.chunks(100) {
        let list = chunk.join(",");
        let mut token = String::new();
        for _ in 0..50 {
            let url = format!("{DATA}/v2/stocks/bars?symbols={list}&timeframe={tf}&start={start}T00:00:00Z&end={end}&feed=iex&adjustment=split&limit=10000&sort=asc{token}");
            let page = a.api(reqwest::Method::GET, url, None).await?;
            for sym in chunk {
                let mut existing = bars[sym].as_array().cloned().unwrap_or_default();
                existing.extend(page["bars"][sym].as_array().cloned().unwrap_or_default());
                bars[sym] = json!(existing);
            }
            match page["next_page_token"].as_str() {
                Some(t) => token = format!("&page_token={t}"),
                None => break,
            }
        }
    }
    Ok(bars)
}

/// Once per session (first slot), pick today's symbols from the pool with the scanner script.
async fn scan(a: &App, session: &str, scanner: &str) -> Result<()> {
    if val(a, "universe_today")["session"] == json!(session) {
        return Ok(());
    }
    let pool = &a.cfg.universe;
    let since = (Utc::now() - chrono::Duration::days(45)).format("%Y-%m-%d").to_string();
    let daily = bars_for(a, pool, "1Day", &since).await?;
    let mut snapshots = json!({});
    for chunk in pool.chunks(200) {
        let page = a
            .api(reqwest::Method::GET, format!("{DATA}/v2/stocks/snapshots?symbols={}&feed=iex", chunk.join(",")), None)
            .await?;
        if let Some(m) = page.as_object() {
            for (k, v) in m {
                snapshots[k] = v.clone();
            }
        }
    }
    let out = py_script(a, scanner, json!({"protocol":1,"action":"scan","now":Utc::now().to_rfc3339(),"snapshots":snapshots,"daily":daily}))?;
    let mut symbols: Vec<Value> = out["symbols"].as_array().cloned().unwrap_or_default();
    symbols.retain(|s| s.as_str().is_some_and(|s| pool.iter().any(|p| p == s)));
    put(a, "universe_today", &json!({"session":session,"symbols":symbols,"reasons":out["reasons"],"at":Utc::now()}))?;
    event(a, &format!("Scanner picked {} symbols for {session}", symbols.len()));
    Ok(())
}

/// Shortable and easy to borrow today (cached per session).
async fn shortable(a: &App, session: &str, sym: &str) -> bool {
    let mut cache = val(a, "shortable");
    if cache["session"] != json!(session) {
        cache = json!({"session":session,"symbols":{}});
    }
    if let Some(ok) = cache["symbols"][sym].as_bool() {
        return ok;
    }
    let ok = match a.get(&format!("/v2/assets/{sym}")).await {
        Ok(asset) => asset["shortable"] == true && asset["easy_to_borrow"] == true && asset["tradable"] == true,
        Err(_) => false,
    };
    cache["symbols"][sym] = json!(ok);
    let _ = put(a, "shortable", &cache);
    ok
}

/// Close everything from 15:50 ET (or 10 minutes before an early close): sell longs, buy back shorts.
/// Each tick retries with a fresh intent id; IOC limits first, market orders in the last 5 minutes.
async fn flatten(a: &App, session: &str, minute: u32, close_minute: u32, positions: Vec<(String, f64)>) -> Result<()> {
    if positions.is_empty() {
        put(a, "flattened", &json!(session))?;
        return Ok(());
    }
    let market = minute + 5 >= close_minute;
    let syms: Vec<String> = positions.iter().map(|(s, _)| s.clone()).collect();
    let prices = if market { json!({}) } else { latest_prices(a, &syms).await? };
    for (sym, qty) in positions {
        let px = if market { 0. } else { num(&prices[&sym]["p"]) };
        if !market && px <= 0. {
            continue;
        }
        let side = if qty > 0. { "sell" } else { "buy" };
        let id = format!("day-{session}-flat{minute}-{sym}");
        if let Err(e) = submit_order(a, &id, &sym, side, qty.abs().floor() as i64, px, true).await {
            event(a, &format!("Flatten {sym} failed: {e}"));
        }
    }
    Ok(())
}

// ---------- Shadow books ----------

fn book_key(name: &str) -> String {
    format!("book:{name}")
}

fn book_equity(book: &Value, prices: &Value) -> f64 {
    let mark: f64 = book["positions"].as_object().map(|m| m.iter().map(|(s, p)| {
        let px = num(&prices[s]["p"]);
        num(&p["qty"]) * if px > 0. { px } else { num(&p["px"]) }
    }).sum()).unwrap_or(0.);
    num(&book["cash"]) + mark
}

fn load_book(a: &App, name: &str) -> Value {
    let b = val(a, &book_key(name));
    if b.is_null() { json!({"name":name,"cash":a.cfg.capital,"positions":{},"turnover":0.,"trades":0,"peak":a.cfg.capital,"drawdown":0.,"equity":a.cfg.capital}) } else { b }
}

fn save_book(a: &App, name: &str, book: &mut Value, prices: &Value) -> Result<()> {
    let equity = book_equity(book, prices);
    let peak = num(&book["peak"]).max(equity);
    book["equity"] = json!(equity);
    book["peak"] = json!(peak);
    book["drawdown"] = json!((equity / peak - 1.).min(num(&book["drawdown"])));
    put(a, &book_key(name), book)
}

/// Simulated trade in a shadow book at `px` with SHADOW_COST per side; `qty` is signed (+buy, −sell).
fn book_trade(a: &App, book: &mut Value, sym: &str, qty: f64, px: f64, slot: u32) {
    book["cash"] = json!(num(&book["cash"]) - qty * px - qty.abs() * px * SHADOW_COST);
    book["turnover"] = json!(num(&book["turnover"]) + qty.abs() * px / a.cfg.capital);
    book["trades"] = json!(book["trades"].as_u64().unwrap_or(0) + 1);
    let held = num(&book["positions"][sym]["qty"]);
    let next = held + qty;
    if next.abs() < 1e-9 {
        book["positions"].as_object_mut().unwrap().remove(sym);
    } else {
        book["positions"][sym] = json!({"qty":next,"px":px,"entered":book["positions"][sym]["entered"].as_u64().unwrap_or(slot as u64)});
    }
}

#[allow(clippy::too_many_arguments)]
fn shadow_step(a: &App, name: &str, signals: &Value, threshold: f64, prices: &Value, session: &str, slot: u32) -> Result<()> {
    let mut book = load_book(a, name);
    // A new session starts flat (books are closed at 15:50; close any leftovers at the current mark).
    if book["session"] != json!(session) {
        let left: Vec<(String, f64)> = book["positions"].as_object().map(|m| m.iter().map(|(s, p)| (s.clone(), num(&p["qty"]))).collect()).unwrap_or_default();
        for (s, q) in left {
            let px = if num(&prices[&s]["p"]) > 0. { num(&prices[&s]["p"]) } else { num(&book["positions"][&s]["px"]) };
            book_trade(a, &mut book, &s, -q, px, slot);
        }
        book["session"] = json!(session);
    }
    let held: Vec<(String, f64, u32)> = book["positions"].as_object().map(|m| m.iter().map(|(s, p)| {
        (s.clone(), num(&p["qty"]).signum(), p["entered"].as_u64().unwrap_or(slot as u64) as u32)
    }).collect()).unwrap_or_default();
    let (_, enter, exit) = plan(signals, threshold, a.cfg.max_positions, a.cfg.allow_short, &held, slot);
    for sym in exit {
        let px = num(&prices[&sym]["p"]);
        if px > 0. {
            let q = num(&book["positions"][&sym]["qty"]);
            book_trade(a, &mut book, &sym, -q, px, slot);
        }
    }
    let equity = book_equity(&book, prices);
    for (sym, side) in enter {
        let px = num(&prices[&sym]["p"]);
        if px <= 0. {
            continue;
        }
        let n = (equity * a.cfg.max_allocation / (px * (1. + SHADOW_COST))).floor();
        if n >= 1. {
            book_trade(a, &mut book, &sym, side * n, px, slot);
        }
    }
    save_book(a, name, &mut book, prices)?;
    a.db.lock().unwrap().execute("INSERT INTO snapshots(time,strategy,body) VALUES(?1,?2,?3)",
        params![Utc::now().to_rfc3339(), name, json!({"strategy":name,"time":Utc::now(),"equity":book["equity"]}).to_string()])?;
    Ok(())
}

fn shadow_flatten(a: &App, name: &str, prices: &Value) -> Result<()> {
    let mut book = load_book(a, name);
    let left: Vec<(String, f64)> = book["positions"].as_object().map(|m| m.iter().map(|(s, p)| (s.clone(), num(&p["qty"]))).collect()).unwrap_or_default();
    for (s, q) in left {
        let px = if num(&prices[&s]["p"]) > 0. { num(&prices[&s]["p"]) } else { num(&book["positions"][&s]["px"]) };
        book_trade(a, &mut book, &s, -q, px, 0);
    }
    save_book(a, name, &mut book, prices)
}

/// Book names: "random" always, plus one per challenger script (file stem).
pub fn shadow_names(a: &App) -> Vec<String> {
    let mut names = vec!["random".to_string()];
    for c in &a.cfg.challengers {
        names.push(std::path::Path::new(c).file_stem().and_then(|s| s.to_str()).unwrap_or("challenger").to_string());
    }
    names
}

fn snapshot(a: &App, prices: &Value) -> Result<()> {
    let now = Utc::now();
    let account = val(a, "account");
    let equity = num(&account["equity"]);
    // Benchmark: the starting capital held in SPY since the experiment began.
    let spy = num(&prices["SPY"]["p"]);
    let mut base = val(a, "spy_base");
    if base.is_null() && spy > 0. {
        base = json!(spy);
        put(a, "spy_base", &base)?;
    }
    let bench = if num(&base) > 0. && spy > 0. { a.cfg.capital * spy / num(&base) } else { a.cfg.capital };
    put(a, "benchmark", &json!({"equity":bench,"cash":0.,"positions":{},"turnover":0.}))?;
    let db = a.db.lock().unwrap();
    db.execute("INSERT INTO snapshots(time,strategy,body) VALUES(?1,'ml',?2)",
        params![now.to_rfc3339(), json!({"strategy":"ml","time":now,"equity":equity,"cash":num(&account["cash"])}).to_string()])?;
    db.execute("INSERT INTO snapshots(time,strategy,body) VALUES(?1,'benchmark',?2)",
        params![now.to_rfc3339(), json!({"strategy":"benchmark","time":now,"equity":bench}).to_string()])?;
    Ok(())
}

/// One equity point per minute between decision slots, so the dashboard's line follows the day.
/// Marks the real book (account equity), the SPY benchmark and the shadow books at the latest prices.
async fn minute_snapshot(a: &App, minute: u32) -> Result<()> {
    if minute < 9 * 60 + 30 || val(a, "snap_minute") == json!(format!("{}-{minute}", Utc::now().format("%Y-%m-%d"))) {
        return Ok(());
    }
    let mut syms = vec!["SPY".to_string()];
    for name in shadow_names(a) {
        if let Some(m) = load_book(a, &name)["positions"].as_object() {
            syms.extend(m.keys().filter(|k| !syms.contains(k)).cloned().collect::<Vec<_>>());
        }
    }
    let prices = latest_prices(a, &syms).await?;
    snapshot(a, &prices)?;
    for name in shadow_names(a) {
        let mut book = load_book(a, &name);
        save_book(a, &name, &mut book, &prices)?;
        a.db.lock().unwrap().execute("INSERT INTO snapshots(time,strategy,body) VALUES(?1,?2,?3)",
            params![Utc::now().to_rfc3339(), name, json!({"strategy":name,"time":Utc::now(),"equity":book["equity"]}).to_string()])?;
    }
    put(a, "snap_minute", &json!(format!("{}-{minute}", Utc::now().format("%Y-%m-%d"))))
}

pub async fn tick(a: &App) -> Result<()> {
    let now = Utc::now();
    let cal = super::market_calendar(a, now)?;
    put(a, "calendar", &cal)?;
    let done = |a: &App| -> Result<()> {
        put(a, "updated", &json!(Utc::now()))?;
        put(a, "error", &Value::Null)?;
        Ok(())
    };
    let session = cal["session"].as_str().ok_or("Missing session")?.to_string();
    let et = now.with_timezone(&New_York);
    let minute = et.hour() * 60 + et.minute();
    // Early closes: flatten 10 minutes before the actual close as well.
    let close_minute = cal["close_at"]
        .as_str()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|c| { let c = c.with_timezone(&New_York); c.hour() * 60 + c.minute() })
        .unwrap_or(16 * 60);
    let flatten_time = cal["open"] == true && minute >= FLATTEN.min(close_minute.saturating_sub(10));
    if let Err(e) = reconcile(a).await {
        // Never carry positions overnight because bookkeeping is unhappy: flatten from live broker positions.
        if flatten_time && val(a, "flattened") != json!(session) && !outstanding(a)? {
            let live = a.get("/v2/positions").await?;
            flatten(a, &session, minute, close_minute, positions_of(&live)).await?;
        }
        return Err(e);
    }
    if cal["open"] != true {
        return done(a);
    }
    let clock = a.get("/v2/clock").await?;
    if clock["is_open"] != true {
        return Err("Calendar and broker clock disagree".into());
    }
    if flatten_time {
        if val(a, "shadow_flattened") != json!(session) {
            let mut syms: Vec<String> = vec![];
            for name in shadow_names(a) {
                if let Some(m) = load_book(a, &name)["positions"].as_object() {
                    syms.extend(m.keys().cloned());
                }
            }
            let prices = if syms.is_empty() { json!({}) } else { latest_prices(a, &syms).await? };
            for name in shadow_names(a) {
                shadow_flatten(a, &name, &prices)?;
            }
            put(a, "shadow_flattened", &json!(session))?;
        }
        if val(a, "flattened") != json!(session) && !outstanding(a)? {
            flatten(a, &session, minute, close_minute, held(a)).await?;
        }
        return done(a);
    }
    let Some(slot) = slot(minute) else {
        minute_snapshot(a, minute).await?;
        return done(a);
    };
    let key = format!("{session}-d{slot}");
    if val(a, "checked_slot") == json!(key) {
        minute_snapshot(a, minute).await?;
        return done(a);
    }
    if outstanding(a)? {
        return Err("Previous orders still pending; waiting before the next slot".into());
    }
    if let Some(scanner) = a.cfg.scanner.clone() {
        scan(a, &session, &scanner).await?;
    }
    let symbols = working_set(a);
    let prev = cal["previous_session"].as_str().ok_or("Missing previous session")?;
    let bars = bars_for(a, &symbols, "5Min", prev).await?;
    let prices = latest_prices(a, &symbols).await?;
    super::fresh(&prices, &["SPY".to_string()], Utc::now(), a.cfg.stale_seconds)?;
    put(a, "data", &json!({"source":"Alpaca","feed":"IEX — single exchange, not full market","prices":prices,"retrieved_at":now}))?;
    let request = json!({"protocol":1,"action":"infer","now":now.to_rfc3339(),"bars":bars});
    let script = a.cfg.model_script.clone().unwrap_or_else(|| "python/intraday.py".into());
    // The default intraday model runs natively (python/intraday.py stays the training/reference code);
    // other strategy scripts (breakout, inplay) still run through the Python protocol.
    let inference = if script.ends_with("intraday.py") {
        let model: Value = serde_json::from_str(&std::fs::read_to_string("models/day-active.json").map_err(|_| "Model file models/day-active.json missing")?)?;
        super::intraday::infer(&model, now, &bars)?
    } else {
        py_script(a, &script, request.clone())?
    };
    put(a, "signals", &inference)?;
    let signals = &inference["signals"];
    let threshold = inference["threshold"].as_f64().ok_or("Model threshold missing")?;
    let paused = val(a, "paused") == true || val(a, "stop_orders") == true;
    let account = val(a, "account");
    let equity = num(&account["equity"]);
    let mut cash = num(&account["cash"]);
    let holding = held(a);
    // Entry slot per held symbol, for the minimum hold. Unknown holdings count as entered this slot.
    let mut entries = val(a, "entries");
    if entries["session"] != json!(session) {
        entries = json!({"session":session,"slots":{}});
    }
    let with_entry: Vec<(String, f64, u32)> = holding
        .iter()
        .map(|(s, q)| (s.clone(), q.signum(), entries["slots"][s].as_u64().map(|x| x as u32).unwrap_or(slot)))
        .collect();
    let (keep, enter, exit) = plan(signals, threshold, a.cfg.max_positions, a.cfg.allow_short, &with_entry, slot);
    // Each order is independent: a failure is logged and the slot still completes, so it is never re-run.
    for (sym, qty) in holding.iter().filter(|(s, _)| exit.contains(s)) {
        let px = num(&prices[sym]["p"]);
        let (side, action) = if *qty > 0. { ("sell", "SELL") } else { ("buy", "COVER") };
        let id = format!("day-{session}-{slot}-{sym}-x");
        record(a, &id, sym, &session, slot, &signals[sym], action, "Score fell below the hold level after the minimum hold")?;
        if !paused && px > 0. {
            match submit(a, &id, sym, side, qty.abs().floor() as i64, px).await {
                // Keep the entry slot until the position is gone: a partial fill must not restart the minimum hold.
                Ok(()) => { cash += qty * px; }
                Err(e) => event(a, &format!("{action} {sym} failed: {e}")),
            }
        }
    }
    for sym in &keep {
        record(a, &format!("day-{session}-{slot}-{sym}-h"), sym, &session, slot, &signals[sym], "HOLD", "Still a pick, above the hold level, or inside the minimum hold")?;
        if entries["slots"][sym].is_null() {
            entries["slots"][sym] = json!(slot);
        }
    }
    for (sym, dir) in &enter {
        let px = num(&prices[sym]["p"]);
        let short = *dir < 0.;
        let (side, action, tag) = if short { ("sell", "SHORT", "t") } else { ("buy", "BUY", "b") };
        let id = format!("day-{session}-{slot}-{sym}-{tag}");
        if short && !shortable(a, &session, sym).await {
            record(a, &id, sym, &session, slot, &signals[sym], "SKIP", "Short pick not shortable/easy to borrow today")?;
            continue;
        }
        // Shorts are sized on equity only (they raise cash); longs are also capped by cash on hand.
        let qty = safe_qty(equity, if short { f64::MAX } else { cash }, 0., px, a.cfg.max_allocation, true);
        record(a, &id, sym, &session, slot, &signals[sym], action, if short { "Top short pick below −threshold" } else { "Top pick above threshold" })?;
        if !paused && qty > 0 {
            match submit(a, &id, sym, side, qty, px).await {
                Ok(()) => { if !short { cash -= qty as f64 * px * 1.001; } entries["slots"][sym] = json!(slot); }
                Err(e) => event(a, &format!("{action} {sym} failed: {e}")),
            }
        }
    }
    // Forget entry slots only for symbols no longer held at all.
    if let Some(m) = entries["slots"].as_object_mut() {
        m.retain(|s, _| holding.iter().any(|(h, _)| h == s) || enter.iter().any(|(e, _)| e == s));
    }
    put(a, "entries", &entries)?;
    snapshot(a, &prices)?;
    // Shadow books: same policy and prices, simulated fills. Failures never affect the real book.
    let shuffled_signals = shuffled(signals, &key);
    if let Err(e) = shadow_step(a, "random", &shuffled_signals, threshold, &prices, &session, slot) {
        event(a, &format!("Random book failed: {e}"));
    }
    for (script, name) in a.cfg.challengers.iter().zip(shadow_names(a).into_iter().skip(1)) {
        let result = py_script(a, script, request.clone()).and_then(|out| {
            let thr = out["threshold"].as_f64().ok_or("Challenger threshold missing")?;
            put(a, &format!("signals:{name}"), &out)?;
            shadow_step(a, &name, &out["signals"], thr, &prices, &session, slot)
        });
        if let Err(e) = result {
            event(a, &format!("Challenger {name} failed: {e}"));
        }
    }
    put(a, "checked_slot", &json!(key))?;
    done(a)
}

#[allow(clippy::too_many_arguments)]
fn record(a: &App, id: &str, sym: &str, session: &str, slot: u32, signal: &Value, action: &str, reason: &str) -> Result<()> {
    let minute = FIRST_SLOT + slot * SLOT_MINUTES;
    a.db.lock().unwrap().execute(
        "INSERT OR IGNORE INTO decisions VALUES(?1,?2,'ml',?3,?4)",
        params![id, Utc::now().to_rfc3339(), sym, json!({"reason":reason,"action":action,"cutoff":session,
            "slot":format!("{:02}:{:02}", minute / 60, minute % 60),"output":signal}).to_string()],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn slots_cover_the_session() {
        assert_eq!(slot(9 * 60 + 44), None);
        assert_eq!(slot(9 * 60 + 45), Some(0));
        assert_eq!(slot(10 * 60), Some(1));
        assert_eq!(slot(15 * 60 + 30), Some(23));
        assert_eq!(slot(15 * 60 + 31), None);
    }
    #[test]
    fn plan_applies_hysteresis_and_min_hold() {
        let s = json!({"A":{"score":0.003},"B":{"score":0.0001},"C":{"score":0.00002},"D":{"score":0.002},"E":{"score":0.0025}});
        let thr = 0.00014;
        // B is below the threshold but above half of it: keep. C is below half and held 5 slots: exit.
        let held = vec![("B".to_string(), 1., 1), ("C".to_string(), 1., 1)];
        let (keep, enter, exit) = plan(&s, thr, 3, false, &held, 6);
        assert_eq!(keep, vec!["B"]);
        assert_eq!(exit, vec!["C"]);
        assert_eq!(enter, vec![("A".to_string(), 1.), ("E".to_string(), 1.)]);
        // Inside the minimum hold C is kept, so only one entry fits.
        let (keep, enter, exit) = plan(&s, thr, 3, false, &held, 2);
        assert_eq!(keep, vec!["B", "C"]);
        assert!(exit.is_empty());
        assert_eq!(enter, vec![("A".to_string(), 1.)]);
    }
    #[test]
    fn shorts_rank_by_strength_and_hold_on_their_side() {
        let s = json!({"A":{"score":0.003},"B":{"score":-0.004},"C":{"score":-0.00005},"D":{"score":0.0001}});
        let thr = 0.001;
        assert_eq!(targets(&s, thr, 2, true), vec![("B".to_string(), -1.), ("A".to_string(), 1.)]);
        assert_eq!(targets(&s, thr, 2, false), vec![("A".to_string(), 1.)]);
        // A held short: positive score means exit after the minimum hold; held short C (score −0.00005) is
        // not below −thr/2 so it exits too; nothing held on the wrong side is re-entered in the same slot.
        let held = vec![("A".to_string(), -1., 0), ("C".to_string(), -1., 0)];
        let (keep, enter, exit) = plan(&s, thr, 3, true, &held, 5);
        assert!(keep.is_empty());
        assert_eq!(exit, vec!["A", "C"]);
        assert_eq!(enter, vec![("B".to_string(), -1.)]);
    }
    #[test]
    fn targets_rank_and_cap() {
        let s = json!({"A":{"score":0.003},"B":{"score":0.001},"C":{"score":0.005},"D":{"score":0.0004},"E":{"score":null}});
        let names = |v: Vec<(String, f64)>| v.into_iter().map(|(s, _)| s).collect::<Vec<_>>();
        assert_eq!(names(targets(&s, 0.0009, 2, false)), vec!["C", "A"]);
        assert_eq!(names(targets(&s, 0.0009, 5, false)), vec!["C", "A", "B"]);
        assert!(targets(&s, 0.01, 5, false).is_empty());
    }
    #[test]
    fn shuffle_is_a_reproducible_permutation() {
        let s = json!({"A":{"score":1.0},"B":{"score":2.0},"C":{"score":3.0},"D":{"score":4.0}});
        let x = shuffled(&s, "2026-10-12-d3");
        let y = shuffled(&s, "2026-10-12-d3");
        assert_eq!(x, y);
        let mut got: Vec<f64> = x.as_object().unwrap().values().map(|v| v["score"].as_f64().unwrap()).collect();
        got.sort_by(|a, b| a.partial_cmp(b).unwrap());
        assert_eq!(got, vec![1., 2., 3., 4.]);
    }
    #[test]
    fn shadow_trade_accounting_long_and_short() {
        // Long: buy 10 @100, sell 10 @110 → +100 minus 2 × cost.
        let mut book = json!({"cash":10000.,"positions":{},"turnover":0.,"trades":0});
        let cost = |px: f64, q: f64| q * px * SHADOW_COST;
        let a_cap = 10000.;
        let trade = |book: &mut Value, sym: &str, qty: f64, px: f64| {
            book["cash"] = json!(num(&book["cash"]) - qty * px - qty.abs() * px * SHADOW_COST);
            let next = num(&book["positions"][sym]["qty"]) + qty;
            if next.abs() < 1e-9 { book["positions"].as_object_mut().unwrap().remove(sym); } else { book["positions"][sym] = json!({"qty":next,"px":px}); }
        };
        trade(&mut book, "X", 10., 100.);
        trade(&mut book, "X", -10., 110.);
        assert!((num(&book["cash"]) - (a_cap + 100. - cost(100., 10.) - cost(110., 10.))).abs() < 1e-9);
        // Short: sell 10 @100, cover @90 → +100 minus costs.
        trade(&mut book, "Y", -10., 100.);
        assert!((book_equity(&book, &json!({"Y":{"p":100.}})) - (num(&book["cash"]) - 1000.)).abs() < 1e-9);
        let before = num(&book["cash"]);
        trade(&mut book, "Y", 10., 90.);
        assert!(book["positions"].as_object().unwrap().is_empty());
        assert!((num(&book["cash"]) - (before - 900. - cost(90., 10.))).abs() < 1e-9);
    }
}
