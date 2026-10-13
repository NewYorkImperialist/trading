// Market-making research recorder: public crypto order books (top 10 levels) and trades, small and bounded.
// Same on-disk format as python/mm_recorder.py so either tool can write or read the data:
//   <out>/mm/<product>/<YYYY-MM-DD>/<HH>.jsonl.gz, one gzip member appended per minute
//   {"k":"b","t":<ms>,"b":[["px","sz"],...],"a":[["px","sz"],...]}   book snapshot
//   {"k":"t","t":<ms>,"p":"px","s":"sz","side":"buy"|"sell","id":<trade id>}   trade (taker side)
// With `l2` on (default), every Kraken websocket book update is also recorded, for queue/latency research, under
// a sibling product dir <out>/mm/<product>-l2/<YYYY-MM-DD>/<HH>.jsonl.gz (hour by our receive time):
//   {"k":"s","r":<recv µs>,"b":[["px","qty","kraken ts"],...],"a":[...]}            book snapshot (each (re)connect)
//   {"k":"d","r":<recv µs>,"b":[...],"a":[...],"c":"<crc32>"}                       delta; qty "0.00000000" removes
//                                                                                     a level; a 4th "r" = republish
//   {"k":"t","t":<kraken ms>,"r":<recv µs>,"p":"px","s":"sz","side":"buy"|"sell","id":null}   trade (taker side)
// Kraken's v1 websocket is used because it sends prices, sizes and timestamps as strings (exact, as on the wire).
// Runs as an independent task: network or disk errors back off and are reported in /api/mm/status, never
// touching the trading workers. Kraken is the default source because Coinbase's REST book has no top-N depth
// (level=2 returns the whole book, ~1 MB per request), as found when building the Python recorder.
use axum::{extract::Query, http::StatusCode, response::IntoResponse, routing::get, Json, Router};
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message;
use chrono::{TimeZone, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, VecDeque},
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const UA: &str = "trading-lab-mm-recorder/1.0 (research; public market data only)";
const KRAKEN: &str = "https://api.kraken.com/0/public";
const COINBASE: &str = "https://api.exchange.coinbase.com";
const LEVELS: usize = 10;
/// Levels kept in memory for the live /api/mm/book view (files still store LEVELS).
const LIVE_LEVELS: usize = 25;
/// Recent trades kept in memory per product for /api/mm/book (a few hundred kB at most).
const RING: usize = 2000;
const LIVE_TRADES_MAX: usize = 500;
const KRAKEN_WS: &str = "wss://ws.kraken.com";

fn default_source() -> String {
    "kraken".into()
}
fn default_interval() -> u64 {
    1000
}
fn default_trade_every() -> u64 {
    2
}
fn default_true() -> bool {
    true
}
fn default_l2_depth() -> u32 {
    10
}
fn default_l2_keep() -> i64 {
    3
}
fn default_l2_max_gb() -> f64 {
    0.5
}

#[derive(Deserialize, Clone, Debug)]
pub struct MmConfig {
    pub products: Vec<String>,
    pub out: String,
    #[serde(default = "default_keep")]
    pub keep_days: i64,
    #[serde(default = "default_max_gb")]
    pub max_gb: f64,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_source")]
    pub source: String,
    #[serde(default = "default_interval")]
    pub interval_ms: u64,
    #[serde(default = "default_trade_every")]
    pub trade_every: u64,
    /// Record every websocket book update (Kraken only) next to the 1-second snapshots.
    #[serde(default = "default_true")]
    pub l2: bool,
    /// Kraken book depth for the L2 stream: 10, 25, 100, 500 or 1000.
    #[serde(default = "default_l2_depth")]
    pub l2_depth: u32,
    /// L2 data is large (~180 MB/day at depth 10), so it has its own, shorter retention inside max_gb.
    #[serde(default = "default_l2_keep")]
    pub l2_keep_days: i64,
    #[serde(default = "default_l2_max_gb")]
    pub l2_max_gb: f64,
    /// Run the simulated market makers (mmsim.rs) 24/7 on the live BTC-USD book, with history in data/mm_sim.sqlite.
    #[serde(default = "default_true")]
    pub sim: bool,
}
fn default_keep() -> i64 {
    21
}
fn default_max_gb() -> f64 {
    1.5
}

#[derive(Default)]
struct Status {
    started: String,
    books: HashMap<String, u64>,
    trades: HashMap<String, u64>,
    day: String,
    books_today: u64,
    trades_today: u64,
    last_write: Option<String>,
    errors: u64,
    consecutive_errors: u64,
    last_error: Option<String>,
    pruned: u64,
    l2_connected: bool,
    l2_messages_today: u64,
    l2_reconnects: u64,
    l2_last_error: Option<String>,
}

type Shared = Arc<Mutex<Status>>;

/// Latest book and recent trades per product, for the live market-making view.
#[derive(Default)]
pub struct LiveBook {
    t: Option<chrono::DateTime<Utc>>,
    bids: Vec<[String; 2]>,
    asks: Vec<[String; 2]>,
    trades: VecDeque<LiveTrade>,
    seq: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LiveTrade {
    pub seq: u64,
    pub ms: i64,
    pub px: String,
    pub qty: String,
    pub side: String,
}

impl LiveBook {
    /// Book time, levels, recent trades and the latest trade seq (for the 24/7 simulators in mmsim.rs).
    pub fn parts(&self) -> (Option<chrono::DateTime<Utc>>, &Vec<[String; 2]>, &Vec<[String; 2]>, &VecDeque<LiveTrade>, u64) {
        (self.t, &self.bids, &self.asks, &self.trades, self.seq)
    }
    fn push_trade(&mut self, ms: i64, px: &str, qty: &str, side: &str) {
        self.seq += 1;
        self.trades.push_back(LiveTrade { seq: self.seq, ms, px: px.into(), qty: qty.into(), side: side.into() });
        while self.trades.len() > RING {
            self.trades.pop_front();
        }
    }
}

/// Trades newer than `since`, oldest first. When more than `max` are newer, the newest `max` are returned
/// (a live view would rather skip ahead than fall behind); the caller then continues from the returned `seq`.
pub fn trades_since(ring: &VecDeque<LiveTrade>, since: u64, max: usize) -> Vec<LiveTrade> {
    let newer: Vec<&LiveTrade> = ring.iter().filter(|t| t.seq > since).collect();
    newer[newer.len().saturating_sub(max)..].iter().map(|t| (*t).clone()).collect()
}

pub type Lives = Arc<Mutex<HashMap<String, LiveBook>>>;

// ---------- record formatting (byte-compatible with Python's json.dumps(separators=(",", ":"))) ----------

fn levels(rows: &Value) -> Vec<[String; 2]> {
    levels_n(rows, LEVELS)
}

fn levels_n(rows: &Value, n: usize) -> Vec<[String; 2]> {
    rows.as_array()
        .map(|a| {
            a.iter()
                .take(n)
                .filter_map(|x| Some([text(&x[0])?, text(&x[1])?]))
                .collect()
        })
        .unwrap_or_default()
}

fn text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

pub fn book_line(ms: i64, bids: &[[String; 2]], asks: &[[String; 2]]) -> String {
    format!(
        r#"{{"k":"b","t":{ms},"b":{},"a":{}}}"#,
        serde_json::to_string(bids).unwrap(),
        serde_json::to_string(asks).unwrap()
    )
}

pub fn trade_line(ms: i64, px: &str, sz: &str, side: &str, id: Option<i64>) -> String {
    format!(
        r#"{{"k":"t","t":{ms},"p":{},"s":{},"side":{},"id":{}}}"#,
        serde_json::to_string(px).unwrap(),
        serde_json::to_string(sz).unwrap(),
        serde_json::to_string(side).unwrap(),
        id.map(|i| i.to_string()).unwrap_or_else(|| "null".into())
    )
}

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

/// Coinbase ISO time (e.g. 2026-10-12T17:40:01.123456Z) → epoch ms.
fn iso_ms(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(s).ok().map(|t| t.timestamp_millis())
}

pub fn kraken_pair(product: &str) -> String {
    let (base, quote) = product.split_once('-').unwrap_or((product, "USD"));
    format!("{}{}", if base == "BTC" { "XBT" } else { base }, quote)
}

// ---------- sources ----------

struct Source {
    product: String,
    kind: String,
    since: Option<String>,
    last_id: Option<i64>,
}

impl Source {
    async fn get(client: &reqwest::Client, url: &str) -> Result<Value, String> {
        let r = client.get(url).send().await.map_err(|e| format!("request: {e}"))?;
        let status = r.status();
        if !status.is_success() {
            return Err(format!("HTTP {}", status.as_u16()));
        }
        r.json::<Value>().await.map_err(|e| format!("decode: {e}"))
    }

    /// The book line to store (top LEVELS) plus the top LIVE_LEVELS bids and asks for the live view.
    async fn book(&self, client: &reqwest::Client) -> Result<(String, Vec<[String; 2]>, Vec<[String; 2]>), String> {
        if self.kind == "coinbase" {
            let d = Self::get(client, &format!("{COINBASE}/products/{}/book?level=1", self.product)).await?;
            let (b, a) = (levels_n(&d["bids"], LIVE_LEVELS), levels_n(&d["asks"], LIVE_LEVELS));
            return Ok((book_line(now_ms(), &levels(&d["bids"]), &levels(&d["asks"])), b, a));
        }
        let d = Self::get(client, &format!("{KRAKEN}/Depth?pair={}&count={LIVE_LEVELS}", kraken_pair(&self.product))).await?;
        if d["error"].as_array().is_some_and(|e| !e.is_empty()) {
            return Err(format!("kraken: {}", d["error"]));
        }
        let r = d["result"].as_object().and_then(|m| m.values().next()).cloned().ok_or("kraken: empty result")?;
        let (b, a) = (levels_n(&r["bids"], LIVE_LEVELS), levels_n(&r["asks"], LIVE_LEVELS));
        Ok((book_line(now_ms(), &levels(&r["bids"]), &levels(&r["asks"])), b, a))
    }

    async fn trades(&mut self, client: &reqwest::Client) -> Result<Vec<String>, String> {
        if self.kind == "coinbase" {
            let d = Self::get(client, &format!("{COINBASE}/products/{}/trades?limit=100", self.product)).await?;
            let rows = d.as_array().cloned().unwrap_or_default();
            let mut out = vec![];
            for x in rows.iter().rev() {
                let Some(tid) = x["trade_id"].as_i64() else { continue };
                if self.last_id.is_some_and(|l| tid <= l) {
                    continue;
                }
                // Coinbase reports the maker side; store the taker (aggressor) side.
                let taker = if x["side"] == "sell" { "buy" } else { "sell" };
                let ms = x["time"].as_str().and_then(iso_ms).unwrap_or_else(now_ms);
                out.push(trade_line(ms, x["price"].as_str().unwrap_or(""), x["size"].as_str().unwrap_or(""), taker, Some(tid)));
            }
            if let Some(m) = rows.iter().filter_map(|x| x["trade_id"].as_i64()).max() {
                self.last_id = Some(self.last_id.unwrap_or(0).max(m));
            }
            return Ok(out);
        }
        let mut url = format!("{KRAKEN}/Trades?pair={}", kraken_pair(&self.product));
        if let Some(s) = &self.since {
            url.push_str(&format!("&since={s}"));
        }
        let d = Self::get(client, &url).await?;
        if d["error"].as_array().is_some_and(|e| !e.is_empty()) {
            return Err(format!("kraken: {}", d["error"]));
        }
        let res = d["result"].as_object().cloned().unwrap_or_default();
        let last = res.get("last").and_then(text);
        let rows = res.iter().find(|(k, _)| k.as_str() != "last").map(|(_, v)| v.clone()).unwrap_or(json!([]));
        let first = self.since.is_none();
        if last.is_some() {
            self.since = last;
        }
        if first {
            return Ok(vec![]); // the first call only establishes the cursor
        }
        Ok(rows
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|x| {
                        let ms = text(&x[2]).and_then(|s| s.parse::<f64>().ok()).map(|f| (f * 1000.) as i64).unwrap_or_else(now_ms);
                        let side = if x[3] == "b" { "buy" } else { "sell" };
                        trade_line(ms, &text(&x[0]).unwrap_or_default(), &text(&x[1]).unwrap_or_default(), side, x.get(6).and_then(|v| v.as_i64()))
                    })
                    .collect()
            })
            .unwrap_or_default())
    }
}

// ---------- storage ----------

struct Store {
    dir: PathBuf,
    buf: Vec<String>,
    hour: Option<PathBuf>,
}

impl Store {
    fn new(root: &Path, product: &str) -> Self {
        Store { dir: root.join("mm").join(product), buf: vec![], hour: None }
    }
    fn path_for(&self, ms: i64) -> PathBuf {
        let t = Utc.timestamp_millis_opt(ms).single().unwrap_or_else(Utc::now);
        self.dir.join(t.format("%Y-%m-%d").to_string()).join(format!("{}.jsonl.gz", t.format("%H")))
    }
    fn add(&mut self, ms: i64, line: String) -> std::io::Result<()> {
        let p = self.path_for(ms);
        if self.hour.as_ref().is_some_and(|h| *h != p) {
            self.flush()?; // hour rolled over: close out the previous file's buffer
        }
        self.hour = Some(p);
        self.buf.push(line);
        Ok(())
    }
    /// Append the buffer as one gzip member; concatenated members read back as one stream.
    fn flush(&mut self) -> std::io::Result<()> {
        let Some(path) = self.hour.clone() else { return Ok(()) };
        if self.buf.is_empty() {
            return Ok(());
        }
        std::fs::create_dir_all(path.parent().unwrap())?;
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(6));
        for l in &self.buf {
            enc.write_all(l.as_bytes())?;
            enc.write_all(b"\n")?;
        }
        let bytes = enc.finish()?;
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&path)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
        self.buf.clear();
        Ok(())
    }
}

fn is_l2(product_dir: &str) -> bool {
    product_dir.ends_with("-l2")
}

fn hour_files(root: &Path) -> Vec<PathBuf> {
    hour_files_where(root, |_| true)
}

fn hour_files_where(root: &Path, keep: impl Fn(&str) -> bool) -> Vec<PathBuf> {
    let mut out = vec![];
    let Ok(products) = std::fs::read_dir(root.join("mm")) else { return out };
    for p in products.flatten() {
        if !keep(&p.file_name().to_string_lossy()) {
            continue;
        }
        let Ok(days) = std::fs::read_dir(p.path()) else { continue };
        for d in days.flatten() {
            let Ok(files) = std::fs::read_dir(d.path()) else { continue };
            for f in files.flatten() {
                if f.path().to_string_lossy().ends_with(".jsonl.gz") {
                    out.push(f.path());
                }
            }
        }
    }
    // Oldest first by (date dir, hour file), matching the Python recorder.
    out.sort_by_key(|p| (p.parent().and_then(|d| d.file_name()).map(|s| s.to_os_string()), p.file_name().map(|s| s.to_os_string())));
    out
}

/// Delete date dirs older than keep_days, then the oldest hour files until the total fits max_bytes.
pub fn prune(root: &Path, keep_days: i64, max_bytes: u64, today: chrono::NaiveDate) -> u64 {
    prune_where(root, keep_days, max_bytes, today, |_| true)
}

/// Prune: the L2 dirs first under their own limits, then everything under the overall limits.
pub fn prune_all(root: &Path, cfg: &MmConfig, today: chrono::NaiveDate) -> u64 {
    let gb = |g: f64| (g * 1024f64.powi(3)) as u64;
    prune_where(root, cfg.l2_keep_days, gb(cfg.l2_max_gb), today, is_l2) + prune(root, cfg.keep_days, gb(cfg.max_gb), today)
}

fn prune_where(root: &Path, keep_days: i64, max_bytes: u64, today: chrono::NaiveDate, keep: fn(&str) -> bool) -> u64 {
    let mut removed = 0;
    let cutoff = today - chrono::Duration::days(keep_days);
    if let Ok(products) = std::fs::read_dir(root.join("mm")) {
        for p in products.flatten().filter(|p| keep(&p.file_name().to_string_lossy())) {
            if let Ok(days) = std::fs::read_dir(p.path()) {
                for d in days.flatten() {
                    let name = d.file_name().to_string_lossy().to_string();
                    if chrono::NaiveDate::parse_from_str(&name, "%Y-%m-%d").is_ok_and(|day| day < cutoff) && std::fs::remove_dir_all(d.path()).is_ok() {
                        removed += 1;
                    }
                }
            }
        }
    }
    let files = hour_files_where(root, keep);
    let mut total: u64 = files.iter().filter_map(|f| f.metadata().ok()).map(|m| m.len()).sum();
    for f in &files {
        if total <= max_bytes {
            break;
        }
        let size = f.metadata().map(|m| m.len()).unwrap_or(0);
        if std::fs::remove_file(f).is_ok() {
            total = total.saturating_sub(size);
            removed += 1;
        }
    }
    for f in &files {
        if let Some(dir) = f.parent() {
            if std::fs::read_dir(dir).map(|mut d| d.next().is_none()).unwrap_or(false) {
                let _ = std::fs::remove_dir(dir);
            }
        }
    }
    removed
}

fn dir_size(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .map(|r| r.flatten().filter_map(|f| f.metadata().ok()).map(|m| m.len()).sum())
        .unwrap_or(0)
}


// ---------- L2 websocket (every book update) ----------

pub fn kraken_ws_pair(product: &str) -> String {
    let (base, quote) = product.split_once('-').unwrap_or((product, "USD"));
    format!("{}/{}", if base == "BTC" { "XBT" } else { base }, quote)
}

/// Turn one Kraken v1 websocket message into recorder lines. Event/heartbeat messages give nothing.
/// Book messages are `[chan, {"as"/"bs"}, name, pair]` (snapshot) or `[chan, {"a"}, {"b","c"}?, name, pair]` (update).
pub fn l2_lines(raw: &str, recv_us: i64) -> Vec<String> {
    let Ok(Value::Array(m)) = serde_json::from_str::<Value>(raw) else { return vec![] };
    let name = m.iter().rev().nth(1).and_then(|v| v.as_str()).unwrap_or("");
    let side = |k: &str| -> Value { m.iter().filter_map(|x| x.get(k)).flat_map(|v| v.as_array().cloned().unwrap_or_default()).collect::<Vec<_>>().into() };
    if name.starts_with("book") {
        if m.iter().any(|x| x.get("as").is_some() || x.get("bs").is_some()) {
            return vec![format!(r#"{{"k":"s","r":{recv_us},"b":{},"a":{}}}"#, side("bs"), side("as"))];
        }
        let crc = m.iter().find_map(|x| x.get("c").and_then(|c| c.as_str())).unwrap_or("");
        return vec![format!(r#"{{"k":"d","r":{recv_us},"b":{},"a":{},"c":{}}}"#, side("b"), side("a"), Value::from(crc))];
    }
    if name == "trade" {
        let rows = m.get(1).and_then(|v| v.as_array()).cloned().unwrap_or_default();
        return rows
            .iter()
            .map(|x| {
                let ms = text(&x[2]).and_then(|s| s.parse::<f64>().ok()).map(|f| (f * 1000.) as i64).unwrap_or(recv_us / 1000);
                let t = trade_line(ms, &text(&x[0]).unwrap_or_default(), &text(&x[1]).unwrap_or_default(), if x[3] == "b" { "buy" } else { "sell" }, None);
                // Insert our receive time after the exchange time.
                t.replacen(&format!(r#""t":{ms},"#), &format!(r#""t":{ms},"r":{recv_us},"#), 1)
            })
            .collect();
    }
    vec![]
}

fn now_us() -> i64 {
    Utc::now().timestamp_micros()
}

async fn l2_session(product: &str, depth: u32, store: &mut Store, st: &Shared) -> Result<(), String> {
    let (mut ws, _) = tokio::time::timeout(Duration::from_secs(10), tokio_tungstenite::connect_async(KRAKEN_WS))
        .await
        .map_err(|_| "connect timeout".to_string())?
        .map_err(|e| format!("connect: {e}"))?;
    let pair = kraken_ws_pair(product);
    for sub in [json!({"name":"book","depth":depth}), json!({"name":"trade"})] {
        ws.send(Message::text(json!({"event":"subscribe","pair":[pair],"subscription":sub}).to_string())).await.map_err(|e| format!("send: {e}"))?;
    }
    st.lock().unwrap().l2_connected = true;
    let mut last_flush = Instant::now();
    loop {
        // Kraken sends a heartbeat every second when quiet; 30 s of silence means a dead link.
        let next = tokio::time::timeout(Duration::from_secs(30), ws.next()).await.map_err(|_| "silent for 30s".to_string())?;
        let msg = next.ok_or("closed")?.map_err(|e| format!("read: {e}"))?;
        let text = match msg {
            Message::Text(t) => t.to_string(),
            Message::Ping(p) => {
                ws.send(Message::Pong(p)).await.map_err(|e| format!("send: {e}"))?;
                continue;
            }
            Message::Close(_) => return Err("closed by server".into()),
            _ => continue,
        };
        if text.contains(r#""status":"error""#) {
            return Err(format!("kraken: {text}"));
        }
        let recv = now_us();
        let lines = l2_lines(&text, recv);
        if !lines.is_empty() {
            let n = lines.len() as u64;
            for l in lines {
                store.add(recv / 1000, l).map_err(|e| format!("disk: {e}"))?;
            }
            let mut s = st.lock().unwrap();
            let today = Utc::now().format("%Y-%m-%d").to_string();
            if s.day != today {
                s.day = today;
                s.books_today = 0;
                s.trades_today = 0;
                s.l2_messages_today = 0;
            }
            s.l2_messages_today += n;
        }
        if last_flush.elapsed() >= Duration::from_secs(60) {
            store.flush().map_err(|e| format!("flush: {e}"))?;
            last_flush = Instant::now();
        }
    }
}

/// Keep an L2 websocket session open for `product`, reconnecting with backoff; never touches the trading workers.
async fn run_l2(product: String, depth: u32, root: PathBuf, st: Shared) {
    let mut store = Store::new(&root, &format!("{product}-l2"));
    let mut fails = 0u32;
    loop {
        let t0 = Instant::now();
        let err = l2_session(&product, depth, &mut store, &st).await.err().unwrap_or_default();
        let _ = store.flush();
        {
            let mut s = st.lock().unwrap();
            s.l2_connected = false;
            s.l2_reconnects += 1;
            s.l2_last_error = Some(format!("{} {product}: {err}", Utc::now().to_rfc3339()));
        }
        // A session that ran for a while resets the backoff.
        fails = if t0.elapsed() > Duration::from_secs(300) { 1 } else { fails + 1 };
        if fails <= 1 || fails % 10 == 0 {
            println!("mm recorder: {product} L2 stream ended ({err}); reconnecting");
        }
        tokio::time::sleep(Duration::from_secs(2u64.pow(fails.min(6)).min(60))).await;
    }
}

// ---------- loop ----------

async fn run(cfg: MmConfig, root: PathBuf, st: Shared, lives: Lives) {
    let client = reqwest::Client::builder()
        .user_agent(UA)
        .timeout(Duration::from_secs(10))
        .build()
        .expect("http client");
    let mut sources: Vec<Source> = cfg
        .products
        .iter()
        .map(|p| Source { product: p.to_uppercase(), kind: cfg.source.clone(), since: None, last_id: None })
        .collect();
    let mut stores: Vec<Store> = sources.iter().map(|s| Store::new(&root, &s.product)).collect();
    let pruned = prune_all(&root, &cfg, Utc::now().date_naive());
    st.lock().unwrap().pruned += pruned;
    println!("mm recorder: {:?} from {} to {}; pruned {pruned} on start", cfg.products, cfg.source, root.join("mm").display());
    let (mut last_flush, mut last_prune) = (Instant::now(), Instant::now());
    let mut cycle: u64 = 0;
    loop {
        let t0 = Instant::now();
        cycle += 1;
        let mut failed = false;
        for (src, store) in sources.iter_mut().zip(stores.iter_mut()) {
            let result: Result<(u64, u64), String> = async {
                let (book, bids, asks) = src.book(&client).await?;
                store.add(now_ms(), book).map_err(|e| format!("disk: {e}"))?;
                {
                    let mut l = lives.lock().unwrap();
                    let lb = l.entry(src.product.clone()).or_default();
                    (lb.t, lb.bids, lb.asks) = (Some(Utc::now()), bids, asks);
                }
                let mut n = 0;
                if cycle % cfg.trade_every.max(1) == 0 {
                    for line in src.trades(&client).await? {
                        let v = serde_json::from_str::<Value>(&line).unwrap_or_default();
                        let ms = v["t"].as_i64().unwrap_or_else(now_ms);
                        lives.lock().unwrap().entry(src.product.clone()).or_default().push_trade(
                            ms, v["p"].as_str().unwrap_or(""), v["s"].as_str().unwrap_or(""), v["side"].as_str().unwrap_or(""));
                        store.add(ms, line).map_err(|e| format!("disk: {e}"))?;
                        n += 1;
                    }
                }
                Ok((1, n))
            }
            .await;
            let mut s = st.lock().unwrap();
            let today = Utc::now().format("%Y-%m-%d").to_string();
            if s.day != today {
                s.day = today;
                s.books_today = 0;
                s.trades_today = 0;
            }
            match result {
                Ok((b, t)) => {
                    *s.books.entry(src.product.clone()).or_default() += b;
                    *s.trades.entry(src.product.clone()).or_default() += t;
                    s.books_today += b;
                    s.trades_today += t;
                    s.consecutive_errors = 0;
                }
                Err(e) => {
                    s.errors += 1;
                    s.consecutive_errors += 1;
                    let n = s.consecutive_errors;
                    if n == 1 || n == 5 || n % 30 == 0 {
                        println!("mm recorder: {} error #{n}: {e}", src.product);
                    }
                    s.last_error = Some(format!("{} {}: {e}", Utc::now().to_rfc3339(), src.product));
                    failed = true;
                }
            }
        }
        if last_flush.elapsed() >= Duration::from_secs(60) {
            for store in stores.iter_mut() {
                match store.flush() {
                    Ok(()) => st.lock().unwrap().last_write = Some(Utc::now().to_rfc3339()),
                    Err(e) => {
                        let mut s = st.lock().unwrap();
                        s.errors += 1;
                        s.last_error = Some(format!("{} flush: {e}", Utc::now().to_rfc3339()));
                    }
                }
            }
            last_flush = Instant::now();
        }
        if last_prune.elapsed() >= Duration::from_secs(600) {
            let n = prune_all(&root, &cfg, Utc::now().date_naive());
            st.lock().unwrap().pruned += n;
            last_prune = Instant::now();
        }
        let backoff = if failed {
            let n = st.lock().unwrap().consecutive_errors.min(6) as u32;
            Duration::from_secs(2u64.pow(n).min(60))
        } else {
            Duration::from_millis(cfg.interval_ms).saturating_sub(t0.elapsed())
        };
        tokio::time::sleep(backoff).await;
    }
}

/// Start the recorder if mm.toml exists and is enabled. Returns the /api/mm routes.
/// `MM_OUT` overrides the configured output directory (used for local tests).
pub fn start() -> Option<Router> {
    let text = std::fs::read_to_string("mm.toml").ok()?;
    let cfg: MmConfig = match toml::from_str(&text) {
        Ok(c) => c,
        Err(e) => {
            println!("mm recorder disabled: invalid mm.toml: {e}");
            return None;
        }
    };
    if !cfg.enabled || cfg.products.is_empty() {
        return None;
    }
    let (cfg_sim, products_has_btc) = (cfg.sim, cfg.products.iter().any(|p| p.eq_ignore_ascii_case("BTC-USD")));
    let root = PathBuf::from(std::env::var("MM_OUT").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| cfg.out.clone()));
    let st: Shared = Arc::new(Mutex::new(Status { started: Utc::now().to_rfc3339(), ..Default::default() }));
    let lives: Lives = Arc::new(Mutex::new(cfg.products.iter().map(|p| (p.to_uppercase(), LiveBook::default())).collect()));
    tokio::spawn(run(cfg.clone(), root.clone(), st.clone(), lives.clone()));
    if cfg.l2 && cfg.source == "kraken" {
        for p in &cfg.products {
            tokio::spawn(run_l2(p.to_uppercase(), cfg.l2_depth, root.clone(), st.clone()));
        }
    }
    let status = move || {
        let st = st.clone();
        let cfg = cfg.clone();
        let root = root.clone();
        async move {
            let today = Utc::now().format("%Y-%m-%d").to_string();
            let bytes_today: u64 = cfg.products.iter().map(|p| dir_size(&root.join("mm").join(p.to_uppercase()).join(&today))).sum();
            let l2_bytes_today: u64 = cfg.products.iter().map(|p| dir_size(&root.join("mm").join(format!("{}-l2", p.to_uppercase())).join(&today))).sum();
            let total: u64 = hour_files(&root).iter().filter_map(|f| f.metadata().ok()).map(|m| m.len()).sum();
            let s = st.lock().unwrap();
            Json(json!({
                "enabled": true, "source": cfg.source, "products": cfg.products, "out": root.join("mm").display().to_string(),
                "started": s.started, "records_today": {"books": s.books_today, "trades": s.trades_today},
                "records_total": {"books": s.books, "trades": s.trades},
                "bytes_today": bytes_today, "total_bytes": total, "max_bytes": (cfg.max_gb * 1024f64.powi(3)) as u64,
                "keep_days": cfg.keep_days, "last_write": s.last_write, "errors": s.errors,
                "consecutive_errors": s.consecutive_errors, "last_error": s.last_error, "pruned": s.pruned,
                "l2": {"enabled": cfg.l2 && cfg.source == "kraken", "depth": cfg.l2_depth, "keep_days": cfg.l2_keep_days,
                    "max_bytes": (cfg.l2_max_gb * 1024f64.powi(3)) as u64, "connected": s.l2_connected,
                    "messages_today": s.l2_messages_today, "bytes_today": l2_bytes_today, "reconnects": s.l2_reconnects,
                    "last_error": s.l2_last_error},
            }))
        }
    };
    // 24/7 simulated market makers on the same live book (all-time results for the MARKET MAKING screen).
    let sim = (cfg_sim && products_has_btc).then(|| crate::mmsim::start(lives.clone()));
    let book = move |q: Query<BookQuery>| {
        let lives = lives.clone();
        async move { book_view(&lives, q.0) }
    };
    let router = Router::new().route("/status", get(status)).route("/book", get(book));
    Some(match sim {
        Some(s) => router.nest("/sim", s),
        None => router,
    })
}

#[derive(Deserialize)]
pub struct BookQuery {
    product: Option<String>,
    since: Option<u64>,
}

fn book_view(lives: &Lives, q: BookQuery) -> axum::response::Response {
    let l = lives.lock().unwrap();
    let product = q.product.map(|p| p.to_uppercase()).or_else(|| l.keys().min().cloned()).unwrap_or_default();
    let Some(b) = l.get(&product) else {
        return (StatusCode::NOT_FOUND, Json(json!({"error": format!("unknown product {product}")}))).into_response();
    };
    let trades: Vec<Value> = trades_since(&b.trades, q.since.unwrap_or(0), LIVE_TRADES_MAX)
        .iter()
        .map(|t| json!({"seq": t.seq, "t": Utc.timestamp_millis_opt(t.ms).single().map(|x| x.to_rfc3339()), "px": t.px, "qty": t.qty, "side": t.side}))
        .collect();
    let live = b.t.is_some_and(|t| Utc::now() - t < chrono::Duration::seconds(10));
    Json(json!({"product": product, "t": b.t.map(|t| t.to_rfc3339()), "bids": b.bids, "asks": b.asks, "trades": trades, "seq": b.seq, "live": live}))
        .into_response()
}

/// For mmsim's live test: run the snapshot/trade poller (no L2, files in a temp dir) filling `lives`.
#[cfg(test)]
pub fn start_for_test(lives: Lives) -> tokio::task::JoinHandle<()> {
    let root = std::env::temp_dir().join(format!("mm-live-{}", std::process::id()));
    let cfg = MmConfig { products: vec!["BTC-USD".into()], out: root.display().to_string(), keep_days: 1, max_gb: 0.1, enabled: true,
        source: "kraken".into(), interval_ms: default_interval(), trade_every: default_trade_every(), l2: false, l2_depth: 10,
        l2_keep_days: 1, l2_max_gb: 0.1, sim: true };
    tokio::spawn(run(cfg, root, Arc::new(Mutex::new(Status::default())), lives))
}

/// Routes when the recorder is off: the live book answers "not live" instead of 404.
pub fn disabled() -> Router {
    Router::new().route("/book", get(|| async { Json(json!({"live": false, "bids": [], "asks": [], "trades": [], "seq": 0})) }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn lines_match_python_format() {
        let b = book_line(1700000000123, &[["100.1".into(), "0.5".into()]], &[["100.2".into(), "1".into()]]);
        assert_eq!(b, r#"{"k":"b","t":1700000000123,"b":[["100.1","0.5"]],"a":[["100.2","1"]]}"#);
        let t = trade_line(1700000000456, "100.15", "0.01", "buy", Some(42));
        assert_eq!(t, r#"{"k":"t","t":1700000000456,"p":"100.15","s":"0.01","side":"buy","id":42}"#);
        assert!(trade_line(1, "1", "1", "sell", None).ends_with(r#""id":null}"#));
        assert_eq!(kraken_pair("BTC-USD"), "XBTUSD");
        assert_eq!(kraken_pair("ETH-USD"), "ETHUSD");
    }

    #[test]
    fn live_trades_since_cursor() {
        let mut b = LiveBook::default();
        for i in 0..(RING + 5) {
            b.push_trade(i as i64, "1", "1", "buy");
        }
        assert_eq!(b.trades.len(), RING); // the ring keeps only the newest RING
        assert_eq!(b.trades.front().unwrap().seq, 6);
        let last = b.seq;
        assert!(trades_since(&b.trades, last, 500).is_empty());
        let t = trades_since(&b.trades, last - 3, 500);
        assert_eq!(t.iter().map(|x| x.seq).collect::<Vec<_>>(), vec![last - 2, last - 1, last]);
        // More than max newer: the newest max, oldest first.
        let t = trades_since(&b.trades, 0, 500);
        assert_eq!((t.len(), t[0].seq, t[499].seq), (500, last - 499, last));
    }

    #[test]
    fn l2_lines_snapshot_delta_trade() {
        assert_eq!(kraken_ws_pair("BTC-USD"), "XBT/USD");
        assert!(l2_lines(r#"{"event":"heartbeat"}"#, 1).is_empty());
        let snap = r#"[336,{"as":[["100.2","1.5","1700000000.123456"]],"bs":[["100.1","2.0","1700000000.100000"]]},"book-25","XBT/USD"]"#;
        assert_eq!(l2_lines(snap, 7), vec![r#"{"k":"s","r":7,"b":[["100.1","2.0","1700000000.100000"]],"a":[["100.2","1.5","1700000000.123456"]]}"#.to_string()]);
        // An update can carry asks and bids in two separate objects, with the checksum in the last one.
        let upd = r#"[336,{"a":[["100.3","0.00000000","1700000001.000001"]]},{"b":[["100.0","3.0","1700000001.000002","r"]],"c":"12345"},"book-25","XBT/USD"]"#;
        assert_eq!(l2_lines(upd, 8), vec![r#"{"k":"d","r":8,"b":[["100.0","3.0","1700000001.000002","r"]],"a":[["100.3","0.00000000","1700000001.000001"]],"c":"12345"}"#.to_string()]);
        let tr = r#"[337,[["100.15","0.01","1700000002.500000","b","l",""],["100.10","0.2","1700000002.600000","s","m",""]],"trade","XBT/USD"]"#;
        let t = l2_lines(tr, 9);
        assert_eq!(t[0], r#"{"k":"t","t":1700000002500,"r":9,"p":"100.15","s":"0.01","side":"buy","id":null}"#);
        assert!(t[1].contains(r#""side":"sell""#));
    }

    #[test]
    fn l2_store_writes_sibling_dir_and_counts_toward_cap() {
        let root = std::env::temp_dir().join(format!("mml2-{}", uuid::Uuid::new_v4()));
        let mut s = Store::new(&root, "BTC-USD-l2");
        let t = Utc.with_ymd_and_hms(2026, 10, 12, 17, 5, 0).unwrap().timestamp_millis();
        for l in l2_lines(r#"[1,{"a":[["1","1","1.0"]],"c":"1"},"book-25","XBT/USD"]"#, t * 1000) {
            s.add(t, l).unwrap();
        }
        s.flush().unwrap();
        let path = root.join("mm/BTC-USD-l2/2026-10-12/17.jsonl.gz");
        let mut text = String::new();
        flate2::read::MultiGzDecoder::new(std::fs::File::open(&path).unwrap()).read_to_string(&mut text).unwrap();
        assert!(text.starts_with(r#"{"k":"d""#));
        // The L2 cap only touches -l2 dirs: a snapshot file survives an L2 prune to zero.
        let snap = root.join("mm/BTC-USD/2026-10-12/17.jsonl.gz");
        std::fs::create_dir_all(snap.parent().unwrap()).unwrap();
        std::fs::write(&snap, b"x").unwrap();
        let cfg: MmConfig = toml::from_str("products=[\"BTC-USD\"]\nout=\"x\"\nl2_max_gb=0.0").unwrap();
        assert_eq!((cfg.l2_depth, cfg.l2_keep_days), (10, 3));
        prune_all(&root, &cfg, chrono::NaiveDate::from_ymd_opt(2026, 10, 12).unwrap());
        assert!(!path.exists() && snap.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Read-only live check of /api/mm/book against Kraken's public API: `cargo test --release -- --ignored book_live --nocapture`
    #[tokio::test]
    #[ignore]
    async fn book_live() {
        let cfg: MmConfig = toml::from_str("products=[\"BTC-USD\"]\nout=\"x\"\nl2=false").unwrap();
        let root = std::env::temp_dir().join(format!("mmbook-{}", uuid::Uuid::new_v4()));
        let lives: Lives = Arc::new(Mutex::new([("BTC-USD".to_string(), LiveBook::default())].into_iter().collect()));
        let task = tokio::spawn(run(cfg, root.clone(), Arc::new(Mutex::new(Status::default())), lives.clone()));
        tokio::time::sleep(Duration::from_secs(8)).await;
        task.abort();
        let r = book_view(&lives, BookQuery { product: Some("btc-usd".into()), since: None });
        let body = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        println!("live={} bids={} asks={} trades={} seq={} best={} / {}", v["live"], v["bids"].as_array().unwrap().len(), v["asks"].as_array().unwrap().len(),
            v["trades"].as_array().unwrap().len(), v["seq"], v["bids"][0], v["asks"][0]);
        println!("first trade: {}", v["trades"][0]);
        let r = book_view(&lives, BookQuery { product: Some("ETH-USD".into()), since: None });
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Read-only size measurement against Kraken's public websocket (no keys):
    /// `MM_L2_SECS=300 MM_L2_DEPTH=25 cargo test --release -- --ignored l2_measure --nocapture`
    #[tokio::test]
    #[ignore]
    async fn l2_measure() {
        let secs: u64 = std::env::var("MM_L2_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(120);
        let depth: u32 = std::env::var("MM_L2_DEPTH").ok().and_then(|s| s.parse().ok()).unwrap_or(25);
        let root = std::env::temp_dir().join(format!("mml2m-{}", uuid::Uuid::new_v4()));
        let st: Shared = Arc::new(Mutex::new(Status::default()));
        let task = tokio::spawn(run_l2("BTC-USD".into(), depth, root.clone(), st.clone()));
        tokio::time::sleep(Duration::from_secs(secs)).await;
        task.abort();
        tokio::time::sleep(Duration::from_millis(200)).await;
        // Flushes happen every 60 s, so measure only the flushed bytes and the messages they hold.
        let files = hour_files(&root);
        let bytes: u64 = files.iter().filter_map(|f| f.metadata().ok()).map(|m| m.len()).sum();
        let mut lines = 0usize;
        for f in &files {
            let mut t = String::new();
            let _ = flate2::read::MultiGzDecoder::new(std::fs::File::open(f).unwrap()).read_to_string(&mut t);
            lines += t.lines().count();
        }
        let s = st.lock().unwrap();
        println!("L2 depth {depth}: {secs}s, {} msgs seen, {lines} flushed lines, {bytes} bytes flushed, reconnects {}, err {:?}", s.l2_messages_today, s.l2_reconnects, s.l2_last_error);
        let per_line = bytes as f64 / lines.max(1) as f64;
        println!("≈ {:.1} MB/day (at {:.0} B/line compressed, {:.1} msgs/s)", s.l2_messages_today as f64 / secs as f64 * 86400. * per_line / 1e6, per_line, s.l2_messages_today as f64 / secs as f64);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn store_appends_members_and_prune_respects_age_and_size() {
        let root = std::env::temp_dir().join(format!("mmtest-{}", uuid::Uuid::new_v4()));
        let mut s = Store::new(&root, "BTC-USD");
        let t = Utc.with_ymd_and_hms(2026, 10, 12, 17, 5, 0).unwrap().timestamp_millis();
        s.add(t, book_line(t, &[], &[])).unwrap();
        s.flush().unwrap();
        s.add(t + 1, trade_line(t + 1, "1", "2", "buy", Some(1))).unwrap();
        s.flush().unwrap();
        let path = root.join("mm/BTC-USD/2026-10-12/17.jsonl.gz");
        let mut text = String::new();
        flate2::read::MultiGzDecoder::new(std::fs::File::open(&path).unwrap()).read_to_string(&mut text).unwrap();
        assert_eq!(text.lines().count(), 2);
        // An old day is pruned by age; a size cap of 0 removes everything left.
        let old = root.join("mm/BTC-USD/2026-09-01");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("00.jsonl.gz"), b"x").unwrap();
        let today = chrono::NaiveDate::from_ymd_opt(2026, 10, 12).unwrap();
        assert!(prune(&root, 21, u64::MAX, today) >= 1);
        assert!(!old.exists() && path.exists());
        prune(&root, 21, 0, today);
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}
