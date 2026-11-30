//! Which lineage opened each agent browser pane, and who controls it now: see
//! [`crate::browser_agent`].
//!
//! One row per open agent pane. The pane's row in `panes` holds it through a
//! foreign key, so closing the pane by any path (a window, `cagents browser
//! close`, deleting its channel or closing its project) forgets the record in
//! the same transaction, and a pane reopened from history is the person's.
//! The key is deferred: an open records its row in the guard that checks the
//! limits, before the view edit inserts the pane, and the commit checks both
//! exist together.
//!
//! A pane ends, by trigger, once no live session of its lineage remains: its
//! agent closes, or the last pane showing a session of the lineage that has
//! no agent closes or is retired with no successor. That holds on every path
//! that does so: a window, `cagents agent close`, an automation or a
//! restart's archive. A lineage with several open agents ends when the last
//! one does. A session that later rejoins the lineage leaves its ended panes
//! ended.

use rusqlite::{Connection, OptionalExtension, Transaction, params};

use super::{EditError, Registry};
use crate::{
    agent_execution::Lineage,
    browser_agent::{
        BrowserAgent, BrowserControl, BrowserPane, MAX_AGENT_BROWSERS, MAX_BROWSERS_PER_LINEAGE,
    },
    model::{BrowserId, CardId},
};

/// How long a pane `cagents browser close` closed is kept for a retry.
const CLOSE_KEPT_MS: i64 = 10 * 60 * 1000;

/// Whether a session of the lineage `lineage` names still lives: an open
/// agent is bound to one of its sessions, or a saved pane shows one that no
/// agent is bound to. A session bound only to closed agents has ended, even
/// while a pane still shows it.
fn live(lineage: &str) -> String {
    let members = format!(
        "SELECT {lineage} UNION SELECT session_id FROM session_lineages WHERE lineage = {lineage}"
    );
    format!(
        "(EXISTS(SELECT 1 FROM agents WHERE closed = 0 AND session_id IN ({members}))
          OR EXISTS(SELECT 1 FROM panes WHERE kind IN ('chat', 'terminal')
              AND resource IN ({members})
              AND NOT EXISTS(SELECT 1 FROM agents WHERE agents.session_id = panes.resource)))"
    )
}

/// Ends the panes of the lineage of `session`, an SQL expression for a
/// session ID, unless a session of that lineage still lives.
fn end_unless_live(session: &str) -> String {
    format!(
        "UPDATE browser_owners SET control = 'ended'
         WHERE lineage = COALESCE(
                 (SELECT lineage FROM session_lineages WHERE session_id = {session}), {session})
           AND control <> 'ended'
           AND NOT {};",
        live("browser_owners.lineage")
    )
}

/// The table, and the triggers that end its panes on each change that may
/// leave a lineage with no live session.
pub(super) fn schema() -> String {
    format!(
        "CREATE TABLE browser_owners(
             browser TEXT PRIMARY KEY,
             pane TEXT NOT NULL UNIQUE
                 REFERENCES panes(id) ON DELETE CASCADE DEFERRABLE INITIALLY DEFERRED,
             lineage TEXT NOT NULL,
             name TEXT NOT NULL,
             control TEXT NOT NULL CHECK(control IN ('agent', 'person', 'ended')),
             operation TEXT NOT NULL UNIQUE
         ) STRICT;
         CREATE INDEX browser_owners_by_lineage ON browser_owners(lineage, control);
         CREATE TABLE browser_closes(
             browser TEXT PRIMARY KEY,
             lineage TEXT NOT NULL,
             pane TEXT NOT NULL,
             closed_ms INTEGER NOT NULL
         ) STRICT;
         CREATE TRIGGER browser_owners_end_closed_agent
         AFTER UPDATE OF closed ON agents
         WHEN NEW.closed <> 0 AND NEW.session_id IS NOT NULL BEGIN {closed} END;
         CREATE TRIGGER browser_owners_end_rebound_agent
         AFTER UPDATE OF session_id ON agents
         WHEN OLD.session_id IS NOT NULL AND OLD.session_id IS NOT NEW.session_id
         BEGIN {old_agent} END;
         CREATE TRIGGER browser_owners_end_deleted_agent
         AFTER DELETE ON agents WHEN OLD.session_id IS NOT NULL BEGIN {old_agent} END;
         CREATE TRIGGER browser_owners_end_removed_pane
         AFTER DELETE ON panes WHEN OLD.kind IN ('chat', 'terminal') BEGIN {old_pane} END;
         CREATE TRIGGER browser_owners_end_rebound_pane
         AFTER UPDATE OF kind, resource ON panes
         WHEN OLD.kind IN ('chat', 'terminal')
             AND (NEW.kind IS NOT OLD.kind OR NEW.resource IS NOT OLD.resource)
         BEGIN {old_pane} END;",
        closed = end_unless_live("NEW.session_id"),
        old_agent = end_unless_live("OLD.session_id"),
        old_pane = end_unless_live("OLD.resource"),
    )
}

/// Removes what [`schema`] adds. The triggers belong to `agents` and
/// `panes`, so dropping the tables would leave them behind.
pub(super) const DOWNGRADE: &str = "DROP TRIGGER browser_owners_end_closed_agent;
         DROP TRIGGER browser_owners_end_rebound_agent;
         DROP TRIGGER browser_owners_end_deleted_agent;
         DROP TRIGGER browser_owners_end_removed_pane;
         DROP TRIGGER browser_owners_end_rebound_pane;
         DROP TABLE browser_closes;
         DROP TABLE browser_owners;";

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(&schema())
        .map_err(|error| error.to_string())
}

/// An agent pane's record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::host) struct Owner {
    pub(in crate::host) agent: BrowserAgent,
    pub(in crate::host) pane: CardId,
}

/// A pane an open is about to insert, and whom it records it for.
pub(in crate::host) struct Opening<'a> {
    pub(in crate::host) browser: BrowserId,
    pub(in crate::host) pane: CardId,
    pub(in crate::host) lineage: Lineage,
    pub(in crate::host) name: &'a str,
    pub(in crate::host) control: BrowserControl,
    pub(in crate::host) operation: uuid::Uuid,
    /// For a popup, the pane it came from, which must still be under
    /// `control` when the popup opens.
    pub(in crate::host) opener: Option<BrowserId>,
}

const COLUMNS: &str = "browser, pane, lineage, name, control";

/// Every agent pane whose pane is saved, in the order they opened.
pub(super) fn list(db: &Connection) -> Result<Vec<BrowserAgent>, String> {
    Ok(owners(db)?.into_iter().map(|owner| owner.agent).collect())
}

fn owners(db: &Connection) -> Result<Vec<Owner>, String> {
    db.prepare_cached(&format!(
        "SELECT {COLUMNS} FROM browser_owners
         WHERE EXISTS(SELECT 1 FROM panes WHERE panes.id = browser_owners.pane)
         ORDER BY rowid"
    ))
    .map_err(|error| error.to_string())?
    .query_map([], columns)
    .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
    .map_err(|error| error.to_string())?
    .into_iter()
    .map(owner)
    .collect()
}

fn owner_where(db: &Connection, condition: &str, value: String) -> Result<Option<Owner>, String> {
    db.prepare_cached(&format!(
        "SELECT {COLUMNS} FROM browser_owners WHERE {condition} = ?1"
    ))
    .map_err(|error| error.to_string())?
    .query_row([value], columns)
    .optional()
    .map_err(|error| error.to_string())?
    .map(owner)
    .transpose()
}

type Columns = (String, String, String, String, String);

fn columns(row: &rusqlite::Row<'_>) -> rusqlite::Result<Columns> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
    ))
}

fn owner((browser, pane, lineage, name, control): Columns) -> Result<Owner, String> {
    let unreadable =
        |what: &str, value: &str| format!("stored browser {what} `{value}` is unreadable");
    Ok(Owner {
        agent: BrowserAgent {
            browser: browser.parse().map_err(|_| unreadable("pane", &browser))?,
            lineage: lineage
                .parse()
                .map(Lineage)
                .map_err(|_| unreadable("lineage", &lineage))?,
            name,
            control: parse_control(&control)?,
        },
        pane: pane.parse().map_err(|_| unreadable("card", &pane))?,
    })
}

fn parse_control(control: &str) -> Result<BrowserControl, String> {
    match control {
        "agent" => Ok(BrowserControl::Agent),
        "person" => Ok(BrowserControl::Person),
        "ended" => Ok(BrowserControl::Ended),
        other => Err(format!("stored browser control `{other}` is unreadable")),
    }
}

/// Counts the panes of `lineage` and of every lineage that are not ended.
fn open_counts(db: &Connection, lineage: Lineage) -> Result<(usize, usize), String> {
    db.query_row(
        "SELECT count(*) FILTER (WHERE lineage = ?1), count(*) FROM browser_owners
         WHERE control <> 'ended'
           AND EXISTS(SELECT 1 FROM panes WHERE panes.id = browser_owners.pane)",
        [lineage.to_string()],
        |row| {
            Ok((
                row.get::<_, i64>(0)? as usize,
                row.get::<_, i64>(1)? as usize,
            ))
        },
    )
    .map_err(|error| error.to_string())
}

impl Registry {
    /// Every agent pane whose pane is saved, in the order they opened.
    pub(in crate::host) fn browser_owners(&self) -> Result<Vec<Owner>, String> {
        owners(&self.db)
    }

    pub(in crate::host) fn browser_owner(
        &self,
        browser: BrowserId,
    ) -> Result<Option<Owner>, String> {
        owner_where(&self.db, "browser", browser.to_string())
    }

    /// The pane an open with this `operation` recorded, if it is still open.
    pub(in crate::host) fn browser_opened_by(
        &self,
        operation: uuid::Uuid,
    ) -> Result<Option<Owner>, String> {
        owner_where(&self.db, "operation", operation.to_string())
    }

    /// Records `opening` once it fits within the limits, inside the
    /// transaction that inserts its pane.
    pub(in crate::host) fn guard_browser_open(
        db: &Connection,
        opening: &Opening<'_>,
    ) -> Result<(), EditError> {
        // Read here, in the transaction: a session that ended after the
        // open read it would otherwise leave a pane no trigger ends.
        let live = db
            .query_row(
                &format!("SELECT {}", live("?1")),
                [opening.lineage.to_string()],
                |row| row.get::<_, bool>(0),
            )
            .map_err(|error| EditError::Store(error.to_string()))?;
        if !live {
            return Err(EditError::ChangeRefused(
                "The session closed, so it opens no more browser panes".into(),
            ));
        }
        if let Some(opener) = opening.opener {
            Self::guard_browser_control(db, opener, opening.control)?;
        }
        let (lineage, all) = open_counts(db, opening.lineage)?;
        if lineage >= MAX_BROWSERS_PER_LINEAGE {
            return Err(EditError::ChangeRefused(format!(
                "This session already has {MAX_BROWSERS_PER_LINEAGE} browser panes open. Close one with `cagents browser close ID` first"
            )));
        }
        if all >= MAX_AGENT_BROWSERS {
            return Err(EditError::ChangeRefused(format!(
                "Agents already have {MAX_AGENT_BROWSERS} browser panes open. Close one with `cagents browser close ID`, or ask the person to close some"
            )));
        }
        db.prepare_cached(
            "INSERT INTO browser_owners(browser, pane, lineage, name, control, operation)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )
        .and_then(|mut statement| {
            statement.execute(params![
                opening.browser.to_string(),
                opening.pane.to_string(),
                opening.lineage.to_string(),
                opening.name,
                opening.control.label(),
                opening.operation.to_string(),
            ])
        })
        .map(drop)
        .map_err(|error| EditError::Store(error.to_string()))
    }

    /// Refuses a close unless `browser` is still under `control`, read inside
    /// the transaction that removes its pane, and keeps the pane as it
    /// closed for a while, so a retried close reports it again.
    pub(in crate::host) fn guard_browser_close(
        db: &Connection,
        closing: &BrowserPane,
    ) -> Result<(), EditError> {
        Self::guard_browser_control(db, closing.browser, closing.control)?;
        let now = crate::chat::now_ms().unwrap_or(0) as i64;
        let pane =
            serde_json::to_string(closing).map_err(|error| EditError::Store(error.to_string()))?;
        db.prepare_cached("DELETE FROM browser_closes WHERE closed_ms < ?1")
            .and_then(|mut statement| statement.execute([now - CLOSE_KEPT_MS]))
            .and_then(|_| {
                db.prepare_cached(
                    "INSERT OR REPLACE INTO browser_closes(browser, lineage, pane, closed_ms)
                     VALUES (?1, ?2, ?3, ?4)",
                )
            })
            .and_then(|mut statement| {
                statement.execute(params![
                    closing.browser.to_string(),
                    closing.lineage.to_string(),
                    pane,
                    now
                ])
            })
            .map(drop)
            .map_err(|error| EditError::Store(error.to_string()))
    }

    /// The pane as `cagents browser close` closed it, while that is kept.
    pub(in crate::host) fn browser_closed(
        &self,
        browser: BrowserId,
    ) -> Result<Option<BrowserPane>, String> {
        self.db
            .query_row(
                "SELECT pane FROM browser_closes WHERE browser = ?1",
                [browser.to_string()],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| error.to_string())?
            .map(|pane| serde_json::from_str(&pane).map_err(|error| error.to_string()))
            .transpose()
    }

    /// Refuses unless `browser` is still under `control`, read inside the
    /// transaction of the change that depends on it.
    pub(in crate::host) fn guard_browser_control(
        db: &Connection,
        browser: BrowserId,
        control: BrowserControl,
    ) -> Result<(), EditError> {
        match owner_where(db, "browser", browser.to_string())? {
            Some(owner) if owner.agent.control == control => Ok(()),
            _ => Err(EditError::RevisionConflict),
        }
    }

    /// Hands `browser` to `control` unless it ended, bumping the model's
    /// sequence. The record as it was, or `None` when there is none.
    pub(in crate::host) fn set_browser_control(
        &mut self,
        browser: BrowserId,
        control: BrowserControl,
    ) -> Result<Option<Owner>, String> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let before = owner_where(&tx, "browser", browser.to_string())?;
        if before
            .as_ref()
            .is_some_and(|owner| !matches!(owner.agent.control, BrowserControl::Ended))
            && tx
                .execute(
                    "UPDATE browser_owners SET control = ?2
                     WHERE browser = ?1 AND control NOT IN ('ended', ?2)",
                    params![browser.to_string(), control.label()],
                )
                .map_err(|error| error.to_string())?
                > 0
        {
            tx.execute(
                "UPDATE metadata SET sequence = sequence + 1 WHERE key = 0",
                [],
            )
            .map_err(|error| error.to_string())?;
        }
        tx.commit().map_err(|error| error.to_string())?;
        Ok(before)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::{
            AgentId, BrowserRestoreFidelity, BrowserSession, CardKind, ChannelId, LaunchRecipe,
            TerminalContinuity, TerminalId, TerminalSession,
        },
        workspace_model::{
            ModelEdit,
            views::{Change, Pane, Scope},
        },
    };

    fn browser_pane(browser: BrowserId) -> Pane {
        let url: url::Url = "https://example.com/".parse().unwrap();
        Pane {
            id: CardId::new(),
            title: "example.com".into(),
            user_title: None,
            pending_terminal_start: false,
            width_fraction: 0.5,
            kind: CardKind::Browser(BrowserSession {
                id: browser,
                history: vec![url.clone()],
                current_url: url,
                history_index: 0,
                scroll_x: 0.0,
                scroll_y: 0.0,
                fidelity: BrowserRestoreFidelity::UrlOnly,
            }),
            scope: None,
        }
    }

    fn registry() -> (tempfile::TempDir, Registry) {
        let directory = tempfile::tempdir().unwrap();
        let registry = Registry::at(&directory.path().join("browsers.sqlite3")).unwrap();
        (directory, registry)
    }

    fn channel(registry: &mut Registry) -> Scope {
        let id = ChannelId::new();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: "/repo".into(),
                name: "repo".into(),
                kind: crate::model::ProjectKind::Git,
            })
            .unwrap();
        registry
            .apply(&ModelEdit::CreateChannel {
                id,
                repository: "/repo".into(),
                title: "work".into(),
                title_source: crate::model::ChannelTitleSource::Manual,
                checkout: None,
            })
            .unwrap();
        Scope::Channel(id)
    }

    /// Opens a pane for `lineage` as the daemon does: the record in the
    /// guard, the pane in the edit.
    fn open(
        registry: &mut Registry,
        scope: &Scope,
        lineage: Lineage,
    ) -> Result<
        (
            BrowserId,
            CardId,
            crate::workspace_model::delta::EditEffects,
        ),
        EditError,
    > {
        let browser = BrowserId::new();
        let pane = browser_pane(browser);
        let id = pane.id;
        let operation = uuid::Uuid::new_v4();
        let edit = ModelEdit::ChangeView {
            scope: scope.clone(),
            expected_revision: registry.view_revision(scope).unwrap(),
            operation,
            change: Change::Insert { pane, before: None },
        };
        let applied = registry.apply_delta_guarded(&edit, None, None, |_, db| {
            Registry::guard_browser_open(
                db,
                &Opening {
                    browser,
                    pane: id,
                    lineage,
                    name: "Scout",
                    control: BrowserControl::Agent,
                    operation,
                    opener: None,
                },
            )
        })?;
        Ok((browser, id, applied.receipt.effects))
    }

    /// Binds a new open agent to `session`.
    fn agent(registry: &Registry, session: TerminalId) -> AgentId {
        let agent = AgentId::new();
        registry
            .db
            .execute(
                "INSERT INTO agents(id, origin, record, session_id, closed)
                 VALUES (?1, '\"user\"', '{}', ?2, 0)",
                [agent.to_string(), session.to_string()],
            )
            .unwrap();
        agent
    }

    fn close_agent(registry: &Registry, agent: AgentId) {
        registry
            .db
            .execute(
                "UPDATE agents SET closed = 1 WHERE id = ?1",
                [agent.to_string()],
            )
            .unwrap();
    }

    /// Records `session` in `lineage`, as a relaunch does.
    fn join(registry: &Registry, session: TerminalId, lineage: Lineage) {
        registry
            .db
            .execute(
                "INSERT INTO session_lineages(session_id, lineage) VALUES (?1, ?2)",
                [session.to_string(), lineage.to_string()],
            )
            .unwrap();
    }

    /// A lineage whose one session runs an open agent.
    fn live_lineage(registry: &Registry) -> Lineage {
        let session = TerminalId::new();
        agent(registry, session);
        Lineage(session)
    }

    fn terminal_pane(session: TerminalId) -> Pane {
        let recipe = LaunchRecipe {
            unset_environment: Default::default(),
            program: "/bin/sh".into(),
            arguments: Vec::new(),
            working_directory: "/repo".into(),
            environment: Default::default(),
        };
        Pane {
            id: CardId::new(),
            title: "shell".into(),
            user_title: None,
            pending_terminal_start: false,
            width_fraction: 0.5,
            kind: CardKind::Terminal(TerminalSession {
                owned_codex_listener: None,
                recovery_origin: None,
                predecessor: None,
                id: session,
                launch: recipe.clone(),
                transcript_path: None,
                resume_hint: None,
                continuity: TerminalContinuity::RelaunchAvailable {
                    recipe,
                    last_exit: None,
                },
            }),
            scope: None,
        }
    }

    fn change(registry: &mut Registry, scope: &Scope, change: Change) {
        registry
            .apply_delta_guarded(
                &ModelEdit::ChangeView {
                    scope: scope.clone(),
                    expected_revision: registry.view_revision(scope).unwrap(),
                    operation: uuid::Uuid::new_v4(),
                    change,
                },
                None,
                None,
                |_, _| Ok(()),
            )
            .unwrap();
    }

    fn control(registry: &Registry, browser: BrowserId) -> BrowserControl {
        registry
            .browser_owner(browser)
            .unwrap()
            .unwrap()
            .agent
            .control
    }

    #[test]
    fn an_open_publishes_its_owner_and_a_close_forgets_it() {
        let (_directory, mut registry) = registry();
        let scope = channel(&mut registry);
        let lineage = live_lineage(&registry);
        let (browser, pane, effects) = open(&mut registry, &scope, lineage).unwrap();
        let expected = BrowserAgent {
            browser,
            lineage,
            name: "Scout".into(),
            control: BrowserControl::Agent,
        };
        assert_eq!(effects.browser_agents, Some(vec![expected.clone()]));
        assert_eq!(list(&registry.db).unwrap(), [expected]);

        let removed = registry
            .apply_delta_guarded(
                &ModelEdit::ChangeView {
                    scope: scope.clone(),
                    expected_revision: registry.view_revision(&scope).unwrap(),
                    operation: uuid::Uuid::new_v4(),
                    change: Change::Remove { id: pane },
                },
                None,
                None,
                |_, _| Ok(()),
            )
            .unwrap();
        assert_eq!(removed.receipt.effects.browser_agents, Some(Vec::new()));
        assert_eq!(registry.browser_owner(browser).unwrap(), None);
        assert!(list(&registry.db).unwrap().is_empty());
    }

    #[test]
    fn deleting_the_channel_forgets_its_agent_panes() {
        let (_directory, mut registry) = registry();
        let scope = channel(&mut registry);
        let Scope::Channel(id) = scope else {
            unreachable!()
        };
        let lineage = live_lineage(&registry);
        let (browser, ..) = open(&mut registry, &scope, lineage).unwrap();
        let deleted = registry
            .apply_delta_guarded(&ModelEdit::DeleteChannel { id }, None, None, |_, _| Ok(()))
            .unwrap();
        assert_eq!(deleted.receipt.effects.browser_agents, Some(Vec::new()));
        assert_eq!(registry.browser_owner(browser).unwrap(), None);
    }

    #[test]
    fn each_lineage_and_every_agent_together_have_a_limit() {
        let (_directory, mut registry) = registry();
        let scope = channel(&mut registry);
        let first = live_lineage(&registry);
        for _ in 0..MAX_BROWSERS_PER_LINEAGE {
            open(&mut registry, &scope, first).unwrap();
        }
        let refused = open(&mut registry, &scope, first).unwrap_err();
        assert!(
            matches!(&refused, EditError::ChangeRefused(message) if message.contains("already has 8")),
            "{refused:?}"
        );
        // The refused open left neither a pane nor a record behind.
        assert_eq!(
            registry.browser_owners().unwrap().len(),
            MAX_BROWSERS_PER_LINEAGE
        );
        assert_eq!(
            registry
                .db
                .query_row("SELECT count(*) FROM panes", [], |row| row
                    .get::<_, usize>(0))
                .unwrap(),
            MAX_BROWSERS_PER_LINEAGE
        );
        let mut opened = MAX_BROWSERS_PER_LINEAGE;
        while opened < MAX_AGENT_BROWSERS {
            let lineage = live_lineage(&registry);
            for _ in 0..(MAX_AGENT_BROWSERS - opened).min(MAX_BROWSERS_PER_LINEAGE) {
                open(&mut registry, &scope, lineage).unwrap();
                opened += 1;
            }
        }
        let another = live_lineage(&registry);
        let refused = open(&mut registry, &scope, another).unwrap_err();
        assert!(
            matches!(&refused, EditError::ChangeRefused(message) if message.contains("already have 24")),
            "{refused:?}"
        );
        // An ended pane no longer counts.
        let ended = registry.browser_owners().unwrap()[0].agent.browser;
        registry
            .db
            .execute(
                "UPDATE browser_owners SET control = 'ended' WHERE browser = ?1",
                [ended.to_string()],
            )
            .unwrap();
        open(&mut registry, &scope, another).unwrap();
    }

    #[test]
    fn closing_the_agent_ends_its_panes_and_control_never_returns() {
        let (_directory, mut registry) = registry();
        let scope = channel(&mut registry);
        let session = TerminalId::new();
        let lineage = Lineage(session);
        let agent = agent(&registry, session);
        let (browser, ..) = open(&mut registry, &scope, lineage).unwrap();
        let (other, ..) = open(&mut registry, &scope, lineage).unwrap();
        let unrelated = live_lineage(&registry);
        let (theirs, ..) = open(&mut registry, &scope, unrelated).unwrap();
        registry.discard_execution_delta().unwrap();

        let before = registry
            .set_browser_control(browser, BrowserControl::Person)
            .unwrap()
            .unwrap();
        assert_eq!(before.agent.control, BrowserControl::Agent);
        let (_, effects) = registry.execution_delta().unwrap();
        assert_eq!(
            effects.browser_agents.unwrap()[0].control,
            BrowserControl::Person
        );

        close_agent(&registry, agent);
        let (_, effects) = registry.execution_delta().unwrap();
        let published = effects.browser_agents.unwrap();
        assert_eq!(published[0].control, BrowserControl::Ended);
        assert_eq!(published[1].browser, other);
        assert_eq!(published[1].control, BrowserControl::Ended);
        // Another lineage's pane is not the closed agent's.
        assert_eq!(published[2].browser, theirs);
        assert_eq!(published[2].control, BrowserControl::Agent);

        registry
            .set_browser_control(browser, BrowserControl::Agent)
            .unwrap();
        assert_eq!(control(&registry, browser), BrowserControl::Ended);
        let (_, effects) = registry.execution_delta().unwrap();
        assert_eq!(effects.browser_agents, None);

        // An open read before the session closed commits nothing after it.
        let error = open(&mut registry, &scope, lineage).unwrap_err();
        assert!(
            matches!(&error, EditError::ChangeRefused(message) if message.contains("session closed")),
            "{error:?}"
        );
        assert_eq!(registry.browser_owners().unwrap().len(), 3);
    }

    #[test]
    fn a_lineage_with_two_open_agents_ends_with_the_last() {
        let (_directory, mut registry) = registry();
        let scope = channel(&mut registry);
        let (first, second) = (TerminalId::new(), TerminalId::new());
        let lineage = Lineage(first);
        join(&registry, second, lineage);
        let agents = [agent(&registry, first), agent(&registry, second)];
        let (browser, ..) = open(&mut registry, &scope, lineage).unwrap();

        close_agent(&registry, agents[0]);
        assert_eq!(control(&registry, browser), BrowserControl::Agent);
        close_agent(&registry, agents[1]);
        assert_eq!(control(&registry, browser), BrowserControl::Ended);

        // A session that joins the lineage later leaves it ended.
        let third = TerminalId::new();
        join(&registry, third, lineage);
        agent(&registry, third);
        assert_eq!(control(&registry, browser), BrowserControl::Ended);
        let (reopened, ..) = open(&mut registry, &scope, lineage).unwrap();
        assert_eq!(control(&registry, reopened), BrowserControl::Agent);
    }

    #[test]
    fn a_person_started_session_ends_when_its_last_pane_closes() {
        let (_directory, mut registry) = registry();
        let scope = channel(&mut registry);
        // No agent: the session and its relaunch live while a pane shows one.
        let (session, relaunch) = (TerminalId::new(), TerminalId::new());
        let lineage = Lineage(session);
        join(&registry, relaunch, lineage);
        let (shown, relaunched) = (terminal_pane(session), terminal_pane(relaunch));
        for pane in [shown.clone(), relaunched.clone()] {
            change(&mut registry, &scope, Change::Insert { pane, before: None });
        }
        let (browser, ..) = open(&mut registry, &scope, lineage).unwrap();
        registry.discard_execution_delta().unwrap();

        change(&mut registry, &scope, Change::Remove { id: shown.id });
        assert_eq!(control(&registry, browser), BrowserControl::Agent);
        let removed = registry
            .apply_delta_guarded(
                &ModelEdit::ChangeView {
                    scope: scope.clone(),
                    expected_revision: registry.view_revision(&scope).unwrap(),
                    operation: uuid::Uuid::new_v4(),
                    change: Change::Remove { id: relaunched.id },
                },
                None,
                None,
                |_, _| Ok(()),
            )
            .unwrap();
        assert_eq!(
            removed.receipt.effects.browser_agents.unwrap()[0].control,
            BrowserControl::Ended
        );
        // Reopening the session leaves the pane ended.
        change(
            &mut registry,
            &scope,
            Change::Insert {
                pane: terminal_pane(session),
                before: None,
            },
        );
        assert_eq!(control(&registry, browser), BrowserControl::Ended);
    }

    #[test]
    fn a_retried_close_reports_the_pane_it_closed() {
        let (_directory, mut registry) = registry();
        let scope = channel(&mut registry);
        let lineage = live_lineage(&registry);
        let (browser, pane, _) = open(&mut registry, &scope, lineage).unwrap();
        let closing = BrowserPane {
            pane,
            browser,
            scope: scope.clone(),
            url: "https://example.com/".parse().unwrap(),
            title: "example.com".into(),
            control: BrowserControl::Agent,
            owner: "Scout".into(),
            lineage,
        };
        // Under another control, nothing closes and nothing is kept.
        let mut taken = closing.clone();
        taken.control = BrowserControl::Person;
        let refused = registry.apply_delta_guarded(
            &ModelEdit::ChangeView {
                scope: scope.clone(),
                expected_revision: registry.view_revision(&scope).unwrap(),
                operation: uuid::Uuid::new_v4(),
                change: Change::Remove { id: pane },
            },
            None,
            None,
            |_, db| Registry::guard_browser_close(db, &taken),
        );
        assert!(matches!(refused, Err(EditError::RevisionConflict)));
        assert_eq!(registry.browser_closed(browser).unwrap(), None);
        registry
            .apply_delta_guarded(
                &ModelEdit::ChangeView {
                    scope: scope.clone(),
                    expected_revision: registry.view_revision(&scope).unwrap(),
                    operation: uuid::Uuid::new_v4(),
                    change: Change::Remove { id: pane },
                },
                None,
                None,
                |_, db| Registry::guard_browser_close(db, &closing),
            )
            .unwrap();
        assert_eq!(registry.browser_owner(browser).unwrap(), None);
        assert_eq!(registry.browser_closed(browser).unwrap(), Some(closing));
    }
}
