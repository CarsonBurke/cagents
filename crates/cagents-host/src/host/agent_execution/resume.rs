//! Reopens the conversation of a session whose provider stopped, as its pane
//! does when a window opens it or the person presses Resume, for callers with
//! no window: `cagents resume`, and an agent's next prompt.
//!
//! The daemon asks itself the same requests a pane would, in the same order,
//! so every check those requests make applies unchanged: the exact saved
//! conversation, its original directory and account, the startup recovery
//! hold, and the proof that no earlier process still writes it. A conversation
//! whose actor kept the provider (a retained Claude helper, a durable Codex
//! listener) is first prepared, which proves that owner ended and gives the
//! conversation a successor in its lineage, as is a successor prepared earlier
//! that never started; any other reopens in place. What the stopped provider
//! held is never resent.
use super::{
    EXECUTION_CLIENT, SharedHost, caller, consoles, directory, mailbox, registry, start_gate,
    terminals::{Act, Outcome},
};
use crate::{
    agent_execution::{
        Accepted, Agent, Authority, Destination, HostedSession, Lineage, NO_CONVERSATION, Origin,
        Placement, State, Submit,
        directory::{Member, Scope as Sessions, Surface},
        resume::{Resumed, Scope, Stopped, StoppedSessions},
    },
    chat::{self, Session},
    host::model::RESUMED_SIGN_IN_KEY,
    model::{AgentId, BootId, ChannelId, MIN_ID_PREFIX, RunId, TerminalId},
    terminal_ipc::{ClientRequest, ProtocolError, ServerResponse},
    upgrade::floor,
};
use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// How long a resume waits for its provider to say it is ready before
/// answering that it is still starting. A provider that fails to start,
/// such as one whose sign-in needs attention, usually says so well before.
/// The request holds the daemon's shared control admission meanwhile, so
/// this stays short: an update asked for then waits for it, and for the
/// [name](NAMED) of a conversation that owes its agent a first prompt.
const SETTLE: Duration = Duration::from_secs(5);
/// How long a conversation that is ready may take to have its name known here.
const NAMED: Duration = Duration::from_secs(2);

/// Who asks for a conversation to reopen, which decides what proves its
/// earlier process can no longer write it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Basis<'a> {
    /// The person, or the session that owns it, asked by name, as a pane's
    /// Resume does. Starting it in place is the pane's own restore.
    Explicit(&'a Origin),
    /// An agent's next prompt. Without an explicit request it reopens in place
    /// when this daemon observed its provider exit, an earlier boot ran it, a
    /// standalone agent without a pane has an exact recorded stop, nothing is
    /// left of the Codex server an earlier daemon had, or the provider that
    /// one ran itself is [gone](earlier_provider_ended).
    Prompt,
    /// The daemon's own resume when this computer starts, which the person
    /// opted into. It reopens only what an earlier boot ran, whose processes
    /// are all gone.
    Boot,
}

/// The stopped sessions in `scope` that the caller may resume, one for each
/// lineage: every one for the person and an agent on this computer with Full
/// approvals, and a session's own agents for any other session. Stopped chats
/// only their pane can reopen are counted instead.
pub(super) fn stopped(
    host: &SharedHost,
    authority: &Authority,
    scope: Scope,
) -> Result<StoppedSessions, String> {
    listed(host, authority, scope, ListingPurpose::Requested).map(|listing| listing.found)
}

enum ListingPurpose {
    Requested,
    Boot,
}

/// What [`stopped`] found, with what it read on the way.
struct Listing {
    found: StoppedSessions,
    /// The saved descriptor of each listed session.
    sources: std::collections::HashMap<TerminalId, ListedSource>,
    successions: Successions,
    /// Stopped chats with nothing saved to reopen, with why.
    unreadable: Vec<(TerminalId, String)>,
    /// The stopped chats `found` counts as reopened only from their panes.
    in_app: Vec<Session>,
}

struct ListedSource {
    session: Session,
    lineage: Lineage,
}

/// Who acts on `cagents resume` for `authority`: the caller's origin, except
/// when the person is typing in a shell they opened — then they act as the
/// person (`Origin::User`), matching commands run outside cagents, while an
/// agent CLI inside that shell still acts as its session. Returns both the
/// resume origin and the raw caller origin (which still governs retrying an
/// unnamed sign-in prompt under `authority`).
fn resume_caller(host: &SharedHost, authority: &Authority) -> Result<(Origin, Origin), String> {
    let (caller_origin, session) = caller(host, authority)?;
    let origin = if session.is_some_and(|id| super::presenter::person_in(authority, id)) {
        Origin::User
    } else {
        caller_origin.clone()
    };
    Ok((origin, caller_origin))
}

fn listed(
    host: &SharedHost,
    authority: &Authority,
    scope: Scope,
    purpose: ListingPurpose,
) -> Result<Listing, String> {
    let (origin, _) = resume_caller(host, authority)?;
    let asker = Asker::of(host, authority, origin);
    let wanted = match scope {
        Scope::Sessions(scope) => directory::Wanted::Scope(scope),
        Scope::Channel(channel) => directory::Wanted::Channel(channel),
    };
    let listing = directory::list(host, authority, wanted, true, false)?;
    let registry = registry(host)?;
    let agents = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agents(None)?;
    // Every lineage the listing shows, running or not, is represented by its
    // members; a lineage that runs now carries its conversation already.
    let shown: BTreeSet<Lineage> = listing
        .members()
        .map(|member| member.session.lineage)
        .collect();
    let running: BTreeSet<Lineage> = listing
        .members()
        .filter(|member| !member.exited)
        .map(|member| member.session.lineage)
        .collect();
    let unfinished = host.services().unfinished();
    let mut candidates: Vec<&Member> = listing
        .members()
        .filter(|member| {
            member.exited
                && member.session.surface == Surface::Chat
                && !running.contains(&member.session.lineage)
        })
        .collect();
    let mut lineages = Successions::default();
    // The listing orders sessions for reading, not by when each ran, so each
    // lineage's members are put latest first by the order they succeeded one
    // another, keeping the order the lineages first appear in.
    let mut first_seen = std::collections::HashMap::new();
    for member in &candidates {
        let seen = first_seen.len();
        first_seen.entry(member.session.lineage).or_insert(seen);
    }
    let mut rank = std::collections::HashMap::new();
    for &lineage in first_seen.keys() {
        for (position, id) in lineages.of(&registry, lineage)?.iter().enumerate() {
            rank.insert(*id, position);
        }
    }
    candidates.sort_by_key(|member| {
        (
            first_seen[&member.session.lineage],
            rank.get(&member.session.id).copied().unwrap_or(usize::MAX),
        )
    });
    let mut sources = std::collections::HashMap::new();
    let mut unreadable = Vec::new();
    let mut in_app = Vec::new();
    let mut found = one_per_lineage(
        candidates,
        |member| member.session.lineage,
        |member| {
            // A session of the lineage this listing does not show, as in
            // another project, may run it.
            if lineages.runs(host, member.session.lineage) {
                return Candidate::Ends;
            }
            let Some(provider) = member.session.provider else {
                return Candidate::Ends;
            };
            let id = member.session.id;
            let store = registry.lock().unwrap_or_else(|p| p.into_inner());
            let listed_agent = match purpose {
                ListingPurpose::Requested => open_agent(&agents, id),
                ListingPurpose::Boot => None,
            };
            // The caller's resume authority still comes from the same
            // snapshot as explicit resume. Consult the exact binding for the
            // boot pass and to keep a missing console out of a person's list.
            let bound = if matches!(purpose, ListingPurpose::Boot)
                || (listed_agent.is_none() && asker.may_resume(None))
            {
                match store.agent_for_session(id) {
                    Ok(agent) => agent,
                    Err(error) => {
                        unreadable.push((id, error));
                        return Candidate::Ends;
                    }
                }
            } else {
                None
            };
            let agent = match purpose {
                ListingPurpose::Requested => listed_agent,
                ListingPurpose::Boot => bound.as_ref(),
            };
            if !asker.may_resume(agent) {
                return Candidate::NotTheirs;
            }
            let read = descriptor_in(host, &store, id, agent);
            drop(store);
            // A window may have reopened the conversation under this ID since
            // it was cut off under another.
            let lost = unfinished.as_ref().and_then(|record| match &read {
                Ok(Some(source)) => record.lost(source),
                _ => record.lost_in(id),
            });
            if let Ok(Some(source)) = &read
                && agent
                    .or(bound.as_ref())
                    .is_some_and(|agent| needs_saved_console(host, source, agent))
            {
                return match purpose {
                    ListingPurpose::Boot => {
                        in_app.push(source.clone());
                        Candidate::InAppOnly
                    }
                    ListingPurpose::Requested => Candidate::Ends,
                };
            }
            // What the boot pass needs of each one, read once here.
            match &read {
                Ok(Some(source)) if resumable(host, source) => {
                    sources.insert(
                        member.session.id,
                        ListedSource {
                            session: source.clone(),
                            lineage: member.session.lineage,
                        },
                    );
                }
                Ok(Some(source)) => in_app.push(source.clone()),
                Err(error) => unreadable.push((member.session.id, error.clone())),
                Ok(None) => {}
            }
            candidate(
                member.session.id,
                read,
                |source| resumable(host, source),
                || Stopped {
                    id: member.session.id,
                    provider,
                    title: member.session.title.clone(),
                    agent: agent.map(|agent| agent.id),
                    failure: member.failure.clone().or(lost),
                },
            )
        },
    );
    // An agent no pane shows, such as one started from a shell on a machine
    // no window opened, is listed by its agent alone, in the scope it was
    // placed in, when its session is still the one its lineage last
    // continued and nothing of that lineage runs.
    let in_scope = placed_in(&registry, &listing.served)?;
    let (hosted, exited_hosted) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let mut hosted = BTreeSet::new();
        let mut exited = std::collections::HashMap::new();
        for (&id, record) in &state.chats {
            if state.chat_availability(id) != crate::host::chat::Availability::Exited {
                hosted.insert(id);
            } else if !record.handle().is_read_only_history() {
                exited.insert(id, (record.current_session(), record.handle().failure()));
            }
        }
        (hosted, exited)
    };
    for agent in &agents {
        let Some(HostedSession::Chat(session)) = &agent.session else {
            continue;
        };
        if hosted.contains(&session.id)
            || !in_scope(&agent.placement, &agent.spec.target.repository)
            || !asker.may_resume(Some(agent))
        {
            continue;
        }
        let exited = exited_hosted.get(&session.id);
        let source = exited.map_or(session, |(current, _)| current);
        if !resumable(host, source) || needs_saved_console(host, source, agent) {
            continue;
        }
        let lineage = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session_lineage(session.id)?
            .unwrap_or(Lineage(session.id));
        if shown.contains(&lineage)
            || lineages.of(&registry, lineage)?.first() != Some(&session.id)
            || lineages.runs(host, lineage)
        {
            continue;
        }
        let failure = exited
            .and_then(|(_, failure)| failure.as_deref())
            .map(|failure| chat::failure::summary(source.launch.provider, failure).into_owned())
            .or_else(|| unfinished.as_ref().and_then(|record| record.lost(source)));
        sources.insert(
            session.id,
            ListedSource {
                session: source.clone(),
                lineage,
            },
        );
        found.sessions.push(Stopped {
            id: session.id,
            provider: source.launch.provider,
            title: agent.name.clone(),
            agent: Some(agent.id),
            failure,
        });
    }
    Ok(Listing {
        found,
        sources,
        successions: lineages,
        unreadable,
        in_app,
    })
}

/// Whether `id` still runs or is in flight on this daemon now.
///
/// Unlike [`crate::host::state::HostState::is_live`], a completed chat whose
/// provider exited with a failure is no longer running even while its record
/// stays hosted to own that failure until closed or resumed.
fn session_runs(state: &crate::host::state::HostState, id: &TerminalId) -> bool {
    state.chat_spawning.contains_key(id)
        || state.terminal_is_live(id)
        || state.chat_availability(*id) != crate::host::chat::Availability::Exited
        || state
            .chats
            .get(id)
            .is_some_and(|record| record.returning_terminal())
        || state.chat_handoffs.contains_key(id)
        || state.native_actor_startups.contains_key(id)
        || state.native_closing.contains_key(id)
        || state.historical_chat_retirements.contains_key(id)
}

/// Each lineage's sessions, latest first, read once per listing.
#[derive(Default)]
struct Successions(std::collections::HashMap<Lineage, Vec<TerminalId>>);

impl Successions {
    fn of(
        &mut self,
        registry: &super::SharedRegistry,
        lineage: Lineage,
    ) -> Result<&[TerminalId], String> {
        use std::collections::hash_map::Entry;
        Ok(match self.0.entry(lineage) {
            Entry::Occupied(read) => read.into_mut(),
            Entry::Vacant(unread) => unread.insert(
                registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .lineage_succession(lineage)?,
            ),
        })
    }

    fn recorded(&self, lineage: Lineage) -> &[TerminalId] {
        self.0.get(&lineage).map_or(&[], Vec::as_slice)
    }

    /// Whether any read session of `lineage` runs on this daemon now.
    fn runs(&self, host: &SharedHost, lineage: Lineage) -> bool {
        self.0.get(&lineage).is_some_and(|sessions| {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            sessions.iter().any(|id| session_runs(&state, id))
        })
    }
}

/// What a stopped chat whose saved descriptor read as `descriptor` is to a
/// listing: resumable as `stopped` when a resume could start it, so a
/// scope's resume fails only for what was worth trying.
fn candidate(
    id: TerminalId,
    descriptor: Result<Option<Session>, String>,
    resumable: impl FnOnce(&Session) -> bool,
    stopped: impl FnOnce() -> Stopped,
) -> Candidate {
    match descriptor {
        Ok(Some(source)) if resumable(&source) => Candidate::Resumable(stopped()),
        Ok(Some(_)) => Candidate::InAppOnly,
        // This daemon runs it after all.
        Ok(None) => Candidate::Ends,
        // Nothing saved to reopen, as for one closed meanwhile.
        Err(error) => {
            tracing::debug!(session = %id, %error, "a stopped chat left out of the resumable listing");
            Candidate::Ends
        }
    }
}

/// Whether an agent placed at a given placement, working in a given
/// project, is in the scope a listing served: anywhere for every project; a
/// project's channel or view, or work in that project, for a project, since a
/// moved agent shows in one project and works in another; that channel alone
/// for a channel.
fn placed_in(
    registry: &super::SharedRegistry,
    served: &directory::Wanted,
) -> Result<impl Fn(&Placement, &std::path::Path) -> bool, String> {
    let channels: std::collections::HashMap<ChannelId, std::path::PathBuf> = match served {
        directory::Wanted::Scope(Sessions::Project(_)) => registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .model()?
            .channels
            .into_iter()
            .map(|channel| (channel.id, channel.repository))
            .collect(),
        _ => Default::default(),
    };
    let served = match served {
        directory::Wanted::Scope(Sessions::All) => Served::All,
        directory::Wanted::Scope(Sessions::Project(project)) => Served::Project(project.clone()),
        directory::Wanted::Channel(Some(channel)) => Served::Channel(*channel),
        // A listing serves a containing directory as its project and the
        // caller's channel by its ID; nothing else is left to match.
        _ => Served::Nothing,
    };
    Ok(
        move |placement: &Placement, works_in: &std::path::Path| match (&served, placement) {
            (Served::All, _) => true,
            (Served::Project(project), _) if works_in == project => true,
            (Served::Project(project), Placement::Worktree { repository, .. }) => {
                repository == project
            }
            (Served::Project(project), Placement::Channel(channel)) => {
                channels.get(channel) == Some(project)
            }
            (Served::Channel(served), Placement::Channel(channel)) => served == channel,
            _ => false,
        },
    )
}

enum Served {
    All,
    Project(std::path::PathBuf),
    Channel(ChannelId),
    Nothing,
}

/// What one stopped chat is to a listing of what may be resumed.
enum Candidate {
    Resumable(Stopped),
    /// Stopped, but only its pane in the app can reopen it.
    InAppOnly,
    /// Not the caller's to resume; the lineage's next one may be.
    NotTheirs,
    /// Nothing of the lineage is offered: it runs after all, or what it last
    /// continued cannot be read, and an older member would be stale.
    Ends,
}

/// Each lineage's latest conversation the caller may resume, in the order
/// lineages first appear, and how many lineages only the app can reopen.
/// Each lineage's candidates come latest first. A lineage offers only its
/// first one the caller may resume, and nothing when that one only the app
/// can reopen or it ends the lineage: an older member would reopen a stale
/// conversation in place of the one the lineage last continued.
fn one_per_lineage<T, L: Eq + std::hash::Hash>(
    candidates: impl IntoIterator<Item = T>,
    lineage: impl Fn(&T) -> L,
    mut classify: impl FnMut(&T) -> Candidate,
) -> StoppedSessions {
    let mut order: Vec<Vec<T>> = Vec::new();
    let mut index: std::collections::HashMap<L, usize> = std::collections::HashMap::new();
    for candidate in candidates {
        let slot = *index.entry(lineage(&candidate)).or_insert_with(|| {
            order.push(Vec::new());
            order.len() - 1
        });
        order[slot].push(candidate);
    }
    let mut found = StoppedSessions::default();
    for members in order {
        match members
            .iter()
            .map(&mut classify)
            .find(|candidate| !matches!(candidate, Candidate::NotTheirs))
        {
            Some(Candidate::Resumable(stopped)) => found.sessions.push(stopped),
            Some(Candidate::InAppOnly) => found.in_app_only += 1,
            Some(Candidate::NotTheirs | Candidate::Ends) | None => {}
        }
    }
    found
}

/// The sessions to look for when nothing current is named `handle`, as it is
/// the ID of a session whose conversation was resumed since: the latest one of
/// its lineage, then the first, whose ID names the lineage.
pub(super) fn successors(
    registry: &Mutex<crate::host::model::Registry>,
    handle: &str,
) -> Result<Vec<TerminalId>, String> {
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    let Some(lineage) = mailbox::earlier(&registry, handle)? else {
        return Ok(Vec::new());
    };
    let latest = registry.lineage_succession(lineage)?.first().copied();
    Ok(latest.into_iter().chain([lineage.0]).collect())
}

/// Whether session `id` is still there, though no chat of it can be resumed:
/// its terminal runs, a pane shows it, or nobody put its agent away.
fn still_open(
    host: &SharedHost,
    registry: &Mutex<crate::host::model::Registry>,
    id: TerminalId,
) -> Result<bool, String> {
    if super::live_session(host, id).is_some() {
        return Ok(true);
    }
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    if !registry.chat_placement(id)?.panes.is_empty() {
        return Ok(true);
    }
    for agent in registry.agents_hosting([id])? {
        if !registry.was_put_away(&agent)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Reopens the stopped conversation `handle` names, an open agent's `--name`
/// handle or a session, lineage or agent ID (whole or a prefix), and says what
/// runs it now.
pub(super) fn resume(
    host: &SharedHost,
    authority: &Authority,
    handle: &str,
) -> Result<Resumed, String> {
    resume_selected(host, authority, handle, None)
}

/// An ID used as a CLI handle can name a whole lineage. A phone message is
/// addressed to one provider conversation and must never start a sibling.
pub(super) fn resume_for_phone(
    host: &SharedHost,
    id: TerminalId,
    conversation: &str,
) -> Result<Resumed, String> {
    resume_selected(
        host,
        &Authority::default(),
        &id.to_string(),
        Some((id, conversation)),
    )
}

fn resume_selected(
    host: &SharedHost,
    authority: &Authority,
    handle: &str,
    exact: Option<(TerminalId, &str)>,
) -> Result<Resumed, String> {
    let (origin, caller_origin) = resume_caller(host, authority)?;
    let asker = Asker::of(host, authority, origin);
    let listing = directory::list(
        host,
        authority,
        directory::Wanted::Scope(Sessions::All),
        true,
        false,
    )?;
    let registry = registry(host)?;
    let retry_initial = |mut resumed: Resumed| {
        if let Err(reason) = retry_refused_initial_prompt(
            host,
            &registry,
            authority,
            &caller_origin,
            resumed.session,
        ) {
            add_note(
                &mut resumed.note,
                format!(
                    "The conversation reopened, but its original prompt could not be submitted: {reason}"
                ),
            );
        }
        resumed
    };
    let agents = {
        let store = registry.lock().unwrap_or_else(|p| p.into_inner());
        let mut agents = store.agents(None)?;
        for named in super::named_agent::lookup(&store, handle)? {
            if !agents.iter().any(|agent| agent.id == named.id) {
                agents.push(named);
            }
        }
        agents
    };
    let find = |handle: &str| {
        resolve(
            listing.members(),
            &agents,
            &asker.origin,
            handle,
            |lineage| {
                registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .lineage_succession(lineage)
            },
            |id| asker.may_resume(open_agent(&agents, id)),
            |member| member_runs(host, member),
            |id| {
                registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .chat_pane_descriptor(id)
                    .ok()
                    .flatten()
                    .is_some()
            },
        )
    };
    let found = match find(handle) {
        Err(refused) if refused.starts_with(NO_CONVERSATION) => {
            let ids = successors(&registry, handle)?;
            // One that is here but can't be reopened says why; only when none
            // is here is the handle itself what is wrong.
            let mut why = refused;
            let mut found = None;
            for &id in &ids {
                match find(&id.to_string()) {
                    Ok(resolved) => {
                        found = Some(resolved);
                        break;
                    }
                    Err(error)
                        if why.starts_with(NO_CONVERSATION)
                            && !error.starts_with(NO_CONVERSATION) =>
                    {
                        why = error;
                    }
                    Err(_) => {}
                }
            }
            if found.is_none() && why.starts_with(NO_CONVERSATION) {
                let named = handle.trim().parse::<TerminalId>().ok();
                for id in named.into_iter().chain(ids) {
                    if still_open(host, &registry, id)? {
                        return Err(format!(
                            "Session {id} is still open but has no stopped chat to resume; reopen it from its pane in the app"
                        ));
                    }
                }
            }
            found.ok_or(why)?
        }
        found => found?,
    };
    if let Some((expected, _)) = exact {
        found.require_exact(expected)?;
    }
    let named = match found {
        Resolved::Running(member) => {
            let repaired = retry_codex_pair(host, &registry, authority, &asker, &agents, member)?;
            let id = member.session.id;
            let resumed = Resumed {
                stopped: repaired.as_ref().map_or(id, |(stopped, _)| *stopped),
                session: id,
                provider: member
                    .session
                    .provider
                    .ok_or("That session runs no provider")?,
                title: member.session.title.clone(),
                agent: registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .agent_for_session(id)?
                    .filter(|agent| !agent.closed)
                    .map(|agent| agent.id),
                already_running: true,
                starting: repaired
                    .as_ref()
                    .is_some_and(|(_, reopened)| reopened.starting == Some(true)),
                note: repaired.and_then(|(_, reopened)| {
                    reopened
                        .note
                        .or_else(|| Some("Reopened its paired terminal.".into()))
                }),
            };
            return Ok(retry_initial(resumed));
        }
        Resolved::Stopped(id, title) => (id, title),
    };
    let (id, title) = named;
    // The list leaves out an agent that can't be read, whose conversation must
    // not reopen as one without an agent.
    let agent = match open_agent(&agents, id) {
        Some(agent) => Some(agent.clone()),
        None => registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .agent_for_session(id)?,
    };
    asker.admit(id, agent.as_ref())?;
    // An agent's own start resumes it too. Serialize the provider start
    // and any paired terminal before allowing its next prompt to run.
    let gate = agent.as_ref().map(|agent| start_gate(host, agent.id));
    let starting_gate = gate
        .as_ref()
        .map(|gate| gate.lock().unwrap_or_else(|p| p.into_inner()));
    let source = descriptor(host, &registry, id, agent.as_ref())?;
    let Some(source) = source else {
        let session = {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            (state.chat_availability(id) == crate::host::chat::Availability::Running)
                .then(|| {
                    state
                        .chats
                        .get(&id)
                        .map(|record| record.session().launch.provider)
                })
                .flatten()
        };
        return match session {
            Some(provider) => {
                drop(starting_gate);
                Ok(retry_initial(Resumed {
                    stopped: id,
                    session: id,
                    provider,
                    title,
                    agent: agent.map(|agent| agent.id),
                    already_running: true,
                    starting: false,
                    note: None,
                }))
            }
            None => Err(format!(
                "Session {id} has no saved conversation to resume; it may have been closed"
            )),
        };
    };
    if let Some((_, conversation)) = exact
        && source.launch.session_id.as_deref() != Some(conversation)
    {
        return Err("This chat's agent now runs another conversation.".into());
    }
    // This request already holds the shared control admission; taking it
    // again could wait behind a queued exclusive request that waits on it.
    open_for_work(host)?;
    let act = asker.begin(host, authority, id, agent.as_ref())?;
    let reopened = reopen(host, &source, Basis::Explicit(&asker.origin)).and_then(|reopened| {
        drop(starting_gate);
        let starting = match reopened.starting {
            Some(starting) => starting,
            None => settle(host, &reopened.session)?,
        };
        Ok((reopened, starting))
    });
    act.end_with(&reopened);
    let (reopened, starting) = reopened?;
    let mut resumed = Resumed {
        stopped: id,
        session: reopened.session.id,
        provider: reopened.session.launch.provider,
        title,
        agent: None,
        already_running: false,
        starting,
        note: reopened.note,
    };
    describe_agent_binding(
        &registry,
        &mut resumed,
        agent.as_ref().map(|agent| agent.id),
    )?;
    Ok(retry_initial(resumed))
}

pub(super) fn retry_refused_initial_prompt(
    host: &SharedHost,
    registry: &super::SharedRegistry,
    authority: &Authority,
    origin: &Origin,
    chat_id: TerminalId,
) -> Result<(), String> {
    let waits = || -> Result<bool, String> {
        let store = registry.lock().unwrap_or_else(|p| p.into_inner());
        Ok(store
            .agent_for_session(chat_id)?
            .filter(|agent| !agent.closed && &agent.origin == origin)
            .map(|agent| refused_initial_prompt(&store, &agent))
            .transpose()?
            .flatten()
            .is_some())
    };
    let session = match super::super::chat::reopened_unnamed_login(host, chat_id) {
        Some(session) => session,
        None if !waits()? => return Ok(()),
        None => reopened_once_named(host, chat_id).ok_or(CANT_TAKE_FIRST_PROMPT)?,
    };
    send_refused_initial_prompt(host, registry, authority, origin, session)
}

const CANT_TAKE_FIRST_PROMPT: &str = "The reopened conversation can't take its original prompt";

/// The caller holds the shared control admission.
fn send_refused_initial_prompt(
    host: &SharedHost,
    registry: &super::SharedRegistry,
    authority: &Authority,
    origin: &Origin,
    session: Session,
) -> Result<(), String> {
    let retry = {
        let store = registry.lock().unwrap_or_else(|p| p.into_inner());
        let Some(agent) = bound_agent(&store, &session, origin)? else {
            return Ok(());
        };
        refused_initial_prompt(&store, &agent)?
    };
    if let Some((original, owner, prompt)) = retry {
        let retry = InitialLoginRetry {
            original,
            owner,
            session,
        };
        let (accepted, decision) = match super::accept_with_acknowledgment(
            host,
            authority,
            prompt,
            false,
            None,
            Some(&retry),
        ) {
            Ok(accepted) => accepted,
            Err(failure) => {
                let store = registry.lock().unwrap_or_else(|p| p.into_inner());
                // A concurrent resume or later accepted work supersedes this
                // retry. Only a still-pending original needs the refusal.
                return match retry.still_needed(host, &store, origin) {
                    Ok(false) => Ok(()),
                    _ => Err(failure.to_string()),
                };
            }
        };
        let _ = decision.map_err(|failure| super::unstarted(host, &accepted, failure))?;
    }
    Ok(())
}

/// A conversation counts as ready a moment before the name its provider gave
/// it is known here, and only a named one can take its first prompt.
fn reopened_once_named(host: &SharedHost, chat_id: TerminalId) -> Option<Session> {
    let until = Instant::now() + NAMED;
    loop {
        if let Some(session) = super::super::chat::reopened_unnamed_login(host, chat_id) {
            return Some(session);
        }
        if !super::super::chat::may_be_named(host, chat_id) || Instant::now() >= until {
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Whether the person's agent in `session` still waits for its first prompt.
fn owes_first_prompt(registry: &super::SharedRegistry, session: &Session) -> bool {
    let store = registry.lock().unwrap_or_else(|p| p.into_inner());
    bound_agent(&store, session, &Origin::User)
        .ok()
        .flatten()
        .is_some_and(|agent| matches!(refused_initial_prompt(&store, &agent), Ok(Some(_))))
}

/// Sends the person's first prompt to their agent once `started`, which a
/// window opened again after the provider refused it for its sign-in, is ready.
/// The window has its answer by then, and shows itself why one that never gets
/// ready stopped.
pub(in crate::host) fn send_refused_prompt_once_signed_in(host: &SharedHost, started: Session) {
    /// Longer than a provider takes to start on a busy computer.
    const SIGNED_IN: Duration = Duration::from_secs(120);
    /// How soon to ask again while an update has the daemon take no work.
    const HELD: Duration = Duration::from_secs(1);
    let Ok(registry) = registry(host) else {
        return;
    };
    if !owes_first_prompt(&registry, &started) {
        return;
    }
    let id = started.id;
    let host = Arc::clone(host);
    let spawned = std::thread::Builder::new()
        .name("sign-in-retry".into())
        .spawn(move || {
            let until = Instant::now() + SIGNED_IN;
            loop {
                match settle(&host, &started) {
                    Ok(false) => break,
                    Ok(true) if Instant::now() < until => {}
                    Ok(true) | Err(_) => return,
                }
            }
            let sent = loop {
                let Some(session) = reopened_once_named(&host, id) else {
                    // What the person sent since can have taken its place.
                    break match owes_first_prompt(&registry, &started) {
                        true => Err(CANT_TAKE_FIRST_PROMPT.to_owned()),
                        false => Ok(()),
                    };
                };
                let sent = mailbox::with_control(&host, || {
                    send_refused_initial_prompt(
                        &host,
                        &registry,
                        &Authority::default(),
                        &Origin::User,
                        session,
                    )
                });
                match sent {
                    Some(sent) => break sent,
                    None if Instant::now() < until => std::thread::sleep(HELD),
                    None => break Err("an update held it back".into()),
                }
            };
            if let Err(error) = sent {
                tracing::warn!(chat = %id, %error, "could not send an agent's first prompt after its sign-in");
            }
        });
    if let Err(error) = spawned {
        tracing::warn!(chat = %id, %error, "could not wait for an agent's sign-in");
    }
}

/// Whether the provider that an earlier daemon ran `source` in itself, without
/// a helper, has ended. It ends by itself soon after a daemon that was killed,
/// which held the other end of its pipes. False where nothing tells.
pub(super) fn earlier_provider_ended(
    registry: &super::SharedRegistry,
    source: &Session,
) -> Result<bool, String> {
    const ENDS: Duration = Duration::from_secs(2);
    // A helper keeps what the others run in, and says itself how it ended.
    if !super::super::chat::ran_in_daemon(source.launch.provider)
        || super::super::chat::has_native_owner(source).map_err(|error| error.message)?
    {
        return Ok(false);
    }
    let registry_lock = || registry.lock().unwrap_or_else(|p| p.into_inner());
    let (given, check_pending) = {
        let store = registry_lock();
        if store.has_provider_ended(source) {
            return Ok(true);
        }
        match store.authority_given_to(source)? {
            Some(given) => (Some(given), false),
            None => (None, true),
        }
    };
    let given = if check_pending {
        match abandoned_pending_authority(registry, source)? {
            PendingAuthority::Ended => {
                registry_lock().provider_ended(source);
                return Ok(true);
            }
            PendingAuthority::CheckToken(authority) => Some(authority),
            PendingAuthority::None => None,
        }
    } else {
        given
    };
    let Some(given) = given.as_ref().and_then(Authority::token) else {
        return Ok(false);
    };
    let until = Instant::now() + ENDS;
    loop {
        let runs = crate::daemon::lost_processes::provider_given(source.launch.provider, given);
        match runs {
            Ok(false) => {
                registry_lock().provider_ended(source);
                return Ok(true);
            }
            _ if Instant::now() < until => std::thread::sleep(Duration::from_millis(50)),
            Ok(true) => return Ok(false),
            Err(error) => {
                tracing::warn!(chat = %source.id, %error, "cannot tell whether a provider from before still runs");
                return Ok(false);
            }
        }
    }
}

enum PendingAuthority {
    None,
    Ended,
    CheckToken(Authority),
}

/// An earlier build whose refused start replaced `agent_authorities` and left a
/// pending row in `native_actor_ownerships` already proved the pre-helper
/// provider ended before starting its helper. Once that helper and its provider
/// are proved gone, do not let that leftover pending row refuse prompts for
/// good.
fn abandoned_pending_authority(
    registry: &super::SharedRegistry,
    source: &Session,
) -> Result<PendingAuthority, String> {
    let boot = crate::daemon::read_boot_id().map_err(|error| error.to_string())?;
    let (rows, current_authority) = {
        let store = registry.lock().unwrap_or_else(|p| p.into_inner());
        let mut after = None;
        let mut rows = Vec::new();
        loop {
            let page = store.native_actor_ownerships_in(
                after,
                128,
                crate::host::model::ActorCensus::Allocation(source.id),
            )?;
            if page.is_empty() {
                break;
            }
            for ownership in page {
                after = Some(ownership.actor());
                if ownership.source().id == source.id && ownership.owner().boot == boot {
                    let retired = store.native_actor_retirement(ownership.actor())?.is_some();
                    rows.push((ownership, retired));
                }
            }
        }
        let authority = store.authority_entry_for_session(source.id)?;
        (rows, authority)
    };
    if rows.is_empty() {
        return Ok(PendingAuthority::None);
    }
    let mut matching_pending = Vec::new();
    for (ownership, retired) in &rows {
        if !ownership.is_pending() {
            return Ok(PendingAuthority::None);
        }
        if *retired {
            if !ownership.owner().holder.is_gone() || !ownership.owner().root.is_gone() {
                return Ok(PendingAuthority::None);
            }
        } else {
            match chat::runtime::retained_actor_abandoned(
                &ownership.owner().holder,
                &ownership.owner().root,
            ) {
                Ok(true) => {}
                Ok(false) => return Ok(PendingAuthority::None),
                Err(error) => {
                    tracing::warn!(
                        actor = %ownership.actor(),
                        chat = %source.id,
                        %error,
                        "cannot tell whether an abandoned pending helper ended"
                    );
                    return Ok(PendingAuthority::None);
                }
            }
        }
        if ownership.source().launch.provider == source.launch.provider
            && ownership.source().proof != source.proof
        {
            matching_pending.push(ownership);
        }
    }
    if matching_pending.is_empty() {
        return Ok(PendingAuthority::None);
    }
    match current_authority {
        None => Ok(PendingAuthority::Ended),
        Some((authority, HostedSession::Chat(stored))) => {
            if matching_pending.iter().any(|ownership| {
                crate::agent_execution::same_chat_process(&stored, ownership.source())
            }) {
                Ok(PendingAuthority::CheckToken(authority))
            } else {
                Ok(PendingAuthority::None)
            }
        }
        Some((_, HostedSession::Terminal(_))) => Ok(PendingAuthority::None),
    }
}

/// The caller holds the registry and checked the stopped actor under the
/// host lock. Accept the exact original input together with the new binding.
pub(in crate::host) fn stage_stopped_login_prompt(
    store: &mut crate::host::model::Registry,
    stopped: &Session,
    started: &Session,
    origin: &Origin,
    limit: Option<&crate::agent_execution::directory::UsageLimit>,
    tool_rules_proven: bool,
) -> Result<Option<Accepted>, String> {
    let Some(agent) = bound_agent(store, stopped, origin)? else {
        return Ok(None);
    };
    let Some((_, _, request)) = refused_initial_prompt(store, &agent)? else {
        return Ok(None);
    };
    if !tool_rules_proven {
        return Err("The original prompt was kept because the stopped Antigravity launch did not pin its account's tool rules.".into());
    }
    if let Some(limit) = limit.filter(|limit| limit.resets_at.is_some()) {
        let reset = limit
            .reset
            .as_deref()
            .map(|reset| format!(", resets {reset}"))
            .unwrap_or_default();
        return Err(format!(
            "This agent is stopped by a usage limit ({}{reset}), so its prompt was not sent. Resume it once the limit resets.",
            limit.summary
        ));
    }
    store
        .adopt_acp_login_with_prompt(stopped, started, origin, &request, super::now())
        .map(Some)
        .map_err(|failure| failure.to_string())
}

pub(super) struct InitialLoginRetry {
    original: RunId,
    /// The agent session whose message the first task was, if one asked for
    /// the agent: given again, it is still that session's.
    owner: Option<crate::model::TerminalId>,
    session: Session,
}

impl InitialLoginRetry {
    /// The agent session whose message the first task given again is.
    pub(super) fn owner(&self) -> Option<crate::model::TerminalId> {
        self.owner
    }

    /// Recheck the exact actor, authorization, and run ordering under the
    /// same registry lock that accepts the recovered input.
    pub(super) fn require_current(
        &self,
        host: &SharedHost,
        store: &crate::host::model::Registry,
        origin: &Origin,
    ) -> Result<(), String> {
        if self.still_needed(host, store, origin)? {
            return Ok(());
        }
        Err("The original prompt was superseded before it could be submitted".into())
    }

    fn still_needed(
        &self,
        host: &SharedHost,
        store: &crate::host::model::Registry,
        origin: &Origin,
    ) -> Result<bool, String> {
        if super::super::chat::reopened_unnamed_login(host, self.session.id).as_ref()
            != Some(&self.session)
        {
            return Err(
                "The reopened conversation changed before its original prompt was submitted".into(),
            );
        }
        let Some(agent) = bound_agent(store, &self.session, origin)? else {
            return Ok(false);
        };
        Ok(store
            .initial_run_before_dispatch_of_later_work(agent.id, origin)?
            .is_some_and(|(initial, _)| initial.id == self.original))
    }
}

fn bound_agent(
    store: &crate::host::model::Registry,
    session: &Session,
    origin: &Origin,
) -> Result<Option<Agent>, String> {
    // A user may reopen another caller's agent without submitting work on
    // its behalf. The original caller owns the retry's idempotency key.
    Ok(store.agent_for_session(session.id)?.filter(|agent| {
        !agent.closed
            && &agent.origin == origin
            && matches!(&agent.session, Some(HostedSession::Chat(bound))
                // The name of a conversation in a helper is saved a moment
                // after the provider gives it.
                if bound == session
                    || bound.launch.session_id.is_none()
                        && crate::agent_execution::same_chat_process(bound, session))
    }))
}

/// An unnamed ACP actor that refused sign-in never became ready to receive
/// its initial prompt. Use the failed first run's identity to make repeat
/// requests idempotent.
fn refused_initial_prompt(
    store: &crate::host::model::Registry,
    agent: &Agent,
) -> Result<Option<(RunId, Option<crate::model::TerminalId>, Submit)>, String> {
    let Some((run, original)) =
        store.initial_run_before_dispatch_of_later_work(agent.id, &agent.origin)?
    else {
        return Ok(None);
    };
    if run.state != State::Failed
        || run.started_ms.is_some()
        || run.provider_key.is_some()
        || !run
            .result
            .diagnostic
            .as_deref()
            .is_some_and(|failure| chat::requires_sign_in(agent.spec.provider, failure))
    {
        return Ok(None);
    }
    if original
        .destination
        .launch()
        .is_none_or(|spec| spec.provider != agent.spec.provider)
    {
        return Ok(None);
    }
    Ok(Some((
        run.id,
        crate::agent_execution::owner_run_session(&original.idempotency_key),
        Submit {
            name: None,
            destination: Destination::Existing(agent.id),
            prompt: original.prompt,
            idempotency_key: format!("{RESUMED_SIGN_IN_KEY}{}", run.id),
        },
    )))
}

/// The boot pass already selected one saved session per lineage. Recheck
/// that exact selection before starting it instead of resolving an alias
/// through a fresh directory.
fn resume_for_boot(
    host: &SharedHost,
    stopped: &Stopped,
    source: &ListedSource,
    succession: &[TerminalId],
) -> Result<Option<(Resumed, BootStart)>, String> {
    let registry = registry(host)?;
    let gate = stopped.agent.map(|id| start_gate(host, id));
    let starting_gate = gate
        .as_ref()
        .map(|gate| gate.lock().unwrap_or_else(|p| p.into_inner()));
    let current = {
        let store = registry.lock().unwrap_or_else(|p| p.into_inner());
        let agent = store.agent_for_session(stopped.id)?;
        let lineage = store
            .session_lineage(stopped.id)?
            .unwrap_or(Lineage(stopped.id));
        if agent.as_ref().map(|agent| agent.id) != stopped.agent
            || lineage != source.lineage
            || store.lineage_succession(lineage)? != succession
        {
            return Ok(None);
        }
        // The scheduler can retire an untouched fresh run as soon as we
        // release the registry. Detached and reusable chats keep their slot.
        if let Some(agent) = &agent
            && let Origin::Automation { id } = agent.origin
            && agent.spec.surface == crate::agent_execution::Surface::Chat
            && !store.automation_chat_boot_resumable(id, agent.id)?
        {
            return Ok(None);
        }
        // Preparation can predate discovery. A previously unpresented
        // successor can gain a pane or hosted record with no lineage write.
        let mut newer = succession.iter().take_while(|id| **id != stopped.id);
        for &id in newer.clone() {
            if store
                .chat_pane_descriptor(id)?
                .is_some_and(|pane| !pane.is_unstarted())
            {
                return Ok(None);
            }
        }
        {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            if state.is_live(&stopped.id)
                || state.any_live(succession)
                || newer.any(|id| state.chats.contains_key(id))
            {
                return Ok(None);
            }
        }
        let Some(current) = descriptor_in(host, &store, stopped.id, agent.as_ref())? else {
            return Ok(None);
        };
        current
    };
    if current != source.session {
        return Ok(None);
    }
    open_for_work(host)?;
    let reopened = reopen(host, &current, Basis::Boot)?;
    drop(starting_gate);
    let Some(start) = reopened.boot else {
        return Ok(None);
    };
    // Deliver the exact receipt without a fallible lookup after launch.
    let resumed = Resumed {
        stopped: stopped.id,
        session: reopened.session.id,
        provider: reopened.session.launch.provider,
        title: stopped.title.clone(),
        agent: None,
        already_running: false,
        starting: true,
        note: reopened.note,
    };
    Ok(Some((resumed, start)))
}

fn describe_agent_binding(
    registry: &super::SharedRegistry,
    resumed: &mut Resumed,
    expected: Option<AgentId>,
) -> Result<(), String> {
    let bound = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agent_for_session(resumed.session)?
        .filter(|agent| !agent.closed);
    resumed.agent = bound.map(|agent| agent.id);
    if let Some(id) = expected.filter(|_| resumed.agent.is_none()) {
        add_note(
            &mut resumed.note,
            format!(
                "Its agent {id} did not take the reopened conversation over, so prompts for that agent still cannot reach it"
            ),
        );
    }
    Ok(())
}

/// Adds to what a resume already has to say.
fn add_note(note: &mut Option<String>, more: String) {
    *note = Some(match note.take() {
        Some(said) => format!("{} {more}", said.trim_end()),
        None => more,
    });
}

pub(super) struct Reopened {
    pub(super) session: Session,
    pub(super) note: Option<String>,
    starting: Option<bool>,
    boot: Option<BootStart>,
}

struct BootStart {
    provider: super::super::chat::BootProvider,
    /// A retained or paired start must confirm before the saved pane moves.
    recovery: Session,
    paired_source: Option<Session>,
}

/// Reopens `source`'s conversation as its pane would, and moves the pane
/// showing it to the process that now runs it. Returns that process.
pub(super) fn reopen(
    host: &SharedHost,
    source: &Session,
    basis: Basis<'_>,
) -> Result<Reopened, String> {
    reopen_at(host, source, basis, None)
}

pub(super) fn reopen_ordinary_pane(
    host: &SharedHost,
    source: &Session,
    pane: crate::terminal_ipc::PaneResumeOrigin,
) -> Result<Reopened, String> {
    reopen_at(host, source, Basis::Prompt, Some(pane))
}

fn reopen_at(
    host: &SharedHost,
    source: &Session,
    basis: Basis<'_>,
    pane_origin: Option<crate::terminal_ipc::PaneResumeOrigin>,
) -> Result<Reopened, String> {
    let registry = registry(host)?;
    // Record any settings chosen on the hosted chat before preparing a new
    // allocation so the reopened process carries them forward.
    super::continuation::last_look(host, source.id);
    // An agent's record keeps the descriptor it launched; the window showing
    // it saves the conversation its provider confirmed into the pane.
    let read_pane = || {
        registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .chat_pane_descriptor(source.id)
    };
    let unnamed = source.launch.session_id.is_none();
    let pane = if unnamed { read_pane()? } else { None };
    let source = pane
        .as_ref()
        .filter(|pane| {
            pane.launch.session_id.is_some()
                && crate::agent_execution::same_chat_process(pane, source)
        })
        .unwrap_or(source);
    // A paused history reader omits the terminal and has the reader's
    // proof. The exact stopped source determines which processes to reopen.
    let floor = floor::load().ok();
    let original = floor_resume_source(host, floor.as_ref(), source)?;
    let saved = original.unwrap_or(source);
    // The registry may still hold the original pane or an issued alias.
    // Use it for the pane update only if it names this same stopped source.
    let pane_for_resume = if original.is_some() && !unnamed {
        read_pane()?
    } else {
        None
    };
    let expected_pane = pane_for_resume
        .as_ref()
        .or(pane.as_ref())
        .filter(|pane| {
            original.is_some()
                && (*pane == source
                    || floor_resume_source(host, floor.as_ref(), pane) == Ok(original))
        })
        .unwrap_or(source);
    // A prompt reopens an agent whose provider ended, by itself, with the
    // daemon or with the computer. Its console ran no provider, so the agent
    // gets another as its prompt is sent.
    let dropped = match basis {
        Basis::Prompt => consoles::drop_ended(host, &registry, saved)?,
        _ => None,
    };
    let without_console = |session: &Session| {
        if let Some(alone) = dropped
            .as_ref()
            .filter(|alone| crate::agent_execution::same_chat_process(alone, session))
        {
            return Some(alone.clone());
        }
        (basis == Basis::Prompt
            && has_managed_console(session)
            && (dropped.is_some() || super::super::chat::from_earlier_boot(host, session)))
        .then(|| Session {
            terminal: None,
            ..session.clone()
        })
    };
    let (source_alone, saved_alone) = (without_console(source), without_console(saved));
    let source = source_alone.as_ref().unwrap_or(source);
    let saved = saved_alone.as_ref().unwrap_or(saved);
    let earlier_boot = super::super::chat::from_earlier_boot(host, source);
    // A chat descriptor can omit the terminal while the registry still
    // binds the original console to its agent. A chat-only start would
    // take over that agent and lose the console binding.
    let (bound, stopped_without_pane) = {
        let store = registry.lock().unwrap_or_else(|p| p.into_inner());
        let bound = store.agent_for_session(saved.id)?;
        let stopped_without_pane = if let Some(agent) = &bound
            && basis != Basis::Boot
            && !agent.closed
            && agent.console.is_none()
            && saved.terminal.is_none()
            && matches!(&agent.session, Some(HostedSession::Chat(bound)) if bound == saved)
        {
            store.agent_process_ended(agent.id)? && store.chat_pane_descriptor(saved.id)?.is_none()
        } else {
            false
        };
        (bound, stopped_without_pane)
    };
    if let Some(agent) = &bound
        && needs_saved_console(host, saved, agent)
    {
        let own = agent.console.as_ref().is_some_and(|console| {
            crate::agent_execution::console_agent(&console.launch).is_some()
        });
        return Err(if own {
            "This agent's console ended when the computer last restarted. Send the agent a prompt to reopen it with a new console; the provider was not started"
        } else {
            "This agent's terminal must reopen with it, from its pane in the app; the provider was not started"
        }
        .into());
    }
    if basis == Basis::Boot && !earlier_boot {
        return Err(
            "This boot already ran this conversation, so it is not resumed by itself".into(),
        );
    }
    if basis != Basis::Boot
        && bound.is_some()
        && let Some(session) =
            super::super::chat::codex_reconnect::reopen_stopped(host, saved, None, true)
                .map_err(|error| error.message)?
    {
        save_pane(host, &registry, expected_pane, &session);
        return Ok(Reopened {
            session,
            note: None,
            starting: Some(false),
            boot: None,
        });
    }
    let crashed = (basis != Basis::Boot)
        .then(|| super::super::chat::crash_resume(host, source))
        .flatten();
    let agent = bound
        .as_ref()
        .filter(|agent| !agent.closed)
        .map(|agent| agent.id);
    let or_close = |reason: String| match agent {
        Some(agent) => format!(
            "{reason}. Whoever started this agent can instead run `cagents agent close {agent}`, then start another"
        ),
        None => reason,
    };
    if let Some(super::super::chat::CrashResume::Refused(reason)) = &crashed {
        return Err(or_close(reason.clone()));
    }
    let queued = match crashed {
        Some(super::super::chat::CrashResume::Queued(queued)) => Some(queued),
        _ => None,
    };
    if queued.is_some() && !matches!(basis, Basis::Explicit(_)) {
        return Err(format!(
            "{} stopped with messages still queued, so it was not started again. Resuming keeps them for the chat's draft, unsent. Run `cagents resume {}`, then send the message again",
            source.launch.provider.label(),
            source.id
        ));
    }
    if crashed == Some(super::super::chat::CrashResume::Repeated)
        && !matches!(basis, Basis::Explicit(_))
    {
        return Err(format!(
            "{} stopped again before it finished a turn, so it was not started once more. Run `cagents resume {}`, then send the message again",
            source.launch.provider.label(),
            source.id
        ));
    }
    if basis != Basis::Boot
        && (crashed.is_some()
            || super::super::chat::can_resume_stopped_login(host, source)
            || super::super::chat::can_resume_parked_direct(host, source))
    {
        let response = super::super::chat::resume_direct(
            host,
            EXECUTION_CLIENT,
            source.clone(),
            Default::default(),
            match basis {
                Basis::Explicit(origin) => Some(origin),
                _ => None,
            },
            pane_origin,
        )
        .map_err(|error| {
            if queued.is_some() && !error.retryable {
                or_close(error.message)
            } else {
                error.message
            }
        })?;
        let ServerResponse::ChatAttached { session, .. } = response else {
            return Err("The daemon did not attach the reopened conversation".into());
        };
        save_pane(host, &registry, expected_pane, &session);
        return Ok(Reopened {
            session,
            note: queued.map(|queued| match queued {
                1 => "The message still queued is kept for the chat's draft, unsent.".to_owned(),
                _ => format!(
                    "The {queued} messages still queued are kept for the chat's draft, unsent."
                ),
            }),
            starting: Some(false),
            boot: None,
        });
    }
    let request = |request| {
        super::super::chat::process(host, EXECUTION_CLIENT, request)
            .map_err(|error: ProtocolError| error.message)
    };
    let (proof, unhosted, ended_here) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let hosted = state.chats.get(&source.id);
        if hosted.is_some_and(|record| record.provider_running()) {
            return Err("This conversation is already running".into());
        }
        (
            state.proof().clone(),
            hosted.is_none(),
            hosted.is_some_and(|record| !record.handle().is_read_only_history()),
        )
    };
    // A computer that restarted recorded no stop, and nothing of that boot is
    // left to write the conversation. Its pane, if it has one, follows.
    let ended_with_boot = earlier_boot
        && unhosted
        && basis != Basis::Boot
        && original.is_none()
        && pane_origin.is_none()
        && saved.terminal.is_none()
        && bound
            .as_ref()
            .is_some_and(|agent| !agent.closed && agent.console.is_none());
    // Nor did a daemon that was killed. A pane opens its chat again once
    // nothing is left that could write it, and so does a prompt.
    let ended_with_daemon = unhosted
        && !earlier_boot
        && original.is_none()
        && pane_origin.is_none()
        && super::super::chat::codex_reconnect::can_reopen_saved_chat(host, saved);
    if (stopped_without_pane || ended_with_boot || ended_with_daemon)
        && saved.owns_codex_listener()
        && !saved.native_continuity.retains_provider()
        && saved.proof.as_ref() != Some(&proof)
        && let Some(agent) = bound
    {
        super::super::chat::codex_reconnect::restore_under_start_gate(
            host,
            saved,
            registry.clone(),
            agent.id,
        )
        .map_err(|error| error.message)?;
        let session =
            super::super::chat::resolve_upgrade(host, saved).map_err(|error| error.message)?;
        save_pane(host, &registry, expected_pane, &session);
        return Ok(Reopened {
            session,
            note: None,
            starting: Some(false),
            boot: None,
        });
    }
    if basis == Basis::Prompt && has_managed_console(saved) {
        return Err("cagents can't tell whether this agent's provider still runs, so nothing was started in its place. Once it has ended, send the agent a prompt again".into());
    }
    let codex_pair = will_reopen_codex_terminal(saved)?;
    if codex_pair && basis == Basis::Prompt {
        return Err(format!(
            "Run `cagents resume {}` to reopen the conversation and its terminal before sending a prompt",
            source.id
        ));
    }
    // A successor prepared but never started is prepared again, as its pane
    // does: that is what refuses while an earlier process may still write
    // its conversation.
    let prepare = source.native_continuity.retains_provider()
        || chat::is_unstarted_resume_successor(source)
        || original.is_some()
        || codex_pair
        || pane_origin.is_some();
    let mut start = if prepare {
        let prepared = if let Some(origin) = &pane_origin {
            super::super::chat::prepare_ordinary_pane_resume(host, saved.clone(), origin)
                .map_err(|error| error.message)?
        } else {
            let ServerResponse::ChatResumePrepared { session } =
                request(ClientRequest::ChatPrepareResume {
                    source: saved.clone(),
                })?
            else {
                return Err("The daemon answered the resume with something else".into());
            };
            session
        };
        start_prepared(saved, prepared)?
    } else {
        if source.launch.session_id.is_none() {
            return Err(
                "This conversation never recorded a provider conversation to resume; start a new one instead"
                    .into(),
            );
        }
        if basis == Basis::Prompt
            && !ended_here
            && !earlier_boot
            && !(stopped_without_pane
                && !super::super::chat::has_native_owner(source).map_err(|error| error.message)?)
            && !earlier_provider_ended(&registry, source)?
        {
            return Err(format!(
                "The daemon restarted since its provider last ran, so it cannot tell whether that process still writes the conversation. Once it has ended, resume it with `cagents resume {}`",
                source.id
            ));
        }
        // The live daemon proved itself on this request; the start carries
        // its proof, as a pane's restore does, and the daemon checks it
        // against any closed record it still holds under this ID.
        let mut session = source.clone();
        session.proof = Some(proof.clone());
        session
    };
    if !prepare && let Some(terminal) = &source.terminal {
        if terminal.id != source.id {
            return Err(
                "The saved source terminal has a different allocation from this conversation"
                    .into(),
            );
        }
        // A legacy conversion's terminal ran the provider itself. Replaying
        // that recipe alongside the native provider would give it two writers.
        super::super::chat::require_ended_resume_terminal(host, terminal, &proof, earlier_boot)?;
        start.terminal = None;
    }
    if start.launch.needs_read_only_history() {
        return Err(format!(
            "The saved working directory {} is missing. Restore it before resuming the provider",
            start.launch.recipe.working_directory.display()
        ));
    }
    if basis == Basis::Boot {
        use super::super::chat::BootProvider;
        let (session, provider) =
            super::super::chat::start_for_boot_resume(host, EXECUTION_CLIENT, start, codex_pair)
                .map_err(|error| error.message)?;
        let keeps_source = codex_pair || matches!(provider, Some(BootProvider::Confirming(_)));
        if !keeps_source {
            save_pane(host, &registry, expected_pane, &session);
        }
        let boot = provider.map(|provider| BootStart {
            provider,
            recovery: if keeps_source {
                expected_pane
            } else {
                &session
            }
            .clone(),
            paired_source: codex_pair.then(|| saved.clone()),
        });
        return Ok(Reopened {
            session,
            note: None,
            starting: Some(boot.is_some()),
            boot,
        });
    }
    let response = if codex_pair {
        // Keep the original pane and agent binding until both views attach
        // so a temporary terminal failure can reuse this same provider.
        super::super::chat::start_for_paired_resume(host, EXECUTION_CLIENT, start)
            .map_err(|error| error.message)?
    } else if !prepare && ended_here {
        // A completed local provider that exited with a failure stays hosted
        // to own that failure until closed or replaced.
        super::super::chat::start_replacing_completed(host, EXECUTION_CLIENT, start)
            .map_err(|error| error.message)?
    } else {
        request(ClientRequest::ChatStart {
            session: start,
            source: None,
            terminate_source: false,
            execution_environment: Default::default(),
        })?
    };
    let ServerResponse::ChatAttached {
        session: started, ..
    } = response
    else {
        return Err("The daemon answered the start with something else".into());
    };
    if codex_pair {
        return finish_codex_pair(host, &registry, expected_pane, started);
    }
    save_pane(host, &registry, expected_pane, &started);
    Ok(Reopened {
        session: started,
        note: None,
        starting: None,
        boot: None,
    })
}

fn floor_resume_source<'a>(
    host: &SharedHost,
    floor: Option<&'a floor::Ledger>,
    source: &'a Session,
) -> Result<Option<&'a Session>, String> {
    floor.map_or(Ok(None), |ledger| {
        super::super::chat::floor_history::resume_source(host, ledger, source)
            .map_err(str::to_owned)
    })
}

fn will_reopen_codex_terminal(source: &Session) -> Result<bool, String> {
    let Some(terminal) = &source.terminal else {
        return Ok(false);
    };
    if has_managed_console(source) {
        return Err(
            "Only a prompt reopens an agent that runs in a terminal, with a new console. Send it one; the provider was not started"
                .into(),
        );
    }
    if source.launch.provider != crate::agent::Provider::Codex {
        return Ok(false);
    }
    if terminal.id != source.id || !super::super::chat::can_reopen_codex_terminal(source) {
        return Err(
            "The saved Codex terminal cannot be reopened as a view of this exact conversation"
                .into(),
        );
    }
    Ok(true)
}

/// A failed terminal start leaves the original paired pane in the registry.
/// A later explicit resume can finish that pair against the exact successor
/// that is already serving its thread.
fn retry_codex_pair(
    host: &SharedHost,
    registry: &super::SharedRegistry,
    authority: &Authority,
    asker: &Asker,
    agents: &[Agent],
    running: &Member,
) -> Result<Option<(TerminalId, Reopened)>, String> {
    if running.session.surface != Surface::Chat
        || running.session.provider != Some(crate::agent::Provider::Codex)
    {
        return Ok(None);
    }
    let Some(started) = hosted_provider(host, running.session.id) else {
        return Ok(None);
    };
    let prior = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .lineage_succession(running.session.lineage)?;
    let mut floor = None;
    let mut source = None;
    for id in prior {
        if id == started.id || !asker.may_resume(open_agent(agents, id)) {
            continue;
        }
        let Some(pane) = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .chat_pane_descriptor(id)?
        else {
            continue;
        };
        if pane.launch.provider != crate::agent::Provider::Codex {
            continue;
        }
        let floor = floor.get_or_insert_with(|| floor::load().ok());
        let saved = match floor_resume_source(host, floor.as_ref(), &pane) {
            Ok(source) => source.unwrap_or(&pane),
            // Another saved conversation in the lineage can be ambiguous
            // without affecting the provider the caller already has.
            Err(reason) if is_exact_paired_successor(&pane, &started) => return Err(reason),
            Err(_) => continue,
        };
        if will_reopen_codex_terminal(saved) == Ok(true)
            && is_exact_paired_successor(saved, &started)
        {
            source = Some(pane);
            break;
        }
    }
    let Some(source) = source else {
        return Ok(None);
    };
    let gate = open_agent(agents, source.id).map(|agent| start_gate(host, agent.id));
    let _starting_gate = gate
        .as_ref()
        .map(|gate| gate.lock().unwrap_or_else(|p| p.into_inner()));
    open_for_work(host)?;
    let act = asker.begin(host, authority, source.id, open_agent(agents, source.id))?;
    let finished = finish_codex_pair(host, registry, &source, started);
    // It notes why the terminal didn't open.
    act.end(match &finished {
        Ok(Reopened { note: None, .. }) => Outcome::Done,
        _ => Outcome::Refused,
    });
    finished.map(|reopened| Some((source.id, reopened)))
}

fn hosted_provider(host: &SharedHost, id: TerminalId) -> Option<Session> {
    host.lock()
        .unwrap_or_else(|p| p.into_inner())
        .chats
        .get(&id)
        .filter(|record| record.provider_running())
        .map(|record| record.current_session())
}

fn is_exact_paired_successor(source: &Session, started: &Session) -> bool {
    let mut expected = source.clone();
    expected.reset_owned_codex_listener();
    expected.id = started.id;
    expected.terminal = None;
    expected.launch == started.launch || expected.resolved_to_owned_codex_listener(started)
}

fn finish_codex_pair(
    host: &SharedHost,
    registry: &super::SharedRegistry,
    source: &Session,
    started: Session,
) -> Result<Reopened, String> {
    let starting = settle(host, &started)?;
    Ok(attach_codex_pair(
        host, registry, source, started, None, starting,
    ))
}

fn attach_codex_pair(
    host: &SharedHost,
    registry: &super::SharedRegistry,
    source: &Session,
    started: Session,
    expected: Option<&chat::runtime::Handle>,
    starting: bool,
) -> Reopened {
    let paired = if starting {
        Err("The provider is still starting".into())
    } else {
        super::super::chat::reopen_codex_terminal(host, EXECUTION_CLIENT, &started, expected)
            .map_err(|error| error.message)
    };
    let (session, note) = match paired {
        Ok(paired) => {
            super::follow_restart(host, &paired);
            save_pane(host, registry, source, &paired);
            (paired, None)
        }
        Err(reason) => (
            started,
            Some(format!(
                "{reason}. Run `cagents resume {}` again to restore the paired terminal",
                source.id
            )),
        ),
    };
    Reopened {
        session,
        note,
        starting: Some(starting),
        boot: None,
    }
}

pub(super) fn save_pane(
    host: &SharedHost,
    registry: &super::SharedRegistry,
    source: &Session,
    started: &Session,
) {
    let moved = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .adopt_resumed_chat_pane(source, started);
    match moved {
        Ok(true) => super::announce(host, registry),
        Ok(false) => {}
        Err(error) => {
            tracing::warn!(chat = %started.id, %error, "the reopened conversation's pane still names its stopped process");
        }
    }
}

/// What starts after the daemon prepared `asked` as `prepared`: the
/// conversation itself when a live owner keeps it or a shared Codex server may
/// serve it, which the start restores and reattaches, never replacing it, as
/// the pane's does; or the successor preparation gave it.
fn start_prepared(asked: &Session, prepared: Session) -> Result<Session, String> {
    if !chat::is_prepared_resume(asked, &prepared) {
        return Err(
            "The daemon's resume would not reopen this exact conversation, so nothing was started"
                .into(),
        );
    }
    Ok(prepared)
}

/// Reopens the conversation of an agent a person talks to, which messages
/// reach only while it runs, after its provider ended by itself. Does nothing
/// while it runs. Its caller holds the daemon control gate.
pub(in crate::host) fn reopen_ended(host: &SharedHost, agent: &Agent) -> Result<(), String> {
    let gate = start_gate(host, agent.id);
    let _start = gate.lock().unwrap_or_else(|p| p.into_inner());
    let registry = registry(host)?;
    let agent = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agent(agent.id)?;
    let Some(HostedSession::Chat(session)) = agent.session.as_ref().filter(|_| !agent.closed)
    else {
        return Err("The agent has no open conversation".into());
    };
    let Some(source) = descriptor(host, &registry, session.id, Some(&agent))? else {
        return Ok(());
    };
    open_for_work(host)?;
    super::resume(host, &registry, &agent, &source).map(drop)
}

/// Reopens the conversation that `source` names, whose provider ended with the
/// daemon that ran it, for a window that shows it. Nothing is sent to it. False
/// when no open agent has it. Its caller holds the daemon control gate.
pub(in crate::host) fn reopen_for_window(
    host: &SharedHost,
    source: &Session,
) -> Result<bool, String> {
    let registry = registry(host)?;
    let agent = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agent_for_session(source.id)?;
    let Some(agent) = agent else {
        return Ok(false);
    };
    let gate = start_gate(host, agent.id);
    let _start = gate.lock().unwrap_or_else(|p| p.into_inner());
    // Another window or a prompt may have opened it in the meantime.
    if host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .chats
        .contains_key(&source.id)
    {
        return Ok(true);
    }
    let agent = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agent(agent.id)?;
    if agent.closed {
        return Ok(false);
    }
    super::resume(host, &registry, &agent, source).map(|_| true)
}

/// Refuses new work while the daemon is closing or an update holds it back,
/// as the courier's own starts are refused.
fn open_for_work(host: &SharedHost) -> Result<(), String> {
    crate::host::client::ensure_control_open(host).map_err(|_| super::NEW_WORK_HELD.to_owned())?;
    if mailbox::defers_for_update(host) {
        return Err(super::NEW_WORK_HELD.into());
    }
    Ok(())
}

/// Whether there is a saved conversation for the daemon to try to reopen.
fn resumable(host: &SharedHost, session: &Session) -> bool {
    !has_managed_console(session)
        && (has_saved_conversation(session)
            || super::super::chat::can_resume_stopped_login(host, session))
}

fn has_saved_conversation(session: &Session) -> bool {
    session.launch.session_id.is_some() || session.native_continuity.retains_provider()
}

fn needs_saved_console(host: &SharedHost, session: &Session, agent: &Agent) -> bool {
    agent.console.is_some()
        && (super::super::chat::from_earlier_boot(host, session)
            // Paused upgrade history can carry this daemon's proof even
            // when the last provider and its console belonged to a prior boot.
            || matches!(&agent.session, Some(HostedSession::Chat(saved))
                if super::super::chat::from_earlier_boot(host, saved)))
}

fn has_managed_console(session: &Session) -> bool {
    session
        .terminal
        .as_ref()
        .is_some_and(|terminal| crate::agent_execution::console_agent(&terminal.launch).is_some())
}

const READ_ONLY_RESUME: &str = "The conversation is only available as saved history. Restore its working directory before resuming the provider";

/// Waits a bounded time for the provider `started` runs to be ready, and
/// fails with its reason when it stops instead. Returns whether it is still
/// starting.
fn settle(host: &SharedHost, started: &Session) -> Result<bool, String> {
    let session = started.id;
    let provider = started.launch.provider;
    let deadline = Instant::now() + SETTLE;
    loop {
        let handle = host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .chats
            .get(&session)
            .map(|record| record.handle());
        let Some(handle) = handle else {
            return Err("The reopened conversation stopped as soon as it started".into());
        };
        if handle.is_read_only_history() {
            return Err(READ_ONLY_RESUME.into());
        }
        if handle.is_completed() {
            return Err(match handle.failure() {
                Some(failure) => chat::failure::summary(provider, &failure).into_owned(),
                None => "The reopened conversation stopped as soon as it started".into(),
            });
        }
        if handle.is_ready() {
            return Ok(false);
        }
        if Instant::now() >= deadline {
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The saved descriptor of the stopped conversation `id`: the one this
/// daemon still holds, else the one its pane saves, else its agent's. `None`
/// when this daemon runs it now.
fn descriptor(
    host: &SharedHost,
    registry: &super::SharedRegistry,
    id: TerminalId,
    agent: Option<&Agent>,
) -> Result<Option<Session>, String> {
    let store = registry.lock().unwrap_or_else(|p| p.into_inner());
    descriptor_in(host, &store, id, agent)
}

fn descriptor_in(
    host: &SharedHost,
    store: &crate::host::model::Registry,
    id: TerminalId,
    agent: Option<&Agent>,
) -> Result<Option<Session>, String> {
    if agent.is_none() && store.archived_automation_session(id)? {
        return Ok(None);
    }
    let reader = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        match state.chats.get(&id) {
            Some(_) if state.chat_availability(id) == crate::host::chat::Availability::Running => {
                return Ok(None);
            }
            Some(record) if record.handle().is_read_only_history() => {
                Some(record.current_session())
            }
            Some(record) => return Ok(Some(record.current_session())),
            None => None,
        }
    };
    let pane = store.chat_pane_descriptor(id)?;
    match (reader, pane) {
        (Some(reader), Some(pane))
            if Session {
                proof: reader.proof.clone(),
                ..pane.clone()
            } == reader =>
        {
            // The reader's proof describes when its history was loaded.
            // The pane still records the boot that ran the provider.
            return Ok(Some(pane));
        }
        (Some(reader), _) => return Ok(Some(reader)),
        (None, Some(pane)) => return Ok(Some(pane)),
        (None, None) => {}
    }
    match agent.and_then(|agent| agent.session.as_ref()) {
        Some(HostedSession::Chat(session)) if session.id == id => Ok(Some(session.clone())),
        _ => Err(format!(
            "Session {id} has no saved conversation to resume; it may have been closed"
        )),
    }
}

/// The open agent whose session `id` is.
pub(super) fn open_agent(agents: &[Agent], id: TerminalId) -> Option<&Agent> {
    agents.iter().find(|agent| {
        !agent.closed
            && agent
                .session
                .as_ref()
                .is_some_and(|session| session.id() == id)
    })
}

/// Who asks to resume conversations, and which ones that lets them.
pub(super) struct Asker {
    pub(super) origin: Origin,
    /// It is an agent's session on this computer, and had Full approvals when
    /// this was read.
    full: bool,
}

impl Asker {
    /// The caller `authority` acting as `origin`. Reads its approvals, so
    /// call it without the registry's lock.
    pub(super) fn of(host: &SharedHost, authority: &Authority, origin: Origin) -> Self {
        let full = matches!(origin, Origin::Child { .. })
            && super::terminals::full_agent(host, authority).unwrap_or(false);
        Self { origin, full }
    }

    /// The person and an agent on this computer with Full approvals resume
    /// anything; any other session, and an automation, only what it started.
    pub(super) fn may_resume(&self, agent: Option<&Agent>) -> bool {
        self.full || self.may_resume_as_its_own(agent)
    }

    fn may_resume_as_its_own(&self, agent: Option<&Agent>) -> bool {
        self.origin == Origin::User || agent.is_some_and(|agent| agent.origin == self.origin)
    }

    fn admit(&self, id: TerminalId, agent: Option<&Agent>) -> Result<(), String> {
        if self.may_resume(agent) {
            return Ok(());
        }
        Err(format!(
            "Session {id} is not yours to resume: a session may resume only the agents it started, unless it runs on this computer with Full approvals. Ask the person to run `cagents resume {id}`"
        ))
    }

    /// Admits resuming `id` as it starts. What only Full approvals allow
    /// needs them still, as they may have been lowered since they were read,
    /// and is an act the daemon's log names the agent for.
    pub(super) fn begin(
        &self,
        host: &SharedHost,
        authority: &Authority,
        id: TerminalId,
        agent: Option<&Agent>,
    ) -> Result<Act, String> {
        let lineage = match &self.origin {
            Origin::Child { parent } if !self.may_resume_as_its_own(agent) => {
                Self::of(host, authority, self.origin.clone()).admit(id, agent)?;
                Some(*parent)
            }
            _ => None,
        };
        Ok(Act::by(lineage, "resume_session", id.to_string()))
    }
}

pub(super) enum Resolved<'a> {
    /// The lineage `handle` names runs now, as this session.
    Running(&'a Member),
    /// This stopped chat, with its title.
    Stopped(TerminalId, Option<String>),
}

impl Resolved<'_> {
    fn require_exact(&self, expected: TerminalId) -> Result<(), String> {
        let id = match self {
            Self::Running(member) => member.session.id,
            Self::Stopped(id, _) => *id,
        };
        if id != expected {
            return Err("This chat's agent now runs another conversation.".into());
        }
        Ok(())
    }
}

/// Whether `member` truly has a provider process running (or starting) now.
/// A parked or retiring chat has no running provider and must not be reported
/// as already running by `cagents resume`.
fn member_runs(host: &SharedHost, member: &Member) -> bool {
    if member.exited {
        return false;
    }
    match member.session.surface {
        Surface::Chat => {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            state.chat_availability(member.session.id) == crate::host::chat::Availability::Running
                || state.chat_spawning.contains_key(&member.session.id)
        }
        Surface::Terminal => true,
    }
}

/// The one conversation `handle` names among the listed provider sessions
/// and open agents, by an open agent's `--name` handle or by session, lineage
/// or agent ID (whole or a prefix), as `cagents send` names its recipient. A
/// lineage with a running session resolves to that session; `latest_first`
/// reads a lineage's sessions, latest first, `mine` says whether the caller
/// may resume a session, `runs` says whether a member actually has a running
/// provider, and `has_pane` says whether a chat has an open pane.
#[allow(clippy::too_many_arguments)]
pub(super) fn resolve<'a>(
    members: impl Iterator<Item = &'a Member>,
    agents: &[Agent],
    origin: &Origin,
    handle: &str,
    latest_first: impl FnOnce(Lineage) -> Result<Vec<TerminalId>, String>,
    mine: impl Fn(TerminalId) -> bool,
    runs: impl Fn(&Member) -> bool,
    has_pane: impl Fn(TerminalId) -> bool,
) -> Result<Resolved<'a>, String> {
    let handle = handle.trim().to_ascii_lowercase();
    let named_agent = super::named_agent::resolve(agents, Some(origin), &handle)?;
    if named_agent.is_none() && handle.len() < MIN_ID_PREFIX {
        return Err(format!(
            "Name the session by at least {MIN_ID_PREFIX} characters of its ID"
        ));
    }
    let matches = |id: &dyn std::fmt::Display| {
        handle.len() >= MIN_ID_PREFIX && id.to_string().starts_with(&handle)
    };
    let members: Vec<&Member> = members
        .filter(|member| member.session.provider.is_some())
        .collect();
    let agent_of = |id: TerminalId| open_agent(agents, id);
    let named: Vec<&Member> = if let Some(agent) = named_agent {
        let own_session = agent.session.as_ref().map(HostedSession::id);
        let own: Vec<&Member> = members
            .iter()
            .copied()
            .filter(|member| {
                own_session == Some(member.session.id)
                    || agent_of(member.session.id).is_some_and(|bound| bound.id == agent.id)
            })
            .collect();
        let own_lineages: BTreeSet<Lineage> =
            own.iter().map(|member| member.session.lineage).collect();
        if let Some(other) = members.iter().copied().find(|member| {
            !own_lineages.contains(&member.session.lineage)
                && own_session != Some(member.session.id)
                && agent_of(member.session.id).is_none_or(|bound| bound.id != agent.id)
                && (matches(&member.session.id)
                    || matches(&member.session.lineage)
                    || agent_of(member.session.id).is_some_and(|bound| matches(&bound.id)))
        }) {
            return Err(format!(
                "{handle:?} matches agent {} by name and session {} by ID; use a full ID",
                agent.id, other.session.id
            ));
        }
        if let Some(other) = agents.iter().find(|other| {
            !other.closed
                && other.id != agent.id
                && other.session.as_ref().is_some_and(|session| {
                    matches!(session, HostedSession::Chat(_))
                        && (matches(&other.id) || matches(&session.id()))
                })
        }) {
            return Err(format!(
                "{handle:?} matches agent {} by name and agent {} by ID; use a full ID",
                agent.id, other.id
            ));
        }
        if own.is_empty() {
            return match &agent.session {
                Some(HostedSession::Chat(session)) => {
                    Ok(Resolved::Stopped(session.id, agent.name.clone()))
                }
                Some(HostedSession::Terminal(_)) => Err(format!(
                    "{handle} names no stopped conversation; a terminal session reopens from its pane in the app"
                )),
                None => Err(format!(
                    "Agent {handle:?} ({}) has no saved conversation to resume",
                    agent.id
                )),
            };
        }
        own
    } else {
        members
            .iter()
            .copied()
            .filter(|member| {
                matches(&member.session.id)
                    || matches(&member.session.lineage)
                    || agent_of(member.session.id).is_some_and(|agent| matches(&agent.id))
            })
            .collect()
    };
    let lineages: BTreeSet<_> = named.iter().map(|member| member.session.lineage).collect();
    if lineages.len() > 1 {
        return Err(format!(
            "{} sessions match {handle}; give more of the ID",
            lineages.len()
        ));
    }
    let Some(lineage) = lineages.into_iter().next() else {
        // An open agent whose conversation no pane or process shows.
        let mut found = agents.iter().filter(|agent| {
            !agent.closed
                && agent.session.as_ref().is_some_and(|session| {
                    matches!(session, HostedSession::Chat(_))
                        && (matches(&agent.id) || matches(&session.id()))
                })
        });
        return match (found.next(), found.next()) {
            (Some(agent), None) => Ok(Resolved::Stopped(
                agent.session.as_ref().expect("filtered").id(),
                agent.name.clone(),
            )),
            (Some(_), Some(_)) => Err(format!(
                "More than one agent matches {handle}; give more of the ID"
            )),
            (None, _) => Err(format!(
                "{NO_CONVERSATION} {handle}; `cagents resume` lists the stopped sessions you can resume"
            )),
        };
    };
    let lineage_id = lineage;
    let lineage: Vec<&Member> = members
        .iter()
        .copied()
        .filter(|member| member.session.lineage == lineage_id)
        .collect();
    if let Some(running) = lineage
        .iter()
        .copied()
        .filter(|member| runs(member))
        .min_by_key(|member| {
            let exact_match = member.session.id != lineage_id.0 && matches(&member.session.id);
            (
                !exact_match,
                member.session.surface != Surface::Chat,
                !has_pane(member.session.id),
                std::cmp::Reverse(member.active_at),
                member.session.id,
            )
        })
    {
        return Ok(Resolved::Running(running));
    }
    let mut stopped: Vec<&Member> = lineage
        .iter()
        .copied()
        .filter(|member| member.session.surface == Surface::Chat)
        .collect();
    let rank: std::collections::HashMap<TerminalId, usize> = latest_first(lineage_id)?
        .into_iter()
        .enumerate()
        .map(|(position, id)| (id, position))
        .collect();
    stopped.sort_by_key(|member| {
        (
            !has_pane(member.session.id),
            rank.get(&member.session.id).copied().unwrap_or(usize::MAX),
            std::cmp::Reverse(member.active_at),
            member.session.id,
        )
    });
    // A session named by its own ID is that one, and an agent named by its
    // name or ID is its own session. Otherwise the handle names the lineage,
    // which reopens the conversation a listing offers for it: the latest one
    // the caller may resume. The root's session ID is the lineage's ID, so the
    // root named whole or by a prefix is the lineage too: reopening the root
    // past a later conversation would continue a stale one.
    let only = |chosen: Vec<&'a Member>| match chosen.as_slice() {
        [one] => Some(*one),
        _ => None,
    };
    let chosen = if let Some(agent) = named_agent {
        only(
            stopped
                .iter()
                .copied()
                .filter(|member| {
                    agent.session.as_ref().map(HostedSession::id) == Some(member.session.id)
                        || agent_of(member.session.id).is_some_and(|bound| bound.id == agent.id)
                })
                .collect(),
        )
    } else {
        only(
            stopped
                .iter()
                .copied()
                .filter(|member| member.session.id != lineage_id.0 && matches(&member.session.id))
                .collect(),
        )
        .or_else(|| {
            only(
                stopped
                    .iter()
                    .copied()
                    .filter(|member| {
                        agent_of(member.session.id).is_some_and(|agent| matches(&agent.id))
                    })
                    .collect(),
            )
        })
    }
    .or_else(|| {
        stopped
            .iter()
            .copied()
            .find(|member| mine(member.session.id))
            .or_else(|| stopped.first().copied())
    });
    match chosen {
        Some(member) => Ok(Resolved::Stopped(
            member.session.id,
            member.session.title.clone(),
        )),
        None => Err(format!(
            "{handle} names no stopped conversation; a terminal session reopens from its pane in the app"
        )),
    }
}

/// Whether the person asked for sessions to resume when this computer starts:
/// the `resume_sessions_after_reboot` preference, off unless it says otherwise.
fn resumes_after_boot() -> bool {
    let Some(path) = crate::instance::settings_path() else {
        return false;
    };
    crate::settings::resume_sessions_after_reboot(&path).unwrap_or_else(|error| {
        tracing::warn!(%error, "sessions are not resumed now that this computer started");
        false
    })
}

/// Names the last boot whose resume ran to the end, in the daemon's data
/// directory, which a logout leaves in place. Only the first daemon of a boot
/// resumes anything by itself: one restarted later in that boot, as by an
/// update or after a crash, finds its boot here and leaves what is stopped
/// for the person.
const HANDLED_BOOT: &str = "resumed-boot";
const HANDLED_BOOT_LIMIT: u64 = 256;

fn handled_boot_directory() -> Option<std::path::PathBuf> {
    crate::instance::project_dirs().map(|dirs| dirs.data_local_dir().to_path_buf())
}

/// The boot `directory` records as handled, if it records one.
fn handled_boot(directory: &std::path::Path) -> Result<Option<BootId>, String> {
    use std::io::Read;
    let path = directory.join(HANDLED_BOOT);
    let file = match crate::secure_file::open_existing_private_file_readonly(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
    };
    let mut recorded = String::new();
    file.take(HANDLED_BOOT_LIMIT)
        .read_to_string(&mut recorded)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let recorded = recorded.trim();
    Ok((!recorded.is_empty()).then(|| BootId::new(recorded)))
}

/// Records `boot` as handled, replacing the file whole so a crash leaves
/// either the earlier boot or this one.
fn record_handled_boot(directory: &std::path::Path, boot: &BootId) -> Result<(), String> {
    use crate::fs_safety;
    use std::io::Write;
    let failed = |error: &dyn std::fmt::Display| {
        format!(
            "cannot record {} as resumed: {error}",
            directory.join(HANDLED_BOOT).display()
        )
    };
    crate::secure_file::prepare_private_directory(directory).map_err(|e| failed(&e))?;
    let root = fs_safety::Root::open(directory).map_err(|e| failed(&e))?;
    let (mut file, temporary) =
        fs_safety::create_temporary_in(&root, 0o600).map_err(|e| failed(&e))?;
    let written = (|| {
        file.write_all(format!("{boot}\n").as_bytes())?;
        file.sync_all()?;
        fs_safety::rename_within(&root, &temporary, HANDLED_BOOT.as_ref())
            .map_err(std::io::Error::other)
    })();
    if let Err(error) = written {
        let _ = fs_safety::unlink_within(&root, &temporary);
        return Err(failed(&error));
    }
    if let Err(error) = fs_safety::sync_directory(&root) {
        tracing::debug!(%error, "the resumed boot may not survive a crash");
    }
    Ok(())
}

/// What the daemon's own resume did when it started.
#[derive(Debug)]
pub(super) enum AfterBoot {
    /// This boot's resume already ran, so this daemon was restarted within it.
    AlreadyRan,
    /// The person did not ask for it.
    Off,
    Ran(Pass),
}

/// One run of the resume over what an earlier boot left stopped.
#[derive(Debug, Default)]
pub(super) struct Pass {
    pub(super) resumed: Vec<Resumed>,
    /// Each session that could not resume, with why.
    pub(super) failed: Vec<(Stopped, String)>,
    /// Stopped sessions it did not try: ones only their pane in the app can
    /// reopen, and ones whose saved record cannot prove their process ended.
    /// `cagents resume` lists or counts them.
    pub(super) left: Vec<Session>,
    /// The daemon stopped taking new work, as for an update or a shutdown,
    /// before the pass ended. The next daemon of this boot runs it again.
    pub(super) interrupted: bool,
}

/// Once the daemon serves, puts away the consoles an earlier boot ran. Then
/// resumes, if the person opted in and this is the first daemon of this boot to
/// get this far, stopped conversations from an earlier boot. The scheduler
/// retains control of untouched fresh runs.
/// Each failed resume is announced and stays listed by `cagents resume`.
pub(in crate::host) fn resume_after_boot(host: std::sync::Weak<crate::host::state::HostLock>) {
    if let Some(host) = host.upgrade()
        && let Err(error) = consoles::drop_from_earlier_boots(&host)
    {
        tracing::warn!(%error, "consoles an earlier boot ran stay in their panes");
    }
    if let AfterBoot::Ran(pass) = resume_once_per_boot(&host) {
        tracing::info!(
            resumed = pass.resumed.len(),
            failed = pass.failed.len(),
            left = pass.left.len(),
            interrupted = pass.interrupted,
            "resumed what an earlier boot ran"
        );
    }
}

/// [`resume_after_boot`]'s pass, unless this boot's already ran or the
/// person did not ask for one.
pub(super) fn resume_once_per_boot(
    host: &std::sync::Weak<crate::host::state::HostLock>,
) -> AfterBoot {
    let Some(boot) = host.upgrade().map(|host| host.proof().boot_id.clone()) else {
        return AfterBoot::Ran(Pass {
            interrupted: true,
            ..Pass::default()
        });
    };
    let Some(directory) = handled_boot_directory().filter(|_| !boot.as_str().is_empty()) else {
        tracing::warn!(
            "this daemon cannot tell which boot it serves, so it resumes nothing by itself"
        );
        return AfterBoot::Off;
    };
    match handled_boot(&directory) {
        Ok(Some(handled)) if handled == boot => return AfterBoot::AlreadyRan,
        Ok(_) => {}
        // Each conversation's own proof still keeps one this boot ran.
        Err(error) => tracing::warn!(%error, "the last resumed boot is unknown"),
    }
    let record = || {
        if let Err(error) = record_handled_boot(&directory, &boot) {
            tracing::warn!(%error, "a daemon restarted within this boot may resume again");
        }
    };
    // Recorded even when off, so turning the setting on later in this boot
    // waits for the next one.
    if !resumes_after_boot() {
        record();
        return AfterBoot::Off;
    }
    let mut pass = pass(host);
    if !pass.interrupted
        && host
            .upgrade()
            .and_then(|host| mailbox::with_open_control(&host, record))
            .is_none()
    {
        pass.interrupted = true;
    }
    AfterBoot::Ran(pass)
}

fn pass(host: &std::sync::Weak<crate::host::state::HostLock>) -> Pass {
    let interrupted = || Pass {
        interrupted: true,
        ..Pass::default()
    };
    let person = Authority::default();
    let Some(shared) = host.upgrade() else {
        return interrupted();
    };
    let listing = match listed(
        &shared,
        &person,
        Scope::Sessions(Sessions::All),
        ListingPurpose::Boot,
    ) {
        Ok(listing) => listing,
        Err(error) => {
            tracing::warn!(%error, "the sessions to resume could not be listed");
            return interrupted();
        }
    };
    let Listing {
        found,
        mut sources,
        successions,
        unreadable,
        mut in_app,
    } = listing;
    // As below: one this boot ran is no earlier boot's to report, as when an
    // interrupted pass runs again.
    in_app.retain(|session| !ran_this_boot(&shared, session));
    drop(shared);
    for (session, error) in unreadable {
        tracing::info!(%session, %error, "not resumed: nothing saved to reopen");
    }
    for session in &in_app {
        tracing::info!(session = %session.id, "not resumed: the saved session requires its app pane");
    }
    let mut pass = Pass {
        left: in_app,
        ..Pass::default()
    };
    let mut pending = Vec::new();
    for stopped in found.sessions {
        let Some(host) = host.upgrade() else {
            pass.interrupted = true;
            break;
        };
        let Some(source) = sources.remove(&stopped.id) else {
            continue;
        };
        if source
            .session
            .proof
            .as_ref()
            .is_none_or(|proof| !proof.is_complete())
        {
            tracing::info!(session = %stopped.id, "not resumed: its saved record cannot prove its process ended");
            pass.left.push(source.session);
            continue;
        }
        // Run by this boot already, as by a window that opened first.
        if ran_this_boot(&host, &source.session) {
            tracing::info!(session = %stopped.id, "not resumed: this boot already ran it");
            continue;
        }
        // A window that opened meanwhile restores what it shows itself.
        if window_holds(&host, stopped.id) {
            tracing::info!(session = %stopped.id, "not resumed: a window is reopening it");
            continue;
        }
        // Under the daemon's control admission, as every other start, so an
        // update's checkpoint or a shutdown sees the provider it starts.
        let Some(outcome) = mailbox::with_control(&host, || {
            resume_for_boot(
                &host,
                &stopped,
                &source,
                successions.recorded(source.lineage),
            )
        }) else {
            pass.interrupted = true;
            break;
        };
        match outcome {
            Ok(Some((resumed, start))) => {
                pending.push(PendingBoot {
                    stopped,
                    resumed,
                    start,
                });
            }
            Ok(None) => {
                tracing::info!(session = %stopped.id, "not resumed: ownership or saved session changed");
            }
            // Not this session's failure: the next daemon of this boot
            // tries again.
            Err(_) if open_for_work(&host).is_err() => {
                pass.interrupted = true;
                break;
            }
            // A window started it first; the daemon refused a second writer.
            Err(reason) if conversation_runs(&host, &source.session) => {
                tracing::info!(session = %stopped.id, %reason, "not resumed: a window reopened it");
            }
            Err(reason) => {
                tracing::warn!(session = %stopped.id, %reason, "could not resume now that this computer started");
                announce_failure(&host, &source.session, &stopped, &reason);
                pass.failed.push((stopped, reason));
            }
        }
    }
    // A canceled update can leave this daemon serving. Keep responsibility
    // for the workers it published even if admission paused further starts.
    while !pending.is_empty() {
        let Some(host) = host.upgrade().filter(|host| {
            !crate::daemon::termination_requested()
                && crate::host::client::ensure_control_open(host).is_ok()
        }) else {
            pass.interrupted = true;
            break;
        };
        pending.retain_mut(|pending| !pending.settle(&host, &mut pass));
        drop(host);
        if !pending.is_empty() {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    if !pass.interrupted
        && let Some(host) = host.upgrade()
    {
        announce_left(&host, &pass.left);
    }
    pass
}

struct PendingBoot {
    stopped: Stopped,
    resumed: Resumed,
    start: BootStart,
}

impl PendingBoot {
    /// Returns true when this attempt no longer needs observation.
    fn settle(&mut self, host: &SharedHost, pass: &mut Pass) -> bool {
        use super::super::chat::BootProvider;
        let outcome = match &mut self.start.provider {
            BootProvider::Confirming(start) => {
                let Some(ready) = start.status(host) else {
                    return false;
                };
                let Some(outcome) = mailbox::with_open_control(host, || {
                    finish_boot_retained(
                        host,
                        &self.start.recovery,
                        self.resumed.provider,
                        start,
                        ready,
                    )
                }) else {
                    return false;
                };
                outcome
            }
            BootProvider::Published(start) => {
                let expected = start.handle.clone();
                let current = {
                    let state = host.lock().unwrap_or_else(|p| p.into_inner());
                    state
                        .chats
                        .get(&self.resumed.session)
                        .filter(|record| record.handle().same_actor(&expected))
                        .map(|record| record.handle())
                };
                let handle = current.as_ref().unwrap_or(&expected);
                let stopped = handle.worker_stopped();
                let ready = !stopped && handle.is_ready();
                // A retained proxy can report loss of its endpoint without declaring
                // the provider's cleanup complete. Local presentation errors alone
                // do not prove that initialization failed.
                let failure = (stopped || (!ready && handle.actor_identity().is_some()))
                    .then(|| handle.failure())
                    .flatten();
                if handle.is_read_only_history() {
                    Err(READ_ONLY_RESUME.into())
                } else if let Some(failure) = failure {
                    if stopped && handle.actor_identity().is_none() {
                        let Some(cleanup) = mailbox::with_open_control(host, || {
                            start.close_failed(host, self.resumed.session, EXECUTION_CLIENT)
                        }) else {
                            return false;
                        };
                        if let Err(error) = cleanup {
                            tracing::warn!(session = %self.resumed.session, reason = %error.message, "the failed boot provider still owns cleanup");
                        }
                    }
                    Err(chat::failure::summary(self.resumed.provider, &failure).into_owned())
                } else if current.is_none() {
                    // A close or replacement ended our observation. A new worker at
                    // the same address is not evidence that our attempt succeeded.
                    return true;
                } else if handle.is_completed() {
                    Err("The reopened conversation stopped as soon as it started".into())
                } else if !ready {
                    return false;
                } else if let Some(source) = &self.start.paired_source {
                    start.release();
                    let Some(outcome) = mailbox::with_control(host, || {
                        finish_boot_codex_pair(
                            host,
                            source,
                            &self.start.recovery,
                            &mut self.resumed,
                            handle,
                        )
                    }) else {
                        return false;
                    };
                    outcome
                } else {
                    Ok(())
                }
            }
        };
        match outcome {
            Ok(()) => {
                if let Err(reason) = registry(host).and_then(|store| {
                    describe_agent_binding(&store, &mut self.resumed, self.stopped.agent)
                }) {
                    tracing::warn!(session = %self.resumed.session, %reason, "could not read the reopened conversation's agent binding");
                }
                self.resumed.starting = false;
                if let Some(note) = &self.resumed.note {
                    tracing::warn!(session = %self.stopped.id, %note, "resume after boot needs attention");
                }
                tracing::info!(session = %self.stopped.id, running = %self.resumed.session, "resumed now that this computer started");
                pass.resumed.push(self.resumed.clone());
            }
            Err(reason) => {
                tracing::warn!(session = %self.stopped.id, %reason, "could not resume now that this computer started");
                announce_failure(host, &self.start.recovery, &self.stopped, &reason);
                pass.failed.push((self.stopped.clone(), reason));
            }
        }
        true
    }
}

fn finish_boot_retained(
    host: &SharedHost,
    source: &Session,
    provider: crate::agent::Provider,
    start: &mut super::super::chat::RetainedStart,
    ready: Result<(), String>,
) -> Result<(), String> {
    let session = start
        .finish_boot(host, ready)
        .map_err(|error| chat::failure::summary(provider, &error.message).into_owned())?;
    let registry = registry(host)?;
    save_pane(host, &registry, source, &session);
    Ok(())
}

fn finish_boot_codex_pair(
    host: &SharedHost,
    source: &Session,
    expected_pane: &Session,
    resumed: &mut Resumed,
    expected: &chat::runtime::Handle,
) -> Result<(), String> {
    let registry = registry(host)?;
    let started = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        state
            .chats
            .get(&resumed.session)
            .filter(|record| record.handle().same_actor(expected) && record.provider_running())
            .map(|record| record.current_session())
    }
    .filter(|started| is_exact_paired_successor(source, started))
    .ok_or("The resumed provider changed before its terminal could be reopened")?;
    let finished = attach_codex_pair(
        host,
        &registry,
        expected_pane,
        started,
        Some(expected),
        false,
    );
    resumed.note = finished.note;
    Ok(())
}

/// Whether `session`'s complete saved record says this boot ran it. One
/// whose record is incomplete may be an earlier boot's.
fn ran_this_boot(host: &SharedHost, session: &Session) -> bool {
    session
        .proof
        .as_ref()
        .is_some_and(|proof| proof.is_complete())
        && !super::super::chat::from_earlier_boot(host, session)
}

/// Whether a window holds the provider attachment, or a start is pending.
fn window_holds(host: &SharedHost, id: TerminalId) -> bool {
    let state = host.lock().unwrap_or_else(|p| p.into_inner());
    state.chat_spawning.contains_key(&id)
        || state.chats.get(&id).is_some_and(|record| {
            !record.handle().is_read_only_history()
                && record
                    .stream()
                    .subscribers
                    .keys()
                    .any(|client| *client != EXECUTION_CLIENT)
        })
}

/// Whether some process of this daemon runs, or is starting, `source`'s
/// conversation.
fn conversation_runs(host: &SharedHost, source: &Session) -> bool {
    let Some(conversation) = source.launch.session_id.as_deref() else {
        return false;
    };
    let provider = source.launch.provider;
    let state = host.lock().unwrap_or_else(|p| p.into_inner());
    state.chats.values().any(|record| {
        record.session().launch.provider == provider
            && record.handle().session_id().as_deref() == Some(conversation)
            && (record.handle().owns_work() || record.provider_running())
    }) || state.chat_spawning.owners().any(|pending| {
        pending.launch.provider == provider
            && pending.launch.session_id.as_deref() == Some(conversation)
    })
}

/// A notice that `session` did not resume when this computer started, once
/// for boot `boot`. Desktop alerts follow the person's failure notification
/// setting; the title and text show where they allow previews.
fn notice(
    boot: &BootId,
    session: &Session,
    key: &str,
    conversation: &str,
    preview: &str,
) -> crate::notifications::Event {
    use crate::notifications::{self as notice, presentation};
    let mut event = notice::Event::session(
        session.id,
        session.launch.provider,
        session.launch.recipe.working_directory.clone(),
        notice::Evidence {
            key: format!("resume-after-boot:{boot}{key}"),
            kind: notice::Kind::NotResumed,
        },
    );
    event.content = Some(notice::Content {
        conversation: presentation::title(conversation),
        preview: presentation::plain_preview(preview),
        request: None,
    });
    event
}

fn announce(host: &SharedHost, event: impl FnOnce(&BootId) -> Option<crate::notifications::Event>) {
    if let Some(notifications) = host.services().notifications()
        && let Some(event) = event(&host.proof().boot_id)
    {
        notifications.record(event);
    }
}

/// Says that `stopped` did not come back, why, and how to resume it. A long
/// reason is cut, never the command after it.
fn failure_notice(
    boot: &BootId,
    source: &Session,
    stopped: &Stopped,
    reason: &str,
) -> crate::notifications::Event {
    let short = crate::agent_execution::mailbox::short(source.id);
    let title = stopped
        .title
        .clone()
        .unwrap_or_else(|| crate::workspace_model::NEW_CHAT.to_owned());
    let reason = reason.trim();
    let reason = if reason.is_empty() || reason.ends_with(['.', '!', '?', '…']) {
        reason.to_owned()
    } else {
        format!("{reason}.")
    };
    notice(
        boot,
        source,
        "",
        &format!("{title} ({short})"),
        &crate::notifications::presentation::plain_preview_ending_with(
            &reason,
            &format!("Then run `cagents resume {short}`."),
        ),
    )
}

fn announce_failure(host: &SharedHost, source: &Session, stopped: &Stopped, reason: &str) {
    announce(host, |boot| {
        Some(failure_notice(boot, source, stopped, reason))
    });
}

/// One notice for every stopped session the resume left without trying,
/// about the first of them, or none when it tried them all.
fn left_notice(boot: &BootId, left: &[Session]) -> Option<crate::notifications::Event> {
    let first = left.first()?;
    let preview = match left.len() {
        1 => "1 stopped session was not resumed. Resume it from the app; `cagents resume` shows what is still stopped.".to_owned(),
        count => format!(
            "{count} stopped sessions were not resumed. Resume them from the app; `cagents resume` shows what is still stopped."
        ),
    };
    Some(notice(boot, first, ":left", "Stopped sessions", &preview))
}

fn announce_left(host: &SharedHost, left: &[Session]) {
    announce(host, |boot| left_notice(boot, left));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{BootId, HostIncarnation, HostSessionId, HostSessionProof};

    fn conversation(conversation: Option<&str>) -> Session {
        Session {
            id: TerminalId::new(),
            launch: chat::Launch {
                provider: crate::agent::Provider::Antigravity,
                recipe: crate::model::LaunchRecipe {
                    program: "agy".into(),
                    arguments: Vec::new(),
                    working_directory: "/project".into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                session_id: conversation.map(str::to_owned),
                draft_model: None,
            },
            proof: Some(HostSessionProof {
                host_session_id: HostSessionId::new("earlier"),
                boot_id: BootId::new("earlier"),
                host_incarnation: HostIncarnation::new("earlier"),
            }),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        }
    }

    #[test]
    fn ambiguous_floor_projection_requires_the_mounted_reader() {
        use crate::host::state::{HostLock, HostState};
        use std::sync::Arc;

        let mut original = conversation(Some("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"));
        original.launch.provider = crate::agent::Provider::Codex;
        original.launch.recipe.program = "codex".into();
        let epoch = |name: &str| HostSessionProof {
            host_incarnation: HostIncarnation::new(name),
            ..original.proof.clone().unwrap()
        };
        let other = Session {
            proof: Some(epoch("other")),
            ..original.clone()
        };
        let proof = epoch("reader");
        let reader = Session {
            proof: Some(proof.clone()),
            ..original.clone()
        };
        let record = |session: Session| {
            floor::Record::new(session.proof.clone().unwrap(), vec![session], vec![])
        };
        let host = Arc::new(HostLock::new(HostState::new(proof)));
        let mut floor = floor::Ledger {
            records: vec![record(other), record(original.clone())],
        };
        assert!(floor_resume_source(&host, Some(&floor), &reader).is_err());
        assert_eq!(
            floor_resume_source(&host, Some(&floor), &original).unwrap(),
            Some(&original)
        );
        floor.records.remove(0);
        assert_eq!(
            floor_resume_source(&host, Some(&floor), &reader).unwrap(),
            Some(&original)
        );
    }

    #[test]
    fn a_newer_lineage_member_invalidates_the_boot_selection() {
        const NAME: &str = "host::agent_execution::resume::tests::a_newer_lineage_member_invalidates_the_boot_selection";
        if super::super::tests::isolated(NAME).is_some() {
            return;
        }
        use crate::{
            model::{CardId, CardKind, ChannelId},
            workspace_model::{
                ModelEdit,
                views::{Change, Pane},
            },
        };

        let (host, _, path) = super::super::tests::fixture();
        let project = path.parent().unwrap().join("project");
        let mut session = conversation(Some("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"));
        session.launch.provider = crate::agent::Provider::Claude;
        session.launch.recipe.program = "claude".into();
        session.launch.recipe.working_directory = project.join("removed");
        let store = registry(&host).unwrap();
        store
            .lock()
            .unwrap()
            .apply(&ModelEdit::SeedView {
                scope: Placement::Worktree {
                    repository: project.clone(),
                    path: project.clone(),
                },
                closed: Vec::new(),
                panes: vec![Pane {
                    id: CardId::new(),
                    title: "Saved conversation".into(),
                    user_title: None,
                    agent_title: None,
                    pending_terminal_start: false,
                    width_fraction: 1.0,
                    kind: CardKind::Chat(session.clone()),
                    scope: Some(project.clone()),
                }],
            })
            .unwrap();
        let listing = listed(
            &host,
            &Authority::default(),
            Scope::Sessions(Sessions::All),
            ListingPurpose::Boot,
        )
        .unwrap();
        let stopped = &listing.found.sessions[0];
        assert_eq!(stopped.id, session.id);
        let source = &listing.sources[&stopped.id];
        let succession = listing.successions.recorded(source.lineage);

        // Another control request prepared a successor after discovery.
        let next = TerminalId::new();
        drop(
            store
                .lock()
                .unwrap()
                .succeed(next, session.id, None, |_| false)
                .unwrap(),
        );
        assert!(
            resume_for_boot(&host, stopped, source, succession)
                .unwrap()
                .is_none()
        );
        // A draft is outside the saved inventory, even for a successor that
        // already has a lineage record.
        let listing = listed(
            &host,
            &Authority::default(),
            Scope::Sessions(Sessions::All),
            ListingPurpose::Boot,
        )
        .unwrap();
        let stopped = &listing.found.sessions[0];
        assert_eq!(stopped.id, session.id);
        let source = &listing.sources[&stopped.id];
        let succession = listing.successions.recorded(source.lineage);
        let channel = ChannelId::new();
        let scope = Placement::Channel(channel);
        let draft = Pane {
            id: CardId::new(),
            title: "Newer conversation".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 1.0,
            kind: CardKind::Chat(Session {
                id: next,
                proof: None,
                launch: chat::Launch {
                    session_id: None,
                    ..session.launch.clone()
                },
                ..session.clone()
            }),
            scope: Some(project.clone()),
        };
        {
            let mut store = store.lock().unwrap();
            store
                .apply(&ModelEdit::CreateChannel {
                    id: channel,
                    repository: project.clone(),
                    title: "Recovery".into(),
                    title_source: Default::default(),
                    checkout: None,
                })
                .unwrap();
            store
                .apply(&ModelEdit::SeedView {
                    scope: scope.clone(),
                    closed: Vec::new(),
                    panes: vec![draft.clone()],
                })
                .unwrap();
        }
        let Err(reason) = resume_for_boot(&host, stopped, source, succession) else {
            panic!("an unstarted draft must leave the selected session eligible");
        };
        assert!(reason.contains("working directory"), "{reason}");

        // Publishing its saved conversation invalidates the same selection,
        // even though the lineage record did not change.
        {
            let mut store = store.lock().unwrap();
            let expected_revision = store.view_revision(&scope).unwrap();
            store
                .apply(&ModelEdit::ChangeView {
                    scope,
                    expected_revision,
                    operation: uuid::Uuid::new_v4(),
                    change: Change::Update {
                        before: draft.clone(),
                        pane: Pane {
                            kind: CardKind::Chat(Session {
                                id: next,
                                ..session
                            }),
                            ..draft
                        },
                    },
                })
                .unwrap();
        }
        assert!(
            resume_for_boot(&host, stopped, source, succession)
                .unwrap()
                .is_none()
        );
        assert!(host.lock().unwrap().chats.is_empty());
    }

    #[test]
    fn only_a_conversation_a_start_can_name_is_resumable() {
        let session = conversation;
        assert!(has_saved_conversation(&session(Some("conversation"))));
        // Nothing names the conversation to reopen.
        assert!(!has_saved_conversation(&session(None)));
        // A retained owner knows it.
        let mut retained = session(None);
        retained.native_continuity = chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
        assert!(has_saved_conversation(&retained));
    }

    fn saved(title: Option<&str>) -> (Session, Stopped) {
        let id = TerminalId::new();
        let session = Session {
            id,
            launch: chat::Launch {
                provider: crate::agent::Provider::Claude,
                recipe: crate::model::LaunchRecipe {
                    program: "claude".into(),
                    arguments: Vec::new(),
                    working_directory: "/project".into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                session_id: Some("conversation".into()),
                draft_model: None,
            },
            proof: None,
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        };
        let stopped = Stopped {
            id,
            provider: crate::agent::Provider::Claude,
            title: title.map(str::to_owned),
            agent: None,
            failure: None,
        };
        (session, stopped)
    }

    /// A session that did not resume is announced once for the boot, by its
    /// title and short ID, with the command that resumes it, and only as the
    /// person's failure notifications and previews allow.
    #[test]
    fn a_session_that_did_not_resume_is_announced_with_how_to_resume_it() {
        use crate::notifications::{Kind, Preferences, presentation};
        let boot = BootId::new("boot");
        let (source, stopped) = saved(Some("Fix the parser"));
        let short = crate::agent_execution::mailbox::short(stopped.id);
        let event = failure_notice(&boot, &source, &stopped, "Claude sign-in needs attention");
        event.validate().unwrap();
        assert_eq!(event.evidence.kind, Kind::NotResumed);
        assert_eq!(event.evidence.key, "resume-after-boot:boot");
        assert_eq!(event.source_session(), Some(stopped.id));
        let content = event.content.as_ref().unwrap();
        assert_eq!(content.conversation, format!("Fix the parser ({short})"));
        assert_eq!(
            content.preview,
            format!("Claude sign-in needs attention. Then run `cagents resume {short}`.")
        );
        let shown = presentation::message(&event, true);
        assert_eq!(shown.title, format!("Fix the parser ({short})"));
        assert!(
            shown.body.starts_with(&format!(
                "Did not resume when this computer started: Claude sign-in needs attention. Then run `cagents resume {short}`."
            )),
            "{}",
            shown.body
        );
        // A long reason is cut, never the command that resumes it.
        let long = "The provider said no. ".repeat(40);
        let event = failure_notice(&boot, &source, &stopped, &long);
        let preview = &event.content.as_ref().unwrap().preview;
        assert!(
            preview.ends_with(&format!("… Then run `cagents resume {short}`.")),
            "{preview}"
        );
        assert!(
            presentation::message(&event, true)
                .body
                .contains(&format!("… Then run `cagents resume {short}`.")),
        );
        // Without previews, only what happened.
        let private = presentation::message(&event, false);
        assert!(!private.title.contains("Fix the parser"));
        assert!(
            private
                .body
                .starts_with("Did not resume when this computer started"),
            "{}",
            private.body
        );
        let mut preferences = Preferences::default();
        assert!(preferences.allows(Kind::NotResumed, false));
        preferences.failure = false;
        assert!(!preferences.allows(Kind::NotResumed, false));

        // A reason with nothing to add, or already cut, gains no period.
        for (reason, preview) in [("", ""), ("Cut short…", "Cut short… ")] {
            let event = failure_notice(&boot, &source, &stopped, reason);
            assert_eq!(
                event.content.unwrap().preview,
                format!("{preview}Then run `cagents resume {short}`.")
            );
        }

        // One nothing named yet is a new chat.
        let (source, stopped) = saved(None);
        let event = failure_notice(&boot, &source, &stopped, "gone");
        assert!(
            event
                .content
                .unwrap()
                .conversation
                .starts_with(crate::workspace_model::NEW_CHAT)
        );
    }

    /// The sessions the resume did not try share one notice.
    #[test]
    fn the_sessions_left_untried_share_one_notice() {
        let boot = BootId::new("boot");
        assert!(left_notice(&boot, &[]).is_none());
        let (one, _) = saved(None);
        let (two, _) = saved(None);
        let event = left_notice(&boot, std::slice::from_ref(&one)).unwrap();
        event.validate().unwrap();
        assert_eq!(
            event.content.unwrap().preview,
            "1 stopped session was not resumed. Resume it from the app; `cagents resume` shows what is still stopped."
        );
        let event = left_notice(&boot, &[one.clone(), two]).unwrap();
        assert_eq!(event.evidence.key, "resume-after-boot:boot:left");
        assert_eq!(event.source_session(), Some(one.id));
        assert_eq!(
            event.content.unwrap().preview,
            "2 stopped sessions were not resumed. Resume them from the app; `cagents resume` shows what is still stopped."
        );
    }

    /// The resumed boot is replaced whole, privately, and nothing else is
    /// left beside it.
    #[test]
    fn the_resumed_boot_is_recorded_privately_and_replaced_whole() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("data");
        assert_eq!(handled_boot(&path), Ok(None));
        record_handled_boot(&path, &BootId::new("first")).unwrap();
        assert_eq!(handled_boot(&path), Ok(Some(BootId::new("first"))));
        record_handled_boot(&path, &BootId::new("second")).unwrap();
        assert_eq!(handled_boot(&path), Ok(Some(BootId::new("second"))));
        let file = path.join(HANDLED_BOOT);
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::read_dir(&path).unwrap().count(),
            1,
            "no temporary file is left"
        );
    }

    #[test]
    fn a_listing_offers_each_lineage_once_and_counts_what_only_the_app_reopens() {
        let stopped = |id: TerminalId| Stopped {
            id,
            provider: crate::agent::Provider::Codex,
            title: None,
            agent: None,
            failure: Some("Codex sign-in needs attention".into()),
        };
        let [
            newest,
            older,
            other,
            paired,
            foreign,
            ahead,
            stale,
            not_theirs,
            theirs,
            unreadable,
            behind,
        ] = std::array::from_fn(|_| TerminalId::new());
        #[derive(Clone, Copy)]
        enum Is {
            Resumable,
            InAppOnly,
            NotTheirs,
            Ends,
        }
        // (session, lineage, what it is), each lineage's latest first.
        let members = [
            (newest, 1, Is::Resumable),
            (other, 2, Is::Resumable),
            (older, 1, Is::Resumable),
            (paired, 3, Is::InAppOnly),
            (foreign, 4, Is::NotTheirs),
            // Only the app reopens the conversation this lineage last
            // continued, so it offers none of its older ones.
            (ahead, 5, Is::InAppOnly),
            (not_theirs, 6, Is::NotTheirs),
            (stale, 5, Is::Resumable),
            // One the caller may not resume leaves the lineage's next.
            (theirs, 6, Is::Resumable),
            // One that runs after all, or whose descriptor cannot be read,
            // leaves nothing of its lineage to offer.
            (unreadable, 7, Is::Ends),
            (behind, 7, Is::Resumable),
        ];
        let found = one_per_lineage(
            members,
            |(_, lineage, _)| *lineage,
            |(id, _, is)| match is {
                Is::Resumable => Candidate::Resumable(stopped(*id)),
                Is::InAppOnly => Candidate::InAppOnly,
                Is::NotTheirs => Candidate::NotTheirs,
                Is::Ends => Candidate::Ends,
            },
        );
        assert_eq!(
            found.sessions.iter().map(|s| s.id).collect::<Vec<_>>(),
            [newest, other, theirs],
            "each lineage's latest conversation, once"
        );
        assert_eq!(found.in_app_only, 2);
        assert_eq!(
            found.sessions[0].failure.as_deref(),
            Some("Codex sign-in needs attention")
        );
    }

    #[test]
    fn a_descriptor_that_cannot_be_read_or_still_runs_offers_nothing() {
        let id = TerminalId::new();
        let stopped = || Stopped {
            id,
            provider: crate::agent::Provider::Claude,
            title: None,
            agent: None,
            failure: None,
        };
        assert!(matches!(
            candidate(
                id,
                Err("no saved conversation".into()),
                has_saved_conversation,
                stopped
            ),
            Candidate::Ends
        ));
        assert!(matches!(
            candidate(id, Ok(None), has_saved_conversation, stopped),
            Candidate::Ends
        ));
    }

    #[test]
    fn a_preparation_that_returns_the_conversation_itself_starts_it() {
        let mut asked = conversation(Some("conversation"));
        asked.native_continuity = chat::NativeContinuity::ReconnectOnly;
        // A live owner keeps it: the start restores and reattaches it.
        assert_eq!(start_prepared(&asked, asked.clone()), Ok(asked.clone()));
        // A successor under a new allocation.
        let mut successor = asked.clone();
        successor.id = TerminalId::new();
        successor.proof = None;
        assert_eq!(
            start_prepared(&asked, successor.clone()),
            Ok(successor.clone())
        );
        // Anything else is not this conversation.
        let mut other = successor;
        other.launch.session_id = Some("another conversation".into());
        assert!(start_prepared(&asked, other).is_err());
    }

    #[test]
    fn resolve_accepts_unique_agent_name_handles_and_reports_ambiguity() {
        use crate::{
            agent::{ActivityState, Provider},
            agent_execution::{
                Spec, Target,
                directory::{Delegation, Entry, Owner, Relation},
            },
        };

        let make_member = |id: TerminalId,
                           lineage: Lineage,
                           title: Option<&str>,
                           agent: Option<AgentId>,
                           exited: bool| Member {
            session: Entry {
                id,
                surface: Surface::Chat,
                provider: Some(Provider::Claude),
                title: title.map(str::to_owned),
                channel: None,
                view_scope: None,
                channel_repository: None,
                lineage_channel: None,
                state: ActivityState::Idle,
                directory: None,
                worktree: None,
                project: None,
                project_name: None,
                delegation: agent.map(|agent| Delegation {
                    agent,
                    owner: Owner::User,
                    run: None,
                    run_state: None,
                }),
                relation: Relation::Peer,
                lineage,
            },
            exited,
            failure: None,
            active_at: None,
            limit: None,
            account: None,
            cache: None,
            context: None,
            request: None,
            background: None,
            standing: None,
        };
        let make_agent =
            |id: AgentId, name: Option<&str>, origin: Origin, session_id: TerminalId| {
                let placement = Placement::Channel(ChannelId::new());
                let mut chat = conversation(Some("conv"));
                chat.id = session_id;
                chat.launch.provider = Provider::Claude;
                Agent {
                    name: name.map(str::to_owned),
                    id,
                    origin,
                    spec: Spec {
                        provider: Provider::Claude,
                        account: None,
                        target: Target {
                            repository: "/repo".into(),
                            directory: "/repo".into(),
                            placement: Some(placement.clone()),
                        },
                        surface: crate::agent_execution::Surface::Chat,
                        model: None,
                        permission_mode: None,
                        reasoning_effort: None,
                    },
                    placement,
                    session: Some(HostedSession::Chat(chat)),
                    console: None,
                    created_ms: 0,
                    closed: false,
                }
            };

        let first_session: TerminalId = "11111111-0000-4000-8000-000000000001".parse().unwrap();
        let second_session: TerminalId = "22222222-0000-4000-8000-000000000002".parse().unwrap();
        let third_session: TerminalId = "33333333-0000-4000-8000-000000000003".parse().unwrap();
        let first_agent: AgentId = "aaaa1111-0000-4000-8000-000000000001".parse().unwrap();
        let second_agent: AgentId = "bbbb2222-0000-4000-8000-000000000002".parse().unwrap();

        let members = [
            make_member(
                first_session,
                Lineage(first_session),
                Some("reviewer2"),
                Some(first_agent),
                true,
            ),
            make_member(
                third_session,
                Lineage(third_session),
                Some("just-a-title"),
                None,
                true,
            ),
        ];

        // Listed stopped chat resolves by its agent's `--name` handle
        // (case-insensitive and trimmed), while a pane title alone does not.
        let reviewer = make_agent(first_agent, Some("reviewer2"), Origin::User, first_session);
        let unshown = make_agent(second_agent, Some("qa"), Origin::User, second_session);
        let agents = [reviewer.clone(), unshown];
        let resolved = resolve(
            members.iter(),
            &agents,
            &Origin::User,
            " Reviewer2 ",
            |lineage| Ok(vec![lineage.0]),
            |_| true,
            |member| !member.exited,
            |_| false,
        )
        .unwrap();
        assert!(
            matches!(resolved, Resolved::Stopped(id, Some(title)) if id == first_session && title == "reviewer2")
        );

        // Unshown stopped chat resolves by a short (< 4 char) agent name too.
        let resolved_unshown = resolve(
            members.iter(),
            &agents,
            &Origin::User,
            "qa",
            |lineage| Ok(vec![lineage.0]),
            |_| true,
            |member| !member.exited,
            |_| false,
        )
        .unwrap();
        assert!(
            matches!(resolved_unshown, Resolved::Stopped(id, Some(title)) if id == second_session && title == "qa")
        );

        // A pane title with no matching agent `--name` is still refused.
        let refused = resolve(
            members.iter(),
            &agents,
            &Origin::User,
            "just-a-title",
            |lineage| Ok(vec![lineage.0]),
            |_| true,
            |member| !member.exited,
            |_| false,
        );
        let Err(refused) = refused else {
            panic!("pane title alone must not match");
        };
        assert!(refused.starts_with(NO_CONVERSATION), "{refused}");

        // Closed agents with the same name are ignored.
        let mut closed_dup = make_agent(
            AgentId::new(),
            Some("reviewer2"),
            Origin::Child {
                parent: Lineage(third_session),
            },
            TerminalId::new(),
        );
        closed_dup.closed = true;
        let with_closed = [reviewer, closed_dup];
        assert!(matches!(
            resolve(
                members.iter(),
                &with_closed,
                &Origin::User,
                "reviewer2",
                |lineage| Ok(vec![lineage.0]),
                |_| true,
                |member| !member.exited,
                |_| false,
            )
            .unwrap(),
            Resolved::Stopped(id, _) if id == first_session
        ));

        // Two open agents sharing the same name: ambiguous for a caller that
        // owns neither (listing both agent IDs), disambiguated for an owner.
        let parent_a = Origin::Child {
            parent: Lineage(first_session),
        };
        let parent_b = Origin::Child {
            parent: Lineage(second_session),
        };
        let dup_agents = [
            make_agent(
                first_agent,
                Some("reviewer2"),
                parent_a.clone(),
                first_session,
            ),
            make_agent(second_agent, Some("reviewer2"), parent_b, second_session),
        ];
        let Err(ambiguous) = resolve(
            members.iter(),
            &dup_agents,
            &Origin::User,
            "reviewer2",
            |lineage| Ok(vec![lineage.0]),
            |_| true,
            |member| !member.exited,
            |_| false,
        ) else {
            panic!("duplicate agent name must be ambiguous");
        };
        assert!(ambiguous.contains("ambiguous"), "{ambiguous}");
        assert!(ambiguous.contains(&first_agent.to_string()), "{ambiguous}");
        assert!(ambiguous.contains(&second_agent.to_string()), "{ambiguous}");
        assert!(matches!(
            resolve(
                members.iter(),
                &dup_agents,
                &parent_a,
                "reviewer2",
                |lineage| Ok(vec![lineage.0]),
                |id| id == first_session,
                |member| !member.exited,
                |_| false,
            )
            .unwrap(),
            Resolved::Stopped(id, _) if id == first_session
        ));

        // Two open agents sharing the same name and owner are also ambiguous:
        // resume must not pick one arbitrarily.
        let owned_dup_agents = [
            make_agent(
                first_agent,
                Some("reviewer2"),
                parent_a.clone(),
                first_session,
            ),
            make_agent(
                second_agent,
                Some("reviewer2"),
                parent_a.clone(),
                second_session,
            ),
        ];
        let Err(owned_ambiguous) = resolve(
            members.iter(),
            &owned_dup_agents,
            &parent_a,
            "reviewer2",
            |lineage| Ok(vec![lineage.0]),
            |_| true,
            |member| !member.exited,
            |_| false,
        ) else {
            panic!("duplicate owned agent name must be ambiguous");
        };
        assert!(owned_ambiguous.contains("ambiguous"), "{owned_ambiguous}");
        assert!(
            owned_ambiguous.contains(&first_agent.to_string()),
            "{owned_ambiguous}"
        );
        assert!(
            owned_ambiguous.contains(&second_agent.to_string()),
            "{owned_ambiguous}"
        );

        // A running agent resolved by `--name` returns `Resolved::Running`.
        let running_members = [make_member(
            first_session,
            Lineage(first_session),
            Some("reviewer2"),
            Some(first_agent),
            false,
        )];
        assert!(matches!(
            resolve(
                running_members.iter(),
                &agents,
                &Origin::User,
                "reviewer2",
                |lineage| Ok(vec![lineage.0]),
                |_| true,
                |member| !member.exited,
                |_| false,
            )
            .unwrap(),
            Resolved::Running(member) if member.session.id == first_session
        ));

        // An agent name matching another session's ID prefix is refused.
        let colliding = [make_agent(
            first_agent,
            Some("33333333"),
            Origin::User,
            first_session,
        )];
        let Err(conflict) = resolve(
            members.iter(),
            &colliding,
            &Origin::User,
            "33333333",
            |lineage| Ok(vec![lineage.0]),
            |_| true,
            |member| !member.exited,
            |_| false,
        ) else {
            panic!("name colliding with another session's ID prefix must fail");
        };
        assert!(
            conflict.contains("by name") && conflict.contains("by ID"),
            "{conflict}"
        );
        assert!(conflict.contains(&first_agent.to_string()), "{conflict}");
        assert!(conflict.contains(&third_session.to_string()), "{conflict}");

        // Within the same lineage, a stopped sibling session whose ID starts
        // with the agent's hex-looking `--name` must not override the agent's
        // own session.
        let sibling_session: TerminalId = "cafe0000-0000-4000-8000-000000000004".parse().unwrap();
        let same_lineage_members = [
            make_member(
                first_session,
                Lineage(first_session),
                Some("cafe"),
                Some(first_agent),
                true,
            ),
            make_member(
                sibling_session,
                Lineage(first_session),
                Some("older-sibling"),
                None,
                true,
            ),
        ];
        let cafe_agents = [make_agent(
            first_agent,
            Some("cafe"),
            Origin::User,
            first_session,
        )];
        assert!(matches!(
            resolve(
                same_lineage_members.iter(),
                &cafe_agents,
                &Origin::User,
                "cafe",
                |_| Ok(vec![sibling_session, first_session]),
                |_| true,
                |member| !member.exited,
                |_| false,
            )
            .unwrap(),
            Resolved::Stopped(id, _) if id == first_session
        ));
    }

    #[test]
    fn exact_id_resume_reopens_parked_half_and_only_reports_already_running_when_provider_runs() {
        use crate::{
            agent::{ActivityState, Provider},
            agent_execution::directory::{Entry, Relation},
        };

        let host = crate::host::service::test_host();
        let older: TerminalId = "00000001-0000-4000-8000-000000000001".parse().unwrap();
        let paned: TerminalId = "ffffffff-0000-4000-8000-000000000002".parse().unwrap();
        let lineage = Lineage(older);

        let insert_chat = |id: TerminalId, handle: chat::runtime::Handle| {
            let mut session = conversation(Some("thread-1"));
            session.id = id;
            let stream = crate::host::chat::presentation::ChatStream::shared(
                handle,
                uuid::Uuid::new_v4(),
                &session,
                Default::default(),
                Default::default(),
            );
            host.lock().unwrap().chats.insert(
                id,
                crate::host::chat::Record {
                    console_recipe: None,
                    paired_terminal: None,
                    source_process: None,
                    completion_observed: true,
                    stream,
                },
            );
        };
        let parked_handle = || {
            let snapshot = chat::Snapshot {
                exited: true,
                provider_parked: true,
                session_id: Some("thread-1".into()),
                ..chat::Snapshot::default()
            };
            chat::runtime::Handle::fixture_ended_showing(snapshot, None)
        };
        insert_chat(older, parked_handle());
        insert_chat(paned, parked_handle());

        let make_member = |id: TerminalId, title: &str| Member {
            session: Entry {
                id,
                surface: Surface::Chat,
                provider: Some(Provider::Claude),
                title: Some(title.into()),
                channel: None,
                view_scope: None,
                channel_repository: None,
                lineage_channel: None,
                state: ActivityState::Idle,
                directory: None,
                worktree: None,
                project: None,
                project_name: None,
                delegation: None,
                relation: Relation::Peer,
                lineage,
            },
            // Directory marks parked chats `exited = false`, just like live
            // sessions, so they stay visible and messageable.
            exited: false,
            failure: None,
            active_at: None,
            limit: None,
            account: None,
            cache: None,
            context: None,
            request: None,
            background: None,
            standing: None,
        };
        // Older pane-less half comes first in the listing.
        let members = [
            make_member(older, "Older half"),
            make_member(paned, "Open half"),
        ];

        assert!(!member_runs(&host, &members[0]));
        assert!(!member_runs(&host, &members[1]));

        // Exact ID of the paned half must resolve to that stopped/parked half,
        // NOT "Already running: <older>".
        let resolved_exact = resolve(
            members.iter(),
            &[],
            &Origin::User,
            &paned.to_string(),
            |_| Ok(vec![paned, older]),
            |_| true,
            |member| member_runs(&host, member),
            |id| id == paned,
        )
        .unwrap();
        assert!(
            matches!(resolved_exact, Resolved::Stopped(id, Some(title)) if id == paned && title == "Open half")
        );

        // Resolving by the lineage ID also prefers the half with a pane, even
        // if succession order did not put it first.
        let resolved_lineage = resolve(
            members.iter(),
            &[],
            &Origin::User,
            &older.to_string(),
            |_| Ok(vec![older, paned]),
            |_| true,
            |member| member_runs(&host, member),
            |id| id == paned,
        )
        .unwrap();
        assert!(matches!(resolved_lineage, Resolved::Stopped(id, _) if id == paned));
        assert!(resolved_lineage.require_exact(older).is_err());
        resolved_lineage.require_exact(paned).unwrap();

        // Once a provider actually runs on one half, `resolve` reports
        // `Resolved::Running` for that running half.
        insert_chat(paned, chat::runtime::Handle::fixture_waiting_remote());
        assert!(member_runs(&host, &members[1]));
        let resolved_running = resolve(
            members.iter(),
            &[],
            &Origin::User,
            &paned.to_string(),
            |_| Ok(vec![paned, older]),
            |_| true,
            |member| member_runs(&host, member),
            |id| id == paned,
        )
        .unwrap();
        assert!(
            matches!(resolved_running, Resolved::Running(member) if member.session.id == paned)
        );
        assert!(resolved_running.require_exact(older).is_err());
        resolved_running.require_exact(paned).unwrap();
    }
}
