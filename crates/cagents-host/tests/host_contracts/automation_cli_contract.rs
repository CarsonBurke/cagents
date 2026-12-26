use crate::{host_fixture, private_cli_capture};
use host_fixture::{Options, PrivateHostFixture, retained_fixture};
use private_cli_capture::{DEFAULT_CLI_ENVIRONMENT, PrivateEnvironment};
use serde_json::json;
use std::{
    fs,
    os::unix::{fs::PermissionsExt, process::CommandExt},
    path::Path,
    process::Command,
    thread,
    time::{Duration, Instant},
};

type Fixture = PrivateHostFixture;

const DAEMON_ENVIRONMENT: PrivateEnvironment = PrivateEnvironment {
    adopted_path: true,
    ..DEFAULT_CLI_ENVIRONMENT
};

impl PrivateHostFixture {
    fn set_incoming_soft_limit(command: &mut Command, soft_limit: Option<libc::rlim_t>) {
        if let Some(soft_limit) = soft_limit {
            // Set only the fixture daemon's incoming limit. The test process
            // and the other contracts running beside it retain their limits.
            unsafe {
                command.pre_exec(move || {
                    let mut limit = std::mem::zeroed();
                    if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    limit.rlim_cur = soft_limit;
                    if libc::setrlimit(libc::RLIMIT_NOFILE, &limit) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
    }

    fn with_inherited_file_limit() -> Self {
        Self::with_soft_limit(None)
    }

    fn data_directory(&self) -> std::path::PathBuf {
        #[cfg(target_os = "linux")]
        {
            self.root
                .path()
                .join("data")
                .join(cagents::instance::STORAGE_NAME)
        }
        #[cfg(target_os = "macos")]
        {
            self.root
                .path()
                .join("home/Library/Application Support")
                .join(format!("dev.cagents.{}", cagents::instance::STORAGE_NAME))
        }
    }

    fn with_soft_limit(soft_limit: Option<libc::rlim_t>) -> Self {
        Self::with_soft_limit_and_branch(soft_limit, "main")
    }

    fn with_soft_limit_and_branch(soft_limit: Option<libc::rlim_t>, branch: &str) -> Self {
        let mut fixture = Self::unstarted(Duration::from_secs(10));
        // Own the checkout identity even if TMPDIR is inside another repository.
        fixture.init_project(branch, false);
        fixture.start_daemon_with(|command| Self::set_incoming_soft_limit(command, soft_limit));
        fixture
    }

    fn unstarted(readiness_timeout: Duration) -> Self {
        Self::new_unstarted(Options {
            daemon_environment: DAEMON_ENVIRONMENT,
            cli_environment: DEFAULT_CLI_ENVIRONMENT,
            readiness_timeout,
            command_timeout: Duration::from_secs(20),
            close_timeout: Duration::from_secs(20),
        })
    }

    fn restart(&mut self) {
        assert!(
            self.output(&["daemon", "stop", "--require-empty"])
                .status
                .success()
        );
        self.wait_for_stopped_daemon();
        self.start_daemon();
    }
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn daemon_stop_then_start_waits_for_the_original_process_to_exit() {
    if retained_fixture::run_isolated() {
        return;
    }
    let mut fixture = Fixture::with_inherited_file_limit();
    let stopped = fixture.cli(&["daemon", "stop", "--require-empty"]);
    assert_eq!(stopped["stopped"], true, "{stopped}");
    assert!(
        fixture.daemon_exited().unwrap(),
        "successful stop returned before the original daemon exited"
    );
    // Use the public start immediately, with no sleep, status poll or lease wait.
    fixture.cli(&["daemon", "start"]);
    let after = fixture.cli(&["daemon", "status"]);
    assert_eq!(after["running"], true, "{after}");
    let stopped = fixture.cli(&["daemon", "stop", "--require-empty"]);
    assert_eq!(stopped["stopped"], true, "{stopped}");
}

#[test]
fn private_daemon_readiness_rejects_a_different_live_pid() {
    let mut fixture = Fixture::with_inherited_file_limit();
    let owned = fixture.daemon_pid();
    let contender = std::process::id();
    let result = Fixture::socket_has_owned_peer(
        &fixture.socket_path(),
        contender,
        Instant::now() + Duration::from_secs(2),
    );
    fixture.kill_daemon();
    assert_ne!(contender, owned);
    let error = result.unwrap_err();
    assert!(
        error.contains(&format!("private daemon socket belongs to pid {owned}")),
        "{error}"
    );
    assert!(
        error.contains(&format!("expected owned child {contender}")),
        "{error}"
    );
}

#[test]
fn failed_readiness_leaves_a_foreign_socket_alone_during_cleanup() {
    let mut fixture = Fixture::unstarted(Duration::from_secs(2));
    let socket = fixture.socket_path();
    fs::create_dir_all(socket.parent().unwrap()).unwrap();
    let _listener = cagents::descriptor::with_socket_address(&socket, |address| {
        std::os::unix::net::UnixListener::bind(address)
    })
    .unwrap();
    let mut command = DAEMON_ENVIRONMENT.command(fixture.root.path(), "/bin/sleep");
    command.arg("30");
    let failure = fixture.start_command(command).unwrap_err();
    assert!(failure.contains("expected owned child"), "{failure}");
    let pid = fixture.daemon_pid();
    let root = fixture.root.path().to_owned();
    fixture.root.disable_cleanup(true);
    drop(fixture);

    assert!(fs::read_dir(&root).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("cleanup-")
    }));
    let mut status = 0;
    assert_eq!(
        unsafe { libc::waitpid(pid as libc::pid_t, &mut status, libc::WNOHANG) },
        -1
    );
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ECHILD)
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_live_process_without_a_control_reply_is_not_ready() {
    // This is the status response during the real pre-bind startup window.
    let mut status = json!({"ok":true,"data":{"running":true,"daemon_version":null}});
    assert!(!Fixture::ready_status(&status));
    status["data"]["daemon_version"] = "".into();
    assert!(!Fixture::ready_status(&status));
    status["data"]["daemon_version"] = "verified-daemon-build".into();
    assert!(Fixture::ready_status(&status));
    status["data"]["running"] = false.into();
    assert!(!Fixture::ready_status(&status));

    let mut fixture = Fixture::unstarted(Duration::from_secs(1));
    let mut command = DAEMON_ENVIRONMENT.command(fixture.root.path(), "/bin/sleep");
    command.arg("30");
    let error = fixture.start_command(command).unwrap_err();
    assert!(error.contains("readiness deadline expired"), "{error}");
    assert!(!fixture.daemon_exited().unwrap());
    fixture.kill_daemon();
}

#[test]
fn private_daemon_reports_early_exit_with_its_log() {
    let mut fixture = Fixture::unstarted(Duration::from_secs(10));
    let mut command = DAEMON_ENVIRONMENT.command(fixture.root.path(), "/bin/sh");
    command.args(["-c", "printf 'expected startup error\n' >&2; exit 37"]);
    let error = fixture.start_command(command).unwrap_err();
    assert!(
        error.contains("exited before readiness: exit status: 37"),
        "{error}"
    );
    assert!(error.contains("expected startup error"), "{error}");
    assert!(fixture.daemon_exited().unwrap());
}

#[test]
#[cfg(target_os = "linux")]
fn private_replacement_daemon_is_reaped_after_an_assertion_fails() {
    if retained_fixture::run_isolated() {
        return;
    }
    let mut fixture = Fixture::with_inherited_file_limit();
    let original = fixture.daemon_pid();
    fixture.kill_daemon();
    assert!(fixture.daemon_exited().unwrap());
    fixture.start_daemon();
    let replacement = fixture.daemon_pid();
    assert_ne!(replacement, original);
    let root = fixture.root.path().to_owned();
    let failure = std::panic::catch_unwind(move || {
        let _fixture = fixture;
        assert_eq!(1, 2, "deliberate fixture assertion");
    })
    .unwrap_err();
    assert!(
        failure
            .downcast_ref::<String>()
            .is_some_and(|message| { message.contains("deliberate fixture assertion") })
    );
    for pid in [original, replacement] {
        let mut status: libc::siginfo_t = unsafe { std::mem::zeroed() };
        assert_eq!(
            unsafe {
                libc::waitid(
                    libc::P_PID,
                    pid,
                    &mut status,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                )
            },
            -1,
            "private process {pid} was still owned by this test"
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
    }
    // Failure preserves diagnostics. This test owns the generated root.
    fs::remove_dir_all(root).unwrap();
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn enabled_automation_dispatches_without_a_window_and_restart_does_not_repeat_it() {
    if retained_fixture::run_isolated() {
        return;
    }
    let mut fixture = Fixture::with_inherited_file_limit();
    let project = fixture.root.path().join("project");
    fixture.cli(&["project", "open", project.to_str().unwrap()]);
    let provider = fixture.root.path().join("bin/claude");
    fs::write(
        &provider,
        include_str!("../../../../tests/fixtures/automation-claude.sh"),
    )
    .unwrap();
    fs::set_permissions(&provider, fs::Permissions::from_mode(0o700)).unwrap();
    fs::create_dir(fixture.root.path().join("home/.claude")).unwrap();
    let now = jiff::Timestamp::now().to_zoned(jiff::tz::TimeZone::UTC);
    let minute = now.timestamp().as_millisecond() as u64 / 60_000 * 60_000;
    let local = now.datetime().strftime("%Y-%m-%dT%H:%M").to_string();
    let definition = json!({
        "name": "Scheduled provider fixture", "prompt": "Return a fixture result",
        "agent": {"provider": "Claude", "account": null,
            "target": {"repository": project, "directory": project, "channel": null},
            "surface": "Chat", "model": null, "permission_mode": null},
        "schedule": {"pattern": {"daily": {"hour": now.hour(), "minute": now.minute()}}, "timezone": "UTC"},
        "session_mode": "fresh", "precheck": null
    });
    let path = fixture.root.path().join("scheduled.json");
    fs::write(&path, serde_json::to_vec(&definition).unwrap()).unwrap();
    let created = fixture.cli(&[
        "automation",
        "create",
        "--definition",
        path.to_str().unwrap(),
    ]);
    let id = created["automation"]["id"].as_str().unwrap().to_owned();
    let revision = created["automation"]["revision"]
        .as_u64()
        .unwrap()
        .to_string();
    let enabled = fixture.cli(&[
        "automation",
        "enable",
        &id,
        "--revision",
        &revision,
        "--confirm",
    ]);
    assert_eq!(enabled["automation"]["enabled"], true);
    assert!(
        fixture
            .output(&["daemon", "stop", "--require-empty"])
            .status
            .success()
    );
    fixture.wait_for_stopped_daemon();
    // Simulate a persisted deadline that became due while the daemon was
    // absent. Only its clock cursor changes; the CLI already recorded consent
    // for this exact target/account/schedule. No wall-clock minute wait.
    let database = fixture
        .root
        .path()
        .join("data")
        .join(cagents::instance::STORAGE_NAME)
        .join("workspace-model.sqlite3");
    let connection = rusqlite::Connection::open(database).unwrap();
    let next = json!({"due_ms": minute, "local": local}).to_string();
    connection.execute("UPDATE automations SET next_due_ms=?2, record=json_set(record,'$.next',json(?3)), summary=json_set(summary,'$.next',json(?3)) WHERE id=?1",
        rusqlite::params![id, minute, next]).unwrap();
    drop(connection);
    fixture.start_daemon();
    let deadline = Instant::now() + Duration::from_secs(15);
    let firing = loop {
        let history = fixture.cli_until(&["automation", "history", &id], deadline);
        let entries = history["history"]["firings"].as_array().unwrap();
        if let Some(firing) = entries.first() {
            if firing["state"] == "succeeded" {
                let shown = fixture.cli_until(&["automation", "show", &id], deadline);
                if shown["automation"]["active_firing"].is_null() {
                    break firing["id"].as_str().unwrap().to_owned();
                }
            }
            assert!(
                !matches!(firing["state"].as_str(), Some("failed" | "interrupted")),
                "scheduled run failed: {history}"
            );
        }
        assert!(
            Instant::now() < deadline,
            "scheduled run did not settle: {history}"
        );
        thread::sleep(Duration::from_millis(50));
    };
    let detail = fixture.cli(&["automation", "run", &firing]);
    assert!(
        detail["run"]["run"]["result"]["text"]
            .as_str()
            .unwrap()
            .contains("SCHEDULED_RESULT")
    );
    // A visible fresh run keeps its conversation in the workspace as history
    // (#7600), with its provider stopped before the firing released its slot.
    assert_eq!(detail["run"]["agent"]["closed"], false);
    assert_eq!(
        fixture.cli(&["chat", "capacity"])["used"],
        0,
        "fresh session cleanup is proved before releasing its slot"
    );
    let target = cagents::notifications::Target::AgentRun(
        detail["run"]["run"]["id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap(),
    );
    let socket = fixture
        .root
        .path()
        .join("run")
        .join(cagents::instance::RUNTIME_SUBDIRECTORY)
        .join(cagents::terminal_ipc::SOCKET_FILE_NAME);
    let mut client = cagents::control::ControlClient::connect(&socket).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let notice = loop {
        let snapshot = client.read_notifications().unwrap();
        if let Some(notice) = snapshot
            .notices
            .iter()
            .find(|notice| notice.event.target() == target)
        {
            assert_eq!(
                snapshot.notices.len(),
                1,
                "provider evidence must not create a duplicate session alert"
            );
            break notice.clone();
        }
        assert!(
            Instant::now() < deadline,
            "run attention was not journaled: {snapshot:?}"
        );
        thread::sleep(Duration::from_millis(20));
    };
    client.acknowledge_notification(notice.id).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !client
        .read_notifications()
        .unwrap()
        .notices
        .iter()
        .any(|current| current.id == notice.id && current.acknowledged)
    {
        assert!(
            Instant::now() < deadline,
            "acknowledgement was not journaled"
        );
        thread::sleep(Duration::from_millis(20));
    }
    drop(client);
    fixture.restart();
    let mut client = cagents::control::ControlClient::connect(&socket).unwrap();
    // The daemon accepts connections before its notification broker finishes
    // restoring the journal. Observe that asynchronous restoration explicitly.
    let deadline = Instant::now() + Duration::from_secs(5);
    let snapshot = loop {
        let snapshot = client.read_notifications().unwrap();
        if snapshot
            .notices
            .iter()
            .any(|current| current.id == notice.id)
        {
            break snapshot;
        }
        assert!(
            Instant::now() < deadline,
            "run attention was not restored: {snapshot:?}"
        );
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(snapshot.notices.len(), 1);
    assert_eq!(snapshot.notices[0].id, notice.id);
    assert_eq!(snapshot.notices[0].event.target(), target);
    assert!(snapshot.notices[0].acknowledged);
    assert_eq!(
        fixture.cli(&["automation", "history", &id])["history"]["firings"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        fs::read_to_string(fixture.root.path().join("prompts")).unwrap(),
        "prompt\n"
    );
}

#[test]
fn precheck_preserves_shell_limits_and_requires_cleanup_ownership() {
    #[cfg(target_os = "linux")]
    if retained_fixture::run_isolated() {
        return;
    }
    let mut incoming: libc::rlimit = unsafe { std::mem::zeroed() };
    assert_eq!(
        unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut incoming) },
        0
    );
    assert!(
        incoming.rlim_max > 64,
        "fixture needs room below the hard limit"
    );
    let soft_limit = incoming.rlim_cur.min(1024).min(incoming.rlim_max - 1);
    let fixture = Fixture::with_soft_limit(Some(soft_limit));
    let project = fixture.root.path().join("project");
    fixture.cli(&["project", "open", project.to_str().unwrap()]);
    let definition = json!({
        "name": "Descriptor limit fixture", "prompt": "must never launch a provider",
        "agent": { "provider": "Omp", "account": null,
            "target": {"repository": project, "directory": project, "channel": null},
            "surface": "Chat", "model": null, "permission_mode": null },
        "schedule": {"pattern": {"daily": {"hour": 3, "minute": 0}}, "timezone": "UTC"},
        "session_mode": "fresh",
        "precheck": {"command": "ulimit -Sn > soft-limit; ulimit -Hn > hard-limit; exit 1", "timeout_seconds": 2}
    });
    let path = fixture.root.path().join("definition.json");
    fs::write(&path, serde_json::to_vec(&definition).unwrap()).unwrap();
    let created = fixture.cli(&[
        "automation",
        "create",
        "--definition",
        path.to_str().unwrap(),
    ]);
    let id = created["automation"]["id"].as_str().unwrap();
    let revision = created["automation"]["execution_revision"]
        .as_u64()
        .unwrap()
        .to_string();
    let accepted = fixture.cli(&[
        "automation",
        "run-now",
        id,
        "--execution-revision",
        &revision,
        "--request-id",
        &uuid::Uuid::new_v4().to_string(),
        "--confirm",
    ]);
    let firing = accepted["firing"]["id"].as_str().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    #[cfg(target_os = "linux")]
    let expected_state = "skipped";
    #[cfg(target_os = "macos")]
    let expected_state = "failed";
    loop {
        let detail = fixture.cli_until(&["automation", "run", firing], deadline);
        if detail["run"]["firing"]["state"] == expected_state {
            assert!(detail["run"]["run"].is_null());
            // Darwin cannot guarantee that a precheck's escaped descendants
            // are gone. The supervisor must refuse before running the shell.
            #[cfg(target_os = "macos")]
            assert!(
                detail["run"]["firing"]["diagnostic"]
                    .as_str()
                    .unwrap()
                    .contains("The first command could not be started: "),
                "{detail}"
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "precheck did not settle: {detail}"
        );
        thread::sleep(Duration::from_millis(50));
    }
    #[cfg(target_os = "linux")]
    {
        let limit_text = |limit: libc::rlim_t| {
            if limit == libc::RLIM_INFINITY {
                "unlimited".to_owned()
            } else {
                limit.to_string()
            }
        };
        assert_eq!(
            fs::read_to_string(project.join("soft-limit"))
                .unwrap()
                .trim(),
            limit_text(soft_limit)
        );
        assert_eq!(
            fs::read_to_string(project.join("hard-limit"))
                .unwrap()
                .trim(),
            limit_text(incoming.rlim_max)
        );
        let daemon_limits =
            fs::read_to_string(format!("/proc/{}/limits", fixture.daemon_pid())).unwrap();
        let mut fields = daemon_limits
            .lines()
            .find_map(|line| line.strip_prefix("Max open files"))
            .unwrap()
            .split_whitespace();
        assert_eq!(fields.next().unwrap(), limit_text(incoming.rlim_max));
        assert_eq!(fields.next().unwrap(), limit_text(incoming.rlim_max));
    }
    #[cfg(target_os = "macos")]
    {
        assert!(!project.join("soft-limit").exists());
        assert!(!project.join("hard-limit").exists());
    }
    let mut unchanged: libc::rlimit = unsafe { std::mem::zeroed() };
    assert_eq!(
        unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut unchanged) },
        0
    );
    assert_eq!(unchanged.rlim_cur, incoming.rlim_cur);
    assert_eq!(unchanged.rlim_max, incoming.rlim_max);
}

#[test]
fn run_attention_rejected_by_the_journal_survives_a_killed_daemon() {
    #[cfg(target_os = "linux")]
    if retained_fixture::run_isolated() {
        return;
    }
    let mut fixture = Fixture::with_inherited_file_limit();
    let project = fixture.root.path().join("project");
    fixture.cli(&["project", "open", project.to_str().unwrap()]);
    let provider = fixture.root.path().join("bin/claude");
    fs::write(
        &provider,
        include_str!("../../../../tests/fixtures/automation-claude.sh"),
    )
    .unwrap();
    fs::set_permissions(&provider, fs::Permissions::from_mode(0o700)).unwrap();
    fs::create_dir(fixture.root.path().join("home/.claude")).unwrap();
    let now = jiff::Timestamp::now().to_zoned(jiff::tz::TimeZone::UTC);
    let definition = json!({
        "name": "Attention fixture", "prompt": "Return a fixture result",
        "agent": {"provider": "Claude", "account": null,
            "target": {"repository": project, "directory": project, "channel": null},
            "surface": "Chat", "model": null, "permission_mode": null},
        "schedule": {"pattern": {"daily": {"hour": now.hour(), "minute": now.minute()}}, "timezone": "UTC"},
        "session_mode": "fresh", "precheck": null
    });
    let path = fixture.root.path().join("attention.json");
    fs::write(&path, serde_json::to_vec(&definition).unwrap()).unwrap();
    let created = fixture.cli(&[
        "automation",
        "create",
        "--definition",
        path.to_str().unwrap(),
    ]);
    let id = created["automation"]["id"].as_str().unwrap().to_owned();
    let revision = created["automation"]["execution_revision"]
        .as_u64()
        .unwrap()
        .to_string();
    let data = fixture.data_directory();
    let journal = data.join("agent-attention.sqlite3");
    let source = data.join("workspace-model.sqlite3");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !rusqlite::Connection::open(&journal).is_ok_and(|db| {
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='seen')",
            [],
            |row| row.get::<_, bool>(0),
        )
        .unwrap_or(false)
    }) {
        assert!(
            Instant::now() < deadline,
            "notification journal did not initialize"
        );
        thread::sleep(Duration::from_millis(20));
    }
    rusqlite::Connection::open(&journal)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER reject_attention BEFORE INSERT ON seen BEGIN
                 SELECT RAISE(ABORT, 'injected journal failure');
             END;",
        )
        .unwrap();
    let accepted = fixture.cli(&[
        "automation",
        "run-now",
        &id,
        "--execution-revision",
        &revision,
        "--request-id",
        &uuid::Uuid::new_v4().to_string(),
        "--confirm",
    ]);
    let firing = accepted["firing"]["id"].as_str().unwrap().to_owned();
    let deadline = Instant::now() + Duration::from_secs(15);
    let run = loop {
        let detail = fixture.cli_until(&["automation", "run", &firing], deadline);
        let shown = fixture.cli_until(&["automation", "show", &id], deadline);
        if detail["run"]["firing"]["state"] == "succeeded"
            && shown["automation"]["active_firing"].is_null()
        {
            break detail["run"]["run"]["id"].as_str().unwrap().to_owned();
        }
        assert!(
            Instant::now() < deadline,
            "run did not settle: {detail} {shown}"
        );
        thread::sleep(Duration::from_millis(50));
    };
    let pending = |run: &str| {
        rusqlite::Connection::open(&source)
            .unwrap()
            .query_row(
                "SELECT count(*) FROM automation_run_attention WHERE run=?1",
                [run],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
    };
    let notices = || {
        rusqlite::Connection::open(&journal)
            .unwrap()
            .query_row("SELECT count(*) FROM notices", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap()
    };
    assert_eq!(pending(&run), 1, "the run's commit owns its attention");
    assert_eq!(notices(), 0, "the journal rejected this attention");

    // SIGKILL leaves no chance to flush: only the committed edge can recover it.
    fixture.kill_daemon();
    assert_eq!(pending(&run), 1);
    rusqlite::Connection::open(&journal)
        .unwrap()
        .execute_batch("DROP TRIGGER reject_attention;")
        .unwrap();
    fixture.start_daemon();

    let target = cagents::notifications::Target::AgentRun(run.parse().unwrap());
    let socket = fixture
        .root
        .path()
        .join("run")
        .join(cagents::instance::RUNTIME_SUBDIRECTORY)
        .join(cagents::terminal_ipc::SOCKET_FILE_NAME);
    let mut client = cagents::control::ControlClient::connect(&socket).unwrap();
    let deadline = Instant::now() + Duration::from_secs(45);
    let notice = loop {
        let snapshot = client.read_notifications().unwrap();
        if let Some(notice) = snapshot
            .notices
            .iter()
            .find(|notice| notice.event.target() == target)
        {
            assert_eq!(snapshot.notices.len(), 1);
            break notice.clone();
        }
        assert!(
            Instant::now() < deadline,
            "run attention was not recovered: {snapshot:?}"
        );
        thread::sleep(Duration::from_millis(50));
    };
    let deadline = Instant::now() + Duration::from_secs(45);
    while pending(&run) != 0 {
        assert!(
            Instant::now() < deadline,
            "the committed handoff was not acknowledged"
        );
        thread::sleep(Duration::from_millis(50));
    }
    drop(client);

    // Once acknowledged, another restart has nothing left to hand off.
    fixture.restart();
    let mut client = cagents::control::ControlClient::connect(&socket).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let snapshot = loop {
        let snapshot = client.read_notifications().unwrap();
        if snapshot
            .notices
            .iter()
            .any(|current| current.id == notice.id)
        {
            break snapshot;
        }
        assert!(
            Instant::now() < deadline,
            "run attention was not restored: {snapshot:?}"
        );
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(snapshot.notices.len(), 1, "{snapshot:?}");
    assert_eq!(notices(), 1);
    assert_eq!(pending(&run), 0);
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn automation_cli_runs_headless_precheck_once_and_keeps_history_after_restart_and_removal() {
    if retained_fixture::run_isolated() {
        return;
    }
    let mut fixture = Fixture::with_inherited_file_limit();
    let project = fixture.root.path().join("project");
    fixture.cli(&["project", "open", project.to_str().unwrap()]);
    let definition = json!({
        "name": "Headless fixture", "prompt": "must never launch a provider",
        "agent": { "provider": "Omp", "account": null,
            "target": {"repository": project, "directory": project, "channel": null},
            "surface": "Chat", "model": null, "permission_mode": null },
        "schedule": {"pattern": {"daily": {"hour": 3, "minute": 0}}, "timezone": "UTC"},
        "session_mode": "fresh",
        "precheck": {"command": "printf 'checked\\n' >> observations; exit 1", "timeout_seconds": 2}
    });
    let path = fixture.root.path().join("definition.json");
    fs::write(&path, serde_json::to_vec(&definition).unwrap()).unwrap();
    let created = fixture.cli(&[
        "automation",
        "create",
        "--definition",
        path.to_str().unwrap(),
    ]);
    let id = created["automation"]["id"].as_str().unwrap().to_owned();
    assert_eq!(created["automation"]["enabled"], false);
    let revision = created["automation"]["execution_revision"]
        .as_u64()
        .unwrap()
        .to_string();
    let retry = uuid::Uuid::new_v4().to_string();
    let arguments = [
        "automation",
        "run-now",
        &id,
        "--execution-revision",
        &revision,
        "--request-id",
        &retry,
    ];
    assert!(
        !fixture.output(&arguments).status.success(),
        "unconfirmed run must fail"
    );
    assert!(!project.join("observations").exists());
    let mut confirmed = arguments.to_vec();
    confirmed.push("--confirm");
    let accepted = fixture.cli(&confirmed);
    let firing = accepted["firing"]["id"].as_str().unwrap().to_owned();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let detail = fixture.cli_until(&["automation", "run", &firing], deadline);
        if detail["run"]["firing"]["state"] == "skipped" {
            assert!(
                detail["run"]["run"].is_null(),
                "false precheck must not accept an agent prompt"
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "precheck did not settle: {detail}"
        );
        thread::sleep(Duration::from_millis(50));
    }
    fixture.restart();
    assert_eq!(fixture.cli(&confirmed)["firing"]["id"], firing);
    assert_eq!(
        fs::read_to_string(project.join("observations")).unwrap(),
        "checked\n"
    );
    let shown = fixture.cli(&["automation", "show", &id]);
    let revision = shown["automation"]["revision"]
        .as_u64()
        .unwrap()
        .to_string();
    fixture.cli(&["automation", "remove", &id, "--revision", &revision]);
    assert_eq!(
        own_automations(&fixture.cli(&["automation", "list"])),
        json!([])
    );
    assert_eq!(
        fixture.cli(&["automation", "history", &id])["history"]["firings"][0]["id"],
        firing
    );
    let history = fixture.cli(&["automation", "history"]);
    assert_eq!(history["history"]["firings"][0]["id"], firing);
    assert!(
        history["history"]["firings"][0]["name"] == "Headless fixture",
        "removed definitions retain their historical names"
    );
    fs::remove_dir_all(&project).unwrap();
    assert_eq!(
        fixture.cli(&confirmed)["firing"]["id"],
        firing,
        "receipt lookup survives target and definition removal without new work"
    );
    let changed = [
        "automation",
        "run-now",
        &id,
        "--execution-revision",
        "999",
        "--request-id",
        &retry,
        "--confirm",
    ];
    assert!(
        !fixture.output(&changed).status.success(),
        "retry identity cannot authorize another revision"
    );
}

#[test]
#[cfg(debug_assertions)]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn precheck_claim_survives_sigkill_before_launch() {
    if retained_fixture::run_isolated() {
        return;
    }
    let mut fixture = Fixture::unstarted(Duration::from_secs(10));
    fixture.init_project("main", false);
    let arm = fixture.root.path().join("torture.arm");
    let receipt = fixture.root.path().join("torture.receipt");
    fixture.start_daemon_with(|command| {
        command
            .env(
                "CAGENTS_TORTURE_KILL_AT",
                "automation_after_claim_before_launch",
            )
            .env("CAGENTS_TORTURE_ARM_FILE", &arm)
            .env("CAGENTS_TORTURE_RECEIPT_FILE", &receipt);
    });
    let project = fixture.root.path().join("project");
    fixture.cli(&["project", "open", project.to_str().unwrap()]);
    let definition = json!({
        "name": "Pre-launch crash fixture",
        "prompt": "must never launch a provider",
        "agent": {
            "provider": "Omp",
            "account": null,
            "target": {"repository": project, "directory": project, "channel": null},
            "surface": "Chat",
            "model": null,
            "permission_mode": null
        },
        "schedule": {"pattern": {"daily": {"hour": 3, "minute": 0}}, "timezone": "UTC"},
        "session_mode": "fresh",
        "precheck": {
            "command": "printf 'checked\\n' >> observations; exit 1",
            "timeout_seconds": 5
        }
    });
    let path = fixture.root.path().join("definition.json");
    fs::write(&path, serde_json::to_vec(&definition).unwrap()).unwrap();
    let created = fixture.cli(&[
        "automation",
        "create",
        "--definition",
        path.to_str().unwrap(),
    ]);
    let id = created["automation"]["id"].as_str().unwrap().to_owned();
    let revision = created["automation"]["execution_revision"]
        .as_u64()
        .unwrap()
        .to_string();
    let request_id = uuid::Uuid::new_v4().to_string();

    // Arm the exact pre-launch boundary right before triggering run-now.
    fs::write(&arm, b"armed\n").unwrap();
    let crashed = fixture.output(&[
        "--no-start",
        "automation",
        "run-now",
        &id,
        "--execution-revision",
        &revision,
        "--request-id",
        &request_id,
        "--confirm",
    ]);
    assert!(
        !crashed.status.success(),
        "run-now must fail when the daemon dies by SIGKILL before launch: {crashed:?}"
    );
    fixture.wait_for_sigkill();

    // Confirm the daemon died at the exact fault instant with no precheck
    // executed and no lease written on disk.
    let receipt_json: serde_json::Value =
        serde_json::from_slice(&fs::read(&receipt).expect("torture fault receipt")).unwrap();
    assert_eq!(
        receipt_json["instant"],
        "automation_after_claim_before_launch"
    );
    assert!(
        !arm.exists(),
        "one-shot torture arm file must be consumed before SIGKILL"
    );
    assert!(
        !project.join("observations").exists(),
        "precheck must not have run before SIGKILL"
    );
    let prechecks = fixture.data_directory().join("automation-prechecks");
    if prechecks.exists() {
        for entry in fs::read_dir(&prechecks).unwrap() {
            let entry = entry.unwrap();
            assert!(
                !entry.path().join("lease").exists(),
                "no precheck lease may exist before launch: {}",
                entry.path().display()
            );
        }
    }

    // Start a fresh unarmed daemon: recovery runs the check once by itself.
    fixture.start_daemon();
    let deadline = Instant::now() + Duration::from_secs(15);
    let firing = loop {
        let history = fixture.cli_until(&["automation", "history", &id], deadline);
        let entries = history["history"]["firings"].as_array().unwrap();
        if let Some(entry) = entries.first() {
            assert_ne!(
                entry["state"], "interrupted",
                "unlaunched claim must recover instead of becoming interrupted: {history}"
            );
            if entry["state"] == "skipped" {
                let shown = fixture.cli_until(&["automation", "show", &id], deadline);
                if shown["automation"]["active_firing"].is_null() {
                    assert!(shown["automation"]["blocked"].is_null(), "{shown}");
                    break entry["id"].as_str().unwrap().to_owned();
                }
            }
        }
        assert!(
            Instant::now() < deadline,
            "recovered precheck did not settle: {history}"
        );
        thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(
        fs::read_to_string(project.join("observations")).unwrap(),
        "checked\n",
        "precheck must run exactly once after restart"
    );
    let replayed = fixture.cli(&[
        "automation",
        "run-now",
        &id,
        "--execution-revision",
        &revision,
        "--request-id",
        &request_id,
        "--confirm",
    ]);
    assert_eq!(replayed["firing"]["id"], firing);
    assert_eq!(
        fs::read_to_string(project.join("observations")).unwrap(),
        "checked\n"
    );
    let stopped = fixture.cli(&["daemon", "stop", "--require-empty"]);
    assert_eq!(stopped["stopped"], true, "{stopped}");
    fixture.wait_for_stopped_daemon();
}

#[test]
fn automation_cli_lifecycle_audit_pages_durable_receipts_without_running_a_provider() {
    let mut fixture = Fixture::with_soft_limit_and_branch(None, "lifecycle-fixture");
    let project = fixture.root.path().join("project");
    // The audit must resolve the checkout initialized by this fixture.
    let discovered = DAEMON_ENVIRONMENT
        .spec(fixture.root.path(), Path::new("/usr/bin/git"))
        .arg("-C")
        .arg(&project)
        .args(["rev-parse", "--show-toplevel"]);
    let discovered =
        private_cli_capture::capture(discovered, Instant::now() + Duration::from_secs(20)).unwrap();
    assert!(discovered.status.success(), "{discovered:?}");
    let discovered = String::from_utf8(discovered.stdout).unwrap();
    assert_eq!(
        Path::new(discovered.trim_end()).canonicalize().unwrap(),
        project.canonicalize().unwrap(),
        "the audit fixture must not discover an enclosing repository"
    );
    fixture.cli(&["project", "open", project.to_str().unwrap()]);
    let provider = fixture.root.path().join("bin/omp");
    fs::write(
        &provider,
        "#!/bin/sh\nprintf 'unexpected provider\\n' >> \"$HOME/../unexpected-provider\"\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(&provider, fs::Permissions::from_mode(0o700)).unwrap();
    let definition = json!({
        "name": "Lifecycle only", "prompt": "PRIVATE_LIFECYCLE_PROMPT",
        "agent": {"provider": "Omp", "account": null,
            "target": {"repository": project, "directory": project, "channel": null},
            "surface": "Chat", "model": null, "permission_mode": null},
        "schedule": {"pattern": {"daily": {"hour": 3, "minute": 0}}, "timezone": "UTC"},
        "session_mode": "fresh", "precheck": null
    });
    let path = fixture.root.path().join("audit-definition.json");
    fs::write(&path, serde_json::to_vec(&definition).unwrap()).unwrap();
    let created = fixture.cli(&[
        "automation",
        "create",
        "--definition",
        path.to_str().unwrap(),
    ]);
    let id = created["automation"]["id"].as_str().unwrap().to_owned();
    fixture.cli(&["automation", "disable", &id, "--revision", "1"]);
    assert!(
        !fixture
            .output(&["automation", "disable", &id, "--revision", "1"])
            .status
            .success()
    );
    let first = fixture.cli(&["automation", "audit", &id, "--limit", "1"]);
    assert_eq!(first["audit"]["events"][0]["cause"], "disabled");
    assert_eq!(first["audit"]["events"][0]["actor"], "user_management");
    assert_eq!(first["audit"]["events"][0]["revision"], 2);
    let cursor = first["audit"]["next"].as_u64().unwrap().to_string();
    let second = fixture.cli(&[
        "automation",
        "audit",
        &id,
        "--limit",
        "1",
        "--before",
        &cursor,
    ]);
    assert_eq!(second["audit"]["events"][0]["cause"], "created");
    assert!(second["audit"]["next"].is_null());
    assert_eq!(second["audit"]["earlier_events_unavailable"], false);
    let audit = fixture.cli(&["automation", "audit", &id]);
    assert!(!audit.to_string().contains("PRIVATE_LIFECYCLE_PROMPT"));
    fixture.restart();
    assert_eq!(fixture.cli(&["automation", "audit", &id]), audit);
    fixture.cli(&["automation", "remove", &id, "--revision", "2"]);
    let removed = fixture.cli(&["automation", "audit", &id]);
    assert_eq!(removed["audit"]["events"].as_array().unwrap().len(), 3);
    assert_eq!(removed["audit"]["events"][0]["cause"], "removed");
    assert_eq!(removed["audit"]["events"][0]["revision"], 3);
    assert_eq!(
        fixture.cli(&["automation", "history", &id])["history"]["firings"],
        json!([])
    );
    assert!(!fixture.root.path().join("unexpected-provider").exists());
}

#[test]
fn automation_cli_visibility_survives_restart_and_legacy_edits() {
    use cagents::{
        agent_execution::Authority,
        automations::{Definition, Request, Response},
        control::ControlClient,
    };

    let mut fixture = Fixture::with_inherited_file_limit();
    let project = fixture.root.path().join("project");
    fixture.cli(&["project", "open", project.to_str().unwrap()]);
    let mut definition = json!({
        "name": "Scheduled review", "prompt": "Review the project",
        "agent": {"provider": "Omp", "account": null,
            "target": {"repository": project, "directory": project, "channel": null},
            "surface": "Chat", "model": null, "permission_mode": null},
        "schedule": {"pattern": {"daily": {"hour": 3, "minute": 0}}, "timezone": "UTC"},
        "session_mode": "fresh", "precheck": null
    });
    let path = fixture.root.path().join("definition.json");
    let path = path.to_str().unwrap();
    let create = |fixture: &Fixture, definition: &serde_json::Value| {
        fs::write(path, serde_json::to_vec(definition).unwrap()).unwrap();
        fixture.cli(&["automation", "create", "--definition", path])
    };
    let headfull = create(&fixture, &definition);
    let headfull_id = headfull["automation"]["id"].as_str().unwrap();
    assert_eq!(
        headfull["automation"]["definition"]["visibility"],
        "headfull"
    );

    definition["visibility"] = json!("headless");
    let headless = create(&fixture, &definition);
    let headless_id = headless["automation"]["id"].as_str().unwrap();
    assert_eq!(
        headless["automation"]["definition"]["visibility"],
        "headless"
    );

    // Use the baseline request and reply layout used by clients predating visibility.
    let mut baseline = ControlClient::connect(&fixture.socket_path()).unwrap();
    let mut legacy_edit: Definition = serde_json::from_value(definition.clone()).unwrap();
    legacy_edit.name = "Renamed from a legacy client".into();
    let response = baseline
        .automation(
            Authority::default(),
            Request::Edit {
                id: headfull_id.parse().unwrap(),
                revision: 1,
                definition: legacy_edit,
            },
        )
        .unwrap();
    let Response::Automation(edited) = response else {
        panic!("expected saved automation, got {response:?}");
    };
    assert_eq!(edited.revision, 2);
    assert_eq!(edited.execution_revision, 1);
    drop(baseline);

    // Explicit input must also travel with a revision-fenced edit.
    definition["visibility"] = json!("headfull");
    fs::write(path, serde_json::to_vec(&definition).unwrap()).unwrap();
    let edit = fixture.cli(&[
        "automation",
        "edit",
        headless_id,
        "--revision",
        "1",
        "--definition",
        path,
    ]);
    assert_eq!(edit["automation"]["definition"]["visibility"], "headfull");
    assert_eq!(edit["automation"]["execution_revision"], 1);
    definition["visibility"] = json!("headless");
    fs::write(path, serde_json::to_vec(&definition).unwrap()).unwrap();
    fixture.cli(&[
        "automation",
        "edit",
        headless_id,
        "--revision",
        "2",
        "--definition",
        path,
    ]);

    fixture.restart();
    let listed = own_automations(&fixture.cli(&["automation", "list"]));
    let rows = listed.as_array().unwrap();
    assert_eq!(rows.len(), 2);
    for (id, mode) in [(headfull_id, "headfull"), (headless_id, "headless")] {
        let shown = fixture.cli(&["automation", "show", id]);
        assert_eq!(shown["automation"]["definition"]["visibility"], mode);
        let row = rows.iter().find(|entry| entry["id"] == id).unwrap();
        assert_eq!(row["visibility"], mode);
    }
}

/// The listed automations this test made, leaving out the built-in defaults
/// the daemon adds, off, once a project is open.
fn own_automations(listed: &serde_json::Value) -> serde_json::Value {
    listed["automations"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["builtin"].is_null())
        .cloned()
        .collect()
}
