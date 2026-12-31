//! Daemon-local [`LocalHandle`] lifecycle, command queuing, and teardown methods.

use super::*;

/// Why a command sent to a chat whose provider ended is refused.
const PROCESS_ENDED: &str = "Provider process exited; explicitly recover the exact session";

impl LocalHandle {
    #[cfg(test)]
    pub(super) fn idle_frame_buffer_capacity(&self) -> usize {
        self.0.idle_frame_buffer_capacity.load(Ordering::Acquire)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn start(
        spec: ProcessSpec,
        adapter: Box<dyn Adapter>,
        initial: Step,
        store: Store,
        session_id: Option<String>,
        notify: impl Fn(Update) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        static WORKERS: std::sync::LazyLock<LocalWorkers> =
            std::sync::LazyLock::new(LocalWorkers::default);
        Self::start_inner(
            &WORKERS, spec, adapter, initial, store, session_id, None, notify,
        )
    }

    /// Retain an actual native holder after closing the fixture's local actor.
    /// Cleanup still requires the real holder protocol and receipt.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fixture_retained_native_holder(
        &self,
        holder: super::super::native_holder::Holder,
        reason: String,
    ) {
        assert!(self.is_completed(), "fixture requires a closed actor");
        assert!(self.0.worker.lock().unwrap().thread.is_none());
        let mut retained = self.0.retained_native.lock().unwrap();
        assert!(retained.is_none());
        *retained = Some(holder);
        *self.0.failure.lock().unwrap() = Some(reason);
        self.0.provider_stopped.store(false, Ordering::Release);
        self.0.completed.store(false, Ordering::Release);
    }

    pub(crate) fn start_owned(
        workers: &LocalWorkers,
        spec: ProcessSpec,
        adapter: Box<dyn Adapter>,
        initial: Step,
        store: Store,
        source: super::super::Session,
        recovery_environment: BTreeMap<String, String>,
        upgrade_queue_budget: Option<UpgradeRestoreQueueBudget>,
        notify: impl Fn(Update) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        let id = source.launch.session_id.clone();
        Self::start_inner(
            workers,
            spec,
            adapter,
            initial,
            store,
            id,
            Some(NativeOwnership::New(
                Box::new(source),
                recovery_environment,
                upgrade_queue_budget,
            )),
            notify,
        )
    }

    pub(crate) fn start_adopted(
        workers: &LocalWorkers,
        mut spec: ProcessSpec,
        adapter: Box<dyn Adapter>,
        initial: Step,
        store: Store,
        recovery: super::super::native_holder::Recovery,
        holder: super::super::native_holder::Holder,
        notify: impl Fn(Update) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        let server = recovery
            .server_process
            .ok_or("Missing retained app-server process identity")?;
        spec.environment = recovery.execution_environment.0;
        Self::start_inner(
            workers,
            spec,
            adapter,
            initial,
            store,
            recovery.confirmed_thread,
            Some(NativeOwnership::Adopted(Box::new(holder), server)),
            notify,
        )
    }

    pub(super) fn start_inner(
        workers: &LocalWorkers,
        spec: ProcessSpec,
        adapter: Box<dyn Adapter>,
        initial: Step,
        store: Store,
        session_id: Option<String>,
        ownership: Option<NativeOwnership>,
        notify: impl Fn(Update) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        Self::start_with_scope(
            Some(workers),
            spec,
            adapter,
            initial,
            store,
            session_id,
            ownership,
            None,
            None,
            Default::default(),
            move |update, _| notify(update),
        )
    }

    /// The helper captures its immutable physical account before spawning.
    /// `notify` also receives the conversation the provider had confirmed
    /// when it published each update. A frame's confirmation is installed
    /// before the outcomes it settles are published. With what happened to a
    /// run it receives the turn that was in, by [`Snapshot::turn_generation`].
    pub(super) fn start_retained(
        mut spec: ProcessSpec,
        adapter: Box<dyn Adapter>,
        initial: Step,
        mut store: Store,
        source: super::super::Session,
        notify: impl Fn(Update, Option<String>, Option<u64>) + Send + Sync + 'static,
        observer: RetainedObserver,
    ) -> Result<Self, String> {
        let scope = resolve_retained_launch_scope(source.launch.provider, &spec)?;
        if source.launch.provider == crate::agent::Provider::Claude {
            use super::super::protocol::claude;
            claude::apply_subagent_cache(&mut spec, &source.launch.recipe, |name| {
                std::env::var_os(name)
            });
            claude::apply_spawn_attribution(&mut spec, store.retained_directory()?);
        }
        let confirmed_session = Arc::new(Mutex::new(None));
        let followed = confirmed_session.clone();
        Self::start_with_scope(
            None,
            spec,
            adapter,
            initial,
            store,
            source.launch.session_id,
            None,
            scope,
            Some(observer),
            confirmed_session,
            move |update, turn| {
                let confirmed = followed.lock().unwrap_or_else(|p| p.into_inner()).clone();
                notify(update, confirmed, turn)
            },
        )
    }

    pub(super) fn start_with_scope(
        workers: Option<&LocalWorkers>,
        mut spec: ProcessSpec,
        adapter: Box<dyn Adapter>,
        initial: Step,
        mut store: Store,
        session_id: Option<String>,
        ownership: Option<NativeOwnership>,
        launch_account_scope: Option<crate::account::scope::LaunchAccountScope>,
        retained_observer: Option<RetainedObserver>,
        confirmed_session: Arc<Mutex<Option<String>>>,
        notify: impl Fn(Update, Option<u64>) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        spec.withhold_environment();
        if matches!(spec.transport, TransportSpec::JsonLines) {
            super::super::protocol::claude::hide_settings(&mut spec, || {
                store.retained_directory().map(Into::into)
            })?;
        }
        // Compare the reconstructible launch context, before the daemon adds
        // its transient capability and matched CLI path. Never persist those
        // additions or weaken comparisons of the user's selected environment.
        let (recovery_environment, upgrade_queue_budget) = match &ownership {
            Some(NativeOwnership::New(_, environment, budget)) => {
                (environment.clone(), budget.clone())
            }
            _ => (spec.environment.clone(), None),
        };
        if !matches!(spec.transport, TransportSpec::History)
            && !matches!(&ownership, Some(NativeOwnership::Adopted(..)))
            && let Some(context) = &spec.execution
        {
            context.verify_directory(&spec.working_directory)?;
        }
        // Admit cleanup before a holder or a child can be spawned. A helper
        // with its own retained observer owns its worker until process exit.
        let reads_only = matches!(spec.transport, TransportSpec::History);
        let ready = workers
            .map(|workers| workers.reserve(reads_only))
            .transpose()?;
        let mut owned_socket = None;
        if let TransportSpec::OwnedUnixWebSocket { socket } = &spec.transport {
            use std::os::unix::fs::DirBuilderExt;
            let directory = socket
                .parent()
                .ok_or("Provider socket needs a parent directory")?;
            // The allocation root under the daemon's runtime directory exists
            // only once a listener has been allocated there. Only the
            // conversation's own directory below it must be new or private.
            if let Some(root) = directory.parent() {
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(root)
                    .map_err(|error| {
                        format!(
                            "Cannot create provider socket directory {}: {error}",
                            root.display()
                        )
                    })?;
            }
            let created = std::fs::DirBuilder::new().mode(0o700).create(directory);
            if let Err(error) = created {
                use std::os::unix::fs::MetadataExt;
                let safe_existing = error.kind() == std::io::ErrorKind::AlreadyExists
                    && std::fs::symlink_metadata(directory).is_ok_and(|metadata| {
                        metadata.is_dir()
                            && metadata.uid() == unsafe { libc::geteuid() }
                            && metadata.mode() & 0o777 == 0o700
                    });
                if !safe_existing {
                    return Err(format!(
                        "Cannot create private provider socket directory: {error}"
                    ));
                }
            }
            if ownership.is_none() {
                owned_socket = Some(OwnedSocket(socket.clone()));
            }
        }
        let captured_scope = if let Some(scope) = &launch_account_scope {
            Ok(scope.clone())
        } else {
            let provider = match &ownership {
                Some(NativeOwnership::New(source, ..))
                    if matches!(
                        spec.transport,
                        TransportSpec::JsonLines | TransportSpec::OwnedUnixWebSocket { .. }
                    ) && (source.launch.provider.is_acp()
                        || (source.owns_codex_listener()
                            && matches!(
                                spec.transport,
                                TransportSpec::OwnedUnixWebSocket { .. }
                            ))
                        || source
                            .launch
                            .recipe
                            .environment
                            .get(crate::account::routing::AUTOMATIC_MARKER)
                            .map(String::as_str)
                            == Some("1")) =>
                {
                    Some(source.launch.provider)
                }
                _ => None,
            };
            provider
                .ok_or_else(|| "This local actor has no retained account scope".to_owned())
                .and_then(|provider| {
                    crate::account::scope::LaunchAccountScope::resolve(
                        provider,
                        &spec.working_directory,
                        &spec.arguments,
                        |name| spec.environment.get(name).map(std::ffi::OsString::from),
                    )
                })
        };
        let expected_native_peer = match &ownership {
            Some(NativeOwnership::Adopted(_, server)) => Some(server.clone()),
            _ => None,
        };
        let adopted_native = expected_native_peer.is_some();
        let native_installed = Arc::new(AtomicBool::new(false));
        #[cfg(target_os = "linux")]
        let native_exit_pending = Arc::new(AtomicBool::new(false));
        let provider_process = Arc::new(Mutex::new(None));
        let startup_lock_wait = Arc::new(AtomicU64::new(0));
        let startup_budget = StartupBudget::current();
        #[cfg(any(test, feature = "test-support"))]
        let idle_frame_buffer_capacity = Arc::new(AtomicUsize::new(usize::MAX));
        let native_holder = match ownership {
            Some(NativeOwnership::New(source, _, _))
                if matches!(spec.transport, TransportSpec::OwnedUnixWebSocket { .. }) =>
            {
                Some(super::super::native_holder::spawn(
                    spec.clone(),
                    *source,
                    adapter.project_limits(),
                )?)
            }
            Some(NativeOwnership::Adopted(holder, _)) => Some(*holder),
            _ => None,
        };
        // An adopted holder also attaches by WebSocket and owns its server.
        let shared_websocket = matches!(spec.transport, TransportSpec::UnixWebSocket { .. })
            && native_holder.is_none();
        let (wake, reader) = UnixStream::pair().map_err(|e| e.to_string())?;
        nonblocking(&wake)?;
        nonblocking(&reader)?;
        // Optional: without it a stopped command is reported at the next wake.
        let scope_wake = wake.try_clone().ok();
        let login_probe = captured_scope
            .as_ref()
            .ok()
            .filter(|scope| scope.provider == crate::agent::Provider::Antigravity)
            .and_then(|scope| login_probe::Probe::new(&spec, scope, &wake).ok());
        // Only Claude's conversations are copied by a process of their own.
        let branching = (crate::agent::Provider::from_program(&spec.program)
            == Some(crate::agent::Provider::Claude))
        .then(|| branching::Branching::new(&spec, &wake).ok())
        .flatten();
        let (commands, incoming) = crossbeam_channel::bounded(64);
        let state = Arc::new(Mutex::new(Snapshot {
            session_id,
            ..Snapshot::default()
        }));
        let visible = Arc::new(AtomicBool::new(false));
        let observe_next = Arc::new(AtomicBool::new(true));
        let record_observer = spec
            .followed
            .then(|| Arc::new(super::RecordObserver::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let completed = Arc::new(AtomicBool::new(false));
        let exited_recovery_queue = Arc::new(Mutex::new(None));
        let stopped_continuity = Arc::new(Mutex::new(
            super::super::protocol::StoppedContinuity::default(),
        ));
        let stopped_mode_settled = Arc::new(AtomicBool::new(false));
        let mode_refused = Arc::new(AtomicBool::new(false));
        let mode_tells_all = Arc::new(AtomicBool::new(false));
        let unanswered_mode = Arc::new(Mutex::new(None));
        let may_begin = Arc::new(AtomicBool::new(false));
        let server_gone = Arc::new(AtomicBool::new(false));
        let draining = Arc::new(AtomicBool::new(false));
        let failure = Arc::new(Mutex::new(None));
        let provider_policy = Arc::new(Mutex::new(ProviderPolicy::of(adapter.as_ref(), &spec)));
        let cache = store.shared();
        let mut receipt_retries = ReceiptRetries::default();
        receipt_retries.defer(std::mem::take(&mut store.startup_receipt_retries));
        let store = Arc::new(Mutex::new(store));
        let agent_addresses = AgentAddresses::default();
        let prompt_cache = PromptCache::default();
        let compaction_pending = Arc::new(AtomicBool::new(false));
        let limit_held_queue = Arc::new(AtomicBool::new(false));
        let courier_steering = Arc::new(CourierSteering::default());
        let compaction_receipts = Arc::new(Mutex::new(CompactionReceipts::default()));
        let preserve_native = Arc::new(AtomicBool::new(false));
        let release_native = Arc::new(AtomicBool::new(false));
        let retain_cleanup_receipt = Arc::new(AtomicBool::new(false));
        let provider_parked = Arc::new(AtomicBool::new(false));
        let provider_stopped = Arc::new(AtomicBool::new(false));
        let detached_work = Arc::new(DetachedDecision::default());
        let close_cause = Arc::new(Mutex::new(None));
        let codex_parked_launch = captured_scope
            .as_ref()
            .ok()
            .filter(|scope| {
                cfg!(target_os = "linux")
                    && scope.provider == crate::agent::Provider::Codex
                    && native_holder.is_some()
            })
            .map(|scope| {
                super::super::native_holder::CodexParkedLaunch::capture(
                    scope,
                    &recovery_environment,
                )
            });
        #[cfg(target_os = "macos")]
        let completed_descendants = Arc::new(Mutex::new(None));
        let detached_native = Arc::new(Mutex::new(None));
        let retained_native = Arc::new(Mutex::new(None));
        let turns = state.clone();
        let notify: Arc<dyn Fn(Update) + Send + Sync> = Arc::new(move |update| {
            // Nothing is published while the state is locked.
            let turn = matches!(update, Update::Execution { .. }).then(|| {
                turns
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .turn_generation
            });
            notify(update, turn);
        });
        let actor = Box::new(LocalActor {
            commands,
            wake: Mutex::new(wake),
            state: state.clone(),
            confirmed_session: confirmed_session.clone(),
            antigravity_transcript_home: adapter.provider_metadata().antigravity_transcript_home(),
            agent_addresses: agent_addresses.clone(),
            prompt_cache: prompt_cache.clone(),
            compaction_pending: compaction_pending.clone(),
            limit_held_queue: limit_held_queue.clone(),
            courier_steering: courier_steering.clone(),
            courier_names: Arc::default(),
            compaction_receipts: compaction_receipts.clone(),
            visible: visible.clone(),
            observe_next: observe_next.clone(),
            record_observer: record_observer.clone(),
            stop: stop.clone(),
            completed: completed.clone(),
            exited_recovery_queue: exited_recovery_queue.clone(),
            stopped_continuity: stopped_continuity.clone(),
            stopped_mode_settled: stopped_mode_settled.clone(),
            mode_refused: mode_refused.clone(),
            mode_tells_all: mode_tells_all.clone(),
            unanswered_mode: unanswered_mode.clone(),
            may_begin: may_begin.clone(),
            server_gone: server_gone.clone(),
            draining: draining.clone(),
            failure: failure.clone(),
            worker: Mutex::default(),
            store: store.clone(),
            cache,
            notify: notify.clone(),
            execution_environment: crate::terminal_ipc::ChatExecutionEnvironment(
                spec.environment.clone(),
            ),
            recovery_environment,
            preserve_native: preserve_native.clone(),
            release_native: release_native.clone(),
            retain_cleanup_receipt: retain_cleanup_receipt.clone(),
            provider_parked: provider_parked.clone(),
            provider_stopped: provider_stopped.clone(),
            detached_work: detached_work.clone(),
            close_cause: close_cause.clone(),
            #[cfg(target_os = "macos")]
            completed_descendants: completed_descendants.clone(),
            #[cfg(target_os = "macos")]
            update_release: Mutex::new(None),
            detached_native: detached_native.clone(),
            retained_native: retained_native.clone(),
            native_installed: native_installed.clone(),
            #[cfg(target_os = "linux")]
            native_exit_pending: native_exit_pending.clone(),
            #[cfg(target_os = "linux")]
            holder_releases: Default::default(),
            history_only: matches!(spec.transport, TransportSpec::History),
            provider_process: provider_process.clone(),
            provider_policy: provider_policy.clone(),
            startup_lock_wait: startup_lock_wait.clone(),
            launch_account_scope: captured_scope,
            #[cfg(any(test, feature = "test-support"))]
            idle_frame_buffer_capacity: idle_frame_buffer_capacity.clone(),
        });
        let ending = ready.clone().map(joins::Body);
        let inner = Arc::new(Inner {
            actor: Some(actor),
            ready,
        });
        let launch_context = spec.execution.clone();
        let listed_commands = super::listed_commands::ListedCommands::of(adapter.provider(), &spec);
        let scoped_antigravity = crate::agent::Provider::from_program(&spec.program)
            == Some(crate::agent::Provider::Antigravity)
            && crate::agent::antigravity::selected_home(&spec.arguments)
                .is_ok_and(|home| home.is_some());
        let (begin, ready_to_begin) = crossbeam_channel::bounded(1);
        let (started, startup) = crossbeam_channel::bounded(1);
        let worker = thread::Builder::new()
            .name("cagents-chat".into())
            .spawn(move || {
                // First local, so this also signals after the actor unwinds.
                let body = ending;
                let _owned_socket = owned_socket;
                let mut actor = Actor {
                    mode_refused,
                    mode_tells_all,
                    restart: None,
                    launch_context: spec.execution.clone(),
                    launch_account_scope,
                    codex_parked_launch,
                    codex_parked_proof: None,
                    working_directory: spec.working_directory.clone(),
                    child: None,
                    native_holder,
                    startup_lock_wait,
                    upgrade_queue_budget,
                    reconnect_only_reported: false,
                    command_stops: 0,
                    expected_native_peer,
                    native_peer: None,
                    preserve_native: preserve_native.clone(),
                    native_installed: native_installed.clone(),
                    adapter,
                    provider_policy,
                    state,
                    confirmed_session,
                    agent_addresses,
                    prompt_cache,
                    compaction_pending,
                    limit_held_queue,
                    carried_limit_queue: false,
                    courier_steering,
                    compaction_receipts,
                    tracked_compaction: None,
                    pending_scheduled_turn: false,
                    messages: spec.messages.clone(),
                    receipt_retries,
                    store,
                    visible,
                    adapter_visible: false,
                    observe_next,
                    record_observer,
                    stop,
                    release_native: release_native.clone(),
                    detached_work: detached_work.clone(),
                    close_cause,
                    stops: Default::default(),
                    retain_cleanup_receipt: retain_cleanup_receipt.clone(),
                    provider_parked,
                    incoming,
                    wake: reader,
                    notify,
                    retained_observer,
                    resident_dirty: false,
                    followed_generation: spec.followed.then_some(0),
                    output: Vec::new(),
                    scanned: 0,
                    pending: VecDeque::new(),
                    first_model_reply: None,
                    prompt_replies: VecDeque::new(),
                    task_stops: Vec::new(),
                    courier_reply: None,
                    output_read: false,
                    stdout_reserve: None,
                    offset: 0,
                    queued: 0,
                    stderr: VecDeque::new(),
                    indices: BTreeMap::new(),
                    retired: Retired::default(),
                    retained: 0,
                    history_error: None,
                    login_recovery: None,
                    change_files: Default::default(),
                    request_ids: request_ids::RequestIds::new(),
                    login_probe,
                    branching,
                    branch_asked: None,
                    dirty: false,
                    activity: ActivityState::Idle,
                    background: None,
                    ready: false,
                    prompt_available: false,
                    courier_available: false,
                    courier_steers: false,
                    attention: TurnAttention::default(),
                    turn_work: TurnWork::default(),
                    execution: execution::Tracker::default(),
                    attention_baselined: false,
                    waiting_fingerprint: None,
                    published_schedule: Default::default(),
                    published_commands: Vec::new(),
                    published_left: None,
                    published_fork: None,
                    published_error: None,
                    listed_commands,
                    last_present: Instant::now(),
                    reads_on: false,
                    first_frame: false,
                    stdout_noise: spec.stdout_noise,
                    started: Instant::now(),
                    startup: startup_budget,
                    write_started: None,
                    #[cfg(any(test, feature = "test-support"))]
                    idle_frame_buffer_capacity,
                };
                let result = {
                    let _recovered = crate::instance::recovered_panic_scope();
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        ready_to_begin
                            .recv()
                            .map_err(|_| "Provider startup was cancelled".to_string())?;
                        if actor.stop.load(Ordering::Acquire) {
                            let _ = started.send(Err("Provider startup was cancelled".to_string()));
                            return Ok(());
                        }
                        // A restart in a new permission mode spawns again.
                        let respawn_wake = scope_wake.as_ref().and_then(|wake| wake.try_clone().ok());
                        let child = if actor.native_holder.is_some() {
                            Ok(None)
                        } else {
                            actor
                                .adapter
                                .place_private_files(&mut spec.arguments)
                                .and_then(|()| {
                                    spawn_provider(
                                        &spec,
                                        &actor.stop,
                                        scope_wake,
                                        actor.adapter.needs_private_temp(),
                                    )
                                })
                        };
                        let child = child.and_then(|child| {
                            if let Some(child) = &child {
                                let process = crate::daemon::holder_registry::Process::read(
                                    child.child.id() as i32,
                                )
                                .map_err(|error| error.to_string())?;
                                actor.request_ids.follow(&process);
                                *provider_process.lock().unwrap_or_else(|p| p.into_inner()) =
                                    Some(process);
                            }
                            Ok(child)
                        });
                        let _ = started.send(child.as_ref().map(|_| ()).map_err(Clone::clone));
                        actor.child = child?;
                        match spec.transport {
                            TransportSpec::History => {
                                #[cfg(any(test, feature = "test-support"))]
                                await_history_release(&spec.working_directory);
                                actor.run_history(initial)
                            }
                            TransportSpec::JsonLines => {
                                let mut spec = spec.clone();
                                let mut initial = initial;
                                loop {
                                    actor.run(initial)?;
                                    let Some(restart) = actor.restart.take() else {
                                        break Ok(());
                                    };
                                    initial = actor.restart_provider(
                                        &mut spec,
                                        restart,
                                        respawn_wake
                                            .as_ref()
                                            .and_then(|wake| wake.try_clone().ok()),
                                        &provider_process,
                                    )?;
                                }
                            }
                            TransportSpec::UnixWebSocket {
                                socket,
                                device,
                                inode,
                            } => actor.run_websocket(initial, &socket, device, inode),
                            TransportSpec::OwnedUnixWebSocket { socket } => {
                                actor.run_launched_websocket(initial, &socket)
                            }
                        }
                    }))
                }
                .unwrap_or_else(|_| {
                    Err("cagents lost track of this chat's agent, which may still be working. Check what it did before you continue.".into())
                });
                // The actor has stopped answering commands, yet teardown below can
                // take seconds. Reject commands now so a caller is told the provider
                // exited instead of waiting out an acknowledgement nobody will send.
                let cancelled = actor.stop.load(Ordering::Acquire);
                let worked = {
                    let mut state = actor.state.lock().unwrap_or_else(|p| p.into_inner());
                    let worked = !state.has_finished();
                    state.worked_at_exit = Some(worked);
                    worked
                };
                draining.store(true, Ordering::Release);
                // Those it never took up certainly did nothing, so they are
                // refused too: their senders may give them again.
                actor.refuse_queued(if cancelled {
                    "Chat is closing"
                } else {
                    PROCESS_ENDED
                });
                let held = actor.native_holder.as_ref().filter(|_| !cancelled);
                let memory = held.is_some_and(Holder::memory_exit);
                let exit = held.and_then(Holder::provider_exit);
                let held_status = exit.as_ref().and_then(|exit| exit.status);
                // A lost connection alone proves nothing about the server: a slow
                // or handed over one keeps its holder. Only the end of the
                // confirmed server itself does, never that of its launcher.
                let server_ended =
                    (memory || exit.is_some()) && held.is_some_and(Holder::server_ended);
                // What a server does after its connection was lost isn't
                // known here, such as giving itself a goal in its turn.
                may_begin.store(
                    actor.adapter.may_begin_by_itself() || (worked && !server_ended),
                    Ordering::Release,
                );
                let unexpected_loss = !cancelled && (result.is_err() || memory);
                let result = match exit {
                    // One that ended in order with nothing left to do.
                    Some(exit)
                        if result.is_ok()
                            && exit.status.is_none_or(|status| status.success()) =>
                    {
                        result
                    }
                    Some(exit) => {
                        actor.stderr = exit.stderr.into();
                        Err(native_exit_report(
                            exit.status,
                            result.as_ref().err().map(String::as_str),
                        ))
                    }
                    None => result,
                };
                let result = if memory {
                    let detail = result
                        .as_ref()
                        .err()
                        .map_or("The Codex app-server exited.", String::as_str);
                    Err(memory_exit_report(
                        crate::daemon::process_scope::Killer::Oomd,
                        false,
                        detail,
                    ))
                } else {
                    result
                };
                // Only a run that ended in order left its output consistent,
                // and only a courier still waiting needs what followed it.
                // Anything else lets go of the pipe, so a provider that keeps
                // writing as it closes is not held up by an unread reader.
                let read_late_output =
                    result.is_ok() && actor.courier_reply.is_some() && !actor.output_read;
                if !read_late_output {
                    actor.stdout_reserve = None;
                }
                let preserve_holder = actor
                    .native_holder
                    .as_ref()
                    .is_some_and(|holder| holder.is_durable())
                    && ((preserve_native.load(Ordering::Acquire)
                        || (unexpected_loss && native_installed.load(Ordering::Acquire)))
                        && !release_native.load(Ordering::Acquire)
                        || (adopted_native && !native_installed.load(Ordering::Acquire)));
                let abandoned_holder = preserve_holder
                    && unexpected_loss
                    && native_installed.load(Ordering::Acquire)
                    && !preserve_native.load(Ordering::Acquire)
                    && actor.native_holder.as_mut().is_some_and(|holder| {
                        #[cfg(target_os = "linux")]
                        if matches!(holder.retire_after_transport_loss(), Ok(NativeExit::Exited)) {
                            server_gone.store(true, Ordering::Release);
                            return true;
                        }
                        // Everything the server sent has been read by now. A
                        // holder that can't be released is kept, as for a
                        // connection that was only lost.
                        server_ended
                            && match detached_work
                                .release_ended(holder, retain_cleanup_receipt.load(Ordering::Acquire))
                            {
                                Ok(()) => {
                                    server_gone.store(true, Ordering::Release);
                                    true
                                }
                                Err(error) => {
                                    tracing::warn!(%error, "could not release the holder of a server that ended");
                                    false
                                }
                            }
                    });
                let preserve_holder = preserve_holder && !abandoned_holder;
                if let Err(error) = result {
                    // A lost local actor does not prove that the retained
                    // provider turn failed. Recovery must obtain its outcome.
                    let attention = (!actor.attention.settled && !preserve_holder).then(|| {
                        crate::notifications::Evidence {
                            key: actor.attention.key.clone(),
                            kind: crate::notifications::Kind::Interrupted,
                        }
                    });
                    let stderr = String::from_utf8_lossy(actor.stderr.make_contiguous());
                    let unsupported = scoped_antigravity
                        && (crate::agent::antigravity::rejects_home_option(&stderr)
                            || crate::agent::antigravity::rejects_home_option(&error));
                    let muse_wrapper =
                        if actor.adapter.provider() == Some(crate::agent::Provider::Muse) {
                            crate::agent::muse::wrapper_diagnostic(&stderr)
                                .or_else(|| crate::agent::muse::wrapper_diagnostic(&error))
                        } else {
                            None
                        };
                    let error = if unsupported {
                        crate::agent::antigravity::ACCOUNT_HOME_UNSUPPORTED.to_owned()
                    } else if let Some(diagnostic) = muse_wrapper {
                        diagnostic.to_owned()
                    } else {
                        error
                    };
                    *failure.lock().unwrap_or_else(|p| p.into_inner()) = Some(error.clone());
                    let message = if unsupported {
                        error
                    } else {
                        with_printed_errors(error, actor.stderr.make_contiguous())
                    };
                    actor.apply(Event::Error {
                        message,
                        fatal: true,
                    });
                    // Publish the bounded diagnosis before attention samples
                    // it, while keeping retained native outcomes unconfirmed.
                    if let Some(evidence) = attention {
                        actor.publish_current_attention(evidence);
                    }
                }
                let had_native_holder = actor.native_holder.is_some();
                let had_provider = actor.child.is_some() || had_native_holder;
                let mut direct_closed = true;
                let exit = actor.child.as_mut().and_then(|child| {
                    let exit = child.observed_exit_status().ok().flatten();
                    #[cfg(target_os = "linux")]
                    {
                        child.stop_detached = detached_work.get() == Some(DetachedWork::Stop);
                    }
                    #[cfg(target_os = "macos")]
                    {
                        if let Some(disposition) = detached_work.get() {
                            child.stop_detached = disposition == DetachedWork::Stop;
                        }
                    }
                    let result = child.terminate();
                    #[cfg(target_os = "macos")]
                    if child.terminated
                        && let Some(mut tracker) = child.descendants.take()
                    {
                        if result.is_err() {
                            tracker.mark_incomplete();
                        }
                        *completed_descendants
                            .lock()
                            .unwrap_or_else(|p| p.into_inner()) = Some(tracker);
                    }
                    if child.force_stopped == Some(true) {
                        detached_work.force_stopped();
                    }
                    if let Err(error) = result {
                        direct_closed = false;
                        *failure.lock().unwrap_or_else(|p| p.into_inner()) =
                            Some(format!("Provider cleanup is unconfirmed: {error}"));
                    }
                    exit
                });
                let native_closed = if let Some(mut holder) = actor.native_holder.take() {
                    if abandoned_holder {
                        true
                    } else if preserve_holder {
                        *detached_native.lock().unwrap_or_else(|p| p.into_inner()) =
                            Some(holder.preserve());
                        true
                    } else if let Err(error) = detached_work.close_holder(
                        &mut holder,
                        retain_cleanup_receipt.load(Ordering::Acquire),
                        actor.codex_parked_proof.as_ref(),
                    ) {
                        *failure.lock().unwrap_or_else(|p| p.into_inner()) = Some(error);
                        *retained_native.lock().unwrap_or_else(|p| p.into_inner()) = Some(holder);
                        false
                    } else {
                        if unexpected_loss {
                            server_gone.store(true, Ordering::Release);
                        }
                        true
                    }
                } else {
                    true
                };
                let closed = had_provider
                    && direct_closed
                    && native_closed
                    && !preserve_holder
                    && !shared_websocket;
                let parked = direct_closed
                    && native_closed
                    && actor.provider_parked.load(Ordering::Acquire);
                // A provider cagents closed may have started the courier's
                // message just before it went: what it wrote last says, and
                // applying it answers the courier as any frame would. Applied
                // before the exit's cleanup, which then covers it too.
                if read_late_output && closed {
                    actor.read_remaining_output();
                }
                actor.stdout_reserve = None;
                #[cfg(target_os = "linux")]
                let deferred_native_exit = (preserve_holder || !native_closed)
                    && !actor.stop.load(Ordering::Acquire)
                    && !preserve_native.load(Ordering::Acquire);
                #[cfg(target_os = "linux")]
                native_exit_pending.store(deferred_native_exit, Ordering::Release);
                actor.settle_compaction(if shared_websocket || preserve_holder || !direct_closed || !native_closed {
                    crate::agent_execution::CompactionOutcome::Unconfirmed(
                        "The connection to the original provider closed before compaction was confirmed".into(),
                    )
                } else {
                    crate::agent_execution::CompactionOutcome::Failed(
                        "The provider exited before confirming compaction".into(),
                    )
                });
                if !preserve_holder {
                    // A shared server can keep working after this socket closes.
                    // Keep its last reported transcript and file-edit statuses.
                    if !shared_websocket
                        && let Err(error) = actor
                            .store
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .stop_running_steps()
                    {
                        tracing::warn!(%error, "steps left running could not be marked stopped");
                    }
                    let mut state = actor.state.lock().unwrap_or_else(|p| p.into_inner());
                    // A timed park keeps the issued descriptor that identifies
                    // the pane's conversation when it attaches to the stopped actor.
                    if had_native_holder && native_closed && !parked {
                        state.native_continuity = super::super::NativeContinuity::ReconnectOnly;
                    }
                    stop_snapshot_subagents(&mut state);
                    if !shared_websocket {
                        stop_snapshot_steps(&mut state);
                    }
                }
                // Publish the adapter's exact final input before any exit
                // notification lets a reader fetch it. A detached or
                // unproved process might still consume its own queue.
                if had_provider && direct_closed && native_closed && !preserve_holder {
                    actor.recover_exited_queue(&exited_recovery_queue);
                    let continuity = actor.adapter.stopped_continuity();
                    if matches!(continuity, super::super::protocol::StoppedContinuity::Claude(_)) {
                        *stopped_continuity.lock().unwrap_or_else(|p| p.into_inner()) = continuity;
                    }
                }
                if let Some(reply) = actor.courier_reply.take() {
                    let outcome = actor.adapter.take_courier_steer().unwrap_or_else(|| {
                        Err(
                            if closed
                                && actor.output_read
                                && actor.adapter.courier_steer_unrun_at_close()
                            {
                                // The provider is gone and said everything
                                // it did: it never started the message.
                                Rejection::Refused(
                                    "The provider closed before it started the message".into(),
                                )
                            } else {
                                // The steer was written, so the provider may
                                // have taken it: a message reaches a
                                // conversation at most once.
                                Rejection::Unacknowledged(
                                    "The provider closed before it said whether it took the message"
                                        .into(),
                                )
                            },
                        )
                    });
                    let _ = reply.send(outcome);
                }
                // A provider can exit before the normal retry deadline.
                actor.finish_receipt_retries();
                if parked {
                    actor.state.lock().unwrap_or_else(|p| p.into_inner()).provider_parked = true;
                }
                if had_provider && direct_closed && native_closed && !preserve_holder {
                    for event in actor.adapter.settle_mode_at_exit() {
                        actor.apply(event);
                    }
                }
                if closed
                    && let Some(notice) = actor.adapter.unkept_change_at_exit()
                    && let Err(error) = actor.record_note(notice)
                {
                    tracing::warn!(%error, "a settings change lost at exit could not be noted");
                }
                if let Err(error) = actor
                    .store
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .stop_gathering()
                {
                    tracing::warn!(%error, "the end of the transcript could not be written");
                }
                actor.apply(Event::Exited {
                    code: exit.and_then(|status| status.code()),
                });
                let usage = actor
                    .state
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .usage
                    .clone();
                let without_usage = actor.adapter.execution_without_usage_at_exit();
                let last_error =
                    super::execution::last_error_line(actor.stderr.make_contiguous());
                if closed {
                    provider_stopped.store(true, Ordering::Release);
                }
                for (run, update) in actor.execution.ended(
                    cancelled,
                    // A server a holder keeps is no child of this process.
                    exit.or(held_status),
                    last_error.as_deref(),
                    usage,
                    without_usage,
                ) {
                    (actor.notify)(Update::Execution { run, update });
                }
                actor.publish_activity();
                let continuity = actor.adapter.stopped_continuity();
                if matches!(
                    continuity,
                    super::super::protocol::StoppedContinuity::Antigravity(_)
                        | super::super::protocol::StoppedContinuity::Codex { .. }
                ) {
                    *stopped_continuity.lock().unwrap_or_else(|p| p.into_inner()) = continuity;
                }
                stopped_mode_settled
                    .store(actor.adapter.permission_mode_settled(), Ordering::Release);
                *unanswered_mode.lock().unwrap_or_else(|p| p.into_inner()) =
                    actor.adapter.unanswered_permission_mode();
                completed.store(native_closed && direct_closed, Ordering::Release);
                // A holder that remains can still prove its provider's end.
                if native_closed
                    && !direct_closed
                    && let Some(body) = &body
                {
                    body.unconfirmed();
                }
                if native_closed && direct_closed {
                    // Completion can leave a detached daemon with no other
                    // event. Publish once after the ownership flag, even when
                    // its hidden observation was already consumed. Reuse the
                    // existing helper-compatible metadata notification.
                    actor.observe_next.store(true, Ordering::Release);
                }
                actor.observe_update();
                if actor.visible.load(Ordering::Acquire) {
                    (actor.notify)(Update::Presentation);
                }
                #[cfg(target_os = "linux")]
                if deferred_native_exit {
                    crate::daemon::wake();
                }
            })
            .map_err(|error| {
                // Spawn dropped the closure and its holder. No worker will
                // be installed, separately from a failed explicit close.
                if let Some(ready) = &inner.ready {
                    ready.settled(true);
                }
                error.to_string()
            })?;
        inner
            .worker
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .thread = Some(worker);
        let handle = Self(inner);
        if !adopted_native && let Some(context) = &launch_context {
            context.claim_owner(Arc::new(handle.clone()));
        }
        // No child can exist before its exact actor cleanup capability and
        // join handle are installed. Close joins this worker even if startup
        // races cancellation, so an expired wait cannot permit a late spawn.
        let _ = begin.send(());
        match startup.recv_timeout(IO_TIMEOUT) {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                use super::super::protocol::LaunchCleanup;
                if handle.cleanup().is_ok() || launch_context.is_some() {
                    return Err(error);
                }
                // Interactive launches have no execution journal. Preserve
                // their exact actor for host publication if cleanup is unknown.
            }
            Err(error) if launch_context.is_some() => {
                return Err(format!(
                    "Provider startup did not finish: {error}; its exact cleanup owner is retained"
                ));
            }
            Err(_) => {} // The host publishes the still-owned interactive actor.
        }
        Ok(handle)
    }
    pub(super) fn pinned_launch_directory(
        &self,
    ) -> Result<
        (
            crate::agent_execution::DirectoryIdentity,
            Arc<std::fs::File>,
        ),
        String,
    > {
        let (reply, response) = crossbeam_channel::bounded(1);
        let _acknowledgement = self.enqueue_actor(ActorCommand::PinnedLaunchDirectory(reply))?;
        response
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| "Provider launch-directory owner did not respond".to_owned())?
    }
    pub(super) fn provider_process(&self) -> Option<crate::daemon::holder_registry::Process> {
        self.0
            .provider_process
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
    pub(super) fn launch_account_scope(
        &self,
    ) -> Result<&crate::account::scope::LaunchAccountScope, &str> {
        self.0.launch_account_scope.as_ref().map_err(String::as_str)
    }
    /// Queue admission is bounded; only the helper owns waiting and receipts.
    pub(super) fn enqueue_actor(
        &self,
        command: ActorCommand,
    ) -> Result<crossbeam_channel::Receiver<Result<(), Rejection>>, QueueRefusal> {
        if self.is_completed()
            || self.0.draining.load(Ordering::Acquire)
            || self.0.stop.load(Ordering::Acquire)
        {
            return Err(QueueRefusal::Closed);
        }
        let (reply, response) = crossbeam_channel::bounded(1);
        self.0
            .commands
            .try_send(CommandRequest::Actor(command, CommandReply::plain(reply)))
            .map_err(|error| match error {
                crossbeam_channel::TrySendError::Full(_) => QueueRefusal::Full,
                crossbeam_channel::TrySendError::Disconnected(_) => QueueRefusal::Closed,
            })?;
        self.wake();
        Ok(response)
    }

    #[cfg(test)]
    pub fn command(&self, command: Command) -> Result<(), String> {
        self.submit_command(None, command, false, false)
            .map_err(String::from)
    }

    pub(crate) fn try_command(&self, command: Command) -> Result<(), Rejection> {
        self.submit_command(None, command, false, false)
    }
    /// Rechecks courier eligibility on the actor, immediately before preparing
    /// the prompt. A caller's earlier idle observation is only a hint. Refusal
    /// permits retry; an unacknowledged command may already have run.
    pub(crate) fn try_courier_prompt(
        &self,
        text: String,
        entry: CourierEntry,
    ) -> Result<(), Rejection> {
        let began = Instant::now();
        self.begin_courier_prompt(text, entry, COMMAND_ACKNOWLEDGEMENT)?
            .within(COMMAND_ACKNOWLEDGEMENT.saturating_sub(began.elapsed()))
            .unwrap_or_else(|| Err(unacknowledged_command()))
    }
    /// Gives the courier's prompt to the actor, returning once the actor has
    /// answered it or, for a steer whose provider answers later, written it,
    /// or once `wait` has passed: the answer still comes, for the courier to
    /// take later.
    pub(crate) fn begin_courier_prompt(
        &self,
        text: String,
        entry: CourierEntry,
        wait: Duration,
    ) -> Result<CourierAnswer, Rejection> {
        self.begin_courier_prompt_named(text, entry, Vec::new(), wait)
    }

    pub(crate) fn begin_courier_prompt_named(
        &self,
        text: String,
        entry: CourierEntry,
        names: Vec<String>,
        wait: Duration,
    ) -> Result<CourierAnswer, Rejection> {
        let (written, deferred) = crossbeam_channel::bounded(1);
        let reply = self.enqueue_actor_command_named(
            ActorCommand::CourierPrompt {
                text,
                entry,
                written: Some(written),
            },
            names,
        )?;
        // An answer is sent before the command, and with it `written`, is
        // dropped, so either way the answer is in hand if there is one.
        // If a deferred steer fails before flushing, `written` is dropped
        // while `reply` stays open until actor exit settles it.
        crossbeam_channel::select! {
            recv(reply) -> outcome => Ok(CourierAnswer::answered(
                outcome.unwrap_or_else(|_| Err(unacknowledged_command())),
            )),
            recv(deferred) -> signal => match signal {
                Ok(()) => Ok(CourierAnswer::pending(reply, true)),
                Err(_) => match reply.try_recv() {
                    Ok(outcome) => Ok(CourierAnswer::answered(outcome)),
                    Err(crossbeam_channel::TryRecvError::Disconnected) => {
                        Ok(CourierAnswer::answered(Err(unacknowledged_command())))
                    }
                    Err(crossbeam_channel::TryRecvError::Empty) => {
                        Ok(CourierAnswer::pending(reply, false))
                    }
                },
            },
            // A prompt the actor has yet to reach still gets its answer.
            default(wait) => Ok(CourierAnswer::pending(reply, false)),
        }
    }

    pub(crate) fn already_taken(&self, names: &[String]) -> Vec<String> {
        self.0
            .courier_names
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .taken(names)
    }

    pub(crate) fn taken_and_pending(&self, names: &[String]) -> (Vec<String>, Vec<String>) {
        let locked = self
            .0
            .courier_names
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        (locked.taken(names), locked.pending(names))
    }

    pub(crate) fn try_idle_compact(&self, request: Option<uuid::Uuid>) -> Result<(), Rejection> {
        self.submit_actor_command(ActorCommand::IdleCompact(request))
    }

    pub(crate) fn send_limit_held_queue_now(&self) -> Result<(), Rejection> {
        self.submit_actor_command(ActorCommand::SendLimitHeldQueueNow)
    }

    pub(crate) fn compaction_outcome(
        &self,
        request: uuid::Uuid,
    ) -> Option<crate::agent_execution::CompactionOutcome> {
        self.0
            .compaction_receipts
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .outcomes
            .iter()
            .find(|(id, _)| *id == request)
            .map(|(_, outcome)| outcome.clone())
    }

    pub(crate) fn compact_support(&self) -> Option<bool> {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        state.ready.then_some(state.capabilities.compact)
    }

    pub(crate) fn command_for_run(
        &self,
        run: crate::model::RunId,
        command: Command,
    ) -> Result<(), Rejection> {
        self.submit_command(Some(run), command, false, false)
    }

    /// Resolve only a current refusal an agent gives, checked by the provider
    /// actor itself. Any agent may refuse, also what only a person may allow.
    pub(crate) fn decline_answer(&self, command: Command) -> Result<(), String> {
        self.submit_command(None, command, true, false)
            .map_err(String::from)
    }

    /// See [`super::Handle::answer_by_agent`].
    pub(crate) fn answer_by_agent(&self, command: Command) -> Result<(), Rejection> {
        self.submit_command(None, command, false, true)
    }

    /// Answers in the person's place only while the exact request is still
    /// pending, checked by the provider actor itself, in the same order as
    /// the person's own answers.
    #[cfg(test)]
    pub(crate) fn answer_reviewed(
        &self,
        review: crate::chat::ReviewedAnswer,
    ) -> Result<(), Rejection> {
        self.enqueue_reviewed(review)?()
    }

    pub(super) fn enqueue_reviewed(
        &self,
        review: crate::chat::ReviewedAnswer,
    ) -> Result<impl FnOnce() -> Result<(), Rejection> + use<>, Rejection> {
        if !review.is_consistent() {
            return Err(Rejection::Refused(
                "A reviewed answer must answer its own request".into(),
            ));
        }
        let reply = self.enqueue_actor_command(ActorCommand::Reviewed(Box::new(review)))?;
        Ok(move || {
            reply
                .recv_timeout(COMMAND_ACKNOWLEDGEMENT)
                .map_err(|_| unacknowledged_command())?
        })
    }

    pub(super) fn note(&self, note: crate::chat::Item) -> Result<(), Rejection> {
        self.submit_actor_command(ActorCommand::Note(Box::new(note)))
    }

    /// Answers a request the person read outside the conversation only
    /// while it is still pending exactly as they read it, checked by the
    /// provider actor itself, in the same order as every other answer.
    pub(crate) fn answer_pending(
        &self,
        answer: crate::chat::PendingAnswer,
    ) -> Result<(), Rejection> {
        if !answer.is_consistent() {
            return Err(Rejection::Refused(
                "An answer must answer its own request".into(),
            ));
        }
        self.submit_actor_command(ActorCommand::Pending(Box::new(answer)))
    }

    pub(super) fn submit_command(
        &self,
        run: Option<crate::model::RunId>,
        command: Command,
        decline_only: bool,
        by_agent: bool,
    ) -> Result<(), Rejection> {
        if matches!(
            &command,
            Command::LoadFileChanges { .. }
                | Command::LoadFileChangePatches { .. }
                | Command::ReadTextCopy { .. }
        ) {
            return Err(Rejection::Refused(
                "File cache reads require a requester-specific reply".into(),
            ));
        }
        // `completed` is published only once teardown finished; `draining` the moment
        // the actor stopped consuming its command channel.
        let exiting = self.is_completed() || self.0.draining.load(Ordering::Acquire);
        if exiting
            && matches!(
                command,
                Command::LoadEarlier | Command::LoadLater | Command::Refresh | Command::Seek { .. }
            )
        {
            let outcome = page_command(&self.0.store, &command).map_err(Rejection::Refused)?;
            if command == Command::LoadEarlier && outcome == store::PageResult::AskProvider {
                return Err(Rejection::Refused("Earlier cached history is exhausted; the exited provider must be explicitly resumed to load more".into()));
            }
            self.0
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .generation += 1;
            if self.0.visible.load(Ordering::Acquire) {
                (self.0.notify)(Update::Presentation);
            }
            return Ok(());
        }
        self.submit_actor_command(ActorCommand::Provider {
            run,
            command,
            decline_only,
            by_agent,
        })
    }

    pub(super) fn deliver<F: FnOnce(bool) + Send + 'static>(
        &self,
        deliveries: &Arc<Deliveries>,
        chat: crate::model::TerminalId,
        command: Command,
        key: DeliveryKey,
        aside: bool,
        begin_work: impl FnOnce() -> Result<F, Rejection>,
    ) -> Delivery {
        deliveries.begin(
            chat,
            key,
            COMMAND_ACKNOWLEDGEMENT,
            unacknowledged_command,
            aside,
            || {
                let (reply, settled) = match begin_work() {
                    Ok(settled) => (
                        self.enqueue_actor_command(ActorCommand::Provider {
                            run: None,
                            command,
                            decline_only: false,
                            by_agent: false,
                        }),
                        Some(settled),
                    ),
                    Err(refusal) => (Err(refusal), None),
                };
                (reply, move |accepted| {
                    if let Some(settled) = settled {
                        settled(accepted);
                    }
                })
            },
        )
    }

    pub(super) fn submit_actor_command(&self, command: ActorCommand) -> Result<(), Rejection> {
        self.enqueue_actor_command(command)?
            .recv_timeout(COMMAND_ACKNOWLEDGEMENT)
            .map_err(|_| unacknowledged_command())?
    }

    pub(super) fn enqueue_actor_command(
        &self,
        command: ActorCommand,
    ) -> Result<delivery::Reply, Rejection> {
        self.enqueue_actor_command_named(command, Vec::new())
    }

    fn enqueue_actor_command_named(
        &self,
        command: ActorCommand,
        names: Vec<String>,
    ) -> Result<delivery::Reply, Rejection> {
        let chooses_mode = command.chooses_mode();
        let refused = |reason: Rejection| {
            if chooses_mode {
                self.0.mode_refused.store(true, Ordering::Release);
            }
            reason
        };
        if self.is_completed() || self.0.draining.load(Ordering::Acquire) {
            return Err(refused(Rejection::Refused(PROCESS_ENDED.into())));
        }
        if self.0.stop.load(Ordering::Acquire) {
            return Err(refused(Rejection::Refused("Chat is closing".into())));
        }
        let sequence = if names.is_empty() {
            None
        } else {
            Some(
                self.0
                    .courier_names
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .reserve(names)
                    .map_err(refused)?,
            )
        };
        let (tx, response) = crossbeam_channel::bounded(1);
        let reply = match sequence {
            Some(sequence) => CommandReply::named(tx, self.0.courier_names.clone(), sequence),
            None => CommandReply::plain(tx),
        };
        if let Err(error) = self
            .0
            .commands
            .try_send(CommandRequest::Actor(command, reply))
        {
            let full = error.is_full();
            if let CommandRequest::Actor(_, reply) = error.into_inner() {
                reply.cancel();
            }
            return Err(if full {
                Rejection::Refused(QueueRefusal::Full.into())
            } else {
                refused(Rejection::Refused(QueueRefusal::Closed.into()))
            });
        }
        // The worker may have emptied its queue just before this one came.
        if chooses_mode && self.0.draining.load(Ordering::Acquire) {
            self.0.mode_refused.store(true, Ordering::Release);
        }
        self.wake();
        Ok(response)
    }
    pub(super) fn accepts_ownership_commands(&self) -> bool {
        !self.is_completed()
            && !self.0.draining.load(Ordering::Acquire)
            && !self.0.stop.load(Ordering::Acquire)
    }

    pub(super) fn enqueue_ownership_request(&self, request: CommandRequest) -> Result<(), String> {
        if !self.accepts_ownership_commands() {
            return Err("The provider actor is no longer accepting ownership commands".into());
        }
        self.0
            .commands
            .try_send(request)
            .map_err(|error| format!("Chat command queue unavailable: {error}"))?;
        self.wake();
        Ok(())
    }

    pub(super) fn ownership_command(&self, command: ActorCommand) -> Result<(), Rejection> {
        let (reply, response) = crossbeam_channel::bounded(1);
        self.enqueue_ownership_request(CommandRequest::Actor(command, CommandReply::plain(reply)))
            .map_err(Rejection::Refused)?;
        response
            .recv_timeout(OWNERSHIP_ACKNOWLEDGEMENT)
            .map_err(|_| {
                Rejection::Unacknowledged(
                    "Provider ownership command acknowledgement timed out".into(),
                )
            })?
    }

    pub(super) fn claim_idle_close(
        &self,
        generation: u64,
        mode: IdleClose,
    ) -> Result<IdleCloseOutcome, String> {
        self.claim_idle_close_with(generation, mode, false)
    }

    pub(super) fn claim_idle_close_with(
        &self,
        generation: u64,
        mode: IdleClose,
        carry_limit_queue: bool,
    ) -> Result<IdleCloseOutcome, String> {
        let (reply, response) = crossbeam_channel::bounded(1);
        let acknowledgement = Arc::new(Mutex::new(()));
        let deadline = Instant::now() + OWNERSHIP_ACKNOWLEDGEMENT;
        self.enqueue_ownership_request(CommandRequest::CloseIfIdle(IdleCloseRequest {
            generation,
            mode,
            carry_limit_queue,
            reply,
            deadline,
            acknowledgement: acknowledgement.clone(),
        }))?;
        match response.recv_deadline(deadline) {
            Ok(result) => result.map_err(String::from),
            Err(error) => {
                let _guard = acknowledgement.lock().unwrap_or_else(|p| p.into_inner());
                // A decision can arrive as the timed receive expires. Take it
                // here or disconnect the reply before the actor can send it.
                let result = response.try_recv();
                drop(response);
                result
                    .map_err(|_| format!("Provider idle close was not acknowledged: {error}"))?
                    .map_err(String::from)
            }
        }
    }

    /// [`IdleCloseOutcome::Changed`] proves the actor was idle but its
    /// generation changed; [`IdleCloseOutcome::Unready`] proves transient work
    /// (such as a partial output frame) was still in flight. Neither closes
    /// anything, so the caller may take a new snapshot and retry its exact
    /// owner. Busy refusals, permission requests and uncertain acknowledgement
    /// remain errors.
    pub(crate) fn try_close_if_idle(&self, generation: u64) -> Result<IdleCloseOutcome, String> {
        self.try_close_if_idle_with(generation, false)
    }

    pub(crate) fn try_close_if_idle_with(
        &self,
        generation: u64,
        carry_limit_queue: bool,
    ) -> Result<IdleCloseOutcome, String> {
        let outcome =
            self.claim_idle_close_with(generation, IdleClose::Default, carry_limit_queue)?;
        if outcome == IdleCloseOutcome::Granted {
            self.close()?;
        }
        Ok(outcome)
    }

    /// As [`Self::try_close_if_idle`], with `detached` deciding what the
    /// provider leaves running, and refused while it reports live background
    /// tasks. The actor decides in the step that grants the close, so a
    /// refused, stale or unacknowledged claim decides nothing, and teardown,
    /// which may begin at once, finds the decision made.
    pub(crate) fn try_stop_if_idle(
        &self,
        generation: u64,
        detached: DetachedWork,
    ) -> Result<bool, String> {
        match self.claim_idle_close(generation, IdleClose::Capacity(detached))? {
            IdleCloseOutcome::Granted => {
                self.close()?;
                Ok(true)
            }
            IdleCloseOutcome::Changed => Ok(false),
            IdleCloseOutcome::Unready => Err(IDLE_CLOSE_UNREADY.into()),
        }
    }

    pub(super) fn try_retire_idle_provider(
        &self,
        generation: u64,
        detached: DetachedWork,
    ) -> Result<bool, String> {
        let expires_at = crate::process::clock::since_boot().map_err(|error| error.to_string())?
            + OWNERSHIP_ACKNOWLEDGEMENT;
        if self.claim_idle_close(
            generation,
            IdleClose::Retirement {
                detached,
                expires_at,
            },
        )? != IdleCloseOutcome::Granted
        {
            return Ok(false);
        }
        self.close()?;
        Ok(true)
    }

    pub(crate) fn close_if_idle_for_resume(
        &self,
        generation: u64,
        detached: DetachedWork,
    ) -> Result<(), String> {
        match self.try_close_if_idle_for_resume(generation, detached)? {
            IdleCloseOutcome::Granted => Ok(()),
            IdleCloseOutcome::Changed => Err(IDLE_CLOSE_CHANGED.into()),
            IdleCloseOutcome::Unready => Err(IDLE_CLOSE_UNREADY.into()),
        }
    }

    /// As [`Self::close_if_idle_for_resume`], returning [`IdleCloseOutcome`]
    /// so generation drift and transient unreadiness are distinguishable from
    /// busy refusals and close nothing.
    pub(crate) fn try_close_if_idle_for_resume(
        &self,
        generation: u64,
        detached: DetachedWork,
    ) -> Result<IdleCloseOutcome, String> {
        self.try_close_if_idle_for_resume_with(generation, detached, false)
    }

    pub(crate) fn try_close_if_idle_for_resume_with(
        &self,
        generation: u64,
        detached: DetachedWork,
        carry_limit_queue: bool,
    ) -> Result<IdleCloseOutcome, String> {
        let outcome = self.claim_idle_close_with(
            generation,
            IdleClose::AccountSwitch(detached),
            carry_limit_queue,
        )?;
        if outcome == IdleCloseOutcome::Granted {
            self.close()?;
        }
        Ok(outcome)
    }

    /// Checks readiness on the actor after all previously queued commands.
    /// The caller must hold the host's exclusive control gate until checkpoint
    /// preparation finishes: a snapshot alone cannot fence a command whose
    /// caller timed out while the actor was still admitting it.
    /// This barrier neither interrupts nor stops the provider.
    pub(crate) fn check_update_readiness(&self) -> Result<UpdateReadiness, String> {
        let (reply, response) = crossbeam_channel::bounded(1);
        self.ownership_command(ActorCommand::CheckUpdateReadiness(reply))?;
        response
            .try_recv()
            .map_err(|error| format!("Provider update readiness was not acknowledged: {error}"))
    }

    /// What a permission mode the person chose waits for, and what they can
    /// do about it, where that can take long.
    pub(crate) fn mode_wait(&self) -> Result<Option<String>, String> {
        let (reply, response) = crossbeam_channel::bounded(1);
        self.ownership_command(ActorCommand::ModeWait(reply))?;
        response
            .try_recv()
            .map_err(|error| format!("What the permission mode waits for was not said: {error}"))
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn verify_update_release(&self) -> Result<(), String> {
        self.ownership_command(ActorCommand::VerifyUpdateRelease)
            .map_err(String::from)
    }

    /// Ask the holder whether preparing could release its app-server, to
    /// read its answer with [`UpdateRelease::refusal`]. `None` when the
    /// actor accepts no command. A question still unanswered is asked once,
    /// so a review polling a stuck actor never fills its command queue.
    #[cfg(target_os = "macos")]
    pub(crate) fn ask_update_release(&self) -> Option<UpdateRelease> {
        if !self.accepts_ownership_commands() {
            return None;
        }
        let mut pending = self
            .0
            .update_release
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        // A question still unanswered keeps its sender; an answered one
        // has its answer waiting, which this poll takes.
        if let Some(response) = pending.take() {
            match response.try_recv() {
                Ok(answer) => return Some(UpdateRelease::Answered(answer)),
                Err(crossbeam_channel::TryRecvError::Empty) => {
                    *pending = Some(response.clone());
                    return Some(UpdateRelease::Pending(response));
                }
                Err(crossbeam_channel::TryRecvError::Disconnected) => {}
            }
        }
        let (reply, response) = crossbeam_channel::bounded(1);
        self.0
            .commands
            .try_send(CommandRequest::Actor(
                ActorCommand::VerifyUpdateRelease,
                CommandReply::plain(reply),
            ))
            .ok()?;
        self.wake();
        *pending = Some(response.clone());
        Some(UpdateRelease::Pending(response))
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn commit_update_release(&self) {
        self.0.detached_work.commit_update_release();
    }

    pub(crate) fn interrupt_owned(
        &self,
        run: Option<crate::model::RunId>,
        including_subagents: bool,
        by_owner: bool,
        by: Option<crate::chat::StopCause>,
    ) -> Result<(), Rejection> {
        self.ownership_command(ActorCommand::Interrupt {
            run,
            including_subagents,
            by_owner,
            by,
        })
    }

    pub(super) fn interrupt_turn(
        &self,
        generation: u64,
        by: Option<crate::chat::StopCause>,
    ) -> Result<(), Rejection> {
        self.ownership_command(ActorCommand::InterruptTurn { generation, by })
    }

    pub(super) fn choose_mode(&self, mode: String) -> Result<(), Rejection> {
        self.submit_actor_command(ActorCommand::ChooseMode(mode))
    }

    pub(super) fn stop_task(&self, item: String) -> Result<(), Rejection> {
        self.submit_actor_command(ActorCommand::StopTask(item))
    }

    pub(super) fn branch_before(&self, item: String, name: String) -> Result<(), Rejection> {
        self.enqueue_actor_command(ActorCommand::BranchBefore { item, name })?
            .recv_timeout(BRANCH_ACKNOWLEDGEMENT)
            .map_err(|_| unacknowledged_command())?
    }

    pub(in crate::chat::runtime) fn wake(&self) {
        let _ = self
            .0
            .wake
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .write(&[1]);
    }
    pub(crate) fn update_native_source(
        &self,
        source: super::super::Session,
        execution_console: Option<crate::model::LaunchRecipe>,
        paired_holder: Option<crate::terminal::holder::Record>,
    ) -> Result<(), String> {
        if !matches!(
            self.native_continuity(),
            super::super::NativeContinuity::Durable { .. }
        ) {
            return Ok(());
        }
        let (reply, response) = crossbeam_channel::bounded(1);
        self.0
            .commands
            .try_send(CommandRequest::Actor(
                ActorCommand::UpdateSource(Box::new(SourceUpdate {
                    source,
                    execution_console,
                    paired_holder,
                })),
                CommandReply::plain(reply),
            ))
            .map_err(|error| format!("Native ownership queue unavailable: {error}"))?;
        self.wake();
        response
            .recv_timeout(Duration::from_secs(10))
            .map_err(|_| {
                "Native ownership acknowledgement timed out; retain the previous descriptor"
                    .to_string()
            })?
            .map_err(String::from)
    }
    pub fn set_visible(&self, visible: bool) {
        self.0.visible.store(visible, Ordering::Release);
        self.wake();
    }
    /// Rearm provider observation and return its current semantic boundary.
    /// Lock only resident metadata; never hydrate or clone the transcript.
    pub(crate) fn observe_next_update(&self) -> u64 {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        self.0.observe_next.store(true, Ordering::Release);
        state.generation
    }
    /// See [`super::Handle::continue_from`]. What was presented so far is no
    /// base for changes: a reader of the actor before this one can hold a
    /// generation of the same number.
    pub(super) fn continue_from(&self, generation: u64) {
        let mut store = self.0.store.lock().unwrap_or_else(|p| p.into_inner());
        let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        state.generation = state.generation.max(generation).saturating_add(1);
        store.presented_generation = None;
        store.lean = None;
    }
    fn cache_reader(&self) -> Result<store::CacheReader, String> {
        self.0.cache.reader(&self.0.store).map_err(String::from)
    }
    pub(crate) fn file_query(
        &self,
        command: &Command,
    ) -> Result<Option<super::super::FileChangeReply>, String> {
        self.cache_reader()?.file_query(command)
    }
    /// Whether the actor still gives earlier messages: from its provider, or
    /// from the saved conversation it reads.
    fn live(&self) -> bool {
        !self.0.completed.load(Ordering::Acquire) && !self.0.stop.load(Ordering::Acquire)
    }
    /// Finds text in the cached conversation, off the actor and its store.
    /// A search that comes to the oldest cached item has the provider's
    /// earlier pages read for the next one.
    pub(crate) fn find(
        &self,
        request: &crate::chat::find::Request,
    ) -> Result<crate::chat::find::Found, String> {
        use crate::chat::find::{Earlier, Side, Start};
        let store = || self.0.store.lock().unwrap_or_else(|p| p.into_inner());
        let (had_earlier, reader) = {
            let mut store = store();
            store.flush_pending()?;
            (store.has_provider_earlier(), store.reader()?)
        };
        let mut found = reader.find(request)?;
        let later = match request.message {
            Some(side) => side == Side::Later,
            None => matches!(request.from, Start::After(_)),
        };
        if found.done && !later {
            found.earlier = store().earlier_for_find(self.live(), request.retry);
            // The last of them may have arrived behind this search.
            if had_earlier && found.earlier == Earlier::None {
                found.earlier = Earlier::Loading;
            }
            if found.earlier == Earlier::Loading {
                self.wake();
            }
        }
        Ok(found)
    }
    /// What the person wrote in the cached conversation after `since`, off
    /// the actor and its store.
    pub(crate) fn asked(&self, since: u64) -> Result<crate::chat::asked::Asked, String> {
        // Read first: a page that arrives meanwhile only makes this say less.
        let (earlier, reader) = {
            let mut store = self.0.store.lock().unwrap_or_else(|p| p.into_inner());
            (store.has_provider_earlier(), store.reader()?)
        };
        let mut asked = reader.asked(since)?;
        asked.opening &= !earlier;
        Ok(asked)
    }
    /// A diagnostic backing may need to clear itself on failure. Its
    /// caller must let that read run with the owning store.
    pub(super) fn read_text_copy(
        &self,
        source: &super::super::TextCopySource,
        offset: u64,
    ) -> Option<Result<super::super::TextCopyPage, String>> {
        match &source.scope {
            super::super::TextCopyScope::Conversation => Some(
                self.cache_reader()
                    .and_then(|reader| reader.text_copy(source, offset)),
            ),
            super::super::TextCopyScope::Subagent { id } => {
                let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
                if diagnostic_copy_item(&state, id, source).is_some() {
                    return None;
                }
                Some(child_text_copy::read(&state, source, offset))
            }
        }
    }

    pub(crate) fn text_copy(
        &self,
        source: &super::super::TextCopySource,
        offset: u64,
    ) -> Result<super::super::TextCopyPage, String> {
        if let Some(page) = self.read_text_copy(source, offset) {
            return page;
        }
        let super::super::TextCopyScope::Subagent { id } = &source.scope else {
            return Err(super::super::TEXT_COPY_UNAVAILABLE.into());
        };
        // Recheck under the store-before-state lock order after taking the
        // writer lock. A removed or rewritten child grants no disk access.
        let mut store = self.0.store.lock().unwrap_or_else(|p| p.into_inner());
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        let Some(item) = diagnostic_copy_item(&state, id, source) else {
            return child_text_copy::read(&state, source, offset);
        };
        let item = item.id.clone();
        drop(state);
        let result = store.diagnostics.read(id, &item, source, offset);
        if result.is_err() && store.diagnostics.is_empty() {
            let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
            store.diagnostics.publish(&mut state);
            state.generation = state.generation.saturating_add(1);
        }
        result
    }
    /// Resident provider usage only: never opens the transcript store.
    pub(crate) fn usage(&self) -> super::super::Usage {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .usage
            .clone()
    }
    /// The provider-confirmed permission mode, without publishing a snapshot.
    pub(crate) fn permission_mode(&self) -> Option<String> {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .permission_mode
            .clone()
    }
    /// See [`Handle::delegation_restrictions`](super::Handle::delegation_restrictions).
    pub(super) fn delegation_restrictions(
        &self,
    ) -> Vec<crate::agent_execution::permission::Restriction> {
        self.0
            .provider_policy
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .delegation_restrictions
            .clone()
    }
    /// The mode in force, and the one that counts from the next turn.
    pub(super) fn permission_modes(&self) -> (Option<String>, Option<String>) {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        (
            state.permission_mode.clone(),
            state.next_permission_mode.clone(),
        )
    }
    /// The mode asked for last that the provider doesn't take.
    pub(super) fn refused_permission_mode(&self) -> Option<String> {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        state.refused_permission_mode.clone()
    }
    pub(super) fn left_to_do(&self) -> Option<(String, String)> {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        state.session_id.clone().zip(state.left_to_do.clone())
    }
    pub(super) fn fork_made(&self) -> Option<crate::chat::ForkMade> {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        state.fork_made.clone()
    }
    pub(crate) fn waiting_content(&self) -> Option<crate::notifications::Content> {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        super::super::notification::waiting_content(state.title.as_deref(), state.open_requests())
    }
    /// Current activity, leading pending request ID, waiting notification
    /// content, and resident generation sampled atomically under the
    /// resident-state lock.
    pub(crate) fn attention_state(
        &self,
    ) -> (
        crate::agent::ActivityState,
        Option<String>,
        Option<crate::notifications::Content>,
        u64,
    ) {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        let activity = state.activity();
        let leading_request_id =
            crate::chat::leading_request(state.open_requests()).map(|request| request.id.clone());
        let content = activity.waits_on_user().then(|| {
            super::super::notification::notification_content(
                &state,
                crate::notifications::Kind::Waiting,
            )
        });
        (activity, leading_request_id, content, state.generation)
    }
    /// Bounded resident metadata only; never reads or hydrates transcript pages.
    #[cfg(test)]
    pub(crate) fn notification_content(
        &self,
        kind: crate::notifications::Kind,
    ) -> crate::notifications::Content {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        super::super::notification::notification_content(&state, kind)
    }
    /// The items changed since the last call, whole, for a reader that
    /// follows the conversation without presenting it; `again` names items
    /// to serve once more. See [`store::Unread`].
    pub fn unread(&self, again: &[String]) -> Result<(store::Unread, bool), String> {
        self.follow(|store| store.unread(again))
    }
    /// [`Self::unread`], for a follower in another process that `received`
    /// so many reads; see [`Store::unread_after`].
    pub(super) fn unread_after(
        &self,
        received: u64,
        again: &[String],
    ) -> Result<(store::Unread, bool), String> {
        self.follow(|store| store.unread_after(received, again))
    }
    fn follow(
        &self,
        read: impl FnOnce(&mut Store) -> Result<store::Unread, String>,
    ) -> Result<(store::Unread, bool), String> {
        // Arm before reading, so a write racing this read still signals.
        if let Some(observer) = &self.0.record_observer {
            observer.arm();
        }
        let mut store = self.0.store.lock().unwrap_or_else(|p| p.into_inner());
        let unread = read(&mut store)?;
        let busy = self.0.state.lock().unwrap_or_else(|p| p.into_inner()).busy;
        Ok((unread, busy))
    }
    /// How often the record changed for a follower that had read it.
    pub(super) fn record_changes(&self) -> u64 {
        let observer = self.0.record_observer.as_ref();
        observer.map_or(0, |observer| observer.changes())
    }
    /// What the leading pending request asks ([`crate::chat::leading_request`]),
    /// in a line, with one-tap answers as the provider reads each action,
    /// kept while it waits.
    pub(crate) fn request_summary(
        &self,
        directory: Option<&std::path::Path>,
    ) -> Option<crate::chat::RequestSummary> {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        let request = crate::chat::leading_request(state.open_requests())?;
        let mut summary = request.summary(directory, state.request_readings.get(&request.id))?;
        summary.asked_at_ms = state.request_asked_at.get(&request.id).copied();
        Some(summary)
    }
    /// Unix milliseconds when the pending request `request_id` was first
    /// observed, when known.
    pub(crate) fn request_asked_at(&self, request_id: &str) -> Option<u64> {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        state
            .open_requests()
            .iter()
            .any(|request| request.id == request_id)
            .then(|| state.request_asked_at.get(request_id).copied())
            .flatten()
    }
    /// Unix milliseconds when each currently open request was first observed.
    pub(crate) fn request_asked_at_map(&self) -> BTreeMap<String, u64> {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        state
            .open_requests()
            .iter()
            .filter_map(|request| {
                state
                    .request_asked_at
                    .get(&request.id)
                    .copied()
                    .map(|at| (request.id.clone(), at))
            })
            .collect()
    }
    /// How the provider read `action` of the pending request `request_id`
    /// when it asked it.
    pub(crate) fn plain_answer(
        &self,
        request_id: &str,
        action: &str,
    ) -> Option<crate::chat::PlainAnswer> {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        state
            .request_readings
            .get(request_id)?
            .answers
            .get(action)
            .copied()
    }

    pub fn snapshot(&self, after: Option<u64>) -> Option<Snapshot> {
        let mut store = self.0.store.lock().unwrap_or_else(|p| p.into_inner());
        let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        if after.is_some_and(|generation| generation >= state.generation) && !store.dirty {
            return None;
        }
        if let Err(error) = store.publish_files(&mut state) {
            state.error = Some(format!("Cannot read reported edits: {error}"));
        }
        let refresh_publication =
            store.presented_generation != Some(state.generation) || store.dirty;
        let mut fill = false;
        if store.dirty {
            match store.window_reusing(&mut state.items) {
                Ok(window) => {
                    state.items = window.items;
                    state.has_earlier = window.has_earlier;
                    state.has_later = window.has_later;
                    fill = store.wants_fill();
                    state.history = window.history;
                }
                Err(error) => {
                    state.error = Some(format!("Cannot page owned transcript cache: {error}"))
                }
            }
        }
        if refresh_publication {
            store.publish_copy_sources(&mut state);
            store.presented_generation = Some(state.generation);
            store.lean = None;
            store.presented_file_changes = Some((
                state.file_changes.revision,
                state.file_changes.coverage.clone(),
            ));
            store.presentation = None;
            store.lean = None;
            store.presented_children = state
                .subagents
                .iter()
                .map(|agent| (agent.id.clone(), agent.items.clone()))
                .collect();
        }
        let mut snapshot = state.clone();
        snapshot.sampled_at = observed_at();
        drop(state);
        drop(store);
        if fill && self.0.visible.load(Ordering::Acquire) {
            self.wake();
        }
        Some(snapshot)
    }
    /// The conversation with its newest messages, wherever its readers have
    /// moved the window they share. That window and what was last published
    /// of it stay as they are.
    pub(crate) fn newest(&self) -> Result<Snapshot, String> {
        let mut store = self.0.store.lock().unwrap_or_else(|p| p.into_inner());
        let mut snapshot = self.unwindowed(&mut store);
        store.newest_into(&mut snapshot)?;
        snapshot.sampled_at = observed_at();
        Ok(snapshot)
    }
    /// The conversation's state, for a window that is not the shared one to
    /// be read into.
    fn unwindowed(&self, store: &mut Store) -> Snapshot {
        let mut snapshot = self
            .0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Err(error) = store.publish_files(&mut snapshot) {
            snapshot.error = Some(format!("Cannot read reported edits: {error}"));
        }
        snapshot
    }
    /// What `ask` wants to be shown. The shared window answers while it shows
    /// just that, with only what changed where it can. Any other window is
    /// built for this read and is whole, so what the reader holds of one is
    /// never the base of a change to the other. It is not built while the
    /// rows the reader holds of it stand.
    pub(crate) fn own_window(
        &self,
        ask: &crate::chat::own_window::Ask,
    ) -> Result<
        (
            crate::chat::own_window::Scope,
            crate::terminal_ipc::ServerResponse,
        ),
        String,
    > {
        use crate::{
            chat::{find::Earlier, own_window::Scope},
            terminal_ipc::ServerResponse,
        };
        let mut store = self.0.store.lock().unwrap_or_else(|p| p.into_inner());
        if ask.opening() && store.follows_newest() {
            let response = self
                .presentation_locked(ask.chat, ask.after, store, |_| {})
                .unwrap_or(ServerResponse::ChatSnapshot {
                    chat_id: ask.chat,
                    snapshot: None,
                });
            return Ok((Scope::Shared, response));
        }
        let mut snapshot = self.unwindowed(&mut store);
        if let Some(held) = &ask.held
            && store.still_holds(held)?
        {
            drop(store);
            snapshot.items.clear();
            snapshot.text_copy_sources.conversation.clear();
            snapshot.sampled_at = observed_at();
            return Ok((
                Scope::Kept,
                ServerResponse::ChatSnapshot {
                    chat_id: ask.chat,
                    snapshot: Some(snapshot),
                },
            ));
        }
        let (full, earlier) = store.own_into(&mut snapshot, ask, self.live())?;
        let rows = store.own_rows();
        drop(store);
        if earlier == Earlier::Loading {
            self.wake();
        }
        snapshot.sampled_at = observed_at();
        Ok((
            Scope::Own {
                full,
                earlier,
                rows,
            },
            ServerResponse::ChatSnapshot {
                chat_id: ask.chat,
                snapshot: Some(snapshot),
            },
        ))
    }
    /// The last publication is retained for other readers of the same revision.
    /// Readers that missed it receive the authoritative full snapshot instead.
    pub(crate) fn presentation(
        &self,
        chat_id: crate::model::TerminalId,
        after: Option<u64>,
    ) -> Option<crate::terminal_ipc::ServerResponse> {
        let store = self.0.store.lock().unwrap_or_else(|p| p.into_inner());
        self.presentation_locked(chat_id, after, store, |_| {})
    }

    pub(super) fn presentation_locked(
        &self,
        chat_id: crate::model::TerminalId,
        after: Option<u64>,
        mut store: std::sync::MutexGuard<'_, Store>,
        sample: impl FnOnce(&Snapshot),
    ) -> Option<crate::terminal_ipc::ServerResponse> {
        let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        if after == Some(state.generation) && !store.dirty {
            sample(&state);
            return None;
        }
        let mut fill = false;
        if store.presented_generation != Some(state.generation) || store.dirty {
            if let Err(error) = store.publish_files(&mut state) {
                state.error = Some(format!("Cannot read reported edits: {error}"));
            }
            let baseline = store.presented_generation;
            let changes = if store.dirty {
                match store.window_reusing(&mut state.items) {
                    Ok(window) => {
                        state.items = window.items;
                        state.has_earlier = window.has_earlier;
                        state.has_later = window.has_later;
                        fill = store.wants_fill();
                        state.history = window.history;
                        window.changes
                    }
                    Err(error) => {
                        state.error = Some(format!("Cannot page owned transcript cache: {error}"));
                        Vec::new()
                    }
                }
            } else {
                Vec::new()
            };
            store.publish_copy_sources(&mut state);
            store.presentation = baseline
                .filter(|generation| *generation < state.generation)
                .map(|base_generation| {
                    let children = state
                        .subagents
                        .iter()
                        .map(|agent| {
                            let previous: BTreeMap<_, _> = store
                                .presented_children
                                .get(&agent.id)
                                .into_iter()
                                .flatten()
                                .map(|item| (item.id.as_str(), item))
                                .collect();
                            crate::chat::presentation::ChildUpdate {
                                id: agent.id.clone(),
                                order: agent.items.iter().map(|item| item.id.clone()).collect(),
                                changes: agent
                                    .items
                                    .iter()
                                    .filter(|item| {
                                        previous
                                            .get(item.id.as_str())
                                            .is_none_or(|old| !Arc::ptr_eq(old, item))
                                    })
                                    .map(|item| {
                                        crate::chat::presentation::ItemChange::between(
                                            previous.get(item.id.as_str()).map(|old| old.as_ref()),
                                            item,
                                        )
                                    })
                                    .collect(),
                            }
                        })
                        .collect();
                    let items = std::mem::take(&mut state.items);
                    let child_items: Vec<_> = state
                        .subagents
                        .iter_mut()
                        .map(|agent| std::mem::take(&mut agent.items))
                        .collect();
                    let file_changes_unchanged = store.presented_file_changes.as_ref().is_some_and(
                        |(revision, coverage)| {
                            *revision == state.file_changes.revision
                                && coverage == &state.file_changes.coverage
                        },
                    );
                    let retained_files = if file_changes_unchanged {
                        Some(std::mem::take(&mut state.file_changes))
                    } else {
                        None
                    };
                    let metadata = state.clone();
                    if let Some(files) = retained_files {
                        state.file_changes = files;
                    }
                    state.items = items;
                    for (agent, items) in state.subagents.iter_mut().zip(child_items) {
                        agent.items = items;
                    }
                    crate::chat::presentation::Presentation {
                        file_changes_unchanged,
                        base_generation,
                        metadata,
                        order: state.items.iter().map(|item| item.id.clone()).collect(),
                        changes,
                        children,
                    }
                });
            store.presented_generation = Some(state.generation);
            store.lean = None;
            store.presented_file_changes = Some((
                state.file_changes.revision,
                state.file_changes.coverage.clone(),
            ));
            store.presented_children = state
                .subagents
                .iter()
                .map(|agent| (agent.id.clone(), agent.items.clone()))
                .collect();
        }
        sample(&state);
        let response = if let Some(presentation) = store
            .presentation
            .as_ref()
            .filter(|update| after == Some(update.base_generation))
        {
            let mut update = presentation.clone();
            update.metadata.sampled_at = observed_at();
            crate::terminal_ipc::ServerResponse::ChatUpdate { chat_id, update }
        } else {
            let mut snapshot = state.clone();
            snapshot.sampled_at = observed_at();
            crate::terminal_ipc::ServerResponse::ChatSnapshot {
                chat_id,
                snapshot: Some(snapshot),
            }
        };
        drop(state);
        drop(store);
        if fill && self.0.visible.load(Ordering::Acquire) {
            self.wake();
        }
        Some(response)
    }

    /// Reads a visible chat using section-versioned deltas and lazy subagent
    /// transcripts, avoiding legacy `Presentation` cloning and 32-subagent
    /// order allocations on every tick.
    pub(crate) fn read_lean(
        &self,
        provider: crate::agent::Provider,
        ask: &crate::chat::lean::ReadAsk,
    ) -> crate::chat::lean::ReadReply {
        use crate::chat::lean::{self, LeanDelta, ReadReply};
        let mut store = self.0.store.lock().unwrap_or_else(|p| p.into_inner());
        let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        if ask.after_generation == Some(state.generation) && !store.dirty {
            if let Some(focused) = &ask.focused_subagent
                && !ask.has_focused_items
                && let Some(agent) = state.subagents.iter().find(|agent| agent.id == *focused)
                && !agent.items.is_empty()
            {
                return ReadReply::Subagent {
                    generation: state.generation,
                    id: agent.id.clone(),
                    items: agent.items.clone(),
                };
            }
            return ReadReply::Unchanged;
        }
        let mut fill = false;
        if store.presented_generation != Some(state.generation) || store.dirty {
            if let Err(error) = store.publish_files(&mut state) {
                state.error = Some(format!("Cannot read reported edits: {error}"));
            }
            let baseline = store.presented_generation;
            let previous_items = state.items.clone();
            let previous_children = std::mem::take(&mut store.presented_children);
            let changes = if store.dirty {
                match store.window_reusing(&mut state.items) {
                    Ok(window) => {
                        state.items = window.items;
                        state.has_earlier = window.has_earlier;
                        state.has_later = window.has_later;
                        fill = store.wants_fill();
                        state.history = window.history;
                        window.changes
                    }
                    Err(error) => {
                        state.error = Some(format!("Cannot page owned transcript cache: {error}"));
                        Vec::new()
                    }
                }
            } else {
                Vec::new()
            };
            store.publish_copy_sources(&mut state);
            store.presentation = None;
            store.lean = baseline
                .filter(|generation| *generation < state.generation)
                .map(|base_generation| super::store::LeanPublication {
                    base_generation,
                    previous_items,
                    changes,
                    previous_children,
                });
            store.presented_generation = Some(state.generation);
            store.presented_file_changes = Some((
                state.file_changes.revision,
                state.file_changes.coverage.clone(),
            ));
            store.presented_children = state
                .subagents
                .iter()
                .map(|agent| (agent.id.clone(), agent.items.clone()))
                .collect();
        }
        let reply = if let Some(lean) = store
            .lean
            .as_ref()
            .filter(|lean| ask.after_generation == Some(lean.base_generation))
        {
            let mut delta = LeanDelta::from_state(
                provider,
                lean.base_generation,
                &state,
                &lean.previous_items,
                lean.changes.clone(),
                &lean.previous_children,
                ask,
            );
            delta.dynamic.sampled_at = observed_at();
            ReadReply::Delta(Box::new(delta))
        } else {
            // Strip subagent items before cloning `state` so full snapshots
            // never copy megabytes of unviewed subagent transcripts.
            let summaries: Vec<lean::SubagentSummary> = state
                .subagents
                .iter()
                .map(|agent| lean::SubagentSummary::from_subagent(provider, agent))
                .collect();
            let focused_child = ask.focused_subagent.as_deref().and_then(|focused| {
                state
                    .subagents
                    .iter()
                    .find(|agent| agent.id == focused)
                    .map(|agent| (agent.id.clone(), agent.items.clone()))
            });
            let child_items: Vec<_> = state
                .subagents
                .iter_mut()
                .map(|agent| std::mem::take(&mut agent.items))
                .collect();
            let mut snapshot = state.clone();
            for (agent, items) in state.subagents.iter_mut().zip(child_items) {
                agent.items = items;
            }
            snapshot.sampled_at = observed_at();
            let sections = lean::SectionDigests::of(&snapshot, &summaries);
            ReadReply::Snapshot {
                snapshot: Box::new(snapshot),
                subagents: summaries,
                sections,
                focused_child,
            }
        };
        drop(state);
        drop(store);
        if fill && self.0.visible.load(Ordering::Acquire) {
            self.wake();
        }
        reply
    }

    pub(crate) fn focused_subagent_items(
        &self,
        id: &str,
    ) -> Option<(u64, Vec<Arc<crate::chat::Item>>)> {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        let agent = state.subagents.iter().find(|agent| agent.id == id)?;
        (!agent.items.is_empty()).then(|| (state.generation, agent.items.clone()))
    }

    pub(crate) fn subagent_summaries(
        &self,
        provider: crate::agent::Provider,
    ) -> std::collections::HashMap<
        String,
        (
            crate::chat::lean::SubagentSummary,
            Option<String>,
            Option<String>,
        ),
    > {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        state
            .subagents
            .iter()
            .map(|agent| {
                (
                    agent.id.clone(),
                    (
                        crate::chat::lean::SubagentSummary::from_subagent(provider, agent),
                        agent.items.first().map(|item| item.id.clone()),
                        agent.items.last().map(|item| item.id.clone()),
                    ),
                )
            })
            .collect()
    }
    pub fn session_id(&self) -> Option<String> {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session_id
            .clone()
    }
    /// Whether the provider answered its initialize handshake.
    pub(crate) fn is_ready(&self) -> bool {
        self.0.state.lock().unwrap_or_else(|p| p.into_inner()).ready
    }
    /// How long the server this conversation launched has so far waited
    /// behind another process's file lock instead of starting, such as Codex
    /// queueing app-server startups that share one `CODEX_HOME`. Callers that
    /// bound the whole startup extend their deadline by it.
    pub(crate) fn startup_lock_wait(&self) -> Duration {
        Duration::from_millis(self.0.startup_lock_wait.load(Ordering::Acquire))
    }

    /// Identity received from the provider, not the speculative launch selector.
    pub(crate) fn confirmed_session_id(&self) -> Option<String> {
        self.0
            .confirmed_session
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
    pub(crate) fn execution_environment(&self) -> crate::terminal_ipc::ChatExecutionEnvironment {
        self.0.execution_environment.clone()
    }
    pub(crate) fn recovery_environment(&self) -> BTreeMap<String, String> {
        self.0.recovery_environment.clone()
    }
    pub fn is_completed(&self) -> bool {
        self.0.completed.load(Ordering::Acquire)
    }

    pub(crate) fn provider_confirmed_stopped(&self) -> bool {
        !self.is_read_only_history() && self.0.provider_stopped.load(Ordering::Acquire)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn native_exit_pending(&self) -> bool {
        self.0.native_installed.load(Ordering::Acquire)
            && self.0.native_exit_pending.load(Ordering::Acquire)
            && !self.0.stop.load(Ordering::Acquire)
            && !self.0.preserve_native.load(Ordering::Acquire)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn settle_lost_native_owner(&self) -> NativeExit {
        if !self.native_exit_pending() {
            return NativeExit::Unobservable;
        }
        // Keep explicit Close serialized with the retry and let the worker
        // publish its own result first. The worker's wake can reach lifecycle
        // maintenance before its thread has returned.
        let Ok(worker) = self.0.worker.try_lock() else {
            return NativeExit::Pending;
        };
        if !self.native_exit_pending() {
            return NativeExit::Unobservable;
        }
        if !worker.thread.as_ref().is_some_and(JoinHandle::is_finished) {
            return NativeExit::Pending;
        }
        let mut retained = self
            .0
            .retained_native
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let detached = self
            .0
            .detached_native
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let settled = match (retained.as_mut(), detached.as_ref()) {
            (Some(holder), None) => holder.retire_after_transport_loss(),
            (None, Some(owner)) => owner.retire_after_transport_loss(),
            _ => Ok(NativeExit::Unobservable),
        };
        match settled {
            Ok(NativeExit::Exited) => {}
            Ok(NativeExit::Unobservable) => {
                self.0.native_exit_pending.store(false, Ordering::Release);
                return NativeExit::Unobservable;
            }
            Ok(NativeExit::HolderLeft(pin)) => {
                if let Some(owner) = detached.as_ref()
                    && self.release_left_holder(owner.clone())
                {
                    return NativeExit::Pending;
                }
                return NativeExit::Waiting(pin);
            }
            Ok(exit) => return exit,
            Err(_) => return NativeExit::Pending,
        }
        let ended = detached.as_ref().map(|owner| owner.exit_reports());
        drop(detached);
        drop(retained);
        self.publish_lost_exit(worker, ended);
        NativeExit::Exited
    }

    /// The server of a lost connection and its holder are gone: nothing of it
    /// still counts as running, and the chat says how it `ended`, as
    /// [`Detached::exit_reports`](super::super::native_holder::Detached) does.
    #[cfg(target_os = "linux")]
    fn publish_lost_exit(
        &self,
        worker: std::sync::MutexGuard<'_, LocalWorker>,
        ended: Option<(String, String)>,
    ) {
        // However it was found: a release whose answer was lost counts too.
        self.0.server_gone.store(true, Ordering::Release);
        self.0
            .retained_native
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        self.0
            .detached_native
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Err(error) = self
            .0
            .store
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .stop_running_steps()
        {
            tracing::warn!(%error, "steps left running could not be marked stopped");
        }
        let error = ended.map(|(failure, error)| {
            *self.0.failure.lock().unwrap_or_else(|p| p.into_inner()) = Some(failure);
            error
        });
        {
            let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
            state.native_continuity = super::super::NativeContinuity::ReconnectOnly;
            stop_snapshot_subagents(&mut state);
            stop_snapshot_steps(&mut state);
            if let Some(error) = error {
                state.error = Some(error);
            }
        }
        // A provider that outlived its worker might have consumed its queue.
        // Do not recover the actor's last unconfirmed copy of that input.
        self.0.provider_stopped.store(true, Ordering::Release);
        self.0.completed.store(true, Ordering::Release);
        self.0.native_exit_pending.store(false, Ordering::Release);
        // As after the worker's own exit: whoever read the chat before those
        // flags reads it once more.
        let generation = {
            let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
            state.generation += 1;
            state.generation
        };
        drop(worker);
        (self.0.notify)(Update::Observed { generation });
        if self.0.visible.load(Ordering::Acquire) {
            (self.0.notify)(Update::Presentation);
        }
    }

    /// Releases, off this thread, the exact holder left by a server that ended
    /// after its connection was lost. The release holds the worker's lock, so
    /// an explicit Close waits for it and settling again doesn't. Answers
    /// whether a release was started; after a few that fail, the holder is
    /// left to Close.
    #[cfg(target_os = "linux")]
    fn release_left_holder(&self, owner: super::super::native_holder::Detached) -> bool {
        const ATTEMPTS: u8 = 3;
        let attempts = &self.0.holder_releases;
        if attempts.load(Ordering::Acquire) >= ATTEMPTS {
            return false;
        }
        attempts.fetch_add(1, Ordering::AcqRel);
        let handle = self.clone();
        std::thread::Builder::new()
            .name("cagents-holder-release".into())
            .spawn(move || {
                let worker = handle.0.worker.lock().unwrap_or_else(|p| p.into_inner());
                // Closed, or handed to an update, in the meantime.
                if !handle.native_exit_pending() {
                    return;
                }
                // The holder takes its note of the end along.
                let ended = owner.exit_reports();
                match owner.close_with(
                    handle.0.retain_cleanup_receipt.load(Ordering::Acquire),
                    handle.0.detached_work.after_exit(),
                ) {
                    // Its answer settles the chat, also where work it spared
                    // runs on. That can be used only once.
                    Ok(()) => {
                        handle.publish_lost_exit(worker, Some(ended));
                        crate::daemon::wake();
                    }
                    Err(error) => {
                        drop(worker);
                        tracing::warn!(%error, "could not release the holder of a server that ended");
                    }
                }
            })
            .is_ok()
    }

    pub(super) fn exited_recovery_queue(&self) -> Option<Arc<[super::super::QueuedMessage]>> {
        self.0
            .exited_recovery_queue
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub(super) fn read_carried_limit_queue(
        &self,
    ) -> Result<Vec<super::super::QueuedMessage>, String> {
        let messages = self
            .exited_recovery_queue()
            .ok_or_else(|| "The closed provider did not preserve its held queue".to_owned())?
            .to_vec();
        if messages.is_empty() {
            return Err("The closed provider preserved an empty held queue".into());
        }
        if !messages.iter().all(|message| message.editable) {
            return Err("The closed provider preserved only a shortened queue preview".into());
        }
        Ok(messages)
    }

    pub(super) fn clear_exited_recovery_queue(&self) {
        *self
            .0
            .exited_recovery_queue
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
    }

    pub(super) fn stopped_mode_settled(&self) -> bool {
        // Read last, and here rather than as the actor ends: a mode can be
        // refused until the chat is started again.
        self.is_completed()
            && self.0.stopped_mode_settled.load(Ordering::Acquire)
            && !self.0.mode_refused.load(Ordering::Acquire)
    }

    pub(super) fn mode_tells_all(&self) -> bool {
        self.0.mode_tells_all.load(Ordering::Acquire)
    }

    pub(super) fn unanswered_permission_mode(&self) -> Option<String> {
        self.0
            .unanswered_mode
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub(super) fn ended_by_itself(&self) -> bool {
        self.is_completed()
            && !self.0.stop.load(Ordering::Acquire)
            && !self.0.provider_parked.load(Ordering::Acquire)
    }

    pub(super) fn may_begin_when_reopened(&self) -> bool {
        // Read first: it ends only once the other is set.
        #[cfg(target_os = "linux")]
        let settling = self.native_exit_pending();
        #[cfg(not(target_os = "linux"))]
        let settling = false;
        (settling || self.0.server_gone.load(Ordering::Acquire))
            && self.0.may_begin.load(Ordering::Acquire)
    }

    pub(super) fn stopped_claude_settings(
        &self,
    ) -> Option<super::super::protocol::claude::ResumeSettings> {
        self.0
            .stopped_continuity
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .claude_settings()
    }
    /// None too where the provider ended in a mode it had not confirmed.
    pub(super) fn stopped_antigravity_settings(
        &self,
    ) -> Option<super::super::protocol::acp::antigravity::ResumeSettings> {
        let policy = self
            .0
            .stopped_continuity
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .antigravity_policy()?;
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        Some(super::super::protocol::acp::antigravity::ResumeSettings {
            policy,
            model: state.selected_model.clone(),
            reasoning: state.reasoning.clone(),
        })
    }
    /// Whether the provider runs under permission rules of its own, which it
    /// can be started with again, rather than under the account's.
    pub(super) fn preserves_tool_rules(&self) -> bool {
        self.0
            .provider_policy
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .antigravity_startup
            .as_ref()
            .is_some_and(|policy| policy.preserves_tool_rules())
    }
    /// When the latest turn and its delegated work finished, in daemon Unix
    /// milliseconds; absent while a turn runs or before the first one ends.
    /// Like [`Self::failure`], this reads no transcript.
    pub fn finished_at(&self) -> Option<u64> {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .finished_at
    }
    /// The recorded failure, without rebuilding the transcript window. Restore polls
    /// this; it must never pay for a multi-megabyte snapshot.
    pub fn failure(&self) -> Option<String> {
        if let Some(error) = self
            .0
            .failure
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
        {
            return Some(error);
        }
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .error
            .clone()
    }
    pub(crate) fn history_is_covered_by(&self, reloaded: &Store) -> Result<bool, String> {
        self.0
            .store
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_covered_by(reloaded)
    }

    pub(crate) fn is_read_only_history(&self) -> bool {
        self.0.history_only
    }

    pub fn owns_work(&self) -> bool {
        !self.0.history_only
            && (!self.is_completed()
                || self
                    .0
                    .failure
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .is_some())
    }
    /// What the conversation is doing, read without loading its transcript.
    pub(crate) fn activity(&self) -> crate::agent::ActivityState {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .activity()
    }

    /// [`Self::activity`], with what goes on for an agent that does nothing
    /// itself, sampled together.
    pub(crate) fn status(
        &self,
    ) -> (
        crate::agent::ActivityState,
        Option<crate::agent::background::Background>,
    ) {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        (state.activity(), state.background())
    }

    /// Whether the conversation's own turn is under way or awaiting the user,
    /// apart from its background children: the states in which it takes no
    /// prompt.
    pub(crate) fn turn_accepted(&self) -> bool {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .turn_accepted()
    }

    /// Update preflights need activity without loading the transcript window.
    pub(crate) fn update_activity(&self) -> (bool, bool) {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        (state.holds_work(), state.ready)
    }
    /// How many turns the conversation has started.
    pub(crate) fn turn_generation(&self) -> u64 {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .turn_generation
    }

    /// The conversation's current turn generation, whether cagents started
    /// it on schedule, and whether it is still running, sampled atomically.
    pub(crate) fn turn_state(&self) -> TurnState {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        let idle = accepts_prompt(&state) && self.can_admit_work();
        TurnState {
            generation: state.turn_generation,
            scheduled: Some(state.scheduled_turn),
            running: !self.is_completed() && !idle,
            outcome: state.turn_outcome,
        }
    }

    /// Whether the conversation would take a prompt now without interrupting
    /// a turn or passing over a question it put to the user.
    pub(crate) fn is_idle(&self) -> bool {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        accepts_prompt(&state) && self.can_admit_work()
    }

    pub(super) fn can_admit_work(&self) -> bool {
        !self.is_completed()
            && !self.0.draining.load(Ordering::Acquire)
            && !self.0.compaction_pending.load(Ordering::Acquire)
    }
    /// [`Self::is_idle`], and the provider holds nothing the person queued:
    /// whether the courier may start a turn now.
    pub(crate) fn takes_courier(&self) -> bool {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        accepts_courier(&state) && self.can_admit_work()
    }
    /// Whether the adapter currently holds locally buffered user messages
    /// solely because of a usage limit.
    pub(crate) fn limit_held_queue(&self) -> bool {
        self.0.limit_held_queue.load(Ordering::Acquire)
    }
    /// [`Self::takes_courier`], or the conversation is idle and ready with a
    /// queue held solely for a usage limit so a limit move may carry it on.
    pub(crate) fn takes_courier_for_limit_move(&self) -> bool {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        accepts_prompt(&state)
            && self.can_admit_work()
            && (state.queued_messages.is_empty() || self.limit_held_queue())
    }
    /// See [`Handle::courier_entry`](handle::Handle::courier_entry).
    pub(crate) fn courier_entry(&self) -> Option<CourierEntry> {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        if !self.can_admit_work() {
            None
        } else if accepts_courier(&state) {
            Some(CourierEntry::Prompt)
        } else {
            self.courier_steerable().then_some(CourierEntry::Steer)
        }
    }

    /// Whether the actor last published that the courier may steer.
    pub(crate) fn courier_steerable(&self) -> bool {
        self.0.courier_steering.now.load(Ordering::Acquire)
    }
    /// See [`Handle::takes_courier_steers`](handle::Handle::takes_courier_steers).
    pub(crate) fn takes_courier_steers(&self) -> bool {
        self.0.courier_steering.turns.load(Ordering::Acquire) && self.can_admit_work()
    }
    /// Pending questions and approvals, read without loading the transcript.
    pub(crate) fn requests(&self) -> Vec<super::super::Request> {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .open_requests()
            .to_vec()
    }
    pub(crate) fn work_hold(&self) -> super::super::WorkHold {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .work_hold()
    }
    /// Provider-confirmed model status without hydrating the transcript.
    pub(crate) fn active_model(&self) -> (u64, Option<super::super::ActiveModel>) {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        (state.active_model_revision, state.active_model.clone())
    }
    /// What the runtime observed of the conversation's prompt cache.
    pub(crate) fn prompt_cache(&self) -> crate::chat::prompt_cache::Activity {
        self.0.prompt_cache.activity()
    }
    /// The conversation's context as of its latest usage reading.
    pub(crate) fn context_tokens(&self) -> u64 {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .usage
            .context_tokens
    }
    /// How the provider addresses this conversation's subagents, where that
    /// is not by the IDs its snapshot lists them under.
    pub(crate) fn agent_addresses(&self) -> Vec<AgentAddress> {
        self.0.agent_addresses.list()
    }
    pub(crate) fn background_subagents(&self) -> Vec<String> {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        state
            .subagents
            .iter()
            .filter(|agent| agent.background && agent.is_live())
            .map(|agent| agent.id.clone())
            .collect()
    }

    /// See [`Handle::stops_schedule`].
    pub(crate) fn stops_schedule(&self) -> bool {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .capabilities
            .stops_schedule
    }

    /// See [`Handle::show_settled_schedule`].
    pub(crate) fn show_settled_schedule(&self, schedule: super::super::Schedule) -> bool {
        if !self.is_completed() {
            return false;
        }
        let (generation, outline) = {
            let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
            if !state.capabilities.stops_schedule {
                return false;
            }
            if state.schedule == schedule {
                return true;
            }
            state.schedule = schedule;
            state.generation += 1;
            (state.generation, state.schedule.outline())
        };
        (self.0.notify)(Update::Observed { generation });
        // A window learns of it for every chat it holds, as it does of a
        // running conversation's.
        (self.0.notify)(Update::Schedule {
            generation,
            schedule: outline,
        });
        true
    }

    /// See [`Handle::schedule_outline`].
    pub(crate) fn schedule_outline(&self) -> super::super::Schedule {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .schedule
            .outline()
    }

    /// Until when what the provider scheduled may still start a turn; see
    /// [`super::super::Schedule::pending_until`].
    pub(crate) fn schedule_pending_until(&self) -> Option<u64> {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .schedule
            .pending_until()
    }

    /// See [`super::super::Snapshot::background_tasks`].
    pub(crate) fn background_tasks(&self) -> usize {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .background_tasks
    }

    /// See [`super::super::Snapshot::latest`].
    pub(crate) fn latest(&self) -> Arc<super::super::latest::Latest> {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .latest
            .clone()
    }
    /// See [`super::super::Snapshot::background_commands`].
    pub(crate) fn background_commands(&self) -> Vec<String> {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .background_commands
            .clone()
    }

    /// See [`super::super::Snapshot::worked_at_exit`].
    pub(crate) fn worked_at_exit(&self) -> Option<bool> {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .worked_at_exit
    }

    pub(crate) fn background_stops(&self) -> super::super::BackgroundStops {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        super::super::BackgroundStops::of(&state)
    }

    pub(crate) fn interrupt_subagents(&self) -> Vec<String> {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        state
            .subagents
            .iter()
            .filter(|agent| agent.stopped_by_interrupt(&state.capabilities))
            .map(|agent| agent.id.clone())
            .collect()
    }
    /// A coherent resident naming projection. Never opens the transcript Store,
    /// pages history or touches the filesystem; safe at host admission points.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn conversation_title(
        &self,
    ) -> Result<(Option<String>, Option<String>), TitleUnavailable> {
        self.conversation_naming()
            .map(|naming| (naming.session, naming.provider))
    }

    pub(crate) fn conversation_naming(&self) -> Result<ConversationNaming, TitleUnavailable> {
        let state = self.0.state.try_lock().map_err(|error| match error {
            std::sync::TryLockError::WouldBlock => TitleUnavailable::Busy,
            std::sync::TryLockError::Poisoned(_) => TitleUnavailable::Poisoned,
        })?;
        Ok(ConversationNaming::of(&state))
    }

    /// What the conversation is called, read without loading the transcript.
    pub(crate) fn title(&self) -> Option<String> {
        let naming =
            ConversationNaming::of(&self.0.state.lock().unwrap_or_else(|p| p.into_inner()));
        naming.title().map(|(title, _)| title)
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn resource_lifetime(&self) -> impl Fn() -> bool + use<> {
        let inner = Arc::downgrade(&self.0);
        move || inner.upgrade().is_some()
    }
    pub(crate) fn commit_native_installation(&self) {
        self.0.native_installed.store(true, Ordering::Release);
        #[cfg(target_os = "linux")]
        if self.native_exit_pending() {
            crate::daemon::wake();
        }
    }

    pub(crate) fn native_continuity(&self) -> super::super::NativeContinuity {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .native_continuity
            .clone()
    }

    pub(crate) fn preserve_for_restart(&self) -> Result<(), String> {
        if !matches!(
            self.native_continuity(),
            super::super::NativeContinuity::Durable { .. }
        ) {
            return Err("This native provider has no verified durable owner".into());
        }
        if self.0.completed.load(Ordering::Acquire)
            && (self
                .0
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .provider_parked
                || self.0.release_native.load(Ordering::Acquire))
        {
            // A timed park or an explicit close settled the provider, but the
            // worker can still be publishing that fact. Join it before handing
            // the chat over.
            return self.close_inner(true);
        }
        if self.0.release_native.load(Ordering::Acquire) {
            return Err("Native provider has already been explicitly closed".into());
        }
        self.0.preserve_native.store(true, Ordering::Release);
        self.close_inner(true)
    }

    pub(crate) fn close_for_resume(&self) -> Result<(), String> {
        if matches!(
            self.native_continuity(),
            super::super::NativeContinuity::Durable { .. }
        ) {
            self.0.retain_cleanup_receipt.store(true, Ordering::Release);
        }
        self.close()
    }

    /// Decides, before the close, whether it leaves running the work the
    /// provider had already detached from itself. See [`DetachedWork`].
    pub(crate) fn decide_detached_work(&self, detached: DetachedWork) {
        self.0.detached_work.decide(detached);
    }

    /// See [`super::Handle::decide_close_cause`].
    pub(crate) fn decide_close_cause(&self, by: crate::chat::StopCause) {
        *self.0.close_cause.lock().unwrap_or_else(|p| p.into_inner()) = Some(by);
    }

    /// Whether teardown found the provider killed by something outside
    /// cagents. Known once the provider's teardown has run.
    pub(crate) fn provider_was_force_stopped(&self) -> bool {
        self.0.detached_work.was_force_stopped()
    }

    pub(super) fn detached_cleanup_proved(&self) -> bool {
        #[cfg(target_os = "linux")]
        return true;
        #[cfg(target_os = "macos")]
        return self
            .0
            .completed_descendants
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_mut()
            .is_some_and(|tracker| tracker.prove_empty());
    }

    #[cfg(target_os = "macos")]
    pub(super) fn stop_observed_detached(&self) -> Result<(), String> {
        let mut completed = self
            .0
            .completed_descendants
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        match &mut *completed {
            Some(tracker) => tracker
                .stop_known(Duration::from_secs(2))
                .map_err(|error| error.to_string()),
            None => Ok(()),
        }
    }

    pub fn close(&self) -> Result<(), String> {
        if self.0.native_installed.load(Ordering::Acquire) {
            self.0.release_native.store(true, Ordering::Release);
        }
        self.close_inner(false)
    }

    pub(super) fn request_stop(&self) {
        self.0.stop.store(true, Ordering::Release);
        self.wake();
    }

    pub(super) fn close_inner(&self, preserving: bool) -> Result<(), String> {
        self.request_stop();
        // Serialize explicit closes through the join. A protocol failure is
        // still useful diagnostic history, but it must not prevent retiring an
        // actor whose process teardown has subsequently completed.
        let mut worker = self.0.worker.lock().unwrap_or_else(|p| p.into_inner());
        const PANICKED: &str =
            "Native chat worker did not shut down cleanly; provider state is unconfirmed";
        if worker
            .thread
            .take()
            .is_some_and(|worker| worker.join().is_err())
        {
            if self.0.history_only {
                // It had no provider to be unsure of, and it has ended. Its
                // body reported the panic.
                self.0.completed.store(true, Ordering::Release);
            } else {
                worker.panicked = true;
                self.0.provider_stopped.store(false, Ordering::Release);
                self.0.completed.store(false, Ordering::Release);
                *self.0.failure.lock().unwrap_or_else(|p| p.into_inner()) = Some(PANICKED.into());
            }
        }
        // A final callback can panic even after the worker put back a holder
        // for Close. Still close that exact holder, but a receipt can never
        // undo the failed join, including on a later retry.
        let panicked = worker.panicked;
        let holder_error = |error: String| {
            if panicked {
                format!("{PANICKED}. {error}")
            } else {
                error
            }
        };
        let parked_generation = {
            let mut retained = self
                .0
                .retained_native
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(holder) = retained.as_mut() {
                let parked = holder.codex_park_pending()
                    && self.0.detached_work.holder() == DetachedWork::Spare;
                self.0
                    .detached_work
                    .close_holder(
                        holder,
                        self.0.retain_cleanup_receipt.load(Ordering::Acquire),
                        None,
                    )
                    .map_err(holder_error)?;
                retained.take();
                let generation = (parked && !panicked).then(|| {
                    // The actor has already exited. Publish its parked
                    // presentation once the retained receipt proves teardown.
                    self.0
                        .failure
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .take();
                    let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
                    state.provider_parked = true;
                    state.generation += 1;
                    state.generation
                });
                if !panicked {
                    self.0.provider_stopped.store(true, Ordering::Release);
                    self.0.completed.store(true, Ordering::Release);
                }
                generation
            } else {
                None
            }
        };
        if !preserving && self.0.native_installed.load(Ordering::Acquire) {
            let mut detached = self
                .0
                .detached_native
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(owner) = detached.as_ref() {
                owner
                    .close_with(
                        self.0.retain_cleanup_receipt.load(Ordering::Acquire),
                        self.0.detached_work.holder(),
                    )
                    .map_err(holder_error)?;
                detached.take();
                if !panicked {
                    self.0.provider_stopped.store(true, Ordering::Release);
                }
            }
        }
        if let Some(generation) = parked_generation {
            drop(worker);
            (self.0.notify)(Update::Observed { generation });
            if self.0.visible.load(Ordering::Acquire) {
                (self.0.notify)(Update::Presentation);
            }
        }
        // Failed holder RPCs returned above. Those remain pending for a
        // retry. A joined worker with no holder left cannot be retried,
        // even if it could not confirm direct process cleanup.
        let completed = !panicked && self.is_completed();
        if let Some(ready) = &self.0.ready {
            ready.settled(completed);
        }
        if panicked {
            return Err(PANICKED.into());
        }
        if completed {
            return Ok(());
        }
        match self
            .0
            .failure
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
        {
            Some(error) => Err(error),
            None => {
                Err("Native chat teardown did not complete; provider state is unconfirmed".into())
            }
        }
    }
}

pub(super) fn resolve_retained_launch_scope(
    provider: crate::agent::Provider,
    spec: &ProcessSpec,
) -> Result<Option<crate::account::scope::LaunchAccountScope>, String> {
    if !super::retained_actor::transport::supports_retained_json_lines(provider) {
        return Err("Retained stream actors require a JSON-lines chat provider".into());
    }
    match crate::account::scope::LaunchAccountScope::resolve(
        provider,
        &spec.working_directory,
        &spec.arguments,
        |name| spec.environment.get(name).map(std::ffi::OsString::from),
    ) {
        Ok(scope) => Ok(Some(scope)),
        // Omp manages its own account rotation and has no single attested
        // credential-directory scope.
        Err(_) if provider == crate::agent::Provider::Omp => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod retained_scope_tests {
    use super::resolve_retained_launch_scope;
    use crate::agent::Provider;
    use crate::chat::protocol::{ProcessSpec, TransportSpec};
    use std::collections::BTreeMap;

    fn spec_with_env(
        cwd: &std::path::Path,
        env: &[(&str, &str)],
        arguments: &[&str],
    ) -> ProcessSpec {
        ProcessSpec {
            program: "/bin/true".into(),
            arguments: arguments.iter().map(|arg| (*arg).into()).collect(),
            working_directory: cwd.to_path_buf(),
            environment: env
                .iter()
                .map(|(k, v)| ((*k).into(), (*v).into()))
                .collect::<BTreeMap<_, _>>(),
            unset_environment: Default::default(),
            transport: TransportSpec::JsonLines,
            execution: None,
            messages: None,
            followed: false,
            stdout_noise: None,
        }
    }

    #[test]
    fn resolve_retained_launch_scope_supports_all_json_lines_providers() {
        let dir = tempfile::tempdir().unwrap();
        let claude_home = dir.path().join("claude");
        let agy_home = dir.path().join("agy");
        let muse_home = dir.path().join("muse");
        std::fs::create_dir_all(&claude_home).unwrap();
        std::fs::create_dir_all(&agy_home).unwrap();
        std::fs::create_dir_all(&muse_home).unwrap();

        let claude_spec = spec_with_env(
            dir.path(),
            &[("CLAUDE_CONFIG_DIR", claude_home.to_str().unwrap())],
            &[],
        );
        let claude_scope = resolve_retained_launch_scope(Provider::Claude, &claude_spec)
            .unwrap()
            .expect("claude resolves physical scope");
        assert_eq!(claude_scope.provider, Provider::Claude);

        let omp_spec = spec_with_env(dir.path(), &[], &[]);
        assert_eq!(
            resolve_retained_launch_scope(Provider::Omp, &omp_spec).unwrap(),
            None
        );

        let agy_spec = spec_with_env(
            dir.path(),
            &[],
            &[
                crate::agent::antigravity::HOME_OPTION,
                agy_home.to_str().unwrap(),
            ],
        );
        let agy_scope = resolve_retained_launch_scope(Provider::Antigravity, &agy_spec)
            .unwrap()
            .expect("antigravity resolves physical scope");
        assert_eq!(agy_scope.provider, Provider::Antigravity);

        let muse_spec = spec_with_env(
            dir.path(),
            &[("XDG_CONFIG_HOME", muse_home.to_str().unwrap())],
            &[],
        );
        std::fs::create_dir_all(muse_home.join("muse")).unwrap();
        let muse_scope = resolve_retained_launch_scope(Provider::Muse, &muse_spec)
            .unwrap()
            .expect("muse resolves physical scope");
        assert_eq!(muse_scope.provider, Provider::Muse);

        // Codex uses the Unix WebSocket native holder, not retained stream actors.
        let codex_spec = spec_with_env(dir.path(), &[], &[]);
        assert!(resolve_retained_launch_scope(Provider::Codex, &codex_spec).is_err());
    }
}
