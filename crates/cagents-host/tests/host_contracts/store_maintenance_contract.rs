#![cfg(target_os = "linux")]
//! Store maintenance forwards the updater's lease to the matched daemon.

use crate::{cli, user_fixture};
use cagents::{
    control::ControlClient,
    daemon::{self, HostLease, RuntimePaths, lease_handoff::LeaseHandoff},
    instance::{self, UiUpdateGuard},
    model::HostSessionProof,
    terminal_ipc::StartupState,
};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::{
        fd::AsRawFd,
        unix::{
            fs::{DirBuilderExt, OpenOptionsExt},
            process::CommandExt,
        },
    },
    process::{Command, Output},
    time::Duration,
};

fn maintenance(lock: &File, slot: i32, arguments: &[&str]) -> Output {
    let mut command = Command::new(cli::cagents());
    command
        .arg("daemon")
        .args(arguments)
        .env("CAGENTS_DAEMON_LEASE_FD", slot.to_string());
    let source = lock.as_raw_fd();
    // SAFETY: only descriptor syscalls run after fork. The fixture owns the
    // lease, and it reopens exactly the slot the new CLI is given.
    unsafe {
        command.pre_exec(move || {
            daemon::seal_inherited_descriptors()?;
            if libc::dup2(source, slot) < 0 || libc::fcntl(slot, libc::F_SETFD, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command.output().unwrap()
}

#[test]
fn inherited_store_maintenance_forwards_reservation_to_matched_daemon() {
    if !user_fixture::enter() {
        return;
    }
    let paths = RuntimePaths::discover().unwrap();
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&paths.directory)
        .unwrap();
    // A reaped source supplies genuine exit evidence. No child besides the
    // two matched executables inherits the reservation.
    let mut source = Command::new("/usr/bin/true").spawn().unwrap();
    let source_pid = source.id();
    assert!(source.wait().unwrap().success());
    let metadata = format!("{{\"pid\":{source_pid}}}");
    let mut lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&paths.lock)
        .unwrap();
    // SAFETY: the fixture owns the live descriptor and flock takes scalar arguments.
    assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);
    lock.write_all(metadata.as_bytes()).unwrap();

    for slot in [3, 199] {
        for arguments in [&["store-schema"][..], &["downgrade-store", "22"][..]] {
            let output = maintenance(&lock, slot, arguments);
            assert!(output.status.success(), "{output:?}");
            assert!(output.stdout.is_empty(), "{output:?}");
            assert_eq!(fs::read_to_string(&paths.lock).unwrap(), metadata);
            assert!(HostLease::is_held(&paths).unwrap());
        }
    }

    let proof = HostSessionProof {
        host_session_id: "maintenance-successor".into(),
        boot_id: daemon::read_boot_id().unwrap(),
        host_incarnation: "maintenance-successor".into(),
    };
    let _successor =
        HostLease::acquire_with_handoff(&paths, &proof, Some(lock.try_clone().unwrap())).unwrap();
    for slot in [3, 199] {
        let output = maintenance(&lock, slot, &["store-schema"]);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("a cagents daemon is running"),
            "{output:?}"
        );
    }
}

struct WorkspaceDaemon;

impl WorkspaceDaemon {
    fn start(
        guard: Option<&UiUpdateGuard>,
        candidate: bool,
        lease: Option<&LeaseHandoff>,
    ) -> (Self, ControlClient) {
        let executable = cli::cagentsd().canonicalize().unwrap();
        let mut command = Command::new(cli::cagents());
        command.args(["daemon", "start"]);
        if let Some(guard) = guard {
            guard.inherit_for_install(&mut command).unwrap();
        }
        if candidate {
            command.env("CAGENTS_INSTALL_CANDIDATE_DAEMON", &executable);
        }
        if let Some(lease) = lease {
            lease.inherit(&mut command).unwrap();
        }
        let daemon = Self;
        let output = command.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let socket = RuntimePaths::discover().unwrap().socket;
        (daemon, ControlClient::connect(&socket).unwrap())
    }
}

impl Drop for WorkspaceDaemon {
    fn drop(&mut self) {
        // The User fixture has its own runtime and a single daemon at a time.
        if let Err(error) = daemon::terminate_daemon_from_lock(Duration::from_secs(5)) {
            assert!(
                std::thread::panicking(),
                "could not stop the fixture daemon: {error}"
            );
        }
    }
}

#[test]
fn a_managed_replacement_with_a_locked_workspace_is_unresolved() {
    if !user_fixture::enter() {
        return;
    }
    let run = |arguments: &[&str]| {
        Command::new(cli::cagents())
            .args(arguments)
            .output()
            .unwrap()
    };
    let (old, mut client) = WorkspaceDaemon::start(None, false, None);
    let paths = RuntimePaths::discover().unwrap();
    let identity = client.workspace_registry_identity().unwrap();
    let fixture = std::env::current_dir().unwrap();
    let census_path = fixture.join("census.json");
    let outcome_path = fixture.join("outcome.json");
    let output = run(&[
        "daemon",
        "capture-update-census",
        "--output",
        census_path.to_str().unwrap(),
    ]);
    assert!(output.status.success(), "{output:?}");
    drop(client);
    drop(old);
    let output = run(&["daemon", "downgrade-store", "34"]);
    assert!(output.status.success(), "{output:?}");
    let workspace = instance::project_dirs()
        .unwrap()
        .data_dir()
        .join("workspace-model.sqlite3");
    let lock = rusqlite::Connection::open(workspace).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert_eq!(
        lock.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
            .unwrap(),
        34
    );

    let guard = UiUpdateGuard::acquire().unwrap();
    let (candidate, mut client) = WorkspaceDaemon::start(Some(&guard), true, None);
    let state = client.startup_state().unwrap();
    let outcome = run(&[
        "--no-start",
        "daemon",
        "verify-update-census",
        "--census",
        census_path.to_str().unwrap(),
        "--outcome",
        outcome_path.to_str().unwrap(),
    ]);
    assert!(
        !outcome.status.success(),
        "unexpected usable recovery: {state:?} {outcome:?}"
    );
    let receipt: serde_json::Value =
        serde_json::from_reader(File::open(&outcome_path).unwrap()).unwrap();
    assert_eq!(receipt["outcome"]["state"], "unverified");
    assert_eq!(
        receipt["outcome"]["serving"],
        serde_json::to_value(client.proof()).unwrap()
    );
    assert!(matches!(&state, StartupState::Retained { detail } if detail.contains("workspace")));
    assert!(client.workspace_registry_identity().is_err());
    lock.execute_batch("ROLLBACK").unwrap();
    assert_eq!(client.startup_state().unwrap(), state);
    assert!(client.workspace_registry_identity().is_err());
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    let candidate_pid = daemon::lease_owner(&paths.lock, client.proof()).unwrap();
    drop(client);
    drop(candidate);

    // The released worker already passes both descriptors without the marker.
    let lease = LeaseHandoff::wait(&paths, candidate_pid).unwrap();
    let (inherited, mut client) = WorkspaceDaemon::start(Some(&guard), false, Some(&lease));
    assert!(matches!(
        client.startup_state().unwrap(),
        StartupState::Retained { .. }
    ));
    drop(lease);
    drop(client);
    drop(inherited);

    let (previous, mut client) = WorkspaceDaemon::start(Some(&guard), false, None);
    assert_eq!(client.startup_state().unwrap(), StartupState::Ready);
    assert!(client.workspace_registry_identity().is_err());
    drop(client);
    drop(previous);
    lock.execute_batch("ROLLBACK").unwrap();

    let (_candidate, mut client) = WorkspaceDaemon::start(Some(&guard), true, None);
    assert_eq!(client.startup_state().unwrap(), StartupState::Ready);
    assert_eq!(client.workspace_registry_identity().unwrap(), identity);
}
