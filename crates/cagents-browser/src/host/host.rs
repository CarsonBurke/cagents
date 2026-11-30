//! The panes and their browsers, owned by CEF's message loop thread.
//!
//! CEF calls back into this module synchronously from some of the calls it
//! makes, such as `was_resized` asking for the view's size, so no borrow of
//! the state is held across a call into CEF.

use std::{
    cell::RefCell,
    collections::HashMap,
    os::fd::{AsFd, OwnedFd},
    sync::{
        Arc, Mutex, OnceLock,
        mpsc::{self, Sender},
    },
};

use cagents_browser::{
    frames::{Frames, POOL_BUFFERS},
    protocol::{self as wire, Event, PaneId, Request},
    transport::Channel,
};
use cef::*;

use crate::{client, vk};

/// The CEF and Chromium versions, for the UI's diagnostics. The executable
/// links exactly the distribution these headers came from.
fn engine_version() -> String {
    let version = sys::CEF_VERSION
        .strip_suffix(b"\0")
        .unwrap_or(sys::CEF_VERSION);
    format!("CEF {}", String::from_utf8_lossy(version))
}

struct Pane {
    browser: Option<Browser>,
    size: wire::Size,
    scale: f32,
    hidden: bool,
    focused: bool,
    /// A navigation asked for before the browser existed.
    pending_url: Option<String>,
    closing: bool,
    frames: Frames,
    targets: Vec<vk::Target>,
    /// Its frames can't be shown; the UI was told once, with
    /// [`Event::Terminated`].
    stopped: bool,
    /// Frame copies that failed in a row.
    copy_failures: u8,
}

#[derive(Default)]
struct Host {
    display: Option<wire::Display>,
    /// Opened at the first frame; an error is reported once.
    blitter: Option<Result<vk::Blitter, String>>,
    panes: HashMap<PaneId, Pane>,
    /// The UI closed its end: close every browser, then quit the loop.
    quitting: bool,
}

thread_local! {
    static HOST: RefCell<Host> = RefCell::new(Host::default());
}

type Outbox = Option<Sender<(Event, Vec<OwnedFd>)>>;

static OUTBOX: OnceLock<Mutex<Outbox>> = OnceLock::new();

/// Starts the thread that writes events to the UI, in the order sent.
pub fn start(channel: Arc<Channel>) -> std::thread::JoinHandle<()> {
    let (sender, receiver) = mpsc::channel::<(Event, Vec<OwnedFd>)>();
    let _ = OUTBOX.set(Mutex::new(Some(sender)));
    std::thread::Builder::new()
        .name("cagents-browser-events".into())
        .spawn(move || {
            for (event, fds) in receiver {
                let borrowed: Vec<_> = fds.iter().map(AsFd::as_fd).collect();
                match channel.send(&event, &borrowed) {
                    Ok(()) => {}
                    // One message that doesn't fit is lost, not the channel.
                    Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => {
                        eprintln!("cagents-browser: dropped an event: {error}");
                    }
                    Err(error) => {
                        eprintln!("cagents-browser: could not send to the UI: {error}");
                        let _ = channel.shutdown();
                        break;
                    }
                }
            }
        })
        .expect("start the event writer")
}

pub fn send(event: Event, fds: Vec<OwnedFd>) {
    if let Some(Some(outbox)) = OUTBOX.get().map(|outbox| {
        outbox
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }) {
        let _ = outbox.send((event.bounded(), fds));
    }
}

/// Lets the writer send what was queued, then end.
pub fn finish(writer: std::thread::JoinHandle<()>) {
    if let Some(outbox) = OUTBOX.get() {
        outbox
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
    }
    let _ = writer.join();
}

/// Runs a request, or the end of the requests, on the message loop.
pub fn post(request: Option<Request>) {
    let mut task = client::task(request);
    post_task(ThreadId::UI, Some(&mut task));
}

/// Releases what the panes hold once the loop has stopped.
pub fn stop() {
    HOST.with(|host| {
        let mut host = host.borrow_mut();
        let panes: Vec<_> = host.panes.drain().collect();
        for (_, mut pane) in panes {
            release_targets(&mut host, &mut pane);
        }
        host.blitter = None;
    });
}

fn with_host<R>(f: impl FnOnce(&mut Host) -> R) -> R {
    HOST.with(|host| f(&mut host.borrow_mut()))
}

fn browser_host(pane: PaneId) -> Option<BrowserHost> {
    with_host(|host| host.panes.get(&pane)?.browser.as_ref()?.host())
}

fn browser(pane: PaneId) -> Option<Browser> {
    with_host(|host| host.panes.get(&pane)?.browser.clone())
}

/// Handles one request on the message loop. `None` is the UI closing its end.
pub fn handle(request: Option<Request>) {
    let Some(request) = request else {
        quit();
        return;
    };
    match request {
        Request::Hello { protocol, display } => {
            if protocol != wire::PROTOCOL_VERSION {
                // Every version answers Hello with Ready, so the UI can tell
                // which protocol this host speaks and say what to do.
                send(
                    Event::Ready {
                        protocol: wire::PROTOCOL_VERSION,
                        engine: engine_version(),
                    },
                    Vec::new(),
                );
                quit();
                return;
            }
            with_host(|host| host.display = Some(display));
            send(
                Event::Ready {
                    protocol: wire::PROTOCOL_VERSION,
                    engine: engine_version(),
                },
                Vec::new(),
            );
        }
        Request::Open {
            pane,
            url,
            size,
            scale,
            hidden,
            focused,
        } => open(pane, url, size, scale, hidden, focused),
        Request::Navigate { pane, url } => {
            let frame = browser(pane).and_then(|browser| browser.main_frame());
            match frame {
                Some(frame) => frame.load_url(Some(&CefString::from(url.as_str()))),
                None => with_host(|host| {
                    if let Some(state) = host.panes.get_mut(&pane) {
                        state.pending_url = Some(url);
                    }
                }),
            }
        }
        Request::Back { pane } => {
            if let Some(browser) = browser(pane) {
                browser.go_back();
            }
        }
        Request::Forward { pane } => {
            if let Some(browser) = browser(pane) {
                browser.go_forward();
            }
        }
        Request::Reload { pane } => {
            if let Some(browser) = browser(pane) {
                browser.reload();
            }
        }
        Request::Stop { pane } => {
            if let Some(browser) = browser(pane) {
                browser.stop_load();
            }
        }
        Request::Resize { pane, size, scale } => {
            let changed = with_host(|host| {
                let state = host.panes.get_mut(&pane)?;
                let scaled = state.scale != scale;
                let resized = state.size != size;
                state.size = size;
                state.scale = scale;
                Some((scaled, resized))
            });
            if let (Some((scaled, resized)), Some(browser)) = (changed, browser_host(pane)) {
                if scaled {
                    browser.notify_screen_info_changed();
                }
                if scaled || resized {
                    browser.was_resized();
                }
            }
        }
        Request::SetHidden { pane, hidden } => set_hidden(pane, hidden),
        Request::SetFocus { pane, focused } => {
            with_host(|host| {
                if let Some(state) = host.panes.get_mut(&pane) {
                    state.focused = focused;
                }
            });
            if let Some(browser) = browser_host(pane) {
                browser.set_focus(focused.into());
            }
        }
        Request::Released { pane, pool, index } => {
            let repaint = with_host(|host| {
                host.panes
                    .get_mut(&pane)
                    .is_some_and(|state| state.frames.release(pool, index as usize))
            });
            if repaint && let Some(browser) = browser_host(pane) {
                browser.invalidate(PaintElementType::VIEW);
            }
        }
        Request::Close { pane } => close(pane),
        Request::Ping { serial } => send(Event::Pong { serial }, Vec::new()),
    }
}

fn open(pane: PaneId, url: String, size: wire::Size, scale: f32, hidden: bool, focused: bool) {
    let fresh = with_host(|host| {
        if host.quitting || host.panes.contains_key(&pane) {
            return false;
        }
        host.panes.insert(
            pane,
            Pane {
                browser: None,
                size,
                scale,
                hidden,
                focused,
                pending_url: None,
                closing: false,
                frames: Frames::default(),
                targets: Vec::new(),
                stopped: false,
                copy_failures: 0,
            },
        );
        true
    });
    if !fresh {
        return;
    }
    let window = WindowInfo {
        windowless_rendering_enabled: 1,
        shared_texture_enabled: 1,
        ..Default::default()
    };
    let settings = BrowserSettings {
        windowless_frame_rate: 60,
        background_color: 0xffff_ffff,
        ..Default::default()
    };
    let mut client = client::client(pane);
    let created = browser_host_create_browser(
        Some(&window),
        Some(&mut client),
        Some(&CefString::from(url.as_str())),
        Some(&settings),
        None,
        None,
    );
    if created != 1 {
        with_host(|host| host.panes.remove(&pane));
        send(
            Event::Failed {
                pane: Some(pane),
                message: "CEF could not create the browser".into(),
            },
            Vec::new(),
        );
        send(Event::Closed { pane }, Vec::new());
    }
}

fn set_hidden(pane: PaneId, hidden: bool) {
    let retired = with_host(|host| {
        let mut state = host.panes.remove(&pane)?;
        state.hidden = hidden;
        // A hidden pane paints nothing, so its buffers would only hold
        // memory; it allocates new ones when it is shown.
        let retired = if hidden {
            release_targets(host, &mut state)
        } else {
            None
        };
        host.panes.insert(pane, state);
        Some(retired)
    });
    let Some(retired) = retired else { return };
    if let Some(pool) = retired {
        send(Event::PoolRetired { pane, pool }, Vec::new());
    }
    if let Some(browser) = browser_host(pane) {
        browser.was_hidden(hidden.into());
        if !hidden {
            browser.invalidate(PaintElementType::VIEW);
        }
    }
}

fn close(pane: PaneId) {
    let browser = with_host(|host| {
        let state = host.panes.get_mut(&pane)?;
        state.closing = true;
        state.browser.as_ref()?.host()
    });
    // A browser not created yet closes in on_after_created.
    if let Some(browser) = browser {
        browser.close_browser(1);
    }
}

fn quit() {
    let open: Vec<PaneId> = with_host(|host| {
        host.quitting = true;
        host.panes.keys().copied().collect()
    });
    if open.is_empty() {
        quit_message_loop();
        return;
    }
    for pane in open {
        close(pane);
    }
    // A browser that never finishes closing must not keep the host alive.
    let mut task = client::quit_task();
    post_delayed_task(ThreadId::UI, Some(&mut task), 3000);
}

/// Destroys a pane's buffers and returns the pool they formed.
fn release_targets(host: &mut Host, pane: &mut Pane) -> Option<u32> {
    let retired = pane.frames.retire();
    if let Some(Ok(blitter)) = host.blitter.as_mut() {
        for target in pane.targets.drain(..) {
            blitter.destroy_target(target);
        }
    }
    retired
}

// CEF callbacks, on the message loop.

/// The view's size in device-independent pixels. Rounding up makes CEF's
/// frames at least the pane's physical size; the UI crops the excess.
pub fn view_size(pane: PaneId) -> (i32, i32, f32) {
    with_host(|host| {
        host.panes.get(&pane).map_or((1, 1, 1.0), |state| {
            let scale = if state.scale.is_finite() && state.scale > 0.0 {
                state.scale
            } else {
                1.0
            };
            let dip = |extent: u32| ((extent.max(1) as f32 / scale).ceil() as i32).max(1);
            (dip(state.size.width), dip(state.size.height), scale)
        })
    })
}

pub fn created(pane: PaneId, created: Browser) {
    let (closing, url, hidden, focused) = with_host(|host| match host.panes.get_mut(&pane) {
        Some(state) => {
            state.browser = Some(created.clone());
            (
                state.closing,
                state.pending_url.take(),
                state.hidden,
                state.focused,
            )
        }
        None => (true, None, false, false),
    });
    let Some(browser) = created.host() else {
        return;
    };
    if closing {
        browser.close_browser(1);
        return;
    }
    if hidden {
        browser.was_hidden(1);
    }
    if focused {
        browser.set_focus(1);
    }
    if let (Some(url), Some(frame)) = (url, created.main_frame()) {
        frame.load_url(Some(&CefString::from(url.as_str())));
    }
}

pub fn closed(pane: PaneId) {
    let (last, retired) = with_host(|host| {
        let retired = host
            .panes
            .remove(&pane)
            .and_then(|mut state| release_targets(host, &mut state));
        (host.quitting && host.panes.is_empty(), retired)
    });
    if let Some(pool) = retired {
        send(Event::PoolRetired { pane, pool }, Vec::new());
    }
    send(Event::Closed { pane }, Vec::new());
    if last {
        quit_message_loop();
    }
}

/// Copies a painted frame into a free buffer of the pane's pool and tells
/// the UI to present it.
pub fn painted(pane: PaneId, dirty: &[Rect], info: &AcceleratedPaintInfo) {
    let coded = wire::Size::new(
        info.extra.coded_size.width.max(0) as u32,
        info.extra.coded_size.height.max(0) as u32,
    );
    if coded.width == 0 || coded.height == 0 {
        return;
    }
    let dirty: Vec<wire::Rect> = dirty
        .iter()
        .map(|rect| wire::Rect {
            x: rect.x.max(0) as u32,
            y: rect.y.max(0) as u32,
            width: rect.width.max(0) as u32,
            height: rect.height.max(0) as u32,
        })
        .collect();
    let plane_count = (info.plane_count.max(0) as usize).min(info.planes.len());
    let planes: Vec<(u64, u32)> = info.planes[..plane_count]
        .iter()
        .map(|plane| (plane.offset, plane.stride))
        .collect();
    if planes.is_empty() || info.planes[0].fd < 0 {
        return;
    }
    // SAFETY: CEF keeps the descriptor open for the length of the callback.
    let fd = unsafe { std::os::fd::BorrowedFd::borrow_raw(info.planes[0].fd) };
    let source = vk::Source {
        fd,
        planes: &planes,
        modifier: info.modifier,
        width: coded.width,
        height: coded.height,
    };

    let mut outgoing = Vec::new();
    with_host(|host| {
        let Some(mut state) = host.panes.remove(&pane) else {
            return;
        };
        if !state.hidden && !state.closing && !state.stopped {
            paint(
                host,
                pane,
                &mut state,
                coded,
                &dirty,
                &source,
                &mut outgoing,
            );
        }
        host.panes.insert(pane, state);
    });
    for (event, fds) in outgoing {
        send(event, fds);
    }
}

fn paint(
    host: &mut Host,
    pane: PaneId,
    state: &mut Pane,
    coded: wire::Size,
    dirty: &[wire::Rect],
    source: &vk::Source<'_>,
    outgoing: &mut Vec<(Event, Vec<OwnedFd>)>,
) {
    let Some(display) = host.display.as_ref() else {
        return;
    };
    let blitter = host.blitter.get_or_insert_with(|| {
        let opened = vk::Blitter::new(display.main_device);
        match &opened {
            Ok(blitter) => eprintln!("cagents-browser: copying frames on {}", blitter.name),
            Err(message) => eprintln!("cagents-browser: can't copy frames: {message}"),
        }
        opened
    });
    let blitter = match blitter {
        Ok(blitter) => blitter,
        Err(message) => {
            let reason =
                format!("The browser can't copy its frames on this computer's GPU: {message}");
            give_up(pane, state, reason, outgoing);
            return;
        }
    };

    if let Some(size) = state.frames.needs_pool(coded) {
        let compositor: Vec<u64> = display
            .formats
            .iter()
            .filter(|format| format.fourcc == wire::DRM_FORMAT_ARGB8888)
            .map(|format| format.modifier)
            .collect();
        let modifiers = blitter.shared_modifiers(&compositor);
        let mut targets = Vec::with_capacity(POOL_BUFFERS);
        for _ in 0..POOL_BUFFERS {
            match blitter.create_target(size.width, size.height, &modifiers) {
                Ok(target) => targets.push(target),
                Err(message) => {
                    for target in targets {
                        blitter.destroy_target(target);
                    }
                    give_up(
                        pane,
                        state,
                        format!("The browser couldn't allocate frame buffers: {message}"),
                        outgoing,
                    );
                    return;
                }
            }
        }
        for target in state.targets.drain(..) {
            blitter.destroy_target(target);
        }
        blitter.forget_imports();
        let (pool, retired) = state.frames.replace_pool(size);
        if let Some(retired) = retired {
            outgoing.push((
                Event::PoolRetired {
                    pane,
                    pool: retired,
                },
                Vec::new(),
            ));
        }
        for (index, target) in targets.iter().enumerate() {
            let fds: Result<Vec<OwnedFd>, _> = target
                .planes
                .iter()
                .map(|_| target.fd.try_clone())
                .collect();
            let Ok(fds) = fds else {
                give_up(
                    pane,
                    state,
                    "The browser couldn't share its frame buffers with cagents.".into(),
                    outgoing,
                );
                return;
            };
            outgoing.push((
                Event::Buffer {
                    pane,
                    pool,
                    index: index as u32,
                    size,
                    fourcc: wire::DRM_FORMAT_ARGB8888,
                    modifier: target.modifier,
                    planes: target.planes.clone(),
                },
                fds,
            ));
        }
        state.targets = targets;
    }

    let Some(copy) = state.frames.paint(coded, dirty) else {
        return;
    };
    let Some(pool) = state.frames.generation() else {
        return;
    };
    match blitter.copy(source, &mut state.targets[copy.index], &copy.regions) {
        Ok(()) => {
            state.copy_failures = 0;
            outgoing.push((
                Event::Frame {
                    pane,
                    pool,
                    index: copy.index as u32,
                    content: coded,
                    damage: copy.damage,
                },
                Vec::new(),
            ));
        }
        Err(message) => {
            state.frames.abandon(copy.index, copy.damage);
            state.copy_failures = state.copy_failures.saturating_add(1);
            // One failed copy may be a passing hiccup; a stalled GPU or
            // copies that keep failing won't recover.
            if blitter.stalled() || state.copy_failures >= MAX_COPY_FAILURES {
                give_up(
                    pane,
                    state,
                    format!("The browser stopped copying its frames: {message}"),
                    outgoing,
                );
            } else {
                outgoing.push((
                    Event::Failed {
                        pane: Some(pane),
                        message,
                    },
                    Vec::new(),
                ));
            }
        }
    }
}

/// Frame copies that may fail in a row before the pane stops.
const MAX_COPY_FAILURES: u8 = 3;

/// Tells the UI, once, that the pane's frames can't be shown, and paints it
/// no more.
fn give_up(
    pane: PaneId,
    state: &mut Pane,
    reason: String,
    outgoing: &mut Vec<(Event, Vec<OwnedFd>)>,
) {
    if !std::mem::replace(&mut state.stopped, true) {
        eprintln!("cagents-browser: {reason}");
        outgoing.push((Event::Terminated { pane, reason }, Vec::new()));
    }
}
