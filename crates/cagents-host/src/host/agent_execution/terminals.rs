//! What a connection that authenticated as an agent session may do. It reads
//! every terminal, but changes only those its lineage controls: its own
//! session, the terminals it started and the sessions of the agents it
//! delegated to. Launching or sending input to a terminal grants access to
//! execution outside the caller's provider controls, so it requires Full.
//! Opening or closing a browser pane requires Full too, and a lineage acts
//! only on the browser panes it or an agent it delegated to opened: see
//! [`crate::browser_agent`]. Hosted peers must authenticate before doing
//! anything that needs a caller.
use super::registry;
use crate::{
    agent_execution::{Authority, Lineage, Origin},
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
    /// Moves a pane to another channel. The handler authorizes the pane it
    /// reads, at the view revision it moves it at, with [`authorize_move`].
    Place,
    /// About agent browser panes. The handler authorizes the pane it reads
    /// against the lineages the caller controls.
    Browser(&'a crate::browser_agent::Request),
    AccountReset,
    /// The service handler authenticates this request's own credential.
    Scoped(&'a Authority),
    /// Belongs to the user alone.
    Refused,
}

/// Classified without a fallback arm, so every new request has to choose.
fn access(request: &ClientRequest) -> Access<'_> {
    use ClientRequest as R;
    match request {
        R::WatchMobile { topic: crate::terminal_ipc::MobileWatch::BridgePresence }
        | R::ReadMobileBridges { .. }
        | R::RegisterMobileBridge(_) => Access::Refused,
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
                Feedback { .. } | MarkViewed { .. } | Queue { .. } | FinishStewarding { .. } | EnsureChannel { .. } => Access::Refused,
                Create { .. } | Update { .. } | Comment { .. } | Promote { .. } | Discard { .. } => Access::Scoped(authority),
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
        R::MovePane { .. } => Access::Place,
        R::Browser(request) => Access::Browser(request),
        R::DeviceOperation {
            operation: crate::device_service::Operation::AccountReset { .. },
        } => Access::AccountReset,
        R::Agent { authority, .. }
        | R::Automation { authority, .. }
        | R::Command { authority, .. }
        | R::SignDeviceChallenge { authority, .. } => Access::Scoped(authority),
        R::ReserveTerminalIds
        | R::CompletePendingTerminal { .. }
        | R::SpawnTerminalRetry { .. }
        | R::RetryPendingTerminalSave { .. }
        | R::DeviceOperation { .. }
        | R::DeviceTrust { .. }
        | R::ProviderUpdate { .. }
        | R::ProviderManage { .. }
        | R::Shutdown
        | R::ShutdownV1 { .. }
        | R::PrepareUpgrade { .. }
        | R::UpgradeImpact { .. }
        | R::PrepareConfirmedUpgrade { .. }
        | R::ResolveUpgradeChat { .. }
        | R::EditWorkspaceModel { .. }
        | R::ApplyWorkspaceEdit { .. }
        | R::RefreshAgentActivity { .. }
        | R::ObserveReviewRequests { .. }
        | R::ObserveReviewMonitor { .. }
        | R::WatchNotifications { .. }
        | R::NotificationPresence { .. }
        | R::ReadNotifications
        | R::NotificationPreferencesChanged { .. }
        | R::AcknowledgeNotification { .. }
        | R::SendTestNotification
        | R::SendTestMobileNotification
        | R::ChatStart { .. }
        | R::ChatStartInPane { .. }
        | R::ChatResumeDirect { .. }
        | R::ChatRecoverAccount { .. }
        | R::ChatAttach { .. }
        | R::ChatDetach { .. }
        | R::ChatCommand { .. }
        | R::ChatDeliver { .. }
        | R::ChatVisibility { .. }
        | R::ChatHoldsFollowups { .. }
        | R::ChatRead { .. }
        | R::ChatClose { .. }
        | R::ChatCloseRetained { .. }
        | R::BeginChatClose { .. }
        | R::ReadChatClose { .. }
        | R::AcknowledgeChatClose { .. }
        | R::ChatLostProcesses { .. }
        | R::ChatCapacityInspect
        | R::ChatCapacitySet { .. }
        | R::ChatReleaseInspect { .. }
        | R::ChatRelease { .. }
        | R::ChatList
        | R::ChatListPage { .. }
        | R::ChatAcknowledge { .. }
        | R::ChatPreview { .. }
        | R::ChatCandidates { .. }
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
        | R::WatchConversationPullRequests { .. }
        // A window's status bar; a session keeping the sampler running would
        // be a cost nobody sees.
        | R::WatchDeviceStats
        // The reviewer answers for the person; no agent may steer it.
        | R::PermissionReviewer { .. }
        | R::Work(crate::work::Request::Pin { .. } | crate::work::Request::PinCard { .. } | crate::work::Request::Remove(_)) => {
            Access::Refused
        }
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
        let requires_authority = host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .client_requires_session_authority(client_id);
        return require_external_peer(requires_authority);
    }
    // A peer capability acts only on the connection whose proof it answered.
    if super::super::device_trust::is_peer_capability(authority)
        && !host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .peers
            .issued_to(authority.token().unwrap_or_default(), client_id)
    {
        return Err(denied(
            "This device capability was issued to another connection",
        ));
    }
    let lineage = match super::origin(host, authority).map_err(denied)? {
        Origin::Child { parent } => parent,
        Origin::User | Origin::Automation { .. } | Origin::Browser => {
            return Err(denied(
                "Only an agent session's capability can authenticate",
            ));
        }
    };
    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
    match state.agent_clients.get(&client_id) {
        Some(bound) if *bound != lineage => Err(denied(
            "This connection already acts for another agent session",
        )),
        _ => {
            state.agent_clients.insert(client_id, lineage);
            state
                .agent_client_authorities
                .insert(client_id, authority.clone());
            Ok(())
        }
    }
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
    let state = host.lock().unwrap_or_else(|p| p.into_inner());
    if state.peers.ended(client_id) {
        return Err(denied(super::super::device_trust::ended()));
    }
    Ok((
        state.agent_clients.get(&client_id).copied(),
        state.client_requires_session_authority(client_id),
    ))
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

/// Refuses requests outside the connection's authority.
pub(in crate::host) fn admit(
    host: &SharedHost,
    client_id: ClientId,
    request: &ClientRequest,
) -> Result<(), ProtocolError> {
    let standing = connection_authority(host, client_id)?;
    if carries_foreign_peer_capability(host, client_id, request) {
        return Err(denied(
            "A device capability acts only on the connection that proved it",
        ));
    }
    admit_access(host, client_id, standing, access(request), || {
        own_peer_request(host, client_id, request)
    })
}

/// [`admit`] for a named operation that belongs to the person alone, as a
/// baseline request classified [`Access::Refused`] does.
pub(in crate::host) fn admit_person_only(
    host: &SharedHost,
    client_id: ClientId,
) -> Result<(), ProtocolError> {
    let standing = connection_authority(host, client_id)?;
    admit_access(host, client_id, standing, Access::Refused, || false)
}

/// The agent lineage the connection acts for, and whether it must
/// authenticate as its hosted session.
type Standing = (Option<Lineage>, bool);

fn admit_access(
    host: &SharedHost,
    client_id: ClientId,
    (lineage, requires_authority): Standing,
    access: Access<'_>,
    own_peer_request: impl FnOnce() -> bool,
) -> Result<(), ProtocolError> {
    let Some(lineage) = lineage else {
        return match access {
            Access::Open => Ok(()),
            Access::Scoped(authority) if authority.token().is_some() => Ok(()),
            _ => require_external_peer(requires_authority),
        };
    };
    match access {
        Access::Open => Ok(()),
        Access::Scoped(_) if own_peer_request() => Ok(()),
        Access::Scoped(_) | Access::Refused => Err(denied(
            "An agent session's connection may only read terminals and change its own",
        )),
        Access::Spawn(session) => {
            fresh(host, session)?;
            require_full_terminal_access(host, client_id, || {
                "This agent can't start a terminal because its approvals are limited. Use `cagents agent spawn` for a task within its permission mode.".into()
            })
        }
        Access::Place | Access::AccountReset => Ok(()),
        Access::Browser(request) => {
            use crate::browser_agent::Request;
            match request {
                Request::List => Ok(()),
                Request::Open { .. } | Request::Close { .. } => {
                    require_full_terminal_access(host, client_id, || {
                        "This agent can't open or close browser panes because its approvals are limited: a browser reaches the network and this computer's files from outside its sandbox. Ask the person to open the page".into()
                    })
                }
                Request::Endpoint => require_full_terminal_access(host, client_id, || {
                    "This agent can't drive browser panes because its approvals are limited: a browser reaches the network and this computer's files from outside its sandbox".into()
                }),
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
                return Err(denied(format!(
                    "Terminal {terminal} belongs to another session; message it with `cagents send` instead"
                )));
            };
            match access {
                Access::Input(terminal) => typing_into(host, client_id, terminal, control),
                _ => Ok(()),
            }
        }
    }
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
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agent_client_authorities
        .get(&client_id)
        .cloned()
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

/// A terminal can execute any program it receives from a launch or from
/// input. Use the caller's current ceiling for both, including plain shells.
fn require_full_terminal_access(
    host: &SharedHost,
    client_id: ClientId,
    refusal: impl FnOnce() -> String,
) -> Result<(), ProtocolError> {
    let authority = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agent_client_authorities
        .get(&client_id)
        .cloned()
        .ok_or_else(|| denied("This connection's agent authority is no longer recorded"))?;
    if full_access(host, &authority).map_err(denied)? {
        Ok(())
    } else {
        Err(denied(refusal()))
    }
}

/// Whether `authority`'s session still has the Full approvals driving a
/// browser pane needs, as minting its endpoint required.
pub(in crate::host) fn may_drive_browsers(host: &SharedHost, authority: &Authority) -> bool {
    full_access(host, authority).unwrap_or(false)
}

fn full_access(host: &SharedHost, authority: &Authority) -> Result<bool, String> {
    super::caller(host, authority)?;
    Ok(super::caller_ceiling(host, authority)?.is_some_and(|ceiling| ceiling.may_approve()))
}

fn typing_into(
    host: &SharedHost,
    client_id: ClientId,
    terminal: TerminalId,
    control: Control,
) -> Result<(), ProtocolError> {
    require_full_terminal_access(host, client_id, || {
        let (target, instead) = match control {
            Control::Delegated { agent, console } => {
                let name = agent.name.unwrap_or_else(|| format!("agent {}", agent.id));
                let surface = if console { "console" } else { "session" };
                (
                    format!("{name}'s {surface}"),
                    "Use `cagents agent message` instead.",
                )
            }
            Control::Own => {
                let state = host.lock().unwrap_or_else(|p| p.into_inner());
                let target = state
                    .terminals
                    .get(&terminal)
                    .map(|record| record.execution_launch())
                    .and_then(|launch| {
                        if crate::agent_execution::console_agent(launch).is_some() {
                            Some("its own console".to_owned())
                        } else {
                            crate::agent::Provider::launched(launch).map(|(provider, _)| {
                                format!("{}'s terminal {terminal}", provider.label())
                            })
                        }
                    })
                    .unwrap_or_else(|| format!("terminal {terminal}"));
                (target, "A person can type there in cagents.")
            }
        };
        format!("This agent can't type into {target} because its approvals are limited. {instead}")
    })
}

/// What an agent's request to move a pane is about.
pub(in crate::host) enum Mover {
    /// A person's connection, which may move any pane.
    Person,
    /// A connection acting for an agent session, whose live session is
    /// `session`: its own pane is the one showing it.
    Agent {
        lineage: Lineage,
        session: TerminalId,
    },
}

/// Who a connection moves panes for. An agent connection whose issuing
/// session is no longer live moves nothing.
pub(in crate::host) fn mover(
    host: &SharedHost,
    client_id: ClientId,
) -> Result<Mover, ProtocolError> {
    match agent_session(host, client_id)? {
        None => Ok(Mover::Person),
        Some((lineage, Some(session))) => Ok(Mover::Agent { lineage, session }),
        Some((_, None)) => Err(denied(
            "Only a live agent session can move its pane; ask the person to move it",
        )),
    }
}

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
    let authority = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agent_client_authorities
        .get(&client_id)
        .cloned()
        .ok_or_else(|| denied("This connection's agent authority is no longer recorded"))?;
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

/// Refuses moving `pane` for an agent that does not control its session: its
/// own session, a terminal it started, or the session or console of an
/// agent it delegated to, as for terminal control. A browser pane is the
/// agent's to move while it controls it, as `cagents browser close` would
/// close it. Any other pane that shows no session, such as an editor, is
/// never an agent's to move.
pub(in crate::host) fn authorize_move(
    host: &SharedHost,
    mover: &Mover,
    pane: &crate::workspace_model::views::Pane,
) -> Result<(), ProtocolError> {
    let Mover::Agent { lineage, .. } = mover else {
        return Ok(());
    };
    let session = match &pane.kind {
        crate::model::CardKind::Chat(session) => Some(session.id),
        crate::model::CardKind::Terminal(session) => Some(session.id),
        _ => None,
    };
    let controlled = match (session, &pane.kind) {
        (Some(terminal), _) => controls(host, *lineage, terminal)
            .map_err(internal)?
            .is_some(),
        (None, crate::model::CardKind::Browser(browser)) => {
            let registry = registry(host).map_err(internal)?;
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            match registry.browser_owner(browser.id).map_err(internal)? {
                Some(owner)
                    if owner.pane == pane.id
                        && controls_lineage(&registry, *lineage, owner.agent.lineage)
                            .map_err(internal)? =>
                {
                    match owner.agent.control {
                        crate::browser_agent::BrowserControl::Agent => true,
                        crate::browser_agent::BrowserControl::Person => {
                            return Err(denied(format!(
                                "The person took over browser pane {}; leave it to them until they return it",
                                browser.id
                            )));
                        }
                        crate::browser_agent::BrowserControl::Ended => {
                            return Err(denied(format!(
                                "Browser pane {} is the person's now that the session that opened it closed",
                                browser.id
                            )));
                        }
                    }
                }
                _ => false,
            }
        }
        (None, _) => false,
    };
    if controlled {
        return Ok(());
    }
    Err(denied(format!(
        "Pane {} belongs to another session. An agent moves only its own pane and those of the terminals and agents it started; message that session with `cagents send`, or ask the person to move it",
        pane.id
    )))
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
    authority.token().is_some_and(|token| {
        host.lock()
            .unwrap_or_else(|p| p.into_inner())
            .peers
            .issued_to(token, client_id)
    })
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
    host.lock()
        .unwrap_or_else(|p| p.into_inner())
        .agent_clients
        .get(&client_id)
        .copied()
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
    /// It is the lineage's own session, or a terminal it started.
    Own,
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
    if target == lineage || registry.terminal_owner(target)? == Some(lineage) {
        return Ok(Some(Control::Own));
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
