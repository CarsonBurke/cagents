//! The early cleanup dispatch must retain an already authenticated caller's scope.
use super::{ClientRequest, ProtocolErrorCode, ServerResponse, SharedHost, process_request};
use crate::{
    agent_execution::Lineage,
    device_service::{GitOperation, Operation, Reply},
    github_identity::{GitHubRepoKey, PullRequestKey},
    host::state::{HostLock, HostState},
    model::{BootId, HostIncarnation, HostSessionId, HostSessionProof, LaunchRecipe, TerminalId},
    worktree_cleanup::RemovalRequest,
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

const USER: u64 = 1;
const AGENT: u64 = 2;

fn fixture() -> SharedHost {
    let mut state = HostState::new(HostSessionProof {
        host_session_id: HostSessionId::new("device-request-fixture"),
        boot_id: BootId::new("device-request-boot"),
        host_incarnation: HostIncarnation::new("device-request-incarnation"),
    });
    state.register_client(USER);
    state.register_client(AGENT);
    // The state Authenticate leaves for an agent connection. It is not a
    // fake wire token, nor a claim that this test exercised a live provider's
    // authentication.
    state
        .agent_clients
        .insert(AGENT, Lineage(TerminalId::new()));
    Arc::new(HostLock::new(state))
}

#[cfg(target_os = "linux")]
#[test]
fn provider_discovery_uses_device_accounts_and_never_opens_a_session() {
    use crate::{
        account::{
            Account, AccountId,
            conversations::DeviceListing,
            registry::{Registered, Store},
        },
        agent::Provider,
        host::fixture_test,
        process::CommandSpec,
    };
    use serde_json::{Value, json};
    use std::{
        ffi::OsString,
        fs,
        os::{
            fd::AsRawFd as _,
            unix::{
                ffi::OsStringExt as _,
                fs::{PermissionsExt as _, symlink},
            },
        },
    };

    const ROOT: &str = "CAGENTS_TEST_DEVICE_PROVIDER_DISCOVERY_ROOT";
    let Some(root) = std::env::var_os(ROOT) else {
        let directory = fixture_test::root("device-provider-discovery-", &std::env::temp_dir());
        let root = directory.path();
        fs::create_dir(root.join("bin")).unwrap();
        fs::create_dir(root.join("state")).unwrap();
        let name = fixture_test::libtest_name(concat!(
            module_path!(),
            "::provider_discovery_uses_device_accounts_and_never_opens_a_session"
        ));
        let command = fixture_test::exact(CommandSpec::new(std::env::current_exe().unwrap()), name);
        let command = fixture_test::retain_env(command, fixture_test::DELEGATED_ENV);
        let command = fixture_test::private_paths(command, root, &root.join("run"))
            .env(ROOT, root)
            .env("PATH", root.join("bin"))
            .env("XDG_STATE_HOME", root.join("state"))
            .timeout(Duration::from_secs(30));
        fixture_test::run(&command);
        return;
    };
    let root = PathBuf::from(root);
    crate::account::probe::fixture_search_path(root.join("bin").into_os_string());
    fs::write(root.join(".cagents-fixture-root"), b"").unwrap();
    fs::create_dir(root.join("scripts")).unwrap();
    fs::write(
        root.join("scripts/fixture_home.py"),
        include_bytes!("../../../../../scripts/fixture_home.py"),
    )
    .unwrap();
    fs::write(
        root.join("fake-acp-agent.py"),
        include_bytes!("../../../../../tests/fixtures/fake-acp-agent.py"),
    )
    .unwrap();
    let install = |name: &str, shape: &str, no_update: &str, expected: &str, state: &Path| {
        let path = root.join("bin").join(name);
        fs::create_dir_all(state).unwrap();
        let script = format!(
            "#!/bin/sh\n[ \"${{{no_update}:-}}\" = '{expected}' ] || exit 1\n\
             export FAKE_ACP_SHAPE='{shape}' FAKE_ACP_STATE='{}' FAKE_ACP_LIST_PAGE=1\n\
             export FAKE_ACP_LOG='{}'\nexec /usr/bin/python3 '{}' \"$@\"\n",
            state.display(),
            state.join("frames.log").display(),
            root.join("fake-acp-agent.py").display(),
        );
        fs::write(&path, script).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    };
    let system = root.join("system-agy");
    install("agy", "agy", "AGY_CLI_DISABLE_AUTO_UPDATE", "true", &system);
    let muse_root = root.join("data/muse");
    let muse_storage = root.join(OsString::from_vec(b"muse-history-\xff".to_vec()));
    fs::create_dir(&muse_storage).unwrap();
    symlink(&muse_storage, &muse_root).unwrap();
    install(
        "muse-upstream",
        "muse",
        "MUSE_NO_AUTO_UPDATE",
        "1",
        &muse_root,
    );
    let muse_wrapper = root.join("bin/muse");
    fs::write(&muse_wrapper, "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(muse_wrapper, fs::Permissions::from_mode(0o700)).unwrap();

    let linked = root.join("linked-agy");
    let linked_state = linked.join("fixture");
    let linked_history = linked.join("antigravity-cli");
    let directory = root.join("project");
    let missing = root.join("gone");
    fs::create_dir(&directory).unwrap();
    let seed = |state: &Path, title: &str, cwd: &Path, include_older: bool| {
        fs::create_dir_all(state).unwrap();
        let mut index = json!({
            "conversation": {
                "cwd": cwd, "title": title, "updatedAt": "2026-11-19T09:00:00Z",
            },
        });
        if include_older {
            index["older"] = json!({
                "cwd": missing, "title": "Older", "updatedAt": "2026-11-18T09:00:00Z",
            });
        }
        fs::write(state.join("index.json"), index.to_string()).unwrap();
    };
    seed(&linked_state, "Linked", &directory, true);
    seed(&system, "System", &directory, false);
    seed(&muse_root, "Muse", &directory, false);
    let presence = linked_history.join("presence");
    fs::create_dir_all(&presence).unwrap();
    let lock = fs::File::create(presence.join("conversation.lock")).unwrap();
    let muse_session = muse_root.join("sessions/2026/11/19/conversation");
    fs::create_dir_all(&muse_session).unwrap();
    let muse_lock = fs::File::create(muse_session.join(".session.lock")).unwrap();
    for held in [&lock, &muse_lock] {
        // SAFETY: this fixture owns the files and keeps their descriptors open.
        assert_eq!(unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX) }, 0);
    }

    let key = uuid::Uuid::new_v4();
    Store::installation()
        .unwrap()
        .update(|registry| {
            registry.register(
                Registered {
                    key,
                    provider: Provider::Antigravity,
                    linked_home: Some(linked.clone()),
                    label: None,
                    email: None,
                    organization: None,
                    added_at: 1,
                },
                &[],
            )
        })
        .unwrap()
        .1
        .unwrap();
    let host = fixture();
    let discover = |account: AccountId| ClientRequest::DeviceOperation {
        operation: Operation::AccountConversations { account },
    };
    let linked_id = Account::linked(Provider::Antigravity, key, linked).id();
    let error = process_request(&host, AGENT, discover(linked_id.clone())).unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);
    assert!(!linked_state.join("frames.log").exists());
    let unknown = Account::managed(Provider::Antigravity, uuid::Uuid::new_v4(), root.clone()).id();
    assert!(process_request(&host, USER, discover(unknown)).is_err());
    let request = |id| {
        let (response, _, _) = process_request(&host, USER, discover(id)).unwrap();
        let ServerResponse::DeviceOperation {
            reply: Reply::AccountConversations(listing),
        } = response
        else {
            panic!("expected the provider listing, received {response:?}");
        };
        postcard::to_allocvec(&listing).expect("encodable device paths");
        listing
    };
    let assert_frames = |state: &Path, expected: &[&str]| {
        let frames = fs::read_to_string(state.join("frames.log")).unwrap();
        let received = frames
            .lines()
            .map(|line| {
                serde_json::from_str::<Value>(line).unwrap()["method"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect::<Vec<_>>();
        assert_eq!(received, expected);
    };

    let DeviceListing {
        history_home,
        conversations,
        truncated,
    } = request(linked_id);
    assert_eq!(history_home.as_deref(), Some(linked_history.as_path()));
    assert!(!truncated);
    let rows = conversations.unwrap().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].conversation.title.as_deref(), Some("Linked"));
    assert_eq!(rows[0].conversation.directory, directory);
    assert!(rows[0].held);
    assert!(!rows[0].directory_missing);
    assert!(!rows[1].held);
    assert!(rows[1].directory_missing);
    assert_frames(
        &linked_state,
        &["initialize", "session/list", "session/list"],
    );

    for (provider, expected_home, expected_title, state, held) in [
        (
            Provider::Antigravity,
            root.join("home/.gemini/antigravity-cli"),
            "System",
            system,
            false,
        ),
        (Provider::Muse, muse_root.clone(), "Muse", muse_root, true),
    ] {
        let listing = request(Account::system(provider).id());
        assert_eq!(listing.history_home, Some(expected_home));
        let rows = listing.conversations.unwrap().unwrap();
        assert_eq!(rows[0].conversation.title.as_deref(), Some(expected_title));
        assert_eq!(rows[0].held, held);
        assert_frames(&state, &["initialize", "session/list"]);
    }
}

fn invalid_removal(root: &Path) -> ClientRequest {
    let source = GitHubRepoKey::new("github.com", None, "fixture", "repository").unwrap();
    ClientRequest::DeviceOperation {
        operation: crate::device_service::Operation::RemoveMergedWorktree {
            request: RemovalRequest {
                repository: root.join("repository"),
                path: root.join("worktree"),
                branch: "feature".into(),
                // checked_record rejects this before filesystem/Git/GitHub work.
                // The old early dispatch swallowed that error into Ok(None).
                head_oid: "not-an-object-id".into(),
                source_repository: source.clone(),
                pull_request: PullRequestKey {
                    repository: source,
                    number: 1,
                },
            },
        },
    }
}

#[test]
fn authenticated_agent_cannot_prepare_merged_worktree_removal() {
    let root = tempfile::tempdir().unwrap();
    let host = fixture();
    let error = process_request(&host, AGENT, invalid_removal(root.path()))
        .expect_err("agent admission must run before the early removal branch");
    assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);
    assert!(!root.path().join("repository").exists());
    assert!(!root.path().join("worktree").exists());
}

#[test]
fn user_invalid_merged_worktree_removal_keeps_its_inert_response() {
    let root = tempfile::tempdir().unwrap();
    let host = fixture();
    let (response, extras, shutdown) =
        process_request(&host, USER, invalid_removal(root.path())).unwrap();
    assert!(matches!(
        response,
        ServerResponse::DeviceOperation {
            reply: crate::device_service::Reply::MergedWorktreeRemoved(None)
        }
    ));
    assert!(extras.is_empty());
    assert!(!shutdown);
    assert!(!root.path().join("repository").exists());
    assert!(!root.path().join("worktree").exists());
}

#[test]
fn worktree_sessions_close_in_one_user_request_without_attaching() {
    use crate::device_service::{Operation, Reply, SessionCloseScope};

    let root = tempfile::tempdir().unwrap();
    let worktree = root.path().join("worktree");
    let other = root.path().join("other");
    std::fs::create_dir(&worktree).unwrap();
    std::fs::create_dir(&other).unwrap();
    let host = fixture();
    host.lock().unwrap().install_model(
        crate::host::model::Registry::at(&root.path().join("model.sqlite3")).unwrap(),
    );
    let first = spawn(&host, &worktree).id;
    let second = spawn(&host, &worktree).id;
    let kept = spawn(&host, &other).id;
    const UNATTACHED: u64 = 3;
    host.lock().unwrap().register_client(UNATTACHED);
    let request = ClientRequest::DeviceOperation {
        operation: Operation::CloseSessions(SessionCloseScope::Worktree {
            path: worktree.clone(),
        }),
    };
    let refused = process_request(&host, AGENT, request.clone()).unwrap_err();
    assert_eq!(refused.code, ProtocolErrorCode::PermissionDenied);
    let inventory = || {
        let state = host.lock().unwrap();
        [first, second, kept].map(|id| state.terminals.contains_key(&id))
    };
    assert_eq!(inventory(), [true, true, true]);
    for _ in 0..2 {
        let (response, _, _) = process_request(&host, UNATTACHED, request.clone()).unwrap();
        assert!(matches!(
            response,
            ServerResponse::DeviceOperation {
                reply: Reply::SessionsClosed(None),
            }
        ));
        assert_eq!(inventory(), [false, false, true]);
    }
    let worker = host.lock().unwrap().terminals[&kept].handle.clone();
    worker.shutdown().unwrap();
}

fn spawn(host: &SharedHost, cwd: &Path) -> crate::model::TerminalSession {
    spawn_with_recipe(host, USER, cat_in(cwd)).unwrap()
}

fn cat_in(cwd: &Path) -> LaunchRecipe {
    let mut recipe = LaunchRecipe::shell(cwd.to_owned()).unwrap();
    recipe.program = "/bin/cat".into();
    recipe
}

fn spawn_with_recipe(
    host: &SharedHost,
    client_id: u64,
    recipe: LaunchRecipe,
) -> Result<crate::model::TerminalSession, super::ProtocolError> {
    use crate::model::{TerminalContinuity, TerminalSession};
    let session = TerminalSession {
        id: TerminalId::new(),
        launch: recipe.clone(),
        transcript_path: None,
        resume_hint: None,
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: None,
        },
    };
    process_request(
        host,
        client_id,
        ClientRequest::Spawn {
            session: session.clone(),
            options: Default::default(),
        },
    )?;
    Ok(session)
}

fn worktree_fixture(root: &Path) -> (SharedHost, PathBuf, PathBuf) {
    let root = root.canonicalize().unwrap();
    let path = root.join(".worktrees/feature");
    for args in [
        &["init", "-q", "-b", "main"][..],
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "initial",
        ],
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feature",
            ".worktrees/feature",
        ],
    ] {
        let output = std::process::Command::new("git")
            .current_dir(&root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let host = fixture();
    host.lock()
        .unwrap()
        .install_model(crate::host::model::Registry::at(&root.join("model.sqlite3")).unwrap());
    (host, root, path)
}

fn remove_request(root: &Path, close_sessions: bool) -> ClientRequest {
    let name = "feature".into();
    ClientRequest::DeviceOperation {
        operation: Operation::Git {
            root: root.into(),
            operation: if close_sessions {
                GitOperation::CloseAndRemoveWorktree { name }
            } else {
                GitOperation::RemoveWorktree { name }
            },
        },
    }
}

fn wait_until(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for the fixture"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn device_removal_refuses_a_launch_during_the_final_census() {
    let test = std::thread::current();
    let Some(_git) = crate::repository::isolated_git_test(test.name().unwrap()) else {
        return;
    };
    let directory = crate::repository::retained_managed_fixture_directory();
    let (host, root, worktree) = worktree_fixture(directory.path());
    let request = remove_request(&root, true);
    let denied = process_request(&host, AGENT, request.clone()).unwrap_err();
    assert_eq!(denied.code, ProtocolErrorCode::PermissionDenied);
    assert!(worktree.is_dir());

    const SECOND_WINDOW: u64 = 3;
    host.lock().unwrap().register_client(SECOND_WINDOW);
    let closing = spawn(&host, &worktree).id;
    let probes = Arc::clone(&host.lock().unwrap().agent_probes);
    std::thread::scope(|scope| {
        // A provider observation admitted before the reservation keeps Git
        // waiting after the hosted terminal has settled.
        let probe = probes.admit(crate::host::activity::Probe {
            working_directory: worktree.clone(),
            environment: Default::default(),
            unset: Default::default(),
        });
        let removing = scope.spawn(|| process_request(&host, USER, request));
        wait_until(|| !host.lock().unwrap().terminals.contains_key(&closing));
        let error = spawn_with_recipe(&host, SECOND_WINDOW, cat_in(&worktree))
            .expect_err("the second window's launch must be refused during removal");
        assert!(
            error.retryable && error.message.contains("worktree is being removed"),
            "{error:?}"
        );
        drop(probe);
        assert!(matches!(
            removing.join().unwrap().unwrap().0,
            ServerResponse::DeviceOperation {
                reply: Reply::Text(_)
            }
        ));
    });
    assert!(!worktree.exists());
    assert!(
        host.lock()
            .unwrap()
            .worktree_removals
            .lock()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn device_removal_preserves_an_outside_terminal_with_a_moved_or_stale_directory() {
    let test = std::thread::current();
    let Some(_git) = crate::repository::isolated_git_test(test.name().unwrap()) else {
        return;
    };
    let directory = crate::repository::retained_managed_fixture_directory();
    let (host, root, worktree) = worktree_fixture(directory.path());
    let moved = root.join("moved");
    let mut recipe = cat_in(&root);
    recipe.program = "/bin/sh".into();
    recipe.arguments = vec![
        "-c".into(),
        r#"cd "$1" && touch "$2" && read -r line &&
           cd "$3" && printf '\033]7;file://localhost%s\033\\' "$1" && read -r line &&
           printf '\033]7;file://localhost%s\033\\' "$PWD" && exec /bin/cat"#
            .into(),
        "sh".into(),
        worktree.to_str().unwrap().into(),
        moved.to_str().unwrap().into(),
        root.to_str().unwrap().into(),
    ];
    let id = spawn_with_recipe(&host, USER, recipe).unwrap().id;
    wait_until(|| moved.exists());
    let error = process_request(&host, USER, remove_request(&root, true)).unwrap_err();
    assert!(error.message.contains("using this worktree"), "{error:?}");
    assert!(worktree.is_dir());
    assert!(host.lock().unwrap().terminals.contains_key(&id));

    let enter = || {
        process_request(
            &host,
            USER,
            ClientRequest::Input {
                terminal_id: id,
                bytes: vec![b'\n'],
            },
        )
        .unwrap();
    };
    enter();
    wait_until(|| host.lock().unwrap().terminals[&id].current_directory() == worktree);

    for close_sessions in [false, true] {
        let error =
            process_request(&host, USER, remove_request(&root, close_sessions)).unwrap_err();
        assert!(
            error
                .message
                .contains("A terminal is running in this worktree"),
            "{error:?}"
        );
        assert!(worktree.is_dir());
        assert!(host.lock().unwrap().terminals.contains_key(&id));
    }
    enter();
    wait_until(|| host.lock().unwrap().terminals[&id].current_directory() == root);

    let inside = spawn(&host, &worktree).id;
    let draft = worktree.join("untracked.txt");
    std::fs::write(&draft, "keep this").unwrap();
    let error = process_request(&host, USER, remove_request(&root, true)).unwrap_err();
    assert!(
        error.message.contains("uncommitted or untracked"),
        "{error:?}"
    );
    assert!(host.lock().unwrap().terminals.contains_key(&inside));
    std::fs::remove_file(draft).unwrap();

    let error = process_request(&host, USER, remove_request(&root, false)).unwrap_err();
    assert!(
        error
            .message
            .contains("A terminal is running in this worktree"),
        "{error:?}"
    );
    assert!(worktree.is_dir());
    assert!(host.lock().unwrap().terminals.contains_key(&id));

    process_request(&host, USER, remove_request(&root, true)).unwrap();
    assert!(!worktree.exists());
    let worker = {
        let state = host.lock().unwrap();
        assert!(!state.terminals.contains_key(&inside));
        assert!(state.worktree_removals.lock().unwrap().is_empty());
        state.terminals[&id].handle.clone()
    };
    worker.shutdown().unwrap();
}

#[test]
fn project_close_honors_the_device_windows_saved_ownership() {
    use crate::{
        device_service::{Reply, SessionCloseScope},
        model::{
            CardId, CardKind, CardState, ChannelId, Existence, ProjectChannel, ProjectId,
            ProjectKind, ProjectState, WorkspaceState,
        },
        persistence::{SnapshotBase, StateStore},
        workspace_model::ModelEdit,
    };

    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    let other = root.path().join("other");
    std::fs::create_dir(&project).unwrap();
    std::fs::create_dir(&other).unwrap();
    let host = fixture();
    host.lock().unwrap().install_model(
        crate::host::model::Registry::at(&root.path().join("model.sqlite3")).unwrap(),
    );
    process_request(
        &host,
        USER,
        ClientRequest::ApplyWorkspaceEdit {
            edit: ModelEdit::OpenProject {
                repository: project.clone(),
                name: "Project".into(),
                kind: ProjectKind::Folder,
            },
        },
    )
    .unwrap();

    let owned = spawn(&host, &project);
    let protected = spawn(&host, &project);
    let path = root.path().join("device-window.sqlite3");
    let store = StateStore::open(&path, BootId::new("device-request-boot")).unwrap();
    let foreign = ProjectId::new();
    store
        .save_project(&ProjectState {
            id: foreign,
            generation: 0,
            name: "Other".into(),
            repository: other,
            kind: ProjectKind::Folder,
            existence: Existence::Open,
        })
        .unwrap();
    let card = CardId::new();
    let workspace = WorkspaceState {
        cards: vec![CardState {
            id: card,
            generation: 0,
            title: "Filed under Other".into(),
            width_fraction: 1.0,
            existence: Existence::Open,
            kind: CardKind::Terminal(protected.clone()),
        }]
        .into(),
        channels: vec![ProjectChannel {
            title_source: Default::default(),
            id: ChannelId::new(),
            project_id: foreign,
            title: "Other project".into(),
            ordinal: 0,
            shared: false,
            cards: vec![card],
            focused: Some(card),
            checkout: None,
        }],
        ..Default::default()
    };
    store
        .save_workspace(
            &workspace,
            SnapshotBase {
                workspace: 0,
                cards: &Default::default(),
            },
        )
        .unwrap();
    let close = |only_if_closed| {
        super::project_sessions::close(
            &host,
            USER,
            SessionCloseScope::Project {
                repository: project.clone(),
                kind: ProjectKind::Folder,
                roots: vec![project.clone()],
                ownership: Default::default(),
                only_if_closed,
            },
            || Ok(vec![path.clone()]),
        )
    };
    assert!(close(true).unwrap_err().message.contains("reopened"));
    assert!(host.lock().unwrap().terminals.contains_key(&owned.id));

    let Reply::SessionsClosed(Some(closure)) = close(false).unwrap() else {
        panic!("expected the merged ownership to be returned to the window");
    };
    assert!(closure.ownership.protected.contains(&protected.id));
    let worker = {
        let state = host.lock().unwrap();
        assert!(!state.terminals.contains_key(&owned.id));
        state.terminals[&protected.id].handle.clone()
    };
    worker.shutdown().unwrap();
}

/// The proof reads the device's lease and processes and may end a lost agent's
/// conversation, which only a person's window may ask for.
#[test]
fn authenticated_agent_cannot_ask_the_device_to_prove_a_terminal_gone() {
    use crate::{
        close_proof::CloseProofRequest, model::TerminalSession,
        workspace_model::removal::TerminalCleanupAuthority,
    };
    let host = fixture();
    let session = TerminalSession {
        id: TerminalId::new(),
        launch: LaunchRecipe::shell(PathBuf::from("/")).unwrap(),
        owned_codex_listener: None,
        predecessor: None,
        recovery_origin: None,
        transcript_path: None,
        resume_hint: None,
        continuity: crate::model::TerminalContinuity::Exited {
            last_exit: crate::model::TerminalExit {
                code: Some(0),
                signal: None,
                occurred_at_unix_ms: 1,
            },
        },
    };
    let request = ClientRequest::DeviceOperation {
        operation: Operation::CloseTerminalProof(Box::new(CloseProofRequest {
            session,
            leave: Vec::new(),
            authority: TerminalCleanupAuthority::Local,
        })),
    };
    let error = process_request(&host, AGENT, request).unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);
}
