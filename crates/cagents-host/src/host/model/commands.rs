//! Immutable command definitions and proposal receipts. The head pointer and
//! the corresponding approval receipt become visible in the same transaction.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use unicode_casefold::UnicodeCaseFold;
use uuid::Uuid;

use super::Registry;
use crate::{
    account::AccountId,
    agent::Provider,
    agent_execution::{
        Lineage,
        permission::{Ceiling, StatedCeiling},
        valid_reasoning_effort,
    },
    commands::{
        Accounts, Change, Command, CreatedBy, Definition, MAX_PAGE, Proposal, ProposalState,
        ProposalSummary, RunError, Summary,
    },
    github_identity::GitHubRepoKey,
};

const MAX_PENDING_PER_AGENT: usize = 32;
const MAX_VARIANTS: usize = 32;
const MAX_ACCOUNTS: usize = 128;
const FIND_LIVE_COMMAND: &str = "SELECT r.record FROM commands c JOIN command_revisions r
        ON r.command=c.id AND r.revision=c.current_revision
     WHERE c.removed=0 AND c.name_key=?1 COLLATE NOCASE";

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(
        "CREATE TABLE command_project_defaults (
            repo TEXT PRIMARY KEY,
            project TEXT NOT NULL
        ) STRICT;
        CREATE TABLE command_edit_receipts (
            request TEXT PRIMARY KEY,
            command TEXT NOT NULL,
            base_revision INTEGER NOT NULL,
            result_revision INTEGER NOT NULL,
            requested TEXT NOT NULL,
            FOREIGN KEY(command, base_revision) REFERENCES command_revisions(command, revision),
            FOREIGN KEY(command, result_revision) REFERENCES command_revisions(command, revision)
        ) STRICT;",
    )
    .map_err(|error| error.to_string())
}

pub(super) fn downgrade(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute_batch("DROP TABLE command_edit_receipts; DROP TABLE command_project_defaults;")
        .map_err(|error| error.to_string())
}

#[derive(Serialize, Deserialize)]
pub(super) struct RevisionRecord {
    pub(super) command: Command,
    creator_ceiling: Option<StatedCeiling>,
}

#[derive(Serialize, Deserialize)]
struct ProposalRecord {
    proposal: Proposal,
    proposer_name: String,
    proposer_ceiling: StatedCeiling,
}

fn name_key(name: &str) -> String {
    name.trim().case_fold().collect()
}

fn name_write_error(error: rusqlite::Error, name: &str) -> RunError {
    match &error {
        rusqlite::Error::SqliteFailure(code, _)
            if code.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE =>
        {
            RunError::CommandNameTaken { name: name.into() }
        }
        _ => unavailable(error),
    }
}

fn unavailable(error: impl std::fmt::Display) -> RunError {
    RunError::Unavailable(format!("Could not read or save commands: {error}"))
}

fn encode(value: &impl Serialize) -> Result<String, RunError> {
    serde_json::to_string(value).map_err(unavailable)
}

fn decode<T: DeserializeOwned>(value: &str) -> Result<T, RunError> {
    serde_json::from_str(value).map_err(unavailable)
}

fn validate_definition(definition: &Definition) -> Result<(), RunError> {
    let invalid = |message: &str| RunError::InvalidRequest(message.into());
    let valid_label = |text: &str| {
        !text.trim().is_empty()
            && text.len() <= crate::automations::MAX_NAME_BYTES
            && !text.chars().any(char::is_control)
    };
    if !valid_label(&definition.name) {
        return Err(invalid("Enter a command name of 1–160 bytes"));
    }
    if definition.description.len() > 4096 || definition.description.contains('\0') {
        return Err(invalid(
            "A command description must be at most 4096 bytes without NUL characters",
        ));
    }
    if definition
        .input_label
        .as_deref()
        .is_some_and(|label| !valid_label(label))
    {
        return Err(invalid("Enter an input label of 1–160 bytes"));
    }
    if definition.variants.is_empty() || definition.variants.len() > MAX_VARIANTS {
        return Err(invalid("Choose between 1 and 32 provider variants"));
    }
    for variant in &definition.variants {
        if !variant.provider.has_native_chat() {
            return Err(RunError::InvalidRequest(
                variant.provider.native_chat_refusal(),
            ));
        }
        if variant.provider == Provider::Antigravity && variant.model.is_none() {
            return Err(invalid("An Antigravity variant needs a model"));
        }
        if variant.model.as_deref().is_some_and(|model| {
            model.trim().is_empty() || model.len() > 256 || model.chars().any(char::is_control)
        }) {
            return Err(invalid("Invalid command model"));
        }
        if variant
            .reasoning_effort
            .as_deref()
            .is_some_and(|effort| !valid_reasoning_effort(effort))
        {
            return Err(invalid("Invalid command reasoning effort"));
        }
        if let Some(mode) = variant.permission_mode.as_deref() {
            variant
                .provider
                .check_permission_mode(mode)
                .map_err(RunError::InvalidRequest)?;
        }
    }
    if let Accounts::Pinned(accounts) = &definition.accounts {
        if accounts.is_empty() || accounts.len() > MAX_ACCOUNTS {
            return Err(invalid("Choose between 1 and 128 pinned accounts"));
        }
        for account in accounts {
            account
                .as_str()
                .parse::<AccountId>()
                .map_err(RunError::InvalidRequest)?;
            let provider = account.as_str().split('/').next().unwrap_or_default();
            if !definition
                .variants
                .iter()
                .any(|variant| variant.provider.executable() == provider)
            {
                return Err(invalid("A pinned account needs a variant for its provider"));
            }
        }
    }
    definition
        .validate_template()
        .map_err(RunError::InvalidRequest)
}

/// Freeze concrete permission modes in the approved definition. A provider's
/// account defaults may change after approval, including in another process.
fn pin_permissions(
    mut definition: Definition,
    ceiling: &Ceiling,
    creator: Option<&Ceiling>,
) -> Result<Definition, RunError> {
    for variant in &mut definition.variants {
        let requested = variant.permission_mode.as_deref();
        let provider = variant.provider;
        let mode = match creator {
            Some(creator) => ceiling.child_within_both(creator, provider, requested),
            None => ceiling.child(provider, requested),
        }
        .map_err(RunError::PermissionDenied)?;
        variant.permission_mode = Some(mode);
    }
    Ok(definition)
}

fn summary(command: &Command, updated_at: u64) -> Summary {
    let mut providers = Vec::new();
    for variant in &command.definition.variants {
        if !providers.contains(&variant.provider) {
            providers.push(variant.provider);
        }
    }
    Summary {
        id: command.id,
        revision: command.revision,
        name: command.definition.name.clone(),
        description: command.definition.description.clone(),
        accepts: command.definition.accepts,
        input_label: command.definition.input_label.clone(),
        providers,
        created_by: command.created_by.clone(),
        updated_at,
        last_run_at: None,
    }
}

fn proposal_summary(proposal: &Proposal) -> ProposalSummary {
    ProposalSummary {
        id: proposal.id,
        revision: proposal.revision,
        owner: proposal.owner,
        change: proposal.change,
        name: proposal.definition.name.clone(),
        state: proposal.state,
    }
}

fn list<T: DeserializeOwned>(
    db: &Connection,
    sql: &str,
    after: Option<Uuid>,
    limit: u32,
) -> Result<Vec<T>, RunError> {
    let mut query = db.prepare_cached(sql).map_err(unavailable)?;
    let rows = query
        .query_map(
            params![
                after.map(|id| id.to_string()).unwrap_or_default(),
                (limit as usize).clamp(1, MAX_PAGE)
            ],
            |row| row.get::<_, String>(0),
        )
        .map_err(unavailable)?;
    rows.map(|row| decode(&row.map_err(unavailable)?)).collect()
}

pub(super) fn read_live(db: &Connection, id: Uuid) -> Result<RevisionRecord, RunError> {
    let row: Option<String> = db
        .query_row(
            "SELECT r.record FROM commands c JOIN command_revisions r
                ON r.command=c.id AND r.revision=c.current_revision
             WHERE c.id=?1 AND c.removed=0",
            [id.to_string()],
            |row| row.get(0),
        )
        .optional()
        .map_err(unavailable)?;
    decode(&row.ok_or(RunError::CommandUnavailable { command: id })?)
}

/// What the command `id` said at `revision`, also once it is removed.
pub(super) fn read_revision(
    db: &Connection,
    id: Uuid,
    revision: u64,
) -> Result<Option<Command>, RunError> {
    let record: Option<String> = db
        .query_row(
            "SELECT record FROM command_revisions WHERE command=?1 AND revision=?2",
            params![id.to_string(), revision],
            |row| row.get(0),
        )
        .optional()
        .map_err(unavailable)?;
    record
        .map(|record| decode::<RevisionRecord>(&record).map(|record| record.command))
        .transpose()
}

fn check_revision(current_revision: u64, expected: u64) -> Result<(), RunError> {
    if current_revision == expected {
        Ok(())
    } else {
        Err(RunError::CommandChanged { current_revision })
    }
}

pub(super) fn require_command_revision(
    db: &Connection,
    id: Uuid,
    expected: u64,
) -> Result<(), RunError> {
    let current_revision = db
        .query_row(
            "SELECT current_revision FROM commands WHERE id=?1 AND removed=0",
            [id.to_string()],
            |row| row.get(0),
        )
        .optional()
        .map_err(unavailable)?
        .ok_or(RunError::CommandUnavailable { command: id })?;
    check_revision(current_revision, expected)
}

fn read_proposal(
    db: &Connection,
    id: Uuid,
    owner: Option<Lineage>,
) -> Result<Option<ProposalRecord>, RunError> {
    let row: Option<String> = db
        .query_row(
            "SELECT record FROM command_proposals WHERE id=?1 AND (?2 IS NULL OR owner=?2)",
            params![id.to_string(), owner.map(|owner| owner.to_string())],
            |row| row.get(0),
        )
        .optional()
        .map_err(unavailable)?;
    row.as_deref().map(decode).transpose()
}

fn insert_revision(db: &Connection, record: &RevisionRecord) -> Result<(), RunError> {
    let command = &record.command;
    db.execute(
        "INSERT INTO command_revisions(command, revision, record, summary) VALUES (?1,?2,?3,?4)",
        params![
            command.id.to_string(),
            command.revision,
            encode(record)?,
            encode(&summary(command, crate::chat::now_ms().unwrap_or_default()))?,
        ],
    )
    .map_err(unavailable)?;
    Ok(())
}

fn create(
    db: &Connection,
    id: Uuid,
    definition: Definition,
    created_by: CreatedBy,
    creator_ceiling: Option<StatedCeiling>,
) -> Result<Command, RunError> {
    let record = RevisionRecord {
        command: Command {
            id,
            revision: 1,
            definition,
            created_by,
        },
        creator_ceiling,
    };
    db.execute(
        "INSERT INTO commands(id, name_key, current_revision, removed) VALUES (?1,?2,1,0)",
        params![id.to_string(), name_key(&record.command.definition.name)],
    )
    .map_err(|error| name_write_error(error, &record.command.definition.name))?;
    insert_revision(db, &record)?;
    Ok(record.command)
}

fn edit(
    db: &Connection,
    mut record: RevisionRecord,
    definition: Definition,
) -> Result<Command, RunError> {
    if record.command.definition == definition {
        return Ok(record.command);
    }
    record.command.revision = record
        .command
        .revision
        .checked_add(1)
        .filter(|revision| i64::try_from(*revision).is_ok())
        .ok_or_else(|| unavailable("command revision space exhausted"))?;
    record.command.definition = definition;
    insert_revision(db, &record)?;
    db.execute(
        "UPDATE commands SET current_revision=?2, name_key=?3 WHERE id=?1",
        params![
            record.command.id.to_string(),
            record.command.revision,
            name_key(&record.command.definition.name),
        ],
    )
    .map_err(|error| name_write_error(error, &record.command.definition.name))?;
    Ok(record.command)
}

impl Registry {
    pub(in crate::host) fn commands(
        &self,
        after: Option<Uuid>,
        limit: u32,
    ) -> Result<Vec<Summary>, RunError> {
        // Removed commands still resolve as cursors. An unknown ID starts
        // the list again, since it has no position in name order.
        let mut query = self
            .db
            .prepare_cached(
                "SELECT r.summary, (
                    SELECT accepted_ms FROM command_runs WHERE command=c.id
                    ORDER BY accepted_ms DESC, run DESC LIMIT 1
                 )
                 FROM commands c JOIN command_revisions r
                    ON r.command=c.id AND r.revision=c.current_revision
                 WHERE c.removed=0 AND (c.name_key, c.id) >
                    (COALESCE((SELECT name_key FROM commands WHERE id=?1), ''), ?1)
                 ORDER BY c.name_key, c.id LIMIT ?2",
            )
            .map_err(unavailable)?;
        let rows = query
            .query_map(
                params![
                    after.map(|id| id.to_string()).unwrap_or_default(),
                    (limit as usize).clamp(1, MAX_PAGE),
                ],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<u64>>(1)?)),
            )
            .map_err(unavailable)?;
        rows.map(|row| {
            let (raw, last_run_at) = row.map_err(unavailable)?;
            let mut summary: Summary = decode(&raw)?;
            summary.last_run_at = last_run_at;
            Ok(summary)
        })
        .collect()
    }

    pub(in crate::host) fn command(&self, id: Uuid) -> Result<Command, RunError> {
        Ok(read_live(&self.db, id)?.command)
    }

    pub(in crate::host) fn command_named(&self, name: &str) -> Result<Command, RunError> {
        let record: Option<String> = self
            .db
            .prepare_cached(FIND_LIVE_COMMAND)
            .and_then(|mut statement| statement.query_row([name_key(name)], |row| row.get(0)))
            .optional()
            .map_err(unavailable)?;
        let record = record.ok_or(RunError::CommandUnavailable {
            command: Uuid::nil(),
        })?;
        Ok(decode::<RevisionRecord>(&record)?.command)
    }

    pub(in crate::host) fn require_current_command(
        &self,
        id: Uuid,
        revision: u64,
    ) -> Result<(), RunError> {
        require_command_revision(&self.db, id, revision)
    }

    pub(in crate::host) fn create_command(
        &mut self,
        id: Uuid,
        definition: Definition,
    ) -> Result<Command, RunError> {
        if id.is_nil() {
            return Err(RunError::InvalidRequest(
                "A command request needs a nonzero ID".into(),
            ));
        }
        validate_definition(&definition)?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(unavailable)?;
        let previous: Option<(String, bool)> = tx
            .query_row(
                "SELECT r.record, c.removed FROM command_revisions r
                 JOIN commands c ON c.id=r.command WHERE r.command=?1 AND r.revision=1",
                [id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(unavailable)?;
        if let Some((previous, removed)) = previous {
            let previous: RevisionRecord = decode(&previous)?;
            if previous.command.created_by == CreatedBy::User
                && previous.command.definition == definition
            {
                if removed {
                    return Err(RunError::CommandUnavailable { command: id });
                }
                return Ok(previous.command);
            }
            return Err(RunError::IdempotencyConflict);
        }
        let command = create(&tx, id, definition, CreatedBy::User, None)?;
        tx.commit().map_err(unavailable)?;
        Ok(command)
    }

    /// User edits consume their request key only when the change and receipt
    /// both commit. The receipt points to the same revision after later
    /// edits or even removal.
    #[cfg(test)]
    pub(in crate::host) fn edit_command(
        &mut self,
        request: Uuid,
        id: Uuid,
        revision: u64,
        definition: Definition,
    ) -> Result<Command, RunError> {
        self.edit_followed_command(request, id, revision, definition, None)
    }

    /// Saves the person's change to a command. Given `followed_ms`, the time
    /// now, the enabled automations that run it go on with it.
    pub(in crate::host) fn edit_followed_command(
        &mut self,
        request: Uuid,
        id: Uuid,
        revision: u64,
        definition: Definition,
        followed_ms: Option<u64>,
    ) -> Result<Command, RunError> {
        if request.is_nil() {
            return Err(RunError::InvalidRequest(
                "A command edit needs a nonzero request ID".into(),
            ));
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(unavailable)?;
        let command_id = id.to_string();
        let request_id = request.to_string();
        let previous: Option<(String, u64, String, String)> = tx
            .query_row(
                "SELECT e.command, e.base_revision, e.requested, r.record
                 FROM command_edit_receipts e JOIN command_revisions r
                   ON r.command=e.command AND r.revision=e.result_revision
                 WHERE e.request=?1",
                [&request_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()
            .map_err(unavailable)?;
        if let Some((previous_id, base, requested, result)) = previous {
            if previous_id != command_id
                || base != revision
                || decode::<Definition>(&requested)? != definition
            {
                return Err(RunError::IdempotencyConflict);
            }
            return Ok(decode::<RevisionRecord>(&result)?.command);
        }
        let current = read_live(&tx, id)?;
        check_revision(current.command.revision, revision)?;
        validate_definition(&definition)?;
        let requested = encode(&definition)?;
        let definition = match &current.creator_ceiling {
            Some(ceiling) => pin_permissions(
                definition,
                &Ceiling::from_stated(ceiling).map_err(unavailable)?,
                None,
            )?,
            None => definition,
        };
        let command = edit(&tx, current, definition)?;
        tx.execute(
            "INSERT INTO command_edit_receipts(request,command,base_revision,result_revision,requested)
             VALUES (?1,?2,?3,?4,?5)",
            params![request_id, command_id, revision, command.revision, requested],
        )
        .map_err(unavailable)?;
        if let Some(now_ms) = followed_ms {
            super::automations::follow_command(&tx, id, now_ms).map_err(unavailable)?;
        }
        tx.commit().map_err(unavailable)?;
        Ok(command)
    }

    pub(in crate::host) fn remove_command(
        &mut self,
        id: Uuid,
        revision: u64,
    ) -> Result<(), RunError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(unavailable)?;
        require_command_revision(&tx, id, revision)?;
        tx.execute(
            "UPDATE commands SET removed=1 WHERE id=?1",
            [id.to_string()],
        )
        .map_err(unavailable)?;
        tx.commit().map_err(unavailable)
    }

    pub(in crate::host) fn command_proposal(
        &self,
        id: Uuid,
        owner: Option<Lineage>,
    ) -> Result<Option<Proposal>, RunError> {
        Ok(read_proposal(&self.db, id, owner)?.map(|record| record.proposal))
    }

    /// The latest request of `owner` that nobody has decided, and when it was
    /// made.
    pub(super) fn undecided_command(
        &self,
        owner: Lineage,
    ) -> Result<Option<(i64, ProposalSummary)>, String> {
        self.db
            .prepare_cached(
                "SELECT json_extract(record,'$.proposal.created_ms'), summary FROM command_proposals
                WHERE owner=?1 AND pending=1 ORDER BY 1 DESC, id DESC LIMIT 1",
            )
            .and_then(|mut query| {
                query
                    .query_row([owner.to_string()], |row| {
                        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                    })
                    .optional()
            })
            .map_err(|error| error.to_string())?
            .map(|(created, summary)| {
                serde_json::from_str(&summary)
                    .map(|summary| (created, summary))
                    .map_err(|error| error.to_string())
            })
            .transpose()
    }

    pub(in crate::host) fn pending_command_proposals(
        &self,
        after: Option<Uuid>,
        limit: u32,
    ) -> Result<Vec<ProposalSummary>, RunError> {
        list(
            &self.db,
            "SELECT summary FROM command_proposals
            WHERE pending=1 AND id>?1 ORDER BY id LIMIT ?2",
            after,
            limit,
        )
    }

    pub(in crate::host) fn propose_command(
        &mut self,
        id: Uuid,
        owner: Lineage,
        proposer_name: String,
        change: Change,
        requested: Definition,
        ceiling: &Ceiling,
        created_ms: u64,
    ) -> Result<Proposal, RunError> {
        if id.is_nil() {
            return Err(RunError::InvalidRequest(
                "A proposal request needs a nonzero ID".into(),
            ));
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(unavailable)?;
        if let Some(previous) = read_proposal(&tx, id, None)? {
            if previous.proposal.owner == owner
                && previous.proposal.change == change
                && previous.proposal.requested == requested
            {
                return Ok(previous.proposal);
            }
            return Err(RunError::IdempotencyConflict);
        }
        validate_definition(&requested)?;
        let count: usize = tx
            .query_row(
                "SELECT count(*) FROM command_proposals WHERE owner=?1 AND pending=1",
                [owner.to_string()],
                |row| row.get(0),
            )
            .map_err(unavailable)?;
        if count >= MAX_PENDING_PER_AGENT {
            return Err(RunError::InvalidRequest(
                "Resolve this conversation's pending command proposals before proposing more"
                    .into(),
            ));
        }
        let creator = match change {
            Change::Create => None,
            Change::Edit { command, revision } => {
                let current = read_live(&tx, command)?;
                check_revision(current.command.revision, revision)?;
                current
                    .creator_ceiling
                    .as_ref()
                    .map(Ceiling::from_stated)
                    .transpose()
                    .map_err(unavailable)?
            }
        };
        let definition = pin_permissions(requested.clone(), ceiling, creator.as_ref())?;
        let record = ProposalRecord {
            proposer_name,
            proposer_ceiling: ceiling.stated(),
            proposal: Proposal {
                id,
                revision: 1,
                owner,
                change,
                requested,
                definition,
                created_ms,
                state: ProposalState::Pending,
            },
        };
        tx.execute(
            "INSERT INTO command_proposals(id,owner,pending,record,summary) VALUES(?1,?2,1,?3,?4)",
            params![
                id.to_string(),
                owner.to_string(),
                encode(&record)?,
                encode(&proposal_summary(&record.proposal))?
            ],
        )
        .map_err(unavailable)?;
        tx.commit().map_err(unavailable)?;
        Ok(record.proposal)
    }

    #[cfg(test)]
    pub(in crate::host) fn resolve_command_proposal(
        &mut self,
        id: Uuid,
        revision: u64,
        approved: bool,
    ) -> Result<Proposal, RunError> {
        self.resolve_followed_command(id, revision, approved, None)
    }

    /// Settles an agent's request. An approved change is the person's own
    /// from then on, and is followed as [`Self::edit_followed_command`] has it.
    pub(in crate::host) fn resolve_followed_command(
        &mut self,
        id: Uuid,
        revision: u64,
        approved: bool,
        followed_ms: Option<u64>,
    ) -> Result<Proposal, RunError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(unavailable)?;
        let mut record = read_proposal(&tx, id, None)?.ok_or_else(|| {
            RunError::InvalidRequest("The command proposal is unavailable".into())
        })?;
        if record.proposal.revision != revision {
            return Err(RunError::InvalidRequest(
                "The command proposal changed; review it again".into(),
            ));
        }
        if record.proposal.state != ProposalState::Pending {
            return Ok(record.proposal);
        }
        record.proposal.state = if approved {
            let definition = record.proposal.definition.clone();
            let command = match record.proposal.change {
                Change::Create => create(
                    &tx,
                    Uuid::new_v4(),
                    definition,
                    CreatedBy::Agent {
                        lineage: record.proposal.owner,
                        name: record.proposer_name.clone(),
                    },
                    Some(record.proposer_ceiling.clone()),
                )?,
                Change::Edit { command, revision } => {
                    let current = read_live(&tx, command)?;
                    check_revision(current.command.revision, revision)?;
                    let changed = edit(&tx, current, definition)?;
                    if let Some(now_ms) = followed_ms {
                        super::automations::follow_command(&tx, command, now_ms)
                            .map_err(unavailable)?;
                    }
                    changed
                }
            };
            ProposalState::Approved {
                target: command.id,
                revision: command.revision,
            }
        } else {
            ProposalState::Declined
        };
        tx.execute(
            "UPDATE command_proposals SET pending=0,record=?2,summary=?3 WHERE id=?1",
            params![
                id.to_string(),
                encode(&record)?,
                encode(&proposal_summary(&record.proposal))?
            ],
        )
        .map_err(unavailable)?;
        tx.commit().map_err(unavailable)?;
        Ok(record.proposal)
    }

    pub(in crate::host) fn command_project_default(
        &self,
        repo: &GitHubRepoKey,
    ) -> Result<Option<PathBuf>, RunError> {
        self.db
            .query_row(
                "SELECT project FROM command_project_defaults WHERE repo=?1",
                [repo.gh_selector().to_ascii_lowercase()],
                |row| row.get::<_, String>(0).map(PathBuf::from),
            )
            .optional()
            .map_err(unavailable)
    }
}

/// Records a successful user selection in the same transaction as run acceptance.
pub(super) fn remember_command_project_in(
    db: &Connection,
    repo: &GitHubRepoKey,
    project: &Path,
) -> Result<(), RunError> {
    let path = super::repository_key(project).map_err(RunError::InvalidRequest)?;
    let open: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM projects WHERE repository=?1)",
            [path],
            |row| row.get(0),
        )
        .map_err(unavailable)?;
    if !open {
        return Err(RunError::ProjectClosed {
            project: project.to_path_buf(),
        });
    }
    db.execute(
        "INSERT INTO command_project_defaults(repo,project) VALUES(?1,?2)
         ON CONFLICT(repo) DO UPDATE SET project=excluded.project
         WHERE command_project_defaults.project!=excluded.project",
        params![repo.gh_selector().to_ascii_lowercase(), path],
    )
    .map_err(unavailable)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        commands::{Accepts, Session, Variant},
        model::TerminalId,
        workspace_model::ModelEdit,
    };

    const PROPOSER_NAME: &str = "reviewer";
    const PROPOSAL_CREATED_MS: u64 = 1_042;

    fn propose(
        registry: &mut Registry,
        id: Uuid,
        owner: Lineage,
        change: Change,
        definition: Definition,
        ceiling: &Ceiling,
    ) -> Result<Proposal, RunError> {
        registry.propose_command(
            id,
            owner,
            PROPOSER_NAME.into(),
            change,
            definition,
            ceiling,
            PROPOSAL_CREATED_MS,
        )
    }

    fn fixture() -> (tempfile::TempDir, Registry) {
        let root = tempfile::tempdir().unwrap();
        let registry = Registry::at(&root.path().join("registry.sqlite3")).unwrap();
        (root, registry)
    }

    fn definition(name: &str) -> Definition {
        Definition {
            name: name.into(),
            description: "Summarize the current project".into(),
            accepts: Accepts::Nothing,
            prompt: "Summarize {{project}}".into(),
            input_label: None,
            variants: vec![Variant {
                provider: Provider::Claude,
                model: None,
                reasoning_effort: None,
                permission_mode: None,
            }],
            accounts: Accounts::Auto,
            session: Session::Background,
        }
    }

    #[test]
    fn edits_are_immutable_and_stale_actions_cannot_change_the_head() {
        let (_root, mut registry) = fixture();
        let id = Uuid::from_u128(1);
        let original = definition("First");
        let created = registry.create_command(id, original.clone()).unwrap();
        assert_eq!(created.revision, 1);

        let updated = registry
            .edit_command(Uuid::new_v4(), id, 1, definition("Revised"))
            .unwrap();
        assert_eq!(updated.revision, 2);
        assert_eq!(
            registry.edit_command(Uuid::new_v4(), id, 2, updated.definition.clone()),
            Ok(updated.clone()),
        );
        assert_eq!(registry.command(id), Ok(updated.clone()));
        assert_eq!(registry.create_command(id, original.clone()), Ok(created));
        assert_eq!(
            registry.create_command(id, definition("Different request")),
            Err(RunError::IdempotencyConflict),
        );
        assert_eq!(
            registry.remove_command(id, 1),
            Err(RunError::CommandChanged {
                current_revision: 2
            }),
        );
        let other = registry
            .create_command(Uuid::from_u128(2), definition("Other"))
            .unwrap();
        let first_page = registry.commands(None, 1).unwrap();
        assert_eq!(first_page, [summary(&other, first_page[0].updated_at)]);
        let second_page = registry.commands(Some(other.id), 1).unwrap();
        assert_eq!(second_page, [summary(&updated, second_page[0].updated_at)]);
        registry.remove_command(id, 2).unwrap();
        assert_eq!(
            registry.command(id),
            Err(RunError::CommandUnavailable { command: id })
        );
        assert_eq!(
            registry.create_command(id, original),
            Err(RunError::CommandUnavailable { command: id })
        );
        assert_eq!(registry.commands(None, 100), Ok(first_page));
        assert_eq!(
            registry
                .db
                .query_row(
                    "SELECT COUNT(*) FROM command_revisions WHERE command=?1",
                    [id.to_string()],
                    |row| row.get::<_, u64>(0),
                )
                .unwrap(),
            2,
        );
    }

    #[test]
    fn list_pages_in_case_folded_name_order_and_keeps_a_removed_cursor_usable() {
        let (_root, mut registry) = fixture();
        let mut review = definition("Straße");
        review.variants.push(Variant {
            provider: Provider::Codex,
            ..review.variants[0].clone()
        });
        review.variants.push(review.variants[0].clone());
        let review = registry.create_command(Uuid::from_u128(3), review).unwrap();
        let zebra = registry
            .create_command(Uuid::from_u128(1), definition("Zebra"))
            .unwrap();
        let alpha = registry
            .create_command(Uuid::from_u128(2), definition("alpha"))
            .unwrap();
        let stratagem = registry
            .create_command(Uuid::from_u128(4), definition("stratagem"))
            .unwrap();

        let first = registry.commands(None, 1).unwrap();
        assert_eq!(first[0].id, alpha.id);
        assert_eq!(registry.commands(Some(Uuid::from_u128(5)), 1), Ok(first));
        registry.remove_command(alpha.id, alpha.revision).unwrap();

        let second = registry.commands(Some(alpha.id), 1).unwrap();
        assert_eq!(second[0].id, review.id);
        assert_eq!(second[0].providers, [Provider::Claude, Provider::Codex]);
        assert_eq!(second[0].created_by, CreatedBy::User);
        assert!(second[0].updated_at > 0);
        assert_eq!(second[0].last_run_at, None);
        assert_eq!(
            registry.commands(Some(review.id), 1).unwrap()[0].id,
            stratagem.id
        );
        assert_eq!(
            registry.commands(Some(stratagem.id), 1).unwrap()[0].id,
            zebra.id
        );
        assert!(registry.commands(Some(zebra.id), 1).unwrap().is_empty());
    }

    #[test]
    fn live_names_use_a_unique_caseless_index_and_can_be_reused_after_removal() {
        let (_root, mut registry) = fixture();
        let first = registry
            .create_command(Uuid::new_v4(), definition("Straße"))
            .unwrap();
        let other = registry
            .create_command(Uuid::new_v4(), definition("Review"))
            .unwrap();
        let duplicate = definition("  STRASSE  ");
        let duplicate_error = RunError::CommandNameTaken {
            name: duplicate.name.clone(),
        };

        let retry = Uuid::new_v4();
        assert_eq!(
            registry.create_command(retry, duplicate.clone()),
            Err(duplicate_error.clone())
        );
        assert_eq!(
            registry.edit_command(Uuid::new_v4(), other.id, other.revision, duplicate.clone()),
            Err(duplicate_error),
        );
        assert_eq!(registry.command_named(" strasse "), Ok(first.clone()));
        assert_eq!(registry.command_named("review"), Ok(other));

        {
            let mut query = registry
                .db
                .prepare(&format!("EXPLAIN QUERY PLAN {FIND_LIVE_COMMAND}",))
                .unwrap();
            let details: Vec<String> = query
                .query_map([name_key("STRASSE")], |row| row.get(3))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert!(
                details
                    .iter()
                    .any(|detail| detail.contains("command_live_names"))
            );
        }

        registry.remove_command(first.id, first.revision).unwrap();
        assert_eq!(
            registry.command_named("straße"),
            Err(RunError::CommandUnavailable {
                command: Uuid::nil()
            }),
        );
        let replacement = registry.create_command(retry, duplicate).unwrap();
        assert_eq!(registry.command_named("Straße"), Ok(replacement));
    }

    #[test]
    fn a_name_collision_leaves_the_proposal_pending_until_the_name_is_available() {
        let (_root, mut registry) = fixture();
        let existing = registry
            .create_command(Uuid::new_v4(), definition("Review"))
            .unwrap();
        let pending = propose(
            &mut registry,
            Uuid::new_v4(),
            Lineage(TerminalId::new()),
            Change::Create,
            definition("REVIEW"),
            &Ceiling::unknown(),
        )
        .unwrap();
        assert_eq!(
            registry.resolve_command_proposal(pending.id, pending.revision, true),
            Err(RunError::CommandNameTaken {
                name: "REVIEW".into()
            }),
        );
        assert_eq!(
            registry.command_proposal(pending.id, None),
            Ok(Some(pending.clone()))
        );
        assert_eq!(registry.command_named("review"), Ok(existing.clone()));

        registry
            .remove_command(existing.id, existing.revision)
            .unwrap();
        let approved = registry
            .resolve_command_proposal(pending.id, pending.revision, true)
            .unwrap();
        let ProposalState::Approved {
            target: command, ..
        } = approved.state
        else {
            panic!("Expected approval after the name was freed");
        };
        assert_eq!(registry.command_named("Review").unwrap().id, command);
    }

    #[test]
    fn edit_retries_return_the_original_receipt_even_after_removal() {
        let (root, mut registry) = fixture();
        let id = Uuid::new_v4();
        let request = Uuid::new_v4();
        let no_op = Uuid::new_v4();
        let edited = definition("Approved edit");
        registry.create_command(id, definition("Original")).unwrap();
        let first = registry
            .edit_command(request, id, 1, edited.clone())
            .unwrap();
        assert_eq!(first.revision, 2);
        assert_eq!(
            registry.edit_command(no_op, id, 2, edited.clone()),
            Ok(first.clone())
        );
        let later = registry
            .edit_command(Uuid::new_v4(), id, 2, definition("Later edit"))
            .unwrap();
        registry.remove_command(id, later.revision).unwrap();
        drop(registry);

        let mut registry = Registry::at(&root.path().join("registry.sqlite3")).unwrap();
        assert_eq!(
            registry.edit_command(request, id, 1, edited.clone()),
            Ok(first.clone())
        );
        assert_eq!(
            registry.edit_command(no_op, id, 2, edited.clone()),
            Ok(first)
        );
        assert_eq!(
            registry.edit_command(request, id, 2, edited.clone()),
            Err(RunError::IdempotencyConflict),
        );
        assert_eq!(
            registry.edit_command(request, Uuid::new_v4(), 1, edited),
            Err(RunError::IdempotencyConflict),
        );
        assert_eq!(
            registry.edit_command(request, id, 1, definition("Different request")),
            Err(RunError::IdempotencyConflict),
        );
    }

    #[test]
    fn a_refused_edit_keeps_its_key_available() {
        let (_root, mut registry) = fixture();
        let id = Uuid::new_v4();
        let request = Uuid::new_v4();
        let original = registry.create_command(id, definition("Original")).unwrap();
        let edited = definition("New edit");
        assert_eq!(
            registry.edit_command(request, id, 2, edited.clone()),
            Err(RunError::CommandChanged {
                current_revision: 1
            }),
        );

        registry
            .db
            .execute_batch(
                "CREATE TRIGGER reject_edit_receipt BEFORE INSERT ON command_edit_receipts
             BEGIN SELECT RAISE(ABORT, 'fixture refusal'); END;",
            )
            .unwrap();
        assert!(matches!(
            registry.edit_command(request, id, 1, edited.clone()),
            Err(RunError::Unavailable(_)),
        ));
        assert_eq!(registry.command(id), Ok(original));
        registry
            .db
            .execute_batch("DROP TRIGGER reject_edit_receipt;")
            .unwrap();

        let saved = registry.edit_command(request, id, 1, edited).unwrap();
        assert_eq!(saved.revision, 2);
        assert_eq!(registry.command(id), Ok(saved));
    }

    #[test]
    fn invalid_definitions_do_not_become_commands_or_proposals() {
        let (_root, mut registry) = fixture();
        let mut invalid = definition("Prompt");
        invalid.prompt = "Follow {{pr.title}}".into();
        let id = Uuid::new_v4();
        assert!(matches!(
            registry.create_command(id, invalid.clone()),
            Err(RunError::InvalidRequest(_)),
        ));
        assert!(matches!(
            propose(
                &mut registry,
                id,
                Lineage(TerminalId::new()),
                Change::Create,
                invalid,
                &Ceiling::unknown(),
            ),
            Err(RunError::InvalidRequest(_)),
        ));
        let mut invalid = definition("Antigravity");
        invalid.variants[0].provider = Provider::Antigravity;
        assert!(matches!(
            registry.create_command(id, invalid),
            Err(RunError::InvalidRequest(_)),
        ));
        let mut invalid = definition("Mismatched account");
        invalid.accounts = Accounts::Pinned(vec!["codex/system".parse().unwrap()]);
        assert!(matches!(
            registry.create_command(id, invalid),
            Err(RunError::InvalidRequest(_)),
        ));
        assert!(registry.commands(None, 10).unwrap().is_empty());
        assert!(
            registry
                .pending_command_proposals(None, 10)
                .unwrap()
                .is_empty()
        );

        let created = registry.create_command(id, definition("Saved")).unwrap();
        let mut invalid = definition("Invalid edit");
        invalid.prompt = "Read {{issue.title}}".into();
        assert!(matches!(
            registry.edit_command(Uuid::new_v4(), id, created.revision, invalid),
            Err(RunError::InvalidRequest(_)),
        ));
        assert_eq!(registry.command(id), Ok(created));
    }

    #[test]
    fn an_approved_creation_retains_the_exact_capped_revision_across_restarts() {
        let (root, mut registry) = fixture();
        let id = Uuid::new_v4();
        let owner = Lineage(TerminalId::new());
        let other = Lineage(TerminalId::new());
        let requested = definition("Read-only review");
        let ceiling = Ceiling::confirmed(Provider::Claude, Some("plan"));
        let pending = propose(
            &mut registry,
            id,
            owner,
            Change::Create,
            requested.clone(),
            &ceiling,
        )
        .unwrap();
        assert_eq!(
            pending.definition.variants[0].permission_mode.as_deref(),
            Some("plan")
        );
        assert_eq!(pending.requested, requested);
        assert_eq!(pending.created_ms, PROPOSAL_CREATED_MS);
        assert_eq!(registry.command_proposal(id, Some(other)), Ok(None));
        assert_eq!(registry.commands(None, 100), Ok(Vec::new()));
        assert_eq!(
            registry.pending_command_proposals(None, 100),
            Ok(vec![proposal_summary(&pending)])
        );

        drop(registry);
        let mut registry = Registry::at(&root.path().join("registry.sqlite3")).unwrap();
        assert_eq!(
            registry.propose_command(
                id,
                owner,
                "renamed-reviewer".into(),
                Change::Create,
                requested.clone(),
                &Ceiling::unknown(),
                PROPOSAL_CREATED_MS + 1,
            ),
            Ok(pending.clone()),
        );
        assert_eq!(
            propose(
                &mut registry,
                id,
                other,
                Change::Create,
                requested.clone(),
                &ceiling
            ),
            Err(RunError::IdempotencyConflict),
        );
        let mut different_request = requested.clone();
        different_request.variants[0].permission_mode = Some("plan".into());
        assert_eq!(
            propose(
                &mut registry,
                id,
                owner,
                Change::Create,
                different_request,
                &ceiling
            ),
            Err(RunError::IdempotencyConflict),
        );
        assert!(registry.resolve_command_proposal(id, 2, true).is_err());
        let approved = registry.resolve_command_proposal(id, 1, true).unwrap();
        let ProposalState::Approved {
            target: command,
            revision,
        } = approved.state
        else {
            panic!("Expected an approval receipt");
        };
        let saved = registry.command(command).unwrap();
        assert_eq!(
            saved.created_by,
            CreatedBy::Agent {
                lineage: owner,
                name: PROPOSER_NAME.into()
            },
        );
        assert_eq!(saved.definition, pending.definition);
        assert_eq!(revision, saved.revision);
        assert_eq!(
            registry.resolve_command_proposal(id, 1, false),
            Ok(approved.clone())
        );
        assert_eq!(
            propose(
                &mut registry,
                id,
                owner,
                Change::Create,
                requested.clone(),
                &ceiling
            ),
            Ok(approved),
        );
        assert!(
            registry
                .pending_command_proposals(None, 100)
                .unwrap()
                .is_empty()
        );

        let mut too_broad = requested.clone();
        too_broad.variants[0].permission_mode = Some("bypassPermissions".into());
        assert!(matches!(
            registry.edit_command(Uuid::new_v4(), command, revision, too_broad),
            Err(RunError::PermissionDenied(_)),
        ));
        let revised = registry
            .edit_command(
                Uuid::new_v4(),
                command,
                revision,
                definition("Renamed review"),
            )
            .unwrap();
        assert_eq!(revised.created_by, saved.created_by);
        assert_eq!(
            revised.definition.variants[0].permission_mode.as_deref(),
            Some("plan")
        );
    }

    #[test]
    fn proposal_edit_cannot_overwrite_a_newer_revision_and_rejection_is_terminal() {
        let (_root, mut registry) = fixture();
        let created = registry
            .create_command(Uuid::new_v4(), definition("Original"))
            .unwrap();
        let id = Uuid::new_v4();
        let owner = Lineage(TerminalId::new());
        let change = Change::Edit {
            command: created.id,
            revision: created.revision,
        };
        let mut proposed = definition("Agent's edit");
        proposed.variants[0].permission_mode = Some("bypassPermissions".into());
        assert!(matches!(
            propose(
                &mut registry,
                id,
                owner,
                change,
                proposed,
                &Ceiling::unknown()
            ),
            Err(RunError::PermissionDenied(_)),
        ));
        let pending = propose(
            &mut registry,
            id,
            owner,
            change,
            definition("Agent's edit"),
            &Ceiling::unknown(),
        )
        .unwrap();
        assert_eq!(registry.command(created.id), Ok(created.clone()));

        let mut other_window = registry.execution_connection().unwrap();
        let revised = other_window
            .edit_command(
                Uuid::new_v4(),
                created.id,
                created.revision,
                definition("Newer edit"),
            )
            .unwrap();
        assert_eq!(
            registry.resolve_command_proposal(id, pending.revision, true),
            Err(RunError::CommandChanged {
                current_revision: revised.revision
            }),
        );
        let rejected = registry
            .resolve_command_proposal(id, pending.revision, false)
            .unwrap();
        assert_eq!(rejected.state, ProposalState::Declined);
        assert_eq!(
            registry.resolve_command_proposal(id, pending.revision, true),
            Ok(rejected)
        );
        assert_eq!(registry.command(created.id), Ok(revised));
    }

    #[test]
    fn an_agent_edit_stays_within_both_the_creators_and_editors_ceilings() {
        let (_root, mut registry) = fixture();
        let creator = Ceiling::from_stated(&StatedCeiling {
            provider: Some(Provider::Codex),
            mode: Some("untrusted/workspace-write".into()),
        })
        .unwrap();
        let editor = Ceiling::confirmed(Provider::Codex, Some("readOnly"));
        let mut definition = definition("Review");
        definition.variants[0].provider = Provider::Codex;
        let proposed = propose(
            &mut registry,
            Uuid::new_v4(),
            Lineage(TerminalId::new()),
            Change::Create,
            definition.clone(),
            &creator,
        )
        .unwrap();
        let approved = registry
            .resolve_command_proposal(proposed.id, 1, true)
            .unwrap();
        let ProposalState::Approved {
            target: command,
            revision,
        } = approved.state
        else {
            panic!("Expected an approved command");
        };
        definition.name = "Revised by a read-only editor".into();
        let proposed = propose(
            &mut registry,
            Uuid::new_v4(),
            Lineage(TerminalId::new()),
            Change::Edit { command, revision },
            definition,
            &editor,
        )
        .unwrap();
        assert_eq!(
            proposed.definition.variants[0].permission_mode.as_deref(),
            Some("untrusted/read-only"),
        );
        registry
            .resolve_command_proposal(proposed.id, 1, true)
            .unwrap();
        assert_eq!(
            registry.command(command).unwrap().definition,
            proposed.definition
        );
    }

    #[test]
    fn approval_and_its_receipt_rollback_together() {
        let (_root, mut registry) = fixture();
        let pending = propose(
            &mut registry,
            Uuid::new_v4(),
            Lineage(TerminalId::new()),
            Change::Create,
            definition("Pending review"),
            &Ceiling::unknown(),
        )
        .unwrap();
        registry
            .db
            .execute_batch(
                "CREATE TRIGGER reject_command_receipt BEFORE UPDATE ON command_proposals
             BEGIN SELECT RAISE(ABORT, 'fixture refusal'); END;",
            )
            .unwrap();
        assert!(
            registry
                .resolve_command_proposal(pending.id, pending.revision, true)
                .is_err()
        );
        assert_eq!(registry.commands(None, 10), Ok(Vec::new()));
        assert_eq!(
            registry.command_proposal(pending.id, None),
            Ok(Some(pending))
        );
    }

    #[test]
    fn remembered_project_keys_ignore_case_and_survive_project_close() {
        let (root, mut registry) = fixture();
        let project = root.path().join("checkout");
        registry
            .apply(&ModelEdit::OpenProject {
                repository: project.clone(),
                name: "Review".into(),
                kind: Default::default(),
            })
            .unwrap();
        let repo = GitHubRepoKey::new("github.com", None, "OctoCat", "Rust").unwrap();
        let same_repo = GitHubRepoKey::new("github.com", None, "octocat", "rust").unwrap();
        let other_repo = GitHubRepoKey::new("github.com", None, "someone", "rust").unwrap();
        let tx = registry.db.transaction().unwrap();
        remember_command_project_in(&tx, &repo, &project).unwrap();
        tx.commit().unwrap();

        registry
            .apply(&ModelEdit::CloseProject {
                repository: project.clone(),
            })
            .unwrap();
        let tx = registry.db.transaction().unwrap();
        assert_eq!(
            remember_command_project_in(&tx, &repo, &project),
            Err(RunError::ProjectClosed {
                project: project.clone()
            }),
        );
        drop(tx);
        drop(registry);
        let registry = Registry::at(&root.path().join("registry.sqlite3")).unwrap();
        assert_eq!(
            registry.command_project_default(&same_repo),
            Ok(Some(project))
        );
        assert_eq!(registry.command_project_default(&other_repo), Ok(None));
    }

    #[test]
    fn remembered_project_defaults_do_not_block_downgrade() {
        let (root, registry) = fixture();
        let repo = GitHubRepoKey::new("github.com", None, "octocat", "rust").unwrap();
        registry
            .db
            .execute(
                "INSERT INTO command_project_defaults(repo, project) VALUES(?1, ?2)",
                [repo.gh_selector().as_str(), "checkout"],
            )
            .unwrap();
        assert_eq!(
            registry.command_project_default(&repo),
            Ok(Some("checkout".into()))
        );
        drop(registry);

        let path = root.path().join("registry.sqlite3");
        assert_eq!(
            Registry::downgrade_at(&path, 44).unwrap(),
            Some(crate::host::model::SCHEMA_VERSION)
        );
        assert_eq!(Registry::stored_schema_at(&path).unwrap(), Some(44));
        let reopened = Registry::at(&path).unwrap();
        assert_eq!(reopened.command_project_default(&repo), Ok(None));
    }
}
