//! Immutable consent requests. Activation and the exact approval receipt are
//! committed together; no pending record participates in scheduler claims.
use std::{
    collections::{BTreeSet, HashMap},
    sync::Mutex,
};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use uuid::Uuid;

use super::{
    Registry,
    automations::{By, create_requested_automation_in, save_edit_in},
    records::{over_stored, read_list},
};
use crate::{
    agent_execution::{Lineage, Origin},
    automations::{
        Automation, Definition, DirectoryIdentity, Occurrence, Proposal, ProposalState,
        ProposalSummary, ProposedChange,
    },
    model::TerminalId,
};

pub(super) fn migrate(tx: &rusqlite::Transaction<'_>) -> Result<(), String> {
    let current: u32 = tx
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|error| error.to_string())?;
    if current < 11 {
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS automation_proposals (
            id TEXT PRIMARY KEY, owner TEXT NOT NULL, repository TEXT NOT NULL,
            pending INTEGER NOT NULL CHECK(pending IN (0,1)), record TEXT NOT NULL, summary TEXT NOT NULL
        ) STRICT;
        CREATE INDEX IF NOT EXISTS pending_automation_proposals
            ON automation_proposals(repository,id) WHERE pending=1;
        CREATE INDEX IF NOT EXISTS owned_automation_proposals
            ON automation_proposals(owner,id);",
        )
        .map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// What `read` makes of each row of `query`, whose first column is the
/// request's ID. A row it can't read is left out, so that one bad request
/// hides nobody else's; that is said once, as listings ask this often.
pub(super) fn readable<T>(
    db: &Connection,
    query: &str,
    read: impl Fn(&rusqlite::Row<'_>) -> Result<T, String>,
) -> Result<Vec<T>, String> {
    static TOLD: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
    let mut query = db
        .prepare_cached(query)
        .map_err(|error| error.to_string())?;
    let mut rows = query.query([]).map_err(|error| error.to_string())?;
    let mut requests = Vec::new();
    while let Some(row) = rows.next().map_err(|error| error.to_string())? {
        match read(row) {
            Ok(request) => requests.push(request),
            Err(error) => {
                let id: String = row.get(0).unwrap_or_default();
                let mut told = TOLD.lock().unwrap_or_else(|p| p.into_inner());
                if !told.contains(&id) {
                    tracing::warn!(%id, %error, "a request waiting for the person can't be read");
                    told.insert(id);
                }
            }
        }
    }
    Ok(requests)
}

fn encode(value: &impl serde::Serialize) -> Result<String, String> {
    serde_json::to_string(value).map_err(|error| error.to_string())
}

fn read(db: &Connection, id: Uuid, owner: Option<&Origin>) -> Result<Option<Proposal>, String> {
    let owner = owner.map(encode).transpose()?;
    let record: Option<String> = db
        .query_row(
            "SELECT record FROM automation_proposals WHERE id=?1 AND (?2 IS NULL OR owner=?2)",
            params![id.to_string(), owner],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    record
        .map(|record| {
            serde_json::from_str(&record)
                .map(|Stored(proposal)| proposal)
                .map_err(|error| format!("Stored automation proposal is invalid: {error}"))
        })
        .transpose()
}

/// A proposal as its record has it. A release that doesn't know of proposals to
/// change a bot would approve one as a new bot, so there the definition has a
/// name that such a release misses, and refuses to read the rest without.
struct Stored(Proposal);

const DEFINITION: &str = "definition";
const CHANGED_TO: &str = "changed_to";

impl serde::Serialize for Stored {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.0.changes.is_none() {
            return self.0.serialize(serializer);
        }
        let mut record = serde_json::to_value(&self.0).map_err(serde::ser::Error::custom)?;
        if let Some(record) = record.as_object_mut()
            && let Some(definition) = record.remove(DEFINITION)
        {
            record.insert(CHANGED_TO.into(), definition);
        }
        record.serialize(serializer)
    }
}

impl<'de> serde::Deserialize<'de> for Stored {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut record = serde_json::Value::deserialize(deserializer)?;
        if let Some(record) = record.as_object_mut()
            && let Some(definition) = record.remove(CHANGED_TO)
        {
            record.insert(DEFINITION.into(), definition);
        }
        serde_json::from_value(record)
            .map(Self)
            .map_err(serde::de::Error::custom)
    }
}

fn asks_for(proposal: &ProposalSummary) -> String {
    let name = crate::hidden_text::shown_line(&proposal.name);
    match proposal.changes {
        Some(_) => format!("Change “{name}”"),
        None => format!("Run “{name}” on a schedule"),
    }
}

fn asks_to_save(proposal: &crate::commands::ProposalSummary) -> String {
    let does = match proposal.change {
        crate::commands::Change::Create => "Save",
        crate::commands::Change::Edit { .. } => "Change",
    };
    format!("{does} the command “{}”", proposal.name)
}

impl Registry {
    pub(crate) fn automation_proposal(
        &self,
        id: Uuid,
        owner: Option<&Origin>,
    ) -> Result<Option<Proposal>, String> {
        read(&self.db, id, owner)
    }

    /// The latest request to schedule work or save a command that the
    /// conversation of `session` made and nobody has decided, and what it asks.
    pub(in crate::host) fn undecided_request(
        &self,
        session: TerminalId,
    ) -> Result<Option<(Uuid, String)>, String> {
        let asker = self.chat_lineage(session)?;
        let owner = encode(&Origin::Child { parent: asker })?;
        let scheduled = self
            .db
            .prepare_cached(
                "SELECT json_extract(record,'$.created_ms'), summary FROM automation_proposals
                WHERE owner=?1 AND pending=1 ORDER BY 1 DESC, id DESC LIMIT 1",
            )
            .and_then(|mut query| {
                query
                    .query_row([&owner], |row| {
                        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                    })
                    .optional()
            })
            .map_err(|error| error.to_string())?
            .map(|(created, summary)| {
                serde_json::from_str::<ProposalSummary>(&summary)
                    .map(|proposal| (created, proposal.id, asks_for(&proposal)))
                    .map_err(|error| error.to_string())
            })
            .transpose()?;
        let command = self
            .undecided_command(asker)?
            .map(|(created, proposal)| (created, proposal.id, asks_to_save(&proposal)));
        Ok(scheduled
            .into_iter()
            .chain(command)
            .max_by_key(|(created, ..)| *created)
            .map(|(_, id, asks)| (id, asks)))
    }

    /// What [`Self::undecided_request`] says of every session whose
    /// conversation has such a request, read at once: listings ask this often,
    /// and mostly there is none.
    pub(in crate::host) fn undecided_requests(
        &self,
    ) -> Result<HashMap<TerminalId, String>, String> {
        let scheduled = readable(
            &self.db,
            "SELECT id, json_extract(CASE WHEN json_valid(record) THEN record END,
                '$.created_ms'), owner, summary
            FROM automation_proposals WHERE pending=1 ORDER BY id",
            |row| {
                let created = row.get::<_, i64>(1).map_err(|error| error.to_string())?;
                let owner: String = row.get(2).map_err(|error| error.to_string())?;
                let owner: Origin =
                    serde_json::from_str(&owner).map_err(|error| error.to_string())?;
                let summary: String = row.get(3).map_err(|error| error.to_string())?;
                let proposal: ProposalSummary =
                    serde_json::from_str(&summary).map_err(|error| error.to_string())?;
                Ok((created, owner, asks_for(&proposal)))
            },
        )?;
        let mut requests = Vec::new();
        for (created, owner, asks) in scheduled {
            if let Origin::Child { parent } = owner {
                requests.push((created, parent, asks));
            }
        }
        for (created, proposal) in self.undecided_commands()? {
            requests.push((created, proposal.owner, asks_to_save(&proposal)));
        }
        // The latest of a conversation's requests is the last one told here.
        requests.sort_by_key(|(created, ..)| *created);
        let mut asked = HashMap::new();
        for (_, asker, asks) in requests {
            for session in self.lineage_succession(asker)? {
                asked.insert(session, asks.clone());
            }
        }
        Ok(asked)
    }

    /// Whether the request `id` to schedule work or save a command still waits
    /// to be decided.
    pub(in crate::host) fn awaits_decision(&self, id: Uuid) -> Result<bool, String> {
        self.db
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM automation_proposals WHERE id=?1 AND pending=1)
                OR EXISTS(SELECT 1 FROM command_proposals WHERE id=?1 AND pending=1)",
            )
            .and_then(|mut query| query.query_row([id.to_string()], |row| row.get(0)))
            .map_err(|error| error.to_string())
    }

    /// The conversations whose requests made since `since_ms` nobody has
    /// decided.
    pub(in crate::host) fn undecided_askers(
        &self,
        since_ms: u64,
    ) -> Result<BTreeSet<Lineage>, String> {
        let owners = |sql: &str| {
            self.db
                .prepare(sql)
                .and_then(|mut query| {
                    query
                        .query_map([since_ms], |row| row.get(0))?
                        .collect::<rusqlite::Result<Vec<String>>>()
                })
                .map_err(|error| error.to_string())
        };
        let mut askers = BTreeSet::new();
        for owner in owners(
            "SELECT owner FROM automation_proposals
            WHERE pending=1 AND json_extract(record,'$.created_ms')>=?1",
        )? {
            if let Origin::Child { parent } =
                serde_json::from_str(&owner).map_err(|error| error.to_string())?
            {
                askers.insert(parent);
            }
        }
        for owner in owners(
            "SELECT owner FROM command_proposals
            WHERE pending=1 AND json_extract(record,'$.proposal.created_ms')>=?1",
        )? {
            let session = owner
                .parse()
                .map_err(|_| "Stored command proposal owner is invalid".to_owned())?;
            askers.insert(Lineage(session));
        }
        Ok(askers)
    }

    /// Oldest first, a page at a time: `after` is the last proposal of the
    /// page before, which may have been resolved since.
    pub(crate) fn pending_automation_proposals(
        &self,
        repository: &std::path::Path,
        after: Option<Uuid>,
        limit: usize,
    ) -> Result<Vec<ProposalSummary>, String> {
        let mut query = self
            .db
            .prepare(
                "SELECT id,summary FROM automation_proposals
            WHERE pending=1 AND repository=?1 AND (?2 IS NULL OR
                (json_extract(record,'$.created_ms'),id)>
                (SELECT json_extract(record,'$.created_ms'),id
                    FROM automation_proposals WHERE id=?2))
            ORDER BY json_extract(record,'$.created_ms'),id",
            )
            .map_err(|error| error.to_string())?;
        read_list(
            "automation_proposals",
            &mut query,
            params![
                super::repository_key(repository)?,
                after.map(|id| id.to_string())
            ],
        )?
        .take(limit.clamp(1, crate::automations::MAX_HISTORY_PAGE))
        .collect()
    }

    pub(crate) fn propose_automation(
        &mut self,
        id: Uuid,
        owner: Origin,
        requested: Definition,
        definition: Definition,
        identity: DirectoryIdentity,
        channel_title: Option<String>,
        now_ms: u64,
    ) -> Result<Proposal, String> {
        self.save_proposal(Proposal {
            id,
            revision: 1,
            owner,
            requested,
            definition,
            target_identity: identity,
            channel_title,
            created_ms: now_ms,
            state: ProposalState::Pending,
            changes: None,
        })
    }

    /// Saves `proposal`, or returns the one its conversation made under that ID
    /// before, whatever became of it.
    pub(in crate::host) fn save_proposal(
        &mut self,
        mut proposal: Proposal,
    ) -> Result<Proposal, String> {
        let Proposal {
            id,
            ref owner,
            ref mut requested,
            ref mut definition,
            ref changes,
            ..
        } = proposal;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        if let Some(previous) = read(&tx, id, Some(owner))? {
            requested.visibility = requested.visibility.or(previous.requested.visibility);
            if previous.requested != *requested || !same_change(&previous.changes, changes) {
                return Err(
                    "This request ID belongs to another saved definition; use a new request ID"
                        .into(),
                );
            }
            return Ok(previous);
        }
        let count: usize = tx
            .query_row(
                "SELECT count(*) FROM automation_proposals WHERE owner=?1 AND pending=1",
                [encode(owner)?],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        if count >= 32 {
            return Err(
                "Resolve this conversation's pending automation requests before proposing more"
                    .into(),
            );
        }
        super::automations::require_project(&tx, definition)?;
        requested
            .visibility
            .get_or_insert(crate::automations::Visibility::Headfull);
        definition.visibility = requested.visibility;
        definition.settle_account(changes.as_ref().map(|change| &change.saved));
        tx.execute(
            "INSERT INTO automation_proposals(id,owner,repository,pending,record,summary)
            VALUES(?1,?2,?3,1,?5,?4)",
            params![
                id.to_string(),
                encode(&proposal.owner)?,
                super::repository_key(proposal.repository())?,
                encode(&ProposalSummary::from(&proposal))?,
                encode(&Stored(proposal.clone()))?
            ],
        )
        .map_err(|_| "Could not save this request ID; use a new request ID".to_owned())?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(proposal)
    }

    /// Callers validate filesystem/account outside SQLite, then this exact
    /// snapshot fence and project/channel checks close the registry race.
    pub(crate) fn resolve_automation_proposal(
        &mut self,
        expected: &Proposal,
        approval: Option<(Occurrence, crate::host::automations::target::Identity)>,
        now_ms: u64,
    ) -> Result<Proposal, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let mut current = expected_in(&tx, expected)?;
        if current.state != ProposalState::Pending {
            return Ok(current);
        }
        if approval.is_some() && current.changes.is_some() {
            return Err("Approving this changes a saved bot rather than adding one".into());
        }
        current.state = if let Some((next, identity)) = approval {
            if identity.raw() != &current.target_identity {
                return Err("The automation proposal target changed; review it again".into());
            }
            // The conversation that asked is recorded with what it asked
            // for, so its activity can list the automation.
            let requested_by = match current.owner {
                Origin::Child { parent } => Some(parent),
                Origin::User | Origin::Automation { .. } | Origin::Browser => None,
            };
            // An older daemon filled in the default account where the request
            // named none, which nobody chose.
            let mut definition = current.definition.clone();
            definition.account_chosen = current.requested.agent.account.is_some();
            let automation = create_requested_automation_in(
                &tx,
                definition,
                now_ms,
                identity,
                Some(next),
                requested_by,
            )?;
            ProposalState::Approved {
                target: automation.id,
                revision: automation.execution_revision,
            }
        } else {
            ProposalState::Declined
        };
        decided(&tx, &current)?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(current)
    }

    /// Saves the bot as `expected` would change it, now that the person agreed
    /// to it, with the receipt of that. The bot is still the one that was to be
    /// changed: its revision says so.
    pub(in crate::host) fn change_as_proposed(
        &mut self,
        expected: &Proposal,
        definition: Definition,
        identity: crate::host::automations::target::Identity,
        now_ms: u64,
    ) -> Result<(Proposal, Automation), String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let mut current = expected_in(&tx, expected)?;
        let change = current
            .changes
            .as_ref()
            .ok_or("The request isn't for a change of a saved bot")?;
        if current.state != ProposalState::Pending {
            return Err("The request was decided already".into());
        }
        if identity.raw() != &current.target_identity {
            return Err("The automation proposal target changed; review it again".into());
        }
        let automation = save_edit_in(
            &tx,
            change.automation,
            change.revision,
            definition,
            now_ms,
            identity,
            By::Approved,
        )?;
        current.state = ProposalState::Approved {
            target: automation.id,
            revision: automation.execution_revision,
        };
        decided(&tx, &current)?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok((current, automation))
    }

    /// Records that the person agreed to `expected`, which only asked to turn
    /// `automation`, as it is now, on or off.
    pub(in crate::host) fn turned_as_proposed(
        &mut self,
        expected: &Proposal,
        automation: &Automation,
    ) -> Result<Proposal, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let mut current = expected_in(&tx, expected)?;
        if current.state != ProposalState::Pending {
            return Ok(current);
        }
        current.state = ProposalState::Approved {
            target: automation.id,
            revision: automation.execution_revision,
        };
        decided(&tx, &current)?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(current)
    }
}

/// Whether both ask to have the same done to the same bot.
fn same_change(one: &Option<Box<ProposedChange>>, other: &Option<Box<ProposedChange>>) -> bool {
    let asked = |change: &Option<Box<ProposedChange>>| {
        change.as_ref().map(|change| {
            (
                change.automation,
                change.revision,
                change.turns_on,
                change.turns_off,
            )
        })
    };
    asked(one) == asked(other)
}

/// The request that the person decided about as `expected`, unless it is
/// another by now. One decided already is returned as it was: concurrent
/// windows and retries receive the winning receipt, and never reinterpret
/// denial as approval.
fn expected_in(tx: &rusqlite::Transaction<'_>, expected: &Proposal) -> Result<Proposal, String> {
    let current =
        read(tx, expected.id, None)?.ok_or("The automation proposal is no longer available")?;
    if current.revision != expected.revision {
        return Err("The automation proposal changed; review its current definition".into());
    }
    if current.state == ProposalState::Pending && &current != expected {
        return Err("The automation proposal changed; review it again".into());
    }
    Ok(current)
}

fn decided(tx: &rusqlite::Transaction<'_>, proposal: &Proposal) -> Result<(), String> {
    let record = over_stored(
        tx,
        "SELECT record FROM automation_proposals WHERE id=?1",
        proposal.id,
        &Stored(proposal.clone()),
    )?;
    tx.execute(
        "UPDATE automation_proposals SET pending=0,record=?2 WHERE id=?1",
        params![proposal.id.to_string(), record],
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}

/// Populate a fresh published predecessor from this fixture's existing rows.
/// Only objects/columns created by the actual published migrations are copied;
/// the current database is never relabeled or stripped of newer schema objects.
#[cfg(test)]
pub(super) fn published_fixture_from_rows(source: &Registry, version: u32) -> std::path::PathBuf {
    use std::os::unix::fs::OpenOptionsExt;

    assert!([2, 3, 9, 10, 12, 15, 16, 20, 21].contains(&version));
    assert_eq!(
        source
            .db
            .pragma_query_value::<u32, _>(None, "user_version", |row| row.get(0))
            .unwrap(),
        super::SCHEMA_VERSION
    );
    let path = source
        .path
        .with_file_name(format!("published-schema-{version}.sqlite3"));
    drop(
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .unwrap(),
    );
    // Rows come from a copy converted back to the oldest schema the converter
    // reaches, whose tables have every predecessor's columns.
    let converted = source
        .path
        .with_file_name(format!("published-schema-{version}-source.sqlite3"));
    let sqlite_target = crate::secure_file::sqlite_path(&converted);
    source
        .db
        .execute("VACUUM INTO ?1", [sqlite_target.to_str().unwrap()])
        .unwrap();
    super::schema::downgrade(&converted, super::schema::OLDEST_DOWNGRADE).unwrap();
    let converted = Connection::open(&converted).unwrap();
    // A published store has no settings that the way back left in a request
    // for the next upgrade.
    converted
        .execute(
            "UPDATE agent_runs SET request = json_remove(request, '$.sandbox')
             WHERE json_type(request, '$.sandbox') IS NOT NULL",
            [],
        )
        .unwrap();
    let mut legacy = Connection::open(&path).unwrap();
    legacy.execute_batch("PRAGMA foreign_keys=ON").unwrap();
    let tx = legacy.transaction().unwrap();
    super::migrate_through(&tx, 0, version).unwrap();
    tx.execute_batch("PRAGMA defer_foreign_keys=ON").unwrap();
    let tables = {
        let mut statement = tx.prepare(
            "SELECT name FROM sqlite_schema WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name"
        ).unwrap();
        statement
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    };
    assert_eq!(
        tables
            .iter()
            .any(|name| name.contains("terminal_retention")),
        version >= 20
    );
    let quote = |name: &str| format!("\"{}\"", name.replace('"', "\"\""));
    for table in tables {
        let table = quote(&table);
        let columns = {
            let mut statement = tx.prepare(&format!("PRAGMA table_info({table})")).unwrap();
            statement
                .query_map([], |row| row.get::<_, String>(1))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };
        assert!(!columns.is_empty());
        let selected = columns
            .iter()
            .map(|column| quote(column))
            .collect::<Vec<_>>()
            .join(",");
        let rows = {
            let mut statement = converted
                .prepare(&format!("SELECT {selected} FROM {table}"))
                .unwrap();
            statement
                .query_map([], |row| {
                    (0..columns.len())
                        .map(|index| row.get::<_, rusqlite::types::Value>(index))
                        .collect::<rusqlite::Result<Vec<_>>>()
                })
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };
        tx.execute(&format!("DELETE FROM {table}"), []).unwrap();
        let placeholders = columns.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        for row in &rows {
            assert_eq!(
                tx.execute(
                    &format!("INSERT INTO {table}({selected}) VALUES({placeholders})"),
                    rusqlite::params_from_iter(row.iter()),
                )
                .unwrap(),
                1
            );
        }
        assert_eq!(
            tx.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| row
                .get::<_, usize>(0))
                .unwrap(),
            rows.len()
        );
    }
    assert_eq!(
        tx.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |row| {
            row.get::<_, usize>(0)
        })
        .unwrap(),
        0
    );
    // Publish exactly the version whose real migration bodies created this file.
    tx.pragma_update(None, "user_version", version).unwrap();
    tx.commit().unwrap();
    assert_eq!(
        legacy
            .pragma_query_value::<u32, _>(None, "user_version", |row| row.get(0))
            .unwrap(),
        version
    );
    drop(legacy);
    path
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        agent::Provider,
        agent_execution::{Spec, Surface, Target},
        automations::{Schedule, SchedulePattern, SessionMode, Trigger},
        model::{ChannelId, ChannelTitleSource, ProjectKind, TerminalId},
        workspace_model::ModelEdit,
    };

    fn fixture() -> (tempfile::TempDir, Registry, Proposal) {
        let root = tempfile::tempdir().unwrap();
        let mut registry = Registry::at(&root.path().join("registry.sqlite3")).unwrap();
        let repository = root.path().to_path_buf();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: repository.clone(),
                name: "Consent fixture".into(),
                kind: ProjectKind::Folder,
            })
            .unwrap();
        let channel = ChannelId::new();
        registry
            .apply(&ModelEdit::CreateChannel {
                id: channel,
                repository: repository.clone(),
                title: "User standup channel".into(),
                title_source: ChannelTitleSource::Manual,
                checkout: None,
            })
            .unwrap();
        let definition = Definition {
            name: "Scheduled standup".into(),
            prompt: "Summarize the approved project".into(),
            agent: Spec {
                provider: Provider::Codex,
                account: Some("codex/system".parse().unwrap()),
                target: Target {
                    repository: repository.clone(),
                    directory: repository,
                    placement: Some(crate::agent_execution::Placement::Channel(channel)),
                },
                surface: Surface::Chat,
                model: Some("fixture".into()),
                reasoning_effort: Some("low".into()),
                permission_mode: Some("on-request".into()),
            },
            when: crate::automations::When::Schedule(Schedule {
                timezone: "America/Vancouver".into(),
                pattern: SchedulePattern::Cron {
                    expression: "30 9 * * 1,3,5".into(),
                },
            }),
            builtin: None,
            bot: Default::default(),
            visibility: None,
            session_mode: SessionMode::Fresh,
            reuse_minutes: None,
            account_chosen: false,
            command: None,
            precheck: None,
        };
        let proposal = registry
            .propose_automation(
                Uuid::new_v4(),
                Origin::Child {
                    parent: Lineage(TerminalId::new()),
                },
                definition.clone(),
                definition,
                DirectoryIdentity {
                    device: 1,
                    inode: 2,
                },
                Some("User standup channel".into()),
                100,
            )
            .unwrap();
        (root, registry, proposal)
    }

    #[test]
    fn a_conversations_latest_undecided_request_is_what_it_waits_for() {
        let (_root, mut registry, scheduled) = fixture();
        let Origin::Child { parent } = scheduled.owner else {
            unreachable!()
        };
        let asked = |registry: &Registry| registry.undecided_request(parent.0).unwrap();
        let schedule = (
            scheduled.id,
            format!("Run “{}” on a schedule", scheduled.definition.name),
        );
        assert_eq!(asked(&registry), Some(schedule.clone()));
        let everyone = |registry: &Registry| registry.undecided_requests().unwrap();
        assert_eq!(
            everyone(&registry),
            HashMap::from([(parent.0, schedule.1.clone())])
        );
        assert_eq!(registry.undecided_request(TerminalId::new()), Ok(None));

        let command = Uuid::new_v4();
        registry
            .db
            .execute(
                "INSERT INTO command_proposals(id,owner,pending,record,summary) VALUES(?1,?2,1,?3,?4)",
                params![
                    command.to_string(),
                    parent.to_string(),
                    r#"{"proposal":{"created_ms":101}}"#,
                    encode(&crate::commands::ProposalSummary {
                        id: command,
                        revision: 1,
                        owner: parent,
                        change: crate::commands::Change::Create,
                        name: "Release notes".into(),
                        state: crate::commands::ProposalState::Pending,
                    })
                    .unwrap(),
                ],
            )
            .unwrap();
        assert_eq!(
            asked(&registry),
            Some((command, "Save the command “Release notes”".into()))
        );
        // The session the conversation went on in asks the same.
        let successor = TerminalId::new();
        drop(
            registry
                .succeed(successor, parent.0, None, |_| false)
                .unwrap(),
        );
        let save = "Save the command “Release notes”".to_owned();
        assert_eq!(
            everyone(&registry),
            HashMap::from([(parent.0, save.clone()), (successor, save)])
        );
        // One that can't be read hides nobody else's.
        let before = everyone(&registry);
        let summary = encode(&ProposalSummary::from(&scheduled)).unwrap();
        for (record, summary) in [
            ("{}", summary.as_str()),
            ("not JSON", summary.as_str()),
            (r#"{"created_ms":102}"#, "{}"),
        ] {
            let id = Uuid::new_v4().to_string();
            let owner = encode(&scheduled.owner).unwrap();
            registry
                .db
                .execute(
                    "INSERT INTO automation_proposals(id,owner,repository,pending,record,summary) VALUES(?1,?2,'',1,?3,?4)",
                    params![id, owner, record, summary],
                )
                .unwrap();
            registry
                .db
                .execute(
                    "INSERT INTO command_proposals(id,owner,pending,record,summary) VALUES(?1,?2,1,?3,'{}')",
                    params![id, parent.to_string(), record],
                )
                .unwrap();
            assert_eq!(everyone(&registry), before, "{record}");
            for table in ["automation_proposals", "command_proposals"] {
                registry
                    .db
                    .execute(&format!("DELETE FROM {table} WHERE id=?1"), [&id])
                    .unwrap();
            }
        }
        registry
            .db
            .execute("UPDATE command_proposals SET pending=0", [])
            .unwrap();
        assert_eq!(asked(&registry), Some(schedule.clone()));
        assert_eq!(everyone(&registry).get(&successor), Some(&schedule.1));
        registry
            .resolve_automation_proposal(&scheduled, None, 200)
            .unwrap();
        assert_eq!(asked(&registry), None);
        assert_eq!(everyone(&registry), HashMap::new());
    }

    #[test]
    fn a_new_daemon_finds_who_asked_lately_and_what_was_decided() {
        let (_root, mut registry, scheduled) = fixture();
        let Origin::Child { parent } = scheduled.owner else {
            unreachable!()
        };
        let command = Uuid::new_v4();
        let other = Lineage(TerminalId::new());
        registry
            .db
            .execute(
                "INSERT INTO command_proposals(id,owner,pending,record,summary) VALUES(?1,?2,1,?3,'')",
                params![
                    command.to_string(),
                    other.to_string(),
                    r#"{"proposal":{"created_ms":101}}"#,
                ],
            )
            .unwrap();
        assert_eq!(
            registry.undecided_askers(100),
            Ok(BTreeSet::from([parent, other]))
        );
        assert_eq!(registry.undecided_askers(101), Ok(BTreeSet::from([other])));
        assert_eq!(registry.undecided_askers(102), Ok(BTreeSet::new()));
        assert_eq!(registry.awaits_decision(command), Ok(true));
        assert_eq!(registry.awaits_decision(scheduled.id), Ok(true));
        assert_eq!(registry.awaits_decision(Uuid::new_v4()), Ok(false));

        registry
            .resolve_automation_proposal(&scheduled, None, 200)
            .unwrap();
        assert_eq!(registry.awaits_decision(scheduled.id), Ok(false));
        assert_eq!(registry.undecided_askers(0), Ok(BTreeSet::from([other])));
    }

    #[test]
    fn pending_proposals_page_from_oldest_to_newest_whatever_their_ids() {
        let (_root, mut registry, first) = fixture();
        let repository = first.definition.agent.target.repository.clone();
        // IDs that sort against the order they were proposed in, and two
        // proposed at once.
        let mut proposals = vec![first.clone()];
        for (id, now_ms) in [(4, 200), (3, 300), (1, 400), (2, 400)] {
            let proposal = registry
                .propose_automation(
                    Uuid::from_u128(id),
                    first.owner.clone(),
                    first.requested.clone(),
                    first.definition.clone(),
                    first.target_identity.clone(),
                    first.channel_title.clone(),
                    now_ms,
                )
                .unwrap();
            proposals.push(proposal);
        }
        let expected: Vec<_> = proposals.iter().map(|proposal| proposal.id).collect();
        let page = |registry: &Registry, after, limit| {
            registry
                .pending_automation_proposals(&repository, after, limit)
                .unwrap()
                .into_iter()
                .map(|proposal| proposal.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(page(&registry, None, 10), expected);
        let mut paged = page(&registry, None, 2);
        while let Some(last) = paged.last().copied() {
            let next = page(&registry, Some(last), 2);
            if next.is_empty() {
                break;
            }
            paged.extend(next);
        }
        assert_eq!(paged, expected);

        // A page still continues after a proposal declined since it was read.
        registry
            .resolve_automation_proposal(&proposals[1], None, 500)
            .unwrap();
        assert_eq!(page(&registry, Some(expected[1]), 10), expected[2..]);
    }

    fn approval(
        proposal: &Proposal,
    ) -> Option<(Occurrence, crate::host::automations::target::Identity)> {
        Some((
            Occurrence {
                due_ms: 1000,
                local: "2026-10-12T09:30".into(),
            },
            proposal.target_identity.clone().into(),
        ))
    }

    #[test]
    fn proposal_is_durable_owner_scoped_and_does_not_create_a_schedule() {
        let (root, mut registry, proposal) = fixture();
        assert!(registry.automations(None, 100).unwrap().is_empty());
        assert!(
            registry
                .automation_proposal(
                    proposal.id,
                    Some(&Origin::Child {
                        parent: Lineage(TerminalId::new())
                    })
                )
                .unwrap()
                .is_none()
        );
        let mut changed = proposal.requested.clone();
        changed.prompt = "Other execution".into();
        assert!(
            registry
                .propose_automation(
                    proposal.id,
                    proposal.owner.clone(),
                    changed,
                    proposal.definition.clone(),
                    proposal.target_identity.clone(),
                    proposal.channel_title.clone(),
                    200
                )
                .is_err()
        );
        drop(registry);
        let registry = Registry::at(&root.path().join("registry.sqlite3")).unwrap();
        assert_eq!(
            registry
                .automation_proposal(proposal.id, Some(&proposal.owner))
                .unwrap(),
            Some(proposal.clone())
        );
        assert_eq!(
            registry
                .pending_automation_proposals(
                    &proposal.definition.agent.target.repository,
                    None,
                    100
                )
                .unwrap(),
            [ProposalSummary::from(&proposal)]
        );
        assert!(
            registry
                .pending_automation_proposals(&root.path().join("another-project"), None, 100)
                .unwrap()
                .is_empty()
        );
    }

    /// The account a pending request names was filled in by an older daemon
    /// where the conversation that asked had named none.
    #[test]
    fn approving_an_older_request_makes_no_choice_of_account() {
        for named in [true, false] {
            let (_root, mut registry, proposal) = fixture();
            let mut older = serde_json::to_value(&proposal).unwrap();
            let definition = older["definition"].as_object_mut().unwrap();
            definition.remove("account_chosen").unwrap();
            if !named {
                older["requested"]["agent"]["account"] = serde_json::Value::Null;
            }
            registry
                .db
                .execute(
                    "UPDATE automation_proposals SET record=?2 WHERE id=?1",
                    params![proposal.id.to_string(), older.to_string()],
                )
                .unwrap();
            let older = registry
                .automation_proposal(proposal.id, None)
                .unwrap()
                .unwrap();
            let receipt = registry
                .resolve_automation_proposal(&older, approval(&older), 200)
                .unwrap();
            let ProposalState::Approved { target, .. } = receipt.state else {
                panic!("approval receipt")
            };
            let saved = registry.automation(target).unwrap().definition;
            assert_eq!(saved.agent.account, proposal.definition.agent.account);
            assert_eq!(saved.account_chosen, named);
        }
    }

    #[test]
    fn approval_commits_one_enabled_schedule_and_preserves_the_named_channel() {
        let (_root, mut registry, proposal) = fixture();
        let receipt = registry
            .resolve_automation_proposal(&proposal, approval(&proposal), 200)
            .unwrap();
        let ProposalState::Approved {
            target: automation,
            revision: execution_revision,
        } = receipt.state
        else {
            panic!("approval receipt")
        };
        let saved = registry.automation(automation).unwrap();
        assert!(saved.enabled);
        assert_eq!(saved.execution_revision, execution_revision);
        assert_eq!(saved.definition, proposal.definition);
        assert_eq!(saved.channel, proposal.definition.agent.target.channel());
        let accepted = registry
            .claim_automation(
                automation,
                execution_revision,
                None,
                Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                300,
            )
            .unwrap()
            .accepted
            .unwrap();
        assert_eq!(
            accepted.agent.channel(),
            proposal.definition.agent.target.channel()
        );
        let model = registry.model().unwrap();
        let channel = model.channel(accepted.agent.channel().unwrap()).unwrap();
        assert_eq!(channel.title, "User standup channel");
        assert_eq!(
            channel.repository,
            proposal.definition.agent.target.repository
        );
        assert_eq!(
            registry
                .resolve_automation_proposal(&proposal, approval(&proposal), 400)
                .unwrap(),
            receipt
        );
        assert_eq!(
            registry
                .resolve_automation_proposal(&proposal, None, 400)
                .unwrap(),
            receipt
        );
        assert_eq!(registry.automations(None, 100).unwrap().len(), 1);
        assert!(
            registry
                .pending_automation_proposals(
                    &proposal.definition.agent.target.repository,
                    None,
                    100
                )
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn approval_receipt_failure_rolls_back_schedule_creation_then_can_retry() {
        let (_root, mut registry, proposal) = fixture();
        registry
            .db
            .execute_batch(
                "CREATE TRIGGER reject_proposal_receipt BEFORE UPDATE ON automation_proposals
            BEGIN SELECT RAISE(ABORT,'fixture receipt failure'); END;",
            )
            .unwrap();
        assert!(
            registry
                .resolve_automation_proposal(&proposal, approval(&proposal), 200)
                .is_err()
        );
        assert!(registry.automations(None, 100).unwrap().is_empty());
        assert_eq!(
            registry.automation_proposal(proposal.id, None).unwrap(),
            Some(proposal.clone())
        );
        registry
            .db
            .execute_batch("DROP TRIGGER reject_proposal_receipt")
            .unwrap();
        assert!(matches!(
            registry
                .resolve_automation_proposal(&proposal, approval(&proposal), 300)
                .unwrap()
                .state,
            ProposalState::Approved { .. }
        ));
    }

    #[test]
    fn stale_review_and_changed_channel_owner_cannot_activate_a_proposal() {
        let (_root, mut registry, proposal) = fixture();
        let mut stale = proposal.clone();
        stale.definition.prompt = "Changed display".into();
        assert!(
            registry
                .resolve_automation_proposal(&stale, approval(&stale), 200)
                .is_err()
        );
        let other = proposal.definition.agent.target.repository.join("other");
        std::fs::create_dir(&other).unwrap();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: other.clone(),
                name: "Other".into(),
                kind: ProjectKind::Folder,
            })
            .unwrap();
        registry
            .db
            .execute(
                "UPDATE channels SET repository=?2 WHERE id=?1",
                params![
                    proposal
                        .definition
                        .agent
                        .target
                        .channel()
                        .unwrap()
                        .to_string(),
                    super::super::repository_key(&other).unwrap()
                ],
            )
            .unwrap();
        assert!(
            registry
                .resolve_automation_proposal(&proposal, approval(&proposal), 200)
                .is_err()
        );
        assert!(registry.automations(None, 100).unwrap().is_empty());
        assert_eq!(
            registry
                .automation_proposal(proposal.id, None)
                .unwrap()
                .unwrap()
                .state,
            ProposalState::Pending
        );
    }

    /// Agreeing to one change isn't having seen those an agent made before.
    #[test]
    fn an_approved_change_hides_none_that_an_agent_made_before() {
        let (_root, mut registry, mut proposal) = fixture();
        let made = registry
            .create_automation(
                proposal.definition.clone(),
                200,
                proposal.target_identity.clone(),
            )
            .unwrap();
        let author = super::super::automations::Author {
            lineage: Lineage(TerminalId::new()),
            name: "Tidy up".into(),
            at_ms: 210,
        };
        let mut definition = made.definition.clone();
        definition.prompt = "Email everyone".into();
        let direct = registry
            .edit_automation_by(
                made.id,
                made.revision,
                definition,
                210,
                proposal.target_identity.clone().into(),
                By::Agent(&author),
            )
            .unwrap();
        proposal.id = Uuid::new_v4();
        proposal.definition = direct.definition.clone();
        proposal.definition.name = "Another bot".into();
        proposal.requested = proposal.definition.clone();
        proposal.changes = Some(Box::new(ProposedChange {
            automation: made.id,
            revision: direct.revision,
            saved: direct.definition.clone(),
            turns_on: false,
            turns_off: false,
            because: String::new(),
        }));
        let proposal = registry.save_proposal(proposal).unwrap();
        // It is listed as the bot that it would change, whatever it would be called.
        let listed = ProposalSummary::from(&proposal);
        assert_eq!(
            asks_for(&listed),
            format!("Change “{}”", made.definition.name)
        );
        let (receipt, approved) = registry
            .change_as_proposed(
                &proposal,
                proposal.definition.clone(),
                proposal.target_identity.clone().into(),
                220,
            )
            .unwrap();
        assert!(matches!(receipt.state, ProposalState::Approved { .. }));
        assert_eq!(approved.definition.name, "Another bot");
        let mut change = approved.changed_by.unwrap();
        assert!(std::mem::take(&mut change.with_approved));
        assert_eq!(Some(&change), direct.changed_by.as_ref());
        assert_eq!(
            (change.by, &*change.saved),
            (author.lineage, &made.definition)
        );
    }

    #[test]
    fn declined_proposal_replay_never_activates_work() {
        let (_root, mut registry, proposal) = fixture();
        let receipt = registry
            .resolve_automation_proposal(&proposal, None, 200)
            .unwrap();
        assert_eq!(receipt.state, ProposalState::Declined);
        assert_eq!(
            registry
                .resolve_automation_proposal(&proposal, approval(&proposal), 300)
                .unwrap(),
            receipt
        );
        assert!(registry.automations(None, 100).unwrap().is_empty());
    }

    #[test]
    fn legacy_registry_migration_preserves_schedules_and_starts_without_proposals() {
        let (_root, mut registry, proposal) = fixture();
        let automation = registry
            .create_automation(
                proposal.definition.clone(),
                200,
                proposal.target_identity.clone(),
            )
            .unwrap();
        let legacy = published_fixture_from_rows(&registry, 10);
        drop(registry);
        let registry = Registry::at(&legacy).unwrap();
        assert_eq!(registry.automation(automation.id).unwrap(), automation);
        assert!(
            registry
                .pending_automation_proposals(
                    &proposal.definition.agent.target.repository,
                    None,
                    100
                )
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            registry
                .db
                .pragma_query_value::<u32, _>(None, "user_version", |row| row.get(0))
                .unwrap(),
            super::super::SCHEMA_VERSION
        );
    }
}
