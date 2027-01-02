//! One execution path for interactive CLI callers and scheduled firings.
//! SQLite never runs under HostState; provider callbacks carry the accepted
//! RunId rather than consulting whichever turn happens to be current.
use super::{
    control_gate::OwnedShared,
    model::{
        ClaimCas, Did, Forgone, Led, PreLaunchClaim, PromptAtRisk, Registry, Sandbox, Selection,
    },
    parting,
    state::{ClientId, HostState, SharedHost},
    torture_fault,
    unfinished::Who,
};
use crate::{
    agent_execution::{
        AcceptanceError, Accepted, Agent, Authority, Destination, HostedSession, Interrupted,
        Lineage, Origin, Run, Spec, Start, State, Submit, Surface, Update, WAITS_FOR_NEWER,
    },
    automations::CHAT_AT_WORK,
    chat::{self, Command, PromptMode, runtime::Rejection},
    model::{AgentId, RunId, TerminalId},
    terminal_ipc::{ClientRequest, ServerResponse},
};
use std::{
    borrow::Cow,
    sync::{Arc, Mutex, MutexGuard, TryLockError},
    time::{Duration, Instant},
};

pub(super) mod account_info;
pub(super) mod account_selection;
pub(super) mod account_workload;
pub(super) mod candidates;
pub(super) mod usage;
pub(super) use account_selection::selected_account;
mod answers;
use answers::{Allowed, Answers};
mod commands;
pub(in crate::host) mod console_operator;
use console_operator::Operator;
mod consoles;
pub(super) mod continuation;
pub(super) use commands::{command_recipient_mode, submit_command};
mod directory;
#[cfg(test)]
pub(super) use directory::fixture_chat;
pub(super) use directory::{
    Live, everything_live, lineage_home, live_session, live_sessions, named, standings_of, tally,
};
pub(super) mod holds;
mod kept_chat;
pub(super) mod mailbox;
mod named_agent;
pub(super) mod observations;
pub(super) mod owed_modes;
mod ownership;
pub(super) mod presenter;
pub(super) use kept_chat::{is_at_work, note_answer};
#[cfg(target_os = "linux")]
pub(super) use kept_chat::{note_use, runs_with_now};
pub(super) use observations::{flush_observations, note_provider_ended, observed};
pub(super) mod prompt_cache;
mod resume;
pub(super) mod sandbox;
mod saved_conversation;
pub(in crate::host) mod settings;
mod starting;
pub(super) use resume::{
    reopen_ended, reopen_for_window, resume_after_boot, send_refused_prompt_once_signed_in,
    stage_stopped_login_prompt,
};
pub(super) use starting::Unnamed;
pub(super) mod terminals;
mod transcript;
mod waiting_account;
pub(super) use transcript::{Conversation, Rollouts, conversation, conversation_id, sessions};
pub(super) mod working_directory;
pub(super) use ownership::{
    AutomationRelease, Reconciliation, cancel_agent_run_under_control, interactive_unless,
    reconcile_agent_run_under_control, refuse_widened, take_over,
};
#[cfg(target_os = "linux")]
pub(in crate::host) use ownership::{allows_more, claim_from_owner, claims_deferred_interaction};
#[cfg(test)]
pub(super) use ownership::{cancel_agent_run, interactive, reconcile_agent_run};

// Client IDs allocated to external sockets begin at one. This subscriber owns
// only accepted execution sessions and never requests presentation delivery.
pub(super) const EXECUTION_CLIENT: u64 = 0;
pub(super) const NEW_WORK_HELD: &str =
    "The daemon is not starting new work now, as during an update; try again shortly";
pub(super) type SharedRegistry = Arc<Mutex<Registry>>;

pub(super) fn registry(host: &SharedHost) -> Result<SharedRegistry, String> {
    host.services()
        .execution_registry()
        .ok_or_else(|| "The agent execution registry is unavailable".into())
}

pub(super) fn origin(host: &SharedHost, authority: &Authority) -> Result<Origin, String> {
    caller(host, authority).map(|(origin, _)| origin)
}

/// How many agent slots are currently held across the daemon, and how many of
/// those are unacknowledged interrupted runs (total and the caller's own).
pub(in crate::host) fn slot_occupancy(
    host: &SharedHost,
    authority: &Authority,
) -> Result<crate::agent_execution::concurrency::SlotOccupancy, String> {
    let origin = origin(host, authority)?;
    let registry = registry(host)?;
    let store = registry.lock().unwrap_or_else(|p| p.into_inner());
    store.slot_occupancy(&origin)
}

/// The caller's origin, keyed by its lineage, and the exact live session its
/// authority was issued to, if any.
pub(super) fn caller(
    host: &SharedHost,
    authority: &Authority,
) -> Result<(Origin, Option<TerminalId>), String> {
    checked_caller(host, authority).map_err(|error| error.to_string())
}

pub(super) fn checked_caller(
    host: &SharedHost,
    authority: &Authority,
) -> Result<(Origin, Option<TerminalId>), super::model::AuthorityError> {
    // A linked computer's session has no session here; its connection proved
    // which of that computer's lineages it acts for.
    if let Some(origin) = super::device_trust::peer_origin(host, authority) {
        return origin
            .map(|origin| (origin, None))
            .map_err(super::model::AuthorityError::Denied);
    }
    let registry = registry(host)?;
    let (origin, source) = {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        (
            registry.execution_origin(authority)?,
            registry.checked_agent_authority_source(authority)?,
        )
    };
    let session = source.as_ref().map(HostedSession::id);
    if let Some(source) = source {
        let live = match source {
            HostedSession::Chat(source) => host.chat_presentation().has_live_chat_source(&source),
            HostedSession::Terminal(source) => {
                let presentation = host.presentation();
                presentation
                    .find_started(
                        |id| id == source.id,
                        || presentation.has_live_terminal_source(&source).then_some(()),
                    )
                    .is_some()
            }
        };
        if !live {
            return Err(super::model::AuthorityError::Denied(
                "The issuing agent session is no longer live or proved adopted".into(),
            ));
        }
    }
    Ok((origin, session))
}

/// The permission ceiling on the agents `authority`'s caller starts: its live
/// session's mode, or `None` for the person, who has none: on their own
/// connection, or typing in a shell they opened. A native conversation's mode
/// is the one its provider confirmed; a terminal's, the one it launched in,
/// held within its starter's and that of each agent CLI the caller runs under.
pub(super) fn caller_ceiling(
    host: &SharedHost,
    authority: &Authority,
) -> Result<Option<crate::agent_execution::permission::Ceiling>, String> {
    // A linked computer's session is held to the ceiling its own daemon
    // vouched for when its connection proved it.
    if let Some(ceiling) = super::device_trust::peer_ceiling(host, authority) {
        return ceiling.map(Some);
    }
    let source = registry(host)?
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .checked_agent_authority_source(authority)
        .map_err(|error| error.to_string())?;
    let Some(source) = source else {
        return Ok(None);
    };
    if let HostedSession::Terminal(terminal) = &source
        && presenter::person_in(authority, terminal.id)
    {
        return Ok(None);
    }
    session_ceiling(
        host,
        source,
        authority.presenter(),
        crate::agent_execution::MAX_PARENT_DEPTH,
    )
    .map(Some)
}

/// The ceiling of the live session `source`, for a caller `presenter`
/// describes. `depth` bounds how many terminals' starters it follows.
fn session_ceiling(
    host: &SharedHost,
    source: HostedSession,
    presenter: Option<&crate::agent_execution::Presenter>,
    depth: usize,
) -> Result<crate::agent_execution::permission::Ceiling, String> {
    use crate::agent_execution::permission::Ceiling;
    match source {
        HostedSession::Chat(source) => {
            let handle = host.chat_presentation().chat_handle_for_source(&source);
            let mode = handle
                .as_ref()
                .and_then(|handle| handle.permission_mode_ahead());
            let mode = continuation::narrower_mode(host, source.id, mode);
            let ceiling = Ceiling::conversation(
                source.launch.provider,
                mode.as_deref(),
                &source.launch.recipe,
            );
            // What the provider's reported mode omits, such as the sandbox or
            // rules its settings chose as it started, caps it rather than
            // refusing every child and the session's own terminals (#7859,
            // #7872).
            let restrictions = handle
                .map(|handle| handle.delegation_restrictions())
                .unwrap_or_default();
            Ok(restrictions.into_iter().fold(ceiling, Ceiling::restricted))
        }
        HostedSession::Terminal(source) => {
            // An Antigravity or Claude terminal's settings-derived mode and
            // restrictions are snapshotted at launch, and each request takes
            // the stricter of that snapshot and the current read (#7875).
            let session = source.id.to_string();
            let current = Ceiling::terminal(&source.launch, &session);
            let snapshot = host.presentation().launched_ceiling_for(&source);
            let launched = match snapshot {
                Some(snapshot) => snapshot.within(current),
                None => current,
            };
            // Without the kernel's word on which agent CLIs the caller runs
            // under, a terminal keeps the mode it launched in: a process that
            // left the terminal's process tree may have left a stricter
            // agent's. A direct Claude terminal still follows transcript
            // tightening (never loosening) so a detached child cannot bypass
            // a Shift+Tab downgrade, and any agent-started terminal still stays
            // within its starter's live ceiling.
            let launched_provider =
                crate::agent::Provider::launched(&source.launch).map(|(provider, _)| provider);
            let claude_root_process = || {
                host.presentation()
                    .live_worker_handle(source.id)
                    .and_then(|handle| {
                        // Prefer the terminal's actual root process identity
                        // over a foreground child agent process so a child
                        // Claude cannot mask a downgraded root Claude.
                        handle
                            .holder_identity()
                            .map(|identity| (identity.root.pid, identity.root.start))
                            .or_else(|| {
                                handle
                                    .cached_agent_process()
                                    .filter(|process| {
                                        process.provider == crate::agent::Provider::Claude
                                    })
                                    .map(|process| (process.pid, process.start))
                            })
                    })
            };
            let starter = terminal_starter_ceiling(host, source.id, depth)?;
            let Some(presenter) = presenter.filter(|presenter| presenter.terminal == source.id)
            else {
                let effective = if launched_provider == Some(crate::agent::Provider::Claude) {
                    Ceiling::claude_terminal_live(
                        &source.launch,
                        claude_root_process(),
                        launched,
                        false,
                    )
                } else {
                    launched
                };
                return Ok(match starter {
                    Some(starter) => effective.within(starter),
                    None => effective,
                });
            };
            let last_agent = presenter.agents.len().checked_sub(1);
            let root_is_snapshotted_claude = launched_provider
                == Some(crate::agent::Provider::Claude)
                && presenter.root_is_agent
                && last_agent.is_some_and(|last| {
                    crate::agent::Provider::launched(&presenter.agents[last].launch)
                        .map(|(provider, _)| provider)
                        == Some(crate::agent::Provider::Claude)
                });
            let standing = if root_is_snapshotted_claude {
                // The root Claude entry in `presenter.agents` below takes
                // `launched` as its live baseline so Shift+Tab loosening works
                // when safe; chaining raw static `launched` here would clamp it.
                starter
            } else if launched_provider.is_some() {
                // Even when the root Claude process is not in `presenter.agents`
                // (for example, when `terminal_starter_ceiling` inspects a
                // direct Claude terminal whose foreground process is `bash`),
                // apply transcript tightening so a Shift+Tab downgrade on the
                // starter propagates to its children.
                let root = if launched_provider == Some(crate::agent::Provider::Claude) {
                    Ceiling::claude_terminal_live(
                        &source.launch,
                        claude_root_process(),
                        launched.clone(),
                        false,
                    )
                } else {
                    launched.clone()
                };
                Some(match starter {
                    Some(starter) => root.within(starter),
                    None => root,
                })
            } else if presenter.agents.is_empty() {
                // A plain shell or non-provider program running in a terminal
                // started by a sandboxed agent is not a known provider
                // escalating a single command; preserve the starter's tier and
                // sandbox, but disable unconfined-peer sandbox bypass.
                starter.map(Ceiling::without_provider_escalation)
            } else {
                starter
            };
            Ok(standing
                .into_iter()
                .chain(presenter.agents.iter().enumerate().map(|(index, agent)| {
                    // Only the terminal's own launched root process (still
                    // running the same provider) is already bounded by
                    // `launched_ceiling` above; any observed shell/child agent
                    // CLI caps settings-derived Claude modes at asking (#7870).
                    let agent_provider =
                        crate::agent::Provider::launched(&agent.launch).map(|(p, _)| p);
                    let is_snapshotted_root = presenter.root_is_agent
                        && Some(index) == last_agent
                        && launched_provider.is_some()
                        && agent_provider == launched_provider;
                    let baseline = if is_snapshotted_root {
                        launched.clone()
                    } else {
                        Ceiling::observed_terminal(&agent.launch, &session)
                    };
                    if agent_provider == Some(crate::agent::Provider::Claude) {
                        Ceiling::claude_terminal_live(&agent.launch, agent.process, baseline, true)
                    } else {
                        baseline
                    }
                }))
                .reduce(Ceiling::within)
                .unwrap_or_else(Ceiling::unknown))
        }
    }
}

/// The ceiling of the agent that started the terminal `terminal`, as that
/// agent's live session has it now, or `None` when the person started it. A
/// starter no longer running, or whose ceiling can't be read, counts as
/// asking.
fn terminal_starter_ceiling(
    host: &SharedHost,
    terminal: TerminalId,
    depth: usize,
) -> Result<Option<crate::agent_execution::permission::Ceiling>, String> {
    use crate::agent_execution::permission::Ceiling;
    let owner = registry(host)?
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .terminal_owner(Lineage(terminal))?;
    owner
        .map(|owner| {
            running_ceiling(host, owner, depth)
                .map(|ceiling| ceiling.unwrap_or_else(Ceiling::unknown))
        })
        .transpose()
}

/// The ceiling of the sessions of `lineage` that run now, or `None` when none
/// does. One whose own can't be read counts as asking.
fn running_ceiling(
    host: &SharedHost,
    lineage: Lineage,
    depth: usize,
) -> Result<Option<crate::agent_execution::permission::Ceiling>, String> {
    use crate::agent_execution::permission::Ceiling;
    let sources = {
        let registry = registry(host)?;
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let sessions = registry.lineage_succession(lineage)?;
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        sessions
            .into_iter()
            .filter(|session| state.is_live(session))
            .filter_map(|session| {
                let source = registry.retained_agent_authority_source(session).ok()??;
                // Which agent CLI in a terminal started it isn't recorded:
                // the one in its foreground now stands for it.
                let foreground = state.terminals.get(&session).and_then(|record| {
                    let process = record.handle.cached_agent_process()?;
                    let is_root = record.handle.holder_identity().is_some_and(|identity| {
                        identity.root.pid == process.pid && identity.root.start == process.start
                    });
                    Some((process, is_root))
                });
                Some((source, foreground))
            })
            .collect::<Vec<_>>()
    };
    let Some(depth) = depth.checked_sub(1) else {
        return Ok(Some(Ceiling::unknown()));
    };
    Ok(sources
        .into_iter()
        .map(|(source, foreground)| {
            let (agents, root_is_agent) = match foreground {
                Some((process, is_root)) => {
                    use crate::model::agent_recovery::{ObservedProgram, observed_program};
                    match observed_program(process.pid, process.start) {
                        Some(ObservedProgram::Agent(launch)) => (
                            vec![crate::agent_execution::PresentedAgent {
                                launch,
                                process: Some((process.pid, process.start)),
                            }],
                            is_root,
                        ),
                        Some(ObservedProgram::Other) => (Vec::new(), false),
                        None => return Ceiling::unknown(),
                    }
                }
                None => (Vec::new(), false),
            };
            let presenter = crate::agent_execution::Presenter {
                terminal: source.id(),
                agents,
                root_is_agent,
                person: false,
            };
            session_ceiling(host, source, Some(&presenter), depth)
                .unwrap_or_else(|_| Ceiling::unknown())
        })
        .reduce(Ceiling::within))
}

/// The ceiling of the agent of `lineage`, none of whose sessions runs now, by
/// the permission mode it last had: the strictest where the mode kept for it,
/// the one its chat still shows and the one its next process is to be given
/// differ. `None` when none is known.
fn ended_ceiling(
    host: &SharedHost,
    registry: &SharedRegistry,
    lineage: Lineage,
) -> Result<Option<crate::agent_execution::permission::Ceiling>, String> {
    use crate::{
        agent::Provider,
        agent_execution::permission::{Ceiling, Restriction},
    };
    let (agent, sources, chosen, sandbox) = {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let agent = registry.agent_of_lineage(lineage)?;
        let (chosen, sandbox) = match &agent {
            Some(agent) => (
                registry.agent_chosen_mode(agent.id)?,
                registry.agent_sandbox(agent.id)?,
            ),
            None => (None, None),
        };
        let sources = registry
            .lineage_succession(lineage)?
            .into_iter()
            .filter_map(|session| {
                registry
                    .retained_agent_authority_source(session)
                    .transpose()
            })
            .collect::<Result<Vec<_>, _>>()?;
        (agent, sources, chosen, sandbox)
    };
    let shown = |source: &HostedSession| {
        host.chat_presentation()
            .handle(source.id())
            .and_then(|handle| handle.permission_mode())
    };
    // One chosen since that its process didn't live to take. It counts beside
    // what is known otherwise, so a wider one allows nothing more.
    let owed = |source: &HostedSession| match source {
        HostedSession::Chat(session) => continuation::mode_ahead(host, session),
        HostedSession::Terminal(_) => None,
    };
    let last = match agent {
        Some(Agent {
            session: Some(source),
            spec,
            ..
        }) => {
            let mut modes = [chosen, shown(&source)]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>();
            if modes.is_empty() {
                modes.extend(spec.permission_mode);
            }
            modes.extend(owed(&source));
            Some((source, modes))
        }
        _ => {
            let known = |mode: &dyn Fn(&HostedSession) -> Option<String>| {
                sources
                    .iter()
                    .find_map(|source| Some((source.clone(), mode(source)?)))
            };
            known(&shown)
                .or_else(|| known(&owed))
                .map(|(source, mode)| {
                    let modes = std::iter::once(mode).chain(owed(&source)).collect();
                    (source, modes)
                })
        }
    };
    let last = last.and_then(|(source, modes)| match source {
        HostedSession::Chat(source) => Some((source.launch.provider, source.launch.recipe, modes)),
        HostedSession::Terminal(source) => {
            let (provider, _) = Provider::launched(&source.launch)?;
            Some((provider, source.launch, modes))
        }
    });
    let Some((provider, recipe, modes)) = last else {
        return Ok(None);
    };
    Ok(modes
        .iter()
        .map(|mode| Ceiling::ended_conversation(provider, mode, &recipe))
        .reduce(Ceiling::within)
        .map(|ceiling| match sandbox {
            // Its recipe can lack the switch it was started with.
            Some(Sandbox::On | Sandbox::Assumed) if provider == Provider::Antigravity => {
                ceiling.restricted(Restriction::Sandbox)
            }
            _ => ceiling,
        }))
}

/// Whether a running Oh My Pi chat of `lineage` has finished opening.
fn omp_chat_is_ready(
    host: &SharedHost,
    registry: &SharedRegistry,
    lineage: Lineage,
) -> Result<bool, String> {
    let sources = {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        registry
            .lineage_succession(lineage)?
            .into_iter()
            .filter_map(|session| registry.retained_agent_authority_source(session).ok()?)
            .collect::<Vec<_>>()
    };
    Ok(sources.iter().any(|source| {
        matches!(source, HostedSession::Chat(chat)
            if chat.launch.provider == crate::agent::Provider::Omp)
            && host
                .chat_presentation()
                .handle(source.id())
                .is_some_and(|handle| handle.is_ready())
    }))
}

/// The ceiling of the lead of `lineage` now, or `None` when nothing is known of
/// its mode any more. What of it is known counts: a terminal that shows no mode
/// itself has that of the agent that started it, and one of which only a part
/// can be read asks.
fn lead_ceiling(
    host: &SharedHost,
    registry: &SharedRegistry,
    lead: Lineage,
) -> Result<Option<crate::agent_execution::permission::Ceiling>, String> {
    use crate::agent_execution::permission::Ceiling;
    // One more than for a caller, whose session is given.
    let depth = crate::agent_execution::MAX_PARENT_DEPTH + 1;
    let mut lineage = lead;
    for _ in 0..depth {
        // Read first: a chat that becomes ready meanwhile isn't mistaken for
        // one whose mode can't be read.
        let omp_ready = omp_chat_is_ready(host, registry, lineage)?;
        if let Some(ceiling) = running_ceiling(host, lineage, depth)? {
            let in_terminal = || -> Result<bool, String> {
                let sessions = registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .lineage_succession(lineage)?;
                let state = host.lock().unwrap_or_else(|p| p.into_inner());
                Ok(sessions
                    .iter()
                    .any(|session| state.terminal_is_live(session)))
            };
            // A chat that has reported no mode yet, as while it is opened
            // again, has the one kept for it. An Oh My Pi chat reports its
            // mode before it is ready: one that is ready without a mode
            // couldn't read its settings, which may be stricter than what was
            // kept, so it asks.
            if ceiling.names_mode()
                || omp_ready
                || (ceiling != Ceiling::unknown() && in_terminal()?)
            {
                return Ok(Some(ceiling));
            }
        }
        if let Some(ceiling) = ended_ceiling(host, registry, lineage)? {
            return Ok(Some(ceiling));
        }
        let owner = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .terminal_owner(lineage)?;
        let Some(owner) = owner else {
            return Ok(None);
        };
        lineage = owner;
    }
    Ok(Some(Ceiling::unknown()))
}

/// Refuses the first start of `agent` in a mode that the agent that asked for
/// it may not give it now, as when it asked: it can have waited since. A
/// lead whose mode isn't known any more, such as a chat that was closed, doesn't
/// count: what it asked for was within its mode when it was accepted.
fn require_within_lead(
    host: &SharedHost,
    registry: &SharedRegistry,
    agent: &Agent,
) -> Result<(), String> {
    let Origin::Child { parent } = agent.origin else {
        return Ok(());
    };
    let kept = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agent_within_lead(agent.id)?;
    // An earlier version didn't keep it. The Work board is read without the
    // registry's lock.
    let within = kept.unwrap_or_else(|| {
        super::model::started_by_person(agent, sandbox::by_person(host).as_ref()) != Some(true)
    });
    if !within {
        return Ok(());
    }
    let Some(ceiling) = lead_ceiling(host, registry, parent)? else {
        return Ok(());
    };
    ceiling
        .waiting_child(agent.spec.provider, agent.spec.permission_mode.as_deref())
        .map(drop)
        .map_err(|error| format!("{error} That takes a new agent."))
}

pub(super) fn submit(
    host: &SharedHost,
    authority: &Authority,
    request: Submit,
) -> Result<Accepted, crate::agent_execution::AcceptanceError> {
    if let Some(spec) = request.destination.launch() {
        return start_new(host, authority, &request, spec, Unnamed::Provider)
            .map(|started| started.accepted);
    }
    // An older caller learns of a failed start from the run, as before.
    accept(host, authority, request, false).map(|(accepted, _)| accepted)
}

/// Remembers that the person gave a new agent its task: `request`, as
/// `authority` made it, was `accepted`. Another agent's request
/// is none, and neither is what an automation, a saved command or an attempt's
/// feedback starts.
pub(super) fn handed_over(
    host: &SharedHost,
    authority: &Authority,
    request: &Submit,
    accepted: &Accepted,
) {
    if !matches!(request.destination, Destination::New(_)) {
        return;
    }
    let by_person = match accepted.agent.origin {
        Origin::User => true,
        // Typed in a shell they opened in cagents.
        Origin::Child { .. } => matches!(caller(host, authority), Ok((_, Some(session)))
            if presenter::person_in(authority, session)),
        Origin::Automation { .. } | Origin::Browser => false,
    };
    if by_person && let Some(work) = host.services().work() {
        work.handed_over(accepted.agent.id);
    }
}

/// [`spawn`] for a caller that holds no control admission to release.
fn start_new(
    host: &SharedHost,
    authority: &Authority,
    request: &Submit,
    spec: &Spec,
    unnamed: Unnamed,
) -> Result<Started, AcceptanceError> {
    spawn(host, authority, request, &[], spec, unnamed, |refresh| {
        refresh
            .run(host)
            .map_err(|error| AcceptanceError::from(error.message))
    })
}

fn ensure_spawn_open(host: &SharedHost) -> Result<(), AcceptanceError> {
    if mailbox::refuses_for_update(host) || mailbox::defers_for_update(host) {
        return Err(AcceptanceError::UpdateInProgress);
    }
    Ok(())
}

/// What a request for a new agent comes to for its caller, before an account
/// is chosen for it.
struct SpawnSpec {
    spec: Spec,
    /// Held from its check until the provider starts in it.
    directory: Arc<std::fs::File>,
    /// What the caller settles of it by what starts it.
    led: Led,
    /// Whether the person asked rather than an agent, whose own mode bounds
    /// the new one's.
    person: bool,
}

fn spawn_spec(
    host: &SharedHost,
    registry: &SharedRegistry,
    authority: &Authority,
    destination: &Destination,
    origin: &Origin,
    spec: &Spec,
) -> Result<SpawnSpec, String> {
    let mut selected = spec.clone();
    let model = registry.lock().unwrap_or_else(|p| p.into_inner()).model()?;
    let project = crate::project_location::resolve(&spec.target.repository, Some(&model))?;
    if matches!(destination, Destination::New(_))
        && let Some(checkout) = spec
            .target
            .channel()
            .and_then(|id| model.channel(id))
            .filter(|channel| channel.repository == project.key)
            .and_then(|channel| channel.checkout.as_deref())
            .filter(|checkout| *checkout == spec.target.directory.as_path())
        && !matches!(
            crate::workspace_model::canonical_checkout(&project.key, checkout),
            Ok(Some(_))
        )
    {
        return Err(format!(
            "The channel's worktree {} is no longer available; pass --directory to start elsewhere",
            checkout.display()
        ));
    }
    selected.target.directory =
        std::fs::canonicalize(&spec.target.directory).map_err(|e| e.to_string())?;
    // A saved conversation goes on where it was, which its provider files it
    // under.
    if matches!(destination, Destination::New(_)) {
        selected.target.directory = crate::project_location::start_directory(
            selected.target.directory,
            &project,
            &project.key,
        )?;
    }
    selected.target.repository = project.key;
    if !selected.target.directory.is_dir() {
        return Err("The agent working directory is not a directory".into());
    }
    // Hold the directory the provider will use, after checking it belongs to
    // this project. An agent never gives its child more permission than it has.
    let directory = working_directory::admit(
        &selected.target.directory,
        &selected.target.repository,
        &model.projects,
    )?;
    let ceiling = caller_ceiling(host, authority)?;
    let person = ceiling.is_none();
    let led = sandbox::asked(host, authority, origin, ceiling.as_ref())?;
    if let Some(ceiling) = ceiling {
        selected.permission_mode =
            Some(ceiling.child(spec.provider, spec.permission_mode.as_deref())?);
    }
    if let Some(crate::agent_execution::Placement::Worktree { repository, .. }) =
        &mut selected.target.placement
    {
        *repository = selected.target.repository.clone();
    }
    Ok(SpawnSpec {
        spec: selected,
        directory,
        led,
        person,
    })
}

fn previous_spawn(
    registry: &SharedRegistry,
    origin: &Origin,
    request: &Submit,
) -> Result<Option<Accepted>, AcceptanceError> {
    Ok(registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .previous_agent_acceptance(origin, request)?)
}

/// Whether `request` already has its agent, which a repeated request finds
/// whatever has become of this computer since.
pub(super) fn already_spawned(
    host: &SharedHost,
    authority: &Authority,
    request: &Submit,
) -> Result<bool, AcceptanceError> {
    let (owner, request) = spawn_request(host, authority, request)?;
    Ok(previous_spawn(&registry(host)?, &owner, &request)?.is_some())
}

/// A new agent, and what it started with in place of the person's choices or
/// may not run on although the request names it, as sentences to say. Nothing
/// is said again for a repeated request.
pub(super) struct Started {
    pub(super) accepted: Accepted,
    pub(super) replaced: Vec<String>,
}

impl From<Accepted> for Started {
    fn from(accepted: Accepted) -> Self {
        Self {
            accepted,
            replaced: Vec::new(),
        }
    }
}

/// Starts the agent `request` asks for. What a person's new chat leaves out
/// is the default they set for new chats, if they set one: always its
/// permission mode, and its model and effort where `unnamed` says so. An
/// agent's own request keeps to its caller's mode instead. `attachments` go
/// with its first message, which only the person may ask for: a repeated
/// request finds its agent whatever they are, since a file sent again is kept
/// at another path.
///
/// The supplied callback can release control admission for the provider read.
/// It must return with admission held again before the request can commit.
pub(super) fn spawn<E: From<AcceptanceError>>(
    host: &SharedHost,
    authority: &Authority,
    request: &Submit,
    attachments: &[chat::Attachment],
    spec: &Spec,
    unnamed: Unnamed,
    refresh_usage: impl FnOnce(account_selection::RoutingRefresh) -> Result<(), E>,
) -> Result<Started, E> {
    let invalid = |message| E::from(AcceptanceError::Invalid(message));
    request.validate_client().map_err(invalid)?;
    let (owner, request) = spawn_request(host, authority, request).map_err(invalid)?;
    let request = &request;
    if matches!(request.destination, Destination::Saved(..)) && owner != Origin::User {
        return Err(invalid(
            "Only the person can go on with a saved conversation".into(),
        ));
    }
    if !attachments.is_empty() {
        crate::agent_execution::check_start_attachments(attachments).map_err(invalid)?;
        if owner != Origin::User || !matches!(request.destination, Destination::New(_)) {
            return Err(invalid(
                "Only the person can attach files to a new agent's first message".into(),
            ));
        }
        if spec.surface != crate::agent_execution::Surface::Chat {
            return Err(invalid(
                "Files can only be attached to an agent that starts as a chat".into(),
            ));
        }
    }
    // A repeated request is answered even while an update installs. Whoever
    // lost the first answer would otherwise start another agent later.
    let mut execution_registry = registry(host).map_err(invalid)?;
    if let Some(previous) = previous_spawn(&execution_registry, &owner, request)? {
        return Ok(previous.into());
    }
    ensure_spawn_open(host)?;

    let SpawnSpec {
        spec: mut selected,
        directory,
        led,
        person,
    } = spawn_spec(
        host,
        &execution_registry,
        authority,
        &request.destination,
        &owner,
        spec,
    )
    .map_err(invalid)?;
    // A saved conversation goes on as its provider has it: it is no new chat.
    let starting = if person && matches!(request.destination, Destination::New(_)) {
        starting::Starting::of(&selected, unnamed).map_err(invalid)?
    } else {
        None
    };
    if let Some(starting) = &starting {
        starting.name_model(&mut selected);
    }
    let recorded = working_directory::identity(&directory).map_err(invalid)?;
    if let Destination::Saved(_, saved) = &request.destination {
        saved_conversation::require_transcript(saved).map_err(invalid)?;
    }
    // Choosing and reserving an account is one step, so launches made
    // together see each other's reservations. Even an explicit account is
    // reserved: its work counts against the account's other launches.
    let reservations = Arc::clone(host.account_reservations());
    let accounts = account_selection::AccountSelection::current(host).map_err(invalid)?;
    let mut routing = account_selection::Routing::lock(&reservations);
    let accounts = accounts.with_load(host, &mut routing);
    let routed = accounts
        .decide(&account_selection::Work::Start(&selected))
        .map_err(invalid)?;
    let (routed, routing) = if let Some(refresh) =
        accounts.prepare_routing_refresh(host, &selected, &routed.account)
    {
        // Other launches may route while the provider is read.
        drop(routing);
        refresh_usage(refresh)?;
        // The same key may have been accepted during the read. Use its receipt
        // before recomputing launch settings, and keep the original directory.
        if origin(host, authority).map_err(invalid)? != owner {
            return Err(invalid(
                "The issuing agent changed during the usage check".into(),
            ));
        }
        execution_registry = registry(host).map_err(invalid)?;
        if let Some(previous) = previous_spawn(&execution_registry, &owner, request)? {
            return Ok(previous.into());
        }
        ensure_spawn_open(host)?;
        let current = spawn_spec(
            host,
            &execution_registry,
            authority,
            &request.destination,
            &owner,
            spec,
        )
        .map_err(invalid)?;
        if current.spec.target.repository != selected.target.repository
            || current.spec.target.directory != selected.target.directory
            || working_directory::identity(&current.directory).map_err(invalid)? != recorded
        {
            return Err(invalid(
                "The agent working directory changed during the usage check".into(),
            ));
        }
        if current.spec.permission_mode != selected.permission_mode
            || current.led != led
            || current.person != person
        {
            return Err(invalid("The issuing agent's permission mode changed during the usage check. Try starting the agent again.".into()));
        }
        let installation = account_selection::AccountSelection::current(host).map_err(invalid)?;
        let mut routing = account_selection::Routing::lock(&reservations);
        let routed = installation
            .with_load(host, &mut routing)
            .decide(&account_selection::Work::Start(&selected))
            .map_err(invalid)?;
        (routed, routing)
    } else {
        (routed, routing)
    };
    let account = routed.account;
    super::account_lifecycle::admit_agent(host, &account)
        .map_err(|error| invalid(error.message))?;
    let reservation = routing.reserve(
        &account,
        accounts.proposal().autonomous,
        accounts.now(),
        routed.decision,
    );
    // The account decides which models and modes there are, so what the
    // person chose is held to them only now. A refusal drops the reservation.
    let catalog = accounts.catalog(&account);
    let mut replaced: Vec<String> = match &starting {
        Some(starting) => starting
            .settle(&mut selected, &account, catalog.as_ref())
            .map_err(invalid)?
            .iter()
            .map(|replaced| replaced.sentence())
            .collect(),
        None => Vec::new(),
    };
    if matches!(request.destination, Destination::New(_)) {
        replaced.extend(starting::unlisted(&selected, catalog.as_ref()));
    }
    selected.account = Some(account.id());
    let accepted = execution_registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .submit_agent_with_spec(
            &owner,
            request,
            Selection {
                spec: Some(&selected),
                directory: Some(recorded),
                attachments,
                waits_for_slot: true,
                title: None,
                led,
            },
            None,
            now(),
        )?;
    if accepted.created {
        reservation.bind(accepted.run.id);
        announce(host, &execution_registry);
        torture_fault::hit(torture_fault::AGENT_RUN_AFTER_COMMIT_BEFORE_START);
        dispatch_accepted_in_directory(host, accepted.clone(), directory)
            .map_err(|error| invalid(unstarted(host, &accepted, error)))?;
    }
    Ok(Started { accepted, replaced })
}

/// Gives an existing agent `request` as a run: now, when its provider can
/// take it, or once its current work and what waits before it end.
/// `interrupt` puts it ahead of what waits and stops that work, so it goes as
/// soon as the work has ended; an error says when nothing was stopped.
pub(super) fn prompt(
    host: &SharedHost,
    authority: &Authority,
    request: Submit,
    interrupt: bool,
) -> Result<(Accepted, Start), crate::agent_execution::AcceptanceError> {
    let Destination::Existing(agent) = request.destination else {
        return Err("Only an existing agent takes a follow-up prompt".into());
    };
    let (accepted, decision) = accept(host, authority, request, interrupt)?;
    let (start, target) = decision.map_err(|error| unstarted(host, &accepted, error))?;
    if let (Start::Queued { behind }, Some(target)) = (&start, target) {
        // A sender cagents can't place now stops the turn as no one.
        let by = Answerer::of(host, authority)
            .ok()
            .map(|answerer| answerer.stop_cause(host));
        interrupt_ahead(host, agent, accepted.run.id, *behind, target, by).map_err(|error| {
            let why = match error {
                Rejection::Refused(error) => format!("Nothing was stopped: {error}"),
                Rejection::Unacknowledged(error) => {
                    format!("The agent's current work may still be running: {error}")
                }
            };
            format!(
                "{}. Run {} {}",
                why.trim_end_matches('.'),
                accepted.run.id,
                crate::agent_execution::WAITS_NEXT
            )
        })?;
    }
    Ok((accepted, start))
}

enum FollowUpInterrupt {
    Run(RunId),
    Interactive(chat::runtime::InteractiveTurn),
    /// The agent works on something that can't be stopped for the prompt,
    /// and why.
    Nothing(&'static str),
}

/// Why a stop reaches nothing: the agent's own turn is over or can't be told
/// from the next one.
const NO_TURN_TO_STOP: &str = "the agent has no turn of its own under way that can be stopped, or its background process is too old to stop only that one";

const TAKEN_OVER: &str = "a person took this agent over, and its turns are theirs";

type StartDecision = (Start, Option<FollowUpInterrupt>);

fn accept(
    host: &SharedHost,
    authority: &Authority,
    request: Submit,
    interrupt: bool,
) -> Result<(Accepted, Result<StartDecision, String>), crate::agent_execution::AcceptanceError> {
    accept_with_acknowledgment(host, authority, request, interrupt, None, None)
}

/// The agent session whose words a request `authority` makes are, given the
/// caller's `origin` and the live `session` its authority was issued to, or
/// `None` for the person's own.
fn asking_session(
    authority: &Authority,
    origin: &Origin,
    session: Option<TerminalId>,
) -> Option<TerminalId> {
    // The person typing in a shell they opened acts under its authority, but
    // writes their own words, as on their own connection.
    let session = session.filter(|session| !presenter::person_in(authority, *session));
    // A linked computer's session has none here, and is named by the lineage
    // its connection proved. It is no more the person than one here is.
    session.or(match origin {
        Origin::Child { parent } if super::device_trust::is_peer_capability(authority) => {
            Some(parent.0)
        }
        _ => None,
    })
}

/// `request` as the run of a new agent is kept: under the key of the agent
/// session that asked for it ([`crate::agent_execution::owner_run_key`]), so
/// that its first task is delivered as that session's message rather than
/// as words the person typed, as a follow-up of the session's is. The
/// person's own request keeps its key. Only a new agent's: a saved
/// conversation goes on only as the person asks.
fn spawn_request(
    host: &SharedHost,
    authority: &Authority,
    request: &Submit,
) -> Result<(Origin, Submit), String> {
    let (origin, session) = caller(host, authority)?;
    let mut request = request.clone();
    if matches!(request.destination, Destination::New(_))
        && let Some(asker) = asking_session(authority, &origin, session)
    {
        request.idempotency_key =
            crate::agent_execution::owner_run_key(asker, &request.idempotency_key);
    }
    Ok((origin, request))
}

/// The key a follow-up's run is kept under. One an agent session wrote is
/// that session's message, so its run keeps which session, and is delivered
/// as one ([`crate::agent_execution::owner_run_key`]); a linked computer's
/// session is given as its peer lineage's ID. The person, on their
/// own connection or in a shell they opened, has no session: their keys stay
/// as they came.
fn follow_up_key(session: Option<TerminalId>, key: String) -> String {
    match session {
        Some(session) => crate::agent_execution::owner_run_key(session, &key),
        None => key,
    }
}

/// Accepts `request` and starts it. A follow-up that could not start is
/// still accepted, and its run records why; the error says so too. One from
/// the agent's owner goes on from a run that was interrupted without proof of
/// its outcome, as the person's next message in the conversation does.
/// `acknowledge_interrupted` names that run when the caller knows it.
fn accept_with_acknowledgment(
    host: &SharedHost,
    authority: &Authority,
    mut request: Submit,
    interrupt: bool,
    acknowledge_interrupted: Option<RunId>,
    login_retry: Option<&resume::InitialLoginRetry>,
) -> Result<(Accepted, Result<StartDecision, String>), crate::agent_execution::AcceptanceError> {
    request.validate_client()?;
    let Destination::Existing(agent) = request.destination else {
        return Err("Only an existing agent takes a follow-up prompt".into());
    };
    let (origin, session) = caller(host, authority)?;
    let asker = asking_session(authority, &origin, session);
    let by_person = asker.is_none();
    // A sign-in retry gives the agent's first task again, not new words: it
    // stays whoever's that task was, whoever retries it.
    let author = login_retry.map_or(asker, resume::InitialLoginRetry::owner);
    let stops = super::unfinished::stops(host);
    request.idempotency_key = follow_up_key(author, request.idempotency_key);
    // While a confirmed update holds new turns, a prompt for an existing
    // agent waits for it like any queued prompt. Once it installs, refuse it,
    // but not one accepted before: whoever lost the first answer would
    // otherwise send it again as a new one.
    let refuses_new = mailbox::refuses_for_update(host);
    let registry = registry(host)?;
    // A sign-in retry repeats the agent's first task, which no interrupted run
    // comes before.
    let goes_on = acknowledge_interrupted.is_none() && login_retry.is_none();
    let (previous, mut acknowledge_interrupted) = {
        let store = registry.lock().unwrap_or_else(|p| p.into_inner());
        let previous = match acknowledge_interrupted {
            Some(run) => store.previous_agent_continuation(&origin, &request, run)?,
            None => store.previous_agent_acceptance(&origin, &request)?,
        };
        if refuses_new && previous.is_none() {
            return Err(AcceptanceError::UpdateInProgress);
        }
        let acknowledge_interrupted = if goes_on && previous.is_none() {
            store.unacknowledged_interruption(agent)?
        } else {
            acknowledge_interrupted
        };
        if previous.is_none() {
            // Refuse before handing pending messages to the provider.
            store.validate_agent_follow_up(&origin, agent, acknowledge_interrupted)?;
        }
        (previous, acknowledge_interrupted)
    };
    if let Some(previous) = previous {
        // A retry can start its waiting run, but the original request alone
        // can grant a stop. Work may have advanced in the meantime.
        let start = start_with_interrupt(host, &previous, false);
        return Ok((without_slot_taken(&registry, previous), start));
    }
    // Refused before earlier messages are handed over, and again where the
    // prompt is accepted.
    let ceiling = caller_ceiling(host, authority)?;
    refuse_widened(
        &registry.lock().unwrap_or_else(|p| p.into_inner()),
        ceiling.as_ref(),
        agent,
    )?;
    // Messages sent to the agent earlier become runs first, so its runs keep
    // the order they were accepted in, behind one that interrupts. One sent
    // meanwhile is handed over too.
    let mut attempts = 0;
    let accepted = loop {
        if acknowledge_interrupted.is_none() {
            mailbox::hand_earlier(host, &registry, &origin, agent)?;
        }
        // A conditional close holds the same gate from checking the
        // interruption through teardown. Release it before calling start.
        let accepted = {
            let gate = acknowledge_interrupted
                .is_some()
                .then(|| agent_gate(host, agent));
            let _guard = gate
                .as_ref()
                .map(|gate| gate.lock().unwrap_or_else(|p| p.into_inner()));
            let mut store = registry.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(retry) = login_retry
                && store
                    .previous_agent_acceptance(&origin, &request)?
                    .is_none()
            {
                retry.require_current(host, &store, &origin)?;
            }
            refuse_widened(&store, ceiling.as_ref(), agent)?;
            // Nothing waits ahead of a prompt that goes on from an
            // interrupted run.
            if interrupt && acknowledge_interrupted.is_none() {
                store.submit_agent_next(&origin, &request, now())
            } else {
                store.submit_agent_with_spec(
                    &origin,
                    &request,
                    Selection {
                        waits_for_slot: true,
                        ..Default::default()
                    },
                    acknowledge_interrupted,
                    now(),
                )
            }
        };
        match accepted {
            Err(crate::agent_execution::AcceptanceError::Invalid(error)) if attempts < 3 => {
                // Another prompt may have gone on from the interrupted run
                // meanwhile, or a run been interrupted.
                let standing = if goes_on {
                    registry
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .unacknowledged_interruption(agent)?
                } else {
                    acknowledge_interrupted
                };
                if error != crate::host::model::EARLIER_MESSAGES
                    && standing == acknowledge_interrupted
                {
                    return Err(error.into());
                }
                acknowledge_interrupted = standing;
                attempts += 1;
            }
            accepted => break accepted?,
        }
    };
    if let Some(session) = &accepted.agent.session {
        // An automation's prompt is nobody writing now.
        let who = match origin {
            Origin::User | Origin::Child { .. } if by_person => Who::Person,
            _ => Who::Owner,
        };
        if who == Who::Person {
            host.services().written().note(host, session.id());
        }
        super::unfinished::wrote(host, session.id(), who, stops);
    }
    announce(host, &registry);
    torture_fault::hit_if(
        accepted.created,
        torture_fault::AGENT_RUN_AFTER_COMMIT_BEFORE_START,
    );
    let start = start_with_interrupt(host, &accepted, interrupt && accepted.created);
    let accepted = without_slot_taken(&registry, accepted);
    Ok((accepted, start))
}

/// `accepted` as it is after it was started: a run that waited for an agent
/// slot may have taken one since, and must not go on saying it waits.
fn without_slot_taken(registry: &SharedRegistry, mut accepted: Accepted) -> Accepted {
    if accepted.run.result.diagnostic.as_deref() == Some(crate::agent_execution::WAITS_FOR_SLOT)
        && let Ok(run) = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .agent_run(accepted.run.id)
    {
        accepted.run = run;
    }
    accepted
}

/// What an agent's provider can do with a prompt now.
enum Provider {
    /// It is idle and takes the prompt, or is starting and takes it once
    /// ready, which its dispatcher waits for.
    Ready,
    /// It runs a turn or waits on a question; the prompt waits.
    Busy(Option<FollowUpInterrupt>),
    /// It has no running process, so its conversation must be reopened first.
    Gone(Box<chat::Session>),
}

/// Whether nothing runs `agent`, so it may start anywhere.
pub(super) fn has_no_process(host: &SharedHost, agent: &Agent) -> Result<bool, String> {
    Ok(matches!(
        provider(host, &registry(host)?, agent, false)?,
        None | Some(Provider::Gone(_))
    ))
}

fn live_chat(host: &SharedHost, session: &chat::Session) -> Option<chat::runtime::Handle> {
    host.chat_presentation().live_chat_handle(session)
}

/// What an interrupting prompt stops in the conversation of `agent` while it
/// works on no run. Once a person took over an agent that a session or an
/// automation owns, such a turn can be theirs, so it goes on.
fn interactive_target(
    registry: &SharedRegistry,
    agent: &Agent,
    handle: &chat::runtime::Handle,
) -> Result<FollowUpInterrupt, String> {
    if agent.origin != Origin::User
        && registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .agent_is_interactive(agent.id)?
    {
        return Ok(FollowUpInterrupt::Nothing(TAKEN_OVER));
    }
    Ok(handle.interactive_turn().map_or(
        FollowUpInterrupt::Nothing(NO_TURN_TO_STOP),
        FollowUpInterrupt::Interactive,
    ))
}

fn provider(
    host: &SharedHost,
    registry: &SharedRegistry,
    agent: &Agent,
    interrupt: bool,
) -> Result<Option<Provider>, String> {
    let Some(HostedSession::Chat(session)) = &agent.session else {
        // A launch that never bound starts with its run; a terminal agent's
        // dispatch states its own refusal.
        return Ok(None);
    };
    {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        // The provider of a held agent still runs, so its work waits for the
        // console to reconnect rather than open the conversation again.
        // One whose helper died is settled first, once nothing of it runs.
        if state.chat_availability(session.id) == super::chat::Availability::Retiring
            || state.held_agent(session.id).is_some()
            || state
                .chats
                .get(&session.id)
                .is_some_and(|record| record.handle().lost_helper())
        {
            let target = interrupt.then_some(FollowUpInterrupt::Nothing(
                "the agent's chat can't be reached now",
            ));
            return Ok(Some(Provider::Busy(target)));
        }
    }
    if registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agent_process_ended(agent.id)?
    {
        return Ok(Some(Provider::Gone(Box::new(session.clone()))));
    }
    Ok(Some(match live_chat(host, session) {
        Some(handle) => {
            let target = interrupt
                .then(|| interactive_target(registry, agent, &handle))
                .transpose()?;
            if handle.is_ready() && !handle.is_idle() {
                Provider::Busy(target)
            } else {
                Provider::Ready
            }
        }
        _ => Provider::Gone(Box::new(session.clone())),
    }))
}

/// How `start` reports a run that ended with no diagnostic.
const RUN_ENDED: &str = "The run ended ";
/// How many reopened runs `start` remembers; see `reopened_runs`.
const REOPENED_KEPT: usize = 64;

/// Why `accepted` did not start, beginning with what its run's end proves
/// about its prompt, so the CLI knows whether retrying its key can help.
fn unstarted(host: &SharedHost, accepted: &Accepted, error: String) -> String {
    use crate::agent_execution::{ENDED, NOT_SENT, OUTCOME_UNKNOWN};
    let full = accepted.run.id.to_string();
    let id = &full[..8];
    let run = registry(host).and_then(|registry| {
        registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .agent_run(accepted.run.id)
    });
    let reason = error.strip_prefix(NOT_SENT).unwrap_or(&error);
    let mut chars = reason.chars();
    let reason = chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect::<String>())
        .unwrap_or_default();
    match run.map(|run| (run.state, run.provider_key.is_some())) {
        // The provider acknowledged the turn, so the agent had the prompt.
        Ok((state @ (State::Failed | State::Cancelled), true)) => {
            let ended = format!(
                "{ENDED}run {id} ended {} after the agent received it.",
                format!("{state:?}").to_lowercase()
            );
            // Without a diagnostic the reason only repeats how it ended.
            if error.starts_with(RUN_ENDED) {
                ended
            } else {
                format!("{ended} {reason}")
            }
        }
        Ok((State::Failed | State::Cancelled, false)) => {
            format!("{NOT_SENT}run {id} ended before the agent received it. {reason}")
        }
        Ok((State::Interrupted, _)) => format!(
            "{OUTCOME_UNKNOWN}run {id} was interrupted without proof of whether the agent received it. {reason}"
        ),
        // Still waiting, so a retry with its key can still start it.
        _ => format!("Run {id} has not started: {error}"),
    }
}

/// Sends an accepted prompt for an existing agent to its provider if nothing
/// is ahead of it and the provider can take it, reopening the agent's
/// conversation first when its process has ended. Otherwise the prompt waits
/// unsent, and the mailbox courier starts it once the agent's work ends.
///
/// A prompt that cannot go now or later is recorded failed, with why, rather
/// than retried: a reopening that failed, or work ahead whose outcome is
/// unknown. The next prompt tries again. A run that began already and that
/// the daemon goes on with stays queued instead while its conversation can't
/// be opened, for a few attempts: nobody is there to ask for the next one.
pub(super) fn start(host: &SharedHost, accepted: &Accepted) -> Result<Start, String> {
    start_with_interrupt(host, accepted, false).map(|(start, _)| start)
}

/// As [`start`], for a run of an automation, with why it waits if it does.
pub(super) fn start_automation(
    host: &SharedHost,
    accepted: &Accepted,
) -> Result<(Start, &'static str), String> {
    let mut waits = "it can't start yet.";
    let (start, _) = start_saying(host, accepted, false, &mut waits)?;
    Ok((start, waits))
}

fn start_with_interrupt(
    host: &SharedHost,
    accepted: &Accepted,
    interrupt: bool,
) -> Result<StartDecision, String> {
    start_saying(host, accepted, interrupt, &mut "")
}

/// Sets `waits` to why the run waits, where more is known of that than that it
/// does.
fn start_saying(
    host: &SharedHost,
    accepted: &Accepted,
    interrupt: bool,
    waits: &mut &'static str,
) -> Result<StartDecision, String> {
    let registry = registry(host)?;
    let id = accepted.run.id;
    let gate = start_gate(host, accepted.agent.id);
    let _starting = gate.lock().unwrap_or_else(|p| p.into_inner());
    // A prompt that interrupts takes over from a turn a confirmed update
    // stopped too: that turn stays stopped, and a run waiting to carry it on
    // ends rather than keep its place ahead of this one.
    if interrupt {
        forgo_continuations(host, &registry, accepted.agent.id)?;
    }
    let (
        mut agent,
        mut run,
        queued,
        behind,
        dispatched_head,
        blocked,
        held,
        goes_on_in,
        resumes,
        cut_off,
        waits_for_newer,
    ) = {
        let store = registry.lock().unwrap_or_else(|p| p.into_inner());
        let behind = store.run_ahead_of(id)?;
        let dispatched_head = match behind {
            Some(head) if interrupt && !store.agent_run_is_queued(head)? => Some(head),
            _ => None,
        };
        (
            store.agent(accepted.agent.id)?,
            store.agent_run(id)?,
            store.agent_run_is_queued(id)?,
            behind,
            dispatched_head,
            store.agent_has_unverified_run(accepted.agent.id)?,
            store.agent_run_is_held(id)?,
            store.held_run_goes_on_in(id)?,
            store.agent_run_resumes_after_update(id)?,
            store.agent_run_was_cut_off(id)?,
            store.agent_run_waits_for_newer(id)?,
        )
    };
    let fail = |error: String| {
        if finish_failure_registry(&registry, id, State::Failed, error.clone(), None) {
            announce(host, &registry);
        }
        error
    };
    if !queued {
        // Another starter sent it, or it ended, while this one waited, or
        // this is a retry of a run that already ended.
        return match run.state {
            State::Failed | State::Cancelled | State::Interrupted => Err(run
                .result
                .diagnostic
                .unwrap_or_else(|| format!("{RUN_ENDED}{:?}", run.state))),
            _ => Ok((
                Start::Sent {
                    resumed: host.execution().is_reopened_run(id),
                },
                None,
            )),
        };
    }
    if let Some(ahead) = behind {
        let target = if let Some(head) = dispatched_head {
            Some(FollowUpInterrupt::Run(head))
        } else if interrupt
            && registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .agent_run_waits_for_slot(ahead)?
        {
            // Neither can run yet, so nothing is stopped for them.
            None
        } else if interrupt {
            // An unsent run ahead of one that interrupts is the agent's first
            // task, one that goes on past a usage limit, or a later one that
            // interrupts too. It can only be waiting on a parent turn already
            // running when we make this decision.
            let handle = match &agent.session {
                Some(HostedSession::Chat(session)) => live_chat(host, session),
                _ => None,
            };
            Some(match handle.filter(|handle| !handle.is_idle()) {
                Some(handle) => interactive_target(&registry, &agent, &handle)?,
                None => FollowUpInterrupt::Nothing(
                    "the agent has no turn under way; the run ahead hasn't started or waits to go on",
                ),
            })
        } else {
            None
        };
        return Ok((Start::Queued { behind }, target));
    }
    if agent.closed {
        return Err("The agent is closed".into());
    }
    // It was sent, and a usage limit stopped it. The courier decides how it
    // goes on, and its own prompt must not be sent twice.
    if held {
        return Ok((
            Start::Sent {
                resumed: host.execution().is_reopened_run(id),
            },
            None,
        ));
    }
    // The version that marked it sends it, once that one is back.
    if waits_for_newer {
        return Ok((Start::Queued { behind: None }, None));
    }
    // Work ahead of it ended without proof of what it did, as at a restart
    // during that run, so nothing more goes until someone has looked.
    if blocked {
        return Err(fail(crate::host::model::UNVERIFIED_BEHIND.into()));
    }
    // One that goes on past a usage limit does so only where its conversation
    // is known to have the settings it had. Another process, as after a
    // restart, may run with permissions nobody chose for it.
    if let Some(process) = goes_on_in
        && agent
            .session
            .as_ref()
            .is_none_or(|session| session.id() != process)
    {
        return Err(fail("its conversation was reopened first".into()));
    }
    // A confirmed update holds it, unsent and durable, for whichever daemon
    // serves after the update; that daemon's courier starts it in order.
    if mailbox::defers_for_update(host) {
        return Ok((Start::Queued { behind: None }, None));
    }
    if resumes && host.execution().reopening_waits(agent.id, id, now()) {
        return Ok((Start::Queued { behind: None }, None));
    }
    if cut_off && host.execution().cut_run_waits(now()) {
        return Ok((Start::Queued { behind: None }, None));
    }
    let provider = provider(host, &registry, &agent, interrupt)?;
    // What carries on a stopped turn finds out for itself whether the limit
    // holds, and goes before a prompt sent since. The courier looks again once
    // the limit resets, and once that turn has gone on.
    let new = goes_on_in.is_none() && !resumes && !cut_off;
    if new
        && matches!(provider, Some(Provider::Ready | Provider::Gone(_)))
        && stopped_turn_goes_first(host, &registry, accepted, now())?.is_some()
    {
        return Ok((Start::Queued { behind: None }, None));
    }
    if new && matches!(provider, Some(Provider::Ready)) && waits_for_reset(host, &registry, &agent)?
    {
        return Ok((Start::Queued { behind: None }, None));
    }
    // One accepted without an agent slot takes one here, before anything of it
    // starts or anything is stopped for it. The courier asks again whenever a
    // run ends, and every so often.
    if !matches!(
        provider,
        Some(Provider::Busy(None | Some(FollowUpInterrupt::Nothing(_))))
    ) {
        let mut store = registry.lock().unwrap_or_else(|p| p.into_inner());
        // A new agent's channel may be gone since; it must not wait for good.
        if agent.session.is_none()
            && let Err(error) = store.require_agent_place(&agent)
        {
            drop(store);
            return Err(fail(format!("Not started: {error}")));
        }
        if !store.take_agent_slot(id, now())? {
            *waits = "as many agents run as may at once.";
            return Ok((Start::Queued { behind: None }, None));
        }
        run = store.agent_run(id)?;
        drop(store);
        // Nothing of a new agent has started, and once its launch is claimed
        // below no other start gets here.
        (agent, run) = match waiting_account::settle(host, &registry, agent, run)? {
            Ok(settled) => settled,
            Err(why) => {
                account_selection::release_run(host, id, false);
                return Err(fail(why));
            }
        };
    }
    let within_lead = |agent: &Agent| {
        require_within_lead(host, &registry, agent)
            .map_err(|error| fail(format!("Not started: {error}")))
    };
    if agent.session.is_none() {
        within_lead(&agent)?;
    }
    let current = |agent| Accepted {
        agent,
        run: run.clone(),
        created: true,
    };
    // Ends a run that can't go on with the turn it was cut off in, or leaves
    // it queued when a launch failure held it instead of draining the queue.
    let agent_id = agent.id;
    let give_up = |chat: Option<&chat::Session>, error: String| {
        if cut_off
            && let Some(chat) = chat
            && matches!(
                settle_cut_turn(host, &registry, id, chat, CutTurn::Over),
                Ok(true)
            )
        {
            host.execution().reopening_ended(agent_id);
            return Ok((Start::Sent { resumed: false }, None));
        }
        let error = fail(error);
        if registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .agent_run_is_held(id)?
        {
            return Ok((Start::Queued { behind: None }, None));
        }
        Err(error)
    };
    // A person used the chat since the automation's last run in it.
    let put_back = {
        let store = registry.lock().unwrap_or_else(|p| p.into_inner());
        // One that was opened for this very run may only have been slow to
        // start.
        let opened = matches!(provider, Some(Provider::Ready))
            && store.agent_dispatch_is_authorized(agent.id, id)?;
        store.run_puts_chat_back(&agent, id)?.filter(|_| !opened)
    };
    if let Some(with) = put_back
        && matches!(provider, Some(Provider::Ready | Provider::Gone(_)))
        && let Some(source) = hosted_chat(&agent)
    {
        if kept_chat::as_defined(host, &registry, &agent, source, id, &with)? {
            let agent = registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .agent(agent.id)?;
            dispatch_accepted(host, current(agent))?;
            return Ok((Start::Sent { resumed: false }, None));
        }
        let source = match kept_chat::end_process(host, &registry, &agent, source, &with)? {
            kept_chat::Ended::Gone(source) => source,
            kept_chat::Ended::Waits => {
                *waits = kept_chat::waits_for(host, &agent);
                return Ok((Start::Queued { behind: None }, None));
            }
            kept_chat::Ended::GivenAway(why) => return Err(fail(why)),
        };
        if let super::model::PutBack::To(with) = &with
            && let Err(error) = kept_chat::reopen(host, &registry, &agent, &source, id, with)
        {
            return give_up(Some(&source), error);
        }
        let agent = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .agent(agent.id)?;
        dispatch_accepted(host, current(agent))?;
        host.execution().remember_reopened_run(id, REOPENED_KEPT);
        return Ok((Start::Sent { resumed: true }, None));
    }
    match provider {
        Some(Provider::Busy(target)) => {
            *waits = CHAT_AT_WORK;
            Ok((Start::Queued { behind: None }, target))
        }
        None | Some(Provider::Ready) => {
            if cut_off {
                host.execution().cut_run_goes_on(now());
                // It was opened again without this, as for a person to read.
                if let Err(error) = continuation::owe_chosen_mode(host, &agent) {
                    return give_up(hosted_chat(&agent), error);
                }
            }
            if new && let Some(chat) = hosted_chat(&agent) {
                continuation::begins_anew(host, chat.id);
            }
            dispatch_accepted(host, current(agent))?;
            Ok((Start::Sent { resumed: false }, None))
        }
        Some(Provider::Gone(_)) if goes_on_in.is_some() => {
            Err(fail("its conversation's process has stopped".into()))
        }
        Some(Provider::Gone(source)) => {
            // Its turn was completed after all: nothing to open it for.
            if cut_off {
                match settle_cut_turn(host, &registry, id, &source, CutTurn::MayGoOn) {
                    Ok(true) => {
                        host.execution().reopening_ended(agent.id);
                        return Ok((Start::Sent { resumed: false }, None));
                    }
                    Ok(false) => {}
                    Err(error) => {
                        if resumes && reopens_later(host, agent.id, id, &error) {
                            return Ok((Start::Queued { behind: None }, None));
                        }
                        return Err(fail(error));
                    }
                }
            }
            // Nothing was ever sent to it, so there is nothing to reopen.
            let unused = registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .forget_unused_conversation(&current(agent.clone()))?;
            if let Some(agent) = unused {
                within_lead(&agent)?;
                dispatch_accepted(host, current(agent))?;
                return Ok((Start::Sent { resumed: false }, None));
            }
            if cut_off {
                host.execution().cut_run_goes_on(now());
            }
            // A process this daemon never had left no settings with it.
            let unseen = !host
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .hosts_chat(source.id);
            // Before it opens, so that it has the mode from the start. Given
            // later, that would pass for the person's choice.
            let owes = cut_off || unseen;
            if owes {
                // What its last process changed to since counts.
                continuation::last_look(host, source.id);
            }
            let modes = host.services().owed_modes();
            let conversation = source.launch.session_id.clone();
            let conversation = conversation.unwrap_or_else(|| source.id.to_string());
            let kept = modes.kept(&conversation);
            let owed = if owes {
                continuation::owe_chosen_mode(host, &agent)
            } else {
                Ok(())
            };
            let given = modes.kept(&conversation);
            if let Err(error) =
                owed.and_then(|()| resume(host, &registry, &agent, &source).map(drop))
            {
                // It is owed no more than before, unless someone chose since.
                if owes
                    && kept != given
                    && modes.kept(&conversation) == given
                    && let Err(error) = owed_modes::owe(host, &conversation, kept.as_deref())
                {
                    tracing::warn!(chat = %source.id, %error, "cannot save which permission mode a conversation is owed");
                }
                if resumes && reopens_later(host, agent.id, id, &error) {
                    return Ok((Start::Queued { behind: None }, None));
                }
                return give_up(Some(&source), error);
            }
            let (agent, reopened) = {
                let store = registry.lock().unwrap_or_else(|p| p.into_inner());
                (store.agent(agent.id)?, store.agent_run(id)?)
            };
            // An interrupt can withdraw it while its conversation is opened.
            if reopened.state.is_terminal() {
                return Err(reopened
                    .result
                    .diagnostic
                    .unwrap_or_else(|| format!("{RUN_ENDED}{:?}", reopened.state)));
            }
            dispatch_accepted(host, current(agent))?;
            host.execution().remember_reopened_run(id, REOPENED_KEPT);
            Ok((Start::Sent { resumed: true }, None))
        }
    }
}

/// Starts each agent's next waiting prompt that its agent can now take.
/// Called by the mailbox courier whenever a conversation or a run changes,
/// outside any client request, so it takes the upgrade barrier itself, one
/// prompt at a time, except one `defers` holds back for now. Returns whether
/// one failed to start or waits for an agent slot, so the courier tries again
/// later rather than only at the next edge: a person can raise the limit, which
/// changes no run.
pub(super) fn start_queued(
    host: &SharedHost,
    mut defers: impl FnMut(&Accepted) -> bool,
) -> Result<bool, String> {
    let queued = registry(host)?
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .queued_agent_runs()?;
    let mut again = false;
    for accepted in queued {
        if defers(&accepted) {
            continue;
        }
        let Some(started) = mailbox::with_control(host, || start(host, &accepted)) else {
            break;
        };
        match started {
            Ok(Start::Queued { behind: None }) => {
                again |= registry(host)?
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .agent_run_waits_for_slot(accepted.run.id)?;
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(%error, run = %accepted.run.id, "cannot start a queued agent prompt");
                again = true;
            }
        }
    }
    Ok(again)
}

/// Whether the courier tries again to open the conversation of `agent` for
/// `run`, which the daemon goes on with, after `error`.
fn reopens_later(host: &SharedHost, agent: AgentId, run: RunId, error: &str) -> bool {
    let later = host.execution().reopening_failed(agent, run, now());
    if later {
        tracing::warn!(%error, %run, "cannot reopen a conversation yet; trying again later");
        mailbox::wake(host);
    }
    later
}

/// Reopens the conversation of an agent whose process ended, as its pane's
/// Resume would, and binds the agent to the reopened process. The reopened
/// conversation joins the agent's lineage, so its messages and channel stay.
fn resume(
    host: &SharedHost,
    registry: &SharedRegistry,
    agent: &Agent,
    source: &chat::Session,
) -> Result<chat::Session, String> {
    // The start below opens the agent's directory and runs the provider only
    // there. Asking first refuses a directory that changed before anything
    // about the conversation is prepared, and says why.
    working_directory::open_for_start(registry, agent)
        .map_err(|error| format!("Cannot reopen the agent's conversation: {error}"))?;
    #[cfg(test)]
    tests::before_reopening();
    let reopened = resume::reopen(host, source, resume::Basis::Prompt)
        .map_err(|error| format!("Cannot reopen the agent's conversation: {error}"))?;
    let session = reopened.session;
    let bound = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agent(agent.id)?
        .session
        .is_some_and(|bound| bound.id() == session.id);
    if !bound {
        // Nothing else asked for this process; leave nothing running.
        let _ = super::chat::process(
            host,
            EXECUTION_CLIENT,
            ClientRequest::ChatClose {
                chat_id: session.id,
            },
        );
        return Err("The reopened conversation did not take over the agent".into());
    }
    Ok(session)
}

/// What [`resume`] does for an agent's next prompt.
#[cfg(test)]
pub(in crate::host) fn reopen_for_prompt(
    host: &SharedHost,
    source: &chat::Session,
) -> Result<chat::Session, String> {
    resume::reopen(host, source, resume::Basis::Prompt).map(|reopened| reopened.session)
}

pub(super) enum ReopenParked {
    Reopened(TerminalId, chat::runtime::Handle),
    /// Another start or availability transition is in progress; retry later.
    Busy,
    /// This resting half cannot be reopened (for example, it has no open pane
    /// or no confirmed provider conversation).
    Unavailable,
}

pub(super) fn chat_activity_at(handle: &chat::runtime::Handle) -> Option<u64> {
    let latest = handle.latest();
    [handle.finished_at(), latest.finished_at, latest.started_at]
        .into_iter()
        .flatten()
        .max()
}

/// Restarts a parked provider for work addressed to its conversation, without
/// submitting a managed run. The caller can retry when the exact attachment
/// or the agent's start gate is already changing hands.
pub(super) fn reopen_parked(
    host: &SharedHost,
    id: TerminalId,
    expected: &chat::runtime::Handle,
) -> Result<Option<(TerminalId, chat::runtime::Handle)>, String> {
    match reopen_parked_status(host, id, expected)? {
        ReopenParked::Reopened(session, handle) => Ok(Some((session, handle))),
        ReopenParked::Busy | ReopenParked::Unavailable => Ok(None),
    }
}

pub(super) fn reopen_parked_status(
    host: &SharedHost,
    id: TerminalId,
    expected: &chat::runtime::Handle,
) -> Result<ReopenParked, String> {
    use super::chat::Availability;

    let registry = registry(host)?;
    let agent = {
        let store = registry.lock().unwrap_or_else(|p| p.into_inner());
        match store.agent_for_session(id)? {
            Some(agent) => Some(agent),
            None => store.lineage_agent(store.session_lineage(id)?.unwrap_or(Lineage(id)))?,
        }
    };
    let Some(agent) = agent else {
        return reopen_parked_pane(host, &registry, id, expected);
    };
    let gate = start_gate(host, agent.id);
    let Some(_start) = begin_start(&gate) else {
        return Ok(ReopenParked::Busy);
    };
    let store = registry.lock().unwrap_or_else(|p| p.into_inner());
    let agent = store.agent(agent.id)?;
    let Some(HostedSession::Chat(source)) = &agent.session else {
        return Err("The parked conversation no longer has a native agent".into());
    };
    if agent.closed {
        return Ok(ReopenParked::Unavailable);
    }
    if source.id != id {
        // A prompt may have reopened the exact conversation first. Queued
        // work can follow that successor, but not a different conversation.
        if source.launch.session_id != expected.confirmed_session_id()
            || !store.session_predecessors(source.id)?.contains(&id)
        {
            return Err("The parked conversation's agent now runs a different conversation".into());
        }
        drop(store);
        return Ok(match live_chat(host, source) {
            Some(handle) => ReopenParked::Reopened(source.id, handle),
            None => {
                let state = host.lock().unwrap_or_else(|p| p.into_inner());
                if state.chat_spawning.contains_key(&source.id)
                    || state.chat_availability(source.id) == Availability::Retiring
                {
                    ReopenParked::Busy
                } else {
                    // The agent has already moved to `source.id`; this older
                    // half is stale and should not block trying `source.id`.
                    ReopenParked::Unavailable
                }
            }
        });
    }
    drop(store);
    enum ParkedCheck {
        Parked,
        Running(chat::runtime::Handle),
        Busy,
        Unavailable,
    }
    let check = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        match state.chats.get(&id) {
            None => {
                if expected.provider_parked() {
                    ParkedCheck::Parked
                } else {
                    ParkedCheck::Unavailable
                }
            }
            Some(record) => match state.chat_availability(id) {
                Availability::Parked if record.handle().same_attachment(expected) => {
                    ParkedCheck::Parked
                }
                Availability::Parked | Availability::Retiring => ParkedCheck::Busy,
                Availability::Running => ParkedCheck::Running(record.handle()),
                Availability::Exited => ParkedCheck::Unavailable,
            },
        }
    };
    match check {
        ParkedCheck::Parked => {}
        ParkedCheck::Running(handle) => return Ok(ReopenParked::Reopened(id, handle)),
        ParkedCheck::Busy => return Ok(ReopenParked::Busy),
        ParkedCheck::Unavailable => return Ok(ReopenParked::Unavailable),
    }
    let successor = resume(host, &registry, &agent, source)?;
    if successor.id != id {
        super::state::forget_deliberate_close(host, id);
    }
    let handle = live_chat(host, &successor)
        .ok_or("The reopened conversation's provider is no longer running")?;
    Ok(ReopenParked::Reopened(successor.id, handle))
}

/// Courier work can address an ordinary pane by lineage after its provider
/// pauses. Keep the same saved pane claim that a window's next Send uses.
fn reopen_parked_pane(
    host: &SharedHost,
    registry: &SharedRegistry,
    id: TerminalId,
    expected: &chat::runtime::Handle,
) -> Result<ReopenParked, String> {
    let Some(thread) = expected.confirmed_session_id() else {
        return Ok(ReopenParked::Unavailable);
    };
    let (source, origin) = {
        let store = registry.lock().unwrap_or_else(|p| p.into_inner());
        let lineage = store.session_lineage(id)?.unwrap_or(Lineage(id));
        if store.lineage_agent(lineage)?.is_some() {
            return Ok(ReopenParked::Busy);
        }
        // A window can complete the resume while the courier was holding a
        // snapshot of the parked actor. Follow only an exact saved successor.
        for successor in store.lineage_succession(lineage)? {
            if successor != id
                && store.session_predecessors(successor)?.contains(&id)
                && let Some(pane) = store.chat_pane_descriptor(successor)?
                && pane.launch.session_id.as_ref() == Some(&thread)
                && let Some(handle) = live_chat(host, &pane)
            {
                return Ok(ReopenParked::Reopened(pane.id, handle));
            }
        }
        let Some(pane) = store.chat_pane_descriptor(id)? else {
            return Ok(ReopenParked::Unavailable);
        };
        let placement = store.chat_placement(id)?;
        let Some(&card) = placement.panes.iter().next() else {
            return Ok(ReopenParked::Unavailable);
        };
        let identity = store.pane_chat_start_view(card)?.identity;
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let Some(record) = state.chats.get(&id) else {
            return Ok(ReopenParked::Unavailable);
        };
        let source = record.current_session();
        if source.launch.session_id.as_ref() != Some(&thread)
            || pane.launch.session_id.as_ref() != Some(&thread)
            || !crate::agent_execution::same_chat_process(&source, &pane)
        {
            return Ok(ReopenParked::Unavailable);
        }
        match state.chat_availability(id) {
            super::chat::Availability::Running => {
                return Ok(ReopenParked::Reopened(id, record.handle()));
            }
            super::chat::Availability::Retiring => return Ok(ReopenParked::Busy),
            super::chat::Availability::Parked if record.handle().same_attachment(expected) => (
                source,
                crate::terminal_ipc::PaneResumeOrigin {
                    registry: identity,
                    card,
                    source: pane,
                },
            ),
            super::chat::Availability::Parked => return Ok(ReopenParked::Busy),
            super::chat::Availability::Exited => return Ok(ReopenParked::Unavailable),
        }
    };
    let successor = resume::reopen_ordinary_pane(host, &source, origin)?.session;
    let handle = live_chat(host, &successor)
        .ok_or("The reopened conversation's provider is no longer running")?;
    Ok(ReopenParked::Reopened(successor.id, handle))
}

/// Stops what the agent is doing so the prompt queued behind it goes next:
/// the run ahead, or a turn no run started. `by` sent the prompt, where
/// cagents knows who did.
fn interrupt_ahead(
    host: &SharedHost,
    agent: AgentId,
    follow_up: RunId,
    behind: Option<RunId>,
    target: FollowUpInterrupt,
    by: Option<chat::StopCause>,
) -> Result<(), Rejection> {
    let gate = agent_gate(host, agent);
    let mut dispatch = gate.lock().unwrap_or_else(|p| p.into_inner());
    let registry = registry(host).map_err(Rejection::Refused)?;
    let record = {
        let store = registry.lock().unwrap_or_else(|p| p.into_inner());
        // The courier may have dispatched this prompt before we took the
        // gate. The observed predecessor may also have finished on its own.
        let refused = Rejection::Refused;
        if !store.agent_run_is_queued(follow_up).map_err(refused)? {
            return Ok(());
        }
        if let Some(head) = behind
            && store.agent_run(head).map_err(refused)?.state.is_terminal()
        {
            return Ok(());
        }
        store.agent(agent).map_err(refused)?
    };
    let handle = match &record.session {
        Some(HostedSession::Chat(session)) => live_chat(host, session),
        _ => None,
    };
    match target {
        FollowUpInterrupt::Run(run) => {
            if withdraw_undelivered(host, &mut dispatch, Some(run)).map_err(Rejection::Refused)? {
                return Ok(());
            }
            // The follow-up takes over from the turn it interrupts, even one
            // a confirmed update stops too.
            let forgone =
                forgo_continuations(host, &registry, agent).map_err(Rejection::Refused)?;
            // A dispatcher that claimed the run to carry on the update's
            // stopped turn sends nothing now, so there is nothing to stop.
            let settled = || -> Result<bool, Rejection> {
                Ok(forgone.ended
                    || registry
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .agent_run_continuation_forgone(run)
                        .map_err(Rejection::Refused)?)
            };
            let Some(handle) = handle else {
                return if settled()? {
                    Ok(())
                } else {
                    if let Some(HostedSession::Chat(session)) = &record.session {
                        let state = host.lock().unwrap_or_else(|p| p.into_inner());
                        super::recovery_admission::admit_original(&state, session.id)
                            .map_err(|held| Rejection::Refused(held.message))?;
                    }
                    Err(Rejection::Refused(
                        "the agent's provider is not running".into(),
                    ))
                };
            };
            let chat = record.session.as_ref().map(HostedSession::id);
            let interrupted = super::unfinished::stopping(host, chat, &handle, || {
                handle.interrupt_run(run, by.clone())
            });
            match interrupted {
                Err(Rejection::Refused(error) | Rejection::Unacknowledged(error))
                    if error == chat::runtime::RUN_NO_LONGER_ACTIVE && settled()? =>
                {
                    Ok(())
                }
                interrupted => interrupted,
            }
        }
        FollowUpInterrupt::Interactive(turn) => match handle {
            Some(handle) => {
                let chat = record.session.as_ref().map(HostedSession::id);
                super::unfinished::stopping(host, chat, &handle, || {
                    handle.interrupt_interactive_turn(&turn, by.clone())
                })
            }
            None => Ok(()),
        },
        // Its turn can have ended while this decided.
        FollowUpInterrupt::Nothing(_)
            if behind.is_none() && handle.is_some_and(|handle| handle.is_idle()) =>
        {
            Ok(())
        }
        FollowUpInterrupt::Nothing(why) => Err(Rejection::Refused(why.into())),
    }
}

/// Checks that the daemon still carries on, for `accepted`, the turn a
/// confirmed update or a usage limit stopped. That needs the conversation that
/// had it, and is the daemon's to do only while nobody else decides what the
/// agent does: not once its owner interrupted it, a person took it over, or
/// for an automation, whose scheduler decides after an update.
fn continues_after_update(
    registry: &SharedRegistry,
    accepted: &Accepted,
) -> Result<(), (State, String)> {
    let failed = |message: String| (State::Failed, message);
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    if registry
        .agent_run_continuation_forgone(accepted.run.id)
        .map_err(failed)?
    {
        return Err((State::Cancelled, "its owner interrupted it".into()));
    }
    let reason = if !matches!(accepted.agent.session, Some(HostedSession::Chat(_))) {
        "its conversation is no longer open"
    } else if registry
        .agent_is_interactive(accepted.agent.id)
        .map_err(failed)?
    {
        "a person took this agent over"
    } else if matches!(accepted.agent.origin, Origin::Automation { .. })
        && registry
            .held_run_prompt(accepted.run.id)
            .map_err(failed)?
            .is_none()
    {
        "its automation decides what it does next"
    } else {
        return Ok(());
    };
    Err(failed(reason.into()))
}

/// The usage limit that stops `agent`'s live conversation, if one does and a
/// run given to it now wouldn't go on under another account.
fn usage_limit(
    host: &SharedHost,
    registry: &SharedRegistry,
    agent: crate::model::AgentId,
) -> Result<Option<crate::agent_execution::directory::UsageLimit>, String> {
    let agent = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agent(agent)?;
    let Some(HostedSession::Chat(session)) = &agent.session else {
        return Ok(None);
    };
    let Some((provider, handle)) = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .chats
        .get(&session.id)
        .filter(|record| !record.handle().is_completed())
        .map(|record| (record.session().launch.provider, record.handle()))
    else {
        return Ok(None);
    };
    let limit = current_chat_limit(host, provider, &handle);
    Ok(limit
        .filter(|_| !continuation::has_room_elsewhere(host, &agent))
        .map(|limit| follow_up_limit(provider, limit)))
}

/// `limit` as it bears on the next prompt. Where the account counts some
/// models apart, the agent may have been given one that still has quota, so
/// the limit's reset says nothing certain of that prompt.
fn follow_up_limit(
    provider: crate::agent::Provider,
    limit: crate::agent_execution::directory::UsageLimit,
) -> crate::agent_execution::directory::UsageLimit {
    crate::agent_execution::directory::UsageLimit {
        resets_at: limit
            .resets_at
            .filter(|_| !chat::failure::counts_models_apart(provider)),
        ..limit
    }
}

pub(super) fn current_chat_limit(
    host: &SharedHost,
    provider: crate::agent::Provider,
    handle: &chat::runtime::Handle,
) -> Option<crate::agent_execution::directory::UsageLimit> {
    let now = now();
    directory::chat_limit(
        provider,
        handle,
        || {
            account_info::Accounts::load(host, now)
                .and_then(|accounts| accounts.of(provider, handle))
        },
        now,
    )
}

/// Until when at most `accepted`, a prompt sent to an agent, waits for a turn
/// a usage limit stopped in its conversation to go on, such as one of a person
/// who took it over: begun first, the prompt would come instead of that turn.
/// `None` where nothing goes first, or it is `accepted` itself that goes on.
pub(super) fn stopped_turn_goes_first(
    host: &SharedHost,
    registry: &SharedRegistry,
    accepted: &Accepted,
    now: u64,
) -> Result<Option<u64>, String> {
    let run = accepted.run.id;
    let chat = {
        let store = registry.lock().unwrap_or_else(|p| p.into_inner());
        if store.agent_run_is_held(run)?
            || store.held_run_goes_on_in(run)?.is_some()
            || store.agent_run_resumes_after_update(run)?
            || store.agent_run_was_cut_off(run)?
        {
            return Ok(None);
        }
        match store.agent(accepted.agent.id)?.session {
            Some(HostedSession::Chat(session)) => session.id,
            _ => return Ok(None),
        }
    };
    continuation::goes_on_first(host, chat, now)
}

/// Whether a prompt for `agent`, whose provider is idle, stays unsent because
/// a usage limit stops its conversation until a known reset, and the refused
/// prompt would be lost. Where the daemon carries on what a limit stops, under
/// another account or once this one is back, the prompt goes at once, and an
/// automation's run is its scheduler's to follow. A limit of unknown end holds
/// nothing back, since a new turn is what shows whether it still holds.
fn waits_for_reset(
    host: &SharedHost,
    registry: &SharedRegistry,
    agent: &Agent,
) -> Result<bool, String> {
    if matches!(agent.origin, Origin::Automation { .. })
        || registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .carries_on_past_limits(agent)?
    {
        return Ok(false);
    }
    Ok(usage_limit(host, registry, agent.id)?.is_some_and(|limit| limit.resets_at.is_some()))
}

/// Accepts only an exact committed record. The once-only dispatch claim itself
/// commits before the worker can spawn a process or submit a provider prompt.
/// Schedulers call this after committing their atomic firing/acceptance row.
pub(super) fn dispatch_accepted(host: &SharedHost, accepted: Accepted) -> Result<(), String> {
    dispatch_accepted_from(host, accepted, None)
}

pub(super) fn dispatch_accepted_in_directory(
    host: &SharedHost,
    accepted: Accepted,
    directory: Arc<std::fs::File>,
) -> Result<(), String> {
    dispatch_accepted_from(host, accepted, Some(directory))
}

fn dispatch_accepted_from(
    host: &SharedHost,
    accepted: Accepted,
    directory: Option<Arc<std::fs::File>>,
) -> Result<(), String> {
    // One that waits for an agent slot is the courier's to start, which may
    // have begun to. Its account's reservation stays, for as long as one lasts.
    if accepted.run.result.diagnostic.as_deref() == Some(crate::agent_execution::WAITS_FOR_SLOT) {
        return Ok(());
    }
    let registry = registry(host)
        .inspect_err(|_| account_selection::release_run(host, accepted.run.id, false))?;
    let claim = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .claim_agent_dispatch_staged(&accepted, host.proof(), now());
    let Some(claim) =
        claim.inspect_err(|_| account_selection::release_run(host, accepted.run.id, false))?
    else {
        account_selection::release_run(host, accepted.run.id, false);
        let ended = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .agent_run(accepted.run.id)?
            .state
            .is_terminal();
        if ended {
            // Its scheduler has yet to let go of its agent.
            announce(host, &registry);
        }
        return Ok(());
    };
    if matches!(accepted.agent.origin, Origin::Automation { .. }) {
        // Acceptance can hide an earlier automatic pane. Send that view
        // revision before the worker can deliver a prompt to the reused actor.
        announce(host, &registry);
    }
    let worker = Arc::clone(host);
    let run = accepted.run.id;
    let spawn_expected = Some((claim.revision, Some(claim.claim_id)));
    std::thread::Builder::new()
        .name("agent-dispatch".into())
        .spawn(move || {
            let mut active_claim = Some(claim);
            let dispatched = dispatch_with_claim(&worker, &accepted, directory, &mut active_claim);
            // The conversation is hosted and counts for itself now, or it
            // never started.
            account_selection::release_run(&worker, run, dispatched.is_ok());
            if let Err((state, diagnostic)) = dispatched {
                let expected = Some((
                    accepted.run.revision,
                    active_claim.as_ref().map(|claim| claim.claim_id),
                ));
                fail_dispatch(&worker, &accepted, state, diagnostic, expected);
            }
        })
        .map_err(|error| {
            account_selection::release_run(host, run, false);
            // No worker exists, so no provider could have received this run.
            let message = format!("Cannot create the agent dispatch worker: {error}");
            if finish_failure_registry(
                &registry,
                run,
                State::Failed,
                message.clone(),
                spawn_expected,
            ) {
                announce(host, &registry);
            }
            message
        })?;
    Ok(())
}

/// Whether `spec` names Antigravity's bypass, which its launch takes as a
/// switch rather than a mode value.
fn launches_by_switch(spec: &crate::agent_execution::Spec) -> bool {
    spec.provider == crate::agent::Provider::Antigravity
        && spec.permission_mode.as_deref() == Some(crate::chat::ANTIGRAVITY_BYPASS)
}

/// The provider's own launch arguments for a new agent's settings, in the
/// spelling its native chat adapter translates. Each is applied before the
/// provider can receive a prompt, so the first turn already runs with it.
fn launch_options(spec: &crate::agent_execution::Spec) -> Vec<String> {
    use crate::agent::Provider;
    let mut arguments = Vec::new();
    if let Some(model) = &spec.model {
        arguments.extend(["--model".into(), model.clone()]);
    }
    // An ACP agent's terminal command line names its own modes, which the
    // spec names by what they mean.
    let acp = spec.provider.acp();
    // Antigravity's bypass is a switch the launch places, not a mode value,
    // and Claude Code's and Muse's read-only modes are the options that confine them.
    if spec.provider == Provider::Claude
        && spec.permission_mode.as_deref() == Some(crate::agent::claude::READ_ONLY)
    {
        arguments.extend(crate::agent::claude::READ_ONLY_OPTIONS.map(str::to_owned));
    } else if spec.provider == Provider::Muse
        && spec.permission_mode.as_deref() == Some(crate::agent::muse::READ_ONLY)
    {
        arguments.extend(crate::agent::muse::READ_ONLY_OPTIONS.map(str::to_owned));
    } else if let Some(mode) = spec
        .permission_mode
        .as_ref()
        .filter(|_| !launches_by_switch(spec))
    {
        let flag = match spec.provider {
            Provider::Claude => "--permission-mode",
            Provider::Omp => "--approval-mode",
            Provider::Codex => "--ask-for-approval",
            provider if provider.is_acp() => acp.map_or("--approval-mode", |acp| acp.mode_option),
            _ => "--approval-mode",
        };
        let mode = acp.map_or(mode.as_str(), |acp| acp.own_mode(mode));
        // A Codex mode may name its sandbox after its approval policy.
        let (mode, sandbox) = match spec.provider {
            Provider::Codex => crate::agent_execution::permission::codex_launch(mode),
            _ => (mode, None),
        };
        // The ACP adapter consumes this option even when the terminal
        // command would ordinarily leave its default implicit.
        arguments.extend([flag.into(), mode.to_owned()]);
        if let Some(sandbox) = sandbox {
            arguments.extend(["--sandbox".into(), sandbox.to_owned()]);
        }
    }
    if let Some(effort) = &spec.reasoning_effort {
        arguments.extend(match spec.provider {
            Provider::Claude => ["--effort".into(), effort.clone()],
            Provider::Omp => ["--thinking".into(), effort.clone()],
            provider if provider.is_acp() => [
                acp.map_or("--reasoning-effort", |acp| acp.effort_option)
                    .into(),
                effort.clone(),
            ],
            Provider::Codex => [
                "--config".into(),
                format!(
                    "{}={effort}",
                    crate::chat::protocol::codex::REASONING_EFFORT_KEY
                ),
            ],
            _ => ["--effort".into(), effort.clone()],
        });
    }
    arguments
}

/// The run whose dispatcher released the agent's gate to wait for its
/// provider to become ready. Its prompt stays undelivered until that
/// dispatcher reclaims it, so an interrupt in the meantime withdraws the run
/// instead of interrupting a turn the provider never started.
pub(in crate::host) struct Undelivered {
    run: RunId,
    /// Withdrawal releases daemon admission while keeping this startup claim
    /// for reconciliation until the dispatcher finishes waiting.
    admission: Option<OwnedShared>,
}

/// Clears a dispatcher's claim if readiness polling unwinds, so a panic cannot
/// leave reconciliation waiting on a dispatcher that no longer exists.
struct ClaimUnwind<'a> {
    gate: &'a Mutex<Option<Undelivered>>,
    run: RunId,
}

impl Drop for ClaimUnwind<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.gate
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take_if(|claim| claim.run == self.run);
        }
    }
}

/// Cancels the run whose dispatcher is still waiting for the provider, or only
/// `run` when given. The dispatcher finds its claim withdrawn and submits
/// nothing. Returns whether such a run existed, including one an earlier
/// interrupt already withdrew. Requires the agent's gate, whose value
/// `dispatch` is.
fn withdraw_undelivered(
    host: &SharedHost,
    dispatch: &mut Option<Undelivered>,
    run: Option<RunId>,
) -> Result<bool, String> {
    let Some(claim) = dispatch
        .as_mut()
        .filter(|claim| run.is_none_or(|run| claim.run == run))
    else {
        return Ok(false);
    };
    if claim.admission.is_some() {
        let registry = registry(host)?;
        let _admission = claim.admission.take();
        keep_cut_turn(host, &registry, claim.run);
        // A failed write still leaves the claim withdrawn: the dispatcher
        // then reports this cancellation and finish_failure retries it.
        if finish_failure_registry(
            &registry,
            claim.run,
            State::Cancelled,
            UNDELIVERED_CANCELLATION.into(),
            None,
        ) {
            announce(host, &registry);
        }
    }
    Ok(true)
}

const UNDELIVERED_CANCELLATION: &str = "Cancelled before the provider received the prompt";
const WITHDRAWN: &str = "Withdrawn by an interrupt before it was sent";
const REMOVED: &str = "The person removed it from the chat's queue before it was sent";
pub(super) const LEFT_THE_QUEUE: &str = "That message has left the queue, so it can't be removed.";

/// Drops `run`, which waits for `agent`, as the person asked from the chat's
/// queue. It never goes to the provider, and whoever gave it can see why: the
/// run says [`REMOVED`], and the sender of a message is told. An error says
/// why it can't be dropped.
pub(super) fn remove_waiting(
    host: &SharedHost,
    agent: &crate::agent_execution::Agent,
    run: RunId,
) -> Result<(), String> {
    let registry = registry(host)?;
    let gate = agent_gate(host, agent.id);
    let mut dispatch = gate.lock().unwrap_or_else(|p| p.into_inner());
    // Its dispatcher then finds the claim withdrawn, as after
    // `withdraw_undelivered`.
    let claim = dispatch
        .as_mut()
        .filter(|claim| claim.run == run && claim.admission.is_some());
    let agent_label = agent
        .name
        .clone()
        .unwrap_or_else(|| crate::agent_execution::mailbox::short(agent.id));
    let agent_session = agent
        .session
        .as_ref()
        .map(crate::agent_execution::HostedSession::id);
    let removed = {
        let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        match registry.drop_waiting_run(
            agent.id,
            run,
            claim.is_some(),
            REMOVED,
            &agent_label,
            agent.name.as_deref(),
            agent_session,
            now(),
        )? {
            Some(removed) => removed,
            None => {
                let sent = registry.agent_run(run).is_ok_and(|run| {
                    run.agent == agent.id
                        && (run.provider_key.is_some() || !run.state.is_terminal())
                });
                return Err(if sent {
                    "That message was already sent to the agent, so it can't be removed."
                } else {
                    LEFT_THE_QUEUE
                }
                .into());
            }
        }
    };
    if let Some(claim) = claim {
        claim.admission = None;
    }
    drop(dispatch);
    announce(host, &registry);
    if let Some(device) = removed.cross_device_reply {
        mailbox::wake_device_reply(host, &device);
    }
    // Something may have waited behind it.
    mailbox::wake(host);
    Ok(())
}

/// Waits, without the agent's gate, until a bound provider can take its
/// first prompt.
#[cfg(test)]
pub(in crate::host) fn await_provider_ready(
    handle: &chat::runtime::Handle,
) -> Result<(), (State, String)> {
    await_provider_ready_until(handle, Instant::now() + Duration::from_secs(30), || false)
}

fn await_provider_ready_until(
    handle: &chat::runtime::Handle,
    deadline: Instant,
    stopping: impl Fn() -> bool,
) -> Result<(), (State, String)> {
    let before = |message| (State::Failed, message);
    loop {
        if stopping() {
            return Err((State::Interrupted, SHUT_DOWN.into()));
        }
        // A retained snapshot is a helper RPC, and one call can miss its
        // deadline on a busy host while the helper stays healthy. Reading a
        // snapshot sends no prompt, so keep polling within the launch budget.
        // Stop at once when the attachment itself records a failure or exit.
        let snapshot = match provider_launch_snapshot(handle) {
            Ok(snapshot) => snapshot,
            Err(unconfirmed) => {
                if handle.failure().is_some() || handle.is_completed() || Instant::now() >= deadline
                {
                    return Err(unconfirmed);
                }
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
        };
        if snapshot.exited || handle.is_completed() {
            return Err(before(handle.failure().or(snapshot.error).unwrap_or_else(
                || "Provider exited before accepting the prompt".into(),
            )));
        }
        if snapshot.ready {
            if snapshot.busy || snapshot.waiting || !snapshot.requests.is_empty() {
                return Err(before(NOT_IDLE.into()));
            }
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(before(
                "Provider did not become ready before the launch deadline".into(),
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

const NOT_IDLE: &str = "The hosted provider is not idle; no additional prompt was submitted";
const PRIOR_RETAINED_HELPER_LOST: &str = "The surviving retained helper that held an unconfirmed prior send attempt is no longer available; inspect the conversation before sending more work.";

/// An unavailable remote snapshot proves neither provider exit nor safe retry.
fn provider_launch_snapshot(
    handle: &chat::runtime::Handle,
) -> Result<chat::Snapshot, (State, String)> {
    handle.snapshot(None).ok_or_else(|| (State::Interrupted,
        "The exact provider could not confirm startup; its ownership was preserved and the prompt was not resent".into()))
}

/// A definitive busy refusal leaves the run queued with its original ID and
/// position. An automation's run is its scheduler's to try again, unless it
/// already began and `resumes`.
fn requeue_busy(
    registry: &SharedRegistry,
    accepted: &Accepted,
    resumes: bool,
    claim: Option<&PreLaunchClaim>,
) -> Result<bool, String> {
    if matches!(accepted.agent.origin, Origin::Automation { .. }) && !resumes {
        return Ok(false);
    }
    registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .release_agent_dispatch_for_claim(accepted.run.id, claim)
}

/// Puts a run the daemon goes on with back in its queue after its reopened
/// conversation ended, or its helper did, before it was sent anything, unless
/// it was tried often enough. The process had nothing of the run, whose turn
/// began in an earlier one. One a shutdown cut short is the next daemon's to
/// try. A run stopped by a usage limit goes on only in the process it has, and
/// one that gave way to an interrupting prompt doesn't go on.
/// The caller wakes the courier once it lets go of the agent.
fn waits_to_reopen(
    host: &SharedHost,
    registry: &SharedRegistry,
    accepted: &Accepted,
    resumes: bool,
    error: &str,
    claim: Option<&PreLaunchClaim>,
) -> Result<bool, (State, String)> {
    let before = |message| (State::Failed, message);
    let run = accepted.run.id;
    if !resumes {
        return Ok(false);
    }
    {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        if registry
            .agent_run_continuation_forgone(run)
            .map_err(before)?
        {
            return Err((State::Cancelled, "its owner interrupted it".into()));
        }
        // What settles a lost helper can have put it back already, or ended it.
        if registry.agent_run(run).map_err(before)?.state.is_terminal() {
            return Ok(false);
        }
        if registry.agent_run_is_queued(run).map_err(before)? {
            return Ok(true);
        }
        if registry.held_run_goes_on_in(run).map_err(before)?.is_some() {
            return Ok(false);
        }
    }
    if error != SHUT_DOWN && !reopens_later(host, accepted.agent.id, run, error) {
        return Ok(false);
    }
    let queued_already = || {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        registry.agent_run_is_queued(run).map_err(before)
    };
    Ok(requeue_busy(registry, accepted, resumes, claim).map_err(before)? || queued_already()?)
}

/// If cached idle already covers the turn's end, its wake may have arrived
/// before the queue entry became visible. A retained cache can also lag the
/// actor's busy refusal, so cap retries while the two disagree.
fn wake_if_idle_after_requeue(host: &SharedHost, handle: &chat::runtime::Handle) {
    if handle.is_idle() {
        mailbox::retry_queued_dispatch(host);
    }
}

/// What a run carrying on the turn a cagents update stopped asks its
/// conversation, in place of its prompt.
pub(crate) use crate::chat::CONTINUE_AFTER_UPDATE;

/// The caller holds the agent gate. A deferred user takeover can precede its
/// policy write when the adopted source has already been rebound in SQLite.
fn automatic_dispatch_is_authorized(
    host: &SharedHost,
    registry: &SharedRegistry,
    accepted: &Accepted,
) -> Result<bool, String> {
    if !matches!(accepted.agent.origin, Origin::Automation { .. }) {
        return Ok(true);
    }
    #[cfg(target_os = "linux")]
    if let Some(HostedSession::Chat(source)) = &accepted.agent.session {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if ownership::deferred_use(&state, source.id)
            && state.chats.get(&source.id).is_some_and(|record| {
                crate::agent_execution::same_chat_process(&record.session(), source)
            })
        {
            return Ok(false);
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = host;
    registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agent_dispatch_is_authorized(accepted.agent.id, accepted.run.id)
}

#[cfg(test)]
fn dispatch(
    host: &SharedHost,
    accepted: &Accepted,
    directory: Option<Arc<std::fs::File>>,
) -> Result<(), (State, String)> {
    let mut staged_claim = None;
    dispatch_with_claim(host, accepted, directory, &mut staged_claim)
}

fn apply_confirmed_identity(session: &mut chat::Session, current: &chat::Session) {
    if session.launch.session_id.is_none() && chat::is_confirmed_identity_update(session, current) {
        session.launch.session_id = current.launch.session_id.clone();
        session.native_continuity = current.native_continuity.clone();
    }
}

fn dispatch_with_claim(
    host: &SharedHost,
    accepted: &Accepted,
    directory: Option<Arc<std::fs::File>>,
    staged_claim: &mut Option<PreLaunchClaim>,
) -> Result<(), (State, String)> {
    let before = |message| (State::Failed, message);
    let control = Arc::clone(host.control_gate());
    let admission = control.shared();
    super::client::ensure_control_open(host).map_err(|error| before(error.message))?;
    let gate = agent_gate(host, accepted.agent.id);
    let mut dispatch = gate.lock().unwrap_or_else(|p| p.into_inner());
    let registry = registry(host).map_err(before)?;
    let current = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .validate_agent_dispatch(accepted)
        .map_err(before)?;
    let current = Accepted {
        agent: current,
        run: accepted.run.clone(),
        created: accepted.created,
    };
    let accepted = &current;
    let (resumes, prior_attempt) = {
        let store = registry.lock().unwrap_or_else(|p| p.into_inner());
        let run = accepted.run.id;
        let resumes = store.agent_run_resumes_after_update(run).map_err(before)?;
        let prior_attempt = if resumes {
            None
        } else {
            store
                .retained_send_attempt(run)
                .map_err(|error| (State::Interrupted, error))?
        };
        (resumes, prior_attempt)
    };
    let before_or_interrupted = |message| {
        if prior_attempt.is_some() {
            (State::Interrupted, message)
        } else {
            before(message)
        }
    };
    // What asks the conversation to carry on, where the run does.
    let mut carry_on = if resumes {
        continues_after_update(&registry, accepted)?;
        let (past_limit, cut) = {
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            (
                registry.held_run_prompt(accepted.run.id).map_err(before)?,
                registry.agent_run_cut(accepted.run.id).map_err(before)?,
            )
        };
        Some(match (past_limit, cut) {
            // Says to whoever reads the conversation that nobody asked this.
            (Some(asked), Some(cut)) if asked == chat::CONTINUE_AFTER_CUT => {
                let calendar = crate::moment::Calendar::now();
                chat::continue_after_cut(&calendar.dated(calendar.at()), &cut)
            }
            (Some(asked), _) => asked,
            (None, _) => CONTINUE_AFTER_UPDATE.into(),
        })
    } else {
        None
    };
    let directory = working_directory::for_dispatch(&registry, &accepted.agent, directory)
        .map_err(before_or_interrupted)?;
    let context = Arc::new(chat::protocol::ExecutionContext::new(
        directory.as_ref().map(|opened| opened.directory.clone()),
    ));
    if !automatic_dispatch_is_authorized(host, &registry, accepted)
        .map_err(before_or_interrupted)?
    {
        return Err(before_or_interrupted(
            "Interactive work took ownership of this agent; automatic dispatch was cancelled"
                .into(),
        ));
    }
    let (request, mut attachments) = {
        let store = registry.lock().unwrap_or_else(|p| p.into_inner());
        let run = accepted.run.id;
        (
            store.agent_request(run).map_err(before_or_interrupted)?,
            store
                .agent_request_attachments(run)
                .map_err(before_or_interrupted)?,
        )
    };
    let (mut session, handle) = if let Some(HostedSession::Chat(current_session)) =
        &accepted.agent.session
    {
        let ended = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .agent_process_ended(accepted.agent.id)
            .map_err(before_or_interrupted)?;
        let running = if ended {
            Err(if resumes {
                "its conversation's process has stopped"
            } else {
                "This agent's process has stopped; reopen its conversation to resume it. The prompt was not sent"
            })
        } else {
            host.chat_presentation()
                .running_chat_for_process(current_session)
                // Its helper is gone, so it could take nothing.
                .filter(|(_, handle)| !handle.lost_helper())
                .ok_or("The exact hosted conversation is unavailable; its prompt was not resent")
        };
        match running {
            Ok((mut running_session, handle)) => {
                if let Some(attempt) = &prior_attempt
                    && handle.surviving_once_actor() != Some(attempt.actor_instance)
                {
                    return Err((State::Interrupted, PRIOR_RETAINED_HELPER_LOST.into()));
                }
                // The presentation stream can keep the unnamed launch alias
                // after the agent row learned its confirmed identity; carry
                // the current session forward for downstream dispatch work.
                apply_confirmed_identity(&mut running_session, current_session);
                (running_session, handle)
            }
            // A provider can end as soon as it is opened again.
            Err(error)
                if prior_attempt.is_none()
                    && waits_to_reopen(
                        host,
                        &registry,
                        accepted,
                        resumes,
                        error,
                        staged_claim.as_ref(),
                    )? =>
            {
                drop(dispatch);
                mailbox::wake(host);
                return Ok(());
            }
            Err(_) if prior_attempt.is_some() => {
                return Err((State::Interrupted, PRIOR_RETAINED_HELPER_LOST.into()));
            }
            Err(error) => return Err(before(error.into())),
        }
    } else {
        if prior_attempt.is_some() {
            return Err((State::Interrupted, PRIOR_RETAINED_HELPER_LOST.into()));
        }
        if accepted.agent.session.is_some() {
            return Err(before("Agent already has a hosted session".into()));
        }
        let spec = &accepted.agent.spec;
        let accounts = account_selection::AccountSelection::current(host).map_err(before)?;
        let account = accounts.select(spec).map_err(before)?;
        let mut session = chat::fresh_session(
            spec.provider,
            TerminalId::new(),
            spec.target.directory.clone(),
            &account,
        )
        .map_err(before)?;
        // A project's own account isn't recorded: every check reads that
        // choice anew, and versions that don't would take the agent for one
        // that may leave it.
        if accounts.may_route(Some(&spec.target.repository), spec.provider)
            && let Some(hold) = registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .agent_hold(&accepted.agent)
                .map_err(before)?
        {
            hold.record(&mut session.launch.recipe);
        }
        // Every launch of an agent started on a saved conversation resumes
        // it, a prompt after one that failed included.
        let saved = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .agent_saved_conversation(accepted.agent.id)
            .map_err(before)?;
        if let Some(saved) = saved {
            saved_conversation::require_transcript(&saved).map_err(before)?;
            session = saved_conversation::session(&session, &saved).map_err(before)?;
        }
        // Use each provider's existing launch policy before it can receive a
        // prompt. Post-start settings controls are unsupported by some adapters
        // and an asynchronous acknowledgement must not race the first turn.
        session
            .launch
            .recipe
            .arguments
            .extend(launch_options(&accepted.agent.spec));
        let instructions = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .agent_standing_instructions(accepted.agent.id)
            .map_err(before)?;
        if let Some(text) = instructions {
            // Its prompt relies on them, so it never starts without.
            let given = crate::chat::instructions::launch_arguments(spec.provider, &text)
                .ok_or_else(|| before("The agent can't be given its instructions".into()))?;
            session.launch.recipe.arguments.extend(given);
        }
        if launches_by_switch(&accepted.agent.spec) {
            chat::apply_native_permission_mode(
                &mut session.launch.recipe,
                accepted.agent.spec.provider,
                crate::chat::ANTIGRAVITY_BYPASS,
            );
        }
        // Antigravity takes its sandbox as a switch (#7872), which the
        // conversation's own recipe names from its first launch on.
        if accepted.agent.spec.provider == crate::agent::Provider::Antigravity {
            sandbox::keep_for(host, &registry, &accepted.agent, &mut session.launch.recipe)
                .map_err(before)?;
        }
        #[cfg(target_os = "linux")]
        super::chat::record_agent_search_path(&mut session.launch);
        #[cfg(target_os = "macos")]
        super::chat::record_agent_login_path(&mut session.launch).map_err(|e| before(e.message))?;
        let proof = host.proof().clone();
        let listeners = host.codex_listeners();
        listeners.claim(&mut session, &proof);
        session.proof = Some(proof);
        if let Some(active) = staged_claim.as_mut() {
            match registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .reserve_agent_launch_for_claim(
                    accepted.agent.id,
                    accepted.run.id,
                    active,
                    &HostedSession::Chat(session.clone()),
                )
                .map_err(before)?
            {
                ClaimCas::Applied => {}
                ClaimCas::Superseded => return Ok(()),
            }
        } else {
            registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .reserve_agent_launch(accepted.agent.id, &HostedSession::Chat(session.clone()))
                .map_err(before)?;
        }
        let intent = HostedSession::Chat(session.clone());
        let launch_fence = staged_claim
            .as_mut()
            .map(|active| super::chat::LaunchFence {
                agent: accepted.agent.id,
                run: accepted.run.id,
                claim: active,
            });
        let response = match super::chat::start_execution_fenced(
            host,
            EXECUTION_CLIENT,
            session,
            context.clone(),
            launch_fence,
        ) {
            Ok(response) => response,
            Err(super::chat::StartExecutionError::Superseded) => return Ok(()),
            Err(super::chat::StartExecutionError::Failed(error)) => {
                let cleanup = (!context.startup_cancel_requested()).then(|| {
                    super::chat::retained_actor::reconcile_startup_cleanup(host, &context)
                });
                if context.startup_cancel_requested() {
                    // Ordinary exit owns the exact cleanup wait and commits
                    // the launch-intent update once the helper settles.
                    host.execution_startups()
                        .insert(accepted.agent.id, (intent.clone(), context.clone()));
                    let expected = Some((
                        accepted.run.revision,
                        staged_claim.as_ref().map(|active| active.claim_id),
                    ));
                    finish_failure(
                        host,
                        accepted.run.id,
                        State::Interrupted,
                        error.message.clone(),
                        expected,
                    );
                    return Err((State::Interrupted, error.message));
                }
                // The retained owner joins startup or receives an explicit
                // helper teardown receipt. A timed-out caller is not proof.
                let cleanup =
                    cleanup.expect("a start without shutdown cancellation checks custody");
                if matches!(
                    cleanup,
                    Ok(chat::protocol::LaunchOutcome::NoProvider
                        | chat::protocol::LaunchOutcome::TeardownProved)
                ) {
                    if let HostedSession::Chat(session) = &intent
                        && let Err(error) = super::chat::retained_actor::release_ended_startups(
                            host, session, false,
                        )
                    {
                        // Resuming or closing it tries again.
                        tracing::warn!(agent = %accepted.agent.id, %error, "The failed start was not released");
                    }
                    let cleared = registry
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .clear_quiescent_agent_launch(accepted.agent.id, &intent);
                    match cleared {
                        Ok(()) => return Err(before(error.message)),
                        Err(clear) => {
                            host.execution_startups()
                                .insert(accepted.agent.id, (intent.clone(), context.clone()));
                            return Err((
                                State::Interrupted,
                                format!(
                                    "{}; cannot clear proved-quiescent launch intent: {clear}. Close the agent to retry the durable update.",
                                    error.message
                                ),
                            ));
                        }
                    }
                } else {
                    host.execution_startups()
                        .insert(accepted.agent.id, (intent.clone(), context.clone()));
                    return Err((
                        State::Interrupted,
                        format!(
                            "Provider startup did not establish confirmed ownership: {}; cleanup: {cleanup:?}. The exact cleanup owner is retained; close the agent to retry teardown. No prompt was resent.",
                            error.message
                        ),
                    ));
                }
            }
        };
        let ServerResponse::ChatAttached { session, .. } = response else {
            return Err((
                State::Interrupted,
                "Provider start returned an unexpected response".into(),
            ));
        };
        if let Some(opened) = &directory
            && let Err(error) = opened.started(&registry)
        {
            tracing::warn!(agent=%accepted.agent.id, %error, "The agent's directory was not recorded");
        }
        let handle = host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .chats
            .get(&session.id)
            .ok_or_else(|| {
                (
                    State::Interrupted,
                    "The new agent disappeared before attachment; its launch intent is retained"
                        .into(),
                )
            })?
            .handle()
            .clone();
        torture_fault::hit(torture_fault::AGENT_DISPATCH_AFTER_SPAWN_BEFORE_BIND);
        let binding = if let Some(active) = staged_claim.as_mut() {
            registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .bind_agent_for_claim(
                    accepted.agent.id,
                    accepted.run.id,
                    active,
                    HostedSession::Chat(session.clone()),
                )
        } else {
            registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .bind_agent(
                    accepted.agent.id,
                    None,
                    HostedSession::Chat(session.clone()),
                )
                .map(|_| ClaimCas::Applied)
        };
        match binding {
            Ok(ClaimCas::Applied) => {}
            Ok(ClaimCas::Superseded) => return Ok(()),
            Err(error) => {
                // Teardown is synchronous and uses the same exact actor retirement
                // path as UI close. A failed teardown retains the private launch
                // identity and interrupted capacity instead of losing ownership.
                match super::chat::process(
                    host,
                    EXECUTION_CLIENT,
                    ClientRequest::ChatClose {
                        chat_id: session.id,
                    },
                ) {
                    Ok(_) => {
                        return Err(before(format!(
                            "Cannot bind provider: {error}; provider teardown confirmed"
                        )));
                    }
                    Err(close) => {
                        return Err((
                            State::Interrupted,
                            format!(
                                "Cannot bind provider: {error}; teardown is unconfirmed: {}",
                                close.message
                            ),
                        ));
                    }
                }
            }
        }
        announce(host, &registry);
        // Startup may capture its reply before identity publication finishes.
        // Reconcile once more after binding, even if that confirmation's edge
        // was already consumed while the launch was private.
        if handle.actor_identity().is_some() {
            super::chat::retained_actor::wake(host, session.id);
        }
        (session, handle)
    };
    // A visible, bound startup may be closed or interrupted while a provider
    // is initializing. Reacquire and revalidate before the first external
    // prompt, rather than making those wait through the readiness deadline.
    *dispatch = Some(Undelivered {
        run: accepted.run.id,
        admission: Some(admission.retain(Arc::clone(&control))),
    });
    drop(admission);
    drop(dispatch);
    let ready = {
        let _unwind = ClaimUnwind {
            gate: &gate,
            run: accepted.run.id,
        };
        await_provider_ready_until(&handle, Instant::now() + Duration::from_secs(30), || {
            host.shutting_down()
        })
    };
    let mut dispatch = gate.lock().unwrap_or_else(|p| p.into_inner());
    let claim = dispatch.take_if(|claim| claim.run == accepted.run.id);
    // A new thread is named before it reports ready. Save that now, so an
    // agent no run update reaches again still keeps its conversation.
    let save_identity = || {
        save_confirmed_identity(
            host,
            &registry,
            &session,
            handle.confirmed_session_id(),
            handle.native_continuity(),
        );
    };
    let Some(_admission) = claim.and_then(|claim| claim.admission) else {
        drop(dispatch);
        // A withdrawn run can still learn its conversation ID after startup.
        // Wait for admission outside the agent gate before publishing it.
        if ready.is_ok()
            && let Some(_admission) = control.shared_or_exit()
            && super::client::ensure_control_open(host).is_ok()
        {
            let _dispatch = gate.lock().unwrap_or_else(|p| p.into_inner());
            save_identity();
        }
        return Err((State::Cancelled, UNDELIVERED_CANCELLATION.into()));
    };
    // A turn began after the run was judged startable, such as one a
    // background task woke. Nothing was sent, so the prompt waits again for
    // that turn to end.
    if let Err((_, error)) = &ready
        && error == NOT_IDLE
        && requeue_busy(&registry, accepted, resumes, staged_claim.as_ref())
            .map_err(before_or_interrupted)?
    {
        drop(dispatch);
        wake_if_idle_after_requeue(host, &handle);
        return Ok(());
    }
    if let Err((state, error)) = ready {
        if prior_attempt.is_some() {
            return Err((State::Interrupted, error));
        }
        if waits_to_reopen(
            host,
            &registry,
            accepted,
            resumes,
            &error,
            staged_claim.as_ref(),
        )? {
            drop(dispatch);
            mailbox::wake(host);
            return Ok(());
        }
        // Nothing was sent, whatever became of the process.
        let state = if resumes && error != SHUT_DOWN {
            State::Failed
        } else {
            state
        };
        return Err((state, error));
    }
    save_identity();
    let automatic_dispatch_permitted = automatic_dispatch_is_authorized(host, &registry, accepted)
        .map_err(before_or_interrupted)?;
    let current_agent = {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let current_agent = registry
            .agent(accepted.agent.id)
            .map_err(before_or_interrupted)?;
        if current_agent.closed
            || registry
                .agent_run(accepted.run.id)
                .map_err(before_or_interrupted)?
                != accepted.run
            || !automatic_dispatch_permitted
        {
            return Err(before_or_interrupted(
                "Execution ownership changed while the provider initialized".into(),
            ));
        }
        current_agent
    };
    if let Some(HostedSession::Chat(learned)) = &current_agent.session {
        apply_confirmed_identity(&mut session, learned);
    }
    if resumes {
        // No turn is under way, so the one it was cut off in is over, and
        // may have been completed by a process that outlived the daemon.
        match settle_cut_turn(host, &registry, accepted.run.id, &session, CutTurn::Over) {
            Ok(true) => {
                host.execution().reopening_ended(accepted.agent.id);
                return Ok(());
            }
            Ok(false) => {}
            Err(error) => {
                if waits_to_reopen(
                    host,
                    &registry,
                    accepted,
                    resumes,
                    &error,
                    staged_claim.as_ref(),
                )? {
                    drop(dispatch);
                    mailbox::wake(host);
                    return Ok(());
                }
                return Err(before(error));
            }
        }
        continues_after_update(&registry, accepted)?;
    }
    host.execution().reopening_ended(accepted.agent.id);
    if !host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .chats
        .get(&session.id)
        .is_some_and(|record| record.handle().same_actor(&handle))
    {
        return Err(before_or_interrupted(
            "The exact provider changed before prompt dispatch".into(),
        ));
    }
    if accepted.agent.spec.surface == Surface::Terminal
        && consoles::lacks(host, &registry, &accepted.agent, &session)
    {
        if let Some(active) = staged_claim.as_ref()
            && registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .validate_pre_send_claim(accepted.run.id, active)
                .map_err(before_or_interrupted)?
                == ClaimCas::Superseded
        {
            return Ok(());
        }
        let preserve_output = consoles::keeps_output(&registry, &accepted.agent, accepted.run.id)
            .map_err(before_or_interrupted)?;
        create_console(
            host,
            &registry,
            accepted.agent.id,
            &session,
            &handle,
            preserve_output,
        )
        .map_err(|error| match error.run_failure() {
            (_, message) if prior_attempt.is_some() => (State::Interrupted, message),
            other => other,
        })?;
    }
    // The provider reads paths as well as its own directory, so the path must
    // still name the directory when the prompt goes.
    context
        .verify_directory(&accepted.agent.spec.target.directory)
        .map_err(before_or_interrupted)?;
    if matches!(accepted.agent.origin, Origin::Automation { .. }) {
        // Live interactive work may survive removal; each scheduled prompt
        // still requires its explicitly selected account to be registered.
        selected_account(&accepted.agent.spec).map_err(before_or_interrupted)?;
        if let Err(error) =
            publish_automation_pane(host, &registry, accepted.agent.id, accepted.run.id)
        {
            tracing::warn!(run = %accepted.run.id, %error, "cannot show the automation's conversation");
        }
    }
    let put_back = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .run_puts_chat_back(&accepted.agent, accepted.run.id)
        .map_err(before_or_interrupted)?;
    if let Some(with) = &put_back {
        kept_chat::confirm(host, &registry, &accepted.agent, &session, &handle, with)
            .map_err(before_or_interrupted)?;
    }
    if request
        .idempotency_key
        .starts_with(super::model::command_runs::COMMAND_RUN_KEY)
        && matches!(request.destination, Destination::Existing(_))
    {
        let ceilings = registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .command_existing_ceilings(accepted.run.id)
            .map_err(before_or_interrupted)?;
        if let Some(ceilings) = ceilings {
            super::commands::check_recipient_mode(
                &ceilings,
                accepted.agent.spec.provider,
                handle.permission_mode().as_deref(),
            )
            .map_err(before_or_interrupted)?;
        }
    }
    if carry_on.is_none()
        && mailbox::run_stays_unsaid(host, &registry, &request, session.id)
            .map_err(before_or_interrupted)?
    {
        return Err((State::Cancelled, UNDELIVERED_CANCELLATION.into()));
    }
    let asks_again =
        carry_on.is_some() && lost_its_prompt(host, &registry, accepted.run.id, &session)?;
    // Written by cagents or another session, and shown as that.
    let framed_prompt = if carry_on.is_none() || asks_again {
        match owner_run_prompt(host, accepted, &request, &handle) {
            Ok(None) => permission_run_prompt(host, &registry, accepted, &request, &handle),
            prompt => prompt,
        }
        .map_err(before_or_interrupted)?
    } else {
        None
    };
    let request = if carry_on.is_none() && framed_prompt.is_none() {
        let sent = prompt_for_chat(host, &registry, accepted, request.prompt, &session);
        if !sent.whole {
            // The chat has the images too.
            attachments.clear();
        }
        Submit {
            prompt: sent.prompt,
            ..request
        }
    } else {
        request
    };
    // Once command submission begins an absent acknowledgement is ambiguous.
    // Only the adapter's exact correlated result may declare success.
    #[cfg(test)]
    tests::before_dispatch_input();
    super::client::ensure_control_open(host)
        .map_err(|error| (State::Interrupted, error.message))?;
    let run = accepted.run.id;
    let surviving_actor = handle.surviving_once_actor();
    let arm_actor = surviving_actor.filter(|_| {
        accepted.run.started_ms.is_none()
            && accepted.run.provider_key.is_none()
            && !resumes
            && !asks_again
    });
    let once_name = if let Some(actor_uuid) = arm_actor
        && let Some(active) = staged_claim.as_mut()
    {
        let once_name = match &prior_attempt {
            Some(attempt) if attempt.actor_instance == actor_uuid => attempt.once_name.clone(),
            Some(_) => {
                return Err((State::Interrupted, PRIOR_RETAINED_HELPER_LOST.into()));
            }
            None => super::chat::retained_actor::run_claim_name(run, active.claim_id),
        };
        if registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .arm_retained_send(run, active, actor_uuid, once_name.clone())
            .map_err(before_or_interrupted)?
            == ClaimCas::Superseded
        {
            return Ok(());
        }
        torture_fault::hit(torture_fault::AGENT_DISPATCH_AFTER_ARM_BEFORE_INPUT);
        Some(once_name)
    } else {
        if !asks_again && prior_attempt.is_some() {
            return Err((State::Interrupted, PRIOR_RETAINED_HELPER_LOST.into()));
        }
        let fresh_name = surviving_actor.map(|_| {
            let attempt_id = staged_claim
                .as_ref()
                .map_or_else(uuid::Uuid::new_v4, |active| active.claim_id);
            super::chat::retained_actor::run_claim_name(run, attempt_id)
        });
        if let Some(active) = staged_claim.as_ref() {
            if registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .commit_agent_send(run, active)
                .map_err(before_or_interrupted)?
                == ClaimCas::Superseded
            {
                return Ok(());
            }
            *staged_claim = None;
        }
        fresh_name
    };
    // What a message is given with; a prompt says it in its own words below.
    let again = if asks_again {
        registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .ask_agent_run_again(run)
            .map_err(before_or_interrupted)?;
        chat::GIVEN_AGAIN
    } else {
        ""
    };
    let has_once_name = once_name.is_some();
    // A run carrying on a stopped turn asks its conversation to go on: the
    // provider already has its prompt, or its message, unless the computer
    // went down before that was written out.
    let submission = if let Some(text) = carry_on.take_if(|_| !asks_again) {
        submit_work(Some(host), session.id, &handle, || {
            handle.command_for_run_once(
                run,
                Command::Prompt {
                    text,
                    attachments: Vec::new(),
                    mode: PromptMode::Send,
                },
                once_name,
            )
        })
    } else if request
        .idempotency_key
        .starts_with(crate::agent_execution::MESSAGE_RUN_KEY)
    {
        let late = mailbox::given_late(&registry, &request, now()) + again;
        mailbox::deliver_run_once(
            host,
            session.id,
            run,
            &handle,
            request.prompt,
            &late,
            once_name,
        )
    } else if let Some(prompt) = framed_prompt {
        mailbox::deliver_run_once(host, session.id, run, &handle, prompt, again, once_name)
    } else {
        if asks_again && !matches!(accepted.agent.origin, Origin::Automation { .. }) {
            // One that was only in memory went with the power. The provider
            // would refuse the prompt for it, and the run would be over. A
            // bot's are kept with it, so one of those that is gone should end
            // the run, as at any other start.
            attachments.retain(|attachment| {
                chat::attachment_assets::resolve(attachment).is_ok_and(|found| found.path.exists())
            });
        }
        let prompt = chat::naming_images(request.prompt, &attachments);
        let text = match &carry_on {
            Some(notice) => chat::ask_again(&prompt, notice),
            None => prompt,
        };
        submit_work(Some(host), session.id, &handle, || {
            handle.command_for_run_once(
                run,
                Command::Prompt {
                    text,
                    attachments,
                    mode: PromptMode::Send,
                },
                once_name,
            )
        })
    };
    // Whatever a person sets from here on is for after this run.
    let goes_on_as_defined = || {
        if put_back.is_some()
            && let Err(error) = registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .chat_goes_on_as_defined(run)
        {
            // The next run puts the chat back once more.
            tracing::warn!(%run, %error, "cannot save that an automation's chat was put back");
        }
    };
    if has_once_name
        && matches!(
            &submission,
            Err(Rejection::Refused(reason)) if reason == chat::runtime::ALREADY_TAKEN
        )
    {
        if let Some(active) = staged_claim.take()
            && let Err(error) = registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .commit_agent_send(run, &active)
        {
            tracing::warn!(
                %run,
                %error,
                "cannot clear sending_retained claim after helper reported already_taken"
            );
        }
        super::chat::retained_actor::wake(host, session.id);
        goes_on_as_defined();
        return Ok(());
    }
    if submission
        .as_ref()
        .is_err_and(|rejection| rejection.run_busy())
        && requeue_busy(&registry, accepted, resumes, staged_claim.as_ref())
            .map_err(before_or_interrupted)?
    {
        drop(dispatch);
        wake_if_idle_after_requeue(host, &handle);
        return Ok(());
    }
    submission.map_err(|rejection| match rejection {
        Rejection::Refused(error) => before_or_interrupted(error),
        Rejection::Unacknowledged(error) => (State::Interrupted, error),
    })?;
    goes_on_as_defined();
    if let Some(active) = staged_claim.take()
        && let Err(error) = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .commit_agent_send(run, &active)
    {
        tracing::warn!(
            %run,
            %error,
            "cannot clear sending_retained claim after prompt submission"
        );
    }
    Ok(())
}

/// Ends a run whose prompt wasn't sent, or may not have been, with all it did
/// before.
fn fail_dispatch(
    host: &SharedHost,
    accepted: &Accepted,
    state: State,
    diagnostic: String,
    expected: Option<(u64, Option<uuid::Uuid>)>,
) {
    let store = registry(host);
    if let Some((expected_rev, expected_claim)) = expected {
        let Ok(store) = &store else {
            tracing::warn!(
                run = %accepted.run.id,
                "cannot open registry to verify dispatch revision before settling failure"
            );
            return;
        };
        match store
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .run_matches_expected(accepted.run.id, expected_rev, expected_claim)
        {
            Ok(true) => {}
            Ok(false) => {
                tracing::debug!(
                    run = %accepted.run.id,
                    expected_rev,
                    "ignoring stale dispatch failure for superseded run"
                );
                return;
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    run = %accepted.run.id,
                    "cannot verify dispatch revision before settling failure"
                );
                return;
            }
        }
    }
    let turn = match state {
        // It was stopped, so its turn is not what settles it.
        State::Cancelled => CutTurn::Stopped,
        // It goes on with the next daemon.
        _ if diagnostic == SHUT_DOWN => CutTurn::MayGoOn,
        _ => CutTurn::Over,
    };
    if let Some(session) = hosted_chat(&accepted.agent)
        && let Ok(store) = &store
        && matches!(
            settle_cut_turn(host, store, accepted.run.id, session, turn),
            Ok(true)
        )
    {
        return;
    }
    match store {
        Ok(store)
            if finish_failure_registry(&store, accepted.run.id, state, diagnostic, expected) =>
        {
            announce(host, &store);
        }
        _ => super::automations::wake(host),
    }
}

/// Keeps what the turn `run` was cut off in said and used, before something
/// stops the run.
fn keep_cut_turn(host: &SharedHost, registry: &SharedRegistry, run: RunId) {
    let agent = {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        registry
            .agent_run(run)
            .and_then(|run| registry.agent(run.agent))
    };
    if let Ok(agent) = agent
        && let Some(session) = hosted_chat(&agent)
    {
        let _ = settle_cut_turn(host, registry, run, session, CutTurn::Stopped);
    }
}

/// As [`keep_cut_turn`], for the run `agent` waits to go on with, if any.
fn keep_cut_turn_of(host: &SharedHost, registry: &SharedRegistry, agent: AgentId) {
    let cut = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .uncounted_cut_run(agent);
    match cut {
        Ok(Some(run)) => keep_cut_turn(host, registry, run),
        Ok(None) => {}
        Err(error) => tracing::warn!(%agent, %error, "cannot find a run that was cut off"),
    }
}

/// Gives up carrying on what `agent` was stopped in, as whoever may stop it
/// does.
fn forgo_continuations(
    host: &SharedHost,
    registry: &SharedRegistry,
    agent: AgentId,
) -> Result<Forgone, String> {
    keep_cut_turn_of(host, registry, agent);
    let forgone = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .forgo_update_continuations(agent, now())?;
    if forgone.ended {
        announce(host, registry);
    }
    Ok(forgone)
}

fn hosted_chat(agent: &Agent) -> Option<&chat::Session> {
    match &agent.session {
        Some(HostedSession::Chat(session)) => Some(session),
        _ => None,
    }
}

/// What is known of the turn a run was cut off in.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CutTurn {
    /// A process that outlived the daemon may still be at it.
    MayGoOn,
    Over,
    /// Its run was stopped since.
    Stopped,
}

/// `chat`, or the pane's descriptor of it where only that names its
/// conversation: an agent's record keeps the one it launched, which may not.
fn named_chat<'a>(
    registry: &SharedRegistry,
    chat: &'a chat::Session,
) -> Result<Cow<'a, chat::Session>, String> {
    if chat.launch.session_id.is_some() {
        return Ok(Cow::Borrowed(chat));
    }
    let pane = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .chat_pane_descriptor(chat.id)?;
    Ok(pane
        .filter(|pane| crate::agent_execution::same_chat_process(pane, chat))
        .map_or(Cow::Borrowed(chat), Cow::Owned))
}

/// What `agent` said after `run`'s own turn was over, as its provider saved
/// it, before what the run says so far; see [`transcript::after_turn`]. It takes
/// a while for a long conversation, so the caller holds no lock on the registry.
pub(super) fn said_after(
    host: &SharedHost,
    registry: &SharedRegistry,
    agent: &Agent,
    run: &Run,
) -> Result<Option<String>, String> {
    let (Some(chat), Some(key)) = (hosted_chat(agent), run.provider_key.as_deref()) else {
        return Ok(None);
    };
    let chat = named_chat(registry, chat)?;
    transcript::after_turn(host, &chat, key, &run.result.text)
}

/// Reads the turn `run` was cut off in from the conversation its provider
/// saved, unless it was read before or the run wasn't cut off. Where the
/// provider ended it, as when its process outlived the daemon, the run ends
/// with its answer, or stopped, which this returns, instead of asking the agent
/// to look at finished work again. Otherwise what the turn said and used is
/// added to the run's result once it is over: no process is left to report it,
/// and the run's owner hears nothing more of it.
///
/// Where a Codex rollout can't be read, returns an error without marking the
/// turn counted, so callers retry once the rollout is readable instead of
/// duplicating a turn that may already have completed. Other providers'
/// transcripts never record turn completion, so a read error leaves the run to
/// go on without it.
fn settle_cut_turn(
    host: &SharedHost,
    registry: &SharedRegistry,
    run: RunId,
    chat: &chat::Session,
    turn: CutTurn,
) -> Result<bool, String> {
    let locked = || registry.lock().unwrap_or_else(|p| p.into_inner());
    let mut codex = chat.launch.provider == crate::agent::Provider::Codex;
    let settled = (|| {
        let uncounted = locked().uncounted_cut_turn(run)?;
        let Some(key) = uncounted else {
            return Ok(None);
        };
        codex |= key.starts_with("codex:");
        let chat = named_chat(registry, chat)?;
        // Read outside the registry: a long conversation takes a while.
        let Some(saved) = transcript::turn(host, &chat, &key)? else {
            return Ok(None);
        };
        if let Some(state) = saved.ended.filter(|_| turn != CutTurn::Stopped) {
            let ended = locked().finish_cut_turn(run, &key, state, saved.did, now())?;
            return Ok(ended.then(|| chat.into_owned()));
        }
        if turn != CutTurn::MayGoOn {
            locked().count_cut_turn(run, &key, saved.did)?;
        }
        Ok::<_, String>(None)
    })();
    match settled {
        Ok(ended) => {
            if let Some(chat) = &ended {
                if let Some(unfinished) = host.services().unfinished() {
                    unfinished.completed(host, chat);
                }
                announce(host, registry);
            }
            Ok(ended.is_some())
        }
        Err(error) if codex => {
            tracing::warn!(%run, %error, "cannot read what a run did before it was cut off");
            Err(error)
        }
        Err(error) => {
            tracing::warn!(%run, %error, "cannot read what a run did before it was cut off");
            Ok(false)
        }
    }
}

/// Whether the conversation in `chat` may be without the prompt of `run`,
/// which is to go on there. Its provider had it, but writes nothing out before
/// it goes on, so what it was asked last is gone where the computer went down
/// in the seconds after. A prompt it gets twice is better than none, so this
/// is so then unless the provider's file has it.
fn lost_its_prompt(
    host: &SharedHost,
    registry: &SharedRegistry,
    run: RunId,
    chat: &chat::Session,
) -> Result<bool, (State, String)> {
    let failed = |message: String| (State::Failed, message);
    let at_risk = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agent_run_prompt_at_risk(run, now())
        .map_err(failed)?;
    let Some(PromptAtRisk { key, went_down }) = at_risk else {
        return Ok(false);
    };
    let chat = named_chat(registry, chat).map_err(failed)?;
    // Read outside the registry, as a long conversation takes a while.
    Ok(match transcript::has_prompt(host, &chat, &key) {
        Ok(Some(has)) => !has,
        // Then only a computer that is known to have gone down can have lost it.
        Ok(None) => went_down,
        Err(error) => {
            tracing::warn!(%run, %error, "cannot tell whether a conversation still has its prompt");
            true
        }
    })
}

/// See [`prompt_for_chat`].
struct Sent {
    prompt: String,
    /// Whether it has the run's instructions, and so goes with their images.
    whole: bool,
}

/// What `chat` is sent for the run of `accepted`, whose whole prompt is
/// `prompt`. A chat that an automation goes on in and that has its instructions
/// is told only what is new. One that may not have them, whatever the reason,
/// gets them again, and hears it where they take the place of others.
fn prompt_for_chat(
    host: &SharedHost,
    registry: &SharedRegistry,
    accepted: &Accepted,
    prompt: String,
    chat: &chat::Session,
) -> Sent {
    let whole = |prompt| Sent {
        prompt,
        whole: true,
    };
    let Origin::Automation { id } = accepted.agent.origin else {
        return whole(prompt);
    };
    let run = accepted.run.id;
    let told = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .told_before(&accepted.agent, &accepted.run);
    let told = match told {
        Ok(Some(told)) => told,
        Ok(None) => return whole(prompt),
        Err(error) => {
            tracing::warn!(%run, %error, "cannot tell what an automation's chat was told before");
            return whole(prompt);
        }
    };
    // Read outside the registry, as a long conversation takes a while.
    let has = named_chat(registry, chat)
        .and_then(|chat| transcript::instructions(host, &chat, &told))
        .unwrap_or_else(|error| {
            tracing::debug!(%run, %error, "cannot read what an automation's chat was told before");
            transcript::Instructions::Unclear
        });
    let replaces = match has {
        transcript::Instructions::Same if !told.changed => {
            return Sent {
                prompt: chat::run_again::of(id, told.input.as_deref()),
                whole: false,
            };
        }
        transcript::Instructions::Others => true,
        _ => told.changed,
    };
    if replaces {
        let replacing = chat::run_again::replacing(&prompt);
        if replacing.len() <= crate::agent_execution::MAX_PROMPT_BYTES {
            return whole(replacing);
        }
    }
    whole(prompt)
}

/// The prompt of a run an agent session gave an agent it started, framed
/// as that session's message; `None` keeps the prompt as it came.
///
/// Which session asked was decided when the run was accepted, where the
/// caller is known, and kept in its key ([`owner_run_key`]), which a
/// sign-in retry of the agent's first task keeps too. Console input, a saved
/// command's run and the person's own tasks and follow-ups carry no session
/// and keep their words as they are. A conversation whose
/// helper predates the frame would show it whole, as the person's message,
/// so it is given the words alone, unless they are a linked computer's
/// session's: those are refused instead, before anything is sent.
///
/// [`owner_run_key`]: crate::agent_execution::owner_run_key
fn owner_run_prompt(
    host: &SharedHost,
    accepted: &Accepted,
    request: &Submit,
    handle: &chat::runtime::Handle,
) -> Result<Option<String>, String> {
    let Some(session) = crate::agent_execution::owner_run_session(&request.idempotency_key) else {
        return Ok(None);
    };
    let lineage = match accepted.agent.origin {
        Origin::Child { parent } => Some(parent),
        _ => None,
    };
    let linked = linked_owner(session, lineage);
    let frame = handle.task_frame();
    let framed = handle
        .accepts_owner_frames()
        .then(|| match linked {
            Some(linked) => mailbox::linked_run_prompt(host, linked, &request.prompt, frame),
            None => mailbox::owner_run_prompt(host, session, lineage, &request.prompt, frame),
        })
        .flatten();
    framed_or_bare(linked.is_some(), framed)
}

/// The prompt of a run that decides a permission request, shown as a message
/// from the session that asks. `None` for any other, and in a conversation whose
/// helper predates it, which is given the same words as an ordinary prompt.
fn permission_run_prompt(
    host: &SharedHost,
    registry: &SharedRegistry,
    accepted: &Accepted,
    request: &Submit,
    handle: &chat::runtime::Handle,
) -> Result<Option<String>, String> {
    let answers = matches!(accepted.agent.origin, Origin::Automation { .. })
        && handle.accepts_permission_frames()
        && registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .run_answers_prompt(accepted.run.id)?;
    if !answers || host.services().delivered_frames().is_none() {
        return Ok(None);
    }
    let seal = host.services().mailbox_seal();
    Ok(seal.and_then(|seal| seal.seal_permission_run(&request.prompt)))
}

/// The peer lineage of the linked computer's session that asked for a run
/// kept as `session`'s, of an agent `lineage` started: it stands for both, as
/// that session has no ID here.
fn linked_owner(session: TerminalId, lineage: Option<Lineage>) -> Option<Lineage> {
    lineage.filter(|lineage| lineage.0 == session && crate::device_trust::is_peer_lineage(*lineage))
}

/// Why a linked computer's prompt isn't given to a conversation that would
/// show it as the person's.
const UNFRAMED: &str = "This agent's chat can't show that the prompt came from another computer and would show it as the person's own, so it was not sent. Send it with `cagents send`, or try again once the chat has been reopened";

/// The prompt `framed` as its owner's, or `None` to give its words alone,
/// which a `linked` computer's never are.
fn framed_or_bare(linked: bool, framed: Option<String>) -> Result<Option<String>, String> {
    if linked && framed.is_none() {
        return Err(UNFRAMED.into());
    }
    Ok(framed)
}

/// Saves a daemon-hosted Codex or ACP conversation's provider-confirmed ID
/// to its agent and pane, including when no window shows it.
///
/// The thread is named only after its descriptor was bound, and without the
/// saved ID nothing can resume it once this actor is gone: a restart that does
/// not keep the provider, or an abandoned update, would otherwise leave the
/// agent and its pane pointing at no conversation. `hosted` is the actor this
/// daemon is running, so the bound descriptor is authenticated by being the
/// same process; only the ID and its native continuity change. Retained helpers
/// save theirs through the outcome broker under their census instead.
fn save_confirmed_identity(
    host: &SharedHost,
    registry: &SharedRegistry,
    hosted: &chat::Session,
    confirmed: Option<String>,
    continuity: chat::NativeContinuity,
) {
    // The store guard ends with this statement: `announce` takes the registry
    // lock and then the host lock.
    let learned = persist_confirmed_identity(
        &mut registry.lock().unwrap_or_else(|p| p.into_inner()),
        hosted,
        confirmed,
        continuity,
        IdentityPublication::Live,
    );
    match learned {
        Ok(true) => announce(host, registry),
        Ok(false) => {}
        Err(error) => tracing::warn!(
            %error,
            chat = %hosted.id,
            "cannot save the provider's confirmed conversation ID"
        ),
    }
}

pub(super) enum IdentityPublication {
    Live,
    Reopened,
}

pub(super) fn persist_confirmed_identity(
    store: &mut Registry,
    hosted: &chat::Session,
    confirmed: Option<String>,
    continuity: chat::NativeContinuity,
    publication: IdentityPublication,
) -> Result<bool, String> {
    let Some(confirmed) = confirmed else {
        return Ok(false);
    };
    if continuity.is_retained_actor()
        || !matches!(
            hosted.launch.provider,
            crate::agent::Provider::Codex
                | crate::agent::Provider::Antigravity
                | crate::agent::Provider::Muse
                | crate::agent::Provider::OpenCode
                | crate::agent::Provider::Vibe
        )
    {
        return Ok(false);
    }
    let Some(agent) = store.agent_for_session(hosted.id)? else {
        return Ok(false);
    };
    let Some(HostedSession::Chat(bound)) = agent.session.filter(|_| !agent.closed) else {
        return Ok(false);
    };
    if !crate::agent_execution::same_chat_process(&bound, hosted) {
        return Ok(false);
    }
    if let Some(saved) = bound.launch.session_id.as_deref() {
        // The agent learned it first: before its pane existed, or before a
        // window wrote the pane from an agent it read earlier. The pane is
        // what recovery reads once this actor is gone. Only the thread this
        // actor confirms is saved there.
        if saved != confirmed {
            return Ok(false);
        }
        return store.learn_saved_pane_identity(&bound);
    }
    // A late observation cannot revive an actor that a handoff or shutdown
    // already stopped. A verified reopen can replace that stopped binding.
    if matches!(publication, IdentityPublication::Live) && store.agent_process_ended(agent.id)? {
        return Ok(false);
    }
    let mut learned = bound.clone();
    learned.launch.session_id = Some(confirmed);
    learned.native_continuity = continuity;
    if !chat::is_first_stable_identity_update(&bound, &learned) {
        return Ok(false);
    }
    store.adopt_authenticated_agent_session(
        &[HostedSession::Chat(bound)],
        &HostedSession::Chat(learned),
    )
}

/// How a first prompt that a stopping daemon never sent ends.
const SHUT_DOWN: &str = "Daemon shutdown cancelled the first prompt";

fn finish_failure(
    host: &SharedHost,
    run: RunId,
    state: State,
    diagnostic: String,
    expected: Option<(u64, Option<uuid::Uuid>)>,
) {
    match registry(host) {
        Ok(registry) if finish_failure_registry(&registry, run, state, diagnostic, expected) => {
            announce(host, &registry);
        }
        _ => super::automations::wake(host),
    }
}

/// Returns whether this call recorded the failure, so the caller announces
/// only a real transition rather than a run that had already settled. A run of
/// an automation that failed unsent is its scheduler's to try again instead.
fn finish_failure_registry(
    registry: &SharedRegistry,
    run: RunId,
    state: State,
    diagnostic: String,
    expected: Option<(u64, Option<uuid::Uuid>)>,
) -> bool {
    let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    let result = registry.agent_run(run).and_then(|current| {
        if current.state.is_terminal() {
            return Ok(false);
        }
        if let Some((expected_rev, expected_claim)) = expected
            && (current.revision != expected_rev
                || !registry.run_matches_expected(run, expected_rev, expected_claim)?)
        {
            tracing::debug!(
                %run,
                expected_rev,
                actual_rev = current.revision,
                "ignoring stale dispatch failure for superseded run"
            );
            return Ok(false);
        }
        // Every failure of a run still accepted precedes its prompt.
        let unsent = state == State::Failed || diagnostic == SHUT_DOWN;
        if unsent
            && registry.take_back_unsent_automation_run(
                &current,
                unsent_cause(&diagnostic),
                expected,
            )?
        {
            return Ok(true);
        }
        let expected_revision = expected.map_or(current.revision, |(rev, _)| rev);
        registry.update_agent_run(
            run,
            expected_revision,
            Update::Finished {
                state,
                result: crate::agent_execution::ResultSummary {
                    diagnostic: Some(diagnostic),
                    ..Default::default()
                },
            },
            now(),
        )?;
        Ok(true)
    });
    result.unwrap_or_else(|error| {
        tracing::error!(%error, %run, "cannot persist failed agent dispatch");
        false
    })
}

/// Why a run that is tried again did not start, for the person who reads its
/// firing.
fn unsent_cause(diagnostic: &str) -> &str {
    match diagnostic {
        NOT_IDLE => CHAT_AT_WORK,
        SHUT_DOWN => "cagents was closed before it could start.",
        diagnostic => diagnostic,
    }
}

/// Fails a run of an automation that could not start however often it was
/// tried, for `why`. Its prompt was never sent.
pub(super) fn give_up_unsent(host: &SharedHost, run: &Run, why: String) -> Result<(), String> {
    let registry = registry(host)?;
    registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .update_agent_run(
            run.id,
            run.revision,
            Update::Finished {
                state: State::Failed,
                result: crate::agent_execution::ResultSummary {
                    diagnostic: Some(why),
                    ..Default::default()
                },
            },
            now(),
        )?;
    announce(host, &registry);
    Ok(())
}

/// The refusal of a caller reading the status of another owner's agent. Its
/// conversation is readable without owning it, so the refusal says how.
fn unowned_status(agent: AgentId) -> String {
    format!(
        "This caller does not own the agent, so it can't read its status. `cagents transcript {agent}` reads its conversation"
    )
}

pub(super) fn status(
    host: &SharedHost,
    authority: &Authority,
    id: AgentId,
) -> Result<(Agent, Run), String> {
    let origin = origin(host, authority)?;
    let registry = registry(host)?;
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    let agent = registry.agent(id)?;
    if agent.origin != origin {
        return Err(unowned_status(id));
    }
    let run = registry.standing_agent_run(id)?;
    Ok((agent, run))
}

/// Who asks how an agent stands, answers what it asks, stops it or closes it.
struct Answerer {
    origin: Origin,
    /// The person, from outside cagents or in a shell they opened in it.
    person: bool,
    /// A session on this computer with Full approvals. It may do to any agent
    /// what the person may, as itself: the agent stays its owner's.
    full: bool,
    /// A linked computer's session, which reaches only its own agents.
    linked: bool,
    /// The caller's session here, if it has one.
    session: Option<TerminalId>,
}

impl Answerer {
    fn of(host: &SharedHost, authority: &Authority) -> Result<Self, String> {
        let (origin, session) = caller(host, authority)?;
        let person = origin == Origin::User
            || session.is_some_and(|session| presenter::person_in(authority, session));
        Ok(Self {
            session,
            origin,
            person,
            // One whose approvals can't be read reaches its own agents.
            full: terminals::full_agent(host, authority).unwrap_or(false),
            linked: super::device_trust::is_peer_capability(authority),
        })
    }

    /// Whether every agent is the caller's to act on, whoever started it. A
    /// window offers the person the same.
    fn reaches_any(&self) -> bool {
        self.person || self.full
    }

    /// An agent's owner may, and whoever may act on any.
    fn may_answer(&self, agent: &Agent) -> bool {
        self.reaches_any() || agent.origin == self.origin
    }

    /// The lineage of an agent acting on one it doesn't own, which is told to
    /// that one's owner and logged.
    fn stranger_to(&self, agent: &Agent) -> Option<Lineage> {
        match self.origin {
            Origin::Child { parent }
                if self.full && !self.person && agent.origin != self.origin =>
            {
                Some(parent)
            }
            _ => None,
        }
    }

    /// Who the turn the caller stops says stopped it: the person, or the
    /// session that asked, by the name its tab has.
    fn stop_cause(&self, host: &SharedHost) -> chat::StopCause {
        stop_cause(
            &self.origin,
            self.person,
            self.linked,
            self.session,
            |session| mailbox::session_name(host, session),
            |lineage| super::device_trust::computer_of(host, lineage),
        )
    }

    /// `said`, with what a session whose approvals are limited can do instead.
    fn refusal(&self, said: &str) -> String {
        if self.linked {
            return said.to_owned();
        }
        format!(
            "{said}. This session's approvals are limited, so it acts only on agents it started. Message the agent with `cagents send`, or ask the person or an agent with Full approvals to answer, stop or close it"
        )
    }
}

/// Who a stop that `origin` asks for is by. `person` is the person, from
/// outside cagents or in a shell they opened; otherwise it is the agent in
/// `session`, by the name `session_name` reads, or the `linked` computer's
/// agent of the lineage `origin` names, on the computer `computer` names.
fn stop_cause(
    origin: &Origin,
    person: bool,
    linked: bool,
    session: Option<TerminalId>,
    session_name: impl FnOnce(TerminalId) -> Option<String>,
    computer: impl FnOnce(Lineage) -> String,
) -> chat::StopCause {
    if person {
        return chat::StopCause::Person;
    }
    let name = match (origin, session) {
        (Origin::Child { parent }, None) if linked => {
            Some(format!("An agent on {}", computer(*parent)))
        }
        (_, Some(session)) => session_name(session),
        (Origin::Child { .. }, None) => None,
        // A saved command the person ran in the browser.
        (Origin::User | Origin::Browser, None) => return chat::StopCause::Person,
        (Origin::Automation { .. }, None) => return chat::StopCause::Cagents,
    };
    chat::StopCause::agent(name.as_deref().unwrap_or_default())
}

/// [`status`], also for whoever may read an agent they didn't start.
fn answerable_status(
    host: &SharedHost,
    authority: &Authority,
    id: AgentId,
) -> Result<(Agent, Run), String> {
    let answerer = Answerer::of(host, authority)?;
    let registry = registry(host)?;
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    let agent = registry.agent(id)?;
    if !answerer.may_answer(&agent) {
        return Err(answerer.refusal(&unowned_status(id)));
    }
    let run = registry.standing_agent_run(id)?;
    Ok((agent, run))
}

/// The live conversation whose session ID stands in for an agent's `id`: a
/// chat no agent record is of, such as one the person started. Whoever may
/// act on any agent may on these too.
fn plain_chat(
    host: &SharedHost,
    authority: &Authority,
    id: AgentId,
) -> Result<Option<(chat::Session, chat::runtime::Handle)>, String> {
    let chat = TerminalId::from_uuid(id.as_uuid());
    let Some(found) = host.chat_presentation().non_completed_chat(chat) else {
        return Ok(None);
    };
    if !Answerer::of(host, authority)?.reaches_any() {
        return Ok(None);
    }
    let agent = registry(host)?
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agent_for_session(chat)?;
    Ok(agent.is_none().then_some(found))
}

/// Tells the owner of `runs` that `by`, an agent that doesn't own them, is
/// stopping them, or with `None` that it was refused.
fn note_stopped_by(host: &SharedHost, runs: &[RunId], by: Option<Lineage>) {
    let noted = registry(host).and_then(|registry| {
        let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        runs.iter()
            .try_for_each(|run| registry.note_run_stopped_by(*run, by))
    });
    if let Err(error) = noted {
        tracing::warn!(%error, "cannot note which agent stopped another's run");
    }
}

/// Tells whoever reads an interrupted `run` that a person took its agent over
/// since, ahead of why it ended.
fn note_takeover(registry: &Registry, run: &mut Run) -> Result<(), String> {
    use crate::agent_execution::TAKEN_OVER_AFTER_INTERRUPTION;
    if run.state == State::Interrupted && registry.agent_is_interactive(run.agent)? {
        let ended = run.result.diagnostic.take();
        run.result.diagnostic = Some(ended.map_or_else(
            || TAKEN_OVER_AFTER_INTERRUPTION.into(),
            |ended| format!("{TAKEN_OVER_AFTER_INTERRUPTION}\n{ended}"),
        ));
    }
    Ok(())
}

/// Tells whoever reads an unfinished `run` that it was cut off and cagents has
/// it go on by itself, or that it waits for a newer version of cagents. One
/// that ended says in its result that it was cut off.
fn note_cut(registry: &Registry, run: &mut Run) -> Result<(), String> {
    let said = if run.state == State::Accepted && registry.agent_run_waits_for_newer(run.id)? {
        Some(WAITS_FOR_NEWER.into())
    } else {
        registry
            .agent_run_cut(run.id)?
            .map(|cut| cut.said(&crate::moment::Calendar::now()))
    };
    if let Some(said) = said {
        run.result.diagnostic = Some(match run.result.diagnostic.take() {
            Some(other) => format!("{other}\n{said}"),
            None => said,
        });
    }
    Ok(())
}

/// Tells whoever reads an accepted `run` why it (or the held run ahead of it)
/// is waiting.
fn note_wait(registry: &Registry, run: &mut Run) -> Result<(), String> {
    if run
        .result
        .diagnostic
        .as_deref()
        .is_some_and(|said| said.contains(WAITS_FOR_NEWER))
    {
        return Ok(());
    }
    if let Some(said) = registry.agent_run_wait_diagnostic(run)? {
        run.result.diagnostic = Some(match run.result.diagnostic.take() {
            Some(other) => format!("{other}\n{said}"),
            None => said,
        });
    }
    Ok(())
}

/// A live parent turn can be working ahead of the standing run. Preserve
/// a blocking interruption so an owner can still resolve it.
pub(super) fn agent_state(host: &SharedHost, agent: &Agent, recorded: State) -> State {
    if !agent.closed
        && recorded != State::Interrupted
        && let Some(HostedSession::Chat(session)) = &agent.session
        && let Some(state) = live_chat(host, session).and_then(|handle| handle.parent_activity())
    {
        return state;
    }
    recorded
}

pub(super) fn now() -> u64 {
    chat::now_ms().unwrap_or(0)
}

pub(super) fn publish_automation_pane(
    host: &SharedHost,
    registry: &SharedRegistry,
    agent: AgentId,
    run: RunId,
) -> Result<(), String> {
    let removed = {
        let mut store = registry.lock().unwrap_or_else(|p| p.into_inner());
        let Some(previous) = store.publish_automation_dispatch(agent, run)? else {
            return Ok(());
        };
        // Hold the same store guard as an explicit Open while detaching the
        // old records. The workspace change has committed and no History
        // open can have re-published one of these sources yet.
        super::chat::detach_stopped_automation_chats(host, &previous)
    };
    drop(removed);
    announce(host, registry);
    Ok(())
}

pub(super) fn wake_slot_waiters(host: &SharedHost) {
    super::automations::wake(host);
    mailbox::wake(host);
}

/// Records that the provider process of `session` has exited or been retired,
/// freeing any concurrency slot held by an unacknowledged interruption on that
/// exact process without recording full attachment teardown (`process_end`).
pub(in crate::host) fn note_interrupted_provider_ended(host: &SharedHost, session: &chat::Session) {
    let Ok(registry) = registry(host) else {
        return;
    };
    let freed = match registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .note_interrupted_process_gone(&HostedSession::Chat(session.clone()))
    {
        Ok(freed) => freed,
        Err(error) => {
            tracing::warn!(
                chat = %session.id,
                %error,
                "cannot record that an interrupted agent's provider ended"
            );
            return;
        }
    };
    if freed {
        wake_slot_waiters(host);
    }
}

pub(super) fn announce(host: &SharedHost, registry: &SharedRegistry) {
    // Retain the connection mutex through delivery: an announcer that follows
    // this drain cannot overtake its scope revisions on the watcher socket.
    let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    match registry.execution_delta() {
        Ok((sequence, effects)) if !effects.is_empty() => {
            host.announce_model_edit(
                EXECUTION_CLIENT,
                sequence,
                &crate::workspace_model::ModelEdit::AgentsChanged,
                &effects,
            );
        }
        Ok(_) => {}
        Err(error) => tracing::error!(%error, "cannot publish agent execution changes"),
    }
    drop(registry);
    super::unfinished::runs_changed(host);
    super::automations::wake(host);
    // A run that ended may let the prompt waiting behind it start.
    mailbox::wake(host);
    continuation::give_up_undecided(host);
}

pub(super) fn retired(host: &SharedHost, session: &chat::Session) -> Result<(), String> {
    let adoption = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .idle_adoptions
        .remove(&session.id);
    if adoption.is_some_and(|work| work.is_idle()) {
        return stopped(host, session);
    }
    // Normal interactive sessions still work without the optional registry.
    let Ok(registry) = registry(host) else {
        return Ok(());
    };
    // Closing cancels the run that waits to go on, too.
    let agent = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agent_for_session(session.id)?;
    if let Some(agent) = agent {
        keep_cut_turn_of(host, &registry, agent.id);
    }
    let changed = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .retire_agent_process(&HostedSession::Chat(session.clone()), now())?;
    if changed {
        announce(host, &registry);
    }
    Ok(())
}

/// Daemon shutdown stopped this exact provider after confirmed teardown. Its
/// authority and unfinished runs end, but the agent keeps its pane, placement
/// and channel so the conversation resumes in place after restart.
pub(super) fn stopped(host: &SharedHost, session: &chat::Session) -> Result<(), String> {
    let completed_instance = host
        .chat_presentation()
        .completed_execution_instance_for_process(session);
    if let Some(instance) = completed_instance {
        flush_observations(host, session.id, instance)?;
    }
    let Ok(registry) = registry(host) else {
        return Ok(());
    };
    let changed = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .stop_agent_process(&HostedSession::Chat(session.clone()), now())?;
    if changed {
        announce(host, &registry);
    }
    Ok(())
}

/// The helper that ran this exact provider died while this daemon kept
/// running, and nothing of either is left. What its agent was doing goes on
/// once the conversation is open again, as after a daemon that was lost, or
/// ends without word of its outcome. The rest is as for [`stopped`].
pub(super) fn lost(host: &SharedHost, session: &chat::Session) -> Result<(), String> {
    let instance = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        state
            .chats
            .get(&session.id)
            .map(|record| record.execution_instance())
    };
    // What the provider reported before it died still counts.
    if let Some(instance) = instance {
        flush_observations(host, session.id, instance)?;
    }
    if let Ok(registry) = registry(host) {
        registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .settle_lost_agent_runs(&HostedSession::Chat(session.clone()), now())?;
    }
    stopped(host, session)
}

/// Whether `chat` was given work, before its conversation was reserved, that
/// its exact attachment has yet to take or to settle.
pub(super) fn has_work_under_way(
    host: &SharedHost,
    chat: TerminalId,
    instance: uuid::Uuid,
) -> Result<bool, String> {
    if host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .chat_work_instances
        .get(&chat)
        .is_some_and(|(attached, work)| *attached == instance && work.has_pending())
    {
        return Ok(true);
    }
    // A run that just ended counts until its outcome is stored.
    flush_observations(host, chat, instance)?;
    // Normal interactive sessions still work without the optional registry.
    let Ok(registry) = registry(host) else {
        return Ok(false);
    };
    let Some(agent) = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agent_for_session(chat)?
    else {
        return Ok(false);
    };
    // A start that found the conversation available claims its prompt under
    // this gate. Every later one finds it reserved and leaves its prompt
    // waiting.
    let starts = start_gate(host, agent.id);
    let _starts = starts.lock().unwrap_or_else(|p| p.into_inner());
    registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agent_has_unsettled_work(agent.id)
}

#[derive(Default)]
struct WorkState {
    pending: usize,
    accepted: bool,
}

#[derive(Default, Clone)]
pub(super) struct ChatWork(Arc<Mutex<WorkState>>);

impl ChatWork {
    pub(super) fn has_pending(&self) -> bool {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).pending != 0
    }

    pub(super) fn is_idle(&self) -> bool {
        let state = self.0.lock().unwrap_or_else(|p| p.into_inner());
        // A close may beat the dispatcher's receipt. Until the attempt
        // reports a refusal, the actor might already have taken the work.
        !state.accepted && state.pending == 0
    }
}

impl HostState {
    pub(super) fn chat_work(&mut self, chat: TerminalId, instance: uuid::Uuid) -> ChatWork {
        let entry = self
            .chat_work_instances
            .entry(chat)
            .or_insert_with(|| (instance, ChatWork::default()));
        if entry.0 != instance {
            *entry = (instance, ChatWork::default());
        }
        entry.1.clone()
    }
}

#[derive(Default)]
pub(super) struct WorkAttempt(Option<ChatWork>);

impl WorkAttempt {
    pub(super) fn finish(mut self, accepted: bool) {
        self.settle(accepted);
    }

    fn settle(&mut self, accepted: bool) {
        if let Some(work) = self.0.take() {
            let mut work = work.0.lock().unwrap_or_else(|p| p.into_inner());
            work.pending -= 1;
            work.accepted |= accepted;
        }
    }
}

impl Drop for WorkAttempt {
    fn drop(&mut self) {
        // Losing the dispatch outcome cannot prove that nothing was sent.
        self.settle(true);
    }
}

/// Track submissions on the exact attachment even before a managed agent is
/// bound to it. Callers settle a known refusal without leaving work behind.
pub(super) fn begin_work(
    host: &SharedHost,
    chat: TerminalId,
    handle: &chat::runtime::Handle,
) -> WorkAttempt {
    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
    begin_work_locked(&mut state, chat, handle).unwrap_or_default()
}

/// How long new work waits for a conversation that is pausing or changing
/// accounts.
const SETTLING: Duration = Duration::from_secs(6);
/// Why an answer that waited isn't sent.
const ANSWER_RIGHTS_CHANGED: &str =
    "Not sent. This session's permissions changed while the answer waited. Answer again.";
/// Why a conversation between two accounts takes no message yet.
const CHANGING_ACCOUNTS: &str = "The conversation is changing accounts. Send again once it has.";
/// Why a conversation that is pausing takes no message yet.
const STILL_PAUSING: &str = "The chat is still pausing. Send again when it settles.";

/// Admit new interactive work and exclude an idle close under the same
/// host lock. A previously admitted delivery never goes through here again.
pub(super) fn admit_chat_input(
    host: &SharedHost,
    chat: TerminalId,
    handle: &chat::runtime::Handle,
) -> Result<WorkAttempt, Rejection> {
    admit_input(host, chat, handle, Gives::Turn, true)
}

/// As [`admit_chat_input`], for what goes to the turn that runs. That turn may
/// go on in the permission mode it has, where one that begins may not.
pub(super) fn admit_turn_input(
    host: &SharedHost,
    chat: TerminalId,
    handle: &chat::runtime::Handle,
) -> Result<WorkAttempt, Rejection> {
    admit_input(host, chat, handle, Gives::ToTurn, true)
}

/// As [`admit_turn_input`], for an answer to what that turn asked. One that
/// allows no more than the request never waits for a permission mode.
pub(super) fn admit_answer(
    host: &SharedHost,
    chat: TerminalId,
    handle: &chat::runtime::Handle,
) -> Result<WorkAttempt, Rejection> {
    admit_input(host, chat, handle, Gives::Answer, true)
}

/// As [`admit_chat_input`], for a command that [only
/// asks](chat::Command::only_asks): what the conversation does by itself once
/// it has usage again stays as it was.
pub(super) fn admit_chat_question(
    host: &SharedHost,
    chat: TerminalId,
    handle: &chat::runtime::Handle,
) -> Result<WorkAttempt, Rejection> {
    admit_input(host, chat, handle, Gives::Answer, false)
}

/// What an input gives its conversation.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Gives {
    Turn,
    ToTurn,
    Answer,
}

/// `takes_back` says that a move the daemon began yields to the input.
fn admit_input(
    host: &SharedHost,
    chat: TerminalId,
    handle: &chat::runtime::Handle,
    gives: Gives,
    takes_back: bool,
) -> Result<WorkAttempt, Rejection> {
    let until = Instant::now() + SETTLING;
    // The person's Stop and approvals wait behind what they send.
    let starts = Instant::now() + continuation::STARTING;
    let taken_back = takes_back && continuation::wrote(host, chat);
    loop {
        // Where a conversation goes on, it first gets back the settings it
        // had, such as a narrower permission mode than it was launched with.
        if continuation::arriving(host, chat) && !handle.is_completed() {
            if Instant::now() < until && !parting::is_last_moment(host) {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
            return Err(Rejection::Refused(CHANGING_ACCOUNTS.into()));
        }
        if gives != Gives::Answer {
            let joins_turn = gives == Gives::ToTurn;
            continuation::restored(host, chat, handle, starts, until, joins_turn)?;
        }
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        // Waiting for a conversation that changes accounts would only find it
        // closed. Once it is, its original refuses input itself. A move the
        // daemon began by itself yields to the input instead.
        let moving = state.account_moves.contains_key(&chat);
        if moving && !handle.is_completed() {
            if taken_back && Instant::now() < until && !parting::is_last_moment(host) {
                drop(state);
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
            return Err(Rejection::Refused(CHANGING_ACCOUNTS.into()));
        }
        if !moving && let Some(completion) = state.retiring_providers.get(&chat).cloned() {
            drop(state);
            if completion.wait(until, || parting::is_last_moment(host)) {
                continue;
            }
            return Err(Rejection::Refused(STILL_PAUSING.into()));
        }
        if handle.provider_parked() {
            return Err(Rejection::Refused(
                chat::failure::PARKED_BEFORE_INPUT.into(),
            ));
        }
        return begin_work_locked(&mut state, chat, handle).ok_or_else(|| {
            Rejection::Refused("The chat changed before it took this command".into())
        });
    }
}

/// Reserve the attempt before a courier claims messages or admits a compaction.
/// Retirement checks this count under the same host lock as its close fence.
pub(super) fn begin_courier_work(
    host: &SharedHost,
    chat: TerminalId,
    handle: &chat::runtime::Handle,
) -> Option<WorkAttempt> {
    if continuation::owed_mode(host, chat, handle).is_some() {
        return None;
    }
    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
    if state.chat_availability(chat) == super::chat::Availability::Retiring {
        return None;
    }
    begin_work_locked(&mut state, chat, handle)
}

fn begin_work_locked(
    state: &mut HostState,
    chat: TerminalId,
    handle: &chat::runtime::Handle,
) -> Option<WorkAttempt> {
    let record = state
        .chats
        .get(&chat)
        .filter(|record| record.handle().same_attachment(handle))?;
    let instance = record.execution_instance();
    let work = state.chat_work(chat, instance);
    work.0.lock().unwrap_or_else(|p| p.into_inner()).pending += 1;
    Some(WorkAttempt(Some(work)))
}

pub(super) fn submit_work(
    host: Option<&SharedHost>,
    chat: TerminalId,
    handle: &chat::runtime::Handle,
    submit: impl FnOnce() -> Result<(), Rejection>,
) -> Result<(), Rejection> {
    if let Some(host) = host {
        let until = Instant::now() + SETTLING;
        continuation::restored(host, chat, handle, until, until, false)?;
    }
    let work = host.map_or_else(WorkAttempt::default, |host| begin_work(host, chat, handle));
    submit_begun(work, submit)
}

/// As [`submit_work`], for an answer, which goes to the turn that asked. One
/// that allows no more than the request never waits for a permission mode, as
/// one that `widens` the mode does.
pub(super) fn submit_answer(
    host: &SharedHost,
    chat: TerminalId,
    handle: &chat::runtime::Handle,
    widens: bool,
    submit: impl FnOnce() -> Result<(), Rejection>,
) -> Result<(), Rejection> {
    if widens {
        let until = Instant::now() + SETTLING;
        continuation::restored(host, chat, handle, until, until, true)?;
    }
    submit_begun(begin_work(host, chat, handle), submit)
}

/// Whether `action` allows more than `request` asks. An approved plan sets the
/// mode its turn goes on in, and an answer that lasts covers later requests.
/// Both wait for the mode chosen last, whoever gives them.
pub(super) fn answer_widens(request: &chat::Request, action: &str) -> bool {
    // An ACP agent can even give a lasting approval the ID "deny". Only
    // the offered choice says whether this is a refusal.
    let Some(choice) = request.actions.iter().find(|choice| choice.id == action) else {
        return true;
    };
    request.declined_by(choice) != Some(true)
        && (request.kind == chat::RequestKind::Plan || answer_lasts(request, choice))
}

/// What a caller's answer was checked against. An answer can wait for its
/// chat's mode after that, while the caller's own permissions change.
struct AnswerRights {
    ceiling: Option<crate::agent_execution::permission::Ceiling>,
    reaches_any: bool,
}

impl AnswerRights {
    fn still_hold(&self, host: &SharedHost, authority: &Authority) -> Result<(), Rejection> {
        let ceiling = caller_ceiling(host, authority).map_err(Rejection::Refused)?;
        let answerer = Answerer::of(host, authority).map_err(Rejection::Refused)?;
        if ceiling == self.ceiling && answerer.reaches_any() == self.reaches_any {
            return Ok(());
        }
        Err(Rejection::Refused(ANSWER_RIGHTS_CHANGED.into()))
    }
}

fn submit_begun(
    work: WorkAttempt,
    submit: impl FnOnce() -> Result<(), Rejection>,
) -> Result<(), Rejection> {
    let result = submit();
    work.finish(!matches!(
        &result,
        Err(Rejection::Refused(reason)) if reason != chat::runtime::ALREADY_TAKEN
    ));
    result
}

/// A restart candidate identifies one resident actor, and for a window
/// request, the subscriber that asked it to take over.
pub(super) struct RestartAttachment<'a> {
    session: chat::Session,
    instance: uuid::Uuid,
    client: Option<ClientId>,
    published: Option<&'a super::chat::PublishedStart>,
}

impl<'a> RestartAttachment<'a> {
    pub(super) fn capture(
        state: &HostState,
        started: &chat::Session,
        client: Option<ClientId>,
        published: Option<&'a super::chat::PublishedStart>,
    ) -> Option<Self> {
        let record = state.chats.get(&started.id)?;
        let restart = Self {
            session: started.clone(),
            instance: record.execution_instance(),
            client,
            published,
        };
        restart.is_current(state).then_some(restart)
    }

    fn is_current(&self, state: &HostState) -> bool {
        let id = self.session.id;
        self.session.proof.as_ref() == Some(state.proof())
            && !state.native_closing.contains_key(&id)
            && state.chats.get(&id).is_some_and(|record| {
                record.execution_instance() == self.instance
                    && record.provider_running()
                    && !record.handle().is_close_only()
                    && !record.returning_terminal()
                    && self.published.map_or_else(
                        || !state.chat_spawning.contains_key(&id),
                        |published| published.permits_adoption(state, record),
                    )
                    && record.session().terminal.as_ref().is_none_or(|terminal| {
                        state.ensure_retention_available(&[terminal.id]).is_ok()
                    })
                    && self
                        .client
                        .is_none_or(|client| record.has_subscriber(client))
                    && crate::agent_execution::same_chat_process(&record.session(), &self.session)
            })
    }

    pub(super) fn follow(self, host: &SharedHost) -> bool {
        match adopt_resumed(host, &self) {
            Ok(changed) => {
                if let Err(error) = retire_superseded_predecessors(host, &self) {
                    tracing::warn!(
                        chat = %self.session.id,
                        %error,
                        "could not retire superseded predecessor chat"
                    );
                }
                changed
            }
            Err(error) => {
                const ATTACH_FAILED: &str =
                    "The restarted conversation did not take over its agent";
                tracing::warn!(
                    name: ATTACH_FAILED, chat = %self.session.id, %error, "{ATTACH_FAILED}"
                );
                false
            }
        }
    }
}

/// A retained actor awaiting its successor may still name the exact terminal
/// worker that was closed with it. Leave any replacement worker untouched.
fn remove_superseded_chat(state: &mut HostState, id: TerminalId) -> Option<super::chat::Record> {
    let record = state.chats.get(&id)?;
    if let Some(worker) = &record.paired_terminal
        && worker.is_completed()
        && let Some(terminal) = &record.session().terminal
        && state
            .terminals
            .get(&terminal.id)
            .is_some_and(|current| current.handle.same_worker(worker))
    {
        state.retire_terminal(terminal.id);
    }
    state.remove_chat(id)
}

/// Remove predecessor records of `restart` that no open agent still
/// owns. `Ending::Reopening` keeps a parked or watched chat in
/// `HostState::chats` until its prepared successor starts; managed agents
/// remove it in [`adopt_successor`], while ordinary panes follow through here
/// once the successor is live so no older pane-less half stays behind.
fn retire_superseded_predecessors(
    host: &SharedHost,
    restart: &RestartAttachment<'_>,
) -> Result<(), String> {
    let successor = &restart.session;
    let Ok(registry) = registry(host) else {
        return Ok(());
    };
    let candidates: Vec<TerminalId> = {
        let store = registry.lock().unwrap_or_else(|p| p.into_inner());
        let mut eligible = Vec::new();
        for predecessor in store.session_predecessors(successor.id)? {
            if predecessor == successor.id {
                continue;
            }
            if store
                .agent_for_session(predecessor)?
                .is_some_and(|agent| !agent.closed)
            {
                continue;
            }
            eligible.push(predecessor);
        }
        eligible
    };
    if candidates.is_empty() {
        return Ok(());
    }
    let removed: Vec<(TerminalId, super::chat::Record)> = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        if !restart.is_current(&state) {
            return Ok(());
        }
        let mut removed = Vec::new();
        for predecessor in candidates {
            if state.chat_spawning.contains_key(&predecessor) {
                continue;
            }
            let superseded = state.chat_availability(predecessor)
                != super::chat::Availability::Retiring
                && state.chats.get(&predecessor).is_some_and(|record| {
                    let previous = record.current_session();
                    record.awaits_successor()
                        && previous.launch.provider == successor.launch.provider
                        && previous
                            .launch
                            .session_id
                            .as_ref()
                            .is_none_or(|id| Some(id) == successor.launch.session_id.as_ref())
                });
            if superseded && let Some(record) = remove_superseded_chat(&mut state, predecessor) {
                removed.push((predecessor, record));
            }
        }
        if !removed.is_empty() {
            state.inventory_changed();
        }
        removed
    };
    for (predecessor, record) in removed {
        drop(record);
        super::state::retire_unattached_upgrade_chat(host, predecessor);
    }
    Ok(())
}

/// Let a running restart take over its agent. A refusal leaves the agent
/// with its earlier process without failing the conversation start.
pub(in crate::host) fn follow_restart(host: &SharedHost, started: &chat::Session) -> bool {
    follow_published_restart(host, started, None)
}

/// Boot resume still owns its startup reservation after publishing the actor.
pub(in crate::host) fn follow_published_restart(
    host: &SharedHost,
    started: &chat::Session,
    published: Option<&super::chat::PublishedStart>,
) -> bool {
    let restart = RestartAttachment::capture(
        &host.lock().unwrap_or_else(|p| p.into_inner()),
        started,
        None,
        published,
    );
    restart.is_some_and(|restart| restart.follow(host))
}

/// Find the predecessor through the lineage that the restart joined when
/// its resume was prepared, including after a failed start or daemon restart.
/// A successor in its own lineage can only replace a binding in place.
fn adopt_resumed(host: &SharedHost, restart: &RestartAttachment<'_>) -> Result<bool, String> {
    let successor = &restart.session;
    let Ok(registry) = registry(host) else {
        return Ok(false);
    };
    let agents = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .lineage_agents(successor.id)?;
    let mut predecessors = agents.into_iter().filter_map(|agent| match agent.session {
        Some(HostedSession::Chat(session)) => Some(session),
        _ => None,
    });
    let Some(predecessor) = predecessors.next() else {
        // A conversation reopened in place keeps its chat ID, so the agent
        // bound to it is no predecessor in its lineage but holds the
        // descriptor of the process it replaced.
        let bound = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .agent_for_session(successor.id)?;
        let next = HostedSession::Chat(successor.clone());
        let Some(agent) = bound else {
            return Ok(false);
        };
        return match &agent.session {
            Some(HostedSession::Chat(previous))
                if !HostedSession::Chat(previous.clone()).same_process(&next) =>
            {
                adopt_successor(host, previous, restart)
            }
            Some(HostedSession::Chat(_)) => runs_again(host, &registry, agent.id, restart),
            _ => Ok(false),
        };
    };
    if predecessors.next().is_some() {
        return Err("More than one open agent claims the resumed conversation's lineage".into());
    }
    adopt_successor(host, &predecessor, restart)
}

/// A daemon that runs a provider itself, with no helper that outlives it,
/// reopens a conversation it stopped under the same chat ID and its own proof.
/// The agent holds that already, and only its recorded stop is out of date.
fn runs_again(
    host: &SharedHost,
    registry: &SharedRegistry,
    agent: AgentId,
    restart: &RestartAttachment<'_>,
) -> Result<bool, String> {
    let gate = agent_gate(host, agent);
    let _dispatch = gate.lock().unwrap_or_else(|p| p.into_inner());
    let changed = {
        let mut store = registry.lock().unwrap_or_else(|p| p.into_inner());
        // As in `adopt_successor`: it may have closed meanwhile.
        if !restart.is_current(&host.lock().unwrap_or_else(|p| p.into_inner())) {
            return Ok(false);
        }
        store.agent_process_runs_again(agent, &restart.session)?
    };
    if changed {
        announce(host, registry);
    }
    Ok(changed)
}

/// Bind a stopped agent to the process that resumed its conversation, under a
/// new chat ID or in place. `Registry::adopt_successor` states the exact
/// contract; no execution authority is issued here. A predecessor that ended
/// with an earlier daemon of this boot is recorded as stopped first (see
/// [`ended_with_its_daemon`]). Takes the agent's dispatch gate, so call it
/// without holding that gate or the host lock.
fn adopt_successor(
    host: &SharedHost,
    predecessor: &chat::Session,
    restart: &RestartAttachment<'_>,
) -> Result<bool, String> {
    let successor = &restart.session;
    let Ok(registry) = registry(host) else {
        return Ok(false);
    };
    let Some(agent) = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agent_for_session(predecessor.id)?
    else {
        return Ok(false);
    };
    // Close and dispatch decide under this gate whether the agent's process
    // ended; adoption must not change that between their check and commit.
    let gate = agent_gate(host, agent.id);
    let _dispatch = gate.lock().unwrap_or_else(|p| p.into_inner());
    // Read again under the gate: a close or another adoption may have won.
    let agent = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agent(agent.id)?;
    let predecessor_ended = ended_with_its_daemon(host, &registry, &agent, predecessor, successor)?;
    // Another one than the agent started on, once its conversation moved.
    let account = account_selection::running_account(host, successor);
    let can_reattach = chat::is_upgrade_recovery(predecessor, successor);
    let (changed, parked) = {
        // Closes outside the dispatch gate reserve the chat before taking
        // this registry lock for retirement preflight.
        let mut store = registry.lock().unwrap_or_else(|p| p.into_inner());
        let work = {
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            // The attachment may have closed while we waited for the gate,
            // or a same-ID replacement may have installed a different actor.
            if !restart.is_current(&state) {
                return Ok(false);
            }
            if predecessor.id != successor.id
                && state
                    .chats
                    .get(&predecessor.id)
                    .is_some_and(super::chat::Record::provider_running)
            {
                return Err("The predecessor is still running in this daemon".into());
            }
            state.chat_work(successor.id, restart.instance)
        };
        if predecessor_ended {
            store.stop_agent_process(&HostedSession::Chat(predecessor.clone()), now())?;
        }
        let changed = store.adopt_successor(predecessor, successor, account.map(|a| a.id()))?;
        let mut parked = None;
        if changed {
            // The successor may have taken work before the durable binding.
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            state.idle_adoptions.insert(successor.id, work);
            if predecessor.id != successor.id
                && !state.chat_spawning.contains_key(&predecessor.id)
                && state.chats.get(&predecessor.id).is_some_and(|record| {
                    record.awaits_successor()
                        && crate::agent_execution::same_chat_process(&record.session(), predecessor)
                })
            {
                parked = remove_superseded_chat(&mut state, predecessor.id);
                state.inventory_changed();
            }
            if can_reattach
                && restart.is_current(&state)
                && successor.launch.session_id.is_some()
                && state.chats[&successor.id].handle().confirmed_session_id()
                    == successor.launch.session_id
            {
                // A window still on the previous proof may attach to the
                // exact successor now that the agent has followed it.
                let sources = state.upgrade_chats.entry(successor.id).or_default();
                if sources.len() < crate::upgrade::handoff::MAX_CHATS
                    && !sources.iter().any(|issued| issued.source == *predecessor)
                {
                    sources.push(crate::upgrade::handoff::ChatSource {
                        source: predecessor.clone(),
                        launch: predecessor.launch.clone(),
                    });
                }
            }
        }
        (changed, parked)
    };
    if parked.is_some() {
        drop(parked);
        super::state::retire_unattached_upgrade_chat(host, predecessor.id);
    }
    if changed {
        announce(host, &registry);
    }
    Ok(changed)
}

/// Whether `predecessor`, the agent's bound process, ended with the earlier
/// daemon of this boot that ran it, so that `successor`, which the person
/// restarted in its place, may take the agent over.
///
/// Only one daemon runs at a time, and a provider that daemon ran itself was
/// connected only through it: once that daemon is gone nothing can give the
/// provider work, and recording the stop revokes any authority issued to it.
/// The process itself is not proven to have exited, as an earlier boot would
/// prove: it may still finish a step it had begun. The restart that runs
/// `successor` beside it already accepted that. A prompt alone doesn't, so it
/// reopens such a conversation only where the start itself proves the exit
/// (`resume::Basis::Prompt`).
/// That holds only for a provider nothing else kept: a live native holder, a
/// retained provider, or a paired terminal or console may outlive the daemon,
/// and those keep their own recovery. A pending launch or a closed agent is
/// left alone, as is a process from an earlier boot, which the registry
/// already proves ended.
fn ended_with_its_daemon(
    host: &SharedHost,
    registry: &SharedRegistry,
    agent: &Agent,
    predecessor: &chat::Session,
    successor: &chat::Session,
) -> Result<bool, String> {
    // A successor the registry would refuse anyway must not leave a stop
    // behind.
    if successor.launch.provider != predecessor.launch.provider
        || successor.launch.recipe.working_directory != predecessor.launch.recipe.working_directory
    {
        return Ok(false);
    }
    if agent.closed
        || agent.console.is_some()
        || predecessor.terminal.is_some()
        || predecessor.native_continuity.retains_provider()
        || !agent
            .session
            .as_ref()
            .is_some_and(|bound| bound.same_process(&HostedSession::Chat(predecessor.clone())))
    {
        return Ok(false);
    }
    let Some(proof) = predecessor
        .proof
        .as_ref()
        .filter(|proof| proof.is_complete())
    else {
        return Ok(false);
    };
    let current = host.proof();
    if proof.boot_id != current.boot_id
        || proof == current
        || host.execution_startups().contains_key(&agent.id)
    {
        return Ok(false);
    }
    {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        // A recorded stop already proves it; a pending launch is not this
        // process's to end.
        if registry.agent_process_ended(agent.id)?
            || registry.pending_agent_launch(agent.id)?.is_some()
        {
            return Ok(false);
        }
    }
    super::chat::has_native_owner(predecessor)
        .map(|owned| !owned)
        .map_err(|failure| failure.message)
}

/// Whether closing `agent` may rely on its bound process having been left by
/// an earlier kernel boot: an open agent with no unconfirmed launch, bound to
/// a chat whose complete proof names another boot. A scheduled agent is its
/// automation's to end, and keeps the ordinary refusal.
fn lost_with_earlier_boot(
    host: &SharedHost,
    agent: &Agent,
    pending: Option<&HostedSession>,
) -> bool {
    !agent.closed
        && pending.is_none()
        && !matches!(agent.origin, Origin::Automation { .. })
        && matches!(&agent.session, Some(HostedSession::Chat(bound))
            if super::chat::from_earlier_boot(host, bound))
}

/// Holds a lost agent's close against anything that could be running under it
/// in this boot. A startup cleanup owner retained for the agent is a launch of
/// this boot whose teardown is unconfirmed.
fn fence_lost_agent(
    host: &SharedHost,
    agent: &Agent,
    session: &chat::Session,
) -> Result<super::chat::LostHolderFence, String> {
    if host.execution_startups().contains_key(&agent.id) {
        return Err(
            "Startup teardown remains unconfirmed; its exact cleanup owner was retained".into(),
        );
    }
    super::chat::fence_lost_holder(host, session, agent.console.as_ref())
}

/// A pane's Close of an agent an earlier boot left, which has no actor to
/// close and no recorded daemon stop. `false` leaves anything else to the
/// ordinary retained close.
pub(super) fn close_lost_agent_from_pane(
    host: &SharedHost,
    session: &chat::Session,
) -> Result<bool, String> {
    let Ok(registry) = registry(host) else {
        return Ok(false);
    };
    let bound_here = |agent: &Agent| {
        matches!(&agent.session, Some(HostedSession::Chat(bound))
            if crate::agent_execution::same_chat_process(bound, session))
    };
    let Some(agent) = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agent_for_session(session.id)?
        .filter(bound_here)
    else {
        return Ok(false);
    };
    let gate = agent_gate(host, agent.id);
    let _dispatch = gate.lock().unwrap_or_else(|p| p.into_inner());
    // Decided under the gate: a close or adoption may have just run.
    let (agent, pending) = {
        let store = registry.lock().unwrap_or_else(|p| p.into_inner());
        (
            store.agent(agent.id)?,
            store.pending_agent_launch(agent.id)?,
        )
    };
    if !bound_here(&agent) || !lost_with_earlier_boot(host, &agent, pending.as_ref()) {
        // Includes an unconfirmed launch, which the ordinary close refuses
        // before changing anything.
        return Ok(false);
    }
    let Some(HostedSession::Chat(bound)) = &agent.session else {
        return Ok(false);
    };
    let _fence = fence_lost_agent(host, &agent, bound)?;
    retired(host, bound)?;
    Ok(true)
}

/// What closing this chat does with the work its provider detached, such as
/// a server a command started with `nohup`. A conversation someone attends
/// leaves it running: they may have asked for it. An agent nobody attends, an
/// automation's or one a session started until a person takes part in it,
/// stops it, so unattended runs do not leave processes behind. Decided at the
/// close, since a person can take part after launch. Without the optional
/// agent registry no conversation is an agent; an agent that cannot be read
/// keeps the stop every close made before.
pub(super) fn detached_work_on_close(
    host: &SharedHost,
    session: TerminalId,
) -> crate::daemon::owned_children::DetachedWork {
    detached_work_on_startup_close(host, session, None)
}

pub(super) fn detached_work_on_startup_close(
    host: &SharedHost,
    session: TerminalId,
    pending: Option<&(AgentId, HostedSession)>,
) -> crate::daemon::owned_children::DetachedWork {
    use crate::daemon::owned_children::DetachedWork;
    let Ok(registry) = registry(host) else {
        return if pending.is_some() {
            DetachedWork::Stop
        } else {
            DetachedWork::Spare
        };
    };
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    let agent = registry.agent_for_session(session).and_then(|agent| {
        if agent.is_none()
            && let Some((id, source)) = pending
        {
            let durable = registry.pending_agent_launch(*id)?;
            if !source.has_complete_proof()
                || !durable
                    .as_ref()
                    .is_some_and(|durable| durable.same_process(source))
            {
                return Err("The pending managed launch changed its exact process".into());
            }
            return registry.agent(*id).map(Some);
        }
        Ok(agent)
    });
    let unattended = agent.and_then(|agent| {
        agent.map_or(Ok(false), |agent| {
            if matches!(agent.origin, Origin::User)
                || (matches!(agent.origin, Origin::Automation { .. })
                    && registry.automation_chat_detached(agent.id)?)
            {
                Ok(false)
            } else {
                registry
                    .agent_is_interactive(agent.id)
                    .map(|attended| !attended)
            }
        })
    });
    match unattended {
        Ok(false) => DetachedWork::Spare,
        Ok(true) => DetachedWork::Stop,
        Err(error) => {
            tracing::warn!(%error, "closing a chat stops its detached work: its agent is unknown");
            DetachedWork::Stop
        }
    }
}

/// Reads only the managed presentation. No registry means ordinary interactive
/// conversations still close without the optional managed-agent subsystem.
pub(super) fn preflight_retirement(
    host: &SharedHost,
    session: &chat::Session,
) -> Result<(), String> {
    let Ok(registry) = registry(host) else {
        return Ok(());
    };

    registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .preflight_agent_retirement(&HostedSession::Chat(session.clone()))
}

/// Serializes an agent's operations. The value is the run whose dispatcher
/// released the gate to await provider readiness: until that dispatcher
/// takes it back, the provider has not received the run's prompt.
pub(super) fn agent_gate(host: &SharedHost, id: AgentId) -> Arc<Mutex<Option<Undelivered>>> {
    host.execution().agent_gate(id)
}

/// Serializes starting an agent's waiting prompts; see `start`. Making room
/// holds it while it stops the agent's provider, so no start sends to it.
pub(super) fn start_gate(host: &SharedHost, id: AgentId) -> Arc<Mutex<()>> {
    host.execution().start_gate(id)
}

/// Holds the `gate` of an agent's starts, unless another start has it.
pub(super) fn begin_start(gate: &Mutex<()>) -> Option<MutexGuard<'_, ()>> {
    match gate.try_lock() {
        Ok(start) => Some(start),
        Err(TryLockError::Poisoned(start)) => Some(start.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}

fn retire_closed_agent_attention(host: &SharedHost, session: Option<&HostedSession>) {
    if let Some(session) = session
        && let Some(notifications) = host.services().notifications()
    {
        notifications.retire(session.id());
    }
    // A closed agent's conversation takes its schedule and lines with it.
    if let Some(HostedSession::Chat(session)) = session {
        continuation::closed_for_good(host, session.id);
    }
}

fn close(host: &SharedHost, authority: &Authority, id: AgentId) -> Result<Agent, String> {
    close_with_condition(host, authority, id, None)
}

fn close_with_condition(
    host: &SharedHost,
    authority: &Authority,
    id: AgentId,
    interrupted: Option<RunId>,
) -> Result<Agent, String> {
    let answerer = Answerer::of(host, authority)?;
    let (agent, ended) = {
        let registry = registry(host)?;
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        (registry.agent(id)?, registry.agent_process_ended(id)?)
    };
    if !answerer.may_answer(&agent) {
        return Err(answerer.refusal("This caller does not own the agent"));
    }
    // One whose process is gone without a word is its automation's to settle,
    // as closing its pane says too.
    if !agent.closed
        && !ended
        && matches!(agent.origin, Origin::Automation { .. })
        && let Some(HostedSession::Chat(session)) = &agent.session
        && !host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .chats
            .contains_key(&session.id)
    {
        return Err(super::chat::SCHEDULED_AGENT.into());
    }
    let stranger = answerer.stranger_to(&agent);
    if let Some(by) = stranger {
        terminals::attribute(
            by,
            "agent close",
            agent.session.as_ref().map(HostedSession::id),
        );
    }
    let by = answerer.stop_cause(host);
    close_as(host, &agent.origin, id, interrupted, stranger, by)
}

/// Closes an agent `origin` owns, as its owner's own close would, whatever
/// its run is doing. For whoever may act on any agent, and a daemon service
/// that owns its agents directly; the caller holds the daemon control gate.
/// A turn the close stops says `by` stopped it.
pub(super) fn close_owned(
    host: &SharedHost,
    origin: &Origin,
    id: AgentId,
    interrupted: Option<RunId>,
    by: chat::StopCause,
) -> Result<Agent, String> {
    close_as(host, origin, id, interrupted, None, by)
}

/// [`close_owned`], at the word of `stranger` where an agent that doesn't own
/// it closes it. Its runs say so from just before anything of it is stopped,
/// and still do if the close then fails, since it may have stopped them.
fn close_as(
    host: &SharedHost,
    origin: &Origin,
    id: AgentId,
    interrupted: Option<RunId>,
    stranger: Option<Lineage>,
    by: chat::StopCause,
) -> Result<Agent, String> {
    let origin = origin.clone();
    let gate = agent_gate(host, id);
    let _dispatch = gate.lock().unwrap_or_else(|p| p.into_inner());
    let registry = registry(host)?;
    let agent = {
        let mut store = registry.lock().unwrap_or_else(|p| p.into_inner());
        let agent = store.preflight_agent_close(&origin, id)?;
        if let Some(expected) = interrupted
            && !agent.closed
        {
            let standing = store.standing_agent_run(id)?;
            if standing.id != expected || standing.state != State::Interrupted {
                return Err("The listed interruption no longer blocks this agent. Check its current status before closing it".into());
            }
        }
        agent
    };
    let note_closer = || {
        let Some(by) = stranger else {
            return Ok(());
        };
        let unfinished = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .unfinished_agent_runs(id)?;
        let runs: Vec<_> = unfinished.into_iter().map(|run| run.id).collect();
        note_stopped_by(host, &runs, Some(by));
        Ok::<_, String>(())
    };
    let close_unpublished_startup = || {
        if let Some(HostedSession::Chat(session)) = agent.session.as_ref()
            && super::chat::retained_actor::has_local_startup(host, session.id)
        {
            super::chat::close_retained_native(host, session)?;
        }
        Ok::<_, String>(())
    };
    if agent.closed {
        // Older daemons closed the worker without retiring its shared pane.
        // Repeating close repairs only that retained presentation; it does not
        // start or contact a provider, and keeps the completed run history.
        close_unpublished_startup()?;
        let closed = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .close_agent(&origin, id)?;
        retire_closed_agent_attention(host, agent.session.as_ref());
        announce(host, &registry);
        return Ok(closed);
    }
    let (pending, ended) = {
        let store = registry.lock().unwrap_or_else(|p| p.into_inner());
        (
            store.pending_agent_launch(id)?,
            store.agent_process_ended(id)?,
        )
    };
    // One changing accounts has ended here and starts under its successor,
    // which takes the agent over under this gate. Closing it in between would
    // leave that process to nobody.
    if let Some(HostedSession::Chat(session)) = agent.session.as_ref()
        && host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .account_moves
            .contains_key(&session.id)
    {
        // It was to end here, so one that moves by itself isn't asked to go
        // on under the next account, and ends once it is there.
        let moves =
            continuation::closed_wherever(host, session.id).map_err(|error| error.message)?;
        return Err(if moves == continuation::Elsewhere::ClosesThere {
            note_closer()?;
            "The agent's conversation is changing accounts and closes once it has. If the agent is still open after that, close it again."
        } else {
            "The agent's conversation is changing accounts. Close the agent once it has."
        }
        .into());
    }
    if ended {
        super::chat::codex_reconnect::reconcile_startup(host, &registry, id)?;
        close_unpublished_startup()?;
    }
    // A daemon stop already proved this agent's process ended and revoked its
    // authority; only its saved conversation remains to retire.
    let mut lost_holder_fence = None;
    if let Some(source) = agent
        .session
        .as_ref()
        .or(pending.as_ref())
        .filter(|_| !ended)
    {
        match source {
            HostedSession::Chat(session) => {
                let hosted = {
                    let state = host.lock().unwrap_or_else(|p| p.into_inner());
                    state
                        .chats
                        .get(&session.id)
                        // A page of its saved history that a window opened in
                        // a later daemon says nothing about its process.
                        .filter(|record| {
                            !record.handle().is_read_only_history()
                                || crate::agent_execution::same_chat_process(
                                    &record.session(),
                                    session,
                                )
                        })
                        .map(|record| {
                            // The turn the close stops was the closer's.
                            record.handle().decide_close_cause(by.clone());
                            super::chat::CloseTarget::for_execution(&state, record, session)
                        })
                        .transpose()
                        .map_err(|error| error.message)?
                };
                if let Some(target) = hosted {
                    note_closer()?;
                    super::chat::close_for_good(host, target).map_err(|error| error.message)?;
                } else if super::chat::retained_actor::has_local_startup(host, session.id) {
                    note_closer()?;
                    super::chat::close_retained_native(host, session)?;
                } else if lost_with_earlier_boot(host, &agent, pending.as_ref()) {
                    // A changed kernel boot proves that process is gone, even
                    // with no daemon stop recorded for it. The fence refuses
                    // anything started since, and holds until the close
                    // commits. An unconfirmed launch has no such process to
                    // reason about, and stays with the refusal below.
                    lost_holder_fence = Some(fence_lost_agent(host, &agent, session)?);
                } else if pending.is_none()
                    && matches!(agent.origin, Origin::Automation { .. })
                    && let Some(fence) =
                        super::chat::fence_lost_automation(host, session, agent.console.as_ref())?
                {
                    // Its helper went with an earlier daemon, as in a crash,
                    // so nobody can say how it ended.
                    lost_holder_fence = Some(fence);
                } else if agent.session.is_none()
                    && pending.is_some()
                    && matches!(agent.origin, Origin::Automation { .. })
                    && let Some(fence) = super::chat::fence_lost_automation_launch(
                        host,
                        id,
                        session,
                        agent.console.as_ref(),
                    )?
                {
                    // An earlier daemon died while starting this automation's
                    // chat and nothing of that launch still runs.
                    lost_holder_fence = Some(fence);
                } else {
                    let startup = host.execution_startups().get(&id);
                    if let Some((expected, context)) = startup {
                        if &expected != source {
                            return Err(
                                "The startup cleanup owner does not match the retained launch"
                                    .into(),
                            );
                        }
                        note_closer()?;
                        match super::chat::retained_actor::reconcile_startup_cleanup(
                            host, &context,
                        )? {
                            chat::protocol::LaunchOutcome::NoProvider
                            | chat::protocol::LaunchOutcome::TeardownProved => {
                                super::chat::retained_actor::release_ended_startups(
                                    host, session, false,
                                )?;
                                registry
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner())
                                    .clear_quiescent_agent_launch(id, source)?;
                            }
                            chat::protocol::LaunchOutcome::Uncertain => {
                                return Err("Startup teardown remains unconfirmed; its exact cleanup owner was retained".into());
                            }
                        }
                    } else if session.closes_without_hosted_actor()
                        || session.native_continuity.is_retained_actor()
                    {
                        // Missing history can prevent actor restoration while
                        // its authenticated provider holder is still alive.
                        // Only the holder's exact receipt releases ownership,
                        // or, for an owner that died without one, proof that
                        // nothing of it can still run.
                        note_closer()?;
                        super::chat::close_retained_native(host, session)?;
                    } else {
                        // A lost actor is not proof that its process has exited.
                        // Recovery/holder reconciliation must resolve ownership.
                        return Err("Cannot confirm teardown of the missing agent; reconcile its saved session first".into());
                    }
                }
            }
            HostedSession::Terminal(_) => {
                return Err("Structured terminal close is not available in this build".into());
            }
        }
        registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retire_agent_process_authority(source, lost_holder_fence.is_some())?;
        if lost_holder_fence.is_some() && pending.is_some() {
            registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clear_quiescent_agent_launch(id, source)?;
        }
    }
    // No dispatch can race this proof: it uses this same per-agent gate and
    // revalidates the durable open/accepted record before creating any child.
    // That includes every prompt still waiting behind the current run.
    note_closer()?;
    keep_cut_turn_of(host, &registry, id);
    let mut store = registry.lock().unwrap_or_else(|p| p.into_inner());
    for current in store.unfinished_agent_runs(id)? {
        store.cancel_agent_run_at_close(&current, now())?;
    }
    let result = store.close_agent(&origin, id)?;
    drop(store);
    if let (Some(_), Some(HostedSession::Chat(session))) = (
        &lost_holder_fence,
        agent.session.as_ref().or(pending.as_ref()),
    ) {
        super::chat::let_go_of_lost(host, session);
        // An update may have left it unattached; closed, it owes no answer.
        super::state::retire_unattached_upgrade_chat(host, session.id);
        super::state::retire_recovered_upgrade_chat(host, session.id);
    }
    drop(lost_holder_fence);
    host.execution_startups().remove(&id);
    retire_closed_agent_attention(host, agent.session.as_ref().or(pending.as_ref()));
    announce(host, &registry);
    Ok(result)
}

/// [`process_request`] for a connection whose process the kernel named as
/// `peer`: a provider's hook proves that its provider runs the hook by the
/// process that asks.
pub(super) fn process_request_from_peer(
    host: &SharedHost,
    authority: Authority,
    operation: crate::agent_execution::Operation,
    peer: Option<u32>,
) -> Result<crate::agent_execution::Reply, crate::agent_execution::AcceptanceError> {
    match operation {
        crate::agent_execution::Operation::Hook(hook) => {
            let delivery = mailbox::take_for_hook(host, &authority, hook, peer, None)?;
            if let Some(claim) = delivery.claim {
                mailbox::settle_hook_claim(
                    host,
                    claim,
                    crate::host::model::ClaimOutcome::KeepDelivered,
                );
            }
            Ok(crate::agent_execution::Reply::Hook(delivery.text))
        }
        operation => process_request(host, authority, operation),
    }
}

/// Preserve typed mailbox capacity, agent concurrency limits and store
/// contention at the service boundary. Other operations retain their original
/// validation and String-returning API.
pub(super) fn process_request(
    host: &SharedHost,
    authority: Authority,
    operation: crate::agent_execution::Operation,
) -> Result<crate::agent_execution::Reply, crate::agent_execution::AcceptanceError> {
    match operation {
        crate::agent_execution::Operation::SendMessage(outgoing) => {
            mailbox::send(host, &authority, outgoing).map(crate::agent_execution::Reply::Sent)
        }
        crate::agent_execution::Operation::Send(outgoing) => {
            mailbox::post(host, &authority, outgoing).map(crate::agent_execution::Reply::Delivered)
        }
        crate::agent_execution::Operation::Deliver(outgoing) => {
            mailbox::hand(host, &authority, outgoing).map(crate::agent_execution::Reply::Handed)
        }
        crate::agent_execution::Operation::Inbox(query) => {
            mailbox::inbox(host, &authority, query).map(crate::agent_execution::Reply::Inbox)
        }
        crate::agent_execution::Operation::PeekInbox(query) => {
            mailbox::peek(host, &authority, query).map(crate::agent_execution::Reply::Inbox)
        }
        crate::agent_execution::Operation::AcknowledgeInbox(receipt) => {
            mailbox::acknowledge(host, &authority, receipt)
                .map(|()| crate::agent_execution::Reply::InboxAcknowledged)
        }
        crate::agent_execution::Operation::Console { agent, command } => {
            // Only a connection says which process asks; without one it counts
            // as the agent's own.
            console(host, &authority, agent, command, None)
        }
        crate::agent_execution::Operation::Submit(request) => {
            let accepted = submit(host, &authority, request.clone())?;
            handed_over(host, &authority, &request, &accepted);
            Ok(crate::agent_execution::Reply::Accepted(accepted))
        }
        crate::agent_execution::Operation::Prompt { request, interrupt } => {
            prompt(host, &authority, request, interrupt).map(|(accepted, start)| {
                crate::agent_execution::Reply::Prompted { accepted, start }
            })
        }
        crate::agent_execution::Operation::ContinueInterrupted {
            request,
            interrupted,
        } => {
            if !matches!(request.destination, Destination::Existing(_)) {
                return Err("Only an existing agent can continue an interrupted run".into());
            }
            let (accepted, decision) = accept_with_acknowledgment(
                host,
                &authority,
                request,
                false,
                Some(interrupted),
                None,
            )?;
            let (start, _) = decision.map_err(|error| unstarted(host, &accepted, error))?;
            Ok(crate::agent_execution::Reply::Prompted { accepted, start })
        }
        other => process(host, authority, other).map_err(Into::into),
    }
}

/// The usage of the accounts `query` asks for, archived ones included when
/// `archived`; see
/// [`crate::terminal_ipc::named::AccountReport`].
pub(in crate::host) fn account_report(
    host: &SharedHost,
    authority: &Authority,
    query: crate::account::info::Query,
    archived: bool,
) -> Result<crate::account::info::Report, String> {
    account_info::read(host, authority, query, archived)
}

/// A session listing that says how many sessions of automations that answer
/// permission prompts it left out; see
/// [`crate::terminal_ipc::named::SessionListing`].
pub(in crate::host) fn session_listing(
    host: &SharedHost,
    authority: &Authority,
    listed: crate::agent_execution::directory::Listed,
    answerers: bool,
) -> Result<crate::agent_execution::directory::ListingWithAnswerers, String> {
    directory::listing_with_answerers(host, authority, listed, answerers)
}

/// The sessions a phone lists: those that run, and the chats a pane shows whose
/// agent a message starts again.
pub(in crate::host) fn sessions_for_phone(
    host: &SharedHost,
    authority: &Authority,
) -> Result<Vec<crate::agent_execution::directory::Member>, String> {
    directory::for_phone(host, authority)
}

/// Whether a phone can go on with chat `id`, whose agent ended: a message
/// starts it again, and a pane shows it.
pub(in crate::host) fn goes_on_from_phone(
    host: &SharedHost,
    id: TerminalId,
) -> Result<bool, String> {
    Ok(host.chat_presentation().resumes_ended(id)
        && !registry(host)?
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .chat_placement(id)?
            .panes
            .is_empty())
}

/// The running chat that took the place of `id`, which this daemon no longer
/// hosts.
pub(in crate::host) fn resumed_as(
    host: &SharedHost,
    id: TerminalId,
) -> Result<Option<TerminalId>, String> {
    use super::chat::Availability;

    if host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .chats
        .contains_key(&id)
    {
        return Ok(None);
    }
    let registry = registry(host)?;
    let store = registry.lock().unwrap_or_else(|p| p.into_inner());
    let mut candidates =
        store.lineage_succession(store.session_lineage(id)?.unwrap_or(Lineage(id)))?;
    {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        candidates.retain(|session| state.chat_availability(*session) == Availability::Running);
    }
    for session in candidates {
        if store.session_predecessors(session)?.contains(&id) {
            return Ok(Some(session));
        }
    }
    Ok(None)
}

/// Restarts only the exact conversation the phone is following. The caller
/// holds control admission.
pub(in crate::host) fn resume_ended(
    host: &SharedHost,
    id: TerminalId,
    conversation: &str,
) -> Result<crate::agent_execution::resume::Resumed, String> {
    resume::resume_for_phone(host, id, conversation)
}

/// Finds a conversation to read a part of; see
/// [`crate::terminal_ipc::named::FindInTranscript`].
pub(in crate::host) fn locate_transcript(
    host: &SharedHost,
    authority: &Authority,
    session: &str,
) -> Result<transcript::Located, String> {
    transcript::locate(host, authority, session)
}

/// What every agent is doing that is hosted or was stopped by something; see
/// [`crate::terminal_ipc::named::AgentStandings`].
pub(in crate::host) fn standings(
    host: &SharedHost,
) -> Vec<(TerminalId, crate::agent::standing::Standing)> {
    directory::standings(host)
}

/// What [`standings`] judges each agent by.
pub(in crate::host) fn evidence(
    host: &SharedHost,
) -> Vec<(TerminalId, crate::agent::standing::Evidence)> {
    directory::evidence(host)
}

/// What the conversation of each session asked to save or schedule that waits
/// for the person, in a line.
pub(in crate::host) fn undecided_requests(
    host: &SharedHost,
) -> std::collections::HashMap<TerminalId, String> {
    directory::undecided_requests(host)
}

pub(super) fn process(
    host: &SharedHost,
    authority: Authority,
    operation: crate::agent_execution::Operation,
) -> Result<crate::agent_execution::Reply, String> {
    use crate::agent_execution::{Operation, Reply, Summary};
    match operation {
        // Their typed refusals reach the protocol through `process_request`;
        // a caller of this one gets their sentences.
        operation @ (Operation::Console { .. }
        | Operation::Submit(_)
        | Operation::Prompt { .. }
        | Operation::ContinueInterrupted { .. }) => {
            process_request(host, authority, operation).map_err(String::from)
        }
        Operation::Status(id) => {
            let (agent, mut run) = answerable_status(host, &authority, id)?;
            let registry = registry(host)?;
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            note_takeover(&registry, &mut run)?;
            note_cut(&registry, &mut run)?;
            note_wait(&registry, &mut run)?;
            Ok(Reply::Status { agent, run })
        }
        Operation::Run(id) => {
            let answerer = Answerer::of(host, &authority)?;
            let registry = registry(host)?;
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            let mut run = registry.agent_run(id)?;
            let agent = registry.agent(run.agent)?;
            if !answerer.may_answer(&agent) {
                return Err(answerer.refusal(&unowned_status(agent.id)));
            }
            note_takeover(&registry, &mut run)?;
            note_cut(&registry, &mut run)?;
            note_wait(&registry, &mut run)?;
            Ok(Reply::Status { agent, run })
        }
        Operation::Submitted(key) => {
            let origin = origin(host, &authority)?;
            let registry = registry(host)?;
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            let mut submitted = registry.submitted(&origin, &key)?;
            if submitted.is_none()
                && origin == Origin::User
                && let Ok(agent) = key.parse()
            {
                submitted = registry.never_sent(agent)?;
            }
            Ok(Reply::Submitted(submitted.map(Box::new)))
        }
        Operation::List => {
            let origin = origin(host, &authority)?;
            let registry = registry(host)?;
            let mut summaries = {
                let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
                registry
                    .agents(Some(&origin))?
                    .into_iter()
                    .filter_map(|agent| {
                        // One that is over in a state this version has no word
                        // for is left out, as the reply can't say so.
                        let standing = registry.standing_agent_run_state(agent.id).transpose()?;
                        Some(standing.map(|(run, state)| Summary { agent, run, state }))
                    })
                    .collect::<Result<Vec<_>, String>>()?
            };
            for summary in &mut summaries {
                summary.state = agent_state(host, &summary.agent, summary.state);
            }
            Ok(Reply::Listed(summaries))
        }
        Operation::Close(id) => close(host, &authority, id).map(Reply::Closed),
        Operation::CloseInterrupted { agent, interrupted } => {
            close_with_condition(host, &authority, agent, Some(interrupted)).map(Reply::Closed)
        }
        Operation::Directory(scope) => {
            directory::read(host, &authority, scope).map(Reply::Directory)
        }
        Operation::SessionsWithPlacement(scope) => {
            directory::sessions_with_placement(host, &authority, scope)
                .map(Reply::SessionsWithPlacement)
        }
        Operation::Context { scope, standing } => {
            directory::context(host, &authority, scope, standing).map(Reply::Context)
        }
        Operation::AccountInfo(query) => {
            account_info::read(host, &authority, query, false).map(Reply::AccountInfo)
        }
        Operation::Requests(id) => {
            let (target, handle) = match plain_chat(host, &authority, id)? {
                Some((session, handle)) => (Target::Chat(session), handle),
                None => {
                    let (agent, run, handle) = answerable_provider(host, &authority, id)?;
                    (Target::Agent(agent, run), handle)
                }
            };
            refresh_retained_requests(&handle);
            let answers = Answers::of(host, &authority, &target)?;
            Ok(Reply::Requests(offered_requests(&handle, &answers)))
        }
        Operation::Control { agent, command } => {
            control(host, &authority, agent, command).map(|(requests, _)| Reply::Requests(requests))
        }
        Operation::SuspendForUpdate { chat } => {
            suspend_for_update(host, &authority, chat).map(|()| Reply::Requests(Vec::new()))
        }
        // Only a connection says which process asked; see `process_request_from_peer`.
        Operation::Hook(hook) => {
            let delivery = mailbox::take_for_hook(host, &authority, hook, None, None)
                .map_err(|error| error.to_string())?;
            if let Some(claim) = delivery.claim {
                mailbox::settle_hook_claim(
                    host,
                    claim,
                    crate::host::model::ClaimOutcome::KeepDelivered,
                );
            }
            Ok(Reply::Hook(delivery.text))
        }
        Operation::SendMessage(outgoing) => mailbox::send(host, &authority, outgoing)
            .map(Reply::Sent)
            .map_err(|error| error.to_string()),
        Operation::Inbox(query) => mailbox::inbox(host, &authority, query)
            .map(Reply::Inbox)
            .map_err(|error| error.to_string()),
        Operation::PeekInbox(query) => mailbox::peek(host, &authority, query)
            .map(Reply::Inbox)
            .map_err(|error| error.to_string()),
        Operation::AcknowledgeInbox(receipt) => mailbox::acknowledge(host, &authority, receipt)
            .map(|()| Reply::InboxAcknowledged)
            .map_err(|error| error.to_string()),
        Operation::Transcript(query) => {
            transcript::read(host, &authority, query).map(Reply::Transcript)
        }
        Operation::Members(channel) => {
            directory::channel(host, &authority, channel).map(Reply::Members)
        }
        Operation::Sessions(scope) => {
            directory::sessions(host, &authority, scope).map(Reply::Sessions)
        }
        Operation::Send(outgoing) => mailbox::post(host, &authority, outgoing)
            .map(Reply::Delivered)
            .map_err(|error| error.to_string()),
        Operation::Deliver(outgoing) => mailbox::hand(host, &authority, outgoing)
            .map(Reply::Handed)
            .map_err(|error| error.to_string()),
        Operation::Stopped(scope) => resume::stopped(host, &authority, scope).map(Reply::Stopped),
        Operation::Resume(handle) => resume::resume(host, &authority, &handle).map(Reply::Resumed),
        Operation::Compact(handle) => mailbox::compact(host, &authority, &handle, false)
            .map(|result| Reply::Compact(result.compaction)),
        Operation::CompactTracked(handle) => {
            mailbox::compact(host, &authority, &handle, true).map(Reply::TrackedCompaction)
        }
        Operation::CompactionStatus(request) => {
            mailbox::compaction_status(host, &authority, request).map(Reply::TrackedCompaction)
        }
    }
}

/// Stops the turn under way in conversation `chat` for a confirmed update.
/// Unlike an owner's interrupt, which withdraws the prompts queued behind its
/// run, this keeps every prompt and message queued, in order, for after the
/// update. An agent's run under way there is recorded as the update's before
/// the turn is asked to stop, so whichever daemon serves next, even after
/// this one stops before the provider confirms the turn's end, settles that
/// run as stopped and the agent goes on to its queue. The provider refuses
/// if a background subagent is still running.
///
/// Only the person's own update asks: a caller without a session's authority,
/// while a confirmed update holds new turns. It acts on conversations of any
/// owner, as the update the person confirmed stops them all.
fn suspend_for_update(
    host: &SharedHost,
    authority: &Authority,
    chat: TerminalId,
) -> Result<(), String> {
    if authority.token().is_some() {
        return Err("Only the person's own update can suspend a conversation's turn".into());
    }
    if !mailbox::defers_for_update(host) {
        return Err("No confirmed update holds new turns; nothing was stopped".into());
    }
    let (session, handle) = host
        .chat_presentation()
        .non_completed_chat(chat)
        .ok_or("The conversation's provider is no longer live")?;
    let registry = registry(host)?;
    // The agent whose live provider this is, if any. A record naming another
    // process of the same conversation has no turn under way here.
    let agent = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agent_for_session(chat)?
        .filter(|agent| {
            matches!(&agent.session, Some(HostedSession::Chat(bound))
                if crate::agent_execution::same_chat_process(bound, &session))
        });
    // Held until the turn is asked to stop, so no dispatch starts between.
    let gate = agent.as_ref().map(|agent| agent_gate(host, agent.id));
    let dispatch = gate
        .as_ref()
        .map(|gate| gate.lock().unwrap_or_else(|p| p.into_inner()));
    // A dispatcher still waiting for its provider has sent nothing yet, and
    // its prompt is kept rather than withdrawn. The update asks again once
    // the turn that prompt starts is under way.
    if dispatch.as_ref().is_some_and(|dispatch| dispatch.is_some()) {
        return Ok(());
    }
    let run = match &agent {
        Some(agent) => registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .mark_update_suspension(agent.id, now())?,
        None => None,
    };
    // No run under way and nothing running: nothing holds anything back.
    if run.is_none() && handle.is_idle() {
        return Ok(());
    }
    let interrupted = super::unfinished::stopping_for_update(host, Some(chat), &handle, || {
        handle.interrupt_for_daemon(run)
    });
    let Err(refusal) = interrupted.map_err(String::from) else {
        return Ok(());
    };
    // The turn already ended, perhaps at an earlier request of this update,
    // and its outcome is on its way. The mark stays, so a daemon lost before
    // that outcome is recorded still settles the run as the update's; the
    // outcome ends the mark. The update observes the next turn afresh.
    if refusal == chat::runtime::RUN_NO_LONGER_ACTIVE {
        return Ok(());
    }
    // The provider would not stop a turn still under way, which goes on as
    // before, so a later restart must not take it for the update's.
    if let Some(run) = run
        && let Err(error) = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear_update_suspension(run)
    {
        tracing::warn!(%error, %run, "could not withdraw the update's mark on a run it did not stop");
    }
    Err(refusal)
}

const NO_LIVE_PROVIDER: &str = "The agent's provider is no longer live";

/// The live provider of an open agent whose requests the caller may answer,
/// and the agent's latest run.
fn answerable_provider(
    host: &SharedHost,
    authority: &Authority,
    id: AgentId,
) -> Result<(Agent, Run, chat::runtime::Handle), String> {
    let (agent, run) = answerable_status(host, authority, id)?;
    if agent.closed {
        return Err("The agent is closed".into());
    }
    let Some(HostedSession::Chat(session)) = &agent.session else {
        return Err("The agent has no live provider to control".into());
    };
    let handle = host
        .chat_presentation()
        .non_completed_handle_for_process(session)
        .ok_or_else(|| no_live_provider(host, session))?;
    Ok((agent, run, handle))
}

/// Why nothing can control the provider of `session`. That of a held agent
/// still runs, so it says what is wrong and how to reach it.
fn no_live_provider(host: &SharedHost, session: &chat::Session) -> String {
    let state = host.lock().unwrap_or_else(|p| p.into_inner());
    super::recovery_admission::admit_original(&state, session.id)
        .map_or_else(|held| held.message, |()| NO_LIVE_PROVIDER.into())
}

/// Whether answering a request of `kind` can grant the agent something.
/// Approving a tool request or consenting to what a tool asks does, and so
/// does any question of a provider that asks its tool approvals as
/// questions. An owner below nothing-asks may not give such an answer, so a
/// person gives it in cagents on the owner's behalf, without taking the agent
/// over.
pub(super) fn answer_grants(provider: crate::agent::Provider, kind: chat::RequestKind) -> bool {
    match kind {
        chat::RequestKind::Approval | chat::RequestKind::Consent | chat::RequestKind::Plan => true,
        chat::RequestKind::Question => provider.approves_through_questions(),
    }
}

/// Whether `command` answers one of the agent's pending requests that can
/// grant it something: a person's answer the agent's owner may need, rather
/// than a person taking the agent's controls.
pub(super) fn answers_grant(
    handle: &chat::runtime::Handle,
    provider: crate::agent::Provider,
    command: &Command,
) -> bool {
    let Some(request_id) = command.answered_request() else {
        return false;
    };
    refresh_retained_requests(handle);
    handle
        .requests()
        .iter()
        .any(|request| request.id == request_id && answer_grants(provider, request.kind))
}

/// The answer `action` is to `request`, or why it is none.
fn offered<'a>(request: &'a chat::Request, action: &str) -> Result<&'a chat::Choice, String> {
    let choice = request.actions.iter().find(|choice| choice.id == action);
    choice.ok_or_else(|| {
        let actions: Vec<_> = request.actions.iter().map(|c| c.id.as_str()).collect();
        format!(
            "Request {} accepts the actions {}",
            request.id,
            actions.join(", ")
        )
    })
}

/// Resolves each answer's field name against `request.fields`, matching an
/// exact `field.id` first and then an unambiguous `field.label` (exact case
/// first, then ASCII case-insensitive). Answers that resolve to the same
/// canonical `field.id` merge their values in order.
fn resolve_answer_fields(
    request: &chat::Request,
    answers: Vec<chat::Answer>,
) -> Result<Vec<chat::Answer>, String> {
    let mut resolved: Vec<chat::Answer> = Vec::with_capacity(answers.len());
    for answer in answers {
        let field = resolve_answer_field(request, &answer.field)?;
        match resolved
            .iter_mut()
            .find(|existing| existing.field == field.id)
        {
            Some(existing) => existing.values.extend(answer.values),
            None => resolved.push(chat::Answer {
                field: field.id.clone(),
                values: answer.values,
            }),
        }
    }
    Ok(resolved)
}

fn resolve_answer_field<'a>(
    request: &'a chat::Request,
    name: &str,
) -> Result<&'a chat::Field, String> {
    if let Some(field) = request.fields.iter().find(|field| field.id == name) {
        return Ok(field);
    }
    let exact_labels: Vec<&chat::Field> = request
        .fields
        .iter()
        .filter(|field| {
            let label = field.label.trim();
            !label.is_empty() && label == name
        })
        .collect();
    match exact_labels.as_slice() {
        [only] => return Ok(*only),
        [] => {}
        many => return Err(ambiguous_field_error(request, name, many)),
    }
    let ci_labels: Vec<&chat::Field> = request
        .fields
        .iter()
        .filter(|field| {
            let label = field.label.trim();
            !label.is_empty() && label.eq_ignore_ascii_case(name)
        })
        .collect();
    match ci_labels.as_slice() {
        [only] => Ok(*only),
        [] => Err(unknown_field_error(request, name)),
        many => Err(ambiguous_field_error(request, name, many)),
    }
}

fn ambiguous_field_error(request: &chat::Request, name: &str, matches: &[&chat::Field]) -> String {
    let keys: Vec<String> = matches
        .iter()
        .map(|field| crate::process::shell_quote(&field.id))
        .collect();
    format!(
        "Request {} has multiple fields labeled {name}; use the full field key: {}",
        request.id,
        keys.join(", ")
    )
}

fn unknown_field_error(request: &chat::Request, name: &str) -> String {
    if request.fields.is_empty() {
        return format!(
            "Request {} has no field {name} (this request takes no fields)",
            request.id
        );
    }
    let accepted: Vec<String> = request
        .displayed_field_keys()
        .map(|(_, key, _)| crate::process::shell_quote(key))
        .collect();
    let noun = if accepted.len() == 1 {
        "field"
    } else {
        "fields"
    };
    format!(
        "Request {} has no field {name}; accepted {noun}: {}",
        request.id,
        accepted.join(", ")
    )
}

/// Whether answering `request` with `choice` lasts past that request, which
/// an agent that is asked itself doesn't decide. A plan's modes aren't
/// counted: an agent approves one only into a mode it could start its child
/// in.
fn answer_lasts(request: &chat::Request, choice: &chat::Choice) -> bool {
    request.kind != chat::RequestKind::Plan
        && !crate::automations::prompts::may_choose(request, choice)
}

/// A retained provider reports its run Waiting through the durable outbox,
/// which can overtake the proxy's cached metadata, so a caller reading a
/// Waiting run's requests refreshes that metadata first. A failed refresh
/// leaves the cached requests, which the actor's own pump keeps converging.
fn refresh_retained_requests(handle: &chat::runtime::Handle) {
    let _ = handle.refresh_retained_state();
}

/// Pending requests as a caller may see them: a secret field's prefilled
/// value is never sent back out of the provider. [`Answers::offer`] then
/// leaves the answers the caller may give.
fn displayed_requests(handle: &chat::runtime::Handle) -> Vec<chat::Request> {
    let mut requests = handle.requests();
    hide_secrets(&mut requests);
    requests
}

/// Pending requests filtered to the answers `answers` permits.
fn offered_requests(handle: &chat::runtime::Handle, answers: &Answers) -> Vec<chat::Request> {
    let mut requests = displayed_requests(handle);
    for request in &mut requests {
        answers.offer(request);
    }
    requests
}

fn hide_secrets(requests: &mut [chat::Request]) {
    for field in requests.iter_mut().flat_map(|request| &mut request.fields) {
        if field.secret {
            field.initial.clear();
        }
    }
}

/// The background subagents of a conversation whose turn has ended, where its
/// provider can stop each on its own. One that waits for a decision keeps the
/// conversation busy with no turn under way; a turn that is under way needs
/// an interrupt of its own.
fn subagents_left_running(handle: &chat::runtime::Handle) -> Vec<String> {
    let stops = handle.background_stops();
    let waits_on_subagent =
        || !handle.requests().is_empty() && handle.parent_turn_active() != Some(true);
    if stops.separately && (!stops.turn || waits_on_subagent()) {
        stops.subagents
    } else {
        Vec::new()
    }
}

/// Stops each of `subagents`, going on past one that can't be stopped so the
/// rest still are, and says why that one wasn't.
fn stop_subagents(handle: &chat::runtime::Handle, subagents: Vec<String>) -> Result<(), String> {
    let mut stopped = Ok(());
    for id in subagents {
        let stop = handle.command(Command::StopSubagent { id });
        stopped = stopped.and(stop);
    }
    stopped
}

/// Stops the background subagents that an interrupt asked to include them
/// left running, or says that they go on. Claude Code's interrupt takes them
/// with the turn; another provider's may end the turn alone.
fn stop_included_subagents(
    provider: crate::agent::Provider,
    handle: &chat::runtime::Handle,
) -> Result<(), String> {
    if provider == crate::agent::Provider::Claude || handle.background_stops().with_turn {
        return Ok(());
    }
    stop_remaining_subagents(provider, handle, "The turn was interrupted")
}

/// Stops the background subagents still at work where no interrupt took them,
/// or says that they go on although `done` was.
fn stop_remaining_subagents(
    provider: crate::agent::Provider,
    handle: &chat::runtime::Handle,
    done: &str,
) -> Result<(), String> {
    let stops = handle.background_stops();
    if stops.subagents.is_empty() {
        return Ok(());
    }
    if stops.separately {
        return stop_subagents(handle, stops.subagents)
            .map_err(|error| format!("{done}, but not every subagent was stopped: {error}"));
    }
    Err(format!(
        "{done}, but {} can't stop its background subagents. {}",
        provider.label(),
        handle.work_hold().subagents().detail()
    ))
}

/// What an interrupt did where the provider had no turn of the agent's to end.
const PROMPT_WITHDRAWN: &str = "The prompt was withdrawn unsent";
const WAITING_CANCELLED: &str = "What was waiting was cancelled";

/// `error`, with the prompts that were withdrawn although it failed.
fn noting_withdrawn(error: String, withdrawn: usize) -> String {
    if withdrawn == 0 {
        return error;
    }
    format!(
        "{}. The {withdrawn} prompt(s) waiting behind it were withdrawn unsent",
        error.trim_end_matches('.')
    )
}

/// Interrupts or answers an agent's provider without a console. Its owner
/// acts as the agent's caller, not as a person taking it over, so the agent
/// stays under its owner's control afterwards. An owner below Full approvals
/// acts only on its own active run: once a person has taken the agent over,
/// its turns and the questions they raise are that person's.
///
/// A run settles when its main turn ends, while a background subagent may
/// still wait on a decision. Such an owner may still turn that down, since a
/// refusal authorizes no work, but approving it needs an active run.
///
/// The person answers and stops any agent, whoever started it and whether or
/// not they took it over, as they do in its pane: a console refuses what is
/// kept for later chats and sends them here. The daemon proves who they are,
/// since a process it hosts can't connect without its session's authority
/// unless the person typed it in a shell of theirs. A session on this computer
/// with Full approvals may too, as the agent it is. Neither takes the agent
/// from its owner, and both reach a chat no agent record is of by its session
/// ID.
///
/// The requests still waiting come back, with what an interrupt did to the
/// agent's queue.
fn control(
    host: &SharedHost,
    authority: &Authority,
    id: AgentId,
    command: crate::agent_execution::Control,
) -> Result<(Vec<chat::Request>, Interrupted), String> {
    use crate::agent_execution::Control;
    let mut interrupted = Interrupted::default();
    let answerer = Answerer::of(host, authority)?;
    let plain = plain_chat(host, authority, id)?;
    // Ownership first, so a caller cannot make the daemon keep a gate for an
    // agent it does not own.
    let stranger = match &plain {
        Some(_) => match answerer.origin {
            Origin::Child { parent } if !answerer.person => Some(parent),
            _ => None,
        },
        None => answerer.stranger_to(&answerable_status(host, authority, id)?.0),
    };
    let gate = agent_gate(host, id);
    let mut dispatch = gate.lock().unwrap_or_else(|p| p.into_inner());
    // Waiting for the gate can take long enough for its approvals to change.
    let answerer = Answerer::of(host, authority)?;
    if plain.is_some() && !answerer.reaches_any() {
        return Err(answerer.refusal("This caller does not own the chat"));
    }
    let taken_over = plain.is_none()
        && registry(host)?
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .agent_is_interactive(id)?;
    if taken_over && !answerer.reaches_any() {
        return Err(settings::TAKEN_OVER.into());
    }
    // A turn the owner stops stays stopped, even one a confirmed update stops
    // too, and a run waiting to carry on such a turn ends with it, whether or
    // not a provider is running to interrupt.
    let forgone = plain.is_none() && matches!(command, Control::Interrupt { .. }) && {
        forgo_continuations(host, &registry(host)?, id)?.any()
    };
    // Why the turn of a provider that still runs can't be stopped.
    let mut unreachable = None;
    // With no provider live to interrupt, as while its conversation is opened
    // again, the interrupt still stands and withdraws what the owner queued.
    let (target, handle) = match plain {
        Some((session, handle)) => (Target::Chat(session), Some(handle)),
        None => match answerable_provider(host, authority, id) {
            Ok((agent, run, handle)) => (Target::Agent(agent, run), Some(handle)),
            Err(_) if forgone => {
                let (agent, run) = answerable_status(host, authority, id)?;
                (Target::Agent(agent, run), None)
            }
            Err(error) if matches!(command, Control::Interrupt { .. }) => {
                let (agent, run) = answerable_status(host, authority, id)?;
                if agent.closed {
                    return Err(error);
                }
                // `has_no_process` knows only of chats.
                let runs = matches!(agent.session, Some(HostedSession::Terminal(_)))
                    || !has_no_process(host, &agent)?;
                unreachable = runs.then_some(error);
                (Target::Agent(agent, run), None)
            }
            Err(error) => return Err(error),
        },
    };
    if let Some(by) = stranger {
        let request = match command {
            Control::Interrupt { .. } => "agent interrupt",
            Control::Answer { .. } => "agent answer",
        };
        terminals::attribute(by, request, target.session());
    }
    let answered = match command {
        Control::Interrupt {
            including_subagents,
        } => {
            let who = match caller(host, authority)? {
                (_, Some(session)) if !presenter::person_in(authority, session) => Who::Owner,
                // A linked computer's session has none here, and is no
                // more the person than one here is.
                _ if super::device_trust::is_peer_capability(authority) => Who::Owner,
                _ => Who::Person,
            };
            let by = match who {
                Who::Person => chat::StopCause::Person,
                _ => answerer.stop_cause(host),
            };
            let (agent, run) = match (&target, &handle) {
                (Target::Agent(agent, run), _) => (agent, run),
                (Target::Chat(session), Some(handle)) => {
                    interrupt_chat(host, session, handle, who, &by, including_subagents)?;
                    let answers = Answers::of(host, authority, &target)
                        .unwrap_or_else(|_| Answers::least(target.provider()));
                    return Ok((offered_requests(handle, &answers), interrupted));
                }
                (Target::Chat(_), None) => return Err(NO_LIVE_PROVIDER.into()),
            };
            if let Some(HostedSession::Chat(session)) = &agent.session {
                continuation::interrupted_by(host, session.id, who);
            }
            // An owner's interrupt stops all of its work, so the prompts it
            // queued behind the current run are withdrawn unsent. Anyone
            // else's leaves the queue as it is, as the person's Stop in the
            // pane does, and so does an owner's once a person took the agent
            // over, whose prompts may be among them. Messages others sent
            // stay queued as runs, in order, and still arrive once the
            // interrupted turn ends.
            let withdraws = agent.origin == answerer.origin && (answerer.person || !taken_over);
            let registry = registry(host)?;
            let (unfinished, queued) = {
                let store = registry.lock().unwrap_or_else(|p| p.into_inner());
                let unfinished = store.unfinished_agent_runs(id)?;
                let queued = unfinished
                    .iter()
                    .map(|run| {
                        Ok(match store.agent_run_is_queued(run.id)? {
                            false => Queued::No,
                            true if store.run_is_message(run.id)? => Queued::Message,
                            true => Queued::Prompt,
                        })
                    })
                    .collect::<Result<Vec<_>, String>>()?;
                (unfinished, queued)
            };
            #[derive(PartialEq)]
            enum Queued {
                No,
                Prompt,
                Message,
            }
            let active = unfinished
                .iter()
                .zip(&queued)
                .find_map(|(run, queued)| (*queued == Queued::No).then_some(run.id));
            // What it left in the background outlives its run, and has no
            // turn left for an interrupt to end.
            let left_running = handle
                .as_ref()
                .filter(|_| active.is_none())
                .map(subagents_left_running)
                .unwrap_or_default();
            let stops_subagents = including_subagents && !left_running.is_empty();
            // The provider also starts turns by itself, as when its background
            // work ends, and those belong to no run.
            let own_turn = active.is_none()
                && handle
                    .as_ref()
                    .is_some_and(|handle| handle.parent_turn_active() == Some(true));
            // With nothing under way, what waits for its turn stays.
            let only_waits = !withdraws
                && !run.state.is_terminal()
                && handle.as_ref().is_none_or(|h| h.is_idle());
            // An earlier Stop may have withdrawn a newer prompt while the
            // provider still owns the preceding run.
            if (run.state.is_terminal() || only_waits)
                && !forgone
                && active.is_none()
                && !own_turn
                && !stops_subagents
            {
                if let Some(error) = unreachable {
                    return Err(error);
                }
                let mut error = if only_waits {
                    match agent.origin {
                        Origin::Automation { .. } => "The agent has no active run; its automation's next waits to start. `cagents automation cancel` cancels it",
                        _ => "The agent has no active run; its next waits to start. Only its owner can withdraw that, or close the agent to end it",
                    }
                    .to_owned()
                } else {
                    format!("The agent has no active run; its latest is {:?}", run.state)
                };
                if let Some(handle) = handle.as_ref().filter(|_| !left_running.is_empty()) {
                    error = format!(
                        "{error}. {} Use --including-subagents to stop what it left running.",
                        handle.work_hold().subagents().detail()
                    );
                }
                return Err(error);
            }
            for (run, queued) in unfinished.iter().zip(queued) {
                match queued {
                    Queued::Prompt if withdraws => {
                        if finish_failure_registry(
                            &registry,
                            run.id,
                            State::Cancelled,
                            WITHDRAWN.into(),
                            None,
                        ) {
                            interrupted.withdrawn.push(run.id);
                        }
                    }
                    Queued::Prompt | Queued::Message => {
                        interrupted.next.get_or_insert(run.id);
                    }
                    Queued::No => {}
                }
            }
            let withdrawn = interrupted.withdrawn.len();
            if withdrawn > 0 {
                announce(host, &registry);
            }
            // The queue is already withdrawn, so a failure says so too.
            let stopped = |error: String| noting_withdrawn(error, withdrawn);
            let chat = match &agent.session {
                Some(HostedSession::Chat(session)) => Some(session.id),
                _ => None,
            };
            match (active, &handle) {
                (Some(active), handle) => {
                    if let Some(by) = stranger {
                        note_stopped_by(host, &[active], Some(by));
                    }
                    if withdraw_undelivered(host, &mut dispatch, Some(active))? {
                        // The provider has no turn of this run to end, but an
                        // earlier one may have left subagents running.
                        if including_subagents && let Some(handle) = handle {
                            stop_remaining_subagents(agent.spec.provider, handle, PROMPT_WITHDRAWN)
                                .map_err(stopped)?;
                        }
                    } else {
                        let handle = handle.as_ref().ok_or_else(|| {
                            // Its process just ended, or can't be reached: once
                            // it is found gone, the run doesn't go on.
                            if let Some(chat) = chat {
                                super::unfinished::ask_agent_to_stop(host, chat, true);
                            }
                            stopped(unreachable.unwrap_or_else(|| NO_LIVE_PROVIDER.into()))
                        })?;
                        let stop = super::unfinished::stopping(host, chat, handle, || {
                            handle.interrupt_owned(
                                Some(active),
                                including_subagents,
                                Some(by.clone()),
                            )
                        });
                        // Only a refused stop surely stopped nothing.
                        let refused = matches!(stop, Err(chat::runtime::Rejection::Refused(_)));
                        let ended_turn = match stop.map_err(String::from) {
                            // A dispatcher claimed the run to carry on an
                            // update's stopped turn, and has yet to send
                            // anything: it finds the turn forgone, and
                            // sends nothing.
                            Err(error)
                                if error == chat::runtime::RUN_NO_LONGER_ACTIVE
                                    && registry
                                        .lock()
                                        .unwrap_or_else(|p| p.into_inner())
                                        .agent_run_continuation_forgone(active)? =>
                            {
                                false
                            }
                            stop => {
                                if refused && stranger.is_some() {
                                    note_stopped_by(host, &[active], None);
                                }
                                stop.map_err(stopped)?;
                                true
                            }
                        };
                        if including_subagents {
                            if ended_turn {
                                stop_included_subagents(agent.spec.provider, handle)
                            } else {
                                stop_remaining_subagents(
                                    agent.spec.provider,
                                    handle,
                                    WAITING_CANCELLED,
                                )
                            }
                            .map_err(stopped)?;
                        }
                    }
                }
                (None, Some(handle)) if stops_subagents => {
                    stop_subagents(handle, left_running).map_err(stopped)?;
                }
                // A turn no run started, which withdrawn prompts may have
                // waited on.
                (None, Some(handle)) if !handle.is_idle() => {
                    super::unfinished::stopping(host, chat, handle, || {
                        handle.interrupt_owned(None, including_subagents, Some(by.clone()))
                    })
                    .map_err(|error| stopped(error.into()))?;
                    if including_subagents {
                        stop_included_subagents(agent.spec.provider, handle).map_err(stopped)?;
                    }
                }
                (None, Some(handle)) if including_subagents => {
                    stop_remaining_subagents(agent.spec.provider, handle, WAITING_CANCELLED)
                        .map_err(stopped)?;
                }
                (None, _) => {
                    if let Some(error) = unreachable {
                        return Err(stopped(error));
                    }
                }
            }
            None
        }
        Control::Answer {
            request_id,
            action,
            answers,
        } => {
            let handle = handle.as_ref().ok_or(NO_LIVE_PROVIDER)?;
            refresh_retained_requests(handle);
            let requests = handle.requests();
            let request = requests
                .iter()
                .find(|request| request.id == request_id)
                .ok_or(chat::PROMPT_GONE)?;
            let choice = offered(request, &action)?;
            let answers = resolve_answer_fields(request, answers)?;
            let policy = Answers::of(host, authority, &target)?;
            let rights = policy.rights();
            let allowed = policy.allowed(request, choice, &answers);
            if let Allowed::No(why) = allowed {
                return Err(why);
            }
            let widens = answer_widens(request, &action);
            // An owner gives no more than it may, so only another agent's
            // answer can.
            let given = stranger
                .and_then(|_| ownership::widening(target.provider(), request, choice, &answers));
            let command = Command::Answer {
                request_id: request_id.clone(),
                action,
                answers,
            };
            let synchronization = super::chat::retained_actor::AnswerSync::capture(host, handle)?;
            if answerer.person
                && super::automations::prompts::tells(&command)
                && let Some(chat) = target.session()
            {
                host.services().written().note(host, chat);
            }
            if let Allowed::IfRefusing(why) = allowed {
                handle.decline_answer(command).map_err(|error| {
                    if error != chat::runtime::NOT_A_DECLINE {
                        return error;
                    }
                    why
                })?;
            } else {
                let chat = target.session().ok_or(NO_LIVE_PROVIDER)?;
                // What is allowed for longer in an automation's chat isn't for
                // its next run.
                if let Target::Agent(agent, _) = &target
                    && matches!(agent.origin, Origin::Automation { .. })
                    && widens
                {
                    kept_chat::note_use(host, &registry(host)?, agent, Did::Allowed, None)?;
                }
                let answer = || {
                    submit_answer(host, chat, handle, widens, || {
                        if widens {
                            rights.still_hold(host, authority)?;
                        }
                        if policy.is_limited() {
                            handle.answer_by_agent(command)
                        } else {
                            handle.try_command(command)
                        }
                    })
                };
                match (&target, given) {
                    (Target::Agent(agent, _), Some(given)) => {
                        ownership::widen(host, agent, given, answer)?;
                    }
                    _ => answer()?,
                }
            }
            if let Some(synchronization) = synchronization {
                torture_fault::hit(torture_fault::APPROVAL_AFTER_PROVIDER_BEFORE_SYNC);
                synchronization.complete(host).map_err(|error| format!(
                    "The answer was accepted, but its durable run state is unconfirmed: {error}. Do not repeat the answer."
                ))?;
            }
            Some(request_id)
        }
    };
    // An answered request is no longer the caller's to answer, even before the
    // provider has dropped it.
    let mut requests = match handle.as_ref() {
        Some(handle) => {
            // The control is done, so failing to read what the caller may
            // answer next is no failure of it. It may have ended the run.
            let provider = target.provider();
            let answers = match &target {
                Target::Chat(_) => Answers::of(host, authority, &target),
                Target::Agent(_, _) => {
                    answerable_status(host, authority, id).and_then(|(agent, run)| {
                        Answers::of(host, authority, &Target::Agent(agent, run))
                    })
                }
            }
            .unwrap_or_else(|_| Answers::least(provider));
            offered_requests(handle, &answers)
        }
        None => Vec::new(),
    };
    requests.retain(|request| Some(&request.id) != answered.as_ref());
    Ok((requests, interrupted))
}

/// What [`control`] acts on.
// One exists per request, on its stack.
#[allow(clippy::large_enum_variant)]
enum Target {
    Agent(Agent, Run),
    /// A conversation no agent record is of; see [`plain_chat`].
    Chat(chat::Session),
}

impl Target {
    fn provider(&self) -> crate::agent::Provider {
        match self {
            Self::Agent(agent, _) => agent.spec.provider,
            Self::Chat(session) => session.launch.provider,
        }
    }

    fn session(&self) -> Option<TerminalId> {
        match self {
            Self::Agent(agent, _) => agent.session.as_ref().map(HostedSession::id),
            Self::Chat(session) => Some(session.id),
        }
    }
}

/// Stops what a conversation no agent record is of is doing, as `who`, whom
/// its marker names as `by`.
fn interrupt_chat(
    host: &SharedHost,
    session: &chat::Session,
    handle: &chat::runtime::Handle,
    who: Who,
    by: &chat::StopCause,
    including_subagents: bool,
) -> Result<(), String> {
    continuation::interrupted_by(host, session.id, who);
    let left_running = subagents_left_running(handle);
    if !left_running.is_empty() && including_subagents {
        return stop_subagents(handle, left_running);
    }
    if !left_running.is_empty() {
        return Err(format!(
            "The chat has no turn under way. {} Use --including-subagents to stop what it left running.",
            handle.work_hold().subagents().detail()
        ));
    }
    if handle.is_idle() {
        return Err("The chat isn't working on anything".into());
    }
    super::unfinished::stopping(host, Some(session.id), handle, || {
        handle.interrupt_owned(None, including_subagents, Some(by.clone()))
    })
    .map_err(String::from)?;
    if including_subagents {
        stop_included_subagents(session.launch.provider, handle)?;
    }
    Ok(())
}

/// Interrupts an agent as [`control`] does, and says which prompts of
/// the owner's it withdrew and which waiting message runs next.
pub(in crate::host) fn interrupt(
    host: &SharedHost,
    authority: &Authority,
    agent: AgentId,
    including_subagents: bool,
) -> Result<Interrupted, String> {
    let command = crate::agent_execution::Control::Interrupt {
        including_subagents,
    };
    control(host, authority, agent, command).map(|(_, interrupted)| interrupted)
}

/// What each open agent whose status the caller may read lost when it
/// stopped, those it didn't start included, unless it still has a run
/// to go on with by itself; see [`crate::terminal_ipc::named::AgentsLost`].
pub(in crate::host) fn losses(
    host: &SharedHost,
    authority: &Authority,
) -> Result<Vec<crate::terminal_ipc::named::AgentLost>, String> {
    let answerer = Answerer::of(host, authority)?;
    let Some(unfinished) = host.services().unfinished() else {
        return Ok(Vec::new());
    };
    let owner = (!answerer.reaches_any()).then_some(&answerer.origin);
    let registry = registry(host)?;
    let agents = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agents(owner)?;
    let mut losses = Vec::new();
    for agent in agents {
        let Some(HostedSession::Chat(session)) = &agent.session else {
            continue;
        };
        if !answerer.may_answer(&agent) {
            continue;
        }
        let Some(why) = unfinished.lost(session) else {
            continue;
        };
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let Some((run, state)) = registry.standing_agent_run_state(agent.id)? else {
            continue;
        };
        if !state.is_terminal() {
            continue;
        }
        let exit = if state == State::Failed {
            registry
                .agent_run(run)?
                .result
                .diagnostic
                .as_deref()
                .and_then(crate::agent_execution::ProviderExit::said_in)
        } else {
            None
        };
        losses.push(crate::terminal_ipc::named::AgentLost {
            agent: agent.id,
            why,
            name: agent.name,
            exit: exit.map(|exit| exit.to_string()),
        });
    }
    Ok(losses)
}

/// Why an agent may only refuse `request` rather than give it `choice`, and
/// what to do instead: its provider marks it for a person, this version of
/// cagents can't read all of it, or the agent is `limited` to its own mode, in which it is asked itself.
fn withheld_from_agent(
    request: &chat::Request,
    choice: &chat::Choice,
    answers: &[chat::Answer],
    provider: crate::agent::Provider,
    limited: bool,
) -> Option<String> {
    const INSTEAD: &str = "Refuse it, or ask the person to answer it in the child's pane in cagents; the child stays yours.";
    if request.is_marked_for_a_person() {
        let why = if request.is_unread() {
            "cagents can't read everything it says".to_owned()
        } else {
            format!("{} marks it for a person", provider.label())
        };
        return Some(format!(
            "{} other than to refuse it, as {why}. {INSTEAD}",
            chat::PERSON_ONLY
        ));
    }
    if !limited {
        return None;
    }
    if request.only_a_person_answers() {
        return Some(format!(
            "{} other than to refuse it, as this agent doesn't run with full access. {INSTEAD}",
            chat::PERSON_ONLY
        ));
    }
    let lasting = if answer_lasts(request, choice) {
        choice
    } else {
        crate::automations::prompts::lasting_choice(request, answers)?
    };
    let label = answers::choice_label(lasting);
    Some(format!(
        "The answer {}{label} lasts past this request, which this agent can't give as it doesn't run with full access. Choose one that answers only this request, or ask the person to answer it in cagents; the child stays yours.",
        lasting.id
    ))
}

enum ConsoleError {
    Known(String),
    Uncertain(String),
}

impl ConsoleError {
    fn run_failure(self) -> (State, String) {
        match self {
            Self::Known(message) => (State::Failed, message),
            Self::Uncertain(message) => (State::Interrupted, message),
        }
    }
}

impl From<String> for ConsoleError {
    fn from(message: String) -> Self {
        Self::Known(message)
    }
}

impl From<&str> for ConsoleError {
    fn from(message: &str) -> Self {
        Self::Known(message.into())
    }
}

fn create_console(
    host: &SharedHost,
    registry: &SharedRegistry,
    agent: AgentId,
    session: &chat::Session,
    handle: &chat::runtime::Handle,
    preserve_output: bool,
) -> Result<(), ConsoleError> {
    enum PairedConsole {
        Live(Box<crate::model::TerminalSession>),
        ExitedAttached(
            Box<crate::model::TerminalSession>,
            crate::terminal::TerminalHandle,
        ),
        ExitedDetached(crate::terminal::TerminalHandle),
    }
    let paired_state = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        state
            .chats
            .get(&session.id)
            .filter(|record| record.handle().same_actor(handle))
            .and_then(|record| {
                let paired = record.paired_terminal.as_ref()?;
                let terminal = record.session().terminal;
                let matching_agent = terminal.as_deref().is_some_and(|terminal| {
                    terminal.id == session.id
                        && crate::agent_execution::console_agent(&terminal.launch) == Some(agent)
                });
                let attached = state
                    .terminals
                    .get(&session.id)
                    .filter(|term| term.handle.same_worker(paired));
                match (attached, paired.is_completed(), matching_agent) {
                    (Some(_), false, true) => terminal.map(PairedConsole::Live),
                    (Some(term), true, _)
                        if crate::agent_execution::console_agent(&term.session.launch)
                            == Some(agent) =>
                    {
                        Some(PairedConsole::ExitedAttached(
                            Box::new(term.session.clone()),
                            paired.clone(),
                        ))
                    }
                    (None, true, _) if terminal.is_none() || matching_agent => {
                        Some(PairedConsole::ExitedDetached(paired.clone()))
                    }
                    _ => None,
                }
            })
    };
    match paired_state {
        Some(PairedConsole::Live(existing_console)) => {
            let bound = {
                let mut store = registry.lock().unwrap_or_else(|p| p.into_inner());
                let current = store.agent(agent)?;
                if current.console.is_none() {
                    let expected = current.session.ok_or("Provider binding disappeared")?;
                    store.bind_agent_console(agent, &expected, *existing_console)?;
                    true
                } else {
                    false
                }
            };
            if bound {
                announce(host, registry);
                if let Some(titles) = host.services().channel_titles() {
                    titles.offer(super::workspace::titles::Target::Terminal(session.id));
                }
            }
            return Ok(());
        }
        Some(PairedConsole::ExitedAttached(stale_console, stale_worker)) => {
            if registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .agent(agent)?
                .console
                .is_some()
            {
                return Ok(());
            }
            let mut alone = handle.confirmed_source(session)?;
            alone.terminal = None;
            consoles::end(host, handle, alone, &stale_console, &stale_worker)
                .map_err(ConsoleError::Uncertain)?;
        }
        Some(PairedConsole::ExitedDetached(stale_worker)) => {
            if registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .agent(agent)?
                .console
                .is_some()
            {
                return Ok(());
            }
            let mut alone = handle.confirmed_source(session)?;
            alone.terminal = None;
            handle
                .update_native_source(alone, None, None)
                .map_err(|rollback| {
                    ConsoleError::Uncertain(format!(
                        "console ownership rollback is unconfirmed: {rollback}. Its cleanup proof and pair were retained."
                    ))
                })?;
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(record) = state.chats.get_mut(&session.id).filter(|record| {
                record.handle().same_actor(handle)
                    && record
                        .paired_terminal
                        .as_ref()
                        .is_some_and(|paired| paired.same_worker(&stale_worker))
            }) {
                record.set_terminal(None);
                record.console_recipe = None;
                record.paired_terminal = None;
            }
        }
        None => {}
    }
    super::chat::end_unpaired_console(host, session.id, agent)?;
    let program = super::chat::matched_cli()?;
    let recipe = crate::model::LaunchRecipe {
        program: program
            .into_os_string()
            .into_string()
            .map_err(|_| "Console executable path is not UTF-8")?,
        arguments: vec!["agent".into(), "console".into(), agent.to_string()],
        working_directory: session.launch.recipe.working_directory.clone(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        let record = state
            .chats
            .get_mut(&session.id)
            .filter(|record| record.handle().same_actor(handle))
            .ok_or("The provider changed before opening its console")?;
        record.console_recipe = Some(recipe.clone());
    }
    let retained_before = handle.confirmed_source(session)?;
    let terminal = crate::model::TerminalSession {
        id: session.id,
        launch: recipe.clone(),
        continuity: crate::model::TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: None,
        },
        transcript_path: preserve_output
            .then(|| crate::terminal::transcript_path(session.id))
            .flatten(),
        resume_hint: None,
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
    };
    let (descriptor, console_handle) = super::state::spawn_terminal_view_owned(
        host,
        EXECUTION_CLIENT,
        terminal,
        crate::terminal_ipc::TerminalSpawnOptions {
            initially_visible: false,
            ..Default::default()
        },
        None,
        true,
    )
    .map_err(|error| error.message)?;
    // Publish the in-memory pair before the durable view: concurrent explicit
    // close must already know which terminal belongs to this exact actor.
    let publish = (|| {
        {
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            if !state
                .chats
                .get(&session.id)
                .is_some_and(|record| record.handle().same_actor(handle))
                || !state
                    .terminals
                    .get(&session.id)
                    .is_some_and(|record| record.handle.same_worker(&console_handle))
            {
                return Err("The exact provider or console changed before pairing".into());
            }
            let record = state.chats.get_mut(&session.id).expect("checked actor");
            record.set_terminal(Some(Box::new(descriptor.session.clone())));
            record.paired_terminal = Some(console_handle.clone());
        }
        let mut retained = retained_before.clone();
        retained.terminal = Some(Box::new(descriptor.session.clone()));
        handle.update_native_source(
            retained,
            Some(descriptor.session.launch.clone()),
            console_handle.holder_identity().cloned(),
        )?;
        {
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            if state
                .terminals
                .get(&session.id)
                .is_none_or(|record| !record.handle.same_worker(&console_handle))
            {
                return Err("The console changed before publishing its provider pairing".into());
            }
            let record = state
                .chats
                .get_mut(&session.id)
                .filter(|record| record.handle().same_actor(handle))
                .ok_or("The provider closed while publishing its console")?;
            record.set_terminal(Some(Box::new(descriptor.session.clone())));
            record.paired_terminal = Some(console_handle.clone());
        }
        let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let expected = registry
            .agent(agent)?
            .session
            .ok_or("Provider binding disappeared")?;
        registry.bind_agent_console(agent, &expected, descriptor.session.clone())?;
        Ok::<_, String>(())
    })();
    if let Err(error) = publish {
        consoles::end(
            host,
            handle,
            retained_before,
            &descriptor.session,
            &console_handle,
        )
        .map_err(|end| ConsoleError::Uncertain(format!("{error}; {end}")))?;
        return Err(ConsoleError::Known(error));
    }
    announce(host, registry);
    if let Some(titles) = host.services().channel_titles() {
        titles.offer(super::workspace::titles::Target::Terminal(session.id));
    }
    Ok(())
}

/// Does what `peer`, a connection with the process the kernel names for it,
/// asks of the agent `id` through its console.
pub(super) fn console(
    host: &SharedHost,
    authority: &Authority,
    id: AgentId,
    command: crate::agent_execution::ConsoleCommand,
    peer: Option<(
        super::state::ClientId,
        crate::daemon::holder_registry::Process,
    )>,
) -> Result<crate::agent_execution::Reply, crate::agent_execution::AcceptanceError> {
    let (_, caller) = caller(host, authority)?;
    let registry = registry(host)?;
    let agent = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agent(id)?;
    let terminal = agent
        .console
        .as_ref()
        .ok_or("The console is not attached yet")?;
    // Only the console session itself, not its lineage, drives the agent.
    if agent.closed || caller != Some(terminal.id) {
        return Err("This session does not own the requested agent console".into());
    }
    let reads = matches!(command, crate::agent_execution::ConsoleCommand::Read { .. });
    let operator = Operator::of(host, authority, terminal.id, peer, reads);
    operate_console(host, authority, &registry, &agent, command, operator)
}

fn operate_console(
    host: &SharedHost,
    authority: &Authority,
    registry: &SharedRegistry,
    agent: &Agent,
    command: crate::agent_execution::ConsoleCommand,
    operator: Operator,
) -> Result<crate::agent_execution::Reply, crate::agent_execution::AcceptanceError> {
    use crate::agent_execution::{ConsoleCommand, ConsoleView, Reply};
    let id = agent.id;
    let terminal = agent
        .console
        .as_ref()
        .ok_or("The console is not attached yet")?;
    // A person at the console takes the agent over. An agent there leaves it
    // with whoever has it, and an automation's run ends as one either way.
    let claim = |run: Option<RunId>| -> Result<(), String> {
        let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        if operator == Operator::Person
            || matches!(agent.origin, Origin::Automation { .. })
            || registry.agent_is_interactive(id)?
        {
            registry.claim_agent_interaction(id, run)?;
        }
        Ok(())
    };
    let handle = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let record = state
            .chats
            .get(&terminal.id)
            .filter(|record| record.owns_execution_console())
            .ok_or("The exact paired provider console is unavailable")?;
        record.handle()
    };
    // Older console clients expressed interruption as a generic control.
    // Normalize it before claiming interactive ownership so a refused request
    // does not take over the agent or bypass the same dispatch safeguard.
    let command = match command {
        ConsoleCommand::Control(Command::Interrupt) => ConsoleCommand::Interrupt {
            including_subagents: false,
        },
        command => command,
    };
    match command {
        ConsoleCommand::Submit {
            prompt,
            idempotency_key,
        } => {
            let request = Submit {
                name: None,
                destination: Destination::Existing(id),
                prompt,
                idempotency_key,
            };
            // A console is a client too: a key in the courier's namespace
            // would claim a message's run before the courier delivers it.
            request.validate_client()?;
            let stops = super::unfinished::stops(host);
            let gate = agent_gate(host, id);
            let _dispatch = gate.lock().unwrap_or_else(|p| p.into_inner());
            let accepted = {
                let mut store = registry.lock().unwrap_or_else(|p| p.into_inner());
                // The person sees what was cut off, and goes on from it. An
                // agent here may not be the owner whose word that takes.
                let goes_on = operator == Operator::Person
                    && store
                        .previous_agent_acceptance(&agent.origin, &request)?
                        .is_none();
                let interrupted = if goes_on {
                    store.unacknowledged_interruption(id)?
                } else {
                    None
                };
                store.submit_agent_with_spec(
                    &agent.origin,
                    &request,
                    Selection {
                        waits_for_slot: true,
                        ..Default::default()
                    },
                    interrupted,
                    now(),
                )?
            };
            claim(Some(accepted.run.id))?;
            let who = match operator {
                Operator::Person => Who::Person,
                Operator::Typist(_) | Operator::Caller(_) => Who::Owner,
            };
            if who == Who::Person {
                host.services().written().note(host, terminal.id);
            }
            super::unfinished::wrote(host, terminal.id, who, stops);
            torture_fault::hit_if(
                accepted.created,
                torture_fault::AGENT_RUN_AFTER_COMMIT_BEFORE_START,
            );
            dispatch_accepted(host, accepted.clone())?;
            Ok(Reply::Accepted(accepted))
        }
        ConsoleCommand::Interrupt {
            including_subagents,
        } => {
            continuation::interrupted(host, terminal.id);
            let gate = agent_gate(host, id);
            let mut dispatch = gate.lock().unwrap_or_else(|p| p.into_inner());
            // The person's interrupt stands, even over a turn a confirmed
            // update stops too or one waiting to carry on.
            let forgone = forgo_continuations(host, registry, id)?;
            let provider = agent.spec.provider;
            // A prompt still on its way, or a run that waited to carry on,
            // ended with no turn to stop.
            let without_turn = if withdraw_undelivered(host, &mut dispatch, None)? {
                Some(PROMPT_WITHDRAWN)
            } else {
                (forgone.any() && handle.is_idle()).then_some(WAITING_CANCELLED)
            };
            if without_turn.is_none() {
                // An agent's own console stop is no one else's.
                let by = matches!(operator, Operator::Person).then_some(chat::StopCause::Person);
                super::unfinished::stopping(host, Some(terminal.id), &handle, || {
                    handle.interrupt_owned(None, including_subagents, by.clone())
                })
                .map_err(String::from)?;
            }
            let included = match without_turn {
                _ if !including_subagents => Ok(()),
                Some(done) => stop_remaining_subagents(provider, &handle, done),
                None => stop_included_subagents(provider, &handle),
            };
            claim(None)?;
            // What they stopped stays stopped, so the person has the agent
            // either way.
            included?;
            Ok(Reply::Console(None))
        }
        ConsoleCommand::Control(command) => {
            if !matches!(
                command,
                Command::Answer { .. }
                    | Command::RevisePlan { .. }
                    | Command::SetModel { .. }
                    | Command::SetPermissionMode { .. }
            ) {
                return Err("Use an accepted agent run to submit console prompts".into());
            }
            let gate = agent_gate(host, id);
            let _dispatch = gate.lock().unwrap_or_else(|p| p.into_inner());
            let mut widens = false;
            if let Command::Answer {
                request_id, action, ..
            } = &command
            {
                refresh_retained_requests(&handle);
                let requests = handle.requests();
                // One not known here can't be told to end with the chat.
                let request = requests
                    .iter()
                    .find(|request| request.id == *request_id)
                    .ok_or(chat::PROMPT_GONE)?;
                let choice = offered(request, action)?;
                widens = answer_widens(request, action);
                if let Some(withheld) = operator.withheld(id, agent.spec.provider, request, choice)
                {
                    if !withheld.may_decline {
                        return Err(withheld.refusal.into());
                    }
                    handle.decline_answer(command).map_err(|error| {
                        if error == chat::runtime::NOT_A_DECLINE {
                            withheld.refusal
                        } else {
                            error
                        }
                    })?;
                    return Ok(Reply::Console(None));
                }
            }
            if matches!(command, Command::SetPermissionMode { .. })
                && let Some(refusal) = operator.mode_withheld()
            {
                return Err(refusal.into());
            }
            let mode = match &command {
                Command::SetPermissionMode { mode } => Some(mode.clone()),
                _ => None,
            };
            if !matches!(command, Command::Answer { .. })
                && continuation::arriving(host, terminal.id)
            {
                return Err(continuation::SETTINGS_ON_THE_WAY.into());
            }
            let choosing = mode
                .as_ref()
                .map(|mode| continuation::choosing_mode(host, terminal.id, mode))
                .transpose()?;
            // Refused above, it changes nothing about whose agent this is.
            if !answers_grant(&handle, agent.spec.provider, &command)
                && let Err(error) = claim(None)
            {
                if let Some(choosing) = choosing {
                    choosing.undone(host);
                }
                return Err(error.into());
            }
            if operator == Operator::Person && super::automations::prompts::tells(&command) {
                host.services().written().note(host, terminal.id);
            }
            // Asking for another plan begins a turn, as a message does.
            let told = if matches!(command, Command::RevisePlan { .. }) {
                submit_work(Some(host), terminal.id, &handle, || {
                    handle.try_command(command)
                })
            } else if widens {
                submit_answer(host, terminal.id, &handle, true, || {
                    // The mode that arrived can be the agent's own.
                    if let Operator::Caller(rights) = operator
                        && rights != console_operator::Rights::of(host, authority)
                    {
                        return Err(Rejection::Refused(ANSWER_RIGHTS_CHANGED.into()));
                    }
                    handle.try_command(command)
                })
            } else {
                match command {
                    Command::SetPermissionMode { mode } if operator == Operator::Person => {
                        handle.choose_mode(mode)
                    }
                    command => handle.try_command(command),
                }
            };
            if let Err(error) = told {
                if let (Rejection::Refused(_), Some(choosing)) = (&error, choosing) {
                    choosing.refused(host);
                }
                return Err(String::from(error).into());
            }
            if let Some(mode) = mode {
                if operator == Operator::Person {
                    ownership::person_chose_mode(registry, id);
                }
                continuation::mode_chosen(host, terminal.id, &handle, mode);
            }
            Ok(Reply::Console(None))
        }
        ConsoleCommand::Read {
            after_generation,
            after_run,
        } => {
            let run = registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .latest_agent_run(id)?;
            // Only the console itself shows it to someone.
            if matches!(agent.origin, Origin::Automation { .. })
                && !matches!(operator, Operator::Caller(_))
                && after_run == Some((run.id, run.revision))
            {
                let state = host.lock().unwrap_or_else(|p| p.into_inner());
                if state.chats.get(&terminal.id).is_some_and(|record| {
                    record.owns_execution_console() && record.handle().same_attachment(&handle)
                }) {
                    state
                        .execution
                        .set_console_run_read(terminal.id, (run.id, run.revision));
                }
            }
            // The durable outcome can arrive after the last transcript update.
            // A transcript-only cursor must not hide completion or token usage.
            let cursor = (after_run == Some((run.id, run.revision)))
                .then_some(after_generation)
                .flatten();
            let Some(mut snapshot) = handle.snapshot(cursor) else {
                return Ok(Reply::Console(None));
            };
            // A console follows the end of the conversation, wherever a
            // reader of it has moved to.
            if snapshot.has_later
                && let Ok(newest) = handle.newest()
            {
                snapshot = newest;
            }
            let (text, truncated) = console_text(&snapshot, chat::now_ms().unwrap_or(0));
            let mut requests = snapshot.requests;
            hide_secrets(&mut requests);
            Ok(Reply::Console(Some(ConsoleView {
                generation: snapshot.generation,
                text,
                truncated,
                requests,
                ready: snapshot.ready,
                run,
            })))
        }
    }
}

/// How long a step runs before the console says so. Most finish sooner, and
/// their one line is enough; a long one would otherwise look like a hang.
const CONSOLE_RUNNING_AFTER_MILLIS: u64 = 5_000;
/// The longest line a provider notice prints in the console.
const CONSOLE_NOTICE_BYTES: usize = 200;

/// The newest console lines that fit the reply, and whether any were left out.
/// Items are kept or dropped whole, so a line the client printed never comes
/// back shorter. Only an item too long to fit at all is cut.
///
/// Every line ends in a newline except the one the provider is still writing:
/// the client holds that back until it is complete.
fn console_text(snapshot: &chat::Snapshot, now: u64) -> (String, bool) {
    let mut chunks = Vec::new();
    let mut remaining = crate::agent_execution::MAX_RESULT_BYTES;
    let mut truncated = snapshot.has_earlier;
    let paged_files = console_paged_files(snapshot);
    for item in snapshot.items.iter().rev() {
        let line = match paged_files.get(item.id.as_str()) {
            Some(0) => None,
            Some(1) => Some("Edited 1 more file\n".to_owned()),
            Some(files) => Some(format!("Edited {files} more files\n")),
            None => console_line(item, now),
        };
        let Some(mut text) = line else {
            continue;
        };
        if text.len() > remaining {
            truncated = true;
            if chunks.is_empty() {
                crate::agent_execution::truncate(&mut text, remaining);
                text.pop();
                text.push('\n');
                chunks.push(text);
            }
            break;
        }
        remaining -= text.len();
        chunks.push(text);
    }
    chunks.reverse();
    let mut text = chunks.concat();
    // A provider opens its next text block empty, which has no line to hold.
    let writing = snapshot.busy
        && snapshot.items.last().is_some_and(|item| {
            item.role == chat::Role::Assistant
                && matches!(
                    item.content,
                    chat::ItemContent::Text {
                        thinking: false,
                        ..
                    }
                )
                && console_line(item, now).is_some()
        });
    if writing {
        text.pop();
    }
    (text, truncated)
}

/// How many files each later part of a paged edit adds to those its earlier
/// parts named. A part names the files it has lines of, so a file can span parts.
fn console_paged_files(snapshot: &chat::Snapshot) -> std::collections::HashMap<&str, usize> {
    let mut named = std::collections::HashSet::new();
    let mut files = std::collections::HashMap::new();
    for item in &snapshot.items {
        let chat::ItemContent::Changes { changes, status } = &item.content else {
            continue;
        };
        let edit = chat::TranscriptPart::parse(&item.id).map_or(item.id.as_str(), |part| part.item);
        let added = changes
            .iter()
            .filter(|change| named.insert((edit, change.path.as_str())))
            .count();
        if item.continues_paged_item() && *status != chat::ToolStatus::Running {
            files.insert(item.id.as_str(), added);
        }
    }
    files
}

/// What the provider's harness said about the session, as one unlabelled line,
/// the way the native chat recesses it. Adapters file command output and whole
/// protocol frames under this role, so only the start of plain text is shown.
/// A cut notice ends with an ellipsis.
fn console_notice(text: &str) -> Option<String> {
    let text = text.trim();
    if serde_json::from_str::<serde_json::Value>(text)
        .is_ok_and(|value| value.is_object() || value.is_array())
    {
        return None;
    }
    let mut line = text.lines().next()?.trim_end().to_owned();
    // Room for the ellipsis is taken only from a notice that is cut anyway, so
    // a whole line that fits is printed as it is.
    if line.len() > CONSOLE_NOTICE_BYTES || text.lines().skip(1).any(|line| !line.trim().is_empty())
    {
        crate::agent_execution::truncate(&mut line, CONSOLE_NOTICE_BYTES - '…'.len_utf8());
        line.truncate(line.trim_end().len());
        line.push('…');
    }
    line.push('\n');
    Some(line)
}

/// One console line per transcript item. The console is a plain-text view a
/// person reads, so it shows what the agent said, what it was sent, and a
/// one-line account of each step, named as the native chat view names it.
/// Command output, tool payloads and delivered reports are left to that view,
/// which discloses them on demand.
///
/// A step appears once it settles, or as running once it has taken a while, so
/// finishing it adds a line instead of rewriting one the client already printed.
/// A step that settles after later text still lands before that text; the client
/// then prints only the lines it has not shown (`ConsoleTranscript` in the CLI).
fn console_line(item: &chat::Item, now: u64) -> Option<String> {
    use chat::{ChangeKind, CommandAction, DeliveryKind, ItemContent, ToolStatus};
    let running = item.content.status() == Some(ToolStatus::Running);
    if running
        && item
            .started_at
            .is_none_or(|started| now.saturating_sub(started) < CONSOLE_RUNNING_AFTER_MILLIS)
    {
        return None;
    }
    if item.continues_paged_item() {
        // A notice prints one line, which its first part already gave.
        if item.role == chat::Role::System {
            return None;
        }
        return match &item.content {
            ItemContent::Text {
                text,
                thinking: false,
                ..
            }
            | ItemContent::Delivery {
                kind: DeliveryKind::Message,
                body: text,
                ..
            } if !text.trim().is_empty() => Some(format!("{}\n", text.trim_end())),
            _ => None,
        };
    }
    let outcome = |status: &ToolStatus| match status {
        ToolStatus::Succeeded | ToolStatus::Running => "",
        ToolStatus::Failed => " (failed)",
        ToolStatus::Denied => " (denied)",
        ToolStatus::Stopped => " (stopped)",
        ToolStatus::Ended => " (ended)",
        ToolStatus::Waiting => " (waiting on its own background work)",
    };
    let first_line = |text: &str| text.trim().lines().next().unwrap_or_default().to_owned();
    let line = match &item.content {
        ItemContent::Text {
            text,
            thinking: false,
            ..
        } if !text.trim().is_empty() => {
            let text = text.trim_end();
            return match item.role {
                chat::Role::User => Some(format!("User: {text}\n")),
                chat::Role::Assistant => Some(format!("Assistant: {text}\n")),
                chat::Role::System => console_notice(text),
            };
        }
        ItemContent::Text { .. } => return None,
        ItemContent::Command {
            label,
            command,
            action,
            status,
            exit_code,
            ..
        } => {
            let (verb, doing, stored) = match action {
                CommandAction::Run => ("Ran", "Running", None),
                CommandAction::Read => ("Read", "Reading", Some("Read ")),
                CommandAction::Search => ("Searched", "Searching", Some("Search ")),
                CommandAction::List => ("Listed", "Listing", Some("List ")),
            };
            let verb = if running { doing } else { verb };
            let label = label.trim();
            // Transcripts stored before adapters dropped the verb from the
            // label still carry it, as the native view also allows for.
            let label = stored
                .and_then(|verb| label.strip_prefix(verb))
                .filter(|target| !target.is_empty())
                .unwrap_or(label);
            let target = if *action == CommandAction::Run {
                // Like native step_label, show what ran: a description reads as a second verb after "Ran".
                first_line(if command.trim().is_empty() {
                    label
                } else {
                    command
                })
            } else {
                first_line(if label.is_empty() { command } else { label })
            };
            let exit = match (status, exit_code) {
                (ToolStatus::Failed, Some(code)) => format!(" (failed, exit {code})"),
                _ => outcome(status).to_owned(),
            };
            format!("{verb} {target}").trim_end().to_owned() + &exit
        }
        ItemContent::Changes { changes, status } => match changes.as_slice() {
            [] => return None,
            [single] => {
                let verb = match (&single.kind, running) {
                    (ChangeKind::Added, false) => "Added",
                    (ChangeKind::Deleted, false) => "Deleted",
                    (ChangeKind::Updated, false) => "Edited",
                    (ChangeKind::Renamed { .. }, false) => "Renamed",
                    (ChangeKind::Added, true) => "Adding",
                    (ChangeKind::Deleted, true) => "Deleting",
                    (ChangeKind::Updated, true) => "Editing",
                    (ChangeKind::Renamed { .. }, true) => "Renaming",
                };
                format!("{verb} {}{}", single.path, outcome(status))
            }
            many if running => format!("Editing {} files", many.len()),
            many => format!("Edited {} files{}", many.len(), outcome(status)),
        },
        ItemContent::WebSearch { query, .. } if query.trim().is_empty() => return None,
        ItemContent::WebSearch { query, .. } if running => {
            format!("Searching the web for {}", first_line(query))
        }
        ItemContent::WebSearch { query, .. } => {
            format!("Searched the web for {}", first_line(query))
        }
        ItemContent::Tool { name, .. } if running => {
            format!("Calling {name}")
        }
        ItemContent::Tool { name, status, .. } => {
            format!("Called {name}{}", outcome(status))
        }
        ItemContent::Image { description, .. } if description.trim().is_empty() => {
            "Viewed an image".to_owned()
        }
        ItemContent::Image { description, .. } => {
            format!("Viewed {}", first_line(description))
        }
        ItemContent::Delivery {
            kind,
            from,
            sender,
            summary,
            body,
        } => {
            let heading = chat::delivery_heading(*kind, from, sender, summary);
            // A message from another session is what the agent is asked to
            // act on, so it stays readable. Reports and notices are payload.
            match kind {
                DeliveryKind::Message if !body.trim().is_empty() => {
                    format!("{heading}:\n{}", body.trim_end())
                }
                _ => heading,
            }
        }
    };
    Some(line + "\n")
}

/// Whether a usage limit stops `handle`'s conversation now, as the courier
/// judges it for a message: a scheduled run waits for the limit to reset.
pub(super) fn usage_limited(
    host: &SharedHost,
    provider: crate::agent::Provider,
    handle: &chat::runtime::Handle,
    now: u64,
) -> bool {
    directory::chat_limit(
        provider,
        handle,
        || {
            account_info::Accounts::load(host, now)
                .and_then(|accounts| accounts.of(provider, handle))
        },
        now,
    )
    .is_some()
}

#[cfg(all(test, target_os = "linux"))]
mod console_crash_tests;
#[cfg(test)]
pub(super) mod tests;
