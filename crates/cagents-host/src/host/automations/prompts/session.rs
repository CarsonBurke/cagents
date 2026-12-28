//! What answering prompts reads from the sessions here, and does to them:
//! which prompts wait, what an automation is told about one, whether the
//! person wrote since, and giving its answer. It doesn't matter here which
//! automation decides, or how it came to its answer.

use super::{
    ANSWER_DELIVERY_MS, By, failed, handle, keep_settled,
    ledger::Key,
    now, superseded, withdrawn,
    written::{Known, Look, Mark, Shown, Since},
};
use crate::{
    agent_execution::{Lineage, Origin, mailbox},
    automations::prompts::{self as shared, Decision, Outcome},
    chat::{self, asked::Asked},
    host::{agent_execution, state::SharedHost},
    model::TerminalId,
};

/// Whether a session can be waiting on prompts someone may answer.
pub(super) fn answerable(handle: &chat::runtime::Handle) -> bool {
    !handle.is_completed() && !handle.is_read_only_history() && !handle.is_close_only()
}

/// Live answerable sessions that currently show waiting prompts, read outside
/// both host and registry locks.
pub(in crate::host::automations) fn waiting_prompts(
    host: &SharedHost,
) -> Vec<(TerminalId, std::path::PathBuf, Vec<chat::Request>)> {
    // Read the actors outside the host lock: an actor publishing an update
    // takes it.
    let candidates: Vec<(TerminalId, std::path::PathBuf, chat::runtime::Handle)> = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        state
            .chats
            .iter()
            .filter(|(_, record)| answerable(&record.handle()))
            .map(|(session, record)| {
                (
                    *session,
                    record.session().launch.recipe.working_directory.clone(),
                    record.handle(),
                )
            })
            .collect()
    };
    candidates
        .into_iter()
        .filter_map(|(session, directory, handle)| {
            let requests = handle.requests();
            (!requests.is_empty()).then_some((session, directory, requests))
        })
        .collect()
}

/// Why the automation can't be told about a prompt.
#[derive(Debug)]
pub(super) enum Undescribed {
    /// Its session closed, or nothing says what it is.
    Gone(String),
    /// Its session's latest messages, or what the daemon keeps about it,
    /// can't be read now. The automation isn't asked to decide on older
    /// messages, or on none.
    Unread(String),
    /// Its conversation holds nothing any more of what the automation was
    /// shown before, as after it began anew.
    MovedOn(String),
}

/// The conversation with its newest messages, wherever a reader has moved
/// to. It fails while none of them are loaded.
fn newest(handle: &chat::runtime::Handle) -> Result<chat::Snapshot, String> {
    let snapshot = handle.newest().map_err(|failure| failure.message)?;
    if snapshot.history_loading && snapshot.items.is_empty() {
        return Err("The conversation is still loading".into());
    }
    Ok(snapshot)
}

/// The messages last sent to `session` with `cagents send`, and those the
/// person wrote for it about its work elsewhere, each oldest first.
fn mail(
    registry: &agent_execution::SharedRegistry,
    session: TerminalId,
) -> Result<(Vec<mailbox::Message>, Vec<Mark>), String> {
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    let lineage = registry
        .session_lineage(session)?
        .unwrap_or(Lineage(session));
    let recent = mailbox::Inbox {
        all: true,
        replies_to: None,
    };
    let mut mail = registry.peek_session_messages(Some(lineage), Some(session), &recent)?;
    let feedback = registry.exact_user_messages(lineage, session)?;
    // What cagents says of its own accord, such as that a run ended, is
    // nobody's word.
    mail.retain(|message| {
        !message.from.is_cagents() && !feedback.iter().any(|(own, _)| own.id == message.id)
    });
    let feedback = feedback
        .iter()
        .map(|(message, given_ms)| Mark::feedback(message, *given_ms))
        .collect();
    Ok((mail, feedback))
}

/// What the daemon knows of what was sent to `session`, whose conversation is
/// `chat`'s, besides its [`mail`].
fn known(
    host: &SharedHost,
    session: TerminalId,
    provider: crate::agent::Provider,
    chat: &chat::runtime::Handle,
    (mail, feedback): (Vec<mailbox::Message>, Vec<Mark>),
) -> Result<Known, String> {
    let answering = handle(host);
    Ok(Known {
        provider,
        marks: answering
            .as_ref()
            .map(|answering| answering.marks().of(session))
            .unwrap_or_default(),
        feedback,
        mail,
        marking_since_ms: answering.map_or(u64::MAX, |answering| answering.0.started_ms),
        turn_ms: chat.latest().started_at,
        now_ms: now()?,
    })
}

/// What was written in `session`, or taken back, since an automation was
/// `shown` it. Nothing once `request` is settled or the session closed: the
/// answer is refused then, for that reason.
pub(super) fn wrote_since(
    host: &SharedHost,
    registry: &agent_execution::SharedRegistry,
    session: TerminalId,
    request: &str,
    shown: &Shown,
) -> Result<Since, String> {
    let found = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .chats
        .get(&session)
        .map(|record| (record.session().launch.provider, record.handle()));
    let Some((provider, handle)) = found else {
        return Ok(Since::Nothing);
    };
    let mail = mail(registry, session)?;
    let snapshot = newest(&handle)?;
    let waits = |requests: &[chat::Request]| requests.iter().any(|waiting| waiting.id == request);
    if !waits(&snapshot.requests) {
        // The session takes the answer only while it shows the prompt. One
        // that shows it, though its conversation doesn't, can't be told to
        // hold nothing new.
        return if waits(&handle.requests()) {
            Err("The conversation and its session differ on what waits".into())
        } else {
            Ok(Since::Nothing)
        };
    }
    let known = known(host, session, provider, &handle, mail)?;
    Look::new(&snapshot, known, shown.own(), Some(shown)).since(&snapshot.items, shown)
}

/// What the automation is told about `request`, which `session` waits on, and
/// what it is shown of the session. `before` is what it was shown before for
/// the same prompt, when it decides it again.
pub(super) fn context(
    host: &SharedHost,
    registry: &agent_execution::SharedRegistry,
    session: TerminalId,
    request: &chat::Request,
    before: Option<&Shown>,
    reference: String,
) -> Result<(shared::PromptContext, Shown), Undescribed> {
    let (hosted, handle) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let record = state
            .chats
            .get(&session)
            .ok_or_else(|| Undescribed::Gone("The session closed before it was answered".into()))?;
        (record.session().clone(), record.handle())
    };
    let launch = &hosted.launch;
    let mail = mail(registry, session).map_err(Undescribed::Unread)?;
    let snapshot = newest(&handle).map_err(Undescribed::Unread)?;
    let conversation = snapshot.session_id.as_deref();
    let (since, task) = {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        // What can't be told to be the person's isn't given as theirs.
        let since = registry
            .person_writes_after(session, conversation)
            .map_err(Undescribed::Unread)?;
        // Another agent's task is context, since that agent may be wrong,
        // and so is an automation's.
        let task = match registry
            .agent_for_session(session)
            .map_err(Undescribed::Unread)?
        {
            Some(agent) if !matches!(agent.origin, Origin::User | Origin::Browser) => registry
                .first_agent_prompt(agent.id)
                .map_err(Undescribed::Unread)?
                .map(|text| shared::Task {
                    text,
                    by_automation: matches!(agent.origin, Origin::Automation { .. }),
                }),
            _ => None,
        };
        (since, task)
    };
    let asked = match since {
        Some(since) => handle
            .asked(since)
            .map_err(|failure| Undescribed::Unread(failure.message))?
            // A chat's helper from before an update can't say, so only what
            // its newest window holds is known.
            .unwrap_or_else(|| Asked::in_window(&snapshot.items, snapshot.has_earlier, since)),
        None => Asked::default(),
    };
    let known =
        known(host, session, launch.provider, &handle, mail).map_err(Undescribed::Unread)?;
    let (person, others, shown) = {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let (opened, wrote) = (asked.opening, !asked.messages.is_empty());
        let (asked, unclear) = if since == Some(0) {
            registry
                .without_agents_prompts(asked)
                .map_err(Undescribed::Unread)?
        } else {
            (asked, false)
        };
        // In a copy of a conversation that an agent was told to begin, nothing
        // without a name is known to be the person's.
        let copied = opened && wrote && asked.messages.is_empty();
        let mut look = Look::new(&snapshot, known, since.is_some() && !copied, before);
        if unclear {
            look.passed_over_words();
        }
        if since == Some(0) && !opened {
            look.leave_out(|message| registry.whose(message))
                .map_err(Undescribed::Unread)?;
        }
        look.show(&snapshot.items, asked, before)
            .map_err(Undescribed::MovedOn)?
    };
    let described = shared::PromptContext {
        device: None,
        reference,
        request: shared::without_secrets(request),
        provider: launch.provider,
        off: crate::host::chat::off_notice(host, &hosted),
        directory: launch.recipe.working_directory.clone(),
        transcript: shared::excerpt(&snapshot.items),
        permission_mode: snapshot.permission_mode,
        // The opening message's short form is a title and no more.
        title: snapshot.title.or_else(|| {
            let opening = snapshot.opening_title.as_ref()?;
            Some(opening.text().to_owned())
        }),
        person,
        person_unclear: shown.hold().is_some(),
        task,
        mail: others,
    };
    Ok((described, shown))
}

/// Sends the automation's answer to `session`'s actor, which applies it only
/// while the prompt it decided still waits.
fn answer_session(
    host: &SharedHost,
    session: TerminalId,
    review: chat::ReviewedAnswer,
) -> Result<(), chat::runtime::Rejection> {
    use chat::runtime::Rejection;

    // Reserve the exact attachment while the daemon still admits work. The
    // retained reservation does not cross the socket. Local actors take a
    // bounded queue entry here. Neither path waits for its acknowledgment.
    let gate = crate::host::client::control_gate(host);
    let unavailable =
        || Rejection::Refused("The daemon stopped accepting work before it could answer".into());
    let admission = gate.try_shared().ok_or_else(unavailable)?;
    if crate::host::client::ensure_control_open(host).is_err()
        || agent_execution::mailbox::refuses_for_update(host)
    {
        return Err(unavailable());
    }
    let handle = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .chats
        .get(&session)
        .map(|record| record.handle())
        .ok_or_else(|| Rejection::Refused(chat::REVIEW_SUPERSEDED.into()))?;
    // A deferral only adds a note, so it doesn't count as resumed work.
    let gives_work = review.answer.is_some();
    let work = gives_work.then(|| agent_execution::begin_work(host, session, &handle));
    let delivery = handle.prepare_reviewed(review);
    drop(admission);
    let result = delivery.and_then(|send| send());
    if let Some(work) = work {
        work.finish(!matches!(result, Err(Rejection::Refused(_))));
    }
    result
}

/// Says in the session of `decision` that `expected`, which nothing could
/// decide, is left for the person, and why, while it still waits. A session
/// that can't take the note loses only the note.
pub(super) fn say(host: &SharedHost, expected: chat::Request, decision: &Decision, name: &str) {
    let Some(sent) = chat::now_ms() else {
        return;
    };
    let said = answer_session(
        host,
        decision.session,
        chat::ReviewedAnswer {
            expected,
            answer: None,
            declines: false,
            note: shared::note(decision, name),
            expires_at_ms: sent.saturating_add(ANSWER_DELIVERY_MS),
        },
    );
    if let Err(error) = said {
        let error = String::from(error);
        tracing::debug!(%error, session = %decision.session, "a session wasn't told that its prompt couldn't be decided");
    }
}

/// A prompt the store keeps as settled, so that no automation takes it up
/// again, also after a restart. Only recording that makes one.
pub(super) struct Kept {
    key: Key,
    expected: chat::Request,
}

impl Kept {
    pub(super) fn record(
        registry: &agent_execution::SharedRegistry,
        key: &Key,
        expected: &chat::Request,
        now: u64,
    ) -> Result<Self, String> {
        let prompt = (key.clone(), expected.clone());
        keep_settled(registry, std::slice::from_ref(&prompt), now)?;
        let (key, expected) = prompt;
        Ok(Self { key, expected })
    }

    pub(super) fn key(&self) -> &Key {
        &self.key
    }

    pub(super) fn expected(&self) -> &chat::Request {
        &self.expected
    }
}

/// Gives the session of the prompt `kept` the `answer` that `decision` came
/// to, by the automation called `name`, or only its note without one. Returns
/// the decision as it ended, and whether the session refused it so that the
/// prompt is left for the person, which its session is still to say.
///
/// Two things have to hold before an answer is given, whoever decided it:
/// - The prompt is recorded as settled. Otherwise a daemon that restarts just
///   after the answer could have it decided again. [`Kept`] is the proof.
/// - The automation is still on, and answering isn't turned off for the
///   session. `still_on` says so, asked here right before the send. An answer
///   it stops is withdrawn.
///
/// No lock is held over the send, so a switch acknowledged before that check
/// stops the answer and one that lands during the send can't. That answer
/// lands within [`ANSWER_DELIVERY_MS`] or is refused by the session.
pub(super) fn give(
    host: &SharedHost,
    kept: Kept,
    still_on: impl FnOnce(&Key) -> bool,
    answer: Option<chat::Command>,
    decision: Decision,
    name: &str,
) -> (Decision, bool) {
    let Kept { key, expected } = &kept;
    let by = By::decided(&decision);
    if !still_on(key) {
        return (withdrawn(key, expected, by, decision.at_ms), false);
    }
    let Some(sent) = chat::now_ms() else {
        let error = "The system clock is outside the supported range";
        return (failed(key, expected, error, by, decision.at_ms), false);
    };
    let result = answer_session(
        host,
        key.0,
        chat::ReviewedAnswer {
            expected: expected.clone(),
            answer,
            declines: decision.outcome == Outcome::Denied,
            note: shared::note(&decision, name),
            // Well inside the wait for the session's reply, so an answer
            // it gives up on is refused rather than applied later.
            expires_at_ms: sent.saturating_add(ANSWER_DELIVERY_MS),
        },
    );
    let at = decision.at_ms;
    // One that went unconfirmed may still have left its own note.
    let refused = matches!(result, Err(chat::runtime::Rejection::Refused(_)));
    let decision = match result {
        Ok(()) => decision,
        Err(chat::runtime::Rejection::Refused(reason)) if reason == chat::REVIEW_SUPERSEDED => {
            superseded(key, expected, by, at)
        }
        Err(chat::runtime::Rejection::Refused(reason))
            if reason == chat::REVIEW_DECLINES_OTHERWISE =>
        {
            // Its reason argues for the other answer, so neither is
            // given in its name.
            failed(
                key,
                expected,
                "Its answer would do the opposite of what it decided",
                by,
                at,
            )
        }
        Err(chat::runtime::Rejection::Refused(reason)) if reason == chat::REVIEW_LATE => failed(
            key,
            expected,
            "The session didn't take the answer in time",
            by,
            at,
        ),
        Err(chat::runtime::Rejection::Refused(reason)) if reason == chat::REVIEW_LASTING => failed(
            key,
            expected,
            "It chose a lasting permission, which only you can give",
            by,
            at,
        ),
        Err(chat::runtime::Rejection::Refused(reason)) if reason == chat::PERSON_ONLY => {
            failed(key, expected, "Only you can answer this", by, at)
        }
        Err(chat::runtime::Rejection::Unacknowledged(error)) => {
            // Its answer expired before the wait for the reply ended, so
            // the session all but surely refused it: the prompt is the
            // person's. Had it landed, its note says so.
            tracing::warn!(%error, session = %key.0, "an automation's answer to a prompt is unconfirmed");
            failed(
                key,
                expected,
                "The session didn't confirm the answer in time, so the prompt was left for you",
                by,
                at,
            )
        }
        Err(error) => {
            let error = String::from(error);
            tracing::warn!(%error, session = %key.0, "an automation could not answer a prompt");
            failed(key, expected, &error, by, at)
        }
    };
    let left = refused && decision.outcome == Outcome::Failed;
    (decision, left)
}
