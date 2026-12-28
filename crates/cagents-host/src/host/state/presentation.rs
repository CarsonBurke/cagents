//! Per-attachment presentation. No observer can scroll another client's view.
use super::*;
use crate::terminal::{LastAgentHint, ViewportAnchor};
use std::convert::Infallible;

/// How long a terminal's program waits for the terminal it runs in to be here.
pub(in crate::host) const LONGEST_START: Duration = Duration::from_secs(2);

/// A terminal's directory, its conversation's name, its own title, and who
/// runs it.
type HostedTerminal = (
    TerminalId,
    PathBuf,
    Option<String>,
    Option<String>,
    TerminalHandle,
);

#[derive(Default)]
pub(super) struct Viewport {
    pub epoch: u64,
    pub anchor: Option<Arc<ViewportAnchor>>,
    pub size: Option<crate::terminal::TerminalSize>,
    pub focused: bool,
    pub source_generation: u64,
    pub revision: u64,
    /// The worker generation of the capture this viewport was last sent.
    pub acknowledged_source: u64,
    /// The newest presentation revision the subscriber acknowledged drawing.
    pub acknowledged: u64,
    /// Whether a redraw skipped this subscriber because it had not yet
    /// acknowledged the frame it was last sent. Its acknowledgement brings it
    /// the current screen.
    pub owed: bool,
    /// Whether the subscriber attached with no grid and has acknowledged
    /// nothing since. Its client may still carry the acknowledgement mark of
    /// an attachment this daemon never saw, as one to a daemon that has since
    /// restarted: see [`HostState::adopt_acknowledgement_floor`].
    pub fresh: bool,
}
impl Viewport {
    /// The anchor of a view scrolled above the bottom. A view that scrolled
    /// back down to the bottom follows output, as if it had never scrolled.
    pub(super) fn scrolled(&self) -> Option<&Arc<ViewportAnchor>> {
        self.anchor.as_ref().filter(|anchor| !anchor.follows())
    }

    /// Numbers a new presentation of `source`, always above the last one.
    pub(super) fn advance(&mut self, source: u64) {
        self.source_generation = source;
        self.revision = source.max(self.revision.saturating_add(1));
    }

    fn observe(&mut self, source: u64) -> u64 {
        if source > self.source_generation || self.revision == 0 {
            self.advance(source);
        }
        self.revision
    }
}

/// Allocate across all attachments so a capture can never match a recreated
/// viewport, even if its worker and source generation have stayed the same.
fn allocate_viewport_epoch(last: &mut u64) -> u64 {
    *last = last.checked_add(1).expect("viewport epoch exhausted");
    *last
}

/// Live terminal presentation handle and retained watermark tracked inside
/// [`SharedPresentation`].
pub(in crate::host) struct PresentationWorker {
    pub(in crate::host) handle: TerminalHandle,
    pub(super) working_directory: PathBuf,
    /// Effective launch recipe mirrored from `TerminalRecord::execution_launch`
    /// so peer presenter lookups never serialize on `HostMutex<HostState>`.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(super) execution_launch: crate::model::LaunchRecipe,
    /// Original session launch recipe mirrored from `TerminalRecord::session.launch`
    /// so authority and ceiling checks never serialize on `HostMutex<HostState>`.
    pub(super) session_launch: crate::model::LaunchRecipe,
    /// Settings-derived permission ceiling captured at launch, mirrored from
    /// `TerminalRecord::launched_ceiling`.
    pub(super) launched_ceiling: Option<crate::agent_execution::permission::Ceiling>,
    /// The last resume hint this terminal's record had. It can name a
    /// conversation the worker can't see, such as one an earlier daemon saw or
    /// a person confirmed; read it through [`Self::last_agent_hint`].
    recorded_hint: Option<String>,
    /// Latest provider-reported conversation title for terminal notifications,
    /// mirrored from `TerminalRecord::conversation_title`.
    pub(in crate::host) conversation_title: Option<String>,
    /// Latest terminal display/OSC title, mirrored from
    /// `TerminalRecord::display_title`.
    pub(in crate::host) display_title: Option<String>,
    /// Whether this terminal is a managed agent's console, excluded from
    /// directory listings to avoid presenting the same conversation twice.
    pub(in crate::host) is_console_agent: bool,
    /// What agents typed in that console, which isn't the person's.
    typing: crate::host::agent_execution::console_operator::Typing,
    /// Whether explicit closure has fenced attention alerts for this worker.
    /// Lives on the worker record so fence storage follows record lifetime.
    pub(in crate::host) notification_closed: bool,
    /// Finite presentation revisions outlive disconnected viewports. Hidden
    /// reconnects suppress replay instead of sending their retained revision.
    pub(super) watermark: u64,
}

impl PresentationWorker {
    /// The agent observed here, or the last one, as its resume hint, in the
    /// conversation it was last seen in once it has left. Transcript lookups
    /// never serialize on `HostMutex<HostState>`. Unlike the live
    /// `TerminalRecord::session.resume_hint`, which relaunch and recovery act
    /// on, it outlives the agent: a shell the agent was typed into still shows
    /// its conversation. An agent that runs here without a hint has none, not
    /// that of the one before it. Nothing may resume an agent from it.
    fn last_agent_hint(&self) -> Option<String> {
        use crate::model::agent_recovery::recipe_from_hint;
        let names_conversation = |hint: &String| recipe_from_hint(hint).is_some();
        let seen = match self.handle.last_agent_hint() {
            LastAgentHint::Seen(hint) => Some(hint),
            LastAgentHint::Unseen => None,
            LastAgentHint::Unidentified => return None,
        };
        if seen.as_ref().is_some_and(names_conversation) {
            return seen;
        }
        self.recorded_hint
            .clone()
            .filter(|recorded| seen.is_none() || names_conversation(recorded))
            .or(seen)
    }
}

/// The last agent observed in a hosted terminal.
pub(in crate::host) struct LastAgent {
    pub(in crate::host) id: TerminalId,
    pub(in crate::host) hint: String,
    pub(in crate::host) title: Option<String>,
    pub(in crate::host) directory: PathBuf,
    pub(in crate::host) handle: TerminalHandle,
}

#[derive(Default)]
pub(super) struct PresentationState {
    pub(super) subscriptions: Subscriptions,
    pub(super) last_viewport_epoch: u64,
    pub(super) workers: BTreeMap<TerminalId, PresentationWorker>,
    /// Active non-failed terminal retirements mirrored from
    /// `HostState::terminal_retirements` so retention-availability checks never
    /// serialize on `HostMutex<HostState>`.
    pub(super) retiring: BTreeMap<TerminalId, TerminalHandle>,
    /// Terminals whose program is being started and may run already, without
    /// a worker here yet. Each receiver disconnects once that is over.
    starting: BTreeMap<TerminalId, crossbeam_channel::Receiver<Infallible>>,
}

/// Marks a terminal as starting until it is dropped, which is due once its
/// worker is here or the start has failed.
pub(in crate::host) struct Starting {
    presentation: SharedPresentation,
    id: TerminalId,
    wait: crossbeam_channel::Receiver<Infallible>,
    _over: crossbeam_channel::Sender<Infallible>,
}

impl Drop for Starting {
    fn drop(&mut self) {
        // The ID of a start that failed is free before this, and another may
        // have taken it.
        let starting = &mut self.presentation.lock().starting;
        if starting
            .get(&self.id)
            .is_some_and(|wait| wait.same_channel(&self.wait))
        {
            starting.remove(&self.id);
        }
    }
}

/// Leaf-locked terminal subscription, viewport, visibility, and worker-handle
/// state shared between [`HostLock`] and [`HostState`].
///
/// Interactive terminal input, resize, scroll, focus, visibility changes,
/// snapshots, redraw broadcasts, redraw acknowledgements, and hidden-output
/// notifications run on this lock without serializing on `HostMutex<HostState>`.
///
/// # Lock order
///
/// `HostMutex<HostState>` -> `SharedPresentation` -> `SharedWatchers`. Never
/// acquire `HostMutex<HostState>` while holding this lock.
#[derive(Clone)]
pub(in crate::host) struct SharedPresentation {
    proof: Arc<HostSessionProof>,
    watchers: watchers::SharedWatchers,
    inner: Arc<crate::host::lock::LeafMutex<PresentationState>>,
}

impl SharedPresentation {
    pub(in crate::host) fn new(
        proof: Arc<HostSessionProof>,
        watchers: watchers::SharedWatchers,
        leaf_watch: Arc<crate::host::lock::LeafWatchSet>,
    ) -> Self {
        Self {
            proof,
            watchers,
            inner: Arc::new(crate::host::lock::LeafMutex::watched(
                "terminal_presentation",
                crate::host::lock::rank::PRESENTATION,
                leaf_watch,
                PresentationState::default(),
            )),
        }
    }

    #[track_caller]
    pub(super) fn lock(&self) -> crate::host::lock::LeafGuard<'_, PresentationState> {
        self.inner.lock()
    }

    pub(super) fn proof(&self) -> &Arc<HostSessionProof> {
        &self.proof
    }

    pub(super) fn watchers(&self) -> &watchers::SharedWatchers {
        &self.watchers
    }

    pub(super) fn register_worker_from_record(&self, id: TerminalId, record: &TerminalRecord) {
        self.lock().workers.insert(
            id,
            PresentationWorker {
                handle: record.handle.clone(),
                working_directory: record.current_directory().to_path_buf(),
                execution_launch: record.execution_launch().clone(),
                session_launch: record.session.launch.clone(),
                launched_ceiling: record.launched_ceiling.clone(),
                recorded_hint: record.session.resume_hint.clone(),
                conversation_title: record.conversation_title().map(str::to_owned),
                display_title: record.display_title.clone(),
                is_console_agent: crate::agent_execution::console_agent(&record.session.launch)
                    .is_some(),
                typing: crate::host::agent_execution::console_operator::Typing::starting(
                    record.handle.was_adopted(),
                ),
                notification_closed: false,
                watermark: 0,
            },
        );
    }

    /// Marks `id` as starting. Call it before its program can run.
    pub(in crate::host) fn starting(&self, id: TerminalId) -> Starting {
        let (over, wait) = crossbeam_channel::bounded(0);
        self.lock().starting.insert(id, wait.clone());
        Starting {
            presentation: self.clone(),
            id,
            wait,
            _over: over,
        }
    }

    /// Looks with `find` for a terminal here. One that is starting can ask for
    /// something before its worker is here, so this waits for the starting
    /// ones `may_be` names and looks again. Call it without holding anything a
    /// start could want.
    pub(in crate::host) fn find_started<T>(
        &self,
        may_be: impl Fn(TerminalId) -> bool,
        find: impl Fn() -> Option<T>,
    ) -> Option<T> {
        find().or_else(|| {
            let starting: Vec<_> = self
                .lock()
                .starting
                .iter()
                .filter(|(id, _)| may_be(**id))
                .map(|(_, over)| over.clone())
                .collect();
            let deadline = Instant::now() + LONGEST_START;
            for over in starting {
                let _ = over.recv_deadline(deadline);
            }
            // Also when none was starting: it may just have finished.
            find()
        })
    }

    /// Whether the terminal `id` is an agent's console.
    pub(in crate::host) fn is_console(&self, id: TerminalId) -> bool {
        self.lock()
            .workers
            .get(&id)
            .is_some_and(|worker| worker.is_console_agent)
    }

    /// Runs `with` on the agent's console `id`, if it is one, and what agents
    /// typed there.
    pub(in crate::host) fn with_console<R>(
        &self,
        id: TerminalId,
        with: impl FnOnce(
            &TerminalHandle,
            &mut crate::host::agent_execution::console_operator::Typing,
        ) -> R,
    ) -> Option<R> {
        self.lock()
            .workers
            .get_mut(&id)
            .filter(|worker| worker.is_console_agent)
            .map(|worker| with(&worker.handle, &mut worker.typing))
    }

    /// Mirrors the terminal's changed resume hint. `None` says that no agent
    /// runs there now, which leaves the last one's conversation readable.
    pub(in crate::host) fn set_resume_hint(
        &self,
        id: TerminalId,
        expected: &TerminalHandle,
        hint: Option<String>,
    ) {
        let Some(hint) = hint else { return };
        let mut inner = self.lock();
        if let Some(worker) = inner
            .workers
            .get_mut(&id)
            .filter(|worker| worker.handle.same_worker(expected))
        {
            worker.recorded_hint = Some(hint);
        }
    }

    /// Finds the live terminal whose authenticated holder and root process
    /// match a peer's kernel ancestry without acquiring `HostMutex<HostState>`.
    #[cfg(target_os = "linux")]
    pub(in crate::host) fn find_live_by_holder(
        &self,
        holder: &crate::daemon::holder_registry::Process,
        root: &crate::daemon::holder_registry::Process,
    ) -> Option<(TerminalId, crate::model::LaunchRecipe)> {
        let inner = self.lock();
        inner.workers.iter().find_map(|(id, worker)| {
            let identity = worker.handle.holder_identity()?;
            (!worker.handle.is_completed() && identity.root == *root && identity.holder == *holder)
                .then(|| (*id, worker.execution_launch.clone()))
        })
    }

    /// Captures a hosted terminal's handle and the hint of the last agent seen
    /// in it for transcript lookups without acquiring `HostMutex<HostState>`.
    pub(in crate::host) fn transcript_source(
        &self,
        id: TerminalId,
    ) -> Option<(TerminalHandle, Option<String>)> {
        let inner = self.lock();
        let worker = inner.workers.get(&id)?;
        Some((worker.handle.clone(), worker.last_agent_hint()))
    }

    /// Returns the worker handle of a non-completed terminal without acquiring
    /// `HostMutex<HostState>`.
    pub(in crate::host) fn live_worker_handle(&self, id: TerminalId) -> Option<TerminalHandle> {
        self.lock()
            .workers
            .get(&id)
            .filter(|worker| !worker.handle.is_completed())
            .map(|worker| worker.handle.clone())
    }

    /// Whether `source` matches a live terminal hosted by this daemon,
    /// checked without acquiring `HostMutex<HostState>`.
    pub(in crate::host) fn has_live_terminal_source(
        &self,
        source: &crate::model::TerminalSession,
    ) -> bool {
        if source.continuity.live_proof().as_ref() != Some(self.proof.as_ref()) {
            return false;
        }
        self.lock().workers.get(&source.id).is_some_and(|worker| {
            !worker.handle.is_completed() && worker.session_launch == source.launch
        })
    }

    /// Returns the launch-captured permission ceiling for `source` when it
    /// matches a terminal hosted by this daemon, without acquiring
    /// `HostMutex<HostState>`.
    pub(in crate::host) fn launched_ceiling_for(
        &self,
        source: &crate::model::TerminalSession,
    ) -> Option<crate::agent_execution::permission::Ceiling> {
        if source.continuity.live_proof().as_ref() != Some(self.proof.as_ref()) {
            return None;
        }
        self.lock()
            .workers
            .get(&source.id)
            .filter(|worker| worker.session_launch == source.launch)
            .and_then(|worker| worker.launched_ceiling.clone())
    }

    /// Captures the hint of the last agent seen in each hosted terminal
    /// without acquiring `HostMutex<HostState>`.
    pub(in crate::host) fn last_agent_hints(&self) -> Vec<(TerminalId, String)> {
        let inner = self.lock();
        inner
            .workers
            .iter()
            .filter_map(|(&id, worker)| Some((id, worker.last_agent_hint()?)))
            .collect()
    }

    /// Captures the non-console terminals an agent was seen in, whether or not
    /// it still runs (excluding terminals paired with chats in
    /// `exclude_chats`), without acquiring `HostMutex<HostState>`.
    pub(in crate::host) fn terminals_with_last_agent(
        &self,
        exclude_chats: &std::collections::HashSet<TerminalId>,
    ) -> Vec<LastAgent> {
        self.lock()
            .workers
            .iter()
            .filter(|(id, worker)| !exclude_chats.contains(id) && !worker.is_console_agent)
            .filter_map(|(&id, worker)| {
                Some(LastAgent {
                    id,
                    hint: worker.last_agent_hint()?,
                    title: worker.conversation_title.clone(),
                    directory: worker.working_directory.clone(),
                    handle: worker.handle.clone(),
                })
            })
            .collect()
    }

    pub(in crate::host) fn set_display_title(
        &self,
        id: TerminalId,
        expected: &TerminalHandle,
        title: Option<String>,
    ) {
        let mut inner = self.lock();
        if let Some(worker) = inner
            .workers
            .get_mut(&id)
            .filter(|worker| worker.handle.same_worker(expected))
        {
            worker.display_title = title;
        }
    }

    pub(in crate::host) fn set_working_directory(
        &self,
        id: TerminalId,
        expected: &TerminalHandle,
        path: PathBuf,
    ) {
        let mut inner = self.lock();
        if let Some(worker) = inner
            .workers
            .get_mut(&id)
            .filter(|worker| worker.handle.same_worker(expected))
        {
            worker.working_directory = path;
        }
    }

    /// Captures non-console terminal metadata for the session directory without
    /// acquiring `HostMutex<HostState>`, suppressing any terminal paired with a
    /// chat in `exclude_chats`.
    pub(in crate::host) fn hosted_terminals(
        &self,
        exclude_chats: &std::collections::HashSet<TerminalId>,
    ) -> Vec<HostedTerminal> {
        self.terminals_where(|id, worker| !exclude_chats.contains(id) && !worker.is_console_agent)
    }

    /// Captures the metadata of every terminal, also of one that shows a chat
    /// or is an agent's console, which the directory leaves out.
    pub(in crate::host) fn every_terminal(&self) -> Vec<HostedTerminal> {
        self.terminals_where(|_, _| true)
    }

    fn terminals_where(
        &self,
        wanted: impl Fn(&TerminalId, &PresentationWorker) -> bool,
    ) -> Vec<HostedTerminal> {
        self.lock()
            .workers
            .iter()
            .filter(|(id, worker)| wanted(id, worker))
            .map(|(&id, worker)| {
                (
                    id,
                    worker.working_directory.clone(),
                    worker.conversation_title.clone(),
                    worker.display_title.clone(),
                    worker.handle.clone(),
                )
            })
            .collect()
    }

    /// Captures one terminal's metadata for a point directory lookup without
    /// acquiring `HostMutex<HostState>`.
    pub(in crate::host) fn hosted_terminal(
        &self,
        id: TerminalId,
    ) -> Option<(PathBuf, Option<String>, Option<String>, TerminalHandle)> {
        let inner = self.lock();
        let worker = inner.workers.get(&id)?;
        Some((
            worker.working_directory.clone(),
            worker.conversation_title.clone(),
            worker.display_title.clone(),
            worker.handle.clone(),
        ))
    }

    pub(in crate::host) fn terminal_ids(&self) -> Vec<TerminalId> {
        self.lock().workers.keys().copied().collect()
    }

    pub(in crate::host) fn has_same_worker(
        &self,
        id: TerminalId,
        expected: &TerminalHandle,
    ) -> bool {
        self.lock()
            .workers
            .get(&id)
            .is_some_and(|worker| worker.handle.same_worker(expected))
    }

    pub(super) fn set_conversation_title(
        &self,
        id: TerminalId,
        expected: &TerminalHandle,
        title: Option<String>,
    ) {
        let mut inner = self.lock();
        if let Some(worker) = inner
            .workers
            .get_mut(&id)
            .filter(|worker| worker.handle.same_worker(expected))
        {
            worker.conversation_title = title;
        }
    }

    /// Fences attention alerts for `id` when `expected` matches the installed
    /// worker (or no live worker is installed). Returns `false` when a
    /// different replacement worker owns `id` so the caller leaves its alerts
    /// alone.
    pub(super) fn close_terminal_attention_fence(
        &self,
        id: TerminalId,
        expected: Option<&TerminalHandle>,
    ) -> bool {
        let mut inner = self.lock();
        match inner.workers.get_mut(&id) {
            Some(worker) if expected.is_some_and(|handle| worker.handle.same_worker(handle)) => {
                worker.notification_closed = true;
                true
            }
            Some(_) => false,
            None => true,
        }
    }

    #[cfg(test)]
    pub(in crate::host) fn is_notification_closed(&self, id: TerminalId) -> bool {
        self.lock()
            .workers
            .get(&id)
            .is_some_and(|worker| worker.notification_closed)
    }

    /// Mirrors whether `id` has an active non-failed retirement reservation for
    /// `handle` so retention checks run on this leaf lock.
    pub(super) fn set_retiring(&self, id: TerminalId, handle: Option<TerminalHandle>) {
        let mut inner = self.lock();
        match handle {
            Some(handle) => {
                inner.retiring.insert(id, handle);
            }
            None => {
                inner.retiring.remove(&id);
            }
        }
    }

    pub(in crate::host) fn ensure_retention_available(
        &self,
        ids: &[TerminalId],
    ) -> Result<(), ProtocolError> {
        if ids.is_empty() {
            return Ok(());
        }
        let inner = self.lock();
        if inner.retiring.is_empty() {
            return Ok(());
        }
        Self::check_retiring_locked(&inner, ids)
    }

    pub(in crate::host) fn ensure_view_retention_available(
        &self,
        edit: &ModelEdit,
    ) -> Result<(), ProtocolError> {
        let inner = self.lock();
        if inner.retiring.is_empty() {
            return Ok(());
        }
        let panes: &[crate::workspace_model::views::Pane] = match edit {
            ModelEdit::SeedView { panes, .. } => panes,
            ModelEdit::ChangeView {
                change:
                    crate::workspace_model::views::Change::Insert { pane, .. }
                    | crate::workspace_model::views::Change::InsertIfEmpty { pane }
                    | crate::workspace_model::views::Change::Update { pane, .. },
                ..
            } => std::slice::from_ref(pane),
            _ => &[],
        };
        for pane in panes {
            match &pane.kind {
                crate::model::CardKind::Terminal(session) => {
                    Self::check_retiring_locked(&inner, &[session.id])?;
                }
                crate::model::CardKind::Chat(session) => {
                    Self::check_retiring_locked(&inner, &[session.id])?;
                    if let Some(terminal) = &session.terminal {
                        Self::check_retiring_locked(&inner, &[terminal.id])?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn check_retiring_locked(
        inner: &PresentationState,
        ids: &[TerminalId],
    ) -> Result<(), ProtocolError> {
        for id in ids {
            if inner.retiring.get(id).is_some_and(|handle| {
                inner
                    .workers
                    .get(id)
                    .is_some_and(|worker| worker.handle.same_worker(handle))
            }) {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::TerminalUnavailable,
                    format!("Terminal {id} is completing retirement; retry when cleanup settles"),
                    true,
                ));
            }
        }
        Ok(())
    }

    /// Runs `visit` under the presentation lock across all live workers so
    /// background activity polling and notification reconciliation observe
    /// worker membership and closure fences without acquiring
    /// `HostMutex<HostState>`.
    pub(in crate::host) fn with_workers<R>(
        &self,
        visit: impl FnOnce(&BTreeMap<TerminalId, PresentationWorker>) -> R,
    ) -> R {
        let inner = self.lock();
        visit(&inner.workers)
    }

    pub(in crate::host) fn working_directory(&self, id: TerminalId) -> Option<PathBuf> {
        self.lock()
            .workers
            .get(&id)
            .map(|worker| worker.working_directory.clone())
    }

    pub(super) fn remove_worker(&self, id: TerminalId) {
        self.lock().workers.remove(&id);
    }

    pub(in crate::host) fn worker_handle(&self, id: TerminalId) -> Option<TerminalHandle> {
        self.lock().workers.get(&id).map(|w| w.handle.clone())
    }

    pub(super) fn retire_worker(&self, id: TerminalId) {
        let mut inner = self.lock();
        inner.workers.remove(&id);
        let clients: Vec<_> = inner
            .subscriptions
            .by_terminal
            .get(&id)
            .map(|clients| clients.keys().copied().collect())
            .unwrap_or_default();
        for client in clients {
            inner.subscriptions.detach(client, id);
        }
    }

    pub(super) fn clear_subscriptions(&self) {
        self.lock().subscriptions = Subscriptions::default();
    }

    pub(super) fn attach_on_spawn(
        &self,
        client_id: ClientId,
        terminal_id: TerminalId,
        visibility: TerminalVisibility,
    ) {
        self.lock()
            .subscriptions
            .attach(client_id, terminal_id, visibility);
    }

    pub(super) fn attach_published(
        &self,
        client_id: ClientId,
        terminal_id: TerminalId,
        handle: &TerminalHandle,
        visibility: TerminalVisibility,
    ) {
        let mut inner = self.lock();
        let old_visibility = inner.subscriptions.visibility(terminal_id);
        inner
            .subscriptions
            .attach(client_id, terminal_id, visibility);
        let new_visibility = inner.subscriptions.visibility(terminal_id);
        if old_visibility != new_visibility {
            handle.set_host_visibility(new_visibility);
        }
        inner.rearm_output(client_id, terminal_id);
    }

    pub(super) fn attach_existing(
        &self,
        client_id: ClientId,
        terminal_id: TerminalId,
        handle: &TerminalHandle,
    ) {
        let mut inner = self.lock();
        if inner.subscriptions.attached(client_id, terminal_id) {
            return;
        }
        let old_visibility = inner.subscriptions.visibility(terminal_id);
        inner
            .subscriptions
            .attach(client_id, terminal_id, TerminalVisibility::Hidden);
        let new_visibility = inner.subscriptions.visibility(terminal_id);
        if old_visibility != new_visibility {
            handle.set_host_visibility(new_visibility);
        }
        inner.rearm_output(client_id, terminal_id);
    }

    pub(super) fn disconnect_client(&self, client_id: ClientId) -> Vec<TerminalHandle> {
        self.lock().disconnect_client(client_id)
    }

    pub(in crate::host) fn detach(
        &self,
        client_id: ClientId,
        terminal_id: TerminalId,
    ) -> Result<(), ProtocolError> {
        self.lock().detach(client_id, terminal_id)
    }

    pub(in crate::host) fn set_visibility(
        &self,
        client_id: ClientId,
        terminal_id: TerminalId,
        requested: TerminalVisibility,
    ) -> Result<(), ProtocolError> {
        self.lock().set_visibility(
            &self.proof,
            &self.watchers,
            client_id,
            terminal_id,
            requested,
        )
    }

    pub(in crate::host) fn acknowledge_output(
        &self,
        client_id: ClientId,
        terminal_id: TerminalId,
        epoch: u64,
    ) -> Result<(), ProtocolError> {
        self.lock()
            .acknowledge_output(client_id, terminal_id, epoch)
    }

    pub(in crate::host) fn scroll_client(
        &self,
        client: ClientId,
        id: TerminalId,
        scroll: crate::terminal::ipc::TerminalScroll,
    ) -> Result<(), ProtocolError> {
        self.lock()
            .scroll_client(&self.proof, &self.watchers, client, id, scroll)
    }

    /// Brings `client`'s view back to the bottom, where its paste went.
    pub(in crate::host) fn return_to_bottom(&self, client: ClientId, id: TerminalId) {
        self.lock()
            .return_to_bottom(&self.proof, &self.watchers, client, id);
    }

    pub(in crate::host) fn resize_client(
        &self,
        client: ClientId,
        id: TerminalId,
        size: crate::terminal::TerminalSize,
    ) -> Result<(), ProtocolError> {
        self.lock()
            .resize_client(&self.proof, &self.watchers, client, id, size)
    }

    pub(in crate::host) fn focus_client(
        &self,
        client: ClientId,
        id: TerminalId,
        focused: bool,
    ) -> Result<(), ProtocolError> {
        self.lock().focus_client(client, id, focused)
    }

    pub(in crate::host) fn surface_handle(
        &self,
        client_id: ClientId,
        terminal_id: TerminalId,
    ) -> Result<TerminalHandle, ProtocolError> {
        self.lock().surface_handle(client_id, terminal_id)
    }

    pub(in crate::host) fn history_handle(
        &self,
        client_id: ClientId,
        terminal_id: TerminalId,
    ) -> Result<TerminalHandle, ProtocolError> {
        self.lock().history_handle(client_id, terminal_id)
    }

    #[cfg(test)]
    pub(in crate::host) fn redraw_ack_handle(
        &self,
        client_id: ClientId,
        terminal_id: TerminalId,
        generation: u64,
    ) -> Result<TerminalHandle, ProtocolError> {
        self.lock()
            .redraw_ack_handle(client_id, terminal_id, generation)
    }

    pub(in crate::host) fn acknowledge_redraw(
        &self,
        client: ClientId,
        id: TerminalId,
        generation: u64,
    ) -> Result<RedrawAcknowledgement, ProtocolError> {
        self.lock().acknowledge_redraw(client, id, generation)
    }

    #[cfg(test)]
    pub(in crate::host) fn presentation_revision(&self, client: ClientId, id: TerminalId) -> u64 {
        self.lock().presentation_revision(client, id)
    }

    pub(in crate::host) fn resume_presentation(
        &self,
        client: ClientId,
        id: TerminalId,
        after: u64,
    ) {
        self.lock().resume_presentation(client, id, after);
    }

    pub(super) fn attached(&self, client_id: ClientId, terminal_id: TerminalId) -> bool {
        self.lock().subscriptions.attached(client_id, terminal_id)
    }

    pub(super) fn has_subscribers(&self, terminal_id: TerminalId) -> bool {
        self.lock()
            .subscriptions
            .by_terminal
            .contains_key(&terminal_id)
    }

    pub(super) fn clients(&self, terminal_id: TerminalId) -> Vec<ClientId> {
        self.lock().subscriptions.clients(terminal_id)
    }

    pub(in crate::host) fn attached_terminal_exists(
        &self,
        client: ClientId,
        id: TerminalId,
    ) -> bool {
        self.lock().attached_worker(client, id).is_ok()
    }
}

impl PresentationState {
    fn attached_worker(
        &self,
        client_id: ClientId,
        terminal_id: TerminalId,
    ) -> Result<&PresentationWorker, ProtocolError> {
        if !self.subscriptions.attached(client_id, terminal_id) {
            return Err(ProtocolError::new(
                ProtocolErrorCode::PermissionDenied,
                format!("client is not attached to terminal {terminal_id}"),
                false,
            ));
        }
        self.workers
            .get(&terminal_id)
            .ok_or_else(|| not_found(terminal_id))
    }

    pub(super) fn surface_handle(
        &self,
        client_id: ClientId,
        terminal_id: TerminalId,
    ) -> Result<TerminalHandle, ProtocolError> {
        let worker = self.attached_worker(client_id, terminal_id)?;
        if worker.handle.is_completed() {
            return Err(ProtocolError::terminal_output_completed());
        }
        Ok(worker.handle.clone())
    }

    pub(super) fn history_handle(
        &self,
        client_id: ClientId,
        terminal_id: TerminalId,
    ) -> Result<TerminalHandle, ProtocolError> {
        Ok(self.attached_worker(client_id, terminal_id)?.handle.clone())
    }

    pub(super) fn redraw_ack_handle(
        &self,
        client_id: ClientId,
        terminal_id: TerminalId,
        generation: u64,
    ) -> Result<TerminalHandle, ProtocolError> {
        let worker = self.attached_worker(client_id, terminal_id)?;
        if generation
            > self
                .subscriptions
                .viewports
                .get(&(client_id, terminal_id))
                .map_or(worker.handle.generation(), |view| view.revision)
        {
            return Err(ProtocolError::new(
                ProtocolErrorCode::InvalidRequest,
                "cannot acknowledge a terminal generation that was not published",
                false,
            ));
        }
        Ok(worker.handle.clone())
    }

    fn viewport_mut(&mut self, client: ClientId, id: TerminalId) -> &mut Viewport {
        self.subscriptions
            .viewports
            .entry((client, id))
            .or_insert_with(|| Viewport {
                epoch: allocate_viewport_epoch(&mut self.last_viewport_epoch),
                ..Viewport::default()
            })
    }

    fn viewport_changed(&mut self, client: ClientId, id: TerminalId, source: u64) {
        let view = self
            .subscriptions
            .viewports
            .get_mut(&(client, id))
            .expect("existing viewport");
        view.epoch = allocate_viewport_epoch(&mut self.last_viewport_epoch);
        view.advance(source);
    }

    pub(super) fn presentation_revision(&mut self, client: ClientId, id: TerminalId) -> u64 {
        let source = self
            .workers
            .get(&id)
            .map_or(0, |worker| worker.handle.generation());
        self.presentation_observed(client, id, source)
    }

    pub(super) fn presentation_observed(
        &mut self,
        client: ClientId,
        id: TerminalId,
        source: u64,
    ) -> u64 {
        self.viewport_mut(client, id).observe(source)
    }

    pub(super) fn resume_presentation(&mut self, client: ClientId, id: TerminalId, after: u64) {
        let fresh = after == 0 || after == crate::terminal_ipc::SUPPRESS_GRID_REPLAY;
        let after = if fresh {
            let retained = self.workers.get(&id).map_or(0, |worker| worker.watermark);
            self.subscriptions
                .viewports
                .iter()
                .filter(|((_, terminal), _)| *terminal == id)
                .map(|(_, view)| view.revision)
                .fold(retained, u64::max)
        } else {
            after
        };
        let view = self.viewport_mut(client, id);
        view.revision = view.revision.max(after.saturating_add(1));
        view.fresh = fresh;
    }

    fn retain_presentation_watermark(&mut self, client: ClientId, id: TerminalId) {
        if let Some(view) = self.subscriptions.viewports.get(&(client, id))
            && let Some(worker) = self.workers.get_mut(&id)
        {
            worker.watermark = worker.watermark.max(view.revision);
        }
    }

    fn disconnect_client(&mut self, client_id: ClientId) -> Vec<TerminalHandle> {
        let terminals = self
            .subscriptions
            .by_client
            .get(&client_id)
            .map(|terminals| {
                terminals
                    .keys()
                    .map(|&terminal_id| {
                        (
                            terminal_id,
                            self.subscriptions.visibility(terminal_id),
                            self.subscriptions
                                .drives_presentation(client_id, terminal_id),
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let handles = terminals
            .iter()
            .filter_map(|(terminal_id, _, _)| {
                self.workers
                    .get(terminal_id)
                    .map(|worker| worker.handle.clone())
            })
            .collect::<Vec<_>>();
        for (terminal_id, _, _) in &terminals {
            self.retain_presentation_watermark(client_id, *terminal_id);
        }
        self.subscriptions.disconnect(client_id);
        for (terminal_id, old_visibility, drove_presentation) in terminals {
            if drove_presentation {
                self.refresh_presentation_owner(terminal_id);
            }
            let new_visibility = self.subscriptions.visibility(terminal_id);
            if old_visibility != new_visibility
                && let Some(worker) = self.workers.get(&terminal_id)
            {
                worker.handle.set_host_visibility(new_visibility);
            }
            self.disarm_output_if_observed(terminal_id);
        }
        handles
    }

    fn detach(
        &mut self,
        client_id: ClientId,
        terminal_id: TerminalId,
    ) -> Result<(), ProtocolError> {
        if !self.workers.contains_key(&terminal_id) {
            return Err(not_found(terminal_id));
        }
        if !self.subscriptions.attached(client_id, terminal_id) {
            return Ok(());
        }
        self.retain_presentation_watermark(client_id, terminal_id);
        let drove_presentation = self
            .subscriptions
            .drives_presentation(client_id, terminal_id);
        let old_visibility = self.subscriptions.visibility(terminal_id);
        self.subscriptions.detach(client_id, terminal_id);
        let new_visibility = self.subscriptions.visibility(terminal_id);
        if old_visibility != new_visibility {
            self.workers[&terminal_id]
                .handle
                .set_host_visibility(new_visibility);
        }
        if drove_presentation {
            self.refresh_presentation_owner(terminal_id);
        }
        self.disarm_output_if_observed(terminal_id);
        Ok(())
    }

    fn set_visibility(
        &mut self,
        proof: &Arc<HostSessionProof>,
        watchers: &watchers::SharedWatchers,
        client_id: ClientId,
        terminal_id: TerminalId,
        requested: TerminalVisibility,
    ) -> Result<(), ProtocolError> {
        let handle = self
            .workers
            .get(&terminal_id)
            .ok_or_else(|| not_found(terminal_id))?
            .handle
            .clone();
        let Some(old_requested) = self
            .subscriptions
            .by_client
            .get(&client_id)
            .and_then(|terminals| terminals.get(&terminal_id))
            .copied()
        else {
            return Err(ProtocolError::new(
                ProtocolErrorCode::PermissionDenied,
                format!("client is not attached to terminal {terminal_id}"),
                false,
            ));
        };
        let drove_presentation = self
            .subscriptions
            .drives_presentation(client_id, terminal_id);
        let old_visibility = self.subscriptions.visibility(terminal_id);
        self.subscriptions
            .set_visibility(client_id, terminal_id, requested);
        let new_visibility = self.subscriptions.visibility(terminal_id);
        if old_visibility != new_visibility {
            handle.set_host_visibility(new_visibility);
        }
        if drove_presentation
            || self
                .subscriptions
                .drives_presentation(client_id, terminal_id)
        {
            self.refresh_presentation_owner(terminal_id);
        }
        if requested == TerminalVisibility::Visible {
            let generation = self.presentation_revision(client_id, terminal_id);
            if let Some(delivery) = watchers.delivery(client_id) {
                let _ = delivery.push(Outbound::broadcast(
                    proof,
                    ServerMessage::Redraw {
                        terminal_id,
                        generation,
                    },
                ));
            }
        }
        if (old_requested == TerminalVisibility::Visible)
            != (requested == TerminalVisibility::Visible)
        {
            self.rearm_output(client_id, terminal_id);
        }
        Ok(())
    }

    pub(super) fn rearm_output(&mut self, client_id: ClientId, terminal_id: TerminalId) {
        let Some(observation) = self.subscriptions.output.get_mut(&(client_id, terminal_id)) else {
            return;
        };
        observation.notified = false;
        if self
            .subscriptions
            .by_client
            .get(&client_id)
            .and_then(|terminals| terminals.get(&terminal_id))
            .is_some_and(|visibility| *visibility != TerminalVisibility::Visible)
            && let Some(worker) = self.workers.get(&terminal_id)
        {
            observation.after_sequence = worker.handle.observe_next_output();
        }
        self.disarm_output_if_observed(terminal_id);
    }

    fn disarm_output_if_observed(&self, terminal_id: TerminalId) {
        let needs_output = self
            .subscriptions
            .by_terminal
            .get(&terminal_id)
            .is_some_and(|clients| {
                clients.iter().any(|(client, visibility)| {
                    *visibility != TerminalVisibility::Visible
                        && self
                            .subscriptions
                            .output
                            .get(&(*client, terminal_id))
                            .is_some_and(|observation| !observation.notified)
                })
            });
        if !needs_output && let Some(worker) = self.workers.get(&terminal_id) {
            worker.handle.stop_observing_output();
        }
    }

    fn acknowledge_output(
        &mut self,
        client_id: ClientId,
        terminal_id: TerminalId,
        epoch: u64,
    ) -> Result<(), ProtocolError> {
        self.attached_worker(client_id, terminal_id)?;
        let observation = self
            .subscriptions
            .output
            .get_mut(&(client_id, terminal_id))
            .expect("attached terminal observation");
        if epoch > observation.epoch {
            observation.epoch = epoch;
            self.rearm_output(client_id, terminal_id);
        }
        Ok(())
    }

    fn scroll_client(
        &mut self,
        proof: &Arc<HostSessionProof>,
        watchers: &watchers::SharedWatchers,
        client: ClientId,
        id: TerminalId,
        scroll: crate::terminal::ipc::TerminalScroll,
    ) -> Result<(), ProtocolError> {
        let handle = self.attached_worker(client, id)?.handle.clone();
        let view = self.viewport_mut(client, id);
        let (anchor, generation) = handle.scroll_viewport_anchor(
            view.scrolled().map(Arc::as_ref),
            scroll,
            view.size.map(|size| size.rows),
        );
        view.anchor = anchor.map(Arc::new);
        self.viewport_changed(client, id, generation);
        self.notify_viewport(proof, watchers, client, id);
        Ok(())
    }

    fn return_to_bottom(
        &mut self,
        proof: &Arc<HostSessionProof>,
        watchers: &watchers::SharedWatchers,
        client: ClientId,
        id: TerminalId,
    ) {
        if self
            .subscriptions
            .viewports
            .get(&(client, id))
            .is_some_and(|view| view.scrolled().is_some())
        {
            let bottom = crate::terminal::ipc::TerminalScroll::Bottom;
            // Only a terminal that ended meanwhile refuses this, and it has no
            // view left to move.
            let _ = self.scroll_client(proof, watchers, client, id, bottom);
        }
    }

    fn resize_client(
        &mut self,
        proof: &Arc<HostSessionProof>,
        watchers: &watchers::SharedWatchers,
        client: ClientId,
        id: TerminalId,
        size: crate::terminal::TerminalSize,
    ) -> Result<(), ProtocolError> {
        let source = self.attached_worker(client, id)?.handle.generation();
        let view = self.viewport_mut(client, id);
        if view.size != Some(size) {
            view.size = Some(size);
            self.viewport_changed(client, id, source);
        }
        self.refresh_presentation_owner(id);
        self.notify_viewport(proof, watchers, client, id);
        Ok(())
    }

    fn focus_client(
        &mut self,
        client: ClientId,
        id: TerminalId,
        focused: bool,
    ) -> Result<(), ProtocolError> {
        self.attached_worker(client, id)?;
        self.viewport_mut(client, id).focused = focused;
        self.refresh_presentation_owner(id);
        Ok(())
    }

    fn refresh_presentation_owner(&mut self, id: TerminalId) {
        let Some(worker) = self.workers.get(&id) else {
            return;
        };
        let handle = worker.handle.clone();
        let focused = self
            .subscriptions
            .by_terminal
            .get(&id)
            .into_iter()
            .flat_map(|clients| clients.iter())
            .filter(|(client, visibility)| {
                **visibility == TerminalVisibility::Visible
                    && self
                        .subscriptions
                        .viewports
                        .get(&(**client, id))
                        .is_some_and(|view| view.focused)
            })
            .map(|(client, _)| *client)
            .collect::<Vec<_>>();
        let previous = self.subscriptions.size_owners.get(&id).copied();
        let owner = previous
            .filter(|client| focused.contains(client))
            .or_else(|| focused.first().copied());
        let _ = handle.focus(!focused.is_empty());
        // A visible observer may only read the screen. It cannot hold the
        // fallback size owner slot until it supplies dimensions itself.
        let has_size = |client| {
            self.subscriptions
                .viewports
                .get(&(client, id))
                .is_some_and(|view| view.size.is_some())
        };
        let owner = owner
            .or_else(|| {
                previous.filter(|client| {
                    has_size(*client)
                        && self
                            .subscriptions
                            .by_client
                            .get(client)
                            .and_then(|terminals| terminals.get(&id))
                            == Some(&TerminalVisibility::Visible)
                })
            })
            .or_else(|| {
                self.subscriptions.by_terminal.get(&id).and_then(|clients| {
                    clients
                        .iter()
                        .find(|(client, visible)| {
                            **visible == TerminalVisibility::Visible && has_size(**client)
                        })
                        .map(|(client, _)| *client)
                })
            });
        if let Some(owner) = owner {
            self.subscriptions.size_owners.insert(id, owner);
            if let Some(size) = self
                .subscriptions
                .viewports
                .get(&(owner, id))
                .and_then(|view| view.size)
            {
                let _ = handle.resize(size);
            }
        } else {
            self.subscriptions.size_owners.remove(&id);
        }
    }

    pub(super) fn redraw_source(&self, client: ClientId, id: TerminalId, generation: u64) -> u64 {
        if self
            .subscriptions
            .last_sent(client, id)
            .is_some_and(|sent| sent.generation == generation)
        {
            self.subscriptions
                .viewports
                .get(&(client, id))
                .map_or(generation, |view| view.acknowledged_source)
        } else {
            0
        }
    }

    fn acknowledge_redraw(
        &mut self,
        client: ClientId,
        id: TerminalId,
        generation: u64,
    ) -> Result<RedrawAcknowledgement, ProtocolError> {
        self.attached_worker(client, id)?;
        if let Some(in_flight) = self.adopt_acknowledgement_floor(client, id, generation) {
            let handle = self.redraw_ack_handle(client, id, in_flight)?;
            let source = self.redraw_source(client, id, in_flight);
            if let Some(view) = self.subscriptions.viewports.get_mut(&(client, id)) {
                view.acknowledged = view.acknowledged.max(in_flight);
                view.owed = false;
            }
            return Ok(RedrawAcknowledgement {
                handle,
                source,
                owed: true,
            });
        }
        let handle = self.redraw_ack_handle(client, id, generation)?;
        let source = self.redraw_source(client, id, generation);
        let sent = self.subscriptions.sent.get_mut(&(client, id)).map(|sent| {
            if generation >= sent.snapshot.generation {
                sent.queued = true;
            }
            sent.snapshot.generation
        });
        let owed = self
            .subscriptions
            .viewports
            .get_mut(&(client, id))
            .is_some_and(|view| {
                view.acknowledged = view.acknowledged.max(generation);
                sent.is_none_or(|sent| sent <= view.acknowledged) && std::mem::take(&mut view.owed)
            });
        Ok(RedrawAcknowledgement {
            handle,
            source,
            owed,
        })
    }

    fn adopt_acknowledgement_floor(
        &mut self,
        client: ClientId,
        id: TerminalId,
        generation: u64,
    ) -> Option<u64> {
        let Subscriptions {
            viewports, sent, ..
        } = &mut self.subscriptions;
        let view = viewports.get_mut(&(client, id))?;
        if !view.fresh {
            return None;
        }
        if generation <= view.revision {
            if sent
                .get(&(client, id))
                .is_some_and(|sent| generation >= sent.snapshot.generation)
            {
                view.fresh = false;
            }
            return None;
        }
        if generation >= crate::terminal_ipc::SUPPRESS_GRID_REPLAY - 1 {
            return None;
        }
        view.revision = generation + 1;
        Some(sent.get_mut(&(client, id)).map_or(0, |sent| {
            sent.queued = false;
            sent.snapshot.generation
        }))
    }

    fn notify_viewport(
        &mut self,
        proof: &Arc<HostSessionProof>,
        watchers: &watchers::SharedWatchers,
        client: ClientId,
        id: TerminalId,
    ) {
        let generation = self.presentation_revision(client, id);
        if let Some(delivery) = watchers.delivery(client) {
            let _ = delivery.push(Outbound::broadcast(
                proof,
                ServerMessage::Redraw {
                    terminal_id: id,
                    generation,
                },
            ));
        }
    }

    pub(super) fn accept_pulled_capture(
        &mut self,
        client: ClientId,
        id: TerminalId,
        handle: &TerminalHandle,
        epoch: u64,
        source: u64,
    ) -> Result<Option<u64>, ProtocolError> {
        if !self.subscriptions.attached(client, id) {
            return Err(ProtocolError::new(
                ProtocolErrorCode::PermissionDenied,
                "client detached during capture",
                false,
            ));
        }
        if !self
            .workers
            .get(&id)
            .is_some_and(|worker| worker.handle.same_worker(handle))
        {
            return Ok(None);
        }
        let Some(view) = self.subscriptions.viewports.get_mut(&(client, id)) else {
            return Ok(None);
        };
        if view.epoch != epoch || view.source_generation > source {
            return Ok(None);
        }
        Ok(Some(view.observe(source)))
    }
}

impl HostState {
    #[cfg(test)]
    pub(in crate::host) fn presentation_revision(
        &mut self,
        client: ClientId,
        id: TerminalId,
    ) -> u64 {
        self.presentation.presentation_revision(client, id)
    }

    #[cfg(test)]
    pub(in crate::host) fn presentation_observed(
        &mut self,
        client: ClientId,
        id: TerminalId,
        source: u64,
    ) -> u64 {
        self.presentation
            .lock()
            .presentation_observed(client, id, source)
    }

    pub(in crate::host) fn resume_presentation(
        &mut self,
        client: ClientId,
        id: TerminalId,
        after: u64,
    ) {
        self.presentation.resume_presentation(client, id, after);
    }

    #[cfg(test)]
    pub(in crate::host) fn scroll_client(
        &mut self,
        client: ClientId,
        id: TerminalId,
        scroll: crate::terminal::ipc::TerminalScroll,
    ) -> Result<(), ProtocolError> {
        self.presentation.scroll_client(client, id, scroll)
    }

    #[cfg(test)]
    pub(in crate::host) fn resize_client(
        &mut self,
        client: ClientId,
        id: TerminalId,
        size: crate::terminal::TerminalSize,
    ) -> Result<(), ProtocolError> {
        self.presentation.resize_client(client, id, size)
    }

    #[cfg(test)]
    pub(in crate::host) fn focus_client(
        &mut self,
        client: ClientId,
        id: TerminalId,
        focused: bool,
    ) -> Result<(), ProtocolError> {
        self.presentation.focus_client(client, id, focused)
    }

    #[cfg(test)]
    pub(in crate::host) fn redraw_source(
        &self,
        client: ClientId,
        id: TerminalId,
        generation: u64,
    ) -> u64 {
        self.presentation
            .lock()
            .redraw_source(client, id, generation)
    }
}

/// What one `AcknowledgeRedraw` settled under the presentation lock, to act on
/// after releasing it.
pub(in crate::host) struct RedrawAcknowledgement {
    pub handle: TerminalHandle,
    /// The worker generation whose capture credit this returns, or 0.
    pub source: u64,
    /// Whether to send the subscriber the screen it was skipped for.
    pub owed: bool,
}

/// Authoritative map of hosted terminal records that keeps
/// [`SharedPresentation::workers`] registered in lockstep on every insertion
/// or removal.
pub(in crate::host) struct TerminalRecords {
    records: BTreeMap<TerminalId, TerminalRecord>,
    presentation: SharedPresentation,
}

impl TerminalRecords {
    pub(super) fn new(presentation: SharedPresentation) -> Self {
        Self {
            records: BTreeMap::new(),
            presentation,
        }
    }

    pub(in crate::host) fn insert(
        &mut self,
        id: TerminalId,
        record: TerminalRecord,
    ) -> Option<TerminalRecord> {
        self.presentation.register_worker_from_record(id, &record);
        self.records.insert(id, record)
    }

    pub(in crate::host) fn remove(&mut self, id: &TerminalId) -> Option<TerminalRecord> {
        self.presentation.remove_worker(*id);
        self.records.remove(id)
    }

    pub(in crate::host) fn get_mut(&mut self, id: &TerminalId) -> Option<&mut TerminalRecord> {
        self.records.get_mut(id)
    }

    pub(in crate::host) fn values_mut(
        &mut self,
    ) -> std::collections::btree_map::ValuesMut<'_, TerminalId, TerminalRecord> {
        self.records.values_mut()
    }
}

impl std::ops::Deref for TerminalRecords {
    type Target = BTreeMap<TerminalId, TerminalRecord>;

    fn deref(&self) -> &Self::Target {
        &self.records
    }
}

impl<'a> IntoIterator for &'a TerminalRecords {
    type Item = (&'a TerminalId, &'a TerminalRecord);
    type IntoIter = std::collections::btree_map::Iter<'a, TerminalId, TerminalRecord>;

    fn into_iter(self) -> Self::IntoIter {
        self.records.iter()
    }
}

impl<'a> IntoIterator for &'a mut TerminalRecords {
    type Item = (&'a TerminalId, &'a mut TerminalRecord);
    type IntoIter = std::collections::btree_map::IterMut<'a, TerminalId, TerminalRecord>;

    fn into_iter(self) -> Self::IntoIter {
        self.records.iter_mut()
    }
}

/// Validates a capture taken outside the lock, once the lock is held again.
/// `Ok(None)` asks the caller to capture again. Check worker and viewport
/// identity before updating the viewport's presentation state.
#[cfg(test)]
pub(super) fn accept_pulled_capture(
    state: &mut HostState,
    client: ClientId,
    id: TerminalId,
    handle: &TerminalHandle,
    epoch: u64,
    source: u64,
) -> Result<Option<u64>, ProtocolError> {
    state
        .presentation
        .lock()
        .accept_pulled_capture(client, id, handle, epoch, source)
}

/// Worker queries wait outside the host mutex and presentation lock: a worker's
/// publication callback may itself acquire the presentation lock. This also
/// keeps unrelated sessions responsive.
pub(in crate::host) fn snapshot(
    host: &SharedHost,
    client: ClientId,
    id: TerminalId,
    after: u64,
) -> Result<Option<TerminalSnapshot>, ProtocolError> {
    let gate = Arc::clone(host.control_gate());
    for _ in 0..4 {
        let (handle, anchor, rows, epoch, shown, share_rows, requested_base) = {
            let mut inner = host.presentation().lock();
            let handle = inner.history_handle(client, id)?;
            let revision = inner.presentation_revision(client, id);
            if after >= revision && after != 0 {
                return Ok(None);
            }
            let view = &inner.subscriptions.viewports[&(client, id)];
            let mut visible = inner
                .subscriptions
                .by_terminal
                .get(&id)
                .into_iter()
                .flat_map(BTreeMap::values)
                .filter(|&&visibility| visibility == TerminalVisibility::Visible);
            let shown = visible.next().is_some();
            let share_rows = visible.next().is_some();
            (
                handle,
                view.scrolled().cloned(),
                view.size.map(|size| size.rows),
                view.epoch,
                shown,
                share_rows,
                inner
                    .subscriptions
                    .last_sent(client, id)
                    .filter(|base| base.generation == after && after != 0)
                    .cloned(),
            )
        };
        // Queue the read as terminal I/O, so no read enters a worker while an
        // exclusive request holds the gate; wait for its frame outside it.
        let captured = handle
            .viewport_snapshot_admitted(anchor, rows, shown, share_rows, || gate.terminal_io())
            .map_err(|message| {
                ProtocolError::new(ProtocolErrorCode::TerminalUnavailable, message, true)
            })?;
        let mut capture = (*captured).clone();
        // Compare cell contents outside locks. Equal rows can safely be
        // shared even if another reply has since replaced the requested base.
        if let Some(base) = &requested_base {
            capture.share_unchanged_rows(base);
        }
        let (capture, previous) = {
            let mut inner = host.presentation().lock();
            let source = capture.generation;
            let Some(revision) = inner.accept_pulled_capture(client, id, &handle, epoch, source)?
            else {
                continue;
            };
            capture.generation = revision;
            // Keep the previous grid alive until after releasing the lock,
            // including when a full reply replaces it.
            let previous = inner.subscriptions.last_sent(client, id).cloned();
            let capture = Arc::new(capture);
            inner
                .subscriptions
                .viewports
                .get_mut(&(client, id))
                .expect("attached viewport")
                .acknowledged_source = source;
            // The connection queues this reply after the lock is released.
            inner
                .subscriptions
                .record_sent(client, id, Arc::clone(&capture), false);
            (capture, previous)
        };
        let wire = match previous {
            Some(base) if base.generation == after && after != 0 => {
                TerminalSnapshot::diff(&capture, &base)
            }
            _ => TerminalSnapshot::full(&capture),
        };
        return Ok(Some(wire));
    }
    Err(ProtocolError::new(
        ProtocolErrorCode::TerminalUnavailable,
        "terminal changed during viewport capture; retry",
        true,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{BootId, HostIncarnation, HostSessionId, LaunchRecipe};

    #[derive(Default)]
    struct ReadTimings {
        capture_time: Duration,
        slowest_capture: Option<(usize, ClientId, Duration)>,
        sleep_time: Duration,
    }

    impl ReadTimings {
        fn record_capture(&mut self, round: usize, client: ClientId, elapsed: Duration) {
            self.capture_time += elapsed;
            if self
                .slowest_capture
                .is_none_or(|(_, _, slowest)| elapsed > slowest)
            {
                self.slowest_capture = Some((round, client, elapsed));
            }
        }

        fn record_sleep(&mut self, elapsed: Duration) {
            self.sleep_time += elapsed;
        }
    }

    impl std::fmt::Display for ReadTimings {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(
                f,
                "total capture time: {:?}; slowest capture: ",
                self.capture_time
            )?;
            if let Some((round, client, elapsed)) = self.slowest_capture {
                write!(f, "round {round}, client {client}, {elapsed:?}")?;
            } else {
                write!(f, "none")?;
            }
            write!(
                f,
                "; total sleep time: {:?} (requested 150ms)",
                self.sleep_time
            )?;

            let loadavg = std::fs::read_to_string("/proc/loadavg")
                .unwrap_or_else(|e| format!("unavailable: {e}"));
            let loadavg = if loadavg.starts_with("unavailable: ") {
                loadavg
            } else {
                loadavg
                    .split_whitespace()
                    .take(3)
                    .collect::<Vec<_>>()
                    .join(" ")
            };
            let cpu_pressure = std::fs::read_to_string("/proc/pressure/cpu")
                .unwrap_or_else(|e| format!("unavailable: {e}"));
            let cpu_pressure = cpu_pressure
                .lines()
                .find(|line| line.starts_with("some "))
                .unwrap_or(cpu_pressure.trim());
            write!(f, "; loadavg: {loadavg}; CPU pressure: {cpu_pressure}")
        }
    }

    #[test]
    fn read_timings_report_names_the_slowest_capture() {
        let mut timings = ReadTimings::default();
        timings.record_capture(1, 1, Duration::from_millis(4));
        timings.record_capture(2, 2, Duration::from_millis(8));
        timings.record_capture(3, 1, Duration::from_millis(2));
        timings.record_sleep(Duration::from_millis(5));
        timings.record_sleep(Duration::from_millis(7));

        let report = timings.to_string();
        assert!(report.contains("total capture time: 14ms"));
        assert!(report.contains("slowest capture: round 2, client 2, 8ms"));
        assert!(report.contains("total sleep time: 12ms (requested 150ms)"));
    }

    fn fixture() -> (SharedHost, TerminalHandle, TerminalId, tempfile::TempDir) {
        fixture_with(
            r#"i=1; while [ $i -le 100 ]; do printf 'ROW-%03d\n' "$i"; i=$((i+1)); done; exec sleep 600"#,
        )
    }
    fn fixture_with(script: &str) -> (SharedHost, TerminalHandle, TerminalId, tempfile::TempDir) {
        fixture_with_config(script, TerminalConfig::default())
    }
    fn fixture_with_config(
        script: &str,
        config: TerminalConfig,
    ) -> (SharedHost, TerminalHandle, TerminalId, tempfile::TempDir) {
        let directory = tempfile::tempdir().unwrap();
        let recipe = LaunchRecipe {
            program: "/bin/sh".into(),
            arguments: vec!["-c".into(), script.into()],
            working_directory: directory.path().into(),
            environment: BTreeMap::new(),
            unset_environment: Default::default(),
        };
        let session = TerminalSession {
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            id: TerminalId::new(),
            launch: recipe.clone(),
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe,
                last_exit: None,
            },
        };
        let id = session.id;
        let handle = TerminalHandle::spawn(session.clone(), config, |_| {}).unwrap();
        let mut state = HostState::new(HostSessionProof {
            host_session_id: HostSessionId::new("view-test"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("incarnation"),
        });
        state.register_client(1);
        state.register_client(2);
        state.reserve_spawn(id).unwrap();
        state
            .finish_spawn(1, session, handle.clone(), false)
            .unwrap();
        state.attach(2, id).unwrap();
        state
            .set_visibility(1, id, TerminalVisibility::Visible)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        // One hundred newline-terminated rows leave the cursor on row 101.
        // Waiting for row 100 can race the final newline and viewport advance.
        while handle.snapshot().scroll.total < 101 && Instant::now() < deadline {
            handle.acknowledge_redraw(handle.generation());
            thread::sleep(Duration::from_millis(10));
        }
        assert!(handle.snapshot().scroll.total >= 101);
        // Published rows do not mean the worker is settled: it can still hold
        // a later change back for redraw credit, and the next viewport read
        // would capture it as a new generation. A read is ordered after every
        // queued command and replies only once nothing is withheld.
        handle.viewport_snapshot(Some(0), None, true).unwrap();
        (
            Arc::new(crate::host::state::HostLock::new(state)),
            handle,
            id,
            directory,
        )
    }

    #[test]
    fn scrolled_clients_keep_their_rows_when_scrollback_prunes() {
        use crate::terminal::ipc::TerminalScroll;
        use cagents_terminal_client::apply_snapshot;

        let (host, handle, id, _dir) = fixture_with_config(
            r#"stty -echo
               i=1
               while [ "$i" -le 5600 ]; do printf 'ROW-%05d\n' "$i"; i=$((i+1)); done
               printf 'READY\n'
               while IFS= read -r phase; do
                   stop=$((i+48))
                   while [ "$i" -lt "$stop" ]; do printf 'ROW-%05d\n' "$i"; i=$((i+1)); done
                   printf 'PHASE-%s\n' "$phase"
               done"#,
            TerminalConfig {
                max_scrollback_bytes: 2 * 1024 * 1024,
                ..TerminalConfig::default()
            },
        );
        let wait_for_line = |expected: &str| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let live = handle.snapshot();
                if live.lines.iter().any(|row| {
                    row.cells
                        .iter()
                        .map(|cell| cell.text.as_str())
                        .collect::<String>()
                        .trim_end()
                        == expected
                }) {
                    return live;
                }
                assert!(
                    Instant::now() < deadline,
                    "terminal did not print {expected}"
                );
                handle.acknowledge_redraw(live.generation);
                thread::sleep(Duration::from_millis(10));
            }
        };
        let ready = wait_for_line("READY");
        assert!(ready.scroll.total < 5602, "fixture must fill scrollback");
        let start = ready.scroll.max_offset().checked_sub(80).unwrap();
        {
            let mut state = host.lock().unwrap();
            for client in [1, 2] {
                state
                    .scroll_client(client, id, TerminalScroll::Row(start))
                    .unwrap();
            }
        }
        let read = |client| {
            apply_snapshot(snapshot(&host, client, id, 0).unwrap().unwrap(), None).unwrap()
        };
        let before = read(1);
        assert_eq!(read(2).lines, before.lines);

        let mut previous_total = ready.scroll.total;
        let mut pruned = false;
        for phase in 1..=30 {
            handle.input(format!("{phase}\n").into_bytes()).unwrap();
            let live = wait_for_line(&format!("PHASE-{phase}"));
            if live.scroll.total < previous_total {
                pruned = true;
                break;
            }
            previous_total = live.scroll.total;
        }
        assert!(pruned, "fixture must evict a scrollback page");

        let after = read(1);
        assert!(after.scroll.offset < before.scroll.offset);
        assert_eq!(after.lines, before.lines);
        {
            let mut state = host.lock().unwrap();
            // This client still has the pre-prune presentation. Two wheel
            // events must continue from its pinned row before the next read.
            state
                .scroll_client(2, id, TerminalScroll::Lines(1))
                .unwrap();
            state
                .scroll_client(2, id, TerminalScroll::Lines(2))
                .unwrap();
        }
        let moved = read(2);
        assert_eq!(moved.scroll.offset, after.scroll.offset + 3);
        assert_eq!(moved.lines[..moved.lines.len() - 3], before.lines[3..]);
        handle.shutdown().unwrap();
    }
    #[test]
    fn scrolling_one_client_does_not_move_another_or_the_parser_viewport() {
        let (host, handle, id, _dir) = fixture();
        // Drain the queued startup reveal and its forced capture before taking
        // baselines. An explicit offset requires a worker round trip instead
        // of the published bottom-view fast path; it does not scroll the parser.
        handle
            .viewport_snapshot(Some(handle.snapshot().scroll.max_offset()), None, true)
            .unwrap();
        let parser = handle.snapshot();
        let bottom = snapshot(&host, 2, id, 0).unwrap().unwrap();
        host.lock()
            .unwrap()
            .scroll_client(1, id, crate::terminal::ipc::TerminalScroll::Top)
            .unwrap();
        let top = snapshot(&host, 1, id, 0).unwrap().unwrap();
        let unchanged = snapshot(&host, 2, id, 0).unwrap().unwrap();
        assert_eq!(handle.snapshot().scroll.offset, parser.scroll.offset);
        assert_ne!(top, bottom);
        assert_eq!(unchanged, bottom);
        handle.shutdown().unwrap();
    }
    /// A paste goes to the prompt, so a view left up in the history would hide
    /// it, and the person pastes again.
    #[test]
    fn a_paste_returns_only_the_pasting_client_to_the_prompt() {
        use crate::terminal::{
            PasteOrigin,
            ipc::{ClientRequest, TerminalScroll},
        };

        let (host, handle, id, _dir) = fixture();
        let paste = |text: &str| {
            crate::host::client::process_request(
                &host,
                1,
                ClientRequest::Paste {
                    terminal_id: id,
                    text: text.into(),
                    origin: PasteOrigin::Clipboard,
                },
            )
            .unwrap();
        };
        for client in [1, 2] {
            host.lock()
                .unwrap()
                .scroll_client(client, id, TerminalScroll::Top)
                .unwrap();
        }
        let scroll = |client| snapshot(&host, client, id, 0).unwrap().unwrap().scroll;

        paste("");
        assert_eq!(scroll(1).offset, 0, "nothing was pasted");
        paste("typed for me");
        let pasted = scroll(1);
        assert!(pasted.max_offset() > 0);
        assert_eq!(pasted.offset, pasted.max_offset());
        assert_eq!(scroll(2).offset, 0, "another window keeps its place");
        handle.shutdown().unwrap();
    }
    #[test]
    fn scrolling_back_down_to_the_bottom_resumes_following_output() {
        use crate::terminal::ipc::TerminalScroll;
        use cagents_terminal_client::apply_snapshot;

        let (host, handle, id, _dir) = fixture_with(
            r#"stty -echo; i=1; while [ $i -le 100 ]; do printf 'ROW-%03d\n' "$i"; i=$((i+1)); done; read line; i=101; while [ $i -le 105 ]; do printf 'ROW-%03d\n' "$i"; i=$((i+1)); done; exec sleep 600"#,
        );
        let scroll = |lines| {
            host.lock()
                .unwrap()
                .scroll_client(1, id, TerminalScroll::Lines(lines))
                .unwrap();
        };
        let read = || snapshot(&host, 1, id, 0).unwrap().unwrap();
        let scrolled = || {
            host.presentation().lock().subscriptions.viewports[&(1, id)]
                .scrolled()
                .is_some()
        };
        let bottom = read();
        let maximum = bottom.scroll.max_offset();

        // A wheel gesture that returns to the bottom before the worker has
        // resolved the target never leaves the bottom.
        scroll(-3);
        scroll(3);
        assert!(
            host.presentation().lock().subscriptions.viewports[&(1, id)]
                .anchor
                .is_none()
        );

        // Once the view is pinned, the worker resolves the way back down. Two
        // wheel events share the pinned row and overshoot the bottom.
        scroll(-10);
        assert_eq!(read().scroll.offset, maximum - 10);
        scroll(6);
        scroll(6);
        assert!(scrolled(), "the host cannot place a pinned row itself");
        assert_eq!(read().scroll.offset, maximum);
        assert!(!scrolled(), "the view at the bottom must follow output");

        handle.input(b"more\n".to_vec()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let followed = loop {
            let next = apply_snapshot(read(), None).unwrap();
            let last = next.lines.iter().rev().find_map(|row| {
                let text = row
                    .cells
                    .iter()
                    .map(|cell| cell.text.as_str())
                    .collect::<String>();
                (!text.trim().is_empty()).then(|| text.trim_end().to_owned())
            });
            if last.as_deref() == Some("ROW-105") {
                break next;
            }
            assert!(Instant::now() < deadline, "the view did not follow output");
            handle.acknowledge_redraw(handle.generation());
            thread::sleep(Duration::from_millis(10));
        };
        assert!(followed.scroll.max_offset() > maximum);
        assert_eq!(followed.scroll.offset, followed.scroll.max_offset());

        // Scrolling up again starts from the live bottom.
        scroll(-2);
        assert_eq!(read().scroll.offset, followed.scroll.max_offset() - 2);
        handle.shutdown().unwrap();
    }
    #[test]
    fn a_scrolled_client_is_sent_only_rows_that_changed() {
        let (host, handle, id, _dir) = fixture_with(
            r#"i=1; while [ $i -le 100 ]; do printf 'ROW-%03d\n' "$i"; i=$((i+1)); done; read line; i=101; while [ $i -le 105 ]; do printf 'ROW-%03d\n' "$i"; i=$((i+1)); done; exec sleep 600"#,
        );
        host.lock()
            .unwrap()
            .scroll_client(1, id, crate::terminal::ipc::TerminalScroll::Top)
            .unwrap();
        let first = snapshot(&host, 1, id, 0).unwrap().unwrap();
        assert!(matches!(
            &first.content,
            crate::terminal::ipc::SnapshotContent::Full { .. }
        ));
        assert_eq!(first.scroll.offset, 0);

        handle.input(b"more\n".to_vec()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let shown = handle.snapshot();
            // The worker stores a screen just before its generation, which is
            // what a client's read goes by.
            if handle.generation() >= shown.generation
                && shown.lines.iter().any(|row| {
                    row.cells
                        .iter()
                        .map(|cell| cell.text.as_str())
                        .collect::<String>()
                        .contains("ROW-105")
                })
            {
                break;
            }
            assert!(Instant::now() < deadline, "the shell never replied");
            handle.acknowledge_redraw(handle.generation());
            thread::sleep(Duration::from_millis(10));
        }
        let next = snapshot(&host, 1, id, first.generation)
            .unwrap()
            .expect("output below the viewport advances the presentation");
        assert!(next.generation > first.generation);
        assert!(next.scroll.total > first.scroll.total);
        assert_eq!(next.scroll.offset, 0);
        let crate::terminal::ipc::SnapshotContent::Delta {
            base_generation,
            rows,
        } = next.content
        else {
            panic!("the scrolled viewport should receive a delta");
        };
        assert_eq!(base_generation, first.generation);
        assert!(rows.is_empty(), "unchanged history rows were sent again");
        handle.shutdown().unwrap();
    }
    #[test]
    fn a_read_only_terminal_view_sends_no_extra_pty_focus_reports() {
        let (host, handle, id, _dir) = fixture_with(
            r#"stty -echo; printf '\033[?1004h';
               i=1; while [ $i -le 100 ]; do printf 'ROW-%03d\n' "$i"; i=$((i+1)); done
               IFS= read -r line
               printf '\033]2;focus:%s\007' "$(printf %s "$line" | od -An -tx1 | tr -d ' \n')"
               exec sleep 600"#,
        );
        let events = handle.events();
        {
            let mut state = host.lock().unwrap();
            // Revealing and detaching a size-less observer must also be quiet
            // when no desktop client is focused.
            state
                .set_visibility(2, id, TerminalVisibility::Visible)
                .unwrap();
            state.detach(2, id).unwrap();

            state.focus_client(1, id, true).unwrap();
            state.attach(2, id).unwrap();
            state
                .set_visibility(2, id, TerminalVisibility::Visible)
                .unwrap();
            drop(state.unregister_client(2));

            // Real desktop visibility and focus changes still reach the PTY.
            state
                .set_visibility(1, id, TerminalVisibility::Hidden)
                .unwrap();
            state
                .set_visibility(1, id, TerminalVisibility::Visible)
                .unwrap();
            state.focus_client(1, id, false).unwrap();
        }
        handle.input(b"\n".to_vec()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let title = loop {
            if let TerminalEvent::TitleChanged(title) = events.recv_deadline(deadline).unwrap()
                && title.starts_with("focus:")
            {
                break title;
            }
        };
        // Focus in, out, in, then out: CSI I and CSI O.
        assert_eq!(title, "focus:1b5b491b5b4f1b5b491b5b4f");
        handle.shutdown().unwrap();
    }

    #[test]
    fn focus_elects_one_size_owner_and_observer_resize_is_local() {
        let (host, handle, id, _dir) = fixture();
        let first = crate::terminal::TerminalSize {
            columns: 80,
            rows: 20,
            cell_width_px: 8,
            cell_height_px: 16,
        };
        let second = crate::terminal::TerminalSize {
            columns: 60,
            rows: 10,
            ..first
        };
        {
            let mut state = host.lock().unwrap();
            state
                .set_visibility(1, id, TerminalVisibility::Visible)
                .unwrap();
            state
                .set_visibility(2, id, TerminalVisibility::Visible)
                .unwrap();
            state.focus_client(1, id, true).unwrap();
            state.resize_client(1, id, first).unwrap();
            state.resize_client(2, id, second).unwrap();
            assert_eq!(state.presentation.lock().subscriptions.size_owners[&id], 1);
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while handle.snapshot().rows != 20 && Instant::now() < deadline {
            handle.acknowledge_redraw(handle.generation());
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(handle.snapshot().columns, 80);
        assert_eq!(handle.snapshot().rows, 20);
        {
            let mut state = host.lock().unwrap();
            state.focus_client(1, id, false).unwrap();
            state.focus_client(2, id, true).unwrap();
            assert_eq!(state.presentation.lock().subscriptions.size_owners[&id], 2);
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while handle.snapshot().rows != 10 && Instant::now() < deadline {
            handle.acknowledge_redraw(handle.generation());
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(handle.snapshot().columns, 60);
        assert_eq!(handle.snapshot().rows, 10);
        handle.shutdown().unwrap();
    }
    /// A window holding an off-screen pane keeps the terminal hibernated. Each
    /// `terminal snapshot` attaches, asks to see it and reads it at once; the
    /// read must show the screen it revealed, not the dropped picture (#2401).
    #[test]
    fn a_read_after_revealing_a_hibernated_terminal_shows_its_screen() {
        let (host, handle, id, _dir) = fixture();
        {
            let mut state = host.lock().unwrap();
            state
                .set_visibility(1, id, TerminalVisibility::Hibernated)
                .unwrap();
            state.detach(2, id).unwrap();
            state.register_client(3);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while !handle.snapshot().detached && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(handle.snapshot().detached);
        // The window that hibernated it still gets the marker, without a
        // trip through the worker.
        assert!(snapshot(&host, 1, id, 0).unwrap().unwrap().detached);
        for read in 0..20 {
            {
                let mut state = host.lock().unwrap();
                state.attach(3, id).unwrap();
                state
                    .set_visibility(3, id, TerminalVisibility::Visible)
                    .unwrap();
            }
            let capture = snapshot(&host, 3, id, 0).unwrap().unwrap();
            assert!(
                !capture.detached && capture.rows > 0 && capture.columns > 0,
                "read {read} returned the hibernated picture: {}x{}",
                capture.columns,
                capture.rows
            );
            let screen = cagents_terminal_client::apply_snapshot(capture, None).unwrap();
            assert!(
                screen.lines.iter().any(|row| row
                    .cells
                    .iter()
                    .map(|cell| cell.text.as_str())
                    .collect::<String>()
                    .contains("ROW-100")),
                "read {read} is missing the screen"
            );
            let mut state = host.lock().unwrap();
            state
                .set_visibility(3, id, TerminalVisibility::Hidden)
                .unwrap();
            state.detach(3, id).unwrap();
        }
        handle.shutdown().unwrap();
    }
    /// Nothing is drawn while a terminal is hidden, so its published screen
    /// is the one from before. A read that just asked to see it must show
    /// what has arrived since.
    #[test]
    fn a_read_after_revealing_a_hidden_terminal_shows_output_from_while_hidden() {
        let (host, handle, id, _dir) = fixture_with(
            r#"i=1; while [ $i -le 100 ]; do printf 'ROW-%03d\n' "$i"; i=$((i+1)); done; while read line; do echo "GOT-$line"; done"#,
        );
        {
            let mut state = host.lock().unwrap();
            state
                .set_visibility(1, id, TerminalVisibility::Hidden)
                .unwrap();
            state.detach(2, id).unwrap();
            state.register_client(3);
        }
        let shows_reply = |snapshot: &RenderSnapshot| {
            snapshot.lines.iter().any(|row| {
                row.cells
                    .iter()
                    .map(|cell| cell.text.as_str())
                    .collect::<String>()
                    .contains("GOT-FRESH")
            })
        };
        handle.input(b"FRESH\n".to_vec()).unwrap();
        // A hidden terminal's parser can still be read with a viewport other
        // than the published one. Wait until it holds the reply.
        let rows = handle.snapshot().rows - 1;
        let deadline = Instant::now() + Duration::from_secs(10);
        while !shows_reply(&handle.viewport_snapshot(None, Some(rows), false).unwrap()) {
            assert!(Instant::now() < deadline, "the shell never replied");
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !shows_reply(&handle.snapshot()),
            "a hidden terminal published a screen"
        );
        {
            let mut state = host.lock().unwrap();
            state.attach(3, id).unwrap();
            state
                .set_visibility(3, id, TerminalVisibility::Visible)
                .unwrap();
        }
        let capture = snapshot(&host, 3, id, 0).unwrap().unwrap();
        let screen = cagents_terminal_client::apply_snapshot(capture, None).unwrap();
        assert!(
            screen.lines.iter().any(|row| row
                .cells
                .iter()
                .map(|cell| cell.text.as_str())
                .collect::<String>()
                .contains("GOT-FRESH")),
            "the read showed the screen from before the terminal was hidden"
        );
        handle.shutdown().unwrap();
    }
    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
    )]
    fn continuously_dirty_output_keeps_two_custom_viewports_responsive() {
        if crate::retained_fixture::run_isolated() {
            return;
        }
        let (host, handle, id, _dir) = fixture_with(
            r#"i=1; while :; do printf 'ROW-%03d\n' "$i"; i=$((i+1)); sleep 0.005; done"#,
        );
        let first = crate::terminal::TerminalSize {
            columns: 80,
            rows: 13,
            cell_width_px: 8,
            cell_height_px: 16,
        };
        let second = crate::terminal::TerminalSize { rows: 17, ..first };
        {
            let mut state = host.lock().unwrap();
            state
                .set_visibility(2, id, TerminalVisibility::Visible)
                .unwrap();
            state.focus_client(1, id, true).unwrap();
            state.resize_client(1, id, first).unwrap();
            state.resize_client(2, id, second).unwrap();
            state
                .scroll_client(1, id, crate::terminal::ipc::TerminalScroll::Top)
                .unwrap();
        }
        let mut timings = ReadTimings::default();
        let started = Instant::now();
        for round in 0..30 {
            for client in [1, 2] {
                let capture_started = Instant::now();
                let capture = snapshot(&host, client, id, 0);
                timings.record_capture(round, client, capture_started.elapsed());
                assert!(capture.unwrap().is_some());
            }
            let sleep_started = Instant::now();
            thread::sleep(Duration::from_millis(5));
            timings.record_sleep(sleep_started.elapsed());
        }
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(3),
            "60 viewport reads took {elapsed:?}; {timings}"
        );
        handle.shutdown().unwrap();
    }
}
