//! The sessions of a linked device, listed on the computers it allows to use
//! it.
//!
//! The device writes the list for one linked computer, over the connection
//! that relays that computer's mail, and that computer's daemon keeps it in
//! memory for as long as the connection stands and a person allows agents to
//! use the device. The two may be of different releases and need not trust
//! each other's text: the device bounds what it sends, and [`received`]
//! bounds it again, whatever the device did.
//!
//! [`received`]: RelayDirectory::received

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

use super::{RelayState, RelayedMail};
use crate::{
    agent::{
        ActivityState,
        standing::{Failure, Standing},
    },
    agent_execution::{
        Authority, Lineage,
        directory::{ContextUsage, PromptCache, Shown, TtlBasis},
    },
    model::{AgentId, RunId, TerminalId},
};

/// The most sessions one device lists.
pub const MAX_ROWS: usize = 512;
/// The most text the rows of one device carry between them, in bytes.
pub const MAX_TEXT_BYTES: usize = 512 * 1024;
/// The most a row takes encoded beside its text: its IDs, tags, lengths
/// and [`RowRest`].
const ROW_BYTES: usize = 256;
/// The most one device's list takes encoded.
pub const MAX_DIRECTORY_BYTES: usize = MAX_TEXT_BYTES + (MAX_ROWS + 1) * ROW_BYTES;
/// The most of a name, title or project kept, in characters.
const TEXT_CHARS: usize = 256;
/// The most of a provider's name kept, in characters.
const PROVIDER_CHARS: usize = 32;
/// The most marks kept on one character: more pile up over the lines around.
const MARKS: usize = 3;

/// Lists sessions on linked devices, through the `device.sessions.v1`
/// capability: a device tells a linked computer's daemon of its own, and that
/// daemon tells its own computer of all it holds. A daemon that offers the
/// capability answers both. Who may ask differs, so a request is admitted by
/// its kind, never by the capability alone. A further kind needs a new
/// revision, since a daemon that offers this one could not read it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Sessions {
    /// The device's own sessions, only on a connection
    /// [`super::Relay::Authenticate`] proved, which may ask for no other kind.
    Watch(RelayWatch),
    /// The sessions on the devices agents here may use, from what the daemon
    /// holds, for a session or person of its own computer only.
    Elsewhere { authority: Authority },
}

/// Answers the [`Sessions`] request of the same kind.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionsReply {
    News(RelayNews),
    Elsewhere(Vec<DeviceSessions>),
}

/// [`Sessions`] through the `device.sessions.v2` capability, whose answer
/// tells what waking each session costs too. A daemon that offers it offers
/// `device.sessions.v1` as well.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionsV2(pub Sessions);

/// Answers a [`SessionsV2`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionsReplyV2 {
    reply: SessionsReply,
    /// The answering computer's clock, in Unix milliseconds, which the times
    /// in `rests` are by.
    now: u64,
    /// [`DirectoryRow::rest`] of each row in `reply`, in their order.
    rests: Vec<Option<RowRest>>,
}

impl SessionsReplyV2 {
    pub fn of(reply: SessionsReply, now: u64) -> Self {
        let rests = match &reply {
            SessionsReply::News(news) => news
                .directory
                .iter()
                .flat_map(|directory| &directory.rows)
                .map(|row| row.rest)
                .collect(),
            SessionsReply::Elsewhere(devices) => devices
                .iter()
                .flat_map(|device| &device.rows)
                .map(|row| row.row.rest)
                .collect(),
        };
        Self { reply, now, rests }
    }

    /// The reply with what it tells of each row in it. What a device tells is
    /// turned to this computer's clock, which reads `here`, since the two may
    /// differ; its own daemon already did so for the rest.
    pub fn into_reply(self, here: u64) -> SessionsReply {
        let Self {
            mut reply,
            now,
            rests,
        } = self;
        let mut rests = rests.into_iter();
        match &mut reply {
            SessionsReply::News(news) => {
                for row in news.directory.iter_mut().flat_map(|list| &mut list.rows) {
                    row.rest = rests.next().flatten().map(|rest| rest.by_clock(now, here));
                }
            }
            SessionsReply::Elsewhere(devices) => {
                for row in devices.iter_mut().flat_map(|device| &mut device.rows) {
                    row.row.rest = rests.next().flatten();
                }
            }
        }
        reply
    }
}

/// What tells how much waking a session that does nothing costs. Its layout
/// is the relay's own, as [`DirectoryRow`]'s is, and frozen for
/// `device.sessions.v2`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RowRest {
    /// Unix milliseconds of its last observed activity.
    pub active_at: Option<u64>,
    pub context: Option<RowContext>,
    pub cache: Option<RowCache>,
}

/// See [`ContextUsage`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RowContext {
    pub tokens: u64,
    pub budget: Option<u64>,
}

/// See [`PromptCache`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RowCache {
    pub requested_at: u64,
    pub ttl_ms: u64,
    pub basis: RowCacheBasis,
    pub context_tokens: u64,
}

/// See [`TtlBasis`]. A guess is the reader's to make, so none is sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RowCacheBasis {
    Assumed,
    Observed,
    Reported,
}

impl RowRest {
    /// None where nothing is known.
    pub fn of(
        active_at: Option<u64>,
        context: Option<ContextUsage>,
        cache: Option<PromptCache>,
    ) -> Option<Self> {
        let rest = Self {
            active_at,
            context: context.map(|ContextUsage { tokens, budget }| RowContext { tokens, budget }),
            cache: cache.and_then(|cache| {
                Some(RowCache {
                    requested_at: cache.requested_at,
                    ttl_ms: cache.ttl_ms,
                    basis: match cache.basis {
                        TtlBasis::Assumed => RowCacheBasis::Assumed,
                        TtlBasis::Observed => RowCacheBasis::Observed,
                        TtlBasis::Reported => RowCacheBasis::Reported,
                        TtlBasis::Guessed => return None,
                    },
                    context_tokens: cache.context_tokens,
                })
            }),
        };
        (rest.active_at.is_some() || rest.context.is_some() || rest.cache.is_some()).then_some(rest)
    }

    pub fn context(&self) -> Option<ContextUsage> {
        self.context
            .map(|RowContext { tokens, budget }| ContextUsage { tokens, budget })
    }

    pub fn cache(&self) -> Option<PromptCache> {
        self.cache.map(|cache| PromptCache {
            requested_at: cache.requested_at,
            ttl_ms: cache.ttl_ms,
            basis: match cache.basis {
                RowCacheBasis::Assumed => TtlBasis::Assumed,
                RowCacheBasis::Observed => TtlBasis::Observed,
                RowCacheBasis::Reported => TtlBasis::Reported,
            },
            context_tokens: cache.context_tokens,
        })
    }

    /// With its times by a clock that reads `here` when the one they are by
    /// reads `there`. None is later than `here`, whatever was sent.
    fn by_clock(mut self, there: u64, here: u64) -> Self {
        let turned = |at: u64| here.saturating_sub(there.saturating_sub(at));
        self.active_at = self.active_at.map(turned);
        if let Some(cache) = &mut self.cache {
            cache.requested_at = turned(cache.requested_at);
        }
        self
    }
}

/// Waits for mail as [`super::Relay::Watch`] does, and for the device's
/// sessions to change. One request does both because it holds its connection
/// until it is answered.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayWatch {
    /// See [`super::Relay::Watch`].
    pub refused: Vec<Lineage>,
    /// The digest of the list the computer holds, if it holds one.
    pub seen: Option<[u8; 32]>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayNews {
    pub mail: Vec<RelayedMail>,
    /// The device's sessions, where they differ from the list the computer
    /// holds.
    pub directory: Option<RelayDirectory>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayDirectory {
    /// Tells this list from any other the device gave. It means nothing to
    /// the computer that receives it.
    pub digest: [u8; 32],
    pub rows: Vec<DirectoryRow>,
    /// How many sessions there was no room for.
    pub left_out: u32,
}

/// One session on the device. Its layout is the relay's own, independent of
/// the directory's.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectoryRow {
    pub session: TerminalId,
    pub lineage: Lineage,
    /// The agent the session runs and its latest run, where the asking
    /// computer's session owns it: no other may use them.
    pub agent: Option<AgentId>,
    pub run: Option<RunId>,
    /// The agent's name, which `cagents send` takes.
    pub name: Option<String>,
    /// The provider's executable, such as `claude`. It is text so that one
    /// the computer's release does not know still lists.
    pub provider: Option<String>,
    pub title: Option<String>,
    /// The open project's name. Where it is on the device is not told.
    pub project: Option<String>,
    pub terminal: bool,
    pub state: RowState,
    pub owner: RowOwner,
    /// What waking it costs, where it does nothing. `device.sessions.v1` has
    /// no place for it, so [`SessionsReplyV2`] carries it beside the rows.
    #[serde(skip)]
    pub rest: Option<RowRest>,
}

/// What a listing says a session is doing. Frozen for
/// `device.sessions.v1`, as [`super::RelayReach`] is for the relay:
/// new [`Shown`] and [`ActivityState`] variants must map onto these, because
/// postcard encodes a variant by its position and an unknown one would cost
/// the computer the mail beside it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RowState {
    Unknown,
    Idle,
    Working,
    Waiting,
    Approval,
    Question,
    Plan,
    Background,
    LeftRunning,
    Scheduled,
    Starting,
    Stopping,
    Limited,
    Failed,
    Crashed,
    CutOff,
    Exited,
}

impl From<Shown> for RowState {
    fn from(shown: Shown) -> Self {
        match shown {
            Shown::Exited => Self::Exited,
            Shown::Limited => Self::Limited,
            Shown::Failed(Failure::Failed) => Self::Failed,
            Shown::Failed(Failure::Crashed) => Self::Crashed,
            Shown::Failed(Failure::CutOff) => Self::CutOff,
            Shown::Starting => Self::Starting,
            Shown::Stopping => Self::Stopping,
            Shown::Reported(activity) => match activity {
                ActivityState::Unknown => Self::Unknown,
                ActivityState::Idle => Self::Idle,
                ActivityState::Working => Self::Working,
                ActivityState::Waiting => Self::Waiting,
                ActivityState::Approval => Self::Approval,
                ActivityState::Question => Self::Question,
                ActivityState::Plan => Self::Plan,
                ActivityState::Background => Self::Background,
                ActivityState::LeftRunning => Self::LeftRunning,
                ActivityState::Scheduled => Self::Scheduled,
            },
        }
    }
}

impl From<RowState> for Shown {
    fn from(state: RowState) -> Self {
        match state {
            RowState::Unknown => Self::Reported(ActivityState::Unknown),
            RowState::Idle => Self::Reported(ActivityState::Idle),
            RowState::Working => Self::Reported(ActivityState::Working),
            RowState::Waiting => Self::Reported(ActivityState::Waiting),
            RowState::Approval => Self::Reported(ActivityState::Approval),
            RowState::Question => Self::Reported(ActivityState::Question),
            RowState::Plan => Self::Reported(ActivityState::Plan),
            RowState::Background => Self::Reported(ActivityState::Background),
            RowState::LeftRunning => Self::Reported(ActivityState::LeftRunning),
            RowState::Scheduled => Self::Reported(ActivityState::Scheduled),
            RowState::Starting => Self::Starting,
            RowState::Stopping => Self::Stopping,
            RowState::Limited => Self::Limited,
            RowState::Failed => Self::Failed(Failure::Failed),
            RowState::Crashed => Self::Failed(Failure::Crashed),
            RowState::CutOff => Self::Failed(Failure::CutOff),
            RowState::Exited => Self::Exited,
        }
    }
}

impl RowState {
    /// The activity and standing of a listed member that reads as this
    /// state. One that exited is marked so beside them.
    pub fn evidence(self) -> (ActivityState, Option<Standing>) {
        match Shown::from(self) {
            Shown::Exited => (ActivityState::Unknown, Some(Standing::NotRunning)),
            Shown::Limited => (ActivityState::Idle, Some(Standing::Limited)),
            Shown::Failed(failure) => (ActivityState::Idle, Some(Standing::Failed(failure))),
            Shown::Starting => (ActivityState::Idle, Some(Standing::Starting)),
            Shown::Stopping => (ActivityState::Working, Some(Standing::Stopping)),
            Shown::Reported(activity) => (activity, None),
        }
    }
}

/// Whose a listed session is, as the asking computer may know it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RowOwner {
    /// A person's: nobody else's agent runs it.
    Person,
    /// An agent of this session of the asking computer, by its lineage
    /// there.
    Yours(Lineage),
    /// Somebody else's agent. Whose is not told, so one linked computer
    /// learns nothing of another.
    Other,
}

impl DirectoryRow {
    fn text_bytes(&self) -> usize {
        [&self.name, &self.provider, &self.title, &self.project]
            .into_iter()
            .flatten()
            .map(String::len)
            .sum()
    }

    /// No less than the row takes encoded.
    pub fn encoded_bound(&self) -> usize {
        self.text_bytes() + ROW_BYTES
    }
}

impl RelayDirectory {
    /// The list a device sends of `rows`, as many as it has room for, the
    /// first first.
    pub fn of(rows: Vec<DirectoryRow>) -> Self {
        use sha2::Digest;
        let (rows, left_out) = bounded(rows);
        let rests: Vec<_> = rows.iter().map(|row| row.rest).collect();
        let encoded =
            postcard::to_stdvec(&(&rows, left_out, rests)).expect("rows encode into memory");
        Self {
            digest: sha2::Sha256::digest(&encoded).into(),
            rows,
            left_out,
        }
    }

    /// The list as the computer that received it keeps it: within the bounds
    /// a device keeps to, its text plain, and each session once, whatever
    /// the device sent.
    pub fn received(self) -> Self {
        let mut listed = BTreeSet::new();
        let rows = self
            .rows
            .into_iter()
            .filter(|row| listed.insert(row.session))
            .collect();
        let (rows, cut) = bounded(rows);
        Self {
            digest: self.digest,
            rows,
            left_out: self.left_out.saturating_add(cut),
        }
    }
}

/// `rows` with their text made plain, up to [`MAX_ROWS`] and
/// [`MAX_TEXT_BYTES`], and how many are over.
fn bounded(rows: Vec<DirectoryRow>) -> (Vec<DirectoryRow>, u32) {
    let all = rows.len();
    let mut text = 0;
    let kept: Vec<DirectoryRow> = rows
        .into_iter()
        .take(MAX_ROWS)
        .map(|row| {
            let line = |value: Option<String>, limit| {
                value
                    .map(|value| plain_line(&value, limit))
                    .filter(|value| !value.is_empty())
            };
            DirectoryRow {
                name: line(row.name, TEXT_CHARS),
                provider: line(row.provider, PROVIDER_CHARS),
                title: line(row.title, TEXT_CHARS),
                project: line(row.project, TEXT_CHARS),
                ..row
            }
        })
        .take_while(|row| {
            text += row.text_bytes();
            text <= MAX_TEXT_BYTES
        })
        .collect();
    let left_out = u32::try_from(all - kept.len()).unwrap_or(u32::MAX);
    (kept, left_out)
}

/// What is known of one device's sessions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceSessions {
    /// The device as this computer's link names it, never as it names
    /// itself.
    pub device: String,
    /// [`RelayState::Connected`] only where `rows` is the device's list;
    /// otherwise why there is none, which is [`RelayState::NeedsUpdate`] for
    /// a device that relays mail and predates listing its sessions.
    pub state: RelayState,
    pub rows: Vec<ElsewhereRow>,
    pub left_out: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ElsewhereRow {
    pub row: DirectoryRow,
    /// Whether the session asking owns it.
    pub yours: bool,
}

/// `raw` in one line of at most `limit` characters, ending in an ellipsis
/// where cut: without terminal escapes, control characters and characters
/// that show nothing, such as zero-width spaces and direction overrides,
/// which could make two names look alike or turn the text after them around.
/// What joins and styles emoji stays within them.
pub fn plain_line(raw: &str, limit: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(limit));
    let mut chars = raw.chars().peekable();
    let mut count = 0usize;
    let mut pending_space = false;
    let mut truncated = false;
    let mut marks = 0usize;

    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(next) = chars.next() {
                        if next == '\x07' {
                            break;
                        }
                        if next == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        let before = out.chars().next_back().filter(|_| !pending_space);
        if shows_nothing(ch) && !shapes_emoji(before, ch, chars.peek().copied()) {
            continue;
        }
        marks = if is_mark(ch) { marks + 1 } else { 0 };
        if marks > MARKS {
            continue;
        }
        if ch.is_control() || ch.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            if count + 1 >= limit {
                truncated = true;
                break;
            }
            out.push(' ');
            count += 1;
            pending_space = false;
        }
        if count >= limit {
            truncated = true;
            break;
        }
        out.push(ch);
        count += 1;
    }
    if truncated {
        while out.ends_with(' ') {
            out.pop();
        }
        out.push('…');
    }
    out
}

/// Whether `ch` formats the text around it and has no mark of its own:
/// Unicode's format characters, and the fillers that draw as nothing.
fn shows_nothing(ch: char) -> bool {
    matches!(
        ch,
        '\u{ad}'
            | '\u{34f}'
            | '\u{600}'..='\u{605}'
            | '\u{61c}'
            | '\u{6dd}'
            | '\u{70f}'
            | '\u{890}'..='\u{891}'
            | '\u{8e2}'
            | '\u{115f}'..='\u{1160}'
            | '\u{17b4}'..='\u{17b5}'
            | '\u{180b}'..='\u{180f}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{2800}'
            | '\u{3164}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{feff}'
            | '\u{ffa0}'
            | '\u{fff0}'..='\u{fffb}'
            | '\u{110bd}'
            | '\u{110cd}'
            | '\u{13430}'..='\u{1343f}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0000}'..='\u{e0fff}'
    )
}

/// Whether `ch`, which shows nothing itself, says how the emoji `before` it
/// is drawn or joins it to the one `after`.
fn shapes_emoji(before: Option<char>, ch: char, after: Option<char>) -> bool {
    match ch {
        '\u{fe0e}' | '\u{fe0f}' => before.is_some_and(|before| {
            is_emoji(before)
                || (matches!(before, '0'..='9' | '#' | '*') && after == Some('\u{20e3}'))
        }),
        '\u{200d}' => {
            before.is_some_and(|before| is_emoji(before) || before == '\u{fe0f}')
                && after.is_some_and(is_emoji)
        }
        _ => false,
    }
}

/// Whether `ch` is in the blocks emoji are from, beside symbols like them.
fn is_emoji(ch: char) -> bool {
    matches!(
        ch,
        '\u{a9}'
            | '\u{ae}'
            | '\u{203c}'
            | '\u{2049}'
            | '\u{2122}'
            | '\u{2139}'
            | '\u{2190}'..='\u{27bf}'
            | '\u{2900}'..='\u{2bff}'
            | '\u{3030}'
            | '\u{303d}'
            | '\u{3297}'
            | '\u{3299}'
            | '\u{1f000}'..='\u{1faff}'
    )
}

/// Whether `ch` is a mark set over or under any character. The marks a
/// script writes its own letters with are not.
fn is_mark(ch: char) -> bool {
    matches!(
        ch,
        '\u{300}'..='\u{36f}'
            | '\u{1ab0}'..='\u{1aff}'
            | '\u{1dc0}'..='\u{1dff}'
            | '\u{20d0}'..='\u{20ff}'
            | '\u{fe20}'..='\u{fe2f}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(number: u128, title: &str) -> DirectoryRow {
        let session = TerminalId::from_uuid(uuid::Uuid::from_u128(number));
        DirectoryRow {
            session,
            lineage: Lineage(session),
            agent: None,
            run: None,
            name: None,
            provider: Some("claude".into()),
            title: Some(title.into()),
            project: Some("cagents".into()),
            terminal: false,
            state: RowState::Idle,
            owner: RowOwner::Person,
            rest: None,
        }
    }

    /// The receiving computer bounds a list itself: one no honest device
    /// sends still keeps to the limits, in text and in count.
    #[test]
    fn a_received_list_is_bounded_and_plain_whatever_the_device_sent() {
        let mut rows: Vec<_> = (1..=MAX_ROWS as u128 + 40)
            .map(|number| row(number, "Fix login"))
            .collect();
        rows[0] = DirectoryRow {
            name: Some("\u{202e}\n\t".into()),
            provider: Some("p".repeat(4000)),
            title: Some("\x1b[2J\x1b]0;owned\x07Fix\u{200b}\r\nlogin\u{202e}\0".into()),
            project: Some("x".repeat(100_000)),
            ..row(1, "")
        };
        // The same session twice is listed once.
        rows[2].session = rows[1].session;
        let received = RelayDirectory {
            digest: [7; 32],
            rows,
            left_out: 3,
        }
        .received();
        assert_eq!(received.digest, [7; 32]);
        assert_eq!(received.rows.len(), MAX_ROWS);
        assert_eq!(received.left_out, 3 + 39);
        let first = &received.rows[0];
        assert_eq!(first.title.as_deref(), Some("Fix login"));
        assert_eq!(first.name, None);
        assert_eq!(
            first.project.as_ref().unwrap().chars().count(),
            TEXT_CHARS + 1
        );
        assert_eq!(
            first.provider.as_ref().unwrap().chars().count(),
            PROVIDER_CHARS + 1
        );
    }

    #[test]
    fn a_plain_line_keeps_emoji_whole_and_nothing_unseen() {
        let plain = |raw| plain_line(raw, TEXT_CHARS);
        for whole in [
            "\u{1f469}\u{200d}\u{1f4bb} build",
            "\u{2764}\u{fe0f}\u{200d}\u{1f525}",
            "1\u{fe0f}\u{20e3} first",
            "cafe\u{301}",
        ] {
            assert_eq!(plain(whole), whole);
        }
        assert_eq!(plain("lab\u{fe0f}\u{200d}\u{2800}"), "lab");
        assert_eq!(plain("\u{1f525}\u{200d}lab"), "\u{1f525}lab");
        assert_eq!(plain("\u{1f525}\u{fe0f}\u{fe0f}"), "\u{1f525}\u{fe0f}");
        let piled = format!("a{}b", "\u{301}".repeat(40));
        assert_eq!(plain(&piled), format!("a{}b", "\u{301}".repeat(MARKS)));
    }

    /// Many long titles are cut by their size before their number.
    #[test]
    fn a_list_keeps_to_its_bytes() {
        let wide = "界".repeat(TEXT_CHARS);
        let rows = (1..=MAX_ROWS as u128)
            .map(|number| DirectoryRow {
                name: Some(wide.clone()),
                project: Some(wide.clone()),
                rest: Some(largest_rest()),
                ..row(number, &wide)
            })
            .collect();
        let directory = RelayDirectory::of(rows);
        let kept = directory.rows.len();
        assert!(kept < MAX_ROWS, "{kept}");
        assert_eq!(directory.left_out as usize, MAX_ROWS - kept);
        let news = RelayNews {
            mail: Vec::new(),
            directory: Some(directory.clone()),
        };
        let reply = SessionsReplyV2::of(SessionsReply::News(news), u64::MAX);
        let encoded = postcard::to_stdvec(&reply).unwrap();
        assert!(encoded.len() <= MAX_DIRECTORY_BYTES);
        let bound: usize = directory.rows.iter().map(DirectoryRow::encoded_bound).sum();
        assert!(encoded.len() <= bound);

        // Every ID it can carry fits beside the text.
        let session = TerminalId::new();
        let full = DirectoryRow {
            agent: Some(AgentId::new()),
            run: Some(RunId::new()),
            name: Some("Reviewer".into()),
            owner: RowOwner::Yours(Lineage(session)),
            ..row(1, "Fix login")
        };
        let encoded = postcard::to_stdvec(&(&full, Some(largest_rest()))).unwrap();
        assert!(encoded.len() <= full.encoded_bound());
    }

    fn largest_rest() -> RowRest {
        RowRest {
            active_at: Some(u64::MAX),
            context: Some(RowContext {
                tokens: u64::MAX,
                budget: Some(u64::MAX),
            }),
            cache: Some(RowCache {
                requested_at: u64::MAX,
                ttl_ms: u64::MAX,
                basis: RowCacheBasis::Reported,
                context_tokens: u64::MAX,
            }),
        }
    }

    /// A device's clock may be hours off. How long ago something was is what
    /// it tells, so that is what this computer keeps, by its own clock.
    #[test]
    fn a_devices_times_are_read_by_the_clock_here() {
        const HOUR: u64 = 60 * 60 * 1000;
        let rest = |active_at| RowRest {
            active_at: Some(active_at),
            context: None,
            cache: Some(RowCache {
                requested_at: active_at - HOUR,
                ttl_ms: HOUR,
                basis: RowCacheBasis::Reported,
                context_tokens: 90_000,
            }),
        };
        let here = 100 * HOUR;
        let read = |there: u64, active_at| {
            let mut rows = vec![row(1, "Fix login"), row(2, "Fix logout")];
            rows[1].rest = Some(rest(active_at));
            let news = RelayNews {
                mail: Vec::new(),
                directory: Some(RelayDirectory::of(rows)),
            };
            let reply = SessionsReplyV2::of(SessionsReply::News(news), there);
            let sent = postcard::to_stdvec(&reply).unwrap();
            let reply: SessionsReplyV2 = postcard::from_bytes(&sent).unwrap();
            let SessionsReply::News(news) = reply.into_reply(here) else {
                panic!("news is answered with news");
            };
            let rows = news.directory.unwrap().received().rows;
            assert_eq!(rows[0].rest, None);
            rows[1].rest.unwrap()
        };
        for there in [50 * HOUR, 100 * HOUR, 200 * HOUR] {
            assert_eq!(read(there, there - 2 * HOUR), rest(here - 2 * HOUR));
        }
        // Nothing happened later than now.
        assert_eq!(read(50 * HOUR, 70 * HOUR).active_at, Some(here));

        // This computer's daemon already turned what it holds.
        let mut held = row(1, "Fix login");
        held.rest = Some(rest(2 * HOUR));
        let elsewhere = SessionsReply::Elsewhere(vec![DeviceSessions {
            device: "buildbox".into(),
            state: RelayState::Connected,
            rows: vec![ElsewhereRow {
                row: held,
                yours: false,
            }],
            left_out: 0,
        }]);
        let reply = SessionsReplyV2::of(elsewhere.clone(), 50 * HOUR);
        assert_eq!(reply.into_reply(here), elsewhere);
    }

    #[test]
    fn a_lists_digest_follows_what_it_says() {
        let digest = |title| RelayDirectory::of(vec![row(1, title)]).digest;
        assert_eq!(digest("Fix login"), digest("Fix login"));
        assert_ne!(digest("Fix login"), digest("Fix logout"));
        let rested = DirectoryRow {
            rest: Some(largest_rest()),
            ..row(1, "Fix login")
        };
        assert_ne!(digest("Fix login"), RelayDirectory::of(vec![rested]).digest);
    }

    /// Each state's position is on the wire, and each reads on the computer
    /// that receives it as it does on the device.
    #[test]
    fn row_states_keep_their_place_and_their_word() {
        use RowState as S;
        for (position, (state, word)) in [
            (S::Unknown, "unknown"),
            (S::Idle, "idle"),
            (S::Working, "working"),
            (S::Waiting, "waiting"),
            (S::Approval, "waiting"),
            (S::Question, "waiting"),
            (S::Plan, "waiting"),
            (S::Background, "background"),
            (S::LeftRunning, "left running"),
            (S::Scheduled, "scheduled"),
            (S::Starting, "starting"),
            (S::Stopping, "stopping"),
            (S::Limited, "limited"),
            (S::Failed, "failed"),
            (S::Crashed, "crashed"),
            (S::CutOff, "cut off"),
            (S::Exited, "exited"),
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(postcard::to_stdvec(&state).unwrap(), [position as u8]);
            let shown = Shown::from(state);
            assert_eq!(shown.word(), word);
            assert_eq!(S::from(shown), state);
            // What a member with this evidence is shown as.
            let (activity, standing) = state.evidence();
            if state != S::Exited {
                assert_eq!(
                    standing
                        .and_then(|standing| Shown::correcting(activity, standing))
                        .unwrap_or(Shown::Reported(activity)),
                    shown
                );
            }
        }
    }
}
