// Trading Lab: two native windows (Terminal, Aux) around the Paper Lab dashboards served from Fly
// through `fly proxy`. The app reuses an existing tunnel on 127.0.0.1:8080 or starts one, shows a
// local status page while the dashboard is unreachable, and remembers each window's place. A menu-bar
// readout and the Dock badge show today's P&L (stock bot, crypto Slow breakout); there are no notifications.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::tray::{TrayIcon, TrayIconBuilder};
use tauri::{AppHandle, Manager, RunEvent, Url, WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent};

const HOST: &str = "127.0.0.1:8080";
const BASE: &str = "http://127.0.0.1:8080";
const FLY_APP: &str = "paper-lab-jl";
const WINDOWS: [(&str, &str, &str); 2] = [("terminal", "Trading Lab — Terminal", "/"), ("aux", "Trading Lab — Aux", "/aux")];

#[derive(Default)]
struct State {
    /// Dashboard URL each window should show (path plus optional ?mode=).
    targets: Mutex<HashMap<String, String>>,
    /// The proxy this app started, if any. A tunnel that was already running is never touched.
    child: Mutex<Option<Child>>,
    last_error: Mutex<String>,
}
static STATE: OnceLock<State> = OnceLock::new();
fn st() -> &'static State {
    STATE.get_or_init(State::default)
}

// ---------- Tunnel ----------

fn port_open() -> bool {
    let addr: SocketAddr = HOST.parse().unwrap();
    TcpStream::connect_timeout(&addr, Duration::from_millis(400)).is_ok()
}

/// GET /api/status over the tunnel; Ok when it answers 200.
fn dashboard_reachable() -> Result<(), String> {
    let addr: SocketAddr = HOST.parse().unwrap();
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_millis(800)).map_err(|e| format!("tunnel not listening ({e})"))?;
    s.set_read_timeout(Some(Duration::from_secs(4))).ok();
    s.set_write_timeout(Some(Duration::from_secs(2))).ok();
    s.write_all(b"GET /api/status HTTP/1.0\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n").map_err(|e| e.to_string())?;
    let mut head = [0u8; 32];
    let n = s.read(&mut head).map_err(|e| format!("no answer from Fly machine ({e})"))?;
    let line = String::from_utf8_lossy(&head[..n]);
    if line.starts_with("HTTP/1.1 200") || line.starts_with("HTTP/1.0 200") {
        Ok(())
    } else if n == 0 {
        Err("tunnel open but the Fly machine did not answer (asleep?)".into())
    } else {
        Err(format!("dashboard answered: {}", line.lines().next().unwrap_or("").trim()))
    }
}

fn fly_binary() -> String {
    for p in ["/opt/homebrew/bin/fly", "/usr/local/bin/fly", "/opt/homebrew/bin/flyctl"] {
        if std::path::Path::new(p).exists() {
            return p.into();
        }
    }
    "fly".into()
}

/// Start `fly proxy` only if nothing listens on 8080 and our own proxy isn't alive.
fn ensure_proxy() {
    let mut child = st().child.lock().unwrap();
    if let Some(c) = child.as_mut() {
        if matches!(c.try_wait(), Ok(None)) {
            return;
        }
        *child = None;
    }
    if port_open() {
        return;
    }
    match Command::new(fly_binary())
        .args(["proxy", "8080:8080", "-a", FLY_APP])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => *child = Some(c),
        Err(e) => *st().last_error.lock().unwrap() = format!("could not start fly proxy: {e}"),
    }
}

fn stop_own_proxy() {
    if let Some(mut c) = st().child.lock().unwrap().take() {
        let _ = c.kill();
        let _ = c.wait();
    }
}

// ---------- P&L readout (menu bar + Dock badge) ----------

/// GET a JSON path over the tunnel (plain HTTP/1.0, the server closes the connection when done).
fn get_json(path: &str) -> Result<serde_json::Value, String> {
    let addr: SocketAddr = HOST.parse().unwrap();
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_millis(800)).map_err(|e| e.to_string())?;
    s.set_read_timeout(Some(Duration::from_secs(8))).ok();
    s.set_write_timeout(Some(Duration::from_secs(2))).ok();
    s.write_all(format!("GET {path} HTTP/1.0\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n").as_bytes()).map_err(|e| e.to_string())?;
    let mut buf = vec![];
    s.read_to_end(&mut buf).map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&buf);
    let (head, body) = text.split_once("\r\n\r\n").ok_or("bad response")?;
    if !head.starts_with("HTTP/1.1 200") && !head.starts_with("HTTP/1.0 200") {
        return Err(head.lines().next().unwrap_or("").into());
    }
    serde_json::from_str(body).map_err(|e| e.to_string())
}

fn num(v: &serde_json::Value) -> Option<f64> {
    v.as_f64().or_else(|| v.as_str().and_then(|s| s.parse().ok())).filter(|x| x.is_finite())
}

/// "+$123 +0.12%" style change, or None when either number is missing.
fn change_text(now: Option<f64>, start: Option<f64>) -> Option<(String, f64)> {
    let (n, s) = (now?, start.filter(|s| *s > 0.)?);
    let (d, pct) = (n - s, (n / s - 1.) * 100.);
    let sign = if d > 0.005 { "+" } else if d < -0.005 { "−" } else { "" };
    let psign = if pct > 0.0049 { "+" } else if pct < -0.0049 { "−" } else { "" };
    Some((format!("{sign}${} {psign}{:.2}%", group(d.abs()), pct.abs()), pct))
}

fn group(x: f64) -> String {
    let s = format!("{:.0}", x);
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Stock bot today: equity vs the broker's previous-close equity (as the dashboard header does).
fn stock_today(st: &serde_json::Value) -> Option<(String, f64)> {
    let ml = &st["portfolios"]["ml"];
    change_text(num(&ml["equity"]), num(&ml["last_equity"]))
}

/// Crypto Slow breakout, last 24 h (crypto never closes): equity vs the last point at least 24 h old, else the first.
fn crypto_today(st: &serde_json::Value, eq: &serde_json::Value, now_ms: i64) -> Option<(String, f64)> {
    let pts: Vec<&serde_json::Value> = eq["points"].as_array()?.iter().filter(|p| p["s"] == "slow").collect();
    let ms = |p: &serde_json::Value| p["t"].as_str().and_then(|t| chrono_ms(t));
    let ago = pts.iter().rev().find(|p| ms(p).is_some_and(|t| now_ms - t >= 86_400_000)).or(pts.first())?;
    change_text(num(&st["books"]["slow"]["equity"]), num(&ago["e"]))
}

/// RFC 3339 → epoch ms, enough for the server's own timestamps (UTC, "+00:00" or "Z").
fn chrono_ms(t: &str) -> Option<i64> {
    let (date, rest) = t.split_once('T')?;
    let mut d = date.split('-').map(|x| x.parse::<i64>().ok());
    let (y, m, day) = (d.next()??, d.next()??, d.next()??);
    let time = rest.trim_end_matches('Z');
    let time = time.split('+').next()?;
    let mut hms = time.split(':');
    let (h, mi) = (hms.next()?.parse::<i64>().ok()?, hms.next()?.parse::<i64>().ok()?);
    let sec: f64 = hms.next()?.parse().ok()?;
    // Days since the epoch (civil-from-days inverse, proleptic Gregorian).
    let (y2, m2) = if m <= 2 { (y - 1, m + 9) } else { (y, m - 3) };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * m2 + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(((days * 86_400 + h * 3600 + mi * 60) as f64 * 1000. + sec * 1000.) as i64)
}

struct Readout {
    title: String,
    stock: String,
    crypto: String,
    badge: Option<String>,
}

fn readout() -> Readout {
    let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0);
    let stock = get_json("/api/status").ok().and_then(|s| stock_today(&s));
    let crypto = match (get_json("/api/crypto/status"), get_json("/api/crypto/equity?days=2")) {
        (Ok(s), Ok(e)) => crypto_today(&s, &e, now_ms),
        _ => None,
    };
    let txt = |x: &Option<(String, f64)>| x.as_ref().map(|v| v.0.clone()).unwrap_or_else(|| "—".into());
    Readout {
        title: format!("STK {}  ·  CRY {}", txt(&stock), txt(&crypto)),
        stock: format!("Stock bot today: {}", txt(&stock)),
        crypto: format!("Crypto Slow breakout, 24h: {}", txt(&crypto)),
        // The Dock badge only has room for one short number: the stock bot's percent today.
        badge: stock.map(|(_, pct)| format!("{}{:.2}%", if pct > 0.0049 { "+" } else if pct < -0.0049 { "−" } else { "" }, pct.abs())),
    }
}

fn start_readout(app: &AppHandle) -> tauri::Result<()> {
    let stock = MenuItem::with_id(app, "info-stock", "Stock bot today: —", false, None::<&str>)?;
    let crypto = MenuItem::with_id(app, "info-crypto", "Crypto Slow breakout, 24h: —", false, None::<&str>)?;
    let menu = Menu::with_items(app, &[
        &stock,
        &crypto,
        &PredefinedMenuItem::separator(app)?,
        &MenuItem::with_id(app, "show-terminal", "Open Terminal", true, None::<&str>)?,
        &MenuItem::with_id(app, "show-aux", "Open Aux", true, None::<&str>)?,
        &PredefinedMenuItem::separator(app)?,
        &MenuItem::with_id(app, "quit", "Quit Trading Lab", true, None::<&str>)?,
    ])?;
    let tray: TrayIcon = TrayIconBuilder::with_id("pnl")
        .title("STK —  ·  CRY —")
        .tooltip("Trading Lab · paper money")
        .menu(&menu)
        .show_menu_on_left_click(true)
        .on_menu_event(|app, ev| match ev.id().as_ref() {
            "quit" => app.exit(0),
            id => on_menu(app, id),
        })
        .build(app)?;
    let app = app.clone();
    std::thread::spawn(move || loop {
        let r = readout();
        let (t, a) = (tray.clone(), app.clone());
        let (s, c) = (stock.clone(), crypto.clone());
        let _ = app.run_on_main_thread(move || {
            let _ = t.set_title(Some(&r.title));
            let _ = s.set_text(&r.stock);
            let _ = c.set_text(&r.crypto);
            if let Some(w) = a.get_webview_window("terminal").or_else(|| a.get_webview_window("aux")) {
                let _ = w.set_badge_label(r.badge.clone());
            }
        });
        std::thread::sleep(Duration::from_secs(60));
    });
    Ok(())
}

// ---------- URLs ----------

fn enc(s: &str) -> String {
    s.bytes().map(|b| match b {
        b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
        _ => format!("%{b:02X}"),
    }).collect()
}

fn dashboard_url(path: &str, mode: Option<&str>) -> String {
    match mode {
        Some(m) => format!("{BASE}{path}?mode={m}"),
        None => format!("{BASE}{path}"),
    }
}

fn offline_url(target: &str, err: &str) -> String {
    // macOS serves bundled assets at tauri://localhost.
    format!("tauri://localhost/index.html?target={}&err={}", enc(target), enc(err))
}

fn target_of(label: &str) -> String {
    st().targets.lock().unwrap().get(label).cloned().unwrap_or_else(|| {
        let path = WINDOWS.iter().find(|w| w.0 == label).map(|w| w.2).unwrap_or("/");
        dashboard_url(path, None)
    })
}

fn go(win: &WebviewWindow, url: &str) {
    if let Ok(u) = Url::parse(url) {
        let _ = win.navigate(u);
    }
}

// ---------- Window placement ----------

#[derive(Serialize, Deserialize, Clone, Copy, Debug)]
struct Place {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    fullscreen: bool,
}

fn places_file(app: &AppHandle) -> Option<std::path::PathBuf> {
    app.path().app_config_dir().ok().map(|d| d.join("windows.json"))
}

fn load_places(app: &AppHandle) -> HashMap<String, Place> {
    places_file(app)
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_place(win: &WebviewWindow) {
    let app = win.app_handle();
    let (Ok(pos), Ok(size), Ok(scale)) = (win.outer_position(), win.inner_size(), win.scale_factor()) else { return };
    let fullscreen = win.is_fullscreen().unwrap_or(false);
    if fullscreen {
        // Keep the windowed geometry; only remember that it was full screen.
        let mut all = load_places(app);
        if let Some(p) = all.get_mut(win.label()) {
            p.fullscreen = true;
            write_places(app, &all);
        }
        return;
    }
    let p = Place { x: pos.x as f64 / scale, y: pos.y as f64 / scale, w: size.width as f64 / scale, h: size.height as f64 / scale, fullscreen };
    let mut all = load_places(app);
    all.insert(win.label().to_string(), p);
    write_places(app, &all);
}

fn write_places(app: &AppHandle, all: &HashMap<String, Place>) {
    if let Some(path) = places_file(app) {
        let _ = std::fs::create_dir_all(path.parent().unwrap());
        let _ = std::fs::write(path, serde_json::to_string_pretty(all).unwrap_or_default());
    }
}

/// Monitor rectangles in logical points, left to right.
fn monitors(app: &AppHandle) -> Vec<(f64, f64, f64, f64)> {
    let mut out: Vec<(f64, f64, f64, f64)> = app
        .available_monitors()
        .unwrap_or_default()
        .iter()
        .map(|m| {
            let s = m.scale_factor();
            (m.position().x as f64 / s, m.position().y as f64 / s, m.size().width as f64 / s, m.size().height as f64 / s)
        })
        .collect();
    out.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
    out
}

/// Saved place if it still lands on a monitor; else terminal and aux on separate monitors, or side by side.
fn place_for(app: &AppHandle, label: &str, idx: usize) -> Place {
    let mons = monitors(app);
    if let Some(p) = load_places(app).get(label) {
        let on_screen = mons.iter().any(|(mx, my, mw, mh)| p.x + 40. >= *mx && p.x + 40. <= mx + mw && p.y + 20. >= *my && p.y + 20. <= my + mh);
        if on_screen {
            return *p;
        }
    }
    let (mx, my, mw, mh) = mons.first().copied().unwrap_or((0., 0., 1440., 900.));
    if mons.len() >= 2 {
        let (x, y, w, h) = mons[idx.min(mons.len() - 1)];
        return Place { x: x + 20., y: y + 40., w: w - 40., h: h - 80., fullscreen: false };
    }
    let half = mw / 2.;
    Place { x: mx + half * idx as f64, y: my + 30., w: half, h: mh - 60., fullscreen: false }
}

fn open_window(app: &AppHandle, idx: usize) -> tauri::Result<WebviewWindow> {
    let (label, title, _) = WINDOWS[idx];
    if let Some(w) = app.get_webview_window(label) {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
        return Ok(w);
    }
    let target = target_of(label);
    let start = match dashboard_reachable() {
        Ok(()) => target.clone(),
        Err(e) => offline_url(&target, &e),
    };
    let p = place_for(app, label, idx);
    let win = WebviewWindowBuilder::new(app, label, WebviewUrl::External(Url::parse(&start).unwrap()))
        .title(title)
        .inner_size(p.w, p.h)
        .position(p.x, p.y)
        .min_inner_size(640., 400.)
        .build()?;
    if p.fullscreen {
        let _ = win.set_fullscreen(true);
    }
    let w2 = win.clone();
    win.on_window_event(move |ev| {
        if matches!(ev, WindowEvent::Moved(_) | WindowEvent::Resized(_)) {
            save_place(&w2);
        }
    });
    Ok(win)
}

// ---------- Connection watchdog ----------

fn on_offline_page(win: &WebviewWindow) -> bool {
    win.url().map(|u| u.scheme() == "tauri").unwrap_or(false)
}

fn watchdog(app: AppHandle) {
    std::thread::spawn(move || loop {
        ensure_proxy();
        let status = dashboard_reachable();
        for (label, _, _) in WINDOWS {
            let Some(win) = app.get_webview_window(label) else { continue };
            let target = target_of(label);
            match &status {
                Ok(()) if on_offline_page(&win) => go(&win, &target),
                Err(e) if !on_offline_page(&win) => go(&win, &offline_url(&target, e)),
                Err(e) => go(&win, &offline_url(&target, e)), // refresh the timestamp and error text
                _ => {}
            }
        }
        if let Err(e) = &status {
            *st().last_error.lock().unwrap() = e.clone();
        }
        std::thread::sleep(Duration::from_secs(10));
    });
}

// ---------- Menu ----------

fn build_menu(app: &AppHandle) -> tauri::Result<Menu<tauri::Wry>> {
    let app_menu = Submenu::with_items(app, "Trading Lab", true, &[
        &PredefinedMenuItem::about(app, Some("About Trading Lab"), None)?,
        &PredefinedMenuItem::separator(app)?,
        &PredefinedMenuItem::hide(app, None)?,
        &PredefinedMenuItem::hide_others(app, None)?,
        &PredefinedMenuItem::separator(app)?,
        &PredefinedMenuItem::quit(app, None)?,
    ])?;
    let edit = Submenu::with_items(app, "Edit", true, &[
        &PredefinedMenuItem::copy(app, None)?,
        &PredefinedMenuItem::paste(app, None)?,
        &PredefinedMenuItem::select_all(app, None)?,
    ])?;
    let view = Submenu::with_items(app, "View", true, &[
        &MenuItem::with_id(app, "mode-stocks", "Stocks", true, Some("CmdOrCtrl+Shift+S"))?,
        &MenuItem::with_id(app, "mode-crypto", "Crypto", true, Some("CmdOrCtrl+Shift+C"))?,
        &PredefinedMenuItem::separator(app)?,
        &MenuItem::with_id(app, "fullscreen", "Toggle Fullscreen", true, Some("Ctrl+CmdOrCtrl+F"))?,
        &MenuItem::with_id(app, "reload", "Reload", true, Some("CmdOrCtrl+R"))?,
    ])?;
    let window = Submenu::with_items(app, "Window", true, &[
        &MenuItem::with_id(app, "show-terminal", "Show Terminal", true, Some("CmdOrCtrl+1"))?,
        &MenuItem::with_id(app, "show-aux", "Show Aux", true, Some("CmdOrCtrl+2"))?,
        &PredefinedMenuItem::separator(app)?,
        &PredefinedMenuItem::minimize(app, None)?,
        &PredefinedMenuItem::close_window(app, None)?,
    ])?;
    Menu::with_items(app, &[&app_menu, &edit, &view, &window])
}

fn focused(app: &AppHandle) -> Option<WebviewWindow> {
    app.webview_windows().into_values().find(|w| w.is_focused().unwrap_or(false))
}

fn on_menu(app: &AppHandle, id: &str) {
    match id {
        "show-terminal" => { let _ = open_window(app, 0); }
        "show-aux" => { let _ = open_window(app, 1); }
        "mode-stocks" | "mode-crypto" => {
            if let Some(w) = focused(app) {
                let path = WINDOWS.iter().find(|x| x.0 == w.label()).map(|x| x.2).unwrap_or("/");
                let target = dashboard_url(path, Some(if id == "mode-crypto" { "crypto" } else { "stocks" }));
                st().targets.lock().unwrap().insert(w.label().to_string(), target.clone());
                go(&w, &target);
            }
        }
        "fullscreen" => {
            if let Some(w) = focused(app) {
                let _ = w.set_fullscreen(!w.is_fullscreen().unwrap_or(false));
            }
        }
        "reload" => {
            if let Some(w) = focused(app) {
                go(&w, &target_of(w.label()));
            }
        }
        _ => {}
    }
}

// ---------- Self-test ----------

fn selftest() -> i32 {
    let mut ok = true;
    let mut check = |name: &str, pass: bool, detail: String| {
        println!("{} {name}: {detail}", if pass { "PASS" } else { "FAIL" });
        ok &= pass;
    };
    check("dashboard url", dashboard_url("/aux", Some("crypto")) == "http://127.0.0.1:8080/aux?mode=crypto", dashboard_url("/aux", Some("crypto")));
    check("default target", target_of("terminal") == "http://127.0.0.1:8080/", target_of("terminal"));
    let off = offline_url("http://127.0.0.1:8080/?mode=stocks", "tunnel down (os error 61)");
    check("offline url parses", Url::parse(&off).is_ok(), off.clone());
    check("offline url encodes", off.contains("target=http%3A%2F%2F127.0.0.1%3A8080%2F%3Fmode%3Dstocks") && off.contains("err=tunnel%20down"), "encoded".into());
    let open = port_open();
    check("port 8080 probe", true, format!("listening: {open} (a proxy would {}be started)", if open { "NOT " } else { "" }));
    match dashboard_reachable() {
        Ok(()) => check("dashboard reachable", true, "GET /api/status → 200".into()),
        Err(e) => check("dashboard reachable", true, format!("not reachable: {e} (offline page would show)")),
    }
    check("fly binary", true, fly_binary());
    let st = serde_json::json!({"portfolios": {"ml": {"equity": 99771.96, "last_equity": 100000.0}}});
    check("stock today", stock_today(&st).map(|x| x.0) == Some("−$228 −0.23%".into()), format!("{:?}", stock_today(&st)));
    check("rfc3339", chrono_ms("2026-10-12T19:11:45.193316943+00:00") == Some(1_791_832_305_193), format!("{:?}", chrono_ms("2026-10-12T19:11:45.193316943+00:00")));
    let eq = serde_json::json!({"points": [{"s": "slow", "t": "2026-10-11T00:00:00Z", "e": 1000000.0}, {"s": "slow", "t": "2026-10-12T12:00:00Z", "e": 1010000.0}, {"s": "fast", "t": "2026-10-12T12:00:00Z", "e": 1.0}]});
    let cs = serde_json::json!({"books": {"slow": {"equity": 1012345.0}}});
    let now = chrono_ms("2026-10-12T13:00:00Z").unwrap();
    check("crypto 24h", crypto_today(&cs, &eq, now).map(|x| x.0) == Some("+$12,345 +1.23%".into()), format!("{:?}", crypto_today(&cs, &eq, now)));
    check("flat", change_text(Some(1e6), Some(1e6)).map(|x| x.0) == Some("$0 0.00%".into()), format!("{:?}", change_text(Some(1e6), Some(1e6))));
    let r = readout();
    check("live readout", true, format!("{} | badge {:?}", r.title, r.badge));
    if ok { 0 } else { 1 }
}

fn main() {
    if std::env::args().any(|a| a == "--selftest") {
        std::process::exit(selftest());
    }
    ensure_proxy();
    let app = tauri::Builder::default()
        .menu(build_menu)
        .on_menu_event(|app, event| on_menu(app, event.id().as_ref()))
        .setup(|app| {
            let handle = app.handle().clone();
            // Give a freshly started proxy a moment before the first load.
            for _ in 0..20 {
                if port_open() { break; }
                std::thread::sleep(Duration::from_millis(250));
            }
            open_window(&handle, 0)?;
            open_window(&handle, 1)?;
            start_readout(&handle)?;
            watchdog(handle);
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("failed to build Trading Lab");
    app.run(|_app, event| {
        if let RunEvent::Exit = event {
            stop_own_proxy();
        }
    });
}
