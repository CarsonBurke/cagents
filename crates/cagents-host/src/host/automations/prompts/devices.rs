//! Deciding the prompts waiting on linked devices with the automations here;
//! see [`crate::automations::prompts::devices`] and, for the device's side,
//! [`super::remote`].
//!
//! One thread for each device a person chose keeps a connection to it, takes
//! the prompts it offers, starts runs that decide them and sends back what they
//! decided. A device's prompts never share a run or a conversation with
//! another computer's, and wait while this computer's own are decided.
//!
//! The device alone knows whether a prompt still waits, so nothing is settled
//! here before it said what became of an answer. An answer whose reply was
//! lost is sent again under its own ID, which the device applies once. All of
//! it is kept in memory: after a restart here the device offers again what
//! still waits there.

use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex, MutexGuard},
    thread::JoinHandle,
    time::{Duration, Instant, SystemTime},
};

use uuid::Uuid;

use super::{
    ACTIVE_RECHECK, By, Claim, Handle, Key, LOST, Ledger, Turn, UNREAD, Unused, agent_execution,
    chat, failed, record, superseded, unanswered, withdrawn,
};
use crate::{
    agent_execution::State as RunState,
    automations::{
        FiringState, TriggerId,
        prompts::{
            self as shared, Decision, Offered, Outcome, PromptContext, Said, Unclear,
            remote::{Answer, Answered, Decider, Named, Reply, Request, Verdict, Waiting},
        },
    },
    control::{ControlClient, ControlError},
    device_trust::{LinkId, RELAY_WATCH, RelayState},
    host::{
        agent_execution::mailbox::{
            self,
            devices::{
                Backoff, Control, Failure, REQUEST, UNSUPPORTED_RETRY, answered, dial, prove_by,
                record_hangup, sanitize_reason,
            },
        },
        device_trust::chosen::{self, Followed},
        model::automation_prompts::Answerer,
        state::SharedHost,
    },
    terminal_ipc::{ProtocolError, ProtocolErrorCode},
};

/// How often what waits on a device is read again while a run decides some of
/// it, to end one whose prompts were all answered there.
const REFRESH: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 10 });
/// The least between two watches that a device answered at once, so that one
/// that always has something new doesn't keep this computer busy.
const BETWEEN_WATCHES: Duration = Duration::from_secs(1);
/// How many runs may decide one device's prompts within [`BUDGET_WINDOW_MS`].
/// Each is a chat of this computer's account.
const RUN_BUDGET: usize = 120;
const BUDGET_WINDOW_MS: u64 = 60 * 60 * 1000;
/// How long a run may decide one device's prompts while another device's wait
/// for the same automation.
const SHARE_MS: u64 = 10 * 60 * 1000;
/// How often what waited there is left for the person before a device that
/// keeps offering more is tried again later.
const ARM_ROUNDS: usize = 16;
/// How long a run is tried to be ended while the daemon admits no work.
const CANCEL_TRIES: usize = 20;
const AGAIN: &str =
    "The device can't tell what you wrote there since, so the request is decided again";
const UNHEARD: &str =
    "The connection was lost as the answer was sent, so what became of it isn't known";
const SPENT: &str = "It reached its limit of 120 requests an hour from this device";
const SLOW: &str = "Its run took over 10 minutes while another device's prompts waited";
const MOVED: &str = "The session kept moving on while the automation was deciding";

/// The devices whose prompts the automations here decide.
#[derive(Default)]
pub(super) struct Devices(Mutex<State>);

#[derive(Default)]
struct State {
    /// Set once the daemon stops, after which no device is followed.
    closed: bool,
    /// Whether the devices were read since what was chosen last changed.
    read: bool,
    /// The automations that were on then.
    enabled: Vec<Active>,
    followers: BTreeMap<String, Follower>,
    /// The last run of each automation that was ended because it stopped
    /// responding.
    stalled: BTreeMap<Uuid, Uuid>,
    /// The devices with prompts that wait for a run of each automation, and
    /// since when.
    waiting: BTreeMap<Uuid, BTreeMap<String, u64>>,
    /// Stands in for the way to a device, as a unit test's daemon reaches none
    /// of the devices of whoever runs it.
    #[cfg(test)]
    dial: Option<Dial>,
}

/// Connects to a device, proved as this computer's or not.
#[cfg(test)]
type Dial = Arc<dyn Fn(&str, bool) -> Result<Connection, Failure> + Send + Sync>;

/// An automation that is on, at the edit it decides at.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Active {
    id: Uuid,
    revision: u64,
    execution_revision: u64,
    /// The one of its triggers that covers the devices.
    trigger: TriggerId,
    created_ms: u64,
}

impl Active {
    fn of(answerer: &Answerer) -> Option<Self> {
        Some(Self {
            id: answerer.id,
            revision: answerer.revision,
            execution_revision: answerer.execution_revision,
            trigger: answerer.everywhere()?,
            created_ms: answerer.created_ms,
        })
    }
}

/// What a device is followed for. Another takes another connection.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Following {
    device: String,
    link: LinkId,
    peer: Uuid,
    /// Whom the device is to let answer.
    deciders: Vec<Decider>,
    /// The one of them that decides now, if any is on.
    by: Option<Active>,
}

struct Follower {
    following: Following,
    control: Arc<Control>,
    thread: JoinHandle<()>,
}

impl Devices {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Has the devices read again at the next [`Self::follow`].
    pub(super) fn changed(&self) {
        self.state().read = false;
    }

    /// Follows the devices the person chose for the automations in the
    /// registry, and no others. Nothing more is asked of one no longer chosen
    /// once this returns.
    pub(super) fn follow(
        &self,
        owner: &Handle,
        registry: &agent_execution::SharedRegistry,
        answerers: &[Answerer],
    ) {
        let enabled: Vec<Active> = answerers.iter().filter_map(Active::of).collect();
        let mut state = self.state();
        // One that ended had its reason, which the store or the registry says.
        let ended = |follower: &Follower| follower.thread.is_finished();
        let read = state.read && !state.followers.values().any(ended);
        if state.closed || (read && state.enabled == enabled) {
            return;
        }
        #[cfg(test)]
        if state.dial.is_none() {
            return;
        }
        state.read = true;
        state.enabled = enabled;
        let deciders = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .prompt_deciders();
        let followed = deciders.and_then(|deciders| {
            chosen::followed_devices(&deciders).map_err(|error| error.message)
        });
        let followed = followed.unwrap_or_else(|error| {
            // One of them may just have been stopped.
            tracing::warn!(%error, "cannot read which devices' prompts to answer; none are until it can");
            state.read = false;
            Vec::new()
        });
        let follows = follows(followed, &state.enabled);
        state.reconcile(owner, follows);
    }

    /// A session here reached `device`: it is tried again now if it was down.
    pub(super) fn reached(&self, device: &str) {
        if let Some(follower) = self.state().followers.get(device) {
            follower.control.retry();
        }
    }

    /// The run `firing` of `automation` is being ended, as it stopped
    /// responding. What it was to decide is tried again.
    pub(super) fn stalled(&self, automation: Uuid, firing: Uuid) {
        self.state().stalled.insert(automation, firing);
    }

    /// The run last given to [`Self::stalled`] couldn't be ended, or is the
    /// person's.
    pub(super) fn not_stalled(&self, automation: Uuid) {
        self.state().stalled.remove(&automation);
    }

    /// Whether `firing` was the last such run of `automation`.
    fn has_stalled(&self, automation: Uuid, firing: Uuid) -> bool {
        self.state().stalled.get(&automation) == Some(&firing)
    }

    /// Notes that prompts on `device` wait for a run of `automation`, and
    /// returns whether none on another device waited longer.
    fn is_next(&self, automation: Uuid, device: &str, now: u64) -> bool {
        let mut state = self.state();
        let waiting = state.waiting.entry(automation).or_default();
        waiting.entry(device.to_owned()).or_insert(now);
        let next = waiting.iter().min_by_key(|(_, since)| **since);
        next.is_some_and(|(next, _)| next == device)
    }

    /// Nothing on `device` waits for a run of `automation`, or can be decided
    /// now.
    fn waits_no_more(&self, automation: Uuid, device: &str) {
        if let Some(waiting) = self.state().waiting.get_mut(&automation) {
            waiting.remove(device);
        }
    }

    /// Whether prompts on a device other than `device` wait for a run of
    /// `automation`.
    fn another_waits(&self, automation: Uuid, device: &str) -> bool {
        let state = self.state();
        let waiting = state.waiting.get(&automation);
        waiting.is_some_and(|waiting| waiting.keys().any(|other| other != device))
    }

    /// How the connection to each device followed stands.
    pub(super) fn connections(&self) -> BTreeMap<String, RelayState> {
        self.state()
            .followers
            .iter()
            .filter(|(_, follower)| !follower.thread.is_finished())
            .map(|(device, follower)| (device.clone(), follower.control.relay_state()))
            .collect()
    }

    /// Stops following every device for good. What runs decide goes on, as it
    /// does for this computer's own.
    pub(super) fn close(&self) {
        let mut state = self.state();
        state.closed = true;
        for follower in std::mem::take(&mut state.followers).into_values() {
            follower.control.stop();
        }
    }

    fn closed(&self) -> bool {
        self.state().closed
    }
}

/// What to do about each device: decide its prompts, tell it who may, or both.
fn follows(followed: Vec<Followed>, enabled: &[Active]) -> BTreeMap<String, Following> {
    let follows = followed.into_iter().filter_map(|followed| {
        let Followed {
            device,
            link,
            peer,
            deciders,
            told,
        } = followed;
        // The one here longest, as for this computer's own.
        let by = enabled
            .iter()
            .filter(|active| deciders.iter().any(|to| to.automation == active.id))
            .min_by_key(|active| (active.created_ms, active.id))
            .cloned();
        (!told || by.is_some()).then(|| {
            let following = Following {
                device: device.clone(),
                link,
                peer,
                deciders,
                by,
            };
            (device, following)
        })
    });
    follows.collect()
}

impl State {
    fn reconcile(&mut self, owner: &Handle, mut follows: BTreeMap<String, Following>) {
        self.followers.retain(|device, follower| {
            let kept =
                follows.get(device) == Some(&follower.following) && !follower.thread.is_finished();
            if kept {
                follows.remove(device);
                // It may be in reach now.
                follower.control.retry();
            } else {
                follower.control.stop();
            }
            kept
        });
        for (device, following) in follows {
            let control = Arc::new(Control::default());
            let (owner, own, follows) = (owner.clone(), control.clone(), following.clone());
            let thread = std::thread::Builder::new()
                .name("device-prompts".into())
                .spawn(move || Watcher::new(owner, follows, own).run());
            match thread {
                Ok(thread) => {
                    let follower = Follower {
                        following,
                        control,
                        thread,
                    };
                    self.followers.insert(device, follower);
                }
                Err(error) => {
                    tracing::warn!(%device, %error, "cannot answer the prompts on the device");
                    self.read = false;
                }
            }
        }
    }
}

/// Why a connection to a device is given up.
enum End {
    Failed(Failure),
    /// The device lets these automations answer no more: someone stopped them
    /// there.
    Stopped(Vec<Uuid>),
    /// Nothing more is to be done for what it is followed for.
    Done,
}

impl From<Failure> for End {
    fn from(failure: Failure) -> Self {
        Self::Failed(failure)
    }
}

impl From<ProtocolError> for End {
    fn from(error: ProtocolError) -> Self {
        Self::Failed(Failure::Failed(error.message))
    }
}

fn out_of_turn() -> End {
    End::Failed(Failure::Failed("the device answered out of turn".into()))
}

/// Asks the device one thing, which may take as long as given.
type Ask<'a> = dyn FnMut(Request, Duration) -> Result<Reply, Failure> + 'a;

/// Asks over a connection of its own.
type Connection = Box<Ask<'static>>;

fn over(mut client: ControlClient) -> Connection {
    Box::new(move |request, within| {
        client
            .device_prompts(request, Instant::now() + within)
            .map_err(answered)?
            .ok_or(Failure::Unsupported)
    })
}

/// Follows one device until stopped.
struct Watcher {
    owner: Handle,
    following: Following,
    control: Arc<Control>,
}

impl Watcher {
    fn new(owner: Handle, following: Following, control: Arc<Control>) -> Self {
        Self {
            owner,
            following,
            control,
        }
    }

    fn run(self) {
        let device = self.following.device.clone();
        let mut desk = self
            .following
            .by
            .clone()
            .map(|by| Desk::new(device.clone(), by));
        let mut backoff = Backoff::default();
        let mut said = None::<String>;
        loop {
            let mut reached = false;
            let ended = self.follow(desk.as_mut(), &mut backoff, &mut reached);
            if let Some(by) = &self.following.by {
                // One that is out of reach holds up no other.
                self.owner.0.devices.waits_no_more(by.id, &device);
            }
            let kicked = self.control.ended();
            if self.control.stopped() {
                break;
            }
            let failure = match ended {
                Ok(()) | Err(End::Done) => {
                    // What it is followed for changed, which is looked at next.
                    self.owner.0.devices.changed();
                    self.owner.wake();
                    break;
                }
                Err(End::Stopped(automations)) => {
                    let Following {
                        device,
                        link,
                        deciders,
                        ..
                    } = &self.following;
                    let mut ended = deciders.clone();
                    ended.retain(|to| automations.contains(&to.automation));
                    match chosen::stopped_on_device(device, *link, &ended) {
                        Ok(()) => {
                            tracing::info!(%device, ?automations, "automations were stopped on the device");
                            self.owner.0.devices.changed();
                            self.owner.wake();
                            break;
                        }
                        Err(error) => Failure::Failed(error.message),
                    }
                }
                Err(End::Failed(failure)) => failure,
            };
            if kicked {
                backoff.reset();
                self.control.set_relay_state(RelayState::Connecting);
                continue;
            }
            if reached {
                backoff.note_connected_end(&failure);
            }
            let reason = match failure {
                Failure::Unsupported => {
                    "its cagents is too old to have its prompts answered from here".into()
                }
                ref failure => sanitize_reason(&failure.to_string()),
            };
            if said.as_ref() != Some(&reason) {
                tracing::warn!(%device, error = %reason, "cannot answer the prompts on the device");
                said = Some(reason.clone());
            }
            let (pause, state) = match failure {
                Failure::Unsupported => (UNSUPPORTED_RETRY, RelayState::NeedsUpdate),
                Failure::HeldDown { until, .. } => (
                    Backoff::held_down_pause(until, SystemTime::now()),
                    RelayState::BackingOff { reason },
                ),
                Failure::Failed(_) | Failure::Refused(_) => {
                    (backoff.next_pause(), RelayState::BackingOff { reason })
                }
            };
            if !backoff.finish_pause(self.control.pause_in_state(pause, state)) {
                break;
            }
        }
        // A stopping daemon leaves its runs as it does this computer's own.
        if let Some(desk) = desk
            && !self.owner.0.devices.closed()
        {
            desk.withdraw(&self.owner);
        }
    }

    /// Connects to the device; `proved` as this computer's.
    fn connect(&self, backoff: &mut Backoff, proved: bool) -> Result<Connection, Failure> {
        let Following { device, link, .. } = &self.following;
        #[cfg(test)]
        {
            let dial = self.owner.0.devices.state().dial.clone();
            if let Some(dial) = dial {
                return dial(device, proved);
            }
        }
        let mut client = dial(device, Instant::now() + REQUEST, |hangup| {
            record_hangup(&self.control, backoff, hangup)
        })?;
        if proved {
            (client, _) = prove_by(client, Instant::now() + REQUEST, |nonce| {
                chosen::sign_prompts(device, *link, nonce)
            })?;
        }
        Ok(over(client))
    }

    /// Tells the device who may answer, if it wasn't told, then has `desk`
    /// answer over one connection for as long as that lasts.
    fn follow(
        &self,
        desk: Option<&mut Desk>,
        backoff: &mut Backoff,
        reached: &mut bool,
    ) -> Result<(), End> {
        let Following { device, link, .. } = &self.following;
        let Some(progress) = chosen::prompt_progress(device, *link)? else {
            return Err(End::Done);
        };
        if progress.told != self.following.deciders {
            // Left unproved: it is the person who says who may answer there.
            let mut ask = self.connect(backoff, false)?;
            self.tell(&mut *ask)?;
        }
        let Some(desk) = desk else {
            return Err(End::Done);
        };
        let mut ask = self.connect(backoff, true)?;
        *reached = true;
        if progress.armed.get(&desk.by.id) != Some(&desk.by.revision) {
            desk.leave_what_waits(&mut *ask)?;
            chosen::armed_on_device(device, *link, desk.by.id, desk.by.revision)?;
        }
        desk.serve(&self.owner, &self.control, &mut *ask, backoff)
    }

    /// Tells the device whom the person chose here. A choice someone ended
    /// there stays ended, and nothing is told.
    fn tell(&self, ask: &mut Ask<'_>) -> Result<(), End> {
        let Following {
            device,
            link,
            peer,
            deciders,
            ..
        } = &self.following;
        let set = Request::SetAllowed {
            peer: *peer,
            deciders: deciders.clone(),
        };
        match ask(set, REQUEST) {
            Ok(Reply::Set) => {}
            Ok(Reply::Stopped(mut automations)) => {
                // One that names none of them says nothing, and isn't asked
                // again at once.
                automations.retain(|id| deciders.iter().any(|to| to.automation == *id));
                return Err(if automations.is_empty() {
                    out_of_turn()
                } else {
                    End::Stopped(automations)
                });
            }
            // One too old to be told gives nobody its prompts.
            Err(Failure::Unsupported) if deciders.is_empty() => {}
            Ok(_) => return Err(out_of_turn()),
            Err(failure) => return Err(failure.into()),
        }
        Ok(chosen::told_deciders(device, *link, deciders.clone())?)
    }
}

/// A verdict on its way to the device.
struct Pending {
    key: Key,
    request: chat::Request,
    /// What is recorded here, once the device said what became of it. Its ID
    /// is the answer's, and until then its outcome is what was decided.
    decision: Decision,
    prompt: Named,
    look: Uuid,
    verdict: Verdict,
    /// Whether the device may have applied it without its reply arriving.
    sent: bool,
}

/// What a device is still to be told.
enum Untold {
    Answer(Box<Pending>),
    /// No automation will decide the prompt, for the reason given.
    Leave(Named, Option<String>),
}

/// One device's prompts, as an automation here decides them.
struct Desk {
    device: String,
    by: Active,
    /// Keyed by the sessions and requests as the device names them.
    ledger: Ledger,
    /// What the device calls each prompt it offers.
    names: BTreeMap<Key, Named>,
    /// The look each prompt a run decides was described by.
    looks: BTreeMap<Key, Uuid>,
    untold: VecDeque<Untold>,
    /// What runs said that came to nothing, which their chats are still to say.
    unused: Vec<Unused>,
    /// When the runs of the last [`BUDGET_WINDOW_MS`] started, but for those
    /// that gave way; from the history at first.
    runs: Option<VecDeque<u64>>,
}

impl Desk {
    fn new(device: String, by: Active) -> Self {
        Self {
            device,
            by,
            ledger: Ledger::default(),
            names: BTreeMap::new(),
            looks: BTreeMap::new(),
            untold: VecDeque::new(),
            unused: Vec::new(),
            runs: None,
        }
    }

    fn by(&self, firing: Option<Uuid>, agent: Option<crate::model::AgentId>) -> By {
        By {
            automation: self.by.id,
            firing,
            agent,
        }
    }

    /// Keeps `decision` in the history here, as about this device's prompt.
    fn record(&self, registry: &agent_execution::SharedRegistry, mut decision: Decision) {
        decision.device = Some(self.device.clone());
        record(registry, &decision);
    }

    /// Takes in what waits on the device, or that nothing changed.
    fn watch(
        &mut self,
        ask: &mut Ask<'_>,
        seen: Option<String>,
        now: u64,
    ) -> Result<Option<String>, End> {
        let within = if seen.is_some() {
            // Longer than the device holds a watch, so only a lost connection
            // runs out of time.
            RELAY_WATCH + REQUEST
        } else {
            REQUEST
        };
        let by = self.by.id;
        let watch = Request::Watch {
            by,
            seen: seen.clone(),
        };
        match ask(watch, within)? {
            Reply::Waiting(Waiting { seen, prompts }) => {
                self.names = prompts
                    .iter()
                    .map(|waits| {
                        let key = (waits.prompt.session, waits.request.id.clone());
                        (key, waits.prompt.clone())
                    })
                    .collect();
                // A device on an earlier release offers questions and plans too,
                // and stops once it is told that they are the person's.
                let (decidable, theirs): (Vec<_>, Vec<_>) = prompts
                    .into_iter()
                    .partition(|waits| Offered::of(&waits.request).is_some());
                for waits in theirs {
                    let told = |untold: &Untold| matches!(untold, Untold::Leave(prompt, _) if *prompt == waits.prompt);
                    if !self.untold.iter().any(told) {
                        self.untold.push_back(Untold::Leave(waits.prompt, None));
                    }
                }
                let pending = decidable
                    .into_iter()
                    .map(|waits| (by, waits.prompt.session, waits.request));
                self.ledger.observe(pending, [], now);
                Ok(Some(seen))
            }
            Reply::Unchanged => Ok(seen),
            Reply::NotAllowed => Err(End::Stopped(vec![by])),
            _ => Err(out_of_turn()),
        }
    }

    /// Leaves what waits on the device to the person, as one turned on here
    /// does with what waits here.
    fn leave_what_waits(&mut self, ask: &mut Ask<'_>) -> Result<(), End> {
        let by = self.by.id;
        // One answer carries only so many of them.
        for _ in 0..ARM_ROUNDS {
            let waiting = match ask(Request::Watch { by, seen: None }, REQUEST)? {
                Reply::Waiting(waiting) => waiting.prompts,
                Reply::NotAllowed => return Err(End::Stopped(vec![by])),
                _ => return Err(out_of_turn()),
            };
            if waiting.is_empty() {
                return Ok(());
            }
            for waits in waiting {
                self.leave_on_device(ask, waits.prompt, None)?;
            }
        }
        Err(End::Failed(Failure::Failed(
            "it keeps offering prompts that were left for the person".into(),
        )))
    }

    fn leave_on_device(
        &self,
        ask: &mut Ask<'_>,
        prompt: Named,
        why: Option<String>,
    ) -> Result<(), End> {
        let by = self.by.id;
        match ask(Request::Leave { by, prompt, why }, REQUEST)? {
            Reply::Left => Ok(()),
            Reply::NotAllowed => Err(End::Stopped(vec![by])),
            _ => Err(out_of_turn()),
        }
    }

    /// Decides what the device offers for as long as the connection lasts.
    fn serve(
        &mut self,
        owner: &Handle,
        control: &Control,
        ask: &mut Ask<'_>,
        backoff: &mut Backoff,
    ) -> Result<(), End> {
        let mut seen = None;
        let mut read = None::<Instant>;
        loop {
            if control.stopped() {
                return Ok(());
            }
            let now = super::now().map_err(Failure::Failed)?;
            let waits = {
                let Some(host) = owner.0.host.upgrade() else {
                    return Ok(());
                };
                let registry = agent_execution::registry(&host).map_err(Failure::Failed)?;
                self.follow_run(owner, &host, &registry, now);
                let delivered = self.deliver(&registry, control, ask, now);
                // Before the next run begins under it.
                for unused in std::mem::take(&mut self.unused) {
                    unused.say(&host, &registry);
                }
                delivered?;
                // What waited before this connection was made may be gone.
                if read.is_some() {
                    self.begin(owner, &host, &registry, ask, now)?;
                }
                // One to be tried again soon is due before a watch would end.
                let soon = now + crate::device_trust::RELAY_WATCH.as_millis() as u64;
                self.ledger.turn(self.by.id).is_some()
                    || self.ledger.due(soon).contains_key(&self.by.id)
            };
            // One left for the person is told before a watch, which takes long.
            if !self.untold.is_empty() {
                continue;
            }
            if waits && read.is_some_and(|read| read.elapsed() < REFRESH) {
                control.rest(ACTIVE_RECHECK);
                continue;
            }
            if let Some(early) = read.and_then(|read| BETWEEN_WATCHES.checked_sub(read.elapsed())) {
                control.rest(early);
                if control.stopped() {
                    return Ok(());
                }
            }
            seen = self.watch(ask, seen.filter(|_| !waits), now)?;
            read = Some(Instant::now());
            control.set_relay_state(RelayState::Connected);
            // Only a device that answers is in reach again.
            backoff.reset();
        }
    }

    /// Leaves `request` to the person, on the device and in the history here,
    /// because nothing could decide it.
    fn leave(
        &mut self,
        registry: &agent_execution::SharedRegistry,
        key: &Key,
        request: &chat::Request,
        error: &str,
        by: By,
        now: u64,
    ) {
        let settled = match self.ledger.claim(key, request, now) {
            Claim::Current => true,
            // It is not in a run, as one that couldn't be looked at.
            Claim::Gone => self.ledger.settle(key, request, now),
            Claim::Settled => return,
        };
        let name = self.names.get(key).cloned().filter(|_| settled);
        let Some(name) = name else {
            self.record(registry, superseded(key, request, by, now));
            return;
        };
        self.record(registry, failed(key, request, error, by, now));
        self.untold
            .push_back(Untold::Leave(name, Some(error.to_owned())));
    }

    /// Has `request` tried again after a while, or leaves it to the person.
    fn try_again(
        &mut self,
        registry: &agent_execution::SharedRegistry,
        key: &Key,
        request: &chat::Request,
        error: &str,
        by: By,
        now: u64,
    ) {
        if !self.ledger.retry(key, request, now) {
            self.leave(registry, key, request, error, by, now);
        }
    }

    /// Takes what the run in flight decided once it ends, and ends it once
    /// nothing it decides waits any more, one of this computer's own does, or
    /// another device's do and it had its share.
    fn follow_run(
        &mut self,
        handle: &Handle,
        host: &SharedHost,
        registry: &agent_execution::SharedRegistry,
        now: u64,
    ) {
        let owner = self.by.id;
        let Some(turn) = self.ledger.turn(owner).cloned() else {
            return;
        };
        let (key, request) = (&turn.key, &turn.request);
        let read = {
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            registry.automation_firing(turn.firing).map(|firing| {
                let run = firing.run.and_then(|run| registry.agent_run(run).ok());
                (firing, run)
            })
        };
        let (firing, run) = match read {
            Ok(read) => read,
            Err(error) => {
                tracing::warn!(%error, automation = %owner, "lost a run answering a device's prompts");
                self.ledger.end_turn(owner);
                let by = self.by(Some(turn.firing), None);
                self.try_again(registry, key, request, LOST, by, now);
                return;
            }
        };
        let agent = firing.agent.or(run.as_ref().map(|run| run.agent));
        let by = self.by(Some(turn.firing), agent);
        let ended = run.as_ref().is_some_and(|run| run.state.is_terminal());
        if !ended && firing.state.is_active() {
            // It is one person's bot: a device's run, however long, holds up
            // none of the prompts here, and no other device's for long.
            let live = self.ledger.turn_is_live(owner);
            let to_mine = live && handle.work().ledger.due(now).contains_key(&owner);
            let started = self.runs.as_ref().and_then(|runs| runs.back());
            let to_another = live
                && !to_mine
                && started.is_some_and(|at| now.saturating_sub(*at) >= SHARE_MS)
                && handle.0.devices.another_waits(owner, &self.device);
            let gives_way = to_mine || to_another;
            if (live && !gives_way) || !end_run(host, owner, turn.firing) {
                return;
            }
            self.ledger.end_turn(owner);
            if gives_way && let Some(runs) = &mut self.runs {
                // Nothing came of it, so it isn't held against the device.
                runs.pop_back();
            }
            if to_another {
                // One that takes this long each time is the person's in the end.
                if !self.ledger.retry_unread(key, request, now) {
                    self.leave(registry, key, request, SLOW, by, now);
                }
            } else if !to_mine || !self.ledger.give_back(key, request) {
                self.record(registry, superseded(key, request, by, now));
            }
            return;
        }
        self.ledger.end_turn(owner);
        let run = run.filter(|_| ended);
        let state = run.as_ref().map(|run| run.state);
        if state == Some(RunState::Succeeded) {
            self.ledger.recovered(owner, now);
            let run = run.expect("it ended");
            self.take(registry, &turn, Said::of(&run), by, now);
            return;
        }
        let error = run
            .and_then(|run| run.result.diagnostic)
            .or(firing.diagnostic)
            .unwrap_or_else(|| "Its run ended before it answered".into());
        let updating = mailbox::defers_for_update(host);
        let again = match state {
            Some(state) => matches!(state, RunState::Failed | RunState::Interrupted),
            None => firing.state != FiringState::Cancelled,
        } || handle.0.devices.has_stalled(owner, turn.firing);
        if updating && self.ledger.give_back(key, request) {
            // The update stopped it, which is no fault of the prompt's.
        } else if again {
            self.try_again(registry, key, request, &error, by, now);
        } else {
            self.leave(registry, key, request, &error, by, now);
        }
    }

    /// Has what a run said about its prompt told to the device.
    fn take(
        &mut self,
        registry: &agent_execution::SharedRegistry,
        turn: &Turn,
        said: Result<Said, Unclear>,
        by: By,
        now: u64,
    ) {
        let (key, request) = (&turn.key, &turn.request);
        let look = self.looks.remove(key);
        if let Err(unclear) = said
            && self.ledger.ask_again(key, request, unclear)
        {
            let why = unclear.to_string();
            (self.unused).push(Unused::of(failed(key, request, &why, by, now)));
            return;
        }
        if said.is_ok() {
            self.ledger.cleared_up(key);
        }
        let said = said.map_err(|unclear| unclear.to_string());
        let resolved = said.and_then(|said| {
            let verdict = Verdict::of(request, &said)?;
            Ok((shared::resolve(request, &said)?.outcome, verdict))
        });
        let current = self.ledger.is_current(key, request);
        let (outcome, verdict) = match resolved {
            Ok(resolved) => resolved,
            Err(error) => {
                let decision = if current {
                    failed(key, request, &error, by, now)
                } else {
                    superseded(key, request, by, now)
                };
                self.unused.push(Unused::of(decision));
                self.leave(registry, key, request, &error, by, now);
                return;
            }
        };
        let (Some(prompt), Some(look), true) = (self.names.get(key).cloned(), look, current) else {
            let decision = superseded(key, request, by, now);
            if outcome != Outcome::Deferred {
                self.unused.push(Unused::of(decision.clone()));
            }
            self.record(registry, decision);
            return;
        };
        self.untold.push_back(Untold::Answer(Box::new(Pending {
            key: key.clone(),
            request: request.clone(),
            decision: Decision {
                outcome,
                ..super::decision(key, request, by, now)
            },
            prompt,
            look,
            verdict,
            sent: false,
        })));
    }

    /// Tells the device everything it is still to be told, and records what it
    /// did with each answer.
    fn deliver(
        &mut self,
        registry: &agent_execution::SharedRegistry,
        control: &Control,
        ask: &mut Ask<'_>,
        now: u64,
    ) -> Result<(), End> {
        while let Some(next) = self.untold.front_mut() {
            let pending = match next {
                Untold::Leave(prompt, why) => {
                    let (prompt, why) = (prompt.clone(), why.clone());
                    self.leave_on_device(ask, prompt, why)?;
                    self.untold.pop_front();
                    continue;
                }
                Untold::Answer(pending) => pending,
            };
            // A switch acknowledged before this stops the answer.
            if control.stopped() || !is_on(registry, &self.by).map_err(Failure::Failed)? {
                return Err(End::Done);
            }
            let answer = Request::Answer(Answer {
                id: pending.decision.id,
                by: self.by.id,
                prompt: pending.prompt.clone(),
                look: pending.look,
                verdict: pending.verdict.clone(),
            });
            let before = std::mem::replace(&mut pending.sent, true);
            let became = match ask(answer, REQUEST) {
                Ok(Reply::NotAllowed) => {
                    pending.sent = before;
                    return Err(End::Stopped(vec![self.by.id]));
                }
                Ok(reply) => Ok(reply),
                // One the device can't take must not hold up the rest. Any
                // other refusal, as by a stopping daemon, is of the connection.
                Err(Failure::Refused(ControlError::Remote {
                    code: ProtocolErrorCode::InvalidRequest | ProtocolErrorCode::Internal,
                    message,
                    retryable: false,
                })) => Err(message),
                Err(failure) => {
                    // Only a reply that never came leaves it in doubt.
                    if !matches!(failure, Failure::Failed(_)) {
                        pending.sent = before;
                    }
                    return Err(failure.into());
                }
            };
            let Some(Untold::Answer(pending)) = self.untold.pop_front() else {
                unreachable!("it was the first");
            };
            self.became(registry, *pending, before, became, now)?;
        }
        Ok(())
    }

    /// Takes in what the device made of `pending`, which it may have applied
    /// `before` without saying so.
    fn became(
        &mut self,
        registry: &agent_execution::SharedRegistry,
        pending: Pending,
        before: bool,
        became: Result<Reply, String>,
        now: u64,
    ) -> Result<(), End> {
        let Pending {
            key,
            request,
            decision,
            ..
        } = pending;
        let by = By::decided(&decision);
        match became {
            Ok(Reply::Answered(Answered {
                outcome,
                mut action,
                mut reason,
            })) => {
                self.ledger.claim(&key, &request, now);
                // A device that restarted since forgot what it applied, and
                // finds only that the prompt is gone.
                let unheard = before && outcome == Outcome::Superseded;
                // Written on the device, so shown as anything it says is.
                action.iter_mut().for_each(shared::fit_reason);
                shared::fit_reason(&mut reason);
                let decided = decision.outcome;
                let decision = if unheard {
                    unanswered(&key, &request, Outcome::Failed, UNHEARD, by, decision.at_ms)
                } else {
                    Decision {
                        outcome,
                        action,
                        reason,
                        ..decision
                    }
                };
                if decision.outcome != decided {
                    let mut unused = Unused::of(decision.clone());
                    unused.unsure = unheard;
                    self.unused.push(unused);
                }
                self.record(registry, decision);
            }
            // A device says so when it can't tell whether something was written
            // in the session since the look, as after it restarted. One that keeps
            // saying so is tried only so often.
            Ok(Reply::DecideAgain) => {
                self.unused
                    .push(Unused::of(failed(&key, &request, AGAIN, by, now)));
                if !self.ledger.retry_unread(&key, &request, now) {
                    self.leave(registry, &key, &request, MOVED, by, now);
                }
            }
            Ok(_) => return Err(out_of_turn()),
            Err(error) => self.try_again(registry, &key, &request, &error, by, now),
        }
        Ok(())
    }

    /// Starts a run that decides what is due, once the automation is free,
    /// none of this computer's own prompts wait for it and no other device's
    /// waited longer.
    fn begin(
        &mut self,
        owner: &Handle,
        host: &SharedHost,
        registry: &agent_execution::SharedRegistry,
        ask: &mut Ask<'_>,
        now: u64,
    ) -> Result<(), End> {
        if self.ledger.turn(self.by.id).is_some() {
            return Ok(());
        }
        let devices = &owner.0.devices;
        let Some(due) = self.ledger.due(now).remove(&self.by.id) else {
            devices.waits_no_more(self.by.id, &self.device);
            return Ok(());
        };
        if !devices.is_next(self.by.id, &self.device, now) {
            return Ok(());
        }
        // Before the looks, which can take long.
        let free = owner.when_free(host, registry, &self.by, now, |_| Ok(()));
        if !matches!(free, Ok(Some(()))) {
            return Ok(());
        }
        let runs = match &mut self.runs {
            Some(runs) => runs,
            // The daemon, or the way to the device, may be new since.
            runs => {
                let since = now.saturating_sub(BUDGET_WINDOW_MS);
                let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
                let read = registry.runs_for_device(&self.device, since);
                runs.insert(read.map_err(Failure::Failed)?.into())
            }
        };
        while (runs.front()).is_some_and(|at| now.saturating_sub(*at) >= BUDGET_WINDOW_MS) {
            runs.pop_front();
        }
        if runs.len() >= RUN_BUDGET {
            let (key, request) = due;
            self.leave(registry, &key, &request, SPENT, self.by(None, None), now);
            return Ok(());
        }
        let (key, request) = due;
        let Some(prompt) = self.names.get(&key).cloned() else {
            devices.waits_no_more(self.by.id, &self.device);
            return Ok(());
        };
        let by = self.by.id;
        let context = match ask(Request::Look { by, prompt }, REQUEST)? {
            // What is judged is what is recorded and answered.
            Reply::Look(look) if look.context.request == request => {
                self.looks.insert(key.clone(), look.id);
                PromptContext {
                    device: Some(self.device.clone()),
                    ..look.context
                }
            }
            // One that is gone is no longer offered at the next watch.
            Reply::Look(_) | Reply::Gone | Reply::Unread => {
                if !self.ledger.retry_unread(&key, &request, now) {
                    self.leave(registry, &key, &request, UNREAD, self.by(None, None), now);
                }
                devices.waits_no_more(self.by.id, &self.device);
                return Ok(());
            }
            Reply::NotAllowed => return Err(End::Stopped(vec![by])),
            _ => return Err(out_of_turn()),
        };
        let input = shared::input(key.0, &context, self.ledger.unclear(&key));
        let fired = owner.when_free(host, registry, &self.by, now, |broker| {
            let device = Some(self.device.as_str());
            let Active {
                id,
                execution_revision,
                trigger,
                ..
            } = self.by;
            let by = Some(trigger);
            let firing = broker.fire_on_prompts(id, execution_revision, by, 1, &input, device)?;
            if firing.state.is_active() {
                return Ok(firing.id);
            }
            let state = firing.state_label().to_lowercase();
            Err(firing
                .diagnostic
                .unwrap_or_else(|| format!("Its run was {state}")))
        });
        match fired {
            Ok(Some(firing)) => {
                let turn = Turn {
                    firing,
                    key,
                    request,
                    // The device counts what is written there.
                    written: 0,
                };
                self.runs.get_or_insert_default().push_back(now);
                devices.waits_no_more(self.by.id, &self.device);
                self.ledger.begin(self.by.id, turn, now);
            }
            // Something else took the automation meanwhile.
            Ok(None) => {}
            Err(_) if mailbox::defers_for_update(host) => {}
            Err(error) => {
                tracing::warn!(%error, automation = %self.by.id, "an automation could not start answering a device's prompts");
                devices.waits_no_more(self.by.id, &self.device);
                self.try_again(registry, &key, &request, &error, self.by(None, None), now);
            }
        }
        Ok(())
    }

    /// Ends the run in flight and records that nothing came of it, or of what
    /// the device wasn't told. What waits there it may offer again.
    fn withdraw(mut self, owner: &Handle) {
        let Some(host) = owner.0.host.upgrade() else {
            return;
        };
        let (Ok(registry), Ok(now)) = (agent_execution::registry(&host), super::now()) else {
            return;
        };
        for untold in std::mem::take(&mut self.untold) {
            let Untold::Answer(pending) = untold else {
                continue;
            };
            let by = By::decided(&pending.decision);
            let (key, request) = (&pending.key, &pending.request);
            self.record(
                &registry,
                if pending.sent {
                    unanswered(key, request, Outcome::Failed, UNHEARD, by, now)
                } else {
                    withdrawn(key, request, by, now)
                },
            );
        }
        let Some(turn) = self.ledger.end_turn(self.by.id) else {
            return;
        };
        let by = self.by(Some(turn.firing), None);
        self.record(&registry, withdrawn(&turn.key, &turn.request, by, now));
        for _ in 0..CANCEL_TRIES {
            if owner.0.devices.closed() || end_run(&host, self.by.id, turn.firing) {
                return;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        tracing::warn!(automation = %self.by.id, "a run answering a device's prompts goes on, though nothing will come of it");
    }
}

/// Whether the automation is on, at the edit it decided at.
fn is_on(registry: &agent_execution::SharedRegistry, by: &Active) -> Result<bool, String> {
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    let automation = registry.automation(by.id)?;
    Ok(automation.enabled && automation.revision == by.revision)
}

/// Ends a run; false if it has to be tried again. One whose chat isn't open yet
/// can't be stopped, and nor can any while the daemon admits no work, which this
/// must not wait for: a shutdown may wait for this thread's connection.
fn end_run(host: &SharedHost, automation: Uuid, firing: Uuid) -> bool {
    let gate = Arc::clone(host.control_gate());
    let Some(_shared) = gate.try_shared() else {
        return false;
    };
    if crate::host::client::ensure_control_open(host).is_err() {
        return false;
    }
    let Some(broker) = host.services().automations() else {
        return false;
    };
    let Err(error) = broker.cancel(automation, firing) else {
        return true;
    };
    tracing::debug!(%error, %automation, "a run answering a device's prompts was not stopped");
    let over = |registry: agent_execution::SharedRegistry| {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let firing = registry.automation_firing(firing)?;
        Ok(!firing.state.is_active())
    };
    agent_execution::registry(host)
        .and_then(over)
        .unwrap_or(false)
}

impl Handle {
    /// Calls `then` if `by` could start a run for a device now: it is on, has
    /// no run, and nothing of this computer's own waits for it. No run for
    /// this computer starts meanwhile.
    fn when_free<T>(
        &self,
        host: &SharedHost,
        registry: &agent_execution::SharedRegistry,
        by: &Active,
        now: u64,
        then: impl FnOnce(&super::super::Handle) -> Result<T, String>,
    ) -> Result<Option<T>, String> {
        let gate = Arc::clone(host.control_gate());
        let Some(_shared) = gate.try_shared() else {
            return Ok(None);
        };
        if crate::host::client::ensure_control_open(host).is_err()
            || mailbox::defers_for_update(host)
            || mailbox::refuses_for_update(host)
        {
            return Ok(None);
        }
        let Some(broker) = host.services().automations() else {
            return Ok(None);
        };
        let work = self.work();
        if work.ledger.turn(by.id).is_some() || work.ledger.due(now).contains_key(&by.id) {
            return Ok(None);
        }
        let free = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .prompt_answerers()?
            .iter()
            .any(|answerer| {
                answerer.id == by.id && answerer.revision == by.revision && !answerer.busy
            });
        if !free {
            return Ok(None);
        }
        then(&broker).map(Some)
    }
}

#[cfg(test)]
#[path = "devices_tests.rs"]
mod tests;
