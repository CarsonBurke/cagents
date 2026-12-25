//! Daemon ownership transfer and recovery, independent of window reopening.
use super::*;

const SOURCE_RESUMED: &str = "The background service is running again, so the update was stopped. Your windows will reopen with their saved panes; retry the update when you are ready.";
const ANOTHER_SERVICE: &str = "Another background service started during the update; nothing was lost. Run `cagents daemon status`, then retry.";
const SERVICE_BUSY: &str = "Another background service started during the update and has running chats or terminals. It was kept running; nothing was lost. Run `cagents daemon status`, then retry.";
pub(super) const SERVICE_NOT_STOPPED: &str = "The background service could not finish stopping. Your saved panes were kept. Run `cagents daemon status`, then retry.";

pub(super) fn wait_daemon_stopped(
    paths: crate::daemon::RuntimePaths,
    source: crate::daemon::lease_handoff::HandoffSource,
    state: &Path,
    job: &mut UpdateJob,
) -> Result<crate::daemon::lease_handoff::LeaseHandoff, UpdateError> {
    let proof = source.proof.clone();
    wait_with_observers(
        paths,
        source,
        state,
        job,
        |paths| {
            // A successful authenticated handshake means shutdown was abandoned.
            // A shutting-down daemon rejects Connect with host_shutting_down.
            source_answered(source::Client::connect(&paths.socket), &proof)
        },
        stop_empty_contender,
        SOURCE_EXIT_AFTER_RELEASE,
    )
}

/// How long a source that released its lease may take to finish exiting.
/// A daemon unlocks its lease, records its exit and then tears its process
/// down; successor store maintenance refuses until that process is gone.
const SOURCE_EXIT_AFTER_RELEASE: Duration = Duration::from_secs(10);

fn source_answered(
    reply: Result<source::Client, crate::control::ControlError>,
    expected: &crate::model::HostSessionProof,
) -> bool {
    reply.is_ok_and(|client| client.proof() == expected)
}

/// Every exit from the observer loop cancels and joins its lock waiter before
/// recovery can launch a daemon. Dropping an unjoined thread would leave a
/// hidden lock contender after an abandoned handoff.
struct LeaseWaiter {
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Drop for LeaseWaiter {
    fn drop(&mut self) {
        self.cancelled
            .store(true, std::sync::atomic::Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn wait_with_observers(
    paths: crate::daemon::RuntimePaths,
    source: crate::daemon::lease_handoff::HandoffSource,
    state: &Path,
    job: &mut UpdateJob,
    mut serving: impl FnMut(&crate::daemon::RuntimePaths) -> bool,
    mut stop_contender: impl FnMut(&crate::daemon::RuntimePaths, i32) -> Result<(), UpdateError>,
    exit_after_release: Duration,
) -> Result<crate::daemon::lease_handoff::LeaseHandoff, UpdateError> {
    use crate::daemon::lease_handoff::{LeaseHandoff, holder_pid};
    use std::sync::mpsc::{self, RecvTimeoutError};
    const WAITING: &str = "Waiting for the background service to save its panes";
    let (sender, receiver) = mpsc::sync_channel(1);
    let waiting_paths = paths.clone();
    let pid = source.pid;
    let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let waiting_cancelled = cancelled.clone();
    let waiter = thread::Builder::new()
        .name("daemon-lease-handoff".into())
        .spawn(move || {
            let _ = sender.send(LeaseHandoff::wait_cancellable(
                &waiting_paths,
                pid,
                &waiting_cancelled,
            ));
        })?;
    let _waiter = LeaseWaiter {
        cancelled,
        thread: Some(waiter),
    };
    let mut last_progress = Instant::now();
    let mut source_exited_at = None;
    let mut contenders = 0;
    let mut stopping = None;
    loop {
        match receiver.recv_timeout(Duration::from_millis(100)) {
            Ok(result) => {
                let lease = result
                    .and_then(|lease| {
                        lease.ok_or_else(|| {
                            io::Error::other("background service lease waiter cancelled").into()
                        })
                    })
                    .map_err(|error| {
                        eprintln!("Could not acquire background service descriptor: {error}");
                        invalid(SERVICE_NOT_STOPPED)
                    })?;
                // The lease is free while the source is still exiting. Hand
                // it on only once the pinned process has gone, so the
                // successor's store maintenance never sees a live source.
                if !source.exited_within(exit_after_release)? {
                    eprintln!(
                        "Source {pid} released the background service descriptor but did not exit within {}s",
                        exit_after_release.as_secs()
                    );
                    return Err(invalid(SERVICE_NOT_STOPPED));
                }
                return Ok(lease);
            }
            Err(RecvTimeoutError::Disconnected) => {
                eprintln!("Background service descriptor waiter exited unexpectedly");
                return Err(invalid(SERVICE_NOT_STOPPED));
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
        let exited = source.exited()?;
        if !exited && serving(&paths) && !source.exited()? {
            return Err(invalid(SOURCE_RESUMED));
        }
        // Older clients can win the kernel waiter wakeup. Their own CLI does
        // the inventory/empty check and conditional shutdown in one operation;
        // never signal a numeric PID or assume that a new daemon owns nothing.
        if let Some(holder) = holder_pid(&paths)?
            && holder > 1
            && holder != std::process::id() as i32
            && holder != source.pid as i32
            && Some(holder) != source.locker_pid
            && stopping != Some(holder)
        {
            eprintln!("Background service handoff contender {holder}, source {pid}");
            contenders += 1;
            if contenders > 3 {
                return Err(invalid(ANOTHER_SERVICE));
            }
            stop_contender(&paths, holder)?;
            stopping = Some(holder);
            // Give this service a bounded opportunity to release the lock.
            source_exited_at = Some(Instant::now());
        }
        if exited
            && source_exited_at.get_or_insert_with(Instant::now).elapsed() >= Duration::from_secs(5)
        {
            eprintln!(
                "Source {pid} exited without releasing the background service descriptor; holder {:?}",
                holder_pid(&paths)?
            );
            return Err(invalid(SERVICE_NOT_STOPPED));
        }
        if last_progress.elapsed() >= Duration::from_secs(15) {
            eprintln!("{WAITING}");
            set_phase(state, job, UpdatePhase::Installing, WAITING)?;
            last_progress = Instant::now();
        }
    }
}

fn stop_empty_contender(
    paths: &crate::daemon::RuntimePaths,
    holder: i32,
) -> Result<(), UpdateError> {
    stop_contender_with(
        paths,
        holder,
        Path::new("/proc"),
        || crate::daemon::running_executable_at(paths),
        empty_inventory,
    )
}

fn stop_contender_with(
    paths: &crate::daemon::RuntimePaths,
    holder: i32,
    proc_root: &Path,
    mut executable: impl FnMut() -> Result<Option<PathBuf>, crate::daemon::PlatformError>,
    mut inventory: impl FnMut(&Path, Duration) -> Result<bool, UpdateError>,
) -> Result<(), UpdateError> {
    // Discovery is advisory. Once the contender is known, check its own
    // descriptor so a missed /proc/locks row cannot report a departure.
    let still_owns = || crate::daemon::lease_handoff::holder_still_owns(paths, holder, proc_root);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if !still_owns()? {
            return Ok(());
        }
        // A just-started daemon owns the lock before either its metadata or
        // socket is ready. Allow that startup to settle before inspecting it.
        if let Ok(Some(binary)) = executable() {
            let cli = binary.with_file_name(crate::companion::Product::Cli.file_name());
            match inventory(&cli, deadline.saturating_duration_since(Instant::now())) {
                Ok(false) => return Err(invalid(SERVICE_BUSY)),
                Ok(true) => {
                    if !still_owns()? {
                        return Ok(());
                    }
                    if stop_empty_service(&cli, deadline.saturating_duration_since(Instant::now()))
                        .is_ok()
                    {
                        return Ok(());
                    }
                    // Inventory can change after preflight. Read it again;
                    // --require-empty itself never ends those new sessions.
                }
                Err(error) => eprintln!("Contender inventory not ready: {error}"),
            }
        }
        if Instant::now() >= deadline {
            return Err(invalid(ANOTHER_SERVICE));
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn empty_inventory(cli: &Path, timeout: Duration) -> Result<bool, UpdateError> {
    let mut command = Command::new(cli);
    command.args(["--json", "daemon", "preflight"]);
    crate::install_guard::sanitize_child_environment(&mut command);
    unsafe { command.pre_exec(crate::daemon::seal_inherited_descriptors) };
    let output = bounded_command(
        &mut command,
        "Checking the other background service",
        SMALL_ASSET_LIMIT,
        timeout,
        &CancellationToken::new(),
    )?;
    let reply: serde_json::Value = read_json(output)?;
    if reply["ok"] != true || reply["command"] != "daemon.preflight" {
        return Err(invalid(
            "The other service did not say which chats and terminals it runs",
        ));
    }
    let live = reply["data"]["capability"]["live_terminals"]
        .as_u64()
        .ok_or_else(|| {
            invalid("The other service did not say which chats and terminals it runs")
        })?;
    Ok(live == 0)
}

fn stop_empty_service(cli: &Path, timeout: Duration) -> Result<(), UpdateError> {
    let mut command = Command::new(cli);
    command.args(["--json", "daemon", "stop", "--require-empty"]);
    crate::install_guard::sanitize_child_environment(&mut command);
    unsafe { command.pre_exec(crate::daemon::seal_inherited_descriptors) };
    let output = bounded_command(
        &mut command,
        "Checking and stopping the other background service",
        SMALL_ASSET_LIMIT,
        timeout,
        &CancellationToken::new(),
    )
    .map_err(|error| {
        eprintln!("Contender empty-service shutdown failed: {error}");
        invalid(SERVICE_BUSY)
    })?;
    let reply: serde_json::Value = read_json(output).map_err(|error| {
        eprintln!("Contender shutdown reply invalid: {error}");
        invalid(ANOTHER_SERVICE)
    })?;
    if reply["ok"] != true
        || reply["command"] != "daemon.stop"
        || !(reply["data"]["state"] == "already_stopped"
            || (reply["data"]["outcome"] == "accepted"
                && reply["data"]["live_terminals_before"] == 0))
    {
        eprintln!("Contender did not confirm an empty shutdown: {reply}");
        return Err(invalid(SERVICE_BUSY));
    }
    Ok(())
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
mod tests {
    use super::*;
    use crate::daemon::{RuntimePaths, lease_handoff::HandoffSource};
    use std::io::BufRead;
    use std::os::unix::fs::PermissionsExt;

    struct Service(std::process::Child);
    impl Drop for Service {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn service(root: &Path, paths: &RuntimePaths) -> (Service, HandoffSource) {
        fs::create_dir_all(&paths.directory).unwrap();
        fs::set_permissions(&paths.directory, fs::Permissions::from_mode(0o700)).unwrap();
        let proof = crate::model::HostSessionProof {
            host_session_id: crate::model::HostSessionId::new("handoff-fixture"),
            boot_id: crate::daemon::read_boot_id().unwrap(),
            host_incarnation: crate::model::HostIncarnation::new("handoff-fixture"),
        };
        let mut child = Service(
            Command::new("python3")
                .args([
                    "-c",
                    r#"
import fcntl, json, os, sys, time
from pathlib import Path
lock = open(sys.argv[1], 'w+')
os.chmod(sys.argv[1], 0o600)
fcntl.flock(lock, fcntl.LOCK_EX)
json.dump({'pid':os.getpid(), 'proof':json.loads(sys.argv[2])}, lock)
lock.flush()
print('ready', flush=True)
while not Path(sys.argv[3]).exists(): time.sleep(.005)
# A daemon unlocks its lease before its process finishes exiting.
fcntl.flock(lock, fcntl.LOCK_UN)
while Path(sys.argv[3] + '.linger').exists(): time.sleep(.005)
"#,
                ])
                .arg(&paths.lock)
                .arg(serde_json::to_string(&proof).unwrap())
                .arg(root.join("release"))
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut ready = String::new();
        io::BufReader::new(child.0.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        assert_eq!(ready.trim(), "ready");
        let source = HandoffSource::pin(paths, &proof).unwrap();
        assert_eq!(source.locker_pid, Some(child.0.id() as i32));
        (child, source)
    }

    fn fixture(root: &Path) -> (RuntimePaths, UpdateJob) {
        let directory = root.join("daemon");
        (
            RuntimePaths {
                socket: directory.join(crate::terminal_ipc::SOCKET_FILE_NAME),
                lock: directory.join("cagentsd.lock"),
                directory,
            },
            UpdateJob {
                id: uuid::Uuid::new_v4().to_string(),
                version: "new".into(),
                phase: UpdatePhase::Installing,
                message: String::new(),
                log_path: root.join("worker.log"),
                confirmation: None,
                refusal: None,
                in_flight: Vec::new(),
                recorded_by: None,
            },
        )
    }

    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "self-update is Linux-only: it relies on memfd seals and /proc"
    )]
    fn source_that_answers_again_ends_update_without_waiting_for_its_exit() {
        if !crate::daemon::isolated_handoff_coordinator() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let (paths, mut job) = fixture(root.path());
        let (mut source_service, source) = service(root.path(), &paths);
        let result = wait_with_observers(
            paths.clone(),
            source,
            root.path(),
            &mut job,
            |_| true,
            |_, _| panic!("the original daemon must not be stopped"),
            Duration::from_secs(5),
        );
        assert_eq!(result.err().unwrap().to_string(), SOURCE_RESUMED);
        assert!(source_service.0.try_wait().unwrap().is_none());
        assert!(crate::daemon::HostLease::is_held(&paths).unwrap());
        // Returning already cancelled and joined the waiter while the source
        // still held its lock. Releasing it cannot wake a forgotten contender.
        fs::write(root.path().join("release"), b"exit").unwrap();
        assert!(source_service.0.wait().unwrap().success());
    }

    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "self-update is Linux-only: it relies on memfd seals and /proc"
    )]
    fn lease_is_handed_over_only_after_the_releasing_source_exits() {
        if !crate::daemon::isolated_handoff_coordinator() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let (paths, mut job) = fixture(root.path());
        let (mut source_service, source) = service(root.path(), &paths);
        let linger = root.path().join("release.linger");
        fs::write(&linger, b"").unwrap();
        // The source unlocks its lease and keeps running, as a daemon does
        // while it records its exit and tears its process down.
        fs::write(root.path().join("release"), b"exit").unwrap();
        while crate::daemon::HostLease::is_held(&paths).unwrap() {
            thread::sleep(Duration::from_millis(5));
        }
        let finish = thread::spawn(move || {
            thread::sleep(Duration::from_millis(300));
            fs::remove_file(linger).unwrap();
        });
        let lease = wait_with_observers(
            paths.clone(),
            source,
            root.path(),
            &mut job,
            |_| false,
            |_, _| panic!("the original daemon must not be stopped"),
            Duration::from_secs(5),
        )
        .unwrap();
        // Successor store maintenance refuses a recorded daemon that is still
        // running, so the handoff must not complete before the source exits.
        assert!(source_service.0.try_wait().unwrap().is_some());
        finish.join().unwrap();
        assert!(crate::daemon::HostLease::is_held(&paths).unwrap());
        drop(lease);
    }

    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "self-update is Linux-only: it relies on memfd seals and /proc"
    )]
    fn source_exiting_during_successful_probe_is_not_reported_as_resumed() {
        if !crate::daemon::isolated_handoff_coordinator() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let (paths, mut job) = fixture(root.path());
        let (mut source_service, source) = service(root.path(), &paths);
        let lease = wait_with_observers(
            paths.clone(),
            source,
            root.path(),
            &mut job,
            |_| {
                fs::write(root.path().join("release"), b"exit").unwrap();
                assert!(source_service.0.wait().unwrap().success());
                true
            },
            |_, _| panic!("the original daemon must not be stopped"),
            Duration::from_secs(5),
        )
        .unwrap();
        assert!(crate::daemon::HostLease::is_held(&paths).unwrap());
        drop(lease);
        assert!(!crate::daemon::HostLease::is_held(&paths).unwrap());
    }

    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "self-update is Linux-only: it relies on memfd seals and /proc"
    )]
    fn empty_rival_is_stopped_and_handoff_retried_but_live_rival_is_preserved() {
        if !crate::daemon::isolated_handoff_coordinator() {
            return;
        }
        for busy in [false, true] {
            // Keep the lease on the host filesystem even when the build gate
            // puts TMPDIR in tmpfs: Btrfs must exercise holder discovery here.
            let root = tempfile::tempdir_in("/var/tmp").unwrap();
            let (paths, mut job) = fixture(root.path());
            let source_root = root.path().join("source");
            fs::create_dir(&source_root).unwrap();
            let (mut original, source) = service(&source_root, &paths);
            fs::write(source_root.join("release"), b"exit").unwrap();
            assert!(original.0.wait().unwrap().success());
            // Acquire before starting the waiter, making the older-client win
            // deterministic rather than relying on scheduler wakeup ordering.
            let (mut rival, _) = service(root.path(), &paths);
            let holder = rival.0.id();
            // Discovery still uses the real lock index. Once the updater knows
            // the holder, omit the index row and expose only its real descriptors.
            let proc_root = root.path().join("proc");
            fs::create_dir(&proc_root).unwrap();
            fs::write(proc_root.join("locks"), b"").unwrap();
            std::os::unix::fs::symlink(
                Path::new("/proc").join(holder.to_string()),
                proc_root.join(holder.to_string()),
            )
            .unwrap();
            let metadata = fs::symlink_metadata(&paths.lock).unwrap();
            assert_eq!(
                crate::flock::holder_pid(&proc_root, &metadata).unwrap(),
                None
            );
            let cli = root.path().join("cagents");
            fs::write(&cli, format!(r#"#!/usr/bin/python3
import json, pathlib, sys
if sys.argv[1:] == ['--json','daemon','preflight']:
    pathlib.Path({release}+'.preflight').touch()
    print(json.dumps({{'ok':True,'command':'daemon.preflight','data':{{'capability':{{'live_terminals':int({busy})}}}}}}))
    sys.exit(0)
assert sys.argv[1:] == ['--json','daemon','stop','--require-empty']
if {busy}: sys.exit(4)
pathlib.Path({release}).write_text('empty checked; stop')
print(json.dumps({{'ok':True,'command':'daemon.stop','data':{{'outcome':'accepted','live_terminals_before':0,'termination_requested':True}}}}))
"#, busy = if busy { "True" } else { "False" }, release = serde_json::to_string(&root.path().join("release")).unwrap())).unwrap();
            fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
            let mut resolve_attempts = 0;
            let mut inventory_attempts = 0;
            let result = wait_with_observers(
                paths.clone(),
                source,
                root.path(),
                &mut job,
                |_| false,
                |_, holder| {
                    assert_eq!(holder, rival.0.id() as i32);
                    stop_contender_with(
                        &paths,
                        holder,
                        &proc_root,
                        || {
                            resolve_attempts += 1;
                            if resolve_attempts < 3 {
                                return Ok(None); // Lock acquired; metadata not published yet.
                            }
                            Ok(Some(cli.with_file_name("cagentsd")))
                        },
                        |cli, timeout| {
                            inventory_attempts += 1;
                            // Model two failed replies without scheduling two
                            // extra processes inside the production deadline.
                            if inventory_attempts < 3 {
                                return Err(invalid("the fixture listener is still starting"));
                            }
                            empty_inventory(cli, timeout)
                        },
                    )
                },
                Duration::from_secs(5),
            );
            if busy {
                assert_eq!(
                    result.err().expect("the live rival was kept").to_string(),
                    SERVICE_BUSY
                );
                assert!(rival.0.try_wait().unwrap().is_none());
                assert!(!root.path().join("release").exists());
            } else {
                let lease = result.expect("the handoff continued after the empty rival stopped");
                assert!(rival.0.wait().unwrap().success());
                assert!(crate::daemon::HostLease::is_held(&paths).unwrap());
                assert!(
                    !crate::daemon::lease_handoff::holder_still_owns(
                        &paths,
                        holder as i32,
                        &proc_root,
                    )
                    .unwrap(),
                    "the old PID cannot authorize a stop after the lease has moved"
                );
                drop(lease);
            }
            assert_eq!(resolve_attempts, 5);
            assert_eq!(inventory_attempts, 3);
            assert!(root.path().join("release.preflight").is_file());
        }
    }

    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "self-update is Linux-only: it relies on memfd seals and /proc"
    )]
    fn only_the_pinned_source_handshake_ends_wait_with_original_service_running() {
        if !crate::daemon::isolated_handoff_coordinator() {
            return;
        }
        use crate::terminal_ipc::{
            ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ServerEnvelope, ServerMessage,
            ServerResponse, read_frame, write_frame,
        };

        for matches_source in [true, false] {
            let root = tempfile::tempdir().unwrap();
            let (paths, mut job) = fixture(root.path());
            fs::create_dir(&paths.directory).unwrap();
            fs::set_permissions(&paths.directory, fs::Permissions::from_mode(0o700)).unwrap();
            let proof = crate::model::HostSessionProof {
                host_session_id: crate::model::HostSessionId::new("resumed-source"),
                boot_id: crate::daemon::read_boot_id().unwrap(),
                host_incarnation: crate::model::HostIncarnation::new("resumed-source"),
            };
            let lock = OpenOptions::new()
                .create_new(true)
                .read(true)
                .write(true)
                .mode(0o600)
                .open(&paths.lock)
                .unwrap();
            assert_eq!(
                unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
                0
            );
            serde_json::to_writer(
                &lock,
                &serde_json::json!({
                    "pid": std::process::id(), "proof": &proof,
                }),
            )
            .unwrap();
            let source = HandoffSource::pin(&paths, &proof).unwrap();
            assert!(!source.exited().unwrap());
            let proof = if matches_source {
                proof
            } else {
                let changed = crate::model::HostSessionProof {
                    host_incarnation: crate::model::HostIncarnation::new("different-incarnation"),
                    ..proof
                };
                lock.set_len(0).unwrap();
                use std::io::{Seek, SeekFrom};
                (&lock).seek(SeekFrom::Start(0)).unwrap();
                serde_json::to_writer(
                    &lock,
                    &serde_json::json!({"pid": std::process::id(), "proof": &changed}),
                )
                .unwrap();
                changed
            };
            let server_lock = lock.try_clone().unwrap();
            let (release_server_lock, release_lock) = std::sync::mpsc::channel();
            let listener = crate::descriptor::bind(&paths.socket).unwrap();
            listener.set_nonblocking(true).unwrap();
            let server = thread::spawn(move || {
                // Source discovery and its fresh authenticated handshake are
                // separate connections, both handled by this still-running owner.
                for _ in 0..2 {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    let mut stream = loop {
                        match crate::descriptor::accept(&listener) {
                            Ok((stream, _)) => break stream,
                            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                                assert!(Instant::now() < deadline, "source probe never connected");
                                thread::sleep(Duration::from_millis(5));
                            }
                            Err(error) => panic!("source accept: {error}"),
                        }
                    };
                    stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    stream
                        .set_write_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    let connect: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
                    assert!(matches!(connect.request, ClientRequest::Connect { .. }));
                    write_frame(
                        &mut stream,
                        &ServerEnvelope {
                            version: PROTOCOL_VERSION,
                            request_id: Some(connect.request_id),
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
                }
                // Prevent a concurrent fork from keeping this fixture listener live.
                crate::daemon::shut_down_test_listener(listener);
                if !matches_source {
                    release_lock.recv_timeout(Duration::from_secs(5)).unwrap();
                    assert_eq!(
                        unsafe { libc::flock(server_lock.as_raw_fd(), libc::LOCK_UN) },
                        0
                    );
                }
            });
            let result = if matches_source {
                wait_daemon_stopped(paths.clone(), source, root.path(), &mut job)
            } else {
                let expected = source.proof.clone();
                wait_with_observers(
                    paths.clone(),
                    source,
                    root.path(),
                    &mut job,
                    |paths| {
                        let connected = source::Client::connect(&paths.socket).unwrap();
                        let answered = source_answered(Ok(connected), &expected);
                        release_server_lock.send(()).unwrap();
                        answered
                    },
                    stop_empty_contender,
                    // This test process is the pinned source: it releases
                    // the lock but cannot exit.
                    Duration::from_millis(200),
                )
            };
            server.join().unwrap();
            if matches_source {
                assert_eq!(result.err().unwrap().to_string(), SOURCE_RESUMED);
            } else {
                // A successful, authenticated Connected for another incarnation
                // must not be mistaken for the pinned source resuming. Its
                // lock was released, but the pinned process never exited.
                assert_eq!(result.err().unwrap().to_string(), SERVICE_NOT_STOPPED);
            }
            assert_eq!(
                crate::daemon::HostLease::is_held(&paths).unwrap(),
                matches_source
            );
            // The source is this test process: it kept its exact lease throughout
            // the cancelled update and was never signalled or asked to stop.
            assert_eq!(
                unsafe { libc::fcntl(lock.as_raw_fd(), libc::F_GETFD) } & libc::FD_CLOEXEC,
                libc::FD_CLOEXEC
            );
            // Release explicitly so copies inherited by concurrent test forks do
            // not extend the fixture lifetime. The waiter was already joined.
            assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_UN) }, 0);
        }
    }

    #[test]
    fn only_a_successful_matching_source_handshake_can_end_wait() {
        use crate::control::ControlError;
        use crate::terminal_ipc::ProtocolErrorCode;

        let proof = crate::model::HostSessionProof {
            host_session_id: crate::model::HostSessionId::new("source"),
            boot_id: crate::daemon::read_boot_id().unwrap(),
            host_incarnation: crate::model::HostIncarnation::new("source"),
        };
        for error in [
            ControlError::Remote {
                code: ProtocolErrorCode::InvalidRequest,
                message: "Shutdown was abandoned".into(),
                retryable: false,
            },
            ControlError::ConnectionRejected {
                code: ProtocolErrorCode::InvalidRequest,
                message: "Please reconnect".into(),
                retryable: true,
            },
            ControlError::UnexpectedMessage {
                expected: "the connect response",
                actual: "terminal_created",
            },
            ControlError::UnexpectedMessage {
                expected: "the connect response",
                actual: "host_shutting_down",
            },
            ControlError::ConnectionClosed,
            ControlError::Connect(io::Error::from(io::ErrorKind::NotFound)),
            ControlError::Connect(io::Error::from(io::ErrorKind::ConnectionRefused)),
        ] {
            assert!(!source_answered(Err(error), &proof));
        }
    }
}
