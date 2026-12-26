use std::os::unix::fs::PermissionsExt;
#[cfg(feature = "host")]
use std::os::unix::fs::symlink;

use tempfile::tempdir;

use super::*;
use crate::model::{HostIncarnation, HostSessionId};

/// Counts the `read` calls a parser makes, as `read(2)` on a file would.
struct CountedReads<'a> {
    bytes: &'a [u8],
    reads: usize,
}

impl io::Read for CountedReads<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.reads += 1;
        let length = buffer.len().min(self.bytes.len());
        buffer[..length].copy_from_slice(&self.bytes[..length]);
        self.bytes = &self.bytes[length..];
        Ok(length)
    }
}

#[test]
fn lock_metadata_is_read_in_a_few_calls_not_one_per_byte() {
    let lock = br#"{"pid":3238386,"proof":{"host_session_id":"00000000-0000-4000-8000-000000000001","boot_id":"00000000-0000-4000-8000-000000000002","host_incarnation":"00000000-0000-4000-8000-000000000003"}}"#;
    let mut unbuffered = CountedReads {
        bytes: lock,
        reads: 0,
    };
    let parsed: StoredLockMetadata = serde_json::from_reader(&mut unbuffered).unwrap();
    assert_eq!(parsed.pid, 3_238_386);
    assert!(unbuffered.reads > lock.len(), "{}", unbuffered.reads);
    let mut counted = CountedReads {
        bytes: lock,
        reads: 0,
    };
    let parsed: StoredLockMetadata = read_lock_metadata(&mut counted).unwrap();
    assert_eq!(parsed.pid, 3_238_386);
    assert!(counted.reads <= 3, "{}", counted.reads);
    // Trailing data is refused, as from_reader refuses it.
    let trailing = CountedReads {
        bytes: br#"{"pid":7} x"#,
        reads: 0,
    };
    assert!(read_lock_metadata::<StoredLockMetadata>(trailing).is_err());
}

#[cfg(feature = "host")]
#[test]
fn socket_peer_identity_uses_the_kernel_effective_uid() {
    let (client, server) = UnixStream::pair().unwrap();
    // SAFETY: geteuid has no preconditions. Both sockets are real owned
    // descriptors, so this exercises the credential buffer and length ABI.
    let expected = unsafe { libc::geteuid() };
    assert_eq!(peer_uid(&client).unwrap(), expected);
    assert_eq!(peer_uid(&server).unwrap(), expected);
}

#[cfg(all(feature = "host", target_os = "linux"))]
#[test]
fn a_socket_peer_is_named_as_a_holder_records_its_process() {
    let (_client, server) = UnixStream::pair().unwrap();
    let peer = peer_credentials(&server).unwrap();
    assert_eq!(
        peer_process(&server, peer).unwrap(),
        holder_registry::Process::read(std::process::id() as i32).unwrap()
    );
}

#[cfg(all(feature = "host", target_os = "linux"))]
struct FixturePredecessor(std::process::Child);

#[cfg(all(feature = "host", target_os = "linux"))]
impl FixturePredecessor {
    fn reap(&mut self) {
        let status = self.0.wait().expect("reap fixture lease owner");
        assert!(status.success(), "fixture lease owner ended with {status}");
    }
}

#[cfg(all(feature = "host", target_os = "linux"))]
impl Drop for FixturePredecessor {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

/// The lease and listener of a daemon that crashed while a child it
/// forked had not yet execed: the child's copies, held here, of a lease
/// that the exited daemon took and records. With `taker_alive`, this
/// process takes the lease instead, as maintenance does.
#[cfg(all(feature = "host", target_os = "linux"))]
fn crashed_daemon_copies(
    paths: &RuntimePaths,
    taker_alive: bool,
) -> (File, UnixListener, FixturePredecessor) {
    use std::{os::unix::process::CommandExt, process::Command};

    prepare_runtime_directory(&paths.directory).unwrap();
    let lock = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .mode(PRIVATE_FILE_MODE)
        .custom_flags(LOCK_OPEN_FLAGS)
        .open(&paths.lock)
        .unwrap();
    let fd = lock.as_raw_fd();
    let mut owner = Command::new("true");
    if taker_alive {
        // SAFETY: flock receives a live file descriptor and scalar flags.
        let result = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
        assert_eq!(
            result,
            0,
            "take fixture lease: {}",
            io::Error::last_os_error()
        );
    } else {
        // SAFETY: flock runs on the inherited description, whose CLOEXEC
        // copy in the child closes at exec. The fixture holds its copy
        // until the scenario releases it.
        unsafe {
            owner.pre_exec(move || {
                if libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) != 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let owner = FixturePredecessor(owner.spawn().expect("start fixture lease owner"));
    let pid = owner.0.id();
    let original = PinnedProcess::open_unreaped(pid).unwrap();
    assert!(
        original
            .wait_for_exit(std::time::Duration::from_secs(5))
            .unwrap(),
        "the fixture lease owner must exit before the successor starts"
    );
    // Keep the PID pinned by the unreaped child for both the recorded
    // owner check and the kernel's row for its surviving flock.
    write_lock_owner_bytes(
        &lock,
        &lock_owner_bytes(pid, &proof(), DaemonTurn::FIRST).unwrap(),
    )
    .unwrap();
    // An earlier refusal leaves the previous copies' socket behind.
    let _ = fs::remove_file(&paths.socket);
    (lock, crate::descriptor::bind(&paths.socket).unwrap(), owner)
}

#[cfg(all(feature = "host", target_os = "linux"))]
fn fixture_lock_row(lock: &File) -> String {
    let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", lock.as_raw_fd())).unwrap();
    info.lines()
        .find_map(|line| line.strip_prefix("lock:"))
        .expect("the fixture description retains its flock")
        .to_owned()
}

#[cfg(all(feature = "host", target_os = "linux"))]
fn acquire_with_fixture_lock_row(
    paths: &RuntimePaths,
    row: Option<&str>,
    wait: impl FnMut(LeaseWait),
) -> Result<HostLease, PlatformError> {
    HostLease::acquire_with_copy_observation(
        paths,
        &proof(),
        None,
        |_, _| Ok(()),
        |lock| {
            let row = row.expect("a free inventory lease needs no flock observation");
            lease_taker_exited_from(lock.metadata().unwrap().ino(), row)
        },
        wait,
    )
}

#[cfg(all(feature = "host", target_os = "linux"))]
fn refused_at_once(paths: &RuntimePaths, row: &str) {
    assert!(matches!(
        acquire_with_fixture_lock_row(paths, Some(row), |why| {
            panic!("refused lease unexpectedly waited for {why:?}")
        }),
        Err(PlatformError::AlreadyRunning { .. })
    ));
}

#[cfg(feature = "host")]
#[test]
fn a_lease_released_during_the_owner_check_can_be_acquired() {
    let root = tempdir().unwrap();
    let path = root.path().join("lease");
    let held = instance::owned_lock(&path, libc::LOCK_EX | libc::LOCK_NB).unwrap();
    let contender = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();

    assert!(matches!(
        try_inventory_lease(&contender, || {
            drop(held);
            false
        }),
        Ok(InventoryLeaseAttempt::Acquired)
    ));
}

#[cfg(feature = "host")]
#[test]
fn a_shared_observer_delays_admission_without_claiming_the_daemon_lease() {
    let root = tempdir().unwrap();
    let paths = paths(root.path().join("runtime"));
    fs::create_dir(&paths.directory).unwrap();
    let observer = instance::owned_lock(&paths.lock, libc::LOCK_SH | libc::LOCK_NB).unwrap();
    let contender = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&paths.lock)
        .unwrap();

    assert!(!HostLease::is_held(&paths).unwrap());
    assert!(matches!(
        try_inventory_lease(&contender, || false),
        Ok(InventoryLeaseAttempt::SharedProbe)
    ));
    drop(observer);

    assert!(matches!(
        try_inventory_lease(&contender, || false),
        Ok(InventoryLeaseAttempt::Acquired)
    ));
    assert!(HostLease::is_held(&paths).unwrap());
}

#[test]
fn a_runtime_reservation_retries_an_observer_and_refuses_an_exclusive_owner() {
    let root = tempdir().unwrap();
    let path = root.path().join("lease");
    let mut shared = Some(instance::owned_lock(&path, libc::LOCK_SH | libc::LOCK_NB).unwrap());
    let contender = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    assert!(try_reserve_inventory_lease(&contender, |_| drop(shared.take().unwrap())).unwrap());
    assert!(shared.is_none());

    let another = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    assert!(
        !try_reserve_inventory_lease(&another, |_| panic!("an exclusive owner must be refused"))
            .unwrap()
    );
}

#[cfg(all(feature = "host", target_os = "linux"))]
#[test]
fn a_missing_or_ambiguous_flock_cannot_prove_a_predecessor_exited() {
    let live = std::process::id();
    let hidden = "1: FLOCK ADVISORY WRITE 0 00:16:42 0 EOF";
    assert!(!lease_taker_exited_from(42, ""));
    assert!(!lease_taker_exited_from(43, hidden));
    assert!(lease_taker_exited_from(42, hidden));
    let ambiguous = format!("{hidden}\n2: FLOCK ADVISORY WRITE {live} 00:27:42 0 EOF");
    assert!(!lease_taker_exited_from(42, &ambiguous));
}

#[cfg(all(feature = "host", target_os = "linux"))]
#[test]
fn a_crashed_daemons_forked_copies_delay_its_successor_instead_of_refusing_it() {
    // A fork from another test could inherit the live maintenance lease
    // and retain it into the next scenario before closing it at exec.
    if !isolated_handoff_coordinator() {
        return;
    }
    let root = tempdir().unwrap();
    let paths = paths(root.path().join("runtime"));

    // Both copies close together at the first proven predecessor wait.
    // Read the exact held description's row. The system-wide listing can
    // skip an entry when other processes change locks between read pages.
    let (lock, listener, mut owner) = crashed_daemon_copies(&paths, false);
    let row = fixture_lock_row(&lock);
    let mut copies = Some((lock, listener));
    let lease = acquire_with_fixture_lock_row(&paths, Some(&row), |why| {
        assert_eq!(why, LeaseWait::InheritedLock);
        drop(copies.take().expect("release the old copies once"));
    })
    .unwrap();
    assert!(copies.is_none());
    assert!(!paths.socket.exists());
    owner.reap();
    drop(lease);

    // The lease's copy closes first while the old listener still accepts.
    let (lock, listener, mut owner) = crashed_daemon_copies(&paths, false);
    drop(lock);
    let mut listener = Some(listener);
    let lease = acquire_with_fixture_lock_row(&paths, None, |why| {
        assert_eq!(why, LeaseWait::InheritedListener);
        drop(listener.take().expect("release the old listener once"));
    })
    .unwrap();
    assert!(listener.is_none());
    assert!(
        !paths.socket.exists(),
        "the stale listener's socket is removed"
    );
    owner.reap();
    drop(lease);

    // A live taker, as maintenance or seeding is, is refused at once
    // even under an exited daemon's record.
    let (lock, listener, mut owner) = crashed_daemon_copies(&paths, true);
    refused_at_once(&paths, &fixture_lock_row(&lock));
    drop((lock, listener));
    owner.reap();

    // So is a lease whose recorded owner still runs, or whose record
    // cannot be read, even when its flock taker has exited.
    let (lock, _listener, mut owner) = crashed_daemon_copies(&paths, false);
    let row = fixture_lock_row(&lock);
    write_lock_owner_bytes(
        &lock,
        &lock_owner_bytes(std::process::id(), &proof(), DaemonTurn::FIRST).unwrap(),
    )
    .unwrap();
    refused_at_once(&paths, &row);
    write_lock_owner_bytes(&lock, b"unreadable").unwrap();
    refused_at_once(&paths, &row);
    owner.reap();
}

#[cfg(feature = "host")]
#[test]
fn lease_handoff_reservation_is_not_a_live_daemon_process() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let paths = RuntimePaths {
        directory: root.path().to_owned(),
        socket: root.path().join("cagentsd.sock"),
        lock: root.path().join("cagentsd.lock"),
    };
    let mut child = std::process::Command::new("true").spawn().unwrap();
    let pid = child.id();
    let lock = OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(&paths.lock)
        .unwrap();
    fs::write(&paths.lock, format!("{{\"pid\":{pid}}}")).unwrap();
    assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);
    // Wait for exit without reaping to exercise the zombie case too.
    let process = PinnedProcess::open_unreaped(pid).unwrap();
    assert!(
        process
            .wait_for_exit(std::time::Duration::from_secs(5))
            .unwrap()
    );
    assert!(HostLease::is_held(&paths).unwrap());
    assert!(!daemon_process_alive_at(&paths).unwrap());
    assert!(child.wait().unwrap().success());
    assert!(!daemon_process_alive_at(&paths).unwrap());
}

#[cfg(feature = "host")]
#[test]
fn a_signal_wakeup_on_a_full_socket_keeps_the_interrupted_errno() {
    // A local channel, so no handler or process signal state is involved.
    let channel = Wakeup::channel().unwrap();
    let mut writer = &channel.writer;
    while io::Write::write(&mut writer, &[0; 4096]).is_ok() {}
    // Some systems refuse a large write while still taking a small one.
    let full = loop {
        if let Err(error) = io::Write::write(&mut writer, &[0]) {
            break error;
        }
    };
    assert_eq!(full.kind(), io::ErrorKind::WouldBlock);
    errno::set_errno(errno::Errno(libc::EINTR));
    wake_from_signal(channel.writer.as_raw_fd());
    assert_eq!(errno::errno().0, libc::EINTR);
}

#[cfg(feature = "host")]
#[test]
fn local_wakeup_interrupts_idle_poll_drains_and_accepts_socket_activity() {
    use std::{
        sync::{Arc, mpsc},
        time::Duration,
    };
    let directory = tempdir().unwrap();
    let path = directory.path().join("activity.sock");
    let listener = crate::descriptor::bind(&path).unwrap();
    // Unlike the global signal channel, this local test channel never
    // publishes a descriptor to a handler or mutates process signal state.
    let channel = Arc::new(Wakeup::channel().unwrap());
    let owned_channel = channel.clone();
    let (started_tx, started_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        started_tx.send(()).unwrap();
        let result = wait_for_activity_with(&listener, &owned_channel);
        done_tx.send(result).unwrap();
        listener
    });
    started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(
        matches!(
            done_rx.recv_timeout(Duration::from_millis(20)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ),
        "an idle listener must wait for a real wakeup or socket activity"
    );
    channel.wake();
    done_rx
        .recv_timeout(Duration::from_secs(2))
        .unwrap()
        .unwrap();
    let listener = worker.join().unwrap();
    let mut descriptor = libc::pollfd {
        fd: channel.reader.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: this live descriptor is owned by channel throughout poll.
    assert_eq!(
        unsafe { libc::poll(&mut descriptor, 1, 0) },
        0,
        "the delivered wakeup must be drained rather than causing idle spin"
    );
    let _client = UnixStream::connect(&path).unwrap();
    wait_for_activity_with(&listener, &channel).unwrap();
    let _accepted = crate::descriptor::accept(&listener).unwrap();
}

#[cfg(feature = "host")]
struct ActivityWaitChild {
    child: std::process::Child,
    original: Arc<PinnedProcess>,
}

#[cfg(feature = "host")]
impl ActivityWaitChild {
    fn start() -> Self {
        use std::process::Stdio;
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "IFS= read -r release"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        // The original is still our unreaped Child and waits on its own
        // stdin. Capture once, before any release; never reopen a saved PID.
        let original = match crate::pinned_process::PinnedChild::of(&child) {
            Ok(pin) => pin.into_process(),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("capture original activity child: {error}");
            }
        };
        Self {
            child,
            original: Arc::new(original),
        }
    }

    fn finish(&mut self) {
        use std::time::Duration;
        self.child
            .stdin
            .take()
            .unwrap()
            .write_all(b"release\n")
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success());
                break;
            }
            assert!(
                Instant::now() < deadline,
                "original activity child did not exit"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[cfg(feature = "host")]
impl Drop for ActivityWaitChild {
    fn drop(&mut self) {
        // Failure-only cleanup acts on the original owned Child; normal
        // completion was consumed by try_wait above and sends no signal.
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[cfg(feature = "host")]
#[test]
fn lifecycle_activity_wait_observes_absolute_deadline_without_other_activity() {
    use std::{sync::mpsc, time::Duration};
    let directory = tempdir().unwrap();
    let listener = crate::descriptor::bind(directory.path().join("deadline.sock")).unwrap();
    let channel = Arc::new(Wakeup::channel().unwrap());
    let owned_channel = channel.clone();
    let (sent, received) = mpsc::channel();
    let waiter = std::thread::spawn(move || {
        let start = Instant::now();
        let deadline = start + Duration::from_millis(80);
        let result =
            wait_for_activity_until_with(Some(&listener), &owned_channel, Some(deadline), &[]);
        sent.send((result, start, deadline, Instant::now()))
            .unwrap();
    });
    let outcome = received.recv_timeout(Duration::from_secs(2));
    if outcome.is_err() {
        channel.wake(); // bounded cleanup is not a successful deadline
    }
    waiter.join().unwrap();
    let (result, start, deadline, finished) = outcome.expect("absolute deadline did not return");
    result.unwrap();
    assert!(
        finished >= deadline,
        "millisecond truncation returned before the absolute boundary"
    );
    assert!(finished.duration_since(start) >= Duration::from_millis(80));
    let mut wake = libc::pollfd {
        fd: channel.reader.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    assert_eq!(
        unsafe { libc::poll(&mut wake, 1, 0) },
        0,
        "the deadline itself did not enqueue a periodic wake"
    );
}

#[cfg(feature = "host")]
#[test]
fn lifecycle_activity_wait_wakes_on_original_holder_exit_with_quiet_listener_and_wake() {
    use std::{sync::mpsc, time::Duration};
    let directory = tempdir().unwrap();
    let listener = crate::descriptor::bind(directory.path().join("holder.sock")).unwrap();
    let inspect_listener = listener.try_clone().unwrap();
    let channel = Arc::new(Wakeup::channel().unwrap());
    let owned_channel = channel.clone();
    let mut child = ActivityWaitChild::start();
    let original = child.original.clone();
    let (started, ready) = mpsc::channel();
    let (sent, received) = mpsc::channel();
    let waiter = std::thread::spawn(move || {
        let holders = [original];
        started.send(()).unwrap();
        let result = wait_for_activity_until_with(Some(&listener), &owned_channel, None, &holders);
        sent.send(result).unwrap();
    });
    ready.recv_timeout(Duration::from_secs(2)).unwrap();
    let early = received.recv_timeout(Duration::from_millis(30));
    let returned_early = early.is_ok();
    child.finish();
    let outcome = if early.is_err() {
        received.recv_timeout(Duration::from_secs(2))
    } else {
        early
    };
    if outcome.is_err() {
        channel.wake();
    }
    waiter.join().unwrap();
    assert!(
        !returned_early,
        "wait returned while the original was still live"
    );
    outcome
        .expect("exact original exit did not wake wait")
        .unwrap();
    // Neither private source could have produced the returned event. The
    // same held pidfd is readable after actual exit/reaping, without new PID lookup.
    let mut quiet = [
        libc::pollfd {
            fd: inspect_listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: channel.reader.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    assert_eq!(
        unsafe { libc::poll(quiet.as_mut_ptr(), quiet.len() as _, 0) },
        0
    );
    assert!(child.original.exited().unwrap());
}

#[cfg(feature = "host")]
#[test]
fn lifecycle_activity_wait_preserves_local_wake_with_pending_holder_and_deadline() {
    use std::{sync::mpsc, time::Duration};
    let directory = tempdir().unwrap();
    let listener = crate::descriptor::bind(directory.path().join("wake-holder.sock")).unwrap();
    let channel = Arc::new(Wakeup::channel().unwrap());
    let owned_channel = channel.clone();
    let mut child = ActivityWaitChild::start();
    let original = child.original.clone();
    let (started, ready) = mpsc::channel();
    let (sent, received) = mpsc::channel();
    let waiter = std::thread::spawn(move || {
        started.send(()).unwrap();
        let result = wait_for_activity_until_with(
            Some(&listener),
            &owned_channel,
            Some(Instant::now() + Duration::from_secs(30)),
            &[original],
        );
        sent.send(result).unwrap();
    });
    ready.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(child.child.try_wait().unwrap().is_none());
    channel.wake();
    let outcome = received.recv_timeout(Duration::from_secs(2));
    if outcome.is_err() {
        child.finish(); // exact exit can release a broken wake-path test
    }
    waiter.join().unwrap();
    outcome
        .expect("local wake lost with extra holder/deadline")
        .unwrap();
    let mut wake = libc::pollfd {
        fd: channel.reader.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    assert_eq!(
        unsafe { libc::poll(&mut wake, 1, 0) },
        0,
        "delivered local wake must still drain"
    );
    assert!(
        child.child.try_wait().unwrap().is_none(),
        "local wake must not wait for the original to exit"
    );
    child.finish();
}

fn proof() -> HostSessionProof {
    HostSessionProof {
        host_session_id: HostSessionId::new("session"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("incarnation"),
    }
}

fn paths(directory: PathBuf) -> RuntimePaths {
    RuntimePaths {
        socket: directory.join(SOCKET_FILE_NAME),
        lock: directory.join("cagentsd.lock"),
        directory,
    }
}

#[test]
fn replacement_owner_times_out_while_its_listener_backlog_is_full() {
    use std::{sync::mpsc, time::Duration};

    let root = tempdir().unwrap();
    let paths = paths(root.path().to_owned());
    let mut proof = proof();
    proof.boot_id = read_boot_id().unwrap();
    let pid = std::process::id();
    fs::write(
        &paths.lock,
        serde_json::to_vec(&serde_json::json!({ "pid": pid, "proof": proof })).unwrap(),
    )
    .unwrap();
    let _lease = HostLease::acquire_for_maintenance(&paths).unwrap();
    let listener = crate::descriptor::bind(&paths.socket).unwrap();
    // SAFETY: the fixture exclusively owns the listening descriptor.
    assert_eq!(
        unsafe { libc::listen(listener.as_raw_fd(), crate::descriptor::ONE_PENDING_BACKLOG) },
        0
    );
    let _pending = std::os::unix::net::UnixStream::connect(&paths.socket).unwrap();

    let socket = paths.socket.clone();
    let expected = proof.clone();
    let (finished, result) = mpsc::channel();
    let dial = std::thread::spawn(move || {
        let _budget = crate::control::ordinary_budget::quick();
        let _ = finished.send(replacement_owner(&socket, &expected));
    });
    let result = result.recv_timeout(Duration::from_secs(3));
    if result.is_err() {
        // Release a regressed blocking dial before reporting the failure.
        drop(listener);
        dial.join().unwrap();
        panic!("replacement owner dial did not finish: {result:?}");
    }
    dial.join().unwrap();
    assert!(matches!(
        result.unwrap(),
        Err(PlatformError::Io(error)) if error.kind() == io::ErrorKind::TimedOut
    ));
    let _accepted = crate::descriptor::accept(&listener).unwrap();
    assert_eq!(replacement_owner(&paths.socket, &proof).unwrap(), pid);
}

#[cfg(target_os = "linux")]
#[test]
fn special_daemon_locks_are_rejected_before_blocking_open() {
    use std::os::unix::{ffi::OsStrExt, fs::FileTypeExt};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    const CASE: &str = "CAGENTS_DAEMON_FIFO_CHECK";
    const TEST: &str = "daemon::tests::special_daemon_locks_are_rejected_before_blocking_open";
    if let Ok(case) = std::env::var(CASE) {
        let paths = RuntimePaths::discover().unwrap();
        assert!(
            fs::symlink_metadata(&paths.lock)
                .unwrap()
                .file_type()
                .is_fifo()
        );
        eprintln!("owned daemon FIFO validation case={case}");
        let result = match case.as_str() {
            "held" => HostLease::is_held(&paths).map(|_| ()),
            "executable" => running_executable().map(|_| ()),
            "owner" => lease_owner(&paths.lock, &proof()).map(|_| ()),
            "terminate" => terminate_daemon_from_lock(Duration::from_secs(1)).map(|_| ()),
            #[cfg(feature = "host")]
            "acquire" => HostLease::acquire(&paths, &proof()).map(|_| ()),
            #[cfg(feature = "host")]
            "maintenance" => HostLease::acquire_for_maintenance(&paths).map(|_| ()),
            #[cfg(feature = "ui")]
            "recovery" => {
                RecoveryLease::acquire(&paths.socket, Duration::from_millis(50)).map(|_| ())
            }
            _ => panic!("unknown daemon lock fixture case"),
        };
        let expected = if case == "recovery" {
            paths.lock.with_file_name("cagentsd.recovery.lock")
        } else {
            paths.lock
        };
        assert!(matches!(result, Err(PlatformError::UnsafeLockPath { path }) if path == expected));
        return;
    }

    // XDG_RUNTIME_DIR is process-global. Each real API runs in an exact
    // subprocess, where a blocking regression is bounded and cleaned up
    // through its original pidfd rather than stranding a libtest thread.
    let runtime = tempdir().unwrap();
    let directory = runtime.path().join(instance::runtime_subdirectory());
    fs::create_dir(&directory).unwrap();
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
    for name in ["cagentsd.lock", "cagentsd.recovery.lock"] {
        let path = directory.join(name);
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    }
    for case in [
        "held",
        "executable",
        "owner",
        "terminate",
        #[cfg(feature = "host")]
        "acquire",
        #[cfg(feature = "host")]
        "maintenance",
        #[cfg(feature = "ui")]
        "recovery",
    ] {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture", "--test-threads=1"])
            .env(CASE, case)
            .env("XDG_RUNTIME_DIR", runtime.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, child.id(), 0) };
        if raw < 0 {
            let error = io::Error::last_os_error();
            // Still the sole owner of this fresh, unreaped fixture child.
            let _ = child.kill();
            let _ = child.wait();
            panic!("cannot capture fixture process identity: {error}");
        }
        let identity = unsafe { File::from_raw_fd(raw as i32) };
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut timed_out = false;
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                timed_out = true;
                assert_eq!(
                    unsafe {
                        libc::syscall(
                            libc::SYS_pidfd_send_signal,
                            identity.as_raw_fd(),
                            libc::SIGKILL,
                            std::ptr::null::<libc::siginfo_t>(),
                            0,
                        )
                    },
                    0
                );
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let output = child.wait_with_output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(&format!("owned daemon FIFO validation case={case}")),
            "exact fixture must run: {stdout}; {stderr}"
        );
        assert!(
            !timed_out && output.status.success(),
            "{case}: {stdout}; {stderr}"
        );
        assert!(
            fs::symlink_metadata(directory.join("cagentsd.lock"))
                .unwrap()
                .file_type()
                .is_fifo()
        );
        assert!(
            fs::symlink_metadata(directory.join("cagentsd.recovery.lock"))
                .unwrap()
                .file_type()
                .is_fifo()
        );
    }
}

#[test]
fn child_exec_seals_inherited_assets_without_closing_standard_output() {
    use std::os::unix::process::CommandExt;

    let asset = tempfile::tempfile().unwrap();
    let fd = asset.as_raw_fd();
    let mut child = std::process::Command::new("/bin/sh");
    child.args([
        "-c",
        "if [ -e \"/proc/self/fd/$1\" ]; then exit 42; fi; test -z \"${CAGENTS_UI_UPDATE_GUARD_FD+x}${CAGENTS_INSTALL_RESULT_FD+x}${CAGENTS_INSTALL_OWNER_CLI+x}${CAGENTS_ARCHIVE+x}${CAGENTS_CHECKSUMS+x}${CAGENTS_REPOSITORY+x}\" || exit 43; printf ready",
        "descriptor-probe",
        &fd.to_string(),
    ]);
    for name in [
        crate::instance::INSTALL_GUARD_ENV,
        "CAGENTS_INSTALL_RESULT_FD",
        "CAGENTS_INSTALL_OWNER_CLI",
        "CAGENTS_ARCHIVE",
        "CAGENTS_CHECKSUMS",
        "CAGENTS_REPOSITORY",
    ] {
        child.env(name, "installer-only");
    }
    crate::install_guard::sanitize_child_environment(&mut child);
    // SAFETY: this child-only hook calls async-signal-safe descriptor syscalls.
    // Clearing CLOEXEC models installer assets intentionally passed to a worker.
    unsafe {
        child.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            seal_inherited_descriptors()
        });
    }
    let output = child.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"ready");
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
}

/// `cagents daemon abandon-upgrade` can be the first thing to run after a
/// reboot, which clears the runtime directory.
#[test]
fn maintenance_needs_no_daemon_to_have_started_since_a_reboot() {
    let root = tempdir().unwrap();
    let paths = paths(root.path().join("runtime"));
    let lease = HostLease::acquire_for_maintenance(&paths).unwrap();
    assert_eq!(mode(&paths.directory), 0o700);
    assert_eq!(mode(&paths.lock), 0o600);
    assert_eq!(fs::read(&paths.lock).unwrap(), b"", "it names no daemon");
    assert!(HostLease::is_held(&paths).unwrap());
    assert!(matches!(
        HostLease::acquire_for_maintenance(&paths),
        Err(PlatformError::AlreadyRunning { .. })
    ));
    drop(lease);

    // It follows no link in the directory's place.
    let target = root.path().join("target");
    fs::rename(&paths.directory, &target).unwrap();
    std::os::unix::fs::symlink(&target, &paths.directory).unwrap();
    assert!(matches!(
        HostLease::acquire_for_maintenance(&paths),
        Err(PlatformError::UnsafeRuntimeDirectory { path }) if path == paths.directory
    ));
}

#[cfg(feature = "host")]
#[test]
fn runtime_directory_symlink_fails_closed_without_touching_target() {
    let root = tempdir().unwrap();
    let target = root.path().join("target");
    fs::create_dir(&target).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
    let marker = target.join("marker");
    fs::write(&marker, b"untouched").unwrap();
    let directory = root.path().join("runtime");
    symlink(&target, &directory).unwrap();

    let result = HostLease::acquire(&paths(directory.clone()), &proof());

    assert!(matches!(
        result,
        Err(PlatformError::UnsafeRuntimeDirectory { path }) if path == directory
    ));
    assert_eq!(fs::read(&marker).unwrap(), b"untouched");
    assert_eq!(mode(&target), 0o755);
    assert!(!target.join("cagentsd.lock").exists());
}

#[cfg(feature = "host")]
#[test]
fn lock_symlink_fails_closed_without_touching_target() {
    let root = tempdir().unwrap();
    let directory = root.path().join("runtime");
    fs::create_dir(&directory).unwrap();
    let target = root.path().join("target");
    fs::write(&target, b"untouched").unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
    symlink(&target, directory.join("cagentsd.lock")).unwrap();

    let result = HostLease::acquire(&paths(directory), &proof());

    assert!(result.is_err());
    assert_eq!(fs::read(&target).unwrap(), b"untouched");
    assert_eq!(mode(&target), 0o644);
}

fn hardlinked_lock_fixture() -> (tempfile::TempDir, RuntimePaths, PathBuf) {
    let root = tempdir().unwrap();
    let directory = root.path().join("runtime");
    fs::create_dir(&directory).unwrap();
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
    let target = root.path().join("owned-existing-file.txt");
    fs::write(&target, b"existing owned content must remain intact\n").unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
    let paths = paths(directory);
    fs::hard_link(&target, &paths.lock).unwrap();
    assert_eq!(fs::metadata(&target).unwrap().nlink(), 2);
    assert_eq!(
        fs::metadata(&target).unwrap().ino(),
        fs::metadata(&paths.lock).unwrap().ino()
    );
    (root, paths, target)
}

#[cfg(feature = "host")]
#[test]
fn hardlinked_daemon_lock_is_refused_before_rewriting_the_other_name() {
    let (_root, paths, target) = hardlinked_lock_fixture();
    let before = fs::metadata(&target).unwrap();
    let contents = fs::read(&target).unwrap();

    assert!(matches!(
        HostLease::acquire(&paths, &proof()),
        Err(PlatformError::UnsafeLockLinkCount { path, links: 2 }) if path == paths.lock
    ));

    let after = fs::metadata(&target).unwrap();
    assert_eq!(fs::read(&target).unwrap(), contents);
    assert_eq!((after.dev(), after.ino()), (before.dev(), before.ino()));
    assert_eq!(after.mode() & 0o777, 0o640);
    assert_eq!(after.nlink(), 2);
}

#[test]
fn hardlinked_lock_read_paths_refuse_without_recovering_the_socket() {
    let (_root, paths, target) = hardlinked_lock_fixture();
    let before = fs::metadata(&target).unwrap();
    let contents = fs::read(&target).unwrap();
    leave_stale_socket(&paths.socket);

    assert!(matches!(
        HostLease::is_held(&paths),
        Err(PlatformError::UnsafeLockLinkCount { path, links: 2 }) if path == paths.lock
    ));
    assert!(matches!(
        lease_owner(&paths.lock, &proof()),
        Err(PlatformError::UnsafeLockLinkCount { path, links: 2 }) if path == paths.lock
    ));
    let mut lock = File::open(&paths.lock).unwrap();
    assert!(matches!(
        daemon_pidfd_from_lock(&mut lock, &paths),
        Err(PlatformError::UnsafeLockLinkCount { path, links: 2 }) if path == paths.lock
    ));

    assert!(paths.socket.exists());
    let after = fs::metadata(&target).unwrap();
    assert_eq!(fs::read(&target).unwrap(), contents);
    assert_eq!((after.dev(), after.ino()), (before.dev(), before.ino()));
    assert_eq!(after.mode() & 0o777, 0o640);
    assert_eq!(after.nlink(), 2);
}

#[cfg(feature = "host")]
#[test]
fn new_runtime_and_lock_paths_are_private() {
    let root = tempdir().unwrap();
    let paths = paths(root.path().join("runtime"));

    let lease = HostLease::acquire(&paths, &proof()).unwrap();

    assert_eq!(mode(&paths.directory), PRIVATE_DIRECTORY_MODE);
    assert_eq!(mode(&paths.lock), PRIVATE_FILE_MODE);
    assert!(fs::symlink_metadata(&paths.lock).unwrap().is_file());
    drop(lease);
}

#[cfg(feature = "host")]
#[test]
fn shutdown_remains_running_after_the_listening_socket_closes() {
    let root = tempdir().unwrap();
    let paths = paths(root.path().join("runtime"));
    let lease = HostLease::acquire(&paths, &proof()).unwrap();
    let listener = crate::descriptor::bind(&paths.socket).unwrap();
    drop(listener);
    fs::remove_file(&paths.socket).unwrap();

    assert!(HostLease::is_held(&paths).unwrap());
    drop(lease);
    assert!(!HostLease::is_held(&paths).unwrap());
}

#[cfg(feature = "host")]
#[test]
fn existing_runtime_and_lock_paths_are_made_private() {
    let root = tempdir().unwrap();
    let directory = root.path().join("runtime");
    fs::create_dir(&directory).unwrap();
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o755)).unwrap();
    let paths = paths(directory);
    fs::write(&paths.lock, b"stale metadata").unwrap();
    fs::set_permissions(&paths.lock, fs::Permissions::from_mode(0o644)).unwrap();

    let lease = HostLease::acquire(&paths, &proof()).unwrap();

    assert_eq!(mode(&paths.directory), PRIVATE_DIRECTORY_MODE);
    assert_eq!(mode(&paths.lock), PRIVATE_FILE_MODE);
    drop(lease);
}

#[cfg(feature = "host")]
#[test]
fn each_daemon_of_a_boot_takes_the_next_turn() {
    let root = tempdir().unwrap();
    let paths = paths(root.path().join("runtime"));
    let turn = |proof: &HostSessionProof| {
        let lease = HostLease::acquire(&paths, proof).unwrap();
        lease.turn().unwrap().to_string()
    };
    assert_eq!(turn(&proof()), "1");
    assert_eq!(turn(&proof()), "2");
    let successor = HostSessionProof {
        host_incarnation: HostIncarnation::new("successor"),
        ..proof()
    };
    assert_eq!(turn(&successor), "3");

    // Nothing here tells of an earlier turn in the same boot.
    let next_boot = HostSessionProof {
        boot_id: BootId::new("next boot"),
        ..proof()
    };
    assert_eq!(turn(&next_boot), "1");
    let names_no_turn = serde_json::json!({"pid": 1, "proof": next_boot});
    for record in [&names_no_turn.to_string(), "{\"pid\":1,\"pro", ""] {
        fs::write(&paths.lock, record).unwrap();
        assert_eq!(turn(&next_boot), "1");
    }

    // A daemon that knows no turns still reads who holds the lease.
    #[derive(Deserialize)]
    struct Before {
        pid: u32,
        proof: HostSessionProof,
    }
    let lease = HostLease::acquire(&paths, &next_boot).unwrap();
    let before: Before = serde_json::from_slice(&fs::read(&paths.lock).unwrap()).unwrap();
    assert_eq!((before.pid, before.proof), (std::process::id(), next_boot));
    drop(lease);
}

#[test]
fn validated_pidfd_pins_the_process_that_owns_the_lock() {
    let root = tempdir().unwrap();
    let lock = File::create(root.path().join("lock")).unwrap();

    let process = open_validated_pidfd(&lock, std::process::id()).unwrap();
    assert_eq!(process.pid(), std::process::id());
    assert!(!process.exited().unwrap());

    // A file this process no longer holds open proves nothing.
    let unheld = File::create(root.path().join("other"))
        .unwrap()
        .metadata()
        .unwrap();
    let error =
        open_validated_pidfd(&File::open(root.path().join("other")).unwrap(), 1).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(!process.holds_open(&unheld).unwrap());
}

fn leave_stale_socket(path: &Path) {
    let listener = crate::descriptor::bind(path).unwrap();
    shut_down_test_listener(listener);
}

#[test]
fn dead_daemon_lock_recovers_its_stale_socket() {
    #[cfg(target_os = "macos")]
    if !isolated_handoff_coordinator() {
        return;
    }
    let root = tempdir().unwrap();
    let paths = paths(root.path().to_path_buf());
    leave_stale_socket(&paths.socket);
    let lock = File::create(&paths.lock).unwrap();

    let pidfd = open_daemon_pidfd_or_recover(&lock, &paths, u32::MAX).unwrap();

    assert!(pidfd.is_none());
    assert!(!paths.socket.exists());
}

#[test]
fn unheld_corrupt_lock_recovers_without_parsing_metadata() {
    #[cfg(target_os = "macos")]
    if !isolated_handoff_coordinator() {
        return;
    }
    let root = tempdir().unwrap();
    let paths = paths(root.path().to_path_buf());
    leave_stale_socket(&paths.socket);
    fs::write(&paths.lock, b"truncated").unwrap();
    fs::set_permissions(&paths.lock, fs::Permissions::from_mode(PRIVATE_FILE_MODE)).unwrap();
    let mut lock = File::open(&paths.lock).unwrap();

    let pidfd = daemon_pidfd_from_lock(&mut lock, &paths).unwrap();

    assert!(pidfd.is_none());
    assert!(!paths.socket.exists());
}

#[test]
fn unlinked_or_replaced_lock_inode_never_unlinks_stale_socket() {
    #[cfg(target_os = "macos")]
    if !isolated_handoff_coordinator() {
        return;
    }
    let root = tempdir().unwrap();
    let paths = paths(root.path().to_path_buf());
    leave_stale_socket(&paths.socket);
    let endpoint = fs::symlink_metadata(&paths.socket).unwrap();

    // `daemon_pidfd_from_lock` with a renamed (replaced) lock inode must not
    // unlink the current socket, whether another lock replaced it or not.
    let replaced_backup = root.path().join("replaced.lock");
    fs::write(&paths.lock, b"original").unwrap();
    fs::set_permissions(&paths.lock, fs::Permissions::from_mode(PRIVATE_FILE_MODE)).unwrap();
    let mut renamed_lock = File::open(&paths.lock).unwrap();
    fs::rename(&paths.lock, &replaced_backup).unwrap();
    fs::write(&paths.lock, b"replacement").unwrap();
    fs::set_permissions(&paths.lock, fs::Permissions::from_mode(PRIVATE_FILE_MODE)).unwrap();

    let pidfd = daemon_pidfd_from_lock(&mut renamed_lock, &paths).unwrap();
    assert!(pidfd.is_none());
    let after = fs::symlink_metadata(&paths.socket).unwrap();
    assert_eq!((after.dev(), after.ino()), (endpoint.dev(), endpoint.ino()));
    assert!(!HostLease::is_lock_held(&replaced_backup).unwrap());

    fs::remove_file(&paths.lock).unwrap();
    let pidfd = daemon_pidfd_from_lock(&mut renamed_lock, &paths).unwrap();
    assert!(pidfd.is_none());
    let after = fs::symlink_metadata(&paths.socket).unwrap();
    assert_eq!((after.dev(), after.ino()), (endpoint.dev(), endpoint.ino()));
    assert!(!HostLease::is_lock_held(&replaced_backup).unwrap());

    // `open_daemon_pidfd_or_recover` and `remove_exited_owner_socket` with an
    // unlinked lock inode must leave the socket untouched when the lock path is
    // gone or has been recreated with a new inode.
    fs::write(&paths.lock, b"unlinked").unwrap();
    let unlinked_lock = File::open(&paths.lock).unwrap();
    fs::remove_file(&paths.lock).unwrap();

    let pidfd = open_daemon_pidfd_or_recover(&unlinked_lock, &paths, u32::MAX).unwrap();
    assert!(pidfd.is_none());
    let after = fs::symlink_metadata(&paths.socket).unwrap();
    assert_eq!((after.dev(), after.ino()), (endpoint.dev(), endpoint.ino()));

    remove_exited_owner_socket(&unlinked_lock, &paths).unwrap();
    let after = fs::symlink_metadata(&paths.socket).unwrap();
    assert_eq!((after.dev(), after.ino()), (endpoint.dev(), endpoint.ino()));

    fs::write(&paths.lock, b"new-owner").unwrap();
    assert_ne!(
        unlinked_lock.metadata().unwrap().ino(),
        fs::symlink_metadata(&paths.lock).unwrap().ino()
    );
    let pidfd = open_daemon_pidfd_or_recover(&unlinked_lock, &paths, u32::MAX).unwrap();
    assert!(pidfd.is_none());
    let after = fs::symlink_metadata(&paths.socket).unwrap();
    assert_eq!((after.dev(), after.ino()), (endpoint.dev(), endpoint.ino()));

    // When recovery fails on the current lock, the exclusive flock is still
    // released before returning the error.
    let current_lock = File::open(&paths.lock).unwrap();
    fs::remove_file(&paths.socket).unwrap();
    fs::write(&paths.socket, b"not-a-socket").unwrap();
    assert!(matches!(
        open_daemon_pidfd_or_recover(&current_lock, &paths, u32::MAX),
        Err(PlatformError::UnsafeSocketPath { path }) if path == paths.socket
    ));
    assert!(!HostLease::is_held(&paths).unwrap());
    drop(current_lock);
}

#[test]
fn prepare_runtime_directory_handles_existing_concurrent_and_unsafe_paths() {
    let root = tempdir().unwrap();

    // Creating a fresh directory makes it private.
    let created = root.path().join("fresh");
    prepare_runtime_directory(&created).unwrap();
    assert_eq!(mode(&created), PRIVATE_DIRECTORY_MODE);

    // An already-existing directory owned by this user is tightened in place.
    let existing = root.path().join("existing");
    fs::create_dir(&existing).unwrap();
    fs::set_permissions(&existing, fs::Permissions::from_mode(0o755)).unwrap();
    prepare_runtime_directory(&existing).unwrap();
    assert_eq!(mode(&existing), PRIVATE_DIRECTORY_MODE);

    // Concurrent creation on the same missing directory tolerates AlreadyExists.
    for index in 0..8 {
        let shared = root.path().join(format!("concurrent-{index}"));
        let barrier = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            let mut workers = Vec::with_capacity(4);
            for _ in 0..4 {
                workers.push(scope.spawn(|| {
                    barrier.wait();
                    prepare_runtime_directory(&shared)
                }));
            }
            for worker in workers {
                worker.join().unwrap().unwrap();
            }
        });
        assert_eq!(mode(&shared), PRIVATE_DIRECTORY_MODE);
    }

    // A symlink to a real directory is refused without touching the target.
    let target = root.path().join("target");
    fs::create_dir(&target).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
    let linked = root.path().join("linked");
    std::os::unix::fs::symlink(&target, &linked).unwrap();
    assert!(matches!(
        prepare_runtime_directory(&linked),
        Err(PlatformError::UnsafeRuntimeDirectory { path }) if path == linked
    ));
    assert_eq!(mode(&target), 0o755);

    // A dangling symlink and a regular file are also refused.
    let dangling = root.path().join("dangling");
    std::os::unix::fs::symlink(root.path().join("missing"), &dangling).unwrap();
    assert!(matches!(
        prepare_runtime_directory(&dangling),
        Err(PlatformError::UnsafeRuntimeDirectory { path }) if path == dangling
    ));
    let regular = root.path().join("regular");
    fs::write(&regular, b"untouched").unwrap();
    assert!(matches!(
        prepare_runtime_directory(&regular),
        Err(PlatformError::UnsafeRuntimeDirectory { path }) if path == regular
    ));
    assert_eq!(fs::read(&regular).unwrap(), b"untouched");
}

#[cfg(feature = "host")]
#[test]
fn non_directory_runtime_path_and_mismatched_owners_are_rejected() {
    let root = tempdir().unwrap();
    let not_directory = root.path().join("runtime");
    fs::write(&not_directory, b"untouched").unwrap();
    let metadata = fs::symlink_metadata(&not_directory).unwrap();

    assert!(matches!(
        validate_runtime_directory(&not_directory, &metadata, current_uid()),
        Err(PlatformError::UnsafeRuntimeDirectory { .. })
    ));

    let directory = root.path().join("directory");
    fs::create_dir(&directory).unwrap();
    let directory_metadata = fs::symlink_metadata(&directory).unwrap();
    let wrong_uid = current_uid().wrapping_add(1);
    assert!(matches!(
        validate_runtime_directory(&directory, &directory_metadata, wrong_uid),
        Err(PlatformError::WrongRuntimeOwner { .. })
    ));

    assert!(matches!(
        validate_lock_file(&directory, &directory_metadata, current_uid()),
        Err(PlatformError::UnsafeLockPath { .. })
    ));

    let lock = root.path().join("lock");
    fs::write(&lock, b"untouched").unwrap();
    let lock_metadata = fs::symlink_metadata(&lock).unwrap();
    assert!(matches!(
        validate_lock_file(&lock, &lock_metadata, wrong_uid),
        Err(PlatformError::WrongRuntimeOwner { .. })
    ));
    assert_eq!(fs::read(&not_directory).unwrap(), b"untouched");
    assert_eq!(fs::read(&lock).unwrap(), b"untouched");
}

/// A private kernel lease/listener fixture, not a provider or a substitute
/// daemon protocol. All children remain direct children of this test.
struct StopFixture {
    child: std::process::Child,
    input: Option<std::process::ChildStdin>,
    output: Option<std::process::ChildStdout>,
}

impl StopFixture {
    fn start(paths: &RuntimePaths, mode: &str) -> Self {
        use std::process::{Command, Stdio};
        let script = r#"import fcntl,json,os,signal,socket,sys
mode=sys.argv[3]
def say(line):
    os.write(1, (line+'\n').encode())
terminate={signal.SIGTERM}
assert signal.getsignal(signal.SIGTERM)==signal.SIG_IGN
# Deliver a stop synchronously. A Python handler can become pending just
# before a blocking stdin read, stranding the fixture until stdin changes.
signal.pthread_sigmask(signal.SIG_BLOCK, terminate)
# An inherited ignored disposition can discard a blocked signal on macOS.
signal.signal(signal.SIGTERM, signal.SIG_DFL)
f=open(sys.argv[1], 'a+')
os.chmod(sys.argv[1], 0o600)
fcntl.flock(f, fcntl.LOCK_EX)
f.seek(0);f.truncate()
json.dump({'pid':os.getpid(), 'proof':json.loads(sys.argv[4])}, f);f.flush()
listener=socket.socket(socket.AF_UNIX)
listener.bind(sys.argv[2]);listener.listen(4)
def release():
    listener.close()
    if mode!='leftover':
        os.unlink(sys.argv[2])
    f.close()
say('ready')
signals=0
if mode!='replacement':
    assert signal.sigwait(terminate)==signal.SIGTERM
    signals=1
    say('stopping')
    if mode in ('normal','leftover'):
        release()
        sys.exit(0)
for line in sys.stdin:
    if line.strip()=='release':
        release()
        if mode=='transfer':
            say('released')
        else:
            sys.exit(0)
    elif line.strip()=='park':
        listener.close();os.unlink(sys.argv[2])
        say('parked')
    elif line.strip()=='signals':
        say('signals:'+str(signals+int(signal.SIGTERM in signal.sigpending())))
    elif line.strip()=='exit':
        sys.exit(0)
"#;
        // Keep the fixture a direct child while exercising the SIG_IGN
        // disposition that can survive exec from its launcher.
        let launcher = r#"import os,signal,sys
signal.signal(signal.SIGTERM, signal.SIG_IGN)
os.execv(sys.executable, [sys.executable, '-I', '-B', '-c', *sys.argv[1:]])
"#;
        let child = Command::new("/usr/bin/python3")
            .args(["-I", "-B", "-c", launcher, script])
            .arg(&paths.lock)
            .arg(&paths.socket)
            .arg(mode)
            .arg(serde_json::to_string(&proof()).unwrap())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        // Establish cleanup before any fallible pipe/identity observation.
        let mut fixture = Self {
            child,
            input: None,
            output: None,
        };
        fixture.input = fixture.child.stdin.take();
        fixture.output = fixture.child.stdout.take();
        assert_eq!(fixture.line(), "ready");
        fixture
    }

    fn line(&mut self) -> String {
        use std::io::Read;
        use std::time::{Duration, Instant};
        let deadline = Instant::now() + Duration::from_secs(10);
        let output = self.output.as_mut().unwrap();
        let mut bytes = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "private stop fixture did not publish its event"
            );
            let mut event = libc::pollfd {
                fd: output.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one live pipe descriptor and writable event structure.
            let result = unsafe {
                libc::poll(
                    &mut event,
                    1,
                    remaining.as_millis().min(i32::MAX as u128) as i32,
                )
            };
            if result < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            assert!(result > 0, "private stop fixture event timed out");
            let mut byte = [0];
            assert_eq!(
                output.read(&mut byte).unwrap(),
                1,
                "private stop fixture exited before its event"
            );
            if byte[0] == b'\n' {
                return String::from_utf8(bytes).unwrap();
            }
            bytes.push(byte[0]);
            assert!(bytes.len() <= 4096);
        }
    }

    fn send(&mut self, command: &[u8]) {
        use std::io::Write;
        self.input.as_mut().unwrap().write_all(command).unwrap();
    }
}

impl Drop for StopFixture {
    fn drop(&mut self) {
        // These are exclusively owned, unreaped direct fixture children;
        // no provider, descendant, numeric-PID discovery or production state.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn rebuild_stop_waits_for_original_exit_and_preserves_live_timeout() {
    use std::time::Duration;
    // The successful stops return as soon as the pinned process exits.
    // Only the retained case must wait out its full timeout.
    let patient = Duration::from_secs(60);
    let root = tempdir().unwrap();
    let paths = paths(root.path().to_path_buf());
    let mut normal = StopFixture::start(&paths, "normal");
    let pin = open_validated_pidfd(&File::open(&paths.lock).unwrap(), normal.child.id()).unwrap();
    assert!(terminate_daemon_at(&paths, patient).unwrap());
    assert!(
        pin.wait_for_exit(Duration::ZERO).unwrap(),
        "success requires the ORIGINAL process exit, not just SIGTERM delivery"
    );
    let status = normal.child.wait().unwrap();
    assert!(status.success(), "normal fixture exited with {status}");
    assert!(!HostLease::is_held(&paths).unwrap());
    assert!(!paths.socket.exists());

    let mut retained = StopFixture::start(&paths, "hold");
    let original_contents = fs::read(&paths.lock).unwrap();
    let socket = fs::symlink_metadata(&paths.socket).unwrap();
    let selected = paths.clone();
    let stopping =
        std::thread::spawn(move || terminate_daemon_at(&selected, Duration::from_secs(2)));
    // Observe actual signal delivery before awaiting the bounded refusal.
    // The child cannot exit until this test explicitly releases its gate.
    assert_eq!(retained.line(), "stopping");
    let error = stopping.join().unwrap().unwrap_err();
    assert!(
        matches!(error, PlatformError::Io(ref error) if error.kind() == io::ErrorKind::TimedOut),
        "{error}"
    );
    assert!(
        error
            .to_string()
            .contains(&format!("(process {})", retained.child.id())),
        "the timeout names the process to wait for: {error}"
    );
    assert!(retained.child.try_wait().unwrap().is_none());
    assert!(HostLease::is_held(&paths).unwrap());
    assert_eq!(fs::read(&paths.lock).unwrap(), original_contents);
    let after = fs::symlink_metadata(&paths.socket).unwrap();
    assert_eq!(
        (after.dev(), after.ino()),
        (socket.dev(), socket.ino()),
        "timeout must not remove the original live endpoint"
    );
    retained.send(b"release\n");
    let status = retained.child.wait().unwrap();
    assert!(status.success(), "retained fixture exited with {status}");
    assert!(!HostLease::is_held(&paths).unwrap());
    assert!(!paths.socket.exists());

    // An owner that exits without removing its listener leaves a stale
    // socket behind; once its lease is free, nothing can be serving it.
    let mut leftover = StopFixture::start(&paths, "leftover");
    assert!(terminate_daemon_at(&paths, patient).unwrap());
    let status = leftover.child.wait().unwrap();
    assert!(status.success(), "leftover fixture exited with {status}");
    assert!(!HostLease::is_held(&paths).unwrap());
    assert!(
        !paths.socket.exists(),
        "the exited owner's stale listener is removed"
    );
}

#[test]
fn rebuild_stop_recovers_unheld_corrupt_metadata_but_not_a_replaced_lock() {
    #[cfg(target_os = "macos")]
    if !isolated_handoff_coordinator() {
        return;
    }
    use std::time::Duration;
    let root = tempdir().unwrap();
    let paths = paths(root.path().to_path_buf());
    fs::write(&paths.lock, b"truncated").unwrap();
    leave_stale_socket(&paths.socket);
    assert!(!terminate_daemon_at(&paths, Duration::from_secs(5)).unwrap());
    assert_eq!(fs::read(&paths.lock).unwrap(), b"truncated");
    assert!(!paths.socket.exists());

    // The exited owner's lease no longer names the lock path: a stale
    // listener there belongs to whatever lock replaced it, not to us.
    let original = File::open(&paths.lock).unwrap();
    fs::rename(&paths.lock, root.path().join("original.lock")).unwrap();
    fs::write(&paths.lock, b"replacement").unwrap();
    fs::set_permissions(&paths.lock, fs::Permissions::from_mode(0o600)).unwrap();
    leave_stale_socket(&paths.socket);
    let endpoint = fs::symlink_metadata(&paths.socket).unwrap();
    remove_exited_owner_socket(&original, &paths).unwrap();
    let after = fs::symlink_metadata(&paths.socket).unwrap();
    assert_eq!((after.dev(), after.ino()), (endpoint.dev(), endpoint.ino()));
    assert!(!HostLease::is_lock_held(&root.path().join("original.lock")).unwrap());

    // With the same lock still named, the stale listener is removed.
    let named = File::open(&paths.lock).unwrap();
    remove_exited_owner_socket(&named, &paths).unwrap();
    assert!(!paths.socket.exists());
    assert!(!HostLease::is_held(&paths).unwrap());
}

#[test]
fn terminate_daemon_without_lock_protects_live_and_unowned_sockets() {
    #[cfg(target_os = "macos")]
    if !isolated_handoff_coordinator() {
        return;
    }
    use std::time::Duration;

    let root = tempdir().unwrap();
    let paths = paths(root.path().to_path_buf());

    // Neither lock nor socket exists: nothing to stop.
    assert!(!terminate_daemon_at(&paths, Duration::from_secs(1)).unwrap());

    // Missing lock with an inactive socket: never unlink without holding the
    // current lock, so a concurrently starting daemon's socket cannot be lost.
    leave_stale_socket(&paths.socket);
    let stale_before = fs::symlink_metadata(&paths.socket).unwrap();
    assert!(!terminate_daemon_at(&paths, Duration::from_secs(1)).unwrap());
    let stale_after = fs::symlink_metadata(&paths.socket).unwrap();
    assert_eq!(
        (stale_after.dev(), stale_after.ino()),
        (stale_before.dev(), stale_before.ino())
    );
    fs::remove_file(&paths.socket).unwrap();

    // Missing lock with an actively listening socket: refuse rather than
    // claiming no daemon is running or unlinking the live endpoint.
    let live = crate::descriptor::bind(&paths.socket).unwrap();
    let live_before = fs::symlink_metadata(&paths.socket).unwrap();
    assert!(matches!(
        terminate_daemon_at(&paths, Duration::from_secs(1)),
        Err(PlatformError::AlreadyRunning { path }) if path == paths.socket
    ));
    let live_after = fs::symlink_metadata(&paths.socket).unwrap();
    assert_eq!(
        (live_after.dev(), live_after.ino()),
        (live_before.dev(), live_before.ino())
    );
    assert!(std::os::unix::net::UnixStream::connect(&paths.socket).is_ok());
    shut_down_test_listener(live);
    fs::remove_file(&paths.socket).unwrap();

    // Missing lock with a non-socket at the socket path: refuse and keep it.
    fs::write(&paths.socket, b"untouched").unwrap();
    assert!(matches!(
        terminate_daemon_at(&paths, Duration::from_secs(1)),
        Err(PlatformError::UnsafeSocketPath { path }) if path == paths.socket
    ));
    assert_eq!(fs::read(&paths.socket).unwrap(), b"untouched");
}

#[test]
fn rebuild_stop_never_signals_or_unlinks_a_replacement_owner() {
    use std::time::Duration;
    for different_inode in [false, true] {
        let root = tempdir().unwrap();
        let paths = paths(root.path().to_path_buf());
        let mut original = StopFixture::start(&paths, "transfer");
        let selected = paths.clone();
        let stopping =
            std::thread::spawn(move || terminate_daemon_at(&selected, Duration::from_secs(5)));
        assert_eq!(original.line(), "stopping");
        if different_inode {
            // The original keeps its kernel lease while a distinct inode
            // and listener become current at the same named paths.
            fs::rename(&paths.lock, root.path().join("original.lock")).unwrap();
            original.send(b"park\n");
            assert_eq!(original.line(), "parked");
            assert!(HostLease::is_lock_held(&root.path().join("original.lock")).unwrap());
        } else {
            // Real HostLease::drop ordering permits a successor after the
            // socket/lease release but before original process exit.
            original.send(b"release\n");
            assert_eq!(original.line(), "released");
        }
        let mut replacement = StopFixture::start(&paths, "replacement");
        let replacement_contents = fs::read(&paths.lock).unwrap();
        let replacement_socket = fs::symlink_metadata(&paths.socket).unwrap();
        original.send(b"exit\n");
        assert!(original.child.wait().unwrap().success());
        // The original stopped; the successor is not this stop's to end.
        assert!(stopping.join().unwrap().unwrap());
        replacement.send(b"signals\n");
        assert_eq!(replacement.line(), "signals:0");
        assert!(replacement.child.try_wait().unwrap().is_none());
        assert!(HostLease::is_held(&paths).unwrap());
        assert_eq!(fs::read(&paths.lock).unwrap(), replacement_contents);
        let socket = fs::symlink_metadata(&paths.socket).unwrap();
        assert_eq!(
            (socket.dev(), socket.ino()),
            (replacement_socket.dev(), replacement_socket.ino())
        );
        assert!(
            std::os::unix::net::UnixStream::connect(&paths.socket).is_ok(),
            "replacement listener must remain usable"
        );
        replacement.send(b"release\n");
        assert!(replacement.child.wait().unwrap().success());
    }
}

#[test]
fn confirmed_restart_refuses_changed_proof_and_terminates_only_its_pinned_process() {
    use std::{
        io::BufRead,
        process::{Command, Stdio},
        time::Duration,
    };
    struct Child(std::process::Child);
    impl Drop for Child {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let root = tempdir().unwrap();
    let paths = paths(root.path().to_path_buf());
    let mut original = proof();
    original.boot_id = read_boot_id().unwrap();
    let script = r#"import fcntl,json,os,signal,sys,time
f=open(sys.argv[1], 'w+')
os.chmod(sys.argv[1], 0o600)
fcntl.flock(f, fcntl.LOCK_EX)
signal.signal(signal.SIGTERM, signal.SIG_IGN)
json.dump({'pid':os.getpid(), 'proof':json.loads(sys.argv[2])}, f)
f.flush()
print('ready', flush=True)
while True: time.sleep(1)
"#;
    let mut child = Child(
        Command::new("python3")
            .args(["-c", script])
            .arg(&paths.lock)
            .arg(serde_json::to_string(&original).unwrap())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut ready = String::new();
    std::io::BufReader::new(child.0.stdout.take().unwrap())
        .read_line(&mut ready)
        .unwrap();
    assert_eq!(ready.trim(), "ready");
    let target = restart_target_at(&paths)
        .unwrap()
        .expect("live daemon should yield a restart target");
    let mut replacement = original.clone();
    replacement.host_incarnation = crate::model::HostIncarnation::new("different-incarnation");
    fs::write(
        &paths.lock,
        serde_json::to_vec(&serde_json::json!({ "pid": child.0.id(), "proof": replacement }))
            .unwrap(),
    )
    .unwrap();
    assert!(
        target
            .terminate_at(&paths, Duration::from_millis(20))
            .is_err()
    );
    assert!(
        child.0.try_wait().unwrap().is_none(),
        "obsolete consent cannot signal a changed owner"
    );
    fs::write(
        &paths.lock,
        serde_json::to_vec(&serde_json::json!({ "pid": child.0.id(), "proof": original })).unwrap(),
    )
    .unwrap();
    target
        .terminate_at(&paths, Duration::from_millis(20))
        .unwrap();
    assert!(
        !child.0.wait().unwrap().success(),
        "the exact process that ignored graceful stop was terminated"
    );
}

#[test]
fn restart_target_returns_none_when_no_daemon_is_running() {
    let dir = tempdir().unwrap();
    let paths = RuntimePaths {
        directory: dir.path().to_path_buf(),
        socket: dir.path().join(SOCKET_FILE_NAME),
        lock: dir.path().join("cagentsd.lock"),
    };
    // Missing lock file: confirmed no daemon running.
    assert!(restart_target_at(&paths).unwrap().is_none());

    // Missing lock file with a stale socket: confirmed no daemon running, and
    // the read-only probe must not unlink the socket without holding the lock.
    let stale_listener = std::os::unix::net::UnixListener::bind(&paths.socket).unwrap();
    drop(stale_listener);
    assert!(restart_target_at(&paths).unwrap().is_none());
    assert!(
        paths.socket.symlink_metadata().is_ok(),
        "read-only restart_target probe must leave a stale socket untouched"
    );
    fs::remove_file(&paths.socket).unwrap();

    // Missing lock file with an actively listening socket: refuses StartOnly
    // rather than treating a live daemon as absent.
    let live_listener = std::os::unix::net::UnixListener::bind(&paths.socket).unwrap();
    assert!(matches!(
        restart_target_at(&paths),
        Err(PlatformError::AlreadyRunning { .. })
    ));
    drop(live_listener);
    fs::remove_file(&paths.socket).unwrap();

    // Unheld lock file with stale metadata: also confirmed no daemon running.
    fs::write(&paths.lock, b"{}").unwrap();
    assert!(restart_target_at(&paths).unwrap().is_none());
}

#[cfg(feature = "ui")]
#[test]
fn recovery_lease_serializes_separate_openers_until_owner_drops() {
    let root = tempdir().unwrap();
    let socket = root.path().join(SOCKET_FILE_NAME);
    let lease = RecoveryLease::acquire(&socket, std::time::Duration::ZERO).unwrap();
    assert!(matches!(
        RecoveryLease::acquire(&socket, std::time::Duration::from_millis(5)),
        Err(PlatformError::Io(error)) if error.kind() == io::ErrorKind::TimedOut
    ));
    drop(lease);
    let replacement = RecoveryLease::acquire(&socket, std::time::Duration::ZERO).unwrap();
    // Releasing an earlier owner must not unlink the shared lock identity.
    assert!(matches!(
        RecoveryLease::acquire(&socket, std::time::Duration::ZERO),
        Err(PlatformError::Io(error)) if error.kind() == io::ErrorKind::TimedOut
    ));
    drop(replacement);
}

#[cfg(feature = "ui")]
#[test]
fn recovery_lease_rejects_symlink_without_touching_target() {
    let root = tempdir().unwrap();
    let target = root.path().join("target");
    fs::write(&target, b"untouched").unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
    std::os::unix::fs::symlink(&target, root.path().join("cagentsd.recovery.lock")).unwrap();
    assert!(
        RecoveryLease::acquire(
            &root.path().join(SOCKET_FILE_NAME),
            std::time::Duration::ZERO,
        )
        .is_err()
    );
    assert_eq!(fs::read(&target).unwrap(), b"untouched");
}

#[cfg(feature = "host")]
#[test]
fn store_maintenance_preserves_handoff_and_excludes_adoption() {
    if !isolated_handoff_coordinator() {
        return;
    }
    let root = tempdir().unwrap();
    let paths = paths(root.path().join("runtime"));
    let mut ended = std::process::Command::new("true").spawn().unwrap();
    let ended_pid = ended.id();
    ended.wait().unwrap();
    let mut original = HostLease::acquire(&paths, &proof()).unwrap();
    let reservation = original.lock.try_clone().unwrap();
    original.shared_handoff = true;
    drop(original);
    fs::write(&paths.lock, format!("{{\"pid\":{ended_pid}}}")).unwrap();
    let metadata = fs::read(&paths.lock).unwrap();

    let maintenance =
        HostLease::acquire_for_store_maintenance(&paths, Some(reservation.try_clone().unwrap()))
            .unwrap();
    assert!(matches!(
        HostLease::acquire_with_handoff(&paths, &proof(), Some(reservation.try_clone().unwrap())),
        Err(PlatformError::AlreadyRunning { .. })
    ));
    drop(maintenance);
    assert!(HostLease::is_held(&paths).unwrap());
    assert_eq!(fs::read(&paths.lock).unwrap(), metadata);

    // Publication precedes the listener: a live successor must refuse
    // maintenance even when it shares the worker's inventory description.
    let successor =
        HostLease::acquire_with_handoff(&paths, &proof(), Some(reservation.try_clone().unwrap()))
            .unwrap();
    assert!(!paths.socket.exists());
    assert!(matches!(
        HostLease::acquire_for_store_maintenance(&paths, Some(reservation.try_clone().unwrap())),
        Err(PlatformError::AlreadyRunning { .. })
    ));
    drop(successor);
    assert!(HostLease::is_held(&paths).unwrap());
    fs::write(&paths.lock, b"unreadable").unwrap();
    assert!(
        HostLease::acquire_for_store_maintenance(&paths, Some(reservation.try_clone().unwrap()))
            .is_err()
    );
    assert!(HostLease::is_held(&paths).unwrap());
    drop(reservation);
    assert!(!HostLease::is_held(&paths).unwrap());
}

#[cfg(feature = "host")]
#[test]
fn handoff_rejects_mismatched_inode_and_unheld_descriptors() {
    let root = tempdir().unwrap();
    let expected = paths(root.path().join("expected"));
    let original = HostLease::acquire(&expected, &proof()).unwrap();
    drop(original);
    let unrelated = paths(root.path().join("unrelated"));
    let unrelated_lease = HostLease::acquire(&unrelated, &proof()).unwrap();
    let error = HostLease::acquire_with_handoff(
        &expected,
        &proof(),
        Some(unrelated_lease.lock.try_clone().unwrap()),
    )
    .err()
    .expect("a held lease for another inode cannot be adopted");
    assert!(
        error.to_string().contains("different lease inode"),
        "{error}"
    );
    let unheld = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&expected.lock)
        .unwrap();
    let error = HostLease::acquire_with_handoff(&expected, &proof(), Some(unheld))
        .err()
        .expect("an unlocked descriptor is not a handoff");
    #[cfg(target_os = "linux")]
    let reason = "unheld lease";
    #[cfg(target_os = "macos")]
    let reason = "inherited description has never held a flock";
    assert!(error.to_string().contains(reason), "{error}");
    assert!(HostLease::is_held(&unrelated).unwrap());
    assert!(!HostLease::is_held(&expected).unwrap());
}

#[cfg(feature = "host")]
#[test]
fn blocking_handoff_excludes_companion_autostart_until_worker_releases() {
    use std::sync::mpsc;
    use std::time::Duration;

    if !isolated_handoff_coordinator() {
        return;
    }
    let root = tempdir().unwrap();
    let paths = paths(root.path().join("runtime"));
    let original = HostLease::acquire(&paths, &proof()).unwrap();
    let waiting_paths = paths.clone();
    let (sender, receiver) = mpsc::sync_channel(1);
    let waiter = std::thread::spawn(move || {
        sender
            .send(lease_handoff::LeaseHandoff::wait(
                &waiting_paths,
                std::process::id(),
            ))
            .unwrap();
    });
    assert!(matches!(
        receiver.recv_timeout(Duration::from_millis(30)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    assert!(matches!(
        HostLease::acquire(&paths, &proof()),
        Err(PlatformError::AlreadyRunning { .. })
    ));
    drop(original);
    let handoff = receiver
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();
    waiter.join().unwrap();
    // Model an older companion's nonblocking autostart during the interval
    // after checkpointing and before the successor process is launched.
    assert!(matches!(
        HostLease::acquire(&paths, &proof()),
        Err(PlatformError::AlreadyRunning { .. })
    ));
    drop(handoff);
    let _manual_restart = HostLease::acquire(&paths, &proof()).unwrap();
}

#[cfg(feature = "host")]
#[test]
fn handoff_survives_cli_forwarding_and_successor_exit_without_leaking_to_children() {
    use std::io::BufRead;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, Stdio};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    const TEST: &str = "daemon::tests::handoff_survives_cli_forwarding_and_successor_exit_without_leaking_to_children";
    const MODE: &str = "CAGENTS_TEST_LEASE_HANDOFF_MODE";
    const EXIT: &str = "CAGENTS_TEST_LEASE_HANDOFF_EXIT";
    if let Ok(mode) = env::var(MODE) {
        assert!(lease_handoff::has_inherited_lease().unwrap());
        if mode == "cli" {
            let mut command = Command::new(env::current_exe().unwrap());
            command
                .args(["--exact", TEST, "--nocapture", "--test-threads=1"])
                .env(MODE, "daemon")
                .stdin(Stdio::inherit());
            crate::install_guard::sanitize_child_environment(&mut command);
            // Follow the real CLI spawn order: seal everything, then
            // explicitly restore only the daemon's inherited authority.
            unsafe { command.pre_exec(seal_inherited_descriptors) };
            lease_handoff::inherit_daemon_lease(&mut command).unwrap();
            let status = command.status().unwrap();
            std::process::exit(status.code().unwrap_or(99));
        }
        assert_eq!(mode, "daemon");
        // Only this exact test runs in the fixture. No concurrent test or
        // other fixture thread reads the environment while it is consumed.
        let inherited = unsafe { lease_handoff::take_inherited_lease() }
            .unwrap()
            .unwrap();
        assert!(env::var_os(lease_handoff::DAEMON_LEASE_ENV).is_none());
        assert!(!lease_handoff::has_inherited_lease().unwrap());
        assert_ne!(
            unsafe { libc::fcntl(inherited.as_raw_fd(), libc::F_GETFD) } & libc::FD_CLOEXEC,
            0
        );
        let paths = RuntimePaths::discover().unwrap();
        let successor = HostLease::acquire_with_handoff(&paths, &proof(), Some(inherited)).unwrap();
        let metadata: StoredLockMetadata =
            serde_json::from_slice(&fs::read(&paths.lock).unwrap()).unwrap();
        assert_eq!(metadata.pid, std::process::id());
        let mut provider = Command::new("/bin/sh");
        provider
            .args([
                "-c",
                "test -z \"${CAGENTS_DAEMON_LEASE_FD+x}\" && test ! -e /proc/self/fd/199 && test ! -e \"/proc/self/fd/$1\"",
                "ordinary-child",
                &successor.lock.as_raw_fd().to_string(),
            ])
            .env(lease_handoff::DAEMON_LEASE_ENV, "199");
        crate::install_guard::sanitize_child_environment(&mut provider);
        unsafe { provider.pre_exec(seal_inherited_descriptors) };
        assert!(provider.status().unwrap().success());
        println!("lease-adopted-and-child-sealed");
        io::stdout().flush().unwrap();
        io::stdin().read_exact(&mut [0_u8]).unwrap();
        let exit = env::var(EXIT).unwrap().parse().unwrap();
        if exit != 0 {
            drop(successor);
        }
        // On the serving-success path skip destructors, as a daemon crash
        // would: the kernel must release its last copy of the descriptor.
        std::process::exit(exit);
    }
    if !isolated_handoff_coordinator() {
        return;
    }

    struct FixtureChild(Child);
    impl Drop for FixtureChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    for exit in [0, 17] {
        let runtime = tempdir().unwrap();
        let paths = paths(runtime.path().join(instance::runtime_subdirectory()));
        let original = HostLease::acquire(&paths, &proof()).unwrap();
        drop(original);
        let mut handoff =
            Some(lease_handoff::LeaseHandoff::wait(&paths, std::process::id()).unwrap());
        let mut command = Command::new(env::current_exe().unwrap());
        command
            .args(["--exact", TEST, "--nocapture", "--test-threads=1"])
            .env(MODE, "cli")
            .env(EXIT, exit.to_string())
            .env("XDG_RUNTIME_DIR", runtime.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        unsafe { command.pre_exec(seal_inherited_descriptors) };
        handoff.as_ref().unwrap().inherit(&mut command).unwrap();
        let mut child = FixtureChild(command.spawn().unwrap());
        // A Command retains its forwarding hook and therefore a duplicate
        // of the lease; release it before testing the worker guard's lifetime.
        drop(command);
        let stdout = child.0.stdout.take().unwrap();
        let (sender, receiver) = mpsc::sync_channel(1);
        let output = std::thread::spawn(move || {
            for line in io::BufReader::new(stdout).lines() {
                if line.unwrap().contains("lease-adopted-and-child-sealed") {
                    sender.send(()).unwrap();
                    break;
                }
            }
        });
        receiver
            .recv_timeout(Duration::from_secs(10))
            .expect("forwarded daemon never adopted the lease");
        output.join().unwrap();
        assert!(matches!(
            HostLease::acquire(&paths, &proof()),
            Err(PlatformError::AlreadyRunning { .. })
        ));
        if exit == 0 {
            // The serving successor owns the lease independently once the
            // worker closes its copy, before any client-window reopening.
            drop(handoff.take());
            assert!(HostLease::is_held(&paths).unwrap());
        }
        child.0.stdin.take().unwrap().write_all(b"x").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "forwarded daemon did not exit");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(status.code(), Some(exit));
        if exit == 17 {
            // A failed startup retains the worker's recovery reservation
            // until the failure is durably recorded and recovery can start.
            assert!(matches!(
                HostLease::acquire(&paths, &proof()),
                Err(PlatformError::AlreadyRunning { .. })
            ));
        } else {
            // A crash after readiness must permit another start even
            // while the updater is still alive reopening its clients.
            assert!(!HostLease::is_held(&paths).unwrap());
        }
        drop(handoff);
        let _manual_restart = HostLease::acquire(&paths, &proof()).unwrap();
    }
}

#[cfg(feature = "host")]
#[test]
fn concurrent_reader_never_sees_eof_or_parse_error_during_varying_length_rewrites() {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
            mpsc,
        },
        time::Duration,
    };

    #[derive(Deserialize)]
    struct Metadata {
        pid: u32,
        proof: HostSessionProof,
    }

    let root = tempdir().unwrap();
    let paths = paths(root.path().join("runtime"));
    prepare_runtime_directory(&paths.directory).unwrap();

    let file = OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .mode(PRIVATE_FILE_MODE)
        .custom_flags(LOCK_OPEN_FLAGS | libc::O_CLOEXEC)
        .open(&paths.lock)
        .unwrap();
    let held = instance::owned_file_lock(file, libc::LOCK_EX | libc::LOCK_NB).unwrap();

    let long_proof = HostSessionProof {
        host_incarnation: HostIncarnation::new(
            "long-incarnation-0000000000000000000000000000000000000000",
        ),
        ..proof()
    };
    let short_proof = HostSessionProof {
        host_incarnation: HostIncarnation::new("s"),
        ..proof()
    };
    let medium_proof = HostSessionProof {
        host_incarnation: HostIncarnation::new("medium-incarnation-123456"),
        ..proof()
    };
    let long_record = lock_owner_bytes(9_999_999, &long_proof, DaemonTurn::FIRST).unwrap();
    let short_record = lock_owner_bytes(42, &short_proof, DaemonTurn::FIRST.next()).unwrap();
    let medium_record =
        lock_owner_bytes(123_456, &medium_proof, DaemonTurn::FIRST.next().next()).unwrap();
    assert!(short_record.len() < medium_record.len());
    assert!(medium_record.len() < long_record.len());

    write_lock_owner_bytes(&held, &long_record).unwrap();
    assert_eq!(held.metadata().unwrap().len(), long_record.len() as u64);

    let done = Arc::new(AtomicBool::new(false));
    let reads = Arc::new(AtomicUsize::new(0));
    let reader_done = Arc::clone(&done);
    let reader_reads = Arc::clone(&reads);
    let lock_path = paths.lock.clone();
    let expected = [
        (9_999_999, long_proof.clone()),
        (42, short_proof.clone()),
        (123_456, medium_proof.clone()),
    ];
    let (ready_tx, ready_rx) = mpsc::channel();
    let reader_thread = std::thread::spawn(move || {
        let mut reader = OpenOptions::new()
            .read(true)
            .custom_flags(LOCK_OPEN_FLAGS | libc::O_CLOEXEC)
            .open(&lock_path)
            .unwrap();
        ready_tx.send(()).unwrap();
        while !reader_done.load(Ordering::Acquire) || reader_reads.load(Ordering::Relaxed) == 0 {
            let parsed: Metadata = read_lock_metadata_while_held(&mut reader)
                .expect("concurrent rewrite must never yield EOF or parse error");
            assert!(
                expected
                    .iter()
                    .any(|(pid, expected_proof)| *pid == parsed.pid
                        && expected_proof == &parsed.proof),
                "unexpected lock metadata pid={}",
                parsed.pid
            );
            reader_reads.fetch_add(1, Ordering::Relaxed);
        }
    });

    ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    for _ in 0..60 {
        for record in [
            &long_record,
            &short_record,
            &medium_record,
            &short_record,
            &long_record,
        ] {
            write_lock_owner_bytes(&held, record).unwrap();
        }
    }
    write_lock_owner_bytes(&held, &short_record).unwrap();
    assert_eq!(
        held.metadata().unwrap().len(),
        short_record.len() as u64,
        "set_len trims trailing padding after shrinking write"
    );

    done.store(true, Ordering::Release);
    reader_thread.join().unwrap();
    assert!(reads.load(Ordering::Relaxed) > 0);
    drop(held);
}

#[test]
fn trailing_spaces_from_interrupted_padded_write_parse_cleanly_while_garbage_is_rejected() {
    use std::os::unix::fs::FileExt;

    #[derive(Deserialize)]
    struct Metadata {
        pid: u32,
        proof: HostSessionProof,
    }

    let root = tempdir().unwrap();
    let paths = paths(root.path().join("runtime"));
    prepare_runtime_directory(&paths.directory).unwrap();

    let file = OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .mode(PRIVATE_FILE_MODE)
        .custom_flags(LOCK_OPEN_FLAGS | libc::O_CLOEXEC)
        .open(&paths.lock)
        .unwrap();
    let held = instance::owned_file_lock(file, libc::LOCK_EX | libc::LOCK_NB).unwrap();

    let expected_proof = proof();
    let mut padded = serde_json::to_vec(&serde_json::json!({
        "pid": std::process::id(),
        "proof": expected_proof,
    }))
    .unwrap();
    padded.push(b'\n');
    // Simulate a crash after the padded `write_all_at` and before `set_len`.
    padded.extend_from_slice(b"                ");
    held.write_all_at(&padded, 0).unwrap();

    let mut reader = OpenOptions::new()
        .read(true)
        .custom_flags(LOCK_OPEN_FLAGS | libc::O_CLOEXEC)
        .open(&paths.lock)
        .unwrap();
    let direct: Metadata = read_lock_metadata(&mut reader).unwrap();
    assert_eq!(direct.pid, std::process::id());
    assert_eq!(direct.proof, expected_proof);

    let retried: Metadata = read_lock_metadata_while_held(&mut reader).unwrap();
    assert_eq!(retried.pid, std::process::id());
    assert_eq!(retried.proof, expected_proof);
    assert_eq!(
        locked_owner_pid_at(&paths.socket).unwrap(),
        Some(std::process::id())
    );
    assert!(daemon_process_alive_at(&paths).unwrap());

    // Non-whitespace trailing garbage must still be rejected.
    let garbage = br#"{"pid":7} x"#;
    held.set_len(0).unwrap();
    held.write_all_at(garbage, 0).unwrap();
    reader.seek(SeekFrom::Start(0)).unwrap();
    assert!(matches!(
        read_lock_metadata::<StoredLockMetadata>(&mut reader),
        Err(PlatformError::LockMetadata(error)) if error.is_syntax()
    ));
    assert!(matches!(
        read_lock_metadata_while_held_with::<StoredLockMetadata>(
            &mut reader,
            std::time::Duration::ZERO,
            |_| {}
        ),
        Err(PlatformError::LockMetadata(error)) if error.is_syntax()
    ));
    drop(held);
}

#[test]
fn reader_rides_out_transient_empty_and_syntax_errors_and_preserves_permanent_errors() {
    use std::{os::unix::fs::FileExt, time::Duration};

    let root = tempdir().unwrap();
    let paths = paths(root.path().join("runtime"));
    prepare_runtime_directory(&paths.directory).unwrap();

    let file = OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .mode(PRIVATE_FILE_MODE)
        .custom_flags(LOCK_OPEN_FLAGS | libc::O_CLOEXEC)
        .open(&paths.lock)
        .unwrap();
    let held = instance::owned_file_lock(file, libc::LOCK_EX | libc::LOCK_NB).unwrap();
    let record = serde_json::to_vec(&serde_json::json!({
        "pid": std::process::id(),
        "proof": proof(),
    }))
    .unwrap();
    let mut reader = OpenOptions::new()
        .read(true)
        .custom_flags(LOCK_OPEN_FLAGS | libc::O_CLOEXEC)
        .open(&paths.lock)
        .unwrap();

    // Transiently empty held lock (older version's `set_len(0)` before write).
    let mut retries = 0;
    let stored: StoredLockMetadata =
        read_lock_metadata_while_held_with(&mut reader, Duration::from_secs(5), |_| {
            retries += 1;
            if retries == 1 {
                held.write_all_at(&record, 0).unwrap();
            }
        })
        .unwrap();
    assert_eq!(retries, 1);
    assert_eq!(stored.pid, std::process::id());
    assert!(daemon_process_alive_at(&paths).unwrap());

    // Transient JSON syntax error (partial overwrite from an older version).
    let partial = br#"{"pid":7}trailing"#;
    held.set_len(0).unwrap();
    held.write_all_at(partial, 0).unwrap();
    let mut syntax_retries = 0;
    let stored: StoredLockMetadata =
        read_lock_metadata_while_held_with(&mut reader, Duration::from_secs(5), |_| {
            syntax_retries += 1;
            if syntax_retries == 1 {
                held.set_len(0).unwrap();
                held.write_all_at(&record, 0).unwrap();
            }
        })
        .unwrap();
    assert_eq!(syntax_retries, 1);
    assert_eq!(stored.pid, std::process::id());
    assert_eq!(
        locked_owner_pid_at(&paths.socket).unwrap(),
        Some(std::process::id())
    );

    // Permanently empty or damaged held lock still fails with `LockMetadata`.
    held.set_len(0).unwrap();
    assert!(matches!(
        daemon_process_alive_at(&paths),
        Err(PlatformError::LockMetadata(error)) if error.is_eof()
    ));
    held.write_all_at(partial, 0).unwrap();
    assert!(matches!(
        daemon_process_alive_at(&paths),
        Err(PlatformError::LockMetadata(error)) if error.is_syntax()
    ));

    drop(held);
    assert_eq!(locked_owner_pid_at(&paths.socket).unwrap(), None);
}

#[cfg(feature = "host")]
#[test]
fn reader_rejects_and_retries_valid_json_torn_rewrites_via_digest() {
    use std::{os::unix::fs::FileExt, time::Duration};

    #[derive(Deserialize, Debug, PartialEq, Eq)]
    struct Metadata {
        pid: u32,
        proof: HostSessionProof,
    }

    let root = tempdir().unwrap();
    let paths = paths(root.path().join("runtime"));
    prepare_runtime_directory(&paths.directory).unwrap();

    let file = OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .mode(PRIVATE_FILE_MODE)
        .custom_flags(LOCK_OPEN_FLAGS | libc::O_CLOEXEC)
        .open(&paths.lock)
        .unwrap();
    let held = instance::owned_file_lock(file, libc::LOCK_EX | libc::LOCK_NB).unwrap();

    let long_proof = HostSessionProof {
        host_incarnation: HostIncarnation::new(
            "long-incarnation-0000000000000000000000000000000000000000",
        ),
        ..proof()
    };
    let short_proof = HostSessionProof {
        host_incarnation: HostIncarnation::new("s"),
        ..proof()
    };
    let long_record = lock_owner_bytes(9_999_999, &long_proof, DaemonTurn::FIRST).unwrap();
    let short_record = lock_owner_bytes(42, &short_proof, DaemonTurn::FIRST.next()).unwrap();
    let mut reader = OpenOptions::new()
        .read(true)
        .custom_flags(LOCK_OPEN_FLAGS | libc::O_CLOEXEC)
        .open(&paths.lock)
        .unwrap();

    // Case 1: syntactically valid JSON with a shifted key ("session_id" instead
    // of "host_session_id"), producing serde_json's `is_data()` error.
    let long_text = std::str::from_utf8(&long_record).unwrap();
    let short_text = std::str::from_utf8(&short_record).unwrap();
    let shifted_cut = long_text.find("host_session_id").unwrap();
    let shifted = [&long_record[..shifted_cut], &short_record[shifted_cut..]].concat();
    assert!(
        serde_json::from_slice::<serde_json::Value>(&shifted).is_ok(),
        "shifted tear is syntactically valid JSON: {}",
        String::from_utf8_lossy(&shifted)
    );
    assert!(matches!(
        serde_json::from_slice::<Metadata>(&shifted),
        Err(error) if error.is_data()
    ));
    held.write_all_at(&shifted, 0).unwrap();
    held.set_len(shifted.len() as u64).unwrap();
    let mut retries = 0;
    let parsed: Metadata =
        read_lock_metadata_while_held_with(&mut reader, Duration::from_secs(5), |_| {
            retries += 1;
            if retries == 1 {
                write_lock_owner_bytes(&held, &short_record).unwrap();
            }
        })
        .unwrap();
    assert_eq!(retries, 1);
    assert_eq!(
        parsed,
        Metadata {
            pid: 42,
            proof: short_proof.clone(),
        }
    );

    // Case 2: syntactically valid AND schema-valid JSON mixing `long_record`'s
    // pid/digest with `short_record`'s proof — would parse as `Ok(Metadata)`
    // without digest verification.
    let long_proof_at = long_text.find("\"proof\":").unwrap();
    let short_proof_at = short_text.find("\"proof\":").unwrap();
    let franken = [
        &long_record[..long_proof_at],
        &short_record[short_proof_at..],
    ]
    .concat();
    assert!(
        serde_json::from_slice::<Metadata>(&franken).is_ok(),
        "mixed tear parses as Metadata without digest verification"
    );
    assert!(matches!(
        parse_lock_metadata::<Metadata>(&franken),
        Err(PlatformError::LockMetadata(error)) if error.is_data()
    ));
    held.write_all_at(&franken, 0).unwrap();
    held.set_len(franken.len() as u64).unwrap();
    let mut digest_retries = 0;
    let parsed: Metadata =
        read_lock_metadata_while_held_with(&mut reader, Duration::from_secs(5), |_| {
            digest_retries += 1;
            if digest_retries == 1 {
                write_lock_owner_bytes(&held, &long_record).unwrap();
            }
        })
        .unwrap();
    assert_eq!(digest_retries, 1);
    assert_eq!(
        parsed,
        Metadata {
            pid: 9_999_999,
            proof: long_proof,
        }
    );

    // Case 3: permanently corrupted digest still fails with `LockMetadata`.
    held.write_all_at(&franken, 0).unwrap();
    held.set_len(franken.len() as u64).unwrap();
    assert!(matches!(
        read_lock_metadata_while_held_with::<Metadata>(&mut reader, Duration::ZERO, |_| {}),
        Err(PlatformError::LockMetadata(error)) if error.is_data()
    ));

    // Case 4: a space-padded authenticated record (interrupted shrink before
    // `set_len`) still verifies cleanly, while a record carrying `digest`
    // outside the leading prefix or with a malformed/null value is rejected.
    let mut padded = short_record.clone();
    padded.extend_from_slice(b"                ");
    assert_eq!(
        parse_lock_metadata::<Metadata>(&padded).unwrap(),
        Metadata {
            pid: 42,
            proof: short_proof.clone(),
        }
    );
    for bad_digest in [
        serde_json::to_vec(&serde_json::json!({
            "pid": 42,
            "proof": short_proof,
            "digest": "0".repeat(64),
        }))
        .unwrap(),
        serde_json::to_vec(&serde_json::json!({
            "pid": 42,
            "proof": short_proof,
            "digest": serde_json::Value::Null,
        }))
        .unwrap(),
        serde_json::to_vec(&serde_json::json!({
            "digest": "short",
            "pid": 42,
            "proof": short_proof,
        }))
        .unwrap(),
    ] {
        assert!(matches!(
            parse_lock_metadata::<Metadata>(&bad_digest),
            Err(PlatformError::LockMetadata(error)) if error.is_data()
        ));
    }

    // Case 5: unsigned records (from older versions or during an upgrade
    // overwrite) require two identical consecutive reads while the lock is
    // held; a write between the first and second read causes a retry.
    let unsigned_a = format!(
        r#"{{"pid":42,"proof":{{"host_session_id":"{}","boot_id":"{}","host_incarnation":"{}"}},"turn":2}}"#,
        short_proof.host_session_id.as_str(),
        short_proof.boot_id.as_str(),
        short_proof.host_incarnation.as_str(),
    )
    .into_bytes();
    let unsigned_b = format!(
        r#"{{"pid":77,"proof":{{"host_session_id":"{}","boot_id":"{}","host_incarnation":"{}"}},"turn":3}}"#,
        short_proof.host_session_id.as_str(),
        short_proof.boot_id.as_str(),
        short_proof.host_incarnation.as_str(),
    )
    .into_bytes();
    held.write_all_at(&unsigned_a, 0).unwrap();
    held.set_len(unsigned_a.len() as u64).unwrap();
    let mut confirm_calls = 0;
    let mut unstable_retries = 0;
    let parsed: Metadata = read_lock_metadata_while_held_with_hooks(
        &mut reader,
        Duration::from_secs(5),
        || {
            confirm_calls += 1;
            if confirm_calls == 1 {
                write_lock_owner_bytes(&held, &unsigned_b).unwrap();
            }
        },
        |_| unstable_retries += 1,
    )
    .unwrap();
    assert_eq!(confirm_calls, 2);
    assert_eq!(unstable_retries, 1);
    assert_eq!(parsed.pid, 77);

    // Transition from an unsigned 0.2.20 record to an authenticated record
    // between read 1 and read 2 retries and then accepts the authenticated
    // record in a single read (without a second confirmation read).
    held.write_all_at(&unsigned_a, 0).unwrap();
    held.set_len(unsigned_a.len() as u64).unwrap();
    let mut transition_confirms = 0;
    let mut transition_retries = 0;
    let parsed: Metadata = read_lock_metadata_while_held_with_hooks(
        &mut reader,
        Duration::from_secs(5),
        || {
            transition_confirms += 1;
            if transition_confirms == 1 {
                write_lock_owner_bytes(&held, &short_record).unwrap();
            }
        },
        |_| transition_retries += 1,
    )
    .unwrap();
    assert_eq!(transition_confirms, 1);
    assert_eq!(transition_retries, 1);
    assert_eq!(parsed.pid, 42);

    // Permanent instability when the deadline expires fails with `LockMetadata`.
    held.write_all_at(&unsigned_a, 0).unwrap();
    held.set_len(unsigned_a.len() as u64).unwrap();
    assert!(matches!(
        read_lock_metadata_while_held_with_hooks::<Metadata>(
            &mut reader,
            Duration::ZERO,
            || write_lock_owner_bytes(&held, &unsigned_b).unwrap(),
            |_| {},
        ),
        Err(PlatformError::LockMetadata(error)) if error.is_data()
    ));
    drop(held);
}

#[cfg(feature = "host")]
#[test]
fn lock_records_stay_compatible_with_0_2_19_and_0_2_20_formats() {
    use std::os::unix::fs::FileExt;

    #[derive(Deserialize, Debug, PartialEq, Eq)]
    struct Release0219Reader {
        pid: u32,
        proof: HostSessionProof,
    }

    #[derive(Deserialize, Debug, PartialEq, Eq)]
    struct Release0220Reader {
        pid: u32,
        proof: HostSessionProof,
        turn: DaemonTurn,
    }

    let expected_proof = HostSessionProof {
        host_session_id: HostSessionId::new("00000000-0000-4000-8000-000000000019"),
        boot_id: BootId::new("00000000-0000-4000-8000-000000000020"),
        host_incarnation: HostIncarnation::new("00000000-0000-4000-8000-000000000021"),
    };
    let other_boot = BootId::new("00000000-0000-4000-8000-000000000099");
    let pid = std::process::id();

    // Literal byte formats written by 0.2.19 (no `turn`, no `digest`) and
    // 0.2.20 (`turn`, no `digest`).
    let literal_0219 = format!(
        "{{\"pid\":{pid},\"proof\":{{\"host_session_id\":\"00000000-0000-4000-8000-000000000019\",\"boot_id\":\"00000000-0000-4000-8000-000000000020\",\"host_incarnation\":\"00000000-0000-4000-8000-000000000021\"}}}}\n"
    )
    .into_bytes();
    let literal_0220 = format!(
        "{{\"pid\":{pid},\"proof\":{{\"host_session_id\":\"00000000-0000-4000-8000-000000000019\",\"boot_id\":\"00000000-0000-4000-8000-000000000020\",\"host_incarnation\":\"00000000-0000-4000-8000-000000000021\"}},\"turn\":2}}\n"
    )
    .into_bytes();

    for (label, literal, expected_next_turn, has_turn) in [
        ("0.2.19", &literal_0219, DaemonTurn::FIRST, false),
        (
            "0.2.20",
            &literal_0220,
            DaemonTurn::FIRST.next().next(),
            true,
        ),
    ] {
        let root = tempdir().unwrap();
        let paths = paths(root.path().join(format!("runtime-{label}")));
        prepare_runtime_directory(&paths.directory).unwrap();

        let file = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .mode(PRIVATE_FILE_MODE)
            .custom_flags(LOCK_OPEN_FLAGS | libc::O_CLOEXEC)
            .open(&paths.lock)
            .unwrap();
        let held = instance::owned_file_lock(file, libc::LOCK_EX | libc::LOCK_NB).unwrap();
        held.write_all_at(literal, 0).unwrap();
        held.set_len(literal.len() as u64).unwrap();

        let mut reader = OpenOptions::new()
            .read(true)
            .custom_flags(LOCK_OPEN_FLAGS | libc::O_CLOEXEC)
            .open(&paths.lock)
            .unwrap();

        // All readers accept the literal record while the lock is held.
        let direct: Release0219Reader = read_lock_metadata(&mut reader).unwrap();
        assert_eq!(direct.pid, pid, "{label} direct while held");
        assert_eq!(
            direct.proof, expected_proof,
            "{label} direct proof while held"
        );

        let retried: Release0219Reader = read_lock_metadata_while_held(&mut reader).unwrap();
        assert_eq!(retried.pid, pid, "{label} while_held while held");
        assert_eq!(
            retried.proof, expected_proof,
            "{label} while_held proof while held"
        );

        assert_eq!(
            locked_owner_pid_at(&paths.socket).unwrap(),
            Some(pid),
            "{label} locked_owner_pid_at while held"
        );
        assert!(
            daemon_process_alive_at(&paths).unwrap(),
            "{label} daemon_process_alive_at while held"
        );
        assert_eq!(
            lease_handoff::decode_owner(literal).unwrap(),
            (expected_proof.clone(), pid),
            "{label} decode_owner"
        );
        assert_eq!(
            lease_handoff::recorded_owner(&held).unwrap(),
            (expected_proof.clone(), pid),
            "{label} recorded_owner"
        );
        assert_eq!(
            next_turn(&held, &expected_proof.boot_id),
            expected_next_turn,
            "{label} next_turn"
        );
        assert!(
            lock_recorded_different_boot(&held, &other_boot),
            "{label} lock_recorded_different_boot (different)"
        );
        assert!(
            !lock_recorded_different_boot(&held, &expected_proof.boot_id),
            "{label} lock_recorded_different_boot (same)"
        );
        if has_turn {
            // `stand_in_for_daemon` accepts a 0.2.20 record, preserves its
            // proof and turn, and writes back an authenticated record.
            stand_in_for_daemon(&held).unwrap();
            let rewritten = lease_handoff::read_owner_bytes(&held).unwrap();
            assert!(rewritten.starts_with(LOCK_DIGEST_PREFIX));
            let stood_in: Release0220Reader = parse_lock_metadata(&rewritten).unwrap();
            assert_eq!(stood_in.pid, pid);
            assert_eq!(stood_in.proof, expected_proof);
            assert_eq!(stood_in.turn, DaemonTurn::FIRST.next());
            // Restore the literal 0.2.20 bytes before releasing the lock.
            held.write_all_at(literal, 0).unwrap();
            held.set_len(literal.len() as u64).unwrap();
        }

        // Release the lock and verify readers still accept the literal record.
        drop(held);
        reader.seek(SeekFrom::Start(0)).unwrap();
        let direct_free: Release0219Reader = read_lock_metadata(&mut reader).unwrap();
        assert_eq!(direct_free.pid, pid, "{label} direct after free");
        assert_eq!(
            direct_free.proof, expected_proof,
            "{label} direct proof after free"
        );

        let retried_free: Release0219Reader = read_lock_metadata_while_held(&mut reader).unwrap();
        assert_eq!(retried_free.pid, pid, "{label} while_held after free");
        assert_eq!(
            retried_free.proof, expected_proof,
            "{label} while_held proof after free"
        );

        assert_eq!(
            locked_owner_pid_at(&paths.socket).unwrap(),
            None,
            "{label} locked_owner_pid_at after free"
        );
        assert!(
            !daemon_process_alive_at(&paths).unwrap(),
            "{label} daemon_process_alive_at after free"
        );
        assert_eq!(
            lease_handoff::recorded_owner(&reader).unwrap(),
            (expected_proof.clone(), pid),
            "{label} recorded_owner after free"
        );
        assert_eq!(
            next_turn(&reader, &expected_proof.boot_id),
            expected_next_turn,
            "{label} next_turn after free"
        );
        assert!(
            lock_recorded_different_boot(&reader, &other_boot),
            "{label} lock_recorded_different_boot after free"
        );
    }

    // Reverse compatibility: the 0.2.19 and 0.2.20 reader structs both accept
    // the new digest-prefixed record written by `lock_owner_bytes`.
    let turn = DaemonTurn::FIRST.next();
    let new_record = lock_owner_bytes(pid, &expected_proof, turn).unwrap();
    assert!(new_record.starts_with(LOCK_DIGEST_PREFIX));
    let as_0219: Release0219Reader = serde_json::from_slice(&new_record).unwrap();
    assert_eq!(
        as_0219,
        Release0219Reader {
            pid,
            proof: expected_proof.clone(),
        }
    );
    let as_0220: Release0220Reader = serde_json::from_slice(&new_record).unwrap();
    assert_eq!(
        as_0220,
        Release0220Reader {
            pid,
            proof: expected_proof,
            turn,
        }
    );
}

#[cfg(feature = "host")]
#[test]
fn first_this_boot_survives_crash_before_epoch_is_settled() {
    let root = tempdir().unwrap();
    let paths = paths(root.path().join("runtime"));
    let boot_a = HostSessionProof {
        boot_id: BootId::new("00000000-0000-4000-8000-00000000000a"),
        ..proof()
    };
    let boot_b = HostSessionProof {
        boot_id: BootId::new("00000000-0000-4000-8000-00000000000b"),
        ..proof()
    };

    // First start crashes before `open_instance_epoch` settles the boot epoch.
    let lease1 = HostLease::acquire(&paths, &boot_a).unwrap();
    assert!(lease1.first_this_boot());
    drop(lease1);

    // Retry on the same boot still sees `first_this_boot == true` until settled.
    let lease2 = HostLease::acquire(&paths, &boot_a).unwrap();
    assert!(lease2.first_this_boot());
    settle_boot_epoch(&paths.directory);
    drop(lease2);

    // Subsequent start on the same boot sees `first_this_boot == false`.
    let lease3 = HostLease::acquire(&paths, &boot_a).unwrap();
    assert!(!lease3.first_this_boot());
    drop(lease3);

    // A new boot in a persistent runtime directory detects the boot change and
    // preserves `first_this_boot` across a pre-settle crash too.
    let lease4 = HostLease::acquire(&paths, &boot_b).unwrap();
    assert!(lease4.first_this_boot());
    drop(lease4);

    let lease5 = HostLease::acquire(&paths, &boot_b).unwrap();
    assert!(lease5.first_this_boot());
    settle_boot_epoch(&paths.directory);
    drop(lease5);

    let lease6 = HostLease::acquire(&paths, &boot_b).unwrap();
    assert!(!lease6.first_this_boot());
    drop(lease6);
}

#[cfg(feature = "host")]
#[test]
fn older_daemon_lock_without_pending_marker_is_not_first_this_boot() {
    let root = tempdir().unwrap();
    let paths = paths(root.path().join("runtime"));
    prepare_runtime_directory(&paths.directory).unwrap();

    let mut dead = std::process::Command::new("true").spawn().unwrap();
    let dead_pid = dead.id();
    assert!(dead.wait().unwrap().success());

    let boot_a = HostSessionProof {
        boot_id: BootId::new("00000000-0000-4000-8000-00000000000a"),
        ..proof()
    };
    fs::write(
        &paths.lock,
        lock_owner_bytes(dead_pid, &boot_a, DaemonTurn::FIRST).unwrap(),
    )
    .unwrap();
    fs::set_permissions(&paths.lock, fs::Permissions::from_mode(PRIVATE_FILE_MODE)).unwrap();

    let lease = HostLease::acquire(&paths, &boot_a).unwrap();
    assert!(!lease.first_this_boot());
    drop(lease);
}

#[cfg(feature = "host")]
#[test]
fn maintenance_before_first_daemon_preserves_first_this_boot() {
    let root = tempdir().unwrap();
    let same_boot = paths(root.path().join("same-boot"));
    drop(HostLease::acquire_for_maintenance(&same_boot).unwrap());

    let mut current = proof();
    current.boot_id = read_boot_id().unwrap();
    let lease = HostLease::acquire(&same_boot, &current).unwrap();
    assert!(lease.first_this_boot());
    settle_boot_epoch(&same_boot.directory);
    drop(lease);

    let second = HostLease::acquire(&same_boot, &current).unwrap();
    assert!(!second.first_this_boot());
    drop(second);

    // A reboot in a persistent runtime directory after maintenance created a
    // 0-byte `cagentsd.lock` also preserves `first_this_boot` across a crash.
    let rebooted = paths(root.path().join("rebooted"));
    drop(HostLease::acquire_for_maintenance(&rebooted).unwrap());
    let next_boot = HostSessionProof {
        boot_id: BootId::new("00000000-0000-4000-8000-00000000000c"),
        ..proof()
    };
    let lease1 = HostLease::acquire(&rebooted, &next_boot).unwrap();
    assert!(lease1.first_this_boot());
    drop(lease1);

    let lease2 = HostLease::acquire(&rebooted, &next_boot).unwrap();
    assert!(lease2.first_this_boot());
    settle_boot_epoch(&rebooted.directory);
    drop(lease2);

    let lease3 = HostLease::acquire(&rebooted, &next_boot).unwrap();
    assert!(!lease3.first_this_boot());
    drop(lease3);
}

#[cfg(feature = "host")]
#[test]
fn acquire_again_is_first_this_boot_only_while_pending_marker_matches_boot() {
    let root = tempdir().unwrap();
    let paths = paths(root.path().join("runtime"));
    let boot_a = HostSessionProof {
        boot_id: BootId::new("00000000-0000-4000-8000-00000000000a"),
        ..proof()
    };
    let boot_b = HostSessionProof {
        boot_id: BootId::new("00000000-0000-4000-8000-00000000000b"),
        ..proof()
    };

    // First daemon starts, hands its lease copy to the supervisor, and ends
    // before settling the boot epoch.
    let mut lease1 = HostLease::acquire(&paths, &boot_a).unwrap();
    assert!(lease1.first_this_boot());
    let kept = lease1.copy().unwrap();
    lease1.shared_handoff = true;
    drop(lease1);

    // Supervised restart on the same boot sees `first_this_boot == true`
    // because the pending marker for `boot_a` is still present.
    let mut lease2 = HostLease::acquire_again(&paths, &boot_a, kept.try_clone().unwrap()).unwrap();
    assert!(lease2.first_this_boot());
    assert_eq!(lease2.turn(), Some(DaemonTurn::FIRST.next()));
    settle_boot_epoch(&paths.directory);
    lease2.shared_handoff = true;
    drop(lease2);

    // Once settled, a supervised restart is no longer first of this boot.
    let mut lease3 = HostLease::acquire_again(&paths, &boot_a, kept.try_clone().unwrap()).unwrap();
    assert!(!lease3.first_this_boot());
    lease3.shared_handoff = true;
    drop(lease3);

    // A pending marker naming a different boot does not make `acquire_again`
    // report `first_this_boot`.
    record_boot_epoch_pending(&paths.directory, &boot_b.boot_id).unwrap();
    let mut lease4 = HostLease::acquire_again(&paths, &boot_a, kept.try_clone().unwrap()).unwrap();
    assert!(!lease4.first_this_boot());
    lease4.shared_handoff = true;
    drop(lease4);

    // Only a pending marker matching the acquiring proof's boot grants
    // `first_this_boot` across an inherited supervisor handoff.
    let lease5 = HostLease::acquire_again(&paths, &boot_b, kept).unwrap();
    assert!(lease5.first_this_boot());
    drop(lease5);
}
