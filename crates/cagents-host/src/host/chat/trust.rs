//! Applies the person's choice about trusting projects to a chat's provider
//! process; see [`crate::project_trust`]. A launch never fails over it: when
//! the choice can't be read, the chat starts as its provider would start it.

use super::*;
use crate::{
    agent_execution::Origin,
    chat::{
        DeliveryKind, Item, ItemContent, Role,
        protocol::{Adapter, ProcessSpec, TransportSpec},
    },
    project_trust::{self, Decision, Place},
    settings::{AppSettings, FileRead},
};
use std::path::Path;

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
            .and_then(|path| readable(crate::settings::read_file(&path)))
    };
    apply_with(host, session, managed, settings, spec, adapter)
}

/// The settings read, unless what they say about trust can't be used. A value
/// that can't be must not turn into the default, which trusts.
fn readable(read: FileRead) -> Option<AppSettings> {
    if let Some(problem) = &read.problem
        && ["trust_projects_in_chats", "project_trust"]
            .iter()
            .any(|name| problem.hides(name))
    {
        tracing::warn!(details = %problem.details, "Cannot read whether to trust projects");
        return None;
    }
    Some(read.settings.unwrap_or_default())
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
    let provider = launch.provider;
    let read = || {
        let registry = super::super::agent_execution::registry(host).map_err(|e| e.to_string())?;
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let agent = registry.agent_of_session(session.id).and_then(|agent| {
            match (agent, &launch.session_id) {
                (None, Some(conversation)) => registry.agent_started_with(conversation),
                (agent, _) => Ok(agent),
            }
        });
        Ok::<_, String>((registry.projects().map_err(|e| e.to_string())?, agent))
    };
    let (projects, agent) = match read() {
        Ok(read) => read,
        Err(error) => {
            tracing::warn!(%error, "Cannot read projects to trust one");
            // Left unsaid, Codex could record the folder as trusted.
            if provider == Provider::Codex
                && let Some(untrusted) =
                    project_trust::codex_undecided(&launch.recipe, &spec.working_directory)
            {
                adapter.trust_project(untrusted);
            }
            return None;
        }
    };
    let home = spec.environment.get("HOME").map(Path::new);
    let place = Place::of(&spec.working_directory, &projects, home)?;
    let settings = settings();
    let unread = settings.is_none();
    let decision = project_trust::decide(
        provider,
        &launch.recipe,
        &place,
        // Settings that can't be read may say no.
        &settings.unwrap_or_else(|| AppSettings {
            trust_projects_in_chats: false,
            ..AppSettings::default()
        }),
    );
    // An agent that has to ask may write the rules a project brings. Handing
    // them to an agent it starts would let that one do what it can't.
    let started_by_agent = match agent {
        Ok(Some(agent)) => matches!(agent.origin, Origin::Child { .. }),
        Ok(None) => managed,
        Err(_) => true,
    };
    // Codex refuses to start in a project it trusts whose configuration it
    // can't read. Nobody asked for that trust, so the chat starts without it.
    let unreadable = (provider == Provider::Codex && decision == Decision::Trust)
        .then(|| project_trust::codex_unreadable(&place))
        .flatten();
    match decision {
        Decision::ProvidersOwn => {
            if provider == Provider::Codex
                && let Some(untrusted) = project_trust::codex_unanswered(&launch.recipe, &place)
            {
                adapter.trust_project(untrusted);
            }
            return None;
        }
        Decision::Trust if !started_by_agent && unreadable.is_none() => {
            match provider {
                Provider::Claude => {
                    project_trust::trust_claude(&mut spec.arguments, &launch.recipe, &place);
                }
                Provider::Muse => {
                    const TRUST: &str = "--trust-workspace";
                    if !spec.arguments.iter().any(|argument| argument == TRUST) {
                        spec.arguments.push(TRUST.into());
                    }
                }
                _ => {
                    adapter.trust_project(project_trust::codex_trust(&launch.recipe, &place, true))
                }
            }
            return None;
        }
        Decision::Trust | Decision::Refuse | Decision::Ask => {}
    }
    if provider == Provider::Codex {
        adapter.trust_project(project_trust::codex_trust(&launch.recipe, &place, false));
    }
    let off = project_trust::brings(provider, &launch.recipe, &place);
    if off.is_empty() {
        return None;
    }
    let remedy = if started_by_agent {
        format!(
            "An agent started this chat, which doesn’t trust the project for it. To have these in such chats, trust the project in {} itself.",
            provider.label()
        )
    } else if let Some(path) = &unreadable {
        format!(
            "Codex can’t read {}. Once it is corrected, a new chat has them.",
            path.display()
        )
    } else if unread {
        "Your settings couldn’t be read, so they are off.".into()
    } else {
        // The chat may be read on another computer, whose Settings are others.
        let computer = crate::mobile::host_name()
            .map(|name| format!(" on {name}"))
            .unwrap_or_default();
        format!(
            "You can trust the project in Settings{computer}, under Projects. A new chat then has them."
        )
    };
    Some(Item {
        id: NOTICE.into(),
        role: Role::System,
        content: ItemContent::Delivery {
            kind: DeliveryKind::Notice,
            from: String::new(),
            sender: String::new(),
            summary: "This project isn’t trusted".into(),
            body: format!(
                "This chat started without what the project brings: {}. {remedy}",
                off.join(", ")
            ),
        },
        started_at: None,
        at: None,
    })
}

#[cfg(test)]
mod tests;
