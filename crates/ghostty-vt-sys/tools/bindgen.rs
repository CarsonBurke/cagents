//! Regenerates `src/bindings.rs` from a libghostty-vt release's headers.
//!
//! ```sh
//! cargo run -p ghostty-vt-sys --features bindgen-tool --bin ghostty-vt-bindgen -- \
//!     INCLUDE_DIR crates/ghostty-vt-sys/src/bindings.rs
//! ```
//!
//! INCLUDE_DIR holds `ghostty/vt.h`, such as the unpacked source tarball's
//! `include`. bindgen loads libclang when it runs. Names lose their `Ghostty`/`GHOSTTY_` prefix, and enumerations
//! become modules of constants without their variants' shared prefix, so
//! `GHOSTTY_TERMINAL_OPT_USERDATA` is `TerminalOption::USERDATA`.

use std::env;
use std::path::PathBuf;

use bindgen::EnumVariation;
use bindgen::callbacks::{EnumVariantValue, IntKind, ItemInfo, ItemKind, ParseCallbacks};

/// Enumerations whose variants' prefix is not their name in SHOUTY_SNAKE_CASE.
const PREFIXES: &[(&str, &str)] = &[
    ("GhosttyOptimizeMode", "GHOSTTY_OPTIMIZE"),
    ("GhosttyKeyEncoderOption", "GHOSTTY_KEY_ENCODER_OPT"),
    ("GhosttyMouseTrackingMode", "GHOSTTY_MOUSE_TRACKING"),
    ("GhosttyMouseEncoderOption", "GHOSTTY_MOUSE_ENCODER_OPT"),
    ("GhosttySgrAttributeTag", "GHOSTTY_SGR_ATTR"),
    ("GhosttyOscCommandData", "GHOSTTY_OSC_DATA"),
    ("GhosttyOscCommandType", "GHOSTTY_OSC_COMMAND"),
    ("GhosttyTerminalOption", "GHOSTTY_TERMINAL_OPT"),
    (
        "GhosttyTerminalScrollViewportTag",
        "GHOSTTY_TERMINAL_SCROLL_VIEWPORT",
    ),
    ("GhosttyStyleColorTag", "GHOSTTY_STYLE_COLOR"),
    ("GhosttyRowSemanticPrompt", "GHOSTTY_ROW_SEMANTIC"),
    ("GhosttyCellSemanticContent", "GHOSTTY_CELL_SEMANTIC"),
    ("GhosttyCellContentTag", "GHOSTTY_CELL_CONTENT"),
    ("GhosttySizeReportStyle", "GHOSTTY_SIZE_REPORT"),
    ("GhosttyModeReportState", "GHOSTTY_MODE_REPORT"),
    ("GhosttyFocusEvent", "GHOSTTY_FOCUS"),
    ("GhosttyResult", "GHOSTTY"),
    (
        "GhosttyKittyGraphicsImageData",
        "GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA",
    ),
    (
        "GhosttyKittyGraphicsPlacementIteratorOption",
        "GHOSTTY_KITTY_GRAPHICS_PLACEMENT_ITERATOR_OPT",
    ),
    ("GhosttyOscOption", "GHOSTTY_OSC_OPT"),
    (
        "GhosttyTerminalUnknownSequenceTag",
        "GHOSTTY_TERMINAL_UNKNOWN_SEQUENCE",
    ),
    ("GhosttySemanticPromptKind", "GHOSTTY_SEMANTIC_PROMPT"),
    (
        "GhosttySemanticPromptPromptKind",
        "GHOSTTY_SEMANTIC_PROMPT_PROMPT",
    ),
    (
        "GhosttyTerminalResizeWindowTag",
        "GHOSTTY_TERMINAL_RESIZE_WINDOW",
    ),
    ("GhosttyFormatterOption", "GHOSTTY_FORMATTER_OPT"),
    ("GhosttyRenderStateOption", "GHOSTTY_RENDER_STATE_OPT"),
    (
        "GhosttyRenderStateRowOption",
        "GHOSTTY_RENDER_STATE_ROW_OPT",
    ),
    ("GhosttySysOption", "GHOSTTY_SYS_OPT"),
    ("GhosttySearchOption", "GHOSTTY_SEARCH_OPT"),
    (
        "GhosttySnapshotDecoderOption",
        "GHOSTTY_SNAPSHOT_DECODER_OPT",
    ),
    (
        "GhosttySelectionGestureEventOption",
        "GHOSTTY_SELECTION_GESTURE_EVENT_OPT",
    ),
];

fn main() {
    let usage = "usage: ghostty-vt-bindgen INCLUDE_DIR OUTPUT";
    let mut args = env::args_os().skip(1).map(PathBuf::from);
    let (include, out) = (args.next().expect(usage), args.next().expect(usage));
    let header = include.join("ghostty/vt.h");
    assert!(header.is_file(), "{} does not exist", header.display());
    bindgen::Builder::default()
        .header(header.to_string_lossy())
        .clang_arg(format!("-I{}", include.display()))
        // Declare the functions as linked statically, as the build links them.
        .clang_arg("-DGHOSTTY_STATIC")
        .allowlist_function("ghostty_.*")
        .allowlist_type("Ghostty.*")
        .allowlist_var("GHOSTTY_.*")
        // Evaluate the macros bindgen cannot parse alone, such as the style
        // flags, which cast to their typedef.
        .clang_macro_fallback()
        .generate_cstr(true)
        .derive_default(true)
        .size_t_is_usize(true)
        .default_enum_style(EnumVariation::ModuleConsts)
        .parse_callbacks(Box::new(Names))
        .generate()
        .expect("generate bindings from ghostty/vt.h")
        .write_to_file(&out)
        .unwrap_or_else(|error| panic!("write {}: {error}", out.display()));
}

#[derive(Debug)]
struct Names;

impl ParseCallbacks for Names {
    fn item_name(&self, item: ItemInfo) -> Option<String> {
        let prefix = match item.kind {
            // Renaming a function would make bindgen emit a `link_name`.
            ItemKind::Function => return None,
            ItemKind::Var => "GHOSTTY_",
            _ => "Ghostty",
        };
        Some(item.name.trim_start_matches(prefix).to_owned())
    }

    fn enum_variant_name(
        &self,
        enum_name: Option<&str>,
        variant: &str,
        _value: EnumVariantValue,
    ) -> Option<String> {
        let enum_name = enum_name?;
        let prefix = PREFIXES
            .iter()
            .find(|(name, _)| *name == enum_name)
            .map_or_else(
                || shouty_snake(enum_name),
                |(_, prefix)| (*prefix).to_owned(),
            );
        let Some(name) = variant.strip_prefix(&prefix) else {
            panic!("{variant} does not start with {prefix}; add {enum_name}'s prefix to PREFIXES");
        };
        Some(name.trim_start_matches('_').to_owned())
    }

    fn process_comment(&self, comment: &str) -> Option<String> {
        // Doxygen directives are not rustdoc: keep what a directive says, such
        // as a parameter's description, fence its code, and drop the
        // directives that only group.
        let mut out = Vec::new();
        for line in comment.lines() {
            let Some(directive) = line.trim_start().strip_prefix('@') else {
                out.push(line.to_owned());
                continue;
            };
            let (name, rest) = directive.split_once(' ').unwrap_or((directive, ""));
            // `param[out]` is a `param`.
            match name.split('[').next().unwrap_or(name) {
                "param" | "tparam" => {
                    let (parameter, text) =
                        rest.trim().split_once(' ').unwrap_or((rest.trim(), ""));
                    out.push(format!("- `{parameter}`: {}", text.trim()));
                }
                "return" | "returns" | "retval" => out.push(format!("Returns {}", rest.trim())),
                "code" => out.push("```c".to_owned()),
                "endcode" => out.push("```".to_owned()),
                "note" | "warning" | "brief" | "details" | "see" | "sa" => {
                    out.push(rest.trim().to_owned());
                }
                _ => {}
            }
        }
        Some(out.join("\n"))
    }

    fn int_macro(&self, name: &str, _value: i64) -> Option<IntKind> {
        if name.starts_with("GHOSTTY_DA_") || name.starts_with("GHOSTTY_MODS_") {
            Some(IntKind::U16)
        } else if name.starts_with("GHOSTTY_KITTY_KEY_") || name.starts_with("GHOSTTY_COLOR_NAMED_")
        {
            Some(IntKind::U8)
        } else {
            None
        }
    }
}

/// `GhosttyKeyAction` becomes `GHOSTTY_KEY_ACTION`.
fn shouty_snake(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 8);
    let chars: Vec<char> = name.chars().collect();
    for (index, &c) in chars.iter().enumerate() {
        let next_lower = chars.get(index + 1).is_some_and(|next| next.is_lowercase());
        if c.is_uppercase()
            && index > 0
            && (chars[index - 1].is_lowercase()
                || chars[index - 1].is_ascii_digit()
                || (chars[index - 1].is_uppercase() && next_lower))
        {
            out.push('_');
        }
        out.push(c.to_ascii_uppercase());
    }
    out
}
