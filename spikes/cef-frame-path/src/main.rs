//! Spike for #5557 item 1: CEF OSR accelerated paint -> one GPU copy into our
//! own DMA-BUF swapchain -> linux-dmabuf wl_buffer on a desync subsurface.
//!
//! Configuration is by environment (see README.md). One scenario per run; it
//! prints a `SPIKE_RESULT {json}` line and writes per-frame CSV.

mod im;
mod input;
mod vk;
mod wl;

use cef::{args::Args, rc::Rc as _, *};
use std::io::Write as _;
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use wayland_client::protocol::{wl_buffer, wl_surface};
use wayland_client::{Connection, QueueHandle};
use wayland_protocols::wp::presentation_time::client::wp_presentation;

fn env(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_string())
}
fn env_u(name: &str, default: u64) -> u64 {
    env(name, &default.to_string()).parse().unwrap_or(default)
}

struct Config {
    width: u32,
    height: u32,
    url: String,
    seconds: u64,
    warmup: u64,
    begin: String, // "internal" or "external:HZ"
    frame_rate: i32,
    scroll_delta: i32,
    scroll_hz: u64,
    full_copy: bool,
    buffers: usize,
    out: String,
    label: String,
}

struct SendBrowser(Browser);
unsafe impl Send for SendBrowser {}
static BROWSER: Mutex<Option<SendBrowser>> = Mutex::new(None);
static MEASURING: AtomicBool = AtomicBool::new(false);
static SOFTWARE_PAINTS: AtomicU64 = AtomicU64::new(0);
static CONSOLE: Mutex<Vec<String>> = Mutex::new(Vec::new());
static LOADED: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Default)]
struct Sample {
    enter_ns: u64,
    callback_us: f64,
    src_fence_us: f64,
    src_fence_signaled: bool,
    dst_fence_us: f64,
    import_us: f64,
    record_submit_us: f64,
    fence_wait_us: f64,
    gpu_us: f64,
    copied_px: u64,
    dirty_px: u64,
    dirty_rects: u32,
    buffer: i32,
    cache_hit: bool,
    pool_exhausted: bool,
    seq: u64,
    // Async mode (fence handed back instead of waiting).
    reuse_ms: f64,
    hazard: bool,
    fence_import_us: f64,
    fence_import_ok: bool,
    resv_pending: bool,
    slot_wait_us: f64,
    export_us: f64,
}

struct Pipeline {
    blitter: vk::Blitter,
    targets: Vec<vk::Target>,
    buffers: Vec<wl_buffer::WlBuffer>,
    pending: Vec<Vec<vk::Region>>,
    width: u32,
    height: u32,
    full_copy: bool,
    seq: u64,
    logged_first: bool,
    compositor_formats: Vec<(u32, u64)>,
    last_coded: (u32, u32),
    async_copy: bool,
    /// Per CEF pool buffer: when our callback last returned it, and the
    /// timeline value of the copy that read it.
    last_use: std::collections::HashMap<(u64, u64), (u64, u64)>,
    gpu_times: Vec<(u64, f64)>,
    completion: Option<std::sync::mpsc::Sender<(u64, u64, Instant)>>,
}

struct Paint {
    pipeline: Mutex<Pipeline>,
    shared: Arc<Mutex<wl::Shared>>,
    conn: Connection,
    qh: QueueHandle<wl::State>,
    child: wl_surface::WlSurface,
    presentation: Option<wp_presentation::WpPresentation>,
    samples: Mutex<Vec<Sample>>,
}
unsafe impl Send for Paint {}
unsafe impl Sync for Paint {}
static PAINT: OnceLock<Paint> = OnceLock::new();
static CONFIG: OnceLock<(u32, u32)> = OnceLock::new();
/// CEF device scale factor: the view is (physical size / DSF) DIP.
static DSF: OnceLock<f64> = OnceLock::new();

fn view_dip() -> (i32, i32) {
    let (w, h) = *CONFIG.get().unwrap();
    let dsf = *DSF.get().unwrap_or(&1.0);
    ((w as f64 / dsf).round() as i32, (h as f64 / dsf).round() as i32)
}

#[repr(C)]
struct DmaBufExportSyncFile {
    flags: u32,
    fd: i32,
}
const DMA_BUF_IOCTL_EXPORT_SYNC_FILE: libc::c_ulong = 0xC008_6202;
const DMA_BUF_IOCTL_IMPORT_SYNC_FILE: libc::c_ulong = 0x4008_6203;
static COMPLETIONS: Mutex<Vec<(u64, f64)>> = Mutex::new(Vec::new());

/// Adds `sync_file` to `fd`'s reservation object: as a read fence
/// (DMA_BUF_SYNC_READ; later writers wait for it) or a write fence
/// (DMA_BUF_SYNC_WRITE; later readers and writers wait for it).
fn import_fence(fd: RawFd, sync_file: RawFd, flags: u32) -> bool {
    let mut arg = DmaBufExportSyncFile { flags, fd: sync_file };
    unsafe { libc::ioctl(fd, DMA_BUF_IOCTL_IMPORT_SYNC_FILE, &mut arg) == 0 }
}

/// Whether a writer of `fd` would have to wait right now.
fn writer_must_wait(fd: RawFd) -> bool {
    let mut arg = DmaBufExportSyncFile { flags: DMA_BUF_SYNC_WRITE, fd: -1 };
    if unsafe { libc::ioctl(fd, DMA_BUF_IOCTL_EXPORT_SYNC_FILE, &mut arg) } != 0 || arg.fd < 0 {
        return false;
    }
    let mut pfd = libc::pollfd { fd: arg.fd, events: libc::POLLIN, revents: 0 };
    let signaled = unsafe { libc::poll(&mut pfd, 1, 0) } == 1;
    unsafe { libc::close(arg.fd) };
    !signaled
}
const DMA_BUF_SYNC_READ: u32 = 1;
const DMA_BUF_SYNC_WRITE: u32 = 2;

/// Waits on the implicit fences a reader (or writer) of `fd` must respect.
/// Returns (microseconds waited, already signaled at entry).
fn wait_implicit(fd: RawFd, flags: u32) -> (f64, bool) {
    let mut arg = DmaBufExportSyncFile { flags, fd: -1 };
    if unsafe { libc::ioctl(fd, DMA_BUF_IOCTL_EXPORT_SYNC_FILE, &mut arg) } != 0 || arg.fd < 0 {
        return (-1.0, false);
    }
    let start = Instant::now();
    let mut pfd = libc::pollfd { fd: arg.fd, events: libc::POLLIN, revents: 0 };
    let signaled = unsafe { libc::poll(&mut pfd, 1, 0) } == 1;
    if !signaled {
        unsafe { libc::poll(&mut pfd, 1, 200) };
    }
    unsafe { libc::close(arg.fd) };
    (start.elapsed().as_secs_f64() * 1e6, signaled)
}

fn identity(fd: RawFd) -> (u64, u64) {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    unsafe { libc::fstat(fd, &mut st) };
    (st.st_dev, st.st_ino)
}

fn merge(regions: &mut Vec<vk::Region>, add: &[vk::Region], w: u32, h: u32) {
    regions.extend_from_slice(add);
    let area: u64 = regions.iter().map(|r| r.w as u64 * r.h as u64).sum();
    let bbox = {
        let x0 = regions.iter().map(|r| r.x).min().unwrap_or(0);
        let y0 = regions.iter().map(|r| r.y).min().unwrap_or(0);
        let x1 = regions.iter().map(|r| r.x + r.w).max().unwrap_or(0);
        let y1 = regions.iter().map(|r| r.y + r.h).max().unwrap_or(0);
        (x1 - x0) as u64 * (y1 - y0) as u64
    };
    // Overlapping damage from several frames: one bounding copy is cheaper.
    if regions.len() > 8 || (regions.len() > 1 && area * 4 >= bbox * 3) {
        let x0 = regions.iter().map(|r| r.x).min().unwrap();
        let y0 = regions.iter().map(|r| r.y).min().unwrap();
        let x1 = regions.iter().map(|r| r.x + r.w).max().unwrap();
        let y1 = regions.iter().map(|r| r.y + r.h).max().unwrap();
        regions.clear();
        regions.push(vk::Region { x: x0, y: y0, w: (x1 - x0).min(w), h: (y1 - y0).min(h) });
    }
}

fn on_accelerated_paint(dirty: &[Rect], info: &AcceleratedPaintInfo) {
    let Some(paint) = PAINT.get() else { return };
    let enter = Instant::now();
    let enter_ns = wl::monotonic_ns();
    let mut sample = Sample { enter_ns, buffer: -1, ..Default::default() };
    let mut p = paint.pipeline.lock().unwrap();
    let (w, h) = (p.width, p.height);
    let coded = (info.extra.coded_size.width as u32, info.extra.coded_size.height as u32);
    let plane_count = info.plane_count.max(0) as usize;
    let planes: Vec<(u64, u32)> = info.planes[..plane_count].iter().map(|pl| (pl.offset, pl.stride)).collect();
    let fd = info.planes[0].fd;
    if !p.logged_first {
        p.logged_first = true;
        let fmt = *info.format.as_ref();
        let direct = p
            .compositor_formats
            .iter()
            .any(|(f, m)| *f == wl::DRM_FORMAT_ARGB8888 && *m == info.modifier);
        let (dev, ino) = identity(fd);
        let fdinfo = std::fs::read_to_string(format!("/proc/self/fdinfo/{fd}")).unwrap_or_default();
        eprintln!(
            "[spike] first accelerated paint: format={fmt:?} modifier={:#x} planes={plane_count} {:?} coded={coded:?} visible={:?} content={:?} source_size={:?} dev={dev} ino={ino} compositor_accepts_modifier_directly={direct}\n[spike] fdinfo: {}",
            info.modifier,
            info.planes[..plane_count].iter().map(|pl| (pl.offset, pl.stride, pl.size)).collect::<Vec<_>>(),
            (info.extra.visible_rect.x, info.extra.visible_rect.y, info.extra.visible_rect.width, info.extra.visible_rect.height),
            (info.extra.content_rect.x, info.extra.content_rect.y, info.extra.content_rect.width, info.extra.content_rect.height),
            (info.extra.source_size.width, info.extra.source_size.height),
            fdinfo.replace('\n', " ")
        );
    }
    if p.last_coded != coded {
        p.last_coded = coded;
        input::host_log(format!("frame coded size {coded:?} (swapchain {w}x{h})"));
    }
    let (cw, ch) = (coded.0.min(w), coded.1.min(h));
    let rects: Vec<vk::Region> = dirty
        .iter()
        .filter_map(|r| {
            let x0 = r.x.max(0) as u32;
            let y0 = r.y.max(0) as u32;
            let x1 = ((r.x + r.width).max(0) as u32).min(cw);
            let y1 = ((r.y + r.height).max(0) as u32).min(ch);
            (x1 > x0 && y1 > y0).then(|| vk::Region { x: x0, y: y0, w: x1 - x0, h: y1 - y0 })
        })
        .collect();
    {
        static LOGGED: AtomicU32 = AtomicU32::new(0);
        if LOGGED.fetch_add(1, Ordering::Relaxed) < 3 {
            let raw: Vec<(i32, i32, i32, i32)> = dirty.iter().map(|r| (r.x, r.y, r.width, r.height)).collect();
            input::host_log(format!("dirty rects {raw:?} coded {cw}x{ch}"));
        }
    }
    sample.dirty_rects = rects.len() as u32;
    sample.dirty_px = rects.iter().map(|r| r.w as u64 * r.h as u64).sum();
    let free = {
        let shared = paint.shared.lock().unwrap();
        shared.busy.iter().position(|b| !b)
    };
    let pp = &mut *p;
    for pending in pp.pending.iter_mut() {
        merge(pending, &rects, cw, ch);
    }
    let Some(index) = free else {
        sample.pool_exhausted = true;
        sample.callback_us = enter.elapsed().as_secs_f64() * 1e6;
        drop(p);
        if MEASURING.load(Ordering::Relaxed) {
            paint.samples.lock().unwrap().push(sample);
        }
        return;
    };
    sample.buffer = index as i32;
    let regions = if pp.full_copy {
        vec![vk::Region { x: 0, y: 0, w: cw, h: ch }]
    } else {
        std::mem::take(&mut pp.pending[index])
    };
    pp.pending[index].clear();
    sample.copied_px = regions.iter().map(|r| r.w as u64 * r.h as u64).sum();
    let (src_us, src_signaled) = wait_implicit(fd, DMA_BUF_SYNC_READ);
    sample.src_fence_us = src_us;
    sample.src_fence_signaled = src_signaled;
    let target_fd = std::os::fd::AsRawFd::as_raw_fd(&pp.targets[index].planes[0].fd);
    sample.dst_fence_us = wait_implicit(target_fd, DMA_BUF_SYNC_WRITE).0;
    let ident = identity(fd);
    if pp.async_copy {
        let completed = pp.blitter.completed();
        if let Some((returned_ns, value)) = pp.last_use.get(&ident) {
            sample.reuse_ms = (enter_ns - returned_ns) as f64 / 1e6;
            // CEF delivered this buffer again: it finished writing a new frame
            // into it. If our read of the previous frame were still pending,
            // CEF wrote over it without waiting.
            sample.hazard = completed < *value;
        }
        let seq = pp.seq + 1;
        match pp.blitter.copy_async(fd, ident, &planes, info.modifier, coded.0, coded.1, &mut pp.targets[index], &regions, seq) {
            Ok(t) => {
                sample.import_us = t.import_us;
                sample.record_submit_us = t.record_submit_us;
                sample.slot_wait_us = t.slot_wait_us;
                sample.export_us = t.export_us;
                sample.cache_hit = t.cache_hit;
                let f0 = Instant::now();
                let sync = std::os::fd::AsRawFd::as_raw_fd(&t.sync_file);
                let src_ok = import_fence(fd, sync, DMA_BUF_SYNC_READ);
                let dst_ok = import_fence(target_fd, sync, DMA_BUF_SYNC_WRITE);
                sample.fence_import_us = f0.elapsed().as_secs_f64() * 1e6;
                sample.fence_import_ok = src_ok && dst_ok;
                sample.resv_pending = writer_must_wait(fd);
                if let Some(previous) = t.previous {
                    pp.gpu_times.push(previous);
                }
                if let Some(tx) = &pp.completion {
                    let _ = tx.send((seq, t.value, Instant::now()));
                }
                pp.last_use.insert(ident, (0, t.value));
            }
            Err(e) => {
                eprintln!("[spike] async copy failed: {e}");
                std::process::exit(3);
            }
        }
    } else {
    match pp.blitter.copy(fd, ident, &planes, info.modifier, coded.0, coded.1, &mut pp.targets[index], &regions) {
        Ok(t) => {
            sample.import_us = t.import_us;
            sample.record_submit_us = t.record_submit_us;
            sample.fence_wait_us = t.fence_wait_us;
            sample.gpu_us = t.gpu_us;
            sample.cache_hit = t.cache_hit;
        }
        Err(e) => {
            eprintln!("[spike] copy failed: {e}");
            std::process::exit(3);
        }
    }
    }
    pp.seq += 1;
    sample.seq = pp.seq;
    {
        paint.shared.lock().unwrap().busy[index] = true;
    }
    let surface = &paint.child;
    surface.attach(Some(&pp.buffers[index]), 0, 0);
    if rects.is_empty() {
        surface.damage_buffer(0, 0, w as i32, h as i32);
    }
    for r in &rects {
        surface.damage_buffer(r.x as i32, r.y as i32, r.w as i32, r.h as i32);
    }
    if let Some(presentation) = &paint.presentation {
        presentation.feedback(surface, &paint.qh, wl::FeedbackData { seq: pp.seq, commit_ns: wl::monotonic_ns() });
    }
    surface.commit();
    let _ = paint.conn.flush();
    if let Some(entry) = p.last_use.get_mut(&ident) {
        entry.0 = wl::monotonic_ns();
    }
    drop(p);
    sample.callback_us = enter.elapsed().as_secs_f64() * 1e6;
    if MEASURING.load(Ordering::Relaxed) {
        paint.samples.lock().unwrap().push(sample);
    }
}

#[derive(Clone)]
struct Handler;

wrap_render_handler! {
    struct RenderHandlerBuilder {
        handler: Handler,
    }

    impl RenderHandler {
        fn view_rect(&self, _browser: Option<&mut Browser>, rect: Option<&mut Rect>) {
            if let Some(rect) = rect {
                let (w, h) = view_dip();
                rect.x = 0;
                rect.y = 0;
                rect.width = w;
                rect.height = h;
            }
        }

        fn screen_info(&self, _browser: Option<&mut Browser>, screen_info: Option<&mut ScreenInfo>) -> ::std::os::raw::c_int {
            if let Some(screen_info) = screen_info {
                let (w, h) = view_dip();
                screen_info.device_scale_factor = *DSF.get().unwrap_or(&1.0) as f32;
                screen_info.rect = Rect { x: 0, y: 0, width: w, height: h };
                screen_info.available_rect = Rect { x: 0, y: 0, width: w, height: h };
                static CALLS: AtomicU32 = AtomicU32::new(0);
                if CALLS.fetch_add(1, Ordering::Relaxed) < 4 {
                    input::host_log(format!(
                        "cef: screen_info -> dsf={} rect={w}x{h}",
                        screen_info.device_scale_factor
                    ));
                }
                return 1;
            }
            0
        }

        fn on_ime_composition_range_changed(
            &self,
            _browser: Option<&mut Browser>,
            selected_range: Option<&Range>,
            character_bounds: Option<&[Rect]>,
        ) {
            input::on_composition_range(selected_range, character_bounds.unwrap_or(&[]));
        }

        fn on_text_selection_changed(
            &self,
            _browser: Option<&mut Browser>,
            selected_text: Option<&CefString>,
            selected_range: Option<&Range>,
        ) {
            input::host_log(format!(
                "cef: on_text_selection_changed {:?} {:?}",
                selected_text.map(|t| t.to_string()),
                selected_range.map(|r| (r.from, r.to))
            ));
        }

        fn on_virtual_keyboard_requested(&self, _browser: Option<&mut Browser>, input_mode: TextInputMode) {
            input::host_log(format!("cef: on_virtual_keyboard_requested {:?}", *input_mode.as_ref()));
        }

        fn start_dragging(
            &self,
            _browser: Option<&mut Browser>,
            drag_data: Option<&mut DragData>,
            allowed_ops: DragOperationsMask,
            x: ::std::os::raw::c_int,
            y: ::std::os::raw::c_int,
        ) -> ::std::os::raw::c_int {
            let Some(data) = drag_data else { return 0 };
            let allowed = allowed_ops.as_ref().0;
            input::host_log(format!(
                "cef: start_dragging at {x},{y} allowed={allowed:#x} {}",
                input::describe_drag(data)
            ));
            *input::DRAG.lock().unwrap() = Some(input::HeldDrag(Clone::clone(&*data), allowed));
            1
        }

        fn update_drag_cursor(&self, _browser: Option<&mut Browser>, operation: DragOperationsMask) {
            let op = operation.as_ref().0;
            *input::DRAG_OPERATION.lock().unwrap() = op;
            input::host_log(format!("cef: update_drag_cursor {op:#x}"));
        }

        fn on_paint(
            &self,
            _browser: Option<&mut Browser>,
            _type_: PaintElementType,
            _dirty_rects: Option<&[Rect]>,
            _buffer: *const u8,
            width: ::std::os::raw::c_int,
            height: ::std::os::raw::c_int,
        ) {
            if SOFTWARE_PAINTS.fetch_add(1, Ordering::Relaxed) == 0 {
                eprintln!("[spike] WARNING: CEF delivered a software OnPaint (shared texture path not active)");
                input::host_log(format!("cef: software OnPaint {width}x{height}"));
            }
        }

        fn on_accelerated_paint(
            &self,
            _browser: Option<&mut Browser>,
            type_: PaintElementType,
            dirty_rects: Option<&[Rect]>,
            info: Option<&AcceleratedPaintInfo>,
        ) {
            if type_ != PaintElementType::VIEW {
                return;
            }
            if let Some(info) = info {
                on_accelerated_paint(dirty_rects.unwrap_or(&[]), info);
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

wrap_load_handler! {
    struct LoadBuilder {
        handler: Handler,
    }

    impl LoadHandler {
        fn on_load_end(&self, _browser: Option<&mut Browser>, frame: Option<&mut Frame>, _http_status_code: ::std::os::raw::c_int) {
            if frame.map(|f| f.is_main() == 1).unwrap_or(false) {
                LOADED.store(true, Ordering::SeqCst);
            }
        }
    }
}

wrap_display_handler! {
    struct DisplayBuilder {
        handler: Handler,
    }

    impl DisplayHandler {
        fn on_console_message(
            &self,
            _browser: Option<&mut Browser>,
            _level: LogSeverity,
            message: Option<&CefString>,
            _source: Option<&CefString>,
            _line: ::std::os::raw::c_int,
        ) -> ::std::os::raw::c_int {
            if let Some(message) = message {
                let text = message.to_string();
                if let Some(selected) = text.strip_prefix("SPIKE_SELTEXT ") {
                    *input::PAGE_SELECTION.lock().unwrap() = Some(selected.to_string());
                }
                if text.starts_with("SPIKE_") {
                    if MEASURING.load(Ordering::Relaxed) {
                        CONSOLE.lock().unwrap().push(text);
                    }
                    return 1;
                }
            }
            0
        }

        fn on_cursor_change(
            &self,
            _browser: Option<&mut Browser>,
            _cursor: ::std::os::raw::c_ulong,
            type_: CursorType,
            _custom_cursor_info: Option<&CursorInfo>,
        ) -> ::std::os::raw::c_int {
            input::host_log(format!("cef: on_cursor_change {:?}", *type_.as_ref()));
            1
        }
    }
}

wrap_context_menu_handler! {
    struct ContextMenuBuilder {
        handler: Handler,
    }

    impl ContextMenuHandler {
        fn run_context_menu(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            params: Option<&mut ContextMenuParams>,
            model: Option<&mut MenuModel>,
            callback: Option<&mut RunContextMenuCallback>,
        ) -> ::std::os::raw::c_int {
            let items = model
                .map(|m| (0..m.count()).map(|i| CefString::from(&m.label_at(i)).to_string()).collect::<Vec<_>>())
                .unwrap_or_default();
            let at = params.map(|p| (p.xcoord(), p.ycoord(), p.is_editable()));
            input::host_log(format!("cef: run_context_menu at {at:?} items={items:?}"));
            if let Some(callback) = callback {
                callback.cancel();
            }
            1
        }
    }
}

wrap_client! {
    struct ClientBuilder {
        render: RenderHandler,
        life: LifeSpanHandler,
        load: LoadHandler,
        display: DisplayHandler,
        menu: ContextMenuHandler,
    }

    impl Client {
        fn render_handler(&self) -> Option<RenderHandler> { Some(self.render.clone()) }
        fn life_span_handler(&self) -> Option<LifeSpanHandler> { Some(self.life.clone()) }
        fn load_handler(&self) -> Option<LoadHandler> { Some(self.load.clone()) }
        fn display_handler(&self) -> Option<DisplayHandler> { Some(self.display.clone()) }
        fn context_menu_handler(&self) -> Option<ContextMenuHandler> { Some(self.menu.clone()) }
    }
}

#[derive(Clone)]
struct SpikeApp {
    flags: Vec<String>,
}

wrap_app! {
    struct AppBuilder {
        app: SpikeApp,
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

#[derive(Clone)]
struct HostTask {
    kind: u8, // 0 = begin frame, 1 = wheel
    delta: i32,
}

wrap_task! {
    struct TaskBuilder {
        task: HostTask,
    }

    impl Task {
        fn execute(&self) {
            let guard = BROWSER.lock().unwrap();
            let Some(browser) = guard.as_ref() else { return };
            let Some(host) = browser.0.host() else { return };
            match self.task.kind {
                0 => host.send_external_begin_frame(),
                _ => {
                    let (w, h) = *CONFIG.get().unwrap();
                    let event = MouseEvent { x: (w / 2) as i32, y: (h / 2) as i32, modifiers: 0 };
                    host.send_mouse_wheel_event(Some(&event), 0, self.task.delta);
                }
            }
        }
    }
}

fn post(kind: u8, delta: i32) {
    let mut task = TaskBuilder::new(HostTask { kind, delta });
    post_task(ThreadId::UI, Some(&mut task));
}

/// Fixed-rate driver with absolute deadlines.
fn ticker(hz: f64, stop: Arc<AtomicBool>, mut f: impl FnMut() + Send + 'static) {
    std::thread::spawn(move || {
        let period = Duration::from_secs_f64(1.0 / hz);
        let mut next = Instant::now();
        while !stop.load(Ordering::Relaxed) {
            f();
            next += period;
            let now = Instant::now();
            if next > now {
                std::thread::sleep(next - now);
            } else {
                next = now;
            }
        }
    });
}

fn pct(values: &mut [f64], p: f64) -> f64 {
    if values.is_empty() {
        return f64::NAN;
    }
    values.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let i = ((values.len() as f64 - 1.0) * p).round() as usize;
    values[i]
}

fn stats(name: &str, mut v: Vec<f64>) -> String {
    let max = v.iter().cloned().fold(f64::NAN, f64::max);
    let mean = v.iter().sum::<f64>() / v.len().max(1) as f64;
    format!(
        "\"{name}\":{{\"n\":{},\"mean\":{:.1},\"p50\":{:.1},\"p95\":{:.1},\"p99\":{:.1},\"max\":{:.1}}}",
        v.len(),
        mean,
        pct(&mut v, 0.5),
        pct(&mut v, 0.95),
        pct(&mut v, 0.99),
        max
    )
}

/// CPU ticks per process in our process group, keyed by role.
fn descends(pid: i32, root: i32) -> bool {
    let mut current = pid;
    for _ in 0..16 {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{current}/stat")) else { return false };
        let Some(ppid) = stat.rsplit_once(')').and_then(|(_, r)| r.split_whitespace().nth(1)).and_then(|p| p.parse::<i32>().ok()) else { return false };
        if ppid == root {
            return true;
        }
        if ppid <= 1 {
            return false;
        }
        current = ppid;
    }
    false
}

fn cpu_by_role(root: i32) -> Vec<(String, i32, u64)> {
    let mut out = Vec::new();
    let mut all = Vec::new();
    for entry in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else { continue };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else { continue };
        let Some(rest) = stat.rsplit_once(')').map(|(_, r)| r) else { continue };
        let fields: Vec<&str> = rest.split_whitespace().collect();
        // fields[0] = state, [1] = ppid, [11] = utime, [12] = stime
        let ppid = fields.get(1).and_then(|g| g.parse::<i32>().ok()).unwrap_or(0);
        all.push((pid, ppid));
        if pid != root && !descends(pid, root) {
            continue;
        }
        let ticks = fields[11].parse::<u64>().unwrap_or(0) + fields[12].parse::<u64>().unwrap_or(0);
        let cmd = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        let cmd = String::from_utf8_lossy(&cmd).replace('\0', " ");
        let role = cmd
            .split_whitespace()
            .find_map(|a| a.strip_prefix("--type="))
            .map(|t| {
                if t == "utility" {
                    let sub = cmd
                        .split_whitespace()
                        .find_map(|a| a.strip_prefix("--utility-sub-type="))
                        .unwrap_or("?");
                    format!("utility:{}", sub.rsplit('.').next().unwrap_or(sub))
                } else {
                    t.to_string()
                }
            })
            .unwrap_or_else(|| "browser".into());
        let threads: Vec<String> = std::fs::read_dir(format!("/proc/{pid}/task"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|t| std::fs::read_to_string(t.path().join("comm")).ok())
            .map(|c| c.trim().to_string())
            .collect();
        let role = if threads.iter().any(|t| t == "VizCompositorTh" || t == "CrGpuMain") {
            "gpu".to_string()
        } else if threads.iter().any(|t| t == "Compositor" || t == "CrRendererMain") {
            "renderer".to_string()
        } else {
            role
        };
        out.push((role, pid, ticks));
    }
    out
}

fn main() -> std::process::ExitCode {
    if std::env::args().any(|a| a == "--spike-input-method") {
        return im::run();
    }
    if std::env::args().any(|a| a == "--spike-input-method-v2") {
        return im::v2::run();
    }
    let _ = api_hash(sys::CEF_API_VERSION_LAST, 0);
    let args = Args::new();
    let flags: Vec<String> = env("SPIKE_CEF_FLAGS", "").split('|').filter(|s| !s.is_empty()).map(String::from).collect();
    let mut app = AppBuilder::new(SpikeApp { flags: flags.clone() });
    let cmd = args.as_cmd_line().unwrap();
    let is_browser = cmd.has_switch(Some(&CefString::from("type"))) != 1;
    let ret = execute_process(Some(args.as_main_args()), Some(&mut app), std::ptr::null_mut());
    if !is_browser {
        return (ret.max(0) as u8).into();
    }
    unsafe { libc::setpgid(0, 0) };
    let pgid = unsafe { libc::getpgrp() };

    let config = Config {
        width: env_u("SPIKE_W", 1920) as u32,
        height: env_u("SPIKE_H", 1080) as u32,
        url: env("SPIKE_URL", "about:blank"),
        seconds: env_u("SPIKE_SECONDS", 10),
        warmup: env_u("SPIKE_WARMUP", 3),
        begin: env("SPIKE_BEGIN", "internal"),
        frame_rate: env_u("SPIKE_FRAME_RATE", 60) as i32,
        scroll_delta: env_u("SPIKE_SCROLL_DELTA", 0) as i32,
        scroll_hz: env_u("SPIKE_SCROLL_HZ", 120),
        full_copy: env("SPIKE_COPY", "damage") == "full",
        buffers: env_u("SPIKE_BUFFERS", 3) as usize,
        out: env("SPIKE_OUT", "/tmp/spike"),
        label: env("SPIKE_LABEL", "run"),
    };
    CONFIG.set((config.width, config.height)).unwrap();
    let dsf: f64 = env("SPIKE_DSF", "1").parse().unwrap_or(1.0);
    DSF.set(dsf).unwrap();
    let (logical_w, logical_h) = view_dip();
    let input_mode = env("SPIKE_MODE", "frames") == "input";

    let mut window = wl::Window::connect(logical_w as u32, logical_h as u32).unwrap_or_else(|e| {
        eprintln!("[spike] {e}");
        std::process::exit(2)
    });
    let fb = &window.state.feedback;
    let main_dev = fb.main_device.expect("main device");
    let node = wl::render_node_for(main_dev).unwrap_or_default();
    eprintln!("[spike] compositor main_device={:?} render_node={node}", wl::dev_major_minor(main_dev));
    for (i, t) in fb.tranches.iter().enumerate() {
        let argb: Vec<String> = t
            .formats
            .iter()
            .filter(|(f, _)| *f == wl::DRM_FORMAT_ARGB8888)
            .map(|(_, m)| format!("{m:#x}"))
            .collect();
        eprintln!(
            "[spike] tranche {i}: device={:?} flags={} formats={} ARGB8888 modifiers={argb:?}",
            t.device.map(wl::dev_major_minor),
            t.flags,
            t.formats.len()
        );
    }
    let compositor_formats: Vec<(u32, u64)> = fb.tranches.iter().flat_map(|t| t.formats.clone()).collect();

    let render_node = env("SPIKE_RENDER_NODE", &node);
    let blit_dev = wl::dev_of_path(&render_node).unwrap_or(main_dev);
    let blitter = vk::Blitter::new(wl::dev_major_minor(blit_dev), env("SPIKE_CACHE_IMPORTS", "1") == "1")
        .unwrap_or_else(|e| {
            eprintln!("[spike] vulkan: {e}");
            std::process::exit(2)
        });
    eprintln!("[spike] blit device: {} ({render_node})", blitter.device_name);
    let vk_mods: Vec<String> = blitter
        .supported
        .iter()
        .map(|(m, planes, f)| {
            format!(
                "{m:#x}/{planes}p{}{}",
                if f.contains(ash::vk::FormatFeatureFlags::TRANSFER_DST) { "/dst" } else { "" },
                if f.contains(ash::vk::FormatFeatureFlags::TRANSFER_SRC) { "/src" } else { "" }
            )
        })
        .collect();
    eprintln!("[spike] vulkan BGRA8 modifiers: {vk_mods:?}");
    let forced: Option<u64> = std::env::var("SPIKE_MODIFIER")
        .ok()
        .and_then(|m| u64::from_str_radix(m.trim_start_matches("0x"), 16).ok());
    let mut intersection: Vec<u64> = blitter
        .supported
        .iter()
        .filter(|(m, _, f)| {
            f.contains(ash::vk::FormatFeatureFlags::TRANSFER_DST)
                && compositor_formats.iter().any(|(cf, cm)| *cf == wl::DRM_FORMAT_ARGB8888 && cm == m)
        })
        .map(|(m, _, _)| *m)
        .collect();
    if let Some(m) = forced {
        intersection.retain(|x| *x == m);
    }
    eprintln!(
        "[spike] swapchain modifier candidates: {:?}",
        intersection.iter().map(|m| format!("{m:#x}")).collect::<Vec<_>>()
    );
    let mut targets = Vec::new();
    let mut buffers = Vec::new();
    for i in 0..config.buffers {
        let target = blitter.create_target(config.width, config.height, &intersection).unwrap_or_else(|e| {
            eprintln!("[spike] target: {e}");
            std::process::exit(2)
        });
        if i == 0 {
            eprintln!(
                "[spike] swapchain: {} x {}x{} modifier={:#x} planes={:?}",
                config.buffers,
                config.width,
                config.height,
                target.modifier,
                target.planes.iter().map(|p| (p.offset, p.stride)).collect::<Vec<_>>()
            );
        }
        buffers.push(window.create_buffer(i, config.width, config.height, target.modifier, &target.planes));
        targets.push(target);
    }
    window.state.shared.lock().unwrap().busy = vec![false; config.buffers];
    window.queue.roundtrip(&mut window.state).ok();

    let full = vec![vk::Region { x: 0, y: 0, w: config.width, h: config.height }];
    let async_copy = env("SPIKE_ASYNC", "0") == "1";
    let completion = async_copy.then(|| {
        let (device, timeline) = blitter.waiter();
        let (tx, rx) = std::sync::mpsc::channel::<(u64, u64, Instant)>();
        std::thread::spawn(move || {
            for (seq, value, submitted) in rx {
                let semaphores = [timeline];
                let values = [value];
                let info = ash::vk::SemaphoreWaitInfo::default().semaphores(&semaphores).values(&values);
                if unsafe { device.wait_semaphores(&info, 1_000_000_000) }.is_ok() {
                    COMPLETIONS.lock().unwrap().push((seq, submitted.elapsed().as_secs_f64() * 1e6));
                }
            }
        });
        tx
    });
    let _ = PAINT.set(Paint {
        pipeline: Mutex::new(Pipeline {
            blitter,
            targets,
            buffers,
            pending: vec![full; config.buffers],
            width: config.width,
            height: config.height,
            full_copy: config.full_copy,
            seq: 0,
            logged_first: false,
            compositor_formats,
            last_coded: (0, 0),
            async_copy,
            last_use: Default::default(),
            gpu_times: Vec::new(),
            completion,
        }),
        shared: window.state.shared.clone(),
        conn: window.conn.clone(),
        qh: window.qh.clone(),
        child: window.child.clone(),
        presentation: window.state.presentation.clone(),
        samples: Mutex::new(Vec::new()),
    });

    let exe = std::env::current_exe().unwrap();
    let cef_dir = env("SPIKE_CEF_DIR", exe.parent().unwrap().to_str().unwrap());
    let cache = format!("{}/cef-cache-{}", config.out, std::process::id());
    let settings = Settings {
        no_sandbox: 1,
        windowless_rendering_enabled: 1,
        multi_threaded_message_loop: 1,
        browser_subprocess_path: exe.to_str().unwrap().into(),
        resources_dir_path: cef_dir.as_str().into(),
        locales_dir_path: format!("{cef_dir}/locales").as_str().into(),
        root_cache_path: cache.as_str().into(),
        log_file: format!("{}/{}-cef.log", config.out, config.label).as_str().into(),
        log_severity: if env("SPIKE_LOG_VERBOSE", "0") == "1" { LogSeverity::VERBOSE } else { LogSeverity::WARNING },
        ..Default::default()
    };
    if initialize(Some(args.as_main_args()), Some(&settings), Some(&mut app), std::ptr::null_mut()) != 1 {
        eprintln!("[spike] cef initialize failed");
        return 4.into();
    }
    let external = config.begin.strip_prefix("external:").and_then(|hz| hz.parse::<f64>().ok());
    let window_info = WindowInfo {
        windowless_rendering_enabled: 1,
        shared_texture_enabled: (env("SPIKE_SHARED", "1") != "0") as _,
        external_begin_frame_enabled: external.is_some() as _,
        ..Default::default()
    };
    let browser_settings = BrowserSettings { windowless_frame_rate: config.frame_rate, ..Default::default() };
    let mut client = ClientBuilder::new(
        RenderHandlerBuilder::new(Handler),
        LifeSpanBuilder::new(Handler),
        LoadBuilder::new(Handler),
        DisplayBuilder::new(Handler),
        ContextMenuBuilder::new(Handler),
    );
    browser_host_create_browser(
        Some(&window_info),
        Some(&mut client),
        Some(&config.url.as_str().into()),
        Some(&browser_settings),
        None,
        None,
    );

    let stop = Arc::new(AtomicBool::new(false));
    if let Some(hz) = external {
        ticker(hz, stop.clone(), || post(0, 0));
    }

    let _ = input::WL.set(input::WlInput {
        conn: window.conn.clone(),
        qh: window.qh.clone(),
        shared: window.state.shared.clone(),
        data_device_manager: window.state.data_device_manager.clone(),
        data_device: window.data_device.clone(),
        text_input: window.text_input.clone(),
        // CEF's DSF is set to the compositor's scale, so a DIP is a logical px.
        logical_per_dip: 1.0,
    });
    window.state.on_text_input = Some(input::on_text_input);
    let _keep_input = (window.keyboard.clone(),);

    // Wayland events (releases, presentation feedback) on this thread.
    let mut wl_queue = window.queue;
    let mut wl_state = window.state;
    let wl_stop = stop.clone();
    let wl_thread = std::thread::spawn(move || {
        while !wl_stop.load(Ordering::Relaxed) {
            if wl_queue.blocking_dispatch(&mut wl_state).is_err() {
                break;
            }
        }
    });
    let _keep = (window.parent, window.conn.clone());

    // Wait for load, warm up, then measure.
    let t_start = Instant::now();
    while !LOADED.load(Ordering::SeqCst) && t_start.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(50));
    }
    let load_ms = t_start.elapsed().as_millis();
    std::thread::sleep(Duration::from_secs(config.warmup));
    if let Some(js) = std::env::var("SPIKE_DUMP_JS_FILE").ok().and_then(|p| std::fs::read_to_string(p).ok()) {
        MEASURING.store(true, Ordering::SeqCst);
        if let Some(frame) = BROWSER.lock().unwrap().as_ref().and_then(|b| b.0.main_frame()) {
            frame.execute_java_script(Some(&js.as_str().into()), None, 0);
        }
        std::thread::sleep(Duration::from_secs(2));
        for line in CONSOLE.lock().unwrap().iter() {
            eprintln!("{line}");
        }
        MEASURING.store(false, Ordering::SeqCst);
    }
    if input_mode {
        MEASURING.store(true, Ordering::SeqCst);
        let snap = (env("SPIKE_SNAP", "0") == "1").then(|| format!("{}/{}.png", config.out, config.label));
        input::run_script(snap);
        MEASURING.store(false, Ordering::SeqCst);
        let lines = CONSOLE.lock().unwrap().clone();
        if let Ok(mut f) = std::fs::File::create(format!("{}/{}-input.log", config.out, config.label)) {
            for line in &lines {
                let _ = writeln!(f, "{line}");
            }
        }
        let first = PAINT.get().unwrap().pipeline.lock().unwrap().logged_first;
        println!(
            "SPIKE_RESULT {{\"label\":\"{}\",\"mode\":\"input\",\"dsf\":{dsf},\"view_dip\":[{logical_w},{logical_h}],\"lines\":{},\"accelerated\":{first}}}",
            config.label,
            lines.len()
        );
        let _ = std::io::stdout().flush();
        stop.store(true, Ordering::SeqCst);
        let _ = std::fs::remove_dir_all(&cache);
        unsafe { libc::kill(-pgid, libc::SIGKILL) };
        return 0.into();
    }
    if config.scroll_delta != 0 {
        let delta = -config.scroll_delta;
        ticker(config.scroll_hz as f64, stop.clone(), move || post(1, delta));
    }
    let gpu_busy_path = format!(
        "/sys/class/drm/{}/device/gpu_busy_percent",
        render_node.rsplit('/').next().unwrap_or("renderD128")
    );
    let read_busy = || std::fs::read_to_string(&gpu_busy_path).ok().and_then(|s| s.trim().parse::<f64>().ok());
    let root = std::process::id() as i32;
    let cpu0 = cpu_by_role(root);
    let wall0 = Instant::now();
    let present_skip = PAINT.get().unwrap().shared.lock().unwrap().presented.len();
    MEASURING.store(true, Ordering::SeqCst);
    if env("SPIKE_SNAP", "0") == "1" {
        let path = format!("{}/{}.png", config.out, config.label);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(1));
            input::snapshot(&path);
        });
    }
    let mut busy = Vec::new();
    // Every GPU: runtime PM state, and busy only while it is awake (reading
    // gpu_busy_percent of a suspended amdgpu device would resume it).
    let nodes: Vec<String> = std::fs::read_dir("/sys/class/drm")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with("renderD"))
        .collect();
    let mut per_gpu: std::collections::BTreeMap<String, (u32, u32, f64)> = Default::default();
    while wall0.elapsed() < Duration::from_secs(config.seconds) {
        if let Some(b) = read_busy() {
            busy.push(b);
        }
        for n in &nodes {
            let dir = format!("/sys/class/drm/{n}/device");
            let active = std::fs::read_to_string(format!("{dir}/power/runtime_status"))
                .map(|s| s.trim() == "active")
                .unwrap_or(true);
            let entry = per_gpu.entry(n.clone()).or_default();
            entry.0 += 1;
            if active {
                entry.1 += 1;
                if let Some(b) = std::fs::read_to_string(format!("{dir}/gpu_busy_percent")).ok().and_then(|s| s.trim().parse::<f64>().ok()) {
                    entry.2 += b;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let gpus_json = per_gpu
        .iter()
        .map(|(n, (samples, awake, sum))| {
            format!(
                "\"{n}\":{{\"awake_pct\":{:.0},\"busy_pct\":{:.1}}}",
                *awake as f64 * 100.0 / (*samples).max(1) as f64,
                sum / (*samples).max(1) as f64
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    MEASURING.store(false, Ordering::SeqCst);
    let wall = wall0.elapsed().as_secs_f64();
    let cpu1 = cpu_by_role(root);
    let tck = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
    eprintln!("[spike] processes: {:?}", cpu1.iter().map(|(r, p, t)| format!("{p}:{r}:{t}")).collect::<Vec<_>>());
    let mut roles: std::collections::BTreeMap<String, f64> = Default::default();
    for (role, pid, ticks) in &cpu1 {
        let before = cpu0.iter().find(|(_, p, _)| p == pid).map(|c| c.2).unwrap_or(0);
        *roles.entry(role.clone()).or_default() += (ticks - before) as f64 / tck / wall * 100.0;
    }

    let paint = PAINT.get().unwrap();
    let samples = paint.samples.lock().unwrap().clone();
    let presented: Vec<wl::Presented> = paint.shared.lock().unwrap().presented[present_skip..].to_vec();
    let copied: Vec<&Sample> = samples.iter().filter(|s| !s.pool_exhausted).collect();
    let intervals: Vec<f64> = samples.windows(2).map(|w| (w[1].enter_ns - w[0].enter_ns) as f64 / 1e6).collect();
    let target_ms = 1000.0 / external.unwrap_or(config.frame_rate as f64);
    let late = intervals.iter().filter(|i| **i > target_ms * 1.5).count();
    let shown: Vec<&wl::Presented> = presented.iter().filter(|p| !p.discarded).collect();
    let mut shown_sorted = shown.clone();
    shown_sorted.sort_by_key(|p| p.present_ns);
    let present_intervals: Vec<f64> =
        shown_sorted.windows(2).map(|w| (w[1].present_ns - w[0].present_ns) as f64 / 1e6).collect();
    let refresh_ns = shown.first().map(|p| p.refresh_ns).unwrap_or(0);
    let refresh_ms = refresh_ns as f64 / 1e6;
    let present_late = present_intervals.iter().filter(|i| refresh_ms > 0.0 && **i > target_ms.max(refresh_ms) * 1.5).count();
    let latency: Vec<f64> = shown.iter().map(|p| (p.present_ns.saturating_sub(p.commit_ns)) as f64 / 1e6).collect();
    let zero_copy = shown.iter().filter(|p| p.flags & 0x8 != 0).count();
    let busy_mean = busy.iter().sum::<f64>() / busy.len().max(1) as f64;
    let console = CONSOLE.lock().unwrap().clone();
    let cache_imports = paint.pipeline.lock().unwrap().blitter.cached_imports();
    let async_json = if async_copy {
        let first = copied.first().map(|s| s.seq).unwrap_or(0);
        let last = copied.last().map(|s| s.seq).unwrap_or(0);
        let in_window = |seq: &u64| *seq >= first && *seq <= last;
        let gpu: Vec<f64> = paint.pipeline.lock().unwrap().gpu_times.iter().filter(|(q, _)| in_window(q)).map(|(_, u)| *u).collect();
        let done: Vec<f64> = COMPLETIONS.lock().unwrap().iter().filter(|(q, _)| in_window(q)).map(|(_, u)| *u).collect();
        let reuse: Vec<f64> = copied.iter().filter(|s| s.reuse_ms > 0.0).map(|s| s.reuse_ms).collect();
        format!(
            ",\"async\":{{\"hazards\":{},\"fence_import_failed\":{},\"resv_pending_pct\":{:.1},{},{},{},{},{},{},{}}}",
            copied.iter().filter(|s| s.hazard).count(),
            copied.iter().filter(|s| !s.fence_import_ok).count(),
            copied.iter().filter(|s| s.resv_pending).count() as f64 * 100.0 / copied.len().max(1) as f64,
            stats("reuse_ms", reuse),
            stats("submit_to_done_us", done),
            stats("gpu_copy_us", gpu),
            stats("fence_import_us", copied.iter().map(|s| s.fence_import_us).collect()),
            stats("export_us", copied.iter().map(|s| s.export_us).collect()),
            stats("slot_wait_us", copied.iter().map(|s| s.slot_wait_us).collect()),
            stats("record_submit_us", copied.iter().map(|s| s.record_submit_us).collect()),
        )
    } else {
        String::new()
    };

    let json = format!(
        "{{\"label\":\"{}\",\"w\":{},\"h\":{},\"url\":\"{}\",\"begin\":\"{}\",\"copy\":\"{}\",\"load_ms\":{load_ms},\"seconds\":{wall:.2},\"paints\":{},\"paint_fps\":{:.1},\"late_paint_intervals\":{late},\"pool_exhausted\":{},\"software_paints\":{},\"presented\":{},\"discarded\":{},\"present_fps\":{:.1},\"present_late\":{present_late},\"refresh_ms\":{refresh_ms:.3},\"zero_copy_flag\":{zero_copy},\"src_fence_signaled_pct\":{:.1},\"cached_source_imports\":{cache_imports},\"mean_copied_mpx\":{:.3},\"mean_dirty_mpx\":{:.3},\"gpu_busy_pct\":{busy_mean:.1},\"gpus\":{{{gpus_json}}},\"cpu_pct\":{{{}}},{},{},{},{},{},{},{},{},{},\"console_last\":{:?}{async_json}}}",
        config.label,
        config.width,
        config.height,
        config.url.rsplit('/').next().unwrap_or(""),
        config.begin,
        if config.full_copy { "full" } else { "damage" },
        samples.len(),
        samples.len() as f64 / wall,
        samples.iter().filter(|s| s.pool_exhausted).count(),
        SOFTWARE_PAINTS.load(Ordering::Relaxed),
        shown.len(),
        presented.len() - shown.len(),
        shown.len() as f64 / wall,
        copied.iter().filter(|s| s.src_fence_signaled).count() as f64 * 100.0 / copied.len().max(1) as f64,
        copied.iter().map(|s| s.copied_px as f64).sum::<f64>() / copied.len().max(1) as f64 / 1e6,
        copied.iter().map(|s| s.dirty_px as f64).sum::<f64>() / copied.len().max(1) as f64 / 1e6,
        roles.iter().map(|(k, v)| format!("\"{k}\":{v:.1}")).collect::<Vec<_>>().join(","),
        stats("paint_interval_ms", intervals),
        stats("callback_us", copied.iter().map(|s| s.callback_us).collect()),
        stats("gpu_copy_us", copied.iter().map(|s| s.gpu_us).collect()),
        stats("fence_wait_us", copied.iter().map(|s| s.fence_wait_us).collect()),
        stats("src_fence_wait_us", copied.iter().map(|s| s.src_fence_us).collect()),
        stats("dst_fence_wait_us", copied.iter().map(|s| s.dst_fence_us).collect()),
        stats("import_us", copied.iter().map(|s| s.import_us).collect()),
        stats("present_interval_ms", present_intervals),
        stats("commit_to_present_ms", latency),
        console.last().cloned().unwrap_or_default(),
    );
    println!("SPIKE_RESULT {json}");
    if let Ok(mut f) = std::fs::File::create(format!("{}/{}-frames.csv", config.out, config.label)) {
        let _ = writeln!(f, "seq,enter_ns,callback_us,src_fence_us,src_signaled,dst_fence_us,import_us,record_submit_us,fence_wait_us,gpu_us,copied_px,dirty_px,dirty_rects,buffer,cache_hit,pool_exhausted,reuse_ms,hazard,fence_import_us,resv_pending");
        for s in &samples {
            let _ = writeln!(
                f,
                "{},{},{:.1},{:.1},{},{:.1},{:.1},{:.1},{:.1},{:.1},{},{},{},{},{},{},{:.2},{},{:.1},{}",
                s.seq, s.enter_ns, s.callback_us, s.src_fence_us, s.src_fence_signaled as u8, s.dst_fence_us, s.import_us,
                s.record_submit_us, s.fence_wait_us, s.gpu_us, s.copied_px, s.dirty_px, s.dirty_rects, s.buffer,
                s.cache_hit as u8, s.pool_exhausted as u8, s.reuse_ms, s.hazard as u8, s.fence_import_us, s.resv_pending as u8
            );
        }
    }
    if let Ok(mut f) = std::fs::File::create(format!("{}/{}-present.csv", config.out, config.label)) {
        let _ = writeln!(f, "seq,commit_ns,present_ns,refresh_ns,flags,discarded");
        for p in &presented {
            let _ = writeln!(f, "{},{},{},{},{},{}", p.seq, p.commit_ns, p.present_ns, p.refresh_ns, p.flags, p.discarded as u8);
        }
    }
    if let Ok(mut f) = std::fs::File::create(format!("{}/{}-console.log", config.out, config.label)) {
        for line in console {
            let _ = writeln!(f, "{line}");
        }
    }
    let _ = std::io::stdout().flush();
    stop.store(true, Ordering::SeqCst);
    let _ = std::fs::remove_dir_all(&cache);
    drop(wl_thread);
    // A spike: end the whole process group (CEF helpers included) at once.
    unsafe { libc::kill(-pgid, libc::SIGKILL) };
    0.into()
}
