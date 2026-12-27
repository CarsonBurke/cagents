#[cfg(target_os = "linux")]
#[test]
fn a_cancelled_holder_the_reaper_cannot_take_is_still_reaped() {
    let child = std::process::Command::new("/bin/sh")
        .args(["-c", "exit 0"])
        .spawn()
        .unwrap();
    let pid = child.id();
    let reservation = crate::daemon::child_reaper::reserve().unwrap();
    super::reap_cancelled_holder(child, reservation);
    // An unreaped child stays in /proc as a zombie; a reaped one is gone.
    let stat = format!("/proc/{pid}/stat");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::path::Path::new(&stat).exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "the cancelled holder was left unreaped"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

use super::*;

/// A pin of a child that has already been reaped.
fn reaped_child_pin() -> PinnedChild {
    let mut child = Command::new("true").spawn().unwrap();
    let pin = PinnedChild::of(&child).unwrap();
    child.wait().unwrap();
    pin
}

#[test]
fn failed_adoption_commit_acknowledgement_keeps_unconsumed_replay() {
    let (successor, holder) = UnixStream::pair().unwrap();
    send(&successor, &Request::CommitAdoption, &[]).unwrap();
    // The request remains queued after close. Darwin can still accept
    // writes after the peer only shuts down its read half.
    drop(successor);
    let body = serde_json::to_vec(&Request::CommitAdoption).unwrap();
    let mut frame = vec![0; 4 + body.len()];
    // SAFETY: the buffer is writable, the socket is live, and MSG_PEEK
    // leaves the queued request available to attend.
    let queued = unsafe {
        libc::recv(
            holder.as_raw_fd(),
            frame.as_mut_ptr().cast(),
            frame.len(),
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    assert_eq!(queued, frame.len() as isize);
    assert_eq!(frame[..4], (body.len() as u32).to_le_bytes());
    assert_eq!(frame[4..], body);
    let mut replay = Some(Replay {
        screen: "screen".into(),
        output: b"orphan-output".to_vec(),
        ..Replay::default()
    });
    let expected = replay.clone();
    // An already reaped root is never polled; its pin is ignored.
    let mut root = PtyRoot {
        pid: 0,
        pin: reaped_child_pin(),
        exit: Some(0),
        exited_survivors: Vec::new(),
        private_tmp: None,
        temp_cleanup: None,
        activity: None,
        orphans: None,
        conversation_reports: None,
    };
    let result = attend(&holder, &mut root, &mut None, &mut replay, None);
    assert!(matches!(result, Attendance::Lost));
    assert_eq!(replay, expected);

    let (successor, holder) = UnixStream::pair().unwrap();
    send(&successor, &Request::CommitAdoption, &[]).unwrap();
    send(&successor, &Request::Release, &[]).unwrap();
    let result = attend(&holder, &mut root, &mut None, &mut replay, None);
    assert!(matches!(result, Attendance::Release));
    assert!(matches!(
        receive::<Report>(&successor).unwrap(),
        Some((Report::AdoptionCommitted, _))
    ));
    assert!(replay.is_none());
}

#[test]
fn registered_orphans_keep_live_and_completed_results_without_a_deadline() {
    let now = Instant::now();
    assert_eq!(orphan_deadline(false, now), Some(now + ADOPTION_GRACE));
    assert_eq!(orphan_deadline(true, now), None);
    assert_eq!(orphan_deadline(true, now + ADOPTION_GRACE * 100), None);
}

#[test]
fn an_older_adopter_receives_only_the_original_terminal_descriptors() {
    let (successor, holder) = UnixStream::pair().unwrap();
    // Requests from before report custody do not have an opt-in field.
    send(
        &successor,
        &serde_json::json!({"Attach": {"protocol": PROTOCOL}}),
        &[],
    )
    .unwrap();
    let report_directory = tempfile::tempdir().unwrap();
    crate::secure_file::prepare_private_directory(report_directory.path()).unwrap();
    let mut command = command("true");
    let endpoint = Endpoint::bind_in(report_directory.path(), &mut command).unwrap();
    let directory = pin_launch_directory(&command).unwrap();
    let master = tempfile::tempfile().unwrap();
    let root = PinnedProcess::open(std::process::id()).unwrap();
    assert_eq!(
        hand_over(
            &holder,
            master.as_raw_fd(),
            std::process::id() as i32,
            &root,
            None,
            &[],
            &Replay::default(),
            None,
            &mut None,
            &directory,
            false,
            None,
            Some(&endpoint),
        )
        .unwrap(),
        Some(false)
    );
    let (reply, rights) = receive::<Report>(&successor).unwrap().unwrap();
    assert!(matches!(
        reply,
        Report::Attached {
            report_token: None,
            ..
        }
    ));
    assert_eq!(rights.len(), 2 + usize::from(cfg!(target_os = "linux")));
}

#[test]
fn an_adopter_that_stops_reading_cannot_hold_the_output_loop_forever() {
    let (successor, holder) = UnixStream::pair().unwrap();
    let limit: libc::c_int = 4096;
    // Keep the kernel buffer much smaller than the bounded replay frame.
    assert_eq!(
        unsafe {
            libc::setsockopt(
                holder.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                (&limit as *const libc::c_int).cast(),
                std::mem::size_of_val(&limit) as _,
            )
        },
        0
    );
    send(
        &successor,
        &Request::Attach {
            protocol: PROTOCOL,
            recovery: None,
            protect_replay: false,
            history_version: 0,
            macos_history: false,
            conversation_reports: false,
        },
        &[],
    )
    .unwrap();
    let descriptor = tempfile::tempfile().unwrap();
    let root = PinnedProcess::open(std::process::id()).unwrap();
    let directory = pin_launch_directory(&command("true")).unwrap();
    let started = Instant::now();
    // The successor stays open and never reads, so only the deadline can
    // end the handover.
    let error = crate::test_timing::returns("the handover", move || {
        hand_over(
            &holder,
            descriptor.as_raw_fd(),
            1,
            &root,
            None,
            &[],
            &Replay {
                output: vec![b'x'; DETACHED_OUTPUT],
                ..Replay::default()
            },
            None,
            &mut None,
            &directory,
            false,
            None,
            None,
        )
        .unwrap_err()
        .to_string()
    });
    assert_eq!(error, "descriptor frame deadline expired");
    assert!(started.elapsed() >= HANDOVER_TIMEOUT);
    drop(successor);
}

fn command(script: &str) -> CommandBuilder {
    let mut command = CommandBuilder::new("/bin/sh");
    command.args(["-c", script]);
    command.cwd("/");
    command
}

fn size() -> PtySize {
    PtySize {
        rows: 24,
        cols: 80,
        pixel_width: 0,
        pixel_height: 0,
    }
}

fn read_until(master: &PtyMaster, needle: &str) -> String {
    let mut file = File::from(master.duplicate().unwrap());
    let mut output = Vec::new();
    let mut buffer = [0u8; 4096];
    let deadline = Instant::now() + Duration::from_secs(5);
    while !String::from_utf8_lossy(&output).contains(needle) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "did not receive {needle:?}: {}",
            String::from_utf8_lossy(&output)
        );
        let mut ready = libc::pollfd {
            fd: file.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // Bound test fixture waits even when a shell defers its signal trap.
        let polled = unsafe {
            libc::poll(
                &mut ready,
                1,
                remaining.as_millis().min(i32::MAX as u128) as i32,
            )
        };
        if polled == 0 {
            continue;
        }
        if polled < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            panic!("poll fixture: {}", io::Error::last_os_error());
        }
        match file.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(read) => output.extend_from_slice(&buffer[..read]),
        }
    }
    String::from_utf8_lossy(&output).into_owned()
}

fn holder_pid(held: &Held) -> u32 {
    held.holder.process.as_ref().unwrap().child.id()
}

#[cfg(target_os = "linux")]
fn alive(pid: libc::pid_t) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| {
            let state = stat
                .rsplit_once(')')?
                .1
                .split_whitespace()
                .next()?
                .to_owned();
            Some(state != "Z" && state != "X")
        })
        .unwrap_or(false)
}

#[cfg(target_os = "macos")]
fn alive(pid: libc::pid_t) -> bool {
    match PinnedProcess::open(pid as u32) {
        Ok(pin) => !pin.exited().unwrap(),
        Err(error)
            if error.raw_os_error() == Some(libc::ESRCH)
                || error.kind() == io::ErrorKind::NotFound =>
        {
            false
        }
        Err(error) => panic!("cannot observe process {pid}: {error}"),
    }
}

fn wait_gone(pid: libc::pid_t) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while alive(pid) {
        assert!(
            Instant::now() < deadline,
            "process {pid} outlived its terminal"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

/// Passes a bound listener that nobody listens on yet, as `spawn` does, and
/// answers what the receiver's first client looks like before it says anything.
fn first_read_at_a_passed_listener(sender_keeps_it: bool) -> io::Result<usize> {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("s");
    let socket = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None).unwrap();
    socket
        .bind(&socket2::SockAddr::unix(&path).unwrap())
        .unwrap();
    let (daemon, holder) = UnixStream::pair().unwrap();
    crate::descriptor_frame::send_json_with_fds_until(
        &daemon,
        &(),
        &[socket.as_fd()],
        Instant::now() + START_TIMEOUT,
        MAX_FRAME as usize,
        1,
        crate::descriptor_frame::FrameByteOrder::LittleEndian,
    )
    .unwrap();
    let kept = sender_keeps_it.then_some(socket);
    // Darwin looks for sockets no process has open when any socket closes, on
    // a thread of its own.
    drop(UnixStream::pair().unwrap());
    thread::sleep(Duration::from_millis(200));
    let ((), mut passed) = crate::descriptor_frame::receive_json_with_fds_until(
        &holder,
        Instant::now() + START_TIMEOUT,
        MAX_FRAME as usize,
        1,
        crate::descriptor_frame::FrameByteOrder::LittleEndian,
    )
    .unwrap();
    drop(kept);
    let listener = UnixListener::from(passed.pop().unwrap());
    // SAFETY: listen takes scalar arguments on a descriptor this owns.
    assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 128) }, 0);
    let _client = UnixStream::connect(&path)?;
    let (served, _) = listener.accept()?;
    served.set_nonblocking(true)?;
    (&served).read(&mut [0])
}

#[test]
fn a_passed_listener_serves_when_its_sender_keeps_it_until_it_arrives() {
    let dropped = first_read_at_a_passed_listener(false);
    // TEMPORARY: what this system does when the sender lets go early.
    let _ = io::Write::write_all(
        &mut io::stderr(),
        format!("\nPROBE sender let go early: {dropped:?}\n").as_bytes(),
    );
    assert_eq!(
        first_read_at_a_passed_listener(true).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
}

#[test]
fn a_message_carries_its_descriptors() {
    let (left, right) = UnixStream::pair().unwrap();
    let (read, write) = std::io::pipe().unwrap();
    send(
        &left,
        &Report::Started {
            protocol: PROTOCOL,
            pid: 7,
            launch_directory: None,
            root_started: None,
            adopts_orphans: false,
            report_token: None,
        },
        &[write.as_raw_fd()],
    )
    .unwrap();
    send(
        &left,
        &Report::Exited {
            wait_status: 3,
            survivors: Vec::new(),
        },
        &[],
    )
    .unwrap();
    drop(write);

    let (report, descriptors) = receive::<Report>(&right).unwrap().unwrap();
    assert!(matches!(report, Report::Started { pid: 7, .. }));
    let [passed]: [OwnedFd; 1] = descriptors.try_into().unwrap();
    let mut passed = std::io::PipeWriter::from(passed);
    std::io::Write::write_all(&mut passed, b"through").unwrap();
    drop(passed);
    let mut text = String::new();
    (&read).read_to_string(&mut text).unwrap();
    assert_eq!(text, "through");

    let (report, descriptors) = receive::<Report>(&right).unwrap().unwrap();
    assert!(matches!(report, Report::Exited { wait_status: 3, .. }));
    assert!(descriptors.is_empty());
    drop(left);
    assert!(receive::<Report>(&right).unwrap().is_none());
}

#[test]
fn pinned_directory_before_launch_survives_replacement_for_relative_program_and_path() {
    const CHILD: &str = "CAGENTS_PINNED_DIRECTORY_CASE";
    const PRESENCE: &str = "CAGENTS_PINNED_DIRECTORY_AUTH_PRESENT";
    if std::env::var_os(CHILD).is_none() {
        let directory = tempfile::tempdir().unwrap();
        let stdout_path = directory.path().join("stdout.log");
        let stderr_path = directory.path().join("stderr.log");
        let present = std::env::var_os(crate::agent_execution::AUTHORITY_ENV).is_some();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "terminal::worker::holder::tests::pinned_directory_before_launch_survives_replacement_for_relative_program_and_path", "--nocapture", "--test-threads=1"])
            .env(CHILD, "1").env(PRESENCE, present.to_string())
            .stdin(Stdio::null())
            .stdout(File::create(&stdout_path).unwrap())
            .stderr(File::create(&stderr_path).unwrap()).spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                child.kill().unwrap();
                break child.wait().unwrap();
            }
            thread::sleep(Duration::from_millis(10));
        };
        let stdout = std::fs::read_to_string(&stdout_path).unwrap();
        let stderr = std::fs::read_to_string(&stderr_path).unwrap();
        print!("{stdout}");
        eprint!("{stderr}");
        if !status.success() {
            eprintln!("saved exact child logs: {}", directory.keep().display());
        }
        assert!(status.success(), "isolated pinned launch control failed");
        return;
    }
    assert_eq!(
        std::env::var(PRESENCE).unwrap(),
        std::env::var_os(crate::agent_execution::AUTHORITY_ENV)
            .is_some()
            .to_string()
    );
    let original_cwd = File::open(".").unwrap();
    for relative_path in [false, true] {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let original = directory.path().join("launch");
        let moved = directory.path().join("moved");
        std::fs::create_dir_all(original.join("bin")).unwrap();
        std::fs::write(original.join("payload"), "ORIGINAL_PAYLOAD\n").unwrap();
        let program = original.join("bin/probe");
        #[cfg(target_os = "linux")]
        let stat = "/usr/bin/stat -Lc 'PIN_ID:%d:%i' .";
        #[cfg(target_os = "macos")]
        let stat = "/usr/bin/stat -f 'PIN_ID:%d:%i' .";
        std::fs::write(
            &program,
            format!("#!/bin/sh\n{{ {stat}; /bin/cat payload; }} > observed\n"),
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut command = CommandBuilder::new(if relative_path {
            "probe"
        } else {
            "./bin/probe"
        });
        command.cwd(&original);
        command.env("PATH", "bin:/usr/bin:/bin");
        let pin = pin_launch_directory(&command).unwrap();
        std::fs::rename(&original, &moved).unwrap();
        std::fs::create_dir_all(original.join("bin")).unwrap();
        std::fs::write(original.join("payload"), "REPLACEMENT_PAYLOAD\n").unwrap();
        std::fs::write(
            original.join("bin/probe"),
            "#!/bin/sh\nprintf 'REPLACEMENT_EXEC\\n'\n",
        )
        .unwrap();
        std::fs::set_permissions(
            original.join("bin/probe"),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        // This is a dedicated exact self-exec case; never a UI/daemon cwd.
        enter_launch_directory(&mut command, &pin).unwrap();
        let (parked, mut child, _master) = launch::ParkedRoot::prepare(command, size()).unwrap();
        parked
            .start(None, Instant::now() + START_TIMEOUT)
            .unwrap()
            .unwrap();
        assert!(child.wait().unwrap().success());
        let output = std::fs::read_to_string(moved.join("observed")).unwrap();
        assert!(
            output.contains(&format!("PIN_ID:{}:{}", pin.0.device, pin.0.inode)),
            "{output}"
        );
        assert!(output.contains("ORIGINAL_PAYLOAD"), "{output}");
        assert!(!output.contains("REPLACEMENT"), "{output}");
        assert_eq!(
            crate::agent_execution::DirectoryIdentity::from_metadata(&pin.1.metadata().unwrap()),
            pin.0
        );
        assert_eq!(unsafe { libc::fchdir(original_cwd.as_raw_fd()) }, 0);
    }
}

#[test]
fn terminal_holder_spawns_in_the_directory_passed_by_host() {
    let directory = tempfile::tempdir().unwrap();
    let requested = directory.path().join("requested");
    let original = directory.path().join("original");
    std::fs::create_dir(&requested).unwrap();
    let mut command = command("echo started > launch-marker; echo ready; read line");
    command.cwd(&requested);
    let (identity, approved) = pin_launch_directory(&command).unwrap();
    std::fs::rename(&requested, &original).unwrap();
    std::fs::create_dir(&requested).unwrap();

    let (exits, _exited) = crossbeam_channel::bounded(1);
    let held = spawn_recoverable(command, size(), exits, None, false, Some(approved)).unwrap();
    read_until(&held.master, "ready");
    assert_eq!(held.launch_directory.as_ref().unwrap().0, identity);
    assert!(original.join("launch-marker").is_file());
    assert!(!requested.join("launch-marker").exists());
}

#[test]
fn adopted_terminal_transfers_the_same_original_launch_directory_and_child() {
    let directory = tempfile::tempdir().unwrap();
    let original = directory.path().join("launch");
    let moved = directory.path().join("moved");
    std::fs::create_dir(&original).unwrap();
    std::fs::write(original.join("payload"), "ORIGINAL_PAYLOAD\n").unwrap();
    #[cfg(target_os = "linux")]
    let stat = "/usr/bin/stat -Lc 'PIN_ID:%d:%i' .";
    #[cfg(target_os = "macos")]
    let stat = "/usr/bin/stat -f 'PIN_ID:%d:%i' .";
    let mut command = command(&format!(
        "echo started >> launches; {stat}; echo ready; read line; /bin/cat payload; echo PIN_DONE"
    ));
    command.cwd(&original);
    let (exits, _exited) = crossbeam_channel::bounded(1);
    let mut held = spawn(command, size(), exits).unwrap();
    let pin = held.launch_directory.as_ref().unwrap().clone();
    let child = registry::Process::read(held.child.pid()).unwrap();
    let holder = registry::Process::read(holder_pid(&held) as i32).unwrap();
    assert!(
        read_until(&held.master, "ready")
            .contains(&format!("PIN_ID:{}:{}", pin.0.device, pin.0.inode))
    );
    std::fs::rename(&original, &moved).unwrap();
    std::fs::create_dir(&original).unwrap();
    std::fs::write(original.join("payload"), "REPLACEMENT_PAYLOAD\n").unwrap();
    let socket = directory.path().join("holder.sock");
    held.holder
        .detach(&socket, b"original screen", None)
        .unwrap();
    drop(held);
    let (exits, exited) = crossbeam_channel::bounded(1);
    let adopted = adopt(&socket, exits).unwrap();
    assert_eq!(
        registry::Process::read(adopted.held.child.pid()).unwrap(),
        child
    );
    let peer = peer_credentials(&adopted.held.holder.control).unwrap();
    assert_eq!(registry::Process::read(peer.pid as i32).unwrap(), holder);
    let adopted_pin = adopted.held.launch_directory.as_ref().unwrap();
    assert_eq!(adopted_pin.0, pin.0);
    assert_eq!(
        crate::agent_execution::DirectoryIdentity::from_metadata(
            &adopted_pin.1.metadata().unwrap()
        ),
        pin.0
    );
    assert_ne!(
        crate::agent_execution::DirectoryIdentity::from_metadata(
            &std::fs::metadata(&original).unwrap()
        ),
        pin.0
    );
    assert_ne!(
        unsafe { libc::fcntl(adopted_pin.1.as_raw_fd(), libc::F_GETFD) } & libc::FD_CLOEXEC,
        0
    );
    let mut writer = File::from(adopted.held.master.duplicate().unwrap());
    std::io::Write::write_all(&mut writer, b"continue\n").unwrap();
    let output = read_until(&adopted.held.master, "PIN_DONE");
    assert!(output.contains("ORIGINAL_PAYLOAD"), "{output}");
    assert!(!output.contains("REPLACEMENT_PAYLOAD"));
    assert_eq!(
        exited
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap()
            .unwrap()
            .exit_code(),
        0
    );
    drop(adopted);
    assert_eq!(
        std::fs::read_to_string(moved.join("launches")).unwrap(),
        "started\n"
    );
    assert_eq!(
        crate::agent_execution::DirectoryIdentity::from_metadata(&pin.1.metadata().unwrap()),
        pin.0
    );
}

#[test]
fn anonymous_malformed_pin_refusal_never_releases_the_original() {
    const CHILD: &str = "CAGENTS_ANONYMOUS_PIN_REFUSAL_CASE";
    const PRESENCE: &str = "CAGENTS_ANONYMOUS_PIN_REFUSAL_AUTH_PRESENT";
    if std::env::var_os(CHILD).is_none() {
        // A pre-fix refusal could signal the socket peer. Keep that peer
        // in an exact self-exec child, never the parent test process.
        let directory = tempfile::tempdir().unwrap();
        let stdout_path = directory.path().join("stdout.log");
        let stderr_path = directory.path().join("stderr.log");
        let present = std::env::var_os(crate::agent_execution::AUTHORITY_ENV).is_some();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "terminal::worker::holder::tests::anonymous_malformed_pin_refusal_never_releases_the_original", "--nocapture", "--test-threads=1"])
            .env(CHILD, "1").env(PRESENCE, present.to_string())
            .stdin(Stdio::null())
            .stdout(File::create(&stdout_path).unwrap())
            .stderr(File::create(&stderr_path).unwrap()).spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                child.kill().unwrap();
                break child.wait().unwrap();
            }
            thread::sleep(Duration::from_millis(10));
        };
        let stdout = std::fs::read_to_string(&stdout_path).unwrap();
        let stderr = std::fs::read_to_string(&stderr_path).unwrap();
        print!("{stdout}");
        eprint!("{stderr}");
        if !status.success() {
            eprintln!("saved exact child logs: {}", directory.keep().display());
        }
        assert!(status.success(), "anonymous pin refusal control failed");
        return;
    }
    assert_eq!(
        std::env::var(PRESENCE).unwrap(),
        std::env::var_os(crate::agent_execution::AUTHORITY_ENV)
            .is_some()
            .to_string()
    );
    let directory = tempfile::tempdir().unwrap();
    let (exits, exited) = crossbeam_channel::bounded(1);
    let held = spawn(
        command("echo ready; read line; echo ORIGINAL_SURVIVED"),
        size(),
        exits,
    )
    .unwrap();
    assert!(read_until(&held.master, "ready").contains("ready"));
    let original_pid = held.child.pid();
    let master = held.master.duplicate().unwrap();
    let root = held.child.duplicate_pin().unwrap();
    let invalid_directory = tempfile::tempfile().unwrap();
    let expected = pin_launch_directory(&command("true")).unwrap().0;
    let socket = directory.path().join("anonymous.sock");
    let listener = crate::descriptor::bind(&socket).unwrap();
    let server = thread::spawn(move || {
        let (control, _) = crate::descriptor::accept(&listener).unwrap();
        control
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let (request, rights) = receive::<Request>(&control).unwrap().unwrap();
        assert!(matches!(
            request,
            Request::Attach {
                protocol: PROTOCOL,
                recovery: None,
                ..
            }
        ));
        assert!(rights.is_empty());
        crate::descriptor_frame::send_json_with_fds_until(
            &control,
            &Report::Attached {
                protocol: PROTOCOL,
                pid: original_pid,
                exited: None,
                screen: String::new(),
                output: String::new(),
                screen_lost: false,
                replay_history: false,
                launch_directory: Some(expected),
                root_started: RootPin::started(&root),
                adopts_orphans: false,
                report_token: None,
                exited_survivors: Vec::new(),
            },
            &[master.as_fd()]
                .into_iter()
                .chain(RootPin::rights(&root))
                .chain([invalid_directory.as_fd()])
                .collect::<Vec<_>>(),
            Instant::now() + Duration::from_secs(5),
            MAX_FRAME as usize,
            3,
            crate::descriptor_frame::FrameByteOrder::LittleEndian,
        )
        .unwrap();
        // EOF proves the refused setup dropped the connection without
        // sending Release/ReleaseProved or any other control request.
        assert!(receive::<Request>(&control).unwrap().is_none());
    });
    let (refused_exits, _refused_exited) = crossbeam_channel::bounded(1);
    let error = match adopt(&socket, refused_exits) {
        Ok(_) => panic!("regular file accepted as a launch directory"),
        Err(error) => error,
    };
    assert!(error.contains("launch directory"), "{error}");
    server.join().unwrap();
    assert!(alive(original_pid));
    assert!(!held.child.exited_within(Duration::ZERO).unwrap());
    let mut input = File::from(held.master.duplicate().unwrap());
    std::io::Write::write_all(&mut input, b"continue\n").unwrap();
    assert!(read_until(&held.master, "ORIGINAL_SURVIVED").contains("ORIGINAL_SURVIVED"));
    assert_eq!(
        exited
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap()
            .unwrap()
            .exit_code(),
        0
    );
    drop(held);
}

#[test]
fn legacy_and_malformed_launch_directory_descriptors_never_become_provenance() {
    let directory = tempfile::tempdir().unwrap();
    let file = File::open(directory.path()).unwrap();
    let identity =
        crate::agent_execution::DirectoryIdentity::from_metadata(&file.metadata().unwrap());
    // The root is this test process, whose pin Linux sends as a pidfd.
    let root = PinnedProcess::open(std::process::id()).unwrap();
    let decode = |protocol, identity, descriptors| {
        decode_held_descriptors(
            protocol,
            std::process::id() as libc::pid_t,
            RootPin::started(&root),
            identity,
            descriptors,
        )
    };
    let fds = |with_directory: bool| {
        let mut descriptors = vec![OwnedFd::from(tempfile::tempfile().unwrap())];
        descriptors.extend(
            RootPin::rights(&root)
                .into_iter()
                .map(|right| right.try_clone_to_owned().unwrap()),
        );
        if with_directory {
            descriptors.push(OwnedFd::from(file.try_clone().unwrap()));
        }
        descriptors
    };
    for protocol in 2..=4 {
        assert!(decode(protocol, None, fds(false)).unwrap().2.is_none());
        assert!(decode(protocol, Some(identity), fds(true)).is_err());
    }
    for unsupported in [0, 1, 6] {
        assert!(decode(unsupported, Some(identity), fds(true)).is_err());
    }
    assert!(decode(5, None, fds(true)).is_err());
    assert!(decode(5, Some(identity), fds(false)).is_err());
    let wrong = crate::agent_execution::DirectoryIdentity {
        inode: identity.inode.wrapping_add(1),
        ..identity
    };
    assert!(decode(5, Some(wrong), fds(true)).is_err());
    let mut regular = fds(false);
    regular.push(OwnedFd::from(tempfile::tempfile().unwrap()));
    assert!(decode(5, Some(identity), regular).is_err());
    assert_eq!(
        decode(5, Some(identity), fds(true)).unwrap().2.unwrap().0,
        identity
    );
    let not_cloexec = File::open(directory.path()).unwrap();
    assert_eq!(
        unsafe { libc::fcntl(not_cloexec.as_raw_fd(), libc::F_SETFD, 0) },
        0
    );
    assert!(checked_launch_directory(identity, Arc::new(not_cloexec)).is_err());
}

#[test]
fn an_invalid_explicit_launch_directory_refuses_before_any_root_starts() {
    let directory = tempfile::tempdir().unwrap();
    let marker = directory.path().join("started");
    for cwd in [
        directory.path().join("missing"),
        directory.path().join("regular"),
    ] {
        if cwd.ends_with("regular") {
            std::fs::write(&cwd, b"not a directory").unwrap();
        }
        let mut command = command(r#"printf started > "$PIN_STARTED""#);
        command.env("PIN_STARTED", &marker);
        command.cwd(&cwd);
        let (exits, _exited) = crossbeam_channel::bounded(1);
        let error = match spawn(command, size(), exits) {
            Ok(_) => panic!("invalid cwd launched a root"),
            Err(error) => error,
        };
        assert!(error.contains("pin terminal launch directory"), "{error}");
        assert!(!marker.exists());
    }
    // Truly absent cwd retains portable-pty's selected HOME fallback.
    let mut command = CommandBuilder::new("/bin/sh");
    command.args(["-c", "stty -echo; echo HOME_PIN_READY; read line"]);
    command.env("HOME", directory.path());
    let (exits, exited) = crossbeam_channel::bounded(1);
    let held = spawn(command, size(), exits).unwrap();
    assert_eq!(
        held.launch_directory.as_ref().unwrap().0,
        crate::agent_execution::DirectoryIdentity::from_metadata(
            &std::fs::metadata(directory.path()).unwrap()
        )
    );
    read_until(&held.master, "HOME_PIN_READY");
    let mut writer = File::from(held.master.duplicate().unwrap());
    std::io::Write::write_all(&mut writer, b"\n").unwrap();
    assert_eq!(
        exited
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap()
            .unwrap()
            .exit_code(),
        0
    );
}

#[cfg(target_os = "macos")]
#[test]
fn the_exact_pty_foreground_group_can_differ_from_its_root() {
    let mut fixture = CommandBuilder::new("/bin/bash");
    fixture.args([
        "-c",
        r#"set -m; /bin/bash -c 'printf "job:%d ready\n" "$$"; IFS= read -r line'; printf "job-finished\n""#,
    ]);
    let (exits, exited) = crossbeam_channel::bounded(1);
    let held = spawn(fixture, size(), exits).unwrap();
    let output = read_until(&held.master, " ready");
    let job = output
        .lines()
        .find_map(|line| line.strip_prefix("job:")?.strip_suffix(" ready"))
        .unwrap()
        .parse::<libc::pid_t>()
        .unwrap();
    assert_ne!(job, held.child.pid());
    assert_eq!(held.child.foreground_group(&held.master), Some(job));

    let mut writer = File::from(held.master.duplicate().unwrap());
    std::io::Write::write_all(&mut writer, b"\n").unwrap();
    assert!(read_until(&held.master, "job-finished").contains("job-finished"));
    assert_eq!(
        exited
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap()
            .unwrap()
            .exit_code(),
        0
    );
}

#[test]
fn a_held_root_runs_on_the_passed_pty_and_reports_its_exit() {
    let (exits, exited) = crossbeam_channel::bounded(1);
    let held = spawn(
        command("stty -echo; stty size; read line; exit 7"),
        size(),
        exits,
    )
    .unwrap();
    assert!(held.child.unreaped());
    crate::daemon::process_scope::test_support::assert_separate(
        holder_pid(&held),
        held.child.pid() as u32,
    );
    assert!(read_until(&held.master, "24 80").contains("24 80"));

    held.master
        .resize(PtySize {
            rows: 30,
            cols: 100,
            ..size()
        })
        .unwrap();
    let mut writer = File::from(held.master.duplicate().unwrap());
    std::io::Write::write_all(&mut writer, b"\n").unwrap();

    let status = exited
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(status.exit_code(), 7);
    assert!(!held.child.unreaped());
}

#[test]
fn crash_redraw_notifies_the_live_foreground_without_changing_dimensions() {
    let (exits, _exited) = crossbeam_channel::bounded(1);
    let held = spawn(
        command("trap 'echo redraw; stty size' WINCH; echo ready; while :; do read line; done"),
        size(),
        exits,
    )
    .unwrap();
    read_until(&held.master, "ready");
    held.master.request_redraw().unwrap();
    // Some shells defer traps while their read builtin waits for a whole
    // line. Release that wait; only SIGWINCH can print the redraw marker.
    let mut input = File::from(held.master.duplicate().unwrap());
    std::io::Write::write_all(&mut input, b"\n").unwrap();
    let output = read_until(&held.master, "24 80");
    assert!(output.contains("redraw"));
    let mut actual: libc::winsize = unsafe { std::mem::zeroed() };
    assert_eq!(
        unsafe { libc::ioctl(held.master.as_raw_fd(), libc::TIOCGWINSZ, &mut actual) },
        0
    );
    assert_eq!(
        (
            actual.ws_col,
            actual.ws_row,
            actual.ws_xpixel,
            actual.ws_ypixel
        ),
        (
            size().cols,
            size().rows,
            size().pixel_width,
            size().pixel_height
        )
    );
}

#[test]
fn the_root_leads_its_own_session_apart_from_its_holder() {
    let (exits, _exited) = crossbeam_channel::bounded(1);
    let held = spawn(command("read line"), size(), exits).unwrap();
    #[cfg(target_os = "linux")]
    let session = |pid: u32| {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        let fields: Vec<_> = stat
            .rsplit_once(')')
            .unwrap()
            .1
            .split_whitespace()
            .collect();
        (
            fields[1].parse::<i32>().unwrap(),
            fields[3].parse::<i32>().unwrap(),
        )
    };
    #[cfg(target_os = "macos")]
    let session = |pid: u32| {
        let record = crate::process::table::record(pid as libc::pid_t).unwrap();
        (record.bsd.pbsi_ppid as libc::pid_t, record.session.unwrap())
    };
    let holder = holder_pid(&held);
    let (holder_parent, holder_session) = session(holder);
    assert_eq!(holder_parent, std::process::id() as i32);
    assert_eq!(holder_session, holder as i32);
    let root = held.child.pid();
    let (root_parent, root_session) = session(root as u32);
    assert_eq!(root_parent, holder as i32);
    assert_eq!(root_session, root);
}

#[test]
fn same_parent_detach_adopt_close_reaps_the_original_holder_without_other_waits() {
    let reaper = crate::daemon::child_reaper::TestService::new(1);
    let directory = tempfile::tempdir().unwrap();
    struct Unrelated(Child);
    impl Drop for Unrelated {
        fn drop(&mut self) {
            if !matches!(self.0.try_wait(), Ok(Some(_))) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
    }
    let mut unrelated = Unrelated(
        Command::new("/bin/sh")
            .args(["-c", "exit 23"])
            .spawn()
            .unwrap(),
    );
    let (exits, _exited) = crossbeam_channel::bounded(1);
    let mut terminal = command("printf '%s' \"$TMPDIR\" > \"$1\"; echo ready; read line");
    let observed_tmp = directory.path().join("tmp-path");
    terminal.args([std::ffi::OsStr::new("fixture"), observed_tmp.as_os_str()]);
    terminal.env("XDG_RUNTIME_DIR", directory.path());
    terminal.env("TMPDIR", directory.path());
    let mut held = spawn_reserved(
        terminal,
        size(),
        exits,
        None,
        true,
        None,
        reaper.reserve().unwrap(),
    )
    .unwrap();
    read_until(&held.master, "ready");
    let private_tmp = PathBuf::from(std::fs::read_to_string(observed_tmp).unwrap());
    assert!(private_tmp.is_dir());
    let owner = registry::Process::read(holder_pid(&held) as i32).unwrap();
    let root = registry::Process::read(held.child.pid()).unwrap();
    assert_eq!(reaper.free(), 0);
    let socket = directory.path().join("custody.sock");
    held.holder.detach(&socket, b"screen", None).unwrap();
    drop(held);
    assert!(owner.is_current());
    assert!(root.is_current());
    assert!(private_tmp.is_dir(), "the detached root still uses TMPDIR");
    assert_eq!(reaper.retained_custody_error(), None);
    assert_eq!(
        reaper.free(),
        0,
        "live original child still owns its spawn credit"
    );
    let (exits, exited) = crossbeam_channel::bounded(1);
    let adopted = adopt(&socket, exits).unwrap().held;
    assert!(
        adopted.holder.process.is_none(),
        "adoption must not invent original wait authority"
    );
    assert_eq!(adopted.child.pid(), root.pid);
    assert!(private_tmp.is_dir(), "the adopted root still uses TMPDIR");
    adopted.child.kill().unwrap();
    exited
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();
    // Reaping proves the original child status. Linux reclamation also
    // needs a stable global census and is covered in codex_temp tests.
    #[cfg(target_os = "macos")]
    assert!(
        private_tmp.is_dir(),
        "Darwin retains potentially occupied directories"
    );
    drop(adopted);
    reaper.await_free(1);
    assert!(
        !owner.is_current(),
        "same-parent holder was observed but not reaped"
    );
    assert!(
        !root.is_current(),
        "the terminal holder did not reap its own root"
    );
    assert_eq!(
        unrelated.0.wait().unwrap().code(),
        Some(23),
        "another owner's child status was consumed"
    );
}

#[test]
fn detached_holder_transfer_failure_preserves_custody_until_explicit_exact_retry() {
    let reaper = crate::daemon::child_reaper::TestService::new(1);
    let directory = tempfile::tempdir_in("/var/tmp").unwrap();
    let (exits, _exited) = crossbeam_channel::bounded(1);
    let mut held = spawn_reserved(
        command("echo ready; read line"),
        size(),
        exits,
        None,
        false,
        None,
        reaper.reserve().unwrap(),
    )
    .unwrap();
    read_until(&held.master, "ready");
    let owner = registry::Process::read(holder_pid(&held) as i32).unwrap();
    let root = registry::Process::read(held.child.pid()).unwrap();
    let socket = directory.path().join("retry.sock");
    held.holder.detach(&socket, b"screen", None).unwrap();
    reaper.fail_wake(true);
    drop(held);
    assert!(reaper.is_suspended(owner.pid as u32));
    assert!(
        reaper
            .retained_custody_error()
            .unwrap()
            .contains("injected")
    );
    assert_eq!(reaper.free(), 0);
    assert!(
        reaper.reserve().is_err(),
        "failed handoff must not release admission credit"
    );
    assert!(owner.is_current() && root.is_current());
    // The failure preserves the helper without signalling it. A real
    // successor can still use its socket, close its root, and release it.
    let (exits, exited) = crossbeam_channel::bounded(1);
    let adopted = adopt(&socket, exits).unwrap().held;
    assert!(adopted.holder.process.is_none());
    let exact_exit = adopted
        .holder
        .original_process_descriptor()
        .unwrap()
        .unwrap();
    adopted.child.kill().unwrap();
    exited
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();
    drop(adopted);
    assert!(exact_exit.wait_for_exit(Duration::from_secs(5)).unwrap());
    assert!(
        owner.is_current(),
        "suspended service must not silently reap before recovery"
    );
    assert!(reaper.is_suspended(owner.pid as u32));
    reaper.fail_wake(false);
    let retry = reaper.retry_preserved().unwrap();
    assert_eq!((retry.rearmed, retry.retained), (1, 0));
    assert_eq!(reaper.retained_custody_error(), None);
    reaper.await_free(1);
    assert!(!owner.is_current() && !root.is_current());
    assert!(reaper.reserve().is_ok());
}

#[test]
fn failed_terminal_holder_spawn_returns_its_preallocated_child_credit() {
    let reaper = crate::daemon::child_reaper::TestService::new(1);
    let directory = tempfile::tempdir().unwrap();
    let reservation = reaper.reserve().unwrap();
    assert_eq!(reaper.free(), 0);
    let result = spawn_original(
        &mut Command::new(directory.path().join("missing-holder")),
        reservation,
    );
    assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::NotFound));
    assert_eq!(reaper.free(), 1);
    assert!(reaper.reserve().is_ok());
}

#[test]
fn normal_terminal_holder_close_returns_its_original_child_credit() {
    let reaper = crate::daemon::child_reaper::TestService::new(1);
    let (exits, exited) = crossbeam_channel::bounded(1);
    let held = spawn_reserved(
        command("echo ready; read line"),
        size(),
        exits,
        None,
        false,
        None,
        reaper.reserve().unwrap(),
    )
    .unwrap();
    read_until(&held.master, "ready");
    let owner = registry::Process::read(holder_pid(&held) as i32).unwrap();
    let root = registry::Process::read(held.child.pid()).unwrap();
    assert_eq!(reaper.free(), 0);
    // Normal worker shutdown waits for the holder's post-reap root report
    // before releasing the holder. Raw Held drop only promises a hangup.
    let root_identity = super::super::RootIdentity::capture(root.pid, None, None, None).unwrap();
    super::super::shutdown_child_exit(
        &held.child,
        Some(&root_identity),
        &exited,
        false,
        super::super::ShutdownBudget::PATIENT,
    )
    .expect("normal shutdown must confirm the exact root was reaped");
    assert!(!held.child.unreaped());
    assert_eq!(
        reaper.free(),
        0,
        "the original holder still owns its credit"
    );
    drop(held);
    assert_eq!(reaper.free(), 1);
    assert!(!owner.is_current());
    crate::test_timing::eventually("the normal holder close to end its root", || {
        !root.is_current()
    });
}

#[test]
fn releasing_a_holder_hangs_up_its_terminal() {
    let (exits, _exited) = crossbeam_channel::bounded(1);
    let Held {
        master,
        child,
        holder,
        ..
    } = spawn(command("while :; do sleep 1; done"), size(), exits).unwrap();
    let root = child.pid();
    let holder_pid = holder.process.as_ref().unwrap().child.id() as libc::pid_t;
    // The terminal hangs up once its last master closes.
    drop(master);
    drop(holder);
    assert!(!alive(holder_pid));
    wait_gone(root);
}

#[test]
fn a_holder_whose_daemon_vanishes_releases_itself() {
    let (exits, _exited) = crossbeam_channel::bounded(1);
    let Held {
        master,
        child,
        mut holder,
        ..
    } = spawn(command("while :; do sleep 1; done"), size(), exits).unwrap();
    let root = child.pid();
    let mut process = holder.process.take().unwrap();
    // A daemon that dies sends nothing; its descriptors simply close.
    drop(master);
    let _ = holder.control.shutdown(std::net::Shutdown::Both);
    drop(holder);
    let status = process.child.wait().unwrap();
    assert_eq!(status.code(), Some(0));
    wait_gone(root);
}

/// What a Claude terminal in `mode` was allowed when it started.
fn launched_in(mode: &str) -> Option<crate::agent_execution::permission::LaunchedCeiling> {
    use crate::agent_execution::permission::Ceiling;
    Some((&Ceiling::confirmed(crate::agent::Provider::Claude, Some(mode))).into())
}

#[test]
fn registered_holder_survives_sigkill_and_repeated_adoption_without_restarting_root() {
    const CHILD: &str = "CAGENTS_HOLDER_CRASH_FIXTURE";
    const COORDINATOR: &str = "CAGENTS_HOLDER_CRASH_COORDINATOR";
    if std::env::var_os(CHILD).is_none() && std::env::var_os(COORDINATOR).is_none() {
        // Receipt validation deliberately discovers the caller's runtime
        // and actual exclusive lease. Isolate the whole coordinator rather
        // than changing process-global environment in a parallel test.
        let directory = tempfile::Builder::new()
            .prefix("cagents-holder-close-long-runtime-xxxxxxxxxx-")
            .tempdir_in("/var/tmp")
            .unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "terminal::worker::holder::tests::registered_holder_survives_sigkill_and_repeated_adoption_without_restarting_root", "--nocapture"])
            .env_clear().env("PATH", "/usr/bin:/bin").env("HOME", directory.path())
            .env("XDG_RUNTIME_DIR", directory.path()).env(COORDINATOR, directory.path())
            .status().unwrap();
        assert!(
            status.success(),
            "isolated holder coordinator failed: {status}"
        );
        return;
    }
    if let Some(ready) = std::env::var_os(CHILD) {
        let proof = crate::model::HostSessionProof {
            host_session_id: crate::model::HostSessionId::new(uuid::Uuid::new_v4().to_string()),
            boot_id: crate::daemon::read_boot_id().unwrap(),
            host_incarnation: crate::model::HostIncarnation::new(uuid::Uuid::new_v4().to_string()),
        };
        let paths = crate::daemon::RuntimePaths::discover().unwrap();
        let recipe = crate::model::LaunchRecipe::shell("/".into()).unwrap();
        let source = crate::model::TerminalSession {
            id: crate::model::TerminalId::new(),
            launch: recipe,
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            transcript_path: None,
            resume_hint: None,
            continuity: crate::model::TerminalContinuity::DetachedSameBoot {
                host_session_id: proof.host_session_id.clone(),
                boot_id: proof.boot_id.clone(),
                host_incarnation: proof.host_incarnation.clone(),
            },
        };
        let recovery = Recovery {
            source,
            previous_sources: Vec::new(),
            relaunches: Vec::new(),
            options: crate::terminal::TerminalSpawnOptions::default(),
            execution_environment: None,
            execution_recipe: None,
            archived_history: None,
            launched_ceiling: launched_in("plan"),
        };
        let (exits, _exited) = crossbeam_channel::bounded(1);
        assert!(
            spawn_recoverable(
                command("exit 0"),
                size(),
                exits,
                Some(recovery.clone()),
                false,
                None,
            )
            .is_err(),
            "a complete proof without the daemon lease cannot register a holder"
        );
        let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
        let (exits, _exited) = crossbeam_channel::bounded(1);
        let mut command = command(
            "echo ready; while read line; do if [ \"$line\" = finish ]; then echo completed-result; exit 7; fi; echo still-running:$line; done",
        );
        command.env(REPORTER_ENV, std::env::current_exe().unwrap());
        let held = spawn_recoverable(command, size(), exits, Some(recovery), false, None).unwrap();
        assert!(held.conversation_reports.is_some());
        read_until(&held.master, "ready");
        crate::daemon::process_scope::test_support::assert_separate(
            holder_pid(&held),
            held.child.pid() as u32,
        );
        held.master
            .resize(PtySize {
                cols: 120,
                rows: 40,
                ..size()
            })
            .unwrap();
        std::fs::write(ready, "ready").unwrap();
        loop {
            thread::park();
        }
    }

    struct Cleanup {
        daemon: Child,
        holder: Option<PinnedProcess>,
    }
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = self.daemon.kill();
            let _ = self.daemon.wait();
            if let Some(holder) = &self.holder {
                let _ = holder.signal(libc::SIGKILL);
            }
        }
    }
    let directory = PathBuf::from(std::env::var_os(COORDINATOR).expect("isolated coordinator"));
    let ready = directory.as_path().join("ready");
    let daemon = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "terminal::worker::holder::tests::registered_holder_survives_sigkill_and_repeated_adoption_without_restarting_root", "--nocapture"])
        .env_clear().env("PATH", "/usr/bin:/bin").env("HOME", directory.as_path())
        .env("XDG_RUNTIME_DIR", directory.as_path()).env(CHILD, &ready)
        .spawn().unwrap();
    let mut cleanup = Cleanup {
        daemon,
        holder: None,
    };
    // The fixture starts two holders, one for the deliberate refusal.
    let deadline = Instant::now() + START_TIMEOUT * 2;
    while !ready.exists() {
        assert!(
            cleanup.daemon.try_wait().unwrap().is_none(),
            "fixture exited before acknowledgement"
        );
        assert!(
            Instant::now() < deadline,
            "fixture did not acknowledge its session"
        );
        thread::sleep(Duration::from_millis(10));
    }
    let holders = directory
        .as_path()
        .join(crate::instance::runtime_subdirectory())
        .join("holders");
    let boot = crate::daemon::read_boot_id().unwrap();
    let records = registry::discover(&holders, &boot).unwrap();
    assert_eq!(
        records.len(),
        1,
        "discovery must exist before startup is acknowledged"
    );
    let record = records[0].clone();
    cleanup.holder = Some(PinnedProcess::open(record.holder.pid as u32).unwrap());
    cleanup.daemon.kill().unwrap();
    cleanup.daemon.wait().unwrap();
    assert!(record.holder.is_current());
    assert!(record.root.is_current());
    let runtime = directory
        .as_path()
        .join(crate::instance::runtime_subdirectory());
    let paths = crate::daemon::RuntimePaths {
        directory: runtime.clone(),
        socket: runtime.join(crate::terminal::ipc::SOCKET_FILE_NAME),
        lock: runtime.join("cagentsd.lock"),
    };
    let replacement = crate::model::HostSessionProof {
        host_session_id: crate::model::HostSessionId::new("replacement"),
        boot_id: boot.clone(),
        host_incarnation: crate::model::HostIncarnation::new("replacement"),
    };
    let socket = registry::socket(&holders, record.terminal);
    assert!(
        inspect(&socket, &record, &replacement).is_err(),
        "same uid without the daemon lease is not adoption authority"
    );
    let lease = crate::daemon::HostLease::acquire(&paths, &replacement).unwrap();
    let mut reused = record.clone();
    reused.holder.start += 1;
    assert!(
        inspect(&socket, &reused, &replacement).is_err(),
        "a reused PID is not the recorded holder"
    );
    let (mut recovery, screen_lost) = inspect(&socket, &record, &replacement).unwrap();
    assert_eq!(
        screen_lost,
        !cfg!(any(target_os = "linux", target_os = "macos"))
    );
    assert_eq!((recovery.options.columns, recovery.options.rows), (120, 40));
    assert_eq!(recovery.launched_ceiling, launched_in("plan"));
    // A daemon of a version without it takes the terminal over.
    recovery.launched_ceiling = None;
    let original = recovery.source.clone();
    recovery.previous_sources.push(original.clone());
    recovery.source.continuity = crate::model::TerminalContinuity::DetachedSameBoot {
        host_session_id: crate::model::HostSessionId::new("replacement"),
        boot_id: boot.clone(),
        host_incarnation: crate::model::HostIncarnation::new("replacement"),
    };
    let mut changed = recovery.clone();
    changed.source.launch.arguments.push("different".into());
    assert!(
        recent_inspections()
            .lock()
            .unwrap()
            .iter()
            .any(|entry| entry.socket == socket && entry.record == record),
        "inspect must populate the one-shot adoption inspection cache"
    );
    let (exits, _exited) = crossbeam_channel::bounded(1);
    assert!(adopt_recoverable(&socket, exits, Some(changed)).is_err());
    assert!(
        !recent_inspections()
            .lock()
            .unwrap()
            .iter()
            .any(|entry| entry.socket == socket || entry.record.terminal == record.terminal),
        "attach must consume the cached inspection one-shot even on refusal"
    );
    assert!(
        record.root.is_current(),
        "refusing a changed launch must not release the holder"
    );
    let (exits, _exited) = crossbeam_channel::bounded(1);
    let adopted = adopt_recoverable(&socket, exits, Some(recovery.clone())).unwrap();
    assert_eq!(adopted.held.child.pid(), record.root.pid);
    assert!(adopted.held.conversation_reports.is_some());
    assert_eq!(
        adopted.replay_history,
        cfg!(any(target_os = "linux", target_os = "macos"))
    );
    if let Some(history) = &adopted.held.history {
        // The direct PTY reads below stand in for an unrecorded reader.
        history.invalidate();
    }
    let Held {
        master,
        child,
        mut holder,
        ..
    } = adopted.held;
    holder.commit_adoption().unwrap();
    let mut writer = File::from(master.duplicate().unwrap());
    std::io::Write::write_all(&mut writer, b"first\n").unwrap();
    assert!(read_until(&master, "still-running:first").contains("still-running:first"));
    drop(master);
    drop(child);
    // Simulate the next daemon's abrupt descriptor loss without Release.
    holder.detached = true;
    holder.control.shutdown(std::net::Shutdown::Both).unwrap();
    drop(holder);
    std::io::Write::write_all(&mut writer, b"rollback-replay\nrollback-replay\n").unwrap();
    drop(writer);
    drop(lease);
    let third = crate::model::HostSessionProof {
        host_session_id: crate::model::HostSessionId::new("third"),
        boot_id: boot.clone(),
        host_incarnation: crate::model::HostIncarnation::new("third"),
    };
    let lease = crate::daemon::HostLease::acquire(&paths, &third).unwrap();
    let (mut next, _) = inspect(&socket, &record, &third).unwrap();
    assert_eq!(next.previous_sources, vec![original.clone()]);
    assert_eq!(next.launched_ceiling, launched_in("plan"));
    let (current_only, _) = inspect_current(&socket, &record, &third).unwrap();
    assert_eq!(current_only.source, next.source);
    assert_eq!(current_only.launched_ceiling, next.launched_ceiling);
    // One that makes more of it doesn't change what the terminal started with.
    next.launched_ceiling = launched_in("bypassPermissions");
    assert!(current_only.previous_sources.is_empty());
    assert!(current_only.relaunches.is_empty());
    next.previous_sources.push(next.source.clone());
    next.source.continuity = crate::model::TerminalContinuity::DetachedSameBoot {
        host_session_id: crate::model::HostSessionId::new("third"),
        boot_id: boot.clone(),
        host_incarnation: crate::model::HostIncarnation::new("third"),
    };
    let mut without_immediate_source = next.clone();
    without_immediate_source.previous_sources.pop();
    let (exits, _) = crossbeam_channel::bounded(1);
    assert!(adopt_recoverable(&socket, exits, Some(without_immediate_source)).is_err());
    assert!(record.root.is_current());
    // The same successor can retry the identical allocation under its
    // existing lease, without fabricating a self-alias after a lost ACK.
    let retry_source = next.source.clone();
    let deadline = Instant::now() + Duration::from_secs(5);
    let replay = loop {
        let (exits, _) = crossbeam_channel::bounded(1);
        let Attachment::Parked(attempt) = attach(&socket, exits, Some(next.clone())).unwrap()
        else {
            panic!("the registered v5 holder must be parkable");
        };
        let output = attempt.0.output.clone();
        // Drop the parked custody as an abandoned successor would. No
        // acknowledgement or read of the PTY can consume its replay.
        drop(attempt);
        assert_eq!(next.source, retry_source);
        assert_eq!(
            crate::daemon::holder_registry::recovery_candidate(
                &socket,
                crate::daemon::holder_registry::Kind::Terminal,
            )
            .unwrap(),
            Some(record.clone()),
            "adoption rewrote the original holder role/identity"
        );
        if output.ends_with(b"\n")
            && String::from_utf8_lossy(&output)
                .lines()
                .filter(|line| *line == "still-running:rollback-replay")
                .count()
                == 2
        {
            break output;
        }
        assert!(
            Instant::now() < deadline,
            "orphan never buffered the fixture output"
        );
        thread::sleep(Duration::from_millis(10));
    };
    let (wire, _, _, archives_history) = inspect_replay(&socket, &record, &third, false).unwrap();
    assert!(archives_history);
    assert_eq!(wire.previous_sources, next.previous_sources[1..]);
    assert!(wire.archived_history.is_some());
    // The next owner follows the one there is, not one of its own making.
    let owned = |host: &str| crate::model::TerminalSession {
        continuity: crate::model::TerminalContinuity::DetachedSameBoot {
            host_session_id: crate::model::HostSessionId::new(host),
            boot_id: boot.clone(),
            host_incarnation: crate::model::HostIncarnation::new(host),
        },
        ..wire.source.clone()
    };
    let follows = |previous: crate::model::TerminalSession| {
        let current = Recovery {
            source: previous.clone(),
            ..wire.clone()
        };
        let next = Recovery {
            source: owned("fourth"),
            previous_sources: vec![previous],
            archived_history: None,
            ..wire.clone()
        };
        let next = next.transfer_history_from(&current).unwrap();
        next.preserves_history(&wire).unwrap()
    };
    assert!(follows(wire.source.clone()));
    assert!(!follows(owned("stranger")));
    assert_eq!(
        wire.with_history().unwrap().previous_sources,
        next.previous_sources
    );
    let (exits, _) = crossbeam_channel::bounded(1);
    let Attachment::Parked(retry) = attach(&socket, exits, Some(next.clone())).unwrap() else {
        panic!("the next candidate must be able to park the same terminal");
    };
    assert_eq!(retry.0.output, replay);
    drop(retry);
    let transcript = directory.join("unopened-parked-transcript");
    let mut session = next.source.clone();
    session.transcript_path = Some(transcript.clone());
    let (worker, promotion) = crate::terminal::TerminalHandle::spawn_parked_for_update(
        session,
        crate::terminal::TerminalConfig {
            adoption: Some(socket.clone()),
            holder_recovery: Some(next.clone()),
            initially_visible: false,
            ..Default::default()
        },
        None,
        |_| {},
        |_| Ok(()),
    )
    .unwrap();
    assert!(worker.is_parked_for_update());
    assert_eq!(
        worker.input(b"finish\n".to_vec()),
        Err(crate::terminal::TerminalSendError::Closed)
    );
    assert!(matches!(
        worker.close_checked(true),
        crate::terminal_ipc::TerminalCloseResult::Unknown(_)
    ));
    assert!(
        !transcript.exists(),
        "the candidate did not open a transcript before activation"
    );
    drop(promotion);
    crate::test_timing::eventually("the abandoned parked worker to exit", || {
        worker.is_completed()
    });
    assert!(
        record.root.is_current(),
        "dropping the promotion ticket kept the original root"
    );
    let (exits, _) = crossbeam_channel::bounded(1);
    let mut protected =
        attach_with_replay_protection(&socket, exits, Some(next.clone()), true, false, 0)
            .unwrap()
            .into_worker();
    assert_eq!(protected.output, replay);
    protected.held.holder.commit_adoption().unwrap();
    let mut writer = File::from(protected.held.master.duplicate().unwrap());
    protected.held.holder.leave_for_successor();
    drop(protected);
    std::io::Write::write_all(&mut writer, b"fresh-after-ack\n").unwrap();
    drop(writer);
    let deadline = Instant::now() + Duration::from_secs(5);
    let (mut adopted, exited) = loop {
        let (exits, exited) = crossbeam_channel::bounded(1);
        let adopted =
            attach_with_replay_protection(&socket, exits, Some(next.clone()), false, false, 0)
                .unwrap()
                .into_worker();
        if String::from_utf8_lossy(&adopted.output)
            .lines()
            .any(|line| line == "still-running:fresh-after-ack")
        {
            break (adopted, exited);
        }
        drop(adopted);
        assert!(
            Instant::now() < deadline,
            "holder did not buffer the fresh tail"
        );
        thread::sleep(Duration::from_millis(10));
    };
    assert!(adopted.screen.ends_with(&replay));
    assert!(!String::from_utf8_lossy(&adopted.output).contains("rollback-replay"));
    assert!(!String::from_utf8_lossy(&adopted.screen).contains("fresh-after-ack"));
    assert!(adopted.screen_lost);
    assert_eq!(adopted.held.child.pid(), record.root.pid);
    adopted.held.holder.commit_adoption().unwrap();
    let mut writer = File::from(adopted.held.master.duplicate().unwrap());
    std::io::Write::write_all(&mut writer, b"finish\n").unwrap();
    // Darwin drains slave output before completing the root's exit.
    #[cfg(target_os = "macos")]
    assert!(read_until(&adopted.held.master, "completed-result").contains("completed-result"));
    assert_eq!(
        exited
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap()
            .unwrap()
            .exit_code(),
        7
    );
    drop(writer);
    adopted.held.holder.detached = true;
    adopted
        .held
        .holder
        .control
        .shutdown(std::net::Shutdown::Both)
        .unwrap();
    drop(adopted);
    drop(lease);
    let final_proof = crate::model::HostSessionProof {
        host_session_id: crate::model::HostSessionId::new("completed"),
        boot_id: boot.clone(),
        host_incarnation: crate::model::HostIncarnation::new("completed"),
    };
    let _lease = crate::daemon::HostLease::acquire(&paths, &final_proof).unwrap();
    let (mut completed, _) = inspect(&socket, &record, &final_proof).unwrap();
    assert_eq!(completed.launched_ceiling, launched_in("plan"));
    completed.previous_sources.push(completed.source.clone());
    completed.source.continuity = crate::model::TerminalContinuity::DetachedSameBoot {
        host_session_id: final_proof.host_session_id.clone(),
        boot_id: boot,
        host_incarnation: final_proof.host_incarnation.clone(),
    };
    let (exits, exited) = crossbeam_channel::bounded(1);
    let mut restored = adopt_recoverable(&socket, exits, Some(completed)).unwrap();
    assert_eq!(restored.held.child.pid(), record.root.pid);
    assert_eq!(
        exited
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap()
            .unwrap()
            .exit_code(),
        7
    );
    #[cfg(target_os = "linux")]
    assert!(String::from_utf8_lossy(&restored.output).contains("completed-result"));
    restored.held.holder.commit_adoption().unwrap();
    // This fixture has observed the exact root exit and drained retained
    // output, equivalent to the completed worker's close disposition.
    restored.held.holder.prove_cleanup();
    drop(restored);
    wait_gone(record.root.pid);
    wait_gone(record.holder.pid);
    assert!(
        registry::discover(&holders, &crate::daemon::read_boot_id().unwrap())
            .unwrap()
            .is_empty()
    );
    assert!(!socket.exists(), "explicit release removes its endpoint");
    assert!(registry::cleanup::confirmed(&original, &record, &final_proof).unwrap());
    let mut replacement = record.clone();
    replacement.holder.start += 1;
    assert!(
        !registry::cleanup::confirmed(&original, &replacement, &final_proof).unwrap(),
        "same terminal descriptor does not prove a different holder's cleanup"
    );
    let mut wrong = original.clone();
    wrong.launch.arguments.push("different".into());
    assert!(!registry::cleanup::confirmed(&wrong, &record, &final_proof).unwrap());
    drop(_lease);
    let retry = crate::model::HostSessionProof {
        host_incarnation: crate::model::HostIncarnation::new("close-retry"),
        ..final_proof
    };
    let _lease = crate::daemon::HostLease::acquire(&paths, &retry).unwrap();
    assert!(
        registry::cleanup::confirmed(&original, &record, &retry).unwrap(),
        "terminal proof survives the daemon loss between paired cleanup and native receipt confirmation"
    );

    let unusable_transcript = directory.join("unusable-transcript");
    std::fs::create_dir(&unusable_transcript).unwrap();
    let source = crate::model::TerminalSession {
        id: crate::model::TerminalId::new(),
        continuity: crate::model::TerminalContinuity::DetachedSameBoot {
            host_session_id: retry.host_session_id.clone(),
            boot_id: retry.boot_id.clone(),
            host_incarnation: retry.host_incarnation.clone(),
        },
        transcript_path: Some(unusable_transcript),
        ..original
    };
    let recovery = Recovery {
        source: source.clone(),
        previous_sources: Vec::new(),
        relaunches: Vec::new(),
        options: Default::default(),
        execution_environment: None,
        execution_recipe: None,
        archived_history: None,
        launched_ceiling: None,
    };
    let (exits, _exited) = crossbeam_channel::bounded(1);
    let mut held = spawn_recoverable(
        command("echo ready; read line; [ \"$line\" = finish ]"),
        size(),
        exits,
        Some(recovery.clone()),
        false,
        None,
    )
    .unwrap();
    cleanup.holder = Some(PinnedProcess::open(holder_pid(&held)).unwrap());
    read_until(&held.master, "ready");
    let socket = registry::socket(&holders, source.id);
    held.holder.detach(&socket, b"", None).unwrap();
    drop(held);
    let (worker, mut promotion) = crate::terminal::TerminalHandle::spawn_parked_for_update(
        source,
        crate::terminal::TerminalConfig {
            adoption: Some(socket),
            holder_recovery: Some(recovery),
            initially_visible: false,
            ..Default::default()
        },
        None,
        |_| {},
        |_| Ok(()),
    )
    .unwrap();
    promotion.grant().unwrap();
    crate::test_timing::eventually("promotion despite an unusable transcript", || {
        promotion.outcome().unwrap().is_some()
    });
    assert!(!worker.startup_unresolved());
    assert!(worker.transcript_location().is_none());
    let events = worker.events();
    assert!(events.try_iter().any(|event| matches!(
        event,
        crate::terminal::TerminalEvent::Error {
            operation: "open transcript",
            ..
        }
    )));
    worker.input(b"finish\n".to_vec()).unwrap();
    crate::test_timing::eventually("the promoted terminal to accept input and exit", || {
        events.try_iter().any(|event| {
            matches!(
                event,
                crate::terminal::TerminalEvent::Completed { exit_code: 0, .. }
            )
        })
    });
}

#[test]
fn killing_a_held_root_hangs_it_up() {
    let (exits, exited) = crossbeam_channel::bounded(1);
    let held = spawn(
        command("trap 'exit 3' HUP; echo ready; while :; do sleep 1; done"),
        size(),
        exits,
    )
    .unwrap();
    read_until(&held.master, "ready");
    held.child.kill().unwrap();
    let status = exited
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(status.exit_code(), 3);
    // A root that is already gone counts as hung up.
    held.child.kill().unwrap();
}

#[test]
fn a_root_outliving_its_holder_reports_only_its_own_exit() {
    let (exits, exited) = crossbeam_channel::bounded(1);
    let held = spawn(
        command("stty -echo; echo ready; read line; exit 4"),
        size(),
        exits,
    )
    .unwrap();
    read_until(&held.master, "ready");
    let holder = holder_pid(&held) as libc::pid_t;
    // SAFETY: signals a child this test spawned.
    assert_eq!(unsafe { libc::kill(holder, libc::SIGKILL) }, 0);
    // The root keeps its terminal, so its exit is not the holder's.
    assert!(exited.recv_timeout(Duration::from_millis(300)).is_err());
    assert!(held.child.unreaped());

    let mut writer = File::from(held.master.duplicate().unwrap());
    std::io::Write::write_all(&mut writer, b"\n").unwrap();
    assert!(matches!(
        exited.recv_timeout(Duration::from_secs(5)),
        Ok(Ok(None))
    ));
    drop(held);
}

/// Detaches a fresh terminal running `script` onto a socket in `directory`,
/// once it printed "ready". Returns the socket and the root's pid.
fn detached(script: &str, directory: &Path) -> (PathBuf, libc::pid_t) {
    let (exits, _exited) = crossbeam_channel::bounded(1);
    let Held {
        master,
        child,
        mut holder,
        ..
    } = spawn(command(script), size(), exits).unwrap();
    read_until(&master, "ready");
    let socket = directory.join("holder.sock");
    if let Err(error) = holder.detach(&socket, b"screen", None) {
        panic!("{error}");
    }
    // The daemon's descriptors close with it.
    (socket, child.pid())
}

#[test]
fn a_detached_terminal_keeps_running_for_a_successor_with_its_output() {
    let directory = tempfile::tempdir_in("/var/tmp").unwrap();
    let gate = directory.path().join("detached-ready");
    let ready = directory.path().join("while-away-ready");
    let script = format!(
        "echo ready; while [ ! -f {} ]; do sleep 0.01; done; echo while-away; : > {}; read line; echo got:$line; exit 6",
        gate.display(),
        ready.display()
    );
    let (socket, root) = detached(&script, directory.path());
    // The initial PTY read cannot accidentally consume while-away output.
    std::fs::write(gate, b"").unwrap();
    // The marker follows the PTY write. The holder drains readable output
    // before answering adoption; elapsed wall time is not readiness.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready.exists() {
        assert!(
            Instant::now() < deadline,
            "fixture did not emit detached output"
        );
        thread::sleep(Duration::from_millis(5));
    }
    assert!(alive(root));

    let (exits, exited) = crossbeam_channel::bounded(1);
    let Adopted {
        held,
        screen,
        output,
        screen_lost,
        ..
    } = adopt(&socket, exits).unwrap();
    assert!(!screen_lost);
    assert_eq!(held.child.pid(), root);
    assert!(held.child.unreaped());
    assert_eq!(screen, b"screen");
    assert!(
        String::from_utf8_lossy(&output).contains("while-away"),
        "{output:?}"
    );
    // The holder no longer listens once adopted. It removes its endpoint
    // after answering, so its successor may look first.
    let deadline = Instant::now() + Duration::from_secs(5);
    while socket.exists() {
        assert!(
            Instant::now() < deadline,
            "the adopted holder kept its endpoint"
        );
        thread::sleep(Duration::from_millis(5));
    }

    let mut writer = File::from(held.master.duplicate().unwrap());
    std::io::Write::write_all(&mut writer, b"hello\n").unwrap();
    assert!(read_until(&held.master, "got:hello").contains("got:hello"));
    let status = exited
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(status.exit_code(), 6);
}

#[test]
fn a_root_that_exits_while_detached_reports_to_its_successor() {
    let directory = tempfile::tempdir().unwrap();
    let (socket, root) = detached("echo ready; sleep 0.2; exit 9", directory.path());
    wait_gone(root);

    let (exits, exited) = crossbeam_channel::bounded(1);
    let held = adopt(&socket, exits).unwrap().held;
    let status = exited
        .recv_timeout(Duration::from_secs(1))
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(status.exit_code(), 9);
    // Reported once: the holder does not report it again.
    assert!(exited.recv_timeout(Duration::from_millis(200)).is_err());
    drop(held);
}

#[test]
fn releasing_an_adopted_holder_hangs_up_its_terminal() {
    let directory = tempfile::tempdir().unwrap();
    let (socket, root) = detached("echo ready; while :; do sleep 1; done", directory.path());
    let (exits, _exited) = crossbeam_channel::bounded(1);
    let held = adopt(&socket, exits).unwrap().held;
    assert!(held.holder.pin.is_some());
    drop(held);
    wait_gone(root);
}

#[test]
fn a_holder_can_be_detached_again_by_its_successor() {
    // Keep the socket namespace across build-slot resets if a step fails
    // before both pinned processes have exited.
    let directory = crate::test_fixture::try_tempdir_in(Path::new("/var/tmp"), "carry-")
        .unwrap()
        .keep();
    eprintln!("Terminal carry fixture: {}", directory.display());
    let (socket, root) = detached("stty -echo; echo ready; read line; exit 2", &directory);
    let (exits, _exited) = crossbeam_channel::bounded(1);
    let mut held = adopt(&socket, exits).unwrap().held;
    held.holder
        .detach(&socket, b"again", None)
        .expect("detach again from the first successor");
    drop(held);
    let (exits, exited) = crossbeam_channel::bounded(1);
    let Adopted { held, screen, .. } = adopt(&socket, exits).unwrap();
    assert_eq!(held.child.pid(), root);
    // Each detach carries its own daemon's screen.
    assert_eq!(screen, b"again");
    let terminal_process = held.child.duplicate_pin().unwrap();
    let holder_process = held.holder.original_process_descriptor().unwrap().unwrap();
    let mut writer = File::from(held.master.duplicate().unwrap());
    std::io::Write::write_all(&mut writer, b"\n").unwrap();
    let status = exited
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(status.exit_code(), 2);
    drop(writer);
    drop(held);
    for (role, process) in [("terminal", terminal_process), ("holder", holder_process)] {
        assert!(
            process.wait_for_exit(Duration::from_secs(5)).unwrap(),
            "the original {role} outlived its terminal carry fixture"
        );
    }
    std::fs::remove_dir_all(&directory).expect("remove settled terminal carry fixture");
    assert!(!directory.try_exists().unwrap());
}

#[test]
fn nothing_adopts_a_holder_that_is_not_listening() {
    let directory = tempfile::tempdir().unwrap();
    let (exits, _exited) = crossbeam_channel::bounded(1);
    let error = match adopt(&directory.path().join("absent.sock"), exits) {
        Ok(_) => panic!("an absent holder must not be adopted"),
        Err(error) => error,
    };
    assert!(error.contains("absent.sock"), "{error}");
}

#[test]
fn a_root_that_cannot_start_reports_why() {
    let (exits, _exited) = crossbeam_channel::bounded(1);
    let error = match spawn(
        CommandBuilder::new("/nonexistent/cagents-holder-test"),
        size(),
        exits,
    ) {
        Ok(_) => panic!("a missing program must not start"),
        Err(error) => error,
    };
    assert!(
        error.starts_with("spawn /nonexistent/cagents-holder-test:"),
        "{error}"
    );
}

#[test]
fn forced_pre_grant_holder_kill_removes_report_socket() {
    let fixture = tempfile::tempdir().unwrap();
    let runtime = fixture.path().join(crate::instance::runtime_subdirectory());
    crate::secure_file::prepare_private_directory(&runtime).unwrap();
    let stopped = fixture.path().join("stopped");
    let mut command = command("exec /bin/cat");
    command.env("XDG_RUNTIME_DIR", fixture.path());
    command.env(REPORTER_ENV, std::env::current_exe().unwrap());
    command.env("CAGENTS_TEST_STALL_TERMINAL_PREPARATION", &stopped);

    let (exits, _exited) = crossbeam_channel::bounded(1);
    let attempt = thread::spawn(move || spawn(command, size(), exits));
    let (holder, root) =
        crate::test_timing::wait_for("the stalled unpublished holder and parked root", || {
            let pids = std::fs::read_to_string(&stopped).ok()?;
            let (holder, root) = pids.split_once(' ').unwrap();
            Some((
                PinnedProcess::open(holder.parse().unwrap()).unwrap(),
                PinnedProcess::open(root.parse().unwrap()).unwrap(),
            ))
        });
    let report_sockets = || -> Vec<PathBuf> {
        std::fs::read_dir(&runtime)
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
    assert_eq!(
        report_sockets().len(),
        1,
        "report socket should exist while holder is stalled before grant"
    );

    let error = match attempt.join().unwrap() {
        Ok(_) => panic!("stalled pre-grant holder must fail"),
        Err(error) => error,
    };
    assert!(error.contains("start terminal holder"), "{error}");
    assert!(holder.wait_for_exit(Duration::from_secs(5)).unwrap());
    assert!(root.wait_for_exit(Duration::from_secs(5)).unwrap());
    assert!(
        report_sockets().is_empty(),
        "forced pre-grant kill left report sockets behind: {:?}",
        report_sockets()
    );
}

#[test]
fn held_child_live_pinned_family_blocks_exited_confirmation_until_job_ends() {
    struct JobGuard(Child);
    impl Drop for JobGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let (exits, exited) = crossbeam_channel::bounded(1);
    let held = spawn(command("exit 0"), size(), exits).unwrap();
    assert_eq!(
        exited
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap()
            .unwrap()
            .exit_code(),
        0
    );

    // Stand in for a reparented setsid job in a foreign session pinned before
    // the root was reaped (as macOS delivers via `ExitedSurvivor`).
    let mut detached = Command::new("/bin/sleep");
    detached.arg("30");
    // SAFETY: setsid is async-signal-safe and isolates this test child into its
    // own session, outside the exited terminal root's session.
    unsafe {
        detached.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut job = JobGuard(detached.spawn().unwrap());
    let pid = job.0.id() as libc::pid_t;
    let process = registry::Process::read(pid).unwrap();
    let pin = PinnedProcess::open(job.0.id()).unwrap();
    held.child
        .record_pinned_family(vec![super::super::close_processes::PinnedMember {
            pid,
            group: pid,
            start: process.start,
            pidfd: pin,
        }]);

    assert!(held.child.has_live_pinned_family());
    assert!(
        super::super::confirm_exited_family(
            &held.child,
            Instant::now() + Duration::from_millis(80)
        )
        .is_err(),
        "live pinned reparented job must keep exited-family confirmation pending"
    );

    job.0.kill().unwrap();
    job.0.wait().unwrap();
    assert!(!held.child.has_live_pinned_family());
    super::super::confirm_exited_family(&held.child, Instant::now() + Duration::from_secs(5))
        .unwrap();
}

#[test]
fn cached_inspection_is_one_shot_and_invalidates_on_mismatch_or_terminal() {
    let terminal = crate::model::TerminalId::new();
    let socket = PathBuf::from(format!(
        "/var/tmp/cagents-cached-inspection-{terminal}.sock"
    ));
    let boot = crate::daemon::read_boot_id().unwrap();
    let proof = crate::model::HostSessionProof {
        host_session_id: crate::model::HostSessionId::new("cache-host-1"),
        boot_id: boot.clone(),
        host_incarnation: crate::model::HostIncarnation::new("cache-inc-1"),
    };
    let other_proof = crate::model::HostSessionProof {
        host_session_id: crate::model::HostSessionId::new("cache-host-2"),
        boot_id: boot.clone(),
        host_incarnation: crate::model::HostIncarnation::new("cache-inc-2"),
    };
    let self_process = registry::Process::read(std::process::id() as libc::pid_t).unwrap();
    let record = Record {
        version: 4,
        build: None,
        kind: crate::daemon::holder_registry::Kind::Terminal,
        application: crate::instance::APPLICATION_ID.into(),
        boot: boot.clone(),
        terminal,
        holder: self_process.clone(),
        root: self_process,
    };
    let recovery = Recovery {
        source: crate::model::TerminalSession {
            id: terminal,
            launch: crate::model::LaunchRecipe::shell("/".into()).unwrap(),
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            transcript_path: None,
            resume_hint: None,
            continuity: crate::model::TerminalContinuity::DetachedSameBoot {
                host_session_id: proof.host_session_id.clone(),
                boot_id: boot,
                host_incarnation: proof.host_incarnation.clone(),
            },
        },
        previous_sources: Vec::new(),
        relaunches: Vec::new(),
        options: crate::terminal::TerminalSpawnOptions::default(),
        execution_environment: None,
        execution_recipe: None,
        archived_history: None,
        launched_ceiling: None,
    };

    // Exact match returns once and consumes the cached entry.
    cache_inspection(&socket, &record, &proof, recovery.clone(), true);
    let (cached, archives_history) = take_cached_inspection(&socket, &record, &proof).unwrap();
    assert_eq!(cached.source, recovery.source);
    assert!(archives_history);
    assert!(take_cached_inspection(&socket, &record, &proof).is_none());

    // Proof mismatch returns None and still invalidates the terminal's entry.
    cache_inspection(&socket, &record, &proof, recovery.clone(), false);
    assert!(take_cached_inspection(&socket, &record, &other_proof).is_none());
    assert!(take_cached_inspection(&socket, &record, &proof).is_none());

    // Explicit invalidation clears the cached entry.
    cache_inspection(&socket, &record, &proof, recovery.clone(), true);
    invalidate_cached_inspection(&socket, terminal);
    assert!(take_cached_inspection(&socket, &record, &proof).is_none());

    // A stale holder process is rejected even on an otherwise matching entry.
    let mut stale = record.clone();
    stale.holder.start = stale.holder.start.wrapping_add(1);
    cache_inspection(&socket, &stale, &proof, recovery, true);
    assert!(take_cached_inspection(&socket, &stale, &proof).is_none());
}

/// An earlier version adopts only holders with a number it knows, and holders
/// outlive the version that started them.
#[test]
fn the_protocol_numbers_are_the_ones_every_version_adopts() {
    assert_eq!((PROTOCOL, HISTORY_VERSION), (5, 2));
}

/// A service of another version repeats what it knows of a terminal, which can
/// be less than its holder does. Another launch or owner is still another one.
#[test]
fn a_lineage_told_with_less_is_still_the_same() {
    let owned = |host: &str| crate::model::TerminalContinuity::DetachedSameBoot {
        host_session_id: crate::model::HostSessionId::new(host),
        boot_id: crate::model::BootId::new("boot"),
        host_incarnation: crate::model::HostIncarnation::new(host),
    };
    let known = crate::model::TerminalSession {
        id: crate::model::TerminalId::new(),
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        launch: crate::model::LaunchRecipe {
            program: "sh".into(),
            arguments: Vec::new(),
            working_directory: "/".into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        },
        transcript_path: Some("/transcript".into()),
        resume_hint: Some("hint".into()),
        continuity: owned("first"),
    };
    let recovery = |source: crate::model::TerminalSession, previous_sources| Recovery {
        source,
        previous_sources,
        relaunches: Vec::new(),
        options: Default::default(),
        execution_environment: None,
        execution_recipe: None,
        archived_history: None,
        launched_ceiling: None,
    };
    let second = crate::model::TerminalSession {
        continuity: owned("second"),
        ..known.clone()
    };
    let current = recovery(second.clone(), vec![known.clone()]);
    let next = |previous| {
        let third = crate::model::TerminalSession {
            continuity: owned("third"),
            ..known.clone()
        };
        recovery(third, vec![previous, second.clone()])
    };
    let less = crate::model::TerminalSession {
        transcript_path: None,
        resume_hint: None,
        ..known.clone()
    };
    assert!(next(less.clone()).preserves_history(&current).unwrap());
    let mut launched = less.clone();
    launched.launch.arguments.push("different".into());
    assert!(!next(launched).preserves_history(&current).unwrap());
    let another = crate::model::TerminalSession {
        continuity: owned("another"),
        ..less
    };
    assert!(!next(another).preserves_history(&current).unwrap());
}

#[test]
fn protective_replay_clears_sticky_flag_keeps_d2_budget_and_clears_on_second_commit() {
    // 1. hand_over_with must not make `protective` sticky for a subsequent
    // non-protective adopter.
    let (successor, holder) = UnixStream::pair().unwrap();
    send(
        &successor,
        &Request::Attach {
            protocol: PROTOCOL,
            recovery: None,
            protect_replay: false,
            history_version: 0,
            macos_history: false,
            conversation_reports: false,
        },
        &[],
    )
    .unwrap();
    let directory = pin_launch_directory(&command("true")).unwrap();
    let master = tempfile::tempfile().unwrap();
    let root_pin = PinnedProcess::open(std::process::id()).unwrap();
    assert_eq!(
        hand_over(
            &holder,
            master.as_raw_fd(),
            std::process::id() as i32,
            &root_pin,
            None,
            &[],
            &Replay {
                protective: true,
                ..Replay::default()
            },
            None,
            &mut None,
            &directory,
            false,
            None,
            None,
        )
        .unwrap(),
        Some(false)
    );
    let _ = receive::<Report>(&successor).unwrap();

    // 2. First CommitAdoption on a protective replay with D1 == 1 MiB keeps
    // pending_replay for rollback, clears protective, leaves full DETACHED_OUTPUT
    // budget for D2, and a second CommitAdoption (clear_retained_replay) clears it.
    let (successor, holder) = UnixStream::pair().unwrap();
    send(&successor, &Request::CommitAdoption, &[]).unwrap();
    send(&successor, &Request::Release, &[]).unwrap();
    let mut replay = Some(Replay {
        screen: STANDARD.encode(b"screen"),
        output: vec![b'x'; DETACHED_OUTPUT],
        protective: true,
        ..Replay::default()
    });
    let mut root = PtyRoot {
        pid: 0,
        pin: reaped_child_pin(),
        exit: Some(0),
        exited_survivors: Vec::new(),
        private_tmp: None,
        temp_cleanup: None,
        activity: None,
        orphans: None,
        conversation_reports: None,
    };
    let result = attend(&holder, &mut root, &mut None, &mut replay, None);
    assert!(matches!(result, Attendance::Release));
    assert!(matches!(
        receive::<Report>(&successor).unwrap(),
        Some((Report::AdoptionCommitted, _))
    ));
    let retained = replay.as_ref().expect("protective replay stays retained");
    assert_eq!(retained.acknowledged_prefix, DETACHED_OUTPUT);
    assert!(retained.screen_lost);
    assert!(!retained.protective, "protective must not stay sticky");
    // D1 == 1 MiB must not starve D2 in await_successor.
    let fresh = retained
        .output
        .len()
        .saturating_sub(retained.acknowledged_prefix);
    let remaining_budget = DETACHED_OUTPUT.saturating_sub(fresh).min(
        DETACHED_OUTPUT
            .saturating_mul(2)
            .saturating_sub(retained.output.len()),
    );
    assert_eq!(remaining_budget, DETACHED_OUTPUT);

    // Second CommitAdoption (clear_retained_replay) frees pending_replay.
    let (successor, holder) = UnixStream::pair().unwrap();
    send(&successor, &Request::CommitAdoption, &[]).unwrap();
    send(&successor, &Request::Release, &[]).unwrap();
    let result = attend(&holder, &mut root, &mut None, &mut replay, None);
    assert!(matches!(result, Attendance::Release));
    assert!(matches!(
        receive::<Report>(&successor).unwrap(),
        Some((Report::AdoptionCommitted, _))
    ));
    assert!(replay.is_none());
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn history_fallback_replay_keeps_pending_until_live_writes_advance_history() {
    let history = History::create(size()).unwrap();
    history.invalidate();
    let (successor, holder) = UnixStream::pair().unwrap();
    send(&successor, &Request::CommitAdoption, &[]).unwrap();
    send(&successor, &Request::Release, &[]).unwrap();
    let mut replay = Some(Replay {
        screen: STANDARD.encode(b"screen"),
        output: b"detached-d1".to_vec(),
        uses_history: true,
        protective: false,
        ..Replay::default()
    });
    let mut root = PtyRoot {
        pid: 0,
        pin: reaped_child_pin(),
        exit: Some(0),
        exited_survivors: Vec::new(),
        private_tmp: None,
        temp_cleanup: None,
        activity: None,
        orphans: None,
        conversation_reports: None,
    };
    let result = attend(&holder, &mut root, &mut None, &mut replay, Some(&history));
    assert!(matches!(result, Attendance::Release));
    assert!(matches!(
        receive::<Report>(&successor).unwrap(),
        Some((Report::AdoptionCommitted, _))
    ));
    let retained = replay
        .as_ref()
        .expect("unavailable history keeps fallback replay");
    assert_eq!(retained.acknowledged_prefix, b"detached-d1".len());
    assert_eq!(retained.committed_written, Some(history.written()));
    // Unchanged history.written() preserves pending_replay on Attendance::Lost.
    let unchanged = replay.clone().filter(|replay| {
        !replay
            .committed_written
            .is_some_and(|written| history.written() != written)
    });
    assert!(unchanged.is_some());
    // Advancing history.written() (as live PTY reads do) discards stale replay.
    history.commit_detached(b"live-byte");
    let after_live = replay.filter(|replay| {
        !replay
            .committed_written
            .is_some_and(|written| history.written() != written)
    });
    assert!(after_live.is_none());
}

#[test]
fn mid_attach_exit_fallback_accepts_exited_report_and_rejects_missing_exit() {
    let (holder, client) = UnixStream::pair().unwrap();
    let status = 42 << 8;
    send(
        &holder,
        &Report::Exited {
            wait_status: status,
            survivors: Vec::new(),
        },
        &[],
    )
    .unwrap();
    assert_eq!(
        await_mid_attach_exit(&client, Instant::now() + Duration::from_millis(500)),
        Some((status, Vec::new()))
    );

    // Closed control without Report::Exited is rejected.
    let (holder, client) = UnixStream::pair().unwrap();
    drop(holder);
    assert_eq!(
        await_mid_attach_exit(&client, Instant::now() + Duration::from_millis(500)),
        None
    );

    // Unrelated report is rejected.
    let (holder, client) = UnixStream::pair().unwrap();
    send(&holder, &Report::Detached, &[]).unwrap();
    assert_eq!(
        await_mid_attach_exit(&client, Instant::now() + Duration::from_millis(500)),
        None
    );

    // Silent peer times out cleanly.
    let (_holder, client) = UnixStream::pair().unwrap();
    assert_eq!(
        await_mid_attach_exit(&client, Instant::now() + Duration::from_millis(50)),
        None
    );
}

#[test]
fn cleanup_error_classification_separates_non_transient_from_transient_errnos() {
    for errno in [libc::ENOENT, libc::EROFS, libc::EACCES, libc::ENOTDIR] {
        assert!(is_non_transient_cleanup_errno(errno));
        assert!(is_non_transient_cleanup_error(
            &io::Error::from_raw_os_error(errno).to_string()
        ));
    }
    for errno in [libc::EISDIR, libc::ENOSPC, libc::EAGAIN] {
        assert!(!is_non_transient_cleanup_errno(errno));
        assert!(!is_non_transient_cleanup_error(
            &io::Error::from_raw_os_error(errno).to_string()
        ));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn ended_codex_terminal_reclaims_swept_private_tmp_while_holder_stays_open() {
    if crate::daemon::codex_temp::cleanup_fixture::run() {
        return;
    }

    struct RemoveOnDrop(PathBuf);
    impl Drop for RemoveOnDrop {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    struct KillOnDrop(Child);
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let directory = tempfile::tempdir().unwrap();

    // First terminal: another live process still uses its temporary directory,
    // so the holder's background scan must keep it intact after exit.
    let observed_used = directory.path().join("used-tmp");
    let mut used_terminal = command("printf '%s' \"$TMPDIR\" > \"$1\"; echo ready; read line");
    used_terminal.args([std::ffi::OsStr::new("fixture"), observed_used.as_os_str()]);
    let (exits_used, exited_used) = crossbeam_channel::bounded(1);
    let held_used = spawn_recoverable(used_terminal, size(), exits_used, None, true, None).unwrap();
    read_until(&held_used.master, "ready");
    let used_tmp = PathBuf::from(std::fs::read_to_string(&observed_used).unwrap());
    let _cleanup_used = RemoveOnDrop(used_tmp.clone());
    assert!(used_tmp.is_dir());

    let user = KillOnDrop(
        Command::new("/bin/cat")
            .current_dir(&used_tmp)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    crate::daemon::codex_temp::cleanup_fixture::include_provider(user.0.id() as i32);

    File::from(held_used.master.duplicate().unwrap())
        .write_all(b"done\n")
        .unwrap();
    exited_used
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();

    // Second terminal: nothing references its swept-base temporary directory,
    // so the holder removes it on a background thread while staying alive.
    let observed_idle = directory.path().join("idle-tmp");
    let mut idle_terminal = command("printf '%s' \"$TMPDIR\" > \"$1\"; echo ready; read line");
    idle_terminal.args([std::ffi::OsStr::new("fixture"), observed_idle.as_os_str()]);
    let (exits_idle, exited_idle) = crossbeam_channel::bounded(1);
    let held_idle = spawn_recoverable(idle_terminal, size(), exits_idle, None, true, None).unwrap();
    read_until(&held_idle.master, "ready");
    let idle_tmp = PathBuf::from(std::fs::read_to_string(&observed_idle).unwrap());
    let _cleanup_idle = RemoveOnDrop(idle_tmp.clone());
    assert!(idle_tmp.is_dir());
    let owner_idle = registry::Process::read(holder_pid(&held_idle) as i32).unwrap();

    File::from(held_idle.master.duplicate().unwrap())
        .write_all(b"done\n")
        .unwrap();
    exited_idle
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();

    crate::test_timing::eventually(
        "the ended terminal's temporary directory to be removed while its holder stays alive",
        || !idle_tmp.exists(),
    );
    assert!(
        owner_idle.is_current(),
        "the holder must still be alive while the terminal card stays open"
    );
    assert!(
        used_tmp.is_dir(),
        "a directory still referenced by another process must not be removed"
    );

    drop(user);
    drop(held_used);
    drop(held_idle);
}

#[cfg(target_os = "linux")]
#[test]
fn closing_a_codex_terminal_does_not_wait_for_the_background_process_scan() {
    if crate::daemon::codex_temp::cleanup_fixture::run() {
        return;
    }

    struct RemoveOnDrop(PathBuf);
    impl Drop for RemoveOnDrop {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let proc = PathBuf::from(
        std::env::var_os(crate::daemon::codex_temp::cleanup_fixture::PROC_ROOT).unwrap(),
    );
    let blocker = proc.join("999999");
    std::fs::create_dir(&blocker).unwrap();
    let skipped = "0 ".repeat(16);
    std::fs::write(
        blocker.join("stat"),
        format!("999999 (blocker) S {skipped}1 0 1\n"),
    )
    .unwrap();
    let environ = blocker.join("environ");
    let environ_path = std::ffi::CString::new(environ.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: `environ_path` is a valid NUL-terminated path for creating a test FIFO.
    assert_eq!(unsafe { libc::mkfifo(environ_path.as_ptr(), 0o600) }, 0);

    let directory = tempfile::tempdir().unwrap();
    let observed = directory.path().join("tmp-path");
    let mut terminal = command("printf '%s' \"$TMPDIR\" > \"$1\"; echo ready; read line");
    terminal.args([std::ffi::OsStr::new("fixture"), observed.as_os_str()]);
    let (exits, exited) = crossbeam_channel::bounded(1);
    let mut held = spawn_recoverable(terminal, size(), exits, None, true, None).unwrap();
    read_until(&held.master, "ready");
    let private_tmp = PathBuf::from(std::fs::read_to_string(&observed).unwrap());
    let _cleanup = RemoveOnDrop(private_tmp.clone());
    assert!(private_tmp.is_dir());

    File::from(held.master.duplicate().unwrap())
        .write_all(b"done\n")
        .unwrap();
    // `reap()` must report the root's exit without waiting for the blocked scan.
    exited
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();

    // Opening a FIFO for non-blocking writes returns ENXIO until a reader opens
    // it. Keeping `writer` open holds the holder's background `fs::read("environ")`
    // blocked until the holder exits.
    let writer = crate::test_timing::wait_for(
        "the holder's background cleanup thread to start scanning procfs",
        || match OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&environ)
        {
            Ok(file) => Some(file),
            Err(error) if error.raw_os_error() == Some(libc::ENXIO) => None,
            Err(error) => panic!("open procfs blocker FIFO: {error}"),
        },
    );

    // Closing the terminal must release the holder cleanly without waiting for
    // the blocked process scan.
    send(&held.holder.control, &Request::Release, &[]).unwrap();
    let holder_process = held.holder.process.as_mut().unwrap();
    let status = crate::test_timing::wait_for(
        "the released holder to exit while its background scan is blocked",
        || holder_process.child.try_wait().unwrap(),
    );
    assert!(
        status.success(),
        "the holder must exit cleanly without waiting on or being killed for the scan"
    );
    assert!(private_tmp.is_dir());

    drop(held);
    drop(writer);
}

#[cfg(target_os = "macos")]
#[test]
fn attach_without_macos_history_flag_omits_history_fd_and_invalidates() {
    let history = History::create(size()).unwrap();
    assert!(history.available().is_some());
    let (successor, holder) = UnixStream::pair().unwrap();
    send(
        &successor,
        &Request::Attach {
            protocol: PROTOCOL,
            recovery: None,
            protect_replay: false,
            history_version: HISTORY_VERSION,
            macos_history: false,
            conversation_reports: false,
        },
        &[],
    )
    .unwrap();
    let directory = pin_launch_directory(&command("true")).unwrap();
    let master = tempfile::tempfile().unwrap();
    let root = PinnedProcess::open(std::process::id()).unwrap();
    let handover = hand_over_with(
        &holder,
        master.as_raw_fd(),
        std::process::id() as i32,
        &root,
        &Replay {
            screen_lost: true,
            ..Replay::default()
        },
        None,
        &mut None,
        &directory,
        false,
        Some(&history),
        None,
        || (None, Vec::new()),
    )
    .unwrap()
    .expect("handover succeeded");
    assert!(!handover.uses_history);
    assert!(
        history.available().is_none(),
        "rollback daemon without macos_history must invalidate shared history"
    );
    let (reply, rights) = receive::<Report>(&successor).unwrap().unwrap();
    assert!(matches!(
        reply,
        Report::Attached {
            screen_lost: true,
            replay_history: false,
            ..
        }
    ));
    assert_eq!(
        rights.len(),
        2,
        "rollback macOS daemon expects only master and launch directory descriptors"
    );
}
