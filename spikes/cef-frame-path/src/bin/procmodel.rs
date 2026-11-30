//! Spike for #5557 item 3: CEF process model.
//!
//! Opens `PM_N` off-screen browsers (cards) from `PM_URLS`, measures startup
//! and memory per process role, hides `PM_HIDE` of them, closes `PM_CLOSE`
//! (hibernation as the product would do it: drop the browser, keep the
//! descriptor), then shuts CEF down. Frames are counted and dropped; the frame
//! path is measured by the main prototype. Prints one `SPIKE_RESULT {json}`.
//!
//! The same executable serves as CEF's subprocess unless `PM_HELPER` names a
//! separate helper (`cef-helper`), which is the comparison item 3 asks for.

use cef::{args::Args, rc::Rc as _, *};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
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
static CREATED: Mutex<BTreeMap<i32, f64>> = Mutex::new(BTreeMap::new());
static FIRST_PAINT: Mutex<BTreeMap<i32, f64>> = Mutex::new(BTreeMap::new());
static LOAD_END: Mutex<BTreeMap<i32, f64>> = Mutex::new(BTreeMap::new());
static PAINTS: Mutex<BTreeMap<i32, u64>> = Mutex::new(BTreeMap::new());
static SOFTWARE_PAINTS: AtomicU64 = AtomicU64::new(0);
static CLOSED: AtomicU32 = AtomicU32::new(0);
static VIEW: OnceLock<(i32, i32, f32)> = OnceLock::new();

fn paint(browser: Option<&mut Browser>) {
    let Some(browser) = browser else { return };
    let id = browser.identifier();
    let now = ms();
    FIRST_PAINT.lock().unwrap().entry(id).or_insert(now);
    *PAINTS.lock().unwrap().entry(id).or_insert(0) += 1;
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
            _type_: PaintElementType,
            _dirty_rects: Option<&[Rect]>,
            _buffer: *const u8,
            _width: ::std::os::raw::c_int,
            _height: ::std::os::raw::c_int,
        ) {
            SOFTWARE_PAINTS.fetch_add(1, Ordering::Relaxed);
            paint(browser);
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

wrap_life_span_handler! {
    struct LifeSpanBuilder {
        handler: Handler,
    }

    impl LifeSpanHandler {
        fn on_after_created(&self, browser: Option<&mut Browser>) {
            if let Some(browser) = browser {
                CREATED.lock().unwrap().insert(browser.identifier(), ms());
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
                    LOAD_END.lock().unwrap().entry(browser.identifier()).or_insert(ms());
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

/// 0 = hide, 1 = close, applied to browsers[index].
#[derive(Clone)]
struct Op {
    kind: u8,
    index: usize,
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
                0 => host.was_hidden(1),
                _ => host.close_browser(1),
            }
        }
    }
}

fn post(kind: u8, index: usize) {
    let mut task = OpTask::new(Op { kind, index });
    post_task(ThreadId::UI, Some(&mut task));
}

/// Our process tree: (pid, role).
fn tree(root: i32) -> Vec<(i32, String)> {
    let mut parent = HashMap::new();
    for entry in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else { continue };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else { continue };
        let Some(ppid) = stat.rsplit_once(')').and_then(|(_, r)| r.split_whitespace().nth(1)).and_then(|p| p.parse::<i32>().ok()) else { continue };
        parent.insert(pid, ppid);
    }
    let mut out = Vec::new();
    for &pid in parent.keys() {
        let mut cur = pid;
        let mut ours = pid == root;
        for _ in 0..16 {
            if ours {
                break;
            }
            match parent.get(&cur) {
                Some(&p) if p == root => ours = true,
                Some(&p) if p > 1 => cur = p,
                _ => break,
            }
        }
        if !ours {
            continue;
        }
        let cmd = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        let cmd = String::from_utf8_lossy(&cmd).replace('\0', " ");
        let ty = cmd.split_whitespace().find_map(|a| a.strip_prefix("--type=")).unwrap_or("browser");
        // Zygote children keep the zygote's command line; their threads say
        // what they became.
        let threads: Vec<String> = std::fs::read_dir(format!("/proc/{pid}/task"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|t| std::fs::read_to_string(t.path().join("comm")).ok())
            .map(|c| c.trim().to_string())
            .collect();
        let has = |name: &str| threads.iter().any(|t| t == name);
        let ty = if ty == "zygote" && (has("VizCompositorTh") || has("CrGpuMain")) {
            "gpu-process"
        } else if ty == "zygote" && (has("Compositor") || has("CrRendererMain") || has("Chrome_ChildIOT")) && threads.len() > 2 {
            "renderer"
        } else {
            ty
        };
        let role = match ty {
            "utility" => {
                let sub = cmd.split_whitespace().find_map(|a| a.strip_prefix("--utility-sub-type=")).unwrap_or("?");
                format!("utility:{}", sub.rsplit('.').next().unwrap_or(sub))
            }
            "zygote" if cmd.contains("--no-zygote-sandbox") => "zygote(unsandboxed)".to_string(),
            t => t.to_string(),
        };
        out.push((pid, role));
    }
    out.sort();
    out
}

fn kv(path: &str) -> HashMap<String, u64> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let (k, v) = l.split_once(':')?;
            Some((k.trim().to_string(), v.split_whitespace().next()?.parse().ok()?))
        })
        .collect()
}

/// Memory per role in MiB (PSS, USS, RSS), process counts, sandbox state and
/// the GPU memory the GPU process holds through DRM.
fn snapshot(root: i32, label: &str) -> String {
    let procs = tree(root);
    let root_userns = std::fs::read_link(format!("/proc/{root}/ns/user")).ok();
    let root_pidns = std::fs::read_link(format!("/proc/{root}/ns/pid")).ok();
    #[derive(Default)]
    struct Agg {
        n: u32,
        pss: u64,
        uss: u64,
        rss: u64,
        swap: u64,
        seccomp: u32,
        own_userns: u32,
        own_pidns: u32,
    }
    let mut roles: BTreeMap<String, Agg> = BTreeMap::new();
    let mut drm_clients: HashSet<String> = HashSet::new();
    let (mut vram, mut gtt) = (0u64, 0u64);
    for (pid, role) in &procs {
        let m = kv(&format!("/proc/{pid}/smaps_rollup"));
        let s = kv(&format!("/proc/{pid}/status"));
        let a = roles.entry(role.clone()).or_default();
        a.n += 1;
        a.pss += m.get("Pss").copied().unwrap_or(0);
        a.uss += m.get("Private_Clean").copied().unwrap_or(0) + m.get("Private_Dirty").copied().unwrap_or(0);
        a.rss += m.get("Rss").copied().unwrap_or(0);
        a.swap += m.get("Swap").copied().unwrap_or(0);
        a.seccomp += (s.get("Seccomp").copied().unwrap_or(0) == 2) as u32;
        a.own_userns += (std::fs::read_link(format!("/proc/{pid}/ns/user")).ok() != root_userns) as u32;
        a.own_pidns += (std::fs::read_link(format!("/proc/{pid}/ns/pid")).ok() != root_pidns) as u32;
        for fd in std::fs::read_dir(format!("/proc/{pid}/fdinfo")).into_iter().flatten().flatten() {
            let text = std::fs::read_to_string(fd.path()).unwrap_or_default();
            let Some(client) = text.lines().find_map(|l| l.strip_prefix("drm-client-id:")) else { continue };
            let pdev = text.lines().find_map(|l| l.strip_prefix("drm-pdev:")).unwrap_or("").trim().to_string();
            if !drm_clients.insert(format!("{pdev}/{}", client.trim())) {
                continue;
            }
            for l in text.lines() {
                let kib = |rest: &str| rest.split_whitespace().next().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
                if let Some(r) = l.strip_prefix("drm-memory-vram:") {
                    vram += kib(r);
                } else if let Some(r) = l.strip_prefix("drm-memory-gtt:") {
                    gtt += kib(r);
                }
            }
        }
    }
    let mib = |k: u64| k as f64 / 1024.0;
    let total = |f: fn(&Agg) -> u64| mib(roles.values().map(f).sum());
    let per_role: Vec<String> = roles
        .iter()
        .map(|(r, a)| {
            format!(
                "\"{r}\":{{\"n\":{},\"pss\":{:.1},\"uss\":{:.1},\"rss\":{:.1},\"swap\":{:.1},\"seccomp\":{},\"own_userns\":{},\"own_pidns\":{}}}",
                a.n,
                mib(a.pss),
                mib(a.uss),
                mib(a.rss),
                mib(a.swap),
                a.seccomp,
                a.own_userns,
                a.own_pidns
            )
        })
        .collect();
    eprintln!(
        "[pm] {label}: {} processes, PSS {:.0} MiB, USS {:.0} MiB, GPU vram {:.0} MiB gtt {:.0} MiB",
        procs.len(),
        total(|a| a.pss),
        total(|a| a.uss),
        mib(vram),
        mib(gtt)
    );
    format!(
        "\"{label}\":{{\"processes\":{},\"pss_mib\":{:.1},\"uss_mib\":{:.1},\"rss_mib\":{:.1},\"gpu_vram_mib\":{:.1},\"gpu_gtt_mib\":{:.1},\"roles\":{{{}}}}}",
        procs.len(),
        total(|a| a.pss),
        total(|a| a.uss),
        total(|a| a.rss),
        mib(vram),
        mib(gtt),
        per_role.join(",")
    )
}

/// Milliseconds from exec to `main`, from the kernel's process start time
/// (clock ticks since boot) against CLOCK_BOOTTIME; 10 ms resolution.
fn exec_to_main_ms() -> f64 {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    let start_ticks: f64 = stat.rsplit_once(')').and_then(|(_, r)| r.split_whitespace().nth(19)).and_then(|v| v.parse().ok()).unwrap_or(0.0);
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut ts) };
    let now = ts.tv_sec as f64 + ts.tv_nsec as f64 / 1e9;
    (now - start_ticks / hz) * 1e3
}

fn wait_until(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let until = Instant::now() + limit;
    while Instant::now() < until {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    done()
}

fn paint_counts() -> BTreeMap<i32, u64> {
    PAINTS.lock().unwrap().clone()
}

fn main() -> std::process::ExitCode {
    let _ = START.set(Instant::now());
    let exec_ms = exec_to_main_ms();
    let _ = api_hash(sys::CEF_API_VERSION_LAST, 0);
    let args = Args::new();
    let flags: Vec<String> = env("SPIKE_CEF_FLAGS", "").split('|').filter(|s| !s.is_empty()).map(String::from).collect();
    let mut app = AppBuilder::new(PmApp { flags });
    let is_browser = args.as_cmd_line().unwrap().has_switch(Some(&CefString::from("type"))) != 1;
    let ret = execute_process(Some(args.as_main_args()), Some(&mut app), std::ptr::null_mut());
    if !is_browser {
        return (ret.max(0) as u8).into();
    }
    let t_main = ms();
    let root = std::process::id() as i32;

    let n = env_u("PM_N", 5) as usize;
    let hide = env_u("PM_HIDE", 0) as usize;
    let close = env_u("PM_CLOSE", 0) as usize;
    let settle = env_u("PM_SETTLE", 10);
    let out = env("SPIKE_OUT", "/tmp/pm");
    let label = env("SPIKE_LABEL", "pm");
    let sandbox = env("PM_SANDBOX", "0") == "1";
    VIEW.set((env_u("PM_W", 1280) as i32, env_u("PM_H", 800) as i32, env("PM_DSF", "1").parse().unwrap_or(1.0)))
        .unwrap();
    let urls: Vec<String> = std::fs::read_to_string(env("PM_URLS", "pages/procmodel-urls.txt"))
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(String::from)
        .collect();
    assert!(!urls.is_empty(), "PM_URLS is empty");

    let exe = std::env::current_exe().unwrap();
    let helper = match env("PM_HELPER", "self").as_str() {
        "self" => exe.clone(),
        path => std::path::PathBuf::from(path),
    };
    let cef_dir = env("SPIKE_CEF_DIR", exe.parent().unwrap().to_str().unwrap());
    let cache = format!("{out}/{}-profile", env("PM_PROFILE", &label));
    let settings = Settings {
        no_sandbox: (!sandbox) as _,
        windowless_rendering_enabled: 1,
        multi_threaded_message_loop: 1,
        browser_subprocess_path: helper.to_str().unwrap().into(),
        resources_dir_path: cef_dir.as_str().into(),
        locales_dir_path: format!("{cef_dir}/locales").as_str().into(),
        root_cache_path: cache.as_str().into(),
        cache_path: cache.as_str().into(),
        log_file: format!("{out}/{label}-cef.log").as_str().into(),
        log_severity: LogSeverity::WARNING,
        ..Default::default()
    };
    if initialize(Some(args.as_main_args()), Some(&settings), Some(&mut app), std::ptr::null_mut()) != 1 {
        eprintln!("[pm] cef initialize failed");
        return 4.into();
    }
    let t_init = ms();

    let create = |url: &str| {
        let window_info = WindowInfo { windowless_rendering_enabled: 1, shared_texture_enabled: 1, ..Default::default() };
        let browser_settings = BrowserSettings { windowless_frame_rate: 60, ..Default::default() };
        let mut client = ClientBuilder::new(RenderHandlerBuilder::new(Handler), LifeSpanBuilder::new(Handler), LoadBuilder::new(Handler));
        browser_host_create_browser(Some(&window_info), Some(&mut client), Some(&url.into()), Some(&browser_settings), None, None);
    };

    // First card alone: what opening the first browser pane costs.
    let t_create0 = ms();
    create(&urls[0]);
    wait_until(Duration::from_secs(30), || !FIRST_PAINT.lock().unwrap().is_empty() && !LOAD_END.lock().unwrap().is_empty());
    let first_paint0 = FIRST_PAINT.lock().unwrap().values().next().copied().unwrap_or(f64::NAN);
    let first_load0 = LOAD_END.lock().unwrap().values().next().copied().unwrap_or(f64::NAN);
    std::thread::sleep(Duration::from_secs(2));
    let one = snapshot(root, "one_card");

    // The rest at once, as a session restore would.
    let t_restore = ms();
    for i in 1..n {
        create(&urls[i % urls.len()]);
    }
    wait_until(Duration::from_secs(60), || LOAD_END.lock().unwrap().len() >= n && FIRST_PAINT.lock().unwrap().len() >= n);
    let restore_paint_ms = FIRST_PAINT.lock().unwrap().values().cloned().fold(f64::NAN, f64::max) - t_restore;
    let restore_load_ms = LOAD_END.lock().unwrap().values().cloned().fold(f64::NAN, f64::max) - t_restore;
    let loaded = LOAD_END.lock().unwrap().len();
    std::thread::sleep(Duration::from_secs(settle));
    let all = snapshot(root, "all_visible");

    // Hide the last `hide` cards; check they stop painting.
    let mut hidden_paints = 0;
    let mut hidden_snap = String::new();
    if hide > 0 {
        for i in n - hide..n {
            post(0, i);
        }
        std::thread::sleep(Duration::from_secs(2));
        let before = paint_counts();
        std::thread::sleep(Duration::from_secs(settle + 10));
        let after = paint_counts();
        let browsers = BROWSERS.lock().unwrap();
        for i in n - hide..n {
            let id = browsers[i].0.identifier();
            hidden_paints += after.get(&id).unwrap_or(&0) - before.get(&id).unwrap_or(&0);
        }
        drop(browsers);
        hidden_snap = format!(",{}", snapshot(root, "hidden"));
    }

    // Hibernate (close) the last `close` cards.
    let mut closed_snap = String::new();
    if close > 0 {
        let before = CLOSED.load(Ordering::SeqCst);
        for i in n - close..n {
            post(1, i);
        }
        wait_until(Duration::from_secs(20), || CLOSED.load(Ordering::SeqCst) >= before + close as u32);
        std::thread::sleep(Duration::from_secs(settle));
        closed_snap = format!(",{}", snapshot(root, "hibernated"));
    }

    // Close everything and shut down.
    let t_close = ms();
    for i in 0..n {
        post(1, i);
    }
    let all_closed = wait_until(Duration::from_secs(20), || CLOSED.load(Ordering::SeqCst) as usize >= n);
    let t_closed = ms();
    BROWSERS.lock().unwrap().clear();
    shutdown();
    let t_shutdown = ms();
    let mut left = Vec::new();
    wait_until(Duration::from_secs(5), || {
        left = tree(root).into_iter().filter(|(pid, _)| *pid != root).collect();
        left.is_empty()
    });
    let leftovers = left.len();
    let leftover_roles: Vec<String> = left
        .iter()
        .map(|(pid, role)| {
            let state = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|s| s.rsplit_once(')').and_then(|(_, r)| r.split_whitespace().next().map(String::from)))
                .unwrap_or_default();
            format!("\"{role}:{state}\"")
        })
        .collect();

    // CEF documents that it can't be initialized twice in one process; check
    // what happens, since it decides whether the app can unload the browser.
    let reinit = if env("PM_REINIT", "0") == "1" {
        eprintln!("[pm] initializing again after shutdown");
        let ok = initialize(Some(args.as_main_args()), Some(&settings), Some(&mut app), std::ptr::null_mut()) == 1;
        eprintln!("[pm] second initialize returned {ok}");
        if ok {
            create(&urls[0]);
            let painted = wait_until(Duration::from_secs(15), || FIRST_PAINT.lock().unwrap().len() > n);
            eprintln!("[pm] browser after reinit painted: {painted}");
            format!("\"{}\"", if painted { "ok" } else { "initialized, no paint" })
        } else {
            "\"initialize failed\"".to_string()
        }
    } else {
        "null".to_string()
    };

    let fp = FIRST_PAINT.lock().unwrap().clone();
    let created = CREATED.lock().unwrap().clone();
    let mut create_to_paint: Vec<f64> = fp.iter().filter_map(|(id, t)| created.get(id).map(|c| t - c)).collect();
    create_to_paint.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let p = |q: f64| create_to_paint.get(((create_to_paint.len() as f64 - 1.0) * q).round() as usize).copied().unwrap_or(f64::NAN);
    println!(
        "SPIKE_RESULT {{\"label\":\"{label}\",\"n\":{n},\"hide\":{hide},\"close\":{close},\"sandbox\":{sandbox},\"helper\":\"{}\",\
\"exec_to_main_ms\":{exec_ms:.0},\"main_ms\":{t_main:.1},\"initialize_ms\":{:.1},\"first_card_paint_ms\":{:.1},\"first_card_load_ms\":{:.1},\
\"restore_paint_ms\":{restore_paint_ms:.0},\"restore_load_ms\":{restore_load_ms:.0},\"loaded\":{loaded},\"create_to_paint_ms\":{{\"p50\":{:.0},\"max\":{:.0}}},\
\"software_paints\":{},\"hidden_paints\":{hidden_paints},\"close_all_ms\":{:.0},\"all_closed\":{all_closed},\"shutdown_ms\":{:.0},\"leftover_processes\":{leftovers},\"leftover_roles\":[{}],\"reinit\":{reinit},\
{one},{all}{hidden_snap}{closed_snap}}}",
        if env("PM_HELPER", "self") == "self" { "self" } else { "separate" },
        t_init - t_main,
        first_paint0 - t_create0,
        first_load0 - t_create0,
        p(0.5),
        p(1.0),
        SOFTWARE_PAINTS.load(Ordering::Relaxed),
        t_closed - t_close,
        t_shutdown - t_closed,
        leftover_roles.join(","),
    );
    std::process::ExitCode::SUCCESS
}
