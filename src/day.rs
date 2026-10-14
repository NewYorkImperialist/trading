// Intraday mode: 15-minute decision slots, long (and optionally short), flat by 15:50 ET.
// Reuses the paper-mode safety rails: clean dedicated account, persisted intents, execution-ledger reconciliation.
// Shadow books (random, challengers, Patient and the extra strategy books in books.rs) are simulated next to the real
// book with the same slots, prices, costs and 15:50 flatten. They never place orders. The exception to the flatten is
// books::CARRY (Swing and its random twin): they hold for days, so they are marked to market instead.
use super::books::{self, BORROW_PER_SLOT};
use super::{event, num, put, py_script, reconcile, safe_qty, submit_limit, terminal, val, App, Result, DATA};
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
/// IOC attempts per order: each unfilled remainder is re-priced from the live quote and sent again.
pub const ATTEMPTS: u32 = 3;
/// Longest wait for one order to reach a final state before leaving it to reconcile.
pub const SETTLE_SECS: u64 = 10;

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
    plan_with(signals, threshold, threshold / 2., MIN_HOLD_SLOTS, max, allow_short, held, slot)
}

/// `plan` with its own hold level (side-adjusted score to stay above) and minimum hold in slots.
#[allow(clippy::too_many_arguments)]
pub fn plan_with(signals: &Value, threshold: f64, hold: f64, min_hold: u32, max: usize, allow_short: bool, held: &[(String, f64, u32)], slot: u32)
    -> (Vec<String>, Vec<(String, f64)>, Vec<String>) {
    let top = targets(signals, threshold, max, allow_short);
    let (mut keep, mut exit) = (vec![], vec![]);
    for (sym, side, entered) in held {
        let score = signals[sym]["score"].as_f64().unwrap_or(f64::NAN);
        let same_side_pick = top.iter().any(|(s, d)| s == sym && d == side);
        if same_side_pick || side * score > hold || slot.saturating_sub(*entered) < min_hold {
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

/// Latest trade per symbol: from the websocket when it is live, REST for anything it has not seen (or all of it
/// when the stream is down or stale).
async fn latest_prices(a: &App, symbols: &[String]) -> Result<Value> {
    let mut prices = a.feed.trades(symbols, Utc::now());
    let missing: Vec<String> = symbols.iter().filter(|s| prices[s.as_str()].is_null()).cloned().collect();
    for chunk in missing.chunks(100) {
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

/// Marketable limit for attempt 0, 1, 2: through the live quote by 5/10/20bp, or, without a usable quote, around
/// the last trade by 10/20/30bp (attempt 0 matches the previous fixed ±0.1% bound). Rounded to cents outward.
pub fn limit_price(side: &str, last: f64, quote: Option<(f64, f64)>, attempt: u32) -> f64 {
    let i = attempt.min(2) as usize;
    let buy = side == "buy";
    // Ignore a quote that disagrees with the last trade by over 2% (a stale or broken book).
    let quote = quote.filter(|(b, a)| last <= 0. || ((b + a) / 2. / last - 1.).abs() < 0.02);
    let raw = match quote {
        Some((bid, ask)) => { let step = [0.0005, 0.001, 0.002][i]; if buy { ask * (1. + step) } else { bid * (1. - step) } }
        None => { let step = [0.001, 0.002, 0.003][i]; if buy { last * (1. + step) } else { last * (1. - step) } }
    };
    if !(raw > 0.) { return 0.; }
    if buy { (raw * 100.).ceil() / 100. } else { (raw * 100.).floor() / 100. }
}

/// After an IOC attempt settles: the quantity still to send, or None to stop (filled, rejected, still working,
/// a market order, or out of attempts).
pub fn remainder(qty: i64, filled: i64, status: &str, attempt: u32, market: bool) -> Option<i64> {
    let left = qty - filled;
    (left > 0 && matches!(status, "canceled" | "expired") && !market && attempt + 1 < ATTEMPTS).then_some(left)
}

/// A kept long far below its intended size (an entry that only partly filled) is topped up while it is still a
/// top pick; otherwise it follows the normal hold and exit rules like any other position.
pub fn top_up(held_qty: f64, px: f64, target_value: f64, still_pick: bool) -> bool {
    still_pick && held_qty > 0. && px > 0. && held_qty * px < 0.5 * target_value
}

/// Protective stop: the position has moved against its side by at least `pct` from the entry price.
pub fn stop_hit(side: f64, entry: f64, px: f64, pct: f64) -> bool {
    entry > 0. && px > 0. && side * (px / entry - 1.) <= -pct
}

/// Wait briefly for an order to reach a final state at the broker and record it. None if it is still working
/// (or cannot be read); reconcile then resolves it and the next slot waits for it.
async fn settle(a: &App, id: &str) -> Option<Value> {
    // Bounded: a slow broker must not hold the tick for minutes (each GET alone may retry for up to a minute),
    // or the flatten could run past its market-order window.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(SETTLE_SECS);
    for ms in [250u64, 500, 1000, 1500, 2000] {
        tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            break;
        }
        let path = format!("/v2/orders:by_client_order_id?client_order_id={id}");
        let Ok(Ok(o)) = tokio::time::timeout(left, a.get(&path)).await else { continue };
        let status = o["status"].as_str().unwrap_or("unknown").to_string();
        if terminal(&status) {
            let _ = a.db.lock().unwrap().execute("UPDATE intents SET status=?2,body=?3 WHERE id=?1", params![id, status, o.to_string()]);
            return Some(o);
        }
    }
    None
}

/// Execution id for a broker client order id: re-price attempts are sent as "{id}-r1", "{id}-r2".
pub fn execution_id(client_order_id: &str) -> &str {
    match client_order_id.rsplit_once("-r") {
        Some((base, n)) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => base,
        _ => client_order_id,
    }
}

/// Cost record for one live order attempt: the price the bot priced it from, the quote at submit and the limit
/// sent (null for a market order).
pub fn attempt_record(id: &str, attempt: u32, px: f64, quote: Option<(f64, f64)>, limit: f64, at: chrono::DateTime<Utc>) -> Value {
    let pos = |x: f64| if x > 0. && x.is_finite() { json!(x) } else { Value::Null };
    let (bid, ask, mid, spread_bp) = match quote {
        Some((b, a)) if b > 0. && a >= b => { let m = (b + a) / 2.; (json!(b), json!(a), json!(m), json!((a - b) / m * 1e4)) }
        _ => (Value::Null, Value::Null, Value::Null, Value::Null),
    };
    json!({"id":id,"attempt":attempt,"px":pos(px),"bid":bid,"ask":ask,"mid":mid,"spread_bp":spread_bp,"limit":pos(limit),"submitted":at})
}

/// Extra fields for a live fill of order `client_order_id`, from its execution record. Expected price and quote
/// are those of the first attempt (the decision), so the cost of re-pricing counts against the trade; the limit is
/// the attempt that filled. Qty requested vs filled is over all attempts; latency_ms runs from that attempt's
/// submit to the broker's fill time. Null without a record (fills from before this was recorded).
pub fn fill_costs(exec: &Value, client_order_id: &str, fill_time: &str) -> Value {
    let Some(orders) = exec["orders"].as_array().filter(|o| !o.is_empty()) else { return Value::Null };
    let first = &orders[0];
    let order = orders.iter().find(|o| o["id"] == client_order_id).unwrap_or(&Value::Null);
    let at = |s: Option<&str>| s.and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok());
    let latency = match (at(order["submitted"].as_str()), at(Some(fill_time))) {
        (Some(s), Some(f)) => json!((f - s).num_milliseconds()),
        _ => Value::Null,
    };
    json!({"expected":first["px"],"bid":first["bid"],"ask":first["ask"],"mid":first["mid"],"spread_bp":first["spread_bp"],
        "limit":order["limit"],"attempt":order["attempt"],"attempts":exec["attempts"],"requested":exec["requested"],
        "filled":exec["filled"],"market":exec["market"],"latency_ms":latency})
}

/// Send `qty` as IOC limits priced from the live quote, re-pricing any unfilled remainder up to ATTEMPTS times.
/// Each attempt is a new intent placed only once the previous one is confirmed final, so nothing is ever
/// double-sent; POSTs themselves are never retried. `market` sends one market order (closing minutes).
/// Every attempt is also written to the executions table (price, quote, limit, fills) to measure what live trading
/// costs; reconcile copies it onto each fill. Returns the quantity filled; an error only when the first order
/// could not be placed.
#[allow(clippy::too_many_arguments)]
async fn execute(a: &App, id: &str, sym: &str, side: &str, qty: i64, last: f64, risk_reducing: bool, market: bool) -> Result<i64> {
    let (mut filled, mut left) = (0i64, qty);
    let mut rec = json!({"id":id,"symbol":sym,"side":side,"requested":qty,"filled":0,"attempts":0,"market":market,"orders":[],"started":Utc::now()});
    for attempt in 0..ATTEMPTS {
        let oid = if attempt == 0 { id.to_string() } else { format!("{id}-r{attempt}") };
        let now = Utc::now();
        // Re-price from the newest print when the stream has one, else the price the caller fetched.
        let streamed = num(&a.feed.trades(&[sym.to_string()], now)[sym]["p"]);
        let px = if streamed > 0. { streamed } else { last };
        let quote = a.feed.quote(sym, now);
        let bound = if market { 0. } else { limit_price(side, px, quote, attempt) };
        if !market && bound <= 0. { break; }
        rec["orders"].as_array_mut().unwrap().push(attempt_record(&oid, attempt, px, quote, bound, now));
        rec["attempts"] = json!(attempt + 1);
        save_execution(a, id, &rec);
        if let Err(e) = submit_limit(a, &oid, sym, side, left, bound, risk_reducing).await {
            // Never sent: not a trading cost, so the cost report leaves it out.
            if attempt == 0 { rec["unsent"] = json!(true); save_execution(a, id, &rec); return Err(e); }
            event(a, &format!("{side} {sym} remainder {left} not sent: {e}"));
            break;
        }
        let Some(o) = settle(a, &oid).await else { break };
        let got = num(&o["filled_qty"]).floor() as i64;
        filled += got;
        let sent = rec["orders"].as_array_mut().unwrap().last_mut().unwrap();
        sent["status"] = o["status"].clone();
        sent["filled"] = json!(got);
        rec["filled"] = json!(filled);
        save_execution(a, id, &rec);
        match remainder(qty, filled, o["status"].as_str().unwrap_or(""), attempt, market) {
            Some(n) => left = n,
            None => break,
        }
    }
    Ok(filled)
}

/// Best effort: a failed write only loses cost data and never blocks trading.
fn save_execution(a: &App, id: &str, rec: &Value) {
    let _ = a.db.lock().unwrap().execute(
        "INSERT INTO executions VALUES(?1,?2) ON CONFLICT(id) DO UPDATE SET body=excluded.body", params![id, rec.to_string()]);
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
        if let Err(e) = execute(a, &id, &sym, side, qty.abs().floor() as i64, px, true, market).await {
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
        let p = &book["positions"][sym];
        let (entered, entry) = (p["entered"].as_u64().unwrap_or(slot as u64), p["entry"].as_f64().unwrap_or(px));
        // Entry session (the book's current session when first bought): multi-day books count their hold from it.
        let since = p["since"].as_str().or(book["session"].as_str()).map(String::from);
        book["positions"][sym] = json!({"qty":next,"px":px,"entered":entered,"entry":entry});
        if let Some(s) = since {
            book["positions"][sym]["since"] = json!(s);
        }
    }
}

/// A new session starts flat (books are closed at 15:50; close any leftovers at the current mark). Books that carry
/// overnight (books::CARRY) keep their positions: only the session changes.
fn begin(a: &App, book: &mut Value, session: &str, prices: &Value, slot: u32) {
    if book["session"] == json!(session) {
        return;
    }
    let carry = book["name"].as_str().is_some_and(books::carries);
    let left: Vec<(String, f64)> = if carry { vec![] } else {
        book["positions"].as_object().map(|m| m.iter().map(|(s, p)| (s.clone(), num(&p["qty"]))).collect()).unwrap_or_default()
    };
    for (s, q) in left {
        let px = if num(&prices[&s]["p"]) > 0. { num(&prices[&s]["p"]) } else { num(&book["positions"][&s]["px"]) };
        book_trade(a, book, &s, -q, px, slot);
    }
    book["session"] = json!(session);
    book["pairs"] = json!({});
    book["used"] = json!([]);
}

fn point(a: &App, name: &str, book: &Value) -> Result<()> {
    a.db.lock().unwrap().execute("INSERT INTO snapshots(time,strategy,body) VALUES(?1,?2,?3)",
        params![Utc::now().to_rfc3339(), name, json!({"strategy":name,"time":Utc::now(),"equity":book["equity"]}).to_string()])?;
    Ok(())
}

/// Simulated borrow cost on a book's short notional for one slot.
fn borrow(book: &mut Value, prices: &Value) {
    let short: f64 = book["positions"].as_object().map(|m| m.iter().map(|(s, p)| {
        let px = if num(&prices[s]["p"]) > 0. { num(&prices[s]["p"]) } else { num(&p["px"]) };
        (-num(&p["qty"])).max(0.) * px
    }).sum()).unwrap_or(0.);
    book["cash"] = json!(num(&book["cash"]) - short * BORROW_PER_SLOT);
}

/// Rebalance a book to signed target weights of equity: positions no longer targeted (or on the other side) are
/// closed, new targets are entered at their weight, targets already held on the same side are left as they are.
fn target_step(a: &App, name: &str, targets: &[(String, f64)], prices: &Value, session: &str, slot: u32) -> Result<()> {
    let mut book = load_book(a, name);
    begin(a, &mut book, session, prices, slot);
    let held: Vec<(String, f64)> = book["positions"].as_object().map(|m| m.iter().map(|(s, p)| (s.clone(), num(&p["qty"]))).collect()).unwrap_or_default();
    for (sym, q) in &held {
        let keep = targets.iter().any(|(t, w)| t == sym && w.signum() == q.signum());
        let px = num(&prices[sym]["p"]);
        if !keep && px > 0. {
            book_trade(a, &mut book, sym, -q, px, slot);
        }
    }
    let equity = book_equity(&book, prices);
    for (sym, w) in targets {
        let px = num(&prices[sym]["p"]);
        if px <= 0. || !book["positions"][sym].is_null() {
            continue;
        }
        let n = (equity * w.abs() / (px * (1. + SHADOW_COST))).floor();
        if n >= 1. {
            book_trade(a, &mut book, sym, w.signum() * n, px, slot);
        }
    }
    borrow(&mut book, prices);
    save_book(a, name, &mut book, prices)?;
    point(a, name, &book)
}

/// Hedge ratio and sigma per pair from the trailing 20 sessions, computed once per session.
async fn pair_stats(a: &App, session: &str, now: chrono::DateTime<Utc>) -> Result<Value> {
    let cached = val(a, "pair_stats");
    if cached["session"] == json!(session) {
        return Ok(cached);
    }
    let mut syms: Vec<String> = vec![];
    for (x, y) in books::PAIRS {
        for s in [x, y] {
            if !syms.iter().any(|t| t == s) {
                syms.push(s.to_string());
            }
        }
    }
    let since = (now - chrono::Duration::days(35)).format("%Y-%m-%d").to_string();
    let bars = bars_for(a, &syms, "5Min", &since).await?;
    let mut stats = json!({});
    for (x, y) in books::PAIRS {
        if let Some((beta, sigma)) = books::pair_stats(&bars[x], &bars[y], now, session, books::PAIR_SESSIONS) {
            stats[books::pair_key(x, y)] = json!({"beta":beta,"sigma":sigma});
        }
    }
    let out = json!({"session":session,"pairs":stats,"at":now});
    put(a, "pair_stats", &out)?;
    Ok(out)
}

/// The pairs book: both legs entered and exited together, dollar-neutral at PAIR_LEG of equity per leg.
#[allow(clippy::too_many_arguments)]
async fn pairs_step(a: &App, bars: &Value, prices: &Value, session: &str, slot: u32, minute: u32, close_minute: u32) -> Result<()> {
    let now = Utc::now();
    let stats = pair_stats(a, session, now).await?;
    let mut zs = vec![];
    for (x, y) in books::PAIRS {
        let k = books::pair_key(x, y);
        let st = &stats["pairs"][&k];
        let (beta, sigma) = (num(&st["beta"]), num(&st["sigma"]));
        if sigma > 0. {
            if let Some(z) = books::pair_z(&bars[x], &bars[y], now, beta, sigma) {
                zs.push((k, z));
            }
        }
    }
    let mut book = load_book(a, "pairs");
    begin(a, &mut book, session, prices, slot);
    let open: Vec<(String, i32)> = book["pairs"].as_object().map(|m| m.iter().map(|(k, v)| (k.clone(), v["dir"].as_i64().unwrap_or(0) as i32)).collect()).unwrap_or_default();
    let used: Vec<String> = book["used"].as_array().map(|v| v.iter().filter_map(|s| s.as_str().map(String::from)).collect()).unwrap_or_default();
    let (exits, enters) = books::pair_decide(&open, &zs, &used, minute, close_minute);
    for k in exits {
        let legs: Vec<String> = k.split('/').map(String::from).collect();
        if legs.iter().any(|s| num(&prices[s]["p"]) <= 0.) {
            continue;
        }
        for s in &legs {
            let q = num(&book["positions"][s]["qty"]);
            if q != 0. {
                book_trade(a, &mut book, s, -q, num(&prices[s]["p"]), slot);
            }
        }
        if let Some(m) = book["pairs"].as_object_mut() {
            m.remove(&k);
        }
    }
    let equity = book_equity(&book, prices);
    for (k, dir) in enters {
        let legs: Vec<&str> = k.split('/').collect();
        let (pa, pb) = (num(&prices[legs[0]]["p"]), num(&prices[legs[1]]["p"]));
        let (qa, qb) = books::pair_legs(equity, pa, pb, dir, books::PAIR_LEG);
        if qa == 0. || qb == 0. {
            continue;
        }
        book_trade(a, &mut book, legs[0], qa, pa, slot);
        book_trade(a, &mut book, legs[1], qb, pb, slot);
        let z = zs.iter().find(|(p, _)| *p == k).map(|(_, z)| *z);
        book["pairs"][&k] = json!({"dir":dir,"z":z,"entered":slot});
        match book["used"].as_array_mut() {
            Some(v) => v.push(json!(k)),
            None => book["used"] = json!([k]),
        }
    }
    book["z"] = json!(zs.iter().map(|(k, z)| (k.clone(), json!(z))).collect::<serde_json::Map<String, Value>>());
    borrow(&mut book, prices);
    save_book(a, "pairs", &mut book, prices)?;
    point(a, "pairs", &book)
}

/// Today's most-active universe for the scan book (Alpaca screener top 100, first 40 plain tickers over $5), fetched once a
/// session from 09:35 ET; a failed fetch is retried at most every 15 minutes.
async fn scan_universe(a: &App, session: &str, minute: u32) -> Result<Vec<String>> {
    let cur = val(a, "scan_today");
    let list = |v: &Value| v["symbols"].as_array().map(|x| x.iter().filter_map(|s| s.as_str().map(String::from)).collect()).unwrap_or_default();
    if cur["session"] == json!(session) && (cur["error"].is_null() || minute < num(&cur["minute"]) as u32 + 15) {
        return Ok(list(&cur));
    }
    if minute < 9 * 60 + 35 {
        return Ok(vec![]);
    }
    let fetched = async {
        let sc = a.api(reqwest::Method::GET, format!("{DATA}/v1beta1/screener/stocks/most-actives?by=volume&top=100"), None).await?;
        let syms: Vec<String> = sc["most_actives"].as_array().map(|r| r.iter().filter_map(|x| x["symbol"].as_str().map(String::from)).collect()).unwrap_or_default();
        let prices = latest_prices(a, &syms).await?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(books::scan_filter(&sc, &prices, 40))
    }.await;
    match fetched {
        Ok(syms) => {
            put(a, "scan_today", &json!({"session":session,"symbols":syms,"minute":minute,"at":Utc::now()}))?;
            event(a, &format!("Most-active scan: {} symbols for {session}", syms.len()));
            Ok(syms)
        }
        Err(e) => {
            put(a, "scan_today", &json!({"session":session,"symbols":[],"minute":minute,"error":e.to_string()}))?;
            Err(e)
        }
    }
}

/// The scan book: the active model and the bot's exact policy on today's most-active universe.
async fn scan_step(a: &App, session: &str, prev: &str, slot: u32, minute: u32) -> Result<()> {
    let mut syms = scan_universe(a, session, minute).await?;
    if syms.is_empty() {
        return Ok(());
    }
    if !syms.iter().any(|s| s == "SPY") {
        syms.push("SPY".into());
    }
    let now = Utc::now();
    let bars = bars_for(a, &syms, "5Min", prev).await?;
    let prices = latest_prices(a, &syms).await?;
    let model: Value = serde_json::from_str(&std::fs::read_to_string("models/day-active.json")?)?;
    let out = super::intraday::infer(&model, now, &bars)?;
    let thr = out["threshold"].as_f64().ok_or("Model threshold missing")?;
    shadow_step(a, "scan", &out["signals"], thr, &prices, session, slot)
}

/// Nightly retrain (config `retrain_script`): runs in the background with a timeout; never touches trading.
fn retrain(a: &App, script: String) {
    let a = a.clone();
    tokio::spawn(async move {
        let run = tokio::process::Command::new(&a.cfg.python)
            .arg(&script)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .output();
        let message = match tokio::time::timeout(std::time::Duration::from_secs(books::RETRAIN_TIMEOUT_SECS), run).await {
            Ok(Ok(out)) => {
                // One summary line per trained model (python/retrain.py prints one per output file).
                let text = String::from_utf8_lossy(&out.stdout);
                let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
                let status = if out.status.success() { "done" } else { "failed" };
                let n = lines.len().min(3);
                for l in &lines[lines.len() - n..lines.len().saturating_sub(1)] {
                    event(&a, &format!("Retrain {status}: {}", l.chars().take(300).collect::<String>()));
                }
                format!("Retrain {status}: {}", lines.last().copied().unwrap_or("no output").chars().take(300).collect::<String>())
            }
            Ok(Err(e)) => format!("Retrain could not start: {e}"),
            Err(_) => "Retrain timed out after 20 minutes and was stopped".into(),
        };
        event(&a, &message);
    });
}

/// A shadow book's policy: entry bar, hold level, minimum hold (slots), positions, weight each, shorts.
pub struct Policy {
    threshold: f64,
    hold: f64,
    min_hold: u32,
    max: usize,
    weight: f64,
    allow_short: bool,
}

impl Policy {
    /// The bot's own policy from the config (hold above threshold/2, MIN_HOLD_SLOTS).
    fn bot(a: &App, threshold: f64) -> Policy {
        Policy { threshold, hold: threshold / 2., min_hold: MIN_HOLD_SLOTS, max: a.cfg.max_positions, weight: a.cfg.max_allocation, allow_short: a.cfg.allow_short }
    }

    /// Patient (books::PATIENT_*): long only, top 5 at 10% each, keep while the score is above 0, 90-minute minimum hold.
    pub fn patient(threshold: f64) -> Policy {
        Policy { threshold, hold: books::PATIENT_KEEP, min_hold: books::PATIENT_MIN_HOLD_SLOTS, max: books::PATIENT_POSITIONS, weight: books::PATIENT_WEIGHT, allow_short: false }
    }
}

fn shadow_step(a: &App, name: &str, signals: &Value, threshold: f64, prices: &Value, session: &str, slot: u32) -> Result<()> {
    let mut book = load_book(a, name);
    begin(a, &mut book, session, prices, slot);
    shadow_apply(a, &mut book, signals, &Policy::bot(a, threshold), prices, slot);
    save_book(a, name, &mut book, prices)?;
    point(a, name, &book)
}

/// One slot of `policy` on a loaded book: exits first, then entries sized on the equity after them.
fn shadow_apply(a: &App, book: &mut Value, signals: &Value, policy: &Policy, prices: &Value, slot: u32) {
    let held: Vec<(String, f64, u32)> = book["positions"].as_object().map(|m| m.iter().map(|(s, p)| {
        (s.clone(), num(&p["qty"]).signum(), p["entered"].as_u64().unwrap_or(slot as u64) as u32)
    }).collect()).unwrap_or_default();
    let (_, enter, exit) = plan_with(signals, policy.threshold, policy.hold, policy.min_hold, policy.max, policy.allow_short, &held, slot);
    for sym in exit {
        let px = num(&prices[&sym]["p"]);
        if px > 0. {
            let q = num(&book["positions"][&sym]["qty"]);
            book_trade(a, book, &sym, -q, px, slot);
        }
    }
    let equity = book_equity(book, prices);
    for (sym, side) in enter {
        let px = num(&prices[&sym]["p"]);
        if px <= 0. {
            continue;
        }
        let n = (equity * policy.weight / (px * (1. + SHADOW_COST))).floor();
        if n >= 1. {
            book_trade(a, book, &sym, side * n, px, slot);
        }
    }
}

/// Patient and its same-policy random twin, on the challenger_cal model's scores for this slot (`cal` = those
/// signals and the model's threshold_q995, or why they are unavailable). They act only on Patient's hourly slots
/// (books::patient_slot) and are just marked to market on the others. Without a model or a q995 threshold both
/// close anything held and sit flat, with the reason in the book's `note` (logged once each time it changes).
pub fn patient_step(a: &App, cal: &std::result::Result<(Value, f64), String>, prices: &Value, session: &str, slot: u32, seed: &str) -> Result<()> {
    for (name, label, shuffle) in [("patient", "Patient", false), ("patient_random", "Patient random", true)] {
        let mut book = load_book(a, name);
        begin(a, &mut book, session, prices, slot);
        if books::patient_slot(slot) {
            match cal {
                Ok((signals, thr)) => {
                    book.as_object_mut().unwrap().remove("note");
                    let s = if shuffle { shuffled(signals, seed) } else { signals.clone() };
                    shadow_apply(a, &mut book, &s, &Policy::patient(*thr), prices, slot);
                }
                Err(reason) => {
                    let left: Vec<(String, f64)> = book["positions"].as_object().map(|m| m.iter().map(|(s, p)| (s.clone(), num(&p["qty"]))).collect()).unwrap_or_default();
                    for (s, q) in left {
                        let px = if num(&prices[&s]["p"]) > 0. { num(&prices[&s]["p"]) } else { num(&book["positions"][&s]["px"]) };
                        book_trade(a, &mut book, &s, -q, px, slot);
                    }
                    if book["note"].as_str() != Some(reason.as_str()) {
                        event(a, &format!("{label} book flat: {reason}"));
                    }
                    book["note"] = json!(reason);
                }
            }
        }
        save_book(a, name, &mut book, prices)?;
        point(a, name, &book)?;
    }
    Ok(())
}

/// Swing's slot plan (books::SWING_*): held is (symbol, trading sessions held). A holding is sold once it has been
/// held `hold` sessions (min hold = max hold, so there is no score-based exit); entries are this slot's top `max` long
/// picks above `threshold` that are not held and were not just sold (a forced exit does not re-enter on the same
/// decision), up to the room left. Returns (keep, enter, exit).
pub fn swing_plan(signals: &Value, threshold: f64, max: usize, hold: i64, held: &[(String, i64)]) -> (Vec<String>, Vec<String>, Vec<String>) {
    let (exit, keep): (Vec<&(String, i64)>, Vec<&(String, i64)>) = held.iter().partition(|(_, age)| *age >= hold);
    let (exit, keep): (Vec<String>, Vec<String>) = (exit.into_iter().map(|(s, _)| s.clone()).collect(), keep.into_iter().map(|(s, _)| s.clone()).collect());
    let room = max.saturating_sub(keep.len());
    let enter = targets(signals, threshold, max, false).into_iter().map(|(s, _)| s)
        .filter(|s| !held.iter().any(|(h, _)| h == s)).take(room).collect();
    (keep, enter, exit)
}

/// One Swing decision on a loaded book: time-based exits first, then entries at SWING_WEIGHT of the equity after them.
/// A holding without a price this slot is kept (and still counts against the room) until it can be sold.
fn swing_apply(a: &App, book: &mut Value, signals: &Value, threshold: f64, prices: &Value, session: &str, slot: u32) {
    let held: Vec<(String, i64)> = book["positions"].as_object().map(|m| m.iter().map(|(s, p)| {
        (s.clone(), p["since"].as_str().map(|d| books::sessions_held(d, session)).unwrap_or(0))
    }).collect()).unwrap_or_default();
    let (_, enter, exit) = swing_plan(signals, threshold, books::SWING_POSITIONS, books::SWING_HOLD_SESSIONS, &held);
    for sym in &exit {
        let px = num(&prices[sym]["p"]);
        if px > 0. {
            let q = num(&book["positions"][sym]["qty"]);
            book_trade(a, book, sym, -q, px, slot);
        }
    }
    let room = books::SWING_POSITIONS.saturating_sub(book["positions"].as_object().map_or(0, |m| m.len()));
    let equity = book_equity(book, prices);
    for sym in enter.into_iter().take(room) {
        let px = num(&prices[&sym]["p"]);
        if px <= 0. {
            continue;
        }
        let n = (equity * books::SWING_WEIGHT / (px * (1. + SHADOW_COST))).floor();
        if n >= 1. {
            book_trade(a, book, &sym, n, px, slot);
        }
    }
}

/// Swing and its same-policy random twin on the swing model's scores for this slot (`sw` = those signals and the
/// model's threshold, or why they are unavailable). They decide only on Patient's hourly slots and are marked to market
/// on the others. They carry overnight: begin() keeps their positions and the 15:50 shadow flatten skips them
/// (shadow_close_of_day). Without a usable swing model both close anything held and sit flat, with the reason in `note`.
pub fn swing_step(a: &App, sw: &std::result::Result<(Value, f64), String>, prices: &Value, session: &str, slot: u32, seed: &str) -> Result<()> {
    for (name, label, shuffle) in [("swing", "Swing", false), ("swing_random", "Swing random", true)] {
        let mut book = load_book(a, name);
        begin(a, &mut book, session, prices, slot);
        if books::patient_slot(slot) {
            match sw {
                Ok((signals, thr)) => {
                    book.as_object_mut().unwrap().remove("note");
                    let s = if shuffle { shuffled(signals, seed) } else { signals.clone() };
                    swing_apply(a, &mut book, &s, *thr, prices, session, slot);
                }
                Err(reason) => {
                    close_all(a, &mut book, prices, slot);
                    if book["note"].as_str() != Some(reason.as_str()) {
                        event(a, &format!("{label} book flat: {reason}"));
                    }
                    book["note"] = json!(reason);
                }
            }
        }
        mark(&mut book, prices);
        save_book(a, name, &mut book, prices)?;
        point(a, name, &book)?;
    }
    Ok(())
}

/// Close every position of a shadow book at the latest price (or its last known one).
fn close_all(a: &App, book: &mut Value, prices: &Value, slot: u32) {
    let left: Vec<(String, f64)> = book["positions"].as_object().map(|m| m.iter().map(|(s, p)| (s.clone(), num(&p["qty"]))).collect()).unwrap_or_default();
    for (s, q) in left {
        let px = if num(&prices[&s]["p"]) > 0. { num(&prices[&s]["p"]) } else { num(&book["positions"][&s]["px"]) };
        book_trade(a, book, &s, -q, px, slot);
    }
}

/// Record the latest price as each position's last known price (`px`), so a book carried overnight is valued at its
/// newest mark (not its entry) whenever a symbol has no price.
fn mark(book: &mut Value, prices: &Value) {
    if let Some(m) = book["positions"].as_object_mut() {
        for (s, p) in m.iter_mut() {
            let px = num(&prices[s]["p"]);
            if px > 0. {
                p["px"] = json!(px);
            }
        }
    }
}

/// The 15:50 shadow close: every shadow book is flattened except books::CARRY, which are marked to market and kept.
pub fn shadow_close_of_day(a: &App, prices: &Value) -> Result<()> {
    for name in shadow_names(a) {
        if books::carries(&name) {
            let mut book = load_book(a, &name);
            mark(&mut book, prices);
            save_book(a, &name, &mut book, prices)?;
            point(a, &name, &book)?;
        } else {
            shadow_flatten(a, &name, prices)?;
        }
    }
    Ok(())
}

/// Carried books after the shadow close (15:50 until the bell): one mark per minute, so the session's last point is
/// at the close and the next session's return starts from it.
async fn carry_mark(a: &App, session: &str, minute: u32) -> Result<()> {
    let key = json!(format!("{session}-{minute}"));
    if val(a, "carry_minute") == key {
        return Ok(());
    }
    let mut syms: Vec<String> = vec![];
    for name in books::CARRY {
        if let Some(m) = load_book(a, name)["positions"].as_object() {
            syms.extend(m.keys().filter(|k| !syms.contains(k)).cloned().collect::<Vec<_>>());
        }
    }
    let prices = if syms.is_empty() { json!({}) } else { latest_prices(a, &syms).await? };
    for name in books::CARRY {
        let mut book = load_book(a, name);
        mark(&mut book, &prices);
        save_book(a, name, &mut book, &prices)?;
        point(a, name, &book)?;
    }
    put(a, "carry_minute", &key)
}

fn shadow_flatten(a: &App, name: &str, prices: &Value) -> Result<()> {
    let mut book = load_book(a, name);
    let left: Vec<(String, f64)> = book["positions"].as_object().map(|m| m.iter().map(|(s, p)| (s.clone(), num(&p["qty"]))).collect()).unwrap_or_default();
    for (s, q) in left {
        let px = if num(&prices[&s]["p"]) > 0. { num(&prices[&s]["p"]) } else { num(&book["positions"][&s]["px"]) };
        book_trade(a, &mut book, &s, -q, px, 0);
    }
    book["pairs"] = json!({});
    save_book(a, name, &mut book, prices)
}

/// Book names: "random" first, then one per challenger script (file stem), then the strategy books; each
/// challenger-model book (books::CHALLENGERS) only while its model file exists; then Patient, Swing and their random
/// twins.
pub fn shadow_names(a: &App) -> Vec<String> {
    let mut names = vec!["random".to_string()];
    for c in &a.cfg.challengers {
        names.push(std::path::Path::new(c).file_stem().and_then(|s| s.to_str()).unwrap_or("challenger").to_string());
    }
    names.extend(["dip", "top2", "yolo", "short", "pairs"].map(String::from));
    for (key, file) in books::CHALLENGERS {
        if std::path::Path::new(file).exists() {
            names.push(key.into());
        }
    }
    // Always listed: without the calendar model (or its q995 threshold) they sit flat and say why. Same for Swing
    // without models/day-challenger-swing.json.
    names.extend(["patient", "patient_random", "swing", "swing_random"].map(String::from));
    names.push("scan".into());
    names
}

/// Dashboard metadata for every simulated book plus the SPY benchmark.
pub fn books_meta(a: &App) -> Value {
    let mut keys = shadow_names(a);
    keys.push("benchmark".into());
    books::meta(&keys)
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

/// Optional protective stops (config `stop_loss_pct`), checked every minute between the open and the flatten.
/// The real book exits through the normal order path (allowed while paused, it only reduces risk); every shadow
/// book applies the same rule at the same prices, so the comparison with random stays like for like.
/// Returns true when a real stop order was sent: positions are then stale until the next reconcile.
async fn stops(a: &App, session: &str, minute: u32, pct: f64) -> Result<bool> {
    let holding = held(a);
    let mut syms: Vec<String> = holding.iter().map(|(s, _)| s.clone()).collect();
    for name in shadow_names(a) {
        if let Some(m) = load_book(a, &name)["positions"].as_object() {
            syms.extend(m.keys().filter(|k| !syms.contains(k)).cloned().collect::<Vec<_>>());
        }
    }
    if syms.is_empty() {
        return Ok(false);
    }
    let prices = latest_prices(a, &syms).await?;
    let positions = val(a, "positions");
    let mut acted = false;
    if !outstanding(a)? {
        for (sym, qty) in &holding {
            let entry = positions.as_array().and_then(|ps| ps.iter().find(|p| p["symbol"] == *sym)).map(|p| num(&p["avg_entry_price"])).unwrap_or(0.);
            let px = num(&prices[sym]["p"]);
            if !stop_hit(qty.signum(), entry, px, pct) {
                continue;
            }
            let id = format!("day-{session}-stop{minute}-{sym}");
            record(a, &id, sym, session, slot(minute).unwrap_or(0), &json!({"entry":entry,"price":px}), "STOP", &format!("Protective stop: {:.1}% against the position", pct * 100.))?;
            let side = if *qty > 0. { "sell" } else { "buy" };
            acted = true;
            if let Err(e) = execute(a, &id, sym, side, qty.abs().floor() as i64, px, true, false).await {
                event(a, &format!("Stop {sym} failed: {e}"));
            }
        }
    }
    // Pairs legs are only ever closed together, by their own z-score rules.
    for name in shadow_names(a).into_iter().filter(|n| n != "pairs") {
        let mut book = load_book(a, &name);
        let hits: Vec<(String, f64, f64)> = book["positions"].as_object().map(|m| m.iter().filter_map(|(s, p)| {
            let (q, px) = (num(&p["qty"]), num(&prices[s]["p"]));
            let entry = p["entry"].as_f64().unwrap_or(num(&p["px"]));
            stop_hit(q.signum(), entry, px, pct).then(|| (s.clone(), q, px))
        }).collect()).unwrap_or_default();
        if hits.is_empty() {
            continue;
        }
        for (s, q, px) in hits {
            book_trade(a, &mut book, &s, -q, px, 0);
        }
        save_book(a, &name, &mut book, &prices)?;
    }
    Ok(acted)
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
    if let Some(script) = a.cfg.retrain_script.clone() {
        if books::retrain_due(et, &val(a, "retrained")) {
            put(a, "retrained", &json!(et.date_naive().to_string()))?;
            retrain(a, script);
        }
    }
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
            // Everything flat except the books that carry overnight (Swing and its twin), which are marked instead.
            shadow_close_of_day(a, &prices)?;
            put(a, "shadow_flattened", &json!(session))?;
        }
        if val(a, "flattened") != json!(session) && !outstanding(a)? {
            flatten(a, &session, minute, close_minute, held(a)).await?;
        }
        if let Err(e) = carry_mark(a, &session, minute).await {
            event(a, &format!("Swing close mark failed: {e}"));
        }
        return done(a);
    }
    // After a real stop the slot waits one tick, so it plans from reconciled positions (never selling twice).
    if let Some(pct) = a.cfg.stop_loss_pct {
        if stops(a, &session, minute, pct).await? {
            return done(a);
        }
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
    let from = if a.feed.is_live(Utc::now()) { "websocket" } else { "REST" };
    put(a, "data", &json!({"source":"Alpaca","feed":"IEX — single exchange, not full market","prices_from":from,"prices":prices,"retrieved_at":now}))?;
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
            match execute(a, &id, sym, side, qty.abs().floor() as i64, px, false, false).await {
                // Keep the entry slot until the position is gone: a partial fill must not restart the minimum hold.
                Ok(n) => { cash += qty.signum() * n as f64 * px; }
                Err(e) => event(a, &format!("{action} {sym} failed: {e}")),
            }
        }
    }
    let picks = targets(signals, threshold, a.cfg.max_positions, a.cfg.allow_short);
    for sym in &keep {
        record(a, &format!("day-{session}-{slot}-{sym}-h"), sym, &session, slot, &signals[sym], "HOLD", "Still a pick, above the hold level, or inside the minimum hold")?;
        if entries["slots"][sym].is_null() {
            entries["slots"][sym] = json!(slot);
        }
        // A partly filled entry that is still a long pick is brought up to its full size.
        let q = holding.iter().find(|(h, _)| h == sym).map(|(_, q)| *q).unwrap_or(0.);
        let px = num(&prices[sym]["p"]);
        let pick = picks.iter().any(|(s, d)| s == sym && *d > 0.);
        if !paused && top_up(q, px, equity * a.cfg.max_allocation, pick) {
            let n = safe_qty(equity, cash, q, px, a.cfg.max_allocation, true);
            let id = format!("day-{session}-{slot}-{sym}-u");
            if n > 0 {
                record(a, &id, sym, &session, slot, &signals[sym], "TOP UP", "Earlier entry only partly filled; still a top pick")?;
                match execute(a, &id, sym, "buy", n, px, false, false).await {
                    Ok(f) => { cash -= f as f64 * px * 1.001; }
                    Err(e) => event(a, &format!("TOP UP {sym} failed: {e}")),
                }
            }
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
            match execute(a, &id, sym, side, qty, px, false, false).await {
                Ok(0) => event(a, &format!("{action} {sym} not filled after {ATTEMPTS} tries")),
                Ok(n) => { if !short { cash -= n as f64 * px * 1.001; } entries["slots"][sym] = json!(slot); }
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
    let rets = books::trailing_returns(&bars, now, books::TRAIL_BARS);
    let steps: [(&str, Vec<(String, f64)>); 4] = [
        ("dip", books::dip_targets(&rets, 5, 0.10)),
        ("top2", books::top_targets(&rets, 2, 0.25)),
        ("yolo", books::long_short_targets(signals, 5, 0.20)),
        ("short", books::short_targets(signals, 5, 0.10)),
    ];
    for (name, targets) in steps {
        if let Err(e) = target_step(a, name, &targets, &prices, &session, slot) {
            event(a, &format!("{name} book failed: {e}"));
        }
    }
    if let Err(e) = pairs_step(a, &bars, &prices, &session, slot, minute, close_minute).await {
        event(a, &format!("Pairs book failed: {e}"));
    }
    // Patient reuses the challenger_cal model's cached copy and this slot's scores from it (no second load or pass).
    let mut cal: std::result::Result<(Value, f64), String> = Err(format!("{} missing or unreadable", books::CAL_MODEL));
    for (key, file) in books::CHALLENGERS {
        let model = books::challenger_model(file);
        let q995 = (file == books::CAL_MODEL).then(|| books::patient_threshold(model.as_ref()));
        let Some(model) = model else { continue };
        let result: Result<()> = super::intraday::infer(&model, now, &bars).map_err(|e| e.into()).and_then(|out| {
            let thr = out["threshold"].as_f64().ok_or("Challenger model threshold missing")?;
            put(a, &format!("signals:{key}"), &out)?;
            if let Some(q) = &q995 {
                cal = q.clone().map(|q| (out["signals"].clone(), q));
            }
            shadow_step(a, key, &out["signals"], thr, &prices, &session, slot)
        });
        if let Err(e) = result {
            if q995.is_some() && cal.is_err() {
                cal = Err(format!("Calendar model failed: {e}"));
            }
            event(a, &format!("Challenger model {key} failed: {e}"));
        }
    }
    if let Err(e) = patient_step(a, &cal, &prices, &session, slot, &format!("{key}-patient")) {
        event(a, &format!("Patient book failed: {e}"));
    }
    // Swing: its own model file (cached per path, re-read when the nightly retrain replaces it), base 10 features.
    let swing_model = books::challenger_model(books::SWING_MODEL);
    let sw = books::swing_threshold(swing_model.as_ref()).and_then(|thr| {
        let out = super::intraday::infer(swing_model.as_ref().unwrap(), now, &bars).map_err(|e| format!("Swing model failed: {e}"))?;
        let _ = put(a, "signals:swing", &out);
        Ok((out["signals"].clone(), thr))
    });
    if let Err(e) = swing_step(a, &sw, &prices, &session, slot, &format!("{key}-swing")) {
        event(a, &format!("Swing book failed: {e}"));
    }
    if let Err(e) = scan_step(a, &session, prev, slot, minute).await {
        event(a, &format!("Scan book failed: {e}"));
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
    fn fill_cost_fields_come_from_the_execution() {
        assert_eq!(execution_id("day-2026-10-14-s3-AAPL-r2"), "day-2026-10-14-s3-AAPL");
        assert_eq!(execution_id("day-2026-10-14-s3-AAPL"), "day-2026-10-14-s3-AAPL");
        assert_eq!(execution_id("day-x-rule"), "day-x-rule");
        let t0 = chrono::DateTime::parse_from_rfc3339("2026-10-14T14:00:00Z").unwrap().with_timezone(&Utc);
        let first = attempt_record("e", 0, 100., Some((99.98, 100.02)), 100.08, t0);
        assert_eq!(first["mid"], json!(100.));
        assert!((num(&first["spread_bp"]) - 4.).abs() < 1e-9);
        let retry = attempt_record("e-r1", 1, 100.1, None, 100.31, t0 + chrono::Duration::seconds(3));
        assert!(retry["mid"].is_null() && retry["bid"].is_null());
        // A market order (bound 0) and an unknown price record nulls, not zeros.
        let mkt = attempt_record("m", 0, 0., None, 0., t0);
        assert!(mkt["limit"].is_null() && mkt["px"].is_null());
        let exec = json!({"id":"e","requested":100,"filled":100,"attempts":2,"market":false,"orders":[first,retry]});
        // The retry's fill: expected price and quote from the first attempt, limit and latency from the retry.
        let c = fill_costs(&exec, "e-r1", "2026-10-14T14:00:03.250Z");
        assert_eq!(c["expected"], json!(100.));
        assert_eq!(c["mid"], json!(100.));
        assert_eq!(c["limit"], json!(100.31));
        assert_eq!(c["attempt"], json!(1));
        assert_eq!((c["attempts"].clone(), c["requested"].clone(), c["filled"].clone()), (json!(2), json!(100), json!(100)));
        assert_eq!(c["latency_ms"], json!(250));
        assert!(fill_costs(&Value::Null, "e", "2026-10-14T14:00:00Z").is_null());
    }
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
    fn limit_prices_cross_the_quote_and_widen() {
        // Live quote: through the ask/bid by 5bp, then 10bp, then 20bp, rounded outward to cents.
        assert_eq!(limit_price("buy", 100., Some((99.98, 100.02)), 0), 100.08);
        assert_eq!(limit_price("buy", 100., Some((99.98, 100.02)), 1), 100.13);
        assert_eq!(limit_price("buy", 100., Some((99.98, 100.02)), 2), 100.23);
        assert_eq!(limit_price("sell", 100., Some((99.98, 100.02)), 0), 99.93);
        // No quote: ±0.1% around the last trade (the old fixed bound), then 0.2%, 0.3%.
        assert_eq!(limit_price("buy", 100., None, 0), 100.1);
        assert_eq!(limit_price("sell", 100., None, 2), 99.7);
        // A quote 5% away from the last trade is ignored.
        assert_eq!(limit_price("buy", 100., Some((104.98, 105.02)), 0), 100.1);
        assert_eq!(limit_price("buy", 0., None, 0), 0.);
    }
    #[test]
    fn partial_fills_resolve() {
        // IOC canceled with 40 of 100 filled: send the other 60, until attempts run out.
        assert_eq!(remainder(100, 40, "canceled", 0, false), Some(60));
        assert_eq!(remainder(100, 90, "expired", 1, false), Some(10));
        assert_eq!(remainder(100, 90, "canceled", ATTEMPTS - 1, false), None);
        // Filled, rejected, or a market order: stop.
        assert_eq!(remainder(100, 100, "filled", 0, false), None);
        assert_eq!(remainder(100, 0, "rejected", 0, false), None);
        assert_eq!(remainder(100, 0, "canceled", 0, true), None);
        // A kept position under half its target is topped up only while it is still a long pick.
        assert!(top_up(3., 100., 10000., true));
        assert!(!top_up(3., 100., 10000., false));
        assert!(!top_up(60., 100., 10000., true));
        assert!(!top_up(-3., 100., 10000., true));
    }
    #[test]
    fn stops_trigger_on_the_losing_side() {
        assert!(stop_hit(1., 100., 98., 0.02));
        assert!(!stop_hit(1., 100., 98.5, 0.02));
        assert!(stop_hit(-1., 100., 102., 0.02));
        assert!(!stop_hit(-1., 100., 98., 0.02));
        assert!(!stop_hit(1., 0., 50., 0.02));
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
    fn patient_keeps_while_positive_after_ninety_minutes() {
        let p = Policy::patient(0.003);
        let run = |s: &Value, held: &[(String, f64, u32)], slot: u32| plan_with(s, p.threshold, p.hold, p.min_hold, p.max, p.allow_short, held, slot);
        // A: small positive score (under thr/2): the bot drops it, Patient keeps it (keep > 0).
        // B: negative score: kept inside the 90-minute minimum hold (entered slot 0, now slot 4), out at slot 8.
        let s = json!({"A":{"score":0.0001},"B":{"score":-0.0001},"C":{"score":0.002},"D":{"score":-0.01}});
        let held = vec![("A".to_string(), 1., 0), ("B".to_string(), 1., 0)];
        let (keep, enter, exit) = run(&s, &held, 4);
        assert_eq!(keep, vec!["A", "B"]);
        assert!(exit.is_empty());
        // C is above the bot's 95th-pct-style bar but not Patient's q995 bar: no entry. Long only: no short of D.
        assert!(enter.is_empty());
        let (keep, _, exit) = run(&s, &held, 8);
        assert_eq!((keep, exit), (vec!["A".to_string()], vec!["B".to_string()]));
        let (_, _, bot_exit) = plan(&s, 0.003, 5, false, &held, 8);
        assert_eq!(bot_exit, vec!["A", "B"]);
        // At most 5 entries, strongest first.
        let many = json!({"A":{"score":0.009},"B":{"score":0.008},"C":{"score":0.007},"D":{"score":0.006},"E":{"score":0.005},"F":{"score":0.004},"G":{"score":0.001}});
        let (_, enter, _) = run(&many, &[], 0);
        assert_eq!(enter.iter().map(|(s, _)| s.as_str()).collect::<Vec<_>>(), vec!["A", "B", "C", "D", "E"]);
    }
    #[test]
    fn patient_books_trade_hourly_and_sit_flat_without_a_model() {
        let a = crate::tests::app_for(rusqlite::Connection::open_in_memory().unwrap());
        let syms = ["A", "B", "C", "D", "E", "F", "G"];
        let prices = json!(syms.iter().map(|s| (s.to_string(), json!({"p":100.}))).collect::<serde_json::Map<_, _>>());
        let sig = |xs: [f64; 7]| json!(syms.iter().zip(xs).map(|(s, x)| (s.to_string(), json!({"score":x}))).collect::<serde_json::Map<_, _>>());
        let pos = |name: &str| load_book(&a, name)["positions"].as_object().map(|m| m.keys().cloned().collect::<Vec<_>>()).unwrap_or_default();
        let (session, thr) = ("2026-10-14", 0.003);
        // 09:45 (slot 0): only A and B clear the q995 bar; each about 10% of equity.
        let s0 = sig([0.009, 0.004, 0.002, 0.001, 0., -0.001, -0.002]);
        patient_step(&a, &Ok((s0.clone(), thr)), &prices, session, 0, "k0-patient").unwrap();
        assert_eq!(pos("patient"), vec!["A", "B"]);
        let qty = num(&load_book(&a, "patient")["positions"]["A"]["qty"]);
        assert_eq!(qty, 9.); // floor(10000 × 10% / (100 × 1.0005))
        // Random twin: same policy on the shuffled scores, so it holds whatever the shuffle put above the bar.
        let shuffled_top: Vec<String> = targets(&shuffled(&s0, "k0-patient"), thr, 5, false).into_iter().map(|(s, _)| s).collect();
        let mut rnd = pos("patient_random");
        rnd.sort();
        let mut want = shuffled_top.clone();
        want.sort();
        assert_eq!(rnd, want);
        assert_eq!(rnd.len(), 2);
        assert_ne!(shuffled(&s0, "k0-patient"), s0);
        // 10:00 (slot 1) is not a decision slot: G jumps above the bar and A collapses, nothing changes.
        let s1 = sig([-0.01, 0.004, 0., 0., 0., 0., 0.02]);
        patient_step(&a, &Ok((s1.clone(), thr)), &prices, session, 1, "k1-patient").unwrap();
        assert_eq!(pos("patient"), vec!["A", "B"]);
        // 10:45 (slot 4): A is negative but inside the 90-minute hold; G enters.
        patient_step(&a, &Ok((s1.clone(), thr)), &prices, session, 4, "k4-patient").unwrap();
        assert_eq!(pos("patient"), vec!["A", "B", "G"]);
        // 11:45 (slot 8): A is out (past the minimum hold, score below 0); B and G stay.
        patient_step(&a, &Ok((s1, thr)), &prices, session, 8, "k8-patient").unwrap();
        assert_eq!(pos("patient"), vec!["B", "G"]);
        assert!(load_book(&a, "patient")["note"].is_null());
        // No model / no q995: both books close out and say why (logged once, not every slot).
        let why: std::result::Result<(Value, f64), String> = books::patient_threshold(None).map(|t| (json!({}), t));
        patient_step(&a, &why, &prices, session, 12, "k12-patient").unwrap();
        patient_step(&a, &why, &prices, session, 16, "k16-patient").unwrap();
        for name in ["patient", "patient_random"] {
            assert!(pos(name).is_empty());
            assert!(load_book(&a, name)["note"].as_str().unwrap().contains("missing"));
        }
        let logged: i64 = a.db.lock().unwrap().query_row("SELECT count(*) FROM events WHERE body LIKE '%book flat%'", [], |r| r.get(0)).unwrap();
        assert_eq!(logged, 2);
        // The model comes back: the note clears and trading resumes.
        patient_step(&a, &Ok((s0, thr)), &prices, session, 20, "k20-patient").unwrap();
        assert_eq!(pos("patient"), vec!["A", "B"]);
        assert!(load_book(&a, "patient")["note"].is_null());
        // Both are always listed, with Patient judged against its own random book.
        let names = shadow_names(&a);
        assert!(names.contains(&"patient".to_string()) && names.contains(&"patient_random".to_string()));
        let meta = books_meta(&a);
        let p = meta.as_array().unwrap().iter().find(|m| m["key"] == "patient").unwrap();
        assert_eq!(p["baseline"], "patient_random");
    }
    #[test]
    fn swing_plan_exits_on_time_only_and_enters_above_q98() {
        let s = json!({"A":{"score":0.009},"B":{"score":0.008},"C":{"score":0.007},"D":{"score":0.006},"E":{"score":0.005},
            "F":{"score":0.004},"G":{"score":0.001},"H":{"score":-0.02}});
        let thr = 0.0045; // the model's q98: F (0.004) and G are below it
        // Empty book: the 5 strongest above the bar, long only (no short of H).
        let (_, enter, _) = swing_plan(&s, thr, 5, 5, &[]);
        assert_eq!(enter, vec!["A", "B", "C", "D", "E"]);
        let (_, enter, _) = swing_plan(&s, 0.0075, 5, 5, &[]);
        assert_eq!(enter, vec!["A", "B"]);
        // G has a weak score and H a terrible one, but neither has been held 5 sessions: both kept (no score exit).
        let held = vec![("G".to_string(), 4), ("H".to_string(), 0), ("A".to_string(), 5)];
        let (keep, enter, exit) = swing_plan(&s, thr, 5, 5, &held);
        assert_eq!(keep, vec!["G", "H"]);
        // A is sold after 5 sessions even though it is the top pick, and is not bought back on the same decision.
        assert_eq!(exit, vec!["A"]);
        assert_eq!(enter, vec!["B", "C", "D"]);
        // Only this slot's top 5 are candidates: with A..D held, E is the one free name (F is below the bar anyway).
        let held: Vec<(String, i64)> = ["A", "B", "C", "D"].iter().map(|x| (x.to_string(), 1)).collect();
        assert_eq!(swing_plan(&s, thr, 5, 5, &held).1, vec!["E"]);
    }
    #[test]
    fn swing_carries_overnight_holds_five_sessions_and_sits_flat_without_a_model() {
        let a = crate::tests::app_for(rusqlite::Connection::open_in_memory().unwrap());
        let syms = ["A", "B", "C", "D", "E", "F", "G"];
        let px = |p: f64| json!(syms.iter().map(|s| (s.to_string(), json!({"p":p}))).collect::<serde_json::Map<_, _>>());
        let sig = |xs: [f64; 7]| json!(syms.iter().zip(xs).map(|(s, x)| (s.to_string(), json!({"score":x}))).collect::<serde_json::Map<_, _>>());
        let pos = |name: &str| load_book(&a, name)["positions"].as_object().map(|m| m.keys().cloned().collect::<Vec<_>>()).unwrap_or_default();
        let thr = 0.003;
        let s0 = sig([0.009, 0.004, 0.002, 0.001, 0., -0.001, -0.002]);
        // Mon 2026-11-23 09:45 (slot 0): A and B clear the q98 bar, ~10% each.
        swing_step(&a, &Ok((s0.clone(), thr)), &px(100.), "2026-11-23", 0, "k0-swing").unwrap();
        assert_eq!(pos("swing"), vec!["A", "B"]);
        assert_eq!(num(&load_book(&a, "swing")["positions"]["A"]["qty"]), 9.); // floor(10000 × 10% / (100 × 1.0005))
        assert_eq!(load_book(&a, "swing")["positions"]["A"]["since"], "2026-11-23");
        // Random twin: same policy on the shuffled scores, seeded.
        let mut want: Vec<String> = targets(&shuffled(&s0, "k0-swing"), thr, 5, false).into_iter().map(|(s, _)| s).collect();
        want.sort();
        let mut rnd = pos("swing_random");
        rnd.sort();
        assert_eq!(rnd, want);
        assert_eq!(rnd.len(), 2);
        // Hourly gating: 10:00 (slot 1) is not a decision slot, so a new top score changes nothing.
        let s1 = sig([-0.01, 0.004, 0.02, 0., 0., 0., 0.]);
        swing_step(&a, &Ok((s1.clone(), thr)), &px(100.), "2026-11-23", 1, "k1-swing").unwrap();
        assert_eq!(pos("swing"), vec!["A", "B"]);
        // 15:50: every other shadow book is flattened; Swing and its twin are exempt and marked to market.
        patient_step(&a, &Ok((s0.clone(), thr)), &px(100.), "2026-11-23", 0, "k0-patient").unwrap();
        assert_eq!(pos("patient"), vec!["A", "B"]);
        let cash = num(&load_book(&a, "swing")["cash"]);
        shadow_close_of_day(&a, &px(110.)).unwrap();
        assert!(pos("patient").is_empty());
        assert_eq!(pos("swing"), vec!["A", "B"]);
        assert_eq!(rnd.len(), pos("swing_random").len());
        let sw = load_book(&a, "swing");
        assert_eq!(num(&sw["cash"]), cash, "no trade at the shadow close");
        assert!((num(&sw["equity"]) - (cash + 9. * 110. * 2.)).abs() < 1e-6, "marked at the close: {}", sw["equity"]);
        assert_eq!(num(&sw["positions"]["A"]["px"]), 110.);
        // Next sessions: the new-session begin keeps the positions (Thanksgiving, Thu 26, is not a session).
        for (day, n) in [("2026-11-24", 1), ("2026-11-25", 2), ("2026-11-27", 3), ("2026-11-30", 4)] {
            swing_step(&a, &Ok((s1.clone(), thr)), &px(110.), day, 0, &format!("{day}-swing")).unwrap();
            let p = pos("swing");
            assert!(p.contains(&"A".to_string()) && p.contains(&"B".to_string()), "{day}: still held after {n} sessions");
            assert_eq!(books::sessions_held("2026-11-23", day), n);
        }
        // C (score 0.02) entered on 11-24; A and B stay through 11-30 (4 sessions) despite A's negative score.
        assert_eq!(pos("swing"), vec!["A", "B", "C"]);
        // Tue 12-01 09:45: 5 trading sessions after entry, A and B are sold; A (top score again) is not re-bought on
        // the same decision; C (entered 11-24) stays. At 10:45 (slot 4) A can come back.
        let s5 = sig([0.009, 0.0001, 0.02, 0., 0., 0., 0.]);
        swing_step(&a, &Ok((s5.clone(), thr)), &px(120.), "2026-12-01", 0, "d0-swing").unwrap();
        assert_eq!(pos("swing"), vec!["C"]);
        swing_step(&a, &Ok((s5.clone(), thr)), &px(120.), "2026-12-01", 4, "d4-swing").unwrap();
        assert_eq!(pos("swing"), vec!["A", "C"]);
        assert!(load_book(&a, "swing")["note"].is_null());
        // No swing model: both books close out and say why (logged once), then resume when the file is back.
        let why: std::result::Result<(Value, f64), String> = books::swing_threshold(None).map(|t| (json!({}), t));
        swing_step(&a, &why, &px(120.), "2026-12-01", 8, "d8-swing").unwrap();
        swing_step(&a, &why, &px(120.), "2026-12-01", 12, "d12-swing").unwrap();
        for name in ["swing", "swing_random"] {
            assert!(pos(name).is_empty());
            assert!(load_book(&a, name)["note"].as_str().unwrap().contains("missing"));
        }
        let logged: i64 = a.db.lock().unwrap().query_row("SELECT count(*) FROM events WHERE body LIKE '%Swing%book flat%'", [], |r| r.get(0)).unwrap();
        assert_eq!(logged, 2);
        swing_step(&a, &Ok((s5, thr)), &px(120.), "2026-12-01", 16, "d16-swing").unwrap();
        assert_eq!(pos("swing"), vec!["A", "C"]);
        assert!(load_book(&a, "swing")["note"].is_null());
        // Always listed, judged against its own random book.
        let names = shadow_names(&a);
        assert!(names.contains(&"swing".to_string()) && names.contains(&"swing_random".to_string()));
        let meta = books_meta(&a);
        assert_eq!(meta.as_array().unwrap().iter().find(|m| m["key"] == "swing").unwrap()["baseline"], "swing_random");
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
