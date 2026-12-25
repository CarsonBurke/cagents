//! Bringing a device to this computer's cagents from the app: the strip that
//! says which side is older and offers **Update NAME**, which runs
//! `cagents device update NAME --yes` beside the app and reconnects when it
//! finishes. A device window shows it in place of its daemon health banner; a
//! window whose switch to a device failed on a mismatch shows it on its own.
//! See docs/devices.md#updating-a-device.

use super::*;
use cosmic::iced::futures::StreamExt;

#[derive(Default)]
pub(super) struct State {
    /// A device this window failed to open because of its cagents. A device
    /// window's own mismatch comes from its health instead.
    offer: Option<Offer>,
    run: Option<Run>,
    release: Release,
    /// An update under way on this window's device that this window didn't
    /// start, or no longer follows.
    under_way: Option<Waits>,
    /// Numbers the reads of it; an older one's answer means nothing.
    reads: u64,
}

struct Waits {
    update: UnderWay,
    /// The device is being asked to cancel it.
    cancelling: bool,
}

/// An update under way on a device, as it says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnderWay {
    id: String,
    version: String,
    phase: crate::update::UpdatePhase,
    /// What it waits for.
    message: String,
    /// Whether the device can be asked to cancel it.
    cancels: bool,
}

/// Whether this device window's daemon, which it can use, is worth updating.
#[derive(Default)]
struct Release {
    /// What was last asked about the daemon answering now.
    asked: Option<Question>,
    /// The older release it runs.
    older: Option<String>,
    /// What to do on the device instead, when this computer can't update it.
    blocked: Option<Blocked>,
    /// Dismissed for as long as this window is open.
    dismissed: bool,
}

/// What there is to ask about a device window's daemon as it answers now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Question {
    /// This window can use it: whether its release lacks what this one offers.
    Release,
    /// It speaks this older protocol: whether this computer can update it.
    Update(u16),
}

impl Question {
    fn of(health: &crate::daemon_health::State) -> Option<Self> {
        match health {
            crate::daemon_health::State::Responsive => Some(Self::Release),
            crate::daemon_health::State::Incompatible { actual, .. } => {
                matches!(Need::of_protocol(*actual), Need::Update(_))
                    .then_some(Self::Update(*actual))
            }
            _ => None,
        }
    }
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

    /// Whether the device updates a running cagents, whose turns it can
    /// interrupt or wait for.
    pub(super) fn finds_turns(&self) -> bool {
        matches!(self, Self::Update(_) | Self::Behind(_))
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
    /// The device waits for its chats before it installs the update.
    when_idle: bool,
    /// How the update failed while the device was being asked to cancel it.
    /// Whether that is why it failed is known once the device answers.
    failed: Option<Failure>,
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
    /// The device has taken over, and waits for its chats first.
    Waiting(Later),
}

/// Cancelling an update that waits on the device, which is asked to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Later {
    /// Its cagents can't be asked.
    Never,
    Offered,
    /// Asked, and yet to answer.
    Asked,
    /// It said that it does; the update has yet to end.
    Accepted,
}

/// How an update that failed ended.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Ended {
    /// The device cancelled it, as it was asked to.
    Cancelled,
    Failed(Failure),
}

/// Why a device that was asked to cancel its update didn't.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotCancelled {
    pub(super) message: String,
    /// It installs the update already.
    pub(super) too_late: bool,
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
            when_idle: false,
            failed: None,
        }
    }

    pub(super) fn when_idle(self, when_idle: bool) -> Self {
        Self { when_idle, ..self }
    }

    pub(super) fn control(&self) -> Control {
        self.control.clone()
    }

    pub(super) fn stage(&self) -> CancelStage {
        self.stage
    }

    /// Whether the device waits for its chats before it installs the update.
    pub(super) fn waits(&self) -> bool {
        matches!(self.stage, CancelStage::Waiting(_))
    }

    /// Cancels it, and returns whether the caller is to do that with
    /// [`cancel_there`].
    pub(super) fn ask(&mut self) -> bool {
        match self.stage {
            CancelStage::Offered => {
                self.stage = CancelStage::Asked;
                self.control.cancel();
                false
            }
            CancelStage::Waiting(Later::Offered) => {
                self.stage = CancelStage::Waiting(Later::Asked);
                true
            }
            _ => false,
        }
    }

    /// The CLI says it can't cancel the update any more, and whether the
    /// device can. Returns what [`Self::ask`] does, for a cancellation that
    /// came just too late for the CLI.
    pub(super) fn withdraw(&mut self, on_device: bool) -> bool {
        use CancelStage::{Asked, Offered, TooLate, Waiting, Watching, Withdrawn};
        let asked = self.stage == Asked;
        self.stage = match (self.stage, on_device) {
            (Asked, true) => Waiting(Later::Asked),
            (Offered | Watching | Withdrawn | Waiting(Later::Never), true) => {
                Waiting(Later::Offered)
            }
            (Offered | Asked, false) if self.when_idle => Waiting(Later::Never),
            (Offered | Waiting(Later::Offered), false) => Withdrawn,
            (Asked, false) => TooLate,
            (stage, _) => stage,
        };
        asked && on_device
    }

    /// The update failed. Returns how it ended, or nothing until the device
    /// has answered whether it cancelled it.
    pub(super) fn failed(&mut self, failure: Failure) -> Option<Ended> {
        match self.stage {
            CancelStage::Waiting(Later::Asked) => {
                self.failed = Some(failure);
                None
            }
            CancelStage::Waiting(Later::Accepted) => Some(Ended::Cancelled),
            _ => Some(Ended::Failed(failure)),
        }
    }

    /// The device answered. Returns how the update ended, if it has.
    pub(super) fn answered(&mut self, answer: &Result<(), NotCancelled>) -> Option<Ended> {
        if self.stage != CancelStage::Waiting(Later::Asked) {
            return None;
        }
        let failed = self.failed.take();
        match answer {
            Ok(()) => {
                self.stage = CancelStage::Waiting(Later::Accepted);
                failed.map(|_| Ended::Cancelled)
            }
            Err(refused) => {
                self.stage = if refused.too_late {
                    CancelStage::TooLate
                } else {
                    CancelStage::Waiting(Later::Offered)
                };
                failed.map(Ended::Failed)
            }
        }
    }
}

/// What to say once `device` has cancelled its update.
pub(super) fn cancelled_there(device: &str) -> String {
    format!("Cancelled the update of {device}. Nothing was installed.")
}

/// Has `device` cancel the update with the ID `job`, or without one the update
/// this computer handed over to it, which may only be starting there.
pub(super) async fn cancel_there(device: String, job: Option<String>) -> Result<(), NotCancelled> {
    let failed = |message| NotCancelled {
        message,
        too_late: false,
    };
    let (cancelled, output) = tokio::task::spawn_blocking(move || {
        let mut arguments = vec!["device", "update", device.as_str(), "--cancel"];
        match &job {
            Some(job) => arguments.extend(["--job", job.as_str()]),
            None => arguments.push("--starting"),
        }
        device_ui::cli_json(&arguments)
    })
    .await
    .map_err(|error| failed(error.to_string()))?
    .map_err(|error| failed(error.to_string()))?;
    if cancelled {
        Ok(())
    } else {
        Err(not_cancelled(&output))
    }
}

fn not_cancelled(output: &str) -> NotCancelled {
    let value: serde_json::Value = serde_json::from_str(output).unwrap_or_default();
    NotCancelled {
        message: error_message(output)
            .unwrap_or_else(|| "The update could not be cancelled.".to_owned()),
        too_late: value["error"]["kind"] == "device_update_too_late",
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
    },
    /// This window's device runs this older release, which this computer can
    /// update, or names the command that does.
    Behind(String, Option<Blocked>),
    /// This window's device runs a cagents it can't use, and this computer
    /// can't update it.
    Blocked(Blocked),
    Start(String),
    /// Start it, and have the device let its chats finish their turns first.
    StartWhenIdle(String),
    Progress(String),
    Cancel,
    /// The update can't be cancelled here any more, and whether the device
    /// can still be asked to.
    Committed(bool),
    /// The device answered whether it cancelled the update with this ID, or
    /// the one this window runs.
    CancelAnswered(Option<String>, Result<(), NotCancelled>),
    /// What the read numbered so found under way on this window's device,
    /// when it could be read.
    UnderWay(u64, Option<Option<UnderWay>>),
    /// It was cancelled, which this says.
    Cancelled(String),
    Finished(Result<Success, Failure>),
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
                blocked: state.release.blocked.as_ref(),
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

    /// Asks about a device window's cagents each time its daemon comes to
    /// answer, or to answer with one this window can't use. An offer already
    /// made no longer holds once it answers anew.
    pub(super) fn check_device_release(&mut self) -> Task<Message> {
        let asks = Question::of(&self.daemon_health_ui.health);
        let state = &mut self.device_update_ui;
        if std::mem::replace(&mut state.release.asked, asks) == asks || !crate::device::is_remote()
        {
            return Task::none();
        }
        state.under_way = None;
        state.reads += 1;
        let Some(asks) = asks else {
            return Task::none();
        };
        state.release.older = None;
        state.release.blocked = None;
        // One that already runs this version waits for no update to it.
        let under_way = self.read_under_way(Duration::ZERO, asks == Question::Release);
        let release = cosmic::iced::Task::future(async move {
            match asks {
                Question::Release => read_release()
                    .await
                    .map(|(version, blocked)| Action::Behind(version, blocked)),
                Question::Update(_) => {
                    let Checked { need, blocked, .. } = check_update().await?;
                    matches!(need, Some(Need::Update(_)))
                        .then_some(blocked)
                        .flatten()
                        .map(Action::Blocked)
                }
            }
        })
        .and_then(|action| Task::done(cosmic::Action::App(Message::DeviceUpdate(action))));
        Task::batch([under_way, release])
    }

    /// Reads which update this window's device is going through, `after` a
    /// while. With `unless_current` it doesn't ask one on this version.
    fn read_under_way(&mut self, after: Duration, unless_current: bool) -> Task<Message> {
        self.device_update_ui.reads += 1;
        let read = self.device_update_ui.reads;
        cosmic::task::future(async move {
            tokio::time::sleep(after).await;
            let found = if unless_current
                && served_release()
                    .await
                    .is_none_or(|version| version == crate::version())
            {
                Some(None)
            } else {
                under_way().await
            };
            Message::DeviceUpdate(Action::UnderWay(read, found))
        })
    }

    /// The update to show as waiting on this window's device, beside the
    /// device's name. One this window runs is shown as that.
    fn waiting_update(&self) -> Option<(&'static str, &Waits)> {
        use crate::daemon_health::State;
        use crate::update::UpdatePhase;
        let state = &self.device_update_ui;
        let waits = state
            .under_way
            .as_ref()
            .filter(|waits| waits.update.phase == UpdatePhase::WaitingForIdle)?;
        let answers = matches!(
            self.daemon_health_ui.health,
            State::Responsive | State::Incompatible { .. }
        );
        if !answers || state.offer.is_some() || self.device_update_running().is_some() {
            return None;
        }
        Some((crate::device::selected()?.name.as_str(), waits))
    }

    fn cancel_device_update(&self, device: String, job: Option<String>) -> Task<Message> {
        cosmic::task::future(async move {
            let answer = cancel_there(device, job.clone()).await;
            Message::DeviceUpdate(Action::CancelAnswered(job, answer))
        })
    }

    /// Has the device cancel the update this window runs, when `asks` says so.
    fn cancel_device_run(&mut self, asks: impl FnOnce(&mut Cancel) -> bool) -> Task<Message> {
        let Some(run) = &mut self.device_update_ui.run else {
            return Task::none();
        };
        if !asks(&mut run.cancel) {
            return Task::none();
        }
        let device = run.device.clone();
        self.cancel_device_update(device, None)
    }

    /// Shows how `run` ended, or that it is still being cancelled.
    fn end_device_update(&mut self, run: Run, ended: Option<Ended>) {
        self.device_update_ui.run = match ended {
            None => Some(run),
            // What was offered still is.
            Some(Ended::Cancelled) => {
                self.status = Some(TransientNotice::success(
                    Raised::Asked,
                    cancelled_there(&run.device),
                ));
                None
            }
            Some(Ended::Failed(failure)) => Some(Run {
                status: failure.into(),
                cancel: Cancel::default(),
                ..run
            }),
        };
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
        self.waiting_update().is_some()
            || self
                .device_update_subject()
                .is_some_and(|subject| !subject.offer)
    }

    fn start_device_update(&mut self, device: String, when_idle: bool) -> Task<Message> {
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
        if when_idle && !need.finds_turns() {
            return Task::none();
        }
        let follow = self
            .device_update_ui
            .run
            .as_ref()
            .filter(|run| run.device == device)
            .and_then(|run| run.status.unsettled().cloned());
        let cancel = Cancel::of(follow.as_ref()).when_idle(when_idle);
        let control = cancel.control();
        self.device_update_ui.run = Some(Run {
            device: device.clone(),
            need,
            status: RunStatus::Running(format!("Checking {device}…")),
            cancel,
        });
        Task::stream(run_update(device, follow, when_idle, control).map(|event| {
            cosmic::Action::App(Message::DeviceUpdate(match event {
                Event::Line(line) => Action::Progress(line),
                Event::Committed(on_device) => Action::Committed(on_device),
                Event::Cancelled(message) => Action::Cancelled(message),
                Event::Finished(result) => Action::Finished(result),
            }))
        }))
    }

    pub(super) fn update_device_update(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Offer {
                device,
                need,
                blocked,
                replace,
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
                });
                Task::none()
            }
            // Each answers what was asked of the health it is shown in, which
            // may have changed since; it is then asked anew.
            Action::Behind(version, blocked) => {
                if !self.daemon_health_ui.health.unavailable() {
                    let release = &mut self.device_update_ui.release;
                    release.older = Some(version);
                    release.blocked = blocked;
                }
                Task::none()
            }
            Action::Blocked(blocked) => {
                if matches!(
                    self.daemon_health_ui.health,
                    crate::daemon_health::State::Incompatible { .. }
                ) {
                    self.device_update_ui.release.blocked = Some(blocked);
                }
                Task::none()
            }
            Action::Start(device) => self.start_device_update(device, false),
            Action::StartWhenIdle(device) => self.start_device_update(device, true),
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
                if let Some((device, _)) = self.waiting_update() {
                    let Some(waits) = self
                        .device_update_ui
                        .under_way
                        .as_mut()
                        .filter(|waits| waits.update.cancels && !waits.cancelling)
                    else {
                        return Task::none();
                    };
                    waits.cancelling = true;
                    let job = waits.update.id.clone();
                    return self.cancel_device_update(device.to_owned(), Some(job));
                }
                self.cancel_device_run(Cancel::ask)
            }
            Action::Committed(on_device) => {
                self.cancel_device_run(|cancel| cancel.withdraw(on_device))
            }
            Action::CancelAnswered(job, answer) => {
                // That it is too late, the strip says of one it follows.
                let refused = answer
                    .as_ref()
                    .err()
                    .filter(|refused| job.is_some() || !refused.too_late)
                    .map(|refused| refused.message.clone());
                let reread = if let Some(job) = job {
                    let state = &mut self.device_update_ui;
                    // Another update, or none, is under way by now.
                    let Some(waits) = state
                        .under_way
                        .as_mut()
                        .filter(|waits| waits.cancelling && waits.update.id == job)
                    else {
                        return Task::none();
                    };
                    if answer.is_ok() {
                        state.under_way = None;
                        state.reads += 1;
                        if let Some(device) = crate::device::selected() {
                            self.status = Some(TransientNotice::success(
                                Raised::Asked,
                                cancelled_there(&device.name),
                            ));
                        }
                        Task::none()
                    } else {
                        waits.cancelling = false;
                        self.read_under_way(Duration::ZERO, false)
                    }
                } else {
                    let Some(mut run) = self.device_update_ui.run.take() else {
                        return Task::none();
                    };
                    let ended = run.cancel.answered(&answer);
                    self.end_device_update(run, ended);
                    Task::none()
                };
                if let Some(refused) = refused {
                    self.status = Some(TransientNotice::warning(Raised::Asked, refused));
                }
                reread
            }
            Action::UnderWay(read, found) => {
                let state = &mut self.device_update_ui;
                if read != state.reads {
                    return Task::none();
                }
                if let Some(found) = found {
                    let cancelling = state
                        .under_way
                        .as_ref()
                        .filter(|waits| waits.cancelling)
                        .map(|waits| waits.update.id.clone());
                    state.under_way = found.map(|update| Waits {
                        cancelling: cancelling.as_deref() == Some(update.id.as_str()),
                        update,
                    });
                } else if state
                    .under_way
                    .as_ref()
                    .is_some_and(|waits| waits.cancelling)
                {
                    // The device's answer settles it, or has it read again.
                    return Task::none();
                } else {
                    // It may have ended since, so nothing more is said of it.
                    state.under_way = None;
                }
                if state.under_way.is_some() {
                    self.read_under_way(UNDER_WAY_EVERY, false)
                } else {
                    Task::none()
                }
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
                let Some(mut run) = state
                    .run
                    .take_if(|run| matches!(run.status, RunStatus::Running(_)))
                else {
                    return Task::none();
                };
                match result {
                    Ok(Success { unchanged, note }) => {
                        state.release.older = None;
                        // Its new cagents may answer what the old one couldn't.
                        let reread = self.device_updated_github();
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
                        let ended = run.cancel.failed(failure);
                        self.end_device_update(run, ended);
                        Task::none()
                    }
                }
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
        if let Some((device, waits)) = self.waiting_update() {
            return Some(waiting_strip(
                device,
                waits,
                (!self.modal_is_open()).then_some(Message::DeviceUpdate(Action::Cancel)),
            ));
        }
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
        let startable = enabled && self.device_update_running().is_none();
        Some(strip(
            device,
            &subject.need,
            subject.blocked,
            status,
            Start {
                now: startable.then(|| Message::DeviceUpdate(Action::Start(device.to_owned()))),
                when_idle: subject.need.finds_turns().then(|| {
                    startable
                        .then(|| Message::DeviceUpdate(Action::StartWhenIdle(device.to_owned())))
                }),
                beneath: false,
            },
            ((subject.offer || matches!(subject.need, Need::Behind(_))) && !running)
                .then_some(enabled.then_some(Message::DeviceUpdate(Action::Dismiss))),
            (
                run.map_or(CancelStage::Watching, |run| run.cancel.stage()),
                enabled.then_some(Message::DeviceUpdate(Action::Cancel)),
            ),
        ))
    }
}

/// How a [`strip`] begins the update.
pub(super) struct Start<M> {
    pub now: Option<M>,
    /// When given, adds a button for an update that waits for the device's
    /// chats, enabled when it holds a message.
    pub when_idle: Option<Option<M>>,
    /// Whether two buttons go beneath the text, where they would leave too
    /// little room beside it.
    pub beneath: bool,
}

/// Says that an update waits on `device`, which this window doesn't follow,
/// and offers to cancel it with `cancel`.
fn waiting_strip<'a>(
    device: &str,
    Waits { update, cancelling }: &Waits,
    cancel: Option<Message>,
) -> Element<'a, Message> {
    let heading = format!("{device} waits to update to cagents {}", update.version);
    let mut detail = format!(
        "{}. New messages to its chats are sent after the update.",
        update.message.trim_end_matches('.')
    );
    if !update.cancels {
        detail.push_str(" It can’t be cancelled from here.");
    }
    let text = widget::column::with_children(vec![
        design::heading(heading).into(),
        design::caption(detail).into(),
    ])
    .spacing(space::XXS)
    .width(Length::Fill);
    let button = update.cancels.then(|| {
        crate::ui_controls::button::secondary("Cancel update")
            .instead("Cancelling…", *cancelling)
            .id(widget::Id::new("device-update.cancel-waiting"))
            .name(if *cancelling {
                format!("Cancelling the update of {device}")
            } else {
                format!("Cancel the update of {device}")
            })
            .on_press_maybe(cancel.filter(|_| !cancelling))
            .into()
    });
    widget::container(
        widget::row::with_children(vec![text.into()])
            .extend(button)
            .spacing(space::S)
            .align_y(Alignment::Center),
    )
    .padding(space::M)
    .width(Length::Fill)
    .class(cosmic::theme::Container::Dialog(false))
    .into()
}

/// Says which side is older, or that `device` has no cagents, and offers to
/// send this computer's there, which `start` begins. `dismiss`, when given,
/// adds a close button (enabled when it holds a message). `status` follows the
/// update once it has started, and `cancel` cancels it
/// for as long as the stage beside it says it can be. A window's strip and the
/// screen a device window shows when it cannot reopen both show this.
pub(super) fn strip<'a, M: Clone + 'static>(
    device: &str,
    need: &Need,
    blocked: Option<&Blocked>,
    status: Option<&RunStatus>,
    start: Start<M>,
    dismiss: Option<Option<M>>,
    (cancelling, cancel): (CancelStage, Option<M>),
) -> Element<'a, M> {
    let Start {
        now: start,
        when_idle,
        beneath,
    } = start;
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
                "It works as it is, but may lack what this version adds. Updating keeps its terminals running."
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
        // One pressed before this was known fails for the same reason.
        (
            None
            | Some(RunStatus::Failed {
                unsettled: None, ..
            }),
            Some(blocked),
        ) if need.sendable() => {
            (Some(blocked.reason.clone()), blocked.command.clone())
        }
        (None, None) if when_idle.is_some() => (
            detail.map(|detail| {
                format!(
                    "{detail} Updating now interrupts turns in progress, which then resume. Updating when idle waits up to 2 hours for them to finish and holds new messages until then."
                )
            }),
            None,
        ),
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
    let mut buttons: Vec<Element<'a, M>> = Vec::new();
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
            // What it says meanwhile names the chats, and that it installs. This
            // holds for both.
            CancelStage::Waiting(later) => text.push(
                design::caption(format!(
                    "{device} waits up to 2 hours for its chats, then installs the update, also with this window closed. If they take longer, nothing is installed. If the connection is lost, it may also stop when a change there needs a new answer.{}",
                    if later == Later::Never {
                        " It can’t be cancelled from here."
                    } else {
                        ""
                    }
                ))
                .into(),
            ),
            CancelStage::Watching | CancelStage::Offered | CancelStage::Asked => {}
        }
    }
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
        // Trying again is the same choice; only what is under way has none.
        let when_idle = when_idle.filter(|_| !running && !unsettled);
        let chooses = when_idle.is_some();
        if let Some(when_idle) = when_idle {
            buttons.push(
                crate::ui_controls::button::secondary("Update when idle")
                    .id(widget::Id::new("device-update.when-idle"))
                    .name(format!(
                        "Update {device} to this computer's cagents once its chats finish their turns"
                    ))
                    .on_press_maybe(when_idle)
                    .into(),
            );
        }
        buttons.push(
            crate::ui_controls::button::primary(offered)
                .instead("Check again", unsettled)
                .instead("Update now", chooses)
                .instead("Try again", failed && !chooses)
                .instead(busy, running)
                .name(if unsettled {
                    format!("Check how the update of {device} ended")
                } else if installing {
                    format!("Install this computer's cagents on {device}")
                } else {
                    format!("Update {device} to this computer's cagents")
                })
                .on_press_maybe(start.filter(|_| !running))
                .into(),
        );
    }
    let asked = matches!(
        cancelling,
        CancelStage::Asked | CancelStage::Waiting(Later::Asked | Later::Accepted)
    );
    let offered = matches!(
        cancelling,
        CancelStage::Offered | CancelStage::Waiting(Later::Offered)
    );
    if running && (asked || offered) {
        buttons.push(
            crate::ui_controls::button::secondary("Cancel")
                .instead("Cancelling…", asked)
                .name(if asked {
                    format!("Cancelling the update of {device}")
                } else {
                    format!("Cancel the update of {device}")
                })
                .on_press_maybe(cancel.filter(|_| !asked))
                .into(),
        );
    }
    if beneath && buttons.len() > 1 {
        text.push(
            widget::container(
                widget::row::with_children(std::mem::take(&mut buttons)).spacing(space::S),
            )
            .padding([space::XS, 0.0, 0.0, 0.0])
            .into(),
        );
    }
    let mut row = widget::row::with_children(vec![
        widget::column::with_children(text)
            .spacing(space::XXS)
            .width(Length::Fill)
            .into(),
    ])
    .extend(buttons)
    .spacing(space::S)
    .align_y(Alignment::Center);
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
    let Checked { need, blocked, .. } = check_update().await?;
    match need {
        Some(Need::Behind(version)) => Some((version, blocked)),
        _ => None,
    }
}

/// What an update of this window's device would do, when it can be told.
async fn check_update() -> Option<Checked> {
    let device = crate::device::selected()?.name.as_str();
    let (_, output) = tokio::task::spawn_blocking(move || {
        device_ui::cli_json(&["device", "update", device, "--check"])
    })
    .await
    .ok()?
    .ok()?;
    checked(&output)
}

/// How often an update that waits on this window's device is read again,
/// through the connection the windows share.
const UNDER_WAY_EVERY: Duration = Duration::from_secs(2 * 60);

/// The update this window's device is going through, when that can be read.
async fn under_way() -> Option<Option<UnderWay>> {
    let device = crate::device::selected()?.name.as_str();
    let (read, output) = tokio::task::spawn_blocking(move || {
        device_ui::cli_json(&["device", "update", device, "--under-way"])
    })
    .await
    .ok()?
    .ok()?;
    read.then(|| read_under_way_output(&output)).flatten()
}

fn read_under_way_output(output: &str) -> Option<Option<UnderWay>> {
    let value: serde_json::Value = serde_json::from_str(output).ok()?;
    let update = value["data"].get("under_way")?;
    if update.is_null() {
        return Some(None);
    }
    let text = |field: &str| update[field].as_str().map(str::to_owned);
    Some(Some(UnderWay {
        id: text("id")?,
        version: text("version")?,
        phase: serde_json::from_value(update["phase"].clone()).ok()?,
        message: text("message")?,
        cancels: update["cancels"] == true,
    }))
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
    /// The CLI can't cancel the update any more, and whether the device can
    /// still be asked to.
    Committed(bool),
    /// It was cancelled, which this says.
    Cancelled(String),
    Finished(Result<Success, Failure>),
}

/// The lines of the device's own update worth showing when it fails: what it
/// kept and why it stopped, without the progress before it.
const REPORT_LINES: usize = 12;

/// Runs the CLI's update, streaming its progress lines, then its result. With
/// `follow` it starts none, and finds out how that one ends. With `when_idle`
/// the device lets its chats finish their turns first. `control` can cancel it.
pub(super) fn run_update(
    device: String,
    follow: Option<Unsettled>,
    when_idle: bool,
    control: Control,
) -> impl iced::futures::Stream<Item = Event> {
    let (sender, receiver) = async_channel::bounded(8);
    let spawned = std::thread::Builder::new()
        .name("device-update".into())
        .spawn(move || {
            let ended = update_device(&device, follow.as_ref(), when_idle, &control, &sender);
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
fn update_arguments<'a>(
    device: &'a str,
    follow: Option<&'a Unsettled>,
    when_idle: bool,
) -> Vec<&'a str> {
    let mut arguments = vec!["--json", "device", "update", device, "--controlled"];
    match follow {
        None if when_idle => arguments.extend(["--yes", "--wait-for-idle"]),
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
    when_idle: bool,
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
        .args(update_arguments(device, follow, when_idle))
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
        read_result(stdout.lines().map_while(Result::ok), |on_device| {
            let _ = events.send_blocking(Event::Committed(on_device));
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
/// and the events before it that it can't be cancelled any more, passed on with
/// whether the device can still be asked to.
fn read_result(lines: impl Iterator<Item = String>, mut committed: impl FnMut(bool)) -> String {
    let mut result = String::new();
    for line in lines {
        let event = serde_json::from_str::<serde_json::Value>(&line)
            .ok()
            .filter(|value| value["event"].is_string());
        match event {
            Some(event) if event["event"] == "cancel" && event["available"] == false => {
                committed(event["on_device"] == true);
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
            // Said of the chats it names, which stay in view.
            _ if !list.is_empty()
                && ["New messages to them ", "It also waits until "]
                    .iter()
                    .any(|start| line.starts_with(start)) =>
            {
                if !list.ends_with('.') {
                    list.push('.');
                }
                list.push(' ');
                list.push_str(line);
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
