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
    agent_execution::{Authority, Lineage, directory::Shown},
    model::{AgentId, RunId, TerminalId},
};

/// The most sessions one device lists.
pub const MAX_ROWS: usize = 512;
/// The most text the rows of one device carry between them, in bytes.
pub const MAX_TEXT_BYTES: usize = 512 * 1024;
/// The most of a name, title or project kept, in characters.
const TEXT_CHARS: usize = 256;
/// The most of a provider's name kept, in characters.
const PROVIDER_CHARS: usize = 32;

/// Waits for mail as [`super::Relay::Watch`] does, and for the device's
/// sessions to change (`device.relay_directory.v1`), on a connection
/// [`super::Relay::Authenticate`] proved. One request does both because it
/// holds its connection until it is answered.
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
}

/// What a listing says a session is doing. Frozen for
/// `device.relay_directory.v1`, as [`super::RelayReach`] is for the relay:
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

impl RelayDirectory {
    /// The list a device sends of `rows`, as many as it has room for, the
    /// first first.
    pub fn of(rows: Vec<DirectoryRow>) -> Self {
        use sha2::Digest;
        let (rows, left_out) = bounded(rows);
        let encoded = postcard::to_stdvec(&(&rows, left_out)).expect("rows encode into memory");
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
            text += [&row.name, &row.provider, &row.title, &row.project]
                .into_iter()
                .flatten()
                .map(String::len)
                .sum::<usize>();
            text <= MAX_TEXT_BYTES
        })
        .collect();
    let left_out = u32::try_from(all - kept.len()).unwrap_or(u32::MAX);
    (kept, left_out)
}

/// The sessions on the devices agents here may use
/// (`device.elsewhere.v1`), which a computer's daemon answers from what it
/// holds, to a session or person of that computer only.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Elsewhere {
    pub authority: Authority,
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
pub fn plain_line(raw: &str, limit: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(limit));
    let mut chars = raw.chars().peekable();
    let mut count = 0usize;
    let mut pending_space = false;
    let mut truncated = false;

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
        if shows_nothing(ch) {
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
            | '\u{3164}'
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

    /// Many long titles are cut by their size before their number.
    #[test]
    fn a_list_keeps_to_its_bytes() {
        let wide = "界".repeat(TEXT_CHARS);
        let rows = (1..=MAX_ROWS as u128)
            .map(|number| DirectoryRow {
                name: Some(wide.clone()),
                project: Some(wide.clone()),
                ..row(number, &wide)
            })
            .collect();
        let directory = RelayDirectory::of(rows);
        let kept = directory.rows.len();
        assert!(kept < MAX_ROWS, "{kept}");
        assert_eq!(directory.left_out as usize, MAX_ROWS - kept);
        let encoded = postcard::to_stdvec(&directory).unwrap();
        assert!(encoded.len() < crate::terminal_ipc::MAX_FRAME_BYTES / 8);
    }

    #[test]
    fn a_lists_digest_follows_what_it_says() {
        let digest = |title| RelayDirectory::of(vec![row(1, title)]).digest;
        assert_eq!(digest("Fix login"), digest("Fix login"));
        assert_ne!(digest("Fix login"), digest("Fix logout"));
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
