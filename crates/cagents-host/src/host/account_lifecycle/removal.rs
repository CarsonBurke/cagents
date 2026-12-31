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
    path::Path,
    time::{Duration, Instant},
};

const MAX_NAMED_BLOCKERS: usize = 5;

fn place_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

/// A conversation as a refusal names it, by where it runs and by its name if
/// that can be read. What isn't known never keeps the refusal itself back.
fn conversation_label(registry: Option<&Registry>, session: &crate::chat::Session) -> String {
    let place = place_name(&session.launch.recipe.working_directory);
    let name = registry
        .and_then(|registry| registry.saved_names(session.id).ok())
        .and_then(|saved| saved.name(None))
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty());
    match name {
        Some(name) => format!("“{name}” in {place}"),
        None => format!("in {place}"),
    }
}

fn format_list(items: &[String]) -> String {
    let mut shown: Vec<String> = items.iter().take(MAX_NAMED_BLOCKERS).cloned().collect();
    let remaining = items.len().saturating_sub(shown.len());
    if remaining > 0 {
        shown.push(format!("and {remaining} more"));
    }
    shown.join(", ")
}

/// Whether the conversation in `kind`, or the one its draft would start, goes
/// on under another account with its next message, so that an account can be removed while a pane shows it. What
/// runs there is looked at apart.
fn goes_on_elsewhere(kind: &CardKind) -> bool {
    matches!(kind, CardKind::Chat(session)
        if matches!(session.launch.provider, Provider::Claude | Provider::Codex)
            && (session.launch.session_id.is_some() || session.is_unstarted())
            && session.terminal.is_none())
}

/// Stops the providers of the chats on `account` that are idle, which would
/// otherwise keep it from being removed until each was closed. Their panes
/// stay, and so does what a refused removal leaves as it was: the next message
/// opens each chat again.
pub(super) fn rest_idle_chats(host: &SharedHost, account: &Account) {
    let Some(home) = account
        .resolved_home()
        .and_then(|path| Home::capture(path).ok())
    else {
        return;
    };
    crate::host::chat::capacity::provider_retirement::rest_chats(host, |session| {
        let kind = CardKind::Chat(session.clone());
        goes_on_elsewhere(&kind) && matches!(uses_home(&kind, &home), Ok(true))
    });
}

/// The reservation is already installed, so related starts and new shared
/// pane bindings cannot overtake this read.
pub(super) fn ensure_unoccupied(
    host: &SharedHost,
    account: &Account,
    source: &Home,
    target: &[Home],
) -> Result<(), ProtocolError> {
    let (proof, starting, resident_chats, resident_terminals, parked) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        (
            state.proof().clone(),
            state.chat_spawning.all().cloned().collect::<Vec<_>>(),
            state.chats.keys().copied().collect::<BTreeSet<_>>(),
            state.terminals.keys().copied().collect::<BTreeSet<_>>(),
            // Only their helpers run, which use no account. Nothing starts
            // their providers there again.
            state
                .chats
                .values()
                .map(|record| record.handle())
                .filter(|handle| handle.provider_parked())
                .filter_map(|handle| handle.actor_identity())
                .map(|identity| identity.record.holder)
                .collect::<Vec<_>>(),
        )
    };
    let mut starting_conflicts = Vec::new();
    for session in starting {
        let kind = CardKind::Chat(session.clone());
        let mut matched = false;
        for home in std::iter::once(source).chain(target) {
            if uses_home(&kind, home)? {
                matched = true;
                break;
            }
        }
        if matched {
            starting_conflicts.push(session);
        }
    }

    if !starting_conflicts.is_empty() {
        let registry = super::super::agent_execution::registry(host).ok();
        let registry = registry
            .as_ref()
            .map(|registry| registry.lock().unwrap_or_else(|p| p.into_inner()));
        let labels = starting_conflicts
            .iter()
            .map(|session| conversation_label(registry.as_deref(), session))
            .collect::<Vec<_>>();
        return Err(pending_operation(match labels.as_slice() {
            [only] => format!(
                "A conversation is still starting on this account ({only}). Close it before removing the account."
            ),
            many => format!(
                "{} conversations are still starting on this account: {}. Close them before removing the account.",
                many.len(),
                format_list(many)
            ),
        }));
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
        let mut retained = Vec::new();
        loop {
            let owners = registry
                .native_actor_ownerships_in(after, 128, ActorCensus::Boot(&proof.boot_id))
                .map_err(refusal)?;
            if owners.is_empty() {
                break;
            }
            for owner in &owners {
                if owner.owner().boot != proof.boot_id
                    || parked.contains(&owner.owner().holder)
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
                    retained.push(conversation_label(Some(&registry), owner.source()));
                }
            }
            after = owners.last().map(|owner| owner.actor());
        }
        if !retained.is_empty() {
            return Err(pending_operation(match retained.as_slice() {
                [only] => format!(
                    "A retained conversation ({only}) still uses this account. Reconnect and close it before removing the account."
                ),
                many => format!(
                    "{} retained conversations still use this account: {}. Reconnect and close them before removing the account.",
                    many.len(),
                    format_list(many)
                ),
            }));
        }
        (started, registry.open_account_panes().map_err(refusal)?)
    };
    let mut open_panes = Vec::new();
    for pane in panes {
        if !goes_on_elsewhere(&pane.kind) && uses_home(&pane.kind, source)? {
            open_panes.push(pane.label);
        }
    }
    refuse_open_panes(&open_panes)?;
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
        &registry,
        &proof,
        source,
        target,
        &resident_chats,
        &resident_terminals,
    )?;

    let mut budget = crate::persistence::MigrationInspectionBudget::new(
        Instant::now() + Duration::from_secs(30),
    );
    let mut window_panes = Vec::new();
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
        for pane in panes
            .into_iter()
            .filter(|pane| !pane.inert && !goes_on_elsewhere(&pane.kind))
        {
            if uses_home(&pane.kind, source)? {
                let label = pane.label.trim();
                window_panes.push(if label.is_empty() {
                    "untitled pane".to_owned()
                } else {
                    label.to_owned()
                });
            }
        }
    }
    refuse_open_panes(&window_panes)?;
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
/// either all have a conversation or all have none. Names every blocking agent
/// (up to [`MAX_NAMED_BLOCKERS`]) and says how to end them.
fn require_no_work(registry: &Registry, agents: &[Agent]) -> Result<(), ProtocolError> {
    if agents.is_empty() {
        return Ok(());
    }
    Err(pending_operation(
        work_refusal(registry, agents).map_err(refusal)?,
    ))
}

fn describe_agent(
    registry: &Registry,
    agent: &Agent,
) -> Result<(String, Option<crate::workspace_model::ModelChannel>), String> {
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
    Ok((shown, channel))
}

fn work_refusal(registry: &Registry, agents: &[Agent]) -> Result<String, String> {
    let count = agents.len();
    let started = agents[0].session.is_some();
    if count == 1 {
        let agent = &agents[0];
        let id = agent.id;
        let (shown, channel) = describe_agent(registry, agent)?;
        let work = if started {
            format!("The agent {shown} still has work to do on this account.")
        } else {
            format!("The agent {shown} is waiting to start on this account.")
        };
        // The person closes any agent by its ID. Nothing in the app does so for
        // one that has no pane, except deleting its channel before it starts.
        let how = match agent.origin {
            Origin::User | Origin::Child { .. } => {
                format!("Close it with `cagents agent close {id}` in a terminal outside cagents")
            }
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
        return Ok(format!("{work} {how}, then try again.{otherwise}"));
    }

    let mut names = Vec::with_capacity(count.min(MAX_NAMED_BLOCKERS));
    for agent in agents.iter().take(MAX_NAMED_BLOCKERS) {
        let (shown, _) = describe_agent(registry, agent)?;
        names.push(shown);
    }
    let remaining = count.saturating_sub(names.len());
    if remaining > 0 {
        names.push(format!("and {remaining} more"));
    }
    let listed = names.join(", ");
    let work = if started {
        format!("{count} agents still have work to do on this account: {listed}.")
    } else {
        format!("{count} agents are waiting to start on this account: {listed}.")
    };

    let closable: Vec<_> = agents
        .iter()
        .filter(|agent| matches!(agent.origin, Origin::User | Origin::Child { .. }))
        .map(|agent| agent.id)
        .collect();
    let has_automation = agents
        .iter()
        .any(|agent| matches!(agent.origin, Origin::Automation { .. }));
    let has_browser = agents
        .iter()
        .any(|agent| matches!(agent.origin, Origin::Browser));
    let mut steps = Vec::new();
    if !closable.is_empty() {
        let commands = closable
            .iter()
            .take(MAX_NAMED_BLOCKERS)
            .map(|id| format!("`cagents agent close {id}`"))
            .collect::<Vec<_>>()
            .join(", ");
        let extra = closable.len().saturating_sub(MAX_NAMED_BLOCKERS);
        let more = if extra > 0 {
            format!(" (and {extra} more)")
        } else {
            String::new()
        };
        steps.push(format!(
            "close them with {commands}{more} in a terminal outside cagents"
        ));
    }
    if has_automation {
        steps.push("cancel their automation runs".into());
    }
    if has_browser {
        steps.push("wait for browser agents to finish".into());
    }
    let mut how = steps.join(", and ");
    if let Some(first) = how.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    let otherwise = if started && !closable.is_empty() {
        " You can also wait for them to finish."
    } else {
        ""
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
    registry: &std::sync::Arc<std::sync::Mutex<Registry>>,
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
    let mut detached_chats = Vec::new();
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
        let kind = CardKind::Chat(session.clone());
        let mut matched = false;
        for home in std::iter::once(source).chain(target) {
            if uses_home(&kind, home)? {
                matched = true;
                break;
            }
        }
        if matched {
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            detached_chats.push(conversation_label(Some(&registry), &session));
        }
    }
    if !detached_chats.is_empty() {
        return Err(pending_operation(match detached_chats.as_slice() {
            [only] => format!(
                "A detached conversation ({only}) still uses this account. Reconnect and close it before removing the account."
            ),
            many => format!(
                "{} detached conversations still use this account: {}. Reconnect and close them before removing the account.",
                many.len(),
                format_list(many)
            ),
        }));
    }
    let directory = holder_registry::directory(Kind::Terminal).map_err(refusal)?;
    let mut detached_terminals = Vec::new();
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
        let mut occupied = false;
        if let Err(error) = super::ensure_antigravity_launch(host, recipe) {
            if !error.retryable {
                return Err(error);
            }
            occupied = true;
        }
        if !occupied
            && let Err(error) = super::ensure_credential_roots(
                host,
                &recipe.working_directory,
                environment.map_or(&recipe.environment, |value| &value.0),
                &crate::account::launch_credential_overrides(recipe),
                environment.is_none(),
            )
        {
            if !error.retryable {
                return Err(error);
            }
            occupied = true;
        }
        if occupied {
            detached_terminals.push(format!("in {}", place_name(&recipe.working_directory)));
        }
    }
    if !detached_terminals.is_empty() {
        return Err(pending_operation(match detached_terminals.as_slice() {
            [only] => format!(
                "A detached terminal ({only}) still uses this account. Reconnect and close it before removing the account."
            ),
            many => format!(
                "{} detached terminals still use this account: {}. Reconnect and close them before removing the account.",
                many.len(),
                format_list(many)
            ),
        }));
    }
    Ok(())
}

fn refuse_open_panes(panes: &[String]) -> Result<(), ProtocolError> {
    match panes {
        [] => Ok(()),
        [only] => Err(pending_operation(format!(
            "An open pane ({only}) still uses this account. Close it before removing the account."
        ))),
        many => Err(pending_operation(format!(
            "{} open panes still use this account: {}. Close them before removing the account.",
            many.len(),
            format_list(many)
        ))),
    }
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
