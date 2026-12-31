//! What a chat says when the server its holder keeps ends on its own.

use super::{Echo, LocalHandle, Snapshot, preflight};
use crate::{
    agent::Provider,
    agent_execution::{ProviderEvent, ProviderExit, State, Update as RunUpdate},
    chat::{
        Event,
        failure::{self, Failure, FailureKind},
        native_holder::fixture_recovery,
        protocol::{Adapter, ExecutionContext, ProcessSpec, TransportSpec},
        runtime::{NativeOwnership, Update, native_exit_report, with_printed_errors},
    },
    model::RunId,
};
use std::{path::Path, sync::Arc, time::Instant};

/// Accepts the connection, says one thing, then prints an error and ends the
/// way its second argument says.
const SERVER: &str = r#"
import base64, hashlib, os, re, signal, socket, sys
listener = socket.socket(socket.AF_UNIX)
listener.bind(sys.argv[1])
listener.listen(1)
connection, _ = listener.accept()
request = b""
while b"\r\n\r\n" not in request:
    request += connection.recv(4096)
key = re.search(rb"(?i)sec-websocket-key: *(\S+)", request).group(1)
accept = base64.b64encode(hashlib.sha1(key + b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11").digest())
connection.sendall(
    b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
    b"Sec-WebSocket-Accept: " + accept + b"\r\n\r\n"
)
said = b'{"text":"hello"}'
connection.sendall(bytes([0x81, len(said)]) + said)
# One that ends at once leaves what it said to be read after it is gone.
if sys.argv[2] != "unheard":
    connection.recv(4096)
print("\x1b[31mError:\x1b[0m the store is damaged", file=sys.stderr)
print("refused x-api-key: abc123", file=sys.stderr, flush=True)
if sys.argv[2] == "killed":
    os.kill(os.getpid(), signal.SIGKILL)
os._exit(3)
"#;

/// What the chat shows once its server ended during a run, and how that run
/// ended, with its diagnostic.
fn ended(
    directory: &Path,
    program: &str,
    arguments: impl Fn(&Path) -> Vec<String>,
) -> (Snapshot, Vec<(State, Option<String>)>) {
    let mut source = fixture_recovery().source;
    let boot = crate::daemon::read_boot_id().unwrap();
    let listener = source.owned_codex_listener.as_mut().unwrap();
    listener.allocator.boot_id = boot.clone();
    let socket = listener.socket.clone();
    let proof = source.proof.as_mut().unwrap();
    proof.boot_id = boot;
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, proof).unwrap();
    let context = Arc::new(ExecutionContext::new(Some(Arc::new(
        std::fs::File::open(directory).unwrap(),
    ))));
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: Some(context.clone()),
        messages: None,
        unset_environment: Default::default(),
        arguments: arguments(&socket),
        transport: TransportSpec::OwnedUnixWebSocket { socket },
        program: program.into(),
        working_directory: directory.into(),
        environment: Default::default(),
    };
    let mut adapter: Box<dyn Adapter> = Box::new(Echo);
    let mut initial = adapter.initialize().unwrap();
    initial.events.push(Event::Execution {
        run: RunId::new(),
        event: ProviderEvent::Started { key: "turn".into() },
    });
    let store = preflight(&spec, &mut initial).unwrap();
    let ownership = NativeOwnership::New(Box::new(source), Default::default(), None);
    let (send, receive) = crossbeam_channel::unbounded();
    let handle = LocalHandle::start_inner(
        &Default::default(),
        spec,
        adapter,
        initial,
        store,
        None,
        Some(ownership),
        move |update| {
            if let Update::Execution {
                update: RunUpdate::Finished { state, result },
                ..
            } = update
            {
                let _ = send.send((state, result.diagnostic));
            }
        },
    )
    .unwrap();
    let deadline = Instant::now() + crate::test_timing::EVENTUALLY;
    while !handle.is_completed() {
        assert!(Instant::now() < deadline, "the server's end went unnoticed");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let snapshot = handle.snapshot(None).unwrap();
    context.installed();
    handle.close().unwrap();
    (snapshot, receive.try_iter().collect())
}

#[test]
fn a_chat_says_how_its_server_ended_and_what_it_printed_last() {
    const STAGE: &str = "CAGENTS_NATIVE_EXIT_NOTICE_TEST";
    let directory = tempfile::tempdir_in("/var/tmp").unwrap();
    if std::env::var_os(STAGE).is_none() {
        let name = std::thread::current().name().unwrap().to_owned();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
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
    let said = |snapshot: &Snapshot| {
        assert!(snapshot.exited);
        let error = snapshot.error.clone().unwrap();
        assert!(!error.contains(failure::CONNECTION_LOST), "{error}");
        let failure = Failure::parse(Provider::Codex, &error).unwrap();
        assert_eq!(failure.kind, FailureKind::Exited, "{error}");
        (failure.summary, error)
    };
    let serve = |how: &'static str| {
        move |socket: &Path| {
            let socket = socket.to_str().unwrap();
            ["-c", SERVER, socket, how].map(str::to_owned).to_vec()
        }
    };

    // Its run ended with it, as one of any other provider that crashes.
    let failed = |runs: &[(State, Option<String>)], exit: ProviderExit| {
        let [(State::Failed, Some(diagnostic))] = runs else {
            panic!("expected one failed run, got {runs:?}");
        };
        assert_eq!(ProviderExit::said_in(diagnostic), Some(exit));
    };

    let (snapshot, runs) = ended(directory.path(), "/usr/bin/python3", serve("exited"));
    failed(&runs, ProviderExit::Status(3));
    let (summary, error) = said(&snapshot);
    assert_eq!(
        summary,
        "Codex quit unexpectedly with code 3: Error: the store is damaged"
    );
    assert!(error.contains("exit status: 3"), "{error}");
    assert!(
        error.contains("x-api-key: [redacted]") && !error.contains(['\u{1b}']),
        "{error}"
    );
    assert_eq!(snapshot.items.len(), 1, "what it said before is kept");

    let (snapshot, runs) = ended(directory.path(), "/usr/bin/python3", serve("killed"));
    failed(&runs, ProviderExit::Signal(libc::SIGKILL));
    let (summary, _) = said(&snapshot);
    assert_eq!(summary, "Codex was force-stopped");

    let (snapshot, _) = ended(directory.path(), "/usr/bin/python3", serve("unheard"));
    said(&snapshot);
    assert_eq!(snapshot.items.len(), 1, "what it said last is lost");

    // One that never got as far as listening.
    let (snapshot, _) = ended(directory.path(), "/bin/sh", |_| {
        ["-c", "echo 'error: unknown option' >&2; exit 2"]
            .map(str::to_owned)
            .to_vec()
    });
    let (summary, error) = said(&snapshot);
    assert_eq!(
        summary,
        "Codex quit unexpectedly with code 2: error: unknown option"
    );
    assert!(
        error.contains("Codex server exited before opening its local socket"),
        "{error}"
    );
}

/// A holder from before the note says nothing of how its server ended.
#[test]
fn a_server_whose_end_was_not_recorded_only_stopped_unexpectedly() {
    let lost = format!("{}\nCodex WebSocket read: reset", failure::CONNECTION_LOST);
    let report = with_printed_errors(native_exit_report(None, Some(&lost)), b"");
    assert_eq!(
        report,
        "Provider exited with no recorded status\nCodex WebSocket read: reset"
    );
    assert_eq!(
        Failure::parse(Provider::Codex, &report).unwrap().summary,
        "Codex stopped unexpectedly"
    );
}
