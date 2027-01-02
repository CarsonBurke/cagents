//! Card presence/residency, chrome/title projection, failure recovery, and terminal teardown for [`Cagents`].

use super::terminal_ui::ProgramExit;
use super::*;
use cosmic::app::Task;

/// A card that wears chrome, and where it is listed.
struct Worn<'a> {
    card: &'a CardState,
    /// The first channel holding it, for where it works.
    home: Option<&'a crate::model::ProjectChannel>,
    /// The first titled channel holding it, as `card_display_title` finds it.
    titled: Option<&'a crate::model::ProjectChannel>,
}

/// What a managed pane is titled before the daemon says what to call its
/// agent, and its bot's.
pub(super) const UNLABELLED_AGENTS: [&str; 2] = ["Agent", "Automation"];

impl Cagents {
    /// A card kind's names and mark, with the Automations pane named for the
    /// commands it shows while it shows them.
    pub(super) fn card_labels(&self, kind: Option<&CardKind>) -> CardLabels {
        match kind {
            Some(CardKind::Automations) if self.automation_ui.shows_commands() => CardLabels {
                type_label: "Commands",
                icon: Icon::Command,
                starting: "Loading commands…",
                unavailable: "Commands unavailable",
            },
            Some(CardKind::Settings) if self.project_page.project().is_some() => CardLabels {
                type_label: "Project",
                icon: Icon::Folder,
                starting: "Loading project…",
                unavailable: "Project unavailable",
            },
            _ => card_kind_labels(kind),
        }
    }

    pub(super) fn card_state(&self, id: CardId) -> Option<&CardState> {
        self.card_index(id)
            .and_then(|index| self.durable.cards.get(index))
            .or_else(|| self.quick_chat.card(id))
            .or_else(|| self.page_boxes.card(id))
    }

    pub(super) fn card_index(&self, id: CardId) -> Option<usize> {
        self.card_indices.position(&self.durable.cards, id)
    }

    /// Copy-on-write access; callers must confirm a change is needed first, as
    /// this clones the workspace while the writer thread holds the last snapshot.
    pub(super) fn card_state_mut(&mut self, id: CardId) -> Option<&mut CardState> {
        let Some(index) = self.card_index(id) else {
            return self
                .quick_chat
                .card_mut(id)
                .or_else(|| self.page_boxes.card_mut(id));
        };
        Arc::make_mut(&mut self.durable).cards.get_mut(index)
    }

    pub(super) fn presence(&self, id: CardId) -> &PanePresence {
        self.presence.get(&id).unwrap_or(&PanePresence::ABSENT)
    }

    pub(super) fn exposure(&self, id: CardId) -> Exposure {
        self.presence(id).exposure
    }

    pub(super) fn residency(&self, id: CardId) -> &Residency {
        &self.presence(id).residency
    }

    /// Records where a card of this workspace is on screen. A card the
    /// workspace does not hold has no presence to record.
    pub(super) fn set_exposure(&mut self, id: CardId, exposure: Exposure) {
        if let Some(presence) = self.presence_mut(id) {
            presence.exposure = exposure;
        }
    }

    /// Records what a card's runtime holds, as [`Self::set_exposure`] does.
    pub(super) fn set_residency(&mut self, id: CardId, residency: Residency) {
        if let Some(presence) = self.presence_mut(id) {
            presence.residency = residency;
        }
    }

    pub(super) fn set_presence(&mut self, id: CardId, exposure: Exposure, residency: Residency) {
        if let Some(presence) = self.presence_mut(id) {
            *presence = PanePresence {
                exposure,
                residency,
            };
        }
    }

    /// Places a card the workspace now holds and hands its runtime to the
    /// lifecycle, which decides from here on what it keeps.
    pub(super) fn register_presence(
        &mut self,
        id: CardId,
        exposure: Exposure,
        residency: Residency,
    ) {
        self.set_presence(id, exposure, residency.clone());
        self.lifecycle
            .register(id, exposure, residency, Instant::now());
    }

    pub(super) fn presence_mut(&mut self, id: CardId) -> Option<&mut PanePresence> {
        self.card_index(id)?;
        Some(self.presence.entry(id).or_default())
    }

    /// The terminal a card shows, once the card is not in the middle of
    /// starting one.
    ///
    /// A relaunch carries the previous exit forward as metadata, so between
    /// pressing Restart and the daemon answering the session still reads as
    /// ended. Hydration is what tells the two apart.
    pub(super) fn settled_terminal(&self, id: CardId) -> Option<&TerminalSession> {
        if matches!(self.residency(id), Residency::Hydrating { .. }) {
            return None;
        }
        match &self.card_state(id)?.kind {
            CardKind::Terminal(session) => Some(session),
            _ => None,
        }
    }

    /// Whether an open terminal card starts revealed, or `None` for any other
    /// card.
    pub(super) fn terminal_start_visibility(&self, id: CardId) -> Option<bool> {
        self.card_state(id)
            .filter(|state| state.existence.is_open())
            .filter(|state| matches!(&state.kind, CardKind::Terminal(_)))
            .map(|_| self.exposure(id) == Exposure::Visible)
    }

    pub(super) fn completed_terminal(&self, id: CardId) -> Option<&TerminalSession> {
        self.settled_terminal(id)
            .filter(|session| terminal_completed(session))
    }

    pub(super) fn ended_terminal(&self, id: CardId) -> Option<&TerminalSession> {
        self.settled_terminal(id)
            .filter(|session| terminal_ended(session))
    }

    /// Whether something the terminal's program started still runs after it.
    pub(super) fn program_left_something_running(&self, id: CardId) -> bool {
        self.terminal_ui
            .left_running
            .get(&id)
            .is_some_and(|worker| self.terminal_runs_worker(id, *worker))
    }

    fn terminal_runs_worker(&self, id: CardId, worker: Option<uuid::Uuid>) -> bool {
        matches!(
            self.cards.get(&id),
            Some(CardRuntime::Terminal(handle)) if handle.execution_instance() == worker
        )
    }

    /// Records that a terminal's program ended, and looks a moment later at
    /// whether the terminal has: an ordinary end completes it meanwhile.
    pub(super) fn terminal_program_exited(
        &mut self,
        id: CardId,
        worker: Option<uuid::Uuid>,
    ) -> Task<Message> {
        self.terminal_ui.program_exits.insert(
            id,
            ProgramExit {
                worker,
                left: false,
            },
        );
        terminal_end_ui::look_after_exit(id, worker)
    }

    /// Records that a terminal's program left the terminal to something it
    /// started, unless the terminal has ended or been replaced since.
    pub(super) fn terminal_outlived_program(&mut self, id: CardId, worker: Option<uuid::Uuid>) {
        if let Some(exit) = self.terminal_ui.program_exits.get_mut(&id)
            && exit.worker == worker
        {
            exit.left = true;
        }
    }

    /// Whether something the terminal's program started still runs, or still
    /// uses the terminal, after it.
    pub(super) fn program_left_terminal(&self, id: CardId) -> bool {
        self.program_left_something_running(id)
            || self
                .terminal_ui
                .program_exits
                .get(&id)
                .is_some_and(|exit| exit.left && self.terminal_runs_worker(id, exit.worker))
    }

    /// A terminal whose program finished while something it started still runs.
    /// Its end is recorded, and a restart offered, once that has ended too. The
    /// end of a program that failed is recorded at once.
    pub(super) fn terminal_left_running(&self, id: CardId) -> Option<&TerminalSession> {
        self.settled_terminal(id)
            .filter(|session| !terminal_ended(session))
            .filter(|_| self.program_left_terminal(id))
    }

    /// Whether a program is there to take what is typed or pasted.
    pub(super) fn terminal_takes_input(&self, id: CardId) -> bool {
        self.ended_terminal(id).is_none()
            && !self.program_left_something_running(id)
            && !self.terminal_close_pending(id)
    }

    /// Renames a card to the title its own runtime reported, and answers whether
    /// the durable state changed.
    ///
    /// A shell that emits a bare `OSC 0` or a page with no `<title>` reports an
    /// empty string, and a title of nothing but formatting normalises to one.
    /// Storing it would blank the card header, the card's accessible name and
    /// the window title all at once, so the card keeps the name it already had.
    ///
    /// A sign-in, an install and a clone keep the name they were opened with,
    /// which says what they are for; what runs there would only name itself,
    /// or the shell it was started from, and a folder.
    pub(super) fn apply_reported_title(&mut self, id: CardId, title: String) -> bool {
        if self.card_signs_in_to(id).is_some()
            || self.shared_views.reopening.is_some()
            || self.card_state(id).is_some_and(|card| {
                matches!(&card.kind, CardKind::Terminal(session) if runs_errand(&session.launch))
            })
        {
            return false;
        }
        let labelled = self
            .card_state(id)
            .is_some_and(|card| self.managed_agent_title(card).is_some());
        if labelled && !self.agent_takes_titles(id) {
            return false;
        }
        let Some(title) = normalize_card_name(&title) else {
            return false;
        };
        // A named card keeps its own title current beneath the name, which
        // clearing the name shows. An agent's chat shows more than its own.
        if self.given_pane_name(id).is_none() && !labelled {
            let presentation = self
                .card_state(id)
                .map_or(title.as_str(), |card| {
                    browser_host::presentation_title(&card.kind, &title)
                })
                .to_owned();
            let _ = self.workspace.rename_card(id, presentation);
        }
        if self
            .card_state(id)
            .is_some_and(|state| state.title != title)
            && let Some(state) = self.card_state_mut(id)
        {
            state.title = title;
            if labelled {
                self.sync_agent_chat_titles();
                if let Some(card) = self.card_state(id) {
                    let presentation = self.card_display_title(card).to_owned();
                    let _ = self.workspace.rename_card(id, presentation);
                }
            }
            return true;
        }
        false
    }

    /// Whether what the agent of pane `id` is called changes with its
    /// conversation's title. A bot's chat is told from others by its bot, and
    /// a terminal's title is its program's.
    fn agent_takes_titles(&self, id: CardId) -> bool {
        let agent = crate::model::AgentId::from_uuid(id.as_uuid());
        let mut agents = self.workspace_model.agents.iter();
        self.card_state(id)
            .is_some_and(|card| matches!(card.kind, CardKind::Chat(_)))
            && agents
                .find(|known| known.id == agent)
                .is_none_or(|known| !known.runs_for_bot())
    }

    /// Makes what each agent's chat is called again where its label or its
    /// conversation's title changed, for those [`Self::agent_takes_titles`]
    /// tells of.
    pub(super) fn sync_agent_chat_titles(&mut self) {
        use crate::workspace_model::is_unnamed_chat;
        let mut changed = Vec::new();
        for agent in &self.workspace_model.agents {
            if agent.runs_for_bot() {
                continue;
            }
            let id = CardId::from_uuid(agent.id.as_uuid());
            let Some(card) = self.card_state(id) else {
                continue;
            };
            let CardKind::Chat(session) = &card.kind else {
                continue;
            };
            let Some(label) = self.chrome_ui.agent_labels.get(&agent.id) else {
                continue;
            };
            let own = card.title.as_str();
            let made = self.chrome_ui.agent_chat_titles.get(&id);
            if made.is_some_and(|made| made.label == *label && made.own == own) {
                continue;
            }
            let conversation = Some(own).filter(|own| {
                !UNLABELLED_AGENTS.contains(own) && !is_unnamed_chat(own, session.launch.provider)
            });
            let title =
                crate::agent_execution::agent_title(agent.name.as_deref(), label, conversation);
            changed.push((
                id,
                super::chrome_ui::AgentChatTitle {
                    label: label.to_owned(),
                    own: own.to_owned(),
                    title: title.into_owned(),
                },
            ));
        }
        self.chrome_ui.agent_chat_titles.extend(changed);
    }

    pub(super) fn index_cards(&mut self) {
        if self.card_indices.rebuild(&self.durable.cards) {
            #[cfg(test)]
            terminal_output_tests::record_card_index();
            self.presence
                .retain(|id, _| self.card_indices.positions.contains_key(id));
        }
    }

    /// Whether a closed card other than `card` shows `terminal`.
    pub(super) fn closed_terminal_elsewhere(&self, card: CardId, terminal: TerminalId) -> bool {
        self.card_indices
            .closed_terminal_elsewhere(&self.durable.cards, card, terminal)
    }

    /// Rebuilds everything the workspace derives for the sidebar, the panes'
    /// chrome and inspectors, source control and worktree protection, from
    /// the state as it now stands. This is the `Full` projection, which every
    /// narrower one must agree with.
    pub(super) fn project_workspace(&mut self, reconcile_row_selection: bool) -> Task<Message> {
        self.note_chat_readings();
        projection_stage!("sidebar_selection", self.synchronize_sidebar_selection());
        projection_stage!(
            "sidebar_channels",
            self.refresh_sidebar_channels_for_project()
        );
        projection_stage!("decision_inbox", self.sync_decision_inbox_summary());
        projection_stage!(
            "retained_attention",
            self.sidebar_state
                .prune_retained_attention(&self.sidebar_model)
        );
        if reconcile_row_selection {
            projection_stage!("row_selection", self.prune_sidebar_row_selection());
        }
        let worktree_owners =
            projection_stage!("worktree_panes", self.refresh_sidebar_worktree_panes());
        let protections =
            projection_stage!("worktree_protections", self.sync_worktree_protections());
        projection_stage!("candidates_pane", self.refresh_candidates_pane());
        // Ahead of the rebind, which pins what the inspector drawing source
        // control chose: a pane that has just arrived, closed or taken focus
        // must not show the last binding for a frame.
        projection_stage!("pane_inspectors", self.sync_pane_inspectors());
        projection_stage!("pull_request_inspector", self.sync_pull_request_inspector());
        let source_control = self.project_source_control();
        // `view` cannot rebuild the chrome cache itself, so refresh it here.
        let chrome = projection_stage!("chrome", self.sync_chrome());
        // The open palette lists panes by their chrome's titles.
        projection_stage!("palette", self.refresh_palette());
        let terminal_probes =
            projection_stage!("transcript_probes", self.terminal_transcript_probes());
        // Another project shown, or a review or the workspace switcher closed.
        let approval =
            projection_stage!("automation_requests", self.read_owed_automation_requests());
        Task::batch([
            protections,
            worktree_owners,
            source_control,
            chrome,
            terminal_probes,
            approval,
        ])
    }

    /// Binds the Changes and Files panel to the work it is to show, starts
    /// what its rows still have to read, and has Git watch for the rest.
    /// No other stage of the full projection reads the panel's rows.
    pub(super) fn project_source_control(&mut self) -> Task<Message> {
        let binding = projection_stage!("source_control", self.rebind_source_control());
        // Interest follows the new binding and its reset section disclosures.
        let git = projection_stage!("git_interest", self.refresh_git_interest());
        if let Some(source) = self.sidebar_model.source_control.as_ref() {
            let selected = self
                .workspace
                .focused()
                .and_then(|card| match self.cards.get(&card) {
                    Some(CardRuntime::Repository(runtime))
                        if runtime.descriptor.worktree == source.key.canonical_path =>
                    {
                        runtime.selected_path().map(|path| {
                            (
                                path,
                                runtime.shows_diff().then(|| runtime.selected_diff_basis()),
                            )
                        })
                    }
                    _ => None,
                });
            self.sidebar_state.select_file(&source.key, selected);
        }
        Task::batch([binding, git])
    }

    /// Builds chrome for cards that appeared or were renamed, drops entries for
    /// cards that closed or the workspace no longer holds, and renames the
    /// window. It visits only cards that wear chrome (`wears_chrome`), so it
    /// costs what the window can show rather than every card it ever held.
    pub(super) fn sync_chrome(&mut self) -> Task<Message> {
        let _timing = reconciliation_timing::measure(reconciliation_timing::Stage::Chrome);
        #[cfg(test)]
        terminal_output_tests::record_chrome();
        self.follow_hovered_tab();
        self.terminal_ui
            .retain_cards(|card| self.cards.contains_key(card));
        self.index_cards();
        self.sync_agent_chat_titles();
        if self.chrome_ui.terminal_ordinals_revision
            != Some(self.durable.cards.structural_revision())
        {
            self.sync_terminal_ordinals();
        }
        let held_closed = self.closed_cards_on_the_strip();
        // One pass over the channels, which list closed cards too, rather than
        // one scan of them per card.
        let mut worn: Vec<Worn> = self
            .durable
            .cards
            .iter()
            .filter(|card| Self::wears_chrome(card, &held_closed))
            .map(|card| Worn {
                card,
                home: None,
                titled: None,
            })
            .collect();
        let places: HashMap<CardId, usize> = worn
            .iter()
            .enumerate()
            .map(|(place, worn)| (worn.card.id, place))
            .collect();
        for channel in &self.durable.channels {
            for card in &channel.cards {
                let Some(worn) = places.get(card).map(|place| &mut worn[*place]) else {
                    continue;
                };
                worn.home.get_or_insert(channel);
                if !channel.title.is_empty() {
                    worn.titled.get_or_insert(channel);
                }
            }
        }
        // Which tabs show their numbers, before any is dressed.
        let (terminal_titles, chat_names) = {
            let roots = self.lazy_worktree_roots();
            let mut titles = HashMap::new();
            let mut names = HashMap::new();
            for Worn { card, home, titled } in &worn {
                if let Some(title) =
                    self.terminal_tab_title(card, &held_closed, &roots, home.is_some())
                {
                    titles.insert(card.id, title);
                } else if let Some(name) =
                    self.chat_name_beside_others(card, *titled, *home, &held_closed, &roots)
                {
                    names.insert(card.id, name);
                }
            }
            (titles, names)
        };
        self.chrome_ui.terminal_titles = terminal_titles;
        self.chrome_ui.find_ambiguous_terminals();
        self.chrome_ui.chat_names.replace(chat_names);
        let positions = &self.card_indices.positions;
        let renumbered = self
            .chrome_ui
            .chat_names
            .renumber(|id| positions.get(id).copied().unwrap_or(usize::MAX));
        let mut presentation_updates = Vec::new();
        let dressed = worn.len();
        for Worn { card, home, titled } in worn {
            let (chrome, title) = self.project_card_chrome(card, titled, home);
            if let Some(chrome) = chrome {
                self.card_chrome.insert(card.id, chrome);
            }
            if let Some(title) = title {
                presentation_updates.push((card.id, title));
            }
        }
        for (id, title) in presentation_updates {
            let _ = self.workspace.rename_card(id, title);
        }
        // Every card that wears chrome now has an entry, so any other entry is
        // for a card that closed or left the workspace.
        if self.card_chrome.len() != dressed {
            let durable = &self.durable;
            let indices = &self.card_indices.positions;
            self.card_chrome.retain(|id, _| {
                indices
                    .get(id)
                    .and_then(|index| durable.cards.get(*index))
                    .is_some_and(|card| Self::wears_chrome(card, &held_closed))
            });
        }
        if renumbered {
            // A chat outside every channel has a sidebar row, named as its tab.
            self.refresh_attention_card_rows();
        }
        // After the titles above, which set the width a renewed hold takes.
        self.refresh_tabs_hold();
        // The tools the title bar shows follow the panes, and so does whether
        // they all fit.
        Task::batch([self.reconcile_overflow_popup(), self.sync_window_title()])
    }

    pub(super) fn sync_terminal_ordinals(&mut self) {
        if self.durable.cards.iter().any(|card| {
            matches!(card.kind, CardKind::Terminal(_))
                && !self.chrome_ui.terminal_ordinals.contains_key(&card.id)
        }) {
            // A long-lived workspace has a terminal here for each one ever
            // closed, so their folders are looked up in one index.
            let terminals: Vec<(CardId, Option<u32>, PathBuf)> = {
                let roots = self.lazy_worktree_roots();
                self.durable
                    .cards
                    .iter()
                    .filter_map(|card| {
                        let ordinal = self.chrome_ui.terminal_ordinals.get(&card.id).copied();
                        if ordinal.is_none() && !matches!(card.kind, CardKind::Terminal(_)) {
                            return None;
                        }
                        let scope = self
                            .unchanneled_card_worktree_indexed(card, &roots)
                            .map(Path::to_owned)
                            .unwrap_or_default();
                        Some((card.id, ordinal, scope))
                    })
                    .collect()
            };
            let next_ordinals = &mut self.chrome_ui.terminal_next_ordinals;
            // Moved worktrees keep their pane numbers. Seed the counters from
            // the current scopes before assigning numbers in saved order.
            for (_, ordinal, scope) in &terminals {
                if let Some(ordinal) = *ordinal {
                    let next = next_ordinals.entry(scope.clone()).or_default();
                    *next = (*next).max(ordinal);
                }
            }
            for (card, ordinal, scope) in terminals {
                if ordinal.is_none() {
                    let next = next_ordinals.entry(scope).or_default();
                    *next += 1;
                    self.chrome_ui.terminal_ordinals.insert(card, *next);
                }
            }
        }
        // Closed cards keep their numbers until they leave the saved list.
        self.chrome_ui
            .terminal_ordinals
            .retain(|id, _| self.card_indices.positions.contains_key(id));
        self.chrome_ui.terminal_ordinals_revision = Some(self.durable.cards.structural_revision());
    }

    /// Whether `card` gets chrome, the tab, title and accessible names drawn
    /// for a pane. A closed card is drawn nowhere, and a long-lived workspace
    /// holds far more closed cards than open ones, so they get none unless
    /// the workspace strip still holds one (`held_closed`). A scoped update
    /// that drops such a card from the strip without naming it leaves its
    /// chrome until the next full projection, which the projection oracle
    /// would report; none does, as the strip lets a pane go before its card
    /// closes.
    pub(super) fn wears_chrome(card: &CardState, held_closed: &[CardId]) -> bool {
        !matches!(card.existence, Existence::Closed { .. }) || held_closed.contains(&card.id)
    }

    /// Closed durable cards the workspace strip still holds. The strip is
    /// rebuilt from open cards and a close leaves it before the card closes,
    /// so this is normally empty; it keeps chrome for anything that does not.
    pub(super) fn closed_cards_on_the_strip(&self) -> Vec<CardId> {
        self.workspace
            .order()
            .filter(|id| {
                self.card_state(*id)
                    .is_some_and(|card| matches!(card.existence, Existence::Closed { .. }))
            })
            .collect()
    }

    /// Both projection paths share title precedence, caching, accessibility and
    /// terminal presentation. Only the set of cards to visit differs.
    pub(super) fn project_card_chrome(
        &self,
        card: &CardState,
        channel: Option<&crate::model::ProjectChannel>,
        home: Option<&crate::model::ProjectChannel>,
    ) -> (Option<CardChrome>, Option<String>) {
        #[cfg(test)]
        if !projection_oracle::verifying() {
            self.shared_views
                .chrome_cards_visited
                .set(self.shared_views.chrome_cards_visited.get() + 1);
        }
        let type_label = self.card_labels(Some(&card.kind)).type_label;
        // A terminal's title was resolved for this projection already.
        let reported = self
            .chrome_ui
            .terminal_titles
            .get(&card.id)
            .map(|title| title.reported.as_str());
        let mut number = None;
        let title = self.repository_chrome_with(card, || {
            reported.unwrap_or_else(|| {
                let name = self
                    .card_display_title_in_channel(card, || self.leading_channel(card, channel));
                number = self.chrome_ui.chat_names.suffix(card.id, name);
                name
            })
        });
        // The strip names each card as its tab does, given name included.
        let presentation = if self
            .workspace
            .card(card.id)
            .is_some_and(|pane| pane.accessible_name != title)
        {
            Some(title.to_string())
        } else {
            None
        };
        let caption_source = self.card_caption_source(card);
        let works_in = self.pane_works_elsewhere(card, home);
        #[cfg(target_os = "linux")]
        let page = self.page_title(card);
        #[cfg(not(target_os = "linux"))]
        let page = None;
        let chrome = if self.card_chrome.get(&card.id).is_none_or(|chrome| {
            !chrome.describes(
                type_label,
                &title,
                page,
                &caption_source,
                works_in.as_deref(),
            )
        }) {
            let caption = caption_source.caption();
            let mut chrome = CardChrome::new(card.id, type_label, &title, &caption)
                .with_page_title(page)
                .with_caption_source(caption_source.into_owned())
                .with_works_in(works_in);
            if let CardKind::Terminal(session) = &card.kind
                && self.given_pane_name(card.id).is_none()
                && self.chrome_ui.terminal_ordinals.contains_key(&card.id)
            {
                let ordinal = self.shown_terminal_ordinal(card.id);
                chrome.number_suffix = ordinal.map(|ordinal| format!(" ({ordinal})"));
                let reported = reported.unwrap_or_else(|| self.card_display_title(card));
                let directory = self
                    .terminal_ui
                    .working_directories
                    .get(&card.id)
                    .unwrap_or(&session.launch.working_directory);
                chrome.terminal_title_source = Some(TerminalTitleSource {
                    reported: reported.to_owned(),
                    directory: directory.clone(),
                    program: session.launch.program.clone(),
                    ordinal,
                    fallback: TerminalTitleSource::fallback(reported),
                });
            } else if matches!(card.kind, CardKind::Chat(_)) {
                chrome.number_suffix = number.map(str::to_owned);
            }
            Some(chrome)
        } else {
            None
        };
        (chrome, presentation)
    }

    pub(super) fn install_card_chrome(
        &mut self,
        updates: Vec<(CardId, (Option<CardChrome>, Option<String>))>,
    ) {
        for (id, (chrome, title)) in updates {
            if let Some(chrome) = chrome {
                self.card_chrome.insert(id, chrome);
            }
            if let Some(title) = title {
                let _ = self.workspace.rename_card(id, title);
            }
        }
    }

    pub(super) fn sync_scoped_chrome(&mut self, cards: &[CardId]) -> Task<Message> {
        self.index_cards();
        self.sync_agent_chat_titles();
        let held_closed = self.closed_cards_on_the_strip();
        // Missing chrome or ordinals can mean this is the first projection
        // after restoration. Reconcile the full set before assigning numbers.
        let mut needs_full_chrome = false;
        for id in cards {
            let Some(card) = self.card_state(*id) else {
                needs_full_chrome = true;
                continue;
            };
            if matches!(card.kind, CardKind::Terminal(_))
                && !self.chrome_ui.terminal_ordinals.contains_key(id)
            {
                debug_assert_ne!(
                    self.chrome_ui.terminal_ordinals_revision,
                    Some(self.durable.cards.structural_revision()),
                    "current ordinals cover every saved terminal"
                );
                return self.sync_chrome();
            }
            needs_full_chrome |=
                Self::wears_chrome(card, &held_closed) && !self.card_chrome.contains_key(id);
        }
        if needs_full_chrome {
            return self.sync_chrome();
        }
        // A terminal retitled, moved or closed can make another's title
        // ambiguous or plain again, which only the full pass renumbers.
        let mut retitled = false;
        let (titles, names) = {
            let roots = self.lazy_worktree_roots();
            let titles = cards
                .iter()
                .map(|id| {
                    let channeled = self
                        .durable
                        .channels
                        .iter()
                        .any(|channel| channel.cards.contains(id));
                    let title = self.card_state(*id).and_then(|card| {
                        self.terminal_tab_title(card, &held_closed, &roots, channeled)
                    });
                    (*id, title)
                })
                .collect::<Vec<_>>();
            let names = cards
                .iter()
                .map(|id| {
                    let name = self.card_state(*id).and_then(|card| {
                        let mut holding = self
                            .durable
                            .channels
                            .iter()
                            .filter(|channel| channel.cards.contains(id));
                        let home = holding.next();
                        let titled = home
                            .into_iter()
                            .chain(holding)
                            .find(|channel| !channel.title.is_empty());
                        self.chat_name_beside_others(card, titled, home, &held_closed, &roots)
                    });
                    (*id, name)
                })
                .collect::<Vec<_>>();
            (titles, names)
        };
        for (id, title) in titles {
            let id = &id;
            if self.chrome_ui.terminal_titles.get(id) != title.as_ref() {
                retitled = true;
                match title {
                    Some(title) => self.chrome_ui.terminal_titles.insert(*id, title),
                    None => self.chrome_ui.terminal_titles.remove(id),
                };
            }
        }
        if retitled && self.chrome_ui.find_ambiguous_terminals() {
            return self.sync_chrome();
        }
        // So can a chat, for the chats beside it.
        let mut renamed = false;
        for (id, name) in names {
            renamed |= self.chrome_ui.chat_names.set(id, name);
        }
        let positions = &self.card_indices.positions;
        if renamed
            && self
                .chrome_ui
                .chat_names
                .renumber(|id| positions.get(id).copied().unwrap_or(usize::MAX))
        {
            self.refresh_attention_card_rows();
            return self.sync_chrome();
        }
        #[cfg(test)]
        terminal_output_tests::record_chrome();
        self.terminal_ui
            .retain_cards(|card| self.cards.contains_key(card));
        for id in cards {
            if self
                .card_state(*id)
                .is_some_and(|card| !Self::wears_chrome(card, &held_closed))
            {
                self.card_chrome.remove(id);
            }
        }
        let updates = cards
            .iter()
            .filter_map(|id| {
                let card = self
                    .card_state(*id)
                    .filter(|card| Self::wears_chrome(card, &held_closed))?;
                let mut holding = self
                    .durable
                    .channels
                    .iter()
                    .filter(|channel| channel.cards.contains(id));
                let home = holding.next();
                let titled = home
                    .into_iter()
                    .chain(holding)
                    .find(|channel| !channel.title.is_empty());
                Some((*id, self.project_card_chrome(card, titled, home)))
            })
            .collect::<Vec<_>>();
        self.install_card_chrome(updates);
        self.sync_window_title()
    }

    /// Present the current editor file without overwriting a saved pane name.
    /// The full path in the caption distinguishes files sharing a basename.
    pub(super) fn repository_chrome<'a>(&'a self, card: &'a CardState) -> Cow<'a, str> {
        self.repository_chrome_with(card, || self.card_display_title(card))
    }

    /// `repository_chrome` with the card's display title supplied, so a pass
    /// over every card can resolve channel titles once.
    pub(super) fn repository_chrome_with<'a>(
        &'a self,
        card: &'a CardState,
        display_title: impl FnOnce() -> &'a str,
    ) -> Cow<'a, str> {
        if let Some(CardRuntime::Repository(runtime)) = self.cards.get(&card.id)
            && let Some(path) = runtime.selected_path()
            && let Some(name) = path.file_name()
        {
            return self
                .given_pane_name(card.id)
                .map_or_else(|| name.to_string_lossy(), Cow::Borrowed);
        }
        let title = display_title();
        if let CardKind::Terminal(session) = &card.kind
            && self.given_pane_name(card.id).is_none()
        {
            let directory = self
                .terminal_ui
                .working_directories
                .get(&card.id)
                .unwrap_or(&session.launch.working_directory);
            let ordinal = self.shown_terminal_ordinal(card.id);
            if self.chrome_ui.terminal_ordinals.contains_key(&card.id)
                && let Some(chrome) = self.card_chrome.get(&card.id)
                && chrome.terminal_title_source.as_ref().is_some_and(|source| {
                    source.describes(title, directory, &session.launch.program, ordinal)
                })
            {
                return Cow::Borrowed(chrome.title.as_str());
            }
            let title = Self::terminal_title_or_process(session, title, directory);
            if let Some(ordinal) = ordinal {
                return Cow::Owned(format!("{title} ({ordinal})"));
            }
            return title;
        }
        Cow::Borrowed(self.chrome_ui.chat_names.shown(card.id, title))
    }

    /// Where and as what chat `card` is listed beside others, or `None` for a
    /// pane that shows no number: another kind, closed beyond the strip, or
    /// named by the person or an agent. `titled` is the first titled channel
    /// holding it and `home` the first holding it at all.
    fn chat_name_beside_others<'a>(
        &'a self,
        card: &'a CardState,
        titled: Option<&'a crate::model::ProjectChannel>,
        home: Option<&'a crate::model::ProjectChannel>,
        held_closed: &[CardId],
        roots: &impl worktree_ui::ResolveRoot<'a>,
    ) -> Option<(chrome_ui::ChatPlace, String)> {
        if !matches!(card.kind, CardKind::Chat(_))
            || !Self::wears_chrome(card, held_closed)
            || self.given_pane_name(card.id).is_some()
        {
            return None;
        }
        let place = home.map_or_else(
            || {
                chrome_ui::ChatPlace::Checkout(
                    self.unchanneled_card_worktree_indexed(card, roots)
                        .unwrap_or_else(|| Path::new(""))
                        .to_owned(),
                )
            },
            |home| chrome_ui::ChatPlace::Channel(home.id),
        );
        let title = self.card_own_title_in_channel(card, || self.leading_channel(card, titled));
        Some((place, title.to_owned()))
    }

    /// `title`, or for a terminal that reported none, the "command ·
    /// directory" of the program it launched.
    pub(super) fn terminal_title_or_process<'a>(
        session: &TerminalSession,
        title: &'a str,
        directory: &Path,
    ) -> Cow<'a, str> {
        if TerminalTitleSource::fallback(title) {
            let process = Path::new(&session.launch.program)
                .file_name()
                .unwrap_or_default()
                .to_string_lossy();
            Cow::Owned(crate::names::process_title(&process, directory))
        } else {
            Cow::Borrowed(title)
        }
    }

    /// The number a terminal tab shows after its title: only one titled as
    /// another tab in its scope is, which the number then tells apart.
    pub(super) fn shown_terminal_ordinal(&self, card: CardId) -> Option<u32> {
        self.chrome_ui
            .ambiguous_terminals
            .contains(&card)
            .then(|| self.chrome_ui.terminal_ordinals.get(&card).copied())
            .flatten()
    }

    /// What `card`'s tab shows without a given name: an editor's open file
    /// name, a terminal's reported or process title (with its disambiguating
    /// ordinal if another tab in the same scope shares that title), or
    /// `card_own_title`.
    pub(super) fn card_automatic_title<'a>(&'a self, card: &'a CardState) -> Cow<'a, str> {
        if let Some(CardRuntime::Repository(runtime)) = self.cards.get(&card.id)
            && let Some(path) = runtime.selected_path()
            && let Some(name) = path.file_name()
        {
            return name.to_string_lossy();
        }
        let own = self.card_own_title(card);
        if let CardKind::Terminal(session) = &card.kind {
            let directory = self
                .terminal_ui
                .working_directories
                .get(&card.id)
                .unwrap_or(&session.launch.working_directory);
            let title = Self::terminal_title_or_process(session, own, directory);
            let ordinal = self
                .shown_terminal_ordinal(card.id)
                .or_else(|| self.predicted_terminal_ordinal(card, &title));
            if let Some(ordinal) = ordinal {
                return Cow::Owned(format!("{title} ({ordinal})"));
            }
            return title;
        }
        Cow::Borrowed(own)
    }

    fn predicted_terminal_ordinal(&self, card: &CardState, title: &str) -> Option<u32> {
        let ordinal = self.chrome_ui.terminal_ordinals.get(&card.id).copied()?;
        let scope = self.unchanneled_card_worktree(card);
        let channeled = self
            .durable
            .channels
            .iter()
            .any(|channel| channel.cards.contains(&card.id));
        let place = scope.filter(|_| !channeled);
        let key = self.automatic_title_beside_place(card, title, place);
        let scope = scope.unwrap_or_else(|| Path::new(""));
        self.chrome_ui
            .terminal_titles
            .iter()
            .any(|(other, tab)| *other != card.id && tab.scope == scope && tab.key == key)
            .then_some(ordinal)
    }

    /// What `card`'s tab is titled, or `None` for a tab that shows no
    /// number: not a terminal, closed beyond the strip, or titled by the user.
    /// `channeled` says whether some channel holds it.
    pub(super) fn terminal_tab_title<'a>(
        &'a self,
        card: &'a CardState,
        held_closed: &[CardId],
        roots: &impl worktree_ui::ResolveRoot<'a>,
        channeled: bool,
    ) -> Option<TerminalTabTitle> {
        let CardKind::Terminal(session) = &card.kind else {
            return None;
        };
        if !Self::wears_chrome(card, held_closed)
            || self.given_pane_name(card.id).is_some()
            || !self.chrome_ui.terminal_ordinals.contains_key(&card.id)
        {
            return None;
        }
        let directory = self
            .terminal_ui
            .working_directories
            .get(&card.id)
            .unwrap_or(&session.launch.working_directory);
        let reported = self.card_display_title(card);
        let title = Self::terminal_title_or_process(session, reported, directory);
        let scope = self.unchanneled_card_worktree_indexed(card, roots);
        // As `pane_row_title` shows it, beside the checkout's own row.
        let place = scope.filter(|_| !channeled);
        let key = self.titled_beside_place(card, &title, place).to_owned();
        Some(TerminalTabTitle {
            scope: scope.unwrap_or_else(|| Path::new("")).to_owned(),
            reported: reported.to_owned(),
            key,
        })
    }

    /// What `card`'s caption is formatted from: the editor's file, a
    /// terminal's reported directory, or what the card's kind names.
    pub(super) fn card_caption_source<'a>(&'a self, card: &'a CardState) -> CaptionSource<'a> {
        if let Some(CardRuntime::Repository(runtime)) = self.cards.get(&card.id)
            && let Some(path) = runtime.selected_path()
            && path.file_name().is_some()
        {
            return CaptionSource::File {
                worktree: Cow::Borrowed(&runtime.descriptor.worktree),
                path: Cow::Borrowed(path),
            };
        }
        if matches!(card.kind, CardKind::Terminal(_))
            && let Some(directory) = self.terminal_ui.working_directories.get(&card.id)
        {
            return CaptionSource::Directory(Cow::Borrowed(directory));
        }
        if card.kind == CardKind::Settings
            && let Some(folder) = self.project_page_folder()
        {
            return CaptionSource::Directory(Cow::Borrowed(folder));
        }
        #[cfg(target_os = "linux")]
        if let Some(session) = self.browser_own_session(card.id) {
            return CaptionSource::Location(Cow::Borrowed(&session.current_url));
        }
        match &card.kind {
            CardKind::Terminal(session)
                if self.terminal_adoption.relaunched.contains(&session.id) =>
            {
                CaptionSource::Relaunched(Cow::Borrowed(&session.launch.working_directory))
            }
            kind => CaptionSource::of_kind(kind),
        }
    }

    /// Automatic spawn identity applies only while this card still presents
    /// the exact managed process. A replacement conversation owns its title.
    pub(super) fn managed_agent_title<'a>(&'a self, card: &CardState) -> Option<&'a str> {
        use crate::agent_execution::HostedSession;
        let id = crate::model::AgentId::from_uuid(card.id.as_uuid());
        let label = self.agent_name_label(id)?;
        // A window started again adopts no run that is open in its bot's own
        // folder already, so the run itself says what it presents.
        let source = self
            .chrome_ui
            .agent_title_sources
            .get(&card.id)
            .or_else(|| {
                let mut agents = self.workspace_model.agents.iter();
                agents.find(|agent| agent.id == id)?.session.as_ref()
            })?;
        let matches = match (source, &card.kind) {
            (HostedSession::Chat(source), CardKind::Chat(current)) => {
                crate::agent_execution::same_chat_process(source, current)
            }
            (HostedSession::Terminal(source), CardKind::Terminal(current)) => {
                crate::agent_execution::same_terminal_process(source, current)
            }
            _ => false,
        };
        matches.then_some(label)
    }

    /// Provider activity belongs in the status icon, including restored titles.
    pub(super) fn card_display_title<'a>(&'a self, card: &'a CardState) -> &'a str {
        match self.given_pane_name(card.id) {
            Some(title) => title,
            None => self.card_own_title(card),
        }
    }

    /// The name pane `id` was given, which shows over its own title: the
    /// person's, or else the one an agent gave it.
    pub(super) fn given_pane_name(&self, id: CardId) -> Option<&str> {
        self.chrome_ui
            .user_titles
            .get(&id)
            .or_else(|| self.chrome_ui.agent_names.get(&id))
            .map(String::as_str)
    }

    /// What `card` is titled without a name someone gave it: its terminal's,
    /// page's or conversation's own title, which clearing the name shows.
    pub(super) fn card_own_title<'a>(&'a self, card: &'a CardState) -> &'a str {
        self.card_own_title_in_channel(card, || {
            self.leading_channel(
                card,
                self.durable
                    .channels
                    .iter()
                    .find(|channel| channel.cards.contains(&card.id) && !channel.title.is_empty()),
            )
        })
    }

    /// [`Self::card_display_title`] for a chat whose conversation is titled
    /// `own`, which may be newer than what its pane saved.
    pub(super) fn chat_display_title<'a>(&'a self, card: &CardState, own: &'a str) -> &'a str {
        if let Some(name) = self.given_pane_name(card.id) {
            return name;
        }
        let CardKind::Chat(session) = &card.kind else {
            return own;
        };
        let leads = self.leading_channel(
            card,
            self.durable
                .channels
                .iter()
                .find(|channel| channel.cards.contains(&card.id) && !channel.title.is_empty()),
        );
        self.chat_title(card, session, own, leads)
    }

    /// `title`, as a row that names the pane's checkout `place` beside it
    /// shows it. A shell that sets no title worth showing is titled
    /// "command · directory"; while the shell is in that checkout the place
    /// already says where it is, so the row keeps the command. A shell
    /// elsewhere, a channel's place, and a title the user gave keep it whole.
    pub(super) fn titled_beside_place<'a>(
        &self,
        card: &CardState,
        title: &'a str,
        place: Option<&Path>,
    ) -> &'a str {
        if self.given_pane_name(card.id).is_some() {
            return title;
        }
        self.automatic_title_beside_place(card, title, place)
    }

    fn automatic_title_beside_place<'a>(
        &self,
        card: &CardState,
        title: &'a str,
        place: Option<&Path>,
    ) -> &'a str {
        let CardKind::Terminal(session) = &card.kind else {
            return title;
        };
        let directory = self
            .terminal_ui
            .working_directories
            .get(&card.id)
            .unwrap_or(&session.launch.working_directory);
        if !place.is_some_and(|place| directory.starts_with(place)) {
            return title;
        }
        crate::names::process_title_command(title, directory).unwrap_or(title)
    }

    /// The title of a pane's sidebar row, which names the checkout the
    /// workspace files the pane under.
    pub(super) fn pane_row_title<'a>(&'a self, card: &'a CardState) -> &'a str {
        self.titled_beside_place(
            card,
            self.chrome_ui
                .chat_names
                .shown(card.id, self.card_display_title(card)),
            self.card_worktree(card),
        )
    }

    /// `channel`, the first titled channel holding `card`, if the card is its
    /// first chat: the one whose title and the channel's name each other.
    pub(super) fn leading_channel<'a>(
        &self,
        card: &CardState,
        channel: Option<&'a crate::model::ProjectChannel>,
    ) -> Option<&'a crate::model::ProjectChannel> {
        matches!(card.kind, CardKind::Chat(_))
            .then_some(channel)
            .flatten()
            .filter(|channel| self.channel_primary_chat(channel) == Some(card.id))
    }

    /// Batch projections can resolve channel membership once while sharing the
    /// same precedence. `leads` gives the titled channel the card is the first
    /// chat of; see [`Self::leading_channel`].
    pub(super) fn card_display_title_in_channel<'a>(
        &'a self,
        card: &'a CardState,
        leads: impl FnOnce() -> Option<&'a crate::model::ProjectChannel>,
    ) -> &'a str {
        match self.given_pane_name(card.id) {
            Some(title) => title,
            None => self.card_own_title_in_channel(card, leads),
        }
    }

    /// The name of the bot whose run chat `card` shows, for one that nothing
    /// else names. A build that titled such a chat with the line cagents heads
    /// a permission request with may have saved that as its `own`, and the
    /// run's agent may be gone; the bot's folder still says whose it was.
    fn bot_of_chat(
        &self,
        card: &CardState,
        session: &crate::chat::Session,
        own: &str,
    ) -> Option<&str> {
        let id = crate::model::AgentId::from_uuid(card.id.as_uuid());
        let agent = self.workspace_model.agents.iter().find(|run| run.id == id);
        match agent.map(|agent| &agent.origin) {
            Some(crate::agent_execution::Origin::Automation { id }) => self.bot_name(*id),
            _ if crate::agent_execution::mailbox::opens_with_heading(own) => {
                self.folder_bot_name(&session.launch.recipe.working_directory)
            }
            _ => None,
        }
    }

    /// What chat `card` is called without a name given to its pane, by the
    /// order [`crate::workspace_model::ChatNames`] keeps for every place that
    /// names a chat. `own` is what its conversation is titled.
    fn chat_title<'a>(
        &'a self,
        card: &CardState,
        session: &crate::chat::Session,
        own: &'a str,
        leads: Option<&'a crate::model::ProjectChannel>,
    ) -> &'a str {
        use crate::{
            model::ChannelTitleSource,
            workspace_model::{ChatNames, NEW_CHAT, is_unnamed_chat},
        };
        let named = |title: &&str| !is_unnamed_chat(title, session.launch.provider);
        ChatNames {
            person: None,
            agent: None,
            channel: leads
                .filter(|channel| channel.title_source == ChannelTitleSource::Manual)
                .map(|channel| channel.title.as_str()),
            started_as: self.managed_agent_title(card).map(|label| {
                let made = self.chrome_ui.agent_chat_titles.get(&card.id);
                made.map_or(label, |made| made.title.as_str())
            }),
            conversation: Some(own).filter(named).or_else(|| {
                // What the channel took from this conversation, which a pane
                // saved before it was named never heard. One that has not
                // begun gave it nothing: an earlier chat did. Nor did one
                // right of the agent the channel is named after.
                leads
                    .filter(|channel| {
                        !channel.title_source.is_given()
                            && session.launch.session_id.is_some()
                            && !self.agent_leads(channel, card.id)
                    })
                    .map(|channel| channel.title.as_str())
                    .filter(named)
            }),
        }
        .title()
        .or_else(|| self.bot_of_chat(card, session, own))
        .unwrap_or(NEW_CHAT)
    }

    /// [`Self::card_own_title`] with the channel the chat leads supplied.
    pub(super) fn card_own_title_in_channel<'a>(
        &'a self,
        card: &'a CardState,
        leads: impl FnOnce() -> Option<&'a crate::model::ProjectChannel>,
    ) -> &'a str {
        // Earlier versions saved the pane under the name of the board it
        // showed.
        if card.kind == CardKind::Work {
            return "Candidates";
        }
        // The bots' pane is named for the bot it shows, or the page of them all.
        if card.kind == CardKind::Automations {
            return self.automation_ui.title();
        }
        if card.kind == CardKind::Settings
            && let Some(project) = self.project_page_title()
        {
            return project;
        }
        // So is a pull request pane, for what it is on.
        if let Some(CardRuntime::PullRequests(pane)) = self.cards.get(&card.id) {
            return pane.tab_title();
        }
        if let CardKind::Browser(session) = &card.kind {
            // An agent's page is named for its agent, as a delegated
            // agent's pane is, and any other for the site it shows.
            return self.browser_agent_title(session.id).unwrap_or_else(|| {
                #[cfg(target_os = "linux")]
                let session = self.browser_own_session(card.id).unwrap_or(session);
                session.site()
            });
        }
        if let CardKind::Chat(session) = &card.kind {
            return self.chat_title(card, session, &card.title, leads());
        }
        if let Some(title) = self.managed_agent_title(card) {
            return title;
        }
        let title = crate::agent::codex_title_without_status(&card.title);
        // Provider recognition can only change an empty or status-prefixed
        // title. Most saved cards already have plain names; avoid decoding
        // their recovery recipes on every update and redraw.
        if !card.title.is_empty() && title == card.title {
            return &card.title;
        }
        if let CardKind::Terminal(session) = &card.kind
            && (self
                .sidebar_state
                .card_activity(card.id)
                .is_some_and(|activity| activity.provider == crate::agent::Provider::Codex)
                || crate::agent::Provider::recognize_launch(&session.launch)
                    == Some(crate::agent::Provider::Codex)
                || session
                    .agent_resume_recipe()
                    .as_ref()
                    .and_then(crate::agent::Provider::recognize_launch)
                    == Some(crate::agent::Provider::Codex))
        {
            return if title.is_empty() {
                crate::agent::Provider::Codex.label()
            } else {
                title
            };
        }
        &card.title
    }

    /// Names the window and its header bar after whatever the window is showing.
    ///
    /// `APP_ID` only matches the window to its desktop entry, which supplies the
    /// icon; the title is the sole per-window name a task switcher, window list
    /// or screen reader can announce, and an empty one leaves the app nameless.
    /// Terminal cards carry the title their shell reports over OSC, so this
    /// tracks the focused shell the way a terminal emulator does.
    ///
    /// The header bar shows only what is being shown, because the application
    /// name is already the window's identity everywhere the header is visible;
    /// the window title appends it, because a task switcher shows nothing else.
    /// The window title leads with how many agents wait for the user, so a
    /// window behind others still says it. The header bar leaves that out:
    /// the sidebar beside it says it already.
    /// `header_title` doubles as the record of what was last applied, so an
    /// unchanged title costs one string comparison and no allocation.
    pub(super) fn sync_window_title(&mut self) -> Task<Message> {
        let header = {
            let showing = self
                .durable
                .focused
                .and_then(|id| self.card_state(id))
                .map(|card| self.repository_chrome(card))
                .unwrap_or(Cow::Borrowed(APPLICATION_NAME));
            let showing = showing.trim();
            let showing = if showing.is_empty() {
                APPLICATION_NAME
            } else {
                showing
            };
            if self.core.window.header_title == showing {
                return self.sync_waiting_in_title().unwrap_or_else(Task::none);
            }
            showing.to_owned()
        };
        self.set_header_title(header);
        self.apply_window_title()
    }

    /// Follows the number of agents waiting, which changes between
    /// projections, in the window title.
    pub(super) fn sync_waiting_in_title(&mut self) -> Option<Task<Message>> {
        let current = self.decision_inbox.titled == self.sidebar_state.decisions().pending;
        (!current && !self.core.window.header_title.is_empty()).then(|| self.apply_window_title())
    }

    fn apply_window_title(&mut self) -> Task<Message> {
        let waiting = self.sidebar_state.decisions().pending;
        self.decision_inbox.titled = waiting;
        let Some(window) = self.core.main_window_id() else {
            return Task::none();
        };
        let device = crate::device::selected();
        let title = window_title(
            &self.core.window.header_title,
            device.as_ref().map(|device| device.name.as_str()),
            waiting,
        );
        self.set_window_title(title, window)
    }

    pub(super) fn finish_initial_hydration(
        &mut self,
        card: CardId,
        result: Result<(), String>,
    ) -> bool {
        let epoch = match self.lifecycle.state(card).map(|(_, residency)| residency) {
            Some(Residency::Hydrating { epoch }) => *epoch,
            _ => return false,
        };
        let succeeded = result.is_ok();
        let result = result.map_err(|message| RuntimeError {
            code: terminal_failure::runtime_error_code(&message, "runtime_hydration_failed").into(),
            message,
        });
        if !self.lifecycle.hydration_finished(card, epoch, result) {
            return false;
        }
        if let Some(residency) = self
            .lifecycle
            .state(card)
            .map(|(_, residency)| residency.clone())
        {
            self.set_residency(card, residency);
        }
        succeeded && offscreen_hot(&self.lifecycle, card)
    }

    pub(super) fn mark_runtime_failed(&mut self, card: CardId, message: String) {
        if matches!(
            self.lifecycle.state(card).map(|(_, residency)| residency),
            Some(Residency::Hydrating { .. })
        ) {
            self.finish_initial_hydration(card, Err(message));
            return;
        }
        let Some(exposure) = self.lifecycle.state(card).map(|(exposure, _)| *exposure) else {
            return;
        };
        let residency = Residency::Failed {
            typed_error: RuntimeError {
                code: terminal_failure::runtime_error_code(&message, "runtime_failed").into(),
                message,
            },
            retryable: true,
        };
        self.lifecycle
            .register(card, exposure, residency.clone(), Instant::now());
        self.set_residency(card, residency);
    }
    /// Shows that a new terminal didn't open, with `reason`, in its pane. Its
    /// start never ran, so there is no surface to retire.
    pub(super) fn fail_terminal_creation(&mut self, card: CardId, reason: &str, requested: bool) {
        // A sign-in's busy callback port keeps the fixed explanation the
        // sign-in recovery recognizes.
        let login_busy = (matches!(
            self.card_state(card).map(|state| &state.kind),
            Some(CardKind::Terminal(session)) if account::login::is_codex_browser(&session.launch)
        ) && account::login::callback_failed(reason))
        .then(|| self.browser_sign_in_busy(card));
        let setup = matches!(
            self.card_state(card).map(|state| &state.kind),
            Some(CardKind::Terminal(session))
                if crate::upgrade::is_worktree_setup_recipe(&session.launch)
        );
        let failure = if crate::workspace_model::refused_for_closed_project(reason)
            && self.closed_terminal_agent_project(card).is_some()
        {
            terminal_failure::project_closed_creation_failure()
        } else {
            terminal_failure::creation_failure(reason, login_busy, setup)
        };
        self.sidebar_state.clear_agent_activity(card);
        self.mark_runtime_failed(card, failure.message().to_owned());
        self.cards.insert(card, CardRuntime::Failed(failure));
        self.status = Some(
            TransientNotice::error(
                Raised::asked_if(requested),
                terminal_failure::creation_title(self.notice_pane_name(card).as_deref()),
            )
            // The daemon can't tell which control the sign-in came from.
            .with_details(login_busy.unwrap_or(reason))
            .with_key(NoticeKey::TerminalStart(card)),
        );
    }

    /// Whether `card` is a new terminal whose first start hasn't succeeded:
    /// one its view hasn't accepted yet, or one its view holds with that
    /// start still pending. A saved terminal being restored is neither, so a
    /// failed restore still reads as one to restore.
    pub(super) fn terminal_never_started(&self, card: CardId) -> bool {
        self.durable.pending_terminal_creations.contains(&card)
            || self
                .workspace_model
                .views
                .iter()
                .flat_map(|view| &view.panes)
                .any(|pane| pane.id == card && pane.pending_terminal_start)
    }

    /// Whether `card`'s pane says its terminal didn't open.
    pub(super) fn terminal_creation_failed(&self, card: CardId) -> bool {
        self.shared_views.refused_creations.contains_key(&card)
            || match self.cards.get(&card) {
                Some(CardRuntime::Failed(terminal_failure::Failure::Creation { .. })) => true,
                Some(CardRuntime::Failed(terminal_failure::Failure::Generic(_))) => {
                    self.terminal_never_started(card)
                }
                _ => false,
            }
    }

    /// Removes a tombstoned or detached card's live runtime and clears every
    /// per-card presentation, lifecycle, find, resize, checkout, crash-notice,
    /// and uncertain-proof side-table entry so closed cards cannot leak state
    /// or keep wake/rejoin probes active.
    pub(super) fn teardown_removed_card(&mut self, card: CardId) {
        self.retire_lsp_card(card);
        self.sidebar_state.forget_card_attention(card);
        self.sidebar_state.clear_agent_activity(card);
        self.pull_request_inspector.forget_card(card);
        self.forget_file_search(card);
        if let Some(runtime) = self.cards.remove(&card) {
            match runtime {
                CardRuntime::Terminal(_handle) => {
                    // Explicit confirmation already obtained the daemon acknowledgement.
                    // Dropping the surface only detaches; never send a second shutdown.
                }
                #[cfg(target_os = "linux")]
                CardRuntime::Browser(browser) => {
                    self.begin_browser_teardown(browser.handle);
                }
                // A reopened list starts from the daemon's board, not this one.
                CardRuntime::Work => {
                    self.work_ui.reset();
                    self.candidates_ui.reset();
                }
                CardRuntime::Loading
                | CardRuntime::Failed(_)
                | CardRuntime::Completed
                | CardRuntime::Repository(_)
                | CardRuntime::Chat(_)
                | CardRuntime::PullRequests(_)
                | CardRuntime::Settings
                | CardRuntime::Accounts
                | CardRuntime::Automations => {}
            }
        }
        self.lifecycle.remove(card);
        self.terminal_ui.retire_card(card);
        self.card_chrome.remove(&card);
        self.presence.remove(&card);
        self.released_repository_navigation.remove(&card);
        self.shared_views.pending_reveals.remove(&card);
        self.held_workspace_resizes.remove(&card);
        self.terminal_adoption.crash_notices.remove(&card);
        self.terminal_close_state.uncertain_proofs.remove(&card);
        self.preparing_pr_checkouts.remove(&card);
        self.terminal_close_state.hidden.remove(&card);
        self.terminal_close_state.closed_cards.remove(&card);
        self.terminal_close_state.proven_gone_cards.remove(&card);
        self.input_focus.lost_terminals.remove(&card);
        if self.input_focus.keyboard_owed == Some(card) {
            self.input_focus.keyboard_owed = None;
        }
        if self.latency_focus == Some(card) {
            self.latency_focus = None;
        }
        if self
            .workspace_resize
            .as_ref()
            .is_some_and(|(target, ..)| *target == card)
        {
            self.workspace_resize = None;
        }
        self.terminal_adoption
            .restored_agent_attaches
            .retain(|target| *target != card);
        self.slots_ui.recent_panes.retain(|target| *target != card);
        self.tab_history.retain(|target| target != card);
        // The usage limit of a closed chat stops nobody's work.
        self.refresh_candidate_halts();
    }

    pub(super) fn fail_runtime(&mut self, card: CardId, message: String) {
        let failure = self.terminal_failure_payload(card, message.clone());
        self.fail_runtime_with(card, message, failure);
    }

    /// Fails `card`'s runtime with `cause` and returns the notice reporting
    /// it: what the failed pane itself says, when it explains the failure,
    /// and otherwise `headline` naming the pane. `cause` stays beneath.
    pub(super) fn fail_runtime_notice(
        &mut self,
        raised: Raised,
        card: CardId,
        cause: String,
        headline: PaneFailure,
    ) -> TransientNotice {
        self.fail_runtime(card, cause.clone());
        let notice = match self.missing_terminal_notice(card) {
            Some(message) => TransientNotice::failure(raised, message, cause),
            // It points at the pane's button, which helps only once a lost
            // daemon is back, so the details say that too.
            None => TransientNotice::error(
                raised,
                headline.message(&self.pane_notice_name(card), self.failed_pane_advice(card)),
            )
            .with_workspace_error(cause),
        };
        self.keyed_for_pane_failure(card, notice)
    }

    /// What a failed pane's controls lead with. The pane draws them from
    /// this, and a notice about the failure points at the same control.
    pub(super) fn failed_pane_lead(&self, card: CardId) -> FailedPaneLead {
        let browser = matches!(
            self.card_state(card).map(|state| &state.kind),
            Some(CardKind::Browser(_))
        );
        if self.failed_card_retry_waits_for_workspace(card)
            || self.chat_retry_blocked(card)
            || self.antigravity_recovery_home(card).is_some()
        {
            FailedPaneLead::Nothing
        } else if browser && self.browser_unavailable_reason().is_some() {
            FailedPaneLead::SystemBrowser
        } else if self.terminal_closed_project(card) {
            FailedPaneLead::ReopenProject
        } else if self.terminal_retry_unavailable(card) {
            FailedPaneLead::NewTerminal
        } else {
            FailedPaneLead::Retry(retry_label(browser))
        }
    }

    /// A failed pane's way on when Retry isn't one.
    pub(super) fn failed_pane_new_terminal(&self, card: CardId) -> Element<'_, Message> {
        crate::ui_controls::button::primary("Open new terminal")
            .id(card_control_id(card, "failure.new_terminal"))
            .on_press_maybe((!self.terminal_close_in_progress(card)).then_some(
                Message::TerminalFailure(super::terminal_failure::Action::NewTerminal(card)),
            ))
            .into()
    }

    /// What a notice about `card`'s failure tells the reader to do in its
    /// pane, or nothing when the pane explains why it can't be retried yet.
    fn failed_pane_advice(&self, card: CardId) -> Option<&'static str> {
        match self.failed_pane_lead(card) {
            FailedPaneLead::Nothing => None,
            FailedPaneLead::SystemBrowser | FailedPaneLead::Retry(SYSTEM_BROWSER_RETRY) => {
                Some("Open it in your system browser from its pane.")
            }
            FailedPaneLead::ReopenProject => Some("Reopen the project from its pane."),
            FailedPaneLead::NewTerminal => Some("Open a new terminal from its pane instead."),
            FailedPaneLead::Retry(_) if self.terminal_retry_opens_conversation(card) => {
                Some("Press Try again in its pane to open its chat.")
            }
            FailedPaneLead::Retry(_) => Some("Try again from its pane."),
        }
    }

    /// A pane that stays loaded because unloading it out of view failed.
    /// Nothing is lost, and the next sweep tries again; its own key keeps it
    /// apart from what the pane's terminal reports, and showing the pane
    /// again, a later unload, or the pane failing or closing withdraws it.
    pub(super) fn unload_failed_notice(&self, card: CardId, cause: String) -> TransientNotice {
        TransientNotice::warning(
            Raised::Background,
            format!(
                "Couldn't unload {} while it's out of view, so it keeps using memory.",
                self.pane_notice_name(card)
            ),
        )
        .with_cause(cause)
        .with_key(NoticeKey::PaneUnload(card))
    }

    /// How a pane failure names `card`: as its terminal's notices do for a
    /// terminal, and otherwise by its tab's title or as "this pane".
    fn pane_notice_name(&self, card: CardId) -> String {
        if self.is_terminal_card(card) {
            self.terminal_notice_pane(card)
        } else {
            self.notice_pane_or(card)
        }
    }

    /// Files a pane's failure under the key that tracks it: a terminal pane
    /// under its terminal's runtime report, and any other pane under
    /// [`NoticeKey::PaneFailure`], so a newer failure replaces it and the
    /// pane recovering or closing withdraws it.
    fn keyed_for_pane_failure(&self, card: CardId, notice: TransientNotice) -> TransientNotice {
        let key = if self.is_terminal_card(card) {
            NoticeKey::Terminal(card, TerminalTopic::Runtime)
        } else {
            NoticeKey::PaneFailure(card)
        };
        notice.with_key(key)
    }

    pub(super) fn is_terminal_card(&self, card: CardId) -> bool {
        matches!(
            self.card_state(card).map(|state| &state.kind),
            Some(CardKind::Terminal(_))
        )
    }

    /// How a notice names `card` after a verb: by its tab's title, quoted,
    /// or as "this pane" once the card is gone.
    pub(super) fn notice_pane_or(&self, card: CardId) -> String {
        self.notice_pane_name(card)
            .unwrap_or_else(|| "this pane".to_owned())
    }

    /// Why a browser pane shows no page, where that is known.
    pub(super) fn browser_failure_reason<'a>(
        &self,
        failure: &'a terminal_failure::Failure,
    ) -> Option<std::borrow::Cow<'a, str>> {
        if let Some(reason) = self.browser_unavailable_reason() {
            return Some(if reason.is_recoverable() {
                "The integrated browser didn't start in time. Open this page in your system browser, or try the integrated browser again.".into()
            } else {
                format!("{reason}. Open this page in your system browser instead.").into()
            });
        }
        match failure {
            terminal_failure::Failure::Browser(reason) => Some(reason.as_str().into()),
            _ => None,
        }
    }

    pub(super) fn fail_runtime_with(
        &mut self,
        card: CardId,
        message: String,
        mut failure: terminal_failure::Failure,
    ) {
        self.sidebar_state.clear_agent_activity(card);
        self.retire_lsp_card(card);
        match self.cards.remove(&card) {
            Some(CardRuntime::Terminal(_handle)) => {
                // A failed or unreachable surface is not authority to terminate its PTY.
            }
            #[cfg(target_os = "linux")]
            Some(CardRuntime::Browser(browser)) => {
                let _ = browser.handle.set_visible(false);
                self.begin_browser_teardown(browser.handle);
            }
            Some(
                CardRuntime::Loading
                | CardRuntime::Failed(_)
                | CardRuntime::Completed
                | CardRuntime::Repository(_)
                | CardRuntime::Chat(_)
                | CardRuntime::PullRequests(_)
                | CardRuntime::Settings
                | CardRuntime::Accounts
                | CardRuntime::Automations
                | CardRuntime::Work,
            )
            | None => {}
        }
        self.mark_runtime_failed(card, message);
        // The live runtime was just removed, so it is no longer staying loaded
        // in memory after a failed offscreen unload.
        self.resolve_notice(NoticeKey::PaneUnload(card));
        failure.enrich_assigned_failure(self.card_state(card).map(|_| self.residency(card)));
        self.cards.insert(card, CardRuntime::Failed(failure));
    }

    /// Retires a terminal whose process ended, keeping its surface.
    ///
    /// Every end is retired the same way, clean or not. A process that died is
    /// not a runtime that failed: replacing the card with a failure surface
    /// would throw away the scrollback that says why it died, which is exactly
    /// what the reader wants after an unclean exit.
    pub(super) fn retire_ended_terminal(
        &mut self,
        card: CardId,
        exit_code: u32,
        signal: Option<&str>,
        intentional: bool,
    ) {
        self.terminal_ui.discard_paste_for(card);
        // An end is one fact, recorded by whichever report of it arrives
        // first. A surface attached to a terminal that had already ended
        // replays that report; recording it again would move the exit to now
        // and announce it a second time.
        if let Some(CardRuntime::Terminal(handle)) = self.cards.get(&card)
            && let Some((instance, owner)) = handle.execution_instance().zip(handle.host_proof())
            && let Some(CardKind::Terminal(source)) = self.card_state(card).map(|s| &s.kind)
        {
            self.shared_views.terminal_source_workers.insert(
                card,
                (
                    source.id,
                    crate::workspace_model::views::TerminalRemovalBasis::Worker { owner, instance },
                ),
            );
        }
        let already_ended = self.ended_terminal(card).is_some();
        if !already_ended
            && let Some(state) = self.card_state_mut(card)
            && let CardKind::Terminal(session) = &mut state.kind
        {
            transition_terminal_to_relaunchable(session, terminal_exit(exit_code, signal));
        }
        self.lifecycle.remove(card);
        self.sidebar_state.clear_agent_activity(card);
        self.set_residency(card, Residency::Hibernated);
        if !already_ended {
            self.terminal_end_seen(card);
        }
        // A Codex ended for chat was asked to, and its conversation opens next.
        let intentional = intentional || self.codex_ending_for_chat(card);
        // An install says how it went once its agent has been looked for.
        let installs = matches!(
            self.card_state(card).map(|state| &state.kind),
            Some(CardKind::Terminal(session))
                if crate::account::install::installs(&session.launch).is_some()
        );
        if !already_ended && self.card_signs_in_to_github(card) {
            self.github_sign_in_ended(card);
        }
        let ended_unasked = !already_ended && !intentional;
        if self.card_clones(card) {
            if ended_unasked {
                self.clone_ended(card);
            }
        } else if ended_unasked && !installs && (exit_code != 0 || signal.is_some()) {
            match self.card_signs_in_service(card) {
                // In view, it says so itself, with the way to start it over.
                Some(_) if self.workspace.visibility(card) == Some(VisibilityClass::Visible) => {}
                Some(service) => {
                    self.status = Some(terminal_notices::sign_in_notice(card, service));
                }
                None => {
                    let pane = self.terminal_notice_pane(card);
                    self.status = Some(terminal_notices::exit_notice(
                        card, &pane, exit_code, signal,
                    ));
                }
            }
        }
    }

    pub(super) fn completed_terminal_has_native_owner(&self, card: CardId) -> bool {
        // Only a clean finish hands the card to a native conversation. A
        // crashed agent has nothing to open; its card offers a restart.
        self.completed_terminal(card).is_some_and(|session| {
            self.chat_has_parked_runtime(card)
                || chat_ui::conversion(session).is_ok_and(|chat| chat.owns_codex_listener())
        })
    }

    pub(super) fn retry_card(&mut self, card: CardId) -> Task<Message> {
        self.retry_card_as(card, None)
    }

    pub(super) fn failed_card_retry_waits_for_workspace(&self, card: CardId) -> bool {
        matches!(self.cards.get(&card), Some(CardRuntime::Failed(_)))
            && self.workspace_holds_chat_start(card)
            && (self.card_state(card).is_some_and(|state| {
                matches!(state.kind, CardKind::Chat(_) | CardKind::Terminal(_))
            }) || self.completed_terminal_has_native_owner(card))
    }

    /// Retries `card`; a chat starts with `chat_intent` when given, rather
    /// than the intent a retry would choose for it.
    pub(super) fn retry_card_as(
        &mut self,
        card: CardId,
        chat_intent: Option<crate::chat::Intent>,
    ) -> Task<Message> {
        // A card whose close is already accepted never starts anything again.
        if self
            .card_state(card)
            .is_none_or(|state| !state.existence.is_open())
            || self.pane_close_owned(card)
            || self.chat_start_pending(card)
            || self.codex_ending_for_chat(card)
            || self.chat_retry_blocked(card)
            || self.antigravity_recovery_home(card).is_some()
            // Its pane says Retry can't start anything, and disables it.
            || self.terminal_retry_unavailable(card)
            // One relaunch at a time: a second would replace the identity the
            // first is starting and tear down whatever it launched.
            || self.terminal_start_in_flight(card)
            || self.refuse_for_deleting_card(card)
            // A fenced pane's saved session is not the one its agent runs, so
            // no route may reattach or relaunch it.
            || self.shared_views.quarantined.contains(&card)
        {
            return Task::none();
        }
        if chat_intent.is_none()
            && let Some((source, scope, proof)) = self.reopening_chat_retry(card)
        {
            return self.attach_reopening_chat(card, source.clone(), scope.clone(), proof.clone());
        }
        if chat_intent.is_none()
            && let Some(task) = self.retry_failed_reopening_chat(card)
        {
            return task;
        }
        if let Some((open, session)) = self.relaunch_already_open(card) {
            let (revealed, task) = self.reveal_conversation_card(open, &session);
            if !revealed {
                self.report_conversation_scope_refusal();
            }
            return task;
        }
        if self
            .card_state(card)
            .is_some_and(|state| matches!(state.kind, CardKind::Terminal(_)))
            && self.refuse_workspace_write()
        {
            return Task::none();
        }
        if self.failed_card_retry_waits_for_workspace(card) {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                chat_ui::WAITING_FOR_WORKSPACE,
            ));
            return Task::none();
        }
        // Nothing has started in a pane whose reopen failed: it asks the
        // service to prepare its conversation again.
        if self.reopen_failed(card) {
            return self.retry_reopening(card);
        }
        // A Close of the failed pane that didn't go through no longer removes
        // what this retry starts.
        self.shared_views.detached_closes.remove(&card);
        // Nor in a new terminal its view refused: it asks the view again.
        if self.shared_views.refused_creations.contains_key(&card) {
            return self.retry_refused_terminal_creation(card);
        }
        #[cfg(target_os = "linux")]
        if matches!(
            self.card_state(card).map(|state| &state.kind),
            Some(CardKind::Browser(_))
        ) && let Some(reason) = self.browser_unavailable_reason()
        {
            // Only a check that may succeed on a second try is worth
            // retrying; the pane waits for it and loads if it finds the
            // browser.
            if !reason.is_recoverable() {
                if !matches!(self.cards.get(&card), Some(CardRuntime::Failed(_))) {
                    self.settle_unavailable_browser(card, reason);
                }
                return Task::none();
            }
            self.cards.insert(card, CardRuntime::Loading);
            return self.recheck_browser();
        }
        if self.completed_terminal_has_native_owner(card) {
            return self.handle_chat_ui(chat_ui::Action::Switch(card));
        }
        if self
            .cards
            .get(&card)
            .is_some_and(CardRuntime::blocks_navigation)
        {
            return Task::none();
        }
        let Some(mut state) = self
            .durable
            .cards
            .iter()
            .find(|state| state.id == card && state.existence.is_open())
            .cloned()
        else {
            return Task::none();
        };
        #[cfg(not(target_os = "linux"))]
        if let CardKind::Browser(session) = &state.kind {
            return self.open_external_url(session.current_url.clone());
        }
        // A utility pane starts nothing, so a retry only reinstalls its view.
        if state.kind.is_utility() {
            self.cards.insert(card, CardRuntime::utility(&state.kind));
            self.resolve_notice(NoticeKey::PaneFailure(card));
            return Task::none();
        }
        if self.saved_terminal_current(card).is_some() {
            self.recovery_inventory.invalidate();
            return self.inspect_saved_terminal(card);
        }
        self.saved_terminals.entries.remove(&card);
        if matches!(state.kind, CardKind::Terminal(_))
            && self.pane_is_shared(card)
            && self.workspace_model.identity == crate::workspace_model::NO_REGISTRY
        {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                "cagents needs to reach its background service before it can retry the terminal. Reconnect, then try again.",
            ));
            return Task::none();
        }
        let retry_details = self.terminal_details(card);
        let terminal_replacement = if self.pending_terminal_reservation(card).is_none()
            && let CardKind::Terminal(session) = &mut state.kind
            && session.continuity.live_proof().is_none()
        {
            let expected_terminal_id = session.id;
            let transcript = session.transcript_path.clone();
            let replacement = match fresh_terminal_relaunch(session) {
                Ok(replacement) => replacement,
                Err(error) => {
                    self.fail_runtime(card, error);
                    return Task::none();
                }
            };
            *session = replacement.clone();
            Some((expected_terminal_id, replacement, transcript))
        } else {
            None
        };
        // The old shared pane is the authority for the relaunch. Publish the
        // new identity only after the daemon accepts and attaches its worker.
        let shared_retry = terminal_replacement.is_some() && self.pane_is_shared(card);
        let terminal_replacement = terminal_replacement.filter(|_| !shared_retry);
        let epoch = unix_millis().max(1) as u64;
        let exposure = self.exposure(card);
        self.register_presence(card, exposure, Residency::Hydrating { epoch });
        if !shared_retry
            && self
                .card_state(card)
                .is_some_and(|durable_state| durable_state.kind != state.kind)
            && let Some(durable_state) = self.card_state_mut(card)
        {
            durable_state.kind = state.kind.clone();
        }
        self.status = None;
        if let Some((expected_terminal_id, ..)) = &terminal_replacement {
            // A fresh actor must not inherit its predecessor's sidebar news.
            // Retiring that attribution does not acknowledge the old journal.
            self.sidebar_state.forget_card_attention(card);
            // The ended identity's final-screen outcome is spent.
            self.terminal_recovery
                .retained_outputs
                .remove(expected_terminal_id);
        }
        if let Some((expected_terminal_id, replacement, transcript)) = terminal_replacement
            && let Some(session) = &self.session
        {
            session.replace_terminal_identity_with_prior_output(
                card,
                expected_terminal_id,
                replacement,
                transcript,
            );
        }
        self.persist();

        match state.kind {
            CardKind::Terminal(session) => {
                self.startup_gate.initial_panes.explicit_action(card);
                self.terminal_recovery.recovery_attempts.remove(&session.id);
                self.cards.insert(card, CardRuntime::Loading);
                let task = self.start_terminal(
                    card,
                    session,
                    exposure == Exposure::Visible,
                    TerminalStartIntent::Retry,
                );
                if let Some(details) = retry_details {
                    self.track_terminal_retry(card, details, task)
                } else {
                    task
                }
            }
            #[cfg(target_os = "linux")]
            CardKind::Browser(session) => {
                self.cards.insert(card, CardRuntime::Loading);
                let Some(factory) = self.browser_factory.clone() else {
                    return cosmic::task::message(Message::InitializeBrowserFactory);
                };
                let profile = match self.browser_launch(card) {
                    browser_agents::Launch::Open(profile) => profile,
                    browser_agents::Launch::Wait => return self.browser_wait_deadline(),
                };
                let (session, draft) = self.browser_start(card, &session, profile.as_ref());
                match spawn_browser(
                    BrowserStart {
                        session: &session,
                        draft: draft.as_ref(),
                        window: None,
                    },
                    profile,
                    self.browser_driven(card),
                    exposure == Exposure::Visible,
                    effective_surface_scale(
                        self.window_geometry.scale_factor,
                        self.settings.ui_scale,
                    ),
                    Some(factory),
                ) {
                    Ok(runtime) => {
                        self.browser_started(card);
                        self.cards
                            .insert(card, CardRuntime::Browser(Box::new(runtime)));
                    }
                    Err(error) => {
                        self.status = Some(self.fail_runtime_notice(
                            Raised::Asked,
                            card,
                            error,
                            PaneFailure::Open,
                        ));
                    }
                }
                Task::none()
            }
            #[cfg(not(target_os = "linux"))]
            CardKind::Browser(_) => {
                unreachable!("browserless retries return before mutating durable state")
            }
            CardKind::Repository(view) => self.attach_repository_pane(card, view),
            CardKind::PullRequests(view) => self.attach_pull_request_pane(card, view),
            CardKind::Chat(session) => {
                let intent = chat_intent.unwrap_or_else(|| self.chat_retry_intent(card, &session));
                self.open_chat(card, session, intent)
            }
            CardKind::Settings | CardKind::Accounts | CardKind::Automations | CardKind::Work => {
                unreachable!("utility panes return before a retry registers them")
            }
        }
    }

    pub(super) fn begin_terminal_teardown(&mut self, handle: TerminalSurface) {
        self.retire_terminal_surface(handle, true);
    }

    /// Drop a terminal surface off the UI thread.
    ///
    /// `terminate` sends `ShutdownTerminal`, which kills the PTY child. A live
    /// Codex switch must not: native chat is attached to that same child, and
    /// the CLI view is the process still sitting on the PTY. Releasing the
    /// surface only detaches this client.
    pub(super) fn retire_terminal_surface(&mut self, handle: TerminalSurface, terminate: bool) {
        let mut index = 0;
        while index < self.terminal_teardowns.len() {
            if self.terminal_teardowns[index].is_finished() {
                let finished = self.terminal_teardowns.swap_remove(index);
                let _ = finished.join();
            } else {
                index += 1;
            }
        }

        if terminate {
            let terminal = handle.terminal_id();
            let fallback = handle.clone();
            match std::thread::Builder::new()
                .name("cagents-terminal-reaper".into())
                .spawn(move || {
                    let _ = handle.shutdown();
                }) {
                Ok(join) => self.terminal_teardowns.push(join),
                Err(error) => {
                    if let Err(shutdown_error) = fallback.shutdown() {
                        let pane = self
                            .durable
                            .cards
                            .iter()
                            .find(|state| {
                                matches!(&state.kind, CardKind::Terminal(session) if session.id == terminal)
                            })
                            .and_then(|state| self.notice_pane_name(state.id))
                            .unwrap_or_else(|| "a closed terminal".to_owned());
                        self.status = Some(TransientNotice::failure(
                            Raised::Background,
                            format!(
                                "Couldn't stop the program in {pane}, so it may still be running. Check for it and end it from a terminal if you need to."
                            ),
                            format!(
                                "{shutdown_error} (after the background stop couldn't start: {error})"
                            ),
                        ));
                    }
                }
            }
            return;
        }

        // Both clones go to the reaper. Dropping one on the UI thread can win
        // the race and join the client worker there, which stalls the frame.
        let companion = handle.clone();
        match std::thread::Builder::new()
            .name("cagents-terminal-reaper".into())
            .spawn(move || {
                handle.release();
                drop(companion);
            }) {
            Ok(join) => self.terminal_teardowns.push(join),
            Err(error) => {
                // Spawn failure drops the closure, and with it both clones.
                tracing::error!(
                    %error,
                    "terminal detach reaper failed; the client detached on the UI thread"
                );
            }
        }
    }
}

/// What a pane failed to do, as a notice headline says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PaneFailure {
    /// Starting or restoring the pane's terminal or browser.
    Open,
    /// Bringing back a pane that was unloaded while out of view.
    Reload,
}

impl PaneFailure {
    /// The headline naming `pane`, which reads after a verb, followed by
    /// `advice` on what to do in the pane, when it offers something.
    pub(super) fn message(self, pane: &str, advice: Option<&str>) -> String {
        let mut message = match self {
            Self::Open => format!("Couldn't open {pane}."),
            Self::Reload => format!("Couldn't reload {pane}."),
        };
        if let Some(advice) = advice {
            message.push(' ');
            message.push_str(advice);
        }
        message
    }
}

/// What a failed pane's controls lead with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FailedPaneLead {
    /// Nothing to press yet: the pane's guidance says why.
    Nothing,
    /// The embedded browser is unavailable, so the system browser opens the
    /// page.
    SystemBrowser,
    /// Retry can't start anything, so the pane offers a new terminal.
    NewTerminal,
    /// The agent's working project is closed, so the pane offers to reopen it.
    ReopenProject,
    /// Retry, under this label.
    Retry(&'static str),
}

/// Where a browser pane's Retry goes when there is no embedded browser.
const SYSTEM_BROWSER_RETRY: &str = "Open in system browser";

/// The window's name outside the application: how many agents wait for the
/// user, the device shown when it is not this one, what the window shows, and
/// the application.
fn window_title(header: &str, device: Option<&str>, waiting: usize) -> String {
    let mut title = String::new();
    if waiting > 0 {
        title.push_str(&format!("({waiting}) "));
    }
    if let Some(device) = device {
        title.push_str(&format!("{device} · "));
    }
    title.push_str(header);
    if header != APPLICATION_NAME {
        title.push_str(WINDOW_TITLE_SEPARATOR);
        title.push_str(APPLICATION_NAME);
    }
    title
}

#[cfg(test)]
#[test]
fn the_window_title_leads_with_how_many_agents_wait() {
    assert_eq!(window_title(APPLICATION_NAME, None, 0), APPLICATION_NAME);
    assert_eq!(
        window_title("Fix login", None, 0),
        format!("Fix login{WINDOW_TITLE_SEPARATOR}{APPLICATION_NAME}")
    );
    assert_eq!(
        window_title("Fix login", Some("Laptop"), 2),
        format!("(2) Laptop · Fix login{WINDOW_TITLE_SEPARATOR}{APPLICATION_NAME}")
    );
}

/// The label of a failed pane's Retry: a browser pane without the embedded
/// browser opens the page in the system browser instead.
pub(super) fn retry_label(browser: bool) -> &'static str {
    if cfg!(not(target_os = "linux")) && browser {
        SYSTEM_BROWSER_RETRY
    } else {
        CommonAction::TryAgain.label()
    }
}
