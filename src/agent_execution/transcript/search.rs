//! The part of a conversation a caller asks for: a stretch of time, what one
//! party said, how it began, or where something was said.
//!
//! Items are offered newest first, as [`Builder`](super::Builder) takes them,
//! so what is near the end is found without reading the rest.

use std::{
    collections::VecDeque,
    ops::Range,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

use super::{
    Condenser, Content, Entry, MAX_LIMIT, MAX_PAGE_BYTES, MESSAGE_BYTES, Page, TOOL_OUTPUT_BYTES,
    TOOL_SUMMARY_BYTES, Text, clip_to, matches_cursor, merge, one_line, tool,
};
use crate::{
    agent_execution::mailbox::markdown_literal,
    chat::{DeliveryKind, Item, ItemContent, Role},
};

/// Matches shown unless the caller asks for more or fewer.
pub const DEFAULT_MATCHES: u16 = 20;
/// Messages shown at most on each side of a match.
pub const MAX_CONTEXT: u16 = 20;
/// Text shown of a match that is shown alone.
pub const EXCERPT_BYTES: usize = 200;
/// What a stretch of time shows unless the caller says how many messages:
/// about 6,000 tokens.
pub const WINDOW_BYTES: usize = 24 * 1024;
/// How long one read looks before it says how far back it got. A pass over
/// all of a 590 MB conversation takes about two seconds.
pub const PATIENCE: Duration = Duration::from_secs(15);
/// Refusal returned when `--first` runs out of time or pages before reaching
/// the start of the conversation.
pub const FIRST_TOO_LONG: &str = "This chat is too long to reach its start in one read. \
    Read back from its end instead, without --first";

/// JSON on the wire, so what can be asked for can grow.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Wanted {
    /// As [`Query::session`](super::Query::session).
    pub session: String,
    /// As [`Query::before`](super::Query::before).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<String>,
    /// The oldest entry wanted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<Bound>,
    /// The newest entry wanted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<Bound>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<Sender>,
    /// Shows only what matches, and `context` messages on each side.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub find: Option<Pattern>,
    #[serde(default)]
    pub context: u16,
    /// The oldest `limit` messages instead of the newest.
    #[serde(default)]
    pub first: bool,
    /// Messages to show, or matches.
    pub limit: u16,
    /// What the entries hold at most.
    pub bytes: usize,
    /// As [`Query::tools`](super::Query::tools). Calls are then searched too.
    #[serde(default)]
    pub tools: bool,
    /// As [`Query::full`](super::Query::full).
    #[serde(default)]
    pub full: bool,
}

/// An end of a stretch of the conversation, which it includes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Bound {
    /// Unix milliseconds.
    At(u64),
    /// An entry ID or its [`cursor`](super::cursor).
    Entry(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Sender {
    /// The person, in the conversation or by a message from their own shell.
    Person,
    /// The conversation's own agent.
    Agent,
    /// Another session, by its name or at least four characters of its ID.
    Session(String),
}

/// What to look for, whatever its case.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pattern {
    pub text: String,
    /// `text` is a regular expression, which can turn case back on.
    #[serde(default)]
    pub regex: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Found {
    /// `earlier` is where to look on for older entries of what was asked for.
    pub page: Page,
    /// What each entry of the page is, in the same order.
    pub marks: Vec<Mark>,
    /// The newest entry shown of the oldest ones, where newer ones were left
    /// out.
    pub later: Option<String>,
    /// The read stopped for the time it took, at `page.earlier`.
    pub out_of_time: bool,
    /// When the oldest entry it looked at is from, in Unix milliseconds.
    pub reached: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mark {
    /// Matches what was looked for, rather than being near a match.
    pub matched: bool,
    /// Messages between this entry and the one shown before it are left out.
    pub apart: bool,
}

/// Where a text has what is looked for.
pub type Find<'a> = &'a dyn Fn(&str) -> Option<Range<usize>>;

/// Picks what is wanted from items offered newest first.
pub struct Finder<'a> {
    wanted: &'a Wanted,
    find: Option<Find<'a>>,
    condenser: Condenser,
    limit: usize,
    budget: usize,
    /// Until it is reached.
    before: Option<&'a str>,
    /// The newest entry wanted was reached.
    entered: bool,
    /// The last item with a time is new enough.
    recent: bool,
    /// This page of history has an item with a time.
    page_timed: bool,
    /// This page of history has an item that is new enough.
    page_recent: bool,
    /// Whether any item was looked at, and any with a time.
    looked: bool,
    timed: bool,
    /// Newest first.
    entries: VecDeque<Kept>,
    counted: usize,
    bytes: usize,
    /// Messages newer than the next match, newest first, to show around it.
    newer: VecDeque<Entry>,
    /// Messages still to show before the last match.
    owed: usize,
    /// Messages were passed over since the last entry.
    gap: bool,
    /// The oldest item covered.
    oldest: Option<String>,
    reached: Option<u64>,
    started: Option<Instant>,
    deadline: Option<Instant>,
    patience: Duration,
    end: Option<End>,
    /// The oldest newer entry dropped to make room for older ones under `--first`.
    later: Option<String>,
}

struct Kept {
    entry: Entry,
    mark: Mark,
    /// Counts against the limit.
    counted: bool,
}

/// Why a read stopped before the start of the conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    /// Everything older is out of the stretch wanted.
    Since,
    Full,
    Time,
}

/// What a finished read shows; see [`Found`].
#[derive(Debug)]
pub struct Outcome {
    pub entries: Vec<Entry>,
    pub marks: Vec<Mark>,
    pub earlier: Option<String>,
    pub later: Option<String>,
    pub out_of_time: bool,
    pub reached: Option<u64>,
}

impl<'a> Finder<'a> {
    /// `find` looks for `wanted.find`, and is given when that is.
    pub fn new(wanted: &'a Wanted, find: Option<Find<'a>>, patience: Duration) -> Self {
        Self {
            wanted,
            find,
            condenser: Condenser {
                tools: wanted.tools,
                full: wanted.full,
            },
            limit: usize::from(wanted.limit.clamp(1, MAX_LIMIT)),
            budget: wanted.bytes.clamp(EXCERPT_BYTES, MAX_PAGE_BYTES),
            before: wanted.before.as_deref(),
            entered: false,
            recent: true,
            page_timed: false,
            page_recent: false,
            looked: false,
            timed: false,
            entries: VecDeque::new(),
            counted: 0,
            bytes: 0,
            newer: VecDeque::new(),
            owed: 0,
            gap: false,
            oldest: None,
            reached: None,
            started: None,
            deadline: None,
            patience,
            end: None,
            later: None,
        }
    }

    /// Share one wall-clock deadline across retries of a single read.
    pub fn with_deadline(mut self, deadline: Instant) -> Self {
        self.deadline = Some(deadline);
        self
    }

    /// The entry to skip to, until it is reached.
    pub fn seeks(&self) -> Option<&'a str> {
        match (self.before, &self.wanted.until) {
            (Some(before), _) => Some(before),
            (None, Some(Bound::Entry(until))) if !self.entered => Some(until),
            _ => None,
        }
    }

    /// Offer the next older item. Returns false once nothing older is wanted.
    pub fn push(&mut self, item: &Item) -> bool {
        if self.end.is_some() {
            return false;
        }
        if !self.within(item) {
            return true;
        }
        self.started.get_or_insert_with(Instant::now);
        if !self.take(item) {
            self.end = Some(End::Full);
            return false;
        }
        self.oldest = Some(item.id.clone());
        self.reached = at(item).or(self.reached);
        if let Some(Bound::Entry(since)) = &self.wanted.since
            && matches_cursor(since, &item.id)
        {
            self.end = Some(End::Since);
        } else if self.has_enough() {
            self.end = Some(End::Full);
        }
        self.end.is_none()
    }

    /// Says that a page of history has been offered. Returns false once
    /// nothing older is wanted.
    pub fn end_page(&mut self) -> bool {
        let timed = std::mem::take(&mut self.page_timed);
        let recent = std::mem::take(&mut self.page_recent);
        if self.end.is_some() {
            return false;
        }
        if timed && !recent {
            // An item can be saved some time after it was made, so one that
            // is too old says little of those before it. A page of them does.
            self.end = Some(End::Since);
        } else if self.looked
            && (self
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
                || self
                    .started
                    .is_some_and(|started| started.elapsed() >= self.patience))
        {
            self.end = Some(End::Time);
        }
        self.end.is_none()
    }

    /// Whether `item` is in the stretch wanted.
    fn within(&mut self, item: &Item) -> bool {
        if let Some(before) = self.before {
            if let Some(Bound::Entry(until)) = &self.wanted.until
                && matches_cursor(until, &item.id)
            {
                self.entered = true;
            }
            if matches_cursor(before, &item.id) {
                self.before = None;
                // Until an older item is covered, this one marks where to
                // look on.
                self.oldest = Some(item.id.clone());
            }
            return false;
        }
        let at = at(item);
        self.looked = true;
        self.started.get_or_insert_with(Instant::now);
        self.timed |= at.is_some();
        let newer = match &self.wanted.until {
            None => false,
            // An item without a time is from about when those around it are.
            Some(Bound::At(until)) => at.map_or(!self.entered, |at| at > *until),
            Some(Bound::Entry(until)) => !self.entered && !matches_cursor(until, &item.id),
        };
        if newer {
            if matches!(self.wanted.until, Some(Bound::At(_))) {
                self.oldest = Some(item.id.clone());
                self.reached = at.or(self.reached);
            }
            return false;
        }
        self.entered = true;
        if let (Some(Bound::At(since)), Some(at)) = (&self.wanted.since, at) {
            self.recent = at >= *since;
            self.page_timed = true;
            self.page_recent |= self.recent;
        }
        self.recent
    }

    /// Shows `item` if it is wanted. Returns false if there is no room for it.
    fn take(&mut self, item: &Item) -> bool {
        let sent = self
            .wanted
            .from
            .as_ref()
            .is_none_or(|from| is_from(item, from, self.wanted.tools));
        let Some(find) = self.find else {
            if !sent {
                return true;
            }
            let Some(content) = self.condenser.condense(item) else {
                return true;
            };
            let counted = content.is_message();
            if counted && self.counted == self.limit && !self.wanted.first {
                return false;
            }
            return self.keep(entry(item, content), false, counted);
        };
        if sent && let Some(content) = self.matching(item, find) {
            let matched_entry = entry(item, content);
            if !self.wanted.first {
                let match_bytes = matched_entry.content.bytes();
                let mut newer_bytes: usize =
                    self.newer.iter().map(|near| near.content.bytes()).sum();
                if !self.entries.is_empty() && self.bytes + newer_bytes + match_bytes > self.budget
                {
                    return false;
                }
                while self.entries.is_empty()
                    && !self.newer.is_empty()
                    && newer_bytes + match_bytes > self.budget
                {
                    if let Some(dropped) = self.newer.pop_front() {
                        newer_bytes -= dropped.content.bytes();
                    }
                }
            }
            for near in std::mem::take(&mut self.newer) {
                if !self.keep(near, false, false) {
                    return false;
                }
            }
            self.owed = usize::from(self.wanted.context);
            return self.keep(matched_entry, true, true);
        }
        let context = usize::from(self.wanted.context);
        if context == 0 || !is_message(item) {
            return true;
        }
        let Some(content) = self.condenser.condense(item) else {
            return true;
        };
        let near = entry(item, content);
        if self.owed > 0 {
            self.owed -= 1;
            return self.keep(near, false, false);
        }
        self.newer.push_back(near);
        if self.newer.len() > context {
            self.newer.pop_front();
            self.gap = true;
        }
        true
    }

    /// Whether what was asked for is all shown. The oldest message of a
    /// stretch brings the calls before it along, so there the next one ends
    /// the page instead.
    fn has_enough(&self) -> bool {
        !self.wanted.first
            && self.counted == self.limit
            && self.owed == 0
            && (self.find.is_some() || self.wanted.from.is_some())
    }

    /// Adds an entry. Returns false if there is no room for it.
    fn keep(&mut self, mut entry: Entry, matched: bool, counted: bool) -> bool {
        let first = self.wanted.first;
        let bytes = entry.content.bytes();
        if self.bytes + bytes > self.budget && !self.entries.is_empty() && !first {
            return false;
        }
        if bytes > self.budget {
            entry.content = clip_to(entry.content, self.budget);
        }
        // A run of tool calls folds into the newer run it continues.
        if let Content::Tools(run) = &entry.content
            && let Some(Kept { entry: last, .. }) = self.entries.back_mut()
            && let Content::Tools(newer) = &mut last.content
        {
            let before = newer.bytes();
            merge(newer, run);
            self.bytes = self.bytes - before + newer.bytes();
            last.at = entry.at.or(last.at);
            last.id = entry.id;
        } else {
            if std::mem::take(&mut self.gap)
                && let Some(newer) = self.entries.back_mut()
            {
                newer.mark.apart = true;
            }
            self.bytes += entry.content.bytes();
            self.counted += usize::from(counted);
            self.entries.push_back(Kept {
                entry,
                mark: Mark {
                    matched,
                    apart: false,
                },
                counted,
            });
        }
        if first {
            self.give_way();
        }
        true
    }

    /// Drops the newest entries that older ones leave no room for. One over
    /// the limit can still be near an older match, and shows until it isn't.
    fn give_way(&mut self) {
        let mut over = false;
        while self.counted > self.limit
            && let Some(newest) = self.entries.iter_mut().find(|kept| kept.counted)
        {
            newest.counted = false;
            self.counted -= 1;
            over = true;
        }
        if over || self.later.is_some() {
            let context = usize::from(self.wanted.context);
            while let Some(first_counted) = self.entries.iter().position(|kept| kept.counted) {
                let gap_before = self
                    .entries
                    .iter()
                    .take(first_counted)
                    .any(|kept| kept.mark.apart);
                if first_counted > context || gap_before {
                    self.drop_newest();
                } else {
                    break;
                }
            }
        }
        while self.bytes > self.budget && self.entries.len() > 1 {
            self.drop_newest();
        }
    }

    fn drop_newest(&mut self) {
        if let Some(kept) = self.entries.pop_front() {
            self.bytes -= kept.entry.content.bytes();
            self.counted -= usize::from(kept.counted);
            self.later = Some(kept.entry.id);
        }
    }

    /// `item` as a match shows it, if `find` is in it.
    fn matching(&self, item: &Item, find: Find<'_>) -> Option<Content> {
        let shown = |text: &str, found: Range<usize>, near: usize| {
            if self.wanted.full {
                Text::clipped(text, None)
            } else if self.wanted.context == 0 {
                excerpt(text, found, EXCERPT_BYTES)
            } else {
                excerpt(text, found, near)
            }
        };
        match &item.content {
            ItemContent::Text { text, .. } if is_message(item) => {
                let found = find(text)?;
                let mut content = self.condenser.condense(item)?;
                if let Content::User(shows) | Content::Assistant { text: shows, .. } = &mut content
                {
                    *shows = shown(text, found, MESSAGE_BYTES);
                }
                Some(content)
            }
            ItemContent::Delivery { summary, body, .. } if is_message(item) => {
                let found = match find(body) {
                    Some(found) => found,
                    None => find(summary).map(|_| 0..0)?,
                };
                let mut content = self.condenser.condense(item)?;
                if let Content::Delivery { body: shows, .. } = &mut content {
                    *shows = shown(body, found, MESSAGE_BYTES);
                }
                Some(content)
            }
            ItemContent::Text { .. } | ItemContent::Delivery { .. } => None,
            content if self.wanted.tools => {
                let (mut tool, _) = tool(content)?;
                let asked = find(&tool.summary);
                let output = tool
                    .output
                    .take()
                    .and_then(|output| Some((find(&output.text)?, output.text)));
                if asked.is_none() && output.is_none() && find(&tool.name).is_none() {
                    return None;
                }
                if let Some(found) = asked {
                    tool.summary = excerpt(&tool.summary, found, TOOL_SUMMARY_BYTES).text;
                }
                // An excerpt has an ellipsis at each end beyond its size.
                tool.summary = one_line(&tool.summary, TOOL_SUMMARY_BYTES + 2 * '…'.len_utf8());
                tool.output = output.map(|(found, text)| shown(&text, found, TOOL_OUTPUT_BYTES));
                Some(Content::Tool(tool))
            }
            _ => None,
        }
    }

    /// What was found, oldest first. `exhausted` says the history held
    /// nothing older than the last item offered.
    pub fn finish(mut self, exhausted: bool) -> Result<Outcome, String> {
        let by_time = [&self.wanted.since, &self.wanted.until]
            .into_iter()
            .any(|bound| matches!(bound, Some(Bound::At(_))));
        if by_time && self.looked && !self.timed {
            return Err(
                "This chat's saved history doesn't say when its messages are from. \
                Give an entry ID instead of a time"
                    .into(),
            );
        }
        if let Some(entry) = self.seeks() {
            if self.end == Some(End::Time) {
                return Err("The cursor is too far back to reach in one read".into());
            }
            return Err(gone(entry));
        }
        if let Some(Bound::Entry(since)) = &self.wanted.since
            && exhausted
            && self.end.is_none()
        {
            return Err(gone(since));
        }
        if self.wanted.first && !exhausted && self.end != Some(End::Since) {
            return Err(FIRST_TOO_LONG.into());
        }
        for kept in &mut self.entries {
            if let Content::Tools(run) = &mut kept.entry.content {
                run.settle();
            }
        }
        let earlier = match self.end {
            Some(End::Since) => None,
            None if exhausted => None,
            _ => self.oldest,
        };
        let later = self.later;
        let (entries, marks) = self
            .entries
            .into_iter()
            .rev()
            .map(|kept| (kept.entry, kept.mark))
            .unzip();
        Ok(Outcome {
            entries,
            marks,
            earlier,
            later,
            out_of_time: self.end == Some(End::Time),
            reached: self.reached,
        })
    }
}

fn gone(entry: &str) -> String {
    format!("Entry {entry} is not in this conversation's history")
}

/// When `item` is from, as its entry says.
fn at(item: &Item) -> Option<u64> {
    item.started_at.or(item.at)
}

fn entry(item: &Item, content: Content) -> Entry {
    Entry {
        id: item.id.clone(),
        at: at(item),
        content,
    }
}

/// As [`Content::is_message`], before anything is made of the item.
fn is_message(item: &Item) -> bool {
    match &item.content {
        ItemContent::Text { thinking, .. } => !thinking && item.role != Role::System,
        ItemContent::Delivery { kind, .. } => *kind != DeliveryKind::Notice,
        _ => false,
    }
}

fn is_from(item: &Item, from: &Sender, tools: bool) -> bool {
    match &item.content {
        ItemContent::Text { .. } => match from {
            Sender::Person => item.role == Role::User,
            Sender::Agent => item.role == Role::Assistant,
            Sender::Session(_) => false,
        },
        ItemContent::Delivery {
            kind,
            from: name,
            sender,
            body,
            ..
        } => match from {
            Sender::Person => *kind == DeliveryKind::Message && sender.is_empty() && name == "you",
            Sender::Agent => false,
            Sender::Session(_) if *kind == DeliveryKind::Notice => false,
            // Several messages delivered as one come from nobody by
            // themselves. A bold line of their own text names nobody: a
            // session's name has its ID beside it.
            Sender::Session(session) if name.is_empty() && sender.is_empty() => {
                let literal = markdown_literal(session);
                batch_senders(body).any(|(name, id, elsewhere)| {
                    (!id.is_empty() && name.eq_ignore_ascii_case(&literal))
                        || names(id, elsewhere, session)
                })
            }
            Sender::Session(session) => {
                let (id, elsewhere) = sender
                    .split_once(" on ")
                    .map_or((sender.as_str(), false), |(id, _)| (id, true));
                name.eq_ignore_ascii_case(session) || names(id, elsewhere, session)
            }
        },
        _ => tools && *from == Sender::Agent,
    }
}

/// Whether the session of short ID `id` is the one that `handle` is the ID
/// of, or the start of it. One `elsewhere` runs on another computer, and is
/// also named as a listing names it, `DEVICE:ID`. Which computer isn't
/// compared: a message calls it by the link's label, which can differ.
fn names(id: &str, elsewhere: bool, handle: &str) -> bool {
    let handle = match handle.split_once(':') {
        Some((_, there)) if elsewhere => there,
        _ => handle,
    };
    let handle = handle.to_ascii_lowercase();
    id.len() >= crate::model::MIN_ID_PREFIX
        && handle.len() >= crate::model::MIN_ID_PREFIX
        && (id.starts_with(&handle) || handle.starts_with(id))
}

/// The senders of several messages delivered as one, whose body has each
/// under a line such as `**Title** (1a2b3c4d)` or `**agent 1a2b3c4d**`: the
/// title as [`markdown_literal`] writes it, the short ID, and whether it is on
/// another computer, which ` on ` and that computer's name say.
fn batch_senders(body: &str) -> impl Iterator<Item = (&str, &str, bool)> {
    body.lines()
        .filter_map(|line| line.strip_prefix("**")?.split_once("**"))
        .map(|(name, rest)| {
            let noted = rest
                .trim_start()
                .strip_prefix('(')
                .and_then(|noted| noted.split(')').next())
                .unwrap_or_default();
            if noted.is_empty() || noted.starts_with("on ") {
                // Without a title its ID is its name.
                let id = name.strip_prefix("agent ").unwrap_or_default();
                return (name, id, !noted.is_empty());
            }
            noted
                .split_once(" on ")
                .map_or((name, noted, false), |(id, _)| (name, id, true))
        })
}

/// About `size` bytes of `text` around `found`, with an ellipsis where it was
/// cut. Of a match longer than that, its start.
fn excerpt(text: &str, found: Range<usize>, size: usize) -> Text {
    let text = text.trim_end();
    if text.len() <= size {
        return Text {
            text: text.into(),
            omitted: 0,
        };
    }
    // Most of it is what follows the match.
    let start = found.start.saturating_sub(size / 3).min(text.len() - size);
    let mut start = text.floor_char_boundary(start);
    let mut end = text.floor_char_boundary(start + size);
    let shown = found.start.clamp(start, end)..found.end.clamp(start, end);
    // Cut between words where that leaves the match whole.
    if start > 0
        && !text[..start].ends_with(char::is_whitespace)
        && let Some(space) = text[start..shown.start].find(char::is_whitespace)
    {
        start += space;
    }
    if end < text.len()
        && !text[end..].starts_with(char::is_whitespace)
        && let Some(space) = text[shown.end..end].rfind(char::is_whitespace)
    {
        end = shown.end + space;
    }
    let kept = text[start..end].trim();
    Text {
        text: format!(
            "{}{kept}{}",
            if start > 0 { "…" } else { "" },
            if end < text.len() { "…" } else { "" }
        ),
        omitted: text.len() - kept.len(),
    }
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
mod tests {
    use super::*;
    use crate::chat::{CommandAction, Phase, ToolStatus};

    const MINUTE: u64 = 60_000;

    /// An item from `minute`, whose ID is `m` and that.
    fn item(minute: u64, role: Role, content: ItemContent) -> Item {
        Item {
            id: format!("m{minute}"),
            role,
            content,
            started_at: None,
            at: Some(minute * MINUTE),
        }
    }

    fn said(minute: u64, role: Role, text: &str) -> Item {
        let content = ItemContent::Text {
            text: text.into(),
            thinking: false,
            phase: Phase::Final,
        };
        item(minute, role, content)
    }

    fn message(minute: u64, from: &str, sender: &str, body: &str) -> Item {
        let content = ItemContent::Delivery {
            kind: DeliveryKind::Message,
            from: from.into(),
            sender: sender.into(),
            summary: String::new(),
            body: body.into(),
        };
        item(minute, Role::User, content)
    }

    fn ran(minute: u64, command: &str, output: &str) -> Item {
        let content = ItemContent::Command {
            label: String::new(),
            command: command.into(),
            working_directory: String::new(),
            action: CommandAction::Run,
            status: ToolStatus::Succeeded,
            exit_code: Some(0),
            duration_ms: None,
            output: output.into(),
        };
        item(minute, Role::Assistant, content)
    }

    /// A conversation of ten minutes, oldest first.
    fn conversation() -> Vec<Item> {
        vec![
            said(1, Role::User, "Make the listing faster"),
            ran(2, "rg listing", "src/list.rs: a Cache"),
            said(3, Role::Assistant, "It reads every file"),
            message(4, "reviewer", "1a2b3c4d", "Try a cache"),
            said(5, Role::Assistant, "Agreed: a Cache it is"),
            ran(6, "cargo test", "ok"),
            said(7, Role::User, "How long does it take now?"),
            said(8, Role::Assistant, "Four milliseconds"),
            message(9, "you", "", "Merge it"),
            said(10, Role::Assistant, "Merged"),
        ]
    }

    fn wanted() -> Wanted {
        Wanted {
            limit: MAX_LIMIT,
            bytes: MAX_PAGE_BYTES,
            ..Wanted::default()
        }
    }

    /// Reads `items` in pages of `page`.
    fn read_in(items: &[Item], wanted: &Wanted, page: usize) -> Result<Outcome, String> {
        let text = wanted.find.as_ref().map(|find| find.text.to_lowercase());
        let find = text.map(|sought| {
            move |text: &str| {
                let start = text.to_lowercase().find(&sought)?;
                Some(start..start + sought.len())
            }
        });
        let find = find.as_ref().map(|find| find as Find<'_>);
        let mut finder = Finder::new(wanted, find, PATIENCE);
        for page in items.rchunks(page) {
            for item in page.iter().rev() {
                if !finder.push(item) {
                    return finder.finish(false);
                }
            }
            if !finder.end_page() {
                return finder.finish(false);
            }
        }
        finder.finish(true)
    }

    fn read(wanted: &Wanted) -> Outcome {
        read_in(&conversation(), wanted, 3).unwrap()
    }

    fn ids(outcome: &Outcome) -> Vec<&str> {
        outcome.entries.iter().map(|entry| &*entry.id).collect()
    }

    fn sought(text: &str) -> Option<Pattern> {
        Some(Pattern {
            text: text.into(),
            regex: false,
        })
    }

    #[test]
    fn a_stretch_includes_both_its_ends() {
        for (since, until) in [
            (Bound::At(4 * MINUTE), Bound::At(7 * MINUTE)),
            (Bound::Entry("m4".into()), Bound::Entry("m7".into())),
            (
                Bound::Entry(super::super::cursor("m4")),
                Bound::At(7 * MINUTE + 5),
            ),
        ] {
            let found = read(&Wanted {
                since: Some(since),
                until: Some(until),
                ..wanted()
            });
            assert_eq!(ids(&found), ["m4", "m5", "m6", "m7"]);
            assert_eq!((found.earlier, found.later), (None, None));
        }
    }

    /// A message a person queued is saved after what the agent did meanwhile.
    #[test]
    fn an_older_item_among_newer_ones_does_not_end_the_stretch() {
        let mut items = conversation();
        items[7].at = Some(2 * MINUTE);
        let since = Wanted {
            since: Some(Bound::At(5 * MINUTE)),
            ..wanted()
        };
        let found = read_in(&items, &since, 3).unwrap();
        assert_eq!(ids(&found), ["m5", "m6", "m7", "m9", "m10"]);
    }

    #[test]
    fn a_stretch_too_large_shows_its_newest_and_where_to_go_on() {
        let mut since = Wanted {
            since: Some(Bound::At(3 * MINUTE)),
            limit: 2,
            ..wanted()
        };
        let found = read(&since);
        assert_eq!(ids(&found), ["m9", "m10"]);
        assert_eq!(found.earlier.as_deref(), Some("m9"));
        since.before = found.earlier;
        assert_eq!(ids(&read(&since)), ["m6", "m7", "m8"]);
        since.before = Some("m5".into());
        let found = read(&since);
        assert_eq!(ids(&found), ["m3", "m4"]);
        assert_eq!(found.earlier, None);
    }

    #[test]
    fn a_party_is_the_person_the_agent_or_a_session() {
        let from = |from| {
            let found = read(&Wanted {
                from: Some(from),
                ..wanted()
            });
            ids(&found).join(" ")
        };
        assert_eq!(from(Sender::Person), "m1 m7 m9");
        assert_eq!(from(Sender::Agent), "m3 m5 m8 m10");
        for session in ["Reviewer", "1a2b", "1a2b3c4d-0000-4000-8000-000000000001"] {
            assert_eq!(from(Sender::Session(session.into())), "m4", "{session}");
        }
        assert_eq!(from(Sender::Session("1a2".into())), "");

        let batch = message(
            1,
            "",
            "",
            "**agent 1a2b3c4d** (on desk)\n\nOne\n\n---\n\n\
             **Fix \\(ui\\)\\: tabs** (5e6f7a8b) · Asks\n\n**Two**\n\n---\n\n\
             **Reviewer** (9c0d1e2f on desk)\n\nThree",
        );
        for (session, sent) in [
            ("1a2b", true),
            ("5e6f", true),
            ("9c0d1e2f", true),
            // By its name, as of a message that came by itself.
            ("reviewer", true),
            ("fix (ui): tabs", true),
            ("Fix", false),
            ("two", false),
            ("9999", false),
            // As a listing names one on another computer, and only one there.
            ("desk:1a2b", true),
            ("desk:9c0d", true),
            ("desk:5e6f", false),
        ] {
            let from = Sender::Session(session.into());
            assert_eq!(is_from(&batch, &from, false), sent, "{session}");
        }

        let linked = message(1, "Reviewer", "9c0d1e2f on desk", "Done");
        for (session, sent) in [
            ("reviewer", true),
            ("9c0d", true),
            ("desk:9c0d1e2f-0000-4000-8000-000000000001", true),
            ("desk:1a2b", false),
        ] {
            let from = Sender::Session(session.into());
            assert_eq!(is_from(&linked, &from, false), sent, "{session}");
        }
        let here = message(1, "Reviewer", "9c0d1e2f", "Done");
        let from = Sender::Session("desk:9c0d".into());
        assert!(!is_from(&here, &from, false), "it runs on this computer");
    }

    /// The last thing the person asked is found without reading what is older.
    #[test]
    fn a_read_stops_once_it_has_what_was_asked_for() {
        let last = Wanted {
            from: Some(Sender::Person),
            limit: 1,
            ..wanted()
        };
        let mut finder = Finder::new(&last, None, PATIENCE);
        let items = conversation();
        assert!(finder.push(&items[9]));
        assert!(!finder.push(&items[8]));
        let found = finder.finish(false).unwrap();
        assert_eq!(ids(&found), ["m9"]);
        assert_eq!(found.earlier.as_deref(), Some("m9"));
    }

    #[test]
    fn matches_are_in_messages_and_with_tools_in_calls() {
        let mut find = Wanted {
            find: sought("cache"),
            ..wanted()
        };
        let found = read(&find);
        assert_eq!(ids(&found), ["m4", "m5"]);
        assert!(found.marks.iter().all(|mark| mark.matched));
        find.tools = true;
        let found = read(&find);
        assert_eq!(ids(&found), ["m2", "m4", "m5"]);
        let Content::Tool(tool) = &found.entries[0].content else {
            panic!("a call");
        };
        assert_eq!(tool.summary, "rg listing");
        assert_eq!(tool.output.as_ref().unwrap().text, "src/list.rs: a Cache");
        find.from = Some(Sender::Agent);
        assert_eq!(ids(&read(&find)), ["m2", "m5"]);
        find.find = sought("nowhere");
        let found = read(&find);
        assert!(found.entries.is_empty() && found.earlier.is_none());
    }

    #[test]
    fn a_match_has_messages_on_each_side() {
        let around = |text: &str, context| {
            let found = read(&Wanted {
                find: sought(text),
                context,
                ..wanted()
            });
            let shown = found.entries.iter().zip(&found.marks);
            shown
                .map(|(entry, mark)| {
                    let apart = if mark.apart { "| " } else { "" };
                    let matched = if mark.matched { "*" } else { "" };
                    format!("{apart}{}{matched}", entry.id)
                })
                .collect::<Vec<_>>()
                .join(" ")
        };
        assert_eq!(around("every file", 1), "m1 m3* m4");
        assert_eq!(around("cache", 1), "m3 m4* m5* m7");
        assert_eq!(around("faster", 1), "m1* m3");
        assert_eq!(around("me", 1), "m8 m9* m10*");
        assert_eq!(around("ma", 1), "m1* m3");
        assert_eq!(around("er", 1), "m1* m3* m4 | m8 m9* m10*");
    }

    #[test]
    fn the_first_messages_leave_the_newer_ones_out() {
        let mut first = Wanted {
            first: true,
            limit: 2,
            ..wanted()
        };
        let found = read(&first);
        assert_eq!(ids(&found), ["m1", "m2", "m3"]);
        assert_eq!(found.later.as_deref(), Some("m4"));
        assert_eq!(found.earlier, None);
        first.since = Some(Bound::Entry("m4".into()));
        let next = read(&first);
        assert_eq!(ids(&next), ["m4", "m5"]);
        assert_eq!(next.later.as_deref(), Some("m6"));

        // `--first 1` advances to the next entry rather than looping on itself.
        let mut one = Wanted {
            first: true,
            limit: 1,
            ..wanted()
        };
        let first_one = read(&one);
        assert_eq!(ids(&first_one), ["m1"]);
        let next_cursor = first_one.later.clone().expect("newer messages remain");
        assert_ne!(next_cursor, "m1");
        one.since = Some(Bound::Entry(next_cursor));
        let second_one = read(&one);
        assert!(!ids(&second_one).contains(&"m1"));

        first.find = sought("cache");
        first.since = None;
        first.limit = 1;
        first.context = 1;
        let match_page = read(&first);
        assert_eq!(ids(&match_page), ["m3", "m4", "m5"]);
        assert_eq!(match_page.later.as_deref(), Some("m7"));
        first.limit = 200;
        let found = read(&first);
        assert_eq!(found.later, None);

        // When a dropped newer match sits across a gap from the kept oldest match,
        // `--first 1 -C 1` drops the older match's context across `--` too.
        let gap_first = Wanted {
            first: true,
            limit: 1,
            context: 1,
            find: sought("er"),
            ..wanted()
        };
        let gap_found = read(&gap_first);
        assert_eq!(ids(&gap_found), ["m1", "m3"]);
        assert!(gap_found.marks.iter().all(|mark| !mark.apart));

        // When the second match is already the newest entry and stays as context,
        // nothing was dropped so `later` is None.
        let tail_first = Wanted {
            first: true,
            limit: 1,
            context: 1,
            find: sought("me"),
            ..wanted()
        };
        let tail_found = read(&tail_first);
        assert_eq!(ids(&tail_found), ["m8", "m9", "m10"]);
        assert_eq!(tail_found.later, None);
    }

    #[test]
    fn grep_context_does_not_leak_orphaned_entries_when_budget_is_full() {
        // Subtest 1: m4 (150 B) + older context m3 (20 B) = 170 B fits in 200 B.
        // m2 (25 B) goes into `self.newer` (170 + 25 = 195 <= 200), then match
        // m1 (25 B) overflows (170 + 25 + 25 = 220 > 200) and must reject before
        // pushing m2 as an orphaned context entry.
        let items = vec![
            said(1, Role::User, &format!("alpha {}", "a".repeat(19))),
            said(2, Role::Assistant, &"b".repeat(25)),
            said(3, Role::Assistant, &"c".repeat(20)),
            said(4, Role::User, &format!("alpha {}", "d".repeat(144))),
        ];
        let tight = Wanted {
            find: sought("alpha"),
            context: 1,
            bytes: EXCERPT_BYTES,
            ..wanted()
        };
        let found = read_in(&items, &tight, 10).unwrap();
        assert_eq!(ids(&found), ["m3", "m4"]);
        assert!(found.marks.iter().all(|mark| !mark.apart));

        // Subtest 2: when the very first match's newer context is oversized
        // (190 B + 17 B > 200 B), drop the context rather than crowding out the match.
        let first_items = vec![
            said(1, Role::User, "alpha first match"),
            said(2, Role::Assistant, &"x".repeat(190)),
        ];
        let first_tight = Wanted {
            find: sought("first match"),
            context: 1,
            full: true,
            bytes: EXCERPT_BYTES,
            ..wanted()
        };
        let found = read_in(&first_items, &first_tight, 10).unwrap();
        assert_eq!(ids(&found), ["m1"]);
        assert!(found.marks[0].matched);
    }

    #[test]
    fn manual_until_and_older_before_does_not_fail_with_gone() {
        let items = conversation();
        let combined = Wanted {
            until: Some(Bound::Entry("m8".into())),
            before: Some("m6".into()),
            limit: 2,
            ..wanted()
        };
        let found = read_in(&items, &combined, 3).unwrap();
        assert_eq!(ids(&found), ["m4", "m5"]);
    }

    #[test]
    fn a_read_that_takes_too_long_says_how_far_it_got() {
        let items = conversation();
        let mut find = Wanted {
            find: sought("faster"),
            ..wanted()
        };
        let slow = |wanted: &Wanted| {
            let nowhere = |_: &str| None;
            let mut finder = Finder::new(wanted, Some(&nowhere), Duration::ZERO);
            assert!(finder.end_page(), "nothing was looked at yet");
            assert!(finder.push(&items[9]) && finder.push(&items[8]));
            assert!(!finder.end_page());
            finder.finish(false)
        };
        let found = slow(&find).unwrap();
        assert!(found.out_of_time);
        assert_eq!(found.earlier.as_deref(), Some("m9"));
        assert_eq!(found.reached, Some(9 * MINUTE));
        // What it read so far isn't how the chat began.
        find.first = true;
        assert!(slow(&find).unwrap_err().contains("--first"));

        // Skipping past `--until <time>` is bounded by the same timer and keeps
        // its continuation cursor and timestamp.
        let until_slow = Wanted {
            until: Some(Bound::At(MINUTE)),
            ..wanted()
        };
        let mut finder = Finder::new(&until_slow, None, Duration::ZERO);
        assert!(finder.push(&items[9]));
        assert!(!finder.end_page());
        let timed_out = finder.finish(false).unwrap();
        assert!(timed_out.out_of_time);
        assert_eq!(timed_out.earlier.as_deref(), Some("m10"));
        assert_eq!(timed_out.reached, Some(10 * MINUTE));

        // Timing out while seeking `--until <entry>` says the cursor was too far
        // back instead of falsely claiming it is not in history.
        let until_entry_slow = Wanted {
            until: Some(Bound::Entry("m1".into())),
            ..wanted()
        };
        let mut finder = Finder::new(&until_entry_slow, None, Duration::ZERO);
        assert!(finder.push(&items[9]));
        assert!(!finder.end_page());
        assert!(
            finder
                .finish(false)
                .unwrap_err()
                .contains("too far back to reach")
        );

        // Hitting MAX_PAGES (`exhausted == false`, `end == None`) also refuses `--first`.
        let mut capped = Finder::new(&find, None, PATIENCE);
        assert!(capped.push(&items[9]));
        assert!(capped.finish(false).unwrap_err().contains("--first"));
    }

    #[test]
    fn what_a_conversation_cannot_answer_is_refused() {
        let lost = Wanted {
            since: Some(Bound::Entry("gone".into())),
            ..wanted()
        };
        let items = conversation();
        assert!(read_in(&items, &lost, 3).unwrap_err().contains("gone"));
        let untimed: Vec<_> = items
            .into_iter()
            .map(|item| Item { at: None, ..item })
            .collect();
        for wanted in [
            Wanted {
                since: Some(Bound::At(MINUTE)),
                ..wanted()
            },
            Wanted {
                until: Some(Bound::At(MINUTE)),
                ..wanted()
            },
        ] {
            let refused = read_in(&untimed, &wanted, 3).unwrap_err();
            assert!(refused.contains("entry ID"), "{refused}");
        }
    }

    #[test]
    fn an_excerpt_keeps_the_match_and_whole_words() {
        let text = format!(
            "{}the décision was made {}",
            "före ".repeat(80),
            "after ".repeat(80)
        );
        let start = text.find("décision").unwrap();
        let shown = excerpt(&text, start..start + "décision".len(), 60);
        assert!(shown.text.starts_with("…före "), "{}", shown.text);
        assert!(shown.text.contains("the décision was made after"));
        assert!(shown.text.ends_with("after…"), "{}", shown.text);
        assert!(shown.text.len() <= 60 + 2 * '…'.len_utf8());
        let kept = shown.text.trim_matches('…').len();
        assert_eq!(shown.omitted, text.trim_end().len() - kept);

        let whole = excerpt("short\n", 0..5, 60);
        assert_eq!((whole.text.as_str(), whole.omitted), ("short", 0));
        // Without a space to cut at, and with a match longer than the excerpt.
        let long = "é".repeat(200);
        for found in [0..2, 200..202, 398..400, 0..400] {
            let shown = excerpt(&long, found, 61);
            assert!(shown.text.trim_matches('…').len() >= 58, "{}", shown.text);
        }
    }
}
