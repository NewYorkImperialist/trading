// Trading Lab: two native windows (Terminal, Aux) around the Paper Lab dashboards served from Fly
// through `fly proxy`. The app reuses an existing tunnel on 127.0.0.1:18917 or starts one, shows a
// local status page while the dashboard is unreachable, and remembers each window's place. A tunnel
// that stops answering (common after sleep or a network change) is replaced, and the Fly agent is
// restarted if that alone doesn't bring it back.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::{AppHandle, Manager, RunEvent, Url, WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent};

// Not 8080: macOS's web content filter (webfilterproxyd, Screen Time content limits) intercepts local
// connections to 8080 and resets them, so the dashboard looked "down" with a perfectly good tunnel.
// If something ever intercepts the port in use (accepts connections with no real program listening, as
// the filter does on 8080), the app moves to the next one.
const PORTS: [&str; 3] = ["18917", "28917", "38917"];
fn port() -> &'static str {
    PORTS[*st().port.lock().unwrap() % PORTS.len()]
}
fn host() -> String {
    format!("127.0.0.1:{}", port())
}
fn base() -> String {
    format!("http://127.0.0.1:{}", port())
}
const FLY_APP: &str = "paper-lab-jl";
const WINDOWS: [(&str, &str, &str); 2] = [("terminal", "Trading Lab — Terminal", "/"), ("aux", "Trading Lab — Aux", "/aux")];

#[derive(Default)]
struct State {
    /// Dashboard URL each window should show (path plus optional ?mode=).
    targets: Mutex<HashMap<String, String>>,
    /// The proxy this app started, if any. A tunnel that was already running is never touched.
    child: Mutex<Option<Child>>,
    last_error: Mutex<String>,
    /// Index into PORTS of the tunnel port in use.
    port: Mutex<usize>,
    /// Watchdog bookkeeping: failed checks in a row, tunnel restarts since the last success, last tick.
    heal: Mutex<(u32, u32, Option<Instant>)>,
}
static STATE: OnceLock<State> = OnceLock::new();
fn st() -> &'static State {
    STATE.get_or_init(State::default)
}

// ---------- Tunnel ----------

fn port_open() -> bool {
    let addr: SocketAddr = host().parse().unwrap();
    TcpStream::connect_timeout(&addr, Duration::from_millis(400)).is_ok()
}

/// GET /api/status over the tunnel; Ok when it answers 200.
fn dashboard_reachable() -> Result<(), String> {
    let addr: SocketAddr = host().parse().unwrap();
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

/// Whether any process on the Mac (any user) is listening on `port`. netstat sees all of them; lsof only
/// sees this user's.
fn has_listener(port: &str) -> bool {
    let Ok(out) = Command::new("/usr/sbin/netstat").args(["-an", "-p", "tcp"]).output() else { return true };
    listening_in(&String::from_utf8_lossy(&out.stdout), port)
}
fn listening_in(netstat: &str, port: &str) -> bool {
    netstat.lines().any(|l| l.contains("LISTEN") && l.split_whitespace().nth(3).is_some_and(|a| a.ends_with(&format!(".{port}"))))
}

/// Move to the next tunnel port and point every window's target at it.
fn switch_port() -> String {
    let old = base();
    { let mut i = st().port.lock().unwrap(); *i = (*i + 1) % PORTS.len(); }
    let new = base();
    for t in st().targets.lock().unwrap().values_mut() {
        if let Some(rest) = t.strip_prefix(&old) { *t = format!("{new}{rest}"); }
    }
    format!("port {} was intercepted by something on this Mac; moved the tunnel to {}", old.rsplit(':').next().unwrap_or(""), port())
}

/// Start `fly proxy` only if nothing listens on the port and our own proxy isn't alive. A port that
/// answers with no listener behind it (a filter intercepting it) is abandoned for the next one.
fn ensure_proxy() {
    let mut child = st().child.lock().unwrap();
    if let Some(c) = child.as_mut() {
        if matches!(c.try_wait(), Ok(None)) {
            return;
        }
        *child = None;
    }
    for _ in 0..PORTS.len() {
        if !port_open() {
            break;
        }
        if has_listener(port()) {
            return;
        }
        let note = switch_port();
        *st().last_error.lock().unwrap() = note;
    }
    if port_open() {
        return;
    }
    let log = std::fs::OpenOptions::new().create(true).append(true).open(proxy_log());
    let (out, err) = match log.and_then(|f| Ok((f.try_clone()?, f))) {
        Ok((a, b)) => (Stdio::from(a), Stdio::from(b)),
        Err(_) => (Stdio::null(), Stdio::null()),
    };
    match Command::new(fly_binary())
        .args(["proxy", &format!("{}:8080", port()), "-a", FLY_APP])
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err)
        .spawn()
    {
        Ok(c) => *child = Some(c),
        Err(e) => *st().last_error.lock().unwrap() = format!("could not start fly proxy: {e}"),
    }
}

/// Log file for the proxy's own output, so a failing tunnel can be diagnosed afterwards.
fn proxy_log() -> std::path::PathBuf {
    let dir = std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default()).join("Library/Logs/TradingLab");
    let _ = std::fs::create_dir_all(&dir);
    dir.join("fly-proxy.log")
}

/// The command line of whatever (of this user's) listens on the tunnel port, if anything.
fn port_owner() -> Option<(String, String)> {
    let out = Command::new("/usr/sbin/lsof").args(["-nP", "-t", &format!("-iTCP:{}", port()), "-sTCP:LISTEN"]).output().ok()?;
    let pid = String::from_utf8_lossy(&out.stdout).lines().next()?.trim().to_string();
    let cmd = Command::new("/bin/ps").args(["-o", "command=", "-p", &pid]).output().ok()?;
    Some((pid, String::from_utf8_lossy(&cmd.stdout).trim().to_string()))
}

/// A `fly proxy` for this app: safe to replace even if another process started it.
fn is_our_tunnel_cmd(cmd: &str) -> bool {
    (cmd.contains("fly") || cmd.contains("flyctl")) && cmd.contains(" proxy ") && PORTS.iter().any(|p| cmd.contains(&format!("{p}:8080"))) && cmd.contains(FLY_APP)
}

/// What the watchdog should do after a failed check: None = wait, Some(false) = replace the tunnel,
/// Some(true) = also restart the Fly agent (every third restart that didn't help).
fn heal_action(fails: u32, woke: bool, heals: u32) -> Option<bool> {
    (woke || fails >= 2).then_some((heals + 1) % 3 == 0)
}

/// Replace the tunnel: stop ours, stop a stale `fly proxy` for this app started elsewhere, move to the next
/// port if anything else still holds this one, optionally restart the Fly agent, then start a fresh proxy
/// and give it a few seconds to listen. Other programs are never killed. Returns a note on a port move.
fn restart_tunnel(agent: bool) -> Option<String> {
    stop_own_proxy();
    if let Some((pid, cmd)) = port_owner() {
        if is_our_tunnel_cmd(&cmd) {
            let _ = Command::new("/bin/kill").arg(&pid).status();
            std::thread::sleep(Duration::from_millis(500));
        }
    }
    // Still taken (another program, one we can't see, or a filter): use the next port instead.
    let mut note = None;
    for _ in 0..PORTS.len() {
        if !port_open() { break; }
        note = Some(switch_port());
    }
    if agent {
        let _ = Command::new(fly_binary()).args(["agent", "restart"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
    }
    ensure_proxy();
    for _ in 0..20 {
        if port_open() { break; }
        std::thread::sleep(Duration::from_millis(250));
    }
    note
}

/// A hint from the proxy's log when the cause is something the app can't fix itself.
fn proxy_hint() -> Option<&'static str> {
    let log = std::fs::read_to_string(proxy_log()).ok()?;
    let tail = &log[log.len().saturating_sub(4000)..];
    let t = tail.to_lowercase();
    (t.contains("not logged in") || t.contains("unauthorized") || t.contains("auth token") || t.contains("fly auth login"))
        .then_some("Fly login expired: run `fly auth login` in Terminal")
}

fn stop_own_proxy() {
    if let Some(mut c) = st().child.lock().unwrap().take() {
        let _ = c.kill();
        let _ = c.wait();
    }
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
        Some(m) => format!("{}{path}?mode={m}", base()),
        None => format!("{}{path}", base()),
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
        let mut status = dashboard_reachable();
        // A tick far later than 10 s means the Mac slept: its tunnel is very likely dead, so heal at once.
        let now = Instant::now();
        let woke = st().heal.lock().unwrap().2.is_some_and(|t| now.duration_since(t) > Duration::from_secs(45));
        st().heal.lock().unwrap().2 = Some(now);
        match &status {
            Ok(()) => *st().heal.lock().unwrap() = (0, 0, Some(now)),
            Err(e) => {
                let (fails, heals) = { let mut h = st().heal.lock().unwrap(); h.0 += 1; (h.0, h.1) };
                if let Some(agent) = heal_action(fails, woke, heals) {
                    { let mut h = st().heal.lock().unwrap(); h.0 = 0; h.1 += 1; }
                    let blocked = restart_tunnel(agent);
                    status = dashboard_reachable();
                    if let Err(e2) = &status {
                        let n = heals + 1;
                        let why = blocked.or_else(|| proxy_hint().map(String::from));
                        status = Err(match why {
                            Some(w) => format!("{e2}; {w}"),
                            None => format!("{e2}; restarted the tunnel{} (attempt {n})", if agent { " and the Fly agent" } else { "" }),
                        });
                    }
                } else {
                    status = Err(e.clone());
                }
            }
        }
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
    check("dashboard url", dashboard_url("/aux", Some("crypto")) == "http://127.0.0.1:18917/aux?mode=crypto", dashboard_url("/aux", Some("crypto")));
    check("default target", target_of("terminal") == "http://127.0.0.1:18917/", target_of("terminal"));
    let off = offline_url("http://127.0.0.1:18917/?mode=stocks", "tunnel down (os error 61)");
    check("offline url parses", Url::parse(&off).is_ok(), off.clone());
    check("offline url encodes", off.contains("target=http%3A%2F%2F127.0.0.1%3A18917%2F%3Fmode%3Dstocks") && off.contains("err=tunnel%20down"), "encoded".into());
    let open = port_open();
    check("tunnel port probe", true, format!("listening: {open} (a proxy would {}be started)", if open { "NOT " } else { "" }));
    match dashboard_reachable() {
        Ok(()) => check("dashboard reachable", true, "GET /api/status → 200".into()),
        Err(e) => check("dashboard reachable", true, format!("not reachable: {e} (offline page would show)")),
    }
    check("fly binary", true, fly_binary());
    check("own tunnel detected", is_our_tunnel_cmd("/opt/homebrew/bin/fly proxy 18917:8080 -a paper-lab-jl"), "fly proxy for this app".into());
    check("other programs left alone", !is_our_tunnel_cmd("python3 -m http.server 18917") && !is_our_tunnel_cmd("/opt/homebrew/bin/fly proxy 18917:8080 -a other-app") && !is_our_tunnel_cmd("/opt/homebrew/bin/fly proxy 8080:8080 -a paper-lab-jl"), "http.server, other app".into());
    let plan: Vec<_> = [(1, false, 0), (2, false, 0), (1, true, 0), (2, false, 1), (2, false, 2)].iter().map(|&(f, w, h)| heal_action(f, w, h)).collect();
    let ns = "tcp4  0  0  *.18917   *.*   LISTEN\ntcp4  0  0  127.0.0.1.54864  127.0.0.1.28917  ESTABLISHED\n";
    check("listener detection", listening_in(ns, "18917") && !listening_in(ns, "28917") && !listening_in(ns, "8917"), "LISTEN rows only, exact port".into());
    check("backup ports recognised", is_our_tunnel_cmd("/opt/homebrew/bin/fly proxy 28917:8080 -a paper-lab-jl"), "28917".into());
    let before = target_of("aux");
    st().targets.lock().unwrap().insert("aux".into(), format!("{}/aux?mode=crypto", base()));
    let note = switch_port();
    let moved = target_of("aux");
    check("port switch moves windows", moved == "http://127.0.0.1:28917/aux?mode=crypto" && base() == "http://127.0.0.1:28917", format!("{before} -> {moved}; {note}"));
    while port() != PORTS[0] { switch_port(); }
    st().targets.lock().unwrap().clear();
    check("heal plan", plan == [None, Some(false), Some(false), Some(false), Some(true)], format!("{plan:?}"));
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
            watchdog(handle);
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("failed to build Trading Lab");
    app.run(|_app, event| {
        if let RunEvent::Exit = event {
            stop_own_proxy();
            // Nothing of Trading Lab's keeps running once it quits: also stop Fly's background agent (any
            // `fly` command starts it again on demand).
            let _ = Command::new(fly_binary()).args(["agent", "stop"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
        }
    });
}
