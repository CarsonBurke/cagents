//! Leaves the lines that credit an AI out of a commit message GitHub
//! proposes, by the list `scripts/land-pr` goes by too.

#[cfg(any(feature = "host", test))]
use std::sync::LazyLock;

#[cfg(any(feature = "host", test))]
use regex::{RegexSet, RegexSetBuilder};

#[cfg(any(feature = "host", test))]
static CREDITS: LazyLock<RegexSet> = LazyLock::new(|| {
    let mut lines = include_str!("ai_credit.txt")
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'));
    let names = format!("({})", lines.next().expect("the names come first"));
    RegexSetBuilder::new(lines.map(|line| line.replace("{ai}", &names)))
        .case_insensitive(true)
        .build()
        .expect("each line is a regular expression")
});

/// `message` without those lines or the gaps they would leave, and the lines,
/// each once.
#[cfg(any(feature = "host", test))]
pub(super) fn left_out(message: &str) -> (String, Vec<String>) {
    let mut kept: Vec<&str> = Vec::new();
    let mut left_out: Vec<String> = Vec::new();
    for line in message.lines() {
        if CREDITS.is_match(line) {
            let line = line.trim();
            if !left_out.iter().any(|other| other == line) {
                left_out.push(line.to_owned());
            }
            continue;
        }
        let line = line.trim_end();
        if !line.is_empty() || kept.last().is_some_and(|last| !last.is_empty()) {
            kept.push(line);
        }
    }
    while kept.last().is_some_and(|last| last.is_empty()) {
        kept.pop();
    }
    if left_out.is_empty() {
        // Nothing to leave out, so it stays word for word as GitHub has it.
        return (message.to_owned(), left_out);
    }
    (kept.join("\n"), left_out)
}

/// `message` with `lines` at its end, among its trailers if it ends in some.
pub fn put_back(message: &str, lines: &[String]) -> String {
    let message = message.trim_end();
    let ends_in_trailer = message
        .lines()
        .next_back()
        .and_then(|line| line.split_once(": "))
        .is_some_and(|(name, _)| {
            name.contains('-') && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        });
    let gap = match message {
        "" => "",
        _ if ends_in_trailer => "\n",
        _ => "\n\n",
    };
    format!("{message}{gap}{}", lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_lines_that_credit_an_ai_are_left_out() {
        let message = "* fix: strip Claude trailers\n\n\
            written by Codex users, who asked for it\n\n\
            Co-authored-by: Ann Lee <ann@example.com>\n\
            Co-Authored-By: Claude Opus <noreply@example.com>\n\n\
            \u{1F916} Generated with [Claude Code](https://example.com)\n\n\
            * fix: b\n\n\
            Co-Authored-By: Claude Opus <noreply@example.com>\n\
            Assisted-by: GPT-5";
        let (kept, credits) = left_out(message);
        assert_eq!(
            kept,
            "* fix: strip Claude trailers\n\n\
             written by Codex users, who asked for it\n\n\
             Co-authored-by: Ann Lee <ann@example.com>\n\n\
             * fix: b"
        );
        assert_eq!(
            credits,
            [
                "Co-Authored-By: Claude Opus <noreply@example.com>",
                "\u{1F916} Generated with [Claude Code](https://example.com)",
                "Assisted-by: GPT-5",
            ]
        );
    }

    #[test]
    fn a_message_without_them_stays_word_for_word() {
        let message = "One  \n\n\nCo-authored-by: Claudette Roy <c@example.com>\n";
        assert_eq!(left_out(message), (message.to_owned(), Vec::new()));
        assert_eq!(left_out(""), (String::new(), Vec::new()));
    }

    #[test]
    fn what_was_left_out_goes_back_among_the_trailers() {
        let credit = ["Co-authored-by: Claude <c@example.com>".to_owned()];
        for (message, whole) in [
            ("", "Co-authored-by: Claude <c@example.com>"),
            (
                "Why: it broke\n",
                "Why: it broke\n\nCo-authored-by: Claude <c@example.com>",
            ),
            (
                "Text\n\nSigned-off-by: Ann",
                "Text\n\nSigned-off-by: Ann\nCo-authored-by: Claude <c@example.com>",
            ),
        ] {
            assert_eq!(put_back(message, &credit), whole);
        }
    }
}
