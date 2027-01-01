use super::*;

pub(super) struct Server {
    pub(super) actor: LocalHandle,
    pub(super) identity: ActorIdentity,
    pub(super) source: chat::Session,
    pub(super) lineage: Vec<chat::Session>,
    pub(super) execution_console: Option<crate::model::LaunchRecipe>,
    pub(super) paired_holder: Option<crate::terminal::holder::Record>,
    pub(super) proof: HostSessionProof,
    pub(super) epoch: uuid::Uuid,
    pub(super) installed: bool,
    pub(super) retirement_published: bool,
    pub(super) journal: Arc<Mutex<Journal>>,
    pub(super) changed: Arc<std::sync::atomic::AtomicU64>,
    pub(super) watcher: Arc<push::Watcher>,
    #[cfg(any(test, feature = "test-support"))]
    pub(super) state_reads: Arc<std::sync::atomic::AtomicU64>,
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fail_state_reads: Arc<std::sync::atomic::AtomicU64>,
    pub(super) prompt_revision: Arc<std::sync::atomic::AtomicU64>,
    pub(super) pending: Vec<(
        InputIdentity,
        crossbeam_channel::Receiver<Result<(), Rejection>>,
        Option<(crate::model::RunId, Arc<std::sync::atomic::AtomicU8>)>,
    )>,
    pub(super) account_reports: Arc<Mutex<Vec<Update>>>,
    pub(super) side_answers: Arc<Mutex<SideAnswers>>,
    pub(super) environment: crate::terminal_ipc::ChatExecutionEnvironment,
    pub(super) recovery_environment: BTreeMap<String, String>,
    pub(super) listener: UnixListener,
    pub(super) reads: Option<Arc<reads::Reads>>,
    pub(super) socket: PathBuf,
    pub(super) socket_identity: (u64, u64),
    pub(super) _directory: Option<Arc<File>>,
    pub(super) closed_snapshot: Option<Arc<Snapshot>>,
    /// The newest messages, published beside it where it ends before them.
    pub(super) closed_newest: Option<Arc<final_snapshot::Newest>>,
    pub(super) published_exit_queue: Option<[u8; 32]>,
    pub(super) session_stopping: bool,
    // A successful ownership handoff fences authorizing commands from the old
    // attachment. A newly authenticated attach may own the still-live actor.
    pub(super) attachment_preserved: bool,
    pub(super) close_only: bool,
    /// Whether teardown stops what the provider leaves running, or leaves it
    /// as quitting the provider's own CLI does. Decided by a close.
    pub(super) detached: DetachedWork,
}
impl Server {
    fn installed_continuity(&self) -> chat::NativeContinuity {
        if self.installed {
            retained_continuity(self.source.launch.provider)
        } else {
            chat::NativeContinuity::ReconnectOnly
        }
    }

    pub(super) fn start(
        startup: Startup,
        control: &UnixStream,
        enroll: impl FnOnce() -> std::io::Result<()>,
        on_launch: impl FnOnce(),
    ) -> Result<Self, String> {
        if startup.protocol != PROTOCOL
            || !supports_retained_json_lines(startup.source.launch.provider)
        {
            return Err("Incompatible retained actor launch".into());
        }
        let proof = startup
            .source
            .proof
            .clone()
            .ok_or("Retained actor launch lacks daemon proof")?;
        let boot = crate::daemon::read_boot_id().map_err(|error| error.to_string())?;
        if proof.boot_id != boot {
            return Err("Retained actor launch belongs to another boot".into());
        }
        let mut launch = startup
            .launch
            .unwrap_or_else(|| startup.source.launch.clone());
        launch.recipe.working_directory = startup.working_directory.clone();
        launch.recipe.environment = startup.environment.clone();
        launch.recipe.unset_environment.clear();
        let mut spec_and_adapter = chat::protocol::create_prepared(chat::protocol::Prepared {
            launch,
            claude: startup.prepared_identity,
            acp: startup.acp,
        })?;
        if !matches!(spec_and_adapter.0.transport, TransportSpec::JsonLines) {
            return Err("Retained actor requires JsonLines transport".into());
        }
        let directory = startup
            .directory_fd
            .map(|fd| unsafe { Arc::new(File::from_raw_fd(fd)) });
        let mut execution = match startup.directory_identity {
            Some(identity) => ExecutionContext::restored(identity),
            None => ExecutionContext::new(None),
        };
        execution.directory = directory.clone();
        if startup.provider_directory_observed {
            execution.observe_provider_directory(&startup.working_directory)?;
        }
        let spec = &mut spec_and_adapter.0;
        spec.program = startup.program;
        spec.arguments = startup.arguments;
        spec.environment = startup.environment;
        spec.working_directory = startup.working_directory;
        spec.unset_environment.clear();
        spec.execution = Some(Arc::new(execution));
        spec.messages = startup
            .mailbox_recognition
            .map(|recognition| recognition.into_recognizer(control, startup.mailbox_batches))
            .transpose()?
            .map(Arc::new);
        let recognizes_recorded_mail = spec
            .messages
            .as_ref()
            .is_some_and(|recognizer| recognizer.has_delivery_lookup());
        let environment = crate::terminal_ipc::ChatExecutionEnvironment(spec.environment.clone());
        let mut initial = spec_and_adapter.1.initialize()?;
        initial
            .events
            .extend(startup.opening.into_iter().map(chat::Event::Item));
        let mut store = super::super::super::preflight(spec, &mut initial)?;
        let journal = Arc::new(Mutex::new(Journal::open(store.retained_directory()?)?));
        let changed = Arc::new(std::sync::atomic::AtomicU64::new(1));
        let published = changed.clone();
        let watcher = Arc::new(push::Watcher::default());
        let published_watcher = watcher.clone();
        let metadata_changed = changed.clone();
        let metadata_watcher = watcher.clone();
        let context_watcher = watcher.clone();
        let prompt_revision = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let available = prompt_revision.clone();
        let outcomes = journal.clone();
        let account_reports = Arc::new(Mutex::new(Vec::<Update>::new()));
        let reported = account_reports.clone();
        let side_answers = Arc::new(Mutex::new(SideAnswers::new()));
        let answered = side_answers.clone();
        enroll().map_err(|error| format!("Cannot isolate hosted provider: {error}"))?;
        if disconnected(control)? {
            return Err("Retained actor launch cancelled before process creation".into());
        }
        on_launch();
        let actor = LocalHandle::start_retained(
            spec_and_adapter.0,
            spec_and_adapter.1,
            initial,
            store,
            startup.source.clone(),
            move |update, confirmed: Option<String>, turn| {
                if matches!(update, Update::PromptAvailable) {
                    available.fetch_add(1, Ordering::Release);
                }
                let mut journal = outcomes.lock().unwrap_or_else(|p| p.into_inner());
                if let Err(error) = journal.record(&update, confirmed.as_deref(), turn) {
                    let _ = journal.record_loss(&format!(
                        "Retained actor outcome continuity is unconfirmed: {error}"
                    ));
                }
                drop(journal);
                if let Update::AccountUsage { report, .. } = &update {
                    let mut reports = reported.lock().unwrap_or_else(|p| p.into_inner());
                    reports.retain(|previous|!matches!(previous,Update::AccountUsage {report:previous,..} if std::mem::discriminant(previous)==std::mem::discriminant(report)));
                    if reports.len() < 16 {
                        reports.push(update);
                    }
                } else if let Update::SideAnswer(answer) = update {
                    remember_side_answer(&answered, answer);
                }
                published.fetch_add(1, Ordering::Release);
                published_watcher.notify();
            },
            RetainedObserver {
                changed: Box::new(move || {
                    metadata_changed.fetch_add(1, Ordering::Release);
                    metadata_watcher.notify();
                }),
                connected: Box::new(move || context_watcher.connected()),
            },
        )?;
        let cleanup = actor.clone();
        let mut created_socket = None;
        let registered: Result<Self, String> = (|| {
            let provider = actor
                .provider_process()
                .ok_or("Retained actor did not retain its exact provider process")?;
            let directory_path = registry::directory(Kind::Native)?;
            crate::secure_file::prepare_private_directory(&directory_path)
                .map_err(|error| error.to_string())?;
            let socket = registry::socket(&directory_path, startup.source.id);
            let listener = registry::bind(&socket).map_err(|error| error.to_string())?;
            created_socket = Some((socket.clone(), None));
            let metadata = std::fs::symlink_metadata(&socket).map_err(|error| error.to_string())?;
            let socket_identity = (metadata.dev(), metadata.ino());
            created_socket = Some((socket.clone(), Some(socket_identity)));
            listener
                .set_nonblocking(true)
                .map_err(|error| error.to_string())?;
            let mut build = registry::BuildIdentity::current(Kind::Native);
            build.capabilities.push(CAPABILITY.into());
            build.capabilities.push(PROVIDER_RETIREMENT.into());
            build.capabilities.push(STARTUP_EXIT_CAPABILITY.into());
            build
                .capabilities
                .push(crate::agent_execution::mailbox::INTERNAL_PROMPTS_CAPABILITY.into());
            #[cfg(target_os = "macos")]
            {
                build.capabilities.push(SCOPED_CLOSE.into());
                build
                    .capabilities
                    .push(registry::RETAINED_WATCH_HANDSHAKE_CAPABILITY.into());
            }
            if recognizes_recorded_mail {
                build
                    .capabilities
                    .push(crate::agent_execution::mailbox::FRAMES_CAPABILITY.into());
                build
                    .capabilities
                    .push(crate::agent_execution::mailbox::EVIDENCE_CAPABILITY.into());
                build
                    .capabilities
                    .push(crate::agent_execution::mailbox::OWNER_FRAMES_CAPABILITY.into());
                build
                    .capabilities
                    .push(crate::agent_execution::mailbox::TASK_FRAMES_CAPABILITY.into());
                build
                    .capabilities
                    .push(crate::agent_execution::mailbox::CAGENTS_FRAMES_CAPABILITY.into());
                build
                    .capabilities
                    .push(crate::agent_execution::mailbox::PERMISSION_FRAMES_CAPABILITY.into());
            }
            let identity = ActorIdentity {
                instance: uuid::Uuid::new_v4(),
                record: Record {
                    version: 4,
                    build: Some(build),
                    kind: Kind::Native,
                    application: crate::instance::APPLICATION_ID.into(),
                    boot,
                    terminal: startup.source.id,
                    holder: Process::read(std::process::id() as i32)
                        .map_err(|error| error.to_string())?,
                    root: provider,
                },
            };
            identity
                .record
                .create(&directory_path)
                .map_err(|error| error.to_string())?;
            Ok(Self {
                actor,
                identity,
                source: startup.source,
                lineage: Vec::new(),
                execution_console: None,
                paired_holder: None,
                proof,
                epoch: uuid::Uuid::new_v4(),
                installed: false,
                journal,
                changed,
                watcher,
                #[cfg(any(test, feature = "test-support"))]
                state_reads: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                #[cfg(any(test, feature = "test-support"))]
                fail_state_reads: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                prompt_revision,
                pending: Vec::new(),
                account_reports,
                side_answers,
                environment,
                recovery_environment: startup.recovery_environment,
                listener,
                reads: None,
                socket,
                socket_identity,
                _directory: directory,
                closed_snapshot: None,
                closed_newest: None,
                retirement_published: false,
                published_exit_queue: None,
                session_stopping: false,
                attachment_preserved: false,
                close_only: false,
                detached: DetachedWork::Stop,
            })
        })();
        if registered.is_err() {
            // The actor's worker and ChildGuard can keep running after this
            // handle drops. Join its owning worker before any helper orphan
            // sweep on both Linux and macOS, and unlink any bound socket.
            cleanup.decide_detached_work(DetachedWork::Stop);
            let _ = cleanup.close();
            #[cfg(target_os = "macos")]
            let _ = cleanup.stop_observed_detached();
            if let Some((socket, socket_identity)) = created_socket {
                let matches = match socket_identity {
                    Some(expected) => std::fs::symlink_metadata(&socket)
                        .is_ok_and(|metadata| (metadata.dev(), metadata.ino()) == expected),
                    None => true,
                };
                if matches {
                    let _ = std::fs::remove_file(&socket);
                }
            }
        }
        registered
    }
    fn check_presentable(&self, id: crate::model::TerminalId) -> Result<(), String> {
        if id != self.source.id {
            return Err("Retained presentation names another chat".into());
        }
        // Loss is outside the reducer's transcript generation. Refuse
        // even an unchanged-generation read instead of hiding it as
        // an empty publication or inventing a transcript revision.
        if let Some(loss) = self
            .journal
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .continuity_loss()?
        {
            return Err(loss.reason);
        }
        Ok(())
    }
    /// What `ask` wants to be shown. Unlike a presentation of the shared
    /// window, it is not kept for other readers.
    pub(super) fn own_window(
        &mut self,
        ask: &chat::own_window::Ask,
    ) -> Result<(chat::own_window::Scope, crate::terminal_ipc::ServerResponse), String> {
        self.check_presentable(ask.chat)?;
        let (scope, response) = self.actor.own_window(ask)?;
        if let Some(snapshot) = presentation_metadata(&response) {
            self.remember_publication(snapshot.session_id.as_deref(), &snapshot.native_continuity)?;
        }
        Ok((scope, response))
    }
    pub(super) fn presentation_response(
        &mut self,
        id: crate::model::TerminalId,
        after: Option<u64>,
    ) -> Result<Option<crate::terminal_ipc::ServerResponse>, String> {
        self.check_presentable(id)?;
        let reset = self.actor.0.cache.epoch();
        let response = self.actor.presentation(id, after);
        if let Some(snapshot) = response.as_ref().and_then(presentation_metadata) {
            self.remember_publication(snapshot.session_id.as_deref(), &snapshot.native_continuity)?;
            if let Some(reads) = &self.reads
                && matches!(
                    response,
                    Some(crate::terminal_ipc::ServerResponse::ChatSnapshot { .. })
                )
            {
                reads.cache_serial_snapshot(snapshot.clone(), reset);
            }
        }
        Ok(response)
    }
    #[cfg(test)]
    pub(super) fn notifier(&self) -> impl Fn(Update) + Send + Sync + 'static {
        let outcomes = self.journal.clone();
        let changed = self.changed.clone();
        let available = self.prompt_revision.clone();
        let reports = self.account_reports.clone();
        let answered = self.side_answers.clone();
        let watcher = self.watcher.clone();
        let confirmed = self.actor.0.confirmed_session.clone();
        move |update| {
            if matches!(update, Update::PromptAvailable) {
                available.fetch_add(1, Ordering::Release);
            }
            let followed = confirmed.lock().unwrap_or_else(|p| p.into_inner()).clone();
            let mut journal = outcomes.lock().unwrap_or_else(|p| p.into_inner());
            if let Err(error) = journal.append(&update, followed.as_deref()) {
                let _ = journal.record_loss(&format!(
                    "Retained actor outcome continuity is unconfirmed: {error}"
                ));
            }
            drop(journal);
            if let Update::AccountUsage { report, .. } = &update {
                let mut entries = reports.lock().unwrap_or_else(|p| p.into_inner());
                entries.retain(|previous|!matches!(previous,Update::AccountUsage {report:previous,..} if std::mem::discriminant(previous)==std::mem::discriminant(report)));
                if entries.len() < 16 {
                    entries.push(update);
                }
            } else if let Update::SideAnswer(answer) = update {
                remember_side_answer(&answered, answer);
            }
            changed.fetch_add(1, Ordering::Release);
            watcher.notify();
        }
    }
    pub(super) fn revision(&self) -> u64 {
        self.changed.load(Ordering::Acquire)
    }
    pub(super) fn resident(&self) -> Result<Resident, String> {
        self.resident_after_copy(|| {})
    }
    pub(super) fn resident_for_state(&self) -> Result<Resident, String> {
        self.resident_inner(true, || {})
    }
    pub(super) fn resident_after_copy(
        &self,
        after_copy: impl FnOnce(),
    ) -> Result<Resident, String> {
        self.resident_inner(false, after_copy)
    }
    fn resident_inner(
        &self,
        mark_reported: bool,
        after_copy: impl FnOnce(),
    ) -> Result<Resident, String> {
        // Sample before copying any metadata. A concurrent actor publication
        // may make this conservative token old, which forces the next poll;
        // stamping the newest token after copying could hide Ready forever.
        let changed = self.revision();
        let prompt_revision = self.prompt_revision.load(Ordering::Acquire);
        // Clone resident metadata only. Do not hydrate the Store or serialize
        // any growing parent/child tool body to service periodic observation.
        let state = self.actor.0.state.lock().unwrap_or_else(|p| p.into_inner());
        let generation = state.generation;
        let turn_generation = state.turn_generation;
        let scheduled_turn = state.scheduled_turn;
        let turn_outcome = state.turn_outcome;
        let finished_at = state.finished_at;
        let state_error = state.error.clone();
        let background_subagents: Vec<String> = state
            .subagents
            .iter()
            .filter(|agent| agent.background && agent.is_live())
            .map(|agent| agent.id.clone())
            .collect();
        let interrupt_subagents: Vec<String> = state
            .subagents
            .iter()
            .filter(|agent| agent.stopped_by_interrupt(&state.capabilities))
            .map(|agent| agent.id.clone())
            .collect();
        let parent_turn = super::super::super::active_parent_turn(&state).is_some();
        let ended_turn = state.ended_turn;
        let exited = state.exited;
        let session_id = state.session_id.clone();
        let title = state.title.clone();
        let provider_title_cleared = state.provider_title_cleared;
        let opening_title = state.opening_title.clone();
        let ready = state.ready;
        let busy = state.busy;
        let waiting = state.waiting;
        let usage = state.usage.clone();
        let requests = state.open_requests().to_vec();
        let request_readings = state.request_readings.clone();
        let request_asked_at = state.request_asked_at.clone();
        let active_model = state.active_model.clone();
        let active_model_revision = state.active_model_revision;
        let background = state.background();
        let scheduled = state.activity() == ActivityState::Scheduled;
        // As a daemon from before background work reads them.
        let sampled_activity = match state.activity() {
            ActivityState::Background => ActivityState::Working,
            ActivityState::LeftRunning | ActivityState::Scheduled => ActivityState::Idle,
            activity => activity,
        };
        let work_hold = state.work_hold();
        let background_tasks = state.background_tasks;
        let background_commands = state.background_commands.clone();
        let worked_at_exit = state.worked_at_exit;
        let latest = state.latest.clone();
        let schedule_pending_until = state.schedule.pending_until();
        let schedule = state.schedule.outline();
        let stops_schedule = state.capabilities.stops_schedule;
        let stop_subagent = state.capabilities.stop_subagent;
        let interrupt_stops_background = state.capabilities.interrupt_stops_background;
        let queued_input = !state.queued_messages.is_empty();
        let limit_held_queue = self.actor.limit_held_queue();
        let steers_courier = self.actor.courier_steerable() && self.actor.can_admit_work();
        let takes_courier_steers = self.actor.takes_courier_steers();
        let compact = state.capabilities.compact;
        let prompt_eligible =
            super::super::super::accepts_prompt(&state) && self.actor.can_admit_work();
        drop(state);
        after_copy();
        let completed = self.actor.is_completed();
        let close = CloseObservation {
            actor_id: self.identity.instance,
            turn_generation,
            activity: sampled_activity,
            ready,
            exited,
            completed,
            closing: self.session_stopping || completed,
            owns_work: self.actor.owns_work(),
        };
        let activity = close.activity;
        let working = activity == ActivityState::Working;
        let ready = ready && close.ready;
        let idle = prompt_eligible && !completed && !close.closing;
        let limit_held_queue = limit_held_queue && !completed && !close.closing;
        let steers_courier = steers_courier && !completed && !close.closing;
        let takes_courier_steers = takes_courier_steers && !completed && !close.closing;
        let owns_work = close.owns_work;
        let completed = close.completed;
        let provider_process = self.actor.provider_process();
        let actor_failure = self
            .actor
            .0
            .failure
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
            .or(state_error);
        let confirmed_session = self.actor.confirmed_session_id();
        let account_reports = self
            .account_reports
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let side_answers = pending_side_answers(&self.side_answers, mark_reported);
        // Metadata can become a public descriptor through ChatList without
        // hydrating a snapshot. Retain the exact sampled IDs before sending
        // them, even if the reducer concurrently advances to another thread.
        let continuity = self.installed_continuity();
        self.remember_publication(session_id.as_deref(), &continuity)?;
        self.remember_publication(confirmed_session.as_deref(), &continuity)?;
        let journal = self.journal.lock().unwrap_or_else(|p| p.into_inner());
        let continuity_loss = journal.continuity_loss()?;
        let failure = continuity_loss
            .as_ref()
            .map(|loss| loss.reason.clone())
            .or(actor_failure);
        // Read after the mode, which a restart changes only once the new
        // process's policy is in place.
        let confinement = self.actor.confinement();
        Ok(Resident {
            provider_process,
            generation,
            session_id,
            title,
            provider_title_cleared,
            opening_title,
            ready,
            busy,
            waiting,
            working,
            activity,
            background,
            scheduled,
            usage,
            requests,
            request_readings,
            request_asked_at,
            binds_requests: true,
            raw_requests: Default::default(),
            notification_content: Vec::new(),
            prompt_revision,
            native_continuity: continuity,
            close,
            attention_turn: journal.attention_turn(),
            installed: self.installed,
            // `failure` also names what ended the last turn, such as a usage
            // limit, which leaves nothing to own. The actor counts the
            // failures that do.
            owns_work: owns_work || continuity_loss.is_some(),
            completed,
            provider_parked: self.actor.0.provider_parked.load(Ordering::Acquire),
            idle,
            queued_input,
            limit_held_queue,
            steers_courier,
            takes_courier_steers,
            compact: Some(compact),
            failure,
            finished_at,
            confirmed_session,
            background_subagents,
            interrupt_subagents,
            stop_subagent,
            interrupt_stops_background,
            background_tasks: Some(background_tasks),
            background_commands,
            worked_at_exit,
            latest,
            schedule_pending_until,
            schedule,
            stops_schedule,
            scheduled_turn: Some(scheduled_turn),
            turn_outcome,
            parent_turn: Some(parent_turn),
            stops_one_turn: true,
            stops_one_task: true,
            branches_before: true,
            takes_once: true,
            ended_turn,
            delegation_restrictions: Some(confinement.restrictions),
            sandbox_lifted: Some(confinement.sandbox_lifted),
            record_changes: self.actor.record_changes(),
            preserves_tool_rules: self.actor.preserves_tool_rules(),
            work_hold: Some(work_hold),
            account_reports,
            side_answers,
            agent_addresses: self.actor.agent_addresses(),
            active_model,
            active_model_revision,
            prompt_cache: self.actor.prompt_cache(),
            next_input: journal.next_input()?,
            acknowledged_input_count: journal.acknowledged_input_count(),
            terminal_input_count: Some(journal.terminal_input_count()),
            continuity_loss,
            retained_runs: journal.retained_runs()?,
            outbox_ack: journal.acknowledged()?,
            outbox_latest: journal.latest()?,
            waiting_attention: journal.waiting_attention,
            legacy_waiting_settled: false,
            helper_lost: false,
            attachment_lost: false,
            changed,
        })
    }

    /// Whether `source` names this chat as this helper did at any time.
    fn issued(&self, source: &chat::Session) -> bool {
        self.source.names_same_chat(source) || source.names_one_of(&self.published_sources())
    }
    pub(super) fn published_sources(&self) -> Vec<chat::Session> {
        let confirmed = self.actor.confirmed_session_id();
        let continuity = self.installed_continuity();
        let mut sources = self.lineage.clone();
        for source in self
            .journal
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .published_sources()
        {
            if !sources.contains(source) {
                sources.push(source.clone());
            }
        }
        for source in self.lineage.iter().chain(std::iter::once(&self.source)) {
            let projected = published_source(source, confirmed.as_deref(), &continuity);
            if projected != self.source && !sources.contains(&projected) {
                sources.push(projected);
            }
        }
        sources
    }
    /// Whether `source` projects an issued alias onto one of the `followed`
    /// conversations, as [`Self::published_sources`] projects the current one.
    pub(super) fn follows(&self, source: &chat::Session, followed: &[String]) -> bool {
        let continuity = retained_continuity(self.source.launch.provider);
        source.launch.session_id.as_ref().is_some_and(|session| {
            followed.contains(session)
                && self
                    .lineage
                    .iter()
                    .chain(std::iter::once(&self.source))
                    .any(|issued| {
                        published_source(issued, Some(session), &continuity).names_same_chat(source)
                    })
        })
    }
    /// Journal commit precedes every public identity-bearing response. The
    /// journal skips exact duplicates, so ordinary observation does not write.
    pub(super) fn remember_publication(
        &self,
        confirmed: Option<&str>,
        continuity: &chat::NativeContinuity,
    ) -> Result<chat::Session, String> {
        let source = published_source(&self.source, confirmed, continuity);
        self.remember_descriptor(&source)?;
        Ok(source)
    }
    pub(super) fn remember_descriptor(&self, source: &chat::Session) -> Result<(), String> {
        if self
            .journal
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .published_sources()
            .contains(source)
        {
            return Ok(());
        }
        let mut lineage = self.published_sources();
        if !lineage.contains(source) {
            lineage.push(source.clone());
        }
        validate_source_lineage(&lineage)?;
        self.journal
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remember_published_source(source)
    }
    pub(super) fn retained_sources_for_publication(&self) -> Result<Vec<chat::Session>, String> {
        // The reducer can advance between sampling fields of one response.
        // Commit this exact captured list, not a later current-ID projection.
        let sources = self.published_sources();
        for source in &sources {
            self.remember_descriptor(source)?;
        }
        Ok(sources)
    }
    pub(super) fn attached(&self) -> Result<Attached, String> {
        self.remember_descriptor(&self.source)?;
        Ok(Attached {
            protocol: PROTOCOL,
            close_only: self.close_only,
            identity: self.identity.clone(),
            epoch: self.epoch,
            resident: self.resident()?,
            source: self.source.clone(),
            launch_account_scope: self
                .actor
                .launch_account_scope()
                .cloned()
                .map_err(str::to_owned),
            execution_environment: self.environment.clone(),
            recovery_environment: self.recovery_environment.clone(),
        })
    }
    pub(super) fn finish_inputs(&mut self) {
        let journal = self.journal.clone();
        let completed = self.actor.is_completed();
        let changed = self.changed.clone();
        let revision = self.revision();
        self.pending.retain(|(identity, response, effects)| {
            if !completed
                && effects
                    .as_ref()
                    .is_some_and(|(_, state)| state.load(Ordering::Acquire) == 0)
            {
                return true;
            }
            let state = match response.try_recv() {
                Ok(Ok(())) => InputState::Acknowledged(Ok(())),
                Ok(Err(Rejection::Refused(error))) => InputState::Acknowledged(Err(error)),
                Ok(Err(Rejection::Unacknowledged(error))) => InputState::Unknown(error),
                Err(crossbeam_channel::TryRecvError::Disconnected) => InputState::Unknown(
                    "The retained actor stopped before acknowledging this input; never replay it automatically".into(),
                ),
                Err(crossbeam_channel::TryRecvError::Empty) => return true,
            };
            let mut journal = journal.lock().unwrap_or_else(|p| p.into_inner());
            if matches!(&state, InputState::Acknowledged(Err(_)))
                && let Some((run, effects)) = effects
                && effects.load(Ordering::Acquire) == 1
                && let Err(error) = journal.refuse_unexecuted_run(*run)
            {
                let _ = journal.record_loss(&error);
            }
            if let Err(error) = journal.finish(identity, state) {
                let _ = journal.record_loss(&format!("Cannot persist retained input outcome: {error}"));
            }
            changed.fetch_add(1, Ordering::Release);
            false
        });
        if self.revision() != revision {
            self.watcher.notify();
        }
    }

    pub(super) fn pinned_launch_directory(
        &self,
        request: &Invocation,
    ) -> Result<(crate::agent_execution::DirectoryIdentity, Arc<File>), String> {
        if request.epoch != Some(self.epoch) || request.proof != self.proof {
            return Err(
                "Retained actor attachment was superseded; stale directory queries are refused"
                    .into(),
            );
        }
        if self.close_only {
            return Err(close_only_refusal());
        }
        if !self.installed || self.attachment_preserved || self.closed_snapshot.is_some() {
            return Err("Retained provider has no current installed directory owner".into());
        }
        self.actor.pinned_launch_directory()
    }
    pub(super) fn invoke(&mut self, request: Invocation) -> Result<Value, String> {
        if request.method == "inspect" {
            self.remember_descriptor(&self.source)?;
            let previous_sources = self.retained_sources_for_publication()?;
            #[cfg(test)]
            tests::after_inspection_sources();
            return serde_json::to_value(ActorInspection {
                identity: self.identity.clone(),
                source: self.source.clone(),
                previous_sources,
                execution_console: self.execution_console.clone(),
                paired_holder: self.paired_holder.clone(),
                state: self.resident()?,
                launch_account_scope: self
                    .actor
                    .launch_account_scope()
                    .cloned()
                    .map_err(str::to_owned),
                execution_environment: self.environment.clone(),
                recovery_environment: self.recovery_environment.clone(),
            })
            .map_err(|error| error.to_string());
        }
        if matches!(request.method.as_str(), "attach" | "attach_close") {
            if request.epoch.is_some() {
                return Err("Attach must authenticate a new epoch; an existing attachment cannot upgrade its capability".into());
            }
            let close_only = request.method == "attach_close";
            if !close_only && self.source.launch.provider != crate::agent::Provider::Omp {
                self.actor
                    .launch_account_scope()
                    .map_err(str::to_owned)?
                    .revalidate()?;
            }
            let (source, expected): (chat::Session, Record) =
                serde_json::from_value(request.args).map_err(|error| error.to_string())?;
            if !expected.same_holder(&self.identity.record) {
                return Err(
                    "Retained attachment names another exact actor holder or provider".into(),
                );
            }
            if !self.issued(&source) {
                return Err(
                    "Retained actor source/account identity does not match this chat".into(),
                );
            }
            self.watcher.clear();
            self.actor.set_visible(false);
            self.epoch = uuid::Uuid::new_v4();
            self.close_only = close_only;
            self.attachment_preserved = false;
            self.proof = request.proof;
            self.publish_read_fence();
            if self.closed_snapshot.is_some() {
                self.publish_close()?;
            }
            return serde_json::to_value(self.attached()?).map_err(|error| error.to_string());
        }
        validate_attachment(&request, self.epoch, &self.proof, self.close_only)?;
        macro_rules! decode {
            ($type:ty) => {
                serde_json::from_value::<$type>(request.args).map_err(|error| error.to_string())?
            };
        }
        macro_rules! value {
            ($expression:expr) => {
                serde_json::to_value($expression).map_err(|error| error.to_string())
            };
        }
        if self.attachment_preserved
            && matches!(
                request.method.as_str(),
                "restart"
                    | "fence_session_stop"
                    | "close"
                    | "close_until"
                    | "close_if_revision"
                    | "close_if_idle"
                    | "close_if_idle_for_resume"
                    | "try_close_if_idle"
                    | "try_retire_idle_provider"
                    | "relocate_directory"
                    | "update_source"
            )
        {
            return Err("This attachment preserved provider ownership; authenticate a new attachment before changing it".into());
        }
        match request.method.as_str() {
            "watch" => Ok(Value::Null),
            "exit_recovery_queue" => {
                if !self.installed || !self.actor.is_completed() {
                    return Err("The retained provider's exit has not been proved".into());
                }
                let queue = self.actor.exited_recovery_queue();
                let digest = queue
                    .as_deref()
                    .map(|queue| self.publish_exit_queue(queue))
                    .transpose()?;
                value!(digest)
            }
            "presentation_codec" | "own_window_codec" => {
                let (version,) = decode!((u16,));
                value!(version == crate::terminal_ipc::PROTOCOL_VERSION)
            }
            "account_switch_generation"
            | "completed_account_options"
            | "account_switch_notice"
            | "restore_account_options"
            | "close_for_account_switch"
            | "restart"
            | "pinned_directory"
            | "capture_directory"
            | "relocate_directory"
            | "exit_output" => {
                Err("This retained actor protocol does not support this optional operation".into())
            }
            "recognize_sources" => {
                if !self.installed {
                    return Err("Retained source recognition requires installed ownership".into());
                }
                let (sources,) = decode!((Vec<chat::Session>,));
                if sources.is_empty() || sources.len() > 2 {
                    return Err("Retained source recognition requires one exact source pair".into());
                }
                // The journal and authenticated update_source path record exact
                // issued aliases. A descriptor another version repeats with less
                // is recognized; one that names another chat never is.
                // An unacknowledged outcome also issues the projections of the
                // conversation it followed, which the daemon publishes before
                // committing it, even after a reset replaced that conversation.
                // Once recognized, such a projection is a published alias like
                // any other: the census keeps naming it after the outcome is
                // acknowledged, until the daemon publishes a later one.
                let followed = {
                    let journal = self.journal.lock().unwrap_or_else(|p| p.into_inner());
                    let followed = journal.followed_sessions()?;
                    let mut issued = Vec::new();
                    for source in &sources {
                        let known = std::iter::once(&self.source)
                            .chain(&self.lineage)
                            .chain(journal.published_sources());
                        if source.names_one_of(known) {
                            continue;
                        }
                        if !self.follows(source, &followed) {
                            return Err(
                                "Retained execution source is not an exact issued alias".into()
                            );
                        }
                        issued.push(source.clone());
                    }
                    issued
                };
                for source in &followed {
                    self.remember_descriptor(source)?;
                }
                Ok(Value::Null)
            }
            "resolve_source" => {
                if !self.installed
                    || self.session_stopping
                    || self.closed_snapshot.is_some()
                    || self.actor.is_completed()
                {
                    return Err("This retained actor is not a live installed attachment".into());
                }
                let (source,) = decode!((chat::Session,));
                if !self.issued(&source) {
                    return Err(
                        "Retained source resolution requires an exact issued descriptor".into(),
                    );
                }
                value!(self.remember_publication(
                    self.actor.confirmed_session_id().as_deref(),
                    &retained_continuity(self.source.launch.provider)
                )?)
            }
            "execution_environment" => value!(self.environment.clone()),
            "state" => {
                #[cfg(any(test, feature = "test-support"))]
                {
                    self.state_reads.fetch_add(1, Ordering::Release);
                    if self
                        .fail_state_reads
                        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
                        .is_ok()
                    {
                        return Err("Temporary fixture observation failure".into());
                    }
                }
                let (after,) = decode!((u64,));
                if after == self.revision() {
                    Ok(Value::Null)
                } else {
                    value!(Some(self.resident_for_state()?))
                }
            }
            "outbox_unacked" => {
                let journal = self.journal.lock().unwrap_or_else(|p| p.into_inner());
                value!(journal.page(journal.acknowledged()?)?)
            }
            "outbox" => {
                let (after,) = decode!((u64,));
                value!(
                    self.journal
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .page(after)?
                )
            }
            "ack_loss" => {
                let (id,) = decode!((uuid::Uuid,));
                self.journal
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .ack_loss(id)?;
                self.changed.fetch_add(1, Ordering::Release);
                Ok(Value::Null)
            }
            "ack_outbox" => {
                let (through,) = decode!((u64,));
                self.journal
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .ack(through)?;
                self.changed.fetch_add(1, Ordering::Release);
                Ok(Value::Null)
            }
            "taken" => {
                let (names,) = decode!((Vec<String>,));
                value!(
                    self.journal
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .taken(names)
                )
            }
            "taken_or_pending" => {
                let (names,) = decode!((Vec<String>,));
                let journal = self.journal.lock().unwrap_or_else(|p| p.into_inner());
                let taken = journal.taken(names.clone());
                let pending = journal.pending_names(names);
                value!((taken, pending))
            }
            "input_receipt" => {
                let (identity,) = decode!((InputIdentity,));
                value!(
                    self.journal
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .input(&identity)?
                )
            }
            "input_receipts" => {
                let (identities,) = decode!((Vec<InputIdentity>,));
                if identities.len() > 65 {
                    return Err("Input receipt batch exceeds capacity".into());
                }
                let journal = self.journal.lock().unwrap_or_else(|p| p.into_inner());
                let mut receipts = Vec::new();
                for identity in identities {
                    if let Some(receipt) = journal.input(&identity)? {
                        receipts.push(receipt);
                    }
                }
                value!(receipts)
            }
            "acknowledged_inputs" => value!(
                self.journal
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .acknowledged_input_page()?
            ),
            "terminal_inputs" => value!(
                self.journal
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .terminal_input_page()?
            ),
            "retire_acknowledged_inputs" => {
                let (identities,) = decode!((Vec<InputIdentity>,));
                self.journal
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .retire_terminal_inputs(&identities)?;
                self.changed.fetch_add(1, Ordering::Release);
                Ok(Value::Null)
            }
            "ack_inputs" => {
                let (through,) = decode!((u64,));
                self.journal
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .retire_inputs(through)?;
                self.changed.fetch_add(1, Ordering::Release);
                Ok(Value::Null)
            }
            "input" => {
                // Installation is confirmed shortly after startup, so this
                // refusal clears: the proxy retransmits until it does or the
                // proxy settles the input.
                if !self.installed {
                    return Err(
                        "Retained actor installation is not confirmed; provider input is refused"
                            .into(),
                    );
                }
                let (identity, payload) = decode!((InputIdentity, Value));
                let intact = payload_digest(
                    &serde_json::to_vec(&payload).map_err(|error| error.to_string())?,
                ) == identity.hash;
                let mut journal = self.journal.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(receipt) = journal.input(&identity)? {
                    return value!(receipt);
                }
                // A refusal that waiting cannot change becomes the input's
                // receipt, so its caller hears it at once and no later copy
                // of the frame is admitted. Refusals that can clear, such as
                // a busy journal or a full completion queue, are answered
                // without a receipt and the proxy retransmits.
                macro_rules! refuse {
                    ($reason:expr, $detail:expr) => {{
                        tracing::warn!(
                            sequence = identity.sequence,
                            detail = %$detail,
                            "the retained actor refused an input"
                        );
                        let receipt = journal.refuse_unadmitted(&identity, $reason.into())?;
                        self.changed.fetch_add(1, Ordering::Release);
                        return value!(receipt);
                    }};
                }
                if !intact {
                    refuse!(DAMAGED_INPUT, "the input hash differs from its envelope");
                }
                if self.session_stopping {
                    refuse!(CLOSING_INPUT, "this actor lifetime is stopping");
                }
                if self.attachment_preserved {
                    refuse!(
                        HANDOVER_INPUT,
                        "this attachment preserved provider ownership for a successor"
                    );
                }
                if let Some(loss) = journal.loss()? {
                    refuse!(DISCONTINUOUS_INPUT, loss);
                }
                if self.pending.len() >= 65 {
                    return Err("Retained actor input completion capacity reached".into());
                }
                let payload = match serde_json::from_value::<InputPayload>(payload) {
                    Ok(payload) => payload,
                    // The frame is intact, so its sender speaks a protocol
                    // this helper does not.
                    Err(error) => refuse!(UNSUPPORTED_INPUT, error),
                };
                let (names, payload) = match payload {
                    InputPayload::Once { names, input } => (names, *input),
                    input => (Vec::new(), input),
                };
                if !journal::can_name(&names) {
                    refuse!(UNSUPPORTED_INPUT, "an input has too many or too long names");
                }
                if journal.was_given(&names) {
                    refuse!(ALREADY_TAKEN, "an earlier daemon gave some of it");
                }
                let provider = |run, command, decline_only, by_agent| {
                    let state = Arc::new(std::sync::atomic::AtomicU8::new(0));
                    let command = super::super::super::ActorCommand::RetainedProvider {
                        run,
                        command,
                        decline_only,
                        by_agent,
                        effects: state.clone(),
                    };
                    (command, run, run.map(|run| (run, state)))
                };
                let (command, run, effects) = match payload {
                    InputPayload::IdlePrompt { text, steer } => (
                        super::super::super::ActorCommand::CourierPrompt {
                            text,
                            entry: courier_entry(steer),
                            written: None,
                        },
                        None,
                        None,
                    ),
                    InputPayload::IdleCompact => (
                        super::super::super::ActorCommand::IdleCompact(None),
                        None,
                        None,
                    ),
                    InputPayload::TrackedCompact(request) => (
                        super::super::super::ActorCommand::IdleCompact(Some(request)),
                        None,
                        None,
                    ),
                    InputPayload::SendLimitHeldQueueNow => (
                        super::super::super::ActorCommand::SendLimitHeldQueueNow,
                        None,
                        None,
                    ),
                    InputPayload::Command {
                        run,
                        command,
                        decline_only,
                        by_agent,
                    } => provider(run, command, decline_only, by_agent),
                    InputPayload::Mailbox {
                        run, text, steer, ..
                    } => match run {
                        Some(_) if steer => {
                            refuse!(UNSUPPORTED_INPUT, "a run's prompt is never steered")
                        }
                        Some(run) => provider(
                            Some(run),
                            super::super::super::handle::mailbox_command(text),
                            false,
                            false,
                        ),
                        None => (
                            super::super::super::ActorCommand::CourierPrompt {
                                text,
                                entry: courier_entry(steer),
                                written: None,
                            },
                            None,
                            None,
                        ),
                    },
                    InputPayload::Interrupt {
                        run,
                        including_subagents,
                        by_owner,
                        by,
                    } => (
                        super::super::super::ActorCommand::Interrupt {
                            run,
                            including_subagents,
                            by_owner,
                            by,
                        },
                        None,
                        None,
                    ),
                    InputPayload::InterruptTurn { generation, by } => (
                        super::super::super::ActorCommand::InterruptTurn { generation, by },
                        None,
                        None,
                    ),
                    InputPayload::StopTask(item) => (
                        super::super::super::ActorCommand::StopTask(item),
                        None,
                        None,
                    ),
                    InputPayload::BranchBefore { item, name } => (
                        super::super::super::ActorCommand::BranchBefore { item, name },
                        None,
                        None,
                    ),
                    InputPayload::Reviewed(review) => (
                        super::super::super::ActorCommand::Reviewed(review),
                        None,
                        None,
                    ),
                    InputPayload::Note(note) => {
                        (super::super::super::ActorCommand::Note(note), None, None)
                    }
                    InputPayload::Pending(answer) => (
                        super::super::super::ActorCommand::Pending(answer),
                        None,
                        None,
                    ),
                    InputPayload::Once { .. } => {
                        refuse!(UNSUPPORTED_INPUT, "a named input is named again")
                    }
                };
                let receipt = journal.admit_with_run(&identity, run)?;
                journal.remember_names(&identity, names)?;
                self.changed.fetch_add(1, Ordering::Release);
                match self.actor.enqueue_actor(command) {
                    Ok(reply) => {
                        #[cfg(debug_assertions)]
                        let reply = match super::super::fixture_refusal::take_lateness() {
                            Some(lateness) => acknowledge_late(reply, lateness),
                            None => reply,
                        };
                        self.pending.push((identity, reply, effects))
                    }
                    Err(refusal) => {
                        tracing::warn!(
                            sequence = identity.sequence,
                            ?refusal,
                            "the retained actor admitted an input it could not run"
                        );
                        let reason = unrun_input_outcome(refusal);
                        journal.finish(&identity, InputState::Acknowledged(Err(reason.into())))?;
                        if let Some(run) = run {
                            journal.refuse_unexecuted_run(run)?;
                        }
                    }
                }
                value!(receipt)
            }
            "abandon_input" => {
                // The proxy gives up on an input whose delivery it could not
                // confirm. This helper decides its outcome once: the receipt
                // of an admitted input, or else a refusal that no later copy
                // of the frame can turn into an admission.
                let (identity, reason) = decode!((InputIdentity, String));
                let receipt = self
                    .journal
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .refuse_unadmitted(&identity, reason)?;
                self.changed.fetch_add(1, Ordering::Release);
                value!(receipt)
            }
            "snapshot" => {
                let (after,) = decode!((Option<u64>,));
                let reset = self.actor.0.cache.epoch();
                let mut snapshot = self.actor.snapshot(after);
                if let Some(snapshot) = &mut snapshot {
                    self.prepare_snapshot(snapshot)?;
                }
                if let (Some(reads), Some(snapshot)) = (&self.reads, &snapshot) {
                    reads.cache_serial_snapshot(snapshot.clone(), reset);
                }
                value!(snapshot)
            }
            // Not kept for other readers, as a snapshot is: they are shown
            // the window they share.
            "newest" => {
                let mut snapshot = self.actor.newest()?;
                self.prepare_snapshot(&mut snapshot)?;
                newest_answer(snapshot)
            }
            "presentation" => {
                let (id, after) = decode!((crate::model::TerminalId, Option<u64>));
                let response = self.presentation_response(id, after)?;
                value!(response)
            }
            "own_window" => {
                let (ask,) = decode!((chat::own_window::Ask,));
                value!(self.own_window(&ask)?)
            }
            "text_copy" => {
                let (source, offset) = decode!((chat::TextCopySource, u64));
                value!(self.actor.text_copy(&source, offset)?)
            }
            "file_query" => {
                let (command,) = decode!((Command,));
                value!(self.actor.file_query(&command)?)
            }
            "find" => {
                let (request,) = decode!((chat::find::Request,));
                value!(self.actor.find(&request)?)
            }
            "unread" => {
                let (received, again) = decode!((u64, Vec<String>));
                value!(self.actor.unread_after(received, &again)?)
            }
            chat::asked::METHOD => {
                let (since,) = decode!((u64,));
                value!(self.actor.asked(since)?)
            }
            "visible" => {
                let (visible,) = decode!((bool,));
                self.actor
                    .set_visible(visible && !self.attachment_preserved);
                Ok(Value::Null)
            }
            "observe" => {
                self.actor.observe_next_update();
                Ok(Value::Null)
            }
            // The daemon keeps the schedule of an exited conversation; this
            // shows what is left of it once the reader stopped some.
            "show_schedule" => {
                let (schedule,) = decode!((chat::Schedule,));
                value!(!self.attachment_preserved && self.actor.show_settled_schedule(schedule))
            }
            "readiness" => value!(self.actor.check_update_readiness()?),
            "mode_wait" => value!(self.actor.mode_wait()?),
            "commit" => {
                // Installation publishes a real retained capability for the
                // exact issued descriptor, even if it still has no thread ID.
                // Seal that pre-ID alias before confirmation can replace its
                // current projection. This survives HOST loss in this helper;
                // it is not a disk-resume claim after the helper itself dies.
                let continuity = retained_continuity(self.source.launch.provider);
                let published = published_source(&self.source, None, &continuity);
                let mut lineage = self.lineage.clone();
                if published != self.source && !lineage.contains(&published) {
                    lineage.push(published);
                }
                validate_source_lineage(&lineage)?;
                for source in &lineage {
                    self.remember_descriptor(source)?;
                }
                self.lineage = lineage;
                self.installed = true;
                confirm_installed_snapshot_with(
                    &mut self.actor.0.state.lock().unwrap_or_else(|p| p.into_inner()),
                    continuity,
                );
                self.publish_read_fence();
                self.changed.fetch_add(1, Ordering::Release);
                Ok(Value::Null)
            }
            "preserve" => {
                if !self.installed {
                    return Err("Cannot preserve an uninstalled actor".into());
                }
                if self.session_stopping {
                    return Err("This actor lifetime is stopping; ownership cannot be preserved for a successor".into());
                }
                if !self.attachment_preserved {
                    self.actor.set_visible(false);
                    self.attachment_preserved = true;
                    self.changed.fetch_add(1, Ordering::Release);
                }
                Ok(Value::Null)
            }
            "update_source" => {
                let (source, console, pair) = decode!((
                    chat::Session,
                    Option<crate::model::LaunchRecipe>,
                    Option<crate::terminal::holder::Record>
                ));
                if self.close_only
                    && (!close_only_terminal_projection(
                        &self.source,
                        &source,
                        &self.proof,
                        self.paired_holder.is_none() && self.execution_console.is_none(),
                    ) || console != self.execution_console
                        || pair != self.paired_holder)
                {
                    return Err(
                        "Close-only source projection cannot change paired ownership".into(),
                    );
                }
                // Kept in this helper's own words: a daemon of another
                // version repeats a source without what it doesn't know.
                let mut permitted = self.published_sources();
                permitted.push(self.source.clone());
                for issued in &mut permitted {
                    issued.proof = Some(self.proof.clone());
                    issued.terminal.clone_from(&source.terminal);
                }
                let named = permitted
                    .iter()
                    .position(|issued| *issued == source)
                    .or_else(|| {
                        permitted
                            .iter()
                            .rposition(|issued| issued.names_same_chat(&source))
                    });
                let Some(source) = named.map(|index| permitted.swap_remove(index)) else {
                    return Err(
                        "Retained source update changed provider/account/issued recipe identity"
                            .into(),
                    );
                };
                validate_pair(
                    &source,
                    console.as_ref(),
                    pair.as_ref(),
                    self.paired_holder.as_ref(),
                )?;
                let mut lineage = self.published_sources();
                if source != self.source && !lineage.contains(&self.source) {
                    lineage.push(self.source.clone());
                }
                validate_source_lineage(&lineage)?;
                for previous in &lineage {
                    self.remember_descriptor(previous)?;
                }
                self.remember_descriptor(&source)?;
                self.lineage = lineage;
                self.source = source;
                self.execution_console = console;
                self.paired_holder = pair;
                self.publish_read_fence();
                Ok(Value::Null)
            }
            "close_if_idle" => {
                let (generation, carry_limit_queue) =
                    match request.args.as_array().map(Vec::as_slice) {
                        Some([generation]) => (generation.as_u64(), false),
                        Some([generation, Value::Object(options)]) => (
                            generation.as_u64(),
                            options
                                .get("carry_limit_queue")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                        ),
                        _ => (None, false),
                    };
                let generation = generation.ok_or("Invalid close_if_idle arguments")?;
                value!(self.close_if_idle_for_resume_with(
                    generation,
                    IdleClose::Default,
                    carry_limit_queue,
                )?)
            }
            "try_retire_idle_provider" => {
                let (generation, spare, expires_at) = decode!((u64, bool, Duration));
                let detached = if spare {
                    DetachedWork::Spare
                } else {
                    DetachedWork::Stop
                };
                value!(self.try_close_if_idle(
                    generation,
                    IdleClose::Retirement {
                        detached,
                        expires_at,
                    },
                )?)
            }
            "close_if_idle_for_resume" | "try_close_if_idle" => {
                // `[generation, spare]` decides what the provider leaves
                // running, as `close` does. A daemon that sends only the
                // generation keeps the original disposal policy. An optional
                // trailing options object may carry `carry_limit_queue`.
                let (args, carry_limit_queue) = match request.args.as_array().map(Vec::as_slice) {
                    Some([rest @ .., Value::Object(options)])
                        if request.method == "close_if_idle_for_resume" =>
                    {
                        (
                            Some(rest),
                            options
                                .get("carry_limit_queue")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                        )
                    }
                    other => (other, false),
                };
                let (generation, detached) = match args {
                    Some([generation]) => (generation.as_u64(), None),
                    #[cfg(target_os = "macos")]
                    Some([generation, Value::Bool(true), Value::String(scope)])
                        if scope == SCOPED_CLOSE =>
                    {
                        (generation.as_u64(), Some(DetachedWork::Spare))
                    }
                    #[cfg(target_os = "macos")]
                    Some([_, Value::Bool(true)]) => {
                        return Err(
                            "Sparing detached provider work requires a scoped close client".into(),
                        );
                    }
                    Some([generation, Value::Bool(spare)]) => (
                        generation.as_u64(),
                        Some(if *spare {
                            DetachedWork::Spare
                        } else {
                            DetachedWork::Stop
                        }),
                    ),
                    _ => (None, None),
                };
                let generation = generation
                    .ok_or("Conditional close takes a generation and an optional spare")?;
                if request.method == "close_if_idle_for_resume" {
                    let mode = IdleClose::AccountSwitch(
                        detached.ok_or("Account switching requires a detached work decision")?,
                    );
                    value!(self.close_if_idle_for_resume_with(
                        generation,
                        mode,
                        carry_limit_queue
                    )?)
                } else {
                    let mode = detached.map_or(IdleClose::Default, IdleClose::Capacity);
                    value!(self.try_close_if_idle(generation, mode)?)
                }
            }
            "close" => {
                // `[true]` leaves what the provider leaves running when it
                // quits. A daemon that sends no decision stops everything, as
                // before.
                let mut detached = if request.args.get(0).and_then(Value::as_bool) == Some(true) {
                    DetachedWork::Spare
                } else {
                    DetachedWork::Stop
                };
                #[cfg(target_os = "macos")]
                {
                    if detached == DetachedWork::Spare
                        && request.args.get(1).and_then(Value::as_str) != Some(SCOPED_CLOSE)
                    {
                        return Err(
                            "Sparing detached provider work requires a scoped close client".into(),
                        );
                    }
                    self.ensure_close_scope(detached)?;
                }
                if self.closed_snapshot.is_none() {
                    // The provider's scope holds what it detached, too.
                    self.actor.decide_detached_work(detached);
                    // A daemon from before close causes sends none, and the
                    // turn the close stops reads as no one's stop.
                    if let Some(by) = close_cause(&request.args) {
                        self.actor.decide_close_cause(by);
                    }
                    self.actor.close()?;
                    // A provider something else killed, such as the system
                    // for memory, leaves nothing running: what it left would
                    // hold the memory it needed.
                    if self.actor.provider_was_force_stopped() {
                        detached = DetachedWork::Stop;
                    }
                    // Only once the provider is gone: until then, the helper's
                    // exit must prove it is by stopping everything.
                    self.detached = detached;
                    self.reap_provider_orphans()?;
                    self.finish_inputs();
                }
                value!(self.publish_close()?)
            }
            "retire" => {
                self.check_retirement()?;
                // The reducer and its final input completions have stopped.
                // Keep the journal locked/sealed across the exact retirement
                // receipt and cache disposition. A failed publication retains
                // both helper ownership and the non-disposable evidence.
                let continuity = self.installed_continuity();
                self.remember_publication(
                    self.actor.confirmed_session_id().as_deref(),
                    &continuity,
                )?;
                self.session_stopping = true;
                // Publication is single-threaded in this helper and the actor
                // is already closed. Collect aliases before holding the journal
                // lock across the retirement receipt/cache disposition.
                self.remember_descriptor(&self.source)?;
                let mut previous_sources = self.retained_sources_for_publication()?;
                if !previous_sources.contains(&self.source) {
                    previous_sources.push(self.source.clone());
                }
                let confirmed = self.actor.confirmed_session_id();
                let mut journal = self.journal.lock().unwrap_or_else(|p| p.into_inner());
                journal.seal_for_retirement()?;
                let source = published_source(&self.source, confirmed.as_deref(), &continuity);
                final_snapshot::publish_retirement(
                    RetirementReceipt {
                        installed: self.installed,
                        identity: self.identity.clone(),
                        proof: self.proof.clone(),
                        source,
                        previous_sources,
                        launch_account_scope: self
                            .actor
                            .launch_account_scope()
                            .cloned()
                            .map_err(str::to_owned),
                        confirmed_session: confirmed,
                        paired_holder: self.paired_holder.clone(),
                        #[cfg(target_os = "macos")]
                        detached_cleanup_proved: self.actor.detached_cleanup_proved(),
                    },
                    &self.source,
                )?;
                self.retirement_published = true;
                if self.installed {
                    journal.allow_retired_cache_removal()?;
                }
                Ok(Value::Null)
            }
            _ => Err(UNKNOWN_METHOD.into()),
        }
    }
    pub(super) fn check_retirement(&self) -> Result<(), String> {
        if self.closed_snapshot.is_none() {
            return Err("Stop the exact retained provider before retiring its helper".into());
        }
        let journal = self.journal.lock().unwrap_or_else(|p| p.into_inner());
        if journal.latest()? != journal.acknowledged()?
            || journal
                .continuity_loss()?
                .as_ref()
                .is_some_and(|loss| !loss.acknowledged)
        {
            return Err(
                "Final retained outcomes must be durably acknowledged before helper retirement"
                    .into(),
            );
        }
        Ok(())
    }
    pub(super) fn close_if_idle_for_resume_with(
        &mut self,
        generation: u64,
        mode: IdleClose,
        carry_limit_queue: bool,
    ) -> Result<Box<ClosePublication>, String> {
        match self.try_close_if_idle_with(generation, mode, carry_limit_queue)? {
            ConditionalClosePublication::Changed => Err(IDLE_CLOSE_CHANGED.into()),
            ConditionalClosePublication::Closed(publication) => Ok(publication),
        }
    }

    pub(super) fn try_close_if_idle(
        &mut self,
        generation: u64,
        mode: IdleClose,
    ) -> Result<ConditionalClosePublication, String> {
        self.try_close_if_idle_with(generation, mode, false)
    }

    fn try_close_if_idle_with(
        &mut self,
        generation: u64,
        mode: IdleClose,
        carry_limit_queue: bool,
    ) -> Result<ConditionalClosePublication, String> {
        let detached = mode.detached_work();
        #[cfg(target_os = "macos")]
        self.ensure_close_scope(detached.unwrap_or(DetachedWork::Stop))?;
        let retirement = matches!(mode, IdleClose::Retirement { .. });
        if self.closed_snapshot.is_none() {
            if !self.pending.is_empty() {
                if retirement {
                    return Ok(ConditionalClosePublication::Changed);
                }
                if matches!(mode, IdleClose::Capacity(_)) {
                    return Err("Retained provider input still awaits acknowledgement".into());
                }
            }
            let closed = match mode {
                IdleClose::Default => {
                    match self
                        .actor
                        .try_close_if_idle_with(generation, carry_limit_queue)?
                    {
                        IdleCloseOutcome::Granted => true,
                        IdleCloseOutcome::Changed => false,
                        IdleCloseOutcome::Unready => return Err(IDLE_CLOSE_UNREADY.into()),
                    }
                }
                IdleClose::Capacity(detached) => {
                    self.actor.try_stop_if_idle(generation, detached)?
                }
                IdleClose::AccountSwitch(detached) => match self
                    .actor
                    .try_close_if_idle_for_resume_with(generation, detached, carry_limit_queue)?
                {
                    IdleCloseOutcome::Granted => true,
                    IdleCloseOutcome::Changed => false,
                    IdleCloseOutcome::Unready => return Err(IDLE_CLOSE_UNREADY.into()),
                },
                IdleClose::Retirement { .. } => {
                    if self.actor.claim_idle_close(generation, mode)? != IdleCloseOutcome::Granted {
                        return Ok(ConditionalClosePublication::Changed);
                    }
                    self.changed.fetch_add(1, Ordering::Release);
                    self.actor.close()?;
                    true
                }
            };
            if !closed {
                return Ok(ConditionalClosePublication::Changed);
            }
            if let Some(detached) = detached {
                // As in `close`: what a killed provider left would hold the
                // memory it needed.
                self.detached = if self.actor.provider_was_force_stopped() {
                    DetachedWork::Stop
                } else {
                    detached
                };
            }
            self.reap_provider_orphans()?;
            self.finish_inputs();
        } else if retirement && !self.actor.0.provider_parked.load(Ordering::Acquire) {
            return Ok(ConditionalClosePublication::Changed);
        }
        self.publish_close()
            .map(|publication| ConditionalClosePublication::Closed(Box::new(publication)))
    }
    #[cfg(target_os = "macos")]
    pub(super) fn ensure_close_scope(&self, detached: DetachedWork) -> Result<(), String> {
        if self.closed_snapshot.is_some()
            && detached == DetachedWork::Stop
            && !self.actor.detached_cleanup_proved()
        {
            self.actor.stop_observed_detached()?;
            return Err("The previous close did not prove detached provider cleanup".into());
        }
        Ok(())
    }

    pub(super) fn reap_provider_orphans(&self) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        if self.detached == DetachedWork::Stop {
            // An actor may have exited while its detached-work disposition
            // was still undecided. Its joined worker handed the watch back.
            self.actor.stop_observed_detached()?;
        }
        reap_orphans(self.detached, self.actor.detached_cleanup_proved())
    }

    /// Makes a snapshot of the actor ready to leave this helper: it says that
    /// continuity was lost, and the alias it names is committed first.
    fn prepare_snapshot(&self, snapshot: &mut Snapshot) -> Result<(), String> {
        let loss = self
            .journal
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .continuity_loss()?;
        if let Some(loss) = loss {
            snapshot.error = Some(loss.reason);
            snapshot.ready = false;
        }
        self.remember_publication(snapshot.session_id.as_deref(), &snapshot.native_continuity)?;
        Ok(())
    }

    pub(super) fn publish_exit_queue(
        &mut self,
        queue: &[chat::QueuedMessage],
    ) -> Result<[u8; 32], String> {
        if let Some(digest) = self.published_exit_queue {
            return Ok(digest);
        }
        let digest = final_snapshot::save_recovery_queue(&self.identity.record, queue)?;
        self.published_exit_queue = Some(digest);
        Ok(digest)
    }

    /// What the closed actor leaves: the window its readers share, and the
    /// newest messages where that ends before them.
    pub(super) fn final_windows(
        &self,
    ) -> Result<(Snapshot, Option<final_snapshot::Newest>), String> {
        if let Some(snapshot) = &self.closed_snapshot {
            return Ok((
                snapshot.as_ref().clone(),
                self.closed_newest.as_deref().cloned(),
            ));
        }
        let mut snapshot = self
            .actor
            .snapshot(None)
            .ok_or("The actor has no final publication")?;
        if let Some(loss) = self
            .journal
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .continuity_loss()?
        {
            snapshot.error = Some(loss.reason.clone());
        }
        let newest = snapshot
            .has_later
            .then(|| self.actor.newest())
            .transpose()
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "could not read the newest messages of a chat that ended");
                None
            })
            .map(final_snapshot::Newest::of);
        Ok((snapshot, newest))
    }

    pub(super) fn publish_close(&mut self) -> Result<ClosePublication, String> {
        let (snapshot, newest) = self.final_windows()?;
        self.remember_publication(snapshot.session_id.as_deref(), &snapshot.native_continuity)?;
        // A closing actor may be adopted by a new authenticated daemon before
        // its last semantic ACK. Refresh receipt authority without changing
        // the exact immutable final publication.
        let previous_sources = self.retained_sources_for_publication()?;
        let recovery = self.actor.exited_recovery_queue();
        if let Some(recovery) = &recovery
            && recovery.as_ref() != snapshot.queued_messages.as_slice()
        {
            self.publish_exit_queue(recovery)?;
        }
        let newest = final_snapshot::save(
            self.installed,
            &self.identity,
            &self.proof,
            &self.source,
            &previous_sources,
            self.paired_holder.as_ref(),
            self.actor.launch_account_scope(),
            self.actor.confirmed_session_id().as_deref(),
            &snapshot,
            newest,
            self.published_exit_queue,
            recovery.as_deref() == Some(snapshot.queued_messages.as_slice()),
            self.actor.stopped_claude_settings(),
            self.actor.stopped_antigravity_settings(),
            #[cfg(target_os = "macos")]
            self.actor.detached_cleanup_proved(),
        )?;
        self.closed_snapshot = Some(Arc::new(snapshot.clone()));
        self.closed_newest = newest.clone().map(Arc::new);
        Ok(ClosePublication {
            snapshot,
            newest,
            resident: self.resident()?,
            #[cfg(target_os = "macos")]
            detached_cleanup_proved: self.actor.detached_cleanup_proved(),
        })
    }
    pub(super) fn publish_read_fence(&self) {
        if let Some(reads) = &self.reads {
            reads.publish(self);
        }
    }

    pub(super) fn remove_discovery(&self) -> Result<(), String> {
        if std::fs::symlink_metadata(&self.socket)
            .is_ok_and(|metadata| (metadata.dev(), metadata.ino()) == self.socket_identity)
        {
            match std::fs::remove_file(&self.socket) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.to_string()),
            }
        }
        self.identity
            .record
            .remove_record(&registry::directory(Kind::Native)?)
            .map_err(|error| error.to_string())
    }

    pub(super) fn cleanup_after_failure(&mut self) {
        self.reads = None;
        if self.detached == DetachedWork::Stop {
            self.actor.decide_detached_work(DetachedWork::Stop);
            let _ = self.actor.close();
            #[cfg(target_os = "macos")]
            let _ = self.actor.stop_observed_detached();
        }
        if !self.installed || self.retirement_published {
            let _ = self.remove_discovery();
        }
    }

    /// `children` wakes the loop to reap exited orphans; see [`OrphanSweep`].
    pub(super) fn serve(
        &mut self,
        startup: UnixStream,
        children: Option<ChildEvents>,
    ) -> Result<(), String> {
        let served = (|| -> Result<(), String> {
            let reads = Arc::new(reads::Reads::new(self, &startup)?);
            send(
                &startup,
                &Ok::<_, String>(self.attached()?),
                Duration::from_secs(30),
            )?;
            self.listener
                .set_nonblocking(true)
                .map_err(|error| error.to_string())?;
            let connections = connections::Connections::new()?;
            let listening = connections.listen(&self.listener, reads.clone())?;
            self.reads = Some(reads.clone());
            let mut orphans = OrphanSweep::new(children);
            let mut child_exited = false;
            let mut trim = crate::heap::Trim::default();
            'serve: loop {
                orphans.run_if_due(std::mem::take(&mut child_exited));
                trim.run_if_due();
                self.finish_inputs();
                reads.announce_when_readable(&self.actor);
                if !self.installed && disconnected(&startup)? {
                    self.actor.close()?;
                    self.reap_provider_orphans()?;
                    break;
                }
                let mut events = vec![libc::pollfd {
                    fd: connections.wakeup(),
                    events: libc::POLLIN,
                    revents: 0,
                }];
                if !self.installed {
                    // XNU only registers the read filter when a read or hangup
                    // event is requested; Linux ignores POLLHUP in `events` and
                    // always reports hangup in `revents`.
                    events.push(libc::pollfd {
                        fd: startup.as_raw_fd(),
                        events: libc::POLLHUP,
                        revents: 0,
                    });
                }
                let exits = orphans.wakeup().map(|fd| {
                    events.push(libc::pollfd {
                        fd,
                        events: libc::POLLIN,
                        revents: 0,
                    });
                    events.len() - 1
                });
                // Input completion and the Store becoming available have no
                // wakeup of their own. Poll only when a caller needs either.
                let mut wait = [orphans.until_due(), trim.until_due()]
                    .into_iter()
                    .flatten()
                    .min();
                if !self.pending.is_empty() || reads.needs_refresh() {
                    wait = Some(wait.map_or(INPUT_COMPLETION_POLL, |wait| {
                        wait.min(INPUT_COMPLETION_POLL)
                    }));
                }
                let millis = wait.map_or(-1, |wait| {
                    wait.as_millis().saturating_add(1).min(i32::MAX as u128) as i32
                });
                // SAFETY: `events` stays live and initialized for this finite poll.
                if unsafe { libc::poll(events.as_mut_ptr(), events.len() as libc::nfds_t, millis) }
                    < 0
                {
                    let error = std::io::Error::last_os_error();
                    if error.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(error.to_string());
                }
                child_exited = exits.is_some_and(|index| events[index].revents != 0);
                listening.check()?;
                while let Some(call) = connections.next() {
                    let _timing = call.timing();
                    // As before each accept: a hung-up uninstalled helper serves
                    // nothing more, so a queued `install` cannot outlive it.
                    if !self.installed && disconnected(&startup)? {
                        continue 'serve;
                    }
                    self.finish_inputs();
                    if call.method() == "pinned_directory" {
                        let (request, reply) = call.into_parts();
                        reply.send(connections::Answer::Directory(
                            self.pinned_launch_directory(&request),
                        ));
                        orphans.run();
                        continue;
                    }
                    let (request, reply) = call.into_parts();
                    let close = request.method == "retire";
                    if request.method == "presentation_binary" {
                        let response = self.binary_presentation(request).map(Box::new);
                        reply.send(connections::Answer::Binary(response));
                        orphans.run();
                        continue;
                    }
                    if request.method == "own_window_binary" {
                        let response = self.binary_own_window(request).map(Box::new);
                        reply.send(connections::Answer::OwnWindow(response));
                        orphans.run();
                        continue;
                    }
                    if request.method == "watch" {
                        let watch = self.invoke(request).and_then(|_| self.watcher.subscribe());
                        if watch.is_ok() {
                            self.actor.wake();
                        }
                        reply.send(connections::Answer::Watch(watch));
                        orphans.run();
                        continue;
                    }
                    let revision = self.revision();
                    let settled = (self.installed, self.closed_snapshot.is_some());
                    let response = self.invoke(request);
                    // Reading the saved conversation, and closing it, leave
                    // free memory all over the heap of a helper that may then
                    // wait for days.
                    if (self.installed, self.closed_snapshot.is_some()) != settled {
                        trim.after_work();
                    }
                    if self.revision() != revision {
                        self.watcher.notify();
                    }
                    // Only an explicit retirement after durable semantic ACK exits
                    // the helper; a lost provider-close reply retains its journal.
                    let finished = close && response.is_ok();
                    if finished {
                        reads.stop();
                        // Remove the socket and discovery record immediately
                        // after publishing `.retired` and before waiting on
                        // reply delivery so a helper killed during teardown
                        // cannot leave stale discovery behind.
                        let _ = self.remove_discovery();
                    }
                    let delivery = reply.send(connections::Answer::Value(response));
                    if finished {
                        delivery.wait();
                        break 'serve;
                    }
                    orphans.run();
                }
                // A queued call can share the wake for an acceptor failure.
                listening.check()?;
            }
            drop(listening);
            self.reads = None;
            Ok(())
        })();
        if let Err(error) = served {
            self.cleanup_after_failure();
            return Err(error);
        }
        self.remove_discovery()
    }
}

/// Who closed the chat, from the object the daemon puts after the `close`
/// arguments a helper reads by position. A cause this helper doesn't know is
/// no cause.
pub(super) fn close_cause(args: &Value) -> Option<chat::StopCause> {
    args.as_array()?
        .iter()
        .find_map(|arg| serde_json::from_value(arg.get(CLOSE_CAUSE)?.clone()).ok())
}
