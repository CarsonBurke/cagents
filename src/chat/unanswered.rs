//! What the reader sent since the agent last answered.
//!
//! A turn can be refused, and the next one too: none of their messages was
//! answered, whatever the last one was. This is the one place that says which
//! they are.
use super::{DeliveryKind, Item, ItemContent, Phase, Role, failure};
use crate::agent::Provider;
use std::sync::Arc;

/// What the reader sent with nothing from the agent in between: a message in
/// one or more parts, or several that waited together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asked<'a> {
    pub items: Vec<&'a Arc<Item>>,
    /// Whether the agent did anything for it before its turn failed.
    pub worked: bool,
}

/// What the reader sent since the agent last answered, oldest first, in a
/// conversation whose last turn failed. That it failed is the caller's to
/// know: some failures leave nothing in the conversation.
///
/// Each earlier turn counts only where the conversation says that it failed
/// too. A turn another agent's message began is not the reader's, but one that
/// arrived while the agent was at work on the reader's leaves that waiting. A
/// message that repeats those before it, as Send again does, stands for them.
///
/// Empty where the last turn was not the reader's, or began further back than
/// `items`.
pub fn unanswered(provider: Provider, items: &[Arc<Item>]) -> Vec<Asked<'_>> {
    // Newest first, as are the items of each.
    let mut asked: Vec<Asked<'_>> = Vec::new();
    // How many of them belong to turns that were read to their beginning.
    let mut whole = 0;
    let mut adjacent = false;
    let mut worked = false;
    // The reader's message that began the turn being read was reached.
    let mut opened = false;
    // Another agent's message is what comes next.
    let mut delivered = false;
    let mut reached_answer = false;
    for (index, item) in items.iter().enumerate().rev() {
        if item.reader_message() {
            let steered = steered(provider, items, index);
            // Sent into a turn that was already at work.
            worked |= steered;
            if !adjacent {
                asked.push(Asked {
                    items: Vec::new(),
                    worked,
                });
            }
            if let Some(run) = asked.last_mut() {
                run.items.push(item);
                run.worked |= worked;
            }
            adjacent = true;
            delivered = false;
            opened |= !steered;
            if opened {
                whole = asked.len();
            }
            continue;
        }
        if !says_something(&item.content) {
            continue;
        }
        adjacent = false;
        if failure::provider_error_text(provider, item).is_some() {
            // An earlier turn, which failed as well.
            if opened || delivered {
                worked = false;
                opened = false;
                whole = asked.len();
            }
            delivered = false;
            continue;
        }
        match &item.content {
            ItemContent::Delivery {
                kind: DeliveryKind::Message | DeliveryKind::Report,
                ..
            } => {
                delivered = true;
                continue;
            }
            // About the agent's own work, and no answer to anyone.
            ItemContent::Delivery {
                kind: DeliveryKind::Notice,
                ..
            } if opened || delivered => continue,
            _ => {}
        }
        // The turn before was answered. So was the one before a message from
        // another agent that found the agent done, and then began its own.
        if opened || (delivered && is_answer(item)) {
            reached_answer = true;
            break;
        }
        delivered = false;
        worked = true;
    }
    if !reached_answer {
        asked.truncate(whole);
    }
    asked.reverse();
    let mut kept: Vec<Asked<'_>> = Vec::with_capacity(asked.len());
    for mut later in asked {
        later.items.reverse();
        let repeated = {
            let earlier: Vec<_> = kept
                .iter()
                .map(|asked| words(asked.items.iter().map(|item| &***item)))
                .collect();
            repeats(&earlier, &words(later.items.iter().map(|item| &***item)))
        };
        let first = kept.len() - repeated;
        let files = |asked: &Asked<'_>| {
            asked
                .items
                .iter()
                .filter(|item| matches!(item.content, ItemContent::Image { .. }))
                .count()
        };
        // One that went without a picture the first had doesn't stand for it.
        if kept[first..].iter().map(files).sum::<usize>() <= files(&later) {
            later.worked |= kept.drain(first..).any(|earlier| earlier.worked);
        }
        kept.push(later);
    }
    kept
}

/// How many of the last of `earlier` the message `later` holds at its end,
/// each as [`lines`] gives them.
pub fn repeats<S: PartialEq>(earlier: &[Vec<S>], later: &[S]) -> usize {
    (0..earlier.len())
        .find(|first| {
            let mut rest = later;
            earlier[*first..].iter().rev().all(|message| {
                match (!message.is_empty())
                    .then(|| rest.len().checked_sub(message.len()))
                    .flatten()
                {
                    Some(start) if rest[start..] == message[..] => {
                        rest = &rest[..start];
                        true
                    }
                    _ => false,
                }
            })
        })
        .map_or(0, |first| earlier.len() - first)
}

/// The lines of `text` that say something, for [`repeats`]: how messages are
/// set apart when they are sent together is not part of them.
pub fn lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines().map(str::trim).filter(|line| !line.is_empty())
}

fn words<'a>(items: impl Iterator<Item = &'a Item>) -> Vec<&'a str> {
    items
        .filter_map(|item| match &item.content {
            ItemContent::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .flat_map(lines)
        .collect()
}

/// Whether the message that the reader's item at `index` is part of joined a
/// turn already at work. Its words say so where an image, as one from an older
/// daemon, does not.
pub fn steered(provider: Provider, items: &[Arc<Item>], index: usize) -> bool {
    let item = &items[index];
    item.steered()
        || message_key(provider, &item.id).is_some_and(|message| {
            items[..index]
                .iter()
                .rev()
                .take_while(|part| {
                    part.role == Role::User && message_key(provider, &part.id) == Some(message)
                })
                .any(|part| part.steered())
        })
}

/// Whether the agent said this once it was done, rather than on its way.
fn is_answer(item: &Item) -> bool {
    item.role == Role::Assistant
        && matches!(
            item.content,
            ItemContent::Text {
                thinking: false,
                phase: Phase::Final,
                ..
            }
        )
}

/// A thought with nothing in it, which is most of what Claude sends of them,
/// is not work for the message, and neither is text yet to come.
fn says_something(content: &ItemContent) -> bool {
    match content {
        ItemContent::Text {
            text,
            thinking: true,
            ..
        } => text.trim() != "[Redacted thinking]" && text.chars().any(char::is_alphanumeric),
        ItemContent::Text { text, .. } => !text.trim().is_empty(),
        _ => true,
    }
}

/// IDs below are constructed by cagents' provider decoders, not image labels
/// or model prose. Strip only the final canonical block suffix, retaining any
/// delimiters inside the provider's opaque message identity. This groups
/// adjacent image-only user messages without borrowing another turn's text.
pub fn message_key(provider: Provider, item_id: &str) -> Option<&str> {
    let (message, index) = match provider {
        Provider::Codex => item_id.rsplit_once("/input/")?,
        Provider::Claude | Provider::Omp => item_id.rsplit_once(':')?,
        // No native chat decodes their messages yet.
        Provider::Antigravity | Provider::Muse => return None,
    };
    if message.is_empty()
        || index.is_empty()
        || !index.bytes().all(|b| b.is_ascii_digit())
        || (index.len() > 1 && index.starts_with('0'))
        || index.parse::<usize>().is_err()
    {
        return None;
    }
    Some(message)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROVIDER: Provider = Provider::Antigravity;

    fn item(id: &str, role: Role, content: ItemContent) -> Arc<Item> {
        Arc::new(Item {
            id: id.into(),
            role,
            content,
            at: None,
            started_at: None,
        })
    }

    fn text(text: &str, phase: Phase) -> ItemContent {
        ItemContent::Text {
            text: text.into(),
            thinking: false,
            phase,
        }
    }

    fn asked(said: &str) -> Arc<Item> {
        item("asked", Role::User, text(said, Phase::Final))
    }

    fn steer(said: &str) -> Arc<Item> {
        item("steer", Role::User, text(said, Phase::Steer))
    }

    fn picture() -> Arc<Item> {
        item(
            "picture",
            Role::User,
            ItemContent::Image {
                path: "/picture.png".into(),
                description: String::new(),
                reference: None,
                steered: false,
            },
        )
    }

    fn answer() -> Arc<Item> {
        item("answer", Role::Assistant, text("Done.", Phase::Final))
    }

    fn work() -> Arc<Item> {
        item("work", Role::Assistant, text("Looking.", Phase::Commentary))
    }

    fn refusal() -> Arc<Item> {
        let mut refused = Item::clone(&item(
            "refusal",
            Role::System,
            text("Sign in again.", Phase::Commentary),
        ));
        assert!(failure::mark_provider_error(PROVIDER, &mut refused));
        Arc::new(refused)
    }

    fn delivery(kind: DeliveryKind) -> Arc<Item> {
        item(
            "delivery",
            Role::User,
            ItemContent::Delivery {
                kind,
                from: "reviewer".into(),
                sender: String::new(),
                summary: String::new(),
                body: "Look at the change".into(),
            },
        )
    }

    /// The words of each entry, and whether the agent had begun on it.
    fn read(items: &[Arc<Item>]) -> Vec<(String, bool)> {
        unanswered(PROVIDER, items)
            .iter()
            .map(|asked| {
                (
                    words(asked.items.iter().map(|item| &***item)).join("+"),
                    asked.worked,
                )
            })
            .collect()
    }

    fn is(said: &str, worked: bool) -> (String, bool) {
        (said.to_owned(), worked)
    }

    #[test]
    fn every_refused_message_since_the_last_answer_is_unanswered_in_order() {
        assert_eq!(
            read(&[
                asked("Say hello"),
                answer(),
                asked("Tidy the notes"),
                refusal(),
                asked("hello?"),
                refusal(),
            ]),
            [is("Tidy the notes", false), is("hello?", false)]
        );
        // The first turn had begun; the second had not.
        assert_eq!(
            read(&[
                asked("Tidy the notes"),
                work(),
                refusal(),
                asked("hello?"),
                refusal(),
            ]),
            [is("Tidy the notes", true), is("hello?", false)]
        );
    }

    #[test]
    fn parts_of_a_message_and_what_was_added_to_its_turn_go_with_it() {
        assert_eq!(
            read(&[
                asked("Say hello"),
                answer(),
                asked("Tidy the notes"),
                asked("And sort them"),
                work(),
                steer("By date"),
                refusal(),
            ]),
            [
                is("Tidy the notes+And sort them", true),
                is("By date", true)
            ]
        );
    }

    #[test]
    fn a_delivery_in_the_middle_of_a_turn_leaves_the_readers_message_unanswered() {
        for kind in [DeliveryKind::Message, DeliveryKind::Report] {
            assert_eq!(
                read(&[
                    asked("Tidy the notes"),
                    work(),
                    delivery(kind),
                    work(),
                    refusal(),
                ]),
                [is("Tidy the notes", true)],
                "{kind:?}"
            );
            assert_eq!(
                read(&[asked("Tidy the notes"), delivery(kind), refusal()]),
                [is("Tidy the notes", false)],
                "{kind:?}"
            );
        }
    }

    #[test]
    fn a_refused_turn_another_agent_began_is_not_the_readers() {
        for kind in [DeliveryKind::Message, DeliveryKind::Report] {
            assert!(
                read(&[
                    asked("Tidy the notes"),
                    answer(),
                    delivery(kind),
                    work(),
                    refusal(),
                ])
                .is_empty(),
                "{kind:?}"
            );
            // What was refused before it still is, and that one's work is not
            // the reader's.
            assert_eq!(
                read(&[
                    asked("Tidy the notes"),
                    refusal(),
                    delivery(kind),
                    work(),
                    refusal(),
                ]),
                [is("Tidy the notes", false)],
                "{kind:?}"
            );
        }
    }

    #[test]
    fn a_message_sent_again_stands_for_the_ones_it_repeats() {
        assert_eq!(
            read(&[
                asked("Tidy the notes"),
                refusal(),
                asked("hello?"),
                refusal(),
                asked("Tidy the notes\n\nhello?"),
                refusal(),
                asked("Check first. The message was:\n\nTidy the notes\n\nhello?"),
                refusal(),
            ]),
            [is(
                "Check first. The message was:+Tidy the notes+hello?",
                false
            )]
        );
        // The same word at the end of a longer line is another message.
        assert_eq!(
            read(&[
                asked("continue"),
                refusal(),
                asked("please continue"),
                refusal(),
            ]),
            [is("continue", false), is("please continue", false)]
        );
        // Nor does it stand for a picture it went without.
        assert_eq!(
            read(&[
                asked("Look"),
                picture(),
                refusal(),
                asked("Look"),
                refusal(),
            ]),
            [is("Look", false), is("Look", false)]
        );
    }

    #[test]
    fn a_turn_that_began_before_what_is_loaded_is_left_out() {
        assert!(read(&[work(), refusal()]).is_empty());
        assert!(read(&[work(), steer("By date"), refusal()]).is_empty());
        assert_eq!(
            read(&[steer("By date"), refusal(), asked("hello?"), refusal()]),
            [is("hello?", false)]
        );
    }
}
