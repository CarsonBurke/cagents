//! An agent opens a file of its channel's worktree in an editor pane beside
//! its own, at a line, where it could rename the channel. Without a pane in
//! one, its lineage or its working directory says which channel that is.
use super::*;
use crate::{
    host::client::process_request,
    model::{
        CardId, CardKind, ChannelId, ChannelTitleSource, LaunchRecipe, RepositoryView,
        TerminalContinuity, TerminalId, TerminalSession,
    },
    terminal_ipc::{ProtocolError, ProtocolErrorCode, TerminalSpawnOptions},
    workspace_model::{
        FileOpen, FileOpened, WorkspaceModel,
        views::{Pane, Scope},
    },
};
use std::path::Path;

fn pane(kind: CardKind) -> Pane {
    Pane {
        id: CardId::new(),
        title: "pane".into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 0.5,
        kind,
        scope: None,
    }
}

fn editor(pane: &Pane) -> &RepositoryView {
    match &pane.kind {
        CardKind::Repository(view) => view,
        kind => panic!("not an editor pane: {kind:?}"),
    }
}

#[test]
fn agents_open_files_of_their_channel_beside_their_own_pane() {
    if isolated("host::agent_execution::tests::file_opens::agents_open_files_of_their_channel_beside_their_own_pane").is_some() {
        return;
    }
    let (host, _, path) = fixture();
    let root = path.parent().unwrap().to_owned();
    let project = root.join("project");
    std::fs::create_dir_all(project.join("src")).unwrap();
    std::fs::write(project.join("src/lib.rs"), "fn lib() {}\n".repeat(40)).unwrap();
    std::fs::write(project.join("src/main.rs"), "fn main() {}\n".repeat(10)).unwrap();
    std::fs::write(project.join("empty.rs"), "").unwrap();
    std::fs::write(root.join("secret.txt"), "outside\n").unwrap();
    std::os::unix::fs::symlink(root.join("secret.txt"), project.join("escape.txt")).unwrap();
    // The project, as a link elsewhere names it.
    std::os::unix::fs::symlink(&project, root.join("alias")).unwrap();
    let terminal = |program, arguments| {
        let recipe = LaunchRecipe {
            unset_environment: Default::default(),
            program,
            arguments,
            working_directory: project.clone(),
            environment: Default::default(),
        };
        TerminalSession {
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            id: TerminalId::new(),
            launch: recipe.clone(),
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe,
                last_exit: None,
            },
        }
    };
    const USER: u64 = 1;
    const AGENT: u64 = 2;
    const LIMITED: u64 = 3;
    for client in [USER, AGENT, LIMITED] {
        host.lock().unwrap().register_client(client);
    }
    let request_as = |client: u64, request: ClientRequest| {
        process_request(&host, client, request).map(|(response, _, _)| response)
    };
    let spawn_as = |client: u64, session: TerminalSession| match request_as(
        client,
        ClientRequest::Spawn {
            session,
            options: TerminalSpawnOptions::default(),
        },
    )
    .unwrap()
    {
        ServerResponse::Spawned { terminal } => terminal.session,
        response => panic!("unexpected spawn reply {response:?}"),
    };
    let authenticate = |client: u64, session: TerminalId| {
        let authority = registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .retained_agent_authority(session)
            .unwrap();
        request_as(client, ClientRequest::Authenticate { authority }).unwrap();
    };
    let edit_as = |client: u64, edit: ModelEdit| {
        request_as(client, ClientRequest::EditWorkspaceModel { edit })
    };
    let model = || -> WorkspaceModel {
        match request_as(USER, ClientRequest::ReadWorkspaceModel).unwrap() {
            ServerResponse::WorkspaceModel { model } => model,
            response => panic!("unexpected read reply {response:?}"),
        }
    };
    let strip = |channel: ChannelId| -> Vec<CardId> {
        model()
            .views
            .into_iter()
            .find(|view| view.scope == Scope::Channel(channel))
            .map(|view| view.panes.iter().map(|pane| pane.id).collect())
            .unwrap_or_default()
    };
    let open_as = |client: u64, path: &Path, line: Option<u32>, channel: Option<ChannelId>| {
        request_as(
            client,
            ClientRequest::OpenFile(FileOpen {
                path: path.to_owned(),
                line,
                channel,
            }),
        )
        .map(|response| match response {
            ServerResponse::FileOpened(opened) => *opened,
            response => panic!("unexpected open reply {response:?}"),
        })
    };
    let refused = |result: Result<FileOpened, ProtocolError>, code| {
        let error = result.unwrap_err();
        assert_eq!(error.code, code, "{}", error.message);
        error.message
    };

    // An agent with Full approvals, and a shell whose approvals are limited.
    let agent = spawn_as(
        USER,
        terminal(
            root.join("bin/claude").to_string_lossy().into_owned(),
            vec!["--dangerously-skip-permissions".into()],
        ),
    );
    let limited = spawn_as(
        USER,
        terminal("/bin/sh".into(), vec!["-c".into(), "cat".into()]),
    );
    authenticate(AGENT, agent.id);
    authenticate(LIMITED, limited.id);
    let (home, other) = (ChannelId::new(), ChannelId::new());
    for (id, title) in [(home, ""), (other, "Other")] {
        edit_as(
            USER,
            ModelEdit::CreateChannel {
                id,
                repository: project.clone(),
                title: title.into(),
                title_source: ChannelTitleSource::Prompt,
                checkout: None,
            },
        )
        .unwrap();
    }
    let own = pane(CardKind::Terminal(agent.clone()));
    let limiteds = pane(CardKind::Terminal(limited.clone()));
    edit_as(
        USER,
        ModelEdit::SeedView {
            scope: Scope::Channel(home),
            panes: vec![own.clone(), limiteds.clone()],
            closed: vec![],
        },
    )
    .unwrap();
    let sequence = model().sequence;

    // The file opens right of the agent's pane, at the line, as the file
    // the channel's worktree names it.
    let lib = open_as(AGENT, &project.join("src/lib.rs"), Some(12), None).unwrap();
    assert!(lib.opened);
    assert_eq!(lib.channel.id, home);
    assert_eq!(lib.path, Path::new("src/lib.rs"));
    assert!(lib.sequence > sequence);
    assert_eq!(lib.pane.title, "lib.rs");
    let view = editor(&lib.pane);
    assert_eq!(view.repository, project);
    assert_eq!(view.worktree, project);
    assert_eq!(view.selected_file.as_deref(), Some(Path::new("src/lib.rs")));
    let first = view.reveal.expect("the line it was asked to show");
    assert_eq!(first.line, 12);
    assert_eq!(strip(home), [own.id, lib.pane.id, limiteds.id]);

    // The next one opens after it, so they read left to right, and a path
    // through `..` reads as the file it names.
    let main = open_as(AGENT, &project.join("src/../src/main.rs"), None, None).unwrap();
    assert!(main.opened);
    assert_eq!(editor(&main.pane).reveal, None);
    assert_eq!(
        strip(home),
        [own.id, lib.pane.id, main.pane.id, limiteds.id]
    );

    // A file already open shows the line there instead of opening again,
    // even when asked for the same line again.
    let again = open_as(AGENT, &project.join("src/lib.rs"), Some(12), None).unwrap();
    assert!(!again.opened);
    assert_eq!(again.pane.id, lib.pane.id);
    let second = editor(&again.pane).reveal.unwrap();
    assert_eq!(second.line, 12);
    assert_ne!(second.request, first.request);
    let moved = open_as(AGENT, &project.join("src/lib.rs"), Some(40), None).unwrap();
    assert_eq!(editor(&moved.pane).reveal.unwrap().line, 40);
    // Without a line nothing changes.
    let before = model().sequence;
    let unchanged = open_as(AGENT, &project.join("src/lib.rs"), None, None).unwrap();
    assert!(!unchanged.opened);
    assert_eq!(unchanged.pane, moved.pane);
    assert_eq!(model().sequence, before);
    assert_eq!(strip(home).len(), 4);

    // Only files of the channel's project, by their real path. Outside it
    // the refusal says nothing of what is there.
    let outside = "isn't a file of this channel's project";
    for (path, expected) in [
        (root.join("secret.txt"), outside),
        (root.join("missing.txt"), outside),
        (project.join("escape.txt"), outside),
        (project.join("src/../../secret.txt"), outside),
        (project.join("src"), "is a folder"),
        (project.join("src/missing.rs"), "There is no file at"),
        (root.join("alias/src/missing.rs"), "There is no file at"),
        ("src/lib.rs".into(), "absolute path"),
    ] {
        let message = refused(
            open_as(AGENT, &path, Some(1), None),
            ProtocolErrorCode::InvalidRequest,
        );
        assert!(message.contains(expected), "{path:?}: {message}");
        // Nor where a link leads.
        if path.ends_with("escape.txt") {
            assert!(!message.contains("secret"), "{message}");
        }
    }
    let message = refused(
        open_as(AGENT, &project.join("src/lib.rs"), Some(0), None),
        ProtocolErrorCode::InvalidRequest,
    );
    assert!(message.contains("lines count from 1"), "{message}");
    let message = refused(
        open_as(AGENT, &project.join("src/lib.rs"), Some(41), None),
        ProtocolErrorCode::InvalidRequest,
    );
    assert!(message.contains("which has 40 lines"), "{message}");
    let message = refused(
        open_as(AGENT, &project.join("empty.rs"), Some(1), None),
        ProtocolErrorCode::InvalidRequest,
    );
    assert!(message.contains("is empty"), "{message}");
    // Outside-project paths never reveal their line count even with a large line.
    let message = refused(
        open_as(AGENT, &project.join("escape.txt"), Some(999), None),
        ProtocolErrorCode::InvalidRequest,
    );
    assert!(message.contains(outside), "{message}");
    assert!(!message.contains("line"), "{message}");
    assert_eq!(strip(home).len(), 4);

    // Limited approvals open files only in a channel showing a pane the
    // session controls.
    let opened = open_as(LIMITED, &project.join("README.md"), None, None);
    refused(opened, ProtocolErrorCode::InvalidRequest);
    std::fs::write(project.join("README.md"), "# Project\n").unwrap();
    let message = refused(
        open_as(LIMITED, &project.join("README.md"), Some(2), None),
        ProtocolErrorCode::InvalidRequest,
    );
    assert!(message.contains("which has 1 line"), "{message}");
    let readme = open_as(LIMITED, &project.join("README.md"), Some(1), None).unwrap();
    assert_eq!(*strip(home).last().unwrap(), readme.pane.id);
    let message = refused(
        open_as(LIMITED, &project.join("README.md"), Some(999), Some(other)),
        ProtocolErrorCode::PermissionDenied,
    );
    assert!(message.contains("can't open files in it"), "{message}");
    assert!(strip(other).is_empty());

    // Full approvals open a file in any channel, at the end of its strip,
    // even one no window has shown yet.
    let elsewhere = open_as(AGENT, &project.join("src/lib.rs"), Some(3), Some(other)).unwrap();
    assert!(elsewhere.opened, "a file opens in each channel once");
    assert_eq!(elsewhere.channel.id, other);
    assert_eq!(strip(other), [elsewhere.pane.id]);

    // The person's connection names the channel.
    let message = refused(
        open_as(USER, &project.join("src/main.rs"), None, None),
        ProtocolErrorCode::InvalidRequest,
    );
    assert!(message.contains("--channel"), "{message}");
    let opened = open_as(USER, &project.join("src/main.rs"), Some(2), Some(other)).unwrap();
    assert!(opened.opened);
    assert_eq!(strip(other), [elsewhere.pane.id, opened.pane.id]);
    let message = refused(
        open_as(
            USER,
            &project.join("src/main.rs"),
            None,
            Some(ChannelId::new()),
        ),
        ProtocolErrorCode::InvalidRequest,
    );
    assert!(message.contains("No open channel"), "{message}");

    // In a Git project, a file of a linked worktree, such as an agent's own,
    // opens in that worktree rather than the main checkout.
    let checkout = crate::workspace_model::CheckoutFixture::new();
    std::fs::write(checkout.main.join("main.rs"), "fn main() {}\n").unwrap();
    std::fs::write(checkout.linked.join("feature.rs"), "fn feature() {}\n").unwrap();
    edit_as(
        USER,
        ModelEdit::OpenProject {
            repository: checkout.repository.clone(),
            name: "Git".into(),
            kind: crate::model::ProjectKind::Git,
        },
    )
    .unwrap();
    let git = ChannelId::new();
    edit_as(
        USER,
        ModelEdit::CreateChannel {
            id: git,
            repository: checkout.repository.clone(),
            title: "Git".into(),
            title_source: ChannelTitleSource::Prompt,
            checkout: None,
        },
    )
    .unwrap();
    for (path, worktree, relative) in [
        (
            checkout.linked.join("feature.rs"),
            &checkout.linked,
            "feature.rs",
        ),
        (checkout.main.join("main.rs"), &checkout.main, "main.rs"),
    ] {
        let opened = open_as(AGENT, &path, Some(1), Some(git)).unwrap();
        let view = editor(&opened.pane);
        assert_eq!(&view.worktree, worktree);
        assert_eq!(view.repository, checkout.repository);
        assert_eq!(view.selected_file.as_deref(), Some(Path::new(relative)));
    }

    // Stale window updates and concurrent closes around OpenFile reveals:
    // 1. A stale Change::Update carrying an older reveal (or None) on the same
    //    file keeps the daemon's newer reveal without bumping sequence.
    // 2. A window switching files from a pre-reveal base succeeds without
    //    SourceConflict and drops the old file's reveal.
    // 3. A RemoveSource captured before a concurrent reveal still succeeds.
    let target_channel = other;
    let scope = Scope::Channel(target_channel);
    use crate::workspace_model::views::Change;
    use std::path::PathBuf;
    let current_view = || {
        model()
            .views
            .into_iter()
            .find(|view| view.scope == scope)
            .unwrap()
    };
    let pane_id = elsewhere.pane.id;
    let before_r1 = current_view()
        .panes
        .into_iter()
        .find(|pane| pane.id == pane_id)
        .unwrap();
    let r2 = open_as(
        AGENT,
        &project.join("src/lib.rs"),
        Some(9),
        Some(target_channel),
    )
    .unwrap();
    let r2_reveal = editor(&r2.pane).reveal.unwrap();
    let seq_after_r2 = model().sequence;

    let mut stale_clear = before_r1.clone();
    if let CardKind::Repository(view) = &mut stale_clear.kind {
        view.reveal = None;
    }
    let stale_rev = current_view().revision;
    edit_as(
        USER,
        ModelEdit::ChangeView {
            scope: scope.clone(),
            expected_revision: stale_rev,
            operation: uuid::Uuid::new_v4(),
            change: Change::Update {
                before: before_r1.clone(),
                pane: stale_clear,
            },
        },
    )
    .unwrap();
    assert_eq!(model().sequence, seq_after_r2);
    let after_stale = current_view()
        .panes
        .into_iter()
        .find(|pane| pane.id == pane_id)
        .unwrap();
    assert_eq!(editor(&after_stale).reveal, Some(r2_reveal));

    // A window that hadn't seen r2 switches the pane to src/main.rs cleanly.
    let mut switched = before_r1.clone();
    if let CardKind::Repository(view) = &mut switched.kind {
        view.selected_file = Some(PathBuf::from("src/main.rs"));
        view.reveal = None;
    }
    edit_as(
        USER,
        ModelEdit::ChangeView {
            scope: scope.clone(),
            expected_revision: current_view().revision,
            operation: uuid::Uuid::new_v4(),
            change: Change::Update {
                before: before_r1,
                pane: switched,
            },
        },
    )
    .unwrap();
    let after_switch = current_view()
        .panes
        .into_iter()
        .find(|pane| pane.id == pane_id)
        .unwrap();
    assert_eq!(
        editor(&after_switch).selected_file.as_deref(),
        Some(Path::new("src/main.rs"))
    );
    assert_eq!(editor(&after_switch).reveal, None);

    // A concurrent reveal on `opened` does not refuse a RemoveSource captured
    // right before the reveal.
    let snapshot_before_reveal = model();
    let close_pane = current_view()
        .panes
        .into_iter()
        .find(|pane| pane.id == opened.pane.id)
        .unwrap();
    let _ = open_as(
        AGENT,
        &project.join("src/main.rs"),
        Some(5),
        Some(target_channel),
    )
    .unwrap();
    edit_as(
        USER,
        ModelEdit::ChangeView {
            scope: scope.clone(),
            expected_revision: current_view().revision,
            operation: uuid::Uuid::new_v4(),
            change: Change::RemoveSource {
                registry: snapshot_before_reveal.identity,
                repository: project.clone(),
                before: close_pane,
                terminal: None,
                capture: None,
            },
        },
    )
    .unwrap();
    assert!(!strip(target_channel).contains(&opened.pane.id));

    // A Limited agent cannot forge a reveal-only Change::Update via
    // EditWorkspaceModel on a channel it does not control.
    let target_pane = current_view()
        .panes
        .into_iter()
        .find(|pane| pane.id == pane_id)
        .unwrap();
    let mut forged = target_pane.clone();
    if let CardKind::Repository(view) = &mut forged.kind {
        view.reveal = Some(crate::model::LineReveal {
            line: 2,
            request: uuid::Uuid::new_v4(),
        });
    }
    let denied = edit_as(
        LIMITED,
        ModelEdit::ChangeView {
            scope: scope.clone(),
            expected_revision: current_view().revision,
            operation: uuid::Uuid::new_v4(),
            change: Change::Update {
                before: target_pane,
                pane: forged,
            },
        },
    );
    assert_eq!(
        denied.unwrap_err().code,
        ProtocolErrorCode::PermissionDenied
    );
}

#[test]
fn an_agent_without_a_pane_opens_files_in_its_directorys_channel() {
    if isolated("host::agent_execution::tests::file_opens::an_agent_without_a_pane_opens_files_in_its_directorys_channel").is_some() {
        return;
    }
    let (host, _, path) = fixture();
    let root = path.parent().unwrap().to_owned();
    let checkout = crate::workspace_model::CheckoutFixture::new();
    std::fs::write(checkout.main.join("main.rs"), "fn main() {}\n").unwrap();
    std::fs::write(checkout.linked.join("feature.rs"), "fn feature() {}\n").unwrap();
    const USER: u64 = 1;
    const FEATURE: u64 = 2;
    const MAIN: u64 = 3;
    const LIMITED: u64 = 4;
    for client in [USER, FEATURE, MAIN, LIMITED] {
        host.lock().unwrap().register_client(client);
    }
    let request_as = |client: u64, request: ClientRequest| {
        process_request(&host, client, request).map(|(response, _, _)| response)
    };
    let edit = |edit: ModelEdit| {
        request_as(USER, ClientRequest::EditWorkspaceModel { edit }).unwrap();
    };
    edit(ModelEdit::OpenProject {
        repository: checkout.repository.clone(),
        name: "Git".into(),
        kind: crate::model::ProjectKind::Git,
    });
    let channel = |title: &str, checkout_path: Option<&Path>| {
        let id = ChannelId::new();
        edit(ModelEdit::CreateChannel {
            id,
            repository: checkout.repository.clone(),
            title: title.into(),
            title_source: ChannelTitleSource::Prompt,
            checkout: checkout_path.map(Path::to_path_buf),
        });
        id
    };
    // A session of `program` in `directory`, as `client`, shown in no pane.
    let start = |client: u64, program: String, arguments: Vec<String>, directory: &Path| {
        let recipe = LaunchRecipe {
            unset_environment: Default::default(),
            program,
            arguments,
            working_directory: directory.to_path_buf(),
            environment: Default::default(),
        };
        let session = TerminalSession {
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            id: TerminalId::new(),
            launch: recipe.clone(),
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe,
                last_exit: None,
            },
        };
        let options = TerminalSpawnOptions::default();
        let session = match request_as(USER, ClientRequest::Spawn { session, options }).unwrap() {
            ServerResponse::Spawned { terminal } => terminal.session,
            response => panic!("unexpected spawn reply {response:?}"),
        };
        let authority = registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .retained_agent_authority(session.id)
            .unwrap();
        request_as(client, ClientRequest::Authenticate { authority }).unwrap();
        session
    };
    let full = || {
        (
            root.join("bin/claude").to_string_lossy().into_owned(),
            vec!["--dangerously-skip-permissions".to_owned()],
        )
    };
    let open_as = |client: u64, path: &Path| {
        request_as(
            client,
            ClientRequest::OpenFile(FileOpen {
                path: path.to_owned(),
                line: None,
                channel: None,
            }),
        )
        .map(|response| match response {
            ServerResponse::FileOpened(opened) => *opened,
            response => panic!("unexpected open reply {response:?}"),
        })
    };
    let asks_for_a_channel = |result: Result<FileOpened, ProtocolError>| {
        let error = result.unwrap_err();
        assert_eq!(error.code, ProtocolErrorCode::InvalidRequest);
        assert!(error.message.contains("--channel"), "{}", error.message);
    };
    let (main_file, feature_file) = (
        checkout.main.join("main.rs"),
        checkout.linked.join("feature.rs"),
    );
    let (program, arguments) = full();
    let in_feature = start(FEATURE, program, arguments, &checkout.linked);
    let (program, arguments) = full();
    let in_main = start(MAIN, program, arguments, &checkout.main);
    start(
        LIMITED,
        "/bin/sh".into(),
        vec!["-c".into(), "cat".into()],
        &checkout.linked,
    );

    // The main checkout's only channel is its agent's, but not that of an
    // agent in a worktree, which has none yet.
    let main = channel("Main", None);
    let opened = open_as(MAIN, &main_file).unwrap();
    assert!(opened.opened);
    assert_eq!(opened.channel.id, main);
    asks_for_a_channel(open_as(FEATURE, &feature_file));

    // A worktree's is its oldest, as for an agent spawned into it.
    let feature = channel("Feature", Some(&checkout.linked));
    channel("Later", Some(&checkout.linked));
    let opened = open_as(FEATURE, &feature_file).unwrap();
    assert!(opened.opened);
    assert_eq!(opened.channel.id, feature);
    assert_eq!(editor(&opened.pane).worktree, checkout.linked);

    // Knowing the channel allows no more than naming it does.
    let error = open_as(LIMITED, &feature_file).unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);
    assert!(error.message.contains("--channel"), "{}", error.message);

    // Between two channels of the main checkout the directory can't say
    // which, but the one the agent last belonged to does.
    let second = channel("Second", None);
    asks_for_a_channel(open_as(MAIN, &main_file));
    let last_belonged = |session: TerminalId, channel: ChannelId| {
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute(
                "INSERT INTO session_channels(session, channel) VALUES (?1, ?2)",
                [session.to_string(), channel.to_string()],
            )
            .unwrap();
    };
    last_belonged(in_main.id, second);
    assert_eq!(open_as(MAIN, &main_file).unwrap().channel.id, second);
    // It also goes before the directory's, as for an agent it would spawn.
    last_belonged(in_feature.id, main);
    assert_eq!(open_as(FEATURE, &feature_file).unwrap().channel.id, main);

    // A pane in the worktree's own view names the worktree's channel.
    edit(ModelEdit::SeedView {
        scope: Scope::Worktree {
            repository: checkout.repository.clone(),
            path: checkout.linked.clone(),
        },
        panes: vec![pane(CardKind::Terminal(in_feature))],
        closed: vec![],
    });
    let again = open_as(FEATURE, &feature_file).unwrap();
    assert_eq!((again.channel.id, again.opened), (feature, false));
}
