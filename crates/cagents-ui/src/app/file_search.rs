//! Searching the text of a worktree's files from its inspector: what runs
//! the search, and what shows its matches in the editor.
//!
//! See [`project_search_ui`] for the view and what it keeps.
use super::*;
use crate::project_search::{self, Buffers, Match};
use crate::project_search_ui::{self, Action, Effect, State, View};
use crate::repository::CancellationToken;
use context_sections::WorkspaceView;
use repository_widget::{MatchMiss, MatchTarget};
use std::ops::ControlFlow;

/// How long typing pauses before it is searched for.
const PAUSE: Duration = Duration::from_millis(150);
/// How long a match stays chosen before the editor shows it, so holding an
/// arrow key passes over files rather than opening each.
const SETTLE: Duration = Duration::from_millis(90);
/// How often matches are listed while more are looked for.
const BATCH: Duration = Duration::from_millis(80);
/// The matches in the first screenful, listed as soon as they are found.
const FIRST_BATCH: usize = 40;
/// The inspector's height beside the list: the sections above it, and the
/// search's own field and controls.
const LIST_ROOM: f32 = 300.0;
const MIN_LIST: f32 = 200.0;

/// One pane's search, of the worktree its inspector is on. Two panes on one
/// worktree search apart: each has its own place in its own list.
pub(super) struct Search {
    key: ActiveWorktreeKey,
    state: State,
    running: Option<CancellationToken>,
}

impl Search {
    fn stop(&mut self) {
        if let Some(running) = self.running.take() {
            running.cancel();
        }
    }
}

impl Drop for Search {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Default)]
pub(super) struct Searches {
    panes: HashMap<CardId, Search>,
    /// The editors a match was gone to in, and the pane it was found from.
    went: HashMap<CardId, CardId>,
    /// What a pane that hasn't searched shows.
    blank: State,
}

/// Tells the search's controls in `card` from another pane's.
fn scope(card: CardId) -> Arc<str> {
    card.to_string().into()
}

fn after(wait: Duration, card: CardId, action: Action) -> Task<Message> {
    cosmic::task::future(async move {
        tokio::time::sleep(wait).await;
        Message::FileSearch(card, action)
    })
}

/// Puts the keyboard in the search field, with what is in it selected when
/// the search is opened, so typing starts over.
fn focus_field(card: CardId, select: bool) -> Task<Message> {
    let id = project_search_ui::field_id(&scope(card));
    let focus = iced::widget::operation::focus(id.clone());
    if select {
        focus.chain(iced::widget::operation::select_all(id))
    } else {
        focus
    }
    .map(cosmic::Action::App)
}

impl Cagents {
    /// Whether this window reads its worktrees' files itself. Another
    /// device's are read through it, a file at a time.
    pub(super) fn offers_file_search() -> bool {
        !crate::device::is_remote()
    }

    /// The worktree a search from `card`'s inspector looks in.
    fn file_search_key(&self, card: CardId) -> Option<ActiveWorktreeKey> {
        if !Self::offers_file_search() || !self.pane_has_inspector(card) {
            return None;
        }
        let scope = self.work_summary(card).scope;
        self.pane_worktree_key(card, &scope)
    }

    /// The pane whose inspector a search is made in: one already showing
    /// the search of the worktree in front, so the list a match was opened
    /// from is what comes back, or else the pane in front.
    pub(super) fn file_search_pane(&self) -> Option<CardId> {
        let focused = self.workspace.focused()?;
        let key = self.file_search_key(focused)?;
        let shows = |card: CardId| {
            self.pane_inspectors.is_visible(card)
                && self.workspace_open(card)
                && self.workspace_view_for(card) == WorkspaceView::Search
                && self
                    .file_searches
                    .panes
                    .get(&card)
                    .is_some_and(|search| search.key == key && !search.state.query().is_empty())
        };
        if shows(focused) {
            return Some(focused);
        }
        self.workspace
            .mounted_visibility()
            .map(|(card, _)| card)
            .find(|card| shows(*card))
            .or(Some(focused))
    }

    /// The search of `card`'s inspector, for a test to read.
    #[cfg(test)]
    pub(super) fn file_search_state(&self, card: CardId) -> &State {
        &self.file_searches.panes[&card].state
    }

    /// Opens the search of files with the keyboard in its field, looking for
    /// what is selected in the editor in front.
    pub(super) fn search_files(&mut self) -> Task<Message> {
        if let Some(device) = crate::device::selected() {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                format!(
                    "The text of files on {} can't be searched from here yet.",
                    device.name
                ),
            ));
            return Task::none();
        }
        let Some(card) = self.file_search_pane() else {
            return Task::none();
        };
        let selected = self
            .workspace
            .focused()
            .and_then(|card| match self.cards.get(&card)? {
                CardRuntime::Repository(runtime) => runtime.selected_text(),
                _ => None,
            })
            .filter(|text| !text.trim().is_empty() && !text.contains('\n'));
        // The match the reader is coming back from: its search stays as it
        // was, with the place in it.
        let words = selected.filter(|text| {
            !self
                .file_searches
                .panes
                .get(&card)
                .is_some_and(|search| search.state.chose(text))
        });
        let focus = if self.workspace.focused() == Some(card) {
            Task::none()
        } else {
            self.focus_pane(card)
        };
        let show = self.handle_context_section(context_sections::Action::ShowIn {
            card,
            view: WorkspaceView::Search,
        });
        let reveal = self.reveal_context_section(card, context_sections::Section::Workspace);
        let search = match words {
            Some(words) => {
                let effects = self
                    .file_search_mut(card)
                    .map(|search| search.state.search_for(words))
                    .unwrap_or_default();
                self.file_search_effects(card, effects)
            }
            None => Task::none(),
        };
        Task::batch([
            focus,
            show,
            reveal,
            search,
            // Asked for apart, so it follows what gives the pane the keyboard
            // as the palette closes.
            cosmic::task::message(Message::FileSearch(card, Action::Field { select: true })),
        ])
    }

    /// `card`'s search, begun afresh when its inspector is on another
    /// worktree than it was.
    fn file_search_mut(&mut self, card: CardId) -> Option<&mut Search> {
        let key = self.file_search_key(card)?;
        let search = self
            .file_searches
            .panes
            .entry(card)
            .or_insert_with(|| Search {
                key: key.clone(),
                state: State::default(),
                running: None,
            });
        if search.key != key {
            *search = Search {
                key,
                state: State::default(),
                running: None,
            };
        }
        Some(search)
    }

    /// Ends the search of a pane that has closed.
    pub(super) fn forget_file_search(&mut self, card: CardId) {
        self.file_searches.panes.remove(&card);
        self.file_searches
            .went
            .retain(|editor, from| *editor != card && *from != card);
    }

    /// Gives the keyboard back to the search the match in the editor in
    /// front was gone to from. `None` once the reader has moved on from the
    /// match, or its search is no longer shown.
    pub(super) fn return_to_file_search(&mut self) -> Option<Task<Message>> {
        let card = self.workspace.focused()?;
        let from = *self.file_searches.went.get(&card)?;
        let CardRuntime::Repository(runtime) = self.cards.get(&card)? else {
            return None;
        };
        let selected = runtime.selected_text()?;
        // An inspector that stepped aside for the match comes back; one the
        // person closed stays closed.
        let aside = self.pane_inspectors.is_deferred(from) && !self.pane_inspectors.is_open(from);
        if self.pane_content_inputs_blocked(card)
            || !(aside || self.pane_inspectors.is_open(from))
            || !self.workspace_open(from)
            || self.workspace_view_for(from) != WorkspaceView::Search
            || !self.file_searches.panes.get(&from)?.state.chose(&selected)
        {
            return None;
        }
        self.file_searches.went.remove(&card);
        let focus = self.focus_pane(from);
        let shown = self.keep_file_search_shown(from);
        Some(Task::batch([
            focus,
            shown,
            cosmic::task::message(Message::FileSearch(from, Action::Field { select: false })),
        ]))
    }

    pub(super) fn handle_file_search(&mut self, card: CardId, action: Action) -> Task<Message> {
        if let Action::Field { select } = action {
            return if self.workspace_view_for(card) == WorkspaceView::Search {
                focus_field(card, select)
            } else {
                Task::none()
            };
        }
        let Some(search) = self.file_search_mut(card) else {
            return Task::none();
        };
        let effects = search.state.update(action);
        self.file_search_effects(card, effects)
    }

    fn file_search_effects(&mut self, card: CardId, effects: Vec<Effect>) -> Task<Message> {
        Task::batch(
            effects
                .into_iter()
                .map(|effect| self.file_search_effect(card, effect))
                .collect::<Vec<_>>(),
        )
    }

    fn file_search_effect(&mut self, card: CardId, effect: Effect) -> Task<Message> {
        match effect {
            Effect::Pause(ticket) => after(PAUSE, card, Action::Due(ticket)),
            Effect::Stop => {
                if let Some(search) = self.file_searches.panes.get_mut(&card) {
                    search.stop();
                }
                Task::none()
            }
            Effect::Search(ticket) => self.run_file_search(card, ticket),
            Effect::Reveal { offset, settle } => Task::batch([
                iced::widget::scrollable::scroll_to(
                    project_search_ui::list_id(&scope(card)),
                    iced::widget::scrollable::AbsoluteOffset {
                        x: None,
                        y: Some(offset),
                    },
                )
                .map(cosmic::Action::App),
                after(SETTLE, card, Action::Settled(settle)),
            ]),
            Effect::Rewind => iced::widget::scrollable::scroll_to(
                project_search_ui::list_id(&scope(card)),
                iced::widget::scrollable::AbsoluteOffset {
                    x: None,
                    y: Some(0.0),
                },
            )
            .map(cosmic::Action::App),
            Effect::Field => focus_field(card, false),
            Effect::Show { index, focus } => self.show_file_match(card, index, focus),
        }
    }

    fn run_file_search(&mut self, card: CardId, ticket: u64) -> Task<Message> {
        let Some(key) = self
            .file_searches
            .panes
            .get(&card)
            .map(|search| search.key.clone())
        else {
            return Task::none();
        };
        let root = key.canonical_path;
        // The reader sees a file's unsaved text, so that is what is searched.
        let buffers: Buffers = self
            .cards
            .values()
            .filter_map(|runtime| match runtime {
                CardRuntime::Repository(runtime) => {
                    let path = runtime.descriptor.worktree.join(runtime.selected_path()?);
                    let path = path.strip_prefix(&root).ok()?.to_path_buf();
                    Some((path, runtime.unsaved_text()?))
                }
                _ => None,
            })
            .collect();
        let Some(search) = self.file_searches.panes.get_mut(&card) else {
            return Task::none();
        };
        search.stop();
        let cancellation = CancellationToken::default();
        search.running = Some(cancellation.clone());
        let (query, options) = search.state.request();
        let (query, options) = (query.to_owned(), options.clone());
        use cosmic::iced::futures::SinkExt;
        cosmic::task::stream(cosmic::iced::stream::channel(
            4,
            async move |mut output: cosmic::iced::futures::channel::mpsc::Sender<Message>| {
                let (sender, receiver) = async_channel::bounded::<Vec<Match>>(4);
                let work = async {
                    tokio::task::spawn_blocking(move || {
                        let mut found = Vec::new();
                        let mut listed = false;
                        let mut since = Instant::now();
                        let outcome = project_search::search(
                            &root,
                            &query,
                            &options,
                            &buffers,
                            &cancellation,
                            |matched| {
                                found.push(matched);
                                if since.elapsed() < BATCH && (listed || found.len() < FIRST_BATCH)
                                {
                                    return ControlFlow::Continue(());
                                }
                                listed = true;
                                since = Instant::now();
                                // Nobody is left to list them once the
                                // window has gone.
                                match sender.send_blocking(std::mem::take(&mut found)) {
                                    Ok(()) => ControlFlow::Continue(()),
                                    Err(_) => ControlFlow::Break(()),
                                }
                            },
                        );
                        if !found.is_empty() {
                            let _ = sender.send_blocking(found);
                        }
                        outcome
                    })
                    .await
                    .unwrap_or_else(|error| Err(format!("The search stopped: {error}")))
                };
                let mut lists = output.clone();
                let forward = async {
                    while let Ok(found) = receiver.recv().await {
                        let action = Action::Found(ticket, found);
                        let _ = lists.send(Message::FileSearch(card, action)).await;
                    }
                };
                let (outcome, ()) = cosmic::iced::futures::future::join(work, forward).await;
                let action = Action::Finished(ticket, outcome);
                let _ = output.send(Message::FileSearch(card, action)).await;
            },
        ))
    }

    /// Brings `card`'s inspector, on its search, back over the pane's content
    /// if it stepped aside for want of room.
    fn keep_file_search_shown(&mut self, card: CardId) -> Task<Message> {
        self.sync_pane_inspectors();
        self.uncover_inspector(card).unwrap_or_else(Task::none)
    }

    /// Shows a match in the editor: the pane that has its file open, or the
    /// browser beside, which the next match then takes, so moving through
    /// them opens one pane and not one for each.
    fn show_file_match(&mut self, from: CardId, index: usize, focus: bool) -> Task<Message> {
        let Some(search) = self.file_searches.panes.get(&from) else {
            return Task::none();
        };
        let Some(found) = search.state.found(index).cloned() else {
            return Task::none();
        };
        let key = search.key.clone();
        let target = Box::new(MatchTarget {
            line: found.line,
            range: found.range,
            text: found.snippet,
            text_start: found.snippet_start,
            to_line_end: found.to_line_end,
            neighbours: found.neighbours,
        });
        let mut path = found.path;
        let editing = self.repository_editing(&key.canonical_path, &path, Some(from));
        let editing_path = editing.and_then(|card| match self.cards.get(&card) {
            // Its own name for the file, which may be through a link.
            Some(CardRuntime::Repository(runtime)) => runtime.selected_path().map(Path::to_owned),
            _ => None,
        });
        if let Some(open) = editing_path {
            path = open;
        }
        // In Workspace/Slots mode, a non-focusing preview (`!focus`) keeps
        // `from` and its search field in place: never replace `from`'s slot,
        // never send `OpenMatch` to an offscreen/released pane, and never
        // spawn a card that `reconcile_slots` would immediately evict.
        if self.slots_shown()
            && !focus
            && let Some(card) = editing
            && self.workspace.card(card).is_none()
        {
            return Task::none();
        }
        let destination = editing.or_else(|| {
            if self.slots_shown() && !focus {
                self.repository_strip_destination(&key.canonical_path, &path, Some(from))
            } else {
                self.repository_panel_destination(&key.canonical_path, &path, Some(from))
            }
        });
        let Some(card) = destination else {
            if self.slots_shown() && !focus {
                return Task::none();
            }
            // A new chat nothing was written in would give way to the editor,
            // and take the search with it.
            self.keep_default_chat(from);
            let (card, opened) = self.add_repository_card(
                key.project_id,
                key.canonical_path.clone(),
                key.canonical_path,
                Some(from),
            );
            self.pending_panel_open = Some(PendingPanelOpen {
                card,
                path,
                ignored: false,
                found: Some((target, focus)),
            });
            // The room the editor takes would push the search aside, and the
            // rest of its matches with it.
            let keep = self.keep_file_search_shown(from);
            if focus {
                self.file_searches.went.insert(card, from);
                return Task::batch([opened, keep]);
            }
            // The pane opens beside the search, which keeps the keyboard.
            let back = self.focus_pane(from);
            return Task::batch([
                opened,
                keep,
                back,
                cosmic::task::message(Message::FileSearch(from, Action::Field { select: false })),
            ]);
        };
        let was_attached = matches!(self.cards.get(&card), Some(CardRuntime::Repository(_)));
        let reveal = if focus {
            self.reveal_repository_pane(card, Some(from))
        } else if !was_attached
            && let Some(CardKind::Repository(view)) =
                self.card_state(card).map(|state| state.kind.clone())
        {
            self.attach_repository_pane(card, view)
        } else {
            Task::none()
        };
        let attached_now =
            !was_attached && matches!(self.cards.get(&card), Some(CardRuntime::Repository(_)));
        let waiting = attached_now
            || self
                .pending_panel_open
                .as_ref()
                .is_some_and(|open| open.card == card);
        let open = if waiting {
            self.pending_panel_open = Some(PendingPanelOpen {
                card,
                path,
                ignored: false,
                found: Some((target, focus)),
            });
            Task::none()
        } else {
            self.dispatch(Message::Repository(RepositoryAction::OpenMatch {
                card,
                path,
                target,
                focus,
            }))
        };
        if !focus {
            return Task::batch([reveal, open]);
        }
        self.file_searches.went.insert(card, from);
        Task::batch([reveal, open])
    }

    /// Says why the editor doesn't show the match that was asked for.
    pub(super) fn file_match_missed(&mut self, card: CardId, miss: MatchMiss) {
        let name = match self.cards.get(&card) {
            Some(CardRuntime::Repository(runtime)) => runtime
                .selected_path()
                .and_then(Path::file_name)
                .map(|name| name.to_string_lossy().into_owned()),
            _ => None,
        }
        .unwrap_or_else(|| "The file".into());
        let notice = TransientNotice::warning(
            Raised::Asked,
            match miss {
                MatchMiss::Changed => {
                    format!("{name} changed since the search, and this match is gone.")
                }
                MatchMiss::Moved => {
                    format!(
                        "{name} changed since the search. This is the nearest line with the same text."
                    )
                }
                MatchMiss::Busy => {
                    format!("{name} is being saved or compared. Try again in a moment.")
                }
                MatchMiss::NotText => {
                    format!("{name} isn’t shown as text here, so its match isn’t either.")
                }
            },
        );
        if miss == MatchMiss::Busy {
            self.report_wait(Wait::Line(card), notice);
        } else {
            self.status = Some(notice);
        }
    }

    /// `card`'s search of its worktree's files.
    pub(super) fn file_search_view(&self, card: CardId) -> Element<'_, Message> {
        let Some(key) = self.file_search_key(card) else {
            return iced::widget::Space::new().into();
        };
        let state = self
            .file_searches
            .panes
            .get(&card)
            .filter(|search| search.key == key)
            .map_or(&self.file_searches.blank, |search| &search.state);
        let worktree = key
            .canonical_path
            .file_name()
            .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
        state
            .view_in(View {
                scope: scope(card),
                worktree,
                modal_open: self.modal_is_open(),
                room: (self.body_height() - LIST_ROOM).max(MIN_LIST),
                font: cagents_ui_terminal::monospace_font(self.settings.editor_font_family()),
            })
            .map(move |action| Message::FileSearch(card, action))
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::app::tests::{context_inspector_test_app, repository_runtime as runtime};
    use cosmic::iced::futures::StreamExt;

    async fn settle(app: &mut Cagents, task: Task<Message>) {
        let mut pending = vec![task];
        while let Some(task) = pending.pop() {
            let Some(mut stream) = iced::runtime::task::into_stream(task) else {
                continue;
            };
            while let Some(action) = stream.next().await {
                if let iced::runtime::Action::Output(cosmic::Action::App(
                    message @ (Message::Repository(_) | Message::FileSearch(..)),
                )) = action
                {
                    pending.push(app.update(message));
                }
            }
        }
    }

    /// Shows a match as an update does, which projects what it changed.
    fn show(app: &mut Cagents, from: CardId, index: usize, focus: bool) -> Task<Message> {
        let task = app.show_file_match(from, index, focus);
        Task::batch([task, app.project_workspace(true)])
    }

    /// The match of "tide" on `line`, between empty lines or the file's ends
    /// except for `before`.
    fn found(path: &str, line: usize, before: &str, text: &str) -> Match {
        Match {
            path: path.into(),
            line,
            range: 0..4,
            snippet: text.into(),
            snippet_start: 0,
            to_line_end: true,
            neighbours: project_search::neighbours(before, ""),
        }
    }

    /// A search for "tide" that has found three files' matches.
    fn searched() -> State {
        let mut state = State::default();
        let [Effect::Search(ticket)] = state.search_for("tide".into())[..] else {
            panic!("new words are searched for");
        };
        state.update(Action::Found(
            ticket,
            vec![
                found("one.txt", 0, "", "tide one"),
                found("two.txt", 1, "first", "tide two"),
                found("three.txt", 0, "", "tide three"),
            ],
        ));
        state
    }

    /// Has `card`'s inspector show the search of its checkout's files.
    pub(in crate::app) fn show_found_files(app: &mut Cagents, card: CardId) {
        let key = app.file_search_key(card).expect("the pane has a checkout");
        app.pane_inspectors
            .set_workspace_view(card, super::super::context_sections::WorkspaceView::Search);
        app.file_searches.panes.insert(
            card,
            Search {
                key,
                state: searched(),
                running: None,
            },
        );
    }

    /// Going from match to match shows each in one pane beside the search,
    /// and a file with unsaved text keeps both its pane and its text.
    #[tokio::test]
    async fn matches_share_one_pane_and_leave_unsaved_text_alone() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        for (name, text) in [
            ("one.txt", "tide one\n"),
            ("two.txt", "first\ntide two\n"),
            ("three.txt", "tide three\n"),
        ] {
            std::fs::write(root.join(name), text).unwrap();
        }
        assert!(
            std::process::Command::new("git")
                .args(["init", "--quiet"])
                .current_dir(&root)
                .status()
                .unwrap()
                .success()
        );
        let mut app = context_inspector_test_app(true);
        app.settings.editor_auto_save = false;
        app.workspace.resize_viewport(1200.0);
        let from = app.workspace.focused().unwrap();
        app.file_searches.panes.insert(
            from,
            Search {
                key: ActiveWorktreeKey {
                    project_id: ProjectId::new(),
                    worktree_id: sidebar::test_support::main_key().worktree_id,
                    canonical_path: root.clone(),
                },
                state: searched(),
                running: None,
            },
        );

        let task = show(&mut app, from, 0, false);
        settle(&mut app, task).await;
        let panes: Vec<_> = app.workspace.order().collect();
        let [search, preview] = panes[..] else {
            panic!("the match opens one pane: {panes:?}");
        };
        assert_eq!(search, from);
        assert_eq!(app.workspace.focused(), Some(from));
        let text = |app: &Cagents, card| runtime(app, card).editor_text();
        assert_eq!(text(&app, preview).as_deref(), Some("tide one\n"));

        let task = show(&mut app, from, 1, false);
        settle(&mut app, task).await;
        assert_eq!(app.workspace.order().count(), 2);
        assert_eq!(text(&app, preview).as_deref(), Some("first\ntide two\n"));
        assert_eq!(
            runtime(&app, preview).selected_text().as_deref(),
            Some("tide")
        );

        drop(
            app.update(Message::Repository(RepositoryAction::EditorAction {
                card: preview,
                action: repository_widget::EditorAction::Edit(
                    repository_widget::EditorEdit::Insert('T'),
                ),
            })),
        );
        let task = show(&mut app, from, 2, false);
        settle(&mut app, task).await;
        assert_eq!(app.workspace.order().count(), 3);
        assert_eq!(text(&app, preview).as_deref(), Some("first\nT two\n"));

        // The match typed over is gone, and saying so moves nothing.
        app.notices.clear();
        let task = show(&mut app, from, 1, false);
        settle(&mut app, task).await;
        assert_eq!(app.workspace.order().count(), 3);
        assert_eq!(text(&app, preview).as_deref(), Some("first\nT two\n"));
        let notice = &app.notices.recent().next().unwrap().notice;
        assert!(
            notice.message.contains("two.txt changed"),
            "{}",
            notice.message
        );
        assert_eq!(
            std::fs::read_to_string(root.join("two.txt")).unwrap(),
            "first\ntide two\n"
        );

        // A file deleted since says so where it would be shown, and nothing
        // else speaks for it.
        app.notices.clear();
        std::fs::remove_file(root.join("one.txt")).unwrap();
        let task = show(&mut app, from, 0, true);
        settle(&mut app, task).await;
        assert!(app.notices.recent().next().is_none());
    }

    /// The new chat a channel opens with gives way to other panes until it
    /// is used, and a search whose matches are being read uses it.
    #[test]
    fn a_new_chat_stays_for_the_search_made_beside_it() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let mut app = context_inspector_test_app(false);
        drop(app.select_worktree(root.clone(), true));
        let from = app.workspace.focused().unwrap();
        assert!(app.chat_is_unused_default(from));
        app.workspace.resize_viewport(1000.0);
        app.open_pane_inspector_now(from);
        assert_eq!(
            app.pane_inspector_layout(from),
            Some(crate::design::InspectorLayout::Docked)
        );
        let mut state = State::default();
        let [Effect::Search(ticket)] = state.search_for("tide".into())[..] else {
            panic!("new words are searched for");
        };
        state.update(Action::Found(
            ticket,
            vec![found("one.txt", 0, "", "tide one")],
        ));
        let key = ActiveWorktreeKey {
            project_id: ProjectId::new(),
            worktree_id: sidebar::test_support::main_key().worktree_id,
            canonical_path: root,
        };
        app.file_searches.panes.insert(
            from,
            Search {
                key,
                state,
                running: None,
            },
        );
        drop(app.show_file_match(from, 0, false));
        assert_eq!(app.workspace.order().count(), 2);
        // The editor takes half the room, and the list stays in reach.
        assert!(app.pane_too_narrow(from));
        assert!(app.pane_inspectors.is_open(from));
        assert!(!app.chat_is_unused_default(from));
        app.discard_unused_default_chats();
        assert!(app.card_state(from).unwrap().existence.is_open());
        assert!(app.file_searches.panes.contains_key(&from));
    }

    /// A search ends with the pane it was made in.
    #[test]
    fn closing_a_pane_stops_its_search() {
        let mut app = context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        let running = CancellationToken::default();
        app.file_searches.panes.insert(
            card,
            Search {
                key: sidebar::test_support::main_key(),
                state: State::default(),
                running: Some(running.clone()),
            },
        );
        app.file_searches.went.insert(CardId::new(), card);
        app.teardown_removed_card(card);
        assert!(running.is_cancelled());
        assert!(app.file_searches.panes.is_empty() && app.file_searches.went.is_empty());
    }

    /// In Workspace/Slots mode, a non-focusing preview (`focus == false`) never
    /// dismisses the search slot, never drops `OpenMatch` onto an offscreen
    /// released editor, and never leaks an unslotted duplicate card; jumping
    /// (`focus == true`) reuses and attaches the channel's offscreen editor in
    /// the search pane's slot, while a visible slotted browser in the same
    /// channel still previews matches live.
    #[test]
    fn slots_preview_keeps_search_and_reuses_channel_editors() {
        use crate::model::{ChannelId, ProjectChannel, RepositoryNavigation, WorktreeId};
        use crate::settings::Experiment;
        use crate::sidebar::SelectionRow;

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        std::fs::write(root.join("one.txt"), "tide one\n").unwrap();
        std::fs::write(root.join("two.txt"), "first\ntide two\n").unwrap();

        let mut app = context_inspector_test_app(false);
        let project = ProjectId::new();
        let worktree_id = WorktreeId::new();
        *app.sidebar_model.projects = vec![SidebarProject::new(
            project,
            RepositoryId::new(),
            "alpha".into(),
            root.join(".git"),
            vec![SidebarWorktree::new(
                worktree_id,
                root.clone(),
                Some("main".into()),
                false,
                false,
                None,
                None,
                None,
            )],
            Vec::new(),
        )];
        app.settings.set_experiment(Experiment::WorkspaceView, true);
        app.settings.panes_side_by_side = 3;

        let make_terminal = |dir: &Path| {
            let launch = LaunchRecipe {
                program: "/fixture-terminal-never-executed".into(),
                arguments: Vec::new(),
                working_directory: dir.into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            };
            CardState {
                id: CardId::new(),
                generation: 0,
                title: "Fixture terminal".into(),
                width_fraction: 0.5,
                existence: Existence::Open,
                kind: CardKind::Terminal(TerminalSession {
                    id: TerminalId::new(),
                    launch: launch.clone(),
                    transcript_path: None,
                    resume_hint: None,
                    continuity: TerminalContinuity::RelaunchAvailable {
                        recipe: launch,
                        last_exit: None,
                    },
                    owned_codex_listener: None,
                    recovery_origin: None,
                    predecessor: None,
                }),
            }
        };
        let a_card = make_terminal(&root);
        let b_card = make_terminal(&root);
        let b_off_view = RepositoryView {
            selected_file: None,
            project,
            repository: root.clone(),
            worktree: root.clone(),
            reveal: None,
        };
        let b_off_card = CardState {
            id: CardId::new(),
            generation: 0,
            title: "Repository".into(),
            width_fraction: 0.5,
            existence: Existence::Open,
            kind: CardKind::Repository(b_off_view.clone()),
        };
        let [a1, b1, b_off] = [a_card.id, b_card.id, b_off_card.id];
        let [ch_a, ch_b] = [ChannelId::new(), ChannelId::new()];
        {
            let durable = Arc::make_mut(&mut app.durable);
            durable.channels = vec![
                ProjectChannel {
                    id: ch_a,
                    project_id: project,
                    title: "A".into(),
                    title_source: Default::default(),
                    ordinal: 0,
                    shared: false,
                    focused: Some(a1),
                    cards: vec![a1],
                    checkout: None,
                },
                ProjectChannel {
                    id: ch_b,
                    project_id: project,
                    title: "B".into(),
                    title_source: Default::default(),
                    ordinal: 1,
                    shared: false,
                    focused: Some(b1),
                    cards: vec![b1, b_off],
                    checkout: None,
                },
            ];
            durable.active_channel = Some(ch_a);
            durable.active_worktree = Some(root.clone());
            durable.focused = Some(a1);
            durable.cards = vec![a_card, b_card, b_off_card].into();
            durable.repository_navigation.insert(
                b_off,
                RepositoryNavigation {
                    project,
                    worktree: root.clone(),
                    selected_file: Some(PathBuf::from("one.txt")),
                    editor: None,
                },
            );
        }
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        app.workspace.resize_viewport(1400.0);
        app.index_cards();
        drop(app.restore_window_view(None, None));
        drop(app.update(Message::Slots(slots::Action::Toggle)));
        drop(app.update(Message::Sidebar(SidebarAction::OpenInNewSlot(
            SelectionRow::Channel(ch_b),
        ))));
        drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
            channel_id: ch_a,
        })));
        assert_eq!(app.slots_ui.slots.cards(), [a1, b1]);
        assert!(!app.cards.contains_key(&b_off));

        let mut state = State::default();
        let [Effect::Search(ticket)] = state.search_for("tide".into())[..] else {
            panic!("new words are searched for");
        };
        state.update(Action::Found(
            ticket,
            vec![
                found("one.txt", 0, "", "tide one"),
                found("two.txt", 1, "first", "tide two"),
            ],
        ));
        app.file_searches.panes.insert(
            b1,
            Search {
                key: ActiveWorktreeKey {
                    project_id: project,
                    worktree_id,
                    canonical_path: root,
                },
                state,
                running: None,
            },
        );

        let cards_in = |app: &Cagents, id: ChannelId| {
            app.durable
                .channels
                .iter()
                .find(|channel| channel.id == id)
                .unwrap()
                .cards
                .clone()
        };

        // Preview (`focus == false`) when only an offscreen released browser
        // exists keeps `b1`'s search slot, leaves `b_off` unattached, and
        // spawns no leaked card.
        drop(app.show_file_match(b1, 0, false));
        assert_eq!(app.slots_ui.slots.cards(), [a1, b1]);
        assert!(!app.cards.contains_key(&b_off));
        assert!(app.pending_panel_open.is_none());
        assert_eq!(cards_in(&app, ch_a), [a1]);
        assert_eq!(cards_in(&app, ch_b), [b1, b_off]);

        // Jumping (`focus == true`) reuses `b_off` in `b1`'s slot, attaches it
        // immediately, and parks `OpenMatch` for its initial load.
        drop(app.show_file_match(b1, 0, true));
        assert_eq!(app.slots_ui.slots.cards(), [a1, b_off]);
        assert_eq!(app.workspace.focused(), Some(b_off));
        assert!(matches!(
            app.cards.get(&b_off),
            Some(CardRuntime::Repository(_))
        ));
        assert_eq!(
            app.pending_panel_open.as_ref().map(|open| open.card),
            Some(b_off)
        );
        assert!(
            app.pending_panel_open
                .as_ref()
                .is_some_and(|open| open.found.is_some())
        );
        assert_eq!(cards_in(&app, ch_a), [a1]);
        assert_eq!(cards_in(&app, ch_b), [b1, b_off]);

        // When `b_off` is visible beside `b1` in another slot and attached,
        // preview (`focus == false`) dispatches directly to `b_off` without
        // dismissing `b1` or duplicating panes.
        app.pending_panel_open = None;
        app.cards.insert(
            b_off,
            CardRuntime::Repository(Box::new(RepositoryRuntime::file_list_fixture(
                b_off_view,
                &["one.txt", "two.txt"],
            ))),
        );
        drop(app.update(Message::Sidebar(SidebarAction::OpenCard { card: b1 })));
        drop(app.update(Message::Sidebar(SidebarAction::OpenInNewSlot(
            SelectionRow::Card(b_off),
        ))));
        drop(app.update(Message::FocusCard(b1)));
        assert_eq!(app.slots_ui.slots.cards(), [a1, b1, b_off]);

        drop(app.show_file_match(b1, 1, false));
        assert_eq!(app.slots_ui.slots.cards(), [a1, b1, b_off]);
        assert_eq!(app.workspace.focused(), Some(b1));
        assert!(app.pending_panel_open.is_none());
        assert_eq!(cards_in(&app, ch_a), [a1]);
        assert_eq!(cards_in(&app, ch_b), [b1, b_off]);
    }
}
