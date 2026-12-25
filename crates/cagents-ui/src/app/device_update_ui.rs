//! Bringing a device to this computer's cagents from the app: the strip that
//! says which side is older and offers **Update NAME**, which runs
//! `cagents device update NAME --yes` beside the app and reconnects when it
//! finishes. A device window shows it in place of its daemon health banner; a
//! window whose switch to a device failed on a mismatch shows it on its own.
//! See docs/devices.md#updating-a-device.

use super::*;
use crate::sidebar::ElsewhereComputer;
use cosmic::iced::futures::StreamExt;

#[derive(Default)]
pub(super) struct State {
    /// A device this window failed to open because of its cagents. A device
    /// window's own mismatch comes from its health instead.
    offer: Option<Offer>,
    run: Option<Run>,
    release: Release,
}

/// Whether this device window's daemon, which it can use, is worth updating.
#[derive(Default)]
struct Release {
    /// The daemon answering now was asked what it runs.
    asked: bool,
    /// The older release it runs.
    older: Option<String>,
    /// What to do on the device instead, when this computer can't update it.
    blocked: Option<Blocked>,
    /// Dismissed for as long as this window is open.
    dismissed: bool,
}

/// What a device needs before this computer can use it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Need {
    /// It has no cagents.
    Install,
    /// It has an older cagents; its daemon speaks this protocol, if it said.
    Update(Option<u16>),
    /// It has an older release that this computer can use as it is.
    Behind(String),
    /// The live daemon cannot transfer its sessions to this version.
    UpdateWhenStopped(u16),
    /// It has a newer cagents, which this computer never replaces.
    Newer(u16),
}

impl Need {
    /// The need a daemon of protocol `actual` implies.
    pub(super) fn of_protocol(actual: u16) -> Self {
        if crate::device::requires_offline_update(actual) {
            Self::UpdateWhenStopped(actual)
        } else if actual < crate::terminal_ipc::PROTOCOL_VERSION {
            Self::Update(Some(actual))
        } else {
            Self::Newer(actual)
        }
    }

    /// Whether this computer's cagents fixes it.
    pub(super) fn sendable(&self) -> bool {
        matches!(self, Self::Install | Self::Update(_) | Self::Behind(_))
    }
}

/// Why this computer can't send its cagents to a device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Blocked {
    pub(super) reason: String,
    /// What to run on the device instead, when this computer's cagents names
    /// one. The reason can repeat what the device said, so none is read out of
    /// it.
    pub(super) command: Option<String>,
}

impl From<String> for Blocked {
    fn from(reason: String) -> Self {
        Self {
            reason,
            command: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Offer {
    device: String,
    need: Need,
    /// Why this computer cannot send its cagents there, when it cannot.
    blocked: Option<Blocked>,
    /// Whether a retry should replace this window. An intervening successful
    /// open clears the retry while allowing the update to report its result.
    retry_replace: Option<bool>,
    /// The computer whose row was pressed, when one was. The offer is for it
    /// alone, so its name must still open it when the offer is taken up.
    computer: Option<ElsewhereComputer>,
}

struct Run {
    device: String,
    need: Need,
    status: RunStatus,
    cancel: Cancel,
}

/// The update a window started, as far as cancelling it goes.
#[derive(Default)]
pub(super) struct Cancel {
    control: Control,
    stage: CancelStage,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum CancelStage {
    /// It isn't this window's to cancel, only to watch.
    #[default]
    Watching,
    Offered,
    /// Asked to, and yet to be answered.
    Asked,
    /// The device has taken over.
    Withdrawn,
    /// It was asked to as the device took over.
    TooLate,
}

impl Cancel {
    /// For a new update, or for one that is only watched with `follow`.
    pub(super) fn of(follow: Option<&Unsettled>) -> Self {
        Self {
            control: Control::default(),
            stage: if follow.is_some() {
                CancelStage::Watching
            } else {
                CancelStage::Offered
            },
        }
    }

    pub(super) fn control(&self) -> Control {
        self.control.clone()
    }

    pub(super) fn stage(&self) -> CancelStage {
        self.stage
    }

    pub(super) fn ask(&mut self) {
        if self.stage == CancelStage::Offered {
            self.stage = CancelStage::Asked;
            self.control.cancel();
        }
    }

    /// The CLI says it can't be cancelled any more.
    pub(super) fn withdraw(&mut self) {
        self.stage = match self.stage {
            CancelStage::Offered => CancelStage::Withdrawn,
            CancelStage::Asked => CancelStage::TooLate,
            stage => stage,
        };
    }
}

/// The input of the CLI that runs an update. It takes the end of it, when
/// this window goes, as a cancellation too.
#[derive(Clone, Default)]
pub(super) struct Control(std::sync::Arc<std::sync::Mutex<ControlInput>>);

#[derive(Default)]
struct ControlInput {
    asked: bool,
    input: Option<std::process::ChildStdin>,
}

impl Control {
    fn input(&self) -> std::sync::MutexGuard<'_, ControlInput> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Once the CLI has started, even when it was asked before.
    fn attach(&self, input: std::process::ChildStdin) {
        let mut control = self.input();
        control.input = Some(input);
        if control.asked {
            control.send();
        }
    }

    fn cancel(&self) {
        let mut control = self.input();
        control.asked = true;
        control.send();
    }
}

impl ControlInput {
    fn send(&mut self) {
        use std::io::Write;
        // One that has exited has already said how the update ended.
        if let Some(input) = &mut self.input {
            let _ = input.write_all(b"cancel\n");
        }
    }
}

#[derive(Debug)]
pub(super) enum RunStatus {
    /// The update's latest progress line.
    Running(String),
    Failed {
        error: String,
        /// What the device's own update said, such as the work it kept.
        report: Option<String>,
        /// How the update ended isn't known, or it is another's, still under
        /// way. Trying again then looks rather than starting one.
        unsettled: Option<Unsettled>,
    },
}

impl RunStatus {
    /// The update to look for, rather than start, when tried again.
    pub(super) fn unsettled(&self) -> Option<&Unsettled> {
        match self {
            Self::Failed { unsettled, .. } => unsettled.as_ref(),
            Self::Running(_) => None,
        }
    }
}

impl From<Failure> for RunStatus {
    fn from(failure: Failure) -> Self {
        let Failure {
            error,
            report,
            unsettled,
        } = failure;
        Self::Failed {
            error,
            report,
            unsettled,
        }
    }
}

#[derive(Clone, Debug)]
pub enum Action {
    /// Opening `device` failed for want of `need`.
    Offer {
        device: String,
        need: Need,
        blocked: Option<Blocked>,
        replace: bool,
        /// The computer whose row was pressed, when one was.
        computer: Option<ElsewhereComputer>,
    },
    /// This window's device runs this older release, which this computer can
    /// update, or names the command that does.
    Behind(String, Option<Blocked>),
    Start(String),
    Progress(String),
    Cancel,
    /// The update can't be cancelled any more.
    Committed,
    /// It was cancelled, which this says.
    Cancelled(String),
    Finished(Result<Success, Failure>),
    /// The computer the offer was for isn't known to be the one its name
    /// opens now, in a sentence. Nothing was sent to it.
    Moved(String),
    Dismiss,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Success {
    /// Whether the device already had a compatible cagents.
    pub(super) unchanged: bool,
    /// Something the person should act on, such as an executable SSH
    /// commands cannot find.
    pub(super) note: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub(super) error: String,
    pub(super) report: Option<String>,
    pub(super) unsettled: Option<Unsettled>,
}

/// An update on the device whose end the CLI couldn't tell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unsettled {
    /// The device couldn't be asked; otherwise it said it is still updating.
    pub(super) lost: bool,
    /// The update on the device's record before this one.
    pub(super) before: Option<String>,
}

/// What the strip is about: the device, what it needs, and whether a failed
/// switch raised it.
struct Subject<'a> {
    device: &'a str,
    need: Need,
    blocked: Option<&'a Blocked>,
    offer: bool,
}

impl Cagents {
    pub(super) fn device_window_opened(&mut self, device: &str) {
        if let Some(offer) = self
            .device_update_ui
            .offer
            .as_mut()
            .filter(|offer| offer.device == device)
        {
            offer.retry_replace = None;
        }
    }

    fn device_update_subject(&self) -> Option<Subject<'_>> {
        let state = &self.device_update_ui;
        if let Some(offer) = &state.offer {
            return Some(Subject {
                device: &offer.device,
                need: offer.need.clone(),
                blocked: offer.blocked.as_ref(),
                offer: true,
            });
        }
        let device = crate::device::selected()?;
        // A device window's update outlives the health it started from: the
        // daemon is briefly unreachable while it is handed over, and stays so
        // when the link was lost before the update was seen to end.
        if let Some(run) = state.run.as_ref().filter(|run| {
            run.device == device.name
                && (matches!(run.status, RunStatus::Running(_))
                    || run.status.unsettled().is_some()
                        && self.daemon_health_ui.health.unavailable())
        }) {
            return Some(Subject {
                device: &device.name,
                need: run.need.clone(),
                blocked: None,
                offer: false,
            });
        }
        match self.daemon_health_ui.health {
            crate::daemon_health::State::Incompatible { actual, .. } => Some(Subject {
                device: &device.name,
                need: Need::of_protocol(actual),
                blocked: None,
                offer: false,
            }),
            crate::daemon_health::State::Responsive if !state.release.dismissed => {
                state.release.older.as_ref().map(|version| Subject {
                    device: &device.name,
                    need: Need::Behind(version.clone()),
                    blocked: state.release.blocked.as_ref(),
                    offer: false,
                })
            }
            _ => None,
        }
    }

    /// Asks a device window's daemon, each time it comes to answer, which
    /// release it runs: one this window can use may still lack what it offers.
    /// An offer already made no longer holds once it answers anew.
    pub(super) fn check_device_release(&mut self) -> Task<Message> {
        let release = &mut self.device_update_ui.release;
        if self.daemon_health_ui.health.unavailable() {
            release.asked = false;
            return Task::none();
        }
        if std::mem::replace(&mut release.asked, true) {
            return Task::none();
        }
        // It may have been updated while it was away, or from elsewhere.
        self.device_ui.statuses.answers_anew();
        if !crate::device::is_remote() {
            return Task::none();
        }
        release.older = None;
        cosmic::iced::Task::future(read_release()).and_then(|(version, blocked)| {
            Task::done(cosmic::Action::App(Message::DeviceUpdate(Action::Behind(
                version, blocked,
            ))))
        })
    }

    /// Asks again: another daemon took the place of the one that answered.
    pub(super) fn recheck_device_release(&mut self) -> Task<Message> {
        self.device_update_ui.release.asked = false;
        self.check_device_release()
    }

    /// Reaches this window's own device once it was updated, starting its
    /// daemon if none runs: the window's readers don't start one that they
    /// last found incompatible.
    fn reconnect_updated_device(&self, device: &str) -> Task<Message> {
        if !self.updated_device_awaits_start(device) {
            return Task::none();
        }
        cosmic::iced::Task::future(async {
            let connected = tokio::task::spawn_blocking(|| {
                crate::terminal::connect_ready_daemon_for_explicit_action().map(drop)
            })
            .await;
            if let Ok(Err(error)) = connected {
                tracing::warn!(%error, "could not reach the updated device");
            }
        })
        .discard()
    }

    fn updated_device_awaits_start(&self, device: &str) -> bool {
        matches!(
            self.daemon_health_ui.health,
            crate::daemon_health::State::Incompatible { .. }
        ) && crate::device::selected().is_some_and(|selected| selected.name == device)
    }

    fn device_update_running(&self) -> Option<&str> {
        self.device_update_ui
            .run
            .as_ref()
            .filter(|run| matches!(run.status, RunStatus::Running(_)))
            .map(|run| run.device.as_str())
    }

    /// Whether the strip stands in for the daemon health banner: it explains
    /// this window's own daemon, rather than a device it failed to open.
    pub(super) fn device_update_replaces_health(&self) -> bool {
        self.device_update_subject()
            .is_some_and(|subject| !subject.offer)
    }

    pub(super) fn update_device_update(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Offer {
                device,
                need,
                blocked,
                replace,
                computer,
            } => {
                let running = self.device_update_running().map(str::to_owned);
                if let Some(running) = running.as_ref().filter(|running| **running != device) {
                    // One update at a time; the strip keeps following it.
                    self.status = Some(TransientNotice::warning(
                        Raised::Asked,
                        format!(
                            "Couldn't open {device}. Try again once {running} has finished updating."
                        ),
                    ));
                    return Task::none();
                }
                let state = &mut self.device_update_ui;
                if running.is_none() {
                    state.run = None;
                }
                state.offer = Some(Offer {
                    device,
                    need,
                    blocked,
                    retry_replace: Some(replace),
                    computer,
                });
                Task::none()
            }
            Action::Behind(version, blocked) => {
                let release = &mut self.device_update_ui.release;
                release.older = Some(version);
                release.blocked = blocked;
                Task::none()
            }
            Action::Start(device) => {
                if self.device_update_running().is_some() {
                    return Task::none();
                }
                let Some(subject) = self
                    .device_update_subject()
                    .filter(|subject| subject.device == device)
                else {
                    return Task::none();
                };
                if !subject.need.sendable() || subject.blocked.is_some() {
                    return Task::none();
                }
                let need = subject.need;
                let computer = self
                    .device_update_ui
                    .offer
                    .as_ref()
                    .and_then(|offer| offer.computer.clone());
                let follow = self
                    .device_update_ui
                    .run
                    .as_ref()
                    .filter(|run| run.device == device)
                    .and_then(|run| run.status.unsettled().cloned());
                let cancel = Cancel::of(follow.as_ref());
                let control = cancel.control();
                self.device_update_ui.run = Some(Run {
                    device: device.clone(),
                    need,
                    status: RunStatus::Running(format!("Checking {device}…")),
                    cancel,
                });
                let update = move || {
                    Task::stream(
                        run_update(device.clone(), follow.clone(), control.clone()).map(|event| {
                            cosmic::Action::App(Message::DeviceUpdate(match event {
                                Event::Line(line) => Action::Progress(line),
                                Event::Committed => Action::Committed,
                                Event::Cancelled(message) => Action::Cancelled(message),
                                Event::Finished(result) => Action::Finished(result),
                            }))
                        }),
                    )
                };
                let Some(computer) = computer else {
                    return update();
                };
                // The offer may have waited while the name was given to
                // another computer, which nobody offered to change.
                cosmic::iced::Task::future(async move {
                    tokio::task::spawn_blocking(move || device_ui::still_opens(&computer))
                        .await
                        .unwrap_or_else(|error| Err(error.to_string()))
                })
                .then(move |still| match still {
                    Ok(_) => update(),
                    Err(reason) => Task::done(cosmic::Action::App(Message::DeviceUpdate(
                        Action::Moved(reason),
                    ))),
                })
            }
            Action::Progress(line) => {
                if let Some(Run {
                    status: RunStatus::Running(latest),
                    ..
                }) = &mut self.device_update_ui.run
                {
                    *latest = line;
                }
                Task::none()
            }
            Action::Cancel => {
                if let Some(run) = &mut self.device_update_ui.run {
                    run.cancel.ask();
                }
                Task::none()
            }
            Action::Committed => {
                if let Some(run) = &mut self.device_update_ui.run {
                    run.cancel.withdraw();
                }
                Task::none()
            }
            Action::Cancelled(message) => {
                // What was offered still is.
                if self.device_update_running().is_some() {
                    self.device_update_ui.run = None;
                    self.status = Some(TransientNotice::success(Raised::Asked, message));
                }
                Task::none()
            }
            Action::Finished(result) => {
                let state = &mut self.device_update_ui;
                let Some(run) = state
                    .run
                    .take_if(|run| matches!(run.status, RunStatus::Running(_)))
                else {
                    return Task::none();
                };
                match result {
                    Ok(Success { unchanged, note }) => {
                        state.release.older = None;
                        // Its new cagents may answer what the old one couldn't.
                        let reread = Task::batch([
                            self.device_updated_github(),
                            self.reconnect_updated_device(&run.device),
                            self.device_updated_statuses(&run.device),
                        ]);
                        let summary = if unchanged {
                            format!(
                                "{} already had a cagents this computer can use.",
                                run.device
                            )
                        } else {
                            format!("{} now has cagents {}.", run.device, crate::version())
                        };
                        self.status = Some(match note {
                            Some(note) => {
                                TransientNotice::warning(Raised::Asked, format!("{summary} {note}"))
                            }
                            None => TransientNotice::success(Raised::Asked, summary),
                        });
                        // A device window reconnects on its own once the
                        // daemon answers; a failed open is tried again.
                        let Some(offer) = self
                            .device_update_ui
                            .offer
                            .take_if(|offer| offer.device == run.device)
                        else {
                            return reread;
                        };
                        let Some(replace) = offer.retry_replace else {
                            return reread;
                        };
                        let Some(index) = self
                            .device_ui
                            .devices
                            .iter()
                            .position(|name| *name == offer.device)
                        else {
                            return reread;
                        };
                        self.report_status_notice();
                        let reopen = self.update_device(if replace {
                            device_ui::Action::Device(index)
                        } else {
                            device_ui::Action::OpenDeviceWindow(index)
                        });
                        Task::batch([reread, reopen])
                    }
                    Err(failure) => {
                        self.device_update_ui.run = Some(Run {
                            status: failure.into(),
                            cancel: Cancel::default(),
                            ..run
                        });
                        Task::none()
                    }
                }
            }
            Action::Moved(reason) => {
                let state = &mut self.device_update_ui;
                state.run = None;
                state.offer = None;
                self.status = Some(TransientNotice::warning(Raised::Asked, reason));
                // Its rows go too.
                self.device_mirrors.relist();
                Task::none()
            }
            Action::Dismiss => {
                if self.device_update_running().is_some() {
                    return Task::none();
                }
                let state = &mut self.device_update_ui;
                // Closing one offer leaves the other to be seen.
                if state.offer.take().is_none() {
                    state.release.dismissed = true;
                }
                state.run = None;
                Task::none()
            }
        }
    }

    /// The strip for a device whose cagents this computer cannot use, or
    /// nothing.
    pub(super) fn device_update_banner(&self) -> Option<Element<'_, Message>> {
        let subject = self.device_update_subject()?;
        let device = subject.device;
        let run = self
            .device_update_ui
            .run
            .as_ref()
            .filter(|run| run.device == device);
        let status = run.map(|run| &run.status);
        let enabled = !self.modal_is_open();
        let running = matches!(status, Some(RunStatus::Running(_)));
        Some(strip(
            device,
            &subject.need,
            subject.blocked,
            status,
            (enabled && self.device_update_running().is_none())
                .then(|| Message::DeviceUpdate(Action::Start(device.to_owned()))),
            ((subject.offer || matches!(subject.need, Need::Behind(_))) && !running)
                .then_some(enabled.then_some(Message::DeviceUpdate(Action::Dismiss))),
            (
                run.map_or(CancelStage::Watching, |run| run.cancel.stage()),
                enabled.then_some(Message::DeviceUpdate(Action::Cancel)),
            ),
        ))
    }
}

/// Says which side is older, or that `device` has no cagents, and offers to
/// send this computer's there: `start` begins it, and `dismiss`, when given,
/// adds a close button (enabled when it holds a message). `status` follows
/// the update once it has started, and `cancel` cancels it for as long as the
/// stage beside it says it can be. A window's strip and the screen a device
/// window shows when it cannot reopen both show this.
pub(super) fn strip<'a, M: Clone + 'static>(
    device: &str,
    need: &Need,
    blocked: Option<&Blocked>,
    status: Option<&RunStatus>,
    start: Option<M>,
    dismiss: Option<Option<M>>,
    (cancelling, cancel): (CancelStage, Option<M>),
) -> Element<'a, M> {
    let ours = crate::terminal_ipc::PROTOCOL_VERSION;
    let installing = *need == Need::Install;
    let sendable = need.sendable() && blocked.is_none();
    let running = matches!(status, Some(RunStatus::Running(_)));
    let (heading, detail): (String, Option<String>) = match (status, need) {
        (Some(RunStatus::Running(line)), _) => (
            if installing {
                format!("Installing cagents on {device}")
            } else {
                format!("Updating {device}")
            },
            Some(line.clone()),
        ),
        (
            Some(RunStatus::Failed {
                unsettled: Some(unsettled),
                ..
            }),
            _,
        ) => {
            if unsettled.lost {
                (
                    format!("Lost the connection to {device}"),
                    Some(
                        "It isn’t known whether the update finished. It may still be updating."
                            .to_owned(),
                    ),
                )
            } else {
                (
                    format!("{device} is already being updated"),
                    Some("Check again to see how that update ends.".to_owned()),
                )
            }
        }
        (Some(RunStatus::Failed { error, .. }), _) => (
            if installing {
                format!("Could not install cagents on {device}")
            } else {
                format!("Could not update {device}")
            },
            Some(error.clone()),
        ),
        (None, Need::Install) => (
            format!("{device} doesn't have cagents yet"),
            Some("Install this computer's version there over SSH to connect.".to_owned()),
        ),
        (None, Need::Update(actual)) => (
            match actual {
                Some(actual) => format!(
                    "{device} runs an older cagents (protocol {actual}) than this computer (protocol {ours})"
                ),
                None => format!("{device} runs an older cagents than this computer"),
            },
            Some("Update it to this computer's version to connect.".to_owned()),
        ),
        (None, Need::Behind(version)) => (
            format!(
                "{device} runs an older cagents ({version}) than this computer ({})",
                crate::version()
            ),
            Some(
                "It works as it is, but may lack what this version adds. Updating keeps its terminals running; turns in progress are interrupted and then resume."
                    .to_owned(),
            ),
        ),
        (None, Need::UpdateWhenStopped(actual)) => (
            format!(
                "{device} runs an older cagents (protocol {actual}) than this computer (protocol {ours})"
            ),
            Some(crate::device::offline_update_instructions(device)),
        ),
        (None, Need::Newer(actual)) => (
            format!(
                "{device} runs a newer cagents (protocol {actual}) than this computer (protocol {ours})"
            ),
            Some("Update cagents on this computer to connect to it.".to_owned()),
        ),
    };
    // What stops this computer sending its cagents replaces the advice to.
    let (detail, command) = match (status, blocked) {
        (None, Some(blocked)) if need.sendable() => {
            (Some(blocked.reason.clone()), blocked.command.clone())
        }
        _ => (detail, None),
    };
    let mut text = vec![design::heading(heading).into()];
    if let Some(detail) = detail {
        text.push(design::caption(detail).into());
    }
    // To be selected and copied.
    if let Some(command) = command {
        text.push(
            widget::selectable_text(command)
                .font(cosmic::iced::Font::MONOSPACE)
                .size(design::TEXT_CAPTION)
                .into(),
        );
    }
    if let Some(RunStatus::Failed {
        report: Some(report),
        unsettled: None,
        ..
    }) = status
    {
        text.push(design::caption(report.clone()).into());
    }
    if running {
        match cancelling {
            CancelStage::Withdrawn => {
                text.push(design::caption("This can’t be cancelled now.").into());
            }
            CancelStage::TooLate => text.push(
                design::caption(format!(
                    "Too late to cancel: {device} is already installing it."
                ))
                .into(),
            ),
            CancelStage::Watching | CancelStage::Offered | CancelStage::Asked => {}
        }
    }
    let mut row = widget::row::with_children(vec![
        widget::column::with_children(text)
            .spacing(space::XXS)
            .width(Length::Fill)
            .into(),
    ])
    .spacing(space::S)
    .align_y(Alignment::Center);
    if sendable {
        let offered = if installing {
            format!("Install on {device}")
        } else {
            format!("Update {device}")
        };
        let busy = if installing {
            "Installing…"
        } else {
            "Updating…"
        };
        let unsettled = status.and_then(RunStatus::unsettled).is_some();
        let failed = matches!(status, Some(RunStatus::Failed { .. }));
        row = row.push(
            crate::ui_controls::button::primary(offered)
                .instead("Check again", unsettled)
                .instead("Try again", failed)
                .instead(busy, running)
                .name(if unsettled {
                    format!("Check how the update of {device} ended")
                } else if installing {
                    format!("Install this computer's cagents on {device}")
                } else {
                    format!("Update {device} to this computer's cagents")
                })
                .on_press_maybe(start.filter(|_| !running)),
        );
    }
    if running && matches!(cancelling, CancelStage::Offered | CancelStage::Asked) {
        let asked = cancelling == CancelStage::Asked;
        row = row.push(
            crate::ui_controls::button::secondary("Cancel")
                .instead("Cancelling…", asked)
                .name(if asked {
                    format!("Cancelling the update of {device}")
                } else {
                    format!("Cancel the update of {device}")
                })
                .on_press_maybe(cancel.filter(|_| !asked)),
        );
    }
    // Nothing to dismiss while the update runs.
    if let Some(dismiss) = dismiss {
        row = row.push(
            crate::ui_controls::icon_button(Icon::Close, "Dismiss")
                .id(widget::Id::new("device-update.dismiss"))
                .name(format!("Dismiss the offer for {device}"))
                .on_press_maybe(dismiss),
        );
    }
    widget::container(row)
        .padding(space::M)
        .width(Length::Fill)
        .class(cosmic::theme::Container::Dialog(false))
        .into()
}

/// How often, and how many times, a device whose daemon has yet to start is
/// asked its release again. The window starts the daemon; this never does.
const RELEASE_RETRY: Duration = Duration::from_secs(10);
const RELEASE_ATTEMPTS: usize = 6;

/// The older release this window's device runs, when this computer can update
/// it or knows what to run there instead. One that never says, or can't be
/// updated, is offered nothing.
async fn read_release() -> Option<(String, Option<Blocked>)> {
    let version = served_release().await?;
    if !crate::device::provision::is_older_release(&version, crate::version()) {
        return None;
    }
    let device = crate::device::selected()?.name.as_str();
    let (_, output) = tokio::task::spawn_blocking(move || {
        device_ui::cli_json(&["device", "update", device, "--check"])
    })
    .await
    .ok()?
    .ok()?;
    let Checked { need, blocked, .. } = checked(&output)?;
    match need {
        Some(Need::Behind(version)) => Some((version, blocked)),
        _ => None,
    }
}

async fn served_release() -> Option<String> {
    for attempt in 0..RELEASE_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(RELEASE_RETRY).await;
        }
        let version = tokio::task::spawn_blocking(|| {
            let socket = crate::device::registry()
                .primary()
                .existing_socket_path()
                .ok()?;
            crate::control::ControlClient::connect(&socket)
                .ok()?
                .daemon_version()
                .ok()
        })
        .await;
        if let Ok(Some(version)) = version {
            return Some(version);
        }
    }
    None
}

pub(super) enum Event {
    Line(String),
    /// The update can't be cancelled any more.
    Committed,
    /// It was cancelled, which this says.
    Cancelled(String),
    Finished(Result<Success, Failure>),
}

/// The lines of the device's own update worth showing when it fails: what it
/// kept and why it stopped, without the progress before it.
const REPORT_LINES: usize = 12;

/// Runs the CLI's update, streaming its progress lines, then its result. With
/// `follow` it starts none, and finds out how that one ends. `control` can
/// cancel it.
pub(super) fn run_update(
    device: String,
    follow: Option<Unsettled>,
    control: Control,
) -> impl iced::futures::Stream<Item = Event> {
    let (sender, receiver) = async_channel::bounded(8);
    let spawned = std::thread::Builder::new()
        .name("device-update".into())
        .spawn(move || {
            let ended = update_device(&device, follow.as_ref(), &control, &sender);
            let _ =
                sender.send_blocking(ended.unwrap_or_else(|failure| Event::Finished(Err(failure))));
        });
    let failed = spawned.err().map(|error| {
        Event::Finished(Err(Failure {
            error: format!("Could not start the update: {error}"),
            report: None,
            unsettled: None,
        }))
    });
    receiver.chain(cosmic::iced::futures::stream::iter(failed))
}

/// The CLI's arguments for updating `device`, or for finding out how the
/// update to `follow` ends.
fn update_arguments<'a>(device: &'a str, follow: Option<&'a Unsettled>) -> Vec<&'a str> {
    let mut arguments = vec!["--json", "device", "update", device, "--controlled"];
    match follow {
        None => arguments.push("--yes"),
        Some(Unsettled { before, .. }) => {
            arguments.push("--follow");
            if let Some(before) = before {
                arguments.extend(["--before", before.as_str()]);
            }
        }
    }
    arguments
}

fn update_device(
    device: &str,
    follow: Option<&Unsettled>,
    control: &Control,
    sender: &async_channel::Sender<Event>,
) -> Result<Event, Failure> {
    use std::io::BufRead;
    let failure = |error: String| Failure {
        error,
        report: None,
        unsettled: None,
    };
    let executable = crate::companion::Product::Cli
        .beside_current()
        .map_err(|error| failure(error.to_string()))?;
    let mut child = crate::descriptor_limit::companion(executable)
        .args(update_arguments(device, follow))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|error| failure(format!("Could not start the update: {error}")))?;
    control.attach(child.stdin.take().expect("piped stdin"));
    let stdout = std::io::BufReader::new(child.stdout.take().expect("piped stdout"));
    // Its events and its result, read beside the progress so a full pipe can
    // never stall the update.
    let events = sender.clone();
    let result = std::thread::spawn(move || {
        read_result(stdout.lines().map_while(Result::ok), || {
            let _ = events.send_blocking(Event::Committed);
        })
    });
    let stderr = std::io::BufReader::new(child.stderr.take().expect("piped stderr"));
    let (report, failed) = read_progress(stderr.lines().map_while(Result::ok), |line| {
        let _ = sender.send_blocking(Event::Line(line));
    });
    let status = child
        .wait()
        .map_err(|error| failure(format!("The update did not finish: {error}")))?;
    let output = result.join().unwrap_or_default();
    // A failure's JSON comes on stderr, after the progress.
    let output = match failed {
        Some(failed) if !status.success() => failed,
        _ => output,
    };
    if status.success()
        && let Some(message) = cancelled(&output)
    {
        return Ok(Event::Cancelled(message));
    }
    outcome(status.success(), &output, report).map(|success| Event::Finished(Ok(success)))
}

/// Splits what the update wrote to stdout into its result, which is returned,
/// and the event before it that it can't be cancelled any more.
fn read_result(lines: impl Iterator<Item = String>, mut committed: impl FnMut()) -> String {
    let mut result = String::new();
    for line in lines {
        let event = serde_json::from_str::<serde_json::Value>(&line)
            .ok()
            .filter(|value| value["event"].is_string());
        match event {
            Some(event) if event["event"] == "cancel" && event["available"] == false => {
                committed();
            }
            Some(_) => {}
            None => result.push_str(&line),
        }
    }
    result
}

/// What to say when the CLI's result is that the update was cancelled.
fn cancelled(output: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(output).ok()?;
    let data = &value["data"];
    (data["state"] == "cancelled")
        .then(|| data["message"].as_str().unwrap_or("Update cancelled."))
        .map(str::to_owned)
}

/// Splits what the update wrote to stderr into its latest lines, each also
/// passed to `progress`, and the JSON a failure ends with. A window shows one
/// line, so what a line names beneath it is passed along with it.
fn read_progress(
    lines: impl Iterator<Item = String>,
    mut progress: impl FnMut(String),
) -> (Vec<String>, Option<String>) {
    let mut report = std::collections::VecDeque::with_capacity(REPORT_LINES);
    let mut failed = None;
    let mut list = String::new();
    for line in lines {
        // The device writes for a terminal, and a window has no such key.
        let line = line
            .find("Ctrl-C cancels")
            .map_or(line.as_str(), |hint| &line[..hint])
            .trim_end();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('{') {
            failed = Some(line.to_owned());
            continue;
        }
        if report.len() == REPORT_LINES {
            report.pop_front();
        }
        report.push_back(line.to_owned());
        match line.strip_prefix("  ") {
            Some(name) if !list.is_empty() => {
                list.push_str(if list.ends_with(':') { " " } else { ", " });
                list.push_str(name.trim_start());
                progress(list.clone());
            }
            _ => {
                list.clear();
                if line.ends_with(':') {
                    list.push_str(line);
                }
                progress(line.to_owned());
            }
        }
    }
    (report.into(), failed)
}

/// Reads the CLI's JSON result. On failure, its message is the error and the
/// device's own lines before it are the report, less the CLI's restatement
/// and its progress.
fn outcome(success: bool, output: &str, report: Vec<String>) -> Result<Success, Failure> {
    let value: Option<serde_json::Value> = serde_json::from_str(output).ok();
    if success && let Some(value) = value.filter(|value| value["ok"].as_bool() == Some(true)) {
        let data = &value["data"];
        return Ok(Success {
            unchanged: data["state"] == "compatible",
            note: note(data),
        });
    }
    let error = error_message(output)
        .unwrap_or_else(|| "The update stopped without saying why.".to_owned());
    let report: Vec<_> = report
        .into_iter()
        .filter(|line| !line.ends_with(error.as_str()) && !line.ends_with('…'))
        .filter(|line| !line.starts_with("Sending cagents "))
        .collect();
    Err(Failure {
        error,
        report: (!report.is_empty()).then(|| report.join("\n")),
        unsettled: unsettled(output),
    })
}

fn unsettled(output: &str) -> Option<Unsettled> {
    let value: serde_json::Value = serde_json::from_str(output).ok()?;
    let error = &value["error"];
    (error["kind"] == "device_update_unsettled").then(|| Unsettled {
        lost: error["details"]["lost"] == true,
        before: error["details"]["before"].as_str().map(str::to_owned),
    })
}

fn note(data: &serde_json::Value) -> Option<String> {
    data["note"]
        .as_str()
        .filter(|note| !note.is_empty())
        .map(str::to_owned)
}

/// What `device update --check` printed, when it inspected the device: what
/// the device needs, if anything, and what the person should act on.
pub(super) struct Checked {
    pub need: Option<Need>,
    /// Why this computer can't send its cagents there, when it can't.
    pub blocked: Option<Blocked>,
    pub note: Option<String>,
}

/// Reads what `device update --check` printed, or `None` when it could not
/// inspect the device.
pub(super) fn checked(output: &str) -> Option<Checked> {
    let value: serde_json::Value = serde_json::from_str(output).ok()?;
    if value["ok"].as_bool() != Some(true) {
        return None;
    }
    let data = &value["data"];
    let protocol = data["protocol"]
        .as_u64()
        .and_then(|protocol| u16::try_from(protocol).ok());
    let need = match data["state"].as_str()? {
        "install" => Some(Need::Install),
        "update" => Some(Need::Update(protocol)),
        "update_when_stopped" => Some(Need::UpdateWhenStopped(protocol?)),
        "newer" => Some(Need::Newer(protocol?)),
        // Usable, and only worth saying with a way to change it.
        "older" if data["blocked"].is_null() || data["install_command"].is_string() => {
            Some(Need::Behind(data["version"].as_str()?.to_owned()))
        }
        _ => None,
    };
    Some(Checked {
        need,
        blocked: data["blocked"].as_str().map(|reason| Blocked {
            reason: reason.to_owned(),
            command: data["install_command"].as_str().map(str::to_owned),
        }),
        note: note(data),
    })
}

/// The error message in `output`, the JSON a failed command printed.
pub(super) fn error_message(output: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(output).ok()?;
    value["error"]["message"]
        .as_str()
        .filter(|message| !message.is_empty())
        .map(str::to_owned)
}

pub(super) fn reachability(output: &str) -> Option<crate::device::Reachability> {
    let value: serde_json::Value = serde_json::from_str(output).ok()?;
    crate::device::Reachability::from_error_kind(value["error"]["kind"].as_str()?)
}

/// Whether `output`, the JSON a device command printed, is a protocol
/// mismatch, and the device's protocol if so.
pub(super) fn mismatch(output: &str) -> Option<u16> {
    let value: serde_json::Value = serde_json::from_str(output).ok()?;
    (value["error"]["kind"] == "device_incompatible")
        .then(|| value["error"]["details"]["protocol"].as_u64())
        .flatten()
        .and_then(|protocol| u16::try_from(protocol).ok())
}

#[cfg(test)]
mod tests;
