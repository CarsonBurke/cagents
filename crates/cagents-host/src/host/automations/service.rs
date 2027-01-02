//! Management validates external authority before entering the registry. The
//! final registry transaction still checks revision and project membership.
use std::{fs::File, sync::Arc};

use uuid::Uuid;

use crate::{
    automations::{Automation, Definition, StartProblem},
    host::{agent_execution, model::Registry, state::SharedHost},
};

use super::{schedule::Compiled, target};

#[derive(Debug, thiserror::Error)]
pub(in crate::host) enum Error {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    PermissionDenied(String),
    #[error("{}", agent_execution::NEW_WORK_HELD)]
    UpdateInProgress,
}

impl From<String> for Error {
    fn from(message: String) -> Self {
        Self::Invalid(message)
    }
}
impl From<&str> for Error {
    fn from(message: &str) -> Self {
        Self::Invalid(message.into())
    }
}
impl From<crate::host::model::AuthorityError> for Error {
    fn from(error: crate::host::model::AuthorityError) -> Self {
        match error {
            crate::host::model::AuthorityError::Denied(message) => Self::PermissionDenied(message),
            crate::host::model::AuthorityError::Failed(message) => Self::Invalid(message),
        }
    }
}

impl Error {
    pub(in crate::host) fn into_protocol(self) -> crate::terminal_ipc::ProtocolError {
        use crate::terminal_ipc::{ProtocolError, ProtocolErrorCode};
        let (code, message) = match self {
            Self::Invalid(message) => (ProtocolErrorCode::InvalidRequest, message),
            Self::PermissionDenied(message) => (ProtocolErrorCode::PermissionDenied, message),
            error @ Self::UpdateInProgress => {
                return ProtocolError::new(
                    ProtocolErrorCode::TerminalUnavailable,
                    error.to_string(),
                    true,
                );
            }
        };
        ProtocolError::new(code, message, false)
    }
}

/// Synchronous management entry: the host IPC dispatcher holds shared control
/// admission.
/// No registry or HostState guard crosses target validation or actor cleanup.
pub(in crate::host) fn process_under_control(
    host: &SharedHost,
    authority: crate::agent_execution::Authority,
    request: crate::automations::Request,
) -> Result<crate::automations::Response, Error> {
    if authority.token().is_some() {
        if person_in_shell(host, &authority) {
            return process_user(host, request);
        }
        if !request.allowed_from_hosted_conversation() {
            return Err(Error::PermissionDenied(NOT_AN_AGENTS.into()));
        }
        return process_hosted(host, &authority, request);
    }
    process_user(host, request)
}

const NOT_AN_AGENTS: &str = "An agent's child-execution capability does not grant automation management. Prepare a proposal for explicit user approval.";

/// Whether the person types in the shell that `authority` was given to.
fn person_in_shell(host: &SharedHost, authority: &crate::agent_execution::Authority) -> bool {
    matches!(
        agent_execution::caller(host, authority),
        Ok((_, Some(session))) if agent_execution::presenter::person_in(authority, session)
    )
}

/// Gives up what a trigger command of bot `id` found, for the person alone.
pub(in crate::host) fn discard_found(
    host: &SharedHost,
    authority: &crate::agent_execution::Authority,
    id: Uuid,
    found: &str,
) -> Result<(), Error> {
    if authority.token().is_some() && !person_in_shell(host, authority) {
        return Err(Error::PermissionDenied(NOT_AN_AGENTS.into()));
    }
    host.services()
        .automations()
        .ok_or("The automation scheduler is unavailable")?
        .discard_found(host, id, found);
    super::wake(host);
    Ok(())
}

fn process_user(
    host: &SharedHost,
    request: crate::automations::Request,
) -> Result<crate::automations::Response, Error> {
    use crate::automations::{Request, Response};
    let registry = agent_execution::registry(host)?;
    let handle = || {
        host.services()
            .automations()
            .ok_or_else(|| "The automation scheduler is unavailable".to_owned())
    };
    let resolves_attention = matches!(
        &request,
        Request::Edit { .. } | Request::Remove { .. } | Request::SetEnabled { enabled: true, .. }
    );
    let mut response = match request {
        Request::Propose { .. } => {
            return Err(
                "Prepare automation approval requests from a live hosted conversation".into(),
            );
        }
        Request::Proposal { id } => {
            return Ok(Response::Proposal(Box::new(
                registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .automation_proposal(id, None)?
                    .ok_or("The automation proposal is unavailable")?,
            )));
        }
        Request::PendingProposals {
            repository,
            after,
            limit,
        } => {
            return registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .pending_automation_proposals(&repository, after, limit)
                .map(Response::Proposals)
                .map_err(Into::into);
        }
        Request::ResolveProposal {
            id,
            revision,
            approved,
            shown_images,
        } => {
            let proposal = registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .automation_proposal(id, None)?
                .ok_or("The automation proposal is unavailable")?;
            if proposal.revision != revision {
                return Err(
                    "The automation proposal changed; review its current definition".into(),
                );
            }
            if proposal.state != crate::automations::ProposalState::Pending {
                return Ok(Response::Proposal(Box::new(proposal)));
            }
            if approved && !shown_images && !proposal.definition.images().is_empty() {
                return Err(crate::automations::images::UNSEEN_IMAGES.into());
            }
            let verified = if approved {
                Some(
                    target_to_start(
                        host,
                        &proposal.definition,
                        &proposal.target_identity.clone().into(),
                    )
                    .map_err(proposal_refusal)?,
                )
            } else {
                None
            };
            let approval = if let Some((_, identity)) = &verified {
                handle()?;
                agent_execution::selected_account(&proposal.definition.agent)?;
                let next =
                    next_after(&proposal.definition.when, now()?)?.ok_or(ANSWERING_IS_PERSONS)?;
                Some((next, identity.clone()))
            } else {
                None
            };
            let resolved = registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .resolve_automation_proposal(&proposal, approval, now()?)?;
            if let crate::agent_execution::Origin::Child { parent } = resolved.owner {
                crate::host::notifications::settle_saved_request(host, parent, resolved.id);
            }
            proposals_changed(host, &resolved.definition.agent.target.repository);
            Response::Proposal(Box::new(resolved))
        }
        Request::List { after, limit } => {
            let mut listed = registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .automations(after, limit)?;
            if let Ok(handle) = handle() {
                for summary in &mut listed {
                    if !handle.has_trigger_commands(summary.id) {
                        continue;
                    }
                    let saved = registry
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .automation(summary.id);
                    if let Ok(automation) = saved {
                        summary.trigger_notes = handle.trigger_notes(
                            summary.id,
                            &automation.definition,
                            summary.enabled,
                        );
                    }
                }
            }
            return Ok(Response::Listed(listed));
        }
        Request::Show { id } => {
            let mut automation = registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .shown_automation(id)?;
            if let Ok(handle) = handle() {
                automation.trigger_notes =
                    handle.trigger_notes(id, &automation.definition, automation.enabled);
            }
            return Ok(Response::Automation(Box::new(automation)));
        }
        Request::History { id, before, limit } => {
            return registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .automation_history(id, before, limit)
                .map(Response::History)
                .map_err(Into::into);
        }
        Request::Audit { id, before, limit } => {
            return registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .automation_audit(id, before, limit)
                .map(Response::Audit)
                .map_err(Into::into);
        }
        Request::ShowFiring { id } => {
            return registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .automation_run_detail(id)
                .map(|detail| Response::Detail(Box::new(detail)))
                .map_err(Into::into);
        }
        Request::ShowRun { run } => {
            return registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .automation_detail_for_run(run)
                .map(|detail| Response::Detail(Box::new(detail)))
                .map_err(Into::into);
        }
        Request::Create { id, definition } => Response::Automation(Box::new(create_as(
            host,
            id.unwrap_or_else(Uuid::new_v4),
            definition,
        )?)),
        Request::Edit {
            id,
            revision,
            definition,
        } => Response::Automation(Box::new(edit(host, id, revision, definition)?)),
        Request::SetEnabled {
            id,
            revision,
            enabled: value,
            confirmed,
            shown_command,
        } => {
            if value {
                handle()?;
            }
            let automation = enabled(host, id, revision, value, confirmed, shown_command)?;
            // A run of it that waits to go on may no longer do so.
            agent_execution::mailbox::wake(host);
            Response::Automation(Box::new(automation))
        }
        Request::Remove { id, revision } => {
            remove(host, id, revision)?;
            Response::Removed
        }
        Request::RunNow {
            id,
            execution_revision,
            request,
            confirmed,
            shown_command,
            external,
        } => {
            if external.is_none()
                && let Some(status) =
                    super::prompts::answer_waiting(host, id, execution_revision, confirmed)?
            {
                Response::PromptAnswering(status)
            } else {
                Response::Firing(Box::new(handle()?.run_now(
                    id,
                    execution_revision,
                    request,
                    confirmed,
                    shown_command,
                    external,
                )?))
            }
        }
        Request::Cancel { id, firing } => {
            handle()?.cancel(id, firing)?;
            Response::CancellationRequested
        }
        request @ (Request::PromptAnswering
        | Request::SetSessionPrompts { .. }
        | Request::PromptDecisions { .. }) => {
            return super::prompts::process(host, request).map_err(Into::into);
        }
    };
    if resolves_attention && let Some(broker) = host.services().notifications() {
        broker.reconcile_automation_attention();
    }
    if let Response::Automation(automation) = &mut response {
        registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .explain_pause(automation);
        if let Ok(handle) = handle() {
            automation.trigger_notes =
                handle.trigger_notes(automation.id, &automation.definition, automation.enabled);
        }
    }
    super::changed(host);
    Ok(response)
}

/// The project a live hosted conversation `source` works in, with the
/// workspace model it was placed by. Hosted reads and proposals stay in it.
pub(in crate::host) fn hosted_project(
    host: &SharedHost,
    registry: &agent_execution::SharedRegistry,
    source: crate::model::TerminalId,
) -> Result<(crate::workspace_model::WorkspaceModel, std::path::PathBuf), Error> {
    let directory = host
        .chat_presentation()
        .working_directory(source)
        .or_else(|| host.presentation().working_directory(source))
        .ok_or_else(|| {
            Error::PermissionDenied("The requesting session is no longer live".into())
        })?;
    let model = registry.lock().unwrap_or_else(|p| p.into_inner()).model()?;
    let repository = crate::project_location::place(&directory, &model)
        .project
        .ok_or("The requesting conversation has no open project")?;
    Ok((model, repository))
}

/// Why an agent with no live session here is refused this computer's bots: it
/// runs on a linked computer, or has none that it can prove.
pub(in crate::host) fn no_session(
    host: &SharedHost,
    authority: &crate::agent_execution::Authority,
) -> &'static str {
    if crate::host::device_trust::peer_origin(host, authority).is_some() {
        "An agent can't use another computer's bots. Ask the person instead."
    } else {
        "An agent can use bots only from a chat or terminal that is open in cagents"
    }
}

/// Inspection and proposal ownership follow authenticated session lineage.
/// A plain token, stale session or delegated child never gains scheduler
/// mutation authority through this path.
fn process_hosted(
    host: &SharedHost,
    authority: &crate::agent_execution::Authority,
    mut request: crate::automations::Request,
) -> Result<crate::automations::Response, Error> {
    use crate::automations::{Request, Response};
    let (owner, source) = agent_execution::checked_caller(host, authority)?;
    let source =
        source.ok_or_else(|| Error::PermissionDenied(no_session(host, authority).into()))?;
    let registry = agent_execution::registry(host)?;
    // Waiters need only their lineage's immutable receipt. Avoid loading the
    // project model on every poll, and let a retry recover its saved decision
    // without depending on later project or account defaults.
    match &mut request {
        Request::Proposal { id } => {
            let proposal = registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .automation_proposal(*id, Some(&owner))?
                .ok_or_else(|| {
                    Error::PermissionDenied(
                        "This conversation has no such automation proposal".into(),
                    )
                })?;
            return Ok(Response::Proposal(Box::new(proposal)));
        }
        Request::Propose {
            request,
            definition,
        } => {
            if let Some(previous) = registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .automation_proposal(*request, Some(&owner))?
            {
                definition.visibility = definition.visibility.or(previous.requested.visibility);
                if previous.requested != *definition {
                    return Err(
                        "This request ID belongs to another saved definition; use a new request ID"
                            .into(),
                    );
                }
                return Ok(Response::Proposal(Box::new(previous)));
            }
        }
        // A bot's own chat is told to read its instructions this way where it
        // no longer has them, whatever project it is in, if any.
        Request::Show { id } => {
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            let runs = registry.agent_for_session(source)?.is_some_and(|agent| {
                agent.origin == crate::agent_execution::Origin::Automation { id: *id }
            });
            if runs {
                let automation = registry.shown_automation(*id)?;
                return Ok(Response::Automation(Box::new(automation)));
            }
        }
        _ => {}
    }
    let (model, repository) = hosted_project(host, &registry, source)?;
    let require_scope = |target: &std::path::Path| {
        if target == repository {
            Ok(())
        } else {
            Err(Error::PermissionDenied("Hosted conversations can inspect and propose automations only in their own project".into()))
        }
    };
    match request {
        Request::Propose { request, definition } => {
            if definition.when.schedule().is_none()
                || definition.builtin.is_some()
                || !definition.bot.is_default()
            {
                return Err(Error::PermissionDenied(ANSWERING_IS_PERSONS.into()));
            }
            if definition.command.is_some() {
                return Err(Error::PermissionDenied(COMMAND_IS_PERSONS.into()));
            }
            let requested = definition.clone();
            let project = crate::project_location::resolve(
                &definition.agent.target.repository, Some(&model),
            )?.key;
            require_scope(&project)?;
            let (definition, identity) = prepare(host, definition, None)?;
            require_scope(&definition.agent.target.repository)?;
            let channel_title = definition.agent.target.channel().map(|channel| {
                let channel = model.channel(channel).ok_or("The selected channel is unavailable")?;
                require_scope(&channel.repository)?;
                Ok::<_, Error>(channel.title.clone())
            }).transpose()?;
            let proposal = registry.lock().unwrap_or_else(|p| p.into_inner())
                .propose_automation(request, owner, requested, definition, identity.raw().clone(), channel_title, now()?)?;
            crate::host::notifications::saved_request_waits(host, source);
            proposals_changed(host, &proposal.definition.agent.target.repository);
            Ok(Response::Proposal(Box::new(proposal)))
        }
        Request::List { after, limit } => registry.lock().unwrap_or_else(|p| p.into_inner())
            .project_automations(&repository, after, limit).map(Response::Listed).map_err(Into::into),
        Request::Show { id } => {
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            let automation = registry.shown_automation(id)?;
            require_scope(&automation.definition.agent.target.repository)?;
            Ok(Response::Automation(Box::new(automation)))
        }
        Request::History { id, before, limit } => registry.lock().unwrap_or_else(|p| p.into_inner())
            .project_automation_history(&repository, id, before, limit).map(Response::History).map_err(Into::into),
        Request::Audit { id, before, limit } => {
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            registry.project_automation_audit(&repository, id, before, limit).map(Response::Audit).map_err(Into::into)
        }
        Request::ShowFiring { id } => {
            let detail = registry.lock().unwrap_or_else(|p| p.into_inner()).automation_run_detail(id)?;
            require_scope(&detail.definition.agent.target.repository)?;
            Ok(Response::Detail(Box::new(detail)))
        }
        Request::ShowRun { run } => {
            let detail = registry.lock().unwrap_or_else(|p| p.into_inner()).automation_detail_for_run(run)?;
            require_scope(&detail.definition.agent.target.repository)?;
            Ok(Response::Detail(Box::new(detail)))
        }
        _ => Err(Error::PermissionDenied("An agent's child-execution capability does not grant automation management. Prepare a proposal for explicit user approval.".into())),
    }
}

/// Windows offer a project's pending automation requests, and read them
/// again when told they changed rather than polling the registry.
fn proposals_changed(host: &SharedHost, repository: &std::path::Path) {
    host.watchers().automation_proposals_changed(repository);
}

#[cfg(test)]
pub(in crate::host) fn create(
    host: &SharedHost,
    definition: Definition,
) -> Result<Automation, String> {
    create_as(host, Uuid::new_v4(), definition)
}

/// Creates it under `id`, or returns what `id` already made of `definition`.
fn create_as(
    host: &SharedHost,
    id: Uuid,
    mut definition: Definition,
) -> Result<Automation, String> {
    let mut cleanup_dir = None;
    if definition.is_project_agnostic() {
        if definition.agent.target.directory.as_os_str().is_empty() {
            let dirs = crate::instance::project_dirs()
                .ok_or("Cannot determine data directory for project-agnostic bot workspace")?;
            let bot_dir = crate::automations::bot_workspace_dir(dirs.data_dir(), id);
            definition.agent.target.directory = bot_dir.clone();
            definition.agent.target.repository = bot_dir;
            definition.agent.target.placement = None;
        }
        if !definition.agent.target.directory.exists() {
            cleanup_dir = Some(definition.agent.target.directory.clone());
        }
    }
    let result = (|| {
        let (definition, identity) = prepare(host, definition, None)?;
        agent_execution::registry(host)?
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .create_automation_as(id, definition, now()?, identity)
    })();
    if result.is_err()
        && let Some(dir) = cleanup_dir
    {
        let _ = std::fs::remove_dir(dir);
    }
    result
}

pub(super) fn edit(
    host: &SharedHost,
    id: Uuid,
    revision: u64,
    definition: Definition,
) -> Result<Automation, String> {
    save_edit(
        host,
        id,
        revision,
        definition,
        |registry, definition, target| {
            registry.edit_automation(id, revision, definition, now()?, target)
        },
    )
}

/// [`edit`] that brings a built-in to `definition`, its newer default.
pub(super) fn upgrade_builtin(
    host: &SharedHost,
    id: Uuid,
    revision: u64,
    definition: Definition,
) -> Result<Automation, String> {
    save_edit(
        host,
        id,
        revision,
        definition,
        |registry, definition, target| {
            registry.upgrade_builtin(id, revision, definition, now()?, target)
        },
    )
}

fn save_edit(
    host: &SharedHost,
    id: Uuid,
    revision: u64,
    mut definition: Definition,
    save: impl FnOnce(&mut Registry, Definition, target::Identity) -> Result<Automation, String>,
) -> Result<Automation, String> {
    let registry = agent_execution::registry(host)?;
    let (previous, previous_target) = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .automation_for_start(id)?;
    if previous.revision != revision {
        return Err(
            "This automation changed while you were editing it; reload and try again".into(),
        );
    }
    definition.settle_images(Some(&previous.definition));
    if definition.only_looks_unlike(&previous.definition) {
        // It runs nothing, so its folder and account may be out of reach.
        let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        return save(&mut registry, definition, previous_target);
    }
    let mut cleanup_dir = None;
    if definition.is_project_agnostic() {
        if definition.agent.target.directory.as_os_str().is_empty() {
            let dirs = crate::instance::project_dirs()
                .ok_or("Cannot determine data directory for project-agnostic bot workspace")?;
            let bot_dir = crate::automations::bot_workspace_dir(dirs.data_dir(), id);
            definition.agent.target.directory = bot_dir.clone();
            definition.agent.target.repository = bot_dir;
            definition.agent.target.placement = None;
        }
        if !definition.agent.target.directory.exists() {
            cleanup_dir = Some(definition.agent.target.directory.clone());
        }
    }
    let result = (|| {
        let (mut definition, identity) =
            prepare(host, definition, Some(&previous.definition.agent.target))?;
        let target_changed = !previous_target.matches(&identity);
        definition.visibility = definition.visibility.or(previous.definition.visibility);
        definition.settle_account(Some(&previous.definition));
        let material = definition.needs_consent_again(&previous.definition, target_changed);
        let scope_changed =
            definition.is_project_agnostic() != previous.definition.is_project_agnostic();
        let new_agent = !definition.same_launch_as(&previous.definition)
            || (material && target_changed)
            || scope_changed;
        if new_agent {
            retire_reuse_under_control(host, &previous, revision)?;
        }
        let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        save(&mut registry, definition, identity)
    })();
    if result.is_err()
        && let Some(dir) = cleanup_dir
    {
        let _ = std::fs::remove_dir(dir);
    }
    result
}

pub(super) fn remove(host: &SharedHost, id: Uuid, revision: u64) -> Result<(), String> {
    let registry = agent_execution::registry(host)?;
    let automation = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .automation(id)?;
    retire_reuse_under_control(host, &automation, revision)?;
    registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove_automation(id, revision, now()?)?;
    if automation.definition.is_project_agnostic()
        && let Some(dirs) = crate::instance::project_dirs()
    {
        let bot_dir = crate::automations::bot_workspace_dir(dirs.data_dir(), id);
        let _ = std::fs::remove_dir(bot_dir);
    }
    Ok(())
}

/// Management RPCs hold shared control admission; the execution service additionally
/// checks the exact latest run under its per-agent gate before closing it.
fn retire_reuse_under_control(
    host: &SharedHost,
    automation: &Automation,
    revision: u64,
) -> Result<(), String> {
    if automation.revision != revision {
        return Err(
            "The automation changed before this action; review its current definition".into(),
        );
    }
    if automation.active_firing.is_some() || automation.blocked.is_some() {
        let waits = agent_execution::registry(host)?
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .automation_run_waits(automation)?;
        return Err(if waits {
            crate::host::model::CANCEL_WAITING.into()
        } else {
            "Resolve the active or interrupted run before changing or removing this automation"
                .into()
        });
    }
    let Some(agent) = automation.reuse_agent else {
        return Ok(());
    };
    let registry = agent_execution::registry(host)?;
    let run = {
        let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let kept = registry.agent(agent)?;
        if kept.closed {
            return Ok(());
        }
        // A person who used the chat may still be at it.
        if registry.person_uses_kept_chat(&kept)? {
            registry.give_kept_chat_away(agent)?;
            return Ok(());
        }
        registry.latest_agent_run(agent)?
    };
    match agent_execution::reconcile_agent_run_under_control(
        host,
        &run,
        agent_execution::AutomationRelease::Close,
    )? {
        agent_execution::Reconciliation::Closed => Ok(()),
        agent_execution::Reconciliation::Idle | agent_execution::Reconciliation::ExitedAgain => Err("The provider did not confirm its close".into()),
        agent_execution::Reconciliation::Busy | agent_execution::Reconciliation::LeftAtWork | agent_execution::Reconciliation::AwaitingConsoleOutput => Err("The provider is still busy; wait until it is idle before changing or removing the automation.".into()),
        agent_execution::Reconciliation::UserOwned => Err("Interactive work owns this provider. Close it before changing or removing the automation.".into()),
    }
}

/// Keeps the saved reuse time, saved command and bot options on an edit from
/// a peer whose positional layout has no place for them, which would otherwise
/// clear them without the person having changed them. Instructions they
/// changed there take the command's place.
pub(in crate::host) fn keep_what_older_peers_lack(
    host: &SharedHost,
    operation: &mut crate::automations::Request,
) {
    use crate::automations::{Request, SessionMode};
    let Request::Edit { id, definition, .. } = operation else {
        return;
    };
    let Ok((saved, shown)) = agent_execution::registry(host).and_then(|registry| {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        Ok((
            registry.automation(*id)?.definition,
            registry.shown_automation(*id)?.definition,
        ))
    }) else {
        return;
    };
    if definition.session_mode == SessionMode::Reuse && saved.session_mode == SessionMode::Reuse {
        definition.reuse_minutes = definition.reuse_minutes.or(saved.reuse_minutes);
    }
    if definition.command.is_none() && [&saved.prompt, &shown.prompt].contains(&&definition.prompt)
    {
        definition.command = saved.command;
    }
    if definition.bot.is_default() && !saved.bot.is_default() {
        definition.bot = saved.bot;
    }
}

/// Keeps saved bot-only fields (`pinned`, `project_agnostic`, `extra_triggers`)
/// on an edit from a JSON peer that lacks `Capability::BotAutomations` and
/// therefore omits them. Unlike [`keep_what_older_peers_lack`], this does not
/// preserve `reuse_minutes` or `command`, which `AutomationJson` peers already
/// know about and may intentionally clear.
pub(in crate::host) fn keep_bot_options_for_older_peers(
    host: &SharedHost,
    operation: &mut crate::automations::Request,
) {
    let crate::automations::Request::Edit { id, definition, .. } = operation else {
        return;
    };
    if !definition.bot.is_default() {
        return;
    }
    let Ok(saved) = agent_execution::registry(host).and_then(|registry| {
        Ok(registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .automation(*id)?
            .definition)
    }) else {
        return;
    };
    if !saved.bot.is_default() {
        definition.bot = saved.bot;
    }
}

/// What [`retire_expired_reuse`] did.
#[derive(Debug, Default)]
pub(in crate::host) struct ReuseRetirement {
    /// When the next idle agent outlives its reuse time.
    pub(in crate::host) next: Option<u64>,
    /// An agent's provider was still settling; try again shortly.
    pub(in crate::host) settling: bool,
    /// An agent's subagents are still at work, or being stopped.
    pub(in crate::host) held: bool,
    /// The agents whose provider couldn't be stopped, and why. They stay
    /// their automation's, to try again.
    pub(in crate::host) failed: Vec<(crate::model::AgentId, String)>,
}

/// Stops the idle agents automations keep for their next run once they
/// have waited longer than their automation's reuse time, as a fresh run's
/// agent is stopped, so that next run starts a new conversation. A chat that a
/// person used becomes theirs instead, once nothing is under way there. `only`
/// narrows it to one automation. The caller holds shared control admission.
pub(in crate::host) fn retire_expired_reuse(
    host: &SharedHost,
    registry: &agent_execution::SharedRegistry,
    only: Option<Uuid>,
    now_ms: u64,
) -> Result<ReuseRetirement, String> {
    use agent_execution::Reconciliation;
    let (expired, next) = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .expired_reuse_agents(only, now_ms)?;
    let mut done = ReuseRetirement {
        next,
        ..Default::default()
    };
    for (automation, run) in expired {
        let used = {
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            let agent = registry.agent(run.agent)?;
            registry.person_uses_kept_chat(&agent)?.then_some(agent)
        };
        if let Some(agent) = used {
            if agent_execution::is_at_work(host, &agent) {
                done.held = true;
            } else if let Err(error) = registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .give_kept_chat_away(agent.id)
            {
                done.failed.push((agent.id, error));
            }
            continue;
        }
        // Fenced on this exact run: one a new run reached first is left to
        // that run, and reused.
        match agent_execution::reconcile_agent_run_under_control(
            host,
            &run,
            agent_execution::AutomationRelease::Fresh,
        ) {
            Ok(Reconciliation::Closed | Reconciliation::Idle) => {
                host.execution().none_left_at_work(run.id);
                if let Err(error) = registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .release_expired_reuse(automation, run.agent)
                {
                    done.failed.push((run.agent, error));
                }
            }
            Ok(Reconciliation::LeftAtWork) => done.held = true,
            Ok(Reconciliation::Busy | Reconciliation::AwaitingConsoleOutput) => {
                done.settling = true;
            }
            // The person took it over: it is theirs now, not reused. Only a
            // release that keeps the chat for a next run looks at two exits.
            Ok(Reconciliation::UserOwned | Reconciliation::ExitedAgain) => {}
            Err(error) => done.failed.push((run.agent, error)),
        }
    }
    Ok(done)
}

pub(super) fn enabled(
    host: &SharedHost,
    id: Uuid,
    revision: u64,
    enabled: bool,
    confirmed: bool,
    shown_command: Option<u64>,
) -> Result<Automation, String> {
    let registry = agent_execution::registry(host)?;
    let (automation, identity) = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .automation_for_start(id)?;
    if automation.revision != revision {
        return Err(
            "The automation changed; review its current definition before enabling it".into(),
        );
    }
    let now = now()?;
    let next = if enabled {
        automation.definition.startable()?;
        validate_target(host, &automation.definition, &identity)?;
        if !automation.definition.is_project_agnostic() {
            refuse_without_checkout(host, &automation.definition.agent.target)?;
        }
        // Asked last, so that a request without it only looks at the folder.
        if !confirmed {
            return Err(crate::automations::CONFIRM_ENABLING.into());
        }
        // Resolving an explicit saved account fails if that account was removed;
        // enabling never silently substitutes a project's new default account.
        agent_execution::selected_account(&automation.definition.agent)?;
        next_after_definition(&automation.definition, now)?
    } else {
        None
    };
    if automation.definition.has_permission_prompt() {
        let waiting = super::prompts::waiting_prompts(host);
        let waiting = if waiting.is_empty() {
            Vec::new()
        } else {
            let projects = registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .projects()?;
            waiting
                .into_iter()
                .map(|(session, directory, requests)| {
                    crate::host::model::automation_prompts::WaitingSession {
                        session,
                        project: crate::project_location::place_among(&directory, &projects)
                            .project,
                        requests,
                    }
                })
                .collect()
        };
        let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        if enabled {
            registry.require_shown_command(id, shown_command)?;
        }
        registry
            .set_prompt_automation_enabled(id, revision, enabled, next, confirmed, &waiting, now)
    } else if !automation.definition.has_schedule() {
        let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        if enabled {
            registry.require_shown_command(id, shown_command)?;
        }
        registry.set_event_automation_enabled(id, revision, enabled, confirmed, now)
    } else {
        let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        if enabled {
            registry.require_shown_command(id, shown_command)?;
        }
        registry.set_automation_enabled(id, revision, next, confirmed, now)
    }
}

/// Refuses to turn on work in a project's Git directory, where a built-in is
/// still added, off, while its checkout can't be found, and where earlier
/// releases saved a submodule's automations. Moving one is for the person to
/// do, since they consent to where it runs.
fn refuse_without_checkout(
    host: &SharedHost,
    target: &crate::agent_execution::Target,
) -> Result<(), String> {
    let model = agent_execution::registry(host)?
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .model()?;
    let project = crate::project_location::resolve(&target.repository, Some(&model))?;
    let start =
        crate::project_location::start_directory(target.directory.clone(), &project, &project.key)?;
    if start != target.directory {
        return Err(format!(
            "This automation would run in the folder where Git keeps the project's data. Edit it and choose the project's main folder, {}, then turn it on",
            start.display()
        ));
    }
    Ok(())
}

/// Where an automation added to, or moved to, the open project at
/// `repository` runs: the project's own checkout, not its Git directory,
/// unless that checkout is gone.
pub(super) fn project_target(repository: std::path::PathBuf) -> crate::agent_execution::Target {
    let checkout = crate::workspace_model::primary_checkout(&repository);
    crate::agent_execution::Target {
        directory: if checkout.is_dir() {
            checkout.to_path_buf()
        } else {
            repository.clone()
        },
        repository,
        placement: None,
    }
}

/// An automation that moved to another project: its edit version before,
/// and after.
pub(in crate::host) struct Moved {
    pub(in crate::host) id: Uuid,
    pub(in crate::host) from: u64,
    pub(in crate::host) to: u64,
}

/// What [`move_stranded`] did.
#[derive(Default)]
pub(super) struct Moves {
    pub(super) moved: Vec<Moved>,
    /// Those that couldn't move, and why. Each is tried again at the next
    /// look; until it moves, its runs are refused, so its prompts go to the
    /// person.
    pub(super) failed: Vec<(Uuid, String)>,
}

/// Moves each automation answering prompts in every project whose own
/// project closed to the first open project, keeping it on or off. One
/// still running moves at a later look, as does one whose idle agent can't
/// be closed yet, reported in [`Moves::failed`]. With no project open there
/// is nowhere to move: closing the last one turned them off. The caller
/// holds shared control admission and is the only one starting their runs.
pub(super) fn move_stranded(host: &SharedHost) -> Result<Moves, String> {
    let registry = agent_execution::registry(host)?;
    let (stranded, project) = {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let stranded = registry.stranded_automations()?;
        if stranded.is_empty() {
            return Ok(Moves::default());
        }
        (stranded, registry.projects()?.into_iter().next())
    };
    let mut moves = Moves::default();
    let Some(project) = project else {
        return Ok(moves);
    };
    for automation in stranded {
        // It moves once its run is wound up; one held by an interrupted
        // run answers nothing until the person resolves it.
        if automation.active_firing.is_some() || automation.blocked.is_some() {
            continue;
        }
        let result =
            retire_reuse_under_control(host, &automation, automation.revision).and_then(|()| {
                let mut definition = automation.definition.clone();
                definition.agent.target = project_target(project.repository.clone());
                let (definition, identity) = prepare_builtin(host, definition, None)?;
                registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .move_automation(
                        automation.id,
                        automation.revision,
                        definition,
                        now()?,
                        identity,
                    )
            });
        match result {
            Ok(after) => moves.moved.push(Moved {
                id: automation.id,
                from: automation.revision,
                to: after.revision,
            }),
            Err(error) => moves.failed.push((automation.id, error)),
        }
    }
    Ok(moves)
}

/// When a scheduled automation next runs after `now_ms`; none for one an
/// event starts. Fails for a schedule that can't run.
pub(super) fn next_after(
    when: &crate::automations::When,
    now_ms: u64,
) -> Result<Option<crate::automations::Occurrence>, String> {
    when.schedule()
        .map(|schedule| Compiled::new(schedule)?.next_after(now_ms))
        .transpose()
}

pub(super) fn next_after_definition(
    definition: &Definition,
    now_ms: u64,
) -> Result<Option<crate::automations::Occurrence>, String> {
    let mut earliest: Option<crate::automations::Occurrence> = None;
    for trigger in definition.all_triggers() {
        if let Some(schedule) = trigger.schedule() {
            let next = Compiled::new(schedule)?.next_after(now_ms)?;
            if earliest
                .as_ref()
                .is_none_or(|current| next.due_ms < current.due_ms)
            {
                earliest = Some(next);
            }
        }
    }
    Ok(earliest)
}

/// Why an agent can't ask for an automation an event or external/command
/// trigger starts, a project-agnostic/pinned bot, or a built-in: only the
/// person sets those up.
const ANSWERING_IS_PERSONS: &str =
    "Only you can set up bots, project-agnostic workspaces, built-ins, or non-scheduled triggers";
/// Why an agent can't ask for an automation that runs a saved command: the
/// request would show what it says now, not what it may say later.
const COMMAND_IS_PERSONS: &str = "Only the person can have an automation run a saved command. Put the instructions in the request itself";

fn prepare(
    host: &SharedHost,
    mut definition: Definition,
    saved: Option<&crate::agent_execution::Target>,
) -> Result<(Definition, target::Identity), String> {
    definition.settle_images(None);
    let prepared = prepare_builtin(host, definition, saved)?;
    for image in prepared.0.images() {
        crate::chat::attachment_assets::keep(image)?;
    }
    // Names none where each of its runs is to be routed as it starts.
    agent_execution::selected_account(&prepared.0.agent)?;
    Ok(prepared)
}

/// Returns `true` when `candidate` is an absolute path strictly beneath
/// `bots_root` with no `..` traversal components.
fn is_lexically_under_bots_root(candidate: &std::path::Path, bots_root: &std::path::Path) -> bool {
    use std::path::Component;
    if !candidate.is_absolute()
        || !bots_root.is_absolute()
        || candidate
            .components()
            .any(|component| matches!(component, Component::ParentDir))
        || bots_root
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return false;
    }
    fn normalized(path: &std::path::Path) -> Vec<Component<'_>> {
        path.components()
            .filter(|component| !matches!(component, Component::CurDir))
            .collect()
    }
    let root_parts = normalized(bots_root);
    let candidate_parts = normalized(candidate);
    candidate_parts.len() > root_parts.len() && candidate_parts.starts_with(&root_parts)
}

/// As [`prepare`], for a built-in added off or moved: one whose account was
/// removed is refused only once it is to start.
///
/// One that keeps its `saved` target stays where it is, even at a Git
/// directory whose checkout is known by now: moving it would pause it over an
/// edit of something else.
pub(super) fn prepare_builtin(
    host: &SharedHost,
    mut definition: Definition,
    saved: Option<&crate::agent_execution::Target>,
) -> Result<(Definition, target::Identity), String> {
    definition.validate()?;
    next_after_definition(&definition, now()?)?;
    if definition.is_project_agnostic() {
        if !definition.agent.target.directory.is_absolute() {
            return Err("Bot workspace directory must be an absolute path".into());
        }
        if definition
            .agent
            .target
            .directory
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
        {
            return Err("Bot workspace directory must not contain '..'".into());
        }
        let mut created_bot_dir = None;
        if !definition.agent.target.directory.exists() {
            let bots_root = crate::instance::project_dirs().map(|d| d.data_dir().join("bots"));
            let under_bots_root = bots_root.as_deref().is_some_and(|root| {
                is_lexically_under_bots_root(&definition.agent.target.directory, root)
            });
            if under_bots_root {
                crate::secure_file::prepare_private_directory(&definition.agent.target.directory)
                    .map_err(|error| format!("Cannot create bot directory: {error}"))?;
                created_bot_dir = Some(definition.agent.target.directory.clone());
            } else {
                return Err(format!(
                    "Bot directory does not exist: {}",
                    definition.agent.target.directory.display()
                ));
            }
        }
        let result = (|| {
            let directory = std::fs::canonicalize(&definition.agent.target.directory)
                .map_err(|error| format!("Cannot open the bot directory: {error}"))?;
            if !directory.is_dir() {
                return Err("Bot workspace path must be a directory".into());
            }
            definition.agent.target.directory = directory.clone();
            definition.agent.target.repository = directory;
            definition.agent.target.placement = None;
            let directory =
                target::open(&definition.agent.target.directory).map_err(|e| e.to_string())?;
            let identity = target::Identity::capture(&directory).map_err(|e| e.to_string())?;
            validate_open_target(host, &definition, &directory, &identity)
                .map_err(|(why, _)| why)?;
            Ok((definition, identity))
        })();
        if result.is_err()
            && let Some(dir) = created_bot_dir
        {
            let _ = std::fs::remove_dir(dir);
        }
        return result;
    }
    let model = agent_execution::registry(host)?
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .model()?;
    let unmoved = saved == Some(&definition.agent.target);
    let directory = target_folder(&definition.agent.target)?;
    let project =
        crate::project_location::resolve(&definition.agent.target.repository, Some(&model))?;
    definition.agent.target.directory = if unmoved {
        directory
    } else {
        match crate::project_location::start_directory(directory.clone(), &project, &project.key) {
            Ok(directory) => directory,
            // The project still gets its built-ins.
            Err(_) if definition.builtin.is_some() => directory,
            Err(error) => return Err(error),
        }
    };
    definition.agent.target.repository = project.key;
    let directory = target::open(&definition.agent.target.directory).map_err(|e| e.to_string())?;
    let identity = target::Identity::capture(&directory).map_err(|e| e.to_string())?;
    validate_open_target(host, &definition, &directory, &identity).map_err(|(why, _)| why)?;
    Ok((definition, identity))
}

/// Where the folder `target` works in is, or why it or its project's can't be
/// used, for the person who chose them.
fn target_folder(target: &crate::agent_execution::Target) -> Result<std::path::PathBuf, String> {
    let repository = &target.repository;
    // A project is known by its Git directory, a person knows its folder.
    let project = crate::project_location::main_checkout_of(repository).unwrap_or(repository);
    // First, as a folder in a project that is gone is gone with it.
    std::fs::canonicalize(repository)
        .map_err(|error| cannot_open("project's folder", project, &error))?;
    std::fs::canonicalize(&target.directory)
        .map_err(|error| cannot_open("folder", &target.directory, &error))
}

fn cannot_open(what: &str, folder: &std::path::Path, error: &std::io::Error) -> String {
    use std::io::ErrorKind;
    let folder = folder.display();
    match error.kind() {
        ErrorKind::NotFound => {
            format!("The {what} isn't there: {folder}. It may have been moved or deleted.")
        }
        ErrorKind::PermissionDenied => {
            format!("cagents doesn't have permission to open the {what}: {folder}.")
        }
        _ => format!("Cannot open the {what} {folder}: {error}"),
    }
}

pub(super) fn validate_target(
    host: &SharedHost,
    definition: &Definition,
    identity: &target::Identity,
) -> Result<(Arc<File>, target::Identity), String> {
    target_to_start(host, definition, identity).map_err(|(why, _)| why)
}

/// Why a request to add an automation can't be approved. It has no page to
/// confirm a folder on: only the agent that asked can name the folder again.
fn proposal_refusal((why, problem): target::Refusal) -> String {
    match problem {
        StartProblem::FolderUnconfirmed => "cagents can't tell whether the folder is still the one this request named. Decline it, then ask the agent to prepare it again.".into(),
        StartProblem::FolderDifferent => "A different folder is now where this request's folder was. Decline it, then ask the agent to prepare it again.".into(),
        StartProblem::Folder if why == StartProblem::Folder.why_paused() => "This request's folder isn't there: it may have been moved or deleted. Decline it, then ask the agent to prepare it again.".into(),
        _ => why,
    }
}

/// As [`validate_target`], with what a refusal says is wrong: only the folder
/// itself is a problem with the folder.
///
/// The retained descriptor is passed to the execution service's actual spawn
/// boundary. Providers that re-resolve paths also validate it before commands.
pub(super) fn target_to_start(
    host: &SharedHost,
    definition: &Definition,
    identity: &target::Identity,
) -> Result<(Arc<File>, target::Identity), target::Refusal> {
    let (directory, current) = target::verify(&definition.agent.target.directory, identity)?;
    validate_open_target(host, definition, &directory, &current)?;
    Ok((directory, current))
}

fn validate_open_target(
    host: &SharedHost,
    definition: &Definition,
    directory: &File,
    identity: &target::Identity,
) -> Result<(), target::Refusal> {
    let other = |error: String| (error, StartProblem::Other);
    let place = &definition.agent.target;
    if !definition.is_project_agnostic() {
        let projects = agent_execution::registry(host)
            .map_err(other)?
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .projects()
            .map_err(other)?;
        agent_execution::working_directory::ensure_in_project(
            &place.directory,
            &place.repository,
            &projects,
        )
        .map_err(|error| {
            let open = projects
                .iter()
                .any(|project| project.repository == place.repository);
            let problem = if open {
                StartProblem::Folder
            } else {
                StartProblem::Other
            };
            (error, problem)
        })?;
    }
    // Detect replacement during discovery too; retain the original descriptor.
    target::reopen(&place.directory, identity.raw())?;
    // Prechecks run here directly; accepted work is refused again at launch.
    crate::host::worktree_removal::ensure_outside_directory(host, directory)
        .map_err(|error| other(error.message))
}

pub(super) fn now() -> Result<u64, String> {
    crate::chat::now_ms().ok_or_else(|| "The system clock is outside the supported range".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::automations::DirectoryIdentity;
    use crate::{
        agent_execution::Authority,
        automations::Request,
        host::state::HostState,
        model::{BootId, HostIncarnation, HostSessionId, HostSessionProof},
    };

    #[test]
    fn a_folder_that_is_gone_is_refused_by_its_name() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let folder = |repository: &std::path::Path, directory: &std::path::Path| {
            target_folder(&crate::agent_execution::Target {
                repository: repository.into(),
                directory: directory.into(),
                placement: None,
            })
        };
        let site = root.join("site");
        let worktree = root.join("site-fix");
        let gone = format!(
            "The project's folder isn't there: {}. It may have been moved or deleted.",
            site.display()
        );
        for (repository, directory) in [
            (&site, &site),
            (&site.join(".git"), &site),
            (&site.join(".git"), &worktree),
        ] {
            assert_eq!(folder(repository, directory), Err(gone.clone()));
        }

        // Its project is there still, and only the worktree isn't.
        std::fs::create_dir_all(site.join(".git")).unwrap();
        let gone = format!(
            "The folder isn't there: {}. It may have been moved or deleted.",
            worktree.display()
        );
        assert_eq!(folder(&site.join(".git"), &worktree), Err(gone));
        assert_eq!(folder(&site.join(".git"), &site), Ok(site));
    }

    #[test]
    fn inherited_execution_authority_cannot_manage_automations() {
        let host = Arc::new(crate::host::state::HostLock::new(HostState::new(
            HostSessionProof {
                host_session_id: HostSessionId::new("automation-authority-fixture"),
                boot_id: BootId::new("boot"),
                host_incarnation: HostIncarnation::new("incarnation"),
            },
        )));
        // No registry is installed: denial must precede even reading shared
        // automation definitions, rather than rely on a CLI-only restriction.
        let definition = crate::automations::builtin::default(
            crate::automations::builtin::PERMISSION_REVIEWER,
            project_target("/fixture".into()),
        )
        .unwrap();
        let id = Uuid::new_v4();
        let turn_on = |confirmed| Request::SetEnabled {
            id,
            revision: 1,
            enabled: true,
            confirmed,
            shown_command: None,
        };
        for request in [
            Request::ResolveProposal {
                id,
                revision: 1,
                approved: true,
                shown_images: false,
            },
            // Those that look at the folder now at an automation's path and
            // confirm it.
            turn_on(false),
            turn_on(true),
            Request::Edit {
                id,
                revision: 1,
                definition,
            },
        ] {
            let error = process_under_control(
                &host,
                Authority::session("private-child-capability".into()),
                request,
            )
            .unwrap_err();
            assert!(matches!(&error, Error::PermissionDenied(_)));
            assert!(
                error
                    .to_string()
                    .contains("does not grant automation management")
            );
            assert!(!error.to_string().contains("private-child-capability"));
        }
    }

    #[test]
    fn a_request_whose_folder_is_in_doubt_says_to_prepare_it_again() {
        for doubt in [
            StartProblem::Folder,
            StartProblem::FolderUnconfirmed,
            StartProblem::FolderDifferent,
        ] {
            let refusal = proposal_refusal((doubt.why_paused().into(), doubt));
            assert!(refusal.ends_with("ask the agent to prepare it again."));
            assert!(!refusal.contains("confirm"), "it has no page to do it on");
            assert!(!refusal.contains("Edit"), "nor one to change it on");
        }
        assert_eq!(
            proposal_refusal(("Another reason".into(), StartProblem::Folder)),
            "Another reason"
        );
    }

    /// The automation's page asks without confirming to learn what is at its
    /// path now, which must never turn it on.
    #[test]
    fn asking_to_enable_without_confirming_only_looks_at_the_folder() {
        use crate::{model::ProjectKind, workspace_model::ModelEdit};
        let name = "host::automations::service::tests::asking_to_enable_without_confirming_only_looks_at_the_folder";
        if crate::host::agent_execution::tests::isolated(name).is_some() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let project = root.path().canonicalize().unwrap().join("project");
        std::fs::create_dir(&project).unwrap();
        let mut registry =
            crate::host::model::Registry::at(&root.path().join("registry.sqlite3")).unwrap();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: project.clone(),
                name: "Fixture".into(),
                kind: ProjectKind::Folder,
            })
            .unwrap();
        let definition: Definition = serde_json::from_value(serde_json::json!({
            "name":"Daily check", "prompt":"Fixture prompt",
            "agent":{"provider":"Claude","account":null,"target":{"repository":project,"directory":project,"channel":null},"surface":"Chat","model":null,"permission_mode":null},
            "schedule":{"pattern":{"daily":{"hour":9,"minute":0}},"timezone":"UTC"},
            "session_mode":"fresh","precheck":null
        }))
        .unwrap();
        let current = target::Identity::capture(&File::open(&project).unwrap()).unwrap();
        // As saved before the filesystem's evidence was, under a device number
        // from before a restart.
        let renumbered = DirectoryIdentity {
            device: current.raw().device ^ 1,
            inode: current.raw().inode,
        };
        let same = registry
            .create_automation(definition.clone(), 100, current)
            .unwrap();
        let old = registry
            .create_automation(definition, 100, renumbered)
            .unwrap();
        let mut state = HostState::new(HostSessionProof {
            host_session_id: HostSessionId::new("automation-folder-fixture"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("incarnation"),
        });
        state.install_model(registry);
        let host = Arc::new(crate::host::state::HostLock::new(state));
        let look = |automation: &Automation| {
            enabled(&host, automation.id, automation.revision, true, false, None).unwrap_err()
        };
        assert_eq!(look(&same), crate::automations::CONFIRM_ENABLING);
        assert_eq!(look(&old), StartProblem::FolderUnconfirmed.why_paused());

        // Saved as it is, it has the folder now there, and stays off.
        let saved = edit(&host, old.id, old.revision, old.definition).unwrap();
        assert!(!saved.enabled);
        assert_eq!(look(&saved), crate::automations::CONFIRM_ENABLING);

        std::fs::rename(&project, root.path().join("moved")).unwrap();
        std::fs::create_dir(&project).unwrap();
        assert_eq!(look(&saved), StartProblem::FolderDifferent.why_paused());
        let registry = agent_execution::registry(&host).unwrap();
        for id in [same.id, saved.id] {
            assert!(!registry.lock().unwrap().automation(id).unwrap().enabled);
        }
    }

    #[test]
    fn enabling_refuses_a_saved_permission_mode_its_provider_lacks() {
        use crate::{model::ProjectKind, workspace_model::ModelEdit};
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("registry.sqlite3");
        let mut registry = crate::host::model::Registry::at(&path).unwrap();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: root.path().to_owned(),
                name: "Fixture".into(),
                kind: ProjectKind::Folder,
            })
            .unwrap();
        let definition = serde_json::from_value(serde_json::json!({
            "name":"Plan check", "prompt":"Fixture prompt",
            "agent":{"provider":"Antigravity","account":null,"target":{"repository":root.path(),"directory":root.path(),"channel":null},"surface":"Chat","model":null,"permission_mode":"plan"},
            "schedule":{"pattern":{"daily":{"hour":9,"minute":0}},"timezone":"UTC"},
            "session_mode":"fresh","precheck":null
        }))
        .unwrap();
        let automation = registry
            .create_automation(
                definition,
                100,
                crate::automations::DirectoryIdentity {
                    device: 1,
                    inode: 1,
                },
            )
            .unwrap();
        // Saved before each provider's permission modes were checked.
        let changed = rusqlite::Connection::open(&path)
            .unwrap()
            .execute(
                "UPDATE automations SET record=replace(record, '\"permission_mode\":\"plan\"', '\"permission_mode\":\"never\"') WHERE id=?1",
                [automation.id.to_string()],
            )
            .unwrap();
        assert_eq!(changed, 1);
        let mut state = HostState::new(HostSessionProof {
            host_session_id: HostSessionId::new("automation-mode-fixture"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("incarnation"),
        });
        state.install_model(registry);
        let host = Arc::new(crate::host::state::HostLock::new(state));
        assert_eq!(
            enabled(&host, automation.id, automation.revision, true, true, None).unwrap_err(),
            "Antigravity has no permission mode \"never\"; choose default, acceptEdits, auto, \
             plan or bypassPermissions. Edit the automation's permission mode to run it again."
        );
        let saved = agent_execution::registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .automation(automation.id)
            .unwrap();
        assert!(!saved.enabled);
    }

    #[test]
    fn a_create_request_sent_again_makes_no_second_automation() {
        use crate::automations::Response;
        let name = "host::automations::service::tests::a_create_request_sent_again_makes_no_second_automation";
        if crate::host::agent_execution::tests::isolated(name).is_some() {
            return;
        }
        let (host, request, _) = crate::host::agent_execution::tests::fixture();
        let crate::agent_execution::Destination::New(agent) = request.destination else {
            unreachable!()
        };
        let definition: Definition = serde_json::from_value(serde_json::json!({
            "name": "Daily check", "prompt": "Fixture prompt", "agent": agent,
            "schedule": {"pattern": {"daily": {"hour": 9, "minute": 0}}, "timezone": "UTC"},
            "session_mode": "fresh", "precheck": null
        }))
        .unwrap();
        let id = Uuid::new_v4();
        let create = |id| {
            let request = Request::Create {
                id,
                definition: definition.clone(),
            };
            match process_under_control(&host, Authority::default(), request).unwrap() {
                Response::Automation(automation) => automation.id,
                other => panic!("expected the automation, got {other:?}"),
            }
        };
        assert_eq!(create(Some(id)), id);
        assert_eq!(create(Some(id)), id);
        // An older app names none.
        assert_ne!(create(None), id);
    }

    /// A definition names images by what the store here gave them. One from
    /// elsewhere, or made up, reads nothing of this computer, and no bot is
    /// saved that couldn't run.
    #[test]
    fn a_bot_is_saved_only_with_images_this_computer_keeps() {
        use crate::automations::Response;
        let name = "host::automations::service::tests::a_bot_is_saved_only_with_images_this_computer_keeps";
        if crate::host::agent_execution::tests::isolated(name).is_some() {
            return;
        }
        let (host, request, _) = crate::host::agent_execution::tests::fixture();
        let crate::agent_execution::Destination::New(agent) = request.destination else {
            unreachable!()
        };
        crate::chat::attachment_assets::with_test_image(|page| {
            let create = |change: &dyn Fn(&mut crate::chat::ImageReference)| {
                let mut image = page.reference.clone().unwrap();
                change(&mut image);
                let definition: Definition = serde_json::from_value(serde_json::json!({
                    "name": "Daily check", "prompt": "Like this", "agent": agent,
                    "schedule": {"pattern": {"daily": {"hour": 9, "minute": 0}}, "timezone": "UTC"},
                    "session_mode": "fresh", "precheck": null, "images": [image]
                }))
                .unwrap();
                let id = Some(Uuid::new_v4());
                let request = Request::Create { id, definition };
                process_under_control(&host, Authority::default(), request)
            };
            let automation = |response| match response {
                Response::Automation(saved) => saved,
                other => panic!("expected the automation, got {other:?}"),
            };
            let saved = automation(create(&|_| {}).unwrap());
            let token = page.reference.as_ref().unwrap().token();
            assert_eq!(saved.definition.prompt, format!("Like this {token}"));
            assert_eq!(saved.definition.images().len(), 1);

            // Saved again without a word of its images, it keeps them, and
            // with none, it has none.
            let edit = |revision, images| {
                let mut definition = saved.definition.clone();
                definition.prompt = "Like that".into();
                definition.bot.images = images;
                let request = Request::Edit {
                    id: saved.id,
                    revision,
                    definition,
                };
                automation(process_under_control(&host, Authority::default(), request).unwrap())
            };
            let kept = edit(saved.revision, None);
            assert_eq!(kept.definition.prompt, format!("Like that {token}"));
            assert_eq!(kept.definition.images(), saved.definition.images());
            let removed = edit(kept.revision, Some(Vec::new()));
            assert_eq!(removed.definition.prompt, "Like that");
            assert_eq!(removed.definition.bot.images, None);
            let show = Request::Show { id: saved.id };
            let shown = process_under_control(&host, Authority::default(), show).unwrap();
            assert_eq!(automation(shown).definition.bot.images, None);
            let forgeries: [&dyn Fn(&mut crate::chat::ImageReference); 4] = [
                &|image| image.id = Uuid::new_v4(),
                &|image| image.device = Uuid::new_v4(),
                &|image| image.sha256 = "0".repeat(64),
                &|image| image.extension = "../../etc/passwd".into(),
            ];
            for forgery in forgeries {
                assert!(create(forgery).is_err());
            }
        });
    }

    #[test]
    fn scoped_inspection_requires_authentication_instead_of_falling_back_to_user() {
        let root = tempfile::tempdir().unwrap();
        let registry =
            crate::host::model::Registry::at(&root.path().join("registry.sqlite3")).unwrap();
        let mut state = HostState::new(HostSessionProof {
            host_session_id: HostSessionId::new("automation-scope-fixture"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("incarnation"),
        });
        state.install_model(registry);
        let host = Arc::new(crate::host::state::HostLock::new(state));
        let error = process_under_control(
            &host,
            Authority::session("unregistered-capability".into()),
            Request::List {
                after: None,
                limit: 1,
            },
        )
        .unwrap_err();
        assert!(matches!(&error, Error::PermissionDenied(_)));
        assert!(
            error
                .to_string()
                .contains("Invalid agent session authority")
        );
        assert!(!error.to_string().contains("unregistered-capability"));
    }
    #[test]
    fn automation_lifecycle_audit_scopes_live_hosted_reads_and_never_dispatches() {
        use crate::automations::{Request, Response, Schedule, SchedulePattern, SessionMode};
        use std::time::{Duration, Instant};
        let name = "host::automations::service::tests::automation_lifecycle_audit_scopes_live_hosted_reads_and_never_dispatches";
        if crate::host::agent_execution::tests::isolated(name).is_some() {
            return;
        }
        let (host, request, path) = crate::host::agent_execution::tests::fixture();
        let accepted = agent_execution::submit(&host, &Authority::default(), request).unwrap();
        let registry = agent_execution::registry(&host).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let run = registry.lock().unwrap().agent_run(accepted.run.id).unwrap();
            if run.state.is_terminal() {
                assert_eq!(run.state, crate::agent_execution::State::Succeeded);
                break;
            }
            assert!(Instant::now() < deadline, "fake provider did not settle");
            std::thread::sleep(Duration::from_millis(10));
        }
        let (authority, own, other) = {
            let mut registry = registry.lock().unwrap();
            let session = registry.agent(accepted.agent.id).unwrap().session.unwrap();
            let authority = registry.retained_agent_authority(session.id()).unwrap();
            let own_definition = Definition {
                name: "Own receipt".into(),
                prompt: "PRIVATE_AUDIT_PROMPT".into(),
                agent: accepted.agent.spec.clone(),
                when: crate::automations::When::Schedule(Schedule {
                    pattern: SchedulePattern::Daily { hour: 0, minute: 0 },
                    timezone: "UTC".into(),
                }),
                builtin: None,
                bot: Default::default(),
                visibility: None,
                session_mode: SessionMode::Fresh,
                reuse_minutes: None,
                account_chosen: false,
                command: None,
                precheck: None,
            };
            let own = registry
                .create_automation(
                    own_definition.clone(),
                    100,
                    DirectoryIdentity {
                        device: 1,
                        inode: 1,
                    },
                )
                .unwrap();
            let other_path = path.parent().unwrap().join("other-project");
            std::fs::create_dir(&other_path).unwrap();
            registry
                .apply(&crate::workspace_model::ModelEdit::OpenProject {
                    repository: other_path.clone(),
                    name: "Other project".into(),
                    kind: crate::model::ProjectKind::Folder,
                })
                .unwrap();
            let mut other_definition = own_definition;
            other_definition.agent.target.repository = other_path.clone();
            other_definition.agent.target.directory = other_path;
            let other = registry
                .create_automation(
                    other_definition,
                    100,
                    DirectoryIdentity {
                        device: 1,
                        inode: 2,
                    },
                )
                .unwrap();
            registry
                .remove_automation(own.id, own.revision, 200)
                .unwrap();
            (authority, own.id, other.id)
        };
        let root = path.parent().unwrap();
        let prompts = std::fs::read(root.join("prompts")).unwrap();
        let spawns = std::fs::read(root.join("spawns")).unwrap();
        for _ in 0..3 {
            let Response::Audit(page) = process_under_control(
                &host,
                authority.clone(),
                Request::Audit {
                    id: own,
                    before: None,
                    limit: 100,
                },
            )
            .unwrap() else {
                panic!("expected audit");
            };
            assert_eq!(page.events.len(), 2);
            let invalid_cursor = crate::host::client::process_request(
                &host,
                1,
                crate::terminal_ipc::ClientRequest::Automation {
                    authority: authority.clone(),
                    operation: Request::Audit {
                        id: own,
                        before: Some(u64::MAX),
                        limit: 100,
                    },
                },
            )
            .unwrap_err();
            assert_eq!(
                invalid_cursor.code,
                crate::terminal_ipc::ProtocolErrorCode::InvalidRequest
            );
            assert!(
                !serde_json::to_string(&page)
                    .unwrap()
                    .contains("PRIVATE_AUDIT_PROMPT")
            );
            let error = process_under_control(
                &host,
                authority.clone(),
                Request::Audit {
                    id: other,
                    before: None,
                    limit: 100,
                },
            )
            .unwrap_err();
            assert!(matches!(&error, Error::PermissionDenied(_)));
            assert!(
                error.to_string().contains("only in their own project"),
                "{error}"
            );
            // Exercise the real dispatcher classification as well as the
            // service's project-scoped typed failure, without another actor.
            let error = crate::host::client::process_request(
                &host,
                1,
                crate::terminal_ipc::ClientRequest::Automation {
                    authority: authority.clone(),
                    operation: Request::Audit {
                        id: other,
                        before: None,
                        limit: 100,
                    },
                },
            )
            .unwrap_err();
            assert_eq!(
                error.code,
                crate::terminal_ipc::ProtocolErrorCode::PermissionDenied
            );
        }
        assert_eq!(std::fs::read(root.join("prompts")).unwrap(), prompts);
        assert_eq!(std::fs::read(root.join("spawns")).unwrap(), spawns);
        assert!(matches!(
            agent_execution::process(
                &host,
                Authority::default(),
                crate::agent_execution::Operation::Close(accepted.agent.id)
            )
            .unwrap(),
            crate::agent_execution::Reply::Closed(_)
        ));
        assert!(
            process_under_control(
                &host,
                authority,
                Request::Audit {
                    id: own,
                    before: None,
                    limit: 1
                }
            )
            .is_err(),
            "closed session cannot retain project read authority"
        );
    }

    /// A firing belongs to the project it ran in. Moving its automation
    /// carries neither earlier diagnostics into the destination project nor
    /// later ones back to the source.
    #[test]
    fn hosted_run_history_keeps_each_firing_in_the_project_it_ran_in() {
        use crate::automations::{
            Precheck, Request, Response, Schedule, SchedulePattern, SessionMode, SkipReason,
            Trigger,
        };
        use crate::host::automations::precheck::Outcome;
        use std::time::{Duration, Instant};
        let name = "host::automations::service::tests::hosted_run_history_keeps_each_firing_in_the_project_it_ran_in";
        if crate::host::agent_execution::tests::isolated(name).is_some() {
            return;
        }
        let (host, request, path) = crate::host::agent_execution::tests::fixture();
        let accepted = agent_execution::submit(&host, &Authority::default(), request).unwrap();
        let registry = agent_execution::registry(&host).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let run = registry.lock().unwrap().agent_run(accepted.run.id).unwrap();
            if run.state.is_terminal() {
                break;
            }
            assert!(Instant::now() < deadline, "fake provider did not settle");
            std::thread::sleep(Duration::from_millis(10));
        }
        let identity = || DirectoryIdentity {
            device: 1,
            inode: 1,
        };
        let (authority, arrived, departed, own_firings) = {
            let mut registry = registry.lock().unwrap();
            let session = registry.agent(accepted.agent.id).unwrap().session.unwrap();
            let authority = registry.retained_agent_authority(session.id()).unwrap();
            let other = path.parent().unwrap().join("other-project");
            std::fs::create_dir(&other).unwrap();
            registry
                .apply(&crate::workspace_model::ModelEdit::OpenProject {
                    repository: other.clone(),
                    name: "Other project".into(),
                    kind: crate::model::ProjectKind::Folder,
                })
                .unwrap();
            let own = Definition {
                name: "Moved".into(),
                prompt: "Check".into(),
                agent: accepted.agent.spec.clone(),
                when: crate::automations::When::Schedule(Schedule {
                    pattern: SchedulePattern::Daily { hour: 0, minute: 0 },
                    timezone: "UTC".into(),
                }),
                builtin: None,
                bot: Default::default(),
                visibility: None,
                session_mode: SessionMode::Fresh,
                reuse_minutes: None,
                account_chosen: false,
                command: None,
                precheck: Some(Precheck {
                    command: "exit 1".into(),
                    timeout_seconds: 1,
                }),
            };
            let mut elsewhere = own.clone();
            elsewhere.agent.target.repository = other.clone();
            elsewhere.agent.target.directory = other;
            elsewhere.agent.target.placement = None;
            let mut now = 100;
            let mut fire = |registry: &mut crate::host::model::Registry,
                            automation: &crate::automations::Automation,
                            diagnostic: &str| {
                now += 100;
                let claim = registry
                    .claim_automation(
                        automation.id,
                        automation.execution_revision,
                        None,
                        Trigger::Manual {
                            request: uuid::Uuid::new_v4(),
                        },
                        None,
                        true,
                        None,
                        now,
                    )
                    .unwrap();
                registry
                    .finish_automation_precheck(
                        claim.firing.id,
                        Outcome::Stopped {
                            state: crate::automations::FiringState::Skipped,
                            skip: Some(SkipReason::PrecheckExit),
                            diagnostic: diagnostic.into(),
                        },
                        now + 1,
                    )
                    .unwrap();
                claim.firing.id
            };
            // Ran elsewhere, then moved into this conversation's project.
            let arrived = registry
                .create_automation(elsewhere.clone(), 100, identity())
                .unwrap();
            fire(&mut registry, &arrived, "OTHER_PROJECT_STDERR");
            let arrived = registry
                .edit_automation(arrived.id, arrived.revision, own.clone(), 150, identity())
                .unwrap();
            let arrived_own = fire(&mut registry, &arrived, "own after arrival");
            // Ran here, then moved away.
            let departed = registry.create_automation(own, 100, identity()).unwrap();
            let departed_own = fire(&mut registry, &departed, "own before departure");
            let departed = registry
                .edit_automation(departed.id, departed.revision, elsewhere, 150, identity())
                .unwrap();
            fire(&mut registry, &departed, "OTHER_PROJECT_STDERR");
            assert_eq!(
                registry
                    .automation_history(Some(departed.id), None, 100)
                    .unwrap()
                    .firings
                    .len(),
                2,
                "management history keeps every firing"
            );
            (
                authority,
                arrived.id,
                departed.id,
                [arrived_own, departed_own],
            )
        };
        // Without an ID it reads what ran in its project, and nothing else.
        let Response::History(page) = process_under_control(
            &host,
            authority.clone(),
            Request::History {
                id: None,
                before: None,
                limit: 2,
            },
        )
        .unwrap() else {
            panic!("expected history");
        };
        let [arrived_own, departed_own] = own_firings;
        assert_eq!(
            page.firings
                .iter()
                .map(|firing| firing.id)
                .collect::<Vec<_>>(),
            [departed_own, arrived_own]
        );
        assert_eq!(page.next, None, "the page boundary ignores other projects");
        for (id, own_firing) in [arrived, departed].into_iter().zip(own_firings) {
            let Response::History(page) = process_under_control(
                &host,
                authority.clone(),
                Request::History {
                    id: Some(id),
                    before: None,
                    limit: 1,
                },
            )
            .unwrap() else {
                panic!("expected history");
            };
            assert_eq!(
                page.firings
                    .iter()
                    .map(|firing| firing.id)
                    .collect::<Vec<_>>(),
                [own_firing]
            );
            assert_eq!(page.next, None, "the page boundary ignores other projects");
            assert!(
                !serde_json::to_string(&page)
                    .unwrap()
                    .contains("OTHER_PROJECT_STDERR")
            );
        }
        assert!(
            process_under_control(
                &host,
                authority,
                Request::History {
                    id: Some(uuid::Uuid::new_v4()),
                    before: None,
                    limit: 1,
                },
            )
            .is_err_and(|error| matches!(error, Error::PermissionDenied(_)))
        );
    }

    /// A live hosted conversation's request for approval is told to every
    /// window watching notifications, which offer it without polling.
    #[test]
    fn a_hosted_proposal_is_told_to_windows_watching_notifications() {
        use crate::automations::{Response, Schedule, SchedulePattern, SessionMode};
        use std::time::{Duration, Instant};
        let name = "host::automations::service::tests::a_hosted_proposal_is_told_to_windows_watching_notifications";
        if crate::host::agent_execution::tests::isolated(name).is_some() {
            return;
        }
        let (host, request, _) = crate::host::agent_execution::tests::fixture();
        let accepted = agent_execution::submit(&host, &Authority::default(), request).unwrap();
        let registry = agent_execution::registry(&host).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let run = registry.lock().unwrap().agent_run(accepted.run.id).unwrap();
            if run.state.is_terminal() {
                assert_eq!(run.state, crate::agent_execution::State::Succeeded);
                break;
            }
            assert!(Instant::now() < deadline, "fake provider did not settle");
            std::thread::sleep(Duration::from_millis(10));
        }
        let authority = {
            let registry = registry.lock().unwrap();
            let session = registry.agent(accepted.agent.id).unwrap().session.unwrap();
            registry.retained_agent_authority(session.id()).unwrap()
        };
        let (watching, unwatched) = {
            let mut host = host.lock().unwrap();
            let watching = host.register_client(1);
            let unwatched = host.register_client(2);
            host.watch_notifications(
                1,
                crate::notifications::Presence {
                    window: "primary".into(),
                    application: Default::default(),
                    focused_target: None,
                    sessions: Vec::new(),
                    focused: None,
                },
            );
            (watching, unwatched)
        };
        // Everything sent so far, without waiting for more.
        let told = |delivery: &crate::host::delivery::DeliveryQueue| {
            delivery.close_after_drain();
            std::iter::from_fn(|| delivery.pop())
                .filter_map(|outbound| match outbound.into_message() {
                    crate::terminal_ipc::ServerMessage::AutomationProposalsChanged {
                        repository,
                    } => Some(repository),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let Response::Proposal(proposal) = process_under_control(
            &host,
            authority,
            Request::Propose {
                request: Uuid::new_v4(),
                definition: Definition {
                    name: "Nightly recap".into(),
                    prompt: "Summarize the day".into(),
                    agent: accepted.agent.spec.clone(),
                    when: crate::automations::When::Schedule(Schedule {
                        pattern: SchedulePattern::Daily { hour: 0, minute: 0 },
                        timezone: "UTC".into(),
                    }),
                    builtin: None,
                    bot: Default::default(),
                    visibility: None,
                    session_mode: SessionMode::Fresh,
                    reuse_minutes: None,
                    account_chosen: false,
                    command: None,
                    precheck: None,
                },
            },
        )
        .unwrap() else {
            panic!("expected a proposal");
        };
        assert_eq!(
            told(&watching),
            std::slice::from_ref(&proposal.definition.agent.target.repository)
        );
        assert!(told(&unwatched).is_empty());
        assert!(matches!(
            agent_execution::process(
                &host,
                Authority::default(),
                crate::agent_execution::Operation::Close(accepted.agent.id)
            )
            .unwrap(),
            crate::agent_execution::Reply::Closed(_)
        ));
    }

    #[test]
    fn prepare_builtin_rejects_parent_dir_traversal_under_bots_root() {
        let bots_root = std::path::Path::new("/tmp/cagents-data/bots");
        assert!(is_lexically_under_bots_root(
            &bots_root.join("bot-123"),
            bots_root
        ));
        assert!(!is_lexically_under_bots_root(bots_root, bots_root));
        assert!(!is_lexically_under_bots_root(
            &bots_root.join("../escaped"),
            bots_root
        ));
        assert!(!is_lexically_under_bots_root(
            std::path::Path::new("/tmp/cagents-data/bots-evil/bot-123"),
            bots_root
        ));
        assert!(!is_lexically_under_bots_root(
            std::path::Path::new("relative/bot-123"),
            bots_root
        ));

        let root = tempfile::tempdir().unwrap();
        let registry =
            crate::host::model::Registry::at(&root.path().join("registry.sqlite3")).unwrap();
        let mut state = HostState::new(HostSessionProof {
            host_session_id: HostSessionId::new("traversal-fixture"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("incarnation"),
        });
        state.install_model(registry);
        let host = Arc::new(crate::host::state::HostLock::new(state));

        let base = crate::instance::project_dirs()
            .map(|dirs| dirs.data_dir().join("bots"))
            .unwrap_or_else(|| root.path().join("bots"));
        let escaped_name = format!("cagents-test-traversal-{}", Uuid::new_v4());
        let traversal = base.join("..").join(&escaped_name);
        let resolved_escape = base.parent().unwrap().join(&escaped_name);

        let definition = Definition {
            name: "Traversal bot".into(),
            prompt: "Should fail".into(),
            agent: crate::agent_execution::Spec {
                provider: crate::agent::Provider::Claude,
                account: None,
                target: crate::agent_execution::Target {
                    repository: traversal.clone(),
                    directory: traversal,
                    placement: None,
                },
                surface: crate::agent_execution::Surface::Chat,
                model: None,
                permission_mode: None,
                reasoning_effort: None,
            },
            when: crate::automations::When::External {
                label: Some("hook".into()),
            },
            builtin: None,
            bot: crate::automations::BotOptions {
                pinned: false,
                project_agnostic: true,
                ..Default::default()
            },
            visibility: Some(crate::automations::Visibility::Headless),
            session_mode: crate::automations::SessionMode::Fresh,
            reuse_minutes: None,
            account_chosen: false,
            command: None,
            precheck: None,
        };
        let err =
            prepare_builtin(&host, definition, None).expect_err("path traversal must be rejected");
        assert!(err.contains(".."), "{err}");
        assert!(
            !resolved_escape.exists(),
            "rejected traversal path must never create {}",
            resolved_escape.display()
        );
    }
}
