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
        refusals,
    },
    model::{BrowserId, CardId, CardKind},
    workspace_model::views::Pane,
};

/// How long a pane `cagents browser close` closed is kept for a retry.
const CLOSE_KEPT_MS: i64 = 10 * 60 * 1000;

/// Whether a session of the lineage `lineage` names still lives: an open
/// agent is bound to one of its sessions, or a saved pane shows one that no
/// agent is bound to. A session bound only to closed agents has ended, even
/// while a pane still shows it.
///
/// A terminal pane relaunched after its session exited shows its successor
/// before that starts and joins the lineage, so a pane whose session has no
/// lineage yet and that descends from a member keeps the lineage live too.
fn live(lineage: &str, agents: &str) -> String {
    let members = format!(
        "SELECT {lineage} UNION SELECT session_id FROM session_lineages WHERE lineage = {lineage}"
    );
    format!(
        "(EXISTS(SELECT 1 FROM {agents} session_id IN ({members}))
          OR EXISTS(SELECT 1 FROM panes WHERE kind IN ('chat', 'terminal')
              AND NOT EXISTS(SELECT 1 FROM agents WHERE agents.session_id = panes.resource)
              AND (resource IN ({members})
                  OR (kind = 'terminal'
                      AND NOT EXISTS(SELECT 1 FROM session_lineages
                          WHERE session_lineages.session_id = panes.resource)
                      AND ({predecessor} IN ({members})
                          OR {origin} IN ({members}))))))",
        predecessor = descriptor_field("descriptor", "predecessor"),
        origin = descriptor_field("descriptor", "recovery_origin"),
    )
}

/// The `field` of the pane descriptor `descriptor`, an SQL expression, or
/// NULL when the descriptor is damaged, which would otherwise abort the
/// statement.
fn descriptor_field(descriptor: &str, field: &str) -> String {
    format!("(CASE WHEN json_valid({descriptor}) THEN json_extract({descriptor}, '$.{field}') END)")
}

/// Ends the panes of the lineage a terminal pane, whose descriptor is
/// `descriptor`, was relaunched from, unless a session of it still lives.
/// Before the relaunch starts, its own ID names no lineage.
fn end_relaunched_from(descriptor: &str, agents: &str) -> String {
    format!(
        "{}{}",
        end_unless_live(&descriptor_field(descriptor, "predecessor"), agents),
        end_unless_live(&descriptor_field(descriptor, "recovery_origin"), agents),
    )
}

/// Ends the panes of the lineage of `session`, an SQL expression for a
/// session ID, unless a session of that lineage still lives.
fn end_unless_live(session: &str, agents: &str) -> String {
    format!(
        "UPDATE browser_owners SET control = 'ended'
         WHERE lineage = COALESCE(
                 (SELECT lineage FROM session_lineages WHERE session_id = {session}), {session})
           AND control <> 'ended'
           AND NOT {};",
        live("browser_owners.lineage", agents)
    )
}

/// Ends the panes of the lineage the terminal pane showing `session`, an SQL
/// expression, was relaunched from, unless a session of it still lives: a
/// relaunch that starts a lineage of its own leaves the one it came from.
fn end_left_by(session: &str, agents: &str) -> String {
    let field = |name| {
        format!(
            "(SELECT {} FROM panes WHERE kind = 'terminal' AND resource = {session})",
            descriptor_field("descriptor", name)
        )
    };
    format!(
        "{}{}",
        end_unless_live(&field("predecessor"), agents),
        end_unless_live(&field("recovery_origin"), agents)
    )
}

/// Now, in milliseconds since the epoch, as SQL.
const NOW_MS: &str = "CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER)";

/// The tables, and the triggers that keep them true: one ends a lineage's
/// panes on each change that may leave it with no live session, one forgets
/// a record whose pane stops showing its browser, and one keeps who closed
/// a pane for [`CLOSE_KEPT_MS`].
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
             closer TEXT NOT NULL CHECK(closer IN ('agent', 'person')),
             pane TEXT,
             closed_ms INTEGER NOT NULL
         ) STRICT;
         CREATE TRIGGER browser_owners_keep_close
         AFTER DELETE ON browser_owners BEGIN
             DELETE FROM browser_closes WHERE closed_ms < {now} - {kept};
             INSERT OR IGNORE INTO browser_closes(browser, lineage, closer, pane, closed_ms)
             VALUES (OLD.browser, OLD.lineage, 'person', NULL, {now});
         END;
         {end_triggers}
         CREATE TRIGGER browser_owners_forget_rebound_browser
         AFTER UPDATE OF kind, resource ON panes
         WHEN OLD.kind = 'browser'
             AND (NEW.kind IS NOT OLD.kind OR NEW.resource IS NOT OLD.resource)
         BEGIN DELETE FROM browser_owners WHERE pane = OLD.id; END;",
        end_triggers = end_triggers(LEGACY_AGENTS),
        now = NOW_MS,
        kept = CLOSE_KEPT_MS,
    )
}

const LEGACY_AGENTS: &str = "agents WHERE closed = 0 AND";
const LIVE_AGENTS: &str = "live_agents WHERE";

fn end_triggers(agents: &str) -> String {
    format!(
        "CREATE TRIGGER browser_owners_end_closed_agent
         AFTER UPDATE OF closed ON agents
         WHEN NEW.closed <> 0 AND NEW.session_id IS NOT NULL BEGIN {closed} END;
         CREATE TRIGGER browser_owners_end_rebound_agent
         AFTER UPDATE OF session_id ON agents
         WHEN OLD.session_id IS NOT NULL AND OLD.session_id IS NOT NEW.session_id
         BEGIN {old_agent} END;
         CREATE TRIGGER browser_owners_end_deleted_agent
         AFTER DELETE ON agents WHEN OLD.session_id IS NOT NULL BEGIN {old_agent} END;
         CREATE TRIGGER browser_owners_end_removed_pane
         AFTER DELETE ON panes WHEN OLD.kind IN ('chat', 'terminal')
         BEGIN {old_pane}{old_relaunch} END;
         CREATE TRIGGER browser_owners_end_rebound_pane
         AFTER UPDATE OF kind, resource ON panes
         WHEN OLD.kind IN ('chat', 'terminal')
             AND (NEW.kind IS NOT OLD.kind OR NEW.resource IS NOT OLD.resource)
         BEGIN {old_pane}{old_relaunch} END;
         CREATE TRIGGER browser_owners_end_left_lineage
         AFTER INSERT ON session_lineages BEGIN {joined} END;
",
        closed = end_unless_live("NEW.session_id", agents),
        old_agent = end_unless_live("OLD.session_id", agents),
        old_pane = end_unless_live("OLD.resource", agents),
        old_relaunch = end_relaunched_from("OLD.descriptor", agents),
        joined = end_left_by("NEW.session_id", agents),
    )
}

const DROP_END_TRIGGERS: &str = "DROP TRIGGER browser_owners_end_closed_agent;
         DROP TRIGGER browser_owners_end_rebound_agent;
         DROP TRIGGER browser_owners_end_deleted_agent;
         DROP TRIGGER browser_owners_end_removed_pane;
         DROP TRIGGER browser_owners_end_rebound_pane;
         DROP TRIGGER browser_owners_end_left_lineage;";

/// Removes what [`schema`] adds, including triggers on other tables.
pub(super) fn downgrade(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(&format!(
        "{DROP_END_TRIGGERS}
         DROP TRIGGER browser_owners_forget_rebound_browser;
         DROP TABLE browser_closes;
         DROP TABLE browser_owners;"
    ))
    .map_err(|error| error.to_string())
}

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(&schema())
        .map_err(|error| error.to_string())
}

pub(super) fn migrate_live_agents(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(&format!(
        "{DROP_END_TRIGGERS} {}
         CREATE TRIGGER browser_owners_end_archived_agent
         AFTER UPDATE OF workspace_visible ON agents
         WHEN NEW.workspace_visible = 0 AND NEW.session_id IS NOT NULL
         BEGIN {} END;
         UPDATE browser_owners SET control='ended'
         WHERE control<>'ended' AND NOT {};",
        end_triggers(LIVE_AGENTS),
        end_unless_live("NEW.session_id", LIVE_AGENTS),
        live("browser_owners.lineage", LIVE_AGENTS)
    ))
    .map_err(|error| error.to_string())
}

pub(super) fn downgrade_live_agents(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(&format!(
        "DROP TRIGGER browser_owners_end_archived_agent;
         {DROP_END_TRIGGERS} {}",
        end_triggers(LEGACY_AGENTS)
    ))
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

/// Who closed a pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::host) enum Closer {
    /// An agent, with `cagents browser close`.
    Agent,
    /// The person, from a window, by closing its channel or project, or
    /// with `cagents browser close`. A pane that stopped showing its browser
    /// by any other path, which windows cannot send, counts as theirs too.
    Person,
}

impl Closer {
    fn label(self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::Person => "person",
        }
    }
}

/// An agent pane closed in the last [`CLOSE_KEPT_MS`].
#[derive(Clone, Debug, PartialEq)]
pub(in crate::host) struct Closed {
    pub(in crate::host) lineage: Lineage,
    pub(in crate::host) closer: Closer,
    /// The pane as `cagents browser close` closed it; a window's close keeps
    /// none.
    pub(in crate::host) pane: Option<BrowserPane>,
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

/// The panes that are not ended: those of one lineage, which of them the
/// person took over, and those of every lineage.
struct OpenCounts {
    lineage: usize,
    taken: usize,
    all: usize,
}

fn open_counts(db: &Connection, lineage: Lineage) -> Result<OpenCounts, String> {
    db.query_row(
        "SELECT count(*) FILTER (WHERE lineage = ?1),
                count(*) FILTER (WHERE lineage = ?1 AND control = 'person'),
                count(*)
         FROM browser_owners
         WHERE control <> 'ended'
           AND EXISTS(SELECT 1 FROM panes WHERE panes.id = browser_owners.pane)",
        [lineage.to_string()],
        |row| {
            Ok(OpenCounts {
                lineage: row.get::<_, i64>(0)? as usize,
                taken: row.get::<_, i64>(1)? as usize,
                all: row.get::<_, i64>(2)? as usize,
            })
        },
    )
    .map_err(|error| error.to_string())
}

/// Why `counts` leave no room for another pane of the lineage, if they do.
fn limit_refusal(counts: &OpenCounts) -> Option<String> {
    let limit = refusals::LIMIT;
    if counts.lineage >= MAX_BROWSERS_PER_LINEAGE {
        let next = match (counts.taken, counts.lineage - counts.taken) {
            (0, _) => "Close one with `cagents browser close ID` first".to_owned(),
            (_, 0) => "The person took them all over; ask the person to close one".to_owned(),
            (taken, _) => format!(
                "Close one with `cagents browser close ID`, or ask the person to close one of the {taken} they took over"
            ),
        };
        return Some(format!(
            "{limit}this session already has {MAX_BROWSERS_PER_LINEAGE} browser panes open. {next}"
        ));
    }
    (counts.all >= MAX_AGENT_BROWSERS).then(|| {
        format!(
            "{limit}agents already have {MAX_AGENT_BROWSERS} browser panes open. Close one of yours with `cagents browser close ID`, or ask the person to close some"
        )
    })
}

/// Why updating a pane to `next` is refused, if it is: a pane an agent
/// opened keeps showing that browser, since its record names it. Navigating,
/// renaming or resizing it changes neither.
pub(super) fn refused_update(db: &Connection, next: &Pane) -> Result<Option<String>, String> {
    let Some(browser) = db
        .prepare_cached("SELECT browser FROM browser_owners WHERE pane = ?1")
        .and_then(|mut statement| {
            statement
                .query_row([next.id.to_string()], |row| row.get::<_, String>(0))
                .optional()
        })
        .map_err(|error| error.to_string())?
    else {
        return Ok(None);
    };
    Ok(
        (!matches!(&next.kind, CardKind::Browser(next) if next.id.to_string() == browser))
            .then(|| {
                format!(
                    "Browser pane {browser} was opened by an agent and keeps showing its page; open another pane instead"
                )
            }),
    )
}

impl Registry {
    /// Every agent pane whose pane is saved, in the order they opened.
    pub(in crate::host) fn browser_owners(&self) -> Result<Vec<Owner>, String> {
        owners(&self.db)
    }

    /// Whether a session of `lineage` still lives, as [`live`] reads it.
    pub(in crate::host) fn lineage_live(&self, lineage: Lineage) -> Result<bool, String> {
        self.db
            .query_row(
                &format!("SELECT {}", live("?1", LIVE_AGENTS)),
                params![lineage.to_string()],
                |row| row.get(0),
            )
            .map_err(|error| format!("read whether a session lives: {error}"))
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
                &format!("SELECT {}", live("?1", LIVE_AGENTS)),
                [opening.lineage.to_string()],
                |row| row.get::<_, bool>(0),
            )
            .map_err(|error| EditError::Store(error.to_string()))?;
        if !live {
            return Err(EditError::ChangeRefused(refusals::SESSION_CLOSED.into()));
        }
        if let Some(opener) = opening.opener {
            Self::guard_browser_control(db, opener, opening.control)?;
        }
        if let Some(refusal) = limit_refusal(&open_counts(db, opening.lineage)?) {
            return Err(EditError::ChangeRefused(refusal));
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
    /// closed, and who closed it, for [`CLOSE_KEPT_MS`], so a retried close
    /// reports it again.
    pub(in crate::host) fn guard_browser_close(
        db: &Connection,
        closing: &BrowserPane,
        closer: Closer,
    ) -> Result<(), EditError> {
        Self::guard_browser_control(db, closing.browser, closing.control)?;
        let pane =
            serde_json::to_string(closing).map_err(|error| EditError::Store(error.to_string()))?;
        // Replaces the row the removal's trigger keeps, whichever runs first.
        db.prepare_cached(&format!(
            "INSERT OR REPLACE INTO browser_closes(browser, lineage, closer, pane, closed_ms)
             VALUES (?1, ?2, ?3, ?4, {NOW_MS})"
        ))
        .and_then(|mut statement| {
            statement.execute(params![
                closing.browser.to_string(),
                closing.lineage.to_string(),
                closer.label(),
                pane,
            ])
        })
        .map(drop)
        .map_err(|error| EditError::Store(error.to_string()))
    }

    /// How a pane closed in the last [`CLOSE_KEPT_MS`], if it did.
    pub(in crate::host) fn browser_closed(
        &self,
        browser: BrowserId,
    ) -> Result<Option<Closed>, String> {
        let Some((lineage, closer, pane)) = self
            .db
            .query_row(
                &format!(
                    "SELECT lineage, closer, pane FROM browser_closes
                     WHERE browser = ?1 AND closed_ms >= {NOW_MS} - {CLOSE_KEPT_MS}"
                ),
                [browser.to_string()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(|error| error.to_string())?
        else {
            return Ok(None);
        };
        Ok(Some(Closed {
            lineage: lineage
                .parse()
                .map(Lineage)
                .map_err(|_| format!("stored browser lineage `{lineage}` is unreadable"))?,
            closer: match closer.as_str() {
                "agent" => Closer::Agent,
                "person" => Closer::Person,
                other => return Err(format!("stored browser closer `{other}` is unreadable")),
            },
            pane: pane
                .map(|pane| serde_json::from_str(&pane).map_err(|error| error.to_string()))
                .transpose()?,
        }))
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
            agent_title: None,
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
            agent_title: None,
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
    fn archiving_an_automation_ends_its_browser_lineage() {
        let (_directory, mut registry) = registry();
        let scope = channel(&mut registry);
        let session = TerminalId::new();
        let lineage = Lineage(session);
        let agent = agent(&registry, session);
        let (browser, ..) = open(&mut registry, &scope, lineage).unwrap();
        super::super::execution::set_workspace_agent_visible(&registry.db, agent, false).unwrap();

        assert!(!registry.lineage_live(lineage).unwrap());
        assert_eq!(control(&registry, browser), BrowserControl::Ended);
        assert!(open(&mut registry, &scope, lineage).is_err());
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
            |_, db| Registry::guard_browser_close(db, &taken, Closer::Agent),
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
                |_, db| Registry::guard_browser_close(db, &closing, Closer::Agent),
            )
            .unwrap();
        assert_eq!(registry.browser_owner(browser).unwrap(), None);
        assert_eq!(
            registry.browser_closed(browser).unwrap(),
            Some(Closed {
                lineage,
                closer: Closer::Agent,
                pane: Some(closing),
            })
        );

        // A window's close keeps who closed it, but not the pane.
        let (by_window, pane, _) = open(&mut registry, &scope, lineage).unwrap();
        change(&mut registry, &scope, Change::Remove { id: pane });
        assert_eq!(
            registry.browser_closed(by_window).unwrap(),
            Some(Closed {
                lineage,
                closer: Closer::Person,
                pane: None,
            })
        );

        // Ten minutes later neither is kept, and the next close prunes them.
        registry
            .db
            .execute(
                "UPDATE browser_closes SET closed_ms = closed_ms - ?1 - 1000",
                [CLOSE_KEPT_MS],
            )
            .unwrap();
        assert_eq!(registry.browser_closed(browser).unwrap(), None);
        assert_eq!(registry.browser_closed(by_window).unwrap(), None);
        let (_, pane, _) = open(&mut registry, &scope, lineage).unwrap();
        change(&mut registry, &scope, Change::Remove { id: pane });
        assert_eq!(
            registry
                .db
                .query_row("SELECT count(*) FROM browser_closes", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    /// A window cannot turn an agent's pane into another pane: the update is
    /// refused, and a change of its browser by any other path forgets the
    /// record rather than leave it naming a browser no pane shows.
    #[test]
    fn an_agent_pane_keeps_its_browser() {
        let (_directory, mut registry) = registry();
        let scope = channel(&mut registry);
        // A session the person started, so the model has no stand-in agent.
        let session = terminal_pane(TerminalId::new());
        let CardKind::Terminal(terminal) = &session.kind else {
            unreachable!()
        };
        let lineage = Lineage(terminal.id);
        change(
            &mut registry,
            &scope,
            Change::Insert {
                pane: session,
                before: None,
            },
        );
        let (browser, id, _) = open(&mut registry, &scope, lineage).unwrap();
        let shown = registry.model().unwrap().views[0]
            .panes
            .iter()
            .find(|pane| pane.id == id)
            .unwrap()
            .clone();
        let update = |registry: &mut Registry, before: &Pane, next: Pane| {
            registry.apply_delta_guarded(
                &ModelEdit::ChangeView {
                    scope: scope.clone(),
                    expected_revision: registry.view_revision(&scope).unwrap(),
                    operation: uuid::Uuid::new_v4(),
                    change: Change::Update {
                        before: before.clone(),
                        pane: next,
                    },
                },
                None,
                None,
                |_, _| Ok(()),
            )
        };
        // Navigating and renaming are updates like any other.
        let mut navigated = shown.clone();
        let CardKind::Browser(session) = &mut navigated.kind else {
            unreachable!()
        };
        session.current_url = "https://example.org/next".parse().unwrap();
        session.history.push(session.current_url.clone());
        session.history_index = 1;
        navigated.title = "Next".into();
        update(&mut registry, &shown, navigated.clone()).unwrap();

        let mut another = browser_pane(BrowserId::new());
        another.id = id;
        let mut terminal = terminal_pane(TerminalId::new());
        terminal.id = id;
        for next in [another, terminal] {
            let refused = update(&mut registry, &navigated, next).unwrap_err();
            assert!(
                matches!(&refused, EditError::ChangeRefused(message) if message.contains("opened by an agent")),
                "{refused:?}"
            );
        }
        assert_eq!(control(&registry, browser), BrowserControl::Agent);

        registry
            .db
            .execute(
                "UPDATE panes SET resource = ?2 WHERE id = ?1",
                [id.to_string(), BrowserId::new().to_string()],
            )
            .unwrap();
        assert_eq!(registry.browser_owner(browser).unwrap(), None);
    }

    /// A relaunched terminal pane shows its successor before that starts and
    /// joins the lineage; the lineage stays live meanwhile. A successor that
    /// starts a lineage of its own leaves the earlier one with no session.
    #[test]
    fn a_relaunch_keeps_its_lineage_live_until_it_starts() {
        let (_directory, mut registry) = registry();
        let scope = channel(&mut registry);
        let session = TerminalId::new();
        let lineage = Lineage(session);
        let shown = terminal_pane(session);
        change(
            &mut registry,
            &scope,
            Change::Insert {
                pane: shown.clone(),
                before: None,
            },
        );
        let (browser, ..) = open(&mut registry, &scope, lineage).unwrap();

        let relaunch = |predecessor: TerminalId| {
            let mut next = terminal_pane(TerminalId::new());
            next.id = shown.id;
            let CardKind::Terminal(terminal) = &mut next.kind else {
                unreachable!()
            };
            terminal.recovery_origin = Some(session);
            terminal.predecessor = Some(predecessor);
            let id = terminal.id;
            (next, id)
        };
        let (next, first) = relaunch(session);
        registry
            .db
            .execute(
                "UPDATE panes SET resource = ?2, descriptor = ?3 WHERE id = ?1",
                [
                    shown.id.to_string(),
                    first.to_string(),
                    serde_json::to_string(&next.kind).unwrap(),
                ],
            )
            .unwrap();
        assert_eq!(control(&registry, browser), BrowserControl::Agent);
        // It starts in the lineage.
        join(&registry, first, lineage);
        assert_eq!(control(&registry, browser), BrowserControl::Agent);

        // A relaunch that never started passes the chain's root on.
        let (next, second) = relaunch(TerminalId::new());
        registry
            .db
            .execute(
                "UPDATE panes SET resource = ?2, descriptor = ?3 WHERE id = ?1",
                [
                    shown.id.to_string(),
                    second.to_string(),
                    serde_json::to_string(&next.kind).unwrap(),
                ],
            )
            .unwrap();
        assert_eq!(control(&registry, browser), BrowserControl::Agent);
        // It starts a lineage of its own, as a rival would.
        join(&registry, second, Lineage(second));
        assert_eq!(control(&registry, browser), BrowserControl::Ended);
    }

    /// Closing a relaunched pane before the relaunch starts leaves its
    /// lineage with no session, as closing the session's pane would.
    #[test]
    fn closing_a_relaunch_before_it_starts_ends_the_lineage() {
        let (_directory, mut registry) = registry();
        let scope = channel(&mut registry);
        let session = TerminalId::new();
        let lineage = Lineage(session);
        let shown = terminal_pane(session);
        change(
            &mut registry,
            &scope,
            Change::Insert {
                pane: shown.clone(),
                before: None,
            },
        );
        let (browser, ..) = open(&mut registry, &scope, lineage).unwrap();
        let mut next = terminal_pane(TerminalId::new());
        let CardKind::Terminal(terminal) = &mut next.kind else {
            unreachable!()
        };
        terminal.recovery_origin = Some(session);
        terminal.predecessor = Some(session);
        registry
            .db
            .execute(
                "UPDATE panes SET resource = ?2, descriptor = ?3 WHERE id = ?1",
                [
                    shown.id.to_string(),
                    terminal.id.to_string(),
                    serde_json::to_string(&next.kind).unwrap(),
                ],
            )
            .unwrap();
        assert_eq!(control(&registry, browser), BrowserControl::Agent);
        change(&mut registry, &scope, Change::Remove { id: shown.id });
        assert_eq!(control(&registry, browser), BrowserControl::Ended);
    }

    /// The limit names what frees a pane: the agent's own close, or the
    /// person's of the panes they took over.
    #[test]
    fn the_limit_says_who_can_free_a_pane() {
        let (_directory, mut registry) = registry();
        let scope = channel(&mut registry);
        let lineage = live_lineage(&registry);
        let opened = (0..MAX_BROWSERS_PER_LINEAGE)
            .map(|_| open(&mut registry, &scope, lineage).unwrap().0)
            .collect::<Vec<_>>();
        let refusal = |registry: &mut Registry| match open(registry, &scope, lineage) {
            Err(EditError::ChangeRefused(message)) => message,
            other => panic!("{other:?}"),
        };
        let message = refusal(&mut registry);
        assert!(message.starts_with(refusals::LIMIT), "{message}");
        assert!(message.ends_with("Close one with `cagents browser close ID` first"));
        registry
            .set_browser_control(opened[0], BrowserControl::Person)
            .unwrap();
        assert!(
            refusal(&mut registry)
                .ends_with("or ask the person to close one of the 1 they took over")
        );
        for browser in &opened[1..] {
            registry
                .set_browser_control(*browser, BrowserControl::Person)
                .unwrap();
        }
        assert!(refusal(&mut registry).ends_with("ask the person to close one"));
    }

    /// Schema 39 adds the records to a populated schema 38 store, empty, so
    /// its browser panes are the person's, and conversion back drops them
    /// and their triggers and keeps the panes.
    #[test]
    fn a_populated_schema_38_store_gains_empty_records() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("browsers.sqlite3");
        let mut registry = Registry::at(&path).unwrap();
        let scope = channel(&mut registry);
        let session = terminal_pane(TerminalId::new());
        let CardKind::Terminal(terminal) = &session.kind else {
            unreachable!()
        };
        let lineage = Lineage(terminal.id);
        change(
            &mut registry,
            &scope,
            Change::Insert {
                pane: session.clone(),
                before: None,
            },
        );
        let (browser, pane, _) = open(&mut registry, &scope, lineage).unwrap();
        let model = registry.model().unwrap();
        drop(registry);

        assert_eq!(
            super::super::schema::downgrade(&path, 38).unwrap(),
            Some(super::super::SCHEMA_VERSION)
        );
        let db = Connection::open(&path).unwrap();
        let left: Vec<String> = db
            .prepare("SELECT name FROM sqlite_schema WHERE name GLOB 'browser_*'")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(left.is_empty(), "{left:?}");
        // An older daemon removes the session's pane without a trigger.
        db.execute("DELETE FROM panes WHERE id = ?1", [session.id.to_string()])
            .unwrap();
        drop(db);

        let mut registry = Registry::at(&path).unwrap();
        assert_eq!(registry.browser_owner(browser).unwrap(), None);
        let views = registry.model().unwrap().views;
        assert_eq!(views[0].panes.len(), 1);
        assert_eq!(views[0].panes[0].id, pane);
        assert_eq!(views[0].panes[0], model.views[0].panes[1]);
        // The upgraded store records new panes and ends them as before.
        change(
            &mut registry,
            &scope,
            Change::Insert {
                pane: session.clone(),
                before: None,
            },
        );
        let (reopened, ..) = open(&mut registry, &scope, lineage).unwrap();
        assert_eq!(control(&registry, reopened), BrowserControl::Agent);
        change(&mut registry, &scope, Change::Remove { id: session.id });
        assert_eq!(control(&registry, reopened), BrowserControl::Ended);
    }
}
