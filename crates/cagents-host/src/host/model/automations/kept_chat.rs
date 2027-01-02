//! The chat an automation goes on in from run to run, while a person uses it
//! too. They write in it, answer it and stop its turns, and it stays the
//! automation's: its next run goes on there, once its provider was opened
//! again with what the automation is defined to run with, or as it is where that
//! is known to come to the same.
//!
//! What a person did is kept in the agent's record under a name of its own,
//! which a version that doesn't know it leaves alone. The agent is marked as
//! taken over besides, so such a version sends no run there either.

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use super::{
    Automation, Registry, SessionMode, automation_chat_detached, decode, encode,
    forget_automatic_pane, read_automation, standing, write_automation,
};
use crate::{
    account::AccountId,
    agent::Provider,
    agent_execution::{Agent, Origin, State, Surface},
    chat::permission_mode,
    model::{AgentId, RunId},
};

/// What a chat's process ran with.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::host) struct RanWith {
    /// By the name a running chat has for it.
    #[serde(default)]
    pub(in crate::host) permission_mode: Option<String>,
    #[serde(default)]
    pub(in crate::host) model: Option<String>,
    #[serde(default)]
    pub(in crate::host) reasoning_effort: Option<String>,
    #[serde(default)]
    pub(in crate::host) fast: Option<bool>,
    /// The account it was on, also where its agent names none.
    #[serde(default)]
    pub(in crate::host) account: Option<AccountId>,
}

/// What a person did in a chat, by what it can have left in the process there.
/// The later ones leave what the earlier do as well.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::host) enum Did {
    /// They wrote in it. It runs with what it ran with.
    Wrote,
    /// They changed its permission mode, and it reports which it has now.
    SetMode,
    /// They changed its model, effort or speed, and it reports those too.
    Set,
    /// They may have allowed something for as long as the process lasts, which
    /// it reports to nobody. Also what a later version has a name for.
    #[serde(other)]
    Allowed,
}

/// That a person used the chat since the automation's last run was sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PersonUse {
    /// When they last did.
    at_ms: u64,
    /// The most of what they did. Releases that don't know this leave it out of
    /// each use they note, also of one that had it, so that none of theirs can
    /// pass for less than it was.
    #[serde(default = "allowed")]
    did: Did,
    /// What it ran with before they did.
    before: RanWith,
}

/// What a run of an automation needs before it goes on in a chat that a person
/// used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::host) enum PutBack {
    /// The provider is to be opened again with this.
    To(RanWith),
    /// Nothing says what the chat is to run with, or it can't be had.
    Impossible,
}

fn allowed() -> Did {
    Did::Allowed
}

const PERSON_USE: &str = "$.person_use";

/// Whether `agent` is the chat the runs of `automation` go on in.
fn goes_on_in(automation: &Automation, agent: &Agent) -> bool {
    automation.definition.session_mode == SessionMode::Reuse
        && automation.reuse_agent == Some(agent.id)
        && !agent.closed
        && agent.spec.surface == Surface::Chat
}

/// What `agent` ran with as `automation` is defined, where `before` is what it
/// had when a person first used it.
fn runs_with(automation: &Automation, agent: &Agent, before: &RanWith) -> Option<RanWith> {
    let provider = agent.spec.provider;
    if !opens_as_defined(provider) {
        return None;
    }
    let defined = &automation.definition.agent;
    // A mode that a running chat can't be given, such as an approval policy of
    // Codex's alone, was in force before anybody changed it.
    let permission_mode = defined
        .permission_mode
        .as_deref()
        .and_then(|mode| running_mode(provider, mode))
        .or_else(|| before.permission_mode.clone())?;
    let or_before = |defined: &Option<String>, before: &Option<String>| {
        defined.clone().or_else(|| before.clone())
    };
    Some(RanWith {
        permission_mode: Some(permission_mode),
        model: or_before(&defined.model, &before.model),
        reasoning_effort: or_before(&defined.reasoning_effort, &before.reasoning_effort),
        fast: before.fast,
        account: before.account.clone(),
    })
}

/// Whether a chat of `provider` can have its process ended and another opened
/// that has none of what a person allowed or chose in the first.
fn opens_as_defined(provider: Provider) -> bool {
    provider == Provider::Claude || provider == Provider::Codex && cfg!(target_os = "linux")
}

/// What a running chat calls the launch spec's `mode`, where it takes that.
fn running_mode(provider: Provider, mode: &str) -> Option<String> {
    let process = permission_mode::process_mode(provider, mode);
    permission_mode::draft_modes(provider)
        .into_iter()
        .find(|draft| permission_mode::same_mode(provider, draft, process))
        .or_else(|| {
            (provider == Provider::Codex && permission_mode::is_codex_pair(process))
                .then(|| process.to_owned())
        })
}

fn automation_of(db: &Connection, agent: &Agent) -> Result<Option<Automation>, String> {
    let Origin::Automation { id } = agent.origin else {
        return Ok(None);
    };
    db.query_row(
        "SELECT record FROM automations WHERE id=?1 AND deleted_ms IS NULL",
        [id.to_string()],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .map_err(|error| error.to_string())?
    .map(|record| decode(&record))
    .transpose()
}

/// The automation that goes on in the chat of `agent`, if one does.
fn keeper(db: &Connection, agent: &Agent) -> Result<Option<Automation>, String> {
    let Some(automation) = automation_of(db, agent)?.filter(|kept| goes_on_in(kept, agent)) else {
        return Ok(None);
    };
    Ok((!automation_chat_detached(db, agent.id)?).then_some(automation))
}

/// Whether the automation of `agent` goes on in its chat.
pub(super) fn is_kept(db: &Connection, agent: &Agent) -> Result<bool, String> {
    keeper(db, agent).map(|automation| automation.is_some())
}

fn person_use(db: &Connection, agent: AgentId) -> Result<Option<PersonUse>, String> {
    db.query_row(
        &format!("SELECT json_extract(record,'{PERSON_USE}') FROM agents WHERE id=?1"),
        [agent.to_string()],
        |row| row.get::<_, Option<String>>(0),
    )
    .optional()
    .map_err(|error| error.to_string())?
    .flatten()
    .map(|used| decode(&used))
    .transpose()
}

/// Whether the automation that keeps the chat of `agent` waits for a person to
/// look into it. Their going there settles that, and the next run starts anew.
pub(super) fn awaits_person(db: &Connection, agent: &Agent) -> Result<bool, String> {
    if keeper(db, agent)?.is_none_or(|automation| automation.blocked.is_some()) {
        return Ok(true);
    }
    let last = db
        .query_row(
            "SELECT state FROM agent_runs WHERE agent=?1 ORDER BY rowid DESC LIMIT 1",
            [agent.id.to_string()],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    Ok(last.is_some_and(|state| state == State::Interrupted.key()))
}

/// Whether the next run of its automation can go on in the chat of `agent`,
/// whose process runs with `before` as a person starts to use it.
pub(super) fn stays(db: &Connection, agent: &Agent, before: &RanWith) -> Result<bool, String> {
    let Some(automation) = keeper(db, agent)? else {
        return Ok(false);
    };
    let used = person_use(db, agent.id)?;
    let before = used.as_ref().map_or(before, |used| &used.before);
    Ok(runs_with(&automation, agent, before).is_some())
}

/// Notes that a person used the chat of `agent`, which stays with its
/// automation. What it ran with before their first use is what counts.
pub(super) fn note_use(
    db: &Connection,
    agent: &Agent,
    did: Did,
    before: &RanWith,
    now_ms: u64,
) -> Result<(), String> {
    let used = match person_use(db, agent.id)? {
        Some(used) => PersonUse {
            at_ms: now_ms.max(used.at_ms),
            did: did.max(used.did),
            ..used
        },
        None => PersonUse {
            at_ms: now_ms,
            did,
            before: RanWith {
                account: before
                    .account
                    .clone()
                    .or_else(|| agent.spec.account.clone()),
                ..before.clone()
            },
        },
    };
    db.execute(
        &format!("UPDATE agents SET record=json_set(record,'{PERSON_USE}',json(?2)) WHERE id=?1"),
        params![agent.id.to_string(), encode(&used)?],
    )
    .map(drop)
    .map_err(|error| error.to_string())
}

/// When a person last used the chat of `agent`, which its automation keeps,
/// since its last run was sent.
pub(super) fn used_at(db: &Connection, agent: &Agent) -> Result<Option<u64>, String> {
    if !is_kept(db, agent)? {
        return Ok(None);
    }
    Ok(person_use(db, agent.id)?.map(|used| used.at_ms))
}

/// What the next run of `automation` needs to go on in `agent`, which a person
/// used if this is `Some`.
pub(super) fn put_back(
    db: &Connection,
    automation: &Automation,
    agent: &Agent,
) -> Result<Option<PutBack>, String> {
    let Some(used) = person_use(db, agent.id)? else {
        return Ok(None);
    };
    // They moved it to an account the automation wasn't set to use.
    if agent.spec.account.is_some() && agent.spec.account != used.before.account {
        return Ok(Some(PutBack::Impossible));
    }
    Ok(Some(
        runs_with(automation, agent, &used.before).map_or(PutBack::Impossible, PutBack::To),
    ))
}

/// Whether no run of `automation` can go on in the chat of `agent`: a person
/// left it with something that can't be undone, or it was started with other
/// instructions than the automation has now. The chat is then the person's.
pub(super) fn is_left(
    db: &Connection,
    automation: &Automation,
    agent: &Agent,
) -> Result<bool, String> {
    Ok(
        put_back(db, automation, agent)? == Some(PutBack::Impossible)
            || standing::contradicts(db, automation, agent)?,
    )
}

/// Makes the chat of `agent` the person's own. A running firing keeps its
/// history slot until its own result, but can no longer close or reuse this
/// conversation. Whether it wasn't theirs before.
pub(super) fn give_away(db: &Connection, agent: &Agent) -> Result<bool, String> {
    let Origin::Automation { id } = agent.origin else {
        return Ok(false);
    };
    let changed = db
        .execute(
            "INSERT OR IGNORE INTO automation_detached_agents(agent) VALUES(?1)",
            [agent.id.to_string()],
        )
        .map_err(|error| error.to_string())?
        != 0;
    if changed {
        let mut automation = read_automation(db, id)?;
        if automation.reuse_agent == Some(agent.id) {
            automation.reuse_agent = None;
            write_automation(db, &automation)?;
        }
        show(db, agent.id)?;
    }
    Ok(changed)
}

/// Has the person's workspace keep the chat of `agent`, which the daemon may
/// have put there.
pub(super) fn show(db: &Connection, agent: AgentId) -> Result<(), String> {
    forget_automatic_pane(db, agent)?;
    super::super::execution::set_workspace_agent_visible(db, agent, true)?;
    super::super::execution_deltas::record_agent(db, agent)
}

impl Registry {
    /// Whether the automation of `agent` goes on in its chat, whoever used it.
    pub(in crate::host) fn automation_keeps_chat(&self, agent: &Agent) -> Result<bool, String> {
        is_kept(&self.db, agent)
    }

    /// Whether the next run of `automation` leaves the chat of `agent`, which
    /// it kept, and starts one: see [`is_left`].
    pub(in crate::host) fn run_leaves_chat(
        &self,
        automation: &Automation,
        agent: &Agent,
    ) -> Result<bool, String> {
        is_left(&self.db, automation, agent)
    }

    /// Whether a person used the chat of `agent`, which its automation keeps,
    /// since its last run was sent.
    pub(in crate::host) fn person_uses_kept_chat(&self, agent: &Agent) -> Result<bool, String> {
        used_at(&self.db, agent).map(|used| used.is_some())
    }

    /// The most a person did in the chat of `agent`, which its automation keeps,
    /// since its last run was sent.
    pub(in crate::host) fn person_did_in_kept_chat(
        &self,
        agent: &Agent,
    ) -> Result<Option<Did>, String> {
        if !is_kept(&self.db, agent)? {
            return Ok(None);
        }
        Ok(person_use(&self.db, agent.id)?.map(|used| used.did))
    }

    /// Notes that a person answered or set something in the chat of `agent`,
    /// which leaves it with its automation. Without that, what they allowed
    /// would hold for its next run too.
    pub(in crate::host) fn note_person_use(
        &mut self,
        agent: AgentId,
        did: Did,
        before: &RanWith,
        now_ms: u64,
    ) -> Result<(), String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let agent =
            super::super::execution::read_agent(&tx, agent).map_err(|error| error.to_string())?;
        if is_kept(&tx, &agent)? {
            note_use(&tx, &agent, did, before, now_ms)?;
            // A run it was being opened for is put off as well.
            tx.execute(
                "UPDATE agent_policies SET interactive_run=NULL WHERE agent=?1",
                [agent.id.to_string()],
            )
            .map_err(|error| error.to_string())?;
        }
        tx.commit().map_err(|error| error.to_string())
    }

    /// What `run` needs before it is sent, where its automation goes on in a
    /// chat that a person used since. `None` for any other run.
    pub(in crate::host) fn run_puts_chat_back(
        &self,
        agent: &Agent,
        run: RunId,
    ) -> Result<Option<PutBack>, String> {
        let Some(automation) = keeper(&self.db, agent)? else {
            return Ok(None);
        };
        // One that was sent goes on with what it was allowed since.
        if super::unsent::firing_of(&self.db, run)?.is_none()
            || self.agent_run(run)?.started_ms.is_some()
        {
            return Ok(None);
        }
        put_back(&self.db, &automation, agent)
    }

    /// Records that the chat of `agent` is opened `with` this for `run`, or that
    /// its process has it already. Only that run may be sent to it, until a person
    /// uses the chat once more.
    pub(in crate::host) fn open_chat_as_defined(
        &mut self,
        agent: AgentId,
        run: RunId,
        with: &RanWith,
    ) -> Result<Agent, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let mut agent =
            super::super::execution::read_agent(&tx, agent).map_err(|error| error.to_string())?;
        let automation =
            keeper(&tx, &agent)?.ok_or("The automation no longer goes on in this chat")?;
        // What the provider chose by itself isn't named, or it would be chosen
        // for good.
        agent
            .spec
            .model
            .clone_from(&automation.definition.agent.model);
        agent
            .spec
            .reasoning_effort
            .clone_from(&automation.definition.agent.reasoning_effort);
        Self::save_agent_console(&tx, &agent)?;
        super::super::execution::choose_mode(&tx, agent.id, with.permission_mode.as_deref())?;
        super::super::execution::claim_agent_interaction_in(&tx, agent.id, Some(run))?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(agent)
    }

    /// `run` went to its chat, which has nothing left of what a person set.
    pub(in crate::host) fn chat_goes_on_as_defined(&mut self, run: RunId) -> Result<(), String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let changed = tx
            .execute(
                "UPDATE agent_policies SET interactive=0, interactive_run=NULL
                 WHERE interactive=1 AND interactive_run=?1
                     AND agent=(SELECT agent FROM agent_runs WHERE id=?1)
                     AND EXISTS(SELECT 1 FROM automation_firings WHERE run_id=?1)",
                [run.to_string()],
            )
            .map_err(|error| error.to_string())?;
        if changed != 0 {
            tx.execute(
                &format!(
                    "UPDATE agents SET record=json_remove(record,'{PERSON_USE}')
                     WHERE id=(SELECT agent FROM agent_runs WHERE id=?1)"
                ),
                [run.to_string()],
            )
            .map_err(|error| error.to_string())?;
        }
        tx.commit().map_err(|error| error.to_string())
    }

    /// Makes the chat of `agent`, which its automation keeps, the person's own,
    /// so that the next run starts one. Whether it was the automation's.
    pub(in crate::host) fn give_kept_chat_away(&mut self, agent: AgentId) -> Result<bool, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let agent =
            super::super::execution::read_agent(&tx, agent).map_err(|error| error.to_string())?;
        if !is_kept(&tx, &agent)? || !give_away(&tx, &agent)? {
            return Ok(false);
        }
        super::super::execution::claim_agent_interaction_in(&tx, agent.id, None)?;
        tx.execute("UPDATE metadata SET sequence=sequence+1 WHERE key=0", [])
            .map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(true)
    }
}
