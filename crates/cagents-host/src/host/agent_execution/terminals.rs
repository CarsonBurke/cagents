//! What a connection that authenticated as an agent session may do. It reads
//! every terminal. What else it may change depends on the session's
//! approvals, which are re-read on every request:
//!
//! - An agent whose approvals are limited changes only what its lineage
//!   controls: its own session, the terminals it started and the sessions of
//!   the agents it delegated to. Its sandbox and its provider's approvals are
//!   what make that a boundary.
//! - An agent with Full approvals runs unsandboxed, as the person's own user,
//!   with nothing asking it first. Nothing stops such a process from acting
//!   as the person by other means (`systemd-run --user`, the person's shell
//!   startup files), so refusing it ownership is no boundary; it only stops
//!   legitimate work such as a lead agent arranging its workers' panes and
//!   channels. It may also change other sessions, type into the terminals
//!   their agents run in and change the shared workspace,
//!   and each such change is logged with the agent's lineage, while a
//!   request that carries an authority must carry its own, so the services
//!   that record who acted record the agent. What it may do so includes
//!   linking devices, managing provider accounts and allowing phones.
//! - Some requests stay the person's whatever the agent's approvals:
//!   [`Guardrail`] lists them. They are consent guardrails, not security
//!   boundaries: a request there is the person's own decision, speaks for
//!   them, or decides whether a request for their decision reaches them.
//!
//! Starting a terminal, typing into one the agent started, and opening,
//! closing or driving its browser panes are the agent's own work, which it
//! could do outside cagents with `tmux` or a browser of its own: its provider
//! already approved, or asked the person about, the `cagents` command that
//! requests it. They are refused only to a session a sandbox confines, or may
//! confine, since the terminal or browser runs outside it: see
//! [`Ceiling::sandbox`](crate::agent_execution::permission::Ceiling::sandbox).
//! Typing into its own session or a delegated agent's could answer their
//! permission prompts, so that requires Full, as approving a child's request
//! does. So does typing into another session's, which [`Elsewhere`] limits to
//! terminals where what is typed isn't taken for the person's. A lineage acts only on the browser panes it or an agent it delegated
//! to opened: see [`crate::browser_agent`]. A linked computer's session is
//! held to the lineage rule and to Full for this work whatever its approvals,
//! since it runs on another computer. Hosted peers must authenticate before
//! doing anything that needs a caller.
use super::registry;
use crate::{
    agent_execution::{Authority, Lineage, Origin, permission::Ceiling},
    host::state::{ClientId, SharedHost},
    model::{TerminalId, TerminalSession},
    terminal_ipc::{ClientRequest, ProtocolError, ProtocolErrorCode},
};

enum Access<'a> {
    /// Reads, or presentation private to this connection.
    Open,
    /// Changes a terminal that other connections share.
    Control(TerminalId),
    /// Sends input to a terminal's program, as a person typing, pasting or
    /// clicking at it would.
    Input(TerminalId),
    Spawn(&'a TerminalSession),
    /// Moves or names a pane, or names a channel. The handler authorizes the
    /// pane it reads, at the view revision it changes it at, with
    /// [`authorize_pane`].
    Place,
    /// About agent browser panes. The handler authorizes the pane it reads
    /// against the lineages the caller controls.
    Browser(&'a crate::browser_agent::Request),
    AccountReset,
    /// The service handler authenticates this request's own credential.
    Scoped(&'a Authority),
    /// Changes the person's workspace, daemon or another session's work
    /// rather than the caller's own: an agent with Full approvals may.
    Shared,
    /// As [`Access::Shared`], but admission doesn't log it: it is a read, or
    /// an [`Act`] that its handler logs once it knows what came of it.
    SharedUnlogged,
    /// The person's alone, whatever the agent's approvals.
    Person(Guardrail),
}

/// Why a request stays the person's even for an agent with Full approvals.
/// Each is a consent guardrail, not a security boundary: an unsandboxed
/// agent could reach the same effect another way, and these refusals keep a
/// well-behaved one from taking the person's decision, or voice, by accident.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::host) enum Guardrail {
    /// Answering a conversation's request in its pane, which hands the
    /// provider the answer, and any words with it, as the person's.
    Permissions,
    /// Changing what a conversation may do without asking: its permission
    /// mode, settings and reviewer.
    Modes,
    /// Words a conversation would record as the person's own.
    Voice,
    /// The window's own start, resume and hand-over of a conversation or
    /// terminal, which records the result as the person's or hands another
    /// session's lineage to the caller, and the pane descriptors it starts
    /// and resumes them from.
    WindowSessions,
    /// Where the person is watching and what they have seen, which decides
    /// whether a request for their decision reaches them.
    Attention,
    /// Operating a cagents agent from its conversation, which takes it over
    /// from the session that started it and records the person as having
    /// done so.
    AgentTakeover,
    /// The name the person gave a pane or channel, which shows over any an
    /// agent gives it.
    Names,
    /// What a project is called.
    ProjectNames,
    /// Which projects chats trust, so that they start with what those bring.
    ProjectTrust,
    /// Whether this computer deletes finished worktrees automatically, and how
    /// long it waits first.
    WorktreeCleanup,
    /// The other settings in `settings.toml` that the daemon goes by, such as
    /// what starts by itself after a reboot.
    DaemonSettings,
    /// Which linked computers' automations may answer the prompts here, and
    /// which devices' prompts the automations here may.
    LinkedAnswerers,
}

impl Guardrail {
    pub(in crate::host) fn refusal(self) -> String {
        let (what, instead) = match self {
            Self::Permissions => (
                "Only the person answers a request in its conversation, which records the answer as theirs",
                "Answer an agent's with `cagents agent answer`, which records this agent.",
            ),
            Self::Modes => (
                "Only the person changes what a conversation may do without asking",
                "Ask the person to change it in cagents.",
            ),
            Self::Voice => (
                "Only the person speaks in their own name in a conversation: it would record this as theirs",
                "Use `cagents send`, which says it came from this agent.",
            ),
            Self::WindowSessions => (
                "A window writes what its panes show, and starts, resumes and hands over the person's own conversations and terminals, which records them as the person's",
                "Use `cagents agent spawn`, `cagents resume`, `cagents terminal spawn` or `cagents channel move`, which record this agent.",
            ),
            Self::Attention => (
                "Only the person's window and phone say where the person is watching and what they have seen, which decides whether a request for their decision reaches them",
                "Ask the person, or message them with `cagents send`.",
            ),
            Self::AgentTakeover => (
                "Operating a cagents agent from its conversation takes it over from the session that started it, as the person",
                "Its owner, or an agent on this computer with Full approvals, controls it with `cagents agent answer`, `cagents agent interrupt` and `cagents agent close`; message it with `cagents send`.",
            ),
            Self::Names => (
                "Only the person gives or changes their own name for a pane or channel",
                "Name it with `cagents pane rename` or `cagents channel rename`, which give the agent's name; it shows unless the person names it.",
            ),
            Self::ProjectNames => (
                "Only the person names a project",
                "Ask the person to rename it on the project's page in cagents.",
            ),
            Self::ProjectTrust => (
                "Only the person says which projects chats trust",
                "Ask the person to change it in Settings, under Projects.",
            ),
            Self::WorktreeCleanup => (
                "Only the person changes whether finished worktrees are deleted automatically",
                "Ask the person to change it in Settings, under Projects.",
            ),
            Self::DaemonSettings => (
                "Only the person changes cagents’ settings from another computer",
                "Ask the person to change it in Settings.",
            ),
            Self::LinkedAnswerers => (
                "Only the person chooses which computers' bots answer permission prompts",
                "Ask the person to choose with `cagents bot devices`, or to stop one with `cagents device answering --stop COMPUTER`, in a terminal outside cagents.",
            ),
        };
        format!("{what}. {instead}")
    }
}

/// Classified without a fallback arm, so every new request has to choose.
fn access(request: &ClientRequest) -> Access<'_> {
    use ClientRequest as R;
    use Guardrail as G;
    match request {
        R::WatchMobile { topic: crate::terminal_ipc::MobileWatch::BridgePresence }
        | R::ReadMobileBridges { .. } => Access::Shared,
        R::RegisterMobileBridge(_) => Access::Person(G::Attention),
        R::Connect { .. }
        | R::Authenticate { .. }
        | R::BuildInfo
        | R::StartupState
        | R::DaemonStatus
        | R::ProviderStatus
        | R::List
        | R::ListPage { .. }
        | R::ReadTerminalLineage { .. }
        | R::ListResidentTerminals
        | R::WatchTerminals
        | R::WatchMobile { .. }
        | R::WatchWorkspaceModel
        | R::ReadWorkspaceModel
        | R::ReadWorkspaceView { .. }
        | R::ReadWorkspaceSnapshot
        | R::ReadWorkspaceMetadata { .. }
        | R::ReadTerminalRemovalBasis { .. }
        | R::ReadCapturedTerminalRemovalBasis { .. }
        | R::Attach { .. }
        | R::Detach { .. }
        | R::SetVisibility { .. }
        | R::Hibernate { .. }
        | R::Resume { .. }
        | R::Snapshot { .. }
        | R::AcknowledgeRedraw { .. }
        | R::TerminalAcknowledge { .. }
        | R::SearchTerminal { .. }
        | R::CopyTerminalSelection { .. }
        | R::Work(
            crate::work::Request::Board { .. }
            | crate::work::Request::RemovalPlan { .. }
            | crate::work::Request::Snapshots { .. },
        )
        | R::WatchWork
        // A linked computer's session resolves paths on this device as it
        // starts agents; nothing else of a device's files is open to it.
        | R::DeviceOperation {
            operation:
                crate::device_service::Operation::Home
                | crate::device_service::Operation::Discover { .. },
        }
        | R::PeerChallenge
        | R::PeerAuthenticate { .. }
        // Admitted only so its handler can explain that it was removed.
        | R::RetiredChannelWork => Access::Open,
        R::Candidates { authority, request } => {
            use crate::candidates::Request::*;
            match request {
                List { .. } | Show { .. } | Timeline { .. } | ByChannel { .. } => Access::Open,
                // What the person has seen, which an agent's look is not.
                MarkViewed { .. } => Access::Person(G::Attention),
                Create { .. } | Update { .. } | Comment { .. } | Promote { .. } | Discard { .. }
                | Feedback { .. } | Queue { .. } | FinishStewarding { .. } | EnsureChannel { .. } => Access::Scoped(authority),
            }
        }
        R::Input { terminal_id, .. }
        | R::Paste { terminal_id, .. }
        | R::Key { terminal_id, .. }
        | R::Mouse { terminal_id, .. }
        | R::Focus { terminal_id, .. } => Access::Input(*terminal_id),
        R::Scroll { terminal_id, .. }
        | R::Resize { terminal_id, .. }
        | R::SetTheme { terminal_id, .. }
        | R::ClearTerminalScrollback { terminal_id }
        | R::ShutdownTerminal { terminal_id }
        | R::CloseTerminalChecked { terminal_id, .. } => Access::Control(*terminal_id),
        R::ReleaseCompletedTerminal { session, .. } | R::CloseTerminalSource { session, .. } => {
            Access::Control(session.id)
        }
        R::Spawn { session, .. } => Access::Spawn(session),
        R::MovePane { .. } | R::Rename { .. } | R::OpenFile(_) => Access::Place,
        R::Browser(request) => Access::Browser(request),
        R::DeviceOperation { operation } => device_operation(operation),
        R::Agent { authority, .. }
        | R::Automation { authority, .. }
        | R::Command { authority, .. }
        | R::SignDeviceChallenge { authority, .. } => Access::Scoped(authority),
        R::ChatCommand { command, .. } | R::ChatDeliver { command, .. } => chat_command(command),
        R::EditWorkspaceModel { edit } | R::ApplyWorkspaceEdit { edit } => workspace_edit(edit),
        // The window's own terminal starts: a retry or a pending start
        // continues a pane's session, unlike `Spawn`, which an agent may
        // use only for a new terminal.
        R::CompletePendingTerminal { .. }
        | R::SpawnTerminalRetry { .. }
        | R::AbandonExitedTerminal { .. }
        | R::ChatStart { .. }
        | R::ChatStartInPane { .. }
        | R::ChatResumeDirect { .. }
        | R::ChatPreview { .. }
        | R::ChatStartSelected { .. }
        | R::ChatReturnTerminal { .. }
        | R::ChatCommitTerminal { .. }
        | R::VerifyChatTerminalHandoff { .. }
        | R::ChatPrepareResume { .. }
        | R::ChatPrepareResumeWithQueue { .. }
        | R::ChatPreparePaneResume { .. }
        | R::ChatReplaceLocalDraft { .. }
        | R::ChatQueueRecipientScope { .. }
        | R::ChatReadExitedQueuePage { .. }
        | R::ChatReadExitedQueue { .. }
        | R::ChatReadRetiredQueueAttestation { .. }
        | R::ChatCommitExitedQueue { .. }
        | R::ChatRecoverAccount { .. } => Access::Person(G::WindowSessions),
        R::DeviceTrust { .. } => Access::SharedUnlogged,
        // Retired: the automations that answer prompts are managed as
        // automations.
        R::RetiredPermissionReviewer => Access::Person(G::Modes),
        R::WatchNotifications { .. }
        | R::NotificationPresence { .. }
        | R::NotificationPreferencesChanged { .. }
        | R::AcknowledgeNotification { .. }
        | R::ObserveReviewRequests { .. }
        | R::ObserveReviewMonitor { .. }
        | R::ChatVisibility { .. }
        | R::ChatAcknowledge { .. }
        | R::ChatHoldsFollowups { .. } => Access::Person(G::Attention),
        R::ReserveTerminalIds
        | R::RetryPendingTerminalSave { .. }
        | R::ProviderUpdate { .. }
        | R::ProviderManage { .. }
        | R::Shutdown
        | R::ShutdownV1 { .. }
        | R::PrepareUpgrade { .. }
        | R::UpgradeImpact { .. }
        | R::PrepareConfirmedUpgrade { .. }
        | R::ResolveUpgradeChat { .. }

        | R::RefreshAgentActivity { .. }
        | R::ReadNotifications
        | R::SendTestNotification
        | R::SendTestMobileNotification
        | R::ChatAttach { .. }
        | R::ChatDetach { .. }
        | R::ChatRead { .. }
        | R::ChatClose { .. }
        | R::ChatCloseRetained { .. }
        | R::BeginChatClose { .. }
        | R::ReadChatClose { .. }
        | R::AcknowledgeChatClose { .. }
        | R::ChatLostProcesses { .. }
        | R::ChatCapacitySet { .. }
        | R::ChatReleaseInspect { .. }
        | R::ChatRelease { .. }
        | R::ChatList
        | R::ChatListPage { .. }
        | R::ChatCandidates { .. }
        | R::WatchConversationPullRequests { .. }
        | R::WatchDeviceStats
        | R::Work(crate::work::Request::Pin { .. } | crate::work::Request::PinCard { .. }) => {
            Access::Shared
        }
        R::ChatCapacityInspect | R::Work(crate::work::Request::Remove(_)) => {
            Access::SharedUnlogged
        }
    }
}

/// An edit to the shared workspace. Arranging, naming and closing panes,
/// channels and projects is anyone's with Full approvals, but an agent names
/// them as itself: the person's own names stay theirs. Writing what a pane
/// shows is the window's: a pane's session descriptor is what the window
/// starts or resumes, as the person, so a planted or changed one could start
/// a conversation in a mode the person never chose.
fn workspace_edit(edit: &crate::workspace_model::ModelEdit) -> Access<'static> {
    use crate::workspace_model::{ModelEdit as E, views::Change};
    match edit {
        E::SeedView { .. } => Access::Person(Guardrail::WindowSessions),
        E::ChangeView { change, .. } => match change {
            Change::Update { before, pane }
                if !crate::workspace_model::views::updates_source(before, pane) =>
            {
                if before.user_title == pane.user_title {
                    Access::Shared
                } else {
                    Access::Person(Guardrail::Names)
                }
            }
            Change::Insert { .. }
            | Change::InsertIfEmpty { .. }
            | Change::Update { .. }
            | Change::UpdateTerminalSource { .. } => Access::Person(Guardrail::WindowSessions),
            Change::Transfer { .. }
            | Change::Remove { .. }
            | Change::Move { .. }
            | Change::RemoveSource { .. } => Access::Shared,
        },
        E::OpenProject { .. }
        | E::ReopenProject { .. }
        | E::CloseProject { .. }
        | E::CreateChannel { .. }
        | E::ResetNavigation { .. }
        | E::ReorderNavigation { .. }
        | E::AgentRetitleChannel { .. }
        | E::SuggestChannelTitle { .. }
        | E::DeleteChannel { .. }
        | E::AgentsChanged
        | E::SuggestConversationTitle { .. }
        | E::RetiredChannelWorkChanged
        | E::RetireEmptyChannel { .. }
        | E::CloseConfirmedProject { .. }
        | E::ReorderProjects { .. }
        | E::SeedProjectOrder { .. }
        | E::RetireUnnamedChannel { .. } => Access::Shared,
        E::RetitleChannel { .. } => Access::Person(Guardrail::Names),
    }
}

/// `edit` with each name kept where whoever sent it gives names: a channel
/// an agent creates under a name takes it as the agent's, and a pane an
/// agent didn't name keeps the agent's name it has. A window publishes the
/// agent names it last heard, which may be older than the registry's.
/// Admission has already refused an agent's change to a person's name.
pub(in crate::host) fn attribute_names(
    host: &SharedHost,
    client_id: ClientId,
    edit: crate::workspace_model::ModelEdit,
) -> crate::workspace_model::ModelEdit {
    use crate::model::ChannelTitleSource;
    use crate::workspace_model::{ModelEdit as E, views::Change};
    let agent = connection_authority(host, client_id).is_ok_and(|(lineage, _)| lineage.is_some());
    match edit {
        E::CreateChannel {
            id,
            repository,
            title,
            title_source: ChannelTitleSource::Manual,
            checkout,
        } if agent && !title.is_empty() => E::CreateChannel {
            id,
            repository,
            title,
            title_source: ChannelTitleSource::Agent,
            checkout,
        },
        mut edit => {
            if !agent
                && let E::ChangeView {
                    change:
                        Change::Update { before, pane }
                        | Change::UpdateTerminalSource { before, pane, .. },
                    ..
                } = &mut edit
            {
                pane.agent_title.clone_from(&before.agent_title);
            }
            edit
        }
    }
}

/// A device operation other than the reads every session may make, which
/// [`access`] admits first.
fn device_operation(operation: &crate::device_service::Operation) -> Access<'_> {
    use crate::device_service::Operation as O;
    match operation {
        O::AccountReset { .. } => Access::AccountReset,
        O::AccountsRead | O::AccountsRefresh => Access::SharedUnlogged,
        O::AccountLifecycle { .. }
        | O::AccountsCache { .. }
        | O::AccountsUpdate { .. }
        | O::AccountLogin { .. }
        | O::AccountProbe { .. }
        | O::AccountDefault { .. }
        | O::AccountProbeAfterLogin { .. }
        | O::Home
        | O::Discover { .. }
        | O::RemoveMergedWorktree { .. }
        | O::ProjectNavigation { .. }
        | O::Skills { .. }
        | O::List { .. }
        | O::Read { .. }
        | O::Write { .. }
        | O::Git { .. }
        | O::ReadImage { .. }
        | O::ReadImageAsset { .. }
        | O::Repository(_)
        | O::CloseSessions(_)
        | O::StageImagePart(_)
        | O::CloseTerminalProof(_)
        | O::CloseTerminalRetained(_)
        | O::ImageAssetSizes(_)
        | O::ConversationHistory(_)
        | O::StageFilePart(_)
        | O::ReadFilePart(_)
        | O::ListPage { .. }
        | O::ImageStamps { .. }
        | O::RepositorySave(_) => Access::Shared,
    }
}

/// A command to a conversation the window attached to. What answers for the
/// person, changes what the conversation may do or speaks in their name
/// stays theirs; arranging or stopping its work does not.
fn chat_command(command: &crate::chat::Command) -> Access<'static> {
    use crate::chat::Command as C;
    match command {
        C::Answer { .. } | C::RevisePlan { .. } => Access::Person(Guardrail::Permissions),
        C::SetPermissionMode { .. }
        | C::UpdatePermissionSettings { .. }
        | C::DismissPermissionDenial { .. } => Access::Person(Guardrail::Modes),
        // A provider's slash commands include its own permission and login
        // commands, so a slash command is the person's as a whole.
        // Sending the person's queued message, or choosing when it goes, is
        // speaking for them too.
        C::Prompt { .. }
        | C::Slash { .. }
        | C::SideQuestion(_)
        | C::StartQueued { .. }
        | C::SendQueuedNow => Access::Person(Guardrail::Voice),
        // Only the daemon shows and runs a schedule; refused for any client.
        C::ShowSchedule(_) | C::RunScheduled { .. } => Access::Person(Guardrail::Voice),
        C::Interrupt
        // Goes on with the turn that its provider refused for want of a
        // sign-in, saying nothing new.
        | C::ResumeAfterLogin { .. }
        | C::StopSubagent { .. }
        | C::StopScheduled(_)
        // What the agent scheduled for itself, run late at the word of the
        // reader or of an agent with Full approvals acting for them, as a
        // Stop is.
        | C::RunMissed(_)
        | C::SetModel { .. }
        | C::SetFastMode { .. }
        | C::RefreshPermissions
        | C::Compact
        | C::Refresh
        | C::LoadEarlier
        | C::RemoveQueued { .. }
        | C::SetInterruptMode { .. }
        | C::ListBranches
        | C::Branch { .. }
        | C::LoadLater
        | C::LoadFileChanges { .. }
        | C::LoadFileChangePatches { .. }
        | C::ReadTextCopy { .. }
        | C::Seek { .. } => Access::Shared,
    }
}

/// Binds the credential's lineage to the connection. A missing credential
/// cannot change the connection's scope.
pub(in crate::host) fn authenticate(
    host: &SharedHost,
    client_id: ClientId,
    authority: &Authority,
) -> Result<(), ProtocolError> {
    if authority.token().is_none() {
        let requires_authority = host.client_standing().requires_session_authority(client_id);
        return require_external_peer(requires_authority);
    }
    // A peer capability acts only on the connection whose proof it answered.
    if super::super::device_trust::is_peer_capability(authority)
        && !host
            .peers()
            .issued_to(authority.token().unwrap_or_default(), client_id)
    {
        return Err(denied(
            "This device capability was issued to another connection",
        ));
    }
    // The person typing in a shell they opened presents that shell's own
    // capability, which leaves their connection theirs.
    let shell = host.client_standing().person_shell(client_id);
    if let Some(shell) = shell
        && super::caller(host, authority)
            .map_err(denied)?
            .1
            .is_some_and(|session| session == shell)
    {
        return Ok(());
    }
    let lineage = match super::origin(host, authority).map_err(denied)? {
        Origin::Child { parent } => parent,
        Origin::User | Origin::Automation { .. } | Origin::Browser => {
            return Err(denied(
                "Only an agent session's capability can authenticate",
            ));
        }
    };
    host.client_standing()
        .bind_agent(client_id, lineage, authority.clone())
        .map_err(denied)
}

fn require_external_peer(requires_authority: bool) -> Result<(), ProtocolError> {
    if requires_authority {
        Err(denied(
            "This connection requires its hosted session's authority",
        ))
    } else {
        Ok(())
    }
}

fn connection_authority(host: &SharedHost, client_id: ClientId) -> Result<Standing, ProtocolError> {
    // A linked computer's connection whose capability lapsed or was revoked
    // is closing; until it has, it may do nothing, not even prove itself.
    if host.peers().ended(client_id) {
        return Err(denied(super::super::device_trust::ended()));
    }
    if host.peers().relays(client_id) {
        return Err(denied(RELAY_REFUSAL));
    }
    Ok(host.client_standing().standing(client_id))
}

pub(in crate::host) fn admit_user(
    host: &SharedHost,
    client_id: ClientId,
) -> Result<(), ProtocolError> {
    let (lineage, requires_authority) = connection_authority(host, client_id)?;
    if lineage.is_some() {
        return Err(denied(
            "Only the person's window may recover its saved terminal",
        ));
    }
    require_external_peer(requires_authority)
}

/// What a connection that relays a linked computer's mail is told of
/// anything else.
const RELAY_REFUSAL: &str =
    "This connection relays a linked computer's mail and may do nothing else";

/// Result of checking a request's authority when sandbox prompts are allowed.
pub(in crate::host) enum AdmissionOutcome {
    Admitted,
    /// A sandboxed known-provider session's calling process was proved by the
    /// kernel to run outside OS confinement (e.g. after provider-side
    /// escalation). Admitted without a second cagents prompt, carrying a
    /// one-connection browser approval token when requesting `Browser::Endpoint`.
    AdmittedOutsideSandbox,
    NeedsSandboxApproval(SandboxChallenge),
}

/// A request whose only admission blocker is the caller's sandbox, routed to
/// a live native chat pane for the person to approve or deny.
pub(in crate::host) struct SandboxChallenge {
    pub(in crate::host) chat_id: TerminalId,
    pub(in crate::host) lineage: Lineage,
    pub(in crate::host) prepared: super::super::sandbox_approvals::PreparedPrompt,
    pub(in crate::host) refusal: String,
}

#[derive(Clone, Copy)]
enum OwnWorkMode {
    Refuse,
    Prompt,
    Approved,
}

/// Refuses requests outside the connection's authority.
pub(in crate::host) fn admit(
    host: &SharedHost,
    client_id: ClientId,
    request: &ClientRequest,
) -> Result<(), ProtocolError> {
    admit_with_mode(host, client_id, request, OwnWorkMode::Refuse).map(|_| ())
}

/// Checks authority, returning [`AdmissionOutcome::NeedsSandboxApproval`] when
/// a local sandboxed session with a live native chat pane asks to start a
/// terminal, type into one it started, or open/close/drive a browser pane and
/// every non-sandbox check passes.
pub(in crate::host) fn admit_or_challenge(
    host: &SharedHost,
    client_id: ClientId,
    request: &ClientRequest,
) -> Result<AdmissionOutcome, ProtocolError> {
    admit_with_mode(host, client_id, request, OwnWorkMode::Prompt)
}

/// Re-verifies every non-sandbox guard after the person approved one sandboxed
/// request.
pub(in crate::host) fn admit_after_sandbox_approval(
    host: &SharedHost,
    client_id: ClientId,
    request: &ClientRequest,
) -> Result<(), ProtocolError> {
    admit_with_mode(host, client_id, request, OwnWorkMode::Approved).map(|_| ())
}

fn admit_with_mode(
    host: &SharedHost,
    client_id: ClientId,
    request: &ClientRequest,
    mode: OwnWorkMode,
) -> Result<AdmissionOutcome, ProtocolError> {
    let standing = connection_authority(host, client_id)?;
    if carries_foreign_peer_capability(host, client_id, request) {
        return Err(denied(
            "A device capability acts only on the connection that proved it",
        ));
    }
    admit_access(
        host,
        client_id,
        standing,
        access(request),
        request,
        mode,
        || own_peer_request(host, client_id, request),
        || super::super::client::older_clients::variant_name(request).unwrap_or("request"),
        |lineage| keeps_browser_panes(host, lineage, request),
    )
}

/// [`admit`] for a named operation that stays the person's for `guardrail`,
/// as a baseline request classified [`Access::Person`] does.
pub(in crate::host) fn admit_person_only(
    host: &SharedHost,
    client_id: ClientId,
    guardrail: Guardrail,
) -> Result<(), ProtocolError> {
    admit_named(host, client_id, Access::Person(guardrail))
}

/// [`admit`] for a named operation the person and an agent with Full
/// approvals may ask for, as a baseline request classified
/// [`Access::SharedUnlogged`] does: one that changes something is an [`Act`].
pub(in crate::host) fn admit_person_or_full(
    host: &SharedHost,
    client_id: ClientId,
) -> Result<(), ProtocolError> {
    admit_named(host, client_id, Access::SharedUnlogged)
}

fn admit_named(
    host: &SharedHost,
    client_id: ClientId,
    access: Access<'_>,
) -> Result<(), ProtocolError> {
    let standing = connection_authority(host, client_id)?;
    let dummy = ClientRequest::DaemonStatus;
    admit_access(
        host,
        client_id,
        standing,
        access,
        &dummy,
        OwnWorkMode::Refuse,
        || false,
        || "named request",
        |_| Ok(()),
    )
    .map(|_| ())
}

/// The agent lineage the connection acts for, and whether it must
/// authenticate as its hosted session.
type Standing = (Option<Lineage>, bool);

/// How far a connection acting for an agent reaches beyond its own lineage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::host) enum Reach {
    /// A linked computer's session: only its own lineage, whatever its
    /// approvals, since it runs on another computer.
    Peer,
    /// A session on this computer whose approvals are limited: only its own
    /// lineage.
    Limited,
    /// A session on this computer with Full approvals: other sessions, the
    /// shared workspace and this daemon too, except what a [`Guardrail`]
    /// keeps the person's.
    Full,
}

/// What a linked computer's session is told.
const PEER_REFUSAL: &str = "An agent session's connection may only read terminals and change its own. Ask the person to do this in cagents.";

fn limited_refusal() -> String {
    "This agent can't change other sessions, projects, channels or this daemon because its approvals are limited: it reads them, and changes only its own session and the terminals and agents it started. Message another session with `cagents send`, or ask the person to do this, or to give this agent Full approvals, such as YOLO in its chat's permissions menu.".into()
}

#[allow(clippy::too_many_arguments)]
fn admit_access(
    host: &SharedHost,
    client_id: ClientId,
    (lineage, requires_authority): Standing,
    access: Access<'_>,
    client_request: &ClientRequest,
    mode: OwnWorkMode,
    own_peer_request: impl FnOnce() -> bool,
    request: impl FnOnce() -> &'static str,
    shared: impl FnOnce(Lineage) -> Result<(), ProtocolError>,
) -> Result<AdmissionOutcome, ProtocolError> {
    let Some(lineage) = lineage else {
        return match access {
            Access::Open => Ok(AdmissionOutcome::Admitted),
            Access::Scoped(authority) if authority.token().is_some() => {
                Ok(AdmissionOutcome::Admitted)
            }
            _ => require_external_peer(requires_authority).map(|()| AdmissionOutcome::Admitted),
        };
    };
    match access {
        Access::Open => Ok(AdmissionOutcome::Admitted),
        Access::Scoped(_) if own_peer_request() => Ok(AdmissionOutcome::Admitted),
        // The service records the request's own authority as its actor, so
        // a Full agent sends its own: it can't act as the person, or as
        // another session, through one.
        Access::Scoped(authority) => match reach(host, client_id)? {
            Reach::Full if acts_for(host, authority, lineage) => Ok(AdmissionOutcome::Admitted),
            Reach::Full => Err(denied(
                "An agent's connection sends only its own session's authority, so the agent is recorded as having done what it asks",
            )),
            Reach::Limited => Err(denied(limited_refusal())),
            Reach::Peer => Err(denied(PEER_REFUSAL)),
        },
        Access::Shared | Access::SharedUnlogged => match reach(host, client_id)? {
            Reach::Full => {
                shared(lineage)?;
                if matches!(access, Access::Shared) {
                    attribute(lineage, request(), None);
                }
                Ok(AdmissionOutcome::Admitted)
            }
            Reach::Limited => Err(denied(limited_refusal())),
            Reach::Peer => Err(denied(PEER_REFUSAL)),
        },
        Access::Person(_) if is_peer(host, client_id)? => Err(denied(PEER_REFUSAL)),
        Access::Person(guardrail) => Err(denied(guardrail.refusal())),
        Access::Spawn(session) => {
            fresh(host, session)?;
            let check = check_own_work(host, client_id, mode, |sandbox| {
                format!(
                    "This session runs {sandbox}, and a terminal cagents starts would run outside it, so it can't start one. Use `cagents agent spawn` for a task within its permission mode, or ask the person to start the terminal."
                )
            })?;
            // What the terminal runs, such as a provider CLI, is the caller's
            // child: enforce this before prompting so disallowed launches never
            // ask the person for sandbox approval.
            if let Some(ceiling) = check.ceiling() {
                ceiling.terminal_child(&session.launch).map_err(denied)?;
            }
            check.into_outcome_with(host, lineage, |_| {
                super::super::state::validate_launch(session)?;
                if let ClientRequest::Spawn { options, .. } = client_request {
                    super::super::state::validate_spawn_options(options)?;
                }
                Ok(spawn_prompt(session))
            })
        }
        Access::Place | Access::AccountReset => Ok(AdmissionOutcome::Admitted),
        Access::Browser(browser_req) => {
            use crate::browser_agent::{Request, refusals, refused_opening};
            match browser_req {
                Request::List => Ok(AdmissionOutcome::Admitted),
                Request::Open { url, .. } => {
                    let check = check_own_work(host, client_id, mode, |sandbox| {
                        format!(
                            "This session runs {sandbox}, and a browser reaches the network and this computer's files from outside it, so it can't open or close browser panes. Ask the person to open the page"
                        )
                    })?;
                    check.into_outcome_with(host, lineage, |session| {
                        if session.is_none() {
                            return Err(ProtocolError::new(
                                ProtocolErrorCode::InvalidRequest,
                                refusals::SESSION_CLOSED,
                                false,
                            ));
                        }
                        if let Some(url) = url
                            && let Some(refusal) = refused_opening(url)
                        {
                            return Err(ProtocolError::new(
                                ProtocolErrorCode::InvalidRequest,
                                refusal,
                                false,
                            ));
                        }
                        Ok(
                            super::super::sandbox_approvals::SandboxRequest::BrowserOpen {
                                url: url
                                    .as_ref()
                                    .map(|url| url.as_str().to_owned())
                                    .unwrap_or_default(),
                            },
                        )
                    })
                }
                Request::Close { browser } => {
                    let check = check_own_work(host, client_id, mode, |sandbox| {
                        format!(
                            "This session runs {sandbox}, and a browser reaches the network and this computer's files from outside it, so it can't open or close browser panes. Ask the person to open the page"
                        )
                    })?;
                    check.into_outcome_with(host, lineage, |_| {
                        let authorized_url = super::super::workspace::preflight_agent_close(
                            host, client_id, lineage, *browser,
                        )?;
                        Ok(
                            super::super::sandbox_approvals::SandboxRequest::BrowserClose {
                                browser_id: browser.to_string(),
                                url: authorized_url,
                            },
                        )
                    })
                }
                Request::Endpoint => {
                    let check = check_own_work(host, client_id, mode, |sandbox| {
                        format!(
                            "This session runs {sandbox}, and a browser reaches the network and this computer's files from outside it, so it can't drive browser panes"
                        )
                    })?;
                    check.into_outcome_with(host, lineage, |_| {
                        if !cfg!(target_os = "linux") {
                            return Err(ProtocolError::new(
                                ProtocolErrorCode::InvalidRequest,
                                "Driving browser panes over CDP isn't available on macOS yet",
                                false,
                            ));
                        }
                        Ok(super::super::sandbox_approvals::SandboxRequest::BrowserEndpoint)
                    })
                }
                Request::Relay => Err(denied(
                    "Only the person's window relays its browser to the daemon",
                )),
                Request::Popup { .. } => Err(denied(
                    "Only the person's window opens a page's popup as a browser pane",
                )),
                Request::SetControl { .. } => Err(denied(
                    "Only the person takes over a browser pane or returns it, from the app",
                )),
            }
        }
        Access::Control(terminal) | Access::Input(terminal) => {
            let control = controls(host, lineage, terminal).map_err(internal)?;
            let Some(control) = control else {
                return beyond_lineage(host, client_id, lineage, &access, terminal, request)
                    .map(|()| AdmissionOutcome::Admitted);
            };
            match access {
                Access::Input(terminal) => typing_into(
                    host,
                    client_id,
                    lineage,
                    terminal,
                    control,
                    client_request,
                    mode,
                ),
                _ => Ok(AdmissionOutcome::Admitted),
            }
        }
    }
}

/// A Full agent on this computer changes a terminal another session controls,
/// and types into one an agent runs in.
fn beyond_lineage(
    host: &SharedHost,
    client_id: ClientId,
    lineage: Lineage,
    access: &Access<'_>,
    terminal: TerminalId,
    request: impl FnOnce() -> &'static str,
) -> Result<(), ProtocolError> {
    match reach(host, client_id)? {
        Reach::Peer => {
            return Err(denied(format!(
                "Terminal {terminal} belongs to another session; message it with `cagents send` instead"
            )));
        }
        Reach::Limited => {
            return Err(denied(format!(
                "Terminal {terminal} belongs to another session, and this agent can't change it because its approvals are limited. Message it with `cagents send` instead."
            )));
        }
        Reach::Full => {}
    }
    if matches!(access, Access::Input(_)) {
        // Whoever types logs it, once the terminal has it: see
        // [`acting_elsewhere`].
        return elsewhere(host, terminal)?
            .admits_typing()
            .map_err(|why| denied(format!("Terminal {terminal} {why}")));
    }
    attribute(lineage, request(), Some(terminal));
    Ok(())
}

/// The act of a `request` that `terminal` takes as input, when `client_id` acts
/// for an agent that doesn't control it.
pub(in crate::host) fn acting_elsewhere(
    host: &SharedHost,
    client_id: ClientId,
    terminal: TerminalId,
    request: &'static str,
) -> Option<Act> {
    let lineage = acting_for(host, client_id)?;
    // One that can't be read is logged rather than left out.
    (!matches!(controls(host, lineage, terminal), Ok(Some(_))))
        .then(|| Act::by(Some(lineage), request, terminal.to_string()))
}

/// What a terminal of another session is to an agent that would type there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Elsewhere {
    /// An agent CLI runs there, or an agent started it.
    Agents,
    /// The person's own shell, or a program they run: what is typed there
    /// acts as them.
    Persons,
    /// The console, or the terminal, of an agent cagents runs, which records
    /// what is typed there as its owner's prompts.
    CagentsAgent,
    /// A view of a conversation that also shows as a chat, which records what
    /// is typed there as the person's words.
    ChatView,
}

impl Elsewhere {
    fn admits_typing(self) -> Result<(), &'static str> {
        match self {
            Self::Agents => Ok(()),
            Self::Persons => Err(
                "is the person's own, where what is typed acts as the person. Only they type there; run the command in a terminal of your own with `cagents terminal spawn`.",
            ),
            Self::CagentsAgent => Err(
                "runs a cagents agent, which would take what is typed for its owner's. Use `cagents agent answer`, `cagents agent interrupt` or `cagents send` instead, which record this agent.",
            ),
            Self::ChatView => Err(
                "shows a chat, which would record what is typed as the person's. Message it with `cagents send` instead, which says it came from this agent.",
            ),
        }
    }
}

/// Which [`Elsewhere`] `terminal` is. One that is no agent's for certain is
/// the person's.
fn elsewhere(host: &SharedHost, terminal: TerminalId) -> Result<Elsewhere, ProtocolError> {
    let launch = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .terminals
        .get(&terminal)
        .map(|record| record.execution_launch().clone());
    let console = is_console(host, terminal, launch.as_ref());
    let chat_view = !console && shows_a_chat(host, terminal);
    let registry = registry(host).map_err(internal)?;
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    if console
        || registry
            .agent_for_session(terminal)
            .map_err(internal)?
            .is_some()
    {
        return Ok(Elsewhere::CagentsAgent);
    }
    if chat_view {
        return Ok(Elsewhere::ChatView);
    }
    let started = |lineage| registry.terminal_owner(lineage).map_err(internal);
    let by_agent = started(Lineage(terminal))?.is_some()
        || match registry.session_lineage(terminal).map_err(internal)? {
            Some(lineage) => started(lineage)?.is_some(),
            None => false,
        };
    let agent_cli =
        launch.is_some_and(|launch| crate::agent::Provider::recognize_launch(&launch).is_some());
    Ok(if by_agent || agent_cli {
        Elsewhere::Agents
    } else {
        Elsewhere::Persons
    })
}

fn is_console(
    host: &SharedHost,
    terminal: TerminalId,
    launch: Option<&crate::model::LaunchRecipe>,
) -> bool {
    host.presentation().is_console(terminal)
        || launch.is_some_and(|launch| crate::agent_execution::console_agent(launch).is_some())
}

/// Whether `terminal` is hosted and is the CLI view, or the console, of a
/// conversation that runs as a chat. While that opens, only the ID the two
/// share says so.
fn shows_a_chat(host: &SharedHost, terminal: TerminalId) -> bool {
    let state = host.lock().unwrap_or_else(|p| p.into_inner());
    state.terminals.contains_key(&terminal)
        && (state
            .chats
            .get(&terminal)
            .is_some_and(|record| record.provider_running())
            || state.chats.values().any(|record| {
                record
                    .session()
                    .terminal
                    .as_ref()
                    .is_some_and(|view| view.id == terminal)
            }))
}

/// Records, in the daemon's log, that `lineage` acted beyond its own
/// sessions: no other record of these changes names who made them.
pub(in crate::host) fn attribute(lineage: Lineage, request: &str, terminal: Option<TerminalId>) {
    match terminal {
        Some(terminal) => tracing::info!(
            agent_lineage = %lineage.0,
            request,
            %terminal,
            "an agent with Full approvals changed another session's terminal"
        ),
        None => tracing::info!(
            agent_lineage = %lineage.0,
            request,
            "an agent with Full approvals acted beyond its own sessions"
        ),
    }
}

/// Something an agent with Full approvals does as the person may, which the
/// daemon's log names once, with what came of it. The person's own isn't
/// logged.
pub(in crate::host) struct Act {
    lineage: Option<Lineage>,
    request: &'static str,
    subject: String,
}

/// What came of an [`Act`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::host) enum Outcome {
    Done,
    /// It was refused or it failed, and the agent was told why.
    Refused,
    /// It may have been done: the answer to it was lost.
    Unknown,
}

impl Act {
    /// The act `client_id` was admitted for, taken before it starts: its
    /// connection may be gone when it ends. `subject` is the pull request,
    /// worktree or project it is about.
    pub(in crate::host) fn begin(
        host: &SharedHost,
        client_id: ClientId,
        request: &'static str,
        subject: String,
    ) -> Self {
        let lineage = connection_authority(host, client_id)
            .ok()
            .and_then(|(lineage, _)| lineage);
        Self::by(lineage, request, subject)
    }

    /// The act of the agent `lineage`, or of the person, for a handler that
    /// admitted its caller by the authority it presented.
    pub(in crate::host) fn by(
        lineage: Option<Lineage>,
        request: &'static str,
        subject: String,
    ) -> Self {
        Self {
            lineage,
            request,
            subject,
        }
    }

    /// Names `subject` instead, once more is known than when it began.
    pub(in crate::host) fn about(self, subject: String) -> Self {
        Self { subject, ..self }
    }

    pub(in crate::host) fn end(self, outcome: Outcome) {
        let Some(lineage) = self.lineage else {
            return;
        };
        let outcome = match outcome {
            Outcome::Done => "done",
            Outcome::Refused => "refused",
            Outcome::Unknown => "unknown",
        };
        tracing::info!(
            agent_lineage = %lineage.0,
            request = self.request,
            subject = self.subject,
            outcome,
            "an agent with Full approvals acted as the person may"
        );
    }

    /// [`Self::end`] for an act that is done, or else wasn't.
    pub(in crate::host) fn end_with<T, E>(self, result: &Result<T, E>) {
        self.end(if result.is_ok() {
            Outcome::Done
        } else {
            Outcome::Refused
        });
    }
}

/// How the log names the worktree or project at `path`: by its folder, not by
/// where the person keeps it.
pub(in crate::host) fn folder_name(path: &std::path::Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

/// How far the agent connection `client_id` reaches, from its session's
/// approvals as they are now.
pub(in crate::host) fn reach(
    host: &SharedHost,
    client_id: ClientId,
) -> Result<Reach, ProtocolError> {
    let authority = recorded_authority(host, client_id)?;
    if super::super::device_trust::is_peer_capability(&authority) {
        return Ok(Reach::Peer);
    }
    Ok(if full_access(host, &authority).map_err(denied)? {
        Reach::Full
    } else {
        Reach::Limited
    })
}

fn is_peer(host: &SharedHost, client_id: ClientId) -> Result<bool, ProtocolError> {
    Ok(super::super::device_trust::is_peer_capability(
        &recorded_authority(host, client_id)?,
    ))
}

/// Whether `authority` is one of `lineage`'s own sessions'.
fn acts_for(host: &SharedHost, authority: &Authority, lineage: Lineage) -> bool {
    authority.token().is_some()
        && super::origin(host, authority)
            .is_ok_and(|origin| origin == Origin::Child { parent: lineage })
}

/// The authority the agent connection `client_id` authenticated with.
fn recorded_authority(host: &SharedHost, client_id: ClientId) -> Result<Authority, ProtocolError> {
    host.client_standing()
        .authority(client_id)
        .ok_or_else(|| denied("This connection's agent authority is no longer recorded"))
}

/// Recheck the bound capability just before the account reset is dispatched.
pub(in crate::host) fn reset_actor(
    host: &SharedHost,
    client_id: ClientId,
) -> Result<Option<crate::account::resets::ResetActor>, ProtocolError> {
    let Some(lineage) = acting_for(host, client_id) else {
        return Ok(None);
    };
    let authority = host
        .client_standing()
        .authority(client_id)
        .ok_or_else(|| denied("This connection's agent authority is no longer recorded"))?;
    let (origin, session) = super::caller(host, &authority).map_err(denied)?;
    if origin != (Origin::Child { parent: lineage }) {
        return Err(denied("This connection's agent authority changed"));
    }
    Ok(Some(crate::account::resets::ResetActor {
        lineage,
        session,
    }))
}

/// Admits what needs the caller's Full approvals as they are now.
fn require_full_terminal_access(
    host: &SharedHost,
    client_id: ClientId,
    refusal: impl FnOnce() -> String,
) -> Result<(), ProtocolError> {
    let authority = recorded_authority(host, client_id)?;
    if full_access(host, &authority).map_err(denied)? {
        Ok(())
    } else {
        Err(denied(refusal()))
    }
}

enum OwnWorkCheck {
    Admitted {
        ceiling: Option<Ceiling>,
        outside_sandbox: bool,
    },
    Sandboxed {
        ceiling: Option<Ceiling>,
        session: Option<TerminalId>,
        sandbox: String,
        refusal: String,
    },
}

impl OwnWorkCheck {
    fn ceiling(&self) -> Option<&Ceiling> {
        match self {
            Self::Admitted { ceiling, .. } | Self::Sandboxed { ceiling, .. } => ceiling.as_ref(),
        }
    }

    fn into_outcome_with(
        self,
        host: &SharedHost,
        lineage: Lineage,
        prompt: impl FnOnce(
            Option<TerminalId>,
        )
            -> Result<super::super::sandbox_approvals::SandboxRequest, ProtocolError>,
    ) -> Result<AdmissionOutcome, ProtocolError> {
        match self {
            Self::Admitted {
                outside_sandbox: false,
                ..
            } => Ok(AdmissionOutcome::Admitted),
            Self::Admitted {
                outside_sandbox: true,
                ..
            } => Ok(AdmissionOutcome::AdmittedOutsideSandbox),
            Self::Sandboxed {
                session,
                sandbox,
                refusal,
                ..
            } => {
                let Some(chat_id) = resolve_approval_chat(host, lineage, session) else {
                    return Err(denied(refusal));
                };
                let request = prompt(session)?;
                let prepared =
                    super::super::sandbox_approvals::SandboxApprovals::prepare_prompt(
                        &request, &sandbox,
                    )
                    .map_err(|rendered_chars| {
                        denied(format!(
                            "{refusal} This request is too large to inspect in full for approval ({rendered_chars} characters; limit {}).",
                            super::super::sandbox_approvals::MAX_PROMPT_DETAIL_CHARS
                        ))
                    })?;
                Ok(AdmissionOutcome::NeedsSandboxApproval(SandboxChallenge {
                    chat_id,
                    lineage,
                    prepared,
                    refusal,
                }))
            }
        }
    }
}

/// Admits the caller's own work, which runs outside its provider's sandbox:
/// starting a terminal, typing into one it started, and opening, closing or
/// driving its browser panes. Its provider approved the command that asks,
/// so only a sandbox, which the terminal or browser would escape, refuses
/// it, with `refusal` naming that sandbox. A linked computer's session needs
/// Full, as before, since it runs on another computer.
fn check_own_work(
    host: &SharedHost,
    client_id: ClientId,
    mode: OwnWorkMode,
    refusal: impl FnOnce(&str) -> String,
) -> Result<OwnWorkCheck, ProtocolError> {
    let authority = recorded_authority(host, client_id)?;
    if super::super::device_trust::is_peer_capability(&authority) {
        require_full_terminal_access(host, client_id, || PEER_OWN_WORK.into())?;
        return super::caller_ceiling(host, &authority)
            .map(|ceiling| OwnWorkCheck::Admitted {
                ceiling,
                outside_sandbox: false,
            })
            .map_err(denied);
    }
    let (_, session) = super::caller(host, &authority).map_err(denied)?;
    let ceiling = super::caller_ceiling(host, &authority).map_err(denied)?;
    match ceiling.as_ref().and_then(Ceiling::sandbox) {
        None => Ok(OwnWorkCheck::Admitted {
            ceiling,
            outside_sandbox: false,
        }),
        Some(_) if matches!(mode, OwnWorkMode::Approved) => Ok(OwnWorkCheck::Admitted {
            ceiling,
            outside_sandbox: true,
        }),
        Some(_)
            if ceiling
                .as_ref()
                .is_some_and(Ceiling::allows_unconfined_bypass)
                && host.client_standing().peer_unconfined(client_id) =>
        {
            tracing::debug!(
                client_id,
                ?session,
                "admitting own work from unconfined peer outside known-provider sandbox"
            );
            Ok(OwnWorkCheck::Admitted {
                ceiling,
                outside_sandbox: true,
            })
        }
        Some(sandbox) => {
            let message = refusal(&sandbox);
            match mode {
                OwnWorkMode::Prompt => Ok(OwnWorkCheck::Sandboxed {
                    ceiling,
                    session,
                    sandbox,
                    refusal: message,
                }),
                OwnWorkMode::Refuse | OwnWorkMode::Approved => Err(denied(message)),
            }
        }
    }
}

/// Picks the live native chat pane on which to ask the person for approval:
/// the caller's own chat session if it is a live chat, else the lineage's root
/// chat session (for a child terminal started from a chat).
fn resolve_approval_chat(
    host: &SharedHost,
    lineage: Lineage,
    session: Option<TerminalId>,
) -> Option<TerminalId> {
    if let Some(session) = session
        && host.chat_presentation().is_live_chat(session)
    {
        return Some(session);
    }
    host.chat_presentation()
        .is_live_chat(lineage.0)
        .then_some(lineage.0)
}

/// Whether `client_id`'s authenticated agent session is still live.
pub(in crate::host) fn caller_still_live(host: &SharedHost, client_id: ClientId) -> bool {
    let Some(authority) = host.client_standing().authority(client_id) else {
        return false;
    };
    super::caller(host, &authority).is_ok()
}

fn spawn_prompt(
    session: &crate::model::TerminalSession,
) -> super::super::sandbox_approvals::SandboxRequest {
    let mut environment: Vec<(String, String)> = session
        .launch
        .environment
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    environment.sort_by(|a, b| a.0.cmp(&b.0));
    let mut unset_environment: Vec<String> =
        session.launch.unset_environment.iter().cloned().collect();
    unset_environment.sort();
    super::super::sandbox_approvals::SandboxRequest::Spawn {
        program: session.launch.program.clone(),
        arguments: session.launch.arguments.clone(),
        working_directory: session.launch.working_directory.display().to_string(),
        environment,
        unset_environment,
    }
}

/// Validates terminal input bounds and client attachment before prompting the
/// person for a sandbox-escape approval.
fn validate_terminal_input_before_prompt(
    host: &SharedHost,
    client_id: ClientId,
    terminal_id: TerminalId,
    request: &ClientRequest,
) -> Result<(), ProtocolError> {
    use crate::terminal_ipc::MAX_INPUT_BYTES;
    match request {
        ClientRequest::Input { bytes, .. } => {
            if bytes.len() > MAX_INPUT_BYTES {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    format!("terminal input exceeds the {MAX_INPUT_BYTES}-byte limit"),
                    false,
                ));
            }
            host.presentation().surface_handle(client_id, terminal_id)?;
        }
        ClientRequest::Paste { text, .. } => {
            if text.len() > MAX_INPUT_BYTES {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    format!("terminal paste exceeds the {MAX_INPUT_BYTES}-byte limit"),
                    false,
                ));
            }
            host.presentation().surface_handle(client_id, terminal_id)?;
        }
        ClientRequest::Key { input, .. } => {
            if input
                .text
                .as_ref()
                .is_some_and(|text| text.len() > MAX_INPUT_BYTES)
            {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    format!("terminal key text exceeds the {MAX_INPUT_BYTES}-byte limit"),
                    false,
                ));
            }
            host.presentation().surface_handle(client_id, terminal_id)?;
        }
        ClientRequest::Mouse { input, .. } => {
            if !input.x.is_finite()
                || !input.y.is_finite()
                || input.x < 0.0
                || input.y < 0.0
                || input.screen_width == 0
                || input.screen_height == 0
                || input.cell_width == 0
                || input.cell_height == 0
                || input.screen_width > 65_536
                || input.screen_height > 65_536
                || input.cell_width > 4096
                || input.cell_height > 4096
                || input.x > input.screen_width as f32
                || input.y > input.screen_height as f32
            {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    "terminal mouse coordinates or dimensions are outside supported bounds",
                    false,
                ));
            }
            host.presentation().surface_handle(client_id, terminal_id)?;
        }
        ClientRequest::Focus { .. } => {
            host.presentation().history_handle(client_id, terminal_id)?;
        }
        _ => {}
    }
    Ok(())
}

/// Builds the exact, unclipped terminal input detail for a sandbox approval
/// prompt, refusing fail-closed before cloning if the raw payload already
/// exceeds [`super::super::sandbox_approvals::MAX_PROMPT_DETAIL_CHARS`].
fn terminal_input_detail(
    request: &ClientRequest,
    refusal: &str,
) -> Result<super::super::sandbox_approvals::TerminalInputDetail, ProtocolError> {
    use super::super::sandbox_approvals::{MAX_PROMPT_DETAIL_CHARS, TerminalInputDetail};
    let too_large = |len: usize| {
        denied(format!(
            "{refusal} This request is too large to inspect in full for approval ({len} bytes; limit {MAX_PROMPT_DETAIL_CHARS})."
        ))
    };
    match request {
        ClientRequest::Input { bytes, .. } => {
            if bytes.len() > MAX_PROMPT_DETAIL_CHARS {
                return Err(too_large(bytes.len()));
            }
            Ok(TerminalInputDetail::Bytes(bytes.clone()))
        }
        ClientRequest::Paste { text, origin, .. } => {
            if text.len() > MAX_PROMPT_DETAIL_CHARS {
                return Err(too_large(text.len()));
            }
            Ok(TerminalInputDetail::Paste {
                text: text.clone(),
                origin: *origin,
            })
        }
        ClientRequest::Key { input, .. } => {
            if let Some(text) = &input.text
                && text.len() > MAX_PROMPT_DETAIL_CHARS
            {
                return Err(too_large(text.len()));
            }
            Ok(TerminalInputDetail::Key(input.clone()))
        }
        ClientRequest::Mouse { input, .. } => Ok(TerminalInputDetail::Mouse(*input)),
        ClientRequest::Focus { focused, .. } => {
            Ok(TerminalInputDetail::Focus { focused: *focused })
        }
        _ => Err(denied(refusal)),
    }
}

/// What a linked computer's session without Full approvals is told of its
/// own work here.
const PEER_OWN_WORK: &str = "A linked computer's session needs Full approvals to start terminals, type into them or use browser panes on this computer";

/// The ceiling of `authority`'s live session, whose [`Ceiling::sandbox`]
/// keeps it from its own work; `None` for a person's own connection.
fn own_work_ceiling(host: &SharedHost, authority: &Authority) -> Result<Option<Ceiling>, String> {
    super::caller(host, authority)?;
    super::caller_ceiling(host, authority)
}

/// Whether `authority`'s session may still drive browser panes, as minting
/// its endpoint required: no sandbox confines it, or, on a linked computer,
/// it has Full approvals.
pub(in crate::host) fn may_drive_browsers(host: &SharedHost, authority: &Authority) -> bool {
    if super::super::device_trust::is_peer_capability(authority) {
        return full_access(host, authority).unwrap_or(false);
    }
    own_work_ceiling(host, authority)
        .is_ok_and(|ceiling| ceiling.and_then(|ceiling| ceiling.sandbox()).is_none())
}

/// Whether a local session whose DevTools connection was explicitly approved
/// by the person outside its sandbox may keep driving browser panes.
pub(in crate::host) fn may_drive_browsers_approved(
    host: &SharedHost,
    authority: &Authority,
) -> bool {
    if super::super::device_trust::is_peer_capability(authority) {
        return false;
    }
    super::caller(host, authority).is_ok()
}

fn full_access(host: &SharedHost, authority: &Authority) -> Result<bool, String> {
    super::caller(host, authority)?;
    Ok(super::caller_ceiling(host, authority)?.is_some_and(|ceiling| ceiling.may_approve()))
}

/// Whether `authority` is a session on this computer with Full approvals, as
/// they are now. It may do through cagents what the person may, recorded as
/// its own doing. A linked computer's session never is one, whatever its
/// approvals, nor is the person.
pub(in crate::host) fn full_agent(
    host: &SharedHost,
    authority: &Authority,
) -> Result<bool, String> {
    Ok(!super::super::device_trust::is_peer_capability(authority) && full_access(host, authority)?)
}

/// Admits typing into a terminal the caller's lineage controls. One it
/// started is its own work. Its own session, and a delegated agent's, may
/// show their permission prompts, which only an agent with Full approvals
/// answers in the person's place.
fn typing_into(
    host: &SharedHost,
    client_id: ClientId,
    lineage: Lineage,
    terminal: TerminalId,
    control: Control,
    client_request: &ClientRequest,
    mode: OwnWorkMode,
) -> Result<AdmissionOutcome, ProtocolError> {
    // What the person's own shell runs acts as the person, so an agent that
    // typed a command there, even one running in that shell, would act as
    // them.
    let launch = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .terminals
        .get(&terminal)
        .map(|record| record.execution_launch().clone());
    if launch
        .as_ref()
        .is_some_and(|launch| super::presenter::opened_by_person(host, terminal, launch))
    {
        return Err(denied(format!(
            "Terminal {terminal} is the person's own shell, where what is typed acts as the person. Only they type there."
        )));
    }
    // Its own conversation, or a delegated agent's, may show as a chat too.
    if !is_console(host, terminal, launch.as_ref()) && shows_a_chat(host, terminal) {
        return Elsewhere::ChatView
            .admits_typing()
            .map(|()| AdmissionOutcome::Admitted)
            .map_err(|why| denied(format!("Terminal {terminal} {why}")));
    }
    let target = || {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        state
            .terminals
            .get(&terminal)
            .map(|record| record.execution_launch())
            .and_then(|launch| {
                if crate::agent_execution::console_agent(launch).is_some() {
                    Some("its own console".to_owned())
                } else {
                    crate::agent::Provider::launched(launch)
                        .map(|(provider, _)| format!("{}'s terminal {terminal}", provider.label()))
                }
            })
            .unwrap_or_else(|| format!("terminal {terminal}"))
    };
    match control {
        Control::Started => {
            let mut refusal_text = String::new();
            let check = check_own_work(host, client_id, mode, |sandbox| {
                let msg = format!(
                    "This session runs {sandbox}, and {} runs outside it, so it can't type there. A person can type there in cagents.",
                    target()
                );
                refusal_text = msg.clone();
                msg
            })?;
            check.into_outcome_with(host, lineage, |_| {
                validate_terminal_input_before_prompt(host, client_id, terminal, client_request)?;
                let input = terminal_input_detail(client_request, &refusal_text)?;
                Ok(super::super::sandbox_approvals::SandboxRequest::Input {
                    target_label: target(),
                    input,
                })
            })
        }
        Control::Own => require_full_terminal_access(host, client_id, || {
            format!(
                "This agent can't type into {} because its approvals are limited, and that could answer its own permission prompts. A person can type there in cagents.",
                target()
            )
        })
        .map(|()| AdmissionOutcome::Admitted),
        Control::Delegated { agent, console } => require_full_terminal_access(host, client_id, || {
            let name = agent.name.unwrap_or_else(|| format!("agent {}", agent.id));
            let surface = if console { "console" } else { "session" };
            format!(
                "This agent can't type into {name}'s {surface} because its approvals are limited. Use `cagents agent send` instead."
            )
        })
        .map(|()| AdmissionOutcome::Admitted),
    }
}

/// What an agent's request to move a pane is about.
pub(in crate::host) enum Mover {
    /// A person's connection, which may move any pane. Typed in a shell
    /// they opened, its own pane is the one showing `shell`.
    Person { shell: Option<TerminalId> },
    /// A connection acting for an agent session, whose live session is
    /// `session`: its own pane is the one showing it. With Full `reach` it
    /// moves other sessions' panes too.
    Agent {
        lineage: Lineage,
        session: TerminalId,
        reach: Reach,
    },
}

impl Mover {
    /// The session whose pane is the caller's own, when it has one.
    pub(in crate::host) fn own_session(&self) -> Option<TerminalId> {
        match self {
            Self::Person { shell } => *shell,
            Self::Agent { session, .. } => Some(*session),
        }
    }
}

/// Who a connection moves panes for. An agent connection whose issuing
/// session is no longer live moves nothing.
pub(in crate::host) fn mover(
    host: &SharedHost,
    client_id: ClientId,
) -> Result<Mover, ProtocolError> {
    match agent_session(host, client_id)? {
        None => Ok(Mover::Person {
            shell: host.client_standing().person_shell(client_id),
        }),
        Some((lineage, Some(session))) => Ok(Mover::Agent {
            lineage,
            session,
            reach: reach(host, client_id)?,
        }),
        Some((_, None)) => Err(denied(NO_LIVE_SESSION)),
    }
}

/// Why [`mover`] refuses an agent whose session no longer runs.
pub(in crate::host) const NO_LIVE_SESSION: &str =
    "Only a live agent session can move its pane; ask the person to move it";

/// The lineage an agent connection acts for and the live session its
/// authority was issued to, if it still runs; `None` for a person's
/// connection.
pub(in crate::host) fn agent_session(
    host: &SharedHost,
    client_id: ClientId,
) -> Result<Option<(Lineage, Option<TerminalId>)>, ProtocolError> {
    let Some(lineage) = acting_for(host, client_id) else {
        return Ok(None);
    };
    let authority = recorded_authority(host, client_id)?;
    let (_, session) = super::caller(host, &authority).map_err(denied)?;
    Ok(Some((lineage, session)))
}

/// Whether `lineage` controls the browser panes of `owner`, as it would
/// control a terminal of that lineage: its own, those of the terminals it
/// started and those of the agents it delegated to directly. It does not
/// control those of the sessions they started in turn, nor its parent's.
pub(in crate::host) fn controls_lineage(
    registry: &super::super::model::Registry,
    lineage: Lineage,
    owner: Lineage,
) -> Result<bool, String> {
    Ok(lineage_control(registry, lineage, owner, None)?.is_some())
}

/// Which of `owners` the lineage `lineage` controls the browser panes of,
/// as [`controls_lineage`] decides each.
pub(in crate::host) fn controlled_lineages(
    host: &SharedHost,
    lineage: Lineage,
    owners: &std::collections::HashSet<Lineage>,
) -> Result<std::collections::HashSet<Lineage>, String> {
    let registry = registry(host)?;
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    let mut controlled = std::collections::HashSet::new();
    for owner in owners {
        if controls_lineage(&registry, lineage, *owner)? {
            controlled.insert(*owner);
        }
    }
    Ok(controlled)
}

/// What an agent asks to do to a pane, which [`authorize_pane`] admits by
/// the same rules.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::host) enum PaneAct {
    Move,
    Rename,
    /// Reorder or resize within its strip.
    Arrange,
}

impl PaneAct {
    fn verb(self) -> &'static str {
        match self {
            Self::Move => "move",
            Self::Rename => "rename",
            Self::Arrange => "arrange",
        }
    }

    fn request(self) -> &'static str {
        match self {
            Self::Move => "MovePane",
            Self::Rename => "Rename",
            Self::Arrange => "Arrange",
        }
    }
}

/// Refuses moving `pane` for an agent that may not, as [`authorize_pane`]
/// decides.
pub(in crate::host) fn authorize_move(
    host: &SharedHost,
    mover: &Mover,
    pane: &crate::workspace_model::views::Pane,
) -> Result<(), ProtocolError> {
    authorize_pane(host, mover, pane, PaneAct::Move)
}

/// Refuses `act` on `pane` for an agent that may not: one whose approvals
/// are limited acts only on the panes of sessions it controls (its own
/// session, a terminal it started, or the session or console of an agent it
/// delegated to, as for terminal control), and one with Full approvals on
/// any pane but a browser pane. A browser pane is the agent's to move or name
/// only while it controls it, whatever its approvals: those rules are the
/// browser's own. Any other pane that shows
/// no session, such as an editor, is a Full agent's only.
pub(in crate::host) fn authorize_pane(
    host: &SharedHost,
    mover: &Mover,
    pane: &crate::workspace_model::views::Pane,
    act: PaneAct,
) -> Result<(), ProtocolError> {
    let Mover::Agent { lineage, reach, .. } = mover else {
        return Ok(());
    };
    if controls_pane(host, *lineage, pane)? {
        return Ok(());
    }
    if *reach == Reach::Full && matches!(pane.kind, crate::model::CardKind::Browser(_)) {
        return Err(match act {
            PaneAct::Move | PaneAct::Arrange => foreign_browser(pane.id),
            PaneAct::Rename => foreign_browser_rename(pane.id),
        });
    }
    let session = match &pane.kind {
        crate::model::CardKind::Chat(session) => Some(session.id),
        crate::model::CardKind::Terminal(session) => Some(session.id),
        _ => None,
    };
    let verb = act.verb();
    match reach {
        Reach::Full => {
            attribute(*lineage, act.request(), session);
            Ok(())
        }
        Reach::Limited => Err(denied(format!(
            "Pane {} belongs to another session, and this agent can't {verb} it because its approvals are limited: it {verb}s only its own pane and those of the terminals and agents it started. Message that session with `cagents send`, or ask the person to {verb} it",
            pane.id
        ))),
        Reach::Peer => Err(denied(format!(
            "Pane {} belongs to another session. An agent {verb}s only its own pane and those of the terminals and agents it started; message that session with `cagents send`, or ask the person to {verb} it",
            pane.id
        ))),
    }
}

/// Whether `lineage` controls the session or browser `pane` shows, as
/// [`authorize_pane`] admits it whatever the agent's approvals.
pub(in crate::host) fn controls_pane(
    host: &SharedHost,
    lineage: Lineage,
    pane: &crate::workspace_model::views::Pane,
) -> Result<bool, ProtocolError> {
    let session = match &pane.kind {
        crate::model::CardKind::Chat(session) => session.id,
        crate::model::CardKind::Terminal(session) => session.id,
        crate::model::CardKind::Browser(browser) => {
            return controls_browser(host, lineage, pane.id, browser.id);
        }
        _ => return Ok(false),
    };
    Ok(controls(host, lineage, session)
        .map_err(internal)?
        .is_some())
}

/// Whether `lineage` created channel `channel` (or controls the lineage that
/// did).
pub(in crate::host) fn controls_channel_creator(
    host: &SharedHost,
    lineage: Lineage,
    channel: crate::model::ChannelId,
) -> Result<bool, ProtocolError> {
    let registry = registry(host).map_err(internal)?;
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    let Some(creator) = registry.channel_creator(channel).map_err(internal)? else {
        return Ok(false);
    };
    controls_lineage(&registry, lineage, creator).map_err(internal)
}

/// Whether `lineage` controls the browser `pane` shows. One the person took
/// over, or that became theirs when the session that opened it closed, is
/// refused even to that lineage, whatever its approvals: those rules are the
/// browser's own.
fn controls_browser(
    host: &SharedHost,
    lineage: Lineage,
    pane: crate::model::CardId,
    browser: crate::model::BrowserId,
) -> Result<bool, ProtocolError> {
    let registry = registry(host).map_err(internal)?;
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    match registry.browser_owner(browser).map_err(internal)? {
        Some(owner)
            if owner.pane == pane
                && controls_lineage(&registry, lineage, owner.agent.lineage)
                    .map_err(internal)? =>
        {
            match owner.agent.control {
                crate::browser_agent::BrowserControl::Agent => Ok(true),
                crate::browser_agent::BrowserControl::Person => Err(denied(format!(
                    "The person took over browser pane {browser}; leave it to them until they return it"
                ))),
                crate::browser_agent::BrowserControl::Ended => Err(denied(format!(
                    "Browser pane {browser} is the person's now that the session that opened it closed"
                ))),
            }
        }
        _ => Ok(false),
    }
}

fn foreign_browser(pane: crate::model::CardId) -> ProtocolError {
    denied(format!(
        "Pane {pane} is a browser pane that belongs to another session or the person. An agent moves only the browser panes it or an agent it started opened, so ask the person to move it. `cagents browser close` closes it if this agent has Full approvals"
    ))
}

fn foreign_browser_rename(pane: crate::model::CardId) -> ProtocolError {
    denied(format!(
        "Pane {pane} is a browser pane that belongs to another session or the person, so this agent can't rename it; ask the person to rename it"
    ))
}

/// A Full agent's workspace edit that would move or name a browser pane keeps
/// to the browser's rules, as [`authorize_pane`] does. Closing one is open to
/// it whoever has the pane, by itself or with its channel or project, as it
/// is with `cagents browser close`.
fn keeps_browser_panes(
    host: &SharedHost,
    lineage: Lineage,
    request: &ClientRequest,
) -> Result<(), ProtocolError> {
    use crate::workspace_model::{ModelEdit as E, views::Change};
    let (ClientRequest::EditWorkspaceModel { edit } | ClientRequest::ApplyWorkspaceEdit { edit }) =
        request
    else {
        return Ok(());
    };
    // The handler resolves the edit's paths the same way; one it can't
    // resolve fails there.
    let Ok(edit) = edit.clone().canonicalized() else {
        return Ok(());
    };
    let mut act = PaneAct::Move;
    let (scope, id) = match edit {
        E::ChangeView {
            scope,
            change:
                Change::Update { before, pane } | Change::UpdateTerminalSource { before, pane, .. },
            ..
        } if before.agent_title != pane.agent_title => {
            act = PaneAct::Rename;
            (scope, pane.id)
        }
        E::ChangeView {
            scope,
            change: Change::Transfer { id, .. } | Change::Move { id, .. },
            ..
        } => (scope, id),
        _ => return Ok(()),
    };
    let named = {
        let registry = registry(host).map_err(internal)?;
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let (view, _) = registry.view_snapshot(&scope).map_err(internal)?;
        view.and_then(|view| view.panes.into_iter().find(|pane| pane.id == id))
    };
    if let Some(pane) = named
        && let crate::model::CardKind::Browser(browser) = &pane.kind
        && !controls_browser(host, lineage, pane.id, browser.id)?
    {
        return Err(match act {
            PaneAct::Move | PaneAct::Arrange => foreign_browser(pane.id),
            PaneAct::Rename => foreign_browser_rename(pane.id),
        });
    }
    Ok(())
}

/// A linked computer's session sends its scoped requests on the
/// connection it proved, carrying the capability that proof issued; each is
/// then held to that capability's scope as it is handled. Any other authority
/// on that connection is refused, as on a local session's.
fn own_peer_request(host: &SharedHost, client_id: ClientId, request: &ClientRequest) -> bool {
    let (ClientRequest::Agent { authority, .. }
    | ClientRequest::Automation { authority, .. }
    | ClientRequest::Command { authority, .. }
    | ClientRequest::Candidates { authority, .. }) = request
    else {
        return false;
    };
    authority
        .token()
        .is_some_and(|token| host.peers().issued_to(token, client_id))
}

/// Whether `request` presents a peer capability issued to another
/// connection. Only the connection a proof was answered on may act with the
/// capability it earned, whether or not this one has authenticated.
fn carries_foreign_peer_capability(
    host: &SharedHost,
    client_id: ClientId,
    request: &ClientRequest,
) -> bool {
    let (ClientRequest::Agent { authority, .. }
    | ClientRequest::Automation { authority, .. }
    | ClientRequest::Command { authority, .. }
    | ClientRequest::Candidates { authority, .. }) = request
    else {
        return false;
    };
    super::super::device_trust::is_peer_capability(authority)
        && !own_peer_request(host, client_id, request)
}

pub(in crate::host) fn acting_for(host: &SharedHost, client_id: ClientId) -> Option<Lineage> {
    host.client_standing().acting_for(client_id)
}

/// An agent may start only a new terminal. One that names a predecessor or an
/// ID some lineage already used would join, and so take over, that lineage.
fn fresh(host: &SharedHost, session: &TerminalSession) -> Result<(), ProtocolError> {
    if session.predecessor.is_some()
        || session.recovery_origin.is_some()
        || session.owned_codex_listener.is_some()
    {
        return Err(denied(
            "An agent session may start a new terminal but not relaunch one",
        ));
    }
    let registry = registry(host).map_err(internal)?;
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    require_unused_id(&registry, session.id)
}

fn require_unused_id(
    registry: &super::super::model::Registry,
    terminal: TerminalId,
) -> Result<(), ProtocolError> {
    if registry.lineage_recorded(terminal).map_err(internal)? {
        return Err(used_terminal_id(terminal));
    }
    Ok(())
}

pub(in crate::host) fn used_terminal_id(terminal: TerminalId) -> ProtocolError {
    ProtocolError::new(
        ProtocolErrorCode::TerminalAlreadyExists,
        format!("terminal {terminal} was already used"),
        false,
    )
}

/// Why a lineage may change a terminal.
enum Control {
    /// It is the lineage's own session.
    Own,
    /// It is a terminal the lineage started.
    Started,
    /// It is the session, or the console, of an agent the lineage delegated to.
    Delegated {
        agent: Box<crate::agent_execution::Agent>,
        console: bool,
    },
}

/// Whether `lineage` may change `terminal`, and why: it is that lineage's own
/// session, one it started, or the session or console of an agent it
/// delegated to.
fn controls(
    host: &SharedHost,
    lineage: Lineage,
    terminal: TerminalId,
) -> Result<Option<Control>, String> {
    let registry = registry(host)?;
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    let target = registry
        .session_lineage(terminal)?
        .unwrap_or(Lineage(terminal));
    lineage_control(&registry, lineage, target, Some(terminal))
}

/// Whether `lineage` controls the sessions of `target`, and why, as for
/// [`controls`]; `terminal`, when given, is the session asked about, which
/// matches a delegated agent's session or console by ID too.
fn lineage_control(
    registry: &super::super::model::Registry,
    lineage: Lineage,
    target: Lineage,
    terminal: Option<TerminalId>,
) -> Result<Option<Control>, String> {
    if target == lineage {
        return Ok(Some(Control::Own));
    }
    if registry.terminal_owner(target)? == Some(lineage) {
        return Ok(Some(Control::Started));
    }
    for agent in registry.agents(Some(&Origin::Child { parent: lineage }))? {
        let sessions = agent
            .session
            .as_ref()
            .map(|session| (session.id(), false))
            .into_iter()
            .chain(agent.console.as_ref().map(|console| (console.id, true)));
        for (session, console) in sessions.collect::<Vec<_>>() {
            if Some(session) == terminal
                || registry
                    .session_lineage(session)?
                    .unwrap_or(Lineage(session))
                    == target
            {
                return Ok(Some(Control::Delegated {
                    agent: Box::new(agent),
                    console,
                }));
            }
        }
    }
    Ok(None)
}

fn denied(message: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::PermissionDenied, message, false)
}

fn internal(message: String) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::Internal, message, false)
}
