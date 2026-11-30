//! Spike for #5557 on macOS: CEF OSR `OnAcceleratedPaint` hands over an
//! IOSurface; we make one Metal blit into our own texture, either waiting for
//! it in the callback (sync) or returning at once while holding the source
//! surface's IOSurface use count until the blit completes (async). The async
//! mode tests whether Chromium's buffer pool skips surfaces still in use, which
//! would let the use count play the role the dma-buf fence plays on Linux;
//! SPIKE_HOLD_MS stretches the hold past the frame interval to find out.
//! Prints one `SPIKE_RESULT {json}` and writes a per-paint trace CSV.
//!
//! No window: frames are timed and copied, not presented.

use cef::{args::Args, rc::Rc as _, *};
use cef::application_mac::{CefAppProtocol, CrAppControlProtocol, CrAppProtocol};
use objc2::rc::Retained;
use objc2::runtime::{Bool, NSObject, NSObjectProtocol as _, ProtocolObject};
use objc2::{define_class, msg_send, ClassType, DefinedClass, MainThreadMarker};
use objc2_app_kit::{NSApp, NSApplication};
use objc2_metal::*;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

#[link(name = "IOSurface", kind = "framework")]
extern "C" {
    fn IOSurfaceIncrementUseCount(s: *mut c_void);
    fn IOSurfaceDecrementUseCount(s: *mut c_void);
    fn IOSurfaceIsInUse(s: *mut c_void) -> u8;
    fn IOSurfaceGetID(s: *mut c_void) -> u32;
    fn IOSurfaceGetWidth(s: *mut c_void) -> usize;
    fn IOSurfaceGetHeight(s: *mut c_void) -> usize;
    fn IOSurfaceGetPixelFormat(s: *mut c_void) -> u32;
}
#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRetain(p: *mut c_void) -> *mut c_void;
    fn CFRelease(p: *mut c_void);
}

fn env(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_string())
}
fn env_u(name: &str, default: u64) -> u64 {
    env(name, &default.to_string()).parse().unwrap_or(default)
}

#[derive(Default)]
struct AppIvars {
    handling_send_event: Cell<Bool>,
}

define_class!(
    /// The NSApplication subclass CEF requires on macOS.
    #[unsafe(super(NSApplication))]
    #[ivars = AppIvars]
    struct SpikeApplication;

    impl SpikeApplication {
        #[unsafe(method(isHandlingSendEvent))]
        fn is_handling_send_event(&self) -> Bool {
            self.ivars().handling_send_event.get()
        }

        #[unsafe(method(setHandlingSendEvent:))]
        fn set_handling_send_event(&self, value: Bool) {
            self.ivars().handling_send_event.set(value);
        }
    }

    unsafe impl CrAppControlProtocol for SpikeApplication {}
    unsafe impl CrAppProtocol for SpikeApplication {}
    unsafe impl CefAppProtocol for SpikeApplication {}
);

static START: OnceLock<Instant> = OnceLock::new();
static VIEW: OnceLock<(i32, i32, f32)> = OnceLock::new();
static MEASURING: AtomicBool = AtomicBool::new(false);
static ASYNC: AtomicBool = AtomicBool::new(false);
static CACHE_SOURCES: AtomicBool = AtomicBool::new(true);
static PAINTS: AtomicU64 = AtomicU64::new(0);
static SOFTWARE_PAINTS: AtomicU64 = AtomicU64::new(0);
static FIRST_PAINT_MS: Mutex<Option<f64>> = Mutex::new(None);
static FIRST_INFO: Mutex<String> = Mutex::new(String::new());
// Outstanding async copies per surface id; the same surface can be pending twice.
static PENDING: Mutex<Option<HashMap<u32, u32>>> = Mutex::new(None);
static GPU_DONE: Mutex<Vec<(f64, f64)>> = Mutex::new(Vec::new()); // (gpu us, submit->done us)
static RELEASES: Mutex<Vec<(u32, f64, f64)>> = Mutex::new(Vec::new()); // (surface, submitted ms, released ms)

struct SendBrowser(Browser);
unsafe impl Send for SendBrowser {}
static BROWSER: Mutex<Option<SendBrowser>> = Mutex::new(None);

#[derive(Clone, Copy, Default)]
struct Sample {
    enter_ms: f64,
    callback_us: f64,
    gpu_us: f64,
    surface: u32,
    surface_ptr: usize,
    in_use_at_entry: bool,
    hazard: bool,
}

struct Metal {
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    targets: Vec<Retained<ProtocolObject<dyn MTLTexture>>>,
    // Keyed by IOSurface ID: CEF hands over a new IOSurfaceRef for the same
    // pooled surface on every paint, so the pointer never repeats.
    sources: HashMap<u32, Retained<ProtocolObject<dyn MTLTexture>>>,
    next: usize,
    size: (usize, usize),
}

thread_local! {
    static METAL: RefCell<Option<Metal>> = const { RefCell::new(None) };
    static SAMPLES: RefCell<Vec<Sample>> = const { RefCell::new(Vec::new()) };
}

struct SendCb(Retained<ProtocolObject<dyn MTLCommandBuffer>>, *mut c_void, u32, Instant);
unsafe impl Send for SendCb {}
static DONE_TX: OnceLock<Mutex<std::sync::mpsc::Sender<SendCb>>> = OnceLock::new();

fn texture_desc(w: usize, h: usize, usage: MTLTextureUsage) -> Retained<MTLTextureDescriptor> {
    let desc = unsafe {
        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
            MTLPixelFormat::BGRA8Unorm,
            w,
            h,
            false,
        )
    };
    desc.setUsage(usage);
    desc
}

fn on_accelerated_paint(info: &AcceleratedPaintInfo) {
    let enter = Instant::now();
    let surf = info.shared_texture_io_surface;
    if surf.is_null() {
        return;
    }
    let (id, w, h, fmt, in_use) = unsafe {
        (IOSurfaceGetID(surf), IOSurfaceGetWidth(surf), IOSurfaceGetHeight(surf), IOSurfaceGetPixelFormat(surf), IOSurfaceIsInUse(surf) != 0)
    };
    PAINTS.fetch_add(1, Ordering::Relaxed);
    {
        let mut first = FIRST_PAINT_MS.lock().unwrap();
        if first.is_none() {
            *first = Some(START.get().unwrap().elapsed().as_secs_f64() * 1e3);
            let fourcc = String::from_utf8_lossy(&fmt.to_be_bytes()).to_string();
            *FIRST_INFO.lock().unwrap() = format!(
                "\"iosurface\":{{\"w\":{w},\"h\":{h},\"pixel_format\":\"{fourcc}\"}},\"coded\":[{},{}],\"cef_format\":\"{:?}\"",
                info.extra.coded_size.width, info.extra.coded_size.height, info.format
            );
            eprintln!("[mac] first accelerated paint: IOSurface {w}x{h} {fourcc}, coded {:?}", (info.extra.coded_size.width, info.extra.coded_size.height));
        }
    }
    let hazard = PENDING.lock().unwrap().as_ref().is_some_and(|p| p.get(&id).is_some_and(|n| *n > 0));
    let async_copy = ASYNC.load(Ordering::Relaxed);
    let gpu_us = METAL.with(|m| {
        let mut m = m.borrow_mut();
        let m = m.as_mut().unwrap();
        if m.size != (w, h) {
            m.targets = (0..3)
                .map(|_| {
                    let desc = texture_desc(w, h, MTLTextureUsage::ShaderRead | MTLTextureUsage::ShaderWrite);
                    desc.setStorageMode(MTLStorageMode::Private);
                    m.device.newTextureWithDescriptor(&desc).unwrap()
                })
                .collect();
            m.sources.clear();
            m.size = (w, h);
        }
        if !CACHE_SOURCES.load(Ordering::Relaxed) {
            m.sources.clear();
        }
        let src = m.sources.entry(id).or_insert_with(|| {
            let desc = texture_desc(w, h, MTLTextureUsage::ShaderRead);
            let surface = unsafe { &*(surf as *const objc2_io_surface::IOSurfaceRef) };
            m.device.newTextureWithDescriptor_iosurface_plane(&desc, surface, 0).unwrap()
        });
        let dst = &m.targets[m.next % m.targets.len()];
        m.next += 1;
        let cb = m.queue.commandBuffer().unwrap();
        let enc = cb.blitCommandEncoder().unwrap();
        unsafe { enc.copyFromTexture_toTexture(src, dst) };
        enc.endEncoding();
        if async_copy {
            unsafe {
                CFRetain(surf);
                IOSurfaceIncrementUseCount(surf);
            }
            *PENDING.lock().unwrap().get_or_insert_with(HashMap::new).entry(id).or_insert(0) += 1;
            cb.commit();
            let _ = DONE_TX.get().unwrap().lock().unwrap().send(SendCb(cb, surf, id, Instant::now()));
            f64::NAN
        } else {
            cb.commit();
            cb.waitUntilCompleted();
            (cb.GPUEndTime() - cb.GPUStartTime()) * 1e6
        }
    });
    if MEASURING.load(Ordering::Relaxed) {
        let start = START.get().unwrap();
        SAMPLES.with(|s| {
            s.borrow_mut().push(Sample {
                enter_ms: enter.duration_since(*start).as_secs_f64() * 1e3,
                callback_us: enter.elapsed().as_secs_f64() * 1e6,
                gpu_us,
                surface: id,
                surface_ptr: surf as usize,
                in_use_at_entry: in_use,
                hazard,
            })
        });
    }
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
            _browser: Option<&mut Browser>,
            _type_: PaintElementType,
            _dirty_rects: Option<&[Rect]>,
            _buffer: *const u8,
            _width: ::std::os::raw::c_int,
            _height: ::std::os::raw::c_int,
        ) {
            SOFTWARE_PAINTS.fetch_add(1, Ordering::Relaxed);
        }

        fn on_accelerated_paint(
            &self,
            _browser: Option<&mut Browser>,
            type_: PaintElementType,
            _dirty_rects: Option<&[Rect]>,
            info: Option<&AcceleratedPaintInfo>,
        ) {
            if type_ == PaintElementType::VIEW {
                if let Some(info) = info {
                    on_accelerated_paint(info);
                }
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
                *BROWSER.lock().unwrap() = Some(SendBrowser(browser.clone()));
            }
        }
    }
}

wrap_client! {
    struct ClientBuilder {
        render: RenderHandler,
        life: LifeSpanHandler,
    }

    impl Client {
        fn render_handler(&self) -> Option<RenderHandler> { Some(self.render.clone()) }
        fn life_span_handler(&self) -> Option<LifeSpanHandler> { Some(self.life.clone()) }
    }
}

/// 0 = wheel, 1 = quit.
#[derive(Clone)]
struct Op {
    kind: u8,
    delta: i32,
}

wrap_task! {
    struct OpTask {
        op: Op,
    }

    impl Task {
        fn execute(&self) {
            match self.op.kind {
                0 => {
                    let guard = BROWSER.lock().unwrap();
                    let Some(browser) = guard.as_ref() else { return };
                    let Some(host) = browser.0.host() else { return };
                    let (w, h, _) = *VIEW.get().unwrap();
                    let event = MouseEvent { x: w / 2, y: h / 2, modifiers: 0 };
                    host.send_mouse_wheel_event(Some(&event), 0, self.op.delta);
                }
                _ => quit_message_loop(),
            }
        }
    }
}

fn post(kind: u8, delta: i32) {
    let mut task = OpTask::new(Op { kind, delta });
    post_task(ThreadId::UI, Some(&mut task));
}

fn pct(v: &mut Vec<f64>, q: f64) -> f64 {
    v.retain(|x| x.is_finite());
    if v.is_empty() {
        return f64::NAN;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[((v.len() as f64 - 1.0) * q).round() as usize]
}

fn stats(name: &str, v: Vec<f64>) -> String {
    let mut v: Vec<f64> = v.into_iter().filter(|x| x.is_finite()).collect();
    if v.is_empty() {
        return format!("\"{name}\":{{\"n\":0}}");
    }
    let max = v.iter().cloned().fold(f64::MIN, f64::max);
    format!(
        "\"{name}\":{{\"n\":{},\"p50\":{:.1},\"p95\":{:.1},\"p99\":{:.1},\"max\":{:.1}}}",
        v.len(),
        pct(&mut v, 0.5),
        pct(&mut v, 0.95),
        pct(&mut v, 0.99),
        max
    )
}

fn main() -> std::process::ExitCode {
    let _ = START.set(Instant::now());
    let loader = library_loader::LibraryLoader::new(&std::env::current_exe().unwrap(), false);
    assert!(loader.load());
    let _ = api_hash(sys::CEF_API_VERSION_LAST, 0);
    let args = Args::new();

    let mtm = MainThreadMarker::new().unwrap();
    let _: Retained<SpikeApplication> = unsafe { msg_send![SpikeApplication::class(), sharedApplication] };
    let app: Retained<NSObject> = Retained::into_super(Retained::into_super(NSApp(mtm)));
    assert!(app.isKindOfClass(SpikeApplication::class()));

    let label = env("SPIKE_LABEL", "mac");
    let out = env("SPIKE_OUT", "/tmp/cef-osr-mac");
    let dsf: f32 = env("SPIKE_DSF", "2").parse().unwrap_or(2.0);
    VIEW.set((env_u("SPIKE_W", 1280) as i32, env_u("SPIKE_H", 800) as i32, dsf)).unwrap();
    ASYNC.store(env("SPIKE_ASYNC", "0") == "1", Ordering::Relaxed);
    CACHE_SOURCES.store(env("SPIKE_CACHE", "1") == "1", Ordering::Relaxed);
    let url = env("SPIKE_URL", "about:blank");
    let warmup = env_u("SPIKE_WARMUP", 3);
    let seconds = env_u("SPIKE_SECONDS", 8);
    let scroll = env_u("SPIKE_SCROLL_DELTA", 0) as i32;

    let device = MTLCreateSystemDefaultDevice().expect("no Metal device");
    eprintln!("[mac] Metal device: {}", device.name());
    let queue = device.newCommandQueue().unwrap();
    METAL.with(|m| *m.borrow_mut() = Some(Metal { device: device.clone(), queue, targets: Vec::new(), sources: HashMap::new(), next: 0, size: (0, 0) }));
    // SPIKE_HOLD_MS keeps each source surface in use for at least that long
    // after submission, standing in for a blit that misses the frame: it shows
    // whether Chromium's pool skips in-use surfaces or hands them back.
    let hold = Duration::from_millis(env_u("SPIKE_HOLD_MS", 0));
    let (tx, rx) = std::sync::mpsc::channel::<SendCb>();
    DONE_TX.set(Mutex::new(tx)).ok();
    std::thread::spawn(move || {
        for SendCb(cb, surf, id, submitted) in rx {
            cb.waitUntilCompleted();
            if let Some(rest) = (submitted + hold).checked_duration_since(Instant::now()) {
                std::thread::sleep(rest);
            }
            let done_us = submitted.elapsed().as_secs_f64() * 1e6;
            let gpu = (cb.GPUEndTime() - cb.GPUStartTime()) * 1e6;
            if let Some(n) = PENDING.lock().unwrap().get_or_insert_with(HashMap::new).get_mut(&id) {
                *n -= 1;
            }
            unsafe {
                IOSurfaceDecrementUseCount(surf);
                CFRelease(surf);
            }
            if MEASURING.load(Ordering::Relaxed) {
                GPU_DONE.lock().unwrap().push((gpu, done_us));
                let start = *START.get().unwrap();
                let ms = |t: Instant| t.duration_since(start).as_secs_f64() * 1e3;
                RELEASES.lock().unwrap().push((id, ms(submitted), ms(Instant::now())));
            }
        }
    });

    let settings = Settings {
        no_sandbox: 1,
        windowless_rendering_enabled: 1,
        root_cache_path: format!("{out}/{label}-profile").as_str().into(),
        log_file: format!("{out}/{label}-cef.log").as_str().into(),
        log_severity: LogSeverity::WARNING,
        ..Default::default()
    };
    if initialize(Some(args.as_main_args()), Some(&settings), None, std::ptr::null_mut()) != 1 {
        eprintln!("[mac] cef initialize failed");
        return 4.into();
    }
    let init_ms = START.get().unwrap().elapsed().as_secs_f64() * 1e3;
    let window_info = WindowInfo { windowless_rendering_enabled: 1, shared_texture_enabled: 1, ..Default::default() };
    let browser_settings = BrowserSettings { windowless_frame_rate: env_u("SPIKE_FRAME_RATE", 60) as i32, ..Default::default() };
    let mut client = ClientBuilder::new(RenderHandlerBuilder::new(Handler), LifeSpanBuilder::new(Handler));
    let created_ms = START.get().unwrap().elapsed().as_secs_f64() * 1e3;
    browser_host_create_browser(Some(&window_info), Some(&mut client), Some(&url.as_str().into()), Some(&browser_settings), None, None);

    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(warmup));
        MEASURING.store(true, Ordering::SeqCst);
        let until = Instant::now() + Duration::from_secs(seconds);
        let mut next = Instant::now();
        while Instant::now() < until {
            if scroll != 0 {
                post(0, -scroll);
                next += Duration::from_micros(8333);
                std::thread::sleep(next.saturating_duration_since(Instant::now()));
            } else {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        MEASURING.store(false, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(200));
        post(1, 0);
    });
    run_message_loop();

    let samples = SAMPLES.with(|s| s.borrow().clone());
    let gpu_done = GPU_DONE.lock().unwrap().clone();
    {
        use std::fmt::Write as _;
        let mut csv = String::from("kind,surface,ptr,t_ms,t2_ms,in_use,hazard\n");
        for s in &samples {
            let _ = writeln!(csv, "paint,{},{:#x},{:.3},,{},{}", s.surface, s.surface_ptr, s.enter_ms, s.in_use_at_entry as u8, s.hazard as u8);
        }
        for (id, sub, rel) in RELEASES.lock().unwrap().iter() {
            let _ = writeln!(csv, "release,{id},,{sub:.3},{rel:.3},,");
        }
        let _ = std::fs::write(format!("{out}/{label}-trace.csv"), csv);
    }
    let intervals: Vec<f64> = samples.windows(2).map(|w| w[1].enter_ms - w[0].enter_ms).collect();
    let surfaces: HashSet<u32> = samples.iter().map(|s| s.surface).collect();
    let measured_s = samples.last().map(|l| (l.enter_ms - samples[0].enter_ms) / 1e3).unwrap_or(0.0);
    let gpu: Vec<f64> = if ASYNC.load(Ordering::Relaxed) { gpu_done.iter().map(|g| g.0).collect() } else { samples.iter().map(|s| s.gpu_us).collect() };
    println!(
        "SPIKE_RESULT {{\"label\":\"{label}\",\"url\":\"{url}\",\"dsf\":{dsf},\"async\":{},\"scroll\":{scroll},\"hold_ms\":{},\"cache_sources\":{},\"initialize_ms\":{init_ms:.0},\"first_paint_ms\":{:.0},{},\
\"paint_fps\":{:.1},\"late_paint_intervals\":{},\"pool_surfaces\":{},\"in_use_at_entry\":{},\"hazards\":{},\"software_paints\":{},{},{},{},{}}}",
        ASYNC.load(Ordering::Relaxed),
        hold.as_millis(),
        CACHE_SOURCES.load(Ordering::Relaxed),
        FIRST_PAINT_MS.lock().unwrap().map(|f| f - created_ms).unwrap_or(f64::NAN),
        FIRST_INFO.lock().unwrap(),
        (samples.len().max(1) - 1) as f64 / measured_s.max(1e-9),
        intervals.iter().filter(|i| **i > 16.7 * 1.5).count(),
        surfaces.len(),
        samples.iter().filter(|s| s.in_use_at_entry).count(),
        samples.iter().filter(|s| s.hazard).count(),
        SOFTWARE_PAINTS.load(Ordering::Relaxed),
        stats("paint_interval_ms", intervals),
        stats("callback_us", samples.iter().map(|s| s.callback_us).collect()),
        stats("gpu_copy_us", gpu),
        stats("submit_to_done_us", gpu_done.iter().map(|g| g.1).collect()),
    );
    std::process::exit(0);
}
