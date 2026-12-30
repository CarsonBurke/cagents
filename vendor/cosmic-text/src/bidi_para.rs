// SPDX-License-Identifier: MIT OR Apache-2.0

use alloc::vec::Vec;
use unicode_bidi::ParagraphInfo;

/// Whether `c` is a `Paragraph_Separator`, `BidiClass::B` (various newline characters).
///
/// cagents: there are seven, so finding them in a text needs no lookup in the
/// table of classes for each of its characters.
pub(crate) const fn separates_paragraphs(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{1c}'..='\u{1e}' | '\u{85}' | '\u{2029}')
}

/// An iterator over the paragraphs in the input text.
/// It is equivalent to [`core::str::Lines`] but follows `unicode-bidi` behaviour.
#[derive(Debug)]
pub struct BidiParagraphs<'text> {
    text: &'text str,
    info: alloc::vec::IntoIter<ParagraphInfo>,
}

impl<'text> BidiParagraphs<'text> {
    /// Create an iterator with optimized paragraph detection.
    /// This version avoids `BidiInfo` allocation.
    pub fn new(text: &'text str) -> Self {
        // Fast path for simple ASCII text - just split on newlines
        if text.is_ascii()
            && !text
                .chars()
                .any(|c| c.is_ascii_control() && c != '\n' && c != '\r' && c != '\t')
        {
            // For simple ASCII, we can avoid `BidiInfo` entirely
            // Create minimal ParagraphInfo entries for each line
            let mut paragraphs = Vec::new();
            let mut start = 0;

            for (i, c) in text.char_indices() {
                if c == '\n' {
                    paragraphs.push(ParagraphInfo {
                        range: start..i,
                        level: unicode_bidi::Level::ltr(),
                    });
                    start = i + 1;
                }
            }

            // Add final paragraph if text doesn't end with newline
            if start < text.len() {
                paragraphs.push(ParagraphInfo {
                    range: start..text.len(),
                    level: unicode_bidi::Level::ltr(),
                });
            }

            let info = paragraphs.into_iter();
            Self { text, info }
        } else {
            // cagents: a paragraph ends with its separator, which is all that
            // is asked of `BidiInfo` here. Its analysis of the whole text ran
            // where `FontSystem::contain` could not catch a panic in it.
            let mut paragraphs = Vec::new();
            let mut start = 0;
            for (i, c) in text.char_indices() {
                if separates_paragraphs(c) {
                    let end = i + c.len_utf8();
                    paragraphs.push(ParagraphInfo {
                        range: start..end,
                        level: unicode_bidi::Level::ltr(),
                    });
                    start = end;
                }
            }
            if start < text.len() {
                paragraphs.push(ParagraphInfo {
                    range: start..text.len(),
                    level: unicode_bidi::Level::ltr(),
                });
            }

            let info = paragraphs.into_iter();
            Self { text, info }
        }
    }
}

impl<'text> Iterator for BidiParagraphs<'text> {
    type Item = &'text str;

    fn next(&mut self) -> Option<Self::Item> {
        let para = self.info.next()?;
        let paragraph = &self.text[para.range];
        // `para.range` includes the newline that splits the line, so remove it if present
        let mut char_indices = paragraph.char_indices();
        char_indices
            .next_back()
            .and_then(|(i, c)| separates_paragraphs(c).then_some(i))
            .map_or(Some(paragraph), |i| Some(&paragraph[0..i]))
    }
}
