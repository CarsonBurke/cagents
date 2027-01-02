//! What a chat is called, and the short form of a request that names one
//! nothing else does.
//!
//! A chat has one title, which [`ChatNames`] picks for every place that shows
//! it: its tab, the sidebar, Resume, notifications, the `cagents` listings and
//! the phone. The first of these it has:
//!
//! 1. the name the person gave its pane, else the name an agent gave it;
//! 2. the name the person gave the channel, for the channel's first chat;
//! 3. for an agent's chat, the name it was given and, after it, the title its
//!    provider wrote or until then its task; or the saved command or bot that
//!    started it ([`crate::agent_execution::agent_title`]);
//! 4. the title its provider wrote about the conversation. What a provider
//!    calls every new conversation, or picks at random, is not one: see
//!    [`crate::agent::muse::Opening`] and the ACP adapter's placeholders;
//! 5. a short form of the first thing asked in it ([`request_title`]): what
//!    was asked without who the agent is, what to read first, its reasons,
//!    links or afterthoughts. Where it shows, what doesn't fit fades rather
//!    than ending in an ellipsis;
//! 6. [`NEW_CHAT`].
//!
//! A given name stays until whoever gave it changes or clears it. The
//! automatic title below it changes only when
//!
//! - the provider first writes a title, or changes or withdraws its own; or
//! - the conversation opened with something that names no task, such as a
//!   greeting or a picture, and a later message is the first that does.
//!
//! A short form only examines a bounded prompt when conversation content
//! changes; it does not run inference or read history.

use crate::{github_identity::PullRequestKey, prompt_data};
use pulldown_cmark::{Event, LinkType, Options, Parser, Tag, TagEnd};
use std::{borrow::Cow, ops::Range};

const INPUT_BYTES: usize = 32 * 1024;
const INPUT_LINES: usize = 128;

/// What a chat is called until it has a title.
pub const NEW_CHAT: &str = "New chat";

/// Everything that names a chat. See the module's documentation for the
/// order and what each is.
#[derive(Debug, Clone, Copy, Default)]
pub struct ChatNames<'a> {
    /// The name the person gave the pane.
    pub person: Option<&'a str>,
    /// The name an agent gave the pane.
    pub agent: Option<&'a str>,
    /// The person's name for the channel whose first chat this is.
    pub channel: Option<&'a str>,
    /// What an agent's chat is called, as [`agent_title`] says it.
    ///
    /// [`agent_title`]: crate::agent_execution::agent_title
    pub started_as: Option<&'a str>,
    /// Its conversation's own title: the provider's, or its first request's.
    pub conversation: Option<&'a str>,
}

impl<'a> ChatNames<'a> {
    /// The chat's title, or `None` for one nothing names yet, which a reader
    /// is shown as [`NEW_CHAT`].
    pub fn title(self) -> Option<&'a str> {
        [
            self.person,
            self.agent,
            self.channel,
            self.started_as,
            self.conversation,
        ]
        .into_iter()
        .flatten()
        .find(|name| !name.trim().is_empty())
    }
}

/// Whether `title`, saved as a chat's own, says only that it had none when it
/// was saved: the name a build from before [`NEW_CHAT`] saved for a new chat
/// or one it could not name, or the line cagents heads another chat's message
/// or permission request with, which such a build took for a title.
pub fn is_unnamed_chat(title: &str, provider: crate::agent::Provider) -> bool {
    let title = title.trim();
    title.is_empty()
        || title == NEW_CHAT
        || title == provider.chat_title()
        || title == UNNAMED_CONVERSATION
        || crate::agent_execution::mailbox::opens_with_heading(title)
}

/// What a conversation that opened with nothing that could name it was
/// called.
pub const UNNAMED_CONVERSATION: &str = "Conversation";

/// What a managed pane is titled before the daemon says what to call its
/// agent, and its bot's. Panes older builds saved can still hold one, which
/// is no title of their conversation.
pub const UNLABELLED_AGENTS: [&str; 2] = ["Agent", "Automation"];

pub fn channel_title(text: &str) -> Option<String> {
    let title = crate::names::normalize_card_name(text)?;
    // Provider names can be numeric or emoji-only. Task meaningfulness belongs
    // to the prompt candidate policy, not this authoritative label sanitizer.
    if title.chars().count() <= 80 {
        return Some(title);
    }
    // One more than fits: a space there ends a word that fits whole. What is
    // cut says nothing of it; where it is shown, the title fades instead.
    let mut shortened: String = title.chars().take(81).collect();
    let end = shortened
        .rfind(' ')
        .filter(|end| *end > shortened.len() / 2);
    match end {
        Some(end) => shortened.truncate(end),
        None => drop(shortened.pop()),
    }
    Some(shortened.trim_end().to_owned())
}

/// The longest a request's line names its conversation whole.
const SHORT_WHOLE: usize = 45;
/// How far into a longer one its reasons or afterthoughts end the request:
/// further on, such words are more often part of it ("takes so long").
const REASONS_WITHIN: usize = 36;
/// The most of a longer one that names it. Where it shows, a title fades
/// what it has no room for, so this only bounds what a reason or an
/// afterthought didn't end sooner.
const SHORT: usize = 80;
/// Fewer characters than this seldom say what was asked.
const SHORT_LEAST: usize = 16;

/// The short form of a request that names the conversation it opens: the line
/// [`channel_title_from_prompt`] picks, else, for a request too short to read
/// as a task, such as "Refactor", its first line with words. A long line is
/// cut to its first [`SHORT`] characters or so, with nothing to say so.
pub fn request_title(prompt: &str) -> Option<String> {
    request_title_with_images(prompt, false)
}

/// Has a short form an earlier version saved read as one made now: without
/// the ellipsis it ended with where it was cut, since a title fades where it
/// overflows, and without the marks of what the request set in bold.
pub fn tidy_short_form(title: &mut String) {
    if let Some(kept) = title.strip_suffix('…') {
        let kept = kept.trim_end().len();
        title.truncate(kept);
    }
    if let Cow::Owned(plain) = without_bold_marks(title) {
        *title = plain;
    }
}

/// [`tidy_short_form`] for a channel's `title` that came from a prompt, the
/// only titles that are short forms, as a channel saved or sent by an earlier
/// version is read.
pub fn tidy_channel_title(title: &mut String, source: crate::model::ChannelTitleSource) {
    if source == crate::model::ChannelTitleSource::Prompt {
        tidy_short_form(title);
    }
}

/// `text` without the `**` pairs around what it sets in bold. A title draws
/// no Markdown. Others are the request's own words, as in `src/**/*.rs`,
/// `**kwargs` or `2 ** 8`.
fn without_bold_marks(text: &str) -> Cow<'_, str> {
    const MARK: &str = "**";
    let before = |at: usize| text[..at].chars().next_back();
    let after = |at: usize| text[at + MARK.len()..].chars().next();
    let opens = |at: usize| {
        before(at)
            .is_none_or(|c| c.is_whitespace() || matches!(c, '(' | '[' | '"' | '\'' | '“' | '‘'))
            && after(at).is_some_and(|c| !c.is_whitespace() && !matches!(c, '/' | '*'))
    };
    let closes = |at: usize| {
        before(at).is_some_and(|c| !c.is_whitespace() && !matches!(c, '/' | '*'))
            && after(at).is_none_or(|c| !c.is_alphanumeric() && !matches!(c, '/' | '*'))
    };
    let mut plain = String::new();
    let mut kept = 0;
    let mut opened = None;
    for (at, _) in text.match_indices(MARK) {
        match opened {
            Some(start) if closes(at) => {
                plain.push_str(&text[kept..start]);
                plain.push_str(&text[start + MARK.len()..at]);
                kept = at + MARK.len();
                opened = None;
            }
            // Of two that open, the later is the one a closing mark ends.
            _ if opens(at) => opened = Some(at),
            _ => {}
        }
    }
    if kept == 0 {
        return Cow::Borrowed(text);
    }
    plain.push_str(&text[kept..]);
    Cow::Owned(plain)
}

/// [`request_title`] for a prompt with independently known image attachments.
pub fn request_title_with_images(prompt: &str, has_image: bool) -> Option<String> {
    let mut lines = candidates(prompt, has_image).peekable();
    let first = lines.peek().map(|(_, title)| title.clone());
    best_task(lines).or(first).map(shortened)
}

/// `title`, a request's line, less what a list of chats has no room for. The
/// links go first, then what follows the first sentence or gives its reasons,
/// then whole words from the end.
fn shortened(title: String) -> String {
    if title.chars().count() <= SHORT_WHOLE {
        return title;
    }
    let short = without_links(&title).map_or_else(|| cut_short(&title), |text| cut_short(&text));
    // A title that names no task gives way to a later message's.
    if names_task(&title) && !names_task(&short) {
        return title;
    }
    short
}

/// `title` without its bare links, or `None` when it has none or little else.
fn without_links(title: &str) -> Option<String> {
    let is_link = |word: &&str| word.contains("://");
    title.split(' ').any(|word| is_link(&word)).then_some(())?;
    let rest = title
        .split(' ')
        .filter(|word| !is_link(word))
        .collect::<Vec<_>>()
        .join(" ");
    has_task_words(&rest).then_some(rest)
}

fn cut_short(title: &str) -> String {
    if title.chars().count() <= SHORT_WHOLE {
        return title.to_owned();
    }
    // Where the request itself ends, if it ends early: a sentence, or the
    // reasons or afterthoughts that follow it.
    if let Some(kept) = words_within(title, REASONS_WITHIN) {
        let mut start = 0;
        let next = title[kept.len()..].split_whitespace().next();
        for word in kept.split(' ').chain(next) {
            let before = title[..start].trim_end();
            if before.chars().count() >= SHORT_LEAST
                && (before.ends_with(['.', '!', '?', ';'])
                    || word == "–"
                    || word == "—"
                    || AFTERTHOUGHTS.contains(&word))
            {
                return before
                    .trim_end_matches(['.', '!', ';', ',', ':'])
                    .to_owned();
            }
            start += word.len() + 1;
        }
    }
    let Some(mut kept) = words_within(title, SHORT) else {
        // One long word, or a script that puts no spaces between them.
        let end = title
            .char_indices()
            .nth(SHORT)
            .map_or(title.len(), |(end, _)| end);
        return title[..end].trim_end().to_owned();
    };
    if kept.len() == title.len() {
        // Whole, it reads as written.
        return title.to_owned();
    }
    while let Some((before, last)) = kept.rsplit_once(' ')
        && before.chars().count() >= SHORT_LEAST
        && LINKING_WORDS.contains(&last.to_ascii_lowercase().as_str())
    {
        kept = before;
    }
    kept.trim_end_matches([',', ';', ':', '.', '-', ' '])
        .to_owned()
}

/// The whole words of `title` in its first `chars` characters, or `None` when
/// fewer than [`SHORT_LEAST`] characters of them end at a space.
fn words_within(title: &str, chars: usize) -> Option<&str> {
    let end = title
        .char_indices()
        .nth(chars)
        .map_or(title.len(), |(end, _)| end);
    let kept = &title[..end];
    if end == title.len() || title[end..].starts_with(' ') {
        return Some(kept);
    }
    kept.rfind(' ')
        .filter(|space| kept[..*space].chars().count() >= SHORT_LEAST)
        .map(|space| &kept[..space])
}

/// What opens the reasons and conditions of a request already made.
const AFTERTHOUGHTS: &[&str] = &["so", "because", "since", "but", "unless", "whereas"];

/// Words that say nothing at the end of a cut title.
const LINKING_WORDS: &[&str] = &[
    "a", "an", "the", "of", "to", "in", "on", "at", "for", "and", "or", "with", "by", "from",
    "that", "is", "are", "as", "its", "their", "our", "my", "this", "when", "which",
];

/// Whether a request's short form names a task, so no later message of the
/// conversation replaces it.
pub fn names_task(title: &str) -> bool {
    channel_title_from_prompt_with_images(title, true).is_some()
}

/// Keeps in `title` what a conversation's messages, given in turn, call it:
/// the first that names a task, else the first with words.
pub fn title_from_next_request(title: &mut Option<String>, prompt: &str, has_image: bool) {
    if title.as_deref().is_some_and(names_task) {
        return;
    }
    if let Some(next) = request_title_with_images(prompt, has_image)
        && (title.is_none() || names_task(&next))
    {
        *title = Some(next);
    }
}

/// Prefer a task-bearing instruction to greetings, quoted context, commands
/// and pasted scaffolding. Equal candidates retain their original order.
pub fn channel_title_from_prompt(prompt: &str) -> Option<String> {
    channel_title_from_prompt_with_images(prompt, false)
}

/// Name a submitted or saved prompt with independently known image attachments.
pub fn channel_title_from_prompt_with_images(prompt: &str, has_image: bool) -> Option<String> {
    best_task(candidates(prompt, has_image))
}

/// What a task the person wrote themselves scores: no later line beats it.
const BEST_SCORE: usize = 3;

fn best_task(lines: impl Iterator<Item = (Option<usize>, String)>) -> Option<String> {
    let mut best: Option<(usize, String)> = None;
    for (score, title) in lines {
        if let Some(score) = score
            && best.as_ref().is_none_or(|(previous, _)| score > *previous)
        {
            best = Some((score, title));
            if score == BEST_SCORE {
                break;
            }
        }
    }
    best.map(|(_, title)| title)
}

/// Each line that could title the prompt, in order, with its score as a task,
/// or `None` for one whose words name none.
fn candidates(
    prompt: &str,
    mut has_image: bool,
) -> impl Iterator<Item = (Option<usize>, String)> + '_ {
    let prompt = crate::agent_execution::mailbox::naming_words(prompt);
    // What cagents says of the values under a request is no part of it.
    let prompt = prompt_data::instructions(prompt).unwrap_or(prompt);
    let limit = prompt.floor_char_boundary(prompt.len().min(INPUT_BYTES));
    let prompt = &prompt[..limit];
    let command = crate::chat::claude_command_parts(prompt);
    let command_title = command.and_then(|(name, arguments, _)| {
        titled(&format!("{name} {arguments}"), false, has_image, None)
    });
    let markup = if command.is_none() && prompt.contains("]:") {
        parse_link_markup(prompt)
    } else {
        None
    };
    let mut markup = markup.map(|parsed| {
        (
            parsed.links.into_iter().peekable(),
            parsed.visible.into_iter().peekable(),
            parsed.metadata,
        )
    });
    let mut offset = 0;
    let mut fence = None;
    let mut context_depth = 0usize;
    let lines = prompt
        .split_inclusive('\n')
        .take(if command.is_some() { 0 } else { INPUT_LINES })
        .filter_map(move |source| {
            let start = offset;
            offset += source.len();
            let line = source
                .strip_suffix('\n')
                .map_or(source, |line| line.strip_suffix('\r').unwrap_or(line));
            let cleaned;
            let (text, with_image) = if let Some((links, _, metadata)) = markup.as_mut() {
                if metadata
                    .iter()
                    .any(|span| span.start < offset && start < span.end)
                {
                    return None;
                }
                replace_parsed_links(line, start, links)
            } else {
                cleaned = without_image_placeholders(line);
                (
                    without_markdown_links(&cleaned),
                    matches!(cleaned, Cow::Owned(_)),
                )
            };
            let source = if markup.is_some() && text.unlinked.is_some() {
                line
            } else {
                &text.display
            }
            .trim();
            let quoted = source.starts_with('>');
            let source = source.trim_start_matches(['>', ' ']);
            if source.starts_with("```") || source.starts_with("~~~") {
                let marker = source.as_bytes()[0];
                if fence == Some(marker) {
                    fence = None;
                } else if fence.is_none() {
                    fence = Some(marker);
                }
                return None;
            }
            if fence.is_some() {
                return None;
            }
            if matches!(
                source,
                "<INSTRUCTIONS>" | "<environment_context>" | "<system-reminder>"
            ) {
                context_depth += 1;
                return None;
            }
            if matches!(
                source,
                "</INSTRUCTIONS>" | "</environment_context>" | "</system-reminder>"
            ) {
                context_depth = context_depth.saturating_sub(1);
                return None;
            }
            if context_depth != 0 || source.starts_with("# AGENTS.md") || source.starts_with('<') {
                return None;
            }
            if let Some((_, visible, _)) = markup.as_mut() {
                while visible.peek().is_some_and(|span| span.end <= start) {
                    visible.next();
                }
                if text.unlinked.is_none()
                    && !visible.peek().is_some_and(|span| span.start < offset)
                {
                    return None;
                }
            }
            if !quoted && with_image {
                has_image = true;
            }
            titled(
                text.display.trim().trim_start_matches(['>', ' ']),
                quoted,
                has_image || with_image,
                text.unlinked.as_deref(),
            )
        });
    command_title.into_iter().chain(lines)
}

/// `line` as a title: as a task, with its score, else as its words.
fn titled(
    line: &str,
    quoted: bool,
    with_image: bool,
    unlinked: Option<&str>,
) -> Option<(Option<usize>, String)> {
    let line = &*without_bold_marks(line);
    candidate(line, quoted, with_image, unlinked)
        .map(|(score, title)| (Some(score), title))
        .or_else(|| words(line).map(|title| (None, title)))
}

/// The words of a line that names no task, less its Markdown marks. A caption
/// for something attached is not the person's.
fn words(line: &str) -> Option<String> {
    let line = line.trim();
    let unmarked = line.trim_start_matches('#');
    let line = if line.len() - unmarked.len() <= 6
        && (unmarked.is_empty() || unmarked.starts_with(char::is_whitespace))
    {
        unmarked.trim()
    } else {
        line
    };
    let line = line
        .strip_prefix("__")
        .and_then(|line| line.strip_suffix("__"))
        .unwrap_or(line);
    // A line that is only the courtesy, such as "Task:", keeps it.
    let bare = without_courtesy(line);
    let line = if bare.chars().any(char::is_alphanumeric) {
        bare
    } else {
        Cow::Borrowed(line)
    };
    let line = line.trim_end_matches([':', '.', '!']).trim();
    let lower = line.to_ascii_lowercase();
    if !line.chars().any(char::is_alphanumeric)
        || ATTACHMENT_CAPTIONS
            .iter()
            .any(|caption| lower.starts_with(caption))
    {
        return None;
    }
    channel_title(line)
}

/// How cagents introduces what it attaches to a prompt, and the comments the
/// person or an agent sends an agent.
const ATTACHMENT_CAPTIONS: &[&str] = &[
    "image inputs (in order)",
    "unlabeled image",
    "attached file",
    "context: the person's feedback on candidate ",
    "context: an agent's feedback on candidate ",
    "comment 1",
];

/// `line` less a courtesy such as "please", whose next word then opens it.
fn without_courtesy(line: &str) -> Cow<'_, str> {
    let rest = strip_courtesy(line);
    if rest.len() == line.len() {
        return rest.into();
    }
    raised(rest)
}

/// `line` opening with a capital. A word that isn't plain, such as a file's
/// name, keeps its spelling.
fn raised(line: &str) -> Cow<'_, str> {
    let word = line.split_whitespace().next().unwrap_or_default();
    if word.is_empty() || !word.bytes().all(|byte| byte.is_ascii_lowercase()) {
        return line.into();
    }
    let mut raised = line.to_owned();
    raised[..1].make_ascii_uppercase();
    raised.into()
}

/// What an agent was told before its task, in the same line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Opening {
    None,
    /// What to read first, or who it is up to where its task is announced.
    BeforeTask,
    /// Who it is. What follows is as often more about its place as its task.
    Role,
}

/// `line` as it asks for something: less its marks, courtesies, and the
/// sentences that say nothing of its task, which are who the agent is and
/// which files to read first. `None` where nothing else is in it.
fn without_opening(line: &str) -> Option<(Cow<'_, str>, Opening)> {
    let mut rest = line;
    let mut opening = Opening::None;
    loop {
        let mut courtesy = false;
        let mut announced = false;
        loop {
            let unmarked = strip_marks(rest);
            let plain = strip_courtesy(unmarked);
            courtesy |= plain.len() != unmarked.len();
            announced |= strip_prefix(unmarked, TASK_OPENINGS).len() != unmarked.len();
            if plain.len() == rest.len() {
                break;
            }
            rest = plain;
        }
        let end = sentence_end(rest);
        let sentence = &rest[..end.unwrap_or(rest.len())];
        if gives_role(sentence) {
            opening = Opening::Role;
        } else if only_says_what_to_read(sentence) {
            opening = match opening {
                Opening::None => Opening::BeforeTask,
                said => said,
            };
        } else if opening == Opening::None || !goes_on_about_it(sentence) {
            if announced && opening == Opening::Role {
                opening = Opening::BeforeTask;
            }
            let rest = if courtesy { raised(rest) } else { rest.into() };
            return Some((rest, opening));
        }
        rest = rest[end?..].trim_start();
    }
}

/// Where the first sentence of `text` ends, if another follows it. A word in
/// lower case after a full stop goes on with an abbreviation, as in "e.g. this".
fn sentence_end(text: &str) -> Option<usize> {
    text.match_indices(['.', '!', '?'])
        .map(|(at, _)| at + 1)
        .find(|end| {
            let after = &text[*end..];
            let next = after.trim_start();
            next.len() < after.len() && !next.starts_with(char::is_lowercase)
        })
}

/// Whether `sentence` says who the agent is or where it works. "You are still
/// showing the old name" is about what it did.
fn gives_role(sentence: &str) -> bool {
    let sentence = sentence.to_ascii_lowercase();
    if [
        "you review ",
        "you work as ",
        "you work at ",
        "you work for ",
        "you work in ",
        "you work on ",
        "you work with ",
        "act as ",
    ]
    .iter()
    .any(|opening| sentence.starts_with(opening))
    {
        return true;
    }
    ["you are ", "you're ", "you\u{2019}re "]
        .iter()
        .find_map(|opening| sentence.strip_prefix(opening))
        .and_then(|role| role.split_whitespace().next())
        .is_some_and(|word| {
            matches!(
                word,
                "a" | "an"
                    | "the"
                    | "my"
                    | "our"
                    | "now"
                    | "one"
                    | "part"
                    | "acting"
                    | "continuing"
                    | "replacing"
                    | "responsible"
                    | "taking"
                    | "working"
            )
        })
}

/// Whether a sentence after an opening one is still about what that named, as
/// in "It is your brief". "This time skip the tag" is not.
fn goes_on_about_it(sentence: &str) -> bool {
    let sentence = sentence.to_ascii_lowercase().replace('\u{2019}', "'");
    let mut words = sentence.split_whitespace();
    match words.next() {
        Some("it's" | "that's" | "they're") => true,
        Some("it" | "that" | "this" | "they" | "these" | "those") => {
            words.next().is_some_and(|verb| {
                [
                    "is",
                    "are",
                    "was",
                    "were",
                    "has",
                    "have",
                    "says",
                    "say",
                    "tells",
                    "tell",
                    "gives",
                    "give",
                    "holds",
                    "hold",
                    "lists",
                    "list",
                    "explains",
                    "explain",
                    "contains",
                    "contain",
                    "describes",
                    "describe",
                    "covers",
                    "cover",
                    "applies",
                    "apply",
                ]
                .contains(&verb)
            })
        }
        _ => false,
    }
}

/// Whether `sentence` only names files to read before the task or to follow in
/// it, as in "Read first: /srv/brief.md" and "First read CLAUDE.md in full and
/// follow it". "Read docs/design.md" or "Follow docs/release.md" alone may be
/// all that is asked, and what else a sentence says, as in "Read notes.md and
/// fix what it lists", is.
fn only_says_what_to_read(sentence: &str) -> bool {
    let mut names_file = false;
    let mut is_before_task = false;
    let mut last = "";
    let sentence = sentence.to_ascii_lowercase();
    for (index, word) in sentence.split_whitespace().enumerate() {
        let word = word.trim_matches(|c: char| !c.is_alphanumeric() && !matches!(c, '/' | '~'));
        match word {
            "read" | "reading" | "follow" | "obey" | "start" | "before" | "first" => {}
            _ if index == 0 => return false,
            "and" | "then" | "by" | "in" | "full" | "fully" | "carefully" | "completely"
            | "exactly" | "strictly" | "closely" | "anything" | "else" | "it" | "them" | "its"
            | "the" | "this" | "these" | "brief" | "file" | "files" | "instructions" | "rules"
            | "now" | "" => {}
            _ if !word.contains("://") && (word.contains('/') || word.ends_with(".md")) => {
                names_file = true;
            }
            _ => return false,
        }
        is_before_task |= matches!(word, "first" | "before" | "full")
            || index > 0 && matches!(word, "follow" | "obey");
        last = word;
    }
    // Cut short at a word that leads on to the task.
    names_file && is_before_task && !matches!(last, "and" | "then")
}

/// The programs a prompt that is only a command most often runs.
const PROGRAMS: &[&str] = &[
    "cargo", "git", "npm", "pnpm", "yarn", "python", "python3", "cd", "curl", "wget",
];

/// Whether `text` is a shell command under a time limit, as in "timeout 115
/// bash /srv/check.sh". "timeout 30 is too short" is not.
fn is_timed_command(text: &str) -> bool {
    let mut words = text.trim_start_matches(['`', ' ']).split_whitespace();
    words.next() == Some("timeout")
        && words
            .next()
            .is_some_and(|limit| limit.starts_with(|c: char| c.is_ascii_digit()))
        && words.next().is_some_and(|program| {
            program.contains('/')
                || matches!(program, "bash" | "sh" | "zsh")
                || PROGRAMS.contains(&program)
        })
}

/// `line` less the timed command it only introduces, as in "Lean check:
/// timeout 115 bash /srv/check.sh", or `None` for a command alone.
fn without_command(line: &str) -> Option<&str> {
    if is_timed_command(line) {
        return None;
    }
    Some(match line.split_once(": ") {
        Some((label, command)) if is_timed_command(command) => label,
        _ => line,
    })
}

/// Whether the short form of a request says nothing of what was asked: it
/// only says who an agent is, what to read first or which command to run.
pub fn names_nothing(title: &str) -> bool {
    match without_opening(title) {
        None => true,
        Some((rest, opening)) => {
            without_command(&rest).is_none() || opening != Opening::None && !names_task(title)
        }
    }
}

/// `line` less its list, heading or quotation marks.
fn strip_marks(line: &str) -> &str {
    let line = line.trim_start_matches(['#', '*', '-', ' ', '"', '“', '”']);
    line.split_once(". ")
        .filter(|(prefix, _)| !prefix.is_empty() && prefix.chars().all(|c| c.is_ascii_digit()))
        .map_or(line, |(_, rest)| rest.trim_start_matches(['*', ' ']))
}

/// What announces a task.
const TASK_OPENINGS: &[&str] = &[
    "task:",
    "request:",
    "brief:",
    "your task is to ",
    "your job is to ",
];

fn strip_courtesy(line: &str) -> &str {
    strip_prefix(
        strip_prefix(line, TASK_OPENINGS),
        &[
            "please ",
            "can you ",
            "could you ",
            "i want you to ",
            "i'd like you to ",
            "i would like you to ",
            "i need you to ",
            "we need to ",
            "we should ",
            "let's ",
            "help me ",
        ],
    )
}

fn candidate(
    line: &str,
    quoted: bool,
    with_image: bool,
    unlinked: Option<&str>,
) -> Option<(usize, String)> {
    let (line, mut opening) = without_opening(line)?;
    let line = without_command(&line)?;
    if line.is_empty() || line.starts_with(['$', '@']) {
        return None;
    }
    let lower = line.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "image inputs (in order):" | "unlabeled image"
    ) {
        return None;
    }
    if [
        "context:",
        "instructions:",
        "hello",
        "hi there",
        "user request",
        "unlabeled image:",
        "attached file:",
        "attached file (read this exact path):",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix))
    {
        return None;
    }
    // A skill's prose arguments can title the work. When its argument is
    // a pull request, the command and PR together say what was requested.
    let unlinked = match unlinked {
        Some(text) => Some(without_opening(text.trim_start_matches(['>', ' ']))?.0),
        None => None,
    };
    let unlinked = unlinked.as_deref();
    let mut command = None;
    let told;
    let line = if let Some(invocation) = line.strip_prefix('/') {
        let (name, arguments) = invocation.split_once(char::is_whitespace)?;
        let from_source = unlinked.is_none_or(|source| {
            source
                .strip_prefix('/')
                .and_then(|invocation| invocation.split_whitespace().next())
                == Some(name)
        });
        if from_source {
            if !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_.:".contains(&byte))
            {
                command = Some(name);
            }
            let arguments = arguments.trim();
            match without_opening(arguments)? {
                (_, Opening::None) => arguments,
                (rest, said) => {
                    opening = said;
                    told = rest;
                    told.as_ref()
                }
            }
        } else {
            line
        }
    } else {
        line
    };
    if command.is_none() && unlinked.is_some_and(|text| !has_task_words(text)) {
        return None;
    }
    let pull = leading_pull_request(line);
    let pull_title = pull
        .as_ref()
        .is_some_and(|(_, prose)| command.is_some() || !prose.is_empty());
    let text = match pull {
        Some((number, prose)) if pull_title => {
            let title = match command {
                Some(command) if prose.is_empty() => format!("{command} #{number}"),
                Some(command) => format!("{command} #{number} {prose}"),
                None => format!("#{number} {prose}"),
            };
            Cow::Owned(title)
        }
        _ if reference(line) => return None,
        _ => Cow::Borrowed(line),
    };
    let line = text.trim_end_matches(['"', '“', '”', '*']).trim_end();
    // One question about an image can be the whole task. Keep its question
    // mark and require an actual word; an attachment caption alone is no task.
    let image_question = with_image
        && line.strip_suffix('?').is_some_and(|question| {
            !question.trim().contains(char::is_whitespace)
                && question.chars().any(char::is_alphabetic)
        });
    let line = if image_question {
        line
    } else {
        line.trim_end_matches(['"', '“', '”', '.', '?', '!', '*'])
            .trim_end()
    };
    let words: Vec<_> = line.split_whitespace().take(48).collect();
    if words.len() < 2 && !image_question {
        return None;
    }
    let task = words.iter().take(4).any(|word| {
        matches!(
            word.trim_matches(|c: char| !c.is_alphabetic())
                .to_ascii_lowercase()
                .as_str(),
            "review"
                | "investigate"
                | "fix"
                | "implement"
                | "build"
                | "add"
                | "remove"
                | "improve"
                | "analyze"
                | "analyse"
                | "compare"
                | "optimize"
                | "debug"
                | "design"
                | "test"
                | "audit"
                | "explain"
                | "find"
                | "update"
                | "refactor"
                | "check"
                | "evaluate"
                | "resolve"
        )
    });
    if words.first().is_some_and(|word| PROGRAMS.contains(word)) {
        return None;
    }
    // What follows who the agent is, in the same line, is as often more about
    // its place as its task.
    let asks = words.first().is_some_and(|word| {
        [
            "Close", "Create", "Delete", "Finish", "Land", "List", "Make", "Merge", "Move", "Open",
            "Port", "Rename", "Replace", "Report", "Run", "Ship", "Solve", "Write",
        ]
        .contains(word)
    });
    if opening == Opening::Role && !task && !asks {
        return None;
    }
    let meaningful = words
        .iter()
        .filter(|word| word.chars().filter(|c| c.is_alphabetic()).count() >= 3)
        .count();
    // "Land PR 12510" says all there is to say, and so does "Merge it" once who
    // the agent is has said what.
    let asks_briefly =
        asks && (opening != Opening::None || line.contains(|c: char| c.is_ascii_digit()));
    if meaningful < 2 && !task && !asks_briefly && !pull_title && !image_question {
        return None;
    }
    let text = line.replace('`', "");
    let title = channel_title(&text)?;
    let score = usize::from(task) * 2 + usize::from(!quoted);
    Some((score, title))
}

fn leading_pull_request(line: &str) -> Option<(u64, &str)> {
    if !line.starts_with("https://") {
        return None;
    }
    let (url, prose) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    // A link to part of the pull request still names the pull request. Only
    // its validated number goes into the title.
    let base = url.split(['?', '#']).next()?.trim_end_matches(['.', ',']);
    let key = PullRequestKey::from_url(base).ok()?;
    let prose = prose.trim();
    let prose = if has_task_words(prose) { prose } else { "" };
    Some((key.number, prose))
}

/// A sequence of references is no more of a request than one link. A skill
/// can still name the work through its command and pull request alone.
fn has_task_words(text: &str) -> bool {
    text.split_whitespace().take(48).any(|token| {
        if token.contains(['/', '\\']) {
            return false;
        }
        let word = token.trim_matches(|character: char| !character.is_alphabetic());
        !word.is_empty()
            && word
                .chars()
                .all(|character| character.is_alphabetic() || matches!(character, '-' | '\'' | '’'))
            && !["and", "or", "with", "vs", "via", "see", "then", "plus"]
                .iter()
                .any(|connector| word.eq_ignore_ascii_case(connector))
    })
}

/// The caption Claude and Codex add for an attachment does not describe the
/// conversation. Preserve the surrounding prompt, including inline text.
fn without_image_placeholders(text: &str) -> std::borrow::Cow<'_, str> {
    let mut cleaned = String::new();
    let mut start = 0;
    for (index, _) in text.match_indices('[') {
        let tail = &text[index..];
        let fixed = [
            "[image]",
            "[Image shown in the conversation]",
            "[Image unavailable or exceeds the 16 MiB image limit]",
        ];
        let end = fixed
            .iter()
            .find(|marker| tail.starts_with(**marker))
            .map(|marker| index + marker.len())
            .or_else(|| {
                let label = tail.strip_prefix("[Image ")?;
                let digits = label.bytes().take_while(u8::is_ascii_digit).count();
                (digits > 0 && label.as_bytes().get(digits) == Some(&b']'))
                    .then_some(index + "[Image ".len() + digits + 1)
            });
        if let Some(end) = end {
            cleaned.push_str(&text[start..index]);
            cleaned.push(' ');
            start = end;
        }
    }
    if start == 0 {
        std::borrow::Cow::Borrowed(text)
    } else {
        cleaned.push_str(&text[start..]);
        std::borrow::Cow::Owned(cleaned)
    }
}

struct MarkdownTitleLine<'a> {
    display: Cow<'a, str>,
    /// The words eligible to establish a task independently of link labels.
    unlinked: Option<String>,
}

struct LinkMarkup {
    span: Range<usize>,
    label: String,
}

#[derive(Default)]
struct ParsedPrompt {
    links: Vec<LinkMarkup>,
    visible: Vec<Range<usize>>,
    metadata: Vec<Range<usize>>,
}

/// Use the same reference grammar as the transcript, including definitions
/// after the request. Only this path needs a document-wide parse.
fn parse_link_markup(prompt: &str) -> Option<ParsedPrompt> {
    // Inline math would pair the `$` of adjacent skill mentions such as
    // `[$a](…) and [$b](…)` and swallow both links, so titles read it as text.
    let options = crate::markdown_syntax::TRANSCRIPT_OPTIONS.difference(Options::ENABLE_MATH);
    let parser = Parser::new_ext(prompt, options);
    let has_definitions = parser.reference_definitions().iter().next().is_some();
    let mut parsed = ParsedPrompt::default();
    let mut link: Option<LinkMarkup> = None;
    let mut metadata = false;
    for (event, span) in parser.into_offset_iter() {
        match event {
            Event::Start(Tag::MetadataBlock(_)) => {
                parsed.metadata.push(span);
                metadata = true;
                continue;
            }
            Event::End(TagEnd::MetadataBlock(_)) => metadata = false,
            _ => {}
        }
        if metadata {
            continue;
        }
        // Reference definitions emit no events. Keep other rendered text so
        // the candidate scan can skip both definitions and front matter.
        if matches!(
            event,
            Event::Text(_) | Event::Code(_) | Event::Html(_) | Event::InlineHtml(_)
        ) {
            parsed.visible.push(span.clone());
        }
        if let Some(outer) = &mut link {
            match event {
                Event::End(TagEnd::Link | TagEnd::Image) if span == outer.span => {
                    parsed.links.extend(link.take());
                }
                Event::Text(text) | Event::Code(text) => {
                    outer.label.push_str(&text);
                }
                Event::SoftBreak | Event::HardBreak => outer.label.push(' '),
                _ => {}
            }
        } else if matches!(
            event,
            Event::Start(Tag::Link { link_type, .. } | Tag::Image { link_type, .. })
                if matches!(link_type, LinkType::Inline | LinkType::Reference | LinkType::Collapsed | LinkType::Shortcut)
        ) {
            link = Some(LinkMarkup {
                span,
                label: String::new(),
            });
        }
    }
    (has_definitions || !parsed.metadata.is_empty()).then_some(parsed)
}

fn replace_parsed_links<'a>(
    line: &'a str,
    start: usize,
    links: &mut std::iter::Peekable<impl Iterator<Item = LinkMarkup>>,
) -> (MarkdownTitleLine<'a>, bool) {
    let end = start + line.len();
    let mut display = String::new();
    let mut unlinked = String::new();
    let mut with_image = false;
    let mut at = start;
    while let Some(entry) = links.peek() {
        if entry.span.end <= at {
            links.next();
        } else if entry.span.start >= end {
            break;
        } else {
            if entry.span.start >= at {
                let unchanged =
                    without_image_placeholders(&line[at - start..entry.span.start - start]);
                with_image |= matches!(unchanged, Cow::Owned(_));
                display.push_str(&unchanged);
                display.push_str(&entry.label);
                unlinked.push_str(&unchanged);
            }
            unlinked.push(' ');
            at = entry.span.end.min(end);
            if at == end {
                break;
            }
        }
    }
    let remaining = without_image_placeholders(&line[at - start..]);
    with_image |= matches!(remaining, Cow::Owned(_));
    let title = if at == start {
        MarkdownTitleLine {
            display: remaining,
            unlinked: None,
        }
    } else {
        display.push_str(&remaining);
        unlinked.push_str(&remaining);
        MarkdownTitleLine {
            display: Cow::Owned(display),
            unlinked: Some(unlinked),
        }
    };
    (title, with_image)
}

/// A Markdown link, such as the `[$solve-task](/home/me/.codex/skills/…)`
/// Codex writes for a skill mention, reads as its text, as does a link in
/// another link's text. An image reads as its alternative text. Anything
/// that only resembles a link stays as written: a bracket with no target
/// after it, an escaped bracket, or a link quoted in a code span.
///
/// Find each link once so the displayed title can keep its label while
/// task detection uses only text outside links.
fn without_markdown_links(text: &str) -> MarkdownTitleLine<'_> {
    let plain = || MarkdownTitleLine {
        display: Cow::Borrowed(text),
        unlinked: None,
    };
    if !text.contains("](") {
        return plain();
    }
    let bytes = text.as_bytes();
    let parens = matching_parens(bytes);
    let spans = CodeSpans::new(bytes);
    // What is kept, and the spans of it that open links found later, which
    // are left out once every link is known.
    let mut kept = Vec::with_capacity(bytes.len());
    let mut openers = Vec::new();
    let mut cuts: Vec<std::ops::Range<usize>> = Vec::new();
    let mut links: Vec<std::ops::Range<usize>> = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        let next = match bytes[index] {
            b'\\' if index + 1 < bytes.len() => index + 2,
            b'`' => {
                // A run, or what an escape left of one, is literal unless a
                // run as long closes it.
                let mut end = index;
                while end < bytes.len() && bytes[end] == b'`' {
                    end += 1;
                }
                spans.close(index, end).unwrap_or(end)
            }
            b'[' => {
                let image = index > 0 && bytes[index - 1] == b'!' && !escaped(bytes, index - 1);
                let offset = usize::from(image);
                openers.push((kept.len() - offset, index - offset));
                index + 1
            }
            b']' => {
                let target = (index + 1 < bytes.len() && bytes[index + 1] == b'(')
                    .then(|| parens[index + 1])
                    .flatten()
                    .filter(|&end| !text[index + 2..end].trim().is_empty());
                match (openers.pop(), target) {
                    (Some((opener, source)), Some(end)) => {
                        let start = opener + usize::from(kept[opener] == b'!');
                        cuts.push(opener..start + 1);
                        // A closing outer link owns the labels of links nested in it.
                        while links.last().is_some_and(|link| link.start > source) {
                            links.pop();
                        }
                        links.push(source..end + 1);
                        index = end + 1;
                        continue;
                    }
                    _ => index + 1,
                }
            }
            _ => index + 1,
        };
        kept.extend_from_slice(&bytes[index..next]);
        index = next;
    }
    if links.is_empty() {
        return plain();
    }
    cuts.sort_unstable_by_key(|cut| cut.start);
    let mut out = Vec::with_capacity(kept.len());
    let mut from = 0;
    for cut in cuts {
        out.extend_from_slice(&kept[from..cut.start]);
        from = cut.end;
    }
    out.extend_from_slice(&kept[from..]);
    let mut unlinked = String::new();
    let mut from = 0;
    for link in links {
        unlinked.push_str(&text[from..link.start]);
        unlinked.push(' ');
        from = link.end;
    }
    unlinked.push_str(&text[from..]);
    // Only whole ASCII brackets and exclamation marks were cut.
    MarkdownTitleLine {
        display: Cow::Owned(String::from_utf8(out).expect("cut at ASCII")),
        unlinked: Some(unlinked),
    }
}

/// Whether the byte at `index` follows an unescaped backslash.
fn escaped(bytes: &[u8], index: usize) -> bool {
    bytes[..index]
        .iter()
        .rev()
        .take_while(|&&byte| byte == b'\\')
        .count()
        % 2
        == 1
}

/// For each `(`, the index of the `)` that closes it past nested pairs, as
/// a path or a URL holds them, and past escaped ones.
fn matching_parens(bytes: &[u8]) -> Vec<Option<usize>> {
    let mut matches = vec![None; bytes.len()];
    let mut open = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            // An escaped parenthesis is part of the target.
            b'\\' => index += 1,
            b'(' => open.push(index),
            b')' => {
                if let Some(start) = open.pop() {
                    matches[start] = Some(index);
                }
            }
            _ => {}
        }
        index += 1;
    }
    matches
}

/// The runs of backticks in `bytes`, by length, each in order: a code span
/// opened by a run ends at the next run exactly as long.
struct CodeSpans(std::collections::HashMap<usize, Vec<(usize, usize)>>);

impl CodeSpans {
    fn new(bytes: &[u8]) -> Self {
        let mut runs: std::collections::HashMap<usize, Vec<(usize, usize)>> =
            std::collections::HashMap::new();
        let mut index = 0;
        while index < bytes.len() {
            let start = index;
            while index < bytes.len() && bytes[index] == b'`' {
                index += 1;
            }
            if index > start {
                runs.entry(index - start).or_default().push((start, index));
            } else {
                index += 1;
            }
        }
        Self(runs)
    }

    /// Past the code span the backticks from `start` to `end` open, if any
    /// run as long closes it.
    fn close(&self, start: usize, end: usize) -> Option<usize> {
        let runs = self.0.get(&(end - start))?;
        let next = runs.partition_point(|&(run, _)| run < end);
        runs.get(next).map(|&(_, close)| close)
    }
}

pub fn image_placeholder_prompt(text: &str) -> bool {
    // Most prompts have no attachment marker. Bound the detection the same way
    // the title parser bounds ordinary prompt text.
    text.len() <= INPUT_BYTES
        && (text.contains("[Image ") || text.contains("[image]"))
        && without_image_placeholders(text).trim().is_empty()
}

fn strip_prefix<'a>(mut text: &'a str, prefixes: &[&str]) -> &'a str {
    for _ in 0..3 {
        let Some(prefix) = prefixes.iter().find(|prefix| {
            text.get(..prefix.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
        }) else {
            break;
        };
        text = text[prefix.len()..].trim_start();
    }
    text
}

fn reference(text: &str) -> bool {
    let text = text.trim();
    text.starts_with("https://")
        || text.starts_with("http://")
        || (!text.contains(char::is_whitespace)
            && (text.starts_with('/') || text.starts_with("./") || text.starts_with("../")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_with_values_under_it_is_called_after_its_own_words() {
        let mut prompt = prompt_data::Prompt::new("ok");
        prompt.data([("title", "Fix the saved rows".into())]);
        assert_eq!(request_title(&prompt.finish()).as_deref(), Some("ok"));
    }

    #[test]
    fn a_chat_is_called_what_the_person_called_it_before_anything_else() {
        let every = ChatNames {
            person: Some("Mine"),
            agent: Some("An agent's"),
            channel: Some("The channel's"),
            started_as: Some("scout · check the lane"),
            conversation: Some("Fix history paging"),
        };
        let mut names = every;
        assert_eq!(names.title(), Some("Mine"));
        names.person = None;
        assert_eq!(names.title(), Some("An agent's"));
        names.agent = Some(" ");
        assert_eq!(names.title(), Some("The channel's"));
        names.channel = None;
        assert_eq!(names.title(), Some("scout · check the lane"));
        names.started_as = None;
        assert_eq!(names.title(), Some("Fix history paging"));
        names.conversation = None;
        assert_eq!(names.title(), None);
    }

    #[test]
    fn what_a_new_chat_was_saved_as_is_not_its_title() {
        use crate::agent::Provider;
        for title in ["", " ", "New chat", "Claude chat", "Conversation"] {
            assert!(is_unnamed_chat(title, Provider::Claude), "{title:?}");
        }
        assert!(!is_unnamed_chat("Claude chat", Provider::Codex));
        assert!(!is_unnamed_chat("Fix history paging", Provider::Claude));
    }

    #[test]
    fn what_cagents_heads_a_message_with_names_no_chat() {
        use crate::agent::Provider;
        for heading in [
            "[cagents permission request from session c50f9174]",
            "[cagents permission request from Fix login bug (c50f9174); sent from laptop]",
            "[cagents message from Builder (1a2b3c4d)]",
            // As a title too long to show whole was cut.
            "[cagents task from A chat whose title goes on",
        ] {
            assert!(is_unnamed_chat(heading, Provider::Claude), "{heading:?}");
        }
        let own = "[cagents UI] Fix the tabs of a narrow window";
        assert!(!is_unnamed_chat(own, Provider::Claude));
        assert_eq!(request_title(own).as_deref(), Some(own));

        // The sender's words name it, and a permission request nothing.
        assert_eq!(
            request_title(
                "[cagents task from Builder (1a2b3c4d)]\nPort the config parser\n[Your final answer goes to them]"
            )
            .as_deref(),
            Some("Port the config parser")
        );
        assert_eq!(
            request_title("[cagents message from Builder (1a2b3c4d)] Port the config parser")
                .as_deref(),
            Some("Port the config parser")
        );
        let asks = "[cagents permission request from session c50f9174]\nAsks permission for: cargo test\n\nFix the login bug\n[When you have decided, answer]";
        assert_eq!(request_title(asks), None);
        assert_eq!(channel_title_from_prompt(asks), None);
    }

    #[test]
    fn a_request_too_short_to_name_a_task_still_names_its_chat() {
        for (prompt, title) in [
            ("Refactor", Some("Refactor")),
            ("Hello!", Some("Hello")),
            ("please continue", Some("Continue")),
            ("# Notes", Some("Notes")),
            ("**Notes:**", Some("Notes")),
            // A file's name keeps its spelling.
            ("please main.rs", Some("main.rs")),
            // A request that names a task is called by it, wherever it is.
            ("Hello!\nFix history paging", Some("Fix history paging")),
            ("[Image 236]", None),
            ("...", None),
        ] {
            assert_eq!(request_title(prompt).as_deref(), title, "{prompt:?}");
        }
    }

    /// A title draws no Markdown, so what a request set in bold reads plain.
    /// Other stars are its own words.
    #[test]
    fn a_title_drops_the_marks_of_bold_text_and_keeps_other_stars() {
        for (prompt, title) in [
            (
                "To optimize **all future rollouts**, you write the same equation",
                "To optimize all future rollouts, you write the same equation",
            ),
            (
                "Compare **mean** (**median**) and **mode**",
                "Compare mean (median) and mode",
            ),
            ("**Fix** the history paging", "Fix the history paging"),
            ("Fix the history **paging**", "Fix the history paging"),
            (
                "Check src/**/*.rs and docs/**/*.md",
                "Check src/**/*.rs and docs/**/*.md",
            ),
            (
                "Check **/*.rs and **/*.md files",
                "Check **/*.rs and **/*.md files",
            ),
            (
                "Pass **args and **kwargs through",
                "Pass **args and **kwargs through",
            ),
            (
                "Pass **kwargs to **every** call",
                "Pass **kwargs to every call",
            ),
            ("Explain why 2 ** 8 is 256", "Explain why 2 ** 8 is 256"),
        ] {
            assert_eq!(request_title(prompt).as_deref(), Some(title), "{prompt:?}");
        }
        assert_eq!(request_title("Hello **you**").as_deref(), Some("Hello you"));
    }

    /// Agents are often told who they are and what to read before what to do,
    /// in the same words as every other agent of their kind.
    #[test]
    fn a_title_skips_what_an_agent_is_told_before_its_task() {
        for (prompt, title) in [
            (
                "Read first: /srv/briefs/gate.md\n\nCheck the landing of pull request 12",
                "Check the landing of pull request 12",
            ),
            (
                "First read /srv/brief.md and follow it. It is your complete set of rules.\n\nYour stream: terminal panes",
                "Your stream: terminal panes",
            ),
            (
                "Read CLAUDE.md and docs/development.md in full first, then follow them. Fix the saved rows",
                "Fix the saved rows",
            ),
            (
                "You review pull requests for the editor. Review the paging change",
                "Review the paging change",
            ),
            (
                "You are the release reviewer. Read docs/release.md first. Please check the notes",
                "Check the notes",
            ),
            // What else the line says of its place is not its task.
            (
                "You are taking over the list work. The last agent ran out of usage.\n- Fix the saved rows",
                "Fix the saved rows",
            ),
            (
                "Lean check: timeout 115 bash /srv/check.sh --quick",
                "Lean check",
            ),
            (
                "You review pull requests for the editor. Land the paging change",
                "Land the paging change",
            ),
            (
                "You review pull requests for the editor. Land PR 12",
                "Land PR 12",
            ),
            (
                "Read first: /srv/briefs/gate.md\n\nLand PR 12",
                "Land PR 12",
            ),
            (
                "You are the gate. Your task is to migrate the saved rows",
                "Migrate the saved rows",
            ),
            (
                "Read /srv/brief.md first. This time skip the tag",
                "This time skip the tag",
            ),
            (
                "You work too slowly on large files\nUse the index instead",
                "You work too slowly on large files",
            ),
            (
                "Follow docs/release.md\nSounds good, go ahead",
                "Follow docs/release.md",
            ),
            (
                "You are the reviewer. 1. Please read docs/release.md first. Fix the notes",
                "Fix the notes",
            ),
            (
                "/review Read docs/a.md first. Fix the saved rows",
                "Fix the saved rows",
            ),
            (
                "timeout 115 bash /srv/check.sh\nReport the slowest tests",
                "Report the slowest tests",
            ),
            (
                "# Brief: rank the candidates again",
                "Rank the candidates again",
            ),
            ("Your task is to fix the saved rows", "Fix the saved rows"),
            // A task of its own, if one that begins with a file.
            (
                "Read docs/design.md and fix the picker",
                "Read docs/design.md and fix the picker",
            ),
            (
                "Read docs/design.md first: the picker wraps",
                "Read docs/design.md first: the picker wraps",
            ),
            (
                "Read the release notes and the open issues",
                "Read the release notes and the open issues",
            ),
            (
                "You are still showing the old name",
                "You are still showing the old name",
            ),
            (
                "Explain this: cargo test fails",
                "Explain this: cargo test fails",
            ),
            (
                "timeout is too low for uploads",
                "timeout is too low for uploads",
            ),
            (
                "Follow docs/release.md to cut the release\nTell me when it is out",
                "Follow docs/release.md to cut the release",
            ),
            (
                "Reading src/app.rs crashes the editor\nIt began with the update",
                "Reading src/app.rs crashes the editor",
            ),
            (
                "Read notes.md - fix what it lists\nThen run the tests",
                "Read notes.md - fix what it lists",
            ),
            (
                "Read docs/design.md\nTell me what you think of it",
                "Read docs/design.md",
            ),
            (
                "bash ./run.sh fails on macOS\nHere is the output:",
                "bash ./run.sh fails on macOS",
            ),
            (
                "timeout 30 is too short for uploads\nMake it longer",
                "timeout 30 is too short for uploads",
            ),
            (
                "Uploads fail: timeout 30s exceeded",
                "Uploads fail: timeout 30s exceeded",
            ),
            (
                "You're on the wrong branch, switch to main\nThen push it",
                "You're on the wrong branch, switch to main",
            ),
            (
                "You are an agent, e.g. a reviewer. Check the rows",
                "Check the rows",
            ),
        ] {
            let short = request_title(prompt);
            assert_eq!(short.as_deref(), Some(title), "{prompt:?}");
            assert_eq!(request_title(title).as_deref(), Some(title), "{title:?}");
            assert!(!names_nothing(title), "{title:?}");
        }
        // With nothing else to go by, a chat is still called by its words,
        // until a message names a task.
        let mut title = request_title("Read first: /srv/briefs/gate.md");
        assert_eq!(title.as_deref(), Some("Read first: /srv/briefs/gate.md"));
        assert!(title.as_deref().is_some_and(names_nothing));
        title_from_next_request(&mut title, "Fix the saved rows", false);
        assert_eq!(title.as_deref(), Some("Fix the saved rows"));
        // What was asked may be to read.
        assert!(!names_nothing("Read docs/design.md"));
        assert!(!names_nothing("Follow docs/release.md"));
        // A short form that ends on the way to the task.
        assert!(!names_nothing(
            "Read /srv/project/docs/development.md in full and"
        ));
        for nothing in [
            "You are the release reviewer",
            "You are the release reviewer. The last one left",
            "Read CLAUDE.md first",
            "timeout 115 bash /srv/check.sh",
        ] {
            assert!(names_nothing(nothing), "{nothing:?}");
        }
        for words in ["Continue", "correctness", "Browser", "Hello"] {
            assert!(!names_nothing(words), "{words:?}");
        }
    }

    #[test]
    fn a_short_form_an_earlier_version_saved_reads_as_one_made_now() {
        use crate::model::ChannelTitleSource;
        let saved =
            "To optimize **all future rollouts**, you write the exact same Bellman equation…";
        let read = |source| {
            let mut title = saved.to_owned();
            tidy_channel_title(&mut title, source);
            title
        };
        assert_eq!(
            read(ChannelTitleSource::Prompt),
            "To optimize all future rollouts, you write the exact same Bellman equation"
        );
        // A name someone gave stays as they wrote it.
        assert_eq!(read(ChannelTitleSource::Manual), saved);
    }

    #[test]
    fn a_long_request_is_cut_at_a_word_with_nothing_to_say_so() {
        let title = request_title(
            "Work out why the first paint of a long conversation takes so long and then make it quicker",
        )
        .unwrap();
        // Where it shows, what has no room fades: no ellipsis says it was cut.
        assert_eq!(
            title,
            "Work out why the first paint of a long conversation takes so long and then make"
        );
    }

    #[test]
    fn a_requests_short_form_keeps_its_first_words() {
        for (prompt, title) in [
            // What a row holds stays whole.
            (
                "Fix the token refresh race in the client",
                "Fix the token refresh race in the client",
            ),
            (
                "We need to fix the token refresh race, which signs people out twice a day",
                "Fix the token refresh race, which signs people out twice a day",
            ),
            // A request whose reasons follow it is whole without them.
            (
                "Fix the token refresh race because it signs people out",
                "Fix the token refresh race",
            ),
            (
                "Fix the token refresh race. It signs people out twice a day",
                "Fix the token refresh race",
            ),
            (
                "Compare https://example.org/a/very/long/link/to/a/build with the last release",
                "Compare with the last release",
            ),
            // An opening too short to say anything is not the request.
            (
                "In the list, but only there, the titles of long chats are cut off",
                "In the list, but only there, the titles of long chats are cut off",
            ),
            (
                "Review abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyz",
                "Review abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyz",
            ),
            // Whole, a request keeps its last word whatever it is.
            (
                "Find out what the default number of retries for uploads is",
                "Find out what the default number of retries for uploads is",
            ),
        ] {
            let short = request_title(prompt).unwrap();
            assert_eq!(short, title, "{prompt:?}");
            assert_eq!(request_title(&short).as_deref(), Some(title), "{prompt:?}");
        }
        let unspaced = request_title(&"修复登录刷新竞态问题".repeat(10)).unwrap();
        assert_eq!(unspaced.chars().count(), SHORT);
        assert!(!unspaced.ends_with('…'));
        // A name someone or a provider gave is not a request.
        let given = "Work out why the first paint of a long conversation takes so long";
        assert_eq!(channel_title(given).as_deref(), Some(given));
    }

    /// Only a chat that opened with something that names no task is renamed
    /// by a later message, and once.
    #[test]
    fn the_first_message_that_names_a_task_settles_the_title() {
        let mut title = None;
        for (prompt, expected) in [
            ("[Image 1]", None),
            ("Hello", Some("Hello")),
            ("Thanks", Some("Hello")),
            ("Fix history paging", Some("Fix history paging")),
            ("Review the release notes", Some("Fix history paging")),
        ] {
            title_from_next_request(&mut title, prompt, false);
            assert_eq!(title.as_deref(), expected, "{prompt:?}");
        }
    }

    #[test]
    fn task_beats_quotation_scaffolding_commands_and_links() {
        let prompt = "\"\n> You are an expert reviewer of this repository\n> Lots of supplied background about unrelated implementation details\n\"\nhttps://example.com/bundle\ncargo bench --release\n```sh\nopenssl enc -aes-256-cbc\n```\nPlease review bundle encryption and performance";
        assert_eq!(
            channel_title_from_prompt(prompt).as_deref(),
            Some("Review bundle encryption and performance")
        );
    }

    #[test]
    fn empty_attachments_punctuation_and_bare_invocations_are_not_titles() {
        for prompt in [
            "\"",
            "---",
            "<image source='attachment' />",
            "/review",
            "https://example.com/a",
            "/home/user/work",
            "cargo test --locked",
            "cargo build --release",
            "git diff --check",
            "npm test",
        ] {
            assert_eq!(channel_title_from_prompt(prompt), None, "{prompt}");
        }
    }

    #[test]
    fn skill_arguments_and_quoted_task_have_meaningful_fallbacks() {
        assert_eq!(
            channel_title_from_prompt("/review Fix bundle encryption regression").as_deref(),
            Some("Fix bundle encryption regression")
        );
        assert_eq!(
            channel_title_from_prompt("> Review bundle encryption performance").as_deref(),
            Some("Review bundle encryption performance")
        );
        assert_eq!(
            channel_title_from_prompt("```rust\nlet ignored = 1;\n```\n- Fix history paging")
                .as_deref(),
            Some("Fix history paging")
        );
    }

    #[test]
    fn markdown_link_labels_cannot_supply_the_only_task_words() {
        for prompt in [
            "https://github.com/o/r/pull/42 [build log](https://example.org/log)",
            "[build log](https://example.org/log) and [latest run](https://example.org/run)",
            "Please [the [build log](https://example.org/log) here](https://example.org/)",
            "![pipeline screenshot](https://example.org/pipeline.png)",
        ] {
            assert_eq!(channel_title_from_prompt(prompt), None, "{prompt}");
        }
        assert_eq!(
            channel_title_from_prompt(
                "https://github.com/o/r/pull/42 compare it with the [build log](https://example.org/log)"
            )
            .as_deref(),
            Some("#42 compare it with the build log"),
        );
    }

    #[test]
    fn markdown_reference_links_and_their_definitions_are_not_task_words() {
        let definitions = "\n\n[logs]: https://example.org/build \"Historical run\"\n[logs]: https://example.org/other \"Ignore this repeated definition\"\n[report]: https://example.org/report";
        for references in [
            "https://github.com/o/r/pull/42 and [build log][LOGS]",
            "[nightly\nbuild][logs] and [report][]",
            "![Build summary][logs] and [report]",
            "[build log][logs] and [latest run](https://example.org/run)",
            "[build log][logs] [Image 1]",
        ] {
            let prompt = format!("{references}{definitions}");
            assert_eq!(channel_title_from_prompt(&prompt), None, "{prompt}");
        }

        let prompt = format!("Compare [the **build log**][logs] with the [report].{definitions}");
        assert_eq!(
            channel_title_from_prompt(&prompt).as_deref(),
            Some("Compare the build log with the report"),
        );
        let prompt = format!("Audit [the release queue] before deployment.{definitions}");
        assert_eq!(
            channel_title_from_prompt(&prompt).as_deref(),
            Some("Audit [the release queue] before deployment"),
        );
    }

    #[test]
    fn title_links_ignore_definitions_inside_transcript_metadata() {
        for boundary in ["---", "+++"] {
            let prompt = format!(
                "{boundary}\n[logs]: https://example.org/ignored\n```\n{boundary}\n\nCompare [logs] with the report."
            );
            assert_eq!(
                channel_title_from_prompt(&prompt).as_deref(),
                Some("Compare [logs] with the report"),
                "{boundary} metadata"
            );
        }
    }

    #[test]
    fn title_links_keep_adjacent_skill_mentions_beside_references() {
        let prompt =
            "Use [$solve-task](/a/SKILL.md) and [$review-diff](/b/SKILL.md) on the [doc] issue.

[doc]: https://example.org/d";
        assert_eq!(
            channel_title_from_prompt(prompt).as_deref(),
            Some("Use $solve-task and $review-diff on the doc issue")
        );
    }

    #[test]
    fn title_links_preserve_rendered_labels_alongside_inline_links() {
        let prompt = r"Compare [a \[beta\]\(preview\)][doc] with [the report](report.md).

[doc]: https://example.org/doc";
        assert_eq!(
            channel_title_from_prompt(prompt).as_deref(),
            Some("Compare a [beta](preview) with the report")
        );

        let prompt = r"Explain [what \[Image 1\] means][doc] here.

[doc]: https://example.org/doc";
        assert_eq!(
            channel_title_from_prompt(prompt).as_deref(),
            Some("Explain what [Image 1] means here")
        );
    }

    #[test]
    fn a_leading_pull_request_names_a_skill_or_prose_request() {
        let pull = "https://github.com/owner/repo/pull/15504";
        assert_eq!(
            channel_title_from_prompt(&format!("/steward-pr {pull}")).as_deref(),
            Some("steward-pr #15504")
        );
        assert_eq!(
            channel_title_from_prompt(&format!("{pull}#discussion_r82 review the findings"))
                .as_deref(),
            Some("#15504 review the findings")
        );
        assert_eq!(channel_title_from_prompt(pull), None);
        assert_eq!(
            channel_title_from_prompt("/steward-pr https://github.com/owner/repo/pull/invalid"),
            None
        );
    }

    #[test]
    fn additional_references_do_not_title_a_pull_request_prompt() {
        let pull = "https://github.com/owner/repo/pull/15504";
        for references in [
            "https://example.org/build/log",
            "`./reports/build.txt` and tests/output.log",
            "../../logs/build.log https://example.org/build/details",
        ] {
            assert_eq!(
                channel_title_from_prompt(&format!("{pull} {references}")),
                None
            );
            assert_eq!(
                channel_title_from_prompt(&format!("/steward-pr {pull} {references}")).as_deref(),
                Some("steward-pr #15504")
            );
        }
        assert_eq!(
            channel_title_from_prompt(&format!(
                "{pull} https://example.org/build/log review the logs"
            ))
            .as_deref(),
            Some("#15504 https://example.org/build/log review the logs")
        );
    }

    #[test]
    fn a_claude_command_titles_its_request_instead_of_its_expanded_skill() {
        let command = "<command-message>steward-pr</command-message>
<command-name>/steward-pr</command-name>
<command-args>https://github.com/owner/repo/pull/15504</command-args>
Review every requirement in this unrelated skill body";
        assert_eq!(
            channel_title_from_prompt(command).as_deref(),
            Some("steward-pr #15504")
        );
        let older_command = command.replace(
            "<command-message>steward-pr",
            "<command-message>/steward-pr",
        );
        assert_eq!(
            channel_title_from_prompt(&older_command).as_deref(),
            Some("steward-pr #15504")
        );
        let bare = "<command-name>/clear</command-name>
<command-message>clear</command-message>
<command-args></command-args>
Review irrelevant expanded context";
        assert_eq!(channel_title_from_prompt(bare), None);
    }

    #[test]
    fn the_one_word_question_with_an_image_keeps_its_question_mark() {
        assert_eq!(
            channel_title_from_prompt("[Image 86] status?").as_deref(),
            Some("status?")
        );
        assert_eq!(channel_title_from_prompt("status?"), None);
        assert_eq!(channel_title_from_prompt("[Image 86] ?"), None);
        assert_eq!(
            channel_title_from_prompt("[Image 86]\nstatus?").as_deref(),
            Some("status?")
        );
        assert_eq!(
            channel_title_from_prompt("~~~\n[Image 86]\n~~~\nstatus?"),
            None
        );
        assert_eq!(
            channel_title_from_prompt_with_images("status?", true).as_deref(),
            Some("status?")
        );
    }

    #[test]
    fn attachment_captions_leave_only_the_prompt_text() {
        for text in [
            "[Image 236]",
            "[Image 3] [Image 27]",
            "[Image shown in the conversation]",
            "[image]",
        ] {
            assert_eq!(channel_title_from_prompt(text), None);
        }
        assert_eq!(
            channel_title_from_prompt("[Image 206] Please fix the spacing [Image 207]").as_deref(),
            Some("Fix the spacing")
        );
        // As the new-chat box names its pictures.
        assert_eq!(
            channel_title_from_prompt("[Image 1] [Image 2]\nPlease fix the spacing").as_deref(),
            Some("Fix the spacing")
        );
        assert_eq!(
            channel_title_from_prompt("Compare [Image 206] with the reference").as_deref(),
            Some("Compare with the reference")
        );
        let bookkeeping = "Image inputs (in order):\nUnlabeled image: /work/screenshot.png\nAttached file: /work/error log.txt";
        let path_caption = "Attached file (read this exact path): \"/work/q3 budget.xlsx\"";
        assert_eq!(channel_title_from_prompt(path_caption), None);
        assert_eq!(
            channel_title_from_prompt(&format!("Total the budget\n{path_caption}")).as_deref(),
            Some("Total the budget")
        );
        assert_eq!(channel_title_from_prompt(bookkeeping), None);
        assert_eq!(
            channel_title_from_prompt(&format!("Compare the screenshots\n{bookkeeping}"))
                .as_deref(),
            Some("Compare the screenshots")
        );
    }

    #[test]
    fn only_a_slash_command_from_the_request_can_title_a_pull_request() {
        let pull = "https://github.com/o/r/pull/42";
        for prompt in [
            format!("[/review](https://example.org/guide) {pull}"),
            format!("[/review {pull}](https://example.org/guide)"),
        ] {
            assert_eq!(channel_title_from_prompt(&prompt), None, "{prompt}");
        }
        assert_eq!(
            channel_title_from_prompt(&format!("/review {pull}")).as_deref(),
            Some("review #42")
        );
        assert_eq!(
            channel_title_from_prompt(&format!("/review {pull} [logs](https://example.org/logs)"))
                .as_deref(),
            Some("review #42 logs")
        );
    }

    #[test]
    fn markdown_links_read_as_their_text() {
        assert_eq!(
            channel_title_from_prompt(
                "investiate [$solve-task](/home/user/.codex/skills/solve-task/SKILL.md)"
            )
            .as_deref(),
            Some("investiate $solve-task")
        );
        assert_eq!(
            channel_title_from_prompt(
                "Fix the [sidebar rows](https://example.com/issues/(5563)) and ![the shot](a.png)"
            )
            .as_deref(),
            Some("Fix the sidebar rows and the shot")
        );
        // Brackets that are not links stay as written.
        assert_eq!(
            channel_title_from_prompt("Fix the [draft] label (again)").as_deref(),
            Some("Fix the [draft] label (again)")
        );
        assert_eq!(
            without_markdown_links("Compare [a](b) with [c]()").display,
            "Compare a with [c]()"
        );
        // A link in another's text reads as text too.
        assert_eq!(
            without_markdown_links("See [the [notes](n.md) here](i.md)").display,
            "See the notes here"
        );
        // Escaped brackets and quoted links stay as written.
        assert_eq!(
            without_markdown_links(r"Keep \[a](b), `[c](d)` and ``e`[f](g)``").display,
            r"Keep \[a](b), `[c](d)` and ``e`[f](g)``"
        );
        assert_eq!(without_markdown_links("`x [a](b)").display, "`x a");
        // A code span is paired as the text is read, past link targets and
        // escapes.
        assert_eq!(
            without_markdown_links("[a](b`c) `d` [e](f)").display,
            "a `d` e"
        );
        assert_eq!(
            without_markdown_links(r"\`a` [b](c)`").display,
            r"\`a` [b](c)`"
        );
        assert_eq!(without_markdown_links(r"\``[a](b)`").display, r"\``[a](b)`");
        assert_eq!(without_markdown_links(r"[a](b\)c)").display, "a");
    }

    /// Text full of what never closes into a link stays as written.
    #[test]
    fn unclosed_links_stay_as_written() {
        for unit in ["[", "[a](", "](", "(", "`", "![x]"] {
            let text = format!("{}](", unit.repeat(64));
            assert_eq!(without_markdown_links(&text).display, text);
        }
    }

    #[test]
    fn a_short_live_task_outranks_a_long_quoted_task() {
        assert_eq!(
            channel_title_from_prompt(
                "> Review the old implementation across all of the existing packages\nFix UI"
            )
            .as_deref(),
            Some("Fix UI")
        );
    }

    #[test]
    fn authoritative_names_preserve_numeric_and_emoji_labels() {
        for name in ["1341", "🔐", "🧑‍💻", "\"\""] {
            assert_eq!(channel_title(name).as_deref(), Some(name));
            assert!(channel_title_from_prompt(name).is_none());
        }
        assert_eq!(channel_title(" \u{202e}1341\n ").as_deref(), Some("1341"));
        assert!(channel_title(" \u{202e}\n ").is_none());
    }

    #[test]
    fn unicode_titles_are_bounded_and_complete() {
        let title = channel_title(&"修复会话标题与恢复列表 ".repeat(30)).unwrap();
        assert!(title.chars().count() <= 80);
        assert!(title.ends_with("列表"));
        assert!(channel_title_from_prompt("\"\"").is_none());
    }
}
