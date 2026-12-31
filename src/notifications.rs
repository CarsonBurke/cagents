//! Agent attention is semantic lifecycle evidence, never a guess from output.
//!
//! The daemon owns delivery and the durable journal. Windows report focus and
//! acknowledge attention; they do not each send a desktop notification.

pub mod presentation;
pub mod review;
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsStr,
    path::{Component, Path, PathBuf},
};

use crate::{
    agent::{Provider, standing::Standing},
    chat::failure::{Failure, FailureKind},
    model::{RunId, TerminalId},
};

/// Ends the evidence key of a notice that a scheduled run failed before it had
/// an agent; one its schedule skipped has the same key without it.
pub const FAILED_RUN: &str = ":failed";

/// Ends the evidence key of a notice that a usage limit ended a conversation's
/// turn, so that it says so with message previews off, and to a client that
/// predates it reads as any failure.
const OUT_OF_USAGE: &str = ":out-of-usage";

/// Why a merged worktree alert was raised, without naming any user files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum MergedWorktreeReason {
    Uncommitted,
    Ignored,
    UncommittedAndIgnored,
    Unavailable,
}

impl MergedWorktreeReason {
    /// Privacy-safe summary for desktop notifications when message previews are off.
    pub const fn desktop_summary(self) -> &'static str {
        match self {
            Self::Uncommitted => "Merged worktree has uncommitted changes",
            Self::Ignored => "Merged worktree has ignored files deletion would discard",
            Self::UncommittedAndIgnored => {
                "Merged worktree has uncommitted changes and ignored files"
            }
            Self::Unavailable => "Merged worktree could not be checked before deletion",
        }
    }

    /// Privacy-safe in-app summary when message previews are off.
    pub const fn in_app_summary(self) -> &'static str {
        match self {
            Self::Uncommitted => {
                "Its worktree has uncommitted changes that deleting it would discard."
            }
            Self::Ignored => "Its worktree has ignored files that deleting it would discard.",
            Self::UncommittedAndIgnored => {
                "Its worktree has uncommitted changes and ignored files that deleting it would discard."
            }
            Self::Unavailable => {
                "Its worktree could not be checked for uncommitted changes or ignored files; review it before deleting it."
            }
        }
    }
}

/// A worktree whose pull request merged while local changes or ignored files
/// remain (or could not be checked).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct MergedWorktree {
    pub repository: PathBuf,
    pub worktree: PathBuf,
    pub pull_request_repository: String,
    pub number: u64,
    pub branch: String,
    pub reason: MergedWorktreeReason,
}

impl MergedWorktree {
    pub fn validate(&self) -> Result<(), String> {
        let valid_path = |path: &std::path::Path| {
            !path.as_os_str().is_empty()
                && path.as_os_str().len() <= 4096
                && path
                    .to_str()
                    .is_some_and(|text| !text.chars().any(char::is_control))
        };
        if !valid_path(&self.repository)
            || !valid_path(&self.worktree)
            || self.pull_request_repository.is_empty()
            || self.pull_request_repository.chars().count() > 256
            || self.pull_request_repository.chars().any(char::is_control)
            || self.number == 0
            || self.branch.is_empty()
            || self.branch.chars().count() > 256
            || self.branch.chars().any(char::is_control)
        {
            return Err("Merged worktree alert target is invalid".into());
        }
        Ok(())
    }
}

/// Durable activation and lifecycle identity. Optional source-process metadata
/// describes focus and window ownership, not the notice's retirement authority.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
pub enum Target {
    Session(TerminalId),
    PullRequest(review::ReviewRequest),
    AgentRun(RunId),
    /// Pending terminal mailbox attention survives recipient process replacement.
    SessionInbox(crate::agent_execution::Lineage),
    /// An exact recorded lifecycle edge; the storage group remains the automation.
    Automation {
        id: uuid::Uuid,
        sequence: u64,
    },
    /// A merged worktree that needs review before deletion; the storage group
    /// remains the worktree path.
    MergedWorktree(MergedWorktree),
}

/// Encoded as the derived implementation would, except to a client from
/// before `MergedWorktree` existed, which has no encoding for it: there it
/// refuses to encode, and the daemon refuses or withholds the message holding it.
impl Serialize for Target {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStructVariant;
        match self {
            Self::Session(id) => serializer.serialize_newtype_variant("Target", 0, "Session", id),
            Self::PullRequest(request) => {
                serializer.serialize_newtype_variant("Target", 1, "PullRequest", request)
            }
            Self::AgentRun(id) => serializer.serialize_newtype_variant("Target", 2, "AgentRun", id),
            Self::SessionInbox(lineage) => {
                serializer.serialize_newtype_variant("Target", 3, "SessionInbox", lineage)
            }
            Self::Automation { id, sequence } => {
                let mut variant =
                    serializer.serialize_struct_variant("Target", 4, "Automation", 2)?;
                variant.serialize_field("id", id)?;
                variant.serialize_field("sequence", sequence)?;
                variant.end()
            }
            Self::MergedWorktree(worktree) => {
                if crate::terminal_ipc::encoding_before(
                    crate::terminal_ipc::MERGED_WORKTREE_NOTICES,
                ) {
                    return Err(serde::ser::Error::custom(format!(
                        "a client before protocol {} cannot read this notice target",
                        crate::terminal_ipc::MERGED_WORKTREE_NOTICES
                    )));
                }
                serializer.serialize_newtype_variant("Target", 5, "MergedWorktree", worktree)
            }
        }
    }
}

impl Target {
    #[cfg(any(feature = "host", test))]
    pub fn storage_key(&self) -> String {
        match self {
            Self::Session(id) => id.to_string(),
            Self::PullRequest(request) => request.storage_key(),
            Self::AgentRun(id) => format!("run:{id}"),
            Self::SessionInbox(lineage) => format!("inbox:{lineage}"),
            Self::Automation { id, .. } => format!("automation:{id}"),
            Self::MergedWorktree(worktree) => {
                let digest =
                    crate::digest::sha256_hex(worktree.worktree.as_os_str().as_encoded_bytes());
                format!("merged-worktree:{digest}")
            }
        }
    }
}

#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub enum Application {
    #[default]
    Cagents,
    Ceditor,
}

/// A real shell window, distinct from the lifecycle identity being opened.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Destination {
    pub application: Application,
    pub window: String,
}

impl Destination {
    pub fn validate(&self) -> Result<(), String> {
        crate::instance::validate_window_slot(&self.window).map_err(|error| error.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum Kind {
    Succeeded,
    Failed,
    Cancelled,
    Waiting,
    ReviewRequested,
    Interrupted,
    MessageReceived,
    AutomationPaused,
    AutomationBlocked,
    /// A stopped session the daemon's own resume, when this computer
    /// started, could not reopen or did not try.
    NotResumed,
    /// A worktree whose pull request merged while local changes or ignored
    /// files remain, or whose contents could not be checked.
    MergedWorktree,
}

impl Kind {
    /// Whether an unread notice of this outcome stays when `later` arrives for
    /// the same conversation. A turn that starts settles what came before it,
    /// so two outcomes with no start between them are of work that overlapped,
    /// and one going well, or being stopped, doesn't undo the other's failure.
    pub fn outlasts(self, later: Self) -> bool {
        self == Self::Failed
            && matches!(later, Self::Succeeded | Self::Cancelled | Self::Interrupted)
    }
}

/// Encoded as the derived implementation would, except to a client from
/// before the kind existed, which has no encoding for it: there it refuses to
/// encode, and the daemon refuses or withholds the message holding it.
impl Serialize for Kind {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let name = match self {
            Self::Succeeded => "Succeeded",
            Self::Failed => "Failed",
            Self::Cancelled => "Cancelled",
            Self::Waiting => "Waiting",
            Self::ReviewRequested => "ReviewRequested",
            Self::Interrupted => "Interrupted",
            Self::MessageReceived => "MessageReceived",
            Self::AutomationPaused => "AutomationPaused",
            Self::AutomationBlocked => "AutomationBlocked",
            Self::NotResumed => {
                if crate::terminal_ipc::encoding_before(crate::terminal_ipc::NOT_RESUMED_NOTICES) {
                    return Err(serde::ser::Error::custom(format!(
                        "a client before protocol {} cannot read this notice",
                        crate::terminal_ipc::NOT_RESUMED_NOTICES
                    )));
                }
                "NotResumed"
            }
            Self::MergedWorktree => {
                if crate::terminal_ipc::encoding_before(
                    crate::terminal_ipc::MERGED_WORKTREE_NOTICES,
                ) {
                    return Err(serde::ser::Error::custom(format!(
                        "a client before protocol {} cannot read this notice",
                        crate::terminal_ipc::MERGED_WORKTREE_NOTICES
                    )));
                }
                "MergedWorktree"
            }
        };
        serializer.serialize_unit_variant("Kind", *self as u32, name)
    }
}

impl Kind {
    pub const fn asks(self) -> bool {
        match self {
            Self::Waiting
            | Self::ReviewRequested
            | Self::MessageReceived
            | Self::AutomationPaused
            | Self::AutomationBlocked => true,
            Self::Succeeded
            | Self::Failed
            | Self::Cancelled
            | Self::Interrupted
            | Self::NotResumed
            | Self::MergedWorktree => false,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Succeeded => "Agent finished",
            Self::Failed => "Agent failed",
            Self::Cancelled => "Agent stopped",
            Self::Waiting => "Agent needs your attention",
            Self::ReviewRequested => "Your review was requested",
            Self::Interrupted => "Agent outcome unknown",
            Self::MessageReceived => "Session messages waiting",
            Self::AutomationPaused | Self::AutomationBlocked => "Automation paused",
            Self::NotResumed => "Did not resume when this computer started",
            Self::MergedWorktree => "Merged worktree needs review",
        }
    }
}

/// A provider's stable turn/request boundary, not a transcript or task title.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Evidence {
    pub key: String,
    pub kind: Kind,
}

impl Evidence {
    /// Whether a usage limit ended the turn.
    pub fn out_of_usage(&self) -> bool {
        self.kind == Kind::Failed && self.key.ends_with(OUT_OF_USAGE)
    }

    /// Marks a failed turn as ended by a usage limit, keeping the key within
    /// the validation bound.
    pub fn mark_out_of_usage(&mut self) {
        if self.kind == Kind::Failed
            && !self.out_of_usage()
            && self.key.len() + OUT_OF_USAGE.len() <= 1024
        {
            self.key.push_str(OUT_OF_USAGE);
        }
    }

    /// The boundary itself, whatever was known of why the turn ended when it
    /// was told: one outcome told twice is one notice.
    pub fn boundary(&self) -> Self {
        let key = if self.out_of_usage() {
            self.key.trim_end_matches(OUT_OF_USAGE)
        } else {
            &self.key
        };
        Self {
            key: key.to_owned(),
            kind: self.kind,
        }
    }

    /// [`Kind::label`], or what every view calls an agent out of usage.
    pub fn label(&self) -> &'static str {
        if self.out_of_usage() {
            Standing::Limited.words()
        } else {
            self.kind.label()
        }
    }
}

const SAVED_REQUEST_PREFIX: &str = "saved-request:";

impl Evidence {
    /// That an agent asked to save or schedule something, as the request `id`,
    /// which waits for the person.
    pub fn saved_request(id: uuid::Uuid) -> Self {
        Self {
            key: format!("{SAVED_REQUEST_PREFIX}{id}"),
            kind: Kind::Waiting,
        }
    }

    /// Whether it is of a [saved request](Self::saved_request), which only the
    /// window decides.
    pub fn is_saved_request(&self) -> bool {
        self.key.starts_with(SAVED_REQUEST_PREFIX)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum RequestType {
    Approval,
    Question,
    Consent,
    /// A plan the agent made, to approve or keep planning.
    Plan,
}

/// As derived, except that a client from before plan waits is sent a plan as
/// the approval it was told of.
impl Serialize for RequestType {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let request = match self {
            Self::Plan if crate::terminal_ipc::encoding_before(crate::terminal_ipc::PLAN_WAITS) => {
                Self::Approval
            }
            request => *request,
        };
        let name = match request {
            Self::Approval => "Approval",
            Self::Question => "Question",
            Self::Consent => "Consent",
            Self::Plan => "Plan",
        };
        serializer.serialize_unit_variant("RequestType", request as u32, name)
    }
}

/// What a notice is about. While previews are off, the broker keeps only what
/// [`Content::unquoted`] does, on screen and in the notification journal.
/// Producers bound and sanitize it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Content {
    pub conversation: String,
    pub preview: String,
    pub request: Option<RequestType>,
}

impl Content {
    /// What a notice still says while previews are off: what kind of answer an
    /// agent waits for, and nothing from the conversation.
    pub fn unquoted(self) -> Option<Self> {
        let kept = Self {
            request: self.request,
            ..Self::default()
        };
        (kept != Self::default()).then_some(kept)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    pub target: Target,
    /// Focus and preferred-window metadata only, never lifecycle authority.
    pub source_session: Option<TerminalId>,
    #[serde(serialize_with = "crate::agent::absent_where_unknown")]
    pub provider: Option<Provider>,
    pub directory: Option<PathBuf>,
    #[serde(default)]
    pub destination: Option<Destination>,
    pub evidence: Evidence,
    #[serde(default)]
    pub content: Option<Content>,
}

impl Event {
    /// Whether it says more than it may while previews are off.
    pub fn quotes(&self) -> bool {
        self.content.clone().and_then(Content::unquoted) != self.content
    }

    /// Leaves out what it may not say while previews are off.
    pub fn stop_quoting(&mut self) {
        self.content = self.content.take().and_then(Content::unquoted);
    }

    pub fn review_requested(request: review::ReviewRequest, destination: Destination) -> Self {
        Self {
            content: None,
            evidence: Evidence {
                key: request.request.clone(),
                kind: Kind::ReviewRequested,
            },
            target: Target::PullRequest(request),
            source_session: None,
            provider: None,
            directory: None,
            destination: Some(destination),
        }
    }

    pub fn merged_worktree(
        worktree: MergedWorktree,
        evidence_key: String,
        content: Option<Content>,
    ) -> Self {
        Self {
            target: Target::MergedWorktree(worktree),
            source_session: None,
            provider: None,
            directory: None,
            destination: None,
            evidence: Evidence {
                key: evidence_key,
                kind: Kind::MergedWorktree,
            },
            content,
        }
    }

    pub fn session(
        session: TerminalId,
        provider: Provider,
        directory: PathBuf,
        evidence: Evidence,
    ) -> Self {
        Self {
            target: Target::Session(session),
            source_session: Some(session),
            provider: Some(provider),
            directory: Some(directory),
            destination: None,
            evidence,
            content: None,
        }
    }

    /// Adds what the conversation says of its outcome. A failed turn's preview
    /// is its provider's error, which tells whether a usage limit ended it.
    pub fn with_content(mut self, content: Option<Content>) -> Self {
        if self.evidence.kind == Kind::Failed
            && !self.evidence.out_of_usage()
            && let Some(provider) = self.provider
            && let Some(content) = &content
            && Failure::parse(provider, &content.preview)
                .is_some_and(|failure| failure.kind == FailureKind::AccountLimit)
        {
            self.evidence.mark_out_of_usage();
        }
        self.content = content;
        self
    }

    pub fn validate(&self) -> Result<(), String> {
        if let Some(content) = &self.content
            && (content.conversation.chars().count() > presentation::TITLE_LIMIT
                || content.preview.chars().count() > presentation::PREVIEW_LIMIT
                || content
                    .conversation
                    .chars()
                    .chain(content.preview.chars())
                    .any(char::is_control)
                || (content.request.is_some() && self.evidence.kind != Kind::Waiting))
        {
            return Err("Notification preview exceeds its text boundary".into());
        }
        if self.evidence.key.len() > 1024
            || self
                .directory
                .as_ref()
                .is_some_and(|directory| directory.as_os_str().len() > 4096)
        {
            return Err("Notification metadata exceeds its size limit".into());
        }
        if let Some(destination) = &self.destination {
            destination.validate()?;
        }
        if matches!(self.target, Target::SessionInbox(_)) {
            if self.content.is_some()
                || self.evidence.kind != Kind::MessageReceived
                || self.source_session.is_none()
                || self.provider.is_some()
                || self.directory.is_some()
                || self.destination.is_some()
                || self
                    .evidence
                    .key
                    .parse::<crate::model::MessageId>()
                    .is_err()
            {
                return Err("Inbox alerts require a live terminal and a durable arrival identity without content metadata".into());
            }
        } else if self.evidence.kind == Kind::MessageReceived {
            return Err("Message alerts require a session inbox target".into());
        }
        if let Target::PullRequest(request) = &self.target {
            request.validate()?;
            if self.content.is_some()
                || self.evidence.kind != Kind::ReviewRequested
                || self.evidence.key != request.request
                || self.source_session.is_some()
                || self.provider.is_some()
                || self.directory.is_some()
                || self.destination.is_none()
            {
                return Err("Review alerts require exact request and application authority, without provider metadata".into());
            }
        } else if self.evidence.kind == Kind::ReviewRequested {
            return Err("Review alerts require a pull-request target".into());
        }
        if let Target::Automation { id, sequence } = &self.target {
            if id.is_nil()
                || *sequence == 0
                || *sequence > i64::MAX as u64
                || !match self.evidence.kind {
                    Kind::AutomationPaused | Kind::AutomationBlocked => {
                        self.evidence.key == format!("automation:{id}:lifecycle:{sequence}")
                    }
                    // Its work waits for the reader to sign in to its account,
                    // or to see to what keeps it from starting.
                    Kind::Waiting => ["sign-in", "start"].into_iter().any(|what| {
                        self.evidence
                            .key
                            .starts_with(&format!("automation:{id}:{what}:"))
                    }),
                    // Its schedule skipped a run, or one failed before it had
                    // an agent.
                    Kind::Failed => self
                        .evidence
                        .key
                        .starts_with(&format!("automation:{id}:skipped:")),
                    _ => false,
                }
                || self.source_session.is_some()
                || self.provider.is_some()
                || self.directory.is_some()
                || self.destination.is_some()
            {
                return Err(
                    "Automation alerts require exact lifecycle identity without actor metadata"
                        .into(),
                );
            }
        } else if matches!(
            self.evidence.kind,
            Kind::AutomationPaused | Kind::AutomationBlocked
        ) {
            return Err("Automation attention requires an automation target".into());
        }
        if let Target::MergedWorktree(worktree) = &self.target {
            worktree.validate()?;
            if self.evidence.kind != Kind::MergedWorktree
                || self.evidence.key.is_empty()
                || self.source_session.is_some()
                || self.provider.is_some()
                || self.directory.is_some()
                || self.destination.is_some()
            {
                return Err(
                    "Merged worktree alerts require exact worktree identity without actor metadata"
                        .into(),
                );
            }
        } else if self.evidence.kind == Kind::MergedWorktree {
            return Err("Merged worktree alerts require a merged worktree target".into());
        }
        Ok(())
    }

    pub fn target(&self) -> Target {
        self.target.clone()
    }
    pub fn source_session(&self) -> Option<TerminalId> {
        self.source_session
    }

    /// Only the JSON journal accepts the old shape. Keeping wire decoding
    /// explicit avoids untagged/self-describing serde requirements in postcard.
    #[cfg(any(feature = "host", test))]
    pub fn from_journal(value: &str) -> Result<Self, serde_json::Error> {
        #[derive(Deserialize)]
        struct Legacy {
            session: TerminalId,
            provider: Provider,
            directory: PathBuf,
            evidence: Evidence,
        }
        let json: serde_json::Value = serde_json::from_str(value)?;
        if json.get("target").is_some() {
            serde_json::from_value(json)
        } else {
            let old: Legacy = serde_json::from_value(json)?;
            Ok(Self::session(
                old.session,
                old.provider,
                old.directory,
                old.evidence,
            ))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Preferences {
    pub enabled: bool,
    pub success: bool,
    pub failure: bool,
    pub waiting: bool,
    pub while_focused: bool,
    pub review_requests: bool,
    /// Explicit opt-in; existing configurations retain metadata-only alerts.
    pub message_previews: bool,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            enabled: true,
            success: true,
            failure: true,
            waiting: true,
            while_focused: false,
            review_requests: true,
            message_previews: false,
        }
    }
}

/// How long the daemon waits for a test notification's outcome. It covers
/// a portal connection and the notification itself, each bounded by the
/// daemon's own portal timeout, behind at most one bounded delivery batch.
pub const TEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// What became of one requested test notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TestOutcome {
    /// The desktop accepted it; how it is presented, and whether it makes a
    /// sound, is the desktop's own choice.
    Sent,
    /// The desktop notification service could not be reached or refused it.
    Unavailable(String),
    /// The desktop notification service did not answer in time.
    TimedOut,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notice {
    pub id: uuid::Uuid,
    pub event: Event,
    pub delivered: bool,
    pub acknowledged: bool,
    pub window: Option<String>,
}

impl Notice {
    /// Whether this notice asks something of the person reading it.
    pub const fn asks(&self) -> bool {
        self.event.evidence.kind.asks()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub notices: Vec<Notice>,
    pub diagnostic: Option<String>,
}

/// Which windows on a computer's work are meant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    /// The computer's own.
    Here,
    /// Those that work with it from another computer.
    Away,
}

impl Side {
    /// The side the window in `slot` is on.
    pub fn of_window(slot: &str) -> Self {
        if slot.starts_with("device-") {
            Self::Away
        } else {
            Self::Here
        }
    }
}

/// Reading a target clears its existing alert on a focus edge. An opted-in
/// fresh alert for the target already being watched remains visible.
pub fn focused_notice_ids(
    snapshot: &Snapshot,
    target: Option<&Target>,
    source_session: Option<TerminalId>,
    focus_changed: bool,
    while_focused: bool,
) -> Vec<uuid::Uuid> {
    if !focus_changed && while_focused {
        return Vec::new();
    }
    snapshot
        .notices
        .iter()
        .filter(|notice| {
            !notice.acknowledged
                && (target.is_some_and(|target| &notice.event.target == target)
                    || source_session
                        .is_some_and(|session| notice.event.source_session() == Some(session)))
        })
        .map(|notice| notice.id)
        .collect()
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Presence {
    pub window: String,
    #[serde(default)]
    pub application: Application,
    #[serde(default)]
    pub focused_target: Option<Target>,
    pub sessions: Vec<TerminalId>,
    pub focused: Option<TerminalId>,
}

impl Presence {
    pub fn destination(&self) -> Destination {
        Destination {
            application: self.application,
            window: self.window.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Field {
    Enabled,
    Success,
    Failure,
    Waiting,
    WhileFocused,
    ReviewRequests,
    MessagePreviews,
}

impl Preferences {
    pub fn get(self, field: Field) -> bool {
        match field {
            Field::Enabled => self.enabled,
            Field::Success => self.success,
            Field::Failure => self.failure,
            Field::Waiting => self.waiting,
            Field::WhileFocused => self.while_focused,
            Field::ReviewRequests => self.review_requests,
            Field::MessagePreviews => self.message_previews,
        }
    }
    pub fn set(&mut self, field: Field, value: bool) {
        *match field {
            Field::Enabled => &mut self.enabled,
            Field::Success => &mut self.success,
            Field::Failure => &mut self.failure,
            Field::Waiting => &mut self.waiting,
            Field::WhileFocused => &mut self.while_focused,
            Field::ReviewRequests => &mut self.review_requests,
            Field::MessagePreviews => &mut self.message_previews,
        } = value;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Update {
    Changed,
    Activated(Target),
    /// The pending automation requests of the project at this repository
    /// changed.
    AutomationProposalsChanged(std::path::PathBuf),
    /// Automations, their runs or what was recorded about them changed.
    AutomationsChanged,
    /// Candidate records or daemon-refreshed observations for them changed.
    CandidatesChanged,
    CommandsChanged,
    CommandProposalsChanged,
    CommandRunConfirmation(Box<crate::commands::RunSummary>),
}

impl Preferences {
    pub fn allows(self, kind: Kind, focused: bool) -> bool {
        self.enabled
            && (!focused || self.while_focused)
            && match kind {
                Kind::Succeeded => self.success,
                Kind::Failed | Kind::Cancelled | Kind::NotResumed => self.failure,
                Kind::Waiting
                | Kind::Interrupted
                | Kind::MessageReceived
                | Kind::AutomationPaused
                | Kind::AutomationBlocked => self.waiting,
                Kind::ReviewRequested => self.review_requests,
                // Gated at emission by `AppSettings::notify_merged_worktrees`;
                // still honors the master notification switch (and `while_focused`
                // if a window reports a matching focused target).
                Kind::MergedWorktree => true,
            }
    }
}

const DIRECTORY_LIMIT: usize = 120;

/// Where cagents and agents keep linked worktrees inside a repository checkout.
const WORKTREE_PARENTS: [(&str, &[&str]); 2] = [(".worktrees", &[]), (".claude", &["worktrees"])];

fn worktree_segments(directory: &Path) -> Option<(&OsStr, &OsStr)> {
    let mut previous = None;
    let mut components = directory.components();
    while let Some(component) = components.next() {
        if let Some(Component::Normal(repo)) = previous {
            for (first, tail) in WORKTREE_PARENTS {
                if component != Component::Normal(OsStr::new(first)) {
                    continue;
                }
                let mut rest = components.clone();
                if tail
                    .iter()
                    .all(|&folder| rest.next() == Some(Component::Normal(OsStr::new(folder))))
                    && let Some(Component::Normal(_)) = rest.next()
                {
                    // cagents nests branch folders (`agy/fix-a`), so the
                    // last folder names the worktree, not the first.
                    return directory.file_name().map(|leaf| (repo, leaf));
                }
            }
        }
        previous = Some(component);
    }
    None
}

fn sanitize_segment(segment: &OsStr, limit: usize) -> String {
    segment
        .to_string_lossy()
        .chars()
        .filter(|c| !c.is_control())
        .take(limit)
        .collect()
}

fn directory_label(directory: &Path) -> String {
    if let Some((repo, slug)) = worktree_segments(directory) {
        let repo = sanitize_segment(repo, DIRECTORY_LIMIT);
        if !repo.is_empty() {
            match DIRECTORY_LIMIT.saturating_sub(repo.chars().count() + 1) {
                0 if slug.to_string_lossy().chars().any(|c| !c.is_control()) => return repo,
                0 => {}
                slug_limit => {
                    let slug = sanitize_segment(slug, slug_limit);
                    if !slug.is_empty() {
                        return format!("{repo}/{slug}");
                    }
                }
            }
        }
    }
    directory
        .file_name()
        .map_or_else(String::new, |name| sanitize_segment(name, DIRECTORY_LIMIT))
}

/// Private metadata-only context. Rich excerpts are a separate explicit opt-in.
pub fn context(event: &Event) -> String {
    if matches!(event.target, Target::Automation { .. }) {
        return String::new(); // User-authored automation context belongs only in opt-in Content.
    }
    if matches!(event.target, Target::SessionInbox(_)) {
        return "Open the terminal and run cagents inbox to read messages.".into();
    }
    if let Target::PullRequest(request) = &event.target {
        return format!(
            "{}/{} #{}",
            request.owner, request.repository, request.number
        );
    }
    if let Target::MergedWorktree(worktree) = &event.target {
        return format!("{} #{}", worktree.pull_request_repository, worktree.number);
    }
    let directory = event
        .directory
        .as_deref()
        .map_or_else(String::new, directory_label);
    match (event.provider, directory.is_empty()) {
        (Some(provider), true) => provider.label().to_owned(),
        (Some(provider), false) => format!("{} · {directory}", provider.label()),
        (None, _) => directory,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optional_context_keeps_legacy_journal_records_readable() {
        let mut event = Event::session(
            TerminalId::new(),
            Provider::Claude,
            "/fixture".into(),
            Evidence {
                key: "accepted-turn".into(),
                kind: Kind::Waiting,
            },
        );
        let mut legacy = serde_json::to_value(&event).unwrap();
        legacy.as_object_mut().unwrap().remove("content");
        assert_eq!(Event::from_journal(&legacy.to_string()).unwrap(), event);
        event.content = Some(Content {
            conversation: "Fixture conversation".into(),
            preview: "Question for the operator".into(),
            request: Some(RequestType::Question),
        });
        let bytes = postcard::to_stdvec(&event).unwrap();
        assert_eq!(postcard::from_bytes::<Event>(&bytes).unwrap(), event);
    }

    #[test]
    fn a_turn_a_usage_limit_ended_says_so_with_previews_off_too() {
        let failed = |error: &str| {
            Event::session(
                TerminalId::new(),
                Provider::Claude,
                "/srv/atlas".into(),
                Evidence {
                    key: "turn".into(),
                    kind: Kind::Failed,
                },
            )
            .with_content(Some(Content {
                conversation: "Fix the parser".into(),
                preview: error.into(),
                request: None,
            }))
        };
        let limited = failed("You've hit your weekly limit · resets Nov 8, 8am");
        assert_eq!(
            presentation::message(&limited, true).body,
            "Out of usage: You've hit your weekly limit · resets Nov 8, 8am\nClaude Code · atlas"
        );
        let mut private = limited.clone();
        private.content = None;
        assert_eq!(presentation::message(&private, true).body, "Out of usage");
        assert_eq!(private.evidence.label(), "Out of usage");
        assert_eq!(
            private.evidence.boundary(),
            Evidence {
                key: "turn".into(),
                kind: Kind::Failed,
            }
        );
        assert!(private.validate().is_ok());

        let other = failed("Ran out of memory");
        assert!(!other.evidence.out_of_usage());
        assert_eq!(other.evidence.boundary(), other.evidence);
        assert_eq!(presentation::message(&other, false).body, "Run failed");
    }

    #[test]
    fn a_devices_notice_names_the_device_first_and_never_calls_it_this_computer() {
        let mut event = Event::session(
            TerminalId::new(),
            Provider::Codex,
            "/srv/project".into(),
            Evidence {
                key: "resume".into(),
                kind: Kind::NotResumed,
            },
        );
        let here = presentation::message(&event, true);
        assert_eq!(here.title, "Codex · project");
        assert_eq!(here.body, "Did not resume when this computer started");
        let there = presentation::device_message(&event, true, "build-host");
        assert_eq!(there.title, "build-host · Codex · project");
        assert_eq!(there.body, "Did not resume when build-host started");
        event.content = Some(Content {
            conversation: "Fix the parser".into(),
            preview: "Ran out of memory".into(),
            request: None,
        });
        event.evidence.kind = Kind::Failed;
        let there = presentation::device_message(&event, true, "build-host");
        assert_eq!(there.title, "build-host · Fix the parser");
        assert_eq!(there.body, "Run failed: Ran out of memory\nCodex · project");
    }

    #[test]
    fn inbox_attention_is_distinct_fixed_and_compatible_with_waiting_preferences() {
        let session = TerminalId::new();
        let event = Event {
            content: None,
            target: Target::SessionInbox(crate::agent_execution::Lineage(session)),
            source_session: Some(session),
            provider: None,
            directory: None,
            destination: None,
            evidence: Evidence {
                key: crate::model::MessageId::new().to_string(),
                kind: Kind::MessageReceived,
            },
        };
        event.validate().unwrap();
        assert_ne!(
            event.target.storage_key(),
            Target::Session(session).storage_key()
        );
        assert_eq!(
            context(&event),
            "Open the terminal and run cagents inbox to read messages."
        );
        assert_eq!(
            serde_json::from_str::<Event>(&serde_json::to_string(&event).unwrap()).unwrap(),
            event
        );
        let mut unsafe_event = event.clone();
        unsafe_event.directory = Some("/private/message-content".into());
        assert!(unsafe_event.validate().is_err());
        let preferences = Preferences {
            enabled: true,
            waiting: false,
            ..Preferences::default()
        };
        assert!(!preferences.allows(Kind::MessageReceived, false));
    }

    #[test]
    fn legacy_session_journal_and_typed_wire_have_one_target() {
        let session = TerminalId::new();
        let legacy = serde_json::json!({"session":session,"provider":Provider::Claude,"directory":"/project","evidence":{"key":"turn","kind":"Succeeded"}});
        let event = Event::from_journal(&legacy.to_string()).unwrap();
        assert_eq!(event.target(), Target::Session(session));
        assert_eq!(event.source_session(), Some(session));
        let event = Event {
            content: None,
            target: Target::AgentRun(RunId::new()),
            source_session: None,
            provider: None,
            directory: Some("/project".into()),
            destination: None,
            evidence: event.evidence,
        };
        let bytes = postcard::to_stdvec(&event).unwrap();
        assert_eq!(postcard::from_bytes::<Event>(&bytes).unwrap(), event);
        assert_eq!(
            Event::from_journal(&serde_json::to_string(&event).unwrap()).unwrap(),
            event
        );
        assert_eq!(context(&event), "project");
    }

    #[test]
    fn typed_focus_acknowledges_only_read_requests_and_preserves_opted_in_fresh_alerts() {
        let target = Target::PullRequest(review::ReviewRequest {
            host: "github.com".into(),
            port: None,
            owner: "o".into(),
            repository: "r".into(),
            number: 51,
            viewer: "reader".into(),
            request: "current".into(),
        });
        let id = uuid::Uuid::new_v4();
        let snapshot = Snapshot {
            notices: vec![Notice {
                id,
                event: Event {
                    content: None,
                    target: target.clone(),
                    source_session: None,
                    provider: None,
                    directory: None,
                    destination: Some(Destination {
                        application: Application::Ceditor,
                        window: "editor".into(),
                    }),
                    evidence: Evidence {
                        key: "current".into(),
                        kind: Kind::ReviewRequested,
                    },
                },
                delivered: true,
                acknowledged: false,
                window: None,
            }],
            diagnostic: None,
        };
        assert_eq!(
            focused_notice_ids(&snapshot, Some(&target), None, true, true),
            [id]
        );
        assert!(focused_notice_ids(&snapshot, Some(&target), None, false, true).is_empty());
        assert_eq!(
            focused_notice_ids(&snapshot, Some(&target), None, false, false),
            [id]
        );
        let mut different = target.clone();
        let Target::PullRequest(request) = &mut different else {
            unreachable!()
        };
        request.request = "new-request".into();
        assert!(focused_notice_ids(&snapshot, Some(&different), None, true, false).is_empty());
        assert!(focused_notice_ids(&snapshot, None, None, true, false).is_empty());
    }

    #[test]
    fn preferences_filter_each_outcome_and_focused_sessions() {
        let mut preferences = Preferences::default();
        for kind in [
            Kind::Succeeded,
            Kind::Failed,
            Kind::Cancelled,
            Kind::Waiting,
        ] {
            assert!(preferences.allows(kind, false));
            assert!(!preferences.allows(kind, true));
        }
        preferences.failure = false;
        assert!(!preferences.allows(Kind::Failed, false));
        assert!(!preferences.allows(Kind::Cancelled, false));
        assert!(preferences.allows(Kind::Succeeded, false));
        preferences.while_focused = true;
        assert!(preferences.allows(Kind::Succeeded, true));
        preferences.enabled = false;
        assert!(!preferences.allows(Kind::Succeeded, true));
    }

    #[test]
    fn context_is_bounded_and_does_not_include_parent_paths() {
        let event = Event {
            content: None,
            target: Target::Session(TerminalId::new()),
            source_session: None,
            provider: Some(Provider::Codex),
            directory: Some(PathBuf::from(format!(
                "/private/account/{}\n",
                "x".repeat(200)
            ))),
            destination: None,
            evidence: Evidence {
                key: "turn".into(),
                kind: Kind::Succeeded,
            },
        };
        let body = context(&event);
        assert!(!body.contains("private"));
        assert!(!body.contains('\n'));
        assert!(body.chars().count() < 140);
    }

    #[test]
    fn context_distinguishes_linked_worktrees_across_repositories() {
        let session = |directory: &str| {
            Event::session(
                TerminalId::new(),
                Provider::Claude,
                PathBuf::from(directory),
                Evidence {
                    key: "turn".into(),
                    kind: Kind::Succeeded,
                },
            )
        };
        let acme = session("/workspace/acme-api/.worktrees/feat-dark-mode");
        let billing = session("/workspace/billing-service/.worktrees/feat-dark-mode");
        assert_eq!(context(&acme), "Claude Code · acme-api/feat-dark-mode");
        assert_eq!(
            context(&billing),
            "Claude Code · billing-service/feat-dark-mode"
        );
        assert_ne!(
            presentation::message(&acme, false).title,
            presentation::message(&billing, false).title
        );
        assert_eq!(
            presentation::message(&acme, false).title,
            "Claude Code · acme-api/feat-dark-mode"
        );
        assert_eq!(
            presentation::message(&billing, false).title,
            "Claude Code · billing-service/feat-dark-mode"
        );

        let claude_worktree = session("/workspace/acme-api/.claude/worktrees/feat-dark-mode");
        assert_eq!(
            context(&claude_worktree),
            "Claude Code · acme-api/feat-dark-mode"
        );

        let regular = session("/workspace/acme-api");
        assert_eq!(context(&regular), "Claude Code · acme-api");

        let without_provider = Event {
            provider: None,
            ..acme
        };
        assert_eq!(context(&without_provider), "acme-api/feat-dark-mode");
    }

    #[test]
    fn context_handles_worktree_path_edge_cases() {
        let with_directory = |directory: PathBuf| Event {
            content: None,
            target: Target::Session(TerminalId::new()),
            source_session: None,
            provider: Some(Provider::Claude),
            directory: Some(directory),
            destination: None,
            evidence: Evidence {
                key: "turn".into(),
                kind: Kind::Succeeded,
            },
        };
        assert_eq!(context(&with_directory(PathBuf::from("/"))), "Claude Code");
        assert_eq!(context(&with_directory(PathBuf::new())), "Claude Code");
        assert_eq!(
            context(&with_directory(PathBuf::from("/.worktrees/feat"))),
            "Claude Code · feat"
        );
        assert_eq!(
            context(&with_directory(PathBuf::from(".worktrees/feat"))),
            "Claude Code · feat"
        );
        assert_eq!(
            context(&with_directory(PathBuf::from(
                "/workspace/../.worktrees/feat"
            ))),
            "Claude Code · feat"
        );
        assert_eq!(
            context(&with_directory(PathBuf::from(
                "/workspace/acme-api/.worktrees"
            ))),
            "Claude Code · .worktrees"
        );
        assert_eq!(
            context(&with_directory(PathBuf::from(
                "/workspace/acme-api/.worktrees/feat-dark-mode/crates/api"
            ))),
            "Claude Code · acme-api/api"
        );
        // Branch folders nest (`developer/team-123-fix`); each worktree keeps
        // its own name.
        assert_eq!(
            context(&with_directory(PathBuf::from(
                "/workspace/acme-api/.worktrees/developer/team-123-fix"
            ))),
            "Claude Code · acme-api/team-123-fix"
        );
        assert_eq!(
            context(&with_directory(PathBuf::from(
                "/workspace/acme-api/.worktrees/developer/team-124-fix"
            ))),
            "Claude Code · acme-api/team-124-fix"
        );
        // A Claude worktree inside a cagents worktree keeps its own name.
        assert_eq!(
            context(&with_directory(PathBuf::from(
                "/workspace/acme-api/.worktrees/x/.claude/worktrees/y"
            ))),
            "Claude Code · acme-api/y"
        );
        assert_eq!(
            context(&with_directory(PathBuf::from(
                "/workspace/acme-api/.worktrees/feat-dark-mode/"
            ))),
            "Claude Code · acme-api/feat-dark-mode"
        );
        assert_eq!(
            context(&with_directory(
                PathBuf::from("workspace")
                    .join("acme-api")
                    .join(".worktrees")
                    .join("feat-dark-mode")
            )),
            "Claude Code · acme-api/feat-dark-mode"
        );
        // Control-only components never produce leading or trailing slashes.
        assert_eq!(
            context(&with_directory(PathBuf::from(
                "/workspace/\n/.worktrees/feat"
            ))),
            "Claude Code · feat"
        );
        assert_eq!(
            context(&with_directory(PathBuf::from(
                "/workspace/acme-api/.worktrees/\n"
            ))),
            "Claude Code"
        );
        // Long repository and worktree names stay bounded without a trailing slash.
        let near_limit_repo = context(&with_directory(PathBuf::from(format!(
            "/private/account/{}/.worktrees/feat-dark-mode",
            "r".repeat(DIRECTORY_LIMIT - 1)
        ))));
        assert_eq!(
            near_limit_repo,
            format!("Claude Code · {}", "r".repeat(DIRECTORY_LIMIT - 1))
        );
        assert!(!near_limit_repo.contains("private"));
        assert!(!near_limit_repo.ends_with('/'));
        assert!(near_limit_repo.chars().count() < 140);

        let long_slug = context(&with_directory(PathBuf::from(format!(
            "/private/account/acme-api/.worktrees/{}\n",
            "x".repeat(200)
        ))));
        assert!(!long_slug.contains("private"));
        assert!(!long_slug.contains('\n'));
        assert!(long_slug.starts_with("Claude Code · acme-api/"));
        assert!(long_slug.chars().count() < 140);

        // Windows-style separator paths never panic even when parsed on Unix.
        let windows_like = context(&with_directory(PathBuf::from(
            r"C:\workspace\acme-api\.worktrees\feat-dark-mode",
        )));
        assert!(!windows_like.is_empty());
        assert!(windows_like.chars().count() < 140);
    }

    #[cfg(unix)]
    #[test]
    fn context_renders_non_utf8_worktree_paths_lossily() {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};
        let directory = PathBuf::from(OsString::from_vec(
            b"/workspace/acme-\xff/.worktrees/feat-\xfe".to_vec(),
        ));
        let event = Event::session(
            TerminalId::new(),
            Provider::Claude,
            directory,
            Evidence {
                key: "turn".into(),
                kind: Kind::Succeeded,
            },
        );
        assert_eq!(context(&event), "Claude Code · acme-\u{fffd}/feat-\u{fffd}");
    }

    fn automation_event(id: uuid::Uuid, sequence: u64, kind: Kind) -> Event {
        Event {
            target: Target::Automation { id, sequence },
            source_session: None,
            provider: None,
            directory: None,
            destination: None,
            evidence: Evidence {
                key: format!("automation:{id}:lifecycle:{sequence}"),
                kind,
            },
            content: Some(Content {
                conversation: "PRIVATE_AUTOMATION".into(),
                preview: "Project closed".into(),
                request: None,
            }),
        }
    }

    #[test]
    fn automation_attention_requires_exact_lifecycle_identity_and_no_actor_authority() {
        let id = uuid::Uuid::new_v4();
        for kind in [Kind::AutomationPaused, Kind::AutomationBlocked] {
            let valid = automation_event(id, 17, kind);
            valid.validate().unwrap();
            for sequence in [0, i64::MAX as u64 + 1, u64::MAX] {
                assert!(automation_event(id, sequence, kind).validate().is_err());
            }
            assert!(
                automation_event(uuid::Uuid::nil(), 17, kind)
                    .validate()
                    .is_err()
            );
            automation_event(id, i64::MAX as u64, kind)
                .validate()
                .unwrap();
            for evidence in [
                "automation:another:lifecycle:17".to_owned(),
                format!("automation:{id}:lifecycle:18"),
                format!("automation:{id}:lifecycle:017"),
            ] {
                let mut invalid = valid.clone();
                invalid.evidence.key = evidence;
                assert!(invalid.validate().is_err());
            }
            let mut invalids = Vec::new();
            let mut event = valid.clone();
            event.source_session = Some(TerminalId::new());
            invalids.push(event);
            let mut event = valid.clone();
            event.provider = Some(Provider::Codex);
            invalids.push(event);
            let mut event = valid.clone();
            event.directory = Some("/private/project".into());
            invalids.push(event);
            let mut event = valid.clone();
            event.destination = Some(Destination {
                application: Application::Cagents,
                window: crate::instance::PRIMARY_WINDOW.into(),
            });
            invalids.push(event);
            let mut event = valid.clone();
            event.content.as_mut().unwrap().request = Some(RequestType::Question);
            invalids.push(event);
            let mut event = valid.clone();
            event.content.as_mut().unwrap().conversation =
                "x".repeat(presentation::TITLE_LIMIT + 1);
            invalids.push(event);
            let mut event = valid.clone();
            event.content.as_mut().unwrap().preview = "private\ncontrol".into();
            invalids.push(event);
            let mut event = valid.clone();
            event.target = Target::AgentRun(RunId::new());
            invalids.push(event);
            for invalid in invalids {
                assert!(invalid.validate().is_err(), "{invalid:?}");
            }
            for other in [
                Kind::Succeeded,
                Kind::Failed,
                Kind::Waiting,
                Kind::ReviewRequested,
                Kind::MessageReceived,
            ] {
                let mut invalid = valid.clone();
                invalid.evidence.kind = other;
                assert!(invalid.validate().is_err());
            }
            // Uses the ordinary shared codec: no internally-tagged JSON-only wire type.
            assert_eq!(
                postcard::from_bytes::<Event>(&postcard::to_stdvec(&valid).unwrap()).unwrap(),
                valid
            );
            assert_eq!(
                Event::from_journal(&serde_json::to_string(&valid).unwrap()).unwrap(),
                valid
            );
        }
    }

    #[test]
    fn fresh_automation_sequence_keeps_its_own_focus_ack_and_waiting_preference() {
        let id = uuid::Uuid::new_v4();
        let old = automation_event(id, 17, Kind::AutomationPaused);
        let current = automation_event(id, 18, Kind::AutomationBlocked);
        assert_ne!(old.target, current.target);
        assert_eq!(old.target.storage_key(), current.target.storage_key());
        assert_eq!(
            [old.target.clone(), current.target.clone()]
                .into_iter()
                .collect::<std::collections::HashSet<_>>()
                .len(),
            2
        );
        let make = |event| Notice {
            id: uuid::Uuid::new_v4(),
            event,
            delivered: false,
            acknowledged: false,
            window: None,
        };
        let old_notice = make(old.clone());
        let current_notice = make(current.clone());
        let snapshot = Snapshot {
            notices: vec![old_notice.clone(), current_notice.clone()],
            diagnostic: None,
        };
        assert_eq!(
            focused_notice_ids(&snapshot, Some(&old.target), None, true, false),
            vec![old_notice.id]
        );
        assert_eq!(
            focused_notice_ids(&snapshot, Some(&current.target), None, true, false),
            vec![current_notice.id]
        );
        // GUI Update is not a wire type. Exercise the actual unsolicited
        // activation carrier shared by the matched CLI, daemon and UI.
        let activation = crate::terminal_ipc::ServerEnvelope {
            version: crate::terminal_ipc::PROTOCOL_VERSION,
            request_id: None,
            proof: crate::model::HostSessionProof {
                host_session_id: crate::model::HostSessionId::new("automation-codec-fixture"),
                boot_id: crate::model::BootId::new("automation-codec-fixture"),
                host_incarnation: crate::model::HostIncarnation::new("automation-codec-fixture"),
            },
            message: crate::terminal_ipc::ServerMessage::NotificationActivated {
                target: current.target.clone(),
            },
        };
        assert!(activation.proof.is_complete());
        assert_eq!(
            postcard::from_bytes::<crate::terminal_ipc::ServerEnvelope>(
                &postcard::to_stdvec(&activation).unwrap()
            )
            .unwrap(),
            activation
        );
        assert_eq!(
            postcard::from_bytes::<Snapshot>(&postcard::to_stdvec(&snapshot).unwrap()).unwrap(),
            snapshot
        );
        let mut policy = Preferences {
            success: false,
            failure: false,
            ..Default::default()
        };
        for kind in [Kind::AutomationPaused, Kind::AutomationBlocked] {
            assert!(policy.allows(kind, false));
            assert!(!policy.allows(kind, true));
        }
        policy.waiting = false;
        assert!(!policy.allows(Kind::AutomationPaused, false));
        assert!(!policy.allows(Kind::AutomationBlocked, false));
        assert!(
            context(&current).is_empty(),
            "private context never falls outside Content"
        );
    }

    /// Every kind encodes by its position and name, as the derived encoding
    /// did, and one a client predates refuses to encode for that client, so
    /// the daemon refuses or withholds the message holding it.
    #[test]
    fn a_kind_encodes_as_derived_and_not_for_a_client_that_predates_it() {
        let kinds = [
            Kind::Succeeded,
            Kind::Failed,
            Kind::Cancelled,
            Kind::Waiting,
            Kind::ReviewRequested,
            Kind::Interrupted,
            Kind::MessageReceived,
            Kind::AutomationPaused,
            Kind::AutomationBlocked,
            Kind::NotResumed,
            Kind::MergedWorktree,
        ];
        for (index, kind) in kinds.into_iter().enumerate() {
            assert_eq!(postcard::to_allocvec(&kind).unwrap(), [index as u8]);
            let json = serde_json::to_string(&kind).unwrap();
            assert_eq!(serde_json::from_str::<Kind>(&json).unwrap(), kind);
            let before_not_resumed = crate::terminal_ipc::encoding_for(
                crate::terminal_ipc::NOT_RESUMED_NOTICES - 1,
                || postcard::to_allocvec(&kind),
            );
            assert_eq!(
                before_not_resumed.is_ok(),
                !matches!(kind, Kind::NotResumed | Kind::MergedWorktree),
                "{kind:?}"
            );
            let before_merged = crate::terminal_ipc::encoding_for(
                crate::terminal_ipc::MERGED_WORKTREE_NOTICES - 1,
                || postcard::to_allocvec(&kind),
            );
            assert_eq!(
                before_merged.is_ok(),
                kind != Kind::MergedWorktree,
                "{kind:?}"
            );
        }
        assert_eq!(
            serde_json::to_string(&Kind::NotResumed).unwrap(),
            "\"NotResumed\""
        );
        assert_eq!(
            serde_json::to_string(&Kind::MergedWorktree).unwrap(),
            "\"MergedWorktree\""
        );
    }

    #[test]
    fn merged_worktree_target_and_event_validate_and_withhold_before_protocol() {
        let target = Target::MergedWorktree(MergedWorktree {
            repository: "/repo".into(),
            worktree: "/repo/.worktrees/fix".into(),
            pull_request_repository: "acme/repo".into(),
            number: 42,
            branch: "fix".into(),
            reason: MergedWorktreeReason::Uncommitted,
        });
        let event = Event::merged_worktree(
            match &target {
                Target::MergedWorktree(mw) => mw.clone(),
                _ => unreachable!(),
            },
            "fingerprint-1".into(),
            Some(Content {
                conversation: "fix".into(),
                preview: "Uncommitted changes would be discarded if deleted".into(),
                request: None,
            }),
        );
        event.validate().unwrap();
        assert_eq!(context(&event), "acme/repo #42");
        assert_eq!(
            Event::from_journal(&serde_json::to_string(&event).unwrap()).unwrap(),
            event
        );
        assert_eq!(
            postcard::from_bytes::<Event>(&postcard::to_stdvec(&event).unwrap()).unwrap(),
            event
        );
        assert!(
            crate::terminal_ipc::encoding_for(
                crate::terminal_ipc::MERGED_WORKTREE_NOTICES - 1,
                || postcard::to_stdvec(&target),
            )
            .is_err()
        );
        let policy = Preferences {
            enabled: true,
            success: false,
            failure: false,
            waiting: false,
            review_requests: false,
            while_focused: false,
            message_previews: false,
        };
        assert!(policy.allows(Kind::MergedWorktree, false));
        assert!(!policy.allows(Kind::MergedWorktree, true));
        let disabled = Preferences {
            enabled: false,
            ..policy
        };
        assert!(!disabled.allows(Kind::MergedWorktree, false));
    }
}
