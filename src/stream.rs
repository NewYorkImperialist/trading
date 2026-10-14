// Live IEX prices over Alpaca's market-data websocket (quotes and minute bars; trades do not fit the free plan) for the stock universe.
// Kept in memory only. Trading never depends on it: whenever the stream is down or quiet for over a minute,
// callers fall back to the REST snapshots they used before.
use super::Result;
use chrono::{DateTime, Utc};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{collections::HashMap, sync::{Arc, Mutex}, time::Duration};
use tokio_tungstenite::tungstenite::Message;

const URL: &str = "wss://stream.data.alpaca.markets/v2/iex";
/// The stream counts as live only if a message arrived within this many seconds.
pub const STALE_SECONDS: i64 = 60;
/// Alpaca's free market-data plan allows at most 30 streamed symbols.
pub const MAX_SYMBOLS: usize = 30;
/// What to subscribe, tried in order: the free plan counts trades and quotes together against its 30, so 30 trades
/// plus 30 quotes is refused (405). Quotes alone price everything (mid when no print); each 405 steps down a tier.
/// (quote symbols, also minute bars)
const TIERS: [(usize, bool); 4] = [(30, true), (30, false), (15, false), (5, false)];
/// A quote is used for limit pricing only while this fresh and this tight.
const QUOTE_SECONDS: i64 = 15;
const MAX_SPREAD: f64 = 0.005;

/// Raw trade/quote ticks with sizes, kept only when a consumer turned the tap on (the simulated stock wholesaler in
/// wholesale.rs). Bounded; the consumer drains it about once a second.
#[derive(Clone, Debug, PartialEq)]
pub enum Tick {
    Trade { sym: String, t: f64, px: f64, size: f64 },
    Quote { sym: String, t: f64, bid: f64, ask: f64, bid_size: f64, ask_size: f64 },
}
const TAP_MAX: usize = 50_000;

#[derive(Default)]
struct State {
    tap: Option<std::collections::VecDeque<Tick>>,
    trades: HashMap<String, (f64, DateTime<Utc>)>,
    quotes: HashMap<String, (f64, f64, DateTime<Utc>)>,
    bars: HashMap<String, Value>,
    connected: bool,
    last_message: Option<DateTime<Utc>>,
    reconnects: u64,
    error: Option<String>,
    tier: usize,
}

#[derive(Default)]
pub struct Feed(Mutex<State>);

/// One parsed stream message. Alpaca sends JSON arrays of these objects.
#[derive(Debug, PartialEq)]
pub enum Msg {
    Trade { sym: String, price: f64, size: f64, time: DateTime<Utc> },
    Quote { sym: String, bid: f64, ask: f64, bid_size: f64, ask_size: f64, time: DateTime<Utc> },
    Bar { sym: String, bar: Value },
    Connected,
    Authenticated,
    Error { code: i64, msg: String },
    Other,
}

pub fn parse(text: &str) -> Vec<Msg> {
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(text) else { return vec![] };
    items.iter().map(|m| {
        let sym = || m["S"].as_str().unwrap_or("").to_string();
        let time = || m["t"].as_str().and_then(|t| DateTime::parse_from_rfc3339(t).ok()).map(|t| t.with_timezone(&Utc));
        match m["T"].as_str() {
            Some("t") => match (m["p"].as_f64(), time()) {
                (Some(price), Some(time)) if price > 0. => Msg::Trade { sym: sym(), price, size: m["s"].as_f64().unwrap_or(0.), time },
                _ => Msg::Other,
            },
            Some("q") => match (m["bp"].as_f64(), m["ap"].as_f64(), time()) {
                (Some(bid), Some(ask), Some(time)) => Msg::Quote { sym: sym(), bid, ask, bid_size: m["bs"].as_f64().unwrap_or(0.), ask_size: m["as"].as_f64().unwrap_or(0.), time },
                _ => Msg::Other,
            },
            Some("b") => Msg::Bar { sym: sym(), bar: json!({"t":m["t"],"o":m["o"],"h":m["h"],"l":m["l"],"c":m["c"],"v":m["v"]}) },
            Some("success") if m["msg"] == "connected" => Msg::Connected,
            Some("success") if m["msg"] == "authenticated" => Msg::Authenticated,
            Some("error") => Msg::Error { code: m["code"].as_i64().unwrap_or(0), msg: m["msg"].as_str().unwrap_or("").to_string() },
            _ => Msg::Other,
        }
    }).collect()
}

/// Whether stream data may replace REST: connected and heard from within STALE_SECONDS.
pub fn live(connected: bool, last_message: Option<DateTime<Utc>>, now: DateTime<Utc>) -> bool {
    connected && last_message.is_some_and(|t| (now - t).num_seconds() <= STALE_SECONDS)
}

/// A usable top of book: fresh, positive, not crossed, and with a spread under MAX_SPREAD of the mid.
pub fn usable_quote(bid: f64, ask: f64, time: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    bid > 0. && ask > bid && (ask - bid) / ((ask + bid) / 2.) <= MAX_SPREAD && (now - time).num_seconds() <= QUOTE_SECONDS
}

impl Feed {
    pub fn apply(&self, msgs: Vec<Msg>, now: DateTime<Utc>) {
        let mut s = self.0.lock().unwrap();
        s.last_message = Some(now);
        for m in msgs {
            if let Some(tap) = s.tap.as_mut() {
                let ms = |t: &DateTime<Utc>| t.timestamp_micros() as f64 / 1000.;
                let tick = match &m {
                    Msg::Trade { sym, price, size, time } => Some(Tick::Trade { sym: sym.clone(), t: ms(time), px: *price, size: *size }),
                    Msg::Quote { sym, bid, ask, bid_size, ask_size, time } =>
                        Some(Tick::Quote { sym: sym.clone(), t: ms(time), bid: *bid, ask: *ask, bid_size: *bid_size, ask_size: *ask_size }),
                    // Trades are not subscribed (the 30-symbol cap): a minute bar stands in as one print of its volume
                    // at its close, stamped at the bar's end, for the wholesaler's dollar-volume weights.
                    Msg::Bar { sym, bar } => match (bar["c"].as_f64(), bar["v"].as_f64(), bar["t"].as_str().and_then(|t| DateTime::parse_from_rfc3339(t).ok())) {
                        (Some(px), Some(size), Some(t)) if px > 0. => Some(Tick::Trade { sym: sym.clone(), t: ms(&t.with_timezone(&Utc)) + 60_000., px, size }),
                        _ => None,
                    },
                    _ => None,
                };
                if let Some(x) = tick {
                    if tap.len() >= TAP_MAX { tap.pop_front(); }
                    tap.push_back(x);
                }
            }
            match m {
                Msg::Trade { sym, price, time, .. } => {
                    // Out-of-order prints never move the latest price backwards in time.
                    if s.trades.get(&sym).is_none_or(|(_, t)| *t <= time) {
                        s.trades.insert(sym, (price, time));
                    }
                }
                Msg::Quote { sym, bid, ask, time, .. } => { s.quotes.insert(sym, (bid, ask, time)); }
                Msg::Bar { sym, bar } => { s.bars.insert(sym, bar); }
                Msg::Error { code, msg } => s.error = Some(format!("{code} {msg}")),
                _ => {}
            }
        }
    }

    /// Start keeping raw ticks for `take_ticks` (off by default, so the trading path pays nothing for it).
    pub fn enable_tap(&self) {
        let mut s = self.0.lock().unwrap();
        s.tap.get_or_insert_with(Default::default);
    }

    /// Drain the raw ticks collected since the last call (empty unless the tap is on).
    pub fn take_ticks(&self) -> Vec<Tick> {
        let mut s = self.0.lock().unwrap();
        s.tap.as_mut().map(|t| t.drain(..).collect()).unwrap_or_default()
    }

    fn set_connected(&self, on: bool) {
        let mut s = self.0.lock().unwrap();
        if on && !s.connected {
            // Prices from before a gap could be older than REST's latest: start fresh on every (re)connect.
            s.trades.clear();
            s.quotes.clear();
            s.reconnects += 1;
        }
        s.connected = on;
    }

    /// Subscribe less after a 405 (symbol limit exceeded); stays at the last tier.
    fn step_down(&self) {
        let mut s = self.0.lock().unwrap();
        s.tier = (s.tier + 1).min(TIERS.len() - 1);
    }

    fn subscription(&self, symbols: &[String]) -> Value {
        let (n, bars) = TIERS[self.0.lock().unwrap().tier];
        let q = &symbols[..n.min(symbols.len())];
        json!({"action":"subscribe","quotes":q,"bars":if bars { symbols } else { &[][..] }})
    }

    fn set_error(&self, e: String) {
        self.0.lock().unwrap().error = Some(e);
    }

    pub fn is_live(&self, now: DateTime<Utc>) -> bool {
        let s = self.0.lock().unwrap();
        live(s.connected, s.last_message, now)
    }

    /// Latest trades in the REST `trades/latest` shape ({"p","t"}) for the symbols the stream has seen, or the
    /// midpoint of a fresh, tight quote when there is no print (the stream subscribes quotes only).
    /// Empty when the stream is not live, so callers fetch everything over REST.
    pub fn trades(&self, symbols: &[String], now: DateTime<Utc>) -> Value {
        let s = self.0.lock().unwrap();
        let mut out = json!({});
        if live(s.connected, s.last_message, now) {
            for sym in symbols {
                if let Some((p, t)) = s.trades.get(sym) {
                    out[sym] = json!({"p":p,"t":t.to_rfc3339(),"source":"stream"});
                } else if let Some((b, a, t)) = s.quotes.get(sym).filter(|(b, a, t)| usable_quote(*b, *a, *t, now)) {
                    out[sym] = json!({"p":(b + a) / 2.,"t":t.to_rfc3339(),"source":"stream_mid"});
                }
            }
        }
        out
    }

    /// Current (bid, ask) when the stream is live and the quote is usable for pricing.
    pub fn quote(&self, sym: &str, now: DateTime<Utc>) -> Option<(f64, f64)> {
        let s = self.0.lock().unwrap();
        if !live(s.connected, s.last_message, now) {
            return None;
        }
        s.quotes.get(sym).filter(|(b, a, t)| usable_quote(*b, *a, *t, now)).map(|(b, a, _)| (*b, *a))
    }

    pub fn status(&self, now: DateTime<Utc>) -> Value {
        let s = self.0.lock().unwrap();
        json!({"live":live(s.connected, s.last_message, now),"connected":s.connected,"last_message":s.last_message,
            "symbols":s.trades.len(),"quotes":s.quotes.len(),"bars":s.bars.len(),"reconnects":s.reconnects,"error":s.error,
            "subscribed":{"quotes":TIERS[s.tier].0,"bars":TIERS[s.tier].1}})
    }
}

/// Connect while the market is open (from 10 minutes before the bell), reconnecting with backoff.
pub fn spawn(feed: Arc<Feed>, mut symbols: Vec<String>, keys: (String, String)) {
    symbols.truncate(MAX_SYMBOLS);
    tokio::spawn(async move {
        let mut backoff = 1u64;
        loop {
            if !market_window(Utc::now()) {
                feed.set_connected(false);
                tokio::time::sleep(Duration::from_secs(30)).await;
                continue;
            }
            match run(&feed, &symbols, &keys).await {
                Ok(()) => backoff = 1,
                Err(e) => {
                    let e = e.to_string();
                    // 406: another connection already uses this account's single stream slot.
                    if e.contains("406") { backoff = backoff.max(120); }
                    if e.contains("405") { feed.step_down(); }
                    feed.set_error(e);
                }
            }
            feed.set_connected(false);
            tokio::time::sleep(Duration::from_secs(backoff)).await;
            backoff = (backoff * 2).min(120);
        }
    });
}

fn market_window(now: DateTime<Utc>) -> bool {
    let Some(cal) = super::calendar::get().and_then(|c| c.at(now)) else { return false };
    let at = |k: &str| cal[k].as_str().and_then(|s| DateTime::parse_from_rfc3339(s).ok()).map(|t| t.with_timezone(&Utc));
    match (at("open_at"), at("close_at")) {
        (Some(open), Some(close)) => now >= open - chrono::Duration::minutes(10) && now < close,
        _ => false,
    }
}

async fn run(feed: &Feed, symbols: &[String], keys: &(String, String)) -> Result<()> {
    let (mut ws, _) = tokio::time::timeout(Duration::from_secs(10), tokio_tungstenite::connect_async(URL)).await.map_err(|_| "Stream connect timeout")??;
    ws.send(Message::text(json!({"action":"auth","key":keys.0,"secret":keys.1}).to_string())).await?;
    let mut subscribed = false;
    loop {
        // Quotes arrive several times a second while the market is open; a quiet minute means a dead link.
        let next = tokio::time::timeout(Duration::from_secs(STALE_SECONDS as u64), ws.next()).await.map_err(|_| "Stream silent for a minute")?;
        let text = match next.ok_or("Stream closed")?? {
            Message::Text(t) => t.to_string(),
            Message::Ping(p) => { ws.send(Message::Pong(p)).await?; continue; }
            Message::Close(_) => return Ok(()),
            _ => continue,
        };
        let msgs = parse(&text);
        if let Some(Msg::Error { code, msg }) = msgs.iter().find(|m| matches!(m, Msg::Error { .. })) {
            return Err(format!("Stream error {code} {msg}").into());
        }
        if !subscribed && msgs.contains(&Msg::Authenticated) {
            ws.send(Message::text(feed.subscription(symbols).to_string())).await?;
            subscribed = true;
            feed.set_connected(true);
        }
        if subscribed {
            feed.apply(msgs, Utc::now());
        }
        if !market_window(Utc::now()) {
            let _ = ws.close(None).await;
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn t(s: &str) -> DateTime<Utc> { DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc) }
    #[test]
    fn parses_alpaca_messages() {
        let m = parse(r#"[{"T":"success","msg":"connected"}]"#);
        assert_eq!(m, vec![Msg::Connected]);
        let m = parse(r#"[{"T":"success","msg":"authenticated"},{"T":"error","code":406,"msg":"connection limit exceeded"}]"#);
        assert_eq!(m, vec![Msg::Authenticated, Msg::Error { code: 406, msg: "connection limit exceeded".into() }]);
        let m = parse(r#"[{"T":"t","S":"AAPL","i":52983525029461,"x":"V","p":126.55,"s":1,"t":"2026-10-13T15:51:44.208123456Z","c":["@","I"],"z":"C"},
            {"T":"q","S":"AAPL","bx":"V","bp":126.5,"bs":2,"ax":"V","ap":126.6,"as":3,"t":"2026-10-13T15:51:44.3Z","c":["R"],"z":"C"},
            {"T":"b","S":"SPY","o":580.1,"h":580.4,"l":580.0,"c":580.3,"v":1200,"t":"2026-10-13T15:51:00Z","n":40,"vw":580.2},
            {"T":"subscription","trades":["AAPL"]},{"T":"t","S":"BAD","p":0,"t":"2026-10-13T15:51:44Z"}]"#);
        assert_eq!(m[0], Msg::Trade { sym: "AAPL".into(), price: 126.55, size: 1., time: t("2026-10-13T15:51:44.208123456Z") });
        assert_eq!(m[1], Msg::Quote { sym: "AAPL".into(), bid: 126.5, ask: 126.6, bid_size: 2., ask_size: 3., time: t("2026-10-13T15:51:44.3Z") });
        assert!(matches!(&m[2], Msg::Bar { sym, bar } if sym == "SPY" && bar["c"] == 580.3));
        assert_eq!(m[3], Msg::Other);
        assert_eq!(m[4], Msg::Other);
        assert!(parse("not json").is_empty());
    }
    #[test]
    fn stale_stream_falls_back_to_rest() {
        let now = t("2026-10-13T15:00:00Z");
        assert!(live(true, Some(now - chrono::Duration::seconds(5)), now));
        assert!(!live(true, Some(now - chrono::Duration::seconds(61)), now));
        assert!(!live(false, Some(now), now));
        assert!(!live(true, None, now));
        let feed = Feed::default();
        let syms = vec!["AAPL".to_string(), "MSFT".to_string()];
        let msgs = || parse(r#"[{"T":"t","S":"AAPL","p":100.0,"t":"2026-10-13T14:59:59Z"},{"T":"q","S":"AAPL","bp":99.99,"ap":100.01,"t":"2026-10-13T14:59:59Z"}]"#);
        feed.apply(msgs(), now);
        // Not connected: nothing replaces REST.
        assert_eq!(feed.trades(&syms, now), json!({}));
        // A (re)connect drops anything from before the gap.
        feed.set_connected(true);
        assert_eq!(feed.trades(&syms, now), json!({}));
        feed.apply(msgs(), now);
        let got = feed.trades(&syms, now);
        assert_eq!(got["AAPL"]["p"], 100.0);
        assert!(got["MSFT"].is_null(), "unseen symbols are left to REST");
        assert_eq!(feed.quote("AAPL", now), Some((99.99, 100.01)));
        // Silent for over a minute: back to REST for everything.
        let later = now + chrono::Duration::seconds(61);
        assert_eq!(feed.trades(&syms, later), json!({}));
        assert_eq!(feed.quote("AAPL", later), None);
    }
    #[test]
    fn older_prints_do_not_replace_newer_ones() {
        let feed = Feed::default();
        let now = t("2026-10-13T15:00:00Z");
        feed.set_connected(true);
        feed.apply(parse(r#"[{"T":"t","S":"X","p":10.0,"t":"2026-10-13T14:59:59Z"},{"T":"t","S":"X","p":9.0,"t":"2026-10-13T14:59:58Z"}]"#), now);
        assert_eq!(feed.trades(&["X".into()], now)["X"]["p"], 10.0);
    }
    #[test]
    fn tap_keeps_sizes_only_when_enabled() {
        let feed = Feed::default();
        let now = t("2026-10-13T15:00:00Z");
        let m = || parse(r#"[{"T":"t","S":"X","p":10.0,"s":250,"t":"2026-10-13T14:59:59Z"},{"T":"q","S":"X","bp":9.99,"bs":3,"ap":10.01,"as":5,"t":"2026-10-13T14:59:59.5Z"}]"#);
        feed.apply(m(), now);
        assert!(feed.take_ticks().is_empty(), "tap off by default");
        feed.enable_tap();
        feed.apply(m(), now);
        let ticks = feed.take_ticks();
        assert_eq!(ticks.len(), 2);
        assert!(matches!(&ticks[0], Tick::Trade { size, .. } if *size == 250.));
        assert!(matches!(&ticks[1], Tick::Quote { bid_size, ask_size, .. } if *bid_size == 3. && *ask_size == 5.));
        assert!(feed.take_ticks().is_empty(), "drained");
    }
    #[test]
    fn quotes_only_subscription_steps_down_on_405_and_prices_from_mid() {
        let syms: Vec<String> = (0..30).map(|i| format!("S{i}")).collect();
        let feed = Feed::default();
        let sub = feed.subscription(&syms);
        assert!(sub.get("trades").is_none());
        assert_eq!(sub["quotes"].as_array().unwrap().len(), 30);
        assert_eq!(sub["bars"].as_array().unwrap().len(), 30);
        for _ in 0..10 { feed.step_down(); }
        let sub = feed.subscription(&syms);
        assert_eq!(sub["quotes"].as_array().unwrap().len(), 5);
        assert!(sub["bars"].as_array().unwrap().is_empty());
        let now = t("2026-10-13T15:00:00Z");
        feed.set_connected(true);
        feed.apply(parse(r#"[{"T":"q","S":"S1","bp":99.99,"ap":100.01,"t":"2026-10-13T14:59:59Z"}]"#), now);
        let p = feed.trades(&["S1".into(), "S2".into()], now);
        assert_eq!(p["S1"]["p"].as_f64(), Some(100.0));
        assert_eq!(p["S1"]["source"], "stream_mid");
        assert!(p["S2"].is_null());
        feed.apply(parse(r#"[{"T":"t","S":"S1","p":100.005,"t":"2026-10-13T14:59:59.5Z"}]"#), now);
        assert_eq!(feed.trades(&["S1".into()], now)["S1"]["source"], "stream");
    }

    #[test]
    fn tap_turns_minute_bars_into_volume_prints() {
        let feed = Feed::default();
        feed.enable_tap();
        feed.apply(parse(r#"[{"T":"b","S":"SPY","o":580.1,"h":580.4,"l":580.0,"c":580.3,"v":1200,"t":"2026-10-13T15:51:00Z"}]"#), t("2026-10-13T15:52:01Z"));
        let end = t("2026-10-13T15:52:00Z").timestamp_millis() as f64;
        assert_eq!(feed.take_ticks(), vec![Tick::Trade { sym: "SPY".into(), t: end, px: 580.3, size: 1200. }]);
    }

    #[test]
    fn quote_must_be_fresh_and_tight() {
        let now = t("2026-10-13T15:00:00Z");
        assert!(usable_quote(100., 100.05, now, now));
        assert!(!usable_quote(100., 101., now, now), "1% spread is too wide");
        assert!(!usable_quote(100., 99.9, now, now), "crossed");
        assert!(!usable_quote(0., 100., now, now));
        assert!(!usable_quote(100., 100.05, now - chrono::Duration::seconds(16), now));
    }
}

#[cfg(test)]
mod live_check {
    use super::*;
    /// Read-only handshake against the real stream (no orders): `cargo test --release -- --ignored stream_handshake`.
    #[tokio::test]
    #[ignore]
    async fn stream_handshake() {
        dotenvy::dotenv().ok();
        let keys = (std::env::var("APCA_API_KEY_ID").unwrap(), std::env::var("APCA_API_SECRET_KEY").unwrap());
        let (mut ws, _) = tokio_tungstenite::connect_async(URL).await.unwrap();
        ws.send(Message::text(json!({"action":"auth","key":keys.0,"secret":keys.1}).to_string())).await.unwrap();
        let mut seen = vec![];
        for _ in 0..4 {
            let Ok(Some(Ok(Message::Text(t)))) = tokio::time::timeout(Duration::from_secs(10), ws.next()).await else { break };
            let t = t.to_string();
            if parse(&t).contains(&Msg::Authenticated) {
                // The production subscription for 30 symbols (the free plan's cap); a 405 here means it does not fit.
                let syms: Vec<String> = ["SPY", "QQQ", "IWM", "DIA", "XLK", "XLF", "XLE", "XLV", "XLY", "XLP", "XLI", "XLU", "XLB", "XLRE", "XLC",
                    "AAPL", "MSFT", "NVDA", "AMZN", "GOOGL", "META", "TSLA", "AMD", "AVGO", "JPM", "NFLX", "COST", "WMT", "XOM", "UNH"].map(String::from).to_vec();
                ws.send(Message::text(Feed::default().subscription(&syms).to_string())).await.unwrap();
            }
            seen.push(t.chars().take(120).collect::<String>());
            if seen.last().unwrap().contains("subscription") { break; }
        }
        let _ = ws.close(None).await;
        println!("{seen:#?}");
        assert!(seen.iter().any(|m| m.contains("subscription")), "{seen:?}");
    }
}
