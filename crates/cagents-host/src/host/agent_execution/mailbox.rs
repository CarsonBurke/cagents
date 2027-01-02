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
//! still hears from other sessions while it works. That holds for a turn that
//! answers a run too: the run stays the turn's, and its reply is still what
//! the agent says in it. A busy one whose agent takes no such steer receives
//! it after its turn, which for an agent cagents hosts is as its next run.
//! Either way the courier never answers a question meant for the user, and it
//! acts as an execution client, not as a person, so delivering never takes
//! over a delegated agent. Sending hands the message over at once where it
//! can, so the sender learns how it arrived.
//!
//! An agent that waits on its inbox, as `cagents agent wait` does, reads a
//! message there: its provider would hold a steered one until that wait
//! ended.
//!
//! What the person wrote during a turn goes before any message: the courier
//! neither starts nor steers a turn while the provider holds a message they
//! queued, and waits a while for a window holding follow-ups for a provider
//! with no queue to send them. Every message waiting for a conversation then
//! arrives in one prompt, so several cost the conversation one turn, or one
//! steer, rather than one each.
//!
//! A conversation a usage limit stops is idle yet takes nothing, so the
//! courier also judges which ones a limit stops. It holds their messages, but
//! for those of an agent that can go on under another account, and tells every
//! surface showing such a conversation that it is limited and until when, so
//! the daemon gives one account of a limit everywhere.

mod account_watch;
mod compact;
pub(in crate::host) mod devices;
pub(super) use compact::{compact, status as compaction_status};
pub(in crate::host) use devices::{
    elsewhere, links_changed, reached as device_reached, relay_statuses,
};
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
            Delivery, FramedPrompt, HELD_AT_LIMIT, Handed, Handoff, Inbox, Message, Outgoing,
            Party, Reach, Receipt, Recognizer, Seal, Sent, State, Taken, TaskFrame, To,
        },
    },
    chat::{self, runtime::Rejection},
    host::{
        chat::Availability,
        model::{
            ClaimOutcome, ConversationClaim, DeliveredFrames, DispatchTarget, LiveRetainedClaim,
            MessageHandoff, OrphanedConversationClaim, PendingRetainedSend, RetainedSendVerdict,
        },
        parting, torture_fault,
        unfinished::Who,
    },
    instance::UpdateFenceRelease,
    model::{MIN_ID_PREFIX, MessageId, RunId, TerminalId, id_prefix},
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
/// When the courier first looks again at a chat whose helper died and left
/// something running. That is mostly a provider on its way out, so it looks
/// soon, and then less and less often, up to [`RETRY`].
const LOST_HELPER_RETRY: Duration = Duration::from_millis(500);
/// When the courier first asks a helper again about a prompt that an earlier
/// daemon gave it and that it is still deciding about. That mostly takes a
/// moment, so it asks soon, and then less and less often, up to [`RETRY`].
const UNDECIDED_SEND_RETRY: Duration = Duration::from_millis(250);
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
/// How long after a session looked in its inbox its running turn is given no
/// message, so that one that waits there finds it. `cagents agent wait` and
/// `cagents inbox --wait` look several times a second.
const READS_ITS_INBOX: Duration = Duration::from_secs(2);
/// How often the courier forgets messages past their retention.
const PRUNE_EVERY: Duration = Duration::from_secs(60 * 60);

/// Resolve exact predecessors for a resumed conversation. A sibling or a
/// separately opened transcript does not inherit delivery evidence.
pub(in crate::host) fn recognizer(
    host: &SharedHost,
    session: TerminalId,
) -> Option<Arc<Recognizer>> {
    let seal = host.services().mailbox_seal()?;
    let frames = host.services().delivered_frames();
    let registry = host.services().execution_registry();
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
/// `late` is what [`given_late`] says of the message. When `once_name` is
/// supplied for a `takes_once` retained helper, the helper deduplicates the
/// delivery under that name.
pub(super) fn deliver_run_once(
    host: &SharedHost,
    session: TerminalId,
    run: RunId,
    handle: &chat::runtime::Handle,
    text: String,
    late: &str,
    once_name: Option<String>,
) -> Result<(), Rejection> {
    let seal = host.services().mailbox_seal();
    let frames = host.services().delivered_frames();
    if let (Some(seal), Some(frames)) = (seal, frames)
        && handle.accepts_mailbox_evidence()
    {
        let prompt = seal.unseal_run(&text).ok_or_else(|| {
            Rejection::Refused("The queued mailbox prompt could not be verified".into())
        })?;
        let prompt = prompt.given_late(late);
        return deliver_recorded(
            Some(host),
            &frames,
            &seal,
            session,
            handle,
            run,
            prompt,
            once_name,
        );
    }
    super::submit_work(Some(host), session, handle, || {
        handle.command_for_run_once(
            run,
            chat::Command::Prompt {
                text,
                attachments: Vec::new(),
                mode: chat::PromptMode::Send,
            },
            once_name,
        )
    })
}

#[allow(clippy::too_many_arguments)]
fn deliver_recorded(
    host: Option<&SharedHost>,
    frames: &DeliveredFrames,
    seal: &Seal,
    session: TerminalId,
    handle: &chat::runtime::Handle,
    run: RunId,
    prompt: FramedPrompt,
    once_name: Option<String>,
) -> Result<(), Rejection> {
    let evidence = prompt.evidence(seal, session);
    let digest = evidence.digest;
    let inserted = frames
        .record(session, &evidence)
        .map_err(|error| Rejection::Refused(format!("Cannot record mailbox delivery: {error}")))?;
    let result = super::submit_work(host, session, handle, || {
        handle.deliver_mailbox_once(run, prompt.text, evidence, once_name)
    });
    // An ambiguous submission or ALREADY_TAKEN duplicate can already be in
    // provider history; keep its frame evidence.
    if matches!(
        &result,
        Err(Rejection::Refused(reason)) if reason != chat::runtime::ALREADY_TAKEN
    ) && inserted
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
    names: Vec<String>,
    wait: Duration,
) -> Result<(chat::runtime::CourierAnswer, Option<[u8; 32]>), Rejection> {
    let evidence = prompt.evidence(seal, session);
    let digest = evidence.digest;
    let inserted = frames
        .record(session, &evidence)
        .map_err(|error| Rejection::Refused(format!("Cannot record mailbox delivery: {error}")))?;
    let result = handle.begin_courier_prompt(prompt.text, entry, Some(evidence), names, wait);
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

/// Notes that an external prompt (`cagents send` from the CLI or another
/// agent) is about to run in `session` if `session` belongs to an automation's
/// kept chat. Acquires `agent_gate` before `registry` / `host`, matching the
/// daemon's lock order; the caller holds neither lock.
fn note_kept_chat_use(
    host: &SharedHost,
    registry: &SharedRegistry,
    session: TerminalId,
    did: crate::host::model::Did,
) -> Result<(), String> {
    let agent = || {
        registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .agent_for_session(session)
    };
    let Some(bound) = agent()?.filter(|bound| matches!(bound.origin, Origin::Automation { .. }))
    else {
        return Ok(());
    };
    let gate = super::agent_gate(host, bound.id);
    let _dispatch = gate.lock().unwrap_or_else(|p| p.into_inner());
    // Read under the gate: an adoption may have moved the agent since.
    match agent()? {
        Some(agent) if agent.id == bound.id => super::note_use(host, registry, &agent, did, None),
        _ => Ok(()),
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
    let (delivery, _, exact_target) = leave(host, authority, outgoing, None, false)?;
    if let (Some(target), Some(courier)) = (exact_target, courier_handle(host))
        && delivery.sent.message.state == State::Pending
    {
        courier.prefer_target(delivery.sent.message.id, target);
    }
    wake(host);
    Ok(delivery)
}

/// Runs `work` holding the shared side of the upgrade checkpoint's barrier,
/// which must see every prompt its readiness check admitted. `None`, without
/// running it, once the daemon no longer takes work. Told to end, it is about
/// not to, and what it began now would be cut off again.
pub(in crate::host) fn with_control<T>(host: &SharedHost, work: impl FnOnce() -> T) -> Option<T> {
    with_open_control(host, || {
        (!crate::daemon::termination_requested() && !defers_for_update(host)).then(work)
    })
    .flatten()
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
    let courier = host.services().mailbox();
    // A daemon can serve requests after recovery without a background courier.
    // Synchronous admission still has to honor the launch fence and drain.
    courier.as_ref().map_or_else(
        || {
            if parting::holds_launch_fence() {
                crate::instance::update_drains()
            } else {
                crate::instance::update_holds_new_work()
            }
        },
        Handle::defers_for_update,
    )
}

/// Whether an update has gone past holding new work to saving windows and
/// installing, when the daemon accepts no new work at all. Until then, work
/// it holds is accepted and waits for the update.
pub(in crate::host) fn refuses_for_update(host: &SharedHost) -> bool {
    if parting::holds_launch_fence() {
        return false;
    }
    let courier = host.services().mailbox();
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
    hand_left(host, leave(host, authority, outgoing, None, false)?)
}

/// [`hand`] for a sender that names the message itself, so that asking again
/// after a lost answer leaves nothing twice and says what became of it.
pub(in crate::host) fn hand_once(
    host: &SharedHost,
    authority: &Authority,
    id: MessageId,
    outgoing: Outgoing,
) -> Result<Handed, AcceptanceError> {
    hand_left(host, leave(host, authority, outgoing, Some(id), false)?)
}

/// [`hand_once`], refused with [`AcceptanceError::WakesCold`] where the
/// message would wake its recipient at a cost worth asking its sender about.
pub(in crate::host) fn hand_asking(
    host: &SharedHost,
    authority: &Authority,
    id: MessageId,
    outgoing: Outgoing,
) -> Result<Handed, AcceptanceError> {
    hand_left(host, leave(host, authority, outgoing, Some(id), true)?)
}

fn hand_left(
    host: &SharedHost,
    (mut delivery, members, exact_target): (Delivery, Option<Vec<Member>>, Option<TerminalId>),
) -> Result<Handed, AcceptanceError> {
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
    let pending = delivery.sent.message.state == State::Pending;
    let handoff = (|| {
        // The RPC already holds control admission. Leave the posted message
        // pending just as the courier would, including when it could reopen
        // an agent whose provider exited.
        if pending && defers_for_update(host) {
            return Err(UPDATE_HOLDS.into());
        }
        let registry = registry(host)?;
        let seal = host
            .services()
            .mailbox_seal()
            .ok_or("The mailbox key is unavailable")?;
        let message = &delivery.sent.message;
        let route = if pending {
            to_agent(host, &registry, &seal, message, limited, false)?
        } else {
            // Sent before; what is left is to say what became of it.
            AgentDelivery::Managed(None)
        };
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
        Ok(AgentDelivery::Conversation(_) | AgentDelivery::Turn | AgentDelivery::Returned(_))
    );
    let only = match &handoff {
        Ok(AgentDelivery::Turn) => Some(chat::runtime::CourierEntry::Steer),
        _ => None,
    };
    let handoff = handoff.map(AgentDelivery::into_receipt);
    if matches!(handoff, Ok(Some(Handoff::Unknown { .. })))
        && let Ok(registry) = registry(host)
    {
        note_read_meanwhile(
            &mut delivery,
            &registry.lock().unwrap_or_else(|p| p.into_inner()),
        );
    }
    // A message for the turn its agent works on, or one no agent's run takes,
    // reaches a live conversation now when one takes it, so the sender is
    // told it arrived rather than that it waits.
    if delivery.sent.reach == Reach::Conversation
        && pending
        && !limited
        && plain
        && let Some(courier) = courier_handle(host)
    {
        match courier.hand_now(host, &delivery.sent.message, exact_target, only) {
            Ok(Some((session, taken))) => handed_now(&mut delivery, &members, session, taken),
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(%error, message = %delivery.sent.message.id, "cannot hand a message to its conversation");
            }
        }
    }
    if let (Some(target), Some(courier)) = (exact_target, courier_handle(host))
        && delivery.sent.message.state == State::Pending
    {
        courier.prefer_target(delivery.sent.message.id, target);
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
    /// The agent is at work on a turn that takes messages, now or as soon as
    /// it has taken an earlier one or has the person's answer. If the turn
    /// ends first, the message becomes the agent's next run.
    Turn,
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
            Self::Turn => None,
            Self::Conversation(receipt) | Self::Managed(receipt) => receipt,
            Self::Returned(receipt) | Self::Retry(receipt) => Some(receipt),
        }
    }
}

/// The person interrupted or closed `chat`: whatever cagents itself wrote to it
/// that no provider has is never said.
pub(super) fn interrupted(host: &SharedHost, chat: TerminalId) {
    let Some(registry) = host.services().execution_registry() else {
        return;
    };
    let recipient = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .session_lineage(chat);
    let withdrawn = recipient
        .and_then(|lineage| withdraw_own(host, &registry, lineage.unwrap_or(Lineage(chat))));
    // Each hand-over looks again.
    if let Err(error) = withdrawn {
        tracing::warn!(%error, session = %chat, "what cagents wrote to a stopped conversation is still to be withdrawn");
    }
}

/// Withdraws what cagents itself wrote to `recipient` that no provider has.
/// It counts as read, so nothing gives it again.
fn withdraw_own(
    host: &SharedHost,
    registry: &SharedRegistry,
    recipient: Lineage,
) -> Result<(), String> {
    let withdrawn = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .withdraw_cagents_messages(recipient, super::WITHDRAWN, super::now())?;
    if withdrawn.runs > 0 {
        super::announce(host, registry);
    }
    if withdrawn.messages > 0 {
        // Something may have waited behind them.
        wake(host);
    }
    Ok(())
}

/// Wakes the relay watcher for `device` so it immediately drains a durable
/// removal reply stored on a carried message row.
pub(super) fn wake_device_reply(host: &SharedHost, device: &str) {
    devices::wake_reply(host, device);
}

/// Settles a terminal hook's delivery claim once its wire reply has flushed
/// (or failed to flush) to the hook's socket. Falls back to the courier's
/// claim-retry queue if storage is busy.
pub(in crate::host) fn settle_hook_claim(
    host: &SharedHost,
    claim: ConversationClaim,
    outcome: ClaimOutcome,
) {
    let session = claim.session;
    let returned = matches!(outcome, ClaimOutcome::ReturnPending);
    let settlement = ClaimSettlement { claim, outcome };
    if let Some(courier) = courier_handle(host) {
        let written = courier.settle_claim(settlement);
        if written && returned {
            courier.wake();
        }
        return;
    }
    let Ok(registry) = registry(host) else {
        tracing::warn!(%session, "cannot settle a hook claim without an execution registry");
        return;
    };
    if let Err(error) = settlement.write(&mut registry.lock().unwrap_or_else(|p| p.into_inner())) {
        tracing::warn!(%error, %session, "cannot settle a hook claim without a running courier");
    }
}

/// Tells whoever can do something about it that the parked conversation of
/// `recipient` doesn't open for `message`, since it would come back with other
/// settings: the agent that started it, or else the session that sent the
/// message, or the person. The message is tried again and again, and they are
/// told once.
fn tell_it_stays_shut(
    registry: &SharedRegistry,
    message: &Message,
    recipient: Lineage,
) -> Result<(), AcceptanceError> {
    use sha2::{Digest as _, Sha256};
    let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    let agent = registry.lineage_agent(recipient)?;
    let owner = agent.as_ref().and_then(|agent| match agent.origin {
        Origin::Child { parent } => Some((parent, agent.id)),
        _ => None,
    });
    let sender = message
        .from
        .lineage
        .filter(|sender| *sender != recipient && message.from.device.is_none());
    let next = match (owner, sender) {
        (Some((_, agent)), _) => format!(
            "Close it with `cagents agent close {agent}` and give the work to another agent."
        ),
        (None, Some(_)) => {
            "The person can close the chat and open it again from Resume. Go on without its answer until then."
                .into()
        }
        (None, None) => "Close the chat and open it again from Resume.".into(),
    };
    let mut hash = Sha256::new();
    hash.update(b"cagents.message-stays-out.v1\0");
    hash.update(message.id.to_string());
    let mut id = [0; 16];
    id.copy_from_slice(&hash.finalize()[..16]);
    registry.keep_message_once(&Message {
        id: MessageId::from_uuid(uuid::Builder::from_custom_bytes(id).into_uuid()),
        from: Party::cagents(),
        to: Party {
            lineage: owner.map(|(parent, _)| parent).or(sender),
            ..Party::user()
        },
        reply_to: None,
        body: format!(
            "A message for session {} waits: Codex would open its chat with other settings than it had. {next}",
            message.to.short().unwrap_or_else(|| recipient.to_string()),
        ),
        wait_until_ms: None,
        state: State::Pending,
        created_ms: super::now(),
    })
}

/// Tells the sender (or the agent's owner / person when sent from a linked
/// device) once in plain words when no resting half of `recipient` can be
/// reopened for `message`. Returns whether the notice was newly recorded.
fn tell_cannot_reopen(
    registry: &SharedRegistry,
    message: &Message,
    recipient: Lineage,
    exact: Option<TerminalId>,
    any_has_pane: bool,
) -> Result<bool, AcceptanceError> {
    use sha2::{Digest as _, Sha256};
    if message.from.is_cagents() {
        return Ok(false);
    }
    let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    let sender = message
        .from
        .lineage
        .filter(|sender| *sender != recipient && message.from.device.is_none());
    let notify_lineage = if message.from.device.is_some() {
        registry
            .lineage_agent(recipient)?
            .and_then(|agent| match agent.origin {
                Origin::Child { parent } => Some(parent),
                _ => None,
            })
    } else {
        sender
    };
    let target = exact
        .map(crate::agent_execution::mailbox::short)
        .or_else(|| message.to.short())
        .unwrap_or_else(|| recipient.to_string());
    let resume_id = exact
        .map(|id| id.to_string())
        .unwrap_or_else(|| recipient.to_string());
    let why = if any_has_pane {
        "its paused conversation cannot be reopened automatically"
    } else {
        "its paused conversation has no open pane to reopen it from"
    };
    let mut hash = Sha256::new();
    hash.update(b"cagents.message-cannot-reopen.v1\0");
    hash.update(message.id.to_string());
    let mut id = [0; 16];
    id.copy_from_slice(&hash.finalize()[..16]);
    registry.keep_message_once_if_new(&Message {
        id: MessageId::from_uuid(uuid::Builder::from_custom_bytes(id).into_uuid()),
        from: Party::cagents(),
        to: Party {
            lineage: notify_lineage,
            ..Party::user()
        },
        reply_to: None,
        body: format!(
            "Your message {} for session {target} is waiting: {why}. It arrives once you open that conversation in the app or with `cagents resume {resume_id}`.",
            crate::agent_execution::mailbox::short(message.id),
        ),
        wait_until_ms: None,
        state: State::Pending,
        created_ms: super::now(),
    })
}

/// Whether `message`, about to be handed to `session` of `recipient`, is
/// cagents' own and stays unsaid, since the person stopped that conversation.
/// Any other message may set it to work again, and what cagents wrote does not
/// follow it there. Where nothing tells who was stopped, cagents says nothing.
fn stays_unsaid(
    host: &SharedHost,
    registry: &SharedRegistry,
    message: &Message,
    recipient: Lineage,
    session: TerminalId,
) -> Result<bool, String> {
    let halted = crate::host::unfinished::is_halted(
        host,
        &registry.lock().unwrap_or_else(|p| p.into_inner()),
        session,
    );
    let withdrawn = match halted {
        Ok(Some(false)) => return Ok(false),
        Ok(_) => withdraw_own(host, registry, recipient),
        Err(error) => Err(error),
    };
    match withdrawn {
        Ok(()) => Ok(message.from.is_cagents()),
        Err(error) if message.from.is_cagents() => Err(error),
        Err(error) => {
            tracing::warn!(%error, %session, "what cagents wrote to a conversation could not be looked at");
            Ok(false)
        }
    }
}

/// The message the run `request` asks for was made of, if it was made of one
/// that is still kept.
fn run_message(
    registry: &crate::host::model::Registry,
    request: &crate::agent_execution::Submit,
) -> Result<Option<Message>, String> {
    let id = request
        .idempotency_key
        .strip_prefix(crate::agent_execution::MESSAGE_RUN_KEY)
        .and_then(|id| id.parse::<MessageId>().ok());
    id.map_or(Ok(None), |id| registry.message(id))
}

/// What the message of the run `request` asks for, about to reach its
/// provider at `now`, says of being late. It may have waited behind a long
/// turn in which the agent read it.
pub(super) fn given_late(
    registry: &SharedRegistry,
    request: &crate::agent_execution::Submit,
    now: u64,
) -> String {
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    match run_message(&registry, request) {
        Ok(message) => message.map_or_else(String::new, |message| {
            crate::agent_execution::mailbox::given_late(&message, now)
        }),
        Err(error) => {
            tracing::warn!(%error, "cannot tell how late a message reaches its agent");
            String::new()
        }
    }
}

/// Whether the run `request` asks for, about to reach the provider of
/// `session`, is of a message of cagents' own that stays unsaid: the person
/// can stop the conversation after the run was claimed.
pub(super) fn run_stays_unsaid(
    host: &SharedHost,
    registry: &SharedRegistry,
    request: &crate::agent_execution::Submit,
    session: TerminalId,
) -> Result<bool, String> {
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    if !run_message(&registry, request)?.is_some_and(|message| message.from.is_cagents()) {
        return Ok(false);
    }
    Ok(crate::host::unfinished::is_halted(host, &registry, session)? != Some(false))
}

/// Whether nothing runs `agent`'s conversation, in `session`, since someone
/// closed it, so that no other session's message opens it again. One the person
/// sent does, along with those that wait before it.
fn stays_closed(
    host: &SharedHost,
    registry: &SharedRegistry,
    agent: &crate::agent_execution::Agent,
    session: &chat::Session,
    lineage: Lineage,
) -> Result<bool, String> {
    if host
        .chat_presentation()
        .non_completed_handle_for_process(session)
        .is_some()
    {
        return Ok(false);
    }
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    Ok(registry.was_put_away(agent)?
        && !registry
            .deliverable_to(lineage, super::now())?
            .iter()
            .any(|message| message.from.is_user()))
}

/// Whether `message` stays in `recipient`'s inbox while a run of that agent
/// goes on: a question its sender waits on, or what a child of its own says.
/// It ends the agent's `cagents agent wait` there, and is answered in that
/// turn.
fn waits_for_inbox(
    store: &crate::host::model::Registry,
    recipient: Lineage,
    message: &Message,
) -> Result<bool, String> {
    if message.wait_until_ms.is_some() {
        return Ok(true);
    }
    let Some(sender) = message.from.lineage else {
        return Ok(false);
    };
    Ok(store
        .agent_of_lineage(sender)?
        .is_some_and(|child| child.origin == Origin::Child { parent: recipient }))
}

/// Whether the agent whose conversation is `session` is at work on a turn its
/// provider takes messages into, even if it takes none at this moment.
/// `running` is whether a run of it goes on, whose turn may be about to start.
fn takes_into_turn(host: &SharedHost, session: &chat::Session, running: bool) -> bool {
    use crate::agent_execution::State;
    host.chat_presentation()
        .non_completed_handle_for_process(session)
        .is_some_and(|handle| {
            handle.takes_courier_steers()
                && (running
                    || matches!(
                        handle.parent_activity(),
                        Some(State::Running | State::Waiting)
                    ))
        })
}

/// Whether an earlier daemon gave `message` to a turn of `session` and ended
/// before it noted so, which is noted now. The turn may be over, and the
/// agent isn't told the same again as a run.
fn given_before(
    host: &SharedHost,
    registry: &SharedRegistry,
    session: &chat::Session,
    message: &Message,
) -> Result<bool, String> {
    if !courier_handle(host).is_some_and(|courier| message.created_ms <= courier.0.started_ms) {
        return Ok(false);
    }
    let Some(handle) = host
        .chat_presentation()
        .non_completed_handle_for_process(session)
        // What a helper that is gone was given ended with its turn.
        .filter(|handle| handle.takes_courier_steers() && !handle.lost_helper())
    else {
        return Ok(false);
    };
    let name = name(&message.id);
    if !handle
        .already_taken(std::slice::from_ref(&name))?
        .contains(&name)
    {
        return Ok(false);
    }
    tracing::info!(message = %message.id, session = %session.id, "an agent already had a message");
    let noted = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .deliver_message(message.id, session.id, super::now())?;
    if noted {
        // Something may have waited behind it.
        wake(host);
    }
    Ok(true)
}

/// Whether `run` was given to its agent and has yet to end.
fn goes_on(run: &crate::agent_execution::Run) -> bool {
    use crate::agent_execution::State;
    matches!(run.state, State::Running | State::Waiting)
}

/// Has an agent cagents hosts take this message: in the turn it is at work on
/// where its provider takes one there, or else as its next run. Only an
/// agent a session or the user's CLI owns qualifies, and only until a
/// person takes it over. `ahead_of_prompt` is whether the agent's owner prompts
/// it behind this message: it then becomes a run even while every agent slot is
/// taken, and even if the agent's conversation was closed, rather than stay a
/// message.
fn to_agent(
    host: &SharedHost,
    registry: &SharedRegistry,
    seal: &Seal,
    message: &Message,
    limited: bool,
    ahead_of_prompt: bool,
) -> Result<AgentDelivery, String> {
    let Some(lineage) = message.to.lineage else {
        return Ok(AgentDelivery::Conversation(None));
    };
    let Some(agent) = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .lineage_agent(lineage)?
    else {
        return Ok(AgentDelivery::Conversation(None));
    };
    if let Some(session) = &agent.session
        && stays_unsaid(host, registry, message, lineage, session.id())?
    {
        return Ok(AgentDelivery::Managed(None));
    }
    let (request, ahead, running, waits_for_inbox) = {
        let store = registry.lock().unwrap_or_else(|p| p.into_inner());
        // The same judgement that orders a follow-up behind this message.
        // Returns `false` for `Origin::Automation`, so all `cagents send`
        // prompts from the CLI or another agent route into `to_conversation`
        // -> `hand_over`, where kept-chat use is recorded.
        if !store.takes_messages_as_runs(&agent)? {
            return Ok(AgentDelivery::Conversation(None));
        }
        if store.agent_has_unverified_run(agent.id)? {
            return Ok(AgentDelivery::Managed(Some(Handoff::Held {
                agent: agent.id,
                reason: "A run was interrupted without proof of its outcome. The message follows once the agent's owner goes on with it, as with `cagents agent send`".into(),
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
        let unfinished = store.unfinished_agent_runs(agent.id)?;
        let ahead = unfinished.first().map(|run| run.id);
        let waits_for_inbox =
            !ahead_of_prompt && ahead.is_some() && waits_for_inbox(&store, lineage, message)?;
        (
            request,
            ahead,
            unfinished.iter().any(goes_on),
            waits_for_inbox,
        )
    };
    let Some(crate::agent_execution::HostedSession::Chat(session)) = &agent.session else {
        return Ok(AgentDelivery::Conversation(None));
    };
    if !ahead_of_prompt && stays_closed(host, registry, &agent, session, lineage)? {
        return Ok(AgentDelivery::Conversation(Some(Handoff::Held {
            agent: agent.id,
            reason: "The person closed its conversation; it receives the message once that is open again".into(),
        })));
    }
    // What the person wrote for its conversation goes first, and the message
    // after it, together with any other waiting, as a person's conversation
    // takes messages. Writing does not take the agent over; sending does.
    if host.held_followups().is_held(session.id) {
        return Ok(AgentDelivery::Conversation(Some(Handoff::Held {
            agent: agent.id,
            reason: "A person wrote its conversation a prompt; it receives the message after that"
                .into(),
        })));
    }
    if limited && !super::continuation::has_room_elsewhere(host, &agent) {
        // The courier may still find another conversation in the lineage
        // that can take it. The limited one itself is ineligible.
        return Ok(AgentDelivery::Conversation(Some(Handoff::Held {
            agent: agent.id,
            reason: HELD_AT_LIMIT.into(),
        })));
    }
    // Leave an awaited question, or any message from a child, pending while
    // the recipient has an active run so it can wake `cagents agent wait` or
    // `cagents inbox` and answer in-turn. If the turn finishes without
    // reading it, the courier hands it over as the agent's next run once its
    // current work ends.
    if waits_for_inbox {
        return Ok(AgentDelivery::Managed(Some(Handoff::Waiting {
            agent: agent.id,
            behind: ahead,
        })));
    }
    // An agent at work hears any other message in its turn, as a person's
    // conversation does. What cagents itself says waits for the turn to end.
    if !ahead_of_prompt && !message.from.is_cagents() && takes_into_turn(host, session, running) {
        return Ok(AgentDelivery::Turn);
    }
    match given_before(host, registry, session, message) {
        Ok(false) => {}
        Ok(true) => return Ok(AgentDelivery::Managed(None)),
        Err(reason) => {
            return Ok(AgentDelivery::Retry(Handoff::Held {
                agent: agent.id,
                reason,
            }));
        }
    }
    // A busy agent whose provider takes none there gets it too, as a run that
    // waits behind its current work: the order of its runs is then the order
    // they were accepted in.
    let handoff = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .hand_message_to_agent(
            message.id,
            session.id,
            &agent.origin,
            &request,
            ahead_of_prompt,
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
    torture_fault::hit_if(
        accepted.created,
        torture_fault::AGENT_RUN_AFTER_COMMIT_BEFORE_START,
    );
    Ok(started(host, registry, &accepted, message.id))
}

/// Has every message to `agent` that waits to become one of its runs take
/// its place, before a follow-up accepted after them. An error says why one
/// cannot yet.
pub(super) fn hand_earlier(
    host: &SharedHost,
    registry: &SharedRegistry,
    origin: &crate::agent_execution::Origin,
    agent: crate::model::AgentId,
) -> Result<(), String> {
    let seal = host
        .services()
        .mailbox_seal()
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
        let why = match to_agent(host, registry, &seal, &message, false, true)?.into_receipt() {
            Some(Handoff::Run { .. } | Handoff::Ended { .. } | Handoff::Unknown { .. }) => continue,
            None => {
                let store = registry.lock().unwrap_or_else(|p| p.into_inner());
                let settled = store
                    .message(message.id)?
                    .is_none_or(|message| message.state != State::Pending);
                if settled {
                    continue;
                }
                // Not the agent's to take as a run, which the follow-up's own
                // acceptance then decides.
                return Ok(());
            }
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

/// Who acts on the mailbox for `authority`: the caller's session, except when
/// the person is typing in a shell they opened — then they act as the person
/// (unattributed sender, user's inbox), matching commands run outside cagents,
/// while an agent CLI inside that shell still acts as its session.
fn mailbox_caller(
    host: &SharedHost,
    authority: &Authority,
) -> Result<(Origin, Option<TerminalId>), AcceptanceError> {
    let (origin, session) = caller(host, authority)?;
    if session.is_some_and(|id| super::presenter::person_in(authority, id)) {
        return Ok((Origin::User, None));
    }
    Ok((origin, session))
}

/// Leaves a message, and returns with it the recipient's members as the
/// sender's listing shows them, or none for a reply carried back to the
/// linked device its original came from. Under an `id` the sender gave it, it
/// is left once however often this is asked.
fn leave(
    host: &SharedHost,
    authority: &Authority,
    outgoing: Outgoing,
    id: Option<MessageId>,
    asks: bool,
) -> Result<(Delivery, Option<Vec<Member>>, Option<TerminalId>), AcceptanceError> {
    if let Some(reply) = device_reply(host, authority, &outgoing, id)? {
        return Ok((reply.send()?.record()?, None, None));
    }
    let (origin, session) = mailbox_caller(host, authority)?;
    let (delivery, members, exact_target) = leave_as(
        host,
        authority,
        Sender {
            origin,
            session,
            title: None,
            device: None,
            id,
            asks,
        },
        outgoing,
    )?;
    Ok((delivery, Some(members), exact_target))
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
    id: MessageId,
}

impl DeviceReply {
    /// Carries the reply to its device and says how it reaches its
    /// recipient there. Reaching the device can take a while, so nothing
    /// here waits on it: no lock and no control admission is held. Call
    /// [`devices::RelayedDelivery::record`] under control admission once the
    /// remote device accepted it.
    pub(in crate::host) fn send(self) -> Result<devices::RelayedDelivery, AcceptanceError> {
        devices::reply(
            &self.registry,
            &self.device,
            self.replier,
            &self.original,
            self.body,
            self.wait_ms,
            self.id,
        )
    }
}

/// `outgoing`, once validated, as a reply to mail a linked device relayed
/// here, or `None` for any other message. The device keeps one message of the
/// `id` its sender gave it.
pub(in crate::host) fn device_reply(
    host: &SharedHost,
    authority: &Authority,
    outgoing: &Outgoing,
    id: Option<MessageId>,
) -> Result<Option<DeviceReply>, AcceptanceError> {
    outgoing.validate()?;
    let To::Sender(handle) = &outgoing.to else {
        return Ok(None);
    };
    let (origin, session) = mailbox_caller(host, authority)?;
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
        id: id.unwrap_or_default(),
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
    let title = session.and_then(|session| session_title(&live, &registry, session));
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

/// What a message names a session by: the name its tab and every listing
/// have. A chat with no name yet has none here either, as its ID says more
/// than that it is new.
pub(in crate::host) fn session_title(
    live: &[directory::Live],
    registry: &crate::host::model::Registry,
    id: TerminalId,
) -> Option<String> {
    live.iter()
        .find(|entry| entry.id == id)
        .and_then(|entry| entry.shown_name(registry))
        .filter(|title| !title.is_empty())
}

/// [`session_title`] of `session`, read afresh.
pub(super) fn session_name(host: &SharedHost, session: TerminalId) -> Option<String> {
    let live = directory::live_sessions(host);
    let registry = registry(host).ok()?;
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    session_title(&live, &registry, session)
}

/// The prompt of a run that `session`, of `lineage`, gave an agent it
/// started, with `body`: sealed in a frame that names the session, as a
/// message's run is, so that the agent and every window know the session
/// wrote it, not the person. `None` without a seal to make one with, or
/// without the record of delivered frames that lets history recognise it:
/// a sealed frame no window can recognise would show its seal.
pub(super) fn owner_run_prompt(
    host: &SharedHost,
    session: TerminalId,
    lineage: Option<Lineage>,
    body: &str,
    frame: TaskFrame,
) -> Option<String> {
    host.services().delivered_frames()?;
    let seal = host.services().mailbox_seal()?;
    let live = directory::live_sessions(host);
    let title = registry(host).ok().and_then(|registry| {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        session_title(&live, &registry, session)
    });
    let from = Party {
        lineage,
        session: Some(session),
        title,
        device: None,
    };
    Some(seal.seal_owner_run(&from, body, frame))
}

/// [`owner_run_prompt`] for a linked computer's session, of the peer lineage
/// `linked`, named with its computer.
pub(super) fn linked_run_prompt(
    host: &SharedHost,
    linked: Lineage,
    body: &str,
    frame: TaskFrame,
) -> Option<String> {
    host.services().delivered_frames()?;
    let seal = host.services().mailbox_seal()?;
    let from = Party {
        lineage: Some(linked),
        session: None,
        title: None,
        device: Some(crate::host::device_trust::computer_of(host, linked)),
    };
    Some(seal.seal_owner_run(&from, body, frame))
}

/// Who leaves a message: the caller `authority` was issued to, or a linked
/// computer's session, whose title and computer this daemon's link names.
struct Sender {
    origin: Origin,
    session: Option<TerminalId>,
    /// The title of a sender with no session here.
    title: Option<String>,
    device: Option<String>,
    /// The ID its sender, or the linked computer that relays it, gave the
    /// message, which is kept once however often it arrives.
    id: Option<MessageId>,
    /// Whether nothing is left where the message would wake its recipient at
    /// a cost worth asking about.
    asks: bool,
}

fn leave_as(
    host: &SharedHost,
    authority: &Authority,
    Sender {
        origin,
        session,
        title: stated_title,
        device,
        id,
        asks,
    }: Sender,
    outgoing: Outgoing,
) -> Result<(Delivery, Vec<Member>, Option<TerminalId>), AcceptanceError> {
    let stops = crate::host::unfinished::stops(host);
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
    let asker = super::resume::Asker::of(host, authority, origin.clone());
    let registry = registry(host)?;
    let now = super::now();
    // The linked computers that take their sessions' mail now.
    let relayed_peers = host.peers().relayed_peers();
    let (kept, from, to, to_title, reply_to, reach, recipient, exact_target) = {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let model = registry.model()?;
        let lineages = routing_lineages(&registry, &live, session)?;
        let lineage_of = |id: TerminalId| lineages.get(&id).copied().unwrap_or(Lineage(id));
        let title_of = |id: TerminalId| session_title(&live, &registry, id);
        let from = Party {
            lineage: session.map(lineage_of).or(linked(&origin, session)),
            session,
            title: session.and_then(title_of).or(stated_title),
            device,
        };
        let kept = kept_message(&registry, id, &from, &outgoing.body)?;
        let (to, preferred_session, reply_to) = match (&kept, &outgoing.to) {
            // Its recipient may have closed or been renamed since.
            (Some(kept), _) => (kept.to.lineage, kept.to.session, kept.reply_to),
            (None, To::Session(handle)) => {
                let find = |handle: &str| resolve(&registry, &live, &lineage_of, &origin, handle);
                let stopped =
                    |handle: &str| stopped(&listing, &registry, &asker, &model.agents, handle);
                let lineage = if let Some(lineage) = find(handle)? {
                    lineage
                } else if let Some(reason) = stopped(handle) {
                    return Err(reason.into());
                } else {
                    let first = earlier(&registry, handle)?.map(|lineage| lineage.to_string());
                    let found = first.as_deref().map(find).transpose()?.flatten();
                    found.ok_or_else(|| {
                        first.as_deref().and_then(stopped).unwrap_or_else(|| {
                            format!(
                                "No recipient matches {handle:?}. Use an agent name or at least {MIN_ID_PREFIX} characters of an ID from `cagents sessions --all`"
                            )
                        })
                    })?
                };
                let exact_session = exact_live_session(&live, &lineage_of, lineage, handle);
                (Some(lineage), exact_session, None)
            }
            (None, To::Parent) => (parent(&registry, session, from.lineage)?, None, None),
            (None, To::Sender(handle)) => {
                let original = registry.received_session_message(from.lineage, session, handle)?;
                (original.from.lineage, None, Some(original.id))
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
                let chats: Vec<_> = members
                    .iter()
                    .copied()
                    .filter(|entry| {
                        entry.surface == crate::agent_execution::directory::Surface::Chat
                    })
                    .collect();
                let chat_reachable = if chats.is_empty() {
                    false
                } else if chats.iter().any(|entry| {
                    host.chat_presentation().availability(entry.id) != Availability::Parked
                }) {
                    true
                } else {
                    registry.lineage_agent(to)?.is_some()
                        || chats.iter().any(|entry| {
                            registry
                                .chat_pane_descriptor(entry.id)
                                .ok()
                                .flatten()
                                .is_some()
                        })
                };
                let terminals: Vec<_> = members
                    .iter()
                    .copied()
                    .filter(|entry| {
                        entry.surface != crate::agent_execution::directory::Surface::Chat
                    })
                    .collect();
                if chat_reachable {
                    Reach::Conversation
                } else if !terminals.is_empty() {
                    if terminals.iter().any(|entry| hooked.contains(&entry.id)) {
                        Reach::Hooked
                    } else {
                        Reach::Inbox
                    }
                } else if members.is_empty() {
                    // A session of a linked computer that takes its mail now
                    // gets it there as soon as it is left, and can answer.
                    match registry.peer_of(to)? {
                        Some(peer) if relayed_peers.contains(&peer) => Reach::Inbox,
                        _ => Reach::Offline,
                    }
                } else {
                    // Only unreopenable resting chat halves remain, so no
                    // conversation can take it until one is opened.
                    Reach::Offline
                }
            }
        };
        let succession = to
            .map(|to| registry.lineage_succession(to).unwrap_or_default())
            .unwrap_or_default();
        let recipient = to.and_then(|to| {
            recipient(
                host,
                &registry,
                &listing,
                to,
                preferred_session,
                &succession,
            )
        });
        let to_title = to.and_then(|to| {
            let mut entries: Vec<&directory::Live> = live
                .iter()
                .filter(|entry| lineage_of(entry.id) == to)
                .collect();
            if entries.len() > 1 {
                entries.sort_by_key(|entry| {
                    live_member_order(host, &registry, entry, preferred_session, &succession)
                });
            }
            entries.into_iter().find_map(|entry| title_of(entry.id))
        });
        (
            kept,
            from,
            to,
            to_title,
            reply_to,
            reach,
            recipient,
            preferred_session,
        )
    };
    // One kept already was left before its sender asks again.
    if asks
        && kept.is_none()
        && let Some(member) = &recipient
        && let Some(cost) = member.asked_about(now)
    {
        return Err(AcceptanceError::WakesCold {
            session: member.session.id,
            cost,
        });
    }
    // No one can answer before a session of it starts, or before its usage
    // limit resets, so the asker does not wait and a later reply is not held
    // for it.
    let waits = match outgoing.wait_ms.filter(|_| reach != Reach::Offline) {
        Some(wait) if can_answer(host, &registry, recipient.as_ref())? => Some(wait),
        _ => None,
    };
    let (message, wrote, created) = {
        let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        // Another send with this ID may have kept its message since.
        let kept = match kept {
            Some(kept) => Some(kept),
            None => kept_message(&registry, id, &from, &outgoing.body)?,
        };
        let created = kept.is_none();
        let message = match kept {
            Some(kept) => kept,
            None => {
                let message = Message {
                    id: id.unwrap_or_default(),
                    from,
                    to: Party {
                        lineage: to,
                        session: None,
                        title: to_title,
                        device: None,
                    },
                    reply_to,
                    body: outgoing.body,
                    wait_until_ms: waits.map(|wait| now.saturating_add(wait)),
                    state: State::Pending,
                    created_ms: now,
                };
                if id.is_some() {
                    registry.keep_message_once(&message)?;
                } else {
                    registry.post_message(&message)?;
                }
                message
            }
        };
        let wrote = match to {
            // What it said was settled when it arrived. The message is kept by
            // now: an error here would have its sender send it again.
            Some(to) if message.state == State::Pending => {
                writes(&registry, &origin, &message.from, to).unwrap_or_else(|error| {
                    tracing::warn!(%error, "could not lift the stop of a session sent a message");
                    None
                })
            }
            _ => None,
        };
        (message, wrote, created)
    };
    torture_fault::hit_if(created, torture_fault::MAILBOX_AFTER_COMMIT_BEFORE_DELIVER);
    if let Some((chat, who)) = wrote {
        if who == Who::Person {
            let written = host.services().written();
            written.note(host, chat);
            // One named by its full ID can be an older session of the same
            // conversation, which is the one that gets the message.
            let named = recipient.as_ref().map(|member| member.session.id);
            if let Some(named) = named.filter(|named| *named != chat) {
                written.note(host, named);
            }
        }
        crate::host::unfinished::wrote(host, chat, who, stops);
    }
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
        exact_target,
    ))
}

/// The message already kept under `id`, which has to be this one.
fn kept_message(
    registry: &crate::host::model::Registry,
    id: Option<MessageId>,
    from: &Party,
    body: &str,
) -> Result<Option<Message>, String> {
    let kept = id.map(|id| registry.message(id)).transpose()?.flatten();
    match kept {
        Some(kept) if kept.from.lineage != from.lineage || kept.body != body => {
            Err("Another message already has this ID".into())
        }
        kept => Ok(kept),
    }
}

/// Whether no usage limit keeps `recipient` from answering now: none stops it,
/// or it is an agent that goes on under another account.
fn can_answer(
    host: &SharedHost,
    registry: &SharedRegistry,
    recipient: Option<&Member>,
) -> Result<bool, String> {
    let Some(limited) = recipient.filter(|member| member.limit.is_some()) else {
        return Ok(true);
    };
    let agent = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .lineage_agent(limited.session.lineage)?;
    Ok(agent.is_some_and(|agent| super::continuation::has_room_elsewhere(host, &agent)))
}

/// The session of `to` whose Stop a message `from` a caller of `origin` can
/// lift, and as whom: the person, or the agent that started the one it is for.
pub(super) fn writes(
    registry: &crate::host::model::Registry,
    origin: &Origin,
    from: &Party,
    to: Lineage,
) -> Result<Option<(TerminalId, Who)>, String> {
    let agent = registry.agent_of_lineage(to)?;
    let who = match from.lineage {
        None if *origin == Origin::User && from.device.is_none() => Who::Person,
        Some(parent)
            if agent
                .as_ref()
                .is_some_and(|agent| agent.origin == Origin::Child { parent }) =>
        {
            Who::Owner
        }
        _ => return Ok(None),
    };
    let newest = registry.lineage_succession(to)?.first().copied();
    let bound = agent
        .and_then(|agent| agent.session)
        .map(|session| session.id());
    Ok(Some((bound.or(newest).unwrap_or(to.0), who)))
}

/// When `handle` names a specific live session of `lineage` (a full session ID,
/// or a unique prefix of a non-root session ID), return that exact half.
fn exact_live_session(
    live: &[directory::Live],
    lineage_of: &impl Fn(TerminalId) -> Lineage,
    lineage: Lineage,
    handle: &str,
) -> Option<TerminalId> {
    let handle = id_prefix(handle.trim())?;
    let mut matching = live
        .iter()
        .filter(|entry| entry.provider.is_some() && lineage_of(entry.id) == lineage)
        .filter(|entry| {
            entry.id.to_string() == handle
                || (entry.id != lineage.0 && entry.id.to_string().starts_with(&handle))
        });
    let first = matching.next()?.id;
    matching.next().is_none().then_some(first)
}

fn live_member_order(
    host: &SharedHost,
    registry: &crate::host::model::Registry,
    entry: &directory::Live,
    preferred: Option<TerminalId>,
    succession: &[TerminalId],
) -> (
    bool,
    bool,
    bool,
    bool,
    bool,
    usize,
    std::cmp::Reverse<Option<u64>>,
    TerminalId,
) {
    let running = match entry.surface {
        crate::agent_execution::directory::Surface::Chat => {
            host.chat_presentation().availability(entry.id) == Availability::Running
        }
        crate::agent_execution::directory::Surface::Terminal => !entry.exited,
    };
    let has_pane = entry.surface == crate::agent_execution::directory::Surface::Chat
        && registry
            .chat_pane_descriptor(entry.id)
            .ok()
            .flatten()
            .is_some();
    let active_at = entry
        .chat
        .as_ref()
        .and_then(super::chat_activity_at)
        .or(entry.active_at);
    let rank = succession
        .iter()
        .position(|id| *id == entry.id)
        .unwrap_or(usize::MAX);
    (
        entry.exited,
        preferred != Some(entry.id),
        !running,
        entry.surface != crate::agent_execution::directory::Surface::Chat,
        !has_pane,
        rank,
        std::cmp::Reverse(active_at),
        entry.id,
    )
}

/// The session of `lineage` a message reaches, as the listing reports it: an
/// exact named half first, then a running chat before a parked one, a chat
/// with an open pane before one without, the one used last, and any live
/// session before one whose provider exited.
fn recipient(
    host: &SharedHost,
    registry: &crate::host::model::Registry,
    listing: &directory::Listing,
    lineage: Lineage,
    preferred: Option<TerminalId>,
    succession: &[TerminalId],
) -> Option<Member> {
    let members: Vec<&Member> = listing
        .members()
        .filter(|member| member.session.lineage == lineage)
        .collect();
    if members.len() <= 1 {
        return members.into_iter().next().cloned();
    }
    members
        .into_iter()
        .min_by_key(|member| {
            let running = !member.exited
                && match member.session.surface {
                    crate::agent_execution::directory::Surface::Chat => {
                        host.chat_presentation().availability(member.session.id)
                            == Availability::Running
                    }
                    crate::agent_execution::directory::Surface::Terminal => true,
                };
            let has_pane = member.session.surface
                == crate::agent_execution::directory::Surface::Chat
                && registry
                    .chat_pane_descriptor(member.session.id)
                    .ok()
                    .flatten()
                    .is_some();
            let rank = succession
                .iter()
                .position(|id| *id == member.session.id)
                .unwrap_or(usize::MAX);
            (
                member.exited,
                preferred != Some(member.session.id),
                !running,
                member.session.surface != crate::agent_execution::directory::Surface::Chat,
                !has_pane,
                rank,
                std::cmp::Reverse(member.active_at),
                member.session.id,
            )
        })
        .cloned()
}

/// Why `handle` names no live session when it names one whose provider
/// exited: such a session cannot take a message until it is resumed. It
/// names the session `cagents resume` would reopen for the same handle, and
/// offers the command only to a `sender` that may resume it.
fn stopped(
    listing: &directory::Listing,
    registry: &crate::host::model::Registry,
    sender: &super::resume::Asker,
    agents: &[crate::agent_execution::Agent],
    handle: &str,
) -> Option<String> {
    let mine = |id| sender.may_resume(super::resume::open_agent(agents, id));
    let super::resume::Resolved::Stopped(id, _) = super::resume::resolve(
        listing.members(),
        agents,
        &sender.origin,
        handle,
        |lineage| registry.lineage_succession(lineage),
        mine,
        |member| !member.exited,
        |id| registry.chat_pane_descriptor(id).ok().flatten().is_some(),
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
    let (origin, session) = mailbox_caller(host, authority)?;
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
    note_reader(host, lineage, &query);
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
    let (origin, session) = mailbox_caller(host, authority)?;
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
    drop(registry);
    note_reader(host, lineage, &query);
    for message in &mut messages {
        if message.state == State::Pending {
            // This returned copy is addressed to the authenticated reader.
            // Persisting delivery waits for its explicit receipt.
            message.to.session = session;
        }
    }
    Ok(messages)
}

/// Notes that `reader` looked for messages that wait for it, whoever sent
/// them: it may be waiting for one.
fn note_reader(host: &SharedHost, reader: Option<Lineage>, query: &Inbox) {
    if query.all || query.replies_to.is_some() {
        return;
    }
    if let (Some(reader), Some(courier)) = (reader, courier_handle(host)) {
        courier.note_reader(reader, super::now());
    }
}

pub(in crate::host) fn acknowledge(
    host: &SharedHost,
    authority: &Authority,
    receipt: Receipt,
) -> Result<(), AcceptanceError> {
    receipt.validate()?;
    let (origin, session) = mailbox_caller(host, authority)?;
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

/// Resolve a mailbox recipient. What it finds is a lineage, which stays the
/// recipient's until the message is posted. The name and ID forms must agree if
/// both match.
fn resolve(
    registry: &super::Registry,
    live: &[directory::Live],
    lineage_of: &impl Fn(TerminalId) -> Lineage,
    origin: &Origin,
    handle: &str,
) -> Result<Option<Lineage>, String> {
    let handle = handle.trim().to_ascii_lowercase();
    let id_match = resolve_id(registry, live, lineage_of, &handle)?;
    let named = super::named_agent::lookup(registry, &handle)?;
    let Some(agent) = super::named_agent::resolve(&named, Some(origin), &handle)? else {
        return Ok(id_match);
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

/// The shortest start of an earlier session's ID that is looked for. The
/// record of them only grows, so four characters would soon match by chance.
const MIN_EARLIER: usize = 8;

/// The lineage of the session `handle` named before its conversation was
/// resumed. Each resume gives a conversation a new session ID, and an agent,
/// a script or a message may still hold the one it was given. Look here only
/// when nothing current has the name.
pub(super) fn earlier(registry: &super::Registry, handle: &str) -> Result<Option<Lineage>, String> {
    let Some(handle) = id_prefix(handle.trim()).filter(|handle| handle.len() >= MIN_EARLIER) else {
        return Ok(None);
    };
    registry.lineage_with_id_prefix(&handle)
}

/// A whole ID or prefix can reach a live provider session or an open agent
/// whose provider has stopped. Multiple sessions of one lineage count once.
fn resolve_id(
    registry: &super::Registry,
    live: &[directory::Live],
    lineage_of: &impl Fn(TerminalId) -> Lineage,
    handle: &str,
) -> Result<Option<Lineage>, String> {
    let Some(handle) = id_prefix(handle) else {
        return Ok(None);
    };
    let matches = |id: &dyn std::fmt::Display| id.to_string().starts_with(&handle);
    let mut found: BTreeSet<Lineage> = registry
        .open_agent_bindings_with_id_prefix(&handle)?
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
    host.services().mailbox()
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
    /// How long until the next look at a chat whose helper died and left
    /// something running, while there is one.
    lost_helper_wait: Option<Duration>,
    /// How long the last pass left a prompt that its helper was still deciding
    /// about.
    undecided_send_wait: Option<Duration>,
    #[cfg(test)]
    fail_answer_spawn: bool,
    compactions: BTreeMap<TerminalId, compact::Pending>,
    compaction_receipts: BTreeMap<uuid::Uuid, compact::Receipt>,
    /// Resting conversation lineages whose halves could not be reopened, keyed
    /// by `(recipient, exact)` to the exact resting halves observed and the
    /// pending message IDs whose senders have already been notified. Skipped
    /// without re-attempting reopen until the lineage's hosted halves change.
    unreopenable: BTreeMap<
        (Lineage, Option<TerminalId>),
        (Vec<(TerminalId, Availability, bool)>, BTreeSet<MessageId>),
    >,
    /// Exact half requested by `cagents send <SESSION_ID>` for a pending
    /// message, preserved across deferred courier passes until settled.
    preferred_targets: BTreeMap<MessageId, TerminalId>,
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
    /// When this courier started, in milliseconds since the epoch. An earlier
    /// daemon's may have handed over what was sent before.
    started_ms: u64,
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
    /// Conversations whose subscribers are told of their limit again, since
    /// what the conversation does about it changed.
    replanned: Mutex<BTreeSet<TerminalId>>,
    /// When the courier first found each conversation idle while a window
    /// held the person's follow-ups for it, in milliseconds since the epoch.
    yielding: Mutex<BTreeMap<TerminalId, u64>>,
    /// When each session last looked in its inbox, in milliseconds since the
    /// epoch, for as long as [`READS_ITS_INBOX`] says.
    readers: Mutex<BTreeMap<Lineage, u64>>,
    /// The limited conversations that go on under another account.
    continuations: super::continuation::Continuations,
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

    /// What `chats` do about their usage limit changed. A window asks for that
    /// when it is told of a limit, so each is told of its limit again.
    pub(super) fn plan_changed(&self, chats: impl IntoIterator<Item = TerminalId>) {
        self.0
            .replanned
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .extend(chats);
        self.wake();
    }

    pub(in crate::host) fn continuations(&self) -> &super::continuation::Continuations {
        &self.0.continuations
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
        let observed = if parting::holds_launch_fence() {
            UpdateFenceRelease::observe_drain(runtime)
        } else {
            UpdateFenceRelease::observe(runtime)
        };
        let release = match observed {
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

    /// Installs a courier handle on `host` without spawning its background
    /// loop, so tests can step continuations deterministically.
    #[cfg(test)]
    pub(in crate::host) fn paused_for_test(host: &SharedHost) -> Result<Handle, String> {
        let handle = Self::build_handle(host, None)?;
        host.services().set_mailbox(Some(handle.clone()));
        Ok(handle)
    }

    pub(in crate::host) fn start_with_update_fence(host: &SharedHost) -> Result<Self, String> {
        let runtime = crate::instance::runtime_directory().map_err(|error| error.to_string())?;
        Self::start_in(host, Some(runtime))
    }

    fn build_handle(host: &SharedHost, update_runtime: Option<PathBuf>) -> Result<Handle, String> {
        let registry = registry(host)?;
        let seal = host
            .services()
            .mailbox_seal()
            .ok_or("The mailbox key is unavailable")?;
        let frames = host.services().delivered_frames();
        Ok(Handle(Arc::new(Inner {
            claim_epoch: host.claim_epoch(),
            started_ms: super::now(),
            update_runtime,
            host: Arc::downgrade(host),
            registry,
            seal,
            frames,
            state: Mutex::new(WakeState::default()),
            wait: wait::Wait::new(),
            devices: devices::Relays::default(),
            limits: Mutex::new(BTreeMap::new()),
            replanned: Mutex::new(BTreeSet::new()),
            yielding: Mutex::new(BTreeMap::new()),
            readers: Mutex::new(BTreeMap::new()),
            continuations: Default::default(),
            #[cfg(test)]
            scanned_generation: Mutex::new(None),
            #[cfg(test)]
            scanned: Condvar::new(),
            #[cfg(test)]
            answering: Default::default(),
        })))
    }

    pub(in crate::host) fn start_in(
        host: &SharedHost,
        update_runtime: Option<PathBuf>,
    ) -> Result<Self, String> {
        let handle = Self::build_handle(host, update_runtime)?;
        let owner = handle.clone();
        // Publish the handle before the first pass reads HostState, so no
        // edge raised in between goes to a courier that is not there yet,
        // and the first pass sees its update fence before it claims work.
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let thread = std::thread::Builder::new()
            .name("message-courier".into())
            .spawn(move || owner.run())
            .map_err(|error| error.to_string())?;
        state.services.set_mailbox(Some(handle.clone()));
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
        // Nothing dispatches these any more, and each holds its conversation.
        // One replaced meanwhile would keep the daemon from ending, as others
        // still have this courier's handle.
        let compactions = std::mem::take(
            &mut (self.handle.0.state.lock())
                .unwrap_or_else(|p| p.into_inner())
                .compactions,
        );
        drop(compactions);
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
        let mut deferred_taking_up: Option<BTreeSet<TerminalId>> = None;
        self.run_with(
            || self.prune(),
            |host| {
                let taking_up_settled = deferred_taking_up
                    .as_ref()
                    .is_some_and(|prev| !prev.is_subset(&returning_native_chats(host)));
                if taking_up_settled || recover_at.is_some_and(|at| at <= super::now()) {
                    (recover_at, deferred_taking_up) = self.recover_claims_step(host);
                }
                let due = self.deliver(host, accounts.refresh(self))?;
                Ok(due.into_iter().chain(recover_at).min())
            },
        );
    }

    #[cfg(test)]
    fn recover_claims(&self, host: &SharedHost) -> Option<u64> {
        self.recover_claims_step(host).0
    }

    fn recover_claims_step(
        &self,
        host: &SharedHost,
    ) -> (Option<u64>, Option<BTreeSet<TerminalId>>) {
        // Sample `still_taking_up` BEFORE reading `active_handles`: if
        // `taking_up::again` finishes adopting a session in between, it appears
        // in `still_taking_up` and is safely deferred rather than falsely
        // treated as dead.
        let still_taking_up = returning_native_chats(host);
        let mut live_handles: BTreeMap<TerminalId, (uuid::Uuid, chat::runtime::Handle)> =
            BTreeMap::new();
        for (id, _, handle) in host.chat_presentation().active_handles() {
            if Self::live_retained_for_taken(&handle)
                && let Some(instance) = handle.surviving_once_actor()
            {
                live_handles.insert(id, (instance, handle));
            }
        }
        let live_takes_once_actors: BTreeMap<TerminalId, uuid::Uuid> = live_handles
            .iter()
            .map(|(&id, (instance, _))| (id, *instance))
            .collect();

        // Pass 1: recover 32-byte ordinary claims via retained-helper
        // `already_taken` and `delivered_frames` before Pass 2 sweeps any
        // remaining exact-recipient 32-byte, 33-byte, and 49-byte claims.
        let orphaned = {
            let mut registry = self.0.registry.lock().unwrap_or_else(|p| p.into_inner());
            registry.orphaned_conversation_claims(self.0.claim_epoch)
        };
        let orphaned = match orphaned {
            Ok(orphaned) => orphaned,
            Err(error) => {
                if self.allow_claim_warning() {
                    tracing::warn!(%error, "cannot read unfinished courier claims");
                }
                return (
                    Some(super::now().saturating_add(RETRY.as_millis() as u64)),
                    None,
                );
            }
        };

        let mut deferred_sessions = still_taking_up.clone();
        let mut deferred_taking_up_any = false;
        let mut incomplete_32b = false;
        let mut returned_pending = false;
        for entry in orphaned {
            let session = entry.claim.session;
            if !self.recover_orphaned_claim(host, entry, &mut returned_pending) {
                incomplete_32b = true;
                deferred_sessions.insert(session);
                if host
                    .lifecycle()
                    .taking_up()
                    .may_return(crate::daemon::holder_registry::Kind::Native, session)
                {
                    deferred_taking_up_any = true;
                }
            }
        }

        // Pass 2: recover 32-byte exact-recipient claims, degenerate 32-byte
        // claims, 33-byte `DispatchedLocal` claims, and 49-byte
        // `DispatchedRetained` claims while leaving Pass-1 deferred sessions
        // untouched.
        let first_pass = self
            .0
            .registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .recover_conversation_claims(
                self.0.claim_epoch,
                &live_takes_once_actors,
                &deferred_sessions,
            );
        let first_pass = match first_pass {
            Ok(outcome) => outcome,
            Err(error) => {
                if self.allow_claim_warning() {
                    tracing::warn!(%error, "cannot recover unfinished courier claims");
                }
                if returned_pending {
                    self.wake();
                }
                return (
                    Some(super::now().saturating_add(RETRY.as_millis() as u64)),
                    (deferred_taking_up_any && !still_taking_up.is_empty())
                        .then_some(still_taking_up),
                );
            }
        };
        let (query_deferred, phase2_returned_pending) = match resolve_live_retained_claims(
            &self.0.registry,
            first_pass.live_retained,
            |session, instance, names| match live_handles.get(&session) {
                Some((live_instance, handle)) if *live_instance == instance => {
                    handle.taken_and_pending(names)
                }
                _ => Err("surviving retained helper changed during recovery".into()),
            },
        ) {
            Ok(outcome) => outcome,
            Err(error) => {
                if self.allow_claim_warning() {
                    tracing::warn!(%error, "cannot settle surviving retained courier claims");
                }
                if returned_pending {
                    self.wake();
                }
                return (
                    Some(super::now().saturating_add(RETRY.as_millis() as u64)),
                    ((deferred_taking_up_any || first_pass.deferred)
                        && !still_taking_up.is_empty())
                    .then_some(still_taking_up),
                );
            }
        };
        let sending_recovery = self.recover_sending_retained_claims(host, &still_taking_up);
        if sending_recovery.announced {
            super::announce(host, &self.0.registry);
        }
        returned_pending |= phase2_returned_pending || sending_recovery.returned_unsent;
        if returned_pending {
            self.wake();
        }
        let undecided_wait = self.undecided_send_wait(sending_recovery.undecided);
        if incomplete_32b || first_pass.deferred || query_deferred || sending_recovery.deferred {
            let wait = undecided_wait.unwrap_or(RETRY);
            (
                Some(super::now().saturating_add(wait.as_millis() as u64)),
                ((deferred_taking_up_any
                    || first_pass.deferred
                    || sending_recovery.deferred_taking_up)
                    && !still_taking_up.is_empty())
                .then_some(still_taking_up),
            )
        } else {
            (None, None)
        }
    }

    /// How long until a helper is asked again about a prompt that it is still
    /// deciding about, if there is one.
    fn undecided_send_wait(&self, undecided: bool) -> Option<Duration> {
        let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        let wait = undecided.then(|| {
            state
                .undecided_send_wait
                .map_or(UNDECIDED_SEND_RETRY, |last| (last * 2).min(RETRY))
        });
        state.undecided_send_wait = wait;
        wait
    }

    fn recover_sending_retained_claims(
        &self,
        host: &SharedHost,
        still_taking_up: &BTreeSet<TerminalId>,
    ) -> RetainedSendRecovery {
        let mut recovery = RetainedSendRecovery::default();
        let proof = host.proof().clone();
        if !proof.is_complete() {
            return recovery;
        }
        let pending_sends = {
            let registry = self.0.registry.lock().unwrap_or_else(|p| p.into_inner());
            registry.pending_retained_sends(&proof)
        };
        let pending_sends = match pending_sends {
            Ok(sends) if sends.is_empty() => return recovery,
            Ok(sends) => sends,
            Err(error) => {
                if self.allow_claim_warning() {
                    tracing::warn!(%error, "cannot read deferred sending_retained claims");
                }
                recovery.deferred = true;
                return recovery;
            }
        };
        let floor = match crate::upgrade::floor::load() {
            Ok(ledger) => ledger,
            Err(error) => {
                if self.allow_claim_warning() {
                    tracing::warn!(%error, "deferring sending_retained recovery until upgrade floor loads");
                }
                recovery.deferred = true;
                return recovery;
            }
        };
        let prepared_upgrade = match crate::upgrade::handoff::Store::existing() {
            Ok(Some(store)) => match store.load() {
                Ok(Some(checkpoint)) => {
                    checkpoint.phase == crate::upgrade::handoff::Phase::Prepared
                }
                Ok(None) => false,
                Err(_) => true,
            },
            Ok(None) => false,
            Err(_) => true,
        };
        if prepared_upgrade {
            recovery.deferred = true;
            return recovery;
        }
        let mut by_actor: BTreeMap<(TerminalId, uuid::Uuid), Vec<PendingRetainedSend>> =
            BTreeMap::new();
        for send in pending_sends {
            if still_taking_up.contains(&send.session) {
                recovery.deferred = true;
                recovery.deferred_taking_up = true;
                continue;
            }
            by_actor
                .entry((send.session, send.actor_instance))
                .or_default()
                .push(send);
        }
        if by_actor.is_empty() {
            return recovery;
        }
        let session_states: BTreeMap<TerminalId, (bool, Option<chat::runtime::Handle>)> = {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            if state.startup_recovery().is_some() {
                recovery.deferred = true;
                return recovery;
            }
            let mut snapshot = BTreeMap::new();
            for &(session, _) in by_actor.keys() {
                if snapshot.contains_key(&session) {
                    continue;
                }
                #[cfg(target_os = "linux")]
                let deferred_native = state.workspace_deferred_native.contains_key(&session);
                #[cfg(not(target_os = "linux"))]
                let deferred_native = false;
                let record = state.chats.get(&session);
                let handle = record.map(crate::host::chat::Record::handle);
                let instance_mismatch =
                    record.zip(handle.as_ref()).is_some_and(|(record, handle)| {
                        handle.actor_identity().is_some_and(|identity| {
                            identity.instance != record.execution_instance()
                        })
                    });
                let defer_session = deferred_native
                    || state.held_agent(session).is_some()
                    || floor.blocks_id(session)
                    || instance_mismatch;
                snapshot.insert(session, (defer_session, handle));
            }
            snapshot
        };
        let is_healthy = |handle: &chat::runtime::Handle| {
            !handle.is_close_only()
                && !handle.is_read_only_history()
                && handle.owns_work()
                && !handle.is_completed()
                && !handle.lost_helper()
                && !handle.is_out_of_reach()
                && handle.failure().is_none()
                && handle.continuity_loss().is_none()
        };
        for ((session, actor_instance), group) in by_actor {
            let (defer_session, handle) = session_states
                .get(&session)
                .cloned()
                .unwrap_or((false, None));
            if defer_session {
                recovery.deferred = true;
                continue;
            }
            if let Some(handle) = handle.as_ref().filter(|handle| {
                is_healthy(handle) && handle.surviving_once_actor() == Some(actor_instance)
            }) {
                let names: Vec<String> = group.iter().map(|send| send.once_name.clone()).collect();
                let (taken_names, pending_names) = match handle.taken_and_pending(&names) {
                    Ok(answer) => answer,
                    Err(error) => {
                        if self.allow_claim_warning() {
                            tracing::warn!(
                                %error,
                                %session,
                                %actor_instance,
                                "deferring sending_retained recovery until helper responds"
                            );
                        }
                        recovery.deferred = true;
                        continue;
                    }
                };
                if let Err(error) = handle.refresh_retained_state() {
                    if self.allow_claim_warning() {
                        tracing::warn!(
                            %error,
                            %session,
                            %actor_instance,
                            "deferring sending_retained recovery until helper state refreshes"
                        );
                    }
                    recovery.deferred = true;
                    continue;
                }
                let taken_set: BTreeSet<String> = taken_names.into_iter().collect();
                let pending_set: BTreeSet<String> = pending_names.into_iter().collect();
                let retained_runs = handle.retained_runs();
                let still_healthy = is_healthy(handle);
                for send in group {
                    let is_retained = retained_runs.contains(&send.run);
                    if taken_set.contains(&send.once_name) {
                        let settled = self
                            .0
                            .registry
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .settle_sending_retained(
                                send.run,
                                &send.claim,
                                RetainedSendVerdict::Taken,
                                &proof,
                                is_retained,
                            );
                        match settled {
                            Ok(_) => {
                                crate::host::chat::retained_actor::wake(host, session);
                            }
                            Err(error) => {
                                if self.allow_claim_warning() {
                                    tracing::warn!(
                                        %error,
                                        run = %send.run,
                                        "cannot clear taken sending_retained claim"
                                    );
                                }
                                recovery.deferred = true;
                            }
                        }
                    } else if pending_set.contains(&send.once_name) {
                        recovery.deferred = true;
                        recovery.undecided = true;
                    } else if is_retained {
                        recovery.deferred = true;
                    } else if still_healthy {
                        match self
                            .0
                            .registry
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .settle_sending_retained(
                                send.run,
                                &send.claim,
                                RetainedSendVerdict::Untaken,
                                &proof,
                                false,
                            ) {
                            Ok(true) => {
                                recovery.returned_unsent = true;
                                recovery.announced = true;
                            }
                            Ok(false) => {}
                            Err(error) => {
                                if self.allow_claim_warning() {
                                    tracing::warn!(
                                        %error,
                                        run = %send.run,
                                        "cannot retract untaken sending_retained claim"
                                    );
                                }
                                recovery.deferred = true;
                            }
                        }
                    } else {
                        recovery.deferred = true;
                    }
                }
                continue;
            }
            let same_actor = handle.as_ref().filter(|handle| {
                handle
                    .actor_identity()
                    .is_some_and(|identity| identity.instance == actor_instance)
            });
            if let Some(handle) = same_actor
                && (handle.continuity_loss().is_some()
                    || (!handle.is_completed()
                        && !handle.lost_helper()
                        && handle.is_out_of_reach()))
            {
                recovery.deferred = true;
                continue;
            }
            let retained_runs = same_actor
                .filter(|handle| !handle.lost_helper())
                .map(chat::runtime::Handle::retained_runs)
                .unwrap_or_default();
            let now = super::now();
            for send in group {
                if retained_runs.contains(&send.run) {
                    recovery.deferred = true;
                    continue;
                }
                match self
                    .0
                    .registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .interrupt_lost_sending_retained(send.run, &send.claim, now)
                {
                    Ok(true) => recovery.announced = true,
                    Ok(false) => {}
                    Err(error) => {
                        if self.allow_claim_warning() {
                            tracing::warn!(
                                %error,
                                run = %send.run,
                                "cannot interrupt lost sending_retained claim"
                            );
                        }
                        recovery.deferred = true;
                    }
                }
            }
        }
        recovery
    }

    fn live_retained_for_taken(handle: &chat::runtime::Handle) -> bool {
        handle.actor_identity().is_some()
            && !handle.is_completed()
            && !handle.is_close_only()
            && !handle.lost_helper()
            && !handle.is_out_of_reach()
            && handle.takes_once()
    }

    fn recover_orphaned_claim(
        &self,
        host: &SharedHost,
        entry: OrphanedConversationClaim,
        returned_pending: &mut bool,
    ) -> bool {
        let OrphanedConversationClaim {
            mut claim,
            settled_ms,
            messages,
            settled_batch,
        } = entry;
        let session = claim.session;
        let handle = host.chat_presentation().handle(session);
        if handle.is_none()
            && host
                .lifecycle()
                .taking_up()
                .may_return(crate::daemon::holder_registry::Kind::Native, session)
        {
            return false;
        }
        let mut kept_taken = true;

        if let Some(handle) = handle
            .as_ref()
            .filter(|handle| Self::live_retained_for_taken(handle))
        {
            let names: Vec<String> = claim.ids.iter().map(name).collect();
            match handle.already_taken(&names) {
                Ok(taken) => {
                    let had: Vec<MessageId> = claim
                        .ids
                        .iter()
                        .copied()
                        .filter(|id| taken.contains(&name(id)))
                        .collect();
                    let (had, others) = claim.partition(&had);
                    if !had.ids.is_empty() {
                        tracing::info!(
                            messages = had.ids.len(),
                            %session,
                            "recovered claimed messages already taken by retained conversation"
                        );
                    }
                    kept_taken = self.settle_recovered_claim(
                        had,
                        ClaimOutcome::KeepDelivered,
                        returned_pending,
                    );
                    if others.ids.is_empty() {
                        return kept_taken;
                    }
                    // `already_taken` omits inputs the helper is still deciding
                    // about (`named.taken == false`). Fall through to
                    // `delivered_frames` so `others` only return to pending when
                    // proved unrecorded (or retired after a definite refusal).
                    claim = others;
                }
                Err(error) => {
                    let unsupported = error.contains("Unknown retained actor method");
                    if Self::live_retained_for_taken(handle) && !unsupported {
                        if self.allow_claim_warning() {
                            tracing::warn!(
                                %error,
                                %session,
                                "cannot check claimed messages with retained helper; will retry"
                            );
                        }
                        return false;
                    }
                    if self.allow_claim_warning() {
                        tracing::warn!(
                            %error,
                            %session,
                            "retained helper cannot answer already_taken; using delivered frames"
                        );
                    }
                }
            }
        }

        if handle
            .as_ref()
            .is_some_and(|handle| !handle.accepts_mailbox_evidence())
        {
            return kept_taken
                && self.settle_recovered_claim(
                    claim,
                    ClaimOutcome::KeepDelivered,
                    returned_pending,
                );
        }

        let recorded = self.recorded_in_frames(session, settled_ms, &messages, &settled_batch);
        let settled_rest = match recorded {
            Ok(Some(true)) => {
                tracing::info!(
                    messages = claim.ids.len(),
                    %session,
                    "keeping claimed messages recorded in delivered frames"
                );
                self.settle_recovered_claim(claim, ClaimOutcome::KeepDelivered, returned_pending)
            }
            Ok(Some(false)) => {
                self.settle_recovered_claim(claim, ClaimOutcome::ReturnPending, returned_pending)
            }
            Ok(None) => {
                let retained = handle
                    .as_ref()
                    .is_some_and(|handle| handle.actor_identity().is_some());
                let outcome = if retained {
                    ClaimOutcome::KeepDelivered
                } else {
                    ClaimOutcome::ReturnPending
                };
                self.settle_recovered_claim(claim, outcome, returned_pending)
            }
            Err(error) => {
                if self.allow_claim_warning() {
                    tracing::warn!(
                        %error,
                        %session,
                        "cannot check delivered frames for an unfinished courier claim"
                    );
                }
                false
            }
        };
        kept_taken && settled_rest
    }

    /// Whether the framed prompt for `(session, settled_ms)` is recorded in
    /// `delivered_frames`, or `None` when the frame store is unavailable.
    fn recorded_in_frames(
        &self,
        session: TerminalId,
        settled_ms: u64,
        messages: &[Message],
        settled_batch: &[Message],
    ) -> Result<Option<bool>, String> {
        let Some(frames) = &self.0.frames else {
            return Ok(None);
        };
        let digest = FramedPrompt::batch(messages, settled_ms)
            .evidence(&self.0.seal, session)
            .digest;
        if frames.contains(session, digest)? {
            return Ok(Some(true));
        }
        if !settled_batch.is_empty() {
            let digest = FramedPrompt::batch(settled_batch, settled_ms)
                .evidence(&self.0.seal, session)
                .digest;
            if frames.contains(session, digest)? {
                return Ok(Some(true));
            }
        }
        Ok(Some(false))
    }

    fn settle_recovered_claim(
        &self,
        claim: ConversationClaim,
        outcome: ClaimOutcome,
        returned_pending: &mut bool,
    ) -> bool {
        if claim.ids.is_empty() {
            return true;
        }
        let result = self
            .0
            .registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .settle_conversation_claim(&claim, outcome);
        if let Err(error) = result {
            if self.allow_claim_warning() {
                tracing::warn!(
                    %error,
                    session = %claim.session,
                    "cannot settle an unfinished courier claim"
                );
            }
            return false;
        }
        if matches!(outcome, ClaimOutcome::ReturnPending) {
            *returned_pending = true;
        }
        true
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
                    drop(state);
                    // The next courier hands over again what is not settled.
                    self.retry_claim_settlements(u64::MAX);
                    return;
                }
                // An edge from here on ends the wait after this pass.
                self.0.wait.begin_pass();
                state.generation
            };
            let Some(host) = self.0.host.upgrade() else {
                self.retry_claim_settlements(u64::MAX);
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
        let chats = host.chat_presentation().active_handles();
        // Accounts are read once a scan, and only if a provider reported a
        // limit; the judgement reads no transcript.
        let mut accounts = None;
        let mut news = false;
        let limits: BTreeMap<_, _> = chats
            .iter()
            .filter_map(|(id, provider, handle)| {
                let mut on = None;
                let limit = directory::chat_limit(
                    *provider,
                    handle,
                    || {
                        let account = accounts
                            .get_or_insert_with(|| super::account_info::Accounts::load(host, now))
                            .as_ref()
                            .and_then(|accounts| accounts.of(*provider, handle));
                        on = account.as_ref().map(|account| account.id.clone());
                        account
                    },
                    now,
                )?;
                // Other work must not start there before the account is next
                // read, also once this conversation has moved on.
                if let Some((account, at)) = on.zip(handle.finished_at()) {
                    let resets_at = limit
                        .resets_at
                        .and_then(|at| u64::try_from(at).ok())
                        .map(|at| at.saturating_mul(1000));
                    news |= host
                        .reported_limits()
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .report(*provider, &account, &limit.summary, at, resets_at, || {
                            directory::running_model(handle)
                        });
                }
                Some((*id, limit))
            })
            .collect();
        if news {
            super::account_selection::keep_reported_limits(host);
        }
        // Windows are told when the conversation goes on, which another account
        // can bring sooner. Delivery goes by the account it has.
        let until = if limits.is_empty() {
            BTreeMap::new()
        } else {
            self.limited_until(limits.keys())
        };
        let mut told = self.0.limits.lock().unwrap_or_else(|p| p.into_inner());
        let proof = host.proof().clone();
        let streams = host.chat_presentation().subscriber_snapshot();
        let active: std::collections::HashSet<TerminalId> =
            streams.iter().map(|(id, _)| *id).collect();
        told.retain(|id, _| active.contains(id));
        let replanned =
            std::mem::take(&mut *self.0.replanned.lock().unwrap_or_else(|p| p.into_inner()));
        let watchers = host.watchers();
        // A window lists what waits without attaching to it, and reads the list
        // when it is told that something changed; phones read it with sessions.
        if !replanned.is_empty() {
            watchers.notifications_changed();
            watchers.mobile_sessions_changed();
        }
        for (id, subscribers) in streams {
            let limit = limits.get(&id).cloned().map(|mut limit| {
                if let Some(until) = until.get(&id) {
                    directory::until_it_goes_on(&mut limit, *until);
                }
                limit
            });
            let known = told.entry(id).or_insert_with(|| Told {
                limit: None,
                clients: subscribers.iter().copied().collect(),
            });
            if known.limit != limit || replanned.contains(&id) {
                known.limit = limit;
                known.clients.clear();
            }
            known.clients.retain(|client| subscribers.contains(client));
            for client in subscribers {
                if known.clients.contains(&client) {
                    continue;
                }
                let Some(delivery) = watchers.delivery(client) else {
                    continue;
                };
                let message = crate::terminal_ipc::ServerMessage::ChatLimit {
                    chat_id: id,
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

    /// When each of `chats` that waits for usage goes on by itself, where that
    /// is known.
    fn limited_until<'a>(
        &self,
        chats: impl Iterator<Item = &'a TerminalId>,
    ) -> BTreeMap<TerminalId, u64> {
        let registry = self.0.registry.lock().unwrap_or_else(|p| p.into_inner());
        chats
            .filter_map(|chat| match registry.limit_wait_of(*chat) {
                Ok(wait) => Some((*chat, wait?.goes_on_ms()?)),
                Err(error) => {
                    tracing::warn!(%chat, %error, "cannot read when a limited conversation goes on");
                    None
                }
            })
            .collect()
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
        // Before the queued prompts, as an agent it cuts off goes on with them.
        let lost_helper_due = self.settle_lost_helpers(host);
        // From the first pass on, something starts what was cut off.
        crate::host::unfinished::runs_changed(host);
        let starting = super::now();
        let (queued_failed, deferred) = self.start_queued(host);
        let compaction_due = self.deliver_compactions(host, &limits);
        let continuation_due = self.0.continuations.step(self, host, &limits, super::now());
        let delivery = self.deliver_messages(host, &limits);
        self.0.devices.kick_with_room(&self.0.registry);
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
            lost_helper_due,
            deferred,
            host.execution().next_reopening(starting),
            compaction_due,
            continuation_due,
            self.deferred_deadline(super::now()),
        ]
        .into_iter()
        .flatten()
        .min())
    }

    /// Settles the chats whose helper died, and returns when to look again at
    /// one that is left. Without one, the pass waits for no admission.
    fn settle_lost_helpers(&self, host: &SharedHost) -> Option<u64> {
        let left = !host.chat_presentation().lost_helpers().is_empty()
            && with_control(host, || {
                crate::host::chat::retained_actor::settle_lost_helpers(host)
            })
            // An update holds it, and wakes the courier once it ends.
            .unwrap_or(false);
        let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        let wait = left.then(|| {
            state
                .lost_helper_wait
                .map_or(LOST_HELPER_RETRY, |last| (last * 2).min(RETRY))
        });
        state.lost_helper_wait = wait;
        wait.map(|wait| super::now().saturating_add(wait.as_millis() as u64))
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
    /// except one that would go before a turn a usage limit stopped, and a
    /// message that would go before what the person wrote for its
    /// conversation. Returns whether to try again soon, as when one failed to
    /// start, waits for an agent slot, or the queue could not be read, and when
    /// to look again for one that waits.
    fn start_queued(&self, host: &SharedHost) -> (bool, Option<u64>) {
        let now = super::now();
        let mut due: Option<u64> = None;
        let failed = super::start_queued(host, |accepted| {
            let first = super::stopped_turn_goes_first(host, &self.0.registry, accepted, now)
                .unwrap_or_else(|error| {
                    tracing::warn!(%error, "cannot tell what goes before a queued agent prompt");
                    None
                });
            match first
                .map(Some)
                .or_else(|| self.waits_for_person(host, accepted, now))
            {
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
        let handle = host.chat_presentation().handle(session.id)?;
        let held = host.held_followups().is_held(session.id);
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
        let held_ids = host.held_followups().held_chats();
        if held_ids.is_empty() {
            self.0
                .yielding
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clear();
            return;
        }
        let held: Vec<(TerminalId, Availability, chat::runtime::Handle)> = held_ids
            .into_iter()
            .filter_map(|id| {
                let (availability, handle) =
                    host.chat_presentation().availability_and_handle(id)?;
                Some((id, availability, handle))
            })
            .collect();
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
        let hosted = host.chat_presentation().live_availabilities();
        let (pending, released, heads, pending_lineages, lineages) = {
            let mut registry = self.0.registry.lock().unwrap_or_else(|p| p.into_inner());
            let lineages = registry.session_lineages(live.iter().map(|entry| entry.id))?;
            let preferred_live = preferred_live_by_lineage(host, &registry, &live, &lineages);
            let retarget_live =
                retarget_live_sessions(host, &registry, &live, &lineages, &preferred_live);
            // Feedback for an author whose conversation was reopened, as a
            // daemon restart does, follows it to its new session.
            registry.retarget_exact_messages_preferring(&retarget_live, &preferred_live)?;
            // One that has neither a conversation nor an agent here can take
            // nothing until it has, which wakes the courier.
            let hosted = registry.session_lineages(hosted.iter().map(|(id, ..)| *id))?;
            let reachable = registry.reachable_recipients(&hosted.into_values().collect())?;
            let (pending, released) = registry.delivery_heads(super::now(), &reachable)?;
            let heads = registry.reconcile_message_attention(super::now())?;
            let pending_lineages = registry.pending_message_lineages()?;
            (pending, released, heads, pending_lineages, lineages)
        };
        let notifications = host.services().notifications();
        // What waits for one that is away can name the session it is for.
        let no_mail = pending_lineages.is_empty();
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
            let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
            state.unreopenable.clear();
            if no_mail {
                state.preferred_targets.clear();
            }
            return Ok((due, false));
        }
        let pending_keys: BTreeSet<(Lineage, Option<TerminalId>)> = pending
            .iter()
            .filter_map(|head| Some((head.message.to.lineage?, head.exact)))
            .collect();
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .unreopenable
            .retain(|key, _| pending_keys.contains(key));
        let waiting_lineages: BTreeSet<Lineage> = pending
            .iter()
            .filter_map(|head| head.message.to.lineage)
            .collect();
        let (chats, lineages) = self.conversations(host, Some(&waiting_lineages))?;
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
                    self.0
                        .state
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .preferred_targets
                        .remove(&message.id);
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
    /// a parked provider, and the lineage of each. When `needed` is given,
    /// pane and succession records are read only for lineages with waiting
    /// mail so idle resting chats cost no extra lookups.
    fn conversations(
        &self,
        host: &SharedHost,
        needed: Option<&BTreeSet<Lineage>>,
    ) -> Result<
        (
            Vec<Conversation>,
            BTreeMap<TerminalId, crate::agent_execution::Lineage>,
        ),
        String,
    > {
        let mut chats: Vec<Conversation> = host
            .chat_presentation()
            .live_availabilities()
            .into_iter()
            .map(|(id, handle, availability)| Conversation {
                id,
                active_at: super::chat_activity_at(&handle),
                handle,
                held: host.held_followups().is_held(id),
                availability,
                has_pane: false,
                succession_rank: usize::MAX,
            })
            .collect();
        let registry = self.0.registry.lock().unwrap_or_else(|p| p.into_inner());
        let lineages = registry.session_lineages(chats.iter().map(|chat| chat.id))?;
        let mut counts: BTreeMap<Lineage, usize> = BTreeMap::new();
        for chat in &chats {
            let lineage = lineages.get(&chat.id).copied().unwrap_or(Lineage(chat.id));
            if needed.is_none_or(|needed| needed.contains(&lineage)) {
                *counts.entry(lineage).or_default() += 1;
            }
        }
        let mut successions: BTreeMap<Lineage, Vec<TerminalId>> = BTreeMap::new();
        for chat in &mut chats {
            let lineage = lineages.get(&chat.id).copied().unwrap_or(Lineage(chat.id));
            if needed.is_some_and(|needed| !needed.contains(&lineage)) {
                continue;
            }
            let multiple = counts.get(&lineage).copied().unwrap_or(0) > 1;
            if multiple || chat.availability != Availability::Running {
                chat.has_pane = registry
                    .chat_pane_descriptor(chat.id)
                    .ok()
                    .flatten()
                    .is_some();
            }
            if multiple {
                let order = successions
                    .entry(lineage)
                    .or_insert_with(|| registry.lineage_succession(lineage).unwrap_or_default());
                chat.succession_rank = order
                    .iter()
                    .position(|id| *id == chat.id)
                    .unwrap_or(usize::MAX);
            }
        }
        Ok((chats, lineages))
    }

    /// Gives `message`, which its sender just left, to a live conversation of
    /// its recipient now if one takes it, as the courier would, so the
    /// sender learns how it arrived: the conversation that has it, and how
    /// it took it. `None` when it waits for the courier. The caller already
    /// holds control admission, and has judged the recipient's usage limit
    /// and any agent that takes it as a run, so the wait is short: past it,
    /// the message was handed over, and its answer is taken when it comes.
    /// `only` is as [`Self::to_conversation`] takes it.
    fn hand_now(
        &self,
        host: &SharedHost,
        message: &Message,
        preferred: Option<TerminalId>,
        only: Option<chat::runtime::CourierEntry>,
    ) -> Result<Option<(TerminalId, Taken)>, String> {
        let Some(recipient) = message.to.lineage else {
            return Ok(None);
        };
        let waiting = BTreeSet::from([recipient]);
        let (chats, lineages) = self.conversations(host, Some(&waiting))?;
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
                preferred,
                only,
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
            match to_agent(
                host,
                &self.0.registry,
                &self.0.seal,
                message,
                limited,
                false,
            ) {
                Ok(AgentDelivery::Conversation(_)) => false,
                Ok(AgentDelivery::Turn) => {
                    return self.to_turn(message, recipient, chats, lineages, limits, waits);
                }
                Ok(AgentDelivery::Returned(_)) => true,
                Ok(AgentDelivery::Managed(Some(Handoff::Waiting { .. }))) => {
                    // What waits in the agent's inbox holds back no message
                    // sent after it that the turn takes.
                    return match self.next_into_turn(host, recipient)? {
                        Some(next) => {
                            self.to_turn(&next, recipient, chats, lineages, limits, waits)
                        }
                        None => Ok(Delivered::Elsewhere),
                    };
                }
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
        let preferred = self.preferred_target(message.id);
        let delivered = self.to_conversation(
            message, recipient, exact, preferred, None, chats, lineages, limits, waits,
        )?;
        if !matches!(delivered, Delivered::Elsewhere) {
            return Ok(delivered);
        }
        // If any matching half is already running (e.g. currently busy or
        // waiting on a turn), do not reopen another resting half or report
        // that the conversation cannot be reopened.
        if chats.iter().any(|chat| {
            chat.availability == Availability::Running
                && exact.is_none_or(|id| chat.id == id)
                && lineages.get(&chat.id) == Some(&recipient)
        }) {
            return Ok(if returned {
                Delivered::Failed
            } else {
                delivered
            });
        }
        let mut resting: Vec<&Conversation> = chats
            .iter()
            .filter(|chat| {
                matches!(
                    chat.availability,
                    Availability::Retiring | Availability::Parked
                ) && exact.is_none_or(|id| chat.id == id)
                    && lineages.get(&chat.id) == Some(&recipient)
                    && !limits.contains_key(&chat.id)
            })
            .collect();
        if !resting.is_empty() {
            resting.sort_by_key(|chat| chat.preference_key(preferred));
            let snapshot: Vec<(TerminalId, Availability, bool)> = resting
                .iter()
                .map(|chat| (chat.id, chat.availability, chat.has_pane))
                .collect();
            let any_has_pane = resting.iter().any(|chat| chat.has_pane);
            let unreopenable_key = (recipient, exact);
            let already_unreopenable = self
                .0
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .unreopenable
                .get(&unreopenable_key)
                .is_some_and(|(seen, _)| *seen == snapshot);
            if already_unreopenable {
                self.notify_unreopenable_senders(
                    unreopenable_key,
                    &snapshot,
                    message,
                    any_has_pane,
                );
                return Ok(Delivered::Elsewhere);
            }
            let mut saw_retiring = false;
            let mut saw_busy = false;
            let mut saw_error = false;
            let mut saw_opens_differently = false;
            for chat in &resting {
                let now = super::now();
                let yields = chat
                    .held
                    .then(|| self.yields(chat.id, now))
                    .flatten()
                    .or_else(|| self.waits_for_usage(recipient, now));
                if let Some(until) = yields {
                    return Ok(Delivered::Yields(until));
                }
                if chat.availability == Availability::Retiring {
                    saw_retiring = true;
                    continue;
                }
                // Keep exact feedback pending, so the next pass retargets it
                // through the reopened conversation's lineage.
                match super::reopen_parked_status(host, chat.id, &chat.handle) {
                    Ok(super::ReopenParked::Reopened(..)) => {
                        self.0
                            .state
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .unreopenable
                            .remove(&unreopenable_key);
                        self.wake();
                        return Ok(Delivered::Failed);
                    }
                    Ok(super::ReopenParked::Busy) => {
                        saw_busy = true;
                    }
                    Ok(super::ReopenParked::Unavailable) => {
                        tracing::debug!(
                            message = %message.id,
                            session = %chat.id,
                            has_pane = chat.has_pane,
                            "resting conversation half cannot be reopened; trying next"
                        );
                    }
                    Err(error) => {
                        tracing::warn!(%error, message = %message.id, session = %chat.id, "cannot reopen a parked conversation for its message");
                        if error.contains(chat::protocol::codex::OPENS_DIFFERENTLY) {
                            saw_opens_differently = true;
                        }
                        saw_error = true;
                    }
                }
            }
            if saw_opens_differently
                && let Err(error) = tell_it_stays_shut(&self.0.registry, message, recipient)
            {
                tracing::warn!(%error, message = %message.id, "nobody was told that a parked conversation stays shut");
            }
            if saw_retiring || saw_busy || saw_error {
                return Ok(Delivered::Failed);
            }
            // Another resting half may simply be waiting on a usage limit; do
            // not tell the sender the conversation cannot reopen while one is.
            let any_limited = chats.iter().any(|chat| {
                matches!(
                    chat.availability,
                    Availability::Retiring | Availability::Parked
                ) && exact.is_none_or(|id| chat.id == id)
                    && lineages.get(&chat.id) == Some(&recipient)
                    && limits.contains_key(&chat.id)
            });
            if any_limited {
                return Ok(Delivered::Elsewhere);
            }
            tracing::info!(
                message = %message.id,
                recipient = %recipient,
                halves = resting.len(),
                "no resting conversation half can be reopened for message"
            );
            self.notify_unreopenable_senders(unreopenable_key, &snapshot, message, any_has_pane);
            return Ok(Delivered::Elsewhere);
        }
        Ok(if returned {
            Delivered::Failed
        } else {
            delivered
        })
    }

    fn prefer_target(&self, message: MessageId, session: TerminalId) {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .preferred_targets
            .insert(message, session);
    }

    fn preferred_target(&self, message: MessageId) -> Option<TerminalId> {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .preferred_targets
            .get(&message)
            .copied()
    }

    /// Records `(recipient, exact)` as unreopenable for `snapshot` and notifies
    /// every pending deliverable sender for it once without spinning.
    fn notify_unreopenable_senders(
        &self,
        key: (Lineage, Option<TerminalId>),
        snapshot: &[(TerminalId, Availability, bool)],
        head: &Message,
        any_has_pane: bool,
    ) {
        let (recipient, exact) = key;
        let waiting: Vec<Message> = if exact.is_some() {
            vec![head.clone()]
        } else {
            let mut list = self
                .0
                .registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .deliverable_to(recipient, super::now())
                .unwrap_or_default();
            if !list.iter().any(|item| item.id == head.id) {
                list.insert(0, head.clone());
            }
            list
        };
        let to_notify: Vec<Message> = {
            let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
            let entry = state
                .unreopenable
                .entry(key)
                .or_insert_with(|| (snapshot.to_vec(), BTreeSet::new()));
            if entry.0 != snapshot {
                entry.0 = snapshot.to_vec();
            }
            waiting
                .into_iter()
                .filter(|item| !entry.1.contains(&item.id))
                .collect()
        };
        let mut notified_any = false;
        let mut newly_recorded = Vec::new();
        for item in &to_notify {
            match tell_cannot_reopen(&self.0.registry, item, recipient, exact, any_has_pane) {
                Ok(inserted) => {
                    notified_any |= inserted;
                    newly_recorded.push(item.id);
                }
                Err(error) => {
                    tracing::warn!(%error, message = %item.id, "nobody was told that no resting conversation half can be reopened");
                }
            }
        }
        if !newly_recorded.is_empty() {
            let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
            let entry = state
                .unreopenable
                .entry(key)
                .or_insert_with(|| (snapshot.to_vec(), BTreeSet::new()));
            entry.1.extend(newly_recorded);
        }
        if notified_any {
            self.wake();
        }
    }

    /// Gives `message` to the turn its agent is at work on, if that takes it
    /// now. It waits otherwise: the turn taking messages again, or ending, is
    /// an edge.
    fn to_turn(
        &self,
        message: &Message,
        recipient: Lineage,
        chats: &[Conversation],
        lineages: &BTreeMap<TerminalId, Lineage>,
        limits: &BTreeMap<TerminalId, UsageLimit>,
        waits: Waits,
    ) -> Result<Delivered, String> {
        self.to_conversation(
            message,
            recipient,
            None,
            None,
            Some(chat::runtime::CourierEntry::Steer),
            chats,
            lineages,
            limits,
            waits,
        )
    }

    /// The oldest message for `recipient`, an agent cagents hosts whose inbox
    /// keeps an older one, that goes into the turn it is at work on.
    fn next_into_turn(
        &self,
        host: &SharedHost,
        recipient: Lineage,
    ) -> Result<Option<Message>, String> {
        let registry = self.0.registry.lock().unwrap_or_else(|p| p.into_inner());
        let Some(agent) = registry.lineage_agent(recipient)? else {
            return Ok(None);
        };
        let Some(crate::agent_execution::HostedSession::Chat(session)) = &agent.session else {
            return Ok(None);
        };
        let running = registry
            .unfinished_agent_runs(agent.id)?
            .iter()
            .any(goes_on);
        let mut next = None;
        for waiting in registry.deliverable_to(recipient, super::now())? {
            if !waiting.from.is_cagents() && !waits_for_inbox(&registry, recipient, &waiting)? {
                next = Some(waiting);
                break;
            }
        }
        drop(registry);
        Ok(next.filter(|_| takes_into_turn(host, session, running)))
    }

    /// Gives `message`, with every other message waiting for its recipient,
    /// to a conversation of that recipient: as a prompt to one that is idle
    /// and holds nothing the person queued, which goes first, or steered into
    /// the running turn of one whose agent takes messages mid-turn. An idle
    /// conversation is preferred, so a lineage with both starts no steer.
    /// `only` names the one way that will do, as for a message that becomes a
    /// run unless the turn takes it. The conversation's answer is waited for as `waits` says, and taken
    /// later after that; see [`Self::hand_over`].
    #[allow(clippy::too_many_arguments)]
    fn to_conversation(
        &self,
        message: &Message,
        recipient: crate::agent_execution::Lineage,
        exact: Option<TerminalId>,
        preferred: Option<TerminalId>,
        only: Option<chat::runtime::CourierEntry>,
        chats: &[Conversation],
        lineages: &BTreeMap<TerminalId, crate::agent_execution::Lineage>,
        limits: &BTreeMap<TerminalId, UsageLimit>,
        waits: Waits,
    ) -> Result<Delivered, String> {
        // Feedback for one session is given in the person's own words, with
        // no frame that says so, and a run answers its own prompt alone.
        let after_run = exact.is_some() && self.has_run(recipient)?;
        let Some((chat, entry)) = chats
            .iter()
            .filter(|chat| {
                chat.availability == Availability::Running
                    && exact.is_none_or(|id| chat.id == id)
                    && lineages.get(&chat.id) == Some(&recipient)
                    && !limits.contains_key(&chat.id)
            })
            .filter_map(|chat| Some((chat, chat.handle.courier_entry()?)))
            .filter(|(_, entry)| only.is_none_or(|only| only == *entry))
            .filter(|(_, entry)| !after_run || *entry != chat::runtime::CourierEntry::Steer)
            // A window holds what the person wrote for the next turn of a
            // held one; that turn is theirs to start, after which the
            // messages go.
            .filter(|(chat, entry)| !(chat.held && *entry == chat::runtime::CourierEntry::Steer))
            // What cagents itself says waits for the turn to end, and for a
            // conversation that shows it as cagents' and not the person's.
            .filter(|(chat, entry)| {
                !message.from.is_cagents()
                    || (*entry != chat::runtime::CourierEntry::Steer
                        && chat.handle.accepts_cagents_frames())
            })
            .min_by_key(|(chat, entry)| {
                (
                    preferred.is_some_and(|target| chat.id != target),
                    *entry == chat::runtime::CourierEntry::Steer,
                    chat.preference_key(preferred),
                )
            })
        else {
            return Ok(Delivered::Elsewhere);
        };
        let now = super::now();
        // Where cagents' own request to go on waits for them, so does this,
        // also while no window says that it holds them, as just after a move:
        // the turn it began would come instead of that request.
        let yields = chat
            .held
            .then(|| self.yields(chat.id, now))
            .flatten()
            .or_else(|| self.continuations().giving_way(recipient, now))
            .or_else(|| self.waits_for_usage(recipient, now))
            .or_else(|| {
                (entry == chat::runtime::CourierEntry::Steer)
                    .then(|| self.reads_inbox_until(recipient, now))
                    .flatten()
            });
        if let Some(until) = yields {
            tracing::debug!(message = %message.id, session = %chat.id, "messages wait for what goes before them");
            return Ok(Delivered::Yields(until));
        }
        if let Some(host) = self.0.host.upgrade()
            && stays_unsaid(&host, &self.0.registry, message, recipient, chat.id)?
        {
            return Ok(Delivered::Taken);
        }
        let together;
        let messages = if exact.is_some() {
            std::slice::from_ref(message)
        } else {
            together = self.together(
                message,
                recipient,
                entry,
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

    /// Until when messages for `recipient` wait at most for its conversation
    /// to go on with the turn a usage limit stopped. One they began would come
    /// instead of it, and be refused while the account is still out.
    fn waits_for_usage(&self, recipient: Lineage, now: u64) -> Option<u64> {
        let registry = self.0.registry.lock().unwrap_or_else(|p| p.into_inner());
        super::continuation::waits_for_usage_until(&registry, recipient, now)
    }

    /// Until when, in milliseconds since the epoch, `session`, idle while a
    /// window holds the person's follow-ups for it, still waits for that
    /// window to send them; `None` once it has waited [`PERSON_FIRST`], so a
    /// window that cannot send them holds no message back for longer.
    pub(super) fn yields(&self, session: TerminalId, now: u64) -> Option<u64> {
        let mut yielding = self.0.yielding.lock().unwrap_or_else(|p| p.into_inner());
        let until = yielding
            .entry(session)
            .or_insert(now)
            .saturating_add(PERSON_FIRST.as_millis() as u64);
        (now < until).then_some(until)
    }

    /// Notes that `reader` looked in its inbox at `now`.
    fn note_reader(&self, reader: Lineage, now: u64) {
        let mut readers = self.0.readers.lock().unwrap_or_else(|p| p.into_inner());
        readers.retain(|_, looked| now < looked.saturating_add(READS_ITS_INBOX.as_millis() as u64));
        readers.insert(reader, now);
    }

    /// Until when `recipient`, which looked in its inbox just before `now`,
    /// may look again and find a message there.
    fn reads_inbox_until(&self, recipient: Lineage, now: u64) -> Option<u64> {
        let readers = self.0.readers.lock().unwrap_or_else(|p| p.into_inner());
        let until = readers
            .get(&recipient)?
            .saturating_add(READS_ITS_INBOX.as_millis() as u64);
        (now < until).then_some(until)
    }

    /// Whether a run of `recipient`'s agent goes on.
    fn has_run(&self, recipient: Lineage) -> Result<bool, String> {
        let registry = self.0.registry.lock().unwrap_or_else(|p| p.into_inner());
        let Some(agent) = registry.agent_of_lineage(recipient)? else {
            return Ok(false);
        };
        Ok(registry
            .unfinished_agent_runs(agent.id)?
            .iter()
            .any(goes_on))
    }

    /// The messages the prompt that gives `message` to its conversation
    /// carries: every one deliverable to its recipient, oldest first, up to
    /// the size of one prompt. An agent cagents hosts takes messages as runs,
    /// one each, so one that is given this one to start a turn with takes it
    /// alone; a turn it is at work on takes all but those that wait in its
    /// inbox. Those cagents itself sent go in a prompt of their own, which
    /// shows as cagents' and not as anyone else's.
    fn together(
        &self,
        message: &Message,
        recipient: crate::agent_execution::Lineage,
        entry: chat::runtime::CourierEntry,
        now: u64,
        accepts_evidence: bool,
    ) -> Result<Vec<Message>, String> {
        let registry = self.0.registry.lock().unwrap_or_else(|p| p.into_inner());
        let managed = match registry.lineage_agent(recipient)? {
            Some(agent) => registry.takes_messages_as_runs(&agent)?.then_some(agent),
            None => None,
        };
        if managed.is_some() && entry == chat::runtime::CourierEntry::Prompt {
            return Ok(vec![message.clone()]);
        }
        let mut waiting = registry.deliverable_to(recipient, now)?;
        waiting.retain(|waiting| waiting.from.is_cagents() == message.from.is_cagents());
        if let Some(agent) = managed
            && !registry.unfinished_agent_runs(agent.id)?.is_empty()
        {
            let mut joins = Vec::with_capacity(waiting.len());
            for waiting in waiting {
                if waiting.id == message.id || !waits_for_inbox(&registry, recipient, &waiting)? {
                    joins.push(waiting);
                }
            }
            waiting = joins;
        }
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

    /// Claims `messages` for `session` as `PreDispatch` (32B) before
    /// promoting to `DispatchedLocal` (33B) or `DispatchedRetained` (49B)
    /// right before prompting, so that an inbox read racing the prompt cannot
    /// return them too, and releases the claim if the conversation refuses the
    /// prompt. A prompt the conversation took but did not acknowledge in time
    /// may still run, so its messages stay delivered while the courier waits
    /// for an answer. On daemon restart, any 32B `PreDispatch` claim (both
    /// ordinary and exact-recipient) is replayed, a 49B `DispatchedRetained`
    /// claim is replayed only while that exact `takes_once` helper instance is
    /// alive, and a 33B `DispatchedLocal` or dead-helper claim stays settled.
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
        let (mut claimed, work) = {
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
        torture_fault::hit(torture_fault::MAILBOX_AFTER_CLAIM_BEFORE_PROVIDER);
        let target = match handle.surviving_once_actor() {
            Some(actor_instance) => DispatchTarget::Retained(actor_instance),
            None => DispatchTarget::Irrevocable,
        };
        let dispatched = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .mark_claim_dispatched(&mut claimed, target);
        match dispatched {
            Ok(still_claimed) if still_claimed.is_empty() => {
                work.finish(false);
                return Ok((HandOver::Taken, false));
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(
                    %error,
                    %session,
                    "cannot mark courier claim dispatched before prompting"
                );
                work.finish(false);
                self.settle_claim(ClaimSettlement {
                    claim: claimed,
                    outcome: ClaimOutcome::ReturnPending,
                });
                return Ok((HandOver::Retry, false));
            }
        }
        if let Some(host) = self.0.host.upgrade() {
            let did = if raw_user_message
                && messages
                    .iter()
                    .any(|message| message.body.trim_start().starts_with('/'))
            {
                crate::host::model::Did::Allowed
            } else {
                crate::host::model::Did::Wrote
            };
            if let Err(error) = note_kept_chat_use(&host, registry, session, did) {
                work.finish(false);
                self.settle_claim(ClaimSettlement {
                    claim: claimed,
                    outcome: ClaimOutcome::ReturnPending,
                });
                return Err(error);
            }
        }
        let subject = claimed.ids.contains(&subject);
        let given = messages
            .iter()
            .filter(|message| claimed.ids.contains(&message.id));
        let names = claimed.ids.iter().map(name).collect();
        let wait = waits.of(entry);
        let began = Instant::now();
        let begun = match &self.0.frames {
            _ if raw_user_message => handle
                .begin_courier_prompt(messages[0].body.clone(), entry, None, names, wait)
                .map(|answer| (answer, None)),
            Some(frames) if handle.accepts_mailbox_evidence() => begin_recorded(
                frames,
                &self.0.seal,
                session,
                handle,
                entry,
                FramedPrompt::batch(given, now),
                names,
                wait,
            ),
            _ => {
                let text = self.0.seal.seal_all(given, now);
                handle
                    .begin_courier_prompt(text, entry, None, names, wait)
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
                    |claimed| already_has(handle, claimed),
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
        let handed = answered(
            outcome,
            &self.0.registry,
            Some(self),
            claimed,
            |claimed| already_has(handle, claimed),
            || refusal_waits(handle, entry),
        );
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
                let handle = || {
                    host.upgrade()
                        .and_then(|host| host.chat_presentation().handle(session))
                };
                let settled = answered(
                    outcome,
                    &registry,
                    courier.as_ref(),
                    claimed,
                    |claimed| {
                        handle().map_or_else(Vec::new, |handle| already_has(&handle, claimed))
                    },
                    // A conversation gone meanwhile takes nothing more;
                    // the courier finds the lineage's next.
                    || handle().is_none_or(|handle| refusal_waits(&handle, entry)),
                );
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

#[derive(Default)]
struct RetainedSendRecovery {
    deferred: bool,
    /// A helper is still deciding about a prompt.
    undecided: bool,
    deferred_taking_up: bool,
    returned_unsent: bool,
    announced: bool,
}

/// Native chats whose retained helper is still being adopted by
/// `taking_up::again`.
fn returning_native_chats(host: &SharedHost) -> BTreeSet<TerminalId> {
    host.lifecycle()
        .taking_up()
        .still_returning(host)
        .into_iter()
        .filter(|(kind, _)| *kind == crate::daemon::holder_registry::Kind::Native)
        .map(|(_, id)| id)
        .collect()
}

/// Phase 2 of surviving 49-byte `DispatchedRetained` recovery: queries each
/// live `(session, actor_instance)` via `query_names` (returning
/// `(taken, pending)`) outside `registry.lock()` and atomically settles taken
/// rows as `delivered` (`delivery_claim = NULL`, never bouncing through
/// `pending`), defers in-flight `pending` rows untouched in SQLite until they
/// settle, and resets untaken rows to `pending`.
///
/// Transient query failures leave those rows untouched in SQLite and report
/// `deferred = true` so `recover_at` reschedules at `RETRY`.
fn resolve_live_retained_claims(
    registry: &SharedRegistry,
    candidates: Vec<LiveRetainedClaim>,
    mut query_names: impl FnMut(
        TerminalId,
        uuid::Uuid,
        &[String],
    ) -> Result<(Vec<String>, Vec<String>), String>,
) -> Result<(bool, bool), AcceptanceError> {
    if candidates.is_empty() {
        return Ok((false, false));
    }
    let mut by_actor: BTreeMap<(TerminalId, uuid::Uuid), Vec<LiveRetainedClaim>> = BTreeMap::new();
    for entry in candidates {
        by_actor
            .entry((entry.session, entry.actor_instance))
            .or_default()
            .push(entry);
    }
    let mut taken = Vec::new();
    let mut untaken = Vec::new();
    let mut deferred = false;
    for ((session, instance), group) in by_actor {
        let names: Vec<String> = group.iter().map(|entry| name(&entry.id)).collect();
        match query_names(session, instance, &names) {
            Ok((taken_names, pending_names)) => {
                let taken_set: BTreeSet<String> = taken_names.into_iter().collect();
                let pending_set: BTreeSet<String> = pending_names.into_iter().collect();
                for entry in group {
                    let key = name(&entry.id);
                    if taken_set.contains(&key) {
                        taken.push(entry);
                    } else if pending_set.contains(&key) {
                        deferred = true;
                    } else {
                        untaken.push(entry);
                    }
                }
            }
            Err(error) => {
                tracing::debug!(
                    %error,
                    %session,
                    %instance,
                    "deferring surviving retained claim recovery until helper responds"
                );
                deferred = true;
            }
        }
    }
    if taken.is_empty() && untaken.is_empty() {
        return Ok((deferred, false));
    }
    let returned_pending = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .settle_live_retained_claims(&taken, &untaken)?;
    Ok((deferred, returned_pending))
}

/// What a conversation remembers a message by, which another daemon gives it
/// again under the same name.
fn name(message: &MessageId) -> String {
    format!("message:{message}")
}

/// The messages of `claimed` that the conversation took from a daemon that
/// stopped before it noted so.
fn already_has(handle: &chat::runtime::Handle, claimed: &ConversationClaim) -> Vec<MessageId> {
    let names: Vec<String> = claimed.ids.iter().map(name).collect();
    match handle.already_taken(&names) {
        Ok(taken) => claimed
            .ids
            .iter()
            .copied()
            .filter(|id| taken.contains(&name(id)))
            .collect(),
        Err(error) => {
            // They go back, and the next hand-over asks again.
            tracing::warn!(%error, session = %claimed.session, "cannot ask a conversation which messages it has");
            Vec::new()
        }
    }
}

/// Settles a hand-over by the conversation's answer to it. Only an explicit
/// refusal allows immediate redelivery. `has` says which messages it had
/// already, when it refuses them for that. `waits` says whether an edge will
/// report when the conversation may take the messages.
fn answered(
    outcome: Result<(), Rejection>,
    registry: &SharedRegistry,
    courier: Option<&Handle>,
    claimed: ConversationClaim,
    has: impl FnOnce(&ConversationClaim) -> Vec<MessageId>,
    waits: impl FnOnce() -> bool,
) -> HandOver {
    let session = claimed.session;
    let settle = |settlement: ClaimSettlement| {
        if let Some(courier) = courier {
            return courier.settle_claim(settlement);
        }
        let result = settlement.write(&mut registry.lock().unwrap_or_else(|p| p.into_inner()));
        if let Err(error) = &result {
            tracing::warn!(%error, %session, "cannot settle a courier claim during shutdown");
        }
        result.is_ok()
    };
    let mut only_had_some = false;
    let claimed = if matches!(&outcome, Err(Rejection::Refused(error)) if error == chat::runtime::ALREADY_TAKEN)
    {
        let had = has(&claimed);
        let (had, others) = claimed.partition(&had);
        if !had.ids.is_empty() {
            tracing::info!(messages = had.ids.len(), %session, "conversation already had messages");
            settle(ClaimSettlement {
                claim: had,
                outcome: ClaimOutcome::KeepDelivered,
            });
            if others.ids.is_empty() {
                return HandOver::Given;
            }
            only_had_some = true;
        }
        others
    } else {
        claimed
    };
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
    let written = settle(settlement);
    match outcome {
        Ok(()) => HandOver::Given,
        Err(Rejection::Unacknowledged(_)) => HandOver::Unconfirmed,
        Err(Rejection::Refused(_)) => {
            if written
                && only_had_some
                && let Some(courier) = courier
            {
                // It has nothing against the others, so they go at once.
                courier.wake();
                HandOver::Waits
            } else if !written || waits() {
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
    has_pane: bool,
    active_at: Option<u64>,
    succession_rank: usize,
}

impl Conversation {
    fn preference_key(
        &self,
        preferred: Option<TerminalId>,
    ) -> (
        bool,
        bool,
        usize,
        std::cmp::Reverse<Option<u64>>,
        TerminalId,
    ) {
        (
            preferred != Some(self.id),
            !self.has_pane,
            self.succession_rank,
            std::cmp::Reverse(self.active_at),
            self.id,
        )
    }
}

fn preferred_live_by_lineage(
    host: &SharedHost,
    registry: &crate::host::model::Registry,
    live: &[directory::Live],
    lineages: &BTreeMap<TerminalId, Lineage>,
) -> BTreeMap<Lineage, TerminalId> {
    let mut by_lineage: BTreeMap<Lineage, Vec<&directory::Live>> = BTreeMap::new();
    for entry in live {
        let lineage = lineages
            .get(&entry.id)
            .copied()
            .unwrap_or(Lineage(entry.id));
        by_lineage.entry(lineage).or_default().push(entry);
    }
    let mut preferred = BTreeMap::new();
    for (lineage, entries) in by_lineage {
        if entries.len() <= 1 {
            if let Some(only) = entries.first() {
                preferred.insert(lineage, only.id);
            }
            continue;
        }
        let succession = registry.lineage_succession(lineage).unwrap_or_default();
        if let Some(best) = entries
            .into_iter()
            .min_by_key(|entry| live_member_order(host, registry, entry, None, &succession))
        {
            preferred.insert(lineage, best.id);
        }
    }
    preferred
}

/// Live sessions eligible to keep or receive retargeted exact feedback.
/// Excludes stale pane-less parked chats when the same lineage already has a
/// preferred active or paned half, so stranded feedback moves to the open half.
fn retarget_live_sessions(
    host: &SharedHost,
    registry: &crate::host::model::Registry,
    live: &[directory::Live],
    lineages: &BTreeMap<TerminalId, Lineage>,
    preferred: &BTreeMap<Lineage, TerminalId>,
) -> BTreeMap<TerminalId, Lineage> {
    let mut kept = BTreeMap::new();
    for entry in live {
        let lineage = lineages
            .get(&entry.id)
            .copied()
            .unwrap_or(Lineage(entry.id));
        let stale_paneless_parked = entry.surface
            == crate::agent_execution::directory::Surface::Chat
            && host.chat_presentation().availability(entry.id) == Availability::Parked
            && preferred
                .get(&lineage)
                .is_some_and(|best| *best != entry.id)
            && registry
                .chat_pane_descriptor(entry.id)
                .ok()
                .flatten()
                .is_none();
        if !stale_paneless_parked {
            kept.insert(entry.id, lineage);
        }
    }
    kept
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
    /// Something goes before it in its conversation until then at most: what
    /// the person lined up there, or the turn a usage limit stopped.
    Yields(u64),
    /// An agent's run took it or will, or no conversation can take it now;
    /// a change that lets one take it wakes the courier.
    Elsewhere,
    /// Handing it over failed in a way nothing reports, so the courier tries
    /// again after [`RETRY`].
    Failed,
}

#[cfg(test)]
mod tests;
