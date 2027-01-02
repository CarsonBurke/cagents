//! What a bot's run tells a chat that runs before it were told its
//! instructions in. Those stand further up in the conversation, so the message
//! names them, and holds only what is new: what came with the trigger.
//!
//! Conversations keep these messages, and a chat is read by their words, so
//! never reword one: add another beside it.

use crate::hidden_text::reveal;
use uuid::Uuid;

/// Before the ID of the bot, whose instructions are read by it.
const OPENS: &str = "This is a new run of the instructions you were given earlier in this chat. They haven't changed. Carry them out again from the start, since what you found before may be out of date, but keep to what you were told here since. If you no longer have their exact words, read them first with `cagents bot show ";
const ENDS: &str = "`.";

/// Before instructions that aren't those the chat was given last.
const REPLACES: &str = "The instructions for these runs have changed. Follow the ones below from now on, in place of those you were given earlier in this chat.";

/// How the text a trigger of a command names its source by begins, which says
/// less than what the command printed.
const COMMAND_SOURCE: &str = "Command · ";

/// What a run of `bot` is told where its chat has the instructions. `input` is
/// what the trigger brought, as [`Prompt`](crate::prompt_data::Prompt) writes
/// it.
pub fn of(bot: Uuid, input: Option<&str>) -> String {
    let mut text = format!("{OPENS}{bot}{ENDS}");
    if let Some(input) = input {
        text.push_str("\n\n");
        text.push_str(input);
    }
    text
}

/// `prompt`, whose instructions take the place of others the chat was given.
pub fn replacing(prompt: &str) -> String {
    format!("{REPLACES}\n\n{prompt}")
}

/// The prompt that [`replacing`] made `text` of, if it did.
fn replaced_with(text: &str) -> Option<&str> {
    text.strip_prefix(REPLACES)?.strip_prefix("\n\n")
}

/// A run's prompt as it stands in a conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Given<'a> {
    pub prompt: &'a str,
    /// Whether it was sent as [`replacing`] what the chat had.
    pub replaces: bool,
}

impl<'a> Given<'a> {
    /// The prompt in `text`, without what cagents says of it where it was
    /// sent again or takes the place of another.
    pub fn of(text: &'a str) -> Self {
        let text = super::asked_again(text).unwrap_or(text);
        let replaced = replaced_with(text);
        Self {
            prompt: replaced.unwrap_or(text).trim(),
            replaces: replaced.is_some(),
        }
    }
}

/// How long cagents' own words are that `text` opens with, if it is a message
/// that [`of`] wrote.
pub(super) fn opening(text: &str) -> Option<usize> {
    let bot = text.strip_prefix(OPENS)?;
    let (bot, rest) = bot.split_at_checked(36)?;
    Uuid::try_parse(bot).ok()?;
    let rest = rest.strip_prefix(ENDS)?;
    (rest.trim_end().is_empty() || rest.starts_with("\n\n")).then_some(text.len() - rest.len())
}

/// What a reader looks for in `text`, if it is a message that [`of`] wrote:
/// what came with the trigger and where from, without the words that are for
/// the agent.
pub fn came(text: &str) -> Option<String> {
    let brought = text[opening(text)?..].trim();
    if brought.is_empty() {
        return Some("Next run, with the same instructions".into());
    }
    let values = brought
        .strip_suffix("\n```")
        .and_then(|text| text.rsplit_once("\n```json\n"))
        .and_then(|(_, json)| serde_json::from_str::<serde_json::Value>(json).ok());
    let value = |name: &str| {
        let value = values.as_ref()?.get(name)?.as_str()?.trim();
        (!value.is_empty()).then(|| reveal(value).unwrap_or_else(|| value.to_owned()))
    };
    let pull_request = || {
        let number = values.as_ref()?.get("pull_request")?.as_u64()?;
        let title = value("title").map_or_else(String::new, |title| format!("{title} "));
        Some(format!("{title}(#{number}) merged"))
    };
    let source = value("source");
    Some(match (value("text").or_else(pull_request), source) {
        (Some(text), Some(source)) if !source.starts_with(COMMAND_SOURCE) => {
            format!("{text}\n\nFrom {source}")
        }
        (Some(text), _) => text,
        (None, Some(source)) => format!("Triggered by {source}"),
        // Another version wrote it.
        (None, None) => brought.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prompt_data::{HOSTILE, Prompt, outside};

    fn triggered(values: &[(&'static str, &str)]) -> String {
        let mut prompt = Prompt::for_trigger("A trigger started this run.");
        prompt.data(values.iter().map(|(name, value)| (*name, (*value).into())));
        prompt.finish()
    }

    #[test]
    fn a_reader_first_sees_what_came_with_the_trigger() {
        let bot = Uuid::new_v4();
        let read = |values: &[(&'static str, &str)]| came(&of(bot, Some(&triggered(values))));
        assert_eq!(
            read(&[("source", "Release"), ("text", "v1.2 is out")]).unwrap(),
            "v1.2 is out\n\nFrom Release"
        );
        assert_eq!(read(&[("text", "v1.2 is out")]).unwrap(), "v1.2 is out");
        assert_eq!(
            read(&[("source", "Release")]).unwrap(),
            "Triggered by Release"
        );
        assert_eq!(
            read(&[("source", "Command · ls"), ("text", "two\nlines")]).unwrap(),
            "two\nlines"
        );
        assert_eq!(
            came(&of(bot, None)).unwrap(),
            "Next run, with the same instructions"
        );
        let mut merged = Prompt::for_trigger("A pull request merged.");
        merged.data([("pull_request", 7.into()), ("title", "Fix a typo".into())]);
        assert_eq!(
            came(&of(bot, Some(&merged.finish()))).unwrap(),
            "Fix a typo (#7) merged"
        );
        // Nothing else reads as one.
        for other in ["Tidy up", OPENS, REPLACES, ""] {
            assert_eq!(came(other), None, "{other:?}");
        }
        assert_eq!(came(&format!("{} And more", of(bot, None))), None);
        assert_eq!(came(&format!("> {}", of(bot, None))), None);
    }

    /// What came is data to the agent, whatever it says, and is shown without
    /// hiding any of it.
    #[test]
    fn what_came_stays_data() {
        for hostile in HOSTILE {
            let input = triggered(&[("text", hostile)]);
            let text = of(Uuid::new_v4(), Some(&input));
            let others = outside(&text).expect("it has others' words");
            assert!(others.is_last, "{hostile:?}");
            assert!(text[..others.at].ends_with("A trigger started this run."));
            let shown = came(&text).unwrap();
            assert!(
                !shown
                    .chars()
                    .any(|ch| ch != '\n' && crate::hidden_text::is_hidden(ch)),
                "{shown:?}"
            );
        }
    }

    #[test]
    fn instructions_that_replace_others_read_as_themselves() {
        let prompt = "Tidy up\n\nand test";
        let (new, old) = (
            Given {
                prompt,
                replaces: true,
            },
            Given {
                prompt,
                replaces: false,
            },
        );
        assert_eq!(Given::of(&replacing(prompt)), new);
        assert_eq!(Given::of(prompt), old);
        #[cfg(feature = "host")]
        {
            let again =
                |prompt: &str| crate::chat::ask_again(prompt, crate::chat::CONTINUE_AFTER_CUT);
            assert_eq!(Given::of(&again(&replacing(prompt))), new);
            assert_eq!(Given::of(&again(prompt)), old);
        }
    }

    /// Chats that were sent these words are read by them.
    #[test]
    fn the_words_stay_as_they_were_sent() {
        let sent = "This is a new run of the instructions you were given earlier in this chat. They haven't changed. Carry them out again from the start, since what you found before may be out of date, but keep to what you were told here since. If you no longer have their exact words, read them first with `cagents bot show 7065726d-6973-7369-6f6e-726576696577`.";
        assert_eq!(opening(sent), Some(sent.len()));
    }
}
