//! Immutable consent requests. Activation and the exact approval receipt are
//! committed together; no pending record participates in scheduler claims.
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use uuid::Uuid;

use super::{
    Registry,
    automations::{
        command_instructions, create_requested_automation_in, fill_in_command, settle_question,
        show_command,
    },
};
use crate::{
    agent_execution::Origin,
    automations::{
        Definition, DirectoryIdentity, Occurrence, Proposal, ProposalState, ProposalSummary,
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
                .map_err(|error| format!("Stored automation proposal is invalid: {error}"))
        })
        .transpose()
}

impl Registry {
    pub(crate) fn automation_proposal(
        &self,
        id: Uuid,
        owner: Option<&Origin>,
    ) -> Result<Option<Proposal>, String> {
        read(&self.db, id, owner)
    }

    /// The request as a reply shows it. While nobody has decided it, what a
    /// saved command it runs says is what the command says now, as approving
    /// it would agree to.
    pub(crate) fn shown_automation_proposal(
        &self,
        id: Uuid,
        owner: Option<&Origin>,
    ) -> Result<Option<Proposal>, String> {
        let mut proposal = read(&self.db, id, owner)?;
        if let Some(proposal) = &mut proposal
            && proposal.state.is_pending()
        {
            show_command(&self.db, &mut proposal.definition)?;
        }
        Ok(proposal)
    }

    /// Refuses to approve `proposal` where the saved command it runs says
    /// something other than what whoever approves it was `shown`, or can't
    /// run. The caller keeps hold of the registry until it is resolved, so
    /// that no edit comes between.
    pub(crate) fn require_shown_proposal(
        &self,
        proposal: &Proposal,
        shown: Option<u64>,
    ) -> Result<(), String> {
        let definition = &proposal.definition;
        let Some(choice) = &definition.command else {
            return Ok(());
        };
        command_instructions(&self.db, choice, &definition.agent.target.directory)?
            .map_err(|why| {
                format!("{why} Decline it, then ask the agent to prepare it again.")
            })?
            .require_shown(shown, |now| {
                format!(
                    "This request runs the saved command \"{}\", now at revision {}, and this version of cagents doesn't say which text you read. Update cagents here, then approve it.",
                    now.name, now.revision
                )
            })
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
                    .map(|asks| {
                        (
                            created,
                            asks.id,
                            format!("Run “{}” on a schedule", asks.name),
                        )
                    })
                    .map_err(|error| error.to_string())
            })
            .transpose()?;
        let command = self.undecided_command(asker)?.map(|(created, asks)| {
            let does = match asks.change {
                crate::commands::Change::Create => "Save",
                crate::commands::Change::Edit { .. } => "Change",
            };
            (
                created,
                asks.id,
                format!("{does} the command “{}”", asks.name),
            )
        });
        Ok(scheduled
            .into_iter()
            .chain(command)
            .max_by_key(|(created, ..)| *created)
            .map(|(_, id, asks)| (id, asks)))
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
                "SELECT summary FROM automation_proposals
            WHERE pending=1 AND repository=?1 AND (?2 IS NULL OR
                (json_extract(record,'$.created_ms'),id)>
                (SELECT json_extract(record,'$.created_ms'),id
                    FROM automation_proposals WHERE id=?2))
            ORDER BY json_extract(record,'$.created_ms'),id LIMIT ?3",
            )
            .map_err(|error| error.to_string())?;
        let rows = query
            .query_map(
                params![
                    super::repository_key(repository)?,
                    after.map(|id| id.to_string()),
                    limit.clamp(1, crate::automations::MAX_HISTORY_PAGE)
                ],
                |row| row.get::<_, String>(0),
            )
            .map_err(|error| error.to_string())?;
        rows.map(|record| {
            let record = record.map_err(|error| error.to_string())?;
            serde_json::from_str(&record).map_err(|error| error.to_string())
        })
        .collect()
    }

    pub(crate) fn propose_automation(
        &mut self,
        id: Uuid,
        owner: Origin,
        mut requested: Definition,
        mut definition: Definition,
        identity: DirectoryIdentity,
        channel_title: Option<String>,
        now_ms: u64,
    ) -> Result<Proposal, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        if let Some(previous) = read(&tx, id, Some(&owner))? {
            requested.visibility = requested.visibility.or(previous.requested.visibility);
            if previous.requested != requested {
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
                [encode(&owner)?],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        if count >= 32 {
            return Err(
                "Resolve this conversation's pending automation requests before proposing more"
                    .into(),
            );
        }
        super::automations::require_project(&tx, &definition)?;
        requested
            .visibility
            .get_or_insert(crate::automations::Visibility::Headfull);
        definition.visibility = requested.visibility;
        definition.settle_account(None);
        settle_question(&tx, &mut definition, None);
        fill_in_command(&tx, &mut definition, None)?;
        let proposal = Proposal {
            id,
            revision: 1,
            owner,
            requested,
            definition,
            target_identity: identity,
            channel_title,
            created_ms: now_ms,
            state: ProposalState::Pending,
        };
        tx.execute(
            "INSERT INTO automation_proposals(id,owner,repository,pending,record,summary)
            VALUES(?1,?2,?3,1,?4,?5)",
            params![
                id.to_string(),
                encode(&proposal.owner)?,
                super::repository_key(&proposal.definition.agent.target.repository)?,
                encode(&proposal)?,
                encode(&ProposalSummary::from(&proposal))?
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
        let mut current = read(&tx, expected.id, None)?
            .ok_or("The automation proposal is no longer available")?;
        if current.revision != expected.revision {
            return Err("The automation proposal changed; review its current definition".into());
        }
        if current.state != ProposalState::Pending {
            // Decisions are terminal. Concurrent windows and retries receive
            // the winning receipt, never reinterpret denial as approval.
            return Ok(current);
        }
        if &current != expected {
            return Err("The automation proposal changed; review it again".into());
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
            // The receipt has what a saved command said as it was agreed to.
            current.definition.command = automation.definition.command;
            current.definition.prompt = automation.definition.prompt;
            ProposalState::Approved {
                target: automation.id,
                revision: automation.execution_revision,
            }
        } else {
            ProposalState::Declined
        };
        tx.execute(
            "UPDATE automation_proposals SET pending=0,record=?2 WHERE id=?1",
            params![current.id.to_string(), encode(&current)?],
        )
        .map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(current)
    }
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
        agent_execution::{Lineage, Spec, Surface, Target},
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
        registry
            .db
            .execute("UPDATE command_proposals SET pending=0", [])
            .unwrap();
        assert_eq!(asked(&registry), Some(schedule));
        registry
            .resolve_automation_proposal(&scheduled, None, 200)
            .unwrap();
        assert_eq!(asked(&registry), None);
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

    fn saved_command(prompt: &str) -> crate::commands::Definition {
        crate::commands::Definition {
            name: "Standup".into(),
            description: String::new(),
            accepts: crate::commands::Accepts::Nothing,
            prompt: prompt.into(),
            input_label: None,
            variants: vec![crate::commands::Variant {
                provider: Provider::Codex,
                model: None,
                reasoning_effort: None,
                permission_mode: Some("never".into()),
            }],
            accounts: Default::default(),
            session: Default::default(),
        }
    }

    /// A conversation's request for an automation that runs the command `id`.
    fn propose_command(
        registry: &mut Registry,
        like: &Proposal,
        id: Uuid,
    ) -> Result<Proposal, String> {
        let mut definition = like.requested.clone();
        definition.prompt = String::new();
        definition.command = Some(crate::automations::CommandChoice {
            id,
            name: String::new(),
            revision: None,
            input: None,
            question: None,
        });
        registry.propose_automation(
            Uuid::new_v4(),
            like.owner.clone(),
            definition.clone(),
            definition,
            like.target_identity.clone(),
            like.channel_title.clone(),
            100,
        )
    }

    /// The revision of the command that `proposal` shows the text of.
    fn shown(proposal: &Proposal) -> Option<u64> {
        proposal.definition.command.as_ref()?.revision
    }

    /// Approving a request agrees to the command's text as the person read it.
    /// Changed since, or read where it doesn't show, nothing is created.
    #[test]
    fn approval_agrees_to_the_text_of_a_saved_command_as_it_was_shown() {
        let (_root, mut registry, like) = fixture();
        let command = registry
            .create_command(Uuid::new_v4(), saved_command("Summarize the day"))
            .unwrap();
        let proposal = propose_command(&mut registry, &like, command.id).unwrap();
        assert_eq!(proposal.definition.prompt, "Summarize the day");
        assert_eq!(shown(&proposal), Some(command.revision));
        let read = |registry: &Registry| {
            registry
                .shown_automation_proposal(proposal.id, None)
                .unwrap()
                .unwrap()
        };
        assert_eq!(read(&registry), proposal);

        let unseen = registry
            .require_shown_proposal(&proposal, None)
            .unwrap_err();
        assert!(unseen.contains("Update cagents here"), "{unseen}");
        registry
            .edit_command(
                Uuid::new_v4(),
                command.id,
                command.revision,
                saved_command("Publish the day"),
            )
            .unwrap();
        let stale = registry
            .require_shown_proposal(&proposal, shown(&proposal))
            .unwrap_err();
        assert!(stale.contains("was changed after you read it"), "{stale}");
        assert!(registry.automations(None, 100).unwrap().is_empty());

        // Read again, it shows what it would now agree to.
        let now = read(&registry);
        assert!(now.state.is_pending());
        assert_eq!(now.definition.prompt, "Publish the day");
        registry
            .require_shown_proposal(&proposal, shown(&now))
            .unwrap();
        let receipt = registry
            .resolve_automation_proposal(&proposal, approval(&proposal), 200)
            .unwrap();
        let ProposalState::Approved { target, .. } = receipt.state else {
            panic!("approval receipt")
        };
        let mut expected = now;
        expected.state = receipt.state;
        assert_eq!(receipt, expected, "the receipt is what the person read");
        let saved = registry.automation(target).unwrap();
        assert!(saved.enabled);
        assert_eq!(saved.definition, receipt.definition);
        assert_eq!(
            saved.definition.agent, proposal.definition.agent,
            "a command brings no permission of its own"
        );

        // What was agreed to is on record, whatever the command says later.
        let current = registry.command(command.id).unwrap();
        registry
            .edit_command(
                Uuid::new_v4(),
                command.id,
                current.revision,
                saved_command("Delete the day"),
            )
            .unwrap();
        assert_eq!(read(&registry), receipt);
    }

    #[test]
    fn a_request_for_a_command_that_cannot_run_is_refused_but_can_be_declined() {
        let (_root, mut registry, like) = fixture();
        let unknown = propose_command(&mut registry, &like, Uuid::new_v4()).unwrap_err();
        assert!(unknown.contains("cagents command list"), "{unknown}");

        let command = registry
            .create_command(Uuid::new_v4(), saved_command("Summarize the day"))
            .unwrap();
        let proposal = propose_command(&mut registry, &like, command.id).unwrap();
        registry
            .remove_command(command.id, command.revision)
            .unwrap();
        let why = registry
            .require_shown_proposal(&proposal, shown(&proposal))
            .unwrap_err();
        assert!(why.contains("\"Standup\" was removed"), "{why}");
        assert!(why.contains("Decline it"), "{why}");
        // Even without that check, nothing is created that can't run.
        assert!(
            registry
                .resolve_automation_proposal(&proposal, approval(&proposal), 200)
                .is_err()
        );
        assert!(registry.automations(None, 100).unwrap().is_empty());
        let declined = registry
            .resolve_automation_proposal(&proposal, None, 300)
            .unwrap();
        assert_eq!(declined.state, ProposalState::Declined);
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
