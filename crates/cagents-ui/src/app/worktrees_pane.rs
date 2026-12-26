//! The Work pane's Worktrees view, as the application drives it: opening it,
//! deriving who works in each checkout, and carrying out its actions through
//! the sidebar's own handlers.
use super::worktree_ui::{ResolveRoot, card_directory};
use super::*;
use crate::model::{ProjectId, WorktreeId};
use crate::worktrees_ui::{Action, Agent, AgentChannel, AgentState, Agents, Effect, Menu, Setup};

impl Cagents {
    /// Shows the Work pane on its checkouts, where the user is.
    pub(super) fn open_worktrees(&mut self) -> Task<Message> {
        self.open_work(true)
    }

    pub(super) fn update_worktrees_ui(&mut self, action: Action) -> Task<Message> {
        let Some(effect) = self.worktrees_ui.update(action) else {
            return Task::none();
        };
        match effect {
            Effect::Focus(control) => {
                iced::widget::operation::focus(control).map(cosmic::Action::App)
            }
            Effect::ReturnFocus(opener) => {
                crate::ui_controls::return_focus(opener).map(cosmic::Action::App)
            }
            Effect::EnterMenu(scope) => {
                crate::ui_controls::enter_popover(scope).map(cosmic::Action::App)
            }
            Effect::Layout(layout) => self.update_work_ui(crate::work_ui::Action::Layout(layout)),
            // The dismiss control leaves with the failure. This pane's row
            // takes the keyboard, not the sidebar's for the same worktree.
            Effect::Sidebar(SidebarAction::DismissWorktreeDeletion {
                project_id,
                worktree_id,
            }) => Task::batch([
                self.dispatch(Message::ProjectUi(
                    super::project_ui::Action::DismissFailedDelete(worktree_id),
                )),
                crate::ui_controls::return_focus(Menu::Worktree(project_id, worktree_id).row_id())
                    .map(cosmic::Action::App),
            ]),
            Effect::Sidebar(SidebarAction::RetryWorktreeDeletion {
                project_id,
                worktree_id,
            }) => {
                let (deletion, next) = self.retry_deletion_in_pane(project_id, worktree_id);
                Task::batch([deletion, next])
            }
            Effect::Sidebar(action) => self.dispatch(Message::Sidebar(action)),
            Effect::FocusPane(card) => self.focus_attention_card(card),
            Effect::SavePullRequestFilter(filter) => {
                let listed = self.refresh_worktrees_pane();
                self.settings.work_pull_request_filter = filter;
                Task::batch([listed, self.save_settings_task(false)])
            }
            Effect::OpenCandidate(id) => self.open_candidates(Some(id)),
            Effect::CreationReasonShown(creation) => {
                self.notices
                    .shown_on_row(NoticeKey::WorktreeCreate(creation));
                Task::none()
            }
            Effect::DeletionReasonShown(worktree) => {
                self.notices
                    .shown_on_row(NoticeKey::WorktreeDelete(worktree));
                Task::none()
            }
        }
    }

    /// Tries a failed deletion again from this pane. The button that does goes
    /// with the failure, and the row can't be pressed while its worktree is
    /// going, so the keyboard goes to the project's actions above it, not to
    /// the sidebar. A reader on the pointer had no keyboard there to lose.
    pub(super) fn retry_deletion_in_pane(
        &mut self,
        project: ProjectId,
        worktree: WorktreeId,
    ) -> (Task<Message>, Task<Message>) {
        let deletion = self.dispatch(Message::ProjectUi(super::project_ui::Action::RetryDelete(
            worktree,
        )));
        let leaves =
            self.project_ui.is_deleting(worktree) && !crate::interaction::pointer_pressed_last();
        let next = if leaves {
            crate::ui_controls::keep_keyboard(
                Menu::Worktree(project, worktree).row_id(),
                Menu::Project(project).actions_id(),
            )
            .map(cosmic::Action::App)
        } else {
            Task::none()
        };
        (deletion, next)
    }

    /// A card kind's names and mark, with the Work pane named for the
    /// checkouts it shows while it shows them.
    pub(super) fn card_labels(&self, kind: Option<&CardKind>) -> CardLabels {
        match kind {
            Some(CardKind::Work) if self.work_ui.shows_worktrees() => CardLabels {
                type_label: "Worktrees",
                icon: Icon::Worktree,
                starting: "Loading worktrees…",
                unavailable: "Worktrees unavailable",
            },
            Some(CardKind::Automations) if self.automation_ui.shows_commands() => CardLabels {
                type_label: "Commands",
                icon: Icon::Command,
                starting: "Loading commands…",
                unavailable: "Commands unavailable",
            },
            Some(CardKind::Work) if self.work_ui.shows_candidates() => CardLabels {
                type_label: "Candidates",
                icon: Icon::DraftPullRequest,
                starting: "Loading candidates…",
                unavailable: "Candidates unavailable",
            },
            _ => card_kind_labels(kind),
        }
    }

    /// Whether this window has the Work pane open on its checkouts.
    pub(super) fn worktrees_pane_open(&self) -> bool {
        self.work_ui.shows_worktrees()
            && self
                .durable
                .cards
                .iter()
                .any(|card| card.kind == CardKind::Work && card.existence.is_open())
    }

    /// Lists the checkouts again when the projects changed, and who works in
    /// each, while a Work pane shows them, on screen or not: a pane scrolled
    /// out of view or in another channel is still current when it returns.
    /// Without one this costs nothing.
    ///
    /// The task gives the keyboard to the row beside one that went with its
    /// menu open, where the menu had it: not after a press of the pointer's,
    /// nor in another pane, nor where something else has it by now.
    pub(super) fn refresh_worktrees_pane(&mut self) -> Task<Message> {
        if !self.worktrees_pane_open() {
            return Task::none();
        }
        let revision = sidebar::SharedRevisioned::revision(&self.sidebar_model.projects);
        let beside = self
            .worktrees_ui
            .refresh(revision, &self.sidebar_model.projects);
        let agents = self.worktree_agents();
        self.worktrees_ui.set_agents(agents);
        let in_front = self
            .workspace
            .focused()
            .and_then(|card| self.card_state(card))
            .is_some_and(|card| card.kind == CardKind::Work);
        beside
            .filter(|_| in_front && !crate::interaction::pointer_pressed_last())
            .map_or_else(Task::none, |row| {
                crate::ui_controls::keep_keyboard(row.clone(), row).map(cosmic::Action::App)
            })
    }

    /// The checkout of the pane the user was last in. Not the sidebar's
    /// followed worktree: a channel scoped to a project's main checkout binds
    /// that one whichever worktree its focused pane works in.
    pub(super) fn worktrees_current(&self) -> Option<(ProjectId, WorktreeId)> {
        self.worktrees_ui.current(
            self.workspace
                .focused()
                .into_iter()
                .chain(self.tab_history.recent().iter().copied()),
        )
    }

    /// Carries a pane's new title to its chips, for a projection that moved
    /// only titles.
    pub(super) fn retitle_worktrees_pane(&mut self) {
        if !self.worktrees_pane_open() {
            return;
        }
        let mut state = std::mem::take(&mut self.worktrees_ui);
        state.retitle(|card| {
            self.card_state(card)
                .map(|card| self.card_display_title(card).to_owned())
        });
        self.worktrees_ui = state;
    }

    /// Every open chat and terminal, under each checkout row its directory is
    /// in, with its channel and how recently the user was in it, for the
    /// view to order and group. A pane in a channel counts as much as one
    /// outside every channel: the view answers who works in a checkout, not
    /// where their pane is filed.
    fn worktree_agents(&self) -> Agents {
        let index = &self.worktree_paths;
        let mut channels = HashMap::new();
        for channel in &self.durable.channels {
            for card in &channel.cards {
                channels.entry(*card).or_insert(channel.id);
            }
        }
        let listed = self
            .durable
            .channels
            .iter()
            .map(|channel| {
                (
                    channel.id,
                    AgentChannel {
                        id: channel.id,
                        ordinal: channel.ordinal,
                    },
                )
            })
            .collect::<HashMap<_, _>>();
        let last_used = self
            .tab_history
            .recent()
            .iter()
            .enumerate()
            .map(|(rank, card)| (*card, rank))
            .collect::<HashMap<_, _>>();
        let mut agents = Agents::new();
        // Deduplicate mirrored panes of the same conversation within each
        // checkout row so project waiting/working totals and session chips
        // match the sidebar and Next decision queue.
        let mut seen_sessions: HashMap<((ProjectId, WorktreeId), TerminalId), usize> =
            HashMap::new();
        for (position, card) in self.durable.cards.iter().enumerate().filter(|(_, card)| {
            card.existence.is_open()
                && !self.card_elsewhere(card.id)
                && !self.closes_out_of_sight(card.id)
        }) {
            let (provider, state) = match &card.kind {
                CardKind::Terminal(session)
                    if crate::upgrade::is_worktree_setup_recipe(&session.launch) =>
                {
                    (
                        None,
                        AgentState::Setup(self.worktree_setup(card.id, session)),
                    )
                }
                kind => match (self.card_agent(card), kind) {
                    (Some((provider, standing)), _) => {
                        (Some(provider), AgentState::Agent(standing))
                    }
                    (None, CardKind::Terminal(session))
                        if super::standing::terminal_occupied(session) =>
                    {
                        (None, AgentState::Shell)
                    }
                    (None, _) => continue,
                },
            };
            // Where the sidebar files the pane: its matched owner or its
            // explicit scope first, so a pane reached through a symlink or
            // scoped to a checkout lists there too, then its directory.
            // A pane in a folder project, outside every repository, works in
            // its folder's row.
            let directory = self
                .worktree_owners
                .get(&card.id)
                .or_else(|| self.durable.card_scopes.get(&card.id))
                .map(PathBuf::as_path)
                .or_else(|| card_directory(card));
            let Some(directory) = directory else {
                continue;
            };
            let folder;
            let rows = match index.folder_row(directory) {
                Some(row) => {
                    folder = [row];
                    &folder[..]
                }
                None => match index.resolve(directory) {
                    Some(root) => index.rows(root),
                    None => continue,
                },
            };
            if rows.is_empty() {
                continue;
            }
            let session_id = match &card.kind {
                CardKind::Chat(session) => Some(session.id),
                CardKind::Terminal(session) => Some(session.id),
                _ => None,
            };
            let agent = Agent {
                card: card.id,
                title: self.card_display_title(card).to_owned(),
                provider,
                state,
                channel: channels
                    .get(&card.id)
                    .and_then(|channel| listed.get(channel))
                    .copied(),
                last_used: last_used.get(&card.id).copied(),
                position,
            };
            for row in rows {
                let list = agents.entry(*row).or_default();
                if let Some(session_id) = session_id
                    && let Some(&existing_index) = seen_sessions.get(&(*row, session_id))
                {
                    let existing = &mut list[existing_index];
                    let replace = agent.state.rank() < existing.state.rank()
                        || (agent.state.rank() == existing.state.rank()
                            && match (agent.last_used, existing.last_used) {
                                (Some(new_rank), Some(old_rank)) => new_rank < old_rank,
                                (Some(_), None) => true,
                                _ => false,
                            });
                    if replace {
                        *existing = agent.clone();
                    }
                    continue;
                }
                let index = list.len();
                list.push(agent.clone());
                if let Some(session_id) = session_id {
                    seen_sessions.insert((*row, session_id), index);
                }
            }
        }
        agents
    }

    /// How far the setup that `card`'s terminal runs got.
    fn worktree_setup(&self, card: CardId, session: &TerminalSession) -> Setup {
        match &session.continuity {
            TerminalContinuity::Live { .. } | TerminalContinuity::DetachedSameBoot { .. } => {
                Setup::Running
            }
            _ if terminal_completed(session) => Setup::Finished,
            _ if terminal_ended(session) => Setup::Failed,
            _ if self.terminal_creation_failed(card) => Setup::NotStarted,
            TerminalContinuity::Failed { .. } => Setup::Failed,
            // Saved, and about to start.
            _ if self.terminal_never_started(card) => Setup::Running,
            _ => Setup::Interrupted,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ChannelId, ProjectChannel};
    use crate::repository::RepositoryId;
    use crate::sidebar::{SidebarProject, SidebarWorktree};

    fn work_cards(app: &Cagents) -> Vec<CardId> {
        app.durable
            .cards
            .iter()
            .filter(|card| card.kind == CardKind::Work && card.existence.is_open())
            .map(|card| card.id)
            .collect()
    }

    #[test]
    fn the_worktrees_view_is_the_work_pane_named_for_what_it_shows() {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        drop(app.update(Message::RunCommand(
            workspace_widget::GlobalShortcut::OpenWorktrees,
        )));
        let [pane] = work_cards(&app)[..] else {
            panic!("one Work pane opened");
        };
        assert_eq!(app.workspace.focused(), Some(pane));
        assert!(app.work_ui.shows_worktrees());
        let card = app.card_state(pane).unwrap();
        assert_eq!(app.card_display_title(card), "Worktrees");

        // The sidebar's Work board shows the same pane on its board.
        drop(app.update(Message::Sidebar(SidebarAction::OpenWork)));
        assert_eq!(work_cards(&app), [pane], "still one pane");
        assert!(!app.work_ui.shows_worktrees());
        let card = app.card_state(pane).unwrap();
        assert_eq!(app.card_display_title(card), "Work");

        // And the palette's command shows the checkouts again.
        drop(app.open_worktrees());
        assert_eq!(work_cards(&app), [pane]);
        assert!(app.work_ui.shows_worktrees());
    }

    #[test]
    fn a_checkout_lists_the_panes_working_in_it_with_their_channel() {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let project = ProjectId::new();
        let main = WorktreeId::new();
        let feature = WorktreeId::new();
        app.sidebar_model.projects.push(SidebarProject::new(
            project,
            RepositoryId::new(),
            "repo".into(),
            "/repo".into(),
            vec![
                SidebarWorktree::from_durable(main, "/repo".into(), Some("main".into())),
                SidebarWorktree::from_durable(
                    feature,
                    "/repo-feature".into(),
                    Some("feature".into()),
                ),
            ],
            vec![],
        ));
        // A shell in a subdirectory of the feature worktree, filed in a
        // channel.
        let shell = app.durable.cards[0].id;
        if let CardKind::Terminal(session) = &mut app.card_state_mut(shell).unwrap().kind {
            session.launch.working_directory = "/repo-feature/src".into();
        }
        let channel = ChannelId::new();
        Arc::make_mut(&mut app.durable)
            .channels
            .push(ProjectChannel {
                id: channel,
                project_id: project,
                title: "release".into(),
                title_source: Default::default(),
                ordinal: 0,
                shared: false,
                cards: vec![shell],
                focused: Some(shell),
                checkout: None,
            });

        // Nothing is derived while the view is closed.
        drop(app.project_workspace(false));
        assert!(app.worktrees_ui.agents().is_empty());

        drop(app.open_worktrees());
        drop(app.project_workspace(false));
        let agents = app.worktrees_ui.agents().clone();
        let listed = &agents[&(project, feature)];
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].card, shell);
        assert_eq!(listed[0].state, AgentState::Shell);
        assert_eq!(listed[0].channel.map(|filed| filed.id), Some(channel));
        assert!(!agents.contains_key(&(project, main)));

        // A pane scoped to a checkout lists there, as the sidebar files it,
        // whatever directory it started in.
        Arc::make_mut(&mut app.durable)
            .card_scopes
            .insert(shell, "/repo".into());
        drop(app.project_workspace(false));
        let agents = app.worktrees_ui.agents();
        assert_eq!(agents[&(project, main)][0].card, shell);
        assert!(!agents.contains_key(&(project, feature)));

        // Pressing it goes to the pane.
        drop(app.update(Message::WorktreesUi(Action::FocusPane(shell))));
        assert_eq!(app.workspace.focused(), Some(shell));

        // Back in the view, which is now the focused pane, the checkout that
        // pane works in is the current one.
        drop(app.update(Message::RunCommand(
            workspace_widget::GlobalShortcut::OpenWorktrees,
        )));
        drop(app.project_workspace(false));
        assert_ne!(app.workspace.focused(), Some(shell));
        assert_eq!(app.worktrees_current(), Some((project, main)));
        // And lists it as a pane the user has been in, for its order.
        assert!(
            app.worktrees_ui.agents()[&(project, main)][0]
                .last_used
                .is_some()
        );
    }

    #[test]
    fn a_new_worktree_shows_how_its_setup_went() {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let project = ProjectId::new();
        let feature = WorktreeId::new();
        app.sidebar_model.projects.push(SidebarProject::new(
            project,
            RepositoryId::new(),
            "repo".into(),
            "/repo".into(),
            vec![SidebarWorktree::from_durable(
                feature,
                "/repo-feature".into(),
                Some("feature".into()),
            )],
            vec![],
        ));
        let card = app.durable.cards[0].id;
        let recipe = super::super::worktree_dialog::worktree_setup_launch_recipe(
            "/repo-feature".into(),
            "npm ci".into(),
        );
        let ended = |code| TerminalContinuity::RelaunchAvailable {
            recipe: recipe.clone(),
            last_exit: Some(terminal_exit(code, None)),
        };
        let unstarted = TerminalContinuity::RelaunchAvailable {
            recipe: recipe.clone(),
            last_exit: None,
        };
        if let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind {
            session.launch = recipe.clone();
        }
        drop(app.open_worktrees());
        let shown = |app: &mut Cagents, continuity: &TerminalContinuity| {
            if let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind {
                session.continuity = continuity.clone();
            }
            drop(app.project_workspace(false));
            app.worktrees_ui.agents()[&(project, feature)][0].state
        };

        assert_eq!(
            shown(&mut app, &ended(0)),
            AgentState::Setup(Setup::Finished)
        );
        assert_eq!(shown(&mut app, &ended(1)), AgentState::Setup(Setup::Failed));
        // A restart lost it.
        assert_eq!(
            shown(&mut app, &unstarted),
            AgentState::Setup(Setup::Interrupted)
        );
        // New, and waiting for its terminal.
        Arc::make_mut(&mut app.durable)
            .pending_terminal_creations
            .insert(card);
        assert_eq!(
            shown(&mut app, &unstarted),
            AgentState::Setup(Setup::Running)
        );
        app.cards.insert(
            card,
            CardRuntime::Failed(terminal_failure::Failure::Generic("refused".into())),
        );
        assert_eq!(
            shown(&mut app, &unstarted),
            AgentState::Setup(Setup::NotStarted)
        );
    }

    #[test]
    fn a_pane_in_a_folder_project_lists_under_its_folder_not_a_repository_inside() {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let folder = SidebarProject::new(
            ProjectId::new(),
            RepositoryId::new(),
            "notes".into(),
            "/notes".into(),
            vec![],
            vec![],
        )
        .with_kind(crate::model::ProjectKind::Folder);
        let key = folder.folder_key().unwrap();
        let root = (key.project_id, key.worktree_id);
        let nested = ProjectId::new();
        let nested_main = WorktreeId::new();
        app.sidebar_model.projects.push(folder);
        app.sidebar_model.projects.push(SidebarProject::new(
            nested,
            RepositoryId::new(),
            "site".into(),
            "/notes/site".into(),
            vec![SidebarWorktree::from_durable(
                nested_main,
                "/notes/site".into(),
                Some("main".into()),
            )],
            vec![],
        ));
        let shell = app.durable.cards[0].id;
        let work_in = |app: &mut Cagents, directory: &str| {
            if let CardKind::Terminal(session) = &mut app.card_state_mut(shell).unwrap().kind {
                session.launch.working_directory = directory.into();
            }
            // As a pane started there would be: its owner is matched once.
            app.worktree_owners.remove(&shell);
            drop(app.project_workspace(false));
        };
        drop(app.open_worktrees());

        work_in(&mut app, "/notes/drafts");
        let agents = app.worktrees_ui.agents();
        assert_eq!(
            agents.get(&root).map(|listed| listed[0].card),
            Some(shell),
            "{agents:?}"
        );
        assert!(!agents.contains_key(&(nested, nested_main)));
        assert_eq!(app.worktrees_ui.current([shell]), Some(root));

        work_in(&mut app, "/notes/site/src");
        let agents = app.worktrees_ui.agents();
        assert_eq!(agents[&(nested, nested_main)][0].card, shell);
        assert!(
            !agents.contains_key(&root),
            "a repository inside the folder holds its own panes"
        );

        work_in(&mut app, "/elsewhere");
        assert!(app.worktrees_ui.agents().is_empty());

        // A folder opened inside a repository holds its own directories.
        let work = ProjectId::new();
        let work_main = WorktreeId::new();
        app.sidebar_model.projects.push(SidebarProject::new(
            work,
            RepositoryId::new(),
            "work".into(),
            "/work".into(),
            vec![SidebarWorktree::from_durable(
                work_main,
                "/work".into(),
                Some("main".into()),
            )],
            vec![],
        ));
        let inner = SidebarProject::new(
            ProjectId::new(),
            RepositoryId::new(),
            "scratch".into(),
            "/work/scratch".into(),
            vec![],
            vec![],
        )
        .with_kind(crate::model::ProjectKind::Folder);
        let inner_key = inner.folder_key().unwrap();
        app.sidebar_model.projects.push(inner);
        work_in(&mut app, "/work/scratch/a");
        let agents = app.worktrees_ui.agents();
        assert_eq!(
            agents
                .get(&(inner_key.project_id, inner_key.worktree_id))
                .map(|listed| listed[0].card),
            Some(shell),
            "{agents:?}"
        );
        assert!(!agents.contains_key(&(work, work_main)));
        work_in(&mut app, "/work/src");
        assert_eq!(app.worktrees_ui.agents()[&(work, work_main)][0].card, shell);
    }

    /// Dismissing a failed deletion here leaves the keyboard on the row here,
    /// not on the sidebar's row for the same worktree.
    #[test]
    fn dismissing_a_failed_deletion_keeps_the_keyboard_in_the_pane() {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let (project_id, worktree_id) = (ProjectId::new(), WorktreeId::new());
        let mut dismiss = || {
            app.update_worktrees_ui(Action::Sidebar(SidebarAction::DismissWorktreeDeletion {
                project_id,
                worktree_id,
            }))
        };
        let row = Menu::Worktree(project_id, worktree_id).row_id();
        assert!(crate::app::tests::task_focuses(dismiss(), &row).0);
        let sidebar = sidebar::selection_row_focus_id(sidebar::SelectionRow::Worktree(
            project_id,
            worktree_id,
        ));
        assert!(!crate::app::tests::task_focuses(dismiss(), &sidebar).0);
    }

    /// A worktree deleted while its menu, opened by key, has the keyboard
    /// leaves it to the row beside.
    #[test]
    fn a_worktree_deleted_under_its_menu_leaves_the_keyboard_beside_it() {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let project = ProjectId::new();
        let [main, feature] = [WorktreeId::new(), WorktreeId::new()];
        app.sidebar_model.projects.push(SidebarProject::new(
            project,
            RepositoryId::new(),
            "repo".into(),
            "/repo".into(),
            vec![
                SidebarWorktree::from_durable(main, "/repo".into(), Some("main".into())),
                SidebarWorktree::from_durable(
                    feature,
                    "/repo-feature".into(),
                    Some("feature".into()),
                ),
            ],
            vec![],
        ));
        drop(app.open_worktrees());
        drop(app.project_workspace(false));
        drop(
            app.update(Message::WorktreesUi(Action::RowMenu(Menu::Worktree(
                project, feature,
            )))),
        );
        for listed in app.sidebar_model.projects.iter_mut() {
            listed.worktrees.retain(|worktree| worktree.id != feature);
        }
        let row = Menu::Worktree(project, main).row_id();
        let drawn = widget::button::custom(iced::widget::Space::new())
            .id(row.clone())
            .on_press(Message::WorktreesUi(Action::Menu(None)));
        let task = app.refresh_worktrees_pane();
        assert_eq!(
            crate::app::tests::focused_element(drawn.into(), task),
            Some(row)
        );
    }

    #[test]
    fn a_dialog_refuses_the_views_actions_but_not_closing_its_menu() {
        assert!(super::super::user_workspace_message_blocked_while_modal(
            &Message::WorktreesUi(Action::Filter(
                crate::ui_controls::search_toggle::Event::Input("x".into())
            ))
        ));
        assert!(!super::super::user_workspace_message_blocked_while_modal(
            &Message::WorktreesUi(Action::Menu(None))
        ));
    }

    #[test]
    fn mirrored_chat_panes_and_remote_cards_do_not_inflate_worktree_agents() {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let project = ProjectId::new();
        let main = WorktreeId::new();
        app.sidebar_model.projects.push(SidebarProject::new(
            project,
            RepositoryId::new(),
            "repo".into(),
            "/repo".into(),
            vec![SidebarWorktree::from_durable(
                main,
                "/repo".into(),
                Some("main".into()),
            )],
            vec![],
        ));
        let session = crate::chat::Session {
            id: TerminalId::new(),
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Claude,
                recipe: crate::model::LaunchRecipe {
                    program: "/bin/sh".into(),
                    arguments: Vec::new(),
                    working_directory: "/repo".into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                session_id: None,
                draft_model: None,
            },
            proof: None,
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        };
        let first = CardId::new();
        let mirror = CardId::new();
        let durable = Arc::make_mut(&mut app.durable);
        durable.cards.push(CardState {
            id: first,
            generation: 1,
            title: "Shared chat".into(),
            width_fraction: 0.5,
            existence: crate::model::Existence::Open,
            kind: CardKind::Chat(session.clone()),
        });
        durable.cards.push(CardState {
            id: mirror,
            generation: 1,
            title: "Shared chat".into(),
            width_fraction: 0.5,
            existence: crate::model::Existence::Open,
            kind: CardKind::Chat(session),
        });
        app.sidebar_state.set_card_activity(
            first,
            crate::agent::Activity::new(
                crate::agent::Provider::Claude,
                crate::agent::ActivityState::Plan,
            ),
        );
        app.sidebar_state.set_card_activity(
            mirror,
            crate::agent::Activity::new(
                crate::agent::Provider::Claude,
                crate::agent::ActivityState::Plan,
            ),
        );
        drop(app.open_worktrees());
        drop(app.project_workspace(false));

        let listed = app
            .worktrees_ui
            .agents()
            .get(&(project, main))
            .expect("waiting conversation listed once");
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert!(listed[0].state.waits_on_user());

        // A card hosted on another window/device is excluded from this window's
        // Worktrees counts, matching Next decision and the sidebar.
        super::device_keys::place_card_on(&mut app, first, super::device_keys::away());
        super::device_keys::place_card_on(&mut app, mirror, super::device_keys::away());
        drop(app.project_workspace(false));
        assert!(
            app.worktrees_ui.agents().get(&(project, main)).is_none(),
            "cards on another device should not count on this host"
        );
    }
}
