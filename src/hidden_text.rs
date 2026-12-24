//! Text someone else wrote, shown so that a person sees all of it.
//!
//! A character that draws nothing, or that changes the order the text around
//! it reads in, lets text say less to a person than it does to the program it
//! is for. Where a person decides on such text, [`reveal`] writes each of
//! those characters out, and [`NOTE`] says once that it did.

use crate::notifications::presentation::hides;

/// Said once beside text that [`reveal`] or [`reveal_line`] changed.
pub const NOTE: &str =
    "Contains characters that don't show. They are written out here, such as \\u{200b}.";

/// Whether `character` shows as nothing, or changes how the text around it
/// reads. Line breaks and tabs don't count, though a carriage return does.
pub fn is_hidden(character: char) -> bool {
    hides(character)
        || matches!(
            character,
            '\u{2028}'
                | '\u{2029}'
                | '\u{2800}'
                | '\u{fff0}'..='\u{fffb}'
                | '\u{1bca0}'..='\u{1bca3}'
                | '\u{1d173}'..='\u{1d17a}'
        )
}

/// `text` with every hidden character written out, as `\u{200b}`, or `None`
/// when it holds none. Line breaks and tabs stay, and so do the joiners and
/// selectors that emoji and some scripts are written with, where they are
/// part of what is drawn.
pub fn reveal(text: &str) -> Option<String> {
    written_out(text, false)
}

/// [`reveal`] for a value shown on a line of its own, such as a name or a
/// path: a line break or tab in it, which could pass for the next line of
/// what is shown, is written out too.
pub fn reveal_line(text: &str) -> Option<String> {
    written_out(text, true)
}

fn written_out(text: &str, one_line: bool) -> Option<String> {
    let mut shown: Option<String> = None;
    let mut before = Before::default();
    for (at, character) in text.char_indices() {
        let after = &text[at + character.len_utf8()..];
        let plain = match character {
            '\n' | '\t' => !one_line,
            '\r' => !one_line && after.starts_with('\n'),
            _ => !is_hidden(character) || before.draws_with(character, after),
        };
        if plain {
            if let Some(shown) = &mut shown {
                shown.push(character);
            }
        } else {
            shown
                .get_or_insert_with(|| text[..at].to_owned())
                .extend(character.escape_unicode());
        }
        before = before.then(character, plain);
    }
    shown
}

/// What stands before a character, as far as it decides whether a joiner or
/// selector there is part of what is drawn.
#[derive(Clone, Copy, Default)]
struct Before {
    character: Option<char>,
    /// An emoji ends here, with its selector if it has one.
    emoji: bool,
}

impl Before {
    fn then(self, character: char, plain: bool) -> Self {
        Self {
            character: plain.then_some(character),
            emoji: plain && (is_emoji(character) || (self.emoji && character == '\u{fe0f}')),
        }
    }

    /// Whether the hidden `character` between this and `after` only shapes
    /// what is drawn.
    fn draws_with(self, character: char, after: &str) -> bool {
        let Some(before) = self.character else {
            return false;
        };
        let next = after.chars().next();
        match character {
            '\u{fe0e}' | '\u{fe0f}' => {
                is_emoji(before)
                    || (matches!(before, '0'..='9' | '#' | '*') && next == Some('\u{20e3}'))
            }
            '\u{200d}' if self.emoji => next.is_some_and(is_emoji),
            '\u{200c}' | '\u{200d}' => is_joining(before) && next.is_some_and(is_joining),
            _ => false,
        }
    }
}

/// Characters drawn as emoji, alone or with a selector.
fn is_emoji(character: char) -> bool {
    matches!(
        character,
        '\u{a9}'
            | '\u{ae}'
            | '\u{203c}'
            | '\u{2049}'
            | '\u{2122}'
            | '\u{2139}'
            | '\u{2194}'..='\u{21aa}'
            | '\u{231a}'..='\u{23ff}'
            | '\u{24c2}'
            | '\u{25aa}'..='\u{27bf}'
            | '\u{2934}'
            | '\u{2935}'
            | '\u{2b05}'..='\u{2b55}'
            | '\u{3030}'
            | '\u{303d}'
            | '\u{3297}'
            | '\u{3299}'
            | '\u{1f000}'..='\u{1faff}'
    )
}

/// Characters of the scripts whose spelling uses joiners: Arabic, Syriac, the
/// scripts of India and Sri Lanka, Myanmar, Khmer and Mongolian.
fn is_joining(character: char) -> bool {
    !is_hidden(character)
        && matches!(
            character,
            '\u{600}'..='\u{77f}'
                | '\u{8a0}'..='\u{dff}'
                | '\u{1000}'..='\u{109f}'
                | '\u{1780}'..='\u{18af}'
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_that_shows_whole_is_left_as_it_is() {
        for text in [
            "",
            "Read the issues.\n\n\t- then stop\r\n",
            "Prüfe die Änderungen, 日本語 και עברית",
            "✅ ❤️ ❤️‍🔥 👩🏽‍💻 🏳️‍🌈 1️⃣ 🇨🇦",
            "می\u{200c}خواهم",
            "क्\u{200d}ष",
        ] {
            assert_eq!(reveal(text), None, "{text:?}");
        }
        assert_eq!(reveal_line("~/Projects/été ✅"), None);
    }

    #[test]
    fn every_hidden_character_is_written_out_where_it_stands() {
        for (text, shown) in [
            ("a\u{200b}b", r"a\u{200b}b"),
            ("a\u{0}\u{1b}[8mb", r"a\u{0}\u{1b}[8mb"),
            ("run \u{202e}txt.sh", r"run \u{202e}txt.sh"),
            ("ok\u{e0041}\u{e007f}", r"ok\u{e0041}\u{e007f}"),
            ("one\rtwo", r"one\u{d}two"),
            ("one\u{2028}two\u{85}", r"one\u{2028}two\u{85}"),
            ("\u{feff}\u{3164}\u{2800}", r"\u{feff}\u{3164}\u{2800}"),
            // Joiners and selectors where nothing is drawn with them.
            ("pass\u{200d}word", r"pass\u{200d}word"),
            ("a\u{fe0f}", r"a\u{fe0f}"),
            ("1\u{fe0f}", r"1\u{fe0f}"),
            ("✅\u{200d}", r"✅\u{200d}"),
            ("✅\u{200d}x", r"✅\u{200d}x"),
            ("❤\u{fe0f}\u{fe0f}", "❤\u{fe0f}\\u{fe0f}"),
            ("✅\u{e0101}", r"✅\u{e0101}"),
            ("م\u{200c}\u{200c}م", r"م\u{200c}\u{200c}م"),
        ] {
            assert_eq!(reveal(text).as_deref(), Some(shown), "{text:?}");
        }
    }

    #[test]
    fn a_value_on_its_own_line_stays_on_it() {
        let text = "src\nPermissions: Ask\tfirst\r\n";
        assert_eq!(reveal(text), None);
        assert_eq!(
            reveal_line(text).as_deref(),
            Some(r"src\u{a}Permissions: Ask\u{9}first\u{d}\u{a}")
        );
    }

    #[test]
    fn what_is_written_out_holds_nothing_hidden() {
        let all: String = ('\0'..=char::MAX).filter(|c| is_hidden(*c)).collect();
        let shown = reveal(&all).unwrap();
        assert!(!shown.chars().any(is_hidden));
        assert_eq!(reveal(&shown), None);
        assert!(!NOTE.chars().any(is_hidden));
    }
}
