//! How many agents may run at once and which hold the places, for a person to
//! see and set.

use super::*;
use crate::agent_execution::concurrency::{
    Caller, Change, FILE_NAME, Holder, Place, Places, UpdateError,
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
    let live: Vec<_> = directory::hosted_sessions(host, true);
    let (limits, problem, held, out_of_usage) = {
        let registry = registry(host)?;
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let (limits, problem) = registry.concurrency_setting().read();
        // The name a listing gives it. One nothing hosts now, as an
        // interrupted agent may be, has only those saved around it.
        let title = |session: TerminalId| -> Result<Option<String>, String> {
            let saved = registry.saved_names(session)?;
            Ok(live
                .iter()
                .find(|entry| entry.id == session)
                .map_or_else(|| saved.name(None), |entry| entry.name(&saved)))
        };
        let held = registry
            .place_holders()?
            .into_iter()
            .map(|holder| {
                let agent = registry.agent(holder.agent)?;
                let name = match (&agent.name, &agent.session) {
                    (Some(name), _) => Some(name.clone()),
                    (None, Some(session)) => title(session.id())?,
                    (None, None) => None,
                };
                let caller = match agent.origin {
                    Origin::User | Origin::Browser => Caller::Person,
                    Origin::Child { parent } => {
                        // The latest first.
                        let sessions = registry.lineage_succession(parent)?;
                        let runs =
                            |id: &&TerminalId| live.iter().any(|e| e.id == **id && !e.exited);
                        let session = sessions.iter().find(runs).or(sessions.first());
                        Caller::Session {
                            lineage: parent,
                            title: title(session.copied().unwrap_or(parent.0))?,
                        }
                    }
                    Origin::Automation { id } => Caller::Automation {
                        id,
                        name: registry
                            .automation(id)
                            .ok()
                            .map(|automation| automation.definition.name),
                    },
                };
                Ok((holder, agent, name, caller))
            })
            .collect::<Result<Vec<_>, String>>()?;
        let out_of_usage: std::collections::BTreeSet<_> = registry
            .held_agent_runs()?
            .into_iter()
            .map(|held| held.run)
            .collect();
        (limits, problem, held, out_of_usage)
    };
    let holders = held
        .into_iter()
        .map(|(holder, agent, title, caller)| Place {
            holder: Holder {
                // An interrupted one may work all the same, on a prompt typed
                // in its chat. It is not to be closed then.
                state: open_chat(host, &agent)
                    .and_then(|chat| held_work(&chat))
                    .unwrap_or(holder.state),
                ..holder
            },
            provider: agent.spec.provider,
            session: agent.session.as_ref().map(HostedSession::id),
            title,
            caller,
            out_of_usage: out_of_usage.contains(&holder.run),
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
