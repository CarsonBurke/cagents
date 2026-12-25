//! A closed console view may be replaced without replacing its provider.
//! Persist the exact cut before unpairing the retained actor, so a new daemon
//! can finish an interrupted replacement without opening a second view.
use super::{DeltaApplied, Registry};
use crate::{
    agent_execution::{Agent, HostedSession, Surface},
    chat,
    daemon::holder_registry::{Kind, Record},
    model::{AgentId, CardId, CardKind, TerminalSession},
    terminal_ipc::TerminalSpawnOptions,
    workspace_model::{
        ModelEdit,
        views::{Change, Pane},
    },
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const LIMIT: usize = 4 * 1024 * 1024;
const BY_ACTOR: &str = "SELECT record FROM console_relaunches WHERE actor=?1";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::host) struct ConsoleRelaunch {
    pub actor: Uuid,
    pub owner: Record,
    pub agent: AgentId,
    pub source: chat::Session,
    pub console: TerminalSession,
    pub closed_holder: Record,
    pub target: TerminalSession,
    pub options: TerminalSpawnOptions,
    pub aliases: Vec<TerminalSession>,
    pub replacement_holder: Option<Record>,
    pub closed_replacement: Option<Record>,
}

impl ConsoleRelaunch {
    fn validate(&self) -> Result<(), String> {
        let old = self.console.continuity.live_proof();
        let next = self.target.continuity.live_proof();
        let mut recipe = self.console.launch.clone();
        recipe.program = self.target.launch.program.clone();
        if self.actor.is_nil()
            || self.owner.kind != Kind::Native
            || self.closed_holder.kind != Kind::Terminal
            || self.owner.terminal != self.source.id
            || self.closed_holder.terminal != self.source.id
            || self.console.id != self.source.id
            || self.target.id != self.source.id
            || !crate::chat::runtime::supports_retained_json_lines(self.source.launch.provider)
            || !self.source.native_continuity.is_supported_retained_actor()
            || crate::agent_execution::console_agent(&self.console.launch) != Some(self.agent)
            || recipe != self.target.launch
            || !std::path::Path::new(&self.target.launch.program).is_absolute()
            || !old.as_ref().is_some_and(|p| {
                p.is_complete()
                    && p.boot_id == self.owner.boot
                    && p.boot_id == self.closed_holder.boot
            })
            || !next
                .as_ref()
                .is_some_and(|p| p.is_complete() && p.boot_id == self.owner.boot)
            || self.aliases.len() > 1024
            || self.aliases.iter().any(|alias| {
                alias.id != self.source.id
                    || alias
                        .continuity
                        .live_proof()
                        .is_none_or(|p| !p.is_complete() || p.boot_id != self.owner.boot)
            })
            || self.replacement_holder.as_ref().is_some_and(|p| {
                p.kind != Kind::Terminal
                    || p.terminal != self.source.id
                    || p.boot != self.owner.boot
                    || p == &self.closed_holder
            })
            || self.closed_replacement.as_ref().is_some_and(|p| {
                p.kind != Kind::Terminal
                    || p.terminal != self.source.id
                    || p.boot != self.owner.boot
                    || p == &self.closed_holder
                    || self.replacement_holder.as_ref() == Some(p)
            })
        {
            return Err(
                "Console replacement changed its authenticated provider or view identity".into(),
            );
        }
        Ok(())
    }

    /// Only the live/detached projection differs from the preissued target.
    pub(in crate::host) fn recognizes_target(&self, terminal: &TerminalSession) -> bool {
        let mut projected = terminal.clone();
        projected.continuity = self.target.continuity.clone();
        projected == self.target
    }

    pub(in crate::host) fn recognizes_issued_target(&self, terminal: &TerminalSession) -> bool {
        self.recognizes_target(terminal)
            && terminal.continuity.live_proof() == self.target.continuity.live_proof()
    }
}

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute_batch("CREATE TABLE console_relaunches(actor TEXT PRIMARY KEY REFERENCES native_actor_ownerships(actor), agent TEXT NOT NULL UNIQUE REFERENCES agents(id), record TEXT NOT NULL) STRICT;")
        .map_err(|e| e.to_string())
}

fn encoded(intent: &ConsoleRelaunch) -> Result<String, String> {
    intent.validate()?;
    let encoded = serde_json::to_string(intent).map_err(|e| e.to_string())?;
    if encoded.len() > LIMIT {
        return Err("Console replacement exceeds its metadata bound".into());
    }
    Ok(encoded)
}

fn stored(db: &Connection, query: &str, key: &str) -> Result<Option<ConsoleRelaunch>, String> {
    let raw: Option<String> = db
        .query_row(query, [key], |r| r.get(0))
        .optional()
        .map_err(|e| e.to_string())?;
    raw.map(|raw| {
        if raw.len() > LIMIT {
            return Err("Stored console replacement exceeds its metadata bound".into());
        }
        let intent: ConsoleRelaunch = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
        intent.validate()?;
        Ok(intent)
    })
    .transpose()
}

/// Compares the stored record as this version would write it, since the text an
/// earlier version wrote can lack a field.
pub(super) fn require_current(db: &Connection, intent: &ConsoleRelaunch) -> Result<(), String> {
    let current = stored(db, BY_ACTOR, &intent.actor.to_string())?
        .as_ref()
        .map(encoded)
        .transpose()?;
    if current != Some(encoded(intent)?) {
        return Err("The exact console replacement intent changed".into());
    }
    Ok(())
}

impl Registry {
    /// A replacement which lost its startup daemon is still only a view.
    /// Caller authenticated its preissued descriptor and exact holder release.
    /// Record that cut before another holder can acquire the same terminal ID.
    pub(in crate::host) fn retry_console_relaunch(
        &mut self,
        before: &ConsoleRelaunch,
        closed: &Record,
        source: &TerminalSession,
        proof: &crate::model::HostSessionProof,
    ) -> Result<ConsoleRelaunch, String> {
        if !before.recognizes_issued_target(source)
            || before
                .replacement_holder
                .as_ref()
                .is_some_and(|owner| owner != closed)
            || !proof.is_complete()
            || proof.boot_id != before.owner.boot
        {
            return Err("Console retry lost its exact preissued worker release".into());
        }
        let mut next = before.clone();
        next.replacement_holder = None;
        next.closed_replacement = Some(closed.clone());
        next.target.continuity = crate::model::TerminalContinuity::DetachedSameBoot {
            host_session_id: proof.host_session_id.clone(),
            boot_id: proof.boot_id.clone(),
            host_incarnation: proof.host_incarnation.clone(),
        };
        if !next.aliases.contains(source) {
            next.aliases.push(source.clone());
        }
        self.replace_console_relaunch(before, &next)?;
        Ok(next)
    }

    fn replace_console_relaunch(
        &mut self,
        before: &ConsoleRelaunch,
        after: &ConsoleRelaunch,
    ) -> Result<(), String> {
        after.validate()?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        require_current(&tx, before)?;
        let body = super::records::over_stored(&tx, BY_ACTOR, before.actor, after)?;
        if body.len() > LIMIT {
            return Err("Console replacement exceeds its metadata bound".into());
        }
        tx.execute(
            "UPDATE console_relaunches SET record=?2 WHERE actor=?1",
            params![before.actor.to_string(), body],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())
    }

    pub(in crate::host) fn has_console_relaunch(
        &self,
        session: crate::model::TerminalId,
    ) -> Result<bool, String> {
        self.db.query_row("SELECT EXISTS(SELECT 1 FROM console_relaunches WHERE json_extract(record,'$.source.id')=?1)", [session.to_string()], |row| row.get(0)).map_err(|e| e.to_string())
    }

    pub(in crate::host) fn console_relaunch(
        &self,
        actor: Uuid,
    ) -> Result<Option<ConsoleRelaunch>, String> {
        let intent = stored(&self.db, BY_ACTOR, &actor.to_string())?;
        if intent.as_ref().is_some_and(|intent| intent.actor != actor) {
            return Err("Console replacement key changed its actor".into());
        }
        Ok(intent)
    }

    /// The replacement still pending for `agent`'s console, of which it has at
    /// most one, whichever actor began it.
    pub(in crate::host) fn agent_console_relaunch(
        &self,
        agent: AgentId,
    ) -> Result<Option<ConsoleRelaunch>, String> {
        agent_console_relaunch_in(&self.db, agent)
    }

    /// The caller has already proved the original holder's exact close receipt.
    /// This row is written before the actor acknowledges removal of that pair.
    pub(in crate::host) fn begin_console_relaunch(
        &mut self,
        intent: &ConsoleRelaunch,
        retained: &[HostedSession],
    ) -> Result<(), String> {
        let body = encoded(intent)?;
        let ownership = self
            .native_actor_ownership(intent.actor)?
            .ok_or("The console's retained provider has no durable owner")?;
        if ownership.owner() != &intent.owner
            || !retained.contains(&HostedSession::Chat(ownership.source().clone()))
        {
            return Err("Console replacement lost its exact retained provider ownership".into());
        }
        let agent: Agent = self.agent(intent.agent)?;
        if agent.closed
            || agent.spec.surface != Surface::Terminal
            || agent.spec.provider != intent.source.launch.provider
            || agent.console.as_ref() != Some(&intent.console)
            || !agent.session.as_ref().is_some_and(|s| retained.contains(s))
        {
            return Err("Console replacement does not own this agent's existing pane".into());
        }
        self.db
            .execute(
                "INSERT INTO console_relaunches(actor,agent,record) VALUES(?1,?2,?3)",
                params![intent.actor.to_string(), intent.agent.to_string(), body],
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Puts the pane of `agent`, whose console could not reconnect, back to the
    /// console the agent records. Adopting or replacing a console publishes it
    /// to the pane first, and the agent follows only once the console is paired
    /// with its helper again. Left out of step, a window can't tell the pane is
    /// that agent's and refuses to reconnect it, and closing the agent leaves
    /// the pane behind. Returns the edit that was applied, for its watchers.
    pub(in crate::host) fn restore_held_console_pane(
        &mut self,
        agent: &Agent,
    ) -> Result<Option<(ModelEdit, DeltaApplied)>, String> {
        let Some(console) = agent.console.as_ref() else {
            return Ok(None);
        };
        let id = CardId::from_uuid(agent.id.as_uuid());
        let Some(scope) = super::views::owner(&self.db, id)? else {
            return Ok(None);
        };
        let Some(view) = self.view_snapshot(&scope)?.0 else {
            return Ok(None);
        };
        let Some(before) = view.panes.into_iter().find(|pane| pane.id == id) else {
            return Ok(None);
        };
        let CardKind::Terminal(shown) = &before.kind else {
            return Ok(None);
        };
        if shown.id != console.id
            || crate::agent_execution::console_agent(&shown.launch) != Some(agent.id)
            || crate::agent_execution::same_terminal_process(shown, console)
        {
            return Ok(None);
        }
        let pane = Pane {
            kind: CardKind::Terminal(TerminalSession {
                transcript_path: shown.transcript_path.clone(),
                resume_hint: shown.resume_hint.clone(),
                ..console.clone()
            }),
            ..before.clone()
        };
        let edit = ModelEdit::ChangeView {
            scope,
            expected_revision: view.revision,
            operation: Uuid::new_v4(),
            change: Change::Update { before, pane },
        };
        let applied = self.apply_delta(&edit)?;
        Ok(Some((edit, applied)))
    }

    pub(in crate::host) fn update_console_relaunch(
        &mut self,
        before: &ConsoleRelaunch,
        after: &ConsoleRelaunch,
    ) -> Result<(), String> {
        let mut expected = before.clone();
        expected.target.continuity = after.target.continuity.clone();
        expected.replacement_holder = after.replacement_holder.clone();
        if before.replacement_holder.is_none() && after.replacement_holder.is_none() {
            // Nothing runs it yet, and each version starts its own CLI.
            expected.target.launch.program = after.target.launch.program.clone();
        }
        if expected != *after
            || before
                .replacement_holder
                .as_ref()
                .is_some_and(|holder| after.replacement_holder.as_ref() != Some(holder))
        {
            return Err("Console replacement attempted to change its immutable intent".into());
        }
        self.replace_console_relaunch(before, after)
    }
}

pub(super) fn agent_console_relaunch_in(
    db: &Connection,
    agent: AgentId,
) -> Result<Option<ConsoleRelaunch>, String> {
    let intent = stored(
        db,
        "SELECT record FROM console_relaunches WHERE agent=?1",
        &agent.to_string(),
    )?;
    if intent.as_ref().is_some_and(|intent| intent.agent != agent) {
        return Err("Console replacement key changed its agent".into());
    }
    Ok(intent)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        agent::Provider,
        daemon::holder_registry::Process,
        model::{
            BootId, HostIncarnation, HostSessionId, HostSessionProof, LaunchRecipe,
            TerminalContinuity, TerminalId,
        },
    };
    use std::{
        collections::{BTreeMap, BTreeSet},
        path::PathBuf,
    };

    fn sample_intent() -> ConsoleRelaunch {
        let actor = Uuid::new_v4();
        let agent = AgentId::new();
        let session = TerminalId::new();
        let boot = BootId::new("boot-1");
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("host-1"),
            boot_id: boot.clone(),
            host_incarnation: HostIncarnation::new("inc-1"),
        };
        let owner = Record {
            version: 1,
            build: None,
            kind: Kind::Native,
            application: "cagents".into(),
            boot: boot.clone(),
            terminal: session,
            holder: Process { pid: 100, start: 1 },
            root: Process { pid: 101, start: 2 },
        };
        let closed_holder = Record {
            kind: Kind::Terminal,
            holder: Process { pid: 102, start: 3 },
            root: Process { pid: 103, start: 4 },
            ..owner.clone()
        };
        let launch = LaunchRecipe {
            program: "/usr/bin/cagents".into(),
            arguments: vec!["agent".into(), "console".into(), agent.to_string()],
            working_directory: PathBuf::from("/tmp"),
            environment: BTreeMap::new(),
            unset_environment: BTreeSet::new(),
        };
        let console = TerminalSession {
            id: session,
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            launch: launch.clone(),
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::DetachedSameBoot {
                host_session_id: proof.host_session_id.clone(),
                boot_id: proof.boot_id.clone(),
                host_incarnation: proof.host_incarnation.clone(),
            },
        };
        let source = chat::Session {
            id: session,
            launch: chat::Launch {
                provider: Provider::Claude,
                recipe: launch,
                session_id: None,
                draft_model: None,
            },
            proof: Some(proof),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: chat::NativeContinuity::RetainedClaudeActor {
                protocol: chat::NativeContinuity::RETAINED_ACTOR_PROTOCOL,
            },
        };
        ConsoleRelaunch {
            actor,
            owner,
            agent,
            source,
            console: console.clone(),
            closed_holder,
            target: console,
            options: TerminalSpawnOptions::default(),
            aliases: Vec::new(),
            replacement_holder: None,
            closed_replacement: None,
        }
    }

    #[test]
    fn replace_console_relaunch_keeps_unknown_fields_and_enforces_invariants() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("workspace-model.sqlite3");
        let mut registry = Registry::at(&path).unwrap();
        registry
            .db
            .execute_batch("PRAGMA foreign_keys = OFF;")
            .unwrap();

        let before = sample_intent();
        let mut stored_value = serde_json::to_value(&before).unwrap();
        stored_value
            .as_object_mut()
            .unwrap()
            .insert("future_field".into(), serde_json::json!("from-0.2.21"));
        registry
            .db
            .execute(
                "INSERT INTO console_relaunches(actor, agent, record) VALUES(?1, ?2, ?3)",
                params![
                    before.actor.to_string(),
                    before.agent.to_string(),
                    stored_value.to_string(),
                ],
            )
            .unwrap();

        let mut after = before.clone();
        after.target.launch.program = "/usr/bin/cagents-v2".into();
        registry.replace_console_relaunch(&before, &after).unwrap();

        let raw: String = registry
            .db
            .query_row(BY_ACTOR, [before.actor.to_string()], |row| row.get(0))
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["target"]["launch"]["program"], "/usr/bin/cagents-v2");
        assert_eq!(parsed["future_field"], "from-0.2.21");

        // Invalid `after` (non-absolute target program) is rejected before writing.
        let mut invalid = after.clone();
        invalid.target.launch.program = "relative/cagents".into();
        assert!(registry.replace_console_relaunch(&after, &invalid).is_err());
        assert_eq!(
            registry.console_relaunch(before.actor).unwrap(),
            Some(after.clone())
        );

        // An oversized merged record (> LIMIT) is rejected so stored() never fails later.
        let mut near_limit = serde_json::to_value(&after).unwrap();
        let overhead = near_limit.to_string().len() + r#","future_blob":"""#.len();
        let filler = "x".repeat(LIMIT - overhead - 10);
        near_limit
            .as_object_mut()
            .unwrap()
            .insert("future_blob".into(), serde_json::json!(filler));
        let near_limit_raw = near_limit.to_string();
        assert!(near_limit_raw.len() <= LIMIT);
        registry
            .db
            .execute(
                "UPDATE console_relaunches SET record=?2 WHERE actor=?1",
                params![before.actor.to_string(), near_limit_raw],
            )
            .unwrap();

        let mut longer = after.clone();
        longer.target.launch.program = format!("/usr/bin/{}", "a".repeat(64));
        let error = registry
            .replace_console_relaunch(&after, &longer)
            .unwrap_err();
        assert!(
            error.contains("metadata bound"),
            "unexpected error: {error}"
        );
        assert_eq!(
            registry.console_relaunch(before.actor).unwrap(),
            Some(after)
        );
    }
}
