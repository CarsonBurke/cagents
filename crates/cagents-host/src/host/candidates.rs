//! Explicit candidate requests. Git discovery runs on the connection's
//! thread without holding host state, the candidate store or admission.

mod git;
mod item_store;
pub(super) mod items;
pub(super) mod steward;
mod store;
pub(super) use store::OpenError;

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
    agent_execution::{Authority, Lineage, Origin, mailbox::MAX_MESSAGE_BYTES},
    candidates::{
        AuthorIdentity, Candidate, CandidateId, Event, EventKind, Feedback, FeedbackDelivery,
        FeedbackDestination, FeedbackReceipt, InlineComment, ListFilter, ListRow, ListRowsPage,
        MAX_LIMIT, MAX_TEXT_BYTES, Request, Response, Revision, SessionStatus, State,
    },
    model::{ChannelId, ChannelTitleSource, MessageId, ProjectKind, TerminalId},
    prompt_data::Prompt,
    terminal_ipc::{ProtocolError, ProtocolErrorCode, ServerMessage},
    workspace_model::ModelEdit,
};

use super::{
    agent_execution::{self, candidates::FeedbackText, terminals::Act},
    client,
    model::Registry,
    state::SharedHost,
    workspace,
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
/// Returns `Ok(true)` when pending feedback was busy or could not be settled
/// yet and should be retried.
pub(super) fn repair_pending_feedback(host: &SharedHost) -> Result<bool, String> {
    let Some(candidates) = host.services().candidates() else {
        return Ok(false);
    };
    candidates.repair_pending_feedback(host)
}

pub(super) const FILE_NAME: &str = "candidates.sqlite3";

/// Opens the copy at `path` as a start does and reads what goes on from it.
pub(super) fn try_out(path: &Path) -> Result<(), String> {
    let store = store::Store::open(path)?;
    store.active()?;
    store.pending_feedback()?;
    Ok(())
}

/// Writes to the copy at `path` as agents and windows do. Nothing deletes a
/// candidate.
pub(super) fn try_writing(path: &Path) -> Result<(), String> {
    let mut store = store::Store::open(path)?;
    let ids = [Uuid::new_v4(), Uuid::new_v4()];
    for id in ids {
        let candidate = Candidate {
            id,
            title: "New".into(),
            description: String::new(),
            project: "/try-out".into(),
            worktree: "/try-out".into(),
            branch: "try-out".into(),
            base_branch: "main".into(),
            author: None,
            created_ms: 1,
            updated_ms: 1,
            state: State::Open,
            channel: None,
            last_viewed_ms: None,
            worktree_gone: false,
            session_ended: false,
        };
        store.create(candidate, "try-out")?;
    }
    for id in ids {
        let edited = store.edit(id, |candidate| {
            candidate.title = "Changed".into();
            Ok(vec![EventKind::Edited])
        })?;
        if store.candidate(id)? != edited {
            return Err("a candidate isn't kept as it was saved".into());
        }
    }
    Ok(())
}

impl Handle {
    pub(super) fn open() -> Result<Self, String> {
        Self::open_for_startup().map_err(|error| error.message)
    }

    pub(super) fn open_for_startup() -> Result<Self, OpenError> {
        let dirs = crate::instance::project_dirs()
            .ok_or_else(|| OpenError::permanent("The data directory is unavailable"))?;
        Self::at_detailed(&dirs.data_dir().join(FILE_NAME))
    }

    #[cfg(test)]
    pub(super) fn at(path: &Path) -> Result<Self, String> {
        Self::at_detailed(path).map_err(|error| error.message)
    }

    pub(super) fn at_detailed(path: &Path) -> Result<Self, OpenError> {
        let store = store::Store::open_detailed(path)?;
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

    /// Every candidate ever filed, under the project's key as it is open now,
    /// with who filed it.
    pub(super) fn all_filed(
        &self,
        host: &SharedHost,
    ) -> Result<Vec<(Candidate, Option<AuthorIdentity>)>, String> {
        let store = self.store();
        let candidates = store.all()?;
        let mut metadata = store.row_metadata(candidates.iter().map(|candidate| candidate.id))?;
        drop(store);
        let registry = agent_execution::registry(host)?;
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let mut open = HashMap::new();
        Ok(candidates
            .into_iter()
            .map(|mut candidate| {
                let project = open.entry(candidate.project.clone()).or_insert_with(|| {
                    registry
                        .project_of_repository(&candidate.project)
                        .ok()
                        .flatten()
                });
                if let Some(project) = project {
                    candidate.project.clone_from(project);
                }
                let author = metadata
                    .remove(&candidate.id)
                    .and_then(|metadata| metadata.author_identity);
                (candidate, author)
            })
            .collect())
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

    fn repair_pending_feedback(&self, host: &SharedHost) -> Result<bool, String> {
        let _notify = self.notify_guard(host);
        let pending = self.store().pending_feedback()?;
        if pending.is_empty() {
            return Ok(false);
        }
        agent_execution::registry(host)?;
        let mut pending_remaining = false;
        for (id, sequence) in pending {
            let repair = || -> Result<bool, String> {
                let id = id
                    .parse::<CandidateId>()
                    .map_err(|error| error.to_string())?;
                // During deferred workspace reopening a client may already
                // hold this candidate's handoff guard. Report remaining work
                // so a concurrent EnsureChannel or unrelated Feedback never
                // leaves this event stuck Pending.
                let Ok(_handoff) = self.reserve_handoff(id) else {
                    return Ok(true);
                };
                let event = self.store().feedback_event(sequence)?;
                let by = self.store().feedback_agent(sequence)?;
                let EventKind::Feedback {
                    id: feedback_id,
                    feedback,
                    destination,
                    delivery: FeedbackDelivery::Pending,
                } = &event.kind
                else {
                    return Ok(false);
                };
                let candidate = self.store().candidate(id)?;
                let text = format_feedback_text(&candidate, by, feedback)?;
                let delivery = match destination {
                    FeedbackDestination::Author => {
                        if let Some(author) = &candidate.author {
                            let message = MessageId::from_uuid(*feedback_id);
                            agent_execution::candidates::previous_author_feedback(
                                host, author, by, message, &text,
                            )?
                        } else {
                            None
                        }
                    }
                    FeedbackDestination::NewSession { provider, account } => {
                        agent_execution::candidates::previous_new_feedback(
                            host,
                            &candidate,
                            by,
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
                Ok(false)
            };
            match repair() {
                Ok(remaining) => pending_remaining |= remaining,
                Err(error) => {
                    pending_remaining = true;
                    tracing::warn!(
                        candidate = %id,
                        sequence,
                        %error,
                        "could not repair candidate feedback"
                    );
                }
            }
        }
        Ok(pending_remaining)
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
                let agents = self
                    .store()
                    .feedback_agents(&page.events)
                    .map_err(invalid)?;
                // A launch can be accepted while it still has no provider
                // session. Resolve the managed agent on read to follow it.
                let registry = agent_execution::registry(host).ok();
                let registry = registry
                    .as_ref()
                    .map(|registry| registry.lock().unwrap_or_else(|p| p.into_inner()));
                for event in &mut page.events {
                    let by = agents.get(&event.sequence).copied();
                    if let Some(registry) = &registry {
                        project_feedback(registry, id, by, event);
                    }
                    if let Some(by) = by {
                        name_feedback_agent(event, by);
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
            Request::Queue { .. } | Request::FinishStewarding { .. } => {
                return Err(invalid(crate::terminal_ipc::RETIRED_STEWARD_QUEUE));
            }
            _ => {}
        }

        let gate = client::control_gate(host);
        let _admitted = gate
            .shared_or_exit()
            .ok_or_else(ProtocolError::daemon_shutdown_committed)?;
        client::ensure_control_open(host)?;
        let actor = actor(host, &authority)?;
        let closing = matches!(request, Request::Discard { .. } | Request::Promote { .. });
        let act = self.unsigned_act(actor, &request);
        let result = match request {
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
                    promote(candidate, pull_request)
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
            Request::EnsureChannel { id } => {
                actor.require_reviewer().map_err(permission_denied)?;
                let _pending = self.reserve_handoff(id)?;
                let candidate = self.store().candidate(id).map_err(invalid)?;
                self.channel(host, &candidate, actor.agent())
                    .map_err(invalid)?;
                self.store().candidate(id)
            }
            Request::Feedback {
                id,
                feedback_id,
                feedback,
                destination,
            } => {
                actor.require_reviewer().map_err(permission_denied)?;
                let _pending = self.reserve_handoff(id)?;
                let sent = SentFeedback {
                    id: feedback_id,
                    by: actor.agent(),
                    authority: &authority,
                };
                return self
                    .feedback(host, id, &sent, feedback, destination)
                    .map(Response::Feedback)
                    .map_err(invalid);
            }
            Request::List { .. }
            | Request::Show { .. }
            | Request::Timeline { .. }
            | Request::ByChannel { .. }
            | Request::Create { .. }
            | Request::Queue { .. }
            | Request::FinishStewarding { .. } => unreachable!("handled above"),
        }
        .map_err(invalid);
        if let Some(act) = act {
            act.end_with(&result);
        }
        let candidate = result?;
        drop(_admitted);
        let candidate = if closing {
            self.observe(host, &candidate);
            self.store().candidate(candidate.id).map_err(invalid)?
        } else {
            candidate
        };
        Ok(read_candidate(host, candidate))
    }

    /// What the daemon's log says of a change to a candidate that isn't the
    /// agent's own: the timeline says that it happened, but not by whom.
    fn unsigned_act(&self, actor: Actor, request: &Request) -> Option<Act> {
        let Actor::Full { lineage, .. } = actor else {
            return None;
        };
        let (name, id) = match request {
            Request::Update { id, .. } => ("update_candidate", *id),
            Request::Discard { id } => ("discard_candidate", *id),
            Request::Promote { id, .. } => ("promote_candidate", *id),
            Request::EnsureChannel { id } => ("open_candidate_channel", *id),
            _ => return None,
        };
        let candidate = self.store().candidate(id);
        let own = candidate.is_ok_and(|candidate| actor.require_authorship(&candidate).is_ok());
        (!own).then(|| Act::by(Some(lineage), name, id.to_string()))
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
            // Whoever asked for the removal was not told of this candidate.
            super::worktree_removal::ensure_outside(host, &checkout.worktree).map_err(|error| {
                ProtocolError {
                    message:
                        "This worktree is being removed, so no candidate can be filed from it."
                            .into(),
                    ..error
                }
            })?;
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
        let project = crate::project_location::common_directory(&candidate.project);
        let mut refresh = self.0.refresh.lock().unwrap_or_else(|p| p.into_inner());
        if refresh.closed_diffs.len() < 4 * usize::from(MAX_LIMIT) {
            refresh
                .closed_diffs
                .entry(candidate.id)
                .or_insert_with(|| ClosedDiff {
                    project,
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
        sent: &SentFeedback<'_>,
        feedback: Feedback,
        destination: FeedbackDestination,
    ) -> Result<FeedbackReceipt, String> {
        if sent.id.is_nil() {
            return Err("Use a nonempty feedback ID".into());
        }
        let candidate = self.store().candidate(id)?;
        if let (Some(by), Some(author), FeedbackDestination::Author) =
            (sent.by, &candidate.author, &destination)
            && by.lineage == author.lineage
        {
            return Err(OWN_CANDIDATE.into());
        }
        let text = format_feedback_text(&candidate, sent.by, &feedback)?;
        if text.text.len() > MAX_MESSAGE_BYTES && !self.store().has_feedback(sent.id)? {
            check_feedback_text_length(&text)?;
        }
        let event = self.store().begin_feedback(
            id,
            sent.id,
            EventKind::Feedback {
                id: sent.id,
                feedback,
                destination: destination.clone(),
                delivery: FeedbackDelivery::Pending,
            },
            sent.by,
        )?;
        let mut receipt = if let EventKind::Feedback {
            delivery:
                delivery @ (FeedbackDelivery::Started { .. } | FeedbackDelivery::FailedToStart { .. }),
            ..
        } = &event.kind
        {
            FeedbackReceipt {
                delivery: delivery.clone(),
                event,
            }
        } else {
            let result = match destination {
                FeedbackDestination::Author => candidate
                    .author
                    .as_ref()
                    .ok_or_else(|| "The candidate has no authoring session".to_owned())
                    .and_then(|author| {
                        agent_execution::candidates::deliver_author(
                            host, author, sent.by, sent.id, &text,
                        )
                    }),
                FeedbackDestination::NewSession { provider, account } => {
                    self.deliver_new(host, &candidate, sent, &text, provider, account)
                }
            };
            let delivery = result.unwrap_or_else(FeedbackDelivery::Failed);
            self.store().finish_feedback(id, event, delivery)?
        };
        if let Ok(registry) = agent_execution::registry(host) {
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            project_feedback(&registry, id, sent.by, &mut receipt.event);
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
        sent: &SentFeedback<'_>,
        text: &FeedbackText,
        provider: Option<crate::agent::Provider>,
        account: Option<crate::account::AccountId>,
    ) -> Result<FeedbackDelivery, String> {
        if let Some(delivery) = agent_execution::candidates::previous_new_feedback(
            host,
            candidate,
            sent.by,
            sent.id,
            text,
            provider,
            account.as_ref(),
        )? {
            return Ok(delivery);
        }
        check_feedback_text_length(text)?;
        git::check_worktree_branch(&candidate.project, &candidate.worktree, &candidate.branch)?;
        let channel = self.channel(host, candidate, sent.by)?;
        let candidate = self.store().candidate(candidate.id)?;
        agent_execution::candidates::deliver_new(
            host, &candidate, channel, sent, text, provider, account,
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

    /// The candidate's channel, opened `by` an agent or the person if it has
    /// none.
    fn channel(
        &self,
        host: &SharedHost,
        candidate: &Candidate,
        by: Option<Reviewer>,
    ) -> Result<ChannelId, String> {
        let registry = agent_execution::registry(host)?;
        let reservation = self.store().candidate(candidate.id)?.channel;
        let (open, projects, usable) = {
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            let usable = match reservation {
                Some(id) => !registry.channel_was_deleted(id)?,
                None => false,
            };
            let open = registry.project_of_repository(&candidate.project)?;
            (open, registry.projects()?, usable)
        };
        if open.is_none() && !candidate.project.is_dir() {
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
        let project = if let Some(open) = open {
            open
        } else {
            // It may be open as the folder it was before Git was set up there.
            let kept = |path: &Path| projects.iter().find(|project| project.repository == path);
            let repository = crate::project_location::ProjectLocation {
                key: candidate.project.clone(),
                kind: ProjectKind::Git,
            }
            .among(&|path| kept(path).map(|project| project.kind))
            .key;
            let name = kept(&repository).map_or_else(
                || {
                    candidate
                        .project
                        .parent()
                        .and_then(Path::file_name)
                        .unwrap_or_else(|| candidate.project.as_os_str())
                        .to_string_lossy()
                        .into_owned()
                },
                |project| project.name.clone(),
            );
            edit(ModelEdit::ReopenProject {
                repository: repository.clone(),
                name,
                kind: ProjectKind::Git,
            })?;
            repository
        };
        let existing = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .channel(channel)?;
        if existing.is_none() {
            edit(ModelEdit::CreateChannel {
                id: channel,
                repository: project,
                title: candidate.title.clone(),
                title_source: if by.is_some() {
                    ChannelTitleSource::Agent
                } else {
                    ChannelTitleSource::Manual
                },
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
        // The store knows a project by its common Git directory.
        work.candidate_pull_request_worktrees()
            .into_iter()
            .map(|(key, worktree, branch)| {
                let common = crate::project_location::common_directory(&key);
                (common, worktree, branch)
            })
            .filter(|(common, ..)| project.is_none_or(|project| project == common))
            .collect()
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

/// The agent that reviews a candidate in place of the person, as whose doing
/// that is recorded and delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Reviewer {
    pub(super) lineage: Lineage,
    pub(super) session: TerminalId,
}

/// Feedback as it is handed over: its ID, which a retry repeats, and who sent
/// it.
pub(super) struct SentFeedback<'a> {
    pub(super) id: Uuid,
    /// `None` for the person.
    pub(super) by: Option<Reviewer>,
    pub(super) authority: &'a Authority,
}

#[derive(Clone, Copy)]
enum Actor {
    User,
    /// A session on this computer whose approvals are Full now. It changes
    /// what the person may, as itself.
    Full {
        lineage: Lineage,
        session: TerminalId,
    },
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
        // One whose approvals can't be read keeps to its own candidates.
        (Origin::Child { parent }, Some(session))
            if agent_execution::terminals::full_agent(host, authority).unwrap_or(false) =>
        {
            Ok(Actor::Full {
                lineage: parent,
                session,
            })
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

fn permission_denied(message: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::PermissionDenied, message, false)
}

const PARTICIPANT_REQUIRED: &str = "Only the person, an agent with Full approvals, the candidate author, or a session in its channel can make this change";

const OWN_CANDIDATE: &str = "That candidate is your own. Comment on it with `cagents candidates comment`, or send the feedback to a new session.";

impl Actor {
    fn session(self) -> Option<TerminalId> {
        match self {
            Self::User => None,
            Self::Full { session, .. } | Self::Session { session, .. } => Some(session),
        }
    }

    /// The agent to record, or `None` for the person.
    fn agent(self) -> Option<Reviewer> {
        match self {
            Self::User => None,
            Self::Full { lineage, session } | Self::Session { lineage, session } => {
                Some(Reviewer { lineage, session })
            }
        }
    }

    /// For what the person has seen, which no agent says in their place.
    fn require_user(self) -> Result<(), String> {
        match self {
            Self::User => Ok(()),
            Self::Full { .. } | Self::Session { .. } => {
                Err(agent_execution::terminals::Guardrail::Attention.refusal())
            }
        }
    }

    /// For reviewing work and settling it.
    fn require_reviewer(self) -> Result<(), String> {
        match self {
            Self::User | Self::Full { .. } => Ok(()),
            Self::Session { .. } => Err(
                "Only the person and agents with Full approvals can review a candidate. Comment on one you work on with `cagents candidates comment`, or message its author with `cagents send`."
                    .into(),
            ),
        }
    }

    fn require_author(self, candidate: &Candidate) -> Result<(), String> {
        match self {
            Self::User | Self::Full { .. } => Ok(()),
            Self::Session { .. } => self.require_authorship(candidate),
        }
    }

    /// Whether the candidate is the session's own work.
    fn require_authorship(self, candidate: &Candidate) -> Result<(), String> {
        let author = candidate.author.as_ref().map(|author| author.lineage);
        if self
            .agent()
            .is_some_and(|agent| author == Some(agent.lineage))
        {
            Ok(())
        } else {
            Err("Only the candidate author, the person or an agent with Full approvals can make this change".into())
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
    let mut worktrees = HashMap::new();
    for candidate in candidates.iter_mut() {
        candidate.worktree_gone = *worktrees
            .entry((candidate.project.clone(), candidate.worktree.clone()))
            .or_insert_with(|| !git::worktree_exists(&candidate.project, &candidate.worktree));
    }
    if candidates.is_empty() {
        return;
    }
    let Ok(registry) = agent_execution::registry(host) else {
        return;
    };
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    for candidate in candidates {
        // The durable mapping doubles as the reservation. Expose it once
        // workspace creation commits, even after a crash during handoff.
        if let Some(id) = candidate.channel
            && matches!(registry.channel(id), Ok(None))
        {
            candidate.channel = None;
        }
        // Clients know the project by the key it is open under.
        if let Ok(Some(open)) = registry.project_of_repository(&candidate.project) {
            candidate.project = open;
        }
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

/// Formats feedback as the message delivered to an agent without enforcing
/// [`MAX_MESSAGE_BYTES`]. Matching an existing delivery ignores the
/// candidate's title, so repair and retries of already-recorded feedback
/// still format it even after the title was lengthened.
fn format_feedback_text(
    candidate: &Candidate,
    by: Option<Reviewer>,
    feedback: &Feedback,
) -> Result<FeedbackText, String> {
    let id = candidate.id;
    let whose = if by.is_some() {
        "an agent's"
    } else {
        "the person's"
    };
    let mut words = format!("Context: {whose} feedback on candidate {id}.");
    let mut body = String::new();
    let mut places = Vec::new();
    match feedback {
        Feedback::Comment(comment) => {
            validate_text(comment, true)?;
            body.push_str(comment);
            words.push_str("\n\n");
            words.push_str(comment);
        }
        Feedback::Review(comments) => {
            if comments.is_empty() || comments.len() > 100 {
                return Err("A review must contain 1–100 inline comments".into());
            }
            words.push_str(
                " The JSON after the comments says which line of which file each is about.",
            );
            for (index, comment) in comments.iter().enumerate() {
                let file = repository_file(&comment.file)
                    .filter(|_| {
                        comment.line != 0
                            && crate::repository::Oid::parse_object(&comment.commit).is_ok()
                    })
                    .ok_or("Use a repository-relative file, positive line and full Git commit ID for each anchor")?;
                validate_text(&comment.text, true)?;
                let InlineComment {
                    line, commit, text, ..
                } = comment;
                if index > 0 {
                    body.push_str("\n\n");
                }
                body.push_str(&format!("{file}:{line} ({commit})\n{text}"));
                if body.len() > MAX_TEXT_BYTES {
                    break;
                }
                let number = index + 1;
                words.push_str(&format!("\n\nComment {number}:\n{text}"));
                places.push(serde_json::json!({
                    "comment": number,
                    "file": file,
                    "line": line,
                    "commit": commit,
                }));
            }
        }
    }
    if body.len() > MAX_TEXT_BYTES {
        return Err(format!(
            "Feedback and its references must fit in {MAX_TEXT_BYTES} bytes"
        ));
    }
    let mut data = Vec::new();
    if !places.is_empty() {
        data.push(("comments", places.into()));
    }
    // Last, for `FeedbackText::is` to find.
    data.push((FeedbackText::TITLE, candidate.title.as_str().into()));
    let mut prompt = Prompt::new(words);
    prompt.data(data);
    let text = prompt.finish();
    Ok(FeedbackText { text, body })
}

fn check_feedback_text_length(text: &FeedbackText) -> Result<(), String> {
    // Names are longer as data when they hold hidden characters.
    if text.text.len() > MAX_MESSAGE_BYTES {
        return Err("The files' names are too long. Comment on fewer lines at once".into());
    }
    Ok(())
}

/// The message feedback is delivered as: whose it is, the person's or that of
/// the agent it is `by`, what they wrote, and then what it is about as data,
/// since agents chose the title and the files' names. Its first line starts so
/// that a new session's conversation isn't named after it.
#[cfg(test)]
pub(super) fn feedback_text(
    candidate: &Candidate,
    by: Option<Reviewer>,
    feedback: &Feedback,
) -> Result<FeedbackText, String> {
    let text = format_feedback_text(candidate, by, feedback)?;
    check_feedback_text_length(&text)?;
    Ok(text)
}

/// Says what has become by now of feedback that was handed over: how far the
/// author's mailbox has it, or whether its new agent started.
fn project_feedback(
    registry: &Registry,
    candidate: CandidateId,
    by: Option<Reviewer>,
    event: &mut Event,
) {
    let EventKind::Feedback {
        id: feedback,
        delivery,
        ..
    } = &mut event.kind
    else {
        return;
    };
    let current = match *delivery {
        FeedbackDelivery::Sent { message } => registry.message(message).map(|posted| {
            Some(FeedbackDelivery::AuthorMailbox {
                message,
                state: posted.map(|posted| posted.state),
            })
        }),
        FeedbackDelivery::Started { .. } => {
            agent_execution::candidates::new_feedback(registry, candidate, by, *feedback)
        }
        _ => return,
    };
    match current {
        Ok(Some(current)) => *delivery = current,
        Ok(None) => {}
        Err(error) => {
            tracing::debug!(%feedback, %error, "could not read candidate feedback delivery");
        }
    }
}

/// Shows feedback that `by` sent as that session's words. An event's feedback
/// is the person's to everything that reads one, older apps included.
fn name_feedback_agent(event: &mut Event, by: Reviewer) {
    let EventKind::Feedback {
        feedback,
        destination,
        delivery,
        ..
    } = &event.kind
    else {
        return;
    };
    let mut text = match destination {
        FeedbackDestination::Author => "Feedback for the author",
        FeedbackDestination::NewSession { .. } => "Feedback for a new session",
    }
    .to_owned();
    if let FeedbackDelivery::Failed(reason) | FeedbackDelivery::FailedToStart { reason, .. } =
        delivery
    {
        text.push_str(", which didn't arrive: ");
        text.push_str(reason);
    }
    match feedback {
        Feedback::Comment(comment) => {
            text.push_str("\n\n");
            text.push_str(comment);
        }
        Feedback::Review(comments) => {
            for comment in comments {
                write!(
                    text,
                    "\n\n`{}:{}`\n\n{}",
                    comment.file.display(),
                    comment.line,
                    comment.text
                )
                .expect("writing to a string cannot fail");
            }
        }
    }
    event.kind = EventKind::Comment {
        session: Some(by.session),
        text,
    };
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

fn promote(candidate: &mut Candidate, pull_request: String) -> Result<Vec<EventKind>, String> {
    let opened = EventKind::PullRequestOpened {
        url: pull_request.clone(),
    };
    transition(candidate, State::Promoted { pull_request }, vec![opened])
}

#[cfg(test)]
pub(super) mod tests;
