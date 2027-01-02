//! The screen a device window shows when it cannot reopen on its device, as
//! after a restart or an update of this computer. No window of this computer
//! is open to explain it, so this one does, as a switch's own window would:
//! it says why, offers **Update NAME** or **Install on NAME** when the
//! device's cagents is the cause, and tries again, by itself once a device
//! that was asleep or off the network can be reached. It never opens a window
//! on this computer unless asked to.

use super::device_ui::{OpenFailure, cli_json, diagnose};
use super::device_update_ui::{
    Cancel, CancelStage, Event, Failure, Need, RunStatus, Success, error_message, run_update, strip,
};
use super::*;
use crate::device::Reachability;
use cosmic::app::cosmic::Cosmic;
use cosmic::iced::futures::StreamExt;

/// How long the screen waits between looking for a device that couldn't be
/// reached, and for the window having opened some other way.
const LOOK_AGAIN: std::time::Duration = std::time::Duration::from_secs(30);

/// How often the screen tries again by itself while a device it found awake
/// can't take the window yet.
const WAKING_TRIES: u8 = 3;

/// The window's size as it opens, and the least it can be given.
const SIZE: iced::Size = iced::Size::new(640.0, 340.0);
const SMALLEST: iced::Size = iced::Size::new(480.0, 300.0);

/// What a look found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Look {
    /// Its window is open, or opening.
    Open,
    /// The device can be reached.
    Reachable,
    Away,
}

/// What the window that could not open hands this screen.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub device: String,
    /// The device window's slot, scoped to the device.
    pub slot: String,
    /// Why it did not open.
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reachability: Option<Reachability>,
    /// The device had answered by then, so another cause may have kept the
    /// window from opening.
    #[serde(default)]
    pub answered: bool,
}

impl Request {
    pub fn validate(&self) -> Result<(), String> {
        crate::device::validate_name(&self.device).map_err(|error| error.to_string())?;
        crate::instance::validate_window_slot(&self.slot).map_err(|error| error.to_string())?;
        if !self.slot.starts_with("device-") || self.reason.len() > 4096 {
            return Err("invalid device window request".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub enum ReconnectMessage {
    Diagnosed(OpenFailure),
    Retry,
    /// Looked again, for the wait numbered so.
    Looked(u64, Look),
    Connected(Result<(), (String, Option<Reachability>)>),
    StartUpdate,
    UpdateProgress(String),
    CancelUpdate,
    /// The update can't be cancelled any more.
    UpdateCommitted,
    UpdateCancelled(String),
    UpdateFinished(Result<Success, Failure>),
    OpenHere,
    OpenedHere(Result<(), String>),
    /// Copies a command the reason names.
    CopyCommand(String),
    /// The window was asked for again: comes forward, with the activation
    /// token that came with it.
    Raise(Option<String>),
    Close,
}

#[derive(Debug)]
enum Phase {
    /// Finding out why the window did not open.
    Checking,
    /// Opening the window again.
    Connecting,
    Failed(String),
    Needs {
        need: Need,
        blocked: Option<String>,
        status: Option<RunStatus>,
    },
}

/// What makes this the only screen for its window, and brings it forward when
/// that window is asked for again.
struct Held {
    _showing: crate::instance::OwnedLock,
    _raises: Option<crate::instance::UiActivationListener>,
}

struct Reconnect {
    core: Core,
    request: Request,
    phase: Phase,
    /// The connection isn't known to be what kept the window from opening the
    /// last time it was tried.
    unrelated: bool,
    /// The update under way, as far as cancelling it goes.
    cancel: Cancel,
    /// Closing waits for the update to be cancelled.
    closing: bool,
    /// Asked to close while that would lose how it ends; the next close
    /// leaves.
    asked_to_leave: bool,
    /// The window is closed, so an answer still on its way means nothing.
    left: bool,
    /// Let go with the screen: the process can outlast it by as long as a
    /// check of the device takes, and must not keep another start that fails
    /// the same way from explaining itself.
    _held: Option<Held>,
    opening_here: bool,
    /// The network didn't get to the device, so it may only be asleep.
    away: bool,
    /// How often the window was tried since the device was last away. A press
    /// starts the count again, as the first of them.
    woken: u8,
    /// Numbers the waits between looks; an older one's answer means nothing.
    wait: u64,
    /// The last look found the window open.
    seen_open: bool,
    /// Why opening this computer's window failed.
    notice: Option<String>,
    /// How often, and when last, the person tried again. A device that
    /// refuses at once would otherwise look as though the button did nothing.
    retries: u32,
    last_retry: Option<std::time::SystemTime>,
}

impl Reconnect {
    /// Whether the window failed for want of a connection to the device.
    fn lost_connection(&self, reason: &str, reachability: Option<Reachability>) -> bool {
        reachability.is_some()
            || Reachability::from_legacy_message(&self.request.device, reason).is_some()
    }

    fn diagnose(
        &mut self,
        reason: String,
        reachability: Option<Reachability>,
    ) -> Task<ReconnectMessage> {
        self.phase = Phase::Checking;
        let asleep = crate::device::may_be_asleep(reachability, &reason);
        if asleep {
            self.woken = 0;
        }
        // One that has just woken can take the connection before its network
        // or its background service is ready for it.
        self.away = asleep
            || (1..=WAKING_TRIES).contains(&self.woken)
                && crate::device::may_be_waking(reachability, &reason);
        self.seen_open = false;
        let device = self.request.device.clone();
        cosmic::task::future(async move {
            let failure =
                tokio::task::spawn_blocking(move || diagnose(&device, Some(&reason), reachability))
                    .await
                    .unwrap_or_else(|error| OpenFailure::Other(error.to_string()));
            ReconnectMessage::Diagnosed(failure)
        })
    }

    fn connect(&mut self) -> Task<ReconnectMessage> {
        self.phase = Phase::Connecting;
        let Request { device, slot, .. } = self.request.clone();
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                crate::instance::launch_device_window(&device, &slot)
                    .map_err(|error| (error.to_string(), crate::device::reachability_kind(&error)))
            })
            .await
            .unwrap_or_else(|error| Err((error.to_string(), None)));
            ReconnectMessage::Connected(result)
        })
    }

    /// Looks again in a while, leaving the screen and its buttons as they are.
    fn look_later(&mut self) -> Task<ReconnectMessage> {
        self.wait += 1;
        let (wait, away) = (self.wait, self.away);
        let Request { device, slot, .. } = self.request.clone();
        cosmic::task::future(async move {
            tokio::time::sleep(LOOK_AGAIN).await;
            let open = tokio::task::spawn_blocking(move || {
                crate::instance::window_running(&slot).unwrap_or(false)
            })
            .await
            .unwrap_or(false);
            let look = if open {
                Look::Open
            } else if away && crate::device::answers(&device).await {
                Look::Reachable
            } else {
                Look::Away
            };
            ReconnectMessage::Looked(wait, look)
        })
    }

    /// Whether nothing is under way, so that a look may act on what it finds.
    fn waiting(&self) -> bool {
        !self.busy() && matches!(self.phase, Phase::Failed(_) | Phase::Needs { .. })
    }

    /// Opening the window or updating the device, which leaving now would
    /// cut short.
    fn committed(&self) -> bool {
        self.opening_here || matches!(self.phase, Phase::Connecting) || self.updating()
    }

    /// Updating the device. Until its daemon is handed over, closing cancels
    /// that. From then on the device goes on by itself, and this screen stays
    /// to say how it ended and to reopen the window.
    fn updating(&self) -> bool {
        matches!(
            self.phase,
            Phase::Needs {
                status: Some(RunStatus::Running(_)),
                ..
            }
        )
    }

    fn failed_title(&self) -> String {
        let device = &self.request.device;
        match (self.unrelated, self.retries) {
            (false, 0) => format!("Couldn't reconnect to {device}"),
            (false, _) => format!("Still couldn't reconnect to {device}"),
            (true, 0) => format!("Couldn't open this window on {device}"),
            (true, _) => format!("Still couldn't open this window on {device}"),
        }
    }

    /// When the last attempt was made, once the person has tried again.
    fn tried_again(&self) -> Option<String> {
        let at = super::daemon_health_ui::local_moment(
            self.last_retry?,
            std::time::SystemTime::now(),
            &jiff::tz::TimeZone::system(),
        );
        Some(match self.retries {
            1 => format!("Tried again at {at}."),
            count => format!("Tried again {count} times, most recently at {at}."),
        })
    }

    fn busy(&self) -> bool {
        self.committed() || matches!(self.phase, Phase::Checking)
    }

    /// Whether closing loses nothing. It cancels an update first where it
    /// still can. One that is only watched goes on without this screen, as
    /// does a cancellation, which can take a while, when closed again.
    fn closes_at_once(&self) -> bool {
        !self.opening_here
            && (!self.updating()
                || matches!(
                    self.cancel.stage(),
                    CancelStage::Watching | CancelStage::Offered | CancelStage::Asked
                ))
    }

    /// What the window waits for, where closing would lose how that ends. It
    /// can take hours if the device or the command hangs, so a second close
    /// leaves, and once asked to close this says so. Neither the device's
    /// update nor the command that opens this computer's window ends with
    /// this one. Until then the card speaks for the update.
    fn waits_for(&self) -> Option<&'static str> {
        if self.closes_at_once() {
            return None;
        }
        match (&self.phase, self.asked_to_leave) {
            (_, false) => self.opening_here.then_some("Opening on this computer…"),
            (_, true) if self.opening_here => {
                Some("Opening on this computer… Close again to leave without stopping it.")
            }
            (
                Phase::Needs {
                    need: Need::Install,
                    ..
                },
                true,
            ) => Some(
                "Waiting for the installation to end. Close again to leave without stopping it.",
            ),
            (_, true) => {
                Some("Waiting for the update to end. Close again to leave without stopping it.")
            }
        }
    }

    /// Closes the window, which ends the process once a check or a connection
    /// that still runs has finished. Exiting here would keep the window on
    /// screen until then.
    fn leave(&mut self) -> Task<ReconnectMessage> {
        self.left = true;
        self.core
            .main_window_id()
            .map_or_else(iced::exit, window::close)
    }
}

/// Opens this computer's window in place of the device's, and forgets that
/// it was on the device, so the next start opens it here too.
fn open_here(device: &str, slot: &str) -> Result<(), String> {
    let origin =
        crate::device::placement::origin(device, slot).map_err(|error| error.to_string())?;
    // Explicit local selection bypasses the saved placement. The CLI waits
    // for a startup acknowledgment or confirms a running window's activation.
    let (opened, output) = cli_json(&[
        "--device",
        "local",
        "ui",
        crate::instance::CALLER_REPORTS_STARTUP_FAILURE_ARGUMENT,
        "--window",
        origin.as_deref().unwrap_or(crate::instance::PRIMARY_WINDOW),
    ])
    .map_err(|error| format!("Could not open cagents on this computer. {error}"))?;
    if !opened {
        return Err(match error_message(&output) {
            Some(error) => format!("Could not open cagents on this computer. {error}"),
            None => "Could not open cagents on this computer.".into(),
        });
    }
    if let Some(origin) = &origin
        && let Err(error) = crate::device::placement::clear_if_device(origin, device)
    {
        tracing::warn!(%error, "could not forget which device this window showed");
    }
    Ok(())
}

impl cosmic::Application for Reconnect {
    type Executor = cosmic::executor::Default;
    type Flags = (Request, Option<Held>);
    type Message = ReconnectMessage;
    const APP_ID: &'static str = "dev.cagents.Cagents.DeviceReconnect";

    fn init(core: Core, (request, held): Self::Flags) -> (Self, Task<ReconnectMessage>) {
        // The spinner is all that moves here; let it turn at full rate.
        crate::ui_controls::animate_activity(true);
        let reason = request.reason.clone();
        let reachability = request.reachability;
        let mut screen = Self {
            core,
            request,
            phase: Phase::Checking,
            unrelated: false,
            cancel: Cancel::default(),
            closing: false,
            asked_to_leave: false,
            left: false,
            _held: held,
            opening_here: false,
            away: false,
            woken: 0,
            wait: 0,
            seen_open: false,
            notice: None,
            retries: 0,
            last_retry: None,
        };
        // A device that has just answered needs no checking.
        let task = if screen.request.answered && !screen.lost_connection(&reason, reachability) {
            screen.unrelated = true;
            screen.phase = Phase::Failed(crate::ui_controls::sentence(&reason));
            screen.look_later()
        } else {
            screen.diagnose(reason, reachability)
        };
        (screen, task)
    }

    fn core(&self) -> &Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut Core {
        &mut self.core
    }

    // The title bar's Close and the desktop's own ways to close a window do
    // what the Close button does.
    fn on_app_exit(&mut self) -> Option<ReconnectMessage> {
        Some(ReconnectMessage::Close)
    }

    fn on_close_requested(&self, _: window::Id) -> Option<ReconnectMessage> {
        Some(ReconnectMessage::Close)
    }

    fn subscription(&self) -> Subscription<ReconnectMessage> {
        window::close_requests().map(|_| ReconnectMessage::Close)
    }

    fn update(&mut self, message: ReconnectMessage) -> Task<ReconnectMessage> {
        match message {
            _ if self.left => Task::none(),
            ReconnectMessage::Diagnosed(failure) => {
                self.phase = match failure {
                    OpenFailure::Needs { need, blocked } => {
                        self.unrelated = false;
                        Phase::Needs {
                            need,
                            blocked,
                            status: None,
                        }
                    }
                    OpenFailure::Other(error) => Phase::Failed(error),
                };
                self.look_later()
            }
            ReconnectMessage::Looked(wait, _) if wait != self.wait => Task::none(),
            // What is under way answers for itself; this only comes back to it.
            ReconnectMessage::Looked(..) if !self.waiting() => self.look_later(),
            ReconnectMessage::Looked(_, Look::Open) => {
                // One that is only opening can still fail, and leaves this
                // screen to say so.
                if std::mem::replace(&mut self.seen_open, true) {
                    return self.leave();
                }
                self.look_later()
            }
            ReconnectMessage::Looked(_, look) => {
                self.seen_open = false;
                if look == Look::Reachable && matches!(self.phase, Phase::Failed(_)) {
                    self.notice = None;
                    self.woken += 1;
                    return self.connect();
                }
                if self.away && look == Look::Away {
                    // Out of reach again; the next time it wakes counts afresh.
                    self.woken = 0;
                }
                self.look_later()
            }
            ReconnectMessage::Retry => {
                if self.busy() {
                    return Task::none();
                }
                self.notice = None;
                self.retries += 1;
                self.woken = u8::from(self.away || self.woken > 0);
                self.last_retry = Some(std::time::SystemTime::now());
                self.connect()
            }
            ReconnectMessage::Connected(Ok(())) => self.leave(),
            ReconnectMessage::Connected(Err((reason, reachability))) => {
                // Whether the device had answered this time, the window doesn't
                // say, so the title claims a lost connection only where the
                // failure is one.
                self.unrelated = !self.lost_connection(&reason, reachability);
                self.diagnose(reason, reachability)
            }
            ReconnectMessage::StartUpdate => {
                if self.opening_here {
                    return Task::none();
                }
                let Phase::Needs {
                    need,
                    blocked: None,
                    status,
                } = &mut self.phase
                else {
                    return Task::none();
                };
                if !need.sendable() || matches!(status, Some(RunStatus::Running(_))) {
                    return Task::none();
                }
                let device = self.request.device.clone();
                let follow = status
                    .as_ref()
                    .and_then(|status| status.unsettled().cloned());
                *status = Some(RunStatus::Running(format!("Checking {device}…")));
                self.notice = None;
                self.cancel = Cancel::of(follow.as_ref());
                let control = self.cancel.control();
                Task::stream(run_update(device, follow, control).map(|event| {
                    cosmic::Action::App(match event {
                        Event::Committed => ReconnectMessage::UpdateCommitted,
                        Event::Cancelled(message) => ReconnectMessage::UpdateCancelled(message),
                        Event::Line(line) => ReconnectMessage::UpdateProgress(line),
                        Event::Finished(result) => ReconnectMessage::UpdateFinished(result),
                    })
                }))
            }
            ReconnectMessage::UpdateProgress(line) => {
                if let Phase::Needs {
                    status: Some(RunStatus::Running(latest)),
                    ..
                } = &mut self.phase
                {
                    *latest = line;
                }
                Task::none()
            }
            ReconnectMessage::CancelUpdate => {
                self.cancel.ask();
                Task::none()
            }
            ReconnectMessage::UpdateCommitted => {
                self.cancel.withdraw();
                self.asked_to_leave = std::mem::take(&mut self.closing);
                Task::none()
            }
            ReconnectMessage::UpdateCancelled(message) => {
                if self.closing {
                    return self.leave();
                }
                if let Phase::Needs { status, .. } = &mut self.phase {
                    *status = None;
                    self.notice = Some(message);
                }
                Task::none()
            }
            ReconnectMessage::UpdateFinished(result) => {
                // One that ended first leaves nothing to cancel.
                if std::mem::take(&mut self.closing) && result.is_err() {
                    return self.leave();
                }
                let Phase::Needs { status, .. } = &mut self.phase else {
                    return Task::none();
                };
                match result {
                    // The device can serve this window now. A note, such as
                    // an executable SSH commands miss, stays in view.
                    Ok(Success { note, .. }) => {
                        self.notice = note;
                        self.connect()
                    }
                    Err(failure) => {
                        *status = Some(failure.into());
                        Task::none()
                    }
                }
            }
            ReconnectMessage::OpenHere => {
                if self.committed() {
                    return Task::none();
                }
                self.opening_here = true;
                self.asked_to_leave = false;
                self.notice = None;
                let Request { device, slot, .. } = self.request.clone();
                cosmic::task::future(async move {
                    let result = tokio::task::spawn_blocking(move || open_here(&device, &slot))
                        .await
                        .unwrap_or_else(|error| Err(error.to_string()));
                    ReconnectMessage::OpenedHere(result)
                })
            }
            ReconnectMessage::Close if !self.closes_at_once() && !self.asked_to_leave => {
                self.asked_to_leave = true;
                Task::none()
            }
            ReconnectMessage::CopyCommand(command) => {
                iced::clipboard::write(command).map(cosmic::Action::App)
            }
            ReconnectMessage::Close
                if self.closes_at_once()
                    && self.updating()
                    && !self.closing
                    && self.cancel.stage() != CancelStage::Watching =>
            {
                self.cancel.ask();
                self.closing = true;
                Task::none()
            }
            ReconnectMessage::Raise(token) => {
                self.core
                    .main_window_id()
                    .map_or_else(Task::none, |window| {
                        super::window_lifecycle::raise_window(
                            window,
                            cosmic::app::cosmic::windowing_system(),
                            token,
                        )
                    })
            }
            ReconnectMessage::Close => self.leave(),
            ReconnectMessage::OpenedHere(result) => {
                if !std::mem::take(&mut self.opening_here) {
                    return Task::none();
                }
                match result {
                    Ok(()) => self.leave(),
                    Err(error) => {
                        self.notice = Some(error);
                        Task::none()
                    }
                }
            }
        }
    }

    fn view(&self) -> Element<'_, ReconnectMessage> {
        let device = self.request.device.as_str();
        let committed = self.committed();
        // Nothing runs on a device without cagents.
        let mut hosts_work = false;
        let waiting = |title: String| -> Element<'_, ReconnectMessage> {
            widget::row::with_children(vec![
                crate::ui_controls::activity_spinner(20.0, design::accent_color),
                design::title(title).into(),
            ])
            .spacing(space::M)
            .align_y(Alignment::Center)
            .into()
        };
        let mut rows: Vec<Element<'_, ReconnectMessage>> = Vec::new();
        let mut retry = false;
        let mut notice = self
            .notice
            .as_ref()
            .map(|notice| design::caption(notice.clone()).into());
        match &self.phase {
            Phase::Checking => {
                rows.push(waiting(format!("Checking {device}…")));
                rows.push(design::body(format!("{}.", self.failed_title())).into());
            }
            Phase::Connecting => {
                rows.push(waiting(format!("Connecting to {device}…")));
                rows.push(
                    design::body("This window opens as soon as the connection is ready.").into(),
                );
            }
            Phase::Failed(reason) => {
                retry = true;
                rows.push(design::title(self.failed_title()).into());
                match super::command_text::trailing_command(reason) {
                    Some(trailing) => {
                        if let Some(prose) = trailing.prose {
                            rows.push(design::body(prose).into());
                        }
                        rows.push(super::command_text::command_row(
                            trailing.command,
                            crate::ui_controls::icon_button(Icon::Copy, "Copy command")
                                .name(format!("Copy the command {}", trailing.command))
                                .compact()
                                .on_press(ReconnectMessage::CopyCommand(
                                    trailing.command.to_owned(),
                                ))
                                .into(),
                            design::base,
                        ));
                    }
                    None => rows.push(design::body(reason.clone()).into()),
                }
                if self.away {
                    rows.push(
                        design::body(if self.woken == 0 {
                            format!("This window opens by itself once {device} can be reached.")
                        } else {
                            format!("{device} may still be waking up. This window tries again by itself.")
                        })
                        .into(),
                    );
                }
            }
            Phase::Needs {
                need,
                blocked,
                status,
            } => {
                hosts_work = *need != Need::Install;
                // Without an update to offer here, the fix is made on the
                // device or this computer, and then tried again.
                retry = blocked.is_some() || !need.sendable();
                rows.push(design::title(self.failed_title()).into());
                // Above the card, which fills the smallest window: an error
                // below it would take scrolling to find.
                rows.extend(notice.take());
                rows.push(strip(
                    device,
                    need,
                    blocked.as_deref(),
                    status.as_ref(),
                    (!self.opening_here).then_some(ReconnectMessage::StartUpdate),
                    None,
                    (self.cancel.stage(), Some(ReconnectMessage::CancelUpdate)),
                ));
            }
        }
        rows.extend(notice);
        if matches!(self.phase, Phase::Failed(_) | Phase::Needs { .. })
            && let Some(tried) = self.tried_again()
        {
            rows.push(design::caption(tried).into());
        }
        let waits_for = self.waits_for();
        // What the window waits for matters more, and leaves little room.
        if hosts_work && waits_for.is_none() {
            // Linux ends them soon after the last sign-out, unless told to let
            // the account's programs run on.
            rows.push(
                design::caption(format!(
                    "Terminals and chats running on {device} keep going, unless that computer stops your programs once you're disconnected."
                ))
                .into(),
            );
        }
        let mut actions: Vec<Element<'_, ReconnectMessage>> = Vec::new();
        if retry {
            actions.push(
                crate::ui_controls::button::primary(CommonAction::TryAgain.label())
                    .on_press_maybe((!self.busy()).then_some(ReconnectMessage::Retry))
                    .into(),
            );
        }
        actions.push(
            crate::ui_controls::button::secondary("Open on this computer")
                .name("Open this window on this computer instead")
                .on_press_maybe((!committed).then_some(ReconnectMessage::OpenHere))
                .into(),
        );
        actions.push(
            crate::ui_controls::button::secondary("Close")
                .on_press(ReconnectMessage::Close)
                .into(),
        );
        // The window is small and a failure reports what the device or the
        // command said, so the text scrolls and the buttons stay in reach.
        // The line has its place there even when it says nothing: the buttons
        // would otherwise lose the keyboard as it comes and goes.
        let line: Element<'_, ReconnectMessage> = match waits_for {
            Some(text) => {
                let text = design::caption(text);
                widget::container(if self.asked_to_leave {
                    // All that a close which stays does.
                    design::announced(text)
                } else {
                    text
                })
                .padding(Padding::ZERO.bottom(space::M))
                .into()
            }
            None => iced::widget::Space::new().into(),
        };
        let footer = widget::column::with_children(vec![
            line,
            widget::row::with_children(actions).spacing(space::S).into(),
        ]);
        widget::container(super::dialog_ui::scrolling_with_actions_at_bottom(
            widget::column::with_children(rows).spacing(space::L),
            footer,
            space::XL,
            Padding::ZERO.bottom(space::M),
            design::base,
        ))
        .padding(super::dialog_ui::around_scrolling(space::XL))
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    }
}

/// Runs the screen until it reopens the window, opens this computer's
/// instead, or is closed.
pub fn run_device_reconnect(request: Request) -> Result<(), Box<dyn std::error::Error>> {
    request.validate()?;
    // One screen per window: another start that failed the same way leaves
    // this one to explain it.
    let Some(showing) = crate::instance::hold_device_reconnect(&request.slot)? else {
        return Ok(());
    };
    let (raise, raised) = async_channel::unbounded();
    let raises = crate::instance::UiActivationListener::bind_device_reconnect(&request.slot, raise)
        .inspect_err(|error| {
            tracing::warn!(%error, "opening this window again won't raise the reconnect screen");
        })
        .ok();
    let held = Held {
        _showing: showing,
        _raises: raises,
    };
    type Shell = Cosmic<Reconnect>;
    cosmic::icon_theme::set_default(cosmic::config::icon_theme());
    let request = std::cell::RefCell::new(Some((request, Some(held))));
    iced::daemon(
        move || {
            let (window, open) = window::open(window::Settings {
                size: SIZE,
                min_size: Some(SMALLEST),
                exit_on_close_request: false,
                icon: Some(application_window_icon()),
                // It stands in for the window it reopens, under the same
                // desktop entry.
                #[cfg(target_os = "linux")]
                platform_specific: window::PlatformSpecific {
                    application_id: crate::instance::APPLICATION_ID.to_owned(),
                    ..Default::default()
                },
                ..window::Settings::default()
            });
            let core =
                crate::window_system::starting_core(window, cagents::settings::AppTheme::System);
            let (shell, task) = Shell::init((
                core,
                request
                    .borrow_mut()
                    .take()
                    .expect("reconnect screen initialized once"),
            ));
            let raises =
                iced::Task::stream(raised.clone().map(|activation| {
                    cosmic::Action::App(ReconnectMessage::Raise(activation.token))
                }));
            (shell, iced::Task::batch([open.discard(), task, raises]))
        },
        Shell::update,
        Shell::view,
    )
    .subscription(Shell::subscription)
    .title(|_: &Shell, _| "cagents".to_owned())
    .style(crate::window_system::style)
    .theme(Shell::theme)
    .settings(iced::Settings {
        is_daemon: false,
        ..iced::Settings::default()
    })
    .run()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::device_update_ui::Unsettled;
    use super::*;

    fn screen(phase: Phase) -> Reconnect {
        Reconnect {
            core: Core::default(),
            request: Request {
                device: "build-host".into(),
                slot: crate::device::scoped_window_slot("build-host", "primary"),
                reason: "could not connect".into(),
                reachability: None,
                answered: false,
            },
            phase,
            unrelated: false,
            cancel: Cancel::default(),
            closing: false,
            asked_to_leave: false,
            left: false,
            _held: None,
            opening_here: false,
            away: false,
            woken: 0,
            wait: 0,
            seen_open: false,
            notice: None,
            retries: 0,
            last_retry: None,
        }
    }

    #[test]
    fn its_spinner_turns_at_full_rate() {
        assert!(!crate::ui_controls::activity_animates());
        let request = screen(Phase::Checking).request;
        let _ = <Reconnect as cosmic::Application>::init(Core::default(), (request, None));
        assert!(crate::ui_controls::activity_animates());
    }

    #[test]
    fn a_device_that_cannot_be_reached_offers_another_try() {
        let mut screen = screen(Phase::Checking);
        // Checking an unreachable device takes its SSH timeouts; this
        // computer's window stays a choice meanwhile.
        assert!(!screen.committed());
        let _ = screen.update(ReconnectMessage::Diagnosed(OpenFailure::Other(
            "Could not connect to build-host.".into(),
        )));
        assert!(matches!(&screen.phase, Phase::Failed(reason) if reason.contains("build-host")));
        assert!(!screen.busy());
        assert_eq!(screen.failed_title(), "Couldn't reconnect to build-host");
        assert_eq!(screen.tried_again(), None);
        let _ = screen.update(ReconnectMessage::Retry);
        assert!(matches!(screen.phase, Phase::Connecting));
        assert!(screen.committed());
        // A second press while connecting starts nothing more.
        let _ = screen.update(ReconnectMessage::Retry);
        assert!(matches!(screen.phase, Phase::Connecting));
        let _ = screen.update(ReconnectMessage::Connected(Err(("refused".into(), None))));
        assert!(matches!(screen.phase, Phase::Checking));
        // A device that refuses at once still shows the attempt was made. That
        // it was the connection again isn't known.
        let _ = screen.update(ReconnectMessage::Diagnosed(OpenFailure::Other(
            "refused".into(),
        )));
        assert_eq!(
            screen.failed_title(),
            "Still couldn't open this window on build-host"
        );
        assert!(
            screen
                .tried_again()
                .is_some_and(|tried| tried.starts_with("Tried again at "))
        );
        let _ = screen.update(ReconnectMessage::Retry);
        assert!(
            screen
                .tried_again()
                .is_some_and(|tried| tried.starts_with("Tried again 2 times"))
        );
    }

    /// A display that can't be used, say, isn't the device's doing: no check
    /// of the device can explain it.
    #[test]
    fn a_failure_after_the_device_answered_is_not_told_as_a_lost_connection() {
        let request = |answered, reachability| Request {
            reason: "no graphics device could be used".into(),
            reachability,
            answered,
            ..screen(Phase::Checking).request
        };
        let open = |request| {
            let (screen, task) =
                <Reconnect as cosmic::Application>::init(Core::default(), (request, None));
            drop(task);
            screen
        };
        let mut unrelated = open(request(true, None));
        assert!(
            matches!(&unrelated.phase, Phase::Failed(reason) if reason == "No graphics device could be used.")
        );
        assert_eq!(
            unrelated.failed_title(),
            "Couldn't open this window on build-host"
        );
        // Tried again, it fails for the same reason, or for want of an update.
        drop(unrelated.update(ReconnectMessage::Retry));
        assert!(matches!(unrelated.phase, Phase::Connecting));
        let reason = String::from("no graphics device could be used");
        drop(unrelated.update(ReconnectMessage::Connected(Err((reason.clone(), None)))));
        drop(unrelated.update(ReconnectMessage::Diagnosed(OpenFailure::Other(reason))));
        assert_eq!(
            unrelated.failed_title(),
            "Still couldn't open this window on build-host"
        );
        drop(
            unrelated.update(ReconnectMessage::Diagnosed(OpenFailure::Needs {
                need: Need::Update(Some(1)),
                blocked: None,
            })),
        );
        assert_eq!(
            unrelated.failed_title(),
            "Still couldn't reconnect to build-host"
        );

        // The device is still the first suspect before it answers, and once
        // the connection is lost again.
        for lost in [
            request(false, None),
            request(true, Some(Reachability::Unreachable)),
        ] {
            let screen = open(lost);
            assert!(matches!(screen.phase, Phase::Checking));
            assert_eq!(screen.failed_title(), "Couldn't reconnect to build-host");
        }
    }

    /// Each try can fail in its own way, whatever the first one met.
    #[test]
    fn the_title_follows_the_latest_try() {
        for answered in [false, true] {
            let mut screen = screen(Phase::Failed("could not connect".into()));
            screen.request.answered = answered;
            screen.unrelated = answered;
            for (reason, reachability, title) in [
                (
                    "connect to host build-host port 22: No route to host",
                    Some(Reachability::Unreachable),
                    "Still couldn't reconnect to build-host",
                ),
                (
                    "no graphics device could be used",
                    None,
                    "Still couldn't open this window on build-host",
                ),
                (
                    "Connection timed out",
                    Some(Reachability::Unresponsive),
                    "Still couldn't reconnect to build-host",
                ),
            ] {
                drop(screen.update(ReconnectMessage::Retry));
                drop(screen.update(ReconnectMessage::Connected(Err((
                    reason.into(),
                    reachability,
                )))));
                drop(
                    screen.update(ReconnectMessage::Diagnosed(OpenFailure::Other(
                        reason.into(),
                    ))),
                );
                assert_eq!(screen.failed_title(), title);
            }
        }
    }

    #[test]
    fn opening_the_window_again_brings_the_screen_forward() {
        use iced::runtime::{Action, window::Action as WindowAction};
        let mut screen = screen(Phase::Failed("refused".into()));
        let window = window::Id::unique();
        screen.core.set_main_window_id(Some(window));
        let task = screen.update(ReconnectMessage::Raise(None));
        let raised = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(
                iced::runtime::task::into_stream(task)
                    .unwrap()
                    .collect::<Vec<_>>(),
            );
        assert!(
            matches!(raised.last(), Some(Action::Window(WindowAction::GainFocus(id))) if *id == window)
        );
        assert!(matches!(screen.phase, Phase::Failed(_)));
    }

    /// A laptop that was asleep when this computer restarted gets its window
    /// back when it wakes, without a press and without counting as one.
    #[test]
    fn a_device_that_was_asleep_reconnects_by_itself_once_it_can_be_reached() {
        let away = || {
            let mut screen = screen(Phase::Checking);
            let reason = "connect to host build-host port 22: No route to host";
            drop(screen.diagnose(reason.into(), Some(Reachability::Unreachable)));
            drop(
                screen.update(ReconnectMessage::Diagnosed(OpenFailure::Other(
                    reason.into(),
                ))),
            );
            assert!(screen.away);
            screen
        };
        let mut screen = away();
        let first = screen.wait;
        drop(screen.update(ReconnectMessage::Looked(first, Look::Away)));
        assert!(matches!(screen.phase, Phase::Failed(_)));
        assert!(!screen.busy(), "the buttons stay in reach while it waits");
        drop(screen.update(ReconnectMessage::Looked(first, Look::Reachable)));
        assert!(
            matches!(screen.phase, Phase::Failed(_)),
            "a wait that was replaced decides nothing"
        );
        drop(screen.update(ReconnectMessage::Looked(screen.wait, Look::Reachable)));
        assert!(matches!(screen.phase, Phase::Connecting));
        assert_eq!(screen.retries, 0);

        // A refused login or a stuck service is no nap, and asking again by
        // itself could get this computer locked out.
        for (reason, reachability) in [
            (
                "me@build-host: Permission denied (publickey)",
                Reachability::Unreachable,
            ),
            ("Connection timed out", Reachability::Unresponsive),
        ] {
            let mut screen = away();
            drop(screen.diagnose(reason.into(), Some(reachability)));
            assert!(!screen.away, "{reason}");
        }

        // One that answers before it is ready for the window is tried a few
        // times more, but never one that refused the login.
        let stuck = "build-host was reached over SSH, but its daemon did not answer";
        let fails = |screen: &mut Reconnect, reason: &str, reachability| {
            drop(screen.update(ReconnectMessage::Looked(screen.wait, Look::Reachable)));
            assert!(matches!(screen.phase, Phase::Connecting));
            drop(screen.update(ReconnectMessage::Connected(Err((
                reason.into(),
                Some(reachability),
            )))));
            drop(
                screen.update(ReconnectMessage::Diagnosed(OpenFailure::Other(
                    reason.into(),
                ))),
            );
        };
        let mut screen = away();
        for _ in 0..WAKING_TRIES {
            fails(&mut screen, stuck, Reachability::Unresponsive);
            assert!(screen.away);
        }
        fails(&mut screen, stuck, Reachability::Unresponsive);
        assert!(!screen.away, "it isn't only waking");
        // It no longer looks for the device, so that it isn't found says
        // nothing, and a press still starts the tries again.
        drop(screen.update(ReconnectMessage::Looked(screen.wait, Look::Away)));
        drop(screen.update(ReconnectMessage::Retry));
        drop(screen.update(ReconnectMessage::Connected(Err((
            stuck.into(),
            Some(Reachability::Unresponsive),
        )))));
        assert!(screen.away);
        // SSH says no more than the last of these when the device took the
        // key and then refused the account.
        for refused in [
            "me@build-host: Permission denied (publickey)",
            "Connection closed by 192.0.2.1 port 22",
        ] {
            let mut screen = away();
            fails(&mut screen, refused, Reachability::Unreachable);
            assert!(!screen.away, "{refused}");
        }

        // Each time it wakes counts afresh, and a press that meets it waking
        // doesn't end the waiting.
        let hung_up = "Connection closed by 192.0.2.1 port 22 before signing in";
        let mut screen = away();
        for _ in 0..=WAKING_TRIES {
            fails(&mut screen, hung_up, Reachability::Unreachable);
            assert!(screen.away);
            drop(screen.update(ReconnectMessage::Looked(screen.wait, Look::Away)));
            assert_eq!(screen.woken, 0);
        }
        drop(screen.update(ReconnectMessage::Retry));
        drop(screen.update(ReconnectMessage::Connected(Err((
            hung_up.into(),
            Some(Reachability::Unreachable),
        )))));
        assert!(screen.away);

        // Opening here meanwhile is the person's choice, and stands.
        let mut screen = away();
        drop(screen.update(ReconnectMessage::OpenHere));
        drop(screen.update(ReconnectMessage::Looked(screen.wait, Look::Reachable)));
        assert!(screen.opening_here);
        assert!(matches!(screen.phase, Phase::Failed(_)));
    }

    #[test]
    fn a_local_fallback_keeps_the_recovery_screen_until_its_launcher_answers() {
        let mut screen = screen(Phase::Checking);
        drop(screen.update(ReconnectMessage::OpenHere));
        assert!(screen.opening_here);
        assert!(screen.committed());
        // The separate diagnosis is allowed to finish while local startup is pending.
        drop(
            screen.update(ReconnectMessage::Diagnosed(OpenFailure::Needs {
                need: Need::Update(Some(1)),
                blocked: None,
            })),
        );
        drop(screen.update(ReconnectMessage::Retry));
        drop(screen.update(ReconnectMessage::StartUpdate));
        assert_eq!(screen.retries, 0);
        assert!(matches!(screen.phase, Phase::Needs { status: None, .. }));
        assert!(!screen.closes_at_once());

        drop(screen.update(ReconnectMessage::OpenedHere(Err(
            "Local launch refused".into(),
        ))));
        assert_eq!(screen.notice.as_deref(), Some("Local launch refused"));
        assert!(screen.closes_at_once());
        assert!(!screen.busy());
        drop(screen.update(ReconnectMessage::OpenHere));
        assert!(screen.opening_here);
        assert!(screen.notice.is_none());
        drop(screen.update(ReconnectMessage::OpenedHere(Ok(()))));
        assert!(!screen.opening_here);
    }

    #[test]
    fn an_older_device_offers_the_update_and_reconnects_after_it() {
        let mut screen = screen(Phase::Checking);
        let _ = screen.update(ReconnectMessage::Diagnosed(OpenFailure::Needs {
            need: Need::Update(Some(1)),
            blocked: None,
        }));
        let _ = screen.update(ReconnectMessage::StartUpdate);
        assert!(matches!(
            screen.phase,
            Phase::Needs {
                status: Some(RunStatus::Running(_)),
                ..
            }
        ));
        assert!(screen.busy());
        assert!(screen.updating());
        let _ = screen.update(ReconnectMessage::UpdateProgress(
            "Sending cagents 40%".into(),
        ));
        assert!(matches!(
            &screen.phase,
            Phase::Needs { status: Some(RunStatus::Running(line)), .. } if line == "Sending cagents 40%"
        ));
        let _ = screen.update(ReconnectMessage::UpdateFinished(Err(Failure {
            error: "SSH dropped".into(),
            report: None,
            unsettled: None,
        })));
        assert!(matches!(
            screen.phase,
            Phase::Needs {
                status: Some(RunStatus::Failed { .. }),
                ..
            }
        ));
        let _ = screen.update(ReconnectMessage::StartUpdate);
        let _ = screen.update(ReconnectMessage::UpdateFinished(Ok(Success {
            unchanged: false,
            note: None,
        })));
        assert!(matches!(screen.phase, Phase::Connecting));
    }

    fn updating(cancel: Cancel) -> Reconnect {
        let mut screen = screen(Phase::Needs {
            need: Need::Update(None),
            blocked: None,
            status: Some(RunStatus::Running("Sending cagents 40%".into())),
        });
        screen.cancel = cancel;
        screen
    }

    #[test]
    fn cancelling_the_update_leaves_the_offer_and_says_so() {
        let mut screen = updating(Cancel::of(None));
        let _ = screen.update(ReconnectMessage::CancelUpdate);
        assert_eq!(screen.cancel.stage(), CancelStage::Asked);
        assert!(screen.updating(), "nothing is over until the CLI says so");
        let _ = screen.update(ReconnectMessage::UpdateCancelled(
            "Update cancelled.".into(),
        ));
        assert!(matches!(
            screen.phase,
            Phase::Needs {
                need: Need::Update(None),
                status: None,
                ..
            }
        ));
        assert_eq!(screen.notice.as_deref(), Some("Update cancelled."));
        assert!(screen.closes_at_once());
    }

    /// Close works for as long as Cancel does, and cancels first.
    #[test]
    fn closing_cancels_the_update_until_the_device_takes_over() {
        let mut screen = updating(Cancel::of(None));
        assert!(screen.closes_at_once());
        let _ = screen.update(ReconnectMessage::Close);
        assert!(screen.closing);
        assert_eq!(screen.cancel.stage(), CancelStage::Asked);
        // Pressed again, it would leave at once: the CLI cancels without it.
        assert!(screen.closes_at_once());
        // The device took over first: the screen stays to say how that ends.
        let _ = screen.update(ReconnectMessage::UpdateCommitted);
        assert_eq!(screen.cancel.stage(), CancelStage::TooLate);
        assert!(!screen.closing);
        assert!(!screen.closes_at_once());
        assert!(screen.updating());
        assert!(!screen.left);
        let _ = screen.update(ReconnectMessage::UpdateFinished(Ok(Success {
            unchanged: false,
            note: None,
        })));
        assert!(matches!(screen.phase, Phase::Connecting));

        // One this screen only watches goes on without it.
        assert!(updating(Cancel::default()).closes_at_once());
    }

    /// The Close button, the title bar's X, and a close libcosmic hears of.
    fn closes() -> [fn(&mut Reconnect) -> Task<ReconnectMessage>; 3] {
        [
            |screen| screen.update(ReconnectMessage::Close),
            |screen| {
                let asked = screen.on_app_exit().expect("the screen answers the close");
                screen.update(asked)
            },
            |screen| {
                let asked = screen
                    .on_close_requested(window::Id::unique())
                    .expect("the screen answers the close");
                screen.update(asked)
            },
        ]
    }

    #[test]
    fn every_close_leaves_when_nothing_is_under_way_or_an_update_is_only_watched() {
        for close in closes() {
            for mut screen in [
                screen(Phase::Checking),
                screen(Phase::Failed("could not connect".into())),
                updating(Cancel::default()),
            ] {
                assert_eq!(screen.waits_for(), None);
                assert_eq!(close(&mut screen).units(), 1);
                assert!(screen.left);
                // The device answers after the window closed.
                let wait = screen.wait;
                let _ = screen.update(ReconnectMessage::Looked(wait, Look::Reachable));
                let _ = screen.update(ReconnectMessage::Retry);
                assert!(!matches!(screen.phase, Phase::Connecting));
            }
        }
    }

    #[test]
    fn every_close_asks_an_update_to_cancel_and_waits_for_the_answer() {
        for close in closes() {
            let mut screen = updating(Cancel::of(None));
            assert_eq!(close(&mut screen).units(), 0);
            assert_eq!(screen.cancel.stage(), CancelStage::Asked);
            assert!(!screen.left);
            let answer = ReconnectMessage::UpdateCancelled("Cancelled".into());
            assert_eq!(screen.update(answer).units(), 1);
            assert!(screen.left);

            // A second close doesn't wait.
            let mut screen = updating(Cancel::of(None));
            let _ = close(&mut screen);
            assert_eq!(close(&mut screen).units(), 1);
            assert!(screen.left);
        }
    }

    fn taken_over() -> Reconnect {
        let mut screen = updating(Cancel::of(None));
        let _ = screen.update(ReconnectMessage::UpdateCommitted);
        screen
    }

    fn opening_here() -> Reconnect {
        let mut screen = screen(Phase::Failed("could not connect".into()));
        let _unpolled = screen.update(ReconnectMessage::OpenHere);
        screen
    }

    /// Leaving would lose how it ends, so the first close only says so.
    #[test]
    fn every_close_waits_once_for_what_it_cannot_stop_and_then_leaves() {
        for close in closes() {
            for (busy, before, after) in [
                (
                    // The card says it until then.
                    taken_over as fn() -> Reconnect,
                    None,
                    "Waiting for the update to end. Close again to leave without stopping it.",
                ),
                (
                    opening_here,
                    Some("Opening on this computer…"),
                    "Opening on this computer… Close again to leave without stopping it.",
                ),
            ] {
                let mut screen = busy();
                assert_eq!(screen.waits_for(), before);
                assert_eq!(close(&mut screen).units(), 0);
                assert!(!screen.left);
                assert_eq!(screen.waits_for(), Some(after));
                assert_eq!(close(&mut screen).units(), 1);
                assert!(screen.left);
            }
        }
    }

    /// One who stays after the first close sees the result.
    #[test]
    fn a_failure_after_the_first_close_shows_and_the_next_wait_starts_afresh() {
        let mut screen = taken_over();
        let _ = screen.update(ReconnectMessage::Close);
        let _ = screen.update(ReconnectMessage::UpdateFinished(Err(Failure {
            error: "The update failed".into(),
            report: None,
            unsettled: None,
        })));
        assert!(!screen.left);
        assert_eq!(screen.waits_for(), None);
        let _unpolled = screen.update(ReconnectMessage::OpenHere);
        assert_eq!(screen.update(ReconnectMessage::Close).units(), 0);
        let _ = screen.update(ReconnectMessage::OpenedHere(
            Err("No window opened.".into()),
        ));
        assert!(!screen.left);
        assert_eq!(screen.notice.as_deref(), Some("No window opened."));
    }

    /// One already asked to close, when the update could still be cancelled,
    /// needs asking only once more.
    #[test]
    fn a_close_that_came_too_late_to_cancel_counts_as_the_first() {
        let mut screen = updating(Cancel::of(None));
        let _ = screen.update(ReconnectMessage::Close);
        let _ = screen.update(ReconnectMessage::UpdateCommitted);
        assert!(!screen.left);
        assert!(
            screen
                .waits_for()
                .is_some_and(|text| text.ends_with("Close again to leave without stopping it."))
        );
        assert_eq!(screen.update(ReconnectMessage::Close).units(), 1);
        assert!(screen.left);
    }

    /// The keyboard stays on Close as the line above it comes, which is then
    /// read out: Close is what the line says to press again.
    #[test]
    fn close_keeps_the_keyboard_and_is_answered_aloud() {
        use iced::advanced::{
            mouse,
            widget::{Id, Operation, operation::Focusable},
        };
        use iced::runtime::{UserInterface, user_interface::Cache};

        /// Whether each control has the keyboard, once `take` gave it to the
        /// last of them, which is Close.
        #[derive(Default)]
        struct Keyboard {
            take: Option<usize>,
            held: Vec<bool>,
        }
        impl Operation for Keyboard {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn focusable(&mut self, _: Option<&Id>, _: iced::Rectangle, state: &mut dyn Focusable) {
                if self.take == Some(self.held.len()) {
                    state.focus();
                }
                self.held.push(state.is_focused());
            }
        }

        // Asked to close while it could be cancelled, as the device took over;
        // and while this computer's window opens.
        let mut cancelling = updating(Cancel::of(None));
        let _ = cancelling.update(ReconnectMessage::Close);
        for (mut screen, then) in [
            (cancelling, ReconnectMessage::UpdateCommitted),
            (taken_over(), ReconnectMessage::Close),
            (opening_here(), ReconnectMessage::Close),
        ] {
            let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
            let mut ui = UserInterface::build(screen.view(), SIZE, Cache::new(), &mut renderer);
            let mut count = Keyboard::default();
            ui.operate(&renderer, &mut count);
            let last = count.held.len() - 1;
            let mut focus = Keyboard {
                take: Some(last),
                ..Keyboard::default()
            };
            ui.operate(&renderer, &mut focus);
            assert!(focus.held[last], "Close takes the keyboard");
            let cache = ui.into_cache();

            let _ = screen.update(then);
            let mut ui = UserInterface::build(screen.view(), SIZE, cache, &mut renderer);
            let mut after = Keyboard::default();
            ui.operate(&renderer, &mut after);
            assert_eq!(after.held.iter().filter(|held| **held).count(), 1);
            assert_eq!(after.held.last(), Some(&true), "Close still has it");

            let said = screen.waits_for().expect("the close is answered");
            let nodes = ui.a11y_nodes(mouse::Cursor::Unavailable);
            assert!(
                nodes
                    .root()
                    .iter()
                    .chain(nodes.children())
                    .map(|node| node.node())
                    .any(|node| node.live().is_some()
                        && (node.value() == Some(said) || node.label() == Some(said))),
                "{said} is read out"
            );
        }
    }

    /// However long the text above them, at the window's own size and its
    /// smallest.
    #[test]
    fn the_buttons_stay_whole_at_the_bottom() {
        let mut long = screen(Phase::Needs {
            need: Need::Update(Some(3)),
            blocked: None,
            status: None,
        });
        long.notice = Some("Could not open cagents on this computer. ".repeat(20));
        long.retries = 2;
        long.last_retry = Some(std::time::UNIX_EPOCH);
        let mut waiting = taken_over();
        let _ = waiting.update(ReconnectMessage::Close);
        let failed = screen(Phase::Failed("could not connect".into()));
        for size in [SIZE, SMALLEST] {
            // Less the title bar.
            let size = iced::Size::new(size.width, size.height - 48.0);
            for screen in [&failed, &waiting, &long] {
                let controls =
                    crate::ui_controls::accessibility_probe::control_bounds_in(screen.view(), size);
                for name in ["Open this window on this computer instead", "Close"] {
                    let bounds = controls
                        .iter()
                        .find_map(|(control, bounds)| (control == name).then_some(bounds))
                        .expect("the button is there");
                    assert!(bounds.height >= 24.0, "{name} is cut to {bounds:?}");
                    assert!(
                        (bounds.y + bounds.height - (size.height - space::XL)).abs() < 0.5,
                        "{name} is at {bounds:?} of {size:?}"
                    );
                }
            }
        }
    }

    /// The device goes on by itself once the link is lost, so nothing here is
    /// left to cut short, and looking again can still reopen the window.
    #[test]
    fn a_lost_link_leaves_the_screen_free_to_close_and_to_look_again() {
        let mut screen = screen(Phase::Needs {
            need: Need::Update(None),
            blocked: None,
            status: Some(RunStatus::Running("Handing over…".into())),
        });
        let _ = screen.update(ReconnectMessage::UpdateFinished(Err(Failure {
            error: "Lost the connection".into(),
            report: None,
            unsettled: Some(Unsettled {
                lost: true,
                before: None,
            }),
        })));
        assert!(screen.closes_at_once());
        assert!(!screen.busy());
        let _ = screen.update(ReconnectMessage::StartUpdate);
        assert!(screen.updating());
        let _ = screen.update(ReconnectMessage::UpdateFinished(Ok(Success {
            unchanged: false,
            note: None,
        })));
        assert!(matches!(screen.phase, Phase::Connecting));
    }

    #[test]
    fn a_newer_device_or_one_this_computer_cannot_update_starts_no_update() {
        for (need, blocked) in [
            (Need::Newer(u16::MAX), None),
            (
                Need::Update(None),
                Some("not installed with install.sh".to_owned()),
            ),
        ] {
            let mut screen = screen(Phase::Needs {
                need,
                blocked,
                status: None,
            });
            let _ = screen.update(ReconnectMessage::StartUpdate);
            assert!(matches!(screen.phase, Phase::Needs { status: None, .. }));
        }
    }

    #[test]
    fn only_a_device_window_request_is_accepted() {
        let mut request = screen(Phase::Checking).request;
        assert!(request.validate().is_ok());
        request.slot = "primary".into();
        assert!(request.validate().is_err());
    }
}
