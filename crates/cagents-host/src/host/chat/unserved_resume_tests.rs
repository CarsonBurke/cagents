//! Reopening a saved Codex thread from Resume conversation. The picker issues
//! the thread with a bare `unix://` remote, naming the account's shared daemon.
use super::*;
use crate::host::agent_execution::tests::{fixture, isolated, isolated_with_private_linux_proc};
use crate::model::LaunchRecipe;
use serde_json::{Value, json};
use std::{
    os::unix::{fs::PermissionsExt, net::UnixListener},
    path::{Path, PathBuf},
    sync::mpsc,
};

/// The saved thread, distinct in each isolated test process: a test that
/// finds live owners by thread must not find another test's stand-ins.
fn thread_id() -> &'static str {
    static ID: std::sync::LazyLock<String> =
        std::sync::LazyLock::new(|| uuid::Uuid::new_v4().to_string());
    &ID
}

/// The saved thread as Resume conversation hands it to the daemon.
fn reopened(root: &Path) -> Session {
    Session {
        id: TerminalId::new(),
        native_continuity: chat::NativeContinuity::ReconnectOnly,
        owned_codex_listener: None,
        proof: None,
        terminal: None,
        launch: chat::Launch {
            provider: Provider::Codex,
            recipe: LaunchRecipe {
                program: root.join("bin/codex").to_str().unwrap().into(),
                arguments: ["resume", thread_id(), "--remote", "unix://"]
                    .map(String::from)
                    .into(),
                working_directory: root.join("project"),
                environment: BTreeMap::new(),
                unset_environment: Default::default(),
            },
            session_id: Some(thread_id().into()),
            draft_model: None,
        },
    }
}

/// Public resume preparation authenticates close receipts against the daemon
/// lease, even when no receipt exists. Model the real daemon startup and keep
/// its exact lease alive for the whole request flow.
fn daemon_lease(host: &SharedHost) -> crate::daemon::HostLease {
    let proof = host.lock().unwrap().proof().clone();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    crate::secure_file::prepare_private_directory(
        &crate::daemon::holder_registry::directory(crate::daemon::holder_registry::Kind::Native)
            .unwrap(),
    )
    .unwrap();
    lease
}

/// Real kernel writer ownership, without a rollout FD or provider argv that
/// main's process census could otherwise identify as this thread's execution.
struct ThreadWriter(std::fs::File);

impl ThreadWriter {
    fn hold(home: &Path) -> Self {
        use std::os::fd::AsRawFd;
        let locks = home.join("thread-writer-locks");
        std::fs::create_dir_all(&locks).unwrap();
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(locks.join(format!("{}.lock", thread_id())))
            .unwrap();
        assert_eq!(unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) }, 0);
        assert_kernel_writer(&locks.join(format!("{}.lock", thread_id())));
        Self(file)
    }
}

fn assert_kernel_writer(lock: &Path) {
    use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};
    let independent = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(lock)
        .unwrap();
    let result = unsafe { libc::flock(independent.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if result == 0 {
        assert_eq!(
            unsafe { libc::flock(independent.as_raw_fd(), libc::LOCK_UN) },
            0
        );
        panic!("the fixture's independent kernel probe found no writer");
    }
    assert_eq!(
        std::io::Error::last_os_error().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

fn unknown_writer_refusal(home: &Path) -> String {
    let lock = home
        .join("thread-writer-locks")
        .join(format!("{}.lock", thread_id()));
    let reason = format!(
        "Cannot inspect Codex thread writer lock {}: {}",
        lock.display(),
        std::io::Error::from_raw_os_error(libc::EWOULDBLOCK)
    );
    format!(
        "The old Codex execution could not be checked: {reason}. This conversation was not restarted. Restore access to this evidence and try again."
    )
}

fn assert_writer_refusal(message: &str, pid: impl std::fmt::Display, home: &Path, prefix: &str) {
    let known = format!("{prefix}{}", running_codex_process(pid));
    let unknown = format!("{prefix}{}", unknown_writer_refusal(home));
    assert!(
        message == known || message == unknown,
        "unexpected writer refusal: {message}"
    );
}

impl Drop for ThreadWriter {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        assert_eq!(unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) }, 0);
    }
}

const CODEX_ARGS_END: &str = "__END__";

/// Read a fake `bin/codex` receipt only once its trailing sentinel line is
/// present so the shell script needs no external `mv` fork (on macOS, a
/// `NOTE_FORK` marks `Tracker::lost_coverage = true` and blocks proved cleanup).
fn read_codex_arguments(path: &Path) -> Option<Vec<String>> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut lines: Vec<&str> = text.lines().collect();
    if lines.pop()? != CODEX_ARGS_END {
        return None;
    }
    Some(lines.into_iter().map(str::to_owned).collect())
}

/// A Codex stand-in that records its arguments and stays running without
/// forking a child process before `exec`.
fn install_codex(root: &Path) {
    let program = root.join("bin/codex");
    std::fs::write(
        &program,
        format!(
            "#!/bin/sh\nset -eu\nprintf '%s\\n' \"$@\" '{CODEX_ARGS_END}' > \"$HOME/../codex-arguments\"\nexec /bin/sleep 60\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
}

/// Serve the saved thread to the native adapter, reporting each method it
/// calls. Connections that only probe whether anything listens are passed over.
fn serve(listener: UnixListener, home: PathBuf, methods: mpsc::Sender<Value>) {
    serve_until(listener, home, methods, false, || false);
}

fn serve_until(
    listener: UnixListener,
    home: PathBuf,
    methods: mpsc::Sender<Value>,
    stall_resume: bool,
    cancelled: impl Fn() -> bool,
) {
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut websocket = loop {
        if cancelled() {
            return;
        }
        match crate::descriptor::accept(&listener) {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                if let Ok(websocket) = tungstenite::accept(stream) {
                    break websocket;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "the adapter never connected");
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("{error}"),
        }
    };
    loop {
        let message = match websocket.read() {
            Ok(message) if message.is_close() => break,
            Ok(message) => message,
            Err(_) => break,
        };
        let frame: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
        let Some(id) = frame.get("id").cloned() else {
            continue;
        };
        if stall_resume && frame["method"] == "thread/resume" {
            let _ = methods.send(frame);
            continue;
        }
        let thread = json!({"id":thread_id(),"canAcceptDirectInput":true,"status":{"type":"idle"}});
        let result = match frame["method"].as_str().unwrap() {
            "initialize" => json!({"userAgent":"codex/0.166.0","codexHome":home}),
            "thread/resume" => json!({"thread":thread,"model":"fixture-model"}),
            // The adapter reads Codex's effective configuration for where it compacts.
            "config/read" => json!({"config":{},"layers":[]}),
            "thread/goal/get" => json!({"goal":null}),
            "model/list" | "skills/list" => json!({"data":[]}),
            "thread/queue/list"
            | "thread/backgroundTerminals/list"
            | "thread/list"
            | "thread/turns/list" => {
                json!({"data":[],"nextCursor":null})
            }
            "thread/read" => json!({"thread":{"id":thread_id(),"turns":[]}}),
            method => panic!("unexpected Codex request {method}"),
        };
        let _ = methods.send(frame);
        if websocket
            .send(tungstenite::Message::Text(
                json!({"id":id,"result":result}).to_string().into(),
            ))
            .is_err()
        {
            break;
        }
    }
}

/// Wait until the adapter resumes the saved thread on whichever server it joined.
fn resumed(methods: &mpsc::Receiver<Value>) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let frame = methods
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("the saved thread was never resumed");
        if frame["method"] == "thread/resume" {
            assert_eq!(frame["params"]["threadId"], thread_id());
            return;
        }
    }
}

fn started(response: ServerResponse) -> Session {
    match response {
        ServerResponse::ChatAttached { session, .. } => session,
        other => panic!("the reopened thread did not start: {other:?}"),
    }
}

/// With no shared daemon serving the account, nothing owns the saved thread,
/// so it starts on a listener of its own rather than failing to join one.
#[test]
fn a_reopened_codex_thread_nothing_serves_starts_on_its_own_listener() {
    const NAME: &str = "host::chat::unserved_resume_tests::a_reopened_codex_thread_nothing_serves_starts_on_its_own_listener";
    if isolated(NAME).is_some() {
        return;
    }
    starts_on_its_own_listener(false);
}

/// Run by hand in a terminal, Codex names no server. Its thread used to ask
/// only for the shared daemon, and failed wherever none was running.
#[test]
fn a_codex_thread_run_by_hand_starts_on_its_own_listener() {
    const NAME: &str =
        "host::chat::unserved_resume_tests::a_codex_thread_run_by_hand_starts_on_its_own_listener";
    if isolated(NAME).is_some() {
        return;
    }
    starts_on_its_own_listener(true);
}

fn starts_on_its_own_listener(by_hand: bool) {
    let (host, _, path) = fixture();
    let root = path.parent().unwrap().to_owned();
    install_codex(&root);
    // The daemon's own layout, whose listener root does not exist yet. A
    // short path keeps its sockets within an address wherever TMPDIR is.
    let runtime = tempfile::tempdir_in("/tmp").unwrap();
    let layout = crate::host::chat::CodexListenerRoots::in_runtime_directory(runtime.path());
    assert_ne!(
        layout,
        crate::host::chat::CodexListenerRoots::at(std::env::temp_dir())
    );
    host.set_codex_listeners(layout);
    let mut requested = reopened(&root);
    if by_hand {
        requested.launch.recipe.arguments.truncate(2);
    }
    let requested = requested;
    let socket = runtime
        .path()
        .join("codex")
        .join(format!("cagents-codex-{}", requested.id))
        .join("control.sock");
    let (methods, received) = mpsc::channel();
    let server = {
        let (root, socket) = (root.clone(), socket.clone());
        thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            let arguments = loop {
                if let Some(arguments) = read_codex_arguments(&root.join("codex-arguments")) {
                    break arguments;
                }
                assert!(Instant::now() < deadline, "no Codex server was launched");
                thread::sleep(Duration::from_millis(10));
            };
            assert_eq!(
                arguments,
                [
                    "app-server",
                    "--listen",
                    &format!("unix://{}", socket.display())
                ]
            );
            serve(
                crate::descriptor::bind(&socket).unwrap(),
                root.join("home/.codex"),
                methods,
            );
        })
    };
    host.lock().unwrap().register_client(1);
    let session = started(
        start(
            &host,
            1,
            requested.clone(),
            None,
            false,
            None,
            Default::default(),
        )
        .unwrap(),
    );
    resumed(&received);
    assert_eq!(session.id, requested.id);
    assert_eq!(session.launch.session_id.as_deref(), Some(thread_id()));
    assert!(session.owns_codex_listener());
    assert_eq!(
        session.owned_codex_listener.as_ref().unwrap().socket,
        socket
    );
    assert_eq!(
        session.launch.recipe.arguments,
        [
            "resume".into(),
            thread_id().into(),
            "--remote".into(),
            format!("unix://{}", socket.display())
        ]
    );
    // Storage accepts the daemon's resolution as the one change it made.
    assert!(requested.resolved_to_owned_codex_listener(&session));

    // A second start of the same thread is refused rather than becoming
    // another writer on its own listener.
    let refusal = start(
        &host,
        1,
        reopened(&root),
        None,
        false,
        None,
        Default::default(),
    )
    .unwrap_err()
    .message;
    assert!(refusal.contains("already owns work"), "{refusal}");

    crate::host::finish_chat_shutdown(&host).unwrap();
    server.join().unwrap();
}

#[test]
fn headless_resume_reopens_the_exact_codex_chat_and_its_cli_view() {
    const NAME: &str = "host::chat::unserved_resume_tests::headless_resume_reopens_the_exact_codex_chat_and_its_cli_view";
    if isolated(NAME).is_some() {
        return;
    }
    resume_paired_fixture(PairedResume::Headless);
}

#[test]
fn boot_resume_finishes_the_pair_after_slow_provider_startup() {
    const NAME: &str = "host::chat::unserved_resume_tests::boot_resume_finishes_the_pair_after_slow_provider_startup";
    if isolated(NAME).is_some() {
        return;
    }
    resume_paired_fixture(PairedResume::SlowBoot);
}

#[test]
fn boot_resume_times_out_a_stalled_codex_thread_and_the_notice_retries_the_pair() {
    const NAME: &str = "host::chat::unserved_resume_tests::boot_resume_times_out_a_stalled_codex_thread_and_the_notice_retries_the_pair";
    if isolated(NAME).is_some() {
        return;
    }
    resume_paired_fixture(PairedResume::StalledBoot);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PairedResume {
    Headless,
    SlowBoot,
    StalledBoot,
}

fn resume_paired_fixture(mode: PairedResume) {
    use crate::{
        agent_execution::{Authority, Operation, Placement, Reply, directory::Scope, resume},
        host::agent_execution,
        model::{BootId, CardId, CardKind},
        workspace_model::{ModelEdit, views::Pane},
    };
    let boot = mode != PairedResume::Headless;
    let (host, _, path) = fixture();
    let _lease = daemon_lease(&host);
    let root = path.parent().unwrap();
    let program = root.join("bin/codex");
    std::fs::write(
        &program,
        format!(
            r#"#!/bin/sh
set -eu
case "$1" in
    app-server) receipt="$HOME/../codex-server" ;;
    resume|--remote) receipt="$HOME/../codex-view" ;;
    *) exit 1 ;;
esac
printf '%s\n' "$@" '{CODEX_ARGS_END}' > "$receipt"
exec /bin/sleep 60
"#
        ),
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    let runtime = tempfile::tempdir_in("/tmp").unwrap();
    host.set_codex_listeners(CodexListenerRoots::in_runtime_directory(runtime.path()));
    let mut saved = reopened(root);
    saved
        .launch
        .recipe
        .arguments
        .push("--dangerously-bypass-approvals-and-sandbox".into());
    let mut old_proof = host.lock().unwrap().proof().clone();
    if boot {
        old_proof.boot_id = BootId::new("earlier-boot");
    }
    saved.proof = Some(old_proof);
    saved.terminal = Some(Box::new(
        crate::terminal_ipc::TerminalDescriptor::relaunchable(
            saved.id,
            saved.launch.terminal_recipe().unwrap(),
            None,
        )
        .session,
    ));
    let store = agent_execution::registry(&host).unwrap();
    store
        .lock()
        .unwrap()
        .apply(&ModelEdit::SeedView {
            scope: Placement::Worktree {
                repository: root.join("project"),
                path: root.join("project"),
            },
            closed: vec![],
            panes: vec![Pane {
                id: CardId::new(),
                title: "Paired Codex".into(),
                user_title: None,
                agent_title: None,
                pending_terminal_start: false,
                width_fraction: 1.0,
                kind: CardKind::Chat(saved.clone()),
                scope: Some(root.join("project")),
            }],
        })
        .unwrap();
    let request = |operation| agent_execution::process(&host, Authority::default(), operation);
    let Reply::Stopped(found) =
        request(Operation::Stopped(resume::Scope::Sessions(Scope::All))).unwrap()
    else {
        panic!("expected stopped sessions");
    };
    assert_eq!(found.in_app_only, 0);
    assert_eq!(
        found
            .sessions
            .iter()
            .map(|entry| entry.id)
            .collect::<Vec<_>>(),
        [saved.id]
    );

    host.lock().unwrap().register_client(1);
    let terminal = crate::terminal_ipc::TerminalDescriptor::relaunchable(
        saved.id,
        LaunchRecipe {
            program: "/bin/cat".into(),
            arguments: vec![],
            working_directory: root.join("project"),
            environment: Default::default(),
            unset_environment: Default::default(),
        },
        None,
    )
    .session;
    crate::host::state::spawn_terminal(&host, 1, terminal, Default::default()).unwrap();
    let existing = host.lock().unwrap().terminals[&saved.id].handle.clone();
    assert!(request(Operation::Resume(saved.id.to_string())).is_err());
    assert!(
        !existing.is_completed(),
        "the existing terminal was left alone"
    );
    assert!(host.lock().unwrap().chats.is_empty());
    assert!(!root.join("codex-server").exists() && !root.join("codex-view").exists());
    existing.shutdown().unwrap();
    drop(host.lock().unwrap().retire_terminal(saved.id));

    let (methods, received) = mpsc::channel();
    let start_server = |first_attempt| {
        let server_root = root.to_path_buf();
        let server_host = host.clone();
        let methods = methods.clone();
        thread::spawn(move || {
            let arguments =
                crate::test_timing::wait_for("the resumed Codex server to start", || {
                    read_codex_arguments(&server_root.join("codex-server"))
                });
            let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
            let ["app-server", "--listen", address] = arguments.as_slice() else {
                panic!("unexpected server arguments {arguments:?}");
            };
            let socket = address.strip_prefix("unix://").unwrap();
            if first_attempt && mode == PairedResume::SlowBoot {
                crate::test_timing::wait_for("the daemon to publish the starting provider", || {
                    (!server_host.lock().unwrap().chats.is_empty()).then_some(())
                });
                // Cross the control request's five-second wait. The boot pass
                // must finish the pair once the same provider becomes ready.
                thread::sleep(Duration::from_millis(5_500));
            } else if first_attempt && mode == PairedResume::Headless {
                // Fail the first terminal spawn after the provider starts.
                std::fs::rename(
                    server_root.join("bin/codex"),
                    server_root.join("bin/codex.saved"),
                )
                .unwrap();
            }
            serve_until(
                crate::descriptor::bind(socket).unwrap(),
                server_root.join("home/.codex"),
                methods,
                first_attempt && mode == PairedResume::StalledBoot,
                || false,
            )
        })
    };
    let mut server = start_server(true);

    let running = if boot {
        let settings = crate::instance::settings_path().unwrap();
        std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
        let opted_in = crate::settings::AppSettings {
            resume_sessions_after_reboot: true,
            ..Default::default()
        };
        crate::settings::save(settings, &opted_in).unwrap();
        if mode == PairedResume::StalledBoot {
            use crate::notifications::{Application, Kind, Preferences};
            let notifications =
                crate::host::notifications::Broker::start(&host, Application::Cagents).unwrap();
            let notices = notifications.handle();
            notices.reload(Some(Preferences {
                message_previews: true,
                ..Default::default()
            }));
            host.services().set_notifications(Some(notices.clone()));
            {
                let _budget =
                    chat::runtime::scope_provider_startup_budget_for_test(Duration::from_secs(4));
                agent_execution::resume_after_boot(Arc::downgrade(&host));
            }
            server.join().unwrap();
            // The initialize reply reached the adapter and it asked for the
            // exact thread; that request never got a reply.
            resumed(&received);
            {
                let state = host.lock().unwrap();
                assert!(state.chats.is_empty() && state.chat_spawning.is_empty());
                assert!(state.terminals.is_empty() && !root.join("codex-view").exists());
            }
            assert_eq!(
                store
                    .lock()
                    .unwrap()
                    .chat_pane_descriptor(saved.id)
                    .unwrap()
                    .as_ref(),
                Some(&saved),
            );
            let notice = crate::test_timing::wait_for("the boot recovery notice", || {
                notices.snapshot().notices.into_iter().find(|notice| {
                    notice.event.evidence.kind == Kind::NotResumed
                        && notice.event.source_session() == Some(saved.id)
                })
            });
            let preview = notice.event.content.unwrap().preview;
            assert!(preview.contains("initialization timed out"), "{preview}");
            let short = crate::agent_execution::mailbox::short(saved.id);
            assert!(
                preview.ends_with(&format!("Then run `cagents resume {short}`.")),
                "{preview}"
            );

            std::fs::remove_file(root.join("codex-server")).unwrap();
            server = start_server(false);
            let Reply::Resumed(reopened) = request(Operation::Resume(short)).unwrap() else {
                panic!("expected the exact pair to resume after the timeout");
            };
            assert!(
                !reopened.already_running && !reopened.starting,
                "{reopened:?}"
            );
            reopened.session
        } else {
            agent_execution::resume_after_boot(Arc::downgrade(&host));
            *host.lock().unwrap().chats.keys().next().unwrap()
        }
    } else {
        let Reply::Resumed(first) = request(Operation::Resume(saved.id.to_string())).unwrap()
        else {
            panic!("expected a resumed conversation");
        };
        assert!(!first.already_running && !first.starting, "{first:?}");
        assert!(
            first
                .note
                .as_ref()
                .is_some_and(|note| note.contains("again to restore the paired terminal")),
            "{first:?}"
        );
        assert!(host.lock().unwrap().terminals.is_empty());
        assert_eq!(
            store
                .lock()
                .unwrap()
                .chat_pane_descriptor(saved.id)
                .unwrap()
                .as_ref(),
            Some(&saved),
            "a terminal failure must keep the saved pair available",
        );
        std::fs::rename(root.join("bin/codex.saved"), program).unwrap();

        let Reply::Resumed(reopened) = request(Operation::Resume(saved.id.to_string())).unwrap()
        else {
            panic!("expected a resumed pair");
        };
        assert!(
            reopened.already_running && !reopened.starting,
            "{reopened:?}"
        );
        assert_eq!(reopened.session, first.session, "retry reused the provider");
        assert_eq!(
            reopened.note.as_deref(),
            Some("Reopened its paired terminal.")
        );
        reopened.session
    };
    resumed(&received);
    let (current, worker) = {
        let state = host.lock().unwrap();
        let record = &state.chats[&running];
        let worker = &state.terminals[&running].handle;
        assert!(record.paired_terminal.as_ref().unwrap().same_worker(worker));
        assert_eq!(state.chats.len(), 1);
        assert_eq!(state.terminals.len(), 1);
        (record.current_session(), worker.clone())
    };
    assert_eq!(current.launch.session_id.as_deref(), Some(thread_id()));
    assert!(
        current.owns_codex_listener(),
        "the old daemon and server are gone"
    );
    let persisted = store
        .lock()
        .unwrap()
        .chat_pane_descriptor(current.id)
        .unwrap()
        .unwrap();
    assert_eq!(current, persisted);
    let arguments = crate::test_timing::wait_for("the paired CLI to record its arguments", || {
        read_codex_arguments(&root.join("codex-view"))
    });
    // The CLI joins the thread in the mode it is in, whatever the launch
    // recorded: Codex refuses permission options on another server's thread.
    assert_eq!(
        arguments,
        current
            .launch
            .terminal_recipe_with_permission_mode(None)
            .unwrap()
            .arguments,
    );
    assert!(
        !arguments.iter().any(|arg| arg.contains("dangerously")),
        "{arguments:?}"
    );
    let Reply::Resumed(again) = request(Operation::Resume(saved.id.to_string())).unwrap() else {
        panic!("expected already running");
    };
    assert!(again.already_running);
    assert!(
        host.lock().unwrap().terminals[&running]
            .handle
            .same_worker(&worker)
    );

    crate::host::finish_chat_shutdown(&host).unwrap();
    server.join().unwrap();
}

/// A shared daemon serving the account may own the saved thread, so the
/// reopened thread joins it and no other server is launched.
#[test]
fn a_reopened_codex_thread_joins_the_shared_daemon_serving_it() {
    const NAME: &str = "host::chat::unserved_resume_tests::a_reopened_codex_thread_joins_the_shared_daemon_serving_it";
    if isolated(NAME).is_some() {
        return;
    }
    let (host, _, path) = fixture();
    let _lease = daemon_lease(&host);
    let root = path.parent().unwrap().to_owned();
    install_codex(&root);
    let home = root.join("account");
    let _writer = ThreadWriter::hold(&home);
    let control = home.join("app-server-control");
    std::fs::create_dir_all(&control).unwrap();
    let listener = crate::descriptor::bind(control.join("app-server-control.sock")).unwrap();
    let (methods, received) = mpsc::channel();
    let server = thread::spawn(move || serve(listener, home, methods));
    host.lock().unwrap().register_client(1);
    let mut requested = reopened(&root);
    requested.launch.recipe.environment.insert(
        "CODEX_HOME".into(),
        root.join("account").to_str().unwrap().into(),
    );
    let ServerResponse::ChatResumePrepared { session: prepared } = process(
        &host,
        1,
        ClientRequest::ChatPrepareResume {
            source: requested.clone(),
        },
    )
    .unwrap() else {
        panic!("expected join-only preparation")
    };
    assert_eq!(
        prepared, requested,
        "preparation must not allocate or rewrite a bare source"
    );
    assert!(host.lock().unwrap().chat_spawning.is_empty());
    assert!(host.lock().unwrap().chats.is_empty());
    assert!(!root.join("codex-arguments").exists());
    let mut conflicting = requested.clone();
    conflicting.launch.recipe.arguments[1] = "another-thread".into();
    let refused = process(
        &host,
        1,
        ClientRequest::ChatPrepareResume {
            source: conflicting,
        },
    )
    .unwrap_err();
    assert_eq!(refused.code, ProtocolErrorCode::InvalidRequest);
    assert!(!refused.retryable, "a changed recipe is structural");
    let session = started(
        process(
            &host,
            1,
            ClientRequest::ChatStart {
                session: prepared,
                source: None,
                terminate_source: false,
                execution_environment: Default::default(),
            },
        )
        .unwrap(),
    );
    resumed(&received);
    assert!(
        !root.join("codex-arguments").exists(),
        "a live shared daemon must be joined without launching a private server"
    );
    assert!(!session.owns_codex_listener());
    assert_eq!(session.launch.recipe, requested.launch.recipe);
    crate::host::finish_chat_shutdown(&host).unwrap();
    server.join().unwrap();
}

#[test]
fn a_reopened_codex_thread_joins_a_long_published_shared_endpoint() {
    const NAME: &str = "host::chat::unserved_resume_tests::a_reopened_codex_thread_joins_a_long_published_shared_endpoint";
    if isolated(NAME).is_some() {
        return;
    }
    use std::os::unix::fs::MetadataExt;
    let (host, _, path) = fixture();
    let _lease = daemon_lease(&host);
    let root = path.parent().unwrap().to_owned();
    install_codex(&root);
    let home = root.join("long-account-directory-".repeat(6));
    let _writer = ThreadWriter::hold(&home);
    let control = home.join("app-server-control");
    std::fs::create_dir_all(&control).unwrap();
    let published = control.join("app-server-control.sock");
    assert!(published.as_os_str().as_encoded_bytes().len() >= 108);
    let actual = tempfile::tempdir_in("/tmp").unwrap();
    let socket = actual.path().join("server.sock");
    let listener = crate::descriptor::bind(&socket).unwrap();
    std::os::unix::fs::symlink(&socket, &published).unwrap();
    let before = std::fs::symlink_metadata(&published).unwrap();
    let before_target = std::fs::metadata(&published).unwrap();
    let (methods, received) = mpsc::channel();
    let server = thread::spawn(move || serve(listener, home, methods));
    host.lock().unwrap().register_client(1);
    let mut requested = reopened(&root);
    requested.launch.recipe.environment.insert(
        "CODEX_HOME".into(),
        control.parent().unwrap().to_str().unwrap().into(),
    );
    let ServerResponse::ChatResumePrepared { session: prepared } = process(
        &host,
        1,
        ClientRequest::ChatPrepareResume {
            source: requested.clone(),
        },
    )
    .unwrap() else {
        panic!("expected the exact shared join")
    };
    assert_eq!(
        prepared, requested,
        "long-path preparation preserves the entire descriptor"
    );
    assert!(host.lock().unwrap().chats.is_empty());
    assert!(host.lock().unwrap().chat_spawning.is_empty());
    let session = started(
        process(
            &host,
            1,
            ClientRequest::ChatStart {
                session: prepared,
                source: None,
                terminate_source: false,
                execution_environment: Default::default(),
            },
        )
        .unwrap(),
    );
    resumed(&received);
    assert!(!session.owns_codex_listener());
    assert_eq!(session.launch.recipe, requested.launch.recipe);
    assert!(
        !root.join("codex-arguments").exists(),
        "a long published endpoint is joined without a private server"
    );
    let after = std::fs::symlink_metadata(&published).unwrap();
    let after_target = std::fs::metadata(&published).unwrap();
    assert_eq!((before.dev(), before.ino()), (after.dev(), after.ino()));
    assert_eq!(
        (before_target.dev(), before_target.ino()),
        (after_target.dev(), after_target.ino())
    );
    crate::host::finish_chat_shutdown(&host).unwrap();
    server.join().unwrap();
}

#[test]
fn a_long_stale_shared_endpoint_waits_for_its_writer_then_reopens_privately() {
    long_stale_shared_endpoint_waits_for_writer(
        "host::chat::unserved_resume_tests::a_long_stale_shared_endpoint_waits_for_its_writer_then_reopens_privately",
        false,
    );
}

#[test]
#[cfg(target_os = "linux")]
// This case suppresses the Linux /proc/locks writer row. Darwin's real
// writer release still runs through the preceding long-endpoint test.
fn a_missing_writer_row_cannot_start_a_private_server_until_kernel_release() {
    long_stale_shared_endpoint_waits_for_writer(
        "host::chat::unserved_resume_tests::a_missing_writer_row_cannot_start_a_private_server_until_kernel_release",
        true,
    );
}

fn long_stale_shared_endpoint_waits_for_writer(name: &str, missing_row: bool) {
    // A peer still starting on the host can make the census refuse before
    // the proof reaches this fixture's writer lock or its release.
    if isolated_with_private_linux_proc(name).is_some() {
        return;
    }
    use std::os::unix::fs::MetadataExt;
    let (host, _, path) = fixture();
    let _lease = daemon_lease(&host);
    let root = path.parent().unwrap().to_owned();
    install_codex(&root);
    let home = root.join("long-stale-account-directory-".repeat(5));
    let writer = ThreadWriter::hold(&home);
    let table = missing_row.then(|| codex_owners::LockTableScope::new(String::new()));
    let control = home.join("app-server-control");
    std::fs::create_dir_all(&control).unwrap();
    let published = control.join("app-server-control.sock");
    assert!(published.as_os_str().as_encoded_bytes().len() >= 108);
    let runtime = tempfile::tempdir_in("/tmp").unwrap();
    let stale = runtime.path().join("stale.sock");
    drop(crate::descriptor::bind(&stale).unwrap());
    std::os::unix::fs::symlink(&stale, &published).unwrap();
    let entry = std::fs::symlink_metadata(&published).unwrap();
    let target = std::fs::metadata(&published).unwrap();
    host.set_codex_listeners(CodexListenerRoots::at(runtime.path().into()));
    host.lock().unwrap().register_client(1);
    let mut requested = reopened(&root);
    requested
        .launch
        .recipe
        .environment
        .insert("CODEX_HOME".into(), home.to_str().unwrap().into());
    let prepare = process(
        &host,
        1,
        ClientRequest::ChatPrepareResume {
            source: requested.clone(),
        },
    )
    .unwrap_err();
    assert!(prepare.retryable, "{prepare:?}");
    assert_eq!(prepare.code, ProtocolErrorCode::TerminalUnavailable);
    assert_writer_refusal(&prepare.message, std::process::id(), &home, "");
    if let Some(table) = &table {
        assert!(table.reads() > 0, "the controlled missing row was not read");
        assert_eq!(prepare.message, unknown_writer_refusal(&home));
        let boot = host.lock().unwrap().proof().boot_id.clone();
        assert_eq!(
            require_ended_codex_execution(&host, &requested, &boot)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
    let reads_before_start = table.as_ref().map_or(0, |table| table.reads());
    let refused = process(
        &host,
        1,
        ClientRequest::ChatStart {
            session: requested.clone(),
            source: None,
            terminate_source: false,
            execution_environment: Default::default(),
        },
    );
    if refused.is_ok() {
        crate::host::finish_chat_shutdown(&host).unwrap();
    }
    let refused = refused.unwrap_err();
    assert_writer_refusal(
        &refused.message,
        std::process::id(),
        &home,
        "Cannot restart Codex: ",
    );
    if let Some(table) = &table {
        assert!(
            table.reads() > reads_before_start,
            "Start did not read the controlled table"
        );
        assert_eq!(
            refused.message,
            format!("Cannot restart Codex: {}", unknown_writer_refusal(&home))
        );
    }
    assert!(refused.retryable, "{refused:?}");
    assert!(!root.join("codex-arguments").exists());
    assert!(host.lock().unwrap().chats.is_empty());
    assert!(host.lock().unwrap().chat_spawning.is_empty());
    assert!(!requested.owns_codex_listener());
    drop(writer);
    let ServerResponse::ChatResumePrepared { session: prepared } = process(
        &host,
        1,
        ClientRequest::ChatPrepareResume {
            source: requested.clone(),
        },
    )
    .unwrap() else {
        panic!("expected preparation after the writer exited")
    };
    // An ended owner's successor has a new presentation identity; its saved
    // Codex thread, recipe and account selection remain the same.
    assert_ne!(prepared.id, requested.id);
    assert_eq!(prepared.launch, requested.launch);
    assert_eq!(prepared.proof, requested.proof);
    assert_eq!(prepared.terminal, requested.terminal);
    assert_eq!(
        prepared.owned_codex_listener,
        requested.owned_codex_listener
    );
    assert_eq!(prepared.native_continuity, requested.native_continuity);
    let (methods, received) = mpsc::channel();
    let (server_root, server_home) = (root.clone(), home);
    let server = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        let arguments = loop {
            if let Some(arguments) = read_codex_arguments(&server_root.join("codex-arguments")) {
                break arguments;
            }
            assert!(
                Instant::now() < deadline,
                "no private replacement was launched after writer release"
            );
            thread::sleep(Duration::from_millis(10));
        };
        let socket = arguments.last().unwrap().strip_prefix("unix://").unwrap();
        serve(
            crate::descriptor::bind(socket).unwrap(),
            server_home,
            methods,
        );
    });
    let session = started(
        process(
            &host,
            1,
            ClientRequest::ChatStart {
                session: prepared,
                source: None,
                terminate_source: false,
                execution_environment: Default::default(),
            },
        )
        .unwrap(),
    );
    resumed(&received);
    assert!(session.owns_codex_listener());
    assert_eq!(session.launch.session_id, requested.launch.session_id);
    let after_entry = std::fs::symlink_metadata(&published).unwrap();
    let after_target = std::fs::metadata(&published).unwrap();
    assert_eq!(
        (entry.dev(), entry.ino()),
        (after_entry.dev(), after_entry.ino()),
        "shared discovery is never retired"
    );
    assert_eq!(
        (target.dev(), target.ino()),
        (after_target.dev(), after_target.ino())
    );
    crate::host::finish_chat_shutdown(&host).unwrap();
    server.join().unwrap();
}

#[test]
fn an_unknown_shared_endpoint_never_grants_a_private_server() {
    const NAME: &str = "host::chat::unserved_resume_tests::an_unknown_shared_endpoint_never_grants_a_private_server";
    if isolated(NAME).is_some() {
        return;
    }
    use std::os::unix::fs::MetadataExt;
    let (host, _, path) = fixture();
    let _lease = daemon_lease(&host);
    let root = path.parent().unwrap().to_owned();
    install_codex(&root);
    let home = root.join("home/.codex");
    let control = home.join("app-server-control");
    std::fs::create_dir_all(&control).unwrap();
    let shared = control.join("app-server-control.sock");
    host.lock().unwrap().register_client(1);
    for looped in [false, true] {
        if looped {
            std::os::unix::fs::symlink(&shared, &shared).unwrap();
        } else {
            std::fs::write(&shared, b"not a socket").unwrap();
        }
        let before = std::fs::symlink_metadata(&shared).unwrap();
        let mut source = reopened(&root);
        source
            .launch
            .recipe
            .environment
            .insert("CODEX_HOME".into(), home.to_str().unwrap().into());
        // There is no writer to mask a bad Unknown->Missing classification.
        // This checks the real filesystem boundary before the public flow.
        assert!(
            codex_owners::writer(
                Some(
                    &home
                        .join("thread-writer-locks")
                        .join(format!("{}.lock", thread_id()))
                ),
                thread_id()
            )
            .unwrap()
            .is_none()
        );
        assert_eq!(
            shared_codex_service(&source.launch, || Ok(())).unwrap(),
            SharedCodexService::Unknown
        );
        let ServerResponse::ChatResumePrepared { session: prepared } = process(
            &host,
            1,
            ClientRequest::ChatPrepareResume {
                source: source.clone(),
            },
        )
        .unwrap() else {
            panic!("expected preparation after ordinary ended-execution proof")
        };
        assert_eq!(prepared.launch, source.launch);
        assert!(!prepared.owns_codex_listener());
        assert!(
            process(
                &host,
                1,
                ClientRequest::ChatStart {
                    session: prepared,
                    source: None,
                    terminate_source: false,
                    execution_environment: Default::default()
                }
            )
            .is_err()
        );
        assert!(
            !root.join("codex-arguments").exists(),
            "unknown shared evidence must never become allocation authority"
        );
        let after = std::fs::symlink_metadata(&shared).unwrap();
        assert_eq!((before.dev(), before.ino()), (after.dev(), after.ino()));
        std::fs::remove_file(&shared).unwrap();
    }
}

#[test]
fn codex_constructor_io_is_retryable_but_recipe_conflicts_remain_blocked() {
    const NAME: &str = "host::chat::unserved_resume_tests::codex_constructor_io_is_retryable_but_recipe_conflicts_remain_blocked";
    if isolated(NAME).is_some() {
        return;
    }
    let (_host, _, path) = fixture();
    let root = path.parent().unwrap();
    let mut source = reopened(root);
    let home = root.join("missing-codex-home");
    source
        .launch
        .recipe
        .environment
        .insert("CODEX_HOME".into(), home.to_str().unwrap().into());
    let failure = chat::protocol::codex::create_for_start(&source.launch)
        .err()
        .expect("the actual home is absent");
    let failure = setup_error(failure);
    assert_eq!(failure.code, ProtocolErrorCode::TerminalUnavailable);
    assert!(failure.retryable, "{failure:?}");
    assert!(
        failure
            .message
            .contains("Cannot verify Codex account directory")
    );
    let control = home.join("app-server-control");
    std::fs::create_dir_all(&control).unwrap();
    let _listener = crate::descriptor::bind(control.join("app-server-control.sock")).unwrap();
    assert!(
        chat::protocol::codex::create_for_start(&source.launch).is_ok(),
        "repairing the same home/endpoint permits the same constructor"
    );
    source.launch.recipe.arguments[1] = "another-thread".into();
    let conflict = chat::protocol::codex::create_for_start(&source.launch)
        .err()
        .expect("the exact recipe no longer matches");
    let conflict = setup_error(conflict);
    assert_eq!(conflict.code, ProtocolErrorCode::InvalidRequest);
    assert!(!conflict.retryable, "{conflict:?}");
    assert_eq!(
        conflict.message,
        "Codex recipe resume ID does not match the selected thread"
    );
}

#[test]
fn a_replaced_shared_endpoint_remains_unknown() {
    const NAME: &str =
        "host::chat::unserved_resume_tests::a_replaced_shared_endpoint_remains_unknown";
    if isolated(NAME).is_some() {
        return;
    }
    let (_host, _, path) = fixture();
    let root = path.parent().unwrap();
    let home = root.join("home/.codex");
    let control = home.join("app-server-control");
    std::fs::create_dir_all(&control).unwrap();
    let shared = control.join("app-server-control.sock");
    let _original = crate::descriptor::bind(&shared).unwrap();
    let replacement = control.join("replacement.sock");
    drop(crate::descriptor::bind(&replacement).unwrap());
    let mut source = reopened(root);
    source
        .launch
        .recipe
        .environment
        .insert("CODEX_HOME".into(), home.to_str().unwrap().into());
    let service = shared_codex_service(&source.launch, || {
        std::fs::remove_file(&shared).unwrap();
        std::fs::rename(&replacement, &shared).unwrap();
        Ok(())
    })
    .unwrap();
    assert_eq!(
        service,
        SharedCodexService::Unknown,
        "another socket's refusal must not grant replacement-writer authority"
    );
}

#[test]
fn a_prepared_codex_resume_rechecks_the_shared_service_before_starting() {
    const NAME: &str = "host::chat::unserved_resume_tests::a_prepared_codex_resume_rechecks_the_shared_service_before_starting";
    if isolated(NAME).is_some() {
        return;
    }
    let (host, _, path) = fixture();
    let _lease = daemon_lease(&host);
    let root = path.parent().unwrap().to_owned();
    install_codex(&root);
    let home = root.join("home/.codex");
    let writer = ThreadWriter::hold(&home);
    let control = home.join("app-server-control");
    std::fs::create_dir_all(&control).unwrap();
    let shared = control.join("app-server-control.sock");
    let listener = crate::descriptor::bind(&shared).unwrap();
    host.lock().unwrap().register_client(1);
    let requested = reopened(&root);
    let ServerResponse::ChatResumePrepared { session: prepared } = process(
        &host,
        1,
        ClientRequest::ChatPrepareResume {
            source: requested.clone(),
        },
    )
    .unwrap() else {
        panic!("expected join-only preparation")
    };
    assert_eq!(prepared, requested);
    drop(listener);
    let refusal = process(
        &host,
        1,
        ClientRequest::ChatStart {
            session: prepared,
            source: None,
            terminate_source: false,
            execution_environment: Default::default(),
        },
    )
    .unwrap_err();
    assert!(refusal.retryable, "{refusal:?}");
    assert_writer_refusal(
        &refusal.message,
        std::process::id(),
        &home,
        "Cannot restart Codex: ",
    );
    let refuse_prepare = || {
        process(
            &host,
            1,
            ClientRequest::ChatPrepareResume {
                source: requested.clone(),
            },
        )
        .unwrap_err()
    };
    let prepare = refuse_prepare();
    assert_eq!(prepare.code, ProtocolErrorCode::TerminalUnavailable);
    assert!(
        prepare.retryable,
        "a live writer can end before Retry: {prepare:?}"
    );
    assert_writer_refusal(&prepare.message, std::process::id(), &home, "");
    let repeated = refuse_prepare();
    assert_eq!(repeated.code, prepare.code);
    assert_eq!(repeated.retryable, prepare.retryable);
    assert_writer_refusal(&repeated.message, std::process::id(), &home, "");
    assert!(
        !root.join("codex-arguments").exists(),
        "no private replacement was launched"
    );
    assert!(host.lock().unwrap().chat_spawning.is_empty());
    assert!(host.lock().unwrap().chats.is_empty());
    drop(writer);
    assert!(
        matches!(
            process(
                &host,
                1,
                ClientRequest::ChatPrepareResume { source: requested }
            ),
            Ok(ServerResponse::ChatResumePrepared { .. })
        ),
        "the same source prepares once its writer exits"
    );
}

/// A process outside this daemon with the thread loaded, such as a Codex CLI
/// or the desktop app, keeps its rollout open. With the shared daemon stopped,
/// the reopened thread is refused rather than started beside that writer.
#[test]
fn a_reopened_codex_thread_another_process_has_open_is_refused() {
    const NAME: &str = "host::chat::unserved_resume_tests::a_reopened_codex_thread_another_process_has_open_is_refused";
    if isolated(NAME).is_some() {
        return;
    }
    let (host, _, path) = fixture();
    let root = path.parent().unwrap().to_owned();
    install_codex(&root);
    let home = root.join("home/.codex");
    // A shared daemon that stopped without removing its endpoint.
    let control = home.join("app-server-control");
    std::fs::create_dir_all(&control).unwrap();
    drop(crate::descriptor::bind(control.join("app-server-control.sock")).unwrap());
    let sessions = home.join("sessions/2026/11/08");
    std::fs::create_dir_all(&sessions).unwrap();
    let rollout = sessions.join(format!("rollout-2026-11-08T12-00-00-{}.jsonl", thread_id()));
    std::fs::write(&rollout, b"").unwrap();
    let mut cli = std::process::Command::new("/bin/sh")
        .args(["-c", "exec /bin/sleep 30 3>>\"$0\""])
        .arg(&rollout)
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while super::codex_owners::writer(None, thread_id())
        .unwrap()
        .is_none()
    {
        assert!(
            Instant::now() < deadline,
            "the stand-in never opened its rollout"
        );
        thread::sleep(Duration::from_millis(10));
    }
    host.lock().unwrap().register_client(1);
    let refusal = start(
        &host,
        1,
        reopened(&root),
        None,
        false,
        None,
        Default::default(),
    )
    .unwrap_err();
    cli.kill().unwrap();
    cli.wait().unwrap();
    assert!(refusal.retryable, "{refusal:?}");
    assert!(
        refusal.message == format!("Cannot restart Codex: {}", running_codex_process(cli.id())),
        "{refusal:?}"
    );
    assert!(
        !root.join("codex-arguments").exists(),
        "no server was launched"
    );
    assert!(host.lock().unwrap().chat_spawning.is_empty());
}

/// Private app-servers do not publish the shared control socket. A server
/// retaining its writer lock must still prevent a second private server,
/// including when it has no rollout descriptor open at this instant.
#[test]
fn a_reopened_codex_thread_served_on_another_private_listener_is_refused() {
    const NAME: &str = "host::chat::unserved_resume_tests::a_reopened_codex_thread_served_on_another_private_listener_is_refused";
    if isolated(NAME).is_some() {
        return;
    }
    let (host, _, path) = fixture();
    let root = path.parent().unwrap().to_owned();
    install_codex(&root);
    let locks = root.join("home/.codex/thread-writer-locks");
    std::fs::create_dir_all(&locks).unwrap();
    let private = tempfile::tempdir_in("/tmp").unwrap();
    let socket = private.path().join("private.sock");
    let ready = private.path().join("ready");
    // Reap the fixture's writer even if an unexpected constructor or server
    // failure interrupts the assertions below.
    struct PrivateWriter(Option<std::process::Child>);
    impl PrivateWriter {
        fn id(&self) -> u32 {
            self.0.as_ref().unwrap().id()
        }

        fn stop(mut self) {
            let child = self.0.as_mut().unwrap();
            child.kill().unwrap();
            child.wait().unwrap();
            self.0 = None;
        }
    }
    impl Drop for PrivateWriter {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
    let server = PrivateWriter(Some(
        std::process::Command::new("/usr/bin/python3")
            .args([
                "-c",
                "import fcntl, pathlib, socket, sys, time\n\
             lock = open(sys.argv[1], 'w')\n\
             fcntl.flock(lock, fcntl.LOCK_EX)\n\
             listener = socket.socket(socket.AF_UNIX)\n\
             listener.bind(sys.argv[2])\n\
             listener.listen()\n\
             pathlib.Path(sys.argv[3]).touch()\n\
             time.sleep(30)",
            ])
            .arg(locks.join(format!("{}.lock", thread_id())))
            .arg(&socket)
            .arg(&ready)
            .spawn()
            .unwrap(),
    ));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready.exists() {
        assert!(
            Instant::now() < deadline,
            "the private server never became ready"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert_kernel_writer(&locks.join(format!("{}.lock", thread_id())));
    let writer_pid = server.id() as libc::pid_t;
    host.lock().unwrap().register_client(1);
    let requested = reopened(&root);
    // A stopped entry allocated for this pane must remain available to the
    // execution proof until every writer check has passed.
    host.set_codex_listeners(CodexListenerRoots::at(private.path().into()));
    let allocation = private
        .path()
        .join(format!("cagents-codex-{}", requested.id));
    std::fs::create_dir(&allocation).unwrap();
    std::fs::set_permissions(&allocation, std::fs::Permissions::from_mode(0o700)).unwrap();
    let allocated_socket = allocation.join("control.sock");
    drop(crate::descriptor::bind(&allocated_socket).unwrap());
    let before = std::fs::symlink_metadata(&allocated_socket).unwrap();
    // A writer-gate counterfactual must reach the explicit no-launch/inode
    // assertion, rather than time out connecting to its mistaken new server.
    let (cancel_fallback, fallback_cancelled) = mpsc::channel();
    let unexpected_server = {
        let (socket, home, record) = (
            allocated_socket.clone(),
            root.join("home/.codex"),
            root.join("codex-arguments"),
        );
        thread::spawn(move || {
            loop {
                match fallback_cancelled.recv_timeout(Duration::from_millis(10)) {
                    Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
                if record.exists() {
                    let (methods, _received) = mpsc::channel();
                    serve_until(
                        crate::descriptor::bind(socket).unwrap(),
                        home,
                        methods,
                        false,
                        || {
                            matches!(
                                fallback_cancelled.try_recv(),
                                Ok(()) | Err(mpsc::TryRecvError::Disconnected)
                            )
                        },
                    );
                    break;
                }
            }
        })
    };
    let result = start(
        &host,
        1,
        requested.clone(),
        None,
        false,
        None,
        Default::default(),
    );
    let repeated = start(&host, 1, requested, None, false, None, Default::default());
    // Clean up the fixture before checking the result, including a mutant
    // that incorrectly tries to launch the installed Codex stand-in.
    if result.is_ok() {
        crate::host::finish_chat_shutdown(&host).unwrap();
    }
    let _ = cancel_fallback.send(());
    unexpected_server.join().unwrap();
    server.stop();
    assert!(
        !root.join("codex-arguments").exists(),
        "no second private server was launched"
    );
    use std::os::unix::fs::MetadataExt;
    let after = std::fs::symlink_metadata(&allocated_socket)
        .expect("a live writer must prevent retirement of the pane's stopped endpoint");
    assert_eq!((before.dev(), before.ino()), (after.dev(), after.ino()));
    let refusal = result.unwrap_err();
    let repeated = repeated.unwrap_err();
    assert_eq!(refusal.code, ProtocolErrorCode::TerminalUnavailable);
    assert_eq!(repeated.code, refusal.code);
    assert_eq!(repeated.retryable, refusal.retryable);
    for failure in [&refusal, &repeated] {
        assert_writer_refusal(
            &failure.message,
            writer_pid,
            &root.join("home/.codex"),
            "Cannot restart Codex: ",
        );
    }
    assert!(
        refusal.retryable,
        "the same card may retry after its writer closes"
    );
    assert!(host.lock().unwrap().chat_spawning.is_empty());
}

#[test]
fn a_reopened_codex_thread_with_uninspectable_writer_evidence_refuses_retryably() {
    const NAME: &str = "host::chat::unserved_resume_tests::a_reopened_codex_thread_with_uninspectable_writer_evidence_refuses_retryably";
    if isolated(NAME).is_some() {
        return;
    }
    let (host, _, path) = fixture();
    let _lease = daemon_lease(&host);
    let root = path.parent().unwrap().to_owned();
    install_codex(&root);
    let locks = root.join("home/.codex/thread-writer-locks");
    std::fs::create_dir_all(&locks).unwrap();
    let lock = locks.join(format!("{}.lock", thread_id()));
    // A loop reliably makes the real lock lookup fail, including under root.
    // It must not be interpreted as evidence that the thread has no writer.
    std::os::unix::fs::symlink(&lock, &lock).unwrap();
    host.lock().unwrap().register_client(1);
    let prepared = process(
        &host,
        1,
        ClientRequest::ChatPrepareResume {
            source: reopened(&root),
        },
    )
    .unwrap_err();
    assert_eq!(prepared.code, ProtocolErrorCode::TerminalUnavailable);
    assert!(prepared.retryable, "{prepared:?}");
    assert!(
        prepared
            .message
            .contains("Cannot inspect Codex thread writer lock"),
        "{prepared:?}"
    );
    let refusal = start(
        &host,
        1,
        reopened(&root),
        None,
        false,
        None,
        Default::default(),
    )
    .unwrap_err();
    assert_eq!(refusal.code, ProtocolErrorCode::TerminalUnavailable);
    assert!(
        refusal
            .message
            .contains("Cannot inspect Codex thread writer lock"),
        "{refusal:?}"
    );
    assert!(
        refusal.retryable,
        "inspection may be repaired before retrying"
    );
    assert!(
        !root.join("codex-arguments").exists(),
        "an inspection failure must never launch a server"
    );
    assert!(host.lock().unwrap().chat_spawning.is_empty());
}

#[test]
fn reconnect_restarts_only_the_exact_managed_codex_chat() {
    const NAME: &str =
        "host::chat::unserved_resume_tests::reconnect_restarts_only_the_exact_managed_codex_chat";
    if isolated(NAME).is_some() {
        return;
    }
    reconnect_managed_codex(Reconnected::Window);
}

#[test]
fn a_resume_reconnects_a_managed_codex_chat_with_the_patience_of_any_other() {
    const NAME: &str = "host::chat::unserved_resume_tests::a_resume_reconnects_a_managed_codex_chat_with_the_patience_of_any_other";
    if isolated(NAME).is_some() {
        return;
    }
    reconnect_managed_codex(Reconnected::Resume);
}

/// An agent whose daemon was killed under it goes on without anybody opening
/// its pane.
#[test]
fn a_prompt_reconnects_a_managed_codex_chat_as_its_pane_would() {
    const NAME: &str = "host::chat::unserved_resume_tests::a_prompt_reconnects_a_managed_codex_chat_as_its_pane_would";
    if isolated(NAME).is_some() {
        return;
    }
    reconnect_managed_codex(Reconnected::Prompt);
}

/// The update counts on this shorter wait for each of its conversations.
#[test]
fn an_update_reconnects_a_managed_codex_chat_within_its_allowance() {
    const NAME: &str = "host::chat::unserved_resume_tests::an_update_reconnects_a_managed_codex_chat_within_its_allowance";
    if isolated(NAME).is_some() {
        return;
    }
    reconnect_managed_codex(Reconnected::Update);
}

/// Who has a managed Codex chat reopened after its daemon died.
#[derive(Clone, Copy)]
enum Reconnected {
    Window,
    Resume,
    Prompt,
    Update,
}

fn reconnect_managed_codex(by: Reconnected) {
    use crate::{
        agent_execution::{Destination, HostedSession, Origin},
        upgrade::handoff::CODEX_RECONNECT_CONFIRMATION,
    };

    let (host, mut request, path) = fixture();
    let root = path.parent().unwrap();
    install_codex(root);
    let _lease = daemon_lease(&host);
    let (proof, listeners) = {
        let state = host.lock().unwrap();
        (state.proof().clone(), state.codex_listeners.get())
    };
    let mut source = reopened(root);
    source.launch.session_id = None;
    source.launch.recipe.arguments = vec!["--remote".into(), "unix://".into()];
    let mut former = proof.clone();
    former.host_incarnation = crate::model::HostIncarnation::new("former-daemon");
    source.proof = Some(former.clone());
    assert!(listeners.claim(&mut source, &former));
    source.launch.session_id = Some(thread_id().into());
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.provider = Provider::Codex;
    let registry = super::super::agent_execution::registry(&host).unwrap();
    let agent = {
        let mut store = registry.lock().unwrap();
        let accepted = store.submit_agent(&Origin::User, &request, 1).unwrap();
        let binding = HostedSession::Chat(source.clone());
        store
            .reserve_agent_launch(accepted.agent.id, &binding)
            .unwrap();
        store.bind_agent(accepted.agent.id, None, binding).unwrap();
        accepted.agent.id
    };
    {
        let _wire = super::retained_admission_tests::HostClientWire::start_native(&host, &proof);
        let assert_can_reopen = || {
            let refused = crate::chat::client::ClientHandle::connect(
                crate::device::registry().primary(),
                source.clone(),
                crate::chat::Intent::RestoreExisting,
                None,
                false,
                |_| {},
            )
            .err()
            .expect("existing-only restore should leave the missing provider stopped");
            assert!(!root.join("codex-arguments").exists());
            assert_eq!(refused.recovery, crate::chat::Recovery::DaemonLost);
            assert!(host.lock().unwrap().chats.is_empty());
            assert_eq!(
                registry.lock().unwrap().agent(agent).unwrap().session,
                Some(HostedSession::Chat(source.clone()))
            );
        };
        assert_can_reopen();

        #[cfg(target_os = "linux")]
        {
            use crate::daemon::holder_registry::{
                Kind, Process, Record, directory, recovery_candidate, socket,
            };
            let directory = directory(Kind::Native).unwrap();
            let record = Record {
                version: 4,
                build: None,
                kind: Kind::Native,
                application: crate::instance::APPLICATION_ID.into(),
                boot: proof.boot_id.clone(),
                terminal: source.id,
                holder: Process {
                    pid: i32::MAX - 1,
                    start: 1,
                },
                root: Process {
                    pid: i32::MAX - 2,
                    start: 1,
                },
            };
            record.create(&directory).unwrap();
            let control = socket(&directory, source.id);
            assert_eq!(
                recovery_candidate(&control, Kind::Native).unwrap(),
                Some(record.clone())
            );
            assert!(!has_native_owner(&source).unwrap());
            assert_can_reopen();
            assert_eq!(
                recovery_candidate(&control, Kind::Native).unwrap(),
                Some(record.clone())
            );
            record.remove(&directory);
        }
    }
    host.lock().unwrap().register_client(1);
    let resolve = |source: &Session| upgrade_resolution::resolve(&host, 1, source);
    let mut other = source.clone();
    other.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
    assert!(resolve(&other).is_err());
    let direct_start = || {
        let mut direct = source.clone();
        direct.proof = Some(proof.clone());
        process(
            &host,
            1,
            ClientRequest::ChatStart {
                session: direct,
                source: None,
                terminate_source: false,
                execution_environment: Default::default(),
            },
        )
        .unwrap_err()
    };
    let refusal = direct_start();
    assert!(
        refusal.message.contains("agent's saved conversation"),
        "{refusal:?}"
    );
    let project = root.join("project");
    let temporarily_unavailable = root.join("project-unavailable");
    std::fs::rename(&project, &temporarily_unavailable).unwrap();
    let directory_refusal = resolve(&source).unwrap_err();
    assert!(
        directory_refusal.message.contains("project"),
        "{directory_refusal:?}"
    );
    assert_eq!(direct_start(), directory_refusal);
    std::fs::rename(temporarily_unavailable, project).unwrap();
    assert!(host.lock().unwrap().chats.is_empty());
    assert!(!root.join("codex-arguments").exists());

    let (methods, received) = mpsc::channel();
    let server = {
        let root = root.to_owned();
        let socket = source.owned_codex_listener.as_ref().unwrap().socket.clone();
        thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !root.join("codex-arguments").exists() {
                assert!(Instant::now() < deadline, "no Codex server was launched");
                thread::sleep(Duration::from_millis(10));
            }
            serve(
                crate::descriptor::bind(&socket).unwrap(),
                root.join("home/.codex"),
                methods,
            );
        })
    };
    let expected = match by {
        Reconnected::Window | Reconnected::Resume | Reconnected::Prompt => OPENING_SAVED,
        Reconnected::Update => CODEX_RECONNECT_CONFIRMATION,
    };
    codex_reconnect::CONFIRMING.set(Some(Box::new(move |patience: Duration| {
        assert_eq!(patience, expected);
        patience
    })));
    let recovered = match by {
        Reconnected::Window => resolve(&source).unwrap(),
        Reconnected::Resume => {
            assert!(
                codex_reconnect::restore_under_start_gate(&host, &source, registry.clone(), agent)
                    .unwrap()
            );
            resolve_upgrade(&host, &source).unwrap()
        }
        Reconnected::Prompt => {
            super::super::agent_execution::reopen_for_prompt(&host, &source).unwrap()
        }
        Reconnected::Update => {
            assert!(
                codex_reconnect::restore(&host, &source, CODEX_RECONNECT_CONFIRMATION).unwrap()
            );
            resolve_upgrade(&host, &source).unwrap()
        }
    };
    assert!(
        codex_reconnect::CONFIRMING.take().is_none(),
        "the reconnect never waited for its provider"
    );
    resumed(&received);
    assert_eq!(recovered.id, source.id);
    assert_eq!(recovered.launch, source.launch);
    assert_eq!(recovered.proof.as_ref(), Some(&proof));
    assert_eq!(
        registry.lock().unwrap().agent(agent).unwrap().session,
        Some(HostedSession::Chat(recovered.clone()))
    );
    assert_eq!(
        upgrade_resolution::resolve_existing(&host, 1, &source).unwrap(),
        recovered
    );
    let attached = process(
        &host,
        1,
        ClientRequest::ChatAttach {
            session: recovered.clone(),
        },
    )
    .unwrap();
    assert_eq!(started(attached), recovered);
    process(&host, 1, ClientRequest::ChatClose { chat_id: source.id }).unwrap();
    server.join().unwrap();
}

/// A run finished under a daemon that is gone. Its transcript opens without a
/// provider, and somebody's answer from there resumes the thread under the
/// agent that ran it.
#[test]
fn a_finished_codex_run_is_answered_after_a_restart() {
    const NAME: &str =
        "host::chat::unserved_resume_tests::a_finished_codex_run_is_answered_after_a_restart";
    if isolated(NAME).is_some() {
        return;
    }
    answer_a_finished_codex_run(chat::NativeContinuity::ReconnectOnly);
}

/// One whose provider could have outlived its daemon ended all the same, and
/// another version of Codex takes its thread up.
#[test]
fn a_finished_durable_codex_run_is_answered_after_a_restart() {
    const NAME: &str = "host::chat::unserved_resume_tests::a_finished_durable_codex_run_is_answered_after_a_restart";
    if isolated(NAME).is_some() {
        return;
    }
    answer_a_finished_codex_run(chat::NativeContinuity::Durable {
        provider_version: "0.172.0".into(),
    });
}

fn answer_a_finished_codex_run(continuity: chat::NativeContinuity) {
    use crate::{
        agent_execution::{Destination, HostedSession, State, Update},
        automations::{Definition, Schedule, SchedulePattern, SessionMode, Trigger, When},
    };

    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    install_codex(root);
    let _lease = daemon_lease(&host);
    let (proof, listeners) = {
        let state = host.lock().unwrap();
        (state.proof().clone(), state.codex_listeners.get())
    };
    let mut source = reopened(root);
    source.launch.session_id = None;
    source.launch.recipe.arguments = vec!["--remote".into(), "unix://".into()];
    // A real launch names its home, where the transcript is looked up.
    source
        .launch
        .recipe
        .environment
        .insert("HOME".into(), root.join("home").to_str().unwrap().into());
    let mut former = proof.clone();
    former.host_incarnation = crate::model::HostIncarnation::new("former-daemon");
    source.proof = Some(former.clone());
    assert!(listeners.claim(&mut source, &former));
    source.launch.session_id = Some(thread_id().into());
    source.native_continuity = continuity;

    let Destination::New(mut spec) = request.destination else {
        unreachable!()
    };
    spec.provider = Provider::Codex;
    let registry = super::super::agent_execution::registry(&host).unwrap();
    let agent = {
        let identity = crate::host::automations::target::Identity::capture(
            &std::fs::File::open(root.join("project")).unwrap(),
        )
        .unwrap();
        let mut store = registry.lock().unwrap();
        let automation = store
            .create_automation(
                Definition {
                    name: "Finished Codex fixture".into(),
                    prompt: "Look for one bug".into(),
                    agent: spec,
                    when: When::Schedule(Schedule {
                        pattern: SchedulePattern::Daily { hour: 3, minute: 0 },
                        timezone: "UTC".into(),
                    }),
                    builtin: None,
                    bot: Default::default(),
                    visibility: None,
                    session_mode: SessionMode::Fresh,
                    reuse_minutes: None,
                    account_chosen: false,
                    precheck: None,
                    command: None,
                },
                1,
                identity,
            )
            .unwrap();
        let accepted = store
            .claim_automation(
                automation.id,
                automation.execution_revision,
                None,
                Trigger::Manual {
                    request: uuid::Uuid::new_v4(),
                },
                None,
                true,
                None,
                2,
            )
            .unwrap()
            .accepted
            .unwrap();
        assert!(store.claim_agent_dispatch(&accepted, 2).unwrap());
        let ran = HostedSession::Chat(source.clone());
        store
            .bind_agent(accepted.agent.id, None, ran.clone())
            .unwrap();
        assert!(
            store
                .publish_automation_dispatch(accepted.agent.id, accepted.run.id)
                .unwrap()
                .is_some()
        );
        let mut run = accepted.run;
        for update in [
            Update::Started {
                provider_key: "codex-turn".into(),
            },
            Update::Finished {
                state: State::Succeeded,
                result: Default::default(),
            },
        ] {
            run = store
                .update_agent_run(run.id, run.revision, update, 3)
                .unwrap();
        }
        assert!(store.stop_agent_process(&ran, 4).unwrap());
        accepted.agent.id
    };
    let saved = root.join("home/.codex/sessions/2026/12/10");
    std::fs::create_dir_all(&saved).unwrap();
    let thread = thread_id();
    let records = [
        json!({"type":"session_meta","payload":{"id":thread}}),
        json!({"type":"response_item","payload":{
            "type":"message","role":"assistant",
            "content":[{"type":"output_text","text":"One bug, in the export"}]
        }}),
    ];
    std::fs::write(
        saved.join(format!("rollout-2026-12-10T00-00-00-{thread}.jsonl")),
        records.map(|record| record.to_string()).join("\n") + "\n",
    )
    .unwrap();

    const WINDOW: ClientId = 90;
    host.lock().unwrap().register_client(WINDOW);
    let reader = upgrade_resolution::resolve(&host, WINDOW, &source).unwrap();
    assert_eq!(reader.proof.as_ref(), Some(&proof));
    let reads = || {
        let state = host.lock().unwrap();
        state.chats[&source.id].handle().is_read_only_history()
    };
    let ended = || registry.lock().unwrap().agent_process_ended(agent).unwrap();
    let start = |session: &Session| {
        process(
            &host,
            WINDOW,
            ClientRequest::ChatStart {
                session: session.clone(),
                source: None,
                terminate_source: false,
                execution_environment: Default::default(),
            },
        )
    };
    assert!(reads() && ended());
    let mut other = reader.clone();
    other.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
    start(&other).expect_err("another conversation is not this run's");
    let project = root.join("project");
    let away = root.join("project-away");
    std::fs::rename(&project, &away).unwrap();
    let refused = start(&reader).expect_err("its folder is gone");
    assert!(refused.message.contains("project"), "{refused:?}");
    std::fs::rename(&away, &project).unwrap();
    assert!(!root.join("codex-arguments").exists());
    assert!(reads() && ended(), "the refused start left the transcript");

    let (methods, received) = mpsc::channel();
    let server = {
        let root = root.to_owned();
        let socket = source.owned_codex_listener.as_ref().unwrap().socket.clone();
        thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !root.join("codex-arguments").exists() {
                assert!(Instant::now() < deadline, "no Codex server was launched");
                thread::sleep(Duration::from_millis(10));
            }
            serve(
                crate::descriptor::bind(&socket).unwrap(),
                root.join("home/.codex"),
                methods,
            );
        })
    };
    let _wire = super::retained_admission_tests::HostClientWire::start_native(&host, &proof);
    let answering = crate::chat::client::ClientHandle::connect(
        crate::device::registry().primary(),
        reader.clone(),
        crate::chat::Intent::Start,
        None,
        false,
        |_| {},
    )
    .unwrap_or_else(|failure| panic!("the finished run was not resumed: {}", failure.message));
    resumed(&received);
    assert!(!reads() && !ended());
    let Some(HostedSession::Chat(running)) = registry.lock().unwrap().agent(agent).unwrap().session
    else {
        panic!("the agent lost its conversation");
    };
    assert_eq!(running.id, source.id);
    assert_eq!(running.launch, source.launch);
    assert_eq!(running.proof.as_ref(), Some(&proof));
    start(&reader).expect_err("the run already goes on");
    drop(answering);
    process(
        &host,
        WINDOW,
        ClientRequest::ChatAttach { session: running },
    )
    .expect("the window that read the run follows it");
    process(
        &host,
        WINDOW,
        ClientRequest::ChatClose { chat_id: source.id },
    )
    .unwrap();
    server.join().unwrap();
}
