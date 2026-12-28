//! The snapshot host: draws pages agents show (#7398) once each, offscreen,
//! and returns their images.
//!
//! The UI starts `cagents-browser` a second time for this, apart from its
//! panes' host, with [`wire::ROLE_ENV`] set. That host keeps nothing of the
//! person's: its profile is a temporary directory and every context in it
//! lives in memory. Chromium's own sandbox is on, the headless platform
//! means it never reaches the compositor or the GPU, and its network goes to
//! a proxy that isn't there (see [`SWITCHES`]). Each page is served by a
//! scheme handler only this host registers, with the policy in
//! [`cagents_browser::snapshot`], and the client here refuses everything a
//! page could ask of the browser.
//!
//! Pages are drawn one at a time, in order. A page is loaded into a fresh
//! browser, told the person's color scheme and that motion should be
//! reduced, given [`policy::SETTLE_MS`] after it loads, then measured and
//! captured over the browser's own DevTools session, which no agent can
//! reach: this host has no DevTools pipe. A page that isn't drawn within
//! [`policy::DEADLINE_MS`] fails, and its browser is closed by force.

use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    os::fd::OwnedFd,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
};

use base64::Engine as _;
use cagents_browser::{
    clients::ClientId,
    protocol::{self as wire, Event, Request, Size, SnapshotOutcome, SnapshotView},
    snapshot as policy, transport,
};
use cef::*;

use crate::links;

/// Whether this process is the snapshot host, or one of its subprocesses,
/// which inherit [`wire::ROLE_ENV`].
pub fn role() -> bool {
    static ROLE: OnceLock<bool> = OnceLock::new();
    *ROLE.get_or_init(|| {
        std::env::var_os(wire::ROLE_ENV).is_some_and(|role| role == wire::SNAPSHOT_ROLE)
    })
}

/// Switches for every process of the snapshot host, in place of a pane
/// host's.
pub const SWITCHES: &[(&str, Option<&str>)] = &[
    // No compositor, no GPU: frames are drawn in software and never shown.
    ("ozone-platform", Some("headless")),
    ("disable-gpu", None),
    ("disable-gpu-compositing", None),
    // Every connection goes to a proxy nobody serves, loopback included,
    // and names are resolved by that proxy, so a page that slipped its
    // policy still reaches no server and asks no resolver. WebRTC uses
    // only the proxy, so it too reaches nothing.
    ("proxy-server", Some("socks5://127.0.0.1:9")),
    ("proxy-bypass-list", Some("<-loopback>")),
    (
        "force-webrtc-ip-handling-policy",
        Some("disable_non_proxied_udp"),
    ),
    ("dns-prefetch-disable", None),
    ("disable-background-networking", None),
    ("disable-component-update", None),
    ("disable-domain-reliability", None),
    ("disable-sync", None),
    ("no-pings", None),
    ("mute-audio", None),
    // A page's script gets a bounded heap rather than the machine's memory.
    ("js-flags", Some("--max-old-space-size=256")),
    ("password-store", Some("basic")),
];

/// Registers the scheme pages are served from, in every process of the
/// snapshot host. Standard and secure, so each page's address has a host
/// and its document is a secure context; nothing more, so the scheme
/// bypasses no policy and offers no fetch.
pub fn register_scheme(registrar: &mut SchemeRegistrar) {
    let options = sys::cef_scheme_options_t::CEF_SCHEME_OPTION_STANDARD as i32
        | sys::cef_scheme_options_t::CEF_SCHEME_OPTION_SECURE as i32;
    registrar.add_custom_scheme(Some(&CefString::from(policy::SCHEME)), options);
}

/// The document a snapshot's browser begins on, before its page.
const BLANK: &str = "about:blank";

/// Whether page `serial`'s browser is still on its first, blank document,
/// the one navigation besides the page's own it may make.
fn blank_allowed(serial: u64) -> bool {
    with(|snapshots| {
        snapshots
            .drawing
            .as_ref()
            .is_some_and(|drawing| drawing.serial == serial && drawing.stage == Stage::Creating)
    })
}

/// The DevTools method ids of a snapshot's calls, in the order made.
const EMULATE: i32 = 1;
const MEASURE: i32 = 2;
const CAPTURE: i32 = 3;

/// The pages being served, by address, for the scheme handler, which runs
/// on CEF's IO thread.
static PAGES: Mutex<Option<HashMap<String, Arc<[u8]>>>> = Mutex::new(None);

fn pages<R>(f: impl FnOnce(&mut HashMap<String, Arc<[u8]>>) -> R) -> R {
    let mut pages = PAGES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    f(pages.get_or_insert_with(HashMap::new))
}

/// A page waiting to be drawn.
struct Job {
    job: u64,
    page: Arc<[u8]>,
    view: SnapshotView,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Stage {
    Creating,
    Emulating,
    Loading,
    Settling,
    Measuring,
    Capturing,
}

/// The page being drawn.
struct Drawing {
    serial: u64,
    job: u64,
    view: SnapshotView,
    url: String,
    stage: Stage,
    browser: Option<Browser>,
    observer: Option<Registration>,
    height: u32,
}

#[derive(Default)]
struct Snapshots {
    queue: VecDeque<Job>,
    drawing: Option<Drawing>,
    /// Browsers asked to close, by serial, until they have, with their
    /// DevTools observers: an observer is never dropped from within its own
    /// answer, which is where a drawing usually ends.
    closing: HashMap<u64, (Browser, Option<Registration>)>,
    /// The serial of the last page begun.
    serial: u64,
    quitting: bool,
}

thread_local! {
    static SNAPSHOTS: RefCell<Snapshots> = RefCell::new(Snapshots::default());
}

/// Sends the one window this host serves an event with what it carries.
fn tell(event: Event, fds: Vec<OwnedFd>) {
    if let Some(client) = links::first() {
        links::tell(client, event, fds);
    }
}

fn with<R>(f: impl FnOnce(&mut Snapshots) -> R) -> R {
    SNAPSHOTS.with(|snapshots| f(&mut snapshots.borrow_mut()))
}

/// Serves a request the UI sent the snapshot host, on the message loop.
/// `None` is the UI closing its end.
pub fn handle(client: ClientId, request: Option<Request>, page: Option<Vec<u8>>) {
    match request {
        None => quit(),
        Some(Request::Hello { protocol, .. }) => {
            links::greeted(client, true);
            crate::host::send(
                Event::Ready {
                    protocol: wire::PROTOCOL_VERSION,
                    engine: crate::host::engine_version(),
                    // It doesn't start without it.
                    sandbox: wire::Sandbox::On,
                    frames: None,
                },
                Vec::new(),
            );
            if protocol != wire::PROTOCOL_VERSION {
                quit();
            }
        }
        Some(Request::Ping { serial }) => crate::host::send(Event::Pong { serial }, Vec::new()),
        Some(Request::Snapshot { job, view }) => match page.filter(|page| !page.is_empty()) {
            Some(page) => enqueue(job, page, view),
            None => answer(job, failed("The page couldn't be read", true)),
        },
        // Panes are the other host's.
        Some(_) => {}
    }
}

fn failed(reason: &str, page: bool) -> SnapshotOutcome {
    SnapshotOutcome::Failed {
        reason: reason.to_owned(),
        page,
    }
}

fn answer(job: u64, outcome: SnapshotOutcome) {
    crate::host::send(Event::Snapshot { job, outcome }, Vec::new());
}

fn enqueue(job: u64, page: Vec<u8>, view: SnapshotView) {
    let quitting = with(|snapshots| {
        if !snapshots.quitting {
            snapshots.queue.push_back(Job {
                job,
                page: page.into(),
                view: view.bounded(),
            });
        }
        snapshots.quitting
    });
    if quitting {
        answer(job, failed("The browser is closing", false));
    } else {
        next();
    }
}

/// Begins the next page, unless one is being drawn.
fn next() {
    loop {
        let Some((job, serial)) = with(|snapshots| {
            if snapshots.drawing.is_some() || snapshots.quitting {
                return None;
            }
            let job = snapshots.queue.pop_front()?;
            snapshots.serial += 1;
            Some((job, snapshots.serial))
        }) else {
            return;
        };
        if begin(job, serial) {
            return;
        }
    }
}

/// Creates the browser for `job`. `false` when it couldn't be, after
/// answering so.
fn begin(job: Job, serial: u64) -> bool {
    let Job { job, page, view } = job;
    let url = policy::page_url(serial);
    pages(|pages| pages.insert(url.clone(), page));
    with(|snapshots| {
        snapshots.drawing = Some(Drawing {
            serial,
            job,
            view,
            url: url.clone(),
            stage: Stage::Creating,
            browser: None,
            observer: None,
            height: view.max_height,
        });
    });
    let window = WindowInfo {
        windowless_rendering_enabled: 1,
        shared_texture_enabled: 0,
        ..Default::default()
    };
    let settings = BrowserSettings {
        windowless_frame_rate: 30,
        background_color: 0xffff_ffff,
        ..Default::default()
    };
    let mut client = client(serial, view);
    // Created on a blank document: the page loads once its color scheme is
    // set.
    let created = browser_host_create_browser(
        Some(&window),
        Some(&mut client),
        Some(&CefString::from(BLANK)),
        Some(&settings),
        None,
        None,
    );
    if created != 1 {
        fail(serial, "The browser couldn't be created");
        return false;
    }
    after(serial, Step::Deadline, policy::DEADLINE_MS);
    true
}

/// Ends page `serial`'s drawing, failing it for `reason`, which is the
/// host's, so another try may draw it.
fn fail(serial: u64, reason: &str) {
    finish(serial, Some(failed(reason, false)));
}

/// Ends page `serial`'s drawing, failing it for `reason`, which is the
/// page's own, so another try would fail again.
fn refuse(serial: u64, reason: &str) {
    finish(serial, Some(failed(reason, true)));
}

/// Ends page `serial`'s drawing, answering with `outcome` unless it was
/// answered already, and begins the next.
fn finish(serial: u64, outcome: Option<SnapshotOutcome>) {
    let Some(drawing) = with(|snapshots| {
        let current = snapshots.drawing.as_ref()?.serial == serial;
        current.then(|| snapshots.drawing.take()).flatten()
    }) else {
        return;
    };
    let Drawing {
        job,
        url,
        browser,
        observer,
        ..
    } = drawing;
    pages(|pages| pages.remove(&url));
    if let Some(outcome) = outcome {
        answer(job, outcome);
    }
    if let Some(browser) = browser {
        with(|snapshots| snapshots.closing.insert(serial, (browser, observer)));
    }
    // A drawing mostly ends within one of its browser's own callbacks, which
    // must not close it: that waits for the loop.
    after(serial, Step::Close, 0);
}

/// Closes page `serial`'s browser, by force, and begins the next page.
fn close(serial: u64) {
    let browser = with(|snapshots| {
        snapshots
            .closing
            .get(&serial)
            .map(|(browser, _)| browser.clone())
    });
    if let Some(host) = browser.and_then(|browser| browser.host()) {
        host.close_browser(1);
    }
    next();
}

/// Runs `step` for page `serial` on the loop after `delay` milliseconds.
fn after(serial: u64, step: Step, delay: i64) {
    let mut task = TaskBuilder::new(Timer { serial, step });
    post_delayed_task(ThreadId::UI, Some(&mut task), delay);
}

fn created(serial: u64, browser: Browser) {
    let current = with(|snapshots| match snapshots.drawing.as_mut() {
        Some(drawing) if drawing.serial == serial => {
            drawing.browser = Some(browser.clone());
            true
        }
        _ => false,
    });
    if !current {
        // Its drawing already ended, as by its deadline.
        with(|snapshots| snapshots.closing.insert(serial, (browser, None)));
        after(serial, Step::Close, 0);
        return;
    }
    let Some(host) = browser.host() else {
        return fail(serial, "The browser closed before it drew");
    };
    let mut observer = ObserverBuilder::new(Serial(serial));
    let registration = host.add_dev_tools_message_observer(Some(&mut observer));
    with(|snapshots| {
        if let Some(drawing) = snapshots.drawing.as_mut() {
            drawing.observer = registration;
        }
    });
}

/// Tells the blank document the browser began on the person's color scheme
/// and that motion should be reduced, which the page keeps once it loads
/// in its place. DevTools answers only once a document is there.
fn emulate(serial: u64) {
    let Some((browser, view)) = with(|snapshots| {
        let drawing = snapshots.drawing.as_mut()?;
        (drawing.serial == serial && drawing.stage == Stage::Creating).then(|| {
            drawing.stage = Stage::Emulating;
            (drawing.browser.clone(), drawing.view)
        })
    }) else {
        return;
    };
    let scheme = if view.dark { "dark" } else { "light" };
    let params = serde_json::json!({
        "media": "screen",
        "features": [
            { "name": "prefers-color-scheme", "value": scheme },
            { "name": "prefers-reduced-motion", "value": "reduce" },
        ],
    });
    let sent = browser
        .and_then(|browser| browser.host())
        .is_some_and(|host| call(&host, EMULATE, "Emulation.setEmulatedMedia", params));
    if !sent {
        // The page is drawn in the browser's own scheme, then.
        load(serial);
    }
}

/// Sends DevTools method `method` as call `id`. `false` when it wasn't sent.
fn call(host: &BrowserHost, id: i32, method: &str, params: serde_json::Value) -> bool {
    let message = serde_json::json!({ "id": id, "method": method, "params": params });
    let bytes = message.to_string().into_bytes();
    host.send_dev_tools_message(Some(&bytes)) == 1
}

fn load(serial: u64) {
    let Some((browser, url)) = with(|snapshots| {
        let drawing = snapshots.drawing.as_mut()?;
        (drawing.serial == serial && drawing.stage == Stage::Emulating).then(|| {
            drawing.stage = Stage::Loading;
            (drawing.browser.clone(), drawing.url.clone())
        })
    }) else {
        return;
    };
    match browser.and_then(|browser| browser.main_frame()) {
        Some(frame) => frame.load_url(Some(&CefString::from(url.as_str()))),
        None => fail(serial, "The browser closed before it drew"),
    }
}

fn loaded(serial: u64, url: &str) {
    if url == BLANK {
        return emulate(serial);
    }
    let settle = with(|snapshots| match snapshots.drawing.as_mut() {
        Some(drawing)
            if drawing.serial == serial
                && drawing.stage == Stage::Loading
                && drawing.url == url =>
        {
            drawing.stage = Stage::Settling;
            true
        }
        _ => false,
    });
    if settle {
        after(serial, Step::Settle, policy::SETTLE_MS);
    }
}

fn settled(serial: u64) {
    let Some(browser) = with(|snapshots| {
        let drawing = snapshots.drawing.as_mut()?;
        (drawing.serial == serial && drawing.stage == Stage::Settling).then(|| {
            drawing.stage = Stage::Measuring;
            drawing.browser.clone()
        })?
    }) else {
        return;
    };
    let Some(host) = browser.host() else {
        return fail(serial, "The browser closed before it drew");
    };
    if !call(
        &host,
        MEASURE,
        "Runtime.evaluate",
        policy::measure_parameters(),
    ) {
        refuse(serial, "The page couldn't be measured");
    }
}

fn answered(serial: u64, id: i32, success: bool, result: &[u8]) {
    let Some((stage, view, height, browser, job)) = with(|snapshots| {
        let drawing = snapshots.drawing.as_ref()?;
        (drawing.serial == serial).then(|| {
            (
                drawing.stage,
                drawing.view,
                drawing.height,
                drawing.browser.clone(),
                drawing.job,
            )
        })
    }) else {
        return;
    };
    match (id, stage) {
        (EMULATE, Stage::Emulating) => load(serial),
        (MEASURE, Stage::Measuring) => {
            let height = if success {
                policy::drawn_height(result, view.max_height)
            } else {
                height
            };
            with(|snapshots| {
                if let Some(drawing) = snapshots.drawing.as_mut() {
                    drawing.height = height;
                    drawing.stage = Stage::Capturing;
                }
            });
            let sent = browser
                .and_then(|browser| browser.host())
                .is_some_and(|host| {
                    call(
                        &host,
                        CAPTURE,
                        "Page.captureScreenshot",
                        policy::capture_parameters(view.width, height),
                    )
                });
            if !sent {
                refuse(serial, "The page couldn't be captured");
            }
        }
        (CAPTURE, Stage::Capturing) => {
            let image = success
                .then(|| policy::captured_data(result))
                .flatten()
                .and_then(|data| base64::engine::general_purpose::STANDARD.decode(data).ok())
                .filter(|image| image.len() <= wire::MAX_SNAPSHOT_IMAGE);
            let Some((image, (width, height))) =
                image.and_then(|image| policy::png_size(&image).map(|size| (image, size)))
            else {
                return refuse(serial, "The page couldn't be captured");
            };
            match transport::sealed_bytes("cagents-page-snapshot", &image) {
                Ok(fd) => {
                    let size = Size::new(width, height);
                    tell(
                        Event::Snapshot {
                            job,
                            outcome: SnapshotOutcome::Drawn { size },
                        },
                        vec![fd],
                    );
                    finish(serial, None);
                }
                Err(error) => {
                    eprintln!("cagents-browser: could not hand over a snapshot: {error}");
                    fail(serial, "The image couldn't be handed over");
                }
            }
        }
        _ => {}
    }
}

fn timed_out(serial: u64) {
    refuse(
        serial,
        &format!(
            "The page took longer than {} seconds to draw",
            policy::DEADLINE_MS / 1000
        ),
    );
}

fn closed(serial: u64) {
    let last = with(|snapshots| {
        snapshots.closing.remove(&serial);
        snapshots.quitting && snapshots.closing.is_empty() && snapshots.drawing.is_none()
    });
    if last {
        quit_message_loop();
    }
}

/// Fails what waits, closes what is drawn, and ends the loop once every
/// browser has closed, or after two seconds regardless.
fn quit() {
    let (queued, current) = with(|snapshots| {
        snapshots.quitting = true;
        let queued: Vec<u64> = snapshots.queue.drain(..).map(|job| job.job).collect();
        (
            queued,
            snapshots.drawing.as_ref().map(|drawing| drawing.serial),
        )
    });
    for job in queued {
        answer(job, failed("The browser is closing", false));
    }
    if let Some(serial) = current {
        fail(serial, "The browser is closing");
    }
    if with(|snapshots| snapshots.closing.is_empty()) {
        quit_message_loop();
        return;
    }
    let mut task = crate::client::quit_task();
    post_delayed_task(ThreadId::UI, Some(&mut task), 2000);
}

/// What a page's task does when it runs.
#[derive(Clone, Copy)]
enum Step {
    /// Its settling is over: measure it.
    Settle,
    /// Its time is up.
    Deadline,
    /// Its drawing ended: close its browser.
    Close,
}

#[derive(Clone, Copy)]
struct Timer {
    serial: u64,
    step: Step,
}

wrap_task! {
    struct TaskBuilder {
        timer: Timer,
    }

    impl Task {
        fn execute(&self) {
            let serial = self.timer.serial;
            match self.timer.step {
                Step::Settle => settled(serial),
                Step::Deadline => timed_out(serial),
                Step::Close => close(serial),
            }
        }
    }
}

/// A request the UI sent, with the page it attached, for the message loop.
#[derive(Clone)]
struct Posted {
    client: ClientId,
    request: Option<Request>,
    page: Option<Arc<Mutex<Option<Vec<u8>>>>>,
}

wrap_task! {
    struct PostedBuilder {
        posted: Posted,
    }

    impl Task {
        fn execute(&self) {
            let page = self
                .posted
                .page
                .as_ref()
                .and_then(|page| page.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take());
            handle(self.posted.client, self.posted.request.clone(), page);
        }
    }
}

/// Hands a request the UI sent, with the page attached to it, to the
/// message loop; `None` is the UI closing its end.
pub fn post(client: ClientId, request: Option<Request>, page: Option<Vec<u8>>) {
    let mut task = PostedBuilder::new(Posted {
        client,
        request,
        page: page.map(|page| Arc::new(Mutex::new(Some(page)))),
    });
    post_task(ThreadId::UI, Some(&mut task));
}

#[derive(Clone, Copy)]
struct Serial(u64);

wrap_dev_tools_message_observer! {
    struct ObserverBuilder {
        serial: Serial,
    }

    impl DevToolsMessageObserver {
        fn on_dev_tools_method_result(
            &self,
            _browser: Option<&mut Browser>,
            message_id: ::std::os::raw::c_int,
            success: ::std::os::raw::c_int,
            result: Option<&[u8]>,
        ) {
            answered(self.serial.0, message_id, success == 1, result.unwrap_or_default());
        }
    }
}

/// The view a snapshot's browser lays its page out in: its width and most
/// height in CSS pixels, at its scale.
#[derive(Clone, Copy)]
struct Viewed(SnapshotView);

wrap_render_handler! {
    struct RenderBuilder {
        viewed: Viewed,
    }

    impl RenderHandler {
        fn view_rect(&self, _browser: Option<&mut Browser>, rect: Option<&mut Rect>) {
            if let Some(rect) = rect {
                let view = self.viewed.0;
                *rect = Rect { x: 0, y: 0, width: view.width as i32, height: view.max_height as i32 };
            }
        }

        fn screen_info(&self, _browser: Option<&mut Browser>, screen_info: Option<&mut ScreenInfo>) -> ::std::os::raw::c_int {
            let Some(screen_info) = screen_info else { return 0 };
            let view = self.viewed.0;
            screen_info.device_scale_factor = view.scale;
            screen_info.rect = Rect { x: 0, y: 0, width: view.width as i32, height: view.max_height as i32 };
            screen_info.available_rect = screen_info.rect.clone();
            1
        }

        // The image is captured over DevTools; frames are only drawn.
        fn on_paint(
            &self,
            _browser: Option<&mut Browser>,
            _type_: PaintElementType,
            _dirty_rects: Option<&[Rect]>,
            _buffer: *const u8,
            _width: ::std::os::raw::c_int,
            _height: ::std::os::raw::c_int,
        ) {
        }
    }
}

wrap_life_span_handler! {
    struct LifeSpanBuilder {
        serial: Serial,
    }

    impl LifeSpanHandler {
        fn on_before_popup(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _popup_id: ::std::os::raw::c_int,
            _target_url: Option<&CefString>,
            _target_frame_name: Option<&CefString>,
            _target_disposition: WindowOpenDisposition,
            _user_gesture: ::std::os::raw::c_int,
            _popup_features: Option<&PopupFeatures>,
            _window_info: Option<&mut WindowInfo>,
            _client: Option<&mut Option<Client>>,
            _settings: Option<&mut BrowserSettings>,
            _extra_info: Option<&mut Option<DictionaryValue>>,
            _no_javascript_access: Option<&mut ::std::os::raw::c_int>,
        ) -> ::std::os::raw::c_int {
            // A page opens no window.
            1
        }

        fn on_after_created(&self, browser: Option<&mut Browser>) {
            if let Some(browser) = browser {
                created(self.serial.0, browser.clone());
            }
        }

        fn on_before_close(&self, _browser: Option<&mut Browser>) {
            closed(self.serial.0);
        }
    }
}

wrap_load_handler! {
    struct LoadBuilder {
        serial: Serial,
    }

    impl LoadHandler {
        fn on_loading_state_change(
            &self,
            browser: Option<&mut Browser>,
            is_loading: ::std::os::raw::c_int,
            _can_go_back: ::std::os::raw::c_int,
            _can_go_forward: ::std::os::raw::c_int,
        ) {
            if is_loading != 0 {
                return;
            }
            let url = browser
                .and_then(|browser| browser.main_frame())
                .map(|frame| CefString::from(&frame.url()).to_string());
            if let Some(url) = url {
                loaded(self.serial.0, &url);
            }
        }

        fn on_load_error(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            error_code: Errorcode,
            _error_text: Option<&CefString>,
            _failed_url: Option<&CefString>,
        ) {
            // A refused subresource or frame is the policy at work; only the
            // page itself failing to load ends the snapshot.
            let main = frame.is_some_and(|frame| frame.is_main() == 1);
            if main && error_code != Errorcode::ABORTED {
                refuse(self.serial.0, "The page couldn't be loaded");
            }
        }
    }
}

/// The address a snapshot's page is at, for its request handlers.
#[derive(Clone)]
struct Page(Arc<str>);

wrap_resource_request_handler! {
    struct RefuseBuilder {
        page: Page,
    }

    impl ResourceRequestHandler {
        fn on_before_resource_load(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            request: Option<&mut cef::Request>,
            _callback: Option<&mut Callback>,
        ) -> ReturnValue {
            let url = request.map(|request| CefString::from(&request.url()).to_string()).unwrap_or_default();
            if policy::request_allowed(&url, &self.page.0) {
                ReturnValue::CONTINUE
            } else {
                ReturnValue::CANCEL
            }
        }
    }
}

wrap_request_handler! {
    struct RequestBuilder {
        serial: Serial,
        page: Page,
    }

    impl RequestHandler {
        fn on_before_browse(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            request: Option<&mut cef::Request>,
            _user_gesture: ::std::os::raw::c_int,
            _is_redirect: ::std::os::raw::c_int,
        ) -> ::std::os::raw::c_int {
            let main = frame.is_none_or(|frame| frame.is_main() == 1);
            let url = request.map(|request| CefString::from(&request.url()).to_string()).unwrap_or_default();
            let allowed = policy::navigation_allowed(&url, main, &self.page.0)
                || (main && url == BLANK && blank_allowed(self.serial.0));
            (!allowed).into()
        }

        fn resource_request_handler(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _request: Option<&mut cef::Request>,
            _is_navigation: ::std::os::raw::c_int,
            _is_download: ::std::os::raw::c_int,
            _request_initiator: Option<&CefString>,
            _disable_default_handling: Option<&mut ::std::os::raw::c_int>,
        ) -> Option<ResourceRequestHandler> {
            Some(RefuseBuilder::new(self.page.clone()))
        }

        fn on_render_process_terminated(
            &self,
            _browser: Option<&mut Browser>,
            _status: TerminationStatus,
            _error_code: ::std::os::raw::c_int,
            _error_string: Option<&CefString>,
        ) {
            fail(self.serial.0, "The page's process ended before it drew");
        }
    }
}

wrap_jsdialog_handler! {
    struct JsdialogBuilder {
        serial: Serial,
    }

    impl JsdialogHandler {
        fn on_jsdialog(
            &self,
            _browser: Option<&mut Browser>,
            _origin_url: Option<&CefString>,
            _dialog_type: JsdialogType,
            _message_text: Option<&CefString>,
            _default_prompt_text: Option<&CefString>,
            _callback: Option<&mut JsdialogCallback>,
            suppress_message: Option<&mut ::std::os::raw::c_int>,
        ) -> ::std::os::raw::c_int {
            if let Some(suppress) = suppress_message {
                *suppress = 1;
            }
            0
        }

        fn on_before_unload_dialog(
            &self,
            _browser: Option<&mut Browser>,
            _message_text: Option<&CefString>,
            _is_reload: ::std::os::raw::c_int,
            callback: Option<&mut JsdialogCallback>,
        ) -> ::std::os::raw::c_int {
            // A page can't hold its own closing.
            if let Some(callback) = callback {
                callback.cont(1, None);
            }
            1
        }
    }
}

wrap_dialog_handler! {
    struct DialogBuilder {
        serial: Serial,
    }

    impl DialogHandler {
        fn on_file_dialog(
            &self,
            _browser: Option<&mut Browser>,
            _mode: FileDialogMode,
            _title: Option<&CefString>,
            _default_file_path: Option<&CefString>,
            _accept_filters: Option<&mut CefStringList>,
            _accept_extensions: Option<&mut CefStringList>,
            _accept_descriptions: Option<&mut CefStringList>,
            callback: Option<&mut FileDialogCallback>,
        ) -> ::std::os::raw::c_int {
            if let Some(callback) = callback {
                callback.cancel();
            }
            1
        }
    }
}

wrap_permission_handler! {
    struct PermissionBuilder {
        serial: Serial,
    }

    impl PermissionHandler {
        fn on_request_media_access_permission(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _requesting_origin: Option<&CefString>,
            _requested_permissions: u32,
            callback: Option<&mut MediaAccessCallback>,
        ) -> ::std::os::raw::c_int {
            if let Some(callback) = callback {
                callback.cancel();
            }
            1
        }

        fn on_show_permission_prompt(
            &self,
            _browser: Option<&mut Browser>,
            _prompt_id: u64,
            _requesting_origin: Option<&CefString>,
            _requested_permissions: u32,
            callback: Option<&mut PermissionPromptCallback>,
        ) -> ::std::os::raw::c_int {
            if let Some(callback) = callback {
                callback.cont(PermissionRequestResult::DENY);
            }
            1
        }
    }
}

// No process message from a snapshot's renderer is heard: the pane host's
// clipboard bridge, which every renderer of this executable runs, speaks to
// a client that isn't here.
wrap_client! {
    struct ClientBuilder {
        render: RenderHandler,
        life_span: LifeSpanHandler,
        load: LoadHandler,
        request: RequestHandler,
        jsdialog: JsdialogHandler,
        dialog: DialogHandler,
        permission: PermissionHandler,
    }

    impl Client {
        fn render_handler(&self) -> Option<RenderHandler> { Some(self.render.clone()) }
        fn life_span_handler(&self) -> Option<LifeSpanHandler> { Some(self.life_span.clone()) }
        fn load_handler(&self) -> Option<LoadHandler> { Some(self.load.clone()) }
        fn request_handler(&self) -> Option<RequestHandler> { Some(self.request.clone()) }
        fn jsdialog_handler(&self) -> Option<JsdialogHandler> { Some(self.jsdialog.clone()) }
        fn dialog_handler(&self) -> Option<DialogHandler> { Some(self.dialog.clone()) }
        fn permission_handler(&self) -> Option<PermissionHandler> { Some(self.permission.clone()) }
    }
}

fn client(serial: u64, view: SnapshotView) -> Client {
    let page = Page(policy::page_url(serial).into());
    let serial = Serial(serial);
    ClientBuilder::new(
        RenderBuilder::new(Viewed(view)),
        LifeSpanBuilder::new(serial),
        LoadBuilder::new(serial),
        RequestBuilder::new(serial, page),
        JsdialogBuilder::new(serial),
        DialogBuilder::new(serial),
        PermissionBuilder::new(serial),
    )
}

/// Serves each page at its address, and nothing else, with its policy.
/// Runs on CEF's IO thread.
#[derive(Clone)]
struct Served {
    page: Option<Arc<[u8]>>,
    offset: Arc<AtomicUsize>,
}

wrap_resource_handler! {
    struct PageHandlerBuilder {
        served: Served,
    }

    impl ResourceHandler {
        fn open(
            &self,
            _request: Option<&mut cef::Request>,
            handle_request: Option<&mut ::std::os::raw::c_int>,
            _callback: Option<&mut Callback>,
        ) -> ::std::os::raw::c_int {
            if let Some(handle) = handle_request {
                *handle = 1;
            }
            // Handled at once: served if it is a page's address, cancelled
            // otherwise.
            self.served.page.is_some().into()
        }

        fn response_headers(
            &self,
            response: Option<&mut Response>,
            response_length: Option<&mut i64>,
            _redirect_url: Option<&mut CefString>,
        ) {
            let length = self.served.page.as_ref().map_or(0, |page| page.len());
            if let Some(response) = response {
                response.set_status(200);
                response.set_mime_type(Some(&CefString::from("text/html")));
                if let Some(charset) = self.served.page.as_deref().and_then(policy::charset) {
                    response.set_charset(Some(&CefString::from(charset)));
                }
                for (name, value) in [
                    ("Content-Security-Policy", policy::POLICY),
                    ("X-Content-Type-Options", "nosniff"),
                    ("Referrer-Policy", "no-referrer"),
                    ("Cache-Control", "no-store"),
                ] {
                    response.set_header_by_name(
                        Some(&CefString::from(name)),
                        Some(&CefString::from(value)),
                        1,
                    );
                }
            }
            if let Some(response_length) = response_length {
                *response_length = i64::try_from(length).unwrap_or(i64::MAX);
            }
        }

        fn read(
            &self,
            data_out: *mut u8,
            bytes_to_read: ::std::os::raw::c_int,
            bytes_read: Option<&mut ::std::os::raw::c_int>,
            _callback: Option<&mut ResourceReadCallback>,
        ) -> ::std::os::raw::c_int {
            let Some(page) = self.served.page.as_ref() else { return 0 };
            let offset = self.served.offset.load(Ordering::Relaxed).min(page.len());
            let count = usize::try_from(bytes_to_read).unwrap_or(0).min(page.len() - offset);
            if count == 0 || data_out.is_null() {
                if let Some(bytes_read) = bytes_read {
                    *bytes_read = 0;
                }
                return 0;
            }
            // SAFETY: CEF gives a buffer of `bytes_to_read` bytes, and
            // `count` is at most that.
            unsafe { std::ptr::copy_nonoverlapping(page[offset..].as_ptr(), data_out, count) };
            self.served.offset.store(offset + count, Ordering::Relaxed);
            if let Some(bytes_read) = bytes_read {
                *bytes_read = count as _;
            }
            1
        }
    }
}

wrap_scheme_handler_factory! {
    struct FactoryBuilder {}

    impl SchemeHandlerFactory {
        fn create(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _scheme_name: Option<&CefString>,
            request: Option<&mut cef::Request>,
        ) -> Option<ResourceHandler> {
            let url = request.map(|request| CefString::from(&request.url()).to_string()).unwrap_or_default();
            let page = pages(|pages| pages.get(&url).cloned());
            Some(PageHandlerBuilder::new(Served { page, offset: Arc::default() }))
        }
    }
}

/// Serves pages from their scheme in the host's one context, which lives in
/// memory. Called once, after CEF initializes.
pub fn start() -> Result<(), String> {
    let mut factory = FactoryBuilder::new();
    let registered = register_scheme_handler_factory(
        Some(&CefString::from(policy::SCHEME)),
        None,
        Some(&mut factory),
    );
    (registered == 1)
        .then_some(())
        .ok_or_else(|| "CEF could not serve pages to snapshot".to_owned())
}
