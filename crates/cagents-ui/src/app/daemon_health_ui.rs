use super::*;
use crate::{daemon::restart::Review, daemon_health};

#[derive(Clone, Debug)]
pub enum PreparedTarget {
    Restart(Arc<crate::daemon::RestartTarget>),
    /// The daemon of the device this window shows, which that device pins
    /// again before it stops it.
    DeviceRestart {
        daemon: String,
        review: Review,
    },
    StartOnly,
}

#[derive(Default)]
pub(super) struct State {
    pub health: daemon_health::State,
    /// Each other device's health, while the window shows several (#5592).
    pub devices: super::device_health::DeviceStates,
    pub confirmation: bool,
    preparing: bool,
    restarting: bool,
    starting_only: bool,
    generation: u64,
    target: Option<PreparedTarget>,
    /// What the restart being confirmed or running stops on a device.
    stops: Option<Review>,
    error: Option<String>,
    focus: usize,
    restore_keyboard_nav: Option<bool>,
}

#[derive(Clone, Debug)]
pub enum Action {
    Open,
    ReopenWindow,
    CheckAgain {
        generation: u64,
    },
    Cancel,
    Confirm {
        generation: u64,
    },
    Prepared {
        generation: u64,
        target: Result<PreparedTarget, String>,
    },
    Finished(Result<(), String>),
}

impl State {
    fn available_action(&self) -> Option<Action> {
        if self.preparing || self.restarting || !self.health.unavailable() {
            None
        } else if self.target.is_some() {
            Some(Action::Confirm {
                generation: self.generation,
            })
        } else if self.error.is_some() {
            Some(Action::CheckAgain {
                generation: self.generation,
            })
        } else {
            None
        }
    }
}

impl Cagents {
    pub(super) fn update_daemon_health_ui(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Open
                if self.daemon_health_ui.health.unavailable()
                    && !self.modal_is_open()
                    && !self.daemon_health_ui.restarting =>
            {
                let state = &mut self.daemon_health_ui;
                state.confirmation = true;
                state.restore_keyboard_nav = Some(self.core.keyboard_nav());
                self.core.set_keyboard_nav(false);
                self.prepare_daemon_restart()
            }
            Action::CheckAgain { generation }
                if generation == self.daemon_health_ui.generation
                    && !self.modal_covers(ModalLayer::DaemonHealth)
                    && self.daemon_health_ui.confirmation
                    && matches!(
                        self.daemon_health_ui.available_action(),
                        Some(Action::CheckAgain { .. })
                    ) =>
            {
                self.prepare_daemon_restart()
            }
            Action::Prepared { generation, target }
                if self.daemon_health_ui.confirmation
                    && self.daemon_health_ui.preparing
                    && self.daemon_health_ui.generation == generation =>
            {
                let state = &mut self.daemon_health_ui;
                state.preparing = false;
                state.focus = 0;
                match target {
                    Ok(target) => {
                        if let PreparedTarget::DeviceRestart { review, .. } = &target {
                            state.stops = Some(review.clone());
                        }
                        state.target = Some(target);
                    }
                    Err(error) => {
                        state.error = Some(format!(
                            "Couldn't check the background service, so nothing was stopped.\n{error}"
                        ));
                    }
                }
                self.focus_daemon_health_if_exposed()
            }
            Action::Cancel
                if self.daemon_health_ui.confirmation && !self.daemon_health_ui.restarting =>
            {
                self.daemon_health_ui.confirmation = false;
                self.daemon_health_ui.starting_only = false;
                self.daemon_health_ui.target = None;
                self.daemon_health_ui.stops = None;
                if let Some(restore) = self.daemon_health_ui.restore_keyboard_nav.take() {
                    self.core.set_keyboard_nav(restore);
                }
                self.focus_after_closing(ModalLayer::DaemonHealth)
            }
            Action::Confirm { generation }
                if generation == self.daemon_health_ui.generation
                    && !self.modal_covers(ModalLayer::DaemonHealth)
                    && self.daemon_health_ui.confirmation
                    && matches!(
                        self.daemon_health_ui.available_action(),
                        Some(Action::Confirm { .. })
                    ) =>
            {
                let Some(target) = self.daemon_health_ui.target.take() else {
                    return Task::none();
                };
                self.daemon_health_ui.starting_only = matches!(target, PreparedTarget::StartOnly);
                self.daemon_health_ui.restarting = true;
                cosmic::task::future(async move {
                    Message::DaemonHealthUi(Action::Finished(restart(target).await))
                })
            }
            Action::Finished(result) if self.daemon_health_ui.restarting => {
                self.daemon_health_ui.restarting = false;
                match result {
                    Ok(()) => {
                        self.daemon_health_ui.confirmation = false;
                        self.daemon_health_ui.starting_only = false;
                        self.daemon_health_ui.error = None;
                        if let Some(restore) = self.daemon_health_ui.restore_keyboard_nav.take() {
                            self.core.set_keyboard_nav(restore);
                        }
                    }
                    Err(error) => {
                        let act = if self.daemon_health_ui.starting_only {
                            "start"
                        } else {
                            "restart"
                        };
                        self.daemon_health_ui.error =
                            Some(format!("Couldn't {act} the background service.\n{error}"));
                    }
                }
                if self.daemon_health_ui.confirmation {
                    // An Enter held on Restart does not cancel what failed.
                    self.input_focus.held_key.forget();
                    self.daemon_health_ui.focus = 0;
                    self.focus_daemon_health_if_exposed()
                } else {
                    self.focus_after_closing(ModalLayer::DaemonHealth)
                }
            }
            Action::ReopenWindow => {
                if self.window_exit.exit.is_some() {
                    return Task::none();
                }
                match spawn_reopen_after_exit() {
                    Ok(()) => self.commit_application_exit(None),
                    Err(error) => {
                        self.status = Some(TransientNotice::error(
                            Raised::Asked,
                            format!(
                                "Couldn't reopen this window automatically. Close and open cagents again. {error}"
                            ),
                        ));
                        Task::none()
                    }
                }
            }
            _ => Task::none(),
        }
    }
    /// Verification never signals a process. A newly captured target still
    /// requires the person's separate Restart confirmation.
    fn prepare_daemon_restart(&mut self) -> Task<Message> {
        let state = &mut self.daemon_health_ui;
        state.generation = state.generation.wrapping_add(1);
        state.preparing = true;
        state.starting_only = false;
        state.target = None;
        state.stops = None;
        state.error = None;
        state.focus = 0;
        let generation = state.generation;
        let preparation = cosmic::task::future(async move {
            let target = prepare(crate::device::selected()).await;
            Message::DaemonHealthUi(Action::Prepared { generation, target })
        });
        Task::batch([preparation, health_focus(state, 0)])
    }

    pub(super) fn focus_daemon_health_after_cover(&mut self) -> Task<Message> {
        self.daemon_health_ui.focus = 0;
        self.focus_daemon_health_if_exposed()
    }

    fn focus_daemon_health_if_exposed(&self) -> Task<Message> {
        if self.modal_covers(ModalLayer::DaemonHealth) {
            Task::none()
        } else {
            health_focus(&self.daemon_health_ui, 0)
        }
    }

    pub(super) fn adopt_daemon_health_keyboard_nav(&mut self, restore: bool) -> bool {
        if !self.daemon_health_ui.confirmation {
            return false;
        }
        self.daemon_health_ui.restore_keyboard_nav = Some(restore);
        self.core.set_keyboard_nav(false);
        true
    }
    pub(super) fn daemon_health_key_event(
        &mut self,
        event: &keyboard::Event,
        captured: bool,
    ) -> Option<Task<Message>> {
        let keyboard::Event::KeyPressed { key, modifiers, .. } = event else {
            return None;
        };
        let keyboard::Key::Named(key) = key else {
            return Some(Task::none());
        };
        use keyboard::key::Named;
        if self.daemon_health_ui.restarting {
            return Some(Task::none());
        }
        if matches!(key, Named::Tab | Named::ArrowLeft | Named::ArrowRight) {
            let count = 1 + usize::from(self.daemon_health_ui.available_action().is_some());
            let backwards = modifiers.shift() || *key == Named::ArrowLeft;
            self.daemon_health_ui.focus = if backwards {
                (self.daemon_health_ui.focus.min(count - 1) + count - 1) % count
            } else {
                (self.daemon_health_ui.focus + 1) % count
            };
            return Some(health_focus(
                &self.daemon_health_ui,
                self.daemon_health_ui.focus,
            ));
        }
        if *key == Named::Enter
            && !captured
            && !modifiers.control()
            && !modifiers.alt()
            && !modifiers.logo()
            && self.input_focus.held_key.admits(
                event,
                held_key::Surface::DaemonHealth(self.daemon_health_ui.generation),
            )
        {
            let action = if self.daemon_health_ui.focus == 1 {
                self.daemon_health_ui
                    .available_action()
                    .unwrap_or(Action::Cancel)
            } else {
                Action::Cancel
            };
            return Some(self.update_daemon_health_ui(action));
        }
        Some(Task::none())
    }
    pub(super) fn daemon_health_banner(&self) -> Element<'_, Message> {
        let device = self.device_update_banner();
        // A device window whose daemon speaks another protocol says which
        // side to update, and offers to, in place of the protocol numbers.
        // A device this window failed to open is offered beside its health.
        let health = if self.device_update_replaces_health() {
            None
        } else {
            self.own_daemon_health_banner()
        };
        match (device, health) {
            (Some(device), Some(health)) => widget::column::with_children(vec![device, health])
                .spacing(space::XS)
                .into(),
            (Some(banner), None) | (None, Some(banner)) => banner,
            (None, None) => iced::widget::Space::new().height(Length::Shrink).into(),
        }
    }

    pub(super) fn own_daemon_health_banner(&self) -> Option<Element<'_, Message>> {
        // While this window is going to the new service's version on its own,
        // don't ask the person to close and reopen it in the seconds before
        // it changes by itself.
        if matches!(
            self.daemon_health_ui.health,
            daemon_health::State::Incompatible { .. }
        ) && crate::device::selected().is_none()
            && self.succession_changing()
        {
            return None;
        }
        let (detail, alike) = health_details(&self.daemon_health_ui.health)?;
        let incompatible = matches!(
            self.daemon_health_ui.health,
            daemon_health::State::Incompatible { .. }
        );
        let action: Element<'_, Message> = if incompatible {
            // Reopening the window reconnects cleanly without stopping any
            // running chats, terminals, or subagents.
            crate::ui_controls::button::primary("Reopen window")
                .on_press_maybe(
                    (!self.modal_is_open())
                        .then_some(Message::DaemonHealthUi(Action::ReopenWindow)),
                )
                .into()
        } else {
            crate::ui_controls::button::secondary("Restart background service")
                .instead(
                    if self.daemon_health_ui.starting_only {
                        "Starting…"
                    } else {
                        "Restarting…"
                    },
                    self.daemon_health_ui.restarting,
                )
                .on_press_maybe(
                    (!self.daemon_health_ui.restarting && !self.modal_is_open())
                        .then_some(Message::DaemonHealthUi(Action::Open)),
                )
                .into()
        };
        Some(health_banner(detail, alike, Some(action)))
    }

    pub(super) fn daemon_health_dialog(&self) -> Option<Element<'_, Message>> {
        let state = &self.daemon_health_ui;
        if !state.confirmation {
            return None;
        }
        let start_only =
            matches!(state.target, Some(PreparedTarget::StartOnly)) || state.starting_only;
        let device = crate::device::selected().map(|device| device.name.as_str());
        let mut rows: Vec<Element<'_, Message>> = if start_only {
            vec![
                design::title(match device {
                    Some(device) => format!("Start the background service on {device}?"),
                    None => "Start the background service?".to_owned(),
                })
                .into(),
                notice_body(
                    "The background service isn't running. Starting it lets this window reconnect to your chats and terminals.",
                ),
            ]
        } else if let Some(device) = device {
            let mut rows = vec![
                design::title(format!("Restart the background service on {device}?")).into(),
                notice_body(state.stops.as_ref().map_or_else(
                    || device_stops_unread(device),
                    |stops| device_stops(device, stops),
                )),
            ];
            if !state.stops.as_ref().is_some_and(nothing_runs) {
                rows.push(notice_detail(format!(
                    "What their agents are doing stops, with any subagents and commands. You can resume a chat afterwards if its agent saved it. Files and drafts on {device} are kept."
                )));
                rows.push(notice_detail(GOES_ON));
            }
            rows.push(notice_detail(forced_stop(&state.health)));
            rows
        } else {
            vec![
                design::title("Restart the background service?").into(),
                notice_body(
                    "Its chats and terminals close, and what their agents are doing stops, with any subagents and commands. You can resume a chat afterwards if its agent saved it. Files and drafts are kept.",
                ),
                notice_detail(GOES_ON),
                notice_detail(forced_stop(&state.health)),
            ]
        };
        if !start_only
            && matches!(
                state.health,
                daemon_health::State::Unresponsive { disk: true, .. }
            )
        {
            rows.push(notice_detail(
                "It seems to be waiting for a disk or network drive. If that stays stuck, the new one may wait for it too.",
            ));
        }
        if state.preparing {
            rows.push(notice_detail(match device {
                Some(device) => format!("Asking {device} what it runs…"),
                None => "Checking the background service…".to_owned(),
            }));
        }
        if state.restarting {
            rows.push(notice_detail(if state.starting_only {
                "Starting the background service…"
            } else {
                "Restarting the background service…"
            }));
        }
        if let Some(error) = &state.error {
            rows.push(notice_detail(error));
        }
        let available_action = state.available_action();
        let confirm = if matches!(available_action, Some(Action::CheckAgain { .. })) {
            crate::ui_controls::button::secondary("Check again")
                .keep_room_for(["Restart background service", "Start background service"])
        } else if start_only {
            crate::ui_controls::button::primary("Start background service")
                .keep_room_for(["Restart background service", "Check again"])
        } else {
            crate::ui_controls::button::destructive("Restart background service")
                .keep_room_for(["Start background service", "Check again"])
        };
        let actions = dialog_ui::confirmation_actions(
            crate::ui_controls::button::secondary("Cancel")
                .id(widget::Id::new("daemon-health.cancel"))
                .on_press_maybe(
                    (!state.restarting).then_some(Message::DaemonHealthUi(Action::Cancel)),
                ),
            confirm
                .id(health_action_id(state))
                .on_press_maybe(available_action.clone().map(Message::DaemonHealthUi)),
        );
        // The explanation and a long error scroll; Cancel and the restart
        // stay in reach.
        let overlay = dialog_ui::overlay(
            dialog_ui::scrolling_surface_with_actions(
                widget::column::with_children(rows).spacing(space::M),
                actions,
                560.0,
                dialog_ui::MAX_HEIGHT,
            ),
            (!state.restarting).then_some(Message::DaemonHealthUi(Action::Cancel)),
            1.0,
        );
        // Both pointer state and lifted named state belong to this review and
        // action. A held Check again cannot become a Restart press.
        Some(
            iced::widget::keyed::Column::with_children([(
                (
                    state.generation,
                    matches!(available_action, Some(Action::CheckAgain { .. })),
                    start_only,
                ),
                widget::container(overlay).id(health_marker(state)).into(),
            )])
            .width(Length::Fill)
            .height(Length::Fill)
            .into(),
        )
    }
}

/// The daemon a restart would stop: this computer's, pinned here, or the one
/// `device` reports over SSH.
async fn prepare(device: Option<&crate::device::Device>) -> Result<PreparedTarget, String> {
    if let Some(device) = device {
        let review = match crate::device::remote_restart::review(device).await {
            Ok(review) => review,
            // An older cagents can't review a restart, but one that isn't
            // running only needs starting, which this window's bridge does.
            Err(error) => {
                let missing = tokio::task::spawn_blocking(|| {
                    let window = crate::device::registry().primary();
                    window.existing_socket_path().is_ok_and(|socket| {
                        crate::control::ControlClient::connect(&socket).is_err()
                    }) && window.existing_daemon_missing()
                })
                .await
                .unwrap_or(false);
                return if missing {
                    Ok(PreparedTarget::StartOnly)
                } else {
                    Err(error)
                };
            }
        };
        return Ok(match review.daemon.clone() {
            Some(daemon) => PreparedTarget::DeviceRestart { daemon, review },
            None => PreparedTarget::StartOnly,
        });
    }
    match tokio::task::spawn_blocking(crate::daemon::restart_target).await {
        Ok(Ok(Some(target))) => Ok(PreparedTarget::Restart(Arc::new(target))),
        Ok(Ok(None)) => Ok(PreparedTarget::StartOnly),
        Ok(Err(error)) => Err(error.to_string()),
        Err(error) => Err(error.to_string()),
    }
}

/// Stops the confirmed `target`, if any, and waits for its replacement.
async fn restart(target: PreparedTarget) -> Result<(), String> {
    let target = match target {
        PreparedTarget::DeviceRestart { daemon, .. } => {
            let device =
                crate::device::selected().ok_or("This window no longer shows a device.")?;
            // The device starts it again itself. Reaching it now clears the
            // banner; when that fails, the banner already says why.
            crate::device::remote_restart::restart(device, &daemon).await?;
            let _ = tokio::task::spawn_blocking(|| {
                crate::terminal::connect_ready_daemon_for_explicit_action().map(drop)
            })
            .await;
            return Ok(());
        }
        PreparedTarget::Restart(target) => Some(target),
        PreparedTarget::StartOnly => None,
    };
    tokio::task::spawn_blocking(move || {
        if let Some(target) = target {
            target.terminate().map_err(|error| error.to_string())?;
        }
        // On a device this starts the daemon through its bridge.
        crate::terminal::connect_ready_daemon_for_explicit_action()
            .map(drop)
            .map_err(|error| error.to_string())
    })
    .await
    .map_err(|error| error.to_string())?
}

/// What happens to a daemon that doesn't stop when asked.
fn forced_stop(health: &daemon_health::State) -> &'static str {
    if matches!(health, daemon_health::State::Stopping { .. }) {
        "If it still can't stop within five seconds, it is ended anyway. A program it couldn't close may keep running."
    } else {
        "If it can't stop within five seconds, it is ended anyway."
    }
}

/// Whether the device counted, and found nothing a restart would stop.
fn nothing_runs(review: &Review) -> bool {
    review.sessions == Some(0) && review.background_subagents == Some(0)
}

/// What a restart may not end for good, which the dialog says beside what it
/// stops.
const GOES_ON: &str = "Agents given a task by another agent, the command line or a phone may go on by themselves afterwards.";

/// What restarting `device`'s daemon stops, as that device counted it. Its
/// daemon also hosts work this window doesn't show, so an unknown count says
/// that rather than what is open here.
fn device_stops(device: &str, review: &Review) -> String {
    let Some(sessions) = review.sessions else {
        return format!(
            "{device} couldn't say what is running there. Every chat and terminal on it will close, including those opened from other windows."
        );
    };
    let subagents = match review.background_subagents.unwrap_or_default() {
        0 => String::new(),
        1 => " and 1 background subagent".to_owned(),
        count => format!(" and {count} background subagents"),
    };
    let open = crate::control::chats_and_terminals(sessions);
    match sessions {
        0 if subagents.is_empty() => format!("No chat or terminal is running on {device}."),
        1 => format!("{open}{subagents} running on {device} will close."),
        _ => format!(
            "{open}{subagents} running on {device} will close, including those opened from other windows."
        ),
    }
}

/// The same, before the device has said.
fn device_stops_unread(device: &str) -> String {
    format!(
        "Every chat and terminal running on {device} will close, including those opened from other windows."
    )
}

/// What the banner says about an unavailable daemon, or nothing while it
/// answers, with what it would say in the other states the same outage can
/// pass through.
fn health_details(health: &daemon_health::State) -> Option<(String, Vec<String>)> {
    let device = crate::device::selected().map(|device| device.name.as_str());
    let now = std::time::SystemTime::now();
    let zone = jiff::tz::TimeZone::system();
    let detail = health_detail_in(health, device, now, &zone)?;
    let alike = outage_alike(health)
        .iter()
        .filter_map(|state| health_detail_in(state, device, now, &zone))
        .collect();
    Some((detail, alike))
}

/// The states an outage in `health` can read as without being resolved or
/// changing what the reader can do. A daemon that stops answering can go on
/// to refuse connections and back, each time from a new moment and after a
/// new wait, so both hold the room of either, read from the same moment and
/// with the widest wait. A protocol mismatch holds until a compatible reply
/// clears it, and asks for a restart instead of waiting, so it reads alone.
fn outage_alike(health: &daemon_health::State) -> Vec<daemon_health::State> {
    /// Reads "999 ms", as wide as any wait up to 9999 s reads.
    const WIDEST_WAIT: std::time::Duration = std::time::Duration::from_millis(999);
    match *health {
        daemon_health::State::Unresponsive { since, .. }
        | daemon_health::State::Unreachable { since } => vec![
            daemon_health::State::Unresponsive {
                since,
                timeout: WIDEST_WAIT,
                disk: false,
            },
            daemon_health::State::Unresponsive {
                since,
                timeout: WIDEST_WAIT,
                disk: true,
            },
            daemon_health::State::Unreachable { since },
        ],
        // A stop ends, or gets stuck and says what to do about it.
        daemon_health::State::Responsive
        | daemon_health::State::Away { .. }
        | daemon_health::State::Incompatible { .. }
        | daemon_health::State::Stopping { .. } => Vec::new(),
    }
}

/// The banner: `detail`, in the room of the largest of it and `alike`, so
/// the window below doesn't move as the outage changes state, beside
/// `restart` when this window may restart its daemon. It still moves once
/// as it appears and leaves.
fn health_banner<'a>(
    detail: String,
    alike: Vec<String>,
    restart: Option<Element<'a, Message>>,
) -> Element<'a, Message> {
    let body =
        |text: String| -> Element<'a, Message> { design::body(text).width(Length::Fill).into() };
    let detail = crate::ui_controls::reserving(
        body(detail),
        alike.into_iter().map(body),
        iced::alignment::Vertical::Center,
    );
    let row = widget::row::with_children(vec![detail])
        .spacing(space::M)
        .align_y(Alignment::Center)
        .push_maybe(restart);
    widget::container(row)
        .padding(space::M)
        .width(Length::Fill)
        .class(cosmic::theme::Container::Dialog(false))
        .into()
}

/// What the banner says about `health`, as read at `now` in `zone`.
fn health_detail_in(
    health: &daemon_health::State,
    device: Option<&str>,
    now: std::time::SystemTime,
    zone: &jiff::tz::TimeZone,
) -> Option<String> {
    let moment = |since| local_moment(since, now, zone);
    Some(match (health, device) {
        // One that has just gone is as a rule back before anyone would have
        // read that it was.
        (daemon_health::State::Responsive | daemon_health::State::Away { .. }, _) => return None,
        // A device window is about the device: whether its daemon or the
        // link to it went, the reader waits for the device, and every pane
        // rejoins by itself once it answers.
        (daemon_health::State::Unresponsive { since, .. }, Some(device)) => format!(
            "{device} hasn't answered since {}. Reconnecting once it does.",
            moment(*since),
        ),
        (daemon_health::State::Unreachable { since }, Some(device)) => format!(
            "{device} has been unreachable since {}. Reconnecting…",
            moment(*since),
        ),
        // A restart may wait for the same disk, and ends the chats for it.
        (
            daemon_health::State::Unresponsive {
                since, disk: true, ..
            },
            None,
        ) => format!(
            "The background service has not answered since {}. It seems to be waiting for storage, so restarting it may not help yet.",
            moment(*since),
        ),
        (daemon_health::State::Unresponsive { since, timeout, .. }, None) => format!(
            "The background service has not answered since {}. A reply timed out after {}.",
            moment(*since),
            reply_wait(*timeout),
        ),
        (daemon_health::State::Incompatible { .. }, device) => {
            let what = match device {
                Some(device) => format!("the background service on {device}"),
                None => "the background service".into(),
            };
            format!(
                "This window and {what} are different versions of Cagents, so they can't connect. Close this window and open it again. The chats and terminals go on."
            )
        }
        (daemon_health::State::Stopping { since, blocked }, device) => {
            let what = match device {
                Some(device) => format!("The background service on {device}"),
                None => "The background service".into(),
            };
            let since = moment(*since);
            match (blocked, device) {
                (false, _) => format!(
                    "{what} has been stopping since {since}. It's waiting for its chats and terminals to close."
                ),
                (true, Some(_)) => format!(
                    "{what} has been stopping since {since}, but some of its chats or terminals may still be running. It keeps trying to close them."
                ),
                (true, None) => format!(
                    "{what} has been stopping since {since}, but some of its chats or terminals may still be running. It keeps trying to close them. Close any terminal still open here, or restart the background service."
                ),
            }
        }
        (daemon_health::State::Unreachable { since }, None) => format!(
            "The background service has been unreachable since {}. Reconnecting…",
            moment(*since),
        ),
    })
}

/// How long a timed-out reply was awaited. A wait bounded by a deadline ends
/// a hair short of it, so whole seconds say it as it was set.
fn reply_wait(timeout: std::time::Duration) -> String {
    let millis = timeout.as_millis();
    if millis < 1_000 {
        format!("{millis} ms")
    } else {
        format!("{} s", (millis + 500) / 1_000)
    }
}

/// When the daemon was last heard from, on the reader's clock as the
/// conversation's own times are: the time of day alone when it was today,
/// and the day as well when the outage has run past midnight.
pub(super) fn local_moment(
    at: std::time::SystemTime,
    now: std::time::SystemTime,
    zone: &jiff::tz::TimeZone,
) -> String {
    let zoned = |time| {
        jiff::Timestamp::try_from(time)
            .ok()
            .map(|time| time.to_zoned(zone.clone()))
    };
    let Some(at) = zoned(at) else {
        return "an unknown time".into();
    };
    if zoned(now).is_some_and(|now| now.date() == at.date()) {
        at.strftime("%H:%M").to_string()
    } else {
        at.strftime("%a %b %-d, %H:%M").to_string()
    }
}

fn health_action_id(state: &State) -> widget::Id {
    let role = if matches!(state.available_action(), Some(Action::CheckAgain { .. })) {
        "check-again"
    } else if matches!(state.target, Some(PreparedTarget::StartOnly)) || state.starting_only {
        "start"
    } else {
        "confirm"
    };
    widget::Id::new(format!("daemon-health.{}.{role}", state.generation))
}

fn health_marker(state: &State) -> widget::Id {
    // A newer keyboard choice or review phase withdraws earlier focus effects
    // even when it belongs to the same ownership verification generation.
    let start_only = matches!(state.target, Some(PreparedTarget::StartOnly)) || state.starting_only;
    widget::Id::new(format!(
        "daemon-health.{}.dialog.{}.{}.{}.{}.{}.{}.{}",
        state.generation,
        state.focus,
        state.preparing,
        state.restarting,
        state.target.is_some(),
        state.error.is_some(),
        state.health.unavailable(),
        start_only,
    ))
}

fn health_focus(state: &State, index: usize) -> Task<Message> {
    iced::runtime::task::effect(iced::runtime::Action::widget(HealthFocus {
        marker: health_marker(state),
        target: if index == 1 {
            health_action_id(state)
        } else {
            widget::Id::new("daemon-health.cancel")
        },
        mounted: false,
        present: false,
    }))
}

/// Check the mounted frame before chaining focus. A different dialog can open
/// after the application returned this task but before its operation runs.
struct HealthFocus {
    marker: widget::Id,
    target: widget::Id,
    mounted: bool,
    present: bool,
}

impl iced::advanced::widget::Operation for HealthFocus {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn iced::advanced::widget::Operation)) {
        visit(self);
    }
    fn container(&mut self, id: Option<&widget::Id>, _: iced::Rectangle) {
        self.mounted |= id == Some(&self.marker);
    }
    fn focusable(
        &mut self,
        id: Option<&widget::Id>,
        _: iced::Rectangle,
        _: &mut dyn iced::advanced::widget::operation::Focusable,
    ) {
        self.present |= id == Some(&self.target);
    }
    fn finish(&self) -> iced::advanced::widget::operation::Outcome<()> {
        use iced::advanced::widget::operation::{Outcome, focusable};
        if self.present && self.mounted {
            Outcome::Chain(Box::new(focusable::focus(self.target.clone())))
        } else {
            Outcome::None
        }
    }
}

/// Spawns a replacement `cagents ui` once this process exits, so reopening a
/// mismatched or wedged window leaves running chats and terminals untouched.
fn spawn_reopen_after_exit() -> Result<(), String> {
    let launcher = cagents::companion::Product::Cli
        .beside_current()
        .map_err(|error| error.to_string())?;
    if !launcher.is_file() {
        return Err(format!(
            "the cagents launcher was not found beside this executable at {}",
            launcher.display()
        ));
    }
    let mut command = cagents::descriptor_limit::companion("/bin/sh");
    command
        .arg("-c")
        .arg(
            "pid=\"$1\"; shift; i=0; while kill -0 \"$pid\" 2>/dev/null && [ \"$i\" -lt 300 ]; do sleep 0.1; i=$((i + 1)); done; exec \"$@\"",
        )
        .arg("--")
        .arg(std::process::id().to_string())
        .arg(&launcher);
    match crate::device::selected() {
        Some(device) => {
            let slot = crate::instance::window_slot();
            let origin = crate::device::placement::origin(&device.name, slot)
                .ok()
                .flatten();
            command.args(["--device", &device.name, "ui"]);
            if let Some(origin) = origin {
                command.args(["--window", &origin]);
            }
        }
        None => {
            command.args([
                "--device",
                "local",
                "ui",
                "--window",
                crate::instance::window_slot(),
            ]);
        }
    }
    for name in cagents::instance::UI_LAUNCH_ENVIRONMENT {
        command.env_remove(name);
    }
    command
        .env(cagents::instance::UI_LAUNCH_FROM_APP_ENV, "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command
        .spawn()
        .map(|_| ())
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A reply bounded by a deadline reads as the wait that was set, not as
    /// the nanoseconds left over.
    #[test]
    fn an_unanswered_reply_reads_as_whole_seconds() {
        let unresponsive = |timeout| daemon_health::State::Unresponsive {
            since: std::time::SystemTime::UNIX_EPOCH,
            timeout,
            disk: false,
        };
        let detail = health_details(&unresponsive(std::time::Duration::from_nanos(
            29_999_936_852,
        )))
        .unwrap()
        .0;
        assert!(
            detail.ends_with("A reply timed out after 30 s."),
            "{detail}"
        );
        let detail = health_details(&unresponsive(std::time::Duration::from_secs(20)))
            .unwrap()
            .0;
        assert!(
            detail.ends_with("A reply timed out after 20 s."),
            "{detail}"
        );
        let detail = health_details(&unresponsive(std::time::Duration::from_millis(250)))
            .unwrap()
            .0;
        assert!(
            detail.ends_with("A reply timed out after 250 ms."),
            "{detail}"
        );
        assert_eq!(health_details(&daemon_health::State::Responsive), None);
    }

    /// The banner names the daemon as the conversation's notices do and
    /// gives the reader's local time to the minute.
    #[test]
    fn an_outage_reads_in_local_time_without_milliseconds() {
        let zone = jiff::tz::TimeZone::fixed(jiff::tz::offset(-5));
        let at = |text: &str| std::time::SystemTime::from(text.parse::<jiff::Timestamp>().unwrap());
        let since = at("2026-11-17T18:15:32.665Z");
        let detail = health_detail_in(
            &daemon_health::State::Unresponsive {
                since,
                timeout: std::time::Duration::from_secs(30),
                disk: false,
            },
            None,
            at("2026-11-17T18:20:00Z"),
            &zone,
        )
        .unwrap();
        assert_eq!(
            detail,
            "The background service has not answered since 13:15. A reply timed out after 30 s."
        );
        let detail = health_detail_in(
            &daemon_health::State::Unresponsive {
                since,
                timeout: std::time::Duration::from_secs(30),
                disk: true,
            },
            None,
            at("2026-11-17T18:20:00Z"),
            &zone,
        )
        .unwrap();
        assert_eq!(
            detail,
            "The background service has not answered since 13:15. It seems to be waiting for storage, so restarting it may not help yet."
        );
        let detail = health_detail_in(
            &daemon_health::State::Unreachable { since },
            None,
            at("2026-11-18T09:00:00Z"),
            &zone,
        )
        .unwrap();
        assert_eq!(
            detail,
            "The background service has been unreachable since Tue Nov 17, 13:15. Reconnecting…"
        );
    }

    /// A service that is replaced is back within a moment, so the window says
    /// that it is gone only once nothing takes its place.
    #[test]
    fn a_service_that_has_just_gone_is_not_called_out_of_reach() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let since = std::time::SystemTime::UNIX_EPOCH;
        drop(app.update(Message::DaemonHealth(daemon_health::State::Away { since })));
        assert!(app.own_daemon_health_banner().is_none());
        drop(
            app.update(Message::DaemonHealth(daemon_health::State::Unreachable {
                since,
            })),
        );
        assert!(app.own_daemon_health_banner().is_some());
    }

    #[test]
    fn an_incompatible_service_offers_reopen_window_instead_of_restart() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        drop(
            app.update(Message::DaemonHealth(daemon_health::State::Incompatible {
                since: std::time::SystemTime::UNIX_EPOCH,
                actual: crate::terminal_ipc::PROTOCOL_VERSION + 1,
            })),
        );
        let mut banner = app.own_daemon_health_banner().expect("banner shown");
        let labels: Vec<String> = super::super::tests::accessible_nodes(
            &mut banner,
            &crate::ui_controls::accessibility_probe::headless_renderer(),
            iced::Size::new(1200.0, 200.0),
        )
        .into_iter()
        .filter(|node| node.node().role() == iced_accessibility::accesskit::Role::Button)
        .filter_map(|node| node.node().label().map(str::to_owned))
        .collect();
        assert!(labels.contains(&"Reopen window".to_owned()), "{labels:?}");
        assert!(
            !labels.contains(&"Restart background service".to_owned()),
            "{labels:?}"
        );
    }

    /// A stop reads as one, and one that is stuck says what to do next where
    /// this window can do it.
    #[test]
    fn a_stop_and_a_stuck_stop_read_differently() {
        let since = std::time::SystemTime::UNIX_EPOCH;
        let read = |blocked, device| {
            health_detail_in(
                &daemon_health::State::Stopping { since, blocked },
                device,
                since,
                &jiff::tz::TimeZone::UTC,
            )
            .unwrap()
        };
        assert_eq!(
            read(false, None),
            "The background service has been stopping since 00:00. It's waiting for its chats and terminals to close."
        );
        assert!(
            read(true, None).ends_with(
                "Close any terminal still open here, or restart the background service."
            )
        );
        assert_eq!(
            read(true, Some("Desk")),
            "The background service on Desk has been stopping since 00:00, but some of its chats or terminals may still be running. It keeps trying to close them."
        );
    }

    /// A device window names the device it waits for, once, for all its
    /// panes, rather than a daemon the reader never started there.
    #[test]
    fn a_device_window_names_the_device_it_cannot_reach() {
        let zone = jiff::tz::TimeZone::fixed(jiff::tz::offset(-5));
        let at = |text: &str| std::time::SystemTime::from(text.parse::<jiff::Timestamp>().unwrap());
        let since = at("2026-11-17T18:15:32Z");
        let now = at("2026-11-17T18:20:00Z");
        assert_eq!(
            health_detail_in(
                &daemon_health::State::Unreachable { since },
                Some("nvidia-desktop"),
                now,
                &zone,
            )
            .unwrap(),
            "nvidia-desktop has been unreachable since 13:15. Reconnecting…"
        );
        assert_eq!(
            health_detail_in(
                &daemon_health::State::Unresponsive {
                    since,
                    timeout: std::time::Duration::from_secs(30),
                    disk: false
                },
                Some("nvidia-desktop"),
                now,
                &zone,
            )
            .unwrap(),
            "nvidia-desktop hasn't answered since 13:15. Reconnecting once it does."
        );
        assert!(
            health_detail_in(
                &daemon_health::State::Incompatible { since, actual: 1 },
                Some("nvidia-desktop"),
                now,
                &zone,
            )
            .unwrap()
            .starts_with("This window and the background service on nvidia-desktop are different")
        );
    }

    /// As an outage moves between not answering and refusing connections,
    /// the banner's words change. It keeps one height through them, so the
    /// window below it doesn't move, in a device window as in one that may
    /// restart its daemon. A protocol mismatch reads alone.
    #[test]
    fn the_banner_keeps_its_height_as_an_outage_changes_state() {
        use cosmic::iced::Size;
        use cosmic::iced::advanced::{layout, widget::Tree};
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let zone = jiff::tz::TimeZone::fixed(jiff::tz::offset(-5));
        let at = |text: &str| std::time::SystemTime::from(text.parse::<jiff::Timestamp>().unwrap());
        let since = at("2026-11-17T18:15:32Z");
        let now = at("2026-11-17T18:20:00Z");
        let height = |mut element: Element<'_, Message>, width: f32| {
            let mut tree = Tree::new(&element);
            element
                .as_widget_mut()
                .layout(
                    &mut tree,
                    &renderer,
                    &layout::Limits::new(Size::ZERO, Size::new(width, 2000.0)),
                )
                .size()
                .height
        };
        let outage = [
            daemon_health::State::Unresponsive {
                since,
                timeout: std::time::Duration::from_secs(5),
                disk: true,
            },
            daemon_health::State::Unresponsive {
                since,
                timeout: std::time::Duration::from_secs(5),
                disk: false,
            },
            daemon_health::State::Unreachable { since },
            daemon_health::State::Unresponsive {
                since,
                timeout: std::time::Duration::from_millis(250),
                disk: false,
            },
            daemon_health::State::Unresponsive {
                since,
                timeout: std::time::Duration::from_secs(300),
                disk: false,
            },
        ];
        let restart =
            || Some(crate::ui_controls::button::secondary("Restart background service").into());
        for device in [None, Some("nvidia-desktop")] {
            let banner = |state: &daemon_health::State, width, alike: bool| {
                let detail = health_detail_in(state, device, now, &zone).unwrap();
                let alike = if alike {
                    outage_alike(state)
                        .iter()
                        .filter_map(|state| health_detail_in(state, device, now, &zone))
                        .collect()
                } else {
                    Vec::new()
                };
                height(
                    health_banner(detail, alike, device.is_none().then(restart).flatten()),
                    width,
                )
            };
            // A width at which their words wrap differently said alone, so
            // the room kept is what holds them level.
            let mut differed = false;
            for width in (240..=1200).step_by(10).map(|width| width as f32) {
                let kept: Vec<_> = outage
                    .iter()
                    .map(|state| banner(state, width, true))
                    .collect();
                assert!(
                    kept.iter().all(|height| *height == kept[0]),
                    "{device:?} at {width}: {kept:?}"
                );
                let alone: Vec<_> = outage
                    .iter()
                    .map(|state| banner(state, width, false))
                    .collect();
                differed |= alone.iter().any(|height| *height != alone[0]);
            }
            assert!(differed, "{device:?}: the states never wrap differently");
            // Where every state fits on one line, no room is held beyond it.
            assert_eq!(
                banner(&outage[0], 2000.0, true),
                banner(&outage[0], 2000.0, false)
            );
        }
        let incompatible = daemon_health::State::Incompatible {
            since,
            actual: crate::terminal_ipc::PROTOCOL_VERSION + 1,
        };
        assert!(outage_alike(&incompatible).is_empty());
        assert!(outage_alike(&daemon_health::State::Responsive).is_empty());
    }

    fn key(key: keyboard::key::Named) -> keyboard::Event {
        crate::app::tests::KeyPress::named(key)
            .code(keyboard::key::Code::Tab)
            .event()
    }
    #[test]
    fn protocol_mismatch_offers_reviewed_restart_without_stopping_anything() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        drop(
            app.update(Message::DaemonHealth(daemon_health::State::Incompatible {
                since: std::time::SystemTime::UNIX_EPOCH,
                actual: crate::terminal_ipc::PROTOCOL_VERSION + 1,
            })),
        );
        assert!(app.daemon_health_ui.health.unavailable());
        drop(app.update_daemon_health_ui(Action::Open));
        assert!(app.daemon_health_ui.confirmation);
        assert!(!app.daemon_health_ui.restarting);
        drop(app.update_daemon_health_ui(Action::Confirm {
            generation: app.daemon_health_ui.generation,
        }));
        assert!(
            !app.daemon_health_ui.restarting,
            "unverified ownership cannot stop a process"
        );
        let generation = app.daemon_health_ui.generation;
        drop(app.update_daemon_health_ui(Action::Prepared {
            generation,
            target: Err("ownership changed".into()),
        }));
        assert!(app.daemon_health_ui.error.is_some());
        drop(app.update(Message::DaemonHealth(daemon_health::State::Responsive)));
        assert!(!app.daemon_health_ui.confirmation);
    }

    /// The explanation and a long error scroll; Cancel and the restart stay
    /// in reach at the scaled minimum window.
    #[test]
    fn daemon_restart_actions_stay_in_reach_beside_a_long_error() {
        use super::super::dialog_ui::tests::{assert_actions_stay_in_reach, long_message};
        let mut app = super::super::tests::context_inspector_test_app(false);
        drop(
            app.update(Message::DaemonHealth(daemon_health::State::Unreachable {
                since: std::time::SystemTime::UNIX_EPOCH,
            })),
        );
        drop(app.update_daemon_health_ui(Action::Open));
        app.daemon_health_ui.error = Some(long_message());
        let confirm = health_action_id(&app.daemon_health_ui);
        assert_actions_stay_in_reach(
            || app.daemon_health_dialog().unwrap(),
            &[widget::Id::new("daemon-health.cancel"), confirm],
        );
    }

    #[test]
    fn daemon_health_confirmation_skips_disabled_confirm_and_fences_late_preparation() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.core.set_keyboard_nav(true);
        app.daemon_health_ui.health = daemon_health::State::Unresponsive {
            since: std::time::SystemTime::UNIX_EPOCH,
            timeout: Duration::from_secs(5),
            disk: false,
        };
        drop(app.update_daemon_health_ui(Action::Open));
        let generation = app.daemon_health_ui.generation;
        assert!(app.daemon_health_ui.confirmation);
        assert!(!app.core.keyboard_nav());
        drop(app.update_daemon_health_ui(Action::Confirm {
            generation: app.daemon_health_ui.generation,
        }));
        assert!(
            !app.daemon_health_ui.restarting,
            "unprepared confirmation cannot send a signal"
        );
        for _ in 0..5 {
            drop(app.daemon_health_key_event(&key(keyboard::key::Named::Tab), false));
            assert_eq!(app.daemon_health_ui.focus, 0);
        }
        drop(app.update_daemon_health_ui(Action::Prepared {
            generation,
            target: Err("no owner".into()),
        }));
        drop(app.daemon_health_key_event(&key(keyboard::key::Named::Enter), false));
        assert!(!app.daemon_health_ui.confirmation);
        assert!(app.core.keyboard_nav());
        drop(app.update_daemon_health_ui(Action::Open));
        assert!(app.daemon_health_ui.preparing);
        drop(app.update_daemon_health_ui(Action::Prepared {
            generation,
            target: Err("old failure".into()),
        }));
        assert!(app.daemon_health_ui.preparing);
        assert!(app.daemon_health_ui.error.is_none());
        drop(app.update(Message::DaemonHealth(daemon_health::State::Responsive)));
        assert!(
            !app.daemon_health_ui.confirmation,
            "a reply cancels an unsubmitted restart confirmation"
        );
        assert!(app.core.keyboard_nav());
    }
    #[test]
    fn daemon_health_dialog_returns_focus_on_cancel_reconnection_and_restart() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        drop(app.update(Message::Sidebar(SidebarAction::OpenSettings)));
        app.workspace.resize_viewport(1200.0);
        for finish in 0..4 {
            app.daemon_health_ui.health = daemon_health::State::Unreachable {
                since: std::time::SystemTime::UNIX_EPOCH,
            };
            drop(app.update_daemon_health_ui(Action::Open));
            assert!(app.daemon_health_ui.confirmation);
            let task = match finish {
                0 => app.update_daemon_health_ui(Action::Cancel),
                1 => app.update(Message::DaemonHealth(daemon_health::State::Responsive)),
                2 => {
                    app.daemon_health_ui.restarting = true;
                    app.update_daemon_health_ui(Action::Finished(Ok(())))
                }
                _ => {
                    app.daemon_health_ui.restarting = true;
                    app.daemon_health_ui.focus = 1;
                    app.update_daemon_health_ui(Action::Finished(Err(
                        "fixture restart refused".into()
                    )))
                }
            };
            if finish == 3 {
                assert!(app.daemon_health_ui.confirmation);
                assert_eq!(app.daemon_health_ui.focus, 0);
                assert_eq!(
                    super::super::tests::focused_element(app.daemon_health_dialog().unwrap(), task),
                    Some(widget::Id::new("daemon-health.cancel"))
                );
                drop(app.update_daemon_health_ui(Action::Cancel));
            } else {
                assert!(!app.daemon_health_ui.confirmation);
                assert_eq!(
                    super::super::tests::focused(&app, task),
                    Some(crate::settings_widgets::search_id())
                );
            }
            assert!(
                iced::runtime::task::into_stream(app.update_daemon_health_ui(Action::Cancel))
                    .is_none(),
                "a stale cancel cannot steal a subsequent control's focus"
            );
        }
    }

    #[test]
    fn failed_daemon_verification_can_check_again_with_fresh_generation() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.core.set_keyboard_nav(true);
        app.daemon_health_ui.health = daemon_health::State::Unreachable {
            since: std::time::SystemTime::UNIX_EPOCH,
        };
        drop(app.update_daemon_health_ui(Action::Open));
        let original = app.daemon_health_ui.generation;
        let task = app.update_daemon_health_ui(Action::Prepared {
            generation: original,
            target: Err("ownership changed".into()),
        });
        assert_eq!(
            super::super::tests::focused_element(app.daemon_health_dialog().unwrap(), task),
            Some(widget::Id::new("daemon-health.cancel")),
        );
        assert!(matches!(
            app.daemon_health_ui.available_action(),
            Some(Action::CheckAgain { .. })
        ));
        let message = dialog_ui::tests::enter_control(
            app.daemon_health_dialog().unwrap(),
            health_action_id(&app.daemon_health_ui),
        );
        assert!(matches!(
            message,
            Message::DaemonHealthUi(Action::CheckAgain { .. })
        ));
        drop(app.update(message));
        let retry = app.daemon_health_ui.generation;
        assert_ne!(retry, original);
        assert!(app.daemon_health_ui.preparing);
        assert!(!app.daemon_health_ui.restarting);
        assert!(app.daemon_health_ui.target.is_none());
        assert!(app.daemon_health_ui.error.is_none());
        assert!(app.daemon_health_ui.available_action().is_none());
        assert_eq!(app.daemon_health_ui.focus, 0);
        assert_eq!(app.daemon_health_ui.restore_keyboard_nav, Some(true));
        drop(app.update_daemon_health_ui(Action::CheckAgain {
            generation: app.daemon_health_ui.generation,
        }));
        assert_eq!(
            app.daemon_health_ui.generation, retry,
            "one verification at a time"
        );
        drop(app.update_daemon_health_ui(Action::Confirm {
            generation: app.daemon_health_ui.generation,
        }));
        assert!(
            !app.daemon_health_ui.restarting,
            "checking cannot authorize a restart"
        );
        drop(app.update_daemon_health_ui(Action::Prepared {
            generation: original,
            target: Err("obsolete failure".into()),
        }));
        assert!(app.daemon_health_ui.preparing);
        assert!(app.daemon_health_ui.error.is_none());
        drop(app.update_daemon_health_ui(Action::Prepared {
            generation: retry,
            target: Err("current failure".into()),
        }));
        drop(app.update_daemon_health_ui(Action::Prepared {
            generation: retry,
            target: Err("duplicate failure".into()),
        }));
        assert_eq!(
            app.daemon_health_ui.error.as_deref(),
            Some("Couldn't check the background service, so nothing was stopped.\ncurrent failure")
        );
        drop(app.update(Message::KeyEvent {
            event: key(keyboard::key::Named::Escape),
            captured: false,
        }));
        assert!(!app.daemon_health_ui.confirmation);
        assert!(app.core.keyboard_nav());
    }

    #[test]
    fn failed_daemon_restart_exposes_keyboard_check_again_without_replaying_restart() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.daemon_health_ui.health = daemon_health::State::Unresponsive {
            since: std::time::SystemTime::UNIX_EPOCH,
            timeout: Duration::from_secs(5),
            disk: false,
        };
        drop(app.update_daemon_health_ui(Action::Open));
        app.daemon_health_ui.preparing = false;
        app.daemon_health_ui.restarting = true;
        drop(app.update_daemon_health_ui(Action::Finished(Err("restart refused".into()))));
        assert!(matches!(
            app.daemon_health_ui.available_action(),
            Some(Action::CheckAgain { .. })
        ));
        let generation = app.daemon_health_ui.generation;
        drop(app.daemon_health_key_event(&key(keyboard::key::Named::Tab), false));
        assert_eq!(app.daemon_health_ui.focus, 1);
        drop(app.daemon_health_key_event(&key(keyboard::key::Named::Enter), false));
        assert_ne!(app.daemon_health_ui.generation, generation);
        assert!(app.daemon_health_ui.preparing);
        assert!(!app.daemon_health_ui.restarting);
        assert!(app.daemon_health_ui.target.is_none());
        assert_eq!(app.daemon_health_ui.focus, 0);
        // Held on Check again, the Enter does not answer the check it
        // started. `key` presses every key on the Tab code; so does this.
        let held = crate::app::tests::KeyPress::named(keyboard::key::Named::Enter)
            .code(keyboard::key::Code::Tab)
            .repeat(true)
            .event();
        drop(app.daemon_health_key_event(&held, false));
        assert!(app.daemon_health_ui.confirmation);
        drop(app.daemon_health_key_event(&key(keyboard::key::Named::Enter), false));
        assert!(
            !app.daemon_health_ui.confirmation,
            "default Enter stays on Cancel"
        );
    }

    #[test]
    fn covered_daemon_results_and_cancellation_leave_device_focus_untouched() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.daemon_health_ui.health = daemon_health::State::Unreachable {
            since: std::time::SystemTime::UNIX_EPOCH,
        };
        for completion in 0..4 {
            drop(app.update_daemon_health_ui(Action::Open));
            app.device_ui.open = true;
            let task = match completion {
                0 => app.update_daemon_health_ui(Action::Prepared {
                    generation: app.daemon_health_ui.generation,
                    target: Err("verification refused".into()),
                }),
                1 | 2 => {
                    app.daemon_health_ui.preparing = false;
                    app.daemon_health_ui.restarting = true;
                    app.update_daemon_health_ui(Action::Finished(if completion == 1 {
                        Err("restart refused".into())
                    } else {
                        Ok(())
                    }))
                }
                _ => app.update_daemon_health_ui(Action::Cancel),
            };
            assert!(
                iced::runtime::task::into_stream(task).is_none(),
                "covered recovery must not emit any focus operation"
            );
            assert!(app.device_ui.open);
            app.device_ui.open = false;
            drop(app.update_daemon_health_ui(Action::Cancel));
        }
    }

    #[test]
    fn exposing_daemon_dialog_resets_logical_and_native_focus_to_cancel() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.daemon_health_ui.confirmation = true;
        app.daemon_health_ui.focus = 1;
        app.device_ui.open = true;
        assert!(iced::runtime::task::into_stream(app.focus_daemon_health_after_cover()).is_none());
        assert_eq!(app.daemon_health_ui.focus, 0);
        app.daemon_health_ui.focus = 1;
        app.device_ui.open = false;
        let task = app.focus_daemon_health_after_cover();
        assert_eq!(app.daemon_health_ui.focus, 0);
        assert_eq!(
            super::super::tests::focused_element(app.daemon_health_dialog().unwrap(), task),
            Some(widget::Id::new("daemon-health.cancel"))
        );
        drop(app.daemon_health_key_event(&key(keyboard::key::Named::Enter), false));
        assert!(!app.daemon_health_ui.confirmation);
    }

    #[test]
    fn actual_device_close_and_escape_restore_cancel_across_fresh_daemon_verification() {
        for drawn in [false, true] {
            let mut app = super::super::tests::context_inspector_test_app(false);
            app.daemon_health_ui.health = daemon_health::State::Unreachable {
                since: std::time::SystemTime::UNIX_EPOCH,
            };
            drop(app.update_daemon_health_ui(Action::Open));
            let original = app.daemon_health_ui.generation;
            drop(app.update_daemon_health_ui(Action::Prepared {
                generation: original,
                target: Err("ownership changed".into()),
            }));
            app.device_ui.open = true;
            let closed = app.update(Message::Device(device_ui::Action::Close));
            assert!(!app.device_ui.open);
            assert_eq!(
                super::super::tests::focused_element(
                    cosmic::Application::dialog(&app).unwrap(),
                    closed,
                ),
                Some(widget::Id::new("daemon-health.cancel")),
                "the actual Device close reducer must focus the exposed recovery",
            );
            let check = dialog_ui::tests::enter_control(
                cosmic::Application::dialog(&app).unwrap(),
                health_action_id(&app.daemon_health_ui),
            );
            drop(app.update(check));
            let current = app.daemon_health_ui.generation;
            assert_ne!(current, original);
            let target = Arc::new(crate::daemon::RestartTarget::inert_for_ui_test());
            drop(app.update_daemon_health_ui(Action::Prepared {
                generation: original,
                target: Err("obsolete ownership read".into()),
            }));
            assert!(app.daemon_health_ui.preparing);
            drop(app.update_daemon_health_ui(Action::Prepared {
                generation: current,
                target: Ok(PreparedTarget::Restart(target.clone())),
            }));
            assert!(!app.daemon_health_ui.restarting);
            drop(app.update(Message::KeyEvent {
                event: key(keyboard::key::Named::Tab),
                captured: false,
            }));
            assert_eq!(app.daemon_health_ui.focus, 1);
            app.device_ui.open = true;
            let escape = key(keyboard::key::Named::Escape);
            let escaped = if drawn {
                let field = app.device_dialog_focus();
                dialog_ui::tests::press(&mut app, field, escape)
            } else {
                app.update(Message::KeyEvent {
                    event: escape,
                    captured: false,
                })
            };
            assert!(
                !app.device_ui.open,
                "Escape closes the mounted Device cover"
            );
            assert!(app.daemon_health_ui.confirmation);
            assert!(!app.daemon_health_ui.restarting);
            assert!(matches!(
                app.daemon_health_ui.target.as_ref(),
                Some(PreparedTarget::Restart(prepared)) if Arc::ptr_eq(prepared, &target)
            ));
            assert_eq!(app.daemon_health_ui.focus, 0);
            assert_eq!(
                super::super::tests::focused_element(
                    cosmic::Application::dialog(&app).unwrap(),
                    escaped,
                ),
                Some(widget::Id::new("daemon-health.cancel")),
            );
            let selected = app.update(Message::KeyEvent {
                event: key(keyboard::key::Named::Tab),
                captured: false,
            });
            let stale_close = app.update(Message::Device(device_ui::Action::Close));
            assert_eq!(
                app.daemon_health_ui.focus, 1,
                "stale close preserves a new choice"
            );
            assert_eq!(
                super::super::tests::focused_element(
                    cosmic::Application::dialog(&app).unwrap(),
                    selected.chain(stale_close),
                ),
                Some(health_action_id(&app.daemon_health_ui)),
            );
            let confirm = dialog_ui::tests::enter_control(
                cosmic::Application::dialog(&app).unwrap(),
                health_action_id(&app.daemon_health_ui),
            );
            assert!(
                matches!(confirm, Message::DaemonHealthUi(Action::Confirm { generation }) if generation == current)
            );
            // The inert target grants no process authority. Do not poll the
            // task: only the separate mounted confirmation is exercised here.
            drop(app.update(confirm));
            assert!(app.daemon_health_ui.restarting);
            assert!(app.daemon_health_ui.target.is_none());
        }
    }

    #[test]
    fn delayed_daemon_focus_tasks_leave_newly_mounted_keyboard_owner_focused() {
        for restore in [false, true] {
            let mut app = super::super::tests::context_inspector_test_app(false);
            drop(app.update(Message::Sidebar(SidebarAction::OpenSettings)));
            app.daemon_health_ui.confirmation = true;
            let delayed = if restore {
                app.update_daemon_health_ui(Action::Cancel)
            } else {
                health_focus(&app.daemon_health_ui, 0)
            };
            let owner = widget::Id::new("fixture.new-dialog.input");
            // The newer dialog is the mounted frame when the older operation
            // executes. Keep the underlying Settings target mounted too for
            // the restoration case; target presence alone is insufficient.
            let element = widget::column::with_children(vec![
                crate::ui_controls::field::text("New dialog", "")
                    .id(owner.clone())
                    .on_input(|_| Message::SettingsSearchChanged(String::new()))
                    .into(),
                crate::ui_controls::field::text("Underlying settings", "")
                    .id(crate::settings_widgets::search_id())
                    .on_input(|_| Message::SettingsSearchChanged(String::new()))
                    .into(),
            ])
            .into();
            let task = iced::widget::operation::focus(owner.clone())
                .map(cosmic::Action::App)
                .chain(delayed);
            assert_eq!(
                super::super::tests::focused_element(element, task),
                Some(owner)
            );
        }
    }

    #[test]
    fn delayed_daemon_preparation_focus_cannot_override_a_newer_tab_choice() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.daemon_health_ui.health = daemon_health::State::Unreachable {
            since: std::time::SystemTime::UNIX_EPOCH,
        };
        drop(app.update_daemon_health_ui(Action::Open));
        let older = app.update_daemon_health_ui(Action::Prepared {
            generation: app.daemon_health_ui.generation,
            target: Err("verification refused".into()),
        });
        assert_eq!(app.daemon_health_ui.focus, 0);
        let newer = app
            .daemon_health_key_event(&key(keyboard::key::Named::Tab), false)
            .expect("the visible daemon dialog owns Tab");
        assert_eq!(app.daemon_health_ui.focus, 1);
        let current_action = health_action_id(&app.daemon_health_ui);
        assert_eq!(
            super::super::tests::focused_element(
                app.daemon_health_dialog().unwrap(),
                newer.chain(older),
            ),
            Some(current_action),
            "the current Tab effect must focus Check again; older Cancel must have no effect",
        );
    }

    #[test]
    fn successful_daemon_recheck_requires_a_new_separate_confirmation() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.daemon_health_ui.health = daemon_health::State::Unreachable {
            since: std::time::SystemTime::UNIX_EPOCH,
        };
        drop(app.update_daemon_health_ui(Action::Open));
        let original = app.daemon_health_ui.generation;
        drop(app.update_daemon_health_ui(Action::Prepared {
            generation: original,
            target: Err("ownership changed".into()),
        }));
        let check_id = health_action_id(&app.daemon_health_ui);
        drop(app.update_daemon_health_ui(Action::CheckAgain {
            generation: original,
        }));
        let current = app.daemon_health_ui.generation;
        let target = Arc::new(crate::daemon::RestartTarget::inert_for_ui_test());
        drop(app.update_daemon_health_ui(Action::Prepared {
            generation: current,
            target: Ok(PreparedTarget::Restart(target.clone())),
        }));
        assert!(!app.daemon_health_ui.restarting);
        assert!(matches!(
            app.daemon_health_ui.target.as_ref(),
            Some(PreparedTarget::Restart(prepared)) if Arc::ptr_eq(prepared, &target)
        ));
        assert!(matches!(app.daemon_health_ui.available_action(),
            Some(Action::Confirm { generation }) if generation == current));
        assert_ne!(check_id, health_action_id(&app.daemon_health_ui));
        for stale in [
            Action::CheckAgain {
                generation: original,
            },
            Action::Confirm {
                generation: original,
            },
        ] {
            drop(app.update_daemon_health_ui(stale));
            assert!(!app.daemon_health_ui.restarting);
            assert!(matches!(
                app.daemon_health_ui.target.as_ref(),
                Some(PreparedTarget::Restart(prepared)) if Arc::ptr_eq(prepared, &target)
            ));
        }
        let message = dialog_ui::tests::enter_control(
            app.daemon_health_dialog().unwrap(),
            health_action_id(&app.daemon_health_ui),
        );
        assert!(
            matches!(message, Message::DaemonHealthUi(Action::Confirm { generation }) if generation == current)
        );
        // This task is deliberately dropped: state transition is under test,
        // and the fixture cannot signal any process.
        drop(app.update(message));
        assert!(app.daemon_health_ui.restarting);
        assert!(app.daemon_health_ui.target.is_none());
    }

    fn pointer_frame(
        element: &mut Element<'_, Message>,
        tree: &mut iced::advanced::widget::Tree,
        renderer: &cosmic::Renderer,
        id: &widget::Id,
    ) -> (iced::advanced::layout::Node, iced::Point) {
        use iced::advanced::{
            Layout, layout,
            widget::{Operation, operation::Focusable},
        };
        struct Bounds(widget::Id, Option<iced::Rectangle>);
        impl Operation for Bounds {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn focusable(
                &mut self,
                id: Option<&widget::Id>,
                bounds: iced::Rectangle,
                _: &mut dyn Focusable,
            ) {
                if id == Some(&self.0) {
                    self.1 = Some(bounds);
                }
            }
        }
        let node = element.as_widget_mut().layout(
            tree,
            renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(1000.0, 900.0)),
        );
        let mut bounds = Bounds(id.clone(), None);
        element
            .as_widget_mut()
            .operate(tree, Layout::new(&node), renderer, &mut bounds);
        (node, bounds.1.expect("review action is mounted").center())
    }

    fn pointer_event(
        element: &mut Element<'_, Message>,
        tree: &mut iced::advanced::widget::Tree,
        renderer: &cosmic::Renderer,
        node: &iced::advanced::layout::Node,
        point: iced::Point,
        event: iced::mouse::Event,
    ) -> Vec<Message> {
        let mut messages = Vec::new();
        element.as_widget_mut().update(
            tree,
            &iced::Event::Mouse(event),
            iced::advanced::Layout::new(node),
            iced::mouse::Cursor::Available(point),
            renderer,
            &mut iced::advanced::clipboard::Null,
            &mut iced::advanced::Shell::new(&mut messages),
            &iced::Rectangle::with_size(iced::Size::new(1000.0, 900.0)),
        );
        messages
    }

    #[test]
    fn held_daemon_review_press_cannot_restart_a_freshly_verified_target() {
        use iced::{
            advanced::widget::{Tree, tree},
            mouse,
        };
        for original_confirm in [false, true] {
            let mut app = super::super::tests::context_inspector_test_app(false);
            app.daemon_health_ui.health = daemon_health::State::Unreachable {
                since: std::time::SystemTime::UNIX_EPOCH,
            };
            drop(app.update_daemon_health_ui(Action::Open));
            let original = app.daemon_health_ui.generation;
            drop(app.update_daemon_health_ui(Action::Prepared {
                generation: original,
                target: if original_confirm {
                    Ok(PreparedTarget::Restart(Arc::new(
                        crate::daemon::RestartTarget::inert_for_ui_test(),
                    )))
                } else {
                    Err("verification refused".into())
                },
            }));
            let renderer = super::super::tests::headless_renderer();
            let mut element = app.daemon_health_dialog().unwrap();
            let mut tree_state = Tree::new(element.as_widget());
            let (node, point) = pointer_frame(
                &mut element,
                &mut tree_state,
                &renderer,
                &health_action_id(&app.daemon_health_ui),
            );
            assert!(
                pointer_event(
                    &mut element,
                    &mut tree_state,
                    &renderer,
                    &node,
                    point,
                    mouse::Event::ButtonPressed(mouse::Button::Left)
                )
                .is_empty()
            );
            drop(element);
            if original_confirm {
                app.daemon_health_ui.target = None;
                app.daemon_health_ui.restarting = true;
                drop(app.update_daemon_health_ui(Action::Finished(Err("restart refused".into()))));
            }
            drop(app.update_daemon_health_ui(Action::CheckAgain {
                generation: original,
            }));
            let current = app.daemon_health_ui.generation;
            drop(app.update_daemon_health_ui(Action::Prepared {
                generation: current,
                target: Ok(PreparedTarget::Restart(Arc::new(
                    crate::daemon::RestartTarget::inert_for_ui_test(),
                ))),
            }));
            let mut element = app.daemon_health_dialog().unwrap();
            // Model iced's actual named-state lift/restore around keyed diff.
            // There is deliberately no intervening empty widget frame.
            tree::NAMED.with(|named| *named.borrow_mut() = tree_state.take_all_named());
            tree_state.diff(element.as_widget_mut());
            iced::runtime::user_interface::restore_cached_named_states(&mut tree_state);
            tree::NAMED.with(|named| named.borrow_mut().clear());
            let (node, point) = pointer_frame(
                &mut element,
                &mut tree_state,
                &renderer,
                &health_action_id(&app.daemon_health_ui),
            );
            assert!(
                pointer_event(
                    &mut element,
                    &mut tree_state,
                    &renderer,
                    &node,
                    point,
                    mouse::Event::ButtonReleased(mouse::Button::Left)
                )
                .is_empty(),
                "a held gesture cannot inherit a fresh restart target"
            );
            assert!(
                pointer_event(
                    &mut element,
                    &mut tree_state,
                    &renderer,
                    &node,
                    point,
                    mouse::Event::ButtonPressed(mouse::Button::Left)
                )
                .is_empty()
            );
            let messages = pointer_event(
                &mut element,
                &mut tree_state,
                &renderer,
                &node,
                point,
                mouse::Event::ButtonReleased(mouse::Button::Left),
            );
            assert!(matches!(messages.as_slice(),
                [Message::DaemonHealthUi(Action::Confirm { generation })] if *generation == current));
        }
    }

    fn dialog_texts(app: &Cagents) -> Vec<String> {
        texts(app.daemon_health_dialog().expect("dialog is open"))
    }

    fn texts(mut element: Element<'_, Message>) -> Vec<String> {
        use cosmic::iced::advanced::{
            Layout, layout,
            widget::{Operation, Tree},
        };
        struct Texts(Vec<String>);
        impl Operation for Texts {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn text(&mut self, _: Option<&widget::Id>, _: iced::Rectangle, text: &str) {
                self.0.push(text.to_owned());
            }
        }
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(1200.0, 900.0)),
        );
        let mut texts = Texts(Vec::new());
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut texts);
        texts.0
    }

    /// A device window restarts the device's daemon, after it says what stops
    /// there, and never this computer's.
    #[test]
    fn a_device_window_reviews_a_restart_of_its_devices_daemon() {
        const CHILD: &str = "CAGENTS_TEST_DEVICE_DAEMON_RESTART";
        const TEST: &str =
            "app::daemon_health_ui::tests::a_device_window_reviews_a_restart_of_its_devices_daemon";
        if std::env::var_os(CHILD).is_none() {
            let root = tempfile::tempdir().unwrap();
            let runtime = root.path().join("runtime");
            std::fs::create_dir(&runtime).unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env(CHILD, "1")
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env("XDG_DATA_HOME", root.path().join("data"))
                .env("XDG_RUNTIME_DIR", &runtime)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }
        crate::device::save(crate::device::Device {
            name: "build-host".into(),
            host: "fixture-device".into(),
            executable: "cagents".into(),
        })
        .unwrap();
        crate::device::select(Some("build-host")).unwrap();
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.daemon_health_ui.health = daemon_health::State::Unresponsive {
            since: std::time::SystemTime::now(),
            timeout: Duration::from_secs(5),
            disk: false,
        };
        let banner = texts(app.daemon_health_banner());
        assert!(
            banner
                .iter()
                .any(|text| text == "Restart background service"),
            "{banner:?}"
        );
        drop(app.update_daemon_health_ui(Action::Open));
        assert!(app.daemon_health_ui.preparing);
        let generation = app.daemon_health_ui.generation;
        let review = Review {
            daemon: Some("incarnation".into()),
            sessions: Some(3),
            background_subagents: Some(0),
        };
        drop(app.update_daemon_health_ui(Action::Prepared {
            generation,
            target: Ok(PreparedTarget::DeviceRestart {
                daemon: "incarnation".into(),
                review: review.clone(),
            }),
        }));
        let stops = device_stops("build-host", &review);
        let dialog = dialog_texts(&app);
        for expected in [
            "Restart the background service on build-host?",
            stops.as_str(),
            GOES_ON,
        ] {
            assert!(
                dialog.iter().any(|text| text == expected),
                "{expected}: {dialog:?}"
            );
        }
        drop(app.update_daemon_health_ui(Action::Confirm { generation }));
        assert!(app.daemon_health_ui.restarting);
        assert!(
            dialog_texts(&app).contains(&stops),
            "a running restart keeps saying what it stops"
        );
        drop(app.update_daemon_health_ui(Action::Finished(Err("It changed.".into()))));
        assert!(matches!(
            app.daemon_health_ui.available_action(),
            Some(Action::CheckAgain { .. })
        ));
    }

    #[test]
    fn a_device_restart_says_how_much_it_stops_or_that_it_cannot_tell() {
        let mut review = Review {
            daemon: Some("incarnation".into()),
            ..Review::default()
        };
        assert_eq!(
            device_stops("build-host", &review),
            "build-host couldn't say what is running there. Every chat and terminal on it will close, including those opened from other windows."
        );
        review.sessions = Some(3);
        review.background_subagents = Some(1);
        assert_eq!(
            device_stops("build-host", &review),
            "3 chats and terminals and 1 background subagent running on build-host will close, including those opened from other windows."
        );
        review.sessions = Some(1);
        review.background_subagents = Some(0);
        assert_eq!(
            device_stops("build-host", &review),
            "1 chat or terminal running on build-host will close."
        );
        review.sessions = Some(0);
        assert_eq!(
            device_stops("build-host", &review),
            "No chat or terminal is running on build-host."
        );
    }

    #[test]
    fn stopped_daemon_offers_start_daemon_instead_of_check_again() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.daemon_health_ui.health = daemon_health::State::Unreachable {
            since: std::time::SystemTime::UNIX_EPOCH,
        };
        drop(app.update_daemon_health_ui(Action::Open));
        let generation = app.daemon_health_ui.generation;
        drop(app.update_daemon_health_ui(Action::Prepared {
            generation,
            target: Ok(PreparedTarget::StartOnly),
        }));
        assert!(!app.daemon_health_ui.preparing);
        assert!(app.daemon_health_ui.error.is_none());
        assert!(matches!(
            app.daemon_health_ui.available_action(),
            Some(Action::Confirm { generation: g }) if g == generation
        ));
        assert_eq!(
            health_action_id(&app.daemon_health_ui),
            widget::Id::new(format!("daemon-health.{generation}.start"))
        );
        let controls = dialog_texts(&app);
        assert!(
            controls
                .iter()
                .any(|text| text == "Start background service"),
            "stopped background service should offer Start background service: {controls:?}"
        );
        assert!(
            controls
                .iter()
                .any(|text| text.contains("Start the background service?")),
            "stopped daemon should frame the dialog as Start: {controls:?}"
        );
        assert!(
            !controls.iter().any(|text| text == "Check again"),
            "stopped daemon must not get stuck on Check again: {controls:?}"
        );
        drop(app.update_daemon_health_ui(Action::Confirm { generation }));
        assert!(app.daemon_health_ui.restarting);
        assert!(app.daemon_health_ui.starting_only);
        // If starting fails, the dialog keeps Start context and offers Check again
        // rather than flipping to destructive Restart copy.
        drop(app.update_daemon_health_ui(Action::Finished(Err("spawn failed".into()))));
        assert!(!app.daemon_health_ui.restarting);
        assert!(app.daemon_health_ui.confirmation);
        assert!(app.daemon_health_ui.starting_only);
        assert_eq!(
            health_action_id(&app.daemon_health_ui),
            widget::Id::new(format!("daemon-health.{generation}.check-again"))
        );
        let controls = dialog_texts(&app);
        assert!(
            controls.iter().any(|text| text == "Check again"),
            "failed start should offer Check again: {controls:?}"
        );
        assert!(
            controls
                .iter()
                .any(|text| text.contains("Start the background service?")),
            "failed start must keep Start framing rather than destructive Restart copy: {controls:?}"
        );

        // Re-preparing and succeeding closes the dialog cleanly.
        drop(app.update_daemon_health_ui(Action::CheckAgain { generation }));
        let generation = app.daemon_health_ui.generation;
        drop(app.update_daemon_health_ui(Action::Prepared {
            generation,
            target: Ok(PreparedTarget::StartOnly),
        }));
        drop(app.update_daemon_health_ui(Action::Confirm { generation }));
        drop(app.update_daemon_health_ui(Action::Finished(Ok(()))));
        assert!(!app.daemon_health_ui.restarting);
        assert!(!app.daemon_health_ui.starting_only);
        assert!(!app.daemon_health_ui.confirmation);
    }
}
