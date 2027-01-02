//! Literal user text preparation and bounded previews.

use super::{markdown, quotes};
use crate::chat;
use std::sync::atomic::{AtomicBool, Ordering};

pub const QUEUE_PREVIEW_BYTES: usize = 480;
/// Maximum lines shown before a collapsed session notice expands.
pub const NOTICE_LINES: usize = 3;
/// Maximum characters shown before a collapsed session notice expands.
pub const NOTICE_CHARS: usize = 480;

/// Called once at explicit local submission, or for an already bounded
/// provider queue source. Views receive this small immutable string.
///
/// Quoted lines are left to the row's hover; a message of them alone is
/// named by them.
pub fn queue_preview(text: &str) -> String {
    let (quotes, words) = quotes::parts(text);
    let names;
    let text = if words.trim().is_empty() {
        names = quotes
            .iter()
            .map(quotes::Quote::name)
            .collect::<Vec<_>>()
            .join("; ");
        &names
    } else {
        words.trim()
    };
    text[..text.floor_char_boundary(QUEUE_PREVIEW_BYTES)].to_owned()
}

#[derive(Clone, Copy)]
pub enum PreviewPolicy {
    User,
    Notice,
}

/// The part of a sent message's row that its `index`th quote is.
pub fn quote_part(index: usize) -> String {
    format!("{QUOTE_PART}{index}")
}

const QUOTE_PART: &str = "quote-";

/// Which quote `part` is, if [`quote_part`] named it.
pub fn quote_index(part: &str) -> Option<usize> {
    part.strip_prefix(QUOTE_PART)?.parse().ok()
}

/// The block of a message's text that its `index`th quote's lines are, for
/// selection and Find.
pub fn quote_path(index: usize) -> [u32; 2] {
    [10, index as u32]
}

pub struct Prepared {
    /// The text in full, without the lines it quotes.
    pub full: markdown::Text,
    preview: markdown::Text,
    /// There is more to show than the preview has.
    pub long: bool,
    /// The lines it quotes, which their chips show.
    pub quotes: Vec<quotes::Quote>,
    #[cfg(any(test, feature = "test-support"))]
    pub created_on: std::thread::ThreadId,
}

impl Prepared {
    pub fn new(body: &str, cancelled: &AtomicBool) -> Result<Box<Self>, String> {
        Self::with_policy(body, PreviewPolicy::User, cancelled)
    }
    pub fn with_policy(
        body: &str,
        policy: PreviewPolicy,
        cancelled: &AtomicBool,
    ) -> Result<Box<Self>, String> {
        let check = || {
            if cancelled.load(Ordering::Acquire) {
                Err("Message loading was cancelled.".to_owned())
            } else {
                Ok(())
            }
        };
        check()?;
        let mut quotes = Vec::new();
        let mut body = body;
        let (preview, long) = match policy {
            PreviewPolicy::User => {
                let words;
                (quotes, words) = quotes::parts(body);
                if !quotes.is_empty() {
                    body = words.trim();
                }
                preview(body)
            }
            PreviewPolicy::Notice => {
                let long = body.lines().take(NOTICE_LINES + 1).count() > NOTICE_LINES
                    || body.chars().nth(NOTICE_CHARS).is_some();
                (
                    if long {
                        body.lines()
                            .take(NOTICE_LINES)
                            .collect::<Vec<_>>()
                            .join("\n")
                            .chars()
                            .take(NOTICE_CHARS)
                            .collect()
                    } else {
                        String::new()
                    },
                    long,
                )
            }
        };
        let full = markdown::Text::literal(body.to_owned());
        full.plain();
        check()?;
        full.plain_prefixes();
        let preview = if long {
            markdown::Text::literal(preview)
        } else {
            full.clone()
        };
        preview.plain();
        preview.plain_prefixes();
        check()?;
        Ok(Box::new(Self {
            full,
            preview,
            long,
            quotes,
            #[cfg(any(test, feature = "test-support"))]
            created_on: std::thread::current().id(),
        }))
    }
    /// Whether it has nothing to show beside the chips of its quotes.
    pub fn only_quotes(&self) -> bool {
        !self.quotes.is_empty() && self.full.is_empty()
    }
    pub fn shown(&self, expanded: bool) -> &markdown::Text {
        if !self.long || expanded {
            &self.full
        } else {
            &self.preview
        }
    }
    pub fn retained_bytes(&self) -> usize {
        // Exposed literal raw/plain backing, not allocator or renderer totals.
        self.full.len().saturating_mul(2)
            + if self.long {
                self.preview.len().saturating_mul(2)
            } else {
                0
            }
            + self
                .quotes
                .iter()
                .map(quotes::Quote::retained_bytes)
                .sum::<usize>()
    }
}

/// What a sent message shows while it is folded, and whether it folds. One for
/// a chat that has its bot's instructions shows what came with the trigger, and
/// folds what cagents says to the agent, which stands before that.
pub fn preview(body: &str) -> (String, bool) {
    match chat::run_again::came(body) {
        Some(came) => (beginning(&came).0, true),
        None => beginning(body),
    }
}

/// The old preview semantics with a hard bound on the bytes inspected/copied.
/// More than 2000 characters is already long. Otherwise the complete source
/// has at most 8000 UTF-8 bytes and the line count is bounded as well.
/// A collapsed first-12-line preview removes at most twelve CR characters;
/// 2024 source characters therefore contain its first 2000 output characters.
fn beginning(body: &str) -> (String, bool) {
    let long = body.chars().take(2001).count() > 2000 || body.lines().take(13).count() > 12;
    if !long {
        return (body.to_owned(), false);
    }
    let bounded: String = body.chars().take(2024).collect();
    let preview = bounded
        .lines()
        .take(12)
        .collect::<Vec<_>>()
        .join("\n")
        .chars()
        .take(2000)
        .collect();
    (preview, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    const QUOTE: &str = "About src/a.rs:3, in the staged changes:\n\n```rs\nlet a = 1;\n```\n\n";

    /// A bot's run in a chat that has its instructions opens with what is new,
    /// and can be read whole.
    #[test]
    fn another_run_of_a_bot_shows_what_came_with_it() {
        let never = AtomicBool::new(false);
        let sent = chat::run_again::of(uuid::Uuid::nil(), None);
        let prompt = Prepared::new(&sent, &never).unwrap();
        assert!(prompt.long);
        assert_eq!(
            &*prompt.shown(false).plain(),
            "Next run, with the same instructions"
        );
        assert_eq!(&*prompt.shown(true).plain(), sent);
    }

    /// A sent message leaves what it quotes to its chips, also opened whole.
    #[test]
    fn a_sent_message_leaves_its_quotes_to_their_chips() {
        let never = AtomicBool::new(false);
        let asked = format!("{QUOTE}Why one?");
        let prompt = Prepared::new(&asked, &never).unwrap();
        assert!(!prompt.long && !prompt.only_quotes());
        assert_eq!(prompt.quotes.len(), 1);
        assert_eq!(&*prompt.shown(false).plain(), "Why one?");
        assert_eq!(&*prompt.shown(true).plain(), "Why one?");

        let question = "One line of a long question.\n".repeat(20);
        let long = Prepared::new(&format!("{QUOTE}{question}"), &never).unwrap();
        assert!(long.long);
        assert_eq!(&*long.shown(false).plain(), super::preview(&question).0);
        assert_eq!(&*long.shown(true).plain(), question.trim());

        let alone = Prepared::new(QUOTE.trim_end(), &never).unwrap();
        assert!(alone.only_quotes());
        let plain = Prepared::new("Just words", &never).unwrap();
        assert!(!plain.long && !plain.only_quotes());
        assert_eq!(&*plain.shown(false).plain(), "Just words");
    }

    #[test]
    fn a_waiting_message_reads_by_its_words_and_else_by_what_it_quotes() {
        assert_eq!(queue_preview(&format!("{QUOTE}Why one?\n")), "Why one?");
        assert_eq!(queue_preview(QUOTE), "src/a.rs, line 3, staged");
    }

    #[test]
    fn bounded_preview_matches_literal_legacy_semantics_at_unicode_and_crlf_boundaries() {
        for body in [
            String::new(),
            "literal **not bold** [no link](https://invalid.test)".into(),
            "x".repeat(2000),
            "x".repeat(2001),
            "👩‍💻".repeat(1000),
            "line\r\n".repeat(12),
            "line\r\n".repeat(13),
            "\r\n".repeat(1000),
            format!("{}\r\n{}", "x".repeat(1999), "z".repeat(4096)),
            format!("{}\r\n{}", "x".repeat(2000), "z".repeat(4096)),
            format!("{}\n{}", "line\r\n".repeat(11), "x".repeat(65_536)),
            "\r".repeat(65_536),
        ] {
            let long = body.lines().count() > 12 || body.chars().count() > 2000;
            let legacy = if long {
                body.lines()
                    .take(12)
                    .collect::<Vec<_>>()
                    .join("\n")
                    .chars()
                    .take(2000)
                    .collect()
            } else {
                body.clone()
            };
            assert_eq!(preview(&body), (legacy, long));
        }
    }
}
