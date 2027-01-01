//! How math is written in Markdown: its delimiters, and when a dollar sign
//! is a price or a shell variable instead.

use std::borrow::Cow;

use crate::markdown_source::{CRLF, LINE};

/// The delimiters a formula was written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delimiters {
    /// `$…$`
    Dollar,
    /// `$$…$$`
    Dollars,
    /// `\(…\)`
    Parentheses,
    /// `\[…\]`
    Brackets,
}

impl Delimiters {
    /// What the parser read as the math `tex`, which
    /// [`markdown_source`](crate::markdown_source) hands over in dollar signs
    /// around TeX's own delimiters when those were written: the delimiters it
    /// was written in, and the TeX between them.
    pub fn of(tex: &str, display: bool) -> (Self, &str) {
        let (open, close, written, dollars) = if display {
            ("\\[", "\\]", Self::Brackets, Self::Dollars)
        } else {
            ("\\(", "\\)", Self::Parentheses, Self::Dollar)
        };
        tex.strip_prefix(open)
            .and_then(|tex| tex.strip_suffix(close))
            .map_or((dollars, tex), |inner| (written, inner))
    }

    fn open(self) -> &'static str {
        match self {
            Self::Dollar => "$",
            Self::Dollars => "$$",
            Self::Parentheses => "\\(",
            Self::Brackets => "\\[",
        }
    }

    fn close(self) -> &'static str {
        match self {
            Self::Dollar => "$",
            Self::Dollars => "$$",
            Self::Parentheses => "\\)",
            Self::Brackets => "\\]",
        }
    }

    /// `tex` in these delimiters, as it was written.
    pub fn around(self, tex: &str) -> String {
        format!("{}{tex}{}", self.open(), self.close())
    }

    /// Whether `tex` in these delimiters is math, with `next` following it.
    ///
    /// A closing dollar sign straight before a digit is a price, as in "from
    /// $5 to $10" written "$5-$10" (Pandoc's rule), and one straight before a
    /// name is a shell variable, as in "$PATH:$HOME". Before a brace or a
    /// parenthesis a shell expansion is likelier, except for a single-letter
    /// function followed by its argument, as in "$f$(x)".
    pub fn hold_math(self, tex: &str, next: Option<char>) -> bool {
        self != Self::Dollar
            || next.is_none_or(|next| match next {
                '{' | '_' => false,
                '(' => tex.starts_with(char::is_alphabetic) && tex.chars().nth(1).is_none(),
                _ => !next.is_alphanumeric(),
            })
    }
}

/// `tex` with the line ends back that
/// [`markdown_source`](crate::markdown_source) put on one line.
pub fn lines(tex: Cow<'_, str>) -> Cow<'_, str> {
    if !tex.contains([LINE, CRLF]) {
        return tex;
    }
    let mut lines = String::with_capacity(tex.len() + 4);
    for character in tex.chars() {
        match character {
            LINE => lines.push('\n'),
            CRLF => lines.push_str("\r\n"),
            _ => lines.push(character),
        }
    }
    Cow::Owned(lines)
}

/// The characters of `tex` on one line, as a formula's box is laid out over
/// them, and Find and selection read them.
pub fn on_one_line(tex: &str) -> impl Iterator<Item = char> + '_ {
    tex.trim().chars().map(|character| {
        if character.is_whitespace() {
            ' '
        } else {
            character
        }
    })
}
