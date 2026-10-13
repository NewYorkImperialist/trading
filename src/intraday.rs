// Intraday stock model inference in Rust: a line-for-line port of python/intraday.py's "infer" action
// (regular-session filter, the same 10 features, standardization, ridge score). Same request and response JSON.
// The model weights still come from models/day-active.json, trained in Python. A model whose "features" list adds
// the calendar columns (python/intraday.py CALENDAR) gets them appended after the 10 base features.
use chrono::{DateTime, Datelike, Duration, Timelike, Utc, Weekday};
use chrono_tz::America::New_York;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

pub const FEATURES: [&str; 10] = [
    "ret_5m", "ret_15m", "ret_30m", "dist_vwap", "range_pos", "vol_ratio", "gap", "minutes_since_open", "spy_ret_30m", "rel_ret_30m",
];
/// Optional calendar features, in this order after the base 10: Monday, Friday, the bar starts in the first hour,
/// the bar starts in the last hour (python/intraday.py CALENDAR / calendar_features).
pub const CALENDAR: [&str; 4] = ["dow_mon", "dow_fri", "tod_open", "tod_close"];

/// The model's feature list: the base 10, optionally followed by all 4 calendar features. Models without a
/// "features" key are the base 10. Anything else is rejected rather than scored wrongly.
fn feature_list(model: &Value) -> Result<Vec<&'static str>, String> {
    let all: Vec<&'static str> = FEATURES.iter().chain(CALENDAR.iter()).copied().collect();
    let Some(list) = model["features"].as_array() else { return Ok(all[..FEATURES.len()].to_vec()) };
    let names: Vec<&str> = list.iter().filter_map(|x| x.as_str()).collect();
    if (names.len() != FEATURES.len() && names.len() != all.len()) || names.iter().zip(&all).any(|(a, b)| a != b) {
        return Err(format!("Unsupported model features: {names:?}"));
    }
    Ok(all[..names.len()].to_vec())
}

/// Calendar columns for a bar starting `minute` minutes after 09:30 ET on a session falling on `day`.
fn calendar_features(day: Weekday, minute: i64) -> [f64; 4] {
    let b = |x: bool| if x { 1. } else { 0. };
    [b(day == Weekday::Mon), b(day == Weekday::Fri), b(minute < 60), b(minute >= 330)]
}

#[derive(Clone, Debug)]
struct Bar {
    t: DateTime<Utc>,
    o: f64,
    h: f64,
    l: f64,
    c: f64,
    v: f64,
}

fn parse_bar(b: &Value) -> Option<Bar> {
    let t = DateTime::parse_from_rfc3339(b["t"].as_str()?).ok()?.with_timezone(&Utc);
    Some(Bar { t, o: b["o"].as_f64()?, h: b["h"].as_f64()?, l: b["l"].as_f64()?, c: b["c"].as_f64()?, v: b["v"].as_f64()? })
}

/// Minutes since 09:30 ET for a UTC time.
fn et_minute(t: DateTime<Utc>) -> i64 {
    let e = t.with_timezone(&New_York);
    e.hour() as i64 * 60 + e.minute() as i64 - 570
}

fn regular(t: DateTime<Utc>) -> bool {
    let m = et_minute(t) + 570;
    (570..960).contains(&m)
}

fn et_date(t: DateTime<Utc>) -> String {
    t.with_timezone(&New_York).date_naive().to_string()
}

/// numpy-style mean of a short window (pairwise summation as numpy does for float64 reductions).
fn np_mean(w: &[f64]) -> f64 {
    np_sum(w) / w.len() as f64
}

fn np_sum(a: &[f64]) -> f64 {
    let n = a.len();
    if n < 8 {
        let mut s = 0.;
        for x in a {
            s += x;
        }
        return s;
    }
    if n <= 128 {
        let mut r = [a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7]];
        let mut i = 8;
        while i < n - n % 8 {
            for (j, rj) in r.iter_mut().enumerate() {
                *rj += a[i + j];
            }
            i += 8;
        }
        let mut res = ((r[0] + r[1]) + (r[2] + r[3])) + ((r[4] + r[5]) + (r[6] + r[7]));
        while i < n {
            res += a[i];
            i += 1;
        }
        return res;
    }
    let half = n / 2;
    let half = half - half % 8;
    np_sum(&a[..half]) + np_sum(&a[half..])
}

/// Features of the LAST bar of one symbol's session (all rows are computed by Python; only the last is scored).
/// Returns (minutes since open of the last bar, ret_30m series by bar for SPY lookups, first 8 features).
fn base_features(today: &[Bar], prev: Option<&Vec<Bar>>) -> (Vec<i64>, Vec<f64>, [f64; 8]) {
    let n = today.len();
    let pc: Vec<f64> = prev.map(|p| p.iter().map(|b| b.c).collect()).unwrap_or_default();
    let pv: Vec<f64> = prev.map(|p| p.iter().map(|b| b.v).collect()).unwrap_or_default();
    let tail_c = &pc[pc.len().saturating_sub(6)..];
    let mut allc: Vec<f64> = tail_c.to_vec();
    allc.extend(today.iter().map(|b| b.c));
    let off = tail_c.len();
    let ret = |i: usize, k: usize| {
        let idx = i + off;
        allc[idx] / allc[idx.saturating_sub(k)] - 1.
    };
    // Cumulative VWAP, running high/low through the last bar.
    let (mut cv, mut cpv, mut hi, mut lo) = (0., 0., f64::NEG_INFINITY, f64::INFINITY);
    for b in today {
        cv += b.v;
        cpv += (b.h + b.l + b.c) / 3. * b.v;
        hi = hi.max(b.h);
        lo = lo.min(b.l);
    }
    let last = &today[n - 1];
    let vwap = if cv > 0. { cpv / cv } else { last.c };
    let rng = hi - lo;
    let pos = if rng > 0. { (last.c - lo) / rng } else { 0.5 };
    let tail_v = &pv[pv.len().saturating_sub(12)..];
    let mut allv: Vec<f64> = tail_v.to_vec();
    allv.extend(today.iter().map(|b| b.v));
    let i = n - 1 + tail_v.len();
    let w = &allv[i.saturating_sub(12)..i];
    let m = if w.is_empty() { 0. } else { np_mean(w) };
    let vr = (if m > 0. { last.v / m } else { 1. }).clamp(0., 10.);
    let gap = if pc.is_empty() { 0. } else { today[0].o / pc[pc.len() - 1] - 1. };
    let mins = (et_minute(last.t) + 5) as f64 / 390.;
    let minutes: Vec<i64> = today.iter().map(|b| et_minute(b.t)).collect();
    let r30: Vec<f64> = (0..n).map(|k| ret(k, 6)).collect();
    (minutes, r30, [ret(n - 1, 1), ret(n - 1, 3), ret(n - 1, 6), last.c / vwap - 1., pos, vr, gap, mins])
}

/// Same output as `python python/intraday.py protocol` for {"action":"infer"}.
pub fn infer(model: &Value, now: DateTime<Utc>, bars: &Value) -> Result<Value, String> {
    let mean: Vec<f64> = model["mean"].as_array().ok_or("model.mean")?.iter().filter_map(|x| x.as_f64()).collect();
    let std: Vec<f64> = model["std"].as_array().ok_or("model.std")?.iter().filter_map(|x| x.as_f64()).collect();
    let coef: Vec<f64> = model["coef"].as_array().ok_or("model.coef")?.iter().filter_map(|x| x.as_f64()).collect();
    let names = feature_list(model)?;
    let p = names.len();
    if mean.len() != p || std.len() != p || coef.len() != p + 1 {
        return Err(format!("Model shape does not match its {p} intraday features"));
    }
    let weekday = now.with_timezone(&New_York).weekday();
    let today = et_date(now);
    let mut cur: BTreeMap<String, Vec<Bar>> = BTreeMap::new();
    let mut prev: BTreeMap<String, Vec<Bar>> = BTreeMap::new();
    for (sym, list) in bars.as_object().ok_or("bars must be an object")? {
        let done: Vec<Bar> = list
            .as_array()
            .map(|a| a.iter().filter_map(parse_bar).filter(|b| b.t + Duration::minutes(5) <= now && regular(b.t)).collect())
            .unwrap_or_default();
        let mut sessions: BTreeMap<String, Vec<Bar>> = BTreeMap::new();
        for b in done {
            sessions.entry(et_date(b.t)).or_default().push(b);
        }
        let Some(t) = sessions.get(&today).filter(|t| t.len() >= 3).cloned() else { continue };
        if let Some((_, p)) = sessions.range(..today.clone()).next_back() {
            prev.insert(sym.clone(), p.clone());
        }
        cur.insert(sym.clone(), t);
    }
    let base: BTreeMap<String, (Vec<i64>, Vec<f64>, [f64; 8])> =
        cur.iter().map(|(s, b)| (s.clone(), base_features(b, prev.get(s)))).collect();
    let spy = base.get("SPY").map(|(m, r30, _)| (m.clone(), r30.clone()));
    let mut out = Map::new();
    for (sym, (minutes, _, f8)) in &base {
        let m = *minutes.last().unwrap();
        // Latest SPY ret_30m at or before this bar's minute (numpy searchsorted side="right" − 1).
        let s = match &spy {
            Some((sm, sr)) if !sm.is_empty() => {
                let j = sm.partition_point(|x| *x <= m);
                if j >= 1 { sr[j - 1] } else { 0. }
            }
            _ => 0.,
        };
        let mut x = [0.; 14];
        x[..8].copy_from_slice(f8);
        x[8] = s;
        x[9] = f8[2] - s;
        x[10..].copy_from_slice(&calendar_features(weekday, m));
        let mut score = coef[0];
        let z: Vec<f64> = (0..p).map(|k| (x[k] - mean[k]) / std[k]).collect();
        // numpy's `z @ coef[1:]` is a dot product; summation order matches a plain left-to-right loop closely.
        let mut dot = 0.;
        for k in 0..p {
            dot += z[k] * coef[k + 1];
        }
        score += dot;
        if score.is_finite() {
            let features: Map<String, Value> = names.iter().zip(x.iter()).map(|(k, v)| (k.to_string(), json!(v))).collect();
            out.insert(sym.clone(), json!({"score":score,"features":features,"bar_minute":m}));
        }
    }
    Ok(json!({"protocol":1,"model_version":model["version"],"threshold":model["threshold"],"signals":out}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    /// Fixture from python/intraday.py on real Alpaca bars: [{"bars":{...},"cases":[{"now","expected"}]}].
    /// Skipped when the fixture is absent (it is generated on demand, not required for builds).
    #[test]
    fn matches_python_on_real_bars() {
        let Ok(f) = std::fs::File::open("tests/fixtures/intraday_cases.json.gz") else { return };
        let model: Value = serde_json::from_str(&std::fs::read_to_string("tests/fixtures/intraday_model.json").unwrap()).unwrap();
        let mut text = String::new();
        flate2::read::GzDecoder::new(f).read_to_string(&mut text).unwrap();
        let days: Vec<Value> = serde_json::from_str(&text).unwrap();
        let (mut checked, mut worst) = (0, 0f64);
        for day in &days {
            for case in day["cases"].as_array().unwrap() {
                let now = DateTime::parse_from_rfc3339(case["now"].as_str().unwrap()).unwrap().with_timezone(&Utc);
                let got = infer(&model, now, &day["bars"]).unwrap();
                let want = &case["expected"]["signals"];
                assert_eq!(got["signals"].as_object().unwrap().len(), want.as_object().unwrap().len(), "symbol count at {now}");
                for (sym, w) in want.as_object().unwrap() {
                    let g = &got["signals"][sym];
                    let d = (g["score"].as_f64().unwrap() - w["score"].as_f64().unwrap()).abs();
                    worst = worst.max(d);
                    assert!(d < 1e-9, "{sym} at {now}: rust {} python {}", g["score"], w["score"]);
                    for k in FEATURES {
                        let fd = (g["features"][k].as_f64().unwrap() - w["features"][k].as_f64().unwrap()).abs();
                        assert!(fd < 1e-9, "{sym} {k} at {now}: rust {} python {}", g["features"][k], w["features"][k]);
                    }
                    assert_eq!(g["bar_minute"], w["bar_minute"]);
                    checked += 1;
                }
            }
        }
        assert!(checked > 0);
        println!("intraday parity: {checked} symbol-scores, worst |Δ| = {worst:e}");
    }

    /// A 10-feature model scores exactly as before calendar support: the score is bit-for-bit the original
    /// 10-term formula over the returned features, and only the 10 base features are returned.
    #[test]
    fn base_models_score_bit_identically() {
        let Ok(f) = std::fs::File::open("tests/fixtures/intraday_cases.json.gz") else { return };
        let model: Value = serde_json::from_str(&std::fs::read_to_string("tests/fixtures/intraday_model.json").unwrap()).unwrap();
        let mut no_list = model.clone();
        no_list.as_object_mut().unwrap().remove("features");
        let mut text = String::new();
        flate2::read::GzDecoder::new(f).read_to_string(&mut text).unwrap();
        let days: Vec<Value> = serde_json::from_str(&text).unwrap();
        let v = |k: &str| model[k].as_array().unwrap().iter().map(|x| x.as_f64().unwrap()).collect::<Vec<f64>>();
        let (mean, std, coef) = (v("mean"), v("std"), v("coef"));
        let mut checked = 0;
        for day in &days {
            for case in day["cases"].as_array().unwrap() {
                let now = DateTime::parse_from_rfc3339(case["now"].as_str().unwrap()).unwrap().with_timezone(&Utc);
                let got = infer(&model, now, &day["bars"]).unwrap();
                assert_eq!(got, infer(&no_list, now, &day["bars"]).unwrap(), "a missing features list means the base 10");
                for (sym, g) in got["signals"].as_object().unwrap() {
                    let feats = g["features"].as_object().unwrap();
                    assert_eq!(feats.len(), 10, "{sym}");
                    let x: Vec<f64> = FEATURES.iter().map(|k| feats[*k].as_f64().unwrap()).collect();
                    let z: Vec<f64> = (0..10).map(|k| (x[k] - mean[k]) / std[k]).collect();
                    let mut dot = 0.;
                    for k in 0..10 {
                        dot += z[k] * coef[k + 1];
                    }
                    assert_eq!(g["score"].as_f64().unwrap().to_bits(), (coef[0] + dot).to_bits(), "{sym} at {now}");
                    checked += 1;
                }
            }
        }
        assert!(checked > 0);
    }

    /// Fixture from python/gen_intraday_cal_fixture.py: a 14-feature model (base + calendar) on real bars,
    /// including Monday, Friday, first-hour and last-hour bars.
    #[test]
    fn calendar_model_matches_python() {
        let Ok(f) = std::fs::File::open("tests/fixtures/intraday_cal_cases.json.gz") else { return };
        let mut text = String::new();
        flate2::read::GzDecoder::new(f).read_to_string(&mut text).unwrap();
        let fix: Value = serde_json::from_str(&text).unwrap();
        let model = &fix["model"];
        let (mut checked, mut worst, mut seen) = (0, 0f64, [0usize; 4]);
        for day in fix["days"].as_array().unwrap() {
            for case in day["cases"].as_array().unwrap() {
                let now = DateTime::parse_from_rfc3339(case["now"].as_str().unwrap()).unwrap().with_timezone(&Utc);
                let got = infer(model, now, &day["bars"]).unwrap();
                let want = &case["expected"]["signals"];
                assert_eq!(got["signals"].as_object().unwrap().len(), want.as_object().unwrap().len(), "symbol count at {now}");
                for (sym, w) in want.as_object().unwrap() {
                    let g = &got["signals"][sym];
                    let d = (g["score"].as_f64().unwrap() - w["score"].as_f64().unwrap()).abs();
                    worst = worst.max(d);
                    assert!(d < 1e-12, "{sym} at {now}: rust {} python {}", g["score"], w["score"]);
                    for k in FEATURES.iter().chain(CALENDAR.iter()) {
                        let fd = (g["features"][*k].as_f64().unwrap() - w["features"][*k].as_f64().unwrap()).abs();
                        assert!(fd < 1e-12, "{sym} {k} at {now}: rust {} python {}", g["features"][*k], w["features"][*k]);
                    }
                    for (i, k) in CALENDAR.iter().enumerate() {
                        seen[i] += (g["features"][*k].as_f64().unwrap() == 1.) as usize;
                    }
                    checked += 1;
                }
            }
        }
        assert!(checked > 0 && seen.iter().all(|&n| n > 0), "every calendar flag must be exercised: {seen:?}");
        println!("calendar parity: {checked} symbol-scores, worst |Δ| = {worst:e}, flags set {seen:?}");
    }

    #[test]
    fn rejects_unknown_or_partial_feature_lists() {
        let mut m = json!({"mean":vec![0.0;11],"std":vec![1.0;11],"coef":vec![0.0;12],"threshold":0.001,"version":"t"});
        let mut names: Vec<&str> = FEATURES.to_vec();
        names.push("dow_mon");
        m["features"] = json!(names);
        assert!(infer(&m, Utc::now(), &json!({})).is_err());
        names.pop();
        names.push("moon_phase");
        m["features"] = json!(names);
        assert!(infer(&m, Utc::now(), &json!({})).is_err());
    }

    #[test]
    fn needs_three_completed_regular_bars() {
        let model = json!({"mean":vec![0.0;10],"std":vec![1.0;10],"coef":vec![0.0;11],"threshold":0.001,"version":"t"});
        let bar = |t: &str| json!({"t":t,"o":1.0,"h":1.0,"l":1.0,"c":1.0,"v":1.0});
        let bars = json!({"SPY":[bar("2026-10-09T13:00:00Z"), bar("2026-10-09T13:30:00Z"), bar("2026-10-09T13:35:00Z"), bar("2026-10-09T13:40:00Z")]});
        // 09:44 ET: only two completed regular bars (13:30, 13:35) → no signal; 09:45 → three → a signal.
        let early = infer(&model, DateTime::parse_from_rfc3339("2026-10-09T13:44:00Z").unwrap().into(), &bars).unwrap();
        assert!(early["signals"].as_object().unwrap().is_empty());
        let ok = infer(&model, DateTime::parse_from_rfc3339("2026-10-09T13:45:00Z").unwrap().into(), &bars).unwrap();
        assert_eq!(ok["signals"]["SPY"]["bar_minute"], 10);
    }
}
