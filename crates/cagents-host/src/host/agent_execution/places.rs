//! How many agents may run at once and which hold the places, for a person to
//! see and set.

use super::*;
use crate::agent_execution::{
    concurrency::{Caller, Change, FILE_NAME, Holder, Place, Places, UpdateError},
    directory::Scope,
};

/// What holds places now, once `change` is made.
pub(in crate::host) fn answer(host: &SharedHost, change: Option<Change>) -> Result<Places, String> {
    match change {
        Some(Change::Limits { per_caller, total }) => set(host, per_caller, total)?,
        Some(Change::CloseInterrupted { agent, run }) => {
            let origin = {
                let registry = registry(host)?;
                let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
                registry.agent(agent)?.origin
            };
            close_idle_interrupted(host, &origin, agent, run)?;
        }
        None => {}
    }
    read(host)
}

fn set(host: &SharedHost, per_caller: Option<usize>, total: Option<usize>) -> Result<(), String> {
    let setting = registry(host)?
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .concurrency_setting();
    setting
        .change(per_caller, total)
        .map_err(|error| match error {
            UpdateError::Invalid(error) => error,
            UpdateError::Read(error) | UpdateError::Write(error) => {
                format!("The agent limits could not be saved: {error}")
            }
        })
}

fn read(host: &SharedHost) -> Result<Places, String> {
    // Every chat, those whose provider exited too: an interrupted agent holds
    // its place without one. Read before the registry is locked for the rest.
    let listing = directory::list(
        host,
        &Authority::default(),
        directory::Wanted::Scope(Scope::All),
        true,
        false,
    )?;
    let title = |matches: &dyn Fn(&crate::agent_execution::directory::Entry) -> bool| {
        listing
            .members()
            .map(|member| &member.session)
            .find(|entry| matches(entry))
            .and_then(|entry| entry.title.clone())
            .filter(|title| !title.is_empty())
    };
    let (limits, problem, held) = {
        let registry = registry(host)?;
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let (limits, problem) = registry.concurrency_setting().read();
        let held = registry
            .place_holders()?
            .into_iter()
            .map(|holder| {
                let agent = registry.agent(holder.agent)?;
                let automation = match agent.origin {
                    Origin::Automation { id } => registry.automation(id).ok(),
                    _ => None,
                };
                Ok((
                    holder,
                    agent,
                    automation.map(|automation| automation.definition.name),
                ))
            })
            .collect::<Result<Vec<_>, String>>()?;
        (limits, problem, held)
    };
    let holders = held
        .into_iter()
        .map(|(holder, agent, automation)| {
            let session = agent.session.as_ref().map(HostedSession::id);
            Place {
                holder: Holder {
                    // An interrupted one may work all the same, on a prompt
                    // typed in its chat. It is not to be closed then.
                    state: chat_activity(host, &agent).unwrap_or(holder.state),
                    ..holder
                },
                provider: agent.spec.provider,
                session,
                title: agent
                    .name
                    .or_else(|| session.and_then(|session| title(&|entry| entry.id == session))),
                caller: match agent.origin {
                    Origin::User | Origin::Browser => Caller::Person,
                    Origin::Child { parent } => Caller::Session {
                        lineage: parent,
                        title: title(&|entry| entry.lineage == parent),
                    },
                    Origin::Automation { id } => Caller::Automation {
                        id,
                        name: automation,
                    },
                },
            }
        })
        .collect();
    Ok(Places {
        limits,
        problem: problem.map(|error| {
            format!(
                "{FILE_NAME} can’t be used, so the limits shown here apply. Choose one to replace the file. {error}"
            )
        }),
        holders,
    })
}
