//! Runs of automations whose prompt was never sent. Nothing happened yet, so
//! the same run is tried again rather than failed: its firing, its agent and,
//! for a merge, its one start are all kept.

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use super::{
    Registry, agent_over_stored, automation_chat_detached, decode, keep_channel, open_launch,
    read_automation, read_definition, read_firing, settle_item, steward_queue, still_current,
    work_target, write_automation, write_firing,
};
use crate::{
    agent_execution::{Accepted, Agent, Origin, Run, State},
    automations::{AWAITING_RETRY, Firing, RunAccount},
    model::RunId,
};

/// The run of an active firing that waits for its scheduler to send it.
pub(crate) struct Unsent {
    pub accepted: Accepted,
    /// Whether its automation would still start it. One that would not is
    /// cancelled when it is dispatched.
    pub current: bool,
    /// Whether its automation answers permission prompts. A prompt somebody
    /// waited on is not worth an orphaned run after a crash; the next prompt
    /// starts a run of its own.
    pub(crate) answers_prompts: bool,
}

impl Registry {
    /// Takes back the dispatch of a run that could not start for `why`,
    /// before its prompt was sent, for its scheduler to try again. False
    /// where the run is not an automation's to try again: it did start, its
    /// agent was closed or taken over, its automation changed, or a newer
    /// daemon already superseded the caller's expected revision/claim.
    pub(in crate::host) fn take_back_unsent_automation_run(
        &mut self,
        run: &Run,
        why: &str,
        expected: Option<(u64, Option<uuid::Uuid>)>,
    ) -> Result<bool, String> {
        if run.state != State::Accepted
            || run.started_ms.is_some()
            // It waits for the person who uses the chat it goes on in.
            || !(self.agent_dispatch_is_authorized(run.agent, run.id)?
                || self.automation_keeps_chat(&self.agent(run.agent)?)?)
        {
            return Ok(false);
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let current = super::super::execution::read_agent_run_in(&tx, run.id)?;
        if current.state != State::Accepted || current.started_ms.is_some() {
            return Ok(false);
        }
        if let Some((expected_rev, expected_claim)) = expected
            && !super::super::execution::run_matches_expected_in(
                &tx,
                run.id,
                expected_rev,
                expected_claim,
            )?
        {
            return Ok(false);
        }
        let Some(mut firing) = firing_of(&tx, run.id)? else {
            return Ok(false);
        };
        let automation = read_automation(&tx, firing.automation)?;
        // A prompt somebody waits on an answer for is not worth a late one;
        // the next prompt starts a run of its own.
        if !automation.holds(firing.id)
            || automation.blocked.is_some()
            || automation.definition.when.answers_prompts()
            || !still_current(&automation, &firing)
            || super::agent_closed(&tx, run.agent)?
            || super::super::execution::run_was_held(&tx, run.id)?
        {
            return Ok(false);
        }
        let id = run.id.to_string();
        tx.execute("DELETE FROM agent_dispatches WHERE run=?1", [&id])
            .map_err(|error| error.to_string())?;
        tx.execute(
            "UPDATE agent_runs
             SET stop_asked = 0,
                 request = CASE WHEN json_valid(request) THEN json_remove(request, '$.pre_launch_claim') ELSE request END
             WHERE id = ?1",
            [&id],
        )
        .map_err(|error| error.to_string())?;
        say(&tx, &mut firing, why)?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(true)
    }

    /// The run of `firing`, where it waits for its scheduler to send it. One
    /// that waits for its account goes on from the agent's queue instead, and
    /// one that waits for a later version is that version's to send.
    pub(crate) fn unsent_automation_run(&self, firing: &Firing) -> Result<Option<Unsent>, String> {
        let Some(id) = firing.run else {
            return Ok(None);
        };
        if !self.agent_run_is_queued(id)?
            || super::super::execution::run_was_held(&self.db, id)?
            || self.agent_run_waits_for_newer(id)?
        {
            return Ok(None);
        }
        let run = self.agent_run(id)?;
        let agent = self.agent(run.agent)?;
        if agent.closed || run.started_ms.is_some() {
            return Ok(None);
        }
        let automation = read_automation(&self.db, firing.automation)?;
        Ok(Some(Unsent {
            accepted: Accepted {
                agent,
                run,
                created: true,
            },
            current: still_current(&automation, firing),
            answers_prompts: automation.definition.when.answers_prompts(),
        }))
    }

    /// Has a firing whose run is still unsent say what keeps it.
    pub(crate) fn unsent_firing_says(
        &mut self,
        firing: uuid::Uuid,
        why: &str,
    ) -> Result<(), String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let mut firing = read_firing(&tx, firing)?;
        if firing.state != crate::automations::FiringState::Accepted {
            return Ok(());
        }
        say(&tx, &mut firing, why)?;
        tx.commit().map_err(|error| error.to_string())
    }

    /// As [`Self::unsent_firing_says`], by its `run`.
    pub(in crate::host) fn unsent_run_says(&mut self, run: RunId, why: &str) -> Result<(), String> {
        let firing = firing_of(&self.db, run)?.ok_or("The run is not an automation's")?;
        self.unsent_firing_says(firing.id, why)
    }

    /// Moves the agent of `run`, which its automation still has to start or
    /// carry on, to a new channel where its own is gone, as accepting a run
    /// now would. Returns the agent where it moved.
    pub(in crate::host) fn rehome_automation_run(
        &mut self,
        run: RunId,
    ) -> Result<Option<Agent>, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let Some(firing) = firing_of(&tx, run)? else {
            return Ok(None);
        };
        let Some(id) = firing.agent else {
            return Ok(None);
        };
        let mut automation = read_automation(&tx, firing.automation)?;
        if !automation.holds(firing.id) || automation_chat_detached(&tx, id)? {
            return Ok(None);
        }
        let definition = read_definition(&tx, automation.id, firing.revision)?;
        // Where the work of its item is gone, starting it says so.
        let Ok(elsewhere) = steward_queue::work_of(&tx, &firing)?
            .as_ref()
            .map(|work| work_target(work, &definition.agent.target))
            .transpose()
        else {
            return Ok(None);
        };
        let elsewhere = elsewhere.flatten();
        let keeps_channel = elsewhere.is_none() && !definition.is_project_agnostic();
        let launch = open_launch(&tx, &mut automation, &definition, elsewhere)?;
        if !super::super::execution::rehome_automation_agent(
            &tx,
            id,
            automation.channel.filter(|_| keeps_channel),
            &launch,
            &definition.prompt,
        )? {
            return Ok(None);
        }
        let agent =
            super::super::execution::read_agent(&tx, id).map_err(|error| error.to_string())?;
        if keeps_channel {
            keep_channel(&tx, &mut automation, &agent)?;
        }
        write_automation(&tx, &automation)?;
        tx.execute("UPDATE metadata SET sequence=sequence+1 WHERE key=0", [])
            .map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(Some(agent))
    }

    /// Has the unsent run of `firing` start `on` another account than its
    /// agent was made for, whose process has ended if it had one. `None` where
    /// the agent did anything there already.
    pub(in crate::host) fn unsent_run_starts_on(
        &mut self,
        firing: uuid::Uuid,
        accepted: &Accepted,
        on: &RunAccount,
    ) -> Result<Option<Accepted>, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let Some(mut agent) = unused_agent(&tx, accepted)? else {
            return Ok(None);
        };
        let mut firing = read_firing(&tx, firing)?;
        if firing.run != Some(accepted.run.id) {
            return Ok(None);
        }
        agent.spec.account = Some(on.account.clone());
        tx.execute(
            "UPDATE agents SET record=?2 WHERE id=?1",
            params![agent.id.to_string(), agent_over_stored(&tx, &agent)?],
        )
        .map_err(|error| error.to_string())?;
        firing.account = Some(on.clone());
        write_firing(&tx, &firing)?;
        tx.execute("UPDATE metadata SET sequence=sequence+1 WHERE key=0", [])
            .map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(Some(Accepted {
            agent,
            ..accepted.clone()
        }))
    }

    /// Lets go of the conversation of an automation's agent that ended before
    /// anything was sent to it, so the agent's first run can start in a new
    /// one: there is nothing in the old one to reopen. `None` where the agent
    /// had any other run, or its conversation changed.
    pub(in crate::host) fn forget_unused_conversation(
        &mut self,
        accepted: &Accepted,
    ) -> Result<Option<Agent>, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let Some(mut agent) = unused_agent(&tx, accepted)? else {
            return Ok(None);
        };
        super::super::views::hide_automation_pane(&tx, &agent)?;
        agent.session = None;
        agent.console = None;
        tx.execute(
            "UPDATE agents SET record=?2,session_id=NULL WHERE id=?1",
            params![agent.id.to_string(), agent_over_stored(&tx, &agent)?],
        )
        .map_err(|error| error.to_string())?;
        tx.execute("UPDATE metadata SET sequence=sequence+1 WHERE key=0", [])
            .map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(Some(agent))
    }
}

/// The agent of `accepted` as it is saved, where that is its only run and
/// never started, nobody took it over, and its conversation is still the one
/// `accepted` was read with.
fn unused_agent(db: &Connection, accepted: &Accepted) -> Result<Option<Agent>, String> {
    let id = accepted.agent.id.to_string();
    let agent: Agent = decode(
        &db.query_row("SELECT record FROM agents WHERE id=?1", [&id], |row| {
            row.get::<_, String>(0)
        })
        .map_err(|error| error.to_string())?,
    )?;
    let unused: bool = db
        .query_row(
            "SELECT count(*)=1 AND NOT EXISTS(SELECT 1 FROM agent_policies
                 WHERE agent=?1 AND interactive=1)
             FROM agent_runs WHERE agent=?1",
            [&id],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    Ok((unused
        && accepted.run.started_ms.is_none()
        && matches!(agent.origin, Origin::Automation { .. })
        && !agent.closed
        && agent.session == accepted.agent.session)
        .then_some(agent))
}

pub(super) fn firing_of(db: &Connection, run: RunId) -> Result<Option<Firing>, String> {
    db.query_row(
        "SELECT record FROM automation_firings WHERE run_id=?1",
        [run.to_string()],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .map_err(|error| error.to_string())?
    .map(|record| decode(&record))
    .transpose()
}

/// What a firing says while it is tried again after `why` stopped it.
pub(super) fn tried_again(why: &str) -> String {
    let mut diagnostic = format!("{AWAITING_RETRY}: {why}");
    crate::agent_execution::truncate(
        &mut diagnostic,
        crate::agent_execution::MAX_DIAGNOSTIC_BYTES,
    );
    diagnostic
}

fn say(tx: &Transaction<'_>, firing: &mut Firing, why: &str) -> Result<(), String> {
    let diagnostic = tried_again(why);
    if firing.diagnostic.as_ref() == Some(&diagnostic) {
        return Ok(());
    }
    firing.diagnostic = Some(diagnostic);
    write_firing(tx, firing)?;
    settle_item(tx, firing)?;
    tx.execute("UPDATE metadata SET sequence=sequence+1 WHERE key=0", [])
        .map(drop)
        .map_err(|error| error.to_string())
}
