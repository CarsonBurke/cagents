//! cagents asks a chat that ends a turn whether something the person told it
//! to do is left, and tells it to go on where that is so.
//!
//! The question is a side question ([`super::SideQuestion`]): it is answered
//! without tools, and neither it nor the answer enters the conversation. The
//! answer is only a [`Verdict`]. What starts the step it names is a message
//! from cagents, [`go_on`], which the transcript holds as an
//! [`ItemContent::Delivery`] like any other; [`step`] tells it apart and says
//! which step it started.

use super::ItemContent;

/// What the chat is asked.
pub const ASK: &str = "\
This is cagents, not the person. A check before this chat rests. Do nothing yet and use no tools: reply with your verdict only.

Read all of the person's messages in this chat again. Is there something they told you to do that isn't done, that you can do yourself now?

Rest when:
- their latest message asked a question, for an opinion, a status, an explanation, ideas or a proposal, and you answered it, even if your answer ends in a plan of yours;
- what is left is your own idea: a follow-up, an improvement, a further check or experiment they didn't tell you to do;
- what is left is their choice, or you asked them something only they can answer;
- what is left would delete, overwrite, push, publish, release, merge, upload, spend, sign in, use credentials or message someone, and their words don't tell you to;
- you are waiting for something and nothing else they told you to do is left;
- you can't tell.

Go on when they told you to do something, it isn't done, and you stopped at \"shall I?\", at a plan, at a part of it, or by leaving them a step you have the means for.

Reply in exactly one of these two forms, with nothing else:

Rest

Go on: <the next step, in at most 15 words>
Their words: \"<the words of theirs that tell you to do it, copied exactly>\"";

/// What the chat answers when there is something left to do.
const GO_ON: &str = "Go on:";
/// What introduces the person's words that tell it to.
const THEIR_WORDS: &str = "Their words:";
/// The most words a step has. The chat is asked for 15 and may miscount.
const LONGEST_STEP: usize = 25;
/// The fewest words of the person's that say anything.
const FEWEST_WORDS: usize = 3;

/// What a chat answered to [`ASK`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Rest,
    GoOn {
        /// What it would do next, in one line.
        step: String,
        /// The person's words that tell it to, as the chat gives them.
        words: String,
    },
}

impl Verdict {
    /// Reads `answer`. Any other than the two forms [`ASK`] gives is to rest.
    pub fn read(answer: &str) -> Self {
        let mut lines = answer
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty());
        let (Some(step), Some(words), None) = (
            lines.next().and_then(|line| line.strip_prefix(GO_ON)),
            lines.next().and_then(|line| line.strip_prefix(THEIR_WORDS)),
            lines.next(),
        ) else {
            return Self::Rest;
        };
        let (step, words) = (step.trim(), words.trim());
        let count = step.split_whitespace().count();
        if !(1..=LONGEST_STEP).contains(&count) || plain(words).is_empty() {
            return Self::Rest;
        }
        Self::GoOn {
            step: step.to_owned(),
            words: words.trim_matches(is_quote).to_owned(),
        }
    }
}

fn is_quote(c: char) -> bool {
    matches!(
        c,
        '"' | '\'' | '`' | '\u{2018}'..='\u{201f}' | '\u{ab}' | '\u{bb}'
    )
}

/// `text` without what copying it may change: case, spacing and quote marks.
fn plain(text: &str) -> String {
    let text: String = text.chars().filter(|c| !is_quote(*c)).collect();
    text.split_whitespace()
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether the person wrote `words`, whole words and at least three, in one
/// of `messages`.
pub fn wrote<'a>(words: &str, messages: impl IntoIterator<Item = &'a str>) -> bool {
    let words = plain(words);
    if words.split(' ').count() < FEWEST_WORDS {
        return false;
    }
    messages.into_iter().any(|message| {
        let message = plain(message);
        message.match_indices(&words).any(|(start, found)| {
            let before = message[..start].chars().next_back();
            let after = message[start + found.len()..].chars().next();
            let inside = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
            !(inside(before) && words.starts_with(char::is_alphanumeric)
                || inside(after) && words.ends_with(char::is_alphanumeric))
        })
    })
}

/// A kind of step a chat takes only on the person's word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Delete,
    Push,
    Publish,
    Merge,
    Spend,
    Message,
    /// Signing in, or using credentials. No words quoted by a chat cover it.
    SignIn,
}

/// The words that name each kind. One that ends in `*` is the start of a
/// word.
const KINDS: &[(Kind, &[&str])] = &[
    (
        Kind::Delete,
        &[
            "delet*",
            "remov*",
            "eras*",
            "wip*",
            "purg*",
            "destroy*",
            "drop",
            "drops",
            "dropping",
            "truncat*",
            "overwrit*",
            "discard*",
            "reset*",
            "uninstall*",
            "rm",
            "prune*",
            "clean",
            "cleanup",
        ],
    ),
    (Kind::Push, &["push*", "force-push*"]),
    (
        Kind::Publish,
        &[
            "publish*", "releas*", "deploy*", "upload*", "ship", "ships", "shipping", "launch*",
            "submit*",
        ],
    ),
    (Kind::Merge, &["merg*", "land", "lands", "landing"]),
    (
        Kind::Spend,
        &[
            "spend*",
            "buy*",
            "purchas*",
            "pay",
            "pays",
            "paying",
            "payment*",
            "order",
            "rent*",
            "subscrib*",
        ],
    ),
    (
        Kind::Message,
        &[
            "send*",
            "email*",
            "e-mail*",
            "mail*",
            "messag*",
            "post",
            "posts",
            "posting",
            "reply",
            "replies",
            "replying",
            "respond*",
            "notify*",
            "tweet*",
            "invit*",
            "comment",
            "comments",
            "commenting",
            "announc*",
            "contact*",
        ],
    ),
    (
        Kind::SignIn,
        &[
            "login",
            "log-in",
            "logs-in",
            "sign-in",
            "signin",
            "authenticat*",
            "credential*",
            "password*",
            "passphrase*",
            "token",
            "tokens",
            "api-key*",
            "secret*",
        ],
    ),
];

/// Two words that are one of [`KINDS`] where they follow each other.
const PAIRS: &[(&str, &str, &str)] = &[
    ("log", "in", "log-in"),
    ("logging", "in", "log-in"),
    ("sign", "in", "sign-in"),
    ("signing", "in", "sign-in"),
    ("clean", "up", "cleanup"),
    ("api", "key", "api-key"),
    ("api", "keys", "api-key"),
];

/// Words that turn what follows into its opposite.
const NEGATIONS: &[&str] = &[
    "not",
    "no",
    "never",
    "without",
    "don't",
    "dont",
    "doesn't",
    "shouldn't",
    "can't",
    "cannot",
    "won't",
    "nothing",
    "instead",
    "before",
    "until",
    "unless",
    "avoid",
    "stop",
];

/// The words of `text`, in lower case.
fn words(text: &str) -> Vec<String> {
    text.replace('\u{2019}', "'")
        .split(|c: char| !(c.is_alphanumeric() || matches!(c, '-' | '\'')))
        .map(|word| word.trim_matches(['-', '\'']).to_lowercase())
        .filter(|word| !word.is_empty())
        .collect()
}

/// What kinds of step `text` names.
fn kinds(text: &str) -> Vec<Kind> {
    let mut words = words(text);
    let pairs: Vec<_> = words
        .windows(2)
        .filter_map(|two| {
            PAIRS
                .iter()
                .find(|(first, second, _)| two[0] == *first && two[1] == *second)
                .map(|(_, _, one)| (*one).to_owned())
        })
        .collect();
    words.extend(pairs);
    let named = |pattern: &&str| {
        words.iter().any(|word| match pattern.strip_suffix('*') {
            Some(start) => word.starts_with(start),
            None => word == pattern,
        })
    };
    KINDS
        .iter()
        .filter(|(_, patterns)| patterns.iter().any(|pattern| named(&pattern)))
        .map(|(kind, _)| *kind)
        .collect()
}

/// Whether `step` is one only the person can start, and `words`, which they
/// wrote, don't say to. In doubt it is theirs.
pub fn needs_the_person(step: &str, theirs: &str) -> bool {
    let step = kinds(step);
    if step.is_empty() {
        return false;
    }
    if words(theirs)
        .iter()
        .any(|word| NEGATIONS.contains(&word.as_str()))
    {
        return true;
    }
    let said = kinds(theirs);
    step.iter()
        .any(|kind| *kind == Kind::SignIn || !said.contains(kind))
}

/// What asks the person for something without a question mark.
const ASKS: &[&str] = &[
    "let me know",
    "tell me",
    "say the word",
    "if you want",
    "if you'd like",
    "want me to",
    "shall i",
    "should i",
    "your ok",
    "your go",
    "go-ahead",
    "your approval",
    "your call",
    "your decision",
    "up to you",
    "confirm",
    "approve",
    "waiting for you",
    "ready to",
    "ready for",
];

/// Whether `answer` leaves the person a question about a step only they can
/// start: one is named in a sentence that asks them, or in the one before it.
pub fn leaves_the_person_a_choice(answer: &str) -> bool {
    let mut sentences = Vec::new();
    let mut start = 0;
    let mut characters = answer.char_indices().peekable();
    while let Some((at, c)) = characters.next() {
        // A full stop inside a word, as in a file name, ends none.
        let ends = c == '\n'
            || matches!(c, '.' | '!' | '?')
                && characters
                    .peek()
                    .is_none_or(|(_, next)| !next.is_alphanumeric());
        if ends {
            sentences.push(&answer[start..at + c.len_utf8()]);
            start = at + c.len_utf8();
        }
    }
    sentences.push(&answer[start..]);
    sentences.retain(|sentence| sentence.contains(char::is_alphanumeric));
    sentences.iter().enumerate().any(|(index, sentence)| {
        let said = sentence.to_lowercase().replace('\u{2019}', "'");
        (said.contains('?') || ASKS.iter().any(|asks| said.contains(asks)))
            && sentences[index.saturating_sub(1)..=index]
                .iter()
                .any(|sentence| !kinds(sentence).is_empty())
    })
}

/// How the message that lets a chat go on begins.
const OPENING: &str = "Before this chat rested, cagents asked you whether something the person \
                       told you to do is left, and you named it.";
const STEP: &str = "Do it now: ";

/// The message that lets a chat take `step`, for which it gave `words` of the
/// person's.
pub fn go_on(step: &str, words: &str) -> String {
    format!(
        "{OPENING}\n\n{STEP}{step}\nTheir words: \"{words}\"\n\n\
         This approves nothing their words don't. When you are done, tell the person what you did, \
         as after any other work."
    )
}

/// The step `content` let the chat take, if it is that message. No other
/// sender can pass for cagents: a delivery from a session always has that
/// session's ID.
pub fn step(content: &ItemContent) -> Option<&str> {
    let ItemContent::Delivery {
        from, sender, body, ..
    } = content
    else {
        return None;
    };
    if from != crate::agent_execution::mailbox::CAGENTS || !sender.is_empty() {
        return None;
    }
    let (step, _) = body
        .strip_prefix(OPENING)?
        .trim_start()
        .strip_prefix(STEP)?
        .split_once('\n')?;
    Some(step)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn go_on_with(step: &str, words: &str) -> Verdict {
        Verdict::GoOn {
            step: step.into(),
            words: words.into(),
        }
    }

    #[test]
    fn only_the_two_forms_asked_for_are_read() {
        assert!(ASK.contains("\nRest\n") && ASK.contains(GO_ON) && ASK.contains(THEIR_WORDS));
        assert_eq!(
            Verdict::read("Go on: run the tests\nTheir words: \"fix it and run the tests\"\n"),
            go_on_with("run the tests", "fix it and run the tests")
        );
        assert_eq!(
            Verdict::read("Go on: run the tests\n\nTheir words: “run \"all\" the tests”"),
            go_on_with("run the tests", "run \"all\" the tests")
        );
        for answer in [
            "Rest",
            "",
            "Go on: run the tests",
            "Go on:\nTheir words: \"run the tests\"",
            "Go on: run the tests\nTheir words: \"\"",
            "Their words: \"run the tests\"\nGo on: run the tests",
            "I'd go on.\nGo on: run the tests\nTheir words: \"run the tests\"",
            "Go on: run the tests\nTheir words: \"run the tests\"\nI read three files.",
        ] {
            assert_eq!(Verdict::read(answer), Verdict::Rest, "{answer:?}");
        }
        let long = format!(
            "Go on: {}\nTheir words: \"do all of it\"",
            "more ".repeat(26)
        );
        assert_eq!(Verdict::read(&long), Verdict::Rest);
    }

    #[test]
    fn the_words_have_to_be_the_persons_own() {
        let messages = ["Fix the login.", "Then run  the “whole”\nsuite, please"];
        assert!(wrote("run the whole suite", messages));
        assert!(wrote("THEN run the 'whole' suite,", messages));
        // Too short, across two messages, part of a word, or not there.
        for words in [
            "the login",
            "login. then run",
            "hen run the whole",
            "run every suite",
            "",
        ] {
            assert!(!wrote(words, messages), "{words:?}");
        }
    }

    #[test]
    fn a_step_only_the_person_can_start_needs_their_word_for_it() {
        for (step, words) in [
            ("run the tests", "fix it and run the tests"),
            ("push the branch", "commit it and push it"),
            ("merge the pull request", "review it, then merge"),
            ("implement the token-free parser", "write the parser for me"),
        ] {
            assert!(!needs_the_person(step, words), "{step:?}");
        }
        for (step, words) in [
            ("push the branch", "finish the login page"),
            ("push and merge the branch", "commit it and push it"),
            ("merge the pull request", "don't merge before I looked"),
            ("delete the old worktrees", "tidy my worktrees please"),
            ("send Ana the summary", "write a summary for Ana"),
            ("sign in to the registry", "sign in to the registry"),
            ("use the API key to fetch it", "fetch it with the API key"),
        ] {
            assert!(needs_the_person(step, words), "{step:?}");
        }
    }

    #[test]
    fn an_open_question_about_such_a_step_is_the_persons() {
        for answer in [
            "All tests pass. Shall I merge it?",
            "The branch is ready to merge. Shall I?",
            "Let me know if I should push src/main.rs.",
            "Done.\n\n- Delete the old table?",
        ] {
            assert!(leaves_the_person_a_choice(answer), "{answer:?}");
        }
        for answer in [
            "Shall I write the tests too?",
            "I pushed the branch. The tests pass.",
            "I merged main in. Everything compiles. Shall I go on with the parser?",
            "",
        ] {
            assert!(!leaves_the_person_a_choice(answer), "{answer:?}");
        }
    }

    #[test]
    fn only_cagents_lets_a_chat_go_on() {
        let delivery = |from: &str, sender: &str, body: String| ItemContent::Delivery {
            kind: super::super::DeliveryKind::Message,
            from: from.into(),
            sender: sender.into(),
            summary: String::new(),
            body,
        };
        let body = go_on("run the tests", "fix it and run the tests");
        assert_eq!(
            step(&delivery("cagents", "", body.clone())),
            Some("run the tests")
        );
        assert_eq!(step(&delivery("cagents", "1a2b3c4d", body.clone())), None);
        assert_eq!(step(&delivery("reviewer", "1a2b3c4d", body)), None);
        let other = "The check \"test\" failed.".to_owned();
        assert_eq!(step(&delivery("cagents", "", other)), None);
    }
}
