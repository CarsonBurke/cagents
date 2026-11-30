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
//! Closing the agent that opened a pane ends it, by trigger, on every path
//! that closes an agent: its pane, `cagents agent close`, an automation or a
//! restart's archive. A lineage with no agent, such as a session the person
//! started, keeps its panes until they close them.

use rusqlite::{Connection, OptionalExtension, Transaction, params};

use super::{EditError, Registry};
use crate::{
    agent_execution::Lineage,
    browser_agent::{BrowserAgent, BrowserControl, MAX_AGENT_BROWSERS, MAX_BROWSERS_PER_LINEAGE},
    model::{AgentId, BrowserId, CardId},
};

pub(super) const SCHEMA: &str = "CREATE TABLE browser_owners(
             browser TEXT PRIMARY KEY,
             pane TEXT NOT NULL UNIQUE
                 REFERENCES panes(id) ON DELETE CASCADE DEFERRABLE INITIALLY DEFERRED,
             lineage TEXT NOT NULL,
             agent TEXT,
             name TEXT NOT NULL,
             control TEXT NOT NULL CHECK(control IN ('agent', 'person', 'ended')),
             operation TEXT NOT NULL UNIQUE
         ) STRICT;
         CREATE INDEX browser_owners_by_lineage ON browser_owners(lineage);
         CREATE INDEX browser_owners_by_agent ON browser_owners(agent);
         CREATE TRIGGER browser_owners_end_closed_agent
         AFTER UPDATE OF closed ON agents WHEN NEW.closed <> 0 BEGIN
             UPDATE browser_owners SET control = 'ended'
             WHERE agent = NEW.id AND control <> 'ended';
         END;
         CREATE TRIGGER browser_owners_end_deleted_agent AFTER DELETE ON agents BEGIN
             UPDATE browser_owners SET control = 'ended'
             WHERE agent = OLD.id AND control <> 'ended';
         END;";

/// Removes what [`SCHEMA`] adds. The triggers belong to `agents`, so dropping
/// the table would leave them behind.
pub(super) const DOWNGRADE: &str = "DROP TRIGGER browser_owners_end_closed_agent;
         DROP TRIGGER browser_owners_end_deleted_agent;
         DROP TABLE browser_owners;";

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(SCHEMA).map_err(|error| error.to_string())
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
    /// The open agent of `lineage`, whose closing ends the pane.
    pub(in crate::host) agent: Option<AgentId>,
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
        // Read again here: an agent that closed after the open read it would
        // otherwise leave a pane its trigger never ends.
        if let Some(agent) = opening.agent {
            let open = db
                .query_row(
                    "SELECT closed = 0 FROM agents WHERE id = ?1",
                    [agent.to_string()],
                    |row| row.get::<_, bool>(0),
                )
                .optional()
                .map_err(|error| EditError::Store(error.to_string()))?;
            if open != Some(true) {
                return Err(EditError::ChangeRefused(
                    "The agent closed, so it opens no more browser panes".into(),
                ));
            }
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
            "INSERT INTO browser_owners(browser, pane, lineage, agent, name, control, operation)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )
        .and_then(|mut statement| {
            statement.execute(params![
                opening.browser.to_string(),
                opening.pane.to_string(),
                opening.lineage.to_string(),
                opening.agent.map(|agent| agent.to_string()),
                opening.name,
                opening.control.label(),
                opening.operation.to_string(),
            ])
        })
        .map(drop)
        .map_err(|error| EditError::Store(error.to_string()))
    }

    /// Refuses a close unless `browser` is still under `control`, read inside
    /// the transaction that removes its pane.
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
        model::{BrowserRestoreFidelity, BrowserSession, CardKind, ChannelId, TerminalId},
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
        agent: Option<AgentId>,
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
                    agent,
                    name: "Scout",
                    control: BrowserControl::Agent,
                    operation,
                    opener: None,
                },
            )
        })?;
        Ok((browser, id, applied.receipt.effects))
    }

    #[test]
    fn an_open_publishes_its_owner_and_a_close_forgets_it() {
        let (_directory, mut registry) = registry();
        let scope = channel(&mut registry);
        let lineage = Lineage(TerminalId::new());
        let (browser, pane, effects) = open(&mut registry, &scope, lineage, None).unwrap();
        let expected = BrowserAgent {
            browser,
            lineage,
            name: "Scout".into(),
            control: BrowserControl::Agent,
        };
        assert_eq!(effects.browser_agents, Some(vec![expected.clone()]));
        assert_eq!(registry.model().unwrap().browser_agents, [expected]);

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
        assert!(registry.model().unwrap().browser_agents.is_empty());
    }

    #[test]
    fn deleting_the_channel_forgets_its_agent_panes() {
        let (_directory, mut registry) = registry();
        let scope = channel(&mut registry);
        let Scope::Channel(id) = scope else {
            unreachable!()
        };
        let (browser, ..) = open(&mut registry, &scope, Lineage(TerminalId::new()), None).unwrap();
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
        let first = Lineage(TerminalId::new());
        for _ in 0..MAX_BROWSERS_PER_LINEAGE {
            open(&mut registry, &scope, first, None).unwrap();
        }
        let refused = open(&mut registry, &scope, first, None).unwrap_err();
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
            registry.model().unwrap().views[0].panes.len(),
            MAX_BROWSERS_PER_LINEAGE
        );
        let mut opened = MAX_BROWSERS_PER_LINEAGE;
        while opened < MAX_AGENT_BROWSERS {
            let lineage = Lineage(TerminalId::new());
            for _ in 0..(MAX_AGENT_BROWSERS - opened).min(MAX_BROWSERS_PER_LINEAGE) {
                open(&mut registry, &scope, lineage, None).unwrap();
                opened += 1;
            }
        }
        let refused = open(&mut registry, &scope, Lineage(TerminalId::new()), None).unwrap_err();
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
        open(&mut registry, &scope, Lineage(TerminalId::new()), None).unwrap();
    }

    #[test]
    fn closing_the_agent_ends_its_panes_and_control_never_returns() {
        let (_directory, mut registry) = registry();
        let scope = channel(&mut registry);
        let lineage = Lineage(TerminalId::new());
        let agent = AgentId::new();
        registry
            .db
            .execute(
                "INSERT INTO agents(id, origin, record, session_id, closed)
                 VALUES (?1, '\"user\"', '{}', NULL, 0)",
                [agent.to_string()],
            )
            .unwrap();
        let (browser, ..) = open(&mut registry, &scope, lineage, Some(agent)).unwrap();
        let (other, ..) = open(&mut registry, &scope, lineage, None).unwrap();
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

        registry
            .db
            .execute(
                "UPDATE agents SET closed = 1 WHERE id = ?1",
                [agent.to_string()],
            )
            .unwrap();
        let (_, effects) = registry.execution_delta().unwrap();
        let published = effects.browser_agents.unwrap();
        assert_eq!(published[0].control, BrowserControl::Ended);
        // A pane recorded with no agent is not the closed agent's.
        assert_eq!(published[1].browser, other);
        assert_eq!(published[1].control, BrowserControl::Agent);

        registry
            .set_browser_control(browser, BrowserControl::Agent)
            .unwrap();
        assert_eq!(
            registry
                .browser_owner(browser)
                .unwrap()
                .unwrap()
                .agent
                .control,
            BrowserControl::Ended
        );
        let (_, effects) = registry.execution_delta().unwrap();
        assert_eq!(effects.browser_agents, None);

        // An open read before the agent closed commits nothing after it.
        let error = open(&mut registry, &scope, lineage, Some(agent)).unwrap_err();
        assert!(
            matches!(&error, EditError::ChangeRefused(message) if message.contains("agent closed")),
            "{error:?}"
        );
        assert_eq!(registry.browser_owners().unwrap().len(), 2);
    }
}
