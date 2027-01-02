//! Optional feature names carried after the postcard Connect or Connected value.

use std::io::Read;

use serde::{Serialize, de::DeserializeOwned};

use super::{FrameError, ServerEnvelope, decoding_from, read_frame_decoding};
use crate::{device::DeviceId, model::DaemonTurn};

const MAGIC: [u8; 4] = *b"CAC1";
/// Carries a value and names no operation, so it is no [`Capability`]: a
/// daemon's reply says which turn it is on, and a client's offer which one its
/// saved positions are from. Either side ignores it if it doesn't know it.
const TURN: &str = "daemon.turn.v1";
/// How much of a list of names is read. Names past it are ignored, as unknown
/// ones are.
const MAX_READ_NAMES_BYTES: usize = 16 * 1024;
/// The longest list a hello may carry. Every daemon from `OLDEST_PROTOCOL` on
/// reads [`MAX_READ_NAMES_BYTES`]; one of protocol 330 built before it refuses
/// a client that sends more than 2048 bytes. An answer names only what was
/// offered, so an older client reads it whatever this daemon knows.
#[cfg(test)]
const MAX_SENT_NAMES_BYTES: usize = if crate::terminal_ipc::PROTOCOL_VERSION > 330 {
    MAX_READ_NAMES_BYTES
} else {
    2048
};

/// A capability name identifies an immutable revision of an optional operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Capability {
    WorkspaceSequence,
    WorkspaceSequenceNamed,
    ChatOpenHistory,
    ResolveExistingChat,
    ReopenObservedProject,
    DeviceEditorFile,
    DeviceWorktreeRemoval,
    PrepareTerminalTranscript,
    RecoverTerminal,
    AttachCheckedTerminal,
    ChatAnswerPending,
    ChatPendingRequests,
    PhoneWatching,
    DeviceReadImageAsset,
    ArtifactShow,
    DeviceRepositorySaveParts,
    DeviceTerminalFilePart,
    TerminalHookActivity,
    CandidateRevision,
    CandidateList,
    DeviceAccountsHistory,
    AutomationRunDetail,
    AutomationOpenPane,
    AutomationVisibility,
    MobileSessions,
    DeviceRoutingUsage,
    DeviceIdentity,
    UpdateInterruptionImpact,
    ChatChildren,
    ChatAutomations,
    AgentSchedule,
    DeviceRelay,
    DeviceRelayStatus,
    AutomationJson,
    SessionListing,
    PersonStanding,
    ChatAccountRoute,
    RemoveAgentName,
    AgentSettings,
    Arrange,
    WorktreeDeletion,
    /// Reads `worktree_deletion::Content::Disconnected`, which a review holds
    /// for no other client. It is no operation of its own.
    WorktreeDisconnected,
    /// The same for `worktree_deletion::Content::WithDiscards`.
    WorktreeDiscards,
    CandidateItems,
    StewardQueue,
    WorktreeClearing,
    PhoneAccess,
    ChatUnfinished,
    MobileSessionsV2,
    SessionListingV2,
    FindInTranscript,
    ChatLatest,
    DeviceAccountModels,
    AccountCheck,
    AccountOwnSettings,
    UsageReport,
    AccountReport,
    ChatRunningCommands,
    LimitWaits,
    ChatSent,
    WorkHolders,
    WorkShow,
    WorkSentBack,
    StartAgent,
    ChatSettle,
    ChatFind,
    ChatStop,
    PullRequestMerge,
    InterruptAgent,
    StartAttached,
    CheckoutChannel,
    ChatContinueOn,
    ChatClaudeSettings,
    HostedChat,
    RestartHostedChat,
    DeviceFileReplace,
    WorktreeRestore,
    AgentsLost,
    PresentNotices,
    ShowDeviceNotices,
    AttendedSide,
    WorktreeCreation,
    EndCodexForChat,
    AgentStandings,
    WatchFiles,
    SearchFiles,
    ChatWaitingWork,
    SendOnce,
    SendAsking,
    ChatTaskStop,
    ProjectTrust,
    ChatReopens,
    LinkedPrompts,
    DeviceSessions,
    DeviceSessionsV2,
    StartUpdate,
    UpdateStatus,
    TerminalTyping,
    /// Reads [`super::named::Leaving`], which the daemon says to no other client.
    /// It is no operation of its own.
    DaemonLeaving,
    ChatOwnWindow,
    WorkFetch,
    ProjectTrustV2,
    ChatRequestTimes,
    DaemonShutdownWaiting,
    WorktreeRemovalBlocker,
    ModelCatalog,
    CommandJson,
    AgentSlots,
    ChatBranchBefore,
    ChatResumesAfterStop,
    /// Reads bot options, `When::External`, `When::ShellCommand`, and
    /// `Request::RunNow { external }` over `AutomationJson`. No request of its
    /// own.
    BotAutomations,
    /// Keeps triggers of any kinds together on one bot, over `AutomationJson`.
    /// No request of its own.
    BotTriggers,
    AutomationDiscardFound,
    DevicePrompts,
    PromptDevices,
    DeviceDraftCommands,
    DeviceAnswerers,
    WorktreeCleanup,
    DaemonSettings,
    RenameProject,
    TerminalsRunning,
    /// Keeps the images in a bot's instructions, over `AutomationJson`, and
    /// shows them to the person. No request of its own.
    BotImages,
}

impl Capability {
    pub(super) const ALL: &[Self] = &[
        Self::WorkspaceSequence,
        Self::WorkspaceSequenceNamed,
        Self::ChatOpenHistory,
        Self::ResolveExistingChat,
        Self::ReopenObservedProject,
        Self::DeviceEditorFile,
        Self::DeviceWorktreeRemoval,
        Self::PrepareTerminalTranscript,
        Self::RecoverTerminal,
        Self::AttachCheckedTerminal,
        Self::ChatAnswerPending,
        Self::ChatPendingRequests,
        Self::PhoneWatching,
        Self::DeviceReadImageAsset,
        Self::ArtifactShow,
        Self::DeviceRepositorySaveParts,
        Self::DeviceTerminalFilePart,
        Self::TerminalHookActivity,
        Self::CandidateRevision,
        Self::CandidateList,
        Self::DeviceAccountsHistory,
        Self::AutomationRunDetail,
        Self::AutomationOpenPane,
        Self::AutomationVisibility,
        Self::MobileSessions,
        Self::DeviceRoutingUsage,
        Self::DeviceIdentity,
        Self::UpdateInterruptionImpact,
        Self::ChatChildren,
        Self::ChatAutomations,
        Self::AgentSchedule,
        Self::DeviceRelay,
        Self::DeviceRelayStatus,
        Self::AutomationJson,
        Self::SessionListing,
        Self::PersonStanding,
        Self::ChatAccountRoute,
        Self::RemoveAgentName,
        Self::AgentSettings,
        Self::Arrange,
        Self::WorktreeDeletion,
        Self::WorktreeDisconnected,
        Self::WorktreeDiscards,
        Self::CandidateItems,
        Self::StewardQueue,
        Self::WorktreeClearing,
        Self::PhoneAccess,
        Self::ChatUnfinished,
        Self::MobileSessionsV2,
        Self::SessionListingV2,
        Self::FindInTranscript,
        Self::ChatLatest,
        Self::DeviceAccountModels,
        Self::AccountCheck,
        Self::AccountOwnSettings,
        Self::UsageReport,
        Self::AccountReport,
        Self::ChatRunningCommands,
        Self::LimitWaits,
        Self::ChatSent,
        Self::WorkHolders,
        Self::WorkShow,
        Self::WorkSentBack,
        Self::StartAgent,
        Self::ChatSettle,
        Self::ChatFind,
        Self::ChatStop,
        Self::PullRequestMerge,
        Self::InterruptAgent,
        Self::StartAttached,
        Self::CheckoutChannel,
        Self::ChatContinueOn,
        Self::ChatClaudeSettings,
        Self::HostedChat,
        Self::RestartHostedChat,
        Self::DeviceFileReplace,
        Self::WorktreeRestore,
        Self::AgentsLost,
        Self::PresentNotices,
        Self::ShowDeviceNotices,
        Self::AttendedSide,
        Self::WorktreeCreation,
        Self::EndCodexForChat,
        Self::AgentStandings,
        Self::WatchFiles,
        Self::SearchFiles,
        Self::ChatWaitingWork,
        Self::SendOnce,
        Self::SendAsking,
        Self::ChatTaskStop,
        Self::ProjectTrust,
        Self::ChatReopens,
        Self::LinkedPrompts,
        Self::DeviceSessions,
        Self::DeviceSessionsV2,
        Self::StartUpdate,
        Self::UpdateStatus,
        Self::TerminalTyping,
        Self::DaemonLeaving,
        Self::ChatOwnWindow,
        Self::WorkFetch,
        Self::ProjectTrustV2,
        Self::ChatRequestTimes,
        Self::DaemonShutdownWaiting,
        Self::WorktreeRemovalBlocker,
        Self::ModelCatalog,
        Self::CommandJson,
        Self::AgentSlots,
        Self::ChatBranchBefore,
        Self::ChatResumesAfterStop,
        Self::BotAutomations,
        Self::BotTriggers,
        Self::AutomationDiscardFound,
        Self::DevicePrompts,
        Self::PromptDevices,
        Self::DeviceDraftCommands,
        Self::DeviceAnswerers,
        Self::WorktreeCleanup,
        Self::DaemonSettings,
        Self::RenameProject,
        Self::TerminalsRunning,
        Self::BotImages,
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::WorkspaceSequence => "workspace.sequence.v1",
            Self::WorkspaceSequenceNamed => "workspace.sequence.named.v1",
            Self::ChatOpenHistory => "chat.open_history.v1",
            Self::ResolveExistingChat => "chat.resolve_existing.v1",
            Self::ReopenObservedProject => "workspace.project.reopen_observed.v1",
            Self::DeviceEditorFile => "device.editor.file.v1",
            Self::DeviceWorktreeRemoval => "device.worktree.removal.v1",
            Self::PrepareTerminalTranscript => "terminal.prepare_transcript.v1",
            Self::RecoverTerminal => "terminal.recover.v1",
            Self::AttachCheckedTerminal => "terminal.attach_checked.v1",
            Self::ChatAnswerPending => "chat.answer_pending.v1",
            Self::ChatPendingRequests => "chat.pending_requests.v1",
            Self::PhoneWatching => "mobile.phone_watching.v1",
            Self::DeviceReadImageAsset => "device.read_image_asset.v1",
            Self::ArtifactShow => "conversation.artifact.show.v1",
            Self::DeviceRepositorySaveParts => "device.repository.save_parts.v1",
            Self::DeviceTerminalFilePart => "device.terminal_file.part.v1",
            Self::TerminalHookActivity => "terminal.hook_activity.v1",
            Self::CandidateRevision => "candidate.revision.v1",
            Self::CandidateList => "candidate.list.v1",
            Self::DeviceAccountsHistory => "device.accounts.history.v1",
            Self::AutomationRunDetail => "automation.run_detail.v1",
            Self::AutomationOpenPane => "automation.open_pane.v1",
            Self::AutomationVisibility => "automation.visibility.v1",
            Self::MobileSessions => "mobile.sessions.v1",
            Self::DeviceRoutingUsage => "device.accounts.routing_usage.v1",
            Self::DeviceIdentity => "device.identity.v1",
            Self::UpdateInterruptionImpact => "update.interruption_impact.v1",
            Self::ChatChildren => "agent.chat_children.v1",
            Self::ChatAutomations => "automation.chat_related.v1",
            Self::AgentSchedule => "agent.schedule.v1",
            Self::DeviceRelay => "device.relay.v1",
            Self::DeviceRelayStatus => "device.relay_status.v1",
            Self::AutomationJson => "automation.json.v1",
            Self::SessionListing => "agent.session_listing.v1",
            Self::PersonStanding => "connection.person_standing.v1",
            Self::ChatAccountRoute => "chat.account_route.v1",
            Self::RemoveAgentName => "workspace.agent_name.remove.v1",
            Self::AgentSettings => "agent.settings.v1",
            Self::Arrange => "workspace.arrange.v1",
            Self::WorktreeDeletion => "worktree.deletion.v1",
            Self::WorktreeDisconnected => "worktree.away.v1",
            Self::WorktreeDiscards => "worktree.discards.v1",
            Self::CandidateItems => "candidate.items.v1",
            Self::StewardQueue => "steward.queue.v1",
            Self::WorktreeClearing => "worktree.clearing.v1",
            Self::PhoneAccess => "mobile.phone_access.v1",
            Self::ChatUnfinished => "chat.unfinished.v1",
            Self::MobileSessionsV2 => "mobile.sessions.v2",
            Self::SessionListingV2 => "agent.session_listing.v2",
            Self::FindInTranscript => "agent.transcript_find.v1",
            Self::ChatLatest => "chat.latest.v1",
            Self::DeviceAccountModels => "device.accounts.models.v1",
            Self::AccountCheck => "device.accounts.check.v1",
            Self::AccountOwnSettings => "device.accounts.own_settings.v1",
            Self::UsageReport => "usage.report.v1",
            Self::AccountReport => "account.report.v1",
            Self::ChatRunningCommands => "chat.running_commands.v1",
            Self::LimitWaits => "chat.limit_waits.v1",
            Self::ChatSent => "chat.sent.v1",
            Self::WorkHolders => "work.holders.v1",
            Self::WorkShow => "work.show.v1",
            Self::WorkSentBack => "work.sent_back.v1",
            Self::StartAgent => "agent.start.v1",
            Self::ChatSettle => "chat.settle.v1",
            Self::ChatFind => "chat.find.v1",
            Self::ChatStop => "chat.stop.v1",
            Self::PullRequestMerge => "pull_request.merge.v1",
            Self::InterruptAgent => "agent.interrupt.v1",
            Self::StartAttached => "agent.start_attached.v1",
            Self::CheckoutChannel => "workspace.checkout_channel.v1",
            Self::ChatContinueOn => "chat.continue_on.v1",
            // No request: the daemon takes a chat whose execution environment
            // names one of `agent_recovery::documented_claude_setting`.
            Self::ChatClaudeSettings => "chat.claude_settings.v1",
            Self::HostedChat => "chat.hosted.v1",
            Self::RestartHostedChat => "chat.restart_hosted.v1",
            Self::DeviceFileReplace => "device.file.replace.v1",
            Self::WorktreeRestore => "worktree.restore.v1",
            Self::AgentsLost => "agent.lost.v1",
            Self::PresentNotices => "notifications.presenter.v1",
            Self::ShowDeviceNotices => "notifications.device.v1",
            Self::AttendedSide => "notifications.attended.v1",
            Self::WorktreeCreation => "device.worktree.creation.v1",
            Self::EndCodexForChat => "terminal.end_codex.v1",
            Self::AgentStandings => "agent.standing.v1",
            Self::WatchFiles => "device.files.watch.v1",
            Self::SearchFiles => "device.files.search.v1",
            Self::ChatWaitingWork => "chat.waiting_work.v1",
            Self::SendOnce => "agent.send_once.v1",
            Self::SendAsking => "agent.send_asking.v1",
            Self::ChatTaskStop => "chat.stop_task.v1",
            Self::ProjectTrust => "project.trust.v1",
            Self::ChatReopens => "chat.reopens.v1",
            // No request: the daemon shows a prompt a linked computer's
            // session gives an agent as that session's, or refuses it.
            Self::LinkedPrompts => "agent.linked_prompts.v1",
            Self::DeviceSessions => "device.sessions.v1",
            Self::DeviceSessionsV2 => "device.sessions.v2",
            Self::StartUpdate => "update.start.v1",
            Self::UpdateStatus => "update.status.v1",
            Self::TerminalTyping => "terminal.typing.v1",
            Self::DaemonLeaving => "daemon.leaving.v1",
            Self::ChatOwnWindow => "chat.own_window.v1",
            Self::WorkFetch => "work.fetch.v1",
            Self::ProjectTrustV2 => "project.trust.v2",
            Self::ChatRequestTimes => "chat.request_times.v1",
            Self::DaemonShutdownWaiting => "daemon.shutdown_waiting.v1",
            Self::WorktreeRemovalBlocker => "worktree.removal_blocker.v1",
            Self::ModelCatalog => "models.catalog.v1",
            Self::CommandJson => "command.json.v1",
            Self::AgentSlots => "agent.slots.v1",
            Self::ChatBranchBefore => "chat.branch_before.v1",
            Self::ChatResumesAfterStop => "chat.resumes_after_stop.v1",
            Self::BotAutomations => "automation.bots.v1",
            Self::BotTriggers => "automation.triggers.v1",
            Self::AutomationDiscardFound => "automation.discard_found.v1",
            Self::DevicePrompts => "device.prompts.v3",
            Self::PromptDevices => "automation.prompt_devices.v1",
            Self::DeviceDraftCommands => "device.draft_commands.v2",
            Self::DeviceAnswerers => "device.answerers.v1",
            Self::WorktreeCleanup => "worktree.cleanup.v1",
            Self::DaemonSettings => "settings.daemon.v1",
            Self::RenameProject => "workspace.project.rename.v1",
            Self::TerminalsRunning => "terminal.running.v1",
            Self::BotImages => "automation.images.v1",
        }
    }

    pub(crate) fn from_name(name: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|entry| entry.name() == name)
    }

    fn bit(self) -> u128 {
        1 << self as u8
    }
}

/// The locally understood feature names from a single hello.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Capabilities(u128);

/// A bit past the last would wrap around in a release build and stand for
/// another capability.
const _: () = assert!(Capability::ALL.len() <= u128::BITS as usize);

impl Capabilities {
    /// The control connection does not handle streaming terminal replay.
    pub fn for_control_client() -> Self {
        Self::supported().without(Capability::AttachCheckedTerminal)
    }

    pub fn supported() -> Self {
        Self(
            Capability::ALL
                .iter()
                .fold(0, |bits, name| bits | name.bit()),
        )
    }

    pub fn only(capability: Capability) -> Self {
        Self(capability.bit())
    }

    pub fn contains(self, capability: Capability) -> bool {
        self.0 & capability.bit() != 0
    }

    pub fn intersect(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    pub fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub fn with(self, capability: Capability) -> Self {
        Self(self.0 | capability.bit())
    }

    pub fn without(self, capability: Capability) -> Self {
        Self(self.0 & !capability.bit())
    }

    pub fn with_frame(self, envelope: impl Serialize) -> impl Serialize {
        self.with_device_id(envelope, None)
    }

    pub fn with_device_id(
        self,
        envelope: impl Serialize,
        device_id: Option<DeviceId>,
    ) -> impl Serialize {
        Trailer {
            capabilities: self,
            device_id,
            turn: None,
        }
        .with_frame(envelope)
    }
}

/// Everything a hello can say after its envelope.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Trailer {
    pub capabilities: Capabilities,
    /// The identity offer can name the expected device. An accepted reply
    /// carries the actual device. Legacy readers ignore the parameterized name.
    pub device_id: Option<DeviceId>,
    pub turn: Option<DaemonTurn>,
}

impl Trailer {
    pub fn with_frame(self, envelope: impl Serialize) -> impl Serialize {
        use std::fmt::Write as _;
        const WRITES: &str = "writing to a String cannot fail";

        let mut names = String::new();
        for capability in Capability::ALL
            .iter()
            .copied()
            .filter(|cap| self.capabilities.contains(*cap))
        {
            if !names.is_empty() {
                names.push('\n');
            }
            names.push_str(capability.name());
            if capability == Capability::DeviceIdentity
                && let Some(id) = self.device_id
            {
                write!(names, "={id}").expect(WRITES);
            }
        }
        if let Some(turn) = self.turn {
            if !names.is_empty() {
                names.push('\n');
            }
            write!(names, "{TURN}={turn}").expect(WRITES);
        }
        (envelope, MAGIC, names)
    }
}

/// The baseline envelope and the result of decoding its optional trailer.
pub struct Hello<T> {
    pub envelope: T,
    pub capabilities: Result<Option<Capabilities>, postcard::Error>,
    pub device_id: Option<DeviceId>,
    pub turn: Option<DaemonTurn>,
}

impl<T: DeserializeOwned> Hello<T> {
    pub fn decode(payload: &[u8]) -> Result<Self, FrameError> {
        let (envelope, trailing) = postcard::take_from_bytes(payload)?;
        let (mut device_id, mut turn) = (None, None);
        let capabilities = read_trailer(trailing).map(|trailer| {
            trailer.map(|trailer| {
                device_id = trailer.device_id;
                turn = trailer.turn;
                trailer.capabilities
            })
        });
        Ok(Self {
            envelope,
            capabilities,
            device_id,
            turn,
        })
    }
}

impl Hello<ServerEnvelope> {
    /// A daemon's answer to a greeting, in the protocol it names: a refusal
    /// comes in the daemon's own, whatever the greeting's was.
    pub fn decode_answer(payload: &[u8]) -> Result<Self, FrameError> {
        let (protocol, _) = postcard::take_from_bytes::<u16>(payload)?;
        decoding_from(protocol, || Self::decode(payload))
    }
}

/// Reads one [`Hello::decode_answer`].
pub fn read_answer(
    reader: &mut impl Read,
    maximum: usize,
) -> Result<Option<Hello<ServerEnvelope>>, FrameError> {
    read_frame_decoding(reader, maximum, Hello::decode_answer)
}

/// Read one handshake frame. Callers decide whether the envelope admits
/// capability negotiation before consulting the result for its trailer.
pub fn read_hello<T: DeserializeOwned>(
    reader: &mut impl Read,
    maximum: usize,
) -> Result<Option<Hello<T>>, FrameError> {
    read_frame_decoding(reader, maximum, Hello::decode)
}

fn read_trailer(trailing: &[u8]) -> Result<Option<Trailer>, postcard::Error> {
    let Some(trailing) = trailing.strip_prefix(&MAGIC) else {
        return Ok(None);
    };
    let (names, remaining): (&str, _) = postcard::take_from_bytes(trailing)?;
    if !remaining.is_empty() {
        return Err(postcard::Error::DeserializeBadEncoding);
    }
    let names = whole_names(names);
    let mut read = Trailer::default();
    for name in names.split('\n') {
        if let Some(capability) = Capability::from_name(name) {
            read.capabilities = read.capabilities.with(capability);
        } else if let Some((name, value)) = name.split_once('=') {
            if name == Capability::DeviceIdentity.name() {
                read_once(&mut read.device_id, value)?;
                read.capabilities = read.capabilities.with(Capability::DeviceIdentity);
            } else if name == TURN {
                read_once(&mut read.turn, value)?;
            }
        }
    }
    Ok(Some(read))
}

fn read_once<T: std::str::FromStr>(
    read: &mut Option<T>,
    value: &str,
) -> Result<(), postcard::Error> {
    let value = value
        .parse()
        .map_err(|_| postcard::Error::DeserializeBadEncoding)?;
    match read.replace(value) {
        None => Ok(()),
        Some(_) => Err(postcard::Error::DeserializeBadEncoding),
    }
}

/// The names that end within the first [`MAX_READ_NAMES_BYTES`].
fn whole_names(names: &str) -> &str {
    if names.len() <= MAX_READ_NAMES_BYTES {
        return names;
    }
    let end = names.as_bytes()[..=MAX_READ_NAMES_BYTES]
        .iter()
        .rposition(|byte| *byte == b'\n')
        .unwrap_or(0);
    &names[..end]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal_ipc::{MAX_FRAME_BYTES, read_frame, write_frame};

    #[test]
    fn device_identity_hello_preserves_the_base_envelope() {
        use crate::{
            model::{BootId, HostIncarnation, HostSessionId, HostSessionProof},
            terminal_ipc::{
                ClientEnvelope, ClientRequest, ServerEnvelope, ServerMessage, ServerResponse,
            },
        };

        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/wire-formats/device-identity-hello.json"
        ))
        .unwrap();
        let version = 300;
        let offer = ClientEnvelope {
            version,
            request_id: 1,
            proof: None,
            request: ClientRequest::Connect {
                expected_host: None,
                resume: Vec::new(),
            },
        };
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("session"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("incarnation"),
        };
        let answer = ServerEnvelope {
            version,
            request_id: Some(1),
            proof: proof.clone(),
            message: ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof,
                    resumed: Vec::new(),
                },
            },
        };
        let id = "b6fee368-3b3e-415a-b33b-5c271ed98ba6".parse().unwrap();
        let capability = Capabilities::only(Capability::DeviceIdentity);
        let mut request = Vec::new();
        write_frame(&mut request, &capability.with_frame(&offer)).unwrap();
        let mut response = Vec::new();
        write_frame(&mut response, &capability.with_device_id(&answer, Some(id))).unwrap();
        assert_eq!(fixture["request"], crate::digest::hex(&request));
        assert_eq!(fixture["response"], crate::digest::hex(&response));

        assert_eq!(read_frame(&mut request.as_slice()).unwrap(), Some(offer));
        assert_eq!(read_frame(&mut response.as_slice()).unwrap(), Some(answer));
        let hello = read_hello::<ServerEnvelope>(&mut response.as_slice(), MAX_FRAME_BYTES)
            .unwrap()
            .unwrap();
        assert_eq!(hello.device_id, Some(id));
        assert_eq!(hello.capabilities.unwrap(), Some(capability));
    }

    #[test]
    fn capability_hello_preserves_legacy_postcard_decoding() {
        let mut frame = Vec::new();
        write_frame(&mut frame, &Capabilities::supported().with_frame(283_u16)).unwrap();
        assert_eq!(read_frame(&mut frame.as_slice()).unwrap(), Some(283_u16));
        let hello = read_hello::<u16>(&mut frame.as_slice(), MAX_FRAME_BYTES)
            .unwrap()
            .unwrap();
        assert_eq!(hello.envelope, 283);
        assert_eq!(hello.capabilities.unwrap(), Some(Capabilities::supported()));

        frame.clear();
        let device: DeviceId = "b6fee368-3b3e-415a-b33b-5c271ed98ba6".parse().unwrap();
        write_frame(
            &mut frame,
            &Capabilities::supported().with_device_id(283_u16, Some(device)),
        )
        .unwrap();
        let hello = read_hello::<u16>(&mut frame.as_slice(), MAX_FRAME_BYTES)
            .unwrap()
            .unwrap();
        assert_eq!(hello.envelope, 283);
        assert_eq!(hello.device_id, Some(device));
        assert_eq!(hello.capabilities.unwrap(), Some(Capabilities::supported()));

        frame.clear();
        write_frame(&mut frame, &273_u16).unwrap();
        let hello = read_hello::<u16>(&mut frame.as_slice(), MAX_FRAME_BYTES)
            .unwrap()
            .unwrap();
        assert_eq!(hello.envelope, 273);
        assert_eq!(hello.capabilities.unwrap(), None);
    }

    /// Adding a name past the limit needs a new protocol version.
    #[test]
    fn every_capability_has_its_own_bit_and_all_fit_in_one_hello() {
        let mut bits = 0;
        for capability in Capability::ALL {
            assert_eq!(bits & capability.bit(), 0, "{capability:?}");
            bits |= capability.bit();
        }
        assert_eq!(bits, Capabilities::supported().0);
        let device: DeviceId = "b6fee368-3b3e-415a-b33b-5c271ed98ba6".parse().unwrap();
        let mut frame = Vec::new();
        write_frame(
            &mut frame,
            &Trailer {
                capabilities: Capabilities::supported(),
                device_id: Some(device),
                turn: Some(u64::MAX.to_string().parse().unwrap()),
            }
            .with_frame(()),
        )
        .unwrap();
        assert!(frame.len() <= MAX_SENT_NAMES_BYTES, "{} bytes", frame.len());
    }

    #[test]
    fn a_hello_names_the_turn_beside_any_capabilities_and_no_unusable_one() {
        for capabilities in [Capabilities::default(), Capabilities::supported()] {
            let trailer = Trailer {
                capabilities,
                device_id: None,
                turn: Some(DaemonTurn::FIRST.next()),
            };
            let mut frame = Vec::new();
            write_frame(&mut frame, &trailer.with_frame(283_u16)).unwrap();
            let hello = read_hello::<u16>(&mut frame.as_slice(), MAX_FRAME_BYTES)
                .unwrap()
                .unwrap();
            assert_eq!(hello.envelope, 283);
            assert_eq!(hello.capabilities.unwrap(), Some(capabilities));
            assert_eq!(hello.turn, trailer.turn);
        }
        for names in [
            "daemon.turn.v1=0",
            "daemon.turn.v1=second",
            "daemon.turn.v1=1\ndaemon.turn.v1=2",
        ] {
            let mut frame = Vec::new();
            write_frame(&mut frame, &(283_u16, MAGIC, names)).unwrap();
            let hello = read_hello::<u16>(&mut frame.as_slice(), MAX_FRAME_BYTES)
                .unwrap()
                .unwrap();
            assert!(hello.capabilities.is_err(), "{names}");
            assert_eq!(hello.turn, None);
        }
    }

    #[test]
    fn capability_hello_ignores_unknown_and_repeated_names() {
        let mut frame = Vec::new();
        write_frame(
            &mut frame,
            &(
                283_u16,
                MAGIC,
                "workspace.sequence.v1\nfuture.v1\nworkspace.sequence.named.v1\nworkspace.sequence.v1",
            ),
        )
        .unwrap();
        let hello = read_hello::<u16>(&mut frame.as_slice(), MAX_FRAME_BYTES)
            .unwrap()
            .unwrap();
        assert_eq!(hello.envelope, 283);
        let names = hello.capabilities.unwrap().unwrap();
        assert!(names.contains(Capability::WorkspaceSequence));
        assert!(names.contains(Capability::WorkspaceSequenceNamed));
        assert!(!names.contains(Capability::RecoverTerminal));
        assert!(!names.contains(Capability::AttachCheckedTerminal));
        assert!(!names.contains(Capability::PrepareTerminalTranscript));
    }

    #[test]
    fn a_hello_of_more_than_2048_bytes_is_read() {
        let mut names = "future.v1\n".repeat(256);
        names.push_str("workspace.sequence.v1");
        let mut frame = Vec::new();
        write_frame(&mut frame, &(283_u16, MAGIC, names)).unwrap();
        let hello = read_hello::<u16>(&mut frame.as_slice(), MAX_FRAME_BYTES)
            .unwrap()
            .unwrap();
        assert!(
            hello
                .capabilities
                .unwrap()
                .unwrap()
                .contains(Capability::WorkspaceSequence)
        );
    }

    #[test]
    fn capability_hello_refuses_a_truncated_trailer() {
        let mut frame = Vec::new();
        write_frame(&mut frame, &(283_u16, MAGIC)).unwrap();
        assert!(
            read_hello::<u16>(&mut frame.as_slice(), MAX_FRAME_BYTES)
                .unwrap()
                .unwrap()
                .capabilities
                .is_err()
        );
    }

    #[test]
    fn a_hello_past_what_is_read_keeps_the_whole_names_before_it() {
        let known = "workspace.sequence.v1\n";
        // The second name starts before the limit and ends after it.
        let filler = "x".repeat(MAX_READ_NAMES_BYTES - known.len() - 5);
        for names in [
            format!("{known}{filler}\nworkspace.sequence.named.v1"),
            format!("{known}{}", "x".repeat(MAX_READ_NAMES_BYTES)),
        ] {
            let mut frame = Vec::new();
            write_frame(&mut frame, &(283_u16, MAGIC, names)).unwrap();
            let hello = read_hello::<u16>(&mut frame.as_slice(), MAX_FRAME_BYTES)
                .unwrap()
                .unwrap();
            assert_eq!(hello.envelope, 283);
            assert_eq!(
                hello.capabilities.unwrap(),
                Some(Capabilities::default().with(Capability::WorkspaceSequence))
            );
        }

        let mut frame = Vec::new();
        let one = "x".repeat(MAX_READ_NAMES_BYTES + 1);
        write_frame(&mut frame, &(283_u16, MAGIC, one)).unwrap();
        let hello = read_hello::<u16>(&mut frame.as_slice(), MAX_FRAME_BYTES)
            .unwrap()
            .unwrap();
        assert_eq!(hello.capabilities.unwrap(), Some(Capabilities::default()));
    }
}
