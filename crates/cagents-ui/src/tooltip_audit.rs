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
//! later is covered without being named here. It stands in the application,
//! whose tests a change to nearly any of those crates runs already.
//!
//! test-plan reads: crates/cagents-ui*/src/*.rs crates/ceditor/src/*.rs

use std::ops::Range;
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
    "file_label",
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
        } else if bytes[index..].starts_with(b"/*") {
            // Rust's block comments nest, and a quote inside one is prose.
            let mut depth = 0usize;
            loop {
                if bytes[index..].starts_with(b"/*") {
                    depth += 1;
                    code[index..index + 2].fill(b' ');
                    index += 2;
                } else if bytes[index..].starts_with(b"*/") {
                    depth -= 1;
                    code[index..index + 2].fill(b' ');
                    index += 2;
                } else {
                    if bytes[index] != b'\n' {
                        code[index] = b' ';
                    }
                    index += 1;
                }
                if depth == 0 || index >= bytes.len() {
                    break;
                }
            }
        } else if let Some(hashes) = raw_string_at(bytes, index) {
            // r#"..."#: its contents may hold quotes, so it ends only at a
            // quote followed by as many hashes.
            let open = index + 1 + hashes;
            let close: Vec<u8> = std::iter::once(b'"')
                .chain(std::iter::repeat_n(b'#', hashes))
                .collect();
            let end = bytes[open + 1..]
                .windows(close.len())
                .position(|window| window == close.as_slice())
                .map_or(bytes.len(), |offset| open + 1 + offset);
            for byte in &mut code[open + 1..end] {
                if *byte != b'\n' {
                    *byte = b' ';
                }
            }
            index = (end + close.len()).min(bytes.len());
        } else if bytes[index] == b'"' {
            index += 1;
            while index < bytes.len() && bytes[index] != b'"' {
                let skip = if bytes[index] == b'\\' { 2 } else { 1 };
                for byte in &mut code[index..(index + skip).min(bytes.len())] {
                    if *byte != b'\n' {
                        *byte = b' ';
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

/// The number of hashes of a raw string opening at `index`, such as 1 for
/// `r#"`, or `None` when no raw string opens there.
fn raw_string_at(bytes: &[u8], index: usize) -> Option<usize> {
    if bytes[index] != b'r'
        || index > 0 && (bytes[index - 1].is_ascii_alphanumeric() || bytes[index - 1] == b'_')
    {
        return None;
    }
    let hashes = bytes[index + 1..]
        .iter()
        .take_while(|&&byte| byte == b'#')
        .count();
    (bytes.get(index + 1 + hashes) == Some(&b'"')).then_some(hashes)
}

/// The byte ranges of every `#[cfg(test)]` item in `code`: a test module
/// wherever it sits, a test-only function, field or statement. Shipped code
/// after a test module is still audited.
fn test_items(code: &str) -> Vec<std::ops::Range<usize>> {
    const MARK: &str = "#[cfg(test)]";
    let bytes = code.as_bytes();
    let mut items = Vec::new();
    let mut from = 0;
    while let Some(found) = code[from..].find(MARK) {
        let start = from + found;
        let mut depth = 0isize;
        let mut end = code.len();
        for (index, byte) in bytes.iter().enumerate().skip(start + MARK.len()) {
            match byte {
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => {
                    depth -= 1;
                    // The block around a test-only field or statement closed.
                    if depth < 0 {
                        end = index;
                        break;
                    }
                    // The item's own braces closed.
                    if depth == 0 && *byte == b'}' {
                        end = index + 1;
                        break;
                    }
                }
                b';' | b',' if depth == 0 => {
                    end = index + 1;
                    break;
                }
                _ => {}
            }
        }
        items.push(start..end);
        from = end.max(start + MARK.len());
    }
    items
}

/// `text` with `ranges` blanked, newlines kept so lines still line up.
fn blank(text: &str, ranges: &[std::ops::Range<usize>]) -> String {
    let mut bytes = text.as_bytes().to_vec();
    for range in ranges {
        for byte in &mut bytes[range.clone()] {
            if *byte != b'\n' {
                *byte = b' ';
            }
        }
    }
    String::from_utf8(bytes).expect("blanking keeps ASCII boundaries")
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

/// The name and the body's span of the innermost function around `at`.
fn enclosing_function(code: &str, at: usize) -> Option<(&str, Range<usize>)> {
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
                                return Some((name, open..open + offset));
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

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !(c.is_alphanumeric() || c == '_'))
}

fn mentions(text: &str, names: &[&str]) -> bool {
    words(text).any(|word| names.contains(&word))
}

fn line_of(code: &str, at: usize) -> usize {
    code[..at].matches('\n').count() + 1
}

/// Where the statement starting at `start` ends: its `;`, or the end of the
/// block it closes.
fn statement_end(code: &str, start: usize, limit: usize) -> usize {
    let mut depth = 0isize;
    for (index, byte) in code.as_bytes()[start..limit].iter().enumerate() {
        match byte {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                depth -= 1;
                if depth < 0 {
                    return start + index;
                }
            }
            b';' if depth == 0 => return start + index,
            _ => {}
        }
    }
    limit
}

/// The `let` statements in `body`, as the name each binds and the span of
/// the value it binds.
fn bindings(code: &str, body: Range<usize>) -> Vec<(&str, Range<usize>)> {
    let bytes = code.as_bytes();
    code[body.clone()]
        .match_indices("let ")
        .map(|(offset, _)| body.start + offset)
        .filter(|&at| !(bytes[at - 1].is_ascii_alphanumeric() || bytes[at - 1] == b'_'))
        .filter_map(|at| {
            let mut pattern = code[at + 4..].trim_start();
            pattern = pattern.strip_prefix("mut ").unwrap_or(pattern);
            let name = words(pattern).next().filter(|name| !name.is_empty())?;
            let equals = at + code[at..].find('=')?;
            let end = statement_end(code, equals + 1, body.end);
            Some((name, equals + 1..end))
        })
        .collect()
}

/// The spans of the arguments of every tooltip call in `body`, such as
/// `interaction::tooltip(..)`, `tooltip_above(..)` or cosmic's own.
fn tooltip_arguments(code: &str, body: Range<usize>) -> Vec<Range<usize>> {
    let bytes = code.as_bytes();
    code[body.clone()]
        .match_indices("tooltip")
        .filter_map(|(offset, _)| {
            let mut open = body.start + offset + "tooltip".len();
            while open < body.end && (bytes[open].is_ascii_alphanumeric() || bytes[open] == b'_') {
                open += 1;
            }
            (bytes.get(open) == Some(&b'(')).then(|| {
                let inside = arguments(code, open);
                open + 1..open + 1 + inside.len()
            })
        })
        .collect()
}

/// Whether the control built at `at` reaches a tooltip in its function:
/// built inside a tooltip's arguments, or bound to a name, perhaps rebound
/// by later statements, that one of them takes.
fn reaches_a_tooltip(code: &str, body: Range<usize>, at: usize) -> bool {
    let tips = tooltip_arguments(code, body.clone());
    if tips.iter().any(|tip| tip.contains(&at)) {
        return true;
    }
    let bindings = bindings(code, body);
    let Some((name, value)) = bindings
        .iter()
        .filter(|(_, value)| value.contains(&at))
        .min_by_key(|(_, value)| value.len())
    else {
        return false;
    };
    let mut names = vec![*name];
    for (later, later_value) in bindings.iter().filter(|(_, later)| later.start > value.end) {
        if mentions(&code[later_value.clone()], &names) {
            names.push(later);
        }
    }
    tips.iter()
        .any(|tip| tip.start > value.end && mentions(&code[tip.clone()], &names))
}

/// Whether a custom button's content is a glyph and no words: its content
/// argument, or the value of the name it was given. A value built from other
/// names is not read further, since one of them may be the words.
fn glyph_only_content(code: &str, body: Range<usize>, at: usize) -> bool {
    let content = arguments(code, at + "button::custom".len()).trim();
    let glyph_only = |text: &str| mentions(text, GLYPH) && !mentions(text, TEXT);
    if !content.chars().all(|c| c.is_alphanumeric() || c == '_') {
        return glyph_only(content);
    }
    let earlier: Vec<(&str, Range<usize>)> = bindings(code, body)
        .into_iter()
        .filter(|(_, value)| value.end < at)
        .collect();
    let names: Vec<&str> = earlier.iter().map(|(name, _)| *name).collect();
    earlier
        .iter()
        .rev()
        .find(|(name, _)| *name == content)
        .is_some_and(|(_, value)| {
            let value = &code[value.clone()];
            glyph_only(value) && !mentions(value, &names)
        })
}

/// The icon-only controls in one file's shipped code that reach no tooltip.
fn unnamed_controls(source: &str) -> Vec<(usize, String)> {
    let code = code_only(source);
    let code = blank(&code, &test_items(&code));
    let mut calls: Vec<usize> = ICON_ONLY
        .iter()
        .flat_map(|pattern| code.match_indices(pattern).map(|(at, _)| at))
        .collect();
    calls.extend(
        code.match_indices("button::custom(")
            .map(|(at, _)| at)
            .filter(|&at| {
                let Some((_, body)) = enclosing_function(&code, at) else {
                    return false;
                };
                glyph_only_content(&code, body, at)
            }),
    );
    calls.sort_unstable();
    calls
        .into_iter()
        // A definition, not a call.
        .filter(|&at| !code[..at].trim_end().ends_with("fn"))
        .filter_map(|at| {
            let (function, body) = enclosing_function(&code, at)?;
            (!CONSTRUCTORS.contains(&function) && !reaches_a_tooltip(&code, body, at))
                .then(|| (line_of(&code, at), function.to_owned()))
        })
        .collect()
}

/// Every chord a user can rebind, on either platform: a label that spells
/// one out goes stale when it is.
fn rebindable_chords() -> Vec<String> {
    use crate::settings::{KeyboardShortcuts, ShortcutPlatform};
    let mut chords: Vec<String> = [ShortcutPlatform::Linux, ShortcutPlatform::MacOs]
        .into_iter()
        .flat_map(|platform| {
            let shortcuts = KeyboardShortcuts::for_platform(platform);
            shortcuts
                .actions()
                .into_iter()
                .flatten()
                .cloned()
                .collect::<Vec<_>>()
        })
        .collect();
    chords.sort();
    chords.dedup();
    chords
}

/// Whether `text` names `chord` as a whole, so `Ctrl+A` is not read in
/// `Ctrl+Alt+Left`.
fn names_chord(text: &str, chord: &str) -> bool {
    let joins = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '+');
    text.match_indices(chord).any(|(at, _)| {
        !joins(text[..at].chars().next_back()) && !joins(text[at + chord.len()..].chars().next())
    })
}

/// The quoted labels in one file's shipped code that spell out a chord: a
/// closing parenthetical such as "New tab (Ctrl+T)", or any label naming a
/// chord the user can rebind, such as "Press Ctrl+M to pick a model". A
/// string that is a chord alone, such as "Alt+Left", is a binding the code
/// dispatches from, and a fixed key the user cannot rebind may be described.
fn spelled_chords(source: &str, rebindable: &[String]) -> Vec<(usize, String)> {
    const MODIFIERS: &[&str] = &["Ctrl+", "Cmd+", "Alt+", "Option+", "Shift+", "Super+"];
    const KEYS: &[&str] = &["Escape", "Enter", "Esc"];
    let code = code_only(source);
    let code = blank(&code, &test_items(&code));
    // code_only keeps each string's quotes and blanks what is between them,
    // comments and test code included, so the quotes pair up.
    let quotes: Vec<usize> = code.match_indices('"').map(|(at, _)| at).collect();
    quotes
        .chunks_exact(2)
        .filter_map(|pair| {
            let text = source[pair[0] + 1..pair[1]].trim();
            let parenthetical = MODIFIERS
                .iter()
                .any(|modifier| text.contains(&format!("({modifier}")))
                || KEYS.iter().any(|key| text.contains(&format!("({key})")));
            let label =
                text.contains(' ') && rebindable.iter().any(|chord| names_chord(text, chord));
            (parenthetical || label).then(|| (line_of(&code, pair[0]), text.to_owned()))
        })
        .collect()
}

/// Every icon-only control is built where a tooltip takes it.
#[test]
fn every_icon_only_control_has_a_tooltip() {
    let unnamed: Vec<String> = ui_sources()
        .iter()
        .flat_map(|path| {
            let source = std::fs::read_to_string(path).unwrap();
            unnamed_controls(&source)
                .into_iter()
                .map(move |(line, function)| format!("{}:{line} in fn {function}", path.display()))
        })
        .collect();
    assert!(
        unnamed.is_empty(),
        "these icon-only controls reach no tooltip; build them with \
         ui_controls::icon_button(icon, label) or pass them to interaction::tooltip:\n{}",
        unnamed.join("\n")
    );
}

/// No label spells out a chord, which a rebind would leave stale; a tooltip
/// shows the bound chord through `IconButton::shortcut` or `RichTip::shortcut`.
#[test]
fn no_label_spells_out_its_shortcut() {
    let rebindable = rebindable_chords();
    assert!(rebindable.iter().any(|chord| chord == "Ctrl+M"));
    let spelled: Vec<String> = ui_sources()
        .iter()
        // A program's command-line help describes its default keys.
        .filter(|path| !path.ends_with("main.rs"))
        .flat_map(|path| {
            let source = std::fs::read_to_string(path).unwrap();
            spelled_chords(&source, &rebindable)
                .into_iter()
                .map(move |(line, text)| format!("{}:{line}: {text}", path.display()))
        })
        .collect();
    assert!(
        spelled.is_empty(),
        "these labels spell out a chord; show the bound one with .shortcut(..):\n{}",
        spelled.join("\n")
    );
}

#[test]
fn the_audit_sees_unnamed_glyphs_and_passes_named_ones() {
    let unnamed = "fn bare() -> Element<'_, M> {\n    widget::button::custom(widget::icon(Icon::Close.handle())).into()\n}\n";
    assert_eq!(unnamed_controls(unnamed), [(2, "bare".to_owned())]);

    // A tooltip elsewhere in the function names nothing.
    let elsewhere = "fn two() -> Row<'_, M> {\n    let named = interaction::tooltip(widget::button::icon(Icon::Copy), \"Copy\");\n    let bare = widget::button::icon(Icon::Close);\n    row![named, bare]\n}\n";
    assert_eq!(unnamed_controls(elsewhere), [(3, "two".to_owned())]);

    // A content bound to a name is still read.
    let bound = "fn bound() -> Element<'_, M> {\n    let glyph = widget::icon(Icon::Close.handle());\n    widget::button::custom(glyph).into()\n}\n";
    assert_eq!(unnamed_controls(bound), [(3, "bound".to_owned())]);

    // Bound, rebound, then passed to a tooltip.
    let rebound = "fn rebound() -> Element<'_, M> {\n    let close = widget::button::custom(widget::icon(Icon::Close.handle()));\n    let close = close.on_press(M::Close);\n    interaction::tooltip_above(close, \"Close\")\n}\n";
    assert!(unnamed_controls(rebound).is_empty());

    // Words in a string are not code.
    let quoted = "fn quoted() -> B { let _ = \"tooltip(\"; widget::button::icon(x) }";
    assert_eq!(unnamed_controls(quoted), [(1, "quoted".to_owned())]);

    // Shipped code after a test module is audited; the module is not.
    let after_tests = "#[cfg(test)]\nmod tests {\n    fn fixture() { widget::button::icon(x); }\n}\n\nfn shipped() -> B { widget::button::icon(x) }\n";
    assert_eq!(unnamed_controls(after_tests), [(6, "shipped".to_owned())]);

    // A block comment's lone quote does not open a string.
    let commented =
        "/* a \" /* nested */ quote */\nfn commented() -> B { widget::button::icon(x) }\n";
    assert_eq!(unnamed_controls(commented), [(2, "commented".to_owned())]);
}

#[test]
fn the_audit_sees_a_chord_in_a_label_and_passes_a_chord_alone() {
    let source = "const BACK: &str = \"Alt+Left\";\nfn hint() { text(\"Press Ctrl+M to pick a model\"); tip(\"New tab (Ctrl+T)\"); tip(\"Close (Escape)\"); }\nfn fixed() { text(\"Ctrl+Enter sends\"); text(\"Ctrl+Alt+Left moves\"); }\n// \"Comment (Ctrl+X)\"\n";
    let spelled = spelled_chords(source, &["Ctrl+M".to_owned(), "Ctrl+A".to_owned()]);
    assert_eq!(
        spelled.iter().map(|(line, _)| *line).collect::<Vec<_>>(),
        [2, 2, 2]
    );
}
