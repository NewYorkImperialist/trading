// Real retail order flow for the simulated US-stock wholesaler (`citadel_us`, src/wholesale.rs). Simulated only:
// every Alpaca call here is a market-data GET on data.alpaca.markets; nothing places orders. Spec, measurements and
// limitations: docs/real-retail-flow.md (§6 "Mode A" is what this implements). Python reference: python/retail_flow.py
// (identification and signing) and python/retail_toxicity.py (danger model); tests/fixtures/retail_toxicity_cases.json
// holds Python's numbers and `cargo test retail_flow` checks them.
//
// 1. Poller. During the session, every 10 s, GET /v2/stocks/trades?feed=sip for the wholesaler's names over
//    [cursor, now − 905 s) (the free plan refuses SIP data newer than 900 s), following next_page_token. Pages are
//    parsed into typed rows borrowed from the response bytes (no serde_json::Value) and reduced at once to retail
//    candidates: exchange D (FINRA TRF), conditions only " ", "@", "I", sub-penny price.
// 2. Signing (in wholesale.rs, at the print's own time on the delayed clock): Barber, Huang, Jorion, Odean & Schwarz
//    (2024) midpoint rule against the IEX quote the wholesaler already keeps (Mode A: no extra requests) when it is
//    at its tightest spread of the last minute (likely the NBBO); otherwise BJZZ (Boehmer, Jones, Zhang & Zhang 2021),
//    on the half-penny grid in names quoted in half-pennies. Half-penny ticks: since the Rule 612
//    amendments, midpoint crosses in tick-constrained names print at x.xx25 / x.xx75, which BJZZ reads as retail;
//    such prints are dropped unless the signing quote is wider than a cent (where they sit clearly off the midpoint).
// 3. Danger: the exported logistic model (P(markout at +30 s < −5 bp)), a volatility gauge rather than a direction
//    signal; the wholesaler uses it for risk (limits, hedging, price-improvement cut), never to route orders away.
// Rate budget: the key is SHARED with the live stock bot (200 req/min in all; the options desk uses ~10). This poller
// spaces requests ≥ 3 s apart (≤ 20/min; ~6/min in steady state), backs off exponentially on 429, pauses until the
// reset when X-Ratelimit-Remaining < 40, and skips ahead (never bursts) when it falls more than 60 s behind.
use serde::Deserialize;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::OnceLock;

/// The wholesaler's clock runs this far behind live in real-flow mode (the SIP delay is 900 s, plus margin).
pub const DELAY_MS: i64 = 905_000;
/// Poll every 10 s; never more than one request per 3 s (≤ 20 requests/min).
pub const POLL_MS: i64 = 10_000;
pub const MIN_GAP_MS: i64 = 3_000;
/// A window covers at most this much tape (after a short stall it catches up in one or two windows, not a burst).
pub const MAX_WINDOW_MS: i64 = 20_000;
/// Falling further behind than this means skip ahead (and the wholesaler falls back to synthetic flow meanwhile).
pub const BEHIND_MS: i64 = 60_000;
/// Pause until the rate-limit reset when the key's remaining requests this minute drop below this.
pub const REMAINING_FLOOR: i64 = 40;
/// A window needing more pages than this is abandoned and skipped (bounded work at the opening burst).
pub const MAX_PAGES: u32 = 8;
const DATA: &str = "https://data.alpaca.markets";
/// Regular-sale and odd-lot conditions only (drops derivatively priced "4", average price "W", extended hours "T"...).
pub const OK_COND: [&str; 3] = [" ", "@", "I"];

// ---------------------------------------------------------------------------------------------------------------
// Identification and signing (pure; mirrors python/retail_flow.py)
// ---------------------------------------------------------------------------------------------------------------

/// Z = 100 · mod(p, 0.01), the fraction of a cent in [0, 1), robust to float noise.
pub fn subpenny(p: f64) -> f64 {
    let c = (p * 100. * 1e6).round() / 1e6;
    let z = ((c - c.floor()) * 1e6).round() / 1e6;
    if !(1e-6..=1. - 1e-6).contains(&z) { 0. } else { z }
}
/// BJZZ (2021): +1 retail buy for Z in (0.6, 1), −1 retail sell for Z in (0, 0.4), else 0.
pub fn bjzz_sign(p: f64) -> i8 {
    let z = subpenny(p);
    if z > 0.6 && z < 1. { 1 } else if z > 0. && z < 0.4 { -1 } else { 0 }
}
/// BJZZ on the quoting grid: in a name quoted in half-pennies (Rule 612, since Nov 2025) a retail buy improved from a
/// x.xx5 ask lands at Z ≈ 0.3–0.5, which plain BJZZ calls a sell or leaves out. The same rule on the half-penny
/// grid (Z' = position within the half-penny) signs it right. A Mode-A extension; Python's BJZZ is the penny form.
pub fn bjzz_sign_grid(p: f64, half_penny: bool) -> i8 {
    if !half_penny {
        return bjzz_sign(p);
    }
    let z = subpenny(p) * 2.;
    let z = ((z - z.floor()) * 1e6).round() / 1e6;
    if !(1e-6..=1. - 1e-6).contains(&z) { 0 } else if z > 0.6 { 1 } else if z < 0.4 { -1 } else { 0 }
}
/// BHJOS (2024): position in the NBBO above 60% → +1, below 40% → −1, else (or no two-sided quote) 0. Prints outside
/// the NBBO keep the side they're on.
pub fn mid_sign(p: f64, bid: f64, ask: f64) -> i8 {
    let w = ask - bid;
    if !(bid > 0. && ask > 0. && w > 0.) {
        return 0;
    }
    let pos = (p - bid) / w;
    if pos > 0.6 { 1 } else if pos < 0.4 { -1 } else { 0 }
}
pub fn ok_conditions<S: AsRef<str>>(c: &[S]) -> bool {
    c.iter().all(|x| OK_COND.contains(&x.as_ref()))
}
/// A retail candidate: TRF print (exchange D), regular/odd-lot conditions only, sub-penny price.
pub fn is_candidate<S: AsRef<str>>(x: &str, conds: &[S], p: f64) -> bool {
    x == "D" && ok_conditions(conds) && subpenny(p) > 0.
}
/// x.xx25 or x.xx75: the midpoint of a half-penny-wide quote (Rule 612 tick for tick-constrained names since Nov 2025).
pub fn half_penny_cross(p: f64) -> bool {
    let z = subpenny(p);
    (z - 0.25).abs() < 1e-6 || (z - 0.75).abs() < 1e-6
}

// ---------------------------------------------------------------------------------------------------------------
// Danger model (python/retail_toxicity.py export, embedded like src/fv/)
// ---------------------------------------------------------------------------------------------------------------

pub const NF: usize = 15;
pub const FEATURES: [&str; NF] = ["log_size", "rel_size", "odd_lot", "log_spread_bps", "signed_qimb", "log_rv_5m_bps", "signed_mom_30s_bps",
    "signed_mom_5m_bps", "signed_rimb_60s", "log_rate_60s", "tod", "open_15m", "close_15m", "is_etf", "edge_bps"];
pub const MODEL_JSON: &str = include_str!("fv/retail-toxicity-v1.json");
/// Features whose distribution depends on the NBBO source (or on our own pricing): in Mode A the NBBO is an IEX
/// proxy, so the doc says to recompute their mean/std on Mode-A data. They are re-standardised online (Welford, past
/// orders only) once RECENTRE_N orders have been seen; until then the training statistics are used.
pub const RECENTRE: [usize; 4] = [3, 4, 5, 14];
pub const RECENTRE_N: f64 = 500.;

#[derive(Debug, Clone)]
pub struct ToxModel {
    pub version: String,
    pub mean: [f64; NF],
    pub std: [f64; NF],
    pub clip: f64,
    pub danger: [f64; NF + 1],
    /// Move head: bias + one weight per entry of `move_idx`.
    pub mv: Vec<f64>,
    pub move_idx: Vec<usize>,
    pub etfs: Vec<String>,
    pub ewma_n: f64,
    pub auc: f64,
}
#[derive(Deserialize)]
struct ModelFile {
    version: String,
    features: Vec<String>,
    mean: Vec<f64>,
    std: Vec<f64>,
    clip: f64,
    danger: Head,
    #[serde(rename = "move")]
    mv: Head,
    etfs: Vec<String>,
    ewma_n: f64,
    #[serde(default)]
    oos: Option<Oos>,
}
#[derive(Deserialize)]
struct Head {
    features: Vec<String>,
    coef: Vec<f64>,
}
#[derive(Deserialize)]
struct Oos {
    danger_auc: f64,
}
impl ToxModel {
    pub fn from_json(s: &str) -> Option<ToxModel> {
        let m: ModelFile = serde_json::from_str(s).ok()?;
        if m.features != FEATURES || m.danger.features != FEATURES || m.danger.coef.len() != NF + 1 || m.mean.len() != NF || m.std.len() != NF {
            return None;
        }
        let move_idx: Option<Vec<usize>> = m.mv.features.iter().map(|f| FEATURES.iter().position(|x| x == f)).collect();
        let move_idx = move_idx?;
        if m.mv.coef.len() != move_idx.len() + 1 {
            return None;
        }
        Some(ToxModel {
            version: m.version, mean: m.mean.try_into().ok()?, std: m.std.try_into().ok()?, clip: m.clip, danger: m.danger.coef.try_into().ok()?,
            mv: m.mv.coef, move_idx, etfs: m.etfs, ewma_n: m.ewma_n, auc: m.oos.map(|o| o.danger_auc).unwrap_or(f64::NAN),
        })
    }
    /// (danger, move_bps) for one raw feature row: z = clip((x − mean)/std, ±clip); danger = σ(c₀ + c·z).
    #[allow(dead_code)] // used by tests (parity with Python)
    pub fn score(&self, x: &[f64; NF]) -> (f64, f64) {
        self.score_with(x, &self.mean, &self.std)
    }
    pub fn score_with(&self, x: &[f64; NF], mean: &[f64; NF], std: &[f64; NF]) -> (f64, f64) {
        let z: Vec<f64> = (0..NF).map(|i| ((x[i] - mean[i]) / std[i]).clamp(-self.clip, self.clip)).collect();
        let lin = self.danger[0] + (0..NF).map(|i| self.danger[i + 1] * z[i]).sum::<f64>();
        let mv = self.mv[0] + self.move_idx.iter().enumerate().map(|(k, &i)| self.mv[k + 1] * z[i]).sum::<f64>();
        (1. / (1. + (-lin).exp()), mv)
    }
    pub fn is_etf(&self, sym: &str) -> bool {
        self.etfs.iter().any(|e| e == sym)
    }
}
pub fn model() -> &'static ToxModel {
    static M: OnceLock<ToxModel> = OnceLock::new();
    M.get_or_init(|| ToxModel::from_json(MODEL_JSON).expect("embedded retail-toxicity model"))
}

/// Online mean/std of the Mode-A features (Welford), for the RECENTRE features.
#[derive(Clone, Debug, Default)]
pub struct Recentre {
    pub n: f64,
    mean: [f64; NF],
    m2: [f64; NF],
}
impl Recentre {
    /// The (mean, std) to score with: training statistics, with the RECENTRE ones replaced once warmed up.
    pub fn stats(&self, m: &ToxModel) -> ([f64; NF], [f64; NF]) {
        let (mut mean, mut std) = (m.mean, m.std);
        if self.n >= RECENTRE_N {
            for &i in &RECENTRE {
                let sd = (self.m2[i] / (self.n - 1.)).sqrt();
                if sd > 1e-9 {
                    (mean[i], std[i]) = (self.mean[i], sd);
                }
            }
        }
        (mean, std)
    }
    pub fn push(&mut self, x: &[f64; NF]) {
        self.n += 1.;
        for i in 0..NF {
            let d = x[i] - self.mean[i];
            self.mean[i] += d / self.n;
            self.m2[i] += d * (x[i] - self.mean[i]);
        }
    }
}

/// Map a danger probability to a 0–1 risk level: 0 at or below `lo` (about the median print), 1 at `hi` (about the
/// top decile of training scores, whose adverse rate was ~32%).
pub fn risk(danger: f64, lo: f64, hi: f64) -> f64 {
    ((danger - lo) / (hi - lo)).clamp(0., 1.)
}

/// Per-name retail-flow state for the past-only features: an EWMA of log size over the session's previous signed
/// prints and the last 60 s of (time, signed size). Reset each session.
#[derive(Clone, Debug, Default)]
pub struct FlowState {
    ewma: Option<f64>,
    recent: VecDeque<(f64, f64, f64)>, // (t ms, size, signed size)
}
/// What the name's earlier prints say at a new print: the EWMA of log size before it, Σ signed size / Σ size and
/// the count over (t − 60 s, t).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Prior {
    pub ewma: f64,
    pub imb: f64,
    pub cnt: f64,
}
impl FlowState {
    pub fn observe(&mut self, t: f64, sign: f64, size: f64, ewma_n: f64) -> Prior {
        let l = size.max(1.).ln();
        let ewma = *self.ewma.get_or_insert(l);
        let a = 2. / (ewma_n + 1.);
        self.ewma = Some(ewma + a * (l - ewma));
        while self.recent.front().is_some_and(|r| r.0 <= t - 60_000.) {
            self.recent.pop_front();
        }
        let (tot, net) = self.recent.iter().fold((0., 0.), |(a, b), r| (a + r.1, b + r.2));
        let cnt = self.recent.len() as f64;
        self.recent.push_back((t, size, sign * size));
        Prior { ewma, imb: if tot > 0. { net / tot.max(1.) } else { 0. }, cnt }
    }
    pub fn reset(&mut self) {
        self.ewma = None;
        self.recent.clear();
    }
    pub fn mem_bytes(&self) -> usize {
        self.recent.capacity() * 24
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Delayed-SIP pages: typed, borrowed parsing reduced to retail candidates
// ---------------------------------------------------------------------------------------------------------------

/// One retail candidate print (24–32 bytes): time (ms), name index, price, shares, odd-lot flag.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RealPrint {
    pub t: f64,
    pub sym: u16,
    pub px: f64,
    pub qty: f64,
    pub odd: bool,
}

#[derive(Deserialize)]
struct Page<'a> {
    #[serde(borrow, default)]
    trades: Option<BTreeMap<Cow<'a, str>, Vec<SipTrade<'a>>>>,
    #[serde(default)]
    next_page_token: Option<String>,
}
#[derive(Deserialize)]
struct SipTrade<'a> {
    #[serde(borrow)]
    t: Cow<'a, str>,
    p: f64,
    #[serde(default)]
    s: f64,
    #[serde(borrow, default)]
    x: Cow<'a, str>,
    #[serde(borrow, default)]
    c: Option<Vec<Cow<'a, str>>>,
}
#[derive(Debug, Default, PartialEq)]
pub struct PageOut {
    pub prints: Vec<RealPrint>,
    pub token: Option<String>,
    pub trades: usize,
    pub cands: usize,
}
pub fn ts_ns(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(s).ok()?.timestamp_nanos_opt()
}
/// Parse one /v2/stocks/trades page and keep the retail candidates with start ≤ t < end (ns) inside the session.
pub fn parse_page(body: &[u8], index: &HashMap<String, u16>, start_ns: i64, end_ns: i64, session_ms: (i64, i64)) -> Result<PageOut, String> {
    let page: Page = serde_json::from_slice(body).map_err(|e| format!("json: {e}"))?;
    let mut out = PageOut { token: page.next_page_token.filter(|t| !t.is_empty()), ..Default::default() };
    for (sym, rows) in page.trades.unwrap_or_default() {
        let Some(&k) = index.get(sym.as_ref()) else { continue };
        out.trades += rows.len();
        for r in rows {
            let conds = r.c.as_deref().unwrap_or(&[]);
            if !is_candidate(&r.x, conds, r.p) || r.s <= 0. {
                continue;
            }
            let Some(t) = ts_ns(&r.t) else { continue };
            let ms = t as f64 / 1e6;
            if t < start_ns || t >= end_ns || ms < session_ms.0 as f64 || ms >= session_ms.1 as f64 {
                continue;
            }
            out.cands += 1;
            out.prints.push(RealPrint { t: ms, sym: k, px: r.p, qty: r.s, odd: conds.iter().any(|c| c.as_ref() == "I") });
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------------------------
// Poller state machine (sync, unit-tested) and its async driver
// ---------------------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct Req {
    pub start_ns: i64,
    pub end_ns: i64,
    pub token: Option<String>,
}
impl Req {
    pub fn query(&self, symbols: &str) -> Vec<(&'static str, String)> {
        let iso = |ns: i64| {
            chrono::DateTime::from_timestamp(ns.div_euclid(1_000_000_000), ns.rem_euclid(1_000_000_000) as u32)
                .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true))
                .unwrap_or_default()
        };
        let mut q = vec![("symbols", symbols.to_string()), ("start", iso(self.start_ns)), ("end", iso(self.end_ns)), ("feed", "sip".into()),
            ("limit", "10000".into()), ("sort", "asc".into())];
        if let Some(t) = &self.token {
            q.push(("page_token", t.clone()));
        }
        q
    }
}
#[derive(Debug)]
pub enum FetchErr {
    RateLimited,
    Auth(u16),
    Other(String),
}
struct Window {
    start_ns: i64,
    end_ns: i64,
    token: Option<String>,
    buf: Vec<RealPrint>,
    pages: u32,
}

/// Poller state. `ready` holds complete, time-ordered windows of prints for the wholesaler to take.
pub struct Sip {
    pub syms: Vec<String>,
    pub index: HashMap<String, u16>,
    pub session: Option<(i64, i64)>,
    pub cursor_ns: Option<i64>,
    window: Option<Window>,
    pub ready: Vec<RealPrint>,
    pub times: VecDeque<i64>,
    pub total: u64,
    pub n429: u64,
    pub errors: u64,
    pub fails: u32,
    pub backoff_until: i64,
    pub last_req: i64,
    pub remaining: Option<i64>,
    pub status: &'static str,
    pub last_error: Option<String>,
    pub gaps: u64,
    pub gap_s: f64,
    pub abandoned: u64,
    pub last_ok: Option<i64>,
    pub trades_seen: u64,
    pub cands_seen: u64,
    pub pages_last: u32,
    pub max_buf: usize,
}
impl Sip {
    pub fn new(syms: &[String]) -> Sip {
        Sip {
            syms: syms.to_vec(), index: syms.iter().enumerate().map(|(i, s)| (s.clone(), i as u16)).collect(), session: None, cursor_ns: None, window: None,
            ready: vec![], times: VecDeque::new(), total: 0, n429: 0, errors: 0, fails: 0, backoff_until: 0, last_req: i64::MIN / 2, remaining: None,
            status: "idle", last_error: None, gaps: 0, gap_s: 0., abandoned: 0, last_ok: None, trades_seen: 0, cands_seen: 0, pages_last: 0, max_buf: 0,
        }
    }
    /// Live tape we may ask for: now − 905 s, never past the close (ns).
    fn end_target(&self, now: i64) -> Option<i64> {
        let (open, close) = self.session?;
        let e = (now - DELAY_MS).min(close);
        (e > open).then_some(e * 1_000_000)
    }
    /// A new (or no) session: forget the old cursor.
    pub fn set_session(&mut self, s: Option<(i64, i64)>) {
        if s != self.session {
            self.session = s;
            self.cursor_ns = None;
            self.window = None;
            self.ready.clear();
        }
    }
    /// Everything before this time (ms) has been fetched and handed over (None before the first window).
    pub fn through_ms(&self) -> Option<f64> {
        self.cursor_ns.map(|c| c as f64 / 1e6)
    }
    /// Real flow is usable: polling, not refused, and no more than BEHIND_MS behind the delayed clock.
    pub fn healthy(&self, now: i64) -> bool {
        let slack = (BEHIND_MS + POLL_MS) * 1_000_000;
        match (self.end_target(now), self.cursor_ns, self.session) {
            (Some(e), Some(c), _) => self.status != "auth" && e - c <= slack,
            // The session's first window is on its way: wait for it rather than switch to synthetic flow.
            (Some(e), None, Some((open, _))) => self.status != "auth" && e - open * 1_000_000 <= slack,
            _ => false,
        }
    }
    pub fn req_min(&self, now: i64) -> usize {
        self.times.iter().filter(|t| **t > now - 60_000).count()
    }
    /// The next request to send now, if any (counts it against the budget). Skips ahead when far behind.
    pub fn next_request(&mut self, now: i64) -> Option<Req> {
        let end = self.end_target(now)?;
        if now < self.backoff_until || now < self.last_req + MIN_GAP_MS {
            return None;
        }
        if self.window.is_none() {
            let (open, close) = self.session?;
            let (open, close) = (open * 1_000_000, close * 1_000_000);
            let mut c = self.cursor_ns.unwrap_or_else(|| open.max(end - POLL_MS * 1_000_000));
            if c >= close {
                self.status = "done";
                return None;
            }
            if end - c > BEHIND_MS * 1_000_000 {
                // Never burst to catch up: skip the gap (logged) and carry on from just behind the delayed clock.
                let skip_to = end - POLL_MS * 1_000_000;
                self.gaps += 1;
                self.gap_s += (skip_to - c) as f64 / 1e9;
                println!("us wholesaler: SIP poller {:.0} s behind; skipping ahead", (end - c) as f64 / 1e9);
                c = skip_to;
                self.cursor_ns = Some(c);
            }
            self.cursor_ns.get_or_insert(c);
            if end - c < POLL_MS * 1_000_000 {
                return None;
            }
            self.window = Some(Window { start_ns: c, end_ns: end.min(c + MAX_WINDOW_MS * 1_000_000), token: None, buf: vec![], pages: 0 });
        }
        let w = self.window.as_ref()?;
        self.last_req = now;
        self.total += 1;
        self.times.push_back(now);
        while self.times.front().is_some_and(|t| *t <= now - 60_000) {
            self.times.pop_front();
        }
        Some(Req { start_ns: w.start_ns, end_ns: w.end_ns, token: w.token.clone() })
    }
    /// Rate-limit headers (any response): pause until the reset when the shared key is nearly used up this minute.
    pub fn saw_headers(&mut self, now: i64, remaining: Option<i64>, reset_s: Option<i64>) {
        if let Some(r) = remaining {
            self.remaining = Some(r);
            if r < REMAINING_FLOOR {
                let until = reset_s.map(|s| s * 1000 + 1000).unwrap_or(now + 60_000).clamp(now + 1000, now + 60_000);
                self.backoff_until = self.backoff_until.max(until);
            }
        }
    }
    pub fn on_page(&mut self, now: i64, page: PageOut) {
        let Some(w) = self.window.as_mut() else { return };
        self.trades_seen += page.trades as u64;
        self.cands_seen += page.cands as u64;
        w.buf.extend(page.prints);
        w.pages += 1;
        self.max_buf = self.max_buf.max(w.buf.len());
        (self.fails, self.status, self.last_ok) = (0, "ok", Some(now));
        match page.token {
            Some(t) if w.pages < MAX_PAGES => w.token = Some(t),
            Some(_) => {
                // Too many pages for one window: drop it (a partial window would be biased by symbol order) and move on.
                let w = self.window.take().unwrap();
                self.abandoned += 1;
                self.gaps += 1;
                self.gap_s += (w.end_ns - w.start_ns) as f64 / 1e9;
                self.cursor_ns = Some(w.end_ns);
            }
            None => {
                let mut w = self.window.take().unwrap();
                w.buf.sort_by(|a, b| a.t.total_cmp(&b.t).then(a.sym.cmp(&b.sym)));
                self.pages_last = w.pages;
                self.ready.append(&mut w.buf);
                self.cursor_ns = Some(w.end_ns);
            }
        }
    }
    pub fn on_error(&mut self, now: i64, e: FetchErr) {
        self.fails += 1;
        match e {
            FetchErr::RateLimited => {
                self.n429 += 1;
                let wait = (30_000i64 << (self.fails - 1).min(3)).min(300_000);
                self.backoff_until = self.backoff_until.max(now + wait);
                self.status = "backoff";
                if self.n429 == 1 || self.n429 % 10 == 0 {
                    println!("us wholesaler: 429 from Alpaca (shared key); SIP polls paused {} s, synthetic flow meanwhile", wait / 1000);
                }
            }
            FetchErr::Auth(code) => {
                self.errors += 1;
                self.backoff_until = now + 300_000;
                self.status = "auth";
                self.window = None;
                self.last_error = Some(format!("refused {code}"));
                println!("us wholesaler: delayed SIP trades refused ({code}); synthetic flow, retrying in 5 min");
            }
            FetchErr::Other(m) => {
                self.errors += 1;
                let wait = (10_000i64 << (self.fails - 1).min(4)).min(120_000);
                self.backoff_until = now + wait;
                self.status = "error";
                if self.errors <= 5 || self.errors % 50 == 0 {
                    println!("us wholesaler: SIP poll failed ({m})");
                }
                self.last_error = Some(m);
            }
        }
    }
    pub fn take_ready(&mut self) -> Vec<RealPrint> {
        std::mem::take(&mut self.ready)
    }
    pub fn mem_bytes(&self) -> usize {
        self.ready.capacity() * std::mem::size_of::<RealPrint>() + self.window.as_ref().map_or(0, |w| w.buf.capacity() * std::mem::size_of::<RealPrint>())
    }
}

/// One market-data GET of trades. Keys come from the environment on each call and are never logged.
/// The body is parsed by `f` while borrowed (typed rows, no copy) and dropped right after.
async fn fetch<T>(client: &reqwest::Client, q: &[(&str, String)], f: impl FnOnce(&[u8]) -> Result<T, String>) -> (Option<i64>, Option<i64>, Result<T, FetchErr>) {
    let (Ok(k), Ok(s)) = (std::env::var("APCA_API_KEY_ID"), std::env::var("APCA_API_SECRET_KEY")) else { return (None, None, Err(FetchErr::Auth(0))) };
    let r = match client.get(format!("{DATA}/v2/stocks/trades")).query(q).header("APCA-API-KEY-ID", k).header("APCA-API-SECRET-KEY", s).send().await {
        Ok(r) => r,
        Err(e) => return (None, None, Err(FetchErr::Other(if e.is_timeout() { "timeout".into() } else if e.is_connect() { "connect".into() } else { "network".into() }))),
    };
    let h = |n: &str| r.headers().get(n).and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse::<i64>().ok());
    let (rem, reset) = (h("x-ratelimit-remaining"), h("x-ratelimit-reset"));
    let st = r.status().as_u16();
    let res = if st == 429 {
        Err(FetchErr::RateLimited)
    } else if st == 401 || st == 403 {
        Err(FetchErr::Auth(st))
    } else if !r.status().is_success() {
        Err(FetchErr::Other(format!("HTTP {st}")))
    } else {
        match r.bytes().await {
            Ok(b) => f(&b).map_err(FetchErr::Other),
            Err(_) => Err(FetchErr::Other("body".into())),
        }
    };
    (rem, reset, res)
}

/// The poller task: one request at a time, paced and backed off by `Sip`. Errors are recorded, never propagated.
pub async fn run(sip: std::sync::Arc<std::sync::Mutex<Sip>>, session: impl Fn(chrono::DateTime<chrono::Utc>) -> Option<(i64, i64)>) {
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .connect_timeout(std::time::Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("TradingLab research")
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            println!("us wholesaler: no HTTP client for SIP trades ({e}); synthetic flow only");
            return;
        }
    };
    let symbols = sip.lock().unwrap().syms.join(",");
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(500));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        let now = chrono::Utc::now();
        let n = now.timestamp_millis();
        let (req, index, sess) = {
            let mut s = sip.lock().unwrap();
            s.set_session(session(now));
            if s.end_target(n).is_none() && s.status != "auth" {
                s.status = "idle";
            }
            (s.next_request(n), s.index.clone(), s.session)
        };
        let (Some(req), Some(sess)) = (req, sess) else { continue };
        let (rem, reset, parsed) = fetch(&client, &req.query(&symbols), |b| parse_page(b, &index, req.start_ns, req.end_ns, sess)).await;
        let mut s = sip.lock().unwrap();
        let t = chrono::Utc::now().timestamp_millis();
        s.saw_headers(t, rem, reset);
        match parsed {
            Ok(p) => s.on_page(t, p),
            Err(e) => s.on_error(t, e),
        }
    }
}

// ================================================================================================================
// Tests
// ================================================================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn retail_flow_subpenny_and_signs_match_python() {
        // Same cases as tests/test_retail_flow.py.
        for (p, z) in [(100.0012, 0.12), (100.0088, 0.88), (100.005, 0.5), (100.01, 0.), (778.6696, 0.96), (0.29, 0.), (12.3456, 0.56)] {
            assert!((subpenny(p) - z).abs() < 1e-6, "{p}: {}", subpenny(p));
        }
        assert_eq!(subpenny(0.1 + 0.2), 0.);
        assert_eq!(subpenny(1186.69 + 1e-10), 0.);
        let p = [50.0001, 50.0039, 50.004, 50.005, 50.006, 50.0061, 50.0099, 50.00, 50.01];
        assert_eq!(p.map(bjzz_sign), [-1, -1, 0, 0, 0, 1, 1, 0, 0]);
        assert!(is_candidate("D", &[" ", "I"], 10.0012));
        assert!(!is_candidate("N", &[" "], 10.0012));
        assert!(!is_candidate("D", &[" "], 10.01));
        assert!(!is_candidate("D", &[" ", "4", "I"], 10.0012));
        assert!(!is_candidate("D", &[" ", "T"], 10.0012));
        assert!(is_candidate::<&str>("D", &[], 10.0012));
        // BHJOS: 60/40 bands, the middle unsigned, no quote unsigned, outside the NBBO keeps its side.
        let p = [100.0012, 100.0399, 100.045, 100.0555, 100.0601, 100.0988, 100.1012, 99.9988];
        assert_eq!(p.map(|x| mid_sign(x, 100.00, 100.10)), [-1, -1, 0, 0, 1, 1, 1, -1]);
        // BJZZ mis-signs on a wide spread; BHJOS uses the midpoint.
        assert_eq!((bjzz_sign(100.0812), mid_sign(100.0812, 100.0, 100.1)), (-1, 1));
        assert_eq!((bjzz_sign(100.0288), mid_sign(100.0288, 100.0, 100.1)), (1, -1));
        assert_eq!((mid_sign(10.0012, 0., 10.01), mid_sign(10.0012, 10.01, 10.01), mid_sign(10.0012, f64::NAN, 10.02)), (0, 0, 0));
        // The half-penny trap: midpoint crosses of a 0.5¢ quote.
        assert!(half_penny_cross(180.0025) && half_penny_cross(180.0075) && !half_penny_cross(180.005) && !half_penny_cross(180.0026));
        assert_eq!(bjzz_sign(180.0025), -1, "BJZZ reads a half-penny midpoint cross as a retail sell");
        assert_eq!(mid_sign(180.0025, 180.00, 180.005), 0, "BHJOS leaves it unsigned against the real NBBO");
        // On the half-penny grid: a buy improved 2 ticks of $0.0001 from 180.005, a sell improved from 180.000 or 180.005.
        assert_eq!((bjzz_sign(180.0048), bjzz_sign_grid(180.0048, true)), (0, 1));
        assert_eq!((bjzz_sign(180.0036), bjzz_sign_grid(180.0036, true)), (-1, 1));
        assert_eq!((bjzz_sign_grid(180.0003, true), bjzz_sign_grid(180.0053, true)), (-1, -1));
        assert_eq!((bjzz_sign_grid(180.005, true), bjzz_sign_grid(180.0025, true), bjzz_sign_grid(180.01, true)), (0, 0, 0));
        assert_eq!(bjzz_sign_grid(100.0088, false), bjzz_sign(100.0088));
    }

    #[test]
    fn retail_flow_danger_model_matches_python() {
        let fx: Value = serde_json::from_str(include_str!("../tests/fixtures/retail_toxicity_cases.json")).unwrap();
        let embedded: Value = serde_json::from_str(MODEL_JSON).unwrap();
        assert_eq!(fx["model"], embedded, "src/fv/retail-toxicity-v1.json is the fixture's model");
        let m = model();
        assert!(m.auc > 0.7 && m.auc < 0.8, "oos AUC {}", m.auc);
        let cases = fx["cases"].as_array().unwrap();
        assert_eq!(cases.len(), 40);
        for c in cases {
            let x: [f64; NF] = c["x"].as_array().unwrap().iter().map(|v| v.as_f64().unwrap()).collect::<Vec<_>>().try_into().unwrap();
            let (d, mv) = m.score(&x);
            let (ed, em) = (c["danger"].as_f64().unwrap(), c["move_bps"].as_f64().unwrap());
            assert!((d - ed).abs() < 1e-9, "{}: danger {d} vs {ed}", c["sym"]);
            assert!((mv - em).abs() < 1e-9, "{}: move {mv} vs {em}", c["sym"]);
        }
        // Volatility drives it: the same print scores higher with a larger 5-minute realised vol.
        let mut x = m.mean;
        let lo = m.score(&x).0;
        x[5] += 2. * m.std[5];
        assert!(m.score(&x).0 > lo * 2.);
        assert!(m.is_etf("SPY") && !m.is_etf("AAPL"));
    }

    #[test]
    fn retail_flow_state_matches_python_window_sums() {
        // ewma_prev and window_sums from python/retail_toxicity.py on a small sequence.
        let pts = [(0., 1., 10.), (10_000., -1., 30.), (30_000., 1., 5.), (65_000., 1., 100.), (70_000., -1., 1.)];
        let mut st = FlowState::default();
        let a = 2. / 501.;
        let mut m = (10f64).ln();
        let mut got = vec![];
        for (t, s, q) in pts {
            got.push(st.observe(t, s, q, 500.));
        }
        for (k, (_, _, q)) in pts.iter().enumerate() {
            assert!((got[k].ewma - m).abs() < 1e-12);
            m += a * (q.max(1f64).ln() - m);
        }
        assert_eq!(got[0], Prior { ewma: 10f64.ln(), imb: 0., cnt: 0. });
        assert!((got[2].imb - (10. - 30.) / 40.).abs() < 1e-12 && got[2].cnt == 2.);
        // At 65 s the print at 0 s has left the window (t[j] > t − 60 s strictly), 10 s and 30 s remain.
        assert!((got[3].imb - (-30. + 5.) / 35.).abs() < 1e-12 && got[3].cnt == 2.);
        // At 70 s the 10 s print sits exactly at t − 60 s: out.
        assert!((got[4].imb - (5. + 100.) / 105.).abs() < 1e-12 && got[4].cnt == 2.);
    }

    #[test]
    fn retail_flow_parses_alpaca_pages_into_candidates() {
        let body = include_bytes!("../tests/fixtures/sip_trades_page.json");
        let raw: Value = serde_json::from_slice(body).unwrap();
        let syms: Vec<String> = ["SPY", "QQQ", "AAPL", "NVDA", "TSLA", "LLY"].iter().map(|s| s.to_string()).collect();
        let index: HashMap<String, u16> = syms.iter().enumerate().map(|(i, s)| (s.clone(), i as u16)).collect();
        let open = 1_791_811_800_000i64; // 2026-10-12 13:30 UTC
        let out = parse_page(body, &index, 0, i64::MAX, (open, open + 23_400_000)).unwrap();
        assert!(out.token.is_some());
        // The same reduction done by hand on the generic JSON.
        let mut want = 0;
        let mut total = 0;
        for (_, rows) in raw["trades"].as_object().unwrap() {
            for r in rows.as_array().unwrap() {
                total += 1;
                let c: Vec<&str> = r["c"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
                want += is_candidate(r["x"].as_str().unwrap(), &c, r["p"].as_f64().unwrap()) as usize;
            }
        }
        assert_eq!((out.trades, out.cands, out.prints.len()), (total, want, want));
        assert!(want > 10 && want < total, "{want} of {total}");
        for p in &out.prints {
            assert!(subpenny(p.px) > 0. && p.t >= open as f64 + 60_000. && p.t < open as f64 + 62_000.);
        }
        assert!(out.prints.iter().any(|p| p.odd) && out.prints.iter().any(|p| !p.odd));
        // Window bounds are [start, end): a narrower window keeps fewer.
        let mid = (open + 61_000) * 1_000_000;
        let a = parse_page(body, &index, 0, mid, (open, open + 23_400_000)).unwrap();
        let b = parse_page(body, &index, mid, i64::MAX, (open, open + 23_400_000)).unwrap();
        assert_eq!(a.cands + b.cands, out.cands);
        // Unknown symbols are ignored; garbage is an error, not a panic.
        assert_eq!(parse_page(body, &HashMap::new(), 0, i64::MAX, (open, open + 23_400_000)).unwrap().cands, 0);
        assert!(parse_page(b"{\"trades\": 5}", &index, 0, i64::MAX, (open, open + 1)).is_err());
        assert_eq!(parse_page(b"{\"trades\": null, \"next_page_token\": null}", &index, 0, i64::MAX, (open, open + 1)).unwrap(), PageOut::default());
        assert_eq!(ts_ns("2026-10-12T13:31:00.313639936Z"), Some((open + 60_000) * 1_000_000 + 313_639_936));
    }

    /// Transient memory of one full page (10,000 trades, ~1.1 MB of JSON): run alone under /usr/bin/time -l,
    /// `cargo test --release retail_flow::tests::memory_sip_page -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn memory_sip_page() {
        let mut rows = vec![];
        for i in 0..10_000 {
            let (x, c, p) = if i % 3 == 0 { ("D", "[\"@\",\"I\"]", 180.0012 + (i % 50) as f64 * 0.01) } else { ("V", "[\"@\"]", 180.01) };
            rows.push(format!("{{\"t\":\"2026-10-12T13:31:{:02}.{:09}Z\",\"x\":\"{x}\",\"p\":{p:.4},\"s\":{},\"c\":{c},\"i\":{},\"z\":\"C\"}}", i / 1000, i * 1000, 1 + i % 7, 52983525029000u64 + i as u64));
        }
        let body = format!("{{\"trades\":{{\"NVDA\":[{}]}},\"next_page_token\":null}}", rows.join(","));
        let index: HashMap<String, u16> = [("NVDA".to_string(), 0u16)].into();
        let open = 1_791_811_800_000i64;
        let out = parse_page(body.as_bytes(), &index, 0, i64::MAX, (open, open + 23_400_000)).unwrap();
        println!("page {} bytes, {} trades, {} candidates kept ({} bytes)", body.len(), out.trades, out.cands, out.prints.capacity() * std::mem::size_of::<RealPrint>());
    }

    fn page(prints: usize, token: bool) -> PageOut {
        PageOut { prints: (0..prints).map(|i| RealPrint { t: i as f64, sym: 0, px: 1.0001, qty: 1., odd: true }).collect(), token: token.then(|| "x".into()), trades: prints, cands: prints }
    }

    #[test]
    fn retail_flow_poller_budget_backoff_and_skip_ahead() {
        let open = 1_791_811_800_000i64;
        let mut s = Sip::new(&["SPY".to_string()]);
        s.set_session(Some((open, open + 23_400_000)));
        // Before open + 905 s there is nothing to ask for. Just after, the first window counts as on its way; a
        // restart deep into the session has to fetch one before real flow is usable.
        assert!(s.next_request(open + 900_000).is_none());
        assert!(s.healthy(open + DELAY_MS + 5_000) && !s.healthy(open + DELAY_MS + 200_000));
        // Simulate 10 minutes at 1 call per 100 ms, every response complete: ≤ 20 requests in any minute, ~6 on average.
        let t0 = open + DELAY_MS + 30_000;
        let mut sent = vec![];
        let mut now = t0;
        while now < t0 + 600_000 {
            if let Some(r) = s.next_request(now) {
                assert!(r.end_ns <= (now - DELAY_MS) * 1_000_000, "never inside the 900 s SIP window");
                assert!(r.end_ns - r.start_ns <= MAX_WINDOW_MS * 1_000_000);
                sent.push(now);
                s.on_page(now, page(3, false));
            }
            now += 100;
        }
        let max_min = sent.iter().map(|t| sent.iter().filter(|u| **u >= *t && **u < t + 60_000).count()).max().unwrap();
        assert!(max_min <= 20 && sent.len() >= 55 && sent.len() <= 65, "{} requests, max {max_min}/min", sent.len());
        assert!(s.healthy(now));
        assert_eq!(s.take_ready().len(), 3 * sent.len());
        // Paging: the window stays put until its last page; prints are handed over only then.
        let now = now + POLL_MS;
        let r1 = s.next_request(now).unwrap();
        s.on_page(now, page(2, true));
        assert!(s.ready.is_empty());
        let r2 = s.next_request(now + MIN_GAP_MS).unwrap();
        assert_eq!((r2.start_ns, r2.end_ns, r2.token.as_deref()), (r1.start_ns, r1.end_ns, Some("x")));
        assert!(s.next_request(now + MIN_GAP_MS + 1).is_none(), "one request per 3 s at most");
        s.on_page(now + MIN_GAP_MS, page(2, false));
        assert_eq!(s.ready.len(), 4);
        assert_eq!(s.cursor_ns, Some(r1.end_ns));
        // 429: back off, keep the window, fall unhealthy after a minute, then skip ahead instead of bursting.
        let now = now + 20_000;
        let r = s.next_request(now).unwrap();
        s.on_error(now, FetchErr::RateLimited);
        assert!(s.next_request(now + 10_000).is_none());
        assert!(s.healthy(now + 30_000));
        assert!(!s.healthy(now + 120_000), "far behind: the wholesaler falls back to synthetic flow");
        // The retry after the backoff resumes the same window; then the next window skips the gap.
        let r_again = s.next_request(now + 30_000).unwrap();
        assert_eq!(r_again.start_ns, r.start_ns);
        s.on_page(now + 30_000, page(1, false));
        let later = now + 300_000;
        let r3 = s.next_request(later).unwrap();
        assert_eq!(s.gaps, 1);
        assert_eq!(r3.start_ns, (later - DELAY_MS - POLL_MS) * 1_000_000, "skipped ahead to just behind the delayed clock");
        s.on_page(later, page(0, false));
        assert!(s.healthy(later));
        // Remaining-requests header below 40: pause until the reset.
        s.saw_headers(later, Some(12), Some(later / 1000 + 20));
        assert!(s.next_request(later + 15_000).is_none());
        assert!(s.next_request(later + 22_000).is_some());
        s.saw_headers(later, Some(150), None);
        // 403: refused, unhealthy at once, retried after 5 minutes.
        s.on_error(later + 22_000, FetchErr::Auth(403));
        assert!(!s.healthy(later + 23_000));
        assert!(s.next_request(later + 200_000).is_none());
        assert!(s.next_request(later + 330_000).is_some());
        // Too many pages: the window is abandoned (counted as a gap), not half-used.
        let mut s = Sip::new(&["SPY".to_string()]);
        s.set_session(Some((open, open + 23_400_000)));
        let mut now = t0;
        for _ in 0..MAX_PAGES {
            while s.next_request(now).is_none() {
                now += 500;
            }
            s.on_page(now, page(5, true));
        }
        assert!(s.ready.is_empty() && s.abandoned == 1 && s.cursor_ns.is_some());
        // Request query: SIP feed, exact window, ascending, 10k page.
        let q = Req { start_ns: 1_791_811_860_313_639_936, end_ns: 1_791_811_870_000_000_000, token: Some("t".into()) }.query("SPY,QQQ");
        let get = |k: &str| q.iter().find(|x| x.0 == k).unwrap().1.clone();
        assert_eq!((get("feed"), get("limit"), get("sort"), get("page_token")), ("sip".into(), "10000".into(), "asc".into(), "t".into()));
        assert_eq!(get("start"), "2026-10-12T13:31:00.313639936Z");
        assert_eq!(get("end"), "2026-10-12T13:31:10.000000000Z");
    }
}
