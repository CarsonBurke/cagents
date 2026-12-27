use std::os::unix::fs::symlink;

use tempfile::tempdir;

/// A process that holds a lease file's lock owns it; once it lets go of
/// the lock it does not, though it keeps the file open, and a process
/// that never opened the file never does. The processes are this test
/// binary, re-executed.
#[test]
fn only_the_process_holding_a_lease_lock_owns_the_lease() {
    use std::io::{BufRead, BufReader, Write};
    const ROLE: &str = "CAGENTS_TEST_LEASE_ROLE";
    const LEASE: &str = "CAGENTS_TEST_LEASE_PATH";
    if let Some(role) = env::var_os(ROLE) {
        let lease = File::open(env::var_os(LEASE).unwrap()).unwrap();
        let flock = |operation| {
            // SAFETY: flock takes no pointer, on a descriptor this owns.
            assert_eq!(unsafe { libc::flock(lease.as_raw_fd(), operation) }, 0);
        };
        let mut line = String::new();
        if role == "holder" {
            flock(libc::LOCK_EX);
            println!("locked");
            std::io::stdin().read_line(&mut line).unwrap();
            flock(libc::LOCK_UN);
            println!("unlocked");
        } else {
            println!("open");
        }
        std::io::stdin().read_line(&mut line).unwrap();
        return;
    }
    let directory = tempdir().unwrap();
    let path = directory.path().join("lease");
    fs::write(&path, "").unwrap();
    let spawn = |role: &str| {
        let mut child = process::Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "instance::tests::only_the_process_holding_a_lease_lock_owns_the_lease",
                "--nocapture",
            ])
            .env(ROLE, role)
            .env(LEASE, &path)
            .stdin(process::Stdio::piped())
            .stdout(process::Stdio::piped())
            .spawn()
            .unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        (child, lines)
    };
    // The harness prints its own lines around the role's.
    let expect = |lines: &mut std::io::Lines<BufReader<process::ChildStdout>>, said: &str| {
        assert!(
            lines.any(|line| line.unwrap() == said),
            "the fixture never said {said}"
        );
    };
    let (mut holder, mut holder_said) = spawn("holder");
    expect(&mut holder_said, "locked");
    let (bystander, mut bystander_said) = spawn("bystander");
    expect(&mut bystander_said, "open");
    let lease = File::open(&path).unwrap();
    let expected = lease.metadata().unwrap();
    let owns = |child: &process::Child| {
        let process = PinnedProcess::open(child.id()).unwrap();
        owns_lease(Path::new("/proc"), &process, &lease, &expected).unwrap()
    };
    let stranger = process::Command::new("sleep")
        .arg("30")
        .stdin(process::Stdio::null())
        .spawn()
        .unwrap();

    assert!(owns(&holder));
    assert!(!owns(&stranger));
    // Linux reads which descriptor holds the lock. Darwin can only see
    // that the file is open while some process holds its lock, so a
    // process holding it open beside the owner passes there too.
    assert_eq!(owns(&bystander), cfg!(target_os = "macos"));

    writeln!(holder.stdin.as_mut().unwrap()).unwrap();
    expect(&mut holder_said, "unlocked");
    assert!(!owns(&holder));
    assert!(!owns(&bystander));

    for mut child in [holder, bystander, stranger] {
        let _ = child.kill();
        child.wait().unwrap();
    }
}

use super::*;

// Isolate the main thread name from parallel lease/peer tests.
#[cfg(all(feature = "ui", target_os = "linux"))]
#[test]
fn lease_capable_process_name_has_only_the_kernel_newline() {
    const CHILD: &str = "CAGENTS_TEST_PROCESS_COMM";
    if env::var_os(CHILD).is_some() {
        mark_lease_capable_process().unwrap();
        assert_eq!(
            fs::read_to_string("/proc/self/comm").unwrap(),
            format!("{LEASE_CAPABLE_PROCESS_NAME}\n")
        );
        let stat = fs::read_to_string("/proc/self/stat").unwrap();
        assert_eq!(stat.lines().count(), 1);
        assert_eq!(
            stat.split_once('(').unwrap().1.split_once(')').unwrap().0,
            LEASE_CAPABLE_PROCESS_NAME
        );
        return;
    }
    let status = process::Command::new(env::current_exe().unwrap())
        .args([
            "--exact",
            "instance::tests::lease_capable_process_name_has_only_the_kernel_newline",
        ])
        .env(CHILD, "1")
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
fn confined_file_lock_contends_with_path_lock_and_releases_on_drop() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("receipt.lock");
    let initial = owned_lock(&path, libc::LOCK_EX | libc::LOCK_NB).unwrap();
    drop(initial);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(&path)
        .unwrap();
    let descriptor = file.as_raw_fd();
    assert_ne!(
        unsafe { libc::fcntl(descriptor, libc::F_GETFD) } & libc::FD_CLOEXEC,
        0
    );
    let held = owned_file_lock(file, libc::LOCK_EX | libc::LOCK_NB).unwrap();
    let busy = owned_lock(&path, libc::LOCK_EX | libc::LOCK_NB)
        .err()
        .unwrap();
    assert!(matches!(busy.raw_os_error(), Some(libc::EWOULDBLOCK)));
    drop(held);
    assert!(owned_lock(&path, libc::LOCK_EX | libc::LOCK_NB).is_ok());
}

fn copied_description(file: &File) -> File {
    // dup and fork share the same open-file description. Keeping this copy
    // alive models a child paused between fork and its CLOEXEC boundary.
    file.try_clone().unwrap()
}

#[test]
fn close_alone_retains_flock_in_a_copied_description() {
    let path = tempfile::NamedTempFile::new().unwrap();
    let owner = File::open(path.path()).unwrap();
    assert_eq!(unsafe { libc::flock(owner.as_raw_fd(), libc::LOCK_EX) }, 0);
    let copied = copied_description(&owner);
    drop(owner);
    let error = owned_file_lock(
        File::open(path.path()).unwrap(),
        libc::LOCK_EX | libc::LOCK_NB,
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    // Clean up explicitly so unrelated test forks cannot retain this proof.
    assert_eq!(unsafe { libc::flock(copied.as_raw_fd(), libc::LOCK_UN) }, 0);
}

#[test]
fn scope_exit_releases_shared_and_exclusive_locks_despite_copied_descriptions() {
    for operation in [libc::LOCK_SH, libc::LOCK_EX] {
        let path = tempfile::NamedTempFile::new().unwrap();
        let owner = owned_file_lock(File::open(path.path()).unwrap(), operation).unwrap();
        let copied = copied_description(&owner);
        drop(owner);
        let next = owned_file_lock(
            File::open(path.path()).unwrap(),
            libc::LOCK_EX | libc::LOCK_NB,
        )
        .unwrap();
        drop(copied);
        assert_eq!(
            owned_file_lock(
                File::open(path.path()).unwrap(),
                libc::LOCK_EX | libc::LOCK_NB
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::WouldBlock
        );
        drop(next);
    }
}

#[test]
fn explicit_transfer_preserves_recipient_custody_until_its_scope_ends() {
    let path = tempfile::NamedTempFile::new().unwrap();
    let parent = owned_file_lock(File::open(path.path()).unwrap(), libc::LOCK_EX).unwrap();
    let recipient = owned_file_lock(copied_description(&parent), libc::LOCK_EX).unwrap();
    let unrelated = copied_description(&parent);
    drop(parent.into_file());
    assert_eq!(
        owned_file_lock(
            File::open(path.path()).unwrap(),
            libc::LOCK_EX | libc::LOCK_NB
        )
        .unwrap_err()
        .kind(),
        io::ErrorKind::WouldBlock
    );
    drop(recipient);
    let next = owned_file_lock(
        File::open(path.path()).unwrap(),
        libc::LOCK_EX | libc::LOCK_NB,
    )
    .unwrap();
    drop(unrelated);
    drop(next);
}

#[cfg(target_os = "linux")]
#[test]
fn verified_window_requires_its_exact_kernel_flock_not_an_open_descriptor() {
    let runtime = tempfile::tempdir().unwrap();
    let path = runtime.path().join(slot_lock_name(PRIMARY_WINDOW));
    let held = owned_lock(&path, libc::LOCK_EX | libc::LOCK_NB).unwrap();
    let merely_open = File::open(&path).unwrap();
    let expected = held.metadata().unwrap();
    let info =
        fs::read_to_string(format!("/proc/self/fdinfo/{}", merely_open.as_raw_fd())).unwrap();
    assert!(!fdinfo_owns_slot(&info, std::process::id(), &expected));
    let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", held.as_raw_fd())).unwrap();
    assert!(
        fdinfo_owns_slot(&info, std::process::id(), &expected),
        "{info:?}, pid={}, dev={}, ino={}",
        std::process::id(),
        expected.dev(),
        expected.ino()
    );
    assert!(!fdinfo_owns_slot(&info, std::process::id() + 1, &expected));
    let owners = verified_windows_in(runtime.path(), Path::new("/proc")).unwrap();
    assert_eq!(owners.len(), 1);
    assert_eq!(owners[0].executable, env::current_exe().unwrap());
    assert!(owners[0].still_owns_lease().unwrap());
    drop(held);
    assert!(!owners[0].still_owns_lease().unwrap());
    assert!(
        verified_windows_in(runtime.path(), Path::new("/proc"))
            .unwrap()
            .is_empty()
    );
    let held = owned_lock(&path, libc::LOCK_EX | libc::LOCK_NB).unwrap();
    let owners = verified_windows_in(runtime.path(), Path::new("/proc")).unwrap();
    fs::rename(&path, runtime.path().join("replaced-lease")).unwrap();
    let replacement = owned_lock(&path, libc::LOCK_EX | libc::LOCK_NB).unwrap();
    assert!(
        !owners[0].still_owns_lease().unwrap(),
        "an old lock cannot authenticate a replacement slot inode"
    );
    drop(replacement);
    drop(held);
}

#[test]
fn a_live_window_missing_from_the_kernel_lock_index_is_found_by_its_recorded_owner() {
    let runtime = tempfile::tempdir().unwrap();
    let mut held = owned_lock(
        &runtime.path().join(slot_lock_name("second")),
        libc::LOCK_EX | libc::LOCK_NB,
    )
    .unwrap();
    daemon_admission::publish_capability(held.file_mut()).unwrap();
    // /proc/locks can skip a held lock when other locks change while it is
    // read; this index never lists it.
    let proc_root = tempfile::tempdir().unwrap();
    fs::write(proc_root.path().join("locks"), "").unwrap();
    let pid = std::process::id();
    symlink(
        Path::new("/proc").join(pid.to_string()),
        proc_root.path().join(pid.to_string()),
    )
    .unwrap();
    let owners = verified_window_lease_owners_in(runtime.path(), proc_root.path()).unwrap();
    assert_eq!(owners.len(), 1);
    assert_eq!(owners[0].pid(), pid);
    // A held lease that no candidate proves is still refused, not taken
    // for a window that closed.
    let unrecorded = owned_lock(
        &runtime.path().join(slot_lock_name("third")),
        libc::LOCK_EX | libc::LOCK_NB,
    )
    .unwrap();
    let Err(refused) = verified_window_lease_owners_in(runtime.path(), proc_root.path()) else {
        panic!("a held lease no candidate proves was accepted");
    };
    assert_eq!(
        refused.to_string(),
        "cannot authenticate live window third: 0 verified lease owners"
    );
    drop(unrecorded);
    drop(held);
    assert!(
        verified_window_lease_owners_in(runtime.path(), proc_root.path())
            .unwrap()
            .is_empty()
    );
}

#[cfg(target_os = "linux")]
#[test]
fn window_ownership_cannot_combine_different_descriptors() {
    let root = tempfile::tempdir().unwrap();
    let held = owned_lock(&root.path().join("lease"), libc::LOCK_EX | libc::LOCK_NB).unwrap();
    let expected = held.metadata().unwrap();
    let locked_info =
        fs::read_to_string(format!("/proc/self/fdinfo/{}", held.as_raw_fd())).unwrap();
    let process = root.path().join("process");
    fs::create_dir_all(process.join("fd")).unwrap();
    fs::create_dir(process.join("fdinfo")).unwrap();
    // One descriptor names the right file but has no flock. Another has
    // the expected lock record but names a different file: combining the
    // two observations would falsely authenticate this process.
    fs::write(root.path().join("other"), "unrelated").unwrap();
    symlink(root.path().join("lease"), process.join("fd/1")).unwrap();
    symlink(root.path().join("other"), process.join("fd/2")).unwrap();
    fs::write(process.join("fdinfo/1"), "pos: 0\n").unwrap();
    fs::write(process.join("fdinfo/2"), &locked_info).unwrap();
    assert!(!process_owns_slot(&process, std::process::id(), &expected).unwrap());
    fs::write(process.join("fdinfo/1"), locked_info).unwrap();
    assert!(process_owns_slot(&process, std::process::id(), &expected).unwrap());
}

#[test]
fn opaque_editor_identity_preserves_editors_without_blocking_unrelated_hardened_processes() {
    let process = tempfile::tempdir().unwrap();
    let names: [(&[u8], bool); 5] = [
        (b"unrelated-daemo", false),
        // Linux cuts a name at 15 bytes, which can split a character.
        (b"unrelated-da\xe2\x82", false),
        (b"ceditor\xe2\x82", false),
        (b"ceditor", true),
        (b"ceditor-develop", true),
    ];
    for (name, editor) in names {
        fs::write(process.path().join("comm"), [name, b"\n"].concat()).unwrap();
        let result = editor_executable(
            process.path(),
            Err(io::Error::from(io::ErrorKind::PermissionDenied)),
        );
        assert_eq!(result.is_err(), editor, "{name:?}");
        if !editor {
            assert!(result.unwrap().is_none());
        }
    }
    fs::remove_file(process.path().join("comm")).unwrap();
    assert!(
        editor_executable(
            process.path(),
            Err(io::Error::from(io::ErrorKind::PermissionDenied))
        )
        .is_err()
    );
    assert!(
        editor_executable(
            process.path(),
            Err(io::Error::from(io::ErrorKind::NotFound))
        )
        .unwrap()
        .is_none()
    );
    for name in [
        "ceditor",
        "ceditor (deleted)",
        "ceditor-development",
        "ceditor-development (deleted)",
    ] {
        assert!(
            editor_executable(process.path(), Ok(PathBuf::from(name)))
                .unwrap()
                .is_some(),
            "{name}"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn automatic_cleanup_preserves_older_and_unregistered_independent_editors() {
    use std::os::unix::fs::symlink;
    let runtime = tempfile::tempdir().unwrap();
    let processes = tempfile::tempdir().unwrap();
    let editor = processes.path().join("245");
    fs::create_dir(&editor).unwrap();
    fs::create_dir(editor.join("fdinfo")).unwrap();
    symlink("/fixture/ceditor", editor.join("exe")).unwrap();
    assert!(verified_editors_in(runtime.path(), processes.path()).is_err());
    // A stale named marker is not evidence of a process-owned kernel lock.
    fs::write(editor_ready_path(runtime.path(), 245), "").unwrap();
    assert!(verified_editors_in(runtime.path(), processes.path()).is_err());
    fs::remove_file(editor.join("exe")).unwrap();
    symlink("/fixture/unrelated-editor", editor.join("exe")).unwrap();
    assert!(
        verified_editors_in(runtime.path(), processes.path())
            .unwrap()
            .is_empty()
    );
    fs::remove_file(editor.join("exe")).unwrap();
    symlink("/fixture/ceditor (deleted)", editor.join("exe")).unwrap();
    assert!(verified_editors_in(runtime.path(), processes.path()).is_err());
}

pub(crate) fn guard_in(runtime: &Path) -> UiUpdateGuard {
    UiUpdateGuard {
        lock: Some(
            owned_lock(
                &runtime.join(format!("{APPLICATION_LOCK_FILE}.update")),
                libc::LOCK_EX | libc::LOCK_NB,
            )
            .unwrap(),
        ),
        runtime: runtime.into(),
        _legacy_fence: owned_lock(
            &runtime.join(APPLICATION_LOCK_FILE),
            libc::LOCK_SH | libc::LOCK_NB,
        )
        .unwrap(),
        prepared: Vec::new(),
        closed: Vec::new(),
        close: CloseEvidence::default(),
        // Drop's reopen of committed slots must never start a real UI.
        fallback_executable: Some(runtime.join("no-ui-in-tests")),
        restore_policy: WindowRestorePolicy::Ordinary,
    }
}

/// The exact successor's copy of the guard's launch fence. It releases by
/// unlocking the shared description, not merely closing this descriptor:
/// a sibling test that forks meanwhile holds its own copy until exec, and
/// a bare close would leave the fence locked for that child.
#[cfg(target_os = "linux")]
fn successor_copy(guard: &UiUpdateGuard) -> OwnedLock {
    OwnedLock::held(guard.lock.as_ref().unwrap().try_clone().unwrap())
}

/// A process that holds a window slot lease the way a closing window
/// does, optionally ignoring SIGTERM like a window stuck in teardown.
struct LingeringWindow(process::Child);

const LINGERING_LEASE: &str = "CAGENTS_TEST_LINGERING_WINDOW_LEASE";
const LINGERING_IGNORES_TERM: &str = "CAGENTS_TEST_LINGERING_WINDOW_IGNORES_TERM";
const LINGERING_SOCKET: &str = "CAGENTS_TEST_LINGERING_WINDOW_SOCKET";
const LINGERING_READY_REPLY: &str = "CAGENTS_TEST_LINGERING_WINDOW_READY_REPLY";

impl LingeringWindow {
    fn runtime() -> tempfile::TempDir {
        tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap()
    }

    fn spawn(runtime: &Path, slot: &str, ignores_term: bool) -> Self {
        Self::spawn_with(runtime, slot, ignores_term, None)
    }

    /// One that also answers update-prepare and update-commit, as a
    /// window does before it stalls in teardown.
    fn spawn_answering(runtime: &Path, slot: &str) -> Self {
        Self::spawn_with(
            runtime,
            slot,
            false,
            Some("error: recovery-incomplete: shared workspace unavailable"),
        )
    }

    fn spawn_with(
        runtime: &Path,
        slot: &str,
        ignores_term: bool,
        ready_reply: Option<&str>,
    ) -> Self {
        Self::spawn_configured(runtime, slot, ignores_term, ready_reply, |_| {})
    }

    fn spawn_configured(
        runtime: &Path,
        slot: &str,
        ignores_term: bool,
        ready_reply: Option<&str>,
        configure: impl FnOnce(&mut process::Command),
    ) -> Self {
        let lease = runtime.join(slot_lock_name(slot));
        let socket = runtime.join(slot_socket_name(slot));
        let mut command = process::Command::new(env::current_exe().unwrap());
        configure(&mut command);
        if let Some(reply) = ready_reply {
            command
                .env(LINGERING_SOCKET, &socket)
                .env(LINGERING_READY_REPLY, reply);
        }
        command
            .args([
                "--exact",
                "instance::tests::lingering_window_child",
                "--include-ignored",
                "--nocapture",
            ])
            .env(LINGERING_LEASE, &lease)
            .stdout(process::Stdio::null());
        if ignores_term {
            command.env(LINGERING_IGNORES_TERM, "1");
        }
        let mut child = Self(command.spawn().unwrap());
        let pid = child.0.id();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        // A window publishes its owner just after it takes the lease, and
        // Darwin, with no kernel lock index, proves the owner from that.
        let published = || {
            File::open(&lease).is_ok_and(|lease| {
                daemon_admission::recorded_owner(&lease).map(|owner| owner.pid()) == Some(pid)
            })
        };
        while !private_lock_is_held(&lease).unwrap()
            || !published()
            || (ready_reply.is_some() && !socket.exists())
        {
            if let Some(status) = child.0.try_wait().unwrap() {
                panic!("fixture window {slot} exited before it was ready: {status}");
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the window never took its slot"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        child
    }

    fn exit_signal(&mut self) -> Option<i32> {
        use std::os::unix::process::ExitStatusExt;
        self.0
            .try_wait()
            .unwrap()
            .and_then(|status| status.signal())
    }
}

impl Drop for LingeringWindow {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
#[ignore = "child process for saved-window termination tests"]
fn lingering_window_child() {
    let Some(lease) = env::var_os(LINGERING_LEASE) else {
        return;
    };
    if env::var_os(LINGERING_IGNORES_TERM).is_some() {
        // SAFETY: ignoring a signal installs no handler code.
        unsafe { libc::signal(libc::SIGTERM, libc::SIG_IGN) };
    }
    // Record ownership as a window's lease does: Darwin has no kernel
    // lock index, so the recorded owner is its only candidate.
    let mut lease = owned_lock(Path::new(&lease), libc::LOCK_EX).unwrap();
    daemon_admission::publish_capability(lease.file_mut()).unwrap();
    if let Some(socket) = env::var_os(LINGERING_SOCKET) {
        // The path appears at bind, before listen, so a parent that saw
        // it could be refused: bind apart and move it into place.
        let mut binding = socket.clone();
        binding.push(".binding");
        let listener = crate::descriptor::with_socket_address(Path::new(&binding), |address| {
            crate::descriptor::bind(address)
        })
        .unwrap();
        fs::rename(&binding, &socket).unwrap();
        let ready_reply = env::var(LINGERING_READY_REPLY).unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let stream = stream.unwrap();
                let request = read_capped_line(&stream).unwrap();
                let response = match request.as_str() {
                    "update-ready" => ready_reply.as_str(),
                    request if request.starts_with("update-recheck ") => {
                        "ready-with-pane-notes: One saved pane needs attention"
                    }
                    _ => "ok",
                };
                writeln!(&stream, "{response}").unwrap();
            }
        });
    }
    std::thread::sleep(Duration::from_secs(60));
}

#[cfg(target_os = "linux")]
#[test]
fn a_live_attach_only_window_can_show_the_retained_recovery_notice() {
    let runtime = LingeringWindow::runtime();
    let mut guard = guard_in(runtime.path());
    let mut window = LingeringWindow::spawn_answering(runtime.path(), "second");
    let executable = env::current_exe().unwrap().canonicalize().unwrap();
    let slots = ["second".to_owned()];

    assert!(guard.verify_cutover_windows(&slots, &executable).is_err());
    guard.set_recovery_restore_only();
    let outcomes = guard
        .verify_cutover_window_outcomes(&slots, &executable, None)
        .unwrap();
    let notes = outcomes.notes(&slots, true).unwrap().unwrap();
    assert_eq!(notes, "Shared workspace unavailable");
    assert!(window.0.try_wait().unwrap().is_none());
    assert_eq!(guard.verified_windows().unwrap()[0].pid(), window.0.id());
}

#[cfg(target_os = "linux")]
#[test]
fn verification_retry_asks_the_same_live_window_for_a_current_verdict() {
    let runtime = LingeringWindow::runtime();
    let guard = UiUpdateGuard {
        lock: Some(
            owned_lock(
                &runtime
                    .path()
                    .join(format!("{APPLICATION_LOCK_FILE}.update")),
                libc::LOCK_EX | libc::LOCK_NB,
            )
            .unwrap(),
        ),
        runtime: runtime.path().into(),
        _legacy_fence: owned_lock(
            &runtime.path().join(APPLICATION_LOCK_FILE),
            libc::LOCK_SH | libc::LOCK_NB,
        )
        .unwrap(),
        prepared: Vec::new(),
        closed: Vec::new(),
        close: CloseEvidence::default(),
        fallback_executable: Some(runtime.path().join("no-ui-in-tests")),
        restore_policy: WindowRestorePolicy::Ordinary,
    };
    let mut window = LingeringWindow::spawn_answering(runtime.path(), "second");
    let executable = env::current_exe().unwrap().canonicalize().unwrap();
    let slots = ["second".to_owned()];

    let first = guard
        .verify_cutover_windows(&slots, &executable)
        .unwrap_err();
    assert!(
        first
            .to_string()
            .starts_with(UI_LAUNCH_RECOVERY_INCOMPLETE_PREFIX)
    );
    let job = uuid::Uuid::new_v4().to_string();
    let recheck = |slots: &[String]| {
        verified_window_restore_notes(
            slots,
            Ok(WindowRestoreOutcomes::default()),
            guard.verify_cutover_window_outcomes(slots, &executable, Some(&job)),
        )
    };
    let notes = recheck(&slots).unwrap();
    assert_eq!(notes.as_deref(), Some("One saved pane needs attention"));
    assert!(window.0.try_wait().unwrap().is_none());
    assert_eq!(guard.verified_windows().unwrap()[0].pid(), window.0.id());

    fs::create_dir(runtime.path().join(slot_lock_name("broken-lease"))).unwrap();
    let slots = ["broken-lease".to_owned(), "second".to_owned()];
    let failure = recheck(&slots).unwrap_err().to_string();
    assert!(failure.contains("broken-lease"), "{failure}");
    assert!(
        failure.contains("second: One saved pane needs attention"),
        "{failure}"
    );
    assert!(window.0.try_wait().unwrap().is_none());
}

#[cfg(target_os = "linux")]
#[test]
fn a_failed_slot_does_not_mask_an_already_open_windows_pane_notes() {
    let runtime = LingeringWindow::runtime();
    let guard = UiUpdateGuard {
        lock: Some(
            owned_lock(
                &runtime
                    .path()
                    .join(format!("{APPLICATION_LOCK_FILE}.update")),
                libc::LOCK_EX | libc::LOCK_NB,
            )
            .unwrap(),
        ),
        runtime: runtime.path().into(),
        _legacy_fence: owned_lock(
            &runtime.path().join(APPLICATION_LOCK_FILE),
            libc::LOCK_SH | libc::LOCK_NB,
        )
        .unwrap(),
        prepared: Vec::new(),
        closed: Vec::new(),
        close: CloseEvidence::default(),
        fallback_executable: Some(runtime.path().join("no-ui-in-tests")),
        restore_policy: WindowRestorePolicy::Ordinary,
    };
    fs::create_dir(runtime.path().join(slot_lock_name("broken-lease"))).unwrap();
    let mut window = LingeringWindow::spawn_with(
        runtime.path(),
        "second",
        false,
        Some("ready-with-pane-notes: Its terminal could not reconnect"),
    );
    let mut clean =
        LingeringWindow::spawn_with(runtime.path(), "third", false, Some(UI_LAUNCH_READY));
    let executable = env::current_exe().unwrap().canonicalize().unwrap();
    let slots = ["broken-lease", "second", "third"].map(str::to_owned);
    let job = uuid::Uuid::new_v4().to_string();
    let launched = WindowRestoreOutcomes {
        by_slot: BTreeMap::from([
            (
                "second".into(),
                Ok(RestoredWindow::Ready(Some(
                    "Its terminal could not reconnect".into(),
                ))),
            ),
            (
                "third".into(),
                Ok(RestoredWindow::Ready(Some(
                    "An outdated pane warning".into(),
                ))),
            ),
        ]),
        ..Default::default()
    };
    let verified = guard.verify_cutover_window_outcomes(&slots, &executable, Some(&job));
    let failure = verified_window_restore_notes(&slots, Ok(launched), verified)
        .unwrap_err()
        .to_string();
    assert!(failure.contains("broken-lease"), "{failure}");
    assert!(
        failure.contains("second: Its terminal could not reconnect"),
        "{failure}"
    );
    assert_eq!(
        failure.matches("Its terminal could not reconnect").count(),
        1
    );
    assert!(!failure.contains("An outdated pane warning"), "{failure}");
    assert!(window.0.try_wait().unwrap().is_none());
    assert!(clean.0.try_wait().unwrap().is_none());
}

fn pin_committed(guard: &mut UiUpdateGuard, slot: &str) {
    let window = verified_window_lease_owners_in(&guard.runtime, Path::new("/proc"))
        .unwrap()
        .pop()
        .unwrap();
    guard.close.pinned.push((slot.into(), window));
    guard.close.committed.push((slot.into(), 0));
    guard.closed.push(slot.into());
}

#[test]
fn a_window_without_save_evidence_keeps_running_and_cancels_the_update() {
    let runtime = tempdir().unwrap();
    let mut guard = guard_in(runtime.path());
    let mut window = LingeringWindow::spawn(runtime.path(), "second", false);
    pin_committed(&mut guard, "second");
    let error = guard
        .terminate_saved_windows(Duration::from_secs(45), &|_, _| Ok(false), Duration::ZERO)
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert_eq!(
        window.exit_signal(),
        None,
        "an unsaved window is never signalled"
    );
    // Unacknowledged commit is equally no proof, even with a flush.
    guard.close.committed.clear();
    assert!(
        guard
            .terminate_saved_windows(Duration::from_secs(45), &|_, _| Ok(true), Duration::ZERO)
            .is_err()
    );
    assert_eq!(window.exit_signal(), None);
    // Recovery reports a committed window that never exits, bounded.
    let error = guard
        .wait_for_committed_windows_within(Duration::from_millis(100))
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert!(error.to_string().contains("second"), "{error}");
}

#[test]
fn a_window_that_exits_while_being_verified_counts_as_closed() {
    let runtime = tempdir().unwrap();
    let mut guard = guard_in(runtime.path());
    let mut window = LingeringWindow::spawn(runtime.path(), "second", false);
    pin_committed(&mut guard, "second");
    // It exits after its slot was listed but before it was verified:
    // its procfs entries vanish, which must not read as unverifiable.
    window.0.kill().unwrap();
    window.0.wait().unwrap();
    let unreadable = |_, _| Err(io::Error::other("no save report"));
    assert!(matches!(
        guard.saved_window("second", &unreadable),
        Ok(None)
    ));
    guard.close.committed.clear();
    assert!(
        matches!(guard.saved_window("second", &unreadable), Ok(None)),
        "an exited window needs no commit acknowledgement either"
    );
}

#[test]
fn a_saved_window_that_lingers_is_terminated_and_the_candidate_starts() {
    let runtime = tempdir().unwrap();
    let mut guard = guard_in(runtime.path());
    let mut window = LingeringWindow::spawn(runtime.path(), "second", false);
    pin_committed(&mut guard, "second");
    let checked = std::cell::Cell::new(None);
    guard
        .terminate_saved_windows(
            Duration::from_secs(45),
            &|pid, since| {
                checked.set(Some((pid, since)));
                Ok(true)
            },
            Duration::from_secs(5),
        )
        .unwrap();
    assert_eq!(checked.get(), Some((window.0.id(), 0)));
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while window.exit_signal().is_none() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(window.exit_signal(), Some(libc::SIGTERM));
    assert!(running_window_slots(runtime.path()).unwrap().is_empty());
    guard
        .wait_for_committed_windows_within(Duration::from_secs(1))
        .unwrap();
}

#[test]
fn a_window_that_saves_after_commit_but_lingers_is_ended_at_the_close_deadline() {
    let runtime = LingeringWindow::runtime();
    let mut guard = guard_in(runtime.path());
    let mut window = LingeringWindow::spawn_answering(runtime.path(), "second");
    let slots = guard.prepare_windows(Duration::from_secs(5)).unwrap();
    assert_eq!(slots, ["second"]);
    assert_eq!(
        guard.close.pinned.len(),
        1,
        "prepare pins the window process"
    );
    let before_commit = unix_millis_now();
    let checked = std::cell::Cell::new(None);
    guard
        .close_prepared_windows_with(
            &slots,
            Duration::from_millis(300),
            |pid, since| {
                checked.set(Some((pid, since)));
                // A save recorded before the commit request is no proof;
                // this one is recorded after it.
                Ok(since >= before_commit)
            },
            Duration::from_secs(5),
        )
        .unwrap();
    let (pid, since) = checked
        .get()
        .expect("the deadline consults the save report");
    assert_eq!(pid, window.0.id());
    assert!(since >= before_commit && since <= unix_millis_now());
    assert!(guard.prepared.is_empty(), "closing completed");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while window.exit_signal().is_none() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(window.exit_signal(), Some(libc::SIGTERM));
}

#[test]
fn a_window_whose_only_save_predates_the_commit_cancels_the_update() {
    let runtime = LingeringWindow::runtime();
    let mut guard = guard_in(runtime.path());
    let mut window = LingeringWindow::spawn_answering(runtime.path(), "second");
    let slots = guard.prepare_windows(Duration::from_secs(5)).unwrap();
    let before_commit = unix_millis_now();
    let error = guard
        .close_prepared_windows_with(
            &slots,
            Duration::from_millis(300),
            // The only complete flush was recorded before the commit.
            |_, since| Ok(since < before_commit),
            Duration::ZERO,
        )
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert_eq!(window.exit_signal(), None);
    assert!(
        !guard.prepared.is_empty(),
        "the update still owns a prepared window"
    );
    // Drop must not wait out a window this test keeps alive.
    guard.prepared.clear();
    guard.closed.clear();
}

#[test]
fn rollback_ends_a_saved_committed_window_before_the_daemon_restarts() {
    let runtime = tempdir().unwrap();
    let mut guard = guard_in(runtime.path());
    let mut window = LingeringWindow::spawn(runtime.path(), "second", true);
    pin_committed(&mut guard, "second");
    guard
        .settle_committed_windows_with(
            Duration::from_millis(100),
            |_, _| Ok(true),
            Duration::from_millis(200),
            || false,
            UNPROVEN_WINDOW_PROGRESS,
        )
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while window.exit_signal().is_none() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(window.exit_signal(), Some(libc::SIGKILL));
    assert!(running_window_slots(runtime.path()).unwrap().is_empty());
}

#[test]
fn rollback_waits_for_an_unsaved_window_and_never_kills_it() {
    let runtime = tempdir().unwrap();
    let mut guard = guard_in(runtime.path());
    // It ignores SIGTERM, like a window wedged after acknowledging.
    let mut window = LingeringWindow::spawn(runtime.path(), "second", true);
    pin_committed(&mut guard, "second");
    let polls = std::cell::Cell::new(0);
    let error = guard
        .settle_committed_windows_with(
            Duration::from_millis(100),
            |_, _| Ok(false),
            Duration::ZERO,
            || {
                polls.set(polls.get() + 1);
                polls.get() > 20
            },
            Duration::from_millis(100),
        )
        .unwrap_err();
    // Only an interrupt ends the wait; no daemon may start beside it.
    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    let pid = window.0.id();
    assert_eq!(
        error.to_string(),
        format!(
            "Window second (pid {pid}) is still closing, so the background service was not restarted. To continue now, end it: kill {pid}, then run: cagents daemon start"
        )
    );
    assert_eq!(
        window.exit_signal(),
        None,
        "an unsaved window is never killed"
    );
    assert_eq!(running_window_slots(runtime.path()).unwrap(), ["second"]);
}

#[test]
fn rollback_sends_an_unsaved_window_one_sigterm_and_waits_for_it() {
    let runtime = tempdir().unwrap();
    let mut guard = guard_in(runtime.path());
    let mut window = LingeringWindow::spawn(runtime.path(), "second", false);
    pin_committed(&mut guard, "second");
    guard
        .settle_committed_windows_with(
            Duration::from_millis(100),
            |_, _| Ok(false),
            Duration::ZERO,
            || false,
            UNPROVEN_WINDOW_PROGRESS,
        )
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while window.exit_signal().is_none() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(window.exit_signal(), Some(libc::SIGTERM));
}

#[test]
fn rollback_restarts_beside_a_window_that_never_acknowledged_closing() {
    let runtime = tempdir().unwrap();
    let mut guard = guard_in(runtime.path());
    let mut window = LingeringWindow::spawn(runtime.path(), "second", false);
    pin_committed(&mut guard, "second");
    // Its slot was marked closed before update-commit, but the window
    // never acknowledged it: it may be healthy and never exit. Even a
    // save report must not get it signalled or awaited.
    guard.close.committed.clear();
    guard
        .settle_committed_windows_with(
            Duration::from_millis(100),
            |_, _| Ok(true),
            Duration::ZERO,
            || panic!("a healthy window must not be waited for"),
            UNPROVEN_WINDOW_PROGRESS,
        )
        .unwrap();
    assert_eq!(window.exit_signal(), None);
    assert_eq!(running_window_slots(runtime.path()).unwrap(), ["second"]);
    // A window that never received a commit is not awaited at all.
    guard.closed.clear();
    guard
        .settle_committed_windows_with(
            Duration::from_secs(30),
            |_, _| Ok(true),
            Duration::ZERO,
            || panic!("nothing is closing"),
            UNPROVEN_WINDOW_PROGRESS,
        )
        .unwrap();
    assert_eq!(window.exit_signal(), None);
}

#[test]
fn rollback_restarts_beside_a_slot_another_process_now_holds() {
    let runtime = tempdir().unwrap();
    let mut guard = guard_in(runtime.path());
    let mut first = LingeringWindow::spawn(runtime.path(), "second", false);
    pin_committed(&mut guard, "second");
    // The committed window exits and the user reopens that slot.
    first.0.kill().unwrap();
    first.0.wait().unwrap();
    let mut reopened = LingeringWindow::spawn(runtime.path(), "second", false);
    guard
        .settle_committed_windows_with(
            Duration::from_millis(100),
            |_, _| Ok(false),
            Duration::ZERO,
            || panic!("a reopened window must not be waited for"),
            UNPROVEN_WINDOW_PROGRESS,
        )
        .unwrap();
    assert_eq!(reopened.exit_signal(), None);
}

#[test]
fn a_saved_window_that_ignores_sigterm_is_killed_after_its_grace() {
    let runtime = tempdir().unwrap();
    let mut guard = guard_in(runtime.path());
    let mut window = LingeringWindow::spawn(runtime.path(), "second", true);
    pin_committed(&mut guard, "second");
    guard
        .terminate_saved_windows(
            Duration::from_secs(45),
            &|_, _| Ok(true),
            Duration::from_millis(200),
        )
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while window.exit_signal().is_none() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(window.exit_signal(), Some(libc::SIGKILL));
    assert!(running_window_slots(runtime.path()).unwrap().is_empty());
}

#[test]
fn update_guard_sees_no_windows_without_mistaking_its_own_fence_for_a_legacy_ui() {
    let runtime = tempfile::tempdir().unwrap();
    let lock = owned_lock(
        &runtime
            .path()
            .join(format!("{APPLICATION_LOCK_FILE}.update")),
        libc::LOCK_EX | libc::LOCK_NB,
    )
    .unwrap();
    let legacy = owned_lock(
        &runtime.path().join(APPLICATION_LOCK_FILE),
        libc::LOCK_SH | libc::LOCK_NB,
    )
    .unwrap();
    let guard = UiUpdateGuard {
        lock: Some(lock),
        runtime: runtime.path().into(),
        _legacy_fence: legacy,
        prepared: Vec::new(),
        closed: Vec::new(),
        close: CloseEvidence::default(),
        fallback_executable: None,
        restore_policy: WindowRestorePolicy::Ordinary,
    };
    // A daemon-only update has no windows; the generic probe cannot tell
    // the guard's own shared fence from a window that is still opening.
    assert!(verified_windows_within(runtime.path(), Path::new("/proc"), Duration::ZERO).is_err());
    assert!(guard.verified_windows().unwrap().is_empty());
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn an_update_lets_go_of_the_launch_fence_and_takes_it_back() {
    let runtime = tempdir().unwrap();
    let guard = guard_in(runtime.path());
    let fence = daemon_admission::fence_path_in(runtime.path());
    let held = || exclusive_lock_is_held(&open_owned_lock(&fence).unwrap()).unwrap();

    let held_meanwhile = guard.while_free(Duration::ZERO, || io::Result::Ok(held()));
    assert!(!held_meanwhile.unwrap());
    assert!(held());

    // Somebody opened a window and hasn't let go yet.
    let open_window = || owned_lock(&fence, libc::LOCK_SH | libc::LOCK_NB).unwrap();
    let opening = guard.while_free(Duration::ZERO, || io::Result::Ok(open_window()));
    let error = opening.err().unwrap();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);

    // Why the update can't go on is what a person wants to know.
    let mut window = None;
    let failed = guard.while_free(Duration::ZERO, || {
        window = Some(open_window());
        Err::<(), _>(io::Error::other("the new window didn't open"))
    });
    let error = failed.err().unwrap();
    assert_eq!(error.to_string(), "the new window didn't open");
    drop(window);
}

#[cfg(target_os = "linux")]
#[test]
fn desktop_capture_uses_the_two_verified_window_owners() {
    let runtime = LingeringWindow::runtime();
    let mut guard = guard_in(runtime.path());
    let _x11 = LingeringWindow::spawn_configured(runtime.path(), "x11", false, None, |command| {
        command.env_clear().env("DISPLAY", ":99");
    });
    let _wayland =
        LingeringWindow::spawn_configured(runtime.path(), "wayland", false, None, |command| {
            command
                .env_clear()
                .env("XDG_RUNTIME_DIR", runtime.path())
                .env("WAYLAND_DISPLAY", "fixture-wayland");
        });
    guard.capture_window_displays().unwrap();
    let captured = &guard.window_displays().unwrap().slots;
    assert_eq!(captured.len(), 2);
    let value = |slot: &str, key: &str| {
        let mut child = process::Command::new("fixture-ui");
        captured[slot].for_relaunch(&mut child);
        child
            .get_envs()
            .find(|(name, _)| *name == key)
            .and_then(|(_, value)| value.map(OsStr::to_owned))
    };
    use std::ffi::OsStr;
    assert_eq!(value("x11", "DISPLAY"), Some(":99".into()));
    assert_eq!(value("x11", "WAYLAND_DISPLAY"), None);
    assert_eq!(value("wayland", "DISPLAY"), None);
    assert_eq!(
        value("wayland", "WAYLAND_DISPLAY"),
        Some(runtime.path().join("fixture-wayland").into_os_string())
    );
}

#[cfg(target_os = "linux")]
#[test]
fn an_update_can_leave_the_launch_fence_with_its_exact_successor() {
    let runtime = tempdir().unwrap();
    let path = runtime
        .path()
        .join(format!("{APPLICATION_LOCK_FILE}.update"));
    let mut guard = guard_in(runtime.path());
    let inherited = successor_copy(&guard);
    guard.leave_launch_fence_with_successor();
    drop(guard);
    assert!(owned_lock(&path, libc::LOCK_EX | libc::LOCK_NB).is_err());
    drop(inherited);
    assert!(owned_lock(&path, libc::LOCK_EX | libc::LOCK_NB).is_ok());
}

#[cfg(target_os = "linux")]
#[test]
fn a_failed_successor_reopen_waits_on_a_fresh_launch_fence() {
    let runtime = tempfile::tempdir_in("/var/tmp").unwrap();
    let path = daemon_admission::fence_path_in(runtime.path());
    let mut guard = guard_in(runtime.path());
    guard.closed.push(PRIMARY_WINDOW.into());
    let inherited = successor_copy(&guard);
    assert!(matches!(
        guard.wait_after_successor(Duration::ZERO),
        Err(error) if error.kind() == io::ErrorKind::TimedOut
    ));
    // Giving up must not unlock the shared inherited description or queue
    // a delayed takeover that can race a user's next launch.
    assert!(private_lock_is_held(&path).unwrap());
    drop(inherited);
    assert!(!private_lock_is_held(&path).unwrap());
    let mut guard = guard_in(runtime.path());
    guard.closed.push(PRIMARY_WINDOW.into());
    let inherited = successor_copy(&guard);
    let (guard, slots) = std::thread::scope(|scope| {
        let (started, waiting) = std::sync::mpsc::sync_channel(0);
        let waiter = scope.spawn(move || {
            started.send(()).unwrap();
            guard.wait_after_successor(Duration::from_secs(2))
        });
        waiting.recv().unwrap();
        std::thread::sleep(Duration::from_millis(50));
        assert!(!waiter.is_finished(), "reopen raced the inherited fence");
        drop(inherited);
        waiter.join().unwrap().unwrap()
    });
    assert_eq!(slots, [PRIMARY_WINDOW]);
    assert!(private_lock_is_held(&path).unwrap());
    drop(guard);
    assert!(!private_lock_is_held(&path).unwrap());
}

#[test]
fn recovery_guard_relaunch_and_drop_keep_attachment_policy_out_of_ordinary_launches() {
    const CHILD: &str = "CAGENTS_TEST_RECOVERY_WINDOW_POLICY";
    if env::var_os(CHILD).is_some() {
        initialize_window_restore_policy(WindowRestorePolicy::ExistingOnly).unwrap();
        let executable = PathBuf::from(env::var_os("CAGENTS_TEST_WINDOW_EXECUTABLE").unwrap());
        let arguments = PathBuf::from(env::var_os("CAGENTS_TEST_WINDOW_ARGUMENTS").unwrap());
        #[cfg(target_os = "linux")]
        {
            let mut guard = UiUpdateGuard::acquire().unwrap();
            guard.set_fallback_executable(executable.clone());
            guard.set_recovery_restore_only();
            guard.closed.push(PRIMARY_WINDOW.into());
            let inherited = successor_copy(&guard);
            let fence = daemon_admission::fence_path_in(&guard.runtime);
            assert!(matches!(
                guard.wait_after_successor(Duration::ZERO),
                Err(error) if error.kind() == io::ErrorKind::TimedOut
            ));
            assert!(private_lock_is_held(&fence).unwrap());
            assert!(
                !arguments.exists(),
                "a saved window launched while the successor still held the fence"
            );
            drop(inherited);
        }
        let mut guard = UiUpdateGuard::acquire().unwrap();
        guard.set_recovery_restore_only();
        guard.set_fallback_executable(executable.clone());
        guard.closed.push(PRIMARY_WINDOW.into());
        // Model a fallible recovery after a committed window close.
        drop(guard);
        let drop_arguments = fs::read_to_string(&arguments).unwrap();
        assert!(
            drop_arguments
                .lines()
                .any(|arg| arg == RESTORE_EXISTING_ONLY_ARGUMENT)
        );

        let mut guard = UiUpdateGuard::acquire().unwrap();
        guard.set_recovery_restore_only();
        let _reopened = owned_lock(
            &guard.runtime.join(slot_lock_name("second")),
            libc::LOCK_EX | libc::LOCK_NB,
        )
        .unwrap();
        guard
            .relaunch_missing_windows(&[PRIMARY_WINDOW.into(), "second".into()], &executable)
            .unwrap();
        let explicit_arguments = fs::read_to_string(&arguments).unwrap();
        assert!(explicit_arguments.contains("--window\nprimary\n"));
        assert!(
            explicit_arguments
                .lines()
                .any(|arg| arg == RESTORE_EXISTING_ONLY_ARGUMENT)
        );

        fs::remove_file(&arguments).unwrap();
        let mut guard = UiUpdateGuard::acquire().unwrap();
        guard.set_recovery_restore_only();
        let mut slots = vec!["broken-lease".to_owned()];
        let lease = guard.runtime.join(slot_lock_name(&slots[0]));
        fs::write(&lease, "saved window evidence").unwrap();
        fs::set_permissions(&lease, fs::Permissions::from_mode(0o644)).unwrap();
        let alias = guard.runtime.join("lease-evidence");
        fs::hard_link(&lease, &alias).unwrap();
        #[cfg(target_os = "linux")]
        {
            let slot = crate::device::scoped_window_slot("unavailable", PRIMARY_WINDOW);
            fs::create_dir(device_reconnect_lock_path(&slot).unwrap()).unwrap();
            slots.push(slot);
        }
        slots.push(PRIMARY_WINDOW.into());
        let failure = guard
            .relaunch_missing_windows(&slots, &executable)
            .unwrap_err()
            .to_string();
        for slot in &slots[..slots.len() - 1] {
            assert!(failure.contains(slot));
        }
        let recovery_arguments = fs::read_to_string(&arguments).unwrap();
        assert!(recovery_arguments.contains("--window\nprimary\n"));
        assert!(recovery_arguments.contains(RESTORE_EXISTING_ONLY_ARGUMENT));

        let guard = UiUpdateGuard::acquire_for_cutover().unwrap();
        let error = guard
            .verify_cutover_windows(&slots, &executable)
            .unwrap_err();
        assert_eq!(error.to_string(), "update ownership is unavailable");
        assert_eq!(fs::read_to_string(&alias).unwrap(), "saved window evidence");
        assert_eq!(fs::metadata(&lease).unwrap().mode() & 0o777, 0o644);
        assert_eq!(fs::metadata(&alias).unwrap().mode() & 0o777, 0o644);
        assert_eq!(fs::metadata(&lease).unwrap().nlink(), 2);
        let failure = guard
            .relaunch_missing_windows(&["broken-lease".into(), "second".into()], &executable)
            .unwrap_err()
            .to_string();
        assert!(failure.contains("broken-lease"));

        // A later ordinary launch from this same process has no recovery
        // argv or environment policy to inherit.
        launch_window_at(
            &executable,
            PRIMARY_WINDOW,
            WindowRestorePolicy::Ordinary,
            #[cfg(target_os = "linux")]
            None,
        )
        .unwrap();
        let ordinary_arguments = fs::read_to_string(&arguments).unwrap();
        assert!(
            !ordinary_arguments
                .lines()
                .any(|arg| arg == RESTORE_EXISTING_ONLY_ARGUMENT)
        );
        assert!(ordinary_arguments.contains("--window\nprimary\n"));
        return;
    }
    let root = tempdir().unwrap();
    for directory in ["home", "runtime", "config", "data", "cache"] {
        fs::create_dir(root.path().join(directory)).unwrap();
    }
    let executable = root.path().join("fake-ui");
    fs::write(&executable, "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$CAGENTS_TEST_WINDOW_ARGUMENTS\"\nprintf 'ready\\n'\n").unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    let name = std::thread::current().name().unwrap().to_owned();
    let output = process::Command::new(env::current_exe().unwrap())
        .args(["--exact", &name, "--nocapture"])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", root.path().join("home"))
        .env("XDG_RUNTIME_DIR", root.path().join("runtime"))
        .env("XDG_CONFIG_HOME", root.path().join("config"))
        .env("XDG_DATA_HOME", root.path().join("data"))
        .env("XDG_CACHE_HOME", root.path().join("cache"))
        .env("CAGENTS_TEST_WINDOW_EXECUTABLE", &executable)
        .env(
            "CAGENTS_TEST_WINDOW_ARGUMENTS",
            root.path().join("arguments"),
        )
        .env(CHILD, "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn window_slot_observers_only_report_exclusive_leases() {
    let runtime = tempfile::tempdir().unwrap();
    let path = runtime.path().join(slot_lock_name("second"));
    let probe = owned_lock(&path, libc::LOCK_SH | libc::LOCK_NB).unwrap();
    let metadata = probe.metadata().unwrap();
    assert!(running_window_slots(runtime.path()).unwrap().is_empty());
    assert!(lease_released(&probe, &metadata).unwrap());
    let mut probe = Some(probe);
    let lease = acquire_window_slot(&path, |_| drop(probe.take().unwrap())).unwrap();
    assert!(probe.is_none(), "launch waited for the shared observer");
    assert_eq!(running_window_slots(runtime.path()).unwrap(), ["second"]);
    assert!(!lease_released(&lease, &metadata).unwrap());
    assert_eq!(
        acquire_window_slot(&path, |_| panic!("an exclusive lease is occupied"))
            .unwrap_err()
            .kind(),
        io::ErrorKind::WouldBlock,
    );
}

#[cfg(all(feature = "ui", target_os = "linux"))]
#[test]
fn a_window_replays_its_startup_progress_to_the_successor() {
    let (mut reporting, mut verifying) = UnixStream::pair().unwrap();
    verifying
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let startup = std::sync::Mutex::new(WindowStartup {
        saved_chats: Some(2),
        result: None,
    });
    let changed = std::sync::Condvar::new();
    std::thread::scope(|scope| {
        let reporter = scope.spawn(|| {
            wait_for_cutover_window(&mut reporting, &startup, &changed, Duration::from_secs(2))
        });
        let progress = read_capped_line(&verifying);
        startup.lock().unwrap().result = Some(ui_startup_message(Ok(Some("saved panes")), true));
        changed.notify_all();
        assert_eq!(progress.unwrap(), "recovering: 2");
        assert_eq!(
            crate::control::read_ui_launch_handshake(&mut verifying, Duration::from_secs(2))
                .unwrap()
                .as_deref(),
            Some("saved panes")
        );
        reporter.join().unwrap().unwrap();
    });
}

/// A device window names no window of this computer, so the one it was opened
/// from is found among those it could have been (#9114).
#[cfg(feature = "ui")]
#[test]
fn a_device_window_finds_the_open_window_it_was_opened_from() {
    let runtime = tempfile::tempdir().unwrap();
    let beside = |device: &str, name: &str| {
        let scoped = crate::device::scoped_window_slot("build-host", name);
        window_beside_in(runtime.path(), device, &scoped).unwrap()
    };
    // The primary window is where this computer opens, so it needn't be open.
    assert_eq!(
        beside("build-host", PRIMARY_WINDOW).as_deref(),
        Some(PRIMARY_WINDOW)
    );
    assert_eq!(beside("laptop", PRIMARY_WINDOW), None);
    assert_eq!(beside("build-host", "second"), None);
    let second = WindowLease::acquire_in(runtime.path(), true, Some("second")).unwrap();
    assert_eq!(beside("build-host", "second").as_deref(), Some("second"));
    assert_eq!(beside("build-host", "third"), None);
    drop(second);
    assert_eq!(beside("build-host", "second"), None);
}

#[test]
fn a_check_for_windows_waits_for_a_window_another_launch_is_starting() {
    let runtime = tempfile::tempdir().unwrap();
    let path = runtime.path().to_path_buf();
    // A starting window shares the application lock before it takes its
    // slot, so for a moment it has no lease owner to verify (#2979).
    let (shared, lock_shared) = std::sync::mpsc::channel();
    let starting = std::thread::spawn(move || {
        let (lease, slot) = WindowLease::acquire_in(&path, true, Some("second")).unwrap();
        drop(lease._slot);
        shared.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let mut slot_lock =
            acquire_window_slot(&path.join(slot_lock_name(&slot)), std::thread::sleep).unwrap();
        daemon_admission::publish_capability(slot_lock.file_mut()).unwrap();
        (lease._legacy_fence, slot_lock)
    });
    lock_shared.recv().unwrap();
    // The check joins that window once it holds its slot.
    let owners =
        verified_windows_within(runtime.path(), Path::new("/proc"), Duration::from_secs(10))
            .unwrap();
    assert_eq!(owners.len(), 1);
    assert_eq!(owners[0].pid(), std::process::id());
    let (legacy_fence, slot) = starting.join().unwrap();
    drop(owners);
    drop(slot);

    // A holder that lets go without opening a window leaves no owner.
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        drop(legacy_fence);
    });
    assert!(
        verified_windows_within(runtime.path(), Path::new("/proc"), Duration::from_secs(10))
            .unwrap()
            .is_empty()
    );
    release.join().unwrap();
}

#[test]
fn a_starting_window_waits_out_a_peer_probe_for_legacy_owners() {
    let runtime = tempfile::tempdir().unwrap();
    // A peer launcher's probe holds the application lock exclusively for
    // as long as one flock call; a window starting meanwhile still opens.
    let probe = owned_lock(
        &runtime.path().join(APPLICATION_LOCK_FILE),
        libc::LOCK_EX | libc::LOCK_NB,
    )
    .unwrap();
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        drop(probe);
    });
    share_application_lock_within(runtime.path(), Duration::from_secs(10)).unwrap();
    release.join().unwrap();
    // A legacy UI's exclusive lease outlasts that allowance.
    let legacy = ApplicationLease::acquire_in(runtime.path()).unwrap();
    let Err(refused) = WindowLease::acquire_in(runtime.path(), false, None) else {
        panic!("a window opened beside a legacy UI");
    };
    assert_eq!(refused.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(refused.to_string(), OLDER_WINDOW_RUNNING);
    drop(legacy);
    assert_eq!(
        WindowLease::acquire_in(runtime.path(), false, None)
            .unwrap()
            .1,
        PRIMARY_WINDOW
    );
}

#[test]
fn a_check_for_windows_refuses_a_legacy_ui_once_its_lock_outlasts_a_probe() {
    let runtime = tempfile::tempdir().unwrap();
    let legacy = ApplicationLease::acquire_in(runtime.path()).unwrap();
    let started = std::time::Instant::now();
    let Err(refused) =
        verified_windows_within(runtime.path(), Path::new("/proc"), UNLEASED_OWNER_PATIENCE)
    else {
        panic!("a legacy UI's lease was read as absence");
    };
    let waited = started.elapsed();
    assert_eq!(refused.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(refused.to_string(), OLDER_WINDOW_RUNNING);
    // Refused once the lease outlasts a peer's probe, not after the whole
    // wait for a starting window.
    assert!(
        (PEER_PROBE_ALLOWANCE..UNLEASED_OWNER_PATIENCE).contains(&waited),
        "refused after {waited:?}"
    );
    drop(legacy);
}

#[test]
fn a_check_for_windows_never_reads_peer_probes_as_a_legacy_ui() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let runtime = tempfile::tempdir().unwrap();
    let shared_runtime = runtime.path().to_path_buf();
    let path = runtime.path().join(APPLICATION_LOCK_FILE);
    // A holder with no window lease keeps the lock shared, except for the
    // moments a peer's probe holds it exclusively.
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let peer = std::thread::spawn({
        let stop = stop.clone();
        move || {
            while !stop.load(Ordering::Relaxed) {
                let probe = owned_lock(&path, libc::LOCK_EX | libc::LOCK_NB);
                std::thread::sleep(Duration::from_millis(1));
                drop(probe);
                // The check's own probe may hold it for a moment too.
                let shared = share_application_lock(&shared_runtime).unwrap();
                std::thread::sleep(Duration::from_millis(9));
                drop(shared);
            }
        }
    });
    let result =
        verified_windows_within(runtime.path(), Path::new("/proc"), Duration::from_secs(1));
    stop.store(true, Ordering::Relaxed);
    peer.join().unwrap();
    // The check may slip between the holds and find no windows, or give
    // up on a window that never opens, but never names an older one.
    match result {
        Ok(windows) => assert!(windows.is_empty()),
        Err(error) => assert_eq!(
            error.to_string(),
            "another cagents window is still opening; try again in a moment"
        ),
    }
}

#[test]
fn recovery_rejects_unknown_legacy_ownership_and_pending_handoff() {
    let runtime = tempfile::tempdir().unwrap();
    let refusal = || {
        let Err(refused) =
            verified_windows_within(runtime.path(), Path::new("/proc"), Duration::ZERO)
        else {
            panic!("unleased application ownership was read as absence");
        };
        assert_eq!(refused.kind(), io::ErrorKind::WouldBlock);
        refused.to_string()
    };
    let legacy = ApplicationLease::acquire_in(runtime.path()).unwrap();
    assert_eq!(
        refusal(),
        "an older cagents window is running; close it and try again"
    );
    drop(legacy);
    let unleased = owned_lock(
        &runtime.path().join(APPLICATION_LOCK_FILE),
        libc::LOCK_SH | libc::LOCK_NB,
    )
    .unwrap();
    assert_eq!(
        refusal(),
        "another cagents window is still opening; try again in a moment"
    );
    drop(unleased);
    let update = runtime
        .path()
        .join(format!("{APPLICATION_LOCK_FILE}.update"));
    let handoff = owned_lock(&update, libc::LOCK_EX | libc::LOCK_NB).unwrap();
    assert!(owned_lock(&update, libc::LOCK_SH | libc::LOCK_NB).is_err());
    drop(handoff);
    assert!(owned_lock(&update, libc::LOCK_SH | libc::LOCK_NB).is_ok());
}

#[cfg(any(feature = "host", feature = "ui"))]
#[test]
fn browser_credentials_are_excluded_even_with_explicit_trace_targets() {
    use tracing_subscriber::{Layer, layer::SubscriberExt};
    struct Observe(std::sync::Arc<std::sync::atomic::AtomicUsize>);
    impl<S: tracing::Subscriber> Layer<S> for Observe {
        fn on_event(&self, _: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
    let seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let subscriber = tracing_subscriber::registry()
        .with(tracing_subscriber::EnvFilter::new(
            "trace,net::cookie=trace,net::http_loader=trace",
        ))
        .with(tracing_subscriber::filter::filter_fn(|metadata| {
            !sensitive_browser_diagnostic(metadata.target(), metadata.level())
        }))
        .with(Observe(seen.clone()));
    crate::test_tracing::with_thread_subscriber(subscriber, || {
        tracing::debug!(target: "net::cookie", "fixture bearer cookie must be filtered");
        // Upstream network crates can emit complete Cookie headers at INFO.
        tracing::info!(target: "net::cookie_storage", " === COOKIES SENT: session=fixture-bearer");
        tracing::debug!(target: "net::http_loader", "fixture cookie headers must be filtered");
        tracing::trace!(target: "zbus::message", "fixture secret-store reply must be filtered");
        // Dependencies using `log` have different callsites from native
        // tracing events. Exercise the production bridge too.
        for level in [
            tracing_log::log::Level::Info,
            tracing_log::log::Level::Debug,
        ] {
            tracing_log::format_trace(
                &tracing_log::log::Record::builder()
                    .target("net::cookie_storage")
                    .level(level)
                    .args(format_args!("session=fixture-bearer"))
                    .build(),
            )
            .unwrap();
        }
        tracing::warn!(target: "net::http_loader", "ordinary connection failure");
        tracing::debug!(target: "cagents::browser", "ordinary app diagnostic");
        for (target, level) in [
            ("net::http_loader", tracing_log::log::Level::Warn),
            ("cagents::browser", tracing_log::log::Level::Info),
        ] {
            tracing_log::format_trace(
                &tracing_log::log::Record::builder()
                    .target(target)
                    .level(level)
                    .args(format_args!("ordinary diagnostic"))
                    .build(),
            )
            .unwrap();
        }
    });
    assert_eq!(seen.load(Ordering::Relaxed), 4);
}

#[test]
fn scoped_locks_release_inherited_descriptions_on_early_error() {
    let runtime = tempdir().unwrap();
    let path = runtime.path().join("early-error.lock");
    let mut inherited = None;
    let mut acquire_then_fail = || -> io::Result<()> {
        let lock = owned_lock(&path, libc::LOCK_SH | libc::LOCK_NB)?;
        inherited = Some(lock.try_clone()?);
        Err(io::Error::other("a later acquisition failed"))
    };
    assert!(acquire_then_fail().is_err());
    // The duplicated description models a child between fork and exec.
    // It remains open, but must no longer hold the abandoned shared lock.
    assert!(inherited.is_some());
    assert!(owned_lock(&path, libc::LOCK_EX | libc::LOCK_NB).is_ok());
}

#[test]
fn a_device_window_that_cannot_reopen_does_not_take_the_update_back() {
    let device = "build-host";
    let slots = ["primary", "second"].map(|slot| crate::device::scoped_window_slot(device, slot));
    let launched = WindowRestoreOutcomes {
        by_slot: BTreeMap::from([
            (
                slots[0].clone(),
                classify_window_launch_error(
                    io::Error::other("device runs an older cagents"),
                    Some(device.into()),
                ),
            ),
            (
                slots[1].clone(),
                classify_window_launch_error(
                    io::Error::other("device could not be reached"),
                    Some(device.into()),
                ),
            ),
        ]),
        ..Default::default()
    };
    let verified = WindowRestoreOutcomes {
        by_slot: slots
            .iter()
            .map(|slot| {
                (
                    slot.clone(),
                    Ok(RestoredWindow::Reconnecting {
                        device: device.into(),
                        note: None,
                    }),
                )
            })
            .collect(),
        ..Default::default()
    };
    assert_eq!(
        verified_window_restore_notes(&slots, Ok(launched), Ok(verified)).unwrap(),
        Some(format!(
            "window 1 on {device}: Device runs an older cagents; window 2 on {device}: Device could not be reached"
        ))
    );
}

#[cfg(target_os = "linux")]
#[test]
fn cutover_replays_the_reason_from_an_already_open_device_reconnect_screen() {
    let slot = "device-primary";
    let device = "build-host";
    let command = b"cagents-ui\0--device-reconnect\0{\"device\":\"build-host\",\"slot\":\"device-primary\",\"reason\":\"device refused\\nprotocol 42\"}\0";
    let note = parse_device_reconnect_reason(command, slot, device).unwrap();
    assert!(parse_device_reconnect_reason(command, "other", device).is_none());
    assert!(parse_device_reconnect_reason(command, slot, "other").is_none());
    assert!(parse_device_reconnect_reason(&command[..command.len() - 1], slot, device).is_none());

    let slots = ["primary".to_owned(), slot.to_owned()];
    let verified = WindowRestoreOutcomes {
        by_slot: BTreeMap::from([
            ("primary".into(), Ok(RestoredWindow::Ready(None))),
            (
                slot.into(),
                Ok(RestoredWindow::Reconnecting {
                    device: device.into(),
                    note: Some(note),
                }),
            ),
        ]),
        ..WindowRestoreOutcomes::default()
    };
    assert_eq!(
        verified_window_restore_notes(&slots, Ok(WindowRestoreOutcomes::default()), Ok(verified))
            .unwrap()
            .as_deref(),
        Some("the window on build-host: Device refused protocol 42")
    );
}

#[test]
fn cutover_keeps_launch_warnings_when_the_same_windows_fail_verification() {
    let slots = ["primary", "device-primary"].map(str::to_owned);
    let launched = WindowRestoreOutcomes {
        by_slot: BTreeMap::from([
            (
                slots[0].clone(),
                Ok(RestoredWindow::Ready(Some(
                    "one pane needs attention".into(),
                ))),
            ),
            (
                slots[1].clone(),
                Ok(RestoredWindow::Reconnecting {
                    device: "build-host".into(),
                    note: Some("device refused startup".into()),
                }),
            ),
        ]),
        ..Default::default()
    };
    let verified = WindowRestoreOutcomes {
        by_slot: slots
            .iter()
            .map(|slot| {
                (
                    slot.clone(),
                    Err(io::Error::other("the window lost its lease")),
                )
            })
            .collect(),
        ..Default::default()
    };
    let error = verified_window_restore_notes(&slots, Ok(launched), Ok(verified))
        .unwrap_err()
        .to_string();
    assert!(error.contains("primary: The window lost its lease"));
    assert!(error.contains("one pane needs attention"));
    assert!(error.contains("device-primary: The window lost its lease"));
    assert!(error.contains("device refused startup"));
}

#[test]
fn cutover_keeps_launch_warnings_when_global_verification_fails() {
    let slots = ["second", "device-primary", "first"].map(str::to_owned);
    let launched = WindowRestoreOutcomes {
        by_slot: BTreeMap::from([
            (
                "second".into(),
                Ok(RestoredWindow::Ready(Some(
                    "one pane needs attention".into(),
                ))),
            ),
            (
                "device-primary".into(),
                Ok(RestoredWindow::Reconnecting {
                    device: "build-host".into(),
                    note: Some("device refused startup".into()),
                }),
            ),
            ("first".into(), Err(io::Error::other("no display"))),
        ]),
        ..WindowRestoreOutcomes::default()
    };
    let error = verified_window_restore_notes(
        &slots,
        Ok(launched),
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "update verification unavailable",
        )),
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(
        error.to_string(),
        "update verification unavailable\nfirst: No display\nsecond: One pane needs attention; the window on build-host: Device refused startup"
    );
}

#[test]
fn device_window_relaunch_retains_target_and_missing_identity_fails_closed() {
    let runtime = tempdir().unwrap();
    let device = crate::device::Device {
        name: "build-host".into(),
        host: "build-host".into(),
        executable: "cagents".into(),
    };
    let slot = crate::device::scoped_window_slot("build-host", "primary");
    assert!(window_device_identity(runtime.path(), &slot, std::slice::from_ref(&device)).is_err());
    fs::write(
        runtime
            .path()
            .join(format!("{ACTIVATION_SOCKET_FILE}.{slot}.device")),
        "build-host",
    )
    .unwrap();
    assert_eq!(
        window_device_identity(runtime.path(), &slot, std::slice::from_ref(&device)).unwrap(),
        Some("build-host".into())
    );
    assert!(window_device_identity(runtime.path(), &slot, &[]).is_err());
    assert_eq!(
        window_device_identity(runtime.path(), "build-host-primary", &[device]).unwrap(),
        None
    );
}

#[test]
fn a_running_window_tells_which_device_it_shows() {
    let runtime = tempdir().unwrap();
    let lease = |slot: &str| runtime.path().join(slot_lock_name(slot));
    let slot = crate::device::scoped_window_slot("build-host", "primary");
    assert_eq!(device_shown_by(&lease("primary")), None);
    assert_eq!(
        device_shown_by(&lease(&slot)).as_deref(),
        Some("another computer"),
        "a name that can't be read doesn't make it a window of this computer"
    );
    owned_lock(
        &runtime.path().join(device_identity_file_name(&slot)),
        libc::LOCK_EX,
    )
    .unwrap()
    .file_mut()
    .write_all(b"build-host")
    .unwrap();
    assert_eq!(
        device_shown_by(&lease(&slot)).as_deref(),
        Some("build-host")
    );
}

#[test]
fn saved_window_enumeration_retains_inactive_stores_and_refuses_excess() {
    let root = tempdir().unwrap();
    let primary = root.path().join("sessions.sqlite3");
    let old = root.path().join("windows/september-copy/sessions.sqlite3");
    fs::create_dir_all(old.parent().unwrap()).unwrap();
    fs::write(&old, "original legacy store bytes").unwrap();
    let mut expected = vec![primary.clone(), old.clone()];
    expected.sort();
    assert_eq!(
        window_database_paths_at(primary.clone(), true).unwrap(),
        expected
    );
    assert_eq!(fs::read(&old).unwrap(), b"original legacy store bytes");
    for index in 0..1023 {
        let path = root
            .path()
            .join(format!("windows/old-{index}/sessions.sqlite3"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, []).unwrap();
    }
    assert!(
        window_database_paths_at(primary, true)
            .unwrap_err()
            .to_string()
            .contains("bounded store limit")
    );
    assert_eq!(fs::read(&old).unwrap(), b"original legacy store bytes");
}

#[test]
fn window_leases_allow_multiple_slots_and_reuse_only_closed_slots() {
    let runtime = tempdir().unwrap();
    let (primary, name) = WindowLease::acquire_in(runtime.path(), false, None).unwrap();
    assert_eq!(name, PRIMARY_WINDOW);
    let (second, name) = WindowLease::acquire_in(runtime.path(), true, None).unwrap();
    assert_eq!(name, "window-2");
    assert!(WindowLease::acquire_in(runtime.path(), false, Some("window-2")).is_err());
    let (third, name) = WindowLease::acquire_in(runtime.path(), true, None).unwrap();
    assert_eq!(name, "window-3");
    assert!(ApplicationLease::acquire_in(runtime.path()).is_err());
    // Duplicate descriptions model a child between fork and exec.
    let _inherited_slot = second._slot.try_clone().unwrap();
    let _inherited_legacy_fence = second._legacy_fence.try_clone().unwrap();
    drop(second);
    let (reopened, name) = WindowLease::acquire_in(runtime.path(), true, None).unwrap();
    assert_eq!(name, "window-2");
    drop(primary);
    drop(third);
    drop(reopened);
    assert!(ApplicationLease::acquire_in(runtime.path()).is_ok());
}

#[test]
fn update_launch_fence_blocks_new_windows_and_retains_old_version_fence() {
    let runtime = tempdir().unwrap();
    let lock = owned_lock(
        &runtime
            .path()
            .join(format!("{APPLICATION_LOCK_FILE}.update")),
        libc::LOCK_EX | libc::LOCK_NB,
    )
    .unwrap();
    let legacy = owned_lock(&runtime.path().join(APPLICATION_LOCK_FILE), libc::LOCK_SH).unwrap();
    let _inherited_update_fence = lock.try_clone().unwrap();
    let _inherited_legacy_fence = legacy.try_clone().unwrap();
    let guard = UiUpdateGuard {
        lock: Some(lock),
        runtime: runtime.path().into(),
        _legacy_fence: legacy,
        prepared: Vec::new(),
        closed: Vec::new(),
        close: CloseEvidence::default(),
        fallback_executable: None,
        restore_policy: WindowRestorePolicy::Ordinary,
    };
    assert!(WindowLease::acquire_in(runtime.path(), true, None).is_err());
    drop(guard);
    let older = ApplicationLease::acquire_in(runtime.path()).unwrap();
    assert!(WindowLease::acquire_in(runtime.path(), true, None).is_err());
    drop(older);
    assert!(WindowLease::acquire_in(runtime.path(), true, None).is_ok());
}

/// Two running windows, of which the second refuses to be prepared for an
/// update each time. Each ends with the requests it was sent, up to its
/// release.
pub(crate) fn two_windows_one_refusing(
    runtime: &Path,
    reason: &'static str,
) -> Vec<std::thread::JoinHandle<Vec<String>>> {
    [(PRIMARY_WINDOW, false), ("window-2", true)]
        .into_iter()
        .map(|(slot, veto)| {
            let lease = owned_lock(&runtime.join(slot_lock_name(slot)), libc::LOCK_EX).unwrap();
            let listener = crate::descriptor::bind(runtime.join(slot_socket_name(slot))).unwrap();
            std::thread::spawn(move || {
                let _lease = lease;
                let mut actions = Vec::<String>::new();
                while actions
                    .last()
                    .is_none_or(|action| action != "update-cancel")
                {
                    let (stream, _) = crate::descriptor::accept(&listener).unwrap();
                    let action = read_capped_line(&stream).unwrap();
                    if veto && action == "update-prepare" {
                        writeln!(&stream, "error: {reason}").unwrap();
                    } else {
                        writeln!(&stream, "ok").unwrap();
                    }
                    actions.push(action);
                }
                actions
            })
        })
        .collect()
}

#[test]
fn one_window_veto_cancels_every_prepared_window_before_any_close() {
    let runtime = tempdir().unwrap();
    let lock = owned_lock(
        &runtime
            .path()
            .join(format!("{APPLICATION_LOCK_FILE}.update")),
        libc::LOCK_EX | libc::LOCK_NB,
    )
    .unwrap();
    let legacy = owned_lock(&runtime.path().join(APPLICATION_LOCK_FILE), libc::LOCK_SH).unwrap();
    let workers = two_windows_one_refusing(runtime.path(), "unsaved editor");
    let mut guard = UiUpdateGuard {
        lock: Some(lock),
        _legacy_fence: legacy,
        runtime: runtime.path().into(),
        prepared: Vec::new(),
        closed: Vec::new(),
        close: CloseEvidence::default(),
        fallback_executable: None,
        restore_policy: WindowRestorePolicy::Ordinary,
    };
    assert!(
        guard
            .prepare_and_close_windows(Duration::from_secs(5))
            .unwrap_err()
            .to_string()
            .contains("unsaved editor")
    );
    drop(guard);
    for worker in workers {
        assert_eq!(worker.join().unwrap(), ["update-prepare", "update-cancel"]);
    }
}

#[test]
fn a_window_that_isnt_ready_is_asked_again_and_one_that_closes_is_left_out() {
    let runtime = tempdir().unwrap();
    let lock = owned_lock(
        &runtime
            .path()
            .join(format!("{APPLICATION_LOCK_FILE}.update")),
        libc::LOCK_EX | libc::LOCK_NB,
    )
    .unwrap();
    let legacy = owned_lock(&runtime.path().join(APPLICATION_LOCK_FILE), libc::LOCK_SH).unwrap();
    let mut workers = Vec::new();
    for (slot, answers) in [
        (PRIMARY_WINDOW, vec!["error: Close the dialog.", "ok", "ok"]),
        ("window-2", vec!["error: Close the dialog."]),
    ] {
        let lease = owned_lock(&runtime.path().join(slot_lock_name(slot)), libc::LOCK_EX).unwrap();
        let listener =
            crate::descriptor::bind(runtime.path().join(slot_socket_name(slot))).unwrap();
        workers.push(std::thread::spawn(move || {
            let mut actions = Vec::new();
            for answer in answers {
                let (stream, _) = crate::descriptor::accept(&listener).unwrap();
                actions.push(read_capped_line(&stream).unwrap());
                writeln!(&stream, "{answer}").unwrap();
            }
            drop(listener);
            drop(lease);
            actions
        }));
    }
    let mut guard = UiUpdateGuard {
        lock: Some(lock),
        _legacy_fence: legacy,
        runtime: runtime.path().into(),
        prepared: Vec::new(),
        closed: Vec::new(),
        close: CloseEvidence::default(),
        fallback_executable: None,
        restore_policy: WindowRestorePolicy::Ordinary,
    };
    let mut reasons = Vec::new();
    let slots = guard
        .prepare_windows_waiting(Duration::from_secs(10), |reason| {
            reasons.push(reason.to_owned());
            Ok::<_, io::Error>(())
        })
        .unwrap();
    assert_eq!(slots, [PRIMARY_WINDOW]);
    assert_eq!(reasons, ["Close the dialog."; 2]);
    drop(guard);
    let asked = workers
        .into_iter()
        .map(|worker| worker.join().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        asked[0],
        ["update-prepare", "update-prepare", "update-cancel"]
    );
    assert_eq!(asked[1], ["update-prepare"]);
}

/// Asked again close to the deadline, a window may have no time left to
/// answer. What it said before is still why the update can't go on; an answer
/// that went wrong in another way isn't.
#[test]
fn a_window_that_runs_out_of_time_after_refusing_still_says_why() {
    for hangs_up in [false, true] {
        let runtime = tempdir().unwrap();
        let path = runtime.path();
        let lease = owned_lock(&path.join(slot_lock_name(PRIMARY_WINDOW)), libc::LOCK_EX).unwrap();
        let listener =
            crate::descriptor::bind(path.join(slot_socket_name(PRIMARY_WINDOW))).unwrap();
        let window = std::thread::spawn(move || {
            let _lease = lease;
            let mut refused = false;
            let mut unanswered = Vec::new();
            loop {
                let (stream, _) = crate::descriptor::accept(&listener).unwrap();
                if read_capped_line(&stream).unwrap() == "update-cancel" {
                    writeln!(&stream, "ok").unwrap();
                    break;
                }
                if !refused {
                    writeln!(&stream, "error: Close the dialog.").unwrap();
                    refused = true;
                } else if !hangs_up {
                    unanswered.push(stream);
                }
            }
        });
        let mut guard = guard_in(path);
        let error = guard
            .prepare_windows_waiting(Duration::from_secs(2), |_| Ok::<_, io::Error>(()))
            .unwrap_err();
        let refusal = error
            .get_ref()
            .and_then(|error| error.downcast_ref::<WindowRefusal>())
            .map(|refusal| refusal.reason.as_str());
        assert_eq!(
            refusal,
            (!hangs_up).then_some("Close the dialog."),
            "{error}"
        );
        drop(guard);
        window.join().unwrap();
    }
}

/// The windows before it can use up nearly all of the wait.
#[test]
fn a_window_first_asked_near_the_deadline_has_time_to_answer() {
    let runtime = tempdir().unwrap();
    let path = runtime.path();
    let windows = [(PRIMARY_WINDOW, 150), ("window-2", 250)].map(|(slot, saves_for)| {
        let lease = owned_lock(&path.join(slot_lock_name(slot)), libc::LOCK_EX).unwrap();
        let listener = crate::descriptor::bind(path.join(slot_socket_name(slot))).unwrap();
        std::thread::spawn(move || {
            let _lease = lease;
            for (action, takes) in [("update-prepare", saves_for), ("update-cancel", 0)] {
                let (stream, _) = crate::descriptor::accept(&listener).unwrap();
                assert_eq!(read_capped_line(&stream).unwrap(), action);
                std::thread::sleep(Duration::from_millis(takes));
                writeln!(&stream, "ok").unwrap();
            }
        })
    });
    let mut guard = guard_in(path);
    let slots = guard
        .prepare_windows_waiting(Duration::from_millis(200), |_| Ok::<_, io::Error>(()))
        .unwrap();
    assert_eq!(slots, [PRIMARY_WINDOW, "window-2"]);
    drop(guard);
    for window in windows {
        window.join().unwrap();
    }
}

/// A window takes its slot some time before it can be asked anything.
#[test]
fn a_window_that_is_just_opening_is_asked_once_it_listens() {
    let runtime = tempdir().unwrap();
    let path = runtime.path();
    let lease = owned_lock(&path.join(slot_lock_name(PRIMARY_WINDOW)), libc::LOCK_EX).unwrap();
    let socket = path.join(slot_socket_name(PRIMARY_WINDOW));
    let window = std::thread::spawn(move || {
        let _lease = lease;
        std::thread::sleep(Duration::from_millis(100));
        let listener = crate::descriptor::bind(socket).unwrap();
        for action in ["update-prepare", "update-cancel"] {
            let (stream, _) = crate::descriptor::accept(&listener).unwrap();
            assert_eq!(read_capped_line(&stream).unwrap(), action);
            writeln!(&stream, "ok").unwrap();
        }
    });
    let mut guard = guard_in(path);
    let slots = guard
        .prepare_windows_waiting(Duration::from_secs(10), |_| Ok::<_, io::Error>(()))
        .unwrap();
    assert_eq!(slots, [PRIMARY_WINDOW]);
    drop(guard);
    window.join().unwrap();
}

#[test]
fn source_inspection_veto_cancels_all_prepared_windows_before_commit() {
    let runtime = tempdir().unwrap();
    let lock = owned_lock(
        &runtime
            .path()
            .join(format!("{APPLICATION_LOCK_FILE}.update")),
        libc::LOCK_EX | libc::LOCK_NB,
    )
    .unwrap();
    let legacy = owned_lock(&runtime.path().join(APPLICATION_LOCK_FILE), libc::LOCK_SH).unwrap();
    let mut workers = Vec::new();
    for slot in [PRIMARY_WINDOW, "window-2"] {
        let lease = owned_lock(&runtime.path().join(slot_lock_name(slot)), libc::LOCK_EX).unwrap();
        let listener =
            crate::descriptor::bind(runtime.path().join(slot_socket_name(slot))).unwrap();
        listener.set_nonblocking(true).unwrap();
        let (finished, completion) = std::sync::mpsc::sync_channel(1);
        let worker = std::thread::spawn(move || {
            let _lease = lease;
            let mut actions = Vec::new();
            for _ in 0..2 {
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                let stream = loop {
                    match crate::descriptor::accept(&listener) {
                        Ok((stream, _)) => break stream,
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            assert!(
                                std::time::Instant::now() < deadline,
                                "window request was not received"
                            );
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => panic!("window accept: {error}"),
                    }
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(1)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(1)))
                    .unwrap();
                actions.push(read_capped_line(&stream).unwrap());
                writeln!(&stream, "ok").unwrap();
            }
            finished.send(actions).unwrap();
        });
        workers.push((worker, completion));
    }
    let mut guard = UiUpdateGuard {
        lock: Some(lock),
        _legacy_fence: legacy,
        runtime: runtime.path().into(),
        prepared: vec![],
        closed: vec![],
        close: CloseEvidence::default(),
        fallback_executable: None,
        restore_policy: WindowRestorePolicy::Ordinary,
    };
    let error = guard
        .prepare_and_close_windows_with_preflight(Duration::from_secs(5), |guard| {
            assert_eq!(guard.prepared.len(), 2);
            assert!(guard.closed.is_empty());
            Err(io::Error::other("saved native pane has no exact migration"))
        })
        .unwrap_err();
    assert!(error.to_string().contains("saved native pane"));
    assert!(guard.closed.is_empty());
    drop(guard);
    for (worker, completion) in workers {
        assert_eq!(
            completion.recv_timeout(Duration::from_secs(6)).unwrap(),
            ["update-prepare", "update-cancel"]
        );
        worker.join().unwrap();
    }
}

#[test]
fn relaunch_closed_windows_cancels_open_prepared_windows_and_preserves_their_leases() {
    let runtime = tempdir().unwrap();
    let lock = owned_lock(
        &runtime
            .path()
            .join(format!("{APPLICATION_LOCK_FILE}.update")),
        libc::LOCK_EX | libc::LOCK_NB,
    )
    .unwrap();
    let legacy = owned_lock(&runtime.path().join(APPLICATION_LOCK_FILE), libc::LOCK_SH).unwrap();
    let mut leases = Vec::new();
    let mut workers = Vec::new();
    for slot in [PRIMARY_WINDOW, "window-2"] {
        leases.push(owned_lock(&runtime.path().join(slot_lock_name(slot)), libc::LOCK_EX).unwrap());
        let listener =
            crate::descriptor::bind(runtime.path().join(slot_socket_name(slot))).unwrap();
        listener.set_nonblocking(true).unwrap();
        workers.push(std::thread::spawn(move || {
            let mut actions = Vec::new();
            for _ in 0..2 {
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                let stream = loop {
                    match crate::descriptor::accept(&listener) {
                        Ok((stream, _)) => break stream,
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            assert!(
                                std::time::Instant::now() < deadline,
                                "prepared window was not cancelled"
                            );
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => panic!("window accept: {error}"),
                    }
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(1)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(1)))
                    .unwrap();
                actions.push(read_capped_line(&stream).unwrap());
                writeln!(&stream, "ok").unwrap();
            }
            actions
        }));
    }
    let mut guard = UiUpdateGuard {
        lock: Some(lock),
        runtime: runtime.path().into(),
        _legacy_fence: legacy,
        prepared: Vec::new(),
        closed: Vec::new(),
        close: CloseEvidence::default(),
        fallback_executable: None,
        restore_policy: WindowRestorePolicy::Ordinary,
    };
    let slots = guard.prepare_windows(Duration::from_secs(5)).unwrap();
    assert_eq!(slots.len(), 2);
    // A cancelled stop prompt and a failure before commit both arrive here:
    // the original windows are still running and must simply unfreeze.
    guard
        .relaunch_closed_windows(&runtime.path().join("must-not-launch"))
        .unwrap();
    for worker in workers {
        assert_eq!(worker.join().unwrap(), ["update-prepare", "update-cancel"]);
    }
    assert_eq!(running_window_slots(runtime.path()).unwrap(), slots);
    for slot in &slots {
        assert!(
            owned_lock(
                &runtime.path().join(slot_lock_name(slot)),
                libc::LOCK_EX | libc::LOCK_NB,
            )
            .is_err(),
            "the original window lost its lease"
        );
    }
    assert!(
        owned_lock(
            &runtime
                .path()
                .join(format!("{APPLICATION_LOCK_FILE}.update")),
            libc::LOCK_EX | libc::LOCK_NB,
        )
        .is_ok(),
        "the cancelled update retained the launch fence"
    );
    drop(leases);
}

#[test]
fn one_process_lease_guards_the_shared_session_store() {
    let runtime = tempdir().unwrap();
    let first = ApplicationLease::acquire_in(runtime.path()).unwrap();

    assert!(matches!(
        ApplicationLease::acquire_in(runtime.path()),
        Err(ApplicationLeaseError::AlreadyRunning)
    ));

    drop(first);
    ApplicationLease::acquire_in(runtime.path()).unwrap();
}

#[test]
fn application_lease_rejects_a_symlinked_lock() {
    let runtime = tempdir().unwrap();
    let target = runtime.path().join("target");
    File::create(&target).unwrap();
    symlink(&target, runtime.path().join(APPLICATION_LOCK_FILE)).unwrap();

    assert!(ApplicationLease::acquire_in(runtime.path()).is_err());
}

#[cfg(target_os = "linux")]
#[test]
fn legacy_ui_detection_ignores_unrelated_process_names() {
    let proc_root = tempdir().unwrap();
    let running = || legacy_ui_process_running(proc_root.path(), Duration::ZERO);
    let legacy = proc_root.path().join("4294967294");
    fs::create_dir(&legacy).unwrap();
    fs::write(legacy.join("comm"), "unrelated\n").unwrap();
    assert!(!running().unwrap());

    fs::write(legacy.join("comm"), "cagents-ui\n").unwrap();
    fs::write(
        legacy.join("cmdline"),
        "/old/cagents-ui\0--window\0primary\0",
    )
    .unwrap();
    let mut fields = ["0"; 18];
    fields[0] = "S";
    fields[1] = "1";
    fields[17] = "1";
    let stat = |fields: &[&str]| format!("4294967294 (cagents-ui) {}", fields.join(" "));
    fs::write(legacy.join("stat"), stat(&fields)).unwrap();
    assert!(running().unwrap());
    fs::write(legacy.join("comm"), "cagents-ui").unwrap();
    assert!(running().unwrap());
    for state in ["Z", "X"] {
        fields[0] = state;
        fs::write(legacy.join("stat"), stat(&fields)).unwrap();
        assert!(!running().unwrap());
    }
    fields[17] = "2";
    fs::write(legacy.join("stat"), stat(&fields)).unwrap();
    assert!(running().unwrap());
    for mode in HELPER_MODES {
        fs::write(
            legacy.join("cmdline"),
            format!("/old/cagents-ui\0{mode}\0payload\0"),
        )
        .unwrap();
        assert!(!running().unwrap());
    }
    fs::write(
        legacy.join("cmdline"),
        "/old/cagents-ui\0--window\0primary\0",
    )
    .unwrap();
    assert!(running().unwrap());
    // A helper flag is only a mode in first position.
    fs::write(
        legacy.join("cmdline"),
        "/old/cagents-ui\0--window\0--startup-update\0",
    )
    .unwrap();
    assert!(running().unwrap());
    // Arguments that cannot be read are not evidence of a helper.
    fs::remove_file(legacy.join("cmdline")).unwrap();
    fs::create_dir(legacy.join("cmdline")).unwrap();
    assert!(running().unwrap());
    fs::remove_dir(legacy.join("cmdline")).unwrap();
    // A process that exited after its name was read is gone.
    assert!(!running().unwrap());
    fs::write(legacy.join("stat"), "malformed").unwrap();
    assert!(running().is_err());
    fs::remove_file(legacy.join("stat")).unwrap();
    assert!(!running().unwrap());
}

/// Windows an update reopens together scan for legacy UIs while others of them
/// have not reached `main` yet, where a process takes its current name.
#[cfg(target_os = "linux")]
#[test]
fn a_window_still_being_started_is_not_a_legacy_ui() {
    let proc_root = tempdir().unwrap();
    let mut names = Vec::new();
    for (pid, window) in [("4294967293", "primary"), ("4294967294", "window-2")] {
        let peer = proc_root.path().join(pid);
        fs::create_dir(&peer).unwrap();
        fs::write(peer.join("comm"), "cagents-ui\n").unwrap();
        fs::write(
            peer.join("cmdline"),
            format!("/bin/cagents-ui\0--window\0{window}\0"),
        )
        .unwrap();
        fs::write(
            peer.join("stat"),
            format!("{pid} (cagents-ui) S{}", " 1".repeat(17)),
        )
        .unwrap();
        names.push(peer.join("comm"));
    }
    let short = Duration::from_millis(20);
    // One that keeps the old name is a legacy UI once the wait is over.
    assert!(legacy_ui_process_running(proc_root.path(), short).unwrap());

    let naming = std::thread::spawn(move || {
        for name in names {
            std::thread::sleep(short);
            fs::write(name, "cagents-ui-v2\n").unwrap();
        }
    });
    assert!(!legacy_ui_process_running(proc_root.path(), Duration::from_secs(30)).unwrap());
    naming.join().unwrap();
}

#[test]
fn relaunch_failure_reads_once_per_reason_without_the_handshake_prefix() {
    let same = format!("{UI_LAUNCH_RECOVERY_INCOMPLETE_PREFIX}the service stopped");
    assert_eq!(
        relaunch_failure(2, &[("primary", same.clone()), ("window-2", same.clone())]),
        "The service stopped"
    );
    // Windows that opened are not reported as stopped.
    assert_eq!(
        relaunch_failure(3, &[("window-2", same.clone()), ("window-3", same.clone())]),
        "window-2, window-3: The service stopped"
    );
    assert_eq!(
        relaunch_failure(
            2,
            &[("primary", same), ("window-2", "no display".to_owned())]
        ),
        "primary: The service stopped; window-2: No display"
    );
}

#[test]
fn installed_peer_ui_requires_the_shared_lease_marker() {
    let peer = tempdir().unwrap();
    assert!(!peer_ui_predates_lease(peer.path()));

    File::create(peer.path().join("cagents-ui")).unwrap();
    assert!(peer_ui_predates_lease(peer.path()));

    File::create(peer.path().join(LEASE_MARKER_FILE)).unwrap();
    assert!(!peer_ui_predates_lease(peer.path()));
}

#[cfg(any(debug_assertions, feature = "development"))]
#[test]
fn debug_and_explicit_development_builds_use_development_namespaces() {
    assert_eq!(
        (
            NAME,
            APPLICATION_ID,
            APPLICATION_NAME,
            STORAGE_NAME,
            RUNTIME_SUBDIRECTORY,
            APPLICATION_LOCK_FILE,
            ACTIVATION_SOCKET_FILE,
        ),
        (
            "development",
            "dev.cagents.Cagents.Development",
            "cagents (Development)",
            "cagents-development",
            "cagents-development",
            "cagents-development-ui.lock",
            "cagents-development-ui.activate",
        )
    );
}

#[test]
fn private_editor_companion_uses_only_fixed_owned_desktop_context() {
    let root = tempfile::tempdir().unwrap();
    let daemon = root.path().join("cagentsd");
    assert_eq!(
        notification_daemon_application(&daemon, false).unwrap(),
        crate::notifications::Application::Cagents
    );
    assert!(notification_daemon_application(&daemon, true).is_err());
    let editor = root.path().join("ceditor");
    fs::write(&editor, "fixture executable").unwrap();
    fs::set_permissions(&editor, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        notification_daemon_application(&daemon, true).unwrap(),
        crate::notifications::Application::Ceditor
    );
    let ui = root.path().join("cagents-ui");
    fs::write(&ui, "fixture executable").unwrap();
    fs::set_permissions(&ui, fs::Permissions::from_mode(0o777)).unwrap();
    assert_eq!(
        notification_daemon_application(&daemon, true).unwrap(),
        crate::notifications::Application::Ceditor
    );
    fs::set_permissions(&ui, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        notification_daemon_application(&daemon, false).unwrap(),
        crate::notifications::Application::Cagents
    );
    let expected = if cfg!(feature = "development") {
        crate::notifications::Application::Ceditor
    } else {
        crate::notifications::Application::Cagents
    };
    assert_eq!(
        notification_daemon_application(&daemon, true).unwrap(),
        expected
    );
    let marker = root.path().join(CEDITOR_COMPANIONS_MARKER);
    fs::write(&marker, CEDITOR_COMPANIONS_CONTENT).unwrap();
    fs::set_permissions(&marker, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(
        notification_daemon_application(&daemon, false).unwrap(),
        crate::notifications::Application::Ceditor
    );
    fs::set_permissions(&marker, fs::Permissions::from_mode(0o666)).unwrap();
    assert!(notification_daemon_application(&daemon, false).is_err());
    fs::set_permissions(&marker, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&marker, "unrecognized context").unwrap();
    assert!(notification_daemon_application(&daemon, false).is_err());
}

#[test]
fn only_the_current_managed_editor_can_start_its_daemon() {
    let root = tempfile::tempdir().unwrap();
    let prefix = root.path();
    fs::write(
        prefix.join(".cagents-install-root"),
        "cagents install root\n",
    )
    .unwrap();
    let old = prefix.join("versions/old/bin");
    let new = prefix.join("versions/new/bin");
    let private = prefix.join("lib/ceditor/releases/build.123/bin");
    for bin in [&old, &new, &private] {
        fs::create_dir_all(bin).unwrap();
        for binary in ["ceditor", "cagents", "cagentsd"] {
            fs::write(bin.join(binary), "fixture executable").unwrap();
        }
    }
    for bin in [&old, &new] {
        fs::write(bin.join("cagents-ui"), "fixture executable").unwrap();
    }
    let current = prefix.join("current");
    symlink("versions/old", &current).unwrap();
    assert!(validate_editor_daemon_version(&old.join("ceditor")).is_ok());
    fs::remove_file(&current).unwrap();
    symlink("versions/new", &current).unwrap();

    assert!(validate_editor_daemon_version(&new.join("ceditor")).is_ok());
    assert!(validate_editor_daemon_version(&private.join("ceditor")).is_ok());
    for binary in ["ceditor", "cagentsd"] {
        let error = validate_editor_daemon_version(&old.join(binary)).unwrap_err();
        assert!(error.to_string().contains("Reopen Ceditor"));
    }
}

#[test]
fn notification_launch_resolves_private_siblings_then_safe_installed_shells() {
    let temporary = tempfile::tempdir().unwrap();
    // Resolution answers canonical paths, which differ from the temporary
    // one where that path crosses a link, as on Darwin.
    let root = fs::canonicalize(temporary.path()).unwrap();
    let sibling = root.join("private/ceditor");
    let daemon = sibling.with_file_name("cagentsd");
    let installed = root.join("bin/ceditor");
    fs::create_dir_all(sibling.parent().unwrap()).unwrap();
    fs::create_dir_all(installed.parent().unwrap()).unwrap();
    fs::write(&installed, "installed").unwrap();
    fs::set_permissions(&installed, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        resolve_notification_launch(Product::Editor, &daemon, [installed.clone()]).unwrap(),
        installed
    );
    fs::write(&sibling, "matched").unwrap();
    fs::set_permissions(&sibling, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        resolve_notification_launch(Product::Editor, &daemon, [installed.clone()]).unwrap(),
        sibling
    );
    fs::set_permissions(&sibling, fs::Permissions::from_mode(0o777)).unwrap();
    fs::set_permissions(&installed, fs::Permissions::from_mode(0o666)).unwrap();
    assert!(
        resolve_notification_launch(
            Product::Editor,
            &daemon,
            [installed, PathBuf::from("ceditor")],
        )
        .is_err()
    );
}

#[test]
fn notification_launch_uses_managed_editor_launcher_instead_of_daemon_sibling() {
    let root = tempfile::tempdir().unwrap();
    let prefix = root.path();
    fs::write(
        prefix.join(".cagents-install-root"),
        "cagents install root\n",
    )
    .unwrap();
    let bin = prefix.join("versions/older/bin");
    fs::create_dir_all(&bin).unwrap();
    let launcher = prefix.join(".ceditor-launcher");
    let daemon = bin.join("cagentsd");
    let installed = prefix.join("ceditor-from-path");
    for executable in ["cagents", "cagents-ui", "ceditor", "cagentsd"] {
        fs::write(bin.join(executable), "fixture executable").unwrap();
    }
    for path in [bin.join("ceditor"), launcher.clone(), installed.clone()] {
        fs::write(&path, "fixture executable").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    assert_eq!(
        resolve_notification_launch(Product::Editor, &daemon, [installed.clone()]).unwrap(),
        launcher
    );
    fs::remove_file(&launcher).unwrap();
    assert_eq!(
        resolve_notification_launch(Product::Editor, &daemon, [installed.clone()]).unwrap(),
        installed
    );
}

#[cfg(feature = "ui")]
#[test]
fn editor_activation_supports_isolated_runtime_and_full_window_name() {
    use crate::notifications::{Application, Destination};
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let destination = Destination {
        application: Application::Ceditor,
        window: "w".repeat(40),
    };
    destination.validate().unwrap();
    // The longest runtime directory whose socket path, separator and
    // terminating NUL still fit this platform's sun_path.
    // SAFETY: sockaddr_un is plain data, valid when zeroed.
    let address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    let sun_path = address.sun_path.len();
    let longest = sun_path - 1 - 1 - destination_socket_name(&destination).len();
    let padding = longest - root.path().as_os_str().len() - 1;
    let runtime = root.path().join("r".repeat(padding));
    fs::create_dir(&runtime).unwrap();
    let (sender, receiver) = async_channel::bounded(1);
    let listener =
        UiActivationListener::bind_named(&runtime, destination_socket_name(&destination), sender)
            .unwrap();
    assert!(
        activate_socket_with_token(
            &runtime,
            destination_socket_name(&destination),
            Some("editor-token"),
        )
        .unwrap()
    );
    assert_eq!(
        receiver.recv_blocking().unwrap().token.as_deref(),
        Some("editor-token")
    );
    drop(listener);
    assert!(
        !activate_socket_with_token(&runtime, destination_socket_name(&destination), None,)
            .unwrap()
    );
}

/// Darwin's runtime directory leaves too little of a Unix socket address
/// for a window or editor named by a UUID, so a socket past that limit is
/// still bound at its full path, private, and reachable.
#[cfg(feature = "ui")]
#[test]
fn activation_sockets_longer_than_a_unix_address_bind_and_answer() {
    use crate::notifications::{Application, Destination};
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    let root = tempdir().unwrap();
    let runtime = root.path().join("r".repeat(120));
    fs::create_dir(&runtime).unwrap();
    fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
    let destination = Destination {
        application: Application::Ceditor,
        window: "w".repeat(40),
    };
    let socket = destination_socket_name(&destination);
    assert!(!crate::descriptor::socket_fits(&runtime.join(&socket)));
    let (sender, receiver) = async_channel::bounded(1);
    let listener = UiActivationListener::bind_named(&runtime, socket.clone(), sender).unwrap();
    let bound = fs::symlink_metadata(runtime.join(&socket)).unwrap();
    assert!(bound.file_type().is_socket());
    assert_eq!(bound.permissions().mode() & 0o777, 0o600);
    assert!(activate_socket_with_token(&runtime, socket.clone(), Some("token")).unwrap());
    assert_eq!(
        receiver.recv_blocking().unwrap().token.as_deref(),
        Some("token")
    );
    drop(listener);
    // The serve thread holds the only sender, so a closed channel shows
    // that dropping the listener reached it at the long path and joined it.
    assert!(receiver.is_closed());
    assert!(!runtime.join(&socket).exists());
    assert!(!activate_socket_with_token(&runtime, socket, None).unwrap());
}

#[cfg(feature = "ui")]
#[test]
fn notification_application_destinations_use_distinct_real_sockets() {
    use crate::notifications::{Application, Destination};
    let runtime = tempdir().unwrap();
    let agents = Destination {
        application: Application::Cagents,
        window: "review".into(),
    };
    let editor = Destination {
        application: Application::Ceditor,
        window: "review".into(),
    };
    let (agents_sender, agents_receiver) = async_channel::bounded(1);
    let (editor_sender, editor_receiver) = async_channel::bounded(1);
    let _agents = UiActivationListener::bind_named(
        runtime.path(),
        destination_socket_name(&agents),
        agents_sender,
    )
    .unwrap();
    let _editor = UiActivationListener::bind_named(
        runtime.path(),
        destination_socket_name(&editor),
        editor_sender,
    )
    .unwrap();
    for destination in [&agents, &editor] {
        let bound = fs::symlink_metadata(runtime.path().join(destination_socket_name(destination)))
            .unwrap();
        assert_eq!(bound.mode() & 0o777, 0o600);
    }
    assert!(
        activate_socket_with_token(
            runtime.path(),
            destination_socket_name(&editor),
            Some("editor-token")
        )
        .unwrap()
    );
    assert_eq!(
        editor_receiver.recv_blocking().unwrap().token.as_deref(),
        Some("editor-token")
    );
    assert!(agents_receiver.try_recv().is_err());
    assert!(
        activate_socket_with_token(
            runtime.path(),
            destination_socket_name(&agents),
            Some("agents-token")
        )
        .unwrap()
    );
    assert_eq!(
        agents_receiver.recv_blocking().unwrap().token.as_deref(),
        Some("agents-token")
    );
    assert!(editor_receiver.try_recv().is_err());
}

#[cfg(feature = "ui")]
#[test]
fn session_activation_delivers_the_originating_windows_token() {
    let runtime = tempdir().unwrap();
    let (sender, receiver) = async_channel::unbounded();
    let _listener = UiActivationListener::bind_in(runtime.path(), sender).unwrap();
    let session = crate::model::TerminalId::new();
    assert!(
        activate_window_session_in(runtime.path(), PRIMARY_WINDOW, session, Some("click-token"))
            .unwrap()
    );
    let activation = receiver.recv_blocking().unwrap();
    assert_eq!(activation.session, Some(session));
    assert_eq!(activation.token.as_deref(), Some("click-token"));
    assert!(activation.update.is_none());
    assert!(activate_window_session_in(runtime.path(), PRIMARY_WINDOW, session, None).unwrap());
    let activation = receiver.recv_blocking().unwrap();
    assert_eq!(activation.session, Some(session));
    assert_eq!(activation.token, None);
}

#[cfg(feature = "ui")]
#[test]
fn a_clicked_device_notice_reaches_only_its_own_window() {
    let runtime = tempdir().unwrap();
    let notice = uuid::Uuid::new_v4();
    let slot = "device-0123456789abcdef";
    assert!(
        !activate_window_notice_in(runtime.path(), slot, notice, None).unwrap(),
        "a closed window takes nothing"
    );
    let (sender, receiver) = async_channel::unbounded();
    let _listener = UiActivationListener::bind_in(runtime.path(), sender).unwrap();
    assert!(!activate_window_notice_in(runtime.path(), slot, notice, None).unwrap());
    assert!(
        activate_window_notice_in(runtime.path(), PRIMARY_WINDOW, notice, Some("click-token"))
            .unwrap()
    );
    let activation = receiver.recv_blocking().unwrap();
    assert_eq!(activation.notice, Some(notice));
    assert_eq!(activation.session, None);
    assert_eq!(activation.token.as_deref(), Some("click-token"));
}

#[test]
fn local_session_links_exclude_device_window_namespaces() {
    assert!(window_matches_selected_device(PRIMARY_WINDOW).unwrap());
    assert!(window_matches_selected_device("window-2").unwrap());
    assert!(!window_matches_selected_device("device-0123456789abcdef").unwrap());
}

#[cfg(feature = "ui")]
#[test]
fn activation_request_parses_focus_tokens_and_rejects_noise() {
    assert!(matches!(
        parse_activation_request("activate").unwrap(),
        ActivationRequest::Activate(None)
    ));
    assert!(matches!(
        parse_activation_request("activate wayland-token").unwrap(),
        ActivationRequest::Activate(Some(token)) if token == "wayland-token"
    ));
    let session = crate::model::TerminalId::new();
    assert!(
        matches!(parse_activation_request(&format!("session {session}")).unwrap(), ActivationRequest::Session(id, None) if id == session)
    );
    assert!(parse_activation_request("session invalid").is_err());
    assert!(
        matches!(parse_activation_request(&format!("session {session} wayland-token")).unwrap(), ActivationRequest::Session(id, Some(token)) if id == session && token == "wayland-token")
    );
    assert!(parse_activation_request(&format!("session {session} ")).is_err());
    assert!(parse_activation_request(&format!("session {session} token\nnoise")).is_err());
    assert!(matches!(
        parse_activation_request("shutdown").unwrap(),
        ActivationRequest::Shutdown
    ));
    assert!(parse_activation_request("open").is_err());
    assert!(parse_activation_request("activate ").is_err());
    #[cfg(target_os = "macos")]
    {
        assert!(matches!(
            parse_activation_request("update-ready").unwrap(),
            ActivationRequest::UpdateReady
        ));
        assert!(parse_activation_request("update-ready extra").is_err());
    }
}

#[cfg(all(feature = "ui", target_os = "linux"))]
#[test]
fn activation_socket_rechecks_the_window_without_blocking_focus() {
    let runtime = tempdir().unwrap();
    let (sender, events) = async_channel::unbounded();
    let _listener = UiActivationListener::bind_in(runtime.path(), sender).unwrap();
    let socket = runtime.path().join(ACTIVATION_SOCKET_FILE);
    let mut stream = UnixStream::connect(&socket).unwrap();
    let job = uuid::Uuid::new_v4();
    writeln!(stream, "update-recheck {job}").unwrap();

    let activation = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(3), events.recv())
                .await
                .unwrap()
                .unwrap()
        });
    let request = activation.update.unwrap();
    // The app's save can take time. Another invocation can still focus it.
    assert!(activate_running_ui_in(runtime.path()).unwrap());
    assert!(events.try_recv().unwrap().update.is_none());
    assert_eq!(request.action, UiUpdateAction::Recheck(job));
    request.answer_recheck(Ok(Some("one saved pane needs attention")));
    let notes =
        crate::control::read_ui_launch_handshake(&mut stream, Duration::from_secs(3)).unwrap();
    assert_eq!(notes.as_deref(), Some("one saved pane needs attention"));
}

#[cfg(feature = "ui")]
#[test]
fn activation_socket_focuses_a_running_listener() {
    let runtime = tempdir().unwrap();
    let (sender, receiver) = async_channel::unbounded();
    let _listener = UiActivationListener::bind_in(runtime.path(), sender).unwrap();

    assert!(activate_running_ui_in(runtime.path()).unwrap());
    let activation = receiver.recv_blocking().unwrap();
    assert_eq!(activation.token, None);

    let mut stream = UnixStream::connect(runtime.path().join(ACTIVATION_SOCKET_FILE)).unwrap();
    writeln!(stream, "activate wayland-token").unwrap();
    assert_eq!(read_capped_line(&stream).unwrap(), "ok");
    let activation = receiver.recv_blocking().unwrap();
    assert_eq!(activation.token.as_deref(), Some("wayland-token"));
}

/// The screen that waits to open a device window comes forward when asked,
/// and leaves the window its own socket.
#[cfg(feature = "ui")]
#[test]
fn a_reconnect_screen_is_raised_beside_the_window_it_opens() {
    let runtime = tempdir().unwrap();
    let slot = "device-0123456789abcdef";
    let raise = || activate_device_reconnect_in(runtime.path(), slot, Some("wayland-token"));
    assert!(!raise().unwrap(), "no screen shows");

    let (sender, screen) = async_channel::unbounded();
    let listener = UiActivationListener::bind_named(
        runtime.path(),
        device_reconnect_socket_name(slot),
        sender,
    )
    .unwrap();
    assert!(!activate_window_in(runtime.path(), slot).unwrap());
    assert!(raise().unwrap());
    let activation = screen.try_recv().unwrap();
    assert_eq!(activation.token.as_deref(), Some("wayland-token"));

    let (sender, window) = async_channel::unbounded();
    let _window =
        UiActivationListener::bind_named(runtime.path(), slot_socket_name(slot), sender).unwrap();
    assert!(activate_window_in(runtime.path(), slot).unwrap());
    assert!(window.try_recv().is_ok());
    assert!(screen.try_recv().is_err());

    drop(listener);
    assert!(!raise().unwrap(), "the screen closed");
}

#[cfg(feature = "ui")]
#[test]
fn activation_is_not_acknowledged_once_the_window_stops_listening() {
    let runtime = tempdir().unwrap();
    let (sender, receiver) = async_channel::unbounded::<UiActivation>();
    let _listener = UiActivationListener::bind_in(runtime.path(), sender).unwrap();
    drop(receiver);

    // "ok" makes `cagents ui` skip spawning a window, so it must never be
    // written for an activation no window can act on.
    assert!(!activate_running_ui_in(runtime.path()).unwrap());
}

/// An exiting window closes its receiver while it still holds a clone;
/// its activations must then be refused, never acknowledged.
#[cfg(feature = "ui")]
#[test]
fn activation_is_refused_once_an_exiting_window_closes_its_receiver() {
    let runtime = tempdir().unwrap();
    let (sender, receiver) = async_channel::unbounded::<UiActivation>();
    let _listener = UiActivationListener::bind_in(runtime.path(), sender).unwrap();
    assert!(activate_running_ui_in(runtime.path()).unwrap());
    assert!(receiver.recv_blocking().is_ok());

    receiver.close();

    assert!(!activate_running_ui_in(runtime.path()).unwrap());
}

#[cfg(feature = "ui")]
#[test]
fn activation_replaces_a_stale_socket_and_rejects_a_symlink() {
    let runtime = tempdir().unwrap();
    let leftover = crate::descriptor::bind(runtime.path().join(ACTIVATION_SOCKET_FILE)).unwrap();
    drop(leftover);
    let (sender, receiver) = async_channel::unbounded();
    let _listener = UiActivationListener::bind_in(runtime.path(), sender).unwrap();
    assert!(activate_running_ui_in(runtime.path()).unwrap());
    assert_eq!(receiver.recv_blocking().unwrap().token, None);

    let runtime = tempdir().unwrap();
    let target = runtime.path().join("target");
    File::create(&target).unwrap();
    symlink(&target, runtime.path().join(ACTIVATION_SOCKET_FILE)).unwrap();
    let (sender, _receiver) = async_channel::unbounded();
    assert!(UiActivationListener::bind_in(runtime.path(), sender).is_err());
}

#[test]
fn activation_is_absent_when_no_ui_is_listening() {
    let runtime = tempdir().unwrap();
    assert!(!activate_running_ui_in(runtime.path()).unwrap());
}

#[cfg(not(any(debug_assertions, feature = "development")))]
#[test]
fn optimized_builds_without_development_feature_use_production_namespaces() {
    let application_id = if cfg!(feature = "full") {
        "dev.cagents.Cagents"
    } else {
        "dev.cagents.Cagents.Browserless"
    };
    assert_eq!(
        (
            NAME,
            APPLICATION_ID,
            APPLICATION_NAME,
            STORAGE_NAME,
            RUNTIME_SUBDIRECTORY,
            APPLICATION_LOCK_FILE,
            ACTIVATION_SOCKET_FILE,
        ),
        (
            "production",
            application_id,
            "cagents",
            "cagents",
            "cagents",
            "cagents-ui.lock",
            "cagents-ui.activate",
        )
    );
}
