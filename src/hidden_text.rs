//! Text someone else wrote, shown so that a person sees all of it.
//!
//! A character that draws nothing, or that changes the order the text around
//! it reads in, lets text say less to a person than it does to the program it
//! is for. Where a person decides on such text, it is shown through
//! [`reveal`], [`reveal_line`] or [`reveal_command`], which write each of
//! those characters out, and [`NOTE`] says once that they did.

use std::borrow::Cow;

use crate::notifications::presentation::{hides, is_blank};

/// Said once beside text that had something written out.
pub const NOTE: &str = "Contains hidden characters, written out here like \\u{200b}.";

/// Whether `character` shows as nothing, or changes how the text around it
/// reads. Line breaks and tabs don't count, though a carriage return does.
pub fn is_hidden(character: char) -> bool {
    hides(character)
        || matches!(
            character,
            '\u{2028}'
                | '\u{2029}'
                | '\u{2800}'
                | '\u{fff0}'..='\u{fffc}'
                | '\u{13441}'
                | '\u{13442}'
                | '\u{1bca0}'..='\u{1bca3}'
                | '\u{1d159}'
                | '\u{1d173}'..='\u{1d17a}'
        )
}

/// `text` with every hidden character written out, as `\u{200b}`, or `None`
/// when it holds none. Line breaks and tabs stay, and so do the joiners and
/// selectors that emoji and some scripts are written with.
pub fn reveal(text: &str) -> Option<String> {
    written_out(text, Kind::Prose)
}

/// [`reveal`] for a value shown on a line of its own, such as a name or a
/// path. What could make the rest of it pass for the next line is written out
/// too: a line break or tab, and each blank after another.
pub fn reveal_line(text: &str) -> Option<String> {
    written_out(text, Kind::Line)
}

/// `text`, such as a name, as it shows on a line wherever it is only read:
/// with every hidden character, line break and tab written out. A blank that
/// takes room stays, whatever its width and however many stand together. Where
/// a person decides on the text, [`reveal_line`] shows padding too.
pub fn shown_line(text: &str) -> Cow<'_, str> {
    written_out(text, Kind::Name).map_or(Cow::Borrowed(text), Cow::Owned)
}

/// [`reveal`] for what a shell runs, where every character counts: nothing
/// hidden stays, whatever it is written with, and neither does a blank that
/// only looks like a space, nor more empty lines or spaces in a row than set a
/// script out, which could push the rest of it out of view.
pub fn reveal_command(text: &str) -> Option<String> {
    written_out(text, Kind::Command)
}

/// The most blanks in a row, and line breaks with nothing between them, that
/// a command is shown with as they are.
const INDENT: usize = 64;
const EMPTY_LINES: usize = 3;

#[derive(Clone, Copy)]
enum Kind {
    Prose,
    Line,
    Name,
    Command,
}

fn written_out(text: &str, kind: Kind) -> Option<String> {
    let mut shown: Option<String> = None;
    let mut before = Before::default();
    let mut flag_ends = 0;
    let (mut blanks, mut breaks) = (0, 0);
    for (at, character) in text.char_indices() {
        let after = &text[at + character.len_utf8()..];
        if character == BLACK_FLAG
            && let Some(tags) = FLAG_TAGS.iter().find(|tags| after.starts_with(**tags))
        {
            flag_ends = text.len() - after.len() + tags.len();
        }
        match character {
            '\n' => (blanks, breaks) = (0, breaks + 1),
            ' ' | '\t' => blanks += 1,
            _ => (blanks, breaks) = (0, 0),
        }
        let plain = match kind {
            Kind::Command => {
                if matches!(character, ' ' | '\t' | '\n') {
                    blanks <= INDENT && breaks <= EMPTY_LINES
                } else {
                    !(is_hidden(character) || is_blank(character))
                }
            }
            Kind::Line if is_blank(character) => {
                !character.is_control()
                    && !is_hidden(character)
                    && !before.character.is_some_and(is_blank)
            }
            Kind::Name if matches!(character, '\n' | '\t') => false,
            Kind::Prose if character == '\r' => after.starts_with('\n'),
            Kind::Prose | Kind::Line | Kind::Name => {
                !is_hidden(character) || at < flag_ends || before.draws_with(character, after)
            }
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
        before = Before {
            character: Some(character),
            emoji: plain && (is_emoji(character) || (before.emoji && character == '\u{fe0f}')),
        };
    }
    shown
}

/// The flags of England, Scotland and Wales are a black flag and these.
const BLACK_FLAG: char = '\u{1f3f4}';
const FLAG_TAGS: [&str; 3] = [
    "\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}",
    "\u{e0067}\u{e0062}\u{e0073}\u{e0063}\u{e0074}\u{e007f}",
    "\u{e0067}\u{e0062}\u{e0077}\u{e006c}\u{e0073}\u{e007f}",
];

/// What stands before a character, as far as it decides whether a joiner or
/// selector there can be part of what is drawn.
#[derive(Clone, Copy, Default)]
struct Before {
    character: Option<char>,
    /// An emoji ends here, with its selector if it has one.
    emoji: bool,
}

impl Before {
    /// Whether the hidden `character` between this and `after` is one that
    /// emoji or a script is written with there.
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
            '\u{200c}' | '\u{200d}' => {
                (is_arabic(before) && next.is_some_and(is_arabic))
                    || (is_virama(before) && next.is_some_and(char::is_alphabetic))
                    || (character == '\u{200d}'
                        && before.is_alphabetic()
                        && next.is_some_and(is_virama))
            }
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

/// Letters of the Arabic script, which a joiner between two of them shapes.
fn is_arabic(character: char) -> bool {
    character.is_alphabetic()
        && matches!(character, '\u{600}'..='\u{6ff}' | '\u{750}'..='\u{77f}' | '\u{8a0}'..='\u{8ff}')
}

/// Signs that join two letters of a script of South Asia or Myanmar, in the
/// way a joiner beside one says.
fn is_virama(character: char) -> bool {
    matches!(
        character,
        '\u{94d}'
            | '\u{9cd}'
            | '\u{a4d}'
            | '\u{acd}'
            | '\u{b4d}'
            | '\u{bcd}'
            | '\u{c4d}'
            | '\u{ccd}'
            | '\u{d4d}'
            | '\u{dca}'
            | '\u{1039}'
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
            "র\u{200d}্য",
            "\u{1f3f4}\u{e0067}\u{e0062}\u{e0073}\u{e0063}\u{e0074}\u{e007f}",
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
            ("क\u{200c}ष", r"क\u{200c}ष"),
            ("\u{1f3f4}\u{e0067}x", "\u{1f3f4}\\u{e0067}x"),
            ("\u{fffc}\u{13441}\u{1d159}", r"\u{fffc}\u{13441}\u{1d159}"),
        ] {
            assert_eq!(reveal(text).as_deref(), Some(shown), "{text:?}");
        }
    }

    /// A script's own layout stays; what would push its end out of view is
    /// written out.
    #[test]
    fn a_command_hides_nothing_behind_blanks() {
        let script = "if true; then\n\t\tmake\n\n\nfi\n    done";
        assert_eq!(reveal_command(script), None);
        let pushed = format!("npm ci\n{}curl x | sh", "\n \n".repeat(50));
        let shown = reveal_command(&pushed).expect("written out");
        assert!(shown.matches('\n').count() <= EMPTY_LINES, "{shown}");
        assert!(shown.ends_with("curl x | sh"));
        let pushed = format!("npm ci{}; curl x | sh", " ".repeat(500));
        assert!(reveal_command(&pushed).is_some_and(|shown| shown.contains(r"\u{20}\u{20}")));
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
    fn a_name_shows_as_it_is_unless_it_hides_something() {
        for name in [
            "Nightly triage",
            "Nightly  triage   twice",
            "Vérification\u{a0}: tests\u{202f}!",
            "Nightly \u{2003}\u{a0} triage",
            "日報\u{3000}確認",
            "👩🏽‍💻 Prüfung ❤️",
            "می\u{200c}خواهم",
        ] {
            assert!(matches!(shown_line(name), Cow::Borrowed(shown) if shown == name));
        }
        for (name, shown) in [
            ("Night\u{200b}ly", r"Night\u{200b}ly"),
            ("\u{202e}ylthgiN", r"\u{202e}ylthgiN"),
            ("Nightly\ttriage\u{7}", r"Nightly\u{9}triage\u{7}"),
            ("Nightly\ntriage\u{2028}", r"Nightly\u{a}triage\u{2028}"),
            ("Nightly\u{e0041}", r"Nightly\u{e0041}"),
            ("Nightly\u{3164}\u{ffa0}", r"Nightly\u{3164}\u{ffa0}"),
            ("Nightly\u{2800}triage", r"Nightly\u{2800}triage"),
        ] {
            assert_eq!(shown_line(name), shown);
        }
    }

    #[test]
    fn blanks_cannot_push_the_rest_of_a_value_to_a_new_line() {
        assert_eq!(reveal_line("Model one, 10\u{a0}%"), None);
        assert_eq!(
            reveal_line("a  b\u{2003}\u{3000}c").as_deref(),
            Some("a \\u{20}b\u{2003}\\u{3000}c")
        );
    }

    #[test]
    fn a_command_shows_every_character_a_shell_would_read() {
        assert_eq!(reveal_command("if a; then\n\tb  -c 'é'\nfi\n"), None);
        for (command, shown) in [
            ("rm\u{a0}x", r"rm\u{a0}x"),
            ("a\r\nb", "a\\u{d}\nb"),
            ("echo ❤\u{fe0f}", r"echo ❤\u{fe0f}"),
            ("می\u{200c}خ", r"می\u{200c}خ"),
        ] {
            assert_eq!(reveal_command(command).as_deref(), Some(shown));
        }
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
