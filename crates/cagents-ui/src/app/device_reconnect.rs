//! The screen a device window shows when it cannot reopen on its device, as
//! after a restart or an update of this computer. No window of this computer
//! is open to explain it, so this one does, as a switch's own window would:
//! it says why, offers **Update NAME** or **Install on NAME** when the
//! device's cagents is the cause, and tries again, by itself once a device
//! that was asleep or off the network can be reached. It never opens a window
//! on this computer unless asked to.

use super::device_ui::{OpenFailure, cli_json, diagnose};
use super::device_update_ui::{
    Event, Failure, Need, RunStatus, Success, error_message, run_update, strip,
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

const MIN_SIZE: iced::Size = iced::Size::new(480.0, 300.0);

const KEEP_PROGRAMS_ID: &str = "device-reconnect.keep-programs";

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
    UpdateFinished(Result<Success, Failure>),
    OpenHere,
    OpenedHere(Result<(), String>),
    /// Whether the device keeps this account's programs running once it is
    /// signed out, where that is known.
    KeepsPrograms(Option<bool>),
    /// Have it do so.
    KeepPrograms,
    KeptPrograms(Result<(), String>),
    /// Copies a command the reason names.
    CopyCommand(String),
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

/// What the device does with this account's programs, the terminals and chats
/// it runs included, once the last connection to it ends.
#[derive(Debug, Default, PartialEq, Eq)]
enum Programs {
    /// It hasn't said, or can't.
    #[default]
    Unknown,
    Kept,
    Stopped,
    /// It stops them, and was asked not to.
    Asking,
    /// It stops them, and why it couldn't be told not to.
    Refused(String),
}

struct Reconnect {
    core: Core,
    request: Request,
    phase: Phase,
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
    programs: Programs,
}

impl Reconnect {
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

    /// Asks a device that answered, and whose cagents only differs, what it
    /// does with programs once it is signed out of.
    fn ask_of_programs(&self) -> Task<ReconnectMessage> {
        if self.programs != Programs::Unknown
            || !matches!(&self.phase, Phase::Needs { need, .. } if *need != Need::Install)
        {
            return Task::none();
        }
        let device = self.request.device.clone();
        cosmic::task::future(async move {
            ReconnectMessage::KeepsPrograms(
                tokio::task::spawn_blocking(move || {
                    crate::device::lingering::keeps_programs(&device)
                })
                .await
                .unwrap_or(None),
            )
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

    /// Updating the device, which closing would cut off partway: the update
    /// stops once it can no longer report its progress here.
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
        if self.retries == 0 {
            format!("Couldn't reconnect to {device}")
        } else {
            format!("Still couldn't reconnect to {device}")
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

    fn can_close(&self) -> bool {
        !self.opening_here && !self.updating()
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
    type Flags = Request;
    type Message = ReconnectMessage;
    const APP_ID: &'static str = "dev.cagents.Cagents.DeviceReconnect";

    fn init(core: Core, request: Request) -> (Self, Task<ReconnectMessage>) {
        // The spinner is all that moves here; let it turn at full rate.
        crate::ui_controls::animate_activity(true);
        let reason = request.reason.clone();
        let reachability = request.reachability;
        let mut screen = Self {
            core,
            request,
            phase: Phase::Checking,
            opening_here: false,
            away: false,
            woken: 0,
            wait: 0,
            seen_open: false,
            notice: None,
            retries: 0,
            last_retry: None,
            programs: Programs::default(),
        };
        let task = screen.diagnose(reason, reachability);
        (screen, task)
    }

    fn core(&self) -> &Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut Core {
        &mut self.core
    }

    fn on_close_requested(&self, _: window::Id) -> Option<ReconnectMessage> {
        Some(ReconnectMessage::Close)
    }

    fn update(&mut self, message: ReconnectMessage) -> Task<ReconnectMessage> {
        match message {
            ReconnectMessage::Diagnosed(failure) => {
                self.phase = match failure {
                    OpenFailure::Needs { need, blocked } => Phase::Needs {
                        need,
                        blocked,
                        status: None,
                    },
                    OpenFailure::Other(error) => Phase::Failed(error),
                };
                Task::batch([self.ask_of_programs(), self.look_later()])
            }
            ReconnectMessage::KeepsPrograms(kept) => {
                // An answer asked for earlier says nothing of what was
                // pressed since.
                if self.programs == Programs::Unknown {
                    self.programs = match kept {
                        Some(true) => Programs::Kept,
                        Some(false) => Programs::Stopped,
                        None => Programs::Unknown,
                    };
                }
                Task::none()
            }
            ReconnectMessage::KeepPrograms => {
                if !matches!(self.programs, Programs::Stopped | Programs::Refused(_)) {
                    return Task::none();
                }
                self.programs = Programs::Asking;
                let device = self.request.device.clone();
                cosmic::task::future(async move {
                    ReconnectMessage::KeptPrograms(
                        tokio::task::spawn_blocking(move || {
                            crate::device::lingering::keep_programs(&device)
                        })
                        .await
                        .unwrap_or_else(|error| Err(error.to_string())),
                    )
                })
            }
            ReconnectMessage::KeptPrograms(result) => {
                self.programs = match result {
                    Ok(()) => Programs::Kept,
                    Err(reason) => Programs::Refused(reason),
                };
                Task::none()
            }
            ReconnectMessage::Looked(wait, _) if wait != self.wait => Task::none(),
            // What is under way answers for itself; this only comes back to it.
            ReconnectMessage::Looked(..) if !self.waiting() => self.look_later(),
            ReconnectMessage::Looked(_, Look::Open) => {
                // One that is only opening can still fail, and leaves this
                // screen to say so.
                if std::mem::replace(&mut self.seen_open, true) {
                    return iced::exit();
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
            ReconnectMessage::Connected(Ok(())) => iced::exit(),
            ReconnectMessage::Connected(Err((reason, reachability))) => {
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
                *status = Some(RunStatus::Running(format!("Checking {device}…")));
                self.notice = None;
                Task::stream(run_update(device).map(|event| {
                    cosmic::Action::App(match event {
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
            ReconnectMessage::UpdateFinished(result) => {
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
                    Err(Failure { error, report }) => {
                        *status = Some(RunStatus::Failed { error, report });
                        Task::none()
                    }
                }
            }
            ReconnectMessage::OpenHere => {
                if self.committed() {
                    return Task::none();
                }
                self.opening_here = true;
                self.notice = None;
                let Request { device, slot, .. } = self.request.clone();
                cosmic::task::future(async move {
                    let result = tokio::task::spawn_blocking(move || open_here(&device, &slot))
                        .await
                        .unwrap_or_else(|error| Err(error.to_string()));
                    ReconnectMessage::OpenedHere(result)
                })
            }
            ReconnectMessage::Close if !self.can_close() => Task::none(),
            ReconnectMessage::CopyCommand(command) => {
                iced::clipboard::write(command).map(cosmic::Action::App)
            }
            ReconnectMessage::Close => iced::exit(),
            ReconnectMessage::OpenedHere(result) => {
                if !std::mem::take(&mut self.opening_here) {
                    return Task::none();
                }
                match result {
                    Ok(()) => iced::exit(),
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
        match &self.phase {
            Phase::Checking => {
                rows.push(waiting(format!("Checking {device}…")));
                rows.push(
                    design::body(format!("This window couldn't reconnect to {device}.")).into(),
                );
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
                rows.extend(reason_rows(reason));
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
                rows.push(strip(
                    device,
                    need,
                    blocked.as_deref(),
                    status.as_ref(),
                    (!self.opening_here).then_some(ReconnectMessage::StartUpdate),
                    None,
                ));
            }
        }
        if hosts_work {
            rows.extend(programs_rows(device, &self.programs));
        }
        if matches!(self.phase, Phase::Failed(_) | Phase::Needs { .. })
            && let Some(tried) = self.tried_again()
        {
            rows.push(design::caption(tried).into());
        }
        if let Some(notice) = &self.notice {
            rows.push(design::caption(notice.clone()).into());
        }
        if self.opening_here {
            rows.push(design::caption("Opening on this computer…").into());
        }
        let mut actions: Vec<Element<'_, ReconnectMessage>> = Vec::new();
        if retry {
            actions.push(
                crate::ui_controls::button::primary("Try again")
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
                .on_press_maybe(self.can_close().then_some(ReconnectMessage::Close))
                .into(),
        );
        // The buttons stay in reach however much there is to read.
        let reading = crate::interaction::overflow_fade_y(
            crate::interaction::reveal_focus(
                widget::scrollable(
                    widget::container(widget::column::with_children(rows).spacing(space::L))
                        .padding(design::with_vertical_rail(iced::Padding::ZERO))
                        .width(Length::Fill),
                )
                .direction(iced::widget::scrollable::Direction::Vertical(
                    design::scrollbar(),
                ))
                .overhang(crate::ui_controls::FOCUS_RING_REACH)
                .width(Length::Fill)
                .height(Length::Fill),
            ),
            design::base,
        );
        widget::container(
            widget::column::with_children(vec![
                reading,
                widget::row::with_children(actions).spacing(space::S).into(),
            ])
            .spacing(space::L),
        )
        .padding(space::XL)
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    }
}

/// `reason`, with a command it ends by naming on a line of its own.
fn reason_rows(reason: &str) -> Vec<Element<'_, ReconnectMessage>> {
    let Some(trailing) = super::command_text::trailing_command(reason) else {
        return vec![design::body(reason).into()];
    };
    let mut rows = Vec::new();
    if let Some(prose) = trailing.prose {
        rows.push(design::body(prose).into());
    }
    rows.push(command_line(trailing.command));
    rows
}

/// `command`, with a button that copies it.
fn command_line(command: &str) -> Element<'_, ReconnectMessage> {
    super::command_text::command_row(
        command,
        crate::interaction::tooltip(
            crate::ui_controls::icon_button(Icon::Copy, format!("Copy the command {command}"))
                .compact()
                .on_press(ReconnectMessage::CopyCommand(command.to_owned())),
            "Copy command",
        ),
        design::base,
    )
}

/// What becomes of the terminals and chats `device` runs while nothing here is
/// connected to it, and, where it stops them, the press that has it not.
fn programs_rows<'a>(
    device: &'a str,
    programs: &'a Programs,
) -> Vec<Element<'a, ReconnectMessage>> {
    let beneath = match programs {
        Programs::Unknown => {
            return vec![
                design::caption(format!(
                    "Terminals and chats running on {device} keep going, unless that computer stops your programs once you're disconnected."
                ))
                .into(),
            ];
        }
        Programs::Kept => {
            return vec![
                design::caption(format!(
                    "Terminals and chats running on {device} keep going while you're disconnected."
                ))
                .into(),
            ];
        }
        Programs::Stopped | Programs::Asking => vec![
            design::caption(format!(
                "Now {device} stops them, your terminals and chats included, soon after your last connection to it ends. Letting them keep running also starts those set to start with your account when {device} starts. The button runs this there:"
            ))
            .into(),
            command_line(crate::device::lingering::COMMAND),
        ],
        Programs::Refused(reason) => reason_rows(reason),
    };
    // Whatever kept it from being done may have passed, so it can be pressed
    // again after a refusal.
    let asking = *programs == Programs::Asking;
    let question = widget::row::with_children(vec![
        widget::container(design::heading(format!(
            "Let your programs keep running on {device} after you disconnect?"
        )))
        .width(Length::Fill)
        .into(),
        crate::ui_controls::button::secondary("Let them keep running")
            .id(widget::Id::new(KEEP_PROGRAMS_ID))
            .name(format!(
                "Let your programs keep running on {device} after you disconnect"
            ))
            .on_press_maybe((!asking).then_some(ReconnectMessage::KeepPrograms))
            .into(),
    ])
    .spacing(space::S)
    .align_y(Alignment::Center);
    let mut rows: Vec<Element<'a, ReconnectMessage>> = vec![question.into()];
    rows.extend(beneath);
    vec![widget::column::with_children(rows).spacing(space::S).into()]
}

/// Runs the screen until it reopens the window, opens this computer's
/// instead, or is closed.
pub fn run_device_reconnect(request: Request) -> Result<(), Box<dyn std::error::Error>> {
    request.validate()?;
    // One screen per window: another start that failed the same way leaves
    // this one to explain it.
    let Some(_showing) = crate::instance::hold_device_reconnect(&request.slot)? else {
        return Ok(());
    };
    type Shell = Cosmic<Reconnect>;
    cosmic::icon_theme::set_default(cosmic::config::icon_theme());
    let request = std::cell::RefCell::new(Some(request));
    iced::daemon(
        move || {
            let (window, open) = window::open(window::Settings {
                size: iced::Size::new(640.0, 340.0),
                min_size: Some(MIN_SIZE),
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
            let mut core = Core::default();
            core.set_main_window_id(Some(window));
            let (shell, task) = Shell::init((
                core,
                request
                    .borrow_mut()
                    .take()
                    .expect("reconnect screen initialized once"),
            ));
            (shell, iced::Task::batch([open.discard(), task]))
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
    use super::*;

    fn screen(phase: Phase) -> Reconnect {
        Reconnect {
            core: Core::default(),
            request: Request {
                device: "build-host".into(),
                slot: crate::device::scoped_window_slot("build-host", "primary"),
                reason: "could not connect".into(),
                reachability: None,
            },
            phase,
            opening_here: false,
            away: false,
            woken: 0,
            wait: 0,
            seen_open: false,
            notice: None,
            retries: 0,
            last_retry: None,
            programs: Programs::default(),
        }
    }

    #[test]
    fn its_spinner_turns_at_full_rate() {
        assert!(!crate::ui_controls::activity_animates());
        let request = screen(Phase::Checking).request;
        let _ = <Reconnect as cosmic::Application>::init(Core::default(), request);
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
        // A device that refuses at once still shows the attempt was made.
        let _ = screen.update(ReconnectMessage::Diagnosed(OpenFailure::Other(
            "refused".into(),
        )));
        assert_eq!(
            screen.failed_title(),
            "Still couldn't reconnect to build-host"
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
        assert!(!screen.can_close());

        drop(screen.update(ReconnectMessage::OpenedHere(Err(
            "Local launch refused".into(),
        ))));
        assert_eq!(screen.notice.as_deref(), Some("Local launch refused"));
        assert!(screen.can_close());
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
        // Closing would cut the update off partway.
        assert!(screen.updating());
        let _ = screen.update(ReconnectMessage::Close);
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

    /// What the device does with programs is asked once, and one press has it
    /// keep them. A refusal stays in view with what to do about it.
    #[test]
    fn a_device_that_stops_programs_is_told_to_keep_them_by_one_press() {
        let mut screen = screen(Phase::Checking);
        drop(
            screen.update(ReconnectMessage::Diagnosed(OpenFailure::Needs {
                need: Need::Update(Some(1)),
                blocked: None,
            })),
        );
        // Nothing to press until it says it stops them.
        assert_eq!(screen.programs, Programs::Unknown);
        drop(screen.update(ReconnectMessage::KeepPrograms));
        assert_eq!(screen.programs, Programs::Unknown);
        drop(screen.update(ReconnectMessage::KeepsPrograms(None)));
        assert_eq!(screen.programs, Programs::Unknown);

        drop(screen.update(ReconnectMessage::KeepsPrograms(Some(false))));
        assert_eq!(screen.programs, Programs::Stopped);
        drop(screen.update(ReconnectMessage::KeepPrograms));
        assert_eq!(screen.programs, Programs::Asking);
        // An earlier question's answer doesn't bring the press back.
        drop(screen.update(ReconnectMessage::KeepsPrograms(Some(false))));
        assert_eq!(screen.programs, Programs::Asking);
        // Nor does asking keep the screen from being closed.
        assert!(screen.can_close());

        drop(screen.update(ReconnectMessage::KeptPrograms(Err("refused".into()))));
        assert_eq!(screen.programs, Programs::Refused("refused".into()));
        // The connection may be back, so it can be pressed again.
        drop(screen.update(ReconnectMessage::KeepPrograms));
        assert_eq!(screen.programs, Programs::Asking);
        drop(screen.update(ReconnectMessage::KeptPrograms(Ok(()))));
        assert_eq!(screen.programs, Programs::Kept);
    }

    /// The closing buttons stay whole in the smallest window, however much
    /// there is to read above them, and the press that keeps a device's
    /// programs running is there to be seen without scrolling.
    #[test]
    fn the_buttons_stay_in_reach_in_a_small_window() {
        use iced::advanced::{
            Layout, layout,
            widget::{Operation, Tree, operation::Focusable},
        };
        #[derive(Default)]
        struct Controls {
            all: Vec<iced::Rectangle>,
            keep_programs: Option<iced::Rectangle>,
        }
        impl Operation for Controls {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn focusable(
                &mut self,
                id: Option<&widget::Id>,
                bounds: iced::Rectangle,
                _: &mut dyn Focusable,
            ) {
                self.all.push(bounds);
                if id == Some(&widget::Id::new(KEEP_PROGRAMS_ID)) {
                    self.keep_programs = Some(bounds);
                }
            }
        }
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let size = MIN_SIZE;
        for programs in [
            Programs::Unknown,
            Programs::Stopped,
            Programs::Refused("Not allowed. Run `sudo loginctl enable-linger me`".into()),
        ] {
            let mut screen = screen(Phase::Needs {
                need: Need::Update(Some(1)),
                blocked: None,
                status: None,
            });
            let offered = programs != Programs::Unknown;
            screen.programs = programs;
            let mut view = cosmic::Application::view(&screen);
            let mut tree = Tree::new(view.as_widget());
            let node = view.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, size),
            );
            let mut controls = Controls::default();
            view.as_widget_mut()
                .operate(&mut tree, Layout::new(&node), &renderer, &mut controls);
            // "Open on this computer" and "Close".
            let closing = &controls.all[controls.all.len() - 2..];
            for button in closing {
                assert_eq!(button.height, design::DENSE_ROW_HEIGHT, "{button:?}");
                assert!(
                    button.y + button.height <= size.height
                        && button.x + button.width <= size.width,
                    "{button:?}"
                );
            }
            assert_eq!(controls.keep_programs.is_some(), offered);
            if let Some(button) = controls.keep_programs {
                assert_eq!(button.height, design::DENSE_ROW_HEIGHT, "{button:?}");
                assert!(
                    button.y + button.height <= closing[0].y - space::L
                        && button.x + button.width <= size.width - space::XL,
                    "{button:?}"
                );
            }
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
