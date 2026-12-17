//! Leaves messages for sessions and hands them to live conversations.
//!
//! Sending needs no authority over the recipient: like a directory read, a
//! message gives the sender no control of the session that receives it. The
//! recipient decides what to do with it, as with any prompt.
//!
//! The courier gives a message to an idle conversation as a prompt. A busy
//! one whose agent takes a steered message into its turn as it is sent, as
//! Antigravity's does, has it steered into the running turn, as the person's
//! own steered message would be, so an agent that works one turn for hours
//! still hears from other sessions while it works. A busy one whose agent
//! takes no such steer, or whose turn answers a correlated run, receives it
//! after its turn. Either way the courier never
//! answers a question meant for the user, and it acts as an execution
//! client, not as a person, so delivering never takes over a delegated
//! agent. Sending hands the message over at once where it can, so the
//! sender learns how it arrived.
//!
//! What the person wrote during a turn goes before any message: the courier
//! neither starts nor steers a turn while the provider holds a message they
//! queued, and waits a while for a window holding follow-ups for a provider
//! with no queue to send them. Every message waiting for a conversation then
//! arrives in one prompt, so several cost the conversation one turn, or one
//! steer, rather than one each.
//!
//! A conversation a usage limit stops is idle yet takes nothing, so the
//! courier also judges which ones a limit stops. It holds their messages, and
//! tells every surface showing such a conversation that it is limited and
//! until when, so the daemon gives one account of a limit everywhere.

mod account_watch;
mod compact;
mod devices;
pub(super) use compact::{compact, status as compaction_status};
pub(in crate::host) use devices::{links_changed, reached as device_reached};
mod hook;
pub(in crate::host) use hook::{Proof as TerminalHookProof, take as take_for_hook};
pub(in crate::host) mod relay;
mod wait;

use super::{SharedHost, SharedRegistry, caller, directory, registry};
use crate::{
    agent_execution::{
        AcceptanceError, Accepted, Authority, Lineage, Origin,
        directory::{Member, Scope, UsageLimit},
        mailbox::{
            Delivery, FramedPrompt, Handed, Handoff, Inbox, Message, Outgoing, Party, Reach,
            Receipt, Recognizer, Seal, Sent, State, Taken, To,
        },
    },
    chat::{self, runtime::Rejection},
    host::{
        chat::Availability,
        model::{ClaimOutcome, ConversationClaim, DeliveredFrames, MessageHandoff},
    },
    model::{MessageId, RunId, TerminalId},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{Arc, Mutex, TryLockError, Weak},
    thread::JoinHandle,
    time::{Duration, Instant},
};

#[cfg(test)]
use std::sync::Condvar;

/// When the courier looks again after a pass, a queued run or a handoff
/// failed, or while it cannot watch the account files for a usage limit to
/// lift. Everything else that lets a message advance wakes it: a
/// conversation or terminal starting, settling or leaving, a window releasing
/// the person's follow-ups, an account file changing, or a deadline.
const RETRY: Duration = Duration::from_secs(15);
const CLAIM_LOCK_RETRY: Duration = Duration::from_millis(50);
const CLAIM_WARNING_INTERVAL: Duration = Duration::from_secs(300);
/// Only used when the courier cannot start a thread to wait for an answer.
const ANSWER_RECHECK: Duration = Duration::from_secs(1);
/// How long a courier pass waits for an idle conversation's answer to a
/// prompt, beyond which the answer is taken when it comes.
const ANSWER_WAIT: Duration = Duration::from_secs(10);
/// How long a sender's own hand-over waits to learn how its message arrived,
/// holding control admission meanwhile; the answer is taken when it comes,
/// and the receipt says the message was handed over.
const SENDING_WAIT: Duration = Duration::from_secs(2);

/// How long a hand-over waits for the conversation's answer, by how it is
/// given the messages, before taking the answer when it comes.
#[derive(Clone, Copy)]
struct Waits {
    prompt: Duration,
    steer: Duration,
}

impl Waits {
    /// A courier pass: an idle conversation answers a prompt at once, while
    /// a steer's provider can take long, which other deliveries do not wait
    /// for.
    const PASS: Self = Self {
        prompt: ANSWER_WAIT,
        steer: Duration::ZERO,
    };
    /// A sender's own hand-over, which `cagents send` waits for.
    const SENDING: Self = Self {
        prompt: SENDING_WAIT,
        steer: SENDING_WAIT,
    };

    fn of(self, entry: chat::runtime::CourierEntry) -> Duration {
        match entry {
            chat::runtime::CourierEntry::Prompt => self.prompt,
            chat::runtime::CourierEntry::Steer => self.steer,
        }
    }
}
/// The longest the courier waits, once a conversation is idle, for a window
/// to send the follow-ups the person wrote during its turn, which go before
/// any message from another session. A window sends them the moment it sees
/// the turn end; this bounds the wait on one that crashed or cannot.
const PERSON_FIRST: Duration = Duration::from_secs(20);
/// How often the courier forgets messages past their retention.
const PRUNE_EVERY: Duration = Duration::from_secs(60 * 60);
/// The shortest ID prefix a session can be named by, so a typo does not reach
/// a stranger that happens to share one character.
pub(super) const MIN_HANDLE: usize = 4;

/// Resolve exact predecessors for a resumed conversation. A sibling or a
/// separately opened transcript does not inherit delivery evidence.
pub(in crate::host) fn recognizer(
    host: &SharedHost,
    session: TerminalId,
) -> Option<Arc<Recognizer>> {
    let (seal, frames, registry) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        (
            state.mailbox_seal.clone()?,
            state.delivered_frames.clone(),
            state.execution_registry.clone(),
        )
    };
    let Some(frames) = frames else {
        return Some(Arc::new(seal.recognizer()));
    };
    let mut recipients = vec![session];
    if let Some(registry) = registry {
        match registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .notice_predecessors(session)
        {
            Ok(predecessors) => recipients.extend(predecessors),
            Err(error) => tracing::warn!(%session, %error, "cannot verify mailbox predecessors"),
        }
    }
    Some(Arc::new(frames.recognizer(&seal, recipients)))
}

/// A managed message can wait for the agent to reopen under a different
/// session ID. Record its evidence only once the dispatcher has that owner.
pub(super) fn deliver_run(
    host: &SharedHost,
    session: TerminalId,
    run: RunId,
    handle: &chat::runtime::Handle,
    text: String,
) -> Result<(), Rejection> {
    let (seal, frames) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        (state.mailbox_seal.clone(), state.delivered_frames.clone())
    };
    if let (Some(seal), Some(frames)) = (seal, frames)
        && handle.accepts_mailbox_evidence()
    {
        let prompt = seal.unseal_run(&text).ok_or_else(|| {
            Rejection::Refused("The queued mailbox prompt could not be verified".into())
        })?;
        return deliver_recorded(Some(host), &frames, &seal, session, handle, run, prompt);
    }
    super::submit_work(Some(host), session, handle, || {
        handle.command_for_run(
            run,
            chat::Command::Prompt {
                text,
                attachments: Vec::new(),
                mode: chat::PromptMode::Send,
            },
        )
    })
}

fn deliver_recorded(
    host: Option<&SharedHost>,
    frames: &DeliveredFrames,
    seal: &Seal,
    session: TerminalId,
    handle: &chat::runtime::Handle,
    run: RunId,
    prompt: FramedPrompt,
) -> Result<(), Rejection> {
    let evidence = prompt.evidence(seal, session);
    let digest = evidence.digest;
    let inserted = frames
        .record(session, &evidence)
        .map_err(|error| Rejection::Refused(format!("Cannot record mailbox delivery: {error}")))?;
    let result = super::submit_work(host, session, handle, || {
        handle.deliver_mailbox(run, prompt.text, evidence)
    });
    // An ambiguous submission can already be in provider history.
    if matches!(result, Err(Rejection::Refused(_)))
        && inserted
        && let Err(error) = frames.forget(session, digest)
    {
        tracing::warn!(%session, %error, "cannot retire evidence of a refused mailbox prompt");
    }
    result
}

/// Gives the courier's prompt to `session` as `entry` says, recording its
/// evidence first, as [`deliver_recorded`] does, and returns once the
/// conversation has it, with the digest a refusal must retire.
fn begin_recorded(
    frames: &DeliveredFrames,
    seal: &Seal,
    session: TerminalId,
    handle: &chat::runtime::Handle,
    entry: chat::runtime::CourierEntry,
    prompt: FramedPrompt,
    wait: Duration,
) -> Result<(chat::runtime::CourierAnswer, Option<[u8; 32]>), Rejection> {
    let evidence = prompt.evidence(seal, session);
    let digest = evidence.digest;
    let inserted = frames
        .record(session, &evidence)
        .map_err(|error| Rejection::Refused(format!("Cannot record mailbox delivery: {error}")))?;
    let result = handle.begin_courier_prompt(prompt.text, entry, Some(evidence), wait);
    let recorded = inserted.then_some(digest);
    match result {
        Ok(answer) => Ok((answer, recorded)),
        Err(rejection) => {
            if matches!(rejection, Rejection::Refused(_)) {
                forget_refused(frames, session, recorded);
            }
            Err(rejection)
        }
    }
}

/// Retires the evidence of a prompt its conversation refused, which never
/// reached its history.
fn forget_refused(frames: &DeliveredFrames, session: TerminalId, recorded: Option<[u8; 32]>) {
    if let Some(digest) = recorded
        && let Err(error) = frames.forget(session, digest)
    {
        tracing::warn!(%session, %error, "cannot retire evidence of a refused mailbox prompt");
    }
}

/// Sends as an older CLI asks to, without reporting the recipient.
pub(in crate::host) fn send(
    host: &SharedHost,
    authority: &Authority,
    outgoing: Outgoing,
) -> Result<Sent, AcceptanceError> {
    post(host, authority, outgoing).map(|delivery| delivery.sent)
}

/// Leaves a message and reports what its recipient can do with it now.
///
/// A recipient stopped by a usage limit keeps the message until the limit
/// resets, so the sender is not left waiting on a reply that cannot come
/// before then.
pub(in crate::host) fn post(
    host: &SharedHost,
    authority: &Authority,
    outgoing: Outgoing,
) -> Result<Delivery, AcceptanceError> {
    let (delivery, _) = leave(host, authority, outgoing)?;
    wake(host);
    Ok(delivery)
}

/// Runs `work` holding the shared side of the upgrade checkpoint's barrier,
/// which must see every prompt its readiness check admitted. `None`, without
/// running it, once the daemon no longer takes work.
pub(super) fn with_control<T>(host: &SharedHost, work: impl FnOnce() -> T) -> Option<T> {
    with_open_control(host, || (!defers_for_update(host)).then(work)).flatten()
}

/// Finishes already admitted work under the checkpoint barrier while the
/// daemon still serves, including when the update fence defers new starts.
pub(super) fn with_open_control<T>(host: &SharedHost, work: impl FnOnce() -> T) -> Option<T> {
    let gate = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .control_gate
        .clone();
    let _control = gate.shared();
    crate::host::client::ensure_control_open(host).ok()?;
    Some(work())
}

/// Check under control admission before claiming or starting provider work:
/// a confirmed update holds it from its confirmation until it is installed,
/// and the successor starts what was held.
pub(in crate::host) fn defers_for_update(host: &SharedHost) -> bool {
    let courier = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .mailbox
        .clone();
    // A daemon can serve requests after recovery without a background courier.
    // Synchronous admission still has to honor the launch fence and drain.
    courier.as_ref().map_or_else(
        crate::instance::update_holds_new_work,
        Handle::defers_for_update,
    )
}

/// Whether an update has gone past holding new work to saving windows and
/// installing, when the daemon accepts no new work at all. Until then, work
/// it holds is accepted and waits for the update.
pub(in crate::host) fn refuses_for_update(host: &SharedHost) -> bool {
    let courier = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .mailbox
        .clone();
    match courier
        .as_ref()
        .and_then(|courier| courier.0.update_runtime.as_ref())
    {
        Some(runtime) => crate::instance::update_fence_held_in(runtime).unwrap_or_else(|error| {
            tracing::warn!(%error, "cannot check the update fence before accepting work");
            true
        }),
        None if courier.is_some() => false,
        None => crate::instance::update_in_progress(),
    }
}

/// Why an agent did not take a message as a run yet: a confirmed update
/// holds it. The courier hands it over once the update is installed.
const UPDATE_HOLDS: &str =
    "a cagents update holds new turns until it ends, and the agent then takes it as its next run";

/// Leaves a message as `post` does, and has an agent cagents hosts take it as
/// its next run: now, reopening its conversation if its process ended, or
/// once its current work ends.
pub(in crate::host) fn hand(
    host: &SharedHost,
    authority: &Authority,
    outgoing: Outgoing,
) -> Result<Handed, AcceptanceError> {
    let (mut delivery, members) = leave(host, authority, outgoing)?;
    // A reply carried back to the linked device its original came from is
    // that device's to hand over.
    let Some(members) = members else {
        return Ok(Handed {
            delivery,
            agent: None,
        });
    };
    let limited = delivery
        .recipient
        .as_ref()
        .is_some_and(|member| member.limit.is_some());
    let handoff = (|| {
        // The RPC already holds control admission. Leave the posted message
        // pending just as the courier would, including when it could reopen
        // an agent whose provider exited.
        if defers_for_update(host) {
            return Err(UPDATE_HOLDS.into());
        }
        let registry = registry(host)?;
        let seal = host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .mailbox_seal
            .clone()
            .ok_or("The mailbox key is unavailable")?;
        let message = &delivery.sent.message;
        let route = to_agent(host, &registry, &seal, message, limited)?;
        if !matches!(
            &route,
            AgentDelivery::Conversation(None) | AgentDelivery::Managed(None)
        ) {
            return Ok(route);
        }
        // The courier may have handed it over first.
        let Some(agent) = message
            .to
            .lineage
            .map(|lineage| {
                registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .lineage_agent(lineage)
            })
            .transpose()?
            .flatten()
        else {
            return Ok(route);
        };
        let Some(accepted) = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .previous_agent_acceptance(&agent.origin, &message_run(agent.id, message, &seal))?
        else {
            return Ok(route);
        };
        Ok::<_, String>(started(host, &registry, &accepted, message.id))
    })();
    let plain = matches!(
        &handoff,
        Ok(AgentDelivery::Conversation(_) | AgentDelivery::Returned(_))
    );
    let handoff = handoff.map(AgentDelivery::into_receipt);
    if matches!(handoff, Ok(Some(Handoff::Unknown { .. })))
        && let Ok(registry) = registry(host)
    {
        note_read_meanwhile(
            &mut delivery,
            &registry.lock().unwrap_or_else(|p| p.into_inner()),
        );
    }
    // A message no agent's run takes reaches a live conversation now when
    // one takes it, so the sender is told it arrived rather than that it
    // waits.
    if delivery.sent.reach == Reach::Conversation
        && !limited
        && plain
        && let Some(courier) = courier_handle(host)
    {
        match courier.hand_now(host, &delivery.sent.message) {
            Ok(Some((session, taken))) => handed_now(&mut delivery, &members, session, taken),
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(%error, message = %delivery.sent.message.id, "cannot hand a message to its conversation");
            }
        }
    }
    wake(host);
    // The message is left either way; a failure to start its run is how the
    // agent takes it, not a failure to send it.
    let agent = handoff.unwrap_or_else(|reason| {
        delivery
            .sent
            .message
            .to
            .lineage
            .and_then(|lineage| {
                registry(host)
                    .ok()?
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .lineage_agent(lineage)
                    .ok()
                    .flatten()
            })
            .map(|agent| Handoff::Held {
                agent: agent.id,
                reason,
            })
    });
    Ok(Handed { delivery, agent })
}

/// Records in `delivery` that its recipient read the message, if it did
/// while the run cagents gave it to ended unconfirmed: the message arrived,
/// whether or not the run took it.
fn note_read_meanwhile(delivery: &mut Delivery, registry: &crate::host::model::Registry) {
    let message = &mut delivery.sent.message;
    if let Ok(Some(stored)) = registry.message(message.id)
        && stored.state == State::Read
    {
        message.state = State::Read;
        message.to.session = stored.to.session;
    }
}

/// Records in `delivery` that `session`, a conversation of the recipient's,
/// has its message, and how it took it. The recipient is then that session
/// as `members` lists it. The courier can choose another conversation of the
/// lineage than the one the sender was shown, or one that started after the
/// listing was read: no listed session is then the recipient, and the
/// message names the session that has it.
fn handed_now(delivery: &mut Delivery, members: &[Member], session: TerminalId, taken: Taken) {
    let message = &mut delivery.sent.message;
    message.state = State::Delivered;
    message.to.session = Some(session);
    delivery.recipient = members
        .iter()
        .find(|member| member.session.id == session)
        .cloned();
    delivery.taken = Some(taken);
}

/// The run an agent takes `message` as.
fn message_run(
    agent: crate::model::AgentId,
    message: &Message,
    seal: &Seal,
) -> crate::agent_execution::Submit {
    crate::agent_execution::Submit {
        name: None,
        destination: crate::agent_execution::Destination::Existing(agent),
        prompt: seal.seal_run(message),
        idempotency_key: format!("{}{}", crate::host::model::MESSAGE_RUN_KEY, message.id),
    }
}

/// The destination of a message is independent of the sender's receipt.
enum AgentDelivery {
    /// A live conversation can take the message directly.
    Conversation(Option<Handoff>),
    /// A run proved unsent and gave back its message. Plain delivery may
    /// need another attempt if the conversation does not take it now.
    Returned(Handoff),
    /// The run took the message, or it still waits for managed delivery.
    Managed(Option<Handoff>),
    /// A managed attempt failed before the courier could decide its outcome.
    Retry(Handoff),
}

impl AgentDelivery {
    fn into_receipt(self) -> Option<Handoff> {
        match self {
            Self::Conversation(receipt) | Self::Managed(receipt) => receipt,
            Self::Returned(receipt) | Self::Retry(receipt) => Some(receipt),
        }
    }
}

/// Has an agent cagents hosts take this message as its next run. Only an
/// agent a session or the user's CLI owns qualifies, and only until a
/// person takes it over.
fn to_agent(
    host: &SharedHost,
    registry: &SharedRegistry,
    seal: &Seal,
    message: &Message,
    limited: bool,
) -> Result<AgentDelivery, String> {
    let Some(lineage) = message.to.lineage else {
        return Ok(AgentDelivery::Conversation(None));
    };
    let (agent, request, ahead) = {
        let store = registry.lock().unwrap_or_else(|p| p.into_inner());
        let Some(agent) = store.lineage_agent(lineage)? else {
            return Ok(AgentDelivery::Conversation(None));
        };
        // The same judgement that orders a follow-up behind this message.
        if !store.takes_messages_as_runs(&agent)? {
            return Ok(AgentDelivery::Conversation(None));
        }
        if store.agent_has_unverified_run(agent.id)? {
            return Ok(AgentDelivery::Managed(Some(Handoff::Held {
                agent: agent.id,
                reason: "A run was interrupted without proof of its outcome. Only the agent's owner can acknowledge it and continue".into(),
            })));
        }
        let request = message_run(agent.id, message, seal);
        if store
            .previous_agent_acceptance(&agent.origin, &request)?
            .is_some()
        {
            // A pending message with an earlier run here was returned unsent.
            return Ok(AgentDelivery::Conversation(None));
        }
        let ahead = store
            .unfinished_agent_runs(agent.id)?
            .first()
            .map(|run| run.id);
        (agent, request, ahead)
    };
    let Some(crate::agent_execution::HostedSession::Chat(session)) = &agent.session else {
        return Ok(AgentDelivery::Conversation(None));
    };
    // What the person wrote for its conversation goes first, and the message
    // after it, together with any other waiting, as a person's conversation
    // takes messages. Writing does not take the agent over; sending does.
    if host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .held_followups
        .contains_key(&session.id)
    {
        return Ok(AgentDelivery::Conversation(Some(Handoff::Held {
            agent: agent.id,
            reason: "A person wrote its conversation a prompt; it receives the message after that"
                .into(),
        })));
    }
    if limited {
        // The courier may still find another conversation in the lineage
        // that can take it. The limited one itself is ineligible.
        return Ok(AgentDelivery::Conversation(Some(Handoff::Held {
            agent: agent.id,
            reason: "A usage limit stops its conversation; it receives the message once the limit resets".into(),
        })));
    }
    // A busy agent takes it too, as a run that waits behind its current work:
    // the order of its runs is then the order they were accepted in.
    let handoff = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .hand_message_to_agent(
            message.id,
            session.id,
            &agent.origin,
            &request,
            super::now(),
        );
    let accepted = match handoff {
        Ok(MessageHandoff::Accepted(accepted)) => *accepted,
        // This can be a reply reserved for an asker until its deadline.
        // Let the courier reconsider managed delivery once the hold ends.
        Ok(MessageHandoff::Unavailable) => return Ok(AgentDelivery::Managed(None)),
        Ok(MessageHandoff::Behind) => {
            return Ok(AgentDelivery::Managed(Some(Handoff::Behind {
                agent: agent.id,
            })));
        }
        Ok(MessageHandoff::NoSlot) => {
            return Ok(AgentDelivery::Managed(Some(Handoff::NoSlot {
                agent: agent.id,
            })));
        }
        Ok(MessageHandoff::QueueFull) => {
            return Ok(AgentDelivery::Managed(Some(Handoff::Waiting {
                agent: agent.id,
                behind: ahead,
            })));
        }
        Err(reason) => {
            return Ok(AgentDelivery::Retry(Handoff::Held {
                agent: agent.id,
                reason,
            }));
        }
    };
    super::announce(host, registry);
    Ok(started(host, registry, &accepted, message.id))
}

/// Has every message to `agent` that waits to become one of its runs take
/// its place, before a follow-up accepted after them. An error says why one
/// cannot yet.
///
/// `limited` is whether a usage limit stops the agent's own conversation,
/// as the caller judged it for the follow-up.
pub(super) fn hand_earlier(
    host: &SharedHost,
    registry: &SharedRegistry,
    origin: &crate::agent_execution::Origin,
    agent: crate::model::AgentId,
    limited: bool,
) -> Result<(), String> {
    let seal = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .mailbox_seal
        .clone()
        .ok_or("The mailbox key is unavailable")?;
    // Each pass settles the oldest one, or stops; the bound only guards
    // against a message that settles without leaving the line.
    for _ in 0..=crate::agent_execution::mailbox::MAX_PENDING {
        let Some(message) = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .next_message_in_line(agent, super::now())?
        else {
            return Ok(());
        };
        let why = match to_agent(host, registry, &seal, &message, limited)?.into_receipt() {
            Some(Handoff::Run { .. } | Handoff::Ended { .. } | Handoff::Unknown { .. }) => continue,
            // Settled meanwhile, or not the agent's to take as a run, which
            // the follow-up's own acceptance then decides.
            None => return Ok(()),
            Some(Handoff::NoSlot { .. }) => "every agent slot is taken".to_owned(),
            Some(Handoff::Waiting { .. }) => "the agent's queue of waiting prompts is full".into(),
            Some(Handoff::Behind { .. }) => "an earlier one waits".into(),
            Some(Handoff::Held { reason, .. }) => {
                // The agent may have been interrupted since the caller's
                // first check. Report that refusal with the exact run ID.
                registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .validate_agent_follow_up(origin, agent, None)?;
                reason
            }
        };
        return Err(format!(
            "{}{EARLIER}: {why}. Send this once it has",
            crate::agent_execution::NOT_SENT
        ));
    }
    Ok(())
}

/// Why `hand_earlier` refuses a follow-up.
const EARLIER: &str = "a message sent to this agent earlier has not reached it yet";

/// How the agent takes a message as `accepted`, once cagents tried to start
/// it.
fn started(
    host: &SharedHost,
    registry: &SharedRegistry,
    accepted: &Accepted,
    message: MessageId,
) -> AgentDelivery {
    use crate::agent_execution::State as Run;
    let (agent, run) = (accepted.agent.id, accepted.run.id);
    let reason = match super::start(host, accepted) {
        Ok(start) => return AgentDelivery::Managed(Some(Handoff::Run { agent, run, start })),
        Err(reason) => reason,
    };
    let ended = {
        let store = registry.lock().unwrap_or_else(|p| p.into_inner());
        store.agent_run(run).and_then(|run| {
            let returned = store
                .message(message)?
                .is_some_and(|message| message.state == State::Pending);
            Ok((run.state, run.provider_key.is_some(), returned))
        })
    };
    match ended {
        // Only a run proved never to have reached the provider gives its
        // message back, which then reaches the conversation as a message.
        Ok((_, false, true)) => AgentDelivery::Returned(Handoff::Held { agent, reason }),
        // The provider acknowledged the turn, so the agent took the message
        // as this run, which has since ended without finishing.
        Ok((Run::Failed | Run::Cancelled, true, _)) => {
            AgentDelivery::Managed(Some(Handoff::Ended { agent, run, reason }))
        }
        // Interrupted, or ended with its prompt perhaps written but not
        // acknowledged: the provider may have the message, so it stays given.
        Ok(_) => AgentDelivery::Managed(Some(Handoff::Unknown { agent, run, reason })),
        Err(_) => AgentDelivery::Retry(Handoff::Held { agent, reason }),
    }
}

/// Leaves a message, and returns with it the recipient's members as the
/// sender's listing shows them, or none for a reply carried back to the
/// linked device its original came from.
fn leave(
    host: &SharedHost,
    authority: &Authority,
    outgoing: Outgoing,
) -> Result<(Delivery, Option<Vec<Member>>), AcceptanceError> {
    if let Some(reply) = device_reply(host, authority, &outgoing)? {
        return Ok((reply.send()?, None));
    }
    let (origin, session) = caller(host, authority)?;
    let (delivery, members) = leave_as(
        host,
        authority,
        Sender {
            origin,
            session,
            title: None,
            device: None,
            relayed: None,
        },
        outgoing,
    )?;
    Ok((delivery, Some(members)))
}

/// A reply to mail a linked device relayed here, which goes back to that
/// device.
pub(in crate::host) struct DeviceReply {
    registry: SharedRegistry,
    device: String,
    replier: devices::Replier,
    original: Message,
    body: String,
    wait_ms: Option<u64>,
}

impl DeviceReply {
    /// Carries the reply to its device and says how it reaches its
    /// recipient there. Reaching the device can take a while, so nothing
    /// here waits on it: no lock and no control admission is held.
    pub(in crate::host) fn send(self) -> Result<Delivery, AcceptanceError> {
        devices::reply(
            &self.registry,
            &self.device,
            self.replier,
            &self.original,
            self.body,
            self.wait_ms,
        )
    }
}

/// `outgoing`, once validated, as a reply to mail a linked device relayed
/// here, or `None` for any other message.
pub(in crate::host) fn device_reply(
    host: &SharedHost,
    authority: &Authority,
    outgoing: &Outgoing,
) -> Result<Option<DeviceReply>, AcceptanceError> {
    outgoing.validate()?;
    let To::Sender(handle) = &outgoing.to else {
        return Ok(None);
    };
    let (origin, session) = caller(host, authority)?;
    let Some((device, replier, original)) = relayed_original(host, &origin, session, handle)?
    else {
        return Ok(None);
    };
    Ok(Some(DeviceReply {
        registry: registry(host)?,
        device,
        replier,
        original,
        body: outgoing.body.clone(),
        wait_ms: outgoing.wait_ms,
    }))
}

/// The message `handle` names that the caller received from a linked
/// device's session, which a reply goes back to: the device, the caller as it
/// answers, and the message.
fn relayed_original(
    host: &SharedHost,
    origin: &Origin,
    session: Option<TerminalId>,
    handle: &str,
) -> Result<Option<(String, devices::Replier, Message)>, AcceptanceError> {
    let live = directory::live_sessions(host);
    let registry = registry(host)?;
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    let lineage = match session {
        Some(session) => Some(
            routing_lineages(&registry, &live, Some(session))?
                .get(&session)
                .copied()
                .unwrap_or(Lineage(session)),
        ),
        None => linked(origin, session),
    };
    let original = registry.received_session_message(lineage, session, handle)?;
    let (Some(device), Some(lineage)) = (registry.carried_from(original.id)?, lineage) else {
        return Ok(None);
    };
    let title = session.and_then(|session| {
        let entry = live.iter().find(|entry| entry.id == session)?;
        entry
            .title
            .clone()
            .or_else(|| entry.terminal_title.clone())
            .filter(|title| !title.is_empty())
    });
    Ok(Some((
        device,
        devices::Replier {
            lineage,
            session,
            title,
        },
        original,
    )))
}

/// What a message names a session by. As in a directory listing, a
/// delegated agent without a title of its own is named by the channel its
/// prompt titled, and a terminal agent that neither names by its terminal's
/// title.
fn session_title(
    live: &[directory::Live],
    model: &crate::workspace_model::WorkspaceModel,
    id: TerminalId,
) -> Option<String> {
    let entry = live.iter().find(|entry| entry.id == id);
    entry
        .and_then(|entry| entry.title.clone())
        .or_else(|| {
            let agent = model.agents.iter().find(|agent| {
                agent
                    .session
                    .as_ref()
                    .is_some_and(|session| session.id() == id)
            })?;
            agent
                .channel()
                .and_then(|channel| model.channel(channel))
                .map(|channel| channel.title.clone())
        })
        .or_else(|| entry.and_then(|entry| entry.terminal_title.clone()))
        .filter(|title| !title.is_empty())
}

/// The prompt of a run that `parent`, the lineage that started an agent,
/// gives it with `body`: sealed in a frame that names the session, as a
/// message's run is, so that the agent and every window know the session
/// wrote it, not the person. `None` without a seal to make one with.
///
/// The session is the lineage's live one, as it is named now; a lineage
/// with none here, such as one on a linked computer, is named by its ID.
pub(super) fn owner_run_prompt(host: &SharedHost, parent: Lineage, body: &str) -> Option<String> {
    let seal = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .mailbox_seal
        .clone()?;
    let live = directory::live_sessions(host);
    let from = registry(host)
        .ok()
        .and_then(|registry| {
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            let lineages = routing_lineages(&registry, &live, None).ok()?;
            let session = live
                .iter()
                .filter(|entry| !entry.exited)
                .map(|entry| entry.id)
                .find(|id| lineages.get(id).copied().unwrap_or(Lineage(*id)) == parent)?;
            let model = registry.model().ok()?;
            Some(Party {
                lineage: Some(parent),
                session: Some(session),
                title: session_title(&live, &model, session),
                device: None,
            })
        })
        .unwrap_or(Party {
            lineage: Some(parent),
            session: None,
            title: None,
            device: None,
        });
    Some(seal.seal_owner_run(&from, body))
}

/// Who leaves a message: the caller `authority` was issued to, or a linked
/// computer's session, whose title and computer this daemon's link names.
struct Sender {
    origin: Origin,
    session: Option<TerminalId>,
    /// The title of a sender with no session here.
    title: Option<String>,
    device: Option<String>,
    /// The ID a linked computer gave the message it relays, which is kept
    /// once however often it arrives.
    relayed: Option<MessageId>,
}

fn leave_as(
    host: &SharedHost,
    authority: &Authority,
    Sender {
        origin,
        session,
        title: stated_title,
        device,
        relayed,
    }: Sender,
    outgoing: Outgoing,
) -> Result<(Delivery, Vec<Member>), AcceptanceError> {
    // Read first, as the listing takes the registry lock itself.
    let listing = directory::list(
        host,
        authority,
        directory::Wanted::Scope(Scope::All),
        true,
        true,
    )?;
    let live = directory::live_sessions(host);
    let hooked = hook::hooked_terminals(host);
    let registry = registry(host)?;
    let now = super::now();
    // The linked computers that take their sessions' mail now.
    let relayed_peers = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .peers
        .relayed_peers();
    let (message, reach, recipient) = {
        let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let model = registry.model()?;
        let lineages = routing_lineages(&registry, &live, session)?;
        let lineage_of = |id: TerminalId| lineages.get(&id).copied().unwrap_or(Lineage(id));
        let title_of = |id: TerminalId| session_title(&live, &model, id);
        let from = Party {
            lineage: session.map(lineage_of).or(linked(&origin, session)),
            session,
            title: session.and_then(title_of).or(stated_title),
            device,
        };
        let (to, reply_to) = match &outgoing.to {
            To::Session(handle) => {
                let lineage = resolve(&registry, &live, &lineage_of, &origin, handle)?
                    .ok_or_else(|| {
                        stopped(&listing, &registry, &origin, &model.agents, handle)
                            .unwrap_or_else(|| {
                                format!(
                                    "No recipient matches {handle:?}. Use an agent name or at least {MIN_HANDLE} characters of an ID from `cagents sessions --all`"
                                )
                            })
                    })?;
                (Some(lineage), None)
            }
            To::Parent => (parent(&registry, session, from.lineage)?, None),
            To::Sender(handle) => {
                let original = registry.received_session_message(from.lineage, session, handle)?;
                (original.from.lineage, Some(original.id))
            }
        };
        if to == from.lineage {
            return Err("That is you; a message must go to another session".into());
        }
        let reach = match to {
            None => Reach::Inbox,
            Some(to) => {
                let members: Vec<_> = live
                    .iter()
                    .filter(|entry| lineage_of(entry.id) == to)
                    .collect();
                if members
                    .iter()
                    .any(|entry| entry.surface == crate::agent_execution::directory::Surface::Chat)
                {
                    Reach::Conversation
                } else if members.is_empty() {
                    // A session of a linked computer that takes its mail now
                    // gets it there as soon as it is left, and can answer.
                    match registry.peer_of(to)? {
                        Some(peer) if relayed_peers.contains(&peer) => Reach::Inbox,
                        _ => Reach::Offline,
                    }
                } else if members.iter().any(|entry| hooked.contains(&entry.id)) {
                    Reach::Hooked
                } else {
                    Reach::Inbox
                }
            }
        };
        let recipient = to.and_then(|to| recipient(&listing, to));
        let limited = recipient
            .as_ref()
            .is_some_and(|member| member.limit.is_some());
        let to_title = to.and_then(|to| {
            live.iter()
                .find(|entry| lineage_of(entry.id) == to)
                .and_then(|entry| title_of(entry.id))
        });
        let message = Message {
            id: relayed.unwrap_or_else(MessageId::new),
            from,
            to: Party {
                lineage: to,
                session: None,
                title: to_title,
                device: None,
            },
            reply_to,
            body: outgoing.body,
            // No one can answer before a session of it starts, or before
            // its usage limit resets, so the asker does not wait and a later
            // reply is not held for it.
            wait_until_ms: outgoing
                .wait_ms
                .filter(|_| reach != Reach::Offline && !limited)
                .map(|wait| now.saturating_add(wait)),
            state: State::Pending,
            created_ms: now,
        };
        if relayed.is_some() {
            registry.keep_relayed_message(&message)?;
        } else {
            registry.post_message(&message)?;
        }
        (message, reach, recipient)
    };
    let members = message.to.lineage.map_or_else(Vec::new, |lineage| {
        listing
            .members()
            .filter(|member| member.session.lineage == lineage)
            .cloned()
            .collect()
    });
    Ok((
        Delivery {
            sent: Sent { message, reach },
            recipient,
            taken: None,
        },
        members,
    ))
}

/// The session of `lineage` a message reaches, as the listing reports it: a
/// live conversation before a terminal, and either before one whose provider
/// exited.
fn recipient(listing: &directory::Listing, lineage: Lineage) -> Option<Member> {
    listing
        .members()
        .filter(|member| member.session.lineage == lineage)
        .min_by_key(|member| {
            (
                member.exited,
                member.session.surface != crate::agent_execution::directory::Surface::Chat,
            )
        })
        .cloned()
}

/// Why `handle` names no live session when it names one whose provider
/// exited: such a session cannot take a message until it is resumed. It
/// names the session `cagents resume` would reopen for the same handle, and
/// offers the command only to a sender `origin` that may resume it.
fn stopped(
    listing: &directory::Listing,
    registry: &crate::host::model::Registry,
    origin: &Origin,
    agents: &[crate::agent_execution::Agent],
    handle: &str,
) -> Option<String> {
    let mine = |id| super::resume::may_resume(origin, super::resume::open_agent(agents, id));
    let super::resume::Resolved::Stopped(id, _) = super::resume::resolve(
        listing.members(),
        agents,
        handle,
        |lineage| registry.lineage_succession(lineage),
        mine,
    )
    .ok()?
    else {
        return None;
    };
    let member = listing.members().find(|member| member.session.id == id)?;
    let mut reason = format!(
        "Session {} has stopped: its provider exited, so it cannot receive messages",
        member.session.id
    );
    if let Some(failure) = &member.failure {
        reason.push_str(&format!(" ({failure})"));
    }
    if mine(id) {
        reason.push_str(&format!(
            ". Resume its conversation first with `cagents resume {id}`, or message another session from `cagents sessions --all`"
        ));
    } else {
        reason.push_str(&format!(
            ". The person can resume its conversation with `cagents resume {id}`; message another session from `cagents sessions --all` meanwhile"
        ));
    }
    Some(reason)
}

pub(in crate::host) fn inbox(
    host: &SharedHost,
    authority: &Authority,
    query: Inbox,
) -> Result<Vec<Message>, AcceptanceError> {
    let (origin, session) = caller(host, authority)?;
    let registry = registry(host)?;
    let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    let lineage = session
        .map(|session| {
            registry
                .session_lineage(session)
                .map(|lineage| lineage.unwrap_or(Lineage(session)))
        })
        .transpose()?
        .or(linked(&origin, session));
    let result = registry.read_messages(lineage, session, &query, super::now());
    drop(registry);
    if result.is_ok() {
        wake(host);
    }
    result
}

pub(in crate::host) fn peek(
    host: &SharedHost,
    authority: &Authority,
    query: Inbox,
) -> Result<Vec<Message>, AcceptanceError> {
    let (origin, session) = caller(host, authority)?;
    let registry = registry(host)?;
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    let lineage = session
        .map(|session| {
            registry
                .session_lineage(session)
                .map(|lineage| lineage.unwrap_or(Lineage(session)))
        })
        .transpose()?
        .or(linked(&origin, session));
    let mut messages = registry.peek_session_messages(lineage, session, &query)?;
    for message in &mut messages {
        if message.state == State::Pending {
            // This returned copy is addressed to the authenticated reader.
            // Persisting delivery waits for its explicit receipt.
            message.to.session = session;
        }
    }
    Ok(messages)
}

pub(in crate::host) fn acknowledge(
    host: &SharedHost,
    authority: &Authority,
    receipt: Receipt,
) -> Result<(), AcceptanceError> {
    receipt.validate()?;
    let (origin, session) = caller(host, authority)?;
    let registry = registry(host)?;
    let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    let lineage = session
        .map(|session| {
            registry
                .session_lineage(session)
                .map(|lineage| lineage.unwrap_or(Lineage(session)))
        })
        .transpose()?
        .or(linked(&origin, session));
    let result = registry.acknowledge_messages(lineage, session, &receipt, super::now());
    drop(registry);
    if result.is_ok() {
        wake(host);
    }
    result
}

/// Only an unambiguous currently live provider terminal gets a new alert.
/// Offline lineages retain prior attention, and chats keep the courier path.
fn terminal_attention(
    heads: &std::collections::BTreeMap<Lineage, MessageId>,
    live: &[(
        TerminalId,
        crate::agent_execution::directory::Surface,
        Option<crate::agent::Provider>,
        crate::agent::ActivityState,
    )],
    lineages: &std::collections::BTreeMap<TerminalId, Lineage>,
    hooked: &BTreeSet<TerminalId>,
) -> Vec<crate::notifications::Event> {
    use crate::notifications::{Event, Evidence, Kind, Target};
    // Work scales with currently hosted sessions, not every retained offline
    // recipient. Any second live member makes a lineage ambiguous.
    let mut recipients = std::collections::BTreeMap::new();
    for (id, surface, provider, state) in live {
        // A working agent whose hook takes its messages has them before its
        // next step; the person has nothing to do. Idle, it waits for them.
        let taking = hooked.contains(id) && *state == crate::agent::ActivityState::Working;
        let candidate = (*surface == crate::agent_execution::directory::Surface::Terminal
            && provider.is_some()
            && !taking)
            .then_some(*id);
        recipients
            .entry(lineages.get(id).copied().unwrap_or(Lineage(*id)))
            .and_modify(|owner| *owner = None)
            .or_insert(candidate);
    }
    recipients
        .into_iter()
        .filter_map(|(lineage, owner)| {
            let id = owner?;
            let message = heads.get(&lineage)?;
            Some(Event {
                content: None,
                target: Target::SessionInbox(lineage),
                source_session: Some(id),
                provider: None,
                directory: None,
                destination: None,
                evidence: Evidence {
                    key: message.to_string(),
                    kind: Kind::MessageReceived,
                },
            })
        })
        .collect()
}

fn routing_lineages(
    registry: &super::Registry,
    live: &[directory::Live],
    caller: Option<TerminalId>,
) -> Result<BTreeMap<TerminalId, Lineage>, String> {
    registry.session_lineages(live.iter().map(|entry| entry.id).chain(caller))
}

/// Resolve a mailbox recipient under the same registry lock that posts the
/// message. The name and ID forms must agree if both match.
fn resolve(
    registry: &super::Registry,
    live: &[directory::Live],
    lineage_of: &impl Fn(TerminalId) -> Lineage,
    origin: &Origin,
    handle: &str,
) -> Result<Option<Lineage>, String> {
    let handle = handle.trim().to_ascii_lowercase();
    let id_match = resolve_id(registry, live, lineage_of, &handle)?;
    // Agent names cannot be whole UUIDs.
    if handle.len() == 36 && uuid::Uuid::parse_str(&handle).is_ok() {
        return Ok(id_match);
    }

    let named = registry.agents_named(&handle)?;
    let agent = match named.as_slice() {
        [] => return Ok(id_match),
        [agent] => agent,
        _ => match named.iter().find(|agent| &agent.origin == origin) {
            Some(owned) => owned,
            None => {
                let ids = named
                    .iter()
                    .map(|agent| agent.id.to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(format!(
                    "Agent name {handle:?} is ambiguous. Use an agent ID from {ids}"
                ));
            }
        },
    };
    let Some(session) = &agent.session else {
        return Err(format!(
            "Agent {handle:?} ({}) has no session to receive messages yet",
            agent.id
        ));
    };
    let id = session.id();
    let lineage = registry.session_lineage(id)?.unwrap_or(Lineage(id));
    if let Some(other) = id_match
        && other != lineage
    {
        return Err(format!(
            "{handle:?} matches agent {} by name and lineage {other} by ID. Use the full ID of the intended recipient",
            agent.id
        ));
    }
    Ok(Some(lineage))
}

/// A whole ID or prefix can reach a live provider session or an open agent
/// whose provider has stopped. Multiple sessions of one lineage count once.
fn resolve_id(
    registry: &super::Registry,
    live: &[directory::Live],
    lineage_of: &impl Fn(TerminalId) -> Lineage,
    handle: &str,
) -> Result<Option<Lineage>, String> {
    if !(MIN_HANDLE..=36).contains(&handle.len())
        || !handle
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
    {
        return Ok(None);
    }
    let matches = |id: &dyn std::fmt::Display| id.to_string().starts_with(handle);
    let mut found: BTreeSet<Lineage> = registry
        .open_agent_bindings_with_id_prefix(handle)?
        .into_iter()
        .map(|(_, lineage)| lineage)
        .collect();
    for entry in live.iter().filter(|entry| entry.provider.is_some()) {
        let lineage = lineage_of(entry.id);
        if matches(&entry.id) || matches(&lineage) {
            found.insert(lineage);
        }
    }
    if found.len() > 1 {
        Err(format!(
            "{} sessions match {handle}; give more of the ID",
            found.len()
        ))
    } else {
        Ok(found.pop_first())
    }
}

/// The lineage a session from a linked computer reads and sends mail as. It
/// has no session here, only the lineage its connection proved, and without
/// one it would read the person's own inbox.
fn linked(origin: &Origin, session: Option<TerminalId>) -> Option<Lineage> {
    match (origin, session) {
        (Origin::Child { parent }, None) => Some(*parent),
        _ => None,
    }
}

/// Where the caller's parent receives messages: the session whose agent it
/// is, or the user when the user's own CLI started it.
fn parent(
    registry: &super::Registry,
    session: Option<TerminalId>,
    lineage: Option<Lineage>,
) -> Result<Option<Lineage>, String> {
    let Some(session) = session else {
        return Err(match lineage {
            // A linked computer's session, which has no record here.
            Some(_) => "A session from another computer has no parent on this device; message it from that computer".into(),
            None => "Only a session has a parent; this caller is the user's own CLI".into(),
        });
    };
    // A relaunched agent keeps its record under the session first bound to it.
    let agent = match registry.agent_for_session(session)? {
        Some(agent) => Some(agent),
        None => match lineage {
            Some(lineage) if lineage.0 != session => registry.agent_for_session(lineage.0)?,
            _ => None,
        },
    };
    match agent.map(|agent| agent.origin) {
        Some(Origin::Child { parent }) => Ok(Some(parent)),
        Some(Origin::User | Origin::Browser) => Ok(None),
        Some(Origin::Automation { .. }) => {
            Err("An automation started this session; it has no parent to message".into())
        }
        None => Err(
            "This session was not started as an agent; message a session by its ID instead".into(),
        ),
    }
}

fn courier_handle(host: &SharedHost) -> Option<Handle> {
    host.lock()
        .unwrap_or_else(|p| p.into_inner())
        .mailbox
        .clone()
}

pub(in crate::host) fn wake(host: &SharedHost) {
    if let Some(courier) = courier_handle(host) {
        courier.wake();
    }
}

/// Rescan after an unsent dispatch returned to its queue. A retained cache
/// can still look idle after the actor refused busy, so only the first
/// retry in an interval wakes the courier immediately.
pub(super) fn retry_queued_dispatch(host: &SharedHost) {
    if let Some(courier) = courier_handle(host) {
        courier.retry_delivery();
    }
}

#[derive(Default)]
struct WakeState {
    generation: u64,
    stopped: bool,
    update: UpdateWait,
    delivery_retry_at: Option<u64>,
    claim_retries: Option<ClaimRetries>,
    last_claim_warning: Option<Instant>,
    late_answers: Vec<PendingAnswer>,
    #[cfg(test)]
    fail_answer_spawn: bool,
    compactions: BTreeMap<TerminalId, compact::Pending>,
    compaction_receipts: BTreeMap<uuid::Uuid, compact::Receipt>,
}

struct ClaimRetries {
    retry_at: u64,
    settlements: Vec<ClaimSettlement>,
    busy: bool,
}

struct ClaimSettlement {
    claim: ConversationClaim,
    outcome: ClaimOutcome,
}

impl ClaimSettlement {
    fn write(&self, registry: &mut super::Registry) -> Result<(), AcceptanceError> {
        registry.settle_conversation_claim(&self.claim, self.outcome)
    }
}

struct PendingAnswer {
    answer: chat::runtime::CourierAnswer,
    finish: Box<dyn FnOnce(Result<(), Rejection>) + Send>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum UpdateWait {
    #[default]
    Open,
    Held,
    Retry,
}

struct Inner {
    claim_epoch: uuid::Uuid,
    update_runtime: Option<PathBuf>,
    host: Weak<crate::host::state::HostLock>,
    registry: SharedRegistry,
    seal: Arc<Seal>,
    frames: Option<Arc<DeliveredFrames>>,
    state: Mutex<WakeState>,
    wait: wait::Wait,
    /// The connections that carry this computer's sessions' mail from the
    /// devices they use.
    devices: devices::Relays,
    /// What each conversation's subscribers were last told of its limit.
    limits: Mutex<BTreeMap<TerminalId, Told>>,
    /// When the courier first found each conversation idle while a window
    /// held the person's follow-ups for it, in milliseconds since the epoch.
    yielding: Mutex<BTreeMap<TerminalId, u64>>,
    #[cfg(test)]
    scanned_generation: Mutex<Option<u64>>,
    #[cfg(test)]
    scanned: Condvar,
    /// How many answers to steers threads of their own wait for.
    #[cfg(test)]
    answering: Arc<std::sync::atomic::AtomicUsize>,
}

/// A conversation's usage limit as the courier last judged it, and the
/// subscribers that know it. A subscriber starts out knowing of no limit.
struct Told {
    limit: Option<UsageLimit>,
    clients: BTreeSet<crate::host::state::ClientId>,
}

/// Wakes the courier. Cheap enough to call on every activity edge.
#[derive(Clone)]
pub(in crate::host) struct Handle(Arc<Inner>);

impl Handle {
    pub(in crate::host) fn wake(&self) {
        let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        state.generation = state.generation.wrapping_add(1);
        self.0.wait.wake();
    }

    /// Keep unclaimed inputs durable during an update. Follow the
    /// fence without holding daemon control or joining its waiter at shutdown.
    fn defers_for_update(&self) -> bool {
        let Some(runtime) = &self.0.update_runtime else {
            return false;
        };
        let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        // Only a verified lease can defer work until the courier wakes. A
        // failed probe leaves a retry deadline for delivery, but a new request
        // can check the fence again even if no delivery is pending.
        if state.update == UpdateWait::Held {
            return true;
        }
        let release = match crate::instance::UpdateFenceRelease::observe(runtime) {
            // Only the courier consumes Retry. It may already have skipped
            // a delivery in this pass, even though this request can proceed.
            Ok(None) => return false,
            Ok(Some(release)) => release,
            Err(error) => {
                tracing::warn!(%error, "cannot check the update fence before message delivery");
                state.update = UpdateWait::Retry;
                return true;
            }
        };
        let owner = Arc::downgrade(&self.0);
        match std::thread::Builder::new()
            .name("courier-update-fence".into())
            .spawn(move || {
                let released = release.wait();
                if let Some(owner) = owner.upgrade() {
                    let mut state = owner.state.lock().unwrap_or_else(|p| p.into_inner());
                    state.update = match released {
                        Ok(()) => UpdateWait::Open,
                        Err(error) => {
                            tracing::warn!(%error, "could not follow the update fence release");
                            UpdateWait::Retry
                        }
                    };
                    state.generation = state.generation.wrapping_add(1);
                    owner.wait.wake();
                }
            }) {
            Ok(_) => state.update = UpdateWait::Held,
            Err(error) => {
                tracing::warn!(%error, "could not observe the update fence release");
                state.update = UpdateWait::Retry;
            }
        }
        true
    }
}

/// Owns the courier thread; dropping it stops the thread.
pub(in crate::host) struct Courier {
    handle: Handle,
    thread: Option<JoinHandle<()>>,
}

impl Courier {
    /// A completed scan witness only: waiting never wakes or advances delivery.
    #[cfg(test)]
    pub(in crate::host) fn wait_for_scan(&self, generation: u64) {
        let completed = self
            .handle
            .0
            .scanned_generation
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (completed, _) = self
            .handle
            .0
            .scanned
            .wait_timeout_while(completed, Duration::from_secs(5), |completed| {
                completed.is_none_or(|completed| completed < generation)
            })
            .unwrap_or_else(|p| p.into_inner());
        assert!(
            completed.is_some_and(|completed| completed >= generation),
            "courier did not finish the requested scan"
        );
    }

    #[cfg(test)]
    pub(in crate::host) fn wake_and_wait_for_scan(&self) {
        self.handle.wake();
        let generation = self
            .handle
            .0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .generation;
        self.wait_for_scan(generation);
    }

    /// A courier that ignores the update fence and drain, so it delivers
    /// while an update holds new work. A test that holds an update uses
    /// [`Self::start_with_update_fence`], as the daemon does.
    #[cfg(test)]
    pub(in crate::host) fn start(host: &SharedHost) -> Result<Self, String> {
        Self::start_in(host, None)
    }

    pub(in crate::host) fn start_with_update_fence(host: &SharedHost) -> Result<Self, String> {
        let runtime = crate::instance::runtime_directory().map_err(|error| error.to_string())?;
        Self::start_in(host, Some(runtime))
    }

    fn start_in(host: &SharedHost, update_runtime: Option<PathBuf>) -> Result<Self, String> {
        let registry = registry(host)?;
        let (seal, frames) = {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            (
                state
                    .mailbox_seal
                    .clone()
                    .ok_or("The mailbox key is unavailable")?,
                state.delivered_frames.clone(),
            )
        };
        let handle = Handle(Arc::new(Inner {
            claim_epoch: uuid::Uuid::new_v4(),
            update_runtime,
            host: Arc::downgrade(host),
            registry,
            seal,
            frames,
            state: Mutex::new(WakeState::default()),
            wait: wait::Wait::new(),
            devices: devices::Relays::default(),
            limits: Mutex::new(BTreeMap::new()),
            yielding: Mutex::new(BTreeMap::new()),
            #[cfg(test)]
            scanned_generation: Mutex::new(None),
            #[cfg(test)]
            scanned: Condvar::new(),
            #[cfg(test)]
            answering: Default::default(),
        }));
        let owner = handle.clone();
        // Publish the handle before the first pass reads HostState, so no
        // edge raised in between goes to a courier that is not there yet,
        // and the first pass sees its update fence before it claims work.
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        let thread = std::thread::Builder::new()
            .name("message-courier".into())
            .spawn(move || owner.run())
            .map_err(|error| error.to_string())?;
        state.mailbox = Some(handle.clone());
        drop(state);
        handle
            .0
            .devices
            .follow_links(&handle.0.host, &handle.0.registry);
        Ok(Self {
            handle,
            thread: Some(thread),
        })
    }
}

impl Drop for Courier {
    fn drop(&mut self) {
        self.handle.0.devices.stop();
        self.handle
            .0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .stopped = true;
        self.handle.0.wait.wake();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// When, in milliseconds since the epoch, the courier looks again after a
/// pass: at the deadline the pass reported, after [`RETRY`] if it failed, and
/// at most at the next prune; never so soon that it spins.
fn courier_deadline(pass: &Result<Option<u64>, String>, now_ms: u64, prune_in: Duration) -> u64 {
    let delivery = match pass {
        Ok(due) => *due,
        Err(_) => Some(now_ms.saturating_add(RETRY.as_millis() as u64)),
    };
    delivery
        .unwrap_or(u64::MAX)
        .min(now_ms.saturating_add(prune_in.as_millis() as u64))
        .max(now_ms.saturating_add(50))
}

impl Handle {
    fn run(&self) {
        let mut accounts = account_watch::AccountWatch::new();
        let mut recover_at = Some(0);
        self.run_with(
            || self.prune(),
            |host| {
                if recover_at.is_some_and(|at| at <= super::now()) {
                    recover_at = self.recover_claims();
                }
                let due = self.deliver(host, accounts.refresh(self))?;
                Ok(due.into_iter().chain(recover_at).min())
            },
        );
    }

    fn recover_claims(&self) -> Option<u64> {
        let result = self
            .0
            .registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .recover_conversation_claims(self.0.claim_epoch);
        match result {
            Ok(()) => None,
            Err(error) => {
                if self.allow_claim_warning() {
                    tracing::warn!(%error, "cannot recover unfinished courier claims");
                }
                Some(super::now().saturating_add(RETRY.as_millis() as u64))
            }
        }
    }

    fn run_with(
        &self,
        mut prune: impl FnMut() -> Result<(), String>,
        mut deliver: impl FnMut(&SharedHost) -> Result<Option<u64>, String>,
    ) {
        let mut pruned_at: Option<Instant> = None;
        loop {
            if pruned_at.is_none_or(|at| at.elapsed() >= PRUNE_EVERY) {
                pruned_at = Some(Instant::now());
                if let Err(error) = crate::host::service::attempt("message pruning", &mut prune) {
                    tracing::warn!(%error, "cannot forget old messages");
                }
            }
            #[cfg_attr(not(test), allow(unused_variables))]
            let observed = {
                let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
                if state.stopped {
                    return;
                }
                // An edge from here on ends the wait after this pass.
                self.0.wait.begin_pass();
                state.generation
            };
            let Some(host) = self.0.host.upgrade() else {
                return;
            };
            let pass = crate::host::service::attempt("message delivery", || deliver(&host));
            if let Err(error) = &pass {
                tracing::warn!(%error, "cannot deliver messages");
            }
            let prune_in = pruned_at.map_or(PRUNE_EVERY, |at| {
                (at + PRUNE_EVERY).saturating_duration_since(Instant::now())
            });
            let now = super::now();
            let mut deadline = courier_deadline(&pass, now, prune_in);
            if pass.is_err()
                && let Some(due) = self.deferred_deadline(now)
            {
                deadline = deadline.min(due.max(now.saturating_add(50)));
            }
            drop(host);
            #[cfg(test)]
            {
                *self
                    .0
                    .scanned_generation
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = Some(observed);
                self.0.scanned.notify_all();
            }
            if let Err(error) = self.0.wait.until(deadline) {
                // Rescan on a short interval rather than leave mail stranded.
                // Edges, including the one that stops the courier, still end
                // the wait at once.
                tracing::error!(%error, "cannot wait for a delivery deadline");
                let remaining = Duration::from_millis(deadline.saturating_sub(super::now()));
                if let Err(error) = self.0.wait.edge_within(remaining.min(RETRY)) {
                    tracing::error!(%error, "cannot wait for message delivery");
                    std::thread::sleep(RETRY);
                }
            }
        }
    }

    fn prune(&self) -> Result<(), String> {
        let before = super::now().saturating_sub(crate::agent_execution::mailbox::RETENTION_MS);
        let pruned = self
            .0
            .registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .prune_messages(before)?;
        if pruned > 0 {
            tracing::info!(pruned, "forgot messages past their retention");
        }
        Ok(())
    }

    /// Judges which conversations a usage limit stops, telling every
    /// subscriber of one whose judgement changed, and each new subscriber,
    /// what it now is. Returns the limits, by conversation.
    fn publish_limits(&self, host: &SharedHost, now: u64) -> BTreeMap<TerminalId, UsageLimit> {
        let chats: Vec<(TerminalId, crate::agent::Provider, chat::runtime::Handle)> = {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            state
                .chats
                .iter()
                .filter(|(_, record)| !record.handle.is_completed())
                .map(|(id, record)| (*id, record.session.launch.provider, record.handle.clone()))
                .collect()
        };
        // Accounts are read once a scan, and only if a provider reported a
        // limit; the judgement reads no transcript.
        let mut accounts = None;
        let limits: BTreeMap<_, _> = chats
            .iter()
            .filter_map(|(id, provider, handle)| {
                directory::chat_limit(
                    *provider,
                    handle,
                    || {
                        accounts
                            .get_or_insert_with(|| super::account_info::Accounts::load(now))
                            .as_ref()
                            .and_then(|accounts| accounts.of(*provider, handle))
                    },
                    now,
                )
                .map(|limit| (*id, limit))
            })
            .collect();
        let mut told = self.0.limits.lock().unwrap_or_else(|p| p.into_inner());
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        let proof = state.proof().clone();
        let crate::host::state::HostState { chats, clients, .. } = &mut *state;
        told.retain(|id, _| chats.contains_key(id));
        for (id, record) in chats.iter() {
            let limit = limits.get(id);
            let known = told.entry(*id).or_insert_with(|| Told {
                limit: None,
                clients: record.subscribers.keys().copied().collect(),
            });
            if known.limit.as_ref() != limit {
                known.limit = limit.cloned();
                known.clients.clear();
            }
            known
                .clients
                .retain(|client| record.subscribers.contains_key(client));
            for &client in record.subscribers.keys() {
                if known.clients.contains(&client) {
                    continue;
                }
                let Some(delivery) = clients.get(&client) else {
                    continue;
                };
                let message = crate::terminal_ipc::ServerMessage::ChatLimit {
                    chat_id: *id,
                    limit: known.limit.clone(),
                };
                if delivery
                    .push(crate::terminal_ipc::ServerEnvelope {
                        version: crate::terminal_ipc::PROTOCOL_VERSION,
                        request_id: None,
                        proof: proof.clone(),
                        message,
                    })
                    .is_ok()
                {
                    known.clients.insert(client);
                }
            }
        }
        limits
    }

    /// Gives each lineage with a live, idle conversation the messages waiting
    /// for it. Returns when the courier must look again: when the next held
    /// reply is released, a known usage limit resets or a conversation stops
    /// waiting for the person's follow-ups, and after [`RETRY`] when a step
    /// failed or, unless `watching_accounts`, a conversation is limited;
    /// `None` when only an edge can advance delivery. A message pending for
    /// a recipient that cannot take it now waits for such an edge.
    fn deliver(&self, host: &SharedHost, watching_accounts: bool) -> Result<Option<u64>, String> {
        self.retry_claim_settlements(super::now());
        let limits = self.publish_limits(host, super::now());
        let reset = limits
            .values()
            .filter_map(|limit| limit.resets_at)
            .filter(|at| *at >= 0)
            .map(|at| (at as u64).saturating_mul(1000))
            .min();
        self.forget_yields(host);
        {
            let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
            state.delivery_retry_at.take_if(|at| *at <= super::now());
        }
        let (queued_failed, deferred) = self.start_queued(host);
        let compaction_due = self.deliver_compactions(host, &limits);
        let delivery = self.deliver_messages(host, &limits);
        self.poll_late_answers();
        let (released, delivery_failed) = delivery?;
        let update = {
            let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
            let update = state.update;
            if update == UpdateWait::Retry {
                state.update = UpdateWait::Open;
            }
            update
        };
        // A held update fence wakes the courier when it releases.
        let retry = (queued_failed
            || (delivery_failed && update != UpdateWait::Held)
            || update == UpdateWait::Retry
            || !watching_accounts && !limits.is_empty())
        .then(|| super::now().saturating_add(RETRY.as_millis() as u64));
        Ok([
            released,
            reset,
            retry,
            deferred,
            compaction_due,
            self.deferred_deadline(super::now()),
        ]
        .into_iter()
        .flatten()
        .min())
    }

    fn deferred_deadline(&self, now: u64) -> Option<u64> {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        [
            state.claim_retries.as_ref().map(|retry| retry.retry_at),
            state.delivery_retry_at,
            (!state.late_answers.is_empty())
                .then(|| now.saturating_add(ANSWER_RECHECK.as_millis() as u64)),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    fn queue_claim_retries(
        &self,
        settlements: impl IntoIterator<Item = ClaimSettlement>,
        busy: bool,
        retry_at: u64,
    ) -> bool {
        let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        let needs_wake = state.claim_retries.is_none();
        let retry = state.claim_retries.get_or_insert_with(|| ClaimRetries {
            retry_at,
            settlements: Vec::new(),
            busy: false,
        });
        retry.settlements.extend(settlements);
        retry.busy |= busy;
        needs_wake
    }

    fn allow_claim_warning(&self) -> bool {
        let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        let now = Instant::now();
        if state
            .last_claim_warning
            .is_some_and(|last| now.duration_since(last) < CLAIM_WARNING_INTERVAL)
        {
            return false;
        }
        state.last_claim_warning = Some(now);
        true
    }

    fn warn_claim_write(&self, settlement: &ClaimSettlement, error: &AcceptanceError) {
        if self.allow_claim_warning() {
            tracing::warn!(%error, session = %settlement.claim.session, "cannot settle a courier claim; will retry");
        }
    }

    /// Retry both refusals and confirmations, even while new work is held.
    fn retry_claim_settlements(&self, now: u64) {
        let mut retry = {
            let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
            let Some(retry) = state.claim_retries.take_if(|retry| retry.retry_at <= now) else {
                return;
            };
            retry
        };
        let mut busy = false;
        retry.settlements.retain(|settlement| {
            // A busy writer is shared by all claims. Leave the other claims
            // for the next pass.
            if busy {
                return true;
            }
            let result =
                settlement.write(&mut self.0.registry.lock().unwrap_or_else(|p| p.into_inner()));
            result.is_err_and(|error| {
                busy = matches!(error, AcceptanceError::StoreBusy(_));
                self.warn_claim_write(settlement, &error);
                true
            })
        });
        if !retry.settlements.is_empty() {
            self.queue_claim_retries(
                retry.settlements,
                busy,
                super::now().saturating_add(RETRY.as_millis() as u64),
            );
        }
    }

    fn settle_claim(&self, settlement: ClaimSettlement) -> bool {
        let still_busy = self
            .0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .claim_retries
            .as_ref()
            .is_some_and(|retry| retry.busy && retry.retry_at > super::now());
        let (busy, delay) = if still_busy {
            (true, RETRY)
        } else {
            // The provider has already answered. Another request can hold
            // the registry while waiting out SQLite's normal busy timeout.
            let registry = match self.0.registry.try_lock() {
                Ok(registry) => Some(registry),
                Err(TryLockError::Poisoned(error)) => Some(error.into_inner()),
                Err(TryLockError::WouldBlock) => None,
            };
            match registry.map(|mut registry| settlement.write(&mut registry)) {
                Some(Ok(())) => return true,
                Some(Err(error)) => {
                    self.warn_claim_write(&settlement, &error);
                    (matches!(error, AcceptanceError::StoreBusy(_)), RETRY)
                }
                None => (false, CLAIM_LOCK_RETRY),
            }
        };
        let wake = self.queue_claim_retries(
            [settlement],
            busy,
            super::now().saturating_add(delay.as_millis() as u64),
        );
        if wake {
            self.wake();
        }
        false
    }

    /// Starts the prompts agents hold behind work that has since ended,
    /// except a message that would go before what the person wrote for its
    /// conversation. Returns whether one failed to start, or the queue could
    /// not be read, and when to look again for one that waits.
    fn start_queued(&self, host: &SharedHost) -> (bool, Option<u64>) {
        let now = super::now();
        let mut due: Option<u64> = None;
        let failed = super::start_queued(host, |accepted| {
            match self.waits_for_person(host, accepted, now) {
                Some(until) => {
                    if let Some(until) = until {
                        due = Some(due.map_or(until, |due| due.min(until)));
                    }
                    true
                }
                None => false,
            }
        })
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "cannot start queued agent prompts");
            true
        });
        (failed, due)
    }

    /// Whether `accepted`, a message an agent takes as a run, waits for what
    /// the person wrote for the agent's idle conversation, and until when if
    /// it is a window that holds it. `None` when it need not wait.
    fn waits_for_person(
        &self,
        host: &SharedHost,
        accepted: &crate::agent_execution::Accepted,
        now: u64,
    ) -> Option<Option<u64>> {
        let Some(crate::agent_execution::HostedSession::Chat(session)) = &accepted.agent.session
        else {
            return None;
        };
        let (handle, held) = {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            let record = state.chats.get(&session.id)?;
            (
                record.handle.clone(),
                state.held_followups.contains_key(&session.id),
            )
        };
        // A conversation at work, or one that has ended, is the run's own
        // to wait for or reopen.
        if !handle.is_idle() {
            return None;
        }
        // One carrying on the turn an update stopped is not a message
        // waiting to be read: its message is already with the provider.
        let message = {
            let registry = self.0.registry.lock().unwrap_or_else(|p| p.into_inner());
            registry.run_is_message(accepted.run.id).unwrap_or(false)
                && !registry
                    .agent_run_resumes_after_update(accepted.run.id)
                    .unwrap_or(false)
        };
        if !message {
            return None;
        }
        if !handle.takes_courier() {
            // The provider holds a message the person queued; its turn ends
            // in a wake.
            return Some(None);
        }
        held.then(|| self.yields(session.id, now))
            .flatten()
            .map(Some)
    }

    /// Forgets when each conversation began to wait for the person's
    /// follow-ups once it no longer does: idle, with a window holding them.
    /// The next time it does, it waits as long again.
    fn forget_yields(&self, host: &SharedHost) {
        let held: Vec<(TerminalId, Availability, chat::runtime::Handle)> = {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            state
                .held_followups
                .keys()
                .filter_map(|id| {
                    Some((
                        *id,
                        state.chat_availability(*id),
                        state.chats.get(id)?.handle.clone(),
                    ))
                })
                .collect()
        };
        let waiting: BTreeSet<TerminalId> = held
            .into_iter()
            .filter(|(_, availability, handle)| match availability {
                Availability::Running => handle.takes_courier(),
                Availability::Retiring | Availability::Parked => true,
                Availability::Exited => false,
            })
            .map(|(id, _, _)| id)
            .collect();
        self.0
            .yielding
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|id, _| waiting.contains(id));
    }

    /// Returns when the courier must look again for a held reply's release
    /// or a person's follow-ups, and whether handing a message over failed.
    fn deliver_messages(
        &self,
        host: &SharedHost,
        limits: &BTreeMap<TerminalId, UsageLimit>,
    ) -> Result<(Option<u64>, bool), String> {
        let live = directory::live_sessions(host);
        let (pending, released, heads, pending_lineages, lineages) = {
            let mut registry = self.0.registry.lock().unwrap_or_else(|p| p.into_inner());
            let lineages = registry.session_lineages(live.iter().map(|entry| entry.id))?;
            // Feedback for an author whose conversation was reopened, as a
            // daemon restart does, follows it to its new session.
            registry.retarget_exact_messages(&lineages)?;
            let (pending, released) = registry.delivery_heads(super::now())?;
            let heads = registry.reconcile_message_attention(super::now())?;
            let pending_lineages = registry.pending_message_lineages()?;
            (pending, released, heads, pending_lineages, lineages)
        };
        let notifications = host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .notifications
            .clone();
        let mut due = released;
        if let Some(notifications) = notifications {
            let events = terminal_attention(
                &heads,
                &live
                    .iter()
                    .map(|entry| (entry.id, entry.surface, entry.provider, entry.state))
                    .collect::<Vec<_>>(),
                &lineages,
                &hook::hooked_terminals(host),
            );
            notifications.reconcile_inboxes(pending_lineages, events);
            // Visit suppressed pending mail again when its last working
            // report expires, even if the provider missed its Stop hook.
            let expiry = live
                .iter()
                .filter_map(|entry| {
                    let until = entry.hook_work_expires_at?;
                    let lineage = lineages
                        .get(&entry.id)
                        .copied()
                        .unwrap_or(Lineage(entry.id));
                    heads.contains_key(&lineage).then_some(until)
                })
                .min();
            due = [due, expiry].into_iter().flatten().min();
        }
        if pending.is_empty() {
            return Ok((due, false));
        }
        let (chats, lineages) = self.conversations(host)?;
        let mut failed = false;
        let mut prompted = BTreeSet::new();
        for head in pending {
            let message = head.message;
            let Some(recipient) = message.to.lineage else {
                continue;
            };
            // The prompt its conversation was given took every message then
            // deliverable to it.
            if prompted.contains(&recipient) {
                continue;
            }
            let limited = chats.iter().any(|chat| {
                lineages.get(&chat.id) == Some(&recipient) && limits.contains_key(&chat.id)
            });
            // Give fallback answers a chance between recipients. While any
            // are outstanding, leave the next prompt's answer to its own
            // waiter once the fallback recheck interval has elapsed.
            let waits = if self.poll_late_answers() {
                Waits {
                    prompt: ANSWER_RECHECK,
                    ..Waits::PASS
                }
            } else {
                Waits::PASS
            };
            // One recipient at a time, as reopening an agent's conversation
            // for one can take a while and must not hold off an upgrade for
            // all.
            let Some(delivered) = with_control(host, || {
                self.deliver_message(
                    host, &message, recipient, head.exact, limited, &chats, &lineages, limits,
                    waits,
                )
            }) else {
                // The daemon takes no work while an upgrade or shutdown holds
                // control. Look again in case it reopens.
                return Ok((due, true));
            };
            match delivered? {
                Delivered::Given { .. }
                | Delivered::Answering { .. }
                | Delivered::Unconfirmed { .. }
                | Delivered::Taken => {
                    prompted.insert(recipient);
                }
                Delivered::Yields(until) => due = Some(due.map_or(until, |due| due.min(until))),
                Delivered::Elsewhere => {}
                Delivered::Failed => failed = true,
            }
        }
        Ok((due, failed))
    }

    /// The conversations that can take work, including those that can reopen
    /// a parked provider, and the lineage of each.
    fn conversations(
        &self,
        host: &SharedHost,
    ) -> Result<
        (
            Vec<Conversation>,
            BTreeMap<TerminalId, crate::agent_execution::Lineage>,
        ),
        String,
    > {
        let chats: Vec<Conversation> = {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            state
                .chats
                .iter()
                .filter_map(|(&id, record)| {
                    let availability = state.chat_availability(id);
                    (availability != Availability::Exited).then(|| Conversation {
                        id,
                        handle: record.handle.clone(),
                        held: state.held_followups.contains_key(&id),
                        availability,
                    })
                })
                .collect()
        };
        let lineages = self
            .0
            .registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session_lineages(chats.iter().map(|chat| chat.id))?;
        Ok((chats, lineages))
    }

    /// Gives `message`, which its sender just left, to a live conversation of
    /// its recipient now if one takes it, as the courier would, so the
    /// sender learns how it arrived: the conversation that has it, and how
    /// it took it. `None` when it waits for the courier. The caller already
    /// holds control admission, and has judged the recipient's usage limit
    /// and any agent that takes it as a run, so the wait is short: past it,
    /// the message was handed over, and its answer is taken when it comes.
    fn hand_now(
        &self,
        host: &SharedHost,
        message: &Message,
    ) -> Result<Option<(TerminalId, Taken)>, String> {
        let Some(recipient) = message.to.lineage else {
            return Ok(None);
        };
        let (chats, lineages) = self.conversations(host)?;
        // Another conversation of the lineage than the one the sender was
        // shown can be stopped by a limit; the courier's last judgement of
        // them stands until its next pass.
        let limits: BTreeMap<TerminalId, UsageLimit> = self
            .0
            .limits
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter_map(|(id, told)| Some((*id, told.limit.clone()?)))
            .collect();
        Ok(
            match self.to_conversation(
                message,
                recipient,
                None,
                &chats,
                &lineages,
                &limits,
                Waits::SENDING,
            )? {
                Delivered::Given {
                    session,
                    entry: chat::runtime::CourierEntry::Steer,
                } => Some((session, Taken::Steered)),
                Delivered::Given {
                    session,
                    entry: chat::runtime::CourierEntry::Prompt,
                } => Some((session, Taken::Prompted)),
                Delivered::Answering {
                    session,
                    entry: chat::runtime::CourierEntry::Steer,
                    admitted: true,
                } => Some((session, Taken::NextStep)),
                Delivered::Answering { session, .. } | Delivered::Unconfirmed { session } => {
                    Some((session, Taken::Unconfirmed))
                }
                // A courier pass claimed it first, and may be handing it
                // over still; the recipient may have read it since.
                Delivered::Taken => self
                    .0
                    .registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .message(message.id)?
                    .filter(|stored| stored.state != State::Pending)
                    .and_then(|stored| stored.to.session)
                    .map(|session| (session, Taken::Unconfirmed)),
                Delivered::Yields(_) | Delivered::Elsewhere | Delivered::Failed => None,
            },
        )
    }

    /// Gives one pending message to its recipient: as a run of the agent
    /// cagents hosts for it, or into its idle conversation, together with
    /// every other message waiting for it there.
    #[allow(clippy::too_many_arguments)]
    fn deliver_message(
        &self,
        host: &SharedHost,
        message: &Message,
        recipient: crate::agent_execution::Lineage,
        exact: Option<TerminalId>,
        limited: bool,
        chats: &[Conversation],
        lineages: &BTreeMap<TerminalId, crate::agent_execution::Lineage>,
        limits: &BTreeMap<TerminalId, UsageLimit>,
        waits: Waits,
    ) -> Result<Delivered, String> {
        let returned = if exact.is_none() {
            match to_agent(host, &self.0.registry, &self.0.seal, message, limited) {
                Ok(AgentDelivery::Conversation(_)) => false,
                Ok(AgentDelivery::Returned(_)) => true,
                Ok(AgentDelivery::Managed(receipt)) => {
                    match receipt {
                        Some(Handoff::Ended { reason, run, .. }) => {
                            tracing::info!(%reason, %run, message = %message.id, "a message's run ended");
                        }
                        Some(Handoff::Unknown { reason, run, .. }) => {
                            tracing::warn!(%reason, %run, message = %message.id, "a message's run ended without proof of delivery");
                        }
                        _ => {}
                    }
                    return Ok(Delivered::Elsewhere);
                }
                Ok(AgentDelivery::Retry(_)) => return Ok(Delivered::Failed),
                Err(error) => {
                    tracing::warn!(%error, message = %message.id, "cannot hand a message to its agent");
                    return Ok(Delivered::Failed);
                }
            }
        } else {
            false
        };
        let delivered =
            self.to_conversation(message, recipient, exact, chats, lineages, limits, waits)?;
        if !matches!(delivered, Delivered::Elsewhere) {
            return Ok(delivered);
        }
        if let Some(chat) = chats.iter().find(|chat| {
            matches!(
                chat.availability,
                Availability::Retiring | Availability::Parked
            ) && exact.is_none_or(|id| chat.id == id)
                && lineages.get(&chat.id) == Some(&recipient)
                && !limits.contains_key(&chat.id)
        }) {
            if chat.held
                && let Some(until) = self.yields(chat.id, super::now())
            {
                return Ok(Delivered::Yields(until));
            }
            // Keep exact feedback pending, so the next pass retargets it
            // through the reopened conversation's lineage.
            if chat.availability == Availability::Parked
                && let Err(error) = super::reopen_parked(host, chat.id, &chat.handle)
            {
                tracing::warn!(%error, message = %message.id, "cannot reopen a parked conversation for its message");
            }
            return Ok(Delivered::Failed);
        }
        Ok(if returned {
            Delivered::Failed
        } else {
            delivered
        })
    }

    /// Gives `message`, with every other message waiting for its recipient,
    /// to a conversation of that recipient: as a prompt to one that is idle
    /// and holds nothing the person queued, which goes first, or steered into
    /// the running turn of one whose agent takes messages mid-turn. An idle
    /// conversation is preferred, so a lineage with both starts no steer.
    /// The conversation's answer is waited for as `waits` says, and taken
    /// later after that; see [`Self::hand_over`].
    #[allow(clippy::too_many_arguments)]
    fn to_conversation(
        &self,
        message: &Message,
        recipient: crate::agent_execution::Lineage,
        exact: Option<TerminalId>,
        chats: &[Conversation],
        lineages: &BTreeMap<TerminalId, crate::agent_execution::Lineage>,
        limits: &BTreeMap<TerminalId, UsageLimit>,
        waits: Waits,
    ) -> Result<Delivered, String> {
        let Some((chat, entry)) = chats
            .iter()
            .filter(|chat| {
                chat.availability == Availability::Running
                    && exact.is_none_or(|id| chat.id == id)
                    && lineages.get(&chat.id) == Some(&recipient)
                    && !limits.contains_key(&chat.id)
            })
            .filter_map(|chat| Some((chat, chat.handle.courier_entry()?)))
            // A window holds what the person wrote for the next turn of a
            // held one; that turn is theirs to start, after which the
            // messages go.
            .filter(|(chat, entry)| !(chat.held && *entry == chat::runtime::CourierEntry::Steer))
            .min_by_key(|(_, entry)| *entry == chat::runtime::CourierEntry::Steer)
        else {
            return Ok(Delivered::Elsewhere);
        };
        let now = super::now();
        if chat.held
            && let Some(until) = self.yields(chat.id, now)
        {
            tracing::debug!(message = %message.id, session = %chat.id, "messages wait for the person's follow-ups");
            return Ok(Delivered::Yields(until));
        }
        let together;
        let messages = if exact.is_some() {
            std::slice::from_ref(message)
        } else {
            together = self.together(
                message,
                recipient,
                now,
                chat.handle.accepts_mailbox_evidence(),
            )?;
            &together
        };
        let (handed, claimed) = self.hand_over(
            messages,
            message.id,
            chat.id,
            &chat.handle,
            entry,
            waits,
            exact.is_some(),
        )?;
        Ok(match handed {
            // What this hand-over gave did not include the message: a
            // pass claimed it first, or the batch had no room for it.
            HandOver::Given | HandOver::Answering { .. } | HandOver::Unconfirmed if !claimed => {
                Delivered::Taken
            }
            HandOver::Given => Delivered::Given {
                session: chat.id,
                entry,
            },
            HandOver::Answering { admitted } => Delivered::Answering {
                session: chat.id,
                entry,
                admitted,
            },
            HandOver::Unconfirmed => Delivered::Unconfirmed { session: chat.id },
            HandOver::Taken => Delivered::Taken,
            HandOver::Waits => Delivered::Elsewhere,
            HandOver::Retry => Delivered::Failed,
        })
    }

    /// Until when, in milliseconds since the epoch, `session`, idle while a
    /// window holds the person's follow-ups for it, still waits for that
    /// window to send them; `None` once it has waited [`PERSON_FIRST`], so a
    /// window that cannot send them holds no message back for longer.
    fn yields(&self, session: TerminalId, now: u64) -> Option<u64> {
        let mut yielding = self.0.yielding.lock().unwrap_or_else(|p| p.into_inner());
        let until = yielding
            .entry(session)
            .or_insert(now)
            .saturating_add(PERSON_FIRST.as_millis() as u64);
        (now < until).then_some(until)
    }

    /// The messages the prompt that gives `message` to its conversation
    /// carries: every one deliverable to its recipient, oldest first, up to
    /// the size of one prompt. An agent cagents hosts takes messages as runs,
    /// one each, so one that takes this one as a message takes it alone.
    fn together(
        &self,
        message: &Message,
        recipient: crate::agent_execution::Lineage,
        now: u64,
        accepts_evidence: bool,
    ) -> Result<Vec<Message>, String> {
        let registry = self.0.registry.lock().unwrap_or_else(|p| p.into_inner());
        let takes_runs = match registry.lineage_agent(recipient)? {
            Some(agent) => registry.takes_messages_as_runs(&agent)?,
            None => false,
        };
        if takes_runs {
            return Ok(vec![message.clone()]);
        }
        let mut waiting = registry.deliverable_to(recipient, now)?;
        drop(registry);
        if !waiting.iter().any(|waiting| waiting.id == message.id) {
            waiting.insert(0, message.clone());
        }
        let mut bytes = 0;
        let mut together = Vec::with_capacity(waiting.len());
        for waiting in waiting {
            let len = if self.0.frames.is_some() && accepts_evidence {
                crate::agent_execution::mailbox::frame(&waiting, now).len() + 1
            } else {
                self.0.seal.seal(&waiting, now).len()
            };
            bytes += len;
            if !together.is_empty() {
                bytes += 2; // Blank line between frames.
            }
            if bytes > crate::agent_execution::MAX_PROMPT_BYTES {
                break;
            }
            together.push(waiting);
        }
        Ok(together)
    }

    /// Claims `messages` for `session` before prompting, so that an inbox
    /// read racing the prompt cannot return them too, and releases the claim
    /// if the conversation refuses the prompt. A prompt the conversation took
    /// but did not acknowledge in time may still run, so its messages stay
    /// delivered while the courier waits for an answer. A restart can replay
    /// an unsettled ordinary message. Exact-session feedback stays settled
    /// when its outcome is unknown because its raw text carries no frame.
    ///
    /// A provider says whether it took a steer only once it has it, which a
    /// stalled one can take long to do. Past what `waits` allows, the messages stay delivered,
    /// [`HandOver::Answering`], and the answer is taken when it comes: one
    /// refusing them releases the claim then.
    ///
    /// A refusal is [`HandOver::Retry`] when the courier must try again on
    /// its own: the conversation refused the messages yet still looks as if
    /// it takes them as `entry` says, so no edge will report it free.
    ///
    /// Also says whether this hand-over claimed `subject`, one of `messages`.
    #[allow(clippy::too_many_arguments)]
    fn hand_over(
        &self,
        messages: &[Message],
        subject: MessageId,
        session: TerminalId,
        handle: &chat::runtime::Handle,
        entry: chat::runtime::CourierEntry,
        waits: Waits,
        raw_user_message: bool,
    ) -> Result<(HandOver, bool), String> {
        let registry = &self.0.registry;
        let now = super::now();
        let ids: Vec<MessageId> = messages.iter().map(|message| message.id).collect();
        let (claimed, work) = {
            let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            // Routing and actor selection happened before this claim. An
            // interruption recorded meanwhile also holds returned mail and
            // mail that was waiting for a window's follow-ups.
            if let Some(lineage) = messages.first().and_then(|message| message.to.lineage)
                && let Some(agent) = registry.lineage_agent(lineage)?
                && registry.agent_has_unverified_run(agent.id)?
                && registry.takes_messages_as_runs(&agent)?
            {
                return Ok((HandOver::Waits, false));
            }
            let work = match self.0.host.upgrade() {
                Some(host) => match super::begin_courier_work(&host, session, handle) {
                    Some(work) => work,
                    None => return Ok((HandOver::Waits, false)),
                },
                None => super::WorkAttempt::default(),
            };
            match registry.deliver_messages(&ids, session, now, self.0.claim_epoch) {
                Ok(claimed) => (claimed, work),
                Err(error) => {
                    work.finish(false);
                    return Err(error);
                }
            }
        };
        // Another pass, or a sender's own hand-over, claimed them first.
        if claimed.ids.is_empty() {
            work.finish(false);
            return Ok((HandOver::Taken, false));
        }
        let subject = claimed.ids.contains(&subject);
        let given = messages
            .iter()
            .filter(|message| claimed.ids.contains(&message.id));
        let wait = waits.of(entry);
        let began = Instant::now();
        let begun = match &self.0.frames {
            _ if raw_user_message => handle
                .begin_courier_prompt(messages[0].body.clone(), entry, None, wait)
                .map(|answer| (answer, None)),
            Some(frames) if handle.accepts_mailbox_evidence() => begin_recorded(
                frames,
                &self.0.seal,
                session,
                handle,
                entry,
                FramedPrompt::batch(given, now),
                wait,
            ),
            _ => {
                let text = self.0.seal.seal_all(given, now);
                handle
                    .begin_courier_prompt(text, entry, None, wait)
                    .map(|answer| (answer, None))
            }
        };
        let (answer, recorded) = match begun {
            Ok(begun) => begun,
            Err(rejection) => {
                work.finish(!matches!(rejection, Rejection::Refused(_)));
                let handed = answered(
                    Err(rejection),
                    &self.0.registry,
                    Some(self),
                    claimed,
                    || refusal_waits(handle, entry),
                );
                return Ok((handed, subject));
            }
        };
        // What handing it over took counts toward the wait.
        let Some(outcome) = answer.within(wait.saturating_sub(began.elapsed())) else {
            let admitted = answer.admitted();
            self.answer_later(answer, work, claimed, entry, recorded);
            return Ok((HandOver::Answering { admitted }, subject));
        };
        work.finish(!matches!(outcome, Err(Rejection::Refused(_))));
        if matches!(outcome, Err(Rejection::Refused(_)))
            && let Some(frames) = &self.0.frames
        {
            forget_refused(frames, session, recorded);
        }
        let handed = answered(outcome, &self.0.registry, Some(self), claimed, || {
            refusal_waits(handle, entry)
        });
        Ok((handed, subject))
    }

    /// Takes the answer to a hand-over the courier stopped waiting for when it
    /// comes, on a thread of its own: a refusal releases the claim, so the
    /// courier gives the messages again, as it would have had the refusal
    /// come in time. The thread holds neither the conversation nor the
    /// courier, so either can go meanwhile; the answer then comes as the
    /// conversation goes.
    fn answer_later(
        &self,
        answer: chat::runtime::CourierAnswer,
        work: super::WorkAttempt,
        claimed: ConversationClaim,
        entry: chat::runtime::CourierEntry,
        recorded: Option<[u8; 32]>,
    ) {
        let session = claimed.session;
        let courier = Arc::downgrade(&self.0);
        let host = self.0.host.clone();
        let registry = self.0.registry.clone();
        let frames = self.0.frames.clone();
        #[cfg(test)]
        let answering = tests::Answering::new(&self.0.answering);
        let pending = PendingAnswer {
            answer,
            finish: Box::new(move |outcome| {
                #[cfg(test)]
                let _answering = answering;
                work.finish(!matches!(outcome, Err(Rejection::Refused(_))));
                if matches!(outcome, Err(Rejection::Refused(_)))
                    && let Some(frames) = &frames
                {
                    forget_refused(frames, session, recorded);
                }
                let courier = courier.upgrade().map(Handle);
                let settled = answered(outcome, &registry, courier.as_ref(), claimed, || {
                    // A conversation gone meanwhile takes nothing more;
                    // the courier finds the lineage's next.
                    host.upgrade()
                        .and_then(|host| {
                            let state = host.lock().unwrap_or_else(|p| p.into_inner());
                            state
                                .chats
                                .get(&session)
                                .map(|record| record.handle.clone())
                        })
                        .is_none_or(|handle| refusal_waits(&handle, entry))
                });
                let Some(courier) = courier else { return };
                match settled {
                    HandOver::Waits => courier.wake(),
                    HandOver::Retry => courier.retry_delivery(),
                    _ => {}
                }
            }),
        };
        // Thread creation is fallible. Keep custody until the waiter can
        // take it, so the courier can still collect the exact answer.
        let pending = Arc::new(Mutex::new(Some(pending)));
        let worker = pending.clone();
        if let Err(error) = self.spawn_answer(move || {
            let PendingAnswer { answer, finish } = worker.lock().unwrap().take().unwrap();
            finish(answer.wait());
        }) {
            if self.allow_claim_warning() {
                tracing::warn!(%error, %session, "courier will check for the answer in its delivery loop");
            }
            let pending = pending.lock().unwrap().take().unwrap();
            self.0
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .late_answers
                .push(pending);
            self.wake();
        }
    }

    fn spawn_answer(&self, wait_for_answer: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
        #[cfg(test)]
        if self.0.state.lock().unwrap().fail_answer_spawn {
            return Err(std::io::Error::other(
                "fixture cannot start the answer thread",
            ));
        }
        std::thread::Builder::new()
            .name("courier-answer".into())
            .spawn(wait_for_answer)
            .map(drop)
    }

    /// Settles ready answers outside the state lock and reports whether any
    /// still need checking, including answers added by concurrent senders.
    fn poll_late_answers(&self) -> bool {
        let pending = {
            let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
            if state.late_answers.is_empty() {
                return false;
            }
            std::mem::take(&mut state.late_answers)
        };
        let mut waiting = Vec::new();
        for pending in pending {
            if let Some(outcome) = pending.answer.within(Duration::ZERO) {
                (pending.finish)(outcome);
            } else {
                waiting.push(pending);
            }
        }
        let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        state.late_answers.extend(waiting);
        !state.late_answers.is_empty()
    }

    fn retry_delivery(&self) {
        let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.delivery_retry_at.is_none() {
            state.delivery_retry_at = Some(super::now().saturating_add(RETRY.as_millis() as u64));
            self.0.wait.wake();
        }
    }
}

/// Settles a hand-over by the conversation's answer to it. Only an explicit
/// refusal allows immediate redelivery. `waits` says whether an edge will
/// report when the conversation may take the messages.
fn answered(
    outcome: Result<(), Rejection>,
    registry: &SharedRegistry,
    courier: Option<&Handle>,
    claimed: ConversationClaim,
    waits: impl FnOnce() -> bool,
) -> HandOver {
    let session = claimed.session;
    let disposition = match &outcome {
        Err(Rejection::Refused(error)) => {
            // The conversation took a turn of its own since it was seen
            // idle, most often for a person's prompt; the messages wait for
            // that turn to finish.
            tracing::debug!(%error, messages = claimed.ids.len(), %session, "conversation refused messages");
            ClaimOutcome::ReturnPending
        }
        Err(Rejection::Unacknowledged(error)) => {
            tracing::warn!(%error, messages = claimed.ids.len(), %session, "conversation did not acknowledge messages");
            ClaimOutcome::KeepDelivered
        }
        Ok(()) => ClaimOutcome::KeepDelivered,
    };
    let settlement = ClaimSettlement {
        claim: claimed,
        outcome: disposition,
    };
    let written = if let Some(courier) = courier {
        courier.settle_claim(settlement)
    } else {
        let result = settlement.write(&mut registry.lock().unwrap_or_else(|p| p.into_inner()));
        if let Err(error) = &result {
            tracing::warn!(%error, %session, "cannot settle a courier claim during shutdown");
        }
        result.is_ok()
    };
    match outcome {
        Ok(()) => HandOver::Given,
        Err(Rejection::Unacknowledged(_)) => HandOver::Unconfirmed,
        Err(Rejection::Refused(_)) => {
            if !written || waits() {
                HandOver::Waits
            } else {
                HandOver::Retry
            }
        }
    }
}

/// Whether a conversation that refused the courier's messages reports, in
/// an edge, when it may take them.
fn refusal_waits(handle: &chat::runtime::Handle, entry: chat::runtime::CourierEntry) -> bool {
    match entry {
        // A turn the person started, or what they queued with the provider,
        // ends in an edge. A refusal that leaves the conversation free
        // reports nothing.
        chat::runtime::CourierEntry::Prompt => handle.is_completed() || !handle.takes_courier(),
        // A turn that ended, or what the person must answer or queued first,
        // ends in an edge. A turn its agent still looks to take messages into
        // refused for a reason no edge reports, such as its provider not yet
        // naming it.
        chat::runtime::CourierEntry::Steer => {
            handle.courier_entry() != Some(chat::runtime::CourierEntry::Steer)
        }
    }
}

/// A live conversation as the courier sees it in a pass.
struct Conversation {
    id: TerminalId,
    handle: chat::runtime::Handle,
    availability: Availability,
    /// Whether a window holds follow-ups the person wrote for its next turn.
    held: bool,
}

/// What became of the messages [`Handle::hand_over`] tried to give.
enum HandOver {
    /// The conversation has them.
    Given,
    /// The conversation did not say whether it took them. It may still run
    /// them, so they stay delivered.
    Unconfirmed,
    /// The conversation has them, and has yet to say whether it took them.
    /// They stay delivered unless it refuses them. `admitted` when it took
    /// them in for its provider, rather than having yet to reach them.
    Answering { admitted: bool },
    /// Something else claimed them first.
    Taken,
    /// The conversation refused them. An edge or a claim retry advances them.
    Waits,
    /// The conversation refused them and no edge will report it free.
    Retry,
}

/// What became of a message the courier tried to deliver.
enum Delivered {
    /// That conversation was given it, as `entry` says, with every other
    /// message then waiting for it.
    Given {
        session: TerminalId,
        entry: chat::runtime::CourierEntry,
    },
    /// That conversation has it, as `entry` says, and has yet to say whether
    /// it took it; `admitted` as in [`HandOver::Answering`].
    Answering {
        session: TerminalId,
        entry: chat::runtime::CourierEntry,
        admitted: bool,
    },
    /// That conversation did not say whether it took it.
    Unconfirmed { session: TerminalId },
    /// Another hand-over claimed it, with the rest waiting for it.
    Taken,
    /// Its conversation waits until then for a window to send the person's
    /// follow-ups first.
    Yields(u64),
    /// An agent's run took it or will, or no conversation can take it now;
    /// a change that lets one take it wakes the courier.
    Elsewhere,
    /// Handing it over failed in a way nothing reports, so the courier tries
    /// again after [`RETRY`].
    Failed,
}

#[cfg(test)]
mod tests {
    mod interruption;

    use super::*;
    use crate::control::transcript_output::{Arrival, arrival_phrase};

    #[test]
    fn an_agent_name_matching_another_lineages_id_prefix_is_refused() {
        use crate::agent_execution::{HostedSession, Submit};

        let name = "host::agent_execution::mailbox::tests::an_agent_name_matching_another_lineages_id_prefix_is_refused";
        if super::super::tests::isolated(name).is_some() {
            return;
        }
        let (host, mut request, path) = super::super::tests::fixture();
        let store = registry(&host).unwrap();
        let mut store = store.lock().unwrap();
        let bind = |store: &mut crate::host::model::Registry, request: &Submit, id: TerminalId| {
            let accepted = store.submit_agent(&Origin::User, request, 1).unwrap();
            let recipe = crate::model::LaunchRecipe::shell(path.with_file_name("project")).unwrap();
            store
                .bind_agent(
                    accepted.agent.id,
                    None,
                    HostedSession::Chat(chat::Session {
                        id,
                        proof: None,
                        terminal: None,
                        native_continuity: Default::default(),
                        owned_codex_listener: None,
                        launch: chat::Launch {
                            provider: crate::agent::Provider::Claude,
                            recipe,
                            session_id: None,
                            draft_model: None,
                        },
                    }),
                )
                .unwrap()
        };
        let id: TerminalId = "fade0000-0000-4000-8000-000000000001".parse().unwrap();
        let original: TerminalId = "face0000-0000-4000-8000-000000000001".parse().unwrap();
        let other = bind(&mut store, &request, id);
        assert_eq!(
            store
                .succeed(id, original, None, |_| false)
                .unwrap()
                .lineage,
            Lineage(original)
        );
        request.name = Some("face0000-0000".into());
        request.idempotency_key = "named".into();
        let named_session = "87650000-0000-4000-8000-000000000001".parse().unwrap();
        let named = bind(&mut store, &request, named_session);
        let resolve = |handle: &str| resolve(&store, &[], &Lineage, &Origin::User, handle);
        let error = resolve("face0000-0000").unwrap_err();
        assert!(
            error.contains("by name") && error.contains("by ID"),
            "{error}"
        );
        assert_eq!(resolve("fade0000-0000").unwrap(), Some(Lineage(original)));
        assert_eq!(
            resolve(&other.id.to_string()).unwrap(),
            Some(Lineage(original))
        );
        assert_eq!(
            resolve(&named.id.to_string()).unwrap(),
            Some(Lineage(named_session))
        );
    }

    fn prompt_item(text: String) -> chat::Item {
        chat::Item {
            id: "courier-prompt".into(),
            role: chat::Role::User,
            content: chat::ItemContent::Text {
                text,
                thinking: false,
                phase: Default::default(),
            },
            started_at: None,
            at: None,
        }
    }

    #[test]
    fn delivery_evidence_survives_pruning_and_rollback_for_exact_predecessors() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("model.sqlite3");
        let first = TerminalId::new();
        let next = TerminalId::new();
        let unrelated = TerminalId::new();
        let message = Message {
            id: MessageId::new(),
            from: Party::user(),
            to: Party {
                lineage: Some(crate::agent_execution::Lineage(first)),
                session: Some(first),
                title: None,
                device: None,
            },
            reply_to: None,
            body: "Keep this message after inbox expiry".into(),
            wait_until_ms: None,
            state: State::Pending,
            created_ms: 0,
        };
        let prompt = FramedPrompt::batch([&message], 0);

        {
            let mut registry = crate::host::model::Registry::at(&path).unwrap();
            drop(registry.succeed(next, first, None, |_| false).unwrap());
            registry.post_message(&message).unwrap();
            assert!(registry.deliver_message(message.id, first, 0).unwrap());
            let seal = Seal::new(registry.mailbox_key().unwrap());
            let frames = registry.open_delivered_frames().unwrap();
            let evidence = prompt.evidence(&seal, first);
            assert!(frames.record(first, &evidence).unwrap());
            assert!(!frames.record(first, &evidence).unwrap());
            assert_eq!(registry.prune_messages(1).unwrap(), 1);
        }
        // Cold rollback edits the workspace schema, then the matched upgrade
        // reopens it. The evidence survives both conversions.
        crate::host::model::Registry::downgrade_at(&path, 33).unwrap();
        let host = crate::host::service::test_host();
        assert!(
            host.lock()
                .unwrap()
                .install_model(crate::host::model::Registry::at(&path).unwrap())
        );
        {
            let state = host.lock().unwrap();
            let registry = state.execution_registry.as_ref().unwrap().lock().unwrap();
            assert!(registry.message(message.id).unwrap().is_none());
        }
        let tampered = prompt_item(prompt.text.replace("Keep this", "Change this"));
        let item = prompt_item(prompt.text);
        for recipient in [first, next, unrelated] {
            let recognizer = super::recognizer(&host, recipient).unwrap();
            let retained = recognizer.delegate_to_retained_owner().into_recognizer();
            for recognizer in [recognizer.as_ref(), &retained] {
                assert_eq!(
                    recognizer.recognized(&item).is_some(),
                    recipient != unrelated
                );
                assert!(recognizer.recognized(&tampered).is_none());
            }
        }
    }

    #[test]
    fn courier_defers_new_dispatch_and_wakes_when_the_update_releases_its_fence() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = directory.path().join("run");
        let filename = if crate::instance::IS_DEVELOPMENT {
            "cagents-development-ui.lock.update"
        } else {
            "cagents-ui.lock.update"
        };
        let host = crate::host::service::test_host();
        {
            let mut state = host.lock().unwrap();
            state.execution_registry = Some(Arc::new(Mutex::new(
                crate::host::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap(),
            )));
            state.mailbox_seal = Some(Arc::new(Seal::new([7; 32])));
        }
        let courier = Courier::start_in(&host, Some(runtime.clone())).unwrap();
        courier.wait_for_scan(0);
        assert!(defers_for_update(&host), "a failed probe must defer work");
        std::fs::create_dir(&runtime).unwrap();
        assert!(
            !defers_for_update(&host),
            "a new request rechecks the fence"
        );

        let fence = crate::instance::owned_file_lock(
            std::fs::File::create(runtime.join(filename)).unwrap(),
            libc::LOCK_EX,
        )
        .unwrap();
        for _ in 0..2 {
            assert!(with_control(&host, || panic!("started during the update")).is_none());
        }
        let generation = {
            let state = courier.handle.0.state.lock().unwrap();
            assert!(state.update == UpdateWait::Held);
            state.generation
        };
        drop(fence);
        courier.wait_for_scan(generation + 1);
        assert!(courier.handle.0.state.lock().unwrap().update == UpdateWait::Open);
        assert_eq!(with_control(&host, || "delivered"), Some("delivered"));
    }

    /// A confirmed update's drain holds new work as its fence does, but
    /// lets requests through to be accepted and held: only the fence refuses
    /// them. Releasing the drain wakes the courier to start what it held.
    #[test]
    fn courier_holds_work_while_an_update_drains_without_refusing_it() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = directory.path().join("run");
        std::fs::create_dir(&runtime).unwrap();
        let host = crate::host::service::test_host();
        {
            let mut state = host.lock().unwrap();
            state.execution_registry = Some(Arc::new(Mutex::new(
                crate::host::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap(),
            )));
            state.mailbox_seal = Some(Arc::new(Seal::new([7; 32])));
        }
        let courier = Courier::start_in(&host, Some(runtime.clone())).unwrap();
        courier.wait_for_scan(0);
        assert!(!defers_for_update(&host));
        assert!(!refuses_for_update(&host));

        let drain = crate::instance::UpdateDrain::acquire_in(&runtime).unwrap();
        assert!(defers_for_update(&host), "a drain holds new work");
        assert!(
            !refuses_for_update(&host),
            "a drain accepts work to hold it"
        );
        assert!(with_control(&host, || panic!("started while draining")).is_none());
        let generation = {
            let state = courier.handle.0.state.lock().unwrap();
            assert!(state.update == UpdateWait::Held);
            state.generation
        };
        drop(drain);
        courier.wait_for_scan(generation + 1);
        assert!(courier.handle.0.state.lock().unwrap().update == UpdateWait::Open);
        assert_eq!(with_control(&host, || "delivered"), Some("delivered"));
    }

    #[test]
    fn courier_requeues_a_claim_if_a_request_arrives_after_its_idle_scan() {
        use crate::{
            agent_execution::mailbox::Party, chat::runtime::courier_tests::RequestRaceFixture,
        };

        let directory = tempfile::tempdir().unwrap();
        let registry = Arc::new(Mutex::new(
            crate::host::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap(),
        ));
        let session = TerminalId::new();
        let message = Message {
            id: crate::model::MessageId::new(),
            from: Party::user(),
            to: Party {
                lineage: Some(Lineage(session)),
                session: None,
                title: None,
                device: None,
            },
            reply_to: None,
            body: "Deliver exactly once after the outstanding approval clears".into(),
            wait_until_ms: None,
            state: State::Pending,
            created_ms: super::super::now(),
        };
        registry.lock().unwrap().post_message(&message).unwrap();
        let frames = Arc::new(registry.lock().unwrap().open_delivered_frames().unwrap());
        let courier = Handle(Arc::new(Inner {
            claim_epoch: uuid::Uuid::new_v4(),
            update_runtime: None,
            host: Weak::new(),
            registry: registry.clone(),
            seal: Arc::new(Seal::new([7; 32])),
            frames: Some(frames.clone()),
            state: Mutex::default(),
            wait: wait::Wait::new(),
            devices: Default::default(),
            limits: Mutex::default(),
            yielding: Mutex::default(),
            scanned_generation: Mutex::new(None),
            scanned: Condvar::new(),
            answering: Default::default(),
        }));
        let recognizer = frames.recognizer(&courier.0.seal, vec![session]);
        let prompt = prompt_item(FramedPrompt::batch([&message], 0).text);
        let stored = || {
            registry
                .lock()
                .unwrap()
                .message(message.id)
                .unwrap()
                .unwrap()
        };
        let mut actor = RequestRaceFixture::new();
        // This is the courier's real eligibility observation. The gated adapter
        // step will publish a request before the queued prompt runs.
        assert!(actor.handle.is_idle());
        actor.begin_request();
        let delivery_courier = courier.clone();
        let delivery_handle = actor.handle.clone();
        let delivery_message = message.clone();
        struct Delivery(Option<std::thread::JoinHandle<Result<HandOver, String>>>);
        impl Delivery {
            fn finish(mut self) {
                self.0.take().unwrap().join().unwrap().unwrap();
            }
        }
        impl Drop for Delivery {
            fn drop(&mut self) {
                if let Some(worker) = self.0.take() {
                    // The actor gate has a bounded failure path even if an
                    // earlier assertion unwinds before explicit release.
                    let _ = worker.join();
                }
            }
        }
        let delivery = Delivery(Some(std::thread::spawn(move || {
            delivery_courier
                .hand_over(
                    std::slice::from_ref(&delivery_message),
                    delivery_message.id,
                    session,
                    &delivery_handle,
                    chat::runtime::CourierEntry::Prompt,
                    Waits::PASS,
                    false,
                )
                .map(|(handed, _)| handed)
        })));
        actor.wait_for_queued_prompt();
        assert_eq!(
            stored().state,
            State::Delivered,
            "the real claim preceded dequeue"
        );
        actor.release_request();
        delivery.finish();
        let refused = stored();
        assert_eq!(refused.id, message.id);
        assert_eq!(
            refused.state,
            State::Pending,
            "refused mail must remain retryable"
        );
        assert_eq!(refused.to.session, None);
        assert!(recognizer.recognized(&prompt).is_none());
        assert_eq!(
            actor.prompt_count(),
            0,
            "an unanswered request cannot admit mail"
        );
        assert_eq!(actor.handle.requests().len(), 1);

        courier
            .hand_over(
                std::slice::from_ref(&message),
                message.id,
                session,
                &actor.handle,
                chat::runtime::CourierEntry::Prompt,
                Waits::PASS,
                false,
            )
            .unwrap();
        assert_eq!(stored().state, State::Pending);
        assert_eq!(
            actor.prompt_count(),
            0,
            "an unchanged request stays protected"
        );
        actor.clear_request();
        assert!(actor.handle.is_idle());
        courier
            .hand_over(
                std::slice::from_ref(&message),
                message.id,
                session,
                &actor.handle,
                chat::runtime::CourierEntry::Prompt,
                Waits::PASS,
                false,
            )
            .unwrap();
        let delivered = stored();
        assert_eq!(delivered.state, State::Delivered);
        assert_eq!(delivered.to.session, Some(session));
        assert!(recognizer.recognized(&prompt).is_some());
        assert_eq!(actor.prompt_count(), 1);
        courier
            .hand_over(
                std::slice::from_ref(&message),
                message.id,
                session,
                &actor.handle,
                chat::runtime::CourierEntry::Prompt,
                Waits::PASS,
                false,
            )
            .unwrap();
        assert_eq!(stored(), delivered);
        assert_eq!(
            actor.prompt_count(),
            1,
            "a settled message cannot be resubmitted"
        );
        actor.close();
    }

    #[test]
    fn courier_keeps_delivery_after_actor_step_fails_with_queued_input() {
        use crate::{
            agent_execution::mailbox::Party, chat::runtime::courier_tests::RequestRaceFixture,
        };
        let directory = tempfile::tempdir().unwrap();
        let registry = Arc::new(Mutex::new(
            crate::host::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap(),
        ));
        let session = TerminalId::new();
        let message = Message {
            id: MessageId::new(),
            from: Party::user(),
            to: Party {
                lineage: Some(Lineage(session)),
                session: None,
                title: None,
                device: None,
            },
            reply_to: None,
            body: "Do not replay input after a failed actor step".into(),
            wait_until_ms: None,
            state: State::Pending,
            created_ms: super::super::now(),
        };
        registry.lock().unwrap().post_message(&message).unwrap();
        let courier = Handle(Arc::new(Inner {
            claim_epoch: uuid::Uuid::new_v4(),
            update_runtime: None,
            host: Weak::new(),
            registry: registry.clone(),
            seal: Arc::new(Seal::new([8; 32])),
            frames: None,
            state: Mutex::default(),
            wait: wait::Wait::new(),
            devices: Default::default(),
            limits: Mutex::default(),
            yielding: Mutex::default(),
            scanned_generation: Mutex::new(None),
            scanned: Condvar::new(),
            answering: Default::default(),
        }));
        let mut actor = RequestRaceFixture::with_input_failure(true);
        courier
            .hand_over(
                std::slice::from_ref(&message),
                message.id,
                session,
                &actor.handle,
                chat::runtime::CourierEntry::Prompt,
                Waits::PASS,
                false,
            )
            .unwrap();
        let delivered = registry
            .lock()
            .unwrap()
            .message(message.id)
            .unwrap()
            .unwrap();
        assert_eq!(delivered.state, State::Delivered);
        assert_eq!(delivered.to.session, Some(session));
        // A later idle actor must not receive a replacement prompt, even if
        // the first actor exited before its caller could observe provider I/O.
        let mut successor = RequestRaceFixture::new();
        courier
            .hand_over(
                std::slice::from_ref(&message),
                message.id,
                session,
                &successor.handle,
                chat::runtime::CourierEntry::Prompt,
                Waits::PASS,
                false,
            )
            .unwrap();
        assert_eq!(actor.prompt_count(), 1);
        assert_eq!(successor.prompt_count(), 0);
        actor.close();
        successor.close();
    }

    #[test]
    fn retained_idle_uncertainty_keeps_the_courier_claim_and_explicit_refusal_requeues() {
        use crate::chat::runtime::{Handle as RuntimeHandle, RetainedInputOutcome};
        for outcome in [
            RetainedInputOutcome::Acknowledged(Err("provider refused idle input".into())),
            RetainedInputOutcome::Unknown("provider effect remains unknown".into()),
            RetainedInputOutcome::Unavailable,
            RetainedInputOutcome::Disconnected,
        ] {
            let refused = matches!(&outcome, RetainedInputOutcome::Acknowledged(Err(_)));
            let awaits_receipt = matches!(
                &outcome,
                RetainedInputOutcome::Unavailable | RetainedInputOutcome::Disconnected
            );
            let directory = tempfile::tempdir().unwrap();
            let registry = Arc::new(Mutex::new(
                crate::host::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap(),
            ));
            let session = TerminalId::new();
            let message = Message {
                id: MessageId::new(),
                from: Party::user(),
                to: Party {
                    lineage: Some(Lineage(session)),
                    session: None,
                    title: None,
                    device: None,
                },
                reply_to: None,
                body: "A courier input must not be regenerated after an uncertain effect".into(),
                wait_until_ms: None,
                state: State::Pending,
                created_ms: super::super::now(),
            };
            registry.lock().unwrap().post_message(&message).unwrap();
            let frames = Arc::new(registry.lock().unwrap().open_delivered_frames().unwrap());
            let courier = Handle(Arc::new(Inner {
                claim_epoch: uuid::Uuid::new_v4(),
                update_runtime: None,
                host: Weak::new(),
                registry: registry.clone(),
                seal: Arc::new(Seal::new([9; 32])),
                frames: Some(frames.clone()),
                state: Mutex::default(),
                wait: wait::Wait::new(),
                devices: Default::default(),
                limits: Mutex::default(),
                yielding: Mutex::default(),
                scanned_generation: Mutex::new(None),
                scanned: Condvar::new(),
                answering: Default::default(),
            }));
            let recognizer = frames.recognizer(&courier.0.seal, vec![session]);
            let prompt = prompt_item(FramedPrompt::batch([&message], 0).text);
            let stored = || {
                registry
                    .lock()
                    .unwrap()
                    .message(message.id)
                    .unwrap()
                    .unwrap()
            };
            let (actor, answer) = RuntimeHandle::fixture_retained_input();
            let delivery_courier = courier.clone();
            let delivery_actor = actor.clone();
            let delivery_message = message.clone();
            let delivery = std::thread::spawn(move || {
                delivery_courier.hand_over(
                    std::slice::from_ref(&delivery_message),
                    delivery_message.id,
                    session,
                    &delivery_actor,
                    chat::runtime::CourierEntry::Prompt,
                    Waits::PASS,
                    false,
                )
            });
            // The proxy admitted the framed input after the courier
            // committed the claim and its delivery evidence.
            assert_eq!(answer(outcome), 1);
            delivery.join().unwrap().unwrap();
            assert_eq!(recognizer.recognized(&prompt).is_some(), !refused);
            let settled = stored();
            if refused {
                assert_eq!(settled.state, State::Pending);
                assert_eq!(settled.to.session, None);
                assert!(actor.pending_retained_inputs().is_empty());
                // A later positive receipt can deliver the same durable mail.
                let (retry_actor, answer) = RuntimeHandle::fixture_retained_input();
                let retry_courier = courier.clone();
                let retry_message = message.clone();
                let retry = std::thread::spawn(move || {
                    retry_courier.hand_over(
                        std::slice::from_ref(&retry_message),
                        retry_message.id,
                        session,
                        &retry_actor,
                        chat::runtime::CourierEntry::Prompt,
                        Waits::PASS,
                        false,
                    )
                });
                assert_eq!(answer(RetainedInputOutcome::Acknowledged(Ok(()))), 1);
                retry.join().unwrap().unwrap();
                assert_eq!(stored().state, State::Delivered);
            } else {
                assert_eq!(settled.state, State::Delivered);
                assert_eq!(settled.to.session, Some(session));
                let retained = actor.pending_retained_inputs();
                // Unknown is a received, terminal receipt. Connection
                // loss retains the envelope until replay yields a receipt.
                assert_eq!(retained.len(), usize::from(awaits_receipt));
                if let Some(envelope) = retained.first() {
                    assert_eq!(envelope.sequence, 1);
                }
                // The real courier path must observe Delivered and return
                // before allocating any replacement input envelope.
                courier
                    .hand_over(
                        std::slice::from_ref(&message),
                        message.id,
                        session,
                        &actor,
                        chat::runtime::CourierEntry::Prompt,
                        Waits::PASS,
                        false,
                    )
                    .unwrap();
                assert_eq!(stored(), settled);
                assert_eq!(actor.pending_retained_inputs(), retained);
            }
        }
    }

    #[test]
    fn terminal_attention_requires_a_unique_live_provider_and_tracks_successor() {
        use crate::{
            agent::{ActivityState, Provider},
            agent_execution::directory::Surface,
        };
        let original = TerminalId::new();
        let successor = TerminalId::new();
        let lineage = Lineage(original);
        let heads = std::collections::BTreeMap::from([(lineage, MessageId::new())]);
        let lineages =
            std::collections::BTreeMap::from([(successor, lineage), (original, lineage)]);
        let none = BTreeSet::new();
        let terminal = (
            successor,
            Surface::Terminal,
            Some(Provider::Claude),
            ActivityState::Working,
        );
        let events = terminal_attention(&heads, &[terminal], &lineages, &none);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].source_session(), Some(successor));
        assert_eq!(
            events[0].target,
            crate::notifications::Target::SessionInbox(lineage)
        );
        assert!(events[0].validate().is_ok());
        assert!(terminal_attention(&heads, &[], &lineages, &none).is_empty());
        assert!(
            terminal_attention(
                &heads,
                &[(
                    successor,
                    Surface::Chat,
                    Some(Provider::Claude),
                    ActivityState::Working
                )],
                &lineages,
                &none
            )
            .is_empty()
        );
        assert!(
            terminal_attention(
                &heads,
                &[(successor, Surface::Terminal, None, ActivityState::Working)],
                &lineages,
                &none
            )
            .is_empty()
        );
        assert!(
            terminal_attention(
                &heads,
                &[
                    terminal,
                    (
                        original,
                        Surface::Terminal,
                        Some(Provider::Claude),
                        ActivityState::Working
                    )
                ],
                &lineages,
                &none
            )
            .is_empty()
        );
    }

    #[test]
    fn a_working_agent_whose_hook_takes_its_messages_raises_no_inbox_alert() {
        use crate::{
            agent::{ActivityState, Provider},
            agent_execution::directory::Surface,
        };
        let id = TerminalId::new();
        let heads = std::collections::BTreeMap::from([(Lineage(id), MessageId::new())]);
        let hooked = BTreeSet::from([id]);
        let alerts = |state| {
            terminal_attention(
                &heads,
                &[(id, Surface::Terminal, Some(Provider::Antigravity), state)],
                &Default::default(),
                &hooked,
            )
            .len()
        };
        assert_eq!(alerts(ActivityState::Working), 0);
        // Idle, its hook has no step to take them into.
        assert_eq!(alerts(ActivityState::Idle), 1);
        assert_eq!(alerts(ActivityState::Unknown), 1);
    }

    #[test]
    fn courier_survives_prune_and_delivery_panics_and_stops() {
        let directory = tempfile::tempdir().unwrap();
        let host = crate::host::service::test_host();
        let handle = Handle(Arc::new(Inner {
            claim_epoch: uuid::Uuid::new_v4(),
            update_runtime: None,
            host: Arc::downgrade(&host),
            registry: Arc::new(Mutex::new(
                crate::host::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap(),
            )),
            seal: Arc::new(Seal::new([7; 32])),
            frames: None,
            state: Mutex::default(),
            wait: wait::Wait::new(),
            devices: Default::default(),
            limits: Mutex::default(),
            yielding: Mutex::default(),
            scanned_generation: Mutex::new(None),
            scanned: Condvar::new(),
            answering: Default::default(),
        }));
        let owner = handle.clone();
        let (reported, received) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let mut deliveries = 0;
            owner.run_with(
                || panic!("injected pruning failure"),
                |host| {
                    deliveries += 1;
                    if deliveries == 1 {
                        owner.wake();
                        let _guard = host.lock().unwrap();
                        let _reentrant = host.lock().unwrap();
                        unreachable!();
                    }
                    // The guard from the failed attempt has unwound.
                    let _guard = host.lock().unwrap();
                    owner.0.state.lock().unwrap().stopped = true;
                    owner.0.wait.wake();
                    reported.send(deliveries).unwrap();
                    Ok(None)
                },
            );
        });
        assert_eq!(received.recv_timeout(Duration::from_secs(5)).unwrap(), 2);
        thread.join().unwrap();
    }

    #[test]
    fn courier_uses_real_deadlines_and_retries_only_failures() {
        let prune_in = Duration::from_secs(1800);
        let now = 1_000_000;
        assert_eq!(courier_deadline(&Ok(None), now, prune_in), now + 1_800_000);
        assert_eq!(
            courier_deadline(&Err("no".into()), now, prune_in),
            now + RETRY.as_millis() as u64
        );
        assert_eq!(
            courier_deadline(&Ok(Some(now - 5)), now, prune_in),
            now + 50,
            "a past deadline must not spin"
        );
        assert_eq!(
            courier_deadline(&Ok(Some(now + 3_000)), now, prune_in),
            now + 3_000
        );
        assert_eq!(
            courier_deadline(&Ok(Some(now + 300_000)), now, prune_in),
            now + 300_000,
            "a far deadline needs no recheck"
        );
        assert_eq!(
            courier_deadline(&Ok(Some(now + 3_600_000)), now, prune_in),
            now + 1_800_000
        );
    }

    #[test]
    fn an_edge_after_a_pass_begins_ends_the_next_wait() {
        // Linux falls back to the condition variable when it cannot create
        // the descriptors, so both must hold the same contract there.
        #[cfg(target_os = "linux")]
        let waits = [wait::Wait::new(), wait::Wait::portable()];
        #[cfg(not(target_os = "linux"))]
        let waits = [wait::Wait::new()];
        for wait in waits {
            wait.wake();
            wait.begin_pass();
            // The edge before the pass began was consumed by it.
            let start = Instant::now();
            wait.until(super::super::now() + 50).unwrap();
            assert!(start.elapsed() >= Duration::from_millis(40));
            wait.begin_pass();
            wait.wake();
            let start = Instant::now();
            wait.until(super::super::now() + 60_000).unwrap();
            assert!(start.elapsed() < Duration::from_secs(5));
            // The fallback wait without a deadline timer ends on an edge too.
            wait.begin_pass();
            let start = Instant::now();
            wait.edge_within(Duration::from_millis(50)).unwrap();
            assert!(start.elapsed() >= Duration::from_millis(40));
            wait.wake();
            let start = Instant::now();
            wait.edge_within(Duration::from_secs(60)).unwrap();
            assert!(start.elapsed() < Duration::from_secs(5));
        }
    }

    #[test]
    fn atomic_account_cache_replacement_wakes_the_courier() {
        let temporary = tempfile::tempdir().unwrap();
        let handle = Handle(Arc::new(Inner {
            claim_epoch: uuid::Uuid::new_v4(),
            host: Weak::new(),
            registry: Arc::new(Mutex::new(
                crate::host::model::Registry::at(&temporary.path().join("model.sqlite3")).unwrap(),
            )),
            seal: Arc::new(Seal::new([7; 32])),
            frames: None,
            state: Mutex::default(),
            wait: wait::Wait::new(),
            devices: Default::default(),
            limits: Mutex::default(),
            yielding: Mutex::default(),
            update_runtime: None,
            scanned_generation: Mutex::new(None),
            scanned: Condvar::new(),
            answering: Default::default(),
        }));
        let account = temporary.path().join("account-usage.json");
        std::fs::write(&account, "initial fixture").unwrap();
        let mut watched = account_watch::AccountWatch::for_files(vec![account.clone()].into());
        assert!(watched.refresh(&handle));
        let sibling = temporary.path().join("replacement.json");
        std::fs::write(&sibling, "fixture replacement").unwrap();
        // Private reads of the account registry repeat its chmod.
        std::fs::set_permissions(&account, std::fs::metadata(&account).unwrap().permissions())
            .unwrap();
        let deadline = super::super::now() + 50;
        handle.0.wait.until(deadline).unwrap();
        assert!(
            super::super::now() >= deadline,
            "a metadata change woke the courier"
        );

        let _busy = handle.0.state.lock().unwrap();
        std::fs::rename(sibling, account).unwrap();
        let deadline = super::super::now() + 5_000;
        handle.0.wait.until(deadline).unwrap();
        assert!(
            super::super::now() < deadline,
            "the watcher waited for courier state"
        );
    }

    #[test]
    fn pending_mail_for_an_offline_lineage_needs_no_retry() {
        let temporary = tempfile::tempdir().unwrap();
        let mut model =
            crate::host::model::Registry::at(&temporary.path().join("model.sqlite3")).unwrap();
        model
            .post_message(&Message {
                id: MessageId::new(),
                to: Party {
                    lineage: Some(Lineage(TerminalId::new())),
                    session: None,
                    title: None,
                    device: None,
                },
                from: Party {
                    lineage: None,
                    session: None,
                    title: None,
                    device: None,
                },
                reply_to: None,
                body: "Read when you return".into(),
                wait_until_ms: None,
                state: State::Pending,
                created_ms: super::super::now(),
            })
            .unwrap();
        let host = crate::host::service::test_host();
        host.lock().unwrap().install_model(model);
        let courier = Courier::start(&host).unwrap();
        courier.wait_for_scan(0);
        assert_eq!(courier.handle.deliver(&host, true).unwrap(), None);
    }

    #[test]
    fn empty_courier_waits_for_an_event_instead_of_the_fallback_tick() {
        let directory = tempfile::tempdir().unwrap();
        let host = crate::host::service::test_host();
        let handle = Handle(Arc::new(Inner {
            claim_epoch: uuid::Uuid::new_v4(),
            update_runtime: None,
            host: Arc::downgrade(&host),
            registry: Arc::new(Mutex::new(
                crate::host::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap(),
            )),
            seal: Arc::new(Seal::new([7; 32])),
            frames: None,
            state: Mutex::default(),
            wait: wait::Wait::new(),
            devices: Default::default(),
            limits: Mutex::default(),
            yielding: Mutex::default(),
            scanned_generation: Mutex::new(None),
            scanned: Condvar::new(),
            answering: Default::default(),
        }));
        let wake = handle.clone();
        let (reported, received) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let mut deliveries = 0;
            handle.run_with(
                || Ok(()),
                |_| {
                    deliveries += 1;
                    reported.send(deliveries).unwrap();
                    if deliveries == 2 {
                        handle.0.state.lock().unwrap().stopped = true;
                        handle.0.wait.wake();
                    }
                    Ok(None)
                },
            );
        });
        assert_eq!(received.recv_timeout(Duration::from_secs(5)).unwrap(), 1);
        assert!(
            received.recv_timeout(Duration::from_millis(100)).is_err(),
            "an empty courier must not create a periodic wake"
        );
        wake.wake();
        assert_eq!(received.recv_timeout(Duration::from_secs(5)).unwrap(), 2);
        thread.join().unwrap();
    }

    /// A courier over a test host listing one live conversation, on a real
    /// actor, with messages from the person waiting for it.
    struct Delivering {
        courier: Handle,
        host: SharedHost,
        registry: SharedRegistry,
        session: TerminalId,
        actor: crate::chat::runtime::courier_tests::RequestRaceFixture,
        messages: Vec<Message>,
        _directory: tempfile::TempDir,
    }

    #[test]
    fn compaction_waits_behind_person_input_and_coalesces_queued_requests() {
        use crate::agent_execution::{Compaction, CompactionState, Operation, Reply};
        let fixture = Delivering::new(&[]);
        {
            let mut state = fixture.host.lock().unwrap();
            state.execution_registry = Some(fixture.registry.clone());
            state.mailbox = Some(fixture.courier.clone());
        }
        let target = fixture.session.to_string();
        let operation = || Operation::Compact(target[..8].into());
        let compact = |authority| super::super::process(&fixture.host, authority, operation());
        assert!(compact(Authority::session("invalid".into())).is_err());

        let Reply::Sessions(sessions) = super::super::process(
            &fixture.host,
            Authority::default(),
            Operation::Sessions(Scope::All),
        )
        .unwrap() else {
            panic!("expected sessions")
        };
        let context = sessions.sessions[0].context.unwrap();
        assert_eq!(context.tokens, 42_000);
        assert_eq!(context.budget, Some(168_000));
        assert_eq!(context.used_fraction(), Some(0.25));

        let expect = |state| {
            Reply::Compact(Compaction {
                session: fixture.session,
                state,
            })
        };
        let pass = || {
            fixture
                .courier
                .deliver_compactions(&fixture.host, &BTreeMap::new())
        };
        assert_eq!(
            compact(Authority::default()).unwrap(),
            expect(CompactionState::Submitted)
        );
        fixture.actor.finish_compaction();

        fixture.actor.set_persons_queue(true);
        for _ in 0..2 {
            assert_eq!(
                compact(Authority::default()).unwrap(),
                expect(CompactionState::Queued)
            );
        }
        pass();
        assert_eq!(fixture.actor.compaction_count(), 1);
        fixture.actor.set_persons_queue(false);
        pass();
        pass();
        assert_eq!(fixture.actor.compaction_count(), 2);
        assert_eq!(fixture.actor.prompt_count(), 0);
    }

    #[test]
    fn tracked_compaction_preserves_the_receipt_across_busy_delivery() {
        use crate::agent_execution::{CompactionState, Operation, Reply};
        let fixture = Delivering::new(&[]);
        {
            let mut state = fixture.host.lock().unwrap();
            state.execution_registry = Some(fixture.registry.clone());
            state.mailbox = Some(fixture.courier.clone());
        }
        let request = |operation| {
            let Reply::TrackedCompaction(result) =
                super::super::process(&fixture.host, Authority::default(), operation).unwrap()
            else {
                panic!("expected a tracked receipt");
            };
            assert_eq!(result.compaction.session, fixture.session);
            result
        };
        fixture
            .actor
            .handle
            .command(crate::chat::Command::SetModel {
                model: "busy".into(),
                reasoning: None,
            })
            .unwrap();
        let target = || Operation::CompactTracked(fixture.session.to_string());
        let queued = request(target());
        assert_eq!(queued.compaction.state, CompactionState::Queued);
        assert_eq!(request(target()), queued);
        let status = || {
            request(Operation::CompactionStatus(queued.request.unwrap()))
                .compaction
                .state
        };
        assert_eq!(status(), CompactionState::Queued);
        fixture
            .actor
            .handle
            .command(crate::chat::Command::Interrupt)
            .unwrap();
        fixture
            .courier
            .deliver_compactions(&fixture.host, &BTreeMap::new());
        assert_eq!(status(), CompactionState::Submitted);
        fixture.actor.finish_compaction();
        assert_eq!(status(), CompactionState::Completed);
        assert_eq!(fixture.actor.compaction_count(), 1);
    }

    #[test]
    fn compaction_queue_never_transfers_to_a_replacement_actor() {
        use crate::agent_execution::{Compaction, CompactionState, Operation, Reply};
        use crate::chat::runtime::courier_tests::RequestRaceFixture;
        let fixture = Delivering::new(&[]);
        {
            let mut state = fixture.host.lock().unwrap();
            state.execution_registry = Some(fixture.registry.clone());
            state.mailbox = Some(fixture.courier.clone());
        }
        let compact = || {
            super::super::process(
                &fixture.host,
                Authority::default(),
                Operation::Compact(fixture.session.to_string()),
            )
            .unwrap()
        };
        let expect = |state| {
            Reply::Compact(Compaction {
                session: fixture.session,
                state,
            })
        };
        fixture.actor.set_persons_queue(true);
        assert_eq!(compact(), expect(CompactionState::Queued));

        let replacement = RequestRaceFixture::without_compaction();
        fixture
            .host
            .lock()
            .unwrap()
            .chats
            .get_mut(&fixture.session)
            .unwrap()
            .handle = replacement.handle.clone();
        fixture
            .courier
            .deliver_compactions(&fixture.host, &BTreeMap::new());
        assert_eq!(compact(), expect(CompactionState::Unsupported));
        assert_eq!(replacement.compaction_count(), 0);
        assert_eq!(fixture.actor.compaction_count(), 0);
    }

    impl Delivering {
        /// `bodies` are written oldest first.
        fn new(bodies: &[&str]) -> Self {
            Self::with(
                bodies,
                crate::chat::runtime::courier_tests::RequestRaceFixture::new(),
            )
        }

        /// As [`Self::new`], for the conversation `actor` hosts.
        fn with(
            bodies: &[&str],
            actor: crate::chat::runtime::courier_tests::RequestRaceFixture,
        ) -> Self {
            let directory = tempfile::tempdir().unwrap();
            let host = crate::host::service::test_host();
            let registry = Arc::new(Mutex::new(
                crate::host::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap(),
            ));
            let session = TerminalId::new();
            let mut recipe = crate::model::LaunchRecipe::shell(directory.path().into()).unwrap();
            recipe.program = "/bin/cat".into();
            recipe.arguments.clear();
            host.lock().unwrap().chats.insert(
                session,
                crate::host::chat::Record {
                    execution_instance: uuid::Uuid::new_v4(),
                    console_recipe: None,
                    paired_terminal: None,
                    session: crate::chat::Session {
                        id: session,
                        proof: None,
                        terminal: None,
                        native_continuity: Default::default(),
                        owned_codex_listener: None,
                        launch: crate::chat::Launch {
                            provider: crate::agent::Provider::Omp,
                            recipe,
                            session_id: None,
                            draft_model: None,
                        },
                    },
                    handle: actor.handle.clone(),
                    source_process: None,
                    subscribers: BTreeMap::from([(1, true)]),
                    observations: Default::default(),
                    completion_observed: false,
                    returning_terminal: false,
                },
            );
            let created = super::super::now() - 1_000;
            let messages: Vec<Message> = bodies
                .iter()
                .enumerate()
                .map(|(index, body)| Message {
                    id: MessageId::new(),
                    from: Party::user(),
                    to: Party {
                        lineage: Some(Lineage(session)),
                        session: None,
                        title: None,
                        device: None,
                    },
                    reply_to: None,
                    body: (*body).into(),
                    wait_until_ms: None,
                    state: State::Pending,
                    created_ms: created + index as u64,
                })
                .collect();
            // Posted newest first: when each was written decides the order.
            for message in messages.iter().rev() {
                registry.lock().unwrap().post_message(message).unwrap();
            }
            let frames = Arc::new(registry.lock().unwrap().open_delivered_frames().unwrap());
            let courier = Handle(Arc::new(Inner {
                claim_epoch: uuid::Uuid::new_v4(),
                update_runtime: None,
                host: Arc::downgrade(&host),
                registry: registry.clone(),
                seal: Arc::new(Seal::new([7; 32])),
                frames: Some(frames),
                state: Mutex::default(),
                wait: wait::Wait::new(),
                devices: Default::default(),
                limits: Mutex::default(),
                yielding: Mutex::default(),
                scanned_generation: Mutex::new(None),
                scanned: Condvar::new(),
                answering: Default::default(),
            }));
            Self {
                courier,
                host,
                registry,
                session,
                actor,
                messages,
                _directory: directory,
            }
        }

        /// One courier pass; when it must look again.
        /// One of the courier's passes over the messages, as `deliver` makes.
        fn pass(&self) -> Option<u64> {
            self.courier.forget_yields(&self.host);
            self.courier
                .deliver_messages(&self.host, &BTreeMap::new())
                .unwrap()
                .0
        }

        fn states(&self) -> Vec<(State, Option<TerminalId>)> {
            let registry = self.registry.lock().unwrap();
            self.messages
                .iter()
                .map(|message| {
                    let stored = registry.message(message.id).unwrap().unwrap();
                    (stored.state, stored.to.session)
                })
                .collect()
        }

        fn block_claim_release(&self, id: MessageId) -> rusqlite::Connection {
            let fault = rusqlite::Connection::open(self.registry.lock().unwrap().path()).unwrap();
            fault
                .execute_batch(&format!(
                    "CREATE TRIGGER fail_claim_release BEFORE UPDATE OF state ON messages
                     WHEN OLD.state = 'delivered' AND NEW.state = 'pending' AND OLD.id = '{id}'
                     BEGIN SELECT RAISE(ABORT, 'fixture claim release unavailable'); END;"
                ))
                .unwrap();
            fault
        }

        fn all(&self, state: State) -> Vec<(State, Option<TerminalId>)> {
            let session = (state == State::Delivered).then_some(self.session);
            vec![(state, session); self.messages.len()]
        }

        /// Has a window declare it holds the person's follow-ups, or not.
        fn hold_followups(&self, held: bool) {
            let mut state = self.host.lock().unwrap();
            if held {
                state
                    .held_followups
                    .entry(self.session)
                    .or_default()
                    .insert(1);
            } else {
                state.held_followups.remove(&self.session);
            }
        }

        fn assert_batch(&self) {
            let received = self.actor.prompt_texts();
            let prompt = FramedPrompt::batch(&self.messages, 0);
            assert_eq!(received, [prompt.text]);
            let item = prompt_item(received.into_iter().next().unwrap());
            let frames = self.courier.0.frames.as_ref().unwrap();
            let seal = &self.courier.0.seal;
            assert!(matches!(
                frames
                    .recognizer(seal, vec![self.session])
                    .recognized(&item)
                    .unwrap()
                    .content,
                chat::ItemContent::Delivery {
                    kind: chat::DeliveryKind::Message,
                    ..
                }
            ));
            assert!(
                frames
                    .recognizer(seal, vec![TerminalId::new()])
                    .recognized(&item)
                    .is_none(),
                "a verbatim copy in another conversation carries no attribution"
            );
        }
    }

    #[test]
    fn every_waiting_message_reaches_the_conversation_in_one_prompt_in_order() {
        let mut fixture = Delivering::new(&["First", "Second", "Third"]);
        assert_eq!(fixture.pass(), None);
        fixture.assert_batch();
        // Each settles on its own, as the recipient reading it would.
        assert_eq!(fixture.states(), fixture.all(State::Delivered));
        // Nothing is given twice.
        fixture.pass();
        assert_eq!(fixture.actor.prompt_count(), 1);
        fixture.actor.close();
    }

    #[test]
    fn candidate_feedback_follows_the_resumed_author_as_user_text_once() {
        use crate::candidates::{Author, FeedbackDelivery};
        let mut fixture = Delivering::new(&[]);
        let author = Author {
            session: fixture.session,
            lineage: Lineage(fixture.session),
            channel: None,
            transcript_item: None,
            identity: None,
        };
        let successor = TerminalId::new();
        {
            let mut state = fixture.host.lock().unwrap();
            state.execution_registry = Some(fixture.registry.clone());
            state.mailbox = Some(fixture.courier.clone());
        }
        drop(
            fixture
                .registry
                .lock()
                .unwrap()
                .succeed(successor, fixture.session, None, |_| false)
                .unwrap(),
        );
        let id = uuid::Uuid::new_v4();
        let text = "Please simplify this.\n\nCandidate d5823; src/lib.rs:4";
        let send =
            || super::super::candidates::deliver_author(&fixture.host, &author, id, text.into());
        let message = MessageId::from_uuid(id);
        assert_eq!(send().unwrap(), FeedbackDelivery::Sent { message });
        // The author's conversation resumes in a new session, as a daemon
        // restart reopens it, before the courier hands the feedback over.
        let move_author = |from, to| {
            let mut state = fixture.host.lock().unwrap();
            let mut record = state.chats.remove(&from).unwrap();
            record.session.id = to;
            state.chats.insert(to, record);
        };
        move_author(fixture.session, successor);
        assert_eq!(
            super::super::candidates::live_author(&fixture.host, &author),
            Some(successor)
        );
        fixture.pass();
        assert_eq!(fixture.actor.prompt_texts(), [text]);
        // A retry of the same feedback is recognized and gives no second prompt.
        assert_eq!(send().unwrap(), FeedbackDelivery::Sent { message });
        fixture.pass();
        assert_eq!(fixture.actor.prompt_count(), 1);
        // With no live session in the author's lineage, feedback is refused
        // rather than left waiting for a conversation that may never return.
        let record = fixture
            .host
            .lock()
            .unwrap()
            .chats
            .remove(&successor)
            .unwrap();
        assert_eq!(
            super::super::candidates::live_author(&fixture.host, &author),
            None
        );
        let new_feedback = super::super::candidates::deliver_author(
            &fixture.host,
            &author,
            uuid::Uuid::new_v4(),
            "Another comment".into(),
        );
        assert!(new_feedback.unwrap_err().contains("session has stopped"));
        fixture.host.lock().unwrap().chats.insert(successor, record);
        fixture.actor.close();
    }

    #[test]
    fn a_running_turn_its_agent_takes_messages_into_has_them_steered_in() {
        let mut fixture = Delivering::new(&["First", "Second"]);
        fixture.actor.set_state("busy");
        // An agent that cannot be steered hears from them after its turn.
        assert_eq!(fixture.pass(), None);
        assert!(fixture.actor.steered_texts().is_empty());
        assert_eq!(fixture.states(), fixture.all(State::Pending));

        fixture.actor.set_state("steerable");
        assert_eq!(fixture.pass(), None);
        // A pass hands the steer over without waiting for its answer.
        await_answers(&fixture);
        let steered = fixture.actor.steered_texts();
        assert_eq!(steered, [FramedPrompt::batch(&fixture.messages, 0).text]);
        assert_eq!(fixture.actor.prompt_count(), 0, "no turn of its own");
        // Attributed to its sender, as a message given between turns is.
        let frames = fixture.courier.0.frames.as_ref().unwrap();
        assert!(matches!(
            frames
                .recognizer(&fixture.courier.0.seal, vec![fixture.session])
                .recognized(&prompt_item(steered[0].clone()))
                .unwrap()
                .content,
            chat::ItemContent::Delivery {
                kind: chat::DeliveryKind::Message,
                ..
            }
        ));
        assert_eq!(fixture.states(), fixture.all(State::Delivered));
        fixture.pass();
        await_answers(&fixture);
        assert_eq!(fixture.actor.steered_texts().len(), 1, "nothing twice");
        fixture.actor.close();
    }

    /// Counts a thread that waits for a steer's answer while it lives.
    pub(super) struct Answering(Arc<std::sync::atomic::AtomicUsize>);

    impl Answering {
        pub(super) fn new(count: &Arc<std::sync::atomic::AtomicUsize>) -> Self {
            count.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            Self(count.clone())
        }
    }

    impl Drop for Answering {
        fn drop(&mut self) {
            self.0.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        }
    }

    /// Waits until no thread waits for a steer's answer any more.
    fn await_answers(fixture: &Delivering) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while fixture
            .courier
            .0
            .answering
            .load(std::sync::atomic::Ordering::Acquire)
            > 0
        {
            assert!(Instant::now() < deadline, "an answer is still awaited");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_steer_refused_after_the_courier_stopped_waiting_is_delivered_after_the_turn() {
        let mut fixture = Delivering::new(&["First", "Second"]);
        fixture.actor.set_state("busy");
        // A stalled provider holds its answer to the steer.
        fixture.actor.set_state("steer-late");
        let started = Instant::now();
        assert_eq!(fixture.pass(), None);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the courier does not hold other deliveries for the answer"
        );
        // Given, perhaps taken: nobody else is given them meanwhile.
        assert_eq!(fixture.states(), fixture.all(State::Delivered));
        fixture.pass();
        assert_eq!(fixture.actor.prompt_count(), 0);

        // The provider refuses it at last: they wait for the turn's end.
        fixture.actor.set_state("refuse-steer");
        await_answers(&fixture);
        assert_eq!(fixture.states(), fixture.all(State::Pending));
        assert!(fixture.actor.steered_texts().is_empty());
        fixture.pass();
        assert_eq!(fixture.actor.prompt_count(), 0);
        fixture.actor.settle();
        fixture.pass();
        fixture.assert_batch();
        assert_eq!(fixture.states(), fixture.all(State::Delivered));
        fixture.pass();
        assert_eq!(fixture.actor.prompt_count(), 1, "once");
        fixture.actor.close();
    }

    #[test]
    fn an_immediate_refusal_is_released_after_registry_writes_recover() {
        refused_messages_recover(false);
    }

    #[test]
    fn a_late_refusal_is_released_after_registry_writes_recover_with_an_inbox_receipt() {
        refused_messages_recover(true);
    }

    fn refused_messages_recover(late: bool) {
        let mut fixture = Delivering::new(&["First", "Second"]);
        fixture.host.lock().unwrap().execution_registry = Some(fixture.registry.clone());
        let fault = fixture.block_claim_release(fixture.messages[1].id);

        if late {
            fixture.actor.set_state("busy");
            fixture.actor.set_state("steer-late");
            fixture.pass();
            fixture.actor.set_state("refuse-steer");
            await_answers(&fixture);
        } else {
            // A person's prompt was queued between selection and hand-over.
            fixture.actor.set_persons_queue(true);
            let (handed, claimed) = fixture
                .courier
                .hand_over(
                    &fixture.messages,
                    fixture.messages[0].id,
                    fixture.session,
                    &fixture.actor.handle,
                    chat::runtime::CourierEntry::Prompt,
                    Waits::PASS,
                    false,
                )
                .unwrap();
            assert!(claimed && matches!(handed, HandOver::Waits));
        }
        let partly_released = [
            (State::Pending, None),
            (State::Delivered, Some(fixture.session)),
        ];
        assert_eq!(fixture.states(), partly_released);
        let retry_at = fixture
            .courier
            .deliver(&fixture.host, true)
            .unwrap()
            .expect("the blocked message still needs a retry");
        fixture.courier.retry_claim_settlements(retry_at);
        assert_eq!(fixture.states(), partly_released);

        if late {
            // The inbox can settle the message whose claim still exists.
            fixture
                .registry
                .lock()
                .unwrap()
                .acknowledge_messages(
                    Some(Lineage(fixture.session)),
                    Some(fixture.session),
                    &Receipt {
                        ids: vec![fixture.messages[1].id],
                    },
                    super::super::now(),
                )
                .unwrap();
            fixture.actor.settle();
        } else {
            fixture.actor.set_persons_queue(false);
        }
        fault
            .execute_batch("DROP TRIGGER fail_claim_release")
            .unwrap();
        let retry_at = fixture
            .courier
            .deferred_deadline(super::super::now())
            .unwrap();
        fixture.courier.retry_claim_settlements(retry_at);
        assert_eq!(fixture.courier.deliver(&fixture.host, true).unwrap(), None);
        fixture.pass();

        let (expected_states, expected_messages) = if late {
            (
                vec![
                    (State::Delivered, Some(fixture.session)),
                    (State::Read, Some(fixture.session)),
                ],
                &fixture.messages[..1],
            )
        } else {
            (fixture.all(State::Delivered), fixture.messages.as_slice())
        };
        assert_eq!(fixture.states(), expected_states);
        assert!(fixture.actor.steered_texts().is_empty());
        assert_eq!(
            fixture.actor.prompt_texts(),
            [FramedPrompt::batch(expected_messages, 0).text],
        );
        fixture.actor.close();
    }

    #[test]
    fn a_failed_release_does_not_hold_other_refused_claims() {
        let fixture = Delivering::new(&["Blocked", "Recoverable"]);
        let _fault = fixture.block_claim_release(fixture.messages[0].id);
        let claims: Vec<_> = {
            let mut registry = fixture.registry.lock().unwrap();
            fixture
                .messages
                .iter()
                .map(|message| ClaimSettlement {
                    claim: registry
                        .deliver_messages(
                            &[message.id],
                            fixture.session,
                            super::super::now(),
                            fixture.courier.0.claim_epoch,
                        )
                        .unwrap(),
                    outcome: ClaimOutcome::ReturnPending,
                })
                .collect()
        };
        let now = super::super::now();
        fixture.courier.queue_claim_retries(claims, false, now);
        fixture.courier.retry_claim_settlements(now);
        assert!(fixture.courier.deferred_deadline(now).is_some());
        assert_eq!(
            fixture.states(),
            [
                (State::Delivered, Some(fixture.session)),
                (State::Pending, None)
            ],
        );
    }

    #[test]
    fn a_failed_immediate_release_does_not_stop_the_delivery_pass() {
        let mut first = Delivering::new(&["Refused"]);
        let mut second = Delivering::new(&["Delivered"]);
        let chat = second
            .host
            .lock()
            .unwrap()
            .chats
            .remove(&second.session)
            .unwrap();
        first
            .host
            .lock()
            .unwrap()
            .chats
            .insert(second.session, chat);
        second.messages[0].created_ms = first.messages[0].created_ms + 1;
        first
            .registry
            .lock()
            .unwrap()
            .post_message(&second.messages[0])
            .unwrap();
        let _fault = first.block_claim_release(first.messages[0].id);

        first.actor.begin_request();
        std::thread::scope(|scope| {
            let courier = first.courier.clone();
            let host = first.host.clone();
            let pass = scope.spawn(move || courier.deliver_messages(&host, &BTreeMap::new()));
            first.actor.wait_for_queued_prompt();
            first.actor.release_request();
            pass.join().unwrap().unwrap();
        });
        assert_eq!(first.actor.prompt_count(), 0);
        assert_eq!(first.states(), first.all(State::Delivered));
        assert!(
            first
                .courier
                .deferred_deadline(super::super::now())
                .is_some()
        );
        assert_eq!(
            second.actor.prompt_texts(),
            [FramedPrompt::batch(&second.messages, 0).text]
        );
        first.actor.close();
        second.actor.close();
    }

    #[test]
    fn an_accepted_delivery_survives_a_busy_confirmation_write() {
        let fixture = Delivering::new(&["Accepted"]);
        let claim = fixture
            .registry
            .lock()
            .unwrap()
            .deliver_messages(
                &[fixture.messages[0].id],
                fixture.session,
                super::super::now(),
                fixture.courier.0.claim_epoch,
            )
            .unwrap();
        let mut rival =
            rusqlite::Connection::open(fixture.registry.lock().unwrap().path()).unwrap();
        let writer = rival
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        assert!(matches!(
            answered(
                Ok(()),
                &fixture.registry,
                Some(&fixture.courier),
                claim,
                || false
            ),
            HandOver::Given
        ));
        let due = fixture
            .courier
            .deferred_deadline(super::super::now())
            .unwrap();
        writer.commit().unwrap();
        fixture.courier.retry_claim_settlements(due);
        assert_eq!(fixture.courier.deferred_deadline(due), None);

        fixture
            .registry
            .lock()
            .unwrap()
            .recover_conversation_claims(uuid::Uuid::new_v4())
            .unwrap();
        assert_eq!(fixture.states(), fixture.all(State::Delivered));
    }

    #[test]
    fn an_accepted_handover_does_not_wait_for_the_registry_lock() {
        let fixture = Delivering::new(&["Accepted"]);
        let mut registry = fixture.registry.lock().unwrap();
        let claim = registry
            .deliver_messages(
                &[fixture.messages[0].id],
                fixture.session,
                super::super::now(),
                fixture.courier.0.claim_epoch,
            )
            .unwrap();
        let reply = std::thread::scope(|scope| {
            let (send, receive) = std::sync::mpsc::channel();
            let fixture = &fixture;
            scope.spawn(move || {
                let handed = answered(
                    Ok(()),
                    &fixture.registry,
                    Some(&fixture.courier),
                    claim,
                    || false,
                );
                let _ = send.send(handed);
            });
            let reply = receive.recv_timeout(Duration::from_secs(5));
            drop(registry);
            reply
        });
        assert!(matches!(reply.unwrap(), HandOver::Given));
        let due = fixture
            .courier
            .deferred_deadline(super::super::now())
            .unwrap();
        fixture.courier.retry_claim_settlements(due);
        assert_eq!(fixture.courier.deferred_deadline(due), None);
        fixture
            .registry
            .lock()
            .unwrap()
            .recover_conversation_claims(uuid::Uuid::new_v4())
            .unwrap();
        assert_eq!(fixture.states(), fixture.all(State::Delivered));
    }

    #[test]
    fn a_restarted_courier_replays_failed_releases_and_preserves_settled_mail() {
        let mut fixture = Delivering::new(&["Confirmed", "Refused", "Read", "Legacy"]);
        let hand_over = |messages: &[Message]| {
            fixture
                .courier
                .hand_over(
                    messages,
                    messages[0].id,
                    fixture.session,
                    &fixture.actor.handle,
                    chat::runtime::CourierEntry::Prompt,
                    Waits::PASS,
                    false,
                )
                .unwrap()
                .0
        };
        assert!(matches!(hand_over(&fixture.messages[..1]), HandOver::Given));
        let fault = fixture.block_claim_release(fixture.messages[1].id);
        fixture.actor.set_persons_queue(true);
        assert!(matches!(
            hand_over(&fixture.messages[1..3]),
            HandOver::Waits
        ));
        assert_eq!(fixture.actor.prompt_count(), 1);
        let path = {
            let mut registry = fixture.registry.lock().unwrap();
            let now = super::super::now();
            registry
                .acknowledge_messages(
                    Some(Lineage(fixture.session)),
                    Some(fixture.session),
                    &Receipt {
                        ids: vec![fixture.messages[2].id],
                    },
                    now,
                )
                .unwrap();
            assert!(
                registry
                    .deliver_message(fixture.messages[3].id, fixture.session, now)
                    .unwrap()
            );
            registry.path().to_owned()
        };
        fault
            .execute(
                "UPDATE messages SET delivery_claim = randomblob(16) WHERE id = ?1",
                [fixture.messages[3].id.to_string()],
            )
            .unwrap();
        fault
            .execute_batch("DROP TRIGGER fail_claim_release")
            .unwrap();
        drop(fault);

        fixture.actor.settle();
        fixture.actor.set_persons_queue(false);
        let reopened = crate::host::model::Registry::at(&path).unwrap();
        fixture.registry = Arc::new(Mutex::new(reopened));
        {
            let mut state = fixture.host.lock().unwrap();
            state.execution_registry = Some(fixture.registry.clone());
            state.mailbox_seal = Some(fixture.courier.0.seal.clone());
            state.delivered_frames = fixture.courier.0.frames.clone();
        }
        let restarted = Courier::start(&fixture.host).unwrap();
        restarted.wait_for_scan(0);
        assert_eq!(
            fixture.actor.prompt_texts(),
            [
                FramedPrompt::batch(&fixture.messages[..1], 0).text,
                FramedPrompt::batch(&fixture.messages[1..2], 0).text,
            ]
        );
        assert_eq!(
            fixture.states(),
            [
                (State::Delivered, Some(fixture.session)),
                (State::Delivered, Some(fixture.session)),
                (State::Read, Some(fixture.session)),
                (State::Delivered, Some(fixture.session)),
            ]
        );
        fixture.actor.close();
    }

    #[test]
    fn the_courier_wakes_at_a_claim_retry_deadline_without_an_edge() {
        let fixture = Delivering::new(&["Refused"]);
        fixture.host.lock().unwrap().execution_registry = Some(fixture.registry.clone());
        fixture.actor.set_persons_queue(true);
        let claim = fixture
            .registry
            .lock()
            .unwrap()
            .deliver_messages(
                &[fixture.messages[0].id],
                fixture.session,
                super::super::now(),
                fixture.courier.0.claim_epoch,
            )
            .unwrap();
        let (report, observed) = std::sync::mpsc::channel();
        let owner = fixture.courier.clone();
        let thread = std::thread::spawn(move || {
            let mut settlement = Some(ClaimSettlement {
                claim,
                outcome: ClaimOutcome::ReturnPending,
            });
            owner.run_with(
                || Ok(()),
                |host| {
                    let now = super::super::now();
                    if let Some(settlement) = settlement.take() {
                        owner.queue_claim_retries([settlement], false, now + 500);
                    }
                    let due = owner.deliver(host, true)?;
                    report.send((now, due)).unwrap();
                    Ok(due)
                },
            );
        });
        let _courier = Courier {
            handle: fixture.courier.clone(),
            thread: Some(thread),
        };
        let (_, retry_at) = observed.recv_timeout(Duration::from_secs(5)).unwrap();
        let (retried_at, next) = observed.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(retried_at >= retry_at.unwrap());
        assert_eq!(next, None);
        assert_eq!(fixture.states(), [(State::Pending, None)]);
        assert_eq!(fixture.courier.0.state.lock().unwrap().generation, 0);
    }

    #[test]
    fn fallback_answers_are_collected_while_another_recipient_holds_a_prompt() {
        let fixture = Delivering::new(&["Late steer"]);
        fixture.hold_fallback_steer();
        let mut other = Delivering::new(&["Unrelated prompt"]);
        let record = other
            .host
            .lock()
            .unwrap()
            .chats
            .remove(&other.session)
            .unwrap();
        fixture
            .host
            .lock()
            .unwrap()
            .chats
            .insert(other.session, record);
        fixture
            .registry
            .lock()
            .unwrap()
            .post_message(&other.messages[0])
            .unwrap();
        other.actor.begin_request();

        let (completed_while_held, steer_state) = std::thread::scope(|scope| {
            let (finished, result) = std::sync::mpsc::channel();
            let courier = &fixture.courier;
            let host = &fixture.host;
            scope.spawn(move || {
                let _ = finished.send(courier.deliver(host, true));
            });
            other.actor.wait_for_queued_prompt();
            fixture.actor.set_state("refuse-steer");
            fixture.actor.handle.check_update_readiness().unwrap();
            let completed_while_held = result.recv_timeout(ANSWER_RECHECK * 3);
            let steer_state = fixture.states();
            other.actor.release_request();
            (completed_while_held, steer_state)
        });

        completed_while_held
            .expect("the unrelated prompt held up the fallback refusal")
            .unwrap();
        assert_eq!(steer_state, fixture.all(State::Pending));
    }

    #[test]
    fn fallback_answers_wake_a_quiescent_courier_at_the_retry_deadline() {
        let fixture = Delivering::new(&["Late steer"]);
        fixture.hold_fallback_steer();
        let (report, observed) = std::sync::mpsc::channel();
        let owner = fixture.courier.clone();
        let mut actor = Some(fixture.actor.handle.clone());
        let thread = std::thread::spawn(move || {
            owner.run_with(
                || Ok(()),
                |host| {
                    let began = super::super::now();
                    let generation = owner.0.state.lock().unwrap().generation;
                    let due = owner.deliver(host, true)?;
                    if let Some(actor) = actor.take() {
                        // The reply arrives after the first scan, without a wake edge.
                        actor.command(chat::Command::SetModel {
                            model: "answer-steer".into(),
                            reasoning: None,
                        })?;
                        actor.check_update_readiness()?;
                    }
                    report.send((began, generation, due)).unwrap();
                    Ok(due)
                },
            );
        });
        let _courier = Courier {
            handle: fixture.courier.clone(),
            thread: Some(thread),
        };
        let (began, generation, due) = observed.recv_timeout(Duration::from_secs(5)).unwrap();
        let due = due.expect("the outstanding answer needs a timer");
        assert!(due >= began + ANSWER_RECHECK.as_millis() as u64);
        let (retried_at, retry_generation, next) =
            observed.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(retried_at >= due);
        assert_eq!(retry_generation, generation, "no edge woke the courier");
        assert_eq!(fixture.states(), fixture.all(State::Delivered));
        assert_eq!(next, None, "no fallback timer remains after settlement");
    }

    #[test]
    fn the_courier_collects_a_late_refusal_when_the_answer_thread_cannot_start() {
        let mut fixture = Delivering::new(&["Late"]);
        fixture.hold_fallback_steer();
        fixture.actor.set_state("refuse-steer");
        fixture.actor.handle.check_update_readiness().unwrap();
        fixture.courier.deliver(&fixture.host, true).unwrap();
        assert_eq!(fixture.states(), fixture.all(State::Pending));
        fixture.actor.settle();
        fixture.pass();
        fixture.assert_batch();
        fixture.actor.close();
    }

    #[test]
    fn a_steer_refused_after_its_recipient_read_it_is_not_given_again() {
        // Read in one call, or as `cagents inbox` reads: a peek, then a
        // receipt for what it has yet to read.
        for receipted in [false, true] {
            let mut fixture = Delivering::new(&["First", "Second"]);
            fixture.actor.set_state("busy");
            fixture.actor.set_state("steer-late");
            fixture.pass();
            assert_eq!(fixture.states(), fixture.all(State::Delivered));
            // While the provider holds its answer, the recipient reads them
            // in its inbox's history.
            let lineage = fixture.messages[0].to.lineage;
            let query = Inbox {
                all: true,
                replies_to: None,
            };
            let mut registry = fixture.registry.lock().unwrap();
            if receipted {
                let peeked = registry.peek_messages(lineage, &query).unwrap();
                assert!(
                    peeked
                        .iter()
                        .all(|message| message.state == State::Delivered)
                );
                let ids = peeked.iter().map(|message| message.id).collect();
                registry
                    .acknowledge_messages(
                        lineage,
                        Some(fixture.session),
                        &Receipt { ids },
                        super::super::now(),
                    )
                    .unwrap();
            } else {
                let read = registry
                    .read_messages(lineage, Some(fixture.session), &query, super::super::now())
                    .unwrap();
                assert_eq!(read.len(), 2);
                assert!(read.iter().all(|message| message.state == State::Read));
            }
            drop(registry);
            // Read where they were given.
            let read_where_given = vec![(State::Read, Some(fixture.session)); 2];
            assert_eq!(fixture.states(), read_where_given, "receipted {receipted}");
            // Refused at last, they are not given again: the recipient has
            // them.
            fixture.actor.set_state("refuse-steer");
            await_answers(&fixture);
            assert_eq!(fixture.states(), read_where_given, "receipted {receipted}");
            fixture.actor.settle();
            fixture.pass();
            assert_eq!(fixture.actor.prompt_count(), 0, "never given again");
            fixture.actor.close();
        }
    }

    #[test]
    fn a_steer_taken_after_the_courier_stopped_waiting_stays_delivered_once() {
        let mut fixture = Delivering::new(&["First"]);
        fixture.actor.set_state("busy");
        fixture.actor.set_state("steer-late");
        fixture.pass();
        fixture.actor.set_state("answer-steer");
        await_answers(&fixture);
        assert_eq!(fixture.actor.steered_texts().len(), 1);
        assert_eq!(fixture.states(), fixture.all(State::Delivered));
        fixture.actor.settle();
        fixture.pass();
        assert_eq!(fixture.states(), fixture.all(State::Delivered));
        assert_eq!(fixture.actor.prompt_count(), 0, "never given again");
        fixture.actor.close();
    }

    impl Delivering {
        fn hold_fallback_steer(&self) {
            self.host.lock().unwrap().execution_registry = Some(self.registry.clone());
            self.courier.0.state.lock().unwrap().fail_answer_spawn = true;
            self.actor.set_state("busy");
            self.actor.set_state("steer-late");
            self.pass();
            self.actor.wait_for_held_steer();
            assert_eq!(self.states(), self.all(State::Delivered));
        }

        /// Restarts the conversation with a fresh provider, idle.
        fn restart(&mut self) {
            self.actor = crate::chat::runtime::courier_tests::RequestRaceFixture::new();
            self.host
                .lock()
                .unwrap()
                .chats
                .get_mut(&self.session)
                .unwrap()
                .handle = self.actor.handle.clone();
        }
    }

    #[test]
    fn a_steer_the_provider_closes_without_starting_reaches_it_once_after_a_restart() {
        // Like Claude Code, the provider holds the steer for its turn's next
        // step and exits before that step comes.
        let mut fixture = Delivering::with(
            &["First", "Second"],
            crate::chat::runtime::courier_tests::RequestRaceFixture::closing_at_steer(false),
        );
        fixture.actor.set_state("busy");
        fixture.actor.set_state("steer-deferred");
        fixture.pass();
        await_answers(&fixture);
        assert!(fixture.actor.steered_texts().is_empty());
        assert_eq!(fixture.states(), fixture.all(State::Pending));
        fixture.restart();
        fixture.pass();
        fixture.assert_batch();
        assert_eq!(fixture.states(), fixture.all(State::Delivered));
        fixture.pass();
        assert_eq!(fixture.actor.prompt_count(), 1, "once");
        fixture.actor.close();
    }

    #[test]
    fn a_steer_the_provider_starts_as_it_closes_is_not_given_again() {
        let mut fixture = Delivering::with(
            &["First"],
            crate::chat::runtime::courier_tests::RequestRaceFixture::closing_at_steer(true),
        );
        fixture.actor.set_state("busy");
        fixture.actor.set_state("steer-deferred");
        fixture.pass();
        await_answers(&fixture);
        assert_eq!(fixture.actor.steered_texts().len(), 1);
        assert_eq!(fixture.states(), fixture.all(State::Delivered));
        fixture.restart();
        fixture.pass();
        assert_eq!(fixture.actor.prompt_count(), 0, "never given again");
        fixture.actor.close();
    }

    #[test]
    fn a_conversation_closed_before_answering_a_steer_leaves_nothing_waiting() {
        let mut fixture = Delivering::new(&["First"]);
        fixture.actor.set_state("busy");
        fixture.actor.set_state("steer-late");
        fixture.pass();
        // The pass queues the steer without waiting for the actor to take it.
        fixture.actor.wait_for_held_steer();
        assert_eq!(
            fixture
                .courier
                .0
                .answering
                .load(std::sync::atomic::Ordering::Acquire),
            1
        );
        // Its provider goes with the steer unanswered: it may have taken
        // it, so the message stays delivered, and nothing waits on.
        fixture.actor.close();
        await_answers(&fixture);
        assert_eq!(fixture.states(), fixture.all(State::Delivered));
        fixture.restart();
        fixture.pass();
        assert_eq!(fixture.actor.prompt_count(), 0, "never given again");
        fixture.actor.close();
    }

    #[test]
    fn a_receipt_says_a_message_read_while_its_run_went_unconfirmed_arrived() {
        let fixture = Delivering::new(&["First"]);
        let message = fixture.messages[0].clone();
        let mut delivery = Delivery {
            sent: Sent {
                message: message.clone(),
                reach: Reach::Conversation,
            },
            recipient: None,
            taken: None,
        };
        // Given to a run, and unread, the receipt is left as it was.
        let run_session = TerminalId::new();
        assert!(
            fixture
                .registry
                .lock()
                .unwrap()
                .deliver_message(message.id, run_session, super::super::now())
                .unwrap()
        );
        note_read_meanwhile(&mut delivery, &fixture.registry.lock().unwrap());
        assert_eq!(delivery.sent.message, message);
        // Read in the inbox's history meanwhile, it arrived where it was
        // given.
        fixture
            .registry
            .lock()
            .unwrap()
            .read_messages(
                message.to.lineage,
                Some(fixture.session),
                &Inbox {
                    all: true,
                    replies_to: None,
                },
                super::super::now(),
            )
            .unwrap();
        note_read_meanwhile(&mut delivery, &fixture.registry.lock().unwrap());
        assert_eq!(delivery.sent.message.state, State::Read);
        assert_eq!(delivery.sent.message.to.session, Some(run_session));
        let mut fixture = fixture;
        fixture.actor.close();
    }

    #[test]
    fn a_running_turn_takes_no_message_ahead_of_what_the_person_wrote() {
        let mut fixture = Delivering::new(&["First"]);
        fixture.actor.set_state("busy");
        fixture.actor.set_state("steerable");
        fixture.actor.set_persons_queue(true);
        fixture.pass();
        fixture.actor.set_persons_queue(false);
        // A window holding follow-ups for the next turn holds a steer back
        // with no deadline: the next turn is the person's to start.
        fixture.hold_followups(true);
        assert_eq!(fixture.pass(), None);
        assert!(fixture.actor.steered_texts().is_empty());
        assert_eq!(fixture.states(), fixture.all(State::Pending));
        fixture.hold_followups(false);
        fixture.pass();
        await_answers(&fixture);
        assert_eq!(fixture.actor.steered_texts().len(), 1);
        assert_eq!(fixture.states(), fixture.all(State::Delivered));
        fixture.actor.close();
    }

    #[test]
    fn a_sender_learns_how_its_message_reached_the_conversation() {
        let mut fixture = Delivering::new(&["Into the turn"]);
        fixture.actor.set_state("busy");
        let message = &fixture.messages[0];
        assert_eq!(
            fixture.courier.hand_now(&fixture.host, message).unwrap(),
            None,
            "a turn that cannot be steered keeps it waiting"
        );
        fixture.actor.set_state("steerable");
        assert_eq!(
            fixture.courier.hand_now(&fixture.host, message).unwrap(),
            Some((fixture.session, Taken::Steered))
        );
        assert_eq!(fixture.states(), fixture.all(State::Delivered));
        fixture.actor.close();

        // The receipt names the session of the lineage that took it, even
        // when the sender was shown another one, and says how it took it.
        use crate::agent_execution::directory::{Entry, Relation, Surface};
        let member = |id: TerminalId, state| Member {
            session: Entry {
                id,
                surface: Surface::Chat,
                provider: Some(crate::agent::Provider::Claude),
                title: None,
                channel: None,
                view_scope: None,
                channel_repository: None,
                lineage_channel: None,
                state,
                directory: None,
                worktree: None,
                project: None,
                project_name: None,
                delegation: None,
                relation: Relation::Peer,
                lineage: Lineage(fixture.session),
            },
            exited: false,
            failure: None,
            active_at: None,
            limit: None,
            account: None,
            cache: None,
            context: None,
            request: None,
        };
        let listed = member(TerminalId::new(), crate::agent::ActivityState::Idle);
        // Listed as idle, though it was steered: the receipt keeps the
        // listing's state, and says how it was taken apart from it.
        let taker = member(fixture.session, crate::agent::ActivityState::Idle);
        let receipt = |members: &[Member], taken| {
            let mut delivery = Delivery {
                sent: Sent {
                    message: message.clone(),
                    reach: Reach::Conversation,
                },
                recipient: Some(listed.clone()),
                taken: None,
            };
            handed_now(&mut delivery, members, fixture.session, taken);
            assert_eq!(delivery.sent.message.state, State::Delivered);
            assert_eq!(delivery.sent.message.to.session, Some(fixture.session));
            delivery
        };
        let steered = receipt(&[listed.clone(), taker.clone()], Taken::Steered);
        let recipient = steered.recipient.as_ref().unwrap();
        assert_eq!(recipient.session.id, fixture.session);
        assert_eq!(recipient.session.state, crate::agent::ActivityState::Idle);
        assert_eq!(said(&steered), Arrival::Steered);
        // No listed session stands in for one the listing does not show: the
        // message names it.
        let unlisted = receipt(std::slice::from_ref(&listed), Taken::NextStep);
        assert!(unlisted.recipient.is_none());
        assert_eq!(said(&unlisted), Arrival::NextStep);
        assert_eq!(
            crate::control::transcript_output::receipt_recipient_label(&unlisted.sent, None),
            unlisted.sent.message.to.label()
        );
    }

    /// What `cagents send` tells the sender of `message` when `hand_now`
    /// answers `handed`.
    fn told(message: &Message, handed: Option<(TerminalId, Taken)>) -> &'static str {
        let mut delivery = Delivery {
            sent: Sent {
                message: message.clone(),
                reach: Reach::Conversation,
            },
            recipient: None,
            taken: None,
        };
        if let Some((session, taken)) = handed {
            handed_now(&mut delivery, &[], session, taken);
        }
        arrival_phrase(said(&delivery))
    }

    const HANDED: &str = "handed to that conversation, which has yet to confirm it; it is given only once, so there is no need to send it again";

    /// What a sent line says of how `delivery` arrived.
    fn said(delivery: &Delivery) -> Arrival {
        Arrival::of(
            &delivery.sent,
            None,
            delivery
                .recipient
                .as_ref()
                .map(|member| member.session.state),
            delivery.taken,
        )
    }

    #[test]
    fn a_sender_waits_briefly_for_a_steer_its_provider_takes_at_the_turns_next_step() {
        let mut fixture = Delivering::new(&["At the next step"]);
        fixture.actor.set_state("busy");
        // The provider holds the steer for its turn's next step, as Claude
        // Code does: the sender is told it was handed over, and not held
        // until then.
        fixture.actor.set_state("steer-late");
        let message = fixture.messages[0].clone();
        let started = Instant::now();
        let handed = fixture.courier.hand_now(&fixture.host, &message).unwrap();
        assert!(
            started.elapsed() < SENDING_WAIT + Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(handed, Some((fixture.session, Taken::NextStep)));
        assert_eq!(fixture.states(), fixture.all(State::Delivered));
        assert_eq!(
            told(&message, handed),
            "handed to that conversation; it arrives at the next step of the turn it is working on"
        );
        // It takes it at last, once.
        fixture.actor.set_state("answer-steer");
        await_answers(&fixture);
        assert_eq!(fixture.actor.steered_texts().len(), 1);
        assert_eq!(fixture.states(), fixture.all(State::Delivered));
        fixture.actor.close();
    }

    #[test]
    fn a_sender_whose_message_a_courier_pass_took_first_is_told_it_was_handed_over() {
        let mut fixture = Delivering::new(&["Raced"]);
        let message = fixture.messages[0].clone();
        fixture
            .registry
            .lock()
            .unwrap()
            .deliver_message(message.id, fixture.session, super::super::now())
            .unwrap();
        let handed = fixture.courier.hand_now(&fixture.host, &message).unwrap();
        assert_eq!(handed, Some((fixture.session, Taken::Unconfirmed)));
        assert_eq!(told(&message, handed), HANDED);
        assert_eq!(fixture.actor.prompt_count(), 0);
        fixture.actor.close();

        // Nor is it told the conversation took it when its own hand-over
        // gave only another message waiting with it, which the pass left.
        let mut fixture = Delivering::new(&["Raced", "Left"]);
        let message = fixture.messages[0].clone();
        fixture
            .registry
            .lock()
            .unwrap()
            .deliver_message(message.id, fixture.session, super::super::now())
            .unwrap();
        let handed = fixture.courier.hand_now(&fixture.host, &message).unwrap();
        assert_eq!(handed, Some((fixture.session, Taken::Unconfirmed)));
        assert_eq!(told(&message, handed), HANDED);
        assert_eq!(fixture.actor.prompt_count(), 1);
        assert_eq!(fixture.states(), fixture.all(State::Delivered));
        fixture.actor.close();
    }

    #[test]
    fn a_sender_is_told_of_no_arrival_the_courier_would_not_give() {
        let mut fixture = Delivering::new(&["Not now"]);
        let message = fixture.messages[0].clone();
        // A conversation at its usage limit is not handed it.
        fixture.courier.0.limits.lock().unwrap().insert(
            fixture.session,
            Told {
                limit: Some(UsageLimit {
                    summary: "Claude weekly limit reached".into(),
                    reset: None,
                    resets_at: None,
                }),
                clients: BTreeSet::new(),
            },
        );
        let handed = fixture.courier.hand_now(&fixture.host, &message).unwrap();
        assert_eq!(handed, None);
        assert_eq!(
            told(&message, handed),
            "it arrives as soon as that conversation is idle"
        );
        assert_eq!(fixture.actor.prompt_count(), 0);
        assert_eq!(fixture.states(), fixture.all(State::Pending));
        fixture.courier.0.limits.lock().unwrap().clear();
        // Nor is a turn steered while a window holds the person's follow-ups.
        fixture.actor.set_state("busy");
        fixture.actor.set_state("steerable");
        fixture.hold_followups(true);
        assert_eq!(
            fixture.courier.hand_now(&fixture.host, &message).unwrap(),
            None
        );
        assert!(fixture.actor.steered_texts().is_empty());
        assert_eq!(fixture.states(), fixture.all(State::Pending));
        fixture.actor.close();

        // A provider that may have queued it without acknowledging it keeps
        // it delivered, never to be given twice, and the sender is told it
        // was handed over, not that it arrived.
        let mut fixture = Delivering::with(
            &["Maybe"],
            crate::chat::runtime::courier_tests::RequestRaceFixture::with_input_failure(true),
        );
        let message = fixture.messages[0].clone();
        let handed = fixture.courier.hand_now(&fixture.host, &message).unwrap();
        assert_eq!(handed, Some((fixture.session, Taken::Unconfirmed)));
        assert_eq!(told(&message, handed), HANDED);
        assert_eq!(fixture.actor.prompt_count(), 1);
        assert_eq!(fixture.states(), fixture.all(State::Delivered));
        fixture.actor.close();
    }

    #[test]
    fn the_persons_queued_message_goes_before_waiting_messages() {
        let mut fixture = Delivering::new(&["First", "Second"]);
        fixture.actor.set_persons_queue(true);
        fixture.pass();
        assert_eq!(
            fixture.actor.prompt_count(),
            0,
            "no courier turn ahead of the person"
        );
        assert_eq!(fixture.states(), fixture.all(State::Pending));

        // Seen without it, then refused by the actor once it is queued: the
        // claim is released, and the messages wait for the next turn's end.
        fixture.actor.set_persons_queue(false);
        assert!(fixture.actor.handle.takes_courier());
        fixture.actor.set_persons_queue(true);
        assert!(
            matches!(
                fixture
                    .courier
                    .hand_over(
                        &fixture.messages,
                        fixture.messages[0].id,
                        fixture.session,
                        &fixture.actor.handle,
                        chat::runtime::CourierEntry::Prompt,
                        Waits::PASS,
                        false,
                    )
                    .unwrap()
                    .0,
                HandOver::Waits
            ),
            "the turn for the person's queue ends in a wake; no retry is needed"
        );
        assert_eq!(fixture.actor.prompt_count(), 0);
        assert_eq!(fixture.states(), fixture.all(State::Pending));

        fixture.actor.set_persons_queue(false);
        fixture.pass();
        fixture.assert_batch();
        assert_eq!(fixture.states(), fixture.all(State::Delivered));
        fixture.actor.close();
    }

    #[test]
    fn a_window_holding_the_persons_followups_sends_them_first() {
        let mut fixture = Delivering::new(&["First", "Second"]);
        fixture.hold_followups(true);
        let before = super::super::now();
        let until = fixture
            .pass()
            .expect("the courier looks again when it stops waiting");
        let wait = PERSON_FIRST.as_millis() as u64;
        assert!((before + wait..=super::super::now() + wait).contains(&until));
        assert_eq!(fixture.actor.prompt_count(), 0);
        assert_eq!(fixture.states(), fixture.all(State::Pending));

        // The window sends them: the provider is at work on them, and the
        // messages wait for its turn to end.
        fixture.hold_followups(false);
        fixture.actor.set_persons_queue(true);
        fixture.pass();
        assert_eq!(fixture.actor.prompt_count(), 0);
        assert!(
            fixture.courier.0.yielding.lock().unwrap().is_empty(),
            "the next turn waits for its own follow-ups as long again"
        );
        fixture.actor.set_persons_queue(false);
        fixture.pass();
        fixture.assert_batch();
        assert_eq!(fixture.states(), fixture.all(State::Delivered));
        fixture.actor.close();
    }

    #[test]
    fn a_window_that_never_sends_its_followups_holds_messages_back_only_so_long() {
        let mut fixture = Delivering::new(&["First", "Second"]);
        fixture.hold_followups(true);
        let until = fixture.pass().expect("the courier looks again");
        assert_eq!(fixture.actor.prompt_count(), 0);
        // Passes while it waits, with or without messages to deliver, keep
        // when the wait began.
        fixture.courier.forget_yields(&fixture.host);
        assert_eq!(fixture.pass(), Some(until));
        // As if the window had held them, unsent, for the whole wait.
        *fixture
            .courier
            .0
            .yielding
            .lock()
            .unwrap()
            .get_mut(&fixture.session)
            .unwrap() -= PERSON_FIRST.as_millis() as u64;
        fixture.pass();
        fixture.assert_batch();
        assert_eq!(fixture.states(), fixture.all(State::Delivered));
        fixture.actor.close();
    }

    #[test]
    fn yielding_to_the_persons_followups_is_bounded_from_when_it_began() {
        let fixture = Delivering::new(&[]);
        let wait = PERSON_FIRST.as_millis() as u64;
        let start = 1_000_000;
        let yields = |session, now| fixture.courier.yields(session, now);
        assert_eq!(yields(fixture.session, start), Some(start + wait));
        assert_eq!(
            yields(fixture.session, start + wait - 1),
            Some(start + wait)
        );
        assert_eq!(yields(fixture.session, start + wait), None);
        let other = TerminalId::new();
        assert_eq!(yields(other, start + wait), Some(start + 2 * wait));
    }

    /// A session here that answers a linked computer's session reaches it
    /// as soon as that computer takes its mail, so it may wait for an
    /// answer; while it does not, it reaches no one.
    #[test]
    fn mail_for_a_linked_computers_session_reaches_it_while_that_computer_relays() {
        use crate::{
            device_trust::{LinkKey, Relay, Request, peer_lineage, relay_proof},
            host::device_trust,
        };

        let name = "host::agent_execution::mailbox::tests::mail_for_a_linked_computers_session_reaches_it_while_that_computer_relays";
        if super::super::tests::isolated(name).is_some() {
            return;
        }
        let (host, _, path) = super::super::tests::fixture();
        let trust = path.with_file_name("device-trust.json");
        let (peer, key) = (uuid::Uuid::new_v4(), LinkKey::generate().unwrap());
        device_trust::process_at(
            &trust,
            Request::RegisterPeer {
                peer,
                label: "laptop".into(),
                key: key.clone(),
            },
        )
        .unwrap();
        let (laptop, here) = (Lineage(TerminalId::new()), Lineage(TerminalId::new()));
        let linked = peer_lineage(peer, laptop);
        let store = registry(&host).unwrap();
        store
            .lock()
            .unwrap()
            .note_peer_lineage(peer, laptop, linked)
            .unwrap();
        let party = |lineage| Party {
            lineage: Some(lineage),
            session: None,
            title: None,
            device: None,
        };
        let answer = |body: &str| {
            let asked = Message {
                id: MessageId::new(),
                from: party(linked),
                to: party(here),
                reply_to: None,
                body: "Which test fails?".into(),
                wait_until_ms: None,
                state: State::Pending,
                created_ms: super::super::now(),
            };
            store.lock().unwrap().post_message(&asked).unwrap();
            let sender = Sender {
                origin: Origin::Child { parent: here },
                session: None,
                title: None,
                device: None,
                relayed: None,
            };
            let outgoing = Outgoing {
                to: To::Sender(asked.id.to_string()),
                body: body.into(),
                wait_ms: Some(60_000),
            };
            leave_as(&host, &Authority::default(), sender, outgoing)
                .unwrap()
                .0
                .sent
        };

        let unrelayed = answer("parse() fails");
        assert_eq!(unrelayed.reach, Reach::Offline);
        assert_eq!(unrelayed.message.wait_until_ms, None);

        let client = 71;
        let _delivery = host.lock().unwrap().register_client(client);
        let nonce = device_trust::challenge(&host, client).unwrap();
        relay::serve_at(
            &trust,
            &host,
            client,
            Relay::Authenticate {
                peer,
                proof: relay_proof(&key, &nonce, peer),
            },
        )
        .unwrap();
        let relayed = answer("parse() fails on tabs");
        assert_eq!(relayed.reach, Reach::Inbox);
        assert!(relayed.message.wait_until_ms.is_some());
    }
}
