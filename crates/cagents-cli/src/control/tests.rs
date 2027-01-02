#[cfg_attr(
    not(target_os = "linux"),
    ignore = "self-update is Linux-only: it relies on memfd seals and /proc"
)]
#[test]
fn inherited_daemon_lease_is_not_a_serving_daemon() {
    #[cfg(target_os = "linux")]
    if cagents::retained_fixture::run_isolated() {
        return;
    }
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    const CHILD: &str = "CAGENTS_TEST_INHERITED_STATUS";
    if let Ok(descriptor) = std::env::var(CHILD) {
        use std::os::fd::{AsRawFd, FromRawFd};
        let descriptor: i32 = descriptor.parse().unwrap();
        cagents::daemon::lease_handoff::initialize_inherited_lease().unwrap();
        let output = super::execute_daemon(super::DaemonCommand::Status).unwrap();
        assert_eq!(output.data["running"], false);
        assert_eq!(output.data["inherited_lease"], true);
        assert!(output.data["daemon_version"].is_null());
        assert!(!output.human.contains("running"));
        let verified = super::execute_daemon(super::DaemonCommand::VerifyUpdateLease).unwrap();
        assert_eq!(verified.data["inherited_lease"], true);
        // Startup seals either transport even without a child sealing hook.
        assert_ne!(
            unsafe { libc::fcntl(descriptor, libc::F_GETFD) } & libc::FD_CLOEXEC,
            0
        );
        assert!(
            std::process::Command::new("/bin/sh")
                .args([
                    "-c",
                    "test ! -e /proc/self/fd/199 && test ! -e /proc/self/fd/3"
                ])
                .status()
                .unwrap()
                .success()
        );
        if descriptor == 3 {
            // The installer's low slot grants no authority to overwrite a
            // different resource already present in the daemon's slot.
            assert_eq!(unsafe { libc::fcntl(199, libc::F_GETFD) }, -1);
            let unrelated = std::fs::File::open("/dev/null").unwrap();
            assert_eq!(unsafe { libc::dup2(unrelated.as_raw_fd(), 199) }, 199);
            let reserved = unsafe { std::fs::File::from_raw_fd(199) };
            let error = cagents::daemon::lease_handoff::inherit_daemon_lease(
                &mut std::process::Command::new("true"),
            )
            .unwrap_err();
            assert_eq!(error.raw_os_error(), Some(libc::EBUSY));
            drop(reserved);
        }
        // Repeated queries use the startup result, not fd/path inspection.
        let paths = cagents::daemon::RuntimePaths::discover().unwrap();
        std::fs::rename(&paths.lock, paths.lock.with_extension("saved")).unwrap();
        assert!(cagents::daemon::lease_handoff::has_inherited_lease().unwrap());
        return;
    }
    for descriptor in [3, 199] {
        let runtime = tempfile::tempdir().unwrap();
        let directory = runtime
            .path()
            .join(cagents::instance::runtime_subdirectory());
        std::fs::create_dir(&directory).unwrap();
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
        let paths = cagents::daemon::RuntimePaths {
            socket: directory.join(cagents::terminal_ipc::SOCKET_FILE_NAME),
            lock: directory.join("cagentsd.lock"),
            directory,
        };
        let mut lock = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&paths.lock)
            .unwrap();
        use std::io::Write;
        write!(lock, "{{\"pid\":{}}}", std::process::id()).unwrap();
        drop(lock);
        let handoff =
            cagents::daemon::lease_handoff::LeaseHandoff::wait(&paths, std::process::id()).unwrap();
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "control::tests::inherited_daemon_lease_is_not_a_serving_daemon",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD, descriptor.to_string())
            .env("XDG_RUNTIME_DIR", runtime.path())
            .env("XDG_CONFIG_HOME", runtime.path().join("config"))
            .env("XDG_STATE_HOME", runtime.path().join("state"))
            .env("HOME", runtime.path());
        if descriptor == 3 {
            handoff.inherit_for_installer(&mut command).unwrap();
        } else {
            handoff.inherit(&mut command).unwrap();
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    }
}

#[test]
fn a_daemon_refusal_reaches_a_person_as_its_own_sentence() {
    let refusal = ControlError::Remote {
        code: cagents::terminal_ipc::ProtocolErrorCode::InvalidRequest,
        message: "This run's details are no longer available.".into(),
        retryable: false,
    };
    assert_eq!(
        refusal.reason(),
        "This run's details are no longer available."
    );
    let other = ControlError::Connect(std::io::Error::other("refused"));
    assert_eq!(other.reason(), "could not connect to the daemon: refused");
}

/// A stopping daemon's refusal is its own explanation: neither the CLI nor a
/// window shows it with the transport's code, whatever advice follows it.
#[test]
fn a_stopping_daemons_refusal_shows_only_its_sentence() {
    use cagents::terminal_ipc::{DAEMON_STOPPING, ProtocolErrorCode};
    let refused = |code, message: String| {
        ControlError::Remote {
            code,
            message,
            retryable: false,
        }
        .to_string()
    };
    let advised = format!("{DAEMON_STOPPING} Run `cagents daemon status` to check progress.");
    for message in [DAEMON_STOPPING.to_owned(), advised] {
        assert_eq!(
            refused(ProtocolErrorCode::TerminalUnavailable, message.clone()),
            message
        );
    }
    assert_eq!(
        refused(ProtocolErrorCode::TerminalUnavailable, "gone".into()),
        "gone"
    );
}

/// A command prints what the daemon said of its request, and keeps the code
/// for scripts.
#[test]
fn a_refused_request_is_answered_in_the_daemons_words() {
    use cagents::terminal_ipc::ProtocolErrorCode;
    let refused = |code| {
        protocol_error(ControlError::Remote {
            code,
            message: "No card on the board is named nothing".into(),
            retryable: false,
        })
    };
    for code in [
        ProtocolErrorCode::InvalidRequest,
        ProtocolErrorCode::Internal,
    ] {
        let error = refused(code);
        assert_eq!(error.message, "No card on the board is named nothing");
        assert_eq!(error.kind, "protocol");
        assert_eq!(
            error.details,
            Some(json!({ "code": code, "retryable": false }))
        );
    }
}

#[test]
fn protocol_error_classifies_reply_timeouts_and_unwraps_unsent_errors() {
    use cagents::terminal_ipc::FrameError;

    let reply_timeout = || ControlError::ReplyTimeout {
        timeout: Duration::from_secs(5),
        error: FrameError::Io(io::ErrorKind::TimedOut.into()),
    };

    let timed_out = protocol_error(reply_timeout());
    assert_eq!(timed_out.kind, "timeout");
    assert_eq!(error_exit_code(&timed_out), ExitCode::from(3));
    assert_eq!(timed_out.details, None);

    let unsent_closed = protocol_error(ControlError::NotSent(Box::new(
        ControlError::ConnectionClosed,
    )));
    assert_eq!(unsent_closed.kind, "connection");
    assert_eq!(error_exit_code(&unsent_closed), ExitCode::FAILURE);
    assert_eq!(unsent_closed.details, Some(json!({ "sent": false })));
    assert!(unsent_closed.message.contains("nothing was done"));

    let reset = protocol_error(ControlError::Frame(FrameError::Io(
        io::ErrorKind::ConnectionReset.into(),
    )));
    assert_eq!(reset.kind, "connection");
    assert_eq!(error_exit_code(&reset), ExitCode::FAILURE);
    assert_eq!(reset.details, None);
    assert!(reset.message.contains("check whether it did"), "{reset:?}");

    let unsent_timeout = protocol_error(ControlError::NotSent(Box::new(reply_timeout())));
    assert_eq!(unsent_timeout.kind, "timeout");
    assert_eq!(error_exit_code(&unsent_timeout), ExitCode::from(3));
    assert_eq!(unsent_timeout.details, Some(json!({ "sent": false })));

    let nested_unsent = protocol_error(ControlError::NotSent(Box::new(ControlError::NotSent(
        Box::new(ControlError::ConnectionClosed),
    ))));
    assert_eq!(nested_unsent.kind, "connection");
    assert_eq!(nested_unsent.details, Some(json!({ "sent": false })));

    let unsent_rejected = protocol_error(ControlError::NotSent(Box::new(
        ControlError::ConnectionRejected {
            code: ProtocolErrorCode::DaemonBusy,
            message: "busy".into(),
            retryable: true,
        },
    )));
    assert_eq!(unsent_rejected.kind, "connection");
    assert_eq!(
        unsent_rejected.details,
        Some(json!({ "code": ProtocolErrorCode::DaemonBusy, "retryable": true, "sent": false }))
    );

    let timed_out_frame = protocol_error(ControlError::Frame(FrameError::Io(
        io::ErrorKind::TimedOut.into(),
    )));
    assert_eq!(timed_out_frame.kind, "timeout");
    assert_eq!(error_exit_code(&timed_out_frame), ExitCode::from(3));
    assert_eq!(timed_out_frame.details, None);
}

#[test]
fn error_exit_code_maps_timeouts_and_shutdown_timeouts_to_three() {
    assert_eq!(
        error_exit_code(&AppError::new("timeout", "timed out")),
        ExitCode::from(3)
    );
    assert_eq!(
        error_exit_code(&AppError::new("shutdown_timeout", "still draining")),
        ExitCode::from(3)
    );
    assert_eq!(
        error_exit_code(&AppError::new("asks_first", "not sent")),
        ExitCode::from(6)
    );
    assert_eq!(
        error_exit_code(&AppError::new("protocol", "bad request")),
        ExitCode::FAILURE
    );
    assert_eq!(
        error_exit_code(&AppError::new("connection", "closed")),
        ExitCode::FAILURE
    );
}

/// Every caller that formats a refusal (CLI, tray, stop dialog, update)
/// shows a busy daemon as busy, not as a rejected request with an
/// internal-error code. Any other failure reads in the daemon's own words too.
#[test]
fn a_busy_refusal_displays_as_the_daemons_wait_and_retry_sentence() {
    use cagents::terminal_ipc::{DAEMON_BUSY, ProtocolErrorCode};
    let remote = |code, message: &str, retryable| ControlError::Remote {
        code,
        message: message.into(),
        retryable,
    };
    let busy = remote(ProtocolErrorCode::DaemonBusy, DAEMON_BUSY, true);
    assert!(busy.is_daemon_busy());
    assert_eq!(busy.to_string(), DAEMON_BUSY);
    assert_eq!(
        RequestError::from(busy),
        RequestError::Refused(Refusal::Busy)
    );
    for other in [
        remote(ProtocolErrorCode::Internal, DAEMON_BUSY, false),
        remote(ProtocolErrorCode::Internal, DAEMON_BUSY, true),
        remote(ProtocolErrorCode::Internal, "registry is unavailable", true),
    ] {
        assert!(!other.is_daemon_busy());

        let shown = other.reason();
        assert_eq!(RequestError::from(other), RequestError::Failed(shown));
    }
}

/// A daemon that found the account list held refused before it changed
/// anything, in its own words, which are neither a busy daemon nor a
/// rejected request.
#[test]
fn a_held_account_list_is_a_refusal_in_its_own_words() {
    use cagents::{account::remote::ListHeld, terminal_ipc::ProtocolErrorCode};
    let remote = |code, message: String, retryable| ControlError::Remote {
        code,
        message,
        retryable,
    };
    for (held, code) in [
        (ListHeld::Registry, ProtocolErrorCode::AccountRegistryBusy),
        (ListHeld::Lifecycle, ProtocolErrorCode::AccountLifecycleBusy),
    ] {
        let refusal = remote(code, held.to_string(), true);
        assert!(!refusal.is_daemon_busy());
        assert_eq!(refusal.refusal(), Some(Refusal::AccountList(held)));
        assert_eq!(refusal.to_string(), held.to_string());
        let error = RequestError::from(refusal);
        assert_eq!(error, RequestError::Refused(Refusal::AccountList(held)));
        assert_eq!(error.to_string(), held.to_string());
        // Only a retryable refusal says nothing was done.
        let final_answer = remote(code, held.to_string(), false);
        assert_eq!(final_answer.refusal(), None);
        assert!(matches!(
            RequestError::from(final_answer),
            RequestError::Failed(_)
        ));
    }
    assert_eq!(
        Refusal::Busy.cause(),
        "The background service was busy finishing another operation"
    );
}

#[test]
fn reply_timeout_maps_to_request_error_timed_out_but_not_before_send() {
    use cagents::terminal_ipc::FrameError;

    let make_timeout = || ControlError::ReplyTimeout {
        timeout: Duration::from_secs(30),
        error: FrameError::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "timed out",
        )),
    };
    let timed_out = RequestError::from(make_timeout());
    assert!(
        matches!(&timed_out, RequestError::TimedOut(message) if message.contains("30 s")),
        "{timed_out:?}"
    );
    let not_sent = RequestError::from(ControlError::NotSent(Box::new(make_timeout())));
    assert!(
        matches!(&not_sent, RequestError::Failed(message) if message.contains("30 s")),
        "{not_sent:?}"
    );
    let before_send = RequestError::before_send(make_timeout());
    assert!(
        matches!(&before_send, RequestError::Failed(message) if message.contains("30 s")),
        "{before_send:?}"
    );
}

/// The installed coordinator, not an older owner's updater, chooses who
/// performs the update: an older updater would apply its own preflight.
/// Daemon lifecycle verbs still reach the owner's matched CLI.
#[test]
fn upgrade_is_never_handed_to_an_older_owner_cli() {
    use clap::Parser;
    let routed = |argv: &[&str]| {
        super::routes_to_staged_owner(&super::Cli::try_parse_from(argv).unwrap().command)
    };
    assert!(!routed(&["cagents", "daemon", "upgrade", "--yes"]));
    assert!(!routed(&[
        "cagents",
        "daemon",
        "upgrade",
        "--yes",
        "--interrupt"
    ]));
    assert!(routed(&["cagents", "daemon", "prepare-upgrade", "--yes"]));
    // A bridge that only passes bytes fits every owner, and has to see the
    // next update. One that speaks to the daemon itself is the owner's.
    assert!(!routed(&["cagents", "daemon", "bridge", "--multiplex"]));
    assert!(routed(&["cagents", "daemon", "bridge", "--mobile"]));
    // An older one would neither look for running agents nor know the option.
    for options in [&[][..], &[cagents::upgrade::IGNORE_RUNNING_AGENTS]] {
        let abandon = [
            &["cagents", "daemon", "abandon-upgrade", "--yes"][..],
            options,
        ]
        .concat();
        assert!(!routed(&abandon));
    }
    assert!(!routed(&[
        "cagents",
        "daemon",
        "settle-interrupted-update",
        "--prefix",
        "/installation",
    ]));
    assert!(routed(&["cagents", "daemon", "start"]));
    // The installer asks the replacement it names, never a staged owner.
    assert!(!routed(&["cagents", "daemon", "store-schema"]));
    // A device's staged build is asked before it is the selected one.
    assert!(!routed(&["cagents", "daemon", "latest-update"]));
    assert!(!routed(&["cagents", "daemon", "downgrade-store", "22"]));
}

/// A script from before the check passes `--yes` alone.
#[test]
fn only_the_named_option_answers_for_agents_still_running() {
    use clap::Parser;
    let ignores = |options: &[&str]| {
        let argv = ["cagents", "daemon", "abandon-upgrade"]
            .into_iter()
            .chain(options.iter().copied());
        match super::Cli::try_parse_from(argv).unwrap().command {
            super::TopCommand::Daemon {
                command:
                    super::DaemonCommand::AbandonUpgrade {
                        yes: true,
                        ignore_running_agents,
                    },
            } => ignore_running_agents,
            _ => panic!("another command"),
        }
    };
    assert!(!ignores(&["--yes"]));
    assert!(ignores(&["--yes", cagents::upgrade::IGNORE_RUNNING_AGENTS]));
}

#[test]
fn final_recovery_retirement_uses_the_explicit_verifier_and_never_validation_only() {
    use clap::Parser;
    let argv = [
        "cagents",
        "--no-start",
        "daemon",
        "verify-update-census",
        "--census",
        "/private/original-census.json",
        "--outcome",
        "/private/outcome.json",
        "--retire",
    ];
    let parsed = super::Cli::try_parse_from(argv).unwrap();
    assert!(matches!(
        &parsed.command,
        super::TopCommand::Daemon {
            command: super::DaemonCommand::VerifyUpdateCensus { retire: true, .. }
        }
    ));
    assert!(!super::routes_to_staged_owner(&parsed.command));
    assert!(!super::staged_command_requires_daemon(&parsed.command));
    let mut contradictory = argv.to_vec();
    contradictory.push("--validate-only");
    assert!(super::Cli::try_parse_from(contradictory).is_err());
}

#[test]
fn every_listing_that_selects_fields_implies_json() {
    use clap::Parser;
    let parsed = |argv: &[&str]| {
        super::Cli::try_parse_from(std::iter::once("cagents").chain(argv.iter().copied()))
            .and_then(super::Cli::validated)
    };
    for argv in [
        &["ls", "--fields", "id,state"][..],
        &["ls", "--channel", "--fields=channel"],
        &["whoami", "--fields", "id"],
        &["transcript", "abc", "--fields", "kind,text"],
        &["work", "--fields", "card"],
        &["work", "ls", "--all", "--fields", "card,column"],
        &["agent", "list", "--fields", "id,state"],
    ] {
        assert!(parsed(argv).unwrap().command.selects_fields(), "{argv:?}");
    }
    for argv in [
        &["ls"][..],
        &["work"],
        &["agent", "list"],
        &["transcript", "abc"],
    ] {
        assert!(!parsed(argv).unwrap().command.selects_fields(), "{argv:?}");
    }
    // A field a listing does not report is refused, naming those it does.
    let error = parsed(&["ls", "--fields", "id,bogus"]).unwrap_err();
    assert_eq!(error.kind(), clap::error::ErrorKind::InvalidValue);
    assert!(error.to_string().contains("active_at"), "{error}");
    // Only the board's listing takes fields.
    assert!(parsed(&["work", "--fields", "card", "ls"]).is_err());
}

#[test]
fn pending_recovery_uses_the_exact_candidate_without_autostart_or_owner_routing() {
    use clap::Parser;
    for argv in [
        vec![
            "cagents",
            "--no-start",
            "daemon",
            "recover-update",
            "--checkpoint",
            "abcd",
            "--yes",
        ],
        vec![
            "cagents",
            "daemon",
            "inspect-pending-update-recovery",
            "--candidate-cli",
            "/private/candidate/bin/cagents",
        ],
    ] {
        let command = super::Cli::try_parse_from(argv).unwrap().command;
        assert!(!super::routes_to_staged_owner(&command));
        assert!(!super::staged_command_requires_daemon(&command));
    }
    // Confirmation and the exact hash are checked before installation or
    // daemon state can be opened, even when a person omits --no-start.
    let error = super::execute_daemon(super::DaemonCommand::RecoverUpdate {
        checkpoint: "abcd".into(),
        yes: true,
        census: None,
    })
    .err()
    .expect("an incomplete hash cannot authorize recovery");
    assert_eq!(error.kind, "update_recovery");
    assert!(error.message.contains("--checkpoint SHA256 --yes"));
}

#[test]
fn paired_console_attaches_without_staged_install_routing_or_daemon_recovery() {
    use clap::Parser;
    const CHILD: &str = "CAGENTS_TEST_CONSOLE_ENTRY_ROUTE";
    let name = thread::current().name().unwrap().to_owned();
    if std::env::var(CHILD).as_deref() != Ok(name.as_str()) {
        let root = tempfile::tempdir().unwrap();
        for leaf in ["home", "runtime", "config", "data", "cache"] {
            std::fs::create_dir(root.path().join(leaf)).unwrap();
        }
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--nocapture", "--test-threads=1"])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", root.path().join("home"))
            .env("XDG_RUNTIME_DIR", root.path().join("runtime"))
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_DATA_HOME", root.path().join("data"))
            .env("XDG_CACHE_HOME", root.path().join("cache"))
            .env(CHILD, &name)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "console entry child failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("Open consoles through agent spawn --surface terminal")
        );
        return;
    }
    // Model the installed updater's exclusive launch fence at the actual
    // entry-point hook. Reaching it would reject this console before its
    // existing-only capability check, exactly as the installed build did.
    assert_eq!(
        run_from_with_staged_lookup(
            [
                "cagents",
                "--json",
                "--no-start",
                "agent",
                "console",
                "abcdef00-0000-4000-8000-000000000001",
            ],
            |_, _| panic!("paired console consulted the staged installation launch fence"),
        ),
        ExitCode::FAILURE
    );
    let console = super::Cli::try_parse_from([
        "cagents",
        "agent",
        "console",
        "abcdef00-0000-4000-8000-000000000001",
    ])
    .unwrap()
    .command;
    assert!(!super::routes_to_staged_owner(&console));
    assert!(!super::staged_command_requires_daemon(&console));
    let user = super::Cli::try_parse_from(["cagents", "agent", "list"])
        .unwrap()
        .command;
    assert!(super::routes_to_staged_owner(&user));
    assert!(super::staged_command_requires_daemon(&user));
}

#[test]
fn release_upgrade_preserves_the_selected_version_and_review_options() {
    use clap::Parser;
    let command = super::Cli::try_parse_from([
        "cagents",
        "daemon",
        "upgrade",
        "--version",
        "0.2.3",
        "--yes",
        "--interrupt",
    ])
    .unwrap()
    .command;
    assert!(!super::routes_to_staged_owner(&command));
    assert!(
        matches!(command, super::TopCommand::Daemon { command: super::DaemonCommand::Upgrade {
        version: Some(version), yes: true, interrupt: true, ..
    }} if version == "0.2.3")
    );
}

/// The command itself updates, whichever version's service runs, and needs no
/// service to do it.
#[test]
fn update_runs_in_the_command_that_was_typed() {
    use clap::Parser;
    for (arguments, asked, goes_back) in [
        (&["cagents", "update"][..], None, false),
        (&["cagents", "update", "0.2.21"][..], Some("0.2.21"), false),
        (&["cagents", "update", "--back"][..], None, true),
    ] {
        let command = super::Cli::try_parse_from(arguments).unwrap().command;
        assert!(!super::routes_to_staged_owner(&command));
        assert!(!super::staged_command_requires_daemon(&command));
        assert!(matches!(
            command,
            super::TopCommand::Update { version, back }
                if version.as_deref() == asked && back == goes_back
        ));
    }
    assert!(super::Cli::try_parse_from(["cagents", "update", "0.2.20", "--back"]).is_err());
}

/// A hosted session stops a development daemon with a runtime of its own,
/// as `scripts/run-development --stop-instance` does, unless that daemon
/// hosts it. The daemon here is a process holding the instance's lock.
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the fixture holds its lock with util-linux flock(1)"
)]
fn hosted_stop_for_rebuild_ends_only_a_development_daemon_that_does_not_host_it() {
    use std::os::unix::{fs::PermissionsExt, process::ExitStatusExt};
    const CHILD: &str = "CAGENTS_TEST_HOSTED_STOP_FOR_REBUILD";
    let name = thread::current().name().unwrap().to_owned();
    // A production build refuses every hosted stop; see the test above.
    if !cagents::instance::IS_DEVELOPMENT {
        return;
    }
    struct Daemon(std::process::Child);
    impl Drop for Daemon {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let Some(host) = std::env::var_os(CHILD) else {
        for host in ["elsewhere", "itself"] {
            let directory = tempfile::Builder::new().prefix("hs-").tempdir().unwrap();
            for leaf in ["home", "runtime"] {
                let path = directory.path().join(leaf);
                std::fs::create_dir(&path).unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
            let runtime = directory.path().join("runtime/cagents-development");
            std::fs::create_dir(&runtime).unwrap();
            let lock = runtime.join("cagentsd.lock");
            std::fs::write(&lock, "").unwrap();
            let mut daemon = Daemon(
                Command::new("/bin/sh")
                    .args(["-c", "exec 9>>\"$1\" && flock -x 9 && exec sleep 60", "sh"])
                    .arg(&lock)
                    .spawn()
                    .unwrap(),
            );
            let deadline = Instant::now() + Duration::from_secs(10);
            while Command::new("flock")
                .args(["-n", "-x"])
                .arg(&lock)
                .arg("true")
                .status()
                .unwrap()
                .success()
            {
                assert!(
                    Instant::now() < deadline,
                    "fixture daemon never took its lock"
                );
                thread::sleep(Duration::from_millis(5));
            }
            std::fs::write(&lock, format!("{{\"pid\":{}}}", daemon.0.id())).unwrap();
            let out = directory.path().join("stdout");
            let err = directory.path().join("stderr");
            let status = Command::new(std::env::current_exe().unwrap())
                .env_clear()
                .args(["--exact", &name, "--nocapture", "--test-threads=1"])
                .current_dir(directory.path())
                .env(CHILD, host)
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", directory.path().join("home"))
                .env("XDG_RUNTIME_DIR", directory.path().join("runtime"))
                .env(
                    cagents::agent_execution::AUTHORITY_ENV,
                    "inert-fixture-role",
                )
                .stdin(Stdio::null())
                .stdout(std::fs::File::create(&out).unwrap())
                .stderr(std::fs::File::create(&err).unwrap())
                .status()
                .unwrap();
            let stdout = std::fs::read_to_string(out).unwrap();
            let stderr = std::fs::read_to_string(err).unwrap();
            assert!(status.success(), "{host}: {stdout}\n{stderr}");
            assert!(stdout.contains("1 passed; 0 failed; 0 ignored;"));
            assert_eq!(
                stderr.contains("This development daemon hosts this session"),
                host == "itself",
                "{stderr}"
            );
            assert!(
                !stdout.contains("inert-fixture-role") && !stderr.contains("inert-fixture-role")
            );
            let deadline = Instant::now() + Duration::from_secs(10);
            let ended = loop {
                if let Some(status) = daemon.0.try_wait().unwrap() {
                    break Some(status);
                }
                if host == "itself" || Instant::now() >= deadline {
                    break None;
                }
                thread::sleep(Duration::from_millis(5));
            };
            if host == "elsewhere" {
                assert_eq!(
                    ended.and_then(|status| status.signal()),
                    Some(libc::SIGTERM)
                );
            } else {
                assert!(ended.is_none(), "the hosting daemon was stopped");
            }
        }
        return;
    };
    let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap());
    let tree = std::env::current_dir().unwrap().join("proc");
    let host_runtime = if host == "itself" {
        runtime
    } else {
        PathBuf::from("/fixture/production-runtime")
    };
    cagents::daemon::hosting::fake_process_tree(&tree, &host_runtime, None);
    *cagents::daemon::hosting::TEST_PROC_ROOT.lock().unwrap() = Some(tree);
    let argv = [
        "cagents",
        "--json",
        "daemon",
        "stop-for-rebuild",
        "--including-subagents",
    ];
    if host == "itself" {
        assert_eq!(run_from(argv), ExitCode::FAILURE);
    } else {
        assert_eq!(run_from(argv), ExitCode::SUCCESS);
    }
}

#[test]
fn hosted_daemon_lifecycle_refuses_before_routing_and_user_framing_stays_usable() {
    use std::os::unix::{
        ffi::OsStringExt,
        fs::{MetadataExt, PermissionsExt},
        net::UnixListener,
    };
    const CHILD: &str = "CAGENTS_TEST_DAEMON_LIFECYCLE_ORIGIN";
    let name = thread::current().name().unwrap().to_owned();
    let Some(case) = std::env::var_os(CHILD) else {
        for case in ["hosted", "empty", "non-unicode", "user"] {
            let directory = tempfile::Builder::new().prefix("da-").tempdir().unwrap();
            for leaf in ["home", "runtime", "config", "data", "cache"] {
                let path = directory.path().join(leaf);
                std::fs::create_dir(&path).unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
            let out = directory.path().join("stdout");
            let err = directory.path().join("stderr");
            let mut command = Command::new(std::env::current_exe().unwrap());
            // Predetermined roles against a fake peer only. Never inspect
            // or copy the invoking session's real opaque capability.
            command
                .env_clear()
                .args(["--exact", &name, "--nocapture", "--test-threads=1"])
                .current_dir(directory.path())
                .env(CHILD, case)
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", directory.path().join("home"))
                .env("XDG_RUNTIME_DIR", directory.path().join("runtime"))
                .env("XDG_CONFIG_HOME", directory.path().join("config"))
                .env("XDG_DATA_HOME", directory.path().join("data"))
                .env("XDG_CACHE_HOME", directory.path().join("cache"))
                .stdin(Stdio::null())
                .stdout(std::fs::File::create(&out).unwrap())
                .stderr(std::fs::File::create(&err).unwrap());
            match case {
                "hosted" => {
                    command.env(
                        cagents::agent_execution::AUTHORITY_ENV,
                        "inert-fixture-role",
                    );
                }
                "empty" => {
                    command.env(cagents::agent_execution::AUTHORITY_ENV, "");
                }
                "non-unicode" => {
                    command.env(
                        cagents::agent_execution::AUTHORITY_ENV,
                        OsString::from_vec(vec![0xff]),
                    );
                }
                "user" => {}
                _ => unreachable!(),
            }
            let mut child = command.spawn().unwrap();
            let deadline = Instant::now() + Duration::from_secs(30);
            let status = loop {
                if let Some(status) = child.try_wait().unwrap() {
                    break status;
                }
                if Instant::now() >= deadline {
                    child.kill().unwrap();
                    child.wait().unwrap();
                    panic!("isolated daemon-origin fixture timed out: {case}");
                }
                thread::sleep(Duration::from_millis(5));
            };
            let stdout = std::fs::read_to_string(out).unwrap();
            let stderr = std::fs::read_to_string(err).unwrap();
            assert!(status.success(), "{case}: {stdout}\n{stderr}");
            assert!(stdout.contains(&format!("test {name} ...")));
            assert!(stdout.contains("1 passed; 0 failed; 0 ignored;"));
            assert!(!stdout.contains("inert-fixture-role"));
            assert!(!stderr.contains("inert-fixture-role"));
            let errors = stderr
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .collect::<Vec<_>>();
            assert_eq!(errors.len(), if case == "user" { 8 } else { 32 });
            assert!(errors.iter().all(|error| {
                error["ok"] == false
                    && error["error"]["kind"]
                        == if case == "user" {
                            "daemon_local_only"
                        } else {
                            "permission_denied"
                        }
            }));
            if case != "user" {
                assert!(errors.iter().all(|error| {
                    let message = error["error"]["message"].as_str().unwrap();
                    message.ends_with(OUTSIDE_ONLY)
                        || message.starts_with(
                            "Only the person, or an agent with Full approvals on this computer, can ",
                        )
                }));
            }
        }
        return;
    };
    let case = case.to_str().unwrap();
    // This fixture's own daemon hosts it, so a development build refuses
    // to stop it as it does any lifecycle command.
    if case != "user" {
        let tree = std::env::current_dir().unwrap().join("proc");
        cagents::daemon::hosting::fake_process_tree(
            &tree,
            &PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap()),
            None,
        );
        *cagents::daemon::hosting::TEST_PROC_ROOT.lock().unwrap() = Some(tree);
    }
    let socket = daemon_socket_path().unwrap();
    std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
    let listener = cagents::descriptor::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let before = std::fs::symlink_metadata(&socket).unwrap();
    let pinned = proof("fixture-host", "fixture-boot", "fixture-incarnation");
    for no_start in [false, true] {
        let mut argv = vec![
            "cagents",
            "--json",
            "--device",
            "unknown-must-not-be-selected",
        ];
        if no_start {
            argv.push("--no-start");
        }
        argv.extend(["daemon", "protocol-version"]);
        assert_eq!(
            run_from_with_staged_lookup(argv, |_, _| panic!("local protocol query routed")),
            ExitCode::SUCCESS
        );
    }

    fn accept(listener: &UnixListener) -> UnixStream {
        accept_at(listener, PROTOCOL_VERSION)
    }
    fn accept_at(listener: &UnixListener, protocol: u16) -> UnixStream {
        let mut event = libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(unsafe { libc::poll(&mut event, 1, 5000) }, 1);
        let (mut stream, _) = cagents::descriptor::accept(listener).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let request: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
        assert_eq!(request.version, protocol);
        assert_eq!(request.request_id, 1);
        assert_eq!(request.proof, None);
        assert!(matches!(request.request, ClientRequest::Connect { .. }));
        stream
    }
    fn response(
        stream: &mut UnixStream,
        pinned: &HostSessionProof,
        request_id: u64,
        response: ServerResponse,
    ) {
        write_frame(
            stream,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(request_id),
                proof: pinned.clone(),
                message: ServerMessage::Response { response },
            },
        )
        .unwrap();
    }

    if case != "user" {
        let commands: [&[&str]; 16] = [
            &["daemon", "start"],
            &["daemon", "downgrade-store", "22"],
            &["daemon", "stop", "--require-empty"],
            &["daemon", "preflight"],
            &["daemon", "prepare-upgrade", "--yes", "--no-relaunch-agents"],
            &["daemon", "upgrade", "--yes"],
            &["daemon", "abandon-upgrade", "--yes"],
            &["daemon", "stop-for-rebuild", "--including-subagents"],
            &["daemon", "restart", "--check"],
            &["daemon", "bridge"],
            &[
                "coordinate-install",
                "--prefix",
                "/missing-prefix",
                "--installer",
                "/missing-installer",
            ],
            &["restart-windows", "--instance", "missing-instance"],
            &["account", "default", "claude", "automatic"],
            &["account", "link", "codex", "/missing-home"],
            &["account", "remove", "claude/system", "--yes"],
            &["artifact", "remove", "80000000-0000-4000-8000-000000000001"],
        ];
        for device in ["local", "fixture-device-must-not-be-selected"] {
            for command in commands {
                let mut argv = vec!["cagents", "--json", "--device", device];
                argv.extend_from_slice(command);
                assert_eq!(
                    run_from_with_staged_lookup(argv, |_, _| panic!(
                        "scoped initiator reached staged routing"
                    )),
                    ExitCode::FAILURE
                );
            }
        }
        // Test the bridge's own admission as well as public CLI dispatch.
        // The private EOF peer keeps a missing guard a bounded failure;
        // no-start prevents even a broken entry from spawning a daemon.
        {
            let _policy = StartPolicy::apply(true);
            let stopped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stop = stopped.clone();
            let observed = listener.try_clone().unwrap();
            let peer = thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(5);
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    match cagents::descriptor::accept(&observed) {
                        Ok((stream, _)) => {
                            drop(stream);
                            return true;
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => (),
                        Err(error) => panic!("private bridge peer: {error}"),
                    }
                    assert!(Instant::now() < deadline);
                    thread::sleep(Duration::from_millis(1));
                }
                false
            });
            let result = cagents::device::serve_stdio();
            stopped.store(true, std::sync::atomic::Ordering::Relaxed);
            assert!(!peer.join().unwrap(), "scoped bridge connected");
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        }
        assert!(
            matches!(cagents::descriptor::accept(&listener), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
        );
        let after = std::fs::symlink_metadata(&socket).unwrap();
        assert_eq!((after.dev(), after.ino()), (before.dev(), before.ino()));
        for variable in ["XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME"] {
            assert_eq!(
                std::fs::read_dir(std::env::var_os(variable).unwrap())
                    .unwrap()
                    .count(),
                0
            );
        }
        assert_eq!(
            run_from(["cagents", "--json", "daemon", "protocol-version"]),
            ExitCode::SUCCESS
        );
        // Reads remain available to hosted callers through the same real
        // CLI and framed connection; this fake peer never owns a process.
        let server = thread::spawn(move || {
            for _ in 0..2 {
                let mut stream = accept(&listener);
                write_frame(
                    &mut stream,
                    &connected_envelope(1, pinned.clone(), pinned.clone()),
                )
                .unwrap();
                let request: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
                assert_eq!(request.request, ClientRequest::DaemonStatus);
                assert_eq!(request.proof, Some(pinned.clone()));
                response(
                    &mut stream,
                    &pinned,
                    request.request_id,
                    ServerResponse::DaemonStatus(terminal::ipc::DaemonStatus {
                        version: "fixture".into(),
                        startup: terminal::ipc::StartupState::Ready,
                        shutdown: Some(terminal::ipc::ShutdownState::CleanupFailed {
                            failed_attempts: 3,
                        }),
                    }),
                );
                assert!(read_frame::<ClientEnvelope>(&mut stream).unwrap().is_none());
            }

            // An older daemon refuses the current hello. The next
            // connection must use only the two legacy inspection requests.
            for protocol in [266, 267] {
                let mut incompatible = accept(&listener);
                write_frame(
                    &mut incompatible,
                    &ServerEnvelope {
                        version: protocol,
                        request_id: Some(1),
                        proof: pinned.clone(),
                        message: ServerMessage::Error(terminal::ipc::ProtocolError::new(
                            ProtocolErrorCode::UnsupportedVersion,
                            format!("Expected protocol {protocol}"),
                            false,
                        )),
                    },
                )
                .unwrap();
                drop(incompatible);
                let mut legacy = accept_at(&listener, protocol);
                let mut connected = connected_envelope(1, pinned.clone(), pinned.clone());
                connected.version = protocol;
                write_frame(&mut legacy, &connected).unwrap();
                for (expected, reply) in [
                    (
                        ClientRequest::BuildInfo,
                        ServerResponse::BuildInfo {
                            version: "legacy".into(),
                        },
                    ),
                    (
                        ClientRequest::StartupState,
                        ServerResponse::StartupState(terminal::ipc::StartupState::Ready),
                    ),
                ] {
                    let request: ClientEnvelope = read_frame(&mut legacy).unwrap().unwrap();
                    assert_eq!(request.version, protocol);
                    assert_eq!(request.proof, Some(pinned.clone()));
                    assert_eq!(request.request, expected);
                    write_frame(
                        &mut legacy,
                        &ServerEnvelope {
                            version: protocol,
                            request_id: Some(request.request_id),
                            proof: pinned.clone(),
                            message: ServerMessage::Response { response: reply },
                        },
                    )
                    .unwrap();
                }
                assert!(read_frame::<ClientEnvelope>(&mut legacy).unwrap().is_none());
            }
        });
        assert_eq!(
            run_from(["cagents", "--json", "--no-start", "daemon", "status"]),
            ExitCode::SUCCESS
        );
        let output = super::execute_daemon(super::DaemonCommand::Status).unwrap();
        assert_eq!(output.data["running"], true);
        assert_eq!(output.data["daemon_present"], true);
        assert_eq!(
            output.data["shutdown"],
            json!({"state": "cleanup_failed", "failed_attempts": 3})
        );
        assert!(output.human.contains("shutdown blocked"));
        assert!(output.human.lines().any(|line| line ==
            "On the device that is shutting down, run `cagents terminal list` to find open terminals. To close one, run `cagents terminal close <terminal-id>`."));
        assert!(output.human.lines().any(|line| line
            == "The background service retries automatically. To retry now, run `cagents daemon stop`."));
        assert!(output.human.contains("`daemon-events/`"));
        for _ in [266, 267] {
            let legacy = super::execute_daemon(super::DaemonCommand::Status).unwrap();
            assert_eq!(legacy.data["daemon_version"], "legacy");
            assert_eq!(legacy.data["shutdown"], Value::Null);
        }
        server.join().unwrap();
        return;
    }

    let server = thread::spawn(move || {
        for operation in ["preflight", "prepare", "stop"] {
            let mut stream = accept(&listener);
            write_frame(
                &mut stream,
                &connected_envelope(1, pinned.clone(), pinned.clone()),
            )
            .unwrap();
            let capability = ShutdownCapability {
                proof: pinned.clone(),
                token: "fake-counted-consent".into(),
                inventory_generation: 7,
                live_terminals: 0,
                background_subagents: 0,
                background_identity: "fixture-empty".into(),
                expires_at_unix_ms: i64::MAX,
            };
            let request: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
            assert_eq!(request.proof, Some(pinned.clone()));
            if operation == "stop" {
                assert!(matches!(
                    request.request,
                    ClientRequest::ShutdownV1 {
                        version: SHUTDOWN_VERSION,
                        operation: ShutdownOperation::Stop {
                            require_empty: true,
                            expected_generation: None
                        }
                    }
                ));
                response(
                    &mut stream,
                    &pinned,
                    request.request_id,
                    ServerResponse::ShutdownOutcome(ShutdownOutcome::Accepted {
                        live_terminals_before: 0,
                        termination_requested: true,
                    }),
                );
            } else {
                assert!(matches!(
                    request.request,
                    ClientRequest::ShutdownV1 {
                        version: SHUTDOWN_VERSION,
                        operation: ShutdownOperation::Preflight
                    }
                ));
                response(
                    &mut stream,
                    &pinned,
                    request.request_id,
                    ServerResponse::ShutdownPreflight(ShutdownPreflight {
                        capability: capability.clone(),
                    }),
                );
                if operation == "prepare" {
                    let request: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
                    assert_eq!(request.proof, Some(pinned.clone()));
                    assert!(
                        matches!(request.request, ClientRequest::PrepareUpgrade { capability: actual, relaunch_agents: false } if actual == capability)
                    );
                    response(
                        &mut stream,
                        &pinned,
                        request.request_id,
                        ServerResponse::UpgradePrepared {
                            terminals: 0,
                            chats: 0,
                        },
                    );
                }
            }
            assert!(read_frame::<ClientEnvelope>(&mut stream).unwrap().is_none());
        }
    });
    for command in [
        vec!["preflight"],
        vec!["prepare-upgrade", "--yes", "--no-relaunch-agents"],
        vec!["stop", "--require-empty", "--no-wait"],
    ] {
        let mut argv = vec!["cagents", "--json", "--no-start", "daemon"];
        argv.extend(command);
        assert_eq!(run_from(argv), ExitCode::SUCCESS);
    }
    server.join().unwrap();
    for command in [
        vec!["daemon", "upgrade", "--yes"],
        vec!["daemon", "abandon-upgrade", "--yes"],
        vec!["daemon", "stop-for-rebuild", "--including-subagents"],
        vec!["daemon", "restart", "--check"],
        vec!["daemon", "bridge"],
        vec![
            "coordinate-install",
            "--prefix",
            "/missing-prefix",
            "--installer",
            "/missing-installer",
        ],
        vec!["restart-windows", "--instance", "missing-instance"],
        vec!["artifact", "remove", "80000000-0000-4000-8000-000000000001"],
    ] {
        let mut argv = vec![
            "cagents",
            "--json",
            "--device",
            "unknown-must-not-be-selected",
        ];
        argv.extend(command);
        assert_eq!(
            run_from_with_staged_lookup(argv, |_, _| panic!("local-only operation routed")),
            ExitCode::FAILURE
        );
    }

    let directory = cagents::artifact::store_directory().unwrap();
    let page = cagents::artifact::store::save(
        &directory,
        cagents::artifact::store::Page {
            title: "Retired page",
            source: "report.html",
            session: uuid::Uuid::new_v4(),
            bytes: b"<p>Retired</p>",
        },
    )
    .unwrap();
    let id = page.id.to_string();
    assert_eq!(
        run_from_with_staged_lookup(
            ["cagents", "--json", "--no-start", "artifact", "remove", &id],
            |_, _| panic!("store maintenance routed")
        ),
        ExitCode::SUCCESS
    );
    assert!(!page.path.exists());
    assert!(cagents::artifact::store::record(&directory, page.id).is_err());
}

#[cfg(target_os = "linux")]
#[test]
fn a_cagents_terminal_starts_no_window_but_a_window_there_still_opens_others() {
    use cagents::terminal_ipc::capabilities::{Capabilities, Capability};
    use std::{
        io::{BufRead as _, BufReader},
        os::unix::{fs::PermissionsExt as _, net::UnixListener},
    };
    const CHILD: &str = "CAGENTS_TEST_WINDOW_FROM_TERMINAL";
    let name = thread::current().name().unwrap().to_owned();
    let Some(caller) = std::env::var_os(CHILD) else {
        for caller in ["typed", "app", "menu"] {
            // Sockets go here, whose paths must stay short.
            let directory = tempfile::Builder::new()
                .prefix("wt-")
                .tempdir_in("/var/tmp")
                .unwrap();
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .env_clear()
                .args(["--exact", &name, "--nocapture", "--test-threads=1"])
                .current_dir(directory.path())
                .env(CHILD, caller)
                .env("PATH", "/usr/bin:/bin")
                .env(
                    cagents::agent_execution::AUTHORITY_ENV,
                    "inert-fixture-role",
                )
                .stdin(Stdio::null());
            for (variable, leaf) in [
                ("HOME", "home"),
                ("XDG_RUNTIME_DIR", "runtime"),
                ("XDG_CONFIG_HOME", "config"),
                ("XDG_DATA_HOME", "data"),
                ("XDG_CACHE_HOME", "cache"),
            ] {
                let path = directory.path().join(leaf);
                std::fs::create_dir(&path).unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
                command.env(variable, path);
            }
            if caller == "app" {
                command.env(instance::UI_LAUNCH_FROM_APP_ENV, "1");
            }
            let told = directory.path().join("home/told");
            if caller == "menu" {
                command.env("DISPLAY", "fixture").env(
                    "PATH",
                    format!("{}:/usr/bin:/bin", directory.path().display()),
                );
            }
            let output = command.output().unwrap();
            let stdout = String::from_utf8(output.stdout).unwrap();
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert!(output.status.success(), "{stdout}\n{stderr}");
            assert!(stdout.contains("1 passed; 0 failed; 0 ignored;"));
            let errors = stderr
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .collect::<Vec<_>>();
            if caller == "menu" {
                let deadline = Instant::now() + Duration::from_secs(10);
                while !told.exists() {
                    assert!(Instant::now() < deadline, "nothing was shown: {stderr}");
                    thread::sleep(Duration::from_millis(5));
                }
                let told = std::fs::read_to_string(told).unwrap();
                assert!(told.contains("restart it outside cagents"), "{told}");
                continue;
            }
            if caller == "app" {
                // Nothing refused it: this build has no window program to start.
                assert_eq!(errors.len(), 1, "{stderr}");
                assert_eq!(errors[0]["error"]["kind"], "launch", "{}", errors[0]);
                continue;
            }
            assert_eq!(errors.len(), 4, "{stderr}");
            for error in &errors {
                assert_eq!(error["error"]["kind"], "permission_denied", "{error}");
                let message = error["error"]["message"].as_str().unwrap();
                assert!(
                    message.contains("a system terminal outside cagents."),
                    "{message}"
                );
            }
        }
        return;
    };
    let run = |arguments: &[&str]| {
        run_from_with_staged_lookup(
            ["cagents", "--json"].iter().chain(arguments).copied(),
            |_, _| Ok(None),
        )
    };
    if caller == "app" {
        assert_eq!(run(&["ui", "--new-window"]), ExitCode::FAILURE);
        return;
    }
    if caller == "menu" {
        // Written here, where no parallel test can hold it open while it runs.
        std::fs::write(
            "zenity",
            "#!/bin/sh\nfor text; do :; done\nprintf %s \"$text\" >\"$HOME/part\"\nmv \"$HOME/part\" \"$HOME/told\"\n",
        )
        .unwrap();
        std::fs::set_permissions("zenity", std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            run_from_with_staged_lookup(["cagents", "ui"], |_, _| Ok(None)),
            ExitCode::FAILURE
        );
        return;
    }

    // A daemon that knows this process as the person's own shell.
    let paths = cagents::daemon::RuntimePaths::discover().unwrap();
    std::fs::create_dir(&paths.directory).unwrap();
    std::fs::set_permissions(&paths.directory, std::fs::Permissions::from_mode(0o700)).unwrap();
    let lease = std::fs::File::create(&paths.lock).unwrap();
    assert_eq!(
        unsafe { libc::flock(lease.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    let daemon = UnixListener::bind(&paths.socket).unwrap();
    thread::spawn(move || {
        while let Ok((mut stream, _)) = daemon.accept() {
            let hello: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
            let peer = proof("fixture-host", "fixture-boot", "fixture-incarnation");
            let welcome = connected_envelope(hello.request_id, peer.clone(), peer);
            write_frame(
                &mut stream,
                &Capabilities::only(Capability::PersonStanding).with_frame(welcome),
            )
            .unwrap();
        }
    });
    assert!(caller_is_person_in_shell());

    for arguments in [
        &["ui"][..],
        &["ui", "--new-window"],
        &["ui", "--window", "work"],
        &["restart-windows", "--instance", "missing-instance"],
    ] {
        assert_eq!(run(arguments), ExitCode::FAILURE, "{arguments:?}");
    }

    let window = UnixListener::bind(paths.directory.with_file_name(
        if cagents::instance::IS_DEVELOPMENT {
            "cagents-development-ui.activate"
        } else {
            "cagents-ui.activate"
        },
    ))
    .unwrap();
    let raised = thread::spawn(move || {
        let (mut stream, _) = window.accept().unwrap();
        let mut request = String::new();
        BufReader::new(&stream).read_line(&mut request).unwrap();
        stream.write_all(b"ok\n").unwrap();
        request
    });
    assert_eq!(run(&["ui"]), ExitCode::SUCCESS);
    assert_eq!(raised.join().unwrap(), "activate\n");

    // A window that switches device says so, and gets as far as starting the
    // window program, which this build doesn't have.
    let refusal = |from_window| {
        launch_ui(false, Some("work"), None, from_window)
            .err()
            .map(|error| error.kind)
    };
    assert_eq!(refusal(true), Some("launch"));
    let devices = cagents::device::configuration_path().unwrap();
    std::fs::create_dir_all(devices.parent().unwrap()).unwrap();
    std::fs::write(
        devices,
        br#"{"devices":[{"name":"fixture-remote","host":"window-fixture.invalid","executable":"cagents"}]}"#,
    )
    .unwrap();
    cagents::device::select(Some("fixture-remote")).unwrap();
    assert_eq!(refusal(true), Some("launch"));
    assert_eq!(refusal(false), Some("permission_denied"));

    // A screen that explains why the window didn't open comes forward.
    let slot = cagents::device::window_slot(Some("work")).unwrap().unwrap();
    let _screen = cagents::instance::hold_device_reconnect(&slot)
        .unwrap()
        .unwrap();
    assert_eq!(refusal(false), None, "it is the one to use, raised or not");
    let screen = UnixListener::bind(paths.directory.with_file_name(format!(
        "{}-reconnect-{slot}",
        if cagents::instance::IS_DEVELOPMENT {
            "cagents-development-ui.activate"
        } else {
            "cagents-ui.activate"
        },
    )))
    .unwrap();
    let raised = thread::spawn(move || {
        let (mut stream, _) = screen.accept().unwrap();
        let mut request = String::new();
        BufReader::new(&stream).read_line(&mut request).unwrap();
        stream.write_all(b"ok\n").unwrap();
        request
    });
    assert_eq!(refusal(false), None);
    assert_eq!(raised.join().unwrap(), "activate\n");
}

/// A window switched to a device reopens there, unless this computer or a new
/// window was asked for, or the device is no longer saved.
#[cfg(target_os = "linux")]
#[test]
fn a_window_reopens_on_the_device_it_switched_to() {
    use cagents::device::{placement, scoped_window_slot};
    use std::os::unix::fs::PermissionsExt as _;
    const CHILD: &str = "CAGENTS_TEST_WINDOW_FOLLOWS_DEVICE";
    if std::env::var_os(CHILD).is_none() {
        let name = thread::current().name().unwrap().to_owned();
        let directory = tempfile::Builder::new()
            .prefix("wd-")
            .tempdir_in("/var/tmp")
            .unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .env_clear()
            .args(["--exact", &name, "--nocapture", "--test-threads=1"])
            .current_dir(directory.path())
            .env(CHILD, "1")
            .env("PATH", "/usr/bin:/bin")
            // A new window is refused from inside cagents, so a launch that
            // finds nothing to bring forward ends before it starts a program.
            .env(
                cagents::agent_execution::AUTHORITY_ENV,
                "inert-fixture-role",
            )
            .stdin(Stdio::null());
        for (variable, leaf) in [
            ("HOME", "home"),
            ("XDG_RUNTIME_DIR", "runtime"),
            ("XDG_CONFIG_HOME", "config"),
            ("XDG_DATA_HOME", "data"),
            ("XDG_CACHE_HOME", "cache"),
        ] {
            let path = directory.path().join(leaf);
            std::fs::create_dir(&path).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
            command.env(variable, path);
        }
        let output = command.output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stdout}\n{stderr}");
        assert!(stdout.contains("1 passed; 0 failed; 0 ignored;"));
        return;
    }

    let devices = cagents::device::configuration_path().unwrap();
    std::fs::create_dir_all(devices.parent().unwrap()).unwrap();
    std::fs::write(
        devices,
        br#"{"devices":[{"name":"fixture-remote","host":"window-fixture.invalid","executable":"cagents"}]}"#,
    )
    .unwrap();
    // The device windows' reconnect screens are up, so a launch that follows
    // the record finds one, and any other finds nothing.
    let _screens = [instance::PRIMARY_WINDOW, "work"].map(|slot| {
        instance::hold_device_reconnect(&scoped_window_slot("fixture-remote", slot))
            .unwrap()
            .unwrap()
    });
    let refusal = |new_window, slot| {
        launch_ui(new_window, slot, None, false)
            .err()
            .map(|error| error.kind)
    };
    let here = Some("permission_denied");
    assert_eq!(refusal(false, None), here, "nothing was recorded");

    placement::record(instance::PRIMARY_WINDOW, Some("fixture-remote")).unwrap();
    assert_eq!(refusal(false, None), None);
    assert_eq!(refusal(false, Some(instance::PRIMARY_WINDOW)), None);
    assert_eq!(refusal(false, Some("work")), here, "it never switched");
    placement::record("work", Some("fixture-remote")).unwrap();
    assert_eq!(refusal(false, Some("work")), None);
    assert_eq!(refusal(true, None), here, "a new window was asked for");

    placement::record("work", Some("removed-remote")).unwrap();
    assert_eq!(refusal(false, Some("work")), here, "its device was removed");

    // `--device local`, which this process can't take back.
    cagents::device::select(Some("local")).unwrap();
    assert_eq!(refusal(false, None), here, "this computer was asked for");
    assert_eq!(
        placement::device(instance::PRIMARY_WINDOW)
            .unwrap()
            .as_deref(),
        Some("fixture-remote"),
        "the record stays as it was"
    );
}

#[test]
fn readable_channel_list_has_headers_and_a_plain_empty_state() {
    assert_eq!(channel_list_human(&[], 120), "No channels");
    let channel = ModelChannel {
        id: ChannelId::new(),
        repository: "/repo/.git".into(),
        title: "Build\nlogs".into(),
        title_source: Default::default(),
        ordinal: 1,
        checkout: None,
        internal: false,
        agent_title: None,
    };
    let human = channel_list_human(&[&channel], 120);
    assert_eq!(human.lines().count(), 2);
    assert_eq!(
        human
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>(),
        ["CHANNEL", "REPOSITORY", "TITLE"]
    );
    assert!(human.ends_with("Build logs"));
    assert!(human.contains(&channel.id.to_string()));
    // Standard Git repositories display their checkout folder, matching `project list`.
    assert!(human.contains("/repo"));
    assert!(!human.contains("/repo/.git"), "{human}");
    let linked = ModelChannel {
        checkout: Some("/repo/worktrees/feature".into()),
        ..channel.clone()
    };
    let human = channel_list_human(&[&channel, &linked], 120);
    assert_eq!(
        human
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>(),
        ["CHANNEL", "REPOSITORY", "TITLE", "CHECKOUT"]
    );
    assert!(human.ends_with("/repo/worktrees/feature"));
}

#[test]
fn channel_list_displays_project_paths_without_dot_git_and_preserves_json_keys() {
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let peer_proof = proof("session", "boot", "incarnation");
    let channel = |repository: &str, title: &str, ordinal| ModelChannel {
        id: ChannelId::new(),
        repository: PathBuf::from(repository),
        title: title.into(),
        title_source: Default::default(),
        ordinal,
        checkout: None,
        internal: false,
        agent_title: None,
    };
    let standard = channel("/tmp/atlas/.git", "Standard", 3);
    let bare = channel("/tmp/atlas.git", "Bare", 2);
    let nongit = channel("/tmp/nongit", "Folder", 1);
    let served = vec![standard.clone(), bare.clone(), nongit.clone()];
    let server = thread::spawn(move || {
        let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        write_frame(
            &mut server_stream,
            &connected_envelope(1, peer_proof.clone(), peer_proof.clone()),
        )
        .unwrap();
        let listed: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        assert_eq!(listed.request, ClientRequest::ReadWorkspaceModel);
        let model = WorkspaceModel {
            identity: uuid::Uuid::new_v4(),
            sequence: 11,
            channels: served,
            ..WorkspaceModel::default()
        };
        write_frame(
            &mut server_stream,
            &model_envelope(listed.request_id, peer_proof, model),
        )
        .unwrap();
    });
    let mut client = ControlClient::from_stream(client_stream).unwrap();
    let output = channel_output(
        &mut client,
        ChannelCommand::List {
            repository: None,
            limit: None,
        }
        .resolved()
        .unwrap(),
    )
    .unwrap();
    server.join().unwrap();

    assert_eq!(output.command, "channel.list");
    let rows: Vec<Vec<&str>> = output
        .human
        .lines()
        .map(|line| line.split_whitespace().collect())
        .collect();
    let standard_id = standard.id.to_string();
    let bare_id = bare.id.to_string();
    let nongit_id = nongit.id.to_string();
    assert_eq!(rows.len(), 4, "{}", output.human);
    assert_eq!(rows[0], ["CHANNEL", "REPOSITORY", "TITLE"]);
    assert_eq!(rows[1], [standard_id.as_str(), "/tmp/atlas", "Standard"]);
    assert_eq!(rows[2], [bare_id.as_str(), "/tmp/atlas.git", "Bare"]);
    assert_eq!(rows[3], [nongit_id.as_str(), "/tmp/nongit", "Folder"]);
    assert!(
        !output.human.contains("/tmp/atlas/.git"),
        "{}",
        output.human
    );

    // JSON keeps the canonical repository keys unchanged.
    assert_eq!(output.data["channels"], json!([standard, bare, nongit]));
    assert_eq!(
        output.data["channels"][0]["repository"],
        json!("/tmp/atlas/.git")
    );
    assert_eq!(
        output.data["channels"][1]["repository"],
        json!("/tmp/atlas.git")
    );
    assert_eq!(
        output.data["channels"][2]["repository"],
        json!("/tmp/nongit")
    );

    if !cagents::device::is_remote()
        && let Some(home) = std::env::var_os("HOME").map(PathBuf::from)
        && home.is_absolute()
        && home.as_path() != Path::new("/")
    {
        let under_home = ModelChannel {
            id: ChannelId::new(),
            repository: home.join("atlas/.git"),
            title: "Home".into(),
            title_source: Default::default(),
            ordinal: 4,
            checkout: None,
            internal: false,
            agent_title: None,
        };
        let human = channel_list_human(&[&under_home], 120);
        let row: Vec<&str> = human.lines().nth(1).unwrap().split_whitespace().collect();
        let under_home_id = under_home.id.to_string();
        assert_eq!(row, [under_home_id.as_str(), "~/atlas", "Home"]);
        assert!(!human.contains(".git"), "{human}");
    }
}

#[test]
fn channel_list_repository_filter_hint_omits_dot_git() {
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let peer_proof = proof("session", "boot", "incarnation");
    let repository = PathBuf::from("/tmp/atlas/.git");
    let first = ChannelId::new();
    let second = ChannelId::new();
    let model = model_with_channels(&repository, &[(first, "First", 2), (second, "Second", 1)]);
    let server = thread::spawn(move || {
        let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        write_frame(
            &mut server_stream,
            &connected_envelope(1, peer_proof.clone(), peer_proof.clone()),
        )
        .unwrap();
        let listed: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        assert_eq!(listed.request, ClientRequest::ReadWorkspaceModel);
        write_frame(
            &mut server_stream,
            &model_envelope(listed.request_id, peer_proof, model),
        )
        .unwrap();
    });
    let mut client = ControlClient::from_stream(client_stream).unwrap();
    let output = channel_output(
        &mut client,
        ResolvedChannel::List {
            repository: Some(repository),
            limit: Some(1),
        },
    )
    .unwrap();
    server.join().unwrap();

    assert!(
        output
            .human
            .contains("channel list --repository /tmp/atlas --limit 0"),
        "{}",
        output.human
    );
    assert!(
        !output.human.contains("/tmp/atlas/.git"),
        "{}",
        output.human
    );
    assert_eq!(output.data["omitted"], json!(1));
    assert_eq!(
        output.data["channels"][0]["repository"],
        json!("/tmp/atlas/.git")
    );
}

#[test]
fn a_rebuild_stop_timeout_reports_an_unfinished_stop() {
    let message = "the daemon (process 7) did not exit within 30 seconds of SIGTERM";
    let timeout = rebuild_stop_error(io::Error::new(io::ErrorKind::TimedOut, message).into());
    assert_eq!(timeout.kind, "shutdown_timeout");
    assert_eq!(error_exit_code(&timeout), ExitCode::from(3));
    assert_eq!(timeout.message, message, "no runtime-preparation prefix");
    assert_eq!(timeout.details.unwrap()["stopped"], json!(false));
    let other = rebuild_stop_error(io::Error::other("refused").into());
    assert_eq!(other.kind, "daemon_process");
    assert_eq!(error_exit_code(&other), ExitCode::FAILURE);
    assert_eq!(other.message, "refused");
}

#[test]
fn rebuild_stop_requires_explicit_permission_before_touching_a_daemon() {
    let error = execute_daemon(DaemonCommand::StopForRebuild {
        including_subagents: false,
    })
    .err()
    .expect("unconfirmed rebuild must refuse before process lookup");
    assert_eq!(error.kind, "confirmation_required");
    assert!(error.message.contains("--including-subagents"));
    let cli = Cli::try_parse_from([
        "cagents",
        "daemon",
        "stop-for-rebuild",
        "--including-subagents",
    ])
    .unwrap();
    assert!(matches!(
        cli.command,
        TopCommand::Daemon {
            command: DaemonCommand::StopForRebuild {
                including_subagents: true
            }
        }
    ));
}

#[test]
fn a_device_ssh_cannot_reach_is_reported_by_kind_with_what_ssh_said() {
    let error = io::Error::new(
        io::ErrorKind::HostUnreachable,
        cagents::device::Unreachable {
            device: "build-host".into(),
            recovery: cagents::device::Recovery::Ssh {
                host: "me@build-host".into(),
                executable: "cagents".into(),
            },
            reason: cagents::device::UnreachableReason::Reported(
                "connect to host build-host port 22: Connection timed out".into(),
            ),
            connection: None,
        },
    );
    let error = device_app_error(error);
    assert_eq!(error.kind, "device_unreachable");
    assert_eq!(
        error.details,
        Some(json!({
            "device": "build-host",
            "host": "me@build-host",
            "reason": "connect to host build-host port 22: Connection timed out",
        }))
    );
    assert_eq!(device_app_error(io::Error::other("lost")).kind, "device");
}

/// A device SSH reached that said nothing in time is reported as slow,
/// not unreachable, by a command and by a window that didn't start
/// (#4486).
#[test]
fn a_slow_device_is_reported_apart_from_an_unreachable_one() {
    let slow = || {
        io::Error::new(
            io::ErrorKind::TimedOut,
            cagents::device::Unresponsive {
                device: "build-host".into(),
                recovery: cagents::device::Recovery::Ssh {
                    host: "me@build-host".into(),
                    executable: "cagents".into(),
                },
                reached: cagents::device::Reached::BridgeStarted,
                connection: None,
            },
        )
    };
    let error = device_app_error(slow());
    assert_eq!(error.kind, "device_unresponsive");
    assert_eq!(
        error.details,
        Some(json!({
            "device": "build-host",
            "host": "me@build-host",
            "reached": "bridge_started",
        }))
    );
    let device = cagents::device::Device {
        name: "build-host".into(),
        host: "me@build-host".into(),
        executable: "cagents".into(),
    };
    // A window passes its failure back as text.
    let window = |error: &io::Error| io::Error::other(format!("cagents: {error}"));
    assert_eq!(
        launch_error_on(Some(&device), window(&slow())).kind,
        "device_unresponsive"
    );
    let unreachable = io::Error::new(
        io::ErrorKind::HostUnreachable,
        cagents::device::Unreachable {
            device: "build-host".into(),
            recovery: cagents::device::Recovery::Ssh {
                host: "me@build-host".into(),
                executable: "cagents".into(),
            },
            reason: cagents::device::UnreachableReason::TimedOut,
            connection: None,
        },
    );
    let launched = launch_error_on(Some(&device), window(&unreachable));
    assert_eq!(launched.kind, "device_unreachable");
    assert_eq!(
        launched.details,
        Some(json!({ "device": "build-host", "host": "me@build-host" }))
    );
    assert_eq!(launch_error_on(None, window(&unreachable)).kind, "launch");
    assert_eq!(
        launch_error_on(Some(&device), io::Error::other("no display")).kind,
        "launch"
    );
}

#[test]
fn peer_failures_report_the_path_or_reason_without_an_ssh_host() {
    use cagents::device::{
        ConnectionDiagnostics, ConnectionPath, Reached, Recovery, Unreachable, UnreachableReason,
        Unresponsive,
    };

    let offline = device_app_error(io::Error::new(
        io::ErrorKind::HostUnreachable,
        Unreachable {
            device: "office".into(),
            reason: UnreachableReason::PeerOffline,
            recovery: Recovery::Retry,
            connection: Some(ConnectionDiagnostics {
                path: ConnectionPath::Relayed,
                rtt_ms: Some(80),
            }),
        },
    ));
    assert_eq!(offline.kind, "device_unreachable");
    assert_eq!(
        offline.details,
        Some(json!({
            "device": "office", "reason": "peer offline", "cause": "peer_offline",
            "connection": { "path": "relayed", "rtt_ms": 80 },
        }))
    );

    let relay = device_app_error(io::Error::new(
        io::ErrorKind::TimedOut,
        Unresponsive {
            device: "office".into(),
            reached: Reached::PeerReached,
            recovery: Recovery::Retry,
            connection: Some(ConnectionDiagnostics {
                path: ConnectionPath::Relayed,
                rtt_ms: Some(80),
            }),
        },
    ));
    assert_eq!(relay.kind, "device_unresponsive");
    assert_eq!(
        relay.details,
        Some(json!({
            "device": "office", "reached": "peer_reached",
            "connection": { "path": "relayed", "rtt_ms": 80 },
        }))
    );
    assert!(relay.message.contains("(relayed, 80 ms)"));
}

use std::{os::unix::net::UnixStream, thread};

use cagents::model::{BootId, HostIncarnation, HostSessionId};

use super::*;

#[test]
fn printable_escapes_terminal_and_bidirectional_controls() {
    assert_eq!(
        printable("a\u{1b}[2Jb\u{202E}c\u{2066}d\u{061C}e\u{200F}f"),
        "a\\u{1b}[2Jb\\u{202e}c\\u{2066}d\\u{61c}e\\u{200f}f"
    );
    assert_eq!(printable("plain é 日本"), "plain é 日本");
}

#[test]
fn unattached_upgrade_conversations_are_named_with_their_reasons() {
    let conversation = |reason: &str| cagents::upgrade::handoff::UnattachedSummary {
        id: TerminalId::new(),
        provider: cagents::agent::Provider::Codex,
        conversation: Some("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".into()),
        working_directory: "/work/project".into(),
        reason: reason.into(),
        disposition: cagents::upgrade::handoff::UnattachedDisposition::Retained,
    };
    let one = describe_unattached(
        &[conversation("no rollout found for thread id")],
        Some(Path::new("/data/daemon-upgrade.unattached.json")),
    );
    assert!(
        one.starts_with("1 retained chat could not be reattached"),
        "{one}"
    );
    assert!(one.contains("Nothing was restarted or resent"), "{one}");
    assert!(
        one.contains(
            "\n  Codex aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa in /work/project: no rollout found for thread id"
        ),
        "{one}"
    );
    assert!(
        one.ends_with("\n  evidence: /data/daemon-upgrade.unattached.json"),
        "{one}"
    );
    let mut unconfirmed = conversation("The durable native holder is unavailable");
    unconfirmed.conversation = None;
    let two = describe_unattached(&[conversation("unavailable"), unconfirmed], None);
    assert!(two.starts_with("2 retained chats"), "{two}");
    assert!(two.contains("(unconfirmed chat)"), "{two}");
    assert!(!two.contains("evidence:"), "{two}");
    let hostile = describe_unattached(&[conversation("refused\u{1b}]52;c;x\u{7}\nforged")], None);
    assert!(
        hostile.contains("refused\\u{1b}]52;c;x\\u{7}\\nforged"),
        "{hostile}"
    );
    assert!(
        !hostile.chars().any(|c| c.is_control() && c != '\n'),
        "{hostile}"
    );
    assert_eq!(hostile.lines().count(), 2, "{hostile}");

    // A restart the update stopped is described as stopped, never as a
    // provider that was left running, and is grouped apart from those.
    let mut stopped = conversation("Codex server did not open its local socket within 15 seconds");
    stopped.disposition = cagents::upgrade::handoff::UnattachedDisposition::Stopped;
    let mixed = describe_unattached(&[conversation("unavailable"), stopped], None);
    let lines = mixed.lines().collect::<Vec<_>>();
    assert!(
        lines[0].starts_with("1 retained chat could not be reattached"),
        "{mixed}"
    );
    assert!(lines[1].ends_with(": unavailable"), "{mixed}");
    assert!(
        lines[2].starts_with("1 chat could not be restarted"),
        "{mixed}"
    );
    assert!(lines[2].contains("left none of them running"), "{mixed}");
    // Another conversation can have taken this one's card.
    assert!(
        lines[2].ends_with("unless its line below names another way."),
        "{mixed}"
    );
    assert!(lines[3].ends_with("within 15 seconds"), "{mixed}");
}

fn parsed_confirm<const N: usize>(arguments: [&str; N]) -> Option<Option<String>> {
    match Cli::try_parse_from(arguments).unwrap().command {
        TopCommand::Daemon {
            command: DaemonCommand::Stop { confirm, .. },
        } => confirm,
        other => panic!("expected a daemon stop command, got {other:?}"),
    }
}

#[test]
fn upgrade_relaunch_choice_is_explicit_either_way_or_left_to_settings() {
    let parsed = |arguments: &[&str]| {
        let arguments = ["cagents", "daemon", "prepare-upgrade", "--yes"]
            .into_iter()
            .chain(arguments.iter().copied());
        match Cli::try_parse_from(arguments).map(|cli| cli.command) {
            Ok(TopCommand::Daemon {
                command:
                    DaemonCommand::PrepareUpgrade {
                        relaunch_agents,
                        no_relaunch_agents,
                        ..
                    },
            }) => Some((relaunch_agents, no_relaunch_agents)),
            Ok(other) => panic!("expected an upgrade command, got {other:?}"),
            Err(_) => None,
        }
    };
    assert_eq!(parsed(&[]), Some((false, false)));
    assert_eq!(parsed(&["--relaunch-agents"]), Some((true, false)));
    assert_eq!(parsed(&["--no-relaunch-agents"]), Some((false, true)));
    assert_eq!(parsed(&["--relaunch-agents", "--no-relaunch-agents"]), None);
}

#[test]
fn shutdown_cli_policies_and_no_wait_results_preserve_acceptance_not_completion() {
    let cli = Cli::try_parse_from([
        "cagents",
        "daemon",
        "stop",
        "--require-empty",
        "--expected-generation",
        "9",
    ])
    .unwrap();
    assert!(matches!(
        cli.command,
        TopCommand::Daemon {
            command: DaemonCommand::Stop {
                require_empty: true,
                expected_generation: Some(9),
                confirm: None,
                no_wait: false,
            }
        }
    ));
    assert!(
        Cli::try_parse_from(["cagents", "daemon", "stop", "--require-empty", "--confirm"]).is_err()
    );
    // A service unit has no terminal, so `--confirm` must also accept the
    // counted capability that replaces the prompt.
    assert_eq!(
        parsed_confirm(["cagents", "daemon", "stop", "--confirm", "{\"token\":1}"]),
        Some(Some("{\"token\":1}".to_owned()))
    );
    assert_eq!(
        parsed_confirm(["cagents", "daemon", "stop", "--confirm"]),
        Some(None)
    );
    assert_eq!(parsed_confirm(["cagents", "daemon", "stop"]), None);
    let cli = Cli::try_parse_from(["cagents", "daemon", "stop", "--no-wait"]).unwrap();
    assert!(matches!(
        cli.command,
        TopCommand::Daemon {
            command: DaemonCommand::Stop { no_wait: true, .. }
        }
    ));
    let output = shutdown_output(ShutdownOutcome::Accepted {
        live_terminals_before: 7,
        termination_requested: true,
    })
    .unwrap();
    assert_eq!(
        output.data,
        json!({ "outcome": "accepted", "live_terminals_before": 7, "termination_requested": true })
    );
    assert!(output.data.get("stopped").is_none());
    let error = shutdown_output(ShutdownOutcome::InventoryChanged { current_count: 1 })
        .err()
        .unwrap();
    assert_eq!(error.details.unwrap()["outcome"], "inventory_changed");
}

fn proof(session: &str, boot: &str, incarnation: &str) -> HostSessionProof {
    HostSessionProof {
        host_session_id: HostSessionId::new(session),
        boot_id: BootId::new(boot),
        host_incarnation: HostIncarnation::new(incarnation),
    }
}

fn connected_envelope(
    request_id: u64,
    envelope_proof: HostSessionProof,
    response_proof: HostSessionProof,
) -> ServerEnvelope {
    ServerEnvelope {
        version: PROTOCOL_VERSION,
        request_id: Some(request_id),
        proof: envelope_proof,
        message: ServerMessage::Response {
            response: ServerResponse::Connected {
                proof: response_proof,
                resumed: Vec::new(),
            },
        },
    }
}

/// `channel spawn` opens the project before creating the channel in it,
/// mints the id itself, and reports the created channel under the
/// `channel.spawn` envelope every automation keys on.
///
/// The fixture is a real repository because the key is whatever `git`
/// resolves, not the path the user named: a fixture that never ran `git`
/// could not tell the two apart, which is how a key no window could match
/// shipped.
#[test]
fn channel_spawn_opens_the_project_then_creates_the_channel_it_minted() {
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let peer_proof = proof("session", "boot", "incarnation");
    // No usable `git` means there is no key to derive and nothing this test
    // can assert. Every lane that runs it has one.
    let Some(checkout) = git_checkout() else {
        return;
    };
    let repository = checkout.path().to_path_buf();
    // The common Git directory, which is what a window stores for a project
    // and therefore what the channel has to be keyed on.
    let expected =
        cagents::workspace_model::canonical_repository(&repository.join(".git")).unwrap();
    let server_repository = expected.clone();
    // Derived the same way the CLI derives it, from the checkout the key's
    // Git directory belongs to.
    let expected_name = checkout
        .path()
        .file_name()
        .expect("the fixture checkout is named")
        .to_string_lossy()
        .into_owned();
    let server = thread::spawn(move || {
        let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        write_frame(
            &mut server_stream,
            &connected_envelope(1, peer_proof.clone(), peer_proof.clone()),
        )
        .unwrap();
        let opened: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        assert_eq!(
            opened.request,
            ClientRequest::EditWorkspaceModel {
                edit: ModelEdit::OpenProject {
                    kind: Default::default(),
                    repository: server_repository.clone(),
                    // The checkout's name, never the key's own last
                    // component, which is `.git` and names nothing.
                    name: expected_name.clone(),
                },
            },
            "the project a channel needs is opened first"
        );
        write_frame(
            &mut server_stream,
            &model_envelope(
                opened.request_id,
                peer_proof.clone(),
                WorkspaceModel::default(),
            ),
        )
        .unwrap();
        let created: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        let ClientRequest::EditWorkspaceModel {
            edit:
                ModelEdit::CreateChannel {
                    id,
                    repository: asked,
                    title,
                    ..
                },
        } = created.request
        else {
            panic!("expected a channel creation, got {:?}", created.request);
        };
        assert_eq!(asked, server_repository);
        assert_eq!(title, "probe");
        let model = WorkspaceModel {
            project_order: Vec::new(),
            browser_agents: Vec::new(),
            navigation_orders: Vec::new(),
            identity: uuid::Uuid::new_v4(),
            sequence: 2,
            projects: Vec::new(),
            channels: vec![ModelChannel {
                title_source: Default::default(),
                id,
                repository: server_repository,
                title,
                ordinal: 4,
                checkout: None,
                internal: false,
                agent_title: None,
            }],
            closed_projects: Vec::new(),
            views: Vec::new(),
            agents: Vec::new(),
        };
        write_frame(
            &mut server_stream,
            &model_envelope(created.request_id, peer_proof, model),
        )
        .unwrap();
        id
    });
    let mut client = ControlClient::from_stream(client_stream).unwrap();
    // Through the real resolution, so the test proves the key the CLI sends
    // is the one `git` derives rather than the one the test hands it.
    let resolved = ChannelCommand::Spawn {
        repository: Some(repository),
        title: "probe".into(),
        checkout: None,
    }
    .resolved()
    .unwrap();
    let output = channel_output(&mut client, resolved).unwrap();
    let id = server.join().unwrap();
    assert_eq!(output.command, "channel.spawn");
    assert_eq!(output.data["channel"]["id"], json!(id.to_string()));
    assert_eq!(output.data["channel"]["ordinal"], json!(4));
    assert_eq!(output.data["sequence"], json!(2));
    assert_eq!(
        output.human,
        format!(
            "{id}\t{}\tprobe",
            cagents::workspace_model::primary_checkout(&expected).display()
        ),
        "one tab-separated line: id, checkout, title"
    );
}

/// Answers the reads a close makes of what runs in the channels it takes.
fn answer_nothing_running(stream: &mut UnixStream, envelope_proof: &HostSessionProof) {
    for _ in 0..3 {
        let request: ClientEnvelope = read_frame(stream).unwrap().unwrap();
        let response = closing::tests::nothing_running(&request.request);
        write_frame(
            stream,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(request.request_id),
                proof: envelope_proof.clone(),
                message: ServerMessage::Response { response },
            },
        )
        .unwrap();
    }
}

fn model_envelope(
    request_id: u64,
    envelope_proof: HostSessionProof,
    model: WorkspaceModel,
) -> ServerEnvelope {
    ServerEnvelope {
        version: PROTOCOL_VERSION,
        request_id: Some(request_id),
        proof: envelope_proof,
        message: ServerMessage::Response {
            response: ServerResponse::WorkspaceModel { model },
        },
    }
}

/// A real repository, because every key here is whatever `git` resolves
/// rather than the path the test names. `None` when there is no usable
/// `git`, so the suite skips instead of failing on a machine without one.
fn git_checkout() -> Option<tempfile::TempDir> {
    let checkout = tempfile::tempdir().unwrap();
    let initialized = Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(checkout.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    initialized
        .is_ok_and(|status| status.success())
        .then_some(checkout)
}

fn git(checkout: &Path, arguments: &[&str]) {
    let status = Command::new("git")
        .args(arguments)
        .current_dir(checkout)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Cagents")
        .env("GIT_AUTHOR_EMAIL", "cagents@example.invalid")
        .env("GIT_COMMITTER_NAME", "Cagents")
        .env("GIT_COMMITTER_EMAIL", "cagents@example.invalid")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("git runs");
    assert!(status.success(), "git {arguments:?}");
}

/// The project a shell opens is the project a window opens, from wherever
/// the shell happened to be standing.
///
/// A linked worktree is the case that discriminates: its own Git directory
/// is `<common>/worktrees/<name>`, so keying on that would give one
/// checkout one project per worktree the user ever ran the verb from, and
/// the sidebar would fill with duplicates of the same repository.
#[test]
fn project_open_keys_one_project_from_every_worktree_of_one_checkout() {
    let Some(checkout) = git_checkout() else {
        return;
    };
    std::fs::write(checkout.path().join("file"), b"one\n").unwrap();
    git(checkout.path(), &["add", "-A"]);
    git(checkout.path(), &["commit", "--quiet", "-m", "initial"]);
    let linked = checkout.path().join("linked");
    git(
        checkout.path(),
        &["worktree", "add", "-b", "linked", linked.to_str().unwrap()],
    );

    let key = |path: &Path| {
        let ResolvedProject::Open { repository, .. } = ProjectCommand::Open {
            path: Some(path.to_path_buf()),
        }
        .resolved()
        .unwrap_or_else(|error| panic!("{} resolves: {}", path.display(), error.message)) else {
            panic!("`project open` resolves to an open");
        };
        repository
    };

    let expected = canonical_repository(&checkout.path().join(".git")).unwrap();
    assert_eq!(key(checkout.path()), expected);
    assert_eq!(
        key(&linked),
        expected,
        "a linked worktree is the same project as the checkout it belongs to"
    );
}

#[test]
fn project_and_channel_open_name_a_separate_git_directory_from_its_checkout() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().canonicalize().unwrap();
    let primary = root.join("primary");
    let metadata = root.join("metadata");
    let linked = root.join("linked");
    git(
        &root,
        &[
            "init",
            "--template=",
            "--separate-git-dir",
            "metadata",
            "primary",
        ],
    );
    git(&primary, &["commit", "--allow-empty", "-m", "initial"]);
    git(&primary, &["worktree", "add", "--detach", "../linked"]);

    let ResolvedProject::Open {
        repository, name, ..
    } = (ProjectCommand::Open {
        path: Some(primary.clone()),
    })
    .resolved()
    .unwrap()
    else {
        panic!("expected a project open");
    };
    assert_eq!(repository, metadata);
    assert_eq!(name, "primary");

    let mut model = model_with_channels(&metadata, &[]);
    model.projects[0].name = name;
    // The key says nothing of the folder, but it was opened just now.
    assert_eq!(
        project_line(&model.projects[0]),
        format!("{}\tprimary", primary.display())
    );
    let ResolvedChannel::Spawn {
        repository, name, ..
    } = (ChannelCommand::Spawn {
        repository: None,
        title: "Work".into(),
        checkout: Some(linked.clone()),
    })
    .resolved_with_model(Some(&model))
    .unwrap()
    else {
        panic!("expected a channel spawn");
    };
    assert_eq!(repository, metadata);
    assert_eq!(name, "primary");

    git(&primary, &["config", "core.worktree", "../primary"]);
    let (_, name) = resolve_named_project(Some(linked), None).unwrap();
    assert_eq!(name, "primary");
}

/// Both argument errors are settled by the argument alone, so they answer
/// without a daemon: starting one for a command that cannot succeed leaves
/// a process behind that the user never asked for and did not get a result
/// from. `ResolvedProject` is the proof this ordering cannot drift -
/// `project_output` takes nothing else, and only `resolved` makes one.
#[test]
fn open_folder_identity_survives_git_initialization_for_projects_and_channels() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let mut model = WorkspaceModel::default();
    model.projects.push(ModelProject {
        kind: cagents::model::ProjectKind::Folder,
        repository: root.clone(),
        name: "Folder".into(),
        ordinal: 0,
    });
    // Broken metadata deliberately proves the existing key is consulted
    // before attempting Git rediscovery, not only corrected afterwards.
    std::fs::create_dir(root.join(".git")).unwrap();
    std::fs::write(root.join(".git/HEAD"), "invalid ref\n").unwrap();
    let ResolvedProject::Open { repository, .. } = (ProjectCommand::Open {
        path: Some(root.clone()),
    })
    .resolved_with_model(Some(&model))
    .unwrap() else {
        panic!("expected open");
    };
    assert_eq!(repository, root);
    assert_eq!(
        resolve_project_location(Some(root.clone()), Some(&model))
            .unwrap()
            .kind,
        cagents::model::ProjectKind::Folder
    );
    let ResolvedChannel::Spawn { repository, .. } = (ChannelCommand::Spawn {
        repository: Some(root.clone()),
        title: "Work".into(),
        checkout: None,
    })
    .resolved_with_model(Some(&model))
    .unwrap() else {
        panic!("expected channel");
    };
    assert_eq!(repository, root);
    model.projects.clear();
    assert!(resolve_repository(Some(root), Some(&model)).is_err());
}

#[test]
fn an_open_folder_becomes_a_git_project_under_its_own_key() {
    let Some(checkout) = git_checkout() else {
        return;
    };
    let root = checkout.path().canonicalize().unwrap();
    let inside = root.join("inside");
    std::fs::create_dir(&inside).unwrap();
    let resolved = |path: &Path| {
        let model = WorkspaceModel {
            projects: vec![ModelProject {
                kind: cagents::model::ProjectKind::Folder,
                repository: path.to_owned(),
                name: "Folder".into(),
                ordinal: 0,
            }],
            ..Default::default()
        };
        let ResolvedProject::Open {
            repository, kind, ..
        } = (ProjectCommand::Open {
            path: Some(path.to_owned()),
        })
        .resolved_with_model(Some(&model))
        .unwrap()
        else {
            panic!("expected open");
        };
        (repository, kind)
    };
    assert_eq!(
        resolved(&root),
        (root.clone(), cagents::model::ProjectKind::Git)
    );
    assert_eq!(
        resolved(&inside),
        (inside.clone(), cagents::model::ProjectKind::Folder)
    );
}

#[test]
fn project_resolution_rejects_files_and_accepts_plain_folders() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("file");
    std::fs::write(&file, b"not a directory\n").unwrap();

    let Err(error) = (ProjectCommand::Open {
        path: Some(file.clone()),
    })
    .resolved() else {
        panic!("a file is not a repository");
    };
    assert_eq!(error.kind, "repository");
    assert_eq!(
        error.message,
        format!(
            "`{}` is not a directory",
            std::fs::canonicalize(&file).unwrap().display()
        )
    );

    if Command::new("git").arg("--version").output().is_err() {
        return;
    }
    let ResolvedProject::Close { repository, .. } = (ProjectCommand::Close {
        path: Some(directory.path().to_path_buf()),
        yes: true,
    })
    .resolved()
    .unwrap() else {
        panic!("expected a resolved close");
    };
    assert_eq!(repository, directory.path().canonicalize().unwrap());
}

/// `project open` is the upsert a window publishes, with the key `git`
/// resolves and the name the checkout carries, and it reports the project
/// the registry ended up holding - including the rank, which only the
/// registry knows.
#[test]
fn project_open_publishes_the_upsert_a_window_would_and_reports_the_row() {
    let Some(checkout) = git_checkout() else {
        return;
    };
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let peer_proof = proof("session", "boot", "incarnation");
    let expected = canonical_repository(&checkout.path().join(".git")).unwrap();
    let name = checkout
        .path()
        .file_name()
        .expect("the fixture checkout is named")
        .to_string_lossy()
        .into_owned();
    let served = expected.clone();
    let served_name = name.clone();
    let server = thread::spawn(move || {
        let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        write_frame(
            &mut server_stream,
            &connected_envelope(1, peer_proof.clone(), peer_proof.clone()),
        )
        .unwrap();
        let opened: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        assert_eq!(
            opened.request,
            ClientRequest::EditWorkspaceModel {
                edit: ModelEdit::ReopenProject {
                    kind: Default::default(),
                    repository: served.clone(),
                    // The checkout's name, never the key's own last
                    // component, which is `.git` and names nothing.
                    name: served_name.clone(),
                },
            },
            "the CLI opens a project exactly as a window publishes one"
        );
        let model = WorkspaceModel {
            project_order: Vec::new(),
            browser_agents: Vec::new(),
            navigation_orders: Vec::new(),
            identity: uuid::Uuid::new_v4(),
            sequence: 4,
            projects: vec![ModelProject {
                kind: Default::default(),
                repository: served,
                name: served_name,
                ordinal: 2,
            }],
            channels: Vec::new(),
            closed_projects: Vec::new(),
            views: Vec::new(),
            agents: Vec::new(),
        };
        write_frame(
            &mut server_stream,
            &model_envelope(opened.request_id, peer_proof, model),
        )
        .unwrap();
    });
    let mut client = ControlClient::from_stream(client_stream).unwrap();
    let resolved = ProjectCommand::Open {
        path: Some(checkout.path().to_path_buf()),
    }
    .resolved()
    .unwrap();
    let output = project_output(&mut client, resolved).unwrap();
    server.join().unwrap();
    assert_eq!(output.command, "project.open");
    assert_eq!(output.data["project"]["ordinal"], json!(2));
    assert_eq!(output.data["sequence"], json!(4));
    assert_eq!(
        output.human,
        format!(
            "{}\t{name}",
            cagents::workspace_model::primary_checkout(&expected).display()
        ),
        "one tab-separated line: checkout, name"
    );
}

/// A listing is of the registry, which records no source: a project a
/// window opened and one a shell opened are the same row, listed in the
/// order every sidebar shows: the arranged projects first, then the rest
/// by path.
#[test]
fn project_list_answers_in_sidebar_order_and_tells_no_source_apart() {
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let peer_proof = proof("session", "boot", "incarnation");
    let project = |repository: &str, name: &str, ordinal| ModelProject {
        kind: Default::default(),
        repository: PathBuf::from(repository),
        name: name.into(),
        ordinal,
    };
    let window_opened = project("/window/.git", "window", 1);
    let cli_opened = project("/shell/.git", "shell", 2);
    let newest = project("/alpha/.git", "alpha", 3);
    let served = vec![window_opened.clone(), cli_opened.clone(), newest.clone()];
    let server = thread::spawn(move || {
        let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        write_frame(
            &mut server_stream,
            &connected_envelope(1, peer_proof.clone(), peer_proof.clone()),
        )
        .unwrap();
        let listed: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        assert_eq!(listed.request, ClientRequest::ReadWorkspaceModel);
        let model = WorkspaceModel {
            navigation_orders: Vec::new(),
            identity: uuid::Uuid::new_v4(),
            sequence: 7,
            projects: served,
            channels: Vec::new(),
            closed_projects: Vec::new(),
            views: Vec::new(),
            agents: Vec::new(),
            project_order: vec![PathBuf::from("/window/.git")],
            browser_agents: Vec::new(),
        };
        write_frame(
            &mut server_stream,
            &model_envelope(listed.request_id, peer_proof, model),
        )
        .unwrap();
    });
    let mut client = ControlClient::from_stream(client_stream).unwrap();
    let output = project_output(&mut client, ProjectCommand::List.resolved().unwrap()).unwrap();
    server.join().unwrap();
    assert_eq!(output.command, "project.list");
    assert_eq!(
        output.human, "PROJECT  NAME\n/window  window\n/alpha   alpha\n/shell   shell",
        "the arranged project, then the rest by path, whoever opened them"
    );
    assert_eq!(
        output.data["projects"],
        json!([window_opened, newest, cli_opened])
    );
}

/// Closing a project deletes every channel in it, in every window, and the
/// shell it was asked from has no sidebar to see them in. So a project that
/// still holds channels is refused until `--yes`, the refusal names them,
/// and no edit is sent - the daemon never hears about a close the user did
/// not confirm.
#[test]
fn project_close_refuses_to_take_channels_with_it_unconfirmed() {
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let peer_proof = proof("session", "boot", "incarnation");
    let repository = PathBuf::from("/repo/.git");
    let doomed = ChannelId::new();
    let served = model_with_channels(&repository, &[(doomed, "review", 3)]);
    let server = thread::spawn(move || {
        let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        write_frame(
            &mut server_stream,
            &connected_envelope(1, peer_proof.clone(), peer_proof.clone()),
        )
        .unwrap();
        let read: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        assert_eq!(read.request, ClientRequest::ReadWorkspaceModel);
        write_frame(
            &mut server_stream,
            &model_envelope(read.request_id, peer_proof.clone(), served),
        )
        .unwrap();
        answer_nothing_running(&mut server_stream, &peer_proof);
        // Nothing else may arrive: the client drops the connection without
        // ever sending an edit.
        read_frame::<ClientEnvelope>(&mut server_stream).unwrap()
    });
    let mut client = ControlClient::from_stream(client_stream).unwrap();
    let Err(error) = project_output(
        &mut client,
        ResolvedProject::Close {
            repository,
            confirmed: false,
        },
    ) else {
        panic!("an unconfirmed close of a project with channels is refused");
    };
    drop(client);
    assert_eq!(
        server.join().unwrap(),
        None,
        "a refused close sends the daemon no edit at all"
    );
    assert_eq!(error.kind, "confirmation");
    assert!(
        error.message.starts_with("closing `/repo` "),
        "the project is named by its folder, not its .git: {}",
        error.message
    );
    assert!(
        error.message.contains(&doomed.to_string()),
        "the refusal names the channels rather than counting them: {}",
        error.message
    );
    assert_eq!(error.details.unwrap()["channels"][0]["title"], "review");
}

/// Confirmed, the close reports exactly what it removed: the project and
/// every channel that went with it, in the spellings `project list` and
/// `channel list` print. The registry's answer cannot say - the cascade has
/// already taken them - so the report is read first.
#[test]
fn a_confirmed_project_close_reports_the_channels_it_took() {
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let peer_proof = proof("session", "boot", "incarnation");
    let repository = PathBuf::from("/repo/.git");
    let older = ChannelId::new();
    let newer = ChannelId::new();
    let served = model_with_channels(&repository, &[(older, "older", 1), (newer, "newer", 5)]);
    let closed = repository.clone();
    let server = thread::spawn(move || {
        let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        write_frame(
            &mut server_stream,
            &connected_envelope(1, peer_proof.clone(), peer_proof.clone()),
        )
        .unwrap();
        let read: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        write_frame(
            &mut server_stream,
            &model_envelope(read.request_id, peer_proof.clone(), served),
        )
        .unwrap();
        answer_nothing_running(&mut server_stream, &peer_proof);
        let edit: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        assert_eq!(
            edit.request,
            ClientRequest::EditWorkspaceModel {
                edit: ModelEdit::CloseConfirmedProject {
                    repository: closed.clone(),
                    channels: [older, newer].into(),
                },
            },
            "the close carries exactly the channels it will report"
        );
        // What the registry is left with: the project and its channels are
        // gone together, through the store's own cascade.
        write_frame(
            &mut server_stream,
            &model_envelope(
                edit.request_id,
                peer_proof,
                WorkspaceModel {
                    project_order: Vec::new(),
                    browser_agents: Vec::new(),
                    navigation_orders: Vec::new(),
                    identity: uuid::Uuid::new_v4(),
                    sequence: 9,
                    projects: Vec::new(),
                    channels: Vec::new(),
                    closed_projects: Vec::new(),
                    views: Vec::new(),
                    agents: Vec::new(),
                },
            ),
        )
        .unwrap();
    });
    let mut client = ControlClient::from_stream(client_stream).unwrap();
    let output = project_output(
        &mut client,
        ResolvedProject::Close {
            repository: repository.clone(),
            confirmed: true,
        },
    )
    .unwrap();
    server.join().unwrap();
    assert_eq!(output.command, "project.close");
    assert_eq!(output.data["closed"], json!(true));
    assert_eq!(
        output.human,
        format!("/repo\trepo\n{newer}\t/repo\tnewer\n{older}\t/repo\tolder"),
        "the project's line, then every channel it took, newest first"
    );
    let channels = output.data["channels"].as_array().unwrap();
    assert_eq!(
        channels
            .iter()
            .map(|channel| channel["id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>(),
        vec![newer.to_string(), older.to_string()],
        "and names them under the field name `channel list` uses"
    );
}

/// Another window can create a channel between the read `project close`
/// confirms and the close itself. The daemon refuses a close whose channels
/// changed; the CLI reads the project again, then either refuses and names
/// the new channel, or with `--yes` closes again and reports it.
#[test]
fn a_channel_created_during_project_close_is_never_taken_unreported() {
    for confirmed in [false, true] {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let peer_proof = proof("session", "boot", "incarnation");
        let repository = PathBuf::from("/repo/.git");
        let late = ChannelId::new();
        let empty = model_with_channels(&repository, &[]);
        let raced = model_with_channels(&repository, &[(late, "late", 2)]);
        let closed = repository.clone();
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(1, peer_proof.clone(), peer_proof.clone()),
            )
            .unwrap();
            let read: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(read.request, ClientRequest::ReadWorkspaceModel);
            write_frame(
                &mut server_stream,
                &model_envelope(read.request_id, peer_proof.clone(), empty.clone()),
            )
            .unwrap();
            let edit: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(
                edit.request,
                ClientRequest::EditWorkspaceModel {
                    edit: ModelEdit::CloseConfirmedProject {
                        repository: closed.clone(),
                        channels: Default::default(),
                    },
                },
                "an empty project is closed only while it is still empty"
            );
            // The window's channel landed first, so the registry refuses.
            write_frame(
                &mut server_stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(edit.request_id),
                    proof: peer_proof.clone(),
                    message: ServerMessage::Error(cagents::terminal_ipc::ProtocolError::new(
                        ProtocolErrorCode::ViewConflict,
                        "The project's channels changed since they were confirmed",
                        true,
                    )),
                },
            )
            .unwrap();
            let read: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(read.request, ClientRequest::ReadWorkspaceModel);
            write_frame(
                &mut server_stream,
                &model_envelope(read.request_id, peer_proof.clone(), raced),
            )
            .unwrap();
            answer_nothing_running(&mut server_stream, &peer_proof);
            if confirmed {
                let edit: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                assert_eq!(
                    edit.request,
                    ClientRequest::EditWorkspaceModel {
                        edit: ModelEdit::CloseConfirmedProject {
                            repository: closed,
                            channels: [late].into(),
                        },
                    },
                );
                write_frame(
                    &mut server_stream,
                    &model_envelope(edit.request_id, peer_proof, WorkspaceModel::default()),
                )
                .unwrap();
            }
            read_frame::<ClientEnvelope>(&mut server_stream).unwrap()
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        let result = project_output(
            &mut client,
            ResolvedProject::Close {
                repository: repository.clone(),
                confirmed,
            },
        );
        drop(client);
        assert_eq!(server.join().unwrap(), None, "nothing else is sent");
        if confirmed {
            let output = result.unwrap();
            assert_eq!(
                output.human,
                format!("/repo\trepo\n{late}\t/repo\tlate"),
                "the report names the channel the close actually took"
            );
        } else {
            let Err(error) = result else {
                panic!("a channel nobody confirmed is not closed");
            };
            assert_eq!(error.kind, "confirmation");
            assert!(
                error.message.contains(&late.to_string()),
                "{}",
                error.message
            );
        }
    }
}

/// A project whose channels keep changing is not chased forever: after the
/// third refused close the command fails, having closed nothing.
#[test]
fn a_project_close_gives_up_while_its_channels_keep_changing() {
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let peer_proof = proof("session", "boot", "incarnation");
    let repository = PathBuf::from("/repo/.git");
    let empty = model_with_channels(&repository, &[]);
    let server = thread::spawn(move || {
        let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        write_frame(
            &mut server_stream,
            &connected_envelope(1, peer_proof.clone(), peer_proof.clone()),
        )
        .unwrap();
        for _ in 0..3 {
            let read: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(read.request, ClientRequest::ReadWorkspaceModel);
            write_frame(
                &mut server_stream,
                &model_envelope(read.request_id, peer_proof.clone(), empty.clone()),
            )
            .unwrap();
            let edit: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert!(matches!(
                edit.request,
                ClientRequest::EditWorkspaceModel {
                    edit: ModelEdit::CloseConfirmedProject { .. }
                }
            ));
            write_frame(
                &mut server_stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(edit.request_id),
                    proof: peer_proof.clone(),
                    message: ServerMessage::Error(cagents::terminal_ipc::ProtocolError::new(
                        ProtocolErrorCode::ViewConflict,
                        "The project's channels changed since they were confirmed",
                        true,
                    )),
                },
            )
            .unwrap();
        }
        read_frame::<ClientEnvelope>(&mut server_stream).unwrap()
    });
    let mut client = ControlClient::from_stream(client_stream).unwrap();
    let result = project_output(
        &mut client,
        ResolvedProject::Close {
            repository,
            confirmed: true,
        },
    );
    drop(client);
    assert_eq!(server.join().unwrap(), None, "three attempts, then none");
    let Err(error) = result else {
        panic!("a close that never held is not reported as done");
    };
    assert_eq!(
        error.details.unwrap(),
        json!({"code": ProtocolErrorCode::ViewConflict, "retryable": true})
    );
}

/// A project whose checkout was removed is still closed, and its channels
/// still listed, by the key `project list` printed for it, or by the
/// checkout directory that held its `.git`. Nothing on disk has to exist.
#[test]
fn a_removed_checkout_is_named_by_its_registered_key() {
    let directory = tempfile::tempdir().unwrap();
    let checkout = directory.path().canonicalize().unwrap().join("removed");
    let repository = checkout.join(".git");
    let folder = directory
        .path()
        .canonicalize()
        .unwrap()
        .join("removed-folder");
    let mut model = model_with_channels(&repository, &[]);
    model.projects.push(ModelProject {
        kind: cagents::model::ProjectKind::Folder,
        repository: folder.clone(),
        name: "removed-folder".into(),
        ordinal: 2,
    });
    for (named, expected) in [
        (repository.clone(), &repository),
        // `project list` output pasted with a trailing slash still names
        // the row, and the registry's own spelling is what is sent.
        (
            PathBuf::from(format!("{}/", repository.display())),
            &repository,
        ),
        (checkout.clone(), &repository),
        (checkout.join("../removed"), &repository),
        (folder.clone(), &folder),
    ] {
        let ResolvedProject::Close { repository, .. } = (ProjectCommand::Close {
            path: Some(named.clone()),
            yes: false,
        })
        .resolved_with_model(Some(&model))
        .unwrap_or_else(|error| panic!("{}: {}", named.display(), error.message)) else {
            panic!("expected a resolved close");
        };
        assert_eq!(&repository, expected, "{}", named.display());
        assert_eq!(repository.as_os_str(), expected.as_os_str());
        let ResolvedChannel::List {
            repository: Some(repository),
            ..
        } = (ChannelCommand::List {
            repository: Some(named.clone()),
            limit: None,
        })
        .resolved_with_model(Some(&model))
        .unwrap()
        else {
            panic!("expected a filtered channel list");
        };
        assert_eq!(&repository, expected);
    }
    // A path the registry does not hold is still discovered, and a missing
    // one is still refused as one.
    let Err(error) = (ProjectCommand::Close {
        path: Some(directory.path().join("never-registered")),
        yes: true,
    })
    .resolved_with_model(Some(&model)) else {
        panic!("an unknown missing path names no project");
    };
    assert_eq!(error.kind, "repository");
}

#[test]
fn project_close_resolves_a_stored_alias_before_its_symlink_target() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let stored = root.join("old");
    let target = root.join("other");
    std::fs::create_dir(&target).unwrap();
    std::os::unix::fs::symlink(&target, &stored).unwrap();
    let mut model = model_with_channels(&stored, &[]);
    model
        .projects
        .extend(model_with_channels(&target, &[]).projects);

    for (path, was_closed) in [(&stored, false), (&target, false), (&stored, true)] {
        if was_closed {
            model
                .projects
                .retain(|project| project.repository != stored);
            model.closed_projects.push(stored.clone());
        }
        let ResolvedProject::Close { repository, .. } = (ProjectCommand::Close {
            path: Some(path.clone()),
            yes: true,
        })
        .resolved_with_model(Some(&model))
        .unwrap() else {
            panic!("expected a resolved close");
        };
        assert_eq!(repository.as_os_str(), path.as_os_str());
    }
}

#[test]
fn project_close_and_channel_list_can_name_a_missing_linked_checkout() {
    let (Some(left_checkout), Some(right_checkout)) = (git_checkout(), git_checkout()) else {
        return;
    };
    let left = left_checkout.path().canonicalize().unwrap();
    let right = right_checkout.path().canonicalize().unwrap();
    let mut model = WorkspaceModel::default();
    for repository in [&left, &right] {
        git(repository, &["commit", "--allow-empty", "-m", "initial"]);
        let linked = repository.join("removed");
        git(
            repository,
            &["worktree", "add", "--detach", linked.to_str().unwrap()],
        );
        std::fs::remove_dir_all(&linked).unwrap();
        model.projects.push(ModelProject {
            repository: repository.join(".git"),
            kind: cagents::model::ProjectKind::Git,
            name: "Repository".into(),
            ordinal: 1,
        });
    }
    let child = right.join("child");
    std::fs::create_dir(&child).unwrap();
    std::os::unix::fs::symlink(child, left.join("link")).unwrap();
    let named = left.join("link/../removed");
    let key = right.join(".git");

    let ResolvedProject::Close { repository, .. } = (ProjectCommand::Close {
        path: Some(named.clone()),
        yes: true,
    })
    .resolved_with_model(Some(&model))
    .unwrap() else {
        panic!("expected a resolved close");
    };
    assert_eq!(repository, key);
    let ResolvedChannel::List { repository, .. } = (ChannelCommand::List {
        repository: Some(named.clone()),
        limit: None,
    })
    .resolved_with_model(Some(&model))
    .unwrap() else {
        panic!("expected a filtered channel list");
    };
    assert_eq!(repository, Some(key));
    git(&right, &["worktree", "prune", "--expire", "now"]);
    assert!(resolve_registered_repository(Some(named), Some(&model)).is_err());
}

#[test]
fn channel_list_reports_invalid_filters_without_starting_a_daemon() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("file");
    std::fs::write(&file, "").unwrap();

    for path in [
        file.clone(),
        file.join(".git"),
        directory.path().join("missing"),
    ] {
        let error = execute_channel_with(
            ChannelCommand::List {
                repository: Some(path),
                limit: None,
            },
            |mutation, existing_only| {
                assert!(!mutation);
                assert!(existing_only);
                Err(AppError::new("daemon_not_running", "daemon absent"))
            },
        )
        .err()
        .unwrap();
        assert_eq!(error.kind, "repository");
    }
}

#[test]
fn channel_list_reads_stored_keys_after_a_checkout_becomes_a_file() {
    let directory = tempfile::tempdir().unwrap();
    let checkout = directory.path().canonicalize().unwrap().join("checkout");
    std::fs::write(&checkout, "").unwrap();

    for repository in [checkout.clone(), checkout.join(".git")] {
        let id = ChannelId::new();
        let model = model_with_channels(&repository, &[(id, "review", 1)]);
        let expected = json!(model.channels);
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let peer_proof = proof("session", "boot", "incarnation");
        let server = thread::spawn(move || {
            let hello: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(hello.request_id, peer_proof.clone(), peer_proof.clone()),
            )
            .unwrap();
            for _ in 0..2 {
                let read: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                assert_eq!(read.request, ClientRequest::ReadWorkspaceModel);
                write_frame(
                    &mut server_stream,
                    &model_envelope(read.request_id, peer_proof.clone(), model.clone()),
                )
                .unwrap();
            }
        });
        let output = execute_channel_with(
            ChannelCommand::List {
                repository: Some(repository),
                limit: None,
            },
            |mutation, existing_only| {
                assert!(!mutation);
                assert!(existing_only);
                ControlClient::from_stream(client_stream).map_err(protocol_error)
            },
        )
        .unwrap();
        server.join().unwrap();
        assert_eq!(output.data["channels"], expected);
    }
}

/// A `..` after a symbolic link in a path that exists climbs out of the
/// link's target, as the filesystem resolves it, so the registered project
/// the folded spelling would name is not the one closed.
#[test]
fn an_existing_path_through_a_link_names_the_project_it_resolves_to() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    std::fs::create_dir_all(root.join("real/target")).unwrap();
    std::fs::create_dir_all(root.join("real/sibling")).unwrap();
    std::os::unix::fs::symlink(root.join("real/target"), root.join("link")).unwrap();
    let mut model = model_with_channels(&root.join("unrelated/.git"), &[]);
    // `folded` is what `link/../sibling` would name if its `..` were
    // folded lexically; `resolved` is the directory it names.
    let folded = root.join("sibling");
    let resolved = root.join("real/sibling");
    for (ordinal, repository) in [(2, &folded), (3, &resolved)] {
        model.projects.push(ModelProject {
            kind: cagents::model::ProjectKind::Folder,
            repository: repository.clone(),
            name: "sibling".into(),
            ordinal,
        });
    }
    let named = root.join("link/../sibling");
    let ResolvedProject::Close { repository, .. } = (ProjectCommand::Close {
        path: Some(named.clone()),
        yes: false,
    })
    .resolved_with_model(Some(&model))
    .unwrap_or_else(|error| panic!("{}: {}", named.display(), error.message)) else {
        panic!("expected a resolved close");
    };
    assert_eq!(repository, resolved, "{}", named.display());
}

/// A registry holding one project and the channels named in it.
fn model_with_channels(repository: &Path, channels: &[(ChannelId, &str, u32)]) -> WorkspaceModel {
    WorkspaceModel {
        project_order: Vec::new(),
        browser_agents: Vec::new(),
        navigation_orders: Vec::new(),
        identity: uuid::Uuid::new_v4(),
        sequence: 8,
        projects: vec![ModelProject {
            kind: Default::default(),
            repository: repository.to_path_buf(),
            name: repository_display_name(repository, None),
            ordinal: 1,
        }],
        channels: channels
            .iter()
            .map(|(id, title, ordinal)| ModelChannel {
                title_source: Default::default(),
                id: *id,
                repository: repository.to_path_buf(),
                title: (*title).to_owned(),
                ordinal: *ordinal,
                checkout: None,
                internal: false,
                agent_title: None,
            })
            .collect(),
        closed_projects: Vec::new(),
        views: Vec::new(),
        agents: Vec::new(),
    }
}

/// A launch recipe carrying a credential in its environment.
fn credential_recipe(program: &str) -> cagents::model::LaunchRecipe {
    cagents::model::LaunchRecipe {
        program: program.into(),
        arguments: vec!["--model".into(), "haiku".into()],
        working_directory: "/repo".into(),
        environment: [("PROVIDER_TOKEN".into(), "ENVIRONMENT_SECRET_VALUE".into())].into(),
        unset_environment: ["CLAUDE_CONFIG_DIR".into()].into(),
    }
}

/// An open agent whose chat, its terminal and its console each carry a
/// recipe with a credential, as the daemon's replies hold them.
pub(super) fn agent_with_credentials() -> cagents::agent_execution::Agent {
    use cagents::model::{TerminalContinuity, TerminalId, TerminalSession};
    let terminal = |program: &str| TerminalSession {
        id: TerminalId::new(),
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        launch: credential_recipe(program),
        transcript_path: None,
        resume_hint: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe: credential_recipe(program),
            last_exit: None,
        },
    };
    let mut agent =
        cagents::agent_execution::Agent::fixture_placed_in(cagents::model::ChannelId::new());
    agent.session = Some(cagents::agent_execution::HostedSession::Chat(
        cagents::chat::Session {
            id: TerminalId::new(),
            launch: cagents::chat::Launch {
                provider: cagents::agent::Provider::Claude,
                recipe: credential_recipe("claude"),
                session_id: None,
                draft_model: None,
            },
            proof: None,
            terminal: Some(Box::new(terminal("claude"))),
            owned_codex_listener: None,
            native_continuity: Default::default(),
        },
    ));
    agent.console = Some(terminal("cagents"));
    agent
}

#[test]
fn json_output_names_no_launch_environment_values() {
    let agent = agent_with_credentials();
    let mut data = serde_json::json!({
        "agent": agent,
        "agents": [{"agent": agent, "state": "Running"}],
    });
    assert!(data.to_string().contains("ENVIRONMENT_SECRET_VALUE"));
    super::withhold_launch_environments(&mut data);
    let printed = data.to_string();
    assert!(!printed.contains("ENVIRONMENT_SECRET_VALUE"), "{printed}");
    assert!(!printed.contains("\"environment\""), "{printed}");
    // Everything else about each launch is still stated.
    assert!(printed.contains("CLAUDE_CONFIG_DIR"), "{printed}");
    let chat = &data["agent"]["session"]["Chat"];
    assert_eq!(chat["launch"]["recipe"]["program"], "claude");
    assert_eq!(chat["terminal"]["launch"]["arguments"][1], "haiku");
    assert_eq!(
        data["agents"][0]["agent"]["console"]["launch"]["program"],
        "cagents"
    );
}

/// The filter recognizes a recipe by the fields `LaunchRecipe`
/// serializes, so a renamed field must be renamed there too.
#[test]
fn launch_recipe_fields_identify_a_serialized_recipe() {
    let recipe = serde_json::to_value(credential_recipe("claude")).unwrap();
    let mut fields = recipe.as_object().unwrap().keys().collect::<Vec<_>>();
    fields.retain(|field| *field != "unset_environment");
    fields.sort_unstable();
    let mut expected = super::LAUNCH_RECIPE_FIELDS.to_vec();
    expected.sort_unstable();
    assert_eq!(fields, expected.iter().collect::<Vec<_>>());
}

/// The JSON of the definition the help of `cagents COMMAND` shows.
pub(super) fn definition_in_help(command: &[&str]) -> String {
    use clap::Parser;
    let arguments = ["cagents"].iter().chain(command).chain(&["--help"]);
    let Err(help) = Cli::try_parse_from(arguments) else {
        panic!("--help prints the help");
    };
    let help = help.to_string();
    let (_, from) = help.split_once("\n{\n").expect("a definition");
    let (fields, _) = from.split_once("\n}\n").expect("its end");
    format!("{{\n{fields}\n}}")
}

#[test]
fn a_definition_takes_the_names_listings_print() {
    use cagents::automations::{Definition, builtin};
    use serde_json::{Value, json};
    let saved = builtin::default(
        builtin::PERMISSION_REVIEWER,
        cagents::agent_execution::Target {
            repository: "/repo".into(),
            directory: "/repo".into(),
            placement: None,
        },
    )
    .unwrap();
    let mut written = serde_json::to_value(&saved).unwrap();
    assert_eq!(written["agent"]["provider"], "Codex");
    written["agent"]["provider"] = json!("codex");
    written["agent"]["surface"] = json!("chat");
    let read = |written: &Value| {
        super::parse_definition::<Definition>(&serde_json::to_vec(written).unwrap(), |_| {})
    };
    assert_eq!(read(&written).unwrap(), saved);
    for name in ["agy", "antigravity", "Antigravity"] {
        written["agent"]["provider"] = json!(name);
        assert_eq!(
            read(&written).unwrap().agent.provider,
            cagents::agent::Provider::Antigravity
        );
    }
    written["agent"]["provider"] = json!("codexx");
    assert!(read(&written).is_err());
}

/// A channel goes by the title or the start of the ID `channel list` prints,
/// and by a whole ID without anything being looked up.
#[test]
fn a_channel_is_named_by_its_title_or_the_start_of_its_id() {
    let repository = PathBuf::from("/repo/.git");
    let id = |text: &str| text.parse::<ChannelId>().unwrap();
    let review = id("aaaa1111-0000-4000-8000-000000000001");
    let build = id("aaaa2222-0000-4000-8000-000000000002");
    let twin = id("bbbb3333-0000-4000-8000-000000000003");
    // A title that could also start another channel's ID.
    let face = id("cccc4444-0000-4000-8000-000000000004");
    let mut model = model_with_channels(
        &repository,
        &[
            (review, "Review", 1),
            (build, "Build", 2),
            (twin, "build ", 3),
            (face, "bbbb", 4),
        ],
    );
    let named = |model: &WorkspaceModel, text: &str| {
        channels::channel_in(Some(model), text.parse::<Handle<ChannelId>>().unwrap())
    };
    assert_eq!(named(&model, "review").unwrap(), review);
    assert_eq!(named(&model, "aaaa1").unwrap(), review);
    assert_eq!(named(&model, "AAAA2222").unwrap(), build);
    assert_eq!(named(&model, "bbbb").unwrap(), face, "a title goes first");
    assert_eq!(named(&model, "bbbb3").unwrap(), twin);
    for (text, kind) in [
        ("Build", "ambiguous"),
        ("aaaa", "ambiguous"),
        ("aaa", "not_found"),
        ("Rev", "not_found"),
        ("", "not_found"),
    ] {
        let error = named(&model, text).unwrap_err();
        assert_eq!(error.kind, kind, "{text}: {}", error.message);
    }
    let error = named(&model, "build").unwrap_err().message;
    assert!(error.contains(&build.to_string()) && error.contains(&twin.to_string()));
    assert!(
        error.contains("in /repo") && !error.contains("/repo/.git"),
        "{error}"
    );
    // Listings leave an automation's channel out, so its title names nothing.
    model.channels[0].internal = true;
    assert_eq!(named(&model, "review").unwrap_err().kind, "not_found");
    assert_eq!(named(&model, "aaaa1").unwrap(), review);
    let unknown = ChannelId::new();
    assert_eq!(
        channels::channel_in(None, Handle::Id(unknown)).unwrap(),
        unknown
    );
}

/// A channel verb reads the model only for what it has to look up there.
#[test]
fn a_channel_verb_resolves_every_channel_it_names() {
    let repository = PathBuf::from("/repo/.git");
    let (one, two) = (ChannelId::new(), ChannelId::new());
    let model = model_with_channels(&repository, &[(one, "one", 1), (two, "two", 2)]);
    let parse = |arguments: &[&str]| {
        let cli = Cli::try_parse_from(["cagents", "channel"].iter().chain(arguments)).unwrap();
        let TopCommand::Channel { command } = cli.command else {
            panic!("expected a channel command");
        };
        command
    };
    let close = parse(&["close", "one"]);
    assert!(channel_command_names_one(&close));
    assert!(matches!(
        close.resolved_with_model(Some(&model)).unwrap(),
        ResolvedChannel::Close { channel_id, .. } if channel_id == one
    ));
    assert!(!channel_command_names_one(&parse(&[
        "close",
        &one.to_string()
    ])));
    let order = parse(&["order", "--channel", "two", "--before", "one"]);
    assert!(channel_command_names_one(&order));
    use cagents::workspace_model::arrange::Place;
    assert!(matches!(
        order.resolved_with_model(Some(&model)).unwrap(),
        ResolvedChannel::Order { channel: Some(channel), place: Place::Before(anchor) }
            if channel == two && anchor == one
    ));
    let moved = parse(&["move", "--to", "two"]);
    assert!(channel_command_names_one(&moved));
    assert!(matches!(
        moved.resolved_with_model(Some(&model)).unwrap(),
        ResolvedChannel::Move {
            target: None,
            to: cagents::workspace_model::PaneDestination::Channel(channel),
        } if channel == two
    ));
}

#[test]
fn terminal_write_types_its_text_and_presses_enter_where_asked() {
    use clap::Parser as _;
    let typed = |argv: &[&str]| {
        let id = cagents::model::TerminalId::new().to_string();
        let argv = ["cagents", "terminal", "write", &id]
            .into_iter()
            .chain(argv.iter().copied());
        let super::TopCommand::Terminal {
            command:
                super::TerminalCommand::Write {
                    text, file, enter, ..
                },
        } = super::Cli::try_parse_from(argv).unwrap().command
        else {
            panic!("terminal write");
        };
        String::from_utf8(super::terminal_input(text, file, enter).unwrap()).unwrap()
    };
    assert_eq!(typed(&["npm test"]), "npm test");
    assert_eq!(typed(&["npm test", "--enter"]), "npm test\r");
    assert_eq!(typed(&["--enter", "--", "-y"]), "-y\r");
    assert_eq!(typed(&["--", "--newline"]), "--newline");
    assert_eq!(typed(&["--enter"]), "\r");
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), "one\ntwo\n").unwrap();
    let path = file.path().to_str().unwrap();
    assert_eq!(typed(&["--file", path]), "one\ntwo\n");
    assert_eq!(typed(&["--file", path, "--enter"]), "one\ntwo\r");
    std::fs::write(file.path(), "one\r\n").unwrap();
    assert_eq!(typed(&["--file", path, "--enter"]), "one\r");
    std::fs::write(file.path(), "--leading-dash\n").unwrap();
    assert_eq!(typed(&["--file", path]), "--leading-dash\n");

    let id = cagents::model::TerminalId::new().to_string();
    for refused in [&[][..], &["--newline"], &["--enter", "-y"], &["-z"]] {
        assert!(
            super::Cli::try_parse_from(
                ["cagents", "terminal", "write", &id]
                    .into_iter()
                    .chain(refused.iter().copied()),
            )
            .is_err(),
            "{refused:?}"
        );
    }
}

#[test]
fn opening_cagents_waits_for_a_closed_window_as_long_as_the_person_knows_why() {
    use std::cell::Cell;
    let long_ago = || PredecessorWait {
        since: Instant::now() - UI_PREDECESSOR_EXIT_TIMEOUT,
        told: None,
    };
    let polls = |count: u32| {
        let left = Cell::new(count);
        move || left.replace(left.get().saturating_sub(1)) > 0
    };

    // Someone who sees why waits past the usual exit, and is told once.
    let told = Cell::new(0);
    let mut wait = long_ago();
    let exit = wait.wait(
        || Ok(false),
        polls(2),
        || {
            told.set(told.get() + 1);
            true
        },
    );
    assert_eq!(exit.unwrap(), PredecessorExit::Released);
    assert_eq!(told.get(), 1);
    // A start then refused with nothing left to wait for is not repeated.
    let exit = wait.wait(|| Ok(false), polls(0), || panic!("told of no wait"));
    assert_eq!(exit.unwrap(), PredecessorExit::TimedOut);

    // A program, which sees nothing, gets its answer after the usual exit.
    let exit = long_ago().wait(|| Ok(false), || true, || false);
    assert_eq!(exit.unwrap(), PredecessorExit::TimedOut);

    // A quick exit needs no word, and a window opened meanwhile is raised.
    let exit = PredecessorWait::new().wait(|| Ok(false), polls(0), || panic!("told at once"));
    assert_eq!(exit.unwrap(), PredecessorExit::Released);
    let exit = PredecessorWait::new().wait(|| Ok(true), || true, || panic!("told at once"));
    assert_eq!(exit.unwrap(), PredecessorExit::Raised);
}

#[test]
fn arguments_want_json_stops_at_double_dash() {
    let wants = |argv: &[&str]| {
        let arguments = argv.iter().map(OsString::from).collect::<Vec<_>>();
        arguments_want_json(&arguments)
    };
    assert!(wants(&["cagents", "--json", "send", "id", "hi"]));
    assert!(wants(&["cagents", "send", "id", "--json"]));
    assert!(wants(&["cagents", "ls", "--fields", "id,state"]));
    assert!(wants(&["cagents", "ls", "--fields=id,state"]));
    assert!(wants(&["cagents", "--json", "send", "id", "--", "hello"]));
    assert!(!wants(&["cagents", "send", "id", "--", "--json"]));
    assert!(!wants(&["cagents", "send", "id", "--", "--fields", "id"]));
    assert!(!wants(&["cagents", "send", "id", "--", "--fields=id"]));
    assert!(!wants(&["--json"]));
    assert!(!wants(&[]));
}

#[test]
fn diagnostics_accepts_explicit_local_device_and_refuses_remotes() {
    const CHILD: &str = "CAGENTS_TEST_DIAGNOSTICS_DEVICE";
    let name = thread::current().name().unwrap().to_owned();
    if std::env::var(CHILD).as_deref() != Ok(name.as_str()) {
        let root = tempfile::tempdir().unwrap();
        for leaf in ["home", "runtime", "config", "data", "cache", "state"] {
            std::fs::create_dir(root.path().join(leaf)).unwrap();
        }
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--nocapture", "--test-threads=1"])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", root.path().join("home"))
            .env("XDG_RUNTIME_DIR", root.path().join("runtime"))
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_DATA_HOME", root.path().join("data"))
            .env("XDG_CACHE_HOME", root.path().join("cache"))
            .env("XDG_STATE_HOME", root.path().join("state"))
            .env(CHILD, &name)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stdout}\n{stderr}");
        // The harness leaves its `test NAME ... ` on the first one's line.
        let successes = stdout
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(&line[line.find('{')?..]).ok())
            .collect::<Vec<_>>();
        assert_eq!(successes.len(), 2, "{stdout}");
        assert!(
            successes
                .iter()
                .all(|value| value["ok"] == true && value["command"] == "diagnostics"),
            "{successes:?}"
        );
        let errors = stderr
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .collect::<Vec<_>>();
        assert_eq!(errors.len(), 1, "{stderr}");
        assert_eq!(errors[0]["error"]["kind"], "diagnostics_local_only");
        assert!(
            errors[0]["error"]["message"]
                .as_str()
                .unwrap()
                .contains("local"),
            "{}",
            errors[0]
        );
        return;
    }
    assert_eq!(
        run_from_with_staged_lookup(["cagents", "--json", "diagnostics"], |_, _| panic!(
            "diagnostics routed"
        )),
        ExitCode::SUCCESS
    );
    assert_eq!(
        run_from_with_staged_lookup(
            ["cagents", "--json", "--device", "local", "diagnostics"],
            |_, _| panic!("diagnostics routed"),
        ),
        ExitCode::SUCCESS
    );
    assert_eq!(
        run_from_with_staged_lookup(
            ["cagents", "--json", "--device", "other", "diagnostics"],
            |_, _| panic!("diagnostics routed"),
        ),
        ExitCode::FAILURE
    );
}

#[test]
fn a_window_is_told_that_this_computer_was_chosen() {
    let options = |device, local_chosen| {
        let arguments: Vec<String> = window_device_arguments(device, local_chosen)
            .into_iter()
            .map(str::to_owned)
            .collect();
        let options = instance::ui_options::parse(&arguments).unwrap().unwrap();
        (
            options.device.map(str::to_owned),
            options.device_window_scoped,
        )
    };
    assert_eq!(options(None, true), (Some("local".to_owned()), false));
    // Nobody named a computer, so the window may say why it opened here.
    assert_eq!(options(None, false), (None, false));
    let device = (Some("build-host".to_owned()), true);
    assert_eq!(options(Some("build-host"), false), device);
    assert_eq!(options(Some("build-host"), true), device);
}
