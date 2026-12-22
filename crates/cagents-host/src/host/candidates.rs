//! Explicit candidate requests. Git discovery runs on the connection's
//! thread without holding host state, the candidate store or admission.

mod git;
mod item_store;
mod items;
mod run_store;
pub(super) mod runs;
mod steward_store;
mod store;

use crate::digest::sha256_hex;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt::Write,
    path::{Component, Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use uuid::Uuid;

use crate::{
    agent_execution::{Authority, Lineage, Origin},
    candidates::{
        Candidate, CandidateId, Event, EventKind, Feedback, FeedbackDelivery, FeedbackDestination,
        FeedbackReceipt, ListFilter, ListRow, ListRowsPage, MAX_LIMIT, MAX_TEXT_BYTES, Request,
        Response, Revision, SessionStatus, State, StewardQueueItem, StewardRequest,
        StewardResponse, StewardStatus, StewardWaitReason,
    },
    model::{ChannelId, ChannelTitleSource, MessageId, ProjectKind, TerminalId},
    terminal_ipc::{ProtocolError, ProtocolErrorCode, ServerMessage},
    workspace_model::ModelEdit,
};

use super::{
    agent_execution, client, control_gate, model::Registry, state::SharedHost, workspace,
};

#[derive(Clone)]
pub(super) struct Handle(Arc<Inner>);

struct Inner {
    store: Mutex<store::Store>,
    /// Last `Store` revision already broadcast via `ServerMessage::CandidatesChanged`.
    last_notified: AtomicU64,
    /// Each candidate can have one feedback handoff underway. A concurrent
    /// caller can retry without blocking reads or another candidate.
    handing_off: Mutex<HashSet<CandidateId>>,
    epoch: Uuid,
    refresh: Mutex<Refresh>,
}

struct NotifyGuard<'a> {
    handle: &'a Handle,
    host: &'a SharedHost,
}

impl Drop for NotifyGuard<'_> {
    fn drop(&mut self) {
        self.handle.notify_if_changed(self.host);
    }
}

const REFRESH_INTERVAL: Duration = Duration::from_secs(10);

type PullRequestWorktree = (PathBuf, PathBuf, String);

struct Refresh {
    /// None while the daemon is checking Git. Concurrent requests reuse the
    /// current revision while the probe runs on its own thread.
    next: Option<Instant>,
    pull_requests: Vec<PullRequestWorktree>,
    missing_worktrees: HashSet<CandidateId>,
    roster: Option<Arc<agent_execution::candidates::Roster>>,
    closed_diffs: BTreeMap<CandidateId, ClosedDiff>,
}

struct ClosedDiff {
    project: PathBuf,
    tips: Option<(String, String)>,
}

pub(super) fn invalid(error: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::InvalidRequest, error, false)
}

/// Settle feedback interrupted between its candidate-store and workspace
/// writes before handing the mailbox to the courier. This never sends it.
pub(super) fn repair_pending_feedback(host: &SharedHost) {
    if let Some(candidates) = host.services().candidates()
        && let Err(error) = candidates.repair_pending_feedback(host)
    {
        tracing::warn!(%error, "could not inspect interrupted candidate feedback");
    }
}

impl Handle {
    pub(super) fn open() -> Result<Self, String> {
        let dirs = crate::instance::project_dirs().ok_or("The data directory is unavailable")?;
        Self::at(&dirs.data_dir().join("candidates.sqlite3"))
    }

    fn at(path: &Path) -> Result<Self, String> {
        let store = store::Store::open(path)?;
        let initial_revision = store.revision();
        Ok(Self(Arc::new(Inner {
            store: Mutex::new(store),
            last_notified: AtomicU64::new(initial_revision),
            handing_off: Mutex::new(HashSet::new()),
            epoch: Uuid::new_v4(),
            refresh: Mutex::new(Refresh {
                next: Some(Instant::now()),
                pull_requests: Vec::new(),
                missing_worktrees: HashSet::new(),
                roster: None,
                closed_diffs: BTreeMap::new(),
            }),
        })))
    }

    fn notify_guard<'a>(&'a self, host: &'a SharedHost) -> NotifyGuard<'a> {
        NotifyGuard { handle: self, host }
    }

    /// Broadcasts `ServerMessage::CandidatesChanged` once whenever `Store`'s
    /// monotonic revision has advanced past `last_notified`. Must be called
    /// without holding `self.0.store` or `self.0.refresh`.
    fn notify_if_changed(&self, host: &SharedHost) {
        let current = self.store().revision();
        let previous = self.0.last_notified.fetch_max(current, Ordering::AcqRel);
        if current > previous {
            host.watchers()
                .notify_window_watchers(ServerMessage::CandidatesChanged);
        }
    }

    fn store(&self) -> MutexGuard<'_, store::Store> {
        self.0
            .store
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    pub(super) fn author_lineages(&self) -> Result<std::collections::BTreeSet<String>, String> {
        self.store().author_lineages()
    }

    pub(super) fn revision(&self, host: &SharedHost) -> Revision {
        self.refresh_if_due(host);
        Revision {
            epoch: self.0.epoch,
            sequence: self.store().revision(),
        }
    }

    /// Processes a capability-gated `candidate.steward.v1` request.
    /// All mutations require user authority (`actor.require_user()`).
    pub(super) fn process_steward(
        &self,
        host: &SharedHost,
        authority: Authority,
        request: StewardRequest,
    ) -> Result<StewardResponse, ProtocolError> {
        let _notify = self.notify_guard(host);
        match request {
            StewardRequest::Status { project } => {
                let project = project
                    .as_deref()
                    .map(canonical_project_filter)
                    .transpose()
                    .map_err(invalid)?;
                // Query all active rows first so per-automation queue positions
                // remain accurate even when filtering by one project.
                let rows = self.store().steward_status_rows(None).map_err(invalid)?;
                let items = project_steward_status(host, rows, project.as_deref());
                Ok(StewardResponse::Status(items))
            }
            StewardRequest::History { candidate } => {
                let _ = self.store().candidate(candidate).map_err(invalid)?;
                let history = self.store().steward_history(candidate).map_err(invalid)?;
                Ok(StewardResponse::History(history))
            }
            StewardRequest::Queue {
                candidate,
                mode,
                attempt,
                automation,
            } => {
                client::ensure_control_open(host)?;
                actor(host, &authority)?
                    .require_user()
                    .map_err(permission_denied)?;
                if attempt.is_nil() {
                    return Err(invalid("Use a nonempty stewarding attempt ID"));
                }
                // Check idempotent retry before automation/git checks so a
                // transport retry succeeds even if the automation or checkout
                // changed after the first call committed.
                if let Some(existing) = self.store().steward_attempt(attempt).map_err(invalid)? {
                    if existing.candidate == candidate
                        && existing.mode == mode
                        && existing.automation == Some(automation)
                    {
                        return Ok(StewardResponse::Attempt(Box::new(existing)));
                    }
                    return Err(invalid(
                        "That stewarding attempt ID already names different work",
                    ));
                }
                let record = self.store().candidate(candidate).map_err(invalid)?;
                let bound = validate_steward_automation(host, automation, &record.project)
                    .map_err(invalid)?;
                // Capture Git/checkout snapshot outside the control gate so
                // Git I/O cannot block daemon shutdown or upgrade admission.
                let snapshot = capture_steward_snapshot(&record, true).map_err(invalid)?;
                let gate = client::control_gate(host);
                let _admitted = gate
                    .shared_or_exit()
                    .ok_or_else(ProtocolError::daemon_shutdown_committed)?;
                client::ensure_control_open(host)?;
                let (_, attempt_row) = self
                    .store()
                    .queue_steward_attempt(candidate, mode, attempt, Some(bound), &snapshot)
                    .map_err(invalid)?;
                Ok(StewardResponse::Attempt(Box::new(attempt_row)))
            }
            StewardRequest::Cancel { candidate, attempt } => {
                let gate = client::control_gate(host);
                let _admitted = gate
                    .shared_or_exit()
                    .ok_or_else(ProtocolError::daemon_shutdown_committed)?;
                client::ensure_control_open(host)?;
                actor(host, &authority)?
                    .require_user()
                    .map_err(permission_denied)?;
                if attempt.is_nil() {
                    return Err(invalid("Use a nonempty stewarding attempt ID"));
                }
                let cancelled = self
                    .store()
                    .cancel_steward_attempt(candidate, attempt)
                    .map_err(invalid)?;
                Ok(StewardResponse::Attempt(Box::new(cancelled)))
            }
            StewardRequest::Retry {
                candidate,
                previous_attempt,
                new_attempt,
                automation,
            } => {
                client::ensure_control_open(host)?;
                actor(host, &authority)?
                    .require_user()
                    .map_err(permission_denied)?;
                if previous_attempt.is_nil() || new_attempt.is_nil() {
                    return Err(invalid("Use nonempty stewarding attempt IDs"));
                }
                if previous_attempt == new_attempt {
                    return Err(invalid("Retry requires a new stewarding attempt ID"));
                }
                let previous = self
                    .store()
                    .steward_attempt(previous_attempt)
                    .map_err(invalid)?
                    .ok_or_else(|| {
                        invalid(format!(
                            "Previous steward attempt {previous_attempt} was not found"
                        ))
                    })?;
                if previous.candidate != candidate {
                    return Err(invalid(
                        "That stewarding attempt belongs to a different candidate",
                    ));
                }
                let automation_id = match automation {
                    Some(id) => id,
                    None => previous.automation.ok_or_else(|| {
                        invalid("Choose a candidate steward automation before retrying")
                    })?,
                };
                if let Some(existing) =
                    self.store().steward_attempt(new_attempt).map_err(invalid)?
                {
                    if existing.candidate == candidate
                        && existing.mode == previous.mode
                        && existing.automation == Some(automation_id)
                    {
                        return Ok(StewardResponse::Attempt(Box::new(existing)));
                    }
                    return Err(invalid(
                        "That retry attempt ID already names different work",
                    ));
                }
                let record = self.store().candidate(candidate).map_err(invalid)?;
                let bound = validate_steward_automation(host, automation_id, &record.project)
                    .map_err(invalid)?;
                let snapshot = capture_steward_snapshot(&record, true).map_err(invalid)?;
                let gate = client::control_gate(host);
                let _admitted = gate
                    .shared_or_exit()
                    .ok_or_else(ProtocolError::daemon_shutdown_committed)?;
                client::ensure_control_open(host)?;
                let retried = self
                    .store()
                    .retry_steward_attempt(
                        candidate,
                        previous_attempt,
                        new_attempt,
                        bound,
                        &snapshot,
                    )
                    .map_err(invalid)?;
                Ok(StewardResponse::Attempt(Box::new(retried)))
            }
            StewardRequest::ApplyToBacklog {
                automation,
                candidates,
            } => {
                client::ensure_control_open(host)?;
                actor(host, &authority)?
                    .require_user()
                    .map_err(permission_denied)?;
                if candidates.is_empty() {
                    return Err(invalid("Select at least one backlog candidate to bind"));
                }
                if candidates.len() > MAX_LIMIT as usize {
                    return Err(invalid(format!(
                        "Select at most {MAX_LIMIT} backlog candidates at once"
                    )));
                }
                let (bound, target_project) =
                    load_steward_automation(host, automation).map_err(invalid)?;
                let mut seen = HashSet::new();
                let mut bindings = Vec::with_capacity(candidates.len());
                for candidate_id in candidates {
                    if !seen.insert(candidate_id) {
                        continue;
                    }
                    let Some(record) = self
                        .store()
                        .pending_backlog_candidate(candidate_id)
                        .map_err(invalid)?
                    else {
                        continue;
                    };
                    check_steward_project_scope(target_project.as_deref(), &record.project)
                        .map_err(invalid)?;
                    let snapshot = capture_steward_snapshot(&record, true).map_err(invalid)?;
                    bindings.push((candidate_id, snapshot));
                }
                if bindings.is_empty() {
                    return Ok(StewardResponse::Applied(Vec::new()));
                }
                let gate = client::control_gate(host);
                let _admitted = gate
                    .shared_or_exit()
                    .ok_or_else(ProtocolError::daemon_shutdown_committed)?;
                client::ensure_control_open(host)?;
                let applied = self
                    .store()
                    .apply_automation_to_backlog(bound, &bindings)
                    .map_err(invalid)?;
                Ok(StewardResponse::Applied(applied))
            }
        }
    }

    fn refresh_if_due(&self, host: &SharedHost) {
        {
            let mut refresh = self.0.refresh.lock().unwrap_or_else(|p| p.into_inner());
            if refresh.next.is_none_or(|next| next > Instant::now()) {
                return;
            }
            refresh.next = None;
        }
        let handle = self.clone();
        let host = Arc::downgrade(host);
        // Polling a revision transfers no candidate pages and does not wait
        // for Git. Multiple windows share one check, only while somebody asks.
        let result = thread::Builder::new()
            .name("candidate-refresh".into())
            .spawn(move || {
                let _probe = RefreshProbe { handle: &handle };
                if let Some(host) = host.upgrade() {
                    handle.refresh_observations(&host);
                }
            });
        if let Err(error) = result {
            drop(RefreshProbe { handle: self });
            tracing::warn!(%error, "could not start candidate refresh");
        }
    }

    fn refresh_observations(&self, host: &SharedHost) {
        let _notify = self.notify_guard(host);
        let candidates = match self.store().active() {
            Ok(candidates) => candidates,
            Err(error) => {
                tracing::debug!(%error, "could not read active candidates");
                return;
            }
        };
        let mut seen = HashMap::new();
        let missing_worktrees = candidates
            .iter()
            .filter_map(|candidate| {
                let gone = seen
                    .entry((&candidate.project, &candidate.worktree))
                    .or_insert_with(|| {
                        !git::worktree_exists(&candidate.project, &candidate.worktree)
                    });
                gone.then_some(candidate.id)
            })
            .collect();
        let pull_requests = pull_request_worktrees(host, None);
        let roster = agent_execution::candidates::Roster::read(host);
        let mut refresh = self.0.refresh.lock().unwrap_or_else(|p| p.into_inner());
        let activity_changed = refresh.roster.as_deref().map_or_else(
            || roster.differs_for(&Default::default(), &candidates),
            |previous| roster.differs_for(previous, &candidates),
        );
        if refresh.roster.as_deref() != Some(&roster) {
            refresh.roster = Some(Arc::new(roster));
        }
        if activity_changed
            || refresh.pull_requests != pull_requests
            || refresh.missing_worktrees != missing_worktrees
        {
            refresh.pull_requests = pull_requests;
            refresh.missing_worktrees = missing_worktrees;
            self.store().invalidate();
        }
        drop(refresh);
        self.backfill_closed_stats(host);
        self.observe_listed(host, &candidates);
    }

    pub(super) fn list_filtered(
        &self,
        host: &SharedHost,
        mut filter: ListFilter,
        before: Option<i64>,
        limit: u16,
    ) -> Result<ListRowsPage, ProtocolError> {
        check_page(before, limit).map_err(invalid)?;
        filter.project = filter
            .project
            .map(project_key)
            .transpose()
            .map_err(invalid)?;
        let pull_requests = filter.has_pull_request.map_or_else(Vec::new, |_| {
            pull_request_worktrees(host, filter.project.as_deref())
        });
        let page = self
            .store()
            .list_filtered(&filter, before, limit.into(), &pull_requests)
            .map_err(invalid)?;
        let rows = self.project_list_rows(host, page.candidates)?;
        self.refresh_if_due(host);
        Ok(ListRowsPage {
            rows,
            earlier: page.earlier,
        })
    }

    fn repair_pending_feedback(&self, host: &SharedHost) -> Result<(), String> {
        let _notify = self.notify_guard(host);
        let pending = self.store().pending_feedback()?;
        if pending.is_empty() {
            return Ok(());
        }
        let registry = agent_execution::registry(host)?;
        for (id, sequence) in pending {
            let repair = || {
                let id = id
                    .parse::<CandidateId>()
                    .map_err(|error| error.to_string())?;
                // During deferred workspace reopening a client may already
                // be retrying. Check the saved event after taking its guard.
                let Ok(_handoff) = self.reserve_handoff(id) else {
                    return Ok::<(), String>(());
                };
                let event = self.store().feedback_event(sequence)?;
                let EventKind::Feedback {
                    id: feedback_id,
                    feedback,
                    destination,
                    delivery: FeedbackDelivery::Pending,
                } = &event.kind
                else {
                    return Ok(());
                };
                let candidate = self.store().candidate(id)?;
                // The event was validated before it was stored. Its title may
                // have changed since then, and does not identify the feedback.
                let text = feedback_text_with_title(id, "", feedback)?;
                let delivery = match destination {
                    FeedbackDestination::Author => {
                        if let Some(author) = &candidate.author {
                            let message = MessageId::from_uuid(*feedback_id);
                            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
                            agent_execution::candidates::previous_author_feedback(
                                &registry, author, message, &text,
                            )?
                        } else {
                            None
                        }
                    }
                    FeedbackDestination::NewSession { provider, account } => {
                        agent_execution::candidates::previous_new_feedback(
                            host,
                            &candidate,
                            *feedback_id,
                            &text,
                            *provider,
                            account.as_ref(),
                        )?
                    }
                }
                .unwrap_or_else(|| {
                    FeedbackDelivery::Failed(
                        "Could not confirm feedback delivery after the daemon restarted. Try again.".into(),
                    )
                });
                self.store().finish_feedback(id, event, delivery)?;
                Ok(())
            };
            if let Err(error) = repair() {
                tracing::warn!(candidate = %id, sequence, %error, "could not repair candidate feedback");
            }
        }
        Ok(())
    }

    pub(super) fn process(
        &self,
        host: &SharedHost,
        authority: Authority,
        request: Request,
    ) -> Result<Response, ProtocolError> {
        let _notify = self.notify_guard(host);
        match request {
            Request::List {
                project,
                before,
                limit,
            } => {
                check_page(before, limit).map_err(invalid)?;
                let project = project.map(project_key).transpose().map_err(invalid)?;
                let read = || {
                    self.store()
                        .list(project.as_deref(), before, limit.into())
                        .map_err(invalid)
                };
                let mut page = read()?;
                // New commits mark a candidate updated in the list, not only
                // once its timeline is read. The list keeps its order, so
                // each page observes its own candidates and is read again
                // only when one moved.
                if self.observe_listed(host, &page.candidates) {
                    page = read()?;
                }
                project_status(host, &mut page.candidates);
                return Ok(Response::List(page));
            }
            Request::Show { id } => {
                let candidate = self.store().candidate(id).map_err(invalid)?;
                return Ok(read_candidate(host, candidate));
            }
            Request::Timeline { id, before, limit } => {
                check_page(before, limit).map_err(invalid)?;
                let candidate = self.store().candidate(id).map_err(invalid)?;
                if before.is_none() {
                    self.observe(host, &candidate);
                }
                let mut page = self
                    .store()
                    .timeline(id, before, limit.into())
                    .map_err(invalid)?;
                // Show the authoring agent's link on its live session, which
                // differs from the original after its conversation resumed.
                let author = candidate.author.as_ref().and_then(|author| {
                    Some((
                        author.session,
                        agent_execution::candidates::live_author(host, author)?,
                    ))
                });
                if let Some((original, live)) = author {
                    for event in &mut page.events {
                        if let EventKind::SessionLinked {
                            agent: None,
                            session: session @ Some(_),
                            ..
                        } = &mut event.kind
                            && *session == Some(original)
                        {
                            *session = Some(live);
                        }
                    }
                }
                // A launch can be accepted while it still has no provider
                // session. Resolve the managed agent on read to follow it.
                let registry = agent_execution::registry(host).ok();
                let registry = registry
                    .as_ref()
                    .map(|registry| registry.lock().unwrap_or_else(|p| p.into_inner()));
                for event in &mut page.events {
                    if let Some(registry) = &registry {
                        project_feedback(registry, event);
                    }
                    if let EventKind::SessionLinked {
                        agent: Some(agent),
                        session,
                        status,
                    } = &mut event.kind
                        && let Some(registry) = &registry
                        && let Ok(agent) = registry.agent(*agent)
                    {
                        *session = agent.session.map(|session| session.id()).or(*session);
                        if session.is_none()
                            && (agent.closed
                                || registry
                                    .latest_agent_run(agent.id)
                                    .is_ok_and(|run| run.state.is_terminal()))
                        {
                            *status = SessionStatus::Ended;
                        }
                    }
                }
                drop(registry);
                let statuses = agent_execution::candidates::statuses(
                    host,
                    page.events.iter().filter_map(|event| match event.kind {
                        EventKind::SessionLinked { session, .. } => session,
                        _ => None,
                    }),
                );
                for event in &mut page.events {
                    if let EventKind::SessionLinked {
                        session: Some(session),
                        status,
                        ..
                    } = &mut event.kind
                    {
                        *status = statuses
                            .get(session)
                            .copied()
                            .unwrap_or(SessionStatus::Ended);
                    }
                }
                return Ok(Response::Timeline(page));
            }
            Request::ByChannel { channel } => {
                let mut candidate = self.store().by_channel(channel).map_err(invalid)?;
                if let Some(candidate) = &mut candidate {
                    project_status(host, std::slice::from_mut(candidate));
                }
                return Ok(Response::ByChannel(
                    candidate
                        .filter(|candidate| candidate.channel.is_some())
                        .map(Box::new),
                ));
            }
            Request::Create {
                id,
                title,
                description,
                directory,
                base_branch,
            } => {
                let candidate = self.create(
                    host,
                    &authority,
                    Creation {
                        id,
                        title,
                        description,
                        directory,
                        base_branch,
                    },
                )?;
                return Ok(read_candidate(host, candidate));
            }
            Request::Queue { id, mode, attempt } => {
                client::ensure_control_open(host)?;
                actor(host, &authority)?
                    .require_user()
                    .map_err(permission_denied)?;
                if attempt.is_nil() {
                    return Err(invalid("Use a nonempty stewarding attempt ID"));
                }
                let current = self.store().candidate(id).map_err(invalid)?;
                let snapshot = capture_steward_snapshot(&current, false).map_err(invalid)?;
                let gate = client::control_gate(host);
                let _admitted = gate
                    .shared_or_exit()
                    .ok_or_else(ProtocolError::daemon_shutdown_committed)?;
                client::ensure_control_open(host)?;
                let candidate = self
                    .store()
                    .queue_steward_attempt(id, mode, attempt, None, &snapshot)
                    .map(|(candidate, _)| candidate)
                    .map_err(invalid)?;
                return Ok(read_candidate(host, candidate));
            }
            _ => {}
        }

        let gate = client::control_gate(host);
        let _admitted = gate
            .shared_or_exit()
            .ok_or_else(ProtocolError::daemon_shutdown_committed)?;
        client::ensure_control_open(host)?;
        let actor = actor(host, &authority)?;
        let closing = matches!(
            request,
            Request::Discard { .. }
                | Request::Promote { .. }
                | Request::FinishStewarding {
                    pull_request: Some(_),
                    ..
                }
        );
        let candidate = match request {
            Request::Update {
                id,
                title,
                description,
            } => {
                if let Some(title) = &title {
                    validate_title(title).map_err(invalid)?;
                }
                if let Some(description) = &description {
                    validate_text(description, false).map_err(invalid)?;
                }
                self.edit_as_participant(host, actor, id, |candidate| {
                    let mut changed = false;
                    if let Some(title) = title.filter(|title| *title != candidate.title) {
                        candidate.title = title;
                        changed = true;
                    }
                    if let Some(description) =
                        description.filter(|description| *description != candidate.description)
                    {
                        candidate.description = description;
                        changed = true;
                    }
                    Ok(if changed {
                        vec![EventKind::Edited]
                    } else {
                        vec![]
                    })
                })
            }
            Request::Comment { id, text } => {
                validate_text(&text, true).map_err(invalid)?;
                self.edit_as_participant(host, actor, id, |_| {
                    Ok(vec![EventKind::Comment {
                        session: actor.session(),
                        text,
                    }])
                })
            }
            Request::Discard { id } => self.store().edit(id, |candidate| {
                actor.require_author(candidate)?;
                transition(candidate, State::Discarded, vec![])
            }),
            Request::Promote { id, pull_request } => {
                validate_pr(&pull_request).map_err(invalid)?;
                self.edit_as_participant(host, actor, id, |candidate| {
                    promote(candidate, pull_request, vec![])
                })
            }
            Request::MarkViewed { id, through_ms } => {
                actor.require_user().map_err(permission_denied)?;
                self.store().edit(id, |candidate| {
                    let viewed = through_ms.min(candidate.updated_ms);
                    candidate.last_viewed_ms =
                        Some(candidate.last_viewed_ms.unwrap_or(0).max(viewed));
                    Ok(vec![])
                })
            }
            Request::Queue { .. } => unreachable!("handled before control gate"),
            Request::FinishStewarding {
                id,
                attempt,
                detail,
                pull_request,
            } => {
                actor.require_user().map_err(permission_denied)?;
                if let Some(detail) = &detail {
                    validate_text(detail, true).map_err(invalid)?;
                }
                if let Some(url) = &pull_request {
                    validate_pr(url).map_err(invalid)?;
                }
                self.store().edit(id, |candidate| {
                    if !matches!(candidate.state, State::Queued { attempt: active, .. } if active == attempt) {
                        return Err("The candidate is no longer queued for that stewarding attempt".into());
                    }
                    let events = vec![EventKind::StewardingFinished { attempt, detail }];
                    match pull_request {
                        Some(url) => promote(candidate, url, events),
                        None => transition(candidate, State::Open, events),
                    }
                })
            }
            Request::EnsureChannel { id } => {
                actor.require_user().map_err(permission_denied)?;
                let _pending = self.reserve_handoff(id)?;
                let candidate = self.store().candidate(id).map_err(invalid)?;
                self.channel(host, &candidate).map_err(invalid)?;
                self.store().candidate(id)
            }
            Request::Feedback {
                id,
                feedback_id,
                feedback,
                destination,
            } => {
                actor.require_user().map_err(permission_denied)?;
                let _pending = self.reserve_handoff(id)?;
                return self
                    .feedback(host, id, feedback_id, feedback, destination)
                    .map(Response::Feedback)
                    .map_err(invalid);
            }
            Request::List { .. }
            | Request::Show { .. }
            | Request::Timeline { .. }
            | Request::ByChannel { .. }
            | Request::Create { .. } => unreachable!("handled above"),
        }
        .map_err(invalid)?;
        drop(_admitted);
        let candidate = if closing {
            self.observe(host, &candidate);
            self.store().candidate(candidate.id).map_err(invalid)?
        } else {
            candidate
        };
        Ok(read_candidate(host, candidate))
    }

    fn edit_as_participant(
        &self,
        host: &SharedHost,
        actor: Actor,
        id: CandidateId,
        edit: impl FnOnce(&mut Candidate) -> Result<Vec<EventKind>, String>,
    ) -> Result<Candidate, String> {
        let candidate = self.store().candidate(id)?;
        let channel = actor.require_participant(host, &candidate)?;
        self.store().edit(id, |candidate| {
            // The person may have replaced the candidate's channel while we
            // resolved the session's workspace placement.
            if channel.is_some_and(|channel| candidate.channel != Some(channel)) {
                return Err(PARTICIPANT_REQUIRED.into());
            }
            edit(candidate)
        })
    }

    fn create(
        &self,
        host: &SharedHost,
        authority: &Authority,
        creation: Creation,
    ) -> Result<Candidate, ProtocolError> {
        let Creation {
            id,
            title,
            description,
            directory,
            base_branch,
        } = creation;
        if id.is_nil() {
            return Err(invalid("Use a nonempty candidate ID"));
        }
        validate_title(&title)
            .and_then(|()| validate_text(&description, false))
            .map_err(invalid)?;
        let actor = actor(host, authority)?;
        let encoded = serde_json::to_vec(&(
            &title,
            &description,
            &directory,
            &base_branch,
            actor.session(),
        ))
        .map_err(|error| invalid(error.to_string()))?;
        let key = sha256_hex(encoded);
        if let Some(existing) = self.store().created(id, &key).map_err(invalid)? {
            return Ok(existing);
        }
        let author = agent_execution::candidates::author(host, authority).map_err(invalid)?;
        let directory = match directory {
            Some(directory) => directory,
            None => agent_execution::candidates::author_directory(
                host,
                actor
                    .session()
                    .ok_or_else(|| invalid("Supply the candidate's working directory"))?,
            )
            .map_err(invalid)?,
        };
        let checkout = git::checkout(&directory, base_branch.as_deref()).map_err(invalid)?;
        if checkout.worktree.to_str().is_none() {
            return Err(invalid("The worktree path must be UTF-8"));
        }
        let gate = client::control_gate(host);
        let now = crate::chat::now_ms()
            .ok_or_else(|| invalid("The system clock is before the Unix epoch"))?;
        let candidate = {
            let _admitted = gate
                .shared_or_exit()
                .ok_or_else(ProtocolError::daemon_shutdown_committed)?;
            client::ensure_control_open(host)?;
            if !matches!(actor, Actor::User) {
                self::actor(host, authority)?;
            }
            self.store()
                .create(
                    Candidate {
                        id,
                        title,
                        description,
                        project: checkout.project,
                        worktree: checkout.worktree,
                        branch: checkout.branch,
                        base_branch: checkout.base_branch,
                        author,
                        created_ms: now,
                        updated_ms: now,
                        state: State::Open,
                        channel: None,
                        last_viewed_ms: None,
                        worktree_gone: false,
                        session_ended: false,
                    },
                    &key,
                )
                .map_err(invalid)?
        };
        self.observe(host, &candidate);
        self.store().candidate(id).map_err(invalid)
    }

    /// Record new commits and diff totals for the active candidates listed.
    /// Unchanged comparisons share the project's batched ref reads and never re-diff.
    fn observe_listed(&self, host: &SharedHost, candidates: &[Candidate]) -> bool {
        let mut by_project: HashMap<&Path, Vec<&Candidate>> = HashMap::new();
        for candidate in candidates {
            if matches!(candidate.state, State::Open | State::Queued { .. }) {
                by_project
                    .entry(&candidate.project)
                    .or_default()
                    .push(candidate);
            }
        }
        let metadata = self
            .store()
            .row_metadata(by_project.values().flatten().map(|candidate| candidate.id));
        let metadata = match metadata {
            Ok(metadata) => metadata,
            Err(error) => {
                tracing::debug!(%error, "could not read candidate comparison cache");
                return false;
            }
        };
        let mut moved = false;
        for (project, candidates) in by_project {
            let branches: Vec<(&str, &str)> = candidates
                .iter()
                .map(|candidate| (candidate.branch.as_str(), candidate.base_branch.as_str()))
                .collect();
            let tips = match git::tips(project, &branches) {
                Ok(tips) => tips,
                Err(error) => {
                    tracing::debug!(project = %project.display(), %error, "could not read candidate tips");
                    continue;
                }
            };
            for (candidate, tips) in candidates.into_iter().zip(tips) {
                // A branch that no longer resolves keeps its recorded history.
                if let Some(tips) = tips
                    && let Some(metadata) = metadata.get(&candidate.id)
                {
                    moved |= self.observe_resolved(host, candidate, tips, metadata);
                }
            }
        }
        moved
    }

    fn observe(&self, host: &SharedHost, candidate: &Candidate) {
        let result = (|| {
            let metadata = self.store().row_metadata(std::iter::once(candidate.id))?;
            let Some(metadata) = metadata.get(&candidate.id) else {
                return Ok(());
            };
            let comparisons = git::tips(
                &candidate.project,
                &[(&candidate.branch, &candidate.base_branch)],
            )?;
            if let Some(tips) = comparisons.into_iter().next().flatten() {
                self.observe_resolved(host, candidate, tips, metadata);
            }
            Ok::<(), String>(())
        })();
        if let Err(error) = result {
            tracing::debug!(candidate = %candidate.id, %error, "could not refresh candidate commits");
        }
    }

    fn observe_resolved(
        &self,
        host: &SharedHost,
        candidate: &Candidate,
        tips: (String, String),
        metadata: &store::RowMetadata,
    ) -> bool {
        if metadata.tips.as_ref() == Some(&tips) && metadata.diff_checked {
            return false;
        }
        let result = (|| {
            let observed = git::observe_tips(&candidate.project, tips, metadata.tips.as_ref())?;
            let gate = client::control_gate(host);
            let Some(_admitted) = gate.try_shared() else {
                return Ok(false);
            };
            client::ensure_control_open(host).map_err(|error| error.message)?;
            self.store()
                .observe(candidate.id, metadata.tips.as_ref(), observed)
        })();
        result.unwrap_or_else(|error| {
            tracing::debug!(candidate = %candidate.id, %error, "could not refresh candidate commits");
            false
        })
    }

    pub(super) fn project_list_rows(
        &self,
        host: &SharedHost,
        mut candidates: Vec<Candidate>,
    ) -> Result<Vec<ListRow>, ProtocolError> {
        let mut metadata = self
            .store()
            .row_metadata(candidates.iter().map(|candidate| candidate.id))
            .map_err(invalid)?;
        // Reuse one directory projection across the pages of a live list.
        let cached_roster = self
            .0
            .refresh
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .roster
            .clone();
        let roster = cached_roster
            .unwrap_or_else(|| Arc::new(agent_execution::candidates::Roster::read(host)));
        project_locations(host, &mut candidates);
        Ok(candidates
            .into_iter()
            .map(|candidate| {
                let metadata = metadata.remove(&candidate.id);
                let diff_stat = metadata.as_ref().and_then(|metadata| {
                    if !metadata.diff_checked
                        && matches!(candidate.state, State::Promoted { .. } | State::Discarded)
                    {
                        self.request_closed_diff(&candidate, metadata);
                    }
                    metadata.diff_stat
                });
                let mut row = ListRow {
                    author_identity: metadata.and_then(|metadata| metadata.author_identity),
                    diff_stat,
                    activity: None,
                    candidate,
                };
                roster.project(&mut row);
                row
            })
            .collect())
    }

    fn request_closed_diff(&self, candidate: &Candidate, metadata: &store::RowMetadata) {
        let mut refresh = self.0.refresh.lock().unwrap_or_else(|p| p.into_inner());
        if refresh.closed_diffs.len() < 4 * usize::from(MAX_LIMIT) {
            refresh
                .closed_diffs
                .entry(candidate.id)
                .or_insert_with(|| ClosedDiff {
                    project: candidate.project.clone(),
                    tips: metadata.tips.clone(),
                });
        }
    }

    /// Older stores tracked the tips of closed candidates but had no line
    /// counts. Use those pinned objects off the list request's path.
    fn backfill_closed_stats(&self, host: &SharedHost) {
        let deadline = Instant::now() + Duration::from_secs(2);
        let gate = client::control_gate(host);
        while Instant::now() < deadline {
            let Some((id, diff)) = self
                .0
                .refresh
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .closed_diffs
                .pop_first()
            else {
                break;
            };
            let stat = diff
                .tips
                .as_ref()
                .and_then(|tips| git::diff_stat(&diff.project, tips));
            let Some(_admitted) = gate.try_shared() else {
                self.0
                    .refresh
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .closed_diffs
                    .insert(id, diff);
                break;
            };
            if client::ensure_control_open(host).is_err() {
                break;
            }
            if let Err(error) = self.store().cache_diff_stat(id, diff.tips.as_ref(), stat) {
                tracing::debug!(candidate = %id, %error, "could not cache candidate diff stats");
            }
        }
    }

    fn feedback(
        &self,
        host: &SharedHost,
        id: CandidateId,
        feedback_id: Uuid,
        feedback: Feedback,
        destination: FeedbackDestination,
    ) -> Result<FeedbackReceipt, String> {
        if feedback_id.is_nil() {
            return Err("Use a nonempty feedback ID".into());
        }
        let candidate = self.store().candidate(id)?;
        let text = feedback_text(&candidate, &feedback)?;
        let event = self.store().begin_feedback(
            id,
            feedback_id,
            EventKind::Feedback {
                id: feedback_id,
                feedback,
                destination: destination.clone(),
                delivery: FeedbackDelivery::Pending,
            },
        )?;
        if let EventKind::Feedback {
            delivery:
                delivery @ (FeedbackDelivery::Started { .. } | FeedbackDelivery::FailedToStart { .. }),
            ..
        } = &event.kind
        {
            return Ok(FeedbackReceipt {
                delivery: delivery.clone(),
                event,
            });
        }
        let result = match destination {
            FeedbackDestination::Author => candidate
                .author
                .as_ref()
                .ok_or_else(|| "The candidate has no authoring session".to_owned())
                .and_then(|author| {
                    agent_execution::candidates::deliver_author(host, author, feedback_id, text)
                }),
            FeedbackDestination::NewSession { provider, account } => {
                self.deliver_new(host, &candidate, feedback_id, text, provider, account)
            }
        };
        let delivery = result.unwrap_or_else(FeedbackDelivery::Failed);
        let mut receipt = self.store().finish_feedback(id, event, delivery)?;
        if matches!(receipt.delivery, FeedbackDelivery::Sent { .. })
            && let Ok(registry) = agent_execution::registry(host)
        {
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            project_feedback(&registry, &mut receipt.event);
            if let EventKind::Feedback { delivery, .. } = &receipt.event.kind {
                receipt.delivery = delivery.clone();
            }
        }
        Ok(receipt)
    }

    fn deliver_new(
        &self,
        host: &SharedHost,
        candidate: &Candidate,
        feedback_id: Uuid,
        text: String,
        provider: Option<crate::agent::Provider>,
        account: Option<crate::account::AccountId>,
    ) -> Result<FeedbackDelivery, String> {
        if let Some(delivery) = agent_execution::candidates::previous_new_feedback(
            host,
            candidate,
            feedback_id,
            &text,
            provider,
            account.as_ref(),
        )? {
            return Ok(delivery);
        }
        git::check_worktree_branch(&candidate.project, &candidate.worktree, &candidate.branch)?;
        let channel = self.channel(host, candidate)?;
        let candidate = self.store().candidate(candidate.id)?;
        agent_execution::candidates::deliver_new(
            host,
            &candidate,
            channel,
            feedback_id,
            text,
            provider,
            account,
        )
    }

    fn reserve_handoff(&self, id: CandidateId) -> Result<Handoff<'_>, ProtocolError> {
        let mut running = self.0.handing_off.lock().unwrap_or_else(|p| p.into_inner());
        if !running.insert(id) {
            return Err(ProtocolError::new(
                ProtocolErrorCode::StoreBusy,
                "This candidate is opening a channel or delivering feedback. Try again.",
                true,
            ));
        }
        Ok(Handoff { handle: self, id })
    }

    fn channel(&self, host: &SharedHost, candidate: &Candidate) -> Result<ChannelId, String> {
        let registry = agent_execution::registry(host)?;
        let reservation = self.store().candidate(candidate.id)?.channel;
        let (project_open, usable) = {
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            let usable = match reservation {
                Some(id) => !registry.channel_was_deleted(id)?,
                None => false,
            };
            (registry.project_is_open(&candidate.project)?, usable)
        };
        if !project_open && !candidate.project.is_dir() {
            return Err("The candidate's Git project is gone".into());
        }
        let channel = reservation
            .filter(|_| usable)
            .unwrap_or_else(ChannelId::new);
        if reservation != Some(channel) {
            // A crash after workspace creation can finish linking the same
            // channel. No transcript or channel needs to be copied.
            self.store().reserve_channel(candidate.id, channel)?;
        }
        // This RPC returns candidate metadata, so every workspace watcher,
        // including the caller, needs the corresponding model edges.
        let edit = |edit| workspace::edit_delta(host, 0, edit).map_err(|error| error.message);
        if !project_open {
            let name = candidate
                .project
                .parent()
                .and_then(Path::file_name)
                .unwrap_or_else(|| candidate.project.as_os_str())
                .to_string_lossy()
                .into_owned();
            edit(ModelEdit::ReopenProject {
                repository: candidate.project.clone(),
                name,
                kind: ProjectKind::Git,
            })?;
        }
        let existing = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .channel(channel)?;
        if existing.is_none() {
            edit(ModelEdit::CreateChannel {
                id: channel,
                repository: candidate.project.clone(),
                title: candidate.title.clone(),
                title_source: ChannelTitleSource::Manual,
                checkout: Some(candidate.worktree.clone()),
            })?;
            // Advance the revision after CreateChannel commits so watchers are
            // notified once the channel is visible in the registry even if a
            // concurrent read advanced `last_notified` after `reserve_channel`
            // or a previous attempt already reserved `channel`.
            self.store().invalidate();
        }
        if registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .channel(channel)?
            .is_none()
        {
            return Err(
                "The candidate channel was closed while it was being created. Retry the feedback."
                    .into(),
            );
        }
        Ok(channel)
    }
}

struct RefreshProbe<'a> {
    handle: &'a Handle,
}

impl Drop for RefreshProbe<'_> {
    fn drop(&mut self) {
        self.handle
            .0
            .refresh
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .next = Some(Instant::now() + REFRESH_INTERVAL);
    }
}

fn pull_request_worktrees(host: &SharedHost, project: Option<&Path>) -> Vec<PullRequestWorktree> {
    host.services().work().map_or_else(Vec::new, |work| {
        work.candidate_pull_request_worktrees(project)
    })
}

struct Handoff<'a> {
    handle: &'a Handle,
    id: CandidateId,
}

impl Drop for Handoff<'_> {
    fn drop(&mut self) {
        self.handle
            .0
            .handing_off
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.id);
    }
}

struct Creation {
    id: CandidateId,
    title: String,
    description: String,
    directory: Option<PathBuf>,
    base_branch: Option<String>,
}

#[derive(Clone, Copy)]
enum Actor {
    User,
    Session {
        lineage: Lineage,
        session: TerminalId,
    },
}

fn actor(host: &SharedHost, authority: &Authority) -> Result<Actor, ProtocolError> {
    use super::model::AuthorityError;

    if authority.token().is_none() {
        return Ok(Actor::User);
    }
    let identity =
        agent_execution::checked_caller(host, authority).map_err(|error| match error {
            AuthorityError::Denied(message) => permission_denied(message),
            AuthorityError::Failed(message) => {
                ProtocolError::new(ProtocolErrorCode::Internal, message, false)
            }
        })?;
    match identity {
        (Origin::Child { .. }, Some(session))
            if agent_execution::presenter::person_in(authority, session) =>
        {
            Ok(Actor::User)
        }
        (Origin::Child { parent }, Some(session)) => Ok(Actor::Session {
            lineage: parent,
            session,
        }),
        _ => Err(permission_denied(
            "A candidate write requires a person or a session on this daemon",
        )),
    }
}

fn require_person(host: &SharedHost, authority: &Authority) -> Result<(), ProtocolError> {
    actor(host, authority)?
        .require_user()
        .map_err(permission_denied)
}

/// Admits a change that is only the person's to make, unless the daemon is
/// about to exit.
fn admit_person<'a>(
    host: &'a SharedHost,
    authority: &Authority,
) -> Result<control_gate::Shared<'a>, ProtocolError> {
    let admitted = host
        .control_gate()
        .shared_or_exit()
        .ok_or_else(ProtocolError::daemon_shutdown_committed)?;
    client::ensure_control_open(host)?;
    require_person(host, authority)?;
    Ok(admitted)
}

fn permission_denied(message: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::PermissionDenied, message, false)
}

const PARTICIPANT_REQUIRED: &str =
    "Only the person, the candidate author, or a session in its channel can make this change";

impl Actor {
    fn session(self) -> Option<TerminalId> {
        match self {
            Self::User => None,
            Self::Session { session, .. } => Some(session),
        }
    }

    fn require_user(self) -> Result<(), String> {
        match self {
            Self::User => Ok(()),
            Self::Session { .. } => Err("Only the person can make this candidate change".into()),
        }
    }

    fn require_author(self, candidate: &Candidate) -> Result<(), String> {
        match self {
            Self::User => Ok(()),
            Self::Session { lineage, .. }
                if candidate
                    .author
                    .as_ref()
                    .is_some_and(|author| author.lineage == lineage) =>
            {
                Ok(())
            }
            Self::Session { .. } => {
                Err("Only the candidate author or the person can make this change".into())
            }
        }
    }

    fn require_participant(
        self,
        host: &SharedHost,
        candidate: &Candidate,
    ) -> Result<Option<ChannelId>, String> {
        if self.require_author(candidate).is_ok() {
            return Ok(None);
        }
        let (Self::Session { session, .. }, Some(channel)) = (self, candidate.channel) else {
            return Err(PARTICIPANT_REQUIRED.into());
        };
        let registry = agent_execution::registry(host)?;
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        if registry.session_is_in_channel(session, channel)? {
            Ok(Some(channel))
        } else {
            Err(PARTICIPANT_REQUIRED.into())
        }
    }
}

fn read_candidate(host: &SharedHost, mut candidate: Candidate) -> Response {
    project_status(host, std::slice::from_mut(&mut candidate));
    Response::Candidate(Box::new(candidate))
}

fn project_status(host: &SharedHost, candidates: &mut [Candidate]) {
    project_locations(host, candidates);
    for candidate in candidates {
        // The author's conversation can continue in a resumed session.
        candidate.session_ended = candidate
            .author
            .as_ref()
            .is_some_and(|author| agent_execution::candidates::live_author(host, author).is_none());
    }
}

fn project_locations(host: &SharedHost, candidates: &mut [Candidate]) {
    // The durable mapping doubles as the reservation. Expose it once
    // workspace creation commits, even after a crash during handoff.
    if candidates
        .iter()
        .any(|candidate| candidate.channel.is_some())
        && let Ok(registry) = agent_execution::registry(host)
    {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        for candidate in candidates.iter_mut() {
            if let Some(id) = candidate.channel
                && matches!(registry.channel(id), Ok(None))
            {
                candidate.channel = None;
            }
        }
    }
    let mut worktrees = HashMap::new();
    for candidate in candidates {
        candidate.worktree_gone = *worktrees
            .entry((candidate.project.clone(), candidate.worktree.clone()))
            .or_insert_with(|| !git::worktree_exists(&candidate.project, &candidate.worktree));
    }
}

fn project_key(project: PathBuf) -> Result<PathBuf, String> {
    let key = crate::workspace_model::canonical_repository(&project)?;
    Ok(crate::project_location::git_directories(&key).map_or(key, |git| git.common))
}

fn check_page(before: Option<i64>, limit: u16) -> Result<(), String> {
    if !(1..=MAX_LIMIT).contains(&limit) || before.is_some_and(|cursor| cursor <= 0) {
        return Err(format!(
            "Use a page size from 1 to {MAX_LIMIT} and a positive cursor"
        ));
    }
    Ok(())
}

fn validate_title(title: &str) -> Result<(), String> {
    if title.len() > 256 || title.trim().is_empty() || title.chars().any(char::is_control) {
        return Err("Use a single-line candidate title of at most 256 bytes".into());
    }
    Ok(())
}

fn validate_text(text: &str, required: bool) -> Result<(), String> {
    if text.len() > MAX_TEXT_BYTES || text.contains('\0') || (required && text.trim().is_empty()) {
        return Err(format!(
            "Use text of at most {MAX_TEXT_BYTES} bytes without NUL characters"
        ));
    }
    Ok(())
}

/// A file named by its path within a repository, if `file` is one.
fn repository_file(file: &Path) -> Option<&str> {
    file.to_str().filter(|name| {
        !name.is_empty()
            && name.len() <= 4096
            && !name.chars().any(char::is_control)
            && file
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
    })
}

fn validate_pr(pr: &str) -> Result<(), String> {
    if pr.len() > 2048 || pr.chars().any(|ch| ch.is_control() || ch.is_whitespace()) {
        return Err("Use the HTTPS URL of the opened pull request".into());
    }
    let url = url::Url::parse(pr).map_err(|_| "Use the HTTPS URL of the opened pull request")?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("Use the HTTPS URL of the opened pull request".into());
    }
    Ok(())
}

/// The message feedback is delivered as. Its first line names the
/// candidate by title as well as ID, as a new session's provider may title
/// the conversation from it.
fn feedback_text(candidate: &Candidate, feedback: &Feedback) -> Result<String, String> {
    feedback_text_with_title(candidate.id, &candidate.title, feedback)
}

fn feedback_text_with_title(
    id: CandidateId,
    title: &str,
    feedback: &Feedback,
) -> Result<String, String> {
    let mut text = format!("Feedback on candidate \"{title}\" ({id})\n\n");
    match feedback {
        Feedback::Comment(comment) => {
            validate_text(comment, true)?;
            text.push_str(comment);
        }
        Feedback::Review(comments) => {
            if comments.is_empty() || comments.len() > 100 {
                return Err("A review must contain 1–100 inline comments".into());
            }
            for (index, comment) in comments.iter().enumerate() {
                let file = repository_file(&comment.file)
                    .filter(|_| {
                        comment.line != 0
                            && crate::repository::Oid::parse_object(&comment.commit).is_ok()
                    })
                    .ok_or("Use a repository-relative file, positive line and full Git commit ID for each anchor")?;
                validate_text(&comment.text, true)?;
                if index > 0 {
                    text.push_str("\n\n");
                }
                write!(
                    text,
                    "{}:{} ({})\n{}",
                    file, comment.line, comment.commit, comment.text
                )
                .expect("writing to a string cannot fail");
                if text.len() > MAX_TEXT_BYTES {
                    return Err(format!(
                        "Feedback and its references must fit in {MAX_TEXT_BYTES} bytes"
                    ));
                }
            }
        }
    }
    if text.len() > MAX_TEXT_BYTES {
        return Err(format!(
            "Feedback and its references must fit in {MAX_TEXT_BYTES} bytes"
        ));
    }
    Ok(text)
}

fn project_feedback(registry: &Registry, event: &mut Event) {
    let EventKind::Feedback { delivery, .. } = &mut event.kind else {
        return;
    };
    let FeedbackDelivery::Sent { message } = *delivery else {
        return;
    };
    match registry.message(message) {
        Ok(posted) => {
            *delivery = FeedbackDelivery::AuthorMailbox {
                message,
                state: posted.map(|posted| posted.state),
            };
        }
        Err(error) => {
            tracing::debug!(%message, %error, "could not read candidate feedback delivery");
        }
    }
}

fn transition(
    candidate: &mut Candidate,
    next: State,
    mut events: Vec<EventKind>,
) -> Result<Vec<EventKind>, String> {
    if candidate.state == next {
        return Ok(Vec::new());
    }
    if matches!(candidate.state, State::Promoted { .. } | State::Discarded) {
        return Err("The candidate is already closed".into());
    }
    candidate.state = next.clone();
    events.push(EventKind::StateChanged(next));
    Ok(events)
}

fn promote(
    candidate: &mut Candidate,
    pull_request: String,
    mut events: Vec<EventKind>,
) -> Result<Vec<EventKind>, String> {
    events.push(EventKind::PullRequestOpened {
        url: pull_request.clone(),
    });
    transition(candidate, State::Promoted { pull_request }, events)
}

fn canonical_project_filter(project: &Path) -> Result<PathBuf, String> {
    if let Some(dirs) = crate::project_location::git_directories(project) {
        return Ok(dirs.common);
    }
    Ok(project
        .canonicalize()
        .unwrap_or_else(|_| project.to_path_buf()))
}

fn capture_steward_snapshot(
    candidate: &Candidate,
    strict: bool,
) -> Result<steward_store::StewardCheckoutSnapshot, String> {
    if let Err(error) =
        git::check_worktree_branch(&candidate.project, &candidate.worktree, &candidate.branch)
    {
        if strict {
            return Err(error);
        }
        return Ok(steward_store::StewardCheckoutSnapshot {
            checkout_path: candidate.worktree.clone(),
            checkout_identity: None,
            branch: candidate.branch.clone(),
            base_branch: candidate.base_branch.clone(),
            reviewed_commit: String::new(),
            reviewed_base: String::new(),
        });
    }
    let identity = match super::automations::target::open(&candidate.worktree)
        .and_then(|dir| super::automations::target::Identity::capture(&dir))
    {
        Ok(identity) => Some(identity),
        Err(error) if strict => {
            return Err(format!("Could not verify the candidate checkout: {error}"));
        }
        Err(_) => None,
    };
    let tips = match git::tips(
        &candidate.project,
        &[(&candidate.branch, &candidate.base_branch)],
    ) {
        Ok(mut resolved) => resolved.pop().flatten(),
        Err(error) if strict => return Err(error),
        Err(_) => None,
    };
    let (reviewed_commit, reviewed_base) = match tips {
        Some(pair) => pair,
        None if strict => {
            return Err(format!(
                "Could not resolve branch {} or base {} in {}",
                candidate.branch,
                candidate.base_branch,
                candidate.project.display()
            ));
        }
        None => (String::new(), String::new()),
    };
    Ok(steward_store::StewardCheckoutSnapshot {
        checkout_path: candidate.worktree.clone(),
        checkout_identity: identity,
        branch: candidate.branch.clone(),
        base_branch: candidate.base_branch.clone(),
        reviewed_commit,
        reviewed_base,
    })
}

fn load_steward_automation(
    host: &SharedHost,
    automation_id: Uuid,
) -> Result<((Uuid, u64), Option<PathBuf>), String> {
    let registry = agent_execution::registry(host)?;
    let automation = {
        let guard = registry.lock().unwrap_or_else(|poison| poison.into_inner());
        guard.automation(automation_id)?
    };
    let crate::automations::When::CandidateSteward { scope } = automation.definition.when else {
        return Err("Selected automation is not configured for candidate stewarding".into());
    };
    if !automation.enabled {
        return Err("Selected candidate steward automation is disabled".into());
    }
    if automation.blocked.is_some() {
        return Err(
            "Resolve the interrupted run on the steward automation before queuing more work".into(),
        );
    }
    let target_project = if scope == crate::automations::PromptScope::Project {
        let common = crate::project_location::git_directories(
            &automation.definition.agent.target.repository,
        )
        .map(|dirs| dirs.common)
        .ok_or("Selected steward automation targets a directory that is not a Git repository")?;
        Some(common)
    } else {
        None
    };
    Ok((
        (automation.id, automation.execution_revision),
        target_project,
    ))
}

fn check_steward_project_scope(
    target_project: Option<&Path>,
    candidate_project: &Path,
) -> Result<(), String> {
    if let Some(target_common) = target_project
        && target_common != candidate_project
    {
        return Err("Selected steward automation targets a different project".into());
    }
    Ok(())
}

fn validate_steward_automation(
    host: &SharedHost,
    automation_id: Uuid,
    candidate_project: &Path,
) -> Result<(Uuid, u64), String> {
    let (bound, target_project) = load_steward_automation(host, automation_id)?;
    check_steward_project_scope(target_project.as_deref(), candidate_project)?;
    Ok(bound)
}

fn project_steward_status(
    host: &SharedHost,
    rows: Vec<steward_store::StewardStatusRow>,
    project_filter: Option<&Path>,
) -> Vec<StewardQueueItem> {
    let automations: HashMap<Uuid, crate::automations::Automation> =
        agent_execution::registry(host)
            .ok()
            .map(|registry| {
                let guard = registry.lock().unwrap_or_else(|poison| poison.into_inner());
                let mut map = HashMap::new();
                for row in &rows {
                    if let Some(id) = row.attempt.automation
                        && !map.contains_key(&id)
                        && let Ok(auto) = guard.automation(id)
                    {
                        map.insert(id, auto);
                    }
                }
                map
            })
            .unwrap_or_default();

    let mut ahead_by_automation: HashMap<Uuid, usize> = HashMap::new();
    rows.into_iter()
        .filter_map(|row| {
            let auto_id = row.attempt.automation;
            let auto = auto_id.and_then(|id| automations.get(&id));
            let automation_name = auto.map(|a| a.definition.name.clone());
            let wait_reason = match row.attempt.status {
                StewardStatus::PendingBacklog => Some(StewardWaitReason::NeedsBacklogConsent),
                StewardStatus::NeedsDecision => Some(StewardWaitReason::NeedsDecision),
                StewardStatus::Claiming | StewardStatus::Running => {
                    if let Some(id) = auto_id {
                        *ahead_by_automation.entry(id).or_insert(0) += 1;
                    }
                    Some(StewardWaitReason::Running)
                }
                StewardStatus::Queued => match (auto_id, auto) {
                    (Some(id), Some(auto)) if !auto.enabled => {
                        let _ = id;
                        Some(StewardWaitReason::AutomationDisabled)
                    }
                    (Some(_), Some(auto)) if auto.blocked.is_some() => {
                        Some(StewardWaitReason::AutomationBlocked)
                    }
                    (Some(id), Some(auto)) => {
                        let counter = ahead_by_automation.entry(id).or_insert(0);
                        let ahead = *counter;
                        *counter += 1;
                        if ahead > 0 {
                            Some(StewardWaitReason::AheadInQueue { position: ahead })
                        } else if auto.active_firing.is_some() {
                            Some(StewardWaitReason::AutomationBusy)
                        } else {
                            None
                        }
                    }
                    _ => Some(StewardWaitReason::AutomationDisabled),
                },
                StewardStatus::Succeeded | StewardStatus::Failed | StewardStatus::Cancelled => None,
            };
            if let Some(project) = project_filter
                && row.candidate_project != project
            {
                return None;
            }
            Some(StewardQueueItem {
                attempt: row.attempt,
                candidate_title: row.candidate_title,
                automation_name,
                wait_reason,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests;
