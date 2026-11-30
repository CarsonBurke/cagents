//! Spike for #5557 item 6: agents driving CEF over the DevTools protocol.
//!
//! Opens `CDP_PANES` off-screen panes on `pages/cdp.html`, attaches an
//! in-process DevTools observer to the first (what an agent-facing
//! `cagents browser` tool would use), and drives it with raw CDP through
//! `SendDevToolsMessage` while an external client (Playwright over
//! `remote_debugging_port`, started by `wrappers/cdp-pw`) drives the same pane.
//! It records in-process round trips, which responses and events reach the
//! observer, and the pane's paint intervals with and without the clients.
//!
//! `CDP_MODE=cookie-set` / `cookie-get` instead writes or reads a persistent
//! cookie through the in-process session, for the password-store check.
//! Prints one `SPIKE_RESULT {json}`.

use cef::{args::Args, rc::Rc as _, *};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

fn env(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_string())
}
fn env_u(name: &str, default: u64) -> u64 {
    env(name, &default.to_string()).parse().unwrap_or(default)
}

static START: OnceLock<Instant> = OnceLock::new();
fn ms() -> f64 {
    START.get().unwrap().elapsed().as_secs_f64() * 1e3
}

struct SendBrowser(Browser);
unsafe impl Send for SendBrowser {}
static BROWSERS: Mutex<Vec<SendBrowser>> = Mutex::new(Vec::new());
struct SendRegistration(#[allow(dead_code)] Registration);
unsafe impl Send for SendRegistration {}
static REGISTRATIONS: Mutex<Vec<SendRegistration>> = Mutex::new(Vec::new());
static PAINTS: Mutex<BTreeMap<i32, Vec<f64>>> = Mutex::new(BTreeMap::new());
static LOADED: Mutex<BTreeMap<i32, f64>> = Mutex::new(BTreeMap::new());
static CLOSED: AtomicU32 = AtomicU32::new(0);
static VIEW: OnceLock<(i32, i32, f32)> = OnceLock::new();

/// What the in-process observer saw.
#[derive(Default)]
struct InProc {
    /// id -> (sent at ms, method)
    sent: HashMap<i64, (f64, String)>,
    /// (method, round trip ms, ok, response bytes, received at ms)
    results: Vec<(String, f64, bool, usize, f64)>,
    /// Full responses kept for probes, by id.
    kept: HashMap<i64, Value>,
    foreign_responses: u64,
    events: BTreeMap<String, u64>,
    console: Vec<String>,
    attached: u32,
    detached: u32,
    unparsed: u64,
}
static INPROC: Mutex<Option<InProc>> = Mutex::new(None);
static NEXT_ID: AtomicI32 = AtomicI32::new(1);

fn with_inproc<R>(f: impl FnOnce(&mut InProc) -> R) -> R {
    f(INPROC.lock().unwrap().get_or_insert_with(InProc::default))
}

#[derive(Clone, Copy)]
struct Handler;

wrap_render_handler! {
    struct RenderHandlerBuilder {
        handler: Handler,
    }

    impl RenderHandler {
        fn view_rect(&self, _browser: Option<&mut Browser>, rect: Option<&mut Rect>) {
            if let Some(rect) = rect {
                let (w, h, _) = *VIEW.get().unwrap();
                *rect = Rect { x: 0, y: 0, width: w, height: h };
            }
        }

        fn screen_info(&self, _browser: Option<&mut Browser>, screen_info: Option<&mut ScreenInfo>) -> ::std::os::raw::c_int {
            let Some(screen_info) = screen_info else { return 0 };
            let (w, h, dsf) = *VIEW.get().unwrap();
            screen_info.device_scale_factor = dsf;
            screen_info.rect = Rect { x: 0, y: 0, width: w, height: h };
            screen_info.available_rect = screen_info.rect.clone();
            1
        }

        fn on_paint(
            &self,
            browser: Option<&mut Browser>,
            type_: PaintElementType,
            _dirty_rects: Option<&[Rect]>,
            _buffer: *const u8,
            _width: ::std::os::raw::c_int,
            _height: ::std::os::raw::c_int,
        ) {
            if type_ == PaintElementType::VIEW {
                paint(browser);
            }
        }

        fn on_accelerated_paint(
            &self,
            browser: Option<&mut Browser>,
            type_: PaintElementType,
            _dirty_rects: Option<&[Rect]>,
            _info: Option<&AcceleratedPaintInfo>,
        ) {
            if type_ == PaintElementType::VIEW {
                paint(browser);
            }
        }
    }
}

fn paint(browser: Option<&mut Browser>) {
    let Some(browser) = browser else { return };
    let now = ms();
    PAINTS.lock().unwrap().entry(browser.identifier()).or_default().push(now);
}

wrap_life_span_handler! {
    struct LifeSpanBuilder {
        handler: Handler,
    }

    impl LifeSpanHandler {
        fn on_after_created(&self, browser: Option<&mut Browser>) {
            if let Some(browser) = browser {
                BROWSERS.lock().unwrap().push(SendBrowser(browser.clone()));
            }
        }

        fn on_before_close(&self, _browser: Option<&mut Browser>) {
            CLOSED.fetch_add(1, Ordering::SeqCst);
        }
    }
}

wrap_load_handler! {
    struct LoadBuilder {
        handler: Handler,
    }

    impl LoadHandler {
        fn on_load_end(&self, browser: Option<&mut Browser>, frame: Option<&mut Frame>, _http_status_code: ::std::os::raw::c_int) {
            if frame.map(|f| f.is_main() == 1).unwrap_or(false) {
                if let Some(browser) = browser {
                    LOADED.lock().unwrap().entry(browser.identifier()).or_insert(ms());
                }
            }
        }
    }
}

wrap_client! {
    struct ClientBuilder {
        render: RenderHandler,
        life: LifeSpanHandler,
        load: LoadHandler,
    }

    impl Client {
        fn render_handler(&self) -> Option<RenderHandler> { Some(self.render.clone()) }
        fn life_span_handler(&self) -> Option<LifeSpanHandler> { Some(self.life.clone()) }
        fn load_handler(&self) -> Option<LoadHandler> { Some(self.load.clone()) }
    }
}

wrap_dev_tools_message_observer! {
    struct Observer {
        handler: Handler,
    }

    impl DevToolsMessageObserver {
        fn on_dev_tools_message(&self, _browser: Option<&mut Browser>, message: Option<&[u8]>) -> ::std::os::raw::c_int {
            let now = ms();
            let Some(bytes) = message else { return 1 };
            let Ok(v) = serde_json::from_slice::<Value>(bytes) else {
                with_inproc(|s| s.unparsed += 1);
                return 1;
            };
            with_inproc(|s| {
                if let Some(id) = v.get("id").and_then(Value::as_i64) {
                    match s.sent.remove(&id) {
                        Some((sent, method)) => {
                            s.results.push((method, now - sent, v.get("error").is_none(), bytes.len(), now));
                            s.kept.insert(id, v);
                        }
                        None => s.foreign_responses += 1,
                    }
                } else if let Some(method) = v.get("method").and_then(Value::as_str) {
                    *s.events.entry(method.to_string()).or_default() += 1;
                    if method == "Runtime.consoleAPICalled" {
                        let text = v.pointer("/params/args/0/value").and_then(Value::as_str).unwrap_or("").to_string();
                        if s.console.len() < 400 {
                            s.console.push(text);
                        }
                    }
                }
            });
            // Handled here; CEF doesn't split it into result/event callbacks.
            1
        }

        fn on_dev_tools_agent_attached(&self, _browser: Option<&mut Browser>) {
            with_inproc(|s| s.attached += 1);
        }

        fn on_dev_tools_agent_detached(&self, _browser: Option<&mut Browser>) {
            with_inproc(|s| s.detached += 1);
        }
    }
}

#[derive(Clone)]
struct PmApp {
    flags: Vec<String>,
}

wrap_app! {
    struct AppBuilder {
        app: PmApp,
    }

    impl App {
        fn on_before_command_line_processing(
            &self,
            _process_type: Option<&CefStringUtf16>,
            command_line: Option<&mut CommandLine>,
        ) {
            let Some(command_line) = command_line else { return };
            for flag in &self.app.flags {
                let flag = flag.trim_start_matches("--");
                if let Some((name, value)) = flag.split_once('=') {
                    command_line.append_switch_with_value(Some(&name.into()), Some(&value.into()));
                } else if !flag.is_empty() {
                    command_line.append_switch(Some(&flag.into()));
                }
            }
        }
    }
}

/// Work for the UI thread: 0 = send a CDP message, 1 = close, 2 = attach the
/// observer, 3 = release the observers.
#[derive(Clone)]
struct Op {
    kind: u8,
    index: usize,
    id: i64,
    method: String,
    message: String,
}

wrap_task! {
    struct OpTask {
        op: Op,
    }

    impl Task {
        fn execute(&self) {
            let browsers = BROWSERS.lock().unwrap();
            let Some(browser) = browsers.get(self.op.index) else { return };
            let Some(host) = browser.0.host() else { return };
            match self.op.kind {
                0 => {
                    with_inproc(|s| s.sent.insert(self.op.id, (ms(), self.op.method.clone())));
                    if host.send_dev_tools_message(Some(self.op.message.as_bytes())) != 1 {
                        with_inproc(|s| {
                            s.sent.remove(&self.op.id);
                            s.results.push((self.op.method.clone(), f64::NAN, false, 0, ms()));
                        });
                    }
                }
                1 => host.close_browser(1),
                3 => {
                    drop(browsers);
                    REGISTRATIONS.lock().unwrap().clear();
                    return;
                }
                _ => {
                    let mut observer = Observer::new(Handler);
                    if let Some(registration) = host.add_dev_tools_message_observer(Some(&mut observer)) {
                        REGISTRATIONS.lock().unwrap().push(SendRegistration(registration));
                    }
                }
            }
        }
    }
}

fn post(op: Op) {
    let mut task = OpTask::new(op);
    post_task(ThreadId::UI, Some(&mut task));
}

/// Sends one CDP command to pane `index` through the in-process session.
fn cdp(index: usize, method: &str, params: Value) -> i64 {
    let id = NEXT_ID.fetch_add(1, Ordering::SeqCst) as i64;
    let message = json!({"id": id, "method": method, "params": params}).to_string();
    post(Op { kind: 0, index, id, method: method.to_string(), message });
    id
}

fn wait_until(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let until = Instant::now() + limit;
    while Instant::now() < until {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    done()
}

fn response(id: i64, limit: Duration) -> Option<Value> {
    let mut v = None;
    wait_until(limit, || {
        v = with_inproc(|s| s.kept.get(&id).cloned());
        v.is_some()
    });
    v
}

fn pct(mut v: Vec<f64>) -> Value {
    v.retain(|x| x.is_finite());
    if v.is_empty() {
        return json!({"n": 0});
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let q = |q: f64| (v[((v.len() as f64 - 1.0) * q).round() as usize] * 100.0).round() / 100.0;
    json!({"n": v.len(), "p50": q(0.5), "p95": q(0.95), "p99": q(0.99), "max": q(1.0)})
}

/// Paint intervals of pane 0 between two times.
fn paint_stats(id: i32, from: f64, to: f64) -> Value {
    let paints = PAINTS.lock().unwrap();
    let t: Vec<f64> = paints.get(&id).map(|v| v.iter().copied().filter(|t| *t >= from && *t <= to).collect()).unwrap_or_default();
    let intervals: Vec<f64> = t.windows(2).map(|w| w[1] - w[0]).collect();
    let fps = if to > from { t.len() as f64 / ((to - from) / 1e3) } else { 0.0 };
    json!({"fps": (fps * 10.0).round() / 10.0, "late_over_25ms": intervals.iter().filter(|i| **i > 25.0).count(), "interval_ms": pct(intervals)})
}

fn main() -> std::process::ExitCode {
    let _ = START.set(Instant::now());
    let _ = api_hash(sys::CEF_API_VERSION_LAST, 0);
    let args = Args::new();
    let flags: Vec<String> = env("SPIKE_CEF_FLAGS", "").split('|').filter(|s| !s.is_empty()).map(String::from).collect();
    let mut app = AppBuilder::new(PmApp { flags });
    let is_browser = args.as_cmd_line().unwrap().has_switch(Some(&CefString::from("type"))) != 1;
    let ret = execute_process(Some(args.as_main_args()), Some(&mut app), std::ptr::null_mut());
    if !is_browser {
        return (ret.max(0) as u8).into();
    }

    let out = env("SPIKE_OUT", "/tmp/cdp");
    let label = env("SPIKE_LABEL", "cdp");
    let mode = env("CDP_MODE", "drive");
    let port = env_u("CDP_PORT", 0) as i32;
    let panes = env_u("CDP_PANES", 2) as usize;
    VIEW.set((env_u("CDP_W", 1280) as i32, env_u("CDP_H", 800) as i32, 1.0)).unwrap();
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap().to_str().unwrap().to_string();
    let page = env("CDP_PAGE", &format!("file://{dir}/../../pages/cdp.html"));
    let helper = env("PM_HELPER", exe.to_str().unwrap());
    let cache = format!("{out}/{}-profile", env("CDP_PROFILE", &label));
    let settings = Settings {
        no_sandbox: 1,
        windowless_rendering_enabled: 1,
        multi_threaded_message_loop: 1,
        remote_debugging_port: port,
        browser_subprocess_path: helper.as_str().into(),
        resources_dir_path: dir.as_str().into(),
        locales_dir_path: format!("{dir}/locales").as_str().into(),
        root_cache_path: cache.as_str().into(),
        cache_path: cache.as_str().into(),
        log_file: format!("{out}/{label}-cef.log").as_str().into(),
        log_severity: LogSeverity::WARNING,
        ..Default::default()
    };
    let t0 = ms();
    if initialize(Some(args.as_main_args()), Some(&settings), Some(&mut app), std::ptr::null_mut()) != 1 {
        eprintln!("[cdp] cef initialize failed");
        return 4.into();
    }
    let init_ms = ms() - t0;

    for i in 0..panes {
        let pane = (b'a' + i as u8) as char;
        let window_info = WindowInfo { windowless_rendering_enabled: 1, shared_texture_enabled: 1, ..Default::default() };
        let browser_settings = BrowserSettings { windowless_frame_rate: 60, ..Default::default() };
        let mut client = ClientBuilder::new(RenderHandlerBuilder::new(Handler), LifeSpanBuilder::new(Handler), LoadBuilder::new(Handler));
        let url = format!("{page}#{pane}");
        browser_host_create_browser(Some(&window_info), Some(&mut client), Some(&url.as_str().into()), Some(&browser_settings), None, None);
    }
    let loaded = wait_until(Duration::from_secs(30), || LOADED.lock().unwrap().len() >= panes && BROWSERS.lock().unwrap().len() >= panes);
    let load_ms = ms() - t0;
    eprintln!("[cdp] {panes} panes loaded={loaded} after {load_ms:.0} ms");
    let pane0 = BROWSERS.lock().unwrap()[0].0.identifier();

    // The in-process session.
    let t_attach = ms();
    // One observer per pane: each pane's session answers only its own.
    for index in 0..panes {
        post(Op { kind: 2, index, id: 0, method: String::new(), message: String::new() });
    }
    wait_until(Duration::from_secs(5), || REGISTRATIONS.lock().unwrap().len() >= panes);
    let mut result = json!({"label": label, "mode": mode, "port": port, "panes": panes, "initialize_ms": init_ms.round(), "load_ms": load_ms.round(), "loaded": loaded});

    match mode.as_str() {
        "cookie-set" | "cookie-get" => {
            let url = "https://cdp-spike.test/";
            let t = ms();
            let id = if mode == "cookie-set" {
                let expires = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() + 86400;
                cdp(0, "Network.setCookie", json!({"name": "spike", "value": "persisted-value", "url": url, "expires": expires, "secure": true}))
            } else {
                cdp(0, "Network.getCookies", json!({"urls": [url]}))
            };
            let r = response(id, Duration::from_secs(30));
            result["cookie_ms"] = json!((ms() - t).round());
            if mode == "cookie-set" {
                // Write it to disk now rather than relying on shutdown.
                let flushed = cookie_manager_get_global_manager(None).map(|m| m.flush_store(None)).unwrap_or(0);
                std::thread::sleep(Duration::from_secs(2));
                result["cookie_flush"] = json!(flushed);
            }
            result["cookie_response"] = r.clone().unwrap_or(Value::Null);
            if mode == "cookie-get" {
                let found = r
                    .as_ref()
                    .and_then(|v| v.pointer("/result/cookies"))
                    .and_then(Value::as_array)
                    .map(|c| c.iter().any(|c| c["name"] == "spike" && c["value"] == "persisted-value"))
                    .unwrap_or(false);
                result["cookie_found"] = json!(found);
            }
        }
        _ => {
            let setup: Vec<i64> = ["Runtime.enable", "Page.enable"].iter().map(|m| cdp(0, m, json!({}))).collect();
            for id in setup {
                response(id, Duration::from_secs(10));
            }
            result["attach_ms"] = json!((ms() - t_attach).round());
            // What the in-process session can reach beyond its own page.
            let probes = [
                ("Target.getTargets", json!({})),
                ("Browser.getVersion", json!({})),
            ];
            let mut probe_results = serde_json::Map::new();
            for (method, params) in probes {
                let id = cdp(0, method, params);
                let r = response(id, Duration::from_secs(10)).unwrap_or(Value::Null);
                let summary = match method {
                    "Target.getTargets" => json!({
                        "ok": r.get("result").is_some(),
                        "targets": r.pointer("/result/targetInfos").and_then(Value::as_array).map(|t| t.iter().map(|t| json!({"type": t["type"], "url": t["url"]})).collect::<Vec<_>>()),
                        "error": r.get("error"),
                    }),
                    _ => json!({"ok": r.get("result").is_some(), "result": r.get("result"), "error": r.get("error")}),
                };
                probe_results.insert(method.to_string(), summary);
            }
            result["inproc_probes"] = Value::Object(probe_results);
            eprintln!("[cdp] attached and probed");

            // Baseline: frames with the observer attached and nothing driving.
            let baseline_s = env_u("CDP_BASELINE", 4) as f64;
            std::thread::sleep(Duration::from_secs(2));
            let t_base = ms();
            std::thread::sleep(Duration::from_secs_f64(baseline_s));
            result["paint_baseline"] = paint_stats(pane0, t_base, ms());

            // Tell the wrapper to start the external client, then drive the
            // pane in-process at CDP_RATE Hz with a screenshot every
            // CDP_SHOT_MS, until the client is done or CDP_SECONDS pass.
            let ready = format!("{out}/{label}.ready");
            let done = format!("{out}/{label}.pw-done");
            std::fs::write(&ready, port.to_string()).ok();
            // CDP_RATE=0: no in-process driving, only the external client.
            let rate = env_u("CDP_RATE", 20);
            let shot_ms = env_u("CDP_SHOT_MS", 2000) as f64;
            let seconds = env_u("CDP_SECONDS", 30) as f64;
            let t_drive = ms();
            let mut next_shot = t_drive;
            let mut last_eval: Option<i64> = None;
            let mut done_at: Option<f64> = None;
            while ms() - t_drive < seconds * 1e3 {
                let now = ms();
                if done_at.is_none() && std::path::Path::new(&done).exists() {
                    done_at = Some(now);
                }
                if done_at.is_some_and(|d| now - d > 1000.0) {
                    break;
                }
                if rate == 0 {
                    std::thread::sleep(Duration::from_millis(20));
                    continue;
                }
                last_eval = Some(cdp(
                    0,
                    "Runtime.evaluate",
                    json!({"expression": "JSON.stringify({c: window.__clicks, v: document.getElementById('inp').value})", "returnByValue": true}),
                ));
                if shot_ms > 0.0 && now >= next_shot {
                    cdp(0, "Page.captureScreenshot", json!({"format": "png"}));
                    next_shot = now + shot_ms;
                }
                std::thread::sleep(Duration::from_secs_f64(1.0 / rate as f64));
            }
            let t_end = ms();
            eprintln!("[cdp] drive phase ended after {:.1} s", (t_end - t_drive) / 1e3);
            result["drive_s"] = json!(((t_end - t_drive) / 1e3 * 10.0).round() / 10.0);
            result["external_done"] = json!(done_at.is_some());
            result["paint_driven"] = paint_stats(pane0, t_drive, t_end);
            if let Some(id) = last_eval {
                result["last_inproc_eval"] = response(id, Duration::from_secs(5)).and_then(|v| v.pointer("/result/result/value").cloned()).unwrap_or(Value::Null);
            }
            std::thread::sleep(Duration::from_millis(500));
            // The other pane must not have been touched.
            let id = cdp(1.min(panes - 1), "Runtime.evaluate", json!({"expression": "window.__clicks", "returnByValue": true}));
            result["other_pane_clicks"] = response(id, Duration::from_secs(5)).and_then(|v| v.pointer("/result/result/value").cloned()).unwrap_or(Value::Null);
            // Can a web page in the other pane reach the debugging port? It
            // runs from the page's own origin, as hostile page script would.
            if port > 0 {
                let target = with_inproc(|s| {
                    s.kept.values().find_map(|v| v.pointer("/result/targetInfos").and_then(Value::as_array).and_then(|t| t.first()).and_then(|t| t["targetId"].as_str().map(String::from)))
                });
                let ws = format!("ws://127.0.0.1:{port}/devtools/page/{}", target.unwrap_or_default());
                let expression = format!(
                    "(async () => {{ const r = {{origin: location.origin}};\
                      try {{ const t = await (await fetch('http://127.0.0.1:{port}/json/version')).text(); r.fetch = 'read ' + t.length + ' bytes'; }} catch (e) {{ r.fetch = 'blocked: ' + e; }}\
                      try {{ await fetch('http://127.0.0.1:{port}/json/version', {{mode: 'no-cors'}}); r.no_cors = 'sent'; }} catch (e) {{ r.no_cors = 'blocked: ' + e; }}\
                      r.ws = await new Promise(res => {{ try {{ const w = new WebSocket('{ws}'); w.onopen = () => {{ res('open'); w.close(); }}; w.onerror = () => res('error'); w.onclose = (e) => res('closed ' + e.code); setTimeout(() => res('timeout'), 3000); }} catch (e) {{ res('throw ' + e); }} }});\
                      return JSON.stringify(r); }})()"
                );
                let id = cdp(panes - 1, "Runtime.evaluate", json!({"expression": expression, "awaitPromise": true, "returnByValue": true}));
                result["page_to_port"] = response(id, Duration::from_secs(10))
                    .and_then(|v| v.pointer("/result/result/value").and_then(Value::as_str).and_then(|s| serde_json::from_str(s).ok()))
                    .unwrap_or(Value::Null);
            }
            // Last, since it may add a browser: can the pane's session open
            // a new target?
            if env("CDP_CREATE_TARGET", "1") == "1" {
            let before = BROWSERS.lock().unwrap().len();
            let id = cdp(0, "Target.createTarget", json!({"url": "about:blank"}));
            let r = response(id, Duration::from_secs(10)).unwrap_or(Value::Null);
            std::thread::sleep(Duration::from_secs(1));
            result["inproc_create_target"] = json!({"result": r.get("result"), "error": r.get("error"), "new_browsers": BROWSERS.lock().unwrap().len() - before});
            }
        }
    }

    with_inproc(|s| {
        let mut by_method: BTreeMap<String, Vec<f64>> = BTreeMap::new();
        let mut failures: BTreeMap<String, u64> = BTreeMap::new();
        let mut bytes: BTreeMap<String, usize> = BTreeMap::new();
        for (method, rtt, ok, len, _) in &s.results {
            by_method.entry(method.clone()).or_default().push(*rtt);
            if !ok {
                *failures.entry(method.clone()).or_default() += 1;
            }
            let b = bytes.entry(method.clone()).or_default();
            *b = (*b).max(*len);
        }
        result["inproc"] = json!({
            "rtt_ms": by_method.into_iter().map(|(m, v)| (m, pct(v))).collect::<serde_json::Map<_, _>>(),
            "failures": failures,
            "max_response_bytes": bytes,
            "unanswered": s.sent.len(),
            "foreign_responses": s.foreign_responses,
            "events": s.events,
            "console_seen": s.console.len(),
            "console_sample": s.console.iter().take(5).collect::<Vec<_>>(),
            "agent_attached": s.attached,
            "agent_detached": s.detached,
            "unparsed": s.unparsed,
        });
    });
    // Anything the external client closed (Browser.close, Target.closeTarget).
    result["closed_before_shutdown"] = json!(CLOSED.load(Ordering::SeqCst));
    let created = BROWSERS.lock().unwrap().len() as u32;
    result["browsers_created"] = json!(created);
    eprintln!("[cdp] measurement done; closing {created} browsers");

    println!("SPIKE_RESULT {result}");
    // Release the observer on the UI thread (CDP_RELEASE=main drops it here).
    if env("CDP_RELEASE", "ui") == "ui" {
        post(Op { kind: 3, index: 0, id: 0, method: String::new(), message: String::new() });
        wait_until(Duration::from_secs(5), || REGISTRATIONS.lock().unwrap().is_empty());
    } else {
        REGISTRATIONS.lock().unwrap().clear();
    }
    let n = BROWSERS.lock().unwrap().len();
    for i in 0..n {
        post(Op { kind: 1, index: i, id: 0, method: String::new(), message: String::new() });
    }
    wait_until(Duration::from_secs(20), || CLOSED.load(Ordering::SeqCst) as usize >= n);
    BROWSERS.lock().unwrap().clear();
    eprintln!("[cdp] closed {}; shutting down", CLOSED.load(Ordering::SeqCst));
    let t = ms();
    shutdown();
    println!("SPIKE_SHUTDOWN {{\"label\":\"{label}\",\"shutdown_ms\":{:.0}}}", ms() - t);
    std::process::ExitCode::SUCCESS
}
