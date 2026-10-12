// Intraday mode: 15-minute decision slots, long only, flat by 15:50 ET.
// Reuses the paper-mode safety rails: clean dedicated account, persisted intents, execution-ledger reconciliation.
use super::{event, num, put, py, py_script, reconcile, safe_qty, submit, submit_order, terminal, val, App, Result, DATA};
use chrono::{Timelike, Utc};
use chrono_tz::America::New_York;
use rusqlite::params;
use serde_json::{json, Value};

pub const FIRST_SLOT: u32 = 9 * 60 + 45;
pub const LAST_SLOT: u32 = 15 * 60 + 30;
pub const FLATTEN: u32 = 15 * 60 + 50;
pub const SLOT_MINUTES: u32 = 15;

/// Slot index for an ET minute-of-day, or None outside 09:45–15:30.
pub fn slot(minute: u32) -> Option<u32> {
    (FIRST_SLOT..=LAST_SLOT).contains(&minute).then(|| (minute - FIRST_SLOT) / SLOT_MINUTES)
}

/// Symbols to hold: highest scores above the model threshold, at most `max` of them.
pub fn targets(signals: &Value, threshold: f64, max: usize) -> Vec<String> {
    let mut ranked: Vec<(String, f64)> = signals
        .as_object()
        .map(|m| {
            m.iter()
                .filter_map(|(s, v)| v["score"].as_f64().filter(|x| x.is_finite() && *x > threshold).map(|x| (s.clone(), x)))
                .collect()
        })
        .unwrap_or_default();
    ranked.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap().then(a.0.cmp(&b.0)));
    ranked.into_iter().take(max).map(|(s, _)| s).collect()
}

pub const MIN_HOLD_SLOTS: u32 = 3;

/// Slot plan with hysteresis (chosen in python/research_intraday.py, policy "d_half"):
/// enter the top picks above `threshold`; keep a holding while it is a top pick, its score stays above
/// half the threshold, or it was entered fewer than MIN_HOLD_SLOTS slots ago. Returns (keep, enter, exit).
pub fn plan(signals: &Value, threshold: f64, max: usize, held: &[(String, u32)], slot: u32) -> (Vec<String>, Vec<String>, Vec<String>) {
    let top = targets(signals, threshold, max);
    let (mut keep, mut exit) = (vec![], vec![]);
    for (sym, entered) in held {
        let score = signals[sym]["score"].as_f64().unwrap_or(f64::NEG_INFINITY);
        if top.contains(sym) || score > threshold / 2. || slot.saturating_sub(*entered) < MIN_HOLD_SLOTS {
            keep.push(sym.clone());
        } else {
            exit.push(sym.clone());
        }
    }
    let room = max.saturating_sub(keep.len());
    let enter = top.into_iter().filter(|s| !keep.contains(s)).take(room).collect();
    (keep, enter, exit)
}

fn outstanding(a: &App) -> Result<bool> {
    let db = a.db.lock().unwrap();
    let mut st = db.prepare("SELECT status FROM intents")?;
    let states = st.query_map([], |r| r.get::<_, String>(0))?;
    let answer = states.filter_map(|r| r.ok()).any(|s| !terminal(&s));
    Ok(answer)
}

fn held(a: &App) -> Vec<(String, f64)> {
    val(a, "positions")
        .as_array()
        .map(|ps| ps.iter().map(|p| (p["symbol"].as_str().unwrap_or("").to_string(), num(&p["qty"]))).filter(|(_, q)| *q > 0.).collect())
        .unwrap_or_default()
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

/// Sell everything from 15:50 ET (or 10 minutes before an early close). Each tick retries with a fresh intent id;
/// IOC limits first, market orders in the last 5 minutes so nothing is carried overnight.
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
        let id = format!("day-{session}-flat{minute}-{sym}");
        if let Err(e) = submit_order(a, &id, &sym, "sell", qty.floor() as i64, px, true).await {
            event(a, &format!("Flatten {sym} failed: {e}"));
        }
    }
    Ok(())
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

pub async fn tick(a: &App) -> Result<()> {
    let now = Utc::now();
    let cal = py(a, json!({"protocol":1,"action":"calendar","now":now.to_rfc3339()}))?;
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
            let positions = live.as_array().map(|ps| ps.iter().filter(|p| p["side"] == "long")
                .map(|p| (p["symbol"].as_str().unwrap_or("").to_string(), num(&p["qty"]))).collect()).unwrap_or_default();
            flatten(a, &session, minute, close_minute, positions).await?;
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
        if val(a, "flattened") != json!(session) && !outstanding(a)? {
            flatten(a, &session, minute, close_minute, held(a)).await?;
        }
        return done(a);
    }
    let Some(slot) = slot(minute) else { return done(a) };
    let key = format!("{session}-d{slot}");
    if val(a, "checked_slot") == json!(key) {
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
    let script = a.cfg.model_script.clone().unwrap_or_else(|| "python/intraday.py".into());
    let inference = py_script(a, &script, json!({"protocol":1,"action":"infer","now":now.to_rfc3339(),"bars":bars}))?;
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
    let with_entry: Vec<(String, u32)> = holding
        .iter()
        .map(|(s, _)| (s.clone(), entries["slots"][s].as_u64().map(|x| x as u32).unwrap_or(slot)))
        .collect();
    let (keep, enter, exit) = plan(signals, threshold, a.cfg.max_positions, &with_entry, slot);
    // Each order is independent: a failure is logged and the slot still completes, so it is never re-run.
    for (sym, qty) in holding.iter().filter(|(s, _)| exit.contains(s)) {
        let px = num(&prices[sym]["p"]);
        let id = format!("day-{session}-{slot}-{sym}-s");
        record(a, &id, sym, &session, slot, &signals[sym], "SELL", "Score fell below the hold level after the minimum hold")?;
        if !paused && px > 0. {
            match submit(a, &id, sym, "sell", qty.floor() as i64, px).await {
                Ok(()) => { cash += qty * px; entries["slots"].as_object_mut().unwrap().remove(sym); }
                Err(e) => event(a, &format!("Sell {sym} failed: {e}")),
            }
        }
    }
    for sym in &keep {
        record(a, &format!("day-{session}-{slot}-{sym}-h"), sym, &session, slot, &signals[sym], "HOLD", "Still a pick, above the hold level, or inside the minimum hold")?;
        if entries["slots"][sym].is_null() {
            entries["slots"][sym] = json!(slot);
        }
    }
    for sym in &enter {
        let px = num(&prices[sym]["p"]);
        let qty = safe_qty(equity, cash, 0., px, a.cfg.max_allocation, true);
        let id = format!("day-{session}-{slot}-{sym}-b");
        record(a, &id, sym, &session, slot, &signals[sym], "BUY", "Top pick above threshold")?;
        if !paused && qty > 0 {
            match submit(a, &id, sym, "buy", qty, px).await {
                Ok(()) => { cash -= qty as f64 * px * 1.001; entries["slots"][sym] = json!(slot); }
                Err(e) => event(a, &format!("Buy {sym} failed: {e}")),
            }
        }
    }
    put(a, "entries", &entries)?;
    snapshot(a, &prices)?;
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
        let held = vec![("B".to_string(), 1), ("C".to_string(), 1)];
        let (keep, enter, exit) = plan(&s, thr, 3, &held, 6);
        assert_eq!(keep, vec!["B"]);
        assert_eq!(exit, vec!["C"]);
        assert_eq!(enter, vec!["A", "E"]);
        // Inside the minimum hold C is kept, so only one entry fits.
        let (keep, enter, exit) = plan(&s, thr, 3, &held, 2);
        assert_eq!(keep, vec!["B", "C"]);
        assert!(exit.is_empty());
        assert_eq!(enter, vec!["A"]);
    }
    #[test]
    fn targets_rank_and_cap() {
        let s = json!({"A":{"score":0.003},"B":{"score":0.001},"C":{"score":0.005},"D":{"score":0.0004},"E":{"score":null}});
        assert_eq!(targets(&s, 0.0009, 2), vec!["C", "A"]);
        assert_eq!(targets(&s, 0.0009, 5), vec!["C", "A", "B"]);
        assert!(targets(&s, 0.01, 5).is_empty());
    }
}
