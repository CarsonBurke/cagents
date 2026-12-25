//! A device window asks once. Its daemon resolves ownership and closes exact
//! resident sources without making the displaying computer attach to them.
use super::{ClientRequest, ProtocolError, ProtocolErrorCode, ServerResponse, SharedHost};
use crate::{
    agent_execution::{Agent, HostedSession},
    device_service::{PreparedWorktreeRemoval, Reply, SessionCloseScope},
    host::{
        agent_execution::continuation,
        chat,
        state::{ClientId, HostState},
        work::removal::discards,
        workspace,
        worktree_removal::{RemovalCaller, Reservation},
    },
    model::{ProjectKind, TerminalContinuity},
    persistence::add_saved_owners,
    project_sessions::{
        ProjectSessionClosure, ProjectSessionOwnership, ProjectSessionScope,
        shared_project_session_scope,
    },
    repository::{CancellationToken, RepositoryService},
    terminal_ipc::TerminalCloseResult,
    worktree_deletion::{Session, SessionKind},
};
use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// How long the sessions of a worktree being deleted get to close.
const SESSION_CLOSE_LIMIT: Duration = Duration::from_secs(60);

enum ChatTarget {
    Hosted(Result<Box<chat::CloseTarget>, ProtocolError>),
    CleanupAttachment(uuid::Uuid),
    Starting,
}

pub(super) fn remove_worktree(
    host: &SharedHost,
    client_id: ClientId,
    root: PathBuf,
    name: &str,
    close_sessions: bool,
    expected: Option<&crate::device_service::worktree_removal::CheckoutIdentity>,
) -> Result<Reply, ProtocolError> {
    let deadline =
        Instant::now() + crate::control::DEVICE_OPERATION_DEADLINE - Duration::from_secs(5);
    let removal =
        PreparedWorktreeRemoval::prepare_expected(root, name, expected).map_err(refusal)?;
    let reservation = Reservation::install(host, removal.checkout().path())?;
    if !reservation.protects(removal.checkout()) {
        return Err(refusal(crate::worktree_cleanup::WORKTREE_CHANGED));
    }
    if close_sessions {
        removal.ensure_removable(deadline).map_err(refusal)?;
        discards::ensure_none_for_older_window(removal.checkout().path()).map_err(refusal)?;
        let scope = ProjectSessionScope::new(vec![reservation.path().to_owned()], Vec::new());
        // Launch ownership authorizes the close. A reported working
        // directory can be stale or supplied by terminal output, so it only
        // contributes to the refusal checks below.
        //
        // What closing these won't end refuses the removal, so it does before
        // any of them closes. macOS can't tell an outside program from what
        // these run, so there only the check after they close refuses it.
        reservation.ensure_no_visitors(host).map_err(refusal)?;
        reservation.ensure_unclaimed(host).map_err(refusal)?;
        reservation
            .ensure_no_outside_processes(&[])
            .map_err(refusal)?;
        // The windows that ask this way never showed these to the person.
        if let Some(agent) = stopped_agents(host, client_id, &scope)
            .map_err(refusal)?
            .first()
        {
            let agent = match &agent.name {
                Some(name) => format!("The stopped agent \u{201c}{name}\u{201d}"),
                None => "A stopped agent".into(),
            };
            return Err(refusal(format!(
                "{agent} still belongs to this worktree. Close it, then try again; nothing was closed."
            )));
        }
        close_owned(host, client_id, None, &scope, || {
            check_close_open(host, deadline)?;
            removal.ensure_directories_current().map_err(refusal)
        })?;
        reservation.await_automations(host).map_err(refusal)?;
    }
    reservation
        .ensure_unoccupied_for(host, RemovalCaller::of_client(host, client_id))
        .map_err(refusal)?;
    let checkout = removal.checkout().path().to_owned();
    removal
        .remove(deadline, || {
            reservation.ensure_no_device_processes()?;
            discards::ensure_none_for_older_window(&checkout)?;
            check_close_open(host, deadline).map_err(|error| error.message)
        })
        .map_err(refusal)
}

/// Closes every session launched in the worktree at `path`. `check` runs
/// before each one closes.
pub(in crate::host) fn close_worktree_sessions(
    host: &SharedHost,
    client_id: ClientId,
    path: &Path,
    check: impl Fn() -> Result<(), String>,
) -> Result<(), ProtocolError> {
    let deadline = Instant::now() + SESSION_CLOSE_LIMIT;
    let scope = ProjectSessionScope::new(vec![path.to_owned()], Vec::new());
    // First, since one that can't be closed then costs no running session.
    let gate = super::control_gate(host);
    for agent in stopped_agents(host, client_id, &scope).map_err(refusal)? {
        let _shared = gate.shared();
        check_close_open(host, deadline)?;
        check().map_err(refusal)?;
        super::super::agent_execution::close_owned(host, &agent.origin, agent.id, None).map_err(
            |error| {
                refusal(format!(
                    "A stopped agent in this worktree couldn't be closed: {error}"
                ))
            },
        )?;
    }
    close_owned(host, client_id, None, &scope, || {
        check_close_open(host, deadline)?;
        check().map_err(refusal)
    })
}

/// The agents in `scope` that no process runs, such as those a daemon stop
/// ended. Each keeps its place there for a resume until it is closed.
fn stopped_agents(
    host: &SharedHost,
    client_id: ClientId,
    scope: &ProjectSessionScope,
) -> Result<Vec<Agent>, String> {
    let agents = super::super::agent_execution::registry(host)?
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .active_agents()?;
    // Read after the agents: one that starts in between is then hosted.
    let hosted = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        chat::chat_list_inventory(&state)
            .into_iter()
            .map(|chat| chat.id)
            .chain(
                state
                    .list(client_id)
                    .into_iter()
                    .map(|terminal| terminal.session.id),
            )
            .collect::<HashSet<_>>()
    };
    Ok(agents
        .into_iter()
        .filter(|agent| scope.contains(&agent.spec.target.directory))
        .filter(|agent| {
            agent
                .session
                .as_ref()
                .is_some_and(|session| !hosted.contains(&session.id()))
        })
        .collect())
}

/// The sessions [`close_worktree_sessions`] would close.
pub(in crate::host) fn worktree_sessions(
    host: &SharedHost,
    client_id: ClientId,
    path: &Path,
) -> Result<Vec<Session>, String> {
    let working = super::super::agent_execution::live_sessions(host)
        .into_iter()
        .filter(|live| live.holds_work())
        .map(|live| live.id)
        .collect::<HashSet<_>>();
    let scope = ProjectSessionScope::new(vec![path.to_owned()], Vec::new());
    let stopped = stopped_agents(host, client_id, &scope)?;
    let (chats, terminals, background) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        // A test run or a server outlives the turn that started it, but not
        // its session.
        let background = state
            .chats
            .iter()
            .filter(|(_, record)| {
                record
                    .handle()
                    .background_tasks()
                    .is_some_and(|tasks| tasks > 0)
            })
            .map(|(id, _)| *id)
            .collect::<HashSet<_>>();
        (
            chat::chat_list_inventory(&state),
            state.list(client_id),
            background,
        )
    };
    let mut sessions = BTreeMap::new();
    let chats = chats.into_iter().map(|chat| {
        let directory = chat.launch.recipe.working_directory;
        (chat.id, SessionKind::Chat, directory)
    });
    let terminals = terminals.into_iter().map(|terminal| {
        let session = terminal.session;
        let directory = session.launch.working_directory;
        (session.id, SessionKind::Terminal, directory)
    });
    for (id, kind, directory) in chats.chain(terminals) {
        if scope.contains(&directory) {
            // A chat's own terminal closes with it.
            sessions.entry(id).or_insert(Session {
                id,
                kind,
                working: working.contains(&id) || background.contains(&id),
            });
        }
    }
    for session in stopped.iter().filter_map(|agent| agent.session.as_ref()) {
        sessions.entry(session.id()).or_insert(Session {
            id: session.id(),
            kind: match session {
                HostedSession::Chat(_) => SessionKind::Chat,
                HostedSession::Terminal(_) => SessionKind::Terminal,
            },
            working: false,
        });
    }
    Ok(sessions.into_values().collect())
}

pub(super) fn close(
    host: &SharedHost,
    client_id: ClientId,
    request: SessionCloseScope,
    saved_windows: impl FnOnce() -> std::io::Result<Vec<PathBuf>>,
) -> Result<Reply, ProtocolError> {
    // Don't start another close on behalf of a request whose client is about
    // to time out. An already admitted teardown can still finish.
    let deadline =
        Instant::now() + crate::control::DEVICE_OPERATION_DEADLINE - Duration::from_secs(5);
    match request {
        SessionCloseScope::Project {
            repository,
            kind,
            roots,
            ownership,
            only_if_closed,
        } => {
            let closure = project_closure(
                host,
                client_id,
                &repository,
                kind,
                roots,
                ownership,
                saved_windows,
            )?;
            // Ensure the success reply can be sent before closing anything.
            if !postcard::experimental::serialized_size(&closure)
                .is_ok_and(|size| size < crate::terminal_ipc::MAX_FRAME_BYTES - 4096)
            {
                return Err(refusal(
                    "The device's project ownership is too large to return",
                ));
            }
            close_owned(host, client_id, Some(&closure), &closure.scope, || {
                check_close_open(host, deadline)?;
                if only_if_closed && project_is_open(host, &repository)? {
                    return Err(refusal(
                        "The project was reopened before session cleanup finished.",
                    ));
                }
                Ok(())
            })?;
            Ok(Reply::SessionsClosed(Some(closure)))
        }
        SessionCloseScope::Worktree { path } => {
            if !path.is_absolute() {
                return Err(refusal("The worktree path must be absolute"));
            }
            let scope = ProjectSessionScope::new(vec![path], Vec::new());
            close_owned(host, client_id, None, &scope, || {
                check_close_open(host, deadline)
            })?;
            Ok(Reply::SessionsClosed(None))
        }
    }
}

fn project_closure(
    host: &SharedHost,
    client_id: ClientId,
    repository: &Path,
    kind: ProjectKind,
    mut roots: Vec<PathBuf>,
    mut ownership: ProjectSessionOwnership,
    saved_windows: impl FnOnce() -> std::io::Result<Vec<PathBuf>>,
) -> Result<ProjectSessionClosure, ProtocolError> {
    let registry = workspace::writer(host)?;
    let projects = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .projects()
        .map_err(refusal)?;
    let git = RepositoryService::system("git");
    let cancellation = CancellationToken::default();
    let worktrees = |repository: &Path| {
        git.list_worktrees(repository, &cancellation)
            .map(|records| {
                records
                    .into_iter()
                    .map(|record| record.path)
                    .collect::<Vec<_>>()
            })
            .map_err(|error| error.to_string())
    };
    // A removed or missing checkout still has sessions at its saved paths.
    if kind == ProjectKind::Git
        && let Ok(current) = worktrees(repository)
    {
        roots.extend(current);
        roots.sort();
        roots.dedup();
    }
    let mut scope =
        shared_project_session_scope(&roots, repository, &projects, worktrees).map_err(refusal)?;
    add_saved_owners(&mut ownership, repository, saved_windows(), |id| {
        registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .channel_was_deleted(id)
    })
    .map_err(refusal)?;
    let running = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        chat::chat_list_inventory(&state)
            .into_iter()
            .map(|chat| chat.launch.recipe.working_directory)
            .chain(
                state
                    .list(client_id)
                    .into_iter()
                    .map(|terminal| terminal.session.launch.working_directory),
            )
            .collect::<Vec<_>>()
    };
    scope.protect_worktrees_of_missing(
        running
            .iter()
            .chain(ownership.directories.values().flatten())
            .map(PathBuf::as_path),
    );
    Ok(ProjectSessionClosure { scope, ownership })
}

fn close_owned(
    host: &SharedHost,
    client_id: ClientId,
    project: Option<&ProjectSessionClosure>,
    scope: &ProjectSessionScope,
    check: impl Fn() -> Result<(), ProtocolError>,
) -> Result<(), ProtocolError> {
    let owns = |id, directory: &Path| match project {
        Some(closure) => closure.ownership.contains(id, directory, scope),
        None => scope.contains(directory),
    };
    check()?;
    let gate = super::control_gate(host);
    let capture = |state: &HostState, session: crate::chat::Session| {
        let target = match state.chats.get(&session.id) {
            Some(record) if record.handle().is_close_only() => {
                ChatTarget::CleanupAttachment(record.execution_instance())
            }
            Some(record) => ChatTarget::Hosted(
                chat::CloseTarget::for_execution(state, record, &session).map(Box::new),
            ),
            None => ChatTarget::Starting,
        };
        (session, target)
    };
    let sessions = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        chat::chat_list_inventory(&state)
            .into_iter()
            .map(|session| capture(&state, session))
            .collect::<Vec<_>>()
    };
    for (mut session, mut target) in sessions {
        if !owns(session.id, &session.launch.recipe.working_directory)
            || project.is_some()
                && session
                    .terminal
                    .as_ref()
                    .is_some_and(|terminal| !owns(terminal.id, &terminal.launch.working_directory))
        {
            continue;
        }
        // One that is on its way to another account, or got there while the
        // others closed, closes where it arrives. The move needs the control
        // gate to get there.
        if let Some(moving) = continuation::closed(host, session.id)
            && let Some(arrived) = moving.settled().map_err(refusal)?
        {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            (session, target) = capture(&state, arrived);
        }
        let _shared = gate.shared();
        check()?;
        let target = match target {
            ChatTarget::Hosted(target) => *target?,
            ChatTarget::CleanupAttachment(instance) => {
                let still_exact = host
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .chats
                    .get(&session.id)
                    .is_some_and(|record| record.execution_instance() == instance);
                if !still_exact {
                    return Err(refusal(
                        "The conversation changed before it could be closed. Retry.",
                    ));
                }
                let target = chat::CloseTarget::recover_for_close(host, &session, instance)?;
                check()?;
                target
            }
            ChatTarget::Starting => {
                // A pending actor can outlive its starting window. Its absence
                // from the hosted records is no confirmation that it stopped.
                let state = host.lock().unwrap_or_else(|p| p.into_inner());
                if state.chat_spawning.contains_key(&session.id)
                    || state.chats.contains_key(&session.id)
                {
                    return Err(refusal(
                        "A conversation is still starting. Retry once it finishes.",
                    ));
                }
                continue;
            }
        };
        match chat::close_for_good(host, target) {
            Err(error)
                if host
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .chats
                    .contains_key(&session.id) =>
            {
                return Err(error);
            }
            // A conversation closed with its project takes its schedule and
            // lines with it.
            _ => continuation::closed_for_good(host, session.id),
        }
    }
    // Closing native actors can retire their PTYs. Inventory them after the
    // actor sweep and fence each terminal close to the observed worker.
    let terminals = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        state
            .list(client_id)
            .into_iter()
            .map(|terminal| {
                let session = terminal.session;
                let basis = state.terminal_removal_basis(&session);
                let paired = state
                    .chats
                    .get(&session.id)
                    .map(|record| record.current_session());
                (session, basis, paired)
            })
            .collect::<Vec<_>>()
    };
    for (session, basis, paired) in terminals {
        if !owns(session.id, &session.launch.working_directory) {
            continue;
        }
        if project.is_some()
            && paired.is_some_and(|chat| !owns(chat.id, &chat.launch.recipe.working_directory))
        {
            continue;
        }
        let shared = gate.shared();
        check()?;
        let basis = basis?;
        if matches!(
            basis,
            crate::workspace_model::views::TerminalRemovalBasis::Absent { .. }
        ) {
            continue;
        }
        let request = ClientRequest::CloseTerminalSource {
            completed_only: matches!(
                session.continuity,
                TerminalContinuity::Exited { .. }
                    | TerminalContinuity::RelaunchAvailable {
                        last_exit: Some(_),
                        ..
                    }
            ),
            allow_active: true,
            capture: None,
            session: session.clone(),
            basis,
        };
        let result = super::process_admitted_request(
            host,
            client_id,
            request,
            Some(shared),
            true,
            None,
            None,
        );
        let error = match result {
            Ok((
                ServerResponse::TerminalCloseChecked {
                    outcome: TerminalCloseResult::Closed,
                    ..
                },
                _,
                _,
            )) => continue,
            Ok(_) => refusal("The device could not confirm that a terminal stopped"),
            Err(error) => error,
        };
        if host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .terminals
            .contains_key(&session.id)
        {
            return Err(error);
        }
    }
    Ok(())
}

fn project_is_open(host: &SharedHost, repository: &Path) -> Result<bool, ProtocolError> {
    workspace::writer(host)?
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .project_is_open(repository)
        .map_err(refusal)
}

fn check_close_open(host: &SharedHost, deadline: Instant) -> Result<(), ProtocolError> {
    if Instant::now() >= deadline {
        return Err(refusal(
            "Closing the sessions took too long. Retry to close the remaining sessions.",
        ));
    }
    super::ensure_control_open(host)?;
    super::ensure_terminal_close_open(host)
}

fn refusal(message: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
}
