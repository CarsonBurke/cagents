//! Exercise the real provider owner and the daemon's final shutdown sequence.
use super::*;
use crate::{
    agent::Provider,
    chat::{Launch, NativeContinuity, Session},
    daemon::holder_registry::{self as registry, Kind},
    model::{HostIncarnation, HostSessionId, LaunchRecipe},
    upgrade::handoff::{Phase, Store},
};
use serde_json::{Value, json};
use std::{os::unix::fs::PermissionsExt, time::Duration};

const TEST: &str = "host::state::native_upgrade_tests::committed_upgrade_shutdown_preserves_real_native_owner_even_if_final_save_fails";
const MODE: &str = "CAGENTS_UPGRADE_NATIVE_TEST";
const THREAD: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const SUBAGENT: &str = "ffffffff-ffff-4fff-8fff-ffffffffffff";
const ROLLOUT_MISSING: &str = "no rollout found for thread id";

#[cfg(target_os = "macos")]
fn run_darwin_native_fixture(test: &str, mode: &str) {
    use crate::{host::fixture_test, process::CommandSpec};

    let fixture = fixture_test::root("cp.", std::path::Path::new("/private/tmp"));
    let root = fixture.path();
    for path in ["home/.codex", "project", "run", "bin"] {
        fs::create_dir_all(root.join(path)).unwrap();
    }
    fs::set_permissions(root.join("run"), fs::Permissions::from_mode(0o700)).unwrap();
    let executable = std::env::current_exe().unwrap();
    let command = fixture_test::exact(CommandSpec::new(&executable), test)
        .env(MODE, mode)
        .env("CAGENTS_UPGRADE_ROOT", root)
        .env("CAGENTS_UPGRADE_EXE", &executable)
        .env("HOME", root.join("home"))
        .env("CODEX_HOME", root.join("home/.codex"))
        .env("XDG_RUNTIME_DIR", root.join("run"))
        .env(crate::instance::DEVELOPMENT_INSTANCE_ENV, "pair")
        .timeout(Duration::from_secs(180));
    fixture_test::run(&command);
}

struct CloseFixtureChat<'a>(&'a SharedHost, ClientId, Option<TerminalId>);

impl Drop for CloseFixtureChat<'_> {
    fn drop(&mut self) {
        if let Some(chat_id) = self.2 {
            let _ = super::super::client::process_request(
                self.0,
                self.1,
                crate::terminal_ipc::ClientRequest::ChatClose { chat_id },
            );
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn update_impact_settles_a_lost_codex_holder_only_after_the_provider_exits() {
    let (provider_alive, durable) = match std::env::var(MODE).as_deref() {
        Ok("lost-holder-live") => (true, false),
        Ok("lost-durable-holder-live") => (true, true),
        Ok("lost-holder-ended") => (false, false),
        Ok("lost-durable-holder-ended") => (false, true),
        _ => {
            let test = thread::current().name().unwrap().to_owned();
            run_isolated(&test, "lost-holder-ended");
            run_isolated(&test, "lost-durable-holder-ended");
            run_isolated(&test, "lost-holder-live");
            run_isolated(&test, "lost-durable-holder-live");
            return;
        }
    };
    lost_codex_holder_fixture(provider_alive, durable, LostHolderObserver::UpdateImpact);
}

#[cfg(target_os = "linux")]
#[test]
fn session_inventory_settles_lost_codex_holder_after_observed_provider_exit() {
    if std::env::var(MODE).as_deref() != Ok("lost-holder-inventory") {
        let test = thread::current().name().unwrap().to_owned();
        run_isolated(&test, "lost-holder-inventory");
        return;
    }
    lost_codex_holder_fixture(true, false, LostHolderObserver::SessionInventory);
}

#[cfg(target_os = "linux")]
enum LostHolderObserver {
    UpdateImpact,
    SessionInventory,
}

/// What an update would say of the one conversation `host` has.
#[cfg(target_os = "linux")]
fn update_review(
    host: &SharedHost,
    chat_id: TerminalId,
) -> (
    crate::update::impact::Disposition,
    crate::update::impact::SessionCause,
) {
    let (response, _, _) = super::super::client::process_request(
        host,
        0,
        crate::terminal_ipc::ClientRequest::UpgradeImpact {
            policy: crate::update::impact::Policy::WhenIdle,
        },
    )
    .unwrap();
    let crate::terminal_ipc::ServerResponse::UpgradeImpact(impact) = response else {
        panic!("unexpected upgrade impact response: {response:?}");
    };
    let [session] = impact.sessions.as_slice() else {
        panic!("expected one conversation: {impact:?}");
    };
    assert_eq!(session.id, chat_id);
    (session.disposition, session.reason.clone())
}

/// Only the server ends in these, or only what stands beside it. The holder of
/// the server is cagents' own process, and is signalled only in the one where
/// both end.
#[cfg(target_os = "linux")]
#[test]
fn a_holder_ends_with_its_server_and_with_nothing_else() {
    let mode = match std::env::var(MODE) {
        Ok(mode) if mode.starts_with("server-") => mode,
        _ => {
            let test = thread::current().name().unwrap().to_owned();
            for mode in [
                "server-ends-idle",
                "server-ends-in-turn",
                "server-ends-asking-for-approval",
                "server-ends-with-a-queue",
                "server-ends-with-a-goal",
                "server-ends-with-a-goal-and-its-holder",
                "server-ends-after-its-connection",
                "server-ends-with-a-choice-unanswered",
                "server-ends-with-its-project-off",
                "server-ends-with-a-picked-mode",
                "server-ends-with-its-mode-unknown",
                "server-hangs-up",
                "server-hangs-up-idle",
                "server-hangs-up-with-a-subagent",
                "server-hangs-up-with-a-message-unanswered",
                "server-hangs-up-with-a-question",
                "server-hangs-up-and-ends",
                "server-hangs-up-with-a-goal",
                "server-hangs-up-with-its-mode-unknown",
                "server-is-closed-with-a-goal",
                "server-cannot-be-checked",
                "server-is-slow",
                "server-loses-its-launcher",
                "server-ends-in-an-update",
            ] {
                run_isolated(&test, mode);
            }
            return;
        }
    };
    codex_server_fixture(&mode);
}

#[cfg(target_os = "linux")]
fn codex_server_fixture(mode: &str) {
    use crate::daemon::PinnedProcess;
    use crate::update::impact::{Disposition, SessionCause};

    struct KillAll(Vec<PinnedProcess>);
    impl Drop for KillAll {
        fn drop(&mut self) {
            for process in &self.0 {
                let _ = process.signal(libc::SIGKILL);
            }
        }
    }
    const DESCRIPTORS: libc::rlim_t = 8;
    // Long enough for anything that follows a server's end to have happened.
    let settle = || thread::sleep(Duration::from_secs(1));

    let root = PathBuf::from(std::env::var_os("CAGENTS_UPGRADE_ROOT").unwrap());
    let program = install_provider(&root);
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("ended-server-fixture"),
        host_incarnation: HostIncarnation::new("source"),
        boot_id: crate::daemon::read_boot_id().unwrap(),
    };
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let host = Arc::new(HostLock::new(HostState::new(proof.clone())));
    host.lock().unwrap().register_client(0);
    let model = root.join("model.sqlite3");
    assert!(
        host.lock()
            .unwrap()
            .install_model(crate::host::model::Registry::at(&model).unwrap())
    );
    let mut source = provider_session(&root, &program, &proof);
    let environment = &mut source.launch.recipe.environment;
    environment.insert("CAGENTS_UPGRADE_NAMES_MODE".into(), "readOnly".into());
    let setting = match mode {
        "server-ends-asking-for-approval" => Some(("CAGENTS_UPGRADE_IN_TURN", "approval")),
        "server-ends-with-a-queue" => Some(("CAGENTS_UPGRADE_IN_TURN", "queue")),
        "server-ends-with-a-goal"
        | "server-ends-with-a-goal-and-its-holder"
        | "server-hangs-up-with-a-goal"
        | "server-is-closed-with-a-goal" => Some(("CAGENTS_UPGRADE_IN_TURN", "goal")),
        "server-ends-with-its-mode-unknown" | "server-hangs-up-with-its-mode-unknown" => {
            Some(("CAGENTS_UPGRADE_NAMES_MODE", "untrusted"))
        }
        "server-ends-after-its-connection" => Some(("CAGENTS_UPGRADE_DROP_SOCKET", "working")),
        "server-ends-with-a-choice-unanswered"
        | "server-ends-with-its-project-off"
        | "server-ends-with-a-picked-mode"
        | "server-hangs-up"
        | "server-hangs-up-and-ends" => Some(("CAGENTS_UPGRADE_NAMES_MODE", "dangerFullAccess")),
        "server-cannot-be-checked" => Some(("CAGENTS_UPGRADE_DROP_SOCKET", "1")),
        "server-loses-its-launcher" => Some(("CAGENTS_UPGRADE_LAUNCHER", "1")),
        _ => None,
    };
    if let Some((name, value)) = setting {
        environment.insert(name.into(), value.into());
    }
    if mode.starts_with("server-hangs-up") {
        let then = match mode {
            "server-hangs-up-idle" => "idle",
            "server-hangs-up-with-a-subagent" => "subagent",
            "server-hangs-up-with-a-message-unanswered" => "unanswered",
            "server-hangs-up-with-a-question" => "question",
            "server-hangs-up-and-ends" => "ends",
            _ => "stays",
        };
        environment.insert("CAGENTS_UPGRADE_HANGS_UP".into(), then.into());
    }
    // Keeps the lowest descriptors taken, for the limit set below.
    let _taken: Vec<fs::File> = (0..DESCRIPTORS)
        .map(|_| fs::File::open("/dev/null").unwrap())
        .collect();
    let chat_id = source.id;
    super::super::chat::start_execution(
        &host,
        0,
        source,
        Arc::new(crate::chat::protocol::ExecutionContext::default()),
    )
    .unwrap();
    let _close = CloseFixtureChat(&host, 0, Some(chat_id));
    let handle = host.lock().unwrap().chats[&chat_id].handle();
    wait_durable(&handle);
    let permission_mode = handle.permission_mode().expect("the server named its mode");
    let _picks = (mode == "server-ends-with-a-picked-mode").then(|| {
        let record = root.join("chats.sqlite3");
        let (chats, writer) = crate::host::unfinished::Handle::at(&record).unwrap();
        chats.pick_mode(chat_id, THREAD, "yolo");
        host.services().set_unfinished(Some(chats));
        writer
    });
    let directory = registry::directory(Kind::Native).unwrap();
    let socket = registry::socket(&directory, chat_id);
    let record = registry::evidence(&socket, Kind::Native).unwrap().unwrap();
    let pin = |pid: i32| PinnedProcess::open(pid as u32).unwrap();
    let holder = pin(record.holder.pid);
    let launcher = pin(record.root.pid);
    let server = if mode == "server-loses-its-launcher" {
        let pid = fs::read_to_string(root.join("server-pid")).unwrap();
        let pid = pid.trim().parse().unwrap();
        assert_ne!(pid, record.root.pid);
        pin(pid)
    } else {
        pin(record.root.pid)
    };
    let _processes = KillAll(vec![
        pin(record.holder.pid),
        pin(record.root.pid),
        pin(server.pid() as i32),
    ]);
    let send = |text: &str, mode| {
        handle.command(crate::chat::Command::Prompt {
            text: text.into(),
            attachments: Vec::new(),
            mode,
        })
    };
    let prompt = |text: &str| send(text, crate::chat::PromptMode::Send).unwrap();
    // The server goes on, without saying whether it took the message.
    let disconnect = || {
        let unanswered = send(
            "Disconnect the fixture socket",
            crate::chat::PromptMode::Send,
        )
        .unwrap_err();
        assert!(
            crate::chat::failure::unacknowledged(&unanswered),
            "{unanswered}"
        );
    };
    let shows = |what: &dyn Fn(&crate::chat::Snapshot) -> bool, failure: &str| {
        wait_until(
            || {
                handle
                    .snapshot(None)
                    .is_some_and(|snapshot| what(&snapshot))
            },
            failure,
        );
    };
    let unsettled = (Disposition::Blocked, SessionCause::UnsettledProvider);
    let stays = || {
        settle();
        assert!(!holder.exited().unwrap(), "the holder ended");
        assert_eq!(
            registry::execution_record(&socket).unwrap().as_ref(),
            Some(&record)
        );
    };
    let runs_on = || {
        stays();
        assert!(!server.exited().unwrap(), "the server was ended");
        assert!(!handle.is_completed());
        assert_eq!(handle.failure(), None);
    };

    let takes_a_goal = || {
        prompt(FIRST_MESSAGE);
        shows(
            &|snapshot| format!("{:?}", snapshot.items).contains("Finish the fixture"),
            "the goal was not shown",
        );
        wait_until(|| !handle.update_activity().0, "the turn did not end");
    };

    let leaves_work = || {
        let pid = fs::read_to_string(root.join("work-pid")).unwrap();
        KillAll(vec![pin(pid.trim().parse().unwrap())])
    };
    let mut left_work = None;

    match mode {
        "server-ends-idle" => {}
        "server-ends-in-turn" => {
            prompt(HELD_PROMPT);
            wait_until(|| handle.update_activity().0, "the turn did not start");
        }
        "server-ends-asking-for-approval" => {
            prompt(HELD_PROMPT);
            shows(
                &|snapshot| !snapshot.requests.is_empty(),
                "nothing was asked",
            );
        }
        "server-ends-with-a-goal" | "server-ends-with-a-goal-and-its-holder" => {
            prompt(HELD_PROMPT);
            let said = "Finish the fixture";
            shows(
                &|snapshot| format!("{:?}", snapshot.items).contains(said),
                "the goal was not shown",
            );
            if mode == "server-ends-with-a-goal-and-its-holder" {
                assert!(holder.signal(libc::SIGKILL).unwrap());
                wait_until(|| holder.exited().unwrap(), "the holder did not exit");
                assert!(!server.exited().unwrap(), "the server was ended");
            }
        }
        "server-ends-with-a-queue" => {
            prompt(HELD_PROMPT);
            wait_until(|| handle.update_activity().0, "the turn did not start");
            shows(
                &|snapshot| !snapshot.queued_messages.is_empty(),
                "the message was not queued",
            );
        }
        "server-ends-after-its-connection" => {
            disconnect();
            shows(&|snapshot| snapshot.exited, "the chat worker did not stop");
            stays();
            assert!(!server.exited().unwrap(), "the server was ended");
            assert_eq!(update_review(&host, chat_id), unsettled);
            left_work = Some(leaves_work());
        }
        "server-ends-with-a-choice-unanswered" | "server-ends-with-its-mode-unknown" => {
            let shown = if mode == "server-ends-with-its-mode-unknown" {
                "untrusted/workspace-write"
            } else {
                "yolo"
            };
            assert_eq!(permission_mode, shown);
            // The connection goes before the answer.
            let _ = handle.command(crate::chat::Command::SetPermissionMode {
                mode: "readOnly".into(),
            });
            shows(&|snapshot| snapshot.exited, "the chat worker did not stop");
            stays();
            assert!(!server.exited().unwrap(), "the server was ended");
        }
        "server-hangs-up"
        | "server-hangs-up-and-ends"
        | "server-hangs-up-with-a-goal"
        | "server-hangs-up-with-its-mode-unknown" => {
            // Another mode than the one it has. Before a narrower one the goal
            // would be paused, so that nothing was left to go on.
            let mut chosen = "readOnly";
            if mode == "server-hangs-up-with-a-goal" {
                takes_a_goal();
                chosen = "yolo";
            }
            // It closes the connection in order instead of answering.
            let _ = handle.command(crate::chat::Command::SetPermissionMode {
                mode: chosen.into(),
            });
            shows(&|snapshot| snapshot.exited, "the chat worker did not stop");
            // One that runs on is ended with its holder.
            wait_until(|| server.exited().unwrap(), "the server did not exit");
        }
        // Nothing is under way or unanswered, but a command was left running.
        "server-hangs-up-idle" => {
            prompt(FIRST_MESSAGE);
            wait_until(
                || {
                    handle.check_update_readiness()
                        == Ok(crate::chat::runtime::UpdateReadiness::Idle)
                },
                "the turn did not end",
            );
            left_work = Some(leaves_work());
            fs::write(root.join("hang-up"), "").unwrap();
            shows(&|snapshot| snapshot.exited, "the chat worker did not stop");
            wait_until(|| server.exited().unwrap(), "the server did not exit");
        }
        // Codex may still be working on any of these, though no turn is shown.
        "server-hangs-up-with-a-subagent"
        | "server-hangs-up-with-a-message-unanswered"
        | "server-hangs-up-with-a-question" => {
            if mode == "server-hangs-up-with-a-subagent" {
                prompt(FIRST_MESSAGE);
                shows(
                    &|snapshot| {
                        !snapshot.busy && snapshot.subagents.iter().any(|agent| agent.is_live())
                    },
                    "the subagent did not outlast the turn",
                );
                fs::write(root.join("hang-up"), "").unwrap();
            } else if mode == "server-hangs-up-with-a-question" {
                prompt(FIRST_MESSAGE);
                shows(
                    &|snapshot| !snapshot.busy && !snapshot.requests.is_empty(),
                    "the question did not outlast the turn",
                );
                fs::write(root.join("hang-up"), "").unwrap();
            } else {
                disconnect();
            }
            shows(&|snapshot| snapshot.exited, "the chat worker did not stop");
            stays();
            assert!(!server.exited().unwrap(), "the server was ended");
            assert_eq!(update_review(&host, chat_id), unsettled);
            return;
        }
        // cagents ends this one itself, which holds nothing back.
        "server-is-closed-with-a-goal" => {
            takes_a_goal();
            handle.close().unwrap();
            wait_until(|| server.exited().unwrap(), "the server did not exit");
            assert_eq!(handle.failure(), None);
            assert_eq!(
                update_review(&host, chat_id),
                (Disposition::Resumes, SessionCause::ProviderEnded)
            );
            return;
        }
        // The project's own file can have set the mode while it was on, unless
        // somebody picked it.
        "server-ends-with-its-project-off" | "server-ends-with-a-picked-mode" => {
            assert_eq!(permission_mode, "yolo");
            let project = root.join("project").canonicalize().unwrap();
            fs::create_dir(project.join(".codex")).unwrap();
            fs::write(
                project.join(".codex/config.toml"),
                "approval_policy = \"never\"\nsandbox_mode = \"danger-full-access\"\n",
            )
            .unwrap();
            let mut settings = crate::settings::AppSettings::default();
            settings
                .project_trust
                .insert(project.to_str().unwrap().to_owned(), false);
            let path = crate::instance::settings_path().unwrap();
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            crate::settings::save(&path, &settings).unwrap();
        }
        // Nothing can be opened, so nothing says that the server runs on.
        "server-cannot-be-checked" => {
            let mut limit = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            // SAFETY: the limit is valid for both calls, and this process runs
            // only this test.
            assert_eq!(
                unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) },
                0
            );
            let lowered = libc::rlimit {
                rlim_cur: DESCRIPTORS,
                ..limit
            };
            // SAFETY: as above.
            assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &lowered) }, 0);
            let checkable = fs::File::open("/proc/self/stat").is_ok();
            disconnect();
            shows(&|snapshot| snapshot.exited, "the chat worker did not stop");
            settle();
            // SAFETY: as above.
            assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
            assert!(!checkable, "processes could still be inspected");
            stays();
            assert!(!server.exited().unwrap(), "the server was ended");
            assert!(handle.native_exit_pending(), "the server counts as ended");
            assert_eq!(update_review(&host, chat_id), unsettled);
            return;
        }
        "server-is-slow" => {
            assert!(server.signal(libc::SIGSTOP).unwrap());
            // It answers for the message only once it goes on.
            thread::scope(|scope| {
                scope.spawn(|| prompt(FIRST_MESSAGE));
                runs_on();
                assert!(server.signal(libc::SIGCONT).unwrap());
            });
            let answered = fixture_input_log(&root, THREAD);
            wait_until(|| answered.exists(), "the slow server did not go on");
            runs_on();
            return;
        }
        "server-loses-its-launcher" => {
            assert!(launcher.signal(libc::SIGKILL).unwrap());
            wait_until(|| launcher.exited().unwrap(), "the launcher did not exit");
            runs_on();
        }
        "server-ends-in-an-update" => {
            handle.preserve_for_restart().unwrap();
            assert!(server.signal(libc::SIGKILL).unwrap());
            wait_until(|| server.exited().unwrap(), "the server did not exit");
            // The next daemon learns from this how the server ended.
            let note = registry::exit_note(&directory, chat_id);
            wait_until(|| note.exists(), "the holder did not note the end");
            handle.settle_lost_native_owner();
            stays();
            assert!(note.exists());
            return;
        }
        _ => panic!("unknown case {mode}"),
    }

    // One that is force-stopped takes its commands along.
    let end = if left_work.is_some() {
        libc::SIGTERM
    } else {
        libc::SIGKILL
    };
    if !mode.starts_with("server-hangs-up") {
        assert!(server.signal(end).unwrap());
    }
    // Codex would go on by itself in these once the chat is open again, or
    // would do so in a mode nobody can tell.
    let blocks = matches!(
        mode,
        "server-ends-with-a-queue"
            | "server-ends-with-a-goal"
            | "server-ends-with-a-goal-and-its-holder"
            | "server-ends-after-its-connection"
            | "server-ends-with-its-mode-unknown"
            | "server-hangs-up-with-a-goal"
            | "server-hangs-up-with-its-mode-unknown"
    );
    if blocks {
        // Until its worker notices the end, the chat goes on as before.
        wait_until(
            || handle.worker_stopped(),
            "the chat did not notice that its server ended",
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let review = update_review(&host, chat_id);
            assert_eq!(review, unsettled);
            // A chat that lost its connection has completed before.
            if handle.is_completed() && !handle.native_exit_pending() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the chat was not settled: mode={mode}, review={review:?}, \
                 native_exit_pending={}, is_completed={}, may_begin_when_reopened={}, \
                 native_continuity={:?}, failure={:?}",
                handle.native_exit_pending(),
                handle.is_completed(),
                handle.may_begin_when_reopened(),
                handle.native_continuity(),
                handle.failure(),
            );
            thread::sleep(Duration::from_millis(10));
        }
    } else {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let review = update_review(&host, chat_id);
            if review == (Disposition::Resumes, SessionCause::ProviderEnded)
                && !handle.native_exit_pending()
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the update still counts on a server that ended: mode={mode}, \
                 review={review:?}, native_exit_pending={}, is_completed={}, \
                 may_begin_when_reopened={}, native_continuity={:?}, failure={:?}",
                handle.native_exit_pending(),
                handle.is_completed(),
                handle.may_begin_when_reopened(),
                handle.native_continuity(),
                handle.failure(),
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
    wait_until(
        || holder.exited().unwrap(),
        "the holder outlived its server",
    );
    assert!(handle.is_completed() && !handle.native_exit_pending());
    if blocks {
        assert_eq!(update_review(&host, chat_id), unsettled);
    }
    assert!(
        !handle.update_activity().0,
        "its turn still counts as running"
    );
    assert_eq!(handle.native_continuity(), NativeContinuity::ReconnectOnly);
    let failure = handle.failure().expect("the chat doesn't say it stopped");
    let says = match mode {
        "server-hangs-up"
        | "server-hangs-up-idle"
        | "server-hangs-up-with-a-goal"
        | "server-hangs-up-with-its-mode-unknown" => "Codex closed its connection to this chat",
        _ => crate::chat::failure::PROVIDER_EXITED,
    };
    assert!(failure.starts_with(says), "{failure}");
    let snapshot = handle.snapshot(None).unwrap();
    assert!(
        snapshot
            .error
            .as_ref()
            .is_some_and(|error| error.starts_with(&failure))
    );
    assert!(
        !snapshot
            .items
            .iter()
            .any(|item| item.content.status().is_some_and(|status| status.is_live())),
        "a step still counts as running"
    );
    assert!(registry::execution_record(&socket).unwrap().is_none());
    if let Some(work) = &left_work {
        let stopped = Some(crate::chat::ToolStatus::Stopped);
        assert!(
            mode == "server-hangs-up-idle"
                || snapshot
                    .items
                    .iter()
                    .any(|item| item.content.status() == stopped),
            "its step was not shown"
        );
        assert!(!work.0[0].exited().unwrap(), "its command was stopped");
    }

    if blocks || mode == "server-ends-idle" {
        super::super::client::process_request(
            &host,
            0,
            crate::terminal_ipc::ClientRequest::ChatClose { chat_id },
        )
        .unwrap();
        assert!(!host.lock().unwrap().chats.contains_key(&chat_id));
    } else {
        let checkpoint = root.join("checkpoint");
        let capability = host
            .lock()
            .unwrap()
            .shutdown_preflight(Instant::now())
            .unwrap()
            .capability;
        prepare_upgrade_with_policy(&host, capability, false, None, || Store::open(&checkpoint))
            .unwrap();
        let prepared = Store::open(&checkpoint).unwrap().load().unwrap();
        assert!(prepared.is_none_or(|prepared| prepared.chats.is_empty()));
        super::super::finish_chat_shutdown(&host).unwrap();
        // Codex may open it again in another mode, so nothing begins there
        // before it has the last one the person chose, or the person's own
        // where the project that is off allows more.
        let owed = crate::host::model::Registry::at(&model)
            .unwrap()
            .owed_modes()
            .unwrap();
        let left = if mode == "server-ends-with-a-picked-mode" {
            "yolo"
        } else {
            "readOnly"
        };
        assert_eq!(owed.get(THREAD).map(String::as_str), Some(left));
    }
    let launches = fs::read_to_string(root.join("provider-launches")).unwrap();
    assert_eq!(launches.lines().count(), 1, "the server was started again");
}

#[cfg(target_os = "linux")]
fn lost_codex_holder_fixture(provider_alive: bool, durable: bool, observer: LostHolderObserver) {
    use crate::agent_execution::{Authority, Operation, Reply, directory::Scope};
    use crate::daemon::PinnedProcess;
    use crate::terminal_ipc::{ClientRequest, ServerResponse};
    use crate::update::impact::{Disposition, SessionCause};

    let inventory_only = matches!(observer, LostHolderObserver::SessionInventory);
    // The isolated test owns the orphan's wait and holds the zombie until
    // after the daemon has published its exit.
    assert_eq!(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) }, 0);
    let root = PathBuf::from(std::env::var_os("CAGENTS_UPGRADE_ROOT").unwrap());
    let program = install_provider(&root);
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("lost-holder-fixture"),
        host_incarnation: HostIncarnation::new("source"),
        boot_id: crate::daemon::read_boot_id().unwrap(),
    };
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let host = Arc::new(HostLock::new(HostState::new(proof.clone())));
    host.lock().unwrap().register_client(0);
    if inventory_only {
        assert!(
            host.lock().unwrap().install_model(
                crate::host::model::Registry::at(&root.join("model.sqlite3")).unwrap()
            )
        );
    }
    let mut source = provider_session(&root, &program, &proof);
    if !durable {
        source
            .launch
            .recipe
            .environment
            .insert("CAGENTS_UPGRADE_CODEX_VERSION".into(), "unnamed".into());
    }
    if provider_alive {
        source
            .launch
            .recipe
            .environment
            .insert("CAGENTS_UPGRADE_DROP_SOCKET".into(), "1".into());
    }
    let chat_id = source.id;
    super::super::chat::start_execution(
        &host,
        0,
        source,
        Arc::new(crate::chat::protocol::ExecutionContext::default()),
    )
    .unwrap();
    let _close = CloseFixtureChat(&host, 0, Some(chat_id));
    let handle = host.lock().unwrap().chats[&chat_id].handle();
    wait_until(
        || {
            handle.confirmed_session_id().as_deref() == Some(THREAD)
                && handle.check_update_readiness()
                    == Ok(crate::chat::runtime::UpdateReadiness::Idle)
        },
        "the original chat did not become idle",
    );
    assert_eq!(handle.native_continuity().retains_provider(), durable);
    let directory = registry::directory(Kind::Native).unwrap();
    let socket = registry::socket(&directory, chat_id);
    let record = registry::evidence(&socket, Kind::Native).unwrap().unwrap();
    let pin = |identity: &registry::Process| {
        let pin = PinnedProcess::open(identity.pid as u32).unwrap();
        assert_eq!(registry::Process::read(identity.pid).unwrap(), *identity);
        pin
    };
    let holder = pin(&record.holder);
    let provider = pin(&record.root);
    assert!(holder.signal(libc::SIGKILL).unwrap());
    wait_until(|| holder.exited().unwrap(), "the holder did not exit");
    struct Orphan(PinnedProcess, i32);
    impl Drop for Orphan {
        fn drop(&mut self) {
            let _ = self.0.signal(libc::SIGKILL);
            while unsafe { libc::waitpid(self.1, std::ptr::null_mut(), 0) } < 0
                && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
            {
            }
        }
    }
    let provider = Orphan(provider, record.root.pid);
    let inventory = || {
        let (response, _, _) = super::super::client::process_request(
            &host,
            0,
            ClientRequest::Agent {
                authority: Authority::default(),
                operation: Operation::Context {
                    scope: Scope::All,
                    standing: true,
                },
            },
        )
        .unwrap();
        let ServerResponse::Agent(Reply::Context(context)) = response else {
            panic!("unexpected sessions response: {response:?}");
        };
        context
            .into_sessions()
            .sessions
            .into_iter()
            .find(|member| member.session.id == chat_id)
            .map(|member| member.exited)
    };
    let review = || update_review(&host, chat_id);
    if provider_alive {
        // Codex went away without saying whether it took the message.
        let unanswered = handle
            .command(crate::chat::Command::Prompt {
                text: "Disconnect the fixture socket".into(),
                attachments: Vec::new(),
                mode: crate::chat::PromptMode::Send,
            })
            .unwrap_err();
        assert!(
            crate::chat::failure::unacknowledged(&unanswered),
            "{unanswered}"
        );
        wait_until(
            || {
                handle
                    .snapshot(None)
                    .is_some_and(|snapshot| snapshot.exited)
            },
            "the chat worker did not stop after its socket closed",
        );
        if inventory_only {
            assert_eq!(inventory(), Some(false));
        } else {
            assert_eq!(
                review(),
                (Disposition::Blocked, SessionCause::UnsettledProvider)
            );
        }
        assert!(!provider.0.exited().unwrap());
        assert_eq!(
            registry::execution_record(&socket).unwrap().as_ref(),
            Some(&record)
        );
    }
    let lifecycle_wait = inventory_only.then(|| {
        let mut lifecycle = super::super::lifecycle::Lifecycle::new();
        wait_until(
            || {
                lifecycle.maintain(&host, true);
                lifecycle.waiting_holders().len() == 1
            },
            "lifecycle did not watch the surviving provider",
        );
        let listener = std::os::unix::net::UnixListener::bind(root.join("wait.sock")).unwrap();
        // Drain any worker wake already queued. The listener stays quiet.
        crate::daemon::wait_for_activity_until(&listener, Some(Instant::now()), &[]).unwrap();
        (lifecycle, listener)
    });
    assert!(provider.0.signal(libc::SIGKILL).unwrap());
    if let Some((mut lifecycle, listener)) = lifecycle_wait {
        let deadline = Instant::now() + Duration::from_secs(10);
        crate::daemon::wait_for_activity_until(
            &listener,
            Some(deadline),
            lifecycle.waiting_holders(),
        )
        .unwrap();
        assert!(
            Instant::now() < deadline,
            "provider exit did not wake lifecycle"
        );
        assert!(provider.0.exited().unwrap());
        lifecycle.maintain(&host, true);
        assert_ne!(
            inventory(),
            Some(false),
            "session inventory still lists the exact exited provider as live"
        );
    } else {
        wait_until(|| provider.0.exited().unwrap(), "the provider did not exit");
        // What a server did in a turn after its connection was lost isn't
        // known, and Codex would go on with that by itself.
        let settled = if provider_alive {
            (Disposition::Blocked, SessionCause::UnsettledProvider)
        } else {
            (Disposition::Resumes, SessionCause::ProviderEnded)
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let current = review();
            if current == settled && !handle.native_exit_pending() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "update impact never settled the exact exited provider: \
                 provider_alive={provider_alive}, durable={durable}, review={current:?}, \
                 native_exit_pending={}, is_completed={}, may_begin_when_reopened={}, \
                 native_continuity={:?}, failure={:?}",
                handle.native_exit_pending(),
                handle.is_completed(),
                handle.may_begin_when_reopened(),
                handle.native_continuity(),
                handle.failure(),
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
    assert!(handle.is_completed());
    assert_eq!(handle.native_continuity(), NativeContinuity::ReconnectOnly);
    assert_eq!(
        registry::Process::read(record.root.pid).unwrap(),
        record.root
    );
    assert!(registry::execution_record(&socket).unwrap().is_none());
}

#[cfg(target_os = "macos")]
#[test]
fn paired_codex_close_prepares_floor_resume_with_exact_receipts() {
    use crate::host::upgrade_inspect::{CodexExecution, codex_execution};
    use crate::terminal_ipc::{ClientRequest, ServerResponse};
    use std::io;

    const PAIRED_TEST: &str = "host::state::native_upgrade_tests::paired_codex_close_prepares_floor_resume_with_exact_receipts";
    if std::env::var(MODE).as_deref() != Ok("paired-floor") {
        run_darwin_native_fixture(PAIRED_TEST, "paired-floor");
        return;
    }

    let root = std::path::PathBuf::from(std::env::var_os("CAGENTS_UPGRADE_ROOT").unwrap());
    let program = install_provider(&root);
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("paired-floor-fixture"),
        host_incarnation: HostIncarnation::new("source"),
        boot_id: crate::daemon::read_boot_id().unwrap(),
    };
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let mut state = HostState::new(proof.clone());
    state.enable_holder_recovery();
    let host = Arc::new(HostLock::new(state));
    host.lock().unwrap().register_client(1);
    let source = provider_session(&root, &program, &proof);
    let chat_id = source.id;
    super::super::chat::start_execution(
        &host,
        1,
        source,
        Arc::new(crate::chat::protocol::ExecutionContext::default()),
    )
    .unwrap();
    let mut close_source = CloseFixtureChat(&host, 1, Some(chat_id));
    let handle = host.lock().unwrap().chats[&chat_id].handle();
    wait_durable(&handle);

    let (view, _, _) = super::super::client::process_request(
        &host,
        1,
        ClientRequest::ChatReturnTerminal { chat_id },
    )
    .unwrap();
    let ServerResponse::ChatTerminal {
        session: terminal, ..
    } = view
    else {
        panic!("expected the registered terminal view, got {view:?}");
    };
    wait_until(
        || root.join("console-ready").is_file(),
        "the fixture did not start the paired CLI in its PTY",
    );
    let (issued, terminal_owner) = {
        let state = host.lock().unwrap();
        (
            state.chats[&chat_id].current_session(),
            state.terminals[&terminal.id]
                .handle
                .holder_identity()
                .unwrap()
                .clone(),
        )
    };
    assert_eq!(issued.terminal.as_deref(), Some(&terminal));
    assert!(terminal_owner.root.is_current());
    let native_directory = registry::directory(Kind::Native).unwrap();
    let native_control = registry::socket(&native_directory, chat_id);
    let native_owner = registry::evidence(&native_control, Kind::Native)
        .unwrap()
        .unwrap();
    let listener = issued.recorded_codex_socket().unwrap();
    assert_eq!(
        listener,
        issued.owned_codex_listener.as_ref().unwrap().socket
    );
    assert!(fs::symlink_metadata(&listener).is_ok());
    let paired_listener = crate::chat::recorded_codex_socket(&terminal.launch).unwrap();
    assert!(fs::symlink_metadata(&paired_listener).is_ok());

    let (closed, _, _) =
        super::super::client::process_request(&host, 1, ClientRequest::ChatClose { chat_id })
            .unwrap();
    let ServerResponse::ChatClosed { snapshot, .. } = closed else {
        panic!("expected an ordinary close, got {closed:?}");
    };
    close_source.2 = None;
    drop(close_source);
    wait_until(
        || !native_owner.holder.is_current() && !terminal_owner.holder.is_current(),
        "original holders survived close",
    );
    assert!(!native_owner.root.is_current());
    assert!(!terminal_owner.root.is_current());
    for path in [&native_control, &listener, &paired_listener] {
        assert_eq!(
            fs::symlink_metadata(path).unwrap_err().kind(),
            io::ErrorKind::NotFound,
            "{}",
            path.display()
        );
    }
    let source_receipt = crate::chat::native_holder::closed_source(&issued, &proof).unwrap();
    let (closed_owner, paired_closed) =
        source_receipt.expect("missing receipt for the issued pair");
    assert_eq!(closed_owner, native_owner);
    assert!(
        paired_closed,
        "native receipt did not settle its registered terminal"
    );
    assert!(
        crate::chat::native_holder::inspect_closed_source(&issued, &proof.boot_id).unwrap(),
        "native holder published only scoped close evidence"
    );
    assert_eq!(
        codex_execution(&issued, &proof.boot_id),
        CodexExecution::Ended
    );

    let mut floor =
        crate::upgrade::floor::Record::new(proof.clone(), vec![issued.clone()], vec![terminal.id]);
    floor
        .snapshots
        .push(crate::upgrade::floor::StoppedSnapshot {
            source: issued.clone(),
            snapshot,
            limitation: None,
        });
    floor.save().unwrap();
    drop(handle);
    drop(host);
    drop(lease);
    let proof = HostSessionProof {
        host_incarnation: HostIncarnation::new("successor"),
        ..proof
    };
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let host = Arc::new(HostLock::new(HostState::new(proof)));
    host.lock().unwrap().register_client(1);
    let resume = || {
        super::super::client::process_request(
            &host,
            1,
            ClientRequest::ChatPrepareResume {
                source: issued.clone(),
            },
        )
    };
    let receipt = crate::terminal::holder::directory().unwrap().join(format!(
        "{}-{}-{}.closed",
        terminal.id, terminal_owner.holder.pid, terminal_owner.holder.start
    ));
    let withheld = receipt.with_extension("withheld");
    fs::rename(&receipt, &withheld).unwrap();
    let rejected = resume();
    fs::rename(withheld, receipt).unwrap();
    assert!(
        rejected
            .unwrap_err()
            .message
            .contains("console's end could not be proved")
    );

    let set_close_scope = |scope: &str| {
        let ledger = native_directory.join("close-receipts.sqlite");
        let connection = rusqlite::Connection::open_with_flags(
            crate::secure_file::sqlite_path(&ledger),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .unwrap();
        assert_eq!(
            connection
                .execute(
                    "UPDATE receipts SET scope = ?1 WHERE terminal = ?2 AND pid = ?3 AND start = ?4",
                    rusqlite::params![
                        scope,
                        chat_id.to_string(),
                        native_owner.holder.pid,
                        native_owner.holder.start.to_be_bytes()
                    ],
                )
                .unwrap(),
            1
        );
    };
    set_close_scope("spared");
    let rejected = resume();
    set_close_scope("closed");
    assert!(
        rejected
            .unwrap_err()
            .message
            .contains("exact close receipt is unavailable")
    );

    let (prepared, _, _) = resume().unwrap();
    let ServerResponse::ChatResumePrepared { session } = prepared else {
        panic!("expected a new allocation for the same conversation, got {prepared:?}");
    };
    assert_ne!(session.id, chat_id);
    assert_eq!(session.launch.session_id.as_deref(), Some(THREAD));
    assert!(
        session.terminal.is_none()
            && session.owned_codex_listener.is_none()
            && session.proof.is_none()
    );
    let resumed_id = session.id;
    let (resumed, _, _) = super::super::client::process_request(
        &host,
        1,
        ClientRequest::ChatStart {
            session,
            source: None,
            terminate_source: false,
            execution_environment: Default::default(),
        },
    )
    .unwrap();
    let mut close_resumed = CloseFixtureChat(&host, 1, Some(resumed_id));
    assert!(matches!(resumed, ServerResponse::ChatAttached { .. }));
    let resumed_handle = host.lock().unwrap().chats[&resumed_id].handle();
    wait_durable(&resumed_handle);
    let current_proof = host.lock().unwrap().proof().clone();
    assert_eq!(
        crate::chat::native_holder::closed_source(&issued, &current_proof).unwrap(),
        Some((native_owner, true)),
        "a saved predecessor can still retry after the successor starts"
    );
    let resumed_control = registry::socket(&native_directory, resumed_id);
    let resumed_owner = registry::evidence(&resumed_control, Kind::Native)
        .unwrap()
        .unwrap();
    let (closed, _, _) = super::super::client::process_request(
        &host,
        1,
        ClientRequest::ChatClose {
            chat_id: resumed_id,
        },
    )
    .unwrap();
    assert!(matches!(closed, ServerResponse::ChatClosed { .. }));
    close_resumed.2 = None;
    wait_until(
        || !resumed_owner.holder.is_current() && !resumed_owner.root.is_current(),
        "the resumed fixture provider survived close",
    );
}

#[cfg(target_os = "macos")]
#[test]
fn darwin_ordinary_upgrade_restarts_nonretained_codex() {
    verify_darwin_confirmed_codex_restart("nonretained-restart", false);
}

#[cfg(target_os = "macos")]
#[test]
fn darwin_confirmed_upgrade_restarts_a_forked_nonretained_codex() {
    verify_darwin_confirmed_codex_restart("forked-nonretained-restart", true);
}

#[cfg(target_os = "macos")]
fn verify_darwin_confirmed_codex_restart(mode: &str, original_forks: bool) {
    use crate::host::upgrade_inspect::{
        CodexExecution, ExecutionEnd, codex_execution, execution_end,
    };
    use crate::terminal_ipc::{ClientRequest, ServerResponse};
    use std::os::fd::AsRawFd;

    if std::env::var(MODE).as_deref() != Ok(mode) {
        run_darwin_native_fixture(thread::current().name().unwrap(), mode);
        return;
    }

    let root = PathBuf::from(std::env::var_os("CAGENTS_UPGRADE_ROOT").unwrap());
    let program = install_provider(&root);
    if original_forks {
        let script = fs::read_to_string(&program).unwrap();
        let launch = "exec \"$CAGENTS_UPGRADE_EXE\"";
        let fork_once = "if [ ! -e \"$CAGENTS_UPGRADE_ROOT/original-launch-forked\" ]; then
  /usr/bin/true
  : > \"$CAGENTS_UPGRADE_ROOT/original-launch-forked\"
fi";
        assert_eq!(script.matches(launch).count(), 1);
        fs::write(
            &program,
            script.replace(launch, &format!("{fork_once}\n{launch}")),
        )
        .unwrap();
    }
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let original = HostSessionProof {
        host_session_id: HostSessionId::new("nonretained-fixture"),
        host_incarnation: HostIncarnation::new("source"),
        boot_id: crate::daemon::read_boot_id().unwrap(),
    };
    let lease = crate::daemon::HostLease::acquire(&paths, &original).unwrap();
    let host = Arc::new(HostLock::new(HostState::new(original.clone())));
    host.lock().unwrap().register_client(0);
    let mut source = provider_session(&root, &program, &original);
    source
        .launch
        .recipe
        .environment
        .insert("CAGENTS_UPGRADE_CODEX_VERSION".into(), "unnamed".into());
    source
        .launch
        .recipe
        .environment
        .insert("CAGENTS_UPGRADE_EXPECT_RESUME".into(), THREAD.into());
    let chat_id = source.id;
    let listener = source.recorded_codex_socket().unwrap();
    super::super::chat::start_execution(
        &host,
        0,
        source,
        Arc::new(crate::chat::protocol::ExecutionContext::default()),
    )
    .unwrap();
    let mut close_source = CloseFixtureChat(&host, 0, Some(chat_id));
    let handle = host.lock().unwrap().chats[&chat_id].handle();
    wait_until(
        || {
            if let Some(error) = handle.failure() {
                panic!(
                    "non-retained fixture provider failed: {error}; {:?}",
                    handle.snapshot(None).and_then(|state| state.error)
                );
            }
            handle.confirmed_session_id().as_deref() == Some(THREAD)
                && handle.check_update_readiness()
                    == Ok(crate::chat::runtime::UpdateReadiness::Idle)
        },
        "the original non-retained chat did not become idle",
    );
    assert_eq!(handle.native_continuity(), NativeContinuity::ReconnectOnly);
    let native = registry::directory(Kind::Native).unwrap();
    let control = registry::socket(&native, chat_id);
    let owner = || registry::evidence(&control, Kind::Native).unwrap().unwrap();
    let previous_owner = owner();
    let impact =
        super::update::inspect(&host, crate::update::impact::Policy::WhenIdle, true).unwrap();
    let (prepared, _, shutdown) = super::super::client::process_request(
        &host,
        0,
        ClientRequest::PrepareConfirmedUpgrade {
            impact,
            relaunch_agents: false,
        },
    )
    .unwrap();
    assert!(shutdown && matches!(prepared, ServerResponse::UpgradePrepared { .. }));
    super::super::finish_chat_shutdown(&host).unwrap();
    close_source.2 = None;
    drop(close_source);
    wait_until(
        || !previous_owner.holder.is_current() && !previous_owner.root.is_current(),
        "the original holder and provider did not exit",
    );
    assert!(!control.exists() && !listener.exists());
    let holder = &previous_owner.holder;
    for suffix in ["closed", "spared", "update-release"] {
        assert_eq!(
            native
                .join(format!(
                    "{chat_id}-{}-{}.{suffix}",
                    holder.pid, holder.start
                ))
                .exists(),
            suffix == "update-release"
        );
    }
    let store = Store::discover().unwrap();
    let checkpoint = store.load().unwrap().unwrap();
    assert_eq!(checkpoint.phase, Phase::Ready);
    let ready_bytes = fs::read(&store.path).unwrap();
    let launch_log = root.join("provider-launches");
    let original_launches = fs::read_to_string(&launch_log).unwrap();
    assert_eq!(original_launches.lines().count(), 1);
    let [saved] = checkpoint.chats.as_slice() else {
        panic!("expected one saved native conversation");
    };
    assert_eq!(saved.source.id, chat_id);
    assert_eq!(saved.source.proof.as_ref(), Some(&original));
    assert_eq!(saved.launch.session_id.as_deref(), Some(THREAD));
    assert_eq!(
        codex_execution(&saved.source, &original.boot_id),
        CodexExecution::Ended
    );
    if original_forks {
        assert_eq!(
            execution_end(&saved.source, &original.boot_id, Ok(Vec::new()), None),
            ExecutionEnd::Unproved,
            "scoped evidence must never stand in for whole-tree cleanup"
        );
    }
    drop(handle);
    drop(host);
    drop(lease);

    let successor = HostSessionProof {
        host_incarnation: HostIncarnation::new("successor"),
        ..original
    };
    let _lease = crate::daemon::HostLease::acquire(&paths, &successor).unwrap();
    let state = HostState::new(successor.clone());
    state
        .codex_listeners
        .replace(super::super::chat::CodexListenerRoots::at(root.clone()));
    let host = Arc::new(HostLock::new(state));
    host.lock().unwrap().register_client(0);
    let lock = crate::chat::protocol::codex::thread_writer_lock(&saved.launch, THREAD).unwrap();
    fs::create_dir_all(lock.parent().unwrap()).unwrap();
    let competing_writer = fs::File::create(&lock).unwrap();
    // SAFETY: competing_writer owns the live descriptor for this fixture's lock.
    assert_eq!(
        unsafe { libc::flock(competing_writer.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    let refusal = super::super::update_recovery::restore_ordinary(&host).unwrap_err();
    assert!(
        refusal.contains(&format!(
            "Cannot inspect Codex thread writer lock {}",
            lock.display()
        )),
        "{refusal}"
    );
    assert_eq!(
        fs::read(&store.path).unwrap(),
        ready_bytes,
        "the refused restore changed the Ready checkpoint"
    );
    assert_eq!(
        fs::read_to_string(&launch_log).unwrap(),
        original_launches,
        "the refused restore launched a replacement provider"
    );
    assert!(!control.exists() && !listener.exists());
    drop(competing_writer);
    super::super::update_recovery::restore_ordinary(&host).unwrap();
    let unattached = store.unattached().unwrap();
    assert!(
        unattached.is_empty(),
        "ordinary checkpoint restart refused: {unattached:?}"
    );
    assert!(store.load().unwrap().is_none());
    let current = host.lock().unwrap().chats[&chat_id].current_session();
    assert_eq!(current.proof.as_ref(), Some(&successor));
    assert_eq!(current.launch.session_id.as_deref(), Some(THREAD));
    let (attached, _, _) = super::super::client::process_request(
        &host,
        0,
        ClientRequest::ChatAttach { session: current },
    )
    .unwrap();
    let mut close_restored = CloseFixtureChat(&host, 0, Some(chat_id));
    assert!(matches!(attached, ServerResponse::ChatAttached { .. }));
    let restored_owner = owner();
    assert_ne!(restored_owner.holder, previous_owner.holder);
    assert_ne!(restored_owner.root, previous_owner.root);
    assert_eq!(fs::read_to_string(&launch_log).unwrap().lines().count(), 2);
    let requests = fs::read_to_string(root.join("provider-requests")).unwrap();
    assert_eq!(
        requests
            .lines()
            .filter(|method| *method == "thread/resume")
            .count(),
        1
    );
    let (closed, _, _) =
        super::super::client::process_request(&host, 0, ClientRequest::ChatClose { chat_id })
            .unwrap();
    assert!(matches!(closed, ServerResponse::ChatClosed { .. }));
    close_restored.2 = None;
    wait_until(
        || !restored_owner.holder.is_current() && !restored_owner.root.is_current(),
        "the restarted holder and provider survived close",
    );
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn committed_upgrade_shutdown_preserves_real_native_owner_even_if_final_save_fails() {
    if std::env::var(MODE).as_deref() == Ok("provider") {
        return provider();
    }
    if enter_committed_upgrade_fixture("fixture") {
        committed_upgrade_fixture(false);
    }
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn failed_native_upgrade_fixture_reaps_detached_holder_and_provider() {
    if !enter_committed_upgrade_fixture("fixture-close-refusal") {
        return;
    }
    let failure = std::panic::catch_unwind(|| committed_upgrade_fixture(true))
        .expect_err("the fixture must reach the injected failure after close refusal");
    let refusal = failure
        .downcast::<InjectedCloseFailure>()
        .unwrap_or_else(|other| std::panic::resume_unwind(other));

    // Observe the result while the fixture worker is still running. The
    // supervisor's final descendant sweep has not run, so it cannot hide
    // a broken guard. is_current also counts an unreaped zombie as present.
    for identity in &refusal.0 {
        assert!(
            !identity.is_current(),
            "fixture process survived unwind: {identity:?}"
        );
    }
}

struct InjectedCloseFailure([registry::Process; 2]);

fn enter_committed_upgrade_fixture(mode: &str) -> bool {
    let thread = thread::current();
    let test = thread.name().expect("named native upgrade fixture");
    if std::env::var(MODE).as_deref() == Ok(mode) {
        assert_eq!(
            std::env::var(crate::retained_fixture::OWNER_ENV).as_deref(),
            Ok(format!("worker:{test}").as_str()),
            "the native upgrade fixture must run under its retained supervisor"
        );
        return true;
    }
    if !crate::retained_fixture::run_isolated() {
        run_isolated(test, mode);
    }
    false
}

struct NativeFixtureProcesses([crate::daemon::PinnedProcess; 2]);

impl NativeFixtureProcesses {
    fn pin(record: &registry::Record) -> Self {
        Self([&record.root, &record.holder].map(|identity| {
            let pin = crate::daemon::PinnedProcess::open_unreaped(identity.pid as u32).unwrap();
            assert!(identity.is_current(), "lost fixture process {identity:?}");
            pin
        }))
    }
}

impl Drop for NativeFixtureProcesses {
    fn drop(&mut self) {
        // The fixture runs normal holder enrollment, including real user
        // scopes where available. Bound cleanup to these two pinned owners,
        // then let the already-running subreaper reap any adopted processes.
        for process in &self.0 {
            if let Err(error) = process.signal(libc::SIGKILL) {
                eprintln!(
                    "cannot stop native fixture process {}: {error}",
                    process.pid()
                );
            }
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        for process in &self.0 {
            loop {
                match process.reaped() {
                    Ok(true) => break,
                    Ok(false) if Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    result => {
                        eprintln!(
                            "native fixture process {} did not reap: {result:?}",
                            process.pid()
                        );
                        break;
                    }
                }
            }
        }
    }
}

fn committed_upgrade_fixture(inject_close_failure: bool) {
    let root = std::path::PathBuf::from(std::env::var_os("CAGENTS_UPGRADE_ROOT").unwrap());
    let program = install_provider(&root);
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("native-upgrade-fixture"),
        host_incarnation: HostIncarnation::new("native-upgrade-incarnation"),
        boot_id: crate::daemon::read_boot_id().unwrap(),
    };
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let mut lease = Some(crate::daemon::HostLease::acquire(&paths, &proof).unwrap());
    let save_failure_cases: &[bool] = if inject_close_failure {
        &[true]
    } else {
        &[false, true]
    };
    for &fail_final_save in save_failure_cases {
        let ownership_path = root.join(format!("ownership-{fail_final_save}.sqlite3"));
        let host = Arc::new(crate::host::state::HostLock::new(HostState::new(
            proof.clone(),
        )));
        let source = provider_session(&root, &program, &proof);
        let id = source.id;
        super::super::chat::start_execution(
            &host,
            0,
            source,
            Arc::new(crate::chat::protocol::ExecutionContext::default()),
        )
        .unwrap();
        let handle = host.lock().unwrap().chats[&id].handle();
        wait_durable(&handle);
        // A committed upgrade transfers delegated capability ownership; the
        // normal-shutdown retirement hook must not erase this live source.
        host.lock()
            .unwrap()
            .install_model(crate::host::model::Registry::at(&ownership_path).unwrap());
        let execution = super::super::agent_execution::registry(&host).unwrap();
        let source =
            crate::agent_execution::HostedSession::Chat(host.lock().unwrap().chats[&id].session());
        execution
            .lock()
            .unwrap()
            .fresh_agent_authority(&source)
            .unwrap();
        let socket = registry::socket(&registry::directory(Kind::Native).unwrap(), id);
        let record = registry::evidence(&socket, Kind::Native).unwrap().unwrap();
        let _processes = NativeFixtureProcesses::pin(&record);
        assert!(record.root.is_current());
        for policy in [
            crate::update::impact::Policy::WhenIdle,
            crate::update::impact::Policy::Interrupt,
        ] {
            let preview = super::update::inspect(&host, policy, true).unwrap();
            assert!(preview.ready(), "{preview:?}");
            assert_eq!(preview.sessions.len(), 1);
            assert_eq!(
                preview.sessions[0].disposition,
                crate::update::impact::Disposition::Continues
            );
        }
        let checkpoint_directory = root.join(if fail_final_save {
            "failed-checkpoint"
        } else {
            "ready-checkpoint"
        });
        let capability = host
            .lock()
            .unwrap()
            .shutdown_preflight(Instant::now())
            .unwrap()
            .capability;
        prepare_upgrade_with_policy(&host, capability, false, None, || {
            Store::open(&checkpoint_directory)
        })
        .unwrap();
        let store = Store::open(&checkpoint_directory).unwrap();
        let prepared = store.load().unwrap().unwrap();
        assert_eq!(prepared.chats.len(), 1);
        assert_eq!(prepared.chats[0].launch.session_id.as_deref(), Some(THREAD));
        if fail_final_save {
            fs::rename(
                &store.path,
                checkpoint_directory.join("prepared-backup.json"),
            )
            .unwrap();
            fs::create_dir(&store.path).unwrap();
        }
        // This is the helper used by the real host shutdown tail: it captures
        // upgrade intent before finish_upgrade consumes the prepared state,
        // persists Ready, then disposes of every remaining chat handle.
        let result = super::super::finish_chat_shutdown(&host);
        assert_eq!(result.is_err(), fail_final_save, "{result:?}");
        assert!(!host.lock().unwrap().has_committed_upgrade());
        assert_eq!(
            execution
                .lock()
                .unwrap()
                .retained_agent_authority_source(id)
                .unwrap(),
            Some(source)
        );
        assert!(
            record.root.is_current(),
            "upgrade shutdown killed retained provider (save failure={fail_final_save})"
        );
        assert!(registry::evidence(&socket, Kind::Native).unwrap().is_some());
        let (issued, _) = crate::chat::native_holder::inspect(&record, &proof).unwrap();
        let stale_source = issued
            .previous_sources
            .iter()
            .find(|source| matches!(source.native_continuity, NativeContinuity::ReconnectOnly))
            .expect("holder retains its genuinely issued pre-confirmation descriptor")
            .clone();
        if !fail_final_save {
            let ready = store.load().unwrap().unwrap();
            assert_eq!(ready.phase, Phase::Ready);
            assert_eq!(
                ready.chats[0].launch, prepared.chats[0].launch,
                "preserving a server must not rewrite its launch to a CLI resume recipe"
            );
            assert_eq!(
                serde_json::to_value(&ready.chats[0].previous_sources).unwrap(),
                serde_json::to_value(&prepared.chats[0].previous_sources).unwrap()
            );
        }
        if fail_final_save {
            let source = prepared.chats[0].source.clone();
            fs::remove_dir_all(root.join("home/.codex")).unwrap();
            // Rotate the real exclusive lease: this is a fresh daemon, not a
            // fabricated Durable flag or an in-memory cleanup cache.
            drop(lease.take());
            let next = HostSessionProof {
                host_incarnation: HostIncarnation::new("recovery"),
                ..proof.clone()
            };
            lease = Some(crate::daemon::HostLease::acquire(&paths, &next).unwrap());
            let mut state = HostState::new(next);
            state.install_model(crate::host::model::Registry::at(&ownership_path).unwrap());
            state.register_client(0);
            let successor = Arc::new(crate::host::state::HostLock::new(state));
            // Startup discovery failed before the UI asked for an upgrade
            // mapping. Preserve the precise refusal for every issued alias.
            super::super::chat::restore_orphaned_native(&successor, &[]).unwrap();
            for issued_source in [&source, &stale_source] {
                let refusal = super::super::client::process_request(
                    &successor,
                    0,
                    crate::terminal::ipc::ClientRequest::ResolveUpgradeChat {
                        source: issued_source.clone(),
                    },
                )
                .unwrap_err();
                assert!(refusal.message.contains(ROLLOUT_MISSING), "{refusal:?}");
            }
            let mut unrelated = source.clone();
            unrelated.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
            let refusal = super::super::client::process_request(
                &successor,
                0,
                crate::terminal::ipc::ClientRequest::ResolveUpgradeChat { source: unrelated },
            )
            .unwrap_err();
            assert!(!refusal.message.contains(ROLLOUT_MISSING));
            let failure = super::super::client::process_request(
                &successor,
                0,
                crate::terminal::ipc::ClientRequest::ChatStart {
                    // This real old alias predates native capability promotion.
                    // It must recover the holder, never create a second adapter.
                    session: stale_source.clone(),
                    source: None,
                    terminate_source: false,
                    execution_environment: Default::default(),
                },
            )
            .unwrap_err();
            assert!(failure.message.contains(ROLLOUT_MISSING), "{failure:?}");
            assert!(
                record.root.is_current(),
                "failed history attachment killed retained owner"
            );
            assert!(!successor.lock().unwrap().chats.contains_key(&id));
            // Add an actual terminal view after the failed history attachment.
            // Its exact holder incarnation is committed to the native owner,
            // independently of the public descriptor's unchanged ID/recipe.
            successor.lock().unwrap().enable_holder_recovery();
            let recipe = LaunchRecipe {
                program: "/bin/cat".into(),
                arguments: Vec::new(),
                working_directory: root.join("project"),
                environment: Default::default(),
                unset_environment: Default::default(),
            };
            let terminal = crate::model::TerminalSession {
                id,
                launch: recipe.clone(),
                continuity: crate::model::TerminalContinuity::RelaunchAvailable {
                    recipe,
                    last_exit: None,
                },
                resume_hint: None,
                transcript_path: None,
                owned_codex_listener: None,
                recovery_origin: None,
                predecessor: None,
            };
            let (descriptor, terminal_handle) = spawn_terminal_view_owned(
                &successor,
                0,
                terminal,
                TerminalSpawnOptions::default(),
                None,
                true,
            )
            .unwrap();
            let current_proof = successor.lock().unwrap().proof().clone();
            let (mut holder, retained) =
                crate::chat::native_holder::adopt(&record, &source, &current_proof).unwrap();
            let mut paired_source = retained.source.clone();
            paired_source.terminal = Some(Box::new(descriptor.session.clone()));
            holder
                .update_source(
                    paired_source.clone(),
                    Some(descriptor.session.launch.clone()),
                    terminal_handle.holder_identity().cloned(),
                )
                .unwrap();
            // Reopen the original durable capability, then advance it only
            // through the holder-authenticated native lineage. Paired views
            // inherit it; they cannot replace its owner with Terminal.
            let execution = super::super::agent_execution::registry(&successor).unwrap();
            let retained_sources: Vec<_> = retained
                .previous_sources
                .iter()
                .chain(std::iter::once(&retained.source))
                .cloned()
                .map(crate::agent_execution::HostedSession::Chat)
                .collect();
            execution
                .lock()
                .unwrap()
                .adopt_authenticated_agent_session(
                    &retained_sources,
                    &crate::agent_execution::HostedSession::Chat(paired_source.clone()),
                )
                .unwrap();
            let detached = holder.preserve();
            terminal_handle
                .close_with_receipt(&descriptor.session, &current_proof)
                .unwrap();
            successor.lock().unwrap().retire_terminal(id);
            let (replacement, replacement_handle) = spawn_terminal_view_owned(
                &successor,
                0,
                descriptor.session.clone(),
                TerminalSpawnOptions::default(),
                None,
                true,
            )
            .unwrap();
            assert_eq!(
                replacement.session, descriptor.session,
                "the public descriptor can repeat within one daemon"
            );
            let replacement_holder = replacement_handle.holder_identity().unwrap().clone();
            assert_ne!(
                replacement_holder,
                *terminal_handle.holder_identity().unwrap()
            );
            let refused =
                super::super::chat::close_retained_native(&successor, &paired_source).unwrap_err();
            assert!(
                refused.contains("original paired terminal holder was replaced"),
                "{refused}"
            );
            assert!(
                replacement_holder.root.is_current(),
                "stale pair cleanup stopped its replacement"
            );
            assert!(
                record.root.is_current(),
                "refused pair cleanup prematurely stopped provider"
            );
            replacement_handle
                .close_with_receipt(&replacement.session, &current_proof)
                .unwrap();
            successor.lock().unwrap().retire_terminal(id);
            if inject_close_failure {
                assert!(record.holder.is_current() && record.root.is_current());
                std::panic::panic_any(InjectedCloseFailure([
                    record.holder.clone(),
                    record.root.clone(),
                ]));
            }
            // Closing the replaced views must retain that exact successor
            // authority. A retry through an old alias must reconcile it too.
            assert_eq!(
                execution
                    .lock()
                    .unwrap()
                    .retained_agent_authority_source(id)
                    .unwrap(),
                Some(crate::agent_execution::HostedSession::Chat(
                    paired_source.clone()
                ))
            );
            detached.close_retaining_receipt().unwrap();
            // Crash exactly after both process owners released but before the
            // native paired-complete receipt was saved or any SQL retired.
            assert!(
                crate::chat::native_holder::closed_source(&paired_source, &current_proof)
                    .unwrap()
                    .is_some_and(|(_, paired)| !paired)
            );
            drop(successor);
            drop(lease.take());
            let retry_proof = HostSessionProof {
                host_incarnation: HostIncarnation::new("paired-close-retry"),
                ..proof.clone()
            };
            lease = Some(crate::daemon::HostLease::acquire(&paths, &retry_proof).unwrap());
            let mut state = HostState::new(retry_proof);
            state.install_model(crate::host::model::Registry::at(&ownership_path).unwrap());
            let successor = Arc::new(crate::host::state::HostLock::new(state));
            let close = crate::terminal::ipc::ClientRequest::ChatCloseRetained {
                session: paired_source,
            };
            let fault = rusqlite::Connection::open(&ownership_path).unwrap();
            fault.execute_batch("CREATE TRIGGER refuse_native_retirement BEFORE DELETE ON agent_authorities BEGIN SELECT RAISE(FAIL, 'fixture retirement unavailable'); END;").unwrap();
            let failure = super::super::client::process_request(&successor, 0, close).unwrap_err();
            assert!(
                failure.message.contains("fixture retirement unavailable"),
                "{failure:?}"
            );
            assert!(
                execution
                    .lock()
                    .unwrap()
                    .retained_agent_authority_source(id)
                    .unwrap()
                    .is_some(),
                "failed SQL retirement keeps exact authority"
            );
            fault
                .execute_batch("DROP TRIGGER refuse_native_retirement;")
                .unwrap();
            drop(successor);
            drop(lease.take());
            let last = HostSessionProof {
                host_incarnation: HostIncarnation::new("close-retry"),
                ..proof.clone()
            };
            lease = Some(crate::daemon::HostLease::acquire(&paths, &last).unwrap());
            let mut state = HostState::new(last);
            state.install_model(crate::host::model::Registry::at(&ownership_path).unwrap());
            let restarted = Arc::new(crate::host::state::HostLock::new(state));
            assert!(matches!(
                super::super::client::process_request(
                    &restarted,
                    0,
                    crate::terminal::ipc::ClientRequest::ChatCloseRetained {
                        session: source.clone()
                    }
                )
                .unwrap()
                .0,
                crate::terminal::ipc::ServerResponse::Accepted
            ));
            assert!(
                execution
                    .lock()
                    .unwrap()
                    .retained_agent_authority_source(id)
                    .unwrap()
                    .is_none(),
                "old-alias retry must retire the exact current adopted authority too"
            );
            let final_proof = restarted.lock().unwrap().proof().clone();
            let receipt = crate::chat::native_holder::closed_source(&source, &final_proof).unwrap();
            assert!(
                receipt.as_ref().is_some_and(|(_, paired)| *paired),
                "the exact issued source retains its completed paired close proof"
            );
            let mut unrelated = source;
            unrelated.launch.session_id = Some("bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb".into());
            assert!(
                crate::chat::native_holder::closed_source(&unrelated, &final_proof)
                    .unwrap()
                    .is_none(),
                "a close receipt must not authorize a changed conversation"
            );
            // Ordinary close receipts live in the indexed ledger; flat files
            // appear only while publishing for a rollback daemon. Snapshot both.
            let receipts = || {
                let directory = registry::directory(Kind::Native).unwrap();
                let mut flat = fs::read_dir(&directory)
                    .unwrap()
                    .map(Result::unwrap)
                    .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "closed"))
                    .map(|entry| (entry.file_name(), fs::read(entry.path()).unwrap()))
                    .collect::<Vec<_>>();
                flat.sort_by(|a, b| a.0.cmp(&b.0));
                let ledger = directory.join("close-receipts.sqlite");
                let (format, indexed) = if ledger.exists() {
                    let connection = rusqlite::Connection::open_with_flags(
                        crate::secure_file::sqlite_path(&ledger),
                        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                            | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
                    )
                    .unwrap();
                    let format = connection
                        .query_row("SELECT flat FROM publication_format", [], |row| {
                            row.get::<_, bool>(0)
                        })
                        .unwrap();
                    let mut statement = connection
                        .prepare(
                            "SELECT r.boot, r.terminal, r.pid, r.start, r.scope, r.payload,
                                    r.paired_closed, r.unindexed,
                                    (SELECT group_concat(hex(s.digest)) FROM
                                        (SELECT digest FROM sources WHERE receipt = r.id
                                         ORDER BY digest) s)
                             FROM receipts r
                             ORDER BY r.boot, r.terminal, r.pid, r.start, r.scope",
                        )
                        .unwrap();
                    let rows = statement
                        .query_map([], |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, i64>(2)?,
                                row.get::<_, Vec<u8>>(3)?,
                                row.get::<_, String>(4)?,
                                row.get::<_, Vec<u8>>(5)?,
                                row.get::<_, bool>(6)?,
                                row.get::<_, bool>(7)?,
                                row.get::<_, Option<String>>(8)?,
                            ))
                        })
                        .unwrap()
                        .collect::<Result<Vec<_>, _>>()
                        .unwrap();
                    (Some(format), rows)
                } else {
                    (None, Vec::new())
                };
                (flat, format, indexed)
            };
            let receipts_before = receipts();
            assert!(
                !receipts_before.2.is_empty(),
                "the completed paired close must have published an indexed receipt"
            );
            let authority_before = serde_json::to_vec(
                &execution
                    .lock()
                    .unwrap()
                    .retained_agent_authority_source(id)
                    .unwrap(),
            )
            .unwrap();
            let model_before =
                serde_json::to_vec(&execution.lock().unwrap().model().unwrap()).unwrap();
            // The pane's Close may independently acknowledge a no-op once
            // every owner and delegated capability is gone. That is not
            // permission to borrow another conversation's retained receipt.
            assert!(matches!(
                super::super::client::process_request(
                    &restarted,
                    0,
                    crate::terminal::ipc::ClientRequest::ChatCloseRetained {
                        session: unrelated.clone()
                    }
                )
                .unwrap()
                .0,
                crate::terminal::ipc::ServerResponse::Accepted
            ));
            assert!(
                crate::chat::native_holder::closed_source(&unrelated, &final_proof)
                    .unwrap()
                    .is_none()
            );
            assert_eq!(receipts(), receipts_before);
            assert_eq!(
                serde_json::to_vec(
                    &execution
                        .lock()
                        .unwrap()
                        .retained_agent_authority_source(id)
                        .unwrap()
                )
                .unwrap(),
                authority_before
            );
            assert_eq!(
                serde_json::to_vec(&execution.lock().unwrap().model().unwrap()).unwrap(),
                model_before
            );
            assert!(restarted.lock().unwrap().chats.is_empty());
            assert!(!record.root.is_current() && !record.holder.is_current());
        } else {
            // Model the already-published failed local adapter from an older
            // daemon: closing it must also reclaim the independently retained
            // provider, not acknowledge only this unrelated local process.
            let local = completed_local_adapter(&root);
            let mut state = HostState::new(proof.clone());
            state.install_model(
                crate::host::model::Registry::at(&root.join("local-close.sqlite3")).unwrap(),
            );
            state.chats.insert(id, {
                let __exec_instance = uuid::Uuid::new_v4();
                let __session = stale_source;
                let __handle = local;
                let __stream = crate::host::chat::presentation::ChatStream::shared(
                    __handle.clone(),
                    __exec_instance,
                    &__session,
                    std::collections::BTreeMap::from([(0, false)]),
                    Default::default(),
                );
                super::super::chat::Record {
                    console_recipe: None,
                    paired_terminal: None,
                    source_process: None,
                    completion_observed: true,
                    stream: __stream,
                }
            });
            let successor = Arc::new(crate::host::state::HostLock::new(state));
            let execution = super::super::agent_execution::registry(&successor).unwrap();
            execution
                .lock()
                .unwrap()
                .fresh_agent_authority(&crate::agent_execution::HostedSession::Chat(
                    prepared.chats[0].source.clone(),
                ))
                .unwrap();
            let fault = rusqlite::Connection::open(root.join("local-close.sqlite3")).unwrap();
            fault.execute_batch("CREATE TRIGGER refuse_local_retirement BEFORE DELETE ON agent_authorities BEGIN SELECT RAISE(FAIL, 'local retirement unavailable'); END;").unwrap();
            let failed = super::super::client::process_request(
                &successor,
                0,
                crate::terminal::ipc::ClientRequest::ChatClose { chat_id: id },
            )
            .unwrap_err();
            assert!(
                failed.message.contains("local retirement unavailable"),
                "{failed:?}"
            );
            assert!(successor.lock().unwrap().native_closing.contains_key(&id));
            assert!(successor.lock().unwrap().chats.contains_key(&id));
            assert!(registry::evidence(&socket, Kind::Native).unwrap().is_none());
            fault
                .execute_batch("DROP TRIGGER refuse_local_retirement;")
                .unwrap();
            assert!(matches!(
                super::super::client::process_request(
                    &successor,
                    0,
                    crate::terminal::ipc::ClientRequest::ChatClose { chat_id: id }
                )
                .unwrap()
                .0,
                crate::terminal::ipc::ServerResponse::ChatClosed { .. }
            ));
            assert!(!successor.lock().unwrap().chats.contains_key(&id));
            assert!(
                execution
                    .lock()
                    .unwrap()
                    .retained_agent_authority_source(id)
                    .unwrap()
                    .is_none()
            );
        }
        wait_until(
            || !record.root.is_current() && !record.holder.is_current(),
            "explicit Close did not reap the holder and provider",
        );
        assert!(registry::evidence(&socket, Kind::Native).unwrap().is_none());
    }
}

const DEGRADED_TEST: &str = "host::state::native_upgrade_tests::upgrade_restore_isolates_a_retained_conversation_whose_rollout_is_missing";

/// The failure reported in production: after a planned upgrade, Codex could no
/// longer find a retained thread's rollout in its account storage. Neither the
/// candidate daemon nor, after a rollback, its predecessor could then start at
/// all, although every carried terminal was adoptable.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "its native holder needs a subreaper, which Darwin lacks (#4045)"
)]
fn upgrade_restore_isolates_a_retained_conversation_whose_rollout_is_missing() {
    let retained_failure = match std::env::var(MODE).as_deref() {
        Ok("provider") => return provider(),
        Ok("degraded-retained") => true,
        Ok("degraded") => false,
        _ => {
            run_isolated(DEGRADED_TEST, "degraded-retained");
            run_isolated(DEGRADED_TEST, "degraded");
            return;
        }
    };
    let root = std::path::PathBuf::from(std::env::var_os("CAGENTS_UPGRADE_ROOT").unwrap());
    let program = install_provider(&root);
    let launches = || {
        fs::read_to_string(root.join("provider-launches"))
            .unwrap_or_default()
            .lines()
            .count()
    };
    // Neither a replacement conversation nor a resent prompt, ever.
    let requests = |method: &str| {
        fs::read_to_string(root.join("provider-requests"))
            .unwrap_or_default()
            .lines()
            .filter(|request| *request == method)
            .count()
    };
    let holders = root.join("holders");
    let checkpoint_directory = root.join("checkpoint");
    let empty_proc = root.join("proc");
    fs::create_dir(&empty_proc).unwrap();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let daemon = |incarnation: &str| HostSessionProof {
        host_session_id: HostSessionId::new("degraded-upgrade"),
        host_incarnation: HostIncarnation::new(incarnation),
        boot_id: crate::daemon::read_boot_id().unwrap(),
    };
    let proof = daemon("original");
    let mut lease = Some(crate::daemon::HostLease::acquire(&paths, &proof).unwrap());
    let host = Arc::new(crate::host::state::HostLock::new(HostState::new(
        proof.clone(),
    )));

    // These exact processes were created only by this isolated fixture.
    #[derive(Default)]
    struct Cleanup(Vec<i32>, Option<registry::Record>);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let native = self
                .1
                .iter()
                .flat_map(|record| [&record.holder, &record.root]);
            for process in native.filter(|process| process.is_current()) {
                unsafe { libc::kill(process.pid, libc::SIGKILL) };
            }
            for &pid in &self.0 {
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
    }
    let mut cleanup = Cleanup::default();
    let mut terminals = Vec::new();
    for index in 0..2 {
        let pid_file = root.join(format!("terminal-{index}.pid"));
        let recipe = LaunchRecipe {
            program: "/bin/sh".into(),
            arguments: vec![
                "-c".into(),
                format!("echo $$ > '{}'; exec sleep 1000", pid_file.display()),
            ],
            working_directory: root.join("project"),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        let source = crate::model::TerminalSession {
            id: TerminalId::new(),
            launch: recipe.clone(),
            continuity: crate::model::TerminalContinuity::RelaunchAvailable {
                recipe,
                last_exit: None,
            },
            resume_hint: None,
            transcript_path: None,
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
        };
        spawn_terminal(&host, 0, source.clone(), TerminalSpawnOptions::default()).unwrap();
        let mut pid = None;
        wait_until(
            || {
                pid = fs::read_to_string(&pid_file)
                    .ok()
                    .and_then(|pid| pid.trim().parse::<i32>().ok());
                pid.is_some()
            },
            "a carried shell never started",
        );
        cleanup.0.push(pid.unwrap());
        terminals.push((source.id, pid.unwrap()));
    }
    let original_roots = terminals
        .iter()
        .map(|&(terminal, pid)| (terminal, registry::Process::read(pid).unwrap()))
        .collect::<std::collections::BTreeMap<_, _>>();
    let source = provider_session(&root, &program, &proof);
    let id = source.id;
    super::super::chat::start_execution(
        &host,
        0,
        source,
        Arc::new(crate::chat::protocol::ExecutionContext::default()),
    )
    .unwrap();
    let handle = host.lock().unwrap().chats[&id].handle();
    wait_durable(&handle);
    let socket = registry::socket(&registry::directory(Kind::Native).unwrap(), id);
    let record = registry::evidence(&socket, Kind::Native).unwrap().unwrap();
    cleanup.1 = Some(record.clone());
    let capability = host
        .lock()
        .unwrap()
        .shutdown_preflight(Instant::now())
        .unwrap()
        .capability;
    prepare_upgrade_with_policy(&host, capability, false, Some(&holders), || {
        Store::open(&checkpoint_directory)
    })
    .unwrap();
    super::super::finish_chat_shutdown(&host).unwrap();
    drop(host);
    let store = || Store::open(&checkpoint_directory).unwrap();
    let checkpoint = store().load().unwrap().unwrap();
    assert_eq!(checkpoint.phase, Phase::Ready);
    assert_eq!(checkpoint.carried.len(), 2);
    assert_eq!(checkpoint.chats.len(), 1);
    let saved = checkpoint.chats[0].clone();
    let relaunch = |id: TerminalId, options: TerminalSpawnOptions| {
        let recipe = LaunchRecipe::shell(root.join("project")).unwrap();
        crate::upgrade::handoff::Terminal {
            source: crate::model::TerminalSession {
                id,
                launch: recipe.clone(),
                continuity: crate::model::TerminalContinuity::DetachedSameBoot {
                    host_session_id: checkpoint.proof.host_session_id.clone(),
                    boot_id: checkpoint.proof.boot_id.clone(),
                    host_incarnation: checkpoint.proof.host_incarnation.clone(),
                },
                resume_hint: None,
                transcript_path: None,
                owned_codex_listener: None,
                recovery_origin: None,
                predecessor: None,
            },
            previous_sources: Vec::new(),
            relaunches: Vec::new(),
            recipe,
            options,
        }
    };
    assert!(record.root.is_current(), "the upgrade kept its provider");
    // The provider keeps serving, but the thread's rollout is gone.
    fs::remove_dir_all(root.join("home/.codex")).unwrap();
    let mut replace_daemon = |incarnation: &str| {
        drop(lease.take());
        let proof = daemon(incarnation);
        lease = Some(crate::daemon::HostLease::acquire(&paths, &proof).unwrap());
        let mut state = HostState::new(proof);
        state.install_model(
            crate::host::model::Registry::at(&root.join(format!("{incarnation}.sqlite3"))).unwrap(),
        );
        Arc::new(crate::host::state::HostLock::new(state))
    };
    let alive = |pid: i32| {
        fs::read_to_string(format!("/proc/{pid}/comm"))
            .is_ok_and(|command| command.trim() == "sleep")
    };

    if retained_failure {
        // A fatal failure after original adoption retains that exact ownership
        // and the whole Restoring checkpoint for explicit recovery. It records
        // nothing as unattached and never makes an automatic replay safe.
        let mut failing = checkpoint.clone();
        failing.terminals.push(relaunch(
            TerminalId::new(),
            // No terminal can start at this size.
            TerminalSpawnOptions {
                columns: 0,
                ..TerminalSpawnOptions::default()
            },
        ));
        store().save(&failing).unwrap();
        let mut expected_retained: serde_json::Value =
            serde_json::from_slice(&fs::read(store().path).unwrap()).unwrap();
        let candidate = replace_daemon("candidate");
        let failure =
            restore_upgrade_from(&candidate, store(), &empty_proc, Some(&holders)).unwrap_err();
        assert!(
            failure.starts_with("Upgrade restore retained original ownership:"),
            "{failure}"
        );
        assert!(
            failure.contains("terminal dimensions or scrollback are outside supported bounds"),
            "the invalid-dimensions negative must remain the failure: {failure}"
        );
        let retained = store().load().unwrap().unwrap();
        assert_eq!(retained.phase, Phase::Restoring);
        expected_retained["phase"] = serde_json::to_value(Phase::Restoring).unwrap();
        let actual_retained: serde_json::Value =
            serde_json::from_slice(&fs::read(store().path).unwrap()).unwrap();
        assert_eq!(
            actual_retained, expected_retained,
            "the entire checkpoint payload changes only to Restoring"
        );
        {
            let state = candidate.lock().unwrap();
            assert!(
                state
                    .startup_recovery()
                    .is_some_and(|detail| detail == failure.as_str()),
                "the failed candidate retains reachable recovery-only ownership"
            );
            assert_eq!(state.terminals.len(), terminals.len());
            for &(terminal, pid) in &terminals {
                let handle = &state.terminals[&terminal].handle;
                // Legacy carries have no registered-holder Record. Observe the
                // worker's already-held original root pidfd instead of requiring
                // optional registry metadata or reopening a reusable PID.
                let root_pin = handle.original_root_pidfd_for_test().unwrap();
                let descriptor = std::os::fd::AsRawFd::as_raw_fd(&root_pin);
                let info = fs::read_to_string(format!("/proc/self/fdinfo/{descriptor}")).unwrap();
                let captured_pid = info
                    .lines()
                    .find_map(|line| line.strip_prefix("Pid:").map(str::trim))
                    .unwrap()
                    .parse::<i32>()
                    .unwrap();
                assert_eq!(captured_pid, pid, "the candidate owns the same original");
                let mut original = libc::pollfd {
                    fd: descriptor,
                    events: libc::POLLIN,
                    revents: 0,
                };
                assert_eq!(unsafe { libc::poll(&mut original, 1, 0) }, 0);
                assert!(original_roots[&terminal].is_current());
                assert!(!handle.is_completed());
            }
        }
        assert_eq!(retained.chats.len(), 1);
        assert!(store().unattached().unwrap().is_empty());
        assert!(!store().unattached_path().exists());
        assert!(record.root.is_current());
        for &(_, pid) in &terminals {
            assert!(alive(pid), "a failed restore ended a carried terminal");
        }
        // This failed owner cannot donate its originals to another restore by
        // being dropped. Explicitly close each exact retained original instead.
        assert_eq!(launches(), 1, "no replacement provider was started");
        assert_eq!(requests("thread/start"), 1, "no replacement conversation");
        assert_eq!(requests("turn/start"), 0, "no prompt was resent");
        // Recovery inventory and exact retained Close remain available to the
        // user, while the same routes stay forbidden to an agent connection.
        let user_client = 0;
        candidate.lock().unwrap().register_client(user_client);
        let crate::terminal::ipc::ServerResponse::Listed { terminals: listed } =
            super::super::client::process_request(
                &candidate,
                user_client,
                crate::terminal::ipc::ClientRequest::List,
            )
            .unwrap()
            .0
        else {
            panic!("recovery List did not return its live originals");
        };
        for &(terminal, _) in &terminals {
            assert!(listed.iter().any(|entry| entry.session.id == terminal));
        }
        assert!(matches!(
            super::super::client::process_request(
                &candidate,
                user_client,
                crate::terminal::ipc::ClientRequest::ChatList,
            )
            .unwrap()
            .0,
            crate::terminal::ipc::ServerResponse::ChatListed { .. }
        ));

        let mut wrong_source = saved.source.clone();
        wrong_source
            .launch
            .recipe
            .arguments
            .push("--unissued-recovery-source".into());
        let refusal = super::super::client::process_request(
            &candidate,
            user_client,
            crate::terminal::ipc::ClientRequest::ChatCloseRetained {
                session: wrong_source,
            },
        )
        .unwrap_err();
        assert_eq!(
            refusal.code,
            crate::terminal::ipc::ProtocolErrorCode::TerminalUnavailable
        );
        assert!(record.root.is_current() && record.holder.is_current());
        assert_eq!(
            registry::evidence(&socket, Kind::Native).unwrap(),
            Some(record.clone())
        );

        // Issue genuine authority for the exact still-live adopted terminal;
        // Authenticate must perform its normal descriptor and lineage checks.
        let agent_client = 7;
        candidate.lock().unwrap().register_client(agent_client);
        let agent_source = listed
            .iter()
            .find(|entry| entry.session.id == terminals[0].0)
            .unwrap()
            .session
            .clone();
        let authority = super::super::agent_execution::registry(&candidate)
            .unwrap()
            .lock()
            .unwrap()
            .fresh_agent_authority(&crate::agent_execution::HostedSession::Terminal(
                agent_source,
            ))
            .unwrap();
        assert!(matches!(
            super::super::client::process_request(
                &candidate,
                agent_client,
                crate::terminal::ipc::ClientRequest::Authenticate { authority },
            )
            .unwrap()
            .0,
            crate::terminal::ipc::ServerResponse::Accepted
        ));
        for request in [
            crate::terminal::ipc::ClientRequest::ChatList,
            crate::terminal::ipc::ClientRequest::ChatCloseRetained {
                session: saved.source.clone(),
            },
        ] {
            let refusal = super::super::client::process_request(&candidate, agent_client, request)
                .unwrap_err();
            assert_eq!(
                refusal.code,
                crate::terminal::ipc::ProtocolErrorCode::PermissionDenied
            );
            assert!(record.root.is_current() && record.holder.is_current());
            assert_eq!(
                registry::evidence(&socket, Kind::Native).unwrap(),
                Some(record.clone())
            );
        }
        assert!(matches!(
            super::super::client::process_request(
                &candidate,
                user_client,
                crate::terminal::ipc::ClientRequest::ChatCloseRetained {
                    session: saved.source.clone(),
                },
            )
            .unwrap()
            .0,
            crate::terminal::ipc::ServerResponse::Accepted
        ));
        wait_until(
            || !record.root.is_current() && !record.holder.is_current(),
            "exact retained native Close did not reap its original family",
        );
        assert!(registry::evidence(&socket, Kind::Native).unwrap().is_none());
        cleanup.1 = None;
        assert_eq!(launches(), 1, "no replacement provider was started");
        assert_eq!(requests("thread/start"), 1, "no replacement conversation");
        assert_eq!(requests("turn/start"), 0, "no prompt was resent");
        for &(terminal, pid) in &terminals {
            let handle = candidate.lock().unwrap().terminals[&terminal]
                .handle
                .clone();
            assert_eq!(
                handle.close_checked(true),
                crate::terminal_ipc::TerminalCloseResult::Closed
            );
            wait_until(
                || !original_roots[&terminal].is_current(),
                "explicit Close did not reap the retained original terminal",
            );
            cleanup.0.retain(|owned| *owned != pid);
        }
        return;
    }

    // On independent fresh originals, the predecessor restores the successful
    // handoff: every carried terminal and the daemon come back, and the
    // conversation that cannot reattach is reported
    // with its exact evidence instead of taking them all down with it.
    // Had the conversation's paired view fallen back to a relaunch, as when
    // its holder cannot be carried, relaunching it would attach a new client
    // to the retained server. It is kept as evidence instead.
    let mut with_view = checkpoint.clone();
    with_view.carried.clear();
    let mut paired = relaunch(id, TerminalSpawnOptions::default());
    paired.recipe = saved
        .launch
        .terminal_recipe()
        .expect("a confirmed Codex conversation has a terminal recipe");
    paired.source.launch = paired.recipe.clone();
    with_view.chats[0].source.terminal = Some(Box::new(paired.source.clone()));
    with_view.terminals.push(paired.clone());
    store().save(&with_view).unwrap();
    let viewer = replace_daemon("viewer");
    restore_upgrade_from(&viewer, store(), &empty_proc, Some(&holders)).unwrap();
    assert!(
        !viewer.lock().unwrap().terminals.contains_key(&id),
        "the paired view was not relaunched against the retained server"
    );
    assert!(!viewer.lock().unwrap().chats.contains_key(&id));
    let evidence: serde_json::Value =
        serde_json::from_slice(&fs::read(store().unattached_path()).unwrap()).unwrap();
    assert_eq!(
        evidence["conversations"][0]["terminal"],
        serde_json::to_value(&paired).unwrap(),
        "the paired view's exact checkpoint entry is kept"
    );
    assert_eq!(launches(), 1);
    assert_eq!(requests("thread/start"), 1);
    assert_eq!(requests("turn/start"), 0);
    drop(viewer);

    store().save(&checkpoint).unwrap();
    // An earlier unattached conversation whose holder has since gone can no
    // longer be reattached or closed, so it stops needing attention.
    let mut departed = crate::upgrade::handoff::UnattachedChat::new(
        saved.clone(),
        "The durable native holder is unavailable".into(),
    );
    departed.summary.id = TerminalId::new();
    store()
        .record_unattached(std::slice::from_ref(&departed), &[])
        .unwrap();
    let rollback = replace_daemon("rollback");
    rollback.lock().unwrap().register_client(0);
    let refused = restore_upgrade_from(&rollback, store(), &empty_proc, Some(&holders)).unwrap();
    assert_eq!(
        refused,
        [id],
        "startup learns which conversation was refused"
    );
    assert!(store().load().unwrap().is_none(), "checkpoint was consumed");
    for &(terminal, pid) in &terminals {
        let handle = rollback.lock().unwrap().terminals[&terminal].handle.clone();
        assert!(!handle.is_completed());
        assert!(alive(pid), "the same process was adopted, not restarted");
    }
    assert!(!rollback.lock().unwrap().chats.contains_key(&id));
    assert!(record.root.is_current(), "provider ownership was kept");
    assert!(registry::evidence(&socket, Kind::Native).unwrap().is_some());
    assert_eq!(launches(), 1, "no replacement provider was started");
    assert_eq!(requests("thread/start"), 1, "no replacement conversation");
    assert_eq!(requests("turn/start"), 0, "no prompt was resent");
    let unattached = store().unattached().unwrap();
    assert_eq!(unattached.len(), 1);
    assert_eq!(unattached[0].id, id);
    assert_eq!(unattached[0].provider, Provider::Codex);
    assert_eq!(unattached[0].conversation.as_deref(), Some(THREAD));
    assert_eq!(unattached[0].working_directory, root.join("project"));
    assert!(
        unattached[0].reason.contains(ROLLOUT_MISSING),
        "{:?}",
        unattached[0].reason
    );
    let evidence: serde_json::Value =
        serde_json::from_slice(&fs::read(store().unattached_path()).unwrap()).unwrap();
    assert_eq!(
        evidence["conversations"][0]["evidence"],
        serde_json::to_value(&saved).unwrap(),
        "the exact checkpoint entry is kept"
    );
    assert!(
        evidence["conversations"][0].get("terminal").is_none(),
        "the rollback's own record replaced the earlier entry"
    );
    // A reopened card is told exactly why, for each issued descriptor.
    for issued in std::iter::once(&saved.source).chain(
        saved
            .previous_sources
            .iter()
            .map(|previous| &previous.source),
    ) {
        let refusal = super::super::client::process_request(
            &rollback,
            0,
            crate::terminal::ipc::ClientRequest::ResolveUpgradeChat {
                source: issued.clone(),
            },
        )
        .unwrap_err();
        assert!(refusal.message.contains(ROLLOUT_MISSING), "{refusal:?}");
    }

    // Once the rollout is back, the next discovery reattaches the very same
    // server, and the conversation no longer needs attention.
    fs::create_dir_all(root.join("home/.codex")).unwrap();
    // Startup's own discovery does not retry a reattachment its upgrade
    // restore just refused; that would repeat the whole confirmation wait.
    super::super::chat::restore_orphaned_native(&rollback, &refused).unwrap();
    assert!(!rollback.lock().unwrap().chats.contains_key(&id));
    assert_eq!(store().unattached().unwrap().len(), 1);
    super::super::chat::restore_orphaned_native(&rollback, &[]).unwrap();
    assert!(rollback.lock().unwrap().chats.contains_key(&id));
    assert!(store().unattached().unwrap().is_empty());
    assert!(!store().unattached_path().exists());
    let crate::terminal::ipc::ServerResponse::UpgradeChatResolved { session: resolved } =
        super::super::client::process_request(
            &rollback,
            0,
            crate::terminal::ipc::ClientRequest::ResolveUpgradeChat {
                source: saved.source.clone(),
            },
        )
        .unwrap()
        .0
    else {
        panic!("the reattached conversation did not resolve");
    };
    assert_eq!(resolved.launch.session_id.as_deref(), Some(THREAD));
    // The reopened card attaches to it as any client would, then closes it.
    let client = 1;
    super::super::client::process_request(
        &rollback,
        client,
        crate::terminal::ipc::ClientRequest::ChatAttach { session: resolved },
    )
    .unwrap();
    assert_eq!(launches(), 1);
    assert_eq!(requests("thread/start"), 1);
    assert_eq!(requests("turn/start"), 0);

    assert!(matches!(
        super::super::client::process_request(
            &rollback,
            client,
            crate::terminal::ipc::ClientRequest::ChatClose { chat_id: id }
        )
        .unwrap()
        .0,
        crate::terminal::ipc::ServerResponse::ChatClosed { .. }
    ));
    wait_until(
        || !record.root.is_current(),
        "explicit Close did not reap provider",
    );
    let registry_directory = crate::test_fixture::tempdir().unwrap();
    rollback.lock().unwrap().install_model(
        super::super::model::Registry::at(&registry_directory.path().join("registry.sqlite3"))
            .unwrap(),
    );
    // A normal close retains authenticated evidence for exact disk resume,
    // including descriptors issued before the replacement daemon attached.
    let crate::terminal::ipc::ServerResponse::ChatResumePrepared { session: reopened } =
        super::super::client::process_request(
            &rollback,
            client,
            crate::terminal::ipc::ClientRequest::ChatPrepareResume {
                source: saved.source.clone(),
            },
        )
        .unwrap()
        .0
    else {
        panic!("closed conversation was not prepared for resume");
    };
    assert_eq!(reopened.launch.session_id.as_deref(), Some(THREAD));
    assert_eq!(reopened.launch.provider, saved.source.launch.provider);
    assert_eq!(
        reopened.launch.recipe.working_directory,
        saved.source.launch.recipe.working_directory
    );
    assert!(matches!(
        reopened.native_continuity,
        NativeContinuity::ReconnectOnly
    ));
    assert_ne!(reopened.id, id);
    assert!(reopened.proof.is_none());
    assert!(reopened.terminal.is_none());
    // The reopened conversation succeeds the closed one and what it owned.
    assert_eq!(
        super::super::agent_execution::registry(&rollback)
            .unwrap()
            .lock()
            .unwrap()
            .session_lineage(reopened.id)
            .unwrap(),
        Some(crate::agent_execution::Lineage(id))
    );
    for &(terminal, pid) in &terminals {
        let handle = rollback.lock().unwrap().terminals[&terminal].handle.clone();
        assert_eq!(
            handle.close_checked(true),
            crate::terminal_ipc::TerminalCloseResult::Closed
        );
        wait_until(|| !alive(pid), "closing a terminal did not end it");
    }
    cleanup.0.clear();
}

const RESTART_TEST: &str = "host::state::native_upgrade_tests::upgrade_restore_stops_only_the_conversations_whose_restart_fails";

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn upgrade_restore_stops_only_the_conversations_whose_restart_fails() {
    match std::env::var(MODE).as_deref() {
        Ok("provider") => return provider(),
        Ok("restart") => {}
        _ => return run_isolated(RESTART_TEST, "restart"),
    }
    let root = std::path::PathBuf::from(std::env::var_os("CAGENTS_UPGRADE_ROOT").unwrap());
    let program = install_provider(&root);
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let daemon = |incarnation: &str| HostSessionProof {
        host_session_id: HostSessionId::new("restart-upgrade"),
        host_incarnation: HostIncarnation::new(incarnation),
        boot_id: crate::daemon::read_boot_id().unwrap(),
    };
    let proof = daemon("original");
    let lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let host = Arc::new(crate::host::state::HostLock::new(HostState::new(
        proof.clone(),
    )));
    let native_directory = registry::directory(Kind::Native).unwrap();
    #[cfg(target_os = "linux")]
    let processes = {
        let processes = root.join("processes");
        fs::create_dir(&processes).unwrap();
        processes
    };
    // Every holder and server this isolated fixture started, by exact
    // identity, so a failed assertion leaves none running.
    #[derive(Default)]
    struct Cleanup(Vec<registry::Process>);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            for process in self.0.iter().filter(|process| process.is_current()) {
                unsafe { libc::kill(process.pid, libc::SIGKILL) };
            }
        }
    }
    let mut cleanup = Cleanup::default();
    let mut track = |id: TerminalId| {
        let socket = registry::socket(&native_directory, id);
        let record = registry::evidence(&socket, Kind::Native).unwrap().unwrap();
        cleanup
            .0
            .extend([record.holder.clone(), record.root.clone()]);
        #[cfg(target_os = "linux")]
        for process in [&record.holder, &record.root] {
            // The recovery census reads real kernel state for every provider
            // and holder this test starts, without unrelated login sessions.
            let entry = processes.join(process.pid.to_string());
            if let Err(error) = std::os::unix::fs::symlink(format!("/proc/{}", process.pid), entry)
            {
                assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
            }
        }
        record
    };

    // One conversation outlives the update in its retained server. The other
    // three run a Codex newer than cagents has verified, so the update stops
    // each and the next daemon must start it again.
    let retained = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    let restarted = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
    let stalled = "dddddddd-dddd-4ddd-8ddd-dddddddddddd";
    let refused = "eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee";
    let mut ids = std::collections::BTreeMap::new();
    for thread in [retained, restarted, stalled, refused] {
        let mut source = provider_session(&root, &program, &proof);
        let environment = &mut source.launch.recipe.environment;
        environment.insert("CAGENTS_UPGRADE_THREAD".into(), thread.into());
        if thread != retained {
            environment.insert("CAGENTS_UPGRADE_CODEX_VERSION".into(), "unnamed".into());
        }
        let id = source.id;
        super::super::chat::start_execution(
            &host,
            0,
            source,
            Arc::new(crate::chat::protocol::ExecutionContext::default()),
        )
        .unwrap();
        let handle = host.lock().unwrap().chats[&id].handle();
        wait_until(
            || {
                handle.confirmed_session_id().as_deref() == Some(thread)
                    && handle.check_update_readiness()
                        == Ok(crate::chat::runtime::UpdateReadiness::Idle)
            },
            "a fixture conversation never started",
        );
        assert_eq!(
            matches!(handle.native_continuity(), NativeContinuity::Durable { .. }),
            thread == retained
        );
        track(id);
        ids.insert(thread, id);
    }
    let pane_session = host.lock().unwrap().chats[&ids[stalled]].current_session();
    assert_eq!(pane_session.proof.as_ref(), Some(&proof));
    assert_eq!(pane_session.launch.session_id.as_deref(), Some(stalled));
    assert_eq!(
        pane_session.native_continuity,
        NativeContinuity::ReconnectOnly
    );
    use crate::update::impact::Disposition;
    let (_, carried_on, drain) =
        verify_agent_run_warning(&host, &root, ids[retained], Disposition::Continues, &[]);
    drop(drain);

    // Ordinary recovery defers idle chats without saved panes. Save both
    // panes so startup attempts the restarts whose failures this test checks.
    {
        use crate::workspace_model::{
            ModelEdit,
            views::{Pane, Scope},
        };

        let project = root.join("project");
        let refused_session = host.lock().unwrap().chats[&ids[refused]].current_session();
        let panes = [pane_session.clone(), refused_session]
            .into_iter()
            .map(|session| Pane {
                id: crate::model::CardId::new(),
                title: "Codex".into(),
                user_title: None,
                agent_title: None,
                pending_terminal_start: false,
                width_fraction: 0.5,
                kind: crate::model::CardKind::Chat(session),
                scope: None,
            })
            .collect();
        super::super::agent_execution::registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .apply(&ModelEdit::SeedView {
                scope: Scope::Worktree {
                    repository: project.clone(),
                    path: project,
                },
                panes,
                closed: vec![],
            })
            .unwrap();
    }

    let (agent, mut queued, drain) = verify_agent_run_warning(
        &host,
        &root,
        ids[restarted],
        Disposition::Interrupted,
        &[FIRST_MESSAGE, SECOND_MESSAGE],
    );
    let idle =
        super::update::inspect(&host, crate::update::impact::Policy::WhenIdle, true).unwrap();
    let (prepared, _, shutdown) = super::super::client::process_request(
        &host,
        0,
        crate::terminal_ipc::ClientRequest::PrepareConfirmedUpgrade {
            impact: idle,
            relaunch_agents: false,
        },
    )
    .unwrap();
    assert!(shutdown);
    assert!(matches!(
        prepared,
        crate::terminal_ipc::ServerResponse::UpgradePrepared { .. }
    ));
    super::super::finish_chat_shutdown(&host).unwrap();
    drop(host);
    drop(drain);
    let store = || Store::discover().unwrap();
    let checkpoint = store().load().unwrap().unwrap();
    assert_eq!(checkpoint.phase, Phase::Ready);
    assert_eq!(checkpoint.chats.len(), 4);
    let saved = |thread: &str| {
        checkpoint
            .chats
            .iter()
            .find(|chat| chat.source.id == ids[thread])
            .unwrap()
            .clone()
    };

    // After the update, one restarted server never opens its socket and
    // another exits at once, as a Codex does whose socket is taken.
    fs::write(root.join(format!("stall-{stalled}")), "").unwrap();
    fs::write(root.join(format!("refuse-{refused}")), "").unwrap();
    drop(lease);
    let proof = daemon("updated");
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let mut state = HostState::new(proof);
    // The fixture allocated each listener under `root`, as this daemon would
    // under its runtime directory; reopening a stopped thread keeps its own.
    state
        .codex_listeners
        .replace(super::super::chat::CodexListenerRoots::at(root.clone()));
    state.install_model(crate::host::model::Registry::at(&root.join("model.sqlite3")).unwrap());
    let updated = Arc::new(crate::host::state::HostLock::new(state));
    updated.lock().unwrap().register_client(0);
    let stalled_server = || {
        fs::read_to_string(root.join(format!("stalled-{stalled}")))
            .ok()
            .and_then(|pid| registry::Process::read(pid.trim().parse().ok()?).ok())
    };
    #[cfg(target_os = "linux")]
    super::super::update_recovery::restore_ordinary_with_process_fixture(&updated, &processes)
        .unwrap();
    #[cfg(not(target_os = "linux"))]
    super::super::update_recovery::restore_ordinary(&updated).unwrap();
    let unattached = store().unattached().unwrap();
    // Only the two stopped restarts are left unattached, so startup's orphan
    // recovery skips them; no retained conversation was refused.
    assert_eq!(
        unattached
            .iter()
            .map(|entry| entry.id)
            .collect::<std::collections::BTreeSet<_>>(),
        [ids[stalled], ids[refused]].into_iter().collect(),
        "{unattached:?}"
    );

    // The update finished: no checkpoint and no daemon-wide recovery hold,
    // and every conversation whose restart worked is running.
    assert!(store().load().unwrap().is_none(), "checkpoint was consumed");
    assert_eq!(updated.lock().unwrap().startup_recovery(), None);
    for thread in [retained, restarted] {
        let handle = updated.lock().unwrap().chats[&ids[thread]].handle();
        assert_eq!(handle.confirmed_session_id().as_deref(), Some(thread));
        assert!(handle.failure().is_none());
        if thread == restarted {
            track(ids[thread]);
        }
    }
    let registry = super::super::agent_execution::registry(&updated).unwrap();
    {
        let registry = registry.lock().unwrap();
        let rebound = registry.agent(agent).unwrap().session.unwrap();
        let current = updated.lock().unwrap().chats[&ids[restarted]]
            .session()
            .clone();
        assert_eq!(
            rebound,
            crate::agent_execution::HostedSession::Chat(current)
        );
        for run in &queued {
            assert!(registry.agent_run_is_queued(*run).unwrap());
        }
    }
    queued.extend(carried_on);
    let courier = super::super::agent_execution::mailbox::Courier::start(&updated).unwrap();
    wait_until(
        || {
            let registry = registry.lock().unwrap();
            queued.iter().all(|run| {
                registry.agent_run(*run).unwrap().state == crate::agent_execution::State::Succeeded
            })
        },
        "the successor did not deliver the accepted messages",
    );
    courier.wake_and_wait_for_scan();
    let recorded_inputs = |thread| fs::read_to_string(fixture_input_log(&root, thread)).unwrap();
    assert_eq!(
        recorded_inputs(restarted).lines().collect::<Vec<_>>(),
        [
            CONTINUED,
            FIRST_MESSAGE,
            QUEUED_PROMPT,
            SECOND_MESSAGE,
            QUEUED_PROMPT
        ],
        "the restored provider must carry on the stopped turn, then get each queued prompt and message once, on the exact conversation and in order",
    );
    assert_eq!(
        recorded_inputs(retained).lines().collect::<Vec<_>>(),
        [CONTINUED],
        "the conversation kept running must carry on its stopped turn once",
    );
    drop(courier);
    // The two that failed were stopped, down to the stalled server, and are
    // left for their panes to reopen with the reason each failed.
    for thread in [stalled, refused] {
        assert!(!updated.lock().unwrap().chats.contains_key(&ids[thread]));
        let socket = registry::socket(&native_directory, ids[thread]);
        assert!(registry::evidence(&socket, Kind::Native).unwrap().is_none());
    }
    assert!(
        stalled_server().is_none(),
        "the stalled server was left running"
    );
    assert_eq!(unattached.len(), 2, "{unattached:?}");
    for (thread, reason) in [
        (
            stalled,
            "Codex server did not open its local socket within 15 seconds",
        ),
        (
            refused,
            "Codex server exited before opening its local socket",
        ),
    ] {
        let entry = unattached
            .iter()
            .find(|entry| entry.id == ids[thread])
            .unwrap();
        assert_eq!(
            entry.disposition,
            crate::upgrade::handoff::UnattachedDisposition::Stopped
        );
        assert_eq!(entry.conversation.as_deref(), Some(thread));
        assert!(entry.reason.contains(reason), "{:?}", entry.reason);
        let resolve = |source| {
            super::super::client::process_request(
                &updated,
                0,
                crate::terminal::ipc::ClientRequest::ResolveUpgradeChat { source },
            )
            .unwrap_err()
        };
        // The descriptor was issued before its thread was named; the pane
        // saved the confirmed alias once it was. Both learn why it stopped.
        let issued = saved(thread);
        assert_eq!(issued.source.launch.session_id, None);
        let mut confirmed = issued.source.clone();
        confirmed.launch.session_id = issued.launch.session_id.clone();
        assert_eq!(confirmed.launch.session_id.as_deref(), Some(thread));
        for source in [issued.source.clone(), confirmed.clone()] {
            let refusal = resolve(source);
            assert_eq!(refusal.code, ProtocolErrorCode::UpdateRestartStopped);
            assert!(refusal.retryable);
            assert_eq!(
                refusal.message,
                crate::chat::update_restart_stopped(&entry.reason)
            );
        }
        // Another thread under the same pane is not the one that stopped.
        let mut other = confirmed;
        other.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        let refusal = resolve(other);
        assert_ne!(refusal.code, ProtocolErrorCode::UpdateRestartStopped);
    }

    // Use the framed client that the pane uses. Its ordinary restore only
    // attaches, and Reopen sends an explicit Start with the saved descriptor.
    let connect = |session, intent| {
        let (stream, peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let host = updated.clone();
        let serving =
            thread::spawn(move || super::super::client::serve_fixture_user(peer, 1, host));
        let result =
            crate::chat::client::ClientHandle::fixture_connect(stream, session, intent, None);
        (result, serving)
    };
    fs::remove_file(root.join(format!("stall-{stalled}"))).unwrap();
    let (restored, serving) = connect(pane_session.clone(), crate::chat::Intent::RestoreExisting);
    let refused_restore = restored.err().expect("the update stopped this pane");
    assert_eq!(
        refused_restore.recovery,
        crate::chat::Recovery::UpdateStopped
    );
    serving.join().unwrap();

    // A stale Codex pane can still claim durable continuity and match its
    // stopped identity. The durable path must refuse to start another owner.
    let mut durable_alias = pane_session.clone();
    durable_alias.native_continuity = saved(retained).source.native_continuity;
    assert!(durable_alias.native_continuity.retains_provider());
    assert!(durable_alias.has_valid_native_continuity());
    let (stale, serving) = connect(durable_alias, crate::chat::Intent::Start);
    let refused_start = stale.err().expect("a durable start must not relaunch");
    assert_eq!(refused_start.recovery, crate::chat::Recovery::Blocked);
    assert_eq!(refused_start.message, refused_restore.message);
    serving.join().unwrap();
    assert!(!updated.lock().unwrap().chats.contains_key(&ids[stalled]));
    assert_eq!(store().unattached().unwrap().len(), 2);

    let (reopened, serving) = connect(pane_session, crate::chat::Intent::Start);
    let reopened = reopened.unwrap();
    let handle = updated.lock().unwrap().chats[&ids[stalled]].handle();
    track(ids[stalled]);
    wait_until(
        || handle.confirmed_session_id().as_deref() == Some(stalled),
        "the reopened conversation never confirmed its thread",
    );
    let unattached = store().unattached().unwrap();
    assert_eq!(unattached.len(), 1);
    assert_eq!(unattached[0].id, ids[refused]);
    assert_eq!(reopened.session().id, ids[stalled]);
    reopened.close().unwrap();
    drop(reopened);
    serving.join().unwrap();

    // The restored ones are attached as their panes would attach them.
    for thread in [retained, restarted] {
        let crate::terminal::ipc::ServerResponse::UpgradeChatResolved { session: resolved } =
            super::super::client::process_request(
                &updated,
                0,
                crate::terminal::ipc::ClientRequest::ResolveUpgradeChat {
                    source: saved(thread).source,
                },
            )
            .unwrap()
            .0
        else {
            panic!("a restored conversation did not resolve");
        };
        super::super::client::process_request(
            &updated,
            0,
            crate::terminal::ipc::ClientRequest::ChatAttach { session: resolved },
        )
        .unwrap();
    }
    for thread in [retained, restarted] {
        assert!(matches!(
            super::super::client::process_request(
                &updated,
                0,
                crate::terminal::ipc::ClientRequest::ChatClose {
                    chat_id: ids[thread]
                }
            )
            .unwrap()
            .0,
            crate::terminal::ipc::ServerResponse::ChatClosed { .. }
        ));
    }
    wait_until(
        || cleanup.0.iter().all(|process| !process.is_current()),
        "closing the conversations left a holder or server running",
    );
}

const HELD_PROMPT: &str = "Work until this test interrupts the turn";
const FIRST_MESSAGE: &str = "first accepted message";
const SECOND_MESSAGE: &str = "second accepted message";
/// A prompt the person queues behind each of those messages.
const QUEUED_PROMPT: &str = "queued direct prompt";
/// How the fake provider logs the prompt that carries on the stopped turn.
const CONTINUED: &str = "carried on";

fn verify_agent_run_warning(
    host: &SharedHost,
    root: &std::path::Path,
    id: TerminalId,
    disposition: crate::update::impact::Disposition,
    messages: &[&str],
) -> (
    crate::model::AgentId,
    Vec<crate::model::RunId>,
    crate::instance::UpdateDrain,
) {
    use super::super::agent_execution as execution;
    use crate::agent_execution::{
        Authority, Destination, HostedSession, Origin, Spec, Start, State, Submit, Surface, Target,
        mailbox::{Outgoing, To},
    };

    let project = root.join("project");
    let mut registry = crate::host::model::Registry::at(&root.join("model.sqlite3")).unwrap();
    registry
        .apply(&crate::workspace_model::ModelEdit::OpenProject {
            repository: project.clone(),
            name: "Conversation receiving queued messages".into(),
            kind: crate::model::ProjectKind::Folder,
        })
        .unwrap();
    let mut accepted = registry
        .submit_agent(
            &Origin::User,
            &Submit {
                name: None,
                destination: Destination::New(Spec {
                    provider: Provider::Codex,
                    account: None,
                    target: Target {
                        repository: project.clone(),
                        directory: project,
                        placement: None,
                    },
                    surface: Surface::Chat,
                    model: None,
                    permission_mode: None,
                    reasoning_effort: None,
                }),
                prompt: HELD_PROMPT.into(),
                idempotency_key: format!("run-before-upgrade-{id}"),
            },
            crate::chat::now_ms().unwrap(),
        )
        .unwrap();
    let agent = accepted.agent.id;
    let run = accepted.run.id;
    let session = HostedSession::Chat(host.lock().unwrap().chats[&id].session());
    registry.reserve_agent_launch(agent, &session).unwrap();
    registry.bind_agent(agent, None, session).unwrap();
    accepted.agent = registry.agent(agent).unwrap();
    host.lock().unwrap().install_model(registry);
    let registry = execution::registry(host).unwrap();
    let state = || registry.lock().unwrap().agent_run(run).unwrap().state;
    execution::dispatch_accepted(host, accepted).unwrap();
    wait_until(
        || state() == State::Running,
        "the original turn did not start",
    );

    // The agent would hear a message in the turn it is at work on. A prompt
    // the person queues behind it has the message become a run first, so runs
    // of both kinds wait in turn, and the update must keep each.
    for (index, &body) in messages.iter().enumerate() {
        let handed = execution::mailbox::hand(
            host,
            &Authority::default(),
            Outgoing {
                to: To::Session(agent.to_string()),
                body: body.into(),
                wait_ms: None,
            },
        )
        .unwrap();
        assert_eq!(handed.agent, None, "the message waits for the turn");
        let (_, start) = execution::prompt(
            host,
            &Authority::default(),
            Submit {
                name: None,
                destination: Destination::Existing(agent),
                prompt: QUEUED_PROMPT.into(),
                idempotency_key: format!("queued-prompt-{id}-{index}"),
            },
            false,
        )
        .unwrap();
        assert!(matches!(start, Start::Queued { .. }), "{start:?}");
    }
    let unfinished = registry
        .lock()
        .unwrap()
        .unfinished_agent_runs(agent)
        .unwrap();
    let runs: Vec<_> = unfinished.into_iter().map(|run| run.id).collect();
    assert_eq!(runs[0], run);
    assert_eq!(
        runs.len(),
        1 + 2 * messages.len(),
        "each message and prompt waits as a run behind the original one",
    );

    use crate::update::impact::{Disposition, Policy, QueuedPrompts, SessionCause};
    let idle_disposition = if disposition == Disposition::Interrupted {
        Disposition::WaitsForIdle
    } else {
        disposition
    };
    for (policy, expected) in [
        (Policy::WhenIdle, idle_disposition),
        (Policy::Interrupt, disposition),
    ] {
        let impact = super::update::inspect(host, policy, false).unwrap();
        assert!(!impact.blocked(), "{impact:?}");
        let session = impact.sessions.iter().find(|item| item.id == id).unwrap();
        assert_eq!(session.disposition, expected);
        // A turn the update carries goes on, its end unrecorded; one it
        // stops carries on after the update.
        let (queued_prompts, says) = if expected == Disposition::Continues {
            (
                QueuedPrompts::None,
                "ends this agent’s current run as stopped",
            )
        } else {
            (
                QueuedPrompts::ContinuesWithQueue,
                "after the update it carries on from where it stopped, where its chat can, then takes the prompts queued behind it, in order",
            )
        };
        assert_eq!(
            session.reason,
            SessionCause::AgentRunUnconfirmed { queued_prompts }
        );
        let reason = session.review().reason;
        assert!(reason.contains(says), "{reason}");
    }
    // Only an update the person confirmed suspends a run for it.
    let suspend = || {
        execution::process(
            host,
            Authority::default(),
            crate::agent_execution::Operation::SuspendForUpdate { chat: id },
        )
    };
    let refused = suspend().unwrap_err();
    assert!(refused.contains("No confirmed update"), "{refused}");
    assert_eq!(state(), State::Running);
    // The update stops the exact active run as its worker does. The run goes
    // back to the head of its agent's queue, to carry on its turn, and every
    // prompt and message queued behind it waits for the next daemon.
    let drain = crate::instance::UpdateDrain::acquire().unwrap();
    // First the update stops the turn's background subagents on their own,
    // with a plain chat command from a client attached to the conversation.
    // That is the update's stop, not a person taking the agent over, so the
    // run's warning and the scope the person confirmed are unchanged (#5793).
    let confirmed = super::update::inspect(host, Policy::Interrupt, false).unwrap();
    const UPDATER: u64 = 23;
    host.lock()
        .unwrap()
        .chats
        .get_mut(&id)
        .unwrap()
        .stream()
        .subscribers
        .insert(UPDATER, false);
    execution::interactive(
        host,
        UPDATER,
        crate::terminal_ipc::ClientRequest::ChatCommand {
            chat_id: id,
            command: crate::chat::Command::StopSubagent {
                id: "background-child".into(),
            },
        },
        |_| Ok(crate::terminal_ipc::ServerResponse::Accepted),
    )
    .unwrap();
    host.lock()
        .unwrap()
        .chats
        .get_mut(&id)
        .unwrap()
        .stream()
        .subscribers
        .remove(&UPDATER);
    assert!(
        !registry
            .lock()
            .unwrap()
            .agent_is_interactive(agent)
            .unwrap()
    );
    let observed = super::update::inspect(host, Policy::Interrupt, false).unwrap();
    assert_eq!(confirmed.uncovered(&observed), None);
    assert!(matches!(
        suspend().unwrap(),
        crate::agent_execution::Reply::Requests(requests) if requests.is_empty()
    ));
    wait_until(
        || {
            registry
                .lock()
                .unwrap()
                .agent_run_resumes_after_update(run)
                .unwrap()
        },
        "the provider did not confirm interruption",
    );
    let stopped = registry.lock().unwrap().agent_run(run).unwrap();
    assert_eq!(stopped.state, State::Accepted);
    assert_eq!(stopped.result.diagnostic, None);
    for run in &runs {
        assert!(registry.lock().unwrap().agent_run_is_queued(*run).unwrap());
    }
    (agent, runs, drain)
}

#[cfg(target_os = "linux")]
#[test]
fn cli_resume_reopens_the_pair_from_a_mounted_floor_history() {
    use crate::{
        agent_execution::{Authority, Operation, Reply},
        model::{CardId, CardKind, TerminalContinuity, TerminalSession},
        terminal_ipc::{ClientRequest, ServerResponse},
        upgrade::floor::{Record, StoppedSnapshot},
        workspace_model::{
            ModelEdit,
            views::{Pane, Scope},
        },
    };

    let retry = match std::env::var(MODE).as_deref() {
        Ok("floor-resume-original") => false,
        Ok("floor-resume-retry") => true,
        _ => {
            if crate::retained_fixture::run_isolated() {
                return;
            }
            let test = thread::current().name().unwrap().to_owned();
            run_isolated(&test, "floor-resume-original");
            run_isolated(&test, "floor-resume-retry");
            return;
        }
    };
    let root = PathBuf::from(std::env::var_os("CAGENTS_UPGRADE_ROOT").unwrap());
    let program = install_provider(&root);
    let old = HostSessionProof {
        host_session_id: HostSessionId::new("floor-resume-fixture"),
        host_incarnation: HostIncarnation::new("source"),
        boot_id: crate::model::BootId::new("earlier-boot"),
    };
    let proof = HostSessionProof {
        host_incarnation: HostIncarnation::new("successor"),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        ..old.clone()
    };
    let mut source = provider_session(&root, &program, &old);
    source.proof = Some(old.clone());
    source.launch.session_id = Some(THREAD.into());
    source.terminal = Some(Box::new(TerminalSession {
        id: source.id,
        launch: source.launch.terminal_recipe().unwrap(),
        owned_codex_listener: source.owned_codex_listener.clone(),
        continuity: TerminalContinuity::Live {
            host_session_id: old.host_session_id.clone(),
            boot_id: old.boot_id.clone(),
            host_incarnation: old.host_incarnation.clone(),
        },
        recovery_origin: None,
        predecessor: None,
        transcript_path: None,
        resume_hint: None,
    }));
    let mut floor = Record::new(old.clone(), vec![source.clone()], vec![source.id]);
    floor.snapshots.push(StoppedSnapshot {
        source: source.clone(),
        snapshot: crate::chat::Snapshot {
            session_id: source.launch.session_id.clone(),
            ..Default::default()
        },
        limitation: None,
    });
    floor.save().unwrap();
    // An earlier unpaired capture can project to the same reader. The
    // mounted reader's origin distinguishes the exact pair we resume.
    let previous = HostSessionProof {
        host_incarnation: HostIncarnation::new("previous"),
        ..old
    };
    let mut unpaired = source.clone();
    unpaired.proof = Some(previous.clone());
    unpaired.reset_owned_codex_listener();
    unpaired.terminal = None;
    Record::new(previous, vec![unpaired.clone()], vec![])
        .save()
        .unwrap();

    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let mut state = HostState::new(proof);
    state.enable_holder_recovery();
    state.install_model(super::super::model::Registry::at(&root.join("registry.sqlite3")).unwrap());
    state.register_client(1);
    let host = Arc::new(HostLock::new(state));
    let request = |request| {
        super::super::client::process_request(&host, 1, request)
            .unwrap()
            .0
    };
    let ServerResponse::UpgradeChatResolved { session } =
        request(ClientRequest::ResolveUpgradeChat {
            source: source.clone(),
        })
    else {
        panic!("expected the stopped history resolution");
    };
    let ServerResponse::ChatAttached {
        session: reader_session,
        ..
    } = request(ClientRequest::ChatAttach { session })
    else {
        panic!("expected the stopped history attachment");
    };
    assert!(reader_session.terminal.is_none());
    let floor = crate::upgrade::floor::load().unwrap();
    assert!(floor.history_replacement(&source, &reader_session));
    assert!(floor.history_replacement(&unpaired, &reader_session));
    let history = host.lock().unwrap().chats[&source.id].handle();
    crate::test_timing::wait_for("the floor reader to finish loading", || {
        history.snapshot(None).filter(|snapshot| snapshot.exited)
    });
    assert!(history.is_read_only_history());

    let registry = super::super::agent_execution::registry(&host).unwrap();
    let saved = if retry {
        reader_session
    } else {
        source.clone()
    };
    let channel = crate::model::ChannelId::new();
    let mut model = registry.lock().unwrap();
    model
        .apply(&ModelEdit::OpenProject {
            repository: root.join("project"),
            name: "Recovery".into(),
            kind: Default::default(),
        })
        .unwrap();
    model
        .apply(&ModelEdit::CreateChannel {
            id: channel,
            repository: root.join("project"),
            title: "Recovery".into(),
            title_source: Default::default(),
            checkout: None,
        })
        .unwrap();
    model
        .apply(&ModelEdit::SeedView {
            scope: Scope::Channel(channel),
            closed: vec![],
            panes: vec![Pane {
                id: CardId::new(),
                title: "Paused Codex".into(),
                user_title: None,
                agent_title: None,
                kind: CardKind::Chat(saved.clone()),
                width_fraction: 1.0,
                pending_terminal_start: false,
                scope: None,
            }],
        })
        .unwrap();
    drop(model);
    let resume = || {
        let ServerResponse::Agent(Reply::Resumed(resumed)) = request(ClientRequest::Agent {
            authority: Authority::default(),
            operation: Operation::Resume(source.id.to_string()),
        }) else {
            panic!("expected a resumed conversation")
        };
        resumed
    };
    let exec = super::super::agent_execution::EXECUTION_CLIENT;
    let mut close = CloseFixtureChat(&host, exec, None);
    let partial = if retry {
        // Force a terminal admission refusal without spawning extra workers.
        let reservations: Vec<_> = (0..MAX_TERMINALS).map(|_| TerminalId::new()).collect();
        host.lock()
            .unwrap()
            .spawning
            .extend(reservations.iter().copied());
        let partial = resume();
        close.2 = Some(partial.session);
        let mut state = host.lock().unwrap();
        for id in reservations {
            state.spawning.remove(&id);
        }
        assert!(
            partial
                .note
                .as_deref()
                .is_some_and(|note| note.contains("terminal limit")),
            "{partial:?}"
        );
        assert!(!state.terminals.contains_key(&partial.session));
        drop(state);
        assert_eq!(
            registry
                .lock()
                .unwrap()
                .chat_pane_descriptor(source.id)
                .unwrap(),
            Some(saved)
        );
        Some(partial.session)
    } else {
        None
    };
    let resumed = resume();
    close.2 = Some(resumed.session);
    assert_eq!(resumed.stopped, source.id);
    assert_ne!(resumed.session, source.id);
    assert_eq!(resumed.already_running, retry);
    assert_eq!(
        resumed.note.as_deref(),
        retry.then_some("Reopened its paired terminal.")
    );
    if let Some(partial) = partial {
        assert_eq!(resumed.session, partial);
    }
    wait_until(
        || root.join("console-ready").is_file(),
        "the paired CLI did not start",
    );
    let reopened = {
        let state = host.lock().unwrap();
        let record = &state.chats[&resumed.session];
        assert_eq!(
            record.handle().confirmed_session_id().as_deref(),
            Some(THREAD)
        );
        assert!(
            record
                .paired_terminal
                .as_ref()
                .unwrap()
                .same_worker(&state.terminals[&resumed.session].handle)
        );
        record.current_session()
    };
    let model = registry.lock().unwrap();
    assert_eq!(model.chat_pane_descriptor(source.id).unwrap(), None);
    assert_eq!(
        model.chat_pane_descriptor(resumed.session).unwrap(),
        Some(reopened)
    );
    drop(model);
    assert_eq!(
        fs::read_to_string(root.join("provider-launches")).unwrap(),
        "launch\n"
    );
    let requests = fs::read_to_string(root.join("provider-requests")).unwrap();
    assert_eq!(
        requests
            .lines()
            .filter(|method| *method == "thread/resume")
            .count(),
        1
    );
    assert!(!requests.lines().any(|method| method == "thread/start"));

    super::super::client::process_request(
        &host,
        exec,
        ClientRequest::ChatClose {
            chat_id: resumed.session,
        },
    )
    .unwrap();
    close.2 = None;
}

/// Runs `test` again in a private runtime, data and provider home, in `mode`.
fn run_isolated(test: &str, mode: &str) {
    use crate::{host::fixture_test, process::CommandSpec};

    let directory = crate::test_fixture::try_tempdir_in(&std::env::temp_dir(), "nu.")
        .expect("create private native upgrade fixture root");
    let root = directory.path();
    for path in ["home/.codex", "project", "bin"] {
        fs::create_dir_all(root.join(path)).unwrap();
    }
    let executable = std::env::current_exe().unwrap();
    let command = fixture_test::retain_env(
        CommandSpec::new(&executable),
        &[
            fixture_test::MATCHED_HELPER,
            crate::retained_fixture::OWNER_ENV,
        ],
    );
    let command = fixture_test::private_paths(command, root, &root.join("run"));
    let command = fixture_test::exact(command, test)
        .env(MODE, mode)
        .env("CAGENTS_UPGRADE_ROOT", root)
        .env("CAGENTS_UPGRADE_EXE", &executable)
        .env("CODEX_HOME", root.join("home/.codex"))
        .env("TMPDIR", root)
        .env("PATH", "/usr/bin:/bin")
        .timeout(Duration::from_secs(180));
    if crate::retained_fixture::owner_env().is_some() {
        fixture_test::run_logged(&command, root, "fixture.stdout", "fixture.stderr")
            .assert_passed(&command);
    } else {
        fixture_test::run(&command);
    }
}

/// Installs the fixture Codex executable, whose server is [`provider`].
fn install_provider(root: &std::path::Path) -> std::path::PathBuf {
    let program = root.join("bin/codex");
    // exec keeps the listener in the actual owned provider process. A listener
    // in the test parent would not satisfy the native peer/ancestry proof.
    fs::write(
        &program,
        format!(
            r#"#!/bin/sh
set -eu
if [ "${{1:-}}" = resume ]; then
  : > "${{0%/*}}/../console-ready"
  exec /bin/sleep 300
fi
for arg in "$@"; do
  case "$arg" in unix://*) export CAGENTS_UPGRADE_SOCKET="${{arg#unix://}}" ;; esac
done
echo launch >> "$CAGENTS_UPGRADE_ROOT/provider-launches"
export {MODE}=provider
if [ -n "${{CAGENTS_UPGRADE_LAUNCHER:-}}" ]; then
  "$CAGENTS_UPGRADE_EXE" --exact '{TEST}' --include-ignored --nocapture &
  echo $! > "$CAGENTS_UPGRADE_ROOT/server-pid"
  wait
fi
exec "$CAGENTS_UPGRADE_EXE" --exact '{TEST}' --include-ignored --nocapture
"#
        ),
    )
    .unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
    program
}

/// A fresh Codex chat served by the fixture provider, owning its listener.
fn provider_session(
    root: &std::path::Path,
    program: &std::path::Path,
    proof: &HostSessionProof,
) -> Session {
    let mut source = Session {
        id: TerminalId::new(),
        launch: Launch {
            provider: Provider::Codex,
            recipe: LaunchRecipe {
                program: program.to_string_lossy().into_owned(),
                arguments: vec!["--remote".into(), "unix://".into()],
                working_directory: root.join("project"),
                environment: std::env::vars().collect(),
                unset_environment: Default::default(),
            },
            session_id: None,
            draft_model: None,
        },
        proof: None,
        terminal: None,
        owned_codex_listener: None,
        native_continuity: Default::default(),
    };
    assert!(source.claim_owned_codex_listener(root, proof));
    source
}

/// Waits until the provider owns a durable thread and has finished starting
/// it. Continuity is confirmed by the frame that names the thread, while the
/// actor may still be writing what that frame asked for.
fn wait_durable(handle: &crate::chat::runtime::Handle) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !matches!(handle.native_continuity(), NativeContinuity::Durable { .. })
        || handle.check_update_readiness() != Ok(crate::chat::runtime::UpdateReadiness::Idle)
    {
        assert!(
            Instant::now() < deadline,
            "provider did not become durable: failure={:?}, snapshot={:?}",
            handle.failure(),
            handle.snapshot(None)
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(handle.confirmed_session_id().as_deref(), Some(THREAD));
}

fn wait_until(mut condition: impl FnMut() -> bool, failure: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !condition() {
        assert!(Instant::now() < deadline, "{failure}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn completed_local_adapter(root: &std::path::Path) -> crate::chat::runtime::Handle {
    use crate::chat::protocol::{Adapter, ProcessSpec, Step};
    struct Local;
    impl Adapter for Local {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn command(&mut self, _: crate::chat::Command) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }
    let recipe = LaunchRecipe {
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: root.into(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    let spec = ProcessSpec::from(&recipe);
    let mut initial = Step::default();
    let store = crate::chat::runtime::preflight(&spec, &mut initial).unwrap();
    let handle =
        crate::chat::runtime::Handle::start(spec, Box::new(Local), initial, store, None, |_| {})
            .unwrap();
    handle.close().unwrap();
    handle
}

/// The fixture conversation's thread, which a session may choose with
/// `CAGENTS_UPGRADE_THREAD` so several can run at once.
fn fixture_thread() -> String {
    std::env::var("CAGENTS_UPGRADE_THREAD").unwrap_or_else(|_| THREAD.into())
}

// Each provider can record inputs while another is handling its continuation.
fn fixture_input_log(root: &std::path::Path, thread: &str) -> std::path::PathBuf {
    root.join(format!("queued-provider-inputs-{thread}"))
}

/// Leaves a command running apart from the provider, as a turn may.
fn leave_command(root: &std::path::Path) -> std::process::Child {
    use std::os::unix::process::CommandExt;

    let command = std::process::Command::new("/bin/sleep")
        .arg("60")
        .process_group(0)
        .spawn()
        .unwrap();
    fs::write(root.join("work-pid"), command.id().to_string()).unwrap();
    command
}

/// Closes a connection in order once the test asks for it.
fn hang_up_when_told(root: &std::path::Path, mut stream: std::os::unix::net::UnixStream) {
    let told = root.join("hang-up");
    thread::spawn(move || {
        use std::io::Write;

        while !told.exists() {
            thread::sleep(Duration::from_millis(10));
        }
        // An empty close frame.
        stream.write_all(&[0x88, 0]).unwrap();
    });
}

fn provider() {
    let thread = fixture_thread();
    let root = std::path::PathBuf::from(std::env::var_os("CAGENTS_UPGRADE_ROOT").unwrap());
    if root.join(format!("stall-{thread}")).exists() {
        // A server that never gets as far as binding its socket, as when
        // Codex stays blocked starting up.
        fs::write(
            root.join(format!("stalled-{thread}")),
            std::process::id().to_string(),
        )
        .unwrap();
        loop {
            std::thread::park();
        }
    }
    if root.join(format!("refuse-{thread}")).exists() {
        eprintln!("app-server control socket is already in use");
        std::process::exit(1);
    }
    // A Codex that doesn't name its version keeps its conversation only while
    // the daemon stays connected.
    let version =
        std::env::var("CAGENTS_UPGRADE_CODEX_VERSION").unwrap_or_else(|_| "0.157.1".into());
    let socket = std::env::var_os("CAGENTS_UPGRADE_SOCKET").unwrap();
    let listener = crate::descriptor::bind(socket).unwrap();
    // The retained server remains alive after the actor disconnects. Only an
    // explicit holder release should terminate this process.
    let mut turns = 0;
    let mut active = None;
    let mut queue = Vec::new();
    // Kept, as nobody waits for it.
    let mut work = Vec::new();
    for stream in listener.incoming() {
        let mut websocket = tungstenite::accept(stream.unwrap()).unwrap();
        while let Ok(message) = websocket.read() {
            if message.is_close() {
                break;
            }
            let Ok(text) = message.to_text() else {
                continue;
            };
            let frame: Value = serde_json::from_str(text).unwrap();
            let Some(id) = frame.get("id") else { continue };
            if frame["method"] == "thread/resume"
                && let Ok(thread) = std::env::var("CAGENTS_UPGRADE_EXPECT_RESUME")
            {
                assert_eq!(frame["params"]["threadId"].as_str(), Some(thread.as_str()));
            }
            // Every request the one retained server ever received, in order.
            if let Some(root) = std::env::var_os("CAGENTS_UPGRADE_ROOT") {
                use std::io::Write;
                let mut log = fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(std::path::Path::new(&root).join("provider-requests"))
                    .unwrap();
                writeln!(log, "{}", frame["method"].as_str().unwrap_or_default()).unwrap();
            }
            if frame["method"] == "thread/resume"
                && !std::path::Path::new(&std::env::var("CODEX_HOME").unwrap()).is_dir()
            {
                // Codex's own refusal once account storage no longer holds the rollout.
                let message = format!("no rollout found for thread id {thread}");
                websocket
                    .send(tungstenite::Message::Text(
                        json!({"id":id,"error":{"code":-32603,"message":message}})
                            .to_string()
                            .into(),
                    ))
                    .unwrap();
                continue;
            }
            let mut completion = None;
            let mut follows = None;
            let mut asks = None;
            let result = match frame["method"].as_str().unwrap() {
                "initialize" => {
                    json!({"userAgent":format!("cagents/{version} (Linux)"), "codexHome":std::env::var("CODEX_HOME").unwrap()})
                }
                "thread/resume" if frame["params"]["threadId"] == SUBAGENT => json!({
                    "thread":{"id":SUBAGENT,"status":{"type":"active","activeFlags":[]}},
                    "initialTurnsPage":{"nextCursor":null,"data":[
                        {"id":"delegated","status":"inProgress","items":[]}]}
                }),
                "thread/start" | "thread/resume" => {
                    let mut attached = json!({"thread":{"id":thread,"canAcceptDirectInput":true,"status":{"type":"idle"}},"model":"fixture-model"});
                    if let Ok(sandbox) = std::env::var("CAGENTS_UPGRADE_NAMES_MODE") {
                        let (approval, sandbox) = match sandbox.as_str() {
                            "dangerFullAccess" => ("never", "dangerFullAccess"),
                            "untrusted" => ("untrusted", "workspaceWrite"),
                            sandbox => ("on-request", sandbox),
                        };
                        attached["approvalPolicy"] = json!(approval);
                        attached["sandbox"] = json!({"type":sandbox});
                    }
                    attached
                }
                "turn/start" => {
                    if let Ok(how) = std::env::var("CAGENTS_UPGRADE_DROP_SOCKET") {
                        if how == "working" {
                            work.push(leave_command(&root));
                            let turn = json!({"id":"working","status":"inProgress","items":[]});
                            let item = json!({"type":"commandExecution","id":"step",
                                "command":"sleep 60","cwd":root,"status":"inProgress"});
                            for frame in [
                                json!({"method":"turn/started","params":{"threadId":thread,"turn":turn}}),
                                json!({"method":"item/started","params":{
                                    "threadId":thread,"turnId":"working","item":item}}),
                            ] {
                                websocket
                                    .send(tungstenite::Message::Text(frame.to_string().into()))
                                    .unwrap();
                            }
                        }
                        // Lost, not closed in order.
                        break;
                    }
                    let hangs_up = std::env::var("CAGENTS_UPGRADE_HANGS_UP");
                    match hangs_up.as_deref() {
                        Ok("unanswered") => {
                            websocket.close(None).unwrap();
                            while websocket.read().is_ok() {}
                            break;
                        }
                        Ok("idle") => {
                            work.push(leave_command(&root));
                            hang_up_when_told(&root, websocket.get_ref().try_clone().unwrap());
                        }
                        Ok("subagent") => {
                            hang_up_when_told(&root, websocket.get_ref().try_clone().unwrap());
                            follows = Some(json!({"method":"thread/started","params":{"thread":{
                                "id":SUBAGENT,"parentThreadId":thread,
                                "status":{"type":"active","activeFlags":[]}}}}));
                        }
                        Ok("question") => {
                            hang_up_when_told(&root, websocket.get_ref().try_clone().unwrap());
                            asks = Some(json!({
                                "id":"asked",
                                "method":"mcpServer/elicitation/request",
                                "params":{"threadId":thread,"turnId":null,"serverName":"fixture",
                                    "mode":"form","message":"Supply input","requestedSchema":{
                                        "type":"object","required":["name"],
                                        "properties":{"name":{"type":"string"}}}}
                            }));
                        }
                        _ => {}
                    }
                    assert_eq!(frame["params"]["threadId"], thread);
                    turns += 1;
                    let turn = format!("{}-{turns}", std::process::id());
                    let text = frame["params"]["input"][0]["text"].as_str().unwrap();
                    let in_turn = std::env::var("CAGENTS_UPGRADE_IN_TURN");
                    if text != HELD_PROMPT {
                        use std::io::Write;
                        let mut log = fs::OpenOptions::new()
                            .create(true)
                            .append(true)
                            .open(fixture_input_log(&root, &thread))
                            .unwrap();
                        let mut bodies = [FIRST_MESSAGE, SECOND_MESSAGE, QUEUED_PROMPT]
                            .into_iter()
                            .filter(|body| text.contains(body));
                        let body = if text == super::super::agent_execution::CONTINUE_AFTER_UPDATE {
                            CONTINUED
                        } else {
                            bodies.next().expect("one accepted message per prompt")
                        };
                        assert!(
                            bodies.next().is_none(),
                            "two messages in one provider prompt"
                        );
                        writeln!(log, "{body}").unwrap();
                        completion = Some(json!({"id":turn,"status":"completed","items":[]}));
                    } else {
                        assert!(active.replace(turn.clone()).is_none());
                        if in_turn.as_deref() == Ok("approval") {
                            follows = Some(json!({
                                "id":"asked",
                                "method":"item/commandExecution/requestApproval",
                                "params":{"threadId":thread,"turnId":turn,"itemId":"tool",
                                    "command":"echo asked"}
                            }));
                        }
                    }
                    if in_turn.as_deref() == Ok("queue") {
                        queue.push(json!({"id":"queued",
                            "clientUserMessageId":"queued",
                            "input":[{"type":"text","text":QUEUED_PROMPT}]}));
                        follows = Some(json!({
                            "method":"thread/queue/changed",
                            "params":{"threadId":thread}
                        }));
                    }
                    if in_turn.as_deref() == Ok("goal") {
                        follows = Some(json!({
                            "method":"thread/goal/updated",
                            "params":{"threadId":thread,"turnId":null,"goal":{
                                "objective":"Finish the fixture","status":"active"}}
                        }));
                    }
                    json!({"turn":{"id":turn,"status":"inProgress","items":[]}})
                }
                "turn/interrupt" => {
                    assert_eq!(frame["params"]["threadId"], thread);
                    let turn = active
                        .take()
                        .expect("the original turn must still be active");
                    assert_eq!(frame["params"]["turnId"], turn);
                    completion = Some(json!({
                        "id":turn,
                        "status":"interrupted",
                        "items":[]
                    }));
                    json!({})
                }
                // Never answered, though the server runs on unless it is told to end.
                "thread/settings/update" => {
                    if let Ok(then) = std::env::var("CAGENTS_UPGRADE_HANGS_UP") {
                        websocket.close(None).unwrap();
                        while websocket.read().is_ok() {}
                        if then == "ends" {
                            std::process::exit(0);
                        }
                    }
                    break;
                }
                "thread/queue/list" => json!({"data":queue,"nextCursor":null}),
                "thread/read" => json!({"thread":{"id":thread,"turns":[]}}),
                "thread/turns/list" | "thread/backgroundTerminals/list" | "thread/list" => {
                    json!({"data":[],"nextCursor":null})
                }
                // The adapter reads Codex's effective configuration for where it compacts.
                "config/read" => json!({"config":{},"layers":[]}),
                "thread/goal/get" => json!({"goal":null}),
                "model/list" | "skills/list" => json!({"data":[]}),
                method => panic!("unexpected provider request {method}"),
            };
            if websocket
                .send(tungstenite::Message::Text(
                    json!({"id":id,"result":result}).to_string().into(),
                ))
                .is_err()
            {
                break;
            }
            if let Some(frame) = follows {
                websocket
                    .send(tungstenite::Message::Text(frame.to_string().into()))
                    .unwrap();
            }
            if let Some(turn) = completion {
                websocket
                    .send(tungstenite::Message::Text(
                        json!({"method":"turn/completed","params":{"threadId":thread,"turn":turn}})
                            .to_string()
                            .into(),
                    ))
                    .unwrap();
            }
            // No turn waits for this one.
            if let Some(frame) = asks {
                websocket
                    .send(tungstenite::Message::Text(frame.to_string().into()))
                    .unwrap();
            }
        }
    }
}
