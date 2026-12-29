//! The device's side of answering its prompts with a linked computer's
//! automations; see [`crate::automations::prompts::remote`].
//!
//! It serves only the automations its own record names, which a person sets
//! from the linked computer and linking it again resets. It offers only the
//! prompts no automation here covers, and holds a decision to what one here is
//! held to: the prompt must still wait, unchanged, in a session answering isn't
//! turned off for; the answer must be one an automation may give; and nothing
//! may have been written there since the automation was told about it.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use uuid::Uuid;

use super::{
    By, IDLE_RECHECK, Kept, Key, MOVED_ON, Places, RESTORED_RETENTION_MS, SETTLED_RETENTION_MS,
    Shown, Since, TOOK_BACK, UNREAD, Undescribed, WROTE, Why, agent_execution, answers_prompts,
    chat, context, decision, failed, keep_settled, ledger, route, session, shared, waiting_prompts,
    wrote_since,
};
use crate::{
    automations::prompts::{
        Outcome,
        remote::{
            Answer, Answered, Decider, Look, MAX_DECIDERS, Named, Reply, Request, Waiting, Waits,
            digest,
        },
    },
    device_trust::RELAY_WATCH,
    host::{
        agent_execution::mailbox::{self, relay::relaying},
        device_trust as trust,
        model::automation_prompts::{Answerer, LinkedDecider},
        state::{ClientId, SharedHost},
        wake::Wake,
    },
    model::TerminalId,
    terminal_ipc::{MAX_FRAME_BYTES, ProtocolError, ProtocolErrorCode},
};

/// How much one reply carries, leaving the rest of a frame for its envelope.
/// Prompts past it are given once others are answered.
const REPLY_BYTES: usize = MAX_FRAME_BYTES / 2;
/// How many answers are remembered, for one sent again. They are lost when the
/// daemon restarts, so one whose reply was lost with it is told that the
/// prompt no longer waits.
const REMEMBERED: usize = 256;
const NAME_CHARS: usize = 128;
/// How far apart one computer's watches read what waits. Every change in any
/// chat wakes one, many times a second while agents write, and few of them are
/// prompts.
const PACE: Duration = Duration::from_secs(1);

/// What the linked computers whose automations answer prompts here share.
#[derive(Default)]
pub(in crate::host) struct Offers {
    /// How many of them wait for prompts; lets a session's wake cost nothing
    /// while none does.
    watching: AtomicUsize,
    wake: Wake,
    /// What each computer was last shown of each prompt it may decide.
    looks: Mutex<BTreeMap<(Uuid, Named), Looked>>,
    answered: Mutex<VecDeque<((Uuid, Uuid), Answered)>>,
    /// The prompts an answer is being applied to. Each is held apart, so that
    /// a session slow to take its answer holds up no other's.
    applying: Mutex<BTreeMap<Named, Arc<Mutex<()>>>>,
    /// How many answers of each computer are past the look at whether it may
    /// answer, and not yet with their session.
    handing: Mutex<BTreeMap<Uuid, usize>>,
    /// Told as one of them is.
    handed: Condvar,
    /// Held while whom the person allows changes.
    setting: Mutex<()>,
    /// Whether what an earlier daemon settled was kept for this one.
    restored: Mutex<bool>,
    /// When each computer's watches last read what waits, or will.
    paced: Mutex<BTreeMap<Uuid, Instant>>,
    /// How often a watch read what waits.
    #[cfg(test)]
    reads: AtomicUsize,
}

/// What a computer was shown of one prompt's session, as a [`Look`].
#[derive(Default)]
struct Looked {
    last: Option<(Uuid, Shown)>,
    /// What it was shown before it was first told to decide again: the next
    /// look has to hold what came since.
    before: Option<Shown>,
    /// Why it was told that already, each of which happens once.
    again: BTreeSet<Why>,
}

impl Offers {
    /// Tells whoever watches that the prompts to offer may have changed.
    pub(in crate::host) fn changed(&self) {
        if self.watching.load(Ordering::Acquire) > 0 {
            self.wake.notify();
        }
    }

    fn looks(&self) -> MutexGuard<'_, BTreeMap<(Uuid, Named), Looked>> {
        self.looks.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn answered(&self) -> MutexGuard<'_, VecDeque<((Uuid, Uuid), Answered)>> {
        self.answered.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Calls `apply` once no other answer to `prompt` is being applied.
    fn one_at_a_time<T>(&self, prompt: &Named, apply: impl FnOnce() -> T) -> T {
        let applying = || self.applying.lock().unwrap_or_else(|p| p.into_inner());
        let turn = Arc::clone(applying().entry(prompt.clone()).or_default());
        let applied = {
            let _turn = turn.lock().unwrap_or_else(|p| p.into_inner());
            apply()
        };
        let mut applying = applying();
        // Only this one and the map's own are left: nobody waits for it.
        if Arc::strong_count(&turn) == 2 {
            applying.remove(prompt);
        }
        applied
    }

    /// Counts an answer of `peer` as being handed over until this is dropped. It
    /// is taken before the look at whether `peer` may answer.
    fn hand_over(&self, peer: Uuid) -> Handing<'_> {
        let mut handing = self.handing.lock().unwrap_or_else(|p| p.into_inner());
        *handing.entry(peer).or_default() += 1;
        Handing(self, peer)
    }

    /// Waits until no answer of `peer` is being handed over. One that takes
    /// longer than `within` has expired by then, and its session refuses it.
    fn until_handed_over(&self, peer: Uuid, within: Duration) {
        let handing = self.handing.lock().unwrap_or_else(|p| p.into_inner());
        let busy = |handing: &mut BTreeMap<Uuid, usize>| handing.contains_key(&peer);
        drop(self.handed.wait_timeout_while(handing, within, busy));
    }

    /// Keeps what an earlier daemon settled from being forgotten before every
    /// session it is about had time to come back. Once for each daemon, before
    /// anything is settled or offered.
    pub(super) fn restore_settled(
        &self,
        registry: &crate::host::model::Registry,
        now: u64,
    ) -> Result<(), String> {
        let mut restored = self.restored.lock().unwrap_or_else(|p| p.into_inner());
        if !*restored {
            let since = now.saturating_sub(SETTLED_RETENTION_MS / 2);
            registry.restore_settled_prompts(now, RESTORED_RETENTION_MS, since)?;
            *restored = true;
        }
        Ok(())
    }

    /// Waits until a watch of `peer` may read what waits, [`PACE`] after its
    /// last one did on whatever connection. The first after a quiet second may
    /// at once.
    fn pace(&self, peer: Uuid) -> Result<(), ProtocolError> {
        let wait = {
            let mut paced = self.paced.lock().unwrap_or_else(|p| p.into_inner());
            let now = Instant::now();
            let next = paced.get(&peer).map_or(now, |last| now.max(*last + PACE));
            let wait = next - now;
            // Only a computer that watches over and over gets this far behind.
            if wait > RELAY_WATCH {
                return Err(ProtocolError::daemon_busy());
            }
            paced.insert(peer, next);
            wait
        };
        std::thread::sleep(wait);
        Ok(())
    }

    fn watch(&self) -> Watching<'_> {
        self.watching.fetch_add(1, Ordering::AcqRel);
        Watching(self)
    }
}

/// How long a stop waits for an answer being handed over: until that expired,
/// with room for what comes between the look and the send.
const HANDED_OVER: Duration = Duration::from_millis(super::ANSWER_DELIVERY_MS + 2_000);

struct Handing<'a>(&'a Offers, Uuid);

impl Drop for Handing<'_> {
    fn drop(&mut self) {
        let mut handing = self.0.handing.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(count) = handing.get_mut(&self.1) {
            *count -= 1;
            if *count == 0 {
                handing.remove(&self.1);
            }
        }
        self.0.handed.notify_all();
    }
}

struct Watching<'a>(&'a Offers);

impl Drop for Watching<'_> {
    fn drop(&mut self) {
        self.0.watching.fetch_sub(1, Ordering::AcqRel);
    }
}

fn internal(error: impl ToString) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::Internal, error.to_string(), false)
}

fn denied(message: &str) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::PermissionDenied, message, false)
}

/// Records which automations of `peer` may answer the prompts here, as the
/// person asked over `client`. The caller has already refused a connection
/// that acts for an agent.
///
/// What waits as one is allowed that wasn't stays the person's, as when one
/// here is turned on, also if another computer was deciding it. So stopping one
/// and allowing it again starts over, as another choice of it does.
pub(in crate::host) fn set_allowed(
    host: &SharedHost,
    client: ClientId,
    peer: Uuid,
    deciders: Vec<Decider>,
) -> Result<Reply, ProtocolError> {
    if host.peers().linked(client) {
        return Err(denied(
            "Only a person lets a linked computer answer the prompts here",
        ));
    }
    if deciders.len() > MAX_DECIDERS {
        return Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            format!("At most {MAX_DECIDERS} automations of a computer answer the prompts here"),
            false,
        ));
    }
    let deciders: Vec<Decider> = deciders
        .into_iter()
        .map(|decider| Decider {
            name: decider.name.chars().take(NAME_CHARS).collect(),
            ..decider
        })
        .collect();
    let offers = host.services().prompt_offers();
    let _setting = offers.setting.lock().unwrap_or_else(|p| p.into_inner());
    let Some(allowed) = trust::prompt_deciders(peer)? else {
        return if deciders.is_empty() {
            Ok(Reply::Set)
        } else {
            Err(trust::not_linked())
        };
    };
    // Before anything that waits is left to the person for it.
    let ended = trust::ended_deciders(peer, &deciders)?;
    if !ended.is_empty() {
        return Ok(Reply::Stopped(ended));
    }
    let was = |decider: &Decider| {
        let mut allowed = allowed.iter();
        allowed.any(|allowed| {
            (allowed.automation, allowed.choice) == (decider.automation, decider.choice)
        })
    };
    let gains = !deciders.iter().all(was);
    // Before it is allowed, so that nothing waiting now is offered to it.
    if gains {
        let registry = agent_execution::registry(host).map_err(internal)?;
        let now = super::now().map_err(internal)?;
        let waiting = offered(host, &registry, now).map_err(internal)?;
        keep_settled(&registry, &waiting, now).map_err(internal)?;
        offers.looks().retain(|(looked, _), _| *looked != peer);
    }
    let ended = trust::set_prompt_deciders(peer, deciders)?;
    if !ended.is_empty() {
        return Ok(Reply::Stopped(ended));
    }
    offers.changed();
    Ok(Reply::Set)
}

/// Stops the linked computer `peer` answering the prompts here, as the person
/// asked over `client`, whether or not that computer can be reached. Once this
/// returns none of its answers lands any more: one on its way is refused, and
/// one already being handed to its session is waited for. The caller has
/// already refused a connection that acts for an agent.
pub(in crate::host) fn stop(
    host: &SharedHost,
    client: ClientId,
    peer: Uuid,
) -> Result<(), ProtocolError> {
    if host.peers().linked(client) {
        return Err(denied(
            "Only a person stops a linked computer answering the prompts here",
        ));
    }
    let offers = host.services().prompt_offers();
    {
        let _setting = offers.setting.lock().unwrap_or_else(|p| p.into_inner());
        if trust::stop_prompt_deciders(peer)? {
            offers.changed();
        }
    }
    offers.until_handed_over(peer, HANDED_OVER);
    Ok(())
}

/// Serves the linked computer that `client` was proved for.
pub(in crate::host) fn serve(
    host: &SharedHost,
    client: ClientId,
    request: Request,
) -> Result<Reply, ProtocolError> {
    let by = match &request {
        Request::SetAllowed { .. } => {
            return Err(denied(
                "Only a person lets a linked computer answer the prompts here",
            ));
        }
        Request::Watch { by, .. }
        | Request::Look { by, .. }
        | Request::Leave { by, .. }
        | Request::Answer(Answer { by, .. }) => *by,
    };
    let Some(asker) = Asker::proved(host, client, by)? else {
        return Ok(Reply::NotAllowed);
    };
    let registry = agent_execution::registry(host).map_err(internal)?;
    match request {
        Request::SetAllowed { .. } => unreachable!("refused above"),
        Request::Watch { seen, .. } => asker.watch(&registry, seen.as_deref()),
        Request::Look { prompt, .. } => asker.look(&registry, prompt),
        Request::Answer(answer) => asker.answer_once(&registry, answer),
        Request::Leave { prompt, why, .. } => asker.leave(&registry, &prompt, why),
    }
}

/// A linked computer's automation that the record here lets answer prompts.
struct Asker<'a> {
    host: &'a SharedHost,
    client: ClientId,
    peer: Uuid,
    automation: Uuid,
    /// How the history here names it.
    decider: LinkedDecider,
    /// How the notes here call it.
    name: String,
    /// The most a look at one prompt may take.
    look_bytes: usize,
}

impl<'a> Asker<'a> {
    fn proved(
        host: &'a SharedHost,
        client: ClientId,
        automation: Uuid,
    ) -> Result<Option<Self>, ProtocolError> {
        let peer = relaying(host, client)?;
        let Some(decider) = trust::prompt_decider(peer, automation)? else {
            return Ok(None);
        };
        let computer = trust::computer_at(&trust::trust_path()?, peer);
        Ok(Some(Self {
            host,
            client,
            peer,
            automation,
            name: format!("{} on {computer}", decider.name),
            decider: LinkedDecider {
                peer,
                computer,
                automation,
                name: decider.name,
            },
            look_bytes: REPLY_BYTES,
        }))
    }

    /// Whether it may still do what it was let do when it asked.
    fn is_allowed(&self) -> Result<bool, ProtocolError> {
        let peer = relaying(self.host, self.client)?;
        Ok(trust::prompt_decider(peer, self.automation)?.is_some())
    }

    fn by(&self) -> By {
        By {
            automation: self.automation,
            firing: None,
            agent: None,
        }
    }

    fn watch(
        &self,
        registry: &agent_execution::SharedRegistry,
        seen: Option<&str>,
    ) -> Result<Reply, ProtocolError> {
        let offers = self.host.services().prompt_offers();
        let _watching = offers.watch();
        let deadline = Instant::now() + RELAY_WATCH;
        loop {
            offers.pace(self.peer)?;
            // Read before looking, so a prompt that appears meanwhile ends the
            // wait below.
            let observed = offers.wake.generation().unwrap_or_default();
            if !self.is_allowed()? {
                return Ok(Reply::NotAllowed);
            }
            // Refused rather than answered, so the linked computer waits
            // before asking a stopping daemon again.
            if self.host.shutting_down() {
                return Err(ProtocolError::daemon_shutdown_committed());
            }
            let now = super::now().map_err(internal)?;
            #[cfg(test)]
            offers.reads.fetch_add(1, Ordering::Relaxed);
            let waiting = waiting(&offered(self.host, registry, now).map_err(internal)?);
            if seen != Some(waiting.seen.as_str()) {
                return Ok(Reply::Waiting(waiting));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(Reply::Unchanged);
            }
            offers.wake.wait(observed, Some(left.min(IDLE_RECHECK)));
        }
    }

    /// The prompt `named` names, while it is this automation's to decide.
    fn offered(
        &self,
        registry: &agent_execution::SharedRegistry,
        named: &Named,
    ) -> Result<Option<(Key, chat::Request)>, ProtocolError> {
        let now = super::now().map_err(internal)?;
        let mut offered = offered(self.host, registry, now)
            .map_err(internal)?
            .into_iter();
        Ok(offered.find(|prompt| name(prompt) == *named))
    }

    fn look(
        &self,
        registry: &agent_execution::SharedRegistry,
        named: Named,
    ) -> Result<Reply, ProtocolError> {
        let Some((key, request)) = self.offered(registry, &named)? else {
            return Ok(Reply::Gone);
        };
        let offers = self.host.services().prompt_offers();
        let place = (self.peer, named);
        let before = offers
            .looks()
            .get(&place)
            .and_then(|looked| looked.before.clone());
        let described = context(
            self.host,
            registry,
            key.0,
            &request,
            before.as_ref(),
            String::new(),
        );
        let (context, shown) = match described {
            Ok(described) => described,
            Err(Undescribed::Gone(error)) => {
                tracing::debug!(%error, session = %key.0, "a prompt can no longer be answered");
                return Ok(Reply::Gone);
            }
            Err(Undescribed::Unread(error)) => {
                tracing::warn!(%error, session = %key.0, "a prompt's session could not be read");
                return Ok(Reply::Unread);
            }
            Err(Undescribed::MovedOn(error)) => {
                tracing::debug!(%error, session = %key.0, "a prompt's session moved on");
                self.leave(registry, &place.1, Some(MOVED_ON.into()))?;
                return Ok(Reply::Gone);
            }
        };
        let id = Uuid::new_v4();
        let look = Look { id, context };
        if serde_json::to_vec(&look).map_err(internal)?.len() > self.look_bytes {
            let why = "It is too long to send to another computer";
            self.leave(registry, &place.1, Some(why.into()))?;
            return Ok(Reply::Gone);
        }
        // Reading the session can take a while, and a stop meanwhile was
        // acknowledged.
        if !self.is_allowed()? {
            return Ok(Reply::NotAllowed);
        }
        let waiting: BTreeSet<Named> = waiting_prompts(self.host)
            .into_iter()
            .flat_map(|(session, _, requests)| {
                requests.into_iter().map(move |request| Named {
                    session,
                    digest: digest(&request),
                })
            })
            .collect();
        let mut looks = offers.looks();
        looks.retain(|(_, named), _| waiting.contains(named));
        looks.entry(place).or_default().last = Some((id, shown));
        Ok(Reply::Look(Box::new(look)))
    }

    /// Applies `answer` unless it was before.
    fn answer_once(
        &self,
        registry: &agent_execution::SharedRegistry,
        answer: Answer,
    ) -> Result<Reply, ProtocolError> {
        let offers = self.host.services().prompt_offers();
        let id = (self.peer, answer.id);
        let prompt = answer.prompt.clone();
        // One at a time, so one sent again meanwhile finds what became of the
        // first, and of two computers' the second finds the prompt answered.
        offers.one_at_a_time(&prompt, || {
            let known = |(known, _): &&((Uuid, Uuid), Answered)| *known == id;
            if let Some((_, answered)) = offers.answered().iter().find(known) {
                return Ok(Reply::Answered(answered.clone()));
            }
            let _handing = offers.hand_over(self.peer);
            // It may have been stopped while another's was applied.
            if !self.is_allowed()? {
                return Ok(Reply::NotAllowed);
            }
            if mailbox::refuses_for_update(self.host) {
                return Err(ProtocolError::daemon_busy());
            }
            let Some(became) = self.apply(registry, answer)? else {
                return Ok(Reply::DecideAgain);
            };
            let mut answered = offers.answered();
            if answered.len() >= REMEMBERED {
                answered.pop_front();
            }
            answered.push_back((id, became.clone()));
            Ok(Reply::Answered(became))
        })
    }

    /// What became of `answer`, or `None` when it has to be decided again.
    fn apply(
        &self,
        registry: &agent_execution::SharedRegistry,
        answer: Answer,
    ) -> Result<Option<Answered>, ProtocolError> {
        let Some((key, expected)) = self.offered(registry, &answer.prompt)? else {
            return Ok(Some(
                if let Some((key, request)) = waits(self.host, &answer.prompt) {
                    let why = "The prompt is no longer another computer's to answer";
                    // Once for each look, so that no computer can fill the history.
                    let place = (self.peer, answer.prompt.clone());
                    if self.shown(&answer).is_some() {
                        self.host.services().prompt_offers().looks().remove(&place);
                        let now = super::now().map_err(internal)?;
                        let by = self.by();
                        self.record(
                            registry,
                            shared::Decision {
                                outcome: Outcome::Withdrawn,
                                reason: why.into(),
                                ..decision(&key, &request, by, now)
                            },
                        );
                    }
                    unanswered(Outcome::Withdrawn, why)
                } else {
                    unanswered(
                        Outcome::Superseded,
                        "The prompt was answered before the automation's answer reached it",
                    )
                },
            ));
        };
        let now = super::now().map_err(internal)?;
        let ruled = match shared::resolve(&expected, &answer.verdict) {
            Ok(resolution) if grants(resolution.outcome) => {
                let looked = self.shown(&answer);
                let Some(shown) = looked else {
                    // As after this daemon restarted: what was written since
                    // can't be told.
                    return Ok(None);
                };
                let resolution = resolution.held(shown.hold());
                if grants(resolution.outcome) {
                    match self.unread_since(registry, &key, &expected, &answer, shown) {
                        Some(Unheard::DecideAgain) => return Ok(None),
                        Some(Unheard::Left(outcome, why)) => Ok(shared::Resolution {
                            outcome,
                            answer: None,
                            action: None,
                            reason: why.into(),
                        }),
                        None => Ok(resolution),
                    }
                } else {
                    Ok(resolution)
                }
            }
            other => other,
        };
        let (mut ruling, reply) = match ruled {
            Ok(resolution) => (
                shared::Decision {
                    outcome: resolution.outcome,
                    action: resolution.action,
                    reason: resolution.reason,
                    ..decision(&key, &expected, self.by(), now)
                },
                resolution.answer,
            ),
            Err(error) => (failed(&key, &expected, &error, self.by(), now), None),
        };
        shared::fit_reason(&mut ruling.reason);
        let kept = Kept::record(registry, &key, &expected, now).map_err(internal)?;
        let (ruling, refused) = session::give(
            self.host,
            kept,
            |key| self.is_allowed().unwrap_or(false) && is_elsewheres(self.host, registry, key.0),
            reply,
            ruling,
            &self.name,
        );
        if refused {
            session::say(self.host, expected, &ruling, &self.name);
        }
        let answered = Answered {
            outcome: ruling.outcome,
            action: ruling.action.clone(),
            reason: ruling.reason.clone(),
        };
        self.record(registry, ruling);
        Ok(Some(answered))
    }

    /// Keeps `decision` in this device's own history, whatever the linked
    /// computer keeps of it. Its reason can be that computer's own words, so
    /// it takes no more than a line of the history.
    fn record(&self, registry: &agent_execution::SharedRegistry, mut decision: shared::Decision) {
        shared::fit_reason(&mut decision.reason);
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        if let Err(error) = registry.record_linked_decision(decision, &self.decider) {
            tracing::warn!(%error, "cannot record what a linked computer did about a prompt");
        }
    }

    /// What this computer was shown in the look `answer` was decided on, if
    /// that is still its last.
    fn shown(&self, answer: &Answer) -> Option<Shown> {
        let offers = self.host.services().prompt_offers();
        let looks = offers.looks();
        let (id, shown) = looks
            .get(&(self.peer, answer.prompt.clone()))?
            .last
            .as_ref()?;
        (*id == answer.look).then(|| shown.clone())
    }

    /// Whether something the automation wasn't `shown` stands against a yes,
    /// as [`super::Handle::take_up`] has it for one of this computer's own.
    fn unread_since(
        &self,
        registry: &agent_execution::SharedRegistry,
        key: &Key,
        expected: &chat::Request,
        answer: &Answer,
        shown: Shown,
    ) -> Option<Unheard> {
        let wrote = wrote_since(self.host, registry, key.0, &expected.id, &shown);
        if let Err(error) = &wrote {
            tracing::warn!(%error, session = %key.0, "a prompt's session could not be read before answering it");
        }
        let why = match wrote {
            Ok(Since::Nothing) => return None,
            Ok(Since::Unknown) => Why::Other,
            Ok(Since::Theirs | Since::TakenBack) | Err(_) => Why::Person,
        };
        let offers = self.host.services().prompt_offers();
        let mut looks = offers.looks();
        let looked = looks.entry((self.peer, answer.prompt.clone())).or_default();
        if looked.again.insert(why) {
            looked.before.get_or_insert(shown);
            looked.last = None;
            return Some(Unheard::DecideAgain);
        }
        match wrote {
            Ok(Since::Theirs) => Some(Unheard::Left(Outcome::Deferred, WROTE)),
            Ok(Since::TakenBack) => Some(Unheard::Left(Outcome::Deferred, TOOK_BACK)),
            Err(_) => Some(Unheard::Left(Outcome::Failed, UNREAD)),
            // What nobody is known to have written sends it back only once.
            Ok(Since::Unknown | Since::Nothing) => None,
        }
    }

    fn leave(
        &self,
        registry: &agent_execution::SharedRegistry,
        named: &Named,
        why: Option<String>,
    ) -> Result<Reply, ProtocolError> {
        // As an answer is, so that one sent several times is recorded once, and
        // one that finds the prompt answered isn't.
        let offers = self.host.services().prompt_offers();
        offers.one_at_a_time(named, || {
            if !self.is_allowed()? {
                return Ok(Reply::NotAllowed);
            }
            if let Some((key, request)) = self.offered(registry, named)? {
                self.leave_for_person(registry, &key, &request, why.as_deref())?;
            }
            Ok(Reply::Left)
        })
    }

    fn leave_for_person(
        &self,
        registry: &agent_execution::SharedRegistry,
        key: &Key,
        request: &chat::Request,
        why: Option<&str>,
    ) -> Result<(), ProtocolError> {
        let now = super::now().map_err(internal)?;
        Kept::record(registry, key, request, now).map_err(internal)?;
        let left = if let Some(why) = why {
            let mut left = failed(key, request, why, self.by(), now);
            shared::fit_reason(&mut left.reason);
            session::say(self.host, request.clone(), &left, &self.name);
            left
        } else {
            shared::Decision {
                outcome: Outcome::Deferred,
                reason: "It gave no reason".into(),
                ..decision(key, request, self.by(), now)
            }
        };
        self.record(registry, left);
        Ok(())
    }
}

/// What became of a yes that something written since stands against.
enum Unheard {
    DecideAgain,
    Left(Outcome, &'static str),
}

/// Whether `outcome` lets the session go on.
fn grants(outcome: Outcome) -> bool {
    matches!(outcome, Outcome::Approved | Outcome::Answered)
}

fn unanswered(outcome: Outcome, reason: &str) -> Answered {
    Answered {
        outcome,
        action: None,
        reason: reason.into(),
    }
}

fn name((key, request): &(Key, chat::Request)) -> Named {
    Named {
        session: key.0,
        digest: digest(request),
    }
}

/// `offered` as a watch gives them: as many as one reply carries.
fn waiting(offered: &[(Key, chat::Request)]) -> Waiting {
    let mut names = Vec::new();
    let mut left = REPLY_BYTES;
    let mut prompts = Vec::new();
    for offer in offered {
        let prompt = name(offer);
        names.push(format!("{} {}", prompt.session, prompt.digest));
        let waits = Waits {
            prompt,
            request: shared::without_secrets(&offer.1),
        };
        let bytes = serde_json::to_vec(&waits).map_or(usize::MAX, |json| json.len());
        if let Some(rest) = left.checked_sub(bytes) {
            left = rest;
            prompts.push(waits);
        }
    }
    Waiting {
        seen: crate::digest::sha256_hex(names.join("\n")),
        prompts,
    }
}

/// The prompt `named` names while it waits, whoever may answer it.
fn waits(host: &SharedHost, named: &Named) -> Option<(Key, chat::Request)> {
    let (session, _, requests) = waiting_prompts(host)
        .into_iter()
        .find(|(session, _, _)| *session == named.session)?;
    let mut requests = requests.into_iter();
    let request = requests.find(|request| digest(request) == named.digest)?;
    Some(((session, request.id.clone()), request))
}

/// The prompts waiting here that an automation elsewhere may decide: those no
/// automation here covers and nobody left for the person.
///
/// It keeps the others the person's first, so that none is ever forgotten and
/// offered while it waits: the ones no automation may decide, and the ones
/// kept long enough ago that they would soon be forgotten.
fn offered(
    host: &SharedHost,
    registry: &agent_execution::SharedRegistry,
    now: u64,
) -> Result<Vec<(Key, chat::Request)>, String> {
    let (mut offered, mut keep) = (Vec::new(), Vec::new());
    let waiting = waiting_prompts(host);
    if waiting.is_empty() {
        return Ok(offered);
    }
    {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let offers = host.services().prompt_offers();
        offers.restore_settled(&registry, now)?;
        let sessions = Sessions::read(host, &registry)?;
        let (settled, complete) = registry.settled_prompts(now, RESTORED_RETENTION_MS)?;
        for (session, directory, requests) in waiting {
            let Some(off) = sessions.off(&registry, session, &directory)? else {
                continue;
            };
            for request in requests {
                let settled_ms = settled
                    .iter()
                    .filter(|kept| {
                        kept.session == session
                            && ledger::stays_settled(&kept.request_id, &kept.request, &request)
                    })
                    .map(|kept| kept.at_ms)
                    .max();
                let prompt = ((session, request.id.clone()), request);
                // Where not all of what was settled can be read, nothing says
                // that this wasn't.
                let theirs = off || prompt.1.only_a_person_answers() || !complete;
                match settled_ms {
                    Some(at) if now.saturating_sub(at) >= SETTLED_RETENTION_MS / 2 => {
                        keep.push(prompt);
                    }
                    Some(_) => {}
                    None if theirs => keep.push(prompt),
                    None => offered.push(prompt),
                }
            }
        }
    }
    keep_settled(registry, &keep, now)?;
    Ok(offered)
}

/// Which sessions' prompts go to an automation elsewhere.
struct Sessions {
    answerers: Vec<Answerer>,
    own: Vec<Uuid>,
    places: Places,
    opt_outs: BTreeSet<TerminalId>,
}

impl Sessions {
    fn read(host: &SharedHost, registry: &crate::host::model::Registry) -> Result<Self, String> {
        // Where answering never started, none here decides anything however it
        // is set. A daemon still reopening the workspace is about to start it.
        let runs = super::handle(host).is_some() || crate::host::workspace_reopening(host);
        let answerers = if runs {
            registry.prompt_answerers()?
        } else {
            Vec::new()
        };
        Ok(Self {
            own: registry.prompt_answering_automations()?,
            places: Places::new(registry, &answerers)?,
            opt_outs: registry.prompt_opt_outs()?.into_iter().collect(),
            answerers,
        })
    }

    /// Whether answering is turned off for `session`. `None` when its prompts
    /// are an automation's here, or it is one's own.
    fn off(
        &self,
        registry: &crate::host::model::Registry,
        session: TerminalId,
        directory: &std::path::Path,
    ) -> Result<Option<bool>, String> {
        if answers_prompts(registry, session, &self.own)?
            || route(&self.answerers, self.places.project(directory).as_deref()).is_some()
        {
            return Ok(None);
        }
        let lineage = registry
            .session_lineage(session)?
            .map_or(session, |lineage| lineage.0);
        Ok(Some(
            self.opt_outs.contains(&session) || self.opt_outs.contains(&lineage),
        ))
    }
}

/// Whether an automation elsewhere may still answer the prompts of `session`.
fn is_elsewheres(
    host: &SharedHost,
    registry: &agent_execution::SharedRegistry,
    session: TerminalId,
) -> bool {
    let directory = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let Some(record) = state.chats.get(&session) else {
            return false;
        };
        record.session().launch.recipe.working_directory.clone()
    };
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    Sessions::read(host, &registry)
        .and_then(|sessions| sessions.off(&registry, session, &directory))
        .is_ok_and(|off| off == Some(false))
}

/// Keeps what was left for the person from being forgotten while it waits, as
/// [`Asker::watch`] does while a computer watches.
pub(super) fn keep_left(
    host: &SharedHost,
    registry: &agent_execution::SharedRegistry,
    now: u64,
) -> Result<(), String> {
    if trust::prompts_decided_elsewhere().map_err(|error| error.message)? {
        offered(host, registry, now)?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "remote_tests.rs"]
mod tests;
