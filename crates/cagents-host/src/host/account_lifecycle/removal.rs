use super::{Home, SharedHost, pending_operation, refusal};
use crate::{
    account::Account,
    agent::Provider,
    agent_execution::{Agent, HostedSession, Origin, Submit, agent_label},
    host::model::{ActorCensus, Registry},
    model::{CardKind, LaunchRecipe},
    terminal_ipc::ProtocolError,
    workspace_model::{ModelEdit, views::Change},
};
use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

/// The reservation is already installed, so related starts and new shared
/// pane bindings cannot overtake this read.
pub(super) fn ensure_unoccupied(
    host: &SharedHost,
    account: &Account,
    source: &Home,
    target: &[Home],
) -> Result<(), ProtocolError> {
    let (proof, starting, resident_chats, resident_terminals) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        (
            state.proof().clone(),
            state.chat_spawning.values().cloned().collect::<Vec<_>>(),
            state.chats.keys().copied().collect::<BTreeSet<_>>(),
            state.terminals.keys().copied().collect::<BTreeSet<_>>(),
        )
    };
    for session in starting {
        let kind = CardKind::Chat(session);
        for home in std::iter::once(source).chain(target) {
            if uses_home(&kind, home)? {
                return Err(pending_operation(
                    "A conversation is still starting on this account. Close it before removing the account.",
                ));
            }
        }
    }

    let registry = super::super::agent_execution::registry(host).map_err(refusal)?;
    let (started, panes) = {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let (started, mut waiting): (Vec<_>, Vec<_>) = agents_at_work(&registry)
            .map_err(refusal)?
            .into_iter()
            .partition(|agent| agent.session.is_some());
        // Until it has a conversation, as while it waits for a free slot, only
        // its record says which account an agent will use.
        let id = account.id();
        waiting.retain(|agent| agent.spec.account.as_ref() == Some(&id));
        require_no_work(&registry, &waiting)?;
        let mut after = None;
        loop {
            let owners = registry
                .native_actor_ownerships_in(after, 128, ActorCensus::Boot(&proof.boot_id))
                .map_err(refusal)?;
            if owners.is_empty() {
                break;
            }
            for owner in &owners {
                if owner.owner().boot != proof.boot_id
                    || owner.source().launch.provider != account.provider
                    || registry
                        .native_actor_retirement(owner.actor())
                        .map_err(refusal)?
                        .is_some()
                {
                    continue;
                }
                let scope = owner.scope().map_err(|error| {
                    refusal(format!(
                        "Cannot verify a retained conversation's account home: {error}"
                    ))
                })?;
                let conflict = std::iter::once(source).chain(target).any(|home| {
                    home.identity == Some((scope.device, scope.inode))
                        || scope.canonical_home.starts_with(&home.canonical)
                        || home.canonical.starts_with(&scope.canonical_home)
                });
                if conflict {
                    return Err(pending_operation(
                        "A retained conversation still uses this account. Reconnect and close it before removing the account.",
                    ));
                }
            }
            after = owners.last().map(|owner| owner.actor());
        }
        (started, registry.open_account_panes().map_err(refusal)?)
    };
    for pane in panes {
        require_closed(&pane, source)?;
    }
    // A conversation shown in no pane, whose next prompt would open it again.
    let mut working = Vec::new();
    for agent in started {
        let kind = match &agent.session {
            Some(HostedSession::Chat(session)) => CardKind::Chat(session.clone()),
            Some(HostedSession::Terminal(session)) => CardKind::Terminal(session.clone()),
            None => continue,
        };
        if uses_home(&kind, source)? {
            working.push(agent);
        }
    }
    require_no_work(
        &registry.lock().unwrap_or_else(|p| p.into_inner()),
        &working,
    )?;
    ensure_no_detached_holders(
        host,
        &proof,
        source,
        target,
        &resident_chats,
        &resident_terminals,
    )?;

    let mut budget = crate::persistence::MigrationInspectionBudget::new(
        Instant::now() + Duration::from_secs(30),
    );
    for path in crate::instance::running_local_window_database_paths()
        .map_err(|error| refusal(error.to_string()))?
    {
        match std::fs::symlink_metadata(&path) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(refusal(error.to_string())),
        }
        let panes =
            crate::persistence::read_labeled_migration_sessions_with_budget(&path, &mut budget)
                .map_err(|error| refusal(error.to_string()))?;
        for pane in panes.into_iter().filter(|pane| !pane.inert) {
            require_closed(&pane.kind, source)?;
        }
    }
    Ok(())
}

/// The open agents with a run that has not ended. One whose launch or run was
/// interrupted owes nothing, and can be impossible to close.
fn agents_at_work(registry: &Registry) -> Result<Vec<Agent>, String> {
    let mut working = Vec::new();
    for agent in registry.active_agents()? {
        if !registry.unfinished_agent_runs(agent.id)?.is_empty() {
            working.push(agent);
        }
    }
    Ok(working)
}

/// Refuses the removal for `agents`, which have work to do on the account and
/// either all have a conversation or all have none. Says how to end the first.
fn require_no_work(registry: &Registry, agents: &[Agent]) -> Result<(), ProtocolError> {
    match agents.first() {
        Some(first) => Err(pending_operation(
            work_refusal(registry, first, agents.len()).map_err(refusal)?,
        )),
        None => Ok(()),
    }
}

fn work_refusal(registry: &Registry, agent: &Agent, count: usize) -> Result<String, String> {
    let id = agent.id;
    let started = agent.session.is_some();
    let channel = match agent.channel() {
        Some(channel) => registry.channel(channel)?,
        None => None,
    };
    let mut shown = format!("“{}”", agent_name(registry, agent)?);
    if let Some(channel) = &channel {
        let title = match channel.title.as_str() {
            "" => "New channel",
            title => title,
        };
        shown = format!("{shown} in the channel “{title}”");
    }
    let work = match (started, count) {
        (false, 1) => format!("The agent {shown} is waiting to start on this account."),
        (false, _) => format!(
            "{count} agents are waiting to start on this account, the first of them {shown}."
        ),
        (true, 1) => format!("The agent {shown} still has work to do on this account."),
        (true, _) => format!(
            "{count} agents still have work to do on this account, the first of them {shown}."
        ),
    };
    // Only its owner closes an agent. Nothing in the app does so for one that
    // has no pane, except deleting its channel before it starts.
    let how = match agent.origin {
        Origin::User => {
            format!("Close it with `cagents agent close {id}` in a terminal outside cagents")
        }
        Origin::Child { .. } => format!(
            "Close it with `cagents agent close {id}` from the chat or terminal that started it"
        ),
        Origin::Automation { .. } => "Cancel its automation's run".to_owned(),
        Origin::Browser => "Wait for it to finish".to_owned(),
    };
    let otherwise = match (&agent.origin, &channel) {
        (Origin::Automation { .. }, _) => "",
        (Origin::Browser, _) if started => "",
        _ if started => " You can also wait for it to finish.",
        (_, Some(_)) => {
            " Deleting the channel also ends it, within about 15 seconds, and closes the channel's chats and terminals."
        }
        _ if agent.channel().is_some() => {
            " Its channel was deleted, so it ends within about 15 seconds."
        }
        _ => "",
    };
    Ok(format!("{work} {how}, then try again.{otherwise}"))
}

/// What the app calls `agent`: its conversation's name, or before it has one
/// its own name and first task.
fn agent_name(registry: &Registry, agent: &Agent) -> Result<String, String> {
    if let Some(session) = &agent.session
        && let Some(name) = registry.saved_names(session.id())?.name(None)
    {
        return Ok(name);
    }
    let task = match registry.unfinished_agent_runs(agent.id)?.first() {
        Some(run) => Some(registry.agent_request(run.id)?),
        None => None,
    };
    Ok(agent_label(
        agent.name.as_deref().unwrap_or_default(),
        task.as_ref().map(Submit::subject),
    ))
}

fn ensure_no_detached_holders(
    host: &SharedHost,
    proof: &crate::model::HostSessionProof,
    source: &Home,
    target: &[Home],
    resident_chats: &BTreeSet<crate::model::TerminalId>,
    resident_terminals: &BTreeSet<crate::model::TerminalId>,
) -> Result<(), ProtocolError> {
    use crate::daemon::holder_registry::{self, Kind};
    let inspect_failed = |error| {
        pending_operation(format!(
            "Cannot verify a detached session's account. Reconnect or close it before removing the account: {error}"
        ))
    };
    for record in holder_registry::observe_account_owners(Kind::Native, &proof.boot_id)
        .map_err(|error| inspect_failed(error.to_string()))?
    {
        if resident_chats.contains(&record.terminal) {
            continue;
        }
        let session = if crate::chat::runtime::Handle::is_remote_record(&record) {
            crate::chat::runtime::Handle::inspect_remote(&record, proof.clone())
                .map(|inspection| inspection.source)
        } else {
            crate::chat::native_holder::inspect_sources(&record, proof, &[])
                .map(|(recovery, _)| recovery.source)
        }
        .map_err(inspect_failed)?;
        let kind = CardKind::Chat(session);
        for home in std::iter::once(source).chain(target) {
            if uses_home(&kind, home)? {
                return Err(pending_operation(
                    "A detached conversation still uses this account. Reconnect and close it before removing the account.",
                ));
            }
        }
    }
    let directory = holder_registry::directory(Kind::Terminal).map_err(refusal)?;
    for record in holder_registry::observe_account_owners(Kind::Terminal, &proof.boot_id)
        .map_err(|error| inspect_failed(error.to_string()))?
    {
        if resident_terminals.contains(&record.terminal) {
            continue;
        }
        let socket = holder_registry::socket(&directory, record.terminal);
        let (recovery, _) = crate::terminal::inspect_current_holder(&socket, &record, proof)
            .map_err(inspect_failed)?;
        let recipe = recovery
            .execution_recipe
            .as_ref()
            .unwrap_or(&recovery.source.launch);
        let environment = recovery.execution_environment.as_ref();
        super::ensure_antigravity_launch(host, recipe)?;
        super::ensure_credential_roots(
            host,
            &recipe.working_directory,
            environment.map_or(&recipe.environment, |value| &value.0),
            &crate::account::launch_credential_overrides(recipe),
            environment.is_none(),
        )?;
    }
    Ok(())
}

fn require_closed(kind: &CardKind, home: &Home) -> Result<(), ProtocolError> {
    if uses_home(kind, home)? {
        return Err(pending_operation(
            "An open pane still uses this account. Close it before removing the account.",
        ));
    }
    Ok(())
}

fn uses_home(kind: &CardKind, home: &Home) -> Result<bool, ProtocolError> {
    fn recipe_uses_home(
        recipe: &LaunchRecipe,
        providers: &[Provider],
        home: &Home,
    ) -> Result<bool, ProtocolError> {
        if let Some(path) = crate::agent::antigravity::launch_home(recipe).map_err(refusal)?
            && home.overlaps(&Home::capture(path.to_path_buf()).map_err(refusal)?)
        {
            return Ok(true);
        }
        for provider in providers {
            let Some(variable) = crate::account::home_variable(*provider) else {
                continue;
            };
            // Saved recipes can predate a captured HOME. An explicit home is
            // still useful evidence. Resident processes are checked separately.
            let selected = recipe
                .environment
                .get(variable)
                .filter(|value| {
                    !recipe.unset_environment.contains(variable)
                        && (*provider == Provider::Codex || !value.is_empty())
                })
                .map(|value| recipe.working_directory.join(value))
                .or_else(|| {
                    let fallback = match provider {
                        Provider::Claude => ".claude",
                        Provider::Codex => ".codex",
                        _ => return None,
                    };
                    recipe
                        .environment
                        .get("HOME")
                        .filter(|value| {
                            !value.is_empty() && !recipe.unset_environment.contains("HOME")
                        })
                        .map(|home| recipe.working_directory.join(home).join(fallback))
                });
            if let Some(path) = selected
                && home.overlaps(&Home::capture(path).map_err(refusal)?)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
    let providers = &[Provider::Claude, Provider::Codex];
    match kind {
        CardKind::Chat(session) => {
            if recipe_uses_home(&session.launch.recipe, &[session.launch.provider], home)? {
                return Ok(true);
            }
            if let Some(terminal) = &session.terminal {
                return recipe_uses_home(&terminal.launch, providers, home);
            }
            Ok(false)
        }
        CardKind::Terminal(session) => recipe_uses_home(&session.launch, providers, home),
        _ => Ok(false),
    }
}

/// The homes of the accounts being removed.
fn homes_being_removed(host: &SharedHost) -> Result<Vec<Home>, ProtocolError> {
    let mut homes = host
        .account_lifecycle()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .values()
        .filter(|scope| scope.removing)
        .filter_map(|scope| scope.homes.first().cloned())
        .collect::<Vec<_>>();
    for home in &mut homes {
        home.refresh_ancestors().map_err(refusal)?;
    }
    Ok(homes)
}

/// Refuses a new agent on an account being removed. The removal has already
/// looked for waiting agents, and one that waits for a slot launches nothing
/// that would be refused.
pub(in crate::host) fn admit_agent(
    host: &SharedHost,
    account: &Account,
) -> Result<(), ProtocolError> {
    let removed = homes_being_removed(host)?;
    if removed.is_empty() {
        return Ok(());
    }
    let Some(path) = account.resolved_home() else {
        return Ok(());
    };
    let home = Home::capture(path).map_err(refusal)?;
    if removed.iter().any(|removed| removed.overlaps(&home)) {
        return Err(pending_operation(
            "This account is being removed. Start the agent again in a moment, or on another account.",
        ));
    }
    Ok(())
}

pub(in crate::host) fn admit_pane_edit(
    host: &SharedHost,
    edit: &ModelEdit,
) -> Result<(), ProtocolError> {
    let panes = match edit {
        ModelEdit::SeedView { panes, .. } => panes.as_slice(),
        ModelEdit::ChangeView {
            change:
                Change::Insert { pane, .. }
                | Change::InsertIfEmpty { pane }
                | Change::Update { pane, .. },
            ..
        } => std::slice::from_ref(pane),
        _ => return Ok(()),
    };
    for home in homes_being_removed(host)? {
        for pane in panes {
            if uses_home(&pane.kind, &home)? {
                return Err(pending_operation(
                    "Wait for the account removal to finish before opening this pane.",
                ));
            }
        }
    }
    Ok(())
}
