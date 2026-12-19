//! Reproduce a delayed Close against a replacement in a native-evidence fixture.
//! The ordinary daemon and UI run; only the competing window is scripted.
//! Usage: shared-removal-fixture PROTOCOL MODE
use cagents::{
    model::{
        CardId, CardKind, ChannelId, HostSessionProof, LaunchRecipe, ProjectId, RepositoryView,
        TerminalContinuity, TerminalId, TerminalSession,
    },
    terminal_ipc::{
        ClientEnvelope, ClientRequest, ProtocolError, ProtocolErrorCode, ServerEnvelope,
        ServerMessage, ServerResponse, TerminalCloseResult, TerminalDescriptor,
        TerminalSpawnOptions, daemon_socket_path, read_frame, write_frame,
    },
    workspace_model::{
        ModelEdit, WorkspaceModel,
        views::{Change, Pane, REMOVAL_SOURCE_CONFLICT, Scope},
    },
};
use std::{
    error::Error,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

cagents::stamp_version!();
type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Debug)]
struct RemoteError(ProtocolError);
impl std::fmt::Display for RemoteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}: {}", self.0.code, self.0.message)
    }
}
impl Error for RemoteError {}

fn fixture_socket(fixture: &Path, home: &Path, runtime: &Path, socket: &Path) -> Result<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let fixture = fixture.canonicalize()?;
    let expected_runtime = fixture.parent().ok_or("missing fixture task")?.join("rt");
    if std::fs::symlink_metadata(&expected_runtime)?
        .file_type()
        .is_symlink()
    {
        return Err("fixture runtime must not be a symlink".into());
    }
    let runtime = runtime.canonicalize()?;
    let home = home.canonicalize()?;
    if runtime != expected_runtime.canonicalize()?
        || home != fixture.join("home").canonicalize()?
        || !home.starts_with(&fixture)
    {
        return Err("fixture HOME and runtime must belong to the same evidence task".into());
    }
    // SAFETY: geteuid takes no arguments and returns this process's effective UID.
    let uid = unsafe { libc::geteuid() };
    for directory in [&fixture, &runtime] {
        let metadata = std::fs::metadata(directory)?;
        if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
            return Err("fixture requires private owned fixture/runtime directories".into());
        }
    }
    let socket = socket.canonicalize()?;
    if !socket.starts_with(&runtime) {
        return Err("socket escaped the fixture runtime".into());
    }
    Ok(socket)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
        os::unix::net::UnixListener,
    };

    #[test]
    fn fixture_refuses_other_runtime_and_socket_escapes() {
        let task = tempfile::tempdir().unwrap();
        let fixture = task.path().join("fixture");
        let home = fixture.join("home");
        let runtime = task.path().join("rt");
        let other = task.path().join("other-runtime");
        for directory in [&home, &runtime, &other] {
            fs::create_dir_all(directory).unwrap();
        }
        for directory in [&fixture, &runtime, &other] {
            fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let socket = runtime.join("fixture.sock");
        let _listener = UnixListener::bind(&socket).unwrap();
        assert_eq!(
            fixture_socket(&fixture, &home, &runtime, &socket).unwrap(),
            socket.canonicalize().unwrap()
        );
        let foreign_socket = other.join("foreign.sock");
        let _other_listener = UnixListener::bind(&foreign_socket).unwrap();
        assert!(fixture_socket(&fixture, &home, &other, &foreign_socket).is_err());
        let escaped = runtime.join("escaped.sock");
        symlink(&foreign_socket, &escaped).unwrap();
        assert!(fixture_socket(&fixture, &home, &runtime, &escaped).is_err());
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(fixture_socket(&fixture, &home, &runtime, &socket).is_err());
    }
}

struct Peer {
    stream: UnixStream,
    version: u16,
    proof: Option<HostSessionProof>,
    next: u64,
}
impl Peer {
    fn request(&mut self, request: ClientRequest) -> Result<ServerResponse> {
        self.next += 1;
        write_frame(
            &mut self.stream,
            &ClientEnvelope {
                version: self.version,
                request_id: self.next,
                proof: self.proof.clone(),
                request,
            },
        )?;
        loop {
            let response: ServerEnvelope =
                read_frame(&mut self.stream)?.ok_or("fixture daemon disconnected")?;
            if response.version != self.version
                || self
                    .proof
                    .as_ref()
                    .is_some_and(|proof| proof != &response.proof)
            {
                return Err("fixture daemon identity changed".into());
            }
            if response.request_id != Some(self.next) {
                continue;
            }
            return match response.message {
                ServerMessage::Response { response } => Ok(response),
                ServerMessage::Error(error) => Err(Box::new(RemoteError(error))),
                _ => Err("unexpected fixture response".into()),
            };
        }
    }
    fn model(&mut self) -> Result<WorkspaceModel> {
        match self.request(ClientRequest::ReadWorkspaceModel)? {
            ServerResponse::WorkspaceModel { model } => Ok(model),
            _ => Err("expected fixture model".into()),
        }
    }
    fn edit(&mut self, edit: ModelEdit) -> Result<WorkspaceModel> {
        match self.request(ClientRequest::EditWorkspaceModel { edit })? {
            ServerResponse::WorkspaceModel { model } => Ok(model),
            _ => Err("expected fixture edit receipt".into()),
        }
    }
    fn change(&mut self, scope: &Scope, change: Change) -> Result<WorkspaceModel> {
        let operation = uuid::Uuid::new_v4();
        for _ in 0..8 {
            let model = self.model()?;
            let revision = model
                .views
                .iter()
                .find(|view| &view.scope == scope)
                .ok_or("missing fixture view")?
                .revision;
            let result = self.edit(ModelEdit::ChangeView {
                scope: scope.clone(),
                expected_revision: revision,
                operation,
                change: change.clone(),
            });
            if result
                .as_ref()
                .err()
                .and_then(|error| error.downcast_ref::<RemoteError>())
                .is_some_and(|error| error.0.code == ProtocolErrorCode::ViewConflict)
            {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            return result;
        }
        Err("fixture view revision did not settle".into())
    }
    fn ended(&mut self, id: TerminalId) -> Result<TerminalDescriptor> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let ServerResponse::Listed { terminals } = self.request(ClientRequest::List)? else {
                return Err("expected fixture terminal list".into());
            };
            if let Some(terminal) = terminals.into_iter().find(|terminal| {
                terminal.session.id == id
                    && matches!(
                        terminal.session.continuity,
                        TerminalContinuity::Exited { .. }
                            | TerminalContinuity::RelaunchAvailable {
                                last_exit: Some(_),
                                ..
                            }
                    )
            }) {
                return Ok(terminal);
            }
            if Instant::now() >= deadline {
                return Err("fixture shell did not finish".into());
            }
            std::thread::sleep(Duration::from_millis(30));
        }
    }
}

fn session(directory: PathBuf, text: &str) -> TerminalSession {
    let launch = LaunchRecipe {
        program: "/bin/sh".into(),
        arguments: vec!["-c".into(), format!("printf '%s\\n' '{text}'")],
        working_directory: directory,
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    TerminalSession {
        id: TerminalId::new(),
        launch: launch.clone(),
        transcript_path: None,
        resume_hint: None,
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe: launch,
            last_exit: None,
        },
    }
}

fn live_session(directory: PathBuf) -> TerminalSession {
    let mut source = session(directory, "Close race worker is running");
    source.launch.arguments[1].push_str("; sleep 600");
    source.continuity = TerminalContinuity::RelaunchAvailable {
        recipe: source.launch.clone(),
        last_exit: None,
    };
    source
}

#[derive(serde::Serialize, serde::Deserialize)]
struct LiveScene {
    scope: Scope,
    pane: Pane,
    replaced: bool,
}

fn replace_live(peer: &mut Peer, fixture: &Path, repository: &Path) -> Result<()> {
    let path = fixture.join("live-close-scene.json");
    let metadata = std::fs::symlink_metadata(&path)?;
    if !metadata.file_type().is_file() {
        return Err("live fixture scene must be a regular private file".into());
    }
    let mut scene: LiveScene = serde_json::from_slice(&std::fs::read(&path)?)?;
    if scene.replaced {
        return Err("live fixture replacement was already delivered".into());
    }
    let CardKind::Terminal(source) = &scene.pane.kind else {
        return Err("live fixture scene is not a terminal".into());
    };
    if source.launch != live_session(fixture.join("project")).launch {
        return Err("live fixture launch escaped the scripted shell scene".into());
    }
    let model = peer.model()?;
    let Scope::Channel(channel) = scene.scope else {
        return Err("live fixture requires its channel".into());
    };
    if model
        .channel(channel)
        .is_none_or(|channel| channel.repository != repository)
    {
        return Err("live fixture channel belongs to another project".into());
    }
    let current = model
        .views
        .iter()
        .find(|view| view.scope == scene.scope)
        .and_then(|view| view.panes.iter().find(|pane| pane.id == scene.pane.id))
        .ok_or("live fixture original pane disappeared")?
        .clone();
    if !cagents::workspace_model::views::same_removal_source(&scene.pane, &current) {
        return Err("live fixture original source changed before replacement".into());
    }
    peer.request(ClientRequest::Attach {
        terminal_id: source.id,
        after_generation: 0,
        after_event_sequence: 0,
    })?;
    peer.request(ClientRequest::ShutdownTerminal {
        terminal_id: source.id,
    })?;
    let current = peer
        .model()?
        .views
        .into_iter()
        .find(|view| view.scope == scene.scope)
        .and_then(|view| view.panes.into_iter().find(|pane| pane.id == scene.pane.id))
        .ok_or("live fixture pane disappeared during original cleanup")?;
    if !cagents::workspace_model::views::same_removal_source(&scene.pane, &current) {
        return Err("live fixture source changed during original cleanup".into());
    }
    let mut replacement = current.clone();
    let mut session = source.clone();
    session.continuity = TerminalContinuity::RelaunchAvailable {
        recipe: session.launch.clone(),
        last_exit: None,
    };
    replacement.kind = CardKind::Terminal(session);
    replacement.title = "Replacement terminal".into();
    replacement.user_title = Some(replacement.title.clone());
    replacement.pending_terminal_start = true;
    peer.change(
        &scene.scope,
        Change::Update {
            before: current,
            pane: replacement,
        },
    )?;
    peer.request(ClientRequest::CompletePendingTerminal {
        pane: scene.pane.id,
        terminal_id: source.id,
        options: TerminalSpawnOptions::default(),
    })?;
    scene.replaced = true;
    std::fs::write(path, serde_json::to_vec(&scene)?)?;
    println!("Native Close fixture replaced the worker under the same terminal ID and recipe");
    Ok(())
}

fn main() -> Result<()> {
    let fixture = PathBuf::from(
        std::env::var_os("CAGENTS_EVIDENCE_FIXTURE").ok_or("requires native-evidence fixture")?,
    );
    if std::env::var_os("CAGENTS_AGENT_AUTHORITY").is_some()
        || std::env::var_os("HOME").map(PathBuf::from) != Some(fixture.join("home"))
    {
        return Err("requires the private native-evidence user environment".into());
    }
    let mut args = std::env::args().skip(1);
    let version = args.next().ok_or("missing protocol")?.parse()?;
    let mode = args.next().ok_or("missing fixture mode")?;
    let conditional = match mode.as_str() {
        "conditional" => true,
        "unconditional" | "prepare-live" | "replace-live" | "prepare-completed" => false,
        _ => {
            return Err("expected conditional, unconditional, prepare-live, replace-live or prepare-completed".into());
        }
    };
    if args.next().is_some() {
        return Err("unexpected fixture arguments".into());
    }
    let runtime =
        PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").ok_or("missing fixture runtime")?);
    let socket = fixture_socket(
        &fixture,
        &fixture.join("home"),
        &runtime,
        &daemon_socket_path()?,
    )?;
    let stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(Duration::from_secs(20)))?;
    stream.set_write_timeout(Some(Duration::from_secs(20)))?;
    let mut peer = Peer {
        stream,
        version,
        proof: None,
        next: 0,
    };
    let ServerResponse::Connected { proof, .. } = peer.request(ClientRequest::Connect {
        expected_host: None,
        resume: vec![],
    })?
    else {
        return Err("expected fixture handshake".into());
    };
    if !proof.is_complete() {
        return Err("fixture daemon proof is incomplete".into());
    }
    peer.proof = Some(proof);
    let model = peer.model()?;
    let fixture_project = fixture.join("project").canonicalize()?;
    let project = model
        .projects
        .iter()
        .find(|project| project.repository.starts_with(&fixture_project))
        .ok_or("open the fixture project first")?;
    let repository = project.repository.clone();
    if mode == "replace-live" {
        return replace_live(&mut peer, &fixture, &repository);
    }
    if mode == "prepare-live" && fixture.join("live-close-scene.json").exists() {
        return Err("live fixture scene already exists".into());
    }
    // Restoration starts with an outcome, not a briefly exposed live pane.
    // Finish and release this fixture shell before admitting its saved view.
    let restored = if mode == "prepare-completed" {
        let source = session(fixture.join("project"), "Completed fixture worker");
        peer.request(ClientRequest::Spawn {
            session: source.clone(),
            options: TerminalSpawnOptions::default(),
        })?;
        let ended = peer.ended(source.id)?;
        match peer.request(ClientRequest::ReleaseCompletedTerminal {
            session: ended.session.clone(),
            allow_active: false,
        })? {
            ServerResponse::TerminalCloseChecked {
                outcome: TerminalCloseResult::Closed,
                ..
            } => Some(ended.session),
            _ => return Err("completed fixture output was not released".into()),
        }
    } else {
        None
    };
    let channel = ChannelId::new();
    peer.edit(ModelEdit::CreateChannel {
        id: channel,
        repository: repository.clone(),
        title: if mode == "prepare-live" {
            "Native Close race"
        } else {
            "Shared Close race"
        }
        .into(),
        title_source: cagents::model::ChannelTitleSource::Manual,
        checkout: None,
    })?;
    let scope = Scope::Channel(channel);
    let anchor = Pane {
        id: CardId::new(),
        title: "Reference pane".into(),
        user_title: Some("Reference pane".into()),
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 0.5,
        scope: None,
        kind: CardKind::Repository(RepositoryView {
            project: ProjectId::from_uuid(uuid::Uuid::nil()),
            repository: repository.clone(),
            worktree: fixture.join("project"),
            selected_file: None,
            reveal: None,
        }),
    };
    let original = if let Some(saved) = &restored {
        saved.clone()
    } else if mode == "prepare-live" {
        live_session(fixture.join("project"))
    } else {
        session(fixture.join("project"), "Original worker")
    };
    let card = CardId::new();
    let victim = Pane {
        id: card,
        title: "Original terminal".into(),
        user_title: Some("Original terminal".into()),
        agent_title: None,
        pending_terminal_start: restored.is_none(),
        width_fraction: 0.5,
        scope: None,
        kind: CardKind::Terminal(original.clone()),
    };
    peer.edit(ModelEdit::SeedView {
        scope: scope.clone(),
        panes: vec![anchor, victim],
        closed: vec![],
    })?;
    if restored.is_some() {
        let placed = peer.model()?.views.into_iter().any(|view| {
            view.scope == scope
                && view.panes.iter().any(|pane| {
                    pane.id == card && pane.kind == CardKind::Terminal(original.clone())
                })
        });
        if !placed {
            return Err(
                "Completed fixture pane was not placed; prepare it while the UI is stopped".into(),
            );
        }
        println!(
            "Completed Close fixture ready: its saved pane has no resident worker or final screen"
        );
        return Ok(());
    }
    peer.request(ClientRequest::CompletePendingTerminal {
        pane: card,
        terminal_id: original.id,
        options: TerminalSpawnOptions::default(),
    })?;
    if mode == "prepare-live" {
        use std::{io::Write, os::unix::fs::OpenOptionsExt};
        let pane = peer
            .model()?
            .views
            .into_iter()
            .find(|view| view.scope == scope)
            .and_then(|view| view.panes.into_iter().find(|pane| pane.id == card))
            .ok_or("missing live fixture pane")?;
        let scene = LiveScene {
            scope,
            pane,
            replaced: false,
        };
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(fixture.join("live-close-scene.json"))?;
        file.write_all(&serde_json::to_vec(&scene)?)?;
        println!(
            "Native Close fixture ready: open its original terminal's real Close confirmation"
        );
        return Ok(());
    }
    let ended = peer.ended(original.id)?;
    let model = peer.model()?;
    let before = model
        .views
        .iter()
        .find(|view| view.scope == scope)
        .and_then(|view| view.panes.iter().find(|pane| pane.id == card))
        .ok_or("missing original fixture pane")?
        .clone();
    let capture = cagents::workspace_model::views::CapturedTerminalSource {
        registry: model.identity,
        repository: repository.clone(),
        scope: scope.clone(),
        view_revision: model
            .views
            .iter()
            .find(|v| v.scope == scope)
            .unwrap()
            .revision,
        model_sequence: model.sequence,
        before: Box::new(before.clone()),
    };
    let terminal = if conditional {
        let ServerResponse::TerminalRemovalBasis(basis) =
            peer.request(ClientRequest::ReadTerminalRemovalBasis {
                source: ended.session.clone(),
            })?
        else {
            return Err("expected worker receipt".into());
        };
        Some(basis)
    } else {
        None
    };
    match peer.request(ClientRequest::ReleaseCompletedTerminal {
        session: ended.session,
        allow_active: false,
    })? {
        ServerResponse::TerminalCloseChecked {
            outcome: TerminalCloseResult::Closed,
            ..
        } => {}
        _ => return Err("original fixture worker was not released".into()),
    }
    let replacement = session(
        fixture.join("project"),
        "Replacement worker must survive delayed Close",
    );
    let current = peer
        .model()?
        .views
        .into_iter()
        .find(|view| view.scope == scope)
        .and_then(|view| view.panes.into_iter().find(|pane| pane.id == card))
        .ok_or("missing fixture pane before replacement")?;
    let mut next = current.clone();
    next.kind = CardKind::Terminal(replacement.clone());
    next.title = "Replacement terminal".into();
    next.user_title = Some(next.title.clone());
    next.pending_terminal_start = true;
    peer.change(
        &scope,
        Change::Update {
            before: current,
            pane: next,
        },
    )?;
    peer.request(ClientRequest::CompletePendingTerminal {
        pane: card,
        terminal_id: replacement.id,
        options: TerminalSpawnOptions::default(),
    })?;
    peer.ended(replacement.id)?;
    let removal = if conditional {
        Change::RemoveSource {
            registry: model.identity,
            repository,
            before,
            terminal,
            capture: Some(capture),
        }
    } else {
        Change::Remove { id: card }
    };
    let result = peer.change(&scope, removal);
    if conditional {
        let error = result
            .err()
            .ok_or("delayed source removal unexpectedly succeeded")?;
        if !error.downcast_ref::<RemoteError>().is_some_and(|error| {
            error.0.code == ProtocolErrorCode::InvalidRequest
                && error.0.message == REMOVAL_SOURCE_CONFLICT
        }) {
            return Err(error);
        }
    } else {
        result?;
    }
    let model = peer.model()?;
    let kept = model
        .views
        .iter()
        .filter(|view| view.scope == scope)
        .flat_map(|view| &view.panes)
        .any(|pane| {
            pane.id == card
                && matches!(&pane.kind, CardKind::Terminal(session) if session.id == replacement.id)
        });
    if kept != conditional {
        return Err("replacement membership did not match the removal result".into());
    }
    println!(
        "Fixture replacement {} after delayed Close",
        if kept { "preserved" } else { "removed" }
    );
    Ok(())
}
