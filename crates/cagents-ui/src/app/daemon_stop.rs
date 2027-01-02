use super::*;
use crate::{
    chat::running_commands::will_stop,
    control::{
        ControlClient, ControlError, RequestError, StopReport, chats_and_terminals,
        shutdown_outcome_summary,
    },
    terminal::ipc::{ShutdownCapability, ShutdownOutcome},
};
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug, Clone)]
pub enum StopMessage {
    Confirm,
    Refresh,
    Cancel,
    Finished(Result<ShutdownOutcome, RequestError>),
    Refreshed(Result<(ShutdownCapability, Vec<String>), RequestError>),
    /// The daemon turned the request down, before it did anything, because it
    /// is still reconnecting what an earlier one left.
    Reconnecting(Request),
    /// The pause after that refusal is over.
    AskAgain(Request),
    /// The commands agents run in the background, read as the dialog opens.
    Commands(Vec<String>),
    Key(keyboard::Event),
}

/// What the dialog asks of the daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    Stop,
    Count,
}

/// How long the dialog goes on asking a daemon that is still reconnecting
/// chats and terminals, as `cagents daemon stop` does, and how often.
const RECONNECTING_PATIENCE: Duration = Duration::from_secs(30);
const RECONNECTING_PAUSE: Duration = Duration::from_millis(500);

/// Why such a daemon refused, as [`crate::control::Refusal::cause`] words it.
const RECONNECTING: &str = "The background service is still reconnecting chats and terminals";

/// What a stop confirmation does, which the dialog keeps saying whenever
/// Confirm is offered.
const CONSEQUENCE: &str = "Open chats and terminals close, and what their agents are doing stops, with any subagents and commands. None of it resumes on its own.";

/// What the dialog says when the daemon refused to count again; the earlier
/// result and its Refresh stay as they were.
fn refresh_refused(cause: &str) -> String {
    format!("{cause}, so the count was not refreshed. Try again in a moment.")
}

/// What the dialog says after a refused stop: nothing was stopped, the count
/// and its capability still stand, and Confirm still does what it did.
fn refused_detail(cause: &str) -> String {
    format!("{cause}, so nothing was stopped. Try again in a moment.\n\n{CONSEQUENCE}")
}

pub struct DaemonStop {
    core: Core,
    capability: ShutdownCapability,
    /// What agents run in the background, by what each does, to say what the
    /// stop loses. Consent stays with the capability's count.
    commands: Vec<String>,
    pending: bool,
    /// While the daemon only says that it is still reconnecting, until when
    /// it is asked again. Nothing is under way then, so the dialog can close.
    asking_until: Option<Instant>,
    /// The person closed the dialog while it was asking again. A request that
    /// is out is the last, and a stop it brings about is still reported.
    closing: bool,
    settled: bool,
    detail: String,
    /// What the dialog said before the refresh in flight, which it says
    /// again if a busy daemon refuses that refresh.
    before_refresh: Option<String>,
    /// What the tray that opened this dialog is told once it closes.
    report: Option<StopReport>,
    failed: Arc<AtomicBool>,
}

impl DaemonStop {
    /// What a stop closes, by the count that was confirmed.
    fn counted(&self) -> String {
        let open = chats_and_terminals(self.capability.live_terminals);
        match self.capability.background_subagents {
            0 => open,
            1 => format!("{open}, and 1 background subagent"),
            subagents => format!("{open}, and {subagents} background subagents"),
        }
    }

    /// The commands a stop ends, named while it can still be cancelled.
    fn commands_lost(&self) -> Option<String> {
        will_stop(&self.commands)
            .filter(|_| !self.settled)
            .map(|commands| format!("{commands}."))
    }

    /// Whether Cancel does something: nothing is asked of the daemon, or it is
    /// asked again and again and has done nothing yet.
    fn can_cancel(&self) -> bool {
        !self.pending || self.asking_until.is_some() && !self.closing
    }

    fn ask(&self, request: Request) -> Task<StopMessage> {
        let capability = self.capability.clone();
        cosmic::task::future(async move {
            tokio::task::spawn_blocking(move || match request {
                Request::Stop => answer(request, stop(capability), StopMessage::Finished),
                Request::Count => answer(request, count(), StopMessage::Refreshed),
            })
            .await
            .unwrap_or_else(|error| {
                let error = RequestError::Failed(error.to_string());
                match request {
                    Request::Stop => StopMessage::Finished(Err(error)),
                    Request::Count => StopMessage::Refreshed(Err(error)),
                }
            })
        })
    }

    /// The request is over, however it ended.
    fn answered(&mut self) {
        self.pending = false;
        self.asking_until = None;
        self.closing = false;
    }

    /// Reports to the tray and closes.
    fn close(&self) -> Task<StopMessage> {
        let report = self.report.clone().unwrap_or(StopReport::Cancelled);
        if let Ok(line) = serde_json::to_string(&report) {
            let _ = writeln!(std::io::stdout(), "{line}");
        }
        iced::exit().map(cosmic::Action::App)
    }

    /// Refused before anything was stopped: the reviewed count and its
    /// capability still stand, so Confirm stays available. A capability that
    /// expires meanwhile is answered as Expired.
    fn stop_refused(&mut self, cause: &str) -> Task<StopMessage> {
        self.detail = refused_detail(cause);
        // Focus stays on the safe choice, as when the dialog opened; Confirm
        // is one press away.
        focus_cancel()
    }

    /// The refresh issued nothing, so the dialog stays as it was, Refresh and
    /// the earlier result's text included; the refusal follows that text once.
    fn count_refused(&mut self, cause: &str) -> Task<StopMessage> {
        let before = self.before_refresh.take().unwrap_or_default();
        let refused = format!("\n\n{}", refresh_refused(cause));
        let earlier = before.strip_suffix(&refused).unwrap_or(&before);
        self.detail = format!("{earlier}{refused}");
        focus_cancel()
    }
}

fn focus_cancel() -> Task<StopMessage> {
    iced::widget::operation::focus(widget::Id::new("daemon-stop.cancel")).map(cosmic::Action::App)
}

/// What became of `request`. Only the refusal of a daemon that is still
/// reconnecting is asked about again: it comes before the daemon does
/// anything, while after any other failure a stop may be under way.
fn answer<T>(
    request: Request,
    result: Result<T, ControlError>,
    done: impl FnOnce(Result<T, RequestError>) -> StopMessage,
) -> StopMessage {
    match result {
        Err(error) if error.is_taking_over() => StopMessage::Reconnecting(request),
        result => done(result.map_err(RequestError::from)),
    }
}

fn stop(capability: ShutdownCapability) -> Result<ShutdownOutcome, ControlError> {
    client()?.confirm_shutdown(capability)
}

fn count() -> Result<(ShutdownCapability, Vec<String>), ControlError> {
    let mut client = client()?;
    let capability = client.shutdown_preflight()?.capability;
    Ok((capability, running_commands(&mut client)))
}

impl Application for DaemonStop {
    type Executor = cosmic::executor::Default;
    type Flags = (ShutdownCapability, Vec<String>, Arc<AtomicBool>);
    type Message = StopMessage;
    const APP_ID: &'static str = "dev.cagents.Cagents.StopConfirmation";
    fn init(core: Core, (capability, commands, failed): Self::Flags) -> (Self, Task<StopMessage>) {
        (
            Self {
                core,
                capability,
                commands,
                pending: false,
                asking_until: None,
                closing: false,
                settled: false,
                detail: CONSEQUENCE.into(),
                before_refresh: None,
                report: None,
                failed,
            },
            focus_cancel(),
        )
    }
    fn core(&self) -> &Core {
        &self.core
    }
    fn core_mut(&mut self) -> &mut Core {
        &mut self.core
    }
    // Closing answers the question with no, and waits for a stop under way, as
    // Cancel does: the tray reports how that ended.
    fn on_app_exit(&mut self) -> Option<StopMessage> {
        Some(StopMessage::Cancel)
    }
    fn on_close_requested(&self, _: window::Id) -> Option<StopMessage> {
        Some(StopMessage::Cancel)
    }
    fn update(&mut self, message: StopMessage) -> Task<StopMessage> {
        match message {
            StopMessage::Key(event) if is_escape_press(&event) => self.update(StopMessage::Cancel),
            StopMessage::Cancel if !self.pending => self.close(),
            StopMessage::Cancel if self.can_cancel() => {
                self.closing = true;
                Task::none()
            }
            StopMessage::Confirm if !self.pending && !self.settled => {
                self.pending = true;
                self.detail = "Stopping the background service…".into();
                self.ask(Request::Stop)
            }
            StopMessage::Refresh if !self.pending => {
                self.pending = true;
                self.before_refresh = Some(std::mem::replace(
                    &mut self.detail,
                    "Counting again…".into(),
                ));
                self.ask(Request::Count)
            }
            // Nothing was stopped, and nothing more is asked.
            StopMessage::Reconnecting(_)
            | StopMessage::AskAgain(_)
            | StopMessage::Refreshed(_)
            | StopMessage::Finished(Err(RequestError::Refused(_)))
                if self.pending && self.closing =>
            {
                self.close()
            }
            StopMessage::Reconnecting(request) if self.pending => {
                let first = self.asking_until.is_none();
                let until = *self
                    .asking_until
                    .get_or_insert_with(|| Instant::now() + RECONNECTING_PATIENCE);
                if Instant::now() >= until {
                    self.answered();
                    return match request {
                        Request::Stop => self.stop_refused(RECONNECTING),
                        Request::Count => self.count_refused(RECONNECTING),
                    };
                }
                self.detail = format!(
                    "{RECONNECTING}. {} as soon as it has finished.",
                    match request {
                        Request::Stop => "It will stop",
                        Request::Count => "They will be counted",
                    }
                );
                let again = cosmic::task::future(async move {
                    tokio::time::sleep(RECONNECTING_PAUSE).await;
                    StopMessage::AskAgain(request)
                });
                // Cancel can be pressed again from here on.
                if first {
                    Task::batch([again, focus_cancel()])
                } else {
                    again
                }
            }
            StopMessage::AskAgain(request) if self.pending => self.ask(request),
            StopMessage::Finished(result) if self.pending => {
                self.answered();
                let report = match result {
                    Err(RequestError::Refused(refusal)) => {
                        return self.stop_refused(refusal.cause());
                    }
                    Ok(outcome) => {
                        self.failed.store(
                            !matches!(outcome, ShutdownOutcome::Accepted { .. }),
                            Ordering::Release,
                        );
                        self.detail = shutdown_outcome_summary(&outcome);
                        StopReport::Finished { outcome }
                    }
                    Err(RequestError::TimedOut(error) | RequestError::Failed(error)) => {
                        self.failed.store(true, Ordering::Release);
                        self.detail = format!(
                            "Couldn't stop the background service. Refresh the count to try again.\n\n{error}"
                        );
                        StopReport::Failed { error }
                    }
                };
                self.settled = true;
                self.report = Some(report);
                focus_cancel()
            }
            StopMessage::Refreshed(result) if self.pending => {
                self.answered();
                match result {
                    Ok((capability, commands)) => {
                        self.capability = capability;
                        self.commands = commands;
                        self.settled = false;
                        self.report = None;
                        self.detail = CONSEQUENCE.into();
                    }
                    Err(RequestError::Refused(refusal)) => {
                        return self.count_refused(refusal.cause());
                    }
                    Err(RequestError::TimedOut(error) | RequestError::Failed(error)) => {
                        self.settled = true;
                        self.failed.store(true, Ordering::Release);
                        self.detail = format!(
                            "Couldn't count what is still open. Nothing was stopped by this. Refresh the count to try again.\n\n{error}"
                        );
                        self.report = Some(StopReport::Failed { error });
                    }
                }
                self.before_refresh = None;
                focus_cancel()
            }
            StopMessage::Commands(commands) => {
                self.commands = commands;
                Task::none()
            }
            _ => Task::none(),
        }
    }
    fn subscription(&self) -> Subscription<StopMessage> {
        event::listen_with(|event, _, _| match event {
            iced::Event::Keyboard(event) => Some(StopMessage::Key(event)),
            iced::Event::Window(window::Event::CloseRequested) => Some(StopMessage::Cancel),
            _ => None,
        })
    }
    fn view(&self) -> Element<'_, StopMessage> {
        // The window is small and a failed refresh or stop reports the
        // daemon's own error, so the explanation scrolls and the actions
        // stay in reach.
        widget::container(super::dialog_ui::scrolling_with_actions(
            widget::column::with_children(vec![
                crate::design::display("Stop background service?").into(),
                crate::design::title(self.counted()).into(),
            ])
            .push_maybe(self.commands_lost().map(crate::design::body))
            .push(crate::design::body(&self.detail))
            .spacing(space::L),
            super::dialog_ui::confirmation_actions(
                crate::ui_controls::button::secondary("Cancel")
                    .instead("Close", self.settled)
                    .id(widget::Id::new("daemon-stop.cancel"))
                    .on_press_maybe(self.can_cancel().then_some(StopMessage::Cancel)),
                widget::row::with_children(vec![
                    crate::ui_controls::button::secondary("Refresh count")
                        .on_press_maybe(
                            (!self.pending && self.settled && self.failed.load(Ordering::Acquire))
                                .then_some(StopMessage::Refresh),
                        )
                        .into(),
                    crate::ui_controls::button::destructive("Stop background service")
                        .id(widget::Id::new("daemon-stop.confirm"))
                        .on_press_maybe(
                            (!self.pending && !self.settled).then_some(StopMessage::Confirm),
                        )
                        .into(),
                ])
                .spacing(space::S),
            ),
            space::XL,
            Padding::ZERO.bottom(space::L),
            crate::design::base,
        ))
        .padding(super::dialog_ui::around_scrolling(space::XL))
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    }
}

/// How long the dialog waits to open for the commands it names, so that they
/// don't push its text down a moment later. A daemon that takes longer has
/// them named once it answers.
const COMMANDS_WAIT: std::time::Duration = std::time::Duration::from_millis(400);

/// The commands to open the dialog with, or `None` if the daemon hasn't said
/// in time.
fn commands_at_opening() -> Option<Vec<String>> {
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = send.send(client().map_or_else(|_| Vec::new(), |mut c| running_commands(&mut c)));
    });
    receive.recv_timeout(COMMANDS_WAIT).ok()
}

fn client() -> Result<ControlClient, ControlError> {
    let socket = crate::terminal::ipc::daemon_socket_path().map_err(ControlError::Connect)?;
    ControlClient::connect(&socket)
}

/// Every chat's background commands. Naming them must not stand in the way of
/// the stop, so a daemon that cannot say leaves them out.
fn running_commands(client: &mut ControlClient) -> Vec<String> {
    client
        .chat_running_commands()
        .inspect_err(|error| tracing::debug!(%error, "running commands were not read"))
        .unwrap_or_default()
        .into_iter()
        .flat_map(|chat| chat.commands)
        .collect()
}

pub fn run_daemon_stop_confirmation(
    capability: ShutdownCapability,
) -> Result<(), Box<dyn std::error::Error>> {
    use cosmic::app::cosmic::Cosmic;
    type Shell = Cosmic<DaemonStop>;
    let failed = Arc::new(AtomicBool::new(false));
    let initial = capability;
    let opening = commands_at_opening();
    let result_flag = failed.clone();
    iced::daemon(
        move || {
            let (window, open) = window::open(window::Settings {
                size: iced::Size::new(640.0, 340.0),
                exit_on_close_request: false,
                ..window::Settings::default()
            });
            let core =
                crate::window_system::starting_core(window, cagents::settings::AppTheme::System);
            let (shell, task) = Shell::init((
                core,
                (
                    initial.clone(),
                    opening.clone().unwrap_or_default(),
                    failed.clone(),
                ),
            ));
            if opening.is_some() {
                return (shell, iced::Task::batch([open.discard(), task]));
            }
            let commands = cosmic::task::future(async {
                StopMessage::Commands(
                    tokio::task::spawn_blocking(|| {
                        client()
                            .map_or_else(|_| Vec::new(), |mut client| running_commands(&mut client))
                    })
                    .await
                    .unwrap_or_default(),
                )
            });
            (shell, iced::Task::batch([open.discard(), task, commands]))
        },
        Shell::update,
        Shell::view,
    )
    .subscription(Shell::subscription)
    .title(|_: &Shell, _| "Stop cagents background service".to_string())
    .style(crate::window_system::style)
    .theme(Shell::theme)
    .settings(iced::Settings {
        is_daemon: false,
        ..iced::Settings::default()
    })
    .run()?;
    if result_flag.load(Ordering::Acquire) {
        Err("Background service shutdown was rejected or unconfirmed".into())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{control::Refusal, terminal::ipc::ProtocolErrorCode};
    use cosmic::iced::futures::{StreamExt as _, executor::block_on};

    fn confirmation(count: u64) -> DaemonStop {
        let capability = ShutdownCapability {
            proof: HostSessionProof {
                host_session_id: crate::model::HostSessionId::new("host"),
                boot_id: crate::model::BootId::new("boot"),
                host_incarnation: crate::model::HostIncarnation::new("incarnation"),
            },
            token: "bounded-capability".into(),
            inventory_generation: 4,
            live_terminals: count,
            background_subagents: 0,
            background_identity: String::new(),
            expires_at_unix_ms: i64::MAX,
        };
        DaemonStop::init(
            Core::default(),
            (capability, Vec::new(), Arc::new(AtomicBool::new(false))),
        )
        .0
    }

    #[test]
    fn shutdown_confirmation_initial_and_refreshed_focus_is_cancel() {
        let mut app = confirmation(2);
        let (_app, initial) = DaemonStop::init(
            Core::default(),
            (
                app.capability.clone(),
                Vec::new(),
                Arc::new(AtomicBool::new(false)),
            ),
        );
        // Map only the UI message type to reuse the real focus-operation tree
        // reader; no shutdown or refresh task is polled by this test.
        let initial = initial.map(|_| cosmic::Action::App(Message::DismissStatus));
        let view = app.view().map(|_| Message::DismissStatus);
        assert_eq!(
            super::super::tests::focused_element(view, initial),
            Some(widget::Id::new("daemon-stop.cancel"))
        );
        let unpolled_refresh = app.update(StopMessage::Refresh);
        assert!(app.pending);
        let task = app
            .update(StopMessage::Refreshed(Ok((
                app.capability.clone(),
                Vec::new(),
            ))))
            .map(|_| cosmic::Action::App(Message::DismissStatus));
        assert_eq!(
            super::super::tests::focused_element(app.view().map(|_| Message::DismissStatus), task),
            Some(widget::Id::new("daemon-stop.cancel"))
        );
        assert!(!app.pending);
        drop(unpolled_refresh);
    }

    #[test]
    fn counted_confirmation_suppresses_duplicates_and_requires_refresh_after_rejection() {
        for count in [0, 1, 20] {
            let mut app = confirmation(count);
            let _unpolled = app.update(StopMessage::Confirm);
            assert!(app.pending);
            let _duplicate = app.update(StopMessage::Confirm);
            assert_eq!(app.capability.live_terminals, count);
            let _ = app.update(StopMessage::Finished(Ok(
                ShutdownOutcome::InventoryChanged {
                    current_count: count + 1,
                },
            )));
            assert!(app.settled);
            assert!(!app.pending);
            let _rejected = app.update(StopMessage::Confirm);
            assert!(
                !app.pending,
                "stale confirmation cannot send another commit"
            );
            let _ = app.update(StopMessage::Refresh);
            let mut fresh = app.capability.clone();
            fresh.live_terminals = count + 1;
            fresh.inventory_generation += 1;
            let _ = app.update(StopMessage::Refreshed(Ok((fresh, Vec::new()))));
            assert!(!app.pending);
            assert!(!app.settled);
            assert_eq!(app.capability.live_terminals, count + 1);
        }
    }

    /// The commands a stop would lose are named while it can still be
    /// cancelled, and no longer once the dialog reports a result.
    #[test]
    fn the_commands_a_stop_would_end_are_named_until_it_is_settled() {
        let named = Some("2 commands will stop: Run host tests, Build.".to_owned());
        let mut app = confirmation(3);
        assert_eq!(app.commands_lost(), None);
        let commands = vec!["Run host tests".to_owned(), "Build".to_owned()];
        let _ = app.update(StopMessage::Commands(commands.clone()));
        assert_eq!(app.commands_lost(), named);
        let _unpolled = app.update(StopMessage::Confirm);
        let _ = app.update(StopMessage::Finished(Ok(ShutdownOutcome::Expired)));
        assert_eq!(app.commands_lost(), None);
        let _unpolled = app.update(StopMessage::Refresh);
        let fresh = app.capability.clone();
        let _ = app.update(StopMessage::Refreshed(Ok((fresh, commands))));
        assert_eq!(app.commands_lost(), named);
    }

    #[test]
    fn the_count_says_chats_and_terminals_and_leaves_out_no_subagents() {
        let mut app = confirmation(1);
        assert_eq!(app.counted(), "1 chat or terminal");
        app.capability.live_terminals = 3;
        app.capability.background_subagents = 2;
        assert_eq!(
            app.counted(),
            "3 chats and terminals, and 2 background subagents"
        );
    }

    #[test]
    fn expiry_restart_and_async_failure_are_visible_and_cancel_is_nonmutating() {
        for outcome in [
            Ok(ShutdownOutcome::Expired),
            Ok(ShutdownOutcome::DaemonRestarted),
            Err(RequestError::Failed("connection lost".into())),
        ] {
            let mut app = confirmation(3);
            let _cancel = app.update(StopMessage::Cancel);
            assert!(!app.pending);
            assert!(!app.failed.load(Ordering::Acquire));
            let _unpolled = app.update(StopMessage::Confirm);
            let _ = app.update(StopMessage::Finished(outcome));
            assert!(app.failed.load(Ordering::Acquire));
            assert!(app.settled);
            // The tray takes the last report, so a close asked for twice at
            // once gives the same one again.
            let report = app.report.clone();
            assert!(report.is_some());
            let _closed = app.update(StopMessage::Cancel);
            assert_eq!(app.report, report);
        }
    }

    /// A busy daemon refused the stop before stopping anything, so the
    /// reviewed count and capability still stand: Confirm works again at
    /// once, nothing is reported as failed, and the dialog says why.
    #[test]
    fn a_busy_refusal_leaves_confirm_available() {
        let mut app = confirmation(3);
        let capability = app.capability.clone();
        let _unpolled = app.update(StopMessage::Confirm);
        let _ = app.update(StopMessage::Finished(Err(RequestError::Refused(
            Refusal::Busy,
        ))));
        assert!(!app.pending);
        assert!(!app.settled, "Confirm is still available");
        assert!(!app.failed.load(Ordering::Acquire));
        assert_eq!(app.report, None, "closing now reports a cancellation");
        assert_eq!(app.capability, capability);
        assert_eq!(app.detail, refused_detail(Refusal::Busy.cause()));
        // The tray says the same of the same refusal.
        assert!(app.detail.starts_with(crate::control::STOP_REFUSED_BUSY));
        let _unpolled = app.update(StopMessage::Confirm);
        assert!(app.pending, "the same stop is asked again");

        // A busy refresh after a failed stop leaves that failure and its
        // Refresh in place, rather than reporting a second failure.
        let mut app = confirmation(3);
        let _unpolled = app.update(StopMessage::Confirm);
        let _ = app.update(StopMessage::Finished(Ok(ShutdownOutcome::Expired)));
        let report = app.report.clone();
        let failure = app.detail.clone();
        let refused = format!(
            "{failure}\n\nThe background service was busy finishing another operation, so the count was not refreshed. Try again in a moment."
        );
        for _ in 0..2 {
            let _unpolled = app.update(StopMessage::Refresh);
            let _ = app.update(StopMessage::Refreshed(Err(RequestError::Refused(
                Refusal::Busy,
            ))));
            assert!(!app.pending && app.settled);
            assert_eq!(app.report, report);
            assert_eq!(app.capability, capability);
            // Why the stop is unavailable stays said, and repeated
            // refusals do not stack.
            assert_eq!(app.detail, refused);
        }
        let _unpolled = app.update(StopMessage::Refresh);
        assert!(app.pending, "Refresh can be asked again");
    }

    fn closes(task: Task<StopMessage>) -> bool {
        let mut actions = iced::runtime::task::into_stream(task).expect("something to do");
        matches!(block_on(actions.next()), Some(iced::runtime::Action::Exit))
    }

    /// A daemon that took over from another can't stop or count until it has
    /// reconnected what that one left. The dialog asks again for a while, and
    /// then says why nothing was stopped.
    #[test]
    fn a_daemon_still_reconnecting_is_asked_again_for_a_while() {
        let mut app = confirmation(3);
        let capability = app.capability.clone();
        let _unpolled = app.update(StopMessage::Confirm);
        assert!(!app.can_cancel(), "the first request may be stopping it");
        for _ in 0..3 {
            let _unpolled = app.update(StopMessage::Reconnecting(Request::Stop));
            assert!(app.pending && app.can_cancel());
            assert!(app.detail.starts_with(RECONNECTING), "{}", app.detail);
            let asked = app.update(StopMessage::AskAgain(Request::Stop));
            assert_eq!(asked.units(), 1);
        }
        app.asking_until = Some(Instant::now());
        let _ = app.update(StopMessage::Reconnecting(Request::Stop));
        assert!(!app.pending && !app.settled, "Confirm is still available");
        assert!(!app.failed.load(Ordering::Acquire));
        assert_eq!(app.report, None);
        assert_eq!(app.capability, capability);
        assert_eq!(app.detail, refused_detail(RECONNECTING));

        // A count asks again the same way, and a later one has its own wait.
        let _unpolled = app.update(StopMessage::Confirm);
        let _ = app.update(StopMessage::Finished(Ok(ShutdownOutcome::DaemonRestarted)));
        let failure = app.detail.clone();
        let _unpolled = app.update(StopMessage::Refresh);
        let _unpolled = app.update(StopMessage::Reconnecting(Request::Count));
        app.asking_until = Some(Instant::now());
        let _ = app.update(StopMessage::Reconnecting(Request::Count));
        assert!(!app.pending && app.settled);
        assert_eq!(
            app.detail,
            format!("{failure}\n\n{}", refresh_refused(RECONNECTING))
        );
        let _unpolled = app.update(StopMessage::Refresh);
        assert_eq!(app.asking_until, None);
        let _ = app.update(StopMessage::Refreshed(Ok((capability, Vec::new()))));
        assert!(!app.pending && !app.settled);
    }

    /// While the daemon has only refused, closing the dialog ends the asking
    /// and no stop is sent any more. One it already took is still reported.
    #[test]
    fn closing_while_the_daemon_reconnects_asks_for_nothing_more() {
        let waiting = || {
            let mut app = confirmation(3);
            let _unpolled = app.update(StopMessage::Confirm);
            let _unpolled = app.update(StopMessage::Reconnecting(Request::Stop));
            let _ = app.update(StopMessage::Cancel);
            assert!(!app.can_cancel());
            app
        };
        assert!(closes(
            waiting().update(StopMessage::AskAgain(Request::Stop))
        ));
        assert!(closes(
            waiting().update(StopMessage::Reconnecting(Request::Stop))
        ));
        let mut app = waiting();
        let accepted = ShutdownOutcome::Accepted {
            live_terminals_before: 3,
            termination_requested: true,
        };
        let _ = app.update(StopMessage::Finished(Ok(accepted.clone())));
        assert_eq!(app.report, Some(StopReport::Finished { outcome: accepted }));
        assert!(app.can_cancel());
    }

    /// Only the refusal that comes before the daemon does anything is asked
    /// about again. Without an answer the stop may have been accepted.
    #[test]
    fn a_stop_that_may_be_under_way_is_not_asked_for_again() {
        let refused = |message: &str, retryable| {
            Err(ControlError::Remote {
                code: ProtocolErrorCode::TerminalUnavailable,
                message: message.into(),
                retryable,
            })
        };
        let after = |result| answer(Request::Stop, result, StopMessage::Finished);
        use crate::terminal::ipc::{DAEMON_STOPPING, DAEMON_TAKING_OVER};
        assert!(matches!(
            after(refused(DAEMON_TAKING_OVER, true)),
            StopMessage::Reconnecting(Request::Stop)
        ));
        for result in [
            refused(DAEMON_TAKING_OVER, false),
            refused(DAEMON_STOPPING, true),
            Err(ControlError::ConnectionClosed),
        ] {
            assert!(matches!(after(result), StopMessage::Finished(Err(_))));
        }
    }

    #[test]
    fn closing_the_dialog_never_confirms_and_waits_for_a_stop_under_way() {
        let mut app = confirmation(3);
        let Some(close @ StopMessage::Cancel) = app.on_app_exit() else {
            panic!("the title bar's button answers with Cancel");
        };
        let _unpolled = app.update(StopMessage::Confirm);
        let waits = app.update(close);
        assert_eq!(waits.units(), 0, "the dialog stays to report the stop");
        assert!(app.pending);
    }

    #[test]
    fn the_tray_is_told_the_typed_outcome_and_the_dialog_shows_plain_copy() {
        let mut app = confirmation(3);
        assert_eq!(app.report, None, "closing untouched reports a cancellation");
        let _unpolled = app.update(StopMessage::Confirm);
        let accepted = ShutdownOutcome::Accepted {
            live_terminals_before: 3,
            termination_requested: true,
        };
        let _ = app.update(StopMessage::Finished(Ok(accepted.clone())));
        assert_eq!(app.detail, "Stopping… 3 chats and terminals will close");
        assert_eq!(app.report, Some(StopReport::Finished { outcome: accepted }));
        let line = serde_json::to_string(app.report.as_ref().unwrap()).unwrap();
        assert_eq!(
            serde_json::from_str::<StopReport>(&line).unwrap(),
            app.report.unwrap()
        );
    }
}
