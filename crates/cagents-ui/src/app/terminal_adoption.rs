use super::*;
use crate::control::{ControlClient, ControlError};
use crate::terminal::ipc::{ProtocolErrorCode, TERMINAL_INVENTORY_CHANGED, TerminalDescriptor};

pub(super) enum InventoryObservation {
    Snapshot(Vec<TerminalDescriptor>),
    Created(Vec<TerminalDescriptor>),
}

/// Hosted terminal observation, startup accounting, and adoption state owned by
/// [`Cagents`].
pub(super) struct State {
    pub(super) wake_tx: async_channel::Sender<TerminalWakeup>,
    pub(super) wake_rx: async_channel::Receiver<TerminalWakeup>,
    pub(super) hosted_rx: async_channel::Receiver<InventoryObservation>,
    pub(super) pending_lineage: HashMap<TerminalId, uuid::Uuid>,
    /// Terminal starts this window has dispatched and not yet accounted for.
    ///
    /// Adoption must not claim a terminal a start is about to claim, and a
    /// start can change the identity it ends up with, so the only safe answer
    /// is to know whether any start is outstanding. The counter uses interior
    /// mutability because the start path holds `&self`; every mutation happens
    /// on the update thread.
    pub(super) starts: std::sync::Mutex<HashMap<CardId, usize>>,
    /// Observations held back while a start was outstanding.
    pub(super) pending_adoptions: Vec<TerminalSession>,
    /// Restored agent terminals that are not on screen, attached one at a
    /// time after startup so their rows show what the agent is doing.
    pub(super) restored_agent_attaches: VecDeque<CardId>,
    pub(super) relaunched: HashSet<TerminalId>,
    pub(super) crash_notices: HashMap<CardId, crate::model::HostSessionProof>,
}

impl State {
    pub(super) fn new(
        wake_tx: async_channel::Sender<TerminalWakeup>,
        wake_rx: async_channel::Receiver<TerminalWakeup>,
        hosted_rx: async_channel::Receiver<InventoryObservation>,
    ) -> Self {
        Self {
            wake_tx,
            wake_rx,
            hosted_rx,
            pending_lineage: HashMap::new(),
            starts: std::sync::Mutex::new(HashMap::new()),
            pending_adoptions: Vec::new(),
            restored_agent_attaches: VecDeque::new(),
            relaunched: HashSet::new(),
            crash_notices: HashMap::new(),
        }
    }

    pub(super) fn begin_start(&self, card: CardId) {
        self.starts
            .lock()
            .expect("terminal starts lock")
            .entry(card)
            .and_modify(|count| *count += 1)
            .or_insert(1);
    }

    pub(super) fn finish_start(&mut self, card: CardId) -> usize {
        let starts = self.starts.get_mut().expect("terminal starts lock");
        if let Some(count) = starts.get_mut(&card) {
            *count -= 1;
            if *count == 0 {
                starts.remove(&card);
            }
        }
        starts.values().sum()
    }

    pub(super) fn starts_in_flight(&self) -> usize {
        self.starts
            .lock()
            .expect("terminal starts lock")
            .values()
            .sum()
    }

    pub(super) fn start_in_flight(&self, card: CardId) -> bool {
        self.starts
            .lock()
            .expect("terminal starts lock")
            .contains_key(&card)
    }

    pub(super) fn set_relaunched(&mut self, id: TerminalId, relaunched: bool) {
        if relaunched {
            self.relaunched.insert(id);
        } else {
            self.relaunched.remove(&id);
        }
    }
}

fn read_observed_lineage(
    queries: impl IntoIterator<Item = (TerminalDescriptor, Vec<TerminalSession>)>,
    mut read: impl FnMut(&mut TerminalDescriptor, Vec<TerminalSession>) -> Result<(), ControlError>,
) -> Vec<TerminalDescriptor> {
    let mut verified = Vec::new();
    for (mut terminal, sources) in queries {
        match read(&mut terminal, sources) {
            Ok(()) => verified.push(terminal),
            // A retired allocation invalidates its own row. This response
            // leaves the connection usable for other saved terminals.
            Err(ControlError::Remote {
                code: ProtocolErrorCode::NotAdmitted,
                message,
                retryable: true,
            }) if message == TERMINAL_INVENTORY_CHANGED => (),
            Err(error) => {
                tracing::debug!(%error, "could not confirm observed terminal lineage");
                break;
            }
        }
    }
    verified
}

/// Whether `hosted` lies on a forward `predecessor` chain from `saved.id`
/// within `saved`'s `recovery_origin` (never walking backwards, cycle-safe).
fn is_forward_predecessor_linked(
    saved: &TerminalSession,
    hosted: &TerminalSession,
    observed: &[TerminalSession],
) -> bool {
    if hosted.id == saved.id {
        return false;
    }
    let origin = saved.recovery_origin.unwrap_or(saved.id);
    if hosted.recovery_origin != Some(origin) {
        return false;
    }
    if hosted.predecessor == Some(saved.id) {
        return true;
    }
    if observed.is_empty() {
        return false;
    }
    let mut visited = HashSet::from([saved.id]);
    let mut queue = VecDeque::from([saved.id]);
    while let Some(parent) = queue.pop_front() {
        for candidate in observed {
            if candidate.recovery_origin != Some(origin)
                || candidate.predecessor != Some(parent)
                || !visited.insert(candidate.id)
            {
                continue;
            }
            if candidate.id == hosted.id {
                return true;
            }
            queue.push_back(candidate.id);
        }
    }
    false
}

/// Whether `card` claims `terminal`.
///
/// Existence is deliberately not consulted. A closed card still claims its
/// terminal, because the user's close is an instruction: the daemon may keep
/// hosting that process, and a later observation of it must not reopen the card
/// the user shut.
fn saved_terminal_claims_host(
    saved: &TerminalSession,
    hosted: &TerminalSession,
    observed: &[TerminalSession],
) -> bool {
    if saved.id == hosted.id {
        return true;
    }
    let origin = saved.recovery_origin.unwrap_or(saved.id);
    if hosted.recovery_origin != Some(origin) {
        return false;
    }
    let predecessor_linked = is_forward_predecessor_linked(saved, hosted, observed);
    let lineage_authorized = predecessor_linked
        || (saved.continuity.live_proof().is_some()
            && saved.continuity.live_proof() != hosted.continuity.live_proof());
    lineage_authorized
        && super::daemon_recovery::matches_recovery_descendant(saved, hosted, predecessor_linked)
}

fn card_claims_terminal(
    card: &CardState,
    terminal: &TerminalSession,
    observed: &[TerminalSession],
) -> bool {
    match &card.kind {
        CardKind::Terminal(session) => saved_terminal_claims_host(session, terminal, observed),
        CardKind::Chat(session) => {
            session.id == terminal.id
                || session
                    .terminal
                    .as_ref()
                    .is_some_and(|saved| saved_terminal_claims_host(saved, terminal, observed))
                // The terminal this chat returned to, before its conversion is
                // saved or while storage refuses it. A second card would own
                // that terminal in storage, which refuses the conversion for good.
                // A terminal spawned with this exact recipe is indistinguishable
                // here; it gets its card once the chat closes or converts.
                || (card.existence.is_open()
                    && session.launch.provider != crate::agent::Provider::Codex
                    && session.launch.resumes_in_terminal(&terminal.launch))
        }
        CardKind::Browser(_)
        | CardKind::PullRequests(_)
        | CardKind::Repository(_)
        | CardKind::Settings
        | CardKind::Accounts
        | CardKind::Automations
        | CardKind::Work => false,
    }
}

impl Cagents {
    pub(super) fn observe_hosted_snapshot(
        &mut self,
        terminals: Vec<TerminalDescriptor>,
    ) -> Task<Message> {
        if let Ok(socket) = crate::device::registry().primary().existing_socket_path() {
            self.recovery_inventory
                .invalidate_socket_for_snapshot(&socket, &terminals);
        }
        self.terminal_adoption.pending_lineage.clear();
        self.observe_hosted_descriptors(terminals)
    }

    pub(super) fn observe_hosted_descriptors(
        &mut self,
        terminals: Vec<TerminalDescriptor>,
    ) -> Task<Message> {
        let lookup = self.request_observed_terminal_lineage(&terminals);
        for terminal in &terminals {
            let relaunched = terminal.lineage.map_or_else(
                || !terminal.upgrade_relaunches.is_empty(),
                |summary| summary.relaunched,
            );
            self.terminal_adoption
                .set_relaunched(terminal.session.id, relaunched);
        }
        let reconnect = self.reconnect_observed_terminals(&terminals);
        let adoption = self.observe_hosted_terminals(
            terminals
                .iter()
                .map(|terminal| terminal.session.clone())
                .collect(),
        );
        self.notice_observed_screen_loss(&terminals);
        Task::batch([lookup, reconnect, adoption])
    }

    fn request_observed_terminal_lineage(
        &mut self,
        terminals: &[TerminalDescriptor],
    ) -> Task<Message> {
        let candidates: HashMap<_, _> = terminals
            .iter()
            .filter(|terminal| terminal.lineage.is_some())
            .map(|terminal| (terminal.session.id, terminal))
            .collect();
        // A new observation for this ID supersedes any previous read task,
        // including when the new worker carries no historical lineage.
        for terminal in terminals {
            self.terminal_adoption
                .pending_lineage
                .remove(&terminal.session.id);
        }
        if candidates.is_empty() {
            return Task::none();
        }
        let mut queries = BTreeMap::new();
        let query = uuid::Uuid::new_v4();
        for card in &self.durable.cards {
            // The inventory read below is the primary device's, so only its
            // panes can adopt from it.
            if !card.existence.is_open()
                || self.terminal_start_in_flight(card.id)
                || self.card_device(card.id) != crate::device::DeviceKey::Primary
            {
                continue;
            }
            let CardKind::Terminal(saved) = &card.kind else {
                continue;
            };
            let Some(terminal) = candidates.get(&saved.id) else {
                continue;
            };
            let Some(proof) = saved.continuity.live_proof() else {
                continue;
            };
            if terminal.session.continuity.live_proof().as_ref() == Some(&proof) {
                continue;
            }
            self.terminal_adoption
                .pending_lineage
                .insert(saved.id, query);
            let (_, sources) = queries
                .entry(saved.id)
                .or_insert_with(|| ((**terminal).clone(), Vec::new()));
            sources.push(saved.clone());
        }
        if queries.is_empty() {
            return Task::none();
        }
        // The inventory this window observes is its primary device's.
        let endpoint = crate::device::registry().primary();
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                let socket = endpoint.socket_path().map_err(|error| error.to_string())?;
                let mut client =
                    ControlClient::connect(&socket).map_err(|error| error.to_string())?;
                let deadline = std::time::Instant::now() + Duration::from_secs(30);
                Ok(read_observed_lineage(
                    queries.into_values(),
                    |terminal, sources| {
                        client.read_terminal_lineage(
                            std::slice::from_mut(terminal),
                            sources,
                            deadline,
                        )
                    },
                ))
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
            Message::HostedTerminalLineageObserved { query, result }
        })
    }

    pub(super) fn observe_hosted_lineage_result(
        &mut self,
        query: uuid::Uuid,
        result: Result<Vec<TerminalDescriptor>, String>,
    ) -> Task<Message> {
        let result = result.map(|mut terminals| {
            terminals.retain(|terminal| {
                self.terminal_adoption
                    .pending_lineage
                    .get(&terminal.session.id)
                    == Some(&query)
            });
            terminals
        });
        self.terminal_adoption
            .pending_lineage
            .retain(|_, pending| *pending != query);
        match result {
            Ok(terminals) if !terminals.is_empty() => {
                let reconnect = self.reconnect_observed_terminals(&terminals);
                self.notice_observed_screen_loss(&terminals);
                reconnect
            }
            Ok(_) => Task::none(),
            Err(error) => {
                tracing::debug!(%error, "could not confirm observed terminal lineage");
                Task::none()
            }
        }
    }

    fn reconnect_observed_terminals(&mut self, terminals: &[TerminalDescriptor]) -> Task<Message> {
        let mut reconnect = Vec::new();
        for terminal in terminals {
            // Existing handles intentionally refuse proof changes. Replace one
            // only after a fresh inventory proves its complete issued lineage;
            // the start path checks the replacement daemon's lease again.
            for card in &self.durable.cards {
                if !card.existence.is_open() || self.terminal_start_in_flight(card.id) {
                    continue;
                }
                let CardKind::Terminal(saved) = &card.kind else {
                    continue;
                };
                let Some(proof) = saved.continuity.live_proof() else {
                    continue;
                };
                if terminal.session.id == saved.id
                    && terminal.session.continuity.live_proof().as_ref() != Some(&proof)
                    && terminal.upgrade_sources.iter().any(|source| {
                        source.id == saved.id
                            && source.launch == saved.launch
                            && source.continuity.live_proof().as_ref() == Some(&proof)
                    })
                {
                    reconnect.push((
                        card.id,
                        saved.clone(),
                        self.exposure(card.id) == Exposure::Visible,
                    ));
                }
            }
        }
        let mut tasks = Vec::new();
        for (card, session, visible) in reconnect {
            self.terminal_recovery.recovery_attempts.remove(&session.id);
            let residency = Residency::Hydrating {
                epoch: unix_millis().max(1) as u64,
            };
            self.set_residency(card, residency.clone());
            self.lifecycle.register(
                card,
                if visible {
                    Exposure::Visible
                } else {
                    Exposure::Offscreen
                },
                residency,
                Instant::now(),
            );
            // Dropping the former handle also drops its queued input. No input
            // addressed to an old proof is replayed into the replacement.
            self.cards.insert(card, CardRuntime::Loading);
            tasks.push(self.start_terminal(
                card,
                session,
                visible,
                TerminalStartIntent::Background,
            ));
        }
        Task::batch(tasks)
    }

    fn notice_observed_screen_loss(&mut self, terminals: &[TerminalDescriptor]) {
        self.terminal_adoption.crash_notices.retain(|card, _| {
            self.durable
                .cards
                .iter()
                .any(|state| state.id == *card && state.existence.is_open())
        });
        for terminal in terminals
            .iter()
            .filter(|terminal| terminal.screen_lost_after_crash)
        {
            let Some(proof) = terminal.session.continuity.live_proof() else {
                continue;
            };
            for card in &self.durable.cards {
                let CardKind::Terminal(saved) = &card.kind else {
                    continue;
                };
                if !card.existence.is_open()
                    || saved.id != terminal.session.id
                    || !matches!(
                        self.cards.get(&card.id),
                        Some(CardRuntime::Terminal(_) | CardRuntime::Loading)
                    )
                    || !(saved.continuity.live_proof() == Some(proof.clone())
                        || terminal.upgrade_sources.iter().any(|source| {
                            source.id == saved.id
                                && source.launch == saved.launch
                                && source.continuity.live_proof() == saved.continuity.live_proof()
                        }))
                    || self.terminal_adoption.crash_notices.get(&card.id) == Some(&proof)
                {
                    continue;
                }
                self.terminal_adoption
                    .crash_notices
                    .insert(card.id, proof.clone());
                self.status = Some(TransientNotice::warning(
                    Raised::Background,
                    "A terminal survived the service restart. Output from before the restart was not recovered; running programs continue.",
                ));
            }
        }
    }
    /// Adopts every observed hosted terminal this window has no card for.
    ///
    /// The daemon owns the terminal inventory, so a terminal spawned by the CLI -
    /// with or without a window running - belongs on screen exactly like one
    /// this window spawned itself. Adoption attaches to the existing session; it
    /// never starts a second process.
    pub(super) fn observe_hosted_terminals(
        &mut self,
        terminals: Vec<TerminalSession>,
    ) -> Task<Message> {
        // A start that has not reported back may be about to claim one of these
        // identities: recovery can replace a terminal ID mid-start, so the card
        // does not hold the identity the daemon already published. Deciding now
        // would race it, so the observation waits for a quiet moment instead.
        if self.terminal_starts_in_flight() > 0 {
            self.terminal_adoption.pending_adoptions.extend(terminals);
            return Task::none();
        }
        let mut tasks = Vec::new();
        for session in &terminals {
            tasks.extend(self.recheck_saved_terminal(session));
            let waiting = self
                .durable
                .cards
                .iter()
                .filter(|card| {
                    card.existence.is_open()
                        && self.shared_views.attached.contains(&card.id)
                        && matches!(&card.kind, CardKind::Terminal(saved) if saved.id == session.id)
                        && matches!(self.cards.get(&card.id), Some(CardRuntime::Failed(_)))
                        && !self.terminal_start_in_flight(card.id)
                        // The completion request alone can replace this exact
                        // pending source with its issued worker descriptor.
                        && self.pending_terminal_reservation(card.id).is_none()
                })
                .map(|card| (card.id, self.exposure(card.id)))
                .collect::<Vec<_>>();
            for (id, exposure) in &waiting {
                if let Some(card) = self.card_state_mut(*id) {
                    card.kind = CardKind::Terminal(session.clone());
                }
                self.cards.insert(*id, CardRuntime::Loading);
                self.register_presence(*id, *exposure, Residency::Cold);
            }
            if !waiting.is_empty() {
                tasks.push(self.lifecycle_sweep());
            }
            if !self.adoptable_in(session, &terminals) {
                continue;
            }
            tasks.push(self.adopt_hosted_terminal(session.clone()));
        }
        if tasks.is_empty() {
            return Task::none();
        }
        self.persist();
        tasks.push(self.lifecycle_sweep());
        Task::batch(tasks)
    }

    /// Releases one in-flight terminal start and decides the observations it
    /// held back, then lets the next restored agent attach.
    pub(super) fn finish_terminal_start(&mut self, card: CardId) -> Task<Message> {
        let remaining = self.terminal_adoption.finish_start(card);
        if !self.pending_terminal_spawn(card) {
            self.resolve_close_kept_if(card, CloseKeptCondition::TerminalStarting);
        }
        if remaining > 0 {
            return Task::none();
        }
        let adopted = if self.terminal_adoption.pending_adoptions.is_empty() {
            Task::none()
        } else {
            let pending = std::mem::take(&mut self.terminal_adoption.pending_adoptions);
            self.observe_hosted_terminals(pending)
        };
        let tasks = Task::batch([
            adopted,
            self.attach_next_restored_agent(),
            self.start_next_saved_terminal(),
        ]);
        if self.terminal_starts_in_flight() == 0 && !self.saved_terminals.is_active() {
            self.recovery_inventory.invalidate();
        }
        tasks
    }

    pub(super) fn terminal_starts_in_flight(&self) -> usize {
        self.terminal_adoption.starts_in_flight()
    }

    pub(super) fn terminal_start_in_flight(&self, card: CardId) -> bool {
        self.terminal_adoption.start_in_flight(card)
    }

    /// Counts a terminal start from the start path, which only holds `&self`.
    pub(super) fn begin_terminal_start(&self, card: CardId) {
        self.terminal_adoption.begin_start(card);
    }

    #[cfg(test)]
    fn adoptable(&self, session: &TerminalSession) -> bool {
        self.adoptable_in(session, &[])
    }

    fn adoptable_in(&self, session: &TerminalSession, observed: &[TerminalSession]) -> bool {
        // Only a terminal the daemon still hosts can be attached. An exited one
        // would have to be relaunched, and relaunching is a user's decision.
        session.continuity.live_proof().is_some()
            && crate::agent_execution::console_agent(&session.launch).is_none()
            // A terminal in the middle of a native-chat handoff is already this
            // window's, even before the card that will hold it is written.
            && !self.terminal_recovery.pending_handoffs.contains_key(&session.id)
            && !self
                .durable
                .cards
                .iter()
                .any(|card| card_claims_terminal(card, session, observed))
    }

    fn adopt_hosted_terminal(&mut self, session: TerminalSession) -> Task<Message> {
        let directory = session.launch.working_directory.clone();
        // An agent is attached for its row as a restored one is, which needs
        // it hibernated rather than cold; both hydrate alike once seen.
        let observed = agent_ui::observes_terminal_agent(&session);
        let residency = if observed {
            Residency::Hibernated
        } else {
            Residency::Cold
        };
        let matched = self.worktree_scope_for(&directory);
        // Where a user would look for it: the worktree that owns the launch
        // directory, and otherwise that directory, as the sidebar lists it.
        // The project in view has no part in a terminal started elsewhere.
        // A window that shows no workspace shows what no worktree owns.
        let shown_here = match &self.active_workspace {
            Some(active) => *active == *matched.as_ref().unwrap_or(&directory),
            None => matched.is_none(),
        };
        let card_id = CardId::new();
        let card = CardState {
            id: card_id,
            generation: self.durable.generation,
            title: directory
                .file_name()
                .and_then(|name| normalize_card_name(&name.to_string_lossy()))
                .unwrap_or_else(|| "Terminal".into()),
            width_fraction: self.settings.default_column_fraction,
            existence: Existence::Open,
            kind: CardKind::Terminal(session),
        };
        let durable = Arc::make_mut(&mut self.durable);
        durable.cards.push(card.clone());
        // Every window adopts this terminal from the daemon's inventory on its
        // own, so none has to share it, and a worktree's view takes no new
        // pane anyway. Kept local from the start, its absence from that view
        // is expected rather than news (#5832), and no window publishes it
        // where another would show it beside the card it adopted itself.
        //
        // Its filing stays derived from its directory, as any terminal's is,
        // so a user's filing alone is explicit; with a registry, strip
        // adoption soon moves the card into its worktree's channel, and only
        // a card in no channel is filed by discovery.
        self.retain_local_pane(card_id);
        self.cards.insert(card_id, CardRuntime::Loading);
        // Adoption is not a user action, so it claims no camera and no focus.
        // The card enters offscreen - cold, or hibernated for an agent's row -
        // and is hydrated by the ordinary lifecycle sweep, which is also what
        // admits it when the strip scrolls it into view.
        self.register_presence(card_id, Exposure::Offscreen, residency);
        if observed {
            self.terminal_adoption
                .restored_agent_attaches
                .push_back(card_id);
        }
        // A channel strip shows exactly its own cards, and an adopted terminal
        // is not one of them. Another worktree's strip is rebuilt from the
        // durable cards when the user navigates there. The workspace's strip
        // holds only its slots.
        if self.durable.active_channel.is_some() || !shown_here || self.slots_shown() {
            return self.attach_next_restored_agent();
        }
        let index = self.workspace.cards().len();
        match self.workspace.add_card(
            WorkspaceCard::new(
                card_id,
                card.title,
                CardWidth::Fraction(card.width_fraction),
            )
            .expect("adopted terminal card has a normalized title and a valid width"),
            index,
            false,
        ) {
            // A card the strip shows at once hydrates instead, which the
            // queued attach then skips.
            Ok(update) => {
                let viewport = self.apply_viewport(update, true, DurableChange::None);
                Task::batch([viewport, self.attach_next_restored_agent()])
            }
            Err(error) => {
                self.report_strip_error(StripAttempt::Restore, Some(card_id), &error);
                self.attach_next_restored_agent()
            }
        }
    }

    /// The known worktree that owns `directory`.
    pub(super) fn worktree_scope_for(&self, directory: &Path) -> Option<PathBuf> {
        self.nearest_worktree_root(directory).map(Path::to_path_buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::{BootId, HostIncarnation, HostSessionId, TerminalId, WorktreeId},
        repository::RepositoryId,
    };

    fn hosted(directory: &str) -> TerminalSession {
        TerminalSession {
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            id: TerminalId::new(),
            launch: LaunchRecipe {
                unset_environment: Default::default(),
                program: "/bin/sh".into(),
                arguments: Vec::new(),
                working_directory: directory.into(),
                environment: Default::default(),
            },
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::DetachedSameBoot {
                host_session_id: HostSessionId::new("host"),
                boot_id: BootId::new("boot"),
                host_incarnation: HostIncarnation::new("incarnation"),
            },
        }
    }

    fn register_worktrees(app: &mut Cagents, paths: &[&str]) {
        *app.sidebar_model.projects = vec![SidebarProject::new(
            ProjectId::new(),
            RepositoryId::new(),
            "repo".into(),
            paths[0].into(),
            paths
                .iter()
                .map(|path| {
                    SidebarWorktree::new(
                        WorktreeId::new(),
                        (*path).into(),
                        None,
                        false,
                        false,
                        None,
                        None,
                        None,
                    )
                })
                .collect(),
            Vec::new(),
        )];
        app.known_worktree_roots = paths.iter().map(PathBuf::from).collect();
    }

    fn cards_for(app: &Cagents, terminal: TerminalId) -> Vec<CardState> {
        app.durable
            .cards
            .iter()
            .filter(|card| match &card.kind {
                CardKind::Terminal(session) => session.id == terminal,
                _ => false,
            })
            .cloned()
            .collect()
    }

    /// The inventory is the primary's, so a pane on another device never
    /// reads lineage from it.
    #[test]
    fn only_the_primarys_panes_read_lineage_from_its_inventory() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        let continuity = |incarnation: &str| TerminalContinuity::DetachedSameBoot {
            host_session_id: HostSessionId::new("host"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new(incarnation),
        };
        let saved = {
            let durable = std::sync::Arc::make_mut(&mut app.durable);
            let state = durable
                .cards
                .iter_mut()
                .find(|state| state.id == card)
                .unwrap();
            let CardKind::Terminal(session) = &mut state.kind else {
                panic!("terminal fixture");
            };
            session.continuity = continuity("saved");
            session.clone()
        };
        let mut observed = TerminalDescriptor::relaunchable(saved.id, saved.launch.clone(), None);
        observed.session = TerminalSession {
            continuity: continuity("current"),
            ..saved.clone()
        };
        observed.lineage = Some(crate::terminal::ipc::TerminalLineage {
            token: uuid::Uuid::new_v4(),
            relaunched: false,
            digest: [0; 32],
        });

        super::super::device_keys::place_card_on(&mut app, card, super::super::device_keys::away());
        drop(app.request_observed_terminal_lineage(std::slice::from_ref(&observed)));
        assert!(
            !app.terminal_adoption
                .pending_lineage
                .contains_key(&saved.id)
        );

        app.project_devices = Default::default();
        drop(app.request_observed_terminal_lineage(std::slice::from_ref(&observed)));
        assert!(
            app.terminal_adoption
                .pending_lineage
                .contains_key(&saved.id)
        );
    }

    #[test]
    fn a_hosted_terminal_no_card_owns_becomes_one_card_in_its_own_worktree() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        register_worktrees(&mut app, &["/repo", "/repo/worktree"]);
        let _ = app.select_worktree("/repo".into(), false);
        let session = hosted("/repo/worktree/src");

        let _ = app.observe_hosted_terminals(vec![session.clone()]);

        let adopted = cards_for(&app, session.id);
        assert_eq!(adopted.len(), 1);
        // Attaching, never spawning: the daemon already owns this process.
        assert!(matches!(
            terminal_start_mode(&session),
            Ok(TerminalStartMode::Attach(_))
        ));
        assert_eq!(
            app.card_worktree(&adopted[0]),
            Some(Path::new("/repo/worktree"))
        );
        assert!(
            !app.workspace.order().any(|card| card == adopted[0].id),
            "another worktree's strip shows it, not the selected one"
        );
        let _ = app.select_worktree("/repo/worktree".into(), false);
        assert!(app.workspace.order().any(|card| card == adopted[0].id));

        // The observer resynchronizes by re-listing, so the same terminal is
        // observed repeatedly and must not accumulate cards.
        let _ = app.observe_hosted_terminals(vec![session.clone()]);
        assert_eq!(cards_for(&app, session.id).len(), 1);
    }

    /// An adopted agent reports what it is doing on its row before anyone
    /// opens it, as a restored one does; an adopted shell stays cold.
    #[test]
    fn an_adopted_agent_is_attached_for_its_row() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        register_worktrees(&mut app, &["/repo", "/repo/worktree"]);
        let _ = app.select_worktree("/repo".into(), false);
        let shell = hosted("/repo/worktree");
        let mut agent = hosted("/repo/worktree");
        agent.launch.program = "/usr/bin/claude".into();

        drop(app.observe_hosted_terminals(vec![shell.clone(), agent.clone()]));

        let [shell, agent] = [shell, agent].map(|session| cards_for(&app, session.id)[0].id);
        assert_eq!(
            app.lifecycle.state(shell).map(|(_, residency)| residency),
            Some(&Residency::Cold)
        );
        assert_eq!(
            app.lifecycle.state(agent).map(|(_, residency)| residency),
            Some(&Residency::Hibernated)
        );
        assert!(app.terminal_adoption.restored_agent_attaches.is_empty());
        assert_eq!(app.terminal_starts_in_flight(), 1);
    }

    /// After a reopen the chat card storage kept and the terminal it returned
    /// to are both present. Adopting the terminal as well put it in a second
    /// card, whose saved ownership then refused the conversion for good.
    #[test]
    fn the_terminal_a_chat_returned_to_is_not_adopted_as_another_card() {
        let conversation = "d1714898-6c54-4727-8113-0d5b9db7aeb9";
        let mut chat = hosted("/repo");
        chat.launch.program = "claude".into();
        let chat = crate::chat::Session {
            native_continuity: Default::default(),
            owned_codex_listener: None,
            id: chat.id,
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Claude,
                recipe: chat.launch,
                session_id: Some(conversation.into()),
                draft_model: None,
            },
            proof: None,
            terminal: None,
        };
        let terminal = |mode: Option<&str>| {
            let mut terminal = hosted("/repo");
            terminal.launch = chat
                .launch
                .terminal_recipe_with_permission_mode(mode)
                .unwrap();
            terminal
        };

        let app_with_chat = |open: bool| {
            let mut app = super::super::tests::context_inspector_test_app(false);
            register_worktrees(&mut app, &["/repo"]);
            let _ = app.select_worktree("/repo".into(), false);
            let mut card = super::super::tests::terminal_card_state();
            card.kind = CardKind::Chat(chat.clone());
            if !open {
                card.existence = Existence::Closed {
                    tombstone: crate::model::Tombstone {
                        operation_id: None,
                        closed_at_unix_ms: 1,
                        reason: Some("closed by user".into()),
                    },
                };
            }
            Arc::make_mut(&mut app.durable).cards.push(card);
            app
        };
        for mode in [None, Some("manual"), Some("acceptEdits")] {
            let returned = terminal(mode);
            let mut app = app_with_chat(true);
            let _ = app.observe_hosted_terminals(vec![returned.clone()]);
            assert!(cards_for(&app, returned.id).is_empty(), "{mode:?}");

            // A closed chat holds nothing, so its conversation's CLI gets a card.
            let mut app = app_with_chat(false);
            let _ = app.observe_hosted_terminals(vec![returned.clone()]);
            assert_eq!(cards_for(&app, returned.id).len(), 1, "{mode:?}");
        }

        // Another conversation's CLI is nothing to do with this chat.
        let mut other = terminal(None);
        other.launch.arguments = vec![
            "--resume".into(),
            "88888888-1111-4111-8111-111111111111".into(),
        ];
        let mut app = app_with_chat(true);
        let _ = app.observe_hosted_terminals(vec![other.clone()]);
        assert_eq!(cards_for(&app, other.id).len(), 1);
    }

    #[test]
    fn a_card_the_user_closed_is_never_re_adopted() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        register_worktrees(&mut app, &["/repo"]);
        let _ = app.select_worktree("/repo".into(), false);
        let session = hosted("/repo");
        let _ = app.observe_hosted_terminals(vec![session.clone()]);
        let card = cards_for(&app, session.id)[0].id;
        let closed = Existence::Closed {
            tombstone: crate::model::Tombstone {
                operation_id: None,
                closed_at_unix_ms: 1,
                reason: Some("closed by user".into()),
            },
        };
        if let Some(state) = app.card_state_mut(card) {
            state.existence = closed.clone();
        }

        let mut descriptor = crate::terminal::ipc::TerminalDescriptor::relaunchable(
            session.id,
            session.launch.clone(),
            None,
        );
        descriptor.session = session;
        descriptor.screen_lost_after_crash = true;
        app.status = None;
        let _ = app.observe_hosted_descriptors(vec![descriptor]);
        assert!(
            app.status.is_none(),
            "closed cards cannot emit recovery notices"
        );

        let remaining = cards_for(&app, card_terminal(&app, card));
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].existence, closed);
    }

    #[test]
    fn replacement_inventory_rebinds_only_open_cards_with_exact_issued_lineage() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        register_worktrees(&mut app, &["/repo"]);
        let saved = hosted("/repo");
        drop(app.observe_hosted_terminals(vec![saved.clone()]));
        let card = cards_for(&app, saved.id)[0].id;
        app.cards
            .insert(card, CardRuntime::Failed("connection lost".into()));
        let mut replacement = saved.clone();
        replacement.continuity = TerminalContinuity::DetachedSameBoot {
            host_session_id: HostSessionId::new("replacement"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("replacement"),
        };
        let mut descriptor = crate::terminal::ipc::TerminalDescriptor::relaunchable(
            saved.id,
            saved.launch.clone(),
            None,
        );
        descriptor.session = replacement;
        drop(app.observe_hosted_descriptors(vec![descriptor.clone()]));
        assert!(matches!(app.cards[&card], CardRuntime::Failed(_)));
        assert_eq!(app.terminal_starts_in_flight(), 0);
        let mut unrelated = saved.clone();
        unrelated.launch.arguments.push("other".into());
        descriptor.upgrade_sources = vec![unrelated];
        drop(app.observe_hosted_descriptors(vec![descriptor.clone()]));
        assert_eq!(app.terminal_starts_in_flight(), 0);
        descriptor.upgrade_sources = vec![saved.clone()];
        descriptor.screen_lost_after_crash = true;
        drop(app.observe_hosted_descriptors(vec![descriptor.clone()]));
        assert!(matches!(app.cards[&card], CardRuntime::Loading));
        assert_eq!(app.terminal_starts_in_flight(), 1);
        assert!(
            app.status
                .as_ref()
                .is_some_and(|notice| notice.message.contains("Output from before"))
        );
        assert_eq!(cards_for(&app, saved.id).len(), 1);
        assert!(
            matches!(&app.card_state(card).unwrap().kind, CardKind::Terminal(session) if session == &saved),
            "the old receipt remains until successful attachment is persisted"
        );
        app.status = Some(TransientNotice::success(
            Raised::Background,
            "Keep this newer notice",
        ));
        drop(app.observe_hosted_descriptors(vec![descriptor]));
        assert_eq!(
            app.status.as_ref().unwrap().message,
            "Keep this newer notice"
        );
        assert_eq!(
            app.terminal_starts_in_flight(),
            1,
            "inventory replay cannot start another attachment"
        );
    }

    #[test]
    fn compact_replacement_observation_ignores_superseded_lineage_reads() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        register_worktrees(&mut app, &["/repo"]);
        let saved = hosted("/repo");
        drop(app.observe_hosted_terminals(vec![saved.clone()]));
        let card = cards_for(&app, saved.id)[0].id;
        app.cards
            .insert(card, CardRuntime::Failed("connection lost".into()));
        let mut descriptor = TerminalDescriptor::relaunchable(saved.id, saved.launch.clone(), None);
        descriptor.session.continuity = TerminalContinuity::DetachedSameBoot {
            host_session_id: HostSessionId::new("replacement"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("replacement"),
        };
        descriptor.lineage = Some(crate::terminal::ipc::TerminalLineage {
            token: uuid::Uuid::new_v4(),
            relaunched: true,
            digest: [0; 32],
        });
        drop(app.observe_hosted_descriptors(vec![descriptor.clone()]));
        assert!(app.terminal_adoption.relaunched.contains(&saved.id));
        assert_eq!(app.terminal_starts_in_flight(), 0);
        let original = app.terminal_adoption.pending_lineage[&saved.id];

        let mut delayed = descriptor.clone();
        delayed.upgrade_sources.push(saved.clone());
        descriptor.lineage.as_mut().unwrap().token = uuid::Uuid::new_v4();
        drop(app.observe_hosted_descriptors(vec![descriptor.clone()]));
        let next = app.terminal_adoption.pending_lineage[&saved.id];
        drop(app.observe_hosted_lineage_result(original, Ok(vec![delayed])));
        assert!(matches!(app.cards[&card], CardRuntime::Failed(_)));
        assert_eq!(app.terminal_adoption.pending_lineage[&saved.id], next);
        assert_eq!(app.terminal_starts_in_flight(), 0);

        drop(app.observe_hosted_snapshot(Vec::new()));
        let mut missing = descriptor.clone();
        missing.upgrade_sources.push(saved.clone());
        drop(app.observe_hosted_lineage_result(next, Ok(vec![missing])));
        assert!(matches!(app.cards[&card], CardRuntime::Failed(_)));
        assert!(
            !app.terminal_adoption
                .pending_lineage
                .contains_key(&saved.id)
        );

        drop(app.observe_hosted_snapshot(vec![descriptor.clone()]));
        let current = app.terminal_adoption.pending_lineage[&saved.id];
        descriptor.upgrade_sources.push(saved.clone());
        drop(app.observe_hosted_lineage_result(current, Ok(vec![descriptor])));
        assert!(
            !app.terminal_adoption
                .pending_lineage
                .contains_key(&saved.id)
        );
        assert!(matches!(app.cards[&card], CardRuntime::Loading));
        assert_eq!(app.terminal_starts_in_flight(), 1);
    }

    #[test]
    fn one_stale_allocation_leaves_other_observed_lineage_available() {
        let retired = hosted("/repo");
        let current = hosted("/repo");
        let queries = [&retired, &current].map(|source| {
            let row = TerminalDescriptor::relaunchable(source.id, source.launch.clone(), None);
            (row, vec![source.clone()])
        });
        let verified = read_observed_lineage(queries, |row, sources| {
            if row.session.id == retired.id {
                return Err(ControlError::Remote {
                    code: ProtocolErrorCode::NotAdmitted,
                    message: TERMINAL_INVENTORY_CHANGED.into(),
                    retryable: true,
                });
            }
            row.upgrade_sources = sources;
            Ok(())
        });
        assert_eq!(verified.len(), 1);
        assert_eq!(verified[0].upgrade_sources, vec![current]);
    }

    #[test]
    fn an_agent_descendant_is_claimed_by_its_saved_card() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let mut saved = hosted("/repo");
        saved.launch.program = "omp".into();
        saved.launch.arguments = vec![
            "--resume".into(),
            "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".into(),
        ];
        drop(app.observe_hosted_terminals(vec![saved.clone()]));

        let mut descendant = saved.clone();
        descendant.id = TerminalId::new();
        descendant.recovery_origin = Some(saved.id);
        descendant.continuity = TerminalContinuity::DetachedSameBoot {
            host_session_id: HostSessionId::new("replacement"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("replacement"),
        };
        assert!(!app.adoptable(&descendant));
        let card = cards_for(&app, saved.id)[0].id;
        drop(app.finish_terminal_start(card));
        let cards_before = app.durable.cards.len();
        drop(app.observe_hosted_terminals(vec![descendant.clone()]));
        assert_eq!(app.durable.cards.len(), cards_before);

        descendant.launch.arguments[1] = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb".into();
        assert!(app.adoptable(&descendant));
    }

    #[test]
    fn predecessor_linked_fresh_agent_and_hinted_shell_descendants_are_claimed() {
        let mut app = super::super::tests::context_inspector_test_app(false);

        // 1. Fresh unconfirmed agent CLI (same daemon and across restart).
        let mut fresh = hosted("/repo");
        fresh.launch.program = "claude".into();
        drop(app.observe_hosted_terminals(vec![fresh.clone()]));
        let fresh_card = cards_for(&app, fresh.id)[0].id;
        while app.terminal_start_in_flight(fresh_card) {
            drop(app.finish_terminal_start(fresh_card));
        }
        assert_eq!(app.terminal_starts_in_flight(), 0);
        let cards_before = app.durable.cards.len();

        let fresh_id = fresh.id;
        let mut linked_same_host = fresh;
        linked_same_host.id = TerminalId::new();
        linked_same_host.recovery_origin = Some(fresh_id);
        linked_same_host.predecessor = Some(fresh_id);
        assert!(!app.adoptable(&linked_same_host));

        let mut linked_picker = linked_same_host;
        linked_picker.id = TerminalId::new();
        linked_picker.launch.arguments = vec!["--resume".into()];
        linked_picker.continuity = TerminalContinuity::DetachedSameBoot {
            host_session_id: HostSessionId::new("replacement"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("replacement"),
        };
        assert!(!app.adoptable(&linked_picker));

        // Multi-hop forward link observed together does not duplicate cards.
        let mut hop_two = linked_picker.clone();
        hop_two.id = TerminalId::new();
        hop_two.predecessor = Some(linked_picker.id);
        drop(app.observe_hosted_terminals(vec![linked_picker.clone(), hop_two]));
        assert_eq!(app.durable.cards.len(), cards_before);

        // Unlinked or mismatched fresh agents are still not claimed.
        let mut unlinked = linked_picker.clone();
        unlinked.predecessor = None;
        assert!(app.adoptable(&unlinked));

        let mut mismatched = linked_picker;
        mismatched.launch.program = "codex".into();
        assert!(app.adoptable(&mismatched));

        // 2. Shell without resume_hint whose linked replacement gained a hint.
        let shell = hosted("/repo");
        let shell_id = shell.id;
        drop(app.observe_hosted_terminals(vec![shell.clone()]));
        let shell_card = cards_for(&app, shell_id)[0].id;
        while app.terminal_start_in_flight(shell_card) {
            drop(app.finish_terminal_start(shell_card));
        }
        assert_eq!(app.terminal_starts_in_flight(), 0);
        let cards_before = app.durable.cards.len();

        let mut observed_agent = shell.launch.clone();
        observed_agent.program = "claude".into();
        observed_agent.arguments = vec![
            "--resume".into(),
            "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".into(),
        ];
        let hint = crate::model::agent_recovery::hint_from_launch(&observed_agent).unwrap();

        let mut hinted_shell = shell;
        hinted_shell.id = TerminalId::new();
        hinted_shell.recovery_origin = Some(shell_id);
        hinted_shell.predecessor = Some(shell_id);
        hinted_shell.resume_hint = Some(hint);
        assert!(!app.adoptable(&hinted_shell));
        drop(app.observe_hosted_terminals(vec![hinted_shell.clone()]));
        assert_eq!(app.durable.cards.len(), cards_before);

        // Across a daemon restart: linked hinted shell is still claimed, while
        // an unlinked hinted shell on a different host proof reaches
        // `matches_recovery_descendant(..., false)` and is not claimed.
        hinted_shell.continuity = TerminalContinuity::DetachedSameBoot {
            host_session_id: HostSessionId::new("replacement"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("replacement"),
        };
        assert!(!app.adoptable(&hinted_shell));
        hinted_shell.predecessor = None;
        assert!(app.adoptable(&hinted_shell));
    }

    #[test]
    fn a_chat_with_a_retained_terminal_claims_its_live_descendant() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let mut saved = hosted("/repo");
        saved.launch.program = "claude".into();
        saved.launch.arguments = vec![
            "--resume".into(),
            "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".into(),
        ];
        drop(app.observe_hosted_terminals(vec![saved.clone()]));
        let card = cards_for(&app, saved.id)[0].id;
        app.card_state_mut(card).unwrap().kind = CardKind::Chat(crate::chat::Session {
            native_continuity: Default::default(),
            owned_codex_listener: None,
            id: TerminalId::new(),
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Claude,
                recipe: saved.launch.clone(),
                session_id: Some("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".into()),
                draft_model: None,
            },
            proof: None,
            terminal: Some(Box::new(saved.clone())),
        });
        let origin = saved.id;
        let mut descendant = saved;
        descendant.id = TerminalId::new();
        descendant.recovery_origin = Some(origin);
        descendant.continuity = TerminalContinuity::DetachedSameBoot {
            host_session_id: HostSessionId::new("replacement"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("replacement"),
        };
        assert!(!app.adoptable(&descendant));
    }

    #[test]
    fn an_observation_waits_for_an_outstanding_start_to_claim_its_identity() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        register_worktrees(&mut app, &["/repo"]);
        let _ = app.select_worktree("/repo".into(), false);
        let session = hosted("/repo");
        let card = CardId::new();
        app.begin_terminal_start(card);

        let _ = app.observe_hosted_terminals(vec![session.clone()]);
        assert!(cards_for(&app, session.id).is_empty());
        assert_eq!(app.terminal_adoption.pending_adoptions.len(), 1);

        let _ = app.finish_terminal_start(card);
        assert_eq!(cards_for(&app, session.id).len(), 1);
        assert!(app.terminal_adoption.pending_adoptions.is_empty());
    }

    #[test]
    fn an_exited_terminal_is_left_for_the_user_to_relaunch() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        register_worktrees(&mut app, &["/repo"]);
        let _ = app.select_worktree("/repo".into(), false);
        let mut session = hosted("/repo");
        session.continuity = TerminalContinuity::RelaunchAvailable {
            recipe: session.launch.clone(),
            last_exit: None,
        };

        let _ = app.observe_hosted_terminals(vec![session.clone()]);

        assert!(cards_for(&app, session.id).is_empty());
    }

    #[test]
    fn a_terminal_outside_every_worktree_is_not_filed_under_the_project_in_view() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        register_worktrees(&mut app, &["/repo", "/repo/worktree"]);
        let _ = app.select_worktree("/repo".into(), false);
        let session = hosted("/tmp/elsewhere");

        let _ = app.observe_hosted_terminals(vec![session.clone()]);

        let adopted = cards_for(&app, session.id);
        assert_eq!(adopted.len(), 1);
        let card = adopted[0].id;
        assert!(!app.durable.card_scopes.contains_key(&card));
        assert!(!app.workspace.order().any(|shown| shown == card));
        let _ = app.refresh_sidebar_worktree_panes();
        assert_eq!(
            app.sidebar_model
                .other_folders
                .iter()
                .map(|row| row.id)
                .collect::<Vec<_>>(),
            [card]
        );
        // Its row leads to it, and the project keeps what it had.
        let _ = app.select_worktree("/tmp/elsewhere".into(), false);
        assert!(app.workspace.order().any(|shown| shown == card));
        let _ = app.select_worktree("/repo".into(), false);
        assert!(!app.workspace.order().any(|shown| shown == card));
    }

    /// The Attention list leaves a quiet pane out, and one outside every
    /// project has no other row to go to: the whole list shows it.
    #[test]
    fn revealing_a_quiet_pane_outside_every_project_shows_the_whole_list() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        register_worktrees(&mut app, &["/repo"]);
        let session = hosted("/tmp/elsewhere");
        let _ = app.observe_hosted_terminals(vec![session.clone()]);
        let card = cards_for(&app, session.id)[0].id;
        let row = sidebar::SelectionRow::Card(card);
        let _ = app.refresh_sidebar_worktree_panes();
        app.sidebar_state.apply(&sidebar::SidebarAction::SetFilter(
            sidebar::SidebarFilter::Attention,
        ));
        assert!(!app.visible_sidebar_rows().contains(&row));

        assert_eq!(app.reveal_card_row(card), Some(row));

        assert_eq!(app.sidebar_state.filter(), sidebar::SidebarFilter::All);
        assert!(app.visible_sidebar_rows().contains(&row));
    }

    #[test]
    fn a_terminal_whose_folder_was_deleted_still_opens() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        register_worktrees(&mut app, &["/repo"]);
        let _ = app.select_worktree("/repo".into(), false);
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().canonicalize().unwrap();
        let session = hosted(path.to_str().unwrap());
        let _ = app.observe_hosted_terminals(vec![session.clone()]);
        folder.close().unwrap();
        let leases = tempfile::tempdir().unwrap();
        app.worktree_protections
            .use_fixture_runtime(leases.path().into());

        let _ = app.select_worktree(path, false);

        let card = cards_for(&app, session.id)[0].id;
        assert!(app.workspace.order().any(|shown| shown == card));
    }

    /// Every window adopts a CLI-started terminal from the daemon's inventory
    /// on its own, and a worktree's view takes no new pane, so the adopted
    /// card stays in this window. Its absence from that view is no news: it
    /// raised a warning about other windows while it was the only one (#5832).
    #[test]
    fn an_adopted_terminal_stays_in_this_window_without_a_notice() {
        use crate::app::workspace_model_sync::{ModelUpdate, test_model_channel};
        use crate::workspace_model::{
            ModelEdit, WorkspaceModel,
            views::{Change, View},
        };

        let mut app = super::super::tests::context_inspector_test_app(false);
        register_worktrees(&mut app, &["/repo"]);
        let _ = app.select_worktree("/repo".into(), false);
        let scope = app
            .worktree_view_scope(Path::new("/repo"))
            .expect("the worktree has a view");
        let mut model = WorkspaceModel {
            identity: uuid::Uuid::new_v4(),
            sequence: 1,
            views: vec![View {
                revision: 1,
                ..View::empty(scope.clone())
            }],
            ..Default::default()
        };
        assert!(app.install_workspace_model_snapshot(model.clone()));
        app.shared_views.initialize(scope.clone(), Vec::new());
        let (sender, published) = test_model_channel();
        app.workspace_model_tx = sender;
        app.status = None;
        let session = hosted("/repo/src");

        drop(app.observe_hosted_terminals(vec![session.clone()]));
        let card = cards_for(&app, session.id)[0].id;
        let mut inserted = false;
        for _ in 0..2 {
            app.publish_view_changes();
            // The registry refuses a new pane in a worktree's view, as the
            // daemon does with `WORKTREE_VIEW_CLOSED`.
            let refused = std::iter::from_fn(|| published.try_recv_request().ok())
                .filter_map(|request| match request.edit {
                    ModelEdit::ChangeView {
                        scope,
                        operation,
                        change: Change::Insert { pane, .. },
                        ..
                    } if pane.id == card => Some((scope, operation)),
                    _ => None,
                })
                .collect::<Vec<_>>();
            inserted |= !refused.is_empty();
            for (scope, operation) in refused {
                drop(app.apply_workspace_model_update(ModelUpdate::ViewRefused {
                    scope,
                    operation,
                    error: "A worktree's panes now open in its channel; open the worktree again to work there".into(),
                }));
            }
            // Another window's edit moves the view on without this pane.
            model.sequence += 1;
            model.views[0].revision += 1;
            drop(app.apply_workspace_model_update(ModelUpdate::Read(model.clone())));
        }

        assert_eq!(
            app.status.as_ref().map(|notice| &notice.message),
            None,
            "a lone window has nothing to be warned about"
        );
        assert!(
            !inserted,
            "no window publishes a terminal every window adopts"
        );
        assert!(app.card_state(card).unwrap().existence.is_open());
        assert!(
            app.durable.local_only_cards.contains(&card),
            "it stays this window's across a restart"
        );
    }

    #[test]
    fn new_terminal_from_an_adopted_terminal_opens_in_its_project_channel() {
        use crate::app::workspace_model_sync::test_model_channel;
        use crate::workspace_model::{
            ModelEdit, WorkspaceModel,
            views::{Change, Scope, View},
        };

        let temp = tempfile::tempdir().unwrap();
        let repo = std::fs::canonicalize(temp.path()).unwrap();
        let repo_str = repo.to_string_lossy().into_owned();

        let mut app = super::super::tests::context_inspector_test_app(false);
        register_worktrees(&mut app, &[&repo_str]);
        let scope = app
            .worktree_view_scope(&repo)
            .expect("the worktree has a view");
        let model = WorkspaceModel {
            identity: uuid::Uuid::new_v4(),
            sequence: 1,
            views: vec![View {
                revision: 1,
                ..View::empty(scope.clone())
            }],
            ..Default::default()
        };
        assert!(app.install_workspace_model_snapshot(model));
        app.shared_views.initialize(scope, Vec::new());
        let (sender, published) = test_model_channel();
        app.workspace_model_tx = sender;
        app.status = None;

        // Adopt an externally spawned terminal in the project and open it from
        // the sidebar, which places the window on the project's legacy strip.
        let session = hosted(&repo_str);
        drop(app.observe_hosted_terminals(vec![session.clone()]));
        let adopted_card = cards_for(&app, session.id)[0].id;
        drop(app.focus_attention_card(adopted_card));
        assert_eq!(app.durable.active_channel, None);
        assert_eq!(app.active_workspace.as_deref(), Some(repo.as_path()));
        assert_eq!(app.workspace.focused(), Some(adopted_card));

        // Pressing Ctrl+Shift+T (NewTerminal) must move into the project's
        // channel rather than inserting into the closed Scope::Worktree strip.
        drop(app.update(Message::NewTerminal));
        let channel_id = app
            .durable
            .active_channel
            .expect("NewTerminal enters a channel for the project");
        let new_card = app
            .workspace
            .focused()
            .expect("the new terminal is focused");
        assert_ne!(new_card, adopted_card);
        assert!(
            app.durable
                .channels
                .iter()
                .any(|channel| channel.id == channel_id && channel.cards.contains(&new_card)),
            "the new terminal belongs to the active channel"
        );
        assert!(
            !matches!(app.cards.get(&new_card), Some(CardRuntime::Failed(_))),
            "the new terminal did not fail"
        );
        // It opens beside the adopted one, which stays on screen as it was.
        assert_eq!(
            app.workspace.order().collect::<Vec<_>>(),
            [adopted_card, new_card]
        );
        assert_eq!(card_terminal(&app, adopted_card), session.id);
        assert!(app.durable.local_only_cards.contains(&adopted_card));

        app.publish_view_changes();
        let edits: Vec<_> = std::iter::from_fn(|| published.try_recv_request().ok())
            .map(|request| request.edit)
            .collect();
        assert!(
            !edits.iter().any(|edit| matches!(
                edit,
                ModelEdit::ChangeView {
                    scope: Scope::Worktree { .. },
                    change: Change::Insert { pane, .. },
                    ..
                } if pane.id == new_card
            )),
            "new terminal must never be inserted into a closed worktree view: {edits:?}"
        );
    }

    fn card_terminal(app: &Cagents, card: CardId) -> TerminalId {
        match &app.card_state(card).expect("card exists").kind {
            CardKind::Terminal(session) => session.id,
            _ => panic!("adopted card is a terminal"),
        }
    }
}

#[cfg(test)]
mod state_tests {
    use super::*;

    #[test]
    fn state_counts_in_flight_starts_and_relaunched_ids() {
        let (wake_tx, wake_rx) = async_channel::unbounded();
        let (_, hosted_rx) = async_channel::unbounded();
        let mut state = State::new(wake_tx, wake_rx, hosted_rx);
        let first = CardId::new();
        let second = CardId::new();
        let terminal = TerminalId::new();

        assert_eq!(state.starts_in_flight(), 0);
        assert!(!state.start_in_flight(first));

        state.begin_start(first);
        state.begin_start(first);
        state.begin_start(second);
        assert_eq!(state.starts_in_flight(), 3);
        assert!(state.start_in_flight(first));
        assert!(state.start_in_flight(second));

        assert_eq!(state.finish_start(first), 2);
        assert!(state.start_in_flight(first));
        assert_eq!(state.finish_start(first), 1);
        assert!(!state.start_in_flight(first));
        assert_eq!(state.finish_start(second), 0);
        assert_eq!(state.finish_start(second), 0);

        state.set_relaunched(terminal, true);
        assert!(state.relaunched.contains(&terminal));
        state.set_relaunched(terminal, false);
        assert!(!state.relaunched.contains(&terminal));
    }
}
