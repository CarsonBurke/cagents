//! Spike item 2: pointer, wheel and keyboard through `send_*`, IME through
//! text-input-v3 and `ime_*`, the clipboard, and drag and drop, all under OSR
//! on Wayland. `SPIKE_MODE=input` runs `run_script` against pages/input.html;
//! the page logs DOM events as `SPIKE_EV` console lines and this module logs
//! what the host did as `SPIKE_HOST` lines, into one ordered log.
//!
//! The host here plays the part iced plays in the product: it receives
//! Wayland input and translates it. Pointer and key events are synthesized
//! in-process in the form iced delivers them (logical position, evdev
//! scancode, key text, modifiers), since that translation is what the
//! integration has to get right; the Wayland text-input-v3, data-device and
//! input-method paths are real.

use crate::wl;
use cef::*;
use std::io::Read as _;
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use wayland_client::protocol::{wl_data_device, wl_data_device_manager};
use wayland_client::{Connection, QueueHandle};
use wayland_protocols::wp::text_input::zv3::client::zwp_text_input_v3;

static START: OnceLock<Instant> = OnceLock::new();

fn ms() -> u128 {
    START.get_or_init(Instant::now).elapsed().as_millis()
}

/// Screenshot of the compositor output: spectacle under KWin, or the command
/// in SPIKE_SNAP_CMD (e.g. `grim`), with the path appended.
pub fn snapshot(path: &str) {
    let cmd = std::env::var("SPIKE_SNAP_CMD").unwrap_or_else(|_| "spectacle -b -n -f -o".into());
    let mut words = cmd.split_whitespace();
    let Some(program) = words.next() else { return };
    let _ = std::process::Command::new(program).args(words).arg(path).status();
}

pub fn host_log(line: String) {
    crate::CONSOLE.lock().unwrap().push(format!("SPIKE_HOST {} {line}", ms()));
}

pub struct WlInput {
    pub conn: Connection,
    pub qh: QueueHandle<wl::State>,
    pub shared: Arc<Mutex<wl::Shared>>,
    pub data_device_manager: Option<wl_data_device_manager::WlDataDeviceManager>,
    pub data_device: Option<wl_data_device::WlDataDevice>,
    pub text_input: Option<zwp_text_input_v3::ZwpTextInputV3>,
    /// Logical (surface) pixels per CEF DIP. 1 when CEF's device scale
    /// factor matches the compositor's scale.
    pub logical_per_dip: f64,
}
unsafe impl Send for WlInput {}
unsafe impl Sync for WlInput {}
pub static WL: OnceLock<WlInput> = OnceLock::new();
static TEXT_INPUT_ENABLED: AtomicBool = AtomicBool::new(false);

// ---------------------------------------------------------------- UI thread

type Job = Box<dyn FnOnce(&Browser, &BrowserHost) + Send>;

#[derive(Clone)]
struct JobCell(Arc<Mutex<Option<Job>>>);

wrap_task! {
    struct JobTask {
        job: JobCell,
    }

    impl Task {
        fn execute(&self) {
            let Some(job) = self.job.0.lock().unwrap().take() else { return };
            let guard = crate::BROWSER.lock().unwrap();
            let Some(browser) = guard.as_ref() else { return };
            let browser = browser.0.clone();
            drop(guard);
            if let Some(host) = browser.host() {
                job(&browser, &host);
            }
        }
    }
}

/// Runs `f` on CEF's UI thread and waits for it.
fn ui(f: impl FnOnce(&Browser, &BrowserHost) + Send + 'static) {
    let (tx, rx) = std::sync::mpsc::channel();
    let job: Job = Box::new(move |b, h| {
        f(b, h);
        let _ = tx.send(());
    });
    let mut task = JobTask::new(JobCell(Arc::new(Mutex::new(Some(job)))));
    post_task(ThreadId::UI, Some(&mut task));
    let _ = rx.recv_timeout(Duration::from_secs(5));
}

/// Posts `f` to CEF's UI thread without waiting (for Wayland callbacks).
fn ui_post(f: impl FnOnce(&Browser, &BrowserHost) + Send + 'static) {
    let mut task = JobTask::new(JobCell(Arc::new(Mutex::new(Some(Box::new(f) as Job)))));
    post_task(ThreadId::UI, Some(&mut task));
}

fn js(code: &str) {
    let code = code.to_string();
    ui(move |b, _| {
        if let Some(frame) = b.main_frame() {
            frame.execute_java_script(Some(&code.as_str().into()), None, 0);
        }
    });
}

fn state(label: &str) {
    js(&format!("spikeState({label:?})"));
    pause(250);
}

fn pause(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

// ---------------------------------------------------------------- pointer

const LEFT_FLAG: u32 = 1 << 4;
const RIGHT_FLAG: u32 = 1 << 6;
const SHIFT_FLAG: u32 = 1 << 1;
const CTRL_FLAG: u32 = 1 << 2;

fn mouse(x: i32, y: i32, modifiers: u32) -> MouseEvent {
    MouseEvent { x, y, modifiers }
}

fn move_to(x: i32, y: i32, modifiers: u32) {
    ui(move |_, h| h.send_mouse_move_event(Some(&mouse(x, y, modifiers)), 0));
}

/// A path of moves, as a pointer would produce.
fn glide(from: (i32, i32), to: (i32, i32), steps: i32, modifiers: u32) {
    for i in 1..=steps {
        let x = from.0 + (to.0 - from.0) * i / steps;
        let y = from.1 + (to.1 - from.1) * i / steps;
        move_to(x, y, modifiers);
        pause(16);
    }
}

fn click(x: i32, y: i32, button: MouseButtonType, flag: u32, count: i32) {
    ui(move |_, h| {
        h.send_mouse_click_event(Some(&mouse(x, y, 0)), button, 0, count);
        h.send_mouse_click_event(Some(&mouse(x, y, flag)), button, 1, count);
    });
}

// ---------------------------------------------------------------- keyboard

/// One key as iced/winit reports it: the evdev scancode of the physical key,
/// the Windows virtual key code Chromium expects (from the logical key,
/// falling back to the US-layout key for the scancode), and the text.
#[derive(Clone, Copy)]
struct Key {
    evdev: u32,
    vkey: i32,
    text: Option<char>,
}

const KEY_H: Key = Key { evdev: 35, vkey: 0x48, text: Some('h') };
const KEY_I: Key = Key { evdev: 23, vkey: 0x49, text: Some('i') };
const KEY_1: Key = Key { evdev: 2, vkey: 0x31, text: Some('1') };
const KEY_A: Key = Key { evdev: 30, vkey: 0x41, text: Some('a') };
const KEY_C: Key = Key { evdev: 46, vkey: 0x43, text: Some('c') };
const KEY_V: Key = Key { evdev: 47, vkey: 0x56, text: Some('v') };
const KEY_ENTER: Key = Key { evdev: 28, vkey: 0x0D, text: Some('\r') };
const KEY_BACKSPACE: Key = Key { evdev: 14, vkey: 0x08, text: Some('\u{8}') };
const KEY_LEFT: Key = Key { evdev: 105, vkey: 0x25, text: None };
const KEY_SHIFT: Key = Key { evdev: 42, vkey: 0x10, text: None };
const KEY_CTRL: Key = Key { evdev: 29, vkey: 0x11, text: None };

fn key_event(type_: KeyEventType, key: Key, character: u16, unmodified: u16, modifiers: u32) -> KeyEvent {
    KeyEvent {
        type_,
        modifiers,
        windows_key_code: key.vkey,
        // XKB keycode, from which Chromium derives KeyboardEvent.code.
        native_key_code: key.evdev as i32 + 8,
        is_system_key: 0,
        character,
        unmodified_character: unmodified,
        focus_on_editable_field: 0,
        ..Default::default()
    }
}

/// RAWKEYDOWN, CHAR (when the key produces text) and KEYUP, the sequence
/// cefclient's Linux OSR sample sends. With Ctrl, the character is the
/// control character, as GTK/X11 would report it.
fn tap(key: Key, modifiers: u32) {
    ui(move |_, h| {
        let unmodified = key.text.map(|c| c as u32 as u16).unwrap_or(0);
        let mut character = unmodified;
        if let Some(c) = key.text {
            if modifiers & SHIFT_FLAG != 0 {
                character = c.to_ascii_uppercase() as u32 as u16;
            }
            if modifiers & CTRL_FLAG != 0 && c.is_ascii_alphabetic() {
                character = (c.to_ascii_lowercase() as u16) - ('a' as u16) + 1;
            }
        }
        h.send_key_event(Some(&key_event(KeyEventType::RAWKEYDOWN, key, character, unmodified, modifiers)));
        if key.text.is_some() {
            h.send_key_event(Some(&key_event(KeyEventType::CHAR, key, character, unmodified, modifiers)));
        }
        h.send_key_event(Some(&key_event(KeyEventType::KEYUP, key, character, unmodified, modifiers)));
    });
    pause(30);
}

fn chord(modifier: Key, flag: u32, key: Key) {
    ui(move |_, h| h.send_key_event(Some(&key_event(KeyEventType::RAWKEYDOWN, modifier, 0, 0, flag))));
    tap(key, flag);
    ui(move |_, h| h.send_key_event(Some(&key_event(KeyEventType::KEYUP, modifier, 0, 0, 0))));
    pause(30);
}

/// A key whose text came from the keymap or compose (é from a dead key,
/// ф from a Russian layout): the text differs from the US key.
fn tap_text(evdev: u32, vkey: i32, text: char) {
    tap(Key { evdev, vkey, text: Some(text) }, 0);
}

// ---------------------------------------------------------------- IME

fn utf16_len(s: &str) -> u32 {
    s.encode_utf16().count() as u32
}

/// Byte offset in `s` to a UTF-16 offset (text-input-v3 cursors are bytes,
/// CEF ranges are UTF-16 code units).
fn byte_to_utf16(s: &str, byte: i32) -> u32 {
    if byte < 0 {
        return utf16_len(s);
    }
    let byte = (byte as usize).min(s.len());
    s.get(..byte).map(utf16_len).unwrap_or_else(|| utf16_len(s))
}

const INVALID_RANGE: Range = Range { from: u32::MAX, to: u32::MAX };

fn set_composition(h: &BrowserHost, text: &str, cursor: u32) {
    let underline = CompositionUnderline {
        range: Range { from: 0, to: utf16_len(text) },
        color: 0xff00_0000,
        background_color: 0,
        thick: 0,
        style: CompositionUnderlineStyle::SOLID,
        ..Default::default()
    };
    h.ime_set_composition(
        Some(&text.into()),
        Some(&[underline]),
        Some(&INVALID_RANGE),
        Some(&Range { from: cursor, to: cursor }),
    );
}

/// text-input-v3 `done` from the compositor, applied in the protocol's order.
pub fn on_text_input(done: wl::TextInputDone) {
    ui_post(move |_, h| {
        if let Some((before, after)) = done.delete {
            // CEF has no delete-surrounding call; a replacement range on the
            // next commit would be the way. Not exercised by this IM.
            host_log(format!("ime: delete_surrounding {before}/{after} not mapped"));
        }
        if let Some(text) = &done.commit {
            h.ime_commit_text(Some(&text.as_str().into()), Some(&INVALID_RANGE), 0);
            host_log(format!("ime: commit {text:?} -> ime_commit_text"));
        }
        match &done.preedit {
            Some((text, begin, end)) => {
                let cursor = byte_to_utf16(text, *end);
                set_composition(h, text, cursor);
                host_log(format!(
                    "ime: preedit {text:?} bytes {begin}..{end} -> ime_set_composition cursor(utf16)={cursor}"
                ));
            }
            None if done.commit.is_none() => {
                h.ime_cancel_composition();
                host_log("ime: empty preedit -> ime_cancel_composition".into());
            }
            None => {}
        }
    });
}

/// CEF reports the composition's character bounds in view (DIP)
/// coordinates; text-input-v3 wants the cursor rectangle in surface-local
/// logical coordinates. The child surface sits at the parent's origin here;
/// the product must add the browser pane's offset within the window.
pub fn on_composition_range(range: Option<&Range>, bounds: &[Rect]) {
    let r = range.map(|r| (r.from, r.to));
    let caret = bounds.last().map(|b| (b.x + b.width, b.y, 1, b.height));
    host_log(format!(
        "cef: on_ime_composition_range_changed range={r:?} n={} first={:?} caret_dip={caret:?}",
        bounds.len(),
        bounds.first().map(|b| (b.x, b.y, b.width, b.height))
    ));
    let (Some(wl), Some((x, y, w, h))) = (WL.get(), caret) else { return };
    if !TEXT_INPUT_ENABLED.load(Ordering::SeqCst) {
        return;
    }
    if let Some(ti) = &wl.text_input {
        let s = wl.logical_per_dip;
        let rect = (
            (x as f64 * s).round() as i32,
            (y as f64 * s).round() as i32,
            ((w as f64 * s).round() as i32).max(1),
            (h as f64 * s).round() as i32,
        );
        ti.set_cursor_rectangle(rect.0, rect.1, rect.2, rect.3);
        ti.commit();
        let _ = wl.conn.flush();
        host_log(format!("text_input_v3.set_cursor_rectangle {rect:?} (logical)"));
    }
}

fn text_input_enable(rect_dip: (i32, i32, i32, i32)) {
    let Some(wl) = WL.get() else { return };
    let Some(ti) = &wl.text_input else {
        host_log("no zwp_text_input_v3".into());
        return;
    };
    let s = wl.logical_per_dip;
    TEXT_INPUT_ENABLED.store(true, Ordering::SeqCst);
    ti.enable();
    ti.set_content_type(zwp_text_input_v3::ContentHint::None, zwp_text_input_v3::ContentPurpose::Normal);
    ti.set_cursor_rectangle(
        (rect_dip.0 as f64 * s) as i32,
        (rect_dip.1 as f64 * s) as i32,
        (rect_dip.2 as f64 * s) as i32,
        (rect_dip.3 as f64 * s) as i32,
    );
    ti.commit();
    let _ = wl.conn.flush();
    let entered = wl.shared.lock().unwrap().text_input_entered;
    host_log(format!("text_input_v3.enable+commit (entered={entered})"));
}

fn text_input_disable() {
    let Some(wl) = WL.get() else { return };
    if let Some(ti) = &wl.text_input {
        TEXT_INPUT_ENABLED.store(false, Ordering::SeqCst);
        ti.disable();
        ti.commit();
        let _ = wl.conn.flush();
        host_log("text_input_v3.disable+commit".into());
    }
}

// ---------------------------------------------------------------- clipboard

/// What the page's `spikeSelection()` reported (the copy proxy's source).
pub static PAGE_SELECTION: Mutex<Option<String>> = Mutex::new(None);

fn set_app_selection(text: &str) {
    let Some(wl) = WL.get() else { return };
    let (Some(ddm), Some(device)) = (&wl.data_device_manager, &wl.data_device) else {
        host_log("no data device".into());
        return;
    };
    let serial = wl.shared.lock().unwrap().keyboard_serial;
    let Some(serial) = serial else {
        host_log("set_selection: no keyboard serial (no focus)".into());
        return;
    };
    let source = ddm.create_data_source(&wl.qh, Arc::new(text.to_string()));
    for mime in ["text/plain;charset=utf-8", "text/plain", "UTF8_STRING", "TEXT", "STRING"] {
        source.offer(mime.into());
    }
    device.set_selection(Some(&source), serial);
    let _ = wl.conn.flush();
    host_log(format!("wl_data_device.set_selection {text:?} serial={serial}"));
}

/// Reads the current selection through our own data device, as the app's
/// paste would.
fn read_app_selection(label: &str) -> Option<String> {
    let wl = WL.get()?;
    let selection = wl.shared.lock().unwrap().selection.clone();
    let Some((offer, mimes)) = selection else {
        host_log(format!("{label}: no selection offer"));
        return None;
    };
    let mime = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"]
        .into_iter()
        .find(|m| mimes.iter().any(|x| x == m))
        .map(String::from)
        .or_else(|| mimes.first().cloned())?;
    let mut fds = [0; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return None;
    }
    let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    offer.receive(mime.clone(), write.as_fd());
    let _ = wl.conn.flush();
    drop(write);
    let mut file = std::fs::File::from(read);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut out = String::new();
        let _ = file.read_to_string(&mut out);
        let _ = tx.send(out);
    });
    let text = rx.recv_timeout(Duration::from_millis(1500)).ok();
    host_log(format!("{label}: read selection ({mime}) -> {text:?} (offer mimes {mimes:?})"));
    text
}

fn wl_paste(label: &str) {
    let out = std::process::Command::new("timeout")
        .args(["3", "wl-paste", "--no-newline", "--type", "text/plain"])
        .output();
    match out {
        Ok(o) => host_log(format!(
            "{label}: wl-paste status={:?} stdout={:?} stderr={:?}",
            o.status.code(),
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr).trim()
        )),
        Err(e) => host_log(format!("{label}: wl-paste failed to run: {e}")),
    }
}

// ---------------------------------------------------------------- drag and drop

pub struct HeldDrag(pub DragData, pub u32);
unsafe impl Send for HeldDrag {}
pub static DRAG: Mutex<Option<HeldDrag>> = Mutex::new(None);
pub static DRAG_OPERATION: Mutex<u32> = Mutex::new(0);

pub fn describe_drag(data: &DragData) -> String {
    let s = |v: CefStringUserfree| CefString::from(&v).to_string();
    format!(
        "is_link={} link_url={:?} is_fragment={} fragment_text={:?} fragment_html_len={} is_file={}",
        data.is_link(),
        s(data.link_url()),
        data.is_fragment(),
        s(data.fragment_text()),
        s(data.fragment_html()).len(),
        data.is_file()
    )
}

fn ops(mask: u32) -> DragOperationsMask {
    DragOperationsMask::from(sys::cef_drag_operations_mask_t(mask))
}

/// Feeds a drag back into the same browser as its drop target, the way
/// cefclient's OSR samples run an in-page drag while the platform drag loop
/// is the app's.
fn run_drag(path: &[(i32, i32)], drop_at: (i32, i32)) {
    let held = DRAG.lock().unwrap().take();
    let Some(HeldDrag(data, allowed)) = held else {
        host_log("dnd: no start_dragging received".into());
        return;
    };
    let data = Arc::new(Mutex::new(Some(HeldDrag(data, allowed))));
    let first = path[0];
    {
        let data = data.clone();
        ui(move |_, h| {
            let mut guard = data.lock().unwrap();
            let held = guard.as_mut().unwrap();
            h.drag_target_drag_enter(Some(&mut held.0), Some(&mouse(first.0, first.1, LEFT_FLAG)), ops(held.1));
        });
    }
    for &(x, y) in path {
        ui(move |_, h| h.drag_target_drag_over(Some(&mouse(x, y, LEFT_FLAG)), ops(allowed)));
        pause(16);
    }
    let op = *DRAG_OPERATION.lock().unwrap();
    ui(move |_, h| {
        h.drag_target_drop(Some(&mouse(drop_at.0, drop_at.1, 0)));
        h.drag_source_ended_at(drop_at.0, drop_at.1, ops(op));
        h.drag_source_system_drag_ended();
    });
    host_log(format!("dnd: drop at {drop_at:?} with operation {op:#x}"));
    drop(data);
}

fn external_drop(text: &str, at: (i32, i32)) {
    let text = text.to_string();
    ui(move |_, h| {
        let Some(mut data) = drag_data_create() else { return };
        data.set_fragment_text(Some(&text.as_str().into()));
        let every = 0xffff;
        let event = mouse(at.0, at.1, 0);
        h.drag_target_drag_enter(Some(&mut data), Some(&event), ops(every));
        h.drag_target_drag_over(Some(&event), ops(every));
        h.drag_target_drop(Some(&event));
        host_log(format!("dnd: external drop {text:?} at {at:?}"));
    });
}

// ---------------------------------------------------------------- script

/// Element geometry from pages/input.html (CSS px = DIP).
const TA: (i32, i32) = (290, 100);
const INP: (i32, i32) = (290, 220);
const LINK: (i32, i32) = (640, 52);
const WORD: (i32, i32) = (62, 292);
const DRAG_FROM: (i32, i32) = (120, 400);
const DROP_AT: (i32, i32) = (520, 440);

pub fn run_script(snap: Option<String>) {
    START.get_or_init(Instant::now);
    if let Some(wl) = WL.get() {
        let s = wl.shared.lock().unwrap();
        host_log(format!(
            "wayland: keyboard_focus={} serial={:?} configured={:?} text_input={} data_device={} globals={:?}",
            s.keyboard_focus,
            s.keyboard_serial,
            s.configured_size,
            wl.text_input.is_some(),
            wl.data_device.is_some(),
            s.globals
        ));
    }
    ui(|_, h| h.set_focus(1));
    state("initial");
    if std::env::var("SPIKE_DSF").is_ok_and(|v| v != "1") {
        // Does CEF pick up a non-1 scale only after being told the screen changed?
        host_log("== notify_screen_info_changed + was_resized".into());
        ui(|_, h| {
            h.notify_screen_info_changed();
            h.was_resized();
        });
        pause(600);
        state("renotified");
    }

    // Pointer: hover, click to focus, cursor shapes.
    host_log("== pointer".into());
    glide((10, 10), TA, 8, 0);
    click(TA.0, TA.1, MouseButtonType::LEFT, LEFT_FLAG, 1);
    pause(100);
    glide(TA, LINK, 6, 0);
    pause(100);
    glide(LINK, TA, 6, 0);
    state("pointer");

    // Keyboard into the focused textarea.
    host_log("== keyboard".into());
    chord(KEY_SHIFT, SHIFT_FLAG, KEY_H);
    tap(KEY_I, 0);
    tap(KEY_1, 0);
    tap(KEY_ENTER, 0);
    tap(KEY_BACKSPACE, 0);
    tap(KEY_LEFT, 0);
    tap_text(18, 0x45, 'é');
    tap_text(30, 0x41, 'ф');
    state("keyboard");

    // Synthetic composition straight into CEF (no compositor involved).
    host_log("== ime (direct)".into());
    js("ta.value=''");
    click(TA.0, TA.1, MouseButtonType::LEFT, LEFT_FLAG, 1);
    ui(|_, h| set_composition(h, "にほ", 2));
    pause(150);
    ui(|_, h| set_composition(h, "にほん", 3));
    pause(150);
    ui(|_, h| h.ime_commit_text(Some(&"日本".into()), Some(&INVALID_RANGE), 0));
    state("ime-direct");

    // Real composition: KWin's input method -> text-input-v3 -> ime_*.
    host_log("== ime (text-input-v3)".into());
    click(INP.0, INP.1, MouseButtonType::LEFT, LEFT_FLAG, 1);
    pause(100);
    text_input_enable((40, 200, 1, 40));
    if let Some(path) = &snap {
        let path = path.clone();
        std::thread::spawn(move || {
            pause(1000);
            snapshot(&path);
        });
    }
    pause(2500);
    text_input_disable();
    state("ime-wayland");

    // Clipboard, native: does CEF's own copy reach the compositor?
    host_log("== clipboard (native)".into());
    click(TA.0, TA.1, MouseButtonType::LEFT, LEFT_FLAG, 1);
    chord(KEY_CTRL, CTRL_FLAG, KEY_A);
    chord(KEY_CTRL, CTRL_FLAG, KEY_C);
    pause(300);
    read_app_selection("after ctrl+c");
    wl_paste("after ctrl+c");
    js("selectText()");
    ui(|b, _| {
        if let Some(f) = b.main_frame() {
            f.copy();
        }
    });
    pause(300);
    read_app_selection("after frame.copy");

    // Clipboard, proxy: the page's selection, published by the app.
    host_log("== clipboard (proxy copy)".into());
    *PAGE_SELECTION.lock().unwrap() = None;
    js("spikeSelection()");
    pause(200);
    let selected = PAGE_SELECTION.lock().unwrap().clone().unwrap_or_default();
    set_app_selection(&selected);
    pause(300);
    let roundtrip = read_app_selection("proxy copy readback");
    host_log(format!("proxy copy ok={}", roundtrip.as_deref() == Some(selected.as_str()) && !selected.is_empty()));
    wl_paste("after proxy copy");

    // Clipboard, native paste of another client's selection (ours).
    host_log("== clipboard (native paste)".into());
    js("inp.value=''");
    click(INP.0, INP.1, MouseButtonType::LEFT, LEFT_FLAG, 1);
    ui(|b, _| {
        if let Some(f) = b.main_frame() {
            f.paste();
        }
    });
    pause(300);
    state("native-paste-frame");
    chord(KEY_CTRL, CTRL_FLAG, KEY_V);
    pause(300);
    state("native-paste-key");

    // Clipboard, proxy paste: the app reads the selection and inserts it.
    host_log("== clipboard (proxy paste)".into());
    js("inp.value=''");
    click(INP.0, INP.1, MouseButtonType::LEFT, LEFT_FLAG, 1);
    if let Some(text) = read_app_selection("proxy paste read") {
        ui(move |_, h| h.ime_commit_text(Some(&text.as_str().into()), Some(&INVALID_RANGE), 0));
    }
    pause(200);
    state("proxy-paste");

    // Another client owns the clipboard (wl-copy): can either path see it?
    host_log("== clipboard (wl-copy)".into());
    let child = std::process::Command::new("wl-copy").args(["--foreground", "--", "from wl-copy"]).spawn();
    pause(700);
    {
        let s = WL.get().map(|w| w.shared.lock().unwrap().keyboard_focus);
        host_log(format!("keyboard focus after wl-copy: {s:?}"));
    }
    js("inp.value=''");
    click(INP.0, INP.1, MouseButtonType::LEFT, LEFT_FLAG, 1);
    ui(|b, _| {
        if let Some(f) = b.main_frame() {
            f.paste();
        }
    });
    pause(300);
    state("wl-copy-native-paste");
    read_app_selection("wl-copy app read");
    if let Ok(mut c) = child {
        let _ = c.kill();
        let _ = c.wait();
    }

    // More pointer: double click selects a word, right click.
    host_log("== pointer (double/right click)".into());
    move_to(WORD.0, WORD.1, 0);
    click(WORD.0, WORD.1, MouseButtonType::LEFT, LEFT_FLAG, 1);
    click(WORD.0, WORD.1, MouseButtonType::LEFT, LEFT_FLAG, 2);
    pause(150);
    state("dblclick");
    click(TA.0, TA.1, MouseButtonType::RIGHT, RIGHT_FLAG, 1);
    pause(300);

    // Drag and drop inside the page.
    host_log("== dnd (in page)".into());
    *DRAG.lock().unwrap() = None;
    js("ta.value=''; drop.textContent='drop here'");
    move_to(DRAG_FROM.0, DRAG_FROM.1, 0);
    ui(|_, h| h.send_mouse_click_event(Some(&mouse(DRAG_FROM.0, DRAG_FROM.1, 0)), MouseButtonType::LEFT, 0, 1));
    glide(DRAG_FROM, (DRAG_FROM.0 + 40, DRAG_FROM.1 + 10), 6, LEFT_FLAG);
    pause(200);
    let path: Vec<(i32, i32)> =
        (0..=10).map(|i| (DRAG_FROM.0 + 40 + (DROP_AT.0 - DRAG_FROM.0 - 40) * i / 10, DRAG_FROM.1 + 10 + (DROP_AT.1 - DRAG_FROM.1 - 10) * i / 10)).collect();
    run_drag(&path, DROP_AT);
    move_to(DROP_AT.0, DROP_AT.1, 0);
    pause(200);
    state("dnd-in-page");

    // A drop coming from outside the browser (the app's wl_data_device).
    host_log("== dnd (external)".into());
    external_drop("dropped from app", TA);
    pause(200);
    state("dnd-external");

    // Wheel: one notch, then a precise (touchpad) delta.
    host_log("== wheel".into());
    move_to(TA.0, 600, 0);
    ui(|_, h| h.send_mouse_wheel_event(Some(&mouse(TA.0, 600, 0)), 0, -120));
    pause(300);
    ui(|_, h| h.send_mouse_wheel_event(Some(&mouse(TA.0, 600, 0)), 0, -3));
    pause(300);
    ui(|_, h| h.send_mouse_move_event(Some(&mouse(TA.0, 600, 0)), 1));
    pause(200);
    state("final");
}
