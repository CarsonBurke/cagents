#[cfg(target_os = "macos")]
#[test]
fn only_the_selected_owned_install_uses_the_stable_launch_bundle() {
    let directory = tempfile::tempdir().unwrap();
    let prefix = directory.path().canonicalize().unwrap();
    fs::write(
        prefix.join(".cagents-install-root"),
        "cagents install root\n",
    )
    .unwrap();
    for version in ["1.2.3", "1.2.4"] {
        let bin = prefix.join("versions").join(version).join("bin");
        fs::create_dir_all(&bin).unwrap();
        for binary in ["cagents", "cagentsd", "cagents-ui"] {
            fs::write(bin.join(binary), "fixture").unwrap();
        }
        super::installed::write_dictation_fixture(&bin);
    }
    std::os::unix::fs::symlink("versions/1.2.3", prefix.join("current")).unwrap();
    let selected = prefix.join("versions/1.2.3/bin/cagents-ui");
    let staged = prefix.join("versions/1.2.4/bin/cagents-ui");
    let cli = prefix.join("versions/1.2.3/bin/cagents");
    assert!(stable_ui_bundle(&selected, &cli).unwrap().is_none());

    let bundle = prefix.join("Cagents.app");
    let launcher = bundle.join("Contents/MacOS/Cagents");
    fs::create_dir_all(launcher.parent().unwrap()).unwrap();
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .open(&launcher)
        .unwrap();
    assert_eq!(stable_ui_bundle(&selected, &cli).unwrap(), Some(bundle));
    assert!(stable_ui_bundle(&staged, &cli).unwrap().is_none());
    assert!(stable_ui_bundle(&selected, &staged).unwrap().is_none());

    // A staged owner can exec a different UI. Keep the direct path whose
    // stdout handshake can follow that existing transition.
    let owner = prefix.join("versions/1.2.3/.deferred-owner.json");
    fs::write(&owner, "existing owner marker").unwrap();
    assert!(stable_ui_bundle(&selected, &cli).unwrap().is_none());
    fs::remove_file(owner).unwrap();

    fs::remove_file(&launcher).unwrap();
    std::os::unix::fs::symlink(&selected, launcher).unwrap();
    assert!(stable_ui_bundle(&selected, &cli).unwrap().is_none());
}

#[test]
fn only_macos_requires_the_installer_for_local_package_switches() {
    assert_eq!(
        installer_updates_only(None).is_err(),
        cfg!(target_os = "macos")
    );
    // Each command ends the text, so copying it takes nothing else.
    assert!(installer_updates(Some("0.2.5")).ends_with(
        "\n\ncurl -fsSL https://github.com/CarsonBurke/cagents/releases/download/v0.2.5/install-macos.sh | sh -s -- --version 0.2.5"
    ));
    assert!(installer_updates(None).ends_with(
        "\n\ncurl -fsSL https://github.com/CarsonBurke/cagents/releases/latest/download/install-macos.sh | sh"
    ));
}

#[test]
fn a_drain_names_each_conversation_as_its_turn_finishes() {
    use crate::model::TerminalId;
    let [lead, review, build] = [(); 3].map(|()| TerminalId::new());
    let named = |items: &[(TerminalId, &str)]| {
        items
            .iter()
            .map(|(id, name)| impact::Waiting {
                id: *id,
                name: (*name).to_owned(),
                terminal: false,
            })
            .collect::<Vec<_>>()
    };
    let all = named(&[(lead, "lead"), (review, "review"), (build, "build")]);
    let started = idle_wait_progress(None, &all).unwrap();
    assert!(started.starts_with(
        "The update installs once these chats finish their current turn:\n  lead\n  review\n  build\n"
    ));
    assert!(started.contains("Ctrl-C cancels the update"));
    // An unchanged list says nothing more.
    assert_eq!(idle_wait_progress(Some(&all), &all), None);
    let two = named(&[(lead, "lead"), (build, "build")]);
    assert_eq!(
        idle_wait_progress(Some(&all), &two).unwrap(),
        "review finished.\n2 chats still finishing: lead, build.\n"
    );
    let one = named(&[(lead, "lead")]);
    assert_eq!(
        idle_wait_progress(Some(&two), &one).unwrap(),
        "build finished.\n1 chat still finishing: lead.\n"
    );
    let joined = named(&[(lead, "lead"), (review, "review")]);
    assert_eq!(
        idle_wait_progress(Some(&one), &joined).unwrap(),
        "Also waiting for:\n  review\n2 chats still finishing: lead, review.\n"
    );
    assert_eq!(
        idle_wait_progress(Some(&one), &[]).unwrap(),
        "lead finished.\n"
    );
}

#[test]
fn a_drain_says_a_terminal_waits_for_its_input_rather_than_a_turn() {
    use crate::model::TerminalId;
    let item = |name: &str, terminal| impact::Waiting {
        id: TerminalId::new(),
        name: name.into(),
        terminal,
    };
    let shell = item("zsh", true);
    let lead = item("lead", false);
    assert_eq!(
        idle_wait_progress(None, std::slice::from_ref(&shell)).unwrap(),
        "The update installs once input sent to this terminal reaches its program:\n  zsh\nCtrl-C cancels the update.\n"
    );
    let both = vec![lead.clone(), shell.clone()];
    assert_eq!(
        idle_wait_progress(None, &both).unwrap(),
        "The update installs once these chats finish their current turn:\n  lead\nNew messages to them wait and are sent after the update.\nIt also waits until input sent to this terminal reaches its program:\n  zsh\nCtrl-C cancels the update; nothing has been interrupted.\n"
    );
    assert_eq!(
        idle_wait_progress(Some(&both), std::slice::from_ref(&lead)).unwrap(),
        "zsh's program has read its input.\n1 chat still finishing: lead.\n"
    );
}

#[test]
fn only_an_update_that_kept_the_daemon_puts_the_previous_build_back() {
    // A daemon kept by earlier updates still runs from its own version.
    let kept = Some(Path::new("/install/versions/0.9.0/bin/cagentsd"));
    let started = Some(Path::new("/install/versions/1.0.1/bin/cagentsd"));
    let slots = ["primary".to_owned()];
    assert!(restores_previous_build(true, false, &slots, kept, kept));
    // The installer started a daemon of the new build: the previous
    // application may not speak to it, and it may have moved the store on.
    assert!(!restores_previous_build(true, false, &slots, kept, started));
    assert!(!restores_previous_build(true, false, &slots, None, started));
    assert!(!restores_previous_build(true, false, &slots, None, None));
    assert!(!restores_previous_build(true, false, &slots, kept, None));
    assert!(!restores_previous_build(true, true, &slots, kept, kept));
    assert!(!restores_previous_build(false, false, &slots, kept, kept));
    // Windows that never closed are reopened by the guard itself.
    assert!(!restores_previous_build(true, false, &[], kept, kept));
}

#[test]
fn a_failed_preparation_gives_the_installers_own_reason() {
    let directory = tempfile::tempdir().unwrap();
    let log = directory.path().join("update.log");
    let earlier = "cagents-install: a reason from before\n";
    fs::write(&log, earlier).unwrap();
    let from = earlier.len() as u64;
    assert_eq!(installer_reason(&log, from), None);
    let full = "cagents 1.2.3 needs 900 MiB free in /home, which has 100 MiB; free some space, then try again";
    fs::write(
        &log,
        format!("{earlier}cagents-install: checking\ncagents-install: {full}\ntar: unrelated\n"),
    )
    .unwrap();
    assert_eq!(installer_reason(&log, from).as_deref(), Some(full));
    assert_eq!(installer_reason(&directory.path().join("missing"), 0), None);
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "self-update is Linux-only: it relies on memfd seals and /proc"
)]
fn recovery_installer_shell_requires_high_descriptor_support_before_shutdown() {
    preflight_recovery_shell(Path::new("/bin/bash")).unwrap();
    for shell in ["/bin/false", "/missing-cagents-recovery-shell"] {
        let error = preflight_recovery_shell(Path::new(shell)).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("background service and its panes are still running"));
        assert!(message.contains("nothing was changed in the installation"));
    }
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "self-update is Linux-only: it relies on memfd seals and /proc"
)]
fn replacement_requires_retained_candidate_support_before_shutdown() {
    let root = tempfile::tempdir().unwrap();
    let installer = root.path().join("install.sh");
    fs::write(
        &installer,
        b"#!/bin/sh\n[ \"$1\" = --supports-prepared-candidate ]\n",
    )
    .unwrap();
    preflight_candidate_preparation(&File::open(&installer).unwrap()).unwrap();
    fs::write(&installer, b"#!/bin/sh\nexit 2\n").unwrap();
    let error = preflight_candidate_preparation(&File::open(&installer).unwrap()).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("background service and its panes are still running")
    );
    assert!(error.to_string().contains("prepared-candidate support"));
}

#[test]
fn review_prompt_defaults_to_update_but_eof_cancels() {
    let mut output = Vec::new();
    assert!(matches!(
        read_review_choice(&mut &b"\n"[..], &mut output, false, false).unwrap(),
        OrdinaryChoice::Confirm
    ));
    assert_eq!(String::from_utf8(output).unwrap(), "Update now? [Y/n] ");
    let mut output = Vec::new();
    assert!(matches!(
        read_review_choice(&mut &b"i\n"[..], &mut output, true, false).unwrap(),
        OrdinaryChoice::InterruptNow
    ));
    assert_eq!(
        String::from_utf8(output).unwrap(),
        "Enter: update when they finish   i: interrupt them now   n: cancel\n"
    );
    assert!(matches!(
        read_review_choice(&mut &b""[..], &mut Vec::new(), false, false).unwrap(),
        OrdinaryChoice::Cancel
    ));
    assert!(matches!(
        read_review_choice(&mut &b"n\n"[..], &mut Vec::new(), true, false).unwrap(),
        OrdinaryChoice::Cancel
    ));
    assert!(matches!(
        read_review_choice(&mut &b"maybe\ny\n"[..], &mut Vec::new(), false, false).unwrap(),
        OrdinaryChoice::Confirm
    ));
}

#[test]
fn unattended_ordinary_review_cannot_approve_without_yes() {
    assert_eq!(
        ordinary_approval(false, false),
        Some(OrdinaryChoice::Cancel)
    );
    assert_eq!(
        ordinary_approval(true, false),
        Some(OrdinaryChoice::Confirm)
    );
    assert_eq!(ordinary_approval(false, true), None);
    assert_eq!(ordinary_approval(true, true), Some(OrdinaryChoice::Confirm));
}

#[test]
fn app_release_stop_instructions_select_the_same_release_without_staging() {
    let directory = tempfile::tempdir().unwrap();
    let release = release("9.8.7");
    let job = UpdateJob {
        id: uuid::Uuid::new_v4().to_string(),
        version: release.version.clone(),
        phase: UpdatePhase::AwaitingConfirmation,
        message: String::new(),
        log_path: directory.path().join("worker.log"),
        confirmation: None,
        refusal: None,
        in_flight: Vec::new(),
        recorded_by: None,
    };
    let file = private_create(&directory.path().join(format!("{}.request", job.id))).unwrap();
    serde_json::to_writer(file, &UpdateRequest::Release(release)).unwrap();
    assert_eq!(
        floor::terminal_confirmation(directory.path(), &job).unwrap(),
        "Stopping live work needs confirmation in a terminal. Run `cagents daemon upgrade --version 9.8.7` from a system terminal outside cagents."
    );
}

#[test]
fn working_floor_review_waits_before_the_destructive_list() {
    let mut output = Vec::new();
    assert_eq!(
        read_review_choice(&mut b"n\n".as_slice(), &mut output, true, true).unwrap(),
        OrdinaryChoice::Cancel
    );
    assert_eq!(
        String::from_utf8(output).unwrap(),
        "Enter: review stops when they finish   i: review stops now   n: cancel\n"
    );
}

#[test]
fn review_enter_proceeds_and_interrupt_requires_working_review() {
    assert!(matches!(
        review_answer("\n", false),
        Some(OrdinaryChoice::Confirm)
    ));
    assert!(matches!(
        review_answer("", true),
        Some(OrdinaryChoice::Confirm)
    ));
    assert!(matches!(
        review_answer("i", true),
        Some(OrdinaryChoice::InterruptNow)
    ));
    assert!(review_answer("i", false).is_none());
    assert!(matches!(
        review_answer("n", true),
        Some(OrdinaryChoice::Cancel)
    ));
    assert!(review_answer("maybe", true).is_none());
}

#[cfg(target_os = "linux")]
#[test]
fn update_lock_distinguishes_contention_from_a_descriptor_error() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("lock");
    let first = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .unwrap();
    let held = lock_file(first).unwrap();
    let other = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    assert!(matches!(lock_file(other), Err(UpdateError::Busy)));
    // O_PATH is a live owned regular-file descriptor but cannot take flock.
    let path_only = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH)
        .open(&path)
        .unwrap();
    assert!(
        matches!(lock_file(path_only), Err(UpdateError::Io(error)) if error.raw_os_error() == Some(libc::EBADF))
    );
    drop(held);
}

#[test]
fn inherited_update_worker_lock_survives_worker_scope_exit() {
    const NAME: &str = "update::tests::inherited_update_worker_lock_survives_worker_scope_exit";
    const STATE: &str = "CAGENTS_TEST_INHERITED_UPDATE_WORKER_STATE";
    const ROLE: &str = "CAGENTS_TEST_INHERITED_UPDATE_WORKER_ROLE";
    let rerun = |state: &Path, role: &str| {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", NAME])
            .env(STATE, state)
            .env(ROLE, role);
        command
    };
    let state = std::env::var_os(STATE);
    match (
        std::env::var(ROLE).as_deref(),
        state.as_deref().map(Path::new),
    ) {
        (Ok("worker"), Some(state)) => {
            io::stdin().read_exact(&mut [0]).unwrap();
            let worker = inherited_lock(state).unwrap();
            let successor = worker.try_clone().unwrap();
            drop(worker);
            assert!(matches!(acquire_lock(state), Err(UpdateError::Busy)));
            drop(successor);
            assert!(acquire_lock(state).is_ok());
        }
        (Ok("updater"), Some(state)) => {
            let lease = acquire_lock(state).unwrap();
            let fd = lease.as_raw_fd();
            let mut command = rerun(state, "worker");
            command.stdin(Stdio::piped());
            // SAFETY: The caller keeps the descriptor alive through spawn and the
            // hook only makes it available in the child's reserved slot.
            unsafe {
                command.pre_exec(move || {
                    if libc::dup2(fd, WORKER_LOCK_FD) == -1
                        || libc::fcntl(WORKER_LOCK_FD, libc::F_SETFD, 0) == -1
                    {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let mut child = command.spawn().unwrap();
            drop(lease.into_file());
            child.stdin.take().unwrap().write_all(&[0]).unwrap();
            assert!(child.wait().unwrap().success());
        }
        _ => {
            // Every fork in this suite copies the lease until it execs,
            // and any copy keeps the flock. Only a process running this
            // test alone can observe exactly when the last copy closes.
            let state = tempfile::tempdir().unwrap();
            let output = rerun(state.path(), "updater").output().unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            // A filter matching no test would also exit successfully.
            assert!(
                output.status.success() && stdout.contains("1 passed; 0 failed"),
                "{stdout}{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn streaming_capture_failure_cleans_fresh_original_before_returning_error() {
    let child = Command::new("/bin/sleep")
        .arg("30")
        .process_group(0)
        .spawn()
        .unwrap();
    let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, child.id(), 0) } as i32;
    assert!(raw >= 0);
    let identity = unsafe { OwnedFd::from_raw_fd(raw) };
    let error =
        match StreamingChild::with_identity(child, Err(io::Error::from_raw_os_error(libc::EMFILE)))
        {
            Err(error) => error,
            Ok(_) => panic!("injected identity capture failure must refuse startup"),
        };
    assert_eq!(error.raw_os_error(), Some(libc::EMFILE));
    let mut status: libc::siginfo_t = unsafe { std::mem::zeroed() };
    assert_eq!(
        unsafe {
            libc::waitid(
                libc::P_PIDFD,
                identity.as_raw_fd() as libc::id_t,
                &mut status,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        },
        -1
    );
    assert_eq!(
        io::Error::last_os_error().raw_os_error(),
        Some(libc::ECHILD)
    );
}

#[test]
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos")),
    ignore = "self-update runs only on Linux and macOS"
)]
fn bounded_stream_preserves_delayed_output_and_size_failure() {
    let mut file = bounded_command(
        Command::new("/bin/sh").args(["-c", "printf fix; /bin/sleep 0.05; printf ture"]),
        "owned fixture",
        7,
        Duration::from_secs(2),
        &CancellationToken::new(),
    )
    .unwrap();
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"fixture");
    assert!(
        bounded_command(
            Command::new("/bin/sh").args(["-c", "printf fixture"]),
            "owned fixture",
            6,
            Duration::from_secs(2),
            &CancellationToken::new()
        )
        .unwrap_err()
        .to_string()
        .contains("size limit")
    );
}

#[test]
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos")),
    ignore = "self-update runs only on Linux and macOS"
)]
fn bounded_stream_waits_for_delayed_exit_after_stdout_closes() {
    let result = bounded_command(
        Command::new("/bin/sh").args(["-c", "exec 1>&-; /bin/sleep 0.05; exit 7"]),
        "closed stdout fixture",
        1,
        Duration::from_secs(2),
        &CancellationToken::new(),
    );
    assert!(matches!(result, Err(UpdateError::Exited { status, .. }) if status.code() == Some(7)));
}

#[test]
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos")),
    ignore = "self-update runs only on Linux and macOS"
)]
fn bounded_stream_keeps_live_timeout_and_cancellation_cleanup() {
    // The children outlive the test's wait, so a command that waited for
    // them instead of its timeout or cancellation never returns.
    let result = crate::test_timing::returns("a timed-out command", || {
        bounded_command(
            Command::new("/bin/sleep").arg("3600"),
            "owned fixture",
            10,
            Duration::from_millis(20),
            &CancellationToken::new(),
        )
    });
    assert!(matches!(result, Err(UpdateError::Timeout("owned fixture"))));
    let cancellation = CancellationToken::new();
    let signal = cancellation.clone();
    let canceller = thread::spawn(move || {
        thread::sleep(Duration::from_millis(20));
        signal.cancel();
    });
    let result = crate::test_timing::returns("a cancelled command", move || {
        bounded_command(
            Command::new("/bin/sleep").arg("3600"),
            "owned fixture",
            10,
            Duration::from_secs(3600),
            &cancellation,
        )
    });
    canceller.join().unwrap();
    assert!(matches!(result, Err(UpdateError::Cancelled)));
}

#[test]
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos")),
    ignore = "self-update runs only on Linux and macOS"
)]
fn streaming_child_observation_keeps_leader_until_final_cleanup() {
    let child = Command::new("/bin/sh")
        .args(["-c", "exit 7"])
        .process_group(0)
        .spawn()
        .unwrap();
    let mut child = StreamingChild::new(child).unwrap();
    let status =
        crate::test_timing::wait_for("the child's exit", || child.observed_exit_status().unwrap());
    assert_eq!(status.code(), Some(7));
    assert_eq!(
        child.observed_exit_status().unwrap().unwrap().code(),
        Some(7)
    );
    // Mirrors any late sealing/seek error after EOF+failed/successful status.
    child.finish(true).unwrap();
    assert_eq!(
        child.observed_exit_status().unwrap_err().raw_os_error(),
        Some(libc::ECHILD)
    );
    assert!(child.finish(true).is_ok(), "completion remains disarmed");
}

#[cfg(target_os = "linux")]
#[test]
fn streaming_signal_error_reaps_exited_leader_and_refuses_live_wait() {
    let child = Command::new("true").process_group(0).spawn().unwrap();
    let mut child = StreamingChild::new(child).unwrap();
    crate::test_timing::eventually("the child's exit", || {
        child.observed_exit_status().unwrap().is_some()
    });
    assert_eq!(
        child
            .finish_with(true, |_| Err(io::Error::from_raw_os_error(libc::EPERM)))
            .unwrap_err()
            .raw_os_error(),
        Some(libc::EPERM)
    );
    assert_eq!(
        child.observed_exit_status().unwrap_err().raw_os_error(),
        Some(libc::ECHILD)
    );

    // Outlives the test's wait: a finish that waited for it never returns.
    let child = Command::new("/bin/sleep")
        .arg("3600")
        .process_group(0)
        .spawn()
        .unwrap();
    let child = StreamingChild::new(child).unwrap();
    struct OwnedCleanup(OwnedFd);
    impl Drop for OwnedCleanup {
        fn drop(&mut self) {
            unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    self.0.as_raw_fd(),
                    libc::SIGKILL,
                    std::ptr::null::<libc::siginfo_t>(),
                    0,
                );
                let mut status: libc::siginfo_t = std::mem::zeroed();
                libc::waitid(
                    libc::P_PIDFD,
                    self.0.as_raw_fd() as libc::id_t,
                    &mut status,
                    libc::WEXITED,
                );
            }
        }
    }
    let _cleanup = OwnedCleanup(child.identity.try_clone().unwrap());
    let (child, error) = crate::test_timing::returns("a refused finish", move || {
        let mut child = child;
        let error = child
            .finish_with(true, |_| Err(io::Error::from_raw_os_error(libc::EPERM)))
            .unwrap_err();
        (child, error)
    });
    assert_eq!(error.raw_os_error(), Some(libc::EPERM));
    assert!(child.observed_exit_status().unwrap().is_none());
    // Own test-only cleanup uses the still-original capability, not a PGID.
    assert_eq!(
        unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                child.identity.as_raw_fd(),
                libc::SIGKILL,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        },
        0
    );
    child.status(libc::WEXITED).unwrap().unwrap();

    let error = UpdateError::Cleanup {
        operation: Box::new(UpdateError::Cancelled),
        cleanup: io::Error::from_raw_os_error(libc::EPERM),
    };
    assert!(
        error
            .to_string()
            .contains("cancelled; streaming command cleanup is unconfirmed")
    );
    assert!(
        matches!(error, UpdateError::Cleanup { operation, .. } if matches!(*operation, UpdateError::Cancelled))
    );
}

#[cfg(target_os = "linux")]
#[test]
fn an_updates_worker_is_not_below_whoever_starts_it() {
    let directory = tempfile::tempdir().unwrap();
    // The shell runs the file named like the worker's command.
    fs::write(directory.path().join("update-worker"), "echo $1 $PPID\n").unwrap();
    let said = directory.path().join("log");
    let lock = crate::instance::owned_lock(
        &directory.path().join("lock"),
        libc::LOCK_EX | libc::LOCK_NB,
    )
    .unwrap();
    let mut worker = Command::new("/bin/sh");
    worker.current_dir(directory.path());
    // SAFETY: see `leave_process_tree`.
    unsafe { worker.pre_exec(leave_process_tree) };
    let mut between =
        spawn_update_worker(worker, "job", File::create(&said).unwrap(), &lock).unwrap();
    assert!(between.wait().unwrap().success());
    let deadline = Instant::now() + Duration::from_secs(20);
    let parent = loop {
        let said = fs::read_to_string(&said).unwrap();
        if let Some(line) = said.strip_suffix('\n') {
            break line.strip_prefix("job ").unwrap().parse::<u32>().unwrap();
        }
        assert!(Instant::now() < deadline, "the worker said nothing");
        thread::sleep(Duration::from_millis(5));
    };
    assert_ne!(parent, std::process::id());
    assert_ne!(parent, between.id());
}

#[cfg(target_os = "linux")]
#[test]
fn bounded_failed_stream_cleans_owned_descendants_after_exit() {
    const MARKER: &str = "CAGENTS_UPDATE_DESCENDANT_CHILD";
    const TEST: &str = "update::tests::bounded_failed_stream_cleans_owned_descendants_after_exit";
    if std::env::var_os(MARKER).is_none() {
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture", "--test-threads=1"])
            .env(MARKER, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}; {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout)
                .contains("owned failed update stream descendant cleaned")
        );
        return;
    }
    assert_eq!(
        unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) },
        0
    );
    let directory = tempfile::tempdir().unwrap();
    let pidfile = directory.path().join("descendant.pid");
    let script = r#"import os,signal,sys
r,w=os.pipe()
pid=os.fork()
if pid==0:
 os.close(r); os.close(1)
 with open(sys.argv[1],'w') as f: f.write(str(os.getpid()))
 os.write(w,b'1'); os.close(w)
 while True: signal.pause()
os.close(w); os.read(r,1); os.close(r)
print('partial',flush=True)
sys.exit(7)
"#;
    let result = bounded_command(
        Command::new("/usr/bin/python3")
            .args(["-c", script])
            .arg(&pidfile),
        "owned fixture",
        100,
        Duration::from_secs(2),
        &CancellationToken::new(),
    );
    assert!(result.unwrap_err().to_string().contains("failed"));
    let pid: libc::pid_t = fs::read_to_string(pidfile).unwrap().parse().unwrap();
    let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } as i32;
    assert!(raw >= 0);
    struct Cleanup {
        identity: OwnedFd,
        pid: libc::pid_t,
        reaped: bool,
    }
    impl Drop for Cleanup {
        fn drop(&mut self) {
            if !self.reaped {
                unsafe {
                    libc::syscall(
                        libc::SYS_pidfd_send_signal,
                        self.identity.as_raw_fd(),
                        libc::SIGKILL,
                        std::ptr::null::<libc::siginfo_t>(),
                        0,
                    );
                    libc::waitpid(self.pid, std::ptr::null_mut(), 0);
                }
            }
        }
    }
    let mut cleanup = Cleanup {
        identity: unsafe { OwnedFd::from_raw_fd(raw) },
        pid,
        reaped: false,
    };
    assert!(
        crate::descriptor::wait_for_activity(
            std::os::fd::AsFd::as_fd(&cleanup.identity),
            libc::POLLIN,
            Some(std::time::Instant::now() + Duration::from_secs(2)),
        )
        .unwrap()
    );
    let mut status = 0;
    assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
    cleanup.reaped = true;
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(
        std::process::ExitStatus::from_raw(status).signal(),
        Some(libc::SIGKILL)
    );
    println!("owned failed update stream descendant cleaned");
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires an owned user/PID namespace and namespace-local PID allocation control"]
fn streaming_child_refuses_a_kernel_reused_original_pid() {
    const MARKER: &str = "CAGENTS_UPDATE_FIXED_REUSE_CHILD";
    const NS: &str = "CAGENTS_UPDATE_FIXED_OUTER_NS";
    const TEST: &str = "update::tests::streaming_child_refuses_a_kernel_reused_original_pid";
    if std::env::var_os(MARKER).is_none() {
        let output = Command::new("/usr/bin/unshare")
            .args([
                "--user",
                "--map-root-user",
                "--pid",
                "--fork",
                "--mount-proc",
            ])
            .arg(std::env::current_exe().unwrap())
            .args([
                "--exact",
                TEST,
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(MARKER, "1")
            .env(NS, fs::read_link("/proc/self/ns/pid").unwrap())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}; {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout)
                .contains("original update pidfd refused recycled group")
        );
        return;
    }
    assert_eq!(std::process::id(), 1);
    assert_ne!(
        fs::read_link("/proc/self/ns/pid").unwrap().as_os_str(),
        std::env::var_os(NS).unwrap()
    );
    fs::write("/proc/sys/kernel/ns_last_pid", b"199").unwrap();
    let child = Command::new("true").process_group(0).spawn().unwrap();
    assert_eq!(child.id(), 200);
    let mut original = StreamingChild::new(child).unwrap();
    original.child.wait().unwrap(); // Deliberately violate sole-reaper ownership.
    fs::write("/proc/sys/kernel/ns_last_pid", b"199").unwrap();
    let mut victim = Command::new("/bin/sleep")
        .arg("30")
        .process_group(0)
        .spawn()
        .unwrap();
    assert_eq!(victim.id(), 200);
    assert_eq!(unsafe { libc::getpgid(200) }, 200);
    let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, 200, 0) } as i32;
    assert!(raw >= 0);
    struct Cleanup(OwnedFd);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    self.0.as_raw_fd(),
                    libc::SIGKILL,
                    std::ptr::null::<libc::siginfo_t>(),
                    0,
                );
            }
        }
    }
    let cleanup = Cleanup(unsafe { OwnedFd::from_raw_fd(raw) });
    assert_eq!(
        original.finish(true).unwrap_err().raw_os_error(),
        Some(libc::ECHILD)
    );
    drop(original);
    let mut poll = libc::pollfd {
        fd: cleanup.0.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    assert_eq!(unsafe { libc::poll(&mut poll, 1, 250) }, 0);
    assert!(victim.try_wait().unwrap().is_none());
    println!("original update pidfd refused recycled group PID/PGID200");
    drop(cleanup);
    victim.wait().unwrap();
}
use super::*;
use crate::digest::hex;

#[test]
fn update_preview_replaces_a_nonempty_incompatible_source_and_leaves_compatible_source_untouched() {
    const CASE: &str = "CAGENTS_TEST_SCROLLBACK_UPDATE_PREVIEW_CASE";
    let selector = thread::current().name().unwrap().to_owned();
    let Some(case) = std::env::var_os(CASE) else {
        for case in ["compatible", "incompatible"] {
            let directory = tempfile::Builder::new().prefix("u").tempdir().unwrap();
            for leaf in ["runtime", "config", "data", "cache", "state"] {
                let path = directory.path().join(leaf);
                fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
            }
            let mut child = Command::new(std::env::current_exe().unwrap());
            child
                .args(["--exact", &selector, "--nocapture", "--test-threads=1"])
                .env(CASE, case)
                .env("TMPDIR", directory.path());
            for (key, leaf) in [
                ("XDG_RUNTIME_DIR", "runtime"),
                ("XDG_CONFIG_HOME", "config"),
                ("XDG_DATA_HOME", "data"),
                ("XDG_CACHE_HOME", "cache"),
                ("XDG_STATE_HOME", "state"),
            ] {
                child.env(key, directory.path().join(leaf));
            }
            // HOME and the opaque invoking authority remain inherited;
            // this child can contact only its private synthetic source.
            let output = child.output().unwrap();
            assert!(
                output.status.success(),
                "{case}: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let text = String::from_utf8_lossy(&output.stdout);
            assert!(
                text.contains("running 1 test") && text.contains("1 passed; 0 failed; 0 ignored"),
                "{text}"
            );
        }
        return;
    };
    let incompatible = match case.to_str() {
        Some("compatible") => false,
        Some("incompatible") => true,
        _ => panic!("unexpected private preview fixture case"),
    };
    use crate::terminal_ipc::{
        ClientEnvelope, ClientRequest, ServerEnvelope, ServerMessage, ServerResponse, read_frame,
        write_frame,
    };
    let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap());
    let socket = crate::terminal_ipc::daemon_socket_path().unwrap();
    assert!(
        socket.starts_with(&runtime),
        "fixture must never connect outside its private runtime"
    );
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(socket.parent().unwrap())
        .unwrap();
    let proof = crate::model::HostSessionProof {
        host_session_id: crate::model::HostSessionId::new("private-budget-preview"),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: crate::model::HostIncarnation::new("private-source-incarnation"),
    };
    // The current direct client does not require a lease for this fake
    // peer. Hold a real private lease as well, so the same fixture remains
    // valid when composed with authenticated source-version discovery.
    let lease = OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(socket.with_file_name("cagentsd.lock"))
        .unwrap();
    assert_eq!(
        unsafe { libc::flock(lease.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    serde_json::to_writer(
        &lease,
        &serde_json::json!({"pid": std::process::id(), "proof": &proof}),
    )
    .unwrap();
    lease.sync_all().unwrap();
    let listener = crate::descriptor::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let id = crate::model::TerminalId::new();
    let expected = impact::DaemonImpact {
        capability: crate::terminal_ipc::ShutdownCapability {
            proof: proof.clone(),
            token: "private-preview-only".into(),
            inventory_generation: 7,
            live_terminals: 1,
            background_subagents: 0,
            background_identity: "none".into(),
            expires_at_unix_ms: 100,
        },
        policy: impact::Policy::WhenIdle,
        sessions: vec![impact::SessionImpact {
            id,
            kind: impact::SessionKind::Terminal,
            title: "Existing private terminal".into(),
            identity: "exact-private-source-identity".into(),
            disposition: impact::Disposition::Continues,
            reason: "Synthetic retained source for read-only preview".into(),
            paired_input_pending: false,
            input_only_consent: None,
            interrupted_subagents: Vec::new(),
        }],
        blockers: Vec::new(),
    };
    let response = expected.clone();
    let (finished, completion) = std::sync::mpsc::channel();
    let server = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut connections = 0;
        let mut impact_requests = 0;
        loop {
            assert!(
                Instant::now() < deadline,
                "private source fixture did not finish"
            );
            let (mut stream, _) = match crate::descriptor::accept(&listener) {
                Ok(connection) => connection,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    match completion.recv_timeout(Duration::from_millis(10)) {
                        Ok(()) => break,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(error) => panic!("private caller disappeared: {error}"),
                    }
                }
                Err(error) => panic!("private accept: {error}"),
            };
            connections += 1;
            assert!(connections <= 2, "unexpected discovery/reconnect replay");
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let connect: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
            assert_eq!(connect.version, crate::terminal_ipc::PROTOCOL_VERSION);
            assert_eq!(connect.request_id, 1);
            assert!(connect.proof.is_none());
            assert!(
                matches!(connect.request, ClientRequest::Connect { expected_host: None, ref resume } if resume.is_empty())
            );
            write_frame(
                &mut stream,
                &ServerEnvelope {
                    version: crate::terminal_ipc::PROTOCOL_VERSION,
                    request_id: Some(1),
                    proof: proof.clone(),
                    message: ServerMessage::Response {
                        response: ServerResponse::Connected {
                            proof: proof.clone(),
                            resumed: Vec::new(),
                        },
                    },
                },
            )
            .unwrap();
            let Some(request) = read_frame::<ClientEnvelope>(&mut stream).unwrap() else {
                // A header-discovery connection and a compatible preview
                // both end without issuing an inventory/mutation request.
                continue;
            };
            impact_requests += 1;
            assert!(incompatible && impact_requests == 1);
            assert_eq!(request.version, crate::terminal_ipc::PROTOCOL_VERSION);
            assert_eq!(request.request_id, 2);
            assert_eq!(request.proof, Some(proof.clone()));
            assert_eq!(
                request.request,
                ClientRequest::UpgradeImpact {
                    policy: impact::Policy::WhenIdle
                }
            );
            write_frame(
                &mut stream,
                &ServerEnvelope {
                    version: crate::terminal_ipc::PROTOCOL_VERSION,
                    request_id: Some(2),
                    proof: proof.clone(),
                    message: ServerMessage::Response {
                        response: ServerResponse::UpgradeImpact(response.clone()),
                    },
                },
            )
            .unwrap();
            assert!(
                read_frame::<ClientEnvelope>(&mut stream).unwrap().is_none(),
                "preview must never prepare/stop/replay"
            );
        }
        assert_eq!(impact_requests, usize::from(incompatible));
    });
    let candidate = impact::Candidate {
        version: "9.8.7".into(),
        digest: "private-verified-build".into(),
        // This synthetic differing version exercises the actual updater
        // path; it reserves no production protocol beyond allocated125.
        protocol: crate::terminal_ipc::PROTOCOL_VERSION + u16::from(incompatible),
    };
    let observed = observe_impact(&candidate, impact::Policy::WhenIdle).unwrap();
    assert_eq!(observed.candidate, candidate);
    assert_eq!(observed.replaces_daemon, incompatible);
    assert_eq!(observed.daemon, incompatible.then_some(expected));
    finished.send(()).unwrap();
    server.join().unwrap();
    drop(lease);
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "self-update is Linux-only: it relies on memfd seals and /proc"
)]
fn installed_entry_admits_supported_sources_and_uses_the_candidate_worker() {
    const CASE: &str = "CAGENTS_TEST_INSTALLED_ENTRY_OWNER";
    const WINDOW_SLOT: &str = "CAGENTS_TEST_INSTALLED_ENTRY_WINDOW_SLOT";
    const WINDOW_READY: &str = "CAGENTS_TEST_INSTALLED_ENTRY_WINDOW_READY";
    let selector = thread::current().name().unwrap().to_owned();
    if std::env::var(CASE).as_deref() == Ok("window") {
        let slot = std::env::var(WINDOW_SLOT).unwrap();
        let ready = PathBuf::from(std::env::var_os(WINDOW_READY).unwrap());
        let _lease = crate::instance::WindowLease::acquire(false, Some(&slot)).unwrap();
        fs::write(ready, b"ready").unwrap();
        // Held until the parent closes the other end; see `Fixture`.
        io::copy(&mut io::stdin().lock(), &mut io::sink()).unwrap();
        return;
    }
    if std::env::var_os(CASE).is_none() {
        let directory = tempfile::Builder::new().prefix("u").tempdir().unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", &selector, "--nocapture", "--test-threads=1"])
            .env(CASE, "1")
            .env("TMPDIR", directory.path());
        for (key, leaf) in [
            ("XDG_RUNTIME_DIR", "run"),
            ("XDG_CONFIG_HOME", "config"),
            ("XDG_DATA_HOME", "data"),
            ("XDG_CACHE_HOME", "cache"),
            ("XDG_STATE_HOME", "state"),
        ] {
            let path = directory.path().join(leaf);
            fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
            child.env(key, path);
        }
        // HOME and operational authority are inherited unchanged. Only
        // this fresh private Unix source can be reached by the child.
        let output = child.output().unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(
            text.contains("running 1 test") && text.contains("1 passed; 0 failed; 0 ignored"),
            "{text}"
        );
        return;
    }
    use crate::terminal_ipc::{
        ClientEnvelope, ClientRequest, ServerEnvelope, ServerMessage, ServerResponse,
        capabilities::{Capabilities, Capability},
    };
    let socket = crate::terminal_ipc::daemon_socket_path().unwrap();
    let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap());
    assert!(socket.starts_with(&runtime));
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(socket.parent().unwrap())
        .unwrap();
    /// A window or daemon that holds its lease until its standard input
    /// closes, however long this test takes, and also once this process ends.
    struct Fixture {
        child: std::process::Child,
    }
    impl Fixture {
        fn finish(&mut self) {
            drop(self.child.stdin.take());
            assert!(self.child.wait().unwrap().success());
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            drop(self.child.stdin.take());
            let _ = self.child.wait();
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let prefix = root.join("installed");
    fs::DirBuilder::new().mode(0o700).create(&prefix).unwrap();
    install_tree(&prefix, &["old", "new"], "new");
    fs::copy("/usr/bin/python3", prefix.join("versions/old/bin/cagentsd")).unwrap();
    let window = locate(&prefix.join("versions/new/bin/cagents-ui")).unwrap();
    let old_window = locate(&prefix.join("versions/old/bin/cagents-ui")).unwrap();
    let served = window.version_root.clone();
    let start_window = |layout: &InstallLayout, slot: &str| {
        let executable = layout.version_root.join("bin/cagents-ui");
        fs::copy(std::env::current_exe().unwrap(), &executable).unwrap();
        let ready = root.join(format!("window-ready-{slot}"));
        let child = Command::new(executable)
            .args(["--exact", &selector, "--nocapture", "--test-threads=1"])
            .env(CASE, "window")
            .env(WINDOW_SLOT, slot)
            .env(WINDOW_READY, &ready)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let mut fixture = Fixture { child };
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ready.exists() {
            assert!(fixture.child.try_wait().unwrap().is_none());
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        fixture
    };
    // The candidate is already selected while the stopped daemon's old
    // window still holds its lease. The CLI can admit the candidate's
    // worker. Mixed ownership and a window already on target stay fenced.
    let mut old = start_window(&old_window, "primary");
    let (version, window_owner_bin) = installed_entry_worker(&window, &served, true).unwrap();
    assert_eq!(version, "new");
    assert_eq!(window_owner_bin, Some(old_window.version_root.join("bin")));
    let request = serde_json::to_vec(&UpdateRequest::InstalledFromTerminal {
        root: served.clone(),
        window_owner_bin,
    })
    .unwrap();
    let UpdateRequest::InstalledFromTerminal {
        root: target,
        window_owner_bin: Some(expected),
    } = serde_json::from_slice(&request).unwrap()
    else {
        panic!("the worker request should retain the verified old window owner");
    };
    assert_eq!(target, served);
    let verify_before_preparation = || {
        let guard = crate::instance::UiUpdateGuard::acquire()?;
        verify_installed_window_owner(&window, &expected, &guard.verified_windows()?)
    };
    verify_before_preparation().unwrap();
    assert!(installed_entry_worker(&window, &served, false).is_err());
    let mut new = start_window(&window, "second");
    assert!(verify_before_preparation().is_err());
    assert!(old.child.try_wait().unwrap().is_none());
    assert!(new.child.try_wait().unwrap().is_none());
    let mixed = installed_entry_worker(&window, &served, true).unwrap_err();
    assert!(
        mixed
            .to_string()
            .contains("live windows belong to different")
    );
    old.finish();
    assert!(verify_before_preparation().is_err());
    assert!(installed_entry_worker(&window, &served, true).is_err());
    new.finish();
    assert!(installed_entry_worker(&window, &served, true).is_err());
    let proof = crate::model::HostSessionProof {
        host_session_id: crate::model::HostSessionId::new("private-installed-entry"),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: crate::model::HostIncarnation::new("private-entry-incarnation"),
    };
    let connect = ClientEnvelope {
        version: crate::terminal_ipc::PROTOCOL_VERSION,
        request_id: 1,
        proof: None,
        request: ClientRequest::Connect {
            expected_host: None,
            resume: Vec::new(),
        },
    };
    let discovery_connect = postcard::to_stdvec(&connect).unwrap();
    let authenticated_connect = postcard::to_stdvec(
        &Capabilities::only(Capability::UpdateInterruptionImpact)
            .with(Capability::ChatReopens)
            .with_frame(connect),
    )
    .unwrap();
    let current_reply = postcard::to_stdvec(&ServerEnvelope {
        version: crate::terminal_ipc::PROTOCOL_VERSION,
        request_id: Some(1),
        proof: proof.clone(),
        message: ServerMessage::Response {
            response: ServerResponse::Connected {
                proof: proof.clone(),
                resumed: Vec::new(),
            },
        },
    })
    .unwrap();
    let mut other_reply = postcard::to_stdvec(&127u16).unwrap();
    // Deliberately not a current or candidate-line envelope. Entry routing
    // must never decode this unknown source's response DTO.
    other_reply.extend_from_slice(b"opaque-unqualified-source-dto");
    let script = root.join("source.py");
    fs::write(
        &script,
        r#"
import concurrent.futures,fcntl,json,os,select,socket,struct,sys,threading
from pathlib import Path
c=json.loads(Path(sys.argv[1]).read_text());s=Path(c['socket']);lock=s.with_name('cagentsd.lock')
f=lock.open('x+');os.chmod(lock,0o600)
if c['held']: fcntl.flock(f,fcntl.LOCK_EX|fcntl.LOCK_NB)
json.dump(dict(pid=os.getpid(),proof=c['proof']),f);f.flush();os.fsync(f.fileno())
listener=socket.socket(socket.AF_UNIX);listener.bind(str(s));listener.listen(2)
Path(c['ready']).write_text(str(os.getpid()))
count=0;impacts=0;counts=threading.Lock()
def serve(stream, discovery):
 global count,impacts
 with stream:
   stream.settimeout(5)
   def read(n):
    data=b''
    while len(data)<n:
     part=stream.recv(n-len(data));assert part;data+=part
    return data
   n=struct.unpack('>I',read(4))[0];assert n<=1024*1024
   expected=c['discovery_connect'] if discovery else c['authenticated_connect']
   actual=read(n).hex()
   assert actual==expected, f'expected Connect {expected}, got {actual}'
   with counts:
    count+=1;assert count<=c['connections']
   reply=bytes.fromhex(c['reply']);stream.sendall(struct.pack('>I',len(reply))+reply)
   first=stream.recv(1)
   if first:
    n=struct.unpack('>I',first+read(3))[0];assert n<=1024*1024
    assert not discovery, 'discovery must only read the source protocol'
    assert c['impact_request'] is not None, 'entry must not preview/prepare/stop'
    assert read(n).hex()==c['impact_request']
    with counts:
     impacts+=1;assert impacts==1
    if c['impact_reply'] is not None:
     reply=bytes.fromhex(c['impact_reply']);stream.sendall(struct.pack('>I',len(reply))+reply)
     assert stream.recv(1)==b'', 'preview must never prepare/stop'
try:
 # Like the real daemon, keep the impact connection alive while accepting
 # the observer's independent fresh owner-authentication connections.
 with concurrent.futures.ThreadPoolExecutor(max_workers=8) as workers:
  pending=[]
  while True:
   # The parent closes standard input once it is done with this daemon.
   if listener not in select.select([listener,sys.stdin],[],[])[0]: break
   stream,_=listener.accept()
   assert len(pending)<c['connections'], 'unexpected source connection'
   # Each observation probes the wire version before authenticating an admitted source.
   pending.append(workers.submit(serve,stream,len(pending)%2==0))
  for worker in pending: worker.result()
  assert count==c['connections']
  assert impacts==int(c['impact_request'] is not None)
finally:
 listener.close();f.close();s.unlink();lock.unlink()
"#,
    )
    .unwrap();
    let mut sequence = 0;
    let mut start = |executable: &Path,
                     current: bool,
                     held: bool,
                     connections: usize,
                     impact: Option<(&[u8], Option<&[u8]>)>| {
        sequence += 1;
        let ready = root.join(format!("ready-{sequence}"));
        let config = root.join(format!("source-{sequence}.json"));
        fs::write(
            &config,
            serde_json::to_vec(&serde_json::json!({
                "socket": socket, "proof": proof, "held": held,
                "ready": ready,
                "discovery_connect": hex(&discovery_connect),
                "authenticated_connect": hex(&authenticated_connect),
                "reply": hex(if current { &current_reply } else { &other_reply }),
                "connections": connections,
                "impact_request": impact.map(|(request, _)| hex(request)),
                "impact_reply": impact.and_then(|(_, reply)| reply).map(hex),
            }))
            .unwrap(),
        )
        .unwrap();
        let child = Command::new(executable)
            .args([script.as_os_str(), config.as_os_str()])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let mut fixture = Fixture { child };
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ready.exists() {
            assert!(fixture.child.try_wait().unwrap().is_none());
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        fixture
    };
    let executable = prefix.join("versions/old/bin/cagentsd");
    // Unknown source protocols are refused without decoding their DTOs
    // or asking any older worker to perform the update.
    let mut fixture = start(&executable, false, true, 1, None);
    let error = installed_entry_worker(&window, &served, true)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("127")
            && error.contains("protocol 156")
            && error.contains("0.1.3+local.991daa43e")
    );
    fixture.finish();
    // A fully qualified current peer owned by an older build is updated
    // by the staged build's worker even when the old window asks, as it
    // is from the staged CLI (#2431); entry sends no impact or
    // preparation request and never probes an older worker.
    let mut fixture = start(&executable, true, true, 2, None);
    assert_eq!(
        installed_entry_worker(&old_window, &served, true).unwrap(),
        ("new".into(), None)
    );
    fixture.finish();
    let mut fixture = start(&executable, true, false, 2, None);
    assert!(installed_entry_worker(&window, &served, true).is_err());
    fixture.finish();
    // Unknown service at the served candidate must not fall back to the
    // old window's CLI merely to replace that window's UI.
    fs::copy("/usr/bin/python3", prefix.join("versions/new/bin/cagentsd")).unwrap();
    let mut fixture = start(
        &prefix.join("versions/new/bin/cagentsd"),
        false,
        true,
        1,
        None,
    );
    assert!(installed_entry_worker(&old_window, &served, true).is_err());
    fixture.finish();
    let foreign = root.join("foreign");
    fs::DirBuilder::new().mode(0o700).create(&foreign).unwrap();
    install_tree(&foreign, &["old"], "old");
    fs::copy(
        "/usr/bin/python3",
        foreign.join("versions/old/bin/cagentsd"),
    )
    .unwrap();
    let mut fixture = start(
        &foreign.join("versions/old/bin/cagentsd"),
        true,
        true,
        2,
        None,
    );
    assert!(installed_entry_worker(&window, &served, true).is_err());
    fixture.finish();
    fs::remove_file(foreign.join(".cagents-install-root")).unwrap();
    let mut fixture = start(
        &foreign.join("versions/old/bin/cagentsd"),
        true,
        true,
        2,
        None,
    );
    assert!(installed_entry_worker(&window, &served, true).is_err());
    fixture.finish();
    // An older installed executable at the CURRENT protocol still owns
    // real sessions. Exercise the production installed-preview path, not
    // just the worker selector or a candidate-version inequality.
    let expected = impact::DaemonImpact {
        capability: crate::terminal_ipc::ShutdownCapability {
            proof: proof.clone(),
            token: "private-installed-checkpoint".into(),
            inventory_generation: 7,
            live_terminals: 1,
            background_subagents: 0,
            background_identity: "none".into(),
            expires_at_unix_ms: 100,
        },
        policy: impact::Policy::WhenIdle,
        sessions: vec![impact::SessionImpact {
            id: crate::model::TerminalId::new(),
            kind: impact::SessionKind::Terminal,
            title: "Existing installed terminal".into(),
            identity: "exact-installed-source-owner".into(),
            disposition: impact::Disposition::Continues,
            reason: "Checkpoint must preserve this actual source row".into(),
            paired_input_pending: false,
            input_only_consent: None,
            interrupted_subagents: Vec::new(),
        }],
        blockers: Vec::new(),
    };
    let impact_request = postcard::to_stdvec(&ClientEnvelope {
        version: crate::terminal_ipc::PROTOCOL_VERSION,
        request_id: 2,
        proof: Some(proof.clone()),
        request: ClientRequest::UpgradeImpact {
            policy: impact::Policy::WhenIdle,
        },
    })
    .unwrap();
    let impact_reply = postcard::to_stdvec(&ServerEnvelope {
        version: crate::terminal_ipc::PROTOCOL_VERSION,
        request_id: Some(2),
        proof: proof.clone(),
        message: ServerMessage::Response {
            response: ServerResponse::UpgradeImpact(expected.clone()),
        },
    })
    .unwrap();
    let fallback_marker = root.join("unexpected-compatible-fallback");
    let mut candidate_bytes = anonymous_file().unwrap();
    write!(
        candidate_bytes,
        "#!/bin/sh\nif [ \"$3\" = protocol-version ]; then\n  echo '{{\"data\":{{\"protocol_version\":{}}}}}'\nelse\n  : > '{}'\n  echo '{{\"data\":{{\"running\":true,\"daemon_version\":\"fixture\"}}}}'\nfi\n",
        crate::terminal_ipc::PROTOCOL_VERSION,
        fallback_marker.display(),
    )
    .unwrap();
    let candidate_bytes = seal_file(candidate_bytes).unwrap();
    let staged = candidate::Staged::from_file(
        candidate_bytes,
        "new".into(),
        "private-installed-bytes".into(),
        &CancellationToken::new(),
    )
    .unwrap();
    let mut fixture = start(
        &executable,
        true,
        true,
        6,
        Some((&impact_request, Some(&impact_reply))),
    );
    let observed = installed::observe_installed_source_for_test(
        &window,
        &served,
        &staged,
        impact::Policy::WhenIdle,
    )
    .unwrap();
    assert!(observed.replaces_daemon);
    assert_eq!(observed.daemon, Some(expected));
    assert!(!fallback_marker.exists());
    fixture.finish();
    // The source then refuses impact by closing the actual request. A
    // compatible candidate status is deliberately available, but cannot
    // downgrade that failed checkpoint to a UI-only update.
    let mut fixture = start(&executable, true, true, 4, Some((&impact_request, None)));
    assert!(
        installed::observe_installed_source_for_test(
            &window,
            &served,
            &staged,
            impact::Policy::WhenIdle,
        )
        .is_err()
    );
    assert!(!fallback_marker.exists());
    fixture.finish();
    // A replacement using the very same executable and proof text is
    // still another process: the held original pidfd/epoch must refuse it.
    let mut fixture = start(&executable, true, true, 4, None);
    let original = source::inspect_installed_identity().unwrap();
    let same_owner = source::inspect_installed_identity().unwrap();
    original.verify_same_owner(&same_owner).unwrap();
    fixture.finish();
    let mut replacement = start(&executable, true, true, 2, None);
    let replacement_identity = source::inspect_installed_identity().unwrap();
    let owner = installed_daemon_owner(&window).unwrap().unwrap();
    replacement_identity
        .verify_owner(Some(&owner.version_root.join("bin/cagentsd")))
        .unwrap();
    // Fresh authentication succeeds, but it cannot renew the original
    // process's authority even with the very same executable and proof.
    assert!(original.verify_same_owner(&replacement_identity).is_err());
    assert!(
        original
            .verify_owner(Some(&owner.version_root.join("bin/cagentsd")))
            .is_err()
    );
    // Neither observation requests inventory, preparation or mutation.
    replacement.finish();
}

#[test]
fn staged_update_always_uses_the_candidate_worker() {
    let layout = |version: &str| InstallLayout {
        prefix: "/owned/install".into(),
        version_root: PathBuf::from("/owned/install/versions").join(version),
        version: version.into(),
    };
    let old = layout("old");
    let new = layout("new");
    let third = layout("third");
    let proof = crate::model::HostSessionProof {
        host_session_id: "source".into(),
        boot_id: "boot".into(),
        host_incarnation: "incarnation".into(),
    };
    for protocol in source::protocols() {
        for window in [&old, &new] {
            for owner in [&old, &third] {
                assert_eq!(
                    installed_candidate_version(window, &new, Some(owner), protocol, Some(&proof))
                        .unwrap(),
                    "new"
                );
            }
        }
    }
    // UI-only replacement and a stopped source also use the candidate.
    assert_eq!(
        installed_candidate_version(
            &old,
            &new,
            Some(&new),
            crate::terminal_ipc::PROTOCOL_VERSION,
            Some(&proof)
        )
        .unwrap(),
        "new"
    );
    assert_eq!(
        installed_candidate_version(
            &old,
            &new,
            None,
            crate::terminal_ipc::PROTOCOL_VERSION,
            None
        )
        .unwrap(),
        "new"
    );
    // Preserve no-op refusal once both window and daemon are already served.
    for (owner, proof, refusal) in [
        (None, None, "background service isn't running"),
        (Some(&new), Some(&proof), "already running"),
    ] {
        let error = installed_candidate_version(
            &new,
            &new,
            owner,
            crate::terminal_ipc::PROTOCOL_VERSION,
            proof,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains(refusal), "{error}");
    }
    let error = installed_candidate_version(&new, &new, Some(&old), 127, Some(&proof))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("127")
            && error.contains("protocol 156")
            && error.contains("0.1.3+local.991daa43e")
    );
}
use std::os::unix::fs::PermissionsExt;

fn release(version: &str) -> Release {
    let asset = |name: String| Asset {
        name,
        size: 100,
        sha256: [0xab; 32],
    };
    Release {
        version: version.into(),
        url: format!("https://github.com/{REPOSITORY}/releases/tag/v{version}"),
        notes: String::new(),
        metadata: [1; 32],
        required_protocol: None,
        archive: asset(format!("cagents-{version}-x86_64-unknown-linux-gnu.tar.gz")),
        checksums: asset("SHA256SUMS".into()),
        installer: asset("install.sh".into()),
        nightly: false,
    }
}

#[test]
fn local_install_updates_only_to_a_newer_stable_release() {
    assert!(is_newer("1.10.0", "1.9.0").unwrap());
    assert!(!is_newer("1.9.0", "1.10.0").unwrap());
    assert!(!is_newer("0.1.3", "0.1.3+local.937921c").unwrap());
    assert!(is_newer("0.1.4", "0.1.3+local.937921c").unwrap());
    assert!(is_newer("0.1.4", "0.1.3-rc.1").is_err());
    assert!(is_newer("0.1.4+local.abc", "0.1.3").is_err());
    assert!(is_newer("2.0.0-rc.1", "1.0.0").is_err());
}

#[test]
fn the_debian_package_says_how_to_get_the_next_release() {
    assert_eq!(
        DebianRelease::Newer("9.8.7".into()).about(),
        "cagents 9.8.7 is available. The Debian package doesn't update by itself. To update, \
         download the new .deb from cagents.carsonburke.com/download and install it with apt."
    );
    let current = DebianRelease::Installed.about();
    assert!(current.starts_with("cagents is up to date. "), "{current}");
    // Without the published releases, it doesn't claim to know which is newest.
    let unknown = DebianRelease::Unknown.about();
    assert!(!unknown.contains("up to date"), "{unknown}");
    assert!(!unknown.contains("is available"), "{unknown}");
}

#[test]
fn checksum_requires_exact_filename_and_unique_entry() {
    let hash = "a".repeat(64);
    assert_eq!(
        checksum_for(&format!("{hash}  install.sh\n"), "install.sh").unwrap(),
        [0xaa; 32]
    );
    assert!(checksum_for(&format!("{hash}  other/install.sh\n"), "install.sh").is_err());
    assert!(
        checksum_for(
            &format!("{hash}  install.sh\n{hash}  install.sh\n"),
            "install.sh"
        )
        .is_err()
    );
    assert!(checksum_for("not-a-hash  install.sh", "install.sh").is_err());
}

#[test]
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos")),
    ignore = "self-update runs only on Linux and macOS"
)]
fn tampered_bytes_fail_and_verified_bytes_cannot_change() {
    let mut file = anonymous_file().unwrap();
    file.write_all(b"trusted archive").unwrap();
    let mut file = seal_file(file).unwrap();
    let trusted: [u8; 32] = Sha256::digest(b"trusted archive").into();
    verify_digest(&mut file, &trusted).unwrap();
    assert!(file.write_all(b"tamper").is_err());
    let other: [u8; 32] = Sha256::digest(b"different archive").into();
    assert!(verify_digest(&mut file, &other).is_err());
}

#[test]
fn source_package_and_unmarked_installations_are_rejected() {
    let root = tempfile::tempdir().unwrap();
    for relative in [
        "target/release/cagents",
        "usr/bin/cagents",
        "versions/0.1.0/bin/cagents",
    ] {
        let path = root.path().join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"binary").unwrap();
        assert!(Installation::from_executable(&path).is_err());
    }
}

#[test]
fn installed_version_must_match_the_running_binary_including_build_metadata() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    install_tree(root, &[crate::version()], crate::version());
    let executable = root
        .join("versions")
        .join(crate::version())
        .join("bin/cagents-ui");
    assert_eq!(
        Installation::from_executable(&executable).unwrap().version,
        crate::version()
    );

    let impostor = format!("{}+local.impostor", env!("CARGO_PKG_VERSION"));
    let another = tempfile::tempdir().unwrap();
    let another = another.path();
    install_tree(another, &[&impostor], &impostor);
    assert!(
        Installation::from_executable(
            &another
                .join("versions")
                .join(&impostor)
                .join("bin/cagents-ui")
        )
        .is_err()
    );
}

/// A version as the background service prepares it: its folder says more than
/// its version, which its list knows.
fn prepared_tree(root: &Path, version: &str, suffix: &str, programs: &[&str]) -> String {
    let name = format!("{version}-0123456789ab{suffix}");
    let folder = root.join("versions").join(&name);
    fs::create_dir_all(folder.join("bin")).unwrap();
    for program in programs {
        fs::write(folder.join("bin").join(program), b"binary").unwrap();
    }
    let hash = "a".repeat(64);
    let list = serde_json::json!({
        "schema": 1, "product": "cagents", "version": version,
        "target": "x86_64-unknown-linux-gnu", "source_commit": "0123abc", "protocol": 332,
        "pieces": {"name": "cagents.pieces", "size": 10, "sha256": hash},
        "files": [{"path": "bin/cagents", "mode": 0o755, "size": 6, "sha256": hash,
                   "part": "base", "piece": {"offset": 0, "size": 4, "sha256": hash}}],
    });
    fs::write(folder.join(crate::install::LIST_NAME), list.to_string()).unwrap();
    name
}

#[test]
fn a_version_whose_folder_has_another_name_can_be_updated() {
    let directory = tempfile::tempdir().unwrap();
    let root = &directory.path().canonicalize().unwrap();
    install_tree(root, &["0.1.3"], "0.1.3");
    let older = root.join("versions/0.1.3/bin/cagents-ui");
    let version = crate::version();
    let kinds: [(&str, &[&str]); 2] = [
        ("", installed::PROGRAMS),
        ("-base", &["cagents", "cagentsd"]),
    ];
    for (suffix, programs) in kinds {
        let name = prepared_tree(root, version, suffix, programs);
        let folder = root.join("versions").join(&name);
        if suffix.is_empty() {
            installed::write_dictation_fixture(&folder.join("bin"));
        }
        fs::remove_file(root.join("current")).unwrap();
        std::os::unix::fs::symlink(format!("versions/{name}"), root.join("current")).unwrap();

        let cli = root.join("current/bin/cagents");
        let installation = Installation::from_executable(&cli).unwrap();
        assert_eq!(installation.version, version);
        assert_eq!(installation.root, folder);
        let layout = locate(&cli).unwrap();
        assert_eq!(layout.link().unwrap(), Path::new("versions").join(&name));
        assert_eq!(layout.validated_programs().unwrap(), programs);
        assert_eq!(served_version_root(&layout).unwrap(), folder);
        assert_eq!(version_named(root, &folder), Some(version));
        assert_eq!(version_named(&root.join("else"), &folder), None);
        // An older window learns of the newer one, unless it has none.
        assert_eq!(
            superseding_ui_from(&older),
            suffix.is_empty().then(|| folder.join("bin/cagents-ui"))
        );
        // The list says which programs that is; a list that is damaged is no
        // reason to stop knowing the version.
        fs::write(folder.join(crate::install::LIST_NAME), "{").unwrap();
        assert_eq!(locate(&cli).unwrap().version, version);
        fs::remove_file(folder.join("bin/cagentsd")).unwrap();
        assert!(locate(&cli).is_err());
    }
}

/// Builds complete installations and points `current` at `served`.
fn install_tree(root: &Path, versions: &[&str], served: &str) {
    fs::write(root.join(".cagents-install-root"), b"cagents install root").unwrap();
    for version in versions {
        let bin = root.join("versions").join(version).join("bin");
        fs::create_dir_all(&bin).unwrap();
        for name in ["cagents", "cagents-ui", "cagentsd"] {
            fs::write(bin.join(name), b"binary").unwrap();
        }
        installed::write_dictation_fixture(&bin);
    }
    std::os::unix::fs::symlink(
        root.join("versions").join(served),
        root.join("current-next"),
    )
    .unwrap();
    fs::rename(root.join("current-next"), root.join("current")).unwrap();
}

#[test]
fn only_macos_offers_a_newer_version_it_retains() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    // Installed 0.1.4, then rolled back to 0.1.3.
    install_tree(root, &["0.1.3", "0.1.4"], "0.1.3");
    let installation = Installation {
        prefix: root.to_path_buf(),
        root: root.join("versions/0.1.3"),
        version: "0.1.3".into(),
    };
    assert_eq!(
        offers_release(&installation, "0.1.4").unwrap(),
        cfg!(target_os = "macos")
    );
    assert!(offers_release(&installation, "0.1.5").unwrap());
    assert!(!offers_release(&installation, "0.1.3").unwrap());
}

#[test]
fn an_installed_ordinary_tree_is_not_offered_for_download_again() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    install_tree(root, &["0.1.3", "0.1.4", "0.1.5", "0.1.6"], "0.1.3");
    assert!(holds_installed_tree(root, "0.1.4"), "a withdrawn build");
    assert!(!holds_installed_tree(root, "0.1.7"));
    for (version, marker) in [
        ("0.1.5", RETAINED_CANDIDATE_MARKER),
        ("0.1.6", PREPARED_CANDIDATE_MARKER),
    ] {
        fs::write(root.join("versions").join(version).join(marker), b"{}").unwrap();
        assert!(
            !holds_installed_tree(root, version),
            "{marker}: installing again revalidates a candidate"
        );
    }
}

#[test]
fn a_failed_build_requires_a_later_matched_installation_to_be_superseded() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let old = "0.1.3+local.old";
    let current = "0.1.3+local.current";
    install_tree(root, &[old, current], current);
    let window = locate(&root.join("current/bin/cagents-ui")).unwrap();
    let owner = locate(&root.join("current/bin/cagentsd")).unwrap();
    let served = served_version_root(&window).unwrap();
    let mut job = UpdateJob {
        id: "historical-failure".into(),
        version: old.into(),
        phase: UpdatePhase::Failed,
        message: "installed daemon startup failed".into(),
        log_path: root.join(".update/historical-failure.log"),
        confirmation: None,
        refusal: None,
        in_flight: Vec::new(),
        recorded_by: None,
    };
    let superseded = |job: &UpdateJob, switched| {
        failed_job_is_superseded(job, &window, &served, Some(&owner), switched)
    };
    assert!(superseded(&job, true));
    assert!(
        !superseded(&job, false),
        "a rollback does not resolve its failure"
    );
    job.version = "0.1.4".into();
    assert!(
        !superseded(&job, true),
        "a failed newer release remains actionable"
    );
    job.version = current.into();
    assert!(
        !superseded(&job, true),
        "the running build can still have failed"
    );
    job.version = "0.1.4".into();
    fs::create_dir_all(root.join("versions/0.1.4/bin")).unwrap();
    assert!(
        superseded(&job, true),
        "a newer build withdrawn by selecting this one no longer applies"
    );
    assert!(!superseded(&job, false), "nor is a rollback a withdrawal");
    fs::write(
        root.join("versions/0.1.4").join(PREPARED_CANDIDATE_MARKER),
        b"{}",
    )
    .unwrap();
    assert!(
        !superseded(&job, true),
        "a candidate kept after its update failed was never withdrawn"
    );
    fs::create_dir(root.join("versions/0.1.4-0123456789ab")).unwrap();
    assert!(
        superseded(&job, true),
        "a build the service had prepared can be withdrawn too"
    );
    job.version = "0.1.5".into();
    assert!(!superseded(&job, true));
    job.version = "0.1.2".into();
    assert!(superseded(&job, true));
    job.version = "invalid".into();
    assert!(!superseded(&job, true));
    job.version = old.into();
    job.phase = UpdatePhase::Installing;
    assert!(!superseded(&job, true), "never filter a live operation");
    job.phase = UpdatePhase::Failed;
    assert!(!failed_job_is_superseded(
        &job, &window, &served, None, true
    ));
    let old_owner = locate(&root.join("versions").join(old).join("bin/cagentsd")).unwrap();
    assert!(!failed_job_is_superseded(
        &job,
        &window,
        &served,
        Some(&old_owner),
        true
    ));
    assert!(
        !failed_job_is_superseded(&job, &old_owner, &served, Some(&owner), true),
        "an old window still needs replacing"
    );
}

#[test]
fn a_failed_job_reached_its_target_only_when_this_build_serves_it() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let old = "0.1.3+local.e8bbb84f2";
    let target = "0.2.2";
    install_tree(root, &[old, target], target);
    let window = locate(&root.join("current/bin/cagents-ui")).unwrap();
    let owner = locate(&root.join("current/bin/cagentsd")).unwrap();
    let old_owner = locate(&root.join("versions").join(old).join("bin/cagentsd")).unwrap();
    let served = served_version_root(&window).unwrap();
    let mut job = UpdateJob {
        id: "late-successor-check".into(),
        version: target.into(),
        phase: UpdatePhase::Failed,
        message: "could not configure the daemon connection".into(),
        log_path: root.join(".update/late-successor-check.log"),
        confirmation: None,
        refusal: None,
        in_flight: Vec::new(),
        recorded_by: None,
    };
    assert!(failed_job_reached_its_target(
        &job,
        &window,
        &served,
        Some(&owner)
    ));
    assert!(
        !failed_job_reached_its_target(&job, &window, &served, Some(&old_owner)),
        "the previous daemon still serving is an unresolved replacement"
    );
    assert!(!failed_job_reached_its_target(&job, &window, &served, None));
    let old_window = locate(&root.join("versions").join(old).join("bin/cagents-ui")).unwrap();
    assert!(
        !failed_job_reached_its_target(&job, &old_window, &served, Some(&owner)),
        "a window of another build is not the target"
    );
    job.phase = UpdatePhase::Installing;
    assert!(
        !failed_job_reached_its_target(&job, &window, &served, Some(&owner)),
        "never filter a live operation"
    );
    job.phase = UpdatePhase::Failed;
    job.version = "0.2.3".into();
    assert!(!failed_job_reached_its_target(
        &job,
        &window,
        &served,
        Some(&owner)
    ));
}

#[test]
fn a_window_left_behind_by_an_install_finds_the_installed_ui() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    install_tree(root, &["0.1.0", "0.2.0+local.abc"], "0.1.0");
    let running = root.join("versions/0.1.0/bin/cagents-ui");
    assert_eq!(superseding_ui_from(&running), None);

    install_tree(root, &[], "0.2.0+local.abc");
    assert_eq!(
        superseding_ui_from(&running),
        Some(
            root.canonicalize()
                .unwrap()
                .join("versions/0.2.0+local.abc/bin/cagents-ui")
        ),
        "a local install is still an install, and the running window is still stale"
    );

    // Going back leaves `current` as it is for the first minute.
    let left = serde_json::json!({
        "failed": [{"tree": "0.2.0+local.abc", "version": "0.2.0", "reason": "", "at": 1}],
    });
    fs::write(root.join("state.json"), left.to_string()).unwrap();
    assert_eq!(superseding_ui_from(&running), None);
    fs::remove_file(root.join("state.json")).unwrap();
    assert!(superseding_ui_from(&running).is_some());

    // Half of a version directory cannot host a window: its daemon or CLI
    // would come from somewhere else.
    fs::remove_file(root.join("versions/0.2.0+local.abc/bin/cagentsd")).unwrap();
    assert_eq!(superseding_ui_from(&running), None);

    // Nor can a complete tree that belongs to some other installation:
    // reopening the windows there would abandon this one.
    let elsewhere = tempfile::tempdir().unwrap();
    install_tree(elsewhere.path(), &["0.3.0"], "0.3.0");
    fs::remove_file(root.join("current")).unwrap();
    std::os::unix::fs::symlink(
        elsewhere.path().join("versions/0.3.0"),
        root.join("current"),
    )
    .unwrap();
    assert_eq!(superseding_ui_from(&running), None);
}

#[test]
fn a_source_build_is_never_superseded_by_a_directory_beside_it() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    install_tree(root, &["0.1.0"], "0.1.0");
    for relative in ["target/dev-runtime/cagents-ui", "usr/bin/cagents-ui"] {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"binary").unwrap();
        assert_eq!(superseding_ui_from(&path), None);
    }
}

#[test]
fn concurrent_apply_lease_survives_parent_handle_and_excludes_duplicates() {
    let root = tempfile::tempdir().unwrap();
    let first = acquire_lock(root.path()).unwrap();
    // The parent deliberately hands the shared description to the worker.
    let parent = first.into_file();
    let inherited = crate::instance::owned_file_lock(
        parent.try_clone().unwrap(),
        libc::LOCK_EX | libc::LOCK_NB,
    )
    .unwrap();
    let unrelated_fork = parent.try_clone().unwrap();
    assert!(matches!(acquire_lock(root.path()), Err(UpdateError::Busy)));
    drop(parent);
    assert!(matches!(acquire_lock(root.path()), Err(UpdateError::Busy)));
    drop(inherited);
    let next = acquire_lock(root.path()).unwrap();
    drop(unrelated_fork);
    assert!(matches!(acquire_lock(root.path()), Err(UpdateError::Busy)));
    drop(next);
}

#[test]
fn unsafe_update_directory_and_symlink_lock_are_rejected() {
    let root = tempfile::tempdir().unwrap();
    let installation = Installation {
        prefix: root.path().into(),
        root: root.path().join("versions/1.0.0"),
        version: "1.0.0".into(),
    };
    fs::create_dir(root.path().join(".update")).unwrap();
    fs::set_permissions(
        root.path().join(".update"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    assert!(installation.state_dir().is_err());
    let destination = root.path().join("destination");
    fs::write(&destination, b"untouched").unwrap();
    std::os::unix::fs::symlink(&destination, root.path().join("lock")).unwrap();
    assert!(acquire_lock(root.path()).is_err());
    assert_eq!(fs::read(destination).unwrap(), b"untouched");
}
#[test]
fn completion_message_preserves_the_handoff_outcome() {
    let job = UpdateJob {
        id: uuid::Uuid::new_v4().to_string(),
        version: "new".into(),
        phase: UpdatePhase::Complete,
        message: String::new(),
        log_path: PathBuf::new(),
        confirmation: None,
        refusal: None,
        in_flight: Vec::new(),
        recorded_by: None,
    };
    assert_eq!(
        completion_message(
            &Ok(Completion {
                handoff: Handoff::NoDaemon,
                pane_notes: None
            }),
            &job,
            false,
        ),
        NO_DAEMON_INSTALLED
    );
    assert_eq!(
        completion_message(
            &Ok(Completion {
                handoff: Handoff::Served,
                pane_notes: None
            }),
            &job,
            false,
        ),
        format!("Updated to cagents {}", job.version)
    );
}

#[cfg(feature = "host")]
#[test]
fn startup_failure_is_persisted_before_releasing_the_handoff() {
    use crate::daemon::{HostLease, RuntimePaths, lease_handoff::LeaseHandoff};
    if !crate::daemon::isolated_handoff_coordinator() {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("daemon");
    let paths = RuntimePaths {
        socket: directory.join(crate::terminal_ipc::SOCKET_FILE_NAME),
        lock: directory.join("cagentsd.lock"),
        directory,
    };
    let proof = crate::model::HostSessionProof {
        host_session_id: crate::model::HostSessionId::new("handoff-failure"),
        boot_id: crate::model::BootId::new("handoff-failure"),
        host_incarnation: crate::model::HostIncarnation::new("handoff-failure"),
    };
    drop(HostLease::acquire(&paths, &proof).unwrap());
    let mut handoff = Some(LeaseHandoff::wait(&paths, std::process::id()).unwrap());
    let mut job = UpdateJob {
        id: uuid::Uuid::new_v4().to_string(),
        version: "new".into(),
        phase: UpdatePhase::Installing,
        message: String::new(),
        log_path: root.path().join("worker.log"),
        confirmation: None,
        refusal: None,
        in_flight: Vec::new(),
        recorded_by: None,
    };
    let result = Err(invalid("the original startup failure"));
    // A failed status write must leave the reservation intact.
    assert!(
        record_handoff_failure(
            &root.path().join("missing"),
            &mut job,
            &result,
            &mut handoff,
            "",
            "",
        )
        .is_err()
    );
    assert!(handoff.is_some());
    assert!(HostLease::is_held(&paths).unwrap());
    record_handoff_failure(root.path(), &mut job, &result, &mut handoff, "", "").unwrap();
    let persisted: UpdateJob =
        serde_json::from_slice(&fs::read(root.path().join("status.json")).unwrap()).unwrap();
    assert_eq!(persisted.phase, UpdatePhase::Failed);
    assert_eq!(persisted.message, "the original startup failure");
    assert!(handoff.is_none());
    assert!(!HostLease::is_held(&paths).unwrap());
}
#[cfg(feature = "host")]
#[test]
fn transferred_lease_skips_source_prepare_and_survives_installer_start_failure() {
    use crate::daemon::{HostLease, RuntimePaths, lease_handoff::LeaseHandoff};
    const MODE: &str = "CAGENTS_TEST_HEADLESS_RECOVERY";
    const TEST: &str = "update::tests::transferred_lease_skips_source_prepare_and_survives_installer_start_failure";
    if std::env::var_os(MODE).is_none() {
        for failure in [
            "reserved-start-failure",
            "installer-success-daemon-exited",
            "shutdown-requested-without-reservation",
            "start-exit-zero-without-service",
            "ready-missing-terminal",
            "retained-listener",
            "prepared-target-handoff",
            "recovery-recording-failure",
            "start-nonzero-with-service",
            "first-start-failed-without-source",
            "reopened-window-starts-daemon",
            "absent-source-with-prepared-checkpoint",
            "successor-mismatch",
            #[cfg(target_os = "linux")]
            "selected-candidate-probe-timeout",
        ] {
            // A retained Prepared checkpoint belongs to this one case;
            // later cases must not consume or remove another case's state.
            let isolated = tempfile::tempdir().unwrap();
            let runtime = isolated.path().join("runtime");
            fs::create_dir(&runtime).unwrap();
            fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture", "--test-threads=1"])
                .env(MODE, "worker")
                .env("CAGENTS_TEST_RECOVERY_FAILURE", failure)
                .env(
                    "CAGENTS_TEST_HEADLESS_EXEC",
                    std::env::current_exe().unwrap(),
                )
                .env("XDG_RUNTIME_DIR", &runtime)
                .env("XDG_DATA_HOME", isolated.path().join("data"))
                .env("XDG_CONFIG_HOME", isolated.path().join("config"))
                .env("XDG_STATE_HOME", isolated.path().join("state"))
                .env("XDG_CACHE_HOME", isolated.path().join("cache"))
                .env("HOME", isolated.path())
                .env(
                    crate::install_guard::INSTALL_CANDIDATE_DAEMON_ENV,
                    "/stale/cagentsd",
                )
                .output()
                .unwrap();
            assert!(output.status.success(), "{failure}: {output:?}");
            if failure == "selected-candidate-probe-timeout" {
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert!(stderr.contains("the capability check failed"), "{stderr}");
                assert!(stderr.contains("timed out"), "{stderr}");
            }
        }
        return;
    }
    if std::env::var(MODE).unwrap() == "target-verifier" {
        let census = PathBuf::from(std::env::var_os("CAGENTS_TEST_VERIFIER_CENSUS").unwrap());
        let outcome = PathBuf::from(std::env::var_os("CAGENTS_TEST_VERIFIER_OUTCOME").unwrap());
        let root = PathBuf::from(std::env::var_os("CAGENTS_TEST_HEADLESS_ROOT").unwrap());
        if recovery::verify_file(&census, &outcome, false, false, false, false).is_ok() {
            fs::write(root.join("candidate-verifier-answered"), b"ready").unwrap();
        } else {
            std::process::exit(1);
        }
        return;
    }
    if std::env::var(MODE).unwrap() == "daemon" {
        // Exercise the real admission barrier while the worker still owns
        // the update fence. Recovery has to inherit that exact authority.
        let _admission = crate::instance::DaemonAdmissionGuard::acquire().unwrap();
        let root = PathBuf::from(std::env::var_os("CAGENTS_TEST_HEADLESS_ROOT").unwrap());
        let paths = RuntimePaths::discover().unwrap();
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&paths.lock)
            .unwrap();
        assert_eq!(
            unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        let proof = crate::model::HostSessionProof {
            host_session_id: crate::model::HostSessionId::new("recovered-fixture"),
            boot_id: crate::daemon::read_boot_id().unwrap(),
            host_incarnation: crate::model::HostIncarnation::new("recovered-fixture"),
        };
        fs::write(
            &paths.lock,
            serde_json::to_vec(&serde_json::json!({"pid":std::process::id(),"proof":proof}))
                .unwrap(),
        )
        .unwrap();
        let socket = crate::descriptor::bind(&paths.socket).unwrap();
        socket.set_nonblocking(true).unwrap();
        fs::set_permissions(&paths.socket, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(root.join("daemon-ready"), b"listener").unwrap();
        use crate::terminal_ipc::{
            ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ServerEnvelope, ServerMessage,
            ServerResponse, StartupState, read_frame, write_frame,
        };
        while !root.join("daemon-exit").exists() {
            let (mut stream, _) = match crate::descriptor::accept(&socket) {
                Ok(c) => c,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(e) => panic!("{e}"),
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            while let Ok(Some(envelope)) = read_frame::<ClientEnvelope>(&mut stream) {
                let response = match envelope.request {
                    ClientRequest::Connect { .. } => ServerResponse::Connected {
                        proof: proof.clone(),
                        resumed: vec![],
                    },
                    ClientRequest::ShutdownV1 {
                        version: crate::terminal_ipc::SHUTDOWN_VERSION,
                        operation: crate::terminal_ipc::ShutdownOperation::Preflight,
                    } => {
                        ServerResponse::ShutdownPreflight(crate::terminal_ipc::ShutdownPreflight {
                            capability: crate::terminal_ipc::ShutdownCapability {
                                proof: proof.clone(),
                                token: "fixture-inventory-fence".into(),
                                inventory_generation: 0,
                                live_terminals: 0,
                                background_subagents: 0,
                                background_identity: String::new(),
                                expires_at_unix_ms: i64::MAX,
                            },
                        })
                    }
                    ClientRequest::StartupState => ServerResponse::StartupState(
                        if std::env::var("CAGENTS_TEST_RECOVERY_FAILURE").unwrap()
                            == "retained-listener"
                        {
                            StartupState::Retained {
                                detail: "retained test ownership".into(),
                            }
                        } else {
                            StartupState::Ready
                        },
                    ),
                    ClientRequest::ListPage { after: None } => ServerResponse::ListedPage {
                        terminals: vec![],
                        complete: true,
                    },
                    ClientRequest::ChatList => ServerResponse::ChatListed { sessions: vec![] },
                    ClientRequest::ReadWorkspaceMetadata {
                        query: crate::workspace_model::metadata::Query::Identity,
                    } => ServerResponse::WorkspaceMetadata(
                        crate::workspace_model::metadata::Reply::Identity(uuid::Uuid::from_u128(1)),
                    ),
                    _ => panic!("unexpected verification request"),
                };
                if write_frame(
                    &mut stream,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(envelope.request_id),
                        proof: proof.clone(),
                        message: ServerMessage::Response { response },
                    },
                )
                .is_err()
                {
                    break;
                }
            }
        }
        crate::daemon::shut_down_test_listener(socket);
        return;
    }
    let guard = crate::instance::UiUpdateGuard::acquire().unwrap();
    // Recovery commands name the candidate by its physical install path.
    let root = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    let paths = RuntimePaths::discover().unwrap();
    let proof = crate::model::HostSessionProof {
        host_session_id: crate::model::HostSessionId::new("headless-recovery"),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: crate::model::HostIncarnation::new("headless-recovery"),
    };
    drop(HostLease::acquire(&paths, &proof).unwrap());
    let failure = std::env::var("CAGENTS_TEST_RECOVERY_FAILURE").unwrap();
    let mut lease = matches!(
        failure.as_str(),
        "reserved-start-failure" | "prepared-target-handoff"
    )
    .then(|| LeaseHandoff::wait(&paths, std::process::id()).unwrap());
    let installation = Installation {
        prefix: root.path().into(),
        root: root.path().join("versions/old"),
        version: "old".into(),
    };
    let selected = if failure == "selected-candidate-probe-timeout" {
        "versions/new"
    } else {
        "versions/old"
    };
    let bin = root.path().join(selected).join("bin");
    fs::create_dir_all(&bin).unwrap();
    // Model the installer's restored pointer after a pre-start failure.
    // There are no UI windows to start a daemon on the worker's behalf.
    std::os::unix::fs::symlink(selected, root.path().join("current")).unwrap();
    let script = r#"#!/usr/bin/python3
import json, os, pathlib, subprocess, sys, time
root = pathlib.Path(__file__).resolve().parents[3]
if sys.argv[1:4] == ['--no-start', 'daemon', 'verify-update-census']:
    _, _, _, _, census_flag, census, outcome_flag, outcome = sys.argv
    assert (census_flag, outcome_flag) == ('--census', '--outcome')
    os.environ['CAGENTS_TEST_HEADLESS_RECOVERY']='target-verifier'
    os.environ['CAGENTS_TEST_HEADLESS_ROOT']=str(root)
    os.environ['CAGENTS_TEST_VERIFIER_CENSUS']=census
    os.environ['CAGENTS_TEST_VERIFIER_OUTCOME']=outcome
    executable=os.environ['CAGENTS_TEST_HEADLESS_EXEC']
    os.execv(executable, [executable, '--exact',
        'update::tests::transferred_lease_skips_source_prepare_and_survives_installer_start_failure',
        '--nocapture', '--test-threads=1'])
if os.environ['CAGENTS_TEST_RECOVERY_FAILURE']=='selected-candidate-probe-timeout':
    assert 'CAGENTS_INSTALL_CANDIDATE_DAEMON' not in os.environ
    if sys.argv[1:] == ['daemon', 'start', '--help']:
        with (root/'probe-attempts').open('a') as f: f.write('probe\n')
        time.sleep(60)
        sys.exit(1)
assert sys.argv[1:] == ['daemon','start']  # No second source prepare.
with (root/'start-attempts').open('a') as f: f.write('attempt\n')
if os.environ['CAGENTS_TEST_RECOVERY_FAILURE']=='start-exit-zero-without-service': sys.exit(0)
assert 'CAGENTS_DAEMON_LEASE_FD' not in os.environ
assert not pathlib.Path('/proc/self/fd/199').exists()
if os.environ['CAGENTS_TEST_RECOVERY_FAILURE']!='recovery-recording-failure':
    expected = 'Installing' if os.environ['CAGENTS_TEST_RECOVERY_FAILURE'] in ('installer-success-daemon-exited', 'reopened-window-starts-daemon', 'successor-mismatch') else 'Failed'
    assert json.loads((root/'status.json').read_text())['phase'] == expected
os.environ['CAGENTS_TEST_HEADLESS_RECOVERY']='daemon'
os.environ['CAGENTS_TEST_HEADLESS_ROOT']=str(root)
child = subprocess.Popen([os.environ['CAGENTS_TEST_HEADLESS_EXEC'], '--exact',
    'update::tests::transferred_lease_skips_source_prepare_and_survives_installer_start_failure',
    '--nocapture', '--test-threads=1'],
    pass_fds=(int(os.environ['CAGENTS_UI_UPDATE_GUARD_FD']),),
    stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=None)
while not (root/'daemon-ready').exists():
    if child.poll() is not None: sys.exit(1)
    time.sleep(.005)
if os.environ['CAGENTS_TEST_RECOVERY_FAILURE']=='start-nonzero-with-service': sys.exit(1)
"#;
    fs::write(bin.join("cagents"), script).unwrap();
    fs::set_permissions(bin.join("cagents"), fs::Permissions::from_mode(0o700)).unwrap();
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::write(self.0.join("daemon-exit"), b"exit");
        }
    }
    let _cleanup = Cleanup(root.path().to_owned());
    let mut job = UpdateJob {
        id: uuid::Uuid::new_v4().to_string(),
        version: "new".into(),
        phase: UpdatePhase::Installing,
        message: String::new(),
        log_path: root.path().join("worker.log"),
        confirmation: None,
        refusal: None,
        in_flight: Vec::new(),
        recorded_by: None,
    };
    let census: recovery::Census=serde_json::from_value(serde_json::json!({"version":1,"transaction":job.id,"source":proof,"terminals":[],"chats":[]})).unwrap();
    let census = if matches!(
        failure.as_str(),
        "ready-missing-terminal" | "prepared-target-handoff"
    ) {
        let mut missing = crate::terminal_ipc::TerminalDescriptor::relaunchable(
            crate::model::TerminalId::new(),
            crate::model::LaunchRecipe {
                program: "/bin/sh".into(),
                arguments: vec![],
                working_directory: "/private".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            None,
        );
        if failure == "prepared-target-handoff" {
            missing.session.continuity = crate::model::TerminalContinuity::Live {
                host_session_id: proof.host_session_id.clone(),
                boot_id: proof.boot_id.clone(),
                host_incarnation: proof.host_incarnation.clone(),
            };
        }
        serde_json::from_value(serde_json::json!({"version":1,"transaction":job.id,"source":proof,"terminals":[missing.session],"chats":[]})).unwrap()
    } else {
        census
    };
    let without_source = matches!(
        failure.as_str(),
        "first-start-failed-without-source"
            | "reopened-window-starts-daemon"
            | "absent-source-with-prepared-checkpoint"
    );
    let census = if without_source {
        serde_json::from_value(serde_json::json!({"version":1,"transaction":job.id,"source":null,"terminals":[],"chats":[]})).unwrap()
    } else {
        census
    };
    census
        .save(&recovery::census_path(root.path(), &job.id))
        .unwrap();
    let context = recovery::Context {
        shutdown_requested: !without_source,
        census: Some(census),
    };
    let prepared = if matches!(
        failure.as_str(),
        "prepared-target-handoff" | "absent-source-with-prepared-checkpoint"
    ) {
        let store = crate::upgrade::handoff::Store::discover().unwrap();
        store
            .save(&crate::upgrade::handoff::Checkpoint::new(
                proof.clone(),
                vec![],
                vec![],
                vec![],
            ))
            .unwrap();
        Some((store.path.clone(), fs::read(&store.path).unwrap()))
    } else {
        None
    };
    if failure == "prepared-target-handoff" {
        // Model a retry after an older worker left only its private job
        // census. Resolve it through exact request/source bindings, before
        // any empty-source capture can replace the scope.
        let bin = root.path().join("versions/new/bin");
        fs::create_dir_all(&bin).unwrap();
        for executable in ["cagents", "cagentsd", "cagents-ui"] {
            fs::write(bin.join(executable), b"retained matched fixture").unwrap();
        }
        fs::write(
            root.path().join(".cagents-install-root"),
            b"cagents install root\n",
        )
        .unwrap();
        let state = Installation {
            prefix: root.path().into(),
            root: root.path().join("versions/new"),
            version: "new".into(),
        }
        .state_dir()
        .unwrap();
        context
            .census
            .as_ref()
            .unwrap()
            .save(&recovery::census_path(&state, &job.id))
            .unwrap();
        let request = private_create(&state.join(format!("{}.request", job.id))).unwrap();
        serde_json::to_writer(
            &request,
            &UpdateRequest::Installed {
                root: root.path().join("versions/old"),
            },
        )
        .unwrap();
        write_job(&state, &job).unwrap();
        assert!(matches!(
            inspect_pending_recovery(&bin.join("cagents"), None),
            Err(UpdateError::Invalid(_))
        ));
        assert!(
            !crate::upgrade::recovery::PendingRecovery::inspect()
                .unwrap()
                .unwrap()
                .original_census_complete
        );
        request.set_len(0).unwrap();
        use std::io::Seek;
        let mut request = request;
        request.rewind().unwrap();
        serde_json::to_writer(
            request,
            &UpdateRequest::Installed {
                root: root.path().join("versions/new"),
            },
        )
        .unwrap();
        write_job(&state, &job).unwrap();
        let before = crate::upgrade::recovery::PendingRecovery::inspect()
            .unwrap()
            .unwrap();
        assert!(!before.original_census_complete);
        assert!(matches!(
            inspect_pending_recovery(&bin.join("cagents"), None),
            Err(UpdateError::TargetRecoveryRequired(_))
        ));
        let pending = crate::upgrade::recovery::PendingRecovery::inspect()
            .unwrap()
            .unwrap();
        assert!(pending.original_census_complete);
        let recovered =
            recovery::Census::from_pending(uuid::Uuid::new_v4().to_string(), &pending).unwrap();
        let value = serde_json::to_value(recovered).unwrap();
        assert_eq!(value["source"], serde_json::to_value(&proof).unwrap());
        assert_eq!(value["terminals"].as_array().unwrap().len(), 1);
    }
    if failure == "recovery-recording-failure" {
        fs::create_dir(root.path().join("status.json")).unwrap();
        fs::create_dir(recovery::outcome_path(root.path(), &job.id)).unwrap();
        #[cfg(target_os = "linux")]
        {
            // The worker can only verify the candidate through its
            // matched CLI, as when the target speaks a newer wire. Make
            // the canonical outcome path unwritable without breaking
            // the daemon's authenticated, generation-bracketed census.
            let target = root.path().join("versions/new/bin/cagents");
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::write(&target, script).unwrap();
            fs::set_permissions(target, fs::Permissions::from_mode(0o700)).unwrap();
        }
    }
    let mut installer_result = if matches!(
        failure.as_str(),
        "installer-success-daemon-exited"
            | "first-start-failed-without-source"
            | "reopened-window-starts-daemon"
            | "successor-mismatch"
    ) {
        write_job(root.path(), &job).unwrap();
        Ok(())
    } else {
        Err(invalid(failure.clone()))
    };
    let mut survivors = floor::Survivors::default();
    if failure == "successor-mismatch" {
        // The fixture daemon is this test executable, never the
        // selected successor's.
        survivors
            .authorize_successor(&root.path().join("versions/new/bin/cagentsd"), None, None)
            .unwrap();
    }
    let settled = finish_handoff(
        &installation,
        root.path(),
        &mut job,
        &mut installer_result,
        &mut lease,
        &context,
        &mut survivors,
        &guard,
    );
    if matches!(
        failure.as_str(),
        "first-start-failed-without-source" | "reopened-window-starts-daemon"
    ) {
        assert!(settled.is_ok(), "{settled:?}");
        assert!(matches!(settled, Ok(Handoff::NoDaemon)), "{settled:?}");
        assert_eq!(job.message, NO_DAEMON_INSTALLED);
        assert!(!root.path().join("start-attempts").exists());
        let receipt: recovery::Receipt = serde_json::from_slice(
            &fs::read(recovery::outcome_path(root.path(), &job.id)).unwrap(),
        )
        .unwrap();
        assert!(matches!(receipt.outcome, recovery::Outcome::NoSource));
        assert!(!receipt.usable());
        let reopened_window = failure == "reopened-window-starts-daemon";
        if reopened_window {
            // Model the daemon start performed by a reopened UI, using
            // the private fixture service without opening a native window.
            let mut reopen = Command::new(bin.join("cagents"));
            reopen.args(["daemon", "start"]);
            guard.inherit_for_install(&mut reopen).unwrap();
            assert!(reopen.status().unwrap().success());
            assert!(HostLease::is_held(&paths).unwrap());
        }
        let target = installation.target(&job);
        let handoff = settled.and_then(|_| {
            verify_reopened_service(&context, root.path(), &target, &job, None, true)
        });
        let final_result =
            finish_reopening_windows(root.path(), &mut job, installer_result, handoff, Ok(None));
        finish_worker(root.path(), &mut job, final_result, &mut survivors).unwrap();
        let persisted: UpdateJob =
            serde_json::from_slice(&fs::read(root.path().join("status.json")).unwrap()).unwrap();
        assert_eq!(persisted.phase, UpdatePhase::Complete);
        assert_eq!(
            persisted.message,
            if reopened_window {
                format!("Updated to cagents {}", job.version)
            } else {
                NO_DAEMON_INSTALLED.into()
            }
        );
        if reopened_window {
            fs::write(root.path().join("daemon-exit"), b"exit").unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while HostLease::is_held(&paths).unwrap() {
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(5));
            }
        } else {
            assert!(!HostLease::is_held(&paths).unwrap());
            assert!(!root.path().join("start-attempts").exists());
        }
        return;
    }
    if let Some((path, bytes)) = prepared {
        if failure == "absent-source-with-prepared-checkpoint" {
            assert!(settled.is_err());
            assert_ne!(job.message, NO_DAEMON_INSTALLED);
            assert!(!root.path().join("start-attempts").exists());
            assert_eq!(fs::read(path).unwrap(), bytes);
            return;
        }
        let Err(UpdateError::TargetRecoveryRequired(required)) = settled else {
            panic!("Expected typed target recovery, got {settled:?}");
        };
        let command = required.recovery_command.unwrap();
        assert!(
            command.contains(
                &root
                    .path()
                    .join("versions/new/bin/cagents")
                    .display()
                    .to_string()
            )
        );
        assert!(command.contains("daemon recover-update --checkpoint"));
        assert!(command.contains("--yes"));
        assert!(
            job.message.starts_with(failure.as_str()),
            "the cause must lead the target-recovery report: {}",
            job.message
        );
        assert_eq!(fs::read(path).unwrap(), bytes);
        assert!(
            lease.is_none(),
            "the explicit recovery command needs a fresh lease"
        );
        drop(
            LeaseHandoff::try_acquire(&paths)
                .unwrap()
                .expect("the failed worker must release its reservation before target recovery"),
        );
        assert!(!root.path().join("start-attempts").exists());
        // A retry must retain the pending source scope before looking at
        // the empty socket. No fresh empty census or worker is created.
        let retry = root.path().join("retry-census.json");
        assert!(matches!(
            recovery::capture_file_with_candidate(
                &retry,
                Some(&root.path().join("versions/new/bin/cagents"))
            ),
            Err(UpdateError::TargetRecoveryRequired(_))
        ));
        assert!(!retry.exists());
        // Retry entrypoints can run the old UI, old CLI, or a temporary
        // installer coordinator. Only the retained request chooses target.
        let old_bin = root.path().join("versions/old/bin");
        fs::create_dir_all(&old_bin).unwrap();
        for executable in ["cagents", "cagentsd", "cagents-ui"] {
            fs::write(old_bin.join(executable), b"old matched fixture").unwrap();
        }
        for caller in [old_bin.join("cagents-ui"), old_bin.join("cagents")] {
            let Err(UpdateError::TargetRecoveryRequired(required)) =
                recovery::inspect_pending_caller(&caller)
            else {
                panic!("old caller must resolve the retained job target")
            };
            let command = required.recovery_command.unwrap();
            assert!(command.starts_with(&format!(
                "'{}' --no-start daemon recover-update",
                root.path().join("versions/new/bin/cagents").display()
            )));
            assert!(!command.contains("versions/old"));
            assert!(!command.contains("cagents-ui"));
        }
        // A new, non-original census must not rebind the complete capture
        // or turn an actionable recovery into a dead-end mismatch.
        let state = root.path().join(".update");
        let bin = root.path().join("versions/new/bin");
        let pending = crate::upgrade::recovery::PendingRecovery::inspect()
            .unwrap()
            .unwrap();
        let non_original = root.path().join("non-original-census.json");
        let mut different: serde_json::Value =
            serde_json::from_slice(&fs::read(recovery::census_path(&state, &job.id)).unwrap())
                .unwrap();
        different["transaction"] = serde_json::json!(uuid::Uuid::new_v4().to_string());
        different["terminals"] = serde_json::json!([]);
        let different: recovery::Census = serde_json::from_value(different).unwrap();
        different.save(&non_original).unwrap();
        let Err(UpdateError::TargetRecoveryRequired(required)) =
            inspect_pending_recovery(&bin.join("cagents"), Some(&non_original))
        else {
            panic!("complete pending scope must remain actionable")
        };
        assert!(
            !required
                .recovery_command
                .unwrap()
                .contains("non-original-census")
        );
        let preserved = crate::upgrade::recovery::PendingRecovery::inspect()
            .unwrap()
            .unwrap();
        assert_eq!(preserved.census, pending.census);
        assert_eq!(
            fs::read(crate::upgrade::handoff::Store::discover().unwrap().path).unwrap(),
            bytes
        );
        assert!(matches!(
            // This fixture itself runs outside an installation. The public
            // entry cannot guess a target from its supplied UI path; the
            // managed old UI/CLI routes are exercised above.
            apply_installed(&root.path().join("versions/new/bin/cagents-ui")),
            Err(UpdateError::Invalid(_))
        ));
        let original = recovery::census_path(root.path(), &job.id);
        assert!(matches!(
            inspect_pending_recovery(
                &root.path().join("versions/new/bin/cagents"),
                Some(&original)
            ),
            Err(UpdateError::TargetRecoveryRequired(_))
        ));
        // Failed absence proof must invalidate an earlier NoSource
        // receipt instead of leaving a stale successful discriminator.
        let mut empty: serde_json::Value =
            serde_json::from_slice(&fs::read(&original).unwrap()).unwrap();
        empty["source"] = serde_json::Value::Null;
        empty["terminals"] = serde_json::json!([]);
        let empty_path = root.path().join("empty-census.json");
        let empty_census: recovery::Census = serde_json::from_value(empty).unwrap();
        empty_census.save(&empty_path).unwrap();
        let proof_path = root.path().join("absence-proof.json");
        fs::write(&proof_path, b"stale-no-source-receipt").unwrap();
        fs::set_permissions(&proof_path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(recovery::verify_file(&empty_path, &proof_path, false, false, true, true).is_err());
        let denied: recovery::Receipt =
            serde_json::from_slice(&fs::read(proof_path).unwrap()).unwrap();
        assert!(matches!(
            denied.outcome,
            recovery::Outcome::Unverified { .. }
        ));
        return;
    }
    let expected_failure = matches!(
        failure.as_str(),
        "start-exit-zero-without-service"
            | "ready-missing-terminal"
            | "retained-listener"
            | "recovery-recording-failure"
            | "start-nonzero-with-service"
    );
    assert_eq!(settled.is_err(), expected_failure, "{failure}: {settled:?}");
    if !expected_failure {
        assert!(matches!(settled, Ok(Handoff::Served)), "{settled:?}");
    }
    if failure == "successor-mismatch" {
        // The serving daemon failed the successor check after a clean
        // install. That fails the install, not the handoff: the worker
        // goes on to reopen windows from `current`, then reports it.
        let error = installer_result.as_ref().unwrap_err().to_string();
        assert!(
            error.contains("does not belong to the confirmed installation"),
            "{error}"
        );
        let persisted: UpdateJob =
            serde_json::from_slice(&fs::read(root.path().join("status.json")).unwrap()).unwrap();
        assert_eq!(persisted.phase, UpdatePhase::Failed);
        assert!(
            persisted.message.starts_with(&error),
            "{}",
            persisted.message
        );
        let final_result = finish_reopening_windows(
            root.path(),
            &mut job,
            installer_result,
            Ok(Handoff::Served),
            Ok(None),
        );
        finish_worker(root.path(), &mut job, final_result, &mut survivors).unwrap_err();
        let persisted: UpdateJob =
            serde_json::from_slice(&fs::read(root.path().join("status.json")).unwrap()).unwrap();
        assert_eq!(persisted.phase, UpdatePhase::Failed);
        assert!(
            persisted.message.starts_with(&error),
            "{}",
            persisted.message
        );
    }
    assert_eq!(
        fs::read_to_string(root.path().join("start-attempts")).unwrap(),
        "attempt\n"
    );
    if failure == "selected-candidate-probe-timeout" {
        assert_eq!(
            fs::read_to_string(root.path().join("probe-attempts")).unwrap(),
            "probe\n"
        );
    }
    if expected_failure {
        // The cause leads; recovery text follows it rather than replacing it.
        assert!(
            job.message.starts_with(failure.as_str()),
            "{failure}: {}",
            job.message
        );
        if failure == "recovery-recording-failure" {
            assert!(root.path().join("daemon-ready").exists());
            assert!(HostLease::is_held(&paths).unwrap());
            #[cfg(target_os = "linux")]
            assert!(root.path().join("candidate-verifier-answered").exists());
            let recording = recording_error_before_reopen(settled).unwrap();
            let Some(error @ UpdateError::RecoveryUnrecorded { .. }) = recording else {
                panic!("Ready verification must survive the failed receipt write: {recording:?}");
            };
            let message = error.to_string();
            assert!(message.contains("inventory was verified"));
            assert!(message.contains("could not record recovery"));
            assert!(!message.contains("unverified"));
            assert!(message.contains("--no-start daemon status"));
            assert!(matches!(
                finish_reopening_windows(
                    root.path(),
                    &mut job,
                    Ok(()),
                    Err(error),
                    Ok(Some("fixture window reported ready".to_owned())),
                ),
                Err(UpdateError::RecoveryUnrecorded { .. })
            ));
        } else if failure == "start-nonzero-with-service" {
            assert!(root.path().join("daemon-ready").exists());
            assert!(job.message.contains("inventory was verified"));
            assert!(job.message.contains("startup command reported failure"));
        } else {
            assert!(job.message.contains("unverified"));
        }
        assert!(job.message.contains("--no-start daemon status"));
        fs::write(root.path().join("daemon-exit"), b"exit").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while HostLease::is_held(&paths).unwrap() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        return;
    }
    assert!(lease.is_none());
    assert!(root.path().join("daemon-ready").exists());
    assert!(std::os::unix::net::UnixStream::connect(&paths.socket).is_ok());
    assert!(
        HostLease::is_held(&paths).unwrap(),
        "worker must recover without windows"
    );
    fs::write(root.path().join("daemon-exit"), b"exit").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while HostLease::is_held(&paths).unwrap() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(feature = "host")]
#[test]
fn handoff_reports_an_exited_source_with_a_leaked_lock_description() {
    use crate::daemon::{RuntimePaths, lease_handoff::HandoffSource};
    use std::io::BufRead;
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("daemon");
    fs::create_dir(&directory).unwrap();
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
    let paths = RuntimePaths {
        socket: directory.join(crate::terminal_ipc::SOCKET_FILE_NAME),
        lock: directory.join("cagentsd.lock"),
        directory,
    };
    let proof = crate::model::HostSessionProof {
        host_session_id: crate::model::HostSessionId::new("leaked-handoff"),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: crate::model::HostIncarnation::new("leaked-handoff"),
    };
    let mut daemon = Command::new("python3")
        .args([
            "-c",
            r#"
import fcntl, json, os, subprocess, sys
lock = open(sys.argv[1], 'w+')
os.chmod(sys.argv[1], 0o600)
fcntl.flock(lock, fcntl.LOCK_EX)
json.dump({'pid':os.getpid(), 'proof':json.loads(sys.argv[2])}, lock)
lock.flush()
# Model an accidentally inherited copy after the serving process exits.
leak = subprocess.Popen(['/bin/sleep', '30'], pass_fds=(lock.fileno(),),
                        stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
print(leak.pid, flush=True)
sys.stdin.buffer.read(1)
"#,
        ])
        .arg(&paths.lock)
        .arg(serde_json::to_string(&proof).unwrap())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut ready = String::new();
    io::BufReader::new(daemon.stdout.take().unwrap())
        .read_line(&mut ready)
        .unwrap();
    let leaked_pid: u32 = ready.trim().parse().unwrap();
    let source = HandoffSource::pin(&paths, &proof).unwrap();
    // Pin the deliberate leak before allowing the original daemon to exit.
    struct Leak(crate::pinned_process::PinnedProcess);
    impl Drop for Leak {
        fn drop(&mut self) {
            // The exact fixture process is pinned, never looked up again.
            let _ = self.0.signal(libc::SIGKILL);
        }
    }
    let leak = Leak(crate::pinned_process::PinnedProcess::open(leaked_pid).unwrap());
    daemon.stdin.take().unwrap().write_all(b"x").unwrap();
    assert!(daemon.wait().unwrap().success());
    let state = root.path().to_owned();
    let mut job = UpdateJob {
        id: uuid::Uuid::new_v4().to_string(),
        version: "new".into(),
        phase: UpdatePhase::Installing,
        message: String::new(),
        log_path: state.join("worker.log"),
        confirmation: None,
        refusal: None,
        in_flight: Vec::new(),
        recorded_by: None,
    };
    let (send, recv) = std::sync::mpsc::sync_channel(1);
    let monitor = thread::spawn(move || {
        let _ = send.send(wait_daemon_stopped(paths, source, &state, &mut job));
    });
    let result = recv.recv_timeout(Duration::from_secs(10));
    drop(leak); // Also releases a broken monitor before joining its thread.
    monitor.join().unwrap();
    let error = result
        .expect("a dead source must not wait forever")
        .err()
        .expect("a leaked lock is not a completed handoff")
        .to_string();
    assert_eq!(error, handoff::SERVICE_NOT_STOPPED);
}
#[test]
fn first_terminal_failure_preserves_the_exact_stop_report() {
    let directory = tempfile::tempdir().unwrap();
    let mut job = UpdateJob {
        id: uuid::Uuid::new_v4().to_string(),
        version: "new".into(),
        phase: UpdatePhase::Installing,
        message: String::new(),
        log_path: directory.path().join("worker.log"),
        confirmation: None,
        refusal: None,
        in_flight: Vec::new(),
        recorded_by: None,
    };
    let report = concat!(
        "\nThe background service accepted the stop.\n",
        "Ended or stopped:\n",
        "  build · alpha: screen and directory kept; press Restart in the pane\n",
        "  review · beta: press Resume in the pane\n",
    );
    let mut handoff = None;
    record_handoff_failure(
        directory.path(),
        &mut job,
        &Err(invalid("The installer failed")),
        &mut handoff,
        report,
        "",
    )
    .unwrap();

    let first_failure: UpdateJob =
        serde_json::from_slice(&fs::read(directory.path().join("status.json")).unwrap()).unwrap();
    assert_eq!(first_failure.phase, UpdatePhase::Failed);
    assert!(first_failure.message.starts_with("The installer failed"));
    for line in report.lines().filter(|line| !line.is_empty()) {
        assert_eq!(
            first_failure.message.matches(line).count(),
            1,
            "{}",
            first_failure.message
        );
    }
}

#[test]
fn a_refusal_is_recorded_failed_with_its_reasons_for_every_reader() {
    let refusal = impact::tests::blocked_preview().refusal().unwrap();
    let mut job = UpdateJob {
        id: uuid::Uuid::new_v4().to_string(),
        version: "9.8.7".into(),
        phase: UpdatePhase::AwaitingConfirmation,
        message: "Review the update".into(),
        log_path: "/fake/update-worker.log".into(),
        confirmation: None,
        refusal: None,
        in_flight: Vec::new(),
        recorded_by: None,
    };
    record_primary_failure(
        &mut job,
        &UpdateError::Refused(Box::new(refusal.clone())),
        "",
        "",
    );
    assert_eq!(job.phase, UpdatePhase::Failed);
    assert_eq!(job.refusal.as_ref(), Some(&refusal));
    // Readers that predate `refusal` find every reason in the message.
    assert_eq!(job.message, refusal.message());
    let mut record = serde_json::to_value(&job).unwrap();
    assert_eq!(
        serde_json::from_value::<UpdateJob>(record.clone())
            .unwrap()
            .refusal,
        Some(refusal)
    );
    // A record written before the field still reads.
    record.as_object_mut().unwrap().remove("refusal");
    assert_eq!(
        serde_json::from_value::<UpdateJob>(record).unwrap().refusal,
        None
    );
}

/// Answering n at a blocked review tells the person what the worker
/// records: nothing was installed, and what held it back.
#[test]
fn declining_a_blocked_review_in_the_cli_reports_the_refusal() {
    struct Terminal {
        job: UpdateJob,
        decided: Vec<UpdateChoice>,
        output: Vec<u8>,
    }
    impl Write for Terminal {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.output.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    impl TerminalReview for Terminal {
        fn status(&mut self) -> Result<Option<UpdateJob>, UpdateError> {
            Ok(Some(self.job.clone()))
        }
        fn decide(&mut self, _: &str, _: &str, choice: UpdateChoice) -> Result<(), UpdateError> {
            self.decided.push(choice);
            Ok(())
        }
        fn cancel(&mut self, _: &str) -> Result<bool, UpdateError> {
            panic!("declining the review must not cancel the whole update");
        }
        fn read_line(&mut self, answer: &mut String) -> io::Result<usize> {
            answer.push_str("n\n");
            Ok(answer.len())
        }
        fn is_terminal(&self) -> bool {
            true
        }
        fn interrupted(&self) -> bool {
            false
        }
        fn worker_running(&mut self) -> Result<bool, UpdateError> {
            Ok(true)
        }
        fn pause(&mut self, _deadline: Instant) {}
    }
    let preview = impact::tests::blocked_preview();
    let job = UpdateJob {
        id: uuid::Uuid::new_v4().to_string(),
        version: preview.candidate.version.clone(),
        phase: UpdatePhase::AwaitingConfirmation,
        message: "Review the update".into(),
        log_path: "/fake/update-worker.log".into(),
        confirmation: Some(confirmation::Confirmation {
            nonce: "review".into(),
            expires_at_unix_ms: u64::MAX,
            preview,
            stop: None,
            terminal_command: None,
        }),
        refusal: None,
        in_flight: Vec::new(),
        recorded_by: None,
    };
    let mut terminal = Terminal {
        job: job.clone(),
        decided: Vec::new(),
        output: Vec::new(),
    };
    let error = drive_terminal_review_with(job, false, impact::Policy::WhenIdle, &mut terminal)
        .unwrap_err();
    assert!(matches!(terminal.decided[..], [UpdateChoice::Cancel]));
    assert!(
        matches!(&error, UpdateError::Refused(refusal) if !refusal.sessions.is_empty()),
        "{error:?}"
    );
    // One reason per line, where the record keeps them on one.
    let UpdateError::Refused(refusal) = &error else {
        unreachable!()
    };
    assert_eq!(
        error.to_string(),
        format!(
            "Update not installed: {}.\n{}",
            refusal.summary(),
            refusal
                .details()
                .iter()
                .map(|detail| format!("  {detail}"))
                .collect::<Vec<_>>()
                .join("\n")
        )
    );
    assert_eq!(error.record_message(), refusal.message());
}

#[test]
fn terminal_driver_waits_for_worker_recovery_before_returning_failure() {
    struct Terminal {
        job: UpdateJob,
        recovery_finished: bool,
        pauses: usize,
        worker_checks: usize,
        output: Vec<u8>,
    }
    impl Write for Terminal {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.output.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    impl TerminalReview for Terminal {
        fn status(&mut self) -> Result<Option<UpdateJob>, UpdateError> {
            Ok(Some(self.job.clone()))
        }
        fn decide(&mut self, _: &str, _: &str, _: UpdateChoice) -> Result<(), UpdateError> {
            panic!("recovery must not ask for another approval");
        }
        fn cancel(&mut self, _: &str) -> Result<bool, UpdateError> {
            panic!("recovery must not submit a new cancellation");
        }
        fn read_line(&mut self, _: &mut String) -> io::Result<usize> {
            panic!("recovery must not ask another question");
        }
        fn is_terminal(&self) -> bool {
            true
        }
        fn interrupted(&self) -> bool {
            false
        }
        fn worker_running(&mut self) -> Result<bool, UpdateError> {
            self.worker_checks += 1;
            Ok(!self.recovery_finished)
        }
        fn pause(&mut self, _deadline: Instant) {
            self.pauses += 1;
            assert_eq!(self.pauses, 1, "the settled failure must return promptly");
            self.recovery_finished = true;
            self.job.message.push_str(
                "\nThe background service could not restart. Run `cagents daemon start` to recover your saved panes.",
            );
        }
    }
    let job = UpdateJob {
        id: uuid::Uuid::new_v4().to_string(),
        version: "new".into(),
        phase: UpdatePhase::Failed,
        message: concat!(
            "The installer failed\nEnded or stopped:\n",
            "  build · alpha: screen and directory kept; press Restart in the pane",
        )
        .into(),
        log_path: "/fake/update-worker.log".into(),
        confirmation: None,
        refusal: None,
        in_flight: Vec::new(),
        recorded_by: None,
    };
    let mut terminal = Terminal {
        job: job.clone(),
        recovery_finished: false,
        pauses: 0,
        worker_checks: 0,
        output: Vec::new(),
    };
    let error = drive_terminal_review_with(job, false, impact::Policy::WhenIdle, &mut terminal)
        .unwrap_err()
        .to_string();
    assert_eq!(terminal.pauses, 1);
    assert_eq!(terminal.worker_checks, 2);
    assert!(
        error.contains("The background service could not restart"),
        "{error}"
    );
    assert!(
        error.contains("build · alpha: screen and directory kept"),
        "{error}"
    );
    assert!(
        terminal.output.is_empty(),
        "settled recovery needs no new prompts"
    );
}

/// A large release on a slow connection downloads for longer than the
/// time the CLI gives the rest of the update; it keeps following.
#[test]
fn the_cli_follows_a_download_for_as_long_as_it_takes() {
    struct Terminal {
        phases: Vec<UpdatePhase>,
        job: UpdateJob,
        deadlines: Vec<Instant>,
    }
    impl Write for Terminal {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    impl TerminalReview for Terminal {
        fn status(&mut self) -> Result<Option<UpdateJob>, UpdateError> {
            self.job.phase = self.phases.remove(0);
            Ok(Some(self.job.clone()))
        }
        fn decide(&mut self, _: &str, _: &str, _: UpdateChoice) -> Result<(), UpdateError> {
            panic!("a download asks nothing");
        }
        fn cancel(&mut self, _: &str) -> Result<bool, UpdateError> {
            panic!("a download is not cancelled");
        }
        fn read_line(&mut self, _: &mut String) -> io::Result<usize> {
            panic!("a download asks nothing");
        }
        fn is_terminal(&self) -> bool {
            true
        }
        fn interrupted(&self) -> bool {
            false
        }
        fn worker_running(&mut self) -> Result<bool, UpdateError> {
            Ok(false)
        }
        fn pause(&mut self, deadline: Instant) {
            self.deadlines.push(deadline);
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    let job = UpdateJob {
        id: uuid::Uuid::new_v4().to_string(),
        version: "new".into(),
        phase: UpdatePhase::Starting,
        message: String::new(),
        log_path: "/fake/update-worker.log".into(),
        confirmation: None,
        refusal: None,
        in_flight: Vec::new(),
        recorded_by: None,
    };
    let mut terminal = Terminal {
        phases: vec![
            UpdatePhase::Downloading,
            UpdatePhase::Downloading,
            UpdatePhase::Verifying,
            UpdatePhase::Verifying,
            UpdatePhase::Complete,
            UpdatePhase::Complete,
        ],
        job: job.clone(),
        deadlines: Vec::new(),
    };
    drive_terminal_review_with(job, false, impact::Policy::WhenIdle, &mut terminal).unwrap();
    let [first, second, verifying, verified] = terminal.deadlines[..] else {
        panic!("{:?}", terminal.deadlines);
    };
    // Each look at the download starts the time again; after it, the
    // time runs.
    assert!(second > first);
    assert_eq!(verifying, second);
    assert_eq!(verified, second);
}
