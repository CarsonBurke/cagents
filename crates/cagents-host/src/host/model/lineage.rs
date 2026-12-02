//! Which sessions succeed one another. A relaunched or recovered session gets
//! a new ID; recording it in its predecessor's lineage keeps what that session
//! owned. Rows are written before their session starts and never change.

use super::Registry;
use crate::{
    agent_execution::{Agent, HostedSession, Lineage, Origin},
    model::TerminalId,
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use std::collections::BTreeMap;

pub(super) fn lineage_recorded_in(db: &Connection, id: TerminalId) -> Result<bool, String> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM session_lineages WHERE session_id = ?1 OR lineage = ?1)",
        [id.to_string()],
        |row| row.get(0),
    )
    .map_err(|error| error.to_string())
}

/// Keep a session's channel after its pane is removed or rebound to a successor.
/// The authoritative pane writer records moves in the same transaction; reads
/// and ambiguous/missing membership never erase that history.
pub(super) fn migrate_channels(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(
        "CREATE TABLE session_channels(
             session TEXT PRIMARY KEY,
             channel TEXT NOT NULL REFERENCES channels(id) ON DELETE CASCADE
         ) STRICT;
         INSERT INTO session_channels(session, channel)
             SELECT p.resource, s.channel FROM panes p JOIN view_scopes s ON s.id=p.scope
             WHERE p.kind IN ('chat','terminal') AND s.channel IS NOT NULL
             ORDER BY s.revision, p.id
             ON CONFLICT(session) DO UPDATE SET channel=excluded.channel;
         CREATE TRIGGER session_channel_insert AFTER INSERT ON panes
             WHEN NEW.kind IN ('chat','terminal')
             AND (SELECT channel FROM view_scopes WHERE id=NEW.scope) IS NOT NULL
         BEGIN
             INSERT INTO session_channels(session,channel)
                 SELECT NEW.resource,channel FROM view_scopes WHERE id=NEW.scope
                 ON CONFLICT(session) DO UPDATE SET channel=excluded.channel;
         END;
         CREATE TRIGGER session_channel_move AFTER UPDATE OF scope,resource,kind ON panes
             WHEN NEW.kind IN ('chat','terminal')
             AND (SELECT channel FROM view_scopes WHERE id=NEW.scope) IS NOT NULL
         BEGIN
             INSERT INTO session_channels(session,channel)
                 SELECT NEW.resource,channel FROM view_scopes WHERE id=NEW.scope
                 ON CONFLICT(session) DO UPDATE SET channel=excluded.channel;
         END;",
    )
    .map_err(|error| error.to_string())
}

/// Keeps an idempotency key that a rewritten origin would make collide out of
/// reach: requests cannot contain control characters, so no retry matches it.
const RETIRED_KEY_SEPARATOR: char = '\u{1f}';

pub(super) fn migrate(tx: &rusqlite::Transaction<'_>) -> Result<(), String> {
    let current: u32 = tx
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|error| error.to_string())?;
    if current < 4 {
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS session_lineages(
                 session_id TEXT PRIMARY KEY,
                 lineage TEXT NOT NULL
             ) STRICT;
             CREATE INDEX IF NOT EXISTS session_lineages_by_lineage
                 ON session_lineages(lineage);",
        )
        .map_err(|error| error.to_string())?;
        seed(tx)?;
    }
    Ok(())
}

pub(super) fn migrate_predecessors(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(
        "CREATE TABLE session_lineage_predecessors(
             successor TEXT PRIMARY KEY,
             predecessor TEXT NOT NULL CHECK (predecessor != successor)
         ) STRICT;",
    )
    .map_err(|error| error.to_string())
}

/// Reconstructs lineages from the sessions that were issued authority, whose
/// recorded recovery origins name the root each relaunch descends from, then
/// moves every child to its parent's lineage.
fn seed(tx: &Transaction<'_>) -> Result<(), String> {
    let mut predecessors = BTreeMap::new();
    {
        let mut statement = tx
            .prepare("SELECT session_id, source FROM agent_authorities")
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|error| error.to_string())?;
        for row in rows {
            let (id, source) = row.map_err(|error| error.to_string())?;
            let (Ok(id), Ok(source)) = (
                id.parse::<TerminalId>(),
                serde_json::from_str::<HostedSession>(&source),
            ) else {
                continue;
            };
            // A chat converted from a terminal keeps that terminal's ID and
            // records it, with the root the terminal descended from.
            let root = match &source {
                HostedSession::Terminal(terminal) => terminal.recovery_origin,
                HostedSession::Chat(chat) => chat
                    .terminal
                    .as_ref()
                    .and_then(|terminal| terminal.recovery_origin),
            };
            predecessors.insert(id, root.unwrap_or(id));
        }
    }
    let root = |id: TerminalId| {
        let mut current = id;
        for _ in 0..=predecessors.len() {
            match predecessors.get(&current) {
                Some(&next) if next != current => current = next,
                _ => break,
            }
        }
        current
    };
    for &id in predecessors.keys() {
        tx.execute(
            "INSERT OR IGNORE INTO session_lineages(session_id, lineage) VALUES (?1, ?2)",
            params![id.to_string(), root(id).to_string()],
        )
        .map_err(|error| error.to_string())?;
    }
    tx.execute(
        "INSERT OR IGNORE INTO session_lineages(session_id, lineage)
         SELECT session_id, session_id FROM agents WHERE session_id IS NOT NULL",
        [],
    )
    .map_err(|error| error.to_string())?;

    let moved = |origin: &str| -> Result<Option<(Origin, TerminalId)>, String> {
        let origin: Origin = super::execution::decode(origin)?;
        Ok(match origin {
            Origin::Child { parent } if root(parent.0) != parent.0 => Some((
                Origin::Child {
                    parent: Lineage(root(parent.0)),
                },
                parent.0,
            )),
            _ => None,
        })
    };
    let agents: Vec<(String, String, String)> = {
        let mut statement = tx
            .prepare("SELECT id, origin, record FROM agents")
            .map_err(|error| error.to_string())?;
        statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .map_err(|error| error.to_string())?
            .collect::<Result<_, _>>()
            .map_err(|error| error.to_string())?
    };
    for (id, origin, record) in agents {
        let Some((origin, _)) = moved(&origin)? else {
            continue;
        };
        let mut agent: Agent = super::execution::decode(&record)?;
        agent.origin = origin.clone();
        tx.execute(
            "UPDATE agents SET origin = ?2, record = ?3 WHERE id = ?1",
            params![
                id,
                super::execution::encode(&origin)?,
                super::execution::encode(&agent)?
            ],
        )
        .map_err(|error| error.to_string())?;
    }
    let runs: Vec<(String, String, String)> = {
        let mut statement = tx
            .prepare("SELECT id, origin, idempotency_key FROM agent_runs")
            .map_err(|error| error.to_string())?;
        statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .map_err(|error| error.to_string())?
            .collect::<Result<_, _>>()
            .map_err(|error| error.to_string())?
    };
    for (id, origin, key) in runs {
        let Some((origin, previous)) = moved(&origin)? else {
            continue;
        };
        let origin = super::execution::encode(&origin)?;
        let taken: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM agent_runs
                 WHERE origin = ?1 AND idempotency_key = ?2)",
                params![origin, key],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        // Two relaunches of one session may each have used a key. A run whose
        // origin was already the root keeps it, or else the first one moved;
        // the other stays readable under a retired key that cannot be replayed.
        let key = if taken {
            format!("{key}{RETIRED_KEY_SEPARATOR}{previous}")
        } else {
            key
        };
        tx.execute(
            "UPDATE agent_runs SET origin = ?2, idempotency_key = ?3 WHERE id = ?1",
            params![id, origin, key],
        )
        .map_err(|error| error.to_string())?;
    }
    Ok(())
}

impl Registry {
    /// The lineage a session joined when it was registered.
    pub(crate) fn session_lineage(&self, session: TerminalId) -> Result<Option<Lineage>, String> {
        lineage_in(&self.db, session)
    }

    /// The open agents bound to another session of `successor`'s lineage: the
    /// processes a resumed successor may take over once each is proven ended.
    /// A session that started its own lineage has none.
    pub(crate) fn lineage_agents(&self, successor: TerminalId) -> Result<Vec<Agent>, String> {
        let Some(lineage) = self.session_lineage(successor)? else {
            return Ok(Vec::new());
        };
        let mut members = self.lineage_members(lineage)?;
        if !members.contains(&lineage.0) {
            members.push(lineage.0);
        }
        let mut agents = Vec::new();
        for member in members.into_iter().filter(|member| *member != successor) {
            agents.extend(self.agent_for_session(member)?);
        }
        Ok(agents)
    }

    /// The open agent bound to a session of `lineage`, if exactly one is: the
    /// agent a message to that lineage is for.
    pub(crate) fn lineage_agent(&self, lineage: Lineage) -> Result<Option<Agent>, String> {
        lineage_agent_in(&self.db, lineage)
    }

    /// Whether a message to `agent`'s conversation becomes one of its runs;
    /// see `takes_messages_as_runs_in`.
    pub(crate) fn takes_messages_as_runs(&self, agent: &Agent) -> Result<bool, String> {
        takes_messages_as_runs_in(&self.db, agent)
    }

    /// Whether `id` was registered as a session or names a lineage.
    pub(crate) fn lineage_recorded(&self, id: TerminalId) -> Result<bool, String> {
        lineage_recorded_in(&self.db, id)
    }

    /// Each session's lineage; one never registered is its own.
    pub(crate) fn session_lineages(
        &self,
        sessions: impl IntoIterator<Item = TerminalId>,
    ) -> Result<BTreeMap<TerminalId, Lineage>, String> {
        sessions
            .into_iter()
            .map(|session| {
                Ok((
                    session,
                    self.session_lineage(session)?.unwrap_or(Lineage(session)),
                ))
            })
            .collect()
    }

    /// Records `successor` in `predecessor`'s lineage before it starts, unless
    /// `live` reports that a member of that lineage still runs: ownership
    /// passes only to a session that replaces every other. A successor that
    /// already belongs to a lineage keeps it, whatever it now claims.
    ///
    /// A predecessor that never started has no lineage of its own to pass on;
    /// its successor claims that of `root`, the chain's first session, instead,
    /// so a relaunch that failed to start does not cut the chain.
    ///
    /// The registry stays locked from reading the members to recording the
    /// successor, so of two sessions that claim one lineage, the second sees
    /// the first among the members. `live` takes the host lock; that order,
    /// registry before host, is the one every caller uses.
    ///
    /// The successor becomes its pane's current allocation here, before it
    /// starts. The returned [`Succession`](super::Succession) marks it starting
    /// until the caller drops it.
    pub(crate) fn succeed(
        &mut self,
        successor: TerminalId,
        predecessor: TerminalId,
        root: Option<TerminalId>,
        mut live: impl FnMut(&[TerminalId]) -> bool,
    ) -> Result<super::Succession, String> {
        let mut succession = super::Succession::begin(successor, predecessor);
        if let Some(lineage) = self.session_lineage(successor)? {
            let tx = self
                .db
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|error| error.to_string())?;
            super::pane_chat_starts::advance(&tx, predecessor, successor)?;
            tx.commit().map_err(|error| error.to_string())?;
            succession.lineage = lineage;
            return Ok(succession);
        }
        // A failed prepared successor leaves its caller holding the original
        // source. A fresh retry may replace that preparation only while the
        // pane's actual current allocation is quiescent. An already-recorded
        // successor above is a replay and never gets this authority.
        let pane_current = self.pane_chat_allocation(predecessor)?;
        let pane_predecessor = pane_current.unwrap_or(predecessor);
        if pane_predecessor != predecessor
            && (super::in_succession(pane_predecessor)
                || live(&[pane_predecessor])
                || super::pane_chat_starts::retained_owner(pane_predecessor)?)
        {
            return Err("This pane's newer conversation still owns work".into());
        }
        let claimed = match (self.session_lineage(predecessor)?, root) {
            (Some(lineage), _) => lineage,
            (None, Some(root)) => self.session_lineage(root)?.unwrap_or(Lineage(root)),
            (None, None) => Lineage(predecessor),
        };
        let mut members = self.lineage_members(claimed)?;
        for session in [predecessor, claimed.0] {
            if !members.contains(&session) {
                members.push(session);
            }
        }
        members.retain(|member| *member != successor);
        let lineage = if live(&members) {
            tracing::warn!(
                %successor,
                %predecessor,
                "another session of the predecessor's lineage still runs; the successor starts its own and does not inherit its agents"
            );
            Lineage(successor)
        } else {
            claimed
        };
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        if super::pane_chat_starts::allocation_in(&tx, predecessor)? != pane_current {
            return Err("This pane changed while its successor was being prepared".into());
        }
        if pane_predecessor != predecessor
            && (super::in_succession(pane_predecessor)
                || live(&[pane_predecessor])
                || super::pane_chat_starts::retained_owner(pane_predecessor)?)
        {
            return Err("This pane's newer conversation still owns work".into());
        }
        tx.execute(
            "INSERT OR IGNORE INTO session_lineages(session_id, lineage) VALUES (?1, ?2)",
            params![successor.to_string(), lineage.to_string()],
        )
        .map_err(|error| error.to_string())?;
        if lineage != Lineage(successor) {
            let recorded = if pane_predecessor != predecessor
                && lineage_in(&tx, pane_predecessor)? == Some(lineage)
            {
                pane_predecessor
            } else {
                predecessor
            };
            tx.execute(
                "INSERT INTO session_lineage_predecessors(successor, predecessor) VALUES (?1, ?2)",
                params![successor.to_string(), recorded.to_string()],
            )
            .map_err(|error| error.to_string())?;
        }
        if pane_predecessor != predecessor {
            succession.list(pane_predecessor);
        }
        let advanced = super::pane_chat_starts::advance(&tx, pane_predecessor, successor)?;
        if pane_current.is_some() && advanced == 0 {
            return Err("This pane changed while its successor was being prepared".into());
        }
        tx.commit().map_err(|error| error.to_string())?;
        succession.lineage = lineage;
        Ok(succession)
    }

    /// A delayed chat resume must stay in its predecessor's lineage even if
    /// it no longer has a pane. That is the set of allocations that might
    /// still have a writer after this daemon lost its resident state.
    pub(in crate::host) fn prepare_chat_resume(
        &mut self,
        successor: TerminalId,
        source: &crate::chat::Session,
        live: impl FnOnce(&[TerminalId]) -> bool,
    ) -> Result<(), String> {
        use super::pane_chat_starts as panes;
        let predecessor = source.id;
        let mut succession = super::Succession::begin(successor, predecessor);
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let root = source
            .terminal
            .as_ref()
            .and_then(|terminal| terminal.recovery_origin);
        let lineage = match (lineage_in(&tx, predecessor)?, root) {
            (Some(lineage), _) => lineage,
            (None, Some(root)) => lineage_in(&tx, root)?.unwrap_or(Lineage(root)),
            (None, None) => Lineage(predecessor),
        };
        let mut members = lineage_members_in(&tx, lineage)?;
        members.extend([predecessor, lineage.0]);
        let pane = panes::resume_pane(&tx, predecessor, &members)?;
        let current = pane
            .map(|pane| panes::current_for_pane(&tx, pane))
            .transpose()?
            .flatten();
        let mut owners = possible_chat_owners(&tx, predecessor, lineage, current)?;
        // The request already proved the exact source stopped or unstarted.
        // Check every other allocation, including descendants from this boot.
        owners.retain(|id| *id != predecessor);
        // A succession can be between its registry commit and admission.
        if owners.iter().any(|id| super::in_succession(*id)) {
            return Err("An earlier allocation of this conversation is still starting".into());
        }
        require_quiescent_resume(&owners, None, live)?;
        if let Some(current) = current.filter(|current| *current != predecessor) {
            succession.list(current);
        }
        record_chat_resume(&tx, successor, predecessor, lineage)?;
        if let Some(pane) = pane {
            panes::bind_resume(&tx, pane, source, successor)?;
        }
        tx.commit().map_err(|error| error.to_string())?;
        Ok(())
    }

    fn lineage_members(&self, lineage: Lineage) -> Result<Vec<TerminalId>, String> {
        lineage_members_in(&self.db, lineage)
    }

    /// The sessions of `lineage`, the latest first, ending with its root.
    ///
    /// A session that succeeded another records its predecessor when it is
    /// registered, before it starts, so those sessions are newer than every
    /// session without one and their rows are in the order they succeeded one
    /// another. The schema-4 migration seeded a lineage's earlier sessions
    /// without predecessors and in UUID order, which says nothing about when
    /// each ran; of those, one a later session names as its predecessor is
    /// the latest, and the rest keep row order only for want of better.
    pub(crate) fn lineage_succession(&self, lineage: Lineage) -> Result<Vec<TerminalId>, String> {
        let mut statement = self
            .db
            .prepare_cached(
                "SELECT l.session_id, p.predecessor FROM session_lineages l
                 LEFT JOIN session_lineage_predecessors p ON p.successor = l.session_id
                 WHERE l.lineage = ?1 ORDER BY l.rowid DESC",
            )
            .map_err(|error| error.to_string())?;
        let parse = |id: String| {
            id.parse::<TerminalId>()
                .map_err(|_| "Stored session lineage is invalid".to_owned())
        };
        let rows = statement
            .query_map([lineage.to_string()], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })
            .map_err(|error| error.to_string())?
            .map(|row| {
                let (session, predecessor) = row.map_err(|error| error.to_string())?;
                Ok((parse(session)?, predecessor.map(parse).transpose()?))
            })
            .collect::<Result<Vec<(TerminalId, Option<TerminalId>)>, String>>()?;
        let continued: std::collections::HashSet<TerminalId> = rows
            .iter()
            .filter_map(|(_, predecessor)| *predecessor)
            .collect();
        // Successors in row order, then a seeded session a successor
        // continued, then the other seeded sessions, then the root.
        let mut ranked: Vec<(u8, TerminalId)> = rows
            .into_iter()
            .filter(|(session, _)| *session != lineage.0)
            .map(|(session, predecessor)| {
                let rank = if predecessor.is_some() {
                    0
                } else if continued.contains(&session) {
                    1
                } else {
                    2
                };
                (rank, session)
            })
            .collect();
        ranked.sort_by_key(|(rank, _)| *rank);
        let mut sessions: Vec<TerminalId> =
            ranked.into_iter().map(|(_, session)| session).collect();
        sessions.push(lineage.0);
        Ok(sessions)
    }

    pub(in crate::host) fn notice_predecessors(
        &self,
        session: TerminalId,
    ) -> Result<std::collections::BTreeSet<TerminalId>, String> {
        Self::predecessors_in(&self.db, session)
    }

    pub(super) fn predecessors_in(
        db: &rusqlite::Connection,
        session: TerminalId,
    ) -> Result<std::collections::BTreeSet<TerminalId>, String> {
        let mut predecessors = std::collections::BTreeSet::new();
        let Some(lineage) = lineage_in(db, session)? else {
            return Ok(predecessors);
        };
        if session == lineage.0 {
            return Ok(predecessors);
        }
        let mut direct = db
            .prepare_cached(
                "SELECT predecessor FROM session_lineage_predecessors WHERE successor=?1",
            )
            .map_err(|error| error.to_string())?;
        let mut current = session;
        while current != lineage.0 {
            let Some(previous) = direct
                .query_row([current.to_string()], |row| row.get::<_, String>(0))
                .optional()
                .map_err(|error| error.to_string())?
            else {
                break;
            };
            let previous = previous
                .parse::<TerminalId>()
                .map_err(|_| "Stored session predecessor is invalid".to_owned())?;
            if previous == session
                || !predecessors.insert(previous)
                || lineage_in(db, previous)?.is_some_and(|stored| stored != lineage)
            {
                return Err("Stored session predecessor conflicts with its lineage".into());
            }
            current = previous;
        }
        // A legacy row records membership and a root, but migration seeded
        // rows in UUID order. Only the root is a proven earlier session.
        predecessors.insert(lineage.0);
        Ok(predecessors)
    }

    pub(crate) fn session_channels(
        &self,
        sessions: &[TerminalId],
    ) -> Result<BTreeMap<TerminalId, crate::agent_execution::directory::ChannelHome>, String> {
        let mut statement = self.db.prepare_cached(
            "SELECT c.id,c.repository FROM session_channels s JOIN channels c ON c.id=s.channel WHERE s.session=?1",
        ).map_err(|error| error.to_string())?;
        let mut channels = BTreeMap::new();
        for session in sessions {
            let saved: Option<(String, String)> = statement
                .query_row([session.to_string()], |row| Ok((row.get(0)?, row.get(1)?)))
                .optional()
                .map_err(|error| error.to_string())?;
            if let Some((channel, repository)) = saved {
                channels.insert(
                    *session,
                    crate::agent_execution::directory::ChannelHome {
                        id: channel
                            .parse()
                            .map_err(|_| "Stored session channel is invalid".to_owned())?,
                        repository: repository.into(),
                    },
                );
            }
        }
        Ok(channels)
    }
}

fn lineage_in(db: &Connection, session: TerminalId) -> Result<Option<Lineage>, String> {
    db.query_row(
        "SELECT lineage FROM session_lineages WHERE session_id = ?1",
        [session.to_string()],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .map_err(|error| error.to_string())?
    .map(|lineage| {
        lineage
            .parse()
            .map(Lineage)
            .map_err(|_| "Stored session lineage is invalid".to_owned())
    })
    .transpose()
}

fn lineage_members_in(db: &Connection, lineage: Lineage) -> Result<Vec<TerminalId>, String> {
    let mut statement = db
        .prepare_cached("SELECT session_id FROM session_lineages WHERE lineage = ?1")
        .map_err(|error| error.to_string())?;
    let rows = statement
        .query_map([lineage.to_string()], |row| row.get::<_, String>(0))
        .map_err(|error| error.to_string())?;
    rows.map(|row| {
        row.map_err(|error| error.to_string())?
            .parse()
            .map_err(|_| "Stored session lineage is invalid".to_owned())
    })
    .collect()
}

fn record_chat_resume(
    db: &Connection,
    successor: TerminalId,
    predecessor: TerminalId,
    lineage: Lineage,
) -> Result<(), String> {
    db.execute(
        "INSERT INTO session_lineages(session_id,lineage) VALUES (?1,?2)",
        params![successor.to_string(), lineage.to_string()],
    )
    .map_err(|error| error.to_string())?;
    db.execute(
        "INSERT INTO session_lineage_predecessors(successor,predecessor) VALUES (?1,?2)",
        params![successor.to_string(), predecessor.to_string()],
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}

/// Older successions could fork a lineage and keep the same pane. Resuming
/// one of those forks in a different pane keeps both relationships. Follow
/// both until there are no more possible owners, including retained holders.
fn possible_chat_owners(
    db: &Connection,
    session: TerminalId,
    lineage: Lineage,
    current: Option<TerminalId>,
) -> Result<Vec<TerminalId>, String> {
    // Visit each allocation (0), lineage (1), and pane (2) once.
    let mut statement = db
        .prepare_cached(
            "WITH RECURSIVE related(kind,id) AS (
           SELECT 0, ?1
           UNION SELECT 1, ?2
           UNION SELECT 0, ?3 WHERE ?3 IS NOT NULL
           UNION SELECT 1, l.lineage FROM related r
                 JOIN session_lineages l ON l.session_id=r.id WHERE r.kind=0
           UNION SELECT 0, l.session_id FROM related r
                 JOIN session_lineages l ON l.lineage=r.id WHERE r.kind=1
           UNION SELECT 0, id FROM related WHERE kind=1
           UNION SELECT 2, a.pane FROM related r
                 JOIN pane_chat_allocations a ON a.allocation=r.id WHERE r.kind=0
           UNION SELECT 0, a.allocation FROM related r
                 JOIN pane_chat_allocations a ON a.pane=r.id WHERE r.kind=2
           UNION SELECT 0, p.predecessor FROM related r
                 JOIN session_lineage_predecessors p ON p.successor=r.id WHERE r.kind=0
           UNION SELECT 0, p.successor FROM related r
                 JOIN session_lineage_predecessors p ON p.predecessor=r.id WHERE r.kind=0
         )
         SELECT id FROM related WHERE kind=0",
        )
        .map_err(|error| error.to_string())?;
    statement
        .query_map(
            params![
                session.to_string(),
                lineage.to_string(),
                current.map(|id| id.to_string())
            ],
            |row| row.get::<_, String>(0),
        )
        .map_err(|error| error.to_string())?
        .map(|id| {
            id.map_err(|error| error.to_string())?
                .parse()
                .map_err(|_| "Stored conversation allocation is invalid".to_owned())
        })
        .collect()
}

fn require_quiescent_resume(
    members: &[TerminalId],
    closed_actor: Option<&crate::daemon::holder_registry::Record>,
    live: impl FnOnce(&[TerminalId]) -> bool,
) -> Result<(), String> {
    if live(members) {
        return Err(
            "An earlier allocation of this conversation is still starting or running".into(),
        );
    }
    for &id in members {
        if super::pane_chat_starts::resume_retained_owner(id, closed_actor)? {
            return Err(
                "An earlier allocation of this conversation still has a retained owner".into(),
            );
        }
    }
    Ok(())
}

pub(super) fn admit_chat_resume(
    db: &Connection,
    successor: TerminalId,
    closed_actor: Option<&crate::daemon::holder_registry::Record>,
    live: impl FnOnce(&[TerminalId]) -> bool,
) -> Result<(), String> {
    let lineage = lineage_in(db, successor)?.unwrap_or(Lineage(successor));
    // Capacity already serializes starts within this daemon. A retained
    // owner can survive a different daemon's admission to the same lineage.
    let mut owners = possible_chat_owners(db, successor, lineage, None)?;
    owners.retain(|id| *id != successor);
    require_quiescent_resume(&owners, closed_actor, live)?;
    Ok(())
}

fn lineage_agent_in(db: &Connection, lineage: Lineage) -> Result<Option<Agent>, String> {
    let mut members = lineage_members_in(db, lineage)?;
    if !members.contains(&lineage.0) {
        members.push(lineage.0);
    }
    let mut agents = Vec::new();
    for member in members {
        agents.extend(super::execution::agent_for_session_in(db, member)?);
    }
    Ok(match <[Agent; 1]>::try_from(agents) {
        Ok([agent]) => Some(agent),
        Err(_) => None,
    })
}

/// Whether a message to `agent`'s conversation becomes one of its runs: the
/// agent is open, the only open agent of its lineage, which messages name,
/// hosted in a chat, and no automation's or person's. Every other recipient
/// takes messages as messages, outside the order of its runs.
pub(super) fn takes_messages_as_runs_in(db: &Connection, agent: &Agent) -> Result<bool, String> {
    let Some(HostedSession::Chat(session)) = &agent.session else {
        return Ok(false);
    };
    if agent.closed
        || matches!(agent.origin, Origin::Automation { .. })
        || super::execution::agent_is_interactive_in(db, agent.id)?
    {
        return Ok(false);
    }
    let lineage: Option<String> = db
        .query_row(
            "SELECT lineage FROM session_lineages WHERE session_id = ?1",
            [session.id.to_string()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    let lineage = match lineage {
        Some(lineage) => Lineage(
            lineage
                .parse()
                .map_err(|_| "Stored session lineage is invalid".to_owned())?,
        ),
        None => Lineage(session.id),
    };
    Ok(lineage_agent_in(db, lineage)?.is_some_and(|only| only.id == agent.id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        agent::Provider,
        agent_execution::{Authority, Destination, Spec, Submit, Surface, Target},
        model::{LaunchRecipe, ProjectKind, TerminalContinuity, TerminalSession},
        workspace_model::ModelEdit,
    };

    fn fixture() -> (Registry, tempfile::TempDir, Submit) {
        let directory = tempfile::tempdir().unwrap();
        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        let repository = directory.path().to_owned();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: repository.clone(),
                name: "Fixture".into(),
                kind: ProjectKind::Folder,
            })
            .unwrap();
        let request = Submit {
            name: None,
            destination: Destination::New(Spec {
                provider: Provider::Claude,
                account: None,
                target: Target {
                    repository: repository.clone(),
                    directory: repository,
                    placement: None,
                },
                surface: Surface::Chat,
                model: None,
                permission_mode: None,
                reasoning_effort: None,
            }),
            prompt: "Read the fixture".into(),
            idempotency_key: "first-request".into(),
        };
        (registry, directory, request)
    }

    fn shell(id: TerminalId, recovery_origin: Option<TerminalId>) -> TerminalSession {
        let launch = LaunchRecipe {
            program: "/bin/sh".into(),
            arguments: Vec::new(),
            working_directory: "/fixture".into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        TerminalSession {
            owned_codex_listener: None,
            recovery_origin,
            predecessor: None,
            id,
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe: launch.clone(),
                last_exit: None,
            },
            launch,
            resume_hint: None,
            transcript_path: None,
        }
    }

    fn terminal(id: TerminalId, recovery_origin: Option<TerminalId>) -> HostedSession {
        HostedSession::Terminal(shell(id, recovery_origin))
    }

    /// A chat converted from a terminal keeps the terminal's ID.
    fn converted_chat(id: TerminalId, recovery_origin: Option<TerminalId>) -> HostedSession {
        HostedSession::Chat(crate::chat::Session {
            native_continuity: Default::default(),
            id,
            launch: crate::chat::Launch {
                provider: Provider::Claude,
                recipe: shell(id, None).launch,
                session_id: Some(uuid::Uuid::new_v4().to_string()),
                draft_model: None,
            },
            proof: None,
            terminal: Some(Box::new(shell(id, recovery_origin))),
            owned_codex_listener: None,
        })
    }

    fn child(lineage: TerminalId) -> Origin {
        Origin::Child {
            parent: Lineage(lineage),
        }
    }

    fn origin(registry: &Registry, authority: &Authority) -> Origin {
        registry.execution_origin(authority).unwrap()
    }

    #[test]
    fn unordered_legacy_lineage_does_not_acknowledge_a_successor() {
        let (mut registry, _directory, _) = fixture();
        let root = TerminalId::from(uuid::Uuid::from_u128(9));
        let older = TerminalId::from(uuid::Uuid::from_u128(3));
        let newer = TerminalId::from(uuid::Uuid::from_u128(1));
        // Schema 4 seeded membership in UUID order, which reverses this
        // lineage's launch order.
        for session in [newer, older, root] {
            registry
                .db
                .execute(
                    "INSERT INTO session_lineages(session_id,lineage) VALUES (?1,?2)",
                    params![session.to_string(), root.to_string()],
                )
                .unwrap();
        }
        assert!(registry.notice_predecessors(root).unwrap().is_empty());
        assert_eq!(registry.notice_predecessors(older).unwrap(), [root].into());
        let exact = TerminalId::new();
        assert_eq!(
            registry
                .succeed(exact, newer, None, |_| false)
                .unwrap()
                .lineage,
            Lineage(root)
        );
        assert_eq!(
            registry.notice_predecessors(exact).unwrap(),
            [newer, root].into()
        );
        // The session a successor continued is the latest seeded one, though
        // its row and its UUID put it below an older one.
        assert_eq!(
            registry.lineage_succession(Lineage(root)).unwrap(),
            [exact, newer, older, root]
        );
    }

    #[test]
    fn a_successor_owns_its_predecessors_agents_only_once_no_other_member_runs() {
        let (mut registry, _directory, request) = fixture();
        let first = TerminalId::new();
        let authority = registry
            .fresh_agent_authority(&terminal(first, None))
            .unwrap();
        assert_eq!(origin(&registry, &authority), child(first));
        let delegated = registry
            .submit_agent(&child(first), &request, 1)
            .unwrap()
            .agent;

        // A relaunch: nothing else of the lineage runs.
        let second = TerminalId::new();
        let lineage = registry
            .succeed(second, first, None, |members| {
                assert_eq!(members, [first]);
                false
            })
            .unwrap()
            .lineage;
        assert_eq!(lineage, Lineage(first));
        let successor = registry
            .fresh_agent_authority(&terminal(second, Some(first)))
            .unwrap();
        assert_eq!(origin(&registry, &successor), child(first));
        assert_eq!(
            registry.agents(Some(&child(first))).unwrap()[0].id,
            delegated.id
        );

        // A second claim while the first successor runs starts its own lineage.
        let rival = TerminalId::new();
        let lineage = registry
            .succeed(rival, first, None, |members| {
                assert!(members.contains(&first) && members.contains(&second));
                assert!(!members.contains(&rival));
                true
            })
            .unwrap()
            .lineage;
        assert_eq!(lineage, Lineage(rival));
        let rival_authority = registry
            .fresh_agent_authority(&terminal(rival, Some(first)))
            .unwrap();
        assert_eq!(origin(&registry, &rival_authority), child(rival));

        // A session keeps its lineage through every later claim and process.
        assert_eq!(
            registry
                .succeed(second, rival, None, |_| unreachable!("already recorded"))
                .unwrap()
                .lineage,
            Lineage(first)
        );
        let restarted = registry
            .fresh_agent_authority(&terminal(second, Some(first)))
            .unwrap();
        assert_ne!(restarted, successor);
        assert_eq!(origin(&registry, &restarted), child(first));
        assert_eq!(
            registry
                .session_lineages([first, second, rival, TerminalId::new()])
                .unwrap()
                .into_values()
                .filter(|lineage| *lineage == Lineage(first))
                .count(),
            2
        );
    }

    #[test]
    fn reading_a_session_can_acknowledge_only_its_earlier_lineage_members() {
        let (mut registry, _directory, _) = fixture();
        let first = TerminalId::new();
        registry
            .fresh_agent_authority(&terminal(first, None))
            .unwrap();
        let second = TerminalId::new();
        drop(registry.succeed(second, first, None, |_| false).unwrap());
        let newest = TerminalId::new();
        drop(registry.succeed(newest, second, None, |_| false).unwrap());
        let unrelated = TerminalId::new();
        drop(registry.succeed(unrelated, first, None, |_| true).unwrap());

        assert_eq!(
            registry.notice_predecessors(newest).unwrap(),
            [first, second].into()
        );
        assert_eq!(
            registry.notice_predecessors(second).unwrap(),
            [first].into()
        );
        assert!(registry.notice_predecessors(first).unwrap().is_empty());
        assert!(registry.notice_predecessors(unrelated).unwrap().is_empty());
        assert!(
            registry
                .notice_predecessors(TerminalId::new())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_relaunch_that_never_started_passes_its_chain_on() {
        let (mut registry, _directory, _request) = fixture();
        let root = TerminalId::new();
        registry
            .fresh_agent_authority(&terminal(root, None))
            .unwrap();
        let rival = TerminalId::new();
        assert_eq!(
            registry
                .succeed(rival, root, None, |_| true)
                .unwrap()
                .lineage,
            Lineage(rival)
        );
        // Each relaunch below failed before the daemon recorded it.
        let (failed, next) = (TerminalId::new(), TerminalId::new());
        assert_eq!(
            registry
                .succeed(next, failed, Some(root), |members| {
                    assert!(members.contains(&root) && members.contains(&failed));
                    false
                })
                .unwrap()
                .lineage,
            Lineage(root)
        );
        // A fork's own lineage is recorded, so its successors keep it.
        assert_eq!(
            registry
                .succeed(TerminalId::new(), rival, Some(root), |_| false)
                .unwrap()
                .lineage,
            Lineage(rival)
        );
    }

    #[test]
    fn a_lineage_lists_its_sessions_latest_first_and_its_root_last() {
        let (mut registry, _directory, _request) = fixture();
        let root = TerminalId::new();
        assert_eq!(
            registry.lineage_succession(Lineage(root)).unwrap(),
            [root],
            "a root never registered is still its own lineage"
        );
        registry
            .fresh_agent_authority(&terminal(root, None))
            .unwrap();
        let (first, second) = (TerminalId::new(), TerminalId::new());
        drop(registry.succeed(first, root, None, |_| false).unwrap());
        drop(registry.succeed(second, first, None, |_| false).unwrap());
        assert_eq!(
            registry.lineage_succession(Lineage(root)).unwrap(),
            [second, first, root]
        );
    }

    #[test]
    fn session_channel_history_survives_moves_missing_panes_and_restart() {
        use crate::model::{CardId, CardKind, ChannelId};
        use crate::workspace_model::views::{Change, Pane, Scope};

        let (mut registry, directory, _) = fixture();
        let repository = directory.path().to_path_buf();
        let (first, second) = (ChannelId::new(), ChannelId::new());
        for id in [first, second] {
            registry
                .apply(&ModelEdit::CreateChannel {
                    id,
                    repository: repository.clone(),
                    title: "Fixture channel".into(),
                    title_source: Default::default(),
                    checkout: None,
                })
                .unwrap();
        }
        let session = TerminalId::new();
        let pane = Pane {
            id: CardId::new(),
            title: "Fixture shell".into(),
            user_title: None,
            pending_terminal_start: false,
            width_fraction: 1.0,
            scope: None,
            kind: CardKind::Terminal(shell(session, None)),
        };
        registry
            .apply(&ModelEdit::SeedView {
                scope: Scope::Channel(first),
                panes: vec![pane.clone()],
                closed: vec![],
            })
            .unwrap();
        assert_eq!(
            registry.session_channels(&[session]).unwrap()[&session].id,
            first
        );

        // Move to a second channel, then close the pane there. A missing
        // pane must not erase the lineage's last channel.
        let (source, moved) = (Scope::Channel(first), Scope::Channel(second));
        registry
            .apply(&ModelEdit::ChangeView {
                expected_revision: registry.view_revision(&source).unwrap(),
                scope: source,
                operation: uuid::Uuid::new_v4(),
                change: Change::Transfer {
                    id: pane.id,
                    destination: moved.clone(),
                    before: None,
                },
            })
            .unwrap();
        registry
            .apply(&ModelEdit::ChangeView {
                expected_revision: registry.view_revision(&moved).unwrap(),
                scope: moved,
                operation: uuid::Uuid::new_v4(),
                change: Change::Remove { id: pane.id },
            })
            .unwrap();
        drop(registry);
        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        assert_eq!(
            registry.session_channels(&[session]).unwrap()[&session].id,
            second
        );
        registry
            .apply(&ModelEdit::DeleteChannel { id: second })
            .unwrap();
        assert!(
            registry.session_channels(&[session]).unwrap().is_empty(),
            "deleted destinations are not revived"
        );
    }

    #[test]
    fn session_channel_migration_seeds_existing_panes_and_downgrades_cleanly() {
        use crate::model::{CardId, CardKind, ChannelId};
        use crate::workspace_model::views::{Pane, Scope};

        let (mut registry, directory, _) = fixture();
        let channel = ChannelId::new();
        registry
            .apply(&ModelEdit::CreateChannel {
                id: channel,
                repository: directory.path().to_path_buf(),
                title: "Fixture channel".into(),
                title_source: Default::default(),
                checkout: None,
            })
            .unwrap();
        let session = TerminalId::new();
        registry
            .apply(&ModelEdit::SeedView {
                scope: Scope::Channel(channel),
                panes: vec![Pane {
                    id: CardId::new(),
                    title: "Fixture shell".into(),
                    user_title: None,
                    pending_terminal_start: false,
                    width_fraction: 1.0,
                    scope: None,
                    kind: CardKind::Terminal(shell(session, None)),
                }],
                closed: vec![],
            })
            .unwrap();
        let model = registry.model().unwrap();
        drop(registry);
        let path = directory.path().join("model.sqlite3");
        assert_eq!(
            Registry::downgrade_at(&path, 24).unwrap(),
            Some(super::super::SCHEMA_VERSION)
        );
        let registry = Registry::at(&path).unwrap();
        let mut reopened = registry.model().unwrap();
        // Re-seeding schema 26's terminal source bindings advances the
        // watermark once, so no gesture from before the conversion is current.
        assert_eq!(reopened.sequence, model.sequence + 1);
        reopened.sequence = model.sequence;
        assert_eq!(reopened, model);
        assert_eq!(
            registry.session_channels(&[session]).unwrap()[&session].id,
            channel
        );
    }

    #[test]
    fn version_three_registries_move_children_to_their_parents_lineage() {
        let (mut registry, _directory, mut request) = fixture();
        let root = TerminalId::new();
        let relaunch = TerminalId::new();
        let converted = TerminalId::new();
        let unrelated = TerminalId::new();
        let relaunched = registry
            .fresh_agent_authority(&terminal(relaunch, Some(root)))
            .unwrap();
        for session in [
            terminal(root, None),
            converted_chat(converted, Some(root)),
            terminal(unrelated, None),
        ] {
            registry.fresh_agent_authority(&session).unwrap();
        }
        // Before lineages each relaunch owned its own children, and two of
        // them may have used one idempotency key.
        request.idempotency_key = "shared".into();
        let from_root = registry.submit_agent(&child(root), &request, 1).unwrap();
        let from_relaunch = registry
            .submit_agent(&child(relaunch), &request, 2)
            .unwrap();
        request.idempotency_key = "own".into();
        let from_unrelated = registry
            .submit_agent(&child(unrelated), &request, 3)
            .unwrap();
        let path = super::super::automation_proposals::published_fixture_from_rows(&registry, 3);
        drop(registry);

        let registry = Registry::at(&path).unwrap();
        for session in [root, relaunch, converted] {
            assert_eq!(
                registry.session_lineage(session).unwrap(),
                Some(Lineage(root))
            );
        }
        assert_eq!(
            registry.session_lineage(unrelated).unwrap(),
            Some(Lineage(unrelated))
        );
        assert_eq!(origin(&registry, &relaunched), child(root));
        let mut owned: Vec<_> = registry
            .agents(Some(&child(root)))
            .unwrap()
            .into_iter()
            .map(|agent| (agent.id, agent.origin))
            .collect();
        owned.sort_by_key(|(id, _)| *id);
        let mut expected = vec![
            (from_root.agent.id, child(root)),
            (from_relaunch.agent.id, child(root)),
        ];
        expected.sort_by_key(|(id, _)| *id);
        assert_eq!(owned, expected);
        assert_eq!(
            registry.agent(from_unrelated.agent.id).unwrap().origin,
            child(unrelated)
        );
        let keys = |registry: &Registry| -> Vec<(String, String)> {
            let mut statement = registry
                .db
                .prepare("SELECT id, idempotency_key FROM agent_runs ORDER BY id")
                .unwrap();
            statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        let migrated = keys(&registry);
        let key = |run: crate::model::RunId| {
            migrated
                .iter()
                .find(|(id, _)| *id == run.to_string())
                .unwrap()
                .1
                .clone()
        };
        // Whichever run kept the key, the other's can no longer be retried.
        let mut shared = [key(from_root.run.id), key(from_relaunch.run.id)];
        shared.sort();
        assert_eq!(shared[0], "shared");
        assert!(shared[1].starts_with("shared\u{1f}"));
        assert_eq!(key(from_unrelated.run.id), "own");
        drop(registry);

        let reopened = Registry::at(&path).unwrap();
        assert_eq!(keys(&reopened), migrated);
        assert_eq!(
            reopened
                .db
                .pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
                .unwrap(),
            super::super::SCHEMA_VERSION
        );
    }
}
