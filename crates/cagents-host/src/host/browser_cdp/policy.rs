//! Which commands an agent may send on a session attached to one of its
//! pages, its frames or its workers.
//!
//! An agent's pages run in its own profile, so the domains that act on a
//! page are allowed whole. What is refused reaches past the page: the
//! browser process, other profiles, the person's desktop, or local files
//! outside the agent's working directory.

use std::path::{Component, Path, PathBuf};

use serde_json::Value;

/// Domains allowed on a page session, apart from the methods
/// [`page_command`] refuses within them.
const DOMAINS: &[&str] = &[
    "Accessibility",
    "Animation",
    "Audits",
    "CSS",
    "DOM",
    "DOMDebugger",
    "DOMSnapshot",
    "Debugger",
    "Emulation",
    "Fetch",
    "HeapProfiler",
    "IO",
    "Input",
    "Inspector",
    "LayerTree",
    "Log",
    "Network",
    "Overlay",
    "Page",
    "Performance",
    "Profiler",
    "Runtime",
    "Schema",
];

/// `Target` methods a page session may use: Playwright and Puppeteer attach
/// to a page's out-of-process frames and workers through them. The relay
/// confines what they report and reach to the agent's own targets.
const PAGE_TARGET_METHODS: &[&str] = &[
    "Target.detachFromTarget",
    "Target.getTargetInfo",
    "Target.setAutoAttach",
    "Target.setDiscoverTargets",
];

/// Editing commands `Input.dispatchKeyEvent` may carry. Clipboard commands
/// are absent: copying and cutting would write the person's clipboard and
/// pasting would read it.
const EDITING_COMMANDS: &[&str] = &[
    "deleteBackward",
    "deleteForward",
    "deleteToBeginningOfLine",
    "deleteToBeginningOfParagraph",
    "deleteToEndOfLine",
    "deleteToEndOfParagraph",
    "deleteWordBackward",
    "deleteWordForward",
    "insertBacktab",
    "insertLineBreak",
    "insertNewline",
    "insertParagraphSeparator",
    "insertTab",
    "moveBackward",
    "moveDown",
    "moveForward",
    "moveLeft",
    "moveParagraphBackward",
    "moveParagraphForward",
    "moveRight",
    "moveToBeginningOfDocument",
    "moveToBeginningOfLine",
    "moveToBeginningOfParagraph",
    "moveToEndOfDocument",
    "moveToEndOfLine",
    "moveToEndOfParagraph",
    "moveUp",
    "moveWordBackward",
    "moveWordForward",
    "moveWordLeft",
    "moveWordRight",
    "pageDown",
    "pageUp",
    "redo",
    "scrollPageDown",
    "scrollPageUp",
    "scrollToBeginningOfDocument",
    "scrollToEndOfDocument",
    "selectAll",
    "selectLine",
    "selectParagraph",
    "selectWord",
    "transpose",
    "undo",
    "unselect",
];

/// What the relay does with a command on a page session.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Verdict {
    Forward,
    /// Sent with these parameters instead: file paths resolved through
    /// their links, so the page reads the files that were checked.
    Rewrite(Value),
    /// Answered as a CDP error with this message, never sent to the page.
    Refuse(String),
}

fn refuse(message: impl Into<String>) -> Verdict {
    Verdict::Refuse(message.into())
}

/// Whether [`page_command`] reads `method`'s parameters, so the browser must
/// be sent them exactly as it read them.
pub(super) fn inspects(method: &str) -> bool {
    matches!(
        method,
        "Input.dispatchKeyEvent"
            | "Input.dispatchMouseEvent"
            | "Input.emulateTouchFromMouseEvent"
            | "Page.navigate"
            | "DOM.setFileInputFiles"
            | "Page.handleFileChooser"
            | "Input.dispatchDragEvent"
    )
}

/// Decides a command sent on a session attached to an agent's page, frame
/// or worker. `directory` is the agent session's working directory, the
/// only place files may be given to a page from.
pub(super) fn page_command(method: &str, params: &Value, directory: Option<&Path>) -> Verdict {
    let Some((domain, _)) = method.split_once('.') else {
        return refuse(format!("{method} is not a CDP method"));
    };
    match method {
        "Target.sendMessageToTarget"
        | "Target.exposeDevToolsProtocol"
        | "Target.createBrowserContext"
        | "Target.disposeBrowserContext" => {
            return refuse(format!(
                "{method} is not available to agents: use flattened sessions in your own browser context"
            ));
        }
        method if PAGE_TARGET_METHODS.contains(&method) => return Verdict::Forward,
        "Network.clearBrowserCache" | "Network.loadNetworkResource" => {
            return refuse(format!(
                "{method} reaches beyond this page; it is not available to agents"
            ));
        }
        // The person takes a page over by pressing or typing in it; a page
        // ignoring their input would keep them from doing so.
        "Input.setIgnoreInputEvents" => {
            return refuse(
                "Input.setIgnoreInputEvents would keep the person from taking this page over",
            );
        }
        "Page.close" | "Page.crash" => {
            return refuse(format!(
                "{method} is not available to agents: close the page with Target.closeTarget or `cagents browser close`"
            ));
        }
        // Modes the whole browser process shares, the person's profile
        // included.
        "Page.setRPHRegistrationMode" | "Page.setSPCTransactionMode" => {
            return refuse(format!(
                "{method} sets a mode for the whole browser; it is not available to agents"
            ));
        }
        // An agent's pane opens what `cagents browser open` opens. Chromium
        // shows the window's navigation check only the address inside
        // `view-source:`, so the source view is refused here. A `blob:`
        // address is the window's to judge, by the page it replaces.
        "Page.navigate" => {
            if let Some(url) = params.get("url").and_then(Value::as_str) {
                let Ok(url) = url::Url::parse(url) else {
                    return refuse(format!("{url:?} is not an address"));
                };
                if url.scheme() != "blob"
                    && let Some(refusal) = crate::browser_agent::refused_url(&url)
                {
                    return refuse(refusal);
                }
            }
        }
        "Page.setDownloadBehavior" => {
            return refuse("Downloads are not available in agent browser panes yet");
        }
        "Input.dispatchKeyEvent" => {
            if let Some(command) = disallowed_editing_command(params) {
                return refuse(format!(
                    "The editing command {command:?} is not available to agents; clipboard commands never are"
                ));
            }
            if pastes(params) {
                return refuse(
                    "Pasting is not available to agents: the browser's clipboard holds what the person and other agents copied. Type text with Input.insertText",
                );
            }
        }
        // A middle click pastes the selection, which the whole browser
        // shares, whoever made it.
        "Input.dispatchMouseEvent" | "Input.emulateTouchFromMouseEvent"
            if middle_button(params) =>
        {
            return refuse(
                "The middle button is not available to agents: its click pastes what the person or another agent last selected",
            );
        }
        "DOM.setFileInputFiles" | "Page.handleFileChooser" => {
            return files_verdict(params, "/files", directory);
        }
        "Input.dispatchDragEvent" => {
            return files_verdict(params, "/data/files", directory);
        }
        _ => {}
    }
    if DOMAINS.contains(&domain) {
        Verdict::Forward
    } else {
        refuse(format!(
            "The {domain} domain is not available to agents: it reaches beyond the pages you opened"
        ))
    }
}

/// Whether a key event is one Chromium pastes on: the Paste key, Ctrl+V
/// with or without Shift, or Shift+Insert. The browser's clipboard holds
/// what any of its pages copied, and the pages' own guard against reading
/// it is a script an agent can disable or step around.
fn pastes(params: &Value) -> bool {
    const CONTROL: i64 = 2;
    const META: i64 = 4;
    const SHIFT: i64 = 8;
    /// The X keysym for the Paste key, which Linux reports natively.
    const PASTE_KEYSYM: i64 = 0x1008_FF6D;
    let text = |field: &str, expected: &str| {
        params
            .get(field)
            .and_then(Value::as_str)
            .is_some_and(|named| named.eq_ignore_ascii_case(expected))
    };
    let code = |expected: i64| {
        ["windowsVirtualKeyCode", "nativeVirtualKeyCode"]
            .iter()
            .any(|field| integer(params, field) == Some(expected))
    };
    let modifiers = integer(params, "modifiers").unwrap_or(0);
    text("key", "Paste")
        || text("code", "Paste")
        || code(PASTE_KEYSYM)
        || (modifiers & (CONTROL | META) != 0
            && (text("key", "v") || text("code", "KeyV") || code(0x56)))
        || (modifiers & SHIFT != 0
            && (text("key", "Insert") || text("code", "Insert") || code(0x2D)))
}

/// Whether a mouse event presses, releases or holds the middle button.
fn middle_button(params: &Value) -> bool {
    const MIDDLE: i64 = 4;
    params.get("button").and_then(Value::as_str) == Some("middle")
        || integer(params, "buttons").is_some_and(|buttons| buttons & MIDDLE != 0)
}

/// An integer field as Chromium reads it, which takes any number with no
/// fraction: `2`, `2.0` and `2e0` alike.
fn integer(params: &Value, field: &str) -> Option<i64> {
    let number = params.get(field)?;
    number.as_i64().or_else(|| {
        number
            .as_f64()
            .filter(|value| value.fract() == 0.0 && value.abs() < 2f64.powi(53))
            .map(|value| value as i64)
    })
}

fn disallowed_editing_command(params: &Value) -> Option<String> {
    let commands = params.get("commands")?;
    let Some(commands) = commands.as_array() else {
        return Some(commands.to_string());
    };
    commands.iter().find_map(|command| {
        let name = command.as_str()?;
        let base = name.strip_suffix("AndModifySelection").unwrap_or(name);
        (!EDITING_COMMANDS.contains(&base)).then(|| name.to_owned())
    })
}

fn files_verdict(params: &Value, pointer: &str, directory: Option<&Path>) -> Verdict {
    let Some(files) = params.pointer(pointer) else {
        return Verdict::Forward;
    };
    let Some(files) = files.as_array() else {
        return refuse("`files` must be a list of paths");
    };
    if files.is_empty() {
        return Verdict::Forward;
    }
    let Some(directory) = directory.and_then(|directory| directory.canonicalize().ok()) else {
        return refuse("This session has no working directory to give files from");
    };
    // A session working from the root or the home directory would reach
    // every file there, keys and credentials included.
    let home = std::env::var_os("HOME").and_then(|home| Path::new(&home).canonicalize().ok());
    if directory.parent().is_none() || home.as_deref() == Some(directory.as_path()) {
        return refuse(format!(
            "Pages are not given files from {}; work in a project directory to upload its files",
            directory.display()
        ));
    }
    let mut resolved = Vec::with_capacity(files.len());
    for file in files {
        let Some(file) = file.as_str() else {
            return refuse("`files` must be a list of paths");
        };
        let Some(path) = within(&directory, Path::new(file)) else {
            return refuse(format!(
                "{file} is not a file in your working directory {}; pages may only be given files from it",
                directory.display()
            ));
        };
        let Some(path) = path.to_str() else {
            return refuse(format!("{file} resolves to a path that is not UTF-8"));
        };
        resolved.push(Value::from(path));
    }
    let mut params = params.clone();
    *params
        .pointer_mut(pointer)
        .expect("the files were read from it") = Value::Array(resolved);
    Verdict::Rewrite(params)
}

/// Where `file` resolves, through every symbolic link, when that is a file
/// inside `directory`, which is already canonical. A relative path is taken
/// from `directory`.
fn within(directory: &Path, file: &Path) -> Option<PathBuf> {
    let file: PathBuf = if file.is_absolute() {
        file.to_owned()
    } else if file.components().any(|part| part == Component::ParentDir) {
        return None;
    } else {
        directory.join(file)
    };
    let file = file.canonicalize().ok()?;
    (file.starts_with(directory) && file.is_file()).then_some(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn decide(method: &str, params: Value) -> Verdict {
        page_command(method, &params, None)
    }

    #[test]
    fn a_page_navigates_only_to_the_web() {
        for url in [
            "https://example.com/",
            "data:text/html,x",
            "about:blank",
            "blob:https://example.com/0f1e",
        ] {
            assert_eq!(
                decide("Page.navigate", json!({"url": url})),
                Verdict::Forward,
                "{url}"
            );
        }
        for url in [
            "view-source:https://example.com/",
            "file:///etc/passwd",
            "chrome://settings",
            "devtools://devtools/bundled/inspector.html",
            "not an address",
        ] {
            assert!(
                matches!(
                    decide("Page.navigate", json!({"url": url})),
                    Verdict::Refuse(_)
                ),
                "{url}"
            );
        }
    }

    #[test]
    fn page_domains_pass_and_browser_reaching_ones_are_refused() {
        for method in [
            "Page.navigate",
            "Page.captureScreenshot",
            "Runtime.evaluate",
            "Input.dispatchMouseEvent",
            "Network.getCookies",
            "Network.setCookie",
            "Fetch.enable",
            "Emulation.setDeviceMetricsOverride",
            "Target.setAutoAttach",
            "Target.getTargetInfo",
        ] {
            assert_eq!(decide(method, json!({})), Verdict::Forward, "{method}");
        }
        for method in [
            "Storage.clearDataForOrigin",
            "ServiceWorker.enable",
            "Browser.close",
            "Tracing.start",
            "SystemInfo.getInfo",
            "Target.createBrowserContext",
            "Target.sendMessageToTarget",
            "Target.attachToBrowserTarget",
            "Target.createTarget",
            "Network.clearBrowserCache",
            "Input.setIgnoreInputEvents",
            "Page.close",
            "Page.setDownloadBehavior",
            "nonsense",
        ] {
            assert!(
                matches!(decide(method, json!({})), Verdict::Refuse(_)),
                "{method}"
            );
        }
    }

    /// The browser's clipboard and selection are shared by every page, the
    /// person's included, so no key or click an agent sends pastes them.
    #[test]
    fn agents_cannot_paste_what_the_browser_holds() {
        for params in [
            json!({"type": "keyDown", "modifiers": 2, "key": "v"}),
            json!({"type": "rawKeyDown", "modifiers": 10, "code": "KeyV"}),
            json!({"type": "keyDown", "modifiers": 2, "windowsVirtualKeyCode": 86}),
            json!({"type": "keyDown", "modifiers": 4, "key": "V"}),
            json!({"type": "keyDown", "modifiers": 8, "key": "Insert"}),
            json!({"type": "keyDown", "modifiers": 8, "nativeVirtualKeyCode": 45}),
            json!({"type": "rawKeyDown", "modifiers": 2.0, "windowsVirtualKeyCode": 86.0}),
            json!({"type": "rawKeyDown", "modifiers": 2, "windowsVirtualKeyCode": 8.6e1}),
            json!({"type": "keyDown", "modifiers": 10.0, "windowsVirtualKeyCode": 86}),
            json!({"type": "rawKeyDown", "modifiers": 8.0, "windowsVirtualKeyCode": 45.0}),
            json!({"type": "rawKeyDown", "modifiers": -1, "windowsVirtualKeyCode": 86}),
            json!({"type": "rawKeyDown", "key": "Paste", "code": "Paste"}),
            json!({"type": "rawKeyDown", "code": "Paste"}),
            json!({"type": "rawKeyDown", "nativeVirtualKeyCode": 0x1008_FF6D_u32}),
        ] {
            assert!(
                matches!(
                    decide("Input.dispatchKeyEvent", params.clone()),
                    Verdict::Refuse(_)
                ),
                "{params}"
            );
        }
        for params in [
            json!({"type": "keyDown", "key": "v", "text": "v"}),
            json!({"type": "keyDown", "modifiers": 8, "key": "V", "text": "V"}),
            json!({"type": "keyDown", "modifiers": 2, "key": "a", "commands": ["selectAll"]}),
        ] {
            assert_eq!(
                decide("Input.dispatchKeyEvent", params.clone()),
                Verdict::Forward,
                "{params}"
            );
        }
        for params in [
            json!({"type": "mousePressed", "button": "middle", "x": 1, "y": 1}),
            json!({"type": "mouseMoved", "buttons": 4, "x": 1, "y": 1}),
            json!({"type": "mouseMoved", "buttons": 4.0, "x": 1, "y": 1}),
        ] {
            for method in [
                "Input.dispatchMouseEvent",
                "Input.emulateTouchFromMouseEvent",
            ] {
                assert!(
                    matches!(decide(method, params.clone()), Verdict::Refuse(_)),
                    "{method} {params}"
                );
            }
        }
        let clicked =
            json!({"type": "mousePressed", "button": "left", "buttons": 1, "x": 1, "y": 1});
        assert_eq!(
            decide("Input.dispatchMouseEvent", clicked),
            Verdict::Forward
        );
    }

    #[test]
    fn key_events_carry_only_editing_commands() {
        let typed =
            json!({"type": "keyDown", "commands": ["selectAll", "moveWordLeftAndModifySelection"]});
        assert_eq!(decide("Input.dispatchKeyEvent", typed), Verdict::Forward);
        assert_eq!(
            decide(
                "Input.dispatchKeyEvent",
                json!({"type": "char", "text": "a"})
            ),
            Verdict::Forward
        );
        for command in [
            "paste",
            "pasteAndMatchStyle",
            "copy",
            "cut",
            "pasteAndModifySelection",
        ] {
            let params = json!({"type": "keyDown", "commands": [command]});
            assert!(
                matches!(decide("Input.dispatchKeyEvent", params), Verdict::Refuse(_)),
                "{command}"
            );
        }
        let malformed = json!({"type": "keyDown", "commands": "paste"});
        assert!(matches!(
            decide("Input.dispatchKeyEvent", malformed),
            Verdict::Refuse(_)
        ));
    }

    #[test]
    fn files_come_only_from_the_working_directory() {
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("work");
        std::fs::create_dir_all(work.join("nested")).unwrap();
        std::fs::write(work.join("nested/upload.txt"), "x").unwrap();
        std::fs::write(root.path().join("secret.txt"), "x").unwrap();
        std::os::unix::fs::symlink(root.path().join("secret.txt"), work.join("link.txt")).unwrap();
        let inside = work.join("nested/upload.txt");
        let decide = |method: &str, params: Value| page_command(method, &params, Some(&work));

        let inside = inside.canonicalize().unwrap();
        let resolved = json!({"files": [inside.to_str().unwrap(), inside.to_str().unwrap()]});
        let allowed = json!({"files": [inside.to_str().unwrap(), "nested/upload.txt"]});
        assert_eq!(
            decide("DOM.setFileInputFiles", allowed),
            Verdict::Rewrite(resolved)
        );
        assert_eq!(
            decide("DOM.setFileInputFiles", json!({"files": []})),
            Verdict::Forward
        );
        for file in [
            root.path().join("secret.txt").to_str().unwrap().to_owned(),
            work.join("link.txt").to_str().unwrap().to_owned(),
            "../secret.txt".to_owned(),
            work.join("nested/../../secret.txt")
                .to_str()
                .unwrap()
                .to_owned(),
            work.join("missing.txt").to_str().unwrap().to_owned(),
            work.join("nested").to_str().unwrap().to_owned(),
        ] {
            let params = json!({"files": [file]});
            assert!(
                matches!(decide("DOM.setFileInputFiles", params), Verdict::Refuse(_)),
                "{file}"
            );
        }
        let dragged = json!({"type": "drop", "x": 1, "y": 1, "data": {"items": [], "dragOperationsMask": 1, "files": ["/etc/passwd"]}});
        assert!(matches!(
            decide("Input.dispatchDragEvent", dragged),
            Verdict::Refuse(_)
        ));
        let chooser = json!({"action": "accept", "files": ["nested/upload.txt"]});
        let accepted = json!({"action": "accept", "files": [inside.to_str().unwrap()]});
        assert_eq!(
            decide("Page.handleFileChooser", chooser),
            Verdict::Rewrite(accepted)
        );
        let no_directory = json!({"files": ["/etc/passwd"]});
        assert!(matches!(
            page_command("DOM.setFileInputFiles", &no_directory, None),
            Verdict::Refuse(_)
        ));
    }

    #[test]
    fn a_session_working_from_the_root_gives_pages_no_files() {
        let params = json!({"files": ["/etc/hostname"]});
        assert!(matches!(
            page_command("DOM.setFileInputFiles", &params, Some(Path::new("/"))),
            Verdict::Refuse(_)
        ));
    }

    #[test]
    fn browser_wide_page_modes_are_refused() {
        for method in ["Page.setRPHRegistrationMode", "Page.setSPCTransactionMode"] {
            assert!(matches!(
                page_command(method, &json!({"mode": "autoAccept"}), None),
                Verdict::Refuse(_)
            ));
        }
    }
}
