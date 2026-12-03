//! The recorded postcard wire format of each protocol, and the proof that an
//! older client this daemon serves reads and writes it as this one does.
//!
//! `tests/fixtures/wire-formats/<protocol>.json` holds the shape of every type
//! reachable from the client and server envelopes, as [`Shapes::trace`] finds
//! it. After a protocol bump, record the new protocol by running
//! `this_protocols_wire_format_is_recorded` with `CAGENTS_RECORD_WIRE_FORMAT=1`,
//! and keep the older files. Protocol 128 was recorded by running this
//! tracer in a 0.1.3+local.c68275e94 checkout.

use std::{collections::BTreeSet, path::PathBuf};

use super::{
    wire_shape::{Container, Fields, Shape, Shapes},
    *,
};
use crate::terminal_ipc::{
    ACP_REASONING_OBSERVATIONS, ANTIGRAVITY_AND_MUSE, BROWSER_AGENTS, CHANNEL_CHECKOUT,
    CHOICES_ONLY, CONVERSATION_TAKING, ClientEnvelope, DRAFT_MODEL_IN_LAUNCH, ENDED_TOOL_STATUS,
    HISTORY_EXTENTS, NOT_RESUMED_NOTICES, PATCH_LINE_ORIGIN, PLAN_AND_RESET_READINGS,
    PLAN_REQUESTS, PLAN_WAITS, PROJECT_ORDER, PULL_REQUEST_READS, QUEUE_HOLDS, RESUMED_PANE_MOVES,
    SEND_QUEUED_NOW, SIDE_QUESTIONS, ServerEnvelope, TERMINAL_LINEAGE_PROTOCOL,
    USAGE_COMPACT_LIMIT, WAIT_KINDS, WAITING_TOOL_STATUS, decoding_from,
    wire_test_support::{
        ACCOUNT_SWITCH_SOURCE_CLOSED, NOT_ADMITTED_ERROR, STORE_BUSY_ERROR,
        TERMINAL_HANDOFF_SOURCE_CLOSED, TYPED_REFUSALS,
    },
};

const RECORD: &str = "CAGENTS_RECORD_WIRE_FORMAT";

/// Fields a later protocol added to a struct, which a client from before it is
/// sent without, as is a request to a daemon from before it: the struct's type
/// name, the fields, and the protocol that added them. The wire format proofs
/// accept exactly these.
const OMITTED_FIELDS: &[(&str, &[&str], u16)] = &[
    (
        "cagents::terminal::ipc::TerminalDescriptor",
        &["lineage"],
        TERMINAL_LINEAGE_PROTOCOL,
    ),
    (
        "cagents::account::info::UsageReading",
        &["resets", "plan_display_name", "rate_limit_tier"],
        PLAN_AND_RESET_READINGS,
    ),
    ("cagents::chat::FileChange", &["lines"], PATCH_LINE_ORIGIN),
    (
        "cagents::chat::FileChangePatch",
        &["lines"],
        PATCH_LINE_ORIGIN,
    ),
    (
        "cagents::workspace_model::ModelChannel",
        &["checkout"],
        CHANNEL_CHECKOUT,
    ),
    (
        "cagents::chat::Usage",
        &["compact_limit"],
        USAGE_COMPACT_LIMIT,
    ),
    (
        "cagents::chat::Launch",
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
    ("cagents::work::PullRequest", &["read"], PULL_REQUEST_READS),
    ("cagents::chat::Field", &["choices_only"], CHOICES_ONLY),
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
];

/// Fields a later protocol added to a variant of a request's enum, which this
/// daemon decodes an older client's request without: the enum's type name, the
/// variant, its fields, and the protocol that added them. The connection reads
/// such a client's requests in `decoding_from` scope, where each field's
/// decoder reads nothing and takes its default. The wire format proof accepts
/// exactly these.
const REQUEST_FIELDS_DECODED_WITHOUT: &[(&str, &str, &[&str], u16)] = &[(
    "cagents::workspace_model::ModelEdit",
    "CreateChannel",
    &["checkout"],
    CHANNEL_CHECKOUT,
)];

/// Fields a later protocol added to a struct that this side reads a message
/// from an update source, or a request from an older client, before it
/// without: the struct's type name, the fields, and the protocol that added
/// them. Each is decoded in `decoding_from` scope as that side encoded it,
/// so the frozen lifecycle and older client proofs accept exactly these.
const DECODED_WITHOUT: &[(&str, &[&str], u16)] = &[
    (
        "cagents::terminal::ipc::TerminalDescriptor",
        &["lineage"],
        TERMINAL_LINEAGE_PROTOCOL,
    ),
    ("cagents::chat::FileChange", &["lines"], PATCH_LINE_ORIGIN),
    (
        "cagents::chat::FileChangePatch",
        &["lines"],
        PATCH_LINE_ORIGIN,
    ),
    (
        "cagents::chat::Usage",
        &["compact_limit"],
        USAGE_COMPACT_LIMIT,
    ),
    (
        "cagents::chat::Launch",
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
    ("cagents::chat::Field", &["choices_only"], CHOICES_ONLY),
];

/// Variants a later protocol appended that a client from before it is sent as
/// a variant it knows: the enum's type name, the variant, and the protocol that
/// added it. The wire format proof accepts exactly these.
const RESTATED_VARIANTS: &[(&str, &str, u16)] = &[
    ("cagents::chat::ToolStatus", "Waiting", WAITING_TOOL_STATUS),
    ("cagents::chat::ToolStatus", "Ended", ENDED_TOOL_STATUS),
    ("cagents::agent::ActivityState", "Approval", WAIT_KINDS),
    ("cagents::agent::ActivityState", "Question", WAIT_KINDS),
    ("cagents::chat::RequestKind", "Plan", PLAN_REQUESTS),
    ("cagents::agent::ActivityState", "Plan", PLAN_WAITS),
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
];

/// Variants a later protocol appended that a client from before it is never
/// sent: the enum's type name, the variant, and the protocol that added it.
/// An optional value naming one reaches the client as absent (see
/// `crate::agent::absent_where_unknown`), such as a terminal's agent activity;
/// a reply naming one anywhere else is refused and a notification withheld,
/// since nothing the client knows could stand for it. The wire format proof
/// accepts exactly these.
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
    (
        "cagents::notifications::Kind",
        "NotResumed",
        NOT_RESUMED_NOTICES,
    ),
];

/// By full name, because other enums are also called `Response`.
const WORK_RESPONSE: &str = "cagents::work::Response";
const AGENT_REPLY: &str = "cagents::agent_execution::Reply";
const DEVICE_REPLY: &str = "cagents::device_service::Reply";
const AUTOMATION_RESPONSE: &str = "cagents::automations::Response";
const SERVER_MESSAGE: &str = "cagents::terminal::ipc::ServerMessage";

/// Channel work, which protocol 185 retired. Its variants keep their
/// positions without their payloads: the daemon refuses the request, refuses
/// the edit, and never sends the response, so no older client relies on what
/// they carried.
const RETIRED_CHANNEL_WORK: [(&str, &[&str]); 3] = [
    ("cagents::terminal::ipc::ClientRequest", &["ChannelWork"]),
    ("cagents::terminal::ipc::ServerResponse", &["channel_work"]),
    (
        "cagents::workspace_model::ModelEdit",
        &["ChannelWorkChanged"],
    ),
];

#[test]
fn workspace_delta_requests_and_receipts_round_trip_as_framed_messages() {
    use crate::{
        model::{CardId, ChannelId, HostSessionProof},
        terminal_ipc::{read_frame, write_frame},
        workspace_model::{
            ModelEdit,
            delta::{EditEffects, EditReceipt, ViewRevision},
            views::{Change, Scope},
        },
    };

    let scope = Scope::Channel(ChannelId::new());
    let closed = CardId::new();
    let edit = ModelEdit::ChangeView {
        scope: scope.clone(),
        expected_revision: 7,
        operation: uuid::Uuid::new_v4(),
        change: Change::Remove { id: closed },
    };
    let proof = HostSessionProof {
        host_session_id: "workspace-wire".into(),
        boot_id: "boot".into(),
        host_incarnation: "incarnation".into(),
    };
    for request in [
        ClientRequest::ReadWorkspaceMetadata {
            query: crate::workspace_model::metadata::Query::Identity,
        },
        ClientRequest::ReadWorkspaceMetadata {
            query: crate::workspace_model::metadata::Query::Projects,
        },
        ClientRequest::ReadWorkspaceMetadata {
            query: crate::workspace_model::metadata::Query::Agents,
        },
        ClientRequest::ReadWorkspaceMetadata {
            query: crate::workspace_model::metadata::Query::AgentLabels,
        },
        ClientRequest::ReadWorkspaceSnapshot,
        ClientRequest::ReadWorkspaceView {
            scope: scope.clone(),
        },
        ClientRequest::ApplyWorkspaceEdit { edit },
    ] {
        let mut frame = Vec::new();
        write_frame(
            &mut frame,
            &ClientEnvelope {
                version: PROTOCOL_VERSION,
                request_id: 41,
                proof: Some(proof.clone()),
                request: request.clone(),
            },
        )
        .unwrap();
        let decoded: ClientEnvelope = read_frame(&mut frame.as_slice()).unwrap().unwrap();
        assert_eq!(decoded.request, request);
        assert_eq!(decoded.request_id, 41);
        assert_eq!(decoded.version, PROTOCOL_VERSION);
        assert_eq!(decoded.proof, Some(proof.clone()));
    }

    use crate::workspace_model::metadata::Reply;
    let identity = uuid::Uuid::new_v4();
    for metadata in [
        Reply::Identity(identity),
        Reply::Projects {
            identity,
            projects: vec![],
        },
        Reply::Agents {
            identity,
            agents: vec![],
        },
        Reply::AgentLabels {
            identity,
            labels: vec![(
                crate::model::AgentId::new(),
                "reviewer · Review the one-row cards".into(),
            )],
        },
    ] {
        let mut frame = Vec::new();
        write_frame(
            &mut frame,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(41),
                proof: proof.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::WorkspaceMetadata(metadata.clone()),
                },
            },
        )
        .unwrap();
        let decoded: ServerEnvelope = read_frame(&mut frame.as_slice()).unwrap().unwrap();
        assert_eq!(decoded.proof, proof);
        assert_eq!(decoded.request_id, Some(41));
        let ServerMessage::Response {
            response: ServerResponse::WorkspaceMetadata(decoded),
        } = decoded.message
        else {
            panic!("metadata response")
        };
        assert_eq!(decoded, metadata);
    }

    let receipt = EditReceipt {
        identity: uuid::Uuid::new_v4(),
        sequence: 12,
        effects: EditEffects {
            views: vec![ViewRevision {
                scope,
                before: Some(7),
                after: Some(12),
            }],
            closed: vec![closed],
            ..Default::default()
        },
    };
    let mut frame = Vec::new();
    write_frame(
        &mut frame,
        &ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(41),
            proof,
            message: ServerMessage::Response {
                response: ServerResponse::WorkspaceEdit(receipt.clone()),
            },
        },
    )
    .unwrap();
    let decoded: ServerEnvelope = read_frame(&mut frame.as_slice()).unwrap().unwrap();
    assert_eq!(decoded.version, PROTOCOL_VERSION);
    assert_eq!(decoded.request_id, Some(41));
    let ServerMessage::Response {
        response: ServerResponse::WorkspaceEdit(decoded),
    } = decoded.message
    else {
        panic!("a correlated workspace delta receipt was expected");
    };
    assert_eq!(decoded, receipt);
}

fn fixture(protocol: u16) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/wire-formats")
        .join(format!("{protocol}.json"))
}

fn recorded(protocol: u16) -> Shapes {
    let path = fixture(protocol);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn traced() -> Shapes {
    Shapes::trace::<ClientEnvelope, ServerEnvelope>().unwrap_or_else(|error| panic!("{error}"))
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
                // A field the daemon omits for this client is one it never
                // receives. A request has to carry every field its reader
                // reads it with, in the older side's protocol.
                let new: Vec<_> = new
                    .iter()
                    .filter(|(name, _)| match direction {
                        Direction::Request => {
                            !self.request_without.contains(&(current, name.as_str()))
                        }
                        Direction::Reply => !self.restated.contains(&(current, name.as_str())),
                    })
                    .cloned()
                    .collect();
                // A field an update source never sent is one this side
                // decodes its message without (see `decoding_from`).
                let old: Vec<_> = old
                    .iter()
                    .filter(|(name, _)| match direction {
                        Direction::Request => {
                            !self.request_without.contains(&(older, name.as_str()))
                        }
                        Direction::Reply => !self.decoded_without.contains(&(older, name.as_str())),
                    })
                    .cloned()
                    .collect();
                self.named(direction, &old, &new, path);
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
                        (Some(old), Some(Fields::Struct(new)))
                            if direction == Direction::Request =>
                        {
                            // A field this side decodes the older client's
                            // request without is one that client never sends.
                            let new = Fields::Struct(
                                new.iter()
                                    .filter(|(field, _)| {
                                        !self.requests_decoded_without.contains(&(
                                            current,
                                            name.as_str(),
                                            field.as_str(),
                                        ))
                                    })
                                    .cloned()
                                    .collect(),
                            );
                            self.fields(direction, old, &new, &path);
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

fn variant_count(shapes: &Shapes, name: &str) -> u32 {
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

#[test]
fn this_protocols_wire_format_is_recorded() {
    let current = traced();
    if std::env::var_os(RECORD).is_some() {
        // Written to the checkout the test ran in; scripts/cargo-gate brings
        // it back from a build host's copy. Printed as well, for a runner
        // that does not.
        let path = fixture(PROTOCOL_VERSION);
        let text = serde_json::to_string_pretty(&current).unwrap() + "\n";
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &text).unwrap();
        println!("{RECORD} {}\n{text}{RECORD} end", path.display());
        return;
    }
    let recorded = recorded(PROTOCOL_VERSION);
    let mut changed = differences(
        &recorded,
        &current,
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
    );
    changed.extend(differences(
        &current,
        &recorded,
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
    ));
    assert!(
        changed.is_empty(),
        "the wire format differs from protocol {PROTOCOL_VERSION}'s recording. Postcard is \
         positional, so bump PROTOCOL_VERSION, record the new protocol with {RECORD}=1, and \
         prove or retire each OlderClient:\n{}",
        changed.join("\n")
    );
}

#[test]
fn every_older_client_is_proven_against_its_recorded_format() {
    let current = traced();
    for client in OLDER_CLIENTS {
        assert_eq!(
            client.proven_at, PROTOCOL_VERSION,
            "protocol {} clients were proven compatible with protocol {}, not {PROTOCOL_VERSION}. \
             After a bump, check that its requests still mean what they did, then update \
             `proven_at`, or remove it from OLDER_CLIENTS.",
            client.protocol, client.proven_at
        );
        let older = recorded(client.protocol);
        assert_eq!(
            (
                client.client_requests,
                client.server_messages,
                client.server_responses,
                client.work_responses,
                client.agent_replies,
                client.device_replies
            ),
            (
                variant_count(&older, "ClientRequest"),
                variant_count(&older, "ServerMessage"),
                variant_count(&older, "ServerResponse"),
                variant_count(&older, WORK_RESPONSE),
                variant_count(&older, AGENT_REPLY),
                variant_count(&older, DEVICE_REPLY),
            ),
            "protocol {}'s variant counts",
            client.protocol
        );
        let differences = differences(
            &older,
            &current,
            vec![
                ("ServerMessage", client.server_messages as usize),
                ("ServerResponse", client.server_responses as usize),
                (WORK_RESPONSE, client.work_responses as usize),
                (AGENT_REPLY, client.agent_replies as usize),
                (DEVICE_REPLY, client.device_replies as usize),
            ],
            RETIRED_CHANNEL_WORK
                .into_iter()
                .map(Some)
                .chain([
                    (client.protocol < FIRING_WITH_SKIPPED_OCCURRENCES)
                        .then_some((AUTOMATION_RESPONSE, FIRING_REPLIES)),
                    (client.protocol < MODEL_EDGES_WITH_EFFECTS)
                        .then_some((SERVER_MESSAGE, MODEL_EDGES)),
                    (client.protocol < WORK_CHECK_COUNTS)
                        .then_some((WORK_RESPONSE, WORK_CHECK_REPLIES)),
                    (client.protocol < WORK_CHECK_COUNTS)
                        .then_some((SERVER_MESSAGE, WORK_BOARD_MESSAGES)),
                ])
                .flatten()
                .collect(),
            restated_for(client.protocol),
            requests_decoded_for(client.protocol),
            decoded_for(client.protocol),
        );
        assert!(
            differences.is_empty(),
            "protocol {} clients would misread this daemon. Adapt or refuse what changed for \
             them, or remove them from OLDER_CLIENTS:\n{}",
            client.protocol,
            differences.join("\n")
        );
    }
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

/// The lifecycle contract with a source of `protocol`: the frozen variants,
/// those its protocol added, and the unsolicited chat events it already sends.
fn selected_for(protocol: u16) -> Vec<(&'static str, Vec<&'static str>)> {
    let mut selected = crate::update::source::LIFECYCLE_VARIANTS
        .iter()
        .map(|(container, variants)| (*container, variants.to_vec()))
        .collect::<Vec<_>>();
    for &(container, variant, since) in crate::update::source::LIFECYCLE_SINCE
        .iter()
        .chain(crate::update::source::UNSOLICITED_SINCE)
    {
        if protocol < since {
            continue;
        }
        match selected.iter_mut().find(|(name, _)| *name == container) {
            Some((_, variants)) => variants.push(variant),
            None => selected.push((container, vec![variant])),
        }
    }
    selected
}

/// Compare lifecycle and inspection in both directions: unlike general older
/// clients, nested enums may neither add nor remove variants. Both envelope
/// headers are included, so proof fields and request correlation stay frozen.
/// A variant in `restated` is sent to that older side as one it knows, so it
/// is neither an addition it can't decode nor a removal.
fn lifecycle_differences(
    older: &Shapes,
    current: &Shapes,
    restated: &[(&'static str, &'static str)],
    selected: &[(&'static str, Vec<&'static str>)],
) -> Vec<String> {
    decoding_lifecycle_differences(older, current, restated, &[], selected)
}

/// The fields this side decodes a source of `protocol`'s messages without.
fn decoded_for(protocol: u16) -> Vec<(&'static str, &'static str)> {
    DECODED_WITHOUT
        .iter()
        .filter(|(.., since)| protocol < *since)
        .flat_map(|(container, fields, _)| fields.iter().map(move |field| (*container, *field)))
        .collect()
}

/// As [`lifecycle_differences`], where this side decodes the older side's
/// messages without `decoded` fields.
fn decoding_lifecycle_differences(
    older: &Shapes,
    current: &Shapes,
    restated: &[(&'static str, &'static str)],
    decoded: &[(&'static str, &'static str)],
    selected: &[(&'static str, Vec<&'static str>)],
) -> Vec<String> {
    let mut changed = Vec::new();
    for (reversed, (older, current)) in [(false, (older, current)), (true, (current, older))] {
        let mut comparison = Comparison {
            older,
            current,
            gated: Vec::new(),
            refused: Vec::new(),
            restated: restated.to_vec(),
            // Compared the other way round, `older` is this side's types.
            decoded_without: if reversed {
                decoded.to_vec()
            } else {
                Vec::new()
            },
            requests_decoded_without: Vec::new(),
            // This side writes its requests to the older daemon without the
            // fields it restates for it.
            request_without: restated.to_vec(),
            selected: selected.to_vec(),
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
        changed.extend(comparison.differences);
    }
    changed
}

#[test]
fn every_current_client_update_source_preserves_the_frozen_lifecycle_and_inspector_wire_format() {
    let current = traced();
    let current_recording = recorded(PROTOCOL_VERSION);
    for protocol in crate::update::source::protocols() {
        let older = recorded(protocol);
        let restated = restated_for(protocol);
        let decoded = decoded_for(protocol);
        let selected = selected_for(protocol);
        let mut changed = decoding_lifecycle_differences(
            &older,
            &current_recording,
            &restated,
            &decoded,
            &selected,
        );
        // Also compare actual Rust types: regenerating the current fixture
        // cannot bless an incompatible change to an admitted source's subset.
        changed.extend(decoding_lifecycle_differences(
            &older, &current, &restated, &decoded, &selected,
        ));
        assert!(
            changed.is_empty(),
            "update source protocol {protocol} no longer has this build's frozen lifecycle and inspector wire format:\n{}",
            changed.join("\n")
        );
    }
}

/// Only a field marked as read as absent may be missing from what an older
/// source answers: one this build is merely sent without still fails.
#[test]
fn an_older_source_may_omit_only_the_fields_read_as_absent() {
    let current = traced();
    let protocol = crate::update::source::protocols()
        .find(|&protocol| protocol < HISTORY_EXTENTS)
        .unwrap();
    let older = recorded(protocol);
    let restated = restated_for(protocol);
    let selected = selected_for(protocol);
    assert!(
        decoding_lifecycle_differences(
            &older,
            &current,
            &restated,
            &decoded_for(protocol),
            &selected
        )
        .is_empty()
    );
    let decoded: Vec<_> = decoded_for(protocol)
        .into_iter()
        .filter(|field| *field != ("cagents::chat::Snapshot", "history"))
        .collect();
    let unmarked = decoding_lifecycle_differences(&older, &current, &restated, &decoded, &selected);
    assert!(
        unmarked
            .iter()
            .any(|difference| difference.contains("history") || difference.contains("snapshot")),
        "{unmarked:?}"
    );
}

#[test]
fn inspector_proof_detects_each_request_response_and_reachable_history_change() {
    // Every admitted Current source must prove the inspector as well as
    // lifecycle control. These mutations catch narrowing the subset.
    for protocol in crate::update::source::protocols() {
        let baseline = recorded(protocol);
        for (container, names) in [
            (
                "ClientRequest",
                &[
                    "ChatStart",
                    "ResolveUpgradeChat",
                    "ChatVisibility",
                    "ChatRead",
                    "StartupState",
                ][..],
            ),
            (
                "ServerResponse",
                &[
                    "accepted",
                    "chat_snapshot",
                    "upgrade_chat_resolved",
                    "startup_state",
                ][..],
            ),
        ] {
            let key = baseline
                .containers
                .keys()
                .find(|key| short(key) == container)
                .unwrap();
            for name in names {
                let mut changed = baseline.clone();
                let Container::Enum(variants) = changed.containers.get_mut(key).unwrap() else {
                    panic!()
                };
                let index = variants
                    .iter()
                    .position(|(variant, _)| variant == name)
                    .unwrap();
                variants.swap(index, index - 1);
                assert!(
                    !lifecycle_differences(&baseline, &changed, &[], &selected_for(protocol))
                        .is_empty(),
                    "protocol {protocol}: inspector variant {name} must be frozen"
                );
            }
        }

        let mut changed = baseline.clone();
        let Container::Struct(fields) = changed
            .containers
            .get_mut("cagents::chat::Snapshot")
            .unwrap()
        else {
            panic!()
        };
        fields.push(("future_history_field".into(), Shape::Bool));
        assert!(
            !lifecycle_differences(&baseline, &changed, &[], &selected_for(protocol)).is_empty()
        );
    }
}

#[test]
fn readiness_proof_detects_startup_phase_variants_and_nested_payload_changes() {
    for protocol in crate::update::source::protocols() {
        let baseline = recorded(protocol);
        let key = baseline
            .containers
            .keys()
            .find(|key| short(key) == "StartupState")
            .unwrap();
        for mutation in [
            "variant_position",
            "new_phase",
            "restoring_count",
            "retained_detail",
        ] {
            let mut changed = baseline.clone();
            let Container::Enum(variants) = changed.containers.get_mut(key).unwrap() else {
                panic!("StartupState must be an enum");
            };
            match mutation {
                "variant_position" => variants.swap(0, 1),
                "new_phase" => variants.push(("future_phase".into(), Some(Fields::Unit))),
                "restoring_count" | "retained_detail" => {
                    let name = if mutation == "restoring_count" {
                        "restoring"
                    } else {
                        "retained"
                    };
                    let (_, Some(Fields::Struct(fields))) = variants
                        .iter_mut()
                        .find(|(variant, _)| variant == name)
                        .unwrap()
                    else {
                        panic!("{name} must retain its named payload");
                    };
                    fields.push(("incompatible_readiness_field".into(), Shape::Bool));
                }
                _ => unreachable!(),
            }
            assert!(
                !lifecycle_differences(&baseline, &changed, &[], &selected_for(protocol))
                    .is_empty(),
                "protocol {protocol}: readiness mutation {mutation} must be rejected"
            );
        }
    }
}

#[test]
fn lifecycle_proof_detects_variant_positions_and_reachable_payload_changes() {
    let baseline = recorded(128);
    let selected = selected_for(128);
    let key = |name: &str| {
        baseline
            .containers
            .keys()
            .find(|key| short(key) == name)
            .unwrap()
            .clone()
    };
    let mut changed = baseline.clone();
    let Container::Enum(variants) = changed.containers.get_mut(&key("ClientRequest")).unwrap()
    else {
        panic!()
    };
    variants.swap(0, 1);
    assert!(!lifecycle_differences(&baseline, &changed, &[], &selected).is_empty());

    let mut changed = baseline.clone();
    let Container::Struct(fields) = changed.containers.get_mut(&key("DaemonImpact")).unwrap()
    else {
        panic!()
    };
    fields.push(("future_field".into(), Shape::Bool));
    assert!(!lifecycle_differences(&baseline, &changed, &[], &selected).is_empty());

    let mut changed = baseline.clone();
    let Container::Enum(variants) = changed.containers.get_mut(&key("Disposition")).unwrap() else {
        panic!()
    };
    variants.push(("future_variant".into(), Some(Fields::Unit)));
    assert!(!lifecycle_differences(&baseline, &changed, &[], &selected).is_empty());

    // The newer daemon can evolve unrelated agent operations independently.
    let mut changed = baseline.clone();
    let Container::Enum(variants) = changed.containers.get_mut(AGENT_REPLY).unwrap() else {
        panic!()
    };
    variants.push(("unrelated_variant".into(), Some(Fields::Unit)));
    assert!(lifecycle_differences(&baseline, &changed, &[], &selected).is_empty());
}

#[test]
fn lifecycle_proof_covers_the_unsolicited_chat_events_a_source_already_sends() {
    let baseline = recorded(173);
    let mut changed = baseline.clone();
    let key = changed
        .containers
        .keys()
        .find(|key| short(key) == "ServerMessage")
        .unwrap()
        .clone();
    let Container::Enum(variants) = changed.containers.get_mut(&key).unwrap() else {
        panic!()
    };
    assert_eq!(variants.pop().unwrap().0, "chat_agent_addresses");
    assert!(!lifecycle_differences(&baseline, &changed, &[], &selected_for(173)).is_empty());
    // A source from before it never sends it.
    assert!(lifecycle_differences(&baseline, &changed, &[], &selected_for(172)).is_empty());
}

/// How a provider addresses a chat's subagents travels beside its snapshot,
/// whose layout every admitted update source shares, so neither an older
/// listed client nor a source daemon from before it could be sent or send it.
/// Sources since then send it, and the lifecycle proof compares it.
#[test]
fn agent_addresses_are_beyond_every_older_recording() {
    let addresses = ServerMessage::ChatAgentAddresses {
        chat_id: crate::model::TerminalId::new(),
        addresses: Vec::new(),
    };
    const AGENT_ADDRESSES_SINCE: u16 = 173;
    assert!(crate::update::source::UNSOLICITED_SINCE.contains(&(
        "ServerMessage",
        "chat_agent_addresses",
        AGENT_ADDRESSES_SINCE
    )));
    let index = super::variant_index(&addresses).unwrap();
    // It was appended when introduced; later protocols may append more.
    assert_eq!(
        index + 1,
        variant_count(&recorded(AGENT_ADDRESSES_SINCE), "ServerMessage")
    );
    let older = OLDER_CLIENTS
        .iter()
        .map(|client| client.protocol)
        .chain(crate::update::source::protocols())
        .filter(|&protocol| protocol < AGENT_ADDRESSES_SINCE);
    for protocol in older {
        assert!(
            variant_count(&recorded(protocol), "ServerMessage") <= index,
            "protocol {protocol} already had a message at its position"
        );
    }
}

/// Only a window watching notifications is told a project's automation
/// requests changed. Update sources do not watch them; recordings before
/// protocol 178 have no message at its position.
#[test]
fn automation_request_changes_are_beyond_recordings_before_their_introduction() {
    let changed = ServerMessage::AutomationProposalsChanged {
        repository: "/fixture".into(),
    };
    let index = super::variant_index(&changed).unwrap();
    const AUTOMATION_REQUEST_CHANGES_SINCE: u16 = 178;
    assert_eq!(
        index + 1,
        variant_count(&recorded(AUTOMATION_REQUEST_CHANGES_SINCE), "ServerMessage")
    );
    let older = OLDER_CLIENTS
        .iter()
        .map(|client| client.protocol)
        .chain(crate::update::source::protocols())
        .filter(|&protocol| protocol < AUTOMATION_REQUEST_CHANGES_SINCE);
    for protocol in older {
        assert!(
            variant_count(&recorded(protocol), "ServerMessage") <= index,
            "protocol {protocol} already had a message at its position"
        );
    }
}

#[test]
fn active_models_are_beyond_every_older_recording() {
    let model = ServerMessage::ChatActiveModel {
        chat_id: crate::model::TerminalId::new(),
        revision: 1,
        model: None,
    };
    const ACTIVE_MODELS_SINCE: u16 = 182;
    // The protocol 182 recording had 22 ServerMessage variants.
    const SERVER_MESSAGES_AT_INTRODUCTION: u32 = 22;
    assert!(crate::update::source::UNSOLICITED_SINCE.contains(&(
        "ServerMessage",
        "chat_active_model",
        ACTIVE_MODELS_SINCE
    )));
    let index = super::variant_index(&model).unwrap();
    assert_eq!(index + 1, SERVER_MESSAGES_AT_INTRODUCTION);
    let older = OLDER_CLIENTS
        .iter()
        .map(|client| client.protocol)
        .chain(crate::update::source::protocols())
        .filter(|&protocol| protocol < ACTIVE_MODELS_SINCE);
    for protocol in older {
        assert!(
            variant_count(&recorded(protocol), "ServerMessage") <= index,
            "protocol {protocol} already had a message at its position"
        );
    }
}

#[test]
fn attachment_worker_metadata_is_beyond_older_clients_and_sources() {
    let marker = ServerMessage::TerminalWorker {
        terminal_id: crate::model::TerminalId::new(),
        instance: uuid::Uuid::new_v4(),
    };
    let index = super::variant_index(&marker).unwrap();
    // The protocol 183 recording had 23 ServerMessage variants.
    const SERVER_MESSAGES_AT_INTRODUCTION: u32 = 23;
    assert_eq!(index + 1, SERVER_MESSAGES_AT_INTRODUCTION);
    assert!(crate::update::source::UNSOLICITED_SINCE.contains(&(
        "ServerMessage",
        "terminal_worker",
        183
    )));
    for client in OLDER_CLIENTS {
        assert!(!client.admits_message(&marker));
    }
    for protocol in crate::update::source::protocols().filter(|protocol| *protocol < 183) {
        assert!(variant_count(&recorded(protocol), "ServerMessage") <= index);
    }
}

/// Only a window watching notifications is told a project's automation
/// requests changed. Update sources do not watch them; recordings before
/// protocol 178 have no message at its position.
#[test]
fn actual_main_178_receives_the_frozen_internal_error_for_store_contention() {
    use crate::terminal_ipc::{ProtocolError, ProtocolErrorCode, ServerEnvelopeRef, write_frame};
    let frozen = recorded(178);
    let Some(Container::Enum(variants)) = frozen
        .containers
        .get("cagents::terminal::ipc::ProtocolErrorCode")
    else {
        panic!("missing frozen error codes")
    };
    assert!(!variants.iter().any(|(name, _)| name == "store_busy"));
    let internal = variants
        .iter()
        .position(|(name, _)| name == "internal")
        .unwrap();
    assert_eq!(
        super::variant_index(&ProtocolErrorCode::Internal),
        Some(internal as u32)
    );
    let proof = crate::model::HostSessionProof {
        host_session_id: "fixture-host".into(),
        boot_id: "fixture-boot".into(),
        host_incarnation: "fixture-daemon".into(),
    };
    let encode = |code| {
        let message = ServerMessage::Error(ProtocolError::new(code, "database is locked", true));
        let mut bytes = Vec::new();
        write_frame(
            &mut bytes,
            &ServerEnvelopeRef {
                version: 178,
                request_id: Some(17),
                proof: &proof,
                message: &message,
            },
        )
        .unwrap();
        bytes
    };
    assert_eq!(
        encode(ProtocolErrorCode::StoreBusy),
        encode(ProtocolErrorCode::Internal)
    );
}

/// Protocol 187 has no code for a refusal that came before anything changed,
/// so it is sent the `InvalidRequest` it would have had, at that position.
#[test]
fn actual_main_187_receives_invalid_request_for_a_refusal_before_any_effect() {
    use crate::terminal_ipc::{ProtocolError, ProtocolErrorCode, ServerEnvelopeRef, write_frame};
    let frozen = recorded(187);
    let Some(Container::Enum(variants)) = frozen
        .containers
        .get("cagents::terminal::ipc::ProtocolErrorCode")
    else {
        panic!("missing frozen error codes")
    };
    assert!(!variants.iter().any(|(name, _)| name == "not_admitted"));
    let invalid = variants
        .iter()
        .position(|(name, _)| name == "invalid_request")
        .unwrap();
    assert_eq!(
        super::variant_index(&ProtocolErrorCode::InvalidRequest),
        Some(invalid as u32)
    );
    let proof = crate::model::HostSessionProof {
        host_session_id: "fixture-host".into(),
        boot_id: "fixture-boot".into(),
        host_incarnation: "fixture-daemon".into(),
    };
    let encode = |code| {
        let message = ServerMessage::Error(ProtocolError::new(
            code,
            "This conversation has an explicitly pinned account",
            false,
        ));
        let mut bytes = Vec::new();
        write_frame(
            &mut bytes,
            &ServerEnvelopeRef {
                version: 187,
                request_id: Some(17),
                proof: &proof,
                message: &message,
            },
        )
        .unwrap();
        bytes
    };
    assert_eq!(
        encode(ProtocolErrorCode::NotAdmitted),
        encode(ProtocolErrorCode::InvalidRequest)
    );
}

/// An older client reads only the capabilities its protocol knows, and a
/// snapshot from an older source defaults the missing fields without
/// consuming the next bytes of the message.
#[test]
fn queued_input_fields_follow_the_peers_protocol() {
    use crate::chat::{Capabilities, SendNow, Snapshot};

    let snapshot = Snapshot {
        generation: 3,
        capabilities: Capabilities {
            steer: true,
            interrupt_modes: vec!["foreground".into()],
            send_queued_now: true,
            queue_holds: true,
            ..Capabilities::default()
        },
        send_now: Some(SendNow::Delivering),
        ..Snapshot::default()
    };
    let message = (snapshot.clone(), 7u8);
    let current = encoding_for(QUEUE_HOLDS, || postcard::to_stdvec(&message)).unwrap();
    for (protocol, omitted) in [
        (SEND_QUEUED_NOW - 1, 4),
        (SEND_QUEUED_NOW, 1),
        (QUEUE_HOLDS, 0),
    ] {
        let sent = encoding_for(protocol, || postcard::to_stdvec(&message)).unwrap();
        assert_eq!(sent.len() + omitted, current.len(), "protocol {protocol}");
        let (read, after): (Snapshot, u8) =
            decoding_from(protocol, || postcard::from_bytes(&sent)).unwrap();
        let mut expected = snapshot.clone();
        expected.capabilities.queue_holds = protocol >= QUEUE_HOLDS;
        if protocol < SEND_QUEUED_NOW {
            expected.capabilities.send_queued_now = false;
            expected.send_now = None;
        }
        assert_eq!(after, 7, "protocol {protocol}");
        assert_eq!(read, expected, "protocol {protocol}");
    }
    // Saved JSON carries the current fields independently of the wire layout.
    let saved: Snapshot = serde_json::from_slice(&serde_json::to_vec(&snapshot).unwrap()).unwrap();
    assert_eq!(saved, snapshot);
}

#[test]
fn acp_reasoning_observations_follow_the_peers_protocol() {
    use crate::chat::Snapshot;

    let snapshot = Snapshot {
        reasoning_observed_at: Some(
            std::collections::BTreeMap::from([("spark".into(), 42)]).into(),
        ),
        ..Default::default()
    };
    let message = (snapshot.clone(), 7u8);
    for protocol in [ACP_REASONING_OBSERVATIONS - 1, ACP_REASONING_OBSERVATIONS] {
        let sent = encoding_for(protocol, || postcard::to_stdvec(&message)).unwrap();
        let (read, after): (Snapshot, u8) =
            decoding_from(protocol, || postcard::from_bytes(&sent)).unwrap();
        let expected = if protocol == ACP_REASONING_OBSERVATIONS {
            snapshot.clone()
        } else {
            Snapshot::default()
        };
        assert_eq!(read, expected);
        assert_eq!(after, 7);
    }
}
