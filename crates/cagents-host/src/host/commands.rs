//! Saved command management and two-phase run admission. Project and forge reads
//! run outside control admission; acceptance rechecks the command and caller.

use crate::{
    agent_execution::{self as execution, Authority, Destination, Origin, Submit},
    commands::{
        Accepts, Change, Definition, ProposalState, Request, Response, RunError, RunOutcome,
        RunRequest, Session, Subject, SubjectKind,
    },
    github_identity::GitHubRepoKey,
    host::{
        agent_execution,
        model::{AuthorityError, Led, Registry, command_runs},
        state::SharedHost,
    },
    terminal_ipc::ServerMessage,
};

mod accounts;
mod context;

pub(super) fn manage(
    host: &SharedHost,
    authority: &Authority,
    operation: Request,
) -> Result<Response, RunError> {
    let (origin, session) = caller(host, authority)?;
    let owner = match origin {
        Origin::User => None,
        Origin::Child { parent } => Some(parent),
        Origin::Browser | Origin::Automation { .. } => {
            return Err(RunError::PermissionDenied(
                "Saved commands are managed from cagents or an agent session".into(),
            ));
        }
    };
    let registry = agent_execution::registry(host).map_err(RunError::Unavailable)?;
    if let (Some(owner), Some((id, change, definition))) = (
        owner,
        match &operation {
            Request::Create {
                request,
                definition,
            } => Some((*request, Change::Create, definition)),
            Request::Edit {
                request,
                id,
                revision,
                definition,
            } => Some((
                *request,
                Change::Edit {
                    command: *id,
                    revision: *revision,
                },
                definition,
            )),
            _ => None,
        },
    ) {
        let ceiling = agent_execution::caller_ceiling(host, authority)
            .map_err(RunError::PermissionDenied)?
            .ok_or_else(|| {
                RunError::PermissionDenied(
                    "This agent's permission limit could not be confirmed".into(),
                )
            })?;
        let name = {
            let stored = registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .lineage_agent(owner)
                .map_err(RunError::Unavailable)?;
            stored
                .and_then(|agent| agent.name)
                .or_else(|| {
                    let session = session?;
                    agent_execution::live_session(host, session)?.shown_name(
                        &registry
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner()),
                    )
                })
                .and_then(|name| crate::names::normalize_card_name(&name))
                .unwrap_or_else(|| "Agent conversation".into())
        };
        let proposal = registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .propose_command(
                id,
                owner,
                name,
                change,
                definition.clone(),
                &ceiling,
                agent_execution::now(),
            )?;
        if let Some(session) = session {
            super::notifications::saved_request_waits(host, session);
        }
        notify(host, ServerMessage::CommandProposalsChanged);
        return Ok(Response::Proposal(Box::new(proposal)));
    }
    let mut registry = registry
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut commands_changed = matches!(
        &operation,
        Request::Create { .. } | Request::Edit { .. } | Request::Remove { .. }
    );
    let proposals_changed = matches!(&operation, Request::ResolveProposal { .. });
    let response = match operation {
        Request::List { after, limit } => registry.commands(after, limit).map(Response::Listed),
        Request::Show { id } => registry
            .command(id)
            .map(|command| Response::Command(Box::new(command))),
        Request::Find { name } => registry
            .command_named(&name)
            .map(|command| Response::Command(Box::new(command))),
        Request::Create {
            request,
            definition,
        } if owner.is_none() => registry
            .create_command(request, definition)
            .map(|command| Response::Command(Box::new(command))),
        Request::Edit {
            request,
            id,
            revision,
            definition,
        } if owner.is_none() => registry
            .edit_command(request, id, revision, definition)
            .map(|command| Response::Command(Box::new(command))),
        Request::Remove { id, revision } if owner.is_none() => {
            registry.remove_command(id, revision)?;
            Ok(Response::Removed)
        }
        Request::History {
            command,
            before,
            limit,
        } => registry
            .command_run_history(&origin, command, before, limit)
            .map(Response::History),
        Request::ShowRun { id } => registry
            .command_run(&origin, id)
            .map(|run| Response::RunStatus(Box::new(run))),
        Request::Proposals { after, limit } if owner.is_none() => registry
            .pending_command_proposals(after, limit)
            .map(Response::Proposals),
        Request::Proposal { id } => registry
            .command_proposal(id, owner)?
            .map(|proposal| Response::Proposal(Box::new(proposal)))
            .ok_or_else(|| RunError::InvalidRequest("The command proposal is unavailable".into())),
        Request::ResolveProposal {
            id,
            revision,
            approved,
        } if owner.is_none() => {
            let proposal = registry.resolve_command_proposal(id, revision, approved)?;
            commands_changed = matches!(proposal.state, ProposalState::Approved { .. });
            Ok(Response::Proposal(Box::new(proposal)))
        }
        Request::PendingRunConfirmations { .. } if owner.is_none() => {
            Ok(Response::RunConfirmations(Vec::new()))
        }
        // Browser intake owns the pending confirmation records and cannot be
        // impersonated by an ordinary command request.
        Request::ConfirmRun { .. } if owner.is_none() => Err(RunError::InvalidRequest(
            "This command run is not awaiting confirmation".into(),
        )),
        _ => Err(denied()),
    }?;
    drop(registry);
    if commands_changed {
        notify(host, ServerMessage::CommandsChanged);
    }
    if proposals_changed {
        if let Response::Proposal(proposal) = &response {
            super::notifications::settle_saved_request(host, proposal.owner, proposal.id);
        }
        notify(host, ServerMessage::CommandProposalsChanged);
    }
    Ok(response)
}

fn notify(host: &SharedHost, message: ServerMessage) {
    host.watchers().notify_window_watchers(message);
}

fn denied() -> RunError {
    RunError::PermissionDenied(
        "Only the user can review command proposals, or approve, reject or remove saved commands"
            .into(),
    )
}

fn caller(
    host: &SharedHost,
    authority: &Authority,
) -> Result<(Origin, Option<crate::model::TerminalId>), RunError> {
    let (origin, session) =
        agent_execution::checked_caller(host, authority).map_err(|error| match error {
            AuthorityError::Denied(message) => RunError::PermissionDenied(message),
            AuthorityError::Failed(message) => RunError::Unavailable(message),
        })?;
    if session.is_some_and(|id| agent_execution::presenter::person_in(authority, id)) {
        return Ok((Origin::User, None));
    }
    Ok((origin, session))
}

pub(super) enum Preparation {
    Done(Response),
    Start(Box<Prepared>),
}

pub(super) struct Prepared {
    origin: Origin,
    definition: Definition,
    target: context::Target,
    launch: execution::Target,
    name: Option<String>,
    prompt: String,
    remembered: Option<GitHubRepoKey>,
}

/// Authenticate before touching forge state. The same request key can be
/// answered entirely from SQLite, including after its command is edited.
pub(super) fn prepare(
    host: &SharedHost,
    authority: &Authority,
    request: &RunRequest,
) -> Result<Preparation, RunError> {
    if request.idempotency_key.is_nil() {
        return Err(RunError::InvalidRequest(
            "A command run needs a request ID".into(),
        ));
    }
    let (origin, _) = caller(host, authority)?;
    if request.account.is_some() {
        if !matches!(origin, Origin::User) {
            return Err(RunError::PermissionDenied(
                "Only the user can run on a selected account anyway".into(),
            ));
        }
        if request.agent.is_some() {
            return Err(RunError::InvalidRequest(
                "An existing agent keeps its account".into(),
            ));
        }
    }
    let registry = agent_execution::registry(host).map_err(RunError::Unavailable)?;
    let (definition, projects, existing_project) = {
        let store = registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(outcome) = store.replay_command_run(&origin, request)? {
            return Ok(Preparation::Done(Response::Run(Box::new(outcome))));
        }
        // An agent gets a command's prompt with no sender, so what a linked
        // computer's session puts in it would read as the person's.
        if request.agent.is_some() && super::device_trust::is_peer_capability(authority) {
            return Err(RunError::PermissionDenied(
                crate::commands::NOT_ON_A_DEVICES_AGENT.into(),
            ));
        }
        let command = store.command(request.command)?;
        if command.revision != request.revision {
            return Err(RunError::CommandChanged {
                current_revision: command.revision,
            });
        }
        command
            .definition
            .validate_run_input(request.subject.as_ref(), request.input.as_deref())
            .map_err(RunError::InvalidRequest)?;
        let existing_project = request
            .agent
            .map(|id| existing(&store, &origin, id).map(|agent| agent.spec.target.repository))
            .transpose()?;
        let projects = store.projects().map_err(RunError::Unavailable)?;
        (command.definition, projects, existing_project)
    };

    let mut target = context::resolve(
        &projects,
        request,
        existing_project.as_deref(),
        definition.uses_repository(),
        |repo| {
            registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .command_project_default(repo)
        },
    )?;
    if caller(host, authority)?.0 != origin {
        return Err(RunError::PermissionDenied(
            "The command caller changed while resolving its project".into(),
        ));
    }
    if let Some(outcome) = registry
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .in_progress_command_run(&origin, request, target.place(), target.subject.as_ref())?
    {
        return Ok(Preparation::Done(Response::Run(Box::new(outcome))));
    }

    let context = target.subject.as_ref().map(context::fetch).transpose()?;
    if request.agent.is_none()
        && definition.accepts == Accepts::PullRequest
        && let Some(branch) = context
            .as_ref()
            .filter(|context| context.own_branch)
            .and_then(|context| context.text.branch.as_deref())
    {
        target.follow_branch(branch);
    }
    let mut launch = launch_target(&target);
    match crate::project_location::start_directory(
        launch.directory.clone(),
        &crate::project_location::ProjectLocation {
            key: launch.repository.clone(),
            kind: target.project.kind,
        },
        request.project.as_deref().unwrap_or(&launch.repository),
    ) {
        Ok(directory) => launch.directory = directory,
        // An existing agent goes on where it already works.
        Err(_) if request.agent.is_some() => {}
        Err(error) => return Err(RunError::InvalidRequest(error)),
    }
    let prompt = definition
        .render_prompt(
            target.subject.as_ref(),
            target.repository.as_ref(),
            &launch.directory,
            request.input.as_deref(),
            context.as_ref().map(|context| &context.text),
        )
        .map_err(RunError::InvalidRequest)?;
    if request.agent.is_none() && request.account.is_none() {
        let ceiling =
            agent_execution::caller_ceiling(host, authority).map_err(RunError::PermissionDenied)?;
        accounts::refresh(host, &definition, &launch, ceiling.as_ref())?;
    }
    let remembered = (target.remember && matches!(origin, Origin::User))
        .then(|| target.repository.clone())
        .flatten();
    let name = target
        .subject
        .as_ref()
        .filter(|_| request.agent.is_none())
        .map(|subject| agent_name(&definition.name, subject));
    Ok(Preparation::Start(Box::new(Prepared {
        origin,
        definition,
        target,
        launch,
        name,
        prompt,
        remembered,
    })))
}

/// Where a new agent for a command starts: the worktree it is about, among
/// that worktree's other agents, or the project's main checkout.
fn launch_target(target: &context::Target) -> execution::Target {
    let project = &target.project.repository;
    execution::Target {
        repository: project.clone(),
        directory: target
            .worktree
            .as_deref()
            .unwrap_or_else(|| crate::workspace_model::primary_checkout(project))
            .to_path_buf(),
        placement: target
            .worktree
            .as_ref()
            .map(|path| execution::Placement::Worktree {
                repository: project.clone(),
                path: path.clone(),
            }),
    }
}

/// What a command's agent on a pull request or issue is called, such as
/// `review-pr-48`: several of the same command stay apart in lists, and each
/// can be named from the command line.
fn agent_name(command: &str, subject: &Subject) -> String {
    /// Leaves room under an agent name's 64 bytes for the number and for
    /// telling apart two agents of one name.
    const COMMAND_BYTES: usize = 36;

    let mut name = String::new();
    for word in command
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
    {
        let gap = usize::from(!name.is_empty());
        if name.len() + gap + word.len() > COMMAND_BYTES {
            break;
        }
        if gap == 1 {
            name.push('-');
        }
        name.push_str(&word.to_ascii_lowercase());
    }
    let kind = match subject.kind {
        SubjectKind::PullRequest => "pr",
        SubjectKind::Issue => "issue",
    };
    if !name.starts_with(|character: char| character.is_ascii_lowercase()) {
        name = if name.is_empty() {
            kind.to_owned()
        } else {
            format!("{kind}-{name}")
        };
    } else if !name.split('-').any(|word| word == kind) {
        name = format!("{name}-{kind}");
    }
    format!("{name}-{}", subject.number)
}

fn existing(
    store: &Registry,
    origin: &Origin,
    agent: crate::model::AgentId,
) -> Result<execution::Agent, RunError> {
    store
        .validate_agent_follow_up(origin, agent, None)
        .map_err(RunError::PermissionDenied)?;
    store.agent(agent).map_err(RunError::Unavailable)
}

pub(super) fn accept(
    host: &SharedHost,
    authority: &Authority,
    request: &RunRequest,
    prepared: Prepared,
) -> Result<Response, RunError> {
    let Prepared {
        origin,
        definition,
        target,
        launch: place,
        name,
        prompt,
        remembered,
    } = prepared;
    if caller(host, authority)?.0 != origin {
        return Err(RunError::PermissionDenied(
            "The command caller changed while reading its context".into(),
        ));
    }
    let registry = agent_execution::registry(host).map_err(RunError::Unavailable)?;
    let project = &target.project.repository;
    {
        let mut store = registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(outcome) = store.in_progress_command_run(
            &origin,
            request,
            target.place(),
            target.subject.as_ref(),
        )? {
            return Ok(Response::Run(Box::new(outcome)));
        }
        store.require_current_command(request.command, request.revision)?;
        if !store
            .project_is_open(project)
            .map_err(RunError::Unavailable)?
        {
            return Err(RunError::ProjectClosed {
                project: project.clone(),
            });
        }
    }
    let ceiling =
        agent_execution::caller_ceiling(host, authority).map_err(RunError::PermissionDenied)?;
    let mut existing_ceilings = Vec::new();
    let mut launch = None;
    let mut led = Led::default();
    let (destination, routing, unlisted) = if let Some(id) = request.agent {
        let agent = existing(
            &registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            &origin,
            id,
        )?;
        // Its mode, checked below, doesn't show an answer that lasts.
        agent_execution::refuse_widened(
            &registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            ceiling.as_ref(),
            id,
        )
        .map_err(RunError::PermissionDenied)?;
        let (route, constraints) =
            existing_destination(host, &definition, &agent, ceiling.as_ref())?;
        existing_ceilings = constraints;
        let unlisted = accounts::unlisted(host, &agent.spec);
        (Destination::Existing(id), route, unlisted)
    } else {
        let (spec, route, unlisted, reserved) = accounts::select(
            host,
            &definition,
            &place,
            ceiling.as_ref(),
            request.account.as_ref(),
        )?;
        // The agent's request keeps what was asked for. An account nobody
        // named is one its work may leave.
        let named = request.account.is_some()
            || matches!(definition.accounts, crate::commands::Accounts::Pinned(_));
        let asked = execution::Spec {
            account: spec.account.clone().filter(|_| named),
            ..spec.clone()
        };
        launch = Some((spec, reserved));
        led = agent_execution::sandbox::asked(host, authority, &origin, ceiling.as_ref())
            .map_err(RunError::Unavailable)?;
        (Destination::New(asked), Some(route), unlisted)
    };
    let foreground = host
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .command_window_open();
    let (session, continued_in_background) = session_for(definition.session, foreground);
    let run = command_runs::Prepared {
        request,
        project,
        place: target.place(),
        subject: target.subject.as_ref(),
        session,
        routing: routing.as_ref(),
        unlisted: unlisted.as_deref(),
        continued_in_background,
        remember_project: remembered.as_ref(),
        existing_ceilings: &existing_ceilings,
    };
    let outcome = agent_execution::submit_command(
        host,
        &origin,
        Submit {
            name,
            destination,
            prompt,
            idempotency_key: request.idempotency_key.to_string(),
        },
        &run,
        launch,
        led,
        ceiling.as_ref(),
    )?;
    if matches!(
        outcome,
        RunOutcome::Started(_) | RunOutcome::ContinuedInBackground(_)
    ) {
        notify(host, ServerMessage::CommandsChanged);
    }
    Ok(Response::Run(Box::new(outcome)))
}

fn session_for(session: Session, window_open: bool) -> (Session, bool) {
    match (session, window_open) {
        (Session::Foreground, false) => (Session::Background, true),
        _ => (session, false),
    }
}

use execution::permission::{Ceiling, StatedCeiling};

fn existing_destination(
    host: &SharedHost,
    definition: &Definition,
    agent: &execution::Agent,
    caller_ceiling: Option<&Ceiling>,
) -> Result<(Option<crate::commands::RoutingDecision>, Vec<StatedCeiling>), RunError> {
    use crate::commands::{Accounts, RoutingDecision, RoutingReason};

    let spec = &agent.spec;
    if let Accounts::Pinned(pinned) = &definition.accounts
        && !spec
            .account
            .as_ref()
            .is_some_and(|account| pinned.contains(account))
    {
        return Err(RunError::NoEligibleAccount { earliest: None });
    }
    // A named conversation keeps its settings. Variant order still determines
    // which permission limit to use for that provider.
    let (variant_index, variant) = definition
        .variants
        .iter()
        .enumerate()
        .find(|(_, variant)| variant.provider == spec.provider)
        .ok_or_else(|| {
            RunError::InvalidRequest(
                "The existing agent's provider is not allowed by this command".into(),
            )
        })?;

    let mut constraints: Vec<_> = caller_ceiling
        .iter()
        .map(|ceiling| ceiling.stated())
        .collect();
    if let Some(mode) = &variant.permission_mode {
        constraints.push(StatedCeiling {
            provider: Some(variant.provider),
            // A Codex approval policy can omit its sandbox. The existing
            // conversation retains its sandbox and must fit the caller's cap.
            mode: Some(
                if variant.provider == crate::agent::Provider::Codex && !mode.contains('/') {
                    format!("{mode}/danger-full-access")
                } else {
                    mode.clone()
                },
            ),
        });
    }
    if !constraints.is_empty() {
        let confirmed = agent_execution::command_recipient_mode(host, agent).ok_or_else(|| {
            RunError::PermissionDenied(
                "The existing agent's live permission mode could not be confirmed".into(),
            )
        })?;
        check_recipient_mode(&constraints, spec.provider, Some(&confirmed))
            .map_err(RunError::PermissionDenied)?;
    }

    let route = spec.account.as_ref().map(|account| RoutingDecision {
        provider: spec.provider,
        account: account.clone(),
        model: spec.model.clone(),
        reason: RoutingReason::SelectedAccount,
        effort: spec.reasoning_effort.clone(),
        variant_index: variant_index as u32,
        window: None,
        refused: Vec::new(),
    });
    Ok((route, constraints))
}

pub(super) fn check_recipient_mode(
    ceilings: &[StatedCeiling],
    provider: crate::agent::Provider,
    confirmed: Option<&str>,
) -> Result<(), String> {
    if ceilings.is_empty() {
        return Ok(());
    }
    let recipient = Ceiling::confirmed(provider, confirmed).stated();
    let mode = recipient
        .mode
        .as_deref()
        .ok_or("The existing agent's live permission mode could not be confirmed")?;
    for ceiling in ceilings {
        Ceiling::from_stated(ceiling)?.child(provider, Some(mode))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::Provider;

    #[test]
    fn a_closed_window_turns_foreground_into_background() {
        assert_eq!(
            session_for(Session::Foreground, false),
            (Session::Background, true)
        );
        assert_eq!(
            session_for(Session::Foreground, true),
            (Session::Foreground, false)
        );
        assert_eq!(
            session_for(Session::Background, false),
            (Session::Background, false)
        );
        assert_eq!(
            session_for(Session::Background, true),
            (Session::Background, false)
        );
    }

    #[test]
    fn an_agent_is_named_after_its_command_and_what_it_runs_on() {
        let named = |command: &str, kind, number: &str| {
            let name = agent_name(command, &Subject::parse(kind, number).unwrap());
            assert!(name.len() <= 60, "{name}");
            name
        };
        let pull = SubjectKind::PullRequest;
        assert_eq!(named("Review PR", pull, "48"), "review-pr-48");
        assert_eq!(named("Steward", pull, "48"), "steward-pr-48");
        assert_eq!(named("Triage!", SubjectKind::Issue, "7"), "triage-issue-7");
        assert_eq!(named("2nd look", pull, "9"), "pr-2nd-look-9");
        assert_eq!(named("レビュー", pull, "9"), "pr-9");
        assert_eq!(
            named(
                "Look for anything that could break on a slow network",
                pull,
                "9"
            ),
            "look-for-anything-that-could-break-pr-9"
        );
    }

    #[test]
    fn an_existing_agent_must_fit_both_live_permission_ceilings() {
        let ceilings = [
            Ceiling::confirmed(Provider::Codex, Some("readOnly")).stated(),
            Ceiling::confirmed(Provider::Claude, Some("acceptEdits")).stated(),
        ];
        assert!(check_recipient_mode(&ceilings, Provider::Claude, Some("plan")).is_ok());
        assert!(check_recipient_mode(&ceilings, Provider::Claude, Some("acceptEdits")).is_err());
        assert!(check_recipient_mode(&ceilings, Provider::Claude, None).is_err());
    }
}
