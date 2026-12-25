//! One bounded, non-reading Wayland capability check per actual parent window.
use super::*;
use crate::browser::{BrowserError, CapabilityProbe};
use crate::capability::BrowserUnavailable;
use uuid::Uuid;

/// How long the compositor may take to answer the check, counted from the
/// first probe, which sends the check's requests. Its answer takes
/// milliseconds; only a compositor that has stopped answering takes this long.
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// How long the window may take to run the check's first callbacks. They wait
/// their turn on the UI thread, which restoring a large workspace can hold for
/// seconds, and that wait says nothing about the compositor.
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(20);
const POLL_INTERVAL: Duration = Duration::from_millis(16);

#[derive(Default)]
pub(super) struct State {
    parent: Option<window::Id>,
    generation: Option<Uuid>,
    phase: Phase,
    progress: Option<ProbeProgress>,
    /// Browser panes this check settled as unavailable. A later check that
    /// finds the browser available loads them again.
    settled: Vec<CardId>,
    /// Overrides the beside-executable check for the CEF browser host in tests.
    #[cfg(test)]
    pub(super) host_available: Option<bool>,
}

struct ProbeProgress {
    started: Instant,
    polls: u32,
    probes_started: u32,
    probes_completed: u32,
    pending_reported: bool,
}

#[derive(Default)]
enum Phase {
    #[default]
    Idle,
    Checking {
        /// Until the first probe answers, when the window's callbacks are
        /// overdue; after it, when the compositor's answer is.
        deadline: Instant,
        /// Whether a probe has answered, so the check's requests are out.
        requested: bool,
        binding: Option<BrowserFactoryBinding>,
        probe_pending: Option<PendingProbe>,
    },
    Available,
    Unavailable(BrowserUnavailable),
}

#[derive(Clone, Copy)]
struct PendingProbe {
    operation: Uuid,
    queued: Instant,
}

impl State {
    fn begin(&mut self, parent: window::Id, now: Instant) -> Option<Uuid> {
        if self.parent == Some(parent) && !matches!(self.phase, Phase::Idle) {
            return None;
        }
        debug_assert!(matches!(self.phase, Phase::Idle));
        let generation = Uuid::new_v4();
        self.parent = Some(parent);
        self.generation = Some(generation);
        self.phase = Phase::Checking {
            deadline: now + CALLBACK_TIMEOUT,
            requested: false,
            binding: None,
            probe_pending: None,
        };
        self.progress = Some(ProbeProgress {
            started: now,
            polls: 0,
            probes_started: 0,
            probes_completed: 0,
            pending_reported: false,
        });
        self.trace_check("started", now);
        Some(generation)
    }

    // Call only at transitions or settlement, never on every timer tick.
    fn trace_check(&self, event: &'static str, now: Instant) {
        let (
            Some(generation),
            Some(progress),
            Phase::Checking {
                binding,
                probe_pending,
                ..
            },
        ) = (self.generation, self.progress.as_ref(), &self.phase)
        else {
            return;
        };
        tracing::info!(
            target: "cagents::browser_capability",
            %generation,
            phase = event,
            elapsed_ms = now.saturating_duration_since(progress.started).as_millis() as u64,
            polls = progress.polls,
            probes_started = progress.probes_started,
            probes_completed = progress.probes_completed,
            binding_ready = binding.is_some(),
            probe_pending = probe_pending.is_some(),
            "browser capability progress"
        );
    }

    fn checking(&self, generation: Uuid, parent: Option<window::Id>) -> bool {
        self.generation == Some(generation)
            && self.parent == parent
            && matches!(self.phase, Phase::Checking { .. })
    }

    fn host_available(&self) -> bool {
        #[cfg(test)]
        {
            self.host_available.unwrap_or(true)
        }
        #[cfg(not(test))]
        {
            cagents::companion::Product::Browser
                .beside_current()
                .is_ok_and(|path| path.is_file())
        }
    }

    pub(super) fn unavailable(&self) -> Option<BrowserUnavailable> {
        match self.phase {
            Phase::Unavailable(reason) => Some(reason),
            _ => None,
        }
    }

    /// Lets a check that may succeed if tried again start over. A settled
    /// reason that no new check can change, such as a missing protocol, stays.
    fn reopen(&mut self) -> bool {
        if !self
            .unavailable()
            .is_some_and(BrowserUnavailable::is_recoverable)
        {
            return false;
        }
        self.retire();
        true
    }

    pub(super) fn retire(&mut self) {
        self.trace_check("retired", Instant::now());
        // Clear protocol owners explicitly: window::run closures may still
        // retain a factory Arc after the application's actual parent closes.
        if let Phase::Checking {
            binding: Some(binding),
            ..
        } = &mut self.phase
        {
            binding.parent_lifetime.deactivate();
            binding.factory.release_parent();
        }
        self.phase = Phase::Idle;
        self.parent = None;
        self.generation = None;
        self.progress = None;
    }
}

impl Cagents {
    pub(super) fn browser_factory_task(&mut self) -> Task<Message> {
        if self.window_exit.exit.is_some() {
            return Task::none();
        }
        let Some(parent_id) = self.core.main_window_id() else {
            // StartupWindowOpened will initiate the check when a real owner
            // exists. Never create a probe from borrowed handles elsewhere.
            return Task::none();
        };
        if self.browser_backend.parent.is_some() && self.browser_backend.parent != Some(parent_id) {
            self.release_browser_parent();
        }
        if self.browser_backend.parent == Some(parent_id)
            && !matches!(self.browser_backend.phase, Phase::Idle)
        {
            return Task::none();
        }
        if !self.browser_backend.host_available() {
            return self.browser_factory_unavailable(BrowserUnavailable::HostUnavailable);
        }
        let Some(generation) = self.browser_backend.begin(parent_id, Instant::now()) else {
            return Task::none();
        };
        let binding = window::run(parent_id, move |parent| {
            tracing::info!(target: "cagents::browser_capability", %generation,
                phase = "binding_callback", "browser capability progress");
            let result = (|| {
                let display = parent
                    .display_handle()
                    .map_err(|_| BrowserUnavailable::ParentUnavailable)?
                    .as_raw();
                let window = parent
                    .window_handle()
                    .map_err(|_| BrowserUnavailable::ParentUnavailable)?
                    .as_raw();
                let parent_lifetime = Arc::new(ParentWindowLifetime::new(parent_id));
                let lifetime_guard: Arc<dyn Any + Send + Sync> = parent_lifetime.clone();
                let _probe_span = tracing::info_span!(
                    target: "cagents::browser_capability", "browser_protocol_probe", %generation
                )
                .entered();
                // SAFETY: Cagents retains this actual-parent token, joins
                // every browser worker, then explicitly clears all protocol
                // queues before the owner closes. This constructor creates
                // no queue: only an accepted parent callback starts probing.
                let factory = unsafe {
                    RawWaylandSubsurfaceFactory::from_raw_handles(display, window, lifetime_guard)
                }
                .map(Arc::new)
                .map_err(|error| match error {
                    BrowserError::Capability(reason) => reason,
                    _ => BrowserUnavailable::InitializationFailed,
                })?;
                Ok(BrowserFactoryBinding {
                    factory,
                    parent_lifetime,
                })
            })();
            Message::BrowserFactoryReady { generation, result }
        })
        .map(cosmic::Action::App);
        Task::batch([binding, probe_timer(generation)])
    }

    pub(super) fn browser_factory_ready(
        &mut self,
        generation: Uuid,
        result: Result<BrowserFactoryBinding, BrowserUnavailable>,
    ) -> Task<Message> {
        if self.window_exit.exit.is_some()
            || !self
                .browser_backend
                .checking(generation, self.core.main_window_id())
        {
            if let Ok(binding) = result {
                self.discard_browser_binding(binding);
            }
            return Task::none();
        }
        // A binding that arrives late is still good: only the compositor's
        // silence after the check's requests are out can time the check out.
        match result {
            Ok(binding) => {
                if Some(binding.parent_lifetime.window_id) != self.core.main_window_id()
                    || !binding.parent_lifetime.active.load(Ordering::Acquire)
                {
                    self.browser_backend
                        .trace_check("binding_parent_unavailable", Instant::now());
                    self.discard_browser_binding(binding);
                    return self.browser_factory_unavailable(BrowserUnavailable::ParentUnavailable);
                }
                if let Phase::Checking { binding: slot, .. } = &mut self.browser_backend.phase {
                    // A duplicated completion cannot replace a live queue.
                    if slot.is_none() {
                        self.browser_parent_lifetime = Some(binding.parent_lifetime.clone());
                        *slot = Some(binding);
                        self.browser_backend
                            .trace_check("binding_ready", Instant::now());
                    }
                }
                Task::none()
            }
            Err(reason) => {
                self.browser_backend
                    .trace_check("binding_error", Instant::now());
                self.browser_factory_unavailable(reason)
            }
        }
    }

    fn discard_browser_binding(&self, binding: BrowserFactoryBinding) {
        let claimed = self
            .browser_factory
            .as_ref()
            .is_some_and(|factory| Arc::ptr_eq(factory, &binding.factory))
            || matches!(&self.browser_backend.phase,
                Phase::Checking { binding: Some(current), .. }
                if Arc::ptr_eq(&current.factory, &binding.factory));
        // A cloned completion may refer to the accepted winning factory.
        // Retiring only an unclaimed factory preserves its actual owner.
        if !claimed {
            binding.parent_lifetime.deactivate();
            binding.factory.release_parent();
        }
    }

    pub(super) fn browser_factory_poll(&mut self, generation: Uuid) -> Task<Message> {
        if self.window_exit.exit.is_some()
            || !self
                .browser_backend
                .checking(generation, self.core.main_window_id())
        {
            return Task::none();
        }
        if let Some(progress) = &mut self.browser_backend.progress {
            progress.polls = progress.polls.saturating_add(1);
        }
        let now = Instant::now();
        let Phase::Checking {
            deadline,
            requested,
            binding,
            probe_pending,
        } = &mut self.browser_backend.phase
        else {
            return Task::none();
        };
        // Past the deadline, the check still looks once more before it gives
        // up: a poll that the busy UI thread ran late proves nothing about
        // the compositor. Only a probe queued after the deadline that still
        // finds no answer times it out, in `browser_factory_probed`. Winit
        // never running the callbacks at all is bounded here.
        let overdue = match probe_pending {
            _ if !*requested => now >= *deadline,
            Some(pending) => now >= pending.queued.max(*deadline) + CALLBACK_TIMEOUT,
            None => false,
        };
        if overdue {
            self.browser_backend.trace_check("poll_timeout", now);
            return self.browser_factory_unavailable(BrowserUnavailable::TimedOut);
        }
        let timer = probe_timer(generation);
        let Some(binding) = binding.as_ref().filter(|_| probe_pending.is_none()) else {
            // Deadline advances even if Winit never supplies a queued callback.
            return timer;
        };
        let operation = Uuid::new_v4();
        *probe_pending = Some(PendingProbe {
            operation,
            queued: now,
        });
        let factory = binding.factory.clone();
        let lifetime = binding.parent_lifetime.clone();
        let first_probe = self
            .browser_backend
            .progress
            .as_mut()
            .is_some_and(|progress| {
                progress.probes_started = progress.probes_started.saturating_add(1);
                progress.probes_started == 1
            });
        if first_probe {
            self.browser_backend
                .trace_check("first_probe_queued", Instant::now());
        }
        let task = window::run(lifetime.window_id, move |parent| {
            if first_probe {
                tracing::info!(target: "cagents::browser_capability", %generation,
                    phase = "first_probe_callback", "browser capability progress");
            }
            let result = if !lifetime.active.load(Ordering::Acquire) {
                CapabilityProbe::Unavailable(BrowserUnavailable::ParentUnavailable)
            } else {
                match (parent.display_handle(), parent.window_handle()) {
                    (Ok(display), Ok(window))
                        if factory.matches_parent(display.as_raw(), window.as_raw()) =>
                    {
                        factory.poll_capability()
                    }
                    _ => CapabilityProbe::Unavailable(BrowserUnavailable::ParentUnavailable),
                }
            };
            Message::BrowserFactoryProbed {
                generation,
                operation,
                result,
            }
        })
        .map(cosmic::Action::App);
        Task::batch([task, timer])
    }

    pub(super) fn browser_factory_probed(
        &mut self,
        generation: Uuid,
        operation: Uuid,
        result: CapabilityProbe,
    ) -> Task<Message> {
        if self.window_exit.exit.is_some()
            || !self
                .browser_backend
                .checking(generation, self.core.main_window_id())
        {
            return Task::none();
        }
        let now = Instant::now();
        let Phase::Checking {
            deadline,
            requested,
            probe_pending,
            ..
        } = &mut self.browser_backend.phase
        else {
            return Task::none();
        };
        let Some(pending) = probe_pending.filter(|pending| pending.operation == operation) else {
            return Task::none();
        };
        *probe_pending = None;
        // The first probe sends the check's requests, so the compositor's
        // time to answer starts with it. An answer, however late the UI
        // thread delivers it, settles the check.
        let first_answer = !*requested;
        if first_answer {
            *requested = true;
            *deadline = now + PROBE_TIMEOUT;
        }
        let silent = matches!(result, CapabilityProbe::Pending)
            && !first_answer
            && pending.queued >= *deadline;
        if let Some(progress) = &mut self.browser_backend.progress {
            progress.probes_completed = progress.probes_completed.saturating_add(1);
        }
        if silent {
            self.browser_backend
                .trace_check("probe_result_timeout", now);
            return self.browser_factory_unavailable(BrowserUnavailable::TimedOut);
        }
        match result {
            CapabilityProbe::Pending => {
                let first_pending =
                    self.browser_backend
                        .progress
                        .as_mut()
                        .is_some_and(|progress| {
                            let first = !progress.pending_reported;
                            progress.pending_reported = true;
                            first
                        });
                if first_pending {
                    self.browser_backend
                        .trace_check("first_probe_pending", Instant::now());
                }
                Task::none()
            }
            CapabilityProbe::Available => {
                self.browser_backend
                    .trace_check("probe_available", Instant::now());
                let Phase::Checking { binding, .. } = &mut self.browser_backend.phase else {
                    unreachable!()
                };
                let Some(binding) = binding.take() else {
                    return self.browser_factory_unavailable(BrowserUnavailable::ParentUnavailable);
                };
                self.browser_factory = Some(binding.factory);
                self.browser_backend.phase = Phase::Available;
                self.browser_recovered();
                self.register_deferred_browsers();
                self.lifecycle_sweep()
            }
            CapabilityProbe::Unavailable(reason) => {
                self.browser_backend
                    .trace_check("probe_unavailable", Instant::now());
                self.browser_factory_unavailable(reason)
            }
        }
    }

    pub(super) fn browser_factory_unavailable(
        &mut self,
        reason: BrowserUnavailable,
    ) -> Task<Message> {
        self.browser_backend.retire();
        // Preserve the parent-generation latch: retries may retry navigation,
        // but cannot create new protocol queues on this unavailable parent.
        self.browser_backend.parent = self.core.main_window_id();
        self.browser_backend.phase = Phase::Unavailable(reason);
        self.browser_parent_lifetime.take();
        let failed = self
            .durable
            .cards
            .iter()
            .filter(|card| matches!(card.kind, CardKind::Browser(_)))
            .filter(|card| matches!(self.cards.get(&card.id), Some(CardRuntime::Loading)))
            .map(|card| card.id)
            .collect::<Vec<_>>();
        let any_settled = !failed.is_empty();
        for card in failed {
            self.settle_unavailable_browser(card, reason);
        }
        // Running without the optional browser host (for example `mise run dev`
        // without `--browser`) should not raise an unsolicited error toast when
        // no browser pane is open. Opening or restoring a browser pane still
        // explains why it fell back to the system browser.
        if reason != BrowserUnavailable::HostUnavailable || any_settled {
            self.status = Some(
                TransientNotice::error(Raised::Background, reason.to_string())
                    .with_key(NoticeKey::BrowserUnavailable),
            );
        }
        Task::none()
    }

    /// Shows a browser pane as unavailable for `reason`, and remembers it so
    /// that a later check that succeeds loads it.
    pub(super) fn settle_unavailable_browser(&mut self, card: CardId, reason: BrowserUnavailable) {
        self.resolve_notice(NoticeKey::PaneFailure(card));
        self.fail_runtime(card, reason.to_string());
        if !self.browser_backend.settled.contains(&card) {
            self.browser_backend.settled.push(card);
        }
    }

    /// Withdraws an earlier check's report that the browser is unavailable,
    /// and returns the panes it gave up on to waiting, so they load as panes
    /// that were waiting for this check do. A pane closed since stays closed.
    fn browser_recovered(&mut self) {
        self.resolve_notice(NoticeKey::BrowserUnavailable);
        for card in std::mem::take(&mut self.browser_backend.settled) {
            if matches!(self.cards.get(&card), Some(CardRuntime::Failed(_)))
                && self.browser_system_request(card).is_some()
            {
                self.cards.insert(card, CardRuntime::Loading);
            }
        }
    }

    /// Checks again for the integrated browser after a check that may succeed
    /// on a second try, such as one the compositor was slow to answer. Panes
    /// it settled as unavailable load if this one finds the browser.
    pub(super) fn recheck_browser(&mut self) -> Task<Message> {
        if self.window_exit.exit.is_some() || !self.browser_backend.reopen() {
            return Task::none();
        }
        self.browser_factory_task()
    }
}

fn probe_timer(generation: Uuid) -> Task<Message> {
    cosmic::task::future(async move {
        tokio::time::sleep(POLL_INTERVAL).await;
        Message::BrowserFactoryPoll(generation)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_probe_per_parent_and_only_a_timeout_reopens() {
        let mut state = State::default();
        let parent = window::Id::unique();
        let now = Instant::now();
        let generation = state.begin(parent, now).unwrap();
        assert!(state.checking(generation, Some(parent)));
        assert!(state.begin(parent, now).is_none());
        state.phase = Phase::Unavailable(BrowserUnavailable::NotWayland);
        assert!(!state.reopen());
        assert!(state.begin(parent, now + PROBE_TIMEOUT).is_none());
        assert_eq!(state.unavailable(), Some(BrowserUnavailable::NotWayland));
        state.phase = Phase::Unavailable(BrowserUnavailable::TimedOut);
        assert!(state.begin(parent, now).is_none());
        assert!(state.reopen());
        assert!(state.unavailable().is_none());
        let next = state.begin(parent, now).unwrap();
        assert_ne!(generation, next);
        assert!(!state.checking(generation, Some(parent)));
        assert!(state.checking(next, Some(parent)));
        assert!(!state.checking(next, Some(window::Id::unique())));
    }

    #[test]
    fn callbacks_have_their_own_bound_until_the_first_probe_answers() {
        let mut state = State::default();
        let now = Instant::now();
        state.begin(window::Id::unique(), now).unwrap();
        let Phase::Checking {
            deadline,
            requested,
            binding,
            probe_pending,
        } = &state.phase
        else {
            panic!()
        };
        assert_eq!(*deadline, now + CALLBACK_TIMEOUT);
        assert!(!requested);
        assert!(binding.is_none());
        assert!(probe_pending.is_none());
    }
}

#[cfg(test)]
mod action_tests {
    use super::*;
    use crate::capability::MissingWaylandProtocols;

    fn app() -> (Cagents, CardId, window::Id) {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        let url =
            Url::parse("https://alice:password@example.test/path?secret=private#token").unwrap();
        app.card_state_mut(card).unwrap().kind = CardKind::Browser(BrowserSession {
            id: BrowserId::new(),
            current_url: url.clone(),
            history: vec![url],
            history_index: 0,
            scroll_x: 0.0,
            scroll_y: 0.0,
            fidelity: BrowserRestoreFidelity::HistoryAndScroll,
        });
        let parent = window::Id::unique();
        app.core.set_main_window_id(Some(parent));
        (app, card, parent)
    }

    fn pend(app: &mut Cagents, queued: Instant) -> Uuid {
        let operation = Uuid::new_v4();
        let Phase::Checking { probe_pending, .. } = &mut app.browser_backend.phase else {
            panic!("not checking")
        };
        *probe_pending = Some(PendingProbe { operation, queued });
        operation
    }

    fn deadline(app: &Cagents) -> Instant {
        let Phase::Checking { deadline, .. } = &app.browser_backend.phase else {
            panic!("not checking")
        };
        *deadline
    }

    #[cfg(feature = "browser-protocol-fixture")]
    mod restored_browser_admission {
        use super::*;

        async fn restored_half_width_browser_admission(focus_before_available: bool) {
            let spawns = BrowserHandle::record_spawns();
            let directory = tempfile::tempdir().unwrap();
            let mut terminal = crate::app::tests::terminal_card_state();
            terminal.width_fraction = 0.5;
            let terminal_card = terminal.id;
            let CardKind::Terminal(session) = terminal.kind.clone() else {
                unreachable!()
            };
            let url = Url::parse("about:blank").unwrap();
            let browser_card = CardId::new();
            let browser = CardState {
                id: browser_card,
                generation: 0,
                title: "Browser".into(),
                width_fraction: 0.5,
                existence: Existence::Open,
                kind: CardKind::Browser(BrowserSession {
                    id: BrowserId::new(),
                    current_url: url.clone(),
                    history: vec![url.clone()],
                    history_index: 0,
                    scroll_x: 0.0,
                    scroll_y: 0.0,
                    fidelity: BrowserRestoreFidelity::HistoryAndScroll,
                }),
            };
            let mut app = crate::app::tests::context_inspector_test_app(false);
            app.settings.max_hot_cards = 1;
            app.synchronize_lifecycle_budget();
            app.durable = Arc::new(WorkspaceState {
                cards: vec![terminal, browser].into(),
                focused: Some(terminal_card),
                ..WorkspaceState::default()
            });
            app.workspace = Cagents::rebuild_workspace(&app.durable);
            let viewport = app.workspace.resize_viewport(1_200.0);
            drop(app.apply_viewport(viewport, false, DurableChange::None));
            let visible = app
                .workspace
                .mounted_visibility()
                .collect::<HashMap<_, _>>();
            assert_eq!(visible.len(), 2);
            assert!(
                visible
                    .iter()
                    .all(|(_, state)| *state == VisibilityClass::Visible)
            );

            // Restore through the actual startup and saved-attachment reducers.
            // Only the external terminal completion is supplied by the fixture.
            drop(app.initialize_runtimes());
            saved_terminal::tests::complete_inspection(
                &mut app,
                terminal_card,
                Ok(Some(StartedTerminal {
                    handle: crate::app::tests::unconnected_surface(directory.path(), session.id),
                    session,
                    spawned: false,
                    save_failure: None,
                })),
            );
            assert!(matches!(
                app.cards.get(&terminal_card),
                Some(CardRuntime::Terminal(_))
            ));
            assert_eq!(*app.residency(terminal_card), Residency::Hot);
            assert!(app.browser_factory.is_none());

            let parent = window::Id::unique();
            app.core.set_main_window_id(Some(parent));
            let generation = app.browser_backend.begin(parent, Instant::now()).unwrap();
            if focus_before_available {
                let task = app.update(Message::FocusCard(browser_card));
                for message in settle(&mut app, task).await {
                    if matches!(message, Message::LifecycleSweep) {
                        drop(app.update(message));
                    }
                }
            }
            let factory = RawWaylandSubsurfaceFactory::prepared_registry_fixture();
            drop(app.update(Message::BrowserFactoryReady {
                generation,
                result: Ok(BrowserFactoryBinding {
                    factory,
                    parent_lifetime: Arc::new(ParentWindowLifetime::new(parent)),
                }),
            }));
            let operation = pend(&mut app, Instant::now());
            drop(app.update(Message::BrowserFactoryProbed {
                generation,
                operation,
                result: CapabilityProbe::Available,
            }));
            if !focus_before_available {
                assert!(matches!(
                    app.cards.get(&browser_card),
                    Some(CardRuntime::Loading)
                ));
                assert!(spawns.spawns().is_empty());
                let task = app.update(Message::FocusCard(browser_card));
                let messages = settle(&mut app, task).await;
                assert!(
                    messages
                        .iter()
                        .any(|message| matches!(message, Message::LifecycleSweep)),
                    "focusing an already visible restored browser must reconcile admission"
                );
                for message in messages {
                    if matches!(message, Message::LifecycleSweep) {
                        drop(app.update(message));
                    }
                }
            }
            assert_eq!(app.workspace.focused(), Some(browser_card));
            assert_eq!(
                app.workspace
                    .mounted_visibility()
                    .collect::<HashMap<_, _>>(),
                visible
            );
            assert!(
                matches!(app.cards.get(&browser_card), Some(CardRuntime::Browser(_))),
                "the focused restored browser must start even when a visible terminal fills the hot limit"
            );
            assert_eq!(*app.residency(browser_card), Residency::Hot);
            assert_eq!(
                app.lifecycle
                    .state(browser_card)
                    .map(|(_, residency)| residency),
                Some(&Residency::Hot)
            );
            assert_eq!(*app.residency(terminal_card), Residency::Hot);
            let spawned = spawns.spawns();
            assert_eq!(spawned.len(), 1);
            assert_eq!(spawned[0].0.url, url);
            assert!(spawned[0].2);
            drop(app.update(Message::LifecycleSweep));
            assert_eq!(
                spawns.spawns().len(),
                1,
                "a later sweep must reuse the browser"
            );
            drop(app);
        }

        /// A browser card focused in a window whose factory is ready, and
        /// what its lifecycle started.
        async fn hydrate(app: &mut Cagents, card: CardId, parent: window::Id) {
            app.workspace = Cagents::rebuild_workspace(&app.durable);
            let viewport = app.workspace.resize_viewport(1_200.0);
            drop(app.apply_viewport(viewport, false, DurableChange::None));
            let task = app.initialize_runtimes();
            sweep(app, task).await;
            let generation = app.browser_backend.begin(parent, Instant::now()).unwrap();
            drop(app.update(Message::BrowserFactoryReady {
                generation,
                result: Ok(BrowserFactoryBinding {
                    factory: RawWaylandSubsurfaceFactory::prepared_registry_fixture(),
                    parent_lifetime: Arc::new(ParentWindowLifetime::new(parent)),
                }),
            }));
            let operation = pend(app, Instant::now());
            drop(app.update(Message::BrowserFactoryProbed {
                generation,
                operation,
                result: CapabilityProbe::Available,
            }));
            let task = app.update(Message::FocusCard(card));
            sweep(app, task).await;
        }

        async fn sweep(app: &mut Cagents, task: Task<Message>) {
            for message in settle(app, task).await {
                if matches!(message, Message::LifecycleSweep) {
                    let task = app.update(message);
                    Box::pin(sweep(app, task)).await;
                }
            }
        }

        fn agent_page(app: &mut Cagents, card: CardId) -> crate::browser_agent::BrowserAgent {
            let CardKind::Browser(session) = &app.card_state(card).unwrap().kind else {
                unreachable!()
            };
            crate::browser_agent::BrowserAgent {
                browser: session.id,
                lineage: crate::agent_execution::Lineage(crate::model::TerminalId::new()),
                name: "Ada".into(),
                control: crate::browser_agent::BrowserControl::Agent,
            }
        }

        /// Shows `card` in a channel view read at sequence `read`, as a
        /// receipt or a scoped read would ahead of the observer's edges.
        fn show_in_view(app: &mut Cagents, card: CardId, read: u64) {
            use crate::workspace_model::views::{Pane, Scope, View};
            let scope = Scope::Channel(crate::model::ChannelId::new());
            let pane = Pane::from_card(app.card_state(card).unwrap(), None).unwrap();
            app.workspace_model.views.push(View {
                scope: scope.clone(),
                revision: 1,
                panes: vec![pane],
                retired: Vec::new(),
                chat_pane_successions: Vec::new(),
            });
            app.shared_views.view_sequences.insert(scope, read);
        }

        #[tokio::test(flavor = "current_thread")]
        async fn an_agents_page_waits_to_learn_whose_it_is_then_opens_in_its_profile() {
            let spawns = BrowserHandle::record_spawns();
            let (mut app, card, parent) = app();
            show_in_view(&mut app, card, 7);
            hydrate(&mut app, card, parent).await;
            assert!(
                spawns.spawns().is_empty(),
                "it must not open in the person's profile"
            );
            assert!(matches!(app.cards.get(&card), Some(CardRuntime::Loading)));

            // The edge that inserted it arrives, listing its agent.
            let agent = agent_page(&mut app, card);
            app.workspace_model.browser_agents.push(agent.clone());
            app.browser_agents.known_through(7);
            let (task, _) = app.settle_browser_agents();
            sweep(&mut app, task).await;
            let spawned = spawns.spawns();
            assert_eq!(spawned.len(), 1);
            assert_eq!(spawned[0].1, browser_agents::profile(agent.lineage));
            assert!(matches!(
                app.cards.get(&card),
                Some(CardRuntime::Browser(browser)) if browser.profile.is_some()
            ));
        }

        #[tokio::test(flavor = "current_thread")]
        async fn a_page_the_edges_show_is_the_persons_opens_in_the_persons_profile() {
            let spawns = BrowserHandle::record_spawns();
            let (mut app, card, parent) = app();
            show_in_view(&mut app, card, 7);
            hydrate(&mut app, card, parent).await;
            assert!(spawns.spawns().is_empty());
            app.browser_agents.known_through(7);
            let (task, _) = app.settle_browser_agents();
            sweep(&mut app, task).await;
            let spawned = spawns.spawns();
            assert_eq!(spawned.len(), 1);
            assert_eq!(spawned[0].1, None);
        }

        #[tokio::test(flavor = "current_thread")]
        async fn an_agents_page_found_in_the_persons_profile_reopens_in_its_own() {
            let spawns = BrowserHandle::record_spawns();
            let (mut app, card, parent) = app();
            hydrate(&mut app, card, parent).await;
            assert_eq!(spawns.spawns().len(), 1);
            assert_eq!(spawns.spawns()[0].1, None);

            let agent = agent_page(&mut app, card);
            app.workspace_model.browser_agents.push(agent.clone());
            let (task, _) = app.settle_browser_agents();
            sweep(&mut app, task).await;
            let spawned = spawns.spawns();
            assert_eq!(spawned.len(), 2, "the page must open again");
            assert_eq!(spawned[1].1, browser_agents::profile(agent.lineage));
            assert!(matches!(
                app.cards.get(&card),
                Some(CardRuntime::Browser(browser)) if browser.profile.is_some()
            ));
        }

        #[tokio::test(flavor = "current_thread", start_paused = true)]
        async fn without_the_daemon_an_unknown_page_waits_and_says_so() {
            let spawns = BrowserHandle::record_spawns();
            let (mut app, card, parent) = app();
            app.browser_agents.forget_registry();
            // A daemon without its model store gives no model either.
            app.shared_views.registry_unavailable = true;
            hydrate(&mut app, card, parent).await;
            assert!(spawns.spawns().is_empty(), "nothing says whose it is");
            assert!(matches!(app.cards.get(&card), Some(CardRuntime::Loading)));
            let CardKind::Browser(session) = &app.card_state(card).unwrap().kind else {
                unreachable!()
            };
            let (browser, address) = (session.id, session.current_url.clone());
            assert!(
                !app.browser_agents.records_persons(browser),
                "a page whose owner is unknown is never recorded as the person's"
            );
            // It says why once it has waited long enough itself.
            assert!(!app.browser_waits_for_daemon(card));
            app.browser_agents
                .backdate_wait(card, browser_agents::OWNERS_OVERDUE);
            assert!(app.browser_waits_for_daemon(card));

            // The person opens it blank: it loads nothing of the page's in
            // the person's profile, and offers the address to go to.
            let task = app.update(Message::BrowserAgent(browser_agents::Action::OpenBlank {
                card,
            }));
            sweep(&mut app, task).await;
            let spawned = spawns.spawns();
            assert_eq!(spawned.len(), 1);
            assert_eq!(spawned[0].1, None);
            assert_eq!(spawned[0].0.url.as_str(), "about:blank");
            assert_eq!(spawned[0].0.history.len(), 1);
            assert!(matches!(
                app.cards.get(&card),
                Some(CardRuntime::Browser(runtime))
                    if runtime.address.as_str() == address.as_str()
            ));
            assert!(!app.browser_waits_for_daemon(card));
            assert!(!app.browser_agents.records_persons(browser));
            // Where the person goes from it is this run's only: the saved
            // pane is still the page whose owner is unknown.
            let elsewhere = Url::parse("https://person.example/inbox").unwrap();
            drop(app.handle_browser_event(card, BrowserEvent::UrlChanged(elsewhere.clone())));
            drop(app.handle_browser_event(
                card,
                BrowserEvent::HistoryChanged {
                    entries: vec![Url::parse("about:blank").unwrap(), elsewhere.clone()],
                    current: 1,
                },
            ));
            let CardKind::Browser(saved) = &app.card_state(card).unwrap().kind else {
                unreachable!()
            };
            assert_eq!(saved.current_url, address);
            assert_eq!(saved.history, vec![address.clone()]);

            // The daemon comes back and lists it as an agent's: it reopens
            // in the agent's profile, at the agent's page.
            let agent = agent_page(&mut app, card);
            app.workspace_model.browser_agents.push(agent.clone());
            let (task, _) = app.settle_browser_agents();
            sweep(&mut app, task).await;
            let spawned = spawns.spawns();
            assert_eq!(spawned.len(), 2);
            assert_eq!(spawned[1].1, browser_agents::profile(agent.lineage));
            assert_eq!(spawned[1].0.url, address);
        }

        /// A pane of the person's that they opened blank while the daemon was
        /// away, and the session it saved, two pages into its history.
        async fn opened_blank(
            app: &mut Cagents,
            card: CardId,
            parent: window::Id,
        ) -> crate::model::BrowserSession {
            app.browser_agents.forget_registry();
            app.shared_views.registry_unavailable = true;
            let session = app.browser_session_mut(card).unwrap();
            let before = Url::parse("https://person.example/before").unwrap();
            session.history = vec![before, session.current_url.clone()];
            session.history_index = 1;
            let saved = session.clone();
            hydrate(app, card, parent).await;
            let task = app.update(Message::BrowserAgent(browser_agents::Action::OpenBlank {
                card,
            }));
            sweep(app, task).await;
            assert!(app.browser_stand_in(card).is_some());
            saved
        }

        fn saved(app: &Cagents, card: CardId) -> &crate::model::BrowserSession {
            let CardKind::Browser(session) = &app.card_state(card).unwrap().kind else {
                unreachable!()
            };
            session
        }

        #[tokio::test(flavor = "current_thread")]
        async fn a_pane_opened_blank_and_not_used_opens_its_saved_page_once_known_to_be_the_persons()
         {
            let spawns = BrowserHandle::record_spawns();
            let (mut app, card, parent) = app();
            let session = opened_blank(&mut app, card, parent).await;
            assert_eq!(spawns.spawns().len(), 1);

            app.browser_agents.recorded_persons(session.id);
            let (task, _) = app.settle_browser_agents();
            // The blank page's last report arrives as the pane opens again.
            drop(app.update(Message::BrowserEvent {
                card,
                profile: None,
                event: BrowserEvent::UrlChanged(Url::parse("about:blank").unwrap()),
            }));
            sweep(&mut app, task).await;
            assert!(app.browser_stand_in(card).is_none());
            assert_eq!(*saved(&app, card), session);
            let spawned = spawns.spawns();
            assert_eq!(spawned.len(), 2);
            assert_eq!(spawned[1].1, None);
            assert_eq!(spawned[1].0.url, session.current_url);
            assert_eq!(spawned[1].0.history, session.history);
            assert_eq!(spawned[1].0.history_index, 1);
        }

        #[tokio::test(flavor = "current_thread")]
        async fn a_saved_page_does_not_open_over_an_address_the_person_is_typing() {
            let spawns = BrowserHandle::record_spawns();
            let (mut app, card, parent) = app();
            let session = opened_blank(&mut app, card, parent).await;
            drop(app.update(Message::BrowserAddressChanged {
                card,
                value: "person.example/inb".into(),
            }));

            app.browser_agents.recorded_persons(session.id);
            let (task, _) = app.settle_browser_agents();
            sweep(&mut app, task).await;
            assert_eq!(spawns.spawns().len(), 1, "the blank page stays");
            assert!(matches!(
                app.cards.get(&card),
                Some(CardRuntime::Browser(runtime))
                    if runtime.address.as_str() == "person.example/inb"
            ));
            assert_eq!(*saved(&app, card), session);

            // Where they went is saved as soon as the page is there.
            let inbox = Url::parse("https://person.example/inbox").unwrap();
            drop(app.handle_browser_event(card, BrowserEvent::UrlChanged(inbox.clone())));
            assert!(app.browser_stand_in(card).is_none());
            assert_eq!(saved(&app, card).current_url, inbox);
            assert_eq!(spawns.spawns().len(), 1);
        }

        #[tokio::test(flavor = "current_thread")]
        async fn a_saved_page_does_not_open_over_a_page_the_person_is_opening() {
            let spawns = BrowserHandle::record_spawns();
            let (mut app, card, parent) = app();
            let session = opened_blank(&mut app, card, parent).await;
            // Opened before the blank page was there, which arrived since.
            let inbox = Url::parse("https://person.example/inbox").unwrap();
            app.browser_session_mut(card).unwrap().history = vec![inbox.clone()];
            drop(app.handle_browser_event(
                card,
                BrowserEvent::UrlChanged(Url::parse("about:blank").unwrap()),
            ));

            app.browser_agents.recorded_persons(session.id);
            let (task, _) = app.settle_browser_agents();
            sweep(&mut app, task).await;
            assert_eq!(spawns.spawns().len(), 1, "the page goes on opening");
            assert_eq!(*saved(&app, card), session);

            drop(app.handle_browser_event(card, BrowserEvent::UrlChanged(inbox.clone())));
            assert!(app.browser_stand_in(card).is_none());
            assert_eq!(saved(&app, card).current_url, inbox);
            assert_eq!(spawns.spawns().len(), 1);
        }

        #[tokio::test(flavor = "current_thread")]
        async fn without_the_daemon_a_page_known_to_be_an_agents_opens_in_its_profile() {
            let spawns = BrowserHandle::record_spawns();
            let (mut app, card, parent) = app();
            app.browser_agents.forget_registry();
            app.shared_views.registry_unavailable = true;
            let CardKind::Browser(session) = &app.card_state(card).unwrap().kind else {
                unreachable!()
            };
            let (browser, address) = (session.id, session.current_url.clone());
            let lineage = crate::agent_execution::Lineage(crate::model::TerminalId::new());
            app.browser_agents.recorded_agents(browser, lineage);
            // Recorded as the person's too, as a damaged record might: the
            // agent's record wins.
            app.browser_agents.recorded_persons(browser);
            hydrate(&mut app, card, parent).await;
            let spawned = spawns.spawns();
            assert_eq!(spawned.len(), 1);
            assert_eq!(spawned[0].1, browser_agents::profile(lineage));
            assert_eq!(spawned[0].0.url, address);
        }

        #[tokio::test(flavor = "current_thread")]
        async fn without_the_daemon_a_page_known_to_be_the_persons_opens_at_once() {
            let spawns = BrowserHandle::record_spawns();
            let (mut app, card, parent) = app();
            app.browser_agents.forget_registry();
            let CardKind::Browser(session) = &app.card_state(card).unwrap().kind else {
                unreachable!()
            };
            app.browser_agents.recorded_persons(session.id);
            hydrate(&mut app, card, parent).await;
            let spawned = spawns.spawns();
            assert_eq!(spawned.len(), 1);
            assert_eq!(spawned[0].1, None);
            assert!(!app.browser_waits_for_daemon(card));
        }

        #[tokio::test(flavor = "current_thread")]
        async fn focused_before_factory_obtains_admission() {
            restored_half_width_browser_admission(true).await;
        }

        #[tokio::test(flavor = "current_thread")]
        async fn focused_after_factory_obtains_admission() {
            restored_half_width_browser_admission(false).await;
        }
    }

    #[test]
    fn overdue_callbacks_time_out_and_retry_checks_again() {
        let (mut app, card, parent) = app();
        let generation = app
            .browser_backend
            .begin(parent, Instant::now() - CALLBACK_TIMEOUT)
            .unwrap();
        let _ = app.browser_factory_poll(generation);
        assert_eq!(
            app.browser_unavailable_reason(),
            Some(BrowserUnavailable::TimedOut)
        );
        assert_eq!(
            app.browser_host_load(card),
            browser_host::LoadState::Unavailable
        );
        assert!(matches!(app.cards.get(&card), Some(CardRuntime::Failed(_))));
        assert_eq!(app.browser_backend.settled, vec![card]);
        // A retired check's results install nothing.
        let _ = app.browser_factory_probed(generation, Uuid::new_v4(), CapabilityProbe::Available);
        let _ = app.browser_factory_ready(generation, Err(BrowserUnavailable::NotWayland));
        assert_eq!(
            app.browser_unavailable_reason(),
            Some(BrowserUnavailable::TimedOut)
        );
        assert!(app.browser_factory.is_none());
        // Nothing starts a check again by itself...
        let _ = app.browser_factory_task();
        assert_eq!(
            app.browser_unavailable_reason(),
            Some(BrowserUnavailable::TimedOut)
        );
        // ...but Retry does, and the pane waits for it.
        let _ = app.retry_card(card);
        assert!(app.browser_unavailable_reason().is_none());
        assert!(matches!(app.cards.get(&card), Some(CardRuntime::Loading)));
        assert!(matches!(app.browser_backend.phase, Phase::Checking { .. }));
        assert_ne!(app.browser_backend.generation, Some(generation));
        assert_eq!(
            app.browser_host_load(card),
            browser_host::LoadState::Loading
        );
    }

    #[test]
    fn a_ui_thread_stall_before_the_first_probe_does_not_time_out_the_check() {
        let (mut app, card, parent) = app();
        // Restoring the workspace held the UI thread well past the
        // compositor's deadline before the first probe could run.
        let begun = Instant::now() - 4 * PROBE_TIMEOUT;
        let generation = app.browser_backend.begin(parent, begun).unwrap();
        let _ = app.browser_factory_poll(generation);
        assert!(app.browser_unavailable_reason().is_none());
        let first = pend(&mut app, begun + 3 * PROBE_TIMEOUT);
        let answered = Instant::now();
        let _ = app.browser_factory_probed(generation, first, CapabilityProbe::Pending);
        assert!(app.browser_unavailable_reason().is_none());
        // The compositor's time starts with the requests the first probe sent.
        assert!(deadline(&app) >= answered + PROBE_TIMEOUT);
        assert!(matches!(app.cards.get(&card), Some(CardRuntime::Loading)));
    }

    #[test]
    fn a_late_poll_looks_again_and_only_silence_after_the_deadline_times_out() {
        let (mut app, card, parent) = app();
        let generation = app.browser_backend.begin(parent, Instant::now()).unwrap();
        let first = pend(&mut app, Instant::now());
        let _ = app.browser_factory_probed(generation, first, CapabilityProbe::Pending);
        // The UI thread delivers the next poll after the deadline: it looks
        // again rather than giving up on what it has not seen.
        if let Phase::Checking { deadline, .. } = &mut app.browser_backend.phase {
            *deadline = Instant::now() - POLL_INTERVAL;
        }
        let _ = app.browser_factory_poll(generation);
        assert!(app.browser_unavailable_reason().is_none());
        // A probe queued before the deadline proves nothing when it answers
        // late, however long the UI thread held it.
        let due = deadline(&app);
        let before = pend(&mut app, due - POLL_INTERVAL);
        let _ = app.browser_factory_probed(generation, before, CapabilityProbe::Pending);
        assert!(app.browser_unavailable_reason().is_none());
        // One queued after it that still finds no answer does.
        let after = pend(&mut app, due);
        let _ = app.browser_factory_probed(generation, after, CapabilityProbe::Pending);
        assert_eq!(
            app.browser_unavailable_reason(),
            Some(BrowserUnavailable::TimedOut)
        );
        assert!(matches!(app.cards.get(&card), Some(CardRuntime::Failed(_))));
    }

    #[test]
    fn a_probe_winit_never_runs_is_bounded() {
        let (mut app, _, parent) = app();
        let generation = app.browser_backend.begin(parent, Instant::now()).unwrap();
        let first = pend(&mut app, Instant::now());
        let _ = app.browser_factory_probed(generation, first, CapabilityProbe::Pending);
        let lost = Instant::now() - PROBE_TIMEOUT - CALLBACK_TIMEOUT;
        if let Phase::Checking { deadline, .. } = &mut app.browser_backend.phase {
            *deadline = lost;
        }
        pend(&mut app, lost);
        let _ = app.browser_factory_poll(generation);
        assert_eq!(
            app.browser_unavailable_reason(),
            Some(BrowserUnavailable::TimedOut)
        );
    }

    #[test]
    fn a_check_that_succeeds_withdraws_the_report_and_loads_the_panes_an_earlier_one_gave_up_on() {
        let (mut app, card, parent) = app();
        app.browser_backend.begin(parent, Instant::now()).unwrap();
        let _ = app.browser_factory_unavailable(BrowserUnavailable::TimedOut);
        assert!(matches!(app.cards.get(&card), Some(CardRuntime::Failed(_))));
        let closed = CardId::new();
        app.browser_backend.settled.push(closed);
        // The report the window has drained into its notices goes too.
        let report = app.status.take().unwrap();
        app.report_notice(report);
        assert!(app.notice_stands(NoticeKey::BrowserUnavailable));
        app.browser_recovered();
        assert!(!app.notice_stands(NoticeKey::BrowserUnavailable));
        assert!(matches!(app.cards.get(&card), Some(CardRuntime::Loading)));
        assert!(!app.cards.contains_key(&closed));
        assert!(app.browser_backend.settled.is_empty());
    }

    /// The labels of the enabled buttons the whole window draws.
    fn buttons(app: &Cagents) -> Vec<String> {
        use iced::{
            Size,
            advanced::clipboard,
            mouse,
            runtime::user_interface::{Cache, UserInterface},
        };
        let mut renderer = super::super::tests::headless_renderer();
        let mut ui = UserInterface::build(
            cosmic::ApplicationExt::view_main(app),
            Size::new(1280.0, 900.0),
            Cache::default(),
            &mut renderer,
        );
        ui.update(
            &[],
            mouse::Cursor::Unavailable,
            &mut renderer,
            &mut clipboard::Null,
            &mut Vec::new(),
        );
        ui.draw(
            &mut renderer,
            &cosmic::theme::active(),
            &iced::advanced::renderer::Style::default(),
            mouse::Cursor::Unavailable,
        );
        let tree = ui.a11y_nodes(mouse::Cursor::Unavailable);
        tree.root()
            .iter()
            .chain(tree.children())
            .filter(|node| {
                node.node().role() == iced_accessibility::accesskit::Role::Button
                    && !node.node().is_disabled()
            })
            .filter_map(|node| node.node().label().map(str::to_owned))
            .collect()
    }

    // The headless renderer starts its own runtime, so this test drives its
    // tasks on one of its own rather than running inside one.
    #[test]
    fn a_restored_pane_offers_the_system_browser_without_opening_it() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        for (reason, retry) in [
            (BrowserUnavailable::TimedOut, true),
            (BrowserUnavailable::NotWayland, false),
        ] {
            let (mut app, card, parent) = app();
            // Native layout measures the workspace before exposing pane controls.
            let viewport = app.workspace.resize_viewport(900.0);
            drop(app.apply_viewport(viewport, false, DurableChange::None));
            let opened = recording(&mut app);
            app.browser_backend.begin(parent, Instant::now()).unwrap();
            // The restored pane was waiting for the check when it gave up.
            let task = app.browser_factory_unavailable(reason);
            runtime.block_on(settle(&mut app, task));
            let task = app.lifecycle_sweep();
            runtime.block_on(settle(&mut app, task));
            assert!(matches!(app.cards.get(&card), Some(CardRuntime::Failed(_))));
            assert!(
                opened.lock().unwrap().is_empty(),
                "{reason:?} opened a page"
            );
            let buttons = buttons(&app);
            assert!(
                buttons
                    .iter()
                    .any(|label| label == "Open this page in your system browser"),
                "{reason:?}: {buttons:?}"
            );
            assert_eq!(
                buttons
                    .iter()
                    .any(|label| label == "Retry the integrated browser"),
                retry,
                "{reason:?}: {buttons:?}"
            );
            // The saved descriptor is what the action opens.
            let (_, url) = app.browser_system_request(card).unwrap();
            assert_eq!(url.host_str(), Some("example.test"));
            let task = app.open_browser_in_system(card);
            runtime.block_on(settle(&mut app, task));
            assert_eq!(opened.lock().unwrap().len(), 1);
        }
    }

    #[test]
    fn missing_protocol_latch_blocks_retry_without_rewriting_saved_descriptor() {
        let (mut app, card, parent) = app();
        app.browser_backend.begin(parent, Instant::now()).unwrap();
        let missing = MissingWaylandProtocols::from_advertised([
            ("wl_compositor", 1),
            ("wl_subcompositor", 1),
        ]);
        let _ = app.browser_factory_unavailable(BrowserUnavailable::MissingProtocols(missing));
        let saved = app.card_state(card).unwrap().clone();
        let residency = app.residency(card).clone();
        let focus = app.workspace.focused();
        for _ in 0..3 {
            let _ = app.retry_card(card);
            let _ = app.browser_factory_task();
        }
        assert_eq!(app.card_state(card).unwrap().kind, saved.kind);
        assert_eq!(*app.residency(card), residency);
        assert_eq!(app.workspace.focused(), focus);
        assert!(app.browser_factory.is_none());
        assert!(matches!(app.cards.get(&card), Some(CardRuntime::Failed(_))));
        assert!(app.browser_system_request(card).is_some());
    }

    async fn settle(app: &mut Cagents, task: Task<Message>) -> Vec<Message> {
        use cosmic::iced::futures::StreamExt;
        let mut messages = Vec::new();
        if let Some(mut stream) = iced::runtime::task::into_stream(task) {
            while let Some(action) = stream.next().await {
                if let iced::runtime::Action::Output(cosmic::Action::App(message)) = action {
                    messages.push(message);
                }
            }
        }
        for message in &messages {
            if let Message::BrowserFallbackOpened { result, reason } = message {
                let _ = app.update(Message::BrowserFallbackOpened {
                    result: result.clone(),
                    reason: *reason,
                });
            }
        }
        messages
    }

    fn recording(app: &mut Cagents) -> Arc<std::sync::Mutex<Vec<Url>>> {
        let opened = Arc::default();
        app.system_url_opener = file_manager::SystemUrlOpener::Recording(Arc::clone(&opened));
        opened
    }

    fn notice_messages(app: &Cagents) -> Vec<&str> {
        app.notices
            .recent()
            .map(|entry| entry.notice.message.as_str())
            .collect()
    }

    /// Closing the desktop's application chooser opens nothing, so no
    /// notice says the page opened, and none reports a failure.
    #[test]
    fn a_closed_chooser_is_neither_an_open_nor_a_failure() {
        let (mut app, card, _) = app();
        let (browser, _) = app.browser_system_request(card).unwrap();
        drop(app.update(Message::BrowserSystemOpened {
            card,
            browser,
            opened: Ok(file_manager::Opened::Dismissed),
        }));
        drop(app.update(Message::ExternalUrlOpened(Ok(
            file_manager::Opened::Dismissed,
        ))));
        assert_eq!(notice_messages(&app), Vec::<&str>::new());

        // The chooser came from the fallback, so why it appeared still shows.
        drop(app.update(Message::BrowserFallbackOpened {
            result: Ok(file_manager::Opened::Dismissed),
            reason: BrowserUnavailable::NotWayland,
        }));
        let notice = &app.notices.recent().next().unwrap().notice;
        assert!(!notice.message.contains("Opened"), "{}", notice.message);
        assert_eq!(notice.severity, NoticeSeverity::Warning);
        assert_eq!(
            notice.details.as_deref(),
            Some(BrowserUnavailable::NotWayland.to_string().as_str())
        );
    }

    #[tokio::test]
    async fn an_explicit_open_goes_to_the_system_browser_while_unavailable() {
        let (mut app, _, parent) = app();
        let opened = recording(&mut app);
        app.browser_backend.begin(parent, Instant::now()).unwrap();
        let _ = app.browser_factory_unavailable(BrowserUnavailable::NotWayland);
        let cards = app.durable.cards.len();
        let focused = app.workspace.focused();
        let page = Url::parse("https://example.test/new").unwrap();
        let task = app.add_browser(page.clone());
        settle(&mut app, task).await;
        assert_eq!(*opened.lock().unwrap(), vec![page]);
        // No dead-end pane, and the reason is in the notice.
        assert_eq!(app.durable.cards.len(), cards);
        assert_eq!(app.workspace.focused(), focused);
        let notice = &app
            .notices
            .entries
            .iter()
            .find(|entry| entry.notice.message.contains("system browser"))
            .expect("a notice saying where the page went")
            .notice;
        assert_eq!(
            notice.details.as_deref(),
            Some(BrowserUnavailable::NotWayland.to_string().as_str())
        );
        // A settled reason no check can change starts no new one.
        assert_eq!(
            app.browser_unavailable_reason(),
            Some(BrowserUnavailable::NotWayland)
        );
        assert!(app.browser_factory.is_none());
    }

    #[tokio::test]
    async fn an_explicit_open_after_a_timeout_also_checks_again() {
        let (mut app, _, parent) = app();
        let opened = recording(&mut app);
        app.browser_backend.begin(parent, Instant::now()).unwrap();
        let _ = app.browser_factory_unavailable(BrowserUnavailable::TimedOut);
        let page = Url::parse("https://example.test/next").unwrap();
        let task = app.add_browser(page.clone());
        // The check starts again so that the next page can open here.
        assert!(matches!(app.browser_backend.phase, Phase::Checking { .. }));
        let messages = settle(&mut app, task).await;
        assert_eq!(*opened.lock().unwrap(), vec![page]);
        assert!(
            messages
                .iter()
                .any(|message| matches!(message, Message::BrowserFallbackOpened { .. }))
        );
    }

    #[tokio::test]
    async fn a_page_the_system_browser_cannot_show_still_gets_a_pane() {
        let (mut app, _, parent) = app();
        let opened = recording(&mut app);
        app.browser_backend.begin(parent, Instant::now()).unwrap();
        let _ = app.browser_factory_unavailable(BrowserUnavailable::NotWayland);
        let task = app.add_browser(Url::parse("about:blank").unwrap());
        settle(&mut app, task).await;
        assert!(opened.lock().unwrap().is_empty());
        let card = app.workspace.focused().unwrap();
        assert!(matches!(app.cards.get(&card), Some(CardRuntime::Failed(_))));
        assert!(app.browser_factory.is_none());
        assert_eq!(
            app.browser_host_load(card),
            browser_host::LoadState::Unavailable
        );
    }

    #[test]
    fn old_generation_result_cannot_settle_a_new_parent() {
        let (mut app, _, parent) = app();
        let old = app.browser_backend.begin(parent, Instant::now()).unwrap();
        app.release_browser_parent();
        let next_parent = window::Id::unique();
        app.core.set_main_window_id(Some(next_parent));
        let next = app
            .browser_backend
            .begin(next_parent, Instant::now())
            .unwrap();
        let _ = app.browser_factory_ready(old, Err(BrowserUnavailable::NotWayland));
        let _ = app.browser_factory_probed(old, Uuid::new_v4(), CapabilityProbe::Available);
        assert!(app.browser_backend.checking(next, Some(next_parent)));
        assert!(app.browser_unavailable_reason().is_none());
        assert!(app.browser_factory.is_none());
    }
    #[test]
    fn prior_poll_completion_cannot_clear_a_new_pending_poll() {
        let (mut app, _, parent) = app();
        let generation = app.browser_backend.begin(parent, Instant::now()).unwrap();
        let operation = pend(&mut app, Instant::now());
        let _ = app.browser_factory_probed(
            generation,
            Uuid::new_v4(),
            CapabilityProbe::Unavailable(BrowserUnavailable::InitializationFailed),
        );
        assert!(matches!(&app.browser_backend.phase,
            Phase::Checking { probe_pending: Some(current), .. } if current.operation == operation));
        assert_eq!(
            app.browser_backend
                .progress
                .as_ref()
                .unwrap()
                .probes_completed,
            0
        );
        let _ = app.browser_factory_probed(generation, operation, CapabilityProbe::Pending);
        assert!(matches!(
            &app.browser_backend.phase,
            Phase::Checking {
                probe_pending: None,
                ..
            }
        ));
        let progress = app.browser_backend.progress.as_ref().unwrap();
        assert_eq!(progress.probes_completed, 1);
        assert!(progress.pending_reported);
        app.release_browser_parent();
        assert!(app.browser_backend.progress.is_none());
        app.browser_backend.begin(parent, Instant::now()).unwrap();
        let progress = app.browser_backend.progress.as_ref().unwrap();
        assert_eq!(progress.probes_completed, 0);
        assert!(!progress.pending_reported);
    }

    #[test]
    fn a_late_binding_error_still_reports_its_own_reason() {
        let (mut app, _, parent) = app();
        let generation = app
            .browser_backend
            .begin(parent, Instant::now() - PROBE_TIMEOUT)
            .unwrap();
        let _ = app.browser_factory_ready(generation, Err(BrowserUnavailable::NotWayland));
        assert_eq!(
            app.browser_unavailable_reason(),
            Some(BrowserUnavailable::NotWayland)
        );
    }
    #[cfg(feature = "browser-protocol-fixture")]
    #[test]
    fn a_pages_window_knows_the_pane_that_opened_it() {
        let spawns = BrowserHandle::record_spawns();
        let (mut app, page, parent) = app();
        app.browser_factory = Some(RawWaylandSubsurfaceFactory::prepared_registry_fixture());
        app.browser_backend.parent = Some(parent);
        app.browser_backend.phase = Phase::Available;
        drop(app.update(Message::OpenPageWindow {
            opener: page,
            url: Url::parse("https://accounts.example.test/").unwrap(),
            background: false,
            gesture: true,
            asked: Instant::now(),
            window: Some(crate::browser::PageWindow::fixture()),
        }));
        let window = app.workspace.focused().unwrap();
        assert_ne!(window, page);
        assert_eq!(spawns.spawns().len(), 1);
        assert_eq!(app.page_opener(window), Some(page));
    }

    /// Runs `test`, of this module, in a process of its own whose window is
    /// a device's: a process chooses its device once. Answers whether this is
    /// that process, where the test goes on.
    #[cfg(feature = "browser-protocol-fixture")]
    fn in_device_window(test: &str) -> bool {
        const CHILD: &str = "CAGENTS_TEST_DEVICE_BROWSER_LOCALHOST";
        if std::env::var_os(CHILD).is_some() {
            crate::device::save(crate::device::Device {
                name: "links-test".into(),
                host: "fixture.invalid".into(),
                executable: "cagents".into(),
            })
            .unwrap();
            crate::device::select(Some("links-test")).unwrap();
            return true;
        }
        let root = tempfile::tempdir().unwrap();
        let test = format!("app::browser_backend::action_tests::{test}");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &test, "--nocapture"])
            .env(CHILD, "1")
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_DATA_HOME", root.path().join("data"))
            .env("XDG_STATE_HOME", root.path().join("state"))
            .env("XDG_CACHE_HOME", root.path().join("cache"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        false
    }

    /// Runs `act` with no descriptor to spare, so it can open no port.
    #[cfg(feature = "browser-protocol-fixture")]
    fn without_descriptors(act: impl FnOnce()) {
        let limit = |soft: libc::rlim_t, hard: libc::rlim_t| {
            let limit = libc::rlimit {
                rlim_cur: soft,
                rlim_max: hard,
            };
            // SAFETY: setrlimit only reads the struct it is given.
            assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
        };
        let mut before = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: getrlimit writes this valid struct.
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut before) },
            0
        );
        limit(0, before.rlim_max);
        act();
        limit(before.rlim_cur, before.rlim_max);
    }

    /// A browser pane saves the device's own address, not the port that
    /// stands for it here until the window closes, and reaches the device
    /// again when it is restored or duplicated. Only the page it starts on
    /// opens a port; one in its history does once the pane goes there.
    #[cfg(feature = "browser-protocol-fixture")]
    #[test]
    fn a_restored_panes_localhost_is_the_devices_in_its_window() {
        if !in_device_window("a_restored_panes_localhost_is_the_devices_in_its_window") {
            return;
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _entered = runtime.enter();
        let spawns = BrowserHandle::record_spawns();
        let (mut app, page, parent) = app();
        app.browser_factory = Some(RawWaylandSubsurfaceFactory::prepared_registry_fixture());
        app.browser_backend.parent = Some(parent);
        app.browser_backend.phase = Phase::Available;
        let opened = recording(&mut app);
        let taken = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let there = taken.local_addr().unwrap().port();
        let at =
            |port: u16, path: &str| Url::parse(&format!("http://localhost:{port}/{path}")).unwrap();
        let session = |app: &Cagents, card: CardId| {
            let CardKind::Browser(session) = &app.card_state(card).unwrap().kind else {
                panic!("{card:?} is no browser pane")
            };
            session.clone()
        };
        let last = || spawns.spawns().last().unwrap().0.clone();

        // Two pages before it, each on another of the device's ports.
        let taken_too = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let earlier = at(taken_too.local_addr().unwrap().port(), "a");
        let taken_first = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let first = at(taken_first.local_addr().unwrap().port(), "first");
        let device = crate::device::selected().unwrap();
        let carried = |url: &Url| crate::device::loopback::carried(device, url);

        // As the window that saved it left it.
        let CardKind::Browser(saved) = &mut app.card_state_mut(page).unwrap().kind else {
            unreachable!()
        };
        saved.current_url = at(there, "b");
        saved.history = vec![first.clone(), earlier.clone(), at(there, "b")];
        saved.history_index = 2;
        let saved = saved.clone();
        app.remember_persons_browser(saved.id);
        // With no port to open here, its page can't start: the address would
        // lead to this computer's own server.
        without_descriptors(|| drop(app.retry_card(page)));
        assert!(spawns.spawns().is_empty());
        assert!(matches!(app.cards.get(&page), Some(CardRuntime::Failed(_))));
        assert_eq!(session(&app, page), saved);
        assert_eq!(carried(&at(there, "b")), None);

        let _carrying = app.retry_card(page);
        let here = last().url.port().unwrap();
        assert_ne!(here, there, "that port is this computer's own server");
        assert_eq!(last().url, at(here, "b"));
        assert_eq!(
            last().history,
            [first.clone(), earlier.clone(), at(here, "b")]
        );
        assert_eq!(session(&app, page), saved);
        assert_eq!(carried(&earlier), None, "one port is open");

        // Back opens the other, or stays.
        without_descriptors(|| assert!(app.carry_history_step(page, -1).is_none()));
        assert_eq!(
            app.status.as_ref().unwrap().message,
            "Couldn't open links-test's port on this computer."
        );
        assert_eq!(carried(&earlier), None);
        assert!(app.carry_history_step(page, 1).is_some(), "no such page");
        let _carrying_back = app.update(Message::BrowserBack(page));
        let back = carried(&earlier).expect("Back opens its page's port");
        assert_ne!(back.port(), earlier.port());
        assert_eq!(back.path(), "/a");

        // Pressed again before the browser reports the first step, it opens
        // the port of the page before that. The reports catch up one by one.
        assert_eq!(carried(&first), None);
        assert_eq!(session(&app, page).history_index, 2);
        let _carrying_first = app.update(Message::BrowserBack(page));
        let start = carried(&first).expect("the second Back opens its page's port");
        assert_eq!(start.path(), "/first");
        let stepping = |app: &Cagents| match app.cards.get(&page) {
            Some(CardRuntime::Browser(browser)) => browser.stepping,
            _ => panic!("the restored pane has no page"),
        };
        for (current, under_way) in [(1, Some(0)), (0, None)] {
            drop(app.handle_browser_event(
                page,
                BrowserEvent::HistoryChanged {
                    entries: vec![start.clone(), back.clone(), at(here, "b")],
                    current,
                },
            ));
            assert_eq!(session(&app, page).history_index, current);
            assert_eq!(stepping(&app), under_way);
        }

        // Where its page goes is saved as the device writes it too, while the
        // address bar shows where it is here.
        drop(app.handle_browser_event(page, BrowserEvent::UrlChanged(at(here, "c"))));
        drop(app.handle_browser_event(
            page,
            BrowserEvent::HistoryChanged {
                entries: vec![back, at(here, "b"), at(here, "c")],
                current: 2,
            },
        ));
        let moved = session(&app, page);
        assert_eq!(moved.current_url, at(there, "c"));
        assert_eq!(moved.history, [earlier, at(there, "b"), at(there, "c")]);
        assert_eq!(moved.history_index, 2);
        let Some(CardRuntime::Browser(browser)) = app.cards.get(&page) else {
            panic!("the restored pane has no page")
        };
        assert_eq!(browser.address.editable_str(true), at(here, "c").as_str());

        let source = app.card_state(page).unwrap().clone();
        drop(app.duplicate_pane_in_scope(source, None));
        let copy = app.durable.focused.unwrap();
        assert_ne!(copy, page);
        assert_eq!(last().url, at(here, "c"));
        assert_eq!(session(&app, copy).current_url, at(there, "c"));

        // A new pane saves the same, and the system browser gets a port that
        // reaches the device.
        drop(app.update(Message::OpenBrowserFromPage(at(here, "d"))));
        let new = app.durable.focused.unwrap();
        assert_eq!(last().url, at(here, "d"));
        assert_eq!(session(&app, new).current_url, at(there, "d"));
        assert_eq!(session(&app, new).history, [at(there, "d")]);
        let task = app.open_browser_in_system(new);
        runtime.block_on(settle(&mut app, task));
        assert_eq!(*opened.lock().unwrap(), [at(here, "d")]);
    }

    /// In a device's window, `localhost` typed in a browser pane or opened
    /// from the page of one means the device, as in a chat's link. The port
    /// that stands here for one of the device's is not taken for another.
    #[cfg(feature = "browser-protocol-fixture")]
    #[test]
    fn a_browser_panes_localhost_is_the_devices_in_its_window() {
        if !in_device_window("a_browser_panes_localhost_is_the_devices_in_its_window") {
            return;
        }
        let spawns = BrowserHandle::record_spawns();
        let (mut app, page, parent) = app();
        app.browser_factory = Some(RawWaylandSubsurfaceFactory::prepared_registry_fixture());
        app.browser_backend.parent = Some(parent);
        app.browser_backend.phase = Phase::Available;
        let opened = recording(&mut app);
        let at = |port: u16| Url::parse(&format!("http://localhost:{port}/app")).unwrap();
        let popup = |url: Url| Message::OpenPageWindow {
            opener: page,
            url,
            background: false,
            gesture: true,
            asked: Instant::now(),
            window: Some(crate::browser::PageWindow::fixture()),
        };
        let sent = |app: &Cagents| {
            let card = app.workspace.focused().unwrap();
            let Some(CardRuntime::Browser(browser)) = app.cards.get(&card) else {
                panic!("no page in {card:?}")
            };
            browser.handle.sent_navigations()
        };
        let last = || spawns.spawns().last().unwrap().0.url.clone();

        // This computer's own server has the port, so another stands for it.
        // The page's window went to that server, and is sent on.
        let taken = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let there = taken.local_addr().unwrap().port();
        drop(app.update(Message::FocusCard(page)));
        let _carried = app.update(popup(at(there)));
        let here = last().port().unwrap();
        assert_ne!(here, there);
        assert_eq!(last(), at(here));
        assert_eq!(sent(&app), [at(here)]);
        assert_eq!(
            app.notices.recent().next().unwrap().notice.message,
            format!("Port {there} on links-test opens as port {here} on this computer.")
        );

        // A window that is at the device already keeps what it loaded.
        drop(app.update(Message::FocusCard(page)));
        drop(app.update(popup(at(here))));
        assert_eq!(last(), at(here));
        assert!(sent(&app).is_empty());

        for port in [there, here] {
            let card = app.workspace.focused().unwrap();
            let Some(CardRuntime::Browser(browser)) = app.cards.get_mut(&card) else {
                panic!("no page in {card:?}")
            };
            browser.address = BrowserAddress::user_input(format!("localhost:{port}/app"));
            drop(app.update(Message::BrowserNavigate(card)));
            assert_eq!(sent(&app), [at(here)], "typed {port}");
        }

        // Without a port to open, the page stays and so does what was typed.
        let other = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = other.local_addr().unwrap().port();
        let card = app.workspace.focused().unwrap();
        let typed = BrowserAddress::user_input(format!("localhost:{port}/app"));
        let Some(CardRuntime::Browser(browser)) = app.cards.get_mut(&card) else {
            panic!("no page in {card:?}")
        };
        browser.address = typed.clone();
        without_descriptors(|| drop(app.update(Message::BrowserNavigate(card))));
        assert!(sent(&app).is_empty());
        let Some(CardRuntime::Browser(browser)) = app.cards.get(&card) else {
            panic!("no page in {card:?}")
        };
        assert_eq!(browser.address, typed);

        // A window the page opened by itself opens no port, and neither does
        // one whose page has closed.
        let cards = app.durable.cards.len();
        let window =
            |opener: CardId, url: Url, gesture: bool, asked: Instant| Message::OpenPageWindow {
                opener,
                url,
                background: false,
                gesture,
                asked,
                window: Some(crate::browser::PageWindow::fixture()),
            };
        drop(app.update(Message::FocusCard(page)));
        drop(app.update(window(page, at(port), false, Instant::now())));
        assert_eq!(last(), at(port));
        assert!(sent(&app).is_empty());
        drop(app.update(window(CardId::new(), at(port), true, Instant::now())));
        assert_eq!(app.durable.cards.len(), cards + 1);
        let device = crate::device::selected().unwrap();
        let opened_now = crate::device::loopback::open(device, &at(port)).unwrap();
        assert!(opened_now.carry.is_some(), "neither opened the port");

        // Two windows that were loading before their port opened both go
        // again. One asked for since doesn't, though it names the address
        // another way.
        let free = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = free.local_addr().unwrap().port();
        drop(free);
        let any = Url::parse(&format!("http://0.0.0.0:{port}/app")).unwrap();
        let asked = Instant::now();
        drop(app.update(Message::FocusCard(page)));
        let _carried_too = app.update(window(page, any.clone(), true, asked));
        // Free a moment ago, so most likely the port itself. Where another
        // program took it since, one stands for it, and no window that names
        // the port is there already.
        let shown = last();
        assert_eq!(sent(&app), [shown.clone()]);
        drop(app.update(Message::FocusCard(page)));
        drop(app.update(window(page, any.clone(), true, asked)));
        assert_eq!(sent(&app), [shown.clone()]);
        drop(app.update(Message::FocusCard(page)));
        drop(app.update(window(page, any, true, Instant::now())));
        assert_eq!(last(), shown);
        assert_eq!(sent(&app).is_empty(), shown == at(port));

        // The page's menu, here and in the system browser.
        drop(app.update(Message::OpenBrowserFromPage(at(there))));
        assert_eq!(last(), at(here));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        for port in [there, here] {
            let task = app.open_page_link(at(port), LinkOpenDestination::SystemDefault);
            runtime.block_on(settle(&mut app, task));
        }
        assert_eq!(*opened.lock().unwrap(), [at(here), at(here)]);

        // Other addresses are left as they are.
        let elsewhere = Url::parse("https://example.test/docs").unwrap();
        drop(app.update(Message::FocusCard(page)));
        drop(app.update(popup(elsewhere.clone())));
        assert_eq!(last(), elsewhere);
        assert!(sent(&app).is_empty());
    }

    #[cfg(feature = "browser-protocol-fixture")]
    #[test]
    fn cloned_binding_completion_preserves_the_accepted_factory_until_parent_release() {
        let (mut app, _, parent) = app();
        let factory = RawWaylandSubsurfaceFactory::prepared_registry_fixture();
        let lifetime = Arc::new(ParentWindowLifetime::new(parent));
        app.browser_factory = Some(factory.clone());
        app.browser_parent_lifetime = Some(lifetime.clone());
        app.browser_backend.parent = Some(parent);
        app.browser_backend.phase = Phase::Available;
        let _ = app.browser_factory_ready(
            Uuid::new_v4(),
            Ok(BrowserFactoryBinding {
                factory: factory.clone(),
                parent_lifetime: lifetime.clone(),
            }),
        );
        assert!(lifetime.active.load(Ordering::Acquire));
        use crate::browser::WaylandSubsurfaceFactory;
        assert_eq!(factory.availability(), CapabilityProbe::Available);
        app.release_browser_parent();
        assert!(!lifetime.active.load(Ordering::Acquire));
        assert_eq!(
            factory.availability(),
            CapabilityProbe::Unavailable(BrowserUnavailable::ParentUnavailable)
        );
    }

    #[tokio::test]
    async fn missing_browser_host_latches_unavailable_preserves_descriptors_and_routes_links_externally()
     {
        let (mut app, card, _) = app();
        let saved = app.card_state(card).unwrap().clone();
        let opened = recording(&mut app);
        app.browser_backend.host_available = Some(false);
        let _ = app.browser_factory_task();
        assert_eq!(
            app.browser_unavailable_reason(),
            Some(BrowserUnavailable::HostUnavailable)
        );
        assert!(app.browser_factory.is_none());
        assert!(matches!(app.cards.get(&card), Some(CardRuntime::Failed(_))));
        assert_eq!(app.card_state(card).unwrap().kind, saved.kind);
        assert!(app.browser_system_request(card).is_some());
        // Calling again stays latched without starting a Wayland probe.
        let _ = app.browser_factory_task();
        assert_eq!(
            app.browser_unavailable_reason(),
            Some(BrowserUnavailable::HostUnavailable)
        );
        // Opening a new page goes to the system browser instead of a dead-end pane.
        let page = Url::parse("https://example.test/from-link").unwrap();
        let cards = app.durable.cards.len();
        let task = app.add_browser(page.clone());
        settle(&mut app, task).await;
        assert_eq!(*opened.lock().unwrap(), vec![page]);
        assert_eq!(app.durable.cards.len(), cards);
    }

    #[test]
    fn missing_browser_host_without_browser_panes_stays_quiet_on_startup() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        app.core.set_main_window_id(Some(window::Id::unique()));
        app.browser_backend.host_available = Some(false);
        app.status = None;
        let _ = app.browser_factory_task();
        assert_eq!(
            app.browser_unavailable_reason(),
            Some(BrowserUnavailable::HostUnavailable)
        );
        assert!(app.status.is_none());
    }
}
