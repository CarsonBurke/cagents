use super::*;
use crate::test_fixture::write_script;

#[test]
fn a_name_no_device_is_saved_under_is_told_with_those_that_are() {
    let device = |name: &str| Device {
        name: name.into(),
        host: name.into(),
        executable: DEFAULT_EXECUTABLE.into(),
    };
    assert_eq!(
        not_saved_among(
            "lbaa",
            &[device("studio"), device("lab")],
            "/c/devices.json"
        ),
        "No saved device is named \"lbaa\". Saved: lab, studio. Add one with “Connect to a device” in the app, or to /c/devices.json."
    );
    assert_eq!(
        not_saved_among("lab", &[], "/c/devices.json"),
        "No saved device is named \"lab\". Add one with “Connect to a device” in the app, or to /c/devices.json."
    );
    let many: Vec<Device> = (10..22).map(|n| device(&format!("lab{n}"))).collect();
    assert!(not_saved_among("lab", &many, "").contains("lab19 and 2 more."));
}

#[test]
fn registry_keeps_the_selected_primary_among_remote_endpoints() {
    let id = "b6fee368-3b3e-415a-b33b-5c271ed98ba6".parse().unwrap();
    let other = "6affbec6-604a-4dab-a8fe-ec78ba8ab341".parse().unwrap();
    let context = |name: &str, id| {
        ConnectionContext::with_binding(
            Device {
                name: name.into(),
                host: name.into(),
                executable: "cagents".into(),
            },
            Some(identity::Binding::new(PathBuf::new(), id)),
        )
    };

    let local = DeviceRegistry::new();
    assert!(!local.primary().is_remote());
    assert!(local.primary().profile().is_none());
    assert_eq!(local.primary(), DeviceEndpoint::LOCAL);
    assert!(local.remote_by_id(id).is_none());

    let registry = DeviceRegistry::new();
    let earlier = registry.insert(context("earlier", Some(other)));
    registry.insert(context("legacy", None));
    assert!(!registry.primary().is_remote());
    registry
        .select_primary(context("primary", Some(id)))
        .unwrap();
    assert!(registry.select_primary(context("second", None)).is_err());
    // A name already connected beside the primary keeps its entry.
    assert_eq!(registry.insert(context("earlier", None)), earlier);
    assert!(registry.primary().is_remote());
    assert_eq!(registry.primary().profile().unwrap().name, "primary");
    assert_eq!(registry.remote_by_id(id), Some(registry.primary()));
    assert_eq!(registry.remote_by_id(other), Some(earlier));
    assert_eq!(registry.remote_by_name("earlier"), Some(earlier));
    assert_eq!(registry.primary().device_id(), Some(id));
    assert_eq!(registry.remote_by_name("legacy").unwrap().device_id(), None);
}

#[test]
fn a_bridge_directory_belongs_only_to_the_entry_that_created_it() {
    let registry = DeviceRegistry::new();
    let first = registry.insert(ConnectionContext::new(Device {
        name: "first".into(),
        host: "first".into(),
        executable: "cagents".into(),
    }));
    let second = registry.insert(ConnectionContext::new(Device {
        name: "second".into(),
        host: "second".into(),
        executable: "cagents".into(),
    }));
    let root = tempfile::tempdir().unwrap();
    let runtime = || Ok(root.path().to_owned());
    let a = first.0.unwrap().socket_path_in(true, runtime).unwrap();
    let b = second.0.unwrap().socket_path_in(true, runtime).unwrap();
    assert!(is_bridge_socket(&a) && is_bridge_socket(&b));
    let owner = |socket: &Path| registry.owner_of(bridge_directory(socket).unwrap());
    assert!(std::ptr::eq(owner(&a).unwrap(), first.0.unwrap()));
    assert!(std::ptr::eq(owner(&b).unwrap(), second.0.unwrap()));
    // A retired bridge keeps its owner for a reply already in flight.
    first.0.unwrap().close();
    assert!(std::ptr::eq(owner(&a).unwrap(), first.0.unwrap()));
    assert!(owner(&root.path().join("device-0123456789ab/daemon.sock")).is_none());
    assert!(!is_bridge_socket(&root.path().join("cagentsd.sock")));
    second.0.unwrap().close();
}

/// A request's socket names its daemon: the primary's selected socket
/// counts toward the primary alone, a connected device's bridge toward
/// that device, and the primary's other bridge, or a bridge no entry
/// created, toward nothing, so one device's outage never shows as
/// another's.
#[cfg(feature = "ui")]
#[test]
fn a_socket_counts_only_toward_its_own_device() {
    use crate::daemon_health::{Target, socket_target_beside};
    let laptop: DeviceId = "b6fee368-3b3e-415a-b33b-5c271ed98ba6".parse().unwrap();
    let studio: DeviceId = "6affbec6-604a-4dab-a8fe-ec78ba8ab341".parse().unwrap();
    let context = |name: &str, id| {
        ConnectionContext::with_binding(
            Device {
                name: name.into(),
                host: name.into(),
                executable: "cagents".into(),
            },
            Some(identity::Binding::new(PathBuf::new(), Some(id))),
        )
    };
    let root = tempfile::tempdir().unwrap();
    let runtime = || Ok(root.path().to_owned());
    let local = root.path().join("cagentsd.sock");
    let here = || Some(local.clone());

    // A saved device is the primary, and another is connected beside it.
    let registry = DeviceRegistry::new();
    registry.select_primary(context("laptop", laptop)).unwrap();
    let other = registry.insert(context("studio", studio));
    let primary = registry.primary().0.unwrap();
    let selected = primary.socket_path_in(false, runtime).unwrap();
    let unstarted = primary.socket_path_in(true, runtime).unwrap();
    let bridge = other.0.unwrap().socket_path_in(true, runtime).unwrap();
    let target = |socket: &Path| socket_target_beside(&registry, socket, here);
    assert_eq!(
        registry.endpoint_of_socket_beside(&bridge, here),
        Some(other)
    );
    assert_eq!(
        target(&bridge),
        Some(Target::Device(DeviceKey::Device(studio)))
    );
    // The primary's own bridges are the primary's, whose banner counts
    // only its selected socket.
    assert_eq!(
        registry.endpoint_of_socket_beside(&selected, here),
        Some(registry.primary())
    );
    assert_eq!(target(&unstarted), None);
    assert_eq!(target(&selected), None);
    // This computer's daemon is reached directly, never as the primary.
    assert_eq!(
        registry.endpoint_of_socket_beside(&local, here),
        Some(DeviceEndpoint::LOCAL)
    );
    assert_ne!(target(&local), Some(Target::Primary));
    assert_eq!(
        target(&local),
        DeviceEndpoint::LOCAL
            .device_id()
            .map(|id| Target::Device(DeviceKey::Device(id)))
    );
    // A bridge no entry created, or another socket, is no one's.
    let stray = root.path().join("device-0123456789ab/daemon.sock");
    assert_eq!(registry.endpoint_of_socket_beside(&stray, here), None);
    assert_eq!(target(&stray), None);
    assert_eq!(target(&root.path().join("elsewhere.sock")), None);

    // With this computer as the primary, its socket is the primary's
    // selected one, which `socket_target` names before asking here, so
    // it counts toward no other device.
    let registry = DeviceRegistry::new();
    assert_eq!(socket_target_beside(&registry, &local, here), None);
    primary.close();
    other.0.unwrap().close();
}

/// What SSH said when the newest stream failed on its own.
fn newest_unreachable(transport: &Transport) -> Option<String> {
    transport
        .newest_stream()
        .and_then(|status| status.failure().unreachable)
        .map(|reason| reason.to_string())
}

fn newest_silence(transport: &Transport) -> Option<Silence> {
    let status = transport.newest_stream()?;
    silence(&status, &status.failure())
}

fn start_fixture(
    child: std::process::Child,
    stream: UnixStream,
    transport: Option<Arc<Transport>>,
) -> io::Result<Forwarding> {
    let status = transport.as_ref().map_or_else(
        || Arc::new(StreamStatus::new(None, false, CarrierDiagnostics::Ssh)),
        |transport| transport.begin_stream(None, false, CarrierDiagnostics::Ssh),
    );
    Forwarding::start(child, stream, transport, status)
}

fn fixture_transport(device: Device, directory: PathBuf) -> Arc<Transport> {
    Arc::new(Transport {
        device,
        carrier: Arc::new(SshCarrier),
        no_start: false,
        directory,
        pool: Arc::new(Mutex::new(Vec::new())),
        paused: Mutex::new(None),
        accept_error: Mutex::new(None),
        stream: Mutex::new(None),
        cancelled: Cancellation::new().unwrap(),
    })
}

#[test]
fn releasing_an_old_slot_only_changes_its_originating_pool() {
    let old = Arc::new(Mutex::new(Vec::new()));
    let new = Arc::new(Mutex::new(Vec::new()));
    let (old_slot, _) = Slot::acquire(&old);
    let (new_slot, _) = Slot::acquire(&new);
    drop(old_slot);
    assert_eq!(old.lock().unwrap()[0].streams, 0);
    assert_eq!(new.lock().unwrap()[0].streams, 1);
    drop(new_slot);
    assert_eq!(new.lock().unwrap()[0].streams, 0);
}

#[test]
fn cancellation_interrupts_startup_coordination_without_unlocking_the_owner() {
    let lock = Arc::new(Mutex::new(()));
    let held = lock.lock().unwrap();
    let cancelled = Arc::new(Cancellation::new().unwrap());
    let (tx, rx) = std::sync::mpsc::channel();
    let worker_lock = lock.clone();
    let worker_cancelled = cancelled.clone();
    let worker = thread::spawn(move || {
        tx.send(lock_starting(&worker_lock, &worker_cancelled).is_err())
            .unwrap();
    });
    cancelled.cancel();
    assert!(rx.recv_timeout(Duration::from_secs(1)).unwrap());
    assert!(lock.try_lock().is_err());
    drop(held);
    worker.join().unwrap();
}

#[test]
fn bridge_close_releases_listener_without_reopening_a_closed_context() {
    let context = ConnectionContext::new(Device {
        name: "fixture".into(),
        host: "unused-fixture".into(),
        executable: "cagents".into(),
    });
    // No remote connection is made: exercise the real listener/cancellation
    // ownership with a private local socket and the production accept loop.
    let directory = tempfile::tempdir().unwrap();
    let transport = fixture_transport(context.device.clone(), directory.path().to_path_buf());
    let path = directory.path().join("daemon.sock");
    let listener = crate::descriptor::bind(&path).unwrap();
    listener.set_nonblocking(true).unwrap();
    let owned = transport.clone();
    let worker = thread::spawn(move || run_bridge(listener, owned));
    context.bridges.lock().unwrap()[0] = Some(Bridge {
        transport,
        worker: Some(worker),
    });
    assert_eq!(context.socket_path().unwrap(), path);
    let started = Instant::now();
    context.close();
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(!path.exists());
    assert!(context.socket_path().is_err());
}

/// A device window holds one SSH stream per card and chat, each costing
/// the window about ten descriptors. At the customary soft limit the
/// bridge ran out at about ninety and dropped each new connection with
/// its request unread, which the client read as `ECONNRESET`: a project
/// row then said "Connection reset by peer (os error 104)".
#[test]
fn a_device_window_holds_more_streams_than_the_customary_descriptor_limit_allows() {
    use std::io::{Read, Write};
    const CHILD: &str = "CAGENTS_TEST_DEVICE_DESCRIPTOR_LIMIT";
    const TEST: &str = "device::tests::a_device_window_holds_more_streams_than_the_customary_descriptor_limit_allows";
    // A tenth of the customary limit, so a tenth of the streams exceed it.
    const SOFT_LIMIT: libc::rlim_t = 102;
    const STREAMS: usize = 24;
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("bin");
        let runtime = root.path().join("runtime");
        fs::create_dir(&bin).unwrap();
        fs::create_dir(&runtime).unwrap();
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
        // The device echoes; what is measured is this computer's side.
        // It predates multiplexing, so each connection is its own stream,
        // as with a device running an older cagents.
        let ssh = bin.join("ssh");
        write_script(
            &ssh,
            "#!/bin/sh\ncase \"$*\" in *--multiplex*)\n  echo \"error: unexpected argument '--multiplex' found\" >&2\n  exit 2;;\nesac\nexec cat\n",
        )
        .unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env(CHILD, "1")
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_DATA_HOME", root.path().join("data"))
            .env("XDG_RUNTIME_DIR", &runtime)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "isolated descriptor-limit test failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        return;
    }
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: both calls only read or write this live rlimit, in a
    // process of this test's own.
    unsafe {
        assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit), 0);
        assert!(limit.rlim_max > SOFT_LIMIT * 4, "the fixture needs room");
        limit.rlim_cur = SOFT_LIMIT;
        assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &limit), 0);
    }
    save(Device {
        name: "fixture".into(),
        host: "fixture".into(),
        executable: "cagents".into(),
    })
    .unwrap();
    select(Some("fixture")).unwrap();
    let socket = socket_path().unwrap().unwrap();
    let mut streams = Vec::new();
    for index in 0..STREAMS {
        let mut stream =
            crate::control::connect_control_socket(&socket, Duration::from_secs(5)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let request = format!("request {index:02}\n");
        stream.write_all(request.as_bytes()).unwrap();
        let mut reply = vec![0; request.len()];
        stream
            .read_exact(&mut reply)
            .unwrap_or_else(|error| panic!("stream {index} lost its request: {error}"));
        assert_eq!(reply, request.as_bytes());
        // Held, as a card's connection is.
        streams.push(stream);
    }
    let mut raised = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: reads into this live rlimit.
    assert_eq!(
        unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut raised) },
        0
    );
    assert!(raised.rlim_cur > SOFT_LIMIT, "{}", raised.rlim_cur);
    drop(streams);
    drop(Cleanup);
}

fn emfile() -> io::Error {
    io::Error::from_raw_os_error(libc::EMFILE)
}

#[test]
fn a_bridge_keeps_accepting_after_running_out_of_descriptors() {
    let directory = tempfile::tempdir().unwrap();
    let transport = fixture_transport(
        Device {
            name: "fixture".into(),
            host: "must-not-connect".into(),
            executable: "cagents".into(),
        },
        directory.path().to_path_buf(),
    );
    let path = directory.path().join("daemon.sock");
    let listener = crate::descriptor::bind(&path).unwrap();
    listener.set_nonblocking(true).unwrap();
    let (accepted_tx, accepted_rx) = std::sync::mpsc::channel();
    let mut failures = 3;
    let owned = transport.clone();
    let worker = thread::spawn(move || {
        run_bridge_with(listener, owned, move |listener| {
            if failures > 0 {
                failures -= 1;
                return Err(emfile());
            }
            // Counted rather than forwarded, so no SSH starts; the loop
            // goes straight back to accepting.
            let (stream, _) = crate::descriptor::accept(listener)?;
            drop(stream);
            accepted_tx.send(()).unwrap();
            Err(io::ErrorKind::Interrupted.into())
        })
    });
    let _client = UnixStream::connect(&path).unwrap();
    accepted_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(!worker.is_finished());
    assert!(!transport.cancelled.is_cancelled());
    let error = transport.accept_error.lock().unwrap().clone().unwrap();
    assert!(error.contains(&emfile().to_string()), "{error}");
    transport.cancelled.cancel();
    worker.join().unwrap();
}

#[test]
fn a_stopped_bridge_is_rebuilt_rather_than_reused() {
    const CHILD: &str = "CAGENTS_TEST_STOPPED_BRIDGE_REBUILT";
    if std::env::var_os(CHILD).is_some() {
        let root = tempfile::tempdir().unwrap();
        let context = ConnectionContext::new(Device {
            name: "fixture".into(),
            host: "must-not-connect".into(),
            executable: "cagents".into(),
        });
        let transport = fixture_transport(context.device.clone(), root.path().to_path_buf());
        let stopped = root.path().join("daemon.sock");
        let listener = crate::descriptor::bind(&stopped).unwrap();
        listener.set_nonblocking(true).unwrap();
        let owned = transport.clone();
        let worker = thread::spawn(move || {
            run_bridge_with(listener, owned, |_| {
                Err(io::Error::from_raw_os_error(libc::EBADF))
            })
        });
        // Accepting is tried once a connection waits.
        let _waiting = UnixStream::connect(&stopped).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !worker.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(transport.cancelled.is_cancelled());
        assert!(transport.accept_error.lock().unwrap().is_some());
        context.bridges.lock().unwrap()[0] = Some(Bridge {
            transport,
            worker: Some(worker),
        });

        let rebuilt = context.socket_path_with_policy(false).unwrap();
        assert_ne!(rebuilt, stopped);
        // Something listens there now; a connection is no longer refused.
        UnixStream::connect(&rebuilt).unwrap();
        assert_eq!(context.socket_path_with_policy(false).unwrap(), rebuilt);
        context.close();
        return;
    }
    let root = tempfile::tempdir().unwrap();
    for leaf in ["home", "runtime", "config", "data", "cache", "bin"] {
        let path = root.path().join(leaf);
        fs::create_dir(&path).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    // The rebuilt bridge forwards the test's connection; this SSH fails it.
    let ssh = root.path().join("bin/ssh");
    write_script(&ssh, "#!/bin/sh\nexit 1\n").unwrap();
    let name = std::thread::current().name().unwrap().to_owned();
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &name, "--nocapture"])
        .env_clear()
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin", root.path().join("bin").display()),
        )
        .env("HOME", root.path().join("home"))
        .env("XDG_RUNTIME_DIR", root.path().join("runtime"))
        .env("XDG_CONFIG_HOME", root.path().join("config"))
        .env("XDG_DATA_HOME", root.path().join("data"))
        .env("XDG_CACHE_HOME", root.path().join("cache"))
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
fn delayed_bridge_worker_keeps_the_original_no_start_policy_after_cleanup() {
    let directory = tempfile::tempdir().unwrap();
    let mut transport = fixture_transport(
        Device {
            name: "fixture".into(),
            host: "fixture-host".into(),
            executable: "/fixture/cagents".into(),
        },
        directory.path().to_path_buf(),
    );
    Arc::get_mut(&mut transport).unwrap().no_start = true;
    let owned = transport.clone();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let worker = thread::spawn(move || {
        ready_tx.send(()).unwrap();
        release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        bridge_command(&owned, None)
            .get_args()
            .map(|argument| argument.to_os_string())
            .collect::<Vec<_>>()
    });
    let ready = ready_rx.recv_timeout(Duration::from_secs(5));
    transport.cancelled.cancel();
    drop(transport);
    let _ = release_tx.send(());
    let command = worker.join().unwrap();
    ready.unwrap();
    assert_eq!(
        command.last().unwrap(),
        "'/fixture/cagents' --no-start daemon bridge"
    );
}

#[test]
fn recovery_readers_and_explicit_actions_keep_separate_bridge_policies() {
    let root = tempfile::tempdir().unwrap();
    let context = ConnectionContext::new(Device {
        name: "fixture".into(),
        host: "must-not-connect".into(),
        executable: "/fixture/cagents".into(),
    });
    let mut retained = Vec::new();
    for no_start in [false, true] {
        let directory = root.path().join(if no_start { "reader" } else { "action" });
        fs::create_dir(&directory).unwrap();
        let mut transport = fixture_transport(context.device.clone(), directory.clone());
        Arc::get_mut(&mut transport).unwrap().no_start = no_start;
        retained.push(transport.clone());
        context.bridges.lock().unwrap()[usize::from(no_start)] = Some(Bridge {
            transport,
            worker: None,
        });
    }
    let reader = context.socket_path_with_policy(true).unwrap();
    let action = context.socket_path_with_policy(false).unwrap();
    assert_ne!(reader, action);
    assert_eq!(context.socket_path_with_policy(true).unwrap(), reader);
    assert_eq!(context.socket_path_with_policy(false).unwrap(), action);
    let command = |transport: &Transport| {
        bridge_command(transport, None)
            .get_args()
            .last()
            .unwrap()
            .to_string_lossy()
            .into_owned()
    };
    assert_eq!(command(&retained[0]), "'/fixture/cagents' daemon bridge");
    assert_eq!(
        command(&retained[1]),
        "'/fixture/cagents' --no-start daemon bridge"
    );
    context.close();
    assert!(
        retained
            .iter()
            .all(|transport| transport.cancelled.is_cancelled())
    );
    assert!(context.socket_path_with_policy(true).is_err());
    assert!(context.socket_path_with_policy(false).is_err());
}

#[test]
fn finishing_initial_restore_returns_default_remote_connections_to_the_ordinary_bridge() {
    const CHILD: &str = "CAGENTS_TEST_REMOTE_RESTORE_FINISHED";
    if std::env::var_os(CHILD).is_some() {
        crate::instance::initialize_window_restore_policy(
            crate::instance::WindowRestorePolicy::ExistingOnly,
        )
        .unwrap();
        let root = tempfile::tempdir().unwrap();
        let context = ConnectionContext::new(Device {
            name: "fixture".into(),
            host: "must-not-connect".into(),
            executable: "/fixture/cagents".into(),
        });
        let mut captured = Vec::new();
        for no_start in [false, true] {
            let directory = root
                .path()
                .join(if no_start { "reader" } else { "ordinary" });
            fs::create_dir(&directory).unwrap();
            let mut transport = fixture_transport(context.device.clone(), directory);
            Arc::get_mut(&mut transport).unwrap().no_start = no_start;
            captured.push(transport.clone());
            context.bridges.lock().unwrap()[usize::from(no_start)] = Some(Bridge {
                transport,
                worker: None,
            });
        }
        let initial = context.socket_path().unwrap();
        assert_eq!(initial, captured[1].directory.join("daemon.sock"));
        crate::instance::finish_window_restore();
        assert_eq!(
            context.socket_path().unwrap(),
            captured[0].directory.join("daemon.sock")
        );
        assert_eq!(context.socket_path_with_policy(true).unwrap(), initial);
        let command = bridge_command(&captured[1], None);
        assert_eq!(
            command.get_args().last().unwrap(),
            "'/fixture/cagents' --no-start daemon bridge"
        );
        let command = bridge_command(&captured[0], None);
        assert_eq!(
            command.get_args().last().unwrap(),
            "'/fixture/cagents' daemon bridge"
        );
        context.close();
        return;
    }
    let root = tempfile::tempdir().unwrap();
    for leaf in ["home", "runtime", "config", "data", "cache"] {
        fs::create_dir(root.path().join(leaf)).unwrap();
    }
    let name = std::thread::current().name().unwrap().to_owned();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", &name, "--nocapture"])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", root.path().join("home"))
        .env("XDG_RUNTIME_DIR", root.path().join("runtime"))
        .env("XDG_CONFIG_HOME", root.path().join("config"))
        .env("XDG_DATA_HOME", root.path().join("data"))
        .env("XDG_CACHE_HOME", root.path().join("cache"))
        .env(CHILD, "1");
    if let Some(authority) = std::env::var_os(crate::agent_execution::AUTHORITY_ENV) {
        command.env(crate::agent_execution::AUTHORITY_ENV, authority);
    }
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn remote_absence_is_published_before_eof_and_requires_both_typed_receipts() {
    use std::io::Read;
    let resolve = "ssh: Could not resolve hostname fixture: Name or service not known";
    for (code, diagnostic, missing, delayed, unreachable) in [
        (69, BRIDGE_ABSENT_MARKER, true, false, None),
        (255, BRIDGE_ABSENT_MARKER, false, false, None),
        (69, "ordinary SSH failure", false, false, None),
        (69, BRIDGE_ABSENT_MARKER, true, true, None),
        (
            69,
            "cagents daemon bridge: started\ncagents daemon bridge: daemon_not_running",
            true,
            false,
            None,
        ),
        // SSH's own failure names what stopped it.
        (
            255,
            resolve,
            false,
            false,
            Some("Could not resolve hostname fixture: Name or service not known"),
        ),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let transport = fixture_transport(
            Device {
                name: "fixture".into(),
                host: "unused-fixture".into(),
                executable: "cagents".into(),
            },
            directory.path().to_path_buf(),
        );
        let script = if delayed {
            "exec 1>&-; printf '%s\n' \"$3\" >&2; sleep .05; printf '%s\n' \"$1\" >&2; exit \"$2\""
        } else {
            "printf '%s\n' \"$1\" >&2; exit \"$2\""
        };
        let child = Command::new("/bin/sh")
            .arg("-c")
            .arg(script)
            .arg("fixture")
            .arg(diagnostic)
            .arg(code.to_string())
            .arg("banner".repeat(1000))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (mut client, server) = UnixStream::pair().unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let forwarding = start_fixture(child, server, Some(transport.clone())).unwrap();
        let device = transport.device.clone();
        let worker = thread::spawn(move || forwarding.finish(&device));
        let mut output = Vec::new();
        let read = client.read_to_end(&mut output);
        let observed = transport.newest_stream().unwrap().failure().daemon_missing;
        let settled = worker.join();
        read.unwrap();
        settled.unwrap().unwrap();
        assert_eq!(
            observed, missing,
            "EOF must observe the settled remote receipt"
        );
        assert_eq!(
            newest_unreachable(&transport).as_deref(),
            unreachable,
            "{diagnostic}"
        );
    }
}

#[test]
fn stderr_written_between_an_empty_read_and_cancellation_is_kept() {
    use std::io::{Read, Write};

    struct LateStderr<'a> {
        reader: UnixStream,
        writer: UnixStream,
        stop: &'a Cancellation,
    }

    impl Read for LateStderr<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let result = self.reader.read(buffer);
            if result
                .as_ref()
                .is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock)
                && !self.stop.is_cancelled()
            {
                // The child writes its last diagnostic and exits before
                // the consumer can act on the empty read.
                self.writer
                    .write_all(b"me@fixture: Permission denied (publickey).\n")?;
                self.stop.cancel();
            }
            result
        }
    }

    impl AsFd for LateStderr<'_> {
        fn as_fd(&self) -> BorrowedFd<'_> {
            self.reader.as_fd()
        }
    }

    let (reader, writer) = UnixStream::pair().unwrap();
    reader.set_nonblocking(true).unwrap();
    let stop = Cancellation::new().unwrap();
    let stderr = LateStderr {
        reader,
        writer,
        stop: &stop,
    };
    let status = StreamStatus::new(None, false, CarrierDiagnostics::Ssh);
    let detail = capture_diagnostics(stderr, &stop, &status);
    assert_eq!(
        ssh_reason(&detail.tail).as_deref(),
        Some("me@fixture: Permission denied (publickey)")
    );
}

#[test]
fn only_a_device_that_never_answered_reads_as_unreachable() {
    use std::io::Read;
    let directory = tempfile::tempdir().unwrap();
    let transport = fixture_transport(
        Device {
            name: "fixture".into(),
            host: "unused-fixture".into(),
            executable: "cagents".into(),
        },
        directory.path().to_path_buf(),
    );
    let forward = |script: &str| {
        let child = Command::new("/bin/sh")
            .arg("-c")
            .arg(script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (mut client, server) = UnixStream::pair().unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let forwarding = start_fixture(child, server, Some(transport.clone())).unwrap();
        let device = transport.device.clone();
        let worker = thread::spawn(move || forwarding.finish(&device));
        let _ = client.read_to_end(&mut Vec::new());
        let _ = worker.join().unwrap();
        newest_unreachable(&transport)
    };
    let refused =
        "printf 'ssh: connect to host fixture port 22: Connection refused\\n' >&2; exit 255";
    assert_eq!(
        forward(refused).as_deref(),
        Some("connect to host fixture port 22: Connection refused")
    );
    // The next stream starts afresh, so an old failure is not this one's.
    assert_eq!(forward("exit 0"), None);
    // A device that answered and then dropped the connection was reached.
    assert_eq!(
        forward(
            "printf answer; printf 'Connection to fixture closed by remote host.\\n' >&2; exit 255"
        ),
        None
    );
    // SSH saying nothing is the command it ran dying, not SSH failing.
    assert_eq!(forward("exit 255"), None);
    // Nor is a command that died by a signal after its last words.
    assert_eq!(
        forward("printf 'fatal runtime error: stack overflow\\n' >&2; exit 255"),
        None
    );
    // A login banner longer than the kept diagnostics comes before
    // SSH's own error, which is still the one named.
    assert_eq!(
        forward(
            "i=0; while [ $i -lt 100 ]; do printf 'Authorized use only. Activity is logged.\\n' >&2; i=$((i+1)); done; \
                 printf 'me@fixture: Permission denied (publickey).\\n' >&2; exit 255"
        )
        .as_deref(),
        Some("me@fixture: Permission denied (publickey)")
    );
}

#[test]
fn a_silent_stream_recognizes_late_and_reused_control_connections() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("control");
    let control = path.to_str();
    let first = StreamStatus::new(control, false, CarrierDiagnostics::Ssh);
    assert!(matches!(
        silence(&first, &first.failure()),
        Some(Silence::Unreachable(_))
    ));

    // SSH can publish the socket after the startup coordinator has finished.
    let listener = UnixListener::bind(&path).unwrap();
    assert_eq!(
        silence(&first, &first.failure()),
        Some(Silence::Slow(Reached::PeerReached))
    );

    let reused = StreamStatus::new(
        control,
        master_listening(path.to_str().unwrap()),
        CarrierDiagnostics::Ssh,
    );
    drop(listener);
    assert_eq!(
        silence(&reused, &reused.failure()),
        Some(Silence::Slow(Reached::PeerReached))
    );
}

#[test]
fn an_older_stream_cannot_supply_a_new_streams_failure_details() {
    use std::io::Read;
    let directory = tempfile::tempdir().unwrap();
    let transport = fixture_transport(
        Device {
            name: "fixture".into(),
            host: "unused-fixture".into(),
            executable: "cagents".into(),
        },
        directory.path().to_path_buf(),
    );
    let old = transport.begin_stream(None, false, CarrierDiagnostics::Ssh);
    let child = Command::new("/bin/sh")
        .args(["-c", "printf 'older failure\n' >&2; exit 1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (mut client, server) = UnixStream::pair().unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let forwarding =
        Forwarding::start(child, server, Some(transport.clone()), old.clone()).unwrap();
    let newer = transport.begin_stream(None, false, CarrierDiagnostics::Ssh);
    let device = transport.device.clone();
    let worker = thread::spawn(move || forwarding.finish(&device));
    client.read_to_end(&mut Vec::new()).unwrap();
    worker.join().unwrap().unwrap();
    assert!(old.failure().diagnostic.unwrap().contains("older failure"));
    let selected = transport.newest_stream().unwrap();
    assert!(Arc::ptr_eq(&newer, &selected));
    assert!(selected.failure().diagnostic.is_none());
    assert!(!selected.failure().daemon_missing);
}

#[test]
fn a_device_still_silent_when_the_caller_gives_up_reads_as_unreachable() {
    let directory = tempfile::tempdir().unwrap();
    let transport = fixture_transport(
        Device {
            name: "fixture".into(),
            host: "unused-fixture".into(),
            executable: "cagents".into(),
        },
        directory.path().to_path_buf(),
    );
    let start = |script: &str| {
        let child = Command::new("/bin/sh")
            .arg("-c")
            .arg(script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (client, server) = UnixStream::pair().unwrap();
        (
            client,
            start_fixture(child, server, Some(transport.clone())).unwrap(),
        )
    };
    // SSH still connecting, as to a host that drops its packets.
    let (client, silent) = start("exec sleep 30");
    assert_eq!(
        newest_silence(&transport),
        Some(Silence::Unreachable(UnreachableReason::TimedOut))
    );
    // A handshake reads the diagnostic after dropping its connection.
    drop(client);
    silent.finish(&transport.device).unwrap();
    assert!(matches!(
        newest_silence(&transport),
        Some(Silence::Unreachable(_))
    ));
    // A device that has answered is reached, however slow what follows.
    let (mut client, answered) = start("printf answer; exec sleep 30");
    let mut first = [0u8; 6];
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    std::io::Read::read_exact(&mut client, &mut first).unwrap();
    assert_eq!(newest_silence(&transport), None);
    drop(answered);

    // Each stream answers for itself: an older one ending says nothing
    // about the newest, which a caller that just connected waits on.
    let (_older_client, older) = start("exec sleep 30");
    let (_newest_client, newest) = start("exec sleep 30");
    drop(older);
    assert!(matches!(
        newest_silence(&transport),
        Some(Silence::Unreachable(_))
    ));
    drop(newest);
    assert_eq!(newest_silence(&transport), None);
}

/// A device whose bridge said it started, then nothing more, was reached:
/// it is slow, not unreachable, and the receipt is no part of what went
/// wrong (#4486).
#[test]
fn a_device_whose_bridge_started_and_then_said_nothing_is_slow() {
    let directory = tempfile::tempdir().unwrap();
    let transport = fixture_transport(
        Device {
            name: "fixture".into(),
            host: "unused-fixture".into(),
            executable: "cagents".into(),
        },
        directory.path().to_path_buf(),
    );
    let start = |script: &str| {
        let child = Command::new("/bin/sh")
            .arg("-c")
            .arg(script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (client, server) = UnixStream::pair().unwrap();
        (
            client,
            start_fixture(child, server, Some(transport.clone())).unwrap(),
        )
    };
    let (client, started) = start(&format!(
        "printf 'Welcome\\n{BRIDGE_STARTED_MARKER}\\n' >&2; exec sleep 30"
    ));
    let deadline = Instant::now() + Duration::from_secs(5);
    while newest_silence(&transport) != Some(Silence::Slow(Reached::BridgeStarted)) {
        assert!(
            Instant::now() < deadline,
            "{:?}",
            newest_silence(&transport)
        );
        thread::sleep(Duration::from_millis(10));
    }
    drop(client);
    started.finish(&transport.device).unwrap();
    assert_eq!(
        newest_silence(&transport),
        Some(Silence::Slow(Reached::BridgeStarted))
    );

    // SSH failing after the bridge started is the connection dropping,
    // not the device being out of reach.
    let (mut client, dropped) = start(&format!(
        "printf '{BRIDGE_STARTED_MARKER}\\nConnection closed by 192.0.2.1 port 22\\n' >&2; exit 255"
    ));
    let device = transport.device.clone();
    let worker = thread::spawn(move || dropped.finish(&device));
    let _ = std::io::Read::read_to_end(&mut client, &mut Vec::new());
    let _ = worker.join().unwrap();
    assert_eq!(newest_unreachable(&transport), None);
    let last_error = transport
        .newest_stream()
        .unwrap()
        .failure()
        .diagnostic
        .unwrap();
    assert!(!last_error.contains(BRIDGE_STARTED_MARKER), "{last_error}");
    assert!(last_error.contains("Connection closed by"), "{last_error}");
}

/// prepare() reports a device SSH never reached as unreachable, one it
/// reached that said nothing as slow, with what to try for each, and
/// anything else as the failure it was (#4486).
#[test]
fn a_failed_first_request_names_how_far_it_got() {
    let device = Device {
        name: "build-host".into(),
        host: "me@build-host".into(),
        executable: "cagents".into(),
    };
    let never = failed_request_error(
        &device,
        CarrierDiagnostics::Ssh,
        Some(Silence::Unreachable(UnreachableReason::TimedOut)),
        "timed out",
        None,
    );
    assert_eq!(
        never.to_string(),
        "build-host could not be reached over SSH: it did not answer within 30 seconds. Check that `ssh me@build-host` connects without asking for a password, then try again."
    );
    assert!(unreachable(&never).is_some());
    assert!(unresponsive(&never).is_none());

    let busy = failed_request_error(
        &device,
        CarrierDiagnostics::Ssh,
        Some(Silence::Slow(Reached::BridgeStarted)),
        "timed out",
        None,
    );
    assert_eq!(busy.kind(), io::ErrorKind::TimedOut);
    assert_eq!(
        busy.to_string(),
        "build-host was reached over SSH, but its cagents daemon did not answer within 30 seconds. It may be busy or stuck: try again, or check it with `ssh me@build-host cagents daemon status`."
    );
    assert!(unreachable(&busy).is_none());
    assert_eq!(
        Reachability::from_legacy_message(&device.name, &format!("cagents: {busy}")),
        Some(Reachability::Unresponsive)
    );

    let login = failed_request_error(
        &device,
        CarrierDiagnostics::Ssh,
        Some(Silence::Slow(Reached::PeerReached)),
        "timed out",
        None,
    );
    assert_eq!(
        unresponsive(&login).map(|slow| slow.reached),
        Some(Reached::PeerReached)
    );
    assert_eq!(
        login.to_string(),
        "build-host was reached over SSH, but nothing came back from cagents there within 30 seconds. A slow login, such as a shell profile or home directory that hangs, or a stuck cagents daemon can cause this: check that `ssh me@build-host true` returns quickly and that `ssh me@build-host cagents daemon status` answers, then try again."
    );

    let other = failed_request_error(
        &device,
        CarrierDiagnostics::Ssh,
        None,
        "handshake refused",
        Some("SSH to me@build-host exited 1: no such file".into()),
    );
    assert!(unreachable(&other).is_none() && unresponsive(&other).is_none());
    assert_eq!(
        other.to_string(),
        "could not connect to device build-host (SSH host me@build-host): handshake refused; verify `ssh me@build-host cagents daemon start`; SSH to me@build-host exited 1: no such file"
    );
}

/// A command the messages suggest runs as written on this computer:
/// the device's shell reads `~/`, and nothing is split here.
#[test]
fn a_suggested_ssh_command_reaches_the_saved_executable() {
    assert_eq!(
        ssh_command_hint("box", "/opt/cagents/bin/cagents", "daemon status"),
        "ssh box /opt/cagents/bin/cagents daemon status"
    );
    assert_eq!(
        ssh_command_hint("box", "~/.local/bin/cagents", "daemon status"),
        "ssh box '~/.local/bin/cagents daemon status'"
    );
    assert_eq!(
        ssh_command_hint("box", "~/my tools/cagents", "daemon start"),
        r#"ssh box '"$HOME"/'\''my tools/cagents'\'' daemon start'"#
    );
    let slow = Unresponsive {
        device: "box".into(),
        recovery: Recovery::Ssh {
            host: "box".into(),
            executable: "~/cagents".into(),
        },
        reached: Reached::BridgeStarted,
        connection: None,
    };
    assert!(
        slow.to_string()
            .contains("check it with `ssh box '~/cagents daemon status'`.")
    );
}

#[test]
fn a_device_ssh_cannot_reach_is_named_with_what_ssh_said() {
    assert_eq!(
        ssh_reason(
            "** WARNING: connection is not using a post-quantum key exchange algorithm.\n\
                 ssh: connect to host build-host port 22: Connection timed out\n"
        )
        .as_deref(),
        Some("connect to host build-host port 22: Connection timed out")
    );
    assert_eq!(
        ssh_reason("user@build-host: Permission denied (publickey).").as_deref(),
        Some("user@build-host: Permission denied (publickey)")
    );
    // A command that died on the device leaves SSH nothing to say.
    assert_eq!(ssh_reason("\n"), None);
    let error = failed_request_error(
        &Device {
            name: "build-host".into(),
            host: "me@build-host".into(),
            executable: "cagents".into(),
        },
        CarrierDiagnostics::Ssh,
        Some(Silence::Unreachable(UnreachableReason::Reported(
            "connect to host build-host port 22: Connection timed out".into(),
        ))),
        "connection closed",
        None,
    );
    let message = error.to_string();
    assert_eq!(
        message,
        "build-host could not be reached over SSH: connect to host build-host port 22: Connection timed out. Check that `ssh me@build-host` connects without asking for a password, then try again."
    );
    assert!(unreachable(&error).is_some());
    // A window passes its failure on as text, still recognizable.
    assert_eq!(
        Reachability::from_legacy_message("build-host", &format!("cagents: {message}")),
        Some(Reachability::Unreachable)
    );
    assert_eq!(
        Reachability::from_legacy_message(
            "build-host",
            "build-host runs an older cagents (protocol 208) than this computer (protocol 210)."
        ),
        None
    );
}

#[test]
fn closing_transport_reaps_only_its_owned_forwarding_child() {
    let directory = tempfile::tempdir().unwrap();
    let transport = fixture_transport(
        Device {
            name: "fixture".into(),
            host: "unused-fixture".into(),
            executable: "cagents".into(),
        },
        directory.path().to_path_buf(),
    );
    let child = Command::new("/bin/sleep")
        .arg("30")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    let (_client, server) = UnixStream::pair().unwrap();
    let forwarding = start_fixture(child, server, Some(transport.clone())).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let device = transport.device.clone();
    let worker = thread::spawn(move || {
        tx.send(forwarding.finish(&device)).unwrap();
    });
    assert!(matches!(
        rx.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));
    transport.cancelled.cancel();
    rx.recv_timeout(Duration::from_secs(2)).unwrap().unwrap();
    worker.join().unwrap();
    // SAFETY: only querying our exact fixture child; no PID discovery/signal.
    assert_eq!(
        unsafe { libc::waitpid(pid as libc::pid_t, std::ptr::null_mut(), libc::WNOHANG) },
        -1
    );
    assert_eq!(
        io::Error::last_os_error().raw_os_error(),
        Some(libc::ECHILD)
    );
    assert!(
        transport
            .newest_stream()
            .unwrap()
            .failure()
            .diagnostic
            .is_none(),
        "intentional closure is not a device connection error"
    );
}

#[test]
fn cancellation_wakes_a_copy_blocked_on_peer_backpressure() {
    use std::io::Write;
    let (mut reader, mut input) = UnixStream::pair().unwrap();
    let (mut writer, _peer_not_reading) = UnixStream::pair().unwrap();
    reader.set_nonblocking(true).unwrap();
    writer.set_nonblocking(true).unwrap();
    let padding = [0u8; 65536];
    loop {
        match writer.write(&padding) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            Err(error) => panic!("fill owned socket: {error}"),
        }
    }
    input.write_all(b"pending bytes").unwrap();
    let stop = Arc::new(Cancellation::new().unwrap());
    let copy_stop = stop.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = thread::spawn(move || {
        tx.send(copy_transport(
            &mut reader,
            &mut writer,
            &copy_stop,
            None,
            None,
        ))
        .unwrap();
    });
    // The socket remains full; successful completion requires cancellation,
    // independently of whether the worker has reached poll yet.
    assert!(matches!(
        rx.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));
    stop.cancel();
    assert_eq!(rx.recv_timeout(Duration::from_secs(1)).unwrap().unwrap(), 0);
    worker.join().unwrap();
}

#[test]
fn device_configuration_rejects_a_fifo_without_a_writer() {
    const CHILD: &str = "CAGENTS_TEST_DEVICE_CONFIG_FIFO";
    if let Some(path) = std::env::var_os(CHILD) {
        let path = PathBuf::from(path);
        let before = fs::symlink_metadata(&path).unwrap();
        assert_eq!(
            list_from_path(&path).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        let after = fs::symlink_metadata(&path).unwrap();
        assert!(after.file_type().is_fifo());
        assert_eq!((before.dev(), before.ino()), (after.dev(), after.ino()));
        fs::write(path.with_extension("verified"), b"FIFO refused").unwrap();
        return;
    }
    use std::os::unix::ffi::OsStrExt;
    // The parent retains the fixture even if a regressed child is killed.
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("devices.json");
    let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: name is a live NUL-terminated path in the owned fixture.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    // Bound a regression in open itself without leaving a blocked test
    // thread or changing this process's environment.
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "device::tests::device_configuration_rejects_a_fifo_without_a_writer",
            "--nocapture",
        ])
        .env(CHILD, &path)
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success(), "isolated FIFO reader failed: {status}");
            assert_eq!(
                fs::read(path.with_extension("verified")).unwrap(),
                b"FIFO refused"
            );
            break;
        }
        if Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("device configuration reader waited for a FIFO writer");
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_saved_device_is_named_by_its_id_without_connecting_or_reading() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("devices.json");
    let fresh = || -> DeviceId { uuid::Uuid::new_v4().to_string().parse().unwrap() };
    let id = fresh();
    let write = |name: &str| {
        let saved = format!(r#",{{"name":"{name}","host":"b","device_id":"{id}"}}"#);
        fs::write(
            &path,
            format!(r#"{{"devices":[{{"name":"laptop","host":"a"}}{saved}]}}"#),
        )
        .unwrap();
    };
    write("studio");
    assert_eq!(saved_name(id), None, "nothing is read to answer");
    list_from_path(&path).unwrap();
    assert_eq!(saved_name(id).as_deref(), Some("studio"));
    assert_eq!(saved_name(fresh()), None);
    write("desk");
    assert_eq!(
        saved_name(id).as_deref(),
        Some("studio"),
        "until it is read again"
    );
    list_from_path(&path).unwrap();
    assert_eq!(saved_name(id).as_deref(), Some("desk"));
    fs::write(&path, r#"{"devices":[{"name":"laptop","host":"a"}]}"#).unwrap();
    list_from_path(&path).unwrap();
    assert_eq!(
        saved_name(id).as_deref(),
        Some("desk"),
        "a removed device keeps its last name"
    );
}

#[test]
fn device_configuration_preserves_regular_symlink_missing_and_bounds_contracts() {
    use std::os::unix::fs::symlink;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("devices.json");
    assert!(list_from_path(&path).unwrap().is_empty());
    let document = br#"{"devices":[{"name":"fixture","host":"offline"}]}"#;
    fs::write(&path, document).unwrap();
    let loaded = list_from_path(&path).unwrap();
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].name, "fixture");
    assert_eq!(loaded[0].executable, "cagents");
    let link = directory.path().join("linked.json");
    symlink(&path, &link).unwrap();
    assert_eq!(list_from_path(&link).unwrap()[0].host, "offline");
    let mut exact = document.to_vec();
    exact.resize(64 * 1024, b' ');
    fs::write(&path, &exact).unwrap();
    assert_eq!(list_from_path(&link).unwrap().len(), 1);
    exact.push(b' ');
    fs::write(&path, &exact).unwrap();
    assert!(
        list_from_path(&path)
            .unwrap_err()
            .to_string()
            .contains("64 KiB")
    );
    fs::write(
        &path,
        br#"{"devices":[{"name":"fixture","host":"offline"},{"name":"fixture","host":"offline"}]}"#,
    )
    .unwrap();
    let repeated = list_from_path(&path).unwrap_err().to_string();
    assert!(
        repeated.contains("is named fixture. Rename or remove all but one"),
        "{repeated}"
    );
    fs::write(&path, br#"{"devices":[{"name":"local","host":"offline"}]}"#).unwrap();
    assert!(list_from_path(&path).is_err());
    assert_eq!(
        list_from_path(directory.path()).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
}
fn profile(name: &str, host: &str, executable: &str) -> Device {
    Device {
        name: name.into(),
        host: host.into(),
        executable: executable.into(),
    }
}

#[test]
fn device_configuration_accepts_extensions_and_keeps_the_existing_carrier() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("devices.json");
    fs::write(
        &path,
        br#"{
                "future_registry_field": ["ignored"],
                "devices": [{
                    "name": "build",
                    "host": "fw16",
                    "carrier": {"kind":"ssh","host":"future-host","future_carrier_field":true},
                    "future_device_field": {"nested": 1}
                }]
            }"#,
    )
    .unwrap();
    let build = profile("build", "fw16", "cagents");
    assert_eq!(list_from_path(&path).unwrap(), [build.clone()]);

    let before = fs::read(&path).unwrap();
    save_to_path(&path, build.clone()).unwrap();
    assert_eq!(fs::read(&path).unwrap(), before);

    let other = profile("other", "other-host", "cagents");
    save_to_path(&path, other.clone()).unwrap();
    assert_eq!(list_from_path(&path).unwrap(), [build, other]);
    let saved = read_devices(&path).unwrap();
    assert_eq!(
        saved[0].carrier.as_deref().unwrap().get(),
        r#"{"kind":"ssh","host":"future-host","future_carrier_field":true}"#
    );
    assert!(saved[1].carrier.is_none());
    let written: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        written["future_registry_field"],
        serde_json::json!(["ignored"])
    );
    assert_eq!(
        written["devices"][0]["future_device_field"],
        serde_json::json!({"nested": 1})
    );
}

#[test]
fn a_profile_for_another_carrier_is_kept_and_listed_but_never_dialled_over_ssh() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("devices.json");
    // With the `host` a newer version leaves for older readers, without one,
    // and with carriers that don't say what they are.
    let devices = serde_json::json!([
        {"name": "bare", "executable": "cagents", "carrier": {"kind": "link", "endpoint": "ab"}},
        {"name": "legacy", "host": "elsewhere", "executable": "cagents", "carrier": {"kind": "link"}},
        {"name": "odd", "host": "elsewhere", "executable": "cagents", "carrier": "ssh"},
        {"name": "unnamed", "host": "elsewhere", "executable": "cagents", "carrier": {}},
        {"name": "zed", "host": "fw16", "executable": "cagents", "carrier": {"kind": "ssh"}},
    ]);
    fs::write(&path, serde_json::json!({ "devices": devices }).to_string()).unwrap();

    let names: Vec<_> = list_from_path(&path)
        .unwrap()
        .into_iter()
        .map(|device| device.name)
        .collect();
    assert_eq!(names, ["bare", "legacy", "odd", "unnamed", "zed"]);

    let registry = DeviceRegistry::new();
    for name in ["bare", "legacy", "odd", "unnamed"] {
        for refused in [
            saved_from_path(&path, name).unwrap_err(),
            registry.connect_saved_from(path.clone(), name).unwrap_err(),
        ] {
            assert_eq!(refused.kind(), io::ErrorKind::Unsupported, "{name}");
            assert!(refused.to_string().contains("Update cagents"), "{refused}");
        }
        assert_eq!(registry.remote_by_name(name), None);
    }
    let zed = profile("zed", "fw16", "cagents");
    assert_eq!(saved_from_path(&path, "zed").unwrap(), Some(zed.clone()));
    assert_eq!(saved_from_path(&path, "absent").unwrap(), None);

    // Saving SSH's reading of another carrier's profile is not that profile.
    save_to_path(&path, profile("legacy", "elsewhere", "cagents")).unwrap_err();
    save_to_path(&path, zed).unwrap();
    save_to_path(&path, profile("zoo", "zoo-host", "cagents")).unwrap();
    let written: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        written["devices"].as_array().unwrap()[..5],
        devices.as_array().unwrap()[..]
    );
    // An SSH profile stays readable to versions without carriers.
    assert_eq!(
        written["devices"][5],
        serde_json::json!({"name": "zoo", "host": "zoo-host", "executable": "cagents"})
    );
}

#[test]
fn a_device_is_known_once_it_has_connected_and_can_again() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("devices.json");
    let id = |n: u128| uuid::Uuid::from_u128(n).to_string();
    let devices = serde_json::json!([
        {"name": "zed", "host": "fw16", "executable": "cagents", "device_id": id(1)},
        {"name": "again", "host": "fw16.lan", "executable": "cagents", "device_id": id(1)},
        {"name": "never", "host": "never", "executable": "cagents"},
        {"name": "link", "host": "far", "executable": "cagents", "device_id": id(2),
            "carrier": {"kind": "link"}},
    ]);
    fs::write(&path, serde_json::json!({ "devices": devices }).to_string()).unwrap();
    assert_eq!(
        known_from_path(&path).unwrap(),
        [(id(1).parse().unwrap(), profile("zed", "fw16", "cagents"))]
    );
}

/// A name more for the same device is no other computer to update, only
/// another way to it, and one the person keeps apart says so.
#[cfg(feature = "host")]
#[test]
fn a_device_is_updated_together_with_this_computer_unless_it_says_otherwise() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("devices.json");
    let id = |number: u128| uuid::Uuid::from_u128(number).to_string();
    let devices = serde_json::json!([
        {"name": "desk", "host": "desk.lan", "device_id": id(1)},
        {"name": "desk-vpn", "host": "10.0.0.2", "device_id": id(1)},
        {"name": "server", "host": "server.lan", "update_together": false},
        {"name": "shared", "host": "shared.lan", "device_id": id(2)},
        {"name": "shared-vpn", "host": "10.0.0.3", "device_id": id(2), "update_together": false},
        {"name": "nas-relay", "carrier": {"kind": "relay"}, "device_id": id(3), "update_together": false},
        {"name": "nas", "host": "nas.lan", "device_id": id(3)},
        {"name": "mac", "host": "mac.lan", "update_together": true},
        {"name": "later", "host": "-oProxyCommand=true"},
    ]);
    fs::write(&path, serde_json::json!({ "devices": devices }).to_string()).unwrap();
    let linked = linked_from_path(&path).unwrap();
    let linked: Vec<_> = linked
        .iter()
        .map(|linked| {
            let also = linked.also.iter().map(|device| device.name.as_str());
            let name = linked.device.name.as_str();
            (name, also.collect::<Vec<_>>(), linked.together)
        })
        .collect();
    let expected = [
        ("desk", vec!["desk-vpn"], true),
        ("server", vec![], false),
        ("shared", vec!["shared-vpn"], false),
        ("nas", vec![], false),
        ("mac", vec![], true),
    ];
    assert_eq!(linked, expected);
}

#[test]
fn only_another_carrier_can_leave_out_the_host() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("devices.json");
    for carrier in [
        "",
        r#", "carrier": null"#,
        r#", "carrier": {"kind": "ssh"}"#,
    ] {
        fs::write(
            &path,
            format!(r#"{{"devices":[{{"name":"build"{carrier}}}]}}"#),
        )
        .unwrap();
        let listed = list_with_problems_from_path(&path).unwrap();
        let problem = listed[0].1.as_deref().unwrap();
        assert!(problem.contains("it has no `host`"), "{problem}");
        saved_from_path(&path, "build").unwrap_err();
    }
}

/// A process that outlives the change, as the background service does, goes
/// to the device saved now the next time it connects.
#[test]
fn a_changed_device_is_connected_anew_and_an_unchanged_one_is_not() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("devices.json");
    let id = || {
        uuid::Uuid::new_v4()
            .to_string()
            .parse::<DeviceId>()
            .unwrap()
    };
    let bind = |id| {
        let mut config = read_configuration(&path).unwrap();
        config.document.devices[0].device_id = Some(id);
        persist_binding(&configuration_target(&path).unwrap(), &config).unwrap();
    };
    // As a person removes a device by hand and saves its name again.
    let save_again = |host| {
        fs::write(&path, r#"{"devices":[]}"#).unwrap();
        save_to_path(&path, profile("build", host, "cagents")).unwrap();
    };
    let registry = DeviceRegistry::new();
    let connect = || registry.connect_saved_from(path.clone(), "build");
    let is_closed = |endpoint: DeviceEndpoint| {
        endpoint
            .0
            .unwrap()
            .closed
            .load(std::sync::atomic::Ordering::Acquire)
    };

    save_to_path(&path, profile("build", "10.0.0.4", "cagents")).unwrap();
    let first = connect().unwrap();
    assert_eq!(connect().unwrap(), first);
    // Another process learned its ID.
    bind(id());
    assert_eq!(connect().unwrap(), first);

    // Nothing is given while what is saved can't be read, or once it is gone,
    // and what was connected stays for when it is back.
    let saved = fs::read(&path).unwrap();
    for unusable in ["{", r#"{"devices":[]}"#] {
        fs::write(&path, unusable).unwrap();
        assert!(connect().is_err(), "{unusable}");
        assert!(!is_closed(first));
    }
    fs::write(&path, saved).unwrap();
    assert_eq!(connect().unwrap(), first);

    save_again("10.0.0.9");
    let second = connect().unwrap();
    assert_ne!(second, first);
    assert_eq!(second.profile().unwrap().host, "10.0.0.9");
    assert!(is_closed(first));
    assert_eq!(registry.remote_by_name("build"), Some(second));
    assert_eq!(connect().unwrap(), second);
}

/// The new connection is nobody's to use until the old one has ended.
#[test]
fn a_changed_device_is_closed_before_it_is_connected_anew() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("devices.json");
    let registry = DeviceRegistry::new();
    let connect = || registry.connect_saved_from(path.clone(), "build").unwrap();
    save_to_path(&path, profile("build", "10.0.0.4", "cagents")).unwrap();
    let first = connect();
    fs::write(&path, r#"{"devices":[]}"#).unwrap();
    save_to_path(&path, profile("build", "10.0.0.9", "cagents")).unwrap();

    // Closing waits for a bridge being made, as it does here.
    let making = first.0.unwrap().bridges.lock().unwrap();
    let second = thread::scope(|scope| {
        let connecting = scope.spawn(connect);
        thread::sleep(Duration::from_millis(50));
        assert_eq!(registry.remote_by_name("build"), Some(first));
        assert!(!connecting.is_finished());
        drop(making);
        connecting.join().unwrap()
    });
    assert_ne!(second, first);
    assert!(first.existing_socket_path().is_err());
    assert_eq!(registry.remote_by_name("build"), Some(second));
}

/// Another computer can take over an address, and only its ID tells.
#[test]
fn a_device_saved_with_another_id_is_connected_anew() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("devices.json");
    let id = || {
        uuid::Uuid::new_v4()
            .to_string()
            .parse::<DeviceId>()
            .unwrap()
    };
    let save_with = |id| {
        fs::write(&path, r#"{"devices":[]}"#).unwrap();
        save_to_path(&path, profile("build", "10.0.0.4", "cagents")).unwrap();
        if let Some(id) = id {
            let mut config = read_configuration(&path).unwrap();
            config.document.devices[0].device_id = Some(id);
            persist_binding(&configuration_target(&path).unwrap(), &config).unwrap();
        }
    };
    let registry = DeviceRegistry::new();
    let connect = || registry.connect_saved_from(path.clone(), "build").unwrap();

    let (old, new) = (id(), id());
    save_with(Some(old));
    let first = connect();
    assert_eq!(first.device_id(), Some(old));
    save_with(Some(new));
    let second = connect();
    assert_ne!(second, first);
    assert_eq!(second.device_id(), Some(new));
    assert_eq!(connect(), second);

    // Saved again, and not connected since.
    save_with(None);
    let third = connect();
    assert_ne!(third, second);
    assert_eq!(third.device_id(), None);

    // A version from before IDs drops one from the profile, which is not
    // another computer while no other file held it.
    let write = |id: serde_json::Value| {
        let device = serde_json::json!({"name": "early", "host": "10.0.0.7", "device_id": id});
        fs::write(&path, serde_json::json!({"devices": [device]}).to_string()).unwrap();
    };
    let connect = || registry.connect_saved_from(path.clone(), "early").unwrap();
    write(serde_json::json!(new));
    let early = connect();
    write(serde_json::Value::Null);
    assert_eq!(connect(), early);
}

#[test]
fn older_client_editing_devices_json_preserves_saved_bindings() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("devices.json");
    let build_id: DeviceId = uuid::Uuid::new_v4().to_string().parse().unwrap();
    save_to_path(&path, profile("build", "fw16", "cagents")).unwrap();
    {
        let mut config = read_configuration(&path).unwrap();
        config.document.devices[0].device_id = Some(build_id);
        persist_binding(&path, &config).unwrap();
    }

    // Simulate a pre-device-identity build reading devices.json, adding another
    // profile, and writing back only the fields it knows about.
    let legacy_rewrite = serde_json::json!({
        "devices": [
            {
                "name": "build",
                "host": "fw16",
                "executable": "cagents"
            },
            {
                "name": "other",
                "host": "other-host",
                "executable": "cagents"
            }
        ]
    });
    fs::write(&path, serde_json::to_vec_pretty(&legacy_rewrite).unwrap()).unwrap();

    let saved = read_devices(&path).unwrap();
    assert_eq!(saved.len(), 2);
    assert_eq!(saved[0].device.name, "build");
    assert_eq!(saved[0].device_id, Some(build_id));
    assert_eq!(saved[1].device.name, "other");
    assert_eq!(saved[1].device_id, None);
    assert_eq!(saved_name(build_id).as_deref(), Some("build"));

    // A later save from the current build keeps the recovered binding and
    // restores it into devices.json as well.
    save_to_path(&path, profile("third", "third-host", "cagents")).unwrap();
    let written: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        written["devices"][0]["device_id"],
        serde_json::json!(build_id.to_string())
    );
    assert_eq!(read_devices(&path).unwrap()[0].device_id, Some(build_id));
}

/// Saves "build" with one ID in `devices.json` and another in the bindings
/// file, beside "studio", whose ID only the bindings file holds.
fn write_conflicting_ids(path: &Path) -> (DeviceId, DeviceId, DeviceId) {
    let id = |n: u128| -> DeviceId { uuid::Uuid::from_u128(n).to_string().parse().unwrap() };
    let (in_registry, in_bindings, studio) = (id(1), id(2), id(3));
    let devices = serde_json::json!([
        {"name": "build", "host": "fw16", "device_id": in_registry},
        {"name": "studio", "host": "studio.lan"},
    ]);
    fs::write(path, serde_json::json!({ "devices": devices }).to_string()).unwrap();
    let bindings = serde_json::json!({"build": in_bindings, "studio": studio});
    fs::write(
        path.with_file_name(DEVICE_BINDINGS_FILE_NAME),
        serde_json::json!({ "bindings": bindings }).to_string(),
    )
    .unwrap();
    (in_registry, in_bindings, studio)
}

#[test]
fn conflicting_saved_device_ids_refuse_that_device_alone() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("devices.json");
    let (in_registry, in_bindings, studio_id) = write_conflicting_ids(&path);
    let build = profile("build", "fw16", "cagents");
    let studio = profile("studio", "studio.lan", "cagents");
    let registry = DeviceRegistry::new();
    let refused = |error: io::Error| {
        assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
        let error = error.to_string();
        // Which IDs, in which files, and where those are.
        for named in [
            in_registry.to_string(),
            in_bindings.to_string(),
            "devices.json".into(),
            DEVICE_BINDINGS_FILE_NAME.into(),
            directory
                .path()
                .canonicalize()
                .unwrap()
                .display()
                .to_string(),
        ] {
            assert!(error.contains(&named), "{named}: {error}");
        }
        assert!(error.contains("remove build from both"), "{error}");
    };

    // Both are listed, and only the one in doubt says why it can't be used.
    assert_eq!(
        list_from_path(&path).unwrap(),
        [build.clone(), studio.clone()]
    );
    let listed = list_with_problems_from_path(&path).unwrap();
    assert_eq!(listed[0].0, build);
    refused(io::Error::new(
        io::ErrorKind::InvalidData,
        listed[0].1.clone().unwrap(),
    ));
    assert_eq!(listed[1], (studio.clone(), None));

    let check = || {
        refused(saved_from_path(&path, "build").unwrap_err());
        refused(
            registry
                .connect_saved_from(path.clone(), "build")
                .unwrap_err(),
        );
        assert_eq!(registry.remote_by_name("build"), None);
        refused(save_to_path(&path, build.clone()).unwrap_err());
        // As the app adds it again, with its own default program.
        for again in [
            profile("build", "fw16", "~/.local/bin/cagents"),
            profile("build", "elsewhere", "cagents"),
        ] {
            refused(save_to_path(&path, again).unwrap_err());
        }

        assert_eq!(
            saved_from_path(&path, "studio").unwrap(),
            Some(studio.clone())
        );
        assert_eq!(
            known_from_path(&path).unwrap(),
            [(studio_id, studio.clone())]
        );
        let connected = registry.connect_saved_from(path.clone(), "studio").unwrap();
        assert_eq!(connected.device_id(), Some(studio_id));
        save_to_path(&path, studio.clone()).unwrap();
    };
    check();

    // Neither saving another device nor its first connection settles which
    // ID is right.
    save_to_path(&path, profile("attic", "attic.lan", "cagents")).unwrap();
    let attic_id: DeviceId = uuid::Uuid::from_u128(4).to_string().parse().unwrap();
    identity::Binding::new(path.clone(), None)
        .check(&profile("attic", "attic.lan", "cagents"), Some(attic_id))
        .unwrap();
    let read = |path: &Path| -> serde_json::Value {
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    };
    let bindings = path.with_file_name(DEVICE_BINDINGS_FILE_NAME);
    let written = read(&path);
    let written_build = written["devices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|device| device["name"] == "build")
        .unwrap();
    assert_eq!(written_build["device_id"], serde_json::json!(in_registry));
    assert_eq!(
        read(&bindings)["bindings"],
        serde_json::json!({"attic": attic_id, "build": in_bindings, "studio": studio_id})
    );
    fs::write(
        &path,
        serde_json::json!({"devices": [
            {"name": "build", "host": "fw16", "device_id": in_registry},
            {"name": "studio", "host": "studio.lan"},
        ]})
        .to_string(),
    )
    .unwrap();
    check();

    // Made to agree by hand, it connects again.
    fs::write(
        &bindings,
        serde_json::json!({"bindings": {"build": in_registry, "studio": studio_id}}).to_string(),
    )
    .unwrap();
    let connected = registry.connect_saved_from(path.clone(), "build").unwrap();
    assert_eq!(connected.device_id(), Some(in_registry));
}

/// `bad` is refused with `fault` and where to correct it wherever it could be
/// used, while "studio" beside it works.
fn assert_refused_alone(path: &Path, bad: &Device, fault: &str, studio_id: DeviceId) {
    let studio = profile("studio", "studio.lan", "cagents");
    let directory = path.parent().unwrap().canonicalize().unwrap();
    let refused = |error: io::Error| {
        assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
        let error = error.to_string();
        for named in [fault, "build", directory.to_str().unwrap()] {
            assert!(error.contains(named), "{named}: {error}");
        }
    };
    let listed = list_with_problems_from_path(path).unwrap();
    let find = |name: &str| {
        listed
            .iter()
            .find(|(device, _)| device.name == name)
            .unwrap()
    };
    let problem = find("build").1.clone().unwrap();
    refused(io::Error::new(io::ErrorKind::InvalidData, problem));
    assert_eq!(find("studio"), &(studio.clone(), None));
    assert_eq!(list_from_path(path).unwrap().len(), listed.len());

    let registry = DeviceRegistry::new();
    refused(saved_from_path(path, "build").unwrap_err());
    refused(
        registry
            .connect_saved_from(path.to_owned(), "build")
            .unwrap_err(),
    );
    assert_eq!(registry.remote_by_name("build"), None);
    refused(save_to_path(path, bad.clone()).unwrap_err());

    // One connected before the entry went bad: it is neither given out nor
    // bound any more, and is told why.
    let any_id: DeviceId = uuid::Uuid::from_u128(9).to_string().parse().unwrap();
    let context = |id: Option<DeviceId>| {
        let binding = identity::Binding::with_mirror_state(path.to_owned(), id, id.is_some());
        ConnectionContext::with_binding(bad.clone(), Some(binding))
    };
    registry.insert(context(Some(any_id)));
    refused(
        registry
            .connect_saved_from(path.to_owned(), "build")
            .unwrap_err(),
    );
    refused(context(Some(any_id)).verify_saved().unwrap_err());
    let unbound = identity::Binding::new(path.to_owned(), None);
    refused(unbound.refresh_expected(bad).unwrap_err());
    match unbound.check(bad, Some(any_id)).unwrap_err() {
        IdentityError::Configuration { source, .. } => refused(source),
        other => panic!("{other}"),
    }

    assert_eq!(
        saved_from_path(path, "studio").unwrap(),
        Some(studio.clone())
    );
    let known = known_from_path(path).unwrap();
    assert!(known.contains(&(studio_id, studio.clone())), "{known:?}");
    assert!(
        known.iter().all(|(_, device)| device.name != "build"),
        "{known:?}"
    );
    let connected = registry
        .connect_saved_from(path.to_owned(), "studio")
        .unwrap();
    assert_eq!(connected.device_id(), Some(studio_id));
    save_to_path(path, studio).unwrap();
}

/// Saves "attic" and connects to it for the first time, which rewrites both
/// files.
fn save_and_bind_another(path: &Path) {
    let attic = profile("attic", "attic.lan", "cagents");
    let attic_id: DeviceId = uuid::Uuid::from_u128(4).to_string().parse().unwrap();
    save_to_path(path, attic.clone()).unwrap();
    identity::Binding::new(path.to_owned(), None)
        .check(&attic, Some(attic_id))
        .unwrap();
}

#[test]
fn a_bad_entry_is_refused_alone_and_kept_as_typed() {
    let studio_id: DeviceId = uuid::Uuid::from_u128(3).to_string().parse().unwrap();
    let old_id = uuid::Uuid::from_u128(1).to_string();
    for (entry, fault) in [
        (
            r#"{"name":"build", "host":"fw16",  "device_id":"not-an-id", "mine":1}"#,
            "its `device_id` isn't a device ID",
        ),
        (
            r#"{"name":"build","host":"fw16","device_id":7}"#,
            "its `device_id` isn't a device ID",
        ),
        (
            r#"{"name":"build","host":"-oProxyCommand=x"}"#,
            "its `host` is empty",
        ),
        (r#"{"host":"fw 16", "name":"build"}"#, "its `host` is empty"),
        (
            r#"{"name":"build","host":["fw16"]}"#,
            "its `host` isn't text",
        ),
        (r#"{"name":"build"}"#, "it has no `host`"),
        (
            r#"{"name":"build","host":"fw16","host":"other"}"#,
            "it has more than one `host`. Correct",
        ),
        (
            r#"{"name":"build","host":"fw16","executable":"a","executable":"b"}"#,
            "it has more than one `executable`. Correct",
        ),
        (
            r#"{"name":"build","host":"fw16","device_id":"x","device_id":null}"#,
            "it has more than one `device_id`. Correct",
        ),
        (
            r#"{"name":"build","host":"fw16","executable":""}"#,
            "its `executable` is empty",
        ),
        (
            r#"{"name":"build","host":"fw16","executable":"a\u0007"}"#,
            "its `executable` is empty",
        ),
        (
            r#"{"name":"build","host":"fw16","executable":null}"#,
            "its `executable` isn't text",
        ),
        (
            r#"["build", "fw16", "cagents", null, "not-an-id"]"#,
            "its `device_id` isn't a device ID",
        ),
        (r#"["build"]"#, "it has no `host`"),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("devices.json");
        let bindings = path.with_file_name(DEVICE_BINDINGS_FILE_NAME);
        let write = |entry: &str| {
            fs::write(
                &path,
                format!(r#"{{"devices":[{entry},{{"name":"studio","host":"studio.lan"}}]}}"#),
            )
            .unwrap();
        };
        write(entry);
        fs::write(
            &bindings,
            format!(r#"{{"bindings":{{"build":"{old_id}","studio":"{studio_id}"}}}}"#),
        )
        .unwrap();

        let build = profile("build", "fw16", "cagents");
        assert_refused_alone(&path, &build, fault, studio_id);
        save_and_bind_another(&path);
        let written = fs::read_to_string(&path).unwrap();
        assert!(written.contains(entry), "{entry}: {written}");
        let written = fs::read_to_string(&bindings).unwrap();
        assert!(written.contains(&old_id), "{written}");
        assert_refused_alone(&path, &build, fault, studio_id);

        // Nothing that only lists the device is given a host or program that
        // was refused, nor one of two.
        let listed = list_from_path(&path).unwrap();
        let listed = listed.iter().find(|device| device.name == "build").unwrap();
        assert!(
            ["", "fw16"].contains(&listed.host.as_str()),
            "{}",
            listed.host
        );
        assert_eq!(listed.executable, "cagents");
        if entry.contains("other") {
            assert_eq!(listed.host, "");
        }

        // Corrected by hand, it is the device it was.
        write(r#"{"name":"build","host":"fw16"}"#);
        let connected = DeviceRegistry::new()
            .connect_saved_from(path.clone(), "build")
            .unwrap();
        assert_eq!(connected.device_id(), Some(old_id.parse().unwrap()));
    }
}

#[test]
fn every_fault_of_an_entry_is_told_at_once() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("devices.json");
    fs::write(
        &path,
        r#"{"devices":[{"name":"build","host":"","executable":"","device_id":"x"}]}"#,
    )
    .unwrap();
    let error = saved_from_path(&path, "build").unwrap_err().to_string();
    for field in ["`host`", "`executable`", "`device_id`"] {
        assert!(error.contains(field), "{field}: {error}");
    }
}

#[test]
fn a_bad_id_among_the_bindings_is_refused_alone_and_kept_as_typed() {
    let studio_id: DeviceId = uuid::Uuid::from_u128(3).to_string().parse().unwrap();
    let in_registry = uuid::Uuid::from_u128(1).to_string();
    let build = profile("build", "fw16", "cagents");
    let twice = format!(r#""{in_registry}","build": "{studio_id}""#);
    for (typed, fault) in [
        (r#""not-an-id""#, "isn't a device ID"),
        ("null", "isn't a device ID"),
        (r#"{"id": 7}"#, "isn't a device ID"),
        (twice.as_str(), "more than once"),
    ] {
        for (saved_id, remedy) in [
            (
                format!(r#","device_id":"{in_registry}""#),
                in_registry.as_str(),
            ),
            (String::new(), "as a new device"),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("devices.json");
            let bindings = path.with_file_name(DEVICE_BINDINGS_FILE_NAME);
            fs::write(
                &path,
                format!(
                    r#"{{"devices":[{{"name":"build","host":"fw16"{saved_id}}},{{"name":"studio","host":"studio.lan"}}]}}"#
                ),
            )
            .unwrap();
            fs::write(
                &bindings,
                format!(r#"{{"bindings":{{"build":{typed},"studio":"{studio_id}"}}}}"#),
            )
            .unwrap();

            assert_refused_alone(&path, &build, fault, studio_id);
            assert_refused_alone(&path, &build, remedy, studio_id);
            save_and_bind_another(&path);
            let written = fs::read_to_string(&bindings).unwrap();
            for value in typed.split(r#","build": "#) {
                assert!(
                    written.contains(&format!(r#""build": {value}"#)),
                    "{written}"
                );
            }
            assert_refused_alone(&path, &build, remedy, studio_id);

            // Taken out by hand, the device connects as the message says.
            fs::write(
                &bindings,
                format!(r#"{{"bindings":{{"studio":"{studio_id}"}}}}"#),
            )
            .unwrap();
            let connected = DeviceRegistry::new()
                .connect_saved_from(path.clone(), "build")
                .unwrap();
            assert_eq!(
                connected.device_id(),
                (!saved_id.is_empty()).then(|| in_registry.parse().unwrap())
            );
        }
    }
}

/// A device can be saved under a name the bindings file has a bad ID for.
#[test]
fn a_bad_id_of_a_removed_device_does_not_refuse_a_new_one() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("devices.json");
    fs::write(
        path.with_file_name(DEVICE_BINDINGS_FILE_NAME),
        r#"{"bindings":{"build":"not-an-id"}}"#,
    )
    .unwrap();
    let build = profile("build", "fw16", "cagents");
    save_to_path(&path, build.clone()).unwrap();
    assert_eq!(saved_from_path(&path, "build").unwrap(), Some(build));
}

/// What can't be blamed on one device by name still refuses them all, and the
/// message says where to look.
#[test]
fn faults_of_the_whole_file_refuse_every_device_and_say_where() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("devices.json");
    let studio = r#"{"name":"studio","host":"studio.lan"}"#;
    let refused = |document: &str, expected: &[&str]| {
        fs::write(&path, document).unwrap();
        let error = saved_from_path(&path, "studio").unwrap_err().to_string();
        assert!(error.contains("devices.json"), "{error}");
        for expected in expected {
            assert!(error.contains(expected), "{expected}: {error}");
        }
        save_to_path(&path, profile("attic", "attic.lan", "cagents")).unwrap_err();
        assert_eq!(fs::read_to_string(&path).unwrap(), document);
    };
    refused(
        &format!("{{\"devices\":[\n{studio},\n{{\"name\" \"build\"}}]}}"),
        &["line 3 column"],
    );
    refused("[]", &["line 1 column"]);
    refused(r#"{"devices":{}}"#, &["line 1 column"]);
    for (entry, fault) in [
        (r#"{"host":"fw16"}"#, "has no `name`"),
        (r#"{"name":7,"host":"fw16"}"#, "isn't text"),
        (r#"{"name":"local","host":"fw16"}"#, "can't be used"),
        (
            r#"{"name":"a","name":"b","host":"h"}"#,
            "more than one `name`",
        ),
        ("7", "isn't a device"),
    ] {
        refused(
            &format!(r#"{{"devices":[{studio},{entry}]}}"#),
            &["Entry 2", fault],
        );
    }
    refused(
        &format!(r#"{{"devices":[{studio},{studio}]}}"#),
        &["is named studio. Rename or remove all but one"],
    );
    // A bad entry still holds its name.
    refused(
        &format!(r#"{{"devices":[{studio},{{"name":"studio","host":""}}]}}"#),
        &["is named studio. Rename or remove all but one"],
    );
}

/// A process that connected to a device before its saved IDs came to differ
/// is given it no more, whichever of the two it knows it by.
#[test]
fn a_connected_device_is_refused_once_its_saved_ids_differ() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("devices.json");
    let (in_registry, in_bindings, studio_id) = write_conflicting_ids(&path);
    for known in [None, Some(in_registry), Some(in_bindings)] {
        let context = |name: &str, host: &str, id| {
            ConnectionContext::with_binding(
                profile(name, host, "cagents"),
                Some(identity::Binding::with_mirror_state(
                    path.clone(),
                    id,
                    id.is_some(),
                )),
            )
        };
        let registry = DeviceRegistry::new();
        registry.insert(context("build", "fw16", known));
        for error in [
            registry
                .connect_saved_from(path.clone(), "build")
                .unwrap_err(),
            context("build", "fw16", known).verify_saved().unwrap_err(),
        ] {
            assert!(
                error.to_string().contains("saved IDs of build differ"),
                "{error}"
            );
        }

        let studio = registry.insert(context("studio", "studio.lan", Some(studio_id)));
        assert_eq!(
            registry.connect_saved_from(path.clone(), "studio").unwrap(),
            studio
        );
        context("studio", "studio.lan", Some(studio_id))
            .verify_saved()
            .unwrap();
    }
}

#[test]
fn device_bindings_store_enforces_safety_bounds_and_keeps_extensions() {
    use std::os::unix::fs::symlink;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("devices.json");
    let bindings = directory.path().join(DEVICE_BINDINGS_FILE_NAME);
    let build_id: DeviceId = uuid::Uuid::new_v4().to_string().parse().unwrap();
    fs::write(
        &path,
        r#"{"devices":[{"name":"build","host":"fw16","carrier":null,"device_id":null,"null_meta":null}]}"#,
    )
    .unwrap();
    fs::write(
        &bindings,
        format!(r#"{{"future_bindings_field":{{"v":1}},"bindings":{{"build":"{build_id}"}}}}"#),
    )
    .unwrap();

    let saved = read_devices(&path).unwrap();
    assert!(saved[0].carrier.is_none());
    assert_eq!(saved[0].device_id, Some(build_id));
    save_to_path(&path, profile("other", "other-host", "cagents")).unwrap();
    let written_registry: serde_json::Value =
        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        written_registry["devices"][0]["null_meta"],
        serde_json::Value::Null
    );
    // Trigger a rewrite of device-bindings.json by binding "other" and verify
    // both 0o600 permissions and preservation of unknown top-level metadata.
    let other_id: DeviceId = uuid::Uuid::new_v4().to_string().parse().unwrap();
    {
        let mut config = read_configuration(&path).unwrap();
        config
            .document
            .devices
            .iter_mut()
            .find(|saved| saved.device.name == "other")
            .unwrap()
            .device_id = Some(other_id);
        persist_binding(&path, &config).unwrap();
    }
    let written_bindings: serde_json::Value =
        serde_json::from_slice(&fs::read(&bindings).unwrap()).unwrap();
    assert_eq!(
        written_bindings["future_bindings_field"],
        serde_json::json!({"v": 1})
    );
    assert_eq!(
        written_bindings["bindings"]["other"],
        serde_json::json!(other_id.to_string())
    );

    // Corrupt, invalid-name, >64-entry, oversized, directory,
    // dangling-symlink, and live-symlink bindings files fail closed. A
    // repeated name costs only its device.
    let mode = fs::metadata(&bindings).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    fs::write(&bindings, b"{not json").unwrap();
    assert!(read_devices(&path).is_err());

    fs::write(
        &bindings,
        format!(r#"{{"bindings":{{"build":"{build_id}","build":"{other_id}"}}}}"#),
    )
    .unwrap();
    for saved in read_devices(&path).unwrap() {
        assert_eq!(
            saved.problem.is_some(),
            saved.device.name == "build",
            "{saved:?}"
        );
    }

    fs::write(
        &bindings,
        format!(r#"{{"bindings":{{"local":"{build_id}"}}}}"#),
    )
    .unwrap();
    assert!(read_devices(&path).is_err());

    let too_many: serde_json::Map<String, serde_json::Value> = (0..=MAX_DEVICES)
        .map(|i| (format!("d{i}"), serde_json::json!(build_id.to_string())))
        .collect();
    fs::write(
        &bindings,
        serde_json::to_vec(&serde_json::json!({ "bindings": too_many })).unwrap(),
    )
    .unwrap();
    assert!(
        read_devices(&path)
            .unwrap_err()
            .to_string()
            .contains("64 devices")
    );

    let mut oversized = format!(r#"{{"bindings":{{"build":"{build_id}"}}}}"#).into_bytes();
    oversized.resize(MAX_CONFIGURATION_BYTES + 1, b' ');
    fs::write(&bindings, &oversized).unwrap();
    assert!(
        read_devices(&path)
            .unwrap_err()
            .to_string()
            .contains("64 KiB")
    );

    fs::remove_file(&bindings).unwrap();
    fs::create_dir(&bindings).unwrap();
    assert_eq!(
        read_devices(&path).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );

    fs::remove_dir(&bindings).unwrap();
    let missing_target = directory.path().join("missing-target.json");
    symlink(&missing_target, &bindings).unwrap();
    assert!(read_devices(&path).is_err());

    fs::remove_file(&bindings).unwrap();
    let target = directory.path().join("elsewhere.json");
    fs::write(&target, r#"{"bindings":{}}"#).unwrap();
    symlink(&target, &bindings).unwrap();
    assert!(read_devices(&path).is_err());
}

#[test]
fn device_save_covers_positional_entries_pruning_mirroring_and_tight_limit() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("devices.json");
    let bindings = directory.path().join(DEVICE_BINDINGS_FILE_NAME);
    let build_id: DeviceId = uuid::Uuid::new_v4().to_string().parse().unwrap();

    // 4- and 5-element legacy positional entries parse carrier and device_id;
    // trailing 6th element costs that entry.
    fs::write(
        &path,
        format!(
            r#"{{"devices":[["build","fw16","cagents",{{"kind":"ssh"}},"{build_id}"],["other","h2","cagents",null]]}}"#
        ),
    )
    .unwrap();
    let saved = read_devices(&path).unwrap();
    assert_eq!(
        saved[0].carrier.as_deref().unwrap().get(),
        r#"{"kind":"ssh"}"#
    );
    assert_eq!(saved[0].device_id, Some(build_id));
    assert!(saved[1].carrier.is_none());
    assert_eq!(saved[1].device_id, None);
    fs::write(
        &path,
        format!(r#"{{"devices":[["build","fw16","cagents",null,"{build_id}","extra"]]}}"#),
    )
    .unwrap();
    assert!(read_devices(&path).unwrap()[0].problem.is_some());

    // Re-saving an unchanged #7672-style profile mirrors its binding into
    // device-bindings.json without modifying devices.json.
    let raw =
        format!(r#"{{"devices":[{{"name":"build","host":"fw16","device_id":"{build_id}"}}]}}"#);
    fs::write(&path, &raw).unwrap();
    assert!(!bindings.exists());
    save_to_path(&path, profile("build", "fw16", "cagents")).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), raw);
    assert!(bindings.exists());

    // Removing a bound device from devices.json and saving another prunes the
    // stale entry from device-bindings.json.
    fs::write(&path, r#"{"devices":[]}"#).unwrap();
    save_to_path(&path, profile("fresh", "h3", "cagents")).unwrap();
    let stored: serde_json::Value = serde_json::from_slice(&fs::read(&bindings).unwrap()).unwrap();
    assert_eq!(stored["bindings"], serde_json::json!({}));

    // Tight 64 KiB boundary: compact JSON at exact 65,536 bytes succeeds, and
    // adding a device when restoring sidecar-only device_id would overflow 64 KiB
    // still succeeds while retaining the binding in device-bindings.json.
    let tight_dir = tempfile::tempdir().unwrap();
    let tight_path = tight_dir.path().join("devices.json");
    let tight_bindings = tight_dir.path().join(DEVICE_BINDINGS_FILE_NAME);
    let tight_id: DeviceId = uuid::Uuid::new_v4().to_string().parse().unwrap();
    fs::write(
        &tight_bindings,
        format!(r#"{{"bindings":{{"a":"{tight_id}"}}}}"#),
    )
    .unwrap();
    // Choose padding so compact JSON for [a, b] WITHOUT a's device_id is
    // exactly MAX_CONFIGURATION_BYTES (65,536 bytes), while WITH a's device_id
    // (or pretty-printed) it would exceed MAX_CONFIGURATION_BYTES.
    let new_entry = profile("b", "hb", "cagents");
    let probe = serde_json::json!({
        "devices": [
            {"name": "a", "host": "ha", "executable": "cagents", "pad": ""},
            {"name": "b", "host": "hb", "executable": "cagents"}
        ]
    });
    let base_len = serde_json::to_vec(&probe).unwrap().len();
    let pad = "p".repeat(MAX_CONFIGURATION_BYTES - base_len);
    fs::write(
        &tight_path,
        serde_json::to_vec(&serde_json::json!({
            "devices": [
                {"name": "a", "host": "ha", "executable": "cagents", "pad": pad}
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    save_to_path(&tight_path, new_entry).unwrap();
    let final_bytes = fs::read(&tight_path).unwrap();
    assert_eq!(final_bytes.len(), MAX_CONFIGURATION_BYTES);
    let reloaded = read_devices(&tight_path).unwrap();
    assert_eq!(reloaded.len(), 2);
    assert_eq!(reloaded[0].device.name, "a");
    assert_eq!(reloaded[0].device_id, Some(tight_id));
    assert_eq!(reloaded[1].device.name, "b");
    assert_eq!(reloaded[1].device_id, None);
    assert_eq!(saved_name(tight_id).as_deref(), Some("a"));
}

#[test]
fn concurrent_saves_and_first_bind_preserve_profiles_bindings_and_metadata() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("devices.json");
    let build_id: DeviceId = uuid::Uuid::new_v4().to_string().parse().unwrap();
    fs::write(
        &path,
        serde_json::to_vec_pretty(&serde_json::json!({
            "top_meta": "keep",
            "devices": [{
                "name": "build",
                "host": "fw16",
                "executable": "cagents",
                "profile_meta": {"k": 1}
            }]
        }))
        .unwrap(),
    )
    .unwrap();

    const SAVERS: usize = 8;
    let start = Arc::new(std::sync::Barrier::new(SAVERS + 1));
    let mut workers = Vec::with_capacity(SAVERS + 1);
    {
        let path = path.clone();
        let start = start.clone();
        workers.push(thread::spawn(move || {
            let binding = identity::Binding::new(path, None);
            let build = profile("build", "fw16", "cagents");
            start.wait();
            binding.check(&build, Some(build_id)).unwrap();
        }));
    }
    for index in 0..SAVERS {
        let path = path.clone();
        let start = start.clone();
        workers.push(thread::spawn(move || {
            start.wait();
            save_to_path(&path, profile(&format!("s{index}"), "host", "cagents")).unwrap();
        }));
    }
    for worker in workers {
        worker.join().unwrap();
    }

    let saved = read_devices(&path).unwrap();
    assert_eq!(saved.len(), SAVERS + 1);
    let build = saved
        .iter()
        .find(|entry| entry.device.name == "build")
        .unwrap();
    assert_eq!(build.device_id, Some(build_id));
    let raw: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(raw["top_meta"], serde_json::json!("keep"));
    let raw_build = raw["devices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == "build")
        .unwrap();
    assert_eq!(raw_build["profile_meta"], serde_json::json!({"k": 1}));
}

#[test]
fn symlinked_devices_json_shares_bindings_with_its_target() {
    use std::os::unix::fs::symlink;
    let target_dir = tempfile::tempdir().unwrap();
    let link_dir = tempfile::tempdir().unwrap();
    let target = target_dir.path().join("devices.json");
    let link = link_dir.path().join("devices.json");
    let id: DeviceId = uuid::Uuid::new_v4().to_string().parse().unwrap();
    save_to_path(&target, profile("build", "fw16", "cagents")).unwrap();
    symlink(&target, &link).unwrap();

    let mut config = read_configuration(&link).unwrap();
    config.document.devices[0].device_id = Some(id);
    persist_binding(&configuration_target(&link).unwrap(), &config).unwrap();

    assert!(target_dir.path().join(DEVICE_BINDINGS_FILE_NAME).exists());
    assert!(!link_dir.path().join(DEVICE_BINDINGS_FILE_NAME).exists());
    assert_eq!(read_devices(&target).unwrap()[0].device_id, Some(id));
    assert_eq!(read_devices(&link).unwrap()[0].device_id, Some(id));
}

#[test]
fn device_save_writes_the_legacy_registry_bytes() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("devices.json");
    let build = profile("build", "fw16", "cagents");
    for legacy in [
        r#"{"devices":[{"name":"build","host":"fw16"}]}"#,
        r#"{"devices":[["build","fw16"]]}"#,
        r#"{"devices":[["build","fw16","cagents"]]}"#,
    ] {
        fs::write(&path, legacy).unwrap();
        assert_eq!(list_from_path(&path).unwrap(), [build.clone()]);
        assert!(read_devices(&path).unwrap()[0].carrier.is_none());
        save_to_path(&path, build.clone()).unwrap();
        assert_eq!(fs::read(&path).unwrap(), legacy.as_bytes());
    }

    save_to_path(&path, profile("backup", "other", "~/.local/bin/cagents")).unwrap();
    assert_eq!(
        fs::read(&path).unwrap(),
        br#"{
  "devices": [
    {
      "name": "backup",
      "host": "other",
      "executable": "~/.local/bin/cagents"
    },
    {
      "name": "build",
      "host": "fw16",
      "executable": "cagents"
    }
  ]
}
"#
    );
}

#[test]
fn device_save_never_writes_a_registry_its_reader_refuses() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("devices.json");
    for index in 0..MAX_DEVICES {
        save_to_path(&path, profile(&format!("d{index}"), "host", "cagents")).unwrap();
    }
    let error = save_to_path(&path, profile("extra", "host", "cagents")).unwrap_err();
    assert!(error.to_string().contains("64 devices"), "{error}");
    assert_eq!(list_from_path(&path).unwrap().len(), MAX_DEVICES);

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("devices.json");
    save_to_path(&path, profile("kept", "host", "cagents")).unwrap();
    let long = format!("/{}", "x".repeat(MAX_CONFIGURATION_BYTES));
    let error = save_to_path(&path, profile("long", "host", &long)).unwrap_err();
    assert!(error.to_string().contains("64 KiB"), "{error}");
    assert_eq!(
        list_from_path(&path).unwrap(),
        [profile("kept", "host", "cagents")]
    );
}

#[test]
fn device_save_refuses_to_repoint_a_name_and_accepts_the_same_profile() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("devices.json");
    save_to_path(&path, profile("build", "fw16", "cagents")).unwrap();
    save_to_path(&path, profile("build", "fw16", "cagents")).unwrap();
    let error = save_to_path(&path, profile("build", "other", "cagents")).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(
        list_from_path(&path).unwrap(),
        [profile("build", "fw16", "cagents")]
    );
}

#[test]
fn concurrent_device_saves_keep_every_profile() {
    const WINDOWS: usize = 16;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("devices.json");
    let start = Arc::new(std::sync::Barrier::new(WINDOWS));
    let saves = (0..WINDOWS)
        .map(|index| {
            let path = path.clone();
            let start = start.clone();
            thread::spawn(move || {
                start.wait();
                save_to_path(&path, profile(&format!("w{index}"), "host", "cagents"))
            })
        })
        .collect::<Vec<_>>();
    for save in saves {
        save.join().unwrap().unwrap();
    }
    assert_eq!(list_from_path(&path).unwrap().len(), WINDOWS);
}

#[test]
fn bridge_runtime_fallback_requires_owned_private_real_directory() {
    use std::os::unix::fs::symlink;
    let base = tempfile::tempdir().unwrap();
    let uid = unsafe { libc::geteuid() };
    let directory = base.path().join(uid.to_string());
    assert!(bridge_runtime_directory(base.path(), uid).is_err());
    fs::create_dir(&directory).unwrap();
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(
        bridge_runtime_directory(base.path(), uid).unwrap(),
        directory
    );
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(bridge_runtime_directory(base.path(), uid).is_err());
    fs::remove_dir(&directory).unwrap();
    symlink(base.path(), &directory).unwrap();
    assert!(bridge_runtime_directory(base.path(), uid).is_err());
    fs::remove_file(&directory).unwrap();
    fs::write(&directory, b"not a directory").unwrap();
    assert!(bridge_runtime_directory(base.path(), uid).is_err());
}

#[test]
fn binary_bridge_flushes_a_response_before_reading_the_next_frame() {
    struct Writer {
        pending: Vec<u8>,
        visible: std::sync::Arc<Mutex<Vec<u8>>>,
    }
    impl io::Write for Writer {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.pending.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            self.visible.lock().unwrap().extend(self.pending.drain(..));
            Ok(())
        }
    }
    struct Reader {
        visible: std::sync::Arc<Mutex<Vec<u8>>>,
        sent: bool,
    }
    impl io::Read for Reader {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            if self.sent {
                assert_eq!(*self.visible.lock().unwrap(), b"binary-response");
                return Ok(0);
            }
            self.sent = true;
            bytes[..15].copy_from_slice(b"binary-response");
            Ok(15)
        }
    }
    let visible = std::sync::Arc::new(Mutex::new(Vec::new()));
    let mut reader = Reader {
        visible: visible.clone(),
        sent: false,
    };
    let mut writer = Writer {
        visible,
        pending: Vec::new(),
    };
    assert_eq!(
        copy_flushed(&mut reader, &mut writer, |_| Ok(())).unwrap(),
        15
    );
}
#[test]
fn device_windows_are_separate_and_bounded() {
    assert_ne!(
        scoped_window_slot("a-b", "c"),
        scoped_window_slot("a", "b-c")
    );
    assert_ne!(
        scoped_window_slot("build-host", "primary"),
        "build-host-primary"
    );
    assert_eq!(
        scoped_window_slot("build-host", "primary"),
        scoped_window_slot("build-host", "primary")
    );
    crate::instance::validate_window_slot(&scoped_window_slot(
        "long-device-name",
        "a-very-long-but-valid-window-name",
    ))
    .unwrap();
}
#[test]
fn fresh_device_slots_fit_legacy_exact_reopen_without_aliasing_named_slots() {
    let fresh = fresh_window_slot();
    let named = scoped_window_slot("build-host", "primary");
    assert!(is_fresh_window_slot(&fresh));
    assert!(!is_fresh_window_slot(&named));
    assert!(!is_fresh_window_slot("device-w00000000000000*"));
    assert_eq!(fresh.len(), named.len());
    crate::instance::validate_window_slot(&fresh).unwrap();
    let args = [
        "--device",
        "build-host",
        "--device-window-scoped",
        "--window",
        &fresh,
    ]
    .map(str::to_owned);
    let exact = crate::instance::ui_options::parse(&args).unwrap().unwrap();
    assert_eq!(exact.slot, Some(fresh.as_str()));
    assert!(exact.device_window_scoped);
    assert!(!exact.new_window);
}

#[test]
fn ssh_bridge_forwards_before_an_unpublished_master_and_propagates_eof() {
    use std::io::{BufRead, Write};
    const CHILD: &str = "CAGENTS_TEST_UNPUBLISHED_SSH_MASTER";
    let Some(directory) = std::env::var_os(CHILD) else {
        let directory = tempfile::tempdir().unwrap();
        let bin = directory.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let ssh = bin.join("ssh");
        write_script(&ssh, "#!/bin/sh\nIFS= read -r request || exit 1\nprintf 'reply:%s\\n' \"$request\"\ncat >/dev/null\n").unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "device::tests::ssh_bridge_forwards_before_an_unpublished_master_and_propagates_eof", "--nocapture"])
            .env(CHILD, directory.path())
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .output().unwrap();
        assert!(
            output.status.success(),
            "isolated SSH bridge test failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    };
    let directory = PathBuf::from(directory);
    // A final-name collision is the real OpenSSH graceful fallback:
    // `ControlSocket ... already exists, disabling multiplexing`.
    fs::create_dir(directory.join("ssh-0")).unwrap();
    let mut connections = Vec::new();
    for _ in 0..2 {
        let (mut client, server) = UnixStream::pair().unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let directory = directory.clone();
        let handler = thread::spawn(move || {
            let device = Device {
                name: "fixture".into(),
                host: "fixture".into(),
                executable: "cagents".into(),
            };
            let transport = fixture_transport(device, directory);
            done_tx.send(forward(&transport, server)).unwrap();
        });
        client.write_all(b"handshake\n").unwrap();
        let mut reader = std::io::BufReader::new(client.try_clone().unwrap());
        let mut response = String::new();
        reader.read_line(&mut response).unwrap();
        assert_eq!(response, "reply:handshake\n");
        connections.push((client, reader, done_rx, handler));
    }
    // Keep the first separate stream alive while the second connects.
    // Healthy traffic must release startup coordination before its 20s
    // timeout, rather than serializing all later handshakes behind it.
    for (_, _, done, _) in &connections {
        assert!(matches!(
            done.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
    }
    for (client, mut reader, done, handler) in connections {
        client.shutdown(std::net::Shutdown::Write).unwrap();
        done.recv_timeout(Duration::from_secs(2)).unwrap().unwrap();
        assert_eq!(reader.read_line(&mut String::new()).unwrap(), 0);
        handler.join().unwrap();
    }
}

#[test]
fn ssh_forwarding_ends_an_idle_session_when_the_caller_drops_after_write_eof() {
    use std::io::{BufRead, Write};
    use std::net::Shutdown;

    let child = Command::new("/bin/sh")
        .args([
            "-c",
            "IFS= read -r request || exit 1; IFS= read -r extra && exit 2; \
                 printf 'queued:%s\\n' \"$request\"; exec /bin/sleep 30",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (mut client, server) = UnixStream::pair().unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let transport = fixture_transport(
        Device {
            name: "fixture".into(),
            host: "fixture".into(),
            executable: "cagents".into(),
        },
        directory.path().to_owned(),
    );
    let forwarding = start_fixture(child, server, Some(transport.clone())).unwrap();
    let status = forwarding.status.clone();
    let (done, settled) = std::sync::mpsc::channel();
    let device = transport.device.clone();
    let worker = thread::spawn(move || {
        let _ = done.send(forwarding.finish(&device));
    });

    client.write_all(b"operation\n").unwrap();
    client.shutdown(Shutdown::Write).unwrap();
    let mut request = String::new();
    std::io::BufReader::new(&client)
        .read_line(&mut request)
        .unwrap();
    assert_eq!(request, "queued:operation\n");

    drop(client);
    let result = settled.recv_timeout(Duration::from_secs(2));
    transport.cancelled.cancel();
    worker.join().unwrap();
    result
        .expect("abandonment did not end the idle SSH session")
        .unwrap();
    assert!(status.failure().diagnostic.is_none());
}

#[test]
fn ssh_stdio_distinguishes_write_eof_from_an_abandoned_reply_path() {
    use std::io::{Read, Write};

    for half_close in [false, true] {
        let (stdin, ssh_input) = crate::descriptor::pipe(false).unwrap();
        let (ssh_output, stdout) = crate::descriptor::pipe(false).unwrap();
        let mut ssh_input = Some(fs::File::from(ssh_input));
        let mut ssh_output = fs::File::from(ssh_output);
        let (bridge, mut daemon) = UnixStream::pair().unwrap();
        daemon
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let (done, settled) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || {
            done.send(relay_stdio(
                bridge,
                fs::File::from(stdin),
                &mut fs::File::from(stdout),
            ))
            .unwrap();
        });
        ssh_input.as_mut().unwrap().write_all(b"operation").unwrap();
        let mut request = [0; 9];
        daemon.read_exact(&mut request).unwrap();
        assert_eq!(&request, b"operation");

        if half_close {
            // SSH stdin EOF must reach the daemon without closing its
            // ability to reply or ending the bridge.
            drop(ssh_input.take());
            assert_eq!(daemon.read_to_end(&mut Vec::new()).unwrap(), 0);
            daemon.write_all(b"waiting").unwrap();
            assert!(
                crate::descriptor::wait_for_activity(
                    ssh_output.as_fd(),
                    libc::POLLIN,
                    Some(Instant::now() + Duration::from_secs(2)),
                )
                .unwrap()
            );
            let mut reply = [0; 7];
            ssh_output.read_exact(&mut reply).unwrap();
            assert_eq!(&reply, b"waiting");
        }

        // A lost SSH output reader must withdraw the connection even
        // while an operation is queued and the daemon writes nothing.
        drop(ssh_output);
        settled
            .recv_timeout(Duration::from_secs(2))
            .expect("SSH output closure left the queued operation connected")
            .unwrap();
        worker.join().unwrap();
        if !half_close {
            assert_eq!(daemon.read_to_end(&mut Vec::new()).unwrap(), 0);
        }
        assert!(daemon.write_all(b"late response").is_err());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn ssh_stdio_preserves_a_daemon_connection_reset() {
    use std::io::Write;

    let (mut bridge, daemon) = UnixStream::pair().unwrap();
    bridge.write_all(b"unread request").unwrap();
    drop(daemon);
    let (stdin, _ssh_input) = crate::descriptor::pipe(false).unwrap();
    let (_ssh_output, stdout) = crate::descriptor::pipe(false).unwrap();

    let error =
        relay_stdio(bridge, fs::File::from(stdin), &mut fs::File::from(stdout)).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
}

#[test]
fn ssh_forwarding_drop_reaps_child_and_unblocks_pipe_workers() {
    let child = Command::new("/bin/sleep")
        .arg("30")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    let (mut client, server) = UnixStream::pair().unwrap();
    // Before the guard closes the other end: Darwin refuses socket
    // options on a stream whose peer has shut down.
    client
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let forwarding = start_fixture(child, server, None).unwrap();
    let start = Instant::now();
    drop(forwarding);
    assert!(start.elapsed() < Duration::from_secs(2));
    use std::io::Read;
    assert_eq!(client.read_to_end(&mut Vec::new()).unwrap(), 0);
    // SAFETY: this exact child PID is queried without waiting or sending a
    // signal. ECHILD proves the guard has already reaped it.
    assert_eq!(
        unsafe { libc::waitpid(pid as libc::pid_t, std::ptr::null_mut(), libc::WNOHANG) },
        -1
    );
    assert_eq!(
        io::Error::last_os_error().raw_os_error(),
        Some(libc::ECHILD)
    );
}

#[test]
fn ssh_forwarding_setup_failure_reaps_child() {
    let child = Command::new("/bin/sleep")
        .arg("30")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let pid = child.id();
    let (_client, server) = UnixStream::pair().unwrap();
    assert!(start_fixture(child, server, None).is_err());
    // SAFETY: query only the child we created; no signal or blocking wait.
    assert_eq!(
        unsafe { libc::waitpid(pid as libc::pid_t, std::ptr::null_mut(), libc::WNOHANG) },
        -1
    );
    assert_eq!(
        io::Error::last_os_error().raw_os_error(),
        Some(libc::ECHILD)
    );
}

#[test]
fn a_home_relative_executable_is_expanded_by_the_devices_shell() {
    let read = |executable: &str| {
        let output = std::process::Command::new("sh")
            .args([
                "-c",
                &format!("printf %s {}", remote_executable(executable)),
            ])
            .env("HOME", "/home/a b")
            .output()
            .unwrap();
        String::from_utf8(output.stdout).unwrap()
    };
    assert_eq!(read("~/.local/bin/it's"), "/home/a b/.local/bin/it's");
    // Only a leading `~/` is the device's home; anything else is literal.
    assert_eq!(read("/opt/~/$HOME"), "/opt/~/$HOME");
    assert_eq!(read("~user/cagents"), "~user/cagents");
}

#[test]
fn streams_multiplex_over_a_private_master_and_spill_to_the_next() {
    let device = Device {
        name: "build-host".into(),
        host: "user@build-host".into(),
        executable: "/home/a b/cagents".into(),
    };
    let directory = tempfile::tempdir().unwrap();
    let transport = fixture_transport(device, directory.path().to_path_buf());
    let arguments = |control| {
        bridge_command(&transport, control)
            .get_args()
            .map(|argument| argument.to_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let plain = arguments(None);
    // On its own it adds only that it never becomes the user's master.
    let shared = plain.len() - 5;
    assert!(
        !plain[..shared]
            .iter()
            .any(|argument| argument.contains("Control"))
    );
    assert_eq!(
        plain[shared..],
        [
            "-o",
            "ControlMaster=no",
            "--",
            "user@build-host",
            "'/home/a b/cagents' daemon bridge"
        ]
    );
    let directory = Path::new("/run/user/1000/cagents/device-0123456789ab");
    let control = control_path(directory, 0).unwrap();
    assert_eq!(control, "/run/user/1000/cagents/device-0123456789ab/ssh-0");
    let multiplexed = arguments(Some(&control));
    // Options precede `--`, so the host can never be read as one.
    assert_eq!(
        multiplexed[multiplexed.len() - 3..],
        plain[plain.len() - 3..]
    );
    assert_eq!(
        multiplexed[shared..multiplexed.len() - 3],
        [
            "-o",
            "ControlMaster=auto",
            "-o",
            "ControlPath=/run/user/1000/cagents/device-0123456789ab/ssh-0",
            "-o",
            "ControlPersist=60"
        ]
    );
    // Unusable control paths fall back to one connection per stream.
    let long = Path::new("/run").join("x".repeat(90));
    assert_eq!(control_path(&long, 0), None);
    assert_eq!(control_path(Path::new("/run/user/a b"), 0), None);
    assert_eq!(control_path(Path::new("/run/user/%h"), 0), None);

    let pool = Arc::new(Mutex::new(Vec::new()));
    let mut slots = (0..=STREAMS_PER_MASTER)
        .map(|_| Slot::acquire(&pool).0)
        .collect::<Vec<_>>();
    assert_eq!(slots.pop().unwrap().index, 1);
    assert!(slots.iter().all(|slot| slot.index == 0));
    slots.pop();
    assert_eq!(Slot::acquire(&pool).0.index, 0);
}
/// A multiplexed session's SSH joins the master shared for its
/// destination; only a session that leads may become that master, in a
/// scope of its own, and the master it starts always ends a bounded time
/// after its last session. A session on its own may ride the user's own
/// master and never becomes it. No command built here ever lets a master
/// persist without a bound.
#[test]
fn a_session_shares_a_master_that_persists_for_a_bounded_time() {
    use shared_ssh::{Master, Route};
    // SSH's arguments, after any scope it starts in.
    let arguments = |command: Command| {
        let mut arguments = command
            .get_args()
            .map(|argument| argument.to_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        if command.get_program() == "systemd-run" {
            let ssh = arguments
                .windows(2)
                .position(|pair| pair == ["--", "ssh"])
                .expect("the scope runs SSH");
            let scope = arguments.drain(..ssh + 2).collect::<Vec<_>>();
            assert!(scope.iter().any(|argument| argument == "--scope"));
            assert!(scope.iter().any(|argument| argument == "--user"));
        } else {
            assert_eq!(command.get_program(), "ssh");
        }
        arguments
    };
    let master = Master {
        control: "/run/user/1000/cagents/ssh/0123456789ab-2".into(),
        generation: 2,
    };
    let lead = Route::Lead(master.clone());
    assert_eq!(
        session_ssh(&lead, None).get_program(),
        if cfg!(target_os = "linux") {
            "systemd-run"
        } else {
            "ssh"
        }
    );
    if cfg!(target_os = "linux") {
        // The scope comes from the user's own manager, whatever runtime
        // directory this process has; SSH in it gets this process's back.
        let scope = session_ssh(&lead, None);
        let environment = scope.get_envs().collect::<Vec<_>>();
        let manager = crate::user_runtime::user_manager_runtime();
        assert!(environment.contains(&(
            std::ffi::OsStr::new("XDG_RUNTIME_DIR"),
            Some(manager.as_os_str())
        )));
        assert!(environment.contains(&(std::ffi::OsStr::new("DBUS_SESSION_BUS_ADDRESS"), None)));
        if let Some(own) = std::env::var_os("XDG_RUNTIME_DIR") {
            let mut setting = std::ffi::OsString::from("--setenv=XDG_RUNTIME_DIR=");
            setting.push(own);
            assert!(scope.get_args().any(|argument| argument == setting));
        }
    }
    let plain = arguments(plain_ssh());
    // What a session adds to those: compression, whatever its route, then
    // how it shares a master.
    let options = |command: Command| {
        let added = arguments(command)[plain.len()..].to_vec();
        assert_eq!(added[..2], ["-o", "Compression=yes"]);
        added[2..].to_vec()
    };
    assert_eq!(
        options(session_ssh(&lead, None)),
        [
            "-o",
            "ControlMaster=auto",
            "-o",
            "ControlPath=/run/user/1000/cagents/ssh/0123456789ab-2",
            "-o",
            &format!(
                "ControlPersist={}",
                shared_ssh::SHARED_MASTER_PERSIST_SECONDS
            )
        ]
    );
    // A session that joins rides a master that listens, and never starts
    // one.
    assert_eq!(
        options(session_ssh(&Route::Join(master.clone()), None)),
        [
            "-o",
            "ControlMaster=no",
            "-o",
            "ControlPath=/run/user/1000/cagents/ssh/0123456789ab-2"
        ]
    );
    let alone = ["-o", "ControlMaster=no"];
    assert_eq!(options(session_ssh(&Route::Alone, None)), alone);
    for command in [ssh(None), lone_ssh()] {
        assert_eq!(arguments(command)[plain.len()..], alone);
    }
    assert!(!plain.iter().any(|argument| argument.contains("Control")));

    let persist = |command: Command| {
        let arguments = arguments(command);
        let master = arguments
            .iter()
            .any(|argument| argument == "ControlMaster=auto");
        let persist = arguments
            .iter()
            .find_map(|argument| argument.strip_prefix("ControlPersist="))
            .map(|seconds| seconds.parse::<u32>().unwrap());
        assert_eq!(master, persist.is_some(), "{arguments:?}");
        persist
    };
    let control = master.control.as_str();
    for command in [
        session_ssh(&lead, None),
        session_ssh(&Route::Join(master.clone()), None),
        session_ssh(&Route::Alone, None),
        ssh(Some(control)),
        ssh(None),
    ] {
        assert!(
            persist(command).is_none_or(|seconds| (1..=300).contains(&seconds)),
            "a master must end within minutes of its last session"
        );
    }
}

#[test]
fn session_ssh_emits_single_connect_timeout_with_override() {
    let connect_timeouts = |command: Command| {
        command
            .get_args()
            .map(|arg| arg.to_str().unwrap().to_owned())
            .filter(|arg| arg.starts_with("ConnectTimeout="))
            .collect::<Vec<_>>()
    };

    assert_eq!(
        connect_timeouts(session_ssh(&shared_ssh::Route::Alone, None)),
        [format!("ConnectTimeout={}", CONNECT_TIMEOUT.as_secs())]
    );
    assert_eq!(
        connect_timeouts(session_ssh(
            &shared_ssh::Route::Alone,
            Some(Duration::from_secs(13))
        )),
        ["ConnectTimeout=13"]
    );
    assert_eq!(
        connect_timeouts(session_ssh(&shared_ssh::Route::Alone, Some(Duration::ZERO))),
        ["ConnectTimeout=1"]
    );
    assert_eq!(
        connect_timeouts(session_ssh(
            &shared_ssh::Route::Alone,
            Some(Duration::from_millis(500))
        )),
        ["ConnectTimeout=1"]
    );
}

#[test]
fn prepared_client_matches_exact_socket_and_authority_is_take_once_and_clears_on_close() {
    use crate::{
        agent_execution::Authority,
        control::ControlClient,
        model::{BootId, HostIncarnation, HostSessionId, HostSessionProof},
        terminal_ipc::{
            ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ServerEnvelope, ServerMessage,
            ServerResponse, read_frame, write_frame,
        },
    };

    let make_client = || {
        let (client_stream, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        peer.set_write_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let worker = thread::spawn(move || {
            let hello: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
            assert!(matches!(hello.request, ClientRequest::Connect { .. }));
            let proof = HostSessionProof {
                host_session_id: HostSessionId::new("prepared-client-fixture"),
                boot_id: BootId::new("fixture-boot"),
                host_incarnation: HostIncarnation::new("fixture-incarnation"),
            };
            write_frame(
                &mut peer,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(hello.request_id),
                    proof: proof.clone(),
                    message: ServerMessage::Response {
                        response: ServerResponse::Connected {
                            proof,
                            resumed: vec![],
                        },
                    },
                },
            )
            .unwrap();
            // Wait until the client closes its end.
            assert!(read_frame::<ClientEnvelope>(&mut peer).unwrap().is_none());
        });
        let client = ControlClient::from_stream(client_stream).unwrap();
        (client, worker)
    };

    let context = ConnectionContext::new(Device {
        name: "studio".into(),
        host: "studio".into(),
        executable: default_executable(),
    });
    let socket = PathBuf::from("/tmp/prepared-client-a.sock");
    let other_socket = PathBuf::from("/tmp/prepared-client-b.sock");
    let session_a = Authority::session("session-a".into());
    let session_b = Authority::session("session-b".into());

    let (client, worker) = make_client();
    context.stash_prepared_client(socket.clone(), session_a.clone(), client);

    // Mismatched socket or authority returns None and keeps the stashed client.
    assert!(
        context
            .take_prepared_client(&other_socket, &session_a)
            .is_none()
    );
    assert!(context.take_prepared_client(&socket, &session_b).is_none());
    assert!(
        context
            .take_prepared_client(&socket, &Authority::default())
            .is_none()
    );

    // Exact match returns Some once, then None on a second take.
    let taken = context.take_prepared_client(&socket, &session_a);
    assert!(taken.is_some());
    assert!(context.take_prepared_client(&socket, &session_a).is_none());
    drop(taken);
    worker.join().unwrap();

    // Closing the context (as Cleanup::drop does) drops any stashed client and
    // refuses further stashing.
    let (client, worker) = make_client();
    context.stash_prepared_client(socket.clone(), Authority::default(), client);
    context.close();
    worker.join().unwrap();
    assert!(
        context
            .take_prepared_client(&socket, &Authority::default())
            .is_none()
    );

    let (client, worker) = make_client();
    context.stash_prepared_client(socket.clone(), Authority::default(), client);
    worker.join().unwrap();
    assert!(
        context
            .take_prepared_client(&socket, &Authority::default())
            .is_none()
    );
}
#[test]
fn default_remote_bridge_finds_the_installed_link_after_path() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("remote home");
    let path = root.path().join("path");
    let installed = home.join(".local/bin");
    fs::create_dir(&path).unwrap();
    fs::create_dir_all(&installed).unwrap();
    let executable = |directory: &Path, body: &str| {
        write_script(&directory.join("cagents"), body).unwrap();
    };
    executable(&installed, "#!/bin/sh\nprintf 'installed %s\\n' \"$*\"\n");
    let bridge = |configured: &str| {
        Command::new("/bin/sh")
            .args([
                "-c",
                &remote_cli_command(configured, "--no-start daemon bridge"),
            ])
            .env_clear()
            .env("HOME", &home)
            .env("PATH", &path)
            .output()
            .unwrap()
    };
    let found = bridge(DEFAULT_EXECUTABLE);
    assert!(found.status.success(), "{found:?}");
    assert_eq!(found.stdout, b"installed --no-start daemon bridge\n");
    let missing = bridge("custom-cagents");
    assert_eq!(missing.status.code(), Some(127));
    assert!(missing.stdout.is_empty());

    executable(
        &path,
        "#!/bin/sh\nprintf 'from PATH %s\\n' \"$*\"\nexit 127\n",
    );
    let selected = bridge(DEFAULT_EXECUTABLE);
    assert_eq!(selected.status.code(), Some(127));
    assert_eq!(selected.stdout, b"from PATH --no-start daemon bridge\n");
}

#[test]
fn remote_command_quotes_executable_and_rejects_options() {
    assert_eq!(quote("/home/a'b/cagents"), "'/home/a'\\''b/cagents'");
    assert!(
        validate(&Device {
            name: "build-host".into(),
            host: "-oProxyCommand=evil".into(),
            executable: default_executable()
        })
        .is_err()
    );
    assert!(
        validate(&Device {
            name: "local".into(),
            host: "build-host".into(),
            executable: default_executable()
        })
        .is_err()
    );
    assert!(
        validate(&Device {
            name: "build-host".into(),
            host: "user@build-host".into(),
            executable: default_executable()
        })
        .is_ok()
    );
}
