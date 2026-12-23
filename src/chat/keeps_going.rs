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
This is cagents, not the person. Before this chat rests: read all of the person's messages in it again, not only the last one. What did they ask for, how far did they want it taken, and is any of that still not done?

Go on now, without asking, if something they asked for is missing and you can do it yourself. A next step you proposed inside what they asked needs no new yes. Nor should you leave them something you have the means to do. If you are waiting for one thing, do another part they asked for.

Rest if they wanted an answer, an opinion, a discussion or something to look at, and they have it. Rest if what is left is a choice only they can make, or would delete, publish, release, merge, send or spend something their own words don't cover: this message approves nothing. Don't add work they didn't ask for. If your last answer asked to delete, overwrite, push, publish, merge, release, message someone or spend, that is still unanswered: don't do it. If you can't tell, rest.

To rest, reply with exactly: Nothing left to do.";

/// The sentence [`ASK`] wants when the chat is to rest.
pub const NOTHING_LEFT: &str = "Nothing left to do.";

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

/// Whether `text` may be the start of that answer.
pub fn may_say_nothing_left(text: &str) -> bool {
    bare(NOTHING_LEFT).starts_with(bare(text))
}

/// `text` without what a model may put around a sentence it repeats.
fn bare(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace() || matches!(c, '"' | '`' | '*' | '_' | '.'))
}

/// Which of `items`, in their order in the conversation, a transcript leaves
/// out: the question, what the chat thinks about it and the answer that
/// nothing is left. Once it uses a tool or says anything else it goes on, and
/// all of that turn is shown. `arriving` says that the last item may not be
/// whole yet: it is left out while it may become that answer.
///
/// `items` may start anywhere, but an answer whose question isn't among them
/// is shown.
pub fn left_out<'a>(items: impl IntoIterator<Item = &'a Item>, arriving: bool) -> Vec<bool> {
    let mut items = items.into_iter().enumerate().peekable();
    let mut out = Vec::new();
    // What is left out of a turn the question began, unless it goes on.
    let mut quiet: Option<Vec<usize>> = None;
    while let Some((index, item)) = items.next() {
        out.push(false);
        if is_ask(&item.content) {
            out[index] = true;
            quiet = Some(vec![index]);
            continue;
        }
        let Some(left_out) = &mut quiet else {
            continue;
        };
        let quietly = match (item.role, &item.content) {
            // Whatever follows answers someone else.
            (Role::User, _) => {
                quiet = None;
                continue;
            }
            (Role::System, _) => continue,
            (Role::Assistant, ItemContent::Text { thinking: true, .. }) => true,
            (Role::Assistant, ItemContent::Text { text, .. }) => {
                says_nothing_left(text)
                    || arriving && items.peek().is_none() && may_say_nothing_left(text)
            }
            (Role::Assistant, _) => false,
        };
        if quietly {
            out[index] = true;
            left_out.push(index);
        } else {
            for &index in left_out.iter() {
                out[index] = false;
            }
            quiet = None;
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
        for text in ["", "Nothing left to do. Shall I merge?", "Nothing"] {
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
            says(Role::Assistant, "Nothing le", false),
        ];
        assert_eq!(
            left_out(&items, true),
            [false, false, false, true, true, true]
        );
        // That is all it said.
        assert_eq!(left_out(&items, false), [false; 6]);
        // The same words to someone else are an answer like any other.
        let items = [
            ask("cagents", ""),
            says(Role::User, "Anything left?", false),
            says(Role::Assistant, NOTHING_LEFT, false),
        ];
        assert_eq!(left_out(&items, false), [true, false, false]);
    }

    #[test]
    fn a_chat_that_goes_on_shows_why() {
        let items = [
            ask("cagents", ""),
            says(Role::Assistant, "The tests are missing", true),
            tool(),
            says(Role::Assistant, NOTHING_LEFT, false),
            ask("cagents", ""),
            says(Role::Assistant, NOTHING_LEFT, false),
        ];
        assert_eq!(
            left_out(&items, false),
            [false, false, false, false, true, true]
        );
    }

    #[test]
    fn only_cagents_asks() {
        assert!(is_ask(&ask("cagents", "").content));
        assert!(!is_ask(&ask("cagents", "1a2b3c4d").content));
        assert!(!is_ask(&ask("reviewer", "1a2b3c4d").content));
    }
}
