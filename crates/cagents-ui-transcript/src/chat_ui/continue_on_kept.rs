//! Whether another copy of a conversation still has a message.

use crate::chat::{self, ItemContent};

/// A message as it can be recognized in another copy of its conversation,
/// however the agent repeats it: it can run several parts together, and keeps
/// a picture without its file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Said {
    words: String,
    files: usize,
}

impl Said {
    /// The message that `items` are the parts of.
    pub fn of<'a>(items: impl IntoIterator<Item = &'a chat::Item>) -> Self {
        let mut said = Self {
            words: String::new(),
            files: 0,
        };
        for item in items {
            match &item.content {
                ItemContent::Text { text, .. } => said.words.extend(text.split_whitespace()),
                ItemContent::Image { .. } => said.files += 1,
                _ => {}
            }
        }
        said
    }
}

/// Whether `after` still has the message at `message` in `before`, both being
/// messages of one conversation from the oldest on. The same words sent
/// earlier are another message, so it is there only where they come as often
/// as before: since the last other message both have, and in all where
/// `complete` says that nothing of `after` is missing.
pub fn still_there<T: PartialEq>(
    before: &[T],
    message: usize,
    after: &[T],
    complete: bool,
) -> bool {
    let Some(asked) = before.get(message) else {
        return false;
    };
    let before = &before[..=message];
    let times = |said: &[T]| said.iter().filter(|other| *other == asked).count();
    let shared = before.iter().enumerate().rev().find_map(|(index, other)| {
        if other == asked {
            return None;
        }
        let there = after.iter().rposition(|theirs| theirs == other)?;
        Some((index + 1, there + 1))
    });
    let (ours, theirs) = shared.unwrap_or((0, 0));
    times(&after[theirs..]) >= times(&before[ours..])
        && (!complete || times(after) >= times(before))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_words_sent_earlier_are_another_message() {
        let there = |before: &[&str], after: &[&str], complete| {
            let last = before.len() - 1;
            still_there(before, last, after, complete)
        };
        assert!(there(&["go", "fix", "go"], &["go", "fix", "go"], true));
        assert!(!there(&["go", "fix", "go"], &["go", "fix"], true));
        assert!(!there(&["go", "fix", "go"], &["go", "fix"], false));
        assert!(!there(&["go", "go"], &["go"], true));
        assert!(there(&["fix", "go"], &["fix", "go", "next"], true));
        assert!(!there(&["fix", "go"], &["fix"], true));
        assert!(!there(&["go"], &[], false));
    }
}
