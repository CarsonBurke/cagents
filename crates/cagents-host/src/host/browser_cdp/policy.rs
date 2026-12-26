//! Which commands an agent may send on a session attached to one of its
//! pages, its frames or its workers.
//!
//! An agent's pages run in its own profile, so the domains that act on a
//! page are allowed whole, and an agent may do there what it could in a
//! browser it drove itself: open its own files, give a page any file it can
//! read, and save what a page downloads. What is refused reaches past the
//! page to what the agent doesn't own: the browser process, other profiles,
//! and the clipboard and selection the person shares with every page.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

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
            | "Page.setDownloadBehavior"
    )
}

/// Decides a command sent on a session attached to an agent's page, frame
/// or worker. `directory` is the agent session's working directory, which a
/// relative file path is taken from.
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
            return match download_behavior(params, directory) {
                Ok(params) => Verdict::Rewrite(params),
                Err(message) => refuse(message),
            };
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

/// `path` as the browser can open it, which runs elsewhere than the session
/// whose working directory `directory` is.
fn resolve(path: &str, directory: Option<&Path>) -> Result<PathBuf, String> {
    match (Path::new(path), directory) {
        (path, _) if path.is_absolute() => Ok(path.to_owned()),
        (path, Some(directory)) => Ok(directory.join(path)),
        (path, None) => Err(format!(
            "{} is a relative path, and this connection has no working directory to take it from; give an absolute path",
            path.display()
        )),
    }
}

/// Where a command's parameters name files, or a directory, on disk.
pub(super) struct NamedPaths {
    pointer: &'static str,
    directory: bool,
}

/// Which paths `method` names, if it names any.
pub(super) fn named_paths(method: &str) -> Option<NamedPaths> {
    let (pointer, directory) = match method {
        "DOM.setFileInputFiles" | "Page.handleFileChooser" => ("/files", false),
        "Input.dispatchDragEvent" => ("/data/files", false),
        "Page.setDownloadBehavior" | "Browser.setDownloadBehavior" => ("/downloadPath", true),
        _ => return None,
    };
    Some(NamedPaths { pointer, directory })
}

impl NamedPaths {
    /// Why the first path in `params` that is not what the command needs is
    /// refused, where the page would ignore it. This asks the disk, which
    /// can hang, so it is never called holding the hub.
    pub(super) fn fault(&self, params: &Value, directory: Option<&Path>) -> Option<String> {
        if self.directory && params.get("behavior").and_then(Value::as_str) != Some("allow") {
            return None;
        }
        let paths = match params.pointer(self.pointer)? {
            Value::Array(paths) => paths.as_slice(),
            path => std::slice::from_ref(path),
        };
        paths.iter().find_map(|path| {
            let path = resolve(path.as_str()?, directory).ok()?;
            match path.metadata() {
                Ok(found) if self.directory && !found.is_dir() => {
                    Some(format!("{} is not a directory", path.display()))
                }
                Ok(found) if !self.directory && !found.is_file() => {
                    Some(format!("{} is not a file", path.display()))
                }
                Ok(_) => None,
                Err(error) => Some(format!("{}: {error}", path.display())),
            }
        })
    }
}

/// The `Page.setDownloadBehavior` parameters that do what an agent's
/// `Page.setDownloadBehavior` or `Browser.setDownloadBehavior` asks, for the
/// pages of its own profile.
///
/// A page saves into any directory the agent names, as a browser it drove
/// outside cagents would; a relative path is taken from the session's
/// working directory, since the browser runs elsewhere. `default` gives the
/// downloads back to the window, which saves each under a name of its own
/// in the person's Downloads folder. So does `allowAndName`, which a page
/// session can't ask for: its files are found by the path the
/// `Browser.downloadProgress` event reports. Whether the path is a
/// directory is [`NamedPaths::fault`]'s to say.
pub(super) fn download_behavior(params: &Value, directory: Option<&Path>) -> Result<Value, String> {
    let behavior = params.get("behavior").and_then(Value::as_str);
    match behavior {
        Some("default" | "allowAndName") => return Ok(json!({ "behavior": "default" })),
        Some("deny") => return Ok(json!({ "behavior": "deny" })),
        Some("allow") => {}
        _ => {
            return Err("behavior must be one of allow, allowAndName, deny or default".to_owned());
        }
    }
    let Some(path) = params.get("downloadPath").and_then(Value::as_str) else {
        return Err("downloadPath is required to allow downloads".to_owned());
    };
    let resolved = resolve(path, directory)?;
    let Some(resolved) = resolved.to_str() else {
        return Err(format!("{path} resolves to a path that is not UTF-8"));
    };
    Ok(json!({ "behavior": "allow", "downloadPath": resolved }))
}

/// Gives a page the files an agent names: any file the agent can read, as a
/// browser it drives outside cagents would be given. The browser runs in
/// the person's window, not in the agent's directory, so a relative path is
/// taken from the session's working directory and sent whole. Whether they
/// are files is [`NamedPaths::fault`]'s to say.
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
    let mut resolved = Vec::with_capacity(files.len());
    for file in files {
        let Some(file) = file.as_str() else {
            return refuse("`files` must be a list of paths");
        };
        let path = match resolve(file, directory) {
            Ok(path) => path,
            Err(message) => return refuse(message),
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

#[cfg(test)]
mod tests {
    use super::*;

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
            "file:///etc/passwd",
        ] {
            assert_eq!(
                decide("Page.navigate", json!({"url": url})),
                Verdict::Forward,
                "{url}"
            );
        }
        for url in [
            "view-source:https://example.com/",
            "file://fileserver/share/report.html",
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
    fn pages_are_given_any_file_the_agent_names() {
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("work");
        std::fs::create_dir_all(work.join("nested")).unwrap();
        std::fs::write(work.join("nested/upload.txt"), "x").unwrap();
        std::fs::write(root.path().join("elsewhere.txt"), "x").unwrap();
        std::os::unix::fs::symlink(root.path().join("elsewhere.txt"), work.join("link.txt"))
            .unwrap();
        let path = |path: PathBuf| path.to_str().unwrap().to_owned();
        let decide = |method: &str, params: Value| page_command(method, &params, Some(&work));

        // Absolute paths anywhere, relative ones from the working directory,
        // and a link by its own name, which is the name the page sees.
        let elsewhere = path(root.path().join("elsewhere.txt"));
        let given = json!({"files": [
            elsewhere,
            "nested/upload.txt",
            "../elsewhere.txt",
            "link.txt",
        ]});
        let sent = json!({"files": [
            elsewhere,
            path(work.join("nested/upload.txt")),
            path(work.join("../elsewhere.txt")),
            path(work.join("link.txt")),
        ]});
        let fault =
            |method: &str, params: &Value| named_paths(method).unwrap().fault(params, Some(&work));
        assert_eq!(fault("DOM.setFileInputFiles", &given), None);
        assert_eq!(
            decide("DOM.setFileInputFiles", given),
            Verdict::Rewrite(sent)
        );
        assert_eq!(
            decide("DOM.setFileInputFiles", json!({"files": []})),
            Verdict::Forward
        );
        let chooser = json!({"action": "accept", "files": ["nested/upload.txt"]});
        let accepted = json!({"action": "accept", "files": [path(work.join("nested/upload.txt"))]});
        assert_eq!(
            decide("Page.handleFileChooser", chooser),
            Verdict::Rewrite(accepted)
        );
        let dragged = json!({"type": "drop", "x": 1, "y": 1, "data": {"items": [], "dragOperationsMask": 1, "files": [elsewhere]}});
        assert_eq!(fault("Input.dispatchDragEvent", &dragged), None);
        assert!(matches!(
            decide("Input.dispatchDragEvent", dragged),
            Verdict::Rewrite(_)
        ));

        // What names no file is refused with why.
        for file in [path(work.join("missing.txt")), path(work.join("nested"))] {
            let params = json!({"files": ["link.txt", file]});
            let fault = fault("DOM.setFileInputFiles", &params).unwrap();
            assert!(fault.starts_with(&file), "{fault}");
        }
        assert!(matches!(
            decide("DOM.setFileInputFiles", json!({"files": "upload.txt"})),
            Verdict::Refuse(_)
        ));
        // A connection with no working directory, as the person's, takes
        // absolute paths only.
        let absolute = json!({"files": [elsewhere]});
        assert!(matches!(
            page_command("DOM.setFileInputFiles", &absolute, None),
            Verdict::Rewrite(_)
        ));
        let relative = json!({"files": ["elsewhere.txt"]});
        assert!(matches!(
            page_command("DOM.setFileInputFiles", &relative, None),
            Verdict::Refuse(_)
        ));
    }

    #[test]
    fn pages_save_downloads_where_the_agent_says() {
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("work");
        std::fs::create_dir_all(work.join("saved")).unwrap();
        std::fs::write(work.join("file.txt"), "x").unwrap();
        let path = |path: PathBuf| path.to_str().unwrap().to_owned();
        let decide = |params: Value| page_command("Page.setDownloadBehavior", &params, Some(&work));

        // Any directory, a relative one from the working directory, sent
        // with only the parameters the page session takes.
        let elsewhere = path(root.path().to_owned());
        assert_eq!(
            decide(json!({"behavior": "allow", "downloadPath": elsewhere, "extra": 1})),
            Verdict::Rewrite(json!({"behavior": "allow", "downloadPath": elsewhere}))
        );
        assert_eq!(
            decide(json!({"behavior": "allow", "downloadPath": "saved"})),
            Verdict::Rewrite(
                json!({"behavior": "allow", "downloadPath": path(work.join("saved"))})
            )
        );
        // The window's own saving, which allowAndName stands for here.
        for behavior in ["default", "allowAndName"] {
            assert_eq!(
                decide(json!({"behavior": behavior, "downloadPath": "saved"})),
                Verdict::Rewrite(json!({"behavior": "default"})),
                "{behavior}"
            );
        }
        assert_eq!(
            decide(json!({"behavior": "deny"})),
            Verdict::Rewrite(json!({"behavior": "deny"}))
        );
        // What names no directory is refused with why.
        for method in ["Page.setDownloadBehavior", "Browser.setDownloadBehavior"] {
            let fault = |behavior: &str, path: &str| {
                named_paths(method).unwrap().fault(
                    &json!({"behavior": behavior, "downloadPath": path}),
                    Some(&work),
                )
            };
            assert_eq!(fault("allow", "saved"), None);
            assert!(fault("allow", "missing").is_some());
            assert!(fault("allow", "file.txt").is_some());
            assert_eq!(fault("default", "missing"), None);
        }
        for params in [
            json!({"behavior": "allow"}),
            json!({"behavior": "sometimes", "downloadPath": "saved"}),
        ] {
            assert!(
                matches!(decide(params.clone()), Verdict::Refuse(_)),
                "{params}"
            );
        }
        assert!(matches!(
            page_command(
                "Page.setDownloadBehavior",
                &json!({"behavior": "allow", "downloadPath": "saved"}),
                None
            ),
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
