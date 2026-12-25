use super::super::setup_restore::tests::{CloseFixtureTerminals, isolated_fixture};
use super::*;
use crate::{
    model::{BootId, CardId, CardKind, HostIncarnation, HostSessionId, LaunchRecipe},
    process::CancellationToken,
    workspace_model::views::{Pane, Scope},
    worktree_setup,
};
use std::{os::unix::fs::PermissionsExt as _, path::Path};

const COMMANDS: &str = "setup = 'printf once >> setup-count'\n";
const AGAIN: &str = "they start only once";
const RUN: &str = "`cagents work setup run .`";

/// A project whose setup commands are trusted, and the pane that the window
/// saved for a new worktree's setup.
struct Setup {
    _terminals: CloseFixtureTerminals,
    host: SharedHost,
    primary: PathBuf,
    worktree: PathBuf,
    pane: CardId,
    terminal: TerminalId,
    directory: tempfile::TempDir,
}

fn host(root: &Path, incarnation: &str) -> SharedHost {
    let mut state = HostState::new(HostSessionProof {
        host_session_id: HostSessionId::new("setup-start"),
        boot_id: BootId::new("fixture"),
        host_incarnation: HostIncarnation::new(incarnation),
    });
    state.install_model(
        super::super::super::model::Registry::at(&root.join("model.sqlite3")).unwrap(),
    );
    state.register_client(1);
    state.register_client(2);
    Arc::new(HostLock::new(state))
}

fn git(directory: &Path, arguments: &[&str]) {
    let output = std::process::Command::new("git")
        .current_dir(directory)
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
        ])
        .args(arguments)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn trust(primary: &Path) -> worktree_setup::SetupPlan {
    let plan = worktree_setup::load(primary).unwrap().unwrap();
    worktree_setup::trust(primary, &plan, &CancellationToken::new()).unwrap();
    plan
}

impl Setup {
    fn new() -> Self {
        Self::with(|_, _| {}, None)
    }

    /// `change` alters the recipe before the window saves it, and `id` is the
    /// terminal's instead of one this daemon reserves.
    fn with(change: impl FnOnce(&mut LaunchRecipe, &Path), id: Option<TerminalId>) -> Self {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let root = fs::canonicalize(directory.path()).unwrap();
        let (primary, worktree) = (root.join("primary"), root.join("new"));
        fs::create_dir_all(primary.join(".cagents")).unwrap();
        git(&primary, &["init", "-q", "-b", "main"]);
        git(&primary, &["commit", "-q", "--allow-empty", "-m", "start"]);
        git(
            &primary,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                worktree.to_str().unwrap(),
            ],
        );
        fs::write(primary.join(".cagents/worktree.toml"), COMMANDS).unwrap();
        let plan = trust(&primary);
        let command =
            worktree_setup::prepare(&primary, &worktree, &plan, false, &CancellationToken::new())
                .unwrap()
                .command
                .unwrap();
        let mut launch = worktree_setup::launch_recipe(worktree.clone(), command);
        change(&mut launch, &primary);

        let host = host(&root, "first");
        let terminal = id.unwrap_or_else(|| {
            let registry = host.services().execution_registry().unwrap();
            let ids = registry.lock().unwrap().reserve_terminal_ids().unwrap();
            ids[0]
        });
        let pane = Pane {
            id: CardId::new(),
            title: "setup".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: true,
            width_fraction: 1.0,
            scope: Some(worktree.clone()),
            kind: CardKind::Terminal(TerminalSession {
                id: terminal,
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
            }),
        };
        let setup = Self {
            _terminals: CloseFixtureTerminals(host.clone()),
            host,
            primary: primary.clone(),
            worktree: worktree.clone(),
            pane: pane.id,
            terminal,
            directory,
        };
        let edit = |edit| {
            super::super::super::workspace::edit(&setup.host, 1, edit).unwrap();
        };
        edit(ModelEdit::OpenProject {
            repository: primary.clone(),
            name: "setup".into(),
            kind: Default::default(),
        });
        edit(ModelEdit::SeedView {
            scope: Scope::Worktree {
                repository: primary,
                path: worktree,
            },
            panes: vec![pane],
            closed: Vec::new(),
        });
        setup
    }

    fn start_on(&self, host: &SharedHost, client: ClientId) -> Result<(), ProtocolError> {
        spawn_pending_terminal(
            host,
            client,
            self.pane,
            self.terminal,
            Default::default(),
            None,
        )
        .map(drop)
    }

    fn start(&self) -> Result<(), ProtocolError> {
        self.start_on(&self.host, 1)
    }

    fn config(&self) -> PathBuf {
        self.primary.join(".cagents/worktree.toml")
    }

    /// The start is refused with `reason`, runs nothing and keeps the pane.
    fn refused(&self, reason: &str) {
        let error = self.start().unwrap_err();
        assert!(error.message.contains(reason), "{}", error.message);
        assert!(error.message.contains(RUN), "{}", error.message);
        self.nothing_ran(&self.host);
    }

    fn nothing_ran(&self, host: &SharedHost) {
        let state = host.lock().unwrap();
        assert!(!state.terminals.contains_key(&self.terminal));
        let views = state.read_model().unwrap().views;
        let pane = views
            .iter()
            .flat_map(|view| &view.panes)
            .find(|pane| pane.id == self.pane)
            .unwrap();
        assert!(pane.pending_terminal_start);
        for directory in [&self.worktree, &self.primary] {
            assert!(!directory.join("setup-count").exists());
        }
    }

    /// Connects `client` as the agent that `program` runs in a terminal the
    /// person opened.
    fn agent(&self, client: ClientId, program: &Path, arguments: &[&str]) {
        let recipe = LaunchRecipe {
            program: program.to_string_lossy().into_owned(),
            arguments: arguments.iter().map(|&text| text.to_owned()).collect(),
            working_directory: self.primary.clone(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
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
        let id = session.id;
        spawn_terminal(&self.host, 1, session, Default::default()).unwrap();
        let authority = agent_execution::registry(&self.host)
            .unwrap()
            .lock()
            .unwrap()
            .retained_agent_authority(id)
            .unwrap();
        terminals::authenticate(&self.host, client, &authority).unwrap();
        assert!(terminals::acting_for(&self.host, client).is_some());
    }

    fn count(&self) -> String {
        fs::read_to_string(self.worktree.join("setup-count")).unwrap_or_default()
    }

    fn ran_once(&self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.count().is_empty() {
            assert!(Instant::now() < deadline, "the setup commands didn't run");
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(self.count(), "once");
    }
}

/// Runs the test in a process of its own, with private runtime paths.
macro_rules! isolated {
    ($name:literal) => {
        if isolated_fixture(concat!(module_path!(), "::", $name)) {
            return;
        }
    };
}

#[test]
fn setup_commands_start_once_for_two_windows_and_never_again() {
    isolated!("setup_commands_start_once_for_two_windows_and_never_again");
    let setup = Setup::new();
    let barrier = std::sync::Barrier::new(2);
    let started = thread::scope(|scope| {
        let windows = [1, 2].map(|client| {
            let (setup, barrier) = (&setup, &barrier);
            scope.spawn(move || {
                barrier.wait();
                setup.start_on(&setup.host, client)
            })
        });
        windows.map(|window| window.join().unwrap())
    });
    // The second one attaches, or is told that the first is still starting.
    assert!(started.iter().any(Result::is_ok), "{started:?}");
    for error in started.into_iter().filter_map(Result::err) {
        assert_eq!(error.code, ProtocolErrorCode::TerminalAlreadyExists);
    }
    setup.ran_once();

    let handle = {
        let mut state = setup.host.lock().unwrap();
        let handle = state.terminals[&setup.terminal].handle.clone();
        state.remove_terminal_record(setup.terminal);
        handle
    };
    handle.shutdown().unwrap();
    assert!(setup.start().is_err());
    assert_eq!(setup.count(), "once");
}

#[test]
fn setup_commands_never_start_after_a_restart() {
    isolated!("setup_commands_never_start_after_a_restart");
    let setup = Setup::new();
    let next = host(&fs::canonicalize(setup.directory.path()).unwrap(), "next");
    let _terminals = CloseFixtureTerminals(next.clone());
    let error = setup.start_on(&next, 1).unwrap_err();
    assert!(error.message.contains(AGAIN), "{}", error.message);
    setup.nothing_ran(&next);
}

#[test]
fn setup_commands_need_an_id_this_daemon_reserved() {
    isolated!("setup_commands_need_an_id_this_daemon_reserved");
    Setup::with(|_, _| {}, Some(TerminalId::new())).refused(AGAIN);
}

#[test]
fn setup_commands_start_only_from_their_saved_pane() {
    isolated!("setup_commands_start_only_from_their_saved_pane");
    let setup = Setup::new();
    let session = {
        let writer = super::super::super::workspace::writer(&setup.host).unwrap();
        let registry = writer.lock().unwrap();
        super::super::super::workspace::pending_terminal(&registry, setup.pane, setup.terminal)
            .unwrap()
            .session
    };
    let error = spawn_terminal(&setup.host, 1, session, Default::default()).unwrap_err();
    assert!(error.message.contains(AGAIN), "{}", error.message);
    setup.nothing_ran(&setup.host);
}

#[test]
fn an_agent_with_full_approvals_starts_setup_commands_once() {
    isolated!("an_agent_with_full_approvals_starts_setup_commands_once");
    let setup = Setup::new();
    let claude = setup.directory.path().join("claude");
    fs::write(&claude, "#!/bin/sh\nexec cat\n").unwrap();
    fs::set_permissions(&claude, fs::Permissions::from_mode(0o700)).unwrap();
    setup.agent(2, &claude, &["--dangerously-skip-permissions"]);
    assert_eq!(
        terminals::reach(&setup.host, 2).unwrap(),
        terminals::Reach::Full
    );
    setup.start_on(&setup.host, 2).unwrap();
    setup.ran_once();

    // That was the only start: the person's window can't run them again.
    drop(setup.start());
    assert_eq!(setup.count(), "once");
}

#[test]
fn an_agent_with_limited_approvals_is_told_how_to_run_setup_commands() {
    isolated!("an_agent_with_limited_approvals_is_told_how_to_run_setup_commands");
    let setup = Setup::new();
    setup.agent(2, Path::new("/bin/sh"), &["-c", "cat"]);
    let error = setup.start_on(&setup.host, 2).unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);
    assert!(error.message.contains(RUN), "{}", error.message);
    setup.nothing_ran(&setup.host);

    // The refusal leaves the start to the person.
    setup.start().unwrap();
    setup.ran_once();
}

#[test]
fn setup_commands_that_changed_do_not_start_even_once_trusted() {
    isolated!("setup_commands_that_changed_do_not_start_even_once_trusted");
    let setup = Setup::new();
    fs::write(setup.config(), "setup = 'printf other >> setup-count'\n").unwrap();
    setup.refused("aren't trusted any more");
    trust(&setup.primary);
    setup.refused("changed after this worktree was created");
}

#[test]
fn a_setup_file_in_the_new_worktree_is_not_read() {
    isolated!("a_setup_file_in_the_new_worktree_is_not_read");
    let setup = Setup::new();
    fs::create_dir(setup.worktree.join(".cagents")).unwrap();
    fs::rename(
        setup.config(),
        setup.worktree.join(".cagents/worktree.toml"),
    )
    .unwrap();
    setup.refused("changed after this worktree was created");
}

#[test]
fn a_setup_file_that_cannot_be_read_starts_nothing() {
    isolated!("a_setup_file_that_cannot_be_read_starts_nothing");
    let setup = Setup::new();
    fs::write(setup.config(), "setup = [").unwrap();
    setup.refused("couldn't check the setup commands again");
}

#[test]
fn setup_commands_whose_trust_was_revoked_do_not_start() {
    isolated!("setup_commands_whose_trust_was_revoked_do_not_start");
    let setup = Setup::new();
    worktree_setup::untrust(&setup.primary, &CancellationToken::new()).unwrap();
    setup.refused("aren't trusted any more");

    // Nothing ran, so the first start is still to come.
    trust(&setup.primary);
    setup.start().unwrap();
    setup.ran_once();
}

#[test]
fn a_setup_command_with_anything_added_does_not_start() {
    isolated!("a_setup_command_with_anything_added_does_not_start");
    Setup::with(|launch, _| launch.arguments[1].push_str("; true"), None)
        .refused("changed after this worktree was created");
}

#[test]
fn a_setup_command_with_another_environment_does_not_start() {
    isolated!("a_setup_command_with_another_environment_does_not_start");
    Setup::with(
        |launch, _| {
            launch.environment.insert("ENV".into(), "/tmp/other".into());
        },
        None,
    )
    .refused("changed after this worktree was created");
    Setup::with(|launch, _| launch.unset_environment.clear(), None)
        .refused("changed after this worktree was created");
}

#[test]
fn setup_commands_do_not_start_outside_a_new_worktree() {
    isolated!("setup_commands_do_not_start_outside_a_new_worktree");
    Setup::with(
        |launch, primary| launch.working_directory = primary.to_owned(),
        None,
    )
    .refused("couldn't check the setup commands again");
}
