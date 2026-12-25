//! Actual private HOST/RPC exit coverage. Each function self-execs before it
//! closes process-global reservation admission; no test resets/reopens SERVICE.
//! RPC clients are predetermined fixture User clients, not delegated CLI proof.
use super::*;
use crate::{
    daemon::{child_reaper, holder_registry::Process},
    model::{
        HostIncarnation, HostSessionId, HostSessionProof, LaunchRecipe, TerminalContinuity,
        TerminalId, TerminalSession,
    },
    terminal::TerminalSpawnOptions,
    terminal_ipc::{ClientEnvelope, ClientRequest, ServerResponse, read_frame},
    test_timing::EVENTUALLY,
};
use std::{
    collections::BTreeSet,
    fs::File,
    io::Read,
    os::{
        fd::{AsRawFd, FromRawFd},
        linux::net::SocketAddrExt,
        unix::net::SocketAddr,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Mutex, OnceLock, mpsc},
    time::{Duration, Instant},
};

const ROOT: &str = "CAGENTS_EXIT_DRAIN_TEST_ROOT";
const TEST: &str = "CAGENTS_EXIT_DRAIN_TEST_NAME";
const SCOPE: &str = "CAGENTS_EXIT_DRAIN_INHERITED_SCOPE";
static READY: OnceLock<mpsc::Sender<Result<SharedHost, String>>> = OnceLock::new();
static STARTUP: OnceLock<std::sync::Mutex<StartupObservation>> = OnceLock::new();
static PENDING_CLIENTS: Mutex<BTreeSet<[u8; 16]>> = Mutex::new(BTreeSet::new());
static RETAINED_CONFIRMATION: Mutex<Option<RetainedConfirmation>> = Mutex::new(None);

struct RetainedConfirmation {
    session: TerminalId,
    arrived: mpsc::Sender<()>,
    resume: mpsc::Receiver<()>,
}

pub(super) fn pause_retained_confirmation(id: TerminalId) {
    let pause = {
        let mut pending = RETAINED_CONFIRMATION.lock().unwrap();
        if pending.as_ref().is_none_or(|pause| pause.session != id) {
            return;
        }
        pending.take().unwrap()
    };
    pause.arrived.send(()).unwrap();
    pause
        .resume
        .recv_timeout(EVENTUALLY)
        .expect("ordinary exit fixture did not release the retained confirmation");
}

/// Match an opted-in client once, using the source address of its real socket.
/// The fixture handler separately verifies the kernel peer PID and UID.
pub(super) fn take_fixture_client(address: &SocketAddr) -> bool {
    address
        .as_abstract_name()
        .is_some_and(|name| PENDING_CLIENTS.lock().unwrap().remove(name))
}

/// Holds the start at one of its phases until the test has seen what it wants.
struct StartPause {
    phase: &'static str,
    arrived: mpsc::Sender<()>,
    resume: mpsc::Receiver<()>,
}

static START_PAUSES: Mutex<Vec<StartPause>> = Mutex::new(Vec::new());

struct PausedStart {
    arrived: mpsc::Receiver<()>,
    resume: mpsc::Sender<()>,
}

fn pause_start(phase: &'static str) -> PausedStart {
    let (arrived, observed) = mpsc::channel();
    let (resume, resumed) = mpsc::channel();
    START_PAUSES.lock().unwrap().push(StartPause {
        phase,
        arrived,
        resume: resumed,
    });
    PausedStart {
        arrived: observed,
        resume,
    }
}

impl PausedStart {
    #[track_caller]
    fn wait(&self) {
        self.arrived.recv_timeout(EVENTUALLY).unwrap();
    }

    fn resume(self) {
        self.resume.send(()).unwrap();
    }
}

fn pause_at(phase: &'static str) {
    let pause = {
        let mut pauses = START_PAUSES.lock().unwrap();
        let Some(index) = pauses.iter().position(|pause| pause.phase == phase) else {
            return;
        };
        pauses.remove(index)
    };
    pause.arrived.send(()).unwrap();
    // A test that failed meanwhile lets the start go on.
    let _ = pause.resume.recv_timeout(EVENTUALLY);
}

struct StartupObservation {
    began: Instant,
    phase: &'static str,
    changed: Instant,
    executable_bytes: Option<u64>,
    error: Option<String>,
}

pub(super) fn observe_startup(phase: &'static str, error: Option<&str>) {
    let Some(observation) = STARTUP.get() else {
        return;
    };
    let mut observation = observation.lock().unwrap_or_else(|p| p.into_inner());
    observation.phase = phase;
    observation.changed = Instant::now();
    if let Some(error) = error {
        observation.error = Some(error.chars().take(4096).collect());
    }
    drop(observation);
    pause_at(phase);
}

fn startup_diagnostic() -> String {
    let mut diagnostic = match STARTUP.get() {
        Some(observation) => {
            let observation = observation.lock().unwrap_or_else(|p| p.into_inner());
            format!(
                "startup phase={} total={:?} phase_elapsed={:?} executable_bytes={:?} error_before_cleanup={:?}\n",
                observation.phase,
                observation.began.elapsed(),
                observation.changed.elapsed(),
                observation.executable_bytes,
                observation.error,
            )
        }
        None => "startup observer not registered\n".into(),
    };
    // Only this private fixture process is inspected. Bound diagnostics even
    // if a failing service unexpectedly creates many threads.
    if let Ok(tasks) = fs::read_dir("/proc/self/task") {
        let mut tasks = tasks.filter_map(Result::ok).take(128).collect::<Vec<_>>();
        tasks.sort_by_key(|entry| entry.file_name());
        for task in tasks {
            let read = |name| {
                fs::read_to_string(task.path().join(name))
                    .unwrap_or_else(|error| error.to_string())
                    .trim()
                    .chars()
                    .take(128)
                    .collect::<String>()
            };
            diagnostic.push_str(&format!(
                "thread={} comm={} wchan={}\n",
                task.file_name().to_string_lossy(),
                read("comm"),
                read("wchan"),
            ));
        }
    }
    diagnostic
}

pub(super) fn observe_ready(host: &SharedHost) {
    if let Some(ready) = READY.get() {
        let _ = ready.send(Ok(host.clone()));
    }
}

struct TestChild(Child);
impl Drop for TestChild {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn private_runtime(name: &str) -> Option<PathBuf> {
    private_runtime_case(name, None)
}

pub(super) fn private_runtime_case(name: &str, case: Option<&str>) -> Option<PathBuf> {
    const CASE: &str = "CAGENTS_EXIT_DRAIN_TEST_CASE";
    let retained_startup = case == Some("retained-startup");
    if let Some(root) = std::env::var_os(ROOT) {
        assert_eq!(std::env::var(TEST).as_deref(), Ok(name));
        assert_eq!(std::env::var(CASE).ok().as_deref(), case);
        let expected = match std::env::var(SCOPE).as_deref() {
            Ok("present") => true,
            Ok("absent") => false,
            _ => panic!("missing original inherited authority presence"),
        };
        assert_eq!(
            crate::agent_execution::Authority::from_environment()
                != crate::agent_execution::Authority::default(),
            expected
        );
        let root = PathBuf::from(root).canonicalize().unwrap();
        assert_eq!(std::env::current_dir().unwrap(), root);
        return Some(root);
    }
    let directory = tempfile::Builder::new().prefix("ed-").tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let _retained = crate::test_fixture::KeptOnFailure::new(directory);
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    for name in ["home", "run", "data", "config", "cache", "tmp"] {
        fs::create_dir(root.join(name)).unwrap();
        fs::set_permissions(root.join(name), fs::Permissions::from_mode(0o700)).unwrap();
    }
    let mut command = Command::new(std::env::current_exe().unwrap());
    // Leave the actual caller's opaque delegation inherited. Only a public
    // equality-derived presence boolean crosses this fixture's boundary.
    for (key, _) in std::env::vars_os() {
        if key != crate::agent_execution::AUTHORITY_ENV
            && !(retained_startup
                && super::fixture_test::RETAINED_ENV
                    .iter()
                    .any(|name| key == *name))
        {
            command.env_remove(key);
        }
    }
    let stdout = root.join("test.stdout");
    let stderr = root.join("test.stderr");
    command
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .current_dir(&root)
        .env(ROOT, &root)
        .env(TEST, name)
        .env(
            SCOPE,
            if crate::agent_execution::Authority::from_environment()
                != crate::agent_execution::Authority::default()
            {
                "present"
            } else {
                "absent"
            },
        )
        .env("HOME", root.join("home"))
        .env("XDG_RUNTIME_DIR", root.join("run"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_CACHE_HOME", root.join("cache"))
        .env("TMPDIR", root.join("tmp"))
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::null())
        .stdout(Stdio::from(File::create(&stdout).unwrap()))
        .stderr(Stdio::from(File::create(&stderr).unwrap()));
    if let Some(case) = case {
        command.env(CASE, case);
    }
    if retained_startup {
        assert!(std::env::var_os(super::fixture_test::MATCHED_HELPER).is_some());
        fs::create_dir(root.join("home/.claude")).unwrap();
        fs::create_dir(root.join("project")).unwrap();
        fs::create_dir(root.join("bin")).unwrap();
        super::agent_execution::tests::install_claude(&root.join("bin/claude"));
        command
            .env("CAGENTS_RETAINED_ACTOR_FIXTURE", "1")
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", root.join("bin").display()),
            )
            .env("CLAUDE_CONFIG_DIR", root.join("home/.claude"));
    }
    let mut child = TestChild(command.spawn().unwrap());
    // Each of the child's waits fails within EVENTUALLY of the step before
    // it, reporting which one; this bounds a child that hangs without one.
    let deadline = Instant::now() + EVENTUALLY * 3;
    let status = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() >= deadline {
            child.0.kill().unwrap();
            child.0.wait().unwrap();
            break None;
        }
        thread::sleep(Duration::from_millis(5));
    };
    let out = fs::read_to_string(&stdout).unwrap();
    let err = fs::read_to_string(&stderr).unwrap();
    assert!(
        status.is_some_and(|s| s.success()),
        "private HOST exit child failed/timed out; evidence {}:\n{out}\n{err}",
        root.display()
    );
    assert!(out.contains(&format!("test {name} ... ok")));
    assert!(out.contains("test result: ok. 1 passed; 0 failed; 0 ignored;"));
    None
}

/// Same public framing as an ordinary client. Authority is fixed as fixture
/// User BEFORE operations; there is no refusal/catch/retry or inherited token use.
struct Rpc {
    stream: UnixStream,
    proof: HostSessionProof,
    next: u64,
}
impl Rpc {
    fn connect(socket: &Path) -> Self {
        use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType};

        let target = SocketAddrUnix::new(socket).unwrap();
        let source = uuid::Uuid::new_v4().into_bytes();
        let stream = rustix::net::socket_with(
            AddressFamily::UNIX,
            SocketType::STREAM,
            SocketFlags::CLOEXEC,
            None,
        )
        .unwrap();
        rustix::net::bind(
            &stream,
            &SocketAddrUnix::new_abstract_name(&source).unwrap(),
        )
        .unwrap();
        // Bind before registering. Until this stream closes, no other socket
        // can claim its address. The listener consumes the opt-in at accept.
        assert!(PENDING_CLIENTS.lock().unwrap().insert(source));
        let connected = rustix::net::connect(&stream, &target);
        if connected.is_err() {
            PENDING_CLIENTS.lock().unwrap().remove(&source);
        }
        connected.unwrap();
        let rpc = Self::fixture_user(stream.into());
        assert!(!PENDING_CLIENTS.lock().unwrap().contains(&source));
        rpc
    }

    fn fixture_user(stream: UnixStream) -> Self {
        let mut rpc = Self::from_stream(stream);
        assert!(matches!(
            rpc.authenticate_user().unwrap(),
            ServerResponse::Accepted
        ));
        rpc
    }

    fn from_stream(mut stream: UnixStream) -> Self {
        stream.set_read_timeout(Some(EVENTUALLY)).unwrap();
        stream.set_write_timeout(Some(EVENTUALLY)).unwrap();
        write_frame(
            &mut stream,
            &ClientEnvelope {
                version: PROTOCOL_VERSION,
                request_id: 1,
                proof: None,
                request: ClientRequest::Connect {
                    expected_host: None,
                    resume: Vec::new(),
                },
            },
        )
        .unwrap();
        let envelope: ServerEnvelope = read_frame(&mut stream).unwrap().unwrap();
        let ServerMessage::Response {
            response: ServerResponse::Connected { proof, .. },
        } = envelope.message
        else {
            panic!("actual private HOST must complete a fresh Connect");
        };
        assert_eq!(envelope.proof, proof);
        Self {
            stream,
            proof,
            next: 2,
        }
    }

    fn authenticate_user(&mut self) -> Result<ServerResponse, ProtocolError> {
        self.request(ClientRequest::Authenticate {
            authority: crate::agent_execution::Authority::default(),
        })
    }
    fn request(&mut self, request: ClientRequest) -> Result<ServerResponse, ProtocolError> {
        let id = self.next;
        self.next += 1;
        write_frame(
            &mut self.stream,
            &ClientEnvelope {
                version: PROTOCOL_VERSION,
                request_id: id,
                proof: Some(self.proof.clone()),
                request,
            },
        )
        .unwrap();
        loop {
            let envelope: ServerEnvelope = read_frame(&mut self.stream).unwrap().unwrap();
            assert_eq!(envelope.version, PROTOCOL_VERSION);
            assert_eq!(envelope.proof, self.proof);
            if envelope.request_id != Some(id) {
                continue;
            }
            return match envelope.message {
                ServerMessage::Response { response } => Ok(response),
                ServerMessage::Error(error) => Err(error),
                other => panic!("unexpected correlated response {other:?}"),
            };
        }
    }
}

struct OriginalPin {
    process: Process,
    pidfd: File,
    retired: bool,
}
impl OriginalPin {
    fn new(pid: u32) -> Self {
        let process = Process::read(pid as i32).unwrap();
        let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        assert!(raw >= 0 && process.is_current());
        Self {
            process,
            pidfd: unsafe { File::from_raw_fd(raw as i32) },
            retired: false,
        }
    }
    fn exited(&self) -> bool {
        let mut poll = libc::pollfd {
            fd: self.pidfd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert!(unsafe { libc::poll(&mut poll, 1, 0) } >= 0);
        poll.revents & libc::POLLIN != 0
    }
    fn prove_reaped(&mut self) {
        assert!(self.exited());
        match Process::read(self.process.pid) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Ok(current) if current != self.process => {}
            Ok(_) => panic!("exit without the original Child.wait is not reaping"),
            Err(error) => panic!("original reaping could not be observed: {error}"),
        }
        self.retired = true;
    }
}
impl Drop for OriginalPin {
    fn drop(&mut self) {
        if !self.retired && !self.exited() {
            // Failure-only cleanup addresses ONLY this already pinned original.
            unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    self.pidfd.as_raw_fd(),
                    libc::SIGKILL,
                    std::ptr::null::<libc::siginfo_t>(),
                    0,
                );
            }
        }
    }
}
fn assert_lease_held(paths: &RuntimePaths) {
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&paths.lock)
        .unwrap();
    assert_eq!(
        unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        -1
    );
    assert_eq!(io::Error::last_os_error().kind(), io::ErrorKind::WouldBlock);
}
/// Waits for a HOST transition that must happen, however busy the machine.
/// The daemon parks without a polling timer, so a missing wake still fails.
/// A peer-side timer, such as the client handshake's, is not covered by this:
/// a test must not let one supply the transition it waits for.
#[track_caller]
fn wait_for(predicate: impl FnMut() -> bool) {
    crate::test_timing::eventually("the actual HOST transition", predicate);
}
fn session(root: &Path) -> TerminalSession {
    let recipe = LaunchRecipe {
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: root.into(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    TerminalSession {
        id: TerminalId::new(),
        launch: recipe.clone(),
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: None,
        },
        resume_hint: None,
        transcript_path: None,
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
    }
}
fn run_host() -> (
    SharedHost,
    mpsc::Receiver<Result<(), String>>,
    JoinHandle<()>,
) {
    run_host_with_admission(fixture_admission())
}

fn fixture_admission() -> DaemonAdmission {
    // No daemon guard is fabricated and no inherited authority is modified.
    DaemonAdmission {
        lease: None,
        _guard: crate::instance::DaemonAdmissionGuard::acquire().unwrap(),
        retirement_owned_by_updater: false,
        workspace_candidate: None,
        replaced_current: None,
        standby: None,
        supervision: Default::default(),
        fixture_user: None,
        fixture_provider_scheduler: false,
    }
}

fn run_host_with_admission(
    admission: DaemonAdmission,
) -> (
    SharedHost,
    mpsc::Receiver<Result<(), String>>,
    JoinHandle<()>,
) {
    start_host(admission).ready()
}

/// A daemon that may not have finished its start.
struct StartingHost {
    observed: mpsc::Receiver<Result<SharedHost, String>>,
    completion: mpsc::Receiver<Result<(), String>>,
    thread: JoinHandle<()>,
}

fn start_host(admission: DaemonAdmission) -> StartingHost {
    let (ready, observed) = mpsc::channel();
    READY.set(ready.clone()).unwrap();
    let now = Instant::now();
    STARTUP
        .set(std::sync::Mutex::new(StartupObservation {
            began: now,
            phase: "acquire daemon admission",
            changed: now,
            executable_bytes: std::env::current_exe()
                .and_then(fs::metadata)
                .ok()
                .map(|metadata| metadata.len()),
            error: None,
        }))
        .unwrap_or_else(|_| panic!("startup observer already registered"));
    crate::fixture_startup::register(observe_startup);
    let (complete, completion) = mpsc::channel();
    let thread = thread::spawn(move || {
        let result = run(admission).map_err(|e| e.to_string());
        // The same thread publishes Ready before run can return. Its later
        // diagnostic cannot overtake readiness or consume the completion result.
        let diagnostic = match &result {
            Err(error) => format!("actual host::run failed before readiness: {error}"),
            Ok(()) => "actual host::run returned before readiness without an error".into(),
        };
        let _ = ready.send(Err(diagnostic));
        let _ = complete.send(result);
    });
    StartingHost {
        observed,
        completion,
        thread,
    }
}

impl StartingHost {
    #[track_caller]
    fn ready(
        self,
    ) -> (
        SharedHost,
        mpsc::Receiver<Result<(), String>>,
        JoinHandle<()>,
    ) {
        let Self {
            observed,
            completion,
            thread,
        } = self;
        let host = observed.recv_timeout(EVENTUALLY).unwrap_or_else(|error| {
            let diagnostic = startup_diagnostic();
            if let Some(root) = std::env::var_os(ROOT) {
                let _ = fs::write(PathBuf::from(root).join("startup-timeout.txt"), &diagnostic);
            }
            panic!("actual host::run ready: {error}; {diagnostic}");
        });
        let host = match host {
            Ok(host) => host,
            Err(error) => {
                // Receiving this diagnostic proves run already returned; the
                // remaining unbounded-channel send does not wait for a reader.
                thread.join().unwrap();
                panic!("{error}");
            }
        };
        (host, completion, thread)
    }
}

#[test]
fn startup_error_reports_the_actual_host_failure_instead_of_ready_timeout() {
    const NAME: &str = "host::exit_drain_tests::startup_error_reports_the_actual_host_failure_instead_of_ready_timeout";
    let Some(_root) = private_runtime(NAME) else {
        return;
    };
    let paths = RuntimePaths::discover().unwrap();
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("startup-error-original"),
        host_incarnation: HostIncarnation::new("held-private-lease"),
        boot_id: daemon::read_boot_id().unwrap(),
    };
    // Actual run must refuse this independently opened kernel flock before any
    // producer can start. Neither a synthetic run result nor a sleep supplies it.
    let lease = HostLease::acquire(&paths, &proof).unwrap();
    let expected = PlatformError::AlreadyRunning {
        path: paths.socket.clone(),
    }
    .to_string();
    let panic = match std::panic::catch_unwind(run_host) {
        Err(panic) => panic,
        Ok(_) => panic!("actual host::run unexpectedly acquired the held lease"),
    };
    let message = panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| panic.downcast_ref::<&str>().copied())
        .expect("startup diagnostic must be a string panic");
    assert!(
        message.contains(&expected),
        "actual startup cause: {message}"
    );
    assert!(
        !message.contains("Timeout"),
        "masked startup cause: {message}"
    );
    assert_lease_held(&paths);
    assert!(!paths.socket.exists());
    assert!(!child_reaper::has_outstanding_ownership());
    drop(lease);
    assert!(!HostLease::is_held(&paths).unwrap());
}

#[test]
fn ordinary_exit_serves_inspection_while_admitted_control_is_busy() {
    const NAME: &str =
        "host::exit_drain_tests::ordinary_exit_serves_inspection_while_admitted_control_is_busy";
    let Some(_) = private_runtime(NAME) else {
        return;
    };
    let paths = RuntimePaths::discover().unwrap();
    let (host, completed, running) = run_host();
    let gate = host.lock().unwrap().control_gate.clone();
    let admitted = gate.shared();
    host.lock().unwrap().request_shutdown();
    crate::daemon::wake();
    wait_for(|| host.lock().unwrap().ordinary_exit_admitted());
    assert!(!host.lock().unwrap().ordinary_exit_cleanup_pending());
    assert_lease_held(&paths);

    let mut inspection = Rpc::connect(&paths.socket);
    assert!(matches!(
        inspection.request(ClientRequest::List).unwrap(),
        ServerResponse::Listed { terminals } if terminals.is_empty()
    ));
    let refusal = inspection
        .request(ClientRequest::AcknowledgeRedraw {
            terminal_id: TerminalId::new(),
            generation: 0,
        })
        .unwrap_err();
    assert_eq!(refusal.code, ProtocolErrorCode::DaemonShutdownCommitted);
    inspection
        .stream
        .shutdown(std::net::Shutdown::Write)
        .unwrap();
    assert!(
        read_frame::<ServerEnvelope>(&mut inspection.stream)
            .unwrap()
            .is_none(),
        "a disconnected inspector must release its delivery while control is held"
    );
    assert!(host.lock().unwrap().clients.is_empty());
    drop(inspection);

    let mut inspection = Rpc::from_stream(UnixStream::connect(&paths.socket).unwrap());
    assert!(matches!(
        inspection.request(ClientRequest::List).unwrap(),
        ServerResponse::Listed { terminals } if terminals.is_empty()
    ));
    assert!(completed.try_recv().is_err());

    // Leave the second inspector connected through the handover.
    drop(admitted);
    completed.recv_timeout(EVENTUALLY).unwrap().unwrap();
    running.join().unwrap();
    assert!(!paths.socket.exists());
    assert!(!HostLease::is_held(&paths).unwrap());
    drop(inspection);
}

#[test]
fn ordinary_host_exit_keeps_fresh_clients_and_lease_until_late_original_is_reaped() {
    const NAME: &str = "host::exit_drain_tests::ordinary_host_exit_keeps_fresh_clients_and_lease_until_late_original_is_reaped";
    let Some(root) = private_runtime(NAME) else {
        return;
    };
    let paths = RuntimePaths::discover().unwrap();
    let ticket = child_reaper::reserve().unwrap();
    let mut child = Command::new("/bin/cat")
        .current_dir(&root)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdin = child.stdin.take().unwrap();
    let mut original = OriginalPin::new(child.id());
    assert!(
        !child_reaper::has_retained_ownership(),
        "the outstanding original is not yet published"
    );
    let (host, completed, running) = run_host();
    let mut before = Rpc::connect(&paths.socket);
    assert!(matches!(
        before.request(ClientRequest::Shutdown).unwrap(),
        ServerResponse::ShutdownAccepted
    ));
    wait_for(|| host.lock().unwrap().ordinary_exit_cleanup_pending());
    assert!(
        child_reaper::reserve().is_err(),
        "the real caller must close new reservations"
    );
    assert!(completed.try_recv().is_err());
    assert!(original.process.is_current() && !original.exited());
    assert_lease_held(&paths);
    // This new post-pending handshake exercises prepare_resume, not just a
    // process_request call on an already authenticated fixture connection.
    let mut fresh = Rpc::connect(&paths.socket);
    assert!(
        matches!(fresh.request(ClientRequest::List).unwrap(), ServerResponse::Listed { terminals } if terminals.is_empty())
    );
    for request in [
        ClientRequest::Input {
            terminal_id: TerminalId::new(),
            bytes: b"not admitted".to_vec(),
        },
        ClientRequest::Spawn {
            session: session(&root),
            options: TerminalSpawnOptions::default(),
        },
        ClientRequest::Shutdown,
    ] {
        assert_eq!(
            fresh.request(request).unwrap_err().code,
            ProtocolErrorCode::TerminalUnavailable
        );
    }
    // Publish the SAME original only after real ordinary shutdown admitted the
    // empty inventory. No producer takes/blocks on the host control writer.
    ticket.quarantine();
    let pin = child_reaper::PinnedChild::of(&child).unwrap();
    ticket.retain(child, pin).unwrap();
    assert!(child_reaper::has_retained_ownership());
    assert!(completed.try_recv().is_err());
    assert!(original.process.is_current());
    assert_lease_held(&paths);
    assert!(
        matches!(fresh.request(ClientRequest::List).unwrap(), ServerResponse::Listed { terminals } if terminals.is_empty())
    );
    drop(stdin); // natural EOF, no normal-path signal or invented cleanup ACK
    assert!(completed.recv_timeout(EVENTUALLY).unwrap().is_ok());
    // Keep BOTH clients open through completion: final current-delivery closure
    // must release their actual reader/writer joins without peer cooperation.
    running.join().unwrap();
    original.prove_reaped();
    assert!(!paths.socket.exists());
    assert!(!child_reaper::has_retained_ownership());
    drop(fresh);
    drop(before);
}

#[test]
fn healthy_host_exit_joins_its_actual_terminal_without_reopening_reservations() {
    const NAME: &str = "host::exit_drain_tests::healthy_host_exit_joins_its_actual_terminal_without_reopening_reservations";
    let Some(root) = private_runtime(NAME) else {
        return;
    };
    let paths = RuntimePaths::discover().unwrap();
    let (host, completed, running) = run_host();
    let mut rpc = Rpc::connect(&paths.socket);
    let ordinary = UnixStream::connect(&paths.socket).unwrap();
    // Here both ends belong to the same test process. The ordinary socket
    // must still receive the decision the kernel peer classifier makes.
    let peer = daemon::peer_credentials(&ordinary).unwrap();
    let requires_authority = daemon::peer_requires_session_authority(&ordinary, peer);
    let mut ordinary = Rpc::from_stream(ordinary);
    let result = ordinary.authenticate_user();
    if requires_authority {
        assert_eq!(
            result.unwrap_err().code,
            ProtocolErrorCode::PermissionDenied
        );
    } else {
        assert!(matches!(result.unwrap(), ServerResponse::Accepted));
    }
    drop(ordinary);
    let source = session(&root);
    assert!(
        matches!(rpc.request(ClientRequest::Spawn { session: source.clone(), options: TerminalSpawnOptions::default() }).unwrap(), ServerResponse::Spawned { terminal } if terminal.session.id == source.id)
    );
    let owner = host.lock().unwrap().terminals[&source.id]
        .handle
        .holder_identity()
        .unwrap()
        .clone();
    let mut root_pin = OriginalPin::new(owner.root.pid as u32);
    let mut holder_pin = OriginalPin::new(owner.holder.pid as u32);
    assert!(matches!(
        rpc.request(ClientRequest::Shutdown).unwrap(),
        ServerResponse::ShutdownAccepted
    ));
    assert!(completed.recv_timeout(EVENTUALLY).unwrap().is_ok());
    running.join().unwrap();
    root_pin.prove_reaped();
    holder_pin.prove_reaped();
    assert!(!paths.socket.exists());
    assert!(
        child_reaper::reserve().is_err(),
        "sealed exit never reopens new admission"
    );
    drop(rpc);
}

#[test]
fn owner_cleanup_unwind_retries_before_sealing_ordinary_exit() {
    const NAME: &str =
        "host::exit_drain_tests::owner_cleanup_unwind_retries_before_sealing_ordinary_exit";
    let Some(root) = private_runtime(NAME) else {
        return;
    };
    owner_cleanup_tests::EARLY_UNWINDS.store(1, Ordering::Relaxed);
    owner_cleanup_tests::assert_exit_after_retry(&root);
}

#[test]
fn pending_exit_keeps_actual_checked_close_and_fences_late_registration() {
    const NAME: &str = "host::exit_drain_tests::pending_exit_keeps_actual_checked_close_and_fences_late_registration";
    let Some(root) = private_runtime(NAME) else {
        return;
    };
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("exit-close"),
        host_incarnation: HostIncarnation::new("exit-close"),
        boot_id: daemon::read_boot_id().unwrap(),
    };
    let paths = RuntimePaths::discover().unwrap();
    let lease = HostLease::acquire(&paths, &proof).unwrap();
    let mut state = HostState::new(proof);
    state.enable_holder_recovery();
    state.install_model(model::Registry::open().unwrap());
    let host = Arc::new(state::HostLock::new(state));
    let (peer, server) = UnixStream::pair().unwrap();
    let serve_host = host.clone();
    let serving = thread::spawn(move || client::serve_fixture_user(server, 1, serve_host));
    let mut rpc = Rpc::fixture_user(peer);
    let source = session(&root);
    assert!(source.continuity.live_proof().is_none());
    let ServerResponse::Spawned { terminal } = rpc
        .request(ClientRequest::Spawn {
            session: source.clone(),
            options: TerminalSpawnOptions::default(),
        })
        .unwrap()
    else {
        panic!("actual Spawn must return its original terminal");
    };
    let (owner, registered, current_proof) = {
        let state = host.lock().unwrap();
        let record = &state.terminals[&source.id];
        (
            record.handle.holder_identity().unwrap().clone(),
            record.session.clone(),
            state.proof().clone(),
        )
    };
    assert_eq!(terminal.session.id, source.id);
    assert_eq!(
        terminal.session.continuity.live_proof(),
        Some(current_proof.clone())
    );
    assert_eq!(
        registered.continuity.live_proof(),
        Some(current_proof.clone())
    );
    let mut root_pin = OriginalPin::new(owner.root.pid as u32);
    let mut holder_pin = OriginalPin::new(owner.holder.pid as u32);
    let OrdinaryExit::Draining(drain) = begin_ordinary_exit(&host, false) else {
        panic!("ordinary fixture must enter cleanup");
    };
    assert!(!drain.try_seal_absence());
    assert!(
        matches!(rpc.request(ClientRequest::Attach { terminal_id: source.id, after_generation: 0, after_event_sequence: 0 }).unwrap(), ServerResponse::Attached { terminal } if terminal.session.id == source.id)
    );
    assert!(
        matches!(rpc.request(ClientRequest::Snapshot { terminal_id: source.id, after_generation: 0 }).unwrap(), ServerResponse::Snapshot { terminal_id, .. } if terminal_id == source.id)
    );
    assert_eq!(
        rpc.request(ClientRequest::Input {
            terminal_id: source.id,
            bytes: b"not executed".to_vec()
        })
        .unwrap_err()
        .code,
        ProtocolErrorCode::TerminalUnavailable
    );
    assert!(owner.root.is_current());
    assert!(matches!(
        rpc.request(ClientRequest::CloseTerminalChecked {
            terminal_id: source.id,
            allow_active: true
        })
        .unwrap(),
        ServerResponse::TerminalCloseChecked {
            outcome: crate::terminal_ipc::TerminalCloseResult::Closed,
            ..
        }
    ));
    // Before Close this worker owns the holder connection; Inspect is orphan-only.
    // Real checked Close publishes its authenticated original-source receipt.
    assert!(
        crate::terminal::holder::cleanup::confirmed(&registered, &owner, &current_proof).unwrap()
    );
    assert!(
        crate::terminal::holder::cleanup::confirmed(&source, &owner, &current_proof).is_err(),
        "a proofless caller projection must not authenticate the real receipt"
    );
    let mut unissued = registered.clone();
    unissued.launch.arguments.push("unissued-source".into());
    assert!(
        !crate::terminal::holder::cleanup::confirmed(&unissued, &owner, &current_proof).unwrap(),
        "the original receipt must refuse a different source with the same proof"
    );
    wait_for(|| drain.try_seal_absence());
    root_pin.prove_reaped();
    holder_pin.prove_reaped();
    let deliveries = host.lock().unwrap().close_ordinary_exit_registration();
    close_shutdown_deliveries(&host, &deliveries);
    wait_for(|| serving.is_finished());
    serving.join().unwrap();
    // A connection accepted BEFORE the final snapshot could start its thread
    // AFTER it. Actual Registration and writer closure must not wait for peer EOF.
    // The peer sends a complete Connect, so a connection that slipped past the
    // fence answers it rather than closing once its handshake times out.
    let (mut late, server) = UnixStream::pair().unwrap();
    late.set_read_timeout(Some(EVENTUALLY)).unwrap();
    write_frame(
        &mut late,
        &ClientEnvelope {
            version: PROTOCOL_VERSION,
            request_id: 1,
            proof: None,
            request: ClientRequest::Connect {
                expected_host: None,
                resume: Vec::new(),
            },
        },
    )
    .unwrap();
    let serve_host = host.clone();
    let late_server = thread::spawn(move || client::serve(server, 2, serve_host));
    let mut byte = [0];
    match late.read(&mut byte) {
        Ok(read) => assert_eq!(read, 0, "a fenced late connection must not answer"),
        // Closing with the Connect still unread resets the peer instead.
        Err(error) => assert_eq!(error.kind(), io::ErrorKind::ConnectionReset, "{error}"),
    }
    wait_for(|| late_server.is_finished());
    late_server.join().unwrap();
    assert!(!host.lock().unwrap().clients.contains_key(&2));
    drop(lease);
}

pub(super) mod lifecycle_retention_tests;
mod native_startup_shutdown_tests;
pub(super) mod owner_cleanup_tests;
mod startup_recovery_tests;
