//! A source audit that keeps icon-only controls from shipping unnamed.
//!
//! A control that shows a glyph and no words says what it does only in its
//! tooltip, and a tooltip that writes its shortcut into the label goes stale
//! the moment someone rebinds it. [`crate::ui_controls::icon_button`] needs a
//! label and shows the bound chord through `.shortcut(..)` or `.chord(..)`,
//! so the audit only has to watch the ways around it: the toolkit's own icon
//! button, the sidebar's centered icon targets, a custom button whose content
//! is a glyph alone, and a chord spelled out inside a label.
//!
//! It reads every UI crate's sources, so a crate split off the application
//! later is covered without being named here.

use std::path::{Path, PathBuf};

/// Constructors of a control that is a glyph alone. Each call must sit in a
/// function that gives the control a tooltip.
const ICON_ONLY: &[&str] = &[
    "button::icon(",
    "centered_icon_button(",
    "centered_icon_handle_button(",
];

/// Calls that make a custom button's content say something in words.
const TEXT: &[&str] = &[
    "text",
    "body",
    "caption",
    "heading",
    "title",
    "fade_text",
    "FadeText",
    "labelled",
    "row_label",
    "label",
    "key_caps",
    "count_badge",
];

/// Calls that make a custom button's content a glyph.
const GLYPH: &[&str] = &[
    "icon",
    "passive_icon",
    "Icon",
    "status_mark",
    "attention_mark",
    "status_glyph",
];

/// The constructors above are themselves built from icon-only parts; their
/// own bodies are where the tooltip is left to the caller.
const CONSTRUCTORS: &[&str] = &["centered_icon_button", "centered_icon_handle_button"];

fn ui_sources() -> Vec<PathBuf> {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut roots: Vec<PathBuf> = std::fs::read_dir(&crates)
        .expect("the workspace's crates")
        .filter_map(Result::ok)
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.starts_with("cagents-ui") || name == "ceditor"
        })
        .map(|entry| entry.path().join("src"))
        .filter(|path| path.is_dir())
        .collect();
    roots.sort();
    assert!(
        roots
            .iter()
            .any(|root| root.ends_with("cagents-ui-kit/src")),
        "the audit reads this crate"
    );
    let mut files = Vec::new();
    while let Some(directory) = roots.pop() {
        for entry in std::fs::read_dir(&directory)
            .unwrap()
            .filter_map(Result::ok)
        {
            let path = entry.path();
            if path.is_dir() {
                if path.file_name().is_some_and(|name| name != "tests") {
                    roots.push(path);
                }
            } else if path.extension().is_some_and(|extension| extension == "rs")
                && !path.file_name().is_some_and(|name| {
                    let name = name.to_string_lossy();
                    // Test files, and this audit, whose fixtures are what it
                    // looks for.
                    name.contains("test") || name == "tooltip_audit.rs"
                })
            {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

/// `source` with comments and string contents blanked, byte for byte, so
/// positions still line up and a word inside a string is not code.
fn code_only(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut code = bytes.to_vec();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index..].starts_with(b"//") {
            while index < bytes.len() && bytes[index] != b'\n' {
                code[index] = b' ';
                index += 1;
            }
        } else if bytes[index] == b'"' {
            index += 1;
            while index < bytes.len() && bytes[index] != b'"' {
                let skip = if bytes[index] == b'\\' { 2 } else { 1 };
                for blank in index..(index + skip).min(bytes.len()) {
                    if code[blank] != b'\n' {
                        code[blank] = b' ';
                    }
                }
                index += skip;
            }
            index += 1;
        } else if bytes[index] == b'\'' && bytes.get(index + 2) == Some(&b'\'') {
            // A character literal such as '(' would unbalance the parentheses.
            code[index + 1] = b' ';
            index += 3;
        } else {
            index += 1;
        }
    }
    String::from_utf8(code).expect("blanking keeps ASCII boundaries")
}

/// Where the test module starts, past which nothing is shipped.
fn shipped_end(code: &str) -> usize {
    code.find("#[cfg(test)]\nmod tests").unwrap_or(code.len())
}

/// The text between the parentheses opened at `open`.
fn arguments(code: &str, open: usize) -> &str {
    let mut depth = 0usize;
    for (offset, byte) in code.as_bytes()[open..].iter().enumerate() {
        match byte {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return &code[open + 1..open + offset];
                }
            }
            _ => {}
        }
    }
    &code[open..]
}

/// The name and body of the innermost function around `at`.
fn enclosing_function(code: &str, at: usize) -> Option<(&str, &str)> {
    let mut search = &code[..at];
    while let Some(start) = search.rfind("fn ") {
        let name: &str = code[start + 3..]
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .next()
            .unwrap_or("");
        let open = code[start..].find('{').map(|offset| start + offset);
        if let Some(open) = open {
            let mut depth = 0usize;
            for (offset, byte) in code.as_bytes()[open..].iter().enumerate() {
                match byte {
                    b'{' => depth += 1,
                    b'}' => {
                        depth -= 1;
                        if depth == 0 {
                            if open + offset > at {
                                return Some((name, &code[open..open + offset]));
                            }
                            break;
                        }
                    }
                    _ => {}
                }
            }
        }
        search = &code[..start];
    }
    None
}

fn mentions(text: &str, words: &[&str]) -> bool {
    text.split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .any(|word| words.contains(&word))
}

fn line_of(code: &str, at: usize) -> usize {
    code[..at].matches('\n').count() + 1
}

/// Every icon-only control is built in a function that gives it a tooltip.
#[test]
fn every_icon_only_control_has_a_tooltip() {
    let mut unnamed = Vec::new();
    for path in ui_sources() {
        let source = std::fs::read_to_string(&path).unwrap();
        let code = code_only(&source);
        let end = shipped_end(&code);
        let mut calls: Vec<usize> = ICON_ONLY
            .iter()
            .flat_map(|pattern| code[..end].match_indices(pattern).map(|(at, _)| at))
            .collect();
        calls.extend(
            code[..end]
                .match_indices("button::custom(")
                .map(|(at, _)| at)
                .filter(|at| {
                    let content = arguments(&code, at + "button::custom".len());
                    mentions(content, GLYPH) && !mentions(content, TEXT)
                }),
        );
        for at in calls {
            // A definition, not a call.
            if code[..at].trim_end().ends_with("fn") {
                continue;
            }
            let Some((function, body)) = enclosing_function(&code, at) else {
                continue;
            };
            if CONSTRUCTORS.contains(&function) || body.contains("tooltip") {
                continue;
            }
            unnamed.push(format!(
                "{}:{} in fn {function}",
                path.display(),
                line_of(&code, at)
            ));
        }
    }
    assert!(
        unnamed.is_empty(),
        "these icon-only controls have no tooltip; build them with \
         ui_controls::icon_button(icon, label) or wrap them in interaction::tooltip:\n{}",
        unnamed.join("\n")
    );
}

/// No label spells out a chord, which a rebind would leave stale; a tooltip
/// shows the bound chord through `IconButton::shortcut` or `RichTip::shortcut`.
#[test]
fn no_label_spells_out_its_shortcut() {
    const KEYS: &[&str] = &[
        "Ctrl+", "Cmd+", "Alt+", "Option+", "Shift+", "Super+", "Escape)", "Enter)",
    ];
    let mut spelled = Vec::new();
    for path in ui_sources() {
        let source = std::fs::read_to_string(&path).unwrap();
        let end = shipped_end(&code_only(&source));
        for (number, line) in source[..end].lines().enumerate() {
            if line.trim_start().starts_with("//") {
                continue;
            }
            // A label's closing parenthetical, such as "New tab (Ctrl+T)".
            let quoted = line.split('"').skip(1).step_by(2);
            if quoted
                .into_iter()
                .any(|text| KEYS.iter().any(|key| text.contains(&format!("({key}"))))
            {
                spelled.push(format!(
                    "{}:{}: {}",
                    path.display(),
                    number + 1,
                    line.trim()
                ));
            }
        }
    }
    assert!(
        spelled.is_empty(),
        "these labels spell out a chord; show the bound one with .shortcut(..):\n{}",
        spelled.join("\n")
    );
}

#[test]
fn the_audit_sees_an_unnamed_glyph_and_passes_a_named_one() {
    let unnamed = "fn bare() -> Element<'_, M> {\n    widget::button::custom(widget::icon(Icon::Close.handle())).into()\n}\n";
    let code = code_only(unnamed);
    let at = code.find("button::custom(").unwrap();
    let content = arguments(&code, at + "button::custom".len());
    assert!(mentions(content, GLYPH) && !mentions(content, TEXT));
    let (name, body) = enclosing_function(&code, at).unwrap();
    assert_eq!(name, "bare");
    assert!(!body.contains("tooltip"));

    let named = "fn named() -> Element<'_, M> {\n    let close = widget::button::custom(widget::icon(Icon::Close.handle()));\n    interaction::tooltip(close, \"Close\")\n}\n";
    let code = code_only(named);
    let at = code.find("button::custom(").unwrap();
    assert!(enclosing_function(&code, at).unwrap().1.contains("tooltip"));

    // Words in a string are not code: "Close (tooltip)" names nothing.
    let quoted = code_only("fn quoted() { let _ = \"tooltip\"; widget::button::icon(x) }");
    let at = quoted.find("button::icon(").unwrap();
    assert!(
        !enclosing_function(&quoted, at)
            .unwrap()
            .1
            .contains("tooltip")
    );
}
