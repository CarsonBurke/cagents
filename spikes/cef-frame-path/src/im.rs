//! A scripted input method (zwp_input_method_v1) that KWin starts with
//! `--inputmethod`. On each activation it composes "にほ", then "にほん", then
//! commits "日本", which KWin forwards to the focused text-input-v3 client.

use std::io::Write as _;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use wayland_client::protocol::wl_registry;
use wayland_client::{event_created_child, Connection, Dispatch, QueueHandle};
use wayland_protocols::wp::input_method::zv1::client::{zwp_input_method_context_v1, zwp_input_method_v1};

static LOG: Mutex<Option<std::fs::File>> = Mutex::new(None);

fn log(line: String) {
    if let Some(f) = LOG.lock().unwrap().as_mut() {
        let _ = writeln!(f, "{} {line}", crate::wl::monotonic_ns() / 1_000_000);
    }
}

struct Im {
    serial: Arc<AtomicU32>,
    conn: Connection,
}

impl Dispatch<wl_registry::WlRegistry, ()> for Im {
    fn event(_: &mut Self, registry: &wl_registry::WlRegistry, e: wl_registry::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_registry::Event::Global { name, interface, .. } = e {
            if interface == "zwp_input_method_v1" {
                registry.bind::<zwp_input_method_v1::ZwpInputMethodV1, _, _>(name, 1, qh, ());
                log("bound zwp_input_method_v1".into());
            }
        }
    }
}

impl Dispatch<zwp_input_method_v1::ZwpInputMethodV1, ()> for Im {
    fn event(s: &mut Self, _: &zwp_input_method_v1::ZwpInputMethodV1, e: zwp_input_method_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match e {
            zwp_input_method_v1::Event::Activate { id } => {
                log("activate".into());
                let serial = s.serial.clone();
                let conn = s.conn.clone();
                std::thread::spawn(move || {
                    let step = |text: &str, commit: bool| {
                        let n = serial.load(Ordering::SeqCst);
                        if commit {
                            id.commit_string(n, text.into());
                        } else {
                            // Cursor at the end of the preedit, in bytes.
                            id.preedit_cursor(text.len() as i32);
                            id.preedit_styling(0, text.len() as u32, 5 /* text-input-v1 preedit_style.underline */);
                            id.preedit_string(n, text.into(), text.into());
                        }
                        let _ = conn.flush();
                        log(format!("{} {text:?} serial={n}", if commit { "commit" } else { "preedit" }));
                    };
                    std::thread::sleep(Duration::from_millis(400));
                    step("にほ", false);
                    std::thread::sleep(Duration::from_millis(400));
                    step("にほん", false);
                    std::thread::sleep(Duration::from_millis(400));
                    step("日本", true);
                });
            }
            zwp_input_method_v1::Event::Deactivate { .. } => log("deactivate".into()),
            _ => {}
        }
    }

    event_created_child!(Im, zwp_input_method_v1::ZwpInputMethodV1, [
        zwp_input_method_v1::EVT_ACTIVATE_OPCODE => (zwp_input_method_context_v1::ZwpInputMethodContextV1, ()),
    ]);
}

impl Dispatch<zwp_input_method_context_v1::ZwpInputMethodContextV1, ()> for Im {
    fn event(s: &mut Self, _: &zwp_input_method_context_v1::ZwpInputMethodContextV1, e: zwp_input_method_context_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        use zwp_input_method_context_v1::Event;
        match e {
            Event::CommitState { serial } => s.serial.store(serial, Ordering::SeqCst),
            Event::SurroundingText { text, cursor, anchor } => log(format!("surrounding {text:?} cursor={cursor} anchor={anchor}")),
            Event::ContentType { hint, purpose } => log(format!("content_type hint={hint} purpose={purpose}")),
            Event::Reset => log("reset".into()),
            Event::InvokeAction { button, index } => log(format!("invoke_action {button} {index}")),
            Event::PreferredLanguage { language } => log(format!("preferred_language {language}")),
            _ => {}
        }
    }
}

pub fn run() -> std::process::ExitCode {
    let path = format!("{}/im.log", std::env::var("HOME").unwrap_or_else(|_| "/tmp".into()));
    *LOG.lock().unwrap() = std::fs::File::create(path).ok();
    log("started".into());
    let conn = match Connection::connect_to_env() {
        Ok(c) => c,
        Err(e) => {
            log(format!("connect failed: {e}"));
            return 1.into();
        }
    };
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());
    let mut im = Im { serial: Arc::new(AtomicU32::new(0)), conn: conn.clone() };
    loop {
        if let Err(e) = queue.blocking_dispatch(&mut im) {
            log(format!("dispatch ended: {e}"));
            return 0.into();
        }
    }
}

/// The same script for compositors with zwp_input_method_v2 (niri, sway):
/// preedit "にほ", "にほん", then commit "日本" after each activation. A popup
/// surface asks the compositor for the text-input rectangle, which is where it
/// would place a candidate window.
pub mod v2 {
    use super::log;
    use std::os::fd::{AsFd, FromRawFd, OwnedFd};
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::Arc;
    use std::time::Duration;
    use wayland_client::protocol::{wl_buffer, wl_compositor, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface};
    use wayland_client::{delegate_noop, Connection, Dispatch, QueueHandle};
    use wayland_protocols_misc::zwp_input_method_v2::client::{
        zwp_input_method_manager_v2, zwp_input_method_v2, zwp_input_popup_surface_v2,
    };

    #[derive(Default)]
    struct Globals {
        manager: Option<zwp_input_method_manager_v2::ZwpInputMethodManagerV2>,
        seat: Option<wl_seat::WlSeat>,
        compositor: Option<wl_compositor::WlCompositor>,
        shm: Option<wl_shm::WlShm>,
    }

    struct Im {
        globals: Globals,
        conn: Connection,
        /// Number of `done` events so far: the serial `commit` must carry.
        done: Arc<AtomicU32>,
        activating: bool,
        active: Arc<AtomicBool>,
    }

    impl Dispatch<wl_registry::WlRegistry, ()> for Im {
        fn event(s: &mut Self, r: &wl_registry::WlRegistry, e: wl_registry::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
            if let wl_registry::Event::Global { name, interface, version } = e {
                match interface.as_str() {
                    "zwp_input_method_manager_v2" => s.globals.manager = Some(r.bind(name, 1, qh, ())),
                    "wl_seat" if s.globals.seat.is_none() => s.globals.seat = Some(r.bind(name, version.min(5), qh, ())),
                    "wl_compositor" => s.globals.compositor = Some(r.bind(name, version.min(4), qh, ())),
                    "wl_shm" => s.globals.shm = Some(r.bind(name, 1, qh, ())),
                    _ => {}
                }
            }
        }
    }

    impl Dispatch<zwp_input_method_v2::ZwpInputMethodV2, ()> for Im {
        fn event(s: &mut Self, im: &zwp_input_method_v2::ZwpInputMethodV2, e: zwp_input_method_v2::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
            use zwp_input_method_v2::Event;
            match e {
                Event::Activate => s.activating = true,
                Event::Deactivate => {
                    s.activating = false;
                    s.active.store(false, Ordering::SeqCst);
                    log("deactivate".into());
                }
                Event::SurroundingText { text, cursor, anchor } => log(format!("surrounding {text:?} cursor={cursor} anchor={anchor}")),
                Event::ContentType { hint, purpose } => log(format!("content_type hint={hint:?} purpose={purpose:?}")),
                Event::Unavailable => log("unavailable (another input method is bound)".into()),
                Event::Done => {
                    s.done.fetch_add(1, Ordering::SeqCst);
                    if std::mem::take(&mut s.activating) && !s.active.swap(true, Ordering::SeqCst) {
                        log("activate".into());
                        let (im, conn, done, active) = (im.clone(), s.conn.clone(), s.done.clone(), s.active.clone());
                        std::thread::spawn(move || {
                            let step = |text: &str, commit: bool| {
                                if !active.load(Ordering::SeqCst) {
                                    return;
                                }
                                if commit {
                                    im.commit_string(text.into());
                                } else {
                                    let end = text.len() as i32;
                                    im.set_preedit_string(text.into(), end, end);
                                }
                                let serial = done.load(Ordering::SeqCst);
                                im.commit(serial);
                                let _ = conn.flush();
                                log(format!("{} {text:?} serial={serial}", if commit { "commit" } else { "preedit" }));
                            };
                            std::thread::sleep(Duration::from_millis(400));
                            step("にほ", false);
                            std::thread::sleep(Duration::from_millis(400));
                            step("にほん", false);
                            std::thread::sleep(Duration::from_millis(400));
                            step("日本", true);
                        });
                    }
                }
                _ => {}
            }
        }
    }

    impl Dispatch<zwp_input_popup_surface_v2::ZwpInputPopupSurfaceV2, ()> for Im {
        fn event(_: &mut Self, _: &zwp_input_popup_surface_v2::ZwpInputPopupSurfaceV2, e: zwp_input_popup_surface_v2::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
            if let zwp_input_popup_surface_v2::Event::TextInputRectangle { x, y, width, height } = e {
                log(format!("popup text_input_rectangle ({x}, {y}, {width}, {height})"));
            }
        }
    }

    delegate_noop!(Im: ignore wl_seat::WlSeat);
    delegate_noop!(Im: ignore wl_shm::WlShm);
    delegate_noop!(Im: ignore wl_buffer::WlBuffer);
    delegate_noop!(Im: ignore wl_surface::WlSurface);
    delegate_noop!(Im: wl_compositor::WlCompositor);
    delegate_noop!(Im: wl_shm_pool::WlShmPool);
    delegate_noop!(Im: zwp_input_method_manager_v2::ZwpInputMethodManagerV2);

    pub fn run() -> std::process::ExitCode {
        let path = format!("{}/im.log", std::env::var("HOME").unwrap_or_else(|_| "/tmp".into()));
        *super::LOG.lock().unwrap() = std::fs::File::create(path).ok();
        log("started (input-method-v2)".into());
        let Ok(conn) = Connection::connect_to_env() else {
            log("connect failed".into());
            return 1.into();
        };
        let mut queue = conn.new_event_queue();
        let qh = queue.handle();
        conn.display().get_registry(&qh, ());
        let mut im = Im { globals: Globals::default(), conn: conn.clone(), done: Arc::default(), activating: false, active: Arc::default() };
        let _ = queue.roundtrip(&mut im);
        let (Some(manager), Some(seat)) = (im.globals.manager.clone(), im.globals.seat.clone()) else {
            log("no zwp_input_method_manager_v2 or wl_seat".into());
            return 1.into();
        };
        let method = manager.get_input_method(&seat, &qh, ());
        log("bound zwp_input_method_v2".into());
        // A small popup surface; the compositor reports the text-input rectangle to it.
        if let (Some(compositor), Some(shm)) = (im.globals.compositor.clone(), im.globals.shm.clone()) {
            let surface = compositor.create_surface(&qh, ());
            let _popup = method.get_input_popup_surface(&surface, &qh, ());
            let (w, h) = (64i32, 24i32);
            let size = (w * h * 4) as usize;
            let fd = unsafe {
                let fd = libc::memfd_create(c"spike-im-popup".as_ptr(), libc::MFD_CLOEXEC);
                libc::ftruncate(fd, size as i64);
                OwnedFd::from_raw_fd(fd)
            };
            let pool = shm.create_pool(fd.as_fd(), size as i32, &qh, ());
            let buffer = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Argb8888, &qh, ());
            surface.attach(Some(&buffer), 0, 0);
            surface.commit();
            std::mem::forget((_popup, surface, buffer, pool, fd));
        }
        let _keep = method;
        loop {
            if let Err(e) = queue.blocking_dispatch(&mut im) {
                log(format!("dispatch ended: {e}"));
                return 0.into();
            }
        }
    }
}
