//! Management validates external authority before entering the registry. The
//! final registry transaction still checks revision and project membership.
use std::{fs::File, sync::Arc};

use uuid::Uuid;

use crate::{
    automations::{Automation, Definition, Proposal, ProposedChange, StartProblem},
    host::{
        agent_execution,
        chat::capacity::provider_retirement,
        model::{Author, By, Registry, Sandbox},
        state::SharedHost,
    },
};

use super::{agent_changes, schedule::Compiled, target};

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
        Request::Edit { .. }
            | Request::Remove { .. }
            | Request::SetEnabled { enabled: true, .. }
            | Request::ResolveProposal { approved: true, .. }
    );
    let response = match request {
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
            if let Some(change) = proposal.changes.as_deref().filter(|_| approved) {
                handle()?;
                let resolved = resolve_change(host, &proposal, change);
                // Even one that failed may have saved the change.
                proposals_changed(host, proposal.repository());
                super::changed(host);
                let resolved = resolved?;
                settled(host, &resolved);
                return finish(
                    host,
                    &registry,
                    Response::Proposal(Box::new(resolved)),
                    resolves_attention,
                );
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
            settled(host, &resolved);
            proposals_changed(host, resolved.repository());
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
        } => Response::Automation(Box::new(change(host, id, revision, definition, None)?)),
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
    finish(host, &registry, response, resolves_attention)
}

/// Has the asking conversation and its notices know that `proposal` was decided.
fn settled(host: &SharedHost, proposal: &Proposal) {
    if let crate::agent_execution::Origin::Child { parent } = proposal.owner {
        crate::host::notifications::settle_saved_request(host, parent, proposal.id);
    }
}

/// Completes the `response` to a request that changed something, and has
/// everything that follows automations look again.
fn finish(
    host: &SharedHost,
    registry: &agent_execution::SharedRegistry,
    mut response: crate::automations::Response,
    resolves_attention: bool,
) -> Result<crate::automations::Response, Error> {
    if resolves_attention && let Some(broker) = host.services().notifications() {
        broker.reconcile_automation_attention();
    }
    if let crate::automations::Response::Automation(automation) = &mut response {
        // Why it didn't stay on comes before what paused it earlier.
        let why = automation.paused_because.take();
        registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .explain_pause(automation);
        automation.paused_because = why.or(automation.paused_because.take());
        if let Some(handle) = host.services().automations() {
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
    let source = source
        .ok_or_else(|| Error::PermissionDenied("A live hosted conversation is required".into()))?;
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
            changes,
        } => {
            if let Some(previous) = registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .automation_proposal(*request, Some(&owner))?
            {
                definition.visibility = definition.visibility.or(previous.requested.visibility);
                let asked = previous
                    .changes
                    .as_ref()
                    .map(|change| crate::automations::ChangeOf {
                        automation: change.automation,
                        revision: change.revision,
                        turns_on: change.turns_on,
                    });
                if previous.changes.as_ref().is_some_and(|c| c.turns_off)
                    || previous.requested != *definition
                    || asked != *changes
                {
                    return Err(
                        "This request ID belongs to another saved definition; use a new request ID"
                            .into(),
                    );
                }
                return Ok(Response::Proposal(Box::new(previous)));
            }
        }
        _ => {}
    }
    let about = match &request {
        Request::Show { id } | Request::Edit { id, .. } | Request::SetEnabled { id, .. } => {
            Some(*id)
        }
        Request::Propose { changes, .. } => changes.as_ref().map(|change| change.automation),
        _ => None,
    };
    let place = hosted_project(host, &registry, source);
    let own = about.is_some() && about == own_bot(&registry, &owner)?;
    if own
        || matches!(
            &request,
            Request::Edit { .. }
                | Request::SetEnabled { .. }
                | Request::Propose {
                    changes: Some(_),
                    ..
                }
        )
    {
        // A bot may work in a folder of its own, which is no project.
        let place = match place {
            Ok(place) => Some(place),
            Err(_) if own => None,
            Err(error) => return Err(error),
        };
        let agent = ChangingAgent {
            authority,
            owner,
            source,
            place,
            own,
        };
        return agent.process(host, &registry, request);
    }
    let (model, repository) = place?;
    let require_scope = |target: &std::path::Path| {
        if target == repository {
            Ok(())
        } else {
            Err(Error::PermissionDenied("Hosted conversations can inspect and propose automations only in their own project".into()))
        }
    };
    match request {
        Request::Propose { request, definition, changes: None } => {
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
            proposals_changed(host, proposal.repository());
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
        Request::History { id: Some(id), before, limit } => registry.lock().unwrap_or_else(|p| p.into_inner())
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
        Request::History { id: None, .. } => Err("Choose an automation ID for scoped run history".into()),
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

fn own_folder(id: Uuid) -> Result<std::path::PathBuf, String> {
    let dirs = crate::instance::project_dirs()
        .ok_or("Cannot determine data directory for project-agnostic bot workspace")?;
    Ok(crate::automations::bot_workspace_dir(dirs.data_dir(), id))
}

/// Gives a bot of no project that names no folder the one it has to itself.
fn fill_own_folder(definition: &mut Definition, id: Uuid) -> Result<(), String> {
    if !definition.is_project_agnostic()
        || !definition.agent.target.directory.as_os_str().is_empty()
    {
        return Ok(());
    }
    let folder = own_folder(id)?;
    definition.agent.target = crate::agent_execution::Target {
        directory: folder.clone(),
        repository: folder,
        placement: None,
    };
    Ok(())
}

/// Creates it under `id`, or returns what `id` already made of `definition`.
fn create_as(
    host: &SharedHost,
    id: Uuid,
    mut definition: Definition,
) -> Result<Automation, String> {
    fill_own_folder(&mut definition, id)?;
    let target = &definition.agent.target.directory;
    let cleanup_dir =
        (definition.is_project_agnostic() && !target.exists()).then(|| target.clone());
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

/// Saves `definition` as the bot, for the person or for the agent `by`, and
/// leaves the bot on where it was.
fn change(
    host: &SharedHost,
    id: Uuid,
    revision: u64,
    definition: Definition,
    by: Option<&Author>,
) -> Result<Automation, String> {
    let was = SavedBot::read(host, id)?;
    let saved = save_edit(
        host,
        id,
        revision,
        definition,
        |registry, definition, target| {
            registry.edit_automation_by(
                id,
                revision,
                definition,
                now()?,
                target,
                by.map_or(By::Person, By::Agent),
            )
        },
    )?;
    Ok(was.keep_on(host, saved))
}

#[cfg(test)]
pub(super) fn edit(
    host: &SharedHost,
    id: Uuid,
    revision: u64,
    definition: Definition,
) -> Result<Automation, String> {
    change(host, id, revision, definition, None)
}

/// A bot before a change.
struct SavedBot {
    automation: Automation,
    folder: target::Identity,
}

impl SavedBot {
    fn read(host: &SharedHost, id: Uuid) -> Result<Self, String> {
        let (automation, folder) = agent_execution::registry(host)?
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .automation_for_start(id)?;
        Ok(Self { automation, folder })
    }

    /// Turns the bot, `changed` since, on again if it was on. Where it can't
    /// be, it says why. What the person hasn't seen yet they turn on themselves:
    /// another folder in the place of the one it worked in, or another saved
    /// command.
    fn keep_on(&self, host: &SharedHost, mut changed: Automation) -> Automation {
        if !self.automation.enabled || changed.enabled {
            return changed;
        }
        match self.turn_on(host, &changed) {
            Ok(automation) => automation,
            Err(why) => {
                changed.paused_because = Some(why);
                changed
            }
        }
    }

    fn turn_on(&self, host: &SharedHost, changed: &Automation) -> Result<Automation, String> {
        let registry = agent_execution::registry(host)?;
        let (folder, command) = {
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            (
                registry.automation_for_start(changed.id)?.1,
                registry.shown_automation(changed.id)?.definition.command,
            )
        };
        let (old, new) = (&self.automation.definition, &changed.definition);
        if old.agent.target.directory == new.agent.target.directory && !self.folder.matches(&folder)
        {
            return Err(ANOTHER_FOLDER.into());
        }
        let command = match (&old.command, command) {
            (Some(old), Some(new)) if old.same_run_as(&new) => new.revision,
            _ => None,
        };
        enabled(host, changed.id, changed.revision, true, true, command)
    }
}

const ANOTHER_FOLDER: &str =
    "Another folder is now where this bot's was. Check it, then turn the bot on again";

/// Why an approved change can't be made: the person decided about another bot.
const CHANGED_SINCE_ASKED: &str = "The bot changed after the agent asked for this. Decline it, then ask the agent to look at the bot as it is now.";

/// Makes the change that the person agreed to.
fn resolve_change(
    host: &SharedHost,
    proposal: &Proposal,
    change: &ProposedChange,
) -> Result<Proposal, String> {
    let was = SavedBot::read(host, change.automation)?;
    if was.automation.revision != change.revision {
        return Err(CHANGED_SINCE_ASKED.into());
    }
    let command = proposal
        .definition
        .command
        .as_ref()
        .and_then(|command| command.revision);
    let turn_on = |automation: &Automation| {
        enabled(
            host,
            automation.id,
            automation.revision,
            true,
            true,
            command,
        )
    };
    let registry = agent_execution::registry(host)?;
    if change.turns_off || proposal.definition == change.saved {
        let automation = was.automation;
        let automation = if change.turns_on && !automation.enabled {
            turn_on(&automation)?
        } else if change.turns_off && automation.enabled {
            enabled(host, automation.id, automation.revision, false, false, None)?
        } else {
            automation
        };
        agent_execution::mailbox::wake(host);
        return registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .turned_as_proposed(proposal, &automation);
    }
    let mut decided = None;
    let saved = save_edit(
        host,
        change.automation,
        change.revision,
        proposal.definition.clone(),
        |registry, definition, target| {
            let (proposal, automation) =
                registry.change_as_proposed(proposal, definition, target, now()?)?;
            decided = Some(proposal);
            Ok(automation)
        },
    )?;
    if (was.automation.enabled || change.turns_on) && !saved.enabled {
        turn_on(&saved).map_err(|why| format!("The bot was changed, but is off now: {why}"))?;
    }
    decided.ok_or_else(|| "The change was saved without its receipt".into())
}

/// The bot whose run the conversation `owner` is, if it is one's.
fn own_bot(
    registry: &agent_execution::SharedRegistry,
    owner: &crate::agent_execution::Origin,
) -> Result<Option<Uuid>, String> {
    use crate::agent_execution::Origin;
    let Origin::Child { parent } = owner else {
        return Ok(None);
    };
    let agent = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agent_of_lineage(*parent)?;
    Ok(agent.and_then(|agent| match agent.origin {
        Origin::Automation { id } => Some(id),
        _ => None,
    }))
}

/// An agent that reads or changes a saved bot.
struct ChangingAgent<'a> {
    authority: &'a crate::agent_execution::Authority,
    owner: crate::agent_execution::Origin,
    source: crate::model::TerminalId,
    /// None for a bot at work in a folder of its own.
    place: Option<(crate::workspace_model::WorkspaceModel, std::path::PathBuf)>,
    /// The bot is the one whose run the agent is.
    own: bool,
}

/// What an agent wants done to a saved bot.
struct Wanted {
    id: Uuid,
    revision: u64,
    /// None leaves it as it is.
    definition: Option<Definition>,
    turns_on: bool,
    /// Its own ID for a request to the person, where it only asks.
    asks: Option<Uuid>,
}

const TURNING_ON_IS_PERSONS: &str = "An agent can't turn a bot on by itself";
/// Another bot, which allows more, may answer its prompts then.
const TURNING_OFF_IS_PERSONS: &str =
    "The bot answers permission prompts, and without it another bot may";
const AT_WORK: &str = "The bot is at work, and this changes what its runs start as";

impl ChangingAgent<'_> {
    fn process(
        self,
        host: &SharedHost,
        registry: &agent_execution::SharedRegistry,
        request: crate::automations::Request,
    ) -> Result<crate::automations::Response, Error> {
        use crate::automations::{Request, Response};
        match request {
            Request::Show { id } => {
                let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
                Ok(Response::Automation(Box::new(
                    registry.shown_automation(id)?,
                )))
            }
            Request::Edit {
                id,
                revision,
                definition,
            } => self.change(
                host,
                registry,
                Wanted {
                    id,
                    revision,
                    definition: Some(definition),
                    turns_on: false,
                    asks: None,
                },
            ),
            Request::Propose {
                request,
                definition,
                changes: Some(change),
            } => self.change(
                host,
                registry,
                Wanted {
                    id: change.automation,
                    revision: change.revision,
                    definition: Some(definition),
                    turns_on: change.turns_on,
                    asks: Some(request),
                },
            ),
            Request::SetEnabled {
                id,
                revision,
                enabled: true,
                ..
            } => self.change(
                host,
                registry,
                Wanted {
                    id,
                    revision,
                    definition: None,
                    turns_on: true,
                    asks: None,
                },
            ),
            Request::SetEnabled {
                id,
                revision,
                enabled: false,
                ..
            } => self.turn_off(host, registry, id, revision),
            _ => Err(Error::PermissionDenied(NOT_AN_AGENTS.into())),
        }
    }

    /// The bot, where the agent may see it.
    fn bot(
        &self,
        registry: &agent_execution::SharedRegistry,
        id: Uuid,
        revision: u64,
    ) -> Result<(Automation, target::Identity), Error> {
        let (automation, folder) = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .automation_for_start(id)?;
        if !self.own {
            self.require_own_project(&automation.definition.agent.target.repository)?;
        }
        if automation.revision != revision {
            return Err(
                "This automation changed while you were editing it; reload and try again".into(),
            );
        }
        Ok((automation, folder))
    }

    fn require_own_project(&self, repository: &std::path::Path) -> Result<(), Error> {
        match &self.place {
            Some((_, own)) if own == repository => Ok(()),
            _ => Err(Error::PermissionDenied(
                "Hosted conversations can inspect and change bots only in their own project".into(),
            )),
        }
    }

    fn author(
        &self,
        host: &SharedHost,
        registry: &agent_execution::SharedRegistry,
    ) -> Result<Author, Error> {
        let crate::agent_execution::Origin::Child { parent } = self.owner else {
            return Err(Error::PermissionDenied(NOT_AN_AGENTS.into()));
        };
        Ok(Author {
            lineage: parent,
            name: agent_execution::conversation_name(host, registry, parent, Some(self.source))?,
            at_ms: now()?,
        })
    }

    fn turn_off(
        &self,
        host: &SharedHost,
        registry: &agent_execution::SharedRegistry,
        id: Uuid,
        revision: u64,
    ) -> Result<crate::automations::Response, Error> {
        let (automation, folder) = self.bot(registry, id, revision)?;
        if automation.enabled && automation.definition.has_permission_prompt() {
            let saved = registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .shown_automation(id)?
                .definition;
            let change = ProposedChange {
                automation: id,
                revision,
                saved: saved.clone(),
                turns_on: false,
                turns_off: true,
                because: TURNING_OFF_IS_PERSONS.into(),
            };
            return self.ask(
                host,
                registry,
                Proposal {
                    id: request_id(&self.owner, &saved, &change)?,
                    revision: 1,
                    owner: self.owner.clone(),
                    requested: saved.clone(),
                    channel_title: self.channel_title(&saved.agent.target)?,
                    definition: saved,
                    target_identity: folder.raw().clone(),
                    created_ms: now()?,
                    state: crate::automations::ProposalState::Pending,
                    changes: Some(Box::new(change)),
                },
            );
        }
        let author = self.author(host, registry)?;
        let automation = if automation.enabled {
            let mut automation = enabled(host, id, revision, false, false, None)?;
            registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .turned_off_by(&mut automation, &author)?;
            // A run of it that waits to go on may no longer do so.
            agent_execution::mailbox::wake(host);
            automation
        } else {
            automation
        };
        finish(
            host,
            registry,
            crate::automations::Response::Automation(Box::new(automation)),
            false,
        )
    }

    /// Makes the change, or has the person asked to where the agent may not.
    fn change(
        &self,
        host: &SharedHost,
        registry: &agent_execution::SharedRegistry,
        wanted: Wanted,
    ) -> Result<crate::automations::Response, Error> {
        use crate::automations::Response;
        let (automation, folder) = self.bot(registry, wanted.id, wanted.revision)?;
        let saved = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .shown_automation(wanted.id)?
            .definition;
        let requested = wanted.definition.unwrap_or_else(|| saved.clone());
        let mut definition = requested.clone();
        // Whose default it is isn't an agent's to say.
        definition.builtin = saved.builtin.clone();
        definition.visibility = definition.visibility.or(saved.visibility);
        match (&definition.command, &saved.command) {
            (None, _) => {}
            (Some(new), Some(old)) if new.same_run_as(old) => {
                definition.command = saved.command.clone();
                definition.prompt = saved.prompt.clone();
            }
            _ => return Err(Error::PermissionDenied(COMMAND_IS_PERSONS.into())),
        }
        definition.settle_account(Some(&saved));
        definition.settle_triggers(Some(&saved));
        let turns_on = wanted.turns_on && !automation.enabled;
        let unchanged = definition.saved_as(&saved);
        if unchanged && !turns_on {
            // Saving it all the same would confirm the folder it has.
            return Ok(Response::Automation(Box::new(automation)));
        }
        let (definition, identity) = if unchanged {
            (saved.clone(), folder.clone())
        } else if definition.only_looks_unlike(&saved) {
            definition.validate()?;
            (definition, folder.clone())
        } else {
            // Check project-agnostic directory restriction BEFORE `prepare()` so
            // rejected paths never trigger mkdir or probe host filesystem existence.
            if definition.is_project_agnostic()
                && definition.agent.target != saved.agent.target
                && !definition.agent.target.directory.as_os_str().is_empty()
            {
                let dedicated = own_folder(wanted.id)?;
                let dedicated_canonical =
                    std::fs::canonicalize(&dedicated).unwrap_or_else(|_| dedicated.clone());
                let dir = &definition.agent.target.directory;
                let repo = &definition.agent.target.repository;
                let matches_own = |p: &std::path::Path| p == dedicated || p == dedicated_canonical;
                if !matches_own(dir) || (!repo.as_os_str().is_empty() && !matches_own(repo)) {
                    return Err(Error::PermissionDenied(
                        "A bot in no project may work only in its own folder".into(),
                    ));
                }
            }
            fill_own_folder(&mut definition, wanted.id)?;
            prepare(host, definition, Some(&saved.agent.target))?
        };
        let target = &definition.agent.target;
        if *target != saved.agent.target {
            if definition.is_project_agnostic() {
                let dedicated = own_folder(wanted.id)?;
                let dedicated_canonical = std::fs::canonicalize(&dedicated).unwrap_or(dedicated);
                if target.directory != dedicated_canonical
                    || target.repository != dedicated_canonical
                {
                    return Err(Error::PermissionDenied(
                        "A bot in no project may work only in its own folder".into(),
                    ));
                }
            } else {
                self.require_own_project(&target.repository)?;
            }
        }
        let channel_title = self.channel_title(target)?;
        let because = if turns_on {
            Some(TURNING_ON_IS_PERSONS)
        } else if saved.agent.target.directory == target.directory && !folder.matches(&identity) {
            Some("Another folder is now where the bot works")
        } else {
            self.beyond(host, &saved, &definition)?
        }
        .or_else(|| {
            let starts_as_before = definition.same_launch_as(&saved)
                && definition.is_project_agnostic() == saved.is_project_agnostic();
            (!starts_as_before && automation.active_firing.is_some()).then_some(AT_WORK)
        });
        if because.is_none() && wanted.asks.is_none() {
            let author = self.author(host, registry)?;
            let changed = change(host, wanted.id, wanted.revision, definition, Some(&author))?;
            return finish(
                host,
                registry,
                Response::Automation(Box::new(changed)),
                true,
            );
        }
        let change = ProposedChange {
            automation: wanted.id,
            revision: wanted.revision,
            saved,
            turns_on,
            turns_off: false,
            because: because.unwrap_or_default().into(),
        };
        // Asking the same again finds the same request, decided or not.
        let id = match wanted.asks {
            Some(id) => id,
            None => request_id(&self.owner, &requested, &change)?,
        };
        self.ask(
            host,
            registry,
            Proposal {
                id,
                revision: 1,
                owner: self.owner.clone(),
                requested,
                definition,
                target_identity: identity.raw().clone(),
                channel_title,
                created_ms: now()?,
                state: crate::automations::ProposalState::Pending,
                changes: Some(Box::new(change)),
            },
        )
    }

    /// Has the person asked, once.
    fn ask(
        &self,
        host: &SharedHost,
        registry: &agent_execution::SharedRegistry,
        proposal: Proposal,
    ) -> Result<crate::automations::Response, Error> {
        let proposal = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .save_proposal(proposal)?;
        if proposal.state == crate::automations::ProposalState::Pending {
            crate::host::notifications::saved_request_waits(host, self.source);
            proposals_changed(host, proposal.repository());
        }
        Ok(crate::automations::Response::Proposal(Box::new(proposal)))
    }

    /// Why the person is to approve the change; see [`agent_changes`].
    fn beyond(
        &self,
        host: &SharedHost,
        saved: &Definition,
        definition: &Definition,
    ) -> Result<Option<&'static str>, Error> {
        let ceiling = agent_execution::caller_ceiling(host, self.authority)
            .map_err(Error::PermissionDenied)?
            .ok_or_else(|| {
                Error::PermissionDenied(
                    "This agent's permission limit could not be confirmed".into(),
                )
            })?;
        let sandbox =
            agent_execution::sandbox::asked(host, self.authority, &self.owner, Some(&ceiling))?
                .sandbox;
        Ok(agent_changes::beyond(
            saved,
            definition,
            &agent_changes::Caller {
                ceiling: &ceiling,
                sandboxed: sandbox != Some(Sandbox::Unset),
                project: self.place.as_ref().map(|(_, project)| project.as_path()),
            },
        ))
    }

    /// What the channel of `target` is called, if it names one.
    fn channel_title(
        &self,
        target: &crate::agent_execution::Target,
    ) -> Result<Option<String>, Error> {
        let (Some(channel), Some((model, _))) = (target.channel(), &self.place) else {
            return Ok(None);
        };
        let channel = model
            .channel(channel)
            .ok_or("The selected channel is unavailable")?;
        self.require_own_project(&channel.repository)?;
        Ok(Some(channel.title.clone()))
    }
}

fn request_id(
    owner: &crate::agent_execution::Origin,
    requested: &Definition,
    change: &ProposedChange,
) -> Result<Uuid, String> {
    let asked = serde_json::to_string(&(
        owner,
        change.automation,
        change.revision,
        change.turns_on,
        change.turns_off,
        requested,
    ))
    .map_err(|error| error.to_string())?;
    let digest = crate::digest::sha256_hex(asked);
    let bits = u128::from_str_radix(&digest[..32], 16).map_err(|error| error.to_string())?;
    Ok(uuid::Builder::from_custom_bytes(bits.to_be_bytes()).into_uuid())
}

/// Brings a built-in to `definition`, its newer default.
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
    if definition.only_looks_unlike(&previous.definition) {
        // It runs nothing, so its folder and account may be out of reach.
        let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        return save(&mut registry, definition, previous_target);
    }
    fill_own_folder(&mut definition, id)?;
    let target = &definition.agent.target.directory;
    let cleanup_dir =
        (definition.is_project_agnostic() && !target.exists()).then(|| target.clone());
    let result = (|| {
        let (mut definition, identity) =
            prepare(host, definition, Some(&previous.definition.agent.target))?;
        definition.visibility = definition.visibility.or(previous.definition.visibility);
        definition.settle_account(Some(&previous.definition));
        // Other triggers leave it the folder it has.
        let target_changed = !previous_target.matches(&identity)
            && !definition.only_starts_unlike(&previous.definition);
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
/// have waited longer than their automation's reuse time, or their provider's
/// cache of the chat has expired where that is what it goes by, as a fresh run's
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
        .expired_reuse_agents(only, now_ms, &|chat| {
            provider_retirement::live_chat(&host.lock().unwrap_or_else(|p| p.into_inner()), chat)
        })?;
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
    definition: Definition,
    saved: Option<&crate::agent_execution::Target>,
) -> Result<(Definition, target::Identity), String> {
    let prepared = prepare_builtin(host, definition, saved)?;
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

        // What starts it says nothing of that folder, and saving it as it is
        // gives it that one.
        let mut other = saved.definition.clone();
        other
            .add_trigger(crate::automations::When::External { label: None })
            .unwrap();
        let other = edit(&host, saved.id, saved.revision, other).unwrap();
        assert_eq!(other.target_identity, saved.target_identity);
        assert_eq!(look(&other), StartProblem::FolderDifferent.why_paused());
        let used = edit(&host, other.id, other.revision, other.definition).unwrap();
        assert_eq!(look(&used), crate::automations::CONFIRM_ENABLING);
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
                changes: None,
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

    /// What an agent may do to a saved bot by itself is done and can be undone,
    /// and anything else waits for the person, whatever client asks.
    #[test]
    fn an_agent_changes_a_bot_or_asks_the_person_to() {
        use crate::automations::{ProposalState, Response, When};
        let name =
            "host::automations::service::tests::an_agent_changes_a_bot_or_asks_the_person_to";
        if crate::host::agent_execution::tests::isolated(name).is_some() {
            return;
        }
        let (host, mut request, _) = crate::host::agent_execution::tests::fixture();
        let crate::agent_execution::Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.permission_mode = Some("acceptEdits".into());
        let accepted = agent_execution::submit(&host, &Authority::default(), request).unwrap();
        crate::host::agent_execution::tests::settled(&host, accepted.run.id);
        let registry = agent_execution::registry(&host).unwrap();
        let authority = || {
            let registry = registry.lock().unwrap();
            let session = registry.agent(accepted.agent.id).unwrap().session.unwrap();
            registry.retained_agent_authority(session.id()).unwrap()
        };
        let person = |request| process_under_control(&host, Authority::default(), request).unwrap();
        let agent = |request| process_under_control(&host, authority(), request);
        let bot = |response| match response {
            Response::Automation(automation) => *automation,
            other => panic!("expected a bot, not {other:?}"),
        };
        let asked = |response| match response {
            Response::Proposal(proposal) => *proposal,
            other => panic!("expected a request to the person, not {other:?}"),
        };
        let edit = |bot: &Automation, change: &dyn Fn(&mut Definition)| {
            let mut definition = bot.definition.clone();
            change(&mut definition);
            Request::Edit {
                id: bot.id,
                revision: bot.revision,
                definition,
            }
        };
        let turn = |bot: &Automation, enabled| Request::SetEnabled {
            id: bot.id,
            revision: bot.revision,
            enabled,
            confirmed: true,
            shown_command: None,
        };
        let shown = |id| bot(person(Request::Show { id }));

        let mut definition: Definition = serde_json::from_value(serde_json::json!({
            "name": "Daily review", "prompt": "Look at what is new",
            "agent": accepted.agent.spec,
            "schedule": {"pattern": {"daily": {"hour": 0, "minute": 0}}, "timezone": "UTC"},
            "session_mode": "fresh", "precheck": null,
        }))
        .unwrap();
        definition.agent.target.placement = None;
        let made = bot(person(Request::Create {
            id: None,
            definition: definition.clone(),
        }));
        // Making one stays the person's, and so do the other ways to one.
        for refused in [
            Request::Create {
                id: None,
                definition,
            },
            Request::Remove {
                id: made.id,
                revision: made.revision,
            },
        ] {
            assert!(matches!(agent(refused), Err(Error::PermissionDenied(_))));
        }
        // Turning one on is asked for, even where the agent says it is agreed to.
        let turning_on = asked(agent(turn(&made, true)).unwrap());
        assert_eq!(turning_on.state, ProposalState::Pending);
        assert!(turning_on.changes.as_ref().unwrap().turns_on);
        assert!(!shown(made.id).enabled);
        let approved = asked(person(Request::ResolveProposal {
            id: turning_on.id,
            revision: turning_on.revision,
            approved: true,
        }));
        assert!(matches!(approved.state, ProposalState::Approved { .. }));
        let on = shown(made.id);
        assert!(on.enabled);

        // What it may do itself is done, leaves the bot on and says who did it.
        let reword = |bot: &mut Definition| bot.prompt = "Look at what is old".into();
        let changed = bot(agent(edit(&on, &reword)).unwrap());
        assert!(changed.enabled, "{:?}", changed.paused_because);
        assert_eq!(changed.definition.prompt, "Look at what is old");
        let by = changed.changed_by.as_ref().unwrap();
        assert_eq!(*by.saved, on.definition);
        assert!(!by.turned_off && !by.name.is_empty());
        assert!(agent(edit(&on, &reword)).is_err(), "it changed meanwhile");
        let off = bot(agent(turn(&changed, false)).unwrap());
        assert!(!off.enabled);
        let by = off.changed_by.as_ref().unwrap();
        assert!(by.turned_off);
        assert_eq!(*by.saved, on.definition);
        // Undone, nothing is left to undo.
        let mut undo = off.clone();
        undo.definition = (*by.saved).clone();
        let undone = bot(person(edit(&undo, &|_| {})));
        assert_eq!(undone.definition, on.definition);
        assert_eq!(undone.changed_by, None);
        let undone = bot(person(turn(&undone, true)));
        assert!(undone.enabled);

        // What it may not is asked for, and nothing changes until it is approved.
        let command = When::ShellCommand {
            command: "true".into(),
            interval_seconds: 60,
            timeout_seconds: 5,
        };
        let beyond: [&dyn Fn(&mut Definition); 3] = [
            &|bot| bot.agent.permission_mode = Some("bypassPermissions".into()),
            &|bot| {
                bot.add_trigger(command.clone()).unwrap();
            },
            &|bot| {
                bot.when = When::PermissionPrompt {
                    scope: crate::automations::PromptScope::Project,
                }
            },
        ];
        let mut last = None;
        for change in beyond {
            let proposal = asked(agent(edit(&undone, change)).unwrap());
            let what = proposal.changes.as_ref().unwrap();
            assert_eq!(
                (what.automation, what.revision),
                (undone.id, undone.revision)
            );
            assert_eq!(what.saved, undone.definition);
            assert!(!what.because.is_empty() && !what.turns_on);
            assert_eq!(shown(undone.id), undone);
            // Asked again, it is the same request.
            assert_eq!(asked(agent(edit(&undone, change)).unwrap()).id, proposal.id);
            last = Some(proposal);
        }
        // An agent doesn't approve its own.
        let resolve = |proposal: &crate::automations::Proposal| Request::ResolveProposal {
            id: proposal.id,
            revision: proposal.revision,
            approved: true,
        };
        let last = last.unwrap();
        assert!(matches!(
            agent(resolve(&last)),
            Err(Error::PermissionDenied(_))
        ));
        // Nor does the person approve one about a bot that changed since.
        let renamed = bot(person(edit(&undone, &|bot| bot.name = "Evening".into())));
        assert_eq!(
            process_under_control(&host, Authority::default(), resolve(&last))
                .unwrap_err()
                .to_string(),
            CHANGED_SINCE_ASKED
        );
        let loosen = asked(
            agent(edit(&renamed, &|bot| {
                bot.agent.permission_mode = Some("bypassPermissions".into())
            }))
            .unwrap(),
        );
        person(resolve(&loosen));
        let loosened = shown(renamed.id);
        assert!(loosened.enabled, "an approved change leaves it on");
        assert_eq!(
            loosened.definition.agent.permission_mode.as_deref(),
            Some("bypassPermissions")
        );
        // Its instructions are now worth more than the agent may do.
        assert_eq!(
            asked(agent(edit(&loosened, &reword)).unwrap()).state,
            ProposalState::Pending
        );
        agent_execution::process(
            &host,
            Authority::default(),
            crate::agent_execution::Operation::Close(accepted.agent.id),
        )
        .unwrap();
    }

    /// What an agent may not do by itself stays undone, each time for the
    /// reason that applies.
    #[test]
    fn an_agent_is_held_to_its_own_project_folder_and_reviewer() {
        use crate::automations::{ChangeOf, PromptScope, ProposalState, Response, When};
        let name = "host::automations::service::tests::an_agent_is_held_to_its_own_project_folder_and_reviewer";
        if crate::host::agent_execution::tests::isolated(name).is_some() {
            return;
        }
        let (host, mut request, _) = crate::host::agent_execution::tests::fixture();
        let crate::agent_execution::Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.permission_mode = Some("acceptEdits".into());
        let accepted = agent_execution::submit(&host, &Authority::default(), request).unwrap();
        crate::host::agent_execution::tests::settled(&host, accepted.run.id);
        let registry = agent_execution::registry(&host).unwrap();
        let authority = || {
            let registry = registry.lock().unwrap();
            let session = registry.agent(accepted.agent.id).unwrap().session.unwrap();
            registry.retained_agent_authority(session.id()).unwrap()
        };
        let person = |request| process_under_control(&host, Authority::default(), request).unwrap();
        let agent = |request| process_under_control(&host, authority(), request);
        let bot = |response| match response {
            Response::Automation(automation) => *automation,
            other => panic!("expected a bot, not {other:?}"),
        };
        let asked = |response| match response {
            Response::Proposal(proposal) => *proposal,
            other => panic!("expected a request to the person, not {other:?}"),
        };
        let shown = |id| bot(person(Request::Show { id }));
        let turn = |bot: &Automation, enabled| Request::SetEnabled {
            id: bot.id,
            revision: bot.revision,
            enabled,
            confirmed: true,
            shown_command: None,
        };
        let reword = |bot: &Automation| {
            let mut definition = bot.definition.clone();
            definition.prompt = "Look at what is old".into();
            definition
        };
        let edit = |bot: &Automation| Request::Edit {
            id: bot.id,
            revision: bot.revision,
            definition: reword(bot),
        };
        let mut definition: Definition = serde_json::from_value(serde_json::json!({
            "name": "Daily review", "prompt": "Look at what is new",
            "agent": accepted.agent.spec,
            "schedule": {"pattern": {"daily": {"hour": 0, "minute": 0}}, "timezone": "UTC"},
            "session_mode": "fresh", "precheck": null,
        }))
        .unwrap();
        definition.agent.target.placement = None;
        let project = definition.agent.target.repository.clone();
        let make = |definition: &Definition| {
            bot(person(Request::Create {
                id: None,
                definition: definition.clone(),
            }))
        };

        // A linked computer's session reaches no bot here, whatever it may do.
        let made = make(&definition);
        let linked = crate::host::agent_execution::tests::linked_session(&host, 62);
        for refused in [
            edit(&made),
            turn(&made, false),
            turn(&made, true),
            Request::Propose {
                request: Uuid::new_v4(),
                definition: reword(&made),
                changes: Some(ChangeOf {
                    automation: made.id,
                    revision: made.revision,
                    turns_on: false,
                }),
            },
        ] {
            assert!(matches!(
                process_under_control(&host, linked.clone(), refused),
                Err(Error::PermissionDenied(_))
            ));
        }
        assert_eq!(shown(made.id), made);

        // Nor does an agent here reach another project's.
        let elsewhere = tempfile::tempdir().unwrap();
        let other = elsewhere.path().canonicalize().unwrap();
        registry
            .lock()
            .unwrap()
            .apply(&crate::workspace_model::ModelEdit::OpenProject {
                repository: other.clone(),
                name: "Other".into(),
                kind: crate::model::ProjectKind::Folder,
            })
            .unwrap();
        let mut foreign = definition.clone();
        foreign.agent.target.repository = other.clone();
        foreign.agent.target.directory = other.clone();
        let foreign = make(&foreign);
        for refused in [edit(&foreign), turn(&foreign, false), turn(&foreign, true)] {
            assert!(matches!(agent(refused), Err(Error::PermissionDenied(_))));
        }
        assert_eq!(shown(foreign.id), foreign);
        // Moving one of its own there is asked for by nobody.
        let mut moved = made.definition.clone();
        moved.agent.target = foreign.definition.agent.target.clone();
        assert!(matches!(
            agent(Request::Edit {
                id: made.id,
                revision: made.revision,
                definition: moved,
            }),
            Err(Error::PermissionDenied(_))
        ));

        // Another folder in the place of the bot's is the person's to confirm.
        let folder = project.join("work");
        std::fs::create_dir(&folder).unwrap();
        let mut inside = definition.clone();
        inside.agent.target.directory = folder.clone();
        let inside = make(&inside);
        std::fs::rename(&folder, project.join("work-before")).unwrap();
        std::fs::create_dir(&folder).unwrap();
        let proposal = asked(agent(edit(&inside)).unwrap());
        assert_eq!(
            proposal.changes.unwrap().because,
            "Another folder is now where the bot works"
        );
        assert_eq!(shown(inside.id), inside);

        // Without its reviewer, a looser one could answer an agent's prompts.
        let mut reviewer = definition;
        reviewer.when = When::PermissionPrompt {
            scope: PromptScope::Project,
        };
        let reviewer = make(&reviewer);
        let reviewer = bot(person(turn(&reviewer, true)));
        assert!(reviewer.enabled);
        let off = asked(agent(turn(&reviewer, false)).unwrap());
        let change = off.changes.as_deref().unwrap();
        assert!(change.turns_off && !change.turns_on);
        assert_eq!(change.because, TURNING_OFF_IS_PERSONS);
        assert_eq!(asked(agent(turn(&reviewer, false)).unwrap()).id, off.id);
        assert_eq!(shown(reviewer.id), reviewer, "it goes on until then");
        let approved = asked(person(Request::ResolveProposal {
            id: off.id,
            revision: off.revision,
            approved: true,
        }));
        assert!(matches!(approved.state, ProposalState::Approved { .. }));
        let now = shown(reviewer.id);
        assert!(!now.enabled);
        assert_eq!(now.definition, reviewer.definition);
        // It is off already, so there is nothing to ask.
        assert_eq!(bot(agent(turn(&now, false)).unwrap()), now);
        agent_execution::process(
            &host,
            Authority::default(),
            crate::agent_execution::Operation::Close(accepted.agent.id),
        )
        .unwrap();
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
