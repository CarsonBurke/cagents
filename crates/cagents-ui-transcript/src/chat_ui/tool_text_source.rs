//! Pure tool text reading and background preparation types.

use super::{prose_document, reader_source, syntax_fences, virtualized};
use crate::chat::{self, ItemContent};
use std::borrow::Cow;
use std::sync::Arc;

/// Maximum byte length eligible for syntax highlighting in tool/change views.
pub const HIGHLIGHT_LIMIT: usize = syntax_fences::MAX_BYTES;

/// This bounded digest is a hint, not proof of complete content identity.
/// Earlier bytes may differ while length and trailing bytes remain identical.
pub fn tail_digest(seed: u64, text: &str) -> u64 {
    const WINDOW: usize = 64;
    let bytes = text.as_bytes();
    let mut hash = seed ^ text.len() as u64;
    for byte in &bytes[bytes.len().saturating_sub(WINDOW)..] {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Language {
    Plain,
    Shell,
    Json,
    Diff,
}

impl Language {
    pub fn structured(text: &str) -> Self {
        if text.len() <= HIGHLIGHT_LIMIT
            && matches!(text.trim_start().as_bytes().first(), Some(b'{' | b'['))
            && serde_json::from_str::<serde_json::Value>(text).is_ok()
        {
            Self::Json
        } else {
            Self::Plain
        }
    }

    /// The highlighter's name for the language, where it is highlighted.
    pub fn token(self) -> Option<&'static str> {
        match self {
            Self::Plain => None,
            Self::Shell => Some("sh"),
            Self::Json => Some("json"),
            Self::Diff => Some("diff"),
        }
    }
}

/// A tool call's input as its detail shows, finds and copies it: readable
/// lines in place of the JSON a provider sent ([`chat::readable`]), or the
/// input as it came when it is not one whole JSON value.
pub fn tool_input(input: &str) -> (Cow<'_, str>, Language) {
    readable(input)
}

/// What a tool returned, read the way its input is: an MCP server's or a
/// coordination tool's JSON result reads as its values. Output that is not
/// one whole JSON value, such as an excerpt of a long one, is shown as it
/// came.
pub fn tool_output(output: &str) -> (Cow<'_, str>, Language) {
    match chat::readable::result(output) {
        Some(readable) => (Cow::Owned(readable), Language::Plain),
        None => (Cow::Borrowed(output), Language::structured(output)),
    }
}

fn readable(input: &str) -> (Cow<'_, str>, Language) {
    match chat::readable::readable(input) {
        Some(readable) => (
            Cow::Owned(readable.text),
            if readable.command {
                Language::Shell
            } else {
                Language::Plain
            },
        ),
        None => (Cow::Borrowed(input), Language::structured(input)),
    }
}

/// Immutable reader allocations can be built by a worker and shared through
/// disclosure changes. Native interaction state remains on the event thread.
#[derive(Clone)]
pub struct PreparedText {
    pub key: u64,
    pub language: Language,
    pub text: Arc<str>,
    pub source: reader_source::Source,
    pub lines: Option<virtualized::LineRanges>,
}

impl PreparedText {
    pub fn new(text: &str, language: Language) -> Self {
        let language = if text.len() > HIGHLIGHT_LIMIT {
            Language::Plain
        } else {
            language
        };
        let lines = (text.len() > prose_document::INLINE_CODE_BYTES)
            .then(|| virtualized::LineRanges::new(text));
        Self {
            key: tail_digest(language as u64, text),
            language,
            text: Arc::from(text),
            source: reader_source::Source::new(text),
            lines,
        }
    }
}

#[derive(Clone, Default)]
pub struct PreparedSources {
    pub input: Option<PreparedText>,
    pub output: Option<PreparedText>,
    pub patches: Vec<PreparedText>,
}

impl PreparedSources {
    pub fn new(content: &ItemContent) -> Self {
        match content {
            ItemContent::Command {
                command, output, ..
            } => Self {
                input: Some(PreparedText::new(command, Language::Shell)),
                output: Some(PreparedText::new(output, Language::structured(output))),
                ..Self::default()
            },
            ItemContent::Tool { input, output, .. } => Self {
                input: Some({
                    let (input, language) = tool_input(input);
                    PreparedText::new(&input, language)
                }),
                output: Some({
                    let (output, language) = tool_output(output);
                    PreparedText::new(&output, language)
                }),
                ..Self::default()
            },
            ItemContent::Changes { changes, .. } => Self {
                patches: changes
                    .iter()
                    .map(|change| PreparedText::new(&change.diff, Language::Diff))
                    .collect(),
                ..Self::default()
            },
            _ => Self::default(),
        }
    }
}
