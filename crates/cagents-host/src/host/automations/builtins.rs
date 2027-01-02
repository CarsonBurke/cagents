//! The built-in default automations. Each is added once, off, to the first
//! open project, as an ordinary automation the person turns on, edits or
//! removes like their own. One removed is never added back unasked; the
//! person adds it again from the list. One never edited follows the newer
//! defaults a later release brings; one edited keeps its edits. One that is no
//! longer offered is removed once, unless the person made something of it.
//!
//! The Permission reviewer was its own feature before it was a built-in: what
//! it kept in its own file is carried over once, when its built-in is added,
//! so it stays on if it was on and as it came, and keeps its history, its reuse time and the
//! sessions it was turned off for. The file stays where it is, so a downgrade
//! finds the reviewer as it left it.

use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use rusqlite::{Connection, OptionalExtension};

use crate::{
    agent::Provider,
    agent_execution::{HostedSession, Origin},
    automations::{
        builtin::{self, PERMISSION_REVIEWER, PERMISSION_REVIEWER_ID},
        prompts::Decision,
    },
    chat,
    host::{
        agent_execution,
        model::automation_prompts::{Legacy, Settled, SettledRequest},
        state::{DeliberateClose, SharedHost},
    },
    model::{AgentId, TerminalId},
    new_agents::Defaults,
    upgrade::handoff::CloseReason,
};

use super::{prompts::SETTLED_RETENTION_MS, service};

/// The Permission reviewer's own file, from before it was an automation.
const LEGACY_FILE: &str = "permission-review.sqlite3";

/// Adds each built-in not added before, once a project is open, and brings
/// unedited ones up to date. True once there is nothing left to add.
pub(super) fn seed(host: &SharedHost) -> bool {
    let provider: &ProviderHere = if cfg!(test) {
        // Not by what the computer that runs the tests has.
        &|| Ok(Some(Provider::Codex))
    } else {
        &provider_here
    };
    seed_from(host, legacy_path().as_deref(), provider)
}

/// Whether what is left to add only waits for the person's shell to answer,
/// which wakes nobody.
static ASKS_SHELL: AtomicBool = AtomicBool::new(false);

/// Whether to look again soon, as the look just done found; see [`ASKS_SHELL`].
pub(super) fn asks_shell() -> bool {
    ASKS_SHELL.swap(false, Ordering::AcqRel)
}

/// Finds the provider a built-in is added on. `None` while it can't be said
/// yet: what is added stays where it was added.
type ProviderHere = dyn Fn() -> Result<Option<Provider>, String>;

/// By what the person uses here, once their shell said where their programs are.
fn provider_here() -> Result<Option<Provider>, String> {
    use crate::account::probe;
    if !probe::shell_asked() {
        // It may take seconds, which a prompt waiting for an answer doesn't have.
        static ASKING: std::sync::Once = std::sync::Once::new();
        ASKING.call_once(|| drop(std::thread::spawn(probe::ask_shell)));
        ASKS_SHELL.store(true, Ordering::Release);
        return Ok(None);
    }
    let path = crate::instance::settings_path().ok_or("The settings have no place")?;
    let settings = crate::settings::load(path).map_err(|error| error.to_string())?;
    let computer = crate::device_service::computer(&settings);
    let provider =
        Defaults::elsewhere(&settings).builtin_harness(|provider| computer.standing(provider));
    Ok(Some(provider))
}

/// [`seed`], carrying over the Permission reviewer's file at `legacy`. One that
/// is added runs on what `provider` finds.
fn seed_from(host: &SharedHost, legacy: Option<&Path>, provider: &ProviderHere) -> bool {
    let mut done = true;
    // Needs no open project: one that is on may answer at the first look.
    let ruled = agent_execution::registry(host).and_then(|registry| {
        let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        registry.add_former_prompt_rules(service::now()?)
    });
    if let Err(error) = ruled {
        done = false;
        tracing::warn!(%error, "the rules for answering prompts could not be added to the automations that had them");
    }
    for key in builtin::RETIRED {
        let retired = agent_execution::registry(host).and_then(|registry| {
            let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            registry.retire_builtin(key, service::now()?)
        });
        match retired {
            Ok(None) => {}
            Ok(Some(id)) => {
                tracing::info!(automation = %id, builtin = key, "removed a built-in automation that is no longer offered and was never used");
            }
            Err(error) => {
                done = false;
                tracing::warn!(%error, builtin = key, "a built-in automation that is no longer offered could not be removed");
            }
        }
    }
    for key in builtin::KEYS {
        match seed_one(host, key, legacy, provider) {
            Ok(added) => done &= added,
            Err(error) => {
                done = false;
                tracing::warn!(%error, builtin = key, "a built-in automation could not be added");
            }
        }
    }
    done
}

/// True once the built-in `key` was added, now or before.
fn seed_one(
    host: &SharedHost,
    key: &str,
    legacy_file: Option<&Path>,
    provider: &ProviderHere,
) -> Result<bool, String> {
    let registry = agent_execution::registry(host)?;
    let (added, existing, project, first_id_used) = {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        (
            registry.builtin_added(key)?,
            registry.builtin_automation(key)?,
            registry.projects()?.into_iter().next(),
            registry.automation_id_used(PERMISSION_REVIEWER_ID)?,
        )
    };
    if added {
        if key == PERMISSION_REVIEWER
            && let Some(path) = legacy_file
        {
            // Those a crash right after the carry-over left open, or an
            // older release opened since.
            close_legacy_agents(host, &read_legacy(path).agents);
        }
        if let Some(id) = existing {
            upgrade(host, &registry, id, legacy_file)?;
        }
        return Ok(true);
    }
    // It needs a project to belong to; it is added when the first opens.
    let Some(project) = project else {
        return Ok(false);
    };
    let target = service::project_target(project.repository);
    let kept = if key == PERMISSION_REVIEWER {
        legacy_file.map(read_legacy).unwrap_or_default()
    } else {
        Default::default()
    };
    // One that was on goes on as it was, and that was on Codex.
    let provider = if kept.legacy.enabled {
        Provider::Codex
    } else if let Some(provider) = provider()? {
        provider
    } else {
        return Ok(false);
    };
    let mut definition =
        builtin::default_for(key, target, provider).ok_or("Unknown built-in automation")?;
    if let Some(minutes) = kept.reuse_minutes {
        definition.reuse_minutes = Some(minutes);
    }
    let (definition, identity) = service::prepare_builtin(host, definition, None)?;
    // Its old ID, which its sessions and decisions from before carry, unless
    // a downgrade left a removed one with it.
    let id = if key == PERMISSION_REVIEWER && !first_id_used {
        PERMISSION_REVIEWER_ID
    } else {
        uuid::Uuid::new_v4()
    };
    registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .add_builtin(id, definition, identity, kept.legacy, service::now()?)?;
    close_legacy_agents(host, &kept.agents);
    Ok(true)
}

/// Brings an unedited built-in to its latest default. A Permission reviewer
/// added before built-ins had a reuse time takes the one the earlier
/// reviewer kept in `legacy_file`, if it kept one.
fn upgrade(
    host: &SharedHost,
    registry: &agent_execution::SharedRegistry,
    id: uuid::Uuid,
    legacy_file: Option<&Path>,
) -> Result<(), String> {
    let automation = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .automation(id)?;
    let Some(mut definition) = builtin::upgraded(&automation.definition) else {
        return Ok(());
    };
    if automation
        .definition
        .builtin
        .as_ref()
        .is_some_and(|reference| reference.key == PERMISSION_REVIEWER && reference.version < 2)
        && let Some(minutes) = legacy_file.and_then(|path| read_legacy(path).reuse_minutes)
    {
        definition.reuse_minutes = Some(minutes);
    }
    // One running now is brought up to date at the next start.
    if automation.active_firing.is_some() || automation.blocked.is_some() {
        return Ok(());
    }
    service::upgrade_builtin(host, id, automation.revision, definition).map(drop)
}

fn legacy_path() -> Option<PathBuf> {
    Some(
        crate::instance::project_dirs()?
            .data_dir()
            .join(LEGACY_FILE),
    )
}

/// What the Permission reviewer kept in its own file.
#[derive(Debug, Default)]
struct Kept {
    legacy: Legacy,
    /// The agents it ran, which the built-in closes.
    agents: Vec<AgentId>,
    /// How long it reused one conversation, when it said.
    reuse_minutes: Option<u32>,
}

/// What the Permission reviewer kept, or nothing if it kept nothing or its
/// file can't be read: then it starts off, as new.
fn read_legacy(path: &Path) -> Kept {
    if !path.exists() {
        return Default::default();
    }
    match read_legacy_at(path, service::now().unwrap_or(0)) {
        Ok(legacy) => legacy,
        Err(error) => {
            tracing::warn!(%error, "the Permission reviewer's settings could not be carried over");
            Default::default()
        }
    }
}

fn read_legacy_at(path: &Path, now_ms: u64) -> Result<Kept, String> {
    let message = |error: std::io::Error| format!("{}: {error}", path.display());
    crate::secure_file::reject_symlink_components(path).map_err(message)?;
    crate::secure_file::validate_private_sqlite_file(path).map_err(message)?;
    let db = Connection::open_with_flags(
        crate::secure_file::sqlite_path(path),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|error| error.to_string())?;
    read_legacy_from(&db, now_ms)
}

fn read_legacy_from(db: &Connection, now_ms: u64) -> Result<Kept, String> {
    let sql = |error: rusqlite::Error| error.to_string();
    let config: Option<serde_json::Value> = db
        .query_row("SELECT record FROM config WHERE key = 0", [], |row| {
            row.get::<_, String>(0)
        })
        .optional()
        .map_err(sql)?
        .and_then(|record| serde_json::from_str(&record).ok());
    let config = config.unwrap_or_default();
    // The built-in runs with full access. It takes over only a reviewer that
    // was as it came; the reuse time says nothing of what one may do. Another
    // provider was never offered.
    let as_it_came = config["provider"] == "Codex";
    let enabled = as_it_came && config["enabled"].as_bool().unwrap_or(false);
    // Its reuse time was 1 minute to 24 hours, in milliseconds.
    let reuse_minutes = config["ttl_ms"]
        .as_u64()
        .map(|ttl| ((ttl + 30_000) / 60_000).clamp(1, 24 * 60) as u32);
    let agents: Vec<AgentId> = config["reviewer"]["agent"]
        .as_str()
        .into_iter()
        .chain(
            config["retiring"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|agent| agent.as_str()),
        )
        .filter_map(|agent| agent.parse().ok())
        .collect();
    let column = |statement: &str| -> Result<Vec<String>, String> {
        db.prepare(statement)
            .and_then(|mut statement| {
                statement
                    .query_map([], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()
            })
            .map_err(sql)
    };
    let opt_outs = column("SELECT session FROM opt_outs")?
        .iter()
        .filter_map(|session| session.parse::<TerminalId>().ok())
        .collect();
    // Stored before decisions named their automation; the built-in they are
    // carried over to is named when it is added, whatever its ID.
    let decisions = column("SELECT record FROM decisions ORDER BY at_ms DESC")?
        .iter()
        .filter_map(|record| serde_json::from_str::<Decision>(record).ok())
        .collect();
    let oldest = now_ms.saturating_sub(SETTLED_RETENTION_MS);
    let settled = db
        .prepare("SELECT session, at_ms, record FROM settled")
        .and_then(|mut statement| {
            statement
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(sql)?
        .into_iter()
        .filter_map(|(session, at_ms, record)| {
            let request = serde_json::from_str::<chat::Request>(&record).ok()?;
            Some(Settled {
                session: session.parse().ok()?,
                request_id: request.id.clone(),
                request: SettledRequest::Whole(Box::new(request)),
                at_ms: u64::try_from(at_ms).ok().filter(|at| *at > oldest)?,
            })
        })
        .collect();
    Ok(Kept {
        legacy: Legacy {
            enabled,
            opt_outs,
            decisions,
            settled,
        },
        agents,
        reuse_minutes,
    })
}

/// Closes the agents the Permission reviewer kept open, which no
/// automation reuses. Closing one already closed changes nothing.
///
/// An update may have just handed one's conversation over, and its census
/// expects it. Each is recorded as closed on purpose first, or stays open
/// until a later start can record it: closing it unrecorded would leave the
/// update unable to tell it from a lost conversation.
fn close_legacy_agents(host: &SharedHost, agents: &[AgentId]) {
    let origin = Origin::Automation {
        id: PERMISSION_REVIEWER_ID,
    };
    for agent in agents {
        let _closing = match record_legacy_chat(host, *agent) {
            Ok(closing) => closing,
            Err(error) => {
                tracing::warn!(%error, %agent, "a Permission reviewer session from before stays open until its closing can be recorded");
                continue;
            }
        };
        if let Err(error) = agent_execution::close_owned(
            host,
            &origin,
            *agent,
            None,
            crate::chat::StopCause::Cagents,
        ) {
            tracing::debug!(%error, %agent, "a Permission reviewer session from before stays open");
        }
    }
}

/// Records that `agent`'s conversation, if it has one, is about to be closed
/// as the Permission reviewer's.
fn record_legacy_chat(
    host: &SharedHost,
    agent: AgentId,
) -> Result<Option<DeliberateClose>, String> {
    let registry = agent_execution::registry(host)?;
    let agent = match registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agent(agent)
    {
        Ok(agent) => agent,
        // Closing one that can't be read fails the same way.
        Err(_) => return Ok(None),
    };
    let Some(HostedSession::Chat(chat)) = agent.session else {
        return Ok(None);
    };
    DeliberateClose::record(host, chat.id, CloseReason::LegacyPermissionReviewer).map(Some)
}

#[cfg(test)]
#[path = "builtins_tests.rs"]
mod tests;
