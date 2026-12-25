//! What runs in each page's renderer process: it reports the focused text
//! field and where the page is scrolled, restores a reopened page's scroll,
//! and carries the page's clipboard to and from the browser process.
//!
//! Chromium's own clipboard can't reach the system's: the host has no window
//! of its own for the compositor to give a clipboard to. So a script added to
//! every frame before the page's own passes what the page copies, cuts or
//! writes with `navigator.clipboard` to the UI, redoes each paste with the
//! system clipboard's text, and answers `navigator.clipboard` reads the
//! person allows with it.

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, PoisonError},
};

use cef::*;

/// Renderer to browser: a text field took focus, or none has it. Holds
/// whether one did, whether it takes a password and, from a page's own
/// frame, its bounds in physical pixels.
pub const FOCUS_MESSAGE: &str = "cagents.focus";
/// Renderer to browser: text the page copied.
pub const COPY_MESSAGE: &str = "cagents.copy";
/// Both ways: a paste's token, then, back to the renderer, its text or null.
pub use crate::host::PASTE_MESSAGE;
/// Both ways: a read's token, then, back to the renderer, the text the
/// person let the page have, or null.
pub use crate::host::READ_MESSAGE;
/// Renderer to browser: a paste finished, or a middle click began none, so the
/// input held back since may run.
pub const PASTED_MESSAGE: &str = "cagents.pasted";
/// Renderer to browser: the frame's script, which carries its clipboard,
/// started, or went with its document. A frame that runs no scripts never
/// has it, so the browser process does its copies and pastes itself.
pub const GUARDED_MESSAGE: &str = "cagents.guarded";
/// Browser to renderer, for a frame without the script: copy its selection,
/// and with `true`, cut it.
pub const COPY_SELECTION_MESSAGE: &str = "cagents.copy-selection";

/// Renderer to browser, from a main frame: where its page is scrolled to,
/// as two doubles, once scrolling pauses.
pub const SCROLL_MESSAGE: &str = "cagents.scroll";
/// Browser to renderer, for a main frame: scroll the page back to the two
/// doubles given as it loads.
pub const SCROLL_TO_MESSAGE: &str = "cagents.scroll-to";

/// The script each main frame runs before the page's. It is a function of
/// the native report it keeps to itself, and returns the function that
/// restores a scroll offset.
const SCROLL_SCRIPT: &str = include_str!("scroll.js");

/// Where the scroll script's errors say they come from.
const SCROLL_SCRIPT_URL: &str = "cagents://scroll.js";

/// The script each frame runs before the page's. It is a function of the
/// native bridge, which it keeps to itself, and returns the function that
/// finishes a paste, whose `live` says whether the document runs the
/// script's listeners. It returns null in a document that runs none.
const SCRIPT: &str = include_str!("clipboard.js");

/// Where the script's errors say they come from.
const SCRIPT_URL: &str = "cagents://clipboard.js";

/// The longest text the renderer passes on, as the protocol's limit counts
/// it.
const MAX_TEXT: usize = cagents_browser::protocol::MAX_CLIPBOARD_TEXT;

thread_local! {
    /// Each frame's context and its paste finisher, by frame identifier.
    static FRAMES: RefCell<HashMap<String, (V8Context, V8Value)>> = RefCell::new(HashMap::new());
    /// The last token given a paste in this process.
    static LAST_TOKEN: std::cell::Cell<i32> = const { std::cell::Cell::new(0) };
    /// Frames whose focused field takes a password, which Chromium won't
    /// copy from.
    static PASSWORD_FOCUSED: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
    /// What each frame with the script last told the browser process: whether
    /// its listeners run.
    static GUARDED: RefCell<HashMap<String, bool>> = RefCell::new(HashMap::new());
    /// Frames whose focus is on a field that can be edited.
    static FIELD_FOCUSED: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
    /// Each main frame's context and its scroll restorer, by frame
    /// identifier.
    static SCROLLERS: RefCell<HashMap<String, (V8Context, V8Value)>> = RefCell::new(HashMap::new());
}

fn identifier(frame: &Frame) -> String {
    CefString::from(&frame.identifier()).to_string()
}

fn send(frame: &Frame, name: &str, fill: impl FnOnce(&ListValue)) {
    if let Some((mut message, list)) = message(name) {
        fill(&list);
        frame.send_process_message(ProcessId::BROWSER, Some(&mut message));
    }
}

/// Passes text the frame copied to the browser process.
fn send_copy(frame: &Frame, text: &str) {
    if text.len() > MAX_TEXT {
        eprintln!(
            "cagents-browser: did not copy {} bytes, over the {} MB the clipboard takes",
            text.len(),
            MAX_TEXT / (1024 * 1024)
        );
        return;
    }
    send(frame, COPY_MESSAGE, |list| {
        list.set_string(0, Some(&CefString::from(text)));
    });
}

fn string(value: &V8Value) -> Option<String> {
    (value.is_string() == 1).then(|| CefString::from(&value.string_value()).to_string())
}

fn message(name: &str) -> Option<(ProcessMessage, ListValue)> {
    let message = process_message_create(Some(&CefString::from(name)))?;
    let arguments = message.argument_list()?;
    Some((message, arguments))
}

#[derive(Clone)]
struct Bridge;

wrap_v8_handler! {
    struct BridgeBuilder {
        bridge: Bridge,
    }

    impl V8Handler {
        fn execute(
            &self,
            _name: Option<&CefString>,
            _object: Option<&mut V8Value>,
            arguments: Option<&[Option<V8Value>]>,
            retval: Option<&mut Option<V8Value>>,
            _exception: Option<&mut CefString>,
        ) -> ::std::os::raw::c_int {
            let arguments = arguments.unwrap_or_default();
            let argument = |index: usize| arguments.get(index).and_then(Option::as_ref).and_then(string);
            let Some(frame) = v8_context_get_current_context().and_then(|context| context.frame()) else {
                return 0;
            };
            match argument(0).as_deref() {
                // A third argument marks the selection, rather than text
                // the page chose.
                Some("copy") => {
                    let Some(text) = argument(1) else { return 1 };
                    let selection = arguments.get(2).and_then(Option::as_ref).is_some_and(|value| value.bool_value() == 1);
                    if selection && PASSWORD_FOCUSED.with(|frames| frames.borrow().contains(&identifier(&frame))) {
                        return 1;
                    }
                    send_copy(&frame, &text);
                }
                Some(kind @ ("paste" | "read")) => {
                    let token = LAST_TOKEN.with(|last| {
                        let token = last.get().wrapping_add(1);
                        last.set(token);
                        token
                    });
                    let name = if kind == "paste" { PASTE_MESSAGE } else { READ_MESSAGE };
                    let primary = argument(1).as_deref() == Some("primary");
                    send(&frame, name, |list| {
                        list.set_int(0, token);
                        list.set_bool(1, primary.into());
                    });
                    if let Some(retval) = retval {
                        *retval = v8_value_create_int(token);
                    }
                }
                Some("unpasted") => send(&frame, PASTED_MESSAGE, |_| {}),
                _ => {}
            }
            1
        }
    }
}

fn number(value: &V8Value) -> Option<f64> {
    if value.is_int() == 1 {
        Some(f64::from(value.int_value()))
    } else if value.is_double() == 1 {
        Some(value.double_value()).filter(|value| value.is_finite())
    } else {
        None
    }
}

#[derive(Clone)]
struct ScrollReport;

wrap_v8_handler! {
    struct ScrollReportBuilder {
        report: ScrollReport,
    }

    impl V8Handler {
        fn execute(
            &self,
            _name: Option<&CefString>,
            _object: Option<&mut V8Value>,
            arguments: Option<&[Option<V8Value>]>,
            _retval: Option<&mut Option<V8Value>>,
            _exception: Option<&mut CefString>,
        ) -> ::std::os::raw::c_int {
            let arguments = arguments.unwrap_or_default();
            let argument = |index: usize| arguments.get(index).and_then(Option::as_ref).and_then(number);
            let (Some(x), Some(y)) = (argument(0), argument(1)) else { return 1 };
            let Some(frame) = v8_context_get_current_context().and_then(|context| context.frame()) else {
                return 0;
            };
            if frame.is_main() == 1 {
                send(&frame, SCROLL_MESSAGE, |list| {
                    list.set_double(0, x);
                    list.set_double(1, y);
                });
            }
            1
        }
    }
}

/// Runs the scroll script in a main frame's new context, keeping the
/// function that restores an offset.
fn start_scroll_script(frame: &Frame, context: &mut V8Context) {
    let mut handler = ScrollReportBuilder::new(ScrollReport);
    let Some(report) =
        v8_value_create_function(Some(&CefString::from("report")), Some(&mut handler))
    else {
        return;
    };
    let mut script = None;
    let mut exception = None;
    context.eval(
        Some(&CefString::from(SCROLL_SCRIPT)),
        Some(&CefString::from(SCROLL_SCRIPT_URL)),
        1,
        Some(&mut script),
        Some(&mut exception),
    );
    let restorer = script
        .filter(|script| script.is_function() == 1)
        .and_then(|script| {
            script.execute_function_with_context(Some(context), None, Some(&[Some(report)]))
        })
        .filter(|restorer| restorer.is_function() == 1);
    match restorer {
        Some(restorer) => {
            SCROLLERS.with(|frames| {
                frames
                    .borrow_mut()
                    .insert(identifier(frame), (context.clone(), restorer))
            });
        }
        None => {
            if let Some(exception) = exception {
                let message = CefString::from(&exception.message()).to_string();
                eprintln!("cagents-browser: the scroll script failed: {message}");
            }
        }
    }
}

/// Scrolls a main frame's page back to `x`, `y` as it loads. The browser
/// asks once the document committed, so the frame's current context is the
/// new document's; asking for it starts the script if nothing had yet.
fn restore_scroll(frame: &Frame, x: f64, y: f64) {
    let Some(current) = frame.v8_context() else {
        return;
    };
    let Some((mut context, restorer)) =
        SCROLLERS.with(|frames| frames.borrow().get(&identifier(frame)).cloned())
    else {
        return;
    };
    if context.is_same(Some(&mut current.clone())) != 1 {
        return;
    }
    restorer.execute_function_with_context(
        Some(&mut context),
        None,
        Some(&[v8_value_create_double(x), v8_value_create_double(y)]),
    );
}

/// Tags of elements that hold a frame of their own: the field inside is the
/// frame's to report.
const FRAME_OWNERS: &[&str] = &["IFRAME", "FRAME", "FENCEDFRAME", "OBJECT", "EMBED"];

/// The editable field a frame focused.
struct FocusedField {
    secure: bool,
    /// Its bounds in physical pixels, from a page's own frame.
    bounds: Option<Rect>,
}

/// Tells the browser process what field the frame has focused, if any.
fn focus_changed(frame: &Frame, field: Option<FocusedField>) {
    let secure = field.as_ref().is_some_and(|field| field.secure);
    for (set, member) in [
        (&PASSWORD_FOCUSED, secure),
        (&FIELD_FOCUSED, field.is_some()),
    ] {
        set.with(|frames| {
            let mut frames = frames.borrow_mut();
            if member {
                frames.insert(identifier(frame));
            } else {
                frames.remove(&identifier(frame));
            }
        });
    }
    send(frame, FOCUS_MESSAGE, |list| {
        list.set_bool(0, field.is_some().into());
        if let Some(field) = field {
            list.set_bool(1, field.secure.into());
            if let Some(bounds) = field.bounds {
                for (index, value) in [bounds.x, bounds.y, bounds.width, bounds.height]
                    .into_iter()
                    .enumerate()
                {
                    list.set_int(2 + index, value);
                }
            }
        }
    });
}

#[derive(Clone)]
struct Renderer;

wrap_render_process_handler! {
    struct RendererBuilder {
        renderer: Renderer,
    }

    impl RenderProcessHandler {
        fn load_handler(&self) -> Option<LoadHandler> {
            Some(RenderLoads::new(self.renderer.clone()))
        }

        fn on_context_created(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            context: Option<&mut V8Context>,
        ) {
            let (Some(frame), Some(context)) = (frame, context) else { return };
            if frame.is_main() == 1 {
                start_scroll_script(frame, context);
            }
            // A new document has no focused field yet. Said on the frame's
            // own channel, it comes before any field the page focuses.
            focus_changed(frame, None);
            let mut handler = BridgeBuilder::new(Bridge);
            let Some(bridge) = v8_value_create_function(Some(&CefString::from("bridge")), Some(&mut handler)) else {
                return;
            };
            let mut script = None;
            let mut exception = None;
            context.eval(
                Some(&CefString::from(SCRIPT)),
                Some(&CefString::from(SCRIPT_URL)),
                1,
                Some(&mut script),
                Some(&mut exception),
            );
            let finisher = script
                .filter(|script| script.is_function() == 1)
                .and_then(|script| script.execute_function_with_context(Some(context), None, Some(&[Some(bridge)])))
                .filter(|finisher| finisher.is_function() == 1);
            match finisher {
                Some(finisher) => {
                    FRAMES.with(|frames| frames.borrow_mut().insert(identifier(frame), (context.clone(), finisher)));
                    report_guard(frame);
                }
                // A document that runs no listeners returns none, and the
                // browser process is never told the frame is guarded.
                None => {
                    if let Some(exception) = exception {
                        let message = CefString::from(&exception.message()).to_string();
                        eprintln!("cagents-browser: the clipboard script failed in a frame: {message}");
                    }
                }
            }
        }

        fn on_context_released(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            context: Option<&mut V8Context>,
        ) {
            let (Some(frame), Some(context)) = (frame, context) else { return };
            let identifier = identifier(frame);
            SCROLLERS.with(|frames| {
                let mut frames = frames.borrow_mut();
                if frames.get(&identifier).is_some_and(|(kept, _)| kept.is_same(Some(context)) == 1) {
                    frames.remove(&identifier);
                }
            });
            let released = FRAMES.with(|frames| {
                let mut frames = frames.borrow_mut();
                let current = frames.get(&identifier).is_some_and(|(kept, _)| kept.is_same(Some(context)) == 1);
                if current {
                    frames.remove(&identifier);
                }
                current
            });
            if released {
                PASSWORD_FOCUSED.with(|frames| frames.borrow_mut().remove(&identifier));
                FIELD_FOCUSED.with(|frames| frames.borrow_mut().remove(&identifier));
                if GUARDED.with(|frames| frames.borrow_mut().remove(&identifier)) == Some(true) {
                    send(frame, GUARDED_MESSAGE, |list| {
                        list.set_bool(0, 0);
                    });
                }
            }
        }

        fn on_focused_node_changed(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            node: Option<&mut Domnode>,
        ) {
            let Some(frame) = frame else { return };
            let field = node.and_then(|node| {
                let tag = CefString::from(&node.element_tag_name()).to_string().to_ascii_uppercase();
                let attribute = |name: &str| node.has_element_attribute(Some(&CefString::from(name))) == 1;
                let form_field = matches!(tag.as_str(), "INPUT" | "TEXTAREA");
                let editable = node.is_editable() == 1
                    && !FRAME_OWNERS.contains(&tag.as_str())
                    && !(form_field && (attribute("readonly") || attribute("disabled")));
                editable.then(|| FocusedField {
                    secure: node.form_control_element_type() == DomFormControlType::INPUT_PASSWORD,
                    bounds: (frame.is_main() == 1).then(|| node.element_bounds()),
                })
            });
            // Said before the focus, on the same channel, so the browser
            // process knows how to copy from the field before it hears of it.
            report_guard(frame);
            focus_changed(frame, field);
        }

        fn on_process_message_received(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            _source_process: ProcessId,
            message: Option<&mut ProcessMessage>,
        ) -> ::std::os::raw::c_int {
            let (Some(frame), Some(message)) = (frame, message) else { return 0 };
            let name = CefString::from(&message.name()).to_string();
            if name == SCROLL_TO_MESSAGE {
                if let Some(list) = message.argument_list()
                    && frame.is_main() == 1
                {
                    restore_scroll(frame, list.double(0), list.double(1));
                }
                return 1;
            }
            if name == COPY_SELECTION_MESSAGE {
                let cut = message.argument_list().is_some_and(|list| list.bool(0) == 1);
                copy_selection(frame, cut);
                return 1;
            }
            let read = name == READ_MESSAGE;
            if name != PASTE_MESSAGE && !read {
                return 0;
            }
            let Some(list) = message.argument_list() else { return 1 };
            let token = list.int(0);
            let text = (list.get_type(1) == ValueType::STRING).then(|| list.string(1));
            let finisher = FRAMES.with(|frames| frames.borrow().get(&identifier(frame)).cloned());
            if let Some((mut context, finisher)) = finisher {
                let text = match text {
                    Some(text) => v8_value_create_string(Some(&CefString::from(&text))),
                    None => v8_value_create_null(),
                };
                let read_flag = v8_value_create_bool(read.into());
                finisher.execute_function_with_context(Some(&mut context), None, Some(&[v8_value_create_int(token), text, read_flag]));
            }
            // The text is in, so keys typed after the paste may follow it.
            if !read {
                send(frame, PASTED_MESSAGE, |_| {});
            }
            1
        }
    }
}

wrap_domvisitor! {
    struct SelectionReader {
        text: Arc<Mutex<Option<String>>>,
    }

    impl Domvisitor {
        fn visit(&self, document: Option<&mut Domdocument>) {
            let Some(document) = document else { return };
            if document.has_selection() == 1 {
                let text = CefString::from(&document.selection_as_text()).to_string();
                *self.text.lock().unwrap_or_else(PoisonError::into_inner) = Some(text);
            }
        }
    }
}

/// Copies, or cuts, the selection of a frame without the script, as
/// Chromium would but to the system clipboard, never to its own: no
/// password field's, and a cut only from a field that can be edited.
fn copy_selection(frame: &Frame, cut: bool) {
    let id = identifier(frame);
    let focused = |set: &'static std::thread::LocalKey<RefCell<HashSet<String>>>| {
        set.with(|frames| frames.borrow().contains(&id))
    };
    if focused(&PASSWORD_FOCUSED) || (cut && !focused(&FIELD_FOCUSED)) {
        return;
    }
    let text = Arc::new(Mutex::new(None));
    frame.visit_dom(Some(&mut SelectionReader::new(text.clone())));
    let text = text.lock().unwrap_or_else(PoisonError::into_inner).take();
    let Some(text) = text.filter(|text| !text.is_empty()) else {
        return;
    };
    send_copy(frame, &text);
    if cut {
        frame.del();
    }
}

/// Tells the browser process whether the frame's script runs, when that
/// changed: a document that replaced the first in the same window, and so
/// in the same script context, may run no listeners.
fn report_guard(frame: &Frame) {
    let id = identifier(frame);
    let Some((context, finisher)) = FRAMES.with(|frames| frames.borrow().get(&id).cloned()) else {
        return;
    };
    // A property reads as nothing outside a context, and a focus change comes
    // from outside one.
    if context.enter() == 0 {
        return;
    }
    let live = finisher
        .value_bykey(Some(&CefString::from("live")))
        .filter(|live| live.is_function() == 1)
        .and_then(|live| live.execute_function(None, None))
        .is_some_and(|ran| ran.is_bool() == 1 && ran.bool_value() == 1);
    context.exit();
    if GUARDED.with(|frames| frames.borrow_mut().insert(id, live)) != Some(live) {
        send(frame, GUARDED_MESSAGE, |list| {
            list.set_bool(0, live.into());
        });
    }
}

wrap_load_handler! {
    struct RenderLoads {
        renderer: Renderer,
    }

    impl LoadHandler {
        // A frame's new document may have kept its window, and so its
        // script, but not its right to run it.
        fn on_load_end(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            _http_status_code: ::std::os::raw::c_int,
        ) {
            if let Some(frame) = frame {
                report_guard(frame);
            }
        }
    }
}

pub fn handler() -> RenderProcessHandler {
    RendererBuilder::new(Renderer)
}
