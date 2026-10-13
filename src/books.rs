// Extra simulated stock books (no orders ever): buy-the-dip, top-2 momentum, YOLO, shorts only, pairs,
// challenger model, Patient (hourly, high bar), Swing (multi-day holds, carried overnight) and most-active scan. Pure
// selection logic lives here; day.rs runs the books.
use chrono::{DateTime, Datelike, Duration, Timelike, Utc};
use chrono_tz::{America::New_York, Tz};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::SystemTime;

/// Keys, plain names and descriptions of every simulated book, for the dashboard (`books_meta`).
pub const META: [(&str, &str, &str); 14] = [
    ("random", "Random picks", "The bot's own scores shuffled across symbols: same timing, same policy, no skill"),
    ("dip", "Buy the dip", "Holds the 5 worst trailing 60-minute performers, 10% each, re-picked every 15 minutes"),
    ("top2", "Top-2 momentum", "Holds the 2 best trailing 60-minute performers, 25% each, re-picked every 15 minutes"),
    ("yolo", "YOLO", "The bot's scores at 2x gross: top 5 long and bottom 5 short, 20% each, borrow cost charged"),
    ("short", "Shorts only", "Shorts the 5 lowest-scoring symbols, 10% each: the live forward test of short selling"),
    ("pairs", "Pairs", "10 correlated pairs, 20-day hedge; enters when the spread is 2.5 sigma stretched, exits when it closes"),
    ("challenger", "Challenger model", "models/day-challenger.json (nightly retrain) through the bot's exact policy"),
    ("challenger_cal", "Challenger + calendar", "models/day-challenger-cal.json: the nightly retrain plus Monday/Friday and first/last-hour features, same policy"),
    ("patient", "Patient", "Challenger + calendar model, trading less: decides hourly, enters above its 99.5th-pct validation score, top 5 long at 10% each, holds while the score is positive for at least 90 minutes"),
    ("patient_random", "Patient random", "Patient's exact policy and timing with the calendar model's scores shuffled across symbols: Patient's own random baseline"),
    ("swing", "Swing", "Holds for days: models/day-challenger-swing.json (trained on the next session's close), decides hourly, enters above its 98th-pct validation score, top 5 long at 10% each, sells 5 trading sessions after entry, carries overnight (no 15:50 flatten)"),
    ("swing_random", "Swing random", "Swing's exact policy, timing and overnight holds with the swing model's scores shuffled across symbols: Swing's own random baseline"),
    ("scan", "Most-active scan", "The bot's model and policy on today's 40 most-active US stocks over $5"),
    ("benchmark", "SPY hold", "Starting capital held in SPY"),
];

/// Simulated borrow cost on short notional: 1bp per day, charged pro rata per 15-minute slot (24 slots a day).
pub const BORROW_PER_SLOT: f64 = 0.0001 / 24.;
/// Trailing window for the dip and momentum books: 12 five-minute bars = 60 minutes.
pub const TRAIL_BARS: usize = 12;
/// Data-driven correlated pairs from python/research_pairs.py (training split): (A, B).
pub const PAIRS: [(&str, &str); 10] = [
    ("SPY", "IWM"), ("SPY", "XLK"), ("SPY", "XLI"), ("QQQ", "MSFT"), ("QQQ", "NVDA"),
    ("SPY", "XLF"), ("QQQ", "AMZN"), ("XLF", "XLI"), ("IWM", "XLI"), ("QQQ", "AAPL"),
];
pub const PAIR_SESSIONS: usize = 20;
pub const Z_IN: f64 = 2.5;
pub const Z_STOP: f64 = 4.0;
pub const PAIR_LEG: f64 = 0.10;
pub const MAX_PAIRS: usize = 5;
/// Nightly retrain time (ET minute of day) and timeout.
pub const RETRAIN_MINUTE: u32 = 17 * 60 + 10;
pub const RETRAIN_TIMEOUT_SECS: u64 = 20 * 60;
/// Challenger-model books: (book key, model file written by the nightly retrain). Each runs through the bot's
/// exact policy and is hidden until its file exists.
pub const CHALLENGERS: [(&str, &str); 2] = [("challenger", "models/day-challenger.json"), ("challenger_cal", CAL_MODEL)];
pub const CAL_MODEL: &str = "models/day-challenger-cal.json";
/// Books judged against their own same-policy random book instead of "random" (`baseline` in books_meta).
pub const BASELINES: [(&str, &str); 2] = [("patient", "patient_random"), ("swing", "swing_random")];

/// The Patient book (python/research_costs.py `sim`, best cost-aware config): the challenger_cal model's scores,
/// a decision only every PATIENT_EVERY live slots (09:45, 10:45 … 14:45), entry above the model's 99.5th-pct
/// validation score (`threshold_q995`), keep while the score is above PATIENT_KEEP, PATIENT_MIN_HOLD_SLOTS minimum.
pub const PATIENT_EVERY: u32 = 4;
pub const PATIENT_KEEP: f64 = 0.;
/// 6 live slots of 15 minutes = 90 minutes.
pub const PATIENT_MIN_HOLD_SLOTS: u32 = 6;
pub const PATIENT_POSITIONS: usize = 5;
pub const PATIENT_WEIGHT: f64 = 0.10;

/// Patient decides on every 4th live slot starting with the first (slot 0 = 09:45, … slot 20 = 14:45).
pub fn patient_slot(slot: u32) -> bool {
    slot % PATIENT_EVERY == 0
}

/// Patient's entry bar from the calendar model, or why the book sits flat.
pub fn patient_threshold(model: Option<&Value>) -> Result<f64, String> {
    let m = model.ok_or_else(|| format!("{CAL_MODEL} missing or unreadable"))?;
    m["threshold_q995"].as_f64().filter(|x| x.is_finite())
        .ok_or_else(|| "Calendar model has no threshold_q995 yet (written by the next nightly retrain)".to_string())
}

/// The Swing book (python/research_swing.py, recommended config base/1d/hourly/q98/half/5/5): the swing model's
/// scores (base 10 features, label = next session's close), decided on Patient's hourly slots (patient_slot: 09:45 …
/// 14:45; research also decided at 15:45, but live slots end at 15:30), entry above `threshold` (the model's 98th-pct
/// validation score), top 5 long at 10% each, sold at the first decision slot at least SWING_HOLD_SESSIONS trading
/// sessions after entry (min hold = max hold, so exits are time-based only). Written by the nightly retrain.
pub const SWING_MODEL: &str = "models/day-challenger-swing.json";
pub const SWING_HOLD_SESSIONS: i64 = 5;
pub const SWING_POSITIONS: usize = 5;
pub const SWING_WEIGHT: f64 = 0.10;
/// Books that carry positions overnight: exempt from the 15:50 shadow flatten and from the new-session close-out.
pub const CARRY: [&str; 2] = ["swing", "swing_random"];

pub fn carries(name: &str) -> bool {
    CARRY.contains(&name)
}

/// Swing's entry bar from the swing model, or why the book sits flat. Only a model trained on the swing label is used.
pub fn swing_threshold(model: Option<&Value>) -> Result<f64, String> {
    let m = model.ok_or_else(|| format!("{SWING_MODEL} missing or unreadable (written by the next nightly retrain)"))?;
    if m["label"] != "next_close" {
        return Err(format!("{SWING_MODEL} is not a swing model (label {})", m["label"]));
    }
    m["threshold"].as_f64().filter(|x| x.is_finite()).ok_or_else(|| format!("{SWING_MODEL} has no threshold"))
}

/// Trading sessions from the entry session to `today` (YYYY-MM-DD) on the NYSE calendar (src/calendar.rs), so weekends
/// and holidays don't count. Without the calendar table (or for a date not in it) weekdays are counted instead.
pub fn sessions_held(entry: &str, today: &str) -> i64 {
    if let Some(n) = super::calendar::get().and_then(|c| c.sessions_between(entry, today)) {
        return n;
    }
    let parse = |d: &str| chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").ok();
    let (Some(a), Some(b)) = (parse(entry), parse(today)) else { return 0 };
    a.iter_days().skip(1).take_while(|d| *d <= b).filter(|d| d.weekday().number_from_monday() <= 5).count() as i64
}

pub fn pair_key(a: &str, b: &str) -> String {
    format!("{a}/{b}")
}

fn regular(t: DateTime<Utc>) -> bool {
    let e = t.with_timezone(&New_York);
    (570..960).contains(&(e.hour() * 60 + e.minute()))
}

/// Completed regular-session closes for one symbol, oldest first.
pub fn closes(list: &Value, now: DateTime<Utc>) -> Vec<(DateTime<Utc>, f64)> {
    list.as_array()
        .map(|v| {
            v.iter()
                .filter_map(|b| {
                    let t = DateTime::parse_from_rfc3339(b["t"].as_str()?).ok()?.with_timezone(&Utc);
                    let c = b["c"].as_f64().filter(|c| *c > 0.)?;
                    (t + Duration::minutes(5) <= now && regular(t)).then_some((t, c))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Trailing return over the last `n` completed regular bars per symbol (symbols without enough bars are skipped).
pub fn trailing_returns(bars: &Value, now: DateTime<Utc>, n: usize) -> Vec<(String, f64)> {
    bars.as_object()
        .map(|m| {
            m.iter()
                .filter_map(|(s, list)| {
                    let c = closes(list, now);
                    (c.len() > n).then(|| (s.clone(), c[c.len() - 1].1 / c[c.len() - 1 - n].1 - 1.))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn ranked(mut v: Vec<(String, f64)>, ascending: bool) -> Vec<(String, f64)> {
    v.retain(|(_, x)| x.is_finite());
    v.sort_by(|a, b| {
        let o = a.1.total_cmp(&b.1);
        (if ascending { o } else { o.reverse() }).then(a.0.cmp(&b.0))
    });
    v
}

/// Long the `n` worst trailing performers at `w` each.
pub fn dip_targets(rets: &[(String, f64)], n: usize, w: f64) -> Vec<(String, f64)> {
    ranked(rets.to_vec(), true).into_iter().take(n).map(|(s, _)| (s, w)).collect()
}

/// Long the `n` best trailing performers at `w` each.
pub fn top_targets(rets: &[(String, f64)], n: usize, w: f64) -> Vec<(String, f64)> {
    ranked(rets.to_vec(), false).into_iter().take(n).map(|(s, _)| (s, w)).collect()
}

fn scores(signals: &Value) -> Vec<(String, f64)> {
    signals.as_object().map(|m| m.iter().filter_map(|(s, v)| Some((s.clone(), v["score"].as_f64()?))).collect()).unwrap_or_default()
}

/// Top `n` scores long and bottom `n` short at `w` each (never the same symbol on both sides).
pub fn long_short_targets(signals: &Value, n: usize, w: f64) -> Vec<(String, f64)> {
    let s = ranked(scores(signals), false);
    let longs: Vec<(String, f64)> = s.iter().take(n).map(|(x, _)| (x.clone(), w)).collect();
    let shorts = s.iter().rev().filter(|(x, _)| !longs.iter().any(|(l, _)| l == x)).take(n).map(|(x, _)| (x.clone(), -w));
    longs.iter().cloned().chain(shorts).collect()
}

/// Short the `n` lowest scores at `w` each.
pub fn short_targets(signals: &Value, n: usize, w: f64) -> Vec<(String, f64)> {
    ranked(scores(signals), true).into_iter().take(n).map(|(s, _)| (s, -w)).collect()
}

/// Most-active screener rows → plain-ticker symbols priced over $5, in screener order, at most `max`.
pub fn scan_filter(screener: &Value, prices: &Value, max: usize) -> Vec<String> {
    screener["most_actives"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|r| r["symbol"].as_str())
                .filter(|s| !s.is_empty() && s.len() <= 5 && s.chars().all(|c| c.is_ascii_uppercase()))
                .filter(|s| prices[*s]["p"].as_f64().is_some_and(|p| p > 5.))
                .take(max)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

fn et_date(t: DateTime<Utc>) -> String {
    t.with_timezone(&New_York).date_naive().to_string()
}

/// Per ET session (excluding `today`), each symbol's closes keyed by bar time.
fn sessions(list: &Value, now: DateTime<Utc>, today: &str) -> BTreeMap<String, BTreeMap<DateTime<Utc>, f64>> {
    let mut out: BTreeMap<String, BTreeMap<DateTime<Utc>, f64>> = BTreeMap::new();
    for (t, c) in closes(list, now) {
        let d = et_date(t);
        if d.as_str() != today {
            out.entry(d).or_default().insert(t, c);
        }
    }
    out
}

/// Hedge ratio and spread sigma from the trailing `n` sessions before today (python/research_pairs.py pair_stats):
/// beta = OLS slope of A's 5-minute log returns on B's (numpy cov ddof=1 over var ddof=0), sigma = std of the
/// open-anchored spread (logA − logA_open) − beta·(logB − logB_open). None when data is thin or beta is implausible.
pub fn pair_stats(a: &Value, b: &Value, now: DateTime<Utc>, today: &str, n: usize) -> Option<(f64, f64)> {
    let (sa, sb) = (sessions(a, now, today), sessions(b, now, today));
    let common: Vec<&String> = sa.keys().filter(|d| sb.contains_key(*d)).collect();
    let win: Vec<&String> = common.iter().rev().take(n).rev().cloned().collect();
    if win.len() < 3.max(n / 2) {
        return None;
    }
    let mut aligned: Vec<Vec<(f64, f64)>> = vec![];
    let (mut x, mut y) = (vec![], vec![]);
    for d in &win {
        let (ma, mb) = (&sa[*d], &sb[*d]);
        let pts: Vec<(f64, f64)> = ma.iter().filter_map(|(t, ca)| mb.get(t).map(|cb| (ca.ln(), cb.ln()))).collect();
        for w in pts.windows(2) {
            y.push(w[1].0 - w[0].0);
            x.push(w[1].1 - w[0].1);
        }
        aligned.push(pts);
    }
    if x.len() < 100 {
        return None;
    }
    let k = x.len() as f64;
    let (mx, my) = (x.iter().sum::<f64>() / k, y.iter().sum::<f64>() / k);
    let cov = x.iter().zip(&y).map(|(a, b)| (a - mx) * (b - my)).sum::<f64>() / (k - 1.);
    let var = x.iter().map(|a| (a - mx).powi(2)).sum::<f64>() / k;
    if var <= 0. {
        return None;
    }
    let beta = cov / var;
    if !(0.2..=3.0).contains(&beta) {
        return None;
    }
    let spread: Vec<f64> = aligned.iter().filter(|p| !p.is_empty()).flat_map(|p| {
        let (a0, b0) = p[0];
        p.iter().map(move |(la, lb)| (la - a0) - beta * (lb - b0))
    }).collect();
    let m = spread.iter().sum::<f64>() / spread.len() as f64;
    let sd = (spread.iter().map(|s| (s - m).powi(2)).sum::<f64>() / spread.len() as f64).sqrt();
    (sd > 0.).then_some((beta, sd))
}

/// Today's z-score: open-anchored spread at the latest completed bar both legs share, over sigma.
pub fn pair_z(a: &Value, b: &Value, now: DateTime<Utc>, beta: f64, sigma: f64) -> Option<f64> {
    let today = et_date(now);
    let mb: BTreeMap<DateTime<Utc>, f64> = closes(b, now).into_iter().filter(|(t, _)| et_date(*t) == today).collect();
    let pts: Vec<(f64, f64)> = closes(a, now).into_iter().filter(|(t, _)| et_date(*t) == today).filter_map(|(t, ca)| mb.get(&t).map(|cb| (ca.ln(), cb.ln()))).collect();
    let (first, last) = (pts.first()?, pts.last()?);
    Some(((last.0 - first.0) - beta * (last.1 - first.1)) / sigma)
}

/// Pair decisions for a slot. `open` is (pair key, dir) with dir +1 = long A / short B. Exits on a zero cross,
/// |z| > Z_STOP; entries strongest |z| first while |z| is in (Z_IN, Z_STOP), only up to an hour before the close,
/// once per pair per day, at most MAX_PAIRS open, never sharing a symbol with another open pair.
pub fn pair_decide(open: &[(String, i32)], zs: &[(String, f64)], used: &[String], minute: u32, close_minute: u32)
    -> (Vec<String>, Vec<(String, i32)>) {
    let z_of = |p: &str| zs.iter().find(|(k, _)| k == p).map(|(_, z)| *z);
    let mut exits = vec![];
    for (p, dir) in open {
        if let Some(z) = z_of(p) {
            if z.abs() > Z_STOP || (*dir == 1 && z > 0.) || (*dir == -1 && z < 0.) {
                exits.push(p.clone());
            }
        }
    }
    let mut still: Vec<String> = open.iter().map(|(p, _)| p.clone()).filter(|p| !exits.contains(p)).collect();
    let mut enters = vec![];
    if minute + 60 > close_minute {
        return (exits, enters);
    }
    let mut cand: Vec<(f64, String, f64)> = zs.iter()
        .filter(|(p, z)| z.abs() > Z_IN && z.abs() < Z_STOP && !open.iter().any(|(o, _)| o == p) && !used.contains(p))
        .map(|(p, z)| (z.abs(), p.clone(), *z)).collect();
    cand.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    for (_, p, z) in cand {
        if still.len() >= MAX_PAIRS {
            break;
        }
        let legs = |k: &str| k.split('/').map(String::from).collect::<Vec<_>>();
        let busy: Vec<String> = still.iter().flat_map(|k| legs(k)).collect();
        if legs(&p).iter().any(|s| busy.contains(s)) {
            continue;
        }
        let dir = if z > 0. { -1 } else { 1 };
        still.push(p.clone());
        enters.push((p, dir));
    }
    (exits, enters)
}

/// Dollar-neutral share counts for a pair: `leg` of equity on each side (A signed by dir, B opposite).
pub fn pair_legs(equity: f64, pa: f64, pb: f64, dir: i32, leg: f64) -> (f64, f64) {
    if pa <= 0. || pb <= 0. {
        return (0., 0.);
    }
    let d = dir as f64;
    (d * (equity * leg / pa).floor(), -d * (equity * leg / pb).floor())
}

/// True once per weekday from 17:10 ET until midnight, unless already run for that date (`last` = ET date).
pub fn retrain_due(et: DateTime<Tz>, last: &Value) -> bool {
    let weekday = et.weekday().number_from_monday() <= 5;
    weekday && et.hour() * 60 + et.minute() >= RETRAIN_MINUTE && last.as_str() != Some(et.date_naive().to_string().as_str())
}

static CHALLENGER: Mutex<BTreeMap<String, (SystemTime, Value)>> = Mutex::new(BTreeMap::new());

/// The challenger model at `path`, re-read only when the file's modification time changes (cached per path).
/// None when absent or unreadable (the book is then hidden).
pub fn challenger_model(path: &str) -> Option<Value> {
    let mut cache = CHALLENGER.lock().unwrap();
    let Some(mtime) = std::fs::metadata(path).and_then(|m| m.modified()).ok() else {
        cache.remove(path);
        return None;
    };
    if let Some((t, v)) = cache.get(path) {
        if *t == mtime {
            return Some(v.clone());
        }
    }
    let v: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    cache.insert(path.to_string(), (mtime, v.clone()));
    Some(v)
}

pub fn meta(keys: &[String]) -> Value {
    json!(keys.iter().map(|k| {
        let (name, desc) = META.iter().find(|(m, _, _)| m == k).map(|(_, n, d)| (*n, *d)).unwrap_or((k.as_str(), "Strategy script simulated next to the bot"));
        let mut m = json!({"key":k,"name":name,"simulated":true,"description":desc});
        if let Some((_, b)) = BASELINES.iter().find(|(x, _)| x == k) {
            m["baseline"] = json!(b);
        }
        m
    }).collect::<Vec<_>>())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    /// Five-minute bars for `days` sessions ending today, closes from `f(session, bar)`.
    fn bars(days: &[&str], f: impl Fn(usize, usize) -> f64) -> Value {
        let mut out = vec![];
        for (i, d) in days.iter().enumerate() {
            let date = chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").unwrap();
            for k in 0..78 {
                let t = New_York.from_local_datetime(&date.and_hms_opt(9, 30, 0).unwrap()).unwrap() + Duration::minutes(5 * k as i64);
                out.push(json!({"t":t.with_timezone(&Utc).to_rfc3339(),"c":f(i, k)}));
            }
        }
        json!(out)
    }

    #[test]
    fn dip_and_momentum_pick_the_extremes() {
        let now = Utc.with_ymd_and_hms(2026, 10, 13, 16, 0, 0).unwrap(); // 12:00 ET
        let up = bars(&["2026-10-13"], |_, k| 100. + k as f64);
        let down = bars(&["2026-10-13"], |_, k| 100. - k as f64 * 0.5);
        let flat = bars(&["2026-10-13"], |_, _| 50.);
        let rets = trailing_returns(&json!({"UP":up,"DOWN":down,"FLAT":flat}), now, TRAIL_BARS);
        assert_eq!(rets.len(), 3);
        assert_eq!(dip_targets(&rets, 1, 0.10), vec![("DOWN".to_string(), 0.10)]);
        assert_eq!(top_targets(&rets, 2, 0.25), vec![("UP".to_string(), 0.25), ("FLAT".to_string(), 0.25)]);
        // Bars that have not closed yet are ignored: at 12:00 the last completed bar is 11:55.
        let c = closes(&json!({"x":1}), now);
        assert!(c.is_empty());
        let r = trailing_returns(&json!({"UP":bars(&["2026-10-13"], |_, k| 100. + k as f64)}), now, TRAIL_BARS)[0].1;
        assert!((r - (129. / 117. - 1.)).abs() < 1e-12);
    }

    #[test]
    fn yolo_is_two_x_gross_and_shorts_take_the_bottom() {
        let s = json!({"A":{"score":5.},"B":{"score":4.},"C":{"score":3.},"D":{"score":2.},"E":{"score":1.},"F":{"score":0.},
            "G":{"score":-1.},"H":{"score":-2.},"I":{"score":-3.},"J":{"score":-4.},"K":{"score":-5.},"L":{"score":null}});
        let t = long_short_targets(&s, 5, 0.20);
        assert_eq!(t.len(), 10);
        let gross: f64 = t.iter().map(|(_, w)| w.abs()).sum();
        let net: f64 = t.iter().map(|(_, w)| w).sum();
        assert!((gross - 2.0).abs() < 1e-12 && net.abs() < 1e-12);
        assert!(t.iter().filter(|(_, w)| *w > 0.).map(|(s, _)| s.as_str()).eq(["A", "B", "C", "D", "E"]));
        assert!(t.iter().filter(|(_, w)| *w < 0.).map(|(s, _)| s.as_str()).eq(["K", "J", "I", "H", "G"]));
        // Few symbols: never long and short the same one.
        let small = long_short_targets(&json!({"A":{"score":1.},"B":{"score":0.}}), 5, 0.2);
        assert_eq!(small, vec![("A".to_string(), 0.2), ("B".to_string(), 0.2)]);
        assert_eq!(short_targets(&s, 2, 0.10), vec![("K".to_string(), -0.10), ("J".to_string(), -0.10)]);
    }

    #[test]
    fn scan_keeps_plain_tickers_over_five_dollars() {
        let sc = json!({"most_actives":[{"symbol":"NVDA"},{"symbol":"SNDL"},{"symbol":"BRK.B"},{"symbol":"TSLA"},{"symbol":"GMEW"},{"symbol":"F"}]});
        let px = json!({"NVDA":{"p":180.},"SNDL":{"p":1.9},"BRK.B":{"p":480.},"TSLA":{"p":400.},"F":{"p":11.}});
        assert_eq!(scan_filter(&sc, &px, 40), vec!["NVDA", "TSLA", "F"]);
        assert_eq!(scan_filter(&sc, &px, 2), vec!["NVDA", "TSLA"]);
        assert!(scan_filter(&json!({}), &px, 40).is_empty());
    }

    #[test]
    fn pair_stats_recover_the_hedge_and_z() {
        let days = ["2026-09-28", "2026-09-29", "2026-09-30", "2026-10-01", "2026-10-02", "2026-10-05", "2026-10-06",
            "2026-10-07", "2026-10-08", "2026-10-09", "2026-10-12", "2026-10-13"];
        // B wiggles; A = B^1.5 with a small deterministic disturbance, so beta ≈ 1.5.
        let wig = |i: usize, k: usize| ((i * 78 + k) as f64 * 0.7).sin() * 0.01;
        let noise = |i: usize, k: usize| ((i * 78 + k) as f64 * 2.3).cos() * 0.0005;
        let b = bars(&days, |i, k| 100. * (wig(i, k)).exp());
        let a = bars(&days, |i, k| 50. * (1.5 * wig(i, k) + noise(i, k)).exp());
        let now = Utc.with_ymd_and_hms(2026, 10, 13, 17, 0, 0).unwrap();
        let (beta, sigma) = pair_stats(&a, &b, now, "2026-10-13", PAIR_SESSIONS).unwrap();
        assert!((beta - 1.5).abs() < 0.05, "beta {beta}");
        assert!(sigma > 0. && sigma < 0.01);
        assert!(pair_z(&a, &b, now, beta, sigma).unwrap().is_finite());
        // Too few sessions: no stats.
        assert!(pair_stats(&bars(&days[..2], |_, k| 1. + k as f64), &b, now, "2026-10-13", PAIR_SESSIONS).is_none());
    }

    #[test]
    fn pairs_enter_stretched_exit_on_cross_and_stay_dollar_neutral() {
        let zs = vec![("SPY/IWM".to_string(), 3.0), ("QQQ/MSFT".to_string(), -2.7), ("SPY/XLK".to_string(), 2.9), ("XLF/XLI".to_string(), 1.0), ("QQQ/NVDA".to_string(), 4.5)];
        let (exits, enters) = pair_decide(&[], &zs, &[], 10 * 60, 16 * 60);
        assert!(exits.is_empty());
        // SPY/XLK shares SPY with the stronger SPY/IWM; QQQ/NVDA is past the stop level.
        assert_eq!(enters, vec![("SPY/IWM".to_string(), -1), ("QQQ/MSFT".to_string(), 1)]);
        // Exit on the zero cross for its direction, or past the stop; no entries in the last hour.
        let open = vec![("SPY/IWM".to_string(), -1), ("QQQ/MSFT".to_string(), 1)];
        let zs2 = vec![("SPY/IWM".to_string(), -0.1), ("QQQ/MSFT".to_string(), -1.0), ("XLF/XLI".to_string(), 3.0)];
        let (exits, enters) = pair_decide(&open, &zs2, &[], 15 * 60 + 15, 16 * 60);
        assert_eq!(exits, vec!["SPY/IWM"]);
        assert!(enters.is_empty());
        // Once per pair per day.
        let (_, enters) = pair_decide(&[], &zs2, &["XLF/XLI".to_string()], 11 * 60, 16 * 60);
        assert!(enters.is_empty());
        let (qa, qb) = pair_legs(100000., 600., 220., 1, PAIR_LEG);
        assert_eq!((qa, qb), (16., -45.));
        assert!((qa * 600. + qb * 220.).abs() / 10000. < 0.05);
        assert_eq!(pair_legs(100000., 600., 0., 1, PAIR_LEG), (0., 0.));
    }

    #[test]
    fn retrain_runs_once_per_weekday_evening() {
        let at = |d, h, m| New_York.with_ymd_and_hms(2026, 10, d, h, m, 0).unwrap();
        assert!(!retrain_due(at(13, 17, 9), &Value::Null));
        assert!(retrain_due(at(13, 17, 10), &Value::Null));
        assert!(retrain_due(at(13, 23, 0), &json!("2026-10-12")));
        assert!(!retrain_due(at(13, 18, 0), &json!("2026-10-13")));
        assert!(!retrain_due(at(17, 18, 0), &Value::Null)); // Saturday
    }

    #[test]
    fn challenger_reloads_when_the_file_changes() {
        let dir = std::env::temp_dir().join(format!("challenger-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("day-challenger.json");
        let p = path.to_str().unwrap();
        assert!(challenger_model(p).is_none());
        std::fs::write(&path, r#"{"version":"a"}"#).unwrap();
        let f = std::fs::File::options().write(true).open(&path).unwrap();
        f.set_modified(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000)).unwrap();
        assert_eq!(challenger_model(p).unwrap()["version"], "a");
        // Same mtime: the cached copy is served even if the bytes changed.
        std::fs::write(&path, r#"{"version":"b"}"#).unwrap();
        f.set_modified(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000)).unwrap();
        assert_eq!(challenger_model(p).unwrap()["version"], "a");
        f.set_modified(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(2_000)).unwrap();
        assert_eq!(challenger_model(p).unwrap()["version"], "b");
        // A second challenger file is cached separately: reading it never evicts or confuses the first.
        let cal = dir.join("day-challenger-cal.json");
        let c = cal.to_str().unwrap();
        assert!(challenger_model(c).is_none());
        std::fs::write(&cal, r#"{"version":"cal"}"#).unwrap();
        assert_eq!(challenger_model(c).unwrap()["version"], "cal");
        assert_eq!(challenger_model(p).unwrap()["version"], "b");
        std::fs::remove_file(&path).unwrap();
        assert!(challenger_model(p).is_none());
        assert_eq!(challenger_model(c).unwrap()["version"], "cal");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn every_challenger_has_dashboard_metadata() {
        let keys: Vec<String> = CHALLENGERS.iter().map(|(k, _)| k.to_string()).collect();
        let m = meta(&keys);
        assert_eq!(m[0]["name"], "Challenger model");
        assert_eq!(m[1]["name"], "Challenger + calendar");
        assert!(CHALLENGERS.iter().all(|(_, f)| f.starts_with("models/day-challenger") && f.ends_with(".json")));
        // Patient reads the challenger_cal file (one cached copy) and declares its own random baseline.
        assert!(CHALLENGERS.iter().any(|(k, f)| *k == "challenger_cal" && *f == CAL_MODEL));
        let m = meta(&["patient".into(), "patient_random".into(), "random".into()]);
        assert_eq!(m[0]["name"], "Patient");
        assert_eq!(m[0]["baseline"], "patient_random");
        assert!(m[1]["baseline"].is_null() && m[2]["baseline"].is_null());
    }

    #[test]
    fn patient_decides_hourly_on_the_q995_bar() {
        // Live slots are 15 minutes from 09:45 (slot 0) to 15:30 (slot 23): Patient uses 0, 4, … 20.
        let on: Vec<u32> = (0..24).filter(|s| patient_slot(*s)).collect();
        assert_eq!(on, vec![0, 4, 8, 12, 16, 20]);
        let minutes: Vec<u32> = on.iter().map(|s| 9 * 60 + 45 + s * 15).collect();
        assert_eq!(minutes, vec![585, 645, 705, 765, 825, 885]); // 09:45, 10:45, 11:45, 12:45, 13:45, 14:45
        assert_eq!(PATIENT_MIN_HOLD_SLOTS * 15, 90);
        // Entry bar: threshold_q995, never the 95th-pct `threshold`; flat (with a reason) without the key or the file.
        assert_eq!(patient_threshold(Some(&json!({"threshold":0.001,"threshold_q995":0.003}))), Ok(0.003));
        assert!(patient_threshold(Some(&json!({"threshold":0.001}))).unwrap_err().contains("threshold_q995"));
        assert!(patient_threshold(Some(&json!({"threshold_q995":null}))).is_err());
        assert!(patient_threshold(None).unwrap_err().contains("missing"));
    }

    #[test]
    fn swing_reads_its_own_model_and_counts_trading_sessions() {
        // Entry bar: the swing file's `threshold` (its q98), only from a model trained on the swing label.
        assert_eq!(swing_threshold(Some(&json!({"label":"next_close","threshold":0.003}))), Ok(0.003));
        assert!(swing_threshold(Some(&json!({"threshold":0.0001}))).unwrap_err().contains("not a swing model"));
        assert!(swing_threshold(Some(&json!({"label":"next_close"}))).unwrap_err().contains("no threshold"));
        assert!(swing_threshold(None).unwrap_err().contains("missing"));
        // Sessions held on the NYSE calendar: a weekend and Thanksgiving (Thu 2026-11-26) don't count.
        assert_eq!(sessions_held("2026-10-16", "2026-10-19"), 1);
        assert_eq!(sessions_held("2026-11-23", "2026-11-30"), 4);
        assert_eq!(sessions_held("2026-11-23", "2026-12-01"), 5);
        // Off the table (not a session): weekdays instead.
        assert_eq!(sessions_held("2026-11-26", "2026-11-30"), 2);
        assert_eq!(sessions_held("bad", "2026-11-30"), 0);
        assert!(carries("swing") && carries("swing_random") && !carries("patient") && !carries("random"));
        let m = meta(&["swing".into(), "swing_random".into()]);
        assert_eq!((m[0]["name"].as_str(), m[0]["baseline"].as_str()), (Some("Swing"), Some("swing_random")));
        assert!(m[1]["baseline"].is_null());
        // The swing model is not a challenger-policy book: it only feeds Swing.
        assert!(!CHALLENGERS.iter().any(|(_, f)| *f == SWING_MODEL));
    }
}
