use super::*;
use crate::{
    work::{Scope, holders::SentBack},
    work_ui::{Action, BoardVersion, Effect, Watch},
};
use cagents_work_client as work_client;
use cosmic::iced::futures::SinkExt;
use std::sync::Condvar;

pub(super) mod transport;

/// How often relative times on the board are redrawn.
const CLOCK: Duration = Duration::from_secs(30);

impl Cagents {
    /// Whether an open Work pane is showing what is on the board, in one of
    /// its own layouts or as the candidates, on screen in a visible window, or
    /// a branch opened from there is.
    pub(super) fn work_board_watched(&self) -> bool {
        let shown = self.work_ui.layout().reads_board() && self.work_pane_visible();
        let has_pane = || self.utility_card(&CardKind::Work).is_some();
        self.refresh_ui.watching() && (shown || has_pane() && self.branch_on_screen())
    }

    /// Only a Work pane or a branch from it that the user can see keeps the
    /// daemon's listings fresh.
    pub(super) fn work_subscription(&self) -> Subscription<Message> {
        // The checkouts come from the window's own project model.
        if !self.work_board_watched() {
            return Subscription::none();
        }
        let watch = Subscription::run_with(self.work_ui.watch_generation(), watch_board)
            .map(Message::WorkUi);
        Subscription::batch([
            watch,
            cosmic::iced::time::every(CLOCK).map(|_| Message::WorkUi(Action::Tick)),
        ])
    }

    /// Opens the Work pane on its checkouts or its board.
    pub(super) fn open_work(&mut self, worktrees: bool) -> Task<Message> {
        self.work_ui.show(worktrees);
        self.fold_worktrees_filter(true);
        let opened = self.open_utility_card(CardKind::Work);
        if !worktrees {
            return opened;
        }
        Task::batch([opened, self.candidates_shown()])
    }

    /// Folds the checkouts' empty filter where its field went away without
    /// the blur that would fold it: when the board replaces the checkouts,
    /// or, `reopened`, when the pane is opened again.
    fn fold_worktrees_filter(&mut self, reopened: bool) {
        if reopened || !self.work_ui.shows_worktrees() {
            self.worktrees_ui.fold_filter();
        }
    }

    pub(super) fn update_work_ui(&mut self, action: Action) -> Task<Message> {
        let is_retry = matches!(&action, Action::Retry)
            || matches!(&action, Action::Rendered(_, inner) if matches!(inner.as_ref(), Action::Retry));
        if is_retry && (!self.work_board_watched() || self.modal_is_open()) {
            return Task::none();
        }
        if let Action::Watched(generation, Watch::Board { board, .. }) = &action
            && *generation == self.work_ui.watch_generation()
        {
            self.observe_pull_requests_beside_work(|seen| seen.take_board(board));
            self.work_ui
                .take_pull_requests(&self.pull_request_observations);
        }
        let shown = self.work_ui.layout();
        let had_row = self.candidates_ui.keyboard_focus().is_some();
        let effect = self.work_ui.update(action);
        self.show_candidates_board();
        let keyboard = self.hand_keyboard_to_candidates(had_row);
        self.fold_worktrees_filter(false);
        // The candidates are read as they or the checkouts, which link to
        // them, come on screen; the poll keeps them fresh after.
        let layout_changed = shown != self.work_ui.layout();
        let follow_up = if layout_changed
            && (self.work_ui.shows_worktrees() || self.work_ui.shows_candidates())
        {
            self.candidates_shown()
        } else {
            Task::none()
        };
        let Some(effect) = effect else {
            return Task::batch([follow_up, keyboard]);
        };
        let effect = self.work_effect(effect);
        Task::batch([follow_up, keyboard, effect])
    }

    pub(super) fn work_effect(&mut self, effect: Effect) -> Task<Message> {
        match effect {
            Effect::Focus(control) => {
                iced::widget::operation::focus(control).map(cosmic::Action::App)
            }
            Effect::ReturnFocus(opener) => {
                crate::ui_controls::return_focus(opener).map(cosmic::Action::App)
            }
            Effect::Pin {
                ticket,
                project,
                item,
                column,
            } => {
                // A new choice supersedes the failure of an earlier one.
                self.resolve_notice(NoticeKey::WorkPin);
                mutation(
                    move |client| {
                        let revision = work_client::pin_work_card(client, project, item, column)?;
                        Ok(BoardVersion {
                            daemon: Arc::new(client.proof().clone()),
                            revision,
                        })
                    },
                    move |result| Action::Pinned(ticket, result),
                )
            }
            Effect::PinFailed(error) => {
                let (sentence, report) = design::failure_parts(&error);
                let notice = TransientNotice::error(Raised::Asked, sentence);
                self.status = Some(
                    match report {
                        Some(report) => notice.with_details(report),
                        None => notice,
                    }
                    .with_key(NoticeKey::WorkPin),
                );
                Task::none()
            }
            Effect::OpenWorktree { project, path } => {
                let project = self
                    .sidebar_model
                    .projects
                    .iter()
                    .find(|candidate| candidate.repository == project)
                    .map(|project| project.id);
                self.open_project_worktree(project, path)
            }
            Effect::OpenPullRequest {
                project,
                number,
                url,
            } => {
                let Ok(url) = Url::parse(&url) else {
                    return Task::none();
                };
                match self
                    .sidebar_model
                    .projects
                    .iter()
                    .find(|candidate| candidate.repository == project)
                {
                    Some(project) => {
                        self.dispatch(Message::Sidebar(SidebarAction::OpenPullRequest {
                            project_id: project.id,
                            number,
                            url,
                        }))
                    }
                    None => self.open_pull_request_on_github(url),
                }
            }
            Effect::OpenUrl(url) => match Url::parse(&url) {
                Ok(url) if matches!(url.scheme(), "https" | "http") => self.open_clicked_link(url),
                _ => Task::none(),
            },
            Effect::OpenOnGitHub(url) => match Url::parse(&url) {
                Ok(url) if matches!(url.scheme(), "https" | "http") => {
                    self.open_pull_request_on_github(url)
                }
                _ => Task::none(),
            },
            Effect::OpenFolder => {
                self.dispatch(Message::Sidebar(SidebarAction::OpenRepositoryPicker))
            }
            // Session links find the session in whichever window shows it.
            Effect::FocusSession(session) => {
                self.handle_chat_ui(chat_ui::Action::OpenSession(session.to_string()))
            }
            Effect::StartAgent {
                project,
                number,
                worktree,
            } => self.draft_agent_for(&project, number, worktree),
            Effect::Copy(text) => {
                chat_ui::invalidate_copy_intent();
                self.status = Some(TransientNotice::success(
                    Raised::Asked,
                    format!("Copied {text}"),
                ));
                iced::clipboard::write(text).map(cosmic::Action::App)
            }
        }
    }

    /// Drafts a chat to take over pull request `number` of `project` from an
    /// agent the person closed: in its worktree's channel, or else in a new
    /// channel of the project. Nothing starts until the person sends it.
    pub(super) fn draft_agent_for(
        &mut self,
        project: &Path,
        number: u64,
        worktree: Option<PathBuf>,
    ) -> Task<Message> {
        let mut text = format!(
            "Pull request #{number} needs work and its agent is closed. Read its conflicts, failed checks and reviews on GitHub, put them right and push."
        );
        let (directory, shown) = if let Some(path) = worktree {
            let (opened, shown) = self.open_checkout(path, false, DurableChange::Content);
            if !opened {
                return shown;
            }
            let directory = self.active_workspace.clone().expect("opened checkout");
            (directory, shown)
        } else {
            let Some((id, checkout)) = self
                .sidebar_model
                .projects
                .iter()
                .find(|candidate| candidate.repository == project)
                .map(|project| (project.id, worktree_ui::project_main_checkout(project)))
            else {
                self.status = Some(TransientNotice::warning(
                    Raised::Asked,
                    "Open the pull request's project here to start an agent for it.",
                ));
                return Task::none();
            };
            let Some(channel) = self.create_channel(id, String::new(), Default::default(), None)
            else {
                return Task::none();
            };
            let shown = self.show_channel(channel, DurableChange::Navigation);
            if self.durable.active_channel != Some(channel) {
                return shown;
            }
            // The project's own checkout is the person's.
            text.push_str(" Work in a worktree of its own.");
            (checkout, shown)
        };
        let drafted = self.draft_native_thread_at(directory, &text);
        Task::batch([shown, drafted])
    }
}

/// Runs one blocking daemon mutation off the UI thread.
fn mutation<T: Send + 'static>(
    request: impl FnOnce(&mut crate::control::ControlClient) -> Result<T, crate::control::ControlError>
    + Send
    + 'static,
    answer: impl FnOnce(Result<T, String>) -> Action + Send + 'static,
) -> Task<Message> {
    let context = transport::Context::capture();
    let scoped = context.is_scoped();
    cosmic::task::future(async move {
        let result = tokio::task::spawn_blocking(move || {
            let mut client = context.connect(true, transport::Purpose::Mutation)?;
            request(&mut client).map_err(|error| {
                super::request_failure::message(
                    error,
                    super::request_failure::Activity::PinWork,
                    scoped,
                )
            })
        })
        .await
        .unwrap_or_else(|error| {
            Err(super::request_failure::Failure::of(
                super::request_failure::Activity::PinWork,
                error,
            )
            .into_text())
        });
        Message::WorkUi(answer(result))
    })
}

#[derive(Default)]
struct WatchStop {
    stopped: bool,
    hangup: Option<crate::control::Hangup>,
}

/// The daemon's boards, from a thread that holds the subscription.
///
/// Dropping the stream — when Work is hidden, the window loses focus, or a
/// reconnect/Retry bumps `generation` — closes the receiver, marks `stopped`,
/// hangs up the socket, and wakes the backoff wait under one mutex so the
/// thread exits without lingering or missing a hangup, and the daemon forgets
/// the watcher.
fn watch_board(generation: &u64) -> impl cosmic::iced::futures::Stream<Item = Action> + use<> {
    let generation = *generation;
    let context = transport::Context::capture();
    cosmic::iced::stream::channel(4, async move |mut output| {
        let (sender, receiver) = async_channel::bounded(1);
        let stop = Arc::new((Mutex::new(WatchStop::default()), Condvar::new()));
        let thread_stop = stop.clone();
        let spawned = std::thread::Builder::new()
            .name("cagents-work-board".into())
            .spawn(move || {
                let mut failures: u32 = 0;
                while !is_stopped(&thread_stop) && !sender.is_closed() {
                    let mut delivered = false;
                    let watched = watch(&context, &sender, &thread_stop, &mut delivered);
                    // A connection this side gave up on must not stay open
                    // through the retry delay, where the daemon would keep
                    // queueing boards for it.
                    let hangup = thread_stop
                        .0
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .hangup
                        .take();
                    if let Some(hangup) = hangup {
                        hangup.hang_up();
                    }
                    if is_stopped(&thread_stop) || sender.is_closed() {
                        break;
                    }
                    if delivered {
                        failures = 0;
                    }
                    failures = failures.saturating_add(1);
                    if let Err(error) = watched
                        && sender.send_blocking(Watch::Lost(error)).is_err()
                    {
                        break;
                    }
                    let delay = crate::live_read::retry_wait(failures);
                    if wait_interruptible(&thread_stop, delay) {
                        break;
                    }
                }
            });
        if let Err(error) = spawned {
            let _ = output
                .send(Action::Watched(
                    generation,
                    Watch::Lost(
                        super::request_failure::Failure::of(
                            super::request_failure::Activity::ViewWork,
                            error,
                        )
                        .into_text(),
                    ),
                ))
                .await;
            return;
        }
        let guard = HangUpOnDrop { stop, receiver };
        while let Ok(watch) = guard.receiver.recv().await {
            if output
                .send(Action::Watched(generation, watch))
                .await
                .is_err()
            {
                break;
            }
        }
    })
}

fn is_stopped(stop: &(Mutex<WatchStop>, Condvar)) -> bool {
    stop.0.lock().unwrap_or_else(|p| p.into_inner()).stopped
}

/// Waits up to `delay`, returning `true` immediately if `stop` is signalled.
fn wait_interruptible(stop: &(Mutex<WatchStop>, Condvar), delay: Duration) -> bool {
    let guard = stop.0.lock().unwrap_or_else(|p| p.into_inner());
    let (guard, _) = stop
        .1
        .wait_timeout_while(guard, delay, |state| !state.stopped)
        .unwrap_or_else(|p| p.into_inner());
    guard.stopped
}

fn watch(
    context: &transport::Context,
    sender: &async_channel::Sender<Watch>,
    stop: &(Mutex<WatchStop>, Condvar),
    delivered: &mut bool,
) -> Result<(), String> {
    // Never start a daemon merely to watch it; the window starts one as soon
    // as it needs one, and this reconnects then.
    let scoped = context.is_scoped();
    let format_error = |error| {
        super::request_failure::message(error, super::request_failure::Activity::ViewWork, scoped)
    };
    let mut client = context.connect(false, transport::Purpose::Read)?;
    let handle = client.hangup().map_err(format_error)?;
    // Atomically check shutdown while installing the hangup handle so a drop
    // during `connect` can never miss hanging up this socket.
    {
        let mut state = stop.0.lock().unwrap_or_else(|p| p.into_inner());
        if state.stopped || sender.is_closed() {
            drop(state);
            handle.hang_up();
            return Ok(());
        }
        state.hangup = Some(handle);
    }
    let daemon = Arc::new(client.proof().clone());
    let send = |watch| {
        sender
            .send_blocking(watch)
            .map_err(|_| "the Work pane closed".to_owned())
    };
    let (mut revision, mut board) = work_client::watch_work(&mut client).map_err(format_error)?;
    *delivered = true;
    let mut first = true;
    let mut told = None;
    loop {
        let standings = read_standings(&mut client).map_err(format_error)?;
        crate::work::tell_standings(&mut board, &standings);
        send(Watch::Board {
            version: BoardVersion {
                daemon: daemon.clone(),
                revision,
            },
            board: Arc::new(board),
            first,
        })?;
        first = false;
        // The daemon sends the board again when this changes.
        let sent_back = read_sent_back(&mut client).map_err(format_error)?;
        if told.as_ref() != Some(&sent_back) {
            send(Watch::SentBack(sent_back.clone()))?;
            told = Some(sent_back);
        }
        (revision, board) =
            work_client::next_work_board(&mut client, revision).map_err(format_error)?;
    }
}

/// What became of the problems of the board's pull requests. A daemon that
/// predates sending them back, or refuses to say, takes only this from the
/// board, not the board itself.
fn read_sent_back(
    client: &mut crate::control::ControlClient,
) -> Result<Vec<SentBack>, crate::control::ControlError> {
    match client.work_sent_back(Scope::All) {
        Ok(sent_back) => Ok(sent_back.unwrap_or_default()),
        Err(error @ crate::control::ControlError::Remote { .. }) => {
            tracing::debug!(%error, "what became of pull requests' problems can't be read");
            Ok(Vec::new())
        }
        Err(error) => Err(error),
    }
}

/// What each agent is doing by everything the daemon knows. The daemon sends
/// the board again when this changes. A board stands without it, in what its
/// agents last reported.
fn read_standings(
    client: &mut crate::control::ControlClient,
) -> Result<
    std::collections::BTreeMap<crate::model::TerminalId, crate::agent::standing::Standing>,
    crate::control::ControlError,
> {
    match client.agent_standings(crate::agent_execution::Authority::default()) {
        Err(error @ crate::control::ControlError::Remote { .. }) => {
            tracing::debug!(%error, "what the board's agents are doing can't be read");
            Ok(Default::default())
        }
        read => read,
    }
}

struct HangUpOnDrop {
    stop: Arc<(Mutex<WatchStop>, Condvar)>,
    receiver: async_channel::Receiver<Watch>,
}

impl Drop for HangUpOnDrop {
    fn drop(&mut self) {
        let hangup = {
            let mut state = self.stop.0.lock().unwrap_or_else(|p| p.into_inner());
            state.stopped = true;
            state.hangup.take()
        };
        self.stop.1.notify_all();
        self.receiver.close();
        if let Some(hangup) = hangup {
            hangup.hang_up();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn subscriptions(app: &Cagents) -> usize {
        cosmic::iced::advanced::subscription::into_recipes(app.work_subscription()).len()
    }

    #[test]
    fn work_polling_requires_a_visible_pane_in_the_focused_window() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let work = CardState {
            id: CardId::new(),
            generation: 0,
            title: "Work".into(),
            width_fraction: 1.0,
            existence: Existence::Open,
            kind: CardKind::Work,
        };
        Arc::make_mut(&mut app.durable).cards.push(work.clone());
        app.refresh_ui.focused = true;
        // A durable Work pane in another channel/window is not on this strip.
        assert_eq!(subscriptions(&app), 0);

        app.workspace = Cagents::rebuild_workspace(&app.durable);
        app.workspace.resize_viewport(1200.0);
        app.workspace.native_scroll(0.0, 1200.0);
        assert_eq!(
            app.workspace.visibility(work.id),
            Some(VisibilityClass::Visible)
        );
        assert_eq!(subscriptions(&app), 2, "watch and relative-time clock");
        app.refresh_ui.focused = false;
        assert_eq!(subscriptions(&app), 0, "background windows detach");
        app.refresh_ui.focused = true;
        assert_eq!(subscriptions(&app), 2, "returning to Work reconnects");

        // The same open pane, outside the viewport, also releases its watch.
        let mut other = work.clone();
        other.id = CardId::new();
        other.kind = CardKind::Settings;
        Arc::make_mut(&mut app.durable)
            .cards
            .insert(0, other.clone());
        Arc::make_mut(&mut app.durable).focused = Some(other.id);
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        app.workspace.resize_viewport(600.0);
        app.workspace.native_scroll(0.0, 600.0);
        assert_ne!(
            app.workspace.visibility(work.id),
            Some(VisibilityClass::Visible)
        );
        assert_eq!(subscriptions(&app), 0);
    }

    #[test]
    fn work_polling_tracks_occlusion_when_reported_and_falls_back_to_focus_otherwise() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let main = window::Id::RESERVED;
        app.core.set_main_window_id(Some(main));
        let work = CardState {
            id: CardId::new(),
            generation: 0,
            title: "Work".into(),
            width_fraction: 1.0,
            existence: Existence::Open,
            kind: CardKind::Work,
        };
        Arc::make_mut(&mut app.durable).cards.push(work);
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        app.workspace.resize_viewport(1200.0);
        app.workspace.native_scroll(0.0, 1200.0);

        // No occlusion signal yet: falls back to focus.
        drop(app.update(Message::RefreshUi(refresh_ui::Action::Focused(main, true))));
        assert_eq!(subscriptions(&app), 2);
        drop(app.update(Message::RefreshUi(refresh_ui::Action::Focused(main, false))));
        assert_eq!(subscriptions(&app), 0);

        // Platform reports unoccluded: stays watching even while unfocused.
        drop(app.update(Message::RefreshUi(refresh_ui::Action::Occluded(
            main, false,
        ))));
        assert!(!app.refresh_ui.focused);
        assert_eq!(
            subscriptions(&app),
            2,
            "visible unfocused window keeps watching Work"
        );

        // Occluding stops watching even if focus is still true.
        drop(app.update(Message::RefreshUi(refresh_ui::Action::Focused(main, true))));
        drop(app.update(Message::RefreshUi(refresh_ui::Action::Occluded(main, true))));
        assert_eq!(subscriptions(&app), 0, "occluded window detaches Work");

        // Unoccluding resumes watching without requiring focus.
        drop(app.update(Message::RefreshUi(refresh_ui::Action::Focused(main, false))));
        drop(app.update(Message::RefreshUi(refresh_ui::Action::Occluded(
            main, false,
        ))));
        assert_eq!(
            subscriptions(&app),
            2,
            "uncovered window resumes watching Work"
        );
    }

    /// Pushes the board of one project with a card for each of `branches`.
    fn push_board(app: &mut Cagents, revision: u64, branches: &[&str]) {
        let items = branches
            .iter()
            .map(|branch| crate::work::Item {
                project: "/src/atlas/.git".into(),
                project_name: "atlas".into(),
                key: crate::work::ItemKey::Branch((*branch).into()),
                branch: Some((*branch).into()),
                worktree: None,
                head: None,
                comparison: Some(crate::work::Comparison {
                    base: "origin/main".into(),
                    ahead: 1,
                    behind: 0,
                }),
                dirty: None,
                pull_request: None,
                linear: None,
                sessions: Vec::new(),
                last_activity: None,
                error: None,
                column: crate::work::Column::Active,
                derived: crate::work::Column::Active,
                pinned: false,
                head_comparison: None,
                subject: None,
                summary: None,
                size: None,
            })
            .collect();
        let projects = vec![crate::work::Project {
            repository: "/src/atlas/.git".into(),
            name: "atlas".into(),
            root: Some("/src/atlas".into()),
            base: Some("origin/main".into()),
            scanned_at_unix_ms: Some(1_000),
            scan_error: None,
            forge: crate::work::Forge::NotGitHub,
        }];
        let generation = app.work_ui.watch_generation();
        drop(app.update_work_ui(Action::Watched(
            generation,
            Watch::Board {
                version: BoardVersion {
                    daemon: Arc::new(HostSessionProof {
                        host_session_id: crate::model::HostSessionId::new("host"),
                        boot_id: crate::model::BootId::new("boot"),
                        host_incarnation: crate::model::HostIncarnation::new("one"),
                    }),
                    revision,
                },
                board: Arc::new(crate::work::Board {
                    generated_at_unix_ms: 1_000,
                    stale_after_days: 7,
                    projects,
                    items,
                    linear_unavailable: None,
                }),
                first: revision == 1,
            },
        )));
    }

    fn card(branch: &str) -> crate::work_ui::CardRef {
        crate::work_ui::CardRef {
            project: "/src/atlas/.git".into(),
            key: crate::work::ItemKey::Branch(branch.into()),
        }
    }

    /// A failed pin is said as the app says any other failure, where it can
    /// be dismissed, and pinning again withdraws it.
    #[test]
    fn a_failed_pin_is_a_notice_until_the_next_choice() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        push_board(&mut app, 1, &["fix/seam"]);
        let pin = Action::Pin(card("fix/seam"), Some(crate::work::Column::Stale));
        let Some(Effect::Pin { ticket, .. }) = app.work_ui.update(pin.clone()) else {
            panic!("pin")
        };
        drop(app.update_work_ui(Action::Pinned(
            ticket,
            Err("Couldn't pin this card.\nTry again once cagents reconnects.".into()),
        )));
        let notice = app.status.clone().expect("the failure is said");
        assert_eq!(notice.severity, NoticeSeverity::Error);
        assert_eq!(notice.message, "Couldn't pin this card.");
        assert_eq!(
            notice.details.as_deref(),
            Some("Try again once cagents reconnects.")
        );
        // Boards arrive whenever work changes, too often to take it away.
        push_board(&mut app, 2, &["fix/seam"]);
        assert_eq!(app.status, Some(notice));
        drop(app.update_work_ui(pin));
        assert_eq!(app.status, None);
    }

    /// The candidates are the board's work, so they follow it as the board
    /// itself does. The checkouts do not.
    #[test]
    fn the_candidates_follow_the_board() {
        use crate::work_ui::Layout;
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.settings.candidates_enabled = true;
        // None of the work pushed here has a pull request.
        app.settings.candidates_pull_request_filter = crate::settings::PullRequestFilter::Any;
        app.refresh_ui.focused = true;
        drop(app.open_utility_card(CardKind::Work));
        app.workspace.resize_viewport(1200.0);
        app.workspace.native_scroll(0.0, 1200.0);
        for (layout, followed) in [
            (Layout::Worktrees, 0),
            (Layout::Board, 2),
            (Layout::Candidates, 2),
        ] {
            drop(app.update_work_ui(Action::Layout(layout)));
            assert_eq!(subscriptions(&app), followed, "{layout:?}");
        }

        let watched = subscription_ids(&app);
        push_board(&mut app, 1, &["fix/seam"]);
        drop(app.update_candidates_ui(crate::candidates_ui::Action::SelectAll));
        assert_eq!(app.candidates_ui.selected(), [card("fix/seam")]);
        push_board(&mut app, 2, &["feat/labels"]);
        assert!(app.candidates_ui.selected().is_empty(), "it was landed");
        drop(app.update_candidates_ui(crate::candidates_ui::Action::SelectAll));
        assert_eq!(app.candidates_ui.selected(), [card("feat/labels")]);
        assert_eq!(subscription_ids(&app), watched, "over the one watch");
    }

    fn subscription_ids(app: &Cagents) -> Vec<u64> {
        use cosmic::iced::advanced::subscription::{Hasher, into_recipes};
        use std::hash::Hasher as _;
        into_recipes(app.work_subscription())
            .into_iter()
            .map(|recipe| {
                let mut hasher = Hasher::default();
                recipe.hash(&mut hasher);
                hasher.finish()
            })
            .collect()
    }

    #[test]
    fn work_watch_reconnects_immediately_on_retry_daemon_return_and_computer_wake() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let work = CardState {
            id: CardId::new(),
            generation: 0,
            title: "Work".into(),
            width_fraction: 1.0,
            existence: Existence::Open,
            kind: CardKind::Work,
        };
        Arc::make_mut(&mut app.durable).cards.push(work);
        app.refresh_ui.focused = true;
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        app.workspace.resize_viewport(1200.0);
        app.workspace.native_scroll(0.0, 1200.0);

        let initial_ids = subscription_ids(&app);
        assert_eq!(initial_ids.len(), 2);

        // DaemonHealth(Responsive) while healthy leaves the live watch intact.
        app.live_panes.mark_disconnected();
        drop(app.live_panes_health_returned());
        assert_eq!(
            subscription_ids(&app),
            initial_ids,
            "healthy Work board watch is not torn down on daemon health return"
        );

        // Once disconnected, DaemonHealth(Responsive) bumps the watch
        // subscription identity so any sleeping backoff reconnects immediately.
        let generation = app.work_ui.watch_generation();
        drop(app.update_work_ui(Action::Watched(
            generation,
            Watch::Lost("daemon offline".into()),
        )));
        app.live_panes.mark_disconnected();
        drop(app.live_panes_health_returned());
        let after_health = subscription_ids(&app);
        assert_ne!(
            after_health, initial_ids,
            "disconnected Work board watch replaces its subscription on daemon return"
        );

        // Retry after another failure also bumps the subscription identity.
        let generation = app.work_ui.watch_generation();
        drop(app.update_work_ui(Action::Watched(generation, Watch::Lost("timeout".into()))));
        drop(app.update_work_ui(Action::Retry));
        let after_retry = subscription_ids(&app);
        assert_ne!(
            after_retry, after_health,
            "Try again immediately replaces the Work board watch subscription"
        );

        // Computer wake replaces even a healthy watch (to drop sleep-stalled
        // sockets) without entering a stuck "Trying again…" state.
        let generation = app.work_ui.watch_generation();
        let proof_a = HostSessionProof {
            host_session_id: crate::model::HostSessionId::new("host-a"),
            boot_id: crate::model::BootId::new("boot-a"),
            host_incarnation: crate::model::HostIncarnation::new("inc-a"),
        };
        let empty_board = || {
            Arc::new(crate::work::Board {
                generated_at_unix_ms: 1_000,
                stale_after_days: 7,
                projects: Vec::new(),
                items: Vec::new(),
                linear_unavailable: None,
            })
        };
        drop(app.update_work_ui(Action::Watched(
            generation,
            Watch::Board {
                version: BoardVersion {
                    daemon: Arc::new(proof_a.clone()),
                    revision: 1,
                },
                board: empty_board(),
                first: true,
            },
        )));
        let healthy_before_wake = subscription_ids(&app);
        drop(app.computer_woke(Duration::from_secs(300)));
        let healthy_after_wake = subscription_ids(&app);
        assert_ne!(
            healthy_after_wake, healthy_before_wake,
            "computer wake replaces even a healthy Work board watch"
        );

        // HostBound with a different daemon incarnation replaces a healthy
        // watch so a half-open remote socket recovers after a daemon restart.
        let generation = app.work_ui.watch_generation();
        drop(app.update_work_ui(Action::Watched(
            generation,
            Watch::Board {
                version: BoardVersion {
                    daemon: Arc::new(proof_a),
                    revision: 2,
                },
                board: empty_board(),
                first: true,
            },
        )));
        let before_restart = subscription_ids(&app);
        let proof_b = HostSessionProof {
            host_session_id: crate::model::HostSessionId::new("host-b"),
            boot_id: crate::model::BootId::new("boot-b"),
            host_incarnation: crate::model::HostIncarnation::new("inc-b"),
        };
        drop(app.update_notifications(notification_ui::Action::HostBound(proof_b)));
        assert_ne!(
            subscription_ids(&app),
            before_restart,
            "HostBound with a new daemon incarnation replaces the Work board watch"
        );

        // Unfocused/detached Retry is ignored and never leaves retrying stuck.
        let generation = app.work_ui.watch_generation();
        drop(app.update_work_ui(Action::Watched(generation, Watch::Lost("offline".into()))));
        app.refresh_ui.focused = false;
        let detached_gen = app.work_ui.watch_generation();
        drop(app.update_work_ui(Action::Retry));
        assert_eq!(
            app.work_ui.watch_generation(),
            detached_gen,
            "Retry while detached must not bump watch_generation or get stuck retrying"
        );
    }

    #[test]
    fn interruptible_backoff_wait_wakes_immediately_when_stopped() {
        let stop = Arc::new((Mutex::new(WatchStop::default()), Condvar::new()));
        let thread_stop = stop.clone();
        let started = Instant::now();
        let handle =
            std::thread::spawn(move || wait_interruptible(&thread_stop, Duration::from_secs(60)));
        std::thread::sleep(Duration::from_millis(20));
        stop.0.lock().unwrap().stopped = true;
        stop.1.notify_all();
        assert!(handle.join().unwrap());
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "stop signal must wake a 60s backoff wait immediately"
        );
    }
}
