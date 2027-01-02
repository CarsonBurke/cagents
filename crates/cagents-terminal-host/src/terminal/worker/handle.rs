use super::*;

/// Completes a terminal whose program ended while something it started still
/// ran, once that has ended too. Nothing else reports it: the program's own
/// exit is known and its output drained. The checks only read, and stop with
/// the terminal, or once a close has settled it.
fn watch_left_running(terminal: std::sync::Weak<HandleInner>) {
    let awaiting = |terminal: &std::sync::Weak<HandleInner>| {
        terminal
            .upgrade()
            .map(|inner| TerminalHandle { inner })
            .filter(TerminalHandle::awaiting_natural_cleanup)
    };
    if awaiting(&terminal).is_none() {
        return;
    }
    let started = thread::Builder::new()
        .name("terminal-left-running".into())
        .spawn(move || {
            let mut wait = LEFT_RUNNING_CHECK;
            loop {
                thread::sleep(wait);
                let Some(handle) = awaiting(&terminal) else {
                    return;
                };
                let _ = handle.confirm_retained_cleanup(Instant::now() + LEFT_RUNNING_CHECK);
                wait = (wait * 2).min(LEFT_RUNNING_CHECK_MAX);
            }
        });
    if let Err(error) = started {
        tracing::warn!(%error, "could not watch what an ended terminal left running");
    }
}

impl TerminalHandle {
    /// The product's [`Self::shutdown_join_budget`], which the fixtures built
    /// to run out a budget keep.
    #[cfg(any(test, feature = "test-support"))]
    pub const SHUTDOWN_TIMEOUT: Duration = WORKER_JOIN_TIMEOUT;
    /// Captured from the authenticated original holder before worker startup;
    /// never rediscovered by a reusable terminal ID.
    pub fn holder_identity(&self) -> Option<&super::super::holder::Record> {
        self.inner.published.holder_identity.get()
    }
    /// Whether the program in this terminal ran before this worker, so that
    /// what was typed there earlier isn't known.
    pub fn was_adopted(&self) -> bool {
        self.inner.published.adopted.load(Ordering::Acquire)
    }
    /// Whether the terminal has been handed every input accepted for it. The
    /// program in it may not have read it yet.
    pub fn input_written(&self) -> bool {
        self.inner.published.input_storage.is_free()
    }
    /// Run this terminal's ordinary shutdown within `budget` instead of the
    /// product's. Set it before shutdown starts.
    #[cfg(test)]
    pub(in crate::terminal) fn set_shutdown_budget_for_test(&self, budget: ShutdownBudget) {
        *self
            .inner
            .published
            .shutdown_budget
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = budget;
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn use_product_shutdown_budget_for_test(&self) {
        self.inner.published.use_product_shutdown_for_test();
    }
    #[cfg(any(test, feature = "test-support"))]
    /// A descriptor that polls readable once the original root exits: its
    /// pidfd on Linux.
    pub fn original_root_pidfd_for_test(&self) -> std::io::Result<File> {
        self.inner
            .published
            .test_input_root_pidfd
            .get()
            .ok_or_else(|| std::io::Error::other("original root pin was not captured"))?
            .exit_readiness()
            .try_clone_to_owned()
            .map(File::from)
    }
    /// PID from the exact root pin retained by the test's input worker.
    #[cfg(all(target_os = "macos", any(test, feature = "test-support")))]
    pub fn original_root_pid_for_test(&self) -> Option<u32> {
        self.inner
            .published
            .test_input_root_pidfd
            .get()
            .map(PinnedProcess::pid)
    }

    /// The original test terminal's executable while its retained pin is live.
    #[cfg(all(target_os = "macos", any(test, feature = "test-support")))]
    pub fn original_root_executable_for_test(&self) -> std::io::Result<PathBuf> {
        self.inner
            .published
            .test_input_root_pidfd
            .get()
            .ok_or_else(|| std::io::Error::other("original root pin was not captured"))?
            .executable()
    }

    /// Physical provenance of the original PTY launch, not caller authority.
    /// A caller must still revalidate its current Host record/source ownership;
    /// these atomic worker checks do not make a source mutation atomic.
    #[cfg(test)]
    pub(crate) fn pinned_launch_directory(
        &self,
    ) -> Result<(crate::agent_execution::DirectoryIdentity, Arc<File>), String> {
        if self.is_completed()
            || self
                .inner
                .published
                .shutdown_requested
                .load(Ordering::Acquire)
        {
            return Err("terminal worker is no longer active".into());
        }
        let ((identity, file), root) = self
            .inner
            .published
            .launch_directory
            .get()
            .ok_or("this terminal holder cannot attest its original launch directory")?;
        // The already-held original root, never a PID lookup. A kernel exit
        // must refuse even before Completed is published.
        if !matches!(root.exited(), Ok(false)) {
            return Err("terminal original root is no longer live or cannot be observed".into());
        }
        holder::checked_launch_directory(*identity, Arc::clone(file))
    }
    pub fn transcript_location(&self) -> Option<crate::model::TranscriptLocationReceipt> {
        self.inner
            .published
            .transcript_location
            .get()
            .map(|location| location.receipt())
    }
    pub fn spawn(
        session: TerminalSession,
        config: TerminalConfig,
        wake: impl Fn(TerminalWake) + Send + Sync + 'static,
    ) -> Result<Self, TerminalStartError> {
        Self::spawn_with_execution(session, config, None, wake)
    }

    /// Only validated checkpoint/holder callers can separate the issued
    /// descriptor from the exact recipe the worker must execute and track.
    pub fn spawn_with_execution(
        session: TerminalSession,
        config: TerminalConfig,
        execution_recipe: Option<LaunchRecipe>,
        wake: impl Fn(TerminalWake) + Send + Sync + 'static,
    ) -> Result<Self, TerminalStartError> {
        Self::spawn_with_execution_installed(session, config, execution_recipe, wake, |_| Ok(()))
    }

    /// HOST installs an independent live custody slot before this method permits
    /// its original thread to prepare or commit adoption. Refusal before that
    /// installation has no adopted owner to unwind.
    pub fn spawn_with_execution_installed(
        session: TerminalSession,
        config: TerminalConfig,
        execution_recipe: Option<LaunchRecipe>,
        wake: impl Fn(TerminalWake) + Send + Sync + 'static,
        install: impl FnOnce(&TerminalHandle) -> Result<(), String>,
    ) -> Result<Self, TerminalStartError> {
        Self::spawn_with_startup(session, config, execution_recipe, wake, install, None)
    }

    /// Install an original holder's worker without admitting PTY effects.
    /// The installed update grants promotion after selecting its exact build.
    pub fn spawn_parked_for_update(
        session: TerminalSession,
        config: TerminalConfig,
        execution_recipe: Option<LaunchRecipe>,
        wake: impl Fn(TerminalWake) + Send + Sync + 'static,
        install: impl FnOnce(&TerminalHandle) -> Result<(), String>,
    ) -> Result<(Self, ParkedTerminalPromotion), TerminalStartError> {
        if config.adoption.is_none() || config.holder_recovery.is_none() {
            return Err(TerminalStartError::Worker(
                "Parking a terminal requires an original registered holder".into(),
            ));
        }
        let (grant, receive_grant) = crossbeam_channel::bounded(1);
        let (report_outcome, outcome) = crossbeam_channel::bounded(1);
        let handle = Self::spawn_with_startup(
            session,
            config,
            execution_recipe,
            wake,
            install,
            Some(WorkerPromotion {
                grant: receive_grant,
                outcome: Some(report_outcome),
            }),
        )?;
        Ok((
            handle,
            ParkedTerminalPromotion {
                grant: Some(grant),
                outcome,
            },
        ))
    }

    pub(super) fn spawn_with_startup(
        session: TerminalSession,
        config: TerminalConfig,
        execution_recipe: Option<LaunchRecipe>,
        wake: impl Fn(TerminalWake) + Send + Sync + 'static,
        install: impl FnOnce(&TerminalHandle) -> Result<(), String>,
        promotion: Option<WorkerPromotion>,
    ) -> Result<Self, TerminalStartError> {
        // Acquire the shared monitor before starting any holder/provider.
        event_notifier().map_err(TerminalStartError::Worker)?;
        super::super::reactor::runtime().map_err(TerminalStartError::Worker)?;
        let (command_tx, command_rx) = command_channel(config.command_capacity);
        // Semantic events are lossless and independent from visual wakes. They
        // are low-volume metadata; an unbounded queue avoids either dropping a
        // terminal exit/error or deadlocking teardown behind the UI receiver.
        let (event_tx, event_rx) = crossbeam_channel::unbounded();
        let mut published = PublishedState::new(config.initially_visible, Arc::new(wake));
        if let Some(execution) = config.adoption.as_deref().and_then(typed::execution_behind) {
            published.execution_instance = execution;
        }
        let published = Arc::new(published);
        // Cleanup capacity/service failure refuses before any actual worker,
        // holder or provider exists. A retired screen does not retain admission.
        let join_owner = joins::JoinOwner::new(
            published.clone(),
            joins::reserve().map_err(TerminalStartError::Worker)?,
        );
        let worker_owner = join_owner.clone();
        let worker_published = Arc::clone(&published);
        let (startup_tx, startup_rx) = std::sync::mpsc::sync_channel(1);
        let (begin, admitted) = crossbeam_channel::bounded(1);
        published
            .startup_unresolved
            .store(config.adoption.is_some(), Ordering::Release);
        published
            .adopted
            .store(config.adoption.is_some(), Ordering::Release);
        published
            .startup_parked
            .store(promotion.is_some(), Ordering::Release);
        let handle = Self {
            inner: Arc::new(HandleInner {
                commands: command_tx,
                events: event_rx,
                published: published.clone(),
                worker: join_owner.clone(),
            }),
        };
        if let Err(error) = install(&handle) {
            published.settle_startup();
            return Err(TerminalStartError::Worker(error));
        }

        let watched = Arc::downgrade(&handle.inner);
        let worker = thread::Builder::new()
            .name(format!("terminal-{:?}", session.id))
            .spawn(move || {
                let _body = joins::BodyCompletion(worker_owner);
                let completion = Arc::clone(&worker_published);
                if admitted.recv().is_err() {
                    completion.settle_startup();
                    completion.mark_completed();
                    return;
                }
                tracing::debug!(target: "cagents::pane_open", stage = "worker_admitted", terminal = %session.id);
                let adopting = config.adoption.is_some();
                let parked = promotion.is_some();
                // Preparation never releases a provisional registered holder.
                // Its original process remains recoverable if setup unwinds.
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    Worker::prepare(session, config, execution_recipe, command_rx, event_tx, worker_published, parked)
                })).unwrap_or_else(|_| Err("Terminal preparation panicked before adoption commit".into()));
                match result {
                    Ok(mut worker) => {
                        if let Some(promotion) = &promotion
                            && (startup_tx.send(Ok(None)).is_err() || promotion.grant.recv().is_err())
                        {
                            // No holder acknowledgement or PTY effect occurred.
                            drop(worker);
                            completion.mark_completed();
                            completion.settle_startup();
                            return;
                        }
                        // Crucially the COMPLETE Worker is outside the unwind
                        // closure. Even a commit/activation panic cannot drop
                        // the original raw queue, reader, master or control.
                        let retained = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            worker.commit_start()
                        })).unwrap_or_else(|_| Some("Adoption commit/activation panicked; complete original Worker retained".into()));
                        if !adopting && let Some(message) = &retained {
                            worker.holder.abort_fresh_start(
                                &worker.child,
                                worker.child_identity.as_ref(),
                                completion.shutdown_budget(),
                            );
                            drop(worker);
                            completion.settle_startup();
                            completion.mark_completed();
                            let _ = startup_tx.send(Err(message.clone()));
                            return;
                        }

                        if let Some(message) = retained {
                            *completion
                                .startup_diagnostic
                                .lock()
                                .unwrap_or_else(|p| p.into_inner()) = Some(message.clone());
                            // A notification callback must not unwind the
                            // complete owner after the holder discarded replay.
                            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                worker.error(
                                    "adoption commit unconfirmed; original output retained",
                                    message.clone(),
                                );
                            }));
                            if let Some(promotion) = promotion {
                                completion.startup_parked.store(false, Ordering::Release);
                                promotion.report(Err(message));
                            } else {
                                let _ = startup_tx.send(Ok(Some(message)));
                            }
                            worker.run_retained_startup();
                        } else {
                            completion.settle_startup();
                            if let Some(promotion) = promotion {
                                promotion.report(Ok(()));
                            } else {
                                let _ = startup_tx.send(Ok(None));
                            }
                            worker.run();
                            watch_left_running(watched);
                        }
                    }
                    Err(error) => {
                        completion.settle_startup();
                        let _ = startup_tx.send(Err(error));
                        completion.mark_completed();
                    }
                }
            })
            .map_err(|error| {
                published.settle_startup();
                TerminalStartError::Worker(error.to_string())
            })?;
        join_owner.install(worker);
        let _ = begin.send(());

        match startup_rx.recv() {
            Ok(Ok(None)) => Ok(handle),
            Ok(Ok(Some(message))) => Err(TerminalStartError::CustodyRetained { handle, message }),
            Ok(Err(error)) => {
                joins::request(&join_owner, true, true);
                let _ = joins::wait_until(
                    &join_owner,
                    Some(std::time::Instant::now() + WORKER_JOIN_TIMEOUT),
                    true,
                );
                Err(TerminalStartError::Worker(error))
            }
            Err(_) if published.startup_unresolved.load(Ordering::Acquire) => {
                Err(TerminalStartError::CustodyRetained {
                    handle,
                    message: "The original startup thread did not report its adoption outcome"
                        .into(),
                })
            }
            Err(_) => {
                joins::request(&join_owner, true, true);
                let _ = joins::wait_until(
                    &join_owner,
                    Some(std::time::Instant::now() + WORKER_JOIN_TIMEOUT),
                    true,
                );
                Err(TerminalStartError::WorkerExited)
            }
        }
    }

    /// A viewport read needing no admission.
    #[cfg(any(test, feature = "test-support"))]
    pub fn viewport_snapshot(
        &self,
        offset: Option<u64>,
        rows: Option<u16>,
        shown: bool,
    ) -> Result<Arc<RenderSnapshot>, String> {
        self.read_viewport(
            ViewportPosition::Absolute(offset),
            rows,
            shown,
            false,
            || (),
        )
    }

    /// `shown` says the host has asked this worker to show the terminal.
    /// Until the worker has published a screen since, what it published is a
    /// hibernation marker, nothing, or the screen from before it was hidden.
    /// Such a read is answered on the worker, after the reveal queued ahead
    /// of it. `share_rows` also allows retaining active rows when several
    /// views are shown.
    /// What `admit` returns is held only while the read is queued to
    /// the worker, not while it waits for the frame.
    pub fn viewport_snapshot_admitted<A>(
        &self,
        anchor: Option<Arc<ViewportAnchor>>,
        rows: Option<u16>,
        shown: bool,
        share_rows: bool,
        admit: impl FnOnce() -> A,
    ) -> Result<Arc<RenderSnapshot>, String> {
        let position = anchor.map_or(ViewportPosition::Absolute(None), ViewportPosition::Anchored);
        self.read_viewport(position, rows, shown, share_rows, admit)
    }

    pub(super) fn read_viewport<A>(
        &self,
        position: ViewportPosition,
        rows: Option<u16>,
        shown: bool,
        share_rows: bool,
        admit: impl FnOnce() -> A,
    ) -> Result<Arc<RenderSnapshot>, String> {
        let published = self.snapshot();
        let drawn = !published.detached && published.rows > 0;
        if !shown && !drawn {
            return Ok(published);
        }
        // A reveal turns `visible` on before its capture is published, and a
        // synchronized update can hold that capture back; until then the
        // published screen is the one from before the terminal was hidden.
        let current = !shown || self.inner.published.presents(&published);
        let default_view = drawn
            && matches!(position, ViewportPosition::Absolute(None))
            && rows.is_none_or(|rows| rows == published.rows)
            && published.scroll.offset == published.scroll.max_offset();
        if current && default_view {
            return Ok(published);
        }
        let (reply, receive) = crossbeam_channel::bounded(1);
        let admission = admit();
        let queued = self.try_command(Command::ReadViewport {
            position,
            rows,
            share_rows,
            reply,
        });
        drop(admission);
        match queued {
            Ok(()) => {}
            // A closed worker shows nothing new: what it left is its screen.
            Err(TerminalSendError::Closed) if !drawn || default_view => {
                return Ok(self.snapshot());
            }
            Err(error) => return Err(error.to_string()),
        }
        match receive.recv_timeout(Duration::from_secs(3)) {
            Ok(result) => result,
            // A completed terminal whose history could not be kept reports
            // that as an event and keeps what it published. Only its archive
            // drops a read unanswered; anything else that does is a failure.
            Err(RecvTimeoutError::Disconnected)
                if !drawn || (default_view && self.inner.published.frozen()) =>
            {
                Ok(self.snapshot())
            }
            Err(error) => Err(error.to_string()),
        }
    }

    pub fn snapshot(&self) -> Arc<RenderSnapshot> {
        self.inner.published.snapshot.load_full()
    }

    /// Builds an anchor and returns the worker generation that bounded it.
    pub fn scroll_viewport_anchor(
        &self,
        previous: Option<&ViewportAnchor>,
        scroll: crate::terminal::ipc::TerminalScroll,
        rows: Option<u16>,
    ) -> (Option<ViewportAnchor>, u64) {
        let snapshot = self.snapshot();
        let maximum = snapshot
            .scroll
            .total
            .saturating_sub(u64::from(rows.unwrap_or(snapshot.rows)));
        // A request based on the last live frame can arrive during archival.
        // Its bounds and coordinate origin must come from the same snapshot.
        let archive_omitted = self
            .inner
            .published
            .archive_viewport
            .get()
            .filter(|archive| snapshot.generation >= archive.generation)
            .map(|archive| archive.omitted);
        (
            ViewportAnchor::for_scroll(previous, scroll, maximum, archive_omitted),
            snapshot.generation,
        )
    }

    pub fn activity(&self) -> Option<TerminalOutputActivity> {
        *self
            .inner
            .published
            .activity
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    pub fn agent_activity(&self) -> Option<crate::agent::Activity> {
        *self
            .inner
            .published
            .agent_activity
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    pub fn observe_agent_process(&self) -> Option<AgentProcess> {
        let (reply, result) = crossbeam_channel::bounded(1);
        let process = self
            .try_command(Command::ObserveAgentProcess(reply))
            .ok()
            .and_then(|()| result.recv_timeout(std::time::Duration::from_secs(3)).ok())
            .flatten();
        if process.is_none() {
            self.invalidate_agent_activity();
        }
        process
    }

    /// Process discovery belongs to the PTY owner, independently of GUI clients.
    pub fn cached_agent_process(&self) -> Option<AgentProcess> {
        self.inner
            .published
            .agent_process
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// The resume hint of the agent this worker sees here, or once that has
    /// left, of the last conversation it was seen in.
    pub fn last_agent_hint(&self) -> LastAgentHint {
        self.inner
            .published
            .last_agent
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .hint(self.is_completed())
    }

    /// Track the current committed terminal request and retain its exit
    /// proof until the broker publishes the settlement or another request.
    pub fn watch_waiting_agent(&self, process: Option<AgentProcessIdentity>) {
        let mut waiting = self
            .inner
            .published
            .waiting_agent
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if waiting.map(WaitingAgent::process) != process {
            *waiting = process.map(WaitingAgent::Watching);
        }
    }

    pub fn exited_waiting_agent(&self) -> Option<AgentProcessIdentity> {
        match *self
            .inner
            .published
            .waiting_agent
            .lock()
            .unwrap_or_else(|p| p.into_inner())
        {
            Some(WaitingAgent::Exited(process)) => Some(process),
            _ => None,
        }
    }

    pub fn set_agent_process_observer(&self, observer: impl Fn() + Send + Sync + 'static) {
        let _ = self.inner.published.agent_observer.set(Arc::new(observer));
        if let Some(observer) = self.inner.published.agent_observer.get() {
            observer();
        }
    }

    pub fn apply_agent_activity(
        &self,
        process: AgentProcess,
        activity: Option<crate::agent::Activity>,
        title: Option<String>,
    ) -> Option<crate::agent::Activity> {
        let (reply, result) = crossbeam_channel::bounded(1);
        let timeout = std::time::Duration::from_secs(3);
        let deadline = std::time::Instant::now() + timeout;
        if self
            .try_command(Command::ApplyAgentActivity {
                process: Box::new(process),
                activity,
                title,
                reply,
                deadline,
            })
            .is_ok()
            && let Ok(activity) = result.recv_deadline(deadline + WORKER_REPLY_GUARD)
        {
            return activity;
        }
        self.invalidate_agent_activity();
        None
    }

    pub(super) fn invalidate_agent_activity(&self) {
        // A failed owner request cannot leave attach descriptors claiming work.
        self.inner.published.set_agent_activity(None);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn spawn_with_wedged_worker_for_test() -> (Self, Sender<()>) {
        Self::spawn_with_blocked_worker_for_test(false)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn spawn_with_panicking_worker_for_test() -> (Self, Sender<()>) {
        Self::spawn_with_blocked_worker_for_test(true)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn spawn_with_blocked_tls_for_test() -> (Self, Sender<()>, Receiver<()>) {
        struct TlsWait {
            blocked: Receiver<()>,
            entered: Sender<()>,
        }
        impl Drop for TlsWait {
            fn drop(&mut self) {
                let _ = self.entered.send(());
                let _ = self.blocked.recv();
            }
        }
        std::thread_local! {
            static BLOCK: RefCell<Option<TlsWait>> = const { RefCell::new(None) };
        }
        let published = Arc::new(PublishedState::new(true, Arc::new(|_| {})));
        // This fixture exists to run out shutdown's budget; the product's
        // keeps that short.
        published.use_product_shutdown_for_test();
        let owner = joins::JoinOwner::new(
            published.clone(),
            joins::reserve().expect("test TLS cleanup admission"),
        );
        let worker_owner = owner.clone();
        let worker_published = published.clone();
        let (commands, inbox) = command_channel(1);
        let (events, event_receiver) = crossbeam_channel::unbounded();
        let (release, blocked) = crossbeam_channel::bounded(1);
        let (entered, observed) = crossbeam_channel::bounded(1);
        let worker = thread::spawn(move || {
            let _body = joins::BodyCompletion(worker_owner);
            let _inbox = inbox;
            let _events = events;
            BLOCK.with(|slot| *slot.borrow_mut() = Some(TlsWait { blocked, entered }));
            // This control models a completed process/body publication, not a
            // real PTY. The OS thread is still alive in its actual TLS destructor.
            worker_published.mark_completed();
        });
        owner.install(worker);
        (
            Self {
                inner: Arc::new(HandleInner {
                    commands,
                    events: event_receiver,
                    published,
                    worker: owner,
                }),
            },
            release,
            observed,
        )
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn spawn_with_blocked_worker_for_test(panic_after_release: bool) -> (Self, Sender<()>) {
        let published = Arc::new(PublishedState::new(true, Arc::new(|_| {})));
        // This fixture exists to run out shutdown's budget; the product's
        // keeps that short.
        published.use_product_shutdown_for_test();
        let owner = joins::JoinOwner::new(
            published.clone(),
            joins::reserve().expect("test worker cleanup admission"),
        );
        let worker_owner = owner.clone();
        let (commands, inbox) = command_channel(1);
        let (events, event_receiver) = crossbeam_channel::unbounded();
        let (release, blocked) = crossbeam_channel::bounded(1);
        let worker = thread::spawn(move || {
            let _body = joins::BodyCompletion(worker_owner);
            let _inbox = inbox;
            let _events = events;
            let _ = blocked.recv();
            assert!(!panic_after_release, "real terminal-worker panic fixture");
        });
        owner.install(worker);
        (
            Self {
                inner: Arc::new(HandleInner {
                    commands,
                    events: event_receiver,
                    published,
                    worker: owner,
                }),
            },
            release,
        )
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn shutdown_requested_for_test(&self) -> bool {
        self.inner
            .published
            .shutdown_requested
            .load(Ordering::Acquire)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn worker_joined_for_test(&self) -> bool {
        self.inner.worker.joined()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn reserved_worker_joins_for_test() -> usize {
        joins::reserved()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn worker_join_capacity_for_test() -> usize {
        joins::CAPACITY
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn spawn_with_missing_exit_report_for_test(session: TerminalSession) -> Self {
        let (commands, receiver) = command_channel(1);
        let (events, event_receiver) = crossbeam_channel::unbounded();
        let published = Arc::new(PublishedState::new(true, Arc::new(|_| {})));
        // This fixture exists to run out shutdown's budget; the product's
        // keeps that short.
        published.use_product_shutdown_for_test();
        let join_owner = joins::JoinOwner::new(
            published.clone(),
            joins::reserve().expect("test worker cleanup admission"),
        );
        let worker_owner = join_owner.clone();
        let worker_published = Arc::clone(&published);
        let (ready, initialized) = crossbeam_channel::bounded(1);
        let worker = thread::spawn(move || {
            let _body = joins::BodyCompletion(worker_owner);
            let mut worker = Worker::start(
                session,
                TerminalConfig::default(),
                None,
                receiver,
                events,
                worker_published,
            )
            .unwrap()
            .0;
            assert!(
                !worker.holder.registered(),
                "failure fixture must not write holder recovery into user state"
            );
            worker.disconnected_exit_report();
            // A timed-out caller sets shutdown; still run cleanup if its
            // readiness receiver disappeared instead of panicking first.
            let _ = ready.send(());
            worker.run();
        });
        join_owner.install(worker);
        if let Err(error) = initialized.recv_timeout(crate::terminal::SPAWN_START_TIMEOUT) {
            published.request_shutdown();
            joins::request(&join_owner, true, true);
            panic!("test terminal initialization did not finish: {error}");
        }
        Self {
            inner: Arc::new(HandleInner {
                commands,
                events: event_receiver,
                published,
                worker: join_owner,
            }),
        }
    }

    /// True after teardown and confirmed process cleanup or committed carry.
    /// Published before the final `Completed` event when an exit is confirmed.
    /// A stopped parser or foreground-process exit alone releases no ownership.
    pub fn is_completed(&self) -> bool {
        self.inner.published.completed.load(Ordering::Acquire)
    }

    /// Published before completion so inventory can read it even before the
    /// daemon processes the accompanying event.
    pub fn completed_without_status(&self) -> Option<&TerminalExit> {
        self.inner.published.completed_without_status.get()
    }

    /// Published before completion for both status-bearing and status-less
    /// exits so projections and SQLite publication observe the exit status
    /// immediately on `is_completed()`.
    pub fn completed_exit(&self) -> Option<&TerminalExit> {
        self.inner.published.completed_exit.get()
    }

    /// A status-less exit can still owe a read-only session cleanup check.
    /// This admits a recheck of the original worker, never a signal to jobs.
    pub fn observed_exit_without_status(&self) -> bool {
        let pending = self
            .inner
            .published
            .retained_holder
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .and_then(|retained| retained.natural_cleanup.as_ref())
            .is_some_and(|cleanup| {
                matches!(cleanup.completion, TerminalEvent::CompletedWithoutStatus)
            });
        pending || self.completed_without_status().is_some()
    }

    /// This worker saw its own root exit, though jobs the root started may
    /// still hold the terminal open. A relaunch is a new worker, so this
    /// never vouches for the root running now.
    pub fn root_exited(&self) -> bool {
        self.inner.published.root_exited.load(Ordering::Acquire)
    }

    /// The root exited and the worker drained its PTY, but the original
    /// process family still needs a read-only cleanup check.
    pub fn awaiting_natural_cleanup(&self) -> bool {
        self.inner
            .published
            .retained_holder
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .is_some_and(|retained| retained.natural_cleanup.is_some())
    }

    /// Notify the daemon when this exact worker releases its process ownership.
    /// The observer runs once, including when completion beat registration.
    /// It can run on the worker thread or immediately on this caller.
    pub fn observe_completion(&self, notify: impl FnOnce() + Send + 'static) {
        let mut observer = self
            .inner
            .published
            .completion_observer
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if self.is_completed() {
            drop(observer);
            notify();
        } else {
            assert!(
                observer.is_none(),
                "terminal completion already has an observer"
            );
            *observer = Some(Box::new(notify));
        }
    }

    pub fn same_worker(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    /// Names what this terminal runs, alike for every daemon that takes it up
    /// after this one.
    pub fn execution_instance(&self) -> uuid::Uuid {
        self.inner.published.execution_instance
    }

    pub fn begin_completed_retirement(&self) -> Result<(), &'static str> {
        if !self.is_completed() {
            return Err("The original terminal has not completed");
        }
        self.request_shutdown();
        // The already-joined fast path need not enqueue another lane task.
        crate::daemon::wake();
        Ok(())
    }

    pub fn completed_retirement(
        &self,
        source: &TerminalSession,
        proof: &crate::model::HostSessionProof,
    ) -> TerminalRetirement {
        self.completed_retirement_observing(source, proof, PinnedProcess::exited)
    }

    /// An explicit Close can wait for its own release to settle, and for the
    /// exact holder to finish publishing its receipt, within the request's
    /// existing deadline.
    pub fn completed_retirement_until(
        &self,
        source: &TerminalSession,
        proof: &crate::model::HostSessionProof,
        deadline: Instant,
    ) -> TerminalRetirement {
        self.inner.worker.wait_retirement_ready(deadline);
        self.completed_retirement_observing(source, proof, |original| {
            original.wait_for_exit_until(deadline)
        })
    }

    pub(super) fn completed_retirement_observing(
        &self,
        source: &TerminalSession,
        proof: &crate::model::HostSessionProof,
        observe_exit: impl FnOnce(&PinnedProcess) -> std::io::Result<bool>,
    ) -> TerminalRetirement {
        match self.inner.worker.retirement_ready() {
            Err(error) => return TerminalRetirement::Retained(error.into()),
            Ok(false) => return TerminalRetirement::Pending,
            Ok(true) => {}
        }
        if !self.is_completed() {
            return TerminalRetirement::Retained(
                "Original terminal cleanup remains unconfirmed".into(),
            );
        }
        let Some(original) = self.inner.published.original_holder_process.get() else {
            return TerminalRetirement::Retained(
                "Original holder process evidence is unavailable".into(),
            );
        };
        // The held pin cannot observe a reused numeric PID. Keep it alive
        // through the daemon's wait when an adopted or fsyncing holder remains.
        match observe_exit(original) {
            Ok(false) => TerminalRetirement::WaitingForHolder(Arc::clone(original)),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {
                TerminalRetirement::WaitingForHolder(Arc::clone(original))
            }
            Ok(true) => {
                if let Some(record) = self.holder_identity() {
                    let proof_matches = source.id == record.terminal
                        && source.continuity.live_proof().is_some_and(|issued| {
                            issued.is_complete() && issued.boot_id == record.boot
                        })
                        && record.boot == proof.boot_id
                        && (record.application == crate::instance::APPLICATION_ID
                            || self
                                .inner
                                .published
                                .original_holder_role
                                .get()
                                .is_some_and(|role| role.matches(record, proof)));
                    if self.completed_without_status().is_some() {
                        // This exact worker observed both process pins and
                        // confirmed terminal cleanup. The dead holder cannot
                        // write a receipt. This proof lives only on the handle.
                        if !proof_matches {
                            return TerminalRetirement::Retained(
                                "The terminal cleanup proof does not match this source".into(),
                            );
                        }
                        return match super::super::holder::cleanup::retire_lost_discovery(
                            record, proof,
                        ) {
                            Ok(()) => TerminalRetirement::Released,
                            Err(error) => TerminalRetirement::Retained(error),
                        };
                    }
                    match super::super::holder::cleanup::confirmed_with_role(
                        source,
                        record,
                        proof,
                        self.inner.published.original_holder_role.get(),
                    ) {
                        Ok(true) => TerminalRetirement::Released,
                        Ok(false) => {
                            // Once the exact pinned holder has exited, its
                            // stale discovery record (if any) is retired, and
                            // no receipt file exists, the dead holder can never
                            // publish one.
                            if proof_matches {
                                use super::super::holder::cleanup;
                                match cleanup::dead_holder_missing_receipt_settled(
                                    record,
                                    proof,
                                    self.inner.published.original_holder_role.get(),
                                ) {
                                    Ok(true) => return TerminalRetirement::Released,
                                    Ok(false) => {}
                                    Err(error) => return TerminalRetirement::Retained(error),
                                }
                            }
                            TerminalRetirement::Retained(
                                "The exact original holder cleanup receipt is unavailable".into(),
                            )
                        }
                        Err(error) => TerminalRetirement::Retained(error),
                    }
                } else {
                    TerminalRetirement::Released
                }
            }
            _ => TerminalRetirement::Retained("Original holder exit could not be observed".into()),
        }
    }

    pub fn downgrade(&self) -> WeakTerminalHandle {
        WeakTerminalHandle {
            inner: Arc::downgrade(&self.inner),
        }
    }

    pub fn generation(&self) -> u64 {
        self.inner
            .published
            .published_generation
            .load(Ordering::Acquire)
    }

    /// Acknowledges a delivered redraw edge after observing its snapshot.
    /// Call this even if the card became hidden before the edge was handled;
    /// the client calls it after drawing.
    pub fn acknowledge_redraw(&self, observed_generation: u64) {
        self.inner.published.acknowledge(observed_generation);
    }

    /// Install the host's lightweight observer before arming a subscription.
    pub fn set_output_observer(&self, observer: impl Fn(u64) + Send + Sync + 'static) {
        let _ = self.inner.published.output_observer.set(Arc::new(observer));
    }

    /// Arm one output edge and return its history boundary atomically with PTY
    /// activity publication. Captures and redraw credit are deliberately unrelated.
    pub fn observe_next_output(&self) -> u64 {
        let published = &self.inner.published;
        let activity = published
            .activity
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        published.output_armed.store(true, Ordering::Release);
        activity.map_or(0, |fact| fact.sequence)
    }

    pub fn stop_observing_output(&self) {
        self.inner
            .published
            .output_armed
            .store(false, Ordering::Release);
    }

    pub fn events(&self) -> Receiver<TerminalEvent> {
        self.inner.events.clone()
    }

    /// Transfers this worker's semantic stream to a shared off-thread observer.
    /// Install once the Host record is published. Startup events are replayed
    /// before subsequent events, including an already-completed worker's tail.
    pub fn set_event_observer(
        &self,
        observer: impl Fn(&TerminalHandle, TerminalEvent) + Send + Sync + 'static,
    ) {
        let handle = Arc::downgrade(&self.inner);
        let observer: Arc<ArchiveObserver> = Arc::new(move |event| {
            if let Some(inner) = handle.upgrade() {
                observer(&TerminalHandle { inner }, event);
            }
        });
        let mut current = self
            .inner
            .published
            .event_observer
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        for event in self.inner.events.try_iter() {
            let observer = Arc::clone(&observer);
            notify_archived(move || observer(event));
        }
        *current = Some(observer);
    }

    /// What this terminal runs, and what it knows of `writer`, which keeps no
    /// input below `first`.
    pub fn begin_typing(&self, writer: Uuid, first: u64) -> Result<TypingReply, TerminalSendError> {
        let ledger = self.ledger()?;
        Ok(TypingReply {
            execution: ledger.execution(),
            taken: true,
            known: ledger.begin(writer, first)?,
        })
    }

    /// The right to type the input of this number, unless it was taken before
    /// or can't be yet.
    pub fn claim_input(&self, number: InputNumber) -> Result<Claimed<'_>, TerminalSendError> {
        self.ledger()?.claim(number)
    }

    pub fn type_in(
        &self,
        input: TypedInput,
        claim: InputClaim<'_>,
    ) -> Result<(), TerminalSendError> {
        let interrupts = input.is_interrupt();
        let typed = claim.typed.as_ref();
        if interrupts && typed.is_some_and(|typed| typed.is_torn()) {
            // The program may have it, and can take a second one as the wish
            // to end it.
            return Ok(());
        }
        let sent = self.try_numbered(self.typed_command(input), typed.cloned());
        match typed {
            Some(typed) if sent.is_err() => typed.refuse(),
            Some(typed) if interrupts => typed.overtake(),
            _ => {}
        }
        sent
    }

    /// What this terminal runs, and what it knows of `writer`.
    pub fn typing(&self, writer: Uuid) -> Result<TypingReply, TerminalSendError> {
        let ledger = self.ledger()?;
        Ok(TypingReply {
            execution: ledger.execution(),
            taken: true,
            known: ledger.known(writer),
        })
    }

    fn ledger(&self) -> Result<&Arc<typed::Ledger>, TerminalSendError> {
        self.inner
            .published
            .typed
            .get()
            .ok_or(TerminalSendError::Closed)
    }

    fn typed_command(&self, input: TypedInput) -> Command {
        let interrupts = input.is_interrupt();
        match input {
            TypedInput::Bytes(_) if interrupts => Command::Interrupt(None),
            TypedInput::Bytes(bytes) => Command::Input(bytes),
            TypedInput::Paste { text, origin } => Command::Paste(text, origin),
            TypedInput::Key(key) if interrupts => Command::Interrupt(Some(key)),
            TypedInput::Key(mut key) => {
                // Associated text belongs to a down/repeat, never to physical
                // cleanup. Normalize before reserving or publishing the
                // release admission.
                if key.action == KeyAction::Release {
                    key.text = None;
                }
                Command::Key(key)
            }
            TypedInput::Mouse(mouse) => Command::Mouse(mouse),
            TypedInput::HeldKey(mut key) => {
                key.action = KeyAction::Release;
                key.text = None;
                // A repeat since then is a press of this daemon's own.
                if self.is_held(admission::Identity::key(&key)) {
                    Command::Key(key)
                } else {
                    Command::OwedRelease(input_queue::Release::Key(key))
                }
            }
            TypedInput::HeldButton(mut mouse) => {
                mouse.action = MouseAction::Release;
                match mouse.button {
                    Some(button) if !self.is_held(admission::Identity::Mouse(button)) => {
                        Command::OwedRelease(input_queue::Release::Mouse(mouse))
                    }
                    _ => Command::Mouse(mouse),
                }
            }
        }
    }

    fn is_held(&self, identity: admission::Identity) -> bool {
        self.inner.published.cleanup_pool.find(identity).is_some()
    }

    pub fn input(&self, bytes: impl Into<Vec<u8>>) -> Result<(), TerminalSendError> {
        self.type_in(TypedInput::Bytes(bytes.into()), InputClaim::default())
    }

    pub fn paste(
        &self,
        text: impl Into<String>,
        origin: PasteOrigin,
    ) -> Result<(), TerminalSendError> {
        let text = text.into();
        self.type_in(TypedInput::Paste { text, origin }, InputClaim::default())
    }

    pub fn key(&self, key: KeyInput) -> Result<(), TerminalSendError> {
        self.type_in(TypedInput::Key(key), InputClaim::default())
    }

    pub fn mouse(&self, mouse: MouseInput) -> Result<(), TerminalSendError> {
        self.type_in(TypedInput::Mouse(mouse), InputClaim::default())
    }

    pub fn focus(&self, focused: bool) -> Result<(), TerminalSendError> {
        self.try_command(Command::Focus(focused))
    }

    pub fn resize(&self, size: TerminalSize) -> Result<(), TerminalSendError> {
        self.try_command(Command::Resize(size))
    }

    pub fn scroll_lines(&self, delta: isize) -> Result<(), TerminalSendError> {
        self.try_command(Command::Scroll(ScrollCommand::Delta(delta)))
    }

    pub fn scroll_to_top(&self) -> Result<(), TerminalSendError> {
        self.try_command(Command::Scroll(ScrollCommand::Top))
    }

    pub fn scroll_to_bottom(&self) -> Result<(), TerminalSendError> {
        self.try_command(Command::Scroll(ScrollCommand::Bottom))
    }

    pub fn scroll_to_row(&self, row: usize) -> Result<(), TerminalSendError> {
        self.try_command(Command::Scroll(ScrollCommand::Row(row)))
    }

    pub fn set_theme(
        &self,
        theme: TerminalTheme,
        minimum_contrast: crate::terminal::TerminalMinimumContrast,
    ) -> Result<(), TerminalSendError> {
        self.try_command(Command::SetTheme(theme, minimum_contrast))
    }
    pub fn clear_scrollback(&self) -> Result<(), TerminalSendError> {
        self.try_command(Command::ClearScrollback)
    }
    pub fn copy_selection(
        &self,
        request: uuid::Uuid,
        selection: super::super::SearchMatch,
    ) -> Result<(), TerminalSendError> {
        self.try_command(Command::CopySelection { request, selection })
    }

    pub fn search(
        &self,
        request: u64,
        query: String,
        case_sensitive: bool,
    ) -> Result<(), TerminalSendError> {
        self.search_for(None, request, query, case_sensitive)
    }

    pub fn search_for(
        &self,
        owner: Option<u64>,
        request: u64,
        query: String,
        case_sensitive: bool,
    ) -> Result<(), TerminalSendError> {
        let latest = self.inner.published.prepare_search(owner, request);
        self.try_command(Command::Search {
            owner,
            request,
            query,
            case_sensitive,
            latest,
        })
    }

    #[cfg(test)]
    pub(crate) fn set_archived_event_observer(
        &self,
        observer: impl Fn(&TerminalHandle, TerminalEvent) + Send + Sync + 'static,
    ) {
        let handle = Arc::downgrade(&self.inner);
        let _ = self
            .inner
            .published
            .archive_observer
            .set(Arc::new(move |event| {
                if let Some(inner) = handle.upgrade() {
                    observer(&TerminalHandle { inner }, event);
                }
            }));
    }

    /// Asks the worker to show, hide or hibernate its terminal for the host.
    ///
    /// This cannot be refused. Only the newest request matters, so it
    /// replaces any the worker has not applied yet, and the worker applies it
    /// before the next event it handles, including a command queued after
    /// this call. A worker that has stopped has nothing left to present.
    pub fn set_host_visibility(&self, visibility: super::super::ipc::TerminalVisibility) {
        let visibility = match visibility {
            super::super::ipc::TerminalVisibility::Visible => Visibility::Visible,
            super::super::ipc::TerminalVisibility::Hidden => Visibility::Hidden,
            super::super::ipc::TerminalVisibility::Hibernated => Visibility::Hibernated,
        };
        let published = &self.inner.published;
        // Subscription is observational; it must not activate or parse the
        // parked reader of an unconfirmed original merely to list, inspect or
        // close its owner.
        if self.startup_unresolved() {
            published
                .visible
                .store(visibility == Visibility::Visible, Ordering::Release);
            return;
        }
        if published.shutdown_requested.load(Ordering::Acquire) {
            return;
        }
        // The worker enters archive preparation under this lock and takes
        // any unapplied request with it, so a request is either taken there
        // or applied to the archive here, never lost in between.
        let phase = published.archive.lock().unwrap_or_else(|p| p.into_inner());
        match &*phase {
            ArchivePhase::Live => {
                published.host_visibility.set(visibility);
                // The capture wake also ends the worker's wait; a full slot
                // means a wake is already pending.
                let _ = published.capture_tx.try_send(());
            }
            // Visibility belongs to the retained surface, which needs neither
            // the parser nor history.
            ArchivePhase::Preparing | ArchivePhase::Frozen { .. } => published
                .visible
                .store(visibility == Visibility::Visible, Ordering::Release),
            ArchivePhase::Released => {}
        }
    }

    pub fn hide(&self) -> Result<(), TerminalSendError> {
        self.try_command(Command::Hide)
    }

    pub fn reveal(&self) -> Result<(), TerminalSendError> {
        self.try_command(Command::Reveal)
    }

    pub fn hibernate(&self) -> Result<(), TerminalSendError> {
        self.try_command(Command::Hibernate)
    }

    pub fn restore(&self, visible: bool) -> Result<(), TerminalSendError> {
        self.try_command(Command::Restore { visible })
    }

    /// Resolve fresh foreground evidence on the PTY owner thread. This never
    /// sends terminal input or starts a provider process.
    pub fn observe_agent(&self) -> Result<Option<String>, String> {
        self.observe_conversation()
            .map(|observation| observation.hint)
    }

    pub fn observe_conversation(&self) -> Result<ForegroundObservation, String> {
        let (sender, receiver) = crossbeam_channel::bounded(1);
        self.try_command(Command::ObserveAgent(sender))
            .map_err(|error| error.to_string())?;
        receiver
            .recv_timeout(std::time::Duration::from_secs(3))
            .map_err(|error| format!("Cannot inspect the active agent: {error}"))
    }

    /// What an update's preparation would find still settling in this
    /// terminal's input, which it would refuse to checkpoint until it has.
    /// Only reads what the worker published as it last waited, so asking
    /// sends it nothing and never waits on it. Commands still queued are not
    /// counted: the worker takes them in moments. `None` when
    /// the terminal has ended or is parked for an update, which leaves
    /// nothing for an update to wait on.
    pub fn input_settling(&self) -> Option<InputSettling> {
        if self.is_completed() || self.is_parked_for_update() {
            return None;
        }
        InputSettling::from_published(self.inner.published.input_settling.load(Ordering::Acquire))
    }

    /// A reversible cut for an already admitted daemon upgrade. The caller
    /// owns this unique token until carry or emergency preservation settles.
    pub fn prepare_input_handoff(
        &self,
        token: Arc<AtomicBool>,
        resumed: Sender<Result<(), String>>,
    ) -> Result<(), InputHandoffRefusal> {
        if self.is_completed() {
            let _ = resumed.send(Ok(()));
            return Ok(());
        }
        {
            let mut order = self
                .inner
                .published
                .input_order
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if order.handoff {
                let _ = resumed.send(Ok(()));
                return Err(InputHandoffRefusal::refused(
                    "Terminal ownership is already changing",
                ));
            }
            order.handoff = true;
            order.cleanup_sealed = true;
            order.prepared_input = Some(token.clone());
        }
        let (reply, result) = crossbeam_channel::bounded(1);
        if let Err(error) = self.send_command(Command::PrepareInputHandoff {
            token: token.clone(),
            resumed: resumed.clone(),
            reply,
        }) {
            // This command was not accepted; no worker owns the cut.
            let mut order = self
                .inner
                .published
                .input_order
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if order
                .prepared_input
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &token))
            {
                order.prepared_input = None;
                order.handoff = false;
                order.cleanup_sealed = false;
            }
            token.store(false, Ordering::Release);
            let _ = resumed.send(Ok(()));
            return Err(InputHandoffRefusal::refused(error.to_string()));
        }
        let answer = result
            .recv_timeout(Duration::from_secs(3))
            .map_err(|error| {
                InputHandoffRefusal::refused(format!(
                    "Terminal input handoff remains unconfirmed: {error}"
                ))
            });
        if !matches!(answer, Ok(Ok(()))) {
            self.cancel_input_handoff(&token);
        }
        answer?
    }

    pub fn cancel_input_handoff(&self, token: &Arc<AtomicBool>) {
        token.store(false, Ordering::Release);
        // Out-of-band cancellation cannot be starved by a full command queue.
        // The matching worker alone confirms restart before reopening input.
        let _ = self.inner.published.capture_tx.try_send(());
    }

    pub fn prepare_upgrade(&self) -> Result<UpgradeSnapshot, InputHandoffRefusal> {
        let (sender, receiver) = crossbeam_channel::bounded(1);
        let prepared = self
            .inner
            .published
            .input_order
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .prepared_input
            .as_ref()
            .is_some_and(|token| token.load(Ordering::Acquire));
        // The committed non-continuity fallback may inspect/relaunch an
        // already-cut terminal. Keep its reader/input fenced; ordinary new
        // controls still cannot cross that ownership boundary.
        if prepared {
            self.send_command(Command::PrepareUpgrade(sender))
        } else {
            self.try_command(Command::PrepareUpgrade(sender))
        }
        .map_err(|error| InputHandoffRefusal::refused(error.to_string()))?;
        receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .map_err(|error| {
                InputHandoffRefusal::refused(format!("Cannot freeze terminal for upgrade: {error}"))
            })?
    }

    /// What [`Self::prepare_upgrade`] would find, read without stopping the
    /// terminal's processes or fencing its input.
    pub fn preview_upgrade(&self) -> Result<UpgradePreview, String> {
        let (sender, receiver) = crossbeam_channel::bounded(1);
        self.try_command(Command::PreviewUpgrade(sender))
            .map_err(|error| error.to_string())?;
        receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .map_err(|error| format!("Cannot inspect terminal for upgrade: {error}"))?
    }

    /// Asks what the terminal runs. What is returned waits for the answer
    /// until a deadline and names each program, or is `None` where that can't
    /// be told, as of a terminal that ends meanwhile.
    pub fn ask_running_programs(
        &self,
    ) -> Option<impl FnOnce(std::time::Instant) -> Option<Vec<String>> + use<>> {
        let (sender, receiver) = crossbeam_channel::bounded::<super::close_processes::Running>(1);
        self.try_command(Command::RunningPrograms(sender)).ok()?;
        // Read here, as a process can hold up whoever reads its command line.
        Some(move |deadline| Some(receiver.recv_deadline(deadline).ok()?.programs()))
    }

    /// Leaves the terminal running under its holder for a successor daemon
    /// to [adopt](TerminalConfig::adoption) from `socket`, with its screen as
    /// this worker last drew it. The worker then ends without touching the
    /// terminal's processes. On failure its processes stay here, though a
    /// full-screen program's display may need redrawing.
    ///
    /// This waits for the worker's answer however long it takes: a caller that stopped
    /// waiting could not tell a terminal left here from one already carried.
    pub fn carry(&self, socket: PathBuf) -> Result<Carried, String> {
        {
            let mut order = self
                .inner
                .published
                .input_order
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if order.handoff
                && !order
                    .prepared_input
                    .as_ref()
                    .is_some_and(|token| token.load(Ordering::Acquire))
            {
                return Err("Terminal ownership is already changing".into());
            }
            order.handoff = true;
            order.cleanup_sealed = true;
        }
        let reopen = || {
            let mut order = self
                .inner
                .published
                .input_order
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if order.prepared_input.is_none() {
                order.handoff = false;
                order.cleanup_sealed = false;
            }
        };
        let (reply, result) = crossbeam_channel::bounded(1);
        if let Err(error) = self.send_command(Command::Carry { socket, reply }) {
            reopen();
            return Err(error.to_string());
        }
        let carried = match result.recv() {
            Ok(Ok(carried)) => carried,
            Ok(Err(error)) => return Err(error),
            Err(_) => {
                return Err("the terminal ended before its carry outcome was confirmed".into());
            }
        };
        joins::request(&self.inner.worker, false, false);
        if !joins::wait_until(&self.inner.worker, None, false) {
            return Err("Terminal worker failed while completing its carry".into());
        }
        Ok(carried)
    }

    /// Inspection and the close decision are one serialized PTY-owner command.
    pub fn close_checked(&self, allow_active: bool) -> super::super::ipc::TerminalCloseResult {
        use super::super::ipc::TerminalCloseResult;
        if self.is_completed() {
            return self.close_retained(allow_active);
        }
        let (reply, result) = crossbeam_channel::bounded(1);
        let deadline = std::time::Instant::now() + CHECKED_CLOSE_BUDGET;
        if let Err(error) = self.try_command(Command::CloseChecked {
            allow_active,
            deadline,
            reply,
        }) {
            if error == TerminalSendError::Closed && self.inner.published.frozen() {
                return self.close_retained(allow_active);
            }
            return TerminalCloseResult::Unknown(error.to_string());
        }
        let outcome = result
            .recv_deadline(deadline + WORKER_REPLY_GUARD)
            .unwrap_or_else(|error| TerminalCloseResult::Unknown(error.to_string()));
        if matches!(outcome, TerminalCloseResult::Unknown(_)) {
            // An adopted root can already be reaped when preparation tries to
            // capture its live process identity. A checked close may then run
            // before the queued exit report and PTY EOF finish publication.
            // Give that ordinary completion the remainder of the close budget;
            // neither the failed inspection nor elapsed time proves release.
            let published = &self.inner.published;
            let mut archive = published.archive.lock().unwrap_or_else(|p| p.into_inner());
            while matches!(*archive, ArchivePhase::Live | ArchivePhase::Preparing) {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let (next, _) = published
                    .archive_ready
                    .wait_timeout(archive, remaining)
                    .unwrap_or_else(|p| p.into_inner());
                archive = next;
            }
            let frozen = matches!(*archive, ArchivePhase::Frozen { .. });
            drop(archive);
            if frozen {
                return self.close_retained(allow_active);
            }
        }
        if outcome == TerminalCloseResult::Closed {
            // Completion is not reported until the owner has released its PTY.
            self.request_shutdown();
            if !joins::wait_until(
                &self.inner.worker,
                Some(std::time::Instant::now() + self.shutdown_join_budget()),
                true,
            ) {
                return TerminalCloseResult::Unknown(
                    "Terminal worker join remains unconfirmed; its original owner is retained"
                        .into(),
                );
            }
            if !self.is_completed() {
                return TerminalCloseResult::Unknown(
                    "Terminal process cleanup remains unconfirmed".into(),
                );
            }
        }
        outcome
    }

    pub(super) fn close_retained(
        &self,
        allow_active: bool,
    ) -> super::super::ipc::TerminalCloseResult {
        use super::super::ipc::TerminalCloseResult;
        // The archive can become readable before the worker finishes
        // publishing ownership and joins. Give that teardown its own budget
        // after the close decision has finished.
        let deadline = Instant::now() + self.shutdown_join_budget();
        match self.close_retained_cleanup(allow_active, deadline) {
            TerminalCloseResult::Closed => {
                match self.shutdown_until(Instant::now() + self.shutdown_join_budget()) {
                    Ok(()) => TerminalCloseResult::Closed,
                    Err(error) => TerminalCloseResult::Unknown(error.to_string()),
                }
            }
            other => other,
        }
    }

    /// Confirm or actively clean up a retained natural exit whose root exited
    /// before its jobs finished (e.g., redirected-I/O background jobs that let
    /// the PTY reach EOF). When `allow_active` is false, proved lingering jobs
    /// return `Active` without signalling them; when true, proved lingering
    /// jobs are stopped and reaped before marking cleanup complete.
    pub fn close_retained_cleanup(
        &self,
        allow_active: bool,
        deadline: Instant,
    ) -> super::super::ipc::TerminalCloseResult {
        use super::super::ipc::TerminalCloseResult;

        if self.is_completed() {
            return TerminalCloseResult::Closed;
        }
        if !joins::wait_until(&self.inner.worker, Some(deadline), false) {
            return TerminalCloseResult::Unknown(
                "Terminal worker teardown remains unconfirmed".into(),
            );
        }
        let published = &self.inner.published;
        let unconfirmed = || "Terminal process cleanup remains unconfirmed".to_owned();
        let retained = published
            .retained_holder
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .and_then(|retained| retained.natural_cleanup.as_ref())
            .map(|cleanup| (Arc::clone(&cleanup.child), cleanup.child_identity.clone()));
        let Some((child, child_identity)) = retained else {
            return if self.is_completed() {
                TerminalCloseResult::Closed
            } else {
                TerminalCloseResult::Unknown(unconfirmed())
            };
        };
        if published.shutdown_requested.load(Ordering::Acquire) {
            return TerminalCloseResult::Unknown(unconfirmed());
        }
        let unconfirmed_with_processes = |child: &holder::HeldChild, reason: String| {
            let processes = close_processes::inspect_session_processes(
                child.pid(),
                Instant::now() + Duration::from_secs(1),
            );
            TerminalCloseResult::Unconfirmed { reason, processes }
        };
        let session_status = child
            .exited_within(Duration::ZERO)
            .map_err(|error| format!("observe child exit: {error}"))
            .and_then(|exited| {
                if !exited || child.awaits_jobs() {
                    Ok(SessionStatus::Live)
                } else {
                    close_processes::session_status(child.pid(), child.reaper(), deadline)
                }
            });
        let live_jobs = match session_status {
            Ok(SessionStatus::Empty) => false,
            Ok(SessionStatus::Live) => true,
            Ok(SessionStatus::Changing) => {
                match wait_for_exited_family(&child, deadline, CleanupWait::StableCensus) {
                    Ok(()) => false,
                    Err(detail) if detail == "Terminal process cleanup remains unconfirmed" => true,
                    Err(detail) => return TerminalCloseResult::Unknown(detail),
                }
            }
            Err(detail) => return TerminalCloseResult::Unknown(detail),
        };
        if live_jobs {
            let fallback;
            let root = match child_identity.as_deref() {
                Some(root) => root,
                None => match child.exited_root_identity() {
                    Some(root) => {
                        fallback = root;
                        &fallback
                    }
                    None => return unconfirmed_with_processes(&child, unconfirmed()),
                },
            };
            let pinned = child.pinned_family_snapshot();
            match FrozenFamily::capture_after_root_exit(root, &pinned, deadline) {
                Ok(Some(mut family)) if family.has_jobs() => {
                    if !allow_active {
                        drop(family);
                        return TerminalCloseResult::Active;
                    }
                    // From here on every way out but a confirmed end leaves
                    // the cleanup waiting for whatever hasn't died yet.
                    child.record_awaited_jobs(family.pinned_jobs());
                    if let Err(detail) = family.kill(deadline) {
                        return unconfirmed_with_processes(&child, detail);
                    }
                    let ended = match family.wait_until(deadline) {
                        Ok(ended) => ended,
                        Err(detail) => return unconfirmed_with_processes(&child, detail),
                    };
                    match family.left_running(Instant::now()) {
                        Ok(processes) if !processes.is_empty() => {
                            return TerminalCloseResult::Unconfirmed {
                                reason: close_processes::left_reason(&processes),
                                processes,
                            };
                        }
                        _ if ended => {}
                        _ => return unconfirmed_with_processes(&child, unconfirmed()),
                    }
                    drop(family);
                    if let Err(detail) =
                        wait_for_exited_family(&child, deadline, CleanupWait::LiveJobs)
                    {
                        return unconfirmed_with_processes(&child, detail);
                    }
                }
                Ok(Some(_)) => {
                    if let Err(detail) =
                        wait_for_exited_family(&child, deadline, CleanupWait::LiveJobs)
                    {
                        return unconfirmed_with_processes(&child, detail);
                    }
                }
                Ok(None) => return unconfirmed_with_processes(&child, unconfirmed()),
                Err(detail) => return TerminalCloseResult::Unknown(detail),
            }
        }
        match self.finalize_retained_cleanup() {
            Ok(()) => TerminalCloseResult::Closed,
            Err(detail) => TerminalCloseResult::Unknown(detail),
        }
    }

    /// Explicitly retires an exited-root terminal (either a live-PTY worker
    /// whose root exited or a retained `NaturalCleanup` holder) without
    /// signalling any unproved lingering processes.
    pub fn abandon_exited_terminal(
        &self,
        deadline: Instant,
    ) -> super::super::ipc::TerminalCloseResult {
        use super::super::ipc::TerminalCloseResult;
        if self.is_completed() {
            return match self.shutdown_until(Instant::now() + self.shutdown_join_budget()) {
                Ok(()) => TerminalCloseResult::Closed,
                Err(error) => TerminalCloseResult::Unknown(error.to_string()),
            };
        }
        if !self.inner.published.frozen() {
            let (reply, result) = crossbeam_channel::bounded(1);
            match self.try_command(Command::AbandonExited { reply }) {
                Ok(()) => {
                    let outcome = result
                        .recv_deadline(deadline + WORKER_REPLY_GUARD)
                        .unwrap_or_else(|error| TerminalCloseResult::Unknown(error.to_string()));
                    if outcome == TerminalCloseResult::Closed {
                        self.request_shutdown();
                        if !joins::wait_until(
                            &self.inner.worker,
                            Some(Instant::now() + self.shutdown_join_budget()),
                            true,
                        ) {
                            return TerminalCloseResult::Unknown(
                                "Terminal worker join remains unconfirmed; its original owner is retained"
                                    .into(),
                            );
                        }
                        return if self.is_completed() {
                            TerminalCloseResult::Closed
                        } else {
                            TerminalCloseResult::Unknown(
                                "Terminal process cleanup remains unconfirmed".into(),
                            )
                        };
                    }
                    if !matches!(outcome, TerminalCloseResult::Unknown(_))
                        || !self.inner.published.frozen()
                    {
                        return outcome;
                    }
                }
                Err(TerminalSendError::Closed) if self.inner.published.frozen() => {}
                Err(error) => return TerminalCloseResult::Unknown(error.to_string()),
            }
        }
        // Retained NaturalCleanup path: finalize without signalling lingering jobs.
        if !joins::wait_until(&self.inner.worker, Some(deadline), false) {
            return TerminalCloseResult::Unknown(
                "Terminal worker teardown remains unconfirmed".into(),
            );
        }
        if let Err(detail) = self.finalize_retained_cleanup() {
            return TerminalCloseResult::Unknown(detail);
        }
        match self.shutdown_until(Instant::now() + self.shutdown_join_budget()) {
            Ok(()) => TerminalCloseResult::Closed,
            Err(error) => TerminalCloseResult::Unknown(error.to_string()),
        }
    }

    /// Confirm cleanup before releasing an ended result. Only the exact
    /// archived natural exit can be rechecked, and the check sends no signals.
    pub fn confirm_retained_cleanup(&self, deadline: Instant) -> Result<(), String> {
        if self.is_completed() {
            return Ok(());
        }
        if !joins::wait_until(&self.inner.worker, Some(deadline), false) {
            return Err("Terminal worker teardown remains unconfirmed".into());
        }
        let published = &self.inner.published;
        let unconfirmed = || "Terminal process cleanup remains unconfirmed".to_owned();
        let child = published
            .retained_holder
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .and_then(|retained| retained.natural_cleanup.as_ref())
            .map(|cleanup| Arc::clone(&cleanup.child));
        let Some(child) = child else {
            return self.is_completed().then_some(()).ok_or_else(unconfirmed);
        };
        if published.shutdown_requested.load(Ordering::Acquire) {
            return Err(unconfirmed());
        }
        wait_for_exited_family(&child, deadline, CleanupWait::StableCensus)?;
        self.finalize_retained_cleanup()
    }

    fn finalize_retained_cleanup(&self) -> Result<(), String> {
        let published = &self.inner.published;
        let unconfirmed = || "Terminal process cleanup remains unconfirmed".to_owned();
        let (cleanup, observer) = {
            let mut retained = published
                .retained_holder
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if published.shutdown_requested.load(Ordering::Acquire) {
                return self.is_completed().then_some(()).ok_or_else(unconfirmed);
            }
            let Some(retained) = retained.as_mut() else {
                return self.is_completed().then_some(()).ok_or_else(unconfirmed);
            };
            let Some(cleanup) = retained.natural_cleanup.take() else {
                return self.is_completed().then_some(()).ok_or_else(unconfirmed);
            };
            retained.holder.prove_cleanup();
            // Stop sees either the pending owner it can detach or the
            // completed owner it can release. Notify outside both locks.
            let observer = published.record_completed(Some(&cleanup.completion));
            (cleanup, observer)
        };
        if let Some(observer) = observer {
            observer();
        }
        published.emit_event(&cleanup.events, cleanup.completion);
        #[cfg(target_os = "macos")]
        crate::daemon::wake();
        Ok(())
    }

    /// Starts shutdown before joining any workers, so a daemon with many
    /// terminals lets all roots handle their hangups concurrently.
    pub fn request_shutdown(&self) {
        if self.startup_unresolved() {
            return;
        }
        self.inner.published.request_shutdown();
        joins::request(&self.inner.worker, true, false);
    }

    pub fn shutdown(&self) -> Result<(), TerminalSendError> {
        self.shutdown_until(std::time::Instant::now() + self.shutdown_join_budget())
    }

    /// How long a caller waits for this worker to finish shutting down: five
    /// seconds in the product.
    pub fn shutdown_join_budget(&self) -> Duration {
        self.inner.published.shutdown_budget().join
    }

    pub fn shutdown_until(&self, deadline: std::time::Instant) -> Result<(), TerminalSendError> {
        if self.startup_unresolved() {
            return Err(TerminalSendError::Closed);
        }
        self.request_shutdown();
        if !joins::wait_until(&self.inner.worker, Some(deadline), true) {
            return Err(TerminalSendError::Closed);
        }
        if self.is_completed() {
            Ok(())
        } else {
            Err(TerminalSendError::Closed)
        }
    }

    /// The caller first fences the exact source against this retained worker.
    /// A holder receipt, not an absent worker, proves the paired cleanup after
    /// a daemon restart or lost reply.
    pub fn close_with_receipt(
        &self,
        source: &TerminalSession,
        proof: &crate::model::HostSessionProof,
    ) -> Result<(), String> {
        super::super::holder::cleanup::authorize(proof)?;
        let expected = self
            .holder_identity()
            .ok_or("The paired terminal has no authenticated holder identity")?;
        let original = self
            .inner
            .published
            .original_holder_process
            .get()
            .ok_or("The paired terminal has no original holder process evidence")?;
        match self.close_checked(true) {
            super::super::ipc::TerminalCloseResult::Closed => {}
            other => return Err(format!("Paired terminal close is unconfirmed: {other:?}")),
        }
        // ReleaseProved publishes the receipt and removes discovery before
        // exiting. Wait on this worker's original pin before inspecting either.
        if !original
            .wait_for_exit(Duration::from_secs(2))
            .map_err(|error| format!("Could not observe the original terminal holder: {error}"))?
        {
            return Err("The original terminal holder has not exited after release".into());
        }
        super::super::holder::cleanup::confirmed_with_role(
            source,
            expected,
            proof,
            self.inner.published.original_holder_role.get(),
        )?
        .then_some(())
        .ok_or_else(|| "The exact terminal holder exited without a matching release receipt".into())
    }

    pub fn preserve_completed_for_restart(&self) {
        let holder = self
            .inner
            .published
            .retained_holder
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(mut retained) = holder {
            retained.holder.leave_for_successor();
        }
        joins::settled(&self.inner.worker);
    }

    /// Failed checkpoint restoration must never release an adopted registered
    /// holder. Serialize with completion, then transfer any final retained
    /// screen; a live parser that cannot serialize is honestly screen-lost.
    pub fn preserve_for_restart(&self) -> Result<(), String> {
        if !self.is_completed() {
            {
                let mut order = self
                    .inner
                    .published
                    .input_order
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                if order.handoff
                    && !order
                        .prepared_input
                        .as_ref()
                        .is_some_and(|token| token.load(Ordering::Acquire))
                {
                    return Err("Terminal ownership is already changing".into());
                }
                order.handoff = true;
                order.cleanup_sealed = true;
            }
            let reopen = || {
                let mut order = self
                    .inner
                    .published
                    .input_order
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                if order.prepared_input.is_none() {
                    order.handoff = false;
                    order.cleanup_sealed = false;
                }
            };
            let (reply, result) = crossbeam_channel::bounded(1);
            match self.send_command(Command::PreserveForRestart(reply)) {
                Ok(()) => match result.recv() {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => return Err(error),
                    Err(_) if self.completed_as_it_ended() => {}
                    Err(_) => {
                        return Err("terminal preservation outcome remains unconfirmed".into());
                    }
                },
                Err(TerminalSendError::Closed) if self.completed_as_it_ended() => {}
                Err(error) => {
                    reopen();
                    return Err(error.to_string());
                }
            }
        }
        joins::request(&self.inner.worker, false, false);
        if !joins::wait_until(&self.inner.worker, None, false) {
            return Err("terminal worker failed while preserving its holder".into());
        }
        self.preserve_completed_for_restart();
        Ok(())
    }

    /// Whether a worker that takes no more commands completed its terminal. It
    /// drops its queue before it records that, so this waits for it to end.
    fn completed_as_it_ended(&self) -> bool {
        if self.is_parked_for_update() || self.startup_unresolved() {
            return false;
        }
        joins::request(&self.inner.worker, false, false);
        let deadline = Instant::now() + WORKER_JOIN_TIMEOUT;
        joins::wait_until(&self.inner.worker, Some(deadline), false) && self.is_completed()
    }

    pub fn startup_unresolved(&self) -> bool {
        self.inner
            .published
            .startup_unresolved
            .load(Ordering::Acquire)
    }

    /// A completed registered worker still holds its exact holder and result
    /// after the original PTY root has exited. Completion alone is not proof.
    #[cfg(target_os = "macos")]
    pub fn retained_original_result(&self) -> bool {
        self.is_completed()
            && self
                .inner
                .published
                .completed_screen_cached
                .load(Ordering::Acquire)
            && self.inner.published.has_retained_holder()
            && self
                .holder_identity()
                .is_some_and(|record| record.holder.is_current())
            && self.original_root_exited().is_ok_and(|exited| exited)
    }

    #[cfg(target_os = "macos")]
    pub fn original_root_exited(&self) -> std::io::Result<bool> {
        let record = self
            .holder_identity()
            .ok_or_else(|| std::io::Error::other("The original holder is missing"))?;
        crate::pinned_process::exited_since(record.root.pid as u32, record.root.start)
    }

    pub fn is_parked_for_update(&self) -> bool {
        self.inner.published.startup_parked.load(Ordering::Acquire)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn fail_startup_commit_after_ack_for_test(&self) {
        self.inner
            .published
            .test_fail_startup_commit
            .store(true, Ordering::Release);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn retained_startup_bytes_for_test(&self) -> Vec<u8> {
        self.retained_startup_state_for_test().0
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn retained_startup_state_for_test(&self) -> (Vec<u8>, bool, bool) {
        assert!(self.startup_unresolved());
        let (reply, result) = crossbeam_channel::bounded(1);
        *self.inner.published.test_startup_probe.lock().unwrap() = Some(reply);
        let _ = self.inner.published.capture_tx.try_send(());
        result
            .recv_timeout(Duration::from_secs(5))
            .expect("original retained worker probe")
    }

    #[cfg(test)]
    pub(crate) fn startup_diagnostic(&self) -> Option<String> {
        self.inner
            .published
            .startup_diagnostic
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub(super) fn try_command(&self, command: Command) -> Result<(), TerminalSendError> {
        self.try_numbered(command, None)
    }

    fn try_numbered(
        &self,
        command: Command,
        typed: Option<Arc<typed::Typed>>,
    ) -> Result<(), TerminalSendError> {
        if self.is_parked_for_update()
            || (self.startup_unresolved() && !matches!(command, Command::CloseChecked { .. }))
        {
            return Err(TerminalSendError::Closed);
        }
        // Stop closes admission even when an existing cached reader holds the
        // archive lock. Natural completion alone leaves read-only commands live.
        if self
            .inner
            .published
            .shutdown_requested
            .load(Ordering::Acquire)
        {
            return Err(TerminalSendError::Closed);
        }
        if self.inner.published.writer_failed.load(Ordering::Acquire)
            && matches!(
                command,
                Command::Input(_)
                    | Command::Paste(..)
                    | Command::Key(_)
                    | Command::Mouse(_)
                    | Command::OwedRelease(_)
                    | Command::Focus(_)
            )
        {
            return Err(TerminalSendError::Closed);
        }

        // Enqueue and archive preparation share this lock. No accepted query
        // can land between the final drain and worker teardown.
        let published = &self.inner.published;
        let mut phase = published.archive.lock().unwrap_or_else(|p| p.into_inner());
        // Fast terminal controls share a bounded dispatcher. Waiting for a
        // different terminal's final screen would occupy its input capacity;
        // refuse admission so the caller can retry after archival completes.
        if matches!(*phase, ArchivePhase::Preparing)
            && matches!(
                command,
                Command::Interrupt(_)
                    | Command::Input(_)
                    | Command::Paste(..)
                    | Command::Key(_)
                    | Command::Mouse(_)
                    | Command::OwedRelease(_)
                    | Command::Focus(_)
                    | Command::Resize(_)
                    | Command::Scroll(_)
                    | Command::SetTheme(..)
                    | Command::Hide
                    | Command::Reveal
                    | Command::Hibernate
                    | Command::Restore { .. }
            )
        {
            return Err(TerminalSendError::Full);
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while matches!(*phase, ArchivePhase::Preparing) {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Err(TerminalSendError::Closed);
            }
            let (next, timeout) = published
                .archive_ready
                .wait_timeout(phase, remaining)
                .unwrap_or_else(|p| p.into_inner());
            phase = next;
            if timeout.timed_out() && matches!(*phase, ArchivePhase::Preparing) {
                return Err(TerminalSendError::Closed);
            }
        }
        if matches!(*phase, ArchivePhase::Frozen { .. }) {
            drop(phase);
            return published.archived_command(command);
        }
        if matches!(*phase, ArchivePhase::Released) {
            return Err(TerminalSendError::Closed);
        }
        if matches!(
            command,
            Command::Interrupt(_) | Command::CloseChecked { .. } | Command::AbandonExited { .. }
        ) && published.completed.load(Ordering::Acquire)
        {
            return Err(TerminalSendError::Closed);
        }
        if let Command::Interrupt(key) = command {
            return if published.request_interrupt(key, typed) {
                Ok(())
            } else {
                Err(TerminalSendError::Closed)
            };
        }
        // Serialize input admission with the priority cancellation boundary.
        // Commands submitted after Ctrl+C must survive its queue drain.
        let mut order = self
            .inner
            .published
            .input_order
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if published.shutdown_requested.load(Ordering::Acquire) {
            return Err(TerminalSendError::Closed);
        }
        if order.prepared_input.is_some() {
            // A stable upgrade cut has no cleanup/retry escape hatch: it was
            // admitted only after all held input settled. The exact-token
            // rollback must restore the reader before any new command enters.
            // Settling sent the program every release it was owed, so an
            // update declined after this point resumes with those keys and
            // buttons already up. The view's own release then finds nothing
            // to release and is dropped, or goes to the next daemon, which
            // can't know that and sends the program a second one. That is the
            // safer side: a key the program saw go up early or twice costs at
            // most a repeat, while one held across a handoff no view can
            // release stays down for good.
            return Err(TerminalSendError::Closed);
        }
        if let Some((identity, KeyAction::Release)) = command_pair(&command) {
            if order.cleanup_sealed {
                return Err(TerminalSendError::Closed);
            }
            if let Some(claim) = published.cleanup_pool.find(identity) {
                if claim.enqueue_once() {
                    let mut releases = published
                        .cleanup_commands
                        .lock()
                        .unwrap_or_else(|p| p.into_inner());
                    assert!(
                        releases.len() < admission::CLEANUP_LIMIT,
                        "each admitted press reserves its one cleanup slot"
                    );
                    let command = match typed {
                        Some(typed) => Command::Admitted {
                            permit: published.priority_permit.numbered(Some(typed)),
                            command: Box::new(command),
                        },
                        None => command,
                    };
                    releases.push_back((claim, order.next_sequence(), command));
                    let _ = published.capture_tx.try_send(());
                }
                return Ok(());
            }
        }
        if order.handoff && !order.cleanup_sealed {
            return Err(TerminalSendError::Closed);
        }
        if matches!(
            command,
            Command::CloseChecked { .. } | Command::AbandonExited { .. }
        ) {
            let mut priority = published
                .priority_close
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if priority.is_some() {
                return Err(TerminalSendError::Full);
            }
            *priority = Some(command);
            let _ = published.capture_tx.try_send(());
            return Ok(());
        }
        if order.handoff {
            return Err(TerminalSendError::Closed);
        }
        let pair = command_pair(&command);
        let input_claim = match pair {
            Some((identity, KeyAction::Press)) => Some(
                published
                    .cleanup_pool
                    .press(identity)
                    .ok_or(TerminalSendError::Full)?,
            ),
            Some((identity, KeyAction::Repeat)) => {
                if let Some(claim) = published.cleanup_pool.find(identity) {
                    // An already accepted up still owns the end of this cycle.
                    let ticket = claim.queue_press().ok_or(TerminalSendError::Full)?;
                    Some((claim, Some(ticket)))
                } else {
                    // Cancellation may have discarded the original wholly
                    // unsent down. A later physical repeat can establish a
                    // fresh pair, with the same pre-ACK cleanup reservation.
                    Some(
                        published
                            .cleanup_pool
                            .press(identity)
                            .ok_or(TerminalSendError::Full)?,
                    )
                }
            }
            _ => None,
        };
        let command = if matches!(
            command,
            Command::Input(_)
                | Command::Paste(..)
                | Command::Key(_)
                | Command::Mouse(_)
                | Command::OwedRelease(_)
        ) {
            Command::OrderedInput {
                generation: order.generation,
                admission: Some(order.track_input()),
                input: Box::new(command),
            }
        } else {
            command
        };
        let command = if let Some((claim, ticket)) = input_claim {
            Command::InputClaim {
                claim,
                ticket,
                command: Box::new(command),
            }
        } else {
            command
        };
        let storage = command_storage_bound(&command)
            .map(|bound| {
                let bytes = bound.ok_or(TerminalSendError::Full)?;
                published
                    .input_storage
                    .reserve(bytes, 1)
                    .ok_or(TerminalSendError::Full)
            })
            .transpose()?;
        let mut permit = self
            .command_budget()
            .try_acquire()
            .ok_or(TerminalSendError::Full)?;
        if let Some(storage) = storage {
            admission::Permit::attach_storage(&mut permit, storage);
        }
        if let Some(typed) = typed {
            admission::Permit::attach_typed(&mut permit, typed);
        }
        self.inner.commands.send(Command::Admitted {
            permit,
            command: Box::new(command),
        })
    }

    pub(super) fn command_budget(&self) -> &Arc<admission::Budget> {
        self.inner
            .published
            .command_budget
            .get_or_init(|| admission::Budget::new(self.inner.commands.capacity))
    }

    pub(super) fn send_command(&self, command: Command) -> Result<(), TerminalSendError> {
        // A worker whose startup is unresolved reads only a checked close.
        if self.is_parked_for_update() || self.startup_unresolved() {
            return Err(TerminalSendError::Closed);
        }
        let deadline = std::time::Instant::now() + WORKER_JOIN_TIMEOUT;
        let permit = self
            .command_budget()
            .acquire_until(deadline)
            .ok_or(TerminalSendError::Full)?;
        self.inner.commands.send(Command::Admitted {
            permit,
            command: Box::new(command),
        })
    }
}
