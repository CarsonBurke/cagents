//! Pane creation, terminal launch/attachment, pane duplication, and link/browser opening for [`Cagents`].

use super::*;
use cosmic::app::Task;

enum TerminalStartOutcome {
    Started(Box<StartedTerminal>),
    AlreadyClosed {
        directory: saved_terminal::Directory,
    },
}

/// What the page in pane `opener` asked to open.
#[cfg(target_os = "linux")]
pub(super) struct OpenedByPage {
    pub(super) opener: CardId,
    /// The person goes on reading the page meanwhile.
    pub(super) background: bool,
    /// The window it has open already. Without one, its address opens afresh.
    pub(super) window: Option<crate::browser::PageWindow>,
}

impl Cagents {
    /// Plan where to start and which shared source the daemon must replace.
    /// If the source no longer matches, report the terminal the pane still names.
    pub(super) fn plan_terminal_start(
        &self,
        card: CardId,
        session: &TerminalSession,
        intent: TerminalStartIntent,
        reservation: Option<&terminal_save::Reservation>,
        device: bool,
    ) -> Result<TerminalStartPlan, TerminalId> {
        if reservation.is_some_and(
            |reservation| !matches!(&reservation.pane.kind, CardKind::Terminal(current) if current.id == session.id),
        ) {
            return Err(session.id);
        }

        let explicit_retry = intent == TerminalStartIntent::Retry;
        let has_live_proof = || session.continuity.live_proof().is_some();
        let route = if self.attaches_as_shared(card) && (!explicit_retry || reservation.is_some()) {
            TerminalStartRoute::Shared
        } else if device && has_live_proof() {
            TerminalStartRoute::Device
        } else {
            TerminalStartRoute::Reconcile
        };
        // A registry-listed pane can need a capture even before this window
        // has projected it as a shared attachment.
        let (terminal, retry_source) =
            if explicit_retry && reservation.is_none() && self.pane_is_shared(card) {
                let terminal = if has_live_proof() {
                    session.id
                } else {
                    session.predecessor.unwrap_or(session.id)
                };
                let capture = self
                    .capture_shared_terminal_retry(card, terminal)
                    .ok_or(terminal)?;
                (terminal, Some(capture))
            } else {
                (session.id, None)
            };
        Ok(TerminalStartPlan {
            route,
            terminal,
            retry_source,
        })
    }

    /// Collects all open, non-ended, not-yet-attached terminal sources on the
    /// same device as `card` so one read-only inventory and lineage pass covers
    /// every saved terminal pane in the window.
    pub(super) fn recovery_sources_for_card(
        &self,
        card: CardId,
        primary: &TerminalSession,
    ) -> Vec<TerminalSession> {
        let device = self.card_device(card);
        let mut sources = vec![primary.clone()];
        let mut seen: HashMap<TerminalId, Vec<usize>> = HashMap::new();
        seen.insert(primary.id, vec![0]);
        for state in &self.durable.cards {
            if state.id == card || !state.existence.is_open() {
                continue;
            }
            let CardKind::Terminal(session) = &state.kind else {
                continue;
            };
            if terminal_ended(session)
                || matches!(self.cards.get(&state.id), Some(CardRuntime::Terminal(_)))
                || self.card_device(state.id) != device
            {
                continue;
            }
            let entry = seen.entry(session.id).or_default();
            if !entry.iter().any(|&index| sources[index] == *session) {
                entry.push(sources.len());
                sources.push(session.clone());
            }
        }
        sources
    }

    pub(super) fn start_terminal(
        &self,
        card: CardId,
        session: TerminalSession,
        visible: bool,
        intent: TerminalStartIntent,
    ) -> Task<Message> {
        let explicit_retry = intent == TerminalStartIntent::Retry;
        if self.terminal_start_held(card, explicit_retry) {
            return Task::none();
        }
        // A restored recipe is presentation until its exact attachment has
        // been resolved; visibility alone must never execute it.
        if !explicit_retry && self.saved_terminal_current(card).is_some() {
            return Task::none();
        }
        let reservation = self.terminal_save_reservation(card);
        let admission = match self.workspace_write_admission() {
            None if explicit_retry || reservation.is_some() => return Task::none(),
            Some(admission)
                if explicit_retry
                    || !self
                        .startup_gate
                        .initial_panes
                        .existing_only(card, session.id) =>
            {
                Some(admission)
            }
            // A recovered pane can still attach to its exact issued owner.
            _ => None,
        };
        // Explicit user open/retry must never reuse an earlier cached inventory.
        if intent != TerminalStartIntent::Background {
            self.recovery_inventory.invalidate();
        }
        // Recovery can replace the identity this start ends up with, so
        // adoption has to know a start is outstanding before the task runs.
        self.begin_terminal_start(card);
        tracing::debug!(target: "cagents::pane_open", stage = "start_dispatched", ?card);
        let config = self.terminal_config(visible);
        let sender = self.terminal_adoption.wake_tx.clone();
        let inventory = self.recovery_inventory.clone();
        let window_sources = if intent == TerminalStartIntent::Background {
            self.recovery_sources_for_card(card, &session)
        } else {
            Vec::new()
        };
        // The card's own device, resolved here where the card is known. One
        // that isn't connected fails the start rather than reaching another.
        let endpoint = match self.card_endpoint(card) {
            Ok(endpoint) => endpoint,
            Err(unavailable) => {
                return cosmic::task::message(Message::TerminalStarted {
                    card,
                    intent,
                    terminal: session.id,
                    result: Err(unavailable.to_string()),
                });
            }
        };
        let TerminalStartPlan {
            route,
            terminal,
            retry_source,
        } = match self.plan_terminal_start(
            card,
            &session,
            intent,
            reservation.as_ref(),
            endpoint.is_remote(),
        ) {
            Ok(plan) => plan,
            Err(terminal) => {
                return cosmic::task::message(Message::TerminalStarted {
                    card,
                    intent,
                    terminal,
                    result: Err(SHARED_TERMINAL_DISCONNECTED.into()),
                });
            }
        };
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                let Some(admission) = admission else {
                    return if intent == TerminalStartIntent::Background {
                        attach_initial_terminal_batched(
                            endpoint,
                            card,
                            session,
                            sender,
                            &inventory,
                            &window_sources,
                        )
                    } else {
                        attach_initial_terminal(endpoint, card, session, sender)
                    }
                    .map(|started| TerminalStartOutcome::Started(Box::new(started)))
                    .map_err(RestoredAttachError::into_reason);
                };
                let mut created = false;
                let mut save_failure = None;
                let (recovered, mode) = if route == TerminalStartRoute::Shared {
                    if let Some(reservation) = reservation {
                        let crate::terminal::ReadyDaemon { socket, mut client } =
                            crate::terminal::connect_ready_daemon_at(
                                endpoint,
                                crate::notifications::Application::Cagents,
                            )
                            .map_err(|error| error.to_string())?;
                        let (hosted, failure) = terminal_save::complete(
                            &admission,
                            endpoint,
                            &mut client,
                            reservation,
                            &session,
                            config.clone().into(),
                        )?;
                        save_failure = failure;
                        created = save_failure.is_none();
                        shared_terminal_attachment(hosted.session, client.proof().clone(), socket)
                    } else if intent == TerminalStartIntent::Background {
                        hosted_shared_terminal_batched(
                            endpoint,
                            &session,
                            &inventory,
                            &window_sources,
                        )
                        .map_err(RestoredAttachError::into_reason)?
                    } else {
                        let crate::terminal::ReadyDaemon { socket, mut client } =
                            crate::terminal::connect_ready_daemon_at(
                                endpoint,
                                crate::notifications::Application::Cagents,
                            )
                            .map_err(|error| error.to_string())?;
                        // Name what the daemon shows about a terminal it no
                        // longer lists, rather than a reconnect it can't make.
                        let hosted =
                            daemon_recovery::hosted_proving_absence(&session, &mut client)?;
                        shared_terminal_attachment(hosted.session, client.proof().clone(), socket)
                    }
                } else if route == TerminalStartRoute::Device {
                    let requested = intent != TerminalStartIntent::Background;
                    match recover_device_terminal(
                        endpoint,
                        session.clone(),
                        requested.then(|| crate::terminal_ipc::named::TerminalRecoveryOpen {
                            explicit_retry,
                            options: config.clone().into(),
                            capture: retry_source.clone().map(Box::new),
                        }),
                    )? {
                        Some(recovered) => recovered,
                        None if !explicit_retry => {
                            let socket = endpoint.existing_socket_path().ok();
                            let directory = saved_terminal::saved_directory_for(
                                &session.launch.working_directory,
                                socket.as_deref(),
                                true,
                            );
                            return Ok(TerminalStartOutcome::AlreadyClosed { directory });
                        }
                        None => {
                            return Err(
                                "The device no longer hosts this terminal. Reconnect it to continue."
                                    .into(),
                            );
                        }
                    }
                } else {
                    recover_terminal(endpoint, session, explicit_retry)?
                };
                if mode == TerminalStartMode::AlreadyClosed {
                    let directory = saved_terminal::saved_directory_for(
                        &recovered.session.launch.working_directory,
                        recovered.socket.as_deref(),
                        endpoint.is_remote(),
                    );
                    drop(recovered);
                    return Ok(TerminalStartOutcome::AlreadyClosed { directory });
                }
                tracing::debug!(target: "cagents::pane_open", stage = "recovered", ?card, ?route, terminal = %recovered.session.id);
                let mut started = open_terminal(
                    endpoint,
                    Some(&admission),
                    card,
                    recovered,
                    mode,
                    config,
                    sender,
                    created,
                    retry_source,
                )?;
                started.save_failure = save_failure;
                tracing::debug!(target: "cagents::pane_open", stage = "attached", ?card, terminal = %started.session.id);
                Ok(TerminalStartOutcome::Started(Box::new(started)))
            })
            .await
            .map_err(|error| format!("terminal worker join failed: {error}"))
            .and_then(|result| result);
            match result {
                Ok(TerminalStartOutcome::Started(started)) => Message::TerminalStarted {
                    card,
                    intent,
                    terminal,
                    result: Ok(started),
                },
                Ok(TerminalStartOutcome::AlreadyClosed { directory }) => {
                    Message::TerminalAlreadyClosed {
                        card,
                        terminal,
                        directory,
                    }
                }
                Err(error) => Message::TerminalStarted {
                    card,
                    intent,
                    terminal,
                    result: Err(error),
                },
            }
        })
    }

    /// Attaches a restored agent terminal that is not on screen, so its row
    /// reports what the agent is doing before anyone opens the card. Only a
    /// terminal the daemon still hosts is attached: launching one again is the
    /// user's decision, made by opening the card.
    ///
    /// A shared pane's hosted session is restored by the registry's clients,
    /// so it is attached exactly as opening the card attaches it: by its exact
    /// ID under the daemon's current proof, never through this window's own
    /// recovery of a cached descriptor.
    pub(super) fn attach_restored_agent(
        &self,
        card: CardId,
        session: TerminalSession,
    ) -> Task<Message> {
        self.begin_terminal_start(card);
        let config = self.terminal_config(false);
        let sender = self.terminal_adoption.wake_tx.clone();
        let terminal = session.id;
        let shared = self.attaches_as_shared(card);
        let existing_only = self
            .startup_gate
            .initial_panes
            .existing_only(card, session.id);
        let endpoint = self.card_endpoint(card);
        let inventory = self.recovery_inventory.clone();
        let window_sources = self.recovery_sources_for_card(card, &session);
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                let endpoint = endpoint.map_err(|error| error.to_string())?;
                if existing_only {
                    return attach_initial_terminal_batched(
                        endpoint,
                        card,
                        session,
                        sender,
                        &inventory,
                        &window_sources,
                    )
                    .map(RestoredAgentAttachment::attached);
                }
                let Some((recovered, mode)) = restored_attachment_batched(
                    endpoint,
                    shared,
                    session.clone(),
                    &inventory,
                    &window_sources,
                )?
                else {
                    return Ok(RestoredAgentAttachment::Absent(Box::new(session)));
                };
                open_terminal(
                    endpoint, None, card, recovered, mode, config, sender, false, None,
                )
                .map(RestoredAgentAttachment::attached)
                .map_err(RestoredAttachError::from)
            })
            .await
            .map_err(|error| format!("terminal worker join failed: {error}"))
            .and_then(RestoredAgentAttachment::from_attempt);
            Message::RestoredAgentAttached {
                card,
                terminal,
                result,
            }
        })
    }

    /// Whether a queued restored row attaches from a cold residency, or why
    /// its card is not attached from the queue at all.
    pub(super) fn restored_attach_residency(&self, card: CardId) -> Result<bool, &'static str> {
        match self.lifecycle.state(card) {
            Some((_, Residency::Hibernated)) => Ok(false),
            Some((Exposure::Offscreen, Residency::Cold)) => Ok(true),
            Some(_) => Err("its pane did not finish opening"),
            None => Err("this window has not registered its pane"),
        }
    }

    /// Why the attach queue would hold `card`'s restored `session` back.
    pub(super) fn restored_attach_hold(
        &self,
        card: CardId,
        session: &TerminalSession,
        views_ready: &mut Option<bool>,
    ) -> Option<&'static str> {
        if let Err(hold) = self.restored_attach_residency(card) {
            return Some(hold);
        }
        if self
            .card_state(card)
            .is_some_and(|state| self.project_ui.deleting_card(state))
        {
            return Some("its worktree is being deleted");
        }
        self.shared_terminal_attach_hold(card, session, views_ready)
    }

    /// Starts the next queued restored agent attach that still applies, once
    /// no other terminal start is outstanding. Each attach holds the daemon's
    /// recovery lease, so they run one at a time and never ahead of a card
    /// being opened, which needs that lease too.
    pub(super) fn attach_next_restored_agent(&mut self) -> Task<Message> {
        if self.terminal_starts_in_flight() > 0 {
            return Task::none();
        }
        // A worktree being deleted is about to close its cards, so theirs
        // wait: a deletion that fails leaves them to be attached after all.
        // A shared pane waits for the registry to confirm its descriptor, as
        // opening it would. A daemon without one leaves its descriptor the
        // only record, which is attached the way it was before sharing.
        let mut held = Vec::new();
        let mut task = Task::none();
        // Only the attach that ends this loop changes any state.
        let mut views_ready = None;
        while let Some(card) = self.terminal_adoption.restored_agent_attaches.pop_front() {
            // A card being opened has a start of its own. One that is cold
            // has none coming while it is off screen, which is how a shared
            // view projects a pane it has not shown yet.
            let Ok(cold) = self.restored_attach_residency(card) else {
                continue;
            };
            if self
                .card_state(card)
                .is_some_and(|state| self.project_ui.deleting_card(state))
            {
                held.push(card);
                continue;
            }
            if let Some(session) = deferred_terminal_session(
                self.card_state(card),
                matches!(self.cards.get(&card), Some(CardRuntime::Loading)),
            ) {
                if !self.shared_terminal_ready_for_restored_attach(card, &session, &mut views_ready)
                {
                    held.push(card);
                    continue;
                }
                // Attached for its row or for startup qualification only, so
                // its rendering surface stays asleep until the card is opened.
                if cold {
                    self.lifecycle.register(
                        card,
                        Exposure::Offscreen,
                        Residency::Hibernated,
                        Instant::now(),
                    );
                    self.set_residency(card, Residency::Hibernated);
                }
                task = self.attach_restored_agent(card, session);
                break;
            }
        }
        for card in held.into_iter().rev() {
            self.terminal_adoption
                .restored_agent_attaches
                .push_front(card);
        }
        task
    }

    pub(super) fn terminal_already_closed(
        &mut self,
        card: CardId,
        terminal: TerminalId,
        directory: saved_terminal::Directory,
    ) -> Task<Message> {
        let accept = can_accept_terminal_start(
            self.durable.cards.iter().find(|state| state.id == card),
            self.lifecycle.state(card).is_some(),
            matches!(self.cards.get(&card), Some(CardRuntime::Loading)),
        ) && self.card_state(card).is_some_and(
            |state| matches!(&state.kind, CardKind::Terminal(session) if session.id == terminal),
        );
        if !accept {
            return self.finish_terminal_start(card);
        }
        let Some(CardKind::Terminal(source)) = self.card_state(card).map(|state| &state.kind)
        else {
            return self.finish_terminal_start(card);
        };
        let source = source.clone();
        self.resolve_terminal_notices(card);
        self.startup_terminal_confirmed_absent(card, source.clone());
        self.terminal_recovery.recovery_attempts.remove(&terminal);
        self.lifecycle.remove(card);
        self.set_residency(card, Residency::Hibernated);
        if !self.offer_saved_terminal_relaunch(card, &source, directory) {
            self.fail_runtime(
                card,
                "This terminal already closed. Use Retry to launch it again.".into(),
            );
        }
        self.finish_terminal_start(card)
    }

    pub(super) fn terminal_started(
        &mut self,
        card: CardId,
        intent: TerminalStartIntent,
        terminal: TerminalId,
        result: Result<Box<StartedTerminal>, String>,
    ) -> Task<Message> {
        let started = self.terminal_started_for_operation(
            card,
            terminal,
            result.map(|started| *started),
            Some(intent),
        );
        // A refill writes the same WAL. Wait until attachment has settled so
        // the open that crosses the low watermark cannot queue behind it.
        let device = self.card_device(card);
        Task::batch([started, self.refill_terminal_ids(device)])
    }

    pub(super) fn terminal_started_for_operation(
        &mut self,
        card: CardId,
        terminal: TerminalId,
        result: Result<StartedTerminal, String>,
        intent: Option<TerminalStartIntent>,
    ) -> Task<Message> {
        tracing::debug!(target: "cagents::pane_open", stage = "started", ?card, ok = result.is_ok());
        let accept = intent.is_some() && can_accept_terminal_start(
            self.durable.cards.iter().find(|state| state.id == card),
            self.lifecycle.state(card).is_some(),
            matches!(self.cards.get(&card), Some(CardRuntime::Loading)),
        ) && self.card_state(card).is_some_and(
            |state| matches!(&state.kind, CardKind::Terminal(session) if session.id == terminal),
        );
        if !accept {
            if let Ok(started) = result
                && started.spawned
            {
                let claimed = self.terminal_runtime_claims(started.session.id);
                if claimed {
                    // A stale operation may have started the same hosted PTY
                    // a newer operation now holds or is attaching. Disconnect
                    // its client without sending ShutdownTerminal to that PTY.
                    self.retire_terminal_surface(started.handle, false);
                } else {
                    self.begin_terminal_teardown(started.handle);
                }
            }
            // Nothing will claim this identity, so a held observation
            // is free to decide about it.
            return self.finish_terminal_start(card);
        }
        let requested = intent != Some(TerminalStartIntent::Background);
        self.startup_gate.initial_panes.settled(card, terminal);
        // A card still hibernated when its start lands is a restored agent
        // attached only for its row.
        let hibernated = matches!(self.lifecycle.state(card), Some((_, Residency::Hibernated)));

        let mut tasks = Vec::new();
        match result {
            Ok(started) => {
                self.resolve_terminal_notices(card);
                let unsaved = started.save_failure.is_some();
                if let Some(failure) = started.save_failure {
                    self.record_terminal_save_failure(Raised::asked_if(requested), card, failure);
                }
                self.startup_terminal_attempt_settled(card);
                if let Some(proof) = started.session.continuity.live_proof().filter(|_| !unsaved) {
                    // A replacement daemon cannot own the previous
                    // daemon's in-memory receipts.
                    self.terminal_recovery
                        .pending_handoffs
                        .retain(|_, host| host.as_ref().is_none_or(|stored| *stored == proof));
                    self.terminal_recovery.owe_handoff(&started.session);
                }
                self.terminal_recovery.recovery_attempts.remove(&terminal);
                self.terminal_recovery
                    .recovery_attempts
                    .remove(&started.session.id);
                if started.session.id != terminal
                    && let Some(writer) = &self.session
                {
                    // Recovery can attach an already-live descendant. Establish
                    // its new identity through the ordered relaunch write first;
                    // the following snapshot saves the authenticated live proof.
                    let mut replacement = started.session.clone();
                    if replacement.continuity.live_proof().is_some() {
                        replacement.continuity = TerminalContinuity::RelaunchAvailable {
                            recipe: replacement.launch.clone(),
                            last_exit: None,
                        };
                    }
                    let transcript = self.card_state(card).and_then(|state| {
                        let CardKind::Terminal(source) = &state.kind else {
                            return None;
                        };
                        if source.id != terminal {
                            return None;
                        }
                        source.transcript_path.clone()
                    });
                    writer.replace_terminal_identity_with_prior_output(
                        card,
                        terminal,
                        replacement,
                        transcript,
                    );
                }
                if let Some(state) = self.card_state_mut(card) {
                    state.kind = CardKind::Terminal(started.session);
                }
                let handle = started.handle;
                // A worker can publish its first event before this start
                // result reaches the UI. Adopt and drain it before sending
                // commands, which could otherwise mask a permanent failure
                // as a closed visibility channel.
                self.cards.insert(card, CardRuntime::Terminal(handle));
                tasks.push(self.terminal_returned(card, requested && started.spawned));
                tasks.push(self.drain_terminal(card, 0));
                if self.ended_terminal(card).is_some() {
                    if let Some(CardRuntime::Terminal(handle)) = self.cards.get(&card) {
                        let _ = handle.set_theme(
                            self.effective_terminal_theme(),
                            self.settings.terminal_minimum_contrast,
                        );
                    }
                    // The daemon can report a session that already
                    // ended without a queued event to drain, and a card
                    // registered as hydrating has nothing else left to
                    // resolve it.
                    self.lifecycle.remove(card);
                    self.set_residency(card, Residency::Hibernated);
                    self.persist();
                    tasks.push(self.commit_terminal_handoffs());
                    tasks.push(self.finish_terminal_start(card));
                    return Task::batch(tasks);
                }
                let Some(CardRuntime::Terminal(handle)) = self.cards.get(&card) else {
                    tasks.push(cosmic::task::message(Message::LifecycleSweep));
                    self.persist();
                    tasks.push(self.commit_terminal_handoffs());
                    tasks.push(self.finish_terminal_start(card));
                    return Task::batch(tasks);
                };
                if let Err(error) = handle.set_theme(
                    self.effective_terminal_theme(),
                    self.settings.terminal_minimum_contrast,
                ) {
                    let pane = self.terminal_notice_pane(card);
                    self.status = Some(super::settings_persistence::terminal_theme_failure(
                        Raised::Background,
                        Some((card, &pane)),
                        error,
                    ));
                }
                let visible = self
                    .terminal_start_visibility(card)
                    .expect("accepted terminal start has an open terminal card");
                // A restored agent attached while its card stays
                // hibernated keeps only the connection its row needs.
                let visibility = if hibernated {
                    handle.hibernate()
                } else if visible {
                    handle.reveal()
                } else {
                    handle.hide()
                };
                match visibility {
                    Ok(()) => {
                        if self.finish_initial_hydration(card, Ok(())) {
                            let delay = Duration::from_millis(self.settings.hibernation_delay_ms);
                            tasks.push(self.request_lifecycle_sweep(delay));
                        }
                    }
                    Err(error) => {
                        let error =
                            format!("could not apply restored terminal visibility: {error}");
                        self.status = Some(self.fail_runtime_notice(
                            Raised::asked_if(requested),
                            card,
                            error,
                            PaneFailure::Open,
                        ));
                        tasks.push(cosmic::task::message(Message::LifecycleSweep));
                    }
                }
                // The initial focus request ran while this card still held
                // its loading surface, so it could only reach the title
                // button. Once the terminal is mounted, move keyboard focus
                // to its input surface; otherwise that button consumes the
                // first Enter even though typed characters reach the PTY.
                tasks.push(self.handoff_pane_keyboard(card, self.card_header_widget_id(card)));
            }
            Err(error) if self.terminal_never_started(card) => {
                // Nothing ran, so there is nothing to restore or reconnect:
                // the pane says the terminal didn't open, and why (#4400).
                self.fail_terminal_creation(card, &error, requested);
                tasks.push(cosmic::task::message(Message::LifecycleSweep));
            }
            Err(error) => {
                let notice = self
                    .fail_runtime_notice(
                        Raised::asked_if(requested),
                        card,
                        error,
                        PaneFailure::Open,
                    )
                    .with_key(NoticeKey::TerminalStart(card));
                if requested || !self.startup_pane_notice_covers(card) {
                    self.status = Some(notice);
                }
                tasks.push(cosmic::task::message(Message::LifecycleSweep));
            }
        }
        // A terminal that started off screen holds a slot a pane on screen
        // may be waiting for. A hibernated card holds none to hand over.
        if !hibernated
            && self
                .card_state(card)
                .is_some_and(|_| self.exposure(card) == Exposure::Offscreen)
        {
            tasks.push(self.lifecycle_sweep());
        }
        self.persist();
        tasks.push(self.commit_terminal_handoffs());
        // Released last: until the card holds the identity this start
        // settled on, adoption would see an unclaimed live terminal.
        tasks.push(self.finish_terminal_start(card));
        Task::batch(tasks)
    }

    pub(super) fn terminal_config(&self, visible: bool) -> TerminalConfig {
        TerminalConfig {
            initially_visible: visible,
            max_scrollback_bytes: self.settings.terminal_scrollback_mib * 1024 * 1024,
            theme: self.effective_terminal_theme(),
            minimum_contrast: self.settings.terminal_minimum_contrast,
            ..TerminalConfig::default()
        }
    }

    /// Whether the window's outer corners are drawn square: always on macOS,
    /// where AppKit rounds and clips a titled window itself, and on opaque
    /// X11 windows, which have no alpha channel to clip client-side corners.
    pub(super) fn window_corners_sharp(&self) -> bool {
        !crate::window_system::main_window_transparent() || self.core.window.sharp_corners
    }

    /// The trailing inset that keeps the interface out of the window's resize
    /// border.
    ///
    /// While the right window edge is free, the shell starts a resize from any
    /// press within [`design::WINDOW_RESIZE_BORDER`] of it, before the press
    /// reaches a widget. Panes put their scrollbars at their right edge, so the
    /// rightmost pane's scrollbar would lie wholly in that border. Maximized,
    /// fullscreen and right-tiled windows have no border there and stay flush.
    ///
    /// macOS has no such border: AppKit resizes the window from its frame.
    pub(super) fn window_edge_inset(&self) -> f32 {
        self.window_geometry.edge_inset(self.settings.ui_scale)
    }

    /// The traffic lights' extent in layout units, which interface scaling
    /// makes larger than AppKit's points.
    pub(super) fn window_controls(&self) -> Option<sidebar::WindowControls> {
        self.window_geometry.window_controls(self.settings.ui_scale)
    }

    /// How far the traffic lights reach into the header holding the window
    /// controls from its `edge`: past the projects pane, as they do beside
    /// the compact rail, from the leading edge, and their whole width from
    /// the trailing edge, where a right-to-left system puts them.
    pub(super) fn window_controls_reach(&self, edge: sidebar::WindowControlsEdge) -> f32 {
        let Some(controls) = self
            .window_controls()
            .filter(|controls| controls.edge == edge)
        else {
            return 0.0;
        };
        match edge {
            sidebar::WindowControlsEdge::Leading => (controls.width
                - sidebar::effective_width(
                    self.projects_sidebar_mode(),
                    self.settings.sidebar_width,
                ))
            .max(0.0),
            sidebar::WindowControlsEdge::Trailing => controls.width,
        }
    }

    /// The trailing padding the rightmost surface gives its interactive edge
    /// content - its scrollbar rail, its trailing controls - so they stay out
    /// of the window's resize border.
    ///
    /// Surfaces, rules and backgrounds still run flush to the window edge;
    /// only what a press could land on is inset. The window controls' header,
    /// the status bar, the workspace strip while nothing is docked beside it
    /// and the docked inspector each apply it themselves.
    pub(super) fn trailing_edge_inset(&self) -> f32 {
        self.window_edge_inset()
    }

    /// The window width left to the interface beside the resize border.
    pub(super) fn content_width(&self) -> f32 {
        self.window_geometry.content_width(self.settings.ui_scale)
    }

    /// Reads the main window's OS display scale factor from the windowing
    /// backend once before any `Rescaled` event arrives. macOS and X11 do not
    /// emit `Rescaled` when a window first opens on a HiDPI display (#7945).
    pub(super) fn query_window_scale_factor(&self) -> Task<Message> {
        if self.window_geometry.scale_factor_observed {
            return Task::none();
        }
        let Some(window) = self.core.main_window_id() else {
            return Task::none();
        };
        iced::window::scale_factor(window).map(move |scale_factor| {
            cosmic::Action::App(Message::WindowScaleFactorChanged(window, scale_factor))
        })
    }

    /// Reads whether the main window is maximized or fullscreen from the
    /// windowing backend, which is what the shell's resize border consults.
    /// Wayland reports this through window states, which make the query
    /// redundant; elsewhere each resize and X11 `_NET_WM_STATE` change asks
    /// again.
    pub(super) fn query_window_filled(&mut self) -> Task<Message> {
        if self.window_geometry.state_observed {
            return Task::none();
        }
        let Some(window) = self.core.main_window_id() else {
            return Task::none();
        };
        let asked_at = self.window_geometry.size_there;
        let generation = self.window_geometry.next_fill_query_generation();
        let was_fullscreen = self.window_geometry.fill.fullscreen;
        iced::window::is_maximized(window)
            .then(move |maximized| {
                iced::window::mode(window).map(move |mode| window_lifecycle::WindowFill {
                    maximized,
                    fullscreen: match mode {
                        iced::window::Mode::Fullscreen => true,
                        iced::window::Mode::Windowed => false,
                        // It isn't shown yet, and doesn't say.
                        iced::window::Mode::Hidden => was_fullscreen,
                    },
                })
            })
            .map(move |fill| {
                cosmic::Action::App(Message::WindowFilled {
                    window,
                    fill,
                    asked_at,
                    generation,
                })
            })
    }

    /// The most panes the person lets share the workspace's width.
    pub(super) fn panes_side_by_side(&self) -> usize {
        usize::try_from(self.settings.panes_side_by_side).unwrap_or(usize::MAX)
    }

    pub(super) fn new_pane_fraction(&self, configured: f32) -> f32 {
        let width = if self.workspace.cards().is_empty() {
            // The welcome view has no WorkspaceSurface to replace the startup
            // width estimate. Use the window's current bounds until one mounts.
            let sidebar =
                sidebar::effective_width(self.projects_sidebar_mode(), self.settings.sidebar_width);
            (self.content_width() - sidebar).max(0.0)
        } else {
            self.workspace.viewport_width()
        };
        if width > 0.0 && width < design::NARROW_WORKSPACE_WIDTH {
            1.0
        } else {
            configured
        }
    }

    /// The worktree a new editor opens on: where New terminal would start,
    /// when that is in a listed worktree or folder, otherwise the one the
    /// sidebar shows, and otherwise, while only one project is open, its
    /// main checkout. The sidebar shows a worktree only while a pane in one
    /// is focused, so a project with no channel open yet still has one.
    pub(super) fn editor_worktree(&self) -> Option<ActiveWorktreeKey> {
        self.scoped_directory()
            .and_then(|directory| self.listed_checkout_holding(&directory))
            .or_else(|| self.sidebar_state.active_worktree().cloned())
            .or_else(|| match self.sidebar_model.projects.as_slice() {
                [project] => project.main_key(),
                _ => None,
            })
    }

    /// What to do first when [`Self::editor_worktree`] finds none.
    pub(super) fn editor_unavailable_reason(&self) -> &'static str {
        match self.sidebar_model.projects.len() {
            0 => "Open a project to browse its files",
            // Its worktrees are still being read.
            1 => "Open a channel in the project to browse its files",
            _ => "Open a channel in the project you want to browse",
        }
    }

    /// Opens an editor pane on [`Self::editor_worktree`] where a new pane
    /// goes, and files it in that worktree's view as a new terminal is. An
    /// editor opened this way has no file yet, and its pane lists none, so
    /// its inspector opens on Files, the list the reader picks one from.
    pub(super) fn add_editor(&mut self) -> Task<Message> {
        if self.refuse_workspace_write() || self.refuse_launch_in_history_workspace() {
            return Task::none();
        }
        let Some(key) = self.editor_worktree() else {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                self.editor_unavailable_reason(),
            ));
            return Task::none();
        };
        if self.refuse_project_elsewhere(key.project_id)
            || self.refuse_in_deleting_worktree(&key.canonical_path)
        {
            return Task::none();
        }
        let Some(scope) = self.new_pane_view(&key.canonical_path) else {
            return Task::none();
        };
        let (card, open) = self.add_repository_card(
            key.project_id,
            key.canonical_path.clone(),
            key.canonical_path.clone(),
            None,
        );
        let inspector = self.set_pane_inspector_open(card, true);
        self.pane_inspectors
            .set_workspace_view(card, context_sections::WorkspaceView::Files);
        let files = if self.sidebar_state.active_worktree() == Some(&key) {
            self.reload_source_control(&key)
        } else {
            self.sync_inspector_sources()
        };
        Task::batch([scope, open, inspector, files])
    }

    pub(super) fn add_terminal(&mut self, working_directory: PathBuf) -> Task<Message> {
        let mut launch = match LaunchRecipe::shell(working_directory.clone()) {
            Ok(launch) => launch,
            Err(error) => {
                self.status = Some(no_shell_notice(error));
                return Task::none();
            }
        };
        if let Some(shell) = crate::device::shell() {
            launch.program = shell.to_owned();
        }
        // A shell can start either provider's CLI. Give it the same default
        // homes as native conversations, and persist those choices in its
        // launch recipe so a restored terminal never silently changes login.
        // Antigravity names its home in the command it runs, which a shell
        // does not run, so it has none to bind here.
        for provider in Account::PROVIDERS
            .into_iter()
            .filter(|provider| account::home_variable(*provider).is_some())
        {
            let account = self.default_account_for_directory(provider, &working_directory);
            if crate::device::is_remote() {
                launch
                    .environment
                    .extend(crate::device::environment(provider, true));
                if matches!(account.home, account::AccountHome::System) {
                    continue;
                }
            }
            launch.unset_environment.extend(
                account
                    .credential_overrides()
                    .iter()
                    .map(|name| (*name).to_owned()),
            );
            // A home that is not a path the recipe can record stays unbound.
            let _ = account.bind_home(&mut launch);
        }
        self.add_terminal_recipe(launch)
    }

    pub(super) fn add_terminal_recipe(&mut self, launch: LaunchRecipe) -> Task<Message> {
        self.add_terminal_recipe_as(launch, Self::new_terminal_id)
    }

    /// Opens a new terminal under the ID that `id` gives once it can open.
    pub(super) fn add_terminal_recipe_as(
        &mut self,
        launch: LaunchRecipe,
        id: impl FnOnce(&mut Self) -> TerminalId,
    ) -> Task<Message> {
        if self.refuse_workspace_write()
            || self.refuse_launch_in_history_workspace()
            || self.refuse_in_deleting_worktree(&launch.working_directory)
        {
            return Task::none();
        }
        let Some(scope) = self.new_pane_view(&launch.working_directory) else {
            return Task::none();
        };
        let id = id(self);
        Task::batch([
            scope,
            self.insert_terminal_card(terminal_session_with_id(launch, id), None),
        ])
    }

    /// Opens the new terminal `session` in the current scope: at `slot`, as
    /// strip and saved-order indices, or else beside the focused card.
    pub(super) fn insert_terminal_card(
        &mut self,
        session: TerminalSession,
        slot: Option<(usize, usize)>,
    ) -> Task<Message> {
        self.insert_filed_terminal_card(session, slot, None, None)
    }

    /// Opens a terminal pane, filed where `home` says when it replaces a
    /// pane of the window's workspace, and as any new pane is otherwise. It
    /// is titled `title`, or for its directory until its program reports one.
    pub(super) fn insert_filed_terminal_card(
        &mut self,
        session: TerminalSession,
        slot: Option<(usize, usize)>,
        home: Option<slots::Home>,
        title: Option<String>,
    ) -> Task<Message> {
        if (session.continuity.live_proof().is_none() && self.refuse_workspace_write())
            || self.refuse_in_deleting_worktree(&session.launch.working_directory)
        {
            return Task::none();
        }
        let working_directory = session.launch.working_directory.clone();
        let card_id = CardId::new();
        tracing::debug!(target: "cagents::pane_open", stage = "requested", card = ?card_id, kind = "terminal");
        let card = CardState {
            id: card_id,
            generation: self.durable.generation,
            // A directory name is chosen outside the application, so it needs
            // the same normalisation a reported title gets: it reaches the card
            // header, the accessibility strings and the window title.
            title: title
                .or_else(|| {
                    let name = working_directory.file_name()?;
                    normalize_card_name(&name.to_string_lossy())
                })
                .unwrap_or_else(|| "Terminal".into()),
            width_fraction: self.new_pane_fraction(self.settings.default_column_fraction),
            existence: Existence::Open,
            kind: CardKind::Terminal(session.clone()),
        };
        let (index, durable_index) = slot.unwrap_or_else(|| self.pane_insertion_indices());
        let durable = Arc::make_mut(&mut self.durable);
        durable.cards.insert(durable_index, card.clone());
        durable.focused = Some(card_id);
        match home {
            Some(home) => self.file_slots_replacement(card_id, home),
            None => self.register_channel_card(card_id),
        }
        let update = self
            .workspace
            .add_card(
                WorkspaceCard::new(
                    card_id,
                    card.title,
                    CardWidth::Fraction(card.width_fraction),
                )
                .expect("new terminal card is valid"),
                index,
                true,
            )
            .unwrap_or_else(|error| {
                self.report_strip_error(StripAttempt::Open, Some(card_id), &error);
                ViewportUpdate::unchanged()
            });
        self.cards.insert(card_id, CardRuntime::Loading);
        self.register_presence(
            card_id,
            Exposure::Visible,
            Residency::Hydrating { epoch: 1 },
        );
        let intent = if let Some(intent) = self.shared_views.creating_default {
            self.shared_views.defaults.insert(card_id, intent);
            intent
        } else {
            if session.continuity.live_proof().is_none() {
                self.reserve_terminal_creation(card_id);
            }
            TerminalStartIntent::Open
        };
        self.persist();
        Task::batch([
            self.start_terminal(card_id, session, true, intent),
            self.apply_viewport(update, true, DurableChange::None),
        ])
    }

    /// Opens a terminal titled `title` that runs what `recipe` makes of the
    /// person's shell, in the home folder of the computer this window works
    /// on: any other could belong to a project, which would take the pane.
    pub(super) fn open_script_terminal(
        &mut self,
        title: String,
        recipe: impl FnOnce(LaunchRecipe) -> LaunchRecipe,
    ) -> Result<Task<Message>, String> {
        let home = if crate::device::is_remote() {
            crate::device::home().cloned()
        } else {
            std::env::var_os("HOME").map(PathBuf::from)
        }
        .ok_or("The home folder isn't known")?;
        let mut shell = LaunchRecipe::shell(home).map_err(|error| error.to_string())?;
        if let Some(program) = crate::device::shell() {
            shell.program = program.to_owned();
        }
        let session = fresh_terminal_session(recipe(shell));
        Ok(self.insert_filed_terminal_card(session, None, None, Some(title)))
    }

    pub(super) fn clone_focused_pane(&mut self) -> Task<Message> {
        if self.workspace_inputs_blocked() || self.focused_repository_is_saving() {
            return Task::none();
        }
        let Some(source) = self
            .workspace
            .focused()
            .and_then(|id| self.card_state(id))
            .cloned()
        else {
            return Task::none();
        };
        if self.project_ui.deleting_card(&source) {
            return Task::none();
        }
        // A window holds one of each utility pane; a copy would show the
        // same application state twice.
        if !source.existence.is_open() || source.kind.is_utility() {
            return Task::none();
        }
        self.duplicate_pane(source)
    }

    pub(super) fn duplicate_pane(&mut self, source: CardState) -> Task<Message> {
        if let CardKind::Terminal(session) = &source.kind
            && runs_errand(&session.launch)
        {
            // It would run the installer once more, or clone over the first.
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                "An install or a clone can't be duplicated. Try again from its own tab.",
            ));
            return Task::none();
        }
        let owner = self.card_worktree(&source).map(Path::to_path_buf);
        // A repository browser keeps its current file in window-local
        // navigation, not in the shared pane recipe. Snapshot the live view
        // now, before the clone is attached; its cached snapshot can be older.
        let navigation = match self.cards.get(&source.id) {
            Some(CardRuntime::Repository(runtime)) => runtime.navigation(),
            _ => None,
        };
        self.duplicate_pane_with_navigation(source, owner, navigation, false)
    }

    pub(super) fn duplicate_pane_in_scope(
        &mut self,
        source: CardState,
        owner: Option<PathBuf>,
    ) -> Task<Message> {
        // Reopening a saved pane has no live clone navigation to inherit.
        self.duplicate_pane_with_navigation(source, owner, None, true)
    }

    pub(super) fn duplicate_pane_with_navigation(
        &mut self,
        source: CardState,
        owner: Option<PathBuf>,
        navigation: Option<crate::model::RepositoryNavigation>,
        reopening: bool,
    ) -> Task<Message> {
        #[cfg(not(target_os = "linux"))]
        if let CardKind::Browser(session) = &source.kind {
            return self.open_external_url(session.current_url.clone());
        }
        #[cfg(target_os = "linux")]
        if let CardKind::Browser(session) = &source.kind
            && let Some(reason) = self.browser_unavailable_reason()
            && matches!(session.current_url.scheme(), "http" | "https" | "file")
        {
            let opened = self
                .system_url_opener
                .open_item(session.current_url.clone());
            return Task::batch([
                cosmic::task::future(async move {
                    Message::BrowserFallbackOpened {
                        result: opened.await,
                        reason,
                    }
                }),
                self.recheck_browser(),
            ]);
        }
        if self.refuse_workspace_write() {
            return Task::none();
        }
        let source_id = source.id;
        let user_title = self.chrome_ui.user_titles.get(&source_id).cloned();
        let save_title = user_title.is_some();
        let mut card = source;
        card.id = CardId::new();
        // A split starts with its inspector as the user left it in the pane
        // it came from.
        self.pane_inspectors.inherit(source_id, card.id);
        card.existence = Existence::Open;
        card.generation = self.durable.generation;
        let mut residency = Residency::Hydrating { epoch: 1 };
        match &mut card.kind {
            CardKind::Terminal(session) => {
                let resume_hint = if let Some((recipe, hint)) =
                    reopening.then(|| reopened_agent(session)).flatten()
                {
                    // A conversation belongs to the directory it began in.
                    session.launch = recipe;
                    hint
                } else {
                    if let Some(path) = self.terminal_ui.working_directories.get(&source_id) {
                        session.launch.working_directory = path.clone();
                    }
                    if crate::agent::Provider::from_program(&session.launch.program).is_some() {
                        let Some(recipe) =
                            crate::model::agent_recovery::fresh_recipe(&session.launch)
                        else {
                            self.status = Some(TransientNotice::error(
                                Raised::Asked,
                                if reopening {
                                    "Can't reopen this agent: cagents didn't learn its conversation, and starting its command again could repeat its work."
                                } else {
                                    "Can't duplicate this agent: it was started with options that can't be used twice."
                                },
                            ));
                            return Task::none();
                        };
                        session.launch = recipe;
                    }
                    None
                };
                session.id = TerminalId::new();
                // A new pane of its own, not a successor.
                session.recovery_origin = None;
                session.predecessor = None;
                session.continuity = TerminalContinuity::RelaunchAvailable {
                    recipe: session.launch.clone(),
                    last_exit: None,
                };
                session.resume_hint = resume_hint;
                session.transcript_path = transcript_path_for(&session.launch, session.id);
            }
            CardKind::Chat(session) => {
                // A fresh conversation must not reconnect to the source's
                // native owner or reuse its pane-specific Codex endpoint.
                // Reset while the source identity still names that endpoint.
                session.reset_owned_codex_listener();
                let Some(recipe) =
                    crate::model::agent_recovery::fresh_recipe(&session.launch.recipe)
                else {
                    self.status = Some(TransientNotice::error(
                        Raised::Asked,
                        "Can't duplicate this chat: it was started with options that can't be used twice.",
                    ));
                    return Task::none();
                };
                session.id = TerminalId::new();
                session.launch.recipe = recipe;
                session.launch.session_id = None;
                // The source's draft model choice was its own; a clone
                // follows the usual choice, as a new conversation does.
                session.launch.draft_model = None;
                session.proof = None;
                session.terminal = None;
                card.title = session.launch.provider.chat_title().into();
            }
            CardKind::Browser(session) => {
                let source = std::mem::replace(&mut session.id, crate::model::BrowserId::new());
                #[cfg(target_os = "linux")]
                self.copy_browser_session(card.id, source_id, source, session);
                #[cfg(not(target_os = "linux"))]
                let _ = source;
            }
            CardKind::Repository(view) => {
                // A cloned editor pane starts at its file without replaying a
                // previous one-shot agent line reveal.
                view.reveal = None;
                residency = Residency::Hot;
            }
            CardKind::PullRequests(_) => {
                residency = Residency::Hot;
            }
            CardKind::Settings | CardKind::Accounts | CardKind::Automations | CardKind::Work => {
                unreachable!("utility panes are refused before cloning")
            }
        }
        // A copy keeps its source's own title beneath any name, so clearing
        // the name shows that title rather than the name again.
        // A copy has a source, so it sits beside it whatever else has focus.
        let (index, durable_index) = self.pane_insertion_indices_after(source_id);
        let id = card.id;
        let update = match self.workspace.add_card(
            WorkspaceCard::from_saved(
                id,
                user_title
                    .as_deref()
                    .unwrap_or_else(|| browser_host::presentation_title(&card.kind, &card.title)),
                card.width_fraction,
            ),
            index,
            true,
        ) {
            Ok(update) => update,
            Err(error) => {
                self.report_strip_error(StripAttempt::Open, Some(id), &error);
                return Task::none();
            }
        };
        let durable = Arc::make_mut(&mut self.durable);
        durable.cards.insert(durable_index, card.clone());
        durable.focused = Some(id);
        // The descriptor's directory can be a nested editor directory rather
        // than its containing workspace. Keep the filing across projection.
        if worktree_ui::card_directory(&card).is_some()
            && let Some(owner) = owner
        {
            durable.card_scopes.insert(id, owner.clone());
            self.worktree_owners.insert(id, owner);
        }
        if let Some(title) = user_title {
            self.chrome_ui.user_titles.insert(id, title);
        }
        self.register_channel_card(id);
        self.register_presence(id, Exposure::Visible, residency);
        // A reopened chat takes back what it had not sent when it closed; a
        // clone of an open one starts with an empty composer.
        if reopening && matches!(card.kind, CardKind::Chat(_)) && self.reclaim_kept_draft(source_id)
        {
            self.move_chat_draft(source_id, id);
        }
        let start = match card.kind {
            CardKind::Terminal(session) => {
                self.cards.insert(id, CardRuntime::Loading);
                self.start_terminal(id, session, true, TerminalStartIntent::Open)
            }
            CardKind::Chat(session) => self.open_chat(id, session, crate::chat::Intent::Start),
            #[cfg(target_os = "linux")]
            CardKind::Browser(_) => self.retry_card(id),
            #[cfg(not(target_os = "linux"))]
            CardKind::Browser(_) => unreachable!("browserless clones open externally"),
            CardKind::Repository(view) => {
                if let Some(navigation) = navigation {
                    Arc::make_mut(&mut self.durable)
                        .repository_navigation
                        .insert(id, navigation);
                }
                self.attach_repository_pane(id, view)
            }
            CardKind::PullRequests(view) => self.attach_pull_request_pane(id, view),
            CardKind::Settings | CardKind::Accounts | CardKind::Automations | CardKind::Work => {
                unreachable!("utility panes are refused before cloning")
            }
        };
        self.persist();
        let viewport = self.apply_viewport(update, true, DurableChange::None);
        let title = if save_title {
            self.save_settings_task(false)
        } else {
            Task::none()
        };
        Task::batch([start, viewport, title])
    }

    pub(super) fn pull_request_pane(
        &self,
        view: &crate::model::PullRequestView,
    ) -> PullRequestPane {
        let project = self
            .sidebar_model
            .projects
            .iter()
            .find(|project| project.repository == view.repository)
            .map_or_else(ProjectId::new, |project| project.id);
        let mut runtime = RepositoryRuntime::new(RepositoryView {
            selected_file: None,
            project,
            repository: view.repository.clone(),
            worktree: view.repository.clone(),
            reveal: None,
        });
        runtime.set_standalone(true);
        // The tab names the pull request.
        runtime.set_named(true);
        // A device window reviews with the device's gh and Git, in the
        // device's checkout; this computer's would see neither.
        let (api, git) = cagents_source_control::window_review(&view.repository);
        runtime.set_git(git.clone());
        runtime.set_editor_font(
            cagents_ui_terminal::monospace_font(self.settings.editor_font_family()),
            self.settings.editor_font_size(),
        );
        drop(runtime.set_wrap(self.settings.editor_wrap()));
        runtime.set_find_preferences(
            self.settings.editor_find_options,
            self.settings.editor_replace_preserve_case,
        );
        runtime.set_syntax_theme(self.settings.syntax_theme());
        drop(runtime.set_diff_hide_unchanged(self.settings.diff_hide_unchanged));
        runtime.set_diff_ignore_whitespace(self.settings.diff_ignore_whitespace);
        let mut review = pull_request_review::State::with_git(api, git)
            .with_merging()
            .with_agents()
            .with_descriptions(self.settings.expand_description_sections)
            .with_pictures(Arc::new(pull_request_cards::read_picture))
            .with_cache(self.session.as_ref().map(|session| {
                session.operation_store() as Arc<dyn pull_request_review::cache::Store>
            }));
        review.set_syntax_theme(self.settings.syntax_theme());
        review.set_review_requests_tracked(self.tracks_review_requests(&view.repository));
        review.set_steward(self.steward.queue.clone());
        review.show_pull_requests(&self.pull_request_observations);
        PullRequestPane {
            repository: view.repository.clone(),
            review,
            runtime,
            pending_number: view.selected_number,
            file_panel_width: view
                .file_panel_width
                .map_or(design::NAVIGATION_DEFAULT_WIDTH, f32::from),
            file_panel_collapsed: view.file_panel_collapsed,
            read: None,
            attended: false,
            from_candidates: None,
            focus_answer: false,
            goes_on: None,
            asking_about: Vec::new(),
            opened_file: None,
            branch: None,
        }
    }

    /// The target for a pull request the project's GitHub state lists, or
    /// `None` until that state has loaded or when the number is not open.
    pub(super) fn pull_request_target(
        &self,
        project: ProjectId,
        number: u64,
    ) -> Option<pull_request_review::ReviewTarget> {
        let project = self
            .sidebar_model
            .projects
            .iter()
            .find(|candidate| candidate.id == project)?;
        let GitHubAvailability::Ready {
            repository_key,
            pull_requests,
            ..
        } = self.repository_load.github_availability.get(&project.id)?
        else {
            return None;
        };
        let (pull_request, _) = pull_requests
            .iter()
            .find(|(pull_request, _)| pull_request.number == number)?;
        Some(pull_request_review::ReviewTarget {
            repository: repository_key.clone(),
            // Fetched refs land in the repository's shared object store, so
            // the main worktree serves every review of the project.
            worktree: project.repository.clone(),
            pull_request: Arc::new(pull_request.clone()),
        })
    }

    /// Opens the pull request a card was restored with once it can be named.
    /// Called on creation and again whenever a project's GitHub state lands.
    pub(super) fn open_pending_pull_request(&mut self, card: CardId) -> Task<Message> {
        let source = self.ensure_pull_request_source(card);
        let open = self.open_pending_pull_request_target(card);
        Task::batch([source, open])
    }

    pub(super) fn open_pending_pull_request_target(&mut self, card: CardId) -> Task<Message> {
        let Some(CardRuntime::PullRequests(pane)) = self.cards.get(&card) else {
            return Task::none();
        };
        let Some(number) = pane.pending_number else {
            return Task::none();
        };
        if self.card_elsewhere(card) {
            return Task::none();
        }
        let Some(project) = pane.project(&self.sidebar_model) else {
            return Task::none();
        };
        let Some(target) = self.pull_request_target(project, number) else {
            // While GitHub is rate-limited, keep `pending_number` instead of
            // firing an uncached exact lookup that would immediately fail and
            // drop the restored selection before the cooldown expires.
            if matches!(
                self.repository_load.github_availability.get(&project),
                Some(GitHubAvailability::RateLimited { .. })
            ) {
                return Task::none();
            }
            // Sidebar refreshes are bounded. A saved PR outside that first
            // batch still deserves an exact lookup, not a silent dismissal.
            if pane.review.source().is_some()
                && let Some(CardRuntime::PullRequests(pane)) = self.cards.get_mut(&card)
            {
                pane.pending_number = None;
                return self.resume_pull_request_review(
                    card,
                    number,
                    pull_request_review::Action::OpenNumber(number),
                );
            }
            return Task::none();
        };
        if let Some(CardRuntime::PullRequests(pane)) = self.cards.get_mut(&card) {
            pane.pending_number = None;
        }
        self.resume_pull_request_review(card, number, pull_request_review::Action::Open(target))
    }

    /// Opens pull request `number` with `open`, on the file its review was
    /// left on.
    fn resume_pull_request_review(
        &mut self,
        card: CardId,
        number: u64,
        open: pull_request_review::Action,
    ) -> Task<Message> {
        let resume = pull_request_review::Action::ResumeReview(number);
        let tasks = Task::batch([
            self.apply_pull_request_review(card, open),
            self.apply_pull_request_review(card, resume),
        ]);
        // The window put it back, not the person.
        if let Some(CardRuntime::PullRequests(pane)) = self.cards.get_mut(&card) {
            pane.attended = false;
        }
        tasks
    }

    /// Every restored pull request card still waiting on this project.
    pub(super) fn open_pending_pull_requests(&mut self, project: ProjectId) -> Task<Message> {
        let waiting: Vec<CardId> = self
            .cards
            .iter()
            .filter_map(|(card, runtime)| match runtime {
                CardRuntime::PullRequests(pane)
                    if pane.project(&self.sidebar_model) == Some(project) =>
                {
                    Some(*card)
                }
                _ => None,
            })
            .collect();
        Task::batch(
            waiting
                .into_iter()
                .map(|card| self.open_pending_pull_request(card)),
        )
    }

    /// Whether opening one of `project`'s pull requests shows its review
    /// pane. One the project's GitHub state no longer lists can still be read
    /// on GitHub.
    pub(super) fn reviews_pull_request(&self, project: ProjectId, number: u64) -> bool {
        self.settings.pull_request_open_target == PullRequestOpenTarget::Review
            && self.pull_request_target(project, number).is_some()
            && !self.project_elsewhere(project)
    }

    /// Whether `card` is an open, usable pull request pane for `repository`.
    fn usable_pull_requests_card(&self, card: &CardState, repository: &Path) -> bool {
        card.existence.is_open()
            && !self.closes_out_of_sight(card.id)
            && !self.shared_views.quarantined.contains(&card.id)
            && !self.card_elsewhere(card.id)
            && matches!(&card.kind, CardKind::PullRequests(view) if view.repository == repository)
    }

    /// Whether `card` is already reviewing pull request `number` of `repository`.
    fn pull_request_card_shows(&self, card: &CardState, repository: &Path, number: u64) -> bool {
        if !self.usable_pull_requests_card(card, repository) {
            return false;
        }
        match self.cards.get(&card.id) {
            Some(CardRuntime::PullRequests(pane)) => {
                pane.review.is_on(number) || pane.pending_number == Some(number)
            }
            _ => matches!(
                &card.kind,
                CardKind::PullRequests(view) if view.selected_number == Some(number)
            ),
        }
    }

    /// The open pane `repository`'s pull requests are reviewed in, in the
    /// current strip.
    pub(super) fn pull_requests_card(&self, repository: &Path) -> Option<CardId> {
        (self.durable.cards.iter())
            .find(|card| {
                self.workspace.card(card.id).is_some()
                    && self.usable_pull_requests_card(card, repository)
            })
            .map(|card| card.id)
    }

    /// The open pane in the current strip already reviewing pull request
    /// `number` of `repository`.
    fn pull_requests_card_showing_in_workspace(
        &self,
        repository: &Path,
        number: u64,
    ) -> Option<CardId> {
        (self.durable.cards.iter())
            .find(|card| {
                self.workspace.card(card.id).is_some()
                    && self.pull_request_card_shows(card, repository, number)
            })
            .map(|card| card.id)
    }

    /// The open pane in the current strip for `repository`, preferring one
    /// already reviewing `number`.
    pub(super) fn pull_requests_card_for(&self, repository: &Path, number: u64) -> Option<CardId> {
        self.pull_requests_card_showing_in_workspace(repository, number)
            .or_else(|| self.pull_requests_card(repository))
    }

    /// A channel holding `card` that this window can switch to.
    fn pull_requests_card_channel(&self, card: CardId) -> Option<crate::model::ChannelId> {
        channels_holding(&self.durable.channels, card)
            .find(|channel| {
                !self.channel_ui.is_deleting(channel.id)
                    && self
                        .channel_directory(channel.id)
                        .is_some_and(|dir| self.deleting_worktree_reason(&dir).is_none())
            })
            .map(|channel| channel.id)
    }

    /// Whether an off-strip pull request pane can be revealed instead of
    /// spawning another pane in the current strip.
    ///
    /// Panes in a channel (and panes outside Workspace slots, or reached from a
    /// channel) are revealed so jumping to an agent chat in another channel and
    /// clicking back on the pull request returns to the existing review. Legacy
    /// unchanneled worktrees keep explicit opens scoped to the active worktree.
    fn can_reveal_pull_requests_card(&self, card: &CardState) -> bool {
        if channels_holding(&self.durable.channels, card.id)
            .next()
            .is_some()
        {
            return self.pull_requests_card_channel(card.id).is_some();
        }
        if !self.slots_shown() && self.durable.active_channel.is_none() {
            return false;
        }
        if self.slots_shown() {
            return self
                .unchanneled_card_worktree(card)
                .is_none_or(|owner| self.deleting_worktree_reason(owner).is_none());
        }
        self.unchanneled_card_worktree(card)
            .is_some_and(|owner| self.deleting_worktree_reason(owner).is_none())
    }

    /// An open pane elsewhere in this window already reviewing pull request
    /// `number` of `repository`, when returning to it should reveal that pane
    /// rather than opening a duplicate.
    fn open_pull_requests_card_elsewhere(&self, repository: &Path, number: u64) -> Option<CardId> {
        (self.durable.cards.iter())
            .find(|card| {
                self.workspace.card(card.id).is_none()
                    && self.pull_request_card_shows(card, repository, number)
                    && self.can_reveal_pull_requests_card(card)
            })
            .map(|card| card.id)
    }

    /// Switches to the channel or worktree (or places in a Workspace slot) that
    /// holds the open pull request pane `card`, returning whether `card` is now
    /// in the current strip.
    fn reveal_pull_requests_card(&mut self, card: CardId) -> (bool, Task<Message>) {
        if self.workspace.card(card).is_some() {
            return (true, Task::none());
        }
        if channels_holding(&self.durable.channels, card)
            .next()
            .is_some()
        {
            let Some(channel) = self.pull_requests_card_channel(card) else {
                return (false, Task::none());
            };
            if self.slots_shown() {
                self.arrive_in_slots(slots::Arrival::Card(card));
                let scope = self.navigate_to_channel(channel);
                let settled = self.settle_slots_arrival();
                return (
                    self.workspace.card(card).is_some(),
                    Task::batch([scope, settled]),
                );
            }
            let scope = self.navigate_to_channel(channel);
            let revealed =
                self.durable.active_channel == Some(channel) && self.workspace.card(card).is_some();
            return (revealed, scope);
        }
        let owner = self
            .card_state(card)
            .and_then(|state| self.unchanneled_card_worktree(state))
            .map(Path::to_path_buf);
        if self.slots_shown() {
            if let Some(owner) = owner {
                if self.deleting_worktree_reason(&owner).is_some() {
                    return (false, Task::none());
                }
                self.arrive_in_slots(slots::Arrival::Card(card));
                let (selected, scope) = self.navigate_to_worktree_checked(owner, false);
                if !selected {
                    self.slots_ui.arrival = None;
                    return (false, scope);
                }
                let settled = self.settle_slots_arrival();
                return (
                    self.workspace.card(card).is_some(),
                    Task::batch([scope, settled]),
                );
            }
            let opened = self.open_in_slot(card).unwrap_or_else(Task::none);
            return (self.workspace.card(card).is_some(), opened);
        }
        let Some(owner) = owner else {
            return (false, Task::none());
        };
        let (selected, scope) = self.navigate_to_worktree_checked(owner, false);
        (selected && self.workspace.card(card).is_some(), scope)
    }

    /// Shows a pull request in the review pane for its project: an existing
    /// open review pane for that pull request (in this strip or another
    /// channel), another open pull request card for that repository in this
    /// strip, or a new one. It opens on its description, or with `changes` on
    /// its first file not viewed yet.
    pub(super) fn review_pull_request(
        &mut self,
        project: ProjectId,
        number: u64,
        changes: bool,
    ) -> Task<Message> {
        self.open_pull_request_review(project, number, changes, true)
    }

    /// [`Self::review_pull_request`], staying in the current channel or strip
    /// rather than revealing an open review pane in another channel.
    pub(super) fn review_pull_request_in_current_strip(
        &mut self,
        project: ProjectId,
        number: u64,
        changes: bool,
    ) -> Task<Message> {
        self.open_pull_request_review(project, number, changes, false)
    }

    fn open_pull_request_review(
        &mut self,
        project: ProjectId,
        number: u64,
        changes: bool,
        reveal_elsewhere: bool,
    ) -> Task<Message> {
        // A review runs this computer's gh and Git in the project's checkout.
        if self.refuse_project_elsewhere(project) {
            return Task::none();
        }
        let target = self.pull_request_target(project, number);
        let Some(repository) = self
            .sidebar_model
            .project(project)
            .map(|project| project.repository.clone())
        else {
            return Task::none();
        };
        let (card, created) =
            if let Some(card) = self.pull_requests_card_showing_in_workspace(&repository, number) {
                (card, Task::none())
            } else if reveal_elsewhere
                && let Some(existing) = self.open_pull_requests_card_elsewhere(&repository, number)
            {
                let (revealed, scope) = self.reveal_pull_requests_card(existing);
                if revealed {
                    (existing, scope)
                } else if let Some(card) = self.pull_requests_card(&repository) {
                    (card, scope)
                } else {
                    let (card, created) = self.add_pull_requests_card(repository);
                    (card, Task::batch([scope, created]))
                }
            } else if let Some(card) = self.pull_requests_card(&repository) {
                (card, Task::none())
            } else {
                self.add_pull_requests_card(repository)
            };
        let focus = cosmic::task::message(Message::FocusCard(card));
        let source = self.ensure_pull_request_source(card);
        let action = target.map_or(
            pull_request_review::Action::OpenNumber(number),
            pull_request_review::Action::Open,
        );
        let open = self.apply_pull_request_review(card, action);
        // The pane says why it stays on another review beside that review's
        // files, which may be hidden, and the press was elsewhere.
        if let Some(CardRuntime::PullRequests(pane)) = self.cards.get(&card)
            && let Some(reason) = pane.review.refused(number)
        {
            self.status = Some(TransientNotice::warning(Raised::Asked, reason.to_owned()));
        }
        // One that was open already may be on any of its files.
        let page = if changes {
            pull_request_review::Action::ReviewChanges(number)
        } else {
            pull_request_review::Action::ShowDescription(number)
        };
        let page = self.apply_pull_request_review(card, page);
        Task::batch([created, focus, source, open, page])
    }

    pub(super) fn open_link(&mut self, url: Url) -> Task<Message> {
        self.open_link_in(url, self.settings.link_open_destination)
    }

    pub(super) fn open_link_in(
        &mut self,
        url: Url,
        destination: LinkOpenDestination,
    ) -> Task<Message> {
        if url.scheme() == "file" {
            return self.open_document_link(self.placement_anchor(), url.as_str());
        }
        let Some((url, carried)) = self.carry_device_port(url) else {
            return Task::none();
        };
        let open = match destination {
            LinkOpenDestination::IntegratedBrowser => self.add_browser(url),
            LinkOpenDestination::SystemDefault => {
                let opened = self.system_url_opener.open(url);
                cosmic::task::future(async move { Message::ExternalLinkOpened(opened.await) })
            }
        };
        Task::batch([carried, open])
    }

    /// Makes a link to `localhost` in a device's window reach that device,
    /// where it was written, rather than this computer. Answers what to open
    /// and the task that carries it there while the window is open, or
    /// `None` once it has said why that can't be.
    fn carry_device_port(&mut self, url: Url) -> Option<(Url, Task<Message>)> {
        use crate::device::loopback;

        let Some(device) = crate::device::selected().filter(|_| loopback::is_loopback(&url)) else {
            return Some((url, Task::none()));
        };
        let opened = match loopback::open(device, &url) {
            Ok(opened) => opened,
            Err(error) => {
                self.status = Some(TransientNotice::failure(
                    Raised::Asked,
                    format!("Couldn't open {}'s port on this computer.", device.name),
                    error,
                ));
                return None;
            }
        };
        if let Some((there, here)) = opened.moved {
            self.status = Some(TransientNotice::success(
                Raised::Asked,
                format!(
                    "Port {there} on {} opens as port {here} on this computer.",
                    device.name
                ),
            ));
        }
        let carry = opened.carry.map_or_else(Task::none, |carry| {
            cosmic::iced::Task::future(carry).discard()
        });
        Some((opened.url, carry))
    }

    pub(super) fn open_clicked_link(&mut self, url: Url) -> Task<Message> {
        self.open_clicked_link_from(None, url)
    }

    /// Opens `url`, clicked in pane `source` when it was, or else in the
    /// pane new work is placed beside.
    pub(super) fn open_clicked_link_from(
        &mut self,
        source: Option<CardId>,
        url: Url,
    ) -> Task<Message> {
        let gesture = self.clicked_link_gesture();
        let anchor = source.or_else(|| self.placement_anchor());
        // A file link clicked in a pane on another device names that
        // device's file.
        if url.scheme() == "file" && anchor.is_some_and(|card| self.refuse_card_elsewhere(card)) {
            return Task::none();
        }
        // A file opens with its system application on the same gesture that
        // sends a web link to the system browser.
        if url.scheme() == "file"
            && gesture == Some(self.settings.link_open_gesture)
            && !crate::device::is_remote()
            && let Ok(path) = url.to_file_path()
        {
            return self.open_file_in_system(path);
        }
        // Otherwise a file opens in a pane beside the one it was clicked in.
        if url.scheme() == "file" {
            return self.open_document_link(anchor, url.as_str());
        }
        self.open_link_in(url, self.settings.link_destination(gesture))
    }

    /// Opens a clicked web or file link, routing exact GitHub pull request
    /// links to the native review pane when the setting sends pull requests
    /// there, no browser-link gesture is held, and an open local project
    /// reviews that repository.
    pub(super) fn open_clicked_pull_request_or_link(
        &mut self,
        source: Option<CardId>,
        url: Url,
    ) -> Task<Message> {
        if self.clicked_link_gesture().is_none()
            && let Ok(key) = crate::github_identity::PullRequestKey::from_url(url.as_str())
            && let Some(project) = self.reviewable_project(&key.repository)
        {
            return self.review_pull_request(project, key.number, false);
        }
        self.open_clicked_issue_or_link(source, url)
    }

    /// Opens a clicked link, one to an issue of a project that is open here in
    /// that project's pull request pane, under the same conditions. A number
    /// written without saying of what is linked as an issue's, and the pane
    /// opens the pull request where it is one's.
    pub(super) fn open_clicked_issue_or_link(
        &mut self,
        source: Option<CardId>,
        url: Url,
    ) -> Task<Message> {
        if self.clicked_link_gesture().is_none()
            && let Ok(key) = crate::github_identity::PullRequestKey::from_issue_url(url.as_str())
            && let Some(project) = self.reviewable_project(&key.repository)
        {
            return self.read_issue(source, project, key.number);
        }
        self.open_clicked_link_from(source, url)
    }

    /// Shows issue `number` of `project` in the pull request pane it was
    /// clicked in, or else in the project's.
    fn read_issue(
        &mut self,
        source: Option<CardId>,
        project: ProjectId,
        number: u64,
    ) -> Task<Message> {
        if self.refuse_project_elsewhere(project) {
            return Task::none();
        }
        let Some(repository) = self
            .sidebar_model
            .project(project)
            .map(|project| project.repository.clone())
        else {
            return Task::none();
        };
        let clicked_in = source.filter(|card| {
            matches!(self.cards.get(card), Some(CardRuntime::PullRequests(pane))
                if pane.project(&self.sidebar_model) == Some(project))
        });
        let (card, created) = match clicked_in.or_else(|| self.pull_requests_card(&repository)) {
            Some(card) => (card, Task::none()),
            None => self.add_pull_requests_card(repository),
        };
        let focus = cosmic::task::message(Message::FocusCard(card));
        let bound = self.ensure_pull_request_source(card);
        let open = self.apply_pull_request_review(
            card,
            pull_request_review::Action::Issues(pull_request_review::issues::Action::Open(number)),
        );
        Task::batch([created, focus, bound, open])
    }

    /// The link gesture held with a click: Ctrl on Linux, Command on macOS,
    /// with or without Shift.
    pub(super) fn clicked_link_gesture(&self) -> Option<LinkOpenGesture> {
        self.keyboard_modifiers
            .command()
            .then_some(if self.keyboard_modifiers.shift() {
                LinkOpenGesture::ControlShiftClick
            } else {
                LinkOpenGesture::ControlClick
            })
    }

    #[cfg(target_os = "linux")]
    pub(super) fn add_browser(&mut self, url: Url) -> Task<Message> {
        self.add_browser_pane(url, None)
    }

    /// The last of the panes beside `opener` that its page opened, or
    /// `opener` itself: links opened behind a page line up in the order the
    /// person pressed them.
    #[cfg(target_os = "linux")]
    fn last_page_opened_by(&self, opener: CardId) -> CardId {
        self.workspace
            .order()
            .skip_while(|card| *card != opener)
            .skip(1)
            .take_while(|card| {
                matches!(
                    self.cards.get(card),
                    Some(CardRuntime::Browser(browser)) if browser.opener == Some(opener)
                )
            })
            .last()
            .unwrap_or(opener)
    }

    /// Opens `url`, for the page that asked if one did, in the window that
    /// page already has open for it if there is one. Its pane goes beside its
    /// page's, wherever that is filed, and takes the keyboard only from it: a
    /// page may open one after the person has gone on to something else.
    #[cfg(target_os = "linux")]
    pub(super) fn add_browser_pane(
        &mut self,
        url: Url,
        page: Option<OpenedByPage>,
    ) -> Task<Message> {
        // A pane that cannot show the page is a dead end, so a page the
        // system browser can show goes there, and the notice says why. A
        // check that might succeed on a second try starts again, so the next
        // page can open here.
        if let Some(reason) = self.browser_unavailable_reason()
            && matches!(url.scheme(), "http" | "https" | "file")
        {
            let opened = self.system_url_opener.open_item(url);
            return Task::batch([
                cosmic::task::future(async move {
                    Message::BrowserFallbackOpened {
                        result: opened.await,
                        reason,
                    }
                }),
                self.recheck_browser(),
            ]);
        }
        if self.refuse_workspace_write() {
            return Task::none();
        }
        let (opener, background, window) = page.map_or((None, false, None), |page| {
            (Some(page.opener), page.background, page.window)
        });
        // The page's pane closed meanwhile, and its window goes with it.
        if opener.is_some_and(|opener| {
            self.card_state(opener)
                .is_none_or(|state| !state.existence.is_open())
        }) {
            return Task::none();
        }
        let shown = opener.is_none_or(|opener| self.workspace.card(opener).is_some());
        // A pane being renamed, or what the palette searches, keeps the
        // keyboard from a window the page opens meanwhile, as the page does
        // from a link the person opened behind it.
        let focus = !background
            && opener.is_none_or(|opener| {
                self.workspace.focused() == Some(opener) && !self.workspace_inputs_blocked()
            });
        // A worktree's own strip takes no new pane, not even the window of a
        // page in it, which then opens in the channel.
        let place = match self.active_workspace.clone().filter(|_| shown) {
            Some(active) => self.open_checkout_channel_for_new_pane(&active),
            None => channel_ui::NewPanePlace::Shown,
        };
        let scope = match place {
            channel_ui::NewPanePlace::Shown => Task::none(),
            channel_ui::NewPanePlace::Channel(scope) => scope,
            channel_ui::NewPanePlace::Refused => return Task::none(),
        };
        let card_id = CardId::new();
        let browser_id = BrowserId::new();
        let session = BrowserSession {
            id: browser_id,
            current_url: url.clone(),
            history: vec![url.clone()],
            history_index: 0,
            scroll_x: 0.0,
            scroll_y: 0.0,
            fidelity: BrowserRestoreFidelity::ExactLive,
        };
        let mut startup_error = self
            .browser_unavailable_reason()
            .map(|reason| reason.to_string());
        if let Some(factory) = self.browser_factory.clone() {
            match spawn_browser(
                BrowserStart {
                    session: &session,
                    draft: None,
                    window,
                },
                None,
                false,
                // One that takes no keyboard may be out of view; the strip
                // shows it if not.
                focus,
                effective_surface_scale(self.window_geometry.scale_factor, self.settings.ui_scale),
                Some(factory),
            ) {
                Ok(mut runtime) => {
                    runtime.opener = opener;
                    self.cards
                        .insert(card_id, CardRuntime::Browser(Box::new(runtime)));
                }
                Err(error) => {
                    // Reported once the pane is registered, so the notice can name it.
                    startup_error = Some(error);
                    self.cards.insert(card_id, CardRuntime::Loading);
                }
            }
        } else {
            self.cards.insert(card_id, CardRuntime::Loading);
        }
        let width_fraction = self.new_pane_fraction(self.settings.default_column_fraction);
        let (index, durable_index) = opener.map_or_else(
            || self.pane_insertion_indices(),
            |opener| {
                self.pane_insertion_indices_after(if background {
                    self.last_page_opened_by(opener)
                } else {
                    opener
                })
            },
        );
        let durable_index = opener
            .filter(|_| !shown)
            .and_then(|opener| self.card_index(opener))
            .map_or(durable_index, |opener| opener + 1);
        let durable = Arc::make_mut(&mut self.durable);
        durable.cards.insert(
            durable_index,
            CardState {
                id: card_id,
                generation: durable.generation,
                title: url
                    .host_str()
                    .and_then(normalize_card_name)
                    .unwrap_or_else(|| "Browser".into()),
                width_fraction,
                existence: Existence::Open,
                kind: CardKind::Browser(session),
            },
        );
        if focus {
            durable.focused = Some(card_id);
        }
        // The person opened it here, so it is the person's for good.
        self.remember_persons_browser(browser_id);
        match opener {
            Some(opener) if !shown || self.slots_shown() => self.file_beside(card_id, opener),
            _ => self.register_channel_card(card_id),
        }
        self.register_presence(
            card_id,
            if focus {
                Exposure::Visible
            } else {
                Exposure::Offscreen
            },
            Residency::Hydrating {
                epoch: INITIAL_HYDRATION_EPOCH,
            },
        );
        if let Some(error) = startup_error {
            self.status =
                Some(self.fail_runtime_notice(Raised::Asked, card_id, error, PaneFailure::Open));
        }
        if !shown {
            if let Some(opener) = opener.filter(|_| !background) {
                self.hand_filed_focus(opener, card_id);
            }
            self.persist();
            return Task::batch([scope, self.sync_chrome()]);
        }
        // The pane the person is using stays where it is on screen, though the
        // window takes room before it.
        let anchor = (!focus).then(|| self.workspace.capture_viewport_anchor());
        let update = self
            .workspace
            .add_card(
                WorkspaceCard::new(
                    card_id,
                    "Browser",
                    CardWidth::Fraction(
                        self.new_pane_fraction(self.settings.default_column_fraction),
                    ),
                )
                .expect("browser card is valid"),
                index,
                focus,
            )
            .unwrap_or_else(|error| {
                self.report_strip_error(StripAttempt::Open, Some(card_id), &error);
                ViewportUpdate::unchanged()
            });
        let update = match anchor {
            Some(anchor) => self.workspace.restore_viewport_anchor(anchor),
            None => update,
        };
        self.persist();
        Task::batch([
            scope,
            self.apply_viewport(update, true, DurableChange::None),
        ])
    }

    #[cfg(not(target_os = "linux"))]
    pub(super) fn add_browser(&mut self, url: Url) -> Task<Message> {
        self.open_external_url(url)
    }

    pub(super) fn open_external_url(&self, url: Url) -> Task<Message> {
        let opened = self.system_url_opener.open_item(url);
        cosmic::task::future(async move { Message::ExternalUrlOpened(opened.await) })
    }
}

/// A terminal with no shell to run: neither the account's login shell, nor
/// the SHELL cagents started with, nor /bin/sh can run. The login shell is
/// read again on every attempt, so changing it is enough.
fn no_shell_notice(error: crate::model::LoginShellError) -> TransientNotice {
    TransientNotice::failure(
        Raised::Asked,
        "Couldn't open a terminal: your login shell can't run, and neither can /bin/sh. Install your login shell, or change it with chsh, then try again.",
        error,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With no shell to run, the notice names what to fix, which takes
    /// effect on the next try, and keeps the launcher's account beneath.
    #[test]
    fn a_terminal_without_a_shell_says_how_to_get_one() {
        let error = crate::model::LoginShellError::Unavailable;
        let notice = no_shell_notice(error);
        assert!(notice.message.contains("login shell"), "{}", notice.message);
        assert!(
            notice.message.ends_with("then try again."),
            "{}",
            notice.message
        );
        assert!(!notice.message.contains("SHELL"), "{}", notice.message);
        assert_eq!(notice.details, Some(error.to_string()));
    }
}
