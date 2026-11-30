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
