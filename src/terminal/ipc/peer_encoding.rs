//! Protocol-scoped encoding and decoding shared by daemon and clients.

use std::cell::Cell;

use super::PROTOCOL_VERSION;

pub use cagents_repository::peer_encoding::{
    CHECK_READS, CONVERSATION_ISSUES, CONVERSATION_PULL_REQUEST_FILES, PULL_REQUEST_READS,
    WORK_DESCRIPTIONS, WORKTREE_HEAD_COMPARISON, before_check_reads, before_conversation_issues,
    before_conversation_pull_request_files, before_pull_request_reads, before_work_descriptions,
    before_worktree_head_comparison, encoding_before,
};

/// The first protocol with `ToolStatus::Waiting`. An older client is told such
/// an agent is running, which is what it was before: it hasn't finished.
pub const WAITING_TOOL_STATUS: u16 = 166;

/// Earlier runs are shown as stopped to clients that cannot name Ended.
pub const ENDED_TOOL_STATUS: u16 = 177;

/// The first protocol whose queued messages can be already with the agent
/// (`QueueDelivery::WithAgent`). An older client is told such a message goes
/// in at the agent's next step, as it was before.
pub const QUEUE_WITH_AGENT: u16 = 286;

/// The first protocol whose channels say whether they are internal: kept
/// for an automation's own sessions. A client before it is sent channels
/// without the mark.
pub const INTERNAL_CHANNELS: u16 = 287;

/// The first protocol whose message receipts can say that a provider in a
/// terminal takes the message through cagents' hook (`Reach::Hooked`). An
/// older client is told it waits in that session's inbox, as it was before.
pub const TERMINAL_HOOKS: u16 = 292;

/// Earlier clients receive retryable Internal errors for store contention.
pub(super) const STORE_BUSY_ERROR: u16 = 179;

/// Earlier clients receive `InvalidRequest`, with the same sentence and
/// retryability, for a refusal that came before anything changed.
pub(super) const NOT_ADMITTED_ERROR: u16 = 188;

/// The first protocol whose `Provider` names Antigravity and Muse. A daemon
/// before it recognised neither, so its clients were never told of them; a
/// message naming one is refused or withheld for them (see
/// the daemon's older-client policy).
pub const ANTIGRAVITY_AND_MUSE: u16 = 191;

/// The first protocol whose `Provider` names OpenCode. A client before it has
/// no encoding for `Provider::OpenCode`, so messages naming it are refused or
/// withheld for older peers.
pub const OPENCODE: u16 = 336;

/// The first protocol whose `Provider` names Mistral Vibe. A client before it
/// has no encoding for `Provider::Vibe`, so messages naming it are refused or
/// withheld for older peers.
pub const MISTRAL_VIBE: u16 = 337;

/// The first protocol whose account usage readings carry reset inventories and
/// reported plan details. An earlier client is sent the reading without them.
pub const PLAN_AND_RESET_READINGS: u16 = 184;

/// The first protocol whose file changes say what their line numbers count
/// from. A client before it is sent them without; one from a source before it
/// is read as an excerpt, whose numbers place nothing.
pub const PATCH_LINE_ORIGIN: u16 = 195;

/// The first protocol whose file changes, patch pages, and file summaries mark
/// patches omitted because they exceeded the per-edit size bound (#7995). A
/// client or source before it omits the flag (defaulting to `false`).
pub const PATCH_TOO_LARGE: u16 = 309;

/// The first protocol whose agent activity says what a waiting agent waits
/// for. An older client is told it waits, as it was before.
pub const WAIT_KINDS: u16 = 199;

/// The first protocol whose channels name the checkout they work in. A client
/// before it is sent channels without one, and a channel it creates works in
/// the main checkout.
pub const CHANNEL_CHECKOUT: u16 = 200;

/// The first protocol whose usage says where the provider auto-compacts the
/// conversation. A client before it is sent the usage without; one from a
/// source before it is read as compacting nowhere short of the whole window.
pub const USAGE_COMPACT_LIMIT: u16 = 201;

/// The first protocol whose chat launches carry the model and effort chosen
/// for a draft. A client before it is sent launches without them, and its
/// requests are read without them; a source before it chose none and is sent
/// none.
pub const DRAFT_MODEL_IN_LAUNCH: u16 = 202;

/// The first protocol whose chat snapshots say whether the provider can send
/// what is queued early, and how a request to do so stands. A client from
/// before it is sent both without; one read from a source before it has
/// neither (see [`WithoutTrailing`]).
pub const SEND_QUEUED_NOW: u16 = 205;

/// Whether a field [`SEND_QUEUED_NOW`] added is left out. Older postcard
/// layouts omit it and any capabilities appended after it.
pub fn before_send_queued_now<T>(_: &T) -> bool {
    encoding_before(SEND_QUEUED_NOW)
}

/// The first protocol that reports whether the chat queue waits for the reader.
pub const QUEUE_HOLDS: u16 = 207;

/// Omit the trailing queue-hold capability from older wire layouts.
pub fn before_queue_holds<T>(_: &T) -> bool {
    encoding_before(QUEUE_HOLDS)
}

/// The first protocol whose workspace model and edit effects carry the shared
/// project order. A client before it is sent both without.
pub const PROJECT_ORDER: u16 = 211;

/// Omit the trailing project order from older wire layouts.
pub fn before_project_order<T>(_: &T) -> bool {
    encoding_before(PROJECT_ORDER)
}

pub const RESUMED_PANE_MOVES: u16 = 244;

/// Omit the replacement chat descriptor from older transfer edges.
pub fn before_resumed_pane_moves<T>(_: &T) -> bool {
    encoding_before(RESUMED_PANE_MOVES)
}

/// The first protocol whose notices say a session did not resume when the
/// computer started. A client before it is never sent one.
pub const NOT_RESUMED_NOTICES: u16 = 213;

/// The first protocol whose notices include daemon-generated merged worktree
/// alerts (`Target::MergedWorktree` / `Kind::MergedWorktree`). A client before
/// it is never sent one.
pub const MERGED_WORKTREE_NOTICES: u16 = 315;

/// The first protocol whose `TerminalCloseResult` carries `Unconfirmed` with
/// the lingering process list and which accepts `ClientRequest::AbandonExitedTerminal`.
/// Clients before it receive `TerminalCloseResult::Unknown(reason)` instead.
pub const UNCONFIRMED_TERMINAL_CLEANUP: u16 = 317;

/// The first protocol whose transcripts mark a reader's message that reached
/// a turn already at work (`Phase::Steer`). A client before it is sent such a
/// message as `Phase::Final`, as every reader message was before.
pub const READER_STEERS: u16 = 319;

/// The first protocol whose transcripts say whether an image the reader sent
/// reached a turn already at work (`ItemContent::Image::steered`), as
/// [`READER_STEERS`] does for their words. A client before it is sent the
/// image without it.
pub const IMAGE_STEERS: u16 = 321;

pub fn before_image_steers<T>(_: &T) -> bool {
    encoding_before(IMAGE_STEERS)
}

/// The first protocol whose daemon starts an agent on a conversation in its
/// provider's history (`agent_execution::Destination::Saved`).
pub const SAVED_CONVERSATIONS: u16 = 325;

/// The first protocol that says what goes on for an agent that does nothing
/// itself: `ActivityState::Background`, `ActivityState::LeftRunning` and
/// `ActivityState::Scheduled`, and beside them the tasks it left running. A
/// client before it is told an agent whose turn is open works, and any other
/// is idle, without the tasks.
pub const BACKGROUND_WORK: u16 = 324;

pub fn before_background_work<T>(_: &T) -> bool {
    encoding_before(BACKGROUND_WORK)
}

/// The first protocol whose snapshots say what of a draft on offer the person
/// wrote (`Snapshot::returned_draft`). A client before it takes the draft for
/// one the provider suggests.
pub const RETURNED_DRAFTS: u16 = 331;

pub fn before_returned_drafts<T>(_: &T) -> bool {
    encoding_before(RETURNED_DRAFTS)
}

/// The first protocol whose snapshots say which permission mode follows the
/// one in force (`Snapshot::next_permission_mode`), which one the provider
/// refused (`Snapshot::refused_permission_mode`), what the next process has to
/// finish of a change (`Snapshot::left_to_do`), and what a new fork lacks
/// (`Snapshot::fork_made`). A client before it shows the one in force until
/// another is.
pub const NEXT_PERMISSION_MODE: u16 = 332;

pub fn before_next_permission_mode<T>(_: &T) -> bool {
    encoding_before(NEXT_PERMISSION_MODE)
}

/// A client before this cannot distinguish a parent turn's grant from one
/// held by its subagent. It still receives the next mode.
pub const GRANTED_ACCESS: u16 = 335;

pub fn before_granted_access<T>(_: &T) -> bool {
    encoding_before(GRANTED_ACCESS)
}

/// The first protocol whose snapshots distinguish an unreported ACP model's
/// levels from a confirmed empty list.
pub const ACP_REASONING_OBSERVATIONS: u16 = 220;

pub fn before_acp_reasoning_observations<T>(_: &T) -> bool {
    encoding_before(ACP_REASONING_OBSERVATIONS)
}

/// The first protocol whose chat capabilities say whether the provider answers
/// side questions, and which carries the answers to them. A client before it
/// is sent the capabilities it knows and never an answer.
pub const SIDE_QUESTIONS: u16 = 237;

/// Omit the trailing side-question capability from older wire layouts.
pub fn before_side_questions<T>(_: &T) -> bool {
    encoding_before(SIDE_QUESTIONS)
}

/// The first protocol whose chat request fields say whether an answer must be
/// one of the field's choices. A client before it is sent the fields it knows,
/// and a field from a source before it takes typed text as it always did.
pub const CHOICES_ONLY: u16 = 255;

/// Omit the trailing choices-only flag from older wire layouts.
pub fn before_choices_only<T>(_: &T) -> bool {
    encoding_before(CHOICES_ONLY)
}

/// The first protocol whose shared model lists the browser panes agent
/// sessions opened, with who controls each, and which carries
/// `ClientRequest::Browser`. A client before it is sent the model without the
/// list and never sends the request.
pub const BROWSER_AGENTS: u16 = 256;

/// Omit the trailing agent browser panes from older wire layouts.
pub fn before_browser_agents<T>(_: &T) -> bool {
    encoding_before(BROWSER_AGENTS)
}

/// The first protocol whose chat requests can be plans to review. A client
/// before it is sent a plan as an approval, with the same actions.
pub const PLAN_REQUESTS: u16 = 258;

/// The first protocol whose message receipts say how a live conversation
/// took the message (`Delivery::taken`). A client before it is sent the
/// receipt without it, which says it by the message's state and the
/// recipient's as the listing has it.
pub const CONVERSATION_TAKING: u16 = 261;

/// Omit the trailing conversation taking from older wire layouts.
pub fn before_conversation_taking<T>(_: &T) -> bool {
    encoding_before(CONVERSATION_TAKING)
}

/// The first protocol whose agent activity and notifications say that an
/// agent waits for its plan to be reviewed. An older client is told it waits
/// for permission, as it was before.
pub const PLAN_WAITS: u16 = 262;

/// The first protocol whose chat snapshots say what the provider will run in
/// the conversation by itself: its scheduled jobs and the wakeup a loop set.
/// A client before it is sent snapshots without, and shows nothing; an update
/// source before it is read as scheduling nothing.
pub const SCHEDULES: u16 = 290;

/// Omit the trailing schedule from older snapshot layouts.
pub fn before_schedules<T>(_: &T) -> bool {
    encoding_before(SCHEDULES)
}

/// Chat snapshots carry whether the daemon parked the provider while idle.
pub const PROVIDER_PARKING: u16 = 293;

pub fn before_provider_parking<T>(_: &T) -> bool {
    encoding_before(PROVIDER_PARKING)
}

/// Terminal agent activity can carry the time of its last scheduled turn.
pub const TERMINAL_SCHEDULED_RUNS: u16 = 295;

pub fn before_terminal_scheduled_runs<T>(_: &T) -> bool {
    encoding_before(TERMINAL_SCHEDULED_RUNS)
}

/// Chat snapshots can attribute an unknown turn outcome to a reader Stop.
pub const READER_STOP_ATTRIBUTION: u16 = 299;

pub fn before_reader_stop_attribution<T>(_: &T) -> bool {
    encoding_before(READER_STOP_ATTRIBUTION)
}

/// Chat snapshots say whether the provider is compacting the conversation
/// (`Snapshot::compacting`). A client from before it is sent snapshots
/// without it and reads the compaction only from the status's words; one
/// reading an older daemon takes the conversation as not compacting.
pub const COMPACTION_STATUS: u16 = 300;

pub fn before_compaction_status<T>(_: &T) -> bool {
    encoding_before(COMPACTION_STATUS)
}

/// Chat capabilities can say the provider refuses images but takes files.
pub const IMAGE_REFUSAL: u16 = 301;

pub fn before_image_refusal<T>(_: &T) -> bool {
    encoding_before(IMAGE_REFUSAL)
}

/// cagents can keep a native chat's schedule: chat capabilities say whether
/// it does (`Capabilities::stops_schedule`), and only then does a client send
/// `Command::StopScheduled`. A client reading an older daemon offers no Stop.
pub const OWNED_SCHEDULES: u16 = 302;

pub fn before_owned_schedules<T>(_: &T) -> bool {
    encoding_before(OWNED_SCHEDULES)
}

/// A schedule says whether cagents keeps it (`Schedule::kept`), in which case
/// what came due waits for its conversation rather than lapsing, and each of
/// its jobs and its wakeup whether it was missed while the agent had exited
/// (`ScheduledJob::missed`, `Wakeup::missed`), which a client lets the reader
/// run with `Command::RunMissed`. A client from before it, reading a newer
/// daemon, shows a run that waits more than a few minutes as lapsed, though
/// it still runs, and offers no way to run what was missed.
pub const KEPT_SCHEDULES: u16 = 303;

pub fn before_kept_schedules<T>(_: &T) -> bool {
    encoding_before(KEPT_SCHEDULES)
}

/// Panes and channels carry the name an agent gave them apart from the
/// person's (`Pane::agent_title`, `ModelChannel::agent_title`), a channel
/// shows an agent's name as `ChannelTitleSource::Agent`, and
/// `ModelEdit::AgentRetitleChannel` names a channel as an agent. A client
/// from before it is sent neither name field, and an agent's channel name as
/// a manual one.
pub const AGENT_NAMES: u16 = 304;

pub fn before_agent_names<T>(_: &T) -> bool {
    encoding_before(AGENT_NAMES)
}

/// An automation may start when an agent asks for permission, and its firing
/// says so as `Trigger::PermissionPrompts`. A client from before it is sent
/// such a firing as one started by hand, as the registry's downgrade keeps it.
pub const AUTOMATION_TRIGGERS: u16 = 305;

/// An automation may start when the pull request of one of a project's
/// worktrees merges (`When::PullRequestMerged`), and its firing says so as
/// `Trigger::PullRequestMerged`. A client from before it is sent such a
/// firing as one started by hand, and is refused, or not listed, an
/// automation a merge starts, as the registry's downgrade removes it.
pub const AUTOMATION_MERGES: u16 = 313;

/// A firing may say that a queued candidate started it
/// (`Trigger::RetiredCandidateSteward`). A client from before it is sent such
/// a firing as one started by hand. No daemon starts one since.
pub const AUTOMATION_STEWARD: u16 = 318;

/// A firing may say that an item of the steward queue started it
/// (`Trigger::StewardQueue`). A client from before it is sent such a firing as
/// one started by hand, and is refused, or not listed, the automation, as one
/// before [`AUTOMATION_MERGES`] is an automation a merge starts.
pub const STEWARD_QUEUE: u16 = 329;

/// `TerminalSpawnOptions` and `ClientRequest::SetTheme` carry the user's
/// `minimum_contrast` setting so the terminal host enforces Off, 3:1, or 4.5:1.
pub const TERMINAL_MINIMUM_CONTRAST: u16 = 310;

pub fn before_terminal_minimum_contrast<T>(_: &T) -> bool {
    encoding_before(TERMINAL_MINIMUM_CONTRAST)
}

/// Chat snapshots carry the turn generation in which the plan last changed
/// (`Snapshot::plan_turn`), so reopening a pane or restarting the UI never
/// treats an earlier turn's plan as the current turn's.
pub const PLAN_TURN: u16 = 311;

pub fn before_plan_turn<T>(_: &T) -> bool {
    encoding_before(PLAN_TURN)
}

/// The `OpenFile` request opens a file in an editor pane, and an editor pane
/// carries the line it was asked to show (`RepositoryView::reveal`). A window
/// from before it is sent the pane without the line, which opens the file at
/// its top.
pub const FILE_OPENS: u16 = 312;

pub fn before_file_opens<T>(_: &T) -> bool {
    encoding_before(FILE_OPENS)
}

/// The first protocol whose chat approvals state what they ask in parts
/// (`chat::Subject`), and which carries `chat::Command::RevisePlan`. A client
/// before it is sent the request without them; its description says the same.
pub const REQUEST_SUBJECTS: u16 = 326;

pub fn before_request_subjects<T>(_: &T) -> bool {
    encoding_before(REQUEST_SUBJECTS)
}

/// The first protocol whose snapshots say how many rows the history has
/// dropped, and whose search results and copies name rows counting those.
pub const TERMINAL_PRUNED_ROWS: u16 = 328;

pub fn before_pruned_rows<T>(_: &T) -> bool {
    encoding_before(TERMINAL_PRUNED_ROWS)
}

/// The first protocol that passes on what a terminal's program writes to the
/// clipboard. A client from before it is never sent one.
pub const TERMINAL_CLIPBOARD_WRITES: u16 = 328;

/// Reads a struct whose last `omitted` fields a source from before the
/// protocol that added them never encoded. Postcard reads a struct as a tuple
/// of its fields, so the struct is read as a tuple of the fields that source
/// did encode, and its derived visitor gives the rest their defaults: each
/// omitted field must be `#[serde(default)]`.
pub struct WithoutTrailing<D> {
    inner: D,
    omitted: usize,
    keep_names: bool,
}

impl<D> WithoutTrailing<D> {
    pub(crate) fn new(inner: D, omitted: usize) -> Self {
        Self {
            inner,
            omitted,
            keep_names: false,
        }
    }

    /// Some named capabilities recorded the original struct with field
    /// names. Keep that shape for the tracer. Postcard reads the same fields
    /// either way, but earlier capabilities recorded a positional tuple.
    pub(crate) fn keeping_names(mut self) -> Self {
        self.keep_names = true;
        self
    }
}

impl<'de, D: serde::Deserializer<'de>> serde::Deserializer<'de> for WithoutTrailing<D> {
    type Error = D::Error;

    fn deserialize_struct<V: serde::de::Visitor<'de>>(
        self,
        name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        let len = fields.len().saturating_sub(self.omitted);
        if self.keep_names {
            self.inner.deserialize_struct(name, &fields[..len], visitor)
        } else {
            self.inner.deserialize_tuple(len, visitor)
        }
    }

    fn deserialize_any<V: serde::de::Visitor<'de>>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_any(visitor)
    }

    fn is_human_readable(&self) -> bool {
        self.inner.is_human_readable()
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf option unit unit_struct newtype_struct seq tuple
        tuple_struct map enum identifier ignored_any
    }
}

/// The first protocol whose chat snapshots say how much history lies outside
/// their window. A client from before it is sent snapshots without it, and an
/// update source from before it is read without it.
pub const HISTORY_EXTENTS: u16 = 225;

pub fn before_history_extents<T>(_: &T) -> bool {
    encoding_before(HISTORY_EXTENTS)
}

thread_local! {
    /// The older protocol this thread is decoding a message from.
    static DECODING_FROM: Cell<Option<u16>> = const { Cell::new(None) };
    /// The older protocol of the peer this thread is encoding a message for,
    /// kept separate from fixed-shape `Recorded<T, PROTOCOL>` layout scopes so
    /// newer `Provider` variants still encode for current peers while remaining
    /// withheld from peers that predate them.
    static PEER_PROTOCOL: Cell<Option<u16>> = const { Cell::new(None) };
}

/// Runs `encode` with this thread encoding for a peer of `protocol`, scoping
/// peer-capability checks such as [`peer_before`] without changing fixed-shape
/// capability layouts.
pub(crate) fn with_peer_protocol<R>(protocol: u16, encode: impl FnOnce() -> R) -> R {
    struct Restore(Option<u16>);
    impl Drop for Restore {
        fn drop(&mut self) {
            PEER_PROTOCOL.set(self.0);
        }
    }
    let older = (protocol < PROTOCOL_VERSION).then_some(protocol);
    let _restore = Restore(PEER_PROTOCOL.replace(older));
    encode()
}

/// Runs `encode` with this thread encoding struct fields in `protocol`'s fixed
/// layout while preserving the enclosing peer protocol for [`peer_before`].
pub(crate) fn encoding_layout<R>(protocol: u16, encode: impl FnOnce() -> R) -> R {
    cagents_repository::peer_encoding::encoding_for(
        (protocol < PROTOCOL_VERSION).then_some(protocol),
        encode,
    )
}

/// Whether the peer being encoded for predates `protocol`.
pub(crate) fn peer_before(protocol: u16) -> bool {
    PEER_PROTOCOL.get().is_some_and(|older| older < protocol)
}

/// Runs `encode` with this thread encoding for a client of `protocol`, so that
/// values a later protocol changed encode as that client decodes them. The
/// recorded wire format proof checks the rest still matches.
///
/// The restatement applies only to what `encode` serializes on this thread.
/// A server message serialized anywhere else, such as ahead of time or on
/// another thread, is sent in the current protocol's encoding, so every
/// write to a client must serialize inside this scope (as
/// `ServerEnvelopeRef::serialize` does).
pub fn encoding_for<R>(protocol: u16, encode: impl FnOnce() -> R) -> R {
    with_peer_protocol(protocol, || encoding_layout(protocol, encode))
}

/// Runs `decode` with this thread decoding a message from a peer of
/// `protocol`, such as an update source's daemon or an older CLI this daemon
/// serves, so that values a later protocol added a field to decode as that
/// peer encoded them. The decode scope ends with `decode`, however it returns
/// or unwinds.
pub fn decoding_from<R>(protocol: u16, decode: impl FnOnce() -> R) -> R {
    struct Restore(Option<u16>);
    impl Drop for Restore {
        fn drop(&mut self) {
            DECODING_FROM.set(self.0);
        }
    }
    let older = (protocol < PROTOCOL_VERSION).then_some(protocol);
    let _restore = Restore(DECODING_FROM.replace(older));
    decode()
}

/// Whether the value being decoded comes from a peer before `protocol`.
pub fn decoding_before(protocol: u16) -> bool {
    DECODING_FROM.get().is_some_and(|older| older < protocol)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal_ipc::{
        CANDIDATE_LINE_PROTOCOL, ProtocolError, ProtocolErrorCode, ServerMessage,
    };

    /// Each error code a later protocol appended reaches an older client as
    /// the code it knows, with its sentence and retryability, while the
    /// current protocol and unscoped JSON keep the new code.
    #[test]
    fn appended_error_codes_reach_carried_clis_as_codes_they_know() {
        use crate::terminal_ipc::{ServerEnvelope, ServerEnvelopeRef, read_frame, write_frame};
        let proof = crate::model::HostSessionProof {
            host_session_id: "appended-error-wire".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let mut cases = vec![
            (
                ProtocolError::new(
                    ProtocolErrorCode::UntraceableChatOwner,
                    "Diagnostic wording",
                    false,
                ),
                "untraceable_chat_owner",
                vec![
                    (CANDIDATE_LINE_PROTOCOL, ProtocolErrorCode::InvalidRequest),
                    (230, ProtocolErrorCode::InvalidRequest),
                    (231, ProtocolErrorCode::UnprovenChatOwner),
                    (332, ProtocolErrorCode::UnprovenChatOwner),
                    (334, ProtocolErrorCode::UntraceableChatOwner),
                ],
            ),
            (
                ProtocolError::new(ProtocolErrorCode::StoreBusy, "database is locked", true),
                "store_busy",
                vec![
                    (CANDIDATE_LINE_PROTOCOL, ProtocolErrorCode::Internal),
                    (177, ProtocolErrorCode::Internal),
                    (178, ProtocolErrorCode::Internal),
                    (STORE_BUSY_ERROR, ProtocolErrorCode::StoreBusy),
                    (PROTOCOL_VERSION, ProtocolErrorCode::StoreBusy),
                ],
            ),
            (
                ProtocolError::new(
                    ProtocolErrorCode::NotAdmitted,
                    "This conversation has an explicitly pinned account",
                    false,
                ),
                "not_admitted",
                vec![
                    (CANDIDATE_LINE_PROTOCOL, ProtocolErrorCode::InvalidRequest),
                    (STORE_BUSY_ERROR, ProtocolErrorCode::InvalidRequest),
                    (NOT_ADMITTED_ERROR - 1, ProtocolErrorCode::InvalidRequest),
                    (NOT_ADMITTED_ERROR, ProtocolErrorCode::NotAdmitted),
                    (PROTOCOL_VERSION, ProtocolErrorCode::NotAdmitted),
                ],
            ),
            (
                ProtocolError::new(
                    ProtocolErrorCode::AccountSwitchSourceClosed,
                    "Resume the conversation on its original account.",
                    true,
                ),
                "account_switch_source_closed",
                vec![
                    (
                        super::super::failure::ACCOUNT_SWITCH_SOURCE_CLOSED - 1,
                        ProtocolErrorCode::TerminalUnavailable,
                    ),
                    (
                        PROTOCOL_VERSION,
                        ProtocolErrorCode::AccountSwitchSourceClosed,
                    ),
                ],
            ),
            (
                ProtocolError::new(
                    ProtocolErrorCode::TerminalHandoffSourceClosed,
                    "Resume the conversation in chat.",
                    false,
                ),
                "terminal_handoff_source_closed",
                vec![
                    (
                        super::super::failure::TERMINAL_HANDOFF_SOURCE_CLOSED - 1,
                        ProtocolErrorCode::TerminalUnavailable,
                    ),
                    (
                        PROTOCOL_VERSION,
                        ProtocolErrorCode::TerminalHandoffSourceClosed,
                    ),
                ],
            ),
        ];
        use ProtocolErrorCode::*;
        let typed = [
            (DaemonBusy, "daemon_busy", Internal, true),
            (
                AccountRegistryBusy,
                "account_registry_busy",
                InvalidRequest,
                true,
            ),
            (
                AccountLifecycleBusy,
                "account_lifecycle_busy",
                InvalidRequest,
                true,
            ),
            (
                StartupRecoveryHeld,
                "startup_recovery_held",
                TerminalUnavailable,
                false,
            ),
            (
                UpdateRestartStopped,
                "update_restart_stopped",
                TerminalUnavailable,
                true,
            ),
            (
                UnprovenChatOwner,
                "unproven_chat_owner",
                InvalidRequest,
                false,
            ),
            (
                TerminalInputWorkerClosed,
                "terminal_input_worker_closed",
                TerminalUnavailable,
                true,
            ),
            (
                TerminalOutputCompleted,
                "terminal_output_completed",
                TerminalUnavailable,
                false,
            ),
            (
                TerminalCloseSourceConflict,
                "terminal_close_source_conflict",
                InvalidRequest,
                false,
            ),
            (
                TerminalCloseSourceAbsent,
                "terminal_close_source_absent",
                TerminalNotFound,
                false,
            ),
            (
                DaemonShutdownCommitted,
                "daemon_shutdown_committed",
                TerminalUnavailable,
                false,
            ),
        ];
        cases.extend(typed.into_iter().map(|(code, json, legacy, retryable)| {
            (
                ProtocolError::new(code, "Diagnostic wording", retryable),
                json,
                vec![
                    (CANDIDATE_LINE_PROTOCOL, legacy),
                    (230, legacy),
                    (PROTOCOL_VERSION, code),
                ],
            )
        }));
        for (error, json, versions) in cases {
            for (version, expected) in versions {
                let message = ServerMessage::Error(error.clone());
                let mut frame = Vec::new();
                write_frame(
                    &mut frame,
                    &ServerEnvelopeRef {
                        version,
                        request_id: Some(17),
                        proof: &proof,
                        message: &message,
                    },
                )
                .unwrap();
                let decoded: ServerEnvelope = read_frame(&mut frame.as_slice()).unwrap().unwrap();
                assert_eq!(decoded.version, version);
                assert_eq!(decoded.request_id, Some(17));
                assert_eq!(decoded.proof, proof);
                assert_eq!(
                    decoded.message,
                    ServerMessage::Error(ProtocolError::new(
                        expected,
                        error.message.clone(),
                        error.retryable,
                    )),
                    "{json} at protocol {version}"
                );
                // Encoding an older frame must not change unscoped JSON output.
                assert_eq!(serde_json::to_value(&error).unwrap()["code"], json);
            }
        }
    }

    /// A queued draft comes back on the same response as a refused resume.
    /// The older client must still be able to read both, without a second call.
    #[test]
    fn an_untraceable_owner_is_restated_conservatively_inside_a_queued_resume() {
        use crate::terminal_ipc::{
            ExitedQueuePage, ServerEnvelope, ServerEnvelopeRef, ServerResponse, read_frame,
            write_frame,
        };
        let proof = crate::model::HostSessionProof {
            host_session_id: "queued-resume".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let source = crate::model::TerminalId::new();
        let queued = ExitedQueuePage {
            receipt: uuid::Uuid::new_v4(),
            total: 3,
            offset: 0,
            bytes: vec![1, 2, 3],
        };
        let reply = |code| ServerMessage::Response {
            response: ServerResponse::ChatResumePreparedWithQueue {
                source,
                queued: Some(queued.clone()),
                prepared: Err(ProtocolError::new(code, "Diagnostic wording", false)),
            },
        };
        for (version, expected) in [
            (332, ProtocolErrorCode::UnprovenChatOwner),
            (334, ProtocolErrorCode::UntraceableChatOwner),
        ] {
            let mut frame = Vec::new();
            write_frame(
                &mut frame,
                &ServerEnvelopeRef {
                    version,
                    request_id: Some(17),
                    proof: &proof,
                    message: &reply(ProtocolErrorCode::UntraceableChatOwner),
                },
            )
            .unwrap();
            let decoded: ServerEnvelope = read_frame(&mut frame.as_slice()).unwrap().unwrap();
            assert_eq!(decoded.message, reply(expected), "at protocol {version}");
        }
    }

    #[test]
    fn an_older_client_reads_usage_without_resets_or_plan_details() {
        use crate::account::{
            UsageSource, UsageStatus,
            info::UsageReading,
            resets::{ResetKind, ResetScope, UsageReset},
        };
        /// The reading as protocol 183 and earlier decode it.
        #[derive(Debug, PartialEq, serde::Deserialize)]
        struct Before {
            windows: Vec<crate::account::UsageWindow>,
            credits: Option<crate::account::Credits>,
            status: UsageStatus,
            ordinary_usage_allowed: Option<bool>,
            observed_at: u64,
            source: UsageSource,
            plan: Option<String>,
            detail: Option<String>,
        }
        let reading = |observed_at| UsageReading {
            resets: vec![UsageReset {
                id: "fable-fixture".into(),
                kind: ResetKind::Granted,
                scopes: vec![ResetScope::Model("Fable".into())],
                available_count: 2,
                expires_at: Some(1_900_000_000),
                usable: true,
                unused_limit_hold: None,
                restriction: None,
                claude_usage: None,
                read_at: None,
            }],
            windows: Vec::new(),
            credits: None,
            status: UsageStatus::Limited,
            ordinary_usage_allowed: Some(false),
            observed_at,
            source: UsageSource::Probe,
            plan: Some("Max".into()),
            plan_display_name: Some("Ultra".into()),
            rate_limit_tier: Some("default_claude_max_20x".into()),
            detail: Some("Fable limit".into()),
            resets_explained: false,
        };
        // Two in a row: a misaligned first reading would corrupt the second.
        let readings = vec![reading(1), reading(2)];
        let current = postcard::to_stdvec(&readings).unwrap();
        assert_eq!(
            postcard::from_bytes::<Vec<UsageReading>>(&current).unwrap(),
            readings
        );
        let json = serde_json::to_value(&readings[0]).unwrap();
        assert_eq!(json["plan_display_name"], "Ultra");
        assert_eq!(json["resets"][0]["id"], "fable-fixture");
        let older = encoding_for(CANDIDATE_LINE_PROTOCOL, || {
            postcard::to_stdvec(&readings).unwrap()
        });
        let (decoded, rest) = postcard::take_from_bytes::<Vec<Before>>(&older).unwrap();
        assert!(rest.is_empty(), "the older reading has trailing bytes");
        assert_eq!(
            decoded,
            [1, 2].map(|observed_at| Before {
                windows: Vec::new(),
                credits: None,
                status: UsageStatus::Limited,
                ordinary_usage_allowed: Some(false),
                observed_at,
                source: UsageSource::Probe,
                plan: Some("Max".into()),
                detail: Some("Fable limit".into()),
            })
        );
        assert_eq!(
            encoding_for(PLAN_AND_RESET_READINGS, || postcard::to_stdvec(&readings)
                .unwrap()),
            current
        );
    }

    #[test]
    fn snapshot_history_extents_preserve_older_layouts_and_following_fields() {
        use crate::chat::{HistoryExtent, SendNow, Snapshot};
        let snapshot = Snapshot {
            has_earlier: true,
            history: HistoryExtent {
                before: 40,
                after: 7,
                unfetched: Some(300),
            },
            composer: Some("draft".into()),
            history_loading: true,
            provider_parked: true,
            detail: crate::chat::TURN_OUTCOME_UNKNOWN.into(),
            unknown_turn_stopped_by_reader: true,
            compacting: true,
            plan_turn: Some(4),
            returned_draft: Some("Then the tests".into()),
            next_permission_mode: Some("readOnly".into()),
            granted_access: Some(crate::chat::permission_mode::GrantedAccess {
                holder: crate::chat::permission_mode::GrantHolder::Both,
                turn_mode: Some("readOnly".into()),
                workspace_edits: false,
            }),
            refused_permission_mode: Some("plan".into()),
            left_to_do: Some("{}".into()),
            fork_made: Some(crate::chat::ForkMade {
                id: "fork".into(),
                permission_mode: Some("readOnly".into()),
                confirmed: true,
                left_to_do: String::new(),
            }),
            send_now: Some(SendNow::Requested),
            reasoning_observed_at: Some(std::sync::Arc::new(
                [("model".into(), 5)].into_iter().collect(),
            )),
            capabilities: crate::chat::Capabilities {
                attachments: true,
                refuses_images: true,
                stops_schedule: true,
                ..Default::default()
            },
            schedule: crate::chat::Schedule {
                jobs: vec![crate::chat::ScheduledJob {
                    id: "a".into(),
                    next_at: Some(1),
                    missed: true,
                    ..Default::default()
                }],
                wakeup: Some(crate::chat::Wakeup {
                    at: 1,
                    missed: true,
                    ..Default::default()
                }),
                paused: true,
                kept: true,
            },
            ..Snapshot::default()
        };
        for protocol in [
            SEND_QUEUED_NOW - 1,
            ACP_REASONING_OBSERVATIONS - 1,
            HISTORY_EXTENTS - 1,
            HISTORY_EXTENTS,
            PROVIDER_PARKING - 1,
            PROVIDER_PARKING,
            READER_STOP_ATTRIBUTION - 1,
            READER_STOP_ATTRIBUTION,
            COMPACTION_STATUS - 1,
            COMPACTION_STATUS,
            SCHEDULES - 1,
            SCHEDULES,
            IMAGE_REFUSAL,
            OWNED_SCHEDULES - 1,
            OWNED_SCHEDULES,
            KEPT_SCHEDULES,
            PLAN_TURN - 1,
            PLAN_TURN,
            RETURNED_DRAFTS - 1,
            RETURNED_DRAFTS,
            NEXT_PERMISSION_MODE - 1,
            NEXT_PERMISSION_MODE,
            GRANTED_ACCESS - 1,
            GRANTED_ACCESS,
        ] {
            let bytes = encoding_for(protocol, || {
                postcard::to_stdvec(&(&snapshot, 42_u8)).unwrap()
            });
            let (read, following) = decoding_from(protocol, || {
                postcard::from_bytes::<(Snapshot, u8)>(&bytes).unwrap()
            });
            let mut expected = snapshot.clone();
            if protocol < HISTORY_EXTENTS {
                expected.history = HistoryExtent::default();
            }
            if protocol < ACP_REASONING_OBSERVATIONS {
                expected.reasoning_observed_at = None;
            }
            if protocol < SEND_QUEUED_NOW {
                expected.send_now = None;
            }
            if protocol < PROVIDER_PARKING {
                expected.provider_parked = false;
            }
            if protocol < READER_STOP_ATTRIBUTION {
                expected.unknown_turn_stopped_by_reader = false;
            }
            if protocol < COMPACTION_STATUS {
                expected.compacting = false;
            }
            if protocol < PLAN_TURN {
                expected.plan_turn = None;
            }
            if protocol < RETURNED_DRAFTS {
                expected.returned_draft = None;
            }
            if protocol < GRANTED_ACCESS {
                expected.granted_access = None;
            }
            if protocol < NEXT_PERMISSION_MODE {
                expected.next_permission_mode = None;
                expected.refused_permission_mode = None;
                expected.left_to_do = None;
                expected.fork_made = None;
            }
            // An older peer keeps offering images; the adapter refuses them
            // at Send as it did before.
            if protocol < IMAGE_REFUSAL {
                expected.capabilities.refuses_images = false;
            }
            // An older peer is offered no Stop it could not carry out.
            if protocol < OWNED_SCHEDULES {
                expected.capabilities.stops_schedule = false;
                expected.schedule.paused = false;
            }
            if protocol < KEPT_SCHEDULES {
                expected.schedule.kept = false;
                expected.schedule.jobs[0].missed = false;
                expected.schedule.wakeup.as_mut().unwrap().missed = false;
            }
            if protocol < SCHEDULES {
                expected.schedule = crate::chat::Schedule::default();
            }
            assert_eq!(following, 42);
            assert_eq!(read, expected, "protocol {protocol}");
        }
        // Retained helpers can still supply a JSON snapshot without an extent.
        let mut json = serde_json::to_value(&snapshot).unwrap();
        assert_eq!(
            serde_json::from_value::<Snapshot>(json.clone()).unwrap(),
            snapshot
        );
        json.as_object_mut().unwrap().remove("history");
        json.as_object_mut().unwrap().remove("plan_turn");
        json.as_object_mut().unwrap().remove("returned_draft");
        json.as_object_mut().unwrap().remove("granted_access");
        json.as_object_mut().unwrap().remove("next_permission_mode");
        json.as_object_mut()
            .unwrap()
            .remove("refused_permission_mode");
        json.as_object_mut().unwrap().remove("left_to_do");
        json.as_object_mut().unwrap().remove("fork_made");
        let legacy: Snapshot = serde_json::from_value(json).unwrap();
        assert_eq!(legacy.history, HistoryExtent::default());
        assert_eq!(legacy.plan_turn, None);
        assert_eq!(legacy.returned_draft, None);
        assert_eq!(legacy.granted_access, None);
        assert_eq!(legacy.next_permission_mode, None);
        assert_eq!(legacy.refused_permission_mode, None);
        assert_eq!(legacy.left_to_do, None);
        assert_eq!(legacy.fork_made, None);
    }

    /// A message already with the agent reaches a client that knows the
    /// state, and an older one is told it goes at the agent's next step.
    #[test]
    fn a_message_with_the_agent_reaches_an_older_client_as_next_step() {
        use crate::chat::QueueDelivery;
        let encode = |delivery: QueueDelivery| postcard::to_stdvec(&delivery).unwrap();
        for delivery in [
            QueueDelivery::NextStep,
            QueueDelivery::NextTurn,
            QueueDelivery::WithAgent,
        ] {
            let encoded = encode(delivery);
            assert_eq!(
                postcard::from_bytes::<QueueDelivery>(&encoded).unwrap(),
                delivery
            );
            let json = serde_json::to_string(&delivery).unwrap();
            assert_eq!(json, format!("\"{delivery:?}\""));
            assert_eq!(
                serde_json::from_str::<QueueDelivery>(&json).unwrap(),
                delivery
            );
        }
        assert_eq!(encode(QueueDelivery::WithAgent), [2]);
        assert_eq!(
            encoding_for(CANDIDATE_LINE_PROTOCOL, || encode(QueueDelivery::WithAgent)),
            encode(QueueDelivery::NextStep)
        );
        assert_eq!(
            encoding_for(QUEUE_WITH_AGENT, || encode(QueueDelivery::WithAgent)),
            [2]
        );
    }

    #[test]
    fn a_waiting_agent_reaches_an_older_client_as_running() {
        use crate::chat::ToolStatus;
        let encode = |status: ToolStatus| postcard::to_stdvec(&status).unwrap();
        let every = [
            ToolStatus::Running,
            ToolStatus::Succeeded,
            ToolStatus::Failed,
            ToolStatus::Denied,
            ToolStatus::Stopped,
            ToolStatus::Waiting,
        ];
        // Encoded as derived: by declaration position, and by name in JSON.
        for status in every {
            let encoded = encode(status);
            assert_eq!(
                postcard::from_bytes::<ToolStatus>(&encoded).unwrap(),
                status
            );
            let json = serde_json::to_string(&status).unwrap();
            assert_eq!(json, format!("\"{status:?}\""));
            assert_eq!(serde_json::from_str::<ToolStatus>(&json).unwrap(), status);
        }
        let waiting = encode(ToolStatus::Waiting);
        assert_eq!(waiting, [5]);
        assert_eq!(
            postcard::from_bytes::<ToolStatus>(&waiting).unwrap(),
            ToolStatus::Waiting
        );
        assert_eq!(
            serde_json::to_string(&ToolStatus::Waiting).unwrap(),
            "\"Waiting\""
        );
        assert_eq!(
            encoding_for(CANDIDATE_LINE_PROTOCOL, || encode(ToolStatus::Waiting)),
            encode(ToolStatus::Running)
        );
        assert_eq!(
            encoding_for(WAITING_TOOL_STATUS, || encode(ToolStatus::Waiting)),
            waiting
        );
        // The scope ends with the encoding it was entered for.
        assert!(!encoding_before(PROTOCOL_VERSION + 1));
        assert_eq!(encode(ToolStatus::Waiting), waiting);
    }

    /// A steered reader message reaches a client that knows steers, and an
    /// older one as the message it read every reader message as.
    #[test]
    fn a_steer_reaches_an_older_client_as_a_final_message() {
        use crate::chat::Phase;
        let encode = |phase: Phase| postcard::to_stdvec(&phase).unwrap();
        // Encoded as derived: by declaration position, and by name in JSON.
        for (index, phase) in [Phase::Final, Phase::Commentary, Phase::Steer]
            .into_iter()
            .enumerate()
        {
            let encoded = encode(phase);
            assert_eq!(encoded, [index as u8]);
            assert_eq!(postcard::from_bytes::<Phase>(&encoded).unwrap(), phase);
            let json = serde_json::to_string(&phase).unwrap();
            assert_eq!(json, format!("\"{phase:?}\""));
            assert_eq!(serde_json::from_str::<Phase>(&json).unwrap(), phase);
        }
        assert_eq!(
            encoding_for(READER_STEERS - 1, || encode(Phase::Steer)),
            encode(Phase::Final)
        );
        assert_eq!(
            encoding_for(READER_STEERS - 1, || encode(Phase::Commentary)),
            encode(Phase::Commentary)
        );
        assert_eq!(
            encoding_for(READER_STEERS, || encode(Phase::Steer)),
            encode(Phase::Steer)
        );
    }

    /// An image that steered says so to a client that knows it can. An older
    /// client is sent the image as before, and an older source's is read
    /// without the place it never gave.
    #[test]
    fn an_older_peer_exchanges_images_without_their_place_in_a_turn() {
        use crate::chat::ItemContent;
        let image = |steered| {
            (
                ItemContent::Image {
                    path: "/shot.png".into(),
                    description: "Screenshot".into(),
                    reference: None,
                    steered,
                },
                // What follows it, which a misread field would shift.
                7_u32,
            )
        };
        let encode = |steered| postcard::to_stdvec(&image(steered)).unwrap();
        let current = encode(true);
        assert_eq!(
            postcard::from_bytes::<(ItemContent, u32)>(&current).unwrap(),
            image(true)
        );
        let older = encoding_for(IMAGE_STEERS - 1, || encode(true));
        assert_eq!(older.len(), current.len() - 1);
        assert_eq!(
            decoding_from(IMAGE_STEERS - 1, || {
                postcard::from_bytes::<(ItemContent, u32)>(&older).unwrap()
            }),
            image(false)
        );
    }

    /// What an agent left running reaches a client that knows of it. An older
    /// one is told an agent that waits for it works and any other is idle, as
    /// it was before, and an older source, which never says, is read as
    /// saying nothing.
    #[test]
    fn an_older_peer_reads_an_agent_that_waits_for_a_command_as_working() {
        use crate::{
            agent::{
                ActivityState, Provider,
                background::{Background, Task, Tasks},
            },
            chat::Snapshot,
            work::Session,
        };
        let tasks = Tasks::new([Task::new(Some("call".into()), "cargo build", true)]);
        let session = Session {
            id: crate::model::TerminalId::new(),
            provider: Some(Provider::Claude),
            title: None,
            state: ActivityState::Background,
            background: Some(Background {
                tasks: tasks.clone(),
                subagents: 1,
                wakes_at: Some(5),
            }),
            standing: None,
        };
        // With what follows each, which a misread field would shift.
        let encode = || postcard::to_stdvec(&(&session, 7_u32)).unwrap();
        let read = |bytes: &[u8]| postcard::from_bytes::<(Session, u32)>(bytes).unwrap();
        assert_eq!(read(&encode()), (session.clone(), 7));
        let older = encoding_for(BACKGROUND_WORK - 1, encode);
        assert_eq!(
            decoding_from(BACKGROUND_WORK - 1, || read(&older)),
            (
                Session {
                    state: ActivityState::Working,
                    background: None,
                    ..session.clone()
                },
                7
            )
        );
        for (state, told) in [
            (ActivityState::Background, "Working"),
            (ActivityState::LeftRunning, "Idle"),
            (ActivityState::Scheduled, "Idle"),
        ] {
            let json = encoding_for(BACKGROUND_WORK - 1, || serde_json::to_value(state).unwrap());
            assert_eq!(json, told);
        }

        let snapshot = Snapshot {
            left_running: tasks,
            ..Snapshot::default()
        };
        let encode = || postcard::to_stdvec(&(&snapshot, 7_u32)).unwrap();
        let read = |bytes: &[u8]| postcard::from_bytes::<(Snapshot, u32)>(bytes).unwrap();
        let (current, after) = read(&encode());
        assert_eq!((current.activity(), after), (ActivityState::LeftRunning, 7));
        assert_eq!(current.left_running, snapshot.left_running);
        let older = encoding_for(BACKGROUND_WORK - 1, encode);
        let (old, after) = decoding_from(BACKGROUND_WORK - 1, || read(&older));
        assert_eq!((old.activity(), after), (ActivityState::Idle, 7));
    }

    /// What a waiting agent waits for reaches a client that knows the kinds,
    /// and an older one is told it waits, as it was before.
    #[test]
    fn a_wait_kind_reaches_an_older_client_as_waiting() {
        use crate::agent::ActivityState;
        let encode = |state: ActivityState| postcard::to_stdvec(&state).unwrap();
        // Encoded as derived: by declaration position, and by name in JSON.
        for state in [
            ActivityState::Unknown,
            ActivityState::Idle,
            ActivityState::Working,
            ActivityState::Waiting,
            ActivityState::Approval,
            ActivityState::Question,
            ActivityState::Plan,
        ] {
            let encoded = encode(state);
            assert_eq!(
                postcard::from_bytes::<ActivityState>(&encoded).unwrap(),
                state
            );
            let json = serde_json::to_string(&state).unwrap();
            assert_eq!(json, format!("\"{state:?}\""));
            assert_eq!(serde_json::from_str::<ActivityState>(&json).unwrap(), state);
        }
        assert_eq!(encode(ActivityState::Approval), [4]);
        assert_eq!(encode(ActivityState::Question), [5]);
        for state in [ActivityState::Approval, ActivityState::Question] {
            assert_eq!(
                encoding_for(WAIT_KINDS - 1, || encode(state)),
                encode(ActivityState::Waiting)
            );
            assert_eq!(encoding_for(WAIT_KINDS, || encode(state)), encode(state));
        }
        // A plan reached a client from before plan waits as the permission
        // it was, and one from before the kinds of wait as a wait.
        assert_eq!(encode(ActivityState::Plan), [6]);
        assert_eq!(
            encoding_for(PLAN_WAITS - 1, || encode(ActivityState::Plan)),
            encode(ActivityState::Approval)
        );
        assert_eq!(
            encoding_for(WAIT_KINDS - 1, || encode(ActivityState::Plan)),
            encode(ActivityState::Waiting)
        );
        assert_eq!(
            encoding_for(PLAN_WAITS, || encode(ActivityState::Plan)),
            [6]
        );

        use crate::notifications::RequestType;
        let notice = |request: RequestType| postcard::to_stdvec(&request).unwrap();
        assert_eq!(notice(RequestType::Plan), [3]);
        assert_eq!(
            encoding_for(PLAN_WAITS - 1, || notice(RequestType::Plan)),
            notice(RequestType::Approval)
        );
        for request in [
            RequestType::Approval,
            RequestType::Question,
            RequestType::Consent,
            RequestType::Plan,
        ] {
            let json = serde_json::to_string(&request).unwrap();
            assert_eq!(json, format!("\"{request:?}\""));
            assert_eq!(serde_json::from_str::<RequestType>(&json).unwrap(), request);
            assert_eq!(
                postcard::from_bytes::<RequestType>(&notice(request)).unwrap(),
                request
            );
        }
    }

    /// Usage crosses the protocol that added its compaction point both ways:
    /// an older client is sent the fields it decodes, and usage read from an
    /// older update source has no compaction point, which leaves the whole
    /// window as the budget. What follows it in the message stays where it was.
    #[test]
    fn usage_crosses_the_compaction_point_protocol_in_both_directions() {
        use crate::chat::Usage;
        let older = USAGE_COMPACT_LIMIT - 1;
        let usage = |compact_limit| Usage {
            input_tokens: 2_000,
            output_tokens: 800,
            context_tokens: 230_000,
            context_limit: 1_000_000,
            cost_microusd: Some(12),
            cost_estimate: None,
            compact_limit,
        };
        // As the older protocol has it: six fields, then the next value.
        let before = postcard::to_stdvec(&(
            (
                2_000u64,
                800u64,
                230_000u64,
                1_000_000u64,
                Some(12u64),
                None::<crate::chat::pricing::CostEstimate>,
            ),
            7u8,
        ))
        .unwrap();
        for compact_limit in [Some(267_000), None] {
            let message = (usage(compact_limit), 7u8);
            assert_eq!(
                encoding_for(older, || postcard::to_stdvec(&message).unwrap()),
                before
            );
            let current = postcard::to_stdvec(&message).unwrap();
            assert_ne!(current, before);
            assert_eq!(
                postcard::from_bytes::<(Usage, u8)>(&current).unwrap(),
                message
            );
        }
        assert_eq!(
            decoding_from(older, || postcard::from_bytes::<(Usage, u8)>(&before)).unwrap(),
            (usage(None), 7)
        );
        // JSON written before the field reads without it.
        assert_eq!(
            serde_json::from_str::<Usage>(
                r#"{"input_tokens":2000,"output_tokens":800,"context_tokens":230000,"context_limit":1000000,"cost_microusd":12}"#
            )
            .unwrap(),
            usage(None)
        );
    }

    /// A file change crosses the protocol that added its line origin both
    /// ways: an older client is sent the fields it decodes, and one read
    /// from an older update source, which never said where its lines are, is
    /// taken as an excerpt rather than as file positions. What follows it in
    /// the message stays where it was.
    #[test]
    fn file_changes_cross_the_line_origin_protocol_in_both_directions() {
        use crate::chat::{ChangeKind, FileChange, FileChangePatch, LineOrigin, ToolStatus};
        let older = PATCH_LINE_ORIGIN - 1;
        let change = |lines| FileChange {
            path: "src/lib.rs".into(),
            kind: ChangeKind::Renamed {
                from: "src/old.rs".into(),
            },
            diff: "@@ -4 +4 @@\n-a\n+b\n".into(),
            lines,
            patch_too_large: false,
        };
        // As the older protocol has it: three fields, then the next value.
        let before = postcard::to_stdvec(&(
            vec![(
                "src/lib.rs",
                ChangeKind::Renamed {
                    from: "src/old.rs".into(),
                },
                "@@ -4 +4 @@\n-a\n+b\n",
            )],
            7u8,
        ))
        .unwrap();
        for lines in [LineOrigin::File, LineOrigin::Excerpt] {
            let message = (vec![change(lines)], 7u8);
            assert_eq!(
                encoding_for(older, || postcard::to_stdvec(&message).unwrap()),
                before
            );
            let current = postcard::to_stdvec(&message).unwrap();
            assert_ne!(current, before);
            assert_eq!(
                postcard::from_bytes::<(Vec<FileChange>, u8)>(&current).unwrap(),
                message
            );
            assert_eq!(
                decoding_from(PROTOCOL_VERSION, || {
                    postcard::from_bytes::<(Vec<FileChange>, u8)>(&current)
                })
                .unwrap(),
                message
            );
        }
        assert_eq!(
            decoding_from(older, || postcard::from_bytes::<(Vec<FileChange>, u8)>(
                &before
            ))
            .unwrap(),
            (vec![change(LineOrigin::Excerpt)], 7)
        );
        // A record from before the field is unplaced as well.
        assert_eq!(
            serde_json::from_str::<FileChange>(
                r#"{"path":"src/lib.rs","kind":{"Renamed":{"from":"src/old.rs"}},"diff":"@@ -4 +4 @@\n-a\n+b\n"}"#
            )
            .unwrap(),
            change(LineOrigin::Excerpt)
        );
        let json = serde_json::to_string(&change(LineOrigin::File)).unwrap();
        assert_eq!(
            serde_json::from_str::<FileChange>(&json).unwrap(),
            change(LineOrigin::File)
        );

        let patch = |lines| FileChangePatch {
            ownership_unverified: false,
            item_id: "edit".into(),
            kind: ChangeKind::Updated,
            status: ToolStatus::Succeeded,
            imported: true,
            offset: 3,
            total_bytes: 40,
            diff: "+b\n".into(),
            lines,
            patch_too_large: false,
        };
        let before = postcard::to_stdvec(&(
            vec![(
                false,
                "edit",
                ChangeKind::Updated,
                ToolStatus::Succeeded,
                true,
                3usize,
                40usize,
                "+b\n",
            )],
            7u8,
        ))
        .unwrap();
        for lines in [LineOrigin::File, LineOrigin::Excerpt] {
            let message = (vec![patch(lines)], 7u8);
            assert_eq!(
                encoding_for(older, || postcard::to_stdvec(&message).unwrap()),
                before
            );
            let current = postcard::to_stdvec(&message).unwrap();
            assert_eq!(
                postcard::from_bytes::<(Vec<FileChangePatch>, u8)>(&current).unwrap(),
                message
            );
        }
        assert_eq!(
            decoding_from(older, || {
                postcard::from_bytes::<(Vec<FileChangePatch>, u8)>(&before)
            })
            .unwrap(),
            (vec![patch(LineOrigin::Excerpt)], 7)
        );
    }

    /// `patch_too_large` crosses `PATCH_TOO_LARGE` in both directions for
    /// `FileChange`, `FileChangePatch`, and `FileChangeSummary`.
    #[test]
    fn file_changes_cross_the_patch_too_large_protocol_in_both_directions() {
        use crate::chat::{
            ChangeKind, FileChange, FileChangeKey, FileChangePatch, FileChangeSource,
            FileChangeSummary, LineOrigin, ToolStatus,
        };
        let older = PATCH_TOO_LARGE - 1;

        let change = FileChange {
            path: "src/huge.rs".into(),
            kind: ChangeKind::Updated,
            diff: String::new(),
            lines: LineOrigin::File,
            patch_too_large: true,
        };
        let older_change_bytes =
            encoding_for(older, || postcard::to_stdvec(&(&change, 9u8)).unwrap());
        let expected_before = postcard::to_stdvec(&(
            ("src/huge.rs", ChangeKind::Updated, "", LineOrigin::File),
            9u8,
        ))
        .unwrap();
        assert_eq!(older_change_bytes, expected_before);
        let decoded_older: (FileChange, u8) =
            decoding_from(older, || postcard::from_bytes(&older_change_bytes)).unwrap();
        assert!(!decoded_older.0.patch_too_large);
        assert_eq!(decoded_older.0.lines, LineOrigin::File);
        assert_eq!(decoded_older.1, 9);
        let current_bytes = postcard::to_stdvec(&(&change, 9u8)).unwrap();
        let decoded_current: (FileChange, u8) = postcard::from_bytes(&current_bytes).unwrap();
        assert_eq!(decoded_current, (change, 9));

        let patch = FileChangePatch {
            ownership_unverified: false,
            item_id: "big".into(),
            kind: ChangeKind::Added,
            status: ToolStatus::Succeeded,
            imported: false,
            offset: 0,
            total_bytes: 0,
            diff: String::new(),
            lines: LineOrigin::File,
            patch_too_large: true,
        };
        let older_patch_bytes =
            encoding_for(older, || postcard::to_stdvec(&(&patch, 5u8)).unwrap());
        let decoded_older_patch: (FileChangePatch, u8) =
            decoding_from(older, || postcard::from_bytes(&older_patch_bytes)).unwrap();
        assert!(!decoded_older_patch.0.patch_too_large);
        assert_eq!(decoded_older_patch.0.lines, LineOrigin::File);
        assert_eq!(decoded_older_patch.1, 5);
        let current_patch_bytes = postcard::to_stdvec(&(&patch, 5u8)).unwrap();
        let decoded_current_patch: (FileChangePatch, u8) =
            postcard::from_bytes(&current_patch_bytes).unwrap();
        assert_eq!(decoded_current_patch, (patch, 5));

        let summary = FileChangeSummary {
            ownership_unverified: false,
            resolved_path: Some("/repo/src/huge.rs".into()),
            revision: 3,
            key: FileChangeKey {
                source: FileChangeSource::Conversation,
                path: "src/huge.rs".into(),
            },
            kind: ChangeKind::Updated,
            succeeded: 1,
            pending: 0,
            failed: 0,
            additions: None,
            deletions: None,
            imported: 0,
            patch_too_large: true,
        };
        let older_summary_bytes =
            encoding_for(older, || postcard::to_stdvec(&(&summary, 4u8)).unwrap());
        let decoded_older_summary: (FileChangeSummary, u8) =
            decoding_from(older, || postcard::from_bytes(&older_summary_bytes)).unwrap();
        assert!(!decoded_older_summary.0.patch_too_large);
        assert_eq!(decoded_older_summary.1, 4);
        let current_summary_bytes = postcard::to_stdvec(&(&summary, 4u8)).unwrap();
        let decoded_current_summary: (FileChangeSummary, u8) =
            postcard::from_bytes(&current_summary_bytes).unwrap();
        assert_eq!(decoded_current_summary, (summary, 4));
    }

    /// An approval crosses the protocol that gave it its parts both ways: an
    /// older peer is sent it without them, and one read from an older peer
    /// has none. What follows it stays in place, and an answer to what that
    /// peer read still names the request that waits.
    #[test]
    fn approvals_cross_the_request_subject_protocol_in_both_directions() {
        use crate::chat::{Choice, Request, RequestKind, Subject};
        let older = REQUEST_SUBJECTS - 1;
        let request = Request {
            kind: RequestKind::Approval,
            id: "ask".into(),
            title: "Claude: Bash".into(),
            description: "```sh\nls\n```".into(),
            fields: Vec::new(),
            actions: vec![Choice {
                id: "allow".into(),
                label: "Allow once".into(),
                description: String::new(),
            }],
            subject: Some(Box::new(Subject {
                heading: "Claude wants to run a command".into(),
                literal: "ls".into(),
                allows: Some("allow".into()),
                ..Subject::default()
            })),
        };
        let bytes = encoding_for(older, || postcard::to_stdvec(&(&request, 7u8)).unwrap());
        let (read, after): (Request, u8) =
            decoding_from(older, || postcard::from_bytes(&bytes)).unwrap();
        assert_eq!(after, 7);
        assert_eq!(read.subject, None);
        assert_eq!(read.description, request.description);
        assert!(request.reads_as(&read));
        let mut other = read;
        other.description.push_str("rm");
        assert!(!request.reads_as(&other));
        let bytes = postcard::to_stdvec(&(&request, 7u8)).unwrap();
        let current: (Request, u8) = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(current, (request, 7));
    }

    /// A chat launch crosses the protocol that added its draft model both
    /// ways: a request or reply for an older peer leaves the choice out, and
    /// one read from an older peer has none. What follows it stays in place.
    #[test]
    fn launches_cross_the_draft_model_protocol_in_both_directions() {
        use crate::{
            agent::Provider,
            chat::Launch,
            model::{ChatDraftModel, LaunchRecipe, TerminalId},
        };
        let older = DRAFT_MODEL_IN_LAUNCH - 1;
        let recipe = LaunchRecipe {
            program: "claude".into(),
            arguments: vec!["--print".into()],
            working_directory: "/work".into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        let launch = Launch {
            provider: Provider::Claude,
            recipe: recipe.clone(),
            session_id: Some("resumed".into()),
            draft_model: Some(Box::new(ChatDraftModel {
                session: TerminalId::new(),
                provider: Provider::Claude,
                model: Some("sonnet".into()),
                reasoning: Some("high".into()),
            })),
        };
        let without = Launch {
            draft_model: None,
            ..launch.clone()
        };
        // As the older protocol has it: three fields, then the next value.
        let before =
            postcard::to_stdvec(&((Provider::Claude, &recipe, Some("resumed")), 7u8)).unwrap();
        let message = (launch.clone(), 7u8);
        assert_eq!(
            encoding_for(older, || postcard::to_stdvec(&message).unwrap()),
            before
        );
        let current = postcard::to_stdvec(&message).unwrap();
        assert_ne!(current, before);
        assert_eq!(
            postcard::from_bytes::<(Launch, u8)>(&current).unwrap(),
            message
        );
        assert_eq!(
            decoding_from(older, || postcard::from_bytes::<(Launch, u8)>(&before)).unwrap(),
            (without.clone(), 7)
        );
        // A saved launch from before the field has no choice either.
        let mut json = serde_json::to_value(&launch).unwrap();
        json.as_object_mut().unwrap().remove("draft_model");
        assert_eq!(
            serde_json::from_value::<Launch>(json.clone()).unwrap(),
            without
        );
        // One saved without a choice is written as before the field, so a
        // record an older release digested digests alike.
        assert_eq!(serde_json::to_value(&without).unwrap(), json);
    }

    /// The decode scope belongs to the decode it was entered for: it ends
    /// when that returns, fails or unwinds, and an inner scope restores the
    /// outer one.
    #[test]
    fn the_decoding_scope_ends_however_its_decode_ends() {
        let older = PATCH_LINE_ORIGIN - 1;
        assert!(!decoding_before(PATCH_LINE_ORIGIN));
        let failed = decoding_from(older, || {
            assert!(decoding_before(PATCH_LINE_ORIGIN));
            postcard::from_bytes::<crate::chat::FileChange>(&[0xff])
        });
        assert!(failed.is_err());
        assert!(!decoding_before(PATCH_LINE_ORIGIN));
        decoding_from(older, || {
            decoding_from(PROTOCOL_VERSION, || {
                assert!(!decoding_before(PATCH_LINE_ORIGIN));
            });
            assert!(decoding_before(PATCH_LINE_ORIGIN));
        });
        let unwound = std::panic::catch_unwind(|| {
            decoding_from(older, || panic!("a decode that unwinds"));
        });
        assert!(unwound.is_err());
        assert!(!decoding_before(PATCH_LINE_ORIGIN));
        // Encoding for an older client is a separate scope.
        encoding_for(older, || assert!(!decoding_before(PATCH_LINE_ORIGIN)));
    }

    #[test]
    fn terminal_minimum_contrast_crosses_protocol_310_in_both_directions() {
        use super::super::{ClientRequest, TerminalSpawnOptions};
        use crate::model::TerminalId;
        use crate::terminal::{TerminalMinimumContrast, TerminalTheme};

        let older = TERMINAL_MINIMUM_CONTRAST - 1;
        let options = TerminalSpawnOptions {
            minimum_contrast: TerminalMinimumContrast::High,
            ..TerminalSpawnOptions::default()
        };
        let older_bytes = encoding_for(older, || postcard::to_stdvec(&(&options, 9u8)).unwrap());
        let current_bytes = postcard::to_stdvec(&(&options, 9u8)).unwrap();
        assert_ne!(older_bytes, current_bytes);
        let decoded_older: (TerminalSpawnOptions, u8) =
            decoding_from(older, || postcard::from_bytes(&older_bytes)).unwrap();
        assert_eq!(
            decoded_older.0.minimum_contrast,
            TerminalMinimumContrast::Standard
        );
        assert_eq!(decoded_older.1, 9);
        let decoded_current: (TerminalSpawnOptions, u8) =
            postcard::from_bytes(&current_bytes).unwrap();
        assert_eq!(
            decoded_current.0.minimum_contrast,
            TerminalMinimumContrast::High
        );
        assert_eq!(decoded_current.1, 9);

        let request = ClientRequest::SetTheme {
            terminal_id: TerminalId::new(),
            theme: TerminalTheme::Light,
            minimum_contrast: TerminalMinimumContrast::Off,
        };
        let older_req = encoding_for(older, || postcard::to_stdvec(&(&request, 5u8)).unwrap());
        let current_req = postcard::to_stdvec(&(&request, 5u8)).unwrap();
        assert_ne!(older_req, current_req);
        let decoded_older_req: (ClientRequest, u8) =
            decoding_from(older, || postcard::from_bytes(&older_req)).unwrap();
        assert!(matches!(
            decoded_older_req.0,
            ClientRequest::SetTheme {
                theme: TerminalTheme::Light,
                minimum_contrast: TerminalMinimumContrast::Standard,
                ..
            }
        ));
        assert_eq!(decoded_older_req.1, 5);
        let decoded_current_req: (ClientRequest, u8) = postcard::from_bytes(&current_req).unwrap();
        assert_eq!(decoded_current_req, (request, 5));
    }
}
