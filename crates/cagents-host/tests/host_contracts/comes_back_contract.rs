#![cfg(target_os = "linux")]
//! A daemon that ends unasked comes back by itself, on the socket it had. One
//! that was told to stop stays away.

use crate::{host_fixture::PrivateHostFixture, private_cli_capture::DEFAULT_CLI_ENVIRONMENT};
use cagents::{
    control::{ControlClient, connect_control_socket},
    daemon::{
        HostLease, RuntimePaths, for_good::kill_for_good, peer_credentials,
        supervision::SUPERVISOR_ENV,
    },
    pinned_process::PinnedProcess,
};
use std::{
    fs,
    io::Read,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const SOON: Duration = Duration::from_secs(30);

/// A daemon with its supervisor, and whatever takes the place of either.
struct Service {
    fixture: PrivateHostFixture,
    first: Child,
}

impl Service {
    fn start() -> Self {
        let fixture = PrivateHostFixture::new_unstarted(crate::host_fixture::Options {
            daemon_environment: DEFAULT_CLI_ENVIRONMENT,
            cli_environment: DEFAULT_CLI_ENVIRONMENT,
            readiness_timeout: SOON,
            command_timeout: SOON,
            close_timeout: SOON,
        });
        let first = Self::daemon(&fixture).spawn().unwrap();
        let service = Self { fixture, first };
        service.served_by_another_than(0);
        service.supervisor();
        service
    }

    fn daemon(fixture: &PrivateHostFixture) -> Command {
        let log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(fixture.root.path().join("daemon.log"))
            .unwrap();
        let mut command =
            DEFAULT_CLI_ENVIRONMENT.command(fixture.root.path(), crate::cli::cagentsd());
        command
            .env(SUPERVISOR_ENV, "on")
            .stdout(Stdio::null())
            .stderr(log);
        command
    }

    fn socket(&self) -> PathBuf {
        self.fixture.socket_path()
    }

    /// The daemon that answers at the socket, once it isn't `earlier`.
    fn served_by_another_than(&self, earlier: u32) -> u32 {
        let deadline = Instant::now() + SOON;
        loop {
            if ControlClient::connect(&self.socket()).is_ok()
                && let Ok(connection) = connect_control_socket(&self.socket(), SOON)
                && let Ok(peer) = peer_credentials(&connection)
                && peer.pid != earlier
            {
                return peer.pid;
            }
            assert!(
                Instant::now() < deadline,
                "no other daemon than {earlier} serves: {}",
                self.log()
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Every process of this service, by its environment.
    fn processes(&self) -> Vec<(u32, String)> {
        let home = format!("HOME={}", self.fixture.root.path().join("home").display());
        fs::read_dir("/proc")
            .unwrap()
            .flatten()
            .filter_map(|entry| {
                let pid = entry.file_name().to_str()?.parse().ok()?;
                let environment = fs::read(entry.path().join("environ")).ok()?;
                environment
                    .split(|byte| *byte == 0)
                    .any(|variable| variable == home.as_bytes())
                    .then_some(())?;
                let name = fs::read_to_string(entry.path().join("comm")).ok()?;
                Some((pid, name.trim().to_owned()))
            })
            .collect()
    }

    /// The supervisor, once it holds what the next daemon needs.
    fn supervisor(&self) -> u32 {
        let lease = self.socket().with_file_name("cagentsd.lock");
        let holds_lease = |pid: u32| {
            fs::read_dir(format!("/proc/{pid}/fd")).is_ok_and(|held| {
                held.flatten()
                    .any(|held| fs::read_link(held.path()).is_ok_and(|held| held == lease))
            })
        };
        let deadline = Instant::now() + SOON;
        loop {
            if let Some((pid, _)) = self
                .processes()
                .into_iter()
                .find(|(pid, name)| name == "cagents-keeper" && holds_lease(*pid))
            {
                return pid;
            }
            assert!(Instant::now() < deadline, "no supervisor: {}", self.log());
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// The process that the lease names.
    fn recorded(&self) -> Option<u32> {
        let record = fs::read(self.socket().with_file_name("cagentsd.lock")).ok()?;
        let record: serde_json::Value = serde_json::from_slice(&record).ok()?;
        record["pid"].as_u64()?.try_into().ok()
    }

    /// Ends `daemon` as an update does that doesn't ask it.
    fn kill_for_good(&mut self, daemon: u32) {
        let socket = self.socket();
        let paths = RuntimePaths {
            lock: socket.with_file_name("cagentsd.lock"),
            directory: socket.parent().unwrap().to_owned(),
            socket,
        };
        let daemon = PinnedProcess::open(daemon).unwrap();
        assert!(kill_for_good(&paths, &daemon, SOON).unwrap());
        let _ = self.first.wait();
        let left = self.processes();
        assert!(
            left.iter()
                .all(|(_, name)| name != "cagentsd" && name != "cagents-keeper"),
            "still there: {left:?}: {}",
            self.log()
        );
        assert!(!HostLease::is_held_at(&paths.socket).unwrap());
    }

    fn log(&self) -> String {
        fs::read_to_string(self.fixture.root.path().join("daemon.log")).unwrap_or_default()
    }

    fn assert_stays_away(&mut self) {
        let deadline = Instant::now() + SOON;
        loop {
            // The first daemon is this process's child, which has to reap it.
            let _ = self.first.try_wait();
            let left = self.processes();
            if left.is_empty() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "still there: {left:?}: {}",
                self.log()
            );
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!self.socket().exists());
        assert!(!HostLease::is_held_at(&self.socket()).unwrap());
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        // Asked first, so that nobody starts another in between.
        for signal in [libc::SIGTERM, libc::SIGKILL] {
            for (pid, _) in self.processes() {
                send(pid, signal);
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            while !self.processes().is_empty() && Instant::now() < deadline {
                let _ = self.first.try_wait();
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

/// Signals a process of this test's own service.
fn send(pid: u32, signal: libc::c_int) {
    // SAFETY: kill takes scalar arguments, and the caller found the process by
    // this fixture's private home.
    unsafe { libc::kill(pid as libc::pid_t, signal) };
}

fn kill_and_see_it_gone(pid: u32) {
    let process = PinnedProcess::open_unreaped(pid).unwrap();
    send(pid, libc::SIGKILL);
    assert!(
        cagents::descriptor::wait_for_activity(
            process.exit_readiness(),
            libc::POLLIN,
            Some(Instant::now() + SOON)
        )
        .unwrap()
    );
}

fn identity(path: &Path) -> (u64, u64) {
    let metadata = fs::symlink_metadata(path).unwrap();
    (metadata.dev(), metadata.ino())
}

#[test]
fn a_killed_daemon_comes_back_on_the_same_socket() {
    let mut service = Service::start();
    let socket = identity(&service.socket());
    let first = service.first.id();
    let supervisor = service.supervisor();

    kill_and_see_it_gone(first);
    // Nobody serves right now, and still nobody is turned away.
    let waiting = ControlClient::connect(&service.socket());
    assert!(waiting.is_ok(), "{:?}: {}", waiting.err(), service.log());
    drop(waiting);

    let second = service.served_by_another_than(first);
    assert_eq!(identity(&service.socket()), socket);
    assert_eq!(service.supervisor(), supervisor);

    // It comes back every time, not only once.
    kill_and_see_it_gone(second);
    let third = service.served_by_another_than(second);
    assert_eq!(identity(&service.socket()), socket);

    send(third, libc::SIGTERM);
    service.assert_stays_away();
}

#[test]
fn a_daemon_that_was_told_to_stop_stays_away() {
    let mut service = Service::start();
    let told = service.fixture.cli(&["daemon", "stop"]);
    assert_eq!(told["stopped"], true, "{told}");
    service.assert_stays_away();

    // And its place is free for the next one.
    service.first = Service::daemon(&service.fixture).spawn().unwrap();
    let next = service.served_by_another_than(0);
    assert_eq!(next, service.first.id());
}

#[test]
fn a_daemon_that_waits_to_come_back_can_be_stopped() {
    let mut service = Service::start();
    let supervisor = service.supervisor();
    // Each daemon that ends soon makes the next one wait longer. After four,
    // it waits for five seconds.
    let mut serving = service.first.id();
    for _ in 0..3 {
        kill_and_see_it_gone(serving);
        serving = service.served_by_another_than(serving);
    }
    kill_and_see_it_gone(serving);
    let deadline = Instant::now() + SOON;
    while service.recorded() != Some(supervisor) {
        assert!(Instant::now() < deadline, "{}", service.log());
        thread::sleep(Duration::from_millis(5));
    }

    let stopped = service
        .fixture
        .cli(&["daemon", "stop-for-rebuild", "--including-subagents"]);
    assert_eq!(stopped["stopped"], true, "{stopped}");
    service.assert_stays_away();
}

#[test]
fn a_daemon_that_is_killed_right_after_it_was_asked_to_stop_stays_away() {
    let mut service = Service::start();
    let first = service.first.id();
    let mut connection = connect_control_socket(&service.socket(), SOON).unwrap();
    connection.set_read_timeout(Some(SOON)).unwrap();
    send(first, libc::SIGTERM);
    // A kill can overtake the signal before it. Once the daemon speaks or
    // hangs up, it is leaving.
    let _ = connection.read(&mut [0]);
    kill_and_see_it_gone(first);

    let deadline = Instant::now() + SOON;
    while HostLease::is_held_at(&service.socket()).unwrap() {
        assert!(Instant::now() < deadline, "{}", service.log());
        thread::sleep(Duration::from_millis(10));
    }
    let _ = service.first.wait();
    assert_eq!(service.processes(), []);
}

#[test]
fn an_update_can_end_a_daemon_that_would_come_back() {
    let mut service = Service::start();
    service.kill_for_good(service.first.id());

    // Its place is free. The next one ends the same way once its supervisor
    // has started it, instead of the other way round.
    service.first = Service::daemon(&service.fixture).spawn().unwrap();
    let next = service.served_by_another_than(0);
    service.supervisor();
    kill_and_see_it_gone(next);
    let again = service.served_by_another_than(next);
    service.kill_for_good(again);
}

#[test]
fn a_daemon_whose_supervisor_was_killed_starts_another() {
    let service = Service::start();
    let first = service.first.id();
    let supervisor = service.supervisor();

    kill_and_see_it_gone(supervisor);
    let deadline = Instant::now() + SOON;
    let next = loop {
        let next = service.supervisor();
        if next != supervisor {
            break next;
        }
        assert!(Instant::now() < deadline, "{}", service.log());
        thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(service.served_by_another_than(0), first);

    kill_and_see_it_gone(first);
    let second = service.served_by_another_than(first);
    assert_ne!(second, next);
}
