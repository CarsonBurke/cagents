//! Clients of an older protocol that this daemon still serves.
//!
//! An update replaces the daemon first. Windows, commands that wait, tool
//! servers of running chats and linked computers change over later, so the
//! daemon answers each in the protocol it opened its connection with.
//!
//! From [`OLDEST_PROTOCOL`] on every client except one speaking a withdrawn
//! protocol is served in full. It is refused only the requests that prepare
//! the daemon for an update, since it was built for another one.
//!
//! Before that, only the CLI of the listed protocols is served. An older
//! `cagents-ui` must keep failing its handshake: that is how it learns an
//! update superseded it and hands over to the installed window. Nor may that
//! CLI stop the daemon.
//!
//! Admission is proven against each protocol's recorded wire format
//! (`tests/fixtures/wire-formats/<protocol>.json`):
//! - every request the older client can send decodes here as it meant it;
//! - every message the daemon delivers to it is one it decodes as meant.
//!
//! Requests, replies and notifications this protocol added after it are
//! refused or withheld at the connection, since the older client cannot
//! encode or decode them. What a later protocol only added detail to is
//! encoded for it as it was before: see [`encoding_for`]. Payloads carried as
//! JSON text inside a message (device account reports) are not part of the
//! recorded format.

use std::path::Path;

use serde::{
    Serialize, Serializer,
    ser::{self, Impossible},
};

use crate::{
    agent_execution::Operation,
    terminal_ipc::{
        CANDIDATE_LINE_PROTOCOL, ClientRequest, OLDEST_PROTOCOL, PROTOCOL_VERSION, ProtocolError,
        ProtocolErrorCode, ServerMessage, ServerResponse,
        capabilities::{Capabilities, Capability},
        encoding_for,
    },
};

/// What an older protocol's client can decode, as variant counts of the three
/// top-level enums and of the work and agent replies nested in one of them.
/// Later variants exist only in newer protocols.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OlderClient {
    pub protocol: u16,
    /// The protocol at which this client's compatibility was last proven. A
    /// protocol bump must prove it again, or remove the entry, before release.
    proven_at: u16,
    client_requests: u32,
    server_messages: u32,
    server_responses: u32,
    work_responses: u32,
    /// Variants of `agent_execution::Reply`. A later one answers only an
    /// operation the older client cannot encode.
    agent_replies: u32,
    /// Variants of `device_service::Reply`. A later one answers only an
    /// operation the older client cannot encode.
    device_replies: u32,
    /// Variants of `automations::Response`. A later one answers only a
    /// request that travels on a capability the older client lacks.
    automation_responses: u32,
}

/// The install candidate line, 0.1.3+local.c68275e94. Its chats are carried
/// across an update to this release and keep running its CLI.
const CANDIDATE_LINE: OlderClient = OlderClient {
    protocol: CANDIDATE_LINE_PROTOCOL,
    proven_at: 337,
    client_requests: 74,
    server_messages: 17,
    server_responses: 40,
    work_responses: 6,
    agent_replies: 11,
    device_replies: 15,
    automation_responses: 10,
};

/// 0.2.19, the last release from before [`OLDEST_PROTOCOL`]. Commands that wait
/// and the tool servers of its running chats outlive the update.
const RELEASE_0_2_19: OlderClient = OlderClient {
    protocol: 318,
    proven_at: 337,
    client_requests: 128,
    server_messages: 33,
    server_responses: 72,
    work_responses: 8,
    agent_replies: 24,
    device_replies: 29,
    automation_responses: 12,
};

const OLDER_CLIENTS: &[OlderClient] = &[CANDIDATE_LINE, RELEASE_0_2_19];

/// The first protocol whose `Firing` carries its skipped occurrences. Postcard
/// is positional, so a client before this one cannot read a reply holding one.
const FIRING_WITH_SKIPPED_OCCURRENCES: u16 = 156;

/// The `automations::Response` variants holding a `Firing`. The wire format
/// proof skips exactly these, so a variant here is one no older client gets.
const FIRING_REPLIES: &[&str] = &["Firing", "History", "Detail"];

/// The first protocol whose `automations::LifecycleCause` carries `Moved`.
/// Postcard is positional, so a client before this one cannot read an audit
/// listing carrying lifecycle causes.
const AUDIT_WITH_MOVED_CAUSE: u16 = 308;
const AUDIT_REPLIES: &[&str] = &["Audit"];

/// The first protocol whose `WorkspaceModelEdited` carries the edit's effects.
/// A client before it cannot read the edge, so it may not watch the model.
const MODEL_EDGES_WITH_EFFECTS: u16 = 175;

/// The `ServerMessage` variants that changed shape in place for clients before
/// [`MODEL_EDGES_WITH_EFFECTS`]. The wire format proof skips exactly these.
// Wire shape tracing uses Serde variant names, including rename_all.
#[cfg(test)]
const MODEL_EDGES: &[&str] = &["workspace_model_edited"];

/// Work boards include the expanded check counts from this protocol onward.
const WORK_CHECK_COUNTS: u16 = 176;
const WORK_CHECK_REPLIES: &[&str] = &["Board", "Pinned", "Watching"];
#[cfg(test)]
const WORK_BOARD_MESSAGES: &[&str] = &["work_board"];

/// The older protocol a client opened its connection with, when this daemon
/// serves it.
pub fn older_client(protocol: u16) -> Option<OlderClient> {
    if protocol < PROTOCOL_VERSION && crate::terminal_ipc::speaks_protocol(protocol) {
        return Some(OlderClient::in_range(protocol));
    }
    OLDER_CLIENTS
        .iter()
        .copied()
        .find(|client| client.protocol == protocol)
}

impl OlderClient {
    /// A supported client from [`OLDEST_PROTOCOL`] on. No top-level variant
    /// was added since. Nested variants are restated for older clients.
    const fn in_range(protocol: u16) -> Self {
        Self {
            protocol,
            proven_at: PROTOCOL_VERSION,
            client_requests: u32::MAX,
            server_messages: u32::MAX,
            server_responses: u32::MAX,
            work_responses: u32::MAX,
            agent_replies: u32::MAX,
            device_replies: u32::MAX,
            automation_responses: u32::MAX,
        }
    }

    /// Whether only the CLI of this protocol is served, no window or bridge.
    pub fn only_cli(&self) -> bool {
        self.protocol < OLDEST_PROTOCOL
    }

    /// A client that knows only the first `server_messages` messages and
    /// `server_responses` replies.
    #[cfg(test)]
    pub fn knowing(protocol: u16, server_messages: u32, server_responses: u32) -> Self {
        Self {
            server_messages,
            server_responses,
            ..Self::in_range(protocol)
        }
    }

    /// Whether this request exists in the client's protocol and isn't one only
    /// a client that matches the daemon may make.
    pub fn admits_request(&self, request: &ClientRequest) -> bool {
        variant_index(request).is_some_and(|index| index < self.client_requests)
            && !self.may_not_manage(request)
            && !self.cannot_read_the_firing_for(request)
            && !self.cannot_read_audit_for(request)
            && !self.cannot_read_model_edges_for(request)
            && !self.cannot_read_work_checks_for(request)
            && !self.predates(request)
    }

    /// Requests nested in one the first listed CLI knows, which it can't make.
    fn predates(&self, request: &ClientRequest) -> bool {
        self.protocol < RELEASE_0_2_19.protocol
            && matches!(
                request,
                ClientRequest::Work(crate::work::Request::PinCard { .. })
                    | ClientRequest::Agent {
                        operation: crate::agent_execution::Operation::Compact(_)
                            | crate::agent_execution::Operation::CompactTracked(_)
                            | crate::agent_execution::Operation::CompactionStatus(_)
                            | crate::agent_execution::Operation::SessionsWithPlacement(_)
                            | crate::agent_execution::Operation::ContinueInterrupted { .. }
                            | crate::agent_execution::Operation::CloseInterrupted { .. }
                            | crate::agent_execution::Operation::SuspendForUpdate { .. }
                            | crate::agent_execution::Operation::Hook(_)
                            | crate::agent_execution::Operation::Submitted(_),
                        ..
                    }
            )
    }

    /// Refuse before execution: an older CLI must not pin a card and then
    /// discover it cannot decode the result.
    fn cannot_read_work_checks_for(&self, request: &ClientRequest) -> bool {
        self.protocol < WORK_CHECK_COUNTS
            && matches!(
                request,
                ClientRequest::WatchWork
                    | ClientRequest::Work(
                        crate::work::Request::Board { .. } | crate::work::Request::Pin { .. }
                    )
            )
    }

    /// A watch would only deliver edges the client cannot read.
    fn cannot_read_model_edges_for(&self, request: &ClientRequest) -> bool {
        self.protocol < MODEL_EDGES_WITH_EFFECTS
            && matches!(request, ClientRequest::WatchWorkspaceModel)
    }

    /// A run-now started here would look refused, so its request is turned
    /// away before anything starts rather than at its reply.
    fn cannot_read_the_firing_for(&self, request: &ClientRequest) -> bool {
        use crate::automations::Request;
        self.protocol < FIRING_WITH_SKIPPED_OCCURRENCES
            && matches!(
                request,
                ClientRequest::Automation {
                    operation: Request::RunNow { .. }
                        | Request::History { .. }
                        | Request::ShowFiring { .. }
                        | Request::ShowRun { .. },
                    ..
                }
            )
    }

    fn cannot_read_audit_for(&self, request: &ClientRequest) -> bool {
        use crate::automations::Request;
        self.protocol < AUDIT_WITH_MOVED_CAUSE
            && matches!(
                request,
                ClientRequest::Automation {
                    operation: Request::Audit { .. },
                    ..
                }
            )
    }

    /// Leaves out of a reply the entries naming a provider the client
    /// predates, in the lists that don't do so as they are encoded.
    pub fn leave_out_unknown_providers(&self, reply: &mut ServerResponse) {
        use crate::agent::for_older::keep_known;
        match reply {
            ServerResponse::ProviderStatus(providers) => keep_known(self.protocol, providers),
            ServerResponse::Agent(crate::agent_execution::Reply::Listed(agents)) => {
                keep_known(self.protocol, agents);
            }
            ServerResponse::ChatCapacity { capacity, .. } => {
                let listed = capacity.residents.len();
                keep_known(self.protocol, &mut capacity.residents);
                let left_out = listed - capacity.residents.len();
                capacity.omitted_residents += left_out as u32;
            }
            _ => {}
        }
    }

    /// An edge the client can read in place of one whose edit names a provider
    /// it predates. It carries the same effects, as an edit the daemon made to
    /// the agents, so the client reads each view they name again rather than
    /// applying the edit to its own copy.
    pub fn restate_edge(&self, message: &ServerMessage) -> Option<ServerMessage> {
        let ServerMessage::WorkspaceModelEdited {
            sequence,
            edit,
            effects,
        } = message
        else {
            return None;
        };
        (!self.only_cli() && !crate::agent::for_older::is_known(self.protocol, edit)).then(|| {
            ServerMessage::WorkspaceModelEdited {
                sequence: *sequence,
                edit: crate::workspace_model::ModelEdit::AgentsChanged,
                effects: effects.clone(),
            }
        })
    }

    /// Whether the client can decode this message.
    pub fn admits_message(&self, message: &ServerMessage) -> bool {
        let Some(index) = variant_index(message) else {
            return false;
        };
        if index >= self.server_messages {
            return false;
        }
        let known = match message {
            ServerMessage::Response { response } => {
                let nested = match response {
                    ServerResponse::Work(work) => {
                        variant_index(work).is_some_and(|index| index < self.work_responses)
                            && (self.protocol >= WORK_CHECK_COUNTS
                                || !variant_name(work)
                                    .is_some_and(|name| WORK_CHECK_REPLIES.contains(&name)))
                    }
                    ServerResponse::Automation(automation) => {
                        variant_index(automation)
                            .is_some_and(|index| index < self.automation_responses)
                            && (self.protocol >= FIRING_WITH_SKIPPED_OCCURRENCES
                                || !holds_a_firing(automation))
                            && (self.protocol >= AUDIT_WITH_MOVED_CAUSE
                                || !variant_name(automation)
                                    .is_some_and(|name| AUDIT_REPLIES.contains(&name)))
                    }
                    ServerResponse::Agent(reply) => {
                        variant_index(reply).is_some_and(|index| index < self.agent_replies)
                    }
                    ServerResponse::DeviceOperation { reply } => {
                        variant_index(reply).is_some_and(|index| index < self.device_replies)
                    }
                    _ => true,
                };
                nested && variant_index(response).is_some_and(|index| index < self.server_responses)
            }
            ServerMessage::WorkBoard { .. } => self.protocol >= WORK_CHECK_COUNTS,
            ServerMessage::WorkspaceModelEdited { .. } => self.protocol >= MODEL_EDGES_WITH_EFFECTS,
            _ => true,
        };
        // Last, as the costliest: a value with no encoding for this client,
        // such as a provider it predates, refuses to encode for it (see
        // `wire_format_tests`).
        known && encoding_for(self.protocol, || postcard::to_io(message, std::io::sink())).is_ok()
    }

    /// Answers a request this client may not make, or whose reply it cannot
    /// read.
    pub fn refusal(&self) -> ProtocolError {
        let message = if self.only_cli() {
            format!(
                "this cagents CLI is from an older release (protocol {}) and the running daemon \
                 (protocol {PROTOCOL_VERSION}) can't serve this request to it. Start a new \
                 session, or run `bin/cagents` in the daemon's runtime directory \
                 ($XDG_RUNTIME_DIR/cagents by default).",
                self.protocol
            )
        } else {
            "This cagents is older than the background service, which can't do this for it. \
             Reopen the window, or run the command again in a new terminal."
                .into()
        };
        ProtocolError::new(ProtocolErrorCode::UnsupportedVersion, message, false)
    }

    /// Requests that stop, update or hand off the daemon itself. A stop reads
    /// the same from [`OLDEST_PROTOCOL`] on; an update belongs to the version
    /// that installs it.
    fn may_not_manage(&self, request: &ClientRequest) -> bool {
        match request {
            ClientRequest::Shutdown | ClientRequest::ShutdownV1 { .. } => self.only_cli(),
            ClientRequest::PrepareUpgrade { .. }
            | ClientRequest::UpgradeImpact { .. }
            | ClientRequest::PrepareConfirmedUpgrade { .. }
            | ClientRequest::ResolveUpgradeChat { .. }
            | ClientRequest::Agent {
                operation: Operation::SuspendForUpdate { .. },
                ..
            } => true,
            _ => false,
        }
    }

    /// The requests by name this client may make. What an update would
    /// interrupt is asked by the version that installs it, as above.
    pub fn may_name(&self, capabilities: Capabilities) -> Capabilities {
        capabilities.without(Capability::UpdateInterruptionImpact)
    }
}

fn holds_a_firing(response: &crate::automations::Response) -> bool {
    variant_name(response).is_some_and(|name| FIRING_REPLIES.contains(&name))
}

/// Whether a peer, by its `/proc/<pid>/exe` and NUL-separated
/// `/proc/<pid>/cmdline`, is the `cagents` CLI: the only client this daemon
/// serves from before [`OLDEST_PROTOCOL`]. A pruned version directory leaves
/// the link marked deleted.
///
/// `cagents daemon bridge` is excluded: it relays a remote device's window,
/// or any other client, which is served only from that protocol on.
pub fn is_cli_peer(executable: &Path, command_line: &[u8]) -> bool {
    let cli = executable
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.strip_suffix(" (deleted)").unwrap_or(name) == "cagents");
    let arguments: Vec<&[u8]> = command_line.split(|byte| *byte == 0).skip(1).collect();
    let bridge = arguments
        .windows(2)
        .any(|pair| pair == [&b"daemon"[..], &b"bridge"[..]]);
    cli && !bridge
}

/// The postcard variant index of an enum value: its position in the
/// declaration, which is what an older peer decodes.
fn variant_index<T: Serialize + ?Sized>(value: &T) -> Option<u32> {
    match value.serialize(VariantIndex) {
        Err(Captured::Variant(index, _)) => Some(index),
        Ok(()) | Err(Captured::NotAnEnum) => None,
    }
}

/// The name of this value's enum variant.
pub(in crate::host) fn variant_name<T: Serialize + ?Sized>(value: &T) -> Option<&'static str> {
    match value.serialize(VariantIndex) {
        Err(Captured::Variant(_, name)) => Some(name),
        Ok(()) | Err(Captured::NotAnEnum) => None,
    }
}

/// A serializer that stops at the outermost enum variant and reports its
/// index, without encoding the payload.
struct VariantIndex;

#[derive(Debug)]
enum Captured {
    Variant(u32, &'static str),
    NotAnEnum,
}

impl std::fmt::Display for Captured {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("variant index captured")
    }
}

impl std::error::Error for Captured {}

impl ser::Error for Captured {
    fn custom<T: std::fmt::Display>(_: T) -> Self {
        Self::NotAnEnum
    }
}

macro_rules! not_an_enum {
    ($($method:ident($($argument:ty),*)),* $(,)?) => {
        $(fn $method(self, $(_: $argument),*) -> Result<(), Captured> {
            Err(Captured::NotAnEnum)
        })*
    };
}

impl Serializer for VariantIndex {
    type Ok = ();
    type Error = Captured;
    type SerializeSeq = Impossible<(), Captured>;
    type SerializeTuple = Impossible<(), Captured>;
    type SerializeTupleStruct = Impossible<(), Captured>;
    type SerializeTupleVariant = Impossible<(), Captured>;
    type SerializeMap = Impossible<(), Captured>;
    type SerializeStruct = Impossible<(), Captured>;
    type SerializeStructVariant = Impossible<(), Captured>;

    not_an_enum! {
        serialize_bool(bool), serialize_i8(i8), serialize_i16(i16), serialize_i32(i32),
        serialize_i64(i64), serialize_u8(u8), serialize_u16(u16), serialize_u32(u32),
        serialize_u64(u64), serialize_f32(f32), serialize_f64(f64), serialize_char(char),
        serialize_str(&str), serialize_bytes(&[u8]), serialize_none(), serialize_unit(),
        serialize_unit_struct(&'static str),
    }

    fn serialize_some<T: Serialize + ?Sized>(self, _: &T) -> Result<(), Captured> {
        Err(Captured::NotAnEnum)
    }

    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        _: &T,
    ) -> Result<(), Captured> {
        Err(Captured::NotAnEnum)
    }

    fn serialize_unit_variant(
        self,
        _: &'static str,
        index: u32,
        name: &'static str,
    ) -> Result<(), Captured> {
        Err(Captured::Variant(index, name))
    }

    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        index: u32,
        name: &'static str,
        _: &T,
    ) -> Result<(), Captured> {
        Err(Captured::Variant(index, name))
    }

    fn serialize_seq(self, _: Option<usize>) -> Result<Self::SerializeSeq, Captured> {
        Err(Captured::NotAnEnum)
    }

    fn serialize_tuple(self, _: usize) -> Result<Self::SerializeTuple, Captured> {
        Err(Captured::NotAnEnum)
    }

    fn serialize_tuple_struct(
        self,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleStruct, Captured> {
        Err(Captured::NotAnEnum)
    }

    fn serialize_tuple_variant(
        self,
        _: &'static str,
        index: u32,
        name: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleVariant, Captured> {
        Err(Captured::Variant(index, name))
    }

    fn serialize_map(self, _: Option<usize>) -> Result<Self::SerializeMap, Captured> {
        Err(Captured::NotAnEnum)
    }

    fn serialize_struct(
        self,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeStruct, Captured> {
        Err(Captured::NotAnEnum)
    }

    fn serialize_struct_variant(
        self,
        _: &'static str,
        index: u32,
        name: &'static str,
        _: usize,
    ) -> Result<Self::SerializeStructVariant, Captured> {
        Err(Captured::Variant(index, name))
    }

    fn is_human_readable(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod wire_format_tests;
