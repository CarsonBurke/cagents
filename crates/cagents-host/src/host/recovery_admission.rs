//! What a daemon admits while startup recovery holds original ownership.
//!
//! The hold exists so that nothing races a retained original whose commit
//! outcome is unknown: no second writer for one of its conversations or
//! terminals, and no work resubmitted on its behalf. That is a property of the
//! originals, not of the daemon. A request that can be shown to touch none of
//! them is admitted: reads, the explicit Close the hold offers, and work that
//! starts fresh beside the originals. Everything that names or could reuse a
//! retained identity keeps the hold's refusal; a client tells it apart from
//! other refusals by asking [`ClientRequest::StartupState`], which the hold
//! always answers.
//!
//! What recovery holds is every identity its restore could still adopt or has
//! adopted: the conversations and terminals the update's checkpoint names
//! (with their provider conversations), whatever this daemon hosts that it
//! did not start during the hold, and any allocation an authenticated holder
//! still owns. A conversation or terminal started during the hold is recorded
//! as independent, so it can send, read, close and reopen like any other.
//!
//! When only one terminal's own restore fails, that terminal is held by itself
//! ([`HostState::hold_original`]) and startup finishes: the daemon reports
//! Ready, and refuses only what reaches that terminal, or would carry, close or
//! remove many sessions at once, until it is closed.
//!
//! An agent whose console alone could not reconnect is held the same way
//! ([`HostState::hold_agent`]): its provider and accepted work go on in their
//! helper, and attaching its pane or conversation tries the console once more.
use super::state::{HeldAgent, Hold, HostState, SharedHost};
use super::taking_up::ask_again;
use crate::{
    agent::Provider,
    agent_execution::Operation as AgentOperation,
    chat::Session,
    device_service::{GitOperation, Operation as DeviceOperation},
    model::{LaunchRecipe, TerminalId, TerminalSession, agent_recovery},
    terminal_ipc::{ClientRequest, ProtocolError, ProtocolErrorCode},
    workspace_model::ModelEdit,
};
use std::borrow::Cow;

/// How a request relates to the originals recovery holds.
enum Access<'a> {
    /// Reads, presentation private to the connection, or state no original
    /// depends on.
    Open,
    /// The explicit, exact Close of an original, which is how the hold is
    /// meant to be resolved by hand.
    Close(Option<TerminalId>),
    /// Ordinary shutdown, which the hold admits only once no original owns work.
    Shutdown,
    /// A conversation start; admitted only when it is shown to be fresh.
    StartChat(&'a Session),
    /// A resume of an earlier conversation, admitted only for one started
    /// during the hold.
    PrepareResume(TerminalId),
    /// Moves a conversation started during the hold to another account.
    RecoverAccount {
        source: TerminalId,
        replacement: &'a Session,
    },
    /// A new terminal; admitted only when it is shown to be fresh.
    Spawn(&'a TerminalSession),
    /// Acts on one hosted conversation or terminal.
    Target(TerminalId),
    /// Attaches a conversation, adopting it from its helper when needed. That
    /// is how a held agent's console is tried again.
    Attach(TerminalId),
    /// Moves a terminal's conversation into a native chat, or reads it to
    /// offer that.
    HandOff(&'a Session),
    /// Names, could reuse, or changes what an original depends on.
    Held,
    /// Carries, closes or removes many sessions at once, so it could take a
    /// single held original with it.
    Everything,
}

/// The one hosted session that `request` acts on. A close that asks the helper
/// of a chat itself, and a start, need no session to be here.
pub(super) fn session(request: &ClientRequest) -> Option<TerminalId> {
    use ClientRequest as R;
    match (request, access(request)) {
        (R::ChatCloseRetained { .. } | R::BeginChatClose { .. }, _) => None,
        (_, Access::Target(id) | Access::Attach(id) | Access::Close(Some(id))) => Some(id),
        _ => None,
    }
}

/// Classified without a fallback arm, so every new request has to choose.
fn access(request: &ClientRequest) -> Access<'_> {
    use ClientRequest as R;
    match request {
        R::Connect { .. }
        | R::Authenticate { .. }
        | R::BuildInfo
        | R::StartupState
        | R::DaemonStatus
        | R::ProviderStatus
        | R::List
        | R::ListPage { .. }
        | R::ReadTerminalLineage { .. }
        | R::ReserveTerminalIds
        | R::ChatList
        | R::ChatListPage { .. }
        | R::VerifyChatTerminalHandoff { .. }
        | R::Attach { .. }
        | R::Detach { .. }
        | R::Snapshot { .. }
        | R::TerminalAcknowledge { .. }
        | R::AcknowledgeRedraw { .. }
        | R::SearchTerminal { .. }
        | R::CopyTerminalSelection { .. }
        | R::WatchTerminals
        | R::WatchMobile { .. }
        | R::RegisterMobileBridge(_)
        | R::ReadMobileBridges { .. }
        | R::WatchWorkspaceModel
        | R::ReadWorkspaceModel
        | R::ReadWorkspaceView { .. }
        | R::ReadWorkspaceSnapshot
        | R::ReadWorkspaceMetadata { .. }
        | R::ReadTerminalRemovalBasis { .. }
        | R::ReadCapturedTerminalRemovalBasis { .. }
        | R::ChatCapacityInspect
        | R::ChatReleaseInspect { .. }
        | R::ChatCandidates { .. }
        | R::UpgradeImpact { .. }
        | R::ObserveReviewRequests { .. }
        | R::ObserveReviewMonitor { .. }
        | R::WatchNotifications { .. }
        | R::NotificationPresence { .. }
        | R::ReadNotifications
        | R::NotificationPreferencesChanged { .. }
        | R::AcknowledgeNotification { .. }
        | R::SendTestNotification
        | R::SendTestMobileNotification
        | R::WatchWork
        | R::WatchDeviceStats
        | R::WatchConversationPullRequests { .. }
        | R::Candidates { request: crate::candidates::Request::List { .. } | crate::candidates::Request::Show { .. } | crate::candidates::Request::Timeline { .. } | crate::candidates::Request::ByChannel { .. }, .. }
        | R::Work(
            crate::work::Request::Board { .. }
            | crate::work::Request::RemovalPlan { .. }
            | crate::work::Request::Snapshots { .. }
            | crate::work::Request::Pin { .. }
            | crate::work::Request::PinCard { .. },
        )
        // Admitted only so its handler can explain that it was removed.
        | R::RetiredChannelWork
        // Inspects what holds a lost helper's Close, ending only processes
        // the person chose and the daemon proves are that conversation's.
        | R::ChatLostProcesses { .. }
        | R::ChatQueueRecipientScope { .. }
        | R::ChatReadExitedQueuePage { .. }
        | R::ChatReadExitedQueue { .. }
        | R::ChatReadRetiredQueueAttestation { .. }
        | R::ChatCommitExitedQueue { .. }
        | R::ReadChatClose { .. }
        | R::AcknowledgeChatClose { .. }
        // Device links name no hosted process.
        | R::DeviceTrust { .. }
        | R::PeerChallenge
        | R::PeerAuthenticate { .. }
        | R::SignDeviceChallenge { .. } => Access::Open,
        R::ApplyWorkspaceEdit { edit } | R::EditWorkspaceModel { edit } => model_access(edit),
        // A view change (creating its destination channel atomically in the
        // same transaction when `--new` is requested), both open as edits.
        // A rename is a view change or a channel's name, and opening a file
        // a view change.
        R::MovePane { .. } | R::Rename { .. } | R::OpenFile(_) => Access::Open,
        // A browser pane names no hosted process; opening and closing one are
        // view changes, open as edits.
        R::Browser(_) => Access::Open,
        // Retired: refused whatever the hold.
        R::RetiredPermissionReviewer => Access::Open,
        // Closing an original the reader is still attached to, as when the
        // hold is raised while it runs, is the Close the refusal offers.
        R::ChatClose { chat_id } => Access::Close(Some(*chat_id)),
        // `cagents terminal close` sends the second, which makes the same
        // checked close. An orphan has no pane to close it from instead.
        R::CloseTerminalChecked { terminal_id, .. } | R::ShutdownTerminal { terminal_id } => {
            Access::Close(Some(*terminal_id))
        }
        R::CloseTerminalSource { session, .. }
        | R::AbandonExitedTerminal { session, .. } => Access::Close(Some(session.id)),
        R::ChatCloseRetained { session } | R::BeginChatClose { session, .. } => Access::Close(Some(session.id)),
        R::Shutdown | R::ShutdownV1 { .. } => Access::Shutdown,
        R::ChatStart {
            session,
            source: None,
            terminate_source: false,
            ..
        }
        | R::ChatStartInPane { session, .. } => Access::StartChat(session),
        R::ChatPrepareResume { source }
        | R::ChatPrepareResumeWithQueue { source }
        | R::ChatPreparePaneResume { source, .. }
        | R::ChatResumeDirect { source, .. } => {
            Access::PrepareResume(source.id)
        }
        R::ChatReplaceLocalDraft { source, .. } => Access::Close(Some(source.id)),
        R::ChatRecoverAccount {
            source,
            replacement,
            ..
        } => Access::RecoverAccount {
            source: source.id,
            replacement,
        },
        R::Spawn { session, .. } => Access::Spawn(session),
        R::ChatAttach { session } => Access::Attach(session.id),
        R::ChatDetach { chat_id }
        | R::ChatCommand { chat_id, .. }
        | R::ChatDeliver { chat_id, .. }
        | R::ChatVisibility { chat_id, .. }
        | R::ChatHoldsFollowups { chat_id, .. }
        | R::ChatRead { chat_id, .. }
        | R::ChatAcknowledge { chat_id, .. }
        | R::ChatReturnTerminal { chat_id } => Access::Target(*chat_id),
        R::ChatRelease { proof, .. } => Access::Target(proof.session.id),
        R::ChatCommitTerminal { terminal_id }
        | R::Input { terminal_id, .. }
        | R::Paste { terminal_id, .. }
        | R::Key { terminal_id, .. }
        | R::Mouse { terminal_id, .. }
        | R::Focus { terminal_id, .. }
        | R::Scroll { terminal_id, .. }
        | R::Resize { terminal_id, .. }
        | R::SetVisibility { terminal_id, .. }
        | R::Hibernate { terminal_id }
        | R::Resume { terminal_id, .. }
        | R::SetTheme { terminal_id, .. }
        | R::ClearTerminalScrollback { terminal_id }
        | R::RefreshAgentActivity { terminal_id } => Access::Target(*terminal_id),
        R::ReleaseCompletedTerminal { session, .. } => Access::Target(session.id),
        R::Agent { operation, .. } => agent_access(operation),
        R::Automation { operation, .. } => automation_access(operation),
        R::Command { .. } => Access::Held,
        R::DeviceOperation { operation } => device_access(operation),
        R::ChatStart { session, .. }
        | R::ChatPreview { session, .. }
        | R::ChatStartSelected { session, .. } => Access::HandOff(session),
        // These carry the update's or a pending start's own authority. What a
        // pending start would run is known only once its pane is read, so its
        // reservation checks it against single held originals.
        R::ResolveUpgradeChat { .. }
        | R::CompletePendingTerminal { .. }
        | R::SpawnTerminalRetry { .. }
        | R::RetryPendingTerminalSave { .. }
        | R::ProviderUpdate { .. }
        | R::ProviderManage { .. }
        | R::ChatCapacitySet { .. }
        | R::Candidates { .. }
        // Recovery may still adopt an original that is not resident yet, and
        // transcript pruning removes the files this leaves out.
        | R::ListResidentTerminals => Access::Held,
        R::PrepareUpgrade { .. }
        | R::PrepareConfirmedUpgrade { .. }
        | R::Work(crate::work::Request::Remove(_)) => Access::Everything,
    }
}

/// Edits of the shared model start, attach and close nothing. Replacing the
/// source of a pane whose conversation still runs, or removing a terminal pane
/// whose worker lives, is refused by the edit's own ownership checks, and
/// Close itself stays on its explicit requests. Deleting a channel or closing
/// a project removes many panes at once with no such check, among them those
/// of originals the restore never reached, which are the reader's way back to
/// them; those wait for the hold to end.
fn model_access(edit: &ModelEdit) -> Access<'static> {
    match edit {
        ModelEdit::OpenProject { .. }
        | ModelEdit::ReopenProject { .. }
        | ModelEdit::CreateChannel { .. }
        | ModelEdit::ResetNavigation { .. }
        | ModelEdit::ReorderNavigation { .. }
        | ModelEdit::ReorderProjects { .. }
        | ModelEdit::SeedProjectOrder { .. }
        | ModelEdit::RetitleChannel { .. }
        | ModelEdit::AgentRetitleChannel { .. }
        | ModelEdit::SuggestChannelTitle { .. }
        | ModelEdit::SeedView { .. }
        | ModelEdit::ChangeView { .. }
        | ModelEdit::SuggestConversationTitle { .. }
        | ModelEdit::RetiredChannelWorkChanged
        // Only a channel whose view holds no pane.
        | ModelEdit::RetireEmptyChannel { .. }
        | ModelEdit::RetireUnnamedChannel { .. } => Access::Open,
        ModelEdit::CloseProject { .. }
        | ModelEdit::CloseConfirmedProject { .. }
        | ModelEdit::DeleteChannel { .. } => Access::Everything,
        ModelEdit::AgentsChanged => Access::Held,
    }
}

/// Reads, and the caller's own mailbox, are open. Anything that prompts,
/// controls or closes an agent can reach a retained conversation.
fn agent_access(operation: &AgentOperation) -> Access<'static> {
    use AgentOperation as O;
    match operation {
        O::Status(_)
        | O::Run(_)
        | O::Submitted(_)
        | O::List
        | O::Directory(_)
        | O::AccountInfo(_)
        | O::Requests(_)
        | O::Inbox(_)
        | O::PeekInbox(_)
        | O::AcknowledgeInbox(_)
        // A terminal's own messages; never a retained conversation's.
        | O::Hook(_)
        | O::Transcript(_)
        | O::Members(_)
        | O::Sessions(_)
        | O::SessionsWithPlacement(_)
        | O::Context { .. }
        | O::Stopped(_)
        | O::CompactionStatus(_) => Access::Open,
        O::Submit(_)
        | O::Close(_)
        | O::CloseInterrupted { .. }
        | O::Console { .. }
        | O::Control { .. }
        | O::SendMessage(_)
        | O::Send(_)
        | O::Prompt { .. }
        | O::ContinueInterrupted { .. }
        | O::SuspendForUpdate { .. }
        | O::Deliver(_)
        | O::Resume(_)
        | O::Compact(_)
        | O::CompactTracked(_) => Access::Held,
    }
}

/// Reading and changing definitions and proposals is open; running one, or
/// cancelling a run, acts on agents.
fn automation_access(request: &crate::automations::Request) -> Access<'static> {
    use crate::automations::Request as R;
    match request {
        R::List { .. }
        | R::Show { .. }
        | R::Create { .. }
        | R::Edit { .. }
        | R::SetEnabled { .. }
        | R::Remove { .. }
        | R::History { .. }
        | R::ShowFiring { .. }
        | R::ShowRun { .. }
        | R::Propose { .. }
        | R::Proposal { .. }
        | R::PendingProposals { .. }
        | R::ResolveProposal { .. }
        | R::Audit { .. }
        | R::PromptAnswering
        | R::PromptDecisions { .. } => Access::Open,
        // Turning answering back on for a session lets an automation answer
        // its prompts, which gives it work.
        R::RunNow { .. } | R::Cancel { .. } | R::SetSessionPrompts { .. } => Access::Held,
    }
}

/// A new conversation reads accounts, skills and files, and may need its
/// account signed in again first; a login refreshes credentials an original
/// keeps using. Replacing or removing an account home, or removing a worktree,
/// can pull them from under an original.
fn device_access(operation: &DeviceOperation) -> Access<'static> {
    use DeviceOperation as O;
    match operation {
        O::Home
        | O::ProjectNavigation { .. }
        | O::AccountsRead
        | O::AccountsRefresh
        | O::AccountsCache { .. }
        | O::Skills { .. }
        | O::AccountLogin { .. }
        | O::AccountProbe { .. }
        | O::AccountProbeAfterLogin { .. }
        | O::Discover { .. }
        | O::List { .. }
        | O::ListPage { .. }
        | O::Read { .. }
        | O::Write { .. }
        | O::AccountDefault { .. }
        | O::ReadImage { .. }
        | O::ReadImageAsset { .. }
        | O::ImageAssetSizes(_)
        | O::ImageStamps { .. }
        | O::StageImagePart(_)
        | O::StageFilePart(_)
        | O::ReadFilePart(_)
        | O::AccountReset { .. }
        // The proof checks StartupState and reports that it cannot establish
        // absence while the daemon's inventory is incomplete.
        | O::CloseTerminalProof(_)
        // Source control reads and changes the index, as Git's Stage and
        // Commit above do, and removes nothing a recovery holds.
        | O::Repository(_)
        | O::RepositorySave(_)
        // Reads transcripts and asks an agent for its conversations, as an
        // account probe does.
        | O::ConversationHistory(_) => Access::Open,
        O::Git { operation, .. } => match operation {
            GitOperation::RemoveWorktree { .. }
            | GitOperation::CloseAndRemoveWorktree { .. } => Access::Everything,
            GitOperation::Status
            | GitOperation::Worktrees
            | GitOperation::CreateWorktree { .. }
            | GitOperation::CreateWorktreeFromBranch { .. }
            // Makes a checkout where one is missing, as creating one does.
            // It replaces only that worktree's own record, whose folder is
            // already gone, so no checkout a recovery holds is removed.
            | GitOperation::RecreateWorktree { .. }
            | GitOperation::Diff { .. }
            | GitOperation::Stage { .. }
            | GitOperation::Unstage { .. }
            | GitOperation::Commit { .. }
            | GitOperation::CheckWorktreeRemoval { .. } => Access::Open,
        },
        O::CloseTerminalRetained(_) | O::AccountLifecycle { .. } | O::AccountsUpdate { .. } => {
            Access::Held
        }
        O::RemoveMergedWorktree { .. } | O::CloseSessions(_) => Access::Everything,
    }
}

#[cfg(target_os = "macos")]
pub(super) fn restoring_terminals() -> ProtocolError {
    ProtocolError::new(
        ProtocolErrorCode::TerminalUnavailable,
        "The application update is still restoring its terminals",
        true,
    )
}

/// Refuses what startup recovery's hold on original ownership does not admit.
/// Called before and after the control gate; admitting a fresh start records
/// its identity as independent of recovery, which repeating does not change.
pub(super) fn admit(host: &SharedHost, request: &ClientRequest) -> Result<(), ProtocolError> {
    #[cfg(target_os = "macos")]
    let parked_exempt = matches!(
        request,
        ClientRequest::Connect { .. }
                | ClientRequest::Authenticate { .. }
                | ClientRequest::BuildInfo
                | ClientRequest::StartupState
                | ClientRequest::DaemonStatus
                | ClientRequest::List
                | ClientRequest::ListPage { .. }
                | ClientRequest::ReadTerminalLineage { .. }
                | ClientRequest::ChatList
                | ClientRequest::ChatListPage { .. }
                // Bridge presence concerns only this daemon's live connections.
                | ClientRequest::WatchMobile {
                    topic: crate::terminal_ipc::MobileWatch::BridgePresence,
                }
                | ClientRequest::RegisterMobileBridge(_)
                | ClientRequest::ReadMobileBridges { .. }
    );
    #[cfg(not(target_os = "macos"))]
    let parked_exempt = false;
    admit_access(host, access(request), parked_exempt)
}

/// [`admit`] for a linked computer's relay: a reply it carries is a message
/// sent here, as `Send` is, while taking mail only reads it, as an inbox does.
pub(super) fn admit_relay(
    host: &SharedHost,
    request: &crate::device_trust::Relay,
) -> Result<(), ProtocolError> {
    use crate::device_trust::Relay as R;
    let access = match request {
        R::Authenticate { .. } | R::Watch { .. } | R::Acknowledge { .. } => Access::Open,
        R::Reply { .. } => Access::Held,
    };
    admit_access(host, access, false)
}

/// [`admit`] for what a linked computer asks about the prompts here: an answer
/// gives its session work, as a reply does, while the rest reads or records.
pub(super) fn admit_device_prompts(
    host: &SharedHost,
    request: &crate::automations::prompts::remote::Request,
) -> Result<(), ProtocolError> {
    use crate::automations::prompts::remote::Request as R;
    let access = match request {
        R::SetAllowed { .. } | R::Watch { .. } | R::Look { .. } => Access::Open,
        R::Answer(_) | R::Leave { .. } | R::TakeWaiting { .. } => Access::Held,
    };
    admit_access(host, access, false)
}

/// [`admit`] for a named operation that acts on the conversation or terminal
/// `id`, as a baseline request classified [`Access::Target`] does.
pub(super) fn admit_target(host: &SharedHost, id: TerminalId) -> Result<(), ProtocolError> {
    admit_access(host, Access::Target(id), false)
}

/// `parked_exempt`: whether the request is one a parked update still admits.
fn admit_access(
    host: &SharedHost,
    access: Access<'_>,
    #[cfg_attr(not(target_os = "macos"), allow(unused_variables))] parked_exempt: bool,
) -> Result<(), ProtocolError> {
    if host.startup_state() == crate::terminal_ipc::StartupState::Ready
        && !host.lifecycle().holds_originals()
    {
        return Ok(());
    }
    let mut guard = host.lock().unwrap_or_else(|p| p.into_inner());
    let mut state: &mut HostState = &mut guard;
    #[cfg(target_os = "macos")]
    if state.has_parked_update() && !parked_exempt {
        return Err(restoring_terminals());
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if state.publishing_startup() && !matches!(access, Access::Open | Access::Close(_)) {
        return Err(ask_again());
    }
    let Some(detail) = state.startup_recovery().map(str::to_owned) else {
        return admit_beside_held(state, &access);
    };
    // Each original that is only being adopted holds itself.
    if let Access::Target(id) | Access::Attach(id) = access
        && state.is_back(id)
    {
        return admit_beside_held(state, &access);
    }
    let admitted = match access {
        Access::Open => true,
        Access::Close(target) => {
            if let Some(id) = target {
                state
                    .recovery_independence
                    .note_conversation(&state.chats, id);
            }
            true
        }
        // One admitted while this blocks it would never finish, and refuse
        // the Close that could end the hold.
        Access::Shutdown => !state.startup_blocks_shutdown(),
        Access::Target(id) | Access::Attach(id) => {
            state
                .recovery_independence
                .note_conversation(&state.chats, id);
            state.recovery_independence.contains(id)
        }
        Access::PrepareResume(source) => state.recovery_independence.contains(source),
        Access::RecoverAccount {
            source,
            replacement,
        } => {
            if !state.recovery_independence.contains(source)
                || replacement.terminal.is_some()
                || replacement.owned_codex_listener.is_some()
            {
                false
            } else {
                drop(guard);
                let owned = super::chat::has_native_owner(replacement)?;
                guard = host.lock().unwrap_or_else(|p| p.into_inner());
                state = &mut guard;
                let admitted = !owned && !held_by_recovery(state, replacement.id);
                if admitted {
                    state.recovery_independence.insert(replacement.id);
                }
                admitted
            }
        }
        Access::StartChat(session) => {
            drop(guard);
            let fresh = fresh_chat(host, session)?;
            guard = host.lock().unwrap_or_else(|p| p.into_inner());
            state = &mut guard;
            // Recovery cannot adopt this identity between the two checks: it
            // adopts only what its checkpoint and holders already name.
            let admitted = fresh && !held_by_recovery(state, session.id);
            if admitted {
                state.recovery_independence.insert(session.id);
            }
            admitted
        }
        Access::Spawn(session) => {
            drop(guard);
            let fresh = fresh_terminal(session)?;
            guard = host.lock().unwrap_or_else(|p| p.into_inner());
            state = &mut guard;
            let admitted = fresh
                && !held_by_recovery(state, session.id)
                && independent_selection(state, &session.launch);
            if admitted {
                state.recovery_independence.insert(session.id);
            }
            admitted
        }
        Access::HandOff(_) | Access::Held | Access::Everything => false,
    };
    if admitted {
        return Ok(());
    }
    // Adopting an original ends without anybody's help. A recovery that failed
    // doesn't.
    Err(if state.failed_recovery().is_some() {
        refusal(&detail)
    } else {
        ask_again()
    })
}

/// Refuses what reaches an original held by itself once startup is otherwise
/// finished. Everything else restored, so nothing beside it waits.
fn admit_beside_held(state: &HostState, access: &Access<'_>) -> Result<(), ProtocolError> {
    let by_id = |id: TerminalId| state.hold_on(id);
    let terminal = |(id, reason)| Hold::Terminal { id, reason };
    let held = match access {
        Access::Open | Access::Close(_) | Access::Held => None,
        // A held agent's relaunch names this installation's command, so an
        // update would leave it nothing to reconnect with.
        Access::Everything => state.held_originals().next().map(terminal).or_else(|| {
            let (_, held) = state.held_agents().next()?;
            Some(Hold::Agent(held))
        }),
        // A shutdown waits for the Close even of a terminal that has exited,
        // so once admitted it would never finish and refuse that Close. A held
        // agent's provider outlives the daemon, and the next one tries its
        // console again.
        Access::Shutdown => state.held_originals().next().map(terminal),
        Access::Target(id) | Access::PrepareResume(id) => by_id(*id),
        // Attaching a held agent is what tries its console again.
        Access::Attach(id) => state
            .original_hold(*id)
            .map(|reason| terminal((*id, reason))),
        Access::RecoverAccount {
            source,
            replacement,
        } => by_id(*source).or_else(|| by_id(replacement.id)),
        Access::StartChat(session) | Access::HandOff(session) => held_chat(state, session),
        Access::Spawn(session) => {
            by_id(session.id).or_else(|| held_selection(state, &session.launch))
        }
    };
    held.map_or(Ok(()), |held| Err(refusal_beside_held(held)))
}

/// Not `StartupRecoveryHeld`: a window answers that by waiting for Ready,
/// which this daemon already reports, and trying again. It gives the command
/// that ends the hold, since an orphan has no pane to close.
fn refusal_beside_held(hold: Hold<'_>) -> ProtocolError {
    let message = match hold {
        Hold::Terminal { id, reason } => format!(
            "A terminal could not be fully restored. Close its pane, or run `cagents terminal close {id}`, then try again: {reason}"
        ),
        Hold::Agent(HeldAgent {
            agent,
            title,
            reason,
            ..
        }) => {
            let named = title.as_ref().map_or_else(
                || "An agent".to_owned(),
                |title| format!("The agent \u{201c}{title}\u{201d}"),
            );
            // Closing the pane ends the agent it names, so without the
            // agent's ID only Retry is left to name.
            let end = agent.map_or_else(String::new, |agent| {
                format!(
                    ", or run `cagents agent close {agent}` in a terminal outside Cagents to end it"
                )
            });
            format!(
                "{named} may still be working, but its console could not reconnect. Use Retry on its pane to reconnect it{end}, then try again: {reason}"
            )
        }
    };
    ProtocolError::new(ProtocolErrorCode::TerminalUnavailable, message, false)
}

/// Says that reconnecting the console of `held` failed for `reason`, and what
/// else ends its hold.
pub(super) fn still_held(held: &HeldAgent, reason: String) -> ProtocolError {
    refusal_beside_held(Hold::Agent(&HeldAgent {
        reason,
        ..held.clone()
    }))
}

/// Refuses to start or adopt `id` again while it is held by itself.
pub(super) fn admit_original(state: &HostState, id: TerminalId) -> Result<(), ProtocolError> {
    state
        .hold_on(id)
        .map_or(Ok(()), |held| Err(refusal_beside_held(held)))
}

/// [`admit_original`] for the console a held agent is waiting for, which its
/// own hold does not refuse: starting it is what ends that hold.
pub(super) fn admit_console(state: &HostState, id: TerminalId) -> Result<(), ProtocolError> {
    state.original_hold(id).map_or(Ok(()), |reason| {
        Err(refusal_beside_held(Hold::Terminal { id, reason }))
    })
}

/// Refuses to run `launch` when it would open the conversation of an original
/// held by itself. Checked where a terminal's start is reserved, so it covers
/// every route to one, including those whose request does not carry the launch.
pub(super) fn admit_launch(state: &HostState, launch: &LaunchRecipe) -> Result<(), ProtocolError> {
    held_selection(state, launch).map_or(Ok(()), |held| Err(refusal_beside_held(held)))
}

/// Refuses to start a provider for `session` when that would open the
/// conversation of an original held by itself. Checked where a conversation's
/// start is reserved, so it covers every route to one: an agent's own resume
/// names another conversation than the one it opens.
pub(super) fn admit_chat(state: &HostState, session: &Session) -> Result<(), ProtocolError> {
    held_chat(state, session).map_or(Ok(()), |held| Err(refusal_beside_held(held)))
}

/// The original held by itself that `session` is, is paired with, or would
/// open the conversation of, and why it is held.
fn held_chat<'a>(state: &'a HostState, session: &Session) -> Option<Hold<'a>> {
    state
        .hold_on(session.id)
        .or_else(|| state.hold_on(session.terminal.as_ref()?.id))
        .or_else(|| {
            let id = session.launch.session_id.as_deref()?;
            held_conversation(state, session.launch.provider, Some(id))
        })
}

/// The original held by itself whose conversation `launch` would open, or
/// could pick, and why it is held.
fn held_selection<'a>(state: &'a HostState, launch: &LaunchRecipe) -> Option<Hold<'a>> {
    // A picker opens nothing until a person chooses, as they could by hand in
    // any shell, and it is how an update reopens an agent it can't resume.
    if agent_recovery::is_picker_recipe(launch) {
        return None;
    }
    match selection(launch) {
        Selection::Nothing => None,
        Selection::New(provider, id) | Selection::Existing(provider, id) => {
            held_conversation(state, provider, Some(&id))
        }
        Selection::Unknown => {
            let (provider, _) = Provider::launched(launch)?;
            held_conversation(state, provider, None)
        }
    }
}

/// The original held by itself that runs the provider conversation `id`.
/// Without an ID the provider picks one, which could be any original's.
fn held_conversation<'a>(
    state: &'a HostState,
    provider: Provider,
    id: Option<&str>,
) -> Option<Hold<'a>> {
    let terminal = state.held_originals().find_map(|(terminal, reason)| {
        let session = &state.terminals.get(&terminal)?.session;
        match id {
            Some(id) => runs_conversation(session, provider, id),
            None => could_run(session, provider),
        }
        .then_some(Hold::Terminal {
            id: terminal,
            reason,
        })
    });
    terminal.or_else(|| {
        state.held_agents().find_map(|(_, held)| {
            held.sources
                .iter()
                .any(|source| {
                    source.launch.provider == provider
                        && id.is_none_or(|id| source.launch.session_id.as_deref() == Some(id))
                })
                .then_some(Hold::Agent(held))
        })
    })
}

/// Refuses a request while startup recovery retains the original owner.
pub(super) fn refusal(detail: &str) -> ProtocolError {
    ProtocolError::new(
        ProtocolErrorCode::StartupRecoveryHeld,
        format!(
            "{}; inspect available sessions or explicitly Close the original actor: {detail}",
            crate::chat::STARTUP_RECOVERY_REFUSAL
        ),
        false,
    )
}

/// Whether `id` is an identity recovery holds: one its checkpoint names, or
/// one this daemon hosts, is starting or adopting that it did not start
/// during the hold.
fn held_by_recovery(state: &HostState, id: TerminalId) -> bool {
    if state.recovery_independence.contains(id) {
        return false;
    }
    state.is_live(&id)
        || state.chats.contains_key(&id)
        || state.terminals.contains_key(&id)
        || state.startup_custody_contains(id)
        || state
            .retained_startup_checkpoint()
            .is_some_and(|checkpoint| checkpoint_names(checkpoint, id))
}

fn checkpoint_names(checkpoint: &crate::upgrade::handoff::Checkpoint, id: TerminalId) -> bool {
    checkpoint.chats.iter().any(|chat| {
        std::iter::once(&chat.source)
            .chain(
                chat.previous_sources
                    .iter()
                    .map(|previous| &previous.source),
            )
            .any(|source| source.id == id || source.terminal.as_ref().is_some_and(|t| t.id == id))
    }) || checkpoint.terminals.iter().any(|terminal| {
        std::iter::once(&terminal.source)
            .chain(&terminal.previous_sources)
            .any(|source| source.id == id)
    }) || checkpoint.carried.iter().any(|terminal| {
        std::iter::once(&terminal.source)
            .chain(&terminal.previous_sources)
            .any(|source| source.id == id)
    })
}

/// Provider conversations recovery holds: those its checkpoint names and
/// those of conversations and terminals this daemon hosts that it did not
/// start during the hold. A resume of one would be a second writer for an
/// original.
fn conversation_held_by_recovery(state: &HostState, provider: Provider, id: &str) -> bool {
    let runs = |session: &TerminalSession| runs_conversation(session, provider, id);
    if state.terminals.iter().any(|(terminal, record)| {
        !state.recovery_independence.contains(*terminal) && runs(&record.session)
    }) || state
        .retained_startup_checkpoint()
        .is_some_and(|checkpoint| {
            let lineage = |source, previous: &'_ Vec<TerminalSession>| {
                std::iter::once(source).chain(previous).any(runs)
            };
            checkpoint.terminals.iter().any(|terminal| {
                lineage(&terminal.source, &terminal.previous_sources)
                    || named_by(&terminal.recipe, provider, id)
            }) || checkpoint
                .carried
                .iter()
                .any(|terminal| lineage(&terminal.source, &terminal.previous_sources))
        })
    {
        return true;
    }
    let named = |session: &Session, launch: &crate::chat::Launch| {
        session.launch.provider == provider
            && (launch.session_id.as_deref() == Some(id)
                || session.launch.session_id.as_deref() == Some(id))
    };
    state.chats.iter().any(|(chat, record)| {
        !state.recovery_independence.contains(*chat)
            && record.session().launch.provider == provider
            && (record.handle().session_id().as_deref() == Some(id)
                || record.session().launch.session_id.as_deref() == Some(id))
    }) || state
        .retained_startup_checkpoint()
        .is_some_and(|checkpoint| {
            checkpoint.chats.iter().any(|chat| {
                named(&chat.source, &chat.launch)
                    || chat
                        .previous_sources
                        .iter()
                        .any(|previous| named(&previous.source, &previous.launch))
            })
        })
}

/// A conversation start is independent of recovery when it starts a new
/// provider conversation in a new allocation, with no terminal, retained
/// provider or listener, and no authenticated holder owns that allocation. A
/// resume is independent only of a provider conversation that was itself
/// started during the hold.
fn fresh_chat(host: &SharedHost, session: &Session) -> Result<bool, ProtocolError> {
    if session.terminal.is_some()
        || session.owned_codex_listener.is_some()
        || session.native_continuity != crate::chat::NativeContinuity::ReconnectOnly
    {
        return Ok(false);
    }
    if let Some(id) = &session.launch.session_id {
        let mut guard = host.lock().unwrap_or_else(|p| p.into_inner());
        let state: &mut HostState = &mut guard;
        state.recovery_independence.note_live(&state.chats);
        if !state
            .recovery_independence
            .contains_conversation(session.launch.provider, id)
            || conversation_held_by_recovery(state, session.launch.provider, id)
        {
            return Ok(false);
        }
    }
    Ok(!super::chat::has_native_owner(session)?)
}

/// A terminal start is independent of recovery when it relaunches nothing, no
/// authenticated holder owns its allocation, and the conversation its provider
/// opens is one [`independent_selection`] admits.
fn fresh_terminal(session: &TerminalSession) -> Result<bool, ProtocolError> {
    if session.predecessor.is_some()
        || session.recovery_origin.is_some()
        || session.owned_codex_listener.is_some()
        || session.resume_hint.is_some()
    {
        return Ok(false);
    }
    use crate::daemon::holder_registry::{self as registry, Kind};
    let unavailable = |error: String| {
        ProtocolError::new(
            ProtocolErrorCode::TerminalUnavailable,
            format!("Cannot read terminal holders: {error}"),
            true,
        )
    };
    let directory = registry::directory(Kind::Terminal).map_err(unavailable)?;
    let owned =
        registry::recovery_candidate(&registry::socket(&directory, session.id), Kind::Terminal)
            .map_err(unavailable)?
            .is_some();
    Ok(!owned)
}

/// Which of its provider's conversations a launch opens.
#[derive(Debug, PartialEq, Eq)]
enum Selection {
    /// Not a provider, or a new conversation the provider names itself.
    Nothing,
    /// A new conversation under an ID the launch chose.
    New(Provider, String),
    /// The saved conversation with this ID.
    Existing(Provider, String),
    /// One the provider picks or the launch names inexactly, such as the
    /// latest one, which could be an original's.
    Unknown,
}

/// Reads every argument, not only an interactive launch's: a provider's
/// subcommands, such as `codex exec resume`, resume conversations too. It
/// reads the launches cagents builds, which run the provider directly; a
/// shell command line is the person's own, as anything typed into one is.
fn selection(launch: &LaunchRecipe) -> Selection {
    let Some((provider, arguments)) = Provider::launched(launch) else {
        return Selection::Nothing;
    };
    let mut selected = Selection::Nothing;
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        let (flag, inline) = argument
            .split_once('=')
            .map_or((argument.as_str(), None), |(flag, value)| {
                (flag, Some(value))
            });
        // A pull request's linked session is one the provider picks too.
        if provider.is_latest_selector(flag) || flag == "--from-pr" {
            return Selection::Unknown;
        }
        if provider.is_identity_option(flag) {
            let value = inline.or_else(|| arguments.next().map(String::as_str));
            let Some(id) = value.filter(|id| id.len() == 36 && uuid::Uuid::parse_str(id).is_ok())
            else {
                return Selection::Unknown;
            };
            if selected != Selection::Nothing {
                return Selection::Unknown;
            }
            selected = if provider == Provider::Claude && flag == "--session-id" {
                Selection::New(provider, id.to_owned())
            } else {
                Selection::Existing(provider, id.to_owned())
            };
        } else if inline.is_none()
            && (provider.is_value_option(flag) || provider.is_cwd_option(flag))
        {
            arguments.next();
        }
    }
    selected
}

/// The launches a terminal's session names: its own, and the agent last seen
/// running in it, such as one typed into a shell. That one counts even when it
/// can't be resumed exactly, since it still says what the terminal runs.
fn launches(session: &TerminalSession) -> impl Iterator<Item = Cow<'_, LaunchRecipe>> {
    std::iter::once(Cow::Borrowed(&session.launch)).chain(
        session
            .resume_hint
            .as_deref()
            .and_then(agent_recovery::observed_launch_from_hint)
            .map(Cow::Owned),
    )
}

/// Whether a terminal runs the provider conversation `id`. Any argument that
/// names it counts, since an observed launch can carry options cagents can't
/// parse.
fn runs_conversation(session: &TerminalSession, provider: Provider, id: &str) -> bool {
    launches(session).any(|launch| {
        Provider::launched(&launch).is_some_and(|(runs, arguments)| {
            runs == provider
                && arguments.iter().any(|argument| {
                    argument == id
                        || argument
                            .split_once('=')
                            .is_some_and(|(_, value)| value == id)
                })
        })
    })
}

/// Whether a terminal runs `provider`, or an agent that couldn't be identified.
fn could_run(session: &TerminalSession, provider: Provider) -> bool {
    let unidentified = session.resume_hint.as_deref().is_some_and(|hint| {
        agent_recovery::withholds_original_resume(hint)
            && agent_recovery::observed_launch_from_hint(hint).is_none()
    });
    unidentified
        || launches(session)
            .any(|launch| Provider::launched(&launch).is_some_and(|(runs, _)| runs == provider))
}

/// Whether `launch` opens the provider conversation `id`, new or saved.
fn named_by(launch: &LaunchRecipe, provider: Provider, id: &str) -> bool {
    matches!(selection(launch),
        Selection::New(selected, ref conversation) | Selection::Existing(selected, ref conversation)
            if selected == provider && conversation == id)
}

/// Whether the conversation a launch opens is independent of recovery: a new
/// one under an ID nothing recovery holds uses, or one started during the
/// hold, as [`fresh_chat`] admits for conversations.
fn independent_selection(state: &mut HostState, launch: &LaunchRecipe) -> bool {
    match selection(launch) {
        Selection::Nothing => true,
        Selection::New(provider, id) => !conversation_held_by_recovery(state, provider, &id),
        Selection::Existing(provider, id) => {
            state.recovery_independence.note_live(&state.chats);
            state
                .recovery_independence
                .contains_conversation(provider, &id)
                && !conversation_held_by_recovery(state, provider, &id)
        }
        Selection::Unknown => false,
    }
}

/// What this daemon started while startup recovery held original ownership.
/// None of it is, or could become, a retained original.
#[derive(Default)]
pub(super) struct Independence {
    allocations: std::collections::BTreeSet<TerminalId>,
    conversations: std::collections::BTreeSet<(Provider, String)>,
}

impl Independence {
    pub(super) fn contains(&self, id: TerminalId) -> bool {
        self.allocations.contains(&id)
    }

    pub(in crate::host) fn insert(&mut self, id: TerminalId) {
        self.allocations.insert(id);
    }

    fn contains_conversation(&self, provider: Provider, id: &str) -> bool {
        self.conversations.contains(&(provider, id.to_owned()))
    }

    /// Remembers the provider conversation an independent allocation hosts,
    /// so it can be reopened after its actor is gone.
    fn note_conversation(
        &mut self,
        chats: &std::collections::BTreeMap<TerminalId, super::chat::Record>,
        id: TerminalId,
    ) {
        if !self.allocations.contains(&id) {
            return;
        }
        if let Some(record) = chats.get(&id)
            && let Some(conversation) = record.handle().session_id()
        {
            self.conversations
                .insert((record.session().launch.provider, conversation));
        }
    }

    fn note_live(&mut self, chats: &std::collections::BTreeMap<TerminalId, super::chat::Record>) {
        let independent = self.allocations.iter().copied().collect::<Vec<_>>();
        for id in independent {
            self.note_conversation(chats, id);
        }
    }
}

#[cfg(test)]
#[path = "recovery_admission/tests.rs"]
mod tests;
