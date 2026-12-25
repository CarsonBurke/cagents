#![cfg(target_os = "linux")]

//! A device window's Close asks the device's daemon whether a terminal is gone,
//! because the lease, holder registry and process table that show it are the
//! device's. These run that question against a real private daemon, as the
//! window's connection to a device does, with no provider and no live terminal
//! beyond a `sleep`.
use cagents::{
    close_proof::{CloseProofReply, CloseProofRequest},
    control::ControlClient,
    daemon::holder_registry::{Kind, Process, Record},
    device_service::{Operation, Reply},
    model::{LaunchRecipe, TerminalContinuity, TerminalExit, TerminalId, TerminalSession},
    terminal_ipc::StartupState,
    upgrade::UnreadableProcess,
    workspace_model::{removal::TerminalCleanupAuthority, views::TerminalRemovalBasis},
};
use std::{
    fs,
    os::unix::fs::DirBuilderExt,
    path::PathBuf,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const DEADLINE: Duration = Duration::from_secs(20);

struct PrivateDaemon {
    child: Child,
    runtime: PathBuf,
    socket: PathBuf,
    _root: tempfile::TempDir,
}

impl Drop for PrivateDaemon {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            // SAFETY: signals only the daemon this fixture started and has not reaped.
            unsafe { libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM) };
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while self.child.try_wait().ok().flatten().is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl PrivateDaemon {
    fn start() -> Self {
        Self::start_in(tempfile::tempdir().unwrap())
    }

    fn start_in(root: tempfile::TempDir) -> Self {
        let runtime = root.path().join("runtime");
        let home = root.path().join("home");
        fs::DirBuilder::new().mode(0o700).create(&runtime).unwrap();
        fs::DirBuilder::new().mode(0o700).create(&home).unwrap();
        #[cfg(debug_assertions)]
        {
            fs::write(root.path().join(".native-evidence"), "").unwrap();
            fs::create_dir(home.join(".cagents-fixture-close-proc")).unwrap();
        }
        let log = root.path().join("daemon.log");
        let child = Command::new(env!("CARGO_BIN_EXE_cagentsd"))
            .env(cagents::account::probe::login_path::ADOPTED_ENV, "1")
            .env(cagents::daemon::supervision::SUPERVISOR_ENV, "off")
            .env("HOME", &home)
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("XDG_STATE_HOME", root.path().join("state"))
            .env("XDG_DATA_HOME", root.path().join("data"))
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_CACHE_HOME", root.path().join("cache"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(fs::File::create(&log).unwrap())
            .spawn()
            .unwrap();
        let socket = runtime
            .join(cagents::instance::RUNTIME_SUBDIRECTORY)
            .join(cagents::terminal_ipc::SOCKET_FILE_NAME);
        let mut daemon = Self {
            child,
            runtime,
            socket,
            _root: root,
        };
        let deadline = Instant::now() + DEADLINE;
        loop {
            // It answers before it knows which sessions are there.
            if ControlClient::connect(&daemon.socket)
                .and_then(|mut client| client.startup_state())
                .is_ok_and(|state| state == StartupState::Ready)
            {
                return daemon;
            }
            assert!(
                daemon.child.try_wait().unwrap().is_none(),
                "private daemon exited: {}",
                fs::read_to_string(&log).unwrap()
            );
            assert!(
                Instant::now() < deadline,
                "private daemon never became ready"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn client(&self) -> ControlClient {
        ControlClient::connect(&self.socket).unwrap()
    }
}

fn recipe(program: &str, arguments: &[&str]) -> LaunchRecipe {
    LaunchRecipe {
        program: program.into(),
        arguments: arguments
            .iter()
            .map(|argument| (*argument).into())
            .collect(),
        working_directory: "/".into(),
        environment: Default::default(),
        unset_environment: Default::default(),
    }
}

/// A saved pane whose terminal ended, which the proof may retire.
fn finished() -> TerminalSession {
    let launch = recipe("/bin/sh", &[]);
    TerminalSession {
        id: TerminalId::new(),
        launch,
        owned_codex_listener: None,
        predecessor: None,
        recovery_origin: None,
        transcript_path: None,
        resume_hint: None,
        continuity: TerminalContinuity::Exited {
            last_exit: TerminalExit {
                code: Some(0),
                signal: None,
                occurred_at_unix_ms: 1,
            },
        },
    }
}

fn ask(client: &mut ControlClient, session: &TerminalSession) -> CloseProofReply {
    ask_leaving(client, session, Vec::new())
}

/// What a Close says once its person has chosen to leave `leave` running.
/// The proof on a machine whose process table is not ours to arrange: other
/// processes of this user may be unreadable, which keeps the pane until the
/// person chooses Close anyway. Both rounds cross the wire as a window's do.
fn settle(client: &mut ControlClient, session: &TerminalSession) -> CloseProofReply {
    match ask(client, session) {
        CloseProofReply::Kept(kept) if !kept.unreadable.is_empty() => {
            ask_leaving(client, session, kept.unreadable)
        }
        reply => reply,
    }
}

fn ask_leaving(
    client: &mut ControlClient,
    session: &TerminalSession,
    leave: Vec<UnreadableProcess>,
) -> CloseProofReply {
    let reply = client
        .device_operation(Operation::CloseTerminalProof(Box::new(CloseProofRequest {
            session: session.clone(),
            leave,
            authority: TerminalCleanupAuthority::Local,
        })))
        .unwrap();
    let Reply::TerminalCloseProof(reply) = reply else {
        panic!("the device answered something else: {reply:?}");
    };
    reply
}

#[test]
fn the_device_proves_a_finished_terminal_gone_and_names_the_basis_it_read_first() {
    let daemon = PrivateDaemon::start();
    let mut client = daemon.client();
    let owner = client.proof().clone();
    let reply = settle(&mut client, &finished());
    let CloseProofReply::Proven(basis) = reply else {
        panic!("nothing on the device runs the terminal: {reply:?}");
    };
    assert!(
        matches!(&basis, TerminalRemovalBasis::Absent { owner: read, .. } if *read == owner),
        "{basis:?}"
    );
}

#[cfg(debug_assertions)]
#[test]
fn a_device_in_startup_recovery_keeps_a_pane_missing_from_its_inventory() {
    let root = tempfile::tempdir().unwrap();
    let marker = root.path().join("home/.cagents-fixture-startup-recovery");
    let daemon = PrivateDaemon::start_in(root);
    let mut client = daemon.client();
    let source = finished();

    for held in ["restoring", "retained: holder timed out"] {
        fs::write(&marker, held).unwrap();
        assert!(client.daemon_version().is_ok());
        assert!(client.list().unwrap().is_empty());
        let CloseProofReply::Kept(kept) = ask(&mut client, &source) else {
            panic!("a partial inventory cannot prove the terminal gone");
        };
        assert!(kept.reason.contains("Startup recovery"), "{kept:?}");
        assert!(kept.unreadable.is_empty());
    }

    fs::remove_file(marker).unwrap();
    assert!(matches!(
        settle(&mut client, &source),
        CloseProofReply::Proven(_)
    ));
}

#[test]
fn the_device_keeps_the_pane_of_a_terminal_it_still_hosts() {
    let daemon = PrivateDaemon::start();
    let mut client = daemon.client();
    let hosted = client
        .spawn(
            TerminalSession {
                launch: recipe("/bin/sh", &["-c", "sleep 120"]),
                continuity: TerminalContinuity::RelaunchAvailable {
                    recipe: recipe("/bin/sh", &["-c", "sleep 120"]),
                    last_exit: None,
                },
                ..finished()
            },
            Default::default(),
        )
        .unwrap()
        .session;
    let CloseProofReply::Kept(kept) = ask(&mut client, &hosted) else {
        panic!("the device still hosts the terminal");
    };
    assert!(kept.reason.contains("still has this terminal"), "{kept:?}");
    assert!(kept.unreadable.is_empty());
    // Closing it for real, so no `sleep` outlives the test.
    let _ = client.close_terminal(hosted.id);
}

#[test]
fn a_holder_the_daemon_did_not_adopt_keeps_the_pane_even_though_it_lists_nothing() {
    let daemon = PrivateDaemon::start();
    let mut client = daemon.client();
    let session = finished();
    // Alive, and unlisted, by design: this very test process stands in for a
    // holder that survived its daemon.
    let me = Process::read(std::process::id() as i32).unwrap();
    let holders = daemon
        .runtime
        .join(cagents::instance::RUNTIME_SUBDIRECTORY)
        .join("holders");
    fs::create_dir_all(&holders).unwrap();
    let record = Record {
        version: 3,
        build: None,
        kind: Kind::Terminal,
        application: "device-close-contract".into(),
        boot: cagents::daemon::read_boot_id().unwrap(),
        terminal: session.id,
        holder: me.clone(),
        root: me,
    };
    record.create(&holders).unwrap();
    let CloseProofReply::Kept(kept) = ask(&mut client, &session) else {
        panic!("a live holder is not an absence");
    };
    assert!(
        kept.reason
            .contains(&format!("process {}", std::process::id())),
        "{kept:?}"
    );
    fs::remove_file(holders.join(format!("{}.json", session.id))).unwrap();
    assert!(matches!(
        settle(&mut client, &session),
        CloseProofReply::Proven(_)
    ));
}

#[test]
fn a_pane_without_a_confirmed_end_is_not_proven_gone() {
    let daemon = PrivateDaemon::start();
    let mut client = daemon.client();
    let mut session = finished();
    session.continuity = TerminalContinuity::RelaunchAvailable {
        recipe: session.launch.clone(),
        last_exit: None,
    };
    let CloseProofReply::Kept(kept) = ask(&mut client, &session) else {
        panic!("unknown is not dead");
    };
    assert!(kept.reason.contains("incomplete"), "{kept:?}");
}
