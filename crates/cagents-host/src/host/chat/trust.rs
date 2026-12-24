//! Applies the person's choice about trusting projects to a chat's provider
//! process; see [`crate::project_trust`]. A launch never fails over it: when
//! the choice can't be read, the chat starts as its provider would start it.

use super::*;
use crate::{
    agent_execution::{Origin, permission},
    chat::{
        DeliveryKind, Item, ItemContent, Role,
        protocol::{Adapter, ProcessSpec, TransportSpec},
    },
    project_trust::{self, Decision, Place},
    settings::AppSettings,
};

/// The row that says what is off in a chat of an untrusted project. A chat
/// has one, whichever process shows it.
const NOTICE: &str = "cagents-project-not-trusted";

/// Trusts the project of the chat `session` for the process `spec` starts, or
/// returns the row that says what stays off without it.
pub(super) fn apply(
    host: &SharedHost,
    session: &Session,
    managed: bool,
    spec: &mut ProcessSpec,
    adapter: &mut dyn Adapter,
) -> Option<Item> {
    let settings = || {
        crate::instance::settings_path()
            .map_or_else(|| Ok(AppSettings::default()), crate::settings::load)
            .inspect_err(|error| tracing::warn!(%error, "Cannot read whether to trust projects"))
            .ok()
    };
    apply_with(host, session, managed, settings, spec, adapter)
}

fn apply_with(
    host: &SharedHost,
    session: &Session,
    managed: bool,
    settings: impl FnOnce() -> Option<AppSettings>,
    spec: &mut ProcessSpec,
    adapter: &mut dyn Adapter,
) -> Option<Item> {
    // A server or a transcript this chat doesn't start is as it is.
    if matches!(
        spec.transport,
        TransportSpec::History | TransportSpec::UnixWebSocket { .. }
    ) {
        return None;
    }
    let launch = &session.launch;
    let (projects, agent) = {
        let registry = super::super::agent_execution::registry(host).ok()?;
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        (registry.projects(), registry.agent_of_session(session.id))
    };
    let projects = projects
        .inspect_err(|error| tracing::warn!(%error, "Cannot read projects to trust one"))
        .ok()?;
    let home = spec.environment.get("HOME").map(Path::new);
    let place = Place::of(&spec.working_directory, &projects, home)?;
    // An agent that has to ask may write the rules a project brings. Handing
    // them to an agent it starts would let that one do what it can't.
    let started_by_agent = match agent {
        Ok(Some(agent)) => matches!(agent.origin, Origin::Child { .. }),
        Ok(None) => managed,
        Err(_) => true,
    };
    if started_by_agent
        && permission::Ceiling::conversation(launch.provider, None, &launch.recipe).tier()
            != permission::Tier::Full
    {
        return None;
    }
    match project_trust::decide(launch.provider, &launch.recipe, &place, &settings()?) {
        Decision::ProvidersOwn => None,
        Decision::Trust => {
            match launch.provider {
                Provider::Claude => {
                    project_trust::trust_claude(&mut spec.arguments, &launch.recipe, &place);
                }
                Provider::Muse => {
                    const TRUST: &str = "--trust-workspace";
                    if !spec.arguments.iter().any(|argument| argument == TRUST) {
                        spec.arguments.push(TRUST.into());
                    }
                }
                _ => adapter.trust_project(project_trust::codex_config(&place, true)),
            }
            None
        }
        Decision::Refuse | Decision::Ask => {
            adapter.trust_project(project_trust::codex_config(&place, false));
            let off = project_trust::brings(launch.provider, &launch.recipe, &place);
            (!off.is_empty()).then(|| Item {
                id: NOTICE.into(),
                role: Role::System,
                content: ItemContent::Delivery {
                    kind: DeliveryKind::Notice,
                    from: String::new(),
                    sender: String::new(),
                    summary: "This project isn’t trusted".into(),
                    body: format!(
                        "This chat started without what it brings: {}. You can trust it in Settings, under Projects. A new chat then has it.",
                        off.join(", ")
                    ),
                },
                started_at: None,
                at: None,
            })
        }
    }
}

#[cfg(test)]
mod tests;
