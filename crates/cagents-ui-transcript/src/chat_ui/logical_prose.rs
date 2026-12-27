//! Bounded Markdown rows and link reference rows for a long message that
//! cannot be presented whole.

use super::{markdown, markdown_source};
use crate::chat::{self, ItemContent};
use std::collections::HashMap;
use std::sync::Arc;

pub mod page;
pub mod references;

pub use page::{FenceContext, FenceRewrite, Page, PrefixScan, ROW_BYTES, Row, Scan};
pub use references::ReferenceRows;

/// The identity a complete read is valid for. An append keeps it, so a read
/// made before an append still supplies the prefix.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Key {
    pub cache: uuid::Uuid,
    pub token: u64,
    pub revision: u64,
}

impl Key {
    pub fn of(source: &chat::TextCopySource) -> Option<Self> {
        (source.scope == chat::TextCopyScope::Conversation).then_some(Self {
            cache: source.cache,
            token: source.token,
            revision: source.revision,
        })
    }
}

/// Presentation context for a row starting inside a fenced block. Its source
/// remains the verbatim byte slice, including when copied or extended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Fence {
    marker: u8,
    length: usize,
    indent: u8,
    language: [u8; 32],
    language_len: u8,
}

impl Fence {
    pub fn write_opener(self, text: &mut String) {
        text.extend(std::iter::repeat_n(' ', self.indent as usize));
        text.extend(std::iter::repeat_n(char::from(self.marker), self.length));
        if let Ok(language) = std::str::from_utf8(&self.language[..self.language_len as usize]) {
            text.push_str(language);
        }
        text.push('\n');
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seam {
    Paragraph,
    Forced,
}

pub fn text(item: &chat::Item) -> Option<(&str, bool, chat::Phase)> {
    match &item.content {
        ItemContent::Text {
            text,
            thinking,
            phase,
        } => Some((text, *thinking, *phase)),
        _ => None,
    }
}
