// Market-making research recorder: public crypto order books (top 10 levels) and trades, small and bounded.
// Same on-disk format as python/mm_recorder.py so either tool can write or read the data:
//   <out>/mm/<product>/<YYYY-MM-DD>/<HH>.jsonl.gz, one gzip member appended per minute
//   {"k":"b","t":<ms>,"b":[["px","sz"],...],"a":[["px","sz"],...]}   book snapshot
//   {"k":"t","t":<ms>,"p":"px","s":"sz","side":"buy"|"sell","id":<trade id>}   trade (taker side)
// Runs as an independent task: network or disk errors back off and are reported in /api/mm/status, never
// touching the trading workers. Kraken is the default source because Coinbase's REST book has no top-N depth
// (level=2 returns the whole book, ~1 MB per request), as found when building the Python recorder.
use axum::{routing::get, Json, Router};
use chrono::{TimeZone, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const UA: &str = "trading-lab-mm-recorder/1.0 (research; public market data only)";
const KRAKEN: &str = "https://api.kraken.com/0/public";
const COINBASE: &str = "https://api.exchange.coinbase.com";
const LEVELS: usize = 10;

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
}

type Shared = Arc<Mutex<Status>>;

// ---------- record formatting (byte-compatible with Python's json.dumps(separators=(",", ":"))) ----------

fn levels(rows: &Value) -> Vec<[String; 2]> {
    rows.as_array()
        .map(|a| {
            a.iter()
                .take(LEVELS)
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

    async fn book(&self, client: &reqwest::Client) -> Result<String, String> {
        if self.kind == "coinbase" {
            let d = Self::get(client, &format!("{COINBASE}/products/{}/book?level=1", self.product)).await?;
            return Ok(book_line(now_ms(), &levels(&d["bids"]), &levels(&d["asks"])));
        }
        let d = Self::get(client, &format!("{KRAKEN}/Depth?pair={}&count={LEVELS}", kraken_pair(&self.product))).await?;
        if d["error"].as_array().is_some_and(|e| !e.is_empty()) {
            return Err(format!("kraken: {}", d["error"]));
        }
        let r = d["result"].as_object().and_then(|m| m.values().next()).cloned().ok_or("kraken: empty result")?;
        Ok(book_line(now_ms(), &levels(&r["bids"]), &levels(&r["asks"])))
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

fn hour_files(root: &Path) -> Vec<PathBuf> {
    let mut out = vec![];
    let Ok(products) = std::fs::read_dir(root.join("mm")) else { return out };
    for p in products.flatten() {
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
    let mut removed = 0;
    let cutoff = today - chrono::Duration::days(keep_days);
    if let Ok(products) = std::fs::read_dir(root.join("mm")) {
        for p in products.flatten() {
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
    let files = hour_files(root);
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

// ---------- loop ----------

async fn run(cfg: MmConfig, root: PathBuf, st: Shared) {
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
    let max_bytes = (cfg.max_gb * 1024f64.powi(3)) as u64;
    let pruned = prune(&root, cfg.keep_days, max_bytes, Utc::now().date_naive());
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
                let book = src.book(&client).await?;
                store.add(now_ms(), book).map_err(|e| format!("disk: {e}"))?;
                let mut n = 0;
                if cycle % cfg.trade_every.max(1) == 0 {
                    for line in src.trades(&client).await? {
                        let ms = serde_json::from_str::<Value>(&line).ok().and_then(|v| v["t"].as_i64()).unwrap_or_else(now_ms);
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
            let n = prune(&root, cfg.keep_days, max_bytes, Utc::now().date_naive());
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
    let root = PathBuf::from(std::env::var("MM_OUT").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| cfg.out.clone()));
    let st: Shared = Arc::new(Mutex::new(Status { started: Utc::now().to_rfc3339(), ..Default::default() }));
    tokio::spawn(run(cfg.clone(), root.clone(), st.clone()));
    let status = move || {
        let st = st.clone();
        let cfg = cfg.clone();
        let root = root.clone();
        async move {
            let today = Utc::now().format("%Y-%m-%d").to_string();
            let bytes_today: u64 = cfg.products.iter().map(|p| dir_size(&root.join("mm").join(p.to_uppercase()).join(&today))).sum();
            let total: u64 = hour_files(&root).iter().filter_map(|f| f.metadata().ok()).map(|m| m.len()).sum();
            let s = st.lock().unwrap();
            Json(json!({
                "enabled": true, "source": cfg.source, "products": cfg.products, "out": root.join("mm").display().to_string(),
                "started": s.started, "records_today": {"books": s.books_today, "trades": s.trades_today},
                "records_total": {"books": s.books, "trades": s.trades},
                "bytes_today": bytes_today, "total_bytes": total, "max_bytes": (cfg.max_gb * 1024f64.powi(3)) as u64,
                "keep_days": cfg.keep_days, "last_write": s.last_write, "errors": s.errors,
                "consecutive_errors": s.consecutive_errors, "last_error": s.last_error, "pruned": s.pruned,
            }))
        }
    };
    Some(Router::new().route("/status", get(status)))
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
