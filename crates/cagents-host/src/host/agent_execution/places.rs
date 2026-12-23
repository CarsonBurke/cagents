//! How many agents may run at once and which hold the places, for a person to
//! see and set.

use super::*;
use crate::agent_execution::{
    concurrency::{Caller, Change, FILE_NAME, Holder, Limits, Place, Places, UpdateError},
    directory::Scope,
};

/// What holds places now, once `change` is made.
pub(in crate::host) fn answer(host: &SharedHost, change: Option<Change>) -> Result<Places, String> {
    match change {
        Some(Change::Limits(limits)) => replace(host, limits)?,
        Some(Change::CloseInterrupted { agent, run }) => {
            let origin = {
                let registry = registry(host)?;
                let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
                registry.agent(agent)?.origin
            };
            close_owned(host, &origin, agent, Some(run))?;
        }
        None => {}
    }
    read(host)
}

fn replace(host: &SharedHost, limits: Limits) -> Result<(), String> {
    let setting = registry(host)?
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .concurrency_setting();
    setting.replace(limits).map_err(|error| match error {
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
                Ok((holder, agent, automation.map(|automation| automation.name)))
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
                    state: agent_state(host, &agent, holder.state),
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
                "{FILE_NAME} can’t be used, so these are the last limits that could be. Choose one to replace the file. {error}"
            )
        }),
        holders,
    })
}
