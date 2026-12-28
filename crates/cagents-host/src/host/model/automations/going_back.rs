//! Automation runs that wait, for a daemon from before they could.

use rusqlite::Transaction;

use super::{
    HELD, decode, fail_unsent_run, read_automation, subagents_done, write_automation_alone,
    write_firing,
};
use crate::automations::{Automation, Firing, FiringState, SUBAGENTS_AT_WORK};

const NOT_STARTED: &str = "The run hadn't started when cagents went back to an older version, which can't start it later.";

/// Fails each automation's run that is accepted and not dispatched: never
/// sent, or held for its account. A daemon from before those takes one for a
/// run whose outcome was lost, and stops the automation until someone clears
/// it. One that waits before it has a run starts there by itself, and one
/// that an update or the end of its process stopped is settled with those.
///
/// Schemas 73 and 71 go back by taking the hold some automations have of their
/// runs, so theirs are settled first, as `of` selects them from `a`; a release
/// in between still carries on the others.
pub(in crate::host::model) fn settle_unsent(tx: &Transaction<'_>, of: &str) -> Result<(), String> {
    let now_ms = crate::chat::now_ms().unwrap_or(0);
    let waiting = tx
        .prepare(&format!(
            "SELECT f.record, l.result FROM {HELD}
             JOIN automations a ON a.id = held.automation
             JOIN automation_firings f ON f.id = held.firing
             JOIN agent_runs r ON r.id = f.run_id
             LEFT JOIN agent_run_limits l ON l.run = r.id
             WHERE r.state = 'accepted'
               AND {of}
               AND COALESCE(l.cut, 0) = 0
               AND NOT EXISTS(SELECT 1 FROM agent_dispatches d WHERE d.run = r.id)
               AND (l.run IS NOT NULL OR NOT EXISTS(
                   SELECT 1 FROM agent_run_update_resumptions u WHERE u.run = r.id))"
        ))
        .and_then(|mut query| {
            query
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(|error| error.to_string())?;
    for (firing, result) in &waiting {
        let mut firing: Firing = decode(firing)?;
        let mut automation = read_automation(tx, firing.automation)?;
        let result = result.as_deref().map(decode).transpose()?;
        let diagnostic = if result.is_some() {
            "The run waited for its account when cagents went back to an older version, which can't carry it on."
        } else {
            NOT_STARTED
        };
        fail_unsent_run(tx, &mut automation, &firing, result, diagnostic, now_ms)?;
        fail(tx, &mut automation, &mut firing, diagnostic, now_ms)?;
    }
    if !waiting.is_empty() {
        advance(tx)?;
    }
    Ok(())
}

/// Ends each firing that has no run yet, of the automations `of` selects from
/// `a`, for a daemon that can't start it. Kept, it would start once this
/// release has the store again, however long ago what it answers was. One in
/// its precheck stays held, as that command may still be at work, and is
/// cancelled once the command has ended.
pub(in crate::host::model) fn settle_unstarted(
    tx: &Transaction<'_>,
    of: &str,
) -> Result<(), String> {
    let now_ms = crate::chat::now_ms().unwrap_or(0);
    let unstarted = tx
        .prepare(&format!(
            "SELECT f.record FROM {HELD}
             JOIN automations a ON a.id = held.automation
             JOIN automation_firings f ON f.id = held.firing
             WHERE f.run_id IS NULL AND {of}"
        ))
        .and_then(|mut query| {
            query
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(|error| error.to_string())?;
    for firing in &unstarted {
        let mut firing: Firing = decode(firing)?;
        if firing.awaits_start() {
            let mut automation = read_automation(tx, firing.automation)?;
            fail(tx, &mut automation, &mut firing, NOT_STARTED, now_ms)?;
        } else if firing.state == FiringState::Prechecking {
            firing.cancel_requested = true;
            write_firing(tx, &firing)?;
        }
    }
    if !unstarted.is_empty() {
        advance(tx)?;
    }
    Ok(())
}

/// Fails `firing` for `diagnostic`, which leaves `automation` free of it.
fn fail(
    tx: &Transaction<'_>,
    automation: &mut Automation,
    firing: &mut Firing,
    diagnostic: &str,
    now_ms: u64,
) -> Result<(), String> {
    firing.state = FiringState::Failed;
    firing.finished_ms = Some(now_ms);
    firing.diagnostic = Some(diagnostic.into());
    automation.release(firing.id);
    automation.updated_ms = now_ms;
    write_firing(tx, firing)?;
    write_automation_alone(tx, automation)
}

fn advance(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute(
        "UPDATE metadata SET sequence = sequence + 1 WHERE key = 0",
        [],
    )
    .map(drop)
    .map_err(|error| error.to_string())
}

/// Takes back that subagents of finished runs are still at work, which a daemon
/// from before that was said would keep saying once they aren't.
pub(in crate::host::model) fn settle_subagents(tx: &Transaction<'_>) -> Result<(), String> {
    let firings = tx
        .prepare(
            "SELECT record FROM automation_firings
             WHERE json_valid(record) AND instr(json_extract(record, '$.diagnostic'), ?1) = 1",
        )
        .and_then(|mut query| {
            query
                .query_map([SUBAGENTS_AT_WORK], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(|error| error.to_string())?;
    for firing in firings {
        let mut firing: Firing = decode(&firing)?;
        if subagents_done(&mut firing) {
            write_firing(tx, &firing)?;
        }
    }
    Ok(())
}
