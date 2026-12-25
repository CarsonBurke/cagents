//! The status bar's phone control: whether a phone is paired and connected,
//! how a phone reaches this computer, and pairing a new one by QR code.
//!
//! Everything it reads or writes is this computer's own: `authorized_keys`,
//! what its daemon records the person allowed, running bridges, network
//! addresses and sshd. It works the same whichever device the window shows.
//! See `cagents::mobile::pairing` for the pairing itself, and
//! `cagents::mobile::access` for what a paired phone may do.

mod devices;
mod host;
mod presence;

use super::*;
use cagents::device::DeviceId;
use cagents::mobile::{
    access::{Ability, Allowed, Claim},
    introductions::{self, Introductions, Left, Offer, Withdrawal},
    pairing::{self, Added, AuthorizedKeys, Outcome, Progress},
    phones,
};
use devices::{Reaching, names};
use std::{
    sync::{Arc, Once},
    time::{Instant, SystemTime},
};

/// How often the popover rereads connections and paired phones while open.
const OPEN_PROBE: Duration = Duration::from_secs(2);
/// How often the popover rereads addresses, Tailscale and sshd while open.
const NETWORK_PROBE: Duration = Duration::from_secs(10);
/// How often devices that couldn't be told a phone was removed are asked
/// again while the popover is open.
const WITHDRAW_AGAIN: Duration = Duration::from_secs(60);
/// The popover's content width.
const WIDTH: f32 = 312.0;
/// The connection details' label column, wide enough for "Tailscale".
const FACT_LABEL_WIDTH: f32 = 60.0;
/// The QR code's side, quiet zone included.
const CODE_SIZE: f32 = 232.0;

/// The popover body's width.
pub(super) fn phone_popover_width() -> f32 {
    crate::ui_controls::scrolling_width(WIDTH) + 2.0 * space::S
}

fn remove_id(fingerprint: &str) -> widget::Id {
    widget::Id::new(format!("phone.remove/{fingerprint}"))
}

fn allow_id(fingerprint: &str) -> widget::Id {
    widget::Id::new(format!("phone.allow/{fingerprint}"))
}

fn reach_id(fingerprint: &str) -> widget::Id {
    widget::Id::new(format!("phone.reach/{fingerprint}"))
}

fn decline_id() -> widget::Id {
    widget::Id::new("phone.decline")
}

fn pair_id() -> widget::Id {
    widget::Id::new("phone.pair")
}

fn details_id() -> widget::Id {
    widget::Id::new("phone.details")
}

fn forget_id(left: &Left) -> widget::Id {
    widget::Id::new(format!("phone.forget.{}.{}", left.id, left.phone))
}

fn cancel_id() -> widget::Id {
    widget::Id::new("phone.question.cancel")
}

fn scroll_id() -> widget::Id {
    widget::Id::new("phone-popover-scroll")
}

/// The status bar's phone control.
pub(super) const CONTROL_ID: &str = "phone.control";

#[derive(Debug, Clone)]
pub enum Action {
    /// Opens or closes the popover, a chrome popup.
    Menu(bool),
    Tick,
    ConnectionsObserved {
        generation: u64,
        count: usize,
    },
    Probed(Box<host::Status>),
    Pair,
    Started(Result<Arc<Started>, String>),
    /// Where a pairing stood when it was read, or why it couldn't be.
    Progressed(Arc<Started>, Result<Progress, String>),
    Allow,
    Decline,
    Cancel,
    Finished(Result<Option<String>, String>),
    /// A phone was allowed here, and is to be let in on devices too.
    Allowed(Option<String>, Reaching),
    /// A phone was removed here, and is to be from the devices it was let
    /// in on.
    Removed(Option<String>),
    /// Ticks a device the open question offers, or not.
    Reach(DeviceId, bool),
    /// The devices were asked to let a phone in, with what to say of those
    /// that didn't.
    Reached(Reaching, Vec<String>),
    /// Devices were asked to remove phones.
    Withdrawn(Withdrawal),
    /// Asks before [`Self::Forget`].
    AskForget(Left),
    /// Stops asking a device to remove a phone.
    Forget(Left),
    Forgotten(Result<(), String>),
    /// Asks about a paired phone, by its key's fingerprint.
    Ask(String, Question),
    /// Does what the phone's question asks.
    Confirm,
    CancelQuestion,
    Copy(String),
    /// Shows or hides how a phone reaches this computer.
    Details(bool),
}

/// What the popover asks before changing a paired phone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Question {
    Remove,
    /// To allow it all that a phone paired today is allowed.
    Allow,
    /// To let it in on devices too.
    Reach,
}

impl Question {
    /// The control that asked it, which gets the keyboard back.
    fn asked_by(self, fingerprint: &str) -> widget::Id {
        match self {
            Self::Remove => remove_id(fingerprint),
            Self::Allow => allow_id(fingerprint),
            Self::Reach => reach_id(fingerprint),
        }
    }
}

/// What a phone `allowed` this can do, in the same words when the person is
/// asked about one and beside those already paired.
fn can(allowed: &Allowed) -> String {
    let mut can = vec![
        "read your chats, code and pull requests",
        "message your agents",
        "approve what they ask",
    ];
    if allowed.allows(Ability::StartWork) {
        can.push("start agents in your projects");
    }
    if allowed.allows(Ability::Publish) {
        can.extend(["commit changes", "push them", "open pull requests"]);
    }
    if allowed.allows(Ability::Merge) {
        can.push(merge_them(&can));
    }
    let last = can.pop().unwrap_or_default();
    format!("{} and {last}, as you", can.join(", "))
}

/// Merging, said after `others`, which may have named pull requests already.
fn merge_them(others: &[&str]) -> &'static str {
    if others.last() == Some(&"open pull requests") {
        "merge them"
    } else {
        "merge pull requests"
    }
}

/// What a phone `allowed` this can't do that one allowed now can.
fn cannot(allowed: Option<&Allowed>) -> String {
    let lacks = |ability| !allowed.is_some_and(|allowed| allowed.allows(ability));
    let mut cannot = Vec::new();
    if lacks(Ability::StartWork) {
        cannot.push("start agents");
    }
    if lacks(Ability::Publish) {
        cannot.extend(["commit", "push"]);
    }
    if lacks(Ability::Merge) {
        cannot.push("merge");
    }
    match cannot.split_last() {
        None => String::new(),
        Some((last, [])) if *last == "merge" => "Can't merge pull requests".to_owned(),
        Some((last, [])) => format!("Can't {last}"),
        Some((last, others)) => format!("Can't {} or {last}", others.join(", ")),
    }
}

fn connect_question(name: &str) -> String {
    format!("Allow “{name}” to connect?")
}

/// What is asked before a device is no longer told to remove a phone, and what
/// that leaves as it is.
fn forget_question(left: &Left) -> String {
    let Left {
        phone_name, device, ..
    } = left;
    format!(
        "Forget {phone_name} on {device}? It may still be able to connect there, and cagents \
         will stop asking {device} to remove it."
    )
}

/// What a paired phone `allowed` this gets on a device it is let in on: no
/// more than it may do here, nor than a phone paired there is allowed.
fn reach_allows(allowed: Option<&Allowed>) -> String {
    let asked = Allowed::asked();
    let there = allowed.map_or_else(|| asked.clone(), |allowed| allowed.both(&asked));
    format!("There, it will be able to {}.", can(&there))
}

/// What the person is asked before a phone `allowed` this gets all of
/// [`Allowed::asked`]: everything it doesn't have yet, so the question never
/// names less than its answer gives.
fn allow_question(name: &str, allowed: Option<&Allowed>) -> String {
    let Some(allowed) = allowed else {
        return format!("Allow {name} to connect?");
    };
    let mut gains = Vec::new();
    for ability in Ability::ALL {
        if allowed.allows(*ability) {
            continue;
        }
        match ability {
            Ability::StartWork => gains.push("start agents"),
            Ability::Publish => gains.extend(["commit", "push", "open pull requests"]),
            Ability::Merge => gains.push(merge_them(&gains)),
        }
    }
    let last = gains.pop().unwrap_or("connect");
    if gains.is_empty() {
        return format!("Let {name} {last}?");
    }
    format!("Let {name} {} and {last}?", gains.join(", "))
}

/// What the person agrees to by allowing a phone: all of [`Allowed::asked`].
/// A phone allowed by other words than these isn't allowed more until the
/// person is asked again.
fn allows() -> String {
    format!(
        "It will be able to {}. You can remove it here at any time.",
        can(&Allowed::asked())
    )
}

const CHECK_KEY: &str = "Check that your phone shows this key:";

/// What is asked of the phone that made `request`, all of it, as a screen
/// reader hears it: what the answer gives, and the key that tells the phone
/// from another of its name.
fn connect_question_said(request: &pairing::Request) -> String {
    format!(
        "{} {} {CHECK_KEY} {}.",
        connect_question(&request.name),
        allows(),
        request.key.fingerprint()
    )
}

/// Each device a question offers and whether it is ticked, for the question's
/// answers to say when the keyboard comes to them: the ticks come before them.
fn ticks_said(offered: &[(Offer, bool)]) -> String {
    let ticks: Vec<_> = offered
        .iter()
        .map(|(offer, on)| {
            let ticked = if *on { "ticked" } else { "not ticked" };
            format!("{}, {ticked}", offer.device.name)
        })
        .collect();
    ticks.join("; ")
}

/// Of a phone in `authorized_keys` that nobody allowed, whose name is only
/// what its line says.
const NOT_PAIRED_HERE: &str = "It wasn't paired here: its key was added to authorized_keys. \
     Allow it only if you added it.";

const REPLACED: &str = "Pairing stopped: another request took the place of the phone's. If \
     you try again, check that the key shown here is the one on your phone.";

/// A pairing that has begun: its one-time key is authorized.
#[derive(Debug)]
pub struct Started {
    session: pairing::Pairing,
    code: Option<Arc<crate::ui_controls::QrMatrix>>,
}

struct Pairing {
    started: Arc<Started>,
    progress: Progress,
    /// One reading at a time, so that an older one can't come after a newer
    /// and pass for a change.
    reading: bool,
    /// The one-time key's line is being removed, or has been.
    ending: bool,
}

#[derive(Default)]
pub(super) struct State {
    /// Whether the popover was open when last reconciled, so that its
    /// closing, by whichever way it closed, puts away what it showed: see
    /// [`Cagents::reconcile_phone_popover`].
    showing: bool,
    connected: usize,
    connection_generation: u64,
    status: Option<host::Status>,
    probing: bool,
    probed_at: Option<Instant>,
    network_at: Option<Instant>,
    pairing: Option<Pairing>,
    /// Starting, allowing, declining or removing.
    busy: bool,
    /// The fingerprint of the phone a question is open about.
    asking: Option<(String, Question)>,
    /// The device a question is open about, on forgetting a phone it may
    /// still let in. Never with `asking`.
    forgetting: Option<Left>,
    /// The devices the open question offers, and whether each is ticked.
    offered: Vec<(Offer, bool)>,
    /// The phones being let in on devices now.
    reaching: Vec<Reaching>,
    /// Devices are being asked to remove phones.
    withdrawing: bool,
    /// When they last were; `None` to ask again at once.
    withdrawn_at: Option<Instant>,
    /// Why devices haven't removed a phone.
    withheld: Vec<(Left, String)>,
    notice: Option<Result<String, String>>,
    /// The phone just allowed, until it connects with its own key.
    joining: Option<String>,
    /// Whether the connection details are shown, once the person chose;
    /// until then they show only while something keeps a phone out.
    details: Option<bool>,
}

/// Every device `offers` names, ticked.
fn all_ticked(offers: Vec<Offer>) -> Vec<(Offer, bool)> {
    offers.into_iter().map(|offer| (offer, true)).collect()
}

fn ticked(offered: &[(Offer, bool)]) -> Vec<Offer> {
    offered
        .iter()
        .filter(|(_, ticked)| *ticked)
        .map(|(offer, _)| offer.clone())
        .collect()
}

fn sweep_stale_pairings() {
    static SWEPT: Once = Once::new();
    SWEPT.call_once(|| {
        if let (Ok(keys), Ok(runtime)) = (
            AuthorizedKeys::of_user(),
            crate::instance::runtime_directory(),
        ) && let Err(error) = pairing::remove_stale_pairings(&keys, &runtime, SystemTime::now())
        {
            tracing::warn!("couldn't remove leftover phone pairings: {error}");
        }
    });
}

fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
    done: impl FnOnce(T) -> Action + Send + 'static,
    failed: impl FnOnce(String) -> T + Send + 'static,
) -> Task<Message> {
    Task::perform(
        async move {
            tokio::task::spawn_blocking(work)
                .await
                .unwrap_or_else(|error| failed(error.to_string()))
        },
        move |result| cosmic::Action::App(Message::Phone(done(result))),
    )
}

impl Cagents {
    fn watches_closed_phone_connections(&self) -> bool {
        self.settings.show_status_bar && !self.phone_popover_open() && !self.phone_ui.probing
    }

    /// Whether the status bar's phone popover is open.
    pub(super) fn phone_popover_open(&self) -> bool {
        self.chrome_ui.open_popup() == Some(chrome_ui::Popup::Phone)
    }

    pub(super) fn phone_subscription(&self) -> Subscription<Message> {
        let open = self.phone_popover_open();
        let state = &self.phone_ui;
        // The observer publishes only changes to the count. A detailed
        // probe owns the badge while the popover is open.
        let connections = if self.watches_closed_phone_connections() {
            Subscription::run_with(
                presence::Source::new(state.connection_generation, state.connected),
                presence::watch,
            )
            .map(Message::Phone)
        } else {
            Subscription::none()
        };
        let tick = if open || state.pairing.is_some() {
            iced::time::every(Duration::from_secs(1)).map(|_| Message::Phone(Action::Tick))
        } else {
            Subscription::none()
        };
        Subscription::batch([connections, tick])
    }

    fn phone_probe(&mut self, force: bool) -> Task<Message> {
        let open = self.phone_popover_open();
        let state = &mut self.phone_ui;
        let due = |at: Option<Instant>, every: Duration| at.is_none_or(|at| at.elapsed() >= every);
        if state.probing || !(force || (open && due(state.probed_at, OPEN_PROBE))) {
            return Task::none();
        }
        let network = open && (force || due(state.network_at, NETWORK_PROBE));
        state.probing = true;
        // The tracker may already have queued a reading from the closed
        // watch. Fence it even if the popover closes and this probe completes
        // before that reading arrives.
        state.connection_generation = state.connection_generation.wrapping_add(1);
        blocking(
            move || {
                sweep_stale_pairings();
                host::probe(network)
            },
            |status| Action::Probed(Box::new(status)),
            |error| host::Status {
                phones: Err(error),
                unknown: None,
                unwritable: None,
                connections: Vec::new(),
                network: None,
                devices: devices::Devices::default(),
            },
        )
    }

    /// Lets a phone in on devices, once it is allowed here.
    fn reach_devices(&mut self, reaching: Reaching) -> Task<Message> {
        self.phone_ui.reaching.push(reaching.clone());
        let asked = reaching.clone();
        blocking(
            move || devices::introduce(&asked),
            move |failures| Action::Reached(reaching, failures),
            |error| vec![error],
        )
    }

    /// The keyboard after an answer that came while the popover was open took
    /// away the control it was on: `question`, where the answer asks one, and
    /// one that changes no phone otherwise. Whatever has the keyboard keeps it,
    /// and so does a reader who clicked, or whom the popover came to by itself.
    fn keep_phone_keyboard(&self, question: Option<widget::Id>) -> Task<Message> {
        if !self.phone_popover_open()
            || self.chrome_ui.popup_opened_itself()
            || self.modal_is_open()
            || crate::interaction::pointer_pressed_last()
        {
            return Task::none();
        }
        let focus = match question {
            Some(control) => workspace_widget::focus_if_unheld(control),
            // A code, or why it ended: its first control puts it away.
            None if self.phone_ui.pairing.is_some() => {
                let opener = chrome_ui::Popup::Phone.opener();
                crate::ui_controls::keep_keyboard(opener.clone(), opener)
            }
            None => workspace_widget::focus_if_unheld(self.phone_resting_control()),
        };
        focus.map(cosmic::Action::App)
    }

    /// Puts the keyboard in the popover the person opened, where a second
    /// press of the key that opened it changes no phone.
    pub(super) fn enter_phone_popover(&self) -> Task<Message> {
        let state = &self.phone_ui;
        let listed = state.status.as_ref().is_some_and(|status| {
            !status.devices.left.is_empty()
                || status
                    .phones
                    .as_ref()
                    .is_ok_and(|phones| !phones.is_empty())
        });
        let control = match &state.pairing {
            Some(pairing)
                if !pairing.ending && matches!(pairing.progress, Progress::Requested(_)) =>
            {
                decline_id()
            }
            None if listed => self.phone_resting_control(),
            // A code or how it ended, whose first control puts it away; or
            // nothing but "Pair a phone".
            _ => {
                return crate::ui_controls::focus_within(
                    chrome_ui::Popup::Phone
                        .focus_scope()
                        .expect("the phone popover has a scope"),
                    crate::ui_controls::FocusStep::First,
                );
            }
        };
        iced::widget::operation::focus(control).map(cosmic::Action::App)
    }

    /// Where the keyboard waits as the popover opens, and once an answer has
    /// gone with its controls. The popover's first control can be a phone's
    /// Remove or a device's Forget.
    fn phone_resting_control(&self) -> widget::Id {
        let details = self
            .phone_ui
            .status
            .as_ref()
            .is_some_and(|status| status.network.is_some());
        if details {
            details_id()
        } else {
            chrome_ui::Popup::Phone.opener()
        }
    }

    /// The keyboard after a press that took away its own control, unless it
    /// was the pointer's.
    fn leave_phone_control(&self) -> Task<Message> {
        crate::ui_controls::return_focus(self.phone_resting_control()).map(cosmic::Action::App)
    }

    /// Asks devices that may still let in a phone removed here to remove it.
    fn withdraw_from_devices(&mut self) -> Task<Message> {
        let state = &mut self.phone_ui;
        if state.withdrawing {
            // Those being asked may not include the phone removed last.
            state.withdrawn_at = None;
            return Task::none();
        }
        state.withdrawing = true;
        state.withdrawn_at = Some(Instant::now());
        blocking(devices::withdraw, Action::Withdrawn, |_| {
            Withdrawal::default()
        })
    }

    pub(super) fn update_phone(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Menu(open) => {
                if open && self.settings.show_status_bar && !self.modal_is_open() {
                    self.dismiss_chat_picker();
                    // What a popover closed elsewhere showed is put away
                    // before it opens again.
                    self.reconcile_phone_popover();
                    let opened = self.open_chrome_popup(chrome_ui::Popup::Phone);
                    self.reconcile_phone_popover();
                    return Task::batch([opened, self.phone_probe(true)]);
                }
                let left = !open && self.phone_popover_open();
                self.chrome_ui.close_popup(chrome_ui::Popup::Phone);
                self.reconcile_phone_popover();
                if left {
                    return self.leave_popup(None, chrome_ui::Popup::Phone.opener());
                }
                Task::none()
            }
            Action::Tick => {
                let mut tasks = vec![self.phone_probe(false)];
                if let Some(pairing) = &mut self.phone_ui.pairing
                    && !pairing.ending
                    && !pairing.reading
                {
                    pairing.reading = true;
                    let started = pairing.started.clone();
                    let read = started.clone();
                    tasks.push(blocking(
                        move || {
                            read.session
                                .progress(SystemTime::now())
                                .map_err(|error| error.to_string())
                        },
                        move |progress| Action::Progressed(started, progress),
                        Err,
                    ));
                }
                Task::batch(tasks)
            }
            Action::ConnectionsObserved { generation, count } => {
                // A detailed probe keeps reporting the badge until it
                // finishes, even if the user has already closed the popover.
                if self.watches_closed_phone_connections()
                    && self.phone_ui.connection_generation == generation
                {
                    self.phone_ui.connected = count;
                }
                Task::none()
            }
            Action::Probed(status) => {
                let state = &mut self.phone_ui;
                state.probing = false;
                state.probed_at = Some(Instant::now());
                state.connected = status.connections.len();
                let previous = state.status.take();
                // The popover opened on "Checking…", which has nothing to
                // focus: the keyboard goes to what it shows now.
                let first_shown = previous.is_none();
                let network = status
                    .network
                    .clone()
                    .or_else(|| previous.and_then(|previous| previous.network));
                if status.network.is_some() {
                    state.network_at = state.probed_at;
                }
                if !status.connections.is_empty() {
                    state.joining = None;
                }
                state.status = Some(host::Status { network, ..*status });
                // The device asked about has removed the phone since.
                let removed_meanwhile = state.forgetting.as_ref().is_some_and(|left| {
                    state
                        .status
                        .as_ref()
                        .is_some_and(|status| !status.devices.left.contains(left))
                });
                if removed_meanwhile {
                    state.forgetting = None;
                }
                let still_allowed = state
                    .status
                    .as_ref()
                    .is_some_and(|status| !status.devices.left.is_empty());
                let again = if still_allowed
                    && !state.withdrawing
                    && state
                        .withdrawn_at
                        .is_none_or(|at| at.elapsed() >= WITHDRAW_AGAIN)
                {
                    self.withdraw_from_devices()
                } else {
                    Task::none()
                };
                if first_shown && self.phone_popover_open() && !self.chrome_ui.popup_opened_itself()
                {
                    return Task::batch([again, self.enter_phone_popover()]);
                }
                if removed_meanwhile {
                    return Task::batch([again, self.keep_phone_keyboard(None)]);
                }
                again
            }
            Action::Pair => {
                let Some(network) = self
                    .phone_ui
                    .status
                    .as_ref()
                    .and_then(|status| status.network.clone())
                else {
                    return Task::none();
                };
                if self.phone_ui.busy {
                    return Task::none();
                }
                match &self.phone_ui.pairing {
                    // One that ended on its own makes way for a new code.
                    Some(pairing) if pairing.ending => self.phone_ui.pairing = None,
                    Some(_) => return Task::none(),
                    None => {}
                }
                self.phone_ui.busy = true;
                self.phone_ui.notice = None;
                self.phone_ui.joining = None;
                self.phone_ui.asking = None;
                self.phone_ui.forgetting = None;
                blocking(
                    move || {
                        let keys = AuthorizedKeys::of_user().map_err(|error| error.to_string())?;
                        let executable =
                            pairing::installed_cli().map_err(|error| error.to_string())?;
                        let runtime = crate::instance::runtime_directory()
                            .map_err(|error| error.to_string())?;
                        let session = pairing::Pairing::start(
                            keys,
                            &executable,
                            &runtime,
                            SystemTime::now(),
                        )?;
                        let code =
                            crate::ui_controls::QrMatrix::encode(&session.code(&network.connect()));
                        Ok(Arc::new(Started { session, code }))
                    },
                    Action::Started,
                    Err,
                )
            }
            Action::Started(result) => {
                self.phone_ui.busy = false;
                match result {
                    Ok(started) => {
                        self.phone_ui.pairing = Some(Pairing {
                            started,
                            progress: Progress::Waiting,
                            reading: false,
                            ending: false,
                        });
                    }
                    Err(error) => {
                        self.phone_ui.notice =
                            Some(Err(format!("Couldn't start pairing. {error}")));
                    }
                }
                self.keep_phone_keyboard(None)
            }
            Action::Progressed(started, progress) => {
                let Some(pairing) = self
                    .phone_ui
                    .pairing
                    .as_mut()
                    .filter(|pairing| Arc::ptr_eq(&pairing.started, &started))
                else {
                    return Task::none();
                };
                pairing.reading = false;
                if pairing.ending {
                    return Task::none();
                }
                let progress = match progress {
                    Ok(progress) => progress,
                    // It stands where it last did, and is read again shortly.
                    Err(error) => {
                        tracing::warn!("couldn't read how a phone pairing stands: {error}");
                        return Task::none();
                    }
                };
                // The question is about the phone it shows: one that takes
                // that phone's place isn't what the person is answering.
                if matches!(pairing.progress, Progress::Requested(_))
                    && matches!(progress, Progress::Requested(_) | Progress::Waiting)
                    && pairing.progress != progress
                {
                    pairing.ending = true;
                    self.phone_ui.busy = true;
                    let started = pairing.started.clone();
                    return blocking(
                        move || {
                            started.session.finish(Outcome::Cancelled)?;
                            Err(REPLACED.into())
                        },
                        Action::Finished,
                        Err,
                    );
                }
                let arrived = matches!(progress, Progress::Requested(_))
                    && !matches!(pairing.progress, Progress::Requested(_));
                let over = matches!(
                    progress,
                    Progress::Withdrawn | Progress::Unanswered | Progress::Expired
                );
                if arrived && let Progress::Requested(request) = &progress {
                    self.phone_ui.offered = all_ticked(
                        self.phone_ui
                            .status
                            .as_ref()
                            .map(|status| status.devices.offers(&request.key))
                            .unwrap_or_default(),
                    );
                }
                pairing.progress = progress;
                let mut tasks = Vec::new();
                if over {
                    // The code can't be used any more: take its key away now,
                    // and leave the outcome on screen.
                    pairing.ending = true;
                    let started = pairing.started.clone();
                    tasks.push(blocking(
                        move || started.session.finish(Outcome::Cancelled),
                        |result| match result {
                            Ok(()) => Action::Tick,
                            Err(error) => Action::Finished(Err(error)),
                        },
                        Err,
                    ));
                }
                if over && !self.phone_popover_open() {
                    // Nobody is looking: put it away, rather than leave the
                    // status bar saying a phone is pairing.
                    self.phone_ui.pairing = None;
                }
                // The person is looking at the phone; bring the question to
                // them, without taking the keyboard from wherever they are.
                if arrived
                    && !self.phone_popover_open()
                    && self.settings.show_status_bar
                    && self.open_chrome_popup_by_itself(chrome_ui::Popup::Phone)
                {
                    self.reconcile_phone_popover();
                    tasks.push(self.phone_probe(true));
                }
                if arrived || over {
                    // On "Don't allow": a key that was on its way to the code
                    // must not let a phone in.
                    tasks.push(self.keep_phone_keyboard(arrived.then(decline_id)));
                }
                Task::batch(tasks)
            }
            Action::Allow => {
                let Some(pairing) = &mut self.phone_ui.pairing else {
                    return Task::none();
                };
                let Progress::Requested(request) = pairing.progress.clone() else {
                    return Task::none();
                };
                if self.phone_ui.busy || pairing.ending {
                    return Task::none();
                }
                self.phone_ui.busy = true;
                self.phone_ui.joining = Some(request.name.clone());
                pairing.ending = true;
                let started = pairing.started.clone();
                let reaching = Reaching {
                    phone: request.key.fingerprint(),
                    name: request.name.clone(),
                    devices: ticked(&self.phone_ui.offered),
                };
                blocking(
                    move || {
                        let result = pairing::installed_cli()
                            .map_err(|error| error.to_string())
                            .and_then(|cli| pairing::bridge_command(&cli, &request.key))
                            .and_then(|command| {
                                let phone = request.key.fingerprint();
                                let introduced = introductions::path();
                                introductions::on_its_own(introduced.as_deref(), &phone, || {
                                    phones::pair(
                                        &mut host::daemon()?,
                                        &phone,
                                        &Allowed::asked(),
                                        || started.session.allow(&request, &command),
                                    )
                                })
                            });
                        match result {
                            Ok(Added::Added) => Ok(Some(format!(
                                "{} is paired. It connects on its own.",
                                request.name
                            ))),
                            Ok(Added::AlreadyPaired) => {
                                Ok(Some(format!("{} was already paired.", request.name)))
                            }
                            // Under the name it was already listed by.
                            Ok(Added::Renewed) => Ok(Some(
                                "The phone is paired again, with what you just allowed.".into(),
                            )),
                            Err(error) => {
                                let _ = started.session.finish(Outcome::Cancelled);
                                Err(error)
                            }
                        }
                    },
                    move |result| match result {
                        Ok(message) if !reaching.devices.is_empty() => {
                            Action::Allowed(message, reaching)
                        }
                        result => Action::Finished(result),
                    },
                    Err,
                )
            }
            Action::Decline | Action::Cancel => {
                let declined = matches!(action, Action::Decline);
                let Some(pairing) = &mut self.phone_ui.pairing else {
                    return Task::none();
                };
                if pairing.ending {
                    // Already ended on its own: just put it away.
                    self.phone_ui.pairing = None;
                    return self.leave_phone_control();
                }
                if self.phone_ui.busy {
                    return Task::none();
                }
                self.phone_ui.busy = true;
                pairing.ending = true;
                let started = pairing.started.clone();
                let name = match &pairing.progress {
                    Progress::Requested(request) => Some(request.name.clone()),
                    _ => None,
                };
                blocking(
                    move || {
                        let outcome = if declined {
                            Outcome::Declined
                        } else {
                            Outcome::Cancelled
                        };
                        started.session.finish(outcome)?;
                        Ok(name
                            .filter(|_| declined)
                            .map(|name| format!("{name} wasn't allowed.")))
                    },
                    Action::Finished,
                    Err,
                )
            }
            Action::Finished(result) => {
                if result.is_err() {
                    self.phone_ui.joining = None;
                }
                self.phone_ui.busy = false;
                self.phone_ui.pairing = None;
                self.phone_ui.asking = None;
                self.phone_ui.forgetting = None;
                self.phone_ui.notice = match result {
                    Ok(message) => message.map(Ok),
                    Err(error) => Some(Err(error)),
                };
                let keyboard = self.keep_phone_keyboard(None);
                Task::batch([keyboard, self.phone_probe(true)])
            }
            Action::Allowed(message, reaching) => {
                let finished = self.update_phone(Action::Finished(Ok(message)));
                Task::batch([finished, self.reach_devices(reaching)])
            }
            Action::Removed(message) => {
                let finished = self.update_phone(Action::Finished(Ok(message)));
                Task::batch([finished, self.withdraw_from_devices()])
            }
            Action::Reach(device, on) => {
                if let Some((_, ticked)) = self
                    .phone_ui
                    .offered
                    .iter_mut()
                    .find(|(offer, _)| offer.id == device)
                {
                    *ticked = on;
                }
                Task::none()
            }
            Action::Reached(reaching, failures) => {
                let state = &mut self.phone_ui;
                if let Some(done) = state.reaching.iter().position(|other| *other == reaching) {
                    state.reaching.remove(done);
                }
                if !failures.is_empty() {
                    // Kept for the next opening if nobody is looking.
                    state.notice = Some(Err(failures.join("\n")));
                } else if state.showing && !matches!(state.notice, Some(Err(_))) {
                    state.notice = Some(Ok(format!(
                        "{} is also allowed on {}.",
                        reaching.name,
                        reaching.names()
                    )));
                }
                self.phone_probe(true)
            }
            Action::Withdrawn(Withdrawal { left, separate }) => {
                let state = &mut self.phone_ui;
                state.withheld = left;
                state.withdrawing = false;
                if !separate.is_empty() {
                    state.notice = Some(Err(paired_separately(state.notice.take(), &separate)));
                }
                if state.withdrawn_at.is_none() {
                    return self.withdraw_from_devices();
                }
                state.withdrawn_at = Some(Instant::now());
                self.phone_probe(true)
            }
            Action::AskForget(left) => {
                self.phone_ui.asking = None;
                self.phone_ui.forgetting = Some(left);
                self.phone_ui.notice = None;
                // As for a phone's question: Enter pressed twice from the
                // list changes nothing.
                iced::widget::operation::focus(cancel_id()).map(cosmic::Action::App)
            }
            Action::Forget(left) => {
                self.phone_ui.forgetting = None;
                if let Some(status) = &mut self.phone_ui.status {
                    status.devices.left.retain(|other| *other != left);
                }
                Task::batch([
                    self.leave_phone_control(),
                    blocking(move || devices::forget(&left), Action::Forgotten, Err),
                ])
            }
            Action::Forgotten(result) => {
                if let Err(error) = result {
                    self.phone_ui.notice = Some(Err(error));
                }
                self.phone_probe(true)
            }
            Action::Ask(fingerprint, question) => {
                if question == Question::Reach {
                    self.phone_ui.offered = all_ticked(self.phone_ui.offers(&fingerprint));
                }
                self.phone_ui.asking = Some((fingerprint, question));
                self.phone_ui.forgetting = None;
                self.phone_ui.notice = None;
                // Enter pressed twice from the list changes nothing: both
                // answers give or take a phone's access to this computer.
                iced::widget::operation::focus(cancel_id()).map(cosmic::Action::App)
            }
            Action::Details(shown) => {
                self.phone_ui.details = Some(shown);
                Task::none()
            }
            Action::CancelQuestion => {
                if let Some(left) = self.phone_ui.forgetting.take() {
                    return iced::widget::operation::focus(forget_id(&left))
                        .map(cosmic::Action::App);
                }
                let Some((fingerprint, question)) = self.phone_ui.asking.take() else {
                    return Task::none();
                };
                iced::widget::operation::focus(question.asked_by(&fingerprint))
                    .map(cosmic::Action::App)
            }
            Action::Confirm => {
                let asked = self.phone_ui.asking.as_ref().and_then(|(asked, question)| {
                    let paired = self.phone_ui.status.as_ref()?.phones.as_ref().ok()?;
                    let phone = paired
                        .iter()
                        .map(|paired| &paired.phone)
                        .find(|phone| phone.key.fingerprint() == *asked)?;
                    Some((phone.clone(), *question))
                });
                let Some((phone, question)) = asked else {
                    self.phone_ui.asking = None;
                    return self.leave_phone_control();
                };
                if self.phone_ui.busy {
                    return Task::none();
                }
                let fingerprint = phone.key.fingerprint();
                match question {
                    Question::Remove => {
                        self.phone_ui.busy = true;
                        blocking(
                            move || remove_phone(&phone),
                            |result| match result {
                                Ok(message) => Action::Removed(Some(message)),
                                Err(error) => Action::Finished(Err(error)),
                            },
                            Err,
                        )
                    }
                    Question::Allow => {
                        self.phone_ui.busy = true;
                        blocking(
                            move || {
                                let keys =
                                    AuthorizedKeys::of_user().map_err(|error| error.to_string())?;
                                let cli =
                                    pairing::installed_cli().map_err(|error| error.to_string())?;
                                let introduced = introductions::path();
                                introductions::on_its_own(
                                    introduced.as_deref(),
                                    &fingerprint,
                                    || {
                                        phones::allow_paired(
                                            &mut host::daemon()?,
                                            &keys,
                                            &phone,
                                            &Allowed::asked(),
                                            &cli,
                                        )
                                    },
                                )?;
                                Ok(Some(format!(
                                    "{} is allowed. Connect to this computer from it again.",
                                    phone.name
                                )))
                            },
                            Action::Finished,
                            Err,
                        )
                    }
                    Question::Reach => {
                        let devices = ticked(&self.phone_ui.offered);
                        if devices.is_empty() {
                            return Task::none();
                        }
                        self.phone_ui.asking = None;
                        Task::batch([
                            self.leave_phone_control(),
                            self.reach_devices(Reaching {
                                phone: fingerprint,
                                name: phone.name,
                                devices,
                            }),
                        ])
                    }
                }
            }
            Action::Copy(text) => {
                chat_ui::invalidate_copy_intent();
                iced::clipboard::write(text).map(cosmic::Action::App)
            }
        }
    }

    /// Puts away what the popover showed once it has closed, however it
    /// closed: by its control, Escape, a press elsewhere, another popup
    /// opening in its place, or its surface going.
    pub(super) fn reconcile_phone_popover(&mut self) {
        let open = self.phone_popover_open();
        let was_open = std::mem::replace(&mut self.phone_ui.showing, open);
        if !was_open || open {
            return;
        }
        self.phone_ui.asking = None;
        self.phone_ui.forgetting = None;
        // The next opening shows details again only if they matter.
        self.phone_ui.details = None;
        if self
            .phone_ui
            .pairing
            .as_ref()
            .is_some_and(|pairing| pairing.ending && !self.phone_ui.busy)
        {
            // Its code can't be used any more; nothing is left to show.
            self.phone_ui.pairing = None;
        }
        if self.phone_ui.pairing.is_none() {
            self.phone_ui.notice = None;
            self.phone_ui.joining = None;
        }
    }

    /// The status bar's phone control, with its popover.
    pub(super) fn phone_status_control(&self) -> Element<'_, Message> {
        let state = &self.phone_ui;
        let open = self.phone_popover_open() && !self.modal_is_open();
        let connected = state.connected;
        let (label, tone) = if state.pairing.is_some() {
            (
                "Pairing a phone".to_owned(),
                Some(design::accent_color as fn(&cosmic::Theme) -> iced::Color),
            )
        } else if connected > 0 {
            (
                if connected == 1 {
                    "Phone connected".to_owned()
                } else {
                    format!("{connected} phones connected")
                },
                Some(design::success_color as fn(&cosmic::Theme) -> iced::Color),
            )
        } else {
            ("Phone".to_owned(), None)
        };
        let mut control = crate::ui_controls::icon_button(Icon::Phone, label)
            .compact()
            .id(widget::Id::new(CONTROL_ID))
            .selected(open)
            // A popover that opened by itself is the reader's once they
            // press its control: it takes the keyboard, rather than closing.
            .on_press(Message::Phone(Action::Menu(
                !open || self.chrome_ui.popup_opened_itself(),
            )));
        if let Some(tone) = tone {
            control = control.tone(design::Tone::Themed(tone));
        }
        self.chrome_popover(chrome_ui::Popup::Phone, control, open)
    }

    /// The popover's scrolling body, as wide as its content, at most as
    /// tall as the window leaves room for above the status bar.
    pub(super) fn phone_popover_body(&self) -> Element<'_, Message> {
        let max_height =
            (self.window_geometry.height - super::account_ui::STATUS_BAR_HEIGHT - 2.0 * space::XL)
                .max(160.0);
        widget::container(crate::ui_controls::popover_scroll(
            self.phone_popover(),
            scroll_id(),
            max_height,
            space::S,
        ))
        .width(phone_popover_width())
        .into()
    }

    fn phone_popover(&self) -> Element<'_, Message> {
        let state = &self.phone_ui;
        let mut rows: Vec<Element<'_, Message>> = vec![
            inset(design::heading("Phone"))
                .padding(Padding::from([space::XXS, design::list::INSET]))
                .into(),
        ];
        let Some(status) = &state.status else {
            rows.push(inset(design::caption("Checking…")).into());
            return column(rows);
        };
        if let Some(notice) = &state.notice {
            rows.push(
                inset(match notice {
                    Ok(message) => design::caption(message.as_str())
                        .class(cosmic::theme::Text::Custom(design::success_text)),
                    Err(message) => design::caption(message.as_str())
                        .class(cosmic::theme::Text::Custom(design::warning_text)),
                })
                .into(),
            );
        }
        let blocker = pairing_blocker(status);
        match &state.pairing {
            Some(pairing) => rows.push(inset(self.phone_pairing(pairing)).into()),
            None => {
                let paired = status
                    .phones
                    .as_ref()
                    .is_ok_and(|phones| !phones.is_empty());
                rows.extend(phones_section(state, status));
                rows.extend(still_allowed(state, status));
                let enabled = blocker.is_none() && !state.busy;
                if paired {
                    rows.push(design::horizontal_rule());
                    rows.push(
                        crate::ui_controls::list_row(Some(Icon::Plus), "Pair another phone…")
                            .dense()
                            .id(pair_id())
                            .on_press_maybe(enabled.then_some(Message::Phone(Action::Pair)))
                            .into(),
                    );
                } else {
                    rows.push(
                        inset(
                            crate::ui_controls::button::primary("Pair a phone")
                                .id(pair_id())
                                .width(Length::Fill)
                                .on_press_maybe(enabled.then_some(Message::Phone(Action::Pair))),
                        )
                        .into(),
                    );
                }
                if let Some(blocker) = blocker.clone() {
                    // Still checking is no problem yet.
                    let caption = design::caption(blocker);
                    rows.push(
                        inset(if status.network.is_some() {
                            caption.class(cosmic::theme::Text::Custom(design::warning_text))
                        } else {
                            caption
                        })
                        .into(),
                    );
                }
            }
        }
        if let Some(network) = &status.network {
            // Details are for when something is wrong, or for whoever asks.
            let shown = state.details.unwrap_or_else(|| unreachable(network));
            rows.push(design::horizontal_rule());
            rows.push(
                crate::ui_controls::list_row(
                    Some(if shown {
                        Icon::ChevronDown
                    } else {
                        Icon::ChevronRight
                    }),
                    "Connection details",
                )
                .dense()
                .id(details_id())
                .trailing(reach(network))
                .name(if shown {
                    "Hide connection details"
                } else {
                    "Show connection details"
                })
                .on_press(Message::Phone(Action::Details(!shown)))
                .into(),
            );
            if shown {
                rows.push(inset(connect_section(network)).into());
            }
        }
        column(rows)
    }

    /// A phone's question while it waits for an answer, in short, and where to
    /// answer: a screen reader hears it wherever the person is, whether or not
    /// the popover could open. The answers say all that is asked as the
    /// keyboard comes to them.
    pub(super) fn phone_asks(&self) -> Option<String> {
        let pairing = self.phone_ui.pairing.as_ref()?;
        match &pairing.progress {
            // Without the status bar there is no Phone to answer in.
            Progress::Requested(request) if !pairing.ending && self.settings.show_status_bar => {
                Some(format!(
                    "{} Answer in Phone.",
                    connect_question(&request.name)
                ))
            }
            _ => None,
        }
    }

    /// What the popover comes to say with nothing pressed, or some time after
    /// it was: a screen reader hears it wherever the keyboard is. The
    /// countdown beneath the code isn't in it, nor what is still under way.
    pub(super) fn phone_said(&self) -> Option<String> {
        if let Some(asks) = self.phone_asks() {
            return Some(asks);
        }
        if !self.phone_popover_open() {
            return None;
        }
        let state = &self.phone_ui;
        let Some(pairing) = &state.pairing else {
            // Not drawn until the first probe answers.
            state.status.as_ref()?;
            return match state.notice.as_ref()? {
                Ok(message) | Err(message) => Some(message.clone()),
            };
        };
        match &pairing.progress {
            // Answered or cancelled, and on its way out.
            Progress::Requested(_) | Progress::Waiting if pairing.ending && state.busy => None,
            Progress::Waiting => Some(SCAN.to_owned()),
            over => Some(ended(over)),
        }
    }

    fn phone_pairing<'a>(&'a self, pairing: &'a Pairing) -> Element<'a, Message> {
        let busy = self.phone_ui.busy;
        match &pairing.progress {
            Progress::Requested(request) if !pairing.ending || busy => {
                let mut question = connect_question_said(request);
                if !self.phone_ui.offered.is_empty() {
                    let ticks = ticks_said(&self.phone_ui.offered);
                    question.push_str(&format!(" Also let it reach: {ticks}."));
                }
                let actions = widget::row::with_children(vec![
                    crate::ui_controls::button::secondary("Don't allow")
                        .id(decline_id())
                        .description(question.clone())
                        .on_press_maybe((!busy).then_some(Message::Phone(Action::Decline)))
                        .into(),
                    crate::ui_controls::button::primary("Allow")
                        .description(question)
                        .on_press_maybe((!busy).then_some(Message::Phone(Action::Allow)))
                        .into(),
                ])
                .spacing(space::S);
                let mut asks: Vec<Element<'_, Message>> = vec![
                    design::heading(connect_question(&request.name)).into(),
                    design::body(allows()).into(),
                    key_to_check(&request.key.fingerprint()),
                ];
                if !self.phone_ui.offered.is_empty() {
                    asks.push(design::body("Also let it reach:").into());
                    asks.extend(device_ticks(&self.phone_ui.offered, !busy));
                }
                asks.push(widget::container(actions).align_right(Length::Fill).into());
                widget::column::with_children(asks).spacing(space::S).into()
            }
            Progress::Withdrawn
            | Progress::Unanswered
            | Progress::Expired
            | Progress::Requested(_) => widget::column::with_children(vec![
                design::body(ended(&pairing.progress)).into(),
                widget::row::with_children(vec![
                    crate::ui_controls::button::secondary("Close")
                        .on_press(Message::Phone(Action::Cancel))
                        .into(),
                    crate::ui_controls::button::primary("Show a new code")
                        .on_press_maybe((!busy).then_some(Message::Phone(Action::Pair)))
                        .into(),
                ])
                .spacing(space::S)
                .into(),
            ])
            .spacing(space::S)
            .into(),
            Progress::Waiting => {
                let left = pairing
                    .started
                    .session
                    .expires()
                    .duration_since(SystemTime::now())
                    .unwrap_or_default()
                    .as_secs();
                let code: Element<'_, Message> = match &pairing.started.code {
                    Some(code) => crate::ui_controls::qr_code(code.clone(), CODE_SIZE),
                    None => design::caption("The code is too long to show.").into(),
                };
                widget::column::with_children(vec![
                    design::body(SCAN).into(),
                    widget::container(code).center_x(Length::Fill).into(),
                    widget::row::with_children(vec![
                        design::caption(format!(
                            "Works once · expires in {}:{:02}",
                            left / 60,
                            left % 60
                        ))
                        .width(Length::Fill)
                        .into(),
                        crate::ui_controls::button::secondary("Cancel")
                            .on_press_maybe((!busy).then_some(Message::Phone(Action::Cancel)))
                            .into(),
                    ])
                    .align_y(Alignment::Center)
                    .into(),
                ])
                .spacing(space::S)
                .into()
            }
        }
    }
}

impl State {
    /// The devices the paired phone with this key fingerprint can be let in
    /// on, and isn't being.
    fn offers(&self, fingerprint: &str) -> Vec<Offer> {
        if self.reaching.iter().any(|to| to.phone == fingerprint) {
            return Vec::new();
        }
        let Some(status) = &self.status else {
            return Vec::new();
        };
        status
            .phones
            .iter()
            .flatten()
            .find(|paired| paired.phone.key.fingerprint() == fingerprint)
            // One that can't connect here is asked about that first, and one
            // its line doesn't name can't be told of other computers.
            .filter(|paired| {
                paired.allowed.is_some() && matches!(paired.phone.claim, Claim::Phone(_))
            })
            .map(|paired| status.devices.offers(&paired.phone.key))
            .unwrap_or_default()
    }
}

const SCAN: &str = "Scan this code with the cagents app on your phone.";

/// Why a pairing that stands at `progress` ended without an answer.
fn ended(progress: &Progress) -> String {
    match progress {
        Progress::Withdrawn => "The phone stopped pairing before you answered.".to_owned(),
        Progress::Unanswered => format!(
            "Nobody answered on this computer within {} minutes, so it ended the request.",
            pairing::PAIRING_LIFETIME.as_secs() / 60
        ),
        _ => "The code expired.".to_owned(),
    }
}

/// Removes `phone` here, and notes the devices that are to remove it too.
fn remove_phone(phone: &pairing::Phone) -> Result<String, String> {
    let keys = AuthorizedKeys::of_user().map_err(|error| error.to_string())?;
    let fingerprint = phone.key.fingerprint();
    let introduced = introductions::path();
    introductions::remove(
        introduced.as_deref(),
        host::daemon(),
        &fingerprint,
        |daemon| phones::remove(daemon, &keys, &phone.key),
    )?;
    let elsewhere = introduced
        .and_then(|path| Introductions::load(&path).ok())
        .is_some_and(|kept| kept.left().iter().any(|left| left.phone == fingerprint));
    Ok(if elsewhere {
        format!("{} can no longer connect to this computer.", phone.name)
    } else {
        format!("{} can no longer connect.", phone.name)
    })
}

/// What to say, after a failure already shown, of devices that keep a phone
/// removed here.
fn paired_separately(notice: Option<Result<String, String>>, separate: &[Left]) -> String {
    let mut lines: Vec<String> = notice.and_then(Result::err).into_iter().collect();
    for left in separate {
        let removed = format!(
            "{} can no longer connect to this computer.",
            left.phone_name
        );
        if !lines.contains(&removed) {
            lines.push(removed);
        }
        lines.push(left.paired_separately());
    }
    lines.join("\n")
}

/// The devices a question offers, to tick.
fn device_ticks(
    offered: &[(Offer, bool)],
    enabled: bool,
) -> impl Iterator<Item = Element<'_, Message>> {
    offered.iter().map(move |(offer, on)| {
        let id = offer.id;
        Element::from(
            crate::ui_controls::field::checkbox(*on)
                .label(offer.device.name.as_str())
                .on_toggle_maybe(
                    enabled.then_some(move |on| Message::Phone(Action::Reach(id, on))),
                ),
        )
    })
}

/// The devices that may still let in a phone removed here, after why that
/// isn't known.
fn still_allowed<'a>(state: &'a State, status: &'a host::Status) -> Vec<Element<'a, Message>> {
    let unreadable = status.devices.unreadable.iter().map(|error| {
        Element::from(inset(
            design::caption(error.as_str())
                .class(cosmic::theme::Text::Custom(design::warning_text)),
        ))
    });
    let left = status.devices.left.iter().map(|left| {
        if state.forgetting.as_ref() == Some(left) {
            let question = forget_question(left);
            return Element::from(inset(
                widget::column::with_children(vec![
                    design::body(question.clone()).into(),
                    answers(
                        crate::ui_controls::button::destructive("Forget"),
                        question,
                        Some(Action::Forget(left.clone())),
                    ),
                ])
                .spacing(space::S),
            ));
        }
        let why = state
            .withheld
            .iter()
            .find(|(other, _)| other.phone == left.phone && other.id == left.id)
            .map(|(_, why)| why);
        Element::from(inset(
            widget::row::with_children(vec![
                toned(Icon::Phone, design::muted_icon_color),
                widget::column::with_children(vec![
                    design::body(format!("Still allowed on {}", left.device))
                        .class(cosmic::theme::Text::Custom(design::warning_text))
                        .into(),
                    muted(match why {
                        Some(why) => format!("{} · {why}", left.phone_name),
                        None => left.phone_name.clone(),
                    }),
                ])
                .width(Length::Fill)
                .into(),
                crate::ui_controls::button::secondary("Forget")
                    .id(forget_id(left))
                    .compact()
                    .on_press(Message::Phone(Action::AskForget(left.clone())))
                    .into(),
            ])
            .spacing(space::S)
            .align_y(Alignment::Center),
        ))
    });
    unreadable.chain(left).collect()
}

/// Cancel, and `confirm`, which does `confirmed` where it can now. The
/// keyboard comes to Cancel past all that is asked, so both say `question`.
fn answers<'a>(
    confirm: crate::ui_controls::button::Button<'a, Message>,
    question: String,
    confirmed: Option<Action>,
) -> Element<'a, Message> {
    widget::container(
        widget::row::with_children(vec![
            crate::ui_controls::button::secondary("Cancel")
                .id(cancel_id())
                .description(question.clone())
                .on_press(Message::Phone(Action::CancelQuestion))
                .into(),
            confirm
                .description(question)
                .on_press_maybe(confirmed.map(Message::Phone))
                .into(),
        ])
        .spacing(space::S),
    )
    .align_right(Length::Fill)
    .into()
}

/// Why a phone can't pair now, if it can't.
fn pairing_blocker(status: &host::Status) -> Option<String> {
    match &status.network {
        None => Some("Checking this computer…".to_owned()),
        Some(network) if !network.listening => Some(format!(
            "Turn on this computer's SSH server so a phone can connect. Nothing listens on port {}.",
            network.port
        )),
        Some(network) if network.host_key.is_none() => Some(
            "Couldn't read this computer's SSH host key, which a phone checks to be sure it reached this computer."
                .to_owned(),
        ),
        Some(network) if network.hosts().is_empty() && network.only_tailscale => {
            Some("Connect Tailscale to pair a phone.".to_owned())
        }
        Some(network) if network.hosts().is_empty() => {
            Some("This computer has no network address a phone can reach.".to_owned())
        }
        Some(_) => status.unwritable.clone(),
    }
}

fn column(rows: Vec<Element<'_, Message>>) -> Element<'_, Message> {
    widget::column::with_children(rows)
        .spacing(space::XS)
        .width(WIDTH)
        .into()
}

/// Content that isn't a list row, inset from the popover's edge as far as
/// the rows' icons.
fn inset<'a>(
    content: impl Into<Element<'a, Message>>,
) -> widget::Container<'a, Message, cosmic::Theme> {
    widget::container(content).padding(Padding::from([0.0, design::list::INSET]))
}

/// An icon inked with `tone`.
fn toned(icon: Icon, tone: fn(&cosmic::Theme) -> iced::Color) -> Element<'static, Message> {
    widget::container(widget::icon(icon.handle()).size(design::ROW_ICON_SIZE))
        .class(cosmic::theme::Container::custom(move |theme| {
            iced::widget::container::Style {
                icon_color: Some(tone(theme)),
                ..Default::default()
            }
        }))
        .into()
}

fn muted<'a>(text: impl Into<std::borrow::Cow<'a, str>> + 'a) -> Element<'a, Message> {
    design::caption(text)
        .class(cosmic::theme::Text::Custom(design::muted_text))
        .into()
}

/// How a phone would reach this computer, in a word or two: the summary
/// beside "Connection details".
fn reach(network: &host::Network) -> Element<'static, Message> {
    if unreachable(network) {
        return design::caption("Unreachable")
            .class(cosmic::theme::Text::Custom(design::warning_text))
            .into();
    }
    let tailscale = network.hosts().len() > network.lan.len();
    muted(match (tailscale, network.lan.is_empty()) {
        (true, true) => "Tailscale",
        (false, _) => "Local network",
        (true, false) => "Tailscale · local network",
    })
}

/// Whether something the connection details show keeps a phone out.
fn unreachable(network: &host::Network) -> bool {
    !network.listening || network.host_key.is_none() || network.hosts().is_empty()
}

fn route_label(route: host::Route) -> &'static str {
    match route {
        host::Route::Tailscale => "Connected over Tailscale",
        host::Route::Lan => "Connected on the local network",
        host::Route::Other => "Connected",
    }
}

/// The paired phones as list rows, with the phones connected now above.
fn phones_section<'a>(state: &'a State, status: &'a host::Status) -> Vec<Element<'a, Message>> {
    let mut rows: Vec<Element<'_, Message>> = Vec::new();
    for connection in &status.connections {
        // A status, not a choice, so not a list row, which would draw
        // without an action as disabled.
        rows.push(
            inset(
                widget::row::with_children(vec![
                    toned(Icon::Check, design::success_color),
                    design::body(route_label(connection.route))
                        .width(Length::Fill)
                        .into(),
                    muted(connection.from.as_str()),
                ])
                .spacing(space::S)
                .align_y(Alignment::Center),
            )
            .into(),
        );
    }
    let phones = match &status.phones {
        Ok(phones) => phones,
        Err(error) => {
            rows.push(
                inset(
                    design::caption(error.as_str())
                        .class(cosmic::theme::Text::Custom(design::warning_text)),
                )
                .into(),
            );
            return rows;
        }
    };
    if phones.is_empty() {
        rows.push(
            inset(
                widget::column::with_children(vec![
                    design::body("No phone paired").into(),
                    muted("Pair one to follow your agents and answer them from the cagents app."),
                ])
                .spacing(space::XXS),
            )
            .into(),
        );
        return rows;
    }
    if status.connections.is_empty() {
        rows.push(
            inset(muted(match &state.joining {
                Some(name) => format!("Waiting for {name} to connect…"),
                None => "No phone is connected now.".to_owned(),
            }))
            .into(),
        );
    }
    if let Some(error) = &status.unknown {
        rows.push(
            inset(
                design::caption(format!("Couldn't check what your phones may do. {error}"))
                    .class(cosmic::theme::Text::Custom(design::warning_text)),
            )
            .into(),
        );
    }
    for phones::Paired { phone, allowed } in phones {
        let fingerprint = phone.key.fingerprint();
        if let Some((_, question)) = state
            .asking
            .as_ref()
            .filter(|(asked, _)| *asked == fingerprint)
        {
            let (mut asks, confirm, said) = match question {
                Question::Remove => {
                    let remove = format!("Remove {}? It will no longer connect.", phone.name);
                    (
                        vec![design::body(remove.clone()).into()],
                        crate::ui_controls::button::destructive("Remove"),
                        remove,
                    )
                }
                Question::Allow => {
                    let heading = allow_question(&phone.name, allowed.as_ref());
                    let mut texts = vec![allows()];
                    if allowed.is_none() {
                        texts.push(NOT_PAIRED_HERE.to_owned());
                    }
                    let key = format!("Phone key {fingerprint}");
                    let said = format!("{heading} {} {key}.", texts.join(" "));
                    let mut asks: Vec<Element<'_, Message>> = vec![design::heading(heading).into()];
                    asks.extend(
                        texts
                            .into_iter()
                            .map(|text| Element::from(design::body(text))),
                    );
                    asks.push(fingerprint_text(key));
                    (asks, crate::ui_controls::button::primary("Allow"), said)
                }
                Question::Reach => {
                    let offered = &state.offered;
                    let devices =
                        names(offered.iter().map(|(offer, _)| offer.device.name.as_str()));
                    let mut said = format!("Also let {} reach {devices}?", phone.name);
                    let mut asks: Vec<Element<'_, Message>> =
                        vec![design::heading(said.clone()).into()];
                    let gives = reach_allows(allowed.as_ref());
                    said.push_str(&format!(" {gives}"));
                    asks.push(design::body(gives).into());
                    if offered.len() > 1 {
                        asks.extend(device_ticks(offered, true));
                        said.push_str(&format!(" {}.", ticks_said(offered)));
                    }
                    (asks, crate::ui_controls::button::primary("Allow"), said)
                }
            };
            let ready = !state.busy
                && (*question != Question::Reach || state.offered.iter().any(|(_, on)| *on));
            asks.push(answers(confirm, said, ready.then_some(Action::Confirm)));
            rows.push(inset(widget::column::with_children(asks).spacing(space::S)).into());
            continue;
        }
        let known = status.unknown.is_none();
        // One paired before phones could start agents, say, or not allowed.
        let lacks = known
            && !allowed
                .as_ref()
                .is_some_and(|allowed| allowed.includes(&Allowed::asked()));
        let warning = if !phone.restricted {
            Some("Not restricted to cagents: this key can also open a shell.".to_owned())
        } else {
            phone
                .missing_executable
                .as_ref()
                .map(|path| format!("Runs {path}, which no longer exists. Pair it again."))
        };
        let caption: Element<'_, Message> = match warning {
            Some(warning) => design::caption(warning)
                .class(cosmic::theme::Text::Custom(design::warning_text))
                .into(),
            // Set up by hand, or by something else, and not by the person here.
            None if known && allowed.is_none() => {
                design::caption("Not allowed yet, so it can't connect")
                    .class(cosmic::theme::Text::Custom(design::warning_text))
                    .into()
            }
            None if lacks => muted(cannot(allowed.as_ref())),
            None => muted(short_fingerprint(&fingerprint)),
        };
        let allow = (lacks && phone.missing_executable.is_none()).then(|| {
            crate::ui_controls::button::secondary("Allow…")
                .compact()
                .id(allow_id(&fingerprint))
                .on_press_maybe(
                    (!state.busy)
                        .then(|| Message::Phone(Action::Ask(fingerprint.clone(), Question::Allow))),
                )
        });
        // A paired phone is shown, not chosen: a list row without an action
        // would draw as disabled.
        rows.push(
            inset(
                widget::row::with_children(vec![
                    toned(Icon::Phone, design::muted_icon_color),
                    widget::column::with_children(vec![
                        design::body(phone.name.as_str()).into(),
                        caption,
                    ])
                    .width(Length::Fill)
                    .into(),
                ])
                .push_maybe(allow)
                .push(
                    crate::ui_controls::icon_button(Icon::Delete, format!("Remove {}", phone.name))
                        .compact()
                        .id(remove_id(&fingerprint))
                        .on_press_maybe((!state.busy).then(|| {
                            Message::Phone(Action::Ask(fingerprint.clone(), Question::Remove))
                        })),
                )
                .spacing(space::S)
                .align_y(Alignment::Center),
            )
            .into(),
        );
        for reaching in &state.reaching {
            if reaching.phone == fingerprint {
                rows.push(inset(muted(format!("Allowing on {}…", reaching.names()))).into());
            }
        }
        let offers = state.offers(&fingerprint);
        if !offers.is_empty() {
            let devices = names(offers.iter().map(|offer| offer.device.name.as_str()));
            rows.push(
                crate::ui_controls::list_row(Some(Icon::Plus), format!("Also reach {devices}…"))
                    .name(format!("Also let {} reach {devices}", phone.name))
                    .dense()
                    .id(reach_id(&fingerprint))
                    .on_press_maybe(
                        (!state.busy).then(|| {
                            Message::Phone(Action::Ask(fingerprint.clone(), Question::Reach))
                        }),
                    )
                    .into(),
            );
        }
    }
    // For those paired when the question said less. A question that is open
    // says it itself, and a row says what its phone can't do that others can.
    let allowed = phones.iter().filter_map(|paired| paired.allowed.as_ref());
    if state.asking.is_none() && status.unknown.is_none() && allowed.clone().next().is_some() {
        let any: Allowed = Ability::ALL
            .iter()
            .copied()
            .filter(|ability| allowed.clone().any(|allowed| allowed.allows(*ability)))
            .collect();
        rows.push(inset(muted(format!("Paired phones can {}.", can(&any)))).into());
    }
    rows
}

/// A whole fingerprint, broken between characters where it doesn't fit:
/// it is one word, so it would otherwise run past the popover's edge.
fn fingerprint_text(text: String) -> Element<'static, Message> {
    design::caption(text)
        .wrapping(cosmic::iced::widget::text::Wrapping::WordOrGlyph)
        .width(Length::Fill)
        .into()
}

/// The key of the phone that asks to pair, for the person to compare with
/// the phone's own screen: its name can be anyone's.
fn key_to_check(fingerprint: &str) -> Element<'static, Message> {
    widget::column::with_children(vec![
        design::body(CHECK_KEY).into(),
        fingerprint_text(fingerprint.to_owned()),
    ])
    .spacing(space::XXS)
    .into()
}

/// The start of a fingerprint, enough to tell two keys apart.
fn short_fingerprint(fingerprint: &str) -> String {
    let mut short: String = fingerprint.chars().take(7 + 12).collect();
    if short.len() < fingerprint.len() {
        short.push('…');
    }
    short
}

/// The addresses, server and key a phone uses, as a compact list of facts.
fn connect_section(network: &host::Network) -> Element<'_, Message> {
    let fact =
        |label: &'static str, value: Element<'static, Message>| -> Element<'static, Message> {
            widget::row::with_children(vec![
                design::caption(label)
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .width(Length::Fixed(FACT_LABEL_WIDTH))
                    .into(),
                widget::container(value).width(Length::Fill).into(),
            ])
            .spacing(space::S)
            .align_y(Alignment::Start)
            .into()
        };
    let lines = |values: Vec<Element<'static, Message>>| -> Element<'static, Message> {
        widget::column::with_children(values).into()
    };
    let value = |text: String| -> Element<'static, Message> {
        design::caption(text)
            .wrapping(cosmic::iced::widget::text::Wrapping::WordOrGlyph)
            .into()
    };
    let mut rows: Vec<Element<'static, Message>> = Vec::new();
    rows.push(fact(
        "Tailscale",
        match &network.tailscale {
            host::Tailscale::Connected { name, addresses } => lines(
                name.iter()
                    .map(|name| value(name.clone()))
                    .chain((!addresses.is_empty()).then(|| muted(addresses.join(", "))))
                    .collect(),
            ),
            host::Tailscale::NotConnected => muted("Not connected"),
            host::Tailscale::NotInstalled => muted("Not installed"),
        },
    ));
    rows.push(fact(
        "Network",
        if network.lan.is_empty() && network.blocked.is_empty() {
            muted("No local address")
        } else {
            lines(
                network
                    .lan
                    .iter()
                    .map(|address| value(address.clone()))
                    .chain(network.blocked.iter().map(|address| {
                        let note = format!("{address} · firewall blocks SSH");
                        // Only a note while another way in works.
                        if network.hosts().is_empty() {
                            design::caption(note)
                                .class(cosmic::theme::Text::Custom(design::warning_text))
                                .into()
                        } else {
                            muted(note)
                        }
                    }))
                    .collect(),
            )
        },
    ));
    rows.push(fact(
        "SSH",
        if network.listening {
            value(format!("{} · port {}", network.user, network.port))
        } else {
            design::caption(format!("Not running on port {}", network.port))
                .class(cosmic::theme::Text::Custom(design::warning_text))
                .into()
        },
    ));
    if let Some(host_key) = &network.host_key {
        rows.push(fact(
            "Host key",
            widget::row::with_children(vec![
                widget::container(value(short_fingerprint(host_key)))
                    .width(Length::Fill)
                    .into(),
                crate::ui_controls::icon_button(Icon::Copy, "Copy host key fingerprint")
                    .compact()
                    .on_press(Message::Phone(Action::Copy(host_key.clone())))
                    .into(),
            ])
            .spacing(space::XS)
            .align_y(Alignment::Center)
            .into(),
        ));
    } else {
        rows.push(fact(
            "Host key",
            design::caption("Couldn't read")
                .class(cosmic::theme::Text::Custom(design::warning_text))
                .into(),
        ));
    }
    if !matches!(network.tailscale, host::Tailscale::Connected { .. }) && !network.lan.is_empty() {
        rows.push(muted(
            "Without Tailscale, a phone connects only on the same network.",
        ));
    }
    widget::column::with_children(rows)
        .spacing(space::XS)
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_detailed_probe_owns_the_badge_until_it_finishes() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        assert_eq!(app.phone_subscription().units(), 1);
        let generation = app.phone_ui.connection_generation;
        let observed =
            |generation, count| Message::Phone(Action::ConnectionsObserved { generation, count });
        drop(app.update(observed(generation, 2)));
        assert_eq!(app.phone_ui.connected, 2);

        drop(app.update_phone(Action::Menu(true)));
        drop(app.update(observed(generation, 0)));
        assert_eq!(app.phone_ui.connected, 2);
        assert!(app.phone_ui.probing);

        drop(app.update_phone(Action::Menu(false)));
        assert_eq!(app.phone_subscription().units(), 0);
        drop(app.update(observed(generation, 0)));
        assert_eq!(app.phone_ui.connected, 2);
        let status = host::Status {
            phones: Ok(Vec::new()),
            unknown: None,
            unwritable: None,
            connections: Vec::new(),
            network: None,
            devices: devices::Devices::default(),
        };
        drop(app.update(Message::Phone(Action::Probed(Box::new(status)))));
        assert_eq!(app.phone_ui.connected, 0);
        assert_eq!(app.phone_subscription().units(), 1);
        drop(app.update(observed(generation, 2)));
        assert_eq!(app.phone_ui.connected, 0);
        drop(app.update(observed(app.phone_ui.connection_generation, 2)));
        assert_eq!(app.phone_ui.connected, 2);
    }

    fn network() -> host::Network {
        host::Network {
            name: "workstation".into(),
            user: "dev".into(),
            port: 22,
            listening: true,
            host_key: Some("SHA256:key".into()),
            tailscale: host::Tailscale::Connected {
                name: Some("workstation.ts.net".into()),
                addresses: vec!["100.1.2.3".into()],
            },
            lan: Vec::new(),
            blocked: vec!["192.168.1.20".into()],
            only_tailscale: true,
        }
    }

    #[test]
    fn details_open_by_themselves_only_for_what_they_show() {
        // A firewall that allows SSH only over Tailscale keeps nobody out
        // while Tailscale connects.
        assert!(!unreachable(&network()));
        let mut off = network();
        off.tailscale = host::Tailscale::NotConnected;
        assert!(unreachable(&off));
        // Connected, yet with no name or address a phone could use.
        let mut nameless = network();
        nameless.tailscale = host::Tailscale::Connected {
            name: None,
            addresses: Vec::new(),
        };
        assert!(unreachable(&nameless));
        let mut keyless = network();
        keyless.host_key = None;
        assert!(unreachable(&keyless));
        let mut stopped = network();
        stopped.listening = false;
        assert!(unreachable(&stopped));
    }

    /// Escape or Close returns the keyboard to the phone control that
    /// opened the popover; a popover that opened by itself, for a pairing,
    /// took the keyboard from nowhere and so moves it nowhere.
    #[test]
    fn dismissing_returns_to_the_control_unless_the_popover_opened_itself() {
        use crate::app::tests::task_focuses;
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let control = widget::Id::new(CONTROL_ID);
        for opened_itself in [false, true] {
            if opened_itself {
                assert!(app.open_chrome_popup_by_itself(chrome_ui::Popup::Phone));
            } else {
                drop(app.update_phone(Action::Menu(true)));
            }
            assert!(app.phone_popover_open());
            let Message::ChromeUi(dismiss) = chrome_ui::Popup::Phone.close().dismiss() else {
                unreachable!("a chrome popup dismisses through the chrome");
            };
            let task = app.update_chrome(dismiss);
            assert!(!app.phone_popover_open());
            assert_eq!(
                task_focuses(task, &control),
                (!opened_itself, opened_itself),
                "opened itself: {opened_itself}"
            );
        }
        drop(app.update_phone(Action::Menu(true)));
        let task = app.update_phone(Action::Menu(false));
        assert_eq!(task_focuses(task, &control), (true, false), "its control");
        let task = app.update_phone(Action::Menu(false));
        assert_eq!(
            task_focuses(task, &control),
            (false, true),
            "already closed"
        );
    }

    /// A popover that opened by itself leaves the keyboard with the reader:
    /// the panes still take keys, and Escape and Tab aren't its own.
    #[test]
    fn a_popover_that_opened_itself_leaves_the_keyboard_where_it_was() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        assert!(app.open_chrome_popup_by_itself(chrome_ui::Popup::Phone));
        assert!(app.phone_popover_open());
        assert!(!app.chrome_ui.is_open(), "the panes keep their keys");
        let escape = keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Escape),
            modified_key: keyboard::Key::Named(keyboard::key::Named::Escape),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        };
        assert!(app.chrome_key_event(&escape).is_none());
        assert!(app.phone_popover_open(), "Escape is the reader's");
        // Another popup the reader opens takes its place, keyboard and all.
        drop(app.update_chrome(chrome_ui::Action::ToggleNotices));
        assert_eq!(app.chrome_ui.open_popup(), Some(chrome_ui::Popup::Notices));
        assert!(app.chrome_ui.is_open());
        // Nor does it open over a popup the reader is in.
        assert!(!app.open_chrome_popup_by_itself(chrome_ui::Popup::Phone));
    }

    fn nothing_paired() -> host::Status {
        host::Status {
            phones: Ok(Vec::new()),
            unknown: None,
            unwritable: None,
            connections: Vec::new(),
            network: None,
            devices: devices::Devices::default(),
        }
    }

    /// Has `app` show a code that no phone has used yet, kept in `home`.
    fn show_code(app: &mut Cagents, home: &std::path::Path) -> Arc<Started> {
        let session = pairing::Pairing::start(
            AuthorizedKeys::in_home(home),
            std::path::Path::new("/x/cagents"),
            home,
            SystemTime::now(),
        )
        .unwrap();
        let started = Arc::new(Started {
            session,
            code: None,
        });
        app.phone_ui.pairing = Some(Pairing {
            started: started.clone(),
            progress: Progress::Waiting,
            reading: false,
            ending: false,
        });
        started
    }

    fn request(seed: u8) -> Progress {
        Progress::Requested(pairing::Request {
            key: pairing::PublicKey::ed25519(&[seed; 32]),
            name: "Pixel 9".into(),
        })
    }

    /// A phone's question takes the place of the code and its Cancel, so the
    /// keyboard goes to "Don't allow": never to Allow, nor away from where
    /// the reader has gone. The end of the question returns it likewise.
    #[test]
    fn a_question_that_arrives_keeps_the_keyboard_and_never_on_allow() {
        use crate::app::tests::Keyboard;
        let control = widget::Id::new(CONTROL_ID);
        for elsewhere in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let mut app = crate::app::tests::context_inspector_test_app(false);
            app.settings.show_status_bar = true;
            drop(app.update_phone(Action::Menu(true)));
            app.phone_ui.status = Some(nothing_paired());
            let started = show_code(&mut app, home.path());
            let mut keyboard = Keyboard::new(&mut app);
            if elsewhere {
                keyboard.focus(&control);
            }
            let task = keyboard
                .app
                .update_phone(Action::Progressed(started, Ok(request(1))));
            keyboard.run(task);
            let expected = if elsewhere {
                control.clone()
            } else {
                decline_id()
            };
            assert_eq!(keyboard.focused(), Some(expected));
        }
    }

    /// What the buttons named `name` in the open popover say of themselves.
    fn descriptions(app: &Cagents, name: &str) -> Vec<String> {
        crate::app::tests::accessible_nodes(
            &mut app.phone_popover(),
            &crate::app::tests::headless_renderer(),
            iced::Size::new(WIDTH, 2_000.0),
        )
        .iter()
        .map(|node| node.node())
        .filter(|node| node.label() == Some(name))
        .filter_map(|node| node.description().map(str::to_owned))
        .collect()
    }

    /// The keyboard comes to the answers past everything asked, so each says
    /// what allowing gives, the key to check and the devices as ticked now.
    #[test]
    fn both_answers_to_a_phone_say_all_that_is_asked() {
        let home = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let key = pairing::PublicKey::ed25519(&[1; 32]);
        drop(app.update_phone(Action::Menu(true)));
        app.phone_ui.status = Some(host::Status {
            phones: Ok(Vec::new()),
            ..two_devices(&key)
        });
        let started = show_code(&mut app, home.path());
        drop(app.update_phone(Action::Progressed(started, Ok(request(1)))));
        let asked = format!(
            "Allow “Pixel 9” to connect? {} Check that your phone shows this key: {}.",
            allows(),
            key.fingerprint()
        );
        // The answers have the rest, and the keyboard comes to one of them.
        let heard = Some("Allow “Pixel 9” to connect? Answer in Phone.".to_owned());
        assert_eq!(app.phone_said(), heard);
        for name in ["Allow", "Don't allow"] {
            assert_eq!(
                descriptions(&app, name),
                [format!(
                    "{asked} Also let it reach: laptop, ticked; home-server, ticked."
                )]
            );
        }
        let laptop = app.phone_ui.offered[0].0.id;
        drop(app.update_phone(Action::Reach(laptop, false)));
        assert_eq!(app.phone_said(), heard, "the tick says itself");
        for name in ["Allow", "Don't allow"] {
            assert_eq!(
                descriptions(&app, name),
                [format!(
                    "{asked} Also let it reach: laptop, not ticked; home-server, ticked."
                )]
            );
        }
    }

    /// A question about a paired phone puts the keyboard on Cancel, past what
    /// it asks.
    #[test]
    fn both_answers_about_a_paired_phone_say_what_is_asked() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let key = pairing::PublicKey::ed25519(&[1; 32]);
        drop(app.update_phone(Action::Menu(true)));
        app.phone_ui.status = Some(two_devices(&key));
        let reach = format!(
            "Also let Pixel 9 reach laptop and home-server? There, it will be able to {}. \
             laptop, ticked; home-server, ticked.",
            can(&Allowed::asked())
        );
        for (question, confirm, asked) in [
            (
                Question::Remove,
                "Remove",
                "Remove Pixel 9? It will no longer connect.",
            ),
            (Question::Reach, "Allow", reach.as_str()),
        ] {
            drop(app.update_phone(Action::Ask(key.fingerprint(), question)));
            for name in ["Cancel", confirm] {
                assert_eq!(descriptions(&app, name), [asked], "{name}");
            }
        }
        // One allowed less here gets no more there.
        let status = app.phone_ui.status.as_mut().unwrap();
        status.phones.as_mut().unwrap()[0].allowed = Some(Allowed::follow());
        let said = descriptions(&app, "Cancel").concat();
        assert!(said.contains(&can(&Allowed::follow())), "{said}");
    }

    fn left_on_laptop() -> Left {
        Left {
            phone: "SHA256:gone".into(),
            phone_name: "Pixel 8".into(),
            id: "6a0d4c2e-9b1f-4e57-8c3a-7d2e1f0b9a46".parse().unwrap(),
            device: "laptop".into(),
        }
    }

    fn one_left(network: Option<host::Network>) -> host::Status {
        host::Status {
            network,
            devices: devices::Devices {
                left: vec![left_on_laptop()],
                ..Default::default()
            },
            ..nothing_paired()
        }
    }

    /// With no phone paired and a removed one still allowed on a device,
    /// Forget is the popover's first control: neither Enter pressed twice as
    /// the popover opens nor twice on Forget itself forgets.
    #[test]
    fn enter_pressed_twice_never_forgets_a_phone() {
        use crate::app::tests::Keyboard;
        use keyboard::key::Named;
        for (network, resting) in [
            (Some(network()), details_id()),
            (None, widget::Id::new(CONTROL_ID)),
        ] {
            // Whether the popover opens on "Checking…".
            for checking in [false, true] {
                let mut app = crate::app::tests::context_inspector_test_app(false);
                app.settings.show_status_bar = true;
                // Nothing is read of this computer, nor asked of a device.
                app.phone_ui.probing = true;
                app.phone_ui.withdrawing = true;
                let status = one_left(network.clone());
                if !checking {
                    app.phone_ui.status = Some(status.clone());
                }
                let mut keyboard = Keyboard::new(&mut app);
                keyboard.focus(&widget::Id::new(CONTROL_ID));
                keyboard.press(Named::Enter);
                assert!(keyboard.app.phone_popover_open());
                if checking {
                    keyboard.update(Message::Phone(Action::Probed(Box::new(status))));
                    keyboard.app.phone_ui.probing = true;
                }
                assert_eq!(keyboard.focused(), Some(resting.clone()));
                keyboard.press(Named::Enter);
                let state = &keyboard.app.phone_ui;
                assert_eq!(state.forgetting, None);
                assert_eq!(
                    state.status.as_ref().unwrap().devices.left,
                    [left_on_laptop()]
                );
            }
        }

        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.settings.show_status_bar = true;
        app.phone_ui.probing = true;
        app.phone_ui.status = Some(one_left(Some(network())));
        drop(app.update_phone(Action::Menu(true)));
        let mut keyboard = Keyboard::new(&mut app);
        let forget = forget_id(&left_on_laptop());
        keyboard.focus(&forget);
        keyboard.press(Named::Enter);
        assert_eq!(keyboard.focused(), Some(cancel_id()));
        for name in ["Cancel", "Forget"] {
            assert_eq!(
                descriptions(keyboard.app, name),
                [forget_question(&left_on_laptop())],
                "{name}"
            );
        }
        keyboard.press(Named::Enter);
        assert_eq!(keyboard.focused(), Some(forget));
        let state = &keyboard.app.phone_ui;
        assert_eq!(state.forgetting, None);
        assert_eq!(
            state.status.as_ref().unwrap().devices.left,
            [left_on_laptop()]
        );
    }

    /// A question about a device that has removed the phone meanwhile goes,
    /// and leaves the keyboard where a press changes nothing.
    #[test]
    fn a_question_about_a_device_that_removed_the_phone_goes() {
        use crate::app::tests::Keyboard;
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.settings.show_status_bar = true;
        app.phone_ui.probing = true;
        app.phone_ui.withdrawing = true;
        app.phone_ui.status = Some(one_left(Some(network())));
        drop(app.update_phone(Action::Menu(true)));
        let mut keyboard = Keyboard::new(&mut app);
        keyboard.update(Message::Phone(Action::AskForget(left_on_laptop())));
        assert_eq!(keyboard.focused(), Some(cancel_id()));
        let probed = |status| Message::Phone(Action::Probed(Box::new(status)));
        keyboard.update(probed(one_left(Some(network()))));
        assert_eq!(keyboard.focused(), Some(cancel_id()), "still allowed there");
        keyboard.update(probed(nothing_paired()));
        assert_eq!(keyboard.app.phone_ui.forgetting, None);
        assert_eq!(keyboard.focused(), Some(details_id()));
    }

    /// Letting a paired phone in on devices takes its question away, and
    /// leaves the keyboard off that phone's Remove, listed above it.
    #[test]
    fn letting_a_phone_reach_devices_leaves_the_keyboard_off_remove() {
        use crate::app::tests::task_focuses;
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let key = pairing::PublicKey::ed25519(&[1; 32]);
        drop(app.update_phone(Action::Menu(true)));
        app.phone_ui.status = Some(host::Status {
            network: Some(network()),
            ..two_devices(&key)
        });
        let ask = Action::Ask(key.fingerprint(), Question::Reach);
        drop(app.update_phone(ask.clone()));
        // Not run, which would reach for the devices: it does that, and moves
        // the keyboard.
        let allowed = app.update_phone(Action::Confirm).units();
        assert_eq!(app.phone_ui.asking, None);
        let reaching = app.phone_ui.reaching.remove(0);
        assert_eq!(allowed, app.reach_devices(reaching).units() + 1);
        // And so for a phone that is no longer paired.
        app.phone_ui.reaching.clear();
        drop(app.update_phone(ask));
        app.phone_ui.status.as_mut().unwrap().phones = Ok(Vec::new());
        let task = app.update_phone(Action::Confirm);
        assert_eq!(app.phone_ui.asking, None);
        assert_eq!(task_focuses(task, &details_id()), (true, false));
    }

    /// A phone's question is heard while something else keeps the popover
    /// from opening, such as another popup or a dialog, over which nothing
    /// beneath is read; and not once it is answered.
    #[test]
    fn a_question_is_said_while_something_else_is_open() {
        let asks = "Allow “Pixel 9” to connect? Answer in Phone.";
        let opens: [fn(&mut Cagents); 2] = [
            |app| drop(app.update_chrome(chrome_ui::Action::ToggleNotices)),
            |app| app.settings_ui.reset_confirm = true,
        ];
        for open in opens {
            let home = tempfile::tempdir().unwrap();
            let mut app = crate::app::tests::context_inspector_test_app(false);
            app.settings.show_status_bar = true;
            let started = show_code(&mut app, home.path());
            open(&mut app);
            let mut listener = crate::app::tests::Listener::new();
            let mut heard = |app: &Cagents| {
                let dialog = app.modal_view()?;
                let words = listener.hears(dialog, Duration::from_secs(1));
                Some(words.iter().any(|words| words == asks))
            };
            let dialog = app.modal_is_open();
            assert_eq!(app.phone_said(), None);
            assert_eq!(heard(&app), dialog.then_some(false));
            drop(app.update_phone(Action::Progressed(started, Ok(request(1)))));
            assert!(!app.phone_popover_open());
            assert_eq!(app.phone_said().as_deref(), Some(asks));
            assert_eq!(heard(&app), dialog.then_some(true));
            app.phone_ui.pairing.as_mut().unwrap().ending = true;
            assert_eq!(app.phone_said(), None);
            assert_eq!(heard(&app), dialog.then_some(false));
        }
    }

    /// Once a pairing is answered or put away, the keyboard waits where a
    /// press changes no phone, with one paired or removed listed first; the
    /// same control takes it when Close or Forget goes with its press.
    #[test]
    fn an_answered_pairing_leaves_the_keyboard_off_forget_and_remove() {
        use crate::app::tests::{Keyboard, task_focuses};
        for (network, resting) in [
            (Some(network()), details_id()),
            (None, widget::Id::new(CONTROL_ID)),
        ] {
            let home = tempfile::tempdir().unwrap();
            let mut app = crate::app::tests::context_inspector_test_app(false);
            app.settings.show_status_bar = true;
            drop(app.update_phone(Action::Menu(true)));
            app.phone_ui.status = Some(one_left(network));
            let started = show_code(&mut app, home.path());
            drop(app.update_phone(Action::Progressed(started, Ok(request(1)))));
            // Nothing is read of this computer.
            app.phone_ui.probing = true;
            let mut keyboard = Keyboard::new(&mut app);
            keyboard.focus(&decline_id());
            let answered = Action::Finished(Ok(Some("Pixel 9 wasn't allowed.".into())));
            let task = keyboard.app.update_phone(answered);
            keyboard.run(task);
            assert_eq!(keyboard.focused(), Some(resting.clone()));

            let started = show_code(&mut app, home.path());
            drop(app.update_phone(Action::Progressed(started, Ok(Progress::Expired))));
            let task = app.update_phone(Action::Cancel);
            assert!(app.phone_ui.pairing.is_none());
            assert_eq!(task_focuses(task, &resting), (true, false), "Close");
        }
    }

    /// Each step of a pairing is said as it comes, once, without the
    /// countdown; and so is what came of it, until the popover closes.
    #[test]
    fn the_open_popover_says_each_step_of_a_pairing() {
        let home = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.settings.show_status_bar = true;
        drop(app.update_phone(Action::Menu(true)));
        app.phone_ui.status = Some(nothing_paired());
        assert_eq!(app.phone_said(), None);
        let started = show_code(&mut app, home.path());
        assert_eq!(app.phone_said().as_deref(), Some(SCAN));
        drop(app.update_phone(Action::Progressed(started.clone(), Ok(request(1)))));
        assert_eq!(
            app.phone_said().as_deref(),
            Some("Allow “Pixel 9” to connect? Answer in Phone.")
        );
        drop(app.update_phone(Action::Progressed(started, Ok(Progress::Withdrawn))));
        assert_eq!(
            app.phone_said().as_deref(),
            Some("The phone stopped pairing before you answered.")
        );
        let expiring = tempfile::tempdir().unwrap();
        let started = show_code(&mut app, expiring.path());
        drop(app.update_phone(Action::Progressed(started, Ok(Progress::Expired))));
        assert_eq!(app.phone_said().as_deref(), Some("The code expired."));
        drop(app.update_phone(Action::Finished(Ok(Some("Pixel 9 is paired.".into())))));
        assert_eq!(app.phone_said().as_deref(), Some("Pixel 9 is paired."));
        drop(app.update_phone(Action::Menu(false)));
        assert_eq!(app.phone_said(), None);
    }

    /// Pressing the control of a popover that opened by itself makes it the
    /// reader's, rather than closing it: it takes the keyboard, and its
    /// first control is focused once the first status replaces "Checking…".
    #[test]
    fn pressing_the_control_adopts_a_popover_that_opened_itself() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.settings.show_status_bar = true;
        let probed = |app: &mut Cagents| {
            app.phone_ui.status = None;
            app.update_phone(Action::Probed(Box::new(nothing_paired())))
        };
        assert!(app.open_chrome_popup_by_itself(chrome_ui::Popup::Phone));
        assert_eq!(probed(&mut app).units(), 0, "the keyboard isn't its own");
        drop(app.update_phone(Action::Menu(true)));
        assert!(app.phone_popover_open());
        assert!(!app.chrome_ui.popup_opened_itself());
        assert!(app.chrome_ui.is_open(), "it holds the keyboard now");
        assert!(probed(&mut app).units() > 0, "its first control is focused");
    }

    /// A pairing doesn't open its popover over the chat picker the reader
    /// is choosing in, nor close the picker.
    #[test]
    fn a_popover_that_would_open_itself_leaves_the_chat_picker_alone() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.settings.show_status_bar = true;
        drop(app.new_native_chat(
            crate::agent::Provider::Codex,
            Some(std::path::PathBuf::from("/unused")),
        ));
        drop(app.update(Message::RunCommand(
            workspace_widget::GlobalShortcut::ChatPermissions,
        )));
        assert!(app.chat_picker_owns_keyboard());
        assert!(!app.open_chrome_popup_by_itself(chrome_ui::Popup::Phone));
        assert!(app.chat_picker_owns_keyboard());
        assert!(!app.phone_popover_open());
        app.dismiss_chat_picker();
        assert!(app.open_chrome_popup_by_itself(chrome_ui::Popup::Phone));
    }

    /// Closing the popover any way, here by another popup opening in its
    /// place, puts away the removal it was asking about.
    #[test]
    fn closing_the_popover_any_way_puts_away_what_it_showed() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        drop(app.update_phone(Action::Menu(true)));
        app.phone_ui.asking = Some(("SHA256:phone".into(), Question::Remove));
        app.phone_ui.details = Some(true);
        drop(app.update_chrome(chrome_ui::Action::ToggleNewTab));
        app.reconcile_phone_popover();
        assert!(!app.phone_popover_open());
        assert_eq!(app.phone_ui.asking, None);
        assert_eq!(app.phone_ui.details, None);
    }

    /// Allowing answers for the phone the question showed, so a request that
    /// takes its place ends the pairing instead of changing the question.
    #[test]
    fn a_request_that_replaces_the_one_asked_about_ends_the_pairing() {
        for replaced in [Some(2), None] {
            assert_replacing_the_request_ends_the_pairing(replaced);
        }
    }

    /// `replaced` is the key asking instead, or `None` for no request, which
    /// another could follow.
    fn assert_replacing_the_request_ends_the_pairing(replaced: Option<u8>) {
        let home = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let started = show_code(&mut app, home.path());
        let read = |app: &mut Cagents, progress| {
            app.update_phone(Action::Progressed(started.clone(), progress))
        };
        // A reading under way isn't joined by another, which could end first.
        let reading = |app: &Cagents| app.phone_ui.pairing.as_ref().unwrap().reading;
        drop(app.update_phone(Action::Tick));
        assert!(reading(&app));
        let ticks = app.update_phone(Action::Tick).units();
        app.settings.show_status_bar = true;
        assert_eq!(app.phone_said(), None);
        drop(read(&mut app, Ok(request(1))));
        // The popover it opens leaves the keyboard elsewhere, so the status
        // bar tells a screen reader.
        assert_eq!(
            app.phone_said().as_deref(),
            Some("Allow “Pixel 9” to connect? Answer in Phone.")
        );
        assert!(!reading(&app));
        assert_eq!(app.update_phone(Action::Tick).units(), ticks + 1);
        drop(read(&mut app, Ok(request(1))));
        // One that failed says nothing of the phone.
        drop(read(&mut app, Err("busy".into())));
        let pairing = app.phone_ui.pairing.as_ref().unwrap();
        assert!(!pairing.ending);
        assert_eq!(pairing.progress, request(1));

        let progress = replaced.map_or(Progress::Waiting, request);
        drop(read(&mut app, Ok(progress)));
        let pairing = app.phone_ui.pairing.as_ref().unwrap();
        assert!(pairing.ending);
        assert_eq!(pairing.progress, request(1));
        assert_eq!(app.phone_said(), None);
        assert_eq!(app.update_phone(Action::Allow).units(), 0);
        assert_eq!(app.phone_ui.joining, None);
    }

    /// Each question takes the keyboard to Cancel, and gives it back to
    /// the control that asked.
    #[test]
    fn a_question_about_a_phone_takes_the_keyboard_and_returns_it() {
        use crate::app::tests::task_focuses;
        let mut app = crate::app::tests::context_inspector_test_app(false);
        drop(app.update_phone(Action::Menu(true)));
        for (question, control) in [
            (Question::Remove, remove_id("SHA256:phone")),
            (Question::Allow, allow_id("SHA256:phone")),
            (Question::Reach, reach_id("SHA256:phone")),
        ] {
            let task = app.update_phone(Action::Ask("SHA256:phone".into(), question));
            assert_eq!(task_focuses(task, &cancel_id()), (true, false));
            let task = app.update_phone(Action::CancelQuestion);
            assert_eq!(task_focuses(task, &control), (true, false));
            assert_eq!(app.phone_ui.asking, None);
        }
    }

    /// What a phone paired earlier can do is said without what it can't.
    #[test]
    fn what_a_phone_can_do_names_only_what_it_was_allowed() {
        assert_eq!(
            can(&Allowed::follow()),
            "read your chats, code and pull requests, message your agents and approve \
             what they ask, as you"
        );
        let asked = can(&Allowed::asked());
        assert!(asked.ends_with(
            ", approve what they ask, start agents in your projects, commit changes, push \
                 them, open pull requests and merge them, as you"
        ));
        // One paired when the question named only starting agents.
        let earlier: Allowed = [Ability::StartWork].into_iter().collect();
        assert!(can(&earlier).ends_with(" and start agents in your projects, as you"));
        assert_eq!(cannot(Some(&earlier)), "Can't commit, push or merge");
        assert_eq!(cannot(None), "Can't start agents, commit, push or merge");
        assert_eq!(
            allow_question("Pixel", Some(&earlier)),
            "Let Pixel commit, push, open pull requests and merge them?"
        );
        // One paired before phones could merge.
        let earlier: Allowed = [Ability::StartWork, Ability::Publish].into_iter().collect();
        assert!(can(&earlier).ends_with(", push them and open pull requests, as you"));
        assert_eq!(cannot(Some(&earlier)), "Can't merge pull requests");
        assert_eq!(
            allow_question("Pixel", Some(&earlier)),
            "Let Pixel merge pull requests?"
        );
        assert_eq!(
            allow_question("Pixel", Some(&Allowed::follow())),
            "Let Pixel start agents, commit, push, open pull requests and merge them?"
        );
        assert!(allows().contains(&asked));
    }

    #[test]
    fn a_paired_phone_is_let_in_only_on_the_devices_ticked() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let key = pairing::PublicKey::ed25519(&[1; 32]);
        let fingerprint = key.fingerprint();
        drop(app.update_phone(Action::Menu(true)));
        drop(app.update_phone(Action::Probed(Box::new(two_devices(&key)))));
        drop(app.update_phone(Action::Ask(fingerprint.clone(), Question::Reach)));
        let offered = ticked(&app.phone_ui.offered);
        assert_eq!(
            names(offered.iter().map(|offer| offer.device.name.as_str())),
            "laptop and home-server"
        );

        // With none ticked there is nothing to allow.
        for offer in &offered {
            drop(app.update_phone(Action::Reach(offer.id, false)));
        }
        drop(app.update_phone(Action::Confirm));
        assert!(app.phone_ui.reaching.is_empty());
        assert!(app.phone_ui.asking.is_some());

        drop(app.update_phone(Action::Reach(offered[1].id, true)));
        drop(app.update_phone(Action::Confirm));
        assert_eq!(app.phone_ui.asking, None);
        let [reaching] = &app.phone_ui.reaching[..] else {
            panic!("the phone is being let in once");
        };
        let reaching = reaching.clone();
        assert_eq!(reaching.phone, fingerprint);
        assert_eq!(reaching.names(), "home-server");
        // It isn't offered while that is under way, and is again after.
        assert!(app.phone_ui.offers(&fingerprint).is_empty());
        drop(app.update_phone(Action::Reached(
            reaching,
            vec!["home-server couldn't be reached.".into()],
        )));
        assert_eq!(app.phone_ui.offers(&fingerprint), offered);
        assert_eq!(
            app.phone_ui.notice,
            Some(Err("home-server couldn't be reached.".into()))
        );
    }

    #[test]
    fn a_phone_nobody_allowed_or_its_line_doesnt_name_is_offered_no_device() {
        let key = pairing::PublicKey::ed25519(&[1; 32]);
        let offers = |change: fn(&mut phones::Paired)| {
            let mut status = two_devices(&key);
            change(&mut status.phones.as_mut().unwrap()[0]);
            let state = State {
                status: Some(status),
                ..State::default()
            };
            state.offers(&key.fingerprint()).len()
        };
        assert_eq!(offers(|_| {}), 2);
        assert_eq!(offers(|paired| paired.allowed = None), 0);
        assert_eq!(
            offers(|paired| paired.phone.claim = Claim::Unnamed(Allowed::asked())),
            0
        );
    }

    #[test]
    fn a_device_that_still_allows_a_removed_phone_is_asked_again_once_a_minute() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let key = pairing::PublicKey::ed25519(&[1; 32]);
        let mut status = two_devices(&key);
        status.devices.left = vec![Left {
            phone: key.fingerprint(),
            phone_name: "Pixel 9".into(),
            id: status.devices.known[0].0,
            device: "laptop".into(),
        }];
        let probed = |app: &mut Cagents| {
            drop(app.update_phone(Action::Probed(Box::new(status.clone()))));
            app.phone_ui.withdrawing
        };
        assert!(probed(&mut app));
        drop(app.update_phone(Action::Withdrawn(Withdrawal::default())));
        assert!(!probed(&mut app));
        app.phone_ui.withdrawn_at = Instant::now().checked_sub(WITHDRAW_AGAIN);
        assert!(probed(&mut app));
        // One removed meanwhile is asked about right after.
        drop(app.update_phone(Action::Removed(None)));
        drop(app.update_phone(Action::Withdrawn(Withdrawal::default())));
        assert!(app.phone_ui.withdrawing);

        // One that has the phone paired with itself is said once, and the
        // person can stop asking another.
        let left = status.devices.left[0].clone();
        drop(app.update_phone(Action::Withdrawn(Withdrawal {
            left: Vec::new(),
            separate: vec![left.clone()],
        })));
        assert_eq!(
            app.phone_ui.notice,
            Some(Err(
                "Pixel 9 can no longer connect to this computer.\nStill allowed on laptop, \
                 where it was paired separately. Remove it there."
                    .into()
            ))
        );
        drop(app.update_phone(Action::Forget(left)));
        let status = app.phone_ui.status.as_ref().unwrap();
        assert!(status.devices.left.is_empty());
    }

    /// Two devices the phone with `key`, which is paired here, isn't let in
    /// on yet.
    fn two_devices(key: &pairing::PublicKey) -> host::Status {
        let device = |id: &str, name: &str| {
            serde_json::from_value(serde_json::json!([
                id,
                { "name": name, "host": name, "executable": "cagents" },
            ]))
            .unwrap()
        };
        host::Status {
            phones: Ok(vec![phones::Paired {
                phone: pairing::Phone {
                    name: "Pixel 9".into(),
                    key: key.clone(),
                    restricted: true,
                    missing_executable: None,
                    claim: Claim::Phone(key.fingerprint()),
                },
                allowed: Some(Allowed::asked()),
            }]),
            unknown: None,
            unwritable: None,
            connections: Vec::new(),
            network: None,
            devices: devices::Devices {
                known: vec![
                    device("6a0d4c2e-9b1f-4e57-8c3a-7d2e1f0b9a46", "laptop"),
                    device("6a0d4c2e-9b1f-4e57-8c3a-7d2e1f0b9a47", "home-server"),
                ],
                ..Default::default()
            },
        }
    }
}
