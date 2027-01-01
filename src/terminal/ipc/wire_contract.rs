//! Compares the postcard envelopes with the recorded layout of each protocol.

use std::{collections::BTreeSet, path::PathBuf};

use super::{
    ACP_REASONING_OBSERVATIONS, AGENT_NAMES, ANTIGRAVITY_AND_MUSE, AUTOMATION_MERGES,
    AUTOMATION_STEWARD, AUTOMATION_TRIGGERS, BACKGROUND_WORK, BROWSER_AGENTS, CHANNEL_CHECKOUT,
    CHECK_READS, CHOICES_ONLY, COMPACTION_STATUS, CONVERSATION_ISSUES,
    CONVERSATION_PULL_REQUEST_FILES, CONVERSATION_TAKING, DRAFT_MODEL_IN_LAUNCH, ENDED_TOOL_STATUS,
    FILE_OPENS, GRANTED_ACCESS, HISTORY_EXTENTS, IMAGE_REFUSAL, IMAGE_STEERS, INTERNAL_CHANNELS,
    KEPT_SCHEDULES, MERGED_WORKTREE_NOTICES, MISTRAL_VIBE, NEXT_PERMISSION_MODE,
    NOT_RESUMED_NOTICES, OPENCODE, OWNED_SCHEDULES, PATCH_LINE_ORIGIN, PATCH_TOO_LARGE,
    PLAN_AND_RESET_READINGS, PLAN_REQUESTS, PLAN_TURN, PLAN_WAITS, PROJECT_ORDER, PROVIDER_PARKING,
    PULL_REQUEST_READS, QUEUE_HOLDS, QUEUE_WITH_AGENT, READER_STEERS, READER_STOP_ATTRIBUTION,
    REQUEST_SUBJECTS, RESUMED_PANE_MOVES, RETURNED_DRAFTS, SCHEDULES, SEND_QUEUED_NOW,
    SIDE_QUESTIONS, STEWARD_QUEUE, TERMINAL_CLIPBOARD_WRITES, TERMINAL_COPY_ERRORS, TERMINAL_HOOKS,
    TERMINAL_LINEAGE_PROTOCOL, TERMINAL_MINIMUM_CONTRAST, TERMINAL_PRUNED_ROWS,
    TERMINAL_SCHEDULED_RUNS, UNCONFIRMED_TERMINAL_CLEANUP, USAGE_COMPACT_LIMIT, WAIT_KINDS,
    WAITING_TOOL_STATUS, WORK_DESCRIPTIONS, WORKTREE_HEAD_COMPARISON,
    failure::{
        ACCOUNT_SWITCH_SOURCE_CLOSED, MANAGED_ACCOUNT_REMOVED, TERMINAL_HANDOFF_SOURCE_CLOSED,
        TYPED_REFUSALS, UNTRACEABLE_CHAT_OWNER,
    },
    peer_encoding::{NOT_ADMITTED_ERROR, STORE_BUSY_ERROR},
};

#[cfg(test)]
mod tests;
mod wire_shape;
pub use wire_shape::Shapes;
use wire_shape::{Container, Fields, Shape};

/// Fields a later protocol added to a struct, which a client from before it is
/// sent without, as is a request to a daemon from before it: the struct's type
/// name, the fields, and the protocol that added them. The wire format proofs
/// accept exactly these.
const OMITTED_FIELDS: &[(&str, &[&str], u16)] = &[
    (
        "cagents::workspace_model::ModelChannel",
        &["agent_title"],
        AGENT_NAMES,
    ),
    (
        "cagents::workspace_model::views::Pane",
        &["agent_title"],
        AGENT_NAMES,
    ),
    (
        "cagents::terminal::ipc::types::TerminalDescriptor",
        &["lineage"],
        TERMINAL_LINEAGE_PROTOCOL,
    ),
    // `TerminalSpawnOptions` has a serde field alias (`max_scrollback`), so
    // `wire_shape` records its fields by position (`"0"`..`"7"`).
    (
        "cagents::terminal::ipc::types::TerminalSpawnOptions",
        &["7"],
        TERMINAL_MINIMUM_CONTRAST,
    ),
    (
        "cagents::account::info::UsageReading",
        &["resets", "plan_display_name", "rate_limit_tier"],
        PLAN_AND_RESET_READINGS,
    ),
    (
        "cagents::chat::file_change::FileChange",
        &["lines"],
        PATCH_LINE_ORIGIN,
    ),
    (
        "cagents::chat::file_change::FileChangePatch",
        &["lines"],
        PATCH_LINE_ORIGIN,
    ),
    (
        "cagents::chat::file_change::FileChange",
        &["patch_too_large"],
        PATCH_TOO_LARGE,
    ),
    (
        "cagents::chat::file_change::FileChangePatch",
        &["patch_too_large"],
        PATCH_TOO_LARGE,
    ),
    (
        "cagents::chat::file_change::FileChangeSummary",
        &["patch_too_large"],
        PATCH_TOO_LARGE,
    ),
    (
        "cagents::workspace_model::ModelChannel",
        &["checkout"],
        CHANNEL_CHECKOUT,
    ),
    (
        "cagents::workspace_model::ModelChannel",
        &["internal"],
        INTERNAL_CHANNELS,
    ),
    (
        "cagents::chat::Usage",
        &["compact_limit"],
        USAGE_COMPACT_LIMIT,
    ),
    (
        "cagents::chat::launch::Launch",
        &["draft_model"],
        DRAFT_MODEL_IN_LAUNCH,
    ),
    ("cagents::chat::Snapshot", &["send_now"], SEND_QUEUED_NOW),
    (
        "cagents::chat::Snapshot",
        &["reasoning_observed_at"],
        ACP_REASONING_OBSERVATIONS,
    ),
    ("cagents::chat::Snapshot", &["history"], HISTORY_EXTENTS),
    ("cagents::chat::Snapshot", &["schedule"], SCHEDULES),
    (
        "cagents::agent::Activity",
        &["last_scheduled_at"],
        TERMINAL_SCHEDULED_RUNS,
    ),
    (
        "cagents::chat::Snapshot",
        &["provider_parked"],
        PROVIDER_PARKING,
    ),
    (
        "cagents::chat::Snapshot",
        &["unknown_turn_stopped_by_reader"],
        READER_STOP_ATTRIBUTION,
    ),
    (
        "cagents::chat::Snapshot",
        &["compacting"],
        COMPACTION_STATUS,
    ),
    ("cagents::chat::Snapshot", &["plan_turn"], PLAN_TURN),
    (
        "cagents::workspace_model::views::wire_kind::Kind::Repository",
        &["reveal"],
        FILE_OPENS,
    ),
    (
        "cagents::chat::ItemContent::Image",
        &["steered"],
        IMAGE_STEERS,
    ),
    (
        "cagents::chat::Snapshot",
        &["left_running"],
        BACKGROUND_WORK,
    ),
    (
        "cagents::chat::Snapshot",
        &["returned_draft"],
        RETURNED_DRAFTS,
    ),
    (
        "cagents::chat::Snapshot",
        &[
            "next_permission_mode",
            "refused_permission_mode",
            "left_to_do",
            "fork_made",
        ],
        NEXT_PERMISSION_MODE,
    ),
    (
        "cagents::chat::Snapshot",
        &["granted_access"],
        GRANTED_ACCESS,
    ),
    (
        "cagents::agent_execution::directory::Member",
        &["background"],
        BACKGROUND_WORK,
    ),
    ("cagents::work::Session", &["background"], BACKGROUND_WORK),
    (
        "cagents::terminal::ipc::ServerMessage::chat_activity",
        &["background"],
        BACKGROUND_WORK,
    ),
    (
        "cagents::chat::Capabilities",
        &["send_queued_now"],
        SEND_QUEUED_NOW,
    ),
    ("cagents::chat::Capabilities", &["queue_holds"], QUEUE_HOLDS),
    (
        "cagents::chat::Capabilities",
        &["side_questions"],
        SIDE_QUESTIONS,
    ),
    (
        "cagents::chat::Capabilities",
        &["refuses_images"],
        IMAGE_REFUSAL,
    ),
    (
        "cagents::chat::Capabilities",
        &["stops_schedule"],
        OWNED_SCHEDULES,
    ),
    (
        "cagents::chat::schedule::Schedule",
        &["paused"],
        OWNED_SCHEDULES,
    ),
    (
        "cagents::chat::schedule::Schedule",
        &["kept"],
        KEPT_SCHEDULES,
    ),
    (
        "cagents::chat::schedule::ScheduledJob",
        &["missed"],
        KEPT_SCHEDULES,
    ),
    (
        "cagents::chat::schedule::Wakeup",
        &["missed"],
        KEPT_SCHEDULES,
    ),
    ("cagents::work::PullRequest", &["read"], PULL_REQUEST_READS),
    ("cagents::work::Read", &["checks_at_unix_ms"], CHECK_READS),
    (
        "cagents::work::PullRequest",
        &["size", "created_at", "mergeable"],
        WORK_DESCRIPTIONS,
    ),
    (
        "cagents::work::ConversationWorktree",
        &["head_comparison"],
        WORKTREE_HEAD_COMPARISON,
    ),
    (
        "cagents::work::Item",
        &["head_comparison"],
        WORKTREE_HEAD_COMPARISON,
    ),
    (
        "cagents::work::Item",
        &["subject", "summary", "size"],
        WORK_DESCRIPTIONS,
    ),
    (
        "cagents::work::ConversationPullRequests",
        &["issues"],
        CONVERSATION_ISSUES,
    ),
    (
        "cagents::work::ConversationPullRequest",
        &["changed_files"],
        CONVERSATION_PULL_REQUEST_FILES,
    ),
    ("cagents::chat::Field", &["choices_only"], CHOICES_ONLY),
    ("cagents::chat::Request", &["subject"], REQUEST_SUBJECTS),
    (
        "cagents::workspace_model::WorkspaceModel",
        &["project_order"],
        PROJECT_ORDER,
    ),
    (
        "cagents::workspace_model::delta::EditEffects",
        &["project_order"],
        PROJECT_ORDER,
    ),
    (
        "cagents::workspace_model::delta::EditEffects",
        &["chat_transfer_source"],
        RESUMED_PANE_MOVES,
    ),
    (
        "cagents::workspace_model::WorkspaceModel",
        &["browser_agents"],
        BROWSER_AGENTS,
    ),
    (
        "cagents::workspace_model::delta::EditEffects",
        &["browser_agents"],
        BROWSER_AGENTS,
    ),
    (
        "cagents::workspace_model::PaneMove",
        &["opened"],
        RESUMED_PANE_MOVES,
    ),
    (
        "cagents::agent_execution::mailbox::Delivery",
        &["taken"],
        CONVERSATION_TAKING,
    ),
    (
        "cagents::workspace_model::views::View",
        &["chat_pane_successions"],
        RESUMED_PANE_MOVES,
    ),
    (
        "cagents::terminal::snapshot::ScrollSnapshot",
        &["pruned"],
        TERMINAL_PRUNED_ROWS,
    ),
];

/// Fields a later protocol added to a variant of a request's enum, which this
/// daemon decodes an older client's request without: the enum's type name, the
/// variant, its fields, and the protocol that added them. The connection reads
/// such a client's requests in `decoding_from` scope, where each field's
/// decoder reads nothing and takes its default. The wire format proof accepts
/// exactly these.
const REQUEST_FIELDS_DECODED_WITHOUT: &[(&str, &str, &[&str], u16)] = &[
    (
        "cagents::workspace_model::ModelEdit",
        "CreateChannel",
        &["checkout"],
        CHANNEL_CHECKOUT,
    ),
    (
        "cagents::terminal::ipc::ClientRequest",
        "SetTheme",
        &["minimum_contrast"],
        TERMINAL_MINIMUM_CONTRAST,
    ),
];

/// Fields a later protocol added to a struct that this side reads a message
/// from an update source, or a request from an older client, before it
/// without: the struct's type name, the fields, and the protocol that added
/// them. Each is decoded in `decoding_from` scope as that side encoded it,
/// so the frozen lifecycle and older client proofs accept exactly these.
const DECODED_WITHOUT: &[(&str, &[&str], u16)] = &[
    (
        "cagents::workspace_model::views::Pane",
        &["agent_title"],
        AGENT_NAMES,
    ),
    (
        "cagents::terminal::ipc::types::TerminalDescriptor",
        &["lineage"],
        TERMINAL_LINEAGE_PROTOCOL,
    ),
    // `TerminalSpawnOptions` has a serde field alias (`max_scrollback`), so
    // `wire_shape` records its fields by position (`"0"`..`"7"`).
    (
        "cagents::terminal::ipc::types::TerminalSpawnOptions",
        &["7"],
        TERMINAL_MINIMUM_CONTRAST,
    ),
    (
        "cagents::chat::file_change::FileChange",
        &["lines"],
        PATCH_LINE_ORIGIN,
    ),
    (
        "cagents::chat::file_change::FileChangePatch",
        &["lines"],
        PATCH_LINE_ORIGIN,
    ),
    (
        "cagents::chat::file_change::FileChange",
        &["patch_too_large"],
        PATCH_TOO_LARGE,
    ),
    (
        "cagents::chat::file_change::FileChangePatch",
        &["patch_too_large"],
        PATCH_TOO_LARGE,
    ),
    (
        "cagents::chat::file_change::FileChangeSummary",
        &["patch_too_large"],
        PATCH_TOO_LARGE,
    ),
    (
        "cagents::chat::Usage",
        &["compact_limit"],
        USAGE_COMPACT_LIMIT,
    ),
    (
        "cagents::chat::launch::Launch",
        &["draft_model"],
        DRAFT_MODEL_IN_LAUNCH,
    ),
    ("cagents::chat::Snapshot", &["send_now"], SEND_QUEUED_NOW),
    (
        "cagents::chat::Snapshot",
        &["reasoning_observed_at"],
        ACP_REASONING_OBSERVATIONS,
    ),
    ("cagents::chat::Snapshot", &["history"], HISTORY_EXTENTS),
    ("cagents::chat::Snapshot", &["schedule"], SCHEDULES),
    (
        "cagents::agent::Activity",
        &["last_scheduled_at"],
        TERMINAL_SCHEDULED_RUNS,
    ),
    (
        "cagents::chat::Snapshot",
        &["provider_parked"],
        PROVIDER_PARKING,
    ),
    (
        "cagents::chat::Snapshot",
        &["unknown_turn_stopped_by_reader"],
        READER_STOP_ATTRIBUTION,
    ),
    (
        "cagents::chat::Snapshot",
        &["compacting"],
        COMPACTION_STATUS,
    ),
    ("cagents::chat::Snapshot", &["plan_turn"], PLAN_TURN),
    (
        "cagents::workspace_model::views::wire_kind::Kind::Repository",
        &["reveal"],
        FILE_OPENS,
    ),
    (
        "cagents::chat::ItemContent::Image",
        &["steered"],
        IMAGE_STEERS,
    ),
    (
        "cagents::chat::Snapshot",
        &["left_running"],
        BACKGROUND_WORK,
    ),
    (
        "cagents::chat::Snapshot",
        &["returned_draft"],
        RETURNED_DRAFTS,
    ),
    (
        "cagents::chat::Snapshot",
        &[
            "next_permission_mode",
            "refused_permission_mode",
            "left_to_do",
            "fork_made",
        ],
        NEXT_PERMISSION_MODE,
    ),
    (
        "cagents::chat::Snapshot",
        &["granted_access"],
        GRANTED_ACCESS,
    ),
    (
        "cagents::agent_execution::directory::Member",
        &["background"],
        BACKGROUND_WORK,
    ),
    ("cagents::work::Session", &["background"], BACKGROUND_WORK),
    (
        "cagents::terminal::ipc::ServerMessage::chat_activity",
        &["background"],
        BACKGROUND_WORK,
    ),
    (
        "cagents::chat::Capabilities",
        &["send_queued_now"],
        SEND_QUEUED_NOW,
    ),
    ("cagents::chat::Capabilities", &["queue_holds"], QUEUE_HOLDS),
    (
        "cagents::chat::Capabilities",
        &["side_questions"],
        SIDE_QUESTIONS,
    ),
    (
        "cagents::chat::Capabilities",
        &["refuses_images"],
        IMAGE_REFUSAL,
    ),
    (
        "cagents::chat::Capabilities",
        &["stops_schedule"],
        OWNED_SCHEDULES,
    ),
    (
        "cagents::chat::schedule::Schedule",
        &["paused"],
        OWNED_SCHEDULES,
    ),
    (
        "cagents::chat::schedule::Schedule",
        &["kept"],
        KEPT_SCHEDULES,
    ),
    (
        "cagents::chat::schedule::ScheduledJob",
        &["missed"],
        KEPT_SCHEDULES,
    ),
    (
        "cagents::chat::schedule::Wakeup",
        &["missed"],
        KEPT_SCHEDULES,
    ),
    ("cagents::chat::Field", &["choices_only"], CHOICES_ONLY),
    ("cagents::chat::Request", &["subject"], REQUEST_SUBJECTS),
    (
        "cagents::terminal::snapshot::ScrollSnapshot",
        &["pruned"],
        TERMINAL_PRUNED_ROWS,
    ),
];

/// Variants a later protocol appended that a client from before it is sent as
/// a variant it knows: the enum's type name, the variant, and the protocol that
/// added it. The wire format proof accepts exactly these.
const RESTATED_VARIANTS: &[(&str, &str, u16)] = &[
    (
        "cagents::automations::Trigger",
        "permission_prompts",
        AUTOMATION_TRIGGERS,
    ),
    (
        "cagents::automations::Trigger",
        "pull_request_merged",
        AUTOMATION_MERGES,
    ),
    (
        "cagents::automations::Trigger",
        "candidate_steward",
        AUTOMATION_STEWARD,
    ),
    (
        "cagents::automations::Trigger",
        "steward_queue",
        STEWARD_QUEUE,
    ),
    ("cagents::model::ChannelTitleSource", "Agent", AGENT_NAMES),
    (
        "cagents::terminal::ipc::WireTerminalEvent",
        "clipboard_error",
        TERMINAL_COPY_ERRORS,
    ),
    (
        "cagents::terminal::ipc::lifecycle::TerminalCloseResult",
        "Unconfirmed",
        UNCONFIRMED_TERMINAL_CLEANUP,
    ),
    (
        "cagents::agent_execution::Origin",
        "Browser",
        crate::agent_execution::BROWSER_ORIGIN_PROTOCOL,
    ),
    ("cagents::chat::ToolStatus", "Waiting", WAITING_TOOL_STATUS),
    ("cagents::chat::ToolStatus", "Ended", ENDED_TOOL_STATUS),
    ("cagents::chat::Phase", "Steer", READER_STEERS),
    (
        "cagents::chat::QueueDelivery",
        "WithAgent",
        QUEUE_WITH_AGENT,
    ),
    (
        "cagents::work::TranscriptCoverage",
        "empty",
        cagents_repository::peer_encoding::EMPTY_CONVERSATION_REFERENCES,
    ),
    (
        "cagents::agent_execution::mailbox::Reach",
        "Hooked",
        TERMINAL_HOOKS,
    ),
    ("cagents::agent::ActivityState", "Approval", WAIT_KINDS),
    ("cagents::agent::ActivityState", "Question", WAIT_KINDS),
    ("cagents::chat::RequestKind", "Plan", PLAN_REQUESTS),
    ("cagents::agent::ActivityState", "Plan", PLAN_WAITS),
    (
        "cagents::agent::ActivityState",
        "Background",
        BACKGROUND_WORK,
    ),
    (
        "cagents::agent::ActivityState",
        "LeftRunning",
        BACKGROUND_WORK,
    ),
    (
        "cagents::agent::ActivityState",
        "Scheduled",
        BACKGROUND_WORK,
    ),
    ("cagents::notifications::RequestType", "Plan", PLAN_WAITS),
    (
        "cagents::terminal::ipc::ProtocolErrorCode",
        "store_busy",
        STORE_BUSY_ERROR,
    ),
    (
        "cagents::terminal::ipc::ProtocolErrorCode",
        "not_admitted",
        NOT_ADMITTED_ERROR,
    ),
    (
        "cagents::terminal::ipc::ProtocolErrorCode",
        "daemon_busy",
        TYPED_REFUSALS,
    ),
    (
        "cagents::terminal::ipc::ProtocolErrorCode",
        "account_registry_busy",
        TYPED_REFUSALS,
    ),
    (
        "cagents::terminal::ipc::ProtocolErrorCode",
        "account_lifecycle_busy",
        TYPED_REFUSALS,
    ),
    (
        "cagents::terminal::ipc::ProtocolErrorCode",
        "startup_recovery_held",
        TYPED_REFUSALS,
    ),
    (
        "cagents::terminal::ipc::ProtocolErrorCode",
        "update_restart_stopped",
        TYPED_REFUSALS,
    ),
    (
        "cagents::terminal::ipc::ProtocolErrorCode",
        "unproven_chat_owner",
        TYPED_REFUSALS,
    ),
    (
        "cagents::terminal::ipc::ProtocolErrorCode",
        "terminal_input_worker_closed",
        TYPED_REFUSALS,
    ),
    (
        "cagents::terminal::ipc::ProtocolErrorCode",
        "terminal_output_completed",
        TYPED_REFUSALS,
    ),
    (
        "cagents::terminal::ipc::ProtocolErrorCode",
        "terminal_close_source_conflict",
        TYPED_REFUSALS,
    ),
    (
        "cagents::terminal::ipc::ProtocolErrorCode",
        "terminal_close_source_absent",
        TYPED_REFUSALS,
    ),
    (
        "cagents::terminal::ipc::ProtocolErrorCode",
        "daemon_shutdown_committed",
        TYPED_REFUSALS,
    ),
    (
        "cagents::terminal::ipc::ProtocolErrorCode",
        "account_switch_source_closed",
        ACCOUNT_SWITCH_SOURCE_CLOSED,
    ),
    (
        "cagents::terminal::ipc::ProtocolErrorCode",
        "terminal_handoff_source_closed",
        TERMINAL_HANDOFF_SOURCE_CLOSED,
    ),
    (
        "cagents::terminal::ipc::ProtocolErrorCode",
        "managed_account_removed",
        MANAGED_ACCOUNT_REMOVED,
    ),
    (
        "cagents::terminal::ipc::ProtocolErrorCode",
        "untraceable_chat_owner",
        UNTRACEABLE_CHAT_OWNER,
    ),
];

/// Variants a later protocol appended that a client from before it is never
/// sent: the enum's type name, the variant, and the protocol that added it.
/// An optional value naming one reaches the client as absent and a list or
/// map without the entry (see `crate::agent::for_older`), such as a terminal's
/// agent activity or one of the chats in a listing; a reply naming one
/// anywhere else is refused and a notification withheld, since nothing the
/// client knows could stand for it. The wire format proof accepts exactly
/// these.
///
/// An update source is never sent one either: the update sends a source back
/// only the conversations and terminals that source listed, which name
/// providers it knows.
const WITHHELD_VARIANTS: &[(&str, &str, u16)] = &[
    (
        "cagents::agent::Provider",
        "Antigravity",
        ANTIGRAVITY_AND_MUSE,
    ),
    ("cagents::agent::Provider", "Muse", ANTIGRAVITY_AND_MUSE),
    ("cagents::agent::Provider", "OpenCode", OPENCODE),
    ("cagents::agent::Provider", "Vibe", MISTRAL_VIBE),
    (
        "cagents::notifications::Kind",
        "NotResumed",
        NOT_RESUMED_NOTICES,
    ),
    (
        "cagents::notifications::Kind",
        "MergedWorktree",
        MERGED_WORKTREE_NOTICES,
    ),
    (
        "cagents::notifications::Target",
        "MergedWorktree",
        MERGED_WORKTREE_NOTICES,
    ),
    (
        "cagents::terminal::ipc::WireTerminalEvent",
        "clipboard_write",
        TERMINAL_CLIPBOARD_WRITES,
    ),
];

/// Looks for the fixtures above the package under test, which may be another
/// one. `env!` would put the checkout's path in the library, and offload slots
/// share only libraries that don't name theirs.
fn fixture(protocol: u16) -> PathBuf {
    let package = std::env::var_os("CARGO_MANIFEST_DIR").map_or_else(
        || std::env::current_dir().unwrap_or_else(|error| panic!("current directory: {error}")),
        PathBuf::from,
    );
    let fixtures = "tests/fixtures/wire-formats";
    package
        .ancestors()
        .map(|directory| directory.join(fixtures))
        .find(|path| path.is_dir())
        .unwrap_or_else(|| panic!("no {fixtures} at or above {}", package.display()))
        .join(format!("{protocol}.json"))
}

/// The recorded layout of `protocol`. This crate's own tests prove the current
/// protocol's recording equal to what its types decode, type names included.
pub fn recorded(protocol: u16) -> Shapes {
    let path = fixture(protocol);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// Which side encodes a position.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Direction {
    /// The older side encodes; this side may have appended enum variants.
    Request,
    /// This side encodes; both sides must agree exactly.
    Reply,
}

/// Compares positions by shape, field and variant names. Container names are
/// not compared: postcard never encodes them, and types move between modules.
struct Comparison<'a> {
    older: &'a Shapes,
    current: &'a Shapes,
    /// Enums whose later variants the connection withholds, by short name
    /// (`ServerMessage`) or full path (`cagents::work::Response`), with the
    /// older client's variant count.
    gated: Vec<(&'static str, usize)>,
    /// Variants of the named enum that the connection refuses, so their
    /// contents need not match. Their positions still must.
    refused: Vec<(&'static str, &'static [&'static str])>,
    /// Appended variants of the named enum that the older client is sent as
    /// one it knows, and added fields of the named struct it is sent without.
    restated: Vec<(&'static str, &'static str)>,
    /// Fields of the named struct in `older` that the other side decodes a
    /// message without, because it decodes in that side's protocol.
    decoded_without: Vec<(&'static str, &'static str)>,
    /// Fields of the named enum's variant that this side decodes the older
    /// client's request without, as (enum, variant, field).
    requests_decoded_without: Vec<(&'static str, &'static str, &'static str)>,
    /// Fields of the named struct that no request between the two sides
    /// carries, because the newer side reads an older client's requests, and
    /// writes its own to an older daemon, in that side's protocol (see
    /// `decoding_from` and `encoding_for`).
    request_without: Vec<(&'static str, &'static str)>,
    /// When present, only these outer variants belong to the proven contract.
    /// Nested enums remain unrestricted and must agree in full.
    selected: Vec<(&'static str, Vec<&'static str>)>,
    visited: BTreeSet<(Direction, String, String)>,
    differences: Vec<String>,
}

fn short(name: &str) -> &str {
    name.rsplit("::").next().unwrap_or(name)
}

impl Comparison<'_> {
    fn differ(&mut self, path: &str, what: String) {
        self.differences.push(format!("{path}: {what}"));
    }

    fn container(&mut self, direction: Direction, older: &str, current: &str, path: &str) {
        if !self
            .visited
            .insert((direction, older.to_owned(), current.to_owned()))
        {
            return;
        }
        let (Some(old), Some(new)) = (
            self.older.containers.get(older),
            self.current.containers.get(current),
        ) else {
            return self.differ(path, format!("{older} or {current} was not recorded"));
        };
        match (old, new) {
            (Container::UnitStruct, Container::UnitStruct) => {}
            (Container::Newtype(old), Container::Newtype(new)) => {
                self.shape(direction, old, new, path);
            }
            (Container::TupleStruct(old), Container::TupleStruct(new)) => {
                self.shapes(direction, old, new, path);
            }
            (Container::Struct(old), Container::Struct(new)) => {
                self.struct_fields(direction, (older, old), (current, new), path);
            }
            (Container::Enum(old), Container::Enum(new)) => {
                let gate = self
                    .gated
                    .iter()
                    .find(|(name, _)| *name == short(current) || *name == current)
                    .map(|(_, count)| *count);
                if let Some(count) = gate
                    && old.len() != count
                {
                    self.differ(path, format!("the older client has {} variants", old.len()));
                }
                let selected = self
                    .selected
                    .iter()
                    .find(|(name, _)| *name == short(current) || *name == current)
                    .map(|(_, variants)| variants.clone());
                if let Some(selected) = &selected {
                    for name in selected {
                        if !old.iter().any(|(variant, _)| variant == name)
                            || !new.iter().any(|(variant, _)| variant == name)
                        {
                            self.differ(path, format!("required variant {name} was not recorded"));
                        }
                    }
                }
                for (index, (name, fields)) in old.iter().enumerate() {
                    if selected
                        .as_ref()
                        .is_some_and(|variants| !variants.contains(&name.as_str()))
                    {
                        continue;
                    }
                    let path = format!("{path}::{name}");
                    let Some((next, next_fields)) = new.get(index) else {
                        // Compared the other way round, an appended variant
                        // the daemon restates is one that side never sends.
                        if !self.restated.contains(&(current, name.as_str())) {
                            self.differ(&path, "variant removed".into());
                        }
                        continue;
                    };
                    if name != next {
                        self.differ(&path, format!("variant {index} is now {next}"));
                    }
                    if self.refused.iter().any(|(enum_name, variants)| {
                        *enum_name == current && variants.contains(&name.as_str())
                    }) {
                        continue;
                    }
                    match (fields, next_fields) {
                        (Some(Fields::Struct(old)), Some(Fields::Struct(new))) => {
                            // A field this side decodes the older client's
                            // request without is one that client never sends.
                            let new: Vec<_> = new
                                .iter()
                                .filter(|(field, _)| {
                                    direction == Direction::Reply
                                        || !self.requests_decoded_without.contains(&(
                                            current,
                                            name.as_str(),
                                            field.as_str(),
                                        ))
                                })
                                .cloned()
                                .collect();
                            // Otherwise a struct variant's fields are listed
                            // as those of a struct named `Enum::Variant`.
                            self.struct_fields(
                                direction,
                                (&format!("{older}::{name}"), old),
                                (&format!("{current}::{next}"), &new),
                                &path,
                            );
                        }
                        (Some(old), Some(new)) => self.fields(direction, old, new, &path),
                        _ => self.differ(&path, "variant was not traced".into()),
                    }
                }
                let appended = new
                    .iter()
                    .skip(old.len())
                    .any(|(name, _)| !self.restated.contains(&(current, name.as_str())));
                if appended && direction == Direction::Reply && gate.is_none() && selected.is_none()
                {
                    self.differ(
                        path,
                        "appended variants the older client cannot decode".into(),
                    );
                }
            }
            _ => self.differ(path, "container kind changed".into()),
        }
    }

    /// Compares the fields of the struct, or struct variant, named `older`
    /// with those of `current`, less those one side is sent or decodes
    /// without.
    fn struct_fields(
        &mut self,
        direction: Direction,
        (older, old): (&str, &[(String, Shape)]),
        (current, new): (&str, &[(String, Shape)]),
        path: &str,
    ) {
        let listed = |list: &[(&str, &str)], container: &str, field: &str| {
            list.iter()
                .any(|(listed, name)| *listed == container && *name == field)
        };
        // A field the daemon omits for this client is one it never receives.
        // A request has to carry every field its reader reads it with, in the
        // older side's protocol.
        let new: Vec<_> = new
            .iter()
            .filter(|(name, _)| match direction {
                Direction::Request => !listed(&self.request_without, current, name),
                Direction::Reply => !listed(&self.restated, current, name),
            })
            .cloned()
            .collect();
        // A field an update source never sent is one this side decodes its
        // message without (see `decoding_from`).
        let old: Vec<_> = old
            .iter()
            .filter(|(name, _)| match direction {
                Direction::Request => !listed(&self.request_without, older, name),
                Direction::Reply => !listed(&self.decoded_without, older, name),
            })
            .cloned()
            .collect();
        self.named(direction, &old, &new, path);
    }

    fn fields(&mut self, direction: Direction, old: &Fields, new: &Fields, path: &str) {
        match (old, new) {
            (Fields::Unit, Fields::Unit) => {}
            (Fields::Newtype(old), Fields::Newtype(new)) => self.shape(direction, old, new, path),
            (Fields::Tuple(old), Fields::Tuple(new)) => self.shapes(direction, old, new, path),
            (Fields::Struct(old), Fields::Struct(new)) => self.named(direction, old, new, path),
            _ => self.differ(path, "variant kind changed".into()),
        }
    }

    fn named(
        &mut self,
        direction: Direction,
        old: &[(String, Shape)],
        new: &[(String, Shape)],
        path: &str,
    ) {
        if old.len() != new.len() {
            return self.differ(path, format!("{} fields, now {}", old.len(), new.len()));
        }
        for ((name, old), (next, new)) in old.iter().zip(new) {
            let path = format!("{path}.{name}");
            if name != next {
                self.differ(&path, format!("field is now {next}"));
            }
            self.shape(direction, old, new, &path);
        }
    }

    fn shapes(&mut self, direction: Direction, old: &[Shape], new: &[Shape], path: &str) {
        if old.len() != new.len() {
            return self.differ(path, format!("{} elements, now {}", old.len(), new.len()));
        }
        for (index, (old, new)) in old.iter().zip(new).enumerate() {
            self.shape(direction, old, new, &format!("{path}.{index}"));
        }
    }

    fn shape(&mut self, direction: Direction, old: &Shape, new: &Shape, path: &str) {
        match (old, new) {
            (Shape::Container(old), Shape::Container(new)) => {
                self.container(direction, old, new, path);
            }
            (Shape::Option(old), Shape::Option(new)) | (Shape::Seq(old), Shape::Seq(new)) => {
                self.shape(direction, old, new, path);
            }
            (Shape::Map(old_key, old_value), Shape::Map(new_key, new_value)) => {
                self.shape(direction, old_key, new_key, &format!("{path}[key]"));
                self.shape(direction, old_value, new_value, &format!("{path}[value]"));
            }
            (Shape::Tuple(old), Shape::Tuple(new)) => self.shapes(direction, old, new, path),
            (Shape::Unknown, _) | (_, Shape::Unknown) => {
                self.differ(path, "not traced".into());
            }
            (old, new) if old == new => {}
            (old, new) => self.differ(path, format!("{old:?} is now {new:?}")),
        }
    }
}

fn differences(
    older: &Shapes,
    current: &Shapes,
    gated: Vec<(&'static str, usize)>,
    refused: Vec<(&'static str, &'static [&'static str])>,
    restated: Vec<(&'static str, &'static str)>,
    requests_decoded_without: Vec<(&'static str, &'static str, &'static str)>,
    request_without: Vec<(&'static str, &'static str)>,
) -> Vec<String> {
    let mut comparison = Comparison {
        older,
        current,
        gated,
        refused,
        restated,
        decoded_without: Vec::new(),
        requests_decoded_without,
        request_without,
        selected: Vec::new(),
        visited: BTreeSet::new(),
        differences: Vec::new(),
    };
    comparison.shape(
        Direction::Request,
        &older.client,
        &current.client,
        "ClientEnvelope",
    );
    comparison.shape(
        Direction::Reply,
        &older.server,
        &current.server,
        "ServerEnvelope",
    );
    comparison.differences
}

pub fn variant_count(shapes: &Shapes, name: &str) -> u32 {
    let mut enums = shapes
        .containers
        .iter()
        .filter(|(key, _)| short(key) == name || key.as_str() == name)
        .filter_map(|(_, container)| match container {
            Container::Enum(variants) => Some(variants.len() as u32),
            _ => None,
        });
    let count = enums
        .next()
        .unwrap_or_else(|| panic!("{name} was not recorded"));
    assert!(enums.next().is_none(), "more than one {name} was recorded");
    count
}

/// Compare the subset an older CLI exchanges after the daemon applies its admission policy.
pub fn older_client_differences(
    older: &Shapes,
    current: &Shapes,
    protocol: u16,
    gated: Vec<(&'static str, usize)>,
    refused: Vec<(&'static str, &'static [&'static str])>,
) -> Vec<String> {
    differences(
        older,
        current,
        gated,
        refused,
        restated_for(protocol),
        requests_decoded_for(protocol),
        decoded_for(protocol),
    )
}

/// Appended variants a client of `protocol` is sent as ones it knows or never
/// sent, and added fields it is sent without, as (container, variant or
/// field).
fn restated_for(protocol: u16) -> Vec<(&'static str, &'static str)> {
    RESTATED_VARIANTS
        .iter()
        .chain(WITHHELD_VARIANTS)
        .filter(|(.., since)| protocol < *since)
        .map(|(container, variant, _)| (*container, *variant))
        .chain(
            OMITTED_FIELDS
                .iter()
                .filter(|(.., since)| protocol < *since)
                .flat_map(|(container, fields, _)| {
                    fields.iter().map(move |field| (*container, *field))
                }),
        )
        .collect()
}

/// Fields of request variants this daemon decodes a client of `protocol`
/// without, as (enum, variant, field).
fn requests_decoded_for(protocol: u16) -> Vec<(&'static str, &'static str, &'static str)> {
    REQUEST_FIELDS_DECODED_WITHOUT
        .iter()
        .filter(|(.., since)| protocol < *since)
        .flat_map(|(container, variant, fields, _)| {
            fields
                .iter()
                .map(move |field| (*container, *variant, *field))
        })
        .collect()
}

/// The fields this side decodes a source of `protocol`'s messages without.
fn decoded_for(protocol: u16) -> Vec<(&'static str, &'static str)> {
    DECODED_WITHOUT
        .iter()
        .filter(|(.., since)| protocol < *since)
        .flat_map(|(container, fields, _)| fields.iter().map(move |field| (*container, *field)))
        .collect()
}
