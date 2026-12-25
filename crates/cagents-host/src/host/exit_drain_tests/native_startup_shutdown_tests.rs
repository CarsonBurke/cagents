//! Actual retained-helper pre-discovery startup versus ordinary HOST exit.
//! RPC is the existing predetermined fixture User, not delegated-agent proof.
use super::*;
use crate::{
    agent::Provider,
    chat::{
        self as provider_chat,
        protocol::{ExecutionContext, LaunchOutcome},
        runtime::startup_observation::{Event, Observation, Spawned},
    },
    terminal_ipc::{SHUTDOWN_VERSION, ShutdownOperation, ShutdownOutcome},
};
use std::{
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    sync::atomic::{AtomicBool, Ordering},
};

type StartResult = Result<ServerResponse, ProtocolError>;

/// Install this before starting any worker. Every unwind cancels the ORIGINAL
/// context and observes its caller's Err BEFORE releasing the pre-provider gate.
/// There is no numeric-PID, process-group or descendant-signaling cleanup.
struct StartupFence {
    gate: Option<File>,
    context: Arc<OnceLock<Arc<ExecutionContext>>>,
    host: SharedHost,
    results: mpsc::Receiver<StartResult>,
    result: Option<StartResult>,
    worker: Option<JoinHandle<()>>,
    worker_finished: Arc<AtomicBool>,
    cleanup: Option<(
        mpsc::Receiver<Result<LaunchOutcome, String>>,
        JoinHandle<()>,
    )>,
}

impl StartupFence {
    fn observe_caller(&mut self) {
        if self.result.is_none() {
            self.result = self.results.try_recv().ok();
        }
    }

    fn caller_cancelled(&self) -> bool {
        self.result.as_ref().is_some_and(Result::is_err)
    }

    fn begin_failure_cleanup(&mut self) -> Result<(), String> {
        if self.cleanup.is_some() {
            return Ok(());
        }
        let context = self.context.clone();
        let finished = self.worker_finished.clone();
        let (complete, completion) = mpsc::channel();
        let cleanup = thread::Builder::new()
            .name("fixture-original-startup-cleanup".into())
            .spawn(move || {
                // An unwind can happen even before the real owner is claimed.
                // NoProvider at that instant is not cancellation of future work.
                let deadline = Instant::now() + Duration::from_secs(8);
                let result = loop {
                    let result = context
                        .get()
                        .map_or(Ok(LaunchOutcome::NoProvider), |context| {
                            context.reconcile_cleanup()
                        });
                    if result != Ok(LaunchOutcome::NoProvider) || finished.load(Ordering::Acquire) {
                        break result;
                    }
                    if Instant::now() >= deadline {
                        break Err(
                            "original startup owner did not become observable for cleanup".into(),
                        );
                    }
                    thread::sleep(Duration::from_millis(5));
                };
                let _ = complete.send(result);
            })
            .map_err(|error| error.to_string())?;
        self.cleanup = Some((completion, cleanup));
        Ok(())
    }

    fn release_after_cancellation(&mut self) -> Result<(), String> {
        self.observe_caller();
        if self.result.is_none() {
            self.result = self.results.recv_timeout(Duration::from_secs(5)).ok();
        }
        if !self.caller_cancelled() {
            // Keep this exact inode locked until the private fixture process
            // exits and closes its control sockets. Unlocking an un-cancelled
            // helper could start a provider after the test has failed.
            if let Some(gate) = self.gate.take() {
                std::mem::forget(gate);
            }
            return Err(
                "original startup caller did not return Err; pre-provider gate retained".into(),
            );
        }
        if let Some(worker) = self.worker.take() {
            worker
                .join()
                .map_err(|_| "original startup worker panicked")?;
        }
        eprintln!(
            "Original caller Err observed while pre-provider gate remains held; releasing gate"
        );
        drop(self.gate.take());
        Ok(())
    }

    fn finish_failure_cleanup(&mut self) -> Result<(), String> {
        if let Some((completion, cleanup)) = self.cleanup.take() {
            let outcome = completion
                .recv_timeout(Duration::from_secs(8))
                .map_err(|error| format!("original cleanup did not settle: {error}"))??;
            cleanup
                .join()
                .map_err(|_| "original cleanup worker panicked")?;
            if !matches!(
                outcome,
                LaunchOutcome::NoProvider | LaunchOutcome::TeardownProved
            ) {
                return Err("original cleanup did not prove teardown".into());
            }
        }
        Ok(())
    }

    fn outcome(&self) -> LaunchOutcome {
        self.context
            .get()
            .map_or(LaunchOutcome::NoProvider, |context| context.outcome())
    }
}

impl Drop for StartupFence {
    fn drop(&mut self) {
        if self.gate.is_some() {
            let cleanup = self.begin_failure_cleanup();
            let released = self.release_after_cancellation();
            if let Err(error) = cleanup
                .and(released)
                .and_then(|()| self.finish_failure_cleanup())
            {
                eprintln!("Exact startup failure cleanup remains unconfirmed: {error}");
            }
        }
        self.host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .request_shutdown();
        crate::daemon::wake();
    }
}

#[derive(Debug)]
struct GateWait {
    fd: i32,
    device: u64,
    inode: u64,
}

fn flock_arguments(syscall: &str) -> Option<(i32, u64)> {
    let mut fields = syscall.split_whitespace();
    if fields.next()?.parse::<libc::c_long>().ok()? != libc::SYS_flock {
        return None;
    }
    let fd = u64::from_str_radix(fields.next()?.strip_prefix("0x")?, 16).ok()?;
    let operation = u64::from_str_radix(fields.next()?.strip_prefix("0x")?, 16).ok()?;
    Some((i32::try_from(fd).ok()?, operation))
}

fn blocked_at_gate(helper: &Spawned, gate: &File) -> Result<Option<GateWait>, String> {
    if !helper.process.is_current() || helper_exited(helper) {
        return Ok(None);
    }
    let syscall = fs::read_to_string(format!("/proc/{}/syscall", helper.process.pid))
        .map_err(|error| format!("cannot observe original helper syscall: {error}"))?;
    let Some((fd, operation)) = flock_arguments(&syscall) else {
        return Ok(None);
    };
    if operation != libc::LOCK_SH as u64 {
        return Ok(None);
    }
    // Compare two stat views of the SAME open inode. /proc/locks instead
    // prints the inode's superblock device; filesystems such as btrfs may
    // report a different device from stat for a subvolume.
    let held = gate.metadata().map_err(|error| error.to_string())?;
    let observed = fs::metadata(format!("/proc/{}/fd/{fd}", helper.process.pid))
        .map_err(|error| format!("cannot inspect original flock descriptor: {error}"))?;
    if !observed.is_file()
        || (held.dev(), held.ino()) != (observed.dev(), observed.ino())
        || !helper.process.is_current()
        || helper_exited(helper)
    {
        return Ok(None);
    }
    // The exclusive gate remains held. This exact blocking LOCK_SH on that
    // inode cannot finish, so the observed syscall proves the preflight gate.
    Ok(Some(GateWait {
        fd,
        device: observed.dev(),
        inode: observed.ino(),
    }))
}

fn helper_exited(helper: &Spawned) -> bool {
    let mut poll = libc::pollfd {
        fd: helper.pidfd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    assert!(unsafe { libc::poll(&mut poll, 1, 0) } >= 0);
    poll.revents & libc::POLLIN != 0
}

#[derive(Debug)]
struct WhileGated {
    caller_cancelled_by_shutdown: bool,
    host_returned_before_proof: bool,
    same_startup_retained: bool,
    cleanup_still_uncertain: bool,
    helper_alive_and_blocked: bool,
    helper_has_no_children: bool,
    lease_held: bool,
    listener_present: bool,
    fresh_user_can_inspect: bool,
}

impl WhileGated {
    fn qualified(&self) -> bool {
        self.caller_cancelled_by_shutdown
            && !self.host_returned_before_proof
            && self.same_startup_retained
            && self.cleanup_still_uncertain
            && self.helper_alive_and_blocked
            && self.helper_has_no_children
            && self.lease_held
            && self.listener_present
            && self.fresh_user_can_inspect
    }
}

#[test]
fn ordinary_host_exit_cancels_and_retains_the_exact_pre_discovery_native_startup_until_reaped() {
    pre_discovery_shutdown(StartupPath::ConfirmedShutdown);
}

#[test]
fn ordinary_host_exit_cancels_an_admitted_native_startup_before_waiting_for_control_writer() {
    pre_discovery_shutdown(StartupPath::SharedReader);
}

#[test]
fn ordinary_host_exit_cancels_a_chat_start_admitted_over_ipc() {
    pre_discovery_shutdown(StartupPath::WireReader);
}

#[test]
fn retained_helper_proves_no_provider_if_its_startup_stream_closes_before_the_request() {
    use std::os::unix::process::CommandExt;

    if crate::retained_fixture::run_isolated() {
        return;
    }
    let test_thread = thread::current();
    if private_runtime_case(test_thread.name().unwrap(), Some("retained-startup")).is_none() {
        return;
    }
    let (control, peer) = UnixStream::pair().unwrap();
    let fd = peer.as_raw_fd();
    let helper = std::env::var_os(crate::host::fixture_test::MATCHED_HELPER).unwrap();
    let mut command = Command::new(helper);
    command.arg("--cagents-native-actor").arg(fd.to_string());
    // The matched helper inherits only its private startup descriptor.
    unsafe {
        command.pre_exec(move || {
            crate::daemon::seal_inherited_descriptors()?;
            if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = TestChild(command.spawn().unwrap());
    drop(peer);
    drop(control);
    let mut outcome = None;
    wait_for(|| {
        outcome = child.0.try_wait().unwrap();
        outcome.is_some()
    });
    assert_eq!(outcome.unwrap().code(), Some(73));
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StartupPath {
    ConfirmedShutdown,
    SharedReader,
    WireReader,
}

fn transcript_gate(paths: &RuntimePaths) -> File {
    let gate_path = paths.directory.join("transcript-cache.lock");
    let gate = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&gate_path)
        .unwrap();
    let metadata = gate.metadata().unwrap();
    assert!(metadata.is_file());
    assert_eq!(metadata.uid(), crate::daemon::current_uid());
    assert_eq!(metadata.nlink(), 1);
    assert_eq!(metadata.mode() & 0o777, 0o600);
    while unsafe { libc::flock(gate.as_raw_fd(), libc::LOCK_EX) } != 0 {
        let error = io::Error::last_os_error();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted, "{error}");
    }
    gate
}

#[test]
fn ordinary_exit_reconciles_the_managed_dispatch_launch_after_reaping() {
    managed_dispatch_shutdown(false);
}

#[test]
fn ordinary_exit_releases_a_dispatch_already_waiting_for_startup_teardown() {
    managed_dispatch_shutdown(true);
}

fn managed_dispatch_shutdown(already_waiting_for_cleanup: bool) {
    use crate::agent_execution::{
        Authority, Destination, Operation, Reply, Spec, State, Submit, Surface, Target,
    };
    use crate::{model::ProjectKind, workspace_model::ModelEdit};
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let thread = thread::current();
    let Some(root) = private_runtime_case(thread.name().unwrap(), Some("retained-startup")) else {
        return;
    };
    let paths = RuntimePaths::discover().unwrap();
    let (host, completion, running) = run_host();
    let project = root.join("project");
    let observation = Observation::install_for_directory(
        project.clone(),
        already_waiting_for_cleanup.then_some(Duration::from_millis(500)),
    );
    let gate = transcript_gate(&paths);
    let registry = super::super::agent_execution::registry(&host).unwrap();
    let store = {
        let mut registry = registry.lock().unwrap();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: project.clone(),
                name: "Fixture project".into(),
                kind: ProjectKind::Folder,
            })
            .unwrap();
        registry.path().to_owned()
    };
    let mut client = Rpc::connect(&paths.socket);
    let ServerResponse::Agent(Reply::Accepted(accepted)) = client
        .request(ClientRequest::Agent {
            authority: Authority::default(),
            operation: Operation::Submit(Submit {
                name: None,
                destination: Destination::New(Spec {
                    provider: Provider::Claude,
                    account: None,
                    target: Target {
                        repository: project.clone(),
                        directory: project,
                        placement: None,
                    },
                    surface: Surface::Chat,
                    model: None,
                    permission_mode: None,
                    reasoning_effort: None,
                }),
                prompt: "Fixture prompt".into(),
                idempotency_key: "fixture-launch".into(),
            }),
        })
        .unwrap()
    else {
        panic!("managed dispatch was not accepted");
    };
    let Event::Spawned(helper) = observation.events.recv_timeout(EVENTUALLY).unwrap() else {
        panic!("expected the actual retained startup helper");
    };
    let helper = helper.unwrap();
    wait_for(|| blocked_at_gate(&helper, &gate).is_ok_and(|evidence| evidence.is_some()));
    if already_waiting_for_cleanup {
        observation
            .waiting_for_cleanup
            .recv_timeout(EVENTUALLY)
            .unwrap();
    }
    assert!(
        registry
            .lock()
            .unwrap()
            .pending_agent_launch(accepted.agent.id)
            .unwrap()
            .is_some()
    );
    host.lock().unwrap().request_shutdown();
    crate::daemon::wake();
    wait_for(|| {
        registry
            .lock()
            .unwrap()
            .agent_run(accepted.run.id)
            .unwrap()
            .state
            == State::Interrupted
    });
    assert!(HostLease::is_held(&paths).unwrap());
    assert!(
        registry
            .lock()
            .unwrap()
            .pending_agent_launch(accepted.agent.id)
            .unwrap()
            .is_some()
    );
    assert!(matches!(
        Rpc::connect(&paths.socket)
            .request(ClientRequest::List)
            .unwrap(),
        ServerResponse::Listed { .. },
    ));
    drop(gate);
    let Event::Reaped(status) = observation.events.recv_timeout(EVENTUALLY).unwrap() else {
        panic!("expected the original helper's sole reaper");
    };
    assert_eq!(status.unwrap().code(), Some(73));
    completion.recv_timeout(EVENTUALLY).unwrap().unwrap();
    running.join().unwrap();
    assert!(!HostLease::is_held(&paths).unwrap());
    assert!(!root.join("spawns").exists());
    let mut restart_proof = client.proof.clone();
    restart_proof.host_incarnation = HostIncarnation::new("fixture-restart");
    let mut restarted = HostState::new(restart_proof);
    let store = model::Registry::at(&store).unwrap();
    assert!(
        store
            .pending_agent_launch(accepted.agent.id)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        store.agent_run(accepted.run.id).unwrap().state,
        State::Interrupted
    );
    restarted.install_model(store);
    let restarted = Arc::new(state::HostLock::new(restarted));
    assert!(
        super::super::agent_execution::process(
            &restarted,
            Authority::default(),
            Operation::Close(accepted.agent.id),
        )
        .is_ok()
    );
}

#[test]
fn refused_start_ends_its_helper_and_removes_its_pending_row() {
    use crate::agent_execution::{
        Destination, HostedSession, Origin, Spec, Submit, Surface, Target,
    };
    use crate::{model::ProjectKind, workspace_model::ModelEdit};
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let thread = thread::current();
    let Some(root) = private_runtime_case(thread.name().unwrap(), Some("retained-startup")) else {
        return;
    };
    let paths = RuntimePaths::discover().unwrap();
    let (host, completion, running) = run_host();
    let proof = host.lock().unwrap().proof().clone();
    let project = root.join("project");
    let mut source = provider_chat::fresh_session(
        Provider::Claude,
        TerminalId::new(),
        project.clone(),
        &crate::account::Account::system(Provider::Claude),
    )
    .unwrap();
    source.proof = Some(proof.clone());
    let mut other_lineage = source.clone();
    other_lineage.proof = Some(HostSessionProof {
        host_incarnation: HostIncarnation::new("earlier-daemon"),
        ..proof.clone()
    });
    other_lineage.launch.recipe.program = "other-agent".into();
    let registry = super::super::agent_execution::registry(&host).unwrap();
    {
        let mut store = registry.lock().unwrap();
        store
            .apply(&ModelEdit::OpenProject {
                repository: project.clone(),
                name: "Fixture project".into(),
                kind: ProjectKind::Folder,
            })
            .unwrap();
        let accepted = store
            .submit_agent(
                &Origin::User,
                &Submit {
                    name: None,
                    destination: Destination::New(Spec {
                        provider: Provider::Claude,
                        account: None,
                        target: Target {
                            repository: project.clone(),
                            directory: project.clone(),
                            placement: None,
                        },
                        surface: Surface::Chat,
                        model: None,
                        permission_mode: None,
                        reasoning_effort: None,
                    }),
                    prompt: "Initial prompt".into(),
                    idempotency_key: "refused-start-fixture".into(),
                },
                1,
            )
            .unwrap();
        store
            .bind_agent(
                accepted.agent.id,
                None,
                HostedSession::Chat(other_lineage.clone()),
            )
            .unwrap();
    }
    let context = Arc::new(ExecutionContext::capture(&project).unwrap());
    let observation = Observation::install(source.clone(), Some(context.clone()));
    let refusal =
        super::super::chat::start_execution(&host, 0, source.clone(), context.clone()).unwrap_err();
    assert!(
        refusal
            .message
            .contains("The durable agent belongs to another session lineage"),
        "{}",
        refusal.message
    );
    let identity = context.retained_startup_identity().unwrap();
    let Event::Spawned(helper) = observation.events.recv_timeout(EVENTUALLY).unwrap() else {
        panic!("expected the refused start's helper to have spawned");
    };
    let helper = helper.unwrap();
    let Event::Reaped(status) = observation.events.recv_timeout(EVENTUALLY).unwrap() else {
        panic!("expected the refused start to end and reap its helper");
    };
    assert_eq!(status.unwrap().code(), Some(73));
    assert!(helper_exited(&helper));
    assert!(
        registry
            .lock()
            .unwrap()
            .native_actor_ownership(identity.instance)
            .unwrap()
            .is_none(),
        "refused start must remove its pending ownership row once the helper ends"
    );
    assert!(host.lock().unwrap().native_actor_startups.is_empty());
    assert!(!super::super::chat::has_native_owner(&source).unwrap());
    host.lock().unwrap().request_shutdown();
    crate::daemon::wake();
    completion.recv_timeout(EVENTUALLY).unwrap().unwrap();
    running.join().unwrap();
    assert!(!HostLease::is_held(&paths).unwrap());
}

#[test]
fn ordinary_exit_ends_an_unadopted_committed_pending_helper() {
    use crate::agent_execution::{
        Destination, HostedSession, Origin, Spec, Submit, Surface, Target,
    };
    use crate::chat::runtime::Handle;
    use crate::{model::ProjectKind, workspace_model::ModelEdit};
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let thread = thread::current();
    let Some(root) = private_runtime_case(thread.name().unwrap(), Some("retained-startup")) else {
        return;
    };
    let paths = RuntimePaths::discover().unwrap();
    let (host, completion, running) = run_host();
    let proof = host.lock().unwrap().proof().clone();
    let project = root.join("project");
    let mut source = provider_chat::fresh_session(
        Provider::Claude,
        TerminalId::new(),
        project.clone(),
        &crate::account::Account::system(Provider::Claude),
    )
    .unwrap();
    source.proof = Some(proof.clone());
    let mut old_source = source.clone();
    old_source.proof = Some(HostSessionProof {
        host_incarnation: HostIncarnation::new("earlier-daemon"),
        ..proof.clone()
    });
    old_source.launch.recipe.program = "other-agent".into();
    let registry = super::super::agent_execution::registry(&host).unwrap();
    let agent_id = {
        let mut store = registry.lock().unwrap();
        store
            .apply(&ModelEdit::OpenProject {
                repository: project.clone(),
                name: "Fixture project".into(),
                kind: ProjectKind::Folder,
            })
            .unwrap();
        let accepted = store
            .submit_agent(
                &Origin::User,
                &Submit {
                    name: None,
                    destination: Destination::New(Spec {
                        provider: Provider::Claude,
                        account: None,
                        target: Target {
                            repository: project.clone(),
                            directory: project.clone(),
                            placement: None,
                        },
                        surface: Surface::Chat,
                        model: None,
                        permission_mode: None,
                        reasoning_effort: None,
                    }),
                    prompt: "Initial prompt".into(),
                    idempotency_key: "unadopted-pending-stop".into(),
                },
                1,
            )
            .unwrap();
        store
            .bind_agent(
                accepted.agent.id,
                None,
                HostedSession::Chat(old_source.clone()),
            )
            .unwrap();
        accepted.agent.id
    };
    let context = Arc::new(ExecutionContext::capture(&project).unwrap());
    let observation = Observation::install(source.clone(), Some(context.clone()));
    let (mut spec, adapter) = provider_chat::protocol::create(&source.launch).unwrap();
    spec.execution = Some(context.clone());
    let prepared = provider_chat::protocol::Prepared::of(&source.launch, adapter.as_ref()).unwrap();
    let environment = spec.environment.clone();
    let pending = Handle::start_remote_owned(
        spec,
        source.clone(),
        prepared,
        environment,
        Vec::new(),
        |_| {},
    )
    .unwrap();
    let identity = pending.actor_identity().unwrap();
    context.remember_startup_census(&identity, source.clone());
    registry
        .lock()
        .unwrap()
        .register_pending_native_actor_ownership(
            identity.instance,
            &identity.record,
            &source,
            pending.launch_account_scope(),
        )
        .unwrap();
    pending.commit_native_installation().unwrap();
    host.lock().unwrap().native_actor_startups.insert(
        source.id,
        super::super::chat::retained_actor::Startup::for_test(source.clone(), context.clone()),
    );
    drop(pending);

    host.lock().unwrap().request_shutdown();
    crate::daemon::wake();
    let Event::Spawned(helper) = observation.events.recv_timeout(EVENTUALLY).unwrap() else {
        panic!("expected the unadopted committed pending helper");
    };
    let helper = helper.unwrap();
    let Event::Reaped(status) = observation.events.recv_timeout(EVENTUALLY).unwrap() else {
        panic!("expected daemon stop to end and reap the unadopted pending helper");
    };
    assert_eq!(status.unwrap().code(), Some(74));
    assert!(helper_exited(&helper));
    completion.recv_timeout(EVENTUALLY).unwrap().unwrap();
    running.join().unwrap();
    assert!(!HostLease::is_held(&paths).unwrap());
    assert!(host.lock().unwrap().native_actor_startups.is_empty());
    let store = registry.lock().unwrap();
    assert!(
        store
            .native_actor_retirement(identity.instance)
            .unwrap()
            .is_some()
    );
    let agent = store.agent(agent_id).unwrap();
    assert!(
        !agent.closed,
        "daemon stop must not close the unadopted agent"
    );
    assert_eq!(agent.session, Some(HostedSession::Chat(old_source)));
}

#[test]
fn ordinary_exit_retires_a_committed_actor_when_host_publication_failed() {
    committed_startup_shutdown(StartupCut::Publication);
}

#[test]
fn ordinary_exit_clears_the_native_census_after_private_install_is_cancelled() {
    private_install_shutdown(false);
}

#[test]
fn ordinary_exit_clears_the_native_census_after_a_private_close_without_retirement() {
    private_install_shutdown(true);
}

#[test]
fn ordinary_exit_reaps_a_private_startup_without_an_execution_registry() {
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let thread = thread::current();
    let Some(root) = private_runtime_case(thread.name().unwrap(), Some("retained-startup")) else {
        return;
    };
    let paths = RuntimePaths::discover().unwrap();
    let (host, completion, running) = run_host();
    host.services().set_execution_registry(None);
    let project = root.join("project");
    let mut source = provider_chat::fresh_session(
        Provider::Claude,
        TerminalId::new(),
        project.clone(),
        &crate::account::Account::system(Provider::Claude),
    )
    .unwrap();
    source.proof = Some(host.lock().unwrap().proof().clone());
    let observation = Observation::install(source.clone(), None);
    let context = Arc::new(ExecutionContext::capture(&project).unwrap());
    assert!(super::super::chat::start_execution(&host, 0, source, context.clone()).is_err());
    assert!(context.retained_startup_identity().is_some());
    assert!(context.startup_census_source().is_none());
    host.lock().unwrap().request_shutdown();
    crate::daemon::wake();
    let Event::Spawned(helper) = observation.events.recv_timeout(EVENTUALLY).unwrap() else {
        panic!("expected a helper to have reached the absent registry");
    };
    let Event::Reaped(status) = observation.events.recv_timeout(EVENTUALLY).unwrap() else {
        panic!("expected exact reaping without a registry");
    };
    assert_eq!(status.unwrap().code(), Some(73));
    assert!(helper_exited(&helper.unwrap()));
    completion.recv_timeout(EVENTUALLY).unwrap().unwrap();
    running.join().unwrap();
    assert!(!HostLease::is_held(&paths).unwrap());
}

fn private_install_shutdown(closed: bool) {
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let thread = thread::current();
    let Some(root) = private_runtime_case(thread.name().unwrap(), Some("retained-startup")) else {
        return;
    };
    let paths = RuntimePaths::discover().unwrap();
    let (host, completion, running) = run_host();
    let mut client = Rpc::connect(&paths.socket);
    let mut source = provider_chat::fresh_session(
        Provider::Claude,
        TerminalId::new(),
        root.join("project"),
        &crate::account::Account::system(Provider::Claude),
    )
    .unwrap();
    source.proof = Some(client.proof.clone());
    let observation = Observation::install(source.clone(), None);
    let (arrived, release) =
        super::super::chat::retained_actor::startup_install_fixture::arm(source.id);
    let requested = source.clone();
    let starting = thread::spawn(move || {
        client.request(ClientRequest::ChatStart {
            session: requested,
            source: None,
            terminate_source: false,
            execution_environment: Default::default(),
        })
    });
    arrived.recv_timeout(EVENTUALLY).unwrap();
    let context = observation.context.get().unwrap();
    let identity = context.retained_startup_identity().unwrap();
    if closed {
        use crate::chat::runtime::Handle;
        let proof = source.proof.clone().unwrap();
        let close = Handle::adopt_remote_for_close(&identity.record, source, proof.clone(), |_| {})
            .unwrap();
        close.close().unwrap();
        let observed = Handle::inspect_remote(&identity.record, proof).unwrap();
        assert!(observed.state.close.exited && !observed.state.installed);
    }
    let registry = super::super::agent_execution::registry(&host).unwrap();
    assert!(
        registry
            .lock()
            .unwrap()
            .native_actor_ownership(identity.instance)
            .unwrap()
            .unwrap()
            .is_pending()
    );
    host.lock().unwrap().request_shutdown();
    crate::daemon::wake();
    wait_for(|| context.startup_cancel_requested());
    release.send(()).unwrap();
    assert!(starting.join().unwrap().unwrap_err().retryable);
    let Event::Spawned(helper) = observation.events.recv_timeout(EVENTUALLY).unwrap() else {
        panic!("expected the exact private helper before commit");
    };
    let Event::Reaped(status) = observation.events.recv_timeout(EVENTUALLY).unwrap() else {
        panic!("expected the original private helper's reaper");
    };
    assert_eq!(status.unwrap().code(), Some(73));
    assert!(helper_exited(&helper.unwrap()));
    completion.recv_timeout(EVENTUALLY).unwrap().unwrap();
    running.join().unwrap();
    assert!(
        registry
            .lock()
            .unwrap()
            .native_actor_ownership(identity.instance)
            .unwrap()
            .is_none()
    );
    assert!(!root.join("prompts").exists());
}

#[test]
fn a_new_chat_whose_helper_is_killed_before_it_answers_starts_again_and_closes() {
    killed_private_start(KilledAt::Creation);
}

#[test]
fn a_new_chat_whose_helper_is_killed_before_its_installation_starts_again_and_closes() {
    killed_private_start(KilledAt::Installation);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum KilledAt {
    /// As soon as it exists. Whatever it got to by then, the outcome is one.
    Creation,
    /// Held once it is recorded, before it is told to go on.
    Installation,
}

fn killed_private_start(at: KilledAt) {
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let thread = thread::current();
    let Some(root) = private_runtime_case(thread.name().unwrap(), Some("retained-startup")) else {
        return;
    };
    let paths = RuntimePaths::discover().unwrap();
    let (host, completion, running) = run_host();
    let proof = host.lock().unwrap().proof().clone();
    let start = |source: &provider_chat::Session| {
        let mut client = Rpc::connect(&paths.socket);
        let requested = source.clone();
        thread::spawn(move || {
            client.request(ClientRequest::ChatStart {
                session: requested,
                source: None,
                terminate_source: false,
                execution_environment: Default::default(),
            })
        })
    };
    // A start of its own, whose helper is killed.
    let killed = || {
        let mut source = provider_chat::fresh_session(
            Provider::Claude,
            TerminalId::new(),
            root.join("project"),
            &crate::account::Account::system(Provider::Claude),
        )
        .unwrap();
        source.proof = Some(proof.clone());
        let observation = Observation::install(source.clone(), None);
        let held = (at == KilledAt::Installation)
            .then(|| super::super::chat::retained_actor::startup_install_fixture::arm(source.id));
        let starting = start(&source);
        let Event::Spawned(helper) = observation.events.recv_timeout(EVENTUALLY).unwrap() else {
            panic!("expected the helper's creation");
        };
        let helper = helper.unwrap();
        if let Some((arrived, _)) = &held {
            arrived.recv_timeout(EVENTUALLY).unwrap();
        }
        assert_eq!(unsafe { libc::kill(helper.process.pid, libc::SIGKILL) }, 0);
        let Event::Reaped(status) = observation.events.recv_timeout(EVENTUALLY).unwrap() else {
            panic!("expected the helper's end");
        };
        assert_eq!(status.unwrap().code(), None);
        // Its provider, if it got to start one, ends on its own.
        wait_for(|| {
            crate::chat::runtime::retained_actor_abandoned(&helper.process, &helper.process)
                .unwrap()
        });
        if let Some((_, release)) = held {
            release.send(()).unwrap();
        }
        starting.join().unwrap().unwrap_err();
        let context = observation.context.get().unwrap().clone();
        assert_eq!(context.killed_startup().unwrap().terminal, source.id);
        assert!(
            host.lock()
                .unwrap()
                .native_actor_startups
                .contains_key(&source.id)
        );
        source
    };

    let again = killed();
    assert!(matches!(
        start(&again).join().unwrap().unwrap(),
        ServerResponse::ChatAttached { .. }
    ));
    assert!(host.lock().unwrap().chats.contains_key(&again.id));

    // Its first Close settles it.
    let closed = killed();
    super::super::chat::close_retained_native(&host, &closed).unwrap();
    {
        let state = host.lock().unwrap();
        assert!(state.native_actor_startups.is_empty());
        assert!(!state.chats.contains_key(&closed.id));
    }

    // One left alone doesn't keep the daemon from exiting.
    let left = killed();
    host.lock().unwrap().request_shutdown();
    crate::daemon::wake();
    completion.recv_timeout(EVENTUALLY).unwrap().unwrap();
    running.join().unwrap();
    assert!(
        !host
            .lock()
            .unwrap()
            .native_actor_startups
            .contains_key(&left.id)
    );
    assert!(!root.join("prompts").exists());
}

#[test]
fn ordinary_exit_retires_a_committed_replacement_of_a_history_reader() {
    committed_startup_shutdown(StartupCut::ReplacingHistory);
}

#[test]
fn ordinary_exit_keeps_the_pending_named_actor_through_failed_retirement_writes() {
    committed_startup_shutdown(StartupCut::AwaitingConfirmation);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StartupCut {
    Publication,
    ReplacingHistory,
    AwaitingConfirmation,
}

fn committed_startup_shutdown(cut: StartupCut) {
    use crate::chat::runtime::Handle;
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let thread = thread::current();
    let Some(root) = private_runtime_case(thread.name().unwrap(), Some("retained-startup")) else {
        return;
    };
    let paths = RuntimePaths::discover().unwrap();
    let (host, completion, running) = run_host();
    let registry = super::super::agent_execution::registry(&host).unwrap();
    let fault = rusqlite::Connection::open(registry.lock().unwrap().path()).unwrap();
    fault
        .execute_batch(
            "CREATE TRIGGER reject_retirement BEFORE INSERT ON native_actor_retirements
         BEGIN SELECT RAISE(ABORT, 'fixture retirement write refused'); END;",
        )
        .unwrap();
    if cut != StartupCut::AwaitingConfirmation {
        fault
            .execute_batch(
                "CREATE TRIGGER reject_publication BEFORE UPDATE ON native_actor_ownerships
             BEGIN SELECT RAISE(ABORT, 'fixture post-commit publication refused'); END;",
            )
            .unwrap();
    }
    let proof = host.lock().unwrap().proof().clone();
    let context = Arc::new(ExecutionContext::capture(&root.join("project")).unwrap());
    let mut source = provider_chat::fresh_session(
        Provider::Claude,
        TerminalId::new(),
        root.join("project"),
        &crate::account::Account::system(Provider::Claude),
    )
    .unwrap();
    source.proof = Some(proof.clone());
    if cut != StartupCut::Publication {
        let saved = "a65410e0-303d-4d4e-b446-6e943dd8ceaf";
        source.launch.session_id = Some(saved.into());
        let key: String = root
            .join("project")
            .to_str()
            .unwrap()
            .chars()
            .map(|value| {
                if value.is_ascii_alphanumeric() {
                    value
                } else {
                    '-'
                }
            })
            .collect();
        let directory = root.join("home/.claude/projects").join(key);
        fs::create_dir_all(&directory).unwrap();
        fs::write(
            directory.join(format!("{saved}.jsonl")),
            format!(
                "{}\n",
                serde_json::json!({
                    "type": "user",
                    "uuid": "fixture-saved-message",
                    "parentUuid": null,
                    "sessionId": saved,
                    "message": {"role": "user", "content": "Saved fixture message"},
                })
            ),
        )
        .unwrap();
    }
    if cut == StartupCut::ReplacingHistory {
        assert!(matches!(
            Rpc::connect(&paths.socket)
                .request(ClientRequest::ChatAttach {
                    session: source.clone()
                })
                .unwrap(),
            ServerResponse::ChatAttached { .. },
        ));
        assert!(
            host.lock().unwrap().chats[&source.id]
                .handle()
                .is_read_only_history()
        );
    }
    let observation = if cut == StartupCut::AwaitingConfirmation {
        Observation::install_for_directory(root.join("project"), None)
    } else {
        Observation::install(source.clone(), Some(context.clone()))
    };
    let identity = if cut == StartupCut::AwaitingConfirmation {
        // The provider can answer initialize as soon as the actor is published.
        // Take the shutdown cut before the host can consume that confirmation.
        let (arrived, at_confirmation) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        let pause = RetainedConfirmation {
            session: source.id,
            arrived,
            resume,
        };
        assert!(
            RETAINED_CONFIRMATION
                .lock()
                .unwrap()
                .replace(pause)
                .is_none()
        );

        let mut client = Rpc::connect(&paths.socket);
        let requested = source.clone();
        let starting = thread::spawn(move || {
            client.request(ClientRequest::ChatStart {
                session: requested,
                source: None,
                terminate_source: false,
                execution_environment: Default::default(),
            })
        });
        at_confirmation
            .recv_timeout(EVENTUALLY)
            .expect("the named actor did not reach confirmation");
        let identity = observation
            .context
            .get()
            .unwrap()
            .retained_startup_identity()
            .unwrap();
        {
            let mut state = host.lock().unwrap();
            assert!(state.chats.contains_key(&source.id));
            assert!(state.native_actor_startups.contains_key(&source.id));
            state.request_shutdown();
            assert!(state.is_shutting_down());
        }
        crate::daemon::wake();
        release.send(()).unwrap();
        assert!(starting.join().unwrap().unwrap_err().retryable);
        identity
    } else {
        let refusal =
            super::super::chat::start_execution(&host, 0, source.clone(), context.clone())
                .unwrap_err();
        assert!(
            refusal
                .message
                .contains("fixture post-commit publication refused"),
            "{}",
            refusal.message
        );
        let identity = context.retained_startup_identity().unwrap();
        assert!(
            Handle::inspect_remote(&identity.record, proof)
                .unwrap()
                .state
                .installed
        );
        assert_eq!(
            host.lock().unwrap().chats.contains_key(&source.id),
            cut == StartupCut::ReplacingHistory
        );
        host.lock().unwrap().request_shutdown();
        crate::daemon::wake();
        identity
    };
    let context = observation.context.get().unwrap();
    let Event::Spawned(helper) = observation.events.recv_timeout(EVENTUALLY).unwrap() else {
        panic!("expected the originally committed helper");
    };
    let helper = helper.unwrap();
    let Event::Reaped(status) = observation.events.recv_timeout(EVENTUALLY).unwrap() else {
        panic!("expected semantic close to retire that helper");
    };
    assert_eq!(status.unwrap().code(), Some(74));
    assert!(helper_exited(&helper));
    assert!(!identity.record.root.is_current());
    assert!(HostLease::is_held(&paths).unwrap());
    assert!(matches!(
        completion.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
    assert!(host.lock().unwrap().native_actor_startups[&source.id].matches_owner(&source, context));
    assert!(matches!(
        Rpc::connect(&paths.socket)
            .request(ClientRequest::List)
            .unwrap(),
        ServerResponse::Listed { .. },
    ));
    assert!(matches!(
        Rpc::connect(&paths.socket)
            .request(ClientRequest::DaemonStatus)
            .unwrap(),
        ServerResponse::DaemonStatus(status)
            if status.shutdown == Some(crate::terminal_ipc::ShutdownState::Draining)
    ));
    wait_for(|| {
        host.lifecycle()
            .shutdown_waiting()
            .as_deref()
            .is_some_and(|waiting| {
                waiting.contains("pending Claude Code helper")
                    && waiting.contains("fixture retirement write refused")
            })
    });
    assert!(
        registry
            .lock()
            .unwrap()
            .native_actor_retirement(identity.instance)
            .unwrap()
            .is_none()
    );
    fault
        .execute_batch("DROP TRIGGER reject_retirement;")
        .unwrap();
    completion.recv_timeout(EVENTUALLY).unwrap().unwrap();
    running.join().unwrap();
    assert!(!HostLease::is_held(&paths).unwrap());
    assert!(
        registry
            .lock()
            .unwrap()
            .native_actor_retirement(identity.instance)
            .unwrap()
            .is_some()
    );
    assert!(!root.join("prompts").exists());
}

fn pre_discovery_shutdown(path: StartupPath) {
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let test_thread = thread::current();
    let name = test_thread.name().unwrap();
    let Some(root) = private_runtime_case(name, Some("retained-startup")) else {
        return;
    };
    let paths = RuntimePaths::discover().unwrap();
    assert_ne!(
        std::env::temp_dir().canonicalize().unwrap(),
        paths.directory
    );
    let (host, completed, running) = run_host();
    let mut user = Rpc::connect(&paths.socket);
    let gate = transcript_gate(&paths);

    let mut source = provider_chat::fresh_session(
        Provider::Claude,
        TerminalId::new(),
        root.join("project"),
        &crate::account::Account::system(Provider::Claude),
    )
    .unwrap();
    // Existing inert ELF is only executable-validation input. The helper must
    // observe cancellation after preflight and never reach provider creation.
    // No provider protocol script or substituted helper implements the oracle.
    source.launch.recipe.program = "/usr/bin/false".into();
    source.proof = Some(user.proof.clone());
    let context = (path != StartupPath::WireReader)
        .then(|| Arc::new(ExecutionContext::capture(&root.join("project")).unwrap()));
    let observation = Observation::install(source.clone(), context.clone());
    let (result, results) = mpsc::channel();
    let worker_finished = Arc::new(AtomicBool::new(false));
    let mut startup = StartupFence {
        gate: Some(gate),
        context: observation.context.clone(),
        host: host.clone(),
        results,
        result: None,
        worker: None,
        worker_finished: worker_finished.clone(),
        cleanup: None,
    };
    let starter_host = host.clone();
    let starter_source = source.clone();
    let control_gate = host.lock().unwrap().control_gate.clone();
    let mut wire = (path == StartupPath::WireReader).then(|| Rpc::connect(&paths.socket));
    startup.worker = Some(thread::spawn(move || {
        let started = if let Some(wire) = wire.as_mut() {
            wire.request(ClientRequest::ChatStart {
                session: starter_source,
                source: None,
                terminate_source: false,
                execution_environment: Default::default(),
            })
        } else {
            let _admitted = (path == StartupPath::SharedReader).then(|| control_gate.shared());
            super::super::chat::start_execution(&starter_host, 0, starter_source, context.unwrap())
        };
        worker_finished.store(true, Ordering::Release);
        let _ = result.send(started);
    }));

    let mut host_result = None;
    let mut actual_helper = None;
    let mut gate_observation = Ok(None);
    let mut shutdown_stimulated = false;
    let checked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        actual_helper = Some(
            match observation
                .events
                .recv_timeout(Duration::from_secs(8))
                .unwrap()
            {
                Event::Spawned(helper) => helper.unwrap(),
                Event::Reaped(_) => {
                    panic!("sole watcher reported a wait before the actual spawn observation")
                }
            },
        );
        let helper = actual_helper.as_ref().unwrap();
        eprintln!("Original helper spawned: process={:?}", helper.process);
        wait_for(|| {
            gate_observation = blocked_at_gate(helper, startup.gate.as_ref().unwrap());
            gate_observation
                .as_ref()
                .is_ok_and(|observed| observed.is_some())
        });
        assert!(helper.process.is_current() && !helper_exited(helper));
        let gate_wait = gate_observation.as_ref().unwrap().as_ref().unwrap();
        eprintln!(
            "Actual helper blocked on exact transcript-cache gate: process={:?}, syscall=SYS_flock, operation=LOCK_SH, fd={}, device={}, inode={}, path={path:?}",
            helper.process, gate_wait.fd, gate_wait.device, gate_wait.inode,
        );
        let context = startup.context.get().unwrap().clone();
        startup.observe_caller();
        assert!(startup.result.is_none(), "startup must still be blocked");
        assert_eq!(context.outcome(), LaunchOutcome::Uncertain);
        if path != StartupPath::ConfirmedShutdown {
            // Signal-style ordinary shutdown: the public Shutdown RPC itself
            // is an exclusive request and would wait behind this reader.
            host.lock().unwrap().request_shutdown();
            crate::daemon::wake();
        } else {
            // Plain Stop correctly asks for confirmation while this owned
            // start is pending. Confirm only this private fixture's actual
            // fresh inventory through the SAME predetermined User stream.
            let response = user.request(ClientRequest::Shutdown).unwrap();
            eprintln!("Fixture User plain shutdown response: {response:?}");
            assert!(matches!(
                response,
                ServerResponse::ShutdownOutcome(ShutdownOutcome::ConfirmationRequired {
                    current_count: 1,
                })
            ));
            let preflight = match user
                .request(ClientRequest::ShutdownV1 {
                    version: SHUTDOWN_VERSION,
                    operation: ShutdownOperation::Preflight,
                })
                .unwrap()
            {
                ServerResponse::ShutdownPreflight(preflight) => preflight,
                ServerResponse::ShutdownOutcome(outcome) => {
                    panic!("fixture User shutdown preflight returned {outcome:?}")
                }
                _ => panic!("fixture User shutdown preflight returned an unexpected response"),
            };
            assert_eq!(preflight.capability.proof, user.proof);
            assert_eq!(preflight.capability.live_terminals, 1);
            // The returned capability is passed unchanged, never fabricated,
            // printed, or replaced after a refusal.
            let confirmed = user
                .request(ClientRequest::ShutdownV1 {
                    version: SHUTDOWN_VERSION,
                    operation: ShutdownOperation::Confirm {
                        capability: preflight.capability,
                    },
                })
                .unwrap();
            eprintln!("Fixture User confirmed shutdown response: {confirmed:?}");
            assert!(matches!(
                confirmed,
                ServerResponse::ShutdownOutcome(ShutdownOutcome::Accepted {
                    live_terminals_before: 1,
                    termination_requested: true,
                })
            ));
        }
        shutdown_stimulated = true;
        // Much shorter than the transport's own 30-second startup timeout.
        // Observe the production cancellation/early-exit result before any
        // manual cleanup can close the original control socket.
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            startup.observe_caller();
            host_result = completed.try_recv().ok();
            // A prompt caller Err alone is insufficient: an exit caller that
            // cancels and then immediately seals without waiting for proof is
            // still wrong. Keep observing HOST through the held-gate window.
            if host_result.is_some() || Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        let same_startup_retained = {
            let state = host.lock().unwrap();
            state.native_actor_startups.len() == 1
                && state
                    .native_actor_startups
                    .get(&source.id)
                    .is_some_and(|pending| pending.matches_owner(&source, &context))
                && state.chats.is_empty()
        };
        let mut snapshot = WhileGated {
            caller_cancelled_by_shutdown: startup.caller_cancelled(),
            host_returned_before_proof: host_result.is_some(),
            same_startup_retained,
            cleanup_still_uncertain: context.outcome() == LaunchOutcome::Uncertain,
            helper_alive_and_blocked: helper.process.is_current()
                && !helper_exited(helper)
                && blocked_at_gate(helper, startup.gate.as_ref().unwrap())
                    .is_ok_and(|observed| observed.is_some()),
            helper_has_no_children: fs::read_to_string(format!(
                "/proc/{0}/task/{0}/children",
                helper.process.pid,
            ))
            .unwrap()
            .trim()
            .is_empty(),
            lease_held: HostLease::is_held(&paths).unwrap(),
            listener_present: paths.socket.exists(),
            fresh_user_can_inspect: false,
        };
        if snapshot.caller_cancelled_by_shutdown
            && !snapshot.host_returned_before_proof
            && snapshot.listener_present
            && snapshot.lease_held
        {
            let mut fresh = Rpc::connect(&paths.socket);
            snapshot.fresh_user_can_inspect = matches!(fresh.request(ClientRequest::List).unwrap(),
                ServerResponse::Listed { terminals } if terminals.is_empty());
        }
        snapshot
    }));

    let production_qualified = checked.as_ref().is_ok_and(WhileGated::qualified);
    if !production_qualified {
        if let Ok(snapshot) = &checked {
            eprintln!(
                "Observed BEFORE failure-only cleanup, while original gate held: {snapshot:?}"
            );
        }
        if !startup
            .context
            .get()
            .is_some_and(|context| context.startup_cancel_requested())
        {
            startup.begin_failure_cleanup().unwrap();
        }
    }
    // Even a failing baseline MUST cancel and observe the ORIGINAL caller's
    // Err while the helper is still blocked, before allowing it past preflight.
    startup.release_after_cancellation().unwrap();
    startup.finish_failure_cleanup().unwrap();
    let waited = if actual_helper.is_none() && startup.outcome() == LaunchOutcome::NoProvider {
        None
    } else {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            match observation
                .events
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap()
            {
                Event::Reaped(waited) => break Some(waited.unwrap()),
                Event::Spawned(helper) => {
                    assert!(actual_helper.is_none(), "duplicate actual helper spawn");
                    actual_helper = Some(helper.unwrap());
                    eprintln!(
                        "Original helper observed during failure cleanup: process={:?}",
                        actual_helper.as_ref().unwrap().process
                    );
                }
            }
        }
    };
    if let Some(helper) = &actual_helper {
        let waited = waited.expect("observed original helper requires its sole Child.wait");
        eprintln!(
            "Original sole Child.wait observed: process={:?}, status={waited}",
            helper.process
        );
        assert_eq!(
            waited.code(),
            Some(73),
            "actual sole Child.wait must prove helper teardown"
        );
        assert!(helper_exited(helper));
        assert!(
            match Process::read(helper.process.pid) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => true,
                Ok(current) => current != helper.process,
                Err(error) => panic!("could not observe original Child reaping: {error}"),
            },
            "kernel exit alone is not the original Child.wait"
        );
    } else {
        assert_eq!(startup.outcome(), LaunchOutcome::NoProvider);
        eprintln!(
            "Failure-only startup cleanup settled without spawning a helper; no Child.wait status claimed"
        );
    }
    if !shutdown_stimulated {
        assert!(!production_qualified);
        host.lock().unwrap().request_shutdown();
        crate::daemon::wake();
        eprintln!(
            "Failure-only fixture HOST shutdown requested after owned cleanup; production shutdown request was not completed or acknowledged"
        );
    }
    if host_result.is_none() {
        host_result = Some(completed.recv_timeout(Duration::from_secs(8)).unwrap());
    }
    running.join().unwrap();
    assert!(host_result.unwrap().is_ok());
    assert!(!paths.socket.exists());
    assert!(!HostLease::is_held(&paths).unwrap());
    if let Some(helper) = actual_helper {
        eprintln!(
            "Original cleanup settled: process={:?}, failure_only_cleanup={}, sole_Child_wait_exit=73, pidfd_exited=true, original_reaped=true, actual_host_returned=true, lease_released=true",
            helper.process, !production_qualified,
        );
    } else {
        eprintln!(
            "Failure-only fixture settled: no helper spawned, actual_host_returned=true, listener_removed=true, lease_released=true"
        );
    }
    // Setup panics retain their original meaning, but only AFTER the original
    // helper and actual HOST have been proved settled and the receipt emitted.
    let snapshot = match checked {
        Ok(snapshot) => snapshot,
        Err(panic) => std::panic::resume_unwind(panic),
    };
    assert!(
        snapshot.qualified(),
        "ordinary shutdown violated the pre-cleanup oracle: {snapshot:?}"
    );
    assert_eq!(startup.outcome(), LaunchOutcome::TeardownProved);
    assert!(
        host.lock().unwrap().native_actor_startups.is_empty(),
        "production shutdown must release the exact startup only after proof"
    );
}
