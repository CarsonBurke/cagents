//! Which sessions succeed one another. A relaunched or recovered session gets
//! a new ID; recording it in its predecessor's lineage keeps what that session
//! owned. Rows are written before their session starts and never change.

use super::{Registry, pane_chat_starts::ResumePane};
use crate::{
    agent_execution::{Agent, HostedSession, Lineage, Origin},
    chat::Session,
    model::{CardId, ChannelId, TerminalId},
    terminal_ipc::PaneResumeOrigin,
    workspace_model::views::Scope,
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use std::collections::BTreeMap;

#[derive(Clone, Copy)]
struct ResumePreparation<'a> {
    source: &'a Session,
    origin: Option<&'a PaneResumeOrigin>,
    require_open: bool,
}

impl ResumePreparation<'_> {
    fn pane(
        self,
        db: &Connection,
        cookie_cache: &super::schema::CookieCache,
    ) -> Result<Option<ResumePane>, String> {
        match self.origin {
            Some(origin) if self.require_open => {
                ResumePane::captured_open(db, cookie_cache, origin).map(Some)
            }
            Some(origin) => ResumePane::captured(db, cookie_cache, origin),
            None => ResumePane::find(db, self.source),
        }
    }
}

pub(super) fn lineage_recorded_in(db: &Connection, id: TerminalId) -> Result<bool, String> {
    db.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM session_lineages WHERE session_id = ?1 OR lineage = ?1)",
    )
    .and_then(|mut statement| statement.query_row([id.to_string()], |row| row.get(0)))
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

    /// The lineage of the recorded sessions whose ID starts with `prefix`,
    /// lowercase hexadecimal digits and hyphens. More than one is an error.
    pub(in crate::host) fn lineage_with_id_prefix(
        &self,
        prefix: &str,
    ) -> Result<Option<Lineage>, String> {
        let mut statement = self
            .db
            .prepare_cached(
                "SELECT DISTINCT lineage FROM session_lineages
                 WHERE session_id >= ?1 AND session_id < ?2 LIMIT 2",
            )
            .map_err(|error| error.to_string())?;
        // Canonical UUIDs contain only ASCII digits, hyphens and a-f.
        let found = statement
            .query_map([prefix, &format!("{prefix}g")], |row| {
                row.get::<_, String>(0)
            })
            .map_err(|error| error.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())?;
        match found.as_slice() {
            [] => Ok(None),
            [lineage] => lineage
                .parse()
                .map(|root| Some(Lineage(root)))
                .map_err(|_| "Stored session lineage is invalid".to_owned()),
            _ => Err(format!(
                "Several earlier sessions match {prefix}; give more of the ID"
            )),
        }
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

    /// The agent bound to a session of `lineage`, closed or not: an open one
    /// before a closed one, and then the last started.
    pub(in crate::host) fn agent_of_lineage(
        &self,
        lineage: Lineage,
    ) -> Result<Option<Agent>, String> {
        let mut members = self.lineage_members(lineage)?;
        members.push(lineage.0);
        let mut statement = self
            .db
            .prepare_cached("SELECT record FROM agents WHERE session_id = ?1")
            .map_err(|error| error.to_string())?;
        let mut agents = Vec::new();
        for member in members {
            let record = statement
                .query_row([member.to_string()], |row| row.get::<_, String>(0))
                .optional()
                .map_err(|error| error.to_string())?;
            if let Some(record) = record {
                agents.push(super::execution::decode::<Agent>(&record)?);
            }
        }
        Ok(agents
            .into_iter()
            .max_by_key(|agent| (!agent.closed, agent.created_ms)))
    }

    /// Whether `agent` is not to go on by itself, for someone closed it, its
    /// pane, or the channel or project it is in. One that merely ended, or
    /// that no window ever showed, was not put away.
    pub(in crate::host) fn was_put_away(&self, agent: &Agent) -> Result<bool, String> {
        Ok(self.how_put_away(agent)?.is_some())
    }

    /// What someone did that put `agent` away, as its waiting run ends with;
    /// see [`Self::was_put_away`].
    pub(super) fn how_put_away(&self, agent: &Agent) -> Result<Option<&'static str>, String> {
        const CHAT: &str = "Its chat was closed while it waited to go on";
        if !super::views::exists(&self.db, &agent.placement)? {
            return Ok(Some(match agent.placement {
                Scope::Channel(_) => "Its channel was deleted while it waited to go on",
                Scope::Worktree { .. } => "Its project was closed while it waited to go on",
            }));
        }
        if agent.closed {
            return Ok(Some(CHAT));
        }
        // Closing the pane of a chat that nothing runs can leave the agent's
        // record open.
        if !super::views::store::is_retired(&self.db, CardId::from_uuid(agent.id.as_uuid()))? {
            return Ok(None);
        }
        // The person may have opened its conversation in another pane since.
        let shown = match &agent.session {
            Some(session) => !self.chat_placement(session.id())?.panes.is_empty(),
            None => false,
        };
        Ok((!shown).then_some(CHAT))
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
    /// the first among the members. `live` locks the host, inside the write
    /// transaction, so this takes the database's write turn first; see the
    /// lock order in `host::lock`.
    ///
    /// The successor becomes its pane's current allocation here, before it
    /// starts. The returned [`Succession`](super::Succession) marks it starting
    /// until the caller drops it.
    pub(crate) fn succeed(
        &mut self,
        successor: TerminalId,
        predecessor: TerminalId,
        root: Option<TerminalId>,
        live: impl FnMut(&[TerminalId]) -> bool,
    ) -> Result<super::Succession, String> {
        self.record_succession(successor, predecessor, root, None, live)
    }

    /// Reserve the pane within the lineage transaction when the Start will
    /// arrive in a separate request. A fresh history resume has no pane claim.
    pub(in crate::host) fn prepare_chat_successor(
        &mut self,
        successor: TerminalId,
        source: &Session,
        origin: Option<&PaneResumeOrigin>,
        live: impl FnMut(&[TerminalId]) -> bool,
    ) -> Result<(), String> {
        self.prepare_chat_successor_from(
            successor,
            ResumePreparation {
                source,
                origin,
                require_open: false,
            },
            live,
        )
    }

    pub(in crate::host) fn prepare_open_pane_chat_successor(
        &mut self,
        successor: TerminalId,
        source: &Session,
        origin: &PaneResumeOrigin,
        live: impl FnMut(&[TerminalId]) -> bool,
    ) -> Result<(), String> {
        self.prepare_chat_successor_from(
            successor,
            ResumePreparation {
                source,
                origin: Some(origin),
                require_open: true,
            },
            live,
        )
    }

    fn prepare_chat_successor_from(
        &mut self,
        successor: TerminalId,
        prepared: ResumePreparation<'_>,
        live: impl FnMut(&[TerminalId]) -> bool,
    ) -> Result<(), String> {
        let root = prepared
            .source
            .terminal
            .as_ref()
            .and_then(|terminal| terminal.recovery_origin);
        drop(self.record_succession(successor, prepared.source.id, root, Some(prepared), live)?);
        Ok(())
    }

    /// An unrecorded conversation has no owner to inherit. Only record its
    /// succession when the later start must hold a pane's source in place.
    pub(in crate::host) fn prepare_unrecorded_chat_successor(
        &mut self,
        successor: TerminalId,
        source: &Session,
        origin: Option<&PaneResumeOrigin>,
        live: impl FnMut(&[TerminalId]) -> bool,
    ) -> Result<(), String> {
        if origin.is_some() || ResumePane::find(&self.db, source)?.is_some() {
            self.prepare_chat_successor(successor, source, origin, live)?;
        }
        Ok(())
    }

    pub(in crate::host) fn require_pane_resume_origin(
        &mut self,
        origin: &PaneResumeOrigin,
    ) -> Result<(), String> {
        let snapshot = self.db.transaction().map_err(|error| error.to_string())?;
        ResumePane::captured(&snapshot, &self.validated_schema_cookie, origin).map(drop)
    }

    pub(in crate::host) fn require_open_pane_resume_origin(
        &mut self,
        origin: &PaneResumeOrigin,
    ) -> Result<(), String> {
        let snapshot = self.db.transaction().map_err(|error| error.to_string())?;
        ResumePane::captured_open(&snapshot, &self.validated_schema_cookie, origin).map(drop)
    }

    fn record_succession(
        &mut self,
        successor: TerminalId,
        predecessor: TerminalId,
        root: Option<TerminalId>,
        prepared: Option<ResumePreparation<'_>>,
        mut live: impl FnMut(&[TerminalId]) -> bool,
    ) -> Result<super::Succession, String> {
        // `live` locks the host inside the write transaction.
        let _turn = self.take_write_turn();
        let mut succession = super::Succession::begin(successor, predecessor);
        if let Some(lineage) = self.session_lineage(successor)? {
            let tx = self
                .db
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|error| error.to_string())?;
            if let Some(prepared) = prepared.filter(|prepared| prepared.origin.is_some()) {
                prepared.pane(&tx, &self.validated_schema_cookie)?;
            }
            super::pane_chat_starts::advance(&tx, predecessor, successor)?;
            tx.commit().map_err(|error| error.to_string())?;
            succession.lineage = lineage;
            return Ok(succession);
        }
        // A failed prepared successor leaves its caller holding the original
        // source. A fresh retry may replace that preparation only while the
        // pane's actual current allocation is quiescent. An already-recorded
        // successor above is a replay and never gets this authority.
        let resume_pane = prepared
            .map(|prepared| prepared.pane(&self.db, &self.validated_schema_cookie))
            .transpose()?
            .flatten();
        let pane_current = if prepared.is_some() {
            resume_pane
                .and_then(|pane| pane.current)
                .filter(|current| !current.as_uuid().is_nil())
        } else {
            self.pane_chat_allocation(predecessor)?
        };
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
        let current_resume_pane = prepared
            .map(|prepared| prepared.pane(&tx, &self.validated_schema_cookie))
            .transpose()?
            .flatten();
        if let Some(refused) = super::pane_chat_starts::prepared_resume(&tx, predecessor)? {
            let moved_on = prepared.is_some() && current_resume_pane.is_none();
            if refused || moved_on {
                if !refused {
                    super::pane_chat_starts::refuse_prepared_resume(&tx, predecessor)?;
                    tx.commit().map_err(|error| error.to_string())?;
                }
                return Err("This pane moved on to another conversation before this one started. Nothing was started.".into());
            }
        }
        let binding_changed = match prepared {
            Some(_) => current_resume_pane != resume_pane,
            None => super::pane_chat_starts::allocation_in(&tx, predecessor)? != pane_current,
        };
        if binding_changed {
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
        if let Some(prepared) = prepared {
            if let Some(pane) = resume_pane {
                pane.record(&tx, prepared.source, successor)?;
            }
        } else {
            let advanced = super::pane_chat_starts::advance(&tx, pane_predecessor, successor)?;
            if pane_current.is_some() && advanced == 0 {
                return Err("This pane changed while its successor was being prepared".into());
            }
        }
        tx.commit().map_err(|error| error.to_string())?;
        succession.lineage = lineage;
        Ok(succession)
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

    /// Recorded predecessor links, closest first. A legacy lineage membership
    /// by itself does not identify which process preceded a resume.
    pub(in crate::host) fn session_predecessors(
        &self,
        session: TerminalId,
    ) -> Result<Vec<TerminalId>, String> {
        exact_predecessors(&self.db, session).map(|(_, visits)| visits)
    }

    pub(super) fn predecessors_in(
        db: &rusqlite::Connection,
        session: TerminalId,
    ) -> Result<std::collections::BTreeSet<TerminalId>, String> {
        let (lineage, exact) = exact_predecessors(db, session)?;
        let mut predecessors = exact.into_iter().collect::<std::collections::BTreeSet<_>>();
        // A legacy row records membership and a root, but migration seeded
        // rows in UUID order. Only the root is a proven earlier session.
        if let Some(lineage) = lineage.filter(|lineage| session != lineage.0) {
            predecessors.insert(lineage.0);
        }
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

    /// Current exact-session placement. Every pane must be in the channel
    /// when a session has both a chat and a terminal representation.
    pub(crate) fn session_is_in_channel(
        &self,
        session: TerminalId,
        channel: ChannelId,
    ) -> Result<bool, String> {
        let snapshot = self.db.unchecked_transaction().map_err(|e| e.to_string())?;
        let pane_in_channel: Option<bool> = snapshot
            .prepare_cached(
                "SELECT MIN(v.channel IS ?2) FROM panes p JOIN view_scopes v ON v.id=p.scope
                 WHERE p.kind IN ('chat', 'terminal') AND p.resource=?1",
            )
            .and_then(|mut statement| {
                statement.query_row(params![session.to_string(), channel.to_string()], |row| {
                    row.get(0)
                })
            })
            .map_err(|e| e.to_string())?;
        let belongs = match pane_in_channel {
            Some(belongs) => belongs,
            // A managed session has a placement before its pane is adopted.
            // The exact session must own it, and the destination must exist.
            None => {
                super::execution::agent_for_session_in(&snapshot, session)?
                    .is_some_and(|agent| agent.channel() == Some(channel))
                    && super::channel_row(&snapshot, channel)?.is_some()
            }
        };
        snapshot.commit().map_err(|e| e.to_string())?;
        Ok(belongs)
    }
}

fn exact_predecessors(
    db: &Connection,
    session: TerminalId,
) -> Result<(Option<Lineage>, Vec<TerminalId>), String> {
    let lineage = lineage_in(db, session)?;
    let mut predecessors = Vec::new();
    let Some(lineage) = lineage.filter(|lineage| lineage.0 != session) else {
        return Ok((lineage, predecessors));
    };
    let mut seen = std::collections::BTreeSet::from([session]);
    let mut direct = db
        .prepare_cached("SELECT predecessor FROM session_lineage_predecessors WHERE successor=?1")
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
        if !seen.insert(previous)
            || lineage_in(db, previous)?.is_some_and(|stored| stored != lineage)
        {
            return Err("Stored session predecessor conflicts with its lineage".into());
        }
        predecessors.push(previous);
        current = previous;
    }
    Ok((Some(lineage), predecessors))
}

pub(super) fn lineage_in(db: &Connection, session: TerminalId) -> Result<Option<Lineage>, String> {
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

pub(super) fn lineage_members_in(
    db: &Connection,
    lineage: Lineage,
) -> Result<Vec<TerminalId>, String> {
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

/// The only open agent bound to a session of the lineage `session` is in.
pub(super) fn open_agent_in(db: &Connection, session: TerminalId) -> Result<Option<Agent>, String> {
    lineage_agent_in(db, lineage_in(db, session)?.unwrap_or(Lineage(session)))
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

    /// Whoever [`lineage_agent_in`] finds an agent for can be given a message,
    /// whichever of its sessions that is in.
    #[test]
    fn mail_reaches_whoever_has_a_conversation_or_an_open_agent() {
        use crate::agent_execution::mailbox::{Message, Party, State};
        use crate::model::MessageId;
        let (mut registry, _directory, request) = fixture();
        let [away, hosted, own, first, moved] = std::array::from_fn(|_| TerminalId::new());
        let _ = registry.succeed(moved, first, None, |_| false).unwrap();
        let mut agents = Vec::new();
        for (key, session) in [("own", own), ("moved", moved)] {
            let request = Submit {
                idempotency_key: key.into(),
                ..request.clone()
            };
            let agent = registry
                .submit_agent(&child(TerminalId::new()), &request, 1)
                .unwrap()
                .agent
                .id;
            registry
                .db
                .execute(
                    "UPDATE agents SET session_id = ?2 WHERE id = ?1",
                    params![agent.to_string(), session.to_string()],
                )
                .unwrap();
            agents.push(agent);
        }
        for lineage in [away, hosted, own, first].map(Lineage) {
            registry
                .post_message(&Message {
                    id: MessageId::new(),
                    from: Party::user(),
                    to: Party {
                        lineage: Some(lineage),
                        ..Party::user()
                    },
                    reply_to: None,
                    body: "Read this".into(),
                    wait_until_ms: None,
                    state: State::Pending,
                    created_ms: 1,
                })
                .unwrap();
        }
        let has = [Lineage(hosted), Lineage(TerminalId::new())].into();
        let reachable = registry.reachable_recipients(&has).unwrap();
        assert_eq!(reachable, [hosted, own, first].map(Lineage).into());
        for lineage in [own, first].map(Lineage) {
            assert!(registry.lineage_agent(lineage).unwrap().is_some());
        }
        let (heads, _) = registry.delivery_heads(10, &reachable).unwrap();
        let to: std::collections::BTreeSet<_> = heads
            .iter()
            .filter_map(|head| head.message.to.lineage)
            .collect();
        assert_eq!(to, reachable);

        for agent in agents {
            registry
                .db
                .execute(
                    "UPDATE agents SET closed = 1 WHERE id = ?1",
                    [agent.to_string()],
                )
                .unwrap();
        }
        assert_eq!(
            registry.reachable_recipients(&has).unwrap(),
            [Lineage(hosted)].into()
        );
        let nobody = std::collections::BTreeSet::new();
        assert!(registry.delivery_heads(10, &nobody).unwrap().0.is_empty());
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
    fn an_earlier_sessions_id_or_its_start_finds_its_lineage() {
        let (mut registry, _directory, _request) = fixture();
        let id = |start: &str| -> TerminalId {
            format!("{start}-0000-4000-8000-000000000001")
                .parse()
                .unwrap()
        };
        let root = id("face0000");
        let (first, second) = (id("fade0001"), id("fade0002"));
        for (root, session) in [(root, first), (id("0dd00000"), second)] {
            registry
                .fresh_agent_authority(&terminal(root, None))
                .unwrap();
            drop(registry.succeed(session, root, None, |_| false).unwrap());
        }
        let find = |prefix: &str| registry.lineage_with_id_prefix(prefix);
        assert_eq!(find("fade0001").unwrap(), Some(Lineage(root)));
        assert_eq!(find(&first.to_string()).unwrap(), Some(Lineage(root)));
        assert_eq!(find("fade0003").unwrap(), None);
        assert!(find("fade").unwrap_err().contains("give more of the ID"));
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
            agent_title: None,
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
        assert!(registry.session_is_in_channel(session, first).unwrap());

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
        assert!(!registry.session_is_in_channel(session, second).unwrap());

        // A legacy worktree pane can coexist with an old channel in the
        // session history. Only the current pane grants channel membership.
        registry
            .apply(&ModelEdit::SeedView {
                scope: Scope::Worktree {
                    repository: repository.clone(),
                    path: repository,
                },
                panes: vec![Pane {
                    id: CardId::new(),
                    ..pane
                }],
                closed: vec![],
            })
            .unwrap();
        assert_eq!(
            registry.session_channels(&[session]).unwrap()[&session].id,
            second
        );
        assert!(!registry.session_is_in_channel(session, second).unwrap());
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
                    agent_title: None,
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
