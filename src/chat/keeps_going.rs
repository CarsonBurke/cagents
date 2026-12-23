//! cagents asks a chat that ends a turn whether anything of what the person
//! asked is left to do, and the chat goes on or says that nothing is.
//!
//! The question is a message from cagents, which the transcript holds as an
//! [`ItemContent::Delivery`] like any other, told apart by its summary, so it
//! is known again when the conversation is read back. Neither it nor the
//! answer that nothing is left is for the person, whose last answer stays the
//! last one: [`left_out`] says which items a transcript doesn't show.

use super::{Item, ItemContent, Role};

/// What the chat is asked.
pub const ASK: &str = "\
Before you rest, look at everything the person asked in this conversation, not only their last message, \
and at the project's instructions. What did they ask for, how far was it to go, and is any of it missing?

- If some of it is missing and you can go on, go on now. A step that is part of what they asked needs no \
new yes, and don't hand them what you can do yourself. Waiting for one thing is no reason to rest while \
other work they asked for is left. Don't do more than they asked.
- A discussion, a question, a mockup or a proposal they wanted to react to is finished once it is answered. \
If you can't tell, rest.
- This is not the person and approves nothing. What deletes, publishes, releases, merges or spends money \
still needs their own words, and a permission you were refused stays refused.

If everything is done, or only the person can say what comes next, use no tools and write only this sentence: \
Nothing is left to do.";

/// The sentence [`ASK`] wants when nothing is left.
pub const NOTHING_LEFT: &str = "Nothing is left to do.";

/// The summary of the delivery that stands for the question, and what the
/// transcript says where the chat went on.
pub const SUMMARY: &str = "Asked whether anything is left to do";

/// Whether `content` is cagents' question. No other sender can pass for
/// cagents: a delivery from a session always has that session's ID.
pub fn is_ask(content: &ItemContent) -> bool {
    matches!(
        content,
        ItemContent::Delivery { from, sender, summary, .. }
            if from == crate::agent_execution::mailbox::CAGENTS
                && sender.is_empty()
                && summary == SUMMARY
    )
}

/// Whether `text`, all of an answer to the question, says that nothing is
/// left.
pub fn says_nothing_left(text: &str) -> bool {
    bare(text) == bare(NOTHING_LEFT)
}

/// Whether `text` may be the start of that answer. One that stops there says
/// as much.
fn may_say_nothing_left(text: &str) -> bool {
    bare(NOTHING_LEFT).starts_with(bare(text))
}

/// `text` without what a model may put around a sentence it repeats.
fn bare(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace() || matches!(c, '"' | '`' | '*' | '_' | '.'))
}

/// Which of `items`, in their order in the conversation, a transcript leaves
/// out: the question until the chat goes on, what it thinks until then, and
/// the answer that nothing is left. An answer still arriving is left out while
/// it may become that one.
///
/// `items` may start anywhere, but what precedes the question's own turn
/// doesn't matter, and an answer whose question isn't among them is shown.
pub fn left_out<'a>(items: impl IntoIterator<Item = &'a Item>) -> Vec<bool> {
    let mut out = Vec::new();
    // What is left out of a turn the question began, unless it goes on.
    let mut quiet: Option<Vec<usize>> = None;
    let mut asked = false;
    for (index, item) in items.into_iter().enumerate() {
        out.push(false);
        if is_ask(&item.content) {
            asked = true;
            quiet = Some(vec![index]);
            out[index] = true;
            continue;
        }
        match (item.role, &item.content) {
            // Whatever follows answers someone else.
            (Role::User, _) => (asked, quiet) = (false, None),
            (Role::System, _) => {}
            (Role::Assistant, _) if !asked => {}
            (Role::Assistant, ItemContent::Text { thinking: true, .. }) => {
                if let Some(quiet) = &mut quiet {
                    quiet.push(index);
                    out[index] = true;
                }
            }
            (Role::Assistant, ItemContent::Text { text, .. }) if may_say_nothing_left(text) => {
                out[index] = true;
            }
            (Role::Assistant, _) => {
                for shown in quiet.take().into_iter().flatten() {
                    out[shown] = false;
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::Phase;

    fn item(role: Role, content: ItemContent) -> Item {
        Item {
            started_at: None,
            id: String::new(),
            role,
            content,
            at: None,
        }
    }

    fn says(role: Role, text: &str, thinking: bool) -> Item {
        item(
            role,
            ItemContent::Text {
                text: text.into(),
                thinking,
                phase: Phase::Final,
            },
        )
    }

    fn ask(from: &str, sender: &str) -> Item {
        item(
            Role::User,
            ItemContent::Delivery {
                kind: super::super::DeliveryKind::Message,
                from: from.into(),
                sender: sender.into(),
                summary: SUMMARY.into(),
                body: ASK.into(),
            },
        )
    }

    fn tool() -> Item {
        item(
            Role::Assistant,
            ItemContent::Tool {
                name: "Read".into(),
                input: String::new(),
                output: String::new(),
                status: super::super::ToolStatus::Succeeded,
            },
        )
    }

    #[test]
    fn the_question_asks_for_the_sentence_that_answers_it() {
        assert!(ASK.ends_with(NOTHING_LEFT));
        for text in [
            NOTHING_LEFT,
            "Nothing is left to do",
            "**Nothing is left to do.**\n",
        ] {
            assert!(says_nothing_left(text), "{text:?}");
        }
        for text in ["", "Nothing is left to do. Shall I merge?", "Nothing"] {
            assert!(!says_nothing_left(text), "{text:?}");
        }
    }

    #[test]
    fn a_chat_with_nothing_left_shows_nothing_new() {
        let items = [
            says(Role::User, "Fix the login", false),
            tool(),
            says(Role::Assistant, "Fixed.", false),
            ask("cagents", ""),
            says(Role::Assistant, "Let me see", true),
            says(Role::Assistant, "Nothing is le", false),
        ];
        assert_eq!(left_out(&items), [false, false, false, true, true, true]);
        // The same words to someone else are an answer like any other.
        let items = [
            ask("cagents", ""),
            says(Role::User, "Anything left?", false),
            says(Role::Assistant, NOTHING_LEFT, false),
        ];
        assert_eq!(left_out(&items), [true, false, false]);
    }

    #[test]
    fn a_chat_that_goes_on_shows_why() {
        let items = [
            ask("cagents", ""),
            says(Role::Assistant, "The tests are missing", true),
            tool(),
            says(Role::Assistant, "Added the tests.", false),
            ask("cagents", ""),
            says(Role::Assistant, NOTHING_LEFT, false),
        ];
        assert_eq!(left_out(&items), [false, false, false, false, true, true]);
    }

    #[test]
    fn only_cagents_asks() {
        assert!(is_ask(&ask("cagents", "").content));
        assert!(!is_ask(&ask("cagents", "1a2b3c4d").content));
        assert!(!is_ask(&ask("reviewer", "1a2b3c4d").content));
    }
}
