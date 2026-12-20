use super::*;
use crate::work_ui::{Action, BoardVersion, Effect, Watch};
use cagents_work_client as work_client;
use cosmic::iced::futures::SinkExt;

pub(super) mod transport;

/// How often relative times on the board are redrawn.
const CLOCK: Duration = Duration::from_secs(30);

impl Cagents {
    /// Only a Work pane the user can see keeps the daemon's listings fresh.
    pub(super) fn work_subscription(&self) -> Subscription<Message> {
        let visible = self.durable.cards.iter().any(|card| {
            card.kind == CardKind::Work
                && card.existence.is_open()
                && self.workspace.visibility(card.id) == Some(VisibilityClass::Visible)
        });
        // The checkouts come from the window's own project model, and the
        // candidates from reads of their own.
        if !self.refresh_ui.watching() || !visible || self.work_ui.shows_other() {
            return Subscription::none();
        }
        let watch = Subscription::run_with(self.work_ui.pane(), watch_board).map(Message::WorkUi);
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
        if reopened || !self.work_ui.shows_agents() {
            self.agents_ui.fold_filter();
        }
    }

    pub(super) fn update_work_ui(&mut self, action: Action) -> Task<Message> {
        if let Action::Watched(_, Watch::Board { board, .. }) = &action {
            self.observe_pull_requests(|seen| seen.take_board(board));
            self.work_ui
                .show_pull_requests(&self.pull_request_observations);
        }
        let shown = self.work_ui.layout();
        let effect = self.work_ui.update(action);
        self.fold_worktrees_filter(false);
        // The candidates are read as they or the checkouts, which link to
        // them, come on screen; the poll keeps them fresh after.
        let layout_changed = shown != self.work_ui.layout();
        let follow_up = if layout_changed && self.work_ui.shows_agents() {
            self.agents_shown()
        } else if layout_changed
            && (self.work_ui.shows_worktrees() || self.work_ui.shows_candidates())
        {
            self.candidates_shown()
        } else {
            Task::none()
        };
        let Some(effect) = effect else {
            return follow_up;
        };
        let effect = self.work_effect(effect);
        Task::batch([follow_up, effect])
    }

    fn work_effect(&mut self, effect: Effect) -> Task<Message> {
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
            } => mutation(
                move |client| {
                    let revision = work_client::pin_work_card(client, project, item, column)?;
                    Ok(BoardVersion {
                        daemon: Arc::new(client.proof().clone()),
                        revision,
                    })
                },
                move |result| Action::Pinned(ticket, result),
            ),
            Effect::OpenWorktree { project, path } => {
                let opened = self
                    .sidebar_model
                    .projects
                    .iter()
                    .find(|candidate| candidate.repository == project)
                    .and_then(|project| {
                        let worktree = project
                            .worktrees
                            .iter()
                            .find(|worktree| worktree.path == path)?;
                        Some(SidebarAction::OpenWorktree {
                            project_id: project.id,
                            worktree_id: worktree.id,
                            path: worktree.path.clone(),
                        })
                    });
                match opened {
                    Some(action) => self.dispatch(Message::Sidebar(action)),
                    // A worktree the sidebar has not listed yet still opens.
                    None => self.navigate_to_worktree(path, false),
                }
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
                    None => self.open_clicked_link(url),
                }
            }
            Effect::OpenUrl(url) => match Url::parse(&url) {
                Ok(url) if matches!(url.scheme(), "https" | "http") => self.open_clicked_link(url),
                _ => Task::none(),
            },
            // Session links find the session in whichever window shows it.
            Effect::FocusSession(session) => {
                self.handle_chat_ui(chat_ui::Action::OpenSession(session.to_string()))
            }
            Effect::Copy(text) => {
                chat_ui::invalidate_copy_intent();
                self.status = Some(TransientNotice::success(format!("Copied {text}")));
                iced::clipboard::write(text).map(cosmic::Action::App)
            }
        }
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

/// The daemon's boards, from a thread that holds the subscription.
///
/// Dropping the stream, when Work is hidden or the window loses focus, hangs
/// up the connection: the thread's blocking read then fails, it finds no one
/// listening, and the daemon forgets the watcher.
fn watch_board(pane: &u64) -> impl cosmic::iced::futures::Stream<Item = Action> + use<> {
    let pane = *pane;
    let context = transport::Context::capture();
    cosmic::iced::stream::channel(4, async move |mut output| {
        let (sender, receiver) = async_channel::bounded(1);
        let hangup = Arc::new(Mutex::new(None));
        let held = hangup.clone();
        let spawned = std::thread::Builder::new()
            .name("cagents-work-board".into())
            .spawn(move || {
                while !sender.is_closed() {
                    let watched = watch(&context, &sender, &held);
                    // A connection this side gave up on must not stay open
                    // through the retry delay, where the daemon would keep
                    // queueing boards for it.
                    if let Some(hangup) = held.lock().unwrap_or_else(|p| p.into_inner()).take() {
                        hangup.hang_up();
                    }
                    if let Err(error) = watched
                        && sender.send_blocking(Watch::Lost(error)).is_err()
                    {
                        break;
                    }
                    std::thread::sleep(crate::daemon_health::retry_delay());
                }
            });
        if let Err(error) = spawned {
            let _ = output
                .send(Action::Watched(
                    pane,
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
        let _hangup = HangUpOnDrop(hangup);
        while let Ok(watch) = receiver.recv().await {
            if output.send(Action::Watched(pane, watch)).await.is_err() {
                break;
            }
        }
    })
}

fn watch(
    context: &transport::Context,
    sender: &async_channel::Sender<Watch>,
    hangup: &Mutex<Option<crate::control::Hangup>>,
) -> Result<(), String> {
    // Never start a daemon merely to watch it; the window starts one as soon
    // as it needs one, and this reconnects then.
    let scoped = context.is_scoped();
    let format_error = |error| {
        super::request_failure::message(error, super::request_failure::Activity::ViewWork, scoped)
    };
    let mut client = context.connect(false, transport::Purpose::Read)?;
    *hangup.lock().unwrap_or_else(|p| p.into_inner()) =
        Some(client.hangup().map_err(format_error)?);
    // The pane closed while this connected.
    if sender.is_closed() {
        return Ok(());
    }
    let daemon = Arc::new(client.proof().clone());
    let (mut revision, board) = work_client::watch_work(&mut client).map_err(format_error)?;
    sender
        .send_blocking(Watch::Board {
            version: BoardVersion {
                daemon: daemon.clone(),
                revision,
            },
            board: Arc::new(board),
            first: true,
        })
        .map_err(|_| "the Work pane closed".to_owned())?;
    loop {
        let (next, board) =
            work_client::next_work_board(&mut client, revision).map_err(format_error)?;
        revision = next;
        sender
            .send_blocking(Watch::Board {
                version: BoardVersion {
                    daemon: daemon.clone(),
                    revision,
                },
                board: Arc::new(board),
                first: false,
            })
            .map_err(|_| "the Work pane closed".to_owned())?;
    }
}

struct HangUpOnDrop(Arc<Mutex<Option<crate::control::Hangup>>>);

impl Drop for HangUpOnDrop {
    fn drop(&mut self) {
        if let Some(hangup) = self.0.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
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
}
