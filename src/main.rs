use axum::{
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
    Json, Router,
};
use chrono::{DateTime, NaiveDate, Utc};
use fs2::FileExt;
use rusqlite::{params, Connection};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    io::Write,
    process::{Command, Stdio},
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Instant,
};
use tower_http::{compression::CompressionLayer, services::{ServeDir, ServeFile}};
mod books;
mod crypto;
mod day;
mod calendar;
mod intraday;
mod mm;
mod mmsim;
mod options_wholesale;
mod retail_flow;
mod stream;
mod wholesale;
const PAPER: &str = "https://paper-api.alpaca.markets";
const DATA: &str = "https://data.alpaca.markets";
struct PidGuard(String);
impl Drop for PidGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}
type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
#[derive(Deserialize, Clone)]
struct Config {
    universe: Vec<String>,
    capital: f64,
    max_allocation: f64,
    stale_seconds: i64,
    python: String,
    // Day mode only: concurrent positions held at once.
    #[serde(default)]
    max_positions: usize,
    // Day mode only: script that picks today's symbols from `universe` (the pool) at the first slot.
    #[serde(default)]
    scanner: Option<String>,
    // Day mode only: script producing per-symbol scores (default python/intraday.py).
    #[serde(default)]
    model_script: Option<String>,
    // Day mode only: allow short entries (shortable, easy-to-borrow symbols; covered by the 15:50 flatten).
    #[serde(default)]
    allow_short: bool,
    // Day mode only: alternative strategy scripts simulated as shadow books next to the random baseline.
    #[serde(default)]
    challengers: Vec<String>,
    // Day mode only: protective stop as a fraction of the entry price (e.g. 0.02). Absent = off. Applied to the
    // real book and, identically, to every shadow book so the random comparison stays fair.
    #[serde(default)]
    stop_loss_pct: Option<f64>,
    // Day mode only: nightly retrain script (weekdays 17:10 ET, background, 20-minute timeout) that writes
    // models/day-challenger.json for the challenger-model shadow book. Absent = off.
    #[serde(default)]
    retrain_script: Option<String>,
    // Crypto mode only: opt-in turnover controls for the simulated practice books. Absent = today's rules.
    #[serde(default)]
    books: crypto::Books,
}
#[derive(Clone)]
struct App {
    db: Arc<Mutex<Connection>>,
    cfg: Config,
    mode: String,
    token: String,
    client: reqwest::Client,
    // Short-lived market-data responses for the dashboard, keyed by URL.
    cache: Arc<Mutex<HashMap<String, (Instant, Value)>>>,
    // Broker keys for this instance; None reads APCA_API_KEY_ID/APCA_API_SECRET_KEY (stock bot).
    keys: Option<(String, String)>,
    // Live IEX prices from the market-data websocket (day mode); empty elsewhere, so REST is used.
    feed: Arc<stream::Feed>,
}
fn num(v: &Value) -> f64 {
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        .unwrap_or(0.)
}
fn db_init(c: &Connection) -> Result<()> {
    c.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE IF NOT EXISTS kv(k TEXT PRIMARY KEY,v TEXT NOT NULL); CREATE TABLE IF NOT EXISTS decisions(id TEXT PRIMARY KEY,time TEXT,strategy TEXT,symbol TEXT,body TEXT); CREATE TABLE IF NOT EXISTS intents(id TEXT PRIMARY KEY,symbol TEXT,side TEXT,qty INTEGER,status TEXT,body TEXT); CREATE TABLE IF NOT EXISTS snapshots(id INTEGER PRIMARY KEY,time TEXT,strategy TEXT,body TEXT); CREATE TABLE IF NOT EXISTS events(id INTEGER PRIMARY KEY,time TEXT,body TEXT); CREATE TABLE IF NOT EXISTS portfolios(strategy TEXT PRIMARY KEY,body TEXT); CREATE TABLE IF NOT EXISTS fills(id TEXT PRIMARY KEY,body TEXT); CREATE TABLE IF NOT EXISTS executions(id TEXT PRIMARY KEY,body TEXT);")?;
    Ok(())
}
/// Cost fields (day::fill_costs) for a live fill of broker order `order_id`: broker id → our client order id via
/// the stored order, then its execution record. Null for orders without one (older fills, non-day modes).
fn fill_exec(db: &Connection, order_id: &str, fill_time: &str) -> Value {
    if order_id.is_empty() {
        return Value::Null;
    }
    let Ok(cid) = db.query_row("SELECT id FROM intents WHERE json_extract(body,'$.id')=?1", [order_id], |r| r.get::<_, String>(0)) else {
        return Value::Null;
    };
    let exec = db
        .query_row("SELECT body FROM executions WHERE id=?1", [day::execution_id(&cid)], |r| r.get::<_, String>(0))
        .ok()
        .and_then(|b| serde_json::from_str::<Value>(&b).ok())
        .unwrap_or(Value::Null);
    day::fill_costs(&exec, &cid, fill_time)
}
/// Equity history older than `keep_days` is thinned to the last point per book per hour (user choice 2026-10-13:
/// keep every minute for 90 days, hourly after that), so the 1GB volume never fills. Returns rows removed.
pub fn thin_snapshots(c: &Connection, now: DateTime<Utc>, keep_days: i64) -> rusqlite::Result<usize> {
    let cutoff = (now - chrono::Duration::days(keep_days)).to_rfc3339();
    c.execute(
        "DELETE FROM snapshots WHERE time < ?1 AND id NOT IN \
         (SELECT MAX(id) FROM snapshots WHERE time < ?1 GROUP BY strategy, substr(time, 1, 13))",
        params![cutoff],
    )
}
pub const SNAPSHOT_KEEP_DAYS: i64 = 90;
fn put(a: &App, k: &str, v: &Value) -> Result<()> {
    a.db.lock().unwrap().execute(
        "INSERT INTO kv VALUES(?1,?2) ON CONFLICT(k) DO UPDATE SET v=excluded.v",
        params![k, v.to_string()],
    )?;
    Ok(())
}
fn val(a: &App, k: &str) -> Value {
    a.db.lock()
        .unwrap()
        .query_row("SELECT v FROM kv WHERE k=?1", [k], |r| {
            r.get::<_, String>(0)
        })
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(Value::Null)
}
fn event(a: &App, message: &str) {
    let _ = a.db.lock().unwrap().execute(
        "INSERT INTO events(time,body) VALUES(?1,?2)",
        params![
            Utc::now().to_rfc3339(),
            json!({"message":message}).to_string()
        ],
    );
}
fn py(a: &App, input: Value) -> Result<Value> {
    py_script(a, "python/lab.py", input)
}
/// Market calendar for `now`: the Rust session table when present, otherwise lab.py (Python + pandas).
fn market_calendar(a: &App, now: DateTime<Utc>) -> Result<Value> {
    if let Some(cal) = calendar::get() {
        return cal.at(now).ok_or_else(|| "Calendar unavailable".into());
    }
    py(a, json!({"protocol":1,"action":"calendar","now":now.to_rfc3339()}))
}
fn py_script(a: &App, script: &str, input: Value) -> Result<Value> {
    let mut p = Command::new(&a.cfg.python)
        .args([script, "protocol"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    p.stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())?;
    let out = p.wait_with_output()?;
    if !out.status.success() {
        return Err("Python analysis failed; check model/data/calendar setup".into());
    }
    let v: Value = serde_json::from_slice(&out.stdout)?;
    if v["protocol"] != 1 {
        return Err("Protocol mismatch".into());
    }
    Ok(v)
}
/// Shared HTTP client settings. The tick loop sleeps 60s between rounds, so pooled connections sat idle for about
/// a minute, which is the usual load-balancer idle cutoff; reusing one the far side had just closed is a likely cause
/// of the intermittent request timeouts. Idle connections are now dropped after 30s, TCP keepalive keeps live ones
/// warm, and a dead connect fails in 5s instead of eating the whole 20s budget.
fn http_client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .connect_timeout(std::time::Duration::from_secs(5))
        .pool_idle_timeout(std::time::Duration::from_secs(30))
        .tcp_keepalive(std::time::Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()?)
}
fn paper_url(path: &str) -> Result<String> {
    if !path.starts_with("/v2/") || path.contains("://") || path.contains("..") {
        return Err("Invalid paper path".into());
    }
    Ok(format!("{PAPER}{path}"))
}
impl App {
    async fn api(
        &self,
        method: reqwest::Method,
        url: String,
        body: Option<Value>,
    ) -> Result<Value> {
        let (key, secret) = match &self.keys {
            Some(k) => k.clone(),
            None => (
                std::env::var("APCA_API_KEY_ID").map_err(|_| "Missing paper credentials")?,
                std::env::var("APCA_API_SECRET_KEY").map_err(|_| "Missing paper credentials")?,
            ),
        };
        for attempt in 0..3 {
            let mut r = self
                .client
                .request(method.clone(), &url)
                .header("APCA-API-KEY-ID", &key)
                .header("APCA-API-SECRET-KEY", &secret);
            if let Some(b) = &body {
                r = r.json(b)
            }
            let response = match r.send().await {
                Ok(resp) => resp,
                Err(e) => {
                    let kind = if e.is_timeout() { "timeout" } else if e.is_connect() { "connect" } else { "network" };
                    let endpoint = url.split('?').next().unwrap_or("").trim_start_matches("https://");
                    if method == reqwest::Method::GET && attempt < 2 {
                        // Reads are idempotent: retry briefly before surfacing an error.
                        tokio::time::sleep(std::time::Duration::from_millis(750 * (attempt as u64 + 1))).await;
                        continue;
                    }
                    if method == reqwest::Method::GET {
                        return Err(format!("Network {kind} on GET {endpoint} after 3 attempts").into());
                    }
                    // An order POST may or may not have reached the broker: never retried, resolved by lookup.
                    return Err(format!("Network {kind} on {method} {endpoint}; broker state uncertain").into());
                }
            };
            let status = response.status();
            if method == reqwest::Method::GET
                && (status.as_u16() == 429 || status.is_server_error())
                && attempt < 2
            {
                tokio::time::sleep(std::time::Duration::from_secs(2u64.pow(attempt + 1))).await;
                continue;
            }
            if !status.is_success() {
                return Err(format!("Broker/data HTTP {}", status.as_u16()).into());
            }
            return Ok(response.json().await?);
        }
        Err("Retries exhausted".into())
    }
    async fn get(&self, path: &str) -> Result<Value> {
        self.api(reqwest::Method::GET, paper_url(path)?, None).await
    }
}
fn terminal(s: &str) -> bool {
    matches!(
        s,
        "filled" | "canceled" | "expired" | "rejected" | "replaced" | "done_for_day" | "not_found"
    )
}
fn safe_qty(equity: f64, cash: f64, held: f64, price: f64, allocation: f64, buy: bool) -> i64 {
    if price <= 0. || !price.is_finite() {
        return 0;
    }
    if buy {
        ((equity * allocation / (price * 1.001) - held)
            .max(0.)
            .min(cash.max(0.) / (price * 1.002)))
        .floor() as i64
    } else {
        held.floor() as i64
    }
}
async fn reconcile(a: &App) -> Result<()> {
    let mut account = a.get("/v2/account").await?;
    let mut positions = a.get("/v2/positions").await?;
    let orders = a
        .get("/v2/orders?status=all&limit=500&direction=desc")
        .await?;
    if account["trading_blocked"] == true
        || account["account_blocked"] == true
        || account["status"] != "ACTIVE"
    {
        return Err("Account is blocked or inactive".into());
    }
    if account["shorting_enabled"] == true { /* Orders remain strictly long only; account capability is not used. */
    }
    let initial = val(a, "baseline");
    if initial.is_null() {
        if !positions.as_array().ok_or("Invalid positions")?.is_empty()
            || !orders.as_array().ok_or("Invalid orders")?.is_empty()
            || (num(&account["equity"]) - a.cfg.capital).abs() > 1.
        {
            return Err(format!("Starting account must be clean, no order history/positions, and exactly the configured ${:.0} budget. Use a new dedicated paper account; lab never resets it", a.cfg.capital).into());
        }
        put(
            a,
            "baseline",
            &json!({"account_id":account["id"],"equity":num(&account["equity"]),"at":Utc::now()}),
        )?;
    } else if initial["account_id"] != account["id"] {
        return Err("Paper account identity changed".into());
    }
    {
        let db = a.db.lock().unwrap();
        for order in orders.as_array().ok_or("Invalid orders")? {
            let id = order["client_order_id"].as_str().unwrap_or("");
            let exists = db.query_row("SELECT count(*) FROM intents WHERE id=?1", [id], |r| {
                r.get::<_, i64>(0)
            })? > 0;
            if !exists {
                return Err("Unmanaged broker order detected; dedicated account required".into());
            }
            db.execute(
                "UPDATE intents SET status=?2,body=?3 WHERE id=?1",
                params![
                    id,
                    order["status"].as_str().unwrap_or("unknown"),
                    order.to_string()
                ],
            )?;
        }
    }
    // Individually resolve every nonterminal intent, including ambiguous POST responses, even outside the 500-order page.
    let pending: Vec<String> = {
        let db = a.db.lock().unwrap();
        let mut st = db.prepare("SELECT id,status FROM intents")?;
        let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        rows.filter_map(|r| r.ok())
            .filter(|(_, s)| !terminal(s))
            .map(|(i, _)| i)
            .collect()
    };
    for id in pending {
        let o = match a
            .get(&format!(
                "/v2/orders:by_client_order_id?client_order_id={id}"
            ))
            .await
        {
            Ok(o) => o,
            // The broker has no such order: the POST never landed, so it can be closed out.
            Err(e) if e.to_string().contains("HTTP 404") => json!({"status":"not_found"}),
            Err(e) => return Err(e),
        };
        a.db.lock().unwrap().execute(
            "UPDATE intents SET status=?2,body=?3 WHERE id=?1",
            params![id, o["status"].as_str().unwrap_or("unknown"), o.to_string()],
        )?;
    }
    let baseline = val(a, "baseline");
    let date = baseline["at"]
        .as_str()
        .unwrap_or("")
        .get(..10)
        .unwrap_or("");
    // Resume from the last activity already recorded (fills are upserted by id, income is accumulated),
    // so each minute downloads only new activities rather than everything since the baseline.
    let cursor = val(a, "activities_cursor");
    let mut page_token = cursor["id"].as_str().map(|id| format!("&page_token={id}")).unwrap_or_default();
    let mut income = num(&cursor["income"]);
    let mut last_id = cursor["id"].as_str().map(String::from);
    for _ in 0..200 {
        let acts = a
            .get(&format!(
                "/v2/account/activities?after={date}&direction=asc&page_size=100{page_token}"
            ))
            .await?;
        let list = acts.as_array().ok_or("Invalid fill activities")?;
        {
            let db = a.db.lock().unwrap();
            for f in list {
                if let Some(id) = f["id"].as_str() {
                    last_id = Some(id.to_string());
                }
                if f["activity_type"] != "FILL" {
                    let kind = f["activity_type"].as_str().unwrap_or("");
                    if kind.starts_with("DIV") || kind == "CGD" {
                        income += num(&f["net_amount"]);
                    }
                    continue;
                }
                let id = f["id"].as_str().ok_or("Fill missing ID")?;
                let mut body = json!({"strategy":"ml","symbol":f["symbol"],"side":f["side"],"qty":num(&f["qty"]),"price":num(&f["price"]),"time":f["transaction_time"],"order_id":f["order_id"],"source":"Alpaca actual execution"});
                let exec = fill_exec(&db, f["order_id"].as_str().unwrap_or(""), f["transaction_time"].as_str().unwrap_or(""));
                if !exec.is_null() {
                    body["exec"] = exec;
                }
                db.execute("INSERT INTO fills VALUES(?1,?2) ON CONFLICT(id) DO UPDATE SET body=excluded.body",params![id,body.to_string()])?;
            }
        }
        if list.len() < 100 {
            break;
        }
        page_token = format!(
            "&page_token={}",
            list.last().unwrap()["id"]
                .as_str()
                .ok_or("Missing activity cursor")?
        );
    }
    put(a, "broker_income", &json!(income))?;
    if let Some(id) = last_id {
        put(a, "activities_cursor", &json!({"id":id,"income":income}))?;
    }
    // Refresh balances after receipt/activity reconciliation; a fill may have arrived during earlier reads.
    account = a.get("/v2/account").await?;
    positions = a.get("/v2/positions").await?;
    if account["trading_blocked"] == true
        || account["account_blocked"] == true
        || account["status"] != "ACTIVE"
    {
        return Err("Account state changed during reconciliation".into());
    }
    let fills = rows(a, "fills", 100000);
    for symbol in &a.cfg.universe {
        let expected: f64 = fills
            .iter()
            .filter(|f| f["strategy"] == "ml" && f["symbol"] == *symbol)
            .map(|f| num(&f["qty"]) * if f["side"] == "buy" { 1. } else { -1. })
            .sum();
        let actual = positions
            .as_array()
            .ok_or("Invalid reconciled positions")?
            .iter()
            .find(|p| p["symbol"] == *symbol)
            .map(day::signed_qty)
            .unwrap_or(0.);
        if (expected - actual).abs() > 0.000001 {
            return Err("Broker position differs from execution ledger; new orders blocked until consistent (or corporate action reviewed)".into());
        }
    }
    for p in positions.as_array().unwrap() {
        let short_ok = a.mode == "day" && a.cfg.allow_short && p["side"] == "short";
        if (p["side"] != "long" && !short_ok)
            || !a
                .cfg
                .universe
                .contains(&p["symbol"].as_str().unwrap_or("").to_string())
        {
            return Err("Unexpected or short position".into());
        }
    }
    put(a, "account", &account)?;
    put(a, "positions", &positions)?;
    put(a, "orders", &orders)?;
    put(a, "reconciled_at", &json!(Utc::now()))?;
    Ok(())
}
async fn submit(a: &App, id: &str, symbol: &str, side: &str, qty: i64, price: f64) -> Result<()> {
    submit_order(a, id, symbol, side, qty, price, false).await
}
/// `risk_reducing` lets an exit (sell a long or buy back a short) through while the operator has paused new
/// orders; only day-mode flattening sets it.
async fn submit_order(a: &App, id: &str, symbol: &str, side: &str, qty: i64, price: f64, risk_reducing: bool) -> Result<()> {
    let bound = if side == "buy" {
        (price * 1.001 * 100.).floor() / 100.
    } else {
        (price * 0.999 * 100.).ceil() / 100.
    };
    submit_limit(a, id, symbol, side, qty, if price <= 0. { 0. } else { bound }, risk_reducing).await
}
/// IOC order at exactly `bound` (already rounded to cents). Bound 0 on a risk-reducing exit means a market order.
async fn submit_limit(a: &App, id: &str, symbol: &str, side: &str, qty: i64, bound: f64, risk_reducing: bool) -> Result<()> {
    if !risk_reducing && (val(a, "paused") == true || val(a, "stop_orders") == true) {
        return Err("New orders paused by operator".into());
    }
    if bound <= 0. && !risk_reducing {
        return Err("Missing limit price".into());
    }
    {
        let db = a.db.lock().unwrap();
        let inserted = db.execute(
            "INSERT OR IGNORE INTO intents VALUES(?1,?2,?3,?4,'submitting','{}')",
            params![id, symbol, side, qty],
        )?;
        if inserted == 0 {
            return Ok(());
        }
    }
    let body = if risk_reducing && bound <= 0. {
        json!({"symbol":symbol,"qty":qty.to_string(),"side":side,"type":"market","time_in_force":"day","client_order_id":id,"extended_hours":false})
    } else {
        json!({"symbol":symbol,"qty":qty.to_string(),"side":side,"type":"limit","limit_price":format!("{bound:.2}"),"time_in_force":"ioc","client_order_id":id,"extended_hours":false})
    };
    // Persist before POST. Never blindly retry POST: any ambiguity stays blocked for lookup/manual resolution.
    match a
        .api(reqwest::Method::POST, paper_url("/v2/orders")?, Some(body))
        .await
    {
        Ok(order) => {
            a.db.lock().unwrap().execute(
                "UPDATE intents SET status=?2,body=?3 WHERE id=?1",
                params![
                    id,
                    order["status"].as_str().unwrap_or("unknown"),
                    order.to_string()
                ],
            )?;
            Ok(())
        }
        Err(e) => {
            // A 4xx response is a definite rejection (nothing was placed); anything else may have reached the broker.
            let status = if e.to_string().contains("HTTP 4") { "rejected" } else { "uncertain" };
            a.db.lock()
                .unwrap()
                .execute("UPDATE intents SET status=?2 WHERE id=?1", params![id, status])?;
            Err(e)
        }
    }
}
fn portfolio(a: &App, s: &str) -> Value {
    a.db.lock().unwrap().query_row("SELECT body FROM portfolios WHERE strategy=?1",[s],|r|r.get::<_,String>(0)).ok().and_then(|v|serde_json::from_str(&v).ok()).unwrap_or(json!({"cash":a.cfg.capital,"positions":{},"realized":0.,"turnover":0.,"peak":a.cfg.capital,"drawdown":0.,"equity":a.cfg.capital}))
}
fn save_portfolio(a: &App, s: &str, p: &Value) -> Result<()> {
    a.db.lock().unwrap().execute("INSERT INTO portfolios VALUES(?1,?2) ON CONFLICT(strategy) DO UPDATE SET body=excluded.body",params![s,p.to_string()])?;
    Ok(())
}
fn shadow(
    a: &App,
    s: &str,
    date: &str,
    signals: &Value,
    prices: &Value,
    trade: bool,
) -> Result<()> {
    let mut pending_fills: Vec<(String, Value)> = vec![];
    let mut p = portfolio(a, s);
    let mut cash = num(&p["cash"]);
    let mut equity = cash + num(&p["receivable"]);
    for sym in &a.cfg.universe {
        equity += num(&p["positions"][sym]["qty"]) * num(&prices[sym]["p"])
    }
    let did = val(a, &format!("{s}-signal"));
    let rebalance = trade && did != date && (s != "benchmark" || did.is_null());
    if rebalance {
        for buy in [false, true] {
            for sym in &a.cfg.universe {
                let price = num(&prices[sym]["p"]);
                let held = num(&p["positions"][sym]["qty"]);
                let wanted = s == "benchmark" || signals[sym]["rule"] == true;
                if wanted != buy {
                    continue;
                }
                let qty = safe_qty(equity, cash, held, price, a.cfg.max_allocation, buy);
                if qty == 0 {
                    continue;
                }
                let fill = price * if buy { 1.001 } else { 0.999 };
                let old_cost = num(&p["positions"][sym]["cost"]);
                let new_qty = held + if buy { qty as f64 } else { -(qty as f64) };
                let cost = if buy {
                    (old_cost * held + fill * qty as f64) / new_qty
                } else {
                    old_cost
                };
                cash += if buy {
                    -fill * qty as f64
                } else {
                    fill * qty as f64
                };
                if !buy {
                    p["realized"] = json!(num(&p["realized"]) + (fill - old_cost) * qty as f64)
                }
                p["turnover"] = json!(num(&p["turnover"]) + price * qty as f64 / a.cfg.capital);
                p["positions"][sym] = json!({"qty":new_qty,"cost":cost,"price":price,"unrealized":(price-cost)*new_qty});
                let id = format!("{s}-{date}-{sym}");
                pending_fills.push((id,json!({"strategy":s,"symbol":sym,"side":if buy{"buy"}else{"sell"},"qty":qty,"price":fill,"time":Utc::now(),"source":"shadow: fresh IEX trade + 10bp each way"})));
            }
        }
    }
    p["cash"] = json!(cash);
    equity = cash + num(&p["receivable"]);
    for sym in &a.cfg.universe {
        let held = num(&p["positions"][sym]["qty"]);
        let price = num(&prices[sym]["p"]);
        equity += held * price;
        if held > 0. {
            p["positions"][sym]["price"] = json!(price);
            p["positions"][sym]["unrealized"] =
                json!((price - num(&p["positions"][sym]["cost"])) * held)
        }
    }
    p["equity"] = json!(equity);
    p["peak"] = json!(num(&p["peak"]).max(equity));
    p["drawdown"] = json!(num(&p["drawdown"]).min(equity / num(&p["peak"]) - 1.));
    // Portfolio and daily signal marker commit atomically: no duplicate shadow fill after restart.
    let mut db = a.db.lock().unwrap();
    let tx = db.transaction()?;
    for (id, fill) in pending_fills {
        tx.execute(
            "INSERT OR IGNORE INTO fills VALUES(?1,?2)",
            params![id, fill.to_string()],
        )?;
    }
    tx.execute("INSERT INTO portfolios VALUES(?1,?2) ON CONFLICT(strategy) DO UPDATE SET body=excluded.body",params![s,p.to_string()])?;
    if rebalance {
        tx.execute(
            "INSERT INTO kv VALUES(?1,?2) ON CONFLICT(k) DO UPDATE SET v=excluded.v",
            params![format!("{s}-signal"), json!(date).to_string()],
        )?;
    }
    tx.commit()?;
    Ok(())
}
fn apply_actions(a: &App, actions: &Value, today: &str) -> Result<()> {
    let fills = rows(a, "fills", 100000);
    for (kind, list) in actions
        .as_object()
        .ok_or("Invalid corporate action response")?
    {
        if kind != "cash_dividends" && list.as_array().is_some_and(|v| !v.is_empty()) {
            // Unsupported reorganizations/splits must never silently corrupt independent books.
            for e in list.as_array().unwrap() {
                let effective = e["ex_date"]
                    .as_str()
                    .or_else(|| e["effective_date"].as_str())
                    .or_else(|| e["process_date"].as_str())
                    .ok_or("Unknown corporate action date")?;
                if effective <= today
                    && effective
                        >= val(a, "baseline")["at"]
                            .as_str()
                            .unwrap_or("")
                            .get(..10)
                            .unwrap_or("")
                {
                    return Err("Non-cash corporate action: shadow books require explicit review; new orders blocked".into());
                }
            }
        }
    }
    for strategy in ["rule", "benchmark"] {
        let mut p = portfolio(a, strategy);
        if !p["dividends"].is_object() {
            p["dividends"] = json!({})
        }
        for e in actions["cash_dividends"]
            .as_array()
            .cloned()
            .unwrap_or_default()
        {
            let ex = e["ex_date"].as_str().ok_or("Missing dividend ex-date")?;
            let pay = e["payable_date"]
                .as_str()
                .ok_or("Missing dividend pay date")?;
            let id = e["id"].as_str().ok_or("Missing dividend ID")?;
            let symbol = e["symbol"].as_str().ok_or("Missing dividend symbol")?;
            if ex <= today && p["dividends"][id].is_null() {
                let held: f64 = fills
                    .iter()
                    .filter(|f| f["strategy"] == strategy && f["symbol"] == symbol)
                    .filter(|f| {
                        DateTime::parse_from_rfc3339(f["time"].as_str().unwrap_or(""))
                            .ok()
                            .is_some_and(|t| {
                                t.with_timezone(&chrono_tz::America::New_York)
                                    .date_naive()
                                    .to_string()
                                    .as_str()
                                    < ex
                            })
                    })
                    .map(|f| num(&f["qty"]) * if f["side"] == "buy" { 1. } else { -1. })
                    .sum();
                p["dividends"][id] =
                    json!({"amount":held.max(0.)*num(&e["rate"]),"paid":false,"payable":pay});
            }
            if ex <= today && pay <= today && p["dividends"][id]["paid"] != true {
                let amount = num(&p["dividends"][id]["amount"]);
                p["cash"] = json!(num(&p["cash"]) + amount);
                p["income"] = json!(num(&p["income"]) + amount);
                p["dividends"][id]["paid"] = json!(true);
            }
        }
        let receivable: f64 = p["dividends"]
            .as_object()
            .unwrap()
            .values()
            .filter(|v| v["paid"] != true)
            .map(|v| num(&v["amount"]))
            .sum();
        p["receivable"] = json!(receivable);
        save_portfolio(a, strategy, &p)?;
    }
    Ok(())
}
async fn corporate(a: &App, today: &str) -> Result<()> {
    if val(a, "corporate_checked") == today {
        return Ok(());
    }
    let baseline = val(a, "baseline");
    let start = baseline["at"]
        .as_str()
        .unwrap_or("")
        .get(..10)
        .ok_or("Missing baseline date")?;
    let end = (Utc::now() + chrono::Duration::days(90)).date_naive();
    let symbols = a.cfg.universe.join(",");
    let mut cursor = String::new();
    let mut actions = json!({});
    loop {
        let page=a.api(reqwest::Method::GET,format!("{DATA}/v1/corporate-actions?symbols={symbols}&start={start}&end={end}&limit=1000{cursor}"),None).await?;
        for (kind, list) in page["corporate_actions"]
            .as_object()
            .ok_or("Missing corporate actions")?
        {
            let mut old = actions[kind].as_array().cloned().unwrap_or_default();
            old.extend(list.as_array().cloned().unwrap_or_default());
            actions[kind] = json!(old);
        }
        if let Some(t) = page["next_page_token"].as_str() {
            cursor = format!("&page_token={t}")
        } else {
            break;
        }
    }
    apply_actions(a, &actions, today)?;
    put(a, "corporate_actions", &actions)?;
    put(a, "corporate_checked", &json!(today))?;
    Ok(())
}
fn fresh(prices: &Value, symbols: &[String], now: DateTime<Utc>, max_age: i64) -> Result<()> {
    for sym in symbols {
        let t =
            DateTime::parse_from_rfc3339(prices[sym]["t"].as_str().ok_or("Missing IEX trade")?)?;
        let age = (now - t.with_timezone(&Utc)).num_seconds();
        if age < 0 || age > max_age || num(&prices[sym]["p"]) <= 0. {
            return Err("Stale/missing IEX trade: new orders blocked".into());
        }
    }
    Ok(())
}
async fn tick(a: &App) -> Result<()> {
    let now = Utc::now();
    let cal = market_calendar(a, now)?;
    put(a, "calendar", &cal)?;
    if a.mode == "demo" {
        put(a, "updated", &json!(now))?;
        put(a, "error", &Value::Null)?;
        return Ok(());
    }
    reconcile(a).await?;
    corporate(
        a,
        &now.with_timezone(&chrono_tz::America::New_York)
            .date_naive()
            .to_string(),
    )
    .await?;
    if cal["open"] != true {
        put(a, "updated", &json!(now))?;
        put(a, "error", &Value::Null)?;
        return Ok(());
    }
    let clock = a.get("/v2/clock").await?;
    if clock["is_open"] != true {
        return Err("Calendar and broker clock disagree".into());
    }
    let slot = format!("{}-{}", cal["session"], cal["slot"]);
    if val(a, "checked_slot") == slot {
        return Ok(());
    }
    let paused = val(a, "paused") == true || val(a, "stop_orders") == true;
    let symbols = a.cfg.universe.join(",");
    let prices = a
        .api(
            reqwest::Method::GET,
            format!("{DATA}/v2/stocks/trades/latest?symbols={symbols}&feed=iex"),
            None,
        )
        .await?["trades"]
        .clone();
    fresh(&prices, &a.cfg.universe, Utc::now(), a.cfg.stale_seconds)?;
    put(
        a,
        "data",
        &json!({"source":"Alpaca","feed":"IEX — single exchange, not full market","prices":prices,"retrieved_at":now}),
    )?;
    let cutoff = cal["previous_session"].as_str().ok_or("Missing session")?;
    // Request completed daily bars only; all-adjusted features, raw current execution prices.
    let start = (now - chrono::Duration::days(100)).date_naive();
    let mut bars = json!({});
    let mut token = String::new();
    loop {
        let url=format!("{DATA}/v2/stocks/bars?symbols={symbols}&timeframe=1Day&start={start}&end={cutoff}T23:59:59Z&feed=iex&adjustment=all&limit=10000&sort=asc{token}");
        let page = a.api(reqwest::Method::GET, url, None).await?;
        for sym in &a.cfg.universe {
            let mut existing = bars[sym].as_array().cloned().unwrap_or_default();
            existing.extend(page["bars"][sym].as_array().cloned().unwrap_or_default());
            bars[sym] = json!(existing)
        }
        if let Some(t) = page["next_page_token"].as_str() {
            token = format!("&page_token={t}")
        } else {
            break;
        }
    }
    let inference = py(
        a,
        json!({"protocol":1,"action":"infer","bars":bars,"cutoff":cutoff,"session":cal["session"]}),
    )?;
    put(a, "signals", &inference)?;
    let signals = &inference["signals"];
    let outstanding: bool = {
        let db = a.db.lock().unwrap();
        let mut st = db.prepare("SELECT status FROM intents")?;
        let states = st.query_map([], |r| r.get::<_, String>(0))?;
        let answer = states.filter_map(|r| r.ok()).any(|s| !terminal(&s));
        answer
    };
    let account = val(a, "account");
    let positions = val(a, "positions");
    let mut cash = num(&account["cash"]);
    let equity = num(&account["equity"]);
    for sym in &a.cfg.universe {
        for strategy in ["ml", "rule", "benchmark"] {
            let book = portfolio(a, strategy);
            let held = if strategy == "ml" {
                positions
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|p| p["symbol"] == *sym)
                    .map(|p| num(&p["qty"]))
                    .unwrap_or(0.)
            } else {
                num(&book["positions"][sym]["qty"])
            };
            let wanted = strategy == "benchmark" || signals[sym][strategy] == true;
            let preview_qty = safe_qty(
                if strategy == "ml" {
                    equity
                } else {
                    num(&book["equity"])
                },
                if strategy == "ml" {
                    cash
                } else {
                    num(&book["cash"])
                },
                held,
                num(&prices[sym]["p"]),
                a.cfg.max_allocation,
                wanted,
            );
            let reason = if paused {
                "paused: no new orders"
            } else if outstanding && strategy == "ml" {
                "outstanding order: hold"
            } else {
                if val(a, &format!("{strategy}-signal")) == cutoff {
                    "hold: daily signal already processed"
                } else if strategy == "benchmark" {
                    "buy-and-hold: initial allocation only"
                } else if wanted && preview_qty == 0 {
                    "rejected proposal: cash/allocation limit or insufficient whole-share budget"
                } else if signals[sym][strategy] == true {
                    "propose allocation; whole-share cash and position limits apply"
                } else {
                    "below strategy threshold: hold cash or exit existing position"
                }
            };
            let id = format!("{strategy}-{}-{}-{sym}", cal["session"], cal["slot"]);
            a.db.lock().unwrap().execute("INSERT OR IGNORE INTO decisions VALUES(?1,?2,?3,?4,?5)",params![id,now.to_rfc3339(),strategy,sym,json!({"reason":reason,"cutoff":cutoff,"output":signals[sym],"model":inference["model_version"],"proposed_qty":preview_qty,"target_allocation":if wanted{a.cfg.max_allocation}else{0.}}).to_string()])?;
        }
    }
    fresh(&prices, &a.cfg.universe, Utc::now(), a.cfg.stale_seconds)?;
    if Utc::now()
        >= DateTime::parse_from_rfc3339(cal["close_at"].as_str().ok_or("Missing market close")?)?
            .with_timezone(&Utc)
    {
        return Err("Market closed during analysis; no orders submitted".into());
    }
    if !paused && !outstanding && val(a, "ml-signal") != cutoff {
        for buy in [false, true] {
            for sym in &a.cfg.universe {
                let wanted = signals[sym]["ml"] == true;
                if wanted != buy {
                    continue;
                }
                let held = positions
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|p| p["symbol"] == *sym)
                    .map(|p| num(&p["qty"]))
                    .unwrap_or(0.);
                let price = num(&prices[sym]["p"]);
                let qty = safe_qty(equity, cash, held, price, a.cfg.max_allocation, buy);
                if qty > 0 {
                    let id = format!("lab-{cutoff}-{sym}-{}", if buy { "b" } else { "s" });
                    submit(a, &id, sym, if buy { "buy" } else { "sell" }, qty, price).await?;
                    if buy {
                        cash -= qty as f64 * price * 1.002
                    }
                }
            }
        }
        put(a, "ml-signal", &json!(cutoff))?;
    }
    shadow(
        a,
        "rule",
        cutoff,
        signals,
        &prices,
        !paused && val(a, "paused") != true && val(a, "stop_orders") != true,
    )?;
    shadow(
        a,
        "benchmark",
        cutoff,
        signals,
        &prices,
        !paused && val(a, "paused") != true && val(a, "stop_orders") != true,
    )?;
    for s in ["ml", "rule", "benchmark"] {
        let mut p = if s == "ml" {
            json!({"strategy":s,"time":now,"equity":equity,"cash":num(&account["cash"]),"positions":positions,"return_pct":100.*(equity/a.cfg.capital-1.)})
        } else {
            portfolio(a, s)
        };
        p["strategy"] = json!(s);
        p["time"] = json!(now);
        a.db.lock().unwrap().execute(
            "INSERT INTO snapshots(time,strategy,body) VALUES(?1,?2,?3)",
            params![now.to_rfc3339(), s, p.to_string()],
        )?;
    }
    put(a, "checked_slot", &json!(slot))?;
    put(a, "updated", &json!(now))?;
    put(a, "error", &Value::Null)?;
    Ok(())
}
/// /api/status is polled every few seconds per tab: send only the order fields the dashboard shows, not Alpaca's
/// whole order object (~1KB each).
fn slim_orders(rows: Vec<Value>) -> Vec<Value> {
    const KEEP: [&str; 10] = ["client_order_id", "symbol", "side", "qty", "status", "created_at", "time", "filled_qty", "filled_avg_price", "limit_price"];
    rows.into_iter().map(|o| Value::Object(KEEP.iter().filter_map(|k| o.get(*k).map(|v| (k.to_string(), v.clone()))).collect())).collect()
}
/// Decisions without their feature vectors (the dashboard explains scores from `signals`, which keeps them).
fn slim_decisions(mut rows: Vec<Value>) -> Vec<Value> {
    for d in &mut rows {
        if let Some(o) = d.get_mut("output").and_then(Value::as_object_mut) {
            o.remove("features");
        }
    }
    rows
}
fn rows(a: &App, table: &str, limit: usize) -> Vec<Value> {
    let db = a.db.lock().unwrap();
    let sql = match table {
        "decisions" => format!(
            "SELECT body,time,strategy,symbol FROM decisions ORDER BY time DESC LIMIT {limit}"
        ),
        "intents" => format!(
            "SELECT body,id,symbol,side,qty,status FROM intents ORDER BY rowid DESC LIMIT {limit}"
        ),
        _ => format!("SELECT body FROM {table} ORDER BY rowid DESC LIMIT {limit}"),
    };
    let mut st = db.prepare(&sql).unwrap();
    st.query_map([], |r| {
        let b: String = r.get(0)?;
        let mut v: Value = serde_json::from_str(&b).unwrap_or(json!({}));
        if table == "decisions" {
            v["time"] = json!(r.get::<_, String>(1)?);
            v["strategy"] = json!(r.get::<_, String>(2)?);
            v["symbol"] = json!(r.get::<_, String>(3)?)
        }
        if table == "intents" {
            v["client_order_id"] = json!(r.get::<_, String>(1)?);
            v["symbol"] = json!(r.get::<_, String>(2)?);
            v["side"] = json!(r.get::<_, String>(3)?);
            v["qty"] = json!(r.get::<_, i64>(4)?);
            v["status"] = json!(r.get::<_, String>(5)?);
        }
        Ok(v)
    })
    .unwrap()
    .filter_map(|r| r.ok())
    .collect()
}
fn ml_metrics(a: &App, ac: &Value) -> Value {
    let mut fills = rows(a, "fills", 100000);
    fills.retain(|f| f["strategy"] == "ml");
    fills.sort_by_key(|f| f["time"].as_str().unwrap_or("").to_string());
    let mut book = std::collections::HashMap::<String, (f64, f64)>::new();
    let mut realized = 0.;
    let mut turnover = 0.;
    for f in fills {
        let sym = f["symbol"].as_str().unwrap_or("").to_string();
        let qty = num(&f["qty"]);
        let price = num(&f["price"]);
        turnover += qty * price / a.cfg.capital;
        let (held, cost) = book.entry(sym).or_insert((0., 0.));
        if f["side"] == "buy" {
            *cost = (*held * *cost + qty * price) / (*held + qty);
            *held += qty;
        } else {
            realized += qty * (price - *cost);
            *held -= qty;
        }
    }
    let mut curve = rows(a, "snapshots", 100000);
    curve.retain(|v| v["strategy"] == "ml");
    curve.reverse();
    let mut peak = a.cfg.capital;
    let mut dd: f64 = 0.;
    for v in curve {
        let e = num(&v["equity"]);
        peak = peak.max(e);
        dd = dd.min(e / peak - 1.);
    }
    let e = num(&ac["equity"]);
    if e > 0. {
        peak = peak.max(e);
        dd = dd.min(e / peak - 1.);
    }
    json!({"equity":e,"last_equity":num(&ac["last_equity"]),"cash":num(&ac["cash"]),"positions":val(a,"positions"),"realized":realized,"income":val(a,"broker_income"),"turnover":turnover,"drawdown":dd,"peak":peak})
}
async fn status(State(a): State<App>) -> Json<Value> {
    let model = std::fs::read_to_string(if a.mode == "day" { "models/day-active.json" } else { "models/active.json" })
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok());
    let ml = if a.mode == "demo" {
        portfolio(&a, "ml")
    } else {
        let ac = val(&a, "account");
        ml_metrics(&a, &ac)
    };
    Json(
        json!({"mode":a.mode,"paper_only":true,"paused":val(&a,"paused"),"stop_orders":val(&a,"stop_orders"),"calendar":val(&a,"calendar"),"updated":val(&a,"updated"),"error":val(&a,"error"),"data":val(&a,"data"),"stream":a.feed.status(Utc::now()),"portfolios":if a.mode == "day" {
            let mut books = json!({"ml":ml,"benchmark":val(&a,"benchmark")});
            for name in day::shadow_names(&a) { books[&name] = val(&a, &format!("book:{name}")); }
            books
        } else { json!({"ml":ml,"rule":portfolio(&a,"rule"),"benchmark":portfolio(&a,"benchmark")}) },"books_meta":if a.mode == "day" { day::books_meta(&a) } else { json!([]) },"capital":a.cfg.capital,"orders":slim_orders(rows(&a,"intents",100)),"fills":rows(&a,"fills",100),"decisions":slim_decisions(rows(&a,"decisions",100)),"events":rows(&a,"events",30),"signals":val(&a,"signals"),"universe_today":val(&a,"universe_today"),"model":model}),
    )
}
// Dashboard market data. Read-only and separate from trading: failures here never touch kv "error".
async fn market_get(a: &App, url: String, ttl: u64) -> Result<Value> {
    if let Some((t, v)) = a.cache.lock().unwrap().get(&url) {
        if t.elapsed().as_secs() < ttl {
            return Ok(v.clone());
        }
    }
    let v = a.api(reqwest::Method::GET, url.clone(), None).await?;
    let mut cache = a.cache.lock().unwrap();
    // Bars pages can be large and URLs carry dates (new keys every day): drop stale entries early, and never let
    // the cache grow past a few hundred responses on a small machine.
    if cache.len() > 100 {
        cache.retain(|_, (t, _)| t.elapsed().as_secs() < 600);
        if cache.len() > 300 {
            cache.clear();
        }
    }
    cache.insert(url, (Instant::now(), v.clone()));
    Ok(v)
}
fn bars_url(symbol: &str, tf: &str, start: NaiveDate, end: NaiveDate, token: &str) -> String {
    format!("{DATA}/v2/stocks/{symbol}/bars?timeframe={tf}&start={start}&end={end}T23:59:59Z&feed=iex&adjustment=split&limit=10000&sort=asc{token}")
}
fn bars_params(a: &App, q: &HashMap<String, String>) -> Option<(String, String, NaiveDate, NaiveDate)> {
    let symbol = q.get("symbol")?.to_string();
    let tf = q.get("tf")?.to_string();
    let start = NaiveDate::parse_from_str(q.get("start")?, "%Y-%m-%d").ok()?;
    let end = NaiveDate::parse_from_str(q.get("end")?, "%Y-%m-%d").ok()?;
    let max_days = match tf.as_str() {
        "5Min" | "30Min" => 14,
        "1Day" => 800,
        _ => return None,
    };
    if !a.cfg.universe.contains(&symbol) || end < start || (end - start).num_days() > max_days {
        return None;
    }
    Some((symbol, tf, start, end))
}
async fn market_bars(State(a): State<App>, Query(q): Query<HashMap<String, String>>) -> std::result::Result<Json<Value>, StatusCode> {
    if a.mode == "demo" {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    let (symbol, tf, start, end) = bars_params(&a, &q).ok_or(StatusCode::BAD_REQUEST)?;
    let ttl = if tf == "1Day" { 600 } else { 20 };
    let mut out: Vec<Value> = Vec::new();
    let mut token = String::new();
    for _ in 0..10 {
        let page = market_get(&a, bars_url(&symbol, &tf, start, end, &token), ttl)
            .await
            .map_err(|_| StatusCode::BAD_GATEWAY)?;
        out.extend(page["bars"].as_array().cloned().unwrap_or_default());
        match page["next_page_token"].as_str() {
            Some(t) => token = format!("&page_token={t}"),
            None => break,
        }
    }
    Ok(Json(json!({"symbol":symbol,"tf":tf,"bars":out})))
}
async fn market_quotes(State(a): State<App>) -> std::result::Result<Json<Value>, StatusCode> {
    if a.mode == "demo" {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    let symbols = if a.mode == "day" { day::working_set(&a) } else { a.cfg.universe.clone() }.join(",");
    market_get(&a, format!("{DATA}/v2/stocks/snapshots?symbols={symbols}&feed=iex"), 3)
        .await
        .map(Json)
        .map_err(|_| StatusCode::BAD_GATEWAY)
}
/// Live trading costs for python/checkup.py: every real (ml) fill, older ones without cost fields included, and
/// every execution record (requested vs filled per order, for partial and unfilled rates).
async fn trade_costs(State(a): State<App>) -> Json<Value> {
    let mut fills = rows(&a, "fills", 100000);
    fills.retain(|f| f["strategy"] == "ml");
    Json(json!({"fills":fills,"executions":rows(&a,"executions",100000)}))
}
async fn equity_history(State(a): State<App>, Query(q): Query<HashMap<String, String>>) -> Json<Value> {
    // Optional ?days=N limits the history so the dashboard only downloads the range it shows.
    let days = q.get("days").and_then(|d| d.parse::<i64>().ok()).map(|d| d.clamp(1, 3650));
    let since = days.map(|d| (Utc::now() - chrono::Duration::days(d)).to_rfc3339()).unwrap_or_default();
    // Every book writes a point a minute; longer ranges get one point per book per 5 or 15 minutes, so a long
    // history neither balloons memory nor holds the trading loop's DB lock for long.
    let every = equity_step(days);
    let rows: Vec<(String, String, String)> = {
        let db = a.db.lock().unwrap();
        let Ok(mut st) = db.prepare("SELECT time,strategy,body FROM snapshots WHERE time >= ?1 ORDER BY time ASC") else {
            return Json(json!({"capital":a.cfg.capital,"points":[]}));
        };
        let mut seen: HashMap<String, String> = HashMap::new();
        let mut last: HashMap<String, (String, String)> = HashMap::new();
        let mut out = vec![];
        if let Ok(it) = st.query_map([since], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))) {
            for (t, s, body) in it.flatten() {
                let bucket = equity_bucket(&t, every);
                if seen.get(&s) != Some(&bucket) {
                    seen.insert(s.clone(), bucket);
                    out.push((t.clone(), s.clone(), body.clone()));
                    last.remove(&s);
                } else {
                    last.insert(s, (t, body));
                }
            }
        }
        // Always end each book on its newest point.
        out.extend(last.into_iter().map(|(s, (t, body))| (t, s, body)));
        out
    };
    let points: Vec<Value> = rows
        .into_iter()
        .map(|(t, s, body)| {
            let v: Value = serde_json::from_str(&body).unwrap_or(json!({}));
            json!({"t":t,"s":s,"e":num(&v["equity"])})
        })
        .collect();
    Json(json!({"capital":a.cfg.capital,"points":points}))
}
/// Minutes per kept equity point for a `days` range: every point for a day or two, then 5 and 15 minutes.
fn equity_step(days: Option<i64>) -> u32 {
    match days {
        Some(d) if d <= 2 => 1,
        Some(d) if d <= 8 => 5,
        _ => 15,
    }
}
/// Bucket of an RFC 3339 time ("YYYY-MM-DDTHH:MM…") at `every` minutes; unparseable times keep their own bucket.
fn equity_bucket(t: &str, every: u32) -> String {
    match (t.get(..13), t.get(14..16).and_then(|m| m.parse::<u32>().ok())) {
        (Some(hour), Some(m)) => format!("{hour}:{}", m / every.max(1)),
        _ => t.to_string(),
    }
}
async fn control(State(a): State<App>, headers: HeaderMap, Json(body): Json<Value>) -> StatusCode {
    if headers.get("x-lab-token").and_then(|v| v.to_str().ok()) != Some(&a.token) {
        return StatusCode::UNAUTHORIZED;
    }
    if let Some(origin) = headers.get("origin") {
        if origin.to_str().ok() != Some("http://127.0.0.1:8080") {
            return StatusCode::FORBIDDEN;
        }
    }
    match body["action"].as_str() {
        Some("pause") => {
            let _ = put(&a, "paused", &json!(true));
        }
        Some("resume") => {
            let _ = put(&a, "paused", &json!(false));
        }
        Some("stop") => {
            let _ = put(&a, "stop_orders", &json!(true));
        }
        Some("enable") => {
            let _ = put(&a, "stop_orders", &json!(false));
        }
        _ => return StatusCode::BAD_REQUEST,
    }
    event(
        &a,
        "Operator updated new-order controls; existing orders and holdings unchanged",
    );
    StatusCode::NO_CONTENT
}
fn demo(a: &App) -> Result<()> {
    if !val(a, "demo_seeded").is_null() {
        return Ok(());
    }
    for (s, value) in [("ml", 10128.), ("rule", 9945.), ("benchmark", 10082.)] {
        let p = json!({"equity":value,"cash":6100.,"realized":12.,"turnover":0.39,"drawdown":-0.012,"positions":{"SPY":{"qty":4,"cost":600.,"price":606.,"unrealized":24.},"QQQ":{"qty":3,"cost":520.,"price":523.,"unrealized":9.}}});
        save_portfolio(a, s, &p)?;
        for i in 0..40 {
            a.db.lock().unwrap().execute("INSERT INTO snapshots(time,strategy,body) VALUES(?1,?2,?3)",params![(Utc::now()-chrono::Duration::days(40-i)).to_rfc3339(),s,json!({"strategy":s,"equity":10000.+(value-10000.)*(i as f64/39.)+(i as f64*0.8).sin()*45.}).to_string()])?;
        }
    }
    for i in 0..8 {
        a.db.lock().unwrap().execute("INSERT INTO decisions VALUES(?1,?2,'ml','SPY',?3)",params![format!("fixture-{i}"),Utc::now().to_rfc3339(),json!({"reason":"Synthetic preview: hold — daily signal unchanged","output":{"score":0.0004,"features":{"momentum_20d":0.012}},"cutoff":"fixture"}).to_string()])?;
    }
    put(
        a,
        "data",
        &json!({"source":"Synthetic fixtures — never real performance","feed":"DEMO","retrieved_at":Utc::now()}),
    )?;
    put(a, "demo_seeded", &json!(true))?;
    Ok(())
}
#[tokio::main]
async fn main() -> Result<()> {
    dotenvy::dotenv().ok();
    let requested = std::env::args().nth(1).unwrap_or("demo".into());
    if requested == "check-crypto" {
        return crypto::check().await;
    }
    let checking = requested == "check" || requested == "check-day";
    let mode = if requested == "check" {
        "paper".to_string()
    } else if requested == "check-day" {
        "day".to_string()
    } else {
        requested
    };
    if !["demo", "paper", "day"].contains(&mode.as_str()) {
        return Err("Usage: cargo run -- demo|paper|day".into());
    }
    let config_file = if mode == "day" { "day.toml" } else { "config.toml" };
    let cfg: Config = toml::from_str(&std::fs::read_to_string(config_file)?)?;
    let symbols_ok = !cfg.universe.is_empty()
        && cfg.universe.iter().all(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_uppercase()));
    if mode == "day" {
        if cfg.capital < 25000.
            || cfg.max_allocation <= 0.
            || cfg.max_allocation > 0.2
            || cfg.max_positions == 0
            || cfg.max_positions as f64 * cfg.max_allocation > 1.
            || cfg.universe.len() > if cfg.scanner.is_some() { 2000 } else { 40 }
            || cfg.stop_loss_pct.is_some_and(|x| !(x > 0. && x < 0.5))
            || !symbols_ok
        {
            return Err("Invalid day-trading universe/budget/allocation".into());
        }
    } else if cfg.capital != 10000.
        || cfg.max_allocation <= 0.
        || cfg.max_allocation > 0.2
        || cfg.universe.is_empty()
        || cfg.universe.len() > 5
        || cfg
            .universe
            .iter()
            .any(|s| !s.chars().all(|c| c.is_ascii_uppercase()))
    {
        return Err("Invalid universe/budget/allocation".into());
    }
    std::fs::create_dir_all("data")?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(format!("data/{mode}.lock"))?;
    lock.try_lock_exclusive()
        .map_err(|_| "A scheduler for this mode is already running")?;
    let db = Connection::open(format!("data/{mode}.sqlite"))?;
    db_init(&db)?;
    let token = std::env::var("LAB_CONTROL_TOKEN")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            std::fs::read_to_string("data/control-token")
                .unwrap_or_else(|_| uuid::Uuid::new_v4().to_string())
        });
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open("data/control-token")?;
        f.write_all(token.as_bytes())?;
    }
    let a = App {
        db: Arc::new(Mutex::new(db)),
        cfg,
        mode: mode.clone(),
        token,
        client: http_client()?,
        cache: Arc::new(Mutex::new(HashMap::new())),
        keys: None,
        feed: Default::default(),
    };
    let settings = json!({"universe":a.cfg.universe,"capital":a.cfg.capital,"max_allocation":a.cfg.max_allocation});
    let previous = val(&a, "settings");
    if !previous.is_null() && previous != settings {
        // The day bot is flat every night, so its universe/sizing may change between sessions;
        // the daily experiment keeps its settings frozen for a clean comparison.
        if a.mode != "day" {
            return Err(
                "Experiment settings changed; use a new clean experiment directory/account".into(),
            );
        }
        event(&a, "Day-mode settings changed since last start");
    }
    put(&a, "settings", &settings)?;
    if checking {
        reconcile(&a).await?;
        let ac = val(&a, "account");
        println!(
            "Paper account verified: equity ${:.2}, cash ${:.2}; no orders submitted",
            num(&ac["equity"]),
            num(&ac["cash"])
        );
        return Ok(());
    }
    if mode == "demo" {
        demo(&a)?
    }
    // LAB_BIND lets a container listen on its private network (e.g. "[::]:8080" on Fly).
    let bind = std::env::var("LAB_BIND")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "127.0.0.1:8080".into());
    let listener = tokio::net::TcpListener::bind(&bind).await?;
    let pid_path = format!("data/{mode}.pid");
    std::fs::write(&pid_path, std::process::id().to_string())?;
    let _pid_guard = PidGuard(pid_path);
    if mode == "day" {
        if let (Ok(k), Ok(sec)) = (std::env::var("APCA_API_KEY_ID"), std::env::var("APCA_API_SECRET_KEY")) {
            stream::spawn(a.feed.clone(), a.cfg.universe.clone(), (k, sec));
            // Simulated retail wholesaler (MARKET MAKING → US STOCKS) on the same stream's ticks; no orders.
            wholesale::start(a.feed.clone(), a.cfg.universe.iter().take(stream::MAX_SYMBOLS).cloned().collect());
            // Simulated retail options wholesaler (MARKET MAKING → OPTIONS): indicative option quotes, ≤ 15 req/min of
            // the shared key, spot read from the same stream; no orders, isolated from the trading loop.
            options_wholesale::start(a.feed.clone());
        }
    }
    let worker = a.clone();
    tokio::spawn(async move {
        loop {
            // Each tick runs as its own task: a panic is reported like any other error instead of silently ending
            // the trading loop (which would also skip the 15:50 flatten).
            let w = worker.clone();
            let result = match tokio::spawn(async move { if w.mode == "day" { day::tick(&w).await } else { tick(&w).await } }).await {
                Ok(r) => r,
                Err(e) => {
                    // A panic while holding the DB lock poisons it; SQLite itself stays consistent, so carry on.
                    worker.db.clear_poison();
                    Err(format!("Tick panicked: {e}").into())
                }
            };
            if let Err(e) = result {
                let message = e.to_string();
                if val(&worker, "error") != message {
                    event(&worker, &message);
                }
                let _ = put(&worker, "error", &json!(message));
            }
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        }
    });
    // Thin old equity history every 6 hours (off the async workers; the delete is small after the first run).
    let thin = a.db.clone();
    tokio::spawn(async move {
        loop {
            let db = thin.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let c = db.lock().unwrap_or_else(|e| e.into_inner());
                thin_snapshots(&c, Utc::now(), SNAPSHOT_KEEP_DAYS)
            }).await;
            tokio::time::sleep(std::time::Duration::from_secs(6 * 3600)).await;
        }
    });
    // The crypto bot runs alongside the day bot in the same process when crypto.toml and its keys are present.
    let crypto_routes = if mode == "day" { crypto::start().await? } else { None };
    let mut router = Router::new()
        .route("/api/status", get(status))
        .route("/api/control", post(control))
        .route("/api/bars", get(market_bars))
        .route("/api/quotes", get(market_quotes))
        .route("/api/equity", get(equity_history))
        .route("/api/costs", get(trade_costs))
        .with_state(a);
    if let Some(routes) = crypto_routes {
        router = router.nest("/api/crypto", routes);
    }
    // Market-making data recorder (public crypto order books), when mm.toml is present and enabled.
    if mode == "day" || mode == "demo" {
        router = router.nest("/api/mm", mm::start().unwrap_or_else(mm::disabled));
    } else {
        router = router.nest("/api/mm", mm::disabled());
    }
    let router = router
        .route_service("/aux", ServeFile::new("dashboard/dist/aux.html"))
        .fallback_service(ServeDir::new("dashboard/dist"))
        // gzip for browsers that ask: /api/status is ~130KB of JSON every few seconds per tab, and Fly bills egress.
        .layer(CompressionLayer::new().gzip(true));
    println!(
        "Paper Lab ({mode}) listening on {bind}, open http://127.0.0.1:8080 — control token stored in data/control-token"
    );
    axum::serve(listener, router)
        .with_graceful_shutdown(async {
            tokio::signal::ctrl_c().await.ok();
        })
        .await?;
    drop(lock);
    Ok(())
}
#[cfg(test)]
mod tests {
    #[test]
    fn thin_snapshots_keeps_recent_minutes_and_hourly_history() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE snapshots(id INTEGER PRIMARY KEY,time TEXT,strategy TEXT,body TEXT);").unwrap();
        let now = chrono::DateTime::parse_from_rfc3339("2026-10-13T12:00:00+00:00").unwrap().with_timezone(&chrono::Utc);
        for (days, s) in [(100, "ml"), (100, "random"), (1, "ml")] {
            for m in 0..120 {
                let t = now - chrono::Duration::days(days) + chrono::Duration::minutes(m);
                c.execute("INSERT INTO snapshots(time,strategy,body) VALUES(?1,?2,'{}')", rusqlite::params![t.to_rfc3339(), s]).unwrap();
            }
        }
        let removed = super::thin_snapshots(&c, now, 90).unwrap();
        let n = |q: &str| c.query_row(q, [], |r| r.get::<_, i64>(0)).unwrap();
        // 2 old hours x 2 books keep one point each; the recent day keeps all 120 minutes.
        assert_eq!(removed, 2 * 120 - 4);
        assert_eq!(n("SELECT COUNT(*) FROM snapshots"), 4 + 120);
        // Each kept old point is the last one in its hour.
        assert_eq!(n("SELECT COUNT(*) FROM snapshots WHERE strategy='ml' AND time LIKE '2026-07-05T12:59%'"), 1);
        assert_eq!(super::thin_snapshots(&c, now, 90).unwrap(), 0, "idempotent");
    }

    use super::*;
    #[test]
    fn status_rows_are_slimmed_for_the_dashboard() {
        let o = slim_orders(vec![json!({"client_order_id":"day-1-x","symbol":"NVDA","side":"sell","qty":44,"status":"filled","created_at":"t",
            "asset_id":"a","legs":null,"hwm":null,"filled_avg_price":"225.08"})]);
        assert_eq!(o[0], json!({"client_order_id":"day-1-x","symbol":"NVDA","side":"sell","qty":44,"status":"filled","created_at":"t","filled_avg_price":"225.08"}));
        let d = slim_decisions(vec![json!({"action":"SELL","output":{"score":1e-5,"bar_minute":130,"features":{"gap":-0.01}},"slot":"11:45"})]);
        assert_eq!(d[0], json!({"action":"SELL","output":{"score":1e-5,"bar_minute":130},"slot":"11:45"}));
    }
    #[test]
    fn equity_buckets() {
        assert_eq!(equity_step(Some(2)), 1);
        assert_eq!(equity_step(Some(8)), 5);
        assert_eq!((equity_step(Some(32)), equity_step(None)), (15, 15));
        let t = "2026-10-13T14:31:05.1+00:00";
        assert_eq!(equity_bucket(t, 15), equity_bucket("2026-10-13T14:44:59+00:00", 15));
        assert_ne!(equity_bucket(t, 15), equity_bucket("2026-10-13T14:45:00+00:00", 15));
        assert_ne!(equity_bucket(t, 1), equity_bucket("2026-10-13T14:32:00+00:00", 1));
        assert_eq!(equity_bucket("bad", 15), "bad");
    }
    #[tokio::test]
    async fn equity_history_thins_long_ranges_and_keeps_the_newest_point() {
        let a = app_for(Connection::open_in_memory().unwrap());
        let now = Utc::now();
        {
            let db = a.db.lock().unwrap();
            for i in 0..120i64 {
                let t = (now - chrono::Duration::minutes(120 - i)).to_rfc3339();
                for s in ["ml", "random"] {
                    db.execute("INSERT INTO snapshots(time,strategy,body) VALUES(?1,?2,?3)", params![t, s, json!({"equity": 100000 + i}).to_string()]).unwrap();
                }
            }
        }
        let get = |days: Option<&str>| {
            let q: HashMap<String, String> = days.map(|d| HashMap::from([("days".to_string(), d.to_string())])).unwrap_or_default();
            equity_history(State(a.clone()), Query(q))
        };
        let full = get(Some("1")).await.0["points"].as_array().unwrap().len();
        assert_eq!(full, 240);
        let thin = get(None).await.0;
        let pts = thin["points"].as_array().unwrap();
        assert!(pts.len() <= 2 * 10 && pts.len() >= 2 * 8, "{} points", pts.len());
        for s in ["ml", "random"] {
            let mine: Vec<&Value> = pts.iter().filter(|p| p["s"] == s).collect();
            assert_eq!(mine.last().unwrap()["e"], 100119.0, "{s} ends on its newest point");
            assert!(mine.windows(2).all(|w| w[0]["t"].as_str() < w[1]["t"].as_str()), "{s} stays in time order");
        }
    }
    #[test]
    fn endpoints() {
        assert_eq!(
            paper_url("/v2/orders").unwrap(),
            "https://paper-api.alpaca.markets/v2/orders"
        );
        assert!(paper_url("https://api.alpaca.markets/v2/orders").is_err());
        assert!(paper_url("/v2/../orders").is_err());
    }
    #[test]
    fn bars_params_validate() {
        let a = app_for(Connection::open_in_memory().unwrap());
        let q = |s: &str, tf: &str, from: &str, to: &str| {
            HashMap::from([("symbol".to_string(), s.to_string()), ("tf".to_string(), tf.to_string()), ("start".to_string(), from.to_string()), ("end".to_string(), to.to_string())])
        };
        assert!(bars_params(&a, &q("SPY", "5Min", "2026-10-12", "2026-10-12")).is_some());
        assert!(bars_params(&a, &q("SPY", "1Day", "2025-10-01", "2026-10-12")).is_some());
        assert!(bars_params(&a, &q("AAPL", "1Day", "2026-01-01", "2026-10-12")).is_none());
        assert!(bars_params(&a, &q("SPY", "1Min", "2026-10-12", "2026-10-12")).is_none());
        assert!(bars_params(&a, &q("SPY", "5Min", "2026-09-01", "2026-10-12")).is_none());
        assert!(bars_params(&a, &q("SPY", "1Day", "2026-10-12", "2026-10-01")).is_none());
        assert!(bars_params(&a, &q("SPY&x=1", "1Day", "2026-10-01", "2026-10-12")).is_none());
    }
    #[test]
    fn limits() {
        assert_eq!(safe_qty(10000., 100., 0., 500., 0.2, true), 0);
        assert_eq!(safe_qty(10000., 10000., 0., 500., 0.2, true), 3);
        assert_eq!(safe_qty(10000., 0., 3., 500., 0.2, false), 3);
    }
    #[test]
    fn partial_is_pending() {
        assert!(!terminal("partially_filled"));
        assert!(!terminal("uncertain"));
        assert!(terminal("rejected"));
    }
    #[test]
    fn durable_intents() {
        let c = Connection::open_in_memory().unwrap();
        db_init(&c).unwrap();
        for _ in 0..2 {
            c.execute(
                "INSERT OR IGNORE INTO intents VALUES('same','SPY','buy',1,'uncertain','{}')",
                [],
            )
            .unwrap();
        }
        assert_eq!(
            c.query_row("SELECT count(*) FROM intents", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
    }
    pub(crate) fn app_for(c: Connection) -> App {
        db_init(&c).unwrap();
        App {
            db: Arc::new(Mutex::new(c)),
            cfg: Config {
                universe: vec!["SPY".into()],
                capital: 10000.,
                max_allocation: 0.2,
                stale_seconds: 180,
                python: ".venv/bin/python".into(),
                max_positions: 0,
                scanner: None,
                model_script: None,
                allow_short: false,
                challengers: vec![],
                stop_loss_pct: None,
                retrain_script: None,
                books: Default::default(),
            },
            mode: "paper".into(),
            token: "test-token".into(),
            client: reqwest::Client::new(),
            cache: Arc::new(Mutex::new(HashMap::new())),
            keys: None,
            feed: Default::default(),
        }
    }
    #[test]
    fn live_fill_finds_its_execution() {
        let c = Connection::open_in_memory().unwrap();
        db_init(&c).unwrap();
        c.execute("INSERT INTO intents VALUES('day-s-AAPL-r1','AAPL','buy',40,'filled',?1)", [json!({"id":"alp-2"}).to_string()]).unwrap();
        let exec = json!({"id":"day-s-AAPL","requested":100,"filled":100,"attempts":2,"market":false,"orders":[
            {"id":"day-s-AAPL","attempt":0,"px":100.,"mid":100.,"limit":100.08,"submitted":"2026-10-14T14:00:00Z"},
            {"id":"day-s-AAPL-r1","attempt":1,"px":100.1,"mid":null,"limit":100.31,"submitted":"2026-10-14T14:00:03Z"}]});
        c.execute("INSERT INTO executions VALUES('day-s-AAPL',?1)", [exec.to_string()]).unwrap();
        let f = fill_exec(&c, "alp-2", "2026-10-14T14:00:03.5Z");
        assert_eq!((f["expected"].clone(), f["limit"].clone(), f["latency_ms"].clone()), (json!(100.), json!(100.31), json!(500)));
        assert!(fill_exec(&c, "unknown", "2026-10-14T14:00:00Z").is_null());
        assert!(fill_exec(&c, "", "2026-10-14T14:00:00Z").is_null());
    }
    #[test]
    fn restart_retains_ambiguous_intent() {
        let path = std::env::temp_dir().join(format!("lab-test-{}.sqlite", uuid::Uuid::new_v4()));
        {
            let c = Connection::open(&path).unwrap();
            db_init(&c).unwrap();
            c.execute(
                "INSERT INTO intents VALUES('lab-day-SPY-b','SPY','buy',2,'uncertain','{}')",
                [],
            )
            .unwrap();
        }
        {
            let c = Connection::open(&path).unwrap();
            assert_eq!(c.execute("INSERT OR IGNORE INTO intents VALUES('lab-day-SPY-b','SPY','buy',2,'submitting','{}')",[]).unwrap(),0);
            assert_eq!(
                c.query_row("SELECT status FROM intents", [], |r| r.get::<_, String>(0))
                    .unwrap(),
                "uncertain"
            );
        }
        let _ = std::fs::remove_file(path);
    }
    #[test]
    fn shadow_restart_signal_atomic() {
        let a = app_for(Connection::open_in_memory().unwrap());
        let prices = json!({"SPY":{"p":500.}});
        let signals = json!({"SPY":{"rule":true}});
        shadow(&a, "rule", "2026-10-09", &signals, &prices, true).unwrap();
        let first = portfolio(&a, "rule");
        shadow(&a, "rule", "2026-10-09", &signals, &prices, true).unwrap();
        assert_eq!(first, portfolio(&a, "rule"));
        assert_eq!(rows(&a, "fills", 100).len(), 1);
        assert!(num(&first["cash"]) >= 0.);
        assert!(num(&first["positions"]["SPY"]["qty"]) * 500. <= 2000.);
    }
    #[test]
    fn dividend_once_and_cash_on_payable() {
        let a = app_for(Connection::open_in_memory().unwrap());
        put(&a, "baseline", &json!({"at":"2026-10-01T12:00:00Z"})).unwrap();
        a.db.lock().unwrap().execute("INSERT INTO fills VALUES('fixture',?1)",[json!({"strategy":"rule","symbol":"SPY","side":"buy","qty":3,"price":500,"time":"2026-10-02T14:00:00Z"}).to_string()]).unwrap();
        let actions = json!({"cash_dividends":[{"id":"d1","symbol":"SPY","rate":2.,"ex_date":"2026-10-05","payable_date":"2026-10-08"}]});
        apply_actions(&a, &actions, "2026-10-05").unwrap();
        assert_eq!(num(&portfolio(&a, "rule")["receivable"]), 6.);
        assert_eq!(num(&portfolio(&a, "rule")["cash"]), 10000.);
        apply_actions(&a, &actions, "2026-10-08").unwrap();
        apply_actions(&a, &actions, "2026-10-08").unwrap();
        assert_eq!(num(&portfolio(&a, "rule")["cash"]), 10006.);
        assert_eq!(num(&portfolio(&a, "rule")["receivable"]), 0.);
    }
    #[test]
    fn stale_and_future_quotes_block() {
        let a = app_for(Connection::open_in_memory().unwrap());
        let now = Utc::now();
        for seconds in [181, -5] {
            let q =
                json!({"SPY":{"p":500.,"t":(now-chrono::Duration::seconds(seconds)).to_rfc3339()}});
            assert!(fresh(&q, &a.cfg.universe, now, 180).is_err());
        }
    }
    #[tokio::test]
    async fn controls_require_token_and_origin() {
        let a = app_for(Connection::open_in_memory().unwrap());
        assert_eq!(
            control(
                State(a.clone()),
                HeaderMap::new(),
                Json(json!({"action":"pause"}))
            )
            .await,
            StatusCode::UNAUTHORIZED
        );
        let mut h = HeaderMap::new();
        h.insert("x-lab-token", "test-token".parse().unwrap());
        h.insert("origin", "https://attacker.example".parse().unwrap());
        assert_eq!(
            control(State(a.clone()), h.clone(), Json(json!({"action":"pause"}))).await,
            StatusCode::FORBIDDEN
        );
        h.insert("origin", "http://127.0.0.1:8080".parse().unwrap());
        assert_eq!(
            control(State(a.clone()), h, Json(json!({"action":"pause"}))).await,
            StatusCode::NO_CONTENT
        );
        assert_eq!(val(&a, "paused"), true);
    }
    #[test]
    fn singleton_lock() {
        let path = std::env::temp_dir().join(format!("lab-lock-{}", uuid::Uuid::new_v4()));
        let one = std::fs::File::create(&path).unwrap();
        one.try_lock_exclusive().unwrap();
        let two = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        assert!(two.try_lock_exclusive().is_err());
        drop(one);
        assert!(two.try_lock_exclusive().is_ok());
        drop(two);
        let _ = std::fs::remove_file(path);
    }
}
