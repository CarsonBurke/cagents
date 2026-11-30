//! What runs in each page's renderer process: it reports the focused text
//! field and carries the page's clipboard to and from the browser process.
//!
//! Chromium's own clipboard can't reach the system's: the host has no window
//! of its own for the compositor to give a clipboard to. So a script added to
//! every frame before the page's own passes what the page copies, cuts or
//! writes with `navigator.clipboard` to the UI, and redoes each paste with the
//! system clipboard's text.

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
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
/// Renderer to browser: a paste finished, so the keys typed since may run.
pub const PASTED_MESSAGE: &str = "cagents.pasted";

/// The script each frame runs before the page's. It is a function of the
/// native bridge, which it keeps to itself, and returns the function that
/// finishes a paste.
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
                    if text.len() > MAX_TEXT {
                        eprintln!(
                            "cagents-browser: did not copy {} bytes, over the {} MB the clipboard takes",
                            text.len(),
                            MAX_TEXT / (1024 * 1024)
                        );
                        return 1;
                    }
                    send(&frame, COPY_MESSAGE, |list| {
                        list.set_string(0, Some(&CefString::from(text.as_str())));
                    });
                }
                Some("paste") => {
                    let token = LAST_TOKEN.with(|last| {
                        let token = last.get().wrapping_add(1);
                        last.set(token);
                        token
                    });
                    send(&frame, PASTE_MESSAGE, |list| {
                        list.set_int(0, token);
                    });
                    if let Some(retval) = retval {
                        *retval = v8_value_create_int(token);
                    }
                }
                _ => {}
            }
            1
        }
    }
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
    PASSWORD_FOCUSED.with(|frames| {
        let mut frames = frames.borrow_mut();
        if secure {
            frames.insert(identifier(frame));
        } else {
            frames.remove(&identifier(frame));
        }
    });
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
        fn on_context_created(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            context: Option<&mut V8Context>,
        ) {
            let (Some(frame), Some(context)) = (frame, context) else { return };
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
                }
                None => {
                    let message = exception
                        .map(|exception| CefString::from(&exception.message()).to_string())
                        .unwrap_or_default();
                    eprintln!("cagents-browser: the clipboard script failed in a frame: {message}");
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
            if CefString::from(&message.name()).to_string() != PASTE_MESSAGE {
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
                finisher.execute_function_with_context(Some(&mut context), None, Some(&[v8_value_create_int(token), text]));
            }
            // The text is in, so keys typed after the paste may follow it.
            send(frame, PASTED_MESSAGE, |_| {});
            1
        }
    }
}

pub fn handler() -> RenderProcessHandler {
    RendererBuilder::new(Renderer)
}
