#[cfg(target_os = "macos")]
#[test]
fn app_server_ancestry_requires_the_exact_live_holder() {
    let mut child = Command::new("/bin/cat")
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let socket_peer = Process::read(child.id() as i32).unwrap();
    let owner = Process::read(std::process::id() as i32).unwrap();
    let mut wrong_epoch = owner.clone();
    wrong_epoch.start += 1;
    let exact = verify_server_ancestry(&socket_peer, &owner);
    let reused = verify_server_ancestry(&socket_peer, &wrong_epoch);
    let wrong_tree = verify_server_ancestry(&owner, &socket_peer);
    drop(child.stdin.take());
    child.wait().unwrap();
    assert!(exact.is_ok(), "{exact:?}");
    assert!(reused.is_err());
    assert!(wrong_tree.is_err());
    assert!(verify_server_ancestry(&socket_peer, &owner).is_err());
}

#[cfg(target_os = "macos")]
#[test]
fn confirmed_app_server_can_outlive_its_launcher_and_is_still_closed() {
    const CASE: &str = "CAGENTS_REPARENTED_SERVER_TEST";
    if std::env::var_os(CASE).is_none() {
        let runtime = tempfile::tempdir_in("/private/tmp").unwrap();
        let name = std::thread::current().name().unwrap().to_owned();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--nocapture"])
            .env(CASE, "1")
            .env("XDG_RUNTIME_DIR", runtime.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let workspace = tempfile::tempdir().unwrap();
    let mut source = super::super::tests::recovery().source;
    let boot = crate::daemon::read_boot_id().unwrap();
    source.proof.as_mut().unwrap().boot_id = boot.clone();
    let listener = source.owned_codex_listener.as_mut().unwrap();
    listener.allocator.boot_id = boot;
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        transport: TransportSpec::OwnedUnixWebSocket {
            socket: listener.socket.clone(),
        },
        program: "/usr/bin/python3".into(),
        arguments: vec![
            "-c".into(),
            r#"
import os, pathlib, time
if os.fork() == 0:
    os.setsid()
    pathlib.Path('server').write_text(str(os.getpid()))
    os.execl('/bin/sleep', 'sleep', '20')
deadline = time.monotonic() + 15
while not pathlib.Path('exit-launcher').exists() and time.monotonic() < deadline:
    time.sleep(0.02)
"#
            .into(),
        ],
        working_directory: workspace.path().into(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, source.proof.as_ref().unwrap()).unwrap();
    let mut holder = spawn(spec, source).unwrap();
    let launcher = holder.identity.record.root.clone();
    let launcher_pin = pin_provider_process(&launcher).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let server = loop {
        if let Ok(pid) = std::fs::read_to_string(workspace.path().join("server"))
            && let Ok(pid) = pid.parse()
        {
            break Process::read(pid).unwrap();
        }
        assert!(
            Instant::now() < deadline,
            "the fixture did not publish the server PID"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    let server_pin = pin_provider_process(&server).unwrap();
    let thread = uuid::Uuid::new_v4().to_string();
    let confirm = |holder: &mut Holder| {
        holder.confirm(
            thread.clone(),
            super::super::tests::server_identity(),
            server.clone(),
        )
    };
    confirm(&mut holder).unwrap();
    std::fs::write(workspace.path().join("exit-launcher"), b"").unwrap();
    assert!(launcher_pin.wait_for_exit(Duration::from_secs(5)).unwrap());
    confirm(&mut holder).unwrap();
    holder.close_inner(false, DetachedWork::Spare).unwrap();
    assert!(server_pin.reaped().unwrap());
    assert!(launcher_pin.reaped().unwrap());
}

#[test]
fn native_holder_inspect_projects_exact_sources_and_accepts_legacy_requests() {
    #[derive(Serialize, Deserialize)]
    enum LegacyRequest {
        Inspect { proof: HostSessionProof },
    }

    let mut recovery = super::super::tests::recovery();
    recovery
        .source
        .launch
        .recipe
        .environment
        .insert("FIXTURE_LARGE".into(), "x".repeat(64 * 1024));
    let proof = recovery.source.proof.clone().unwrap();
    for rotation in 0..40 {
        let mut former = recovery.source.clone();
        former.proof.as_mut().unwrap().host_incarnation =
            crate::model::HostIncarnation::new(format!("former-{rotation:02}"));
        recovery.previous_sources.push(former);
    }
    let first = recovery.previous_sources[0].clone();
    let mut forged = first.clone();
    forged.launch.recipe.arguments.push("--not-issued".into());
    let request = Request::Inspect {
        proof: proof.clone(),
        sources: Some(vec![first.clone(), forged.clone()]),
        archive_reference: false,
    };
    let legacy: LegacyRequest =
        serde_json::from_slice(&serde_json::to_vec(&request).unwrap()).unwrap();
    assert!(matches!(&legacy, LegacyRequest::Inspect { proof: actual } if actual == &proof));
    assert!(matches!(
        serde_json::from_slice::<Request>(&serde_json::to_vec(&legacy).unwrap()).unwrap(),
        Request::Inspect { sources: None, .. }
    ));

    let Request::Inspect { sources, .. } = request else {
        unreachable!();
    };
    let selected = recovery.select_sources(sources.as_deref(), false).unwrap();
    assert_eq!(selected.source, recovery.source);
    assert_eq!(selected.previous_sources, vec![first]);
    assert!(!selected.recognizes(&forged));
    let mut old_reply = recovery.clone();
    retain_inspected_sources(&mut old_reply, sources.as_deref());
    assert_eq!(old_reply.previous_sources, selected.previous_sources);

    let bytes = |recovery: Recovery| {
        let record = Record {
            version: PROTOCOL,
            build: None,
            kind: Kind::Native,
            application: crate::instance::APPLICATION_ID.into(),
            boot: proof.boot_id.clone(),
            terminal: recovery.source.id,
            holder: Process { pid: 42, start: 1 },
            root: Process { pid: 43, start: 2 },
        };
        serde_json::to_vec(&Report::Inspected {
            protocol: PROTOCOL,
            record,
            recovery,
            exited: false,
            directory_pin: true,
            sparing_release: true,
        })
        .unwrap()
        .len()
    };
    let before = bytes(recovery.select_sources(None, false).unwrap());
    let after = bytes(selected);
    let current_only = bytes(recovery.select_sources(Some(&[]), false).unwrap());
    recovery.previous_sources.truncate(1);
    assert_eq!(
        after,
        bytes(recovery.select_sources(sources.as_deref(), false).unwrap())
    );
    println!(
        "Native holder inspection payload: {before} to {after} bytes ({current_only} current-only)"
    );
    assert!(before > 2 * 1024 * 1024);
    assert!(current_only < 70 * 1024);
    assert!(after < 140 * 1024);
}

#[test]
fn legacy_adopt_json_keeps_exact_source_and_proof_without_claiming_a_new_role() {
    let source = super::super::tests::recovery().source;
    let proof = source.proof.clone().unwrap();
    let legacy = serde_json::json!({"Adopt": {"source": source, "proof": proof}});
    let decoded: Request = serde_json::from_value(legacy.clone()).unwrap();
    let Request::Adopt {
        source: actual,
        proof: actual_proof,
        application,
        only_requested_source,
        memory_observation,
        ..
    } = decoded
    else {
        panic!("legacy request changed operation");
    };
    assert_eq!(actual, source);
    assert_eq!(actual_proof, proof);
    assert!(!only_requested_source);
    assert!(!memory_observation);
    assert!(
        application.is_none(),
        "legacy request invented successor-role authority"
    );
    let mut current = legacy.clone();
    current["Adopt"]["application"] = serde_json::json!(crate::instance::APPLICATION_ID);
    current["Adopt"]["only_requested_source"] = serde_json::json!(true);
    let Request::Adopt {
        source: actual,
        proof: actual_proof,
        application,
        only_requested_source,
        ..
    } = serde_json::from_value::<Request>(current).unwrap()
    else {
        panic!("current request changed operation");
    };
    assert_eq!(actual, source);
    assert_eq!(actual_proof, proof);
    assert!(only_requested_source);
    assert_eq!(
        application.as_deref(),
        Some(crate::instance::APPLICATION_ID)
    );
    let mut missing_proof = legacy;
    missing_proof["Adopt"]
        .as_object_mut()
        .unwrap()
        .remove("proof");
    assert!(serde_json::from_value::<Request>(missing_proof).is_err());
}

use super::*;

/// Starts a server for a conversation that its project holds to nothing.
fn spawn(spec: ProcessSpec, source: Session) -> Result<Holder, String> {
    super::spawn(spec, source, ProjectLimits::Nothing)
}

#[cfg(target_os = "linux")] // Beneath a private subreaper, which only Linux has.
#[test]
fn idle_control_and_orphan_listener_reap_tools_without_reaping_or_killing_provider() {
    const STAGE: &str = "CAGENTS_NATIVE_HOLDER_IDLE_REAPER_TEST";
    if std::env::var_os(STAGE).is_none() {
        let mut fixture = Command::new(std::env::current_exe().unwrap());
        fixture.args([
            "--exact",
            "chat::native_holder::transport::tests::idle_control_and_orphan_listener_reap_tools_without_reaping_or_killing_provider",
            "--nocapture",
        ]).env(STAGE, "1");
        // All libtest threads must inherit the blocked signal. Blocking
        // only this test thread would let the harness consume SIGCHLD.
        unsafe {
            fixture.pre_exec(crate::daemon::child_events::block_sigchld_for_exec);
        }
        let output = fixture.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        return;
    }
    // Isolate subreaper state and wait ownership from the test harness's
    // other tests. The fixture launcher exits without waiting for its tools.
    assert_eq!(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) }, 0);
    let child_events = ChildEvents::new().unwrap();
    for orphan in [false, true] {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let child = Command::new("/bin/sh")
            .args([
                "-c",
                "sleep 60 & echo $! > \"$1/live\"; sleep 0.2 & echo $! > \"$1/tool\"",
                "fixture",
            ])
            .arg(directory.path())
            .process_group(0)
            .spawn()
            .unwrap();
        let mut server = Server(crate::daemon::owned_children::OwnedChildren::new(child));
        crate::test_timing::eventually("the fixture launcher's exit", || server.exited());
        let read_pid = |name| {
            std::fs::read_to_string(directory.path().join(name))
                .unwrap()
                .trim()
                .parse::<i32>()
                .unwrap()
        };
        let live = Process::read(read_pid("live")).unwrap();
        let tool = read_pid("tool");
        let tool_identity = Process::read(tool).unwrap();

        let observed_tool = tool_identity.clone();
        if orphan {
            let path = directory.path().join("control.sock");
            let listener = crate::descriptor::bind(&path).unwrap();
            let connector = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(500));
                let reaped = !observed_tool.is_current();
                let stream = UnixStream::connect(path).unwrap();
                assert!(reaped, "orphan was not reaped on SIGCHLD");
                stream
            });
            wait_for_control(listener.as_raw_fd(), &server, &child_events, || ()).unwrap();
            let _peer = connector.join().unwrap();
            let _accepted = crate::descriptor::accept(&listener).unwrap();
        } else {
            let (reader, mut writer) = UnixStream::pair().unwrap();
            let sender = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(500));
                assert!(
                    !observed_tool.is_current(),
                    "tool was not reaped on SIGCHLD"
                );
                writer.write_all(b"x").unwrap();
            });
            wait_for_control(reader.as_raw_fd(), &server, &child_events, || ()).unwrap();
            sender.join().unwrap();
        }

        assert!(server.exited(), "provider leader status was consumed");
        assert!(live.is_current(), "idle reaping killed a live tool");
        let mut status: libc::siginfo_t = unsafe { std::mem::zeroed() };
        assert_eq!(
            unsafe {
                libc::waitid(
                    libc::P_PID,
                    live.pid as u32,
                    &mut status,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                )
            },
            0
        );
        assert_eq!(unsafe { status.si_pid() }, 0, "live tool exited");
        assert_eq!(
            unsafe { libc::waitpid(tool, std::ptr::null_mut(), libc::WNOHANG) },
            -1
        );
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
        assert!(!tool_identity.is_current());
        assert!(server.terminate(Duration::from_secs(2)).unwrap());
        assert!(!live.is_current());
    }
}

#[cfg(target_os = "linux")]
fn assert_live_adopted_fixture_process(process: &Process) {
    assert!(process.is_current(), "fixture child identity changed");
    let stat = std::fs::read_to_string(format!("/proc/{}/stat", process.pid)).unwrap();
    let parent = stat
        .rsplit_once(')')
        .unwrap()
        .1
        .split_whitespace()
        .nth(1)
        .unwrap();
    assert_eq!(
        parent.parse::<u32>().unwrap(),
        std::process::id(),
        "fixture child was not adopted"
    );
    let mut status: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let result = unsafe {
        libc::waitid(
            libc::P_PID,
            process.pid as u32,
            &mut status,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    assert_eq!(
        result,
        0,
        "fixture child observation failed: {}",
        io::Error::last_os_error()
    );
    assert_eq!(
        unsafe { status.si_pid() },
        0,
        "fixture child exited before gate release"
    );
}

#[cfg(target_os = "linux")] // Beneath a private subreaper, which only Linux has.
#[test]
fn idle_reaping_preserves_a_live_provider_and_its_live_adopted_tool() {
    const STAGE: &str = "CAGENTS_NATIVE_HOLDER_LIVE_REAPER_TEST";
    if std::env::var_os(STAGE).is_none() {
        let mut fixture = Command::new(std::env::current_exe().unwrap());
        fixture
            .args([
                "--exact",
                "chat::native_holder::transport::tests::idle_reaping_preserves_a_live_provider_and_its_live_adopted_tool",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(STAGE, "1");
        // Isolate subreaper/wait ownership and block SIGCHLD in every
        // libtest thread, as in the existing idle-reaper fixture.
        unsafe {
            fixture.pre_exec(crate::daemon::child_events::block_sigchld_for_exec);
        }
        let output = fixture.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        return;
    }
    assert_eq!(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) }, 0);
    let child_events = ChildEvents::new().unwrap();
    for orphan in [false, true] {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        // The intermediate shell exits, adopting both tools into this
        // holder. The actual provider leader stays alive. Only the short
        // tool reads the test-owned pipe; no duration determines its exit.
        let script = r#"
while IFS=: read -r field value; do
    if [ "$field" = SigBlk ]; then printf '%s\n' "$value" > "$1/provider-mask"; fi
done < "/proc/$$/status"
/bin/sh -c '
    exec 3<&0
    /bin/sleep 60 </dev/null 3<&- &
    echo $! > "$1/live"
    /bin/sh -c "echo ready > \"\$1/tool-ready\"; read -r token" fixture "$1" <&3 3<&- &
    echo $! > "$1/tool"
' fixture "$1"
echo ready > "$1/ready"
exec /bin/sleep 60
"#;
        // Exercise the production pre-exec mask restoration, not a second
        // test-only unblocking implementation. Other Spawn fields are not
        // consulted by command(); no native registry/provider is opened.
        let spawn = Spawn {
            program: "/bin/sh".into(),
            arguments: vec![
                "-c".into(),
                script.into(),
                "fixture".into(),
                directory.path().to_str().unwrap().into(),
            ],
            directory: directory.path().to_owned(),
            environment: BTreeMap::new(),
            recovery: super::super::tests::recovery(),
            directory_fd: None,
            indexed_receipts: false,
        };
        let mut child = spawn.command().stdin(Stdio::piped()).spawn().unwrap();
        let mut tool_gate = child.stdin.take().unwrap();
        let mut server = Server(crate::daemon::owned_children::OwnedChildren::new(child));
        let provider = Process::read(server.id()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !directory.path().join("ready").exists()
            || !directory.path().join("tool-ready").exists()
        {
            assert!(!server.exited(), "provider exited during fixture startup");
            assert!(Instant::now() < deadline, "provider fixture did not start");
            std::thread::sleep(Duration::from_millis(5));
        }
        let read_pid = |name| {
            std::fs::read_to_string(directory.path().join(name))
                .unwrap()
                .trim()
                .parse::<i32>()
                .unwrap()
        };
        let tool = Process::read(read_pid("tool")).unwrap();
        let live = Process::read(read_pid("live")).unwrap();
        for process in [&tool, &live] {
            assert_live_adopted_fixture_process(process);
        }
        let mask = std::fs::read_to_string(directory.path().join("provider-mask")).unwrap();
        let mask = u64::from_str_radix(mask.trim(), 16).unwrap();
        assert_eq!(mask & (1_u64 << (libc::SIGCHLD - 1)), 0);
        assert!(!server.exited(), "provider must be live before idle wait");

        let observed_tool = tool.clone();
        let release_and_observe = move || {
            let released = tool_gate.write_all(b"exit\n").is_ok();
            drop(tool_gate);
            if !released {
                return false;
            }
            let deadline = Instant::now() + Duration::from_secs(3);
            while observed_tool.is_current() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            !observed_tool.is_current()
        };
        let reaped = if orphan {
            let path = directory.path().join("control.sock");
            let listener = crate::descriptor::bind(&path).unwrap();
            let connector = std::thread::spawn(move || {
                let reaped = release_and_observe();
                // Always wake the real wait path, even on a failed oracle.
                let stream = UnixStream::connect(path).unwrap();
                (stream, reaped)
            });
            wait_for_control(listener.as_raw_fd(), &server, &child_events, || ()).unwrap();
            let (_peer, reaped) = connector.join().unwrap();
            let _accepted = crate::descriptor::accept(&listener).unwrap();
            reaped
        } else {
            let (reader, mut writer) = UnixStream::pair().unwrap();
            let sender = std::thread::spawn(move || {
                let reaped = release_and_observe();
                writer.write_all(b"x").unwrap();
                reaped
            });
            wait_for_control(reader.as_raw_fd(), &server, &child_events, || ()).unwrap();
            sender.join().unwrap()
        };
        assert!(
            reaped,
            "adopted tool was not reaped before control activity"
        );
        assert!(!server.exited(), "idle wait consumed the live provider");
        for process in [&provider, &live] {
            assert!(process.is_current(), "idle reaping changed a live process");
            let mut status: libc::siginfo_t = unsafe { std::mem::zeroed() };
            assert_eq!(
                unsafe {
                    libc::waitid(
                        libc::P_PID,
                        process.pid as u32,
                        &mut status,
                        libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                    )
                },
                0
            );
            assert_eq!(unsafe { status.si_pid() }, 0, "live process exited");
        }
        assert_eq!(
            unsafe { libc::waitpid(tool.pid, std::ptr::null_mut(), libc::WNOHANG) },
            -1
        );
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
        assert!(server.terminate(Duration::from_secs(2)).unwrap());
        assert!(!provider.is_current());
        assert!(!live.is_current());
        assert_eq!(
            unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) },
            -1
        );
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
    }
}

#[cfg(target_os = "linux")] // Beneath a private subreaper, which only Linux has.
#[test]
fn post_child_census_failure_preserves_live_ownership_and_services_control() {
    const STAGE: &str = "CAGENTS_NATIVE_HOLDER_CENSUS_FAILURE_TEST";
    if std::env::var_os(STAGE).is_none() {
        let mut fixture = Command::new(std::env::current_exe().unwrap());
        fixture
            .args([
                "--exact",
                "chat::native_holder::transport::tests::post_child_census_failure_preserves_live_ownership_and_services_control",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(STAGE, "1");
        unsafe {
            fixture.pre_exec(crate::daemon::child_events::block_sigchld_for_exec);
        }
        let output = fixture.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        return;
    }
    assert_eq!(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) }, 0);
    let child_events = ChildEvents::new().unwrap();
    for orphan in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let spawn = Spawn {
            program: "/bin/sh".into(),
            arguments: vec![
                "-c".into(),
                r#"/bin/sh -c '
                        exec 3<&0
                        /bin/sleep 60 </dev/null 3<&- & echo $! > "$1/live"
                        /bin/sh -c "echo ready > \"\$1/tool-ready\"; read -r token" fixture "$1" <&3 3<&- & echo $! > "$1/tool"
                    ' fixture "$1"
                    echo ready > "$1/ready"
                    exec /bin/sleep 60"#
                    .into(),
                "fixture".into(),
                directory.path().to_str().unwrap().into(),
            ],
            directory: directory.path().to_owned(),
            environment: BTreeMap::new(),
            recovery: super::super::tests::recovery(),
            directory_fd: None,
            indexed_receipts: false,
        };
        let mut child = spawn.command().stdin(Stdio::piped()).spawn().unwrap();
        let gate = child.stdin.take().unwrap();
        let mut server = Server(crate::daemon::owned_children::OwnedChildren::new(child));
        let provider = Process::read(server.id()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !directory.path().join("ready").exists()
            || !directory.path().join("tool-ready").exists()
        {
            assert!(!server.exited());
            assert!(Instant::now() < deadline, "provider fixture did not start");
            std::thread::sleep(Duration::from_millis(5));
        }
        let identity = |name| {
            let pid = std::fs::read_to_string(directory.path().join(name))
                .unwrap()
                .trim()
                .parse::<i32>()
                .unwrap();
            Process::read(pid).unwrap()
        };
        let tool = identity("tool");
        let live = identity("live");
        for process in [&tool, &live] {
            assert_live_adopted_fixture_process(process);
        }
        // Clear setup notifications before inducing the exact child-exit
        // boundary. The short tool still waits for this original pipe.
        child_events.drain().unwrap();
        let listener =
            orphan.then(|| crate::descriptor::bind(directory.path().join("control.sock")).unwrap());
        let (reader, peer) = if let Some(listener) = &listener {
            (
                None,
                UnixStream::connect(listener.local_addr().unwrap().as_pathname().unwrap()).unwrap(),
            )
        } else {
            let (reader, peer) = UnixStream::pair().unwrap();
            (Some(reader), peer)
        };
        let fd = listener
            .as_ref()
            .map_or_else(|| reader.as_ref().unwrap().as_raw_fd(), AsRawFd::as_raw_fd);
        let proof = spawn.recovery.source.proof.clone().unwrap();
        send(
            &peer,
            &Request::Inspect {
                proof: proof.clone(),
                sources: None,
                archive_reference: false,
            },
            TIMEOUT,
        )
        .unwrap();
        let mut calls = 0;
        let mut released = false;
        let mut observed_exit = false;
        let mut release_error = None;
        let mut observation_error = None;
        let mut gate = Some(gate);
        let waited = wait_for_control_with_reaper(fd, &child_events, None, || {
            calls += 1;
            if calls == 1 {
                server.reap_exited_descendants()?;
                let mut original = gate.take().unwrap();
                match original.write_all(b"exit\n") {
                    Ok(()) => released = true,
                    Err(error) => release_error = Some(error),
                }
                drop(original);
                let deadline = Instant::now() + Duration::from_secs(3);
                while released && Instant::now() < deadline {
                    let mut status: libc::siginfo_t = unsafe { std::mem::zeroed() };
                    let result = unsafe {
                        libc::waitid(
                            libc::P_PID,
                            tool.pid as u32,
                            &mut status,
                            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                        )
                    };
                    if result != 0 {
                        observation_error = Some(io::Error::last_os_error());
                        break;
                    }
                    if unsafe { status.si_pid() } == tool.pid {
                        observed_exit = true;
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                return Ok(());
            }
            if calls == 2 {
                // This is the post-SIGCHLD census, never a control,
                // authentication, child-event FD or teardown failure.
                return Err(io::Error::from_raw_os_error(libc::EIO));
            }
            server.reap_exited_descendants()
        });
        assert!(
            waited.is_ok(),
            "inspection failure abandoned control: {waited:?}"
        );
        assert!(
            released,
            "original tool gate write failed: {release_error:?}"
        );
        assert!(
            observed_exit,
            "gated tool exit was not observed: {observation_error:?}"
        );
        assert_eq!(calls, 2, "fault must occur after the real SIGCHLD wake");
        let control = if let Some(listener) = listener {
            crate::descriptor::accept(&listener).unwrap().0
        } else {
            reader.unwrap()
        };
        let Some(Request::Inspect { proof: actual, .. }) = receive(&control, TIMEOUT).unwrap()
        else {
            panic!("the original framed control request was lost");
        };
        assert_eq!(actual, proof);
        let mut stopped: libc::siginfo_t = unsafe { std::mem::zeroed() };
        assert_eq!(
            unsafe {
                libc::waitid(
                    libc::P_PID,
                    tool.pid as u32,
                    &mut stopped,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                )
            },
            0
        );
        assert_eq!(unsafe { stopped.si_pid() }, tool.pid);
        assert!(!server.exited(), "inspection failure consumed the provider");
        for process in [&provider, &live] {
            assert!(
                process.is_current(),
                "inspection failure changed a live owner"
            );
            let mut status: libc::siginfo_t = unsafe { std::mem::zeroed() };
            assert_eq!(
                unsafe {
                    libc::waitid(
                        libc::P_PID,
                        process.pid as u32,
                        &mut status,
                        libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                    )
                },
                0
            );
            assert_eq!(unsafe { status.si_pid() }, 0);
        }
        // The next genuine control wake retries ordinary reaping, without
        // replacing any owner or manufacturing a completion receipt.
        send(
            &peer,
            &Request::Inspect {
                proof,
                sources: None,
                archive_reference: false,
            },
            TIMEOUT,
        )
        .unwrap();
        wait_for_control(control.as_raw_fd(), &server, &child_events, || ()).unwrap();
        assert!(matches!(
            receive(&control, TIMEOUT).unwrap(),
            Some(Request::Inspect { .. })
        ));
        assert_eq!(
            unsafe { libc::waitpid(tool.pid, std::ptr::null_mut(), libc::WNOHANG) },
            -1
        );
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
        assert!(!tool.is_current());
        assert!(provider.is_current() && live.is_current());
        assert!(server.terminate(Duration::from_secs(2)).unwrap());
        assert!(!provider.is_current() && !live.is_current());
        assert_eq!(
            unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) },
            -1
        );
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
    }
}

#[cfg(target_os = "linux")] // Requires procfs inspection and proof after the provider forks.
#[test]
fn spawned_owner_keeps_exact_server_on_failed_adoption_then_acknowledges_close() {
    use crate::{daemon::codex_temp::cleanup_fixture, test_timing::eventually};
    use std::os::unix::ffi::OsStrExt;

    const STAGE: &str = "CAGENTS_NATIVE_HOLDER_TRANSPORT_TEST";
    if std::env::var_os(STAGE).is_none() {
        let directory = tempfile::tempdir().unwrap();
        let census = directory.path().join("proc");
        std::fs::create_dir(&census).unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "chat::native_holder::transport::tests::spawned_owner_keeps_exact_server_on_failed_adoption_then_acknowledges_close", "--nocapture"])
            .env(STAGE, "1").env("XDG_RUNTIME_DIR", directory.path())
            .env("XDG_DATA_HOME", directory.path().join("data"))
            .env(cleanup_fixture::PROC_ROOT, census)
            .output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let mut source = super::super::tests::recovery().source;
    let boot = crate::daemon::read_boot_id().unwrap();
    source.proof.as_mut().unwrap().boot_id = boot.clone();
    source
        .owned_codex_listener
        .as_mut()
        .unwrap()
        .allocator
        .boot_id = boot;
    let socket = source.owned_codex_listener.as_ref().unwrap().socket.clone();
    let working = tempfile::tempdir().unwrap();
    let temp_base = working.path().join("tmp-base");
    std::fs::create_dir(&temp_base).unwrap();
    let context = std::sync::Arc::new(crate::chat::protocol::ExecutionContext::new(Some(
        std::sync::Arc::new(std::fs::File::open(working.path()).unwrap()),
    )));
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: Some(context.clone()),
        messages: None,
        transport: TransportSpec::OwnedUnixWebSocket { socket },
        // A provider running one command, so its cgroup and release
        // cover the commands a provider starts.
        program: "/bin/sh".into(),
        // Keep the provider shell in place while the test reads its
        // environment. A second exec can race the procfs read.
        arguments: vec![
            "-c".into(),
            "/bin/sleep 60 & command=$!; echo \"$command\" > command.pid; wait \"$command\"; exec /bin/sleep 60".into(),
        ],
        working_directory: working.path().to_owned(),
        environment: BTreeMap::from([("TMPDIR".into(), "tmp-base".into())]),
        unset_environment: Default::default(),
    };
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let first = source.proof.clone().unwrap();
    let lease = crate::daemon::HostLease::acquire(&paths, &first).unwrap();
    let limit = crate::descriptor_limit::test_support::raise_with_fixture_limit();
    let mut holder = spawn(spec.clone(), source.clone()).unwrap();
    assert!(
        context.outcome() == LaunchOutcome::Uncertain,
        "holder creation owns the launch before acknowledgment"
    );
    context.installed(); // The fixture now owns the returned Holder.
    let record = registry::evidence(
        &registry::socket(&registry::directory(Kind::Native).unwrap(), source.id),
        Kind::Native,
    )
    .unwrap()
    .unwrap();
    assert!(record.root.is_current());
    let environment = std::fs::read(format!("/proc/{}/environ", record.root.pid)).unwrap();
    let temp = environment
        .split(|byte| *byte == 0)
        .find_map(|entry| entry.strip_prefix(b"TMPDIR="))
        .map(|path| std::path::Path::new(std::ffi::OsStr::from_bytes(path)))
        .unwrap();
    assert_eq!(temp.parent().unwrap(), temp_base.canonicalize().unwrap());
    for key in ["TMP", "TEMP"] {
        let prefix = format!("{key}=");
        assert_eq!(
            environment
                .split(|byte| *byte == 0)
                .find_map(|entry| entry.strip_prefix(prefix.as_bytes())),
            Some(temp.as_os_str().as_bytes())
        );
    }
    assert_eq!(std::fs::metadata(temp).unwrap().mode() & 0o777, 0o700);
    std::fs::create_dir(temp.join(".git")).unwrap();
    crate::descriptor_limit::test_support::assert_process_limit(record.root.pid as u32, &limit);
    crate::descriptor_limit::test_support::assert_process_limit(record.holder.pid as u32, &limit);
    crate::descriptor_limit::test_support::assert_daemon_limit_remains_raised(&limit);
    crate::daemon::process_scope::test_support::assert_separate(
        record.holder.pid as u32,
        record.root.pid as u32,
    );
    assert_eq!(
        std::fs::read_link(format!("/proc/{}/cwd", record.root.pid)).unwrap(),
        working.path()
    );
    let records = registry::discover(
        &registry::directory(Kind::Native).unwrap(),
        &first.boot_id,
        Kind::Native,
    )
    .unwrap();
    assert_eq!(
        records,
        vec![record.clone()],
        "discovery precedes startup acknowledgment"
    );
    let thread = uuid::Uuid::new_v4().to_string();
    holder
        .confirm(
            thread.clone(),
            super::super::tests::server_identity(),
            record.root.clone(),
        )
        .unwrap();
    // The confirmed server's commands get cgroups of their own.
    crate::daemon::process_scope::test_support::assert_commands_apart(record.root.pid as u32);
    holder.preserve();
    let cgroup = |pid: i32| {
        let content = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap();
        content
            .lines()
            .find_map(|line| line.strip_prefix("0::"))
            .unwrap()
            .to_owned()
    };
    let provider = cgroup(record.root.pid);
    let can_stop_command = if let Some(scope) = provider.strip_suffix("/provider") {
        let command: i32 = std::fs::read_to_string(working.path().join("command.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let command = cgroup(command);
        assert!(
            command
                .strip_prefix(scope)
                .is_some_and(|leaf| leaf.starts_with("/command-")),
            "{command} is not a fixture command in {scope}"
        );
        let leaf = std::path::Path::new("/sys/fs/cgroup").join(command.trim_start_matches('/'));
        let path = std::ffi::CString::new(leaf.as_os_str().as_encoded_bytes()).unwrap();
        for name in [c"user.oomd_ooms", c"user.oomd_kill"] {
            // SAFETY: the path, key and one-byte value are valid for this call.
            let result =
                unsafe { libc::setxattr(path.as_ptr(), name.as_ptr(), b"1".as_ptr().cast(), 1, 0) };
            assert_eq!(result, 0, "{}", io::Error::last_os_error());
        }
        std::fs::write(leaf.join("cgroup.kill"), "1").unwrap();
        true
    } else {
        false
    };
    drop(lease);
    let mut successor = first;
    successor.host_incarnation = crate::model::HostIncarnation::new("native-successor");
    assert!(
        inspect(&record, &successor).is_err(),
        "same UID without daemon lease is insufficient"
    );
    let _lease = crate::daemon::HostLease::acquire(&paths, &successor).unwrap();
    let (saved, exited) = inspect(&record, &successor).unwrap();
    assert!(!exited);
    assert_eq!(saved.confirmed_thread.as_ref(), Some(&thread));
    let (uncommitted, _) = adopt(&record, &source, &successor).unwrap();
    drop(uncommitted); // Simulate a failed local actor allocation.
    assert!(record.root.is_current());
    let (mut adopted, saved) = adopt(&record, &source, &successor).unwrap();
    assert_eq!(saved.confirmed_thread.as_ref(), Some(&thread));
    if can_stop_command {
        let mut event = libc::pollfd {
            fd: adopted.command_stop_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert!(
            event.fd >= 0,
            "the successor has a command-stop wake descriptor"
        );
        assert_eq!(unsafe { libc::poll(&mut event, 1, 5_000) }, 1);
        assert_ne!(event.revents & libc::POLLIN, 0);
        assert_eq!(
            adopted.take_command_stops(),
            vec![CommandStop {
                killer: crate::daemon::process_scope::Killer::Oomd,
                processes: Some(1)
            }]
        );
        assert!(adopted.take_command_stops().is_empty());
        assert!(
            !record.root.exited(),
            "a stopped command leaves Codex running"
        );
        assert!(!adopted.memory_exit());
    }
    assert!(temp.join(".git").is_dir());
    assert_eq!(saved.execution_environment.0["TMPDIR"], "tmp-base");
    let detached = adopted.preserve();
    assert!(record.root.is_current());
    let mut stale = detached.clone();
    stale.proof.host_incarnation = crate::model::HostIncarnation::new("stale-owner");
    assert!(stale.close().is_err());
    assert!(record.root.is_current());
    // This sibling of the holder is outside its subreaper tree. It can
    // still use the directory after the holder has reaped its provider.
    // Give reclamation that real process without a census of the build host.
    let mut outside = Command::new("/bin/cat")
        .env("TMPDIR", temp)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    cleanup_fixture::include_provider(outside.id() as i32);
    detached.close().unwrap();
    assert!(!record.root.is_current());
    let preserved = temp.join(".git").is_dir();
    assert!(outside.wait().unwrap().success());
    assert!(preserved);
    assert!(
        registry::discover(
            &registry::directory(Kind::Native).unwrap(),
            &successor.boot_id,
            Kind::Native
        )
        .unwrap()
        .is_empty()
    );
    // Teardown may finish after the daemon loses the Release reply. Its
    // exact durable receipt must permit retry without guessing from EOF.
    source.proof = Some(successor);
    let mut lost_reply = spawn(spec.clone(), source.clone()).unwrap();
    context.installed();
    let root = lost_reply.identity.record.root.clone();
    let control = lost_reply.control.as_ref().unwrap();
    control.shutdown(std::net::Shutdown::Read).unwrap();
    send(control, &Request::Release, TIMEOUT).unwrap();
    eventually("the exact lost Release receipt", || {
        lost_reply
            .identity
            .receipt(true, DetachedWork::Stop)
            .unwrap()
    });
    lost_reply.close().unwrap();
    assert!(!root.is_current());
    assert!(!lost_reply.identity.consume_receipt().unwrap());
    // Simulate losing local startup installation after the helper created
    // its record. The startup owner consumes its own late receipt too.
    let mut uninstalled = spawn(spec, source).unwrap();
    let root = uninstalled.identity.record.root.clone();
    uninstalled.release_on_drop = false;
    drop(uninstalled);
    eventually("proved startup cleanup", || {
        context.reconcile_cleanup().unwrap() != LaunchOutcome::Uncertain
    });
    assert_eq!(context.outcome(), LaunchOutcome::TeardownProved);
    assert!(!root.is_current());
    assert!(
        std::fs::read_dir(registry::directory(Kind::Native).unwrap())
            .unwrap()
            .all(|entry| entry
                .unwrap()
                .path()
                .extension()
                .is_none_or(|extension| extension != "closed"))
    );
}

#[test]
fn original_directory_pin_survives_native_adoption_and_path_replacement() {
    const STAGE: &str = "CAGENTS_NATIVE_DIRECTORY_PIN_TEST";
    if std::env::var_os(STAGE).is_none() {
        let root = tempfile::tempdir().unwrap();
        let name = std::thread::current().name().unwrap().to_owned();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--nocapture"])
            .env(STAGE, "1")
            .env("XDG_RUNTIME_DIR", root.path())
            .env("XDG_DATA_HOME", root.path().join("data"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().join("cwd");
    std::fs::create_dir(&cwd).unwrap();
    std::fs::write(cwd.join("marker"), "original").unwrap();
    std::fs::write(
        cwd.join("provider"),
        "#!/bin/sh\nIFS= read -r marker < marker\nprintf '%s' \"$marker\" > observed\nexec /bin/sleep 60\n",
    )
    .unwrap();
    std::fs::set_permissions(cwd.join("provider"), std::fs::Permissions::from_mode(0o700)).unwrap();
    struct RestorePermissions([PathBuf; 2]);
    impl Drop for RestorePermissions {
        fn drop(&mut self) {
            for path in &self.0 {
                let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
            }
        }
    }
    let _permissions = RestorePermissions([cwd.clone(), root.path().join("moved")]);
    // Existing executable/file access needs traversal, not list permission.
    std::fs::write(cwd.join("observed"), "").unwrap();
    std::fs::set_permissions(&cwd, std::fs::Permissions::from_mode(0o111)).unwrap();
    let expected =
        crate::agent_execution::DirectoryIdentity::from_metadata(&std::fs::metadata(&cwd).unwrap());
    let mut source = super::super::tests::recovery().source;
    let boot = crate::daemon::read_boot_id().unwrap();
    source.proof.as_mut().unwrap().boot_id = boot.clone();
    source
        .owned_codex_listener
        .as_mut()
        .unwrap()
        .allocator
        .boot_id = boot;
    source.launch.recipe.program = "./provider".into();
    source.launch.recipe.working_directory = cwd.clone();
    // The published source keeps its exact issued --remote ownership;
    // only the executable ProcessSpec below is the local test fixture.
    assert!(source.owns_codex_listener());
    let mut stripped = source.clone();
    stripped.launch.recipe.arguments.clear();
    assert!(!stripped.owns_codex_listener());
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        transport: TransportSpec::OwnedUnixWebSocket {
            socket: source.owned_codex_listener.as_ref().unwrap().socket.clone(),
        },
        program: "./provider".into(),
        arguments: Vec::new(),
        working_directory: cwd.clone(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let proof = source.proof.clone().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    assert_eq!(
        spawn(spec.clone(), stripped).err().as_deref(),
        Some("Native holder has inconsistent ownership evidence"),
        "a source without the issued listener must still fail before provider creation"
    );
    // What the project holds the conversation to goes with its server as well.
    let limits = ProjectLimits::of(Some(&crate::project_trust::CodexTrust {
        limits: BTreeMap::from([("sandbox", "read-only")]),
        ..Default::default()
    }));
    assert!(matches!(limits, ProjectLimits::Kept(_)));
    let mut holder = super::spawn(spec, source.clone(), limits.clone()).unwrap();
    let record = holder.identity.record.clone();
    let deadline = Instant::now() + TIMEOUT;
    while std::fs::read_to_string(cwd.join("observed"))
        .ok()
        .as_deref()
        != Some("original")
    {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    let moved = root.path().join("moved");
    #[cfg(target_os = "macos")]
    std::fs::set_permissions(&cwd, std::fs::Permissions::from_mode(0o311)).unwrap();
    std::fs::rename(&cwd, &moved).unwrap();
    #[cfg(target_os = "macos")]
    std::fs::set_permissions(&moved, std::fs::Permissions::from_mode(0o111)).unwrap();
    std::fs::create_dir(&cwd).unwrap();
    std::fs::write(cwd.join("marker"), "replacement").unwrap();
    // Missing additive capability fields decode as unsupported for old peers.
    let mut legacy = serde_json::to_value(Report::Started {
        protocol: PROTOCOL,
        record: record.clone(),
        directory_pin: true,
        sparing_release: true,
    })
    .unwrap();
    let started = legacy["Started"].as_object_mut().unwrap();
    started.remove("directory_pin");
    started.remove("sparing_release");
    assert!(matches!(
        serde_json::from_value::<Report>(legacy).unwrap(),
        Report::Started {
            directory_pin: false,
            sparing_release: false,
            ..
        }
    ));
    // A legacy capability refuses locally; the original control remains usable.
    holder.directory_pin = false;
    assert!(holder.pinned_launch_directory().is_err());
    holder.directory_pin = true;
    assert_eq!(holder.pinned_launch_directory().unwrap().0, expected);
    let thread = uuid::Uuid::new_v4().to_string();
    holder
        .confirm(
            thread.clone(),
            super::super::tests::server_identity(),
            record.root.clone(),
        )
        .unwrap();
    let detached = holder.preserve();
    struct Cleanup(super::super::Detached);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = self.0.close();
        }
    }
    let _cleanup = Cleanup(detached);
    let (mut adopted, recovery) = adopt(&record, &source, &proof).unwrap();
    assert_eq!(recovery.project_limits, limits);
    let (identity, pin) = adopted.pinned_launch_directory().unwrap();
    assert_eq!(identity, expected);
    #[cfg(target_os = "linux")]
    assert_ne!(
        unsafe { libc::fcntl(pin.as_raw_fd(), libc::F_GETFL) } & libc::O_PATH,
        0
    );
    let fd = unsafe {
        libc::openat(
            pin.as_raw_fd(),
            c"marker".as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC,
        )
    };
    assert!(fd >= 0);
    let mut text = String::new();
    unsafe { std::fs::File::from_raw_fd(fd) }
        .read_to_string(&mut text)
        .unwrap();
    assert_eq!(text, "original");
    assert_eq!(
        std::fs::read_to_string(cwd.join("marker")).unwrap(),
        "replacement"
    );
    // Relay one real holder pin reply, then deliberately expose only a
    // partial header to the client. Timeout must poison this stream without
    // sending Release or losing the real provider's original owner.
    let (control, mut partial) = UnixStream::pair().unwrap();
    let original = adopted.control.replace(control).unwrap();
    adopted.control_peer = Process::read(std::process::id() as i32).unwrap();
    let (finish, release) = std::sync::mpsc::sync_channel(1);
    let relay = std::thread::spawn(move || {
        assert!(matches!(
            receive::<Request>(&partial, TIMEOUT).unwrap(),
            Some(Request::PinnedLaunchDirectory)
        ));
        send(&original, &Request::PinnedLaunchDirectory, TIMEOUT).unwrap();
        let (reply, rights) = crate::descriptor_frame::receive_json_with_fds_until::<
            Result<crate::agent_execution::DirectoryIdentity, String>,
        >(
            &original,
            Instant::now() + TIMEOUT,
            MAX_FRAME,
            1,
            crate::descriptor_frame::FrameByteOrder::BigEndian,
        )
        .unwrap();
        assert_eq!(reply.unwrap(), expected);
        assert_eq!(rights.len(), 1);
        partial.write_all(&20_u32.to_be_bytes()[..2]).unwrap();
        release
            .recv_timeout(TIMEOUT + Duration::from_secs(5))
            .unwrap();
        let mut byte = 0_u8;
        assert_eq!(
            unsafe {
                libc::recv(
                    partial.as_raw_fd(),
                    (&raw mut byte).cast(),
                    1,
                    libc::MSG_DONTWAIT,
                )
            },
            -1
        );
        assert_eq!(io::Error::last_os_error().kind(), io::ErrorKind::WouldBlock);
        // Dropping the original control preserves the confirmed holder.
    });
    assert!(adopted.pinned_launch_directory().is_err());
    assert!(adopted.control_poisoned);
    assert!(record.root.is_current());
    assert!(
        adopted
            .confirm(
                thread,
                super::super::tests::server_identity(),
                record.root.clone()
            )
            .unwrap_err()
            .contains("framing")
    );
    assert!(
        adopted
            .update_source(source, None, None)
            .unwrap_err()
            .contains("framing")
    );
    finish.send(()).unwrap();
    relay.join().unwrap();
    assert!(record.root.is_current());
    adopted.close().unwrap();
    assert!(adopted.pinned_launch_directory().is_err());
    assert!(!record.root.is_current());
}

#[test]
fn native_directory_pin_refuses_an_exited_original_before_reap() {
    const STAGE: &str = "CAGENTS_NATIVE_DIRECTORY_EXIT_TEST";
    if std::env::var_os(STAGE).is_none() {
        let root = tempfile::tempdir().unwrap();
        let name = std::thread::current().name().unwrap().to_owned();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--nocapture"])
            .env(STAGE, "1")
            .env("XDG_RUNTIME_DIR", root.path())
            .env("XDG_DATA_HOME", root.path().join("data"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let fifo = directory.path().join("finish");
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    let mut source = super::super::tests::recovery().source;
    let boot = crate::daemon::read_boot_id().unwrap();
    source.proof.as_mut().unwrap().boot_id = boot.clone();
    source
        .owned_codex_listener
        .as_mut()
        .unwrap()
        .allocator
        .boot_id = boot;
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        transport: TransportSpec::OwnedUnixWebSocket {
            socket: source.owned_codex_listener.as_ref().unwrap().socket.clone(),
        },
        program: "/bin/sh".into(),
        arguments: vec!["-c".into(), "read line < finish".into()],
        working_directory: directory.path().into(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, source.proof.as_ref().unwrap()).unwrap();
    let mut holder = spawn(spec, source).unwrap();
    let root = holder.identity.record.root.clone();
    holder
        .confirm(
            uuid::Uuid::new_v4().to_string(),
            super::super::tests::server_identity(),
            root.clone(),
        )
        .unwrap();
    assert!(holder.pinned_launch_directory().is_ok());
    let original = pin_provider_process(&root).unwrap();
    ensure_provider_live(&original).unwrap();
    // Nonblocking opens only once the actual original shell is reading.
    use std::os::unix::fs::OpenOptionsExt;
    let deadline = Instant::now() + TIMEOUT;
    let mut writer = loop {
        match std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&fifo)
        {
            Ok(writer) => break writer,
            Err(error) if error.raw_os_error() == Some(libc::ENXIO) => {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("{error}"),
        }
    };
    writer.write_all(b"finish\n").unwrap();
    drop(writer);
    while ensure_provider_live(&original).is_ok() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        root.is_current(),
        "the original zombie is retained by its sole holder"
    );
    assert!(
        holder.pinned_launch_directory().is_err(),
        "process identity alone must not pass a kernel-exited root"
    );
    assert!(
        !holder.control_poisoned,
        "fully consumed semantic refusal is not a framing failure"
    );
    holder.close().unwrap();
    assert!(!root.is_current());
}

#[test]
fn lost_startup_connection_remains_uncertain_without_cleanup_receipt() {
    let (control, peer) = UnixStream::pair().unwrap();
    let outcome = std::sync::Arc::new(std::sync::Mutex::new(LaunchOutcome::Uncertain));
    let owner = StartupOwner {
        control,
        child: std::sync::Mutex::new(None),
        outcome: outcome.clone(),
        receipt: Default::default(),
        retiring: Default::default(),
    };
    drop(peer);
    assert_eq!(owner.cleanup().unwrap(), LaunchOutcome::Uncertain);
    assert_eq!(owner.cleanup().unwrap(), LaunchOutcome::Uncertain);
    // A late exact reaper receipt resolves the same retained owner.
    *outcome.lock().unwrap() = LaunchOutcome::TeardownProved;
    assert_eq!(owner.cleanup().unwrap(), LaunchOutcome::TeardownProved);
}

#[test]
fn failed_provider_spawn_retains_a_proven_cleanup_receipt() {
    const STAGE: &str = "CAGENTS_NATIVE_HOLDER_FAILED_SPAWN_TEST";
    if std::env::var_os(STAGE).is_none() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "chat::native_holder::transport::tests::failed_provider_spawn_retains_a_proven_cleanup_receipt", "--nocapture"])
            .env(STAGE, "1")
            .env("XDG_RUNTIME_DIR", directory.path())
            .env("XDG_DATA_HOME", directory.path().join("data"))
            .output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let mut source = super::super::tests::recovery().source;
    let boot = crate::daemon::read_boot_id().unwrap();
    source.proof.as_mut().unwrap().boot_id = boot.clone();
    source
        .owned_codex_listener
        .as_mut()
        .unwrap()
        .allocator
        .boot_id = boot;
    let context = std::sync::Arc::new(crate::chat::protocol::ExecutionContext::default());
    let directory = tempfile::tempdir_in("/var/tmp").unwrap();
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: Some(context.clone()),
        messages: None,
        transport: TransportSpec::OwnedUnixWebSocket {
            socket: source.owned_codex_listener.as_ref().unwrap().socket.clone(),
        },
        program: directory
            .path()
            .join("missing-provider")
            .to_string_lossy()
            .into_owned(),
        arguments: vec![],
        working_directory: directory.path().to_owned(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    let startup_error = spawn(spec, source)
        .err()
        .expect("the missing provider must fail in the actual helper");
    let deadline = Instant::now() + Duration::from_secs(3);
    while context.reconcile_cleanup().unwrap() == LaunchOutcome::Uncertain {
        assert!(
            Instant::now() < deadline,
            "failed startup lost its exact cleanup owner"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(context.outcome(), LaunchOutcome::TeardownProved);
    assert_eq!(
        context.reconcile_cleanup().unwrap(),
        LaunchOutcome::TeardownProved
    );
    assert!(
        registry::discover(
            &registry::directory(Kind::Native).unwrap(),
            &crate::daemon::read_boot_id().unwrap(),
            Kind::Native,
        )
        .unwrap()
        .is_empty()
    );
    assert_eq!(
        startup_error,
        format!(
            "Native holder startup failed: {}",
            io::Error::from_raw_os_error(libc::ENOENT)
        ),
        "the real helper must expose its original spawn failure, not an EOF acknowledgement"
    );
}

#[test]
fn partial_control_frames_obey_one_deadline_and_reject_oversized_allocation() {
    let (reader, mut writer) = UnixStream::pair().unwrap();
    writer.write_all(&10_u32.to_be_bytes()).unwrap();
    writer.write_all(b"{").unwrap();
    // The writer stays open, so only the deadline can end the receive.
    assert!(crate::test_timing::returns(
        "the partial receive",
        move || { receive::<Request>(&reader, Duration::from_millis(30)).is_err() }
    ));
    let (reader, mut writer) = UnixStream::pair().unwrap();
    writer
        .write_all(&((MAX_FRAME + 1) as u32).to_be_bytes())
        .unwrap();
    assert!(
        receive::<Request>(&reader, TIMEOUT)
            .err()
            .unwrap()
            .contains("length")
    );
}

/// A holder killed without its receipt, and so never able to answer a
/// Release, settles its close once its provider is gone too (#2426).
/// While the provider outlives it, the provider may still be running a
/// turn, and the close keeps refusing.
#[test]
fn a_holder_lost_with_its_provider_settles_its_close() {
    const STAGE: &str = "CAGENTS_NATIVE_HOLDER_LOST_TEST";
    if std::env::var_os(STAGE).is_none() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "chat::native_holder::transport::tests::a_holder_lost_with_its_provider_settles_its_close", "--nocapture"])
            .env(STAGE, "1").env("XDG_RUNTIME_DIR", directory.path())
            .env("XDG_DATA_HOME", directory.path().join("data"))
            .output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let mut source = super::super::tests::recovery().source;
    let boot = crate::daemon::read_boot_id().unwrap();
    source.proof.as_mut().unwrap().boot_id = boot.clone();
    source
        .owned_codex_listener
        .as_mut()
        .unwrap()
        .allocator
        .boot_id = boot;
    let socket = source.owned_codex_listener.as_ref().unwrap().socket.clone();
    let working = tempfile::tempdir_in("/var/tmp").unwrap();
    let context = std::sync::Arc::new(crate::chat::protocol::ExecutionContext::new(Some(
        std::sync::Arc::new(std::fs::File::open(working.path()).unwrap()),
    )));
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: Some(context.clone()),
        messages: None,
        transport: TransportSpec::OwnedUnixWebSocket { socket },
        program: "/bin/sleep".into(),
        arguments: vec!["60".into()],
        working_directory: working.path().to_owned(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let proof = source.proof.clone().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let mut holder = spawn(spec, source.clone()).unwrap();
    context.installed();
    let record = holder.identity.record.clone();
    let kill = |process: &Process| {
        unsafe { libc::kill(process.pid, libc::SIGKILL) };
        let deadline = Instant::now() + Duration::from_secs(10);
        while process.is_current() {
            assert!(Instant::now() < deadline, "the killed process never exited");
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    let evidence = || {
        registry::evidence(
            &registry::socket(&registry::directory(Kind::Native).unwrap(), source.id),
            Kind::Native,
        )
        .unwrap()
    };
    kill(&record.holder);
    assert!(record.root.is_current(), "the provider outlived its holder");
    holder.close_inner(false, DetachedWork::Stop).unwrap_err();
    assert_eq!(evidence(), Some(record.clone()));
    kill(&record.root);
    let result = holder.close_inner(false, DetachedWork::Stop);
    #[cfg(target_os = "linux")]
    {
        result.unwrap();
        assert_eq!(evidence(), None, "its record is retired as discovery would");
    }
    #[cfg(target_os = "macos")]
    {
        result.unwrap_err();
        assert_eq!(
            evidence(),
            Some(record),
            "a dead watcher cannot prove cleanup"
        );
    }
    drop(holder);
}

/// Runs `script` as a held provider, in a process with a runtime directory
/// of its own, and has `check` look at the holder while it lives.
#[cfg(target_os = "linux")]
fn held_provider(script: &str, check: impl FnOnce(&Holder)) {
    const STAGE: &str = "CAGENTS_NATIVE_PROVIDER_EXIT_TEST";
    if std::env::var_os(STAGE).is_none() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let name = std::thread::current().name().unwrap().to_owned();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--nocapture"])
            .env(STAGE, "1")
            .env("XDG_RUNTIME_DIR", directory.path())
            .env("XDG_DATA_HOME", directory.path().join("data"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let mut source = super::super::tests::recovery().source;
    let boot = crate::daemon::read_boot_id().unwrap();
    let listener = source.owned_codex_listener.as_mut().unwrap();
    listener.allocator.boot_id = boot.clone();
    let socket = listener.socket.clone();
    source.proof.as_mut().unwrap().boot_id = boot;
    let working = tempfile::tempdir_in("/var/tmp").unwrap();
    let context = std::sync::Arc::new(crate::chat::protocol::ExecutionContext::new(Some(
        std::sync::Arc::new(std::fs::File::open(working.path()).unwrap()),
    )));
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: Some(context.clone()),
        messages: None,
        transport: TransportSpec::OwnedUnixWebSocket { socket },
        program: "/bin/sh".into(),
        arguments: vec!["-c".into(), script.into()],
        working_directory: working.path().to_owned(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let proof = source.proof.clone().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let mut holder = spawn(spec, source).unwrap();
    context.installed();
    check(&holder);
    let note = exit_note(&holder);
    holder.close_inner(false, DetachedWork::Stop).unwrap();
    assert!(!note.exists(), "the note outlived its holder's record");
}

#[cfg(target_os = "linux")]
fn exit_note(holder: &Holder) -> PathBuf {
    registry::exit_note(
        &registry::directory(Kind::Native).unwrap(),
        holder.identity.record.terminal,
    )
}

/// How the held provider ended, once it has.
#[cfg(target_os = "linux")]
fn provider_exit(holder: &Holder) -> super::super::ProviderExit {
    let record = &holder.identity.record;
    super::super::exit::of(record, &record.root, Duration::from_secs(20))
        .expect("the provider did not end")
}

#[cfg(target_os = "linux")]
#[test]
fn a_holder_notes_how_its_provider_ended_and_what_it_printed_last() {
    use std::os::unix::fs::PermissionsExt;
    held_provider(
        r"printf 'starting\n\033[31mError:\033[0m it failed\n' >&2; exit 3",
        |holder| {
            let exit = provider_exit(holder);
            assert_eq!(exit.status.unwrap().code(), Some(3));
            assert_eq!(exit.stderr, b"starting\n\x1b[31mError:\x1b[0m it failed\n");
            let mode = std::fs::metadata(exit_note(holder)).unwrap().permissions();
            assert_eq!(mode.mode() & 0o777, 0o600);
            // A daemon started since finds it beside the record as well.
            assert_eq!(
                super::super::exit_report(&holder.identity.record, None),
                "Provider exited with exit status: 3\nProvider stderr (last 16 KiB): starting\nError: it failed"
            );
            // What it logs or saves leaves out what the provider printed.
            assert_eq!(
                super::super::exit_status_report(&holder.identity.record, None),
                "Provider exited with exit status: 3"
            );
        },
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_provider_that_printed_nothing_ends_with_its_status_alone() {
    held_provider("exit 4", |holder| {
        let exit = provider_exit(holder);
        assert_eq!(exit.status.unwrap().code(), Some(4));
        assert_eq!(exit.stderr, b"");
        assert_eq!(
            super::super::exit_report(&holder.identity.record, None),
            "Provider exited with exit status: 4"
        );
    });
}

#[cfg(target_os = "linux")]
#[test]
fn a_running_provider_has_no_end_and_a_killed_one_names_its_signal() {
    use std::os::unix::process::ExitStatusExt;
    held_provider("exec sleep 60", |holder| {
        assert_eq!(holder.provider_exit(), None);
        assert!(!exit_note(holder).exists());
        unsafe { libc::kill(holder.identity.record.root.pid, libc::SIGKILL) };
        let exit = provider_exit(holder);
        assert_eq!(exit.status.unwrap().signal(), Some(libc::SIGKILL));
    });
}

/// A provider that prints far more than a pipe holds is never kept waiting,
/// and only the end of it is kept.
#[cfg(target_os = "linux")]
#[test]
fn a_provider_that_floods_its_errors_neither_waits_nor_is_kept_whole() {
    held_provider(
        "head -c 2000000 /dev/zero | tr '\\0' x >&2; echo >&2; echo last >&2; exit 5",
        |holder| {
            let exit = provider_exit(holder);
            assert_eq!(exit.status.unwrap().code(), Some(5));
            assert_eq!(exit.stderr.len(), crate::chat::runtime::STDERR_KEPT);
            assert!(exit.stderr.ends_with(b"x\nlast\n"));
        },
    );
}

/// A holder started by a version without the note, or one that ended before
/// it could leave one, is answered for without a status and without a wait.
#[cfg(target_os = "linux")]
#[test]
fn an_end_no_holder_noted_is_only_an_end() {
    held_provider("echo unheard >&2; exit 6", |holder| {
        let noted = provider_exit(holder);
        assert_eq!(noted.status.unwrap().code(), Some(6));
        let record = &holder.identity.record;

        let mut older = record.clone();
        older.build.as_mut().unwrap().capabilities.clear();
        let mut gone = record.clone();
        gone.holder.start += 1;
        for record in [older, gone] {
            let asked = Instant::now();
            assert_eq!(
                super::super::exit::of(&record, &record.root, Duration::ZERO),
                Some(super::super::ProviderExit::default())
            );
            assert!(asked.elapsed() < Duration::from_secs(1));
        }
        assert_eq!(
            super::super::exit_report(
                &Record {
                    build: None,
                    ..record.clone()
                },
                None
            ),
            "Provider exited with no recorded status"
        );
    });
}

/// A holder whose daemon is lost without a Release still exits once its
/// provider is stopped, even when it can no longer record the release:
/// a removed runtime directory once kept one retrying for 20 hours. So does
/// one with a confirmed conversation, whose close was answered as failed.
#[test]
fn a_lost_holder_exits_when_its_release_cannot_be_recorded() {
    const STAGE: &str = "CAGENTS_NATIVE_HOLDER_UNRECORDED_TEST";
    if std::env::var_os(STAGE).is_none() {
        for stage in ["unconfirmed", "confirmed"] {
            let directory = tempfile::tempdir_in("/var/tmp").unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "chat::native_holder::transport::tests::a_lost_holder_exits_when_its_release_cannot_be_recorded", "--nocapture"])
                .env(STAGE, stage).env("XDG_RUNTIME_DIR", directory.path())
                .env("XDG_DATA_HOME", directory.path().join("data"))
                .output().unwrap();
            assert!(
                output.status.success(),
                "{stage}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        return;
    }
    let confirmed = std::env::var(STAGE).unwrap() == "confirmed";
    let mut source = super::super::tests::recovery().source;
    let boot = crate::daemon::read_boot_id().unwrap();
    source.proof.as_mut().unwrap().boot_id = boot.clone();
    source
        .owned_codex_listener
        .as_mut()
        .unwrap()
        .allocator
        .boot_id = boot;
    let socket = source.owned_codex_listener.as_ref().unwrap().socket.clone();
    let working = tempfile::tempdir_in("/var/tmp").unwrap();
    let context = std::sync::Arc::new(crate::chat::protocol::ExecutionContext::new(Some(
        std::sync::Arc::new(std::fs::File::open(working.path()).unwrap()),
    )));
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: Some(context.clone()),
        messages: None,
        transport: TransportSpec::OwnedUnixWebSocket { socket },
        program: "/bin/sleep".into(),
        arguments: vec!["60".into()],
        working_directory: working.path().to_owned(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    let mut holder = spawn(spec, source).unwrap();
    context.installed();
    assert!(
        !holder.is_durable(),
        "an unconfirmed server ends with its daemon"
    );
    let record = holder.identity.record.clone();
    if confirmed {
        holder
            .confirm(
                uuid::Uuid::new_v4().to_string(),
                super::super::tests::server_identity(),
                record.root.clone(),
            )
            .unwrap();
        assert!(holder.is_durable());
    }
    // A file stands where the receipts go, so none can be written. A missing
    // directory would only be made again.
    let receipts = registry::directory(Kind::Native).unwrap();
    std::fs::remove_dir_all(&receipts).unwrap();
    std::fs::write(&receipts, b"").unwrap();
    if confirmed {
        let control = holder.control.as_ref().unwrap();
        send(control, &Request::Release, TIMEOUT).unwrap();
        assert!(matches!(
            receive(control, CLOSE_TIMEOUT).unwrap(),
            Some(Report::Failed(_))
        ));
    }
    // The daemon is lost: its control connection closes without a Release
    // that was recorded.
    holder.release_on_drop = false;
    drop(holder);
    let deadline = Instant::now() + Duration::from_secs(15);
    while record.holder.is_current() {
        if Instant::now() >= deadline {
            // Only processes that are still these exact ones: a reaped
            // root's pid may already belong to something else.
            for process in [&record.holder, &record.root] {
                if process.is_current() {
                    unsafe { libc::kill(process.pid, libc::SIGKILL) };
                }
            }
            panic!("the holder kept retrying a release it cannot record");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(record.root.reaped(), "the holder stopped its provider");
}

#[cfg(target_os = "macos")]
#[test]
fn an_explicit_spare_keeps_resume_evidence_separate_from_exact_cleanup() {
    const STAGE: &str = "CAGENTS_NATIVE_SCOPED_SPARE_TEST";
    if std::env::var_os(STAGE).is_none() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "chat::native_holder::transport::tests::an_explicit_spare_keeps_resume_evidence_separate_from_exact_cleanup", "--nocapture"])
            .env(STAGE, "1").env("XDG_RUNTIME_DIR", directory.path())
            .env("XDG_DATA_HOME", directory.path().join("data"))
            .output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let mut source = super::super::tests::recovery().source;
    let boot = crate::daemon::read_boot_id().unwrap();
    source.proof.as_mut().unwrap().boot_id = boot.clone();
    let listener = source.owned_codex_listener.as_mut().unwrap();
    listener.allocator.boot_id = boot;
    let socket = listener.socket.clone();
    let working = tempfile::tempdir().unwrap();
    let context = std::sync::Arc::new(crate::chat::protocol::ExecutionContext::new(Some(
        std::sync::Arc::new(std::fs::File::open(working.path()).unwrap()),
    )));
    let proof = source.proof.clone().unwrap();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let working = working.path();
    let spec = ProcessSpec {
        program: "/bin/sh".into(),
        arguments: vec![
            "-c".into(),
            "/bin/sleep 10 & echo ready > ready; wait".into(),
        ],
        working_directory: working.to_owned(),
        environment: Default::default(),
        unset_environment: Default::default(),
        execution: Some(context.clone()),
        transport: TransportSpec::OwnedUnixWebSocket { socket },
        messages: None,
        stdout_noise: None,
        followed: false,
    };
    let mut holder = spawn(spec, source.clone()).unwrap();
    context.installed();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !working.join("ready").exists() {
        assert!(
            Instant::now() < deadline,
            "provider did not start its child"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let control = holder.control.as_ref().unwrap();
    send(control, &Request::ReleaseSparing, TIMEOUT).unwrap();
    assert!(matches!(
        receive(control, TIMEOUT).unwrap(),
        Some(Report::Failed(_))
    ));
    assert!(holder.identity.record.root.is_current());
    holder.close_inner(true, DetachedWork::Spare).unwrap();
    let receipt = super::super::closed_source(&source, &proof)
        .unwrap()
        .unwrap();
    assert_eq!(receipt.0, holder.identity.record);
    assert!(super::super::closed_source_for_stop(&source, &proof).is_err());
    assert!(holder.identity.receipt(true, DetachedWork::Spare).unwrap());
    assert!(!holder.identity.receipt(true, DetachedWork::Stop).unwrap());
    let startup = super::super::cleanup::Startup {
        terminal: source.id,
        holder: holder.identity.record.holder.clone(),
        proof,
    };
    assert!(!startup.consume().unwrap());
}

#[cfg(target_os = "macos")]
#[test]
fn prepared_update_retires_the_peer_and_preserves_detached_work_without_a_reply() {
    verify_prepared_update_release(false);
}

#[cfg(target_os = "macos")]
#[test]
fn prepared_update_retires_the_peer_after_source_eof_before_release() {
    verify_prepared_update_release(true);
}

#[cfg(target_os = "macos")]
fn verify_prepared_update_release(source_lost_before_release: bool) {
    use crate::upgrade::handoff::{Chat, Checkpoint, Store};
    use std::os::unix::process::CommandExt;

    const STAGE: &str = "CAGENTS_SCOPED_UPDATE_RELEASE_TEST";
    let thread = std::thread::current();
    let test = thread.name().unwrap();
    let dir_key = "CAGENTS_SCOPED_UPDATE_RELEASE_TEST_DIR";
    match std::env::var(STAGE).as_deref() {
        Ok("provider") => {
            let mut server = Command::new("/bin/sleep")
                .arg("30")
                .process_group(0)
                .spawn()
                .unwrap();
            let mut detached = Command::new("/bin/sleep");
            detached.arg("30");
            // SAFETY: the child just enters a private session before exec.
            unsafe {
                detached.pre_exec(|| {
                    if libc::setsid() < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                })
            };
            #[expect(
                clippy::zombie_processes,
                reason = "the detached child must outlive this stage; the parent test stops it through its pinned identity"
            )]
            let detached = detached.spawn().unwrap();
            let working = PathBuf::from(std::env::var_os(dir_key).unwrap());
            std::fs::write(
                working.join("children.tmp"),
                format!("{} {}", server.id(), detached.id()),
            )
            .unwrap();
            std::fs::rename(working.join("children.tmp"), working.join("children")).unwrap();
            server.wait().unwrap();
            return;
        }
        Ok("test") => {}
        _ => {
            let directory = tempfile::tempdir_in("/var/tmp").unwrap();
            let home = directory.path().join("home");
            std::fs::create_dir(&home).unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", test, "--nocapture"])
                .env("HOME", home)
                .env(STAGE, "test")
                .env(dir_key, directory.path())
                .env("XDG_RUNTIME_DIR", directory.path())
                .env("XDG_DATA_HOME", directory.path().join("data"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
    }
    let working = PathBuf::from(std::env::var_os(dir_key).unwrap());
    let mut source = super::super::tests::recovery().source;
    let boot = crate::daemon::read_boot_id().unwrap();
    source.proof.as_mut().unwrap().boot_id = boot.clone();
    let listener = source.owned_codex_listener.as_mut().unwrap();
    listener.allocator.boot_id = boot;
    let socket = listener.socket.clone();
    let proof = source.proof.clone().unwrap();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let context = std::sync::Arc::new(crate::chat::protocol::ExecutionContext::new(Some(
        std::sync::Arc::new(std::fs::File::open(&working).unwrap()),
    )));
    let spec = ProcessSpec {
        program: std::env::current_exe()
            .unwrap()
            .into_os_string()
            .into_string()
            .unwrap(),
        arguments: ["--exact", test, "--nocapture"].map(str::to_owned).into(),
        working_directory: working.clone(),
        environment: [
            (STAGE.to_owned(), "provider".to_owned()),
            (dir_key.to_owned(), working.display().to_string()),
        ]
        .into(),
        unset_environment: Default::default(),
        execution: Some(context.clone()),
        transport: TransportSpec::OwnedUnixWebSocket { socket },
        messages: None,
        stdout_noise: None,
        followed: false,
    };
    let mut holder = spawn(spec, source.clone()).unwrap();
    context.installed();
    let deadline = Instant::now() + Duration::from_secs(5);
    let children = loop {
        if let Ok(children) = std::fs::read_to_string(working.join("children")) {
            break children;
        }
        assert!(
            Instant::now() < deadline,
            "provider did not start its children"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    let mut children = children
        .split_whitespace()
        .map(|pid| Process::read(pid.parse().unwrap()).unwrap());
    let server = children.next().unwrap();
    let detached = children.next().unwrap();
    let pinned_detached = pin_provider_process(&detached).unwrap();
    struct StopDetached(crate::pinned_process::PinnedProcess);
    impl Drop for StopDetached {
        fn drop(&mut self) {
            let _ = self.0.signal(libc::SIGKILL);
        }
    }
    let _cleanup = StopDetached(pinned_detached);
    assert_ne!(server.pid, holder.identity.record.root.pid);
    let foreign = Process::read(std::process::id() as i32).unwrap();
    holder.observe_update_server(&foreign).unwrap_err();
    holder.verify_update_release().unwrap_err();
    holder.observe_update_server(&server).unwrap();
    holder.verify_update_release().unwrap();
    let control = holder.control.take().unwrap();
    if source_lost_before_release {
        let mut launch = source.launch.clone();
        launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        crate::chat::protocol::align_resume_identity(&mut launch).unwrap();
        let mut checkpoint = Checkpoint::new(
            proof.clone(),
            vec![],
            vec![],
            vec![Chat {
                source: source.clone(),
                launch,
                previous_sources: vec![],
            }],
        );
        checkpoint.preserve_carried = true;
        Store::discover().unwrap().save(&checkpoint).unwrap();
    } else {
        send(&control, &Request::ReleasePreparedUpdate, TIMEOUT).unwrap();
    }
    drop(control);
    let deadline = Instant::now() + Duration::from_secs(5);
    while holder.identity.record.holder.is_current() {
        assert!(
            Instant::now() < deadline,
            "prepared holder did not finish after EOF"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    holder.close_for_update().unwrap();
    assert!(server.reaped());
    assert!(holder.identity.record.root.reaped());
    assert!(detached.is_current());
    assert!(holder.identity.update_release_receipt().unwrap());
    let native = registry::directory(Kind::Native).unwrap();
    // Repeat the new receipt namespace beyond the ordinary per-pane scan
    // limit. Exact Stop still sees none of this scoped update evidence.
    for start in 1..=129 {
        std::fs::File::create(native.join(format!("{}-42-{start}.update-release", source.id)))
            .unwrap();
    }
    assert!(
        super::super::closed_source_for_stop(&source, &proof)
            .unwrap()
            .is_none()
    );
}

#[cfg(target_os = "linux")] // The fixture asserts reparenting to the holder as a subreaper.
#[test]
fn an_ordinary_release_leaves_what_the_provider_leaves() {
    const STAGE: &str = "CAGENTS_NATIVE_HOLDER_SPARING_TEST";
    if std::env::var_os(STAGE).is_none() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "chat::native_holder::transport::tests::an_ordinary_release_leaves_what_the_provider_leaves", "--nocapture"])
            .env(STAGE, "1").env("XDG_RUNTIME_DIR", directory.path())
            .env("XDG_DATA_HOME", directory.path().join("data"))
            .output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let mut source = super::super::tests::recovery().source;
    let boot = crate::daemon::read_boot_id().unwrap();
    source.proof.as_mut().unwrap().boot_id = boot.clone();
    source
        .owned_codex_listener
        .as_mut()
        .unwrap()
        .allocator
        .boot_id = boot;
    let socket = source.owned_codex_listener.as_ref().unwrap().socket.clone();
    let working = tempfile::tempdir_in("/var/tmp").unwrap();
    let context = std::sync::Arc::new(crate::chat::protocol::ExecutionContext::new(Some(
        std::sync::Arc::new(std::fs::File::open(working.path()).unwrap()),
    )));
    let fixture =
        crate::daemon::owned_children::test_support::provider_with_detached_work(working.path());
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: Some(context.clone()),
        messages: None,
        transport: TransportSpec::OwnedUnixWebSocket { socket },
        program: fixture.get_program().to_str().unwrap().into(),
        arguments: fixture
            .get_args()
            .map(|argument| argument.to_str().unwrap().into())
            .collect(),
        working_directory: working.path().to_owned(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let proof = source.proof.clone().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let mut holder = spawn(spec, source).unwrap();
    context.installed();
    assert!(holder.sparing_release);
    let holder_pid = holder.identity.record.holder.pid;
    let work = crate::daemon::owned_children::test_support::detached_work_under(
        working.path(),
        holder_pid,
    );
    let (detached, running, left) = (work.detached, work.running, work.left);
    let detached = Process::read(detached).unwrap();
    let running = Process::read(running).unwrap();
    let left = Process::read(left).unwrap();
    let holder_process = holder.identity.record.holder.clone();
    holder.close_inner(false, DetachedWork::Spare).unwrap();
    // Through the holder's own exit, after its last teardown.
    let deadline = Instant::now() + Duration::from_secs(10);
    while holder_process.is_current() {
        assert!(Instant::now() < deadline, "the holder did not exit");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        running.reaped(),
        "the provider stopped its own command as it quit"
    );
    assert!(
        [&detached, &left].into_iter().all(|process| {
            process.is_current() && crate::daemon::owned_children::test_support::alive(process.pid)
        }),
        "what the provider leaves running keeps running"
    );
    for process in [detached, left] {
        unsafe { libc::kill(process.pid, libc::SIGKILL) };
    }
}

#[cfg(target_os = "linux")]
#[test]
fn timed_park_requires_the_holder_capability_and_survives_a_lost_reply() {
    use crate::{account::scope::LaunchAccountScope, agent::Provider};

    const STAGE: &str = "CAGENTS_NATIVE_TIMED_PARK_TEST";
    if std::env::var_os(STAGE).is_none() {
        let name = std::thread::current().name().unwrap().to_owned();
        for legacy in [false, true] {
            let directory = tempfile::tempdir_in("/var/tmp").unwrap();
            let mut fixture = Command::new(std::env::current_exe().unwrap());
            fixture
                .args(["--exact", &name, "--nocapture"])
                .env(STAGE, "1")
                .env("XDG_RUNTIME_DIR", directory.path())
                .env("XDG_DATA_HOME", directory.path().join("data"));
            if legacy {
                fixture.env(LEGACY_CODEX_HELPER_TEST, "1");
            }
            let output = fixture.output().unwrap();
            assert!(
                output.status.success(),
                "legacy={legacy}\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
        }
        return;
    }

    let workspace = tempfile::tempdir_in("/var/tmp").unwrap();
    let mut source = super::super::tests::recovery().source;
    let boot = crate::daemon::read_boot_id().unwrap();
    source.proof.as_mut().unwrap().boot_id = boot.clone();
    let listener = source.owned_codex_listener.as_mut().unwrap();
    listener.allocator.boot_id = boot;
    let thread = uuid::Uuid::new_v4().to_string();
    source.launch.session_id = Some(thread.clone());
    let spec = ProcessSpec {
        transport: TransportSpec::OwnedUnixWebSocket {
            socket: listener.socket.clone(),
        },
        ..ProcessSpec::from(&crate::model::LaunchRecipe {
            program: "/usr/bin/sleep".into(),
            arguments: vec!["15".into()],
            working_directory: workspace.path().into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        })
    };
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let proof = source.proof.clone().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let mut holder = spawn(spec, source.clone()).unwrap();
    let server = holder.identity.record.root.clone();
    let identity = super::super::tests::server_identity();
    let provider_version = super::super::codex_version(&identity.user_agent)
        .unwrap()
        .to_owned();
    holder
        .confirm(thread.clone(), identity, server.clone())
        .unwrap();
    source.native_continuity = crate::chat::NativeContinuity::Durable { provider_version };

    let scope = LaunchAccountScope {
        provider: Provider::Codex,
        canonical_home: workspace.path().into(),
        device: 1,
        inode: 2,
        registered_id: None,
        purge_ids: vec![],
    };
    let launch = super::super::CodexParkedLaunch::capture(&scope, &BTreeMap::new());
    let park = |thread| {
        launch.park(
            thread,
            Some("fixture-model".into()),
            Some("medium".into()),
            serde_json::from_value(serde_json::json!({
                "approval": "on-request",
                "sandbox": {"type": "workspaceWrite"},
                "service_tier": null
            }))
            .unwrap(),
        )
    };
    let parked = park(thread);
    let capable = holder_releases_codex_helpers();
    assert_eq!(holder.can_park_codex_on_idle(), capable);
    if capable {
        let control = holder.control.take().unwrap();
        let wrong = Request::ReleaseParked(Box::new(park("another-thread".into())));
        send(&control, &wrong, TIMEOUT).unwrap();
        assert!(matches!(
            receive(&control, TIMEOUT).unwrap(),
            Some(Report::Failed(_))
        ));
        assert!(server.is_current());
        send(
            &control,
            &Request::ReleaseParked(Box::new(parked.clone())),
            TIMEOUT,
        )
        .unwrap();
        // The holder must persist the settings without a daemon reading
        // the reply or writing to the receipt.
        drop(control);
        holder.pending_codex_park = Some(parked.clone());
        holder.release_on_drop = false;
    } else {
        assert!(
            holder
                .close_with_parked_proof(false, DetachedWork::Spare, Some(&parked))
                .is_err()
        );
        assert!(server.is_current());
        holder.close_inner(true, DetachedWork::Spare).unwrap();
    }

    let deadline = Instant::now() + TIMEOUT;
    while holder.identity.record.holder.is_current() {
        assert!(Instant::now() < deadline, "the holder did not exit");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(server.reaped());
    if capable {
        // Runtime teardown retries with the usual flags after the actor
        // has gone. The retained exact owner must keep the timed receipt.
        holder.close_inner(false, DetachedWork::Spare).unwrap();
        holder.close_inner(false, DetachedWork::Spare).unwrap();
    }
    assert!(
        super::super::closed_source(&source, &proof)
            .unwrap()
            .is_some()
    );
    assert!(
        super::super::parked_codex_source(&source, &proof).unwrap() == capable.then_some(parked)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn sparing_close_reaps_the_bundled_codex_repl_but_spares_a_user_command() {
    const STAGE: &str = "CAGENTS_NATIVE_HOLDER_REPL_TEST";
    if std::env::var_os(STAGE).is_none() {
        let name = std::thread::current().name().unwrap().to_owned();
        for legacy in [false, true] {
            let directory = tempfile::tempdir_in("/var/tmp").unwrap();
            let mut fixture = Command::new(std::env::current_exe().unwrap());
            fixture
                .args(["--exact", &name, "--nocapture"])
                .env(STAGE, "1")
                .env("XDG_RUNTIME_DIR", directory.path())
                .env("XDG_DATA_HOME", directory.path().join("data"));
            if legacy {
                fixture.env(LEGACY_CODEX_HELPER_TEST, "1");
            }
            let output = fixture.output().unwrap();
            assert!(
                output.status.success(),
                "legacy={legacy}\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
        }
        return;
    }

    let workspace = tempfile::tempdir_in("/var/tmp").unwrap();
    let repl = workspace.path().join("cua_node/bin/node_repl");
    std::fs::create_dir_all(repl.parent().unwrap()).unwrap();
    std::fs::copy("/usr/bin/sleep", &repl).unwrap();
    let mut source = super::super::tests::recovery().source;
    let boot = crate::daemon::read_boot_id().unwrap();
    source.proof.as_mut().unwrap().boot_id = boot.clone();
    let listener = source.owned_codex_listener.as_mut().unwrap();
    listener.allocator.boot_id = boot;
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        transport: TransportSpec::OwnedUnixWebSocket {
            socket: listener.socket.clone(),
        },
        program: "/usr/bin/python3".into(),
        arguments: vec![
            "-c".into(),
            r#"
import pathlib, subprocess, time
program = 'cua_node/bin/node_repl'
helper = subprocess.Popen([program, '20'], stdin=subprocess.PIPE, stdout=subprocess.PIPE, process_group=0)
command = subprocess.Popen([program, '20'], stdin=subprocess.PIPE, stdout=subprocess.PIPE, start_new_session=True)
pathlib.Path('children.pending').write_text(f'{helper.pid} {command.pid}')
pathlib.Path('children.pending').rename('children')
time.sleep(20)
"#.into(),
        ],
        working_directory: workspace.path().into(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, source.proof.as_ref().unwrap()).unwrap();
    let mut holder = spawn(spec, source).unwrap();
    let server = holder.identity.record.root.clone();
    assert_eq!(
        super::super::cleanup::supports_capability(&holder.identity.record, CODEX_HELPER_SPARE),
        holder_releases_codex_helpers()
    );
    // The runtime records its WebSocket peer before confirming the thread.
    holder.observe_server(server.clone());
    holder
        .confirm(
            uuid::Uuid::new_v4().to_string(),
            super::super::tests::server_identity(),
            server.clone(),
        )
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let children = loop {
        if let Ok(children) = std::fs::read_to_string(workspace.path().join("children")) {
            break children;
        }
        assert!(
            Instant::now() < deadline,
            "the provider did not start its children"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    let mut children = children
        .split_whitespace()
        .map(|pid| Process::read(pid.parse().unwrap()).unwrap());
    let helper = children.next().unwrap();
    let helper_pin = pin_provider_process(&helper).unwrap();
    let command = children.next().unwrap();
    struct EndCommand(crate::pinned_process::PinnedProcess);
    impl Drop for EndCommand {
        fn drop(&mut self) {
            let _ = self.0.signal(libc::SIGKILL);
        }
    }
    let command = EndCommand(pin_provider_process(&command).unwrap());
    assert_eq!(
        codex_helpers::node_repls(&server).as_slice(),
        std::slice::from_ref(&helper)
    );

    holder.close_inner(false, DetachedWork::Spare).unwrap();
    assert!(server.reaped());
    assert!(helper_pin.exited().unwrap());
    if holder_releases_codex_helpers() {
        assert!(helper.reaped());
    }
    assert!(!command.0.exited().unwrap());
}

#[cfg(target_os = "linux")] // Beneath a private subreaper, which only Linux has.
#[test]
fn subreaper_close_reaps_tools_that_left_the_original_group() {
    const STAGE: &str = "CAGENTS_NATIVE_HOLDER_SUBREAPER_TEST";
    if std::env::var_os(STAGE).is_none() {
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "chat::native_holder::transport::tests::subreaper_close_reaps_tools_that_left_the_original_group", "--nocapture"])
            .env(STAGE, "1").output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    assert_eq!(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) }, 0);
    let directory = tempfile::tempdir().unwrap();
    let ready = directory.path().join("ready");
    let child = Command::new("/bin/sh")
        .args([
            "-c",
            "setsid sh -c 'echo $$ > \"$1\"; exec sleep 60' fixture \"$1\" & wait",
            "fixture",
        ])
        .arg(&ready)
        .process_group(0)
        .spawn()
        .unwrap();
    let mut server = Server(crate::daemon::owned_children::OwnedChildren::new(child));
    let deadline = Instant::now() + Duration::from_secs(3);
    let descendant = loop {
        if let Some(pid) = std::fs::read_to_string(&ready)
            .ok()
            .and_then(|raw| raw.trim().parse::<i32>().ok())
        {
            break pid;
        }
        assert!(
            Instant::now() < deadline,
            "provider tool never became ready"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    let identity = Process::read(descendant).unwrap();
    assert!(server.terminate(Duration::from_secs(2)).unwrap());
    assert!(!identity.is_current());
    let mut status = 0;
    assert_eq!(unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) }, -1);
    assert_eq!(
        io::Error::last_os_error().raw_os_error(),
        Some(libc::ECHILD)
    );
}

#[test]
fn send_and_receive_handle_would_block_and_report_clean_timeout() {
    fn shrink_socket_buffers(reader: &UnixStream, writer: &UnixStream) {
        let size: libc::c_int = 4096;
        // SAFETY: valid owned fds and initialized c_int buffer.
        unsafe {
            libc::setsockopt(
                writer.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                (&raw const size).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
            libc::setsockopt(
                reader.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVBUF,
                (&raw const size).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
    }

    fn saturate_nonblocking_writer(writer: &UnixStream) {
        writer.set_nonblocking(true).unwrap();
        for chunk_len in [4096_usize, 256, 1] {
            let chunk = vec![0_u8; chunk_len];
            loop {
                match (&*writer).write(&chunk) {
                    Ok(0) => panic!("socket unexpectedly closed while saturating buffer"),
                    Ok(_) => continue,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(error) => panic!("unexpected write error while saturating buffer: {error}"),
                }
            }
        }
    }

    // 1. Expired SO_RCVTIMEO (EAGAIN / WouldBlock) and Duration::ZERO both map
    //    cleanly to a timeout error instead of os error 11 or InvalidInput.
    let (reader, _writer) = UnixStream::pair().unwrap();
    let err = match receive::<Report>(&reader, Duration::from_millis(30)) {
        Err(err) => err,
        Ok(_) => panic!("expected read timeout error"),
    };
    assert_eq!(err, "Native holder read timed out");
    let zero_read = match receive::<Report>(&reader, Duration::ZERO) {
        Err(err) => err,
        Ok(_) => panic!("expected zero-duration read timeout"),
    };
    assert_eq!(zero_read, "Native holder read timed out");
    let zero_write = send(&_writer, &Report::Confirmed, Duration::ZERO).unwrap_err();
    assert_eq!(zero_write, "Native holder write timed out");

    // 2. Peer close (POLLHUP) during receive returns Ok(None) cleanly without spinning.
    let (reader, writer) = UnixStream::pair().unwrap();
    reader.set_nonblocking(true).unwrap();
    let closer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        drop(writer);
    });
    assert!(
        receive::<Report>(&reader, crate::test_timing::EVENTUALLY)
            .unwrap()
            .is_none()
    );
    closer.join().unwrap();

    // 3. On a nonblocking stream, WouldBlock before deadline waits for socket
    //    readability and completes once the reply arrives.
    let (reader, writer) = UnixStream::pair().unwrap();
    reader.set_nonblocking(true).unwrap();
    let sender = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(30));
        send(&writer, &Report::Confirmed, crate::test_timing::EVENTUALLY).unwrap();
    });
    let reply: Option<Report> = receive(&reader, crate::test_timing::EVENTUALLY).unwrap();
    assert!(matches!(reply, Some(Report::Confirmed)));
    sender.join().unwrap();

    // 4. Saturated nonblocking write retries through WouldBlock when the peer
    //    drains (using shrunk socket buffers to guarantee WouldBlock).
    let (mut reader, writer) = UnixStream::pair().unwrap();
    shrink_socket_buffers(&reader, &writer);
    writer.set_nonblocking(true).unwrap();
    let payload = Report::Failed("x".repeat(256 * 1024));
    let drain_reader = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(30));
        let mut sink = [0_u8; 8 * 1024];
        while let Ok(n) = reader.read(&mut sink) {
            if n == 0 {
                break;
            }
        }
    });
    send(&writer, &payload, crate::test_timing::EVENTUALLY).unwrap();
    drop(writer);
    drain_reader.join().unwrap();

    // 5. Saturated write reports a clean write timeout on both nonblocking and
    //    blocking (SO_SNDTIMEO) sockets, and returns an error cleanly on peer close.
    let (stalled_reader, stalled_writer) = UnixStream::pair().unwrap();
    shrink_socket_buffers(&stalled_reader, &stalled_writer);
    saturate_nonblocking_writer(&stalled_writer);
    let nonblocking_write_err =
        send(&stalled_writer, &payload, Duration::from_millis(30)).unwrap_err();
    assert_eq!(nonblocking_write_err, "Native holder write timed out");

    stalled_writer.set_nonblocking(false).unwrap();
    let blocking_write_err =
        send(&stalled_writer, &payload, Duration::from_millis(30)).unwrap_err();
    assert_eq!(blocking_write_err, "Native holder write timed out");

    drop(stalled_reader);
    let closed_write_err = send(
        &stalled_writer,
        &Report::Confirmed,
        crate::test_timing::EVENTUALLY,
    )
    .unwrap_err();
    assert_ne!(closed_write_err, "Native holder write timed out");
}

/// An earlier version takes only holders with a number it knows, and holders
/// outlive the version that started them.
#[test]
fn the_protocol_number_is_the_one_every_version_takes() {
    assert_eq!(PROTOCOL, 3);
}

#[cfg(target_os = "linux")]
#[test]
fn inspect_reports_exited_for_confirmed_zombie_server() {
    const STAGE: &str = "CAGENTS_NATIVE_ZOMBIE_INSPECT_TEST";
    if std::env::var_os(STAGE).is_none() {
        let root = tempfile::tempdir().unwrap();
        let name = std::thread::current().name().unwrap().to_owned();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--nocapture"])
            .env(STAGE, "1")
            .env("XDG_RUNTIME_DIR", root.path())
            .env("XDG_DATA_HOME", root.path().join("data"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let directory = tempfile::tempdir().unwrap();
    let fifo = directory.path().join("finish");
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    let mut source = super::super::tests::recovery().source;
    let boot = crate::daemon::read_boot_id().unwrap();
    source.proof.as_mut().unwrap().boot_id = boot.clone();
    source
        .owned_codex_listener
        .as_mut()
        .unwrap()
        .allocator
        .boot_id = boot;
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        transport: TransportSpec::OwnedUnixWebSocket {
            socket: source.owned_codex_listener.as_ref().unwrap().socket.clone(),
        },
        program: "/bin/sh".into(),
        arguments: vec!["-c".into(), "read line < finish".into()],
        working_directory: directory.path().into(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let proof = source.proof.clone().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let mut holder = spawn(spec, source).unwrap();
    let record = holder.identity.record.clone();
    holder
        .confirm(
            uuid::Uuid::new_v4().to_string(),
            super::super::tests::server_identity(),
            record.root.clone(),
        )
        .unwrap();
    let detached = holder.preserve();
    struct Cleanup(super::super::Detached);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = self.0.close();
        }
    }
    let cleanup = Cleanup(detached);

    let (_, exited_before) = inspect(&record, &proof).unwrap();
    assert!(
        !exited_before,
        "running confirmed server must not report exited"
    );

    let pin = pin_provider_process(&record.root).unwrap();
    use std::os::unix::fs::OpenOptionsExt;
    let deadline = Instant::now() + TIMEOUT;
    let mut writer = loop {
        match std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&fifo)
        {
            Ok(writer) => break writer,
            Err(error) if error.raw_os_error() == Some(libc::ENXIO) => {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("{error}"),
        }
    };
    writer.write_all(b"finish\n").unwrap();
    drop(writer);
    while ensure_provider_live(&pin).is_ok() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        record.root.is_current(),
        "confirmed server must remain an unreaped zombie owned by its holder"
    );

    let (_, exited_after) = inspect(&record, &proof).unwrap();
    assert!(
        exited_after,
        "inspect must report exited=true for a confirmed zombie server"
    );

    cleanup.0.close().unwrap();
    assert!(record.root.reaped());
}

#[test]
fn holder_exits_with_cleanup_proved_only_after_recording_release() {
    const STAGE: &str = "CAGENTS_NATIVE_CLEANUP_PROVED_EXIT_TEST";
    if std::env::var_os(STAGE).is_none() {
        let name = std::thread::current().name().unwrap().to_owned();
        for stage in ["unrecordable", "busy-retry"] {
            let directory = tempfile::tempdir_in("/var/tmp").unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &name, "--nocapture"])
                .env(STAGE, stage)
                .env("XDG_RUNTIME_DIR", directory.path())
                .env("XDG_DATA_HOME", directory.path().join("data"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{stage}: stdout={}\nstderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        return;
    }

    let stage = std::env::var(STAGE).unwrap();
    let mut source = super::super::tests::recovery().source;
    let boot = crate::daemon::read_boot_id().unwrap();
    source.proof.as_mut().unwrap().boot_id = boot.clone();
    source
        .owned_codex_listener
        .as_mut()
        .unwrap()
        .allocator
        .boot_id = boot.clone();
    let socket = source.owned_codex_listener.as_ref().unwrap().socket.clone();
    let working = tempfile::tempdir_in("/var/tmp").unwrap();
    let context = std::sync::Arc::new(crate::chat::protocol::ExecutionContext::new(Some(
        std::sync::Arc::new(std::fs::File::open(working.path()).unwrap()),
    )));
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: Some(context.clone()),
        messages: None,
        transport: TransportSpec::OwnedUnixWebSocket { socket },
        program: "/bin/sleep".into(),
        arguments: vec!["60".into()],
        working_directory: working.path().to_owned(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let proof = source.proof.clone().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();

    if stage == "unrecordable" {
        let mut holder = spawn(spec, source).unwrap();
        let record = holder.identity.record.clone();
        // Replace the receipts directory with a regular file so receipt
        // publication and discovery removal cannot succeed.
        let receipts = registry::directory(Kind::Native).unwrap();
        std::fs::remove_dir_all(&receipts).unwrap();
        std::fs::write(&receipts, b"").unwrap();
        holder
            .control
            .as_ref()
            .unwrap()
            .shutdown(std::net::Shutdown::Both)
            .unwrap();
        holder.release_on_drop = false;
        drop(holder);
        let deadline = Instant::now() + Duration::from_secs(15);
        while record.holder.is_current() {
            if Instant::now() >= deadline {
                for process in [&record.holder, &record.root] {
                    if process.is_current() {
                        unsafe { libc::kill(process.pid, libc::SIGKILL) };
                    }
                }
                panic!("the holder did not exit after unrecordable release");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(record.root.reaped());
        std::thread::sleep(Duration::from_millis(100));
        std::fs::remove_file(&receipts).unwrap();
        assert_eq!(
            context.reconcile_cleanup().unwrap(),
            LaunchOutcome::Uncertain,
            "failed receipt publication must not exit with CLEANUP_PROVED"
        );
        assert_eq!(
            context.outcome(),
            LaunchOutcome::Uncertain,
            "failed receipt publication must keep execution outcome Uncertain"
        );
        return;
    }

    // Pre-initialize the SQLite ledger with an unrelated receipt, then hold an
    // IMMEDIATE write lock longer than FINAL_RELEASE_BUSY_SLICE so the first
    // Drop release attempt fails busy and a retry must succeed.
    let directory = registry::directory(Kind::Native).unwrap();
    crate::secure_file::prepare_private_directory(&directory).unwrap();
    let mut seed_source = super::super::tests::recovery().source;
    seed_source.proof = Some(proof.clone());
    seed_source.owned_codex_listener.as_mut().unwrap().allocator = proof.clone();
    let seed_record = Record {
        version: 4,
        build: None,
        kind: Kind::Native,
        application: crate::instance::APPLICATION_ID.into(),
        boot,
        terminal: seed_source.id,
        holder: Process { pid: 1, start: 1 },
        root: Process { pid: 2, start: 2 },
    };
    super::super::publish_closed_source(&seed_record, &proof, &seed_source).unwrap();

    let mut holder = spawn(spec, source).unwrap();
    let record = holder.identity.record.clone();
    let detached = holder.identity.clone();
    let db_path = directory.join("close-receipts.sqlite");
    let (locked_tx, locked_rx) = std::sync::mpsc::sync_channel(1);
    let locker = std::thread::spawn(move || {
        let mut connection = rusqlite::Connection::open(db_path).unwrap();
        let tx = connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        locked_tx.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(2800));
        tx.commit().unwrap();
    });
    locked_rx.recv_timeout(TIMEOUT).unwrap();
    holder
        .control
        .as_ref()
        .unwrap()
        .shutdown(std::net::Shutdown::Both)
        .unwrap();
    holder.release_on_drop = false;
    drop(holder);
    locker.join().unwrap();

    let deadline = Instant::now() + Duration::from_secs(12);
    while record.holder.is_current() {
        assert!(
            Instant::now() < deadline,
            "the holder did not finish retrying release after SQLite lock cleared"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(record.root.reaped());
    assert!(
        registry::execution_record(&registry::socket(&directory, record.terminal))
            .unwrap()
            .is_none(),
        "discovery record must be retired after busy-lock retry succeeds"
    );
    assert!(
        detached.consume_receipt().unwrap(),
        "busy-lock retry must publish a consumable close receipt"
    );
    crate::test_timing::eventually("proved cleanup after busy-lock retry", || {
        context.reconcile_cleanup().unwrap() == LaunchOutcome::TeardownProved
    });
    assert_eq!(context.outcome(), LaunchOutcome::TeardownProved);
}

#[cfg(target_os = "linux")]
#[test]
fn release_parked_finishes_on_control_disconnect_after_slow_terminate() {
    use crate::{account::scope::LaunchAccountScope, agent::Provider};

    const STAGE: &str = "CAGENTS_NATIVE_PARKED_SLOW_TERMINATE_TEST";
    if std::env::var_os(STAGE).is_none() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let name = std::thread::current().name().unwrap().to_owned();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--nocapture"])
            .env(STAGE, "1")
            .env("XDG_RUNTIME_DIR", directory.path())
            .env("XDG_DATA_HOME", directory.path().join("data"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let workspace = tempfile::tempdir_in("/var/tmp").unwrap();
    let mut source = super::super::tests::recovery().source;
    let boot = crate::daemon::read_boot_id().unwrap();
    source.proof.as_mut().unwrap().boot_id = boot.clone();
    let listener = source.owned_codex_listener.as_mut().unwrap();
    listener.allocator.boot_id = boot;
    let thread = uuid::Uuid::new_v4().to_string();
    source.launch.session_id = Some(thread.clone());
    // The launcher forks a detached keeper process (in its own session so
    // ReleaseParked's sparing teardown does not kill it) which in turn spawns
    // the confirmed server and keeps that server unreaped until `reap-server`
    // appears, forcing the first `terminate(2s)` call to return `Ok(false)`.
    let spec = ProcessSpec {
        transport: TransportSpec::OwnedUnixWebSocket {
            socket: listener.socket.clone(),
        },
        ..ProcessSpec::from(&crate::model::LaunchRecipe {
            program: "/usr/bin/python3".into(),
            arguments: vec![
                "-c".into(),
                r#"
import os, pathlib, subprocess, time
if os.fork() == 0:
    os.setsid()
    server = subprocess.Popen(['/bin/sleep', '30'])
    pathlib.Path('pids.tmp').write_text(f'{os.getpid()} {server.pid}')
    pathlib.Path('pids.tmp').rename('pids')
    deadline = time.monotonic() + 20
    while not pathlib.Path('reap-server').exists() and time.monotonic() < deadline:
        time.sleep(0.02)
    server.wait()
    os._exit(0)
time.sleep(30)
"#
                .into(),
            ],
            working_directory: workspace.path().into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        })
    };

    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let proof = source.proof.clone().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let mut holder = spawn(spec, source.clone()).unwrap();
    let record = holder.identity.record.clone();

    let deadline = Instant::now() + TIMEOUT;
    let pids = loop {
        if let Ok(raw) = std::fs::read_to_string(workspace.path().join("pids")) {
            break raw;
        }
        assert!(Instant::now() < deadline, "fixture did not publish pids");
        std::thread::sleep(Duration::from_millis(10));
    };
    let mut pids = pids
        .split_whitespace()
        .map(|pid| Process::read(pid.parse().unwrap()).unwrap());
    let keeper = pids.next().unwrap();
    let server = pids.next().unwrap();
    struct StopKeeper(crate::pinned_process::PinnedProcess);
    impl Drop for StopKeeper {
        fn drop(&mut self) {
            let _ = self.0.signal(libc::SIGKILL);
        }
    }
    let _keeper_guard = StopKeeper(pin_provider_process(&keeper).unwrap());

    let identity = super::super::tests::server_identity();
    let provider_version = super::super::codex_version(&identity.user_agent)
        .unwrap()
        .to_owned();
    holder
        .confirm(thread.clone(), identity, server.clone())
        .unwrap();
    source.native_continuity = crate::chat::NativeContinuity::Durable { provider_version };

    let scope = LaunchAccountScope {
        provider: Provider::Codex,
        canonical_home: workspace.path().into(),
        device: 1,
        inode: 2,
        registered_id: None,
        purge_ids: vec![],
    };
    let parked = super::super::CodexParkedLaunch::capture(&scope, &BTreeMap::new()).park(
        thread,
        Some("fixture-model".into()),
        Some("medium".into()),
        serde_json::from_value(serde_json::json!({
            "approval": "on-request",
            "sandbox": {"type": "workspaceWrite"},
            "service_tier": null
        }))
        .unwrap(),
    );

    let control = holder.control.take().unwrap();
    holder.release_on_drop = false;
    send(
        &control,
        &Request::ReleaseParked(Box::new(parked.clone())),
        TIMEOUT,
    )
    .unwrap();
    let reply: Option<Report> = receive(&control, CLOSE_TIMEOUT).unwrap();
    match reply {
        Some(Report::Failed(message)) => {
            assert!(
                message.contains("still stopping"),
                "expected slow-terminate failure, got: {message}"
            );
        }
        _ => panic!("expected Report::Failed while server remained unreaped"),
    }

    // Disconnect control (simulating daemon loss) right after ReleaseParked's
    // initial terminate(2s) returned Ok(false), then let the keeper reap the
    // killed server. The holder must drop Residence and publish the parked
    // receipt instead of looping back into orphan().
    drop(control);
    std::fs::write(workspace.path().join("reap-server"), b"").unwrap();

    let deadline = Instant::now() + TIMEOUT + Duration::from_secs(5);
    while record.holder.is_current() {
        assert!(
            Instant::now() < deadline,
            "holder looped back into orphan instead of finishing ReleaseParked on disconnect"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(server.reaped());
    assert!(record.root.reaped());
    assert!(
        registry::evidence(
            &registry::socket(&registry::directory(Kind::Native).unwrap(), source.id),
            Kind::Native,
        )
        .unwrap()
        .is_none()
    );
    assert!(super::super::parked_codex_source(&source, &proof).unwrap() == Some(parked));
}
