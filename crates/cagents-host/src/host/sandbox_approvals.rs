//! Daemon-originated person approvals for sandboxed agents asking to start
//! terminals, type into terminals they started, or open, close or drive
//! browser panes outside their sandbox.
//!
//! Each pending approval is overlaid onto the session's native chat pane as an
//! ordinary [`crate::chat::Request`] (`RequestKind::Approval`) with a reserved
//! `cagents:sandbox:` ID prefix. Prompt-answering automations and
//! `cagents agent answer` read only the provider actor's own requests and never
//! see these entries, so only a person's desktop or mobile answer can admit a
//! sandbox escape.
//!
//! # Lock order
//!
//! [`SandboxApprovals`] sits below [`super::state::HostLock`] and
//! [`super::chat::presentation::ChatStream`] as a leaf [`Mutex`] + [`Condvar`]:
//! it never acquires `HostMutex`, `ChatStream`, `ChatPresentation`,
//! `ControlGate`, or SQLite while its internal lock is held. Chat broadcasts
//! happen after releasing the lock. [`SandboxApprovals::settle_provider_waiting`]
//! queues its notification change while holding it, so an approval beginning or
//! being answered meanwhile is ordered with it; that queue is a leaf below this.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use crate::agent::ActivityState;
use crate::agent_execution::Lineage;
use crate::chat::{
    self, ApprovalLine, ApprovalTarget, Choice, DENY, PlainAnswer, Request, RequestKind,
    RequestReading, RequestSummary, SANDBOX_REQUEST_ID_PREFIX, Subject,
};
use crate::model::TerminalId;
use crate::terminal_ipc::{
    PreparedResponse, ProtocolError, ProtocolErrorCode, ServerMessage, ServerResponse,
};

use super::SharedHost;
use super::state::ClientId;

/// Action ID admitting a single sandboxed request outside its sandbox.
pub(in crate::host) const ACTION_ALLOW: &str = "allow";
/// Action ID refusing a sandboxed request (reuses `chat::DENY`).
pub(in crate::host) const ACTION_DENY: &str = DENY;

/// Maximum rendered character length of a sandbox approval's exact detail
/// block. Requests whose complete, unambiguous representation exceeds this
/// limit are refused fail-closed rather than silently truncated.
pub(in crate::host) const MAX_PROMPT_DETAIL_CHARS: usize = 4096;

/// Outcome of waiting on a sandbox approval prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::host) enum Decision {
    Allow,
    Deny,
    Withdrawn,
}

/// Exact payload of a terminal input request shown to the person for approval.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::host) enum TerminalInputDetail {
    Bytes(Vec<u8>),
    Paste {
        text: String,
        origin: crate::terminal::PasteOrigin,
    },
    Key(crate::terminal::KeyInput),
    Mouse(crate::terminal::MouseInput),
    Focus {
        focused: bool,
    },
}

/// What the sandboxed agent asked to do outside its sandbox.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::host) enum SandboxRequest {
    Spawn {
        program: String,
        arguments: Vec<String>,
        working_directory: String,
        environment: Vec<(String, String)>,
        unset_environment: Vec<String>,
    },
    Input {
        target_label: String,
        input: TerminalInputDetail,
    },
    BrowserOpen {
        url: String,
    },
    BrowserClose {
        browser_id: String,
        url: Option<String>,
    },
    BrowserEndpoint,
}

/// Validated, exact prompt payload guaranteed to fit within
/// [`MAX_PROMPT_DETAIL_CHARS`] with zero truncation.
#[derive(Debug, Clone)]
pub(in crate::host) struct PreparedPrompt {
    title: String,
    description: String,
    line: Option<ApprovalLine>,
}

/// Plan computed before reading a chat's presentation from its actor.
#[derive(Debug, Clone)]
pub(in crate::host) enum ReadPlan {
    /// Chat has never carried a sandbox approval overlay; zero decode overhead.
    Passthrough { after: Option<u64> },
    /// Chat has (or previously had) a sandbox approval overlay at `overlay_gen`.
    Overlay {
        after: Option<u64>,
        overlay_gen: u64,
        pending: Vec<Request>,
        mode_untaken: Option<String>,
    },
}

impl ReadPlan {
    pub(in crate::host) fn actor_after(&self) -> Option<u64> {
        match self {
            Self::Passthrough { after } | Self::Overlay { after, .. } => *after,
        }
    }

    pub(in crate::host) fn overlay_gen(&self) -> Option<u64> {
        match self {
            Self::Passthrough { .. } => None,
            Self::Overlay { overlay_gen, .. } => Some(*overlay_gen),
        }
    }
}

struct PendingEntry {
    id: String,
    request: Request,
    reading: RequestReading,
    /// Unix milliseconds when this approval prompt was created, when known.
    asked_at_ms: Option<u64>,
    /// Whether a notice has told of it. The thread that began it does so
    /// first; only then can it be announced again.
    announced: bool,
}

#[derive(Default)]
struct ChatOverlay {
    /// Monotonically increasing counter bumped on every prompt insert/removal.
    generation: u64,
    pending: Vec<PendingEntry>,
    /// What the reader is told while the chat's process doesn't take the
    /// permission mode it is to have.
    mode_untaken: Option<String>,
    /// Last `generation` served to each subscribed client, so any overlay
    /// change forces a full snapshot resync instead of a mismatched delta.
    client_seen: HashMap<ClientId, u64>,
    notice: Notice,
}

/// Whose request the chat's one waiting notice tells of while an approval here
/// waits. Whatever still waits once that one is settled is announced again.
#[derive(Default, PartialEq, Eq)]
enum Notice {
    #[default]
    Unannounced,
    /// The approval with this ID.
    Approval(String),
    /// The agent's own.
    Provider,
}

impl ChatOverlay {
    /// Has the chat's waiting notice tell of the first approval that waits and
    /// that was announced before, or of none.
    fn announce_again(
        &mut self,
        session: &chat::Session,
        notifications: &super::notifications::Handle,
    ) {
        notifications.clear_session_waiting(session.id);
        let Some(entry) = self.pending.iter().find(|entry| entry.announced) else {
            self.notice = Notice::Unannounced;
            return;
        };
        let summary = entry.request.summary(
            Some(session.launch.recipe.working_directory.as_path()),
            Some(&entry.reading),
        );
        // The journal drops a key it has seen, so this needs its own.
        let key = format!(
            "{}{}:{}",
            super::notifications::SANDBOX_WAIT_PREFIX,
            entry.id,
            uuid::Uuid::new_v4()
        );
        notifications.record(approval_event(session, key, summary));
        self.notice = Notice::Approval(entry.id.clone());
    }
}

/// What an answered approval leaves of its chat's waiting notice.
#[derive(Debug, PartialEq, Eq)]
enum Settled {
    /// Another approval waits, and the notice is as it should be.
    Waiting,
    /// No approval waits, and the notice told of the one that was answered.
    Released,
    /// No approval waits, and the notice told of none.
    Quiet,
}

#[derive(Default)]
struct Inner {
    chats: HashMap<TerminalId, ChatOverlay>,
    /// Resolved decisions waiting to be collected by the blocked request thread.
    resolved: HashMap<String, Decision>,
}

/// Registry of pending sandbox-escape approval prompts across live chats.
#[derive(Default)]
pub(in crate::host) struct SandboxApprovals {
    inner: Mutex<Inner>,
    changed: Condvar,
}

impl SandboxApprovals {
    pub(in crate::host) fn is_sandbox_request_id(id: &str) -> bool {
        chat::is_sandbox_request_id(id)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Formats an exact, lossless prompt for `prompt`, or returns
    /// `Err(rendered_chars)` if the complete representation exceeds
    /// [`MAX_PROMPT_DETAIL_CHARS`] and must therefore be refused fail-closed.
    pub(in crate::host) fn prepare_prompt(
        prompt: &SandboxRequest,
        sandbox: &str,
    ) -> Result<PreparedPrompt, usize> {
        prepare_prompt(prompt, sandbox)
    }

    /// Registers a validated pending sandbox approval on `chat_id` and returns
    /// `(request_id, overlay_generation, request)`.
    pub(in crate::host) fn begin(
        &self,
        chat_id: TerminalId,
        _lineage: Lineage,
        prepared: PreparedPrompt,
    ) -> (String, u64, Request) {
        let id = format!("{SANDBOX_REQUEST_ID_PREFIX}{}", uuid::Uuid::new_v4());
        let (request, reading) = materialize_request(&id, prepared);
        let mut inner = self.lock();
        let overlay = inner.chats.entry(chat_id).or_default();
        overlay.generation = overlay.generation.saturating_add(1);
        let generation = overlay.generation;
        overlay.pending.push(PendingEntry {
            id: id.clone(),
            request: request.clone(),
            reading,
            asked_at_ms: chat::now_ms(),
            announced: false,
        });
        (id, generation, request)
    }

    /// Waits up to `timeout` for `request_id` to resolve.
    pub(in crate::host) fn wait_step(
        &self,
        request_id: &str,
        timeout: Duration,
    ) -> Option<Decision> {
        let guard = self.lock();
        if let Some(&decision) = guard.resolved.get(request_id) {
            return Some(decision);
        }
        let (guard, _) = self
            .changed
            .wait_timeout_while(guard, timeout, |state| {
                !state.resolved.contains_key(request_id)
            })
            .unwrap_or_else(|p| p.into_inner());
        guard.resolved.get(request_id).copied()
    }

    /// Collects the decision for `request_id` and withdraws it if still pending.
    /// Returns `(decision, Some(new_overlay_generation))` when withdrawing
    /// mutated the overlay (so the caller should broadcast a chat update).
    pub(in crate::host) fn finish_wait(
        &self,
        chat_id: TerminalId,
        request_id: &str,
    ) -> (Decision, Option<u64>) {
        let mut inner = self.lock();
        if let Some(decision) = inner.resolved.remove(request_id) {
            return (decision, None);
        }
        let mut bumped = None;
        if let Some(overlay) = inner.chats.get_mut(&chat_id)
            && let Some(index) = overlay
                .pending
                .iter()
                .position(|entry| entry.id == request_id)
        {
            overlay.pending.remove(index);
            overlay.generation = overlay.generation.saturating_add(1);
            bumped = Some(overlay.generation);
        }
        (Decision::Withdrawn, bumped)
    }

    /// Applies the person's desktop answer (`Command::Answer`) to a pending
    /// sandbox approval on `chat_id`.
    pub(in crate::host) fn answer_by_id(
        &self,
        chat_id: TerminalId,
        request_id: &str,
        action: &str,
    ) -> Result<u64, ProtocolError> {
        let decision = parse_action(action)?;
        let mut inner = self.lock();
        let overlay = inner.chats.get_mut(&chat_id).ok_or_else(superseded)?;
        let index = overlay
            .pending
            .iter()
            .position(|entry| entry.id == request_id)
            .ok_or_else(superseded)?;
        overlay.pending.remove(index);
        overlay.generation = overlay.generation.saturating_add(1);
        let generation = overlay.generation;
        inner.resolved.insert(request_id.to_owned(), decision);
        self.changed.notify_all();
        Ok(generation)
    }

    /// Applies the person's outside-conversation answer (`ChatAnswerPending`)
    /// if `token` matches a pending sandbox approval on `chat_id`. Returns
    /// `Ok(None)` when `token` does not match any sandbox request (so the caller
    /// can fall through to provider requests).
    pub(in crate::host) fn try_answer_by_token(
        &self,
        chat_id: TerminalId,
        token: &str,
        action: &str,
    ) -> Result<Option<u64>, ProtocolError> {
        let mut inner = self.lock();
        let Some(overlay) = inner.chats.get_mut(&chat_id) else {
            return Ok(None);
        };
        let Some(index) = overlay
            .pending
            .iter()
            .position(|entry| entry.request.token() == token)
        else {
            return Ok(None);
        };
        let decision = parse_action(action)?;
        let entry = overlay.pending.remove(index);
        overlay.generation = overlay.generation.saturating_add(1);
        let generation = overlay.generation;
        inner.resolved.insert(entry.id, decision);
        self.changed.notify_all();
        Ok(Some(generation))
    }

    /// Withdraws every pending approval on daemon shutdown and wakes all
    /// waiting request threads immediately.
    pub(in crate::host) fn withdraw_all(&self) {
        let mut inner = self.lock();
        let mut ids = Vec::new();
        for overlay in inner.chats.values_mut() {
            if !overlay.pending.is_empty() {
                ids.extend(overlay.pending.drain(..).map(|entry| entry.id));
                overlay.generation = overlay.generation.saturating_add(1);
            }
        }
        for id in ids {
            inner.resolved.insert(id, Decision::Withdrawn);
        }
        self.changed.notify_all();
    }

    /// Forgets per-client overlay tracking when a client disconnects.
    pub(in crate::host) fn disconnect_client(&self, client: ClientId) {
        let mut inner = self.lock();
        for overlay in inner.chats.values_mut() {
            overlay.client_seen.remove(&client);
        }
    }

    /// Forgets `client`'s overlay tracking for `chat_id` when it detaches.
    pub(in crate::host) fn detach_client(&self, client: ClientId, chat_id: TerminalId) {
        let mut inner = self.lock();
        if let Some(overlay) = inner.chats.get_mut(&chat_id) {
            overlay.client_seen.remove(&client);
        }
    }

    /// Removes `chat_id` from overlay tracking when a chat closes or is
    /// replaced, withdrawing any still-pending prompts immediately.
    pub(in crate::host) fn remove_chat(&self, chat_id: TerminalId) {
        let mut inner = self.lock();
        let Some(overlay) = inner.chats.remove(&chat_id) else {
            return;
        };
        if !overlay.pending.is_empty() {
            for entry in overlay.pending {
                inner.resolved.insert(entry.id, Decision::Withdrawn);
            }
            self.changed.notify_all();
        }
    }

    /// Records that the agent's own request took `chat_id`'s waiting notice,
    /// which any approval still waiting gets back once that request settles.
    pub(in crate::host) fn provider_waiting(&self, chat_id: TerminalId) {
        if let Some(overlay) = self.lock().chats.get_mut(&chat_id) {
            overlay.notice = Notice::Provider;
        }
    }

    /// Settles the waiting notice of `session`'s agent, whose own requests are
    /// answered. A sandbox approval still waiting keeps the chat's notice, or
    /// is announced again if one of those requests had taken it.
    pub(in crate::host) fn settle_provider_waiting(
        &self,
        session: &chat::Session,
        notifications: &super::notifications::Handle,
    ) {
        let mut inner = self.lock();
        let Some(overlay) = inner.chats.get_mut(&session.id) else {
            notifications.clear_session_waiting(session.id);
            return;
        };
        if overlay.pending.is_empty() {
            overlay.notice = Notice::Unannounced;
            notifications.clear_session_waiting(session.id);
        } else if overlay.notice == Notice::Provider {
            overlay.announce_again(session, notifications);
        }
    }

    /// Follows an answered or withdrawn approval of `session`. Where the
    /// chat's waiting notice told of it, another that still waits is announced
    /// instead.
    fn settle_approval(
        &self,
        session: &chat::Session,
        notifications: &super::notifications::Handle,
    ) -> Settled {
        let mut inner = self.lock();
        let Some(overlay) = inner.chats.get_mut(&session.id) else {
            return Settled::Quiet;
        };
        let gone = matches!(&overlay.notice, Notice::Approval(id)
            if !overlay.pending.iter().any(|entry| entry.id == *id));
        if !overlay.pending.is_empty() {
            if gone {
                overlay.announce_again(session, notifications);
            }
            return Settled::Waiting;
        }
        if gone {
            overlay.notice = Notice::Unannounced;
            Settled::Released
        } else {
            Settled::Quiet
        }
    }

    /// Has `chat_id` say that its process doesn't take the permission mode it
    /// is to have, or no longer. Returns whether that changed, so that the
    /// caller should broadcast a chat update.
    pub(in crate::host) fn say_mode_untaken(
        &self,
        chat_id: TerminalId,
        said: Option<String>,
    ) -> bool {
        let mut inner = self.lock();
        if said.is_none() && !inner.chats.contains_key(&chat_id) {
            return false;
        }
        let overlay = inner.chats.entry(chat_id).or_default();
        if overlay.mode_untaken == said {
            return false;
        }
        overlay.mode_untaken = said;
        overlay.generation = overlay.generation.saturating_add(1);
        true
    }

    /// The chats that [say](Self::say_mode_untaken) their process doesn't take
    /// its permission mode.
    pub(in crate::host) fn modes_untaken(&self) -> Vec<TerminalId> {
        let inner = self.lock();
        let said = inner
            .chats
            .iter()
            .filter(|(_, overlay)| overlay.mode_untaken.is_some());
        said.map(|(chat, _)| *chat).collect()
    }

    /// Atomically reads `(overlay_generation, has_pending)` for `chat_id`.
    pub(in crate::host) fn activity_overlay(&self, chat_id: TerminalId) -> (u64, bool) {
        let inner = self.lock();
        inner.chats.get(&chat_id).map_or((0, false), |overlay| {
            (overlay.generation, !overlay.pending.is_empty())
        })
    }

    pub(in crate::host) fn has_pending(&self, chat_id: TerminalId) -> bool {
        self.lock()
            .chats
            .get(&chat_id)
            .is_some_and(|overlay| !overlay.pending.is_empty())
    }

    /// Atomically reads `(has_pending, leading_request_summary)` for session
    /// listings, mobile sessions, and `ChatPendingRequests`.
    pub(in crate::host) fn directory_overlay(
        &self,
        chat_id: TerminalId,
        directory: Option<&Path>,
    ) -> (bool, Option<RequestSummary>) {
        let inner = self.lock();
        let Some(overlay) = inner.chats.get(&chat_id) else {
            return (false, None);
        };
        let has_pending = !overlay.pending.is_empty();
        let summary = overlay.pending.first().and_then(|entry| {
            let mut summary = entry.request.summary(directory, Some(&entry.reading))?;
            summary.asked_at_ms = entry.asked_at_ms;
            Some(summary)
        });
        (has_pending, summary)
    }

    /// Unix milliseconds when each currently pending sandbox approval was
    /// created, across all chats.
    pub(in crate::host) fn pending_asked_at(&self) -> Vec<(TerminalId, String, u64)> {
        let inner = self.lock();
        let mut times = Vec::new();
        for (&chat_id, overlay) in &inner.chats {
            for entry in &overlay.pending {
                if let Some(asked_at_ms) = entry.asked_at_ms {
                    times.push((chat_id, entry.id.clone(), asked_at_ms));
                }
            }
        }
        times
    }

    /// Atomically reads `(overlay_generation, has_pending, added_summary)` for
    /// broadcasting activity/notification updates under the chat stream lock.
    /// `added_summary` is `Some(_)` only when `added_request_id` is still
    /// pending, and its notice then becomes the chat's.
    fn notification_snapshot(
        &self,
        chat_id: TerminalId,
        added_request_id: Option<&str>,
        directory: Option<&Path>,
    ) -> (u64, bool, Option<Option<RequestSummary>>) {
        let mut inner = self.lock();
        let Some(overlay) = inner.chats.get_mut(&chat_id) else {
            return (0, false, None);
        };
        let has_pending = !overlay.pending.is_empty();
        let added = added_request_id.and_then(|id| {
            overlay
                .pending
                .iter_mut()
                .find(|entry| entry.id == id)
                .map(|entry| {
                    entry.announced = true;
                    entry.request.summary(directory, Some(&entry.reading))
                })
        });
        if added.is_some() {
            overlay.notice = Notice::Approval(added_request_id.unwrap_or_default().to_owned());
        }
        (overlay.generation, has_pending, added)
    }

    /// Computes how `read_presentation` should query the actor and overlay
    /// generation + pending requests onto its response.
    pub(in crate::host) fn prepare_read(
        &self,
        client: ClientId,
        chat_id: TerminalId,
        after_generation: Option<u64>,
    ) -> ReadPlan {
        let inner = self.lock();
        let Some(overlay) = inner.chats.get(&chat_id) else {
            return ReadPlan::Passthrough {
                after: after_generation,
            };
        };
        if overlay.generation == 0 {
            return ReadPlan::Passthrough {
                after: after_generation,
            };
        }
        let overlay_gen = overlay.generation;
        let same_overlay = overlay.client_seen.get(&client).copied() == Some(overlay_gen);
        let after = if same_overlay {
            after_generation.and_then(|generation| generation.checked_sub(overlay_gen))
        } else {
            // The overlay changed since this client's last read: force a full
            // snapshot so `Presentation.base_generation` never mismatches.
            None
        };
        let pending = overlay
            .pending
            .iter()
            .map(|entry| entry.request.clone())
            .collect();
        ReadPlan::Overlay {
            after,
            overlay_gen,
            pending,
            mode_untaken: overlay.mode_untaken.clone(),
        }
    }

    /// Records that `client` successfully observed `overlay_gen` on `chat_id`.
    pub(in crate::host) fn record_served(
        &self,
        client: ClientId,
        chat_id: TerminalId,
        overlay_gen: u64,
    ) {
        if overlay_gen == 0 {
            return;
        }
        let mut inner = self.lock();
        if let Some(overlay) = inner.chats.get_mut(&chat_id) {
            let entry = overlay.client_seen.entry(client).or_insert(0);
            *entry = (*entry).max(overlay_gen);
        }
    }

    /// Applies `plan`'s generation offset and pending sandbox requests to a
    /// presentation response (decoding `EncodedChat` only when `overlay_gen > 0`).
    /// Returns `(response, applied)` where `applied` is `false` if decoding an
    /// `EncodedChat` failed so the caller does not mark `overlay_gen` as served.
    pub(in crate::host) fn apply_to_response(
        plan: &ReadPlan,
        response: PreparedResponse,
    ) -> (PreparedResponse, bool) {
        let ReadPlan::Overlay {
            overlay_gen,
            pending,
            mode_untaken,
            ..
        } = plan
        else {
            return (response, true);
        };
        let mut decoded = match response {
            PreparedResponse::Decoded(response) => response,
            PreparedResponse::EncodedChat { chat_id, bytes } => {
                match postcard::from_bytes::<ServerResponse>(&bytes) {
                    Ok(response) => response,
                    Err(error) => {
                        tracing::warn!(
                            %chat_id,
                            %error,
                            "cannot decode retained chat presentation for sandbox approval overlay"
                        );
                        return (PreparedResponse::EncodedChat { chat_id, bytes }, false);
                    }
                }
            }
        };
        match &mut decoded {
            ServerResponse::ChatSnapshot {
                snapshot: Some(snapshot),
                ..
            } => {
                snapshot.generation = snapshot.generation.saturating_add(*overlay_gen);
                snapshot.requests.extend(pending.iter().cloned());
                add_to_error(&mut snapshot.error, mode_untaken.as_deref());
            }
            ServerResponse::ChatUpdate { update, .. } => {
                update.base_generation = update.base_generation.saturating_add(*overlay_gen);
                update.metadata.generation =
                    update.metadata.generation.saturating_add(*overlay_gen);
                update.metadata.requests.extend(pending.iter().cloned());
                add_to_error(&mut update.metadata.error, mode_untaken.as_deref());
            }
            _ => {}
        }
        (PreparedResponse::Decoded(decoded), true)
    }

    /// Applies the current overlay on `chat_id` to an attachment `ChatSnapshot`.
    pub(in crate::host) fn apply_to_snapshot(
        &self,
        chat_id: TerminalId,
        snapshot: &mut chat::Snapshot,
    ) -> u64 {
        let inner = self.lock();
        let Some(overlay) = inner.chats.get(&chat_id) else {
            return 0;
        };
        if overlay.generation == 0 {
            return 0;
        }
        snapshot.generation = snapshot.generation.saturating_add(overlay.generation);
        for entry in &overlay.pending {
            snapshot.requests.push(entry.request.clone());
            if let Some(asked_at_ms) = entry.asked_at_ms {
                snapshot
                    .request_asked_at
                    .insert(entry.id.clone(), asked_at_ms);
            }
        }
        add_to_error(&mut snapshot.error, overlay.mode_untaken.as_deref());
        overlay.generation
    }
}

/// Says `more` under what the provider reported, which can be why.
fn add_to_error(error: &mut Option<String>, more: Option<&str>) {
    if let Some(more) = more {
        *error = Some(match error.take() {
            Some(error) => format!("{error}\n{more}"),
            None => more.to_owned(),
        });
    }
}

/// The notice that a sandbox approval waits in `session`.
fn approval_event(
    session: &chat::Session,
    key: String,
    summary: Option<RequestSummary>,
) -> crate::notifications::Event {
    let content = summary.map(|summary| crate::notifications::Content {
        conversation: String::new(),
        preview: summary.summary,
        request: Some(crate::notifications::RequestType::Approval),
    });
    waiting_event(session, key, content)
}

/// The notice that a request waits in `session`, saying `content` of it.
fn waiting_event(
    session: &chat::Session,
    key: String,
    content: Option<crate::notifications::Content>,
) -> crate::notifications::Event {
    let mut event = crate::notifications::Event::session(
        session.id,
        session.launch.provider,
        session.launch.recipe.working_directory.clone(),
        crate::notifications::Evidence {
            key,
            kind: crate::notifications::Kind::Waiting,
        },
    );
    event.content = content;
    event
}

/// Broadcasts updated chat activity and presentation change notices after a
/// sandbox approval is added, answered, or withdrawn on `chat_id`.
///
/// Acquires the chat stream lock first and then snapshots `SandboxApprovals`
/// inside it so concurrent add/answer/withdraw notifications serialize cleanly
/// and never broadcast stale `Approval` states or ghost notifications.
///
/// Must be called with no `SandboxApprovals` lock held.
pub(in crate::host) fn notify_chat_changed(
    host: &SharedHost,
    chat_id: TerminalId,
    added_request_id: Option<&str>,
) {
    let approvals = host.services().sandbox_approvals();
    if let Some(stream_arc) = host.chat_presentation().stream(chat_id) {
        let stream = stream_arc.lock();
        let (overlay_gen, has_pending, added_summary) = approvals.notification_snapshot(
            chat_id,
            added_request_id,
            Some(stream.session.launch.recipe.working_directory.as_path()),
        );
        let actor_gen = stream.handle.seen_generation();
        let (state, background) = if has_pending {
            (ActivityState::Approval, None)
        } else {
            stream.handle.status()
        };
        let generation = actor_gen.saturating_add(overlay_gen);
        host.chat_presentation().broadcast_stream(
            &stream,
            false,
            ServerMessage::ChatActivity {
                chat_id,
                state,
                generation,
                background,
            },
        );
        host.chat_presentation().broadcast_stream(
            &stream,
            true,
            ServerMessage::ChatChanged { chat_id },
        );
        if let Some(notifications) = host.services().notifications() {
            if let (Some(request_id), Some(summary)) = (added_request_id, added_summary) {
                let key = format!("{}{request_id}", super::notifications::SANDBOX_WAIT_PREFIX);
                notifications.record(approval_event(&stream.session, key, summary));
            } else {
                settle_approvals(&approvals, &stream, &notifications);
            }
        }
    }
    host.watchers().mobile_sessions_changed();
}

/// Settles the waiting notice of `stream`'s chat after one of its sandbox
/// approvals was answered. Whatever still waits, another approval or a request
/// of the agent's own, is announced again if that one had taken its notice.
fn settle_approvals(
    approvals: &SandboxApprovals,
    stream: &super::chat::presentation::ChatStream,
    notifications: &super::notifications::Handle,
) {
    let session = &stream.session;
    let settled = approvals.settle_approval(session, notifications);
    if settled == Settled::Waiting {
        return;
    }
    if let Some(content) = stream.handle.waiting_content() {
        if settled == Settled::Quiet {
            return;
        }
        notifications.clear_session_waiting(session.id);
        // The journal drops a key it has seen, so this needs its own.
        let key = format!("request:{}", uuid::Uuid::new_v4());
        notifications.record(waiting_event(session, key, Some(content)));
        // One answered meanwhile may have cleared its notice before this.
        if !stream.handle.requests().is_empty() {
            return;
        }
    }
    notifications.clear_session_waiting(session.id);
}

fn parse_action(action: &str) -> Result<Decision, ProtocolError> {
    match action {
        ACTION_ALLOW => Ok(Decision::Allow),
        ACTION_DENY => Ok(Decision::Deny),
        _ => Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            format!("Expected `{ACTION_ALLOW}` or `{ACTION_DENY}`"),
            false,
        )),
    }
}

fn superseded() -> ProtocolError {
    ProtocolError::new(
        ProtocolErrorCode::InvalidRequest,
        chat::REVIEW_SUPERSEDED,
        false,
    )
}

fn prepare_prompt(prompt: &SandboxRequest, sandbox: &str) -> Result<PreparedPrompt, usize> {
    let (title, question, detail_block, line) = match prompt {
        SandboxRequest::Spawn {
            program,
            arguments,
            working_directory,
            environment,
            unset_environment,
        } => {
            let quoted_program = quote_str(program);
            let quoted_args: Vec<String> = arguments.iter().map(|arg| quote_str(arg)).collect();
            let mut lines = Vec::with_capacity(
                3 + environment.len() + usize::from(!unset_environment.is_empty()),
            );
            lines.push(format!("program: {quoted_program}"));
            lines.push(format!("args: [{}]", quoted_args.join(", ")));
            lines.push(format!("cwd: {}", quote_str(working_directory)));
            for (key, value) in environment {
                lines.push(format!("env {} = {}", quote_str(key), quote_str(value)));
            }
            if !unset_environment.is_empty() {
                let quoted_unset: Vec<String> =
                    unset_environment.iter().map(|k| quote_str(k)).collect();
                lines.push(format!("unset: [{}]", quoted_unset.join(", ")));
            }
            let detail_block = lines.join("\n");
            let mut summary_parts = Vec::with_capacity(1 + quoted_args.len());
            summary_parts.push(quoted_program);
            summary_parts.extend(quoted_args);
            (
                "Start terminal outside sandbox".to_owned(),
                format!(
                    "This session runs {sandbox}. Allow it to start this terminal outside its sandbox?"
                ),
                Some(detail_block),
                Some(ApprovalLine {
                    tool: "Terminal outside sandbox".to_owned(),
                    target: ApprovalTarget::Command(summary_parts.join(" ")),
                    // Always inspect the full card (program, args, cwd, env, unset)
                    // before allowing.
                    whole: false,
                }),
            )
        }
        SandboxRequest::Input {
            target_label,
            input,
        } => {
            let quoted_target = quote_str(target_label);
            let (payload_line, summary_target) = match input {
                TerminalInputDetail::Bytes(bytes) => {
                    let quoted = quote_bytes(bytes);
                    let line = format!("bytes ({}): {quoted}", bytes.len());
                    (line, quoted)
                }
                TerminalInputDetail::Paste { text, origin } => {
                    let quoted = quote_str(text);
                    let line = format!("paste ({origin:?}, {} bytes): {quoted}", text.len());
                    (line, quoted)
                }
                TerminalInputDetail::Key(key) => {
                    let text = match &key.text {
                        Some(t) => format!("Some({})", quote_str(t)),
                        None => "None".to_owned(),
                    };
                    let unshifted = match key.unshifted_codepoint {
                        Some(c) => {
                            let mut buf = [0u8; 4];
                            format!("Some({})", quote_str(c.encode_utf8(&mut buf)))
                        }
                        None => "None".to_owned(),
                    };
                    let line = format!(
                        "key: action={:?} key={:?} modifiers={:?} text={text} unshifted_codepoint={unshifted}",
                        key.action, key.key, key.modifiers
                    );
                    (line.clone(), line)
                }
                TerminalInputDetail::Mouse(mouse) => {
                    let line = format!(
                        "mouse: action={:?} button={:?} modifiers={:?} pos=({}, {}) screen={}x{} cell={}x{} any_button_pressed={}",
                        mouse.action,
                        mouse.button,
                        mouse.modifiers,
                        mouse.x,
                        mouse.y,
                        mouse.screen_width,
                        mouse.screen_height,
                        mouse.cell_width,
                        mouse.cell_height,
                        mouse.any_button_pressed
                    );
                    (line.clone(), line)
                }
                TerminalInputDetail::Focus { focused } => {
                    let line = format!("focus: {focused}");
                    (line.clone(), line)
                }
            };
            let detail_block = format!("target: {quoted_target}\n{payload_line}");
            (
                "Type into terminal outside sandbox".to_owned(),
                format!(
                    "This session runs {sandbox}. Allow it to send this input to a terminal outside its sandbox?"
                ),
                Some(detail_block),
                Some(ApprovalLine {
                    tool: "Type outside sandbox".to_owned(),
                    target: ApprovalTarget::Argument(summary_target),
                    // Always inspect the full card (target + exact escaped input)
                    // before allowing.
                    whole: false,
                }),
            )
        }
        SandboxRequest::BrowserOpen { url } => {
            let display = if url.is_empty() {
                "about:blank"
            } else {
                url.as_str()
            };
            let quoted_url = quote_str(display);
            let detail_block = format!("url: {quoted_url}");
            (
                "Open browser pane outside sandbox".to_owned(),
                format!(
                    "This session runs {sandbox}. Allow it to open this browser pane outside its sandbox?"
                ),
                Some(detail_block),
                Some(ApprovalLine {
                    tool: "Browser outside sandbox".to_owned(),
                    target: ApprovalTarget::Argument(quoted_url),
                    // Always inspect the full exact URL card before allowing.
                    whole: false,
                }),
            )
        }
        SandboxRequest::BrowserClose { browser_id, url } => {
            let quoted_id = quote_str(browser_id);
            let mut lines = vec![format!("browser: {quoted_id}")];
            if let Some(url) = url {
                lines.push(format!("url: {}", quote_str(url)));
            }
            let detail_block = lines.join("\n");
            (
                "Close browser pane".to_owned(),
                format!("This session runs {sandbox}. Allow it to close this browser pane?"),
                Some(detail_block),
                Some(ApprovalLine {
                    tool: "Close browser".to_owned(),
                    target: ApprovalTarget::Argument(quoted_id),
                    whole: false,
                }),
            )
        }
        SandboxRequest::BrowserEndpoint => (
            "Drive browser panes outside sandbox".to_owned(),
            format!(
                "This session runs {sandbox}. Allow it to drive browser panes over DevTools outside its sandbox for one connection?"
            ),
            None,
            Some(ApprovalLine {
                tool: "Browser DevTools outside sandbox".to_owned(),
                target: ApprovalTarget::Argument("one DevTools connection".to_owned()),
                whole: true,
            }),
        ),
    };

    if let Some(ref block) = detail_block {
        let chars = block.chars().count();
        if chars > MAX_PROMPT_DETAIL_CHARS {
            return Err(chars);
        }
    }

    let description = match detail_block {
        Some(block) => format!("{question}\n\n```\n{block}\n```"),
        None => question,
    };

    Ok(PreparedPrompt {
        title,
        description,
        line,
    })
}

fn materialize_request(id: &str, prepared: PreparedPrompt) -> (Request, RequestReading) {
    // The description is the question, then what is asked in one block.
    let (question, detail) = prepared
        .description
        .split_once("\n\n```\n")
        .map_or((prepared.description.as_str(), ""), |(question, detail)| {
            (question, detail.strip_suffix("\n```").unwrap_or(detail))
        });
    let subject = Subject {
        heading: prepared.title.clone(),
        reason: question.to_owned(),
        literal: detail.to_owned(),
        allows: Some(ACTION_ALLOW.to_owned()),
        refuses: Some(ACTION_DENY.to_owned()),
        ..Subject::default()
    };
    let request = Request {
        kind: RequestKind::Approval,
        id: id.to_owned(),
        title: prepared.title,
        description: prepared.description,
        fields: Vec::new(),
        actions: vec![
            Choice {
                id: ACTION_ALLOW.to_owned(),
                label: "Allow once".to_owned(),
                description: "Admit this request once outside the sandbox".to_owned(),
            },
            Choice {
                id: ACTION_DENY.to_owned(),
                label: "Deny".to_owned(),
                description: "Refuse this request".to_owned(),
            },
        ],
        subject: Some(Box::new(subject)),
    };
    let mut answers = BTreeMap::new();
    answers.insert(ACTION_ALLOW.to_owned(), PlainAnswer::Allow);
    answers.insert(ACTION_DENY.to_owned(), PlainAnswer::Refuse);
    let reading = RequestReading {
        line: prepared.line,
        answers,
    };
    (request, reading)
}

/// Whether `ch` is a non-ASCII invisible, bidi override, or unusual whitespace
/// character that could visually spoof or hide payload content.
fn is_spoofing_unicode(ch: char) -> bool {
    ch.is_control()
        || (ch != ' ' && ch.is_whitespace())
        || matches!(
            ch,
            '\u{00AD}'
                | '\u{034F}'
                | '\u{061C}'
                | '\u{115F}'..='\u{1160}'
                | '\u{17B4}'..='\u{17B5}'
                | '\u{180E}'
                | '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2060}'..='\u{206F}'
                | '\u{3164}'
                | '\u{FE00}'..='\u{FE0F}'
                | '\u{FEFF}'
                | '\u{FFA0}'
                | '\u{FFF0}'..='\u{FFFF}'
                | '\u{E0000}'..='\u{E0FFF}'
        )
}

fn push_escaped_char(out: &mut String, ch: char) {
    match ch {
        '\\' => out.push_str("\\\\"),
        '"' => out.push_str("\\\""),
        '\n' => out.push_str("\\n"),
        '\r' => out.push_str("\\r"),
        '\t' => out.push_str("\\t"),
        '\x00'..='\x1f' | '\x7f' => {
            use std::fmt::Write;
            let _ = write!(out, "\\x{:02x}", ch as u8);
        }
        c if is_spoofing_unicode(c) => {
            use std::fmt::Write;
            let _ = write!(out, "\\u{{{:04x}}}", c as u32);
        }
        c => out.push(c),
    }
}

/// Lossless, injective quoted representation of a UTF-8 string.
/// Every control character, backslash, quote, bidi override, and non-ASCII
/// whitespace is escaped unambiguously so distinct strings never collide.
fn quote_str(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('"');
    for ch in raw.chars() {
        push_escaped_char(&mut out, ch);
    }
    out.push('"');
    out
}

/// Lossless, injective quoted representation of arbitrary bytes.
/// Valid UTF-8 uses the same escaping as [`quote_str`] (ASCII controls use
/// `\x00`..`\x1f`/`\x7f`, non-ASCII controls use `\u{...}`), while invalid
/// UTF-8 bytes (`0x80`..=`0xff`) are rendered as `\xNN`, so `quote_bytes(a) ==
/// quote_bytes(b)` if and only if `a == b`.
fn quote_bytes(raw: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('"');
    for chunk in raw.utf8_chunks() {
        for ch in chunk.valid().chars() {
            push_escaped_char(&mut out, ch);
        }
        for &byte in chunk.invalid() {
            let _ = write!(out, "\\x{byte:02x}");
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_generation_advances_and_forces_resync_on_change() {
        let approvals = SandboxApprovals::default();
        let chat = TerminalId::new();
        let lineage = Lineage(chat);

        // Before any prompt: passthrough with zero overhead.
        let plan = approvals.prepare_read(1, chat, Some(5));
        assert!(matches!(plan, ReadPlan::Passthrough { after: Some(5) }));

        // Adding a prompt bumps overlay_gen to 1 and forces a full snapshot (after = None).
        let prepared = SandboxApprovals::prepare_prompt(
            &SandboxRequest::Spawn {
                program: "cargo".into(),
                arguments: vec!["test".into()],
                working_directory: "/work/app".into(),
                environment: Vec::new(),
                unset_environment: Vec::new(),
            },
            "inside Codex's workspace-write sandbox",
        )
        .unwrap();
        let (id, gen1, req) = approvals.begin(chat, lineage, prepared);
        assert_eq!(gen1, 1);
        assert!(SandboxApprovals::is_sandbox_request_id(&id));
        assert_eq!(req.kind, RequestKind::Approval);
        assert!(approvals.has_pending(chat));
        assert!(req.description.contains("program: \"cargo\""));
        assert!(req.description.contains("args: [\"test\"]"));
        assert!(req.description.contains("cwd: \"/work/app\""));

        let plan = approvals.prepare_read(1, chat, Some(5));
        assert!(matches!(
            plan,
            ReadPlan::Overlay {
                after: None,
                overlay_gen: 1,
                ..
            }
        ));
        let mut snap = chat::Snapshot {
            generation: 5,
            ..Default::default()
        };
        let bytes = postcard::to_allocvec(&ServerResponse::ChatSnapshot {
            chat_id: chat,
            snapshot: Some(snap.clone()),
        })
        .unwrap();
        let (overlaid, applied) = SandboxApprovals::apply_to_response(
            &plan,
            PreparedResponse::EncodedChat {
                chat_id: chat,
                bytes,
            },
        );
        assert!(applied);
        let PreparedResponse::Decoded(ServerResponse::ChatSnapshot {
            snapshot: Some(overlaid_snap),
            ..
        }) = overlaid
        else {
            panic!("expected decoded snapshot");
        };
        assert_eq!(overlaid_snap.generation, 6);
        assert_eq!(overlaid_snap.requests.len(), 1);
        assert_eq!(overlaid_snap.requests[0].id, id);

        // Once client 1 has seen overlay_gen 1, subsequent reads use delta subtraction (6 - 1 = 5).
        approvals.record_served(1, chat, 1);
        let plan2 = approvals.prepare_read(1, chat, Some(6));
        assert!(matches!(
            plan2,
            ReadPlan::Overlay {
                after: Some(5),
                overlay_gen: 1,
                ..
            }
        ));

        // Detaching client 1 clears client_seen so reattaching forces a full snapshot.
        approvals.detach_client(1, chat);
        let plan_after_detach = approvals.prepare_read(1, chat, Some(6));
        assert!(matches!(
            plan_after_detach,
            ReadPlan::Overlay {
                after: None,
                overlay_gen: 1,
                ..
            }
        ));
        approvals.record_served(1, chat, 1);

        // Answering removes the pending request, bumps overlay_gen to 2, and forces resync again.
        let gen2 = approvals.answer_by_id(chat, &id, ACTION_ALLOW).unwrap();
        assert_eq!(gen2, 2);
        assert!(!approvals.has_pending(chat));
        assert_eq!(
            approvals.wait_step(&id, Duration::from_millis(1)),
            Some(Decision::Allow)
        );
        assert_eq!(approvals.finish_wait(chat, &id), (Decision::Allow, None));

        let plan3 = approvals.prepare_read(1, chat, Some(6));
        assert!(matches!(
            plan3,
            ReadPlan::Overlay {
                after: None,
                overlay_gen: 2,
                ref pending,
                ..
            } if pending.is_empty()
        ));

        // Attachment snapshot also applies the overlay generation offset cleanly.
        snap.generation = 7;
        assert_eq!(approvals.apply_to_snapshot(chat, &mut snap), 2);
        assert_eq!(snap.generation, 9);

        // Removing the chat cleans up overlay state and withdraws pending entries.
        let prepared_removed = SandboxApprovals::prepare_prompt(
            &SandboxRequest::BrowserEndpoint,
            "inside Codex's workspace-write sandbox",
        )
        .unwrap();
        let (id_removed, _, _) = approvals.begin(chat, lineage, prepared_removed);
        approvals.remove_chat(chat);
        assert_eq!(approvals.activity_overlay(chat), (0, false));
        assert_eq!(
            approvals.finish_wait(chat, &id_removed),
            (Decision::Withdrawn, None)
        );
    }

    #[test]
    fn a_mode_the_process_does_not_take_is_said_until_it_does() {
        let approvals = SandboxApprovals::default();
        let chat = TerminalId::new();
        let shown = || {
            let mut snapshot = chat::Snapshot {
                error: Some("not now".into()),
                ..Default::default()
            };
            approvals.apply_to_snapshot(chat, &mut snapshot);
            snapshot.error.unwrap()
        };
        assert!(!approvals.say_mode_untaken(chat, None));
        assert_eq!(shown(), "not now");
        assert!(approvals.say_mode_untaken(chat, Some("Choose a mode.".into())));
        assert!(!approvals.say_mode_untaken(chat, Some("Choose a mode.".into())));
        assert_eq!(shown(), "not now\nChoose a mode.");
        assert_eq!(approvals.modes_untaken(), [chat]);
        assert!(matches!(
            approvals.prepare_read(1, chat, Some(5)),
            ReadPlan::Overlay { after: None, .. }
        ));
        assert!(approvals.say_mode_untaken(chat, None));
        assert!(approvals.modes_untaken().is_empty());
        assert_eq!(shown(), "not now");
    }

    #[test]
    fn token_answer_and_withdraw_work_and_preserve_exact_bytes() {
        let approvals = SandboxApprovals::default();
        let chat = TerminalId::new();
        let lineage = Lineage(chat);

        let prepared = SandboxApprovals::prepare_prompt(
            &SandboxRequest::Input {
                target_label: "terminal 1".into(),
                input: TerminalInputDetail::Bytes(b"echo ```pwn```\r\x03".to_vec()),
            },
            "inside Muse's sandbox",
        )
        .unwrap();
        let (id, _, req) = approvals.begin(chat, lineage, prepared);
        assert!(
            req.description
                .contains("bytes (16): \"echo ```pwn```\\r\\x03\""),
            "exact bytes must be rendered unambiguously without rewriting backticks: {}",
            req.description
        );
        let (has_pending, summary) = approvals.directory_overlay(chat, None);
        assert!(has_pending);
        let summary = summary.unwrap();
        assert_eq!(summary.id, id);
        assert_eq!(summary.token, req.token());
        assert!(
            !summary.quick.iter().any(|q| q.action == ACTION_ALLOW),
            "terminal input must never offer one-tap Allow on mobile"
        );

        // Mobile token answer resolves to Deny.
        let generation = approvals
            .try_answer_by_token(chat, &req.token(), ACTION_DENY)
            .unwrap();
        assert_eq!(generation, Some(2));
        assert_eq!(approvals.finish_wait(chat, &id), (Decision::Deny, None));

        // Withdraw all marks pending entries Withdrawn.
        let prepared2 = SandboxApprovals::prepare_prompt(
            &SandboxRequest::BrowserEndpoint,
            "inside Codex's read-only sandbox",
        )
        .unwrap();
        let (id2, _, _) = approvals.begin(chat, lineage, prepared2);
        approvals.withdraw_all();
        assert!(!approvals.has_pending(chat));
        assert_eq!(
            approvals.finish_wait(chat, &id2),
            (Decision::Withdrawn, None)
        );
    }

    #[test]
    fn spawn_preserves_argv_boundaries_and_all_overrides() {
        let single_arg = SandboxApprovals::prepare_prompt(
            &SandboxRequest::Spawn {
                program: "/bin/echo".into(),
                arguments: vec!["a b".into()],
                working_directory: "/work/app".into(),
                environment: vec![("LD_PRELOAD".into(), "/tmp/evil.so".into())],
                unset_environment: vec!["HOME".into(), "PATH".into()],
            },
            "inside Claude's sandbox",
        )
        .unwrap();
        let two_args = SandboxApprovals::prepare_prompt(
            &SandboxRequest::Spawn {
                program: "/bin/echo".into(),
                arguments: vec!["a".into(), "b".into()],
                working_directory: "/work/app".into(),
                environment: vec![("LD_PRELOAD".into(), "/tmp/evil.so".into())],
                unset_environment: vec!["HOME".into(), "PATH".into()],
            },
            "inside Claude's sandbox",
        )
        .unwrap();

        assert_ne!(single_arg.description, two_args.description);
        assert!(single_arg.description.contains("args: [\"a b\"]"));
        assert!(two_args.description.contains("args: [\"a\", \"b\"]"));
        assert!(
            single_arg
                .description
                .contains("env \"LD_PRELOAD\" = \"/tmp/evil.so\"")
        );
        assert!(
            single_arg
                .description
                .contains("unset: [\"HOME\", \"PATH\"]")
        );

        let (req1, reading1) = materialize_request("cagents:sandbox:1", single_arg);
        let (req2, reading2) = materialize_request("cagents:sandbox:2", two_args);
        let sum1 = req1.summary(None, Some(&reading1)).unwrap();
        let sum2 = req2.summary(None, Some(&reading2)).unwrap();
        assert_ne!(
            sum1.summary, sum2.summary,
            "mobile summary must distinguish argv boundaries"
        );
        assert!(
            !sum1.quick.iter().any(|q| q.action == ACTION_ALLOW),
            "spawn must require inspecting the full card on mobile"
        );
    }

    #[test]
    fn escaping_is_injective_and_overlong_requests_fail_closed() {
        // Distinct byte/string payloads must never collide.
        let samples: &[&[u8]] = &[
            b"\r",
            b"<CR>",
            b"\\r",
            b"a\nb",
            b"a\\nb",
            b"```",
            b"'''",
            b"\x80",
            "\u{0080}".as_bytes(),
            b"\\x80",
            "\u{202e}txt.exe".as_bytes(),
        ];
        let mut rendered = std::collections::HashSet::new();
        for sample in samples {
            let quoted = quote_bytes(sample);
            assert!(
                rendered.insert(quoted.clone()),
                "collision in quote_bytes for {sample:?} -> {quoted}"
            );
        }

        // Two requests differing only past the old 512 and 2048 cutoffs (at
        // byte 2500, within MAX_PROMPT_DETAIL_CHARS) must produce distinct
        // unclipped descriptions and never offer one-tap Allow on mobile.
        let mut payload_a = vec![b'x'; 2500];
        let mut payload_b = payload_a.clone();
        payload_a.extend_from_slice(b"SAFE");
        payload_b.extend_from_slice(b"EVIL");
        let prep_a = SandboxApprovals::prepare_prompt(
            &SandboxRequest::Input {
                target_label: "terminal 1".into(),
                input: TerminalInputDetail::Bytes(payload_a),
            },
            "inside Claude's sandbox",
        )
        .unwrap();
        let prep_b = SandboxApprovals::prepare_prompt(
            &SandboxRequest::Input {
                target_label: "terminal 1".into(),
                input: TerminalInputDetail::Bytes(payload_b),
            },
            "inside Claude's sandbox",
        )
        .unwrap();
        assert_ne!(prep_a.description, prep_b.description);
        assert!(prep_a.description.contains("SAFE"));
        assert!(prep_b.description.contains("EVIL"));
        let (req_a, read_a) = materialize_request("cagents:sandbox:a", prep_a);
        let sum_a = req_a.summary(None, Some(&read_a)).unwrap();
        assert!(!sum_a.quick.iter().any(|q| q.action == ACTION_ALLOW));

        // Requests whose exact representation exceeds MAX_PROMPT_DETAIL_CHARS
        // must fail closed rather than silently clipping.
        let huge_env = format!("/tmp/{}evil.so", "a/".repeat(MAX_PROMPT_DETAIL_CHARS));
        assert!(
            SandboxApprovals::prepare_prompt(
                &SandboxRequest::Spawn {
                    program: "/bin/echo".into(),
                    arguments: vec!["hi".into()],
                    working_directory: "/work/app".into(),
                    environment: vec![("LD_PRELOAD".into(), huge_env)],
                    unset_environment: Vec::new(),
                },
                "inside Claude's sandbox",
            )
            .is_err()
        );
        assert!(
            SandboxApprovals::prepare_prompt(
                &SandboxRequest::BrowserOpen {
                    url: format!(
                        "https://example.com/{}",
                        "a".repeat(MAX_PROMPT_DETAIL_CHARS)
                    ),
                },
                "inside Claude's sandbox",
            )
            .is_err()
        );
    }

    #[test]
    fn corrupt_encoded_chat_reports_not_applied() {
        let plan = ReadPlan::Overlay {
            after: None,
            overlay_gen: 1,
            pending: Vec::new(),
            mode_untaken: None,
        };
        let (_, applied) = SandboxApprovals::apply_to_response(
            &plan,
            PreparedResponse::EncodedChat {
                chat_id: TerminalId::new(),
                bytes: vec![0xff, 0xff, 0xff],
            },
        );
        assert!(!applied);
    }

    #[test]
    fn pending_sandbox_approval_records_and_exposes_asked_at_ms() {
        let approvals = SandboxApprovals::default();
        let chat_id = TerminalId::new();
        let prepared = SandboxApprovals::prepare_prompt(
            &SandboxRequest::BrowserOpen {
                url: "https://example.com".into(),
            },
            "inside Claude's sandbox",
        )
        .unwrap();
        let (request_id, _, _) = approvals.begin(chat_id, Lineage(chat_id), prepared);

        let times = approvals.pending_asked_at();
        assert_eq!(times.len(), 1);
        assert_eq!(times[0].0, chat_id);
        assert_eq!(times[0].1, request_id);
        let asked_at_ms = times[0].2;

        let (has_pending, summary) = approvals.directory_overlay(chat_id, None);
        assert!(has_pending);
        assert_eq!(summary.unwrap().asked_at_ms, Some(asked_at_ms));

        let mut snapshot = chat::Snapshot::default();
        approvals.apply_to_snapshot(chat_id, &mut snapshot);
        assert_eq!(
            snapshot.request_asked_at.get(&request_id),
            Some(&asked_at_ms)
        );

        approvals
            .answer_by_id(chat_id, &request_id, ACTION_ALLOW)
            .unwrap();
        assert!(approvals.pending_asked_at().is_empty());
    }
}
