//! The device's side of answering its prompts with a linked computer's
//! automations; see [`crate::automations::prompts::remote`].
//!
//! It offers only the prompts no automation here answers, and holds a
//! decision to what one here is held to: the prompt must still wait,
//! unchanged, in a session answering isn't turned off for, and the answer
//! must be one an automation may give.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{
        Mutex, MutexGuard,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use uuid::Uuid;

use super::{
    By, IDLE_RECHECK, Key, NOT_ACCEPTING, Places, SETTLED_RETENTION_MS, agent_execution,
    answers_prompts, chat, context, decision, keep_settled, route, send, shared, waiting,
};
use crate::{
    automations::prompts::{
        Decision, Outcome,
        remote::{Answer, Answered, Decider, Offer, Reply, Request, Waiting, digest},
    },
    device_trust::RELAY_WATCH,
    host::{
        agent_execution::mailbox::{self, relay::relaying},
        device_trust as trust,
        state::{ClientId, SharedHost},
        wake::Wake,
    },
    model::TerminalId,
    terminal_ipc::{MAX_FRAME_BYTES, ProtocolError, ProtocolErrorCode},
};

/// How much one answer to a watch carries, leaving the rest of a frame for
/// its envelope. Prompts past it are given once others are answered.
const WATCH_BYTES: usize = MAX_FRAME_BYTES / 2;
/// How many answers are remembered, for one sent again. They are lost when
/// the daemon restarts, so one whose reply was lost with it is told the prompt
/// was already answered.
const REMEMBERED: usize = 256;
const NAME_CHARS: usize = 128;
/// How long after a watch ends its computer still counts as deciding: longer
/// than it takes to ask again.
const WATCH_GAP: Duration = Duration::from_secs(30);

/// What the linked computers whose automations answer prompts here share.
#[derive(Default)]
pub(in crate::host) struct Offers {
    /// How many of them wait for prompts; lets a session's wake cost nothing
    /// while none does.
    watching: AtomicUsize,
    wake: Wake,
    /// The computers that watch, or did until just now.
    watchers: Mutex<BTreeMap<Uuid, Watcher>>,
    answered: Mutex<VecDeque<(Uuid, Answered)>>,
}

struct Watcher {
    by: Decider,
    watches: usize,
    ended: Instant,
}

impl Offers {
    /// Tells whoever watches that the prompts to offer may have changed.
    pub(in crate::host) fn changed(&self) {
        if self.watching.load(Ordering::Acquire) > 0 {
            self.wake.notify();
        }
    }

    fn watchers(&self) -> MutexGuard<'_, BTreeMap<Uuid, Watcher>> {
        self.watchers.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn watch(&self, peer: Uuid, by: Decider) -> Watching<'_> {
        self.watching.fetch_add(1, Ordering::AcqRel);
        let mut watchers = self.watchers();
        let watches = watchers.get(&peer).map_or(0, |watcher| watcher.watches);
        watchers.insert(
            peer,
            Watcher {
                by,
                watches: watches + 1,
                ended: Instant::now(),
            },
        );
        Watching { offers: self, peer }
    }

    /// The automation of a linked computer that decides the prompts offered
    /// now, if any does.
    pub(super) fn decider(&self) -> Option<Decider> {
        let mut watchers = self.watchers();
        watchers.retain(|_, watcher| watcher.watches > 0 || watcher.ended.elapsed() < WATCH_GAP);
        watchers.values().next().map(|watcher| watcher.by.clone())
    }
}

struct Watching<'a> {
    offers: &'a Offers,
    peer: Uuid,
}

impl Drop for Watching<'_> {
    fn drop(&mut self) {
        self.offers.watching.fetch_sub(1, Ordering::AcqRel);
        if let Some(watcher) = self.offers.watchers().get_mut(&self.peer) {
            watcher.watches -= 1;
            watcher.ended = Instant::now();
        }
    }
}

fn internal(error: impl ToString) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::Internal, error.to_string(), false)
}

/// An answer to send again: nothing became of it yet.
fn later() -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::DaemonBusy, NOT_ACCEPTING, true)
}

pub(in crate::host) fn serve(
    host: &SharedHost,
    client: ClientId,
    request: Request,
) -> Result<Reply, ProtocolError> {
    let peer = relaying(host, client)?;
    let named = |by: Decider| -> Result<Decider, ProtocolError> {
        let computer = trust::peer_label_at(&trust::trust_path()?, peer);
        Ok(Decider {
            name: name(&by.name, computer.as_deref()),
            ..by
        })
    };
    match request {
        Request::Watch { seen, by } => {
            let offers = host.services().prompt_offers();
            let _watching = offers.watch(peer, named(by)?);
            watch(host, client, &offers, seen.as_deref())
        }
        Request::Answer(answer) => {
            let by = named(answer.by)?;
            answer_once(host, client, Answer { by, ..answer }).map(Reply::Answered)
        }
        Request::Leave { session, digest } => {
            let registry = agent_execution::registry(host).map_err(internal)?;
            if let Some(request) = pending(host, session, &digest) {
                let now = super::now().map_err(internal)?;
                keep_settled(&registry, &[(Key::here(session, &request), request)], now);
            }
            Ok(Reply::Left)
        }
    }
}

fn watch(
    host: &SharedHost,
    client: ClientId,
    offers: &Offers,
    seen: Option<&str>,
) -> Result<Reply, ProtocolError> {
    let registry = agent_execution::registry(host).map_err(internal)?;
    let deadline = Instant::now() + RELAY_WATCH;
    loop {
        // Read before looking, so a prompt that appears meanwhile ends the
        // wait below.
        let observed = offers.wake.generation().unwrap_or_default();
        relaying(host, client)?;
        // Refused rather than answered, so the linked computer waits before
        // asking a stopping daemon again.
        if host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .shutting_down()
        {
            return Err(ProtocolError::daemon_shutdown_committed());
        }
        let offered = offered(host, &registry).map_err(internal)?;
        let current = exactly(&offered);
        if seen != Some(current.as_str()) {
            return Ok(Reply::Waiting(Waiting {
                seen: current,
                prompts: describe(host, &registry, offered),
            }));
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(Reply::Unchanged);
        }
        offers.wake.wait(observed, Some(left.min(IDLE_RECHECK)));
    }
}

/// Names exactly the prompts `offered`.
fn exactly(offered: &[(TerminalId, chat::Request)]) -> String {
    let prompts: Vec<String> = offered
        .iter()
        .map(|(session, request)| format!("{session} {}", digest(request)))
        .collect();
    crate::digest::sha256_hex(prompts.join("\n"))
}

/// Each of `offered` with what a run is told about it, as many as one answer
/// carries. One whose session closed meanwhile is left out.
fn describe(
    host: &SharedHost,
    registry: &agent_execution::SharedRegistry,
    offered: Vec<(TerminalId, chat::Request)>,
) -> Vec<Offer> {
    let mut left = WATCH_BYTES;
    offered
        .into_iter()
        .filter_map(|(session, request)| {
            let prompt = context(host, registry, session, &request, String::new())
                .inspect_err(|error| {
                    tracing::debug!(%error, %session, "a prompt can no longer be offered");
                })
                .ok()?;
            let offer = Offer {
                session,
                digest: digest(&request),
                prompt,
            };
            let bytes = serde_json::to_string(&offer).ok()?.len();
            left = left.checked_sub(bytes)?;
            Some(offer)
        })
        .collect()
}

/// The prompts waiting here that an automation elsewhere may answer: none of
/// a session an automation here covers or runs, none answering is turned off
/// for, and none already left for the person.
fn offered(
    host: &SharedHost,
    registry: &agent_execution::SharedRegistry,
) -> Result<Vec<(TerminalId, chat::Request)>, String> {
    let waiting = waiting(host);
    if waiting.is_empty() {
        return Ok(Vec::new());
    }
    let now = super::now()?;
    let runs = super::answering_runs(host);
    let mut offered = Vec::new();
    // Those to keep as the person's: what waits while answering is off for
    // its session, and what is kept already but would soon be forgotten.
    let mut left: Vec<(Key, chat::Request)> = Vec::new();
    {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let answerers = if runs {
            registry.prompt_answerers()?
        } else {
            Vec::new()
        };
        let own = registry.prompt_answering_automations()?;
        let places = Places::new(&registry, &answerers)?;
        let opt_outs: BTreeSet<TerminalId> = registry.prompt_opt_outs()?.into_iter().collect();
        let (settled, _) = registry.settled_prompts(now, SETTLED_RETENTION_MS)?;
        for (session, directory, requests) in waiting {
            if answers_prompts(&registry, session, &own)?
                || route(&answerers, places.project(&directory).as_deref()).is_some()
            {
                continue;
            }
            let lineage = registry
                .session_lineage(session)?
                .map_or(session, |lineage| lineage.0);
            let off = opt_outs.contains(&session) || opt_outs.contains(&lineage);
            for request in requests {
                let settled_at = settled
                    .iter()
                    .find(|settled| settled.session == session && settled.request == request)
                    .map(|settled| settled.at_ms);
                match settled_at {
                    Some(at) if now.saturating_sub(at) < SETTLED_RETENTION_MS / 2 => {}
                    None if !off => offered.push((session, request)),
                    _ => left.push((Key::here(session, &request), request)),
                }
            }
        }
    }
    keep_settled(registry, &left, now);
    Ok(offered)
}

/// The prompt `digest` names, while `session` still waits on it.
fn pending(host: &SharedHost, session: TerminalId, digest: &str) -> Option<chat::Request> {
    let handle = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .chats
        .get(&session)
        .map(|record| record.handle())?;
    handle
        .requests()
        .into_iter()
        .find(|request| self::digest(request) == digest)
}

/// Applies `answer` unless it was before.
fn answer_once(
    host: &SharedHost,
    client: ClientId,
    answer: Answer,
) -> Result<Answered, ProtocolError> {
    let offers = host.services().prompt_offers();
    // Held until it is applied, so one sent again meanwhile finds it.
    let mut answered = offers.answered.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((_, answered)) = answered.iter().find(|(id, _)| *id == answer.id) {
        return Ok(answered.clone());
    }
    // The link may have been removed while another computer's was applied.
    relaying(host, client)?;
    let id = answer.id;
    let became = apply(host, answer)?;
    if answered.len() >= REMEMBERED {
        answered.pop_front();
    }
    answered.push_back((id, became.clone()));
    Ok(became)
}

fn apply(host: &SharedHost, answer: Answer) -> Result<Answered, ProtocolError> {
    let registry = agent_execution::registry(host).map_err(internal)?;
    if mailbox::refuses_for_update(host) {
        return Err(later());
    }
    let Some(expected) = pending(host, answer.session, &answer.digest) else {
        return Ok(unanswered(
            Outcome::Superseded,
            "The prompt was answered before the automation's answer reached it",
        ));
    };
    let offered = offered(host, &registry).map_err(internal)?;
    if !offered.contains(&(answer.session, expected.clone())) {
        return Ok(unanswered(
            Outcome::Withdrawn,
            "The prompt is no longer an automation's to answer from another computer",
        ));
    }
    let now = super::now().map_err(internal)?;
    let key = Key::here(answer.session, &expected);
    let by = By {
        automation: answer.by.automation,
        firing: None,
        agent: None,
    };
    let became = match shared::resolve(&expected, &answer.verdict) {
        Err(error) => unanswered(Outcome::Failed, &error),
        Ok(resolution) => {
            let decision = Decision {
                id: answer.id,
                outcome: resolution.outcome,
                action: resolution.action,
                reason: resolution.reason,
                ..decision(&key, &expected, by, now)
            };
            let decision = send(
                host,
                &key,
                &expected,
                resolution.answer,
                decision,
                &answer.by.name,
            );
            if decision.outcome == Outcome::Failed && decision.reason == NOT_ACCEPTING {
                return Err(later());
            }
            Answered {
                outcome: decision.outcome,
                action: decision.action,
                reason: decision.reason,
            }
        }
    };
    // Whatever came of it, it isn't offered again.
    keep_settled(&registry, &[(key, expected)], now);
    Ok(became)
}

fn unanswered(outcome: Outcome, reason: &str) -> Answered {
    Answered {
        outcome,
        action: None,
        reason: reason.into(),
    }
}

/// How prompts and notes here name an automation on `computer`.
fn name(automation: &str, computer: Option<&str>) -> String {
    let name = automation.split_whitespace().collect::<Vec<_>>().join(" ");
    let name: String = name.chars().take(NAME_CHARS).collect();
    match computer {
        Some(computer) => format!("{name} on {computer}"),
        None => name,
    }
}

#[cfg(test)]
#[path = "remote_tests.rs"]
pub(super) mod tests;
